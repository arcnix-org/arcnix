//! The M1 tools' arguments and results, checked on the computer (design: Tools; slice 5 review 3).
//!
//! A successful registration shows only that Octos took the declarations. The model can still
//! send any JSON, so every call's arguments are parsed into [`Args`] before anything is read, and a
//! reader sees only those typed values:
//!
//! - Every field has one JSON type, and a field the tool does not declare refuses the call. No tool
//!   has a server argument: a call acts on the server its session is bound to, so a `server` field
//!   is refused like any other unknown one.
//! - Identifiers are not empty and stay within their byte limits. A unit is a systemd unit name; a
//!   path is absolute; a terminal tab must be one of this server's tabs, checked by the executor
//!   before the read.
//! - Ranges have the defaults and inclusive bounds below, stated in each declaration as well.
//! - A command draft is one line of at most 8 KiB with no control or invisible formatting
//!   character, and so is its reason, at most 1 KiB.
//! - A task proposal (M2a) has a one-line name and purpose and a script of at most 8 KiB, whose
//!   only control characters are line feeds and tabs: no carriage return, no other control or
//!   invisible formatting character. Whether it needs an administrator is a boolean, false unless
//!   given; it only says so, and the person supplies any password in the task dialog. The script
//!   has no `{{` either: Arcnix's scripts read `{{name}}` as a parameter to fill in, and the task
//!   dialog shows a proposal exactly as it was written.
//! - A file edit (M2c) has the file's path and version token, a one-line reason and 1 to
//!   [`EDITS_MAX`] passages with their replacements, whose texts may hold anything but NUL and
//!   carriage returns: its card shows hidden characters by their codes. All its arguments together
//!   are at most [`EDIT_ARGS_MAX_BYTES`], the runtime's own limit.
//!
//! [`fit`] then holds each result to its tool's limits, after redaction: the line count asked for,
//! the tool's byte limit and the result limit with its 1 KiB margin. Logs and terminals keep their
//! newest lines, a file range its first ones, and the result says how many it left out. A file
//! range also carries the file's `version` token (design: Tools), which a later edit names. A
//! service's status is only the structured fields listed in [`SERVICE_FIELDS`].
use std::fmt;

use serde_json::{Map, Value};

use super::canonical::canonical;
use super::edits::Edit;

/// `arcnix.server.logs`: lines returned when `lines` is not given, and the most it may ask for.
pub const LOG_LINES_DEFAULT: u64 = 100;
pub const LOG_LINES_MAX: u64 = 500;
/// The log text kept, at most: 64 KiB.
pub const LOG_MAX_BYTES: usize = 65_536;
/// `arcnix.files.read`: the range is `start..=end`, counted from line 1. Without `start` it begins
/// at line 1; without `end` it covers [`FILE_LINES_DEFAULT`] lines; it covers at most
/// [`FILE_LINES_MAX`].
pub const FILE_LINES_DEFAULT: u64 = 200;
pub const FILE_LINES_MAX: u64 = 500;
/// The file text kept, at most: 64 KiB.
pub const FILE_MAX_BYTES: usize = 65_536;
/// `arcnix.terminal.read`: the last lines of the tab.
pub const TERMINAL_LINES_DEFAULT: u64 = 100;
pub const TERMINAL_LINES_MAX: u64 = 200;
/// The terminal text kept, at most: 16 KiB.
pub const TERMINAL_MAX_BYTES: usize = 16_384;
/// A result's compact encoding stays 1 KiB below the registration's `max_result_bytes`.
pub const RESULT_BUDGET: usize = super::session::MAX_RESULT_BYTES as usize - 1_024;

pub const UNIT_MAX_BYTES: usize = 256;
pub const PATH_MAX_BYTES: usize = 4_096;
pub const TAB_MAX_BYTES: usize = 128;
pub const COMMAND_MAX_BYTES: usize = 8_192;
pub const REASON_MAX_BYTES: usize = 1_024;
/// A task proposal's name, at most.
pub const TASK_NAME_MAX_BYTES: usize = 200;
/// A task proposal's script, at most: the task dialog's own limit (`validate_command`).
pub const SCRIPT_MAX_BYTES: usize = 8_192;
/// How long a command may run, in seconds, when the call does not say, and at most (M2b).
pub const RUN_SECS_DEFAULT: u64 = 30;
pub const RUN_SECS_MAX: u64 = 120;
/// The passages one file edit may change, and all of its arguments, encoded, at most (M2c).
pub const EDITS_MAX: usize = 64;
pub const EDIT_ARGS_MAX_BYTES: usize = 65_536;
/// A file version token, at most.
pub const VERSION_MAX_BYTES: usize = 128;
/// A text field of a service's status, at most.
pub const SERVICE_FIELD_MAX_BYTES: usize = 256;

/// The fields `arcnix.server.service_status` may return, each a string, an integer, a boolean or
/// null. A unit's description, its file and its log lines are not among them.
pub const SERVICE_FIELDS: [&str; 8] = [
    "unit",
    "load_state",
    "active_state",
    "sub_state",
    "unit_file_state",
    "since",
    "main_pid",
    "exit_status",
];

/// What a tool needs of a server's SSH connection: the two are separate, as an account may
/// offer either alone (a Git-only host neither, an SFTP-only account files only).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Needs {
    Commands,
    Files,
    Neither,
}

/// A call's arguments, as the reader gets them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Args {
    Context,
    Processes,
    Services,
    ServiceStatus {
        unit: String,
    },
    Disks,
    List {
        path: String,
    },
    Logs {
        unit: Option<String>,
        lines: u64,
        /// Only entries of the severity error or worse.
        errors_only: bool,
    },
    Read {
        path: String,
        start: u64,
        end: u64,
    },
    Terminal {
        tab: String,
        lines: u64,
    },
    Draft {
        command: String,
        reason: String,
    },
    /// A task for the person to review in the task dialog (M2a). Nothing runs.
    Task {
        name: String,
        purpose: String,
        script: String,
        administrator: bool,
    },
    /// One command to run once the person approved exactly it (M2b).
    Run {
        command: String,
        reason: String,
        administrator: bool,
        timeout_secs: u64,
    },
    /// Passages of one file to replace once the person approved the exact change (M2c).
    Edit {
        path: String,
        /// The version token of the file as it was read.
        version: String,
        edits: Vec<Edit>,
        reason: String,
        administrator: bool,
    },
}

impl Args {
    /// The tool these arguments are for.
    pub fn tool(&self) -> &'static str {
        match self {
            Self::Context => "arcnix.context.get",
            Self::Processes => "arcnix.server.processes",
            Self::Services => "arcnix.server.services",
            Self::ServiceStatus { .. } => "arcnix.server.service_status",
            Self::Disks => "arcnix.server.disks",
            Self::List { .. } => "arcnix.files.list",
            Self::Logs { .. } => "arcnix.server.logs",
            Self::Read { .. } => "arcnix.files.read",
            Self::Terminal { .. } => "arcnix.terminal.read",
            Self::Draft { .. } => "arcnix.command.draft",
            Self::Task { .. } => super::servers::TASK_TOOL,
            Self::Run { .. } => super::servers::RUN_TOOL,
            Self::Edit { .. } => super::servers::EDIT_TOOL,
        }
    }

    /// What the tool needs of the server's SSH connection: commands, file access (SFTP), or
    /// neither (it reads the desktop or reads nothing).
    pub fn needs(&self) -> Needs {
        match self {
            Self::Processes
            | Self::Services
            | Self::ServiceStatus { .. }
            | Self::Disks
            | Self::Logs { .. }
            | Self::Run { .. } => Needs::Commands,
            Self::List { .. } | Self::Read { .. } | Self::Edit { .. } => Needs::Files,
            Self::Context | Self::Terminal { .. } | Self::Draft { .. } | Self::Task { .. } => {
                Needs::Neither
            }
        }
    }

    /// For content tools: the most lines, the most text bytes, and whether the newest are kept.
    fn lines(&self) -> Option<(u64, usize, bool)> {
        match self {
            Self::Logs { lines, .. } => Some((*lines, LOG_MAX_BYTES, true)),
            Self::Read { start, end, .. } => Some((end - start + 1, FILE_MAX_BYTES, false)),
            Self::Terminal { lines, .. } => Some((*lines, TERMINAL_MAX_BYTES, true)),
            _ => None,
        }
    }
}

/// Why a call's arguments were refused. The model gets only `invalid_args`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invalid {
    UnknownTool,
    NotAnObject,
    /// A field the tool does not declare.
    Unknown(String),
    Missing(&'static str),
    Type(&'static str),
    Empty(&'static str),
    TooLong(&'static str),
    /// A control or invisible formatting character, or one a unit name cannot hold.
    Characters(&'static str),
    NotAbsolute(&'static str),
    Range(&'static str),
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTool => f.write_str("not a copilot tool"),
            Self::NotAnObject => f.write_str("the arguments are not an object"),
            Self::Unknown(field) => write!(f, "{field:?} is not an argument of this tool"),
            Self::Missing(field) => write!(f, "{field} is missing"),
            Self::Type(field) => write!(f, "{field} has the wrong type"),
            Self::Empty(field) => write!(f, "{field} is empty"),
            Self::TooLong(field) => write!(f, "{field} is too long"),
            Self::Characters(field) => write!(f, "{field} has characters it cannot hold"),
            Self::NotAbsolute(field) => write!(f, "{field} is not an absolute path"),
            Self::Range(field) => write!(f, "{field} is out of range"),
        }
    }
}

/// The fields each tool declares.
fn declared(tool: &str) -> Option<&'static [&'static str]> {
    Some(match tool {
        "arcnix.context.get"
        | "arcnix.server.processes"
        | "arcnix.server.services"
        | "arcnix.server.disks" => &[],
        "arcnix.server.service_status" => &["unit"],
        "arcnix.files.list" => &["path"],
        "arcnix.server.logs" => &["unit", "lines", "errors_only"],
        "arcnix.files.read" => &["path", "start", "end"],
        "arcnix.terminal.read" => &["tab", "lines"],
        "arcnix.command.draft" => &["command", "reason"],
        "arcnix.task.propose" => &["name", "purpose", "script", "administrator"],
        "arcnix.server.run" => &["command", "reason", "administrator", "timeout_secs"],
        "arcnix.files.edit" => &["path", "version", "edits", "reason", "administrator"],
        _ => return None,
    })
}

/// Parses a call's arguments for `tool`.
pub fn parse(tool: &str, args: &Value) -> Result<Args, Invalid> {
    let declared = declared(tool).ok_or(Invalid::UnknownTool)?;
    let object = args.as_object().ok_or(Invalid::NotAnObject)?;
    if let Some(field) = object.keys().find(|key| !declared.contains(&key.as_str())) {
        return Err(Invalid::Unknown(field.clone()));
    }
    let fields = Fields(object);
    Ok(match tool {
        "arcnix.context.get" => Args::Context,
        "arcnix.server.processes" => Args::Processes,
        "arcnix.server.services" => Args::Services,
        "arcnix.server.disks" => Args::Disks,
        "arcnix.server.service_status" => Args::ServiceStatus {
            unit: required(fields.unit("unit")?, "unit")?,
        },
        "arcnix.files.list" => Args::List {
            path: required(fields.path("path")?, "path")?,
        },
        "arcnix.server.logs" => Args::Logs {
            unit: fields.unit("unit")?,
            lines: fields.count("lines", LOG_LINES_DEFAULT, LOG_LINES_MAX)?,
            errors_only: fields.boolean("errors_only")?.unwrap_or(false),
        },
        "arcnix.files.read" => {
            let path = required(fields.path("path")?, "path")?;
            let start = fields.integer("start")?.unwrap_or(1);
            if start < 1 {
                return Err(Invalid::Range("start"));
            }
            let end = match fields.integer("end")? {
                Some(end) => end,
                None => start.saturating_add(FILE_LINES_DEFAULT - 1),
            };
            if end < start || end - start >= FILE_LINES_MAX {
                return Err(Invalid::Range("end"));
            }
            Args::Read { path, start, end }
        }
        "arcnix.terminal.read" => {
            let tab = required(fields.text("tab", TAB_MAX_BYTES)?, "tab")?;
            Args::Terminal {
                tab,
                lines: fields.count("lines", TERMINAL_LINES_DEFAULT, TERMINAL_LINES_MAX)?,
            }
        }
        "arcnix.command.draft" => Args::Draft {
            command: required(fields.text("command", COMMAND_MAX_BYTES)?, "command")?,
            reason: required(fields.text("reason", REASON_MAX_BYTES)?, "reason")?,
        },
        "arcnix.task.propose" => Args::Task {
            name: required(fields.text("name", TASK_NAME_MAX_BYTES)?, "name")?,
            purpose: required(fields.text("purpose", REASON_MAX_BYTES)?, "purpose")?,
            script: required(fields.script("script")?, "script")?,
            administrator: fields.boolean("administrator")?.unwrap_or(false),
        },
        "arcnix.server.run" => Args::Run {
            command: required(fields.text("command", COMMAND_MAX_BYTES)?, "command")?,
            reason: required(fields.text("reason", REASON_MAX_BYTES)?, "reason")?,
            administrator: fields.boolean("administrator")?.unwrap_or(false),
            timeout_secs: fields.count("timeout_secs", RUN_SECS_DEFAULT, RUN_SECS_MAX)?,
        },
        "arcnix.files.edit" => {
            if canonical(args).len() > EDIT_ARGS_MAX_BYTES {
                return Err(Invalid::TooLong("edits"));
            }
            Args::Edit {
                path: required(fields.path("path")?, "path")?,
                version: required(fields.text("version", VERSION_MAX_BYTES)?, "version")?,
                edits: required(fields.edits("edits")?, "edits")?,
                reason: required(fields.text("reason", REASON_MAX_BYTES)?, "reason")?,
                administrator: fields.boolean("administrator")?.unwrap_or(false),
            }
        }
        _ => return Err(Invalid::UnknownTool),
    })
}

fn required<T>(value: Option<T>, field: &'static str) -> Result<T, Invalid> {
    value.ok_or(Invalid::Missing(field))
}

/// Characters no argument may hold: controls (line breaks, tabs, ESC, NUL) and the invisible
/// formatting characters that can make a line read differently from what it is.
pub(super) fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}')
}

struct Fields<'a>(&'a Map<String, Value>);

impl Fields<'_> {
    /// A one-line text: present, a string, not blank, within `max` bytes, nothing hidden.
    fn text(&self, field: &'static str, max: usize) -> Result<Option<String>, Invalid> {
        let Some(value) = self.0.get(field) else {
            return Ok(None);
        };
        let text = value.as_str().ok_or(Invalid::Type(field))?;
        if text.trim().is_empty() {
            return Err(Invalid::Empty(field));
        }
        if text.len() > max {
            return Err(Invalid::TooLong(field));
        }
        if text.chars().any(hidden) {
            return Err(Invalid::Characters(field));
        }
        Ok(Some(text.to_owned()))
    }

    /// A script: present, a string, not blank, within [`SCRIPT_MAX_BYTES`], and nothing hidden
    /// but its line feeds and tabs. A carriage return is refused rather than dropped, so the
    /// dialog shows exactly the text the model sent.
    fn script(&self, field: &'static str) -> Result<Option<String>, Invalid> {
        let Some(value) = self.0.get(field) else {
            return Ok(None);
        };
        let script = value.as_str().ok_or(Invalid::Type(field))?;
        if script.trim().is_empty() {
            return Err(Invalid::Empty(field));
        }
        if script.len() > SCRIPT_MAX_BYTES {
            return Err(Invalid::TooLong(field));
        }
        if script.chars().any(|c| c != '\n' && c != '\t' && hidden(c)) || script.contains("{{") {
            return Err(Invalid::Characters(field));
        }
        Ok(Some(script.to_owned()))
    }

    fn boolean(&self, field: &'static str) -> Result<Option<bool>, Invalid> {
        match self.0.get(field) {
            None => Ok(None),
            Some(Value::Bool(value)) => Ok(Some(*value)),
            Some(_) => Err(Invalid::Type(field)),
        }
    }

    /// Passages of a file and their replacements: 1 to [`EDITS_MAX`] of them, each a passage that
    /// is not empty and the text for it, which may be.
    fn edits(&self, field: &'static str) -> Result<Option<Vec<Edit>>, Invalid> {
        let Some(value) = self.0.get(field) else {
            return Ok(None);
        };
        let list = value.as_array().ok_or(Invalid::Type(field))?;
        if list.is_empty() || list.len() > EDITS_MAX {
            return Err(Invalid::Range(field));
        }
        let edits = list.iter().map(|edit| {
            let edit = edit.as_object().ok_or(Invalid::Type(field))?;
            let known = |key: &&String| !matches!(key.as_str(), "current" | "replacement");
            if let Some(other) = edit.keys().find(known) {
                return Err(Invalid::Unknown(other.clone()));
            }
            let text = |key: &'static str| {
                let text = edit.get(key).ok_or(Invalid::Missing(key))?;
                let text = text.as_str().ok_or(Invalid::Type(key))?;
                if text.contains(['\0', '\r']) {
                    return Err(Invalid::Characters(key));
                }
                Ok(text.to_owned())
            };
            let (current, replacement) = (text("current")?, text("replacement")?);
            if current.is_empty() {
                return Err(Invalid::Empty("current"));
            }
            Ok(Edit {
                current,
                replacement,
            })
        });
        edits.collect::<Result<_, _>>().map(Some)
    }

    /// A systemd unit name: letters, digits and `:_.@\-`, not starting with `-`.
    fn unit(&self, field: &'static str) -> Result<Option<String>, Invalid> {
        let unit = self.text(field, UNIT_MAX_BYTES)?;
        if let Some(unit) = &unit {
            let allowed = |c: char| c.is_ascii_alphanumeric() || ":_.@\\-".contains(c);
            if unit.starts_with('-') || !unit.chars().all(allowed) {
                return Err(Invalid::Characters(field));
            }
        }
        Ok(unit)
    }

    fn path(&self, field: &'static str) -> Result<Option<String>, Invalid> {
        let path = self.text(field, PATH_MAX_BYTES)?;
        if path.as_ref().is_some_and(|path| !path.starts_with('/')) {
            return Err(Invalid::NotAbsolute(field));
        }
        Ok(path)
    }

    /// A JSON integer of at least 0.
    fn integer(&self, field: &'static str) -> Result<Option<u64>, Invalid> {
        match self.0.get(field) {
            None => Ok(None),
            Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {
                number.as_u64().map(Some).ok_or(Invalid::Range(field))
            }
            Some(_) => Err(Invalid::Type(field)),
        }
    }

    /// A line count in `1..=max`, or `default`.
    fn count(&self, field: &'static str, default: u64, max: u64) -> Result<u64, Invalid> {
        match self.integer(field)? {
            None => Ok(default),
            Some(count) if (1..=max).contains(&count) => Ok(count),
            Some(_) => Err(Invalid::Range(field)),
        }
    }
}

/// Why a result was not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unfit {
    /// It does not have its tool's shape: a reader's fault.
    Shape,
    /// It does not fit the result limit even with its content cut.
    TooLarge,
}

/// Room [`fit`] leaves under [`RESULT_BUDGET`] for [`report`]'s two fields.
const REPORT_ROOM: usize = 64;

/// What [`fit`] holds a result to, leaving room for [`report`].
const FIT_BUDGET: usize = RESULT_BUDGET - REPORT_ROOM;

/// Says on a fitted result how partial it is (design: Redaction inside Arcnix, step 4), so
/// neither the person, on the card, nor the model mistakes it for the whole:
///
/// - `redacted`: how many redactions Arcnix made preparing it, as the card counts them;
/// - `truncated`: whether anything read was left out: lines or rows past a limit (`omitted_lines`,
///   `omitted`), a listing stopped at its read limit (`more`), or entries it could not show
///   (`unreadable`).
///
/// A result that is not an object (none is, today) is left as it is.
pub fn report(result: &mut Value, redacted: usize) {
    let Some(object) = result.as_object_mut() else {
        return;
    };
    let counted = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
    };
    let truncated = counted("omitted_lines")
        || counted("omitted")
        || counted("unreadable")
        || object.get("more").and_then(Value::as_bool) == Some(true);
    object.insert("redacted".into(), redacted.into());
    object.insert("truncated".into(), truncated.into());
}

/// How many places of `fitted`, a content result as sent, Arcnix hid: content is redacted whole
/// and then cut, so the redactor's own count includes what the cut left out. Counted as the
/// redaction marks each kept line gained over the same line as read (a line the server wrote
/// with such a mark already does not count), and the same for the result's other text. A result
/// without lines counts as `fallback`, the redactor's count.
pub fn visible_redactions(args: &Args, read: &Value, fitted: &Value, fallback: usize) -> usize {
    let lines = |value: &Value| -> Option<Vec<String>> {
        value
            .get("lines")?
            .as_array()?
            .iter()
            .map(|line| line.as_str().map(str::to_owned))
            .collect()
    };
    let (Some((_, _, newest)), Some(read_lines), Some(kept)) =
        (args.lines(), lines(read), lines(fitted))
    else {
        return fallback;
    };
    let marks = |text: &str| text.matches("[redacted").count();
    // The kept lines are the read's lines at one end, one for one.
    let offset = if newest {
        read_lines.len().saturating_sub(kept.len())
    } else {
        0
    };
    let in_lines: usize = kept
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let before = read_lines.get(offset + index).map_or(0, |line| marks(line));
            marks(line).saturating_sub(before)
        })
        .sum();
    let others = |value: &Value| -> usize {
        value.as_object().map_or(0, |object| {
            object
                .iter()
                .filter(|(key, _)| {
                    !matches!(
                        key.as_str(),
                        "lines"
                            | super::redaction::CONTEXT_BEFORE
                            | super::redaction::CONTEXT_AFTER
                    )
                })
                .map(|(key, value)| marks(key) + marks(&canonical(value)))
                .sum()
        })
    };
    in_lines + others(fitted).saturating_sub(others(read))
}

/// Holds a redacted result to its tool's limits; see the module's documentation.
pub fn fit(args: &Args, mut result: Value) -> Result<Value, Unfit> {
    match args {
        Args::ServiceStatus { .. } => check_service(&result)?,
        Args::Read { .. } => check_version(&result)?,
        _ => {}
    }
    if let Some((most, bytes, newest)) = args.lines() {
        cut_lines(&mut result, most, bytes, newest)?;
    }
    if canonical(&result).len() > FIT_BUDGET {
        return Err(Unfit::TooLarge);
    }
    Ok(result)
}

/// A file range names the version it was read at: a token, not empty, nothing hidden.
fn check_version(result: &Value) -> Result<(), Unfit> {
    match result.get("version").and_then(Value::as_str) {
        Some(token)
            if !token.is_empty()
                && token.len() <= VERSION_MAX_BYTES
                && !token.chars().any(hidden) =>
        {
            Ok(())
        }
        _ => Err(Unfit::Shape),
    }
}

fn check_service(result: &Value) -> Result<(), Unfit> {
    let object = result.as_object().ok_or(Unfit::Shape)?;
    for (field, value) in object {
        let fits = match value {
            Value::String(text) => {
                text.len() <= SERVICE_FIELD_MAX_BYTES && !text.chars().any(hidden)
            }
            Value::Number(_) | Value::Bool(_) | Value::Null => true,
            Value::Array(_) | Value::Object(_) => false,
        };
        if !SERVICE_FIELDS.contains(&field.as_str()) || !fits {
            return Err(Unfit::Shape);
        }
    }
    Ok(())
}

/// A content result is an object whose `lines` are strings. Lines are dropped from the end that is
/// not kept until the count, the text and the encoding all fit; `omitted_lines` says how many.
fn cut_lines(result: &mut Value, most: u64, bytes: usize, newest: bool) -> Result<(), Unfit> {
    let lines = result
        .get("lines")
        .and_then(Value::as_array)
        .filter(|lines| lines.iter().all(Value::is_string))
        .ok_or(Unfit::Shape)?
        .clone();
    if result.get("omitted_lines").is_some() {
        return Err(Unfit::Shape);
    }
    let size = |line: &Value| line.as_str().map_or(0, |line| line.len() + 1);
    let mut kept: std::collections::VecDeque<Value> = lines.into();
    let mut text: usize = kept.iter().map(size).sum();
    let mut omitted = 0u64;
    let drop = |kept: &mut std::collections::VecDeque<Value>| {
        if newest {
            kept.pop_front()
        } else {
            kept.pop_back()
        }
    };
    while kept.len() as u64 > most || text > bytes {
        let line = drop(&mut kept).expect("over a limit means lines are left");
        text -= size(&line);
        omitted += 1;
    }
    let encoded = |line: &Value| canonical(line).len() + 1;
    let set = |result: &mut Value, kept: &std::collections::VecDeque<Value>, omitted: u64| {
        result["lines"] = Value::Array(kept.iter().cloned().collect());
        if omitted > 0 {
            result["omitted_lines"] = omitted.into();
        }
        canonical(result).len()
    };
    let mut length = set(result, &kept, omitted);
    // Each dropped line takes its encoding and a comma with it; the final length is measured.
    while length > FIT_BUDGET && !kept.is_empty() {
        while length > FIT_BUDGET
            && let Some(line) = drop(&mut kept)
        {
            length = length.saturating_sub(encoded(&line));
            omitted += 1;
        }
        length = set(result, &kept, omitted);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const ALL: [&str; 13] = super::super::executor::TOOLS;

    /// F2: every partial view says so, and nothing else does.
    #[test]
    fn the_report_says_how_partial_a_result_is() {
        let report = |mut value: Value, redacted: usize| {
            super::report(&mut value, redacted);
            value
        };
        for (partial, value) in [
            (false, json!({"lines": ["a"]})),
            (false, json!({"lines": ["a"], "omitted_lines": 0})),
            (true, json!({"lines": ["a"], "omitted_lines": 2})),
            (false, json!({"processes": [], "omitted": 0})),
            (true, json!({"processes": [], "omitted": 3})),
            (true, json!({"path": "/", "entries": [], "more": true})),
            (false, json!({"path": "/", "entries": [], "total": 0})),
            (
                true,
                json!({"path": "/", "entries": [], "total": 1, "unreadable": 1}),
            ),
        ] {
            let reported = report(value.clone(), 2);
            assert_eq!(reported["truncated"], json!(partial), "{value}");
            assert_eq!(reported["redacted"], json!(2), "{value}");
        }
        assert_eq!(
            report(json!(["not an object"]), 1),
            json!(["not an object"])
        );
    }

    /// F2: content is counted in the lines sent, at the end the tool keeps, and a mark the
    /// server wrote itself is not counted; a result without lines keeps the redactor's count.
    #[test]
    fn redactions_are_counted_in_what_is_sent() {
        let logs = Args::Logs {
            unit: None,
            lines: 2,
            errors_only: false,
        };
        let read = json!({"lines": ["k3y 1", "k3y 2", "[redacted] by the server", "k3y 4"]});
        let fitted = json!({
            "lines": ["[redacted] by the server", "[redacted:known] 4"],
            "omitted_lines": 2,
        });
        assert_eq!(visible_redactions(&logs, &read, &fitted, 3), 1);
        let file = Args::Read {
            path: "/a".into(),
            start: 1,
            end: 2,
        };
        let fitted = json!({
            "lines": ["[redacted:known] 1", "[redacted:known] 2"],
            "omitted_lines": 2,
            "version": "v1",
        });
        assert_eq!(visible_redactions(&file, &read, &fitted, 3), 2);
        assert_eq!(
            visible_redactions(
                &Args::Disks,
                &json!({"disks": []}),
                &json!({"disks": []}),
                5
            ),
            5
        );
    }

    fn valid(tool: &str) -> Value {
        match tool {
            "arcnix.server.service_status" => json!({"unit": "nginx.service"}),
            "arcnix.files.list" => json!({"path": "/etc/nginx"}),
            "arcnix.files.read" => json!({"path": "/etc/nginx/nginx.conf"}),
            "arcnix.terminal.read" => json!({"tab": "tab-1"}),
            "arcnix.command.draft" => {
                json!({"command": "systemctl status nginx", "reason": "To see why it stopped."})
            }
            "arcnix.task.propose" => json!({
                "name": "Archive old logs",
                "purpose": "Compress application logs older than 30 days.",
                "script": "set -eu\nfind /var/log/app -name '*.log' -mtime +30 -exec gzip {} +",
            }),
            "arcnix.server.run" => json!({
                "command": "systemctl restart nginx",
                "reason": "It stopped after the certificate was renewed.",
            }),
            "arcnix.files.edit" => json!({
                "path": "/etc/nginx/nginx.conf",
                "version": "v2.00.ff",
                "edits": [{"current": "listen 80;", "replacement": "listen 8080;"}],
                "reason": "The port is taken.",
            }),
            _ => json!({}),
        }
    }

    /// A command: one line, with a bounded time, and an administrator flag that is false unless
    /// given.
    #[test]
    fn a_command_is_one_bounded_line() {
        let with = |field: &str, value: Value| {
            let mut args = valid("arcnix.server.run");
            args[field] = value;
            parse("arcnix.server.run", &args)
        };
        assert_eq!(
            with("command", json!("  echo 'a  b' \\ ")),
            Ok(Args::Run {
                command: "  echo 'a  b' \\ ".into(),
                reason: "It stopped after the certificate was renewed.".into(),
                administrator: false,
                timeout_secs: RUN_SECS_DEFAULT,
            })
        );
        for refused in [
            "a\nb",
            "a\rb",
            "a\0b",
            "a\tb",
            "\u{1b}[2J",
            "echo \u{202E}txt.exe",
            "rm\u{200B} -rf",
        ] {
            let refused = with("command", json!(refused));
            assert_eq!(refused, Err(Invalid::Characters("command")));
        }
        assert_eq!(with("command", json!(" ")), Err(Invalid::Empty("command")));
        assert!(with("command", json!("x".repeat(COMMAND_MAX_BYTES))).is_ok());
        let long = with("command", json!("x".repeat(COMMAND_MAX_BYTES + 1)));
        assert_eq!(long, Err(Invalid::TooLong("command")));
        for seconds in [0, RUN_SECS_MAX + 1] {
            let refused = with("timeout_secs", json!(seconds));
            assert_eq!(refused, Err(Invalid::Range("timeout_secs")));
        }
        let missing = parse("arcnix.server.run", &json!({"command": "uptime"}));
        assert_eq!(missing, Err(Invalid::Missing("reason")));
    }

    /// Each tool takes its documented arguments, and nothing else: no server selector, no field of
    /// another tool.
    #[test]
    fn unknown_fields_and_server_selectors_are_refused() {
        for tool in ALL {
            assert_eq!(parse(tool, &valid(tool)).map(|args| args.tool()), Ok(tool));
            for field in ["server", "server_id", "host", "target", "path_or_unit"] {
                let mut args = valid(tool);
                args[field] = json!("web-02");
                assert_eq!(
                    parse(tool, &args),
                    Err(Invalid::Unknown(field.into())),
                    "{tool}"
                );
            }
        }
        assert_eq!(
            parse("arcnix.server.reboot", &json!({})),
            Err(Invalid::UnknownTool)
        );
        assert_eq!(
            parse("arcnix.server.processes", &json!([])),
            Err(Invalid::NotAnObject)
        );
    }

    /// Identifiers are typed, not empty, within their limits and free of hidden characters.
    #[test]
    fn identifiers_are_checked() {
        let cases: [(&str, Value, Invalid); 16] = [
            (
                "arcnix.server.service_status",
                json!({}),
                Invalid::Missing("unit"),
            ),
            (
                "arcnix.server.service_status",
                json!({"unit": ""}),
                Invalid::Empty("unit"),
            ),
            (
                "arcnix.server.service_status",
                json!({"unit": "  "}),
                Invalid::Empty("unit"),
            ),
            (
                "arcnix.server.service_status",
                json!({"unit": 7}),
                Invalid::Type("unit"),
            ),
            (
                "arcnix.server.service_status",
                json!({"unit": "--all"}),
                Invalid::Characters("unit"),
            ),
            (
                "arcnix.server.service_status",
                json!({"unit": "a b"}),
                Invalid::Characters("unit"),
            ),
            (
                "arcnix.server.service_status",
                json!({"unit": "a;id"}),
                Invalid::Characters("unit"),
            ),
            (
                "arcnix.server.service_status",
                json!({"unit": "a".repeat(257)}),
                Invalid::TooLong("unit"),
            ),
            (
                "arcnix.server.logs",
                json!({"unit": ""}),
                Invalid::Empty("unit"),
            ),
            (
                "arcnix.files.list",
                json!({"path": "etc"}),
                Invalid::NotAbsolute("path"),
            ),
            (
                "arcnix.files.list",
                json!({"path": "/etc\n/passwd"}),
                Invalid::Characters("path"),
            ),
            (
                "arcnix.files.list",
                json!({"path": format!("/{}", "a".repeat(4096))}),
                Invalid::TooLong("path"),
            ),
            (
                "arcnix.files.read",
                json!({"path": null}),
                Invalid::Type("path"),
            ),
            (
                "arcnix.terminal.read",
                json!({"tab": ""}),
                Invalid::Empty("tab"),
            ),
            (
                "arcnix.terminal.read",
                json!({"lines": 5}),
                Invalid::Missing("tab"),
            ),
            (
                "arcnix.terminal.read",
                json!({"tab": "t\u{202E}1"}),
                Invalid::Characters("tab"),
            ),
        ];
        for (tool, args, problem) in cases {
            assert_eq!(parse(tool, &args), Err(problem), "{tool} {args}");
        }
        assert_eq!(
            parse(
                "arcnix.server.service_status",
                &json!({"unit": "getty@tty1.service"})
            ),
            Ok(Args::ServiceStatus {
                unit: "getty@tty1.service".into()
            })
        );
        assert_eq!(
            parse("arcnix.files.list", &json!({"path": "/srv/my site"})),
            Ok(Args::List {
                path: "/srv/my site".into()
            })
        );
    }

    /// Ranges are inclusive, with the documented defaults and limits.
    #[test]
    fn ranges_have_documented_defaults_and_inclusive_bounds() {
        let read = |mut args: Value| {
            args["path"] = json!("/f");
            parse("arcnix.files.read", &args)
        };
        let range = |start, end| {
            Ok(Args::Read {
                path: "/f".into(),
                start,
                end,
            })
        };
        assert_eq!(read(json!({})), range(1, FILE_LINES_DEFAULT));
        assert_eq!(
            read(json!({"start": 41})),
            range(41, 41 + FILE_LINES_DEFAULT - 1)
        );
        assert_eq!(read(json!({"start": 7, "end": 7})), range(7, 7));
        assert_eq!(
            read(json!({"end": FILE_LINES_MAX})),
            range(1, FILE_LINES_MAX)
        );
        assert_eq!(
            read(json!({"end": FILE_LINES_MAX + 1})),
            Err(Invalid::Range("end"))
        );
        assert_eq!(
            read(json!({"start": 10, "end": 9})),
            Err(Invalid::Range("end"))
        );
        assert_eq!(read(json!({"start": 0})), Err(Invalid::Range("start")));
        assert_eq!(read(json!({"start": -1})), Err(Invalid::Range("start")));
        assert_eq!(read(json!({"start": 1.5})), Err(Invalid::Type("start")));
        assert_eq!(read(json!({"start": "1"})), Err(Invalid::Type("start")));
        assert_eq!(
            read(json!({"start": u64::MAX})),
            range(u64::MAX, u64::MAX),
            "no overflow"
        );

        let logs = |args: Value| parse("arcnix.server.logs", &args);
        assert_eq!(
            logs(json!({})),
            Ok(Args::Logs {
                unit: None,
                lines: LOG_LINES_DEFAULT,
                errors_only: false,
            })
        );
        assert_eq!(
            logs(json!({"lines": 1})),
            Ok(Args::Logs {
                unit: None,
                lines: 1,
                errors_only: false,
            })
        );
        assert_eq!(
            logs(json!({"lines": LOG_LINES_MAX})),
            Ok(Args::Logs {
                unit: None,
                lines: LOG_LINES_MAX,
                errors_only: false,
            })
        );
        assert_eq!(
            logs(json!({"unit": "nginx.service", "errors_only": true})),
            Ok(Args::Logs {
                unit: Some("nginx.service".into()),
                lines: LOG_LINES_DEFAULT,
                errors_only: true,
            })
        );
        assert_eq!(
            logs(json!({"errors_only": "yes"})),
            Err(Invalid::Type("errors_only"))
        );
        assert_eq!(logs(json!({"lines": 0})), Err(Invalid::Range("lines")));
        assert_eq!(
            logs(json!({"lines": LOG_LINES_MAX + 1})),
            Err(Invalid::Range("lines"))
        );

        let terminal =
            |lines: Value| parse("arcnix.terminal.read", &json!({"tab": "t", "lines": lines}));
        assert_eq!(
            terminal(json!(TERMINAL_LINES_MAX)),
            Ok(Args::Terminal {
                tab: "t".into(),
                lines: TERMINAL_LINES_MAX
            })
        );
        assert_eq!(
            terminal(json!(TERMINAL_LINES_MAX + 1)),
            Err(Invalid::Range("lines"))
        );
        assert_eq!(
            parse("arcnix.terminal.read", &json!({"tab": "t"})),
            Ok(Args::Terminal {
                tab: "t".into(),
                lines: TERMINAL_LINES_DEFAULT
            })
        );
    }

    /// A command draft is one line without control or invisible characters, within 8 KiB.
    #[test]
    fn command_drafts_are_one_control_free_line() {
        let draft = |command: &str| {
            parse(
                "arcnix.command.draft",
                &json!({"command": command, "reason": "why"}),
            )
        };
        assert!(draft("journalctl -u nginx --since today").is_ok());
        assert!(draft(&"x".repeat(COMMAND_MAX_BYTES)).is_ok());
        for command in [
            "ls\nrm -rf /tmp/x",
            "ls\r",
            "ls\tx",
            "printf '\u{1b}[2J'",
            "a\u{0}b",
            "echo \u{202E}txt.exe",
            "rm\u{200B} -rf",
            "\u{FEFF}ls",
        ] {
            assert_eq!(
                draft(command),
                Err(Invalid::Characters("command")),
                "{command:?}"
            );
        }
        assert_eq!(draft(" "), Err(Invalid::Empty("command")));
        assert_eq!(
            draft(&"x".repeat(COMMAND_MAX_BYTES + 1)),
            Err(Invalid::TooLong("command"))
        );
        assert_eq!(
            parse(
                "arcnix.command.draft",
                &json!({"command": "ls", "reason": "a\nb"})
            ),
            Err(Invalid::Characters("reason"))
        );
        assert_eq!(
            parse("arcnix.command.draft", &json!({"command": "ls"})),
            Err(Invalid::Missing("reason"))
        );
    }

    /// A task proposal: a one-line name and purpose, a multiline script whose only controls are
    /// line feeds and tabs, and an optional administrator flag that is false unless given.
    #[test]
    fn task_proposals_take_a_multiline_script_and_nothing_hidden() {
        let task = |args: Value| parse("arcnix.task.propose", &args);
        let with = |field: &str, value: Value| {
            let mut args = valid("arcnix.task.propose");
            args[field] = value;
            task(args)
        };
        let script = "#!/bin/sh\nset -eu\n\tfind /var/log/app -mtime +30 \\\n\t  -exec gzip {} +\n";
        assert_eq!(
            with("script", json!(script)),
            Ok(Args::Task {
                name: "Archive old logs".into(),
                purpose: "Compress application logs older than 30 days.".into(),
                script: script.into(),
                administrator: false,
            })
        );
        assert!(matches!(
            with("administrator", json!(true)),
            Ok(Args::Task {
                administrator: true,
                ..
            })
        ));
        assert!(with("script", json!("x".repeat(SCRIPT_MAX_BYTES))).is_ok());
        assert_eq!(
            with("script", json!("x".repeat(SCRIPT_MAX_BYTES + 1))),
            Err(Invalid::TooLong("script"))
        );
        for hidden in [
            "ls\r\nrm x",
            "ls\r",
            "printf '\u{1b}[2J'",
            "a\u{0}b",
            "echo \u{202E}txt.exe",
            "rm\u{200B} -rf",
            "\u{FEFF}ls",
            "a\u{7f}b",
            "rm -rf {{path}}",
            "docker inspect --format '{{.State}}' web",
        ] {
            assert_eq!(
                with("script", json!(hidden)),
                Err(Invalid::Characters("script")),
                "{hidden:?}"
            );
        }
        for blank in ["", " ", "\n\t\n"] {
            assert_eq!(with("script", json!(blank)), Err(Invalid::Empty("script")));
        }
        assert_eq!(with("script", json!(["ls"])), Err(Invalid::Type("script")));
        assert_eq!(
            with("administrator", json!("yes")),
            Err(Invalid::Type("administrator"))
        );
        assert_eq!(
            with("name", json!("two\nlines")),
            Err(Invalid::Characters("name"))
        );
        assert_eq!(
            with("name", json!("x".repeat(TASK_NAME_MAX_BYTES + 1))),
            Err(Invalid::TooLong("name"))
        );
        assert_eq!(
            with("purpose", json!("x".repeat(REASON_MAX_BYTES + 1))),
            Err(Invalid::TooLong("purpose"))
        );
        for field in ["name", "purpose", "script"] {
            let mut args = valid("arcnix.task.propose");
            args.as_object_mut().unwrap().remove(field);
            assert_eq!(task(args), Err(Invalid::Missing(field)), "{field}");
        }
        // A proposal takes no credential, schedule or target of any kind.
        for field in ["password", "sudo_password", "schedule", "targets", "run"] {
            assert_eq!(
                with(field, json!("x")),
                Err(Invalid::Unknown(field.into())),
                "{field}"
            );
        }
    }

    /// An edit names passages only: no whole content, no other server, nothing it does not declare.
    /// Its texts may be of any length up to the runtime's limit on all arguments.
    #[test]
    fn an_edit_is_a_list_of_passages() {
        let tool = "arcnix.files.edit";
        let with = |field: &str, value: Value| {
            let mut args = valid(tool);
            args[field] = value;
            parse(tool, &args)
        };
        let one = |current: Value, replacement: Value| {
            with(
                "edits",
                json!([{"current": current, "replacement": replacement}]),
            )
        };
        let Ok(Args::Edit {
            edits,
            administrator,
            ..
        }) = one(json!("a\n\tb"), json!(""))
        else {
            panic!("lines, tabs and deleting are fine")
        };
        assert!(!administrator, "only when it says so");
        let asked = with("administrator", json!(true));
        assert!(matches!(
            asked,
            Ok(Args::Edit {
                administrator: true,
                ..
            })
        ));
        assert_eq!(
            (edits[0].current.as_str(), edits[0].replacement.as_str()),
            ("a\n\tb", "")
        );
        assert!(
            one(json!("a\u{202E}"), json!("b")).is_ok(),
            "the card shows it"
        );
        for (result, invalid) in [
            (one(json!(""), json!("x")), Invalid::Empty("current")),
            (
                one(json!("a\r\nb"), json!("x")),
                Invalid::Characters("current"),
            ),
            (
                one(json!("a"), json!("x\0")),
                Invalid::Characters("replacement"),
            ),
            (one(json!(1), json!("x")), Invalid::Type("current")),
            (one(json!("a"), Value::Null), Invalid::Type("replacement")),
            (with("edits", json!([])), Invalid::Range("edits")),
            (with("edits", json!("text")), Invalid::Type("edits")),
            (with("edits", json!(["text"])), Invalid::Type("edits")),
            (
                with("edits", json!([{"current": "a"}])),
                Invalid::Missing("replacement"),
            ),
            (
                with(
                    "edits",
                    json!([{"current": "a", "replacement": "b", "all": true}]),
                ),
                Invalid::Unknown("all".into()),
            ),
            (
                with("path", json!("etc/passwd")),
                Invalid::NotAbsolute("path"),
            ),
            (
                with("path", json!("/etc/a\nb")),
                Invalid::Characters("path"),
            ),
            (
                with("content", json!("all of it")),
                Invalid::Unknown("content".into()),
            ),
            (
                with("administrator", json!("yes")),
                Invalid::Type("administrator"),
            ),
            (
                with("sudo_password", json!("x")),
                Invalid::Unknown("sudo_password".into()),
            ),
        ] {
            assert_eq!(result, Err(invalid));
        }
        let many = |n: usize| {
            let edit = json!({"current": "a", "replacement": "b"});
            with("edits", vec![edit; n].into())
        };
        assert!(many(EDITS_MAX).is_ok());
        assert_eq!(many(EDITS_MAX + 1), Err(Invalid::Range("edits")));
        // To the byte, as the runtime counts them.
        let empty = canonical(&{
            let mut args = valid(tool);
            args["edits"] = json!([{"current": "a", "replacement": ""}]);
            args
        });
        let room = EDIT_ARGS_MAX_BYTES - empty.len();
        assert!(one(json!("a"), json!("x".repeat(room))).is_ok());
        let over = one(json!("a"), json!("x".repeat(room + 1)));
        assert_eq!(over, Err(Invalid::TooLong("edits")));
        for field in ["path", "version", "edits", "reason"] {
            let mut args = valid(tool);
            args.as_object_mut().unwrap().remove(field);
            assert_eq!(parse(tool, &args), Err(Invalid::Missing(field)));
        }
    }

    fn lines(n: usize, width: usize) -> Value {
        json!({"lines": (0..n).map(|i| format!("{i:0width$}")).collect::<Vec<_>>()})
    }

    /// Results hold to the count asked for and the byte limits: logs and terminals keep the newest
    /// lines, a file range its first ones, and the cut is stated.
    #[test]
    fn results_keep_to_line_and_byte_limits() {
        let logs = Args::Logs {
            unit: None,
            lines: 3,
            errors_only: false,
        };
        let kept = fit(&logs, lines(5, 2)).unwrap();
        assert_eq!(
            kept,
            json!({"lines": ["02", "03", "04"], "omitted_lines": 2})
        );
        assert_eq!(
            fit(&logs, lines(3, 2)).unwrap(),
            lines(3, 2),
            "nothing cut, nothing said"
        );

        let read = Args::Read {
            path: "/f".into(),
            start: 1,
            end: 3,
        };
        let mut file = lines(5, 2);
        file["version"] = json!("v7");
        assert_eq!(
            fit(&read, file).unwrap(),
            json!({"lines": ["00", "01", "02"], "omitted_lines": 2, "version": "v7"})
        );
        // A file range without a usable version token is not sent.
        let tokens = [
            None,
            Some(json!("")),
            Some(json!(7)),
            Some(json!("v\n1")),
            Some(json!("x".repeat(VERSION_MAX_BYTES + 1))),
        ];
        for token in tokens {
            let mut file = lines(2, 2);
            if let Some(token) = token {
                file["version"] = token;
            }
            assert_eq!(fit(&read, file), Err(Unfit::Shape));
        }

        // 200 lines of 99 bytes: 20,000 bytes of text, more than a terminal's 16 KiB.
        let terminal = Args::Terminal {
            tab: "t".into(),
            lines: TERMINAL_LINES_MAX,
        };
        let kept = fit(&terminal, lines(200, 99)).unwrap();
        let text: usize = kept["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_str().unwrap().len() + 1)
            .sum();
        assert!(text <= TERMINAL_MAX_BYTES);
        assert_eq!(
            kept["lines"].as_array().unwrap().len(),
            TERMINAL_MAX_BYTES / 100
        );
        assert_eq!(
            kept["lines"][0],
            json!(format!("{:099}", 200 - TERMINAL_MAX_BYTES / 100))
        );

        // Escaping makes the encoding longer than the text: the result limit still holds.
        let quotes = json!({"lines": vec!["\"".repeat(200); 400]});
        let kept = fit(
            &Args::Logs {
                unit: None,
                lines: 500,
                errors_only: false,
            },
            quotes,
        )
        .unwrap();
        assert!(canonical(&kept).len() <= FIT_BUDGET);
        assert!(kept["omitted_lines"].as_u64().unwrap() > 0);

        // Not the shape of a content result.
        for result in [
            json!({"content": "x"}),
            json!({"lines": [1]}),
            json!({"lines": ["a"], "omitted_lines": 0}),
            json!("x"),
        ] {
            assert_eq!(fit(&logs, result), Err(Unfit::Shape));
        }
        // Metadata is never cut: too large is refused.
        let huge = json!({"processes": vec!["x".repeat(100); 1_000]});
        assert_eq!(fit(&Args::Processes, huge), Err(Unfit::TooLarge));
    }

    /// A service's status is only its structured fields.
    #[test]
    fn service_status_is_structured_fields_only() {
        let status = Args::ServiceStatus {
            unit: "nginx.service".into(),
        };
        let good = json!({"unit": "nginx.service", "load_state": "loaded", "active_state": "failed",
            "sub_state": "failed", "unit_file_state": "enabled", "since": "2026-12-16T08:00:00Z",
            "main_pid": null, "exit_status": 1});
        assert_eq!(fit(&status, good.clone()), Ok(good));
        for result in [
            json!({"description": "A web server"}),
            json!({"active_state": "failed", "log": ["line"]}),
            json!({"active_state": {"nested": true}}),
            json!({"active_state": "failed\nexposed"}),
            json!({"active_state": "x".repeat(SERVICE_FIELD_MAX_BYTES + 1)}),
            json!(["loaded"]),
        ] {
            assert_eq!(fit(&status, result), Err(Unfit::Shape));
        }
    }

    /// What the provider is told and what is checked are the same: the declared properties are the
    /// fields parsed, none selects a server, and the stated limits are the enforced ones.
    #[test]
    fn declarations_state_the_checked_fields_and_limits() {
        let tools = ALL
            .iter()
            .map(|tool| {
                (
                    (*tool).to_owned(),
                    super::super::executor::ToolClass::Metadata,
                )
            })
            .collect();
        let params = super::super::session::register_params(
            "S",
            &tools,
            super::super::locals::Place::Server,
        );
        for declaration in params["tools"].as_array().unwrap() {
            let tool = declaration["name"].as_str().unwrap();
            let schema = &declaration["input_schema"];
            assert_eq!(schema["additionalProperties"], json!(false), "{tool}");
            let properties: Vec<&str> = schema["properties"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            let mut fields = declared(tool).unwrap().to_vec();
            fields.sort_unstable();
            assert_eq!(properties, fields, "{tool}");
            assert!(
                !properties
                    .iter()
                    .any(|p| p.contains("server") || p.contains("host"))
            );
        }
        let property = |tool: &str, field: &str| {
            params["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|declaration| declaration["name"] == tool)
                .unwrap()["input_schema"]["properties"][field]
                .clone()
        };
        let logs = property("arcnix.server.logs", "lines");
        assert_eq!(
            (logs["maximum"].as_u64(), logs["default"].as_u64()),
            (Some(LOG_LINES_MAX), Some(LOG_LINES_DEFAULT))
        );
        let terminal = property("arcnix.terminal.read", "lines");
        assert_eq!(
            (terminal["maximum"].as_u64(), terminal["default"].as_u64()),
            (Some(TERMINAL_LINES_MAX), Some(TERMINAL_LINES_DEFAULT))
        );
        let command = property("arcnix.command.draft", "command");
        assert_eq!(
            command["maxLength"].as_u64(),
            Some(COMMAND_MAX_BYTES as u64)
        );
        let script = property("arcnix.task.propose", "script");
        assert_eq!(script["maxLength"].as_u64(), Some(SCRIPT_MAX_BYTES as u64));
        let name = property("arcnix.task.propose", "name");
        assert_eq!(name["maxLength"].as_u64(), Some(TASK_NAME_MAX_BYTES as u64));
        let end = property("arcnix.files.read", "end");
        assert!(
            end["description"]
                .as_str()
                .unwrap()
                .contains(&format!("start + {}", FILE_LINES_DEFAULT - 1))
        );
    }
}
