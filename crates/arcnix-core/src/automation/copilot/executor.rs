//! The disclosure executor: Arcnix's answers to `peer/tool/call` for the M1 tools.
//!
//! The rules (design: Data disclosure, Execution contract, Revalidation; Revisions 4.4 and 4.5):
//!
//! - **Validation before a claim.** A call whose identity fields are missing or of the wrong type
//!   is refused before anything is claimed, asked or read. A call from a connection that is no
//!   longer current is not answered at all.
//! - **One answer per occurrence.** A call is claimed by its `call_id` and by its occurrence:
//!   session, turn, tool call and argument digest. A repeated delivery gets a receipt, never the
//!   content again.
//! - **Targeting.** The call's own session decides the server identity, registration and
//!   permission; nothing else does.
//! - **One frozen result.** A content call is read once, redacted and frozen as a snapshot before
//!   the card opens. What Allow sends is that snapshot, checked against its digest, whatever
//!   happens to the source meanwhile. A read that fails asks nothing.
//! - **Revalidation in the step that sends.** Sending revalidates the whole binding: the runtime
//!   connection, the SSH connection generation of the call's server identity, the server and
//!   account, the settings revision, the recipient, the registration, the permission and the card's
//!   deadline. It happens under the lock every change takes, so a change either comes first and
//!   nothing is sent, or waits until the result is written.
//! - **A re-run is bound once (design: Re-run path, stage 2).** A content call that arrives without
//!   `confirm_required` follows the runtime's own approval to repeat it. It is read only when the
//!   person allowed that repeat on a re-run card, matched by connection, session, turn, tool call,
//!   tool and argument digest, and each allowed repeat binds one call. Any other is refused. What
//!   it reads still opens its own card.
//! - **Changes void their own work.** A removed tool, a lost or replaced SSH connection, or new
//!   settings answer the affected open cards at once. Cards of other servers are untouched.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

pub use super::args::Args;
use super::args::{self, Unfit};
use super::canonical::{args_digest, canonical, digest};
use super::names::{Services, Unresolved};
use super::redaction::{Ambiguous, Redactor};
use crate::files::text_files::Version;

mod runs;
pub use runs::{
    Approval, Approved, Asks, Authority, Commands, Doubt, OUTPUT_TAIL, Output, Password, Privilege,
    RUN_DECISION, RUN_PREPARE, Run, RunCard, RunEnd, RunGate, RunTicket, SAVE_TIME, Submission,
    Work,
};

/// The window of a call that names none: the registration's `call_timeout_ms`.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_millis(180_000);
/// Kept free at the end of a call's window to report the result (design: Deadlines).
pub const REPORT_MARGIN: Duration = Duration::from_secs(10);
/// The least time assumed between Octos's dispatch and Arcnix's receipt of a call.
pub const TRANSPORT_ALLOWANCE: Duration = Duration::from_secs(2);

/// How long a metadata read may take, from the call's receipt (design: "Executors still stop
/// metadata reads after 30 seconds"). Capped by the call's own window.
pub const READ_METADATA: Duration = Duration::from_secs(30);
/// How long a content read may take, from the call's receipt (owner decision D3). Capped so that
/// at least [`MIN_DECISION`] is left for the card.
pub const READ_CONTENT: Duration = Duration::from_secs(60);
/// The least time a consent card is left for the person (owner decision D4). A content call that
/// cannot be read with this much left is refused as `insufficient_time`, unread.
pub const MIN_DECISION: Duration = Duration::from_secs(30);

/// Host tool calls a turn may make (design: Limits enforced by Arcnix). Later ones are refused
/// with `limit_reached`, unread.
pub const TURN_MAX_CALLS: u32 = 24;
/// Result bytes a turn may receive, measured on the compact encoding sent. A result that would go
/// past it is refused with `limit_reached`, and no card asks for it.
pub const TURN_MAX_RESULT_BYTES: usize = 512 * 1024;

/// The tools M1 registers.
pub const M1_TOOLS: [&str; 10] = [
    "arcnix.context.get",
    "arcnix.server.processes",
    "arcnix.server.services",
    "arcnix.server.service_status",
    "arcnix.server.disks",
    "arcnix.files.list",
    "arcnix.server.logs",
    "arcnix.files.read",
    "arcnix.terminal.read",
    "arcnix.command.draft",
];

/// Every tool Arcnix answers: M1's, M2a's task proposal, M2b's command and M2c's file edit. A
/// session registers those of [`super::servers::tools`].
pub const TOOLS: [&str; 13] = [
    M1_TOOLS[0],
    M1_TOOLS[1],
    M1_TOOLS[2],
    M1_TOOLS[3],
    M1_TOOLS[4],
    M1_TOOLS[5],
    M1_TOOLS[6],
    M1_TOOLS[7],
    M1_TOOLS[8],
    M1_TOOLS[9],
    super::servers::TASK_TOOL,
    super::servers::RUN_TOOL,
    super::servers::EDIT_TOOL,
];

/// How a permitted tool is gated in a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolClass {
    /// Structured metadata, and names and paths while the server sends them automatically.
    Metadata,
    /// Content: asks each time, with the exact redacted snapshot.
    Content,
    /// A draft card in the panel, or a task proposal; nothing runs.
    Draft,
    /// A change to the server, made once the person approved exactly it: a command (M2b) or a file
    /// edit (M2c).
    Change,
}

/// A server identity and the SSH connection it is reached through.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Identity {
    pub server: String,
    pub account: String,
    /// The identity's SSH connection generation, or `None` while it is disconnected.
    pub ssh_generation: Option<u64>,
    /// The server identity that connection authenticated (see [`super::servers::authenticated`]),
    /// or `None` while it is disconnected. It is `Some` only while it equals the saved identity:
    /// reads are bound to it, and a connection authenticated for another never serves them.
    pub authenticated: Option<super::servers::Identity>,
}

impl Identity {
    /// Whether reads may go through its connection: connected, as the identity saved now.
    pub fn connected(&self) -> bool {
        self.ssh_generation.is_some() && self.authenticated.is_some()
    }
}

/// A session's tool registration, on the runtime connection that made it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Registration {
    pub generation: u64,
    pub version: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionState {
    pub identity: Identity,
    pub registration: Option<Registration>,
    /// The permitted tools and their gating.
    pub tools: BTreeMap<String, ToolClass>,
}

/// Everything a call is checked against. It changes only through the executor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Context {
    /// The current runtime connection.
    pub generation: u64,
    /// Set when the current connection is being replaced.
    pub retired: bool,
    pub revision: u64,
    pub recipient: String,
    pub sessions: HashMap<String, SessionState>,
}

/// The error kinds the model sees as `host:<kind>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    NotConnected,
    IdentityChanged,
    RecipientChanged,
    ConfigChanged,
    StaleRegistration,
    NotPermitted,
    Declined,
    Expired,
    NotApproved,
    /// The call frame or its arguments are malformed.
    InvalidArgs,
    /// The result does not fit the result limit.
    TooLarge,
    /// The turn used its calls or result bytes.
    LimitReached,
    Failed,
    Cancelled,
    /// The read did not finish within its deadline.
    Timeout,
    /// Too little of the call's window is left for the person to decide.
    InsufficientTime,
    /// The range asked for cuts through a secret, and nothing else would be left of it.
    AmbiguousRange,
    /// The server's SSH connection runs no commands (a Git-only host): asking again cannot help.
    NoShell,
    /// The server's SSH connection offers no file access (SFTP): asking again cannot help.
    NoFiles,
    /// A command did not run.
    NotRun,
    /// The account cannot run commands as administrator.
    SudoUnavailable,
    /// Nothing runs as administrator on this computer.
    NoAdministrator,
    /// Another command still runs on this computer, where one runs at a time.
    Busy,
    /// The server has no Python 3 to save a file with.
    NoHelper,
    /// The file has another hard link, which a save would cut off.
    HardLinked,
    /// The file has attributes, flags or special permissions that a save would lose.
    Attributes,
    /// The file system may not show who can open the file, so a save could change that unseen.
    FileSystem,
    /// A command was sent, and its result is not known.
    OutcomeUnknown,
    /// The file is not the version the model read, or is no longer there.
    Conflict,
    /// A passage of an edit is not in the file exactly once, or two of them overlap.
    NoMatch,
    /// A replacement would write the mark that stands for text Arcnix hid.
    RedactedText,
    /// The file is not text that can be edited.
    NotText,
    /// The change is too large to show whole, or makes the file too long.
    ChangeTooLarge,
    /// An edit was not saved, and the file is as it was.
    NotSaved,
    /// An edit was not saved: the file's mode, owner, group or attributes would not have been kept.
    AccessNotKept,
    /// An edit may have been saved: its result is not known.
    SaveUnknown,
    /// The file has the approved content, and not the mode, owner, group and attributes it had.
    AccessDiffers,
    /// A concealed name in the arguments that Arcnix cannot fill in (see [`super::names`]).
    UnknownName,
}
impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotConnected => "not_connected",
            Self::IdentityChanged => "identity_changed",
            Self::RecipientChanged => "recipient_changed",
            Self::ConfigChanged => "config_changed",
            Self::StaleRegistration => "stale_registration",
            Self::NotPermitted => "not_permitted",
            Self::Declined => "declined",
            Self::Expired => "expired",
            Self::NotApproved => "not_approved",
            Self::InvalidArgs => "invalid_args",
            Self::TooLarge => "too_large",
            Self::LimitReached => "limit_reached",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::InsufficientTime => "insufficient_time",
            Self::AmbiguousRange => "ambiguous_range",
            Self::NoShell => "shell_unavailable",
            Self::NoFiles => "sftp_unavailable",
            Self::NotRun => "not_run",
            Self::SudoUnavailable => "sudo_unavailable",
            Self::NoAdministrator => "administrator_unavailable",
            Self::Busy => "busy",
            Self::NoHelper => "python_unavailable",
            Self::HardLinked => "hard_linked",
            Self::Attributes => "special_attributes",
            Self::FileSystem => "unsupported_file_system",
            Self::OutcomeUnknown | Self::SaveUnknown => "outcome_unknown",
            Self::Conflict => "conflict",
            Self::NoMatch => "no_match",
            Self::RedactedText => "redacted_text",
            Self::NotText => "not_text",
            Self::ChangeTooLarge => "too_large",
            Self::NotSaved => "not_saved",
            Self::AccessNotKept => "permissions_not_kept",
            Self::AccessDiffers => "saved_with_other_permissions",
            Self::UnknownName => "unknown_name",
        }
    }

    /// How a host's read error is answered: what the connection does not offer
    /// ([`super::server_reads::NO_SHELL`], [`super::server_reads::NO_FILES`]) as itself, any
    /// other as `failed`, whose text never leaves Arcnix.
    pub fn of_read(error: &str) -> Self {
        match error {
            super::server_reads::NO_SHELL => Self::NoShell,
            super::server_reads::NO_FILES => Self::NoFiles,
            super::local_runs::NO_ADMINISTRATOR => Self::NoAdministrator,
            super::local_runs::NO_COMMANDS => Self::NotPermitted,
            super::server_tools::NOT_EDITABLE => Self::NotText,
            _ => Self::Failed,
        }
    }

    /// The message sent with the kind. Arcnix writes every error message; server text never goes in
    /// one.
    pub fn message(self) -> &'static str {
        match self {
            Self::NotConnected => "The server is not connected in Arcnix.",
            Self::IdentityChanged => "The server or account of this conversation changed.",
            Self::RecipientChanged => "The provider of this conversation changed.",
            Self::ConfigChanged => "The copilot settings changed.",
            Self::StaleRegistration => "The tool registration changed; ask again.",
            Self::NotPermitted => "This tool is not permitted for this server.",
            Self::Declined => "The person declined.",
            Self::Expired => "The request expired before the person allowed it.",
            Self::NotApproved => "Arcnix did not approve this call.",
            Self::InvalidArgs => {
                "The arguments do not match the tool's declaration; check its limits and ask again."
            }
            Self::TooLarge => "The result is too large; ask for less.",
            Self::LimitReached => {
                "This turn reached Arcnix's limit of tool calls or result size; answer with what \
                 you have."
            }
            Self::Failed => "Arcnix could not read this; ask again.",
            Self::Cancelled => "The call was cancelled.",
            Self::Timeout => "Reading the server took too long; ask for less or try again.",
            Self::InsufficientTime => {
                "Too little time was left for the person to decide; ask again."
            }
            Self::AmbiguousRange => {
                "The range cuts through redacted text and holds nothing else; ask for a different \
                 range."
            }
            Self::NoShell => {
                "This server's SSH connection runs no commands (for example, a Git-only or \
                 SFTP-only account), so Arcnix cannot read its processes, services, disks or logs, \
                 or edit its files. Do not call those tools for it again; the tools that read files \
                 may still work."
            }
            Self::NoFiles => {
                "This server's SSH connection offers no file access (SFTP), so Arcnix cannot list \
                 or read its files. Do not call the file tools for it again."
            }
            Self::NotRun => "The command did not run: it was never sent to the server.",
            Self::SudoUnavailable => {
                "Nothing was done: this account could not become administrator on the server."
            }
            Self::NoAdministrator => {
                "The command did not run, and no approval was asked for: Arcnix runs nothing as \
                 administrator on this computer. Do not look for another way. If it is needed, \
                 suggest the command with arcnix_command_draft, for the person to run themselves."
            }
            Self::Busy => {
                "The command did not run: another approved command still runs on this computer. \
                 Wait until it ended. Running this one then needs a new approval."
            }
            Self::NoHelper => {
                "The change was not saved: Arcnix needs a Linux server with Python 3 in /usr/bin to \
                 save files. The file is as it was. Tell the person."
            }
            Self::HardLinked => {
                "The change was not saved: the file has another name (a hard link), which would \
                 keep the old content. The file is as it was. Tell the person."
            }
            Self::Attributes => {
                "The change was not saved: the file has special permissions, attributes or flags \
                 that would be lost. The file is as it was. Tell the person."
            }
            Self::FileSystem => {
                "The change was not saved: the file is on a file system, such as a network share, \
                 where Arcnix cannot make sure that who can open it stays the same. The file is as \
                 it was. Tell the person."
            }
            Self::OutcomeUnknown => {
                "The command was sent, but its result is not known: it may have run, or may still \
                 be running. Do not send it again. Tell the person, and suggest how to check what \
                 it did."
            }
            Self::Conflict => {
                "The file is not the version you read: it changed, or is gone. Nothing was changed. \
                 Read it again before you propose the change again."
            }
            Self::NoMatch => {
                "Nothing was changed: a passage is not in the file exactly once, or two passages \
                 overlap. Read those lines again, and copy each passage exactly, with enough of \
                 the lines around it."
            }
            Self::RedactedText => {
                "Nothing was changed: a replacement has a [redacted] mark, which stands for text \
                 Arcnix hid from you. Leave those lines out of the edit."
            }
            Self::NotText => {
                "This file cannot be edited: only UTF-8 text of at most 1 MiB with one kind of line \
                 ending can."
            }
            Self::ChangeTooLarge => {
                "Nothing was changed: the change is too large for the person to review at once, or \
                 the file would be over 1 MiB. Make a smaller change."
            }
            Self::NotSaved => {
                "The change was not saved: the file is as it was. Do not ask to save it as \
                 administrator instead unless the person asks for that."
            }
            Self::AccessNotKept => {
                "The change was not saved: the server could not keep the file's permissions, \
                 owner, group or access control list. The file is as it was. Do not send the same change again: tell the \
                 person."
            }
            Self::AccessDiffers => {
                "The file has the approved content, but its permissions, owner, group or access \
                 control list are not what they were. Do not send the change again, and do not try to repair it by \
                 yourself: tell the person to check the file."
            }
            Self::SaveUnknown => {
                "The change may have been saved: its result is not known. Do not send it again. \
                 Tell the person to check the file."
            }
            Self::UnknownName => {
                "Arcnix cannot fill in a concealed- name in these arguments. List the services \
                 again and use a name from that list. If that fails too, ask the person for the \
                 name."
            }
        }
    }
}
impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A validated `peer/tool/call`.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    pub call_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub tool_call_id: String,
    pub name: String,
    pub args: Value,
    pub args_digest: String,
    pub tools_version: Option<i64>,
    pub confirm_required: bool,
    pub timeout: Duration,
}

/// The fields a malformed call frame lacks or carries with the wrong type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Malformed {
    pub fields: Vec<&'static str>,
    /// Both ids, when present: without them the refusal cannot be addressed.
    pub address: Option<(String, String)>,
}

impl Call {
    pub fn parse(params: &Value) -> Result<Self, Malformed> {
        const IDS: [&str; 6] = [
            "call_id",
            "session_id",
            "turn_id",
            "tool_call_id",
            "name",
            "args_digest",
        ];
        let text = |field: &str| {
            params
                .get(field)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        };
        let mut fields: Vec<&'static str> = IDS
            .into_iter()
            .filter(|field| text(field).is_none())
            .collect();
        if !params.get("args").is_some_and(Value::is_object) {
            fields.push("args");
        }
        let tools_version = match params.get("tools_version") {
            None | Some(Value::Null) => None,
            Some(version) => match version.as_i64() {
                Some(version) => Some(version),
                None => {
                    fields.push("tools_version");
                    None
                }
            },
        };
        let confirm_required = match params.get("confirm_required") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(confirm)) => *confirm,
            Some(_) => {
                fields.push("confirm_required");
                false
            }
        };
        if !params.is_object() {
            fields = vec!["params"];
        }
        if !fields.is_empty() {
            let address = text("call_id").zip(text("session_id"));
            let address = address.map(|(call, session)| (call.to_owned(), session.to_owned()));
            return Err(Malformed { fields, address });
        }
        let owned = |field: &str| text(field).unwrap_or_default().to_owned();
        Ok(Self {
            call_id: owned("call_id"),
            session_id: owned("session_id"),
            turn_id: owned("turn_id"),
            tool_call_id: owned("tool_call_id"),
            name: owned("name"),
            args: params["args"].clone(),
            args_digest: owned("args_digest"),
            tools_version,
            confirm_required,
            timeout: params
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .map_or(DEFAULT_CALL_TIMEOUT, Duration::from_millis),
        })
    }

    fn occurrence(&self) -> Occurrence {
        (
            self.session_id.clone(),
            self.turn_id.clone(),
            self.tool_call_id.clone(),
            self.args_digest.clone(),
        )
    }
}

type Occurrence = (String, String, String, String);

/// A consent card: what the person sees, and all that Allow can send.
#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    pub call_id: String,
    pub session_id: String,
    /// The turn that made the call.
    pub turn_id: String,
    pub tool: String,
    pub args: Value,
    pub server: String,
    pub account: String,
    pub recipient: String,
    /// The snapshot: the redacted result in its canonical encoding.
    pub content: Arc<str>,
    pub content_digest: String,
    pub redactions: usize,
    /// When the card stops accepting Allow. An estimate (design: Deadlines).
    pub expires: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Decline,
}

/// Why nothing was sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Silent {
    /// The call came on a connection that is no longer current, or it was replaced since.
    StaleConnection,
    /// A malformed call without both ids cannot be answered.
    Unaddressable,
    /// No open card has that id.
    NotPending,
    /// `peer/tool/cancel` arrived first; Octos expects no result.
    Cancelled,
    /// The same call delivered again while it is read or asked: it is answered once, when it ends.
    Coalesced,
    /// A different or malformed frame under the id of a call still being read or asked. Any reply
    /// under that id would complete the live call, so this frame gets none.
    Conflicting,
    /// A read finished after its call was answered (its deadline, or its binding no longer held):
    /// the result is dropped.
    Late,
}

/// What the executor did.
#[derive(Clone, Debug, PartialEq)]
pub enum Handled {
    Silent(Silent),
    /// The call was admitted for reading: its result comes through [`Executor::complete`].
    Reading,
    /// A card is open for the person.
    Asking(Box<Card>),
    /// The card of a command (M2b) or a file edit (M2c) is open for the person.
    AskingRun(Box<RunCard>),
    /// The person allowed a card, and nothing was sent yet: [`Executor::confirm`] first asks
    /// whether the place it was read from is still there.
    Confirming(Box<Confirmation>),
    /// The result was written: `None` with the data, or the error kind. A written result is not
    /// necessarily acknowledged by the runtime.
    Answered(Option<Kind>),
    /// The result could not be written. It may or may not have reached the runtime. It is not sent
    /// again, and a repeated delivery of the call is answered `failed`, never with a receipt.
    Undelivered(Option<Kind>),
    /// A repeated delivery was answered with a receipt or the earlier error kind.
    Replayed(Option<Kind>),
    /// A command draft was answered at once with its receipt; the panel shows it.
    Drafted(Box<CommandDraft>),
    /// A task proposal was answered at once with its receipt; the panel shows it.
    Proposed(Box<TaskProposal>),
}

/// A card the person allowed whose place must be asked for again. Only [`Executor::decide`] makes
/// one, and only [`Executor::confirm`] takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confirmation {
    pub session_id: String,
    pub turn_id: String,
    call_id: String,
    content_digest: String,
    identity: Identity,
}

/// A task the model prepared for the person to review in the task dialog (M2a). Nothing runs:
/// the person may edit it, cancel it or start it, and the model is never told which.
///
/// It is bound to the server the call's session is bound to, as it was connected when the call
/// arrived: the account, the SSH generation and the identity that connection authenticated. The
/// task dialog opens it only while all of them still hold, and checks them again before the task
/// is checked and started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskProposal {
    pub call_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub name: String,
    pub purpose: String,
    /// The script as the model wrote it: see [`super::args`].
    pub script: String,
    pub administrator: bool,
    /// The server, as connected when the call arrived.
    pub identity: Identity,
}

/// What the model gets for a task proposal: shown for review, and nothing ran.
pub fn proposal_receipt() -> Value {
    serde_json::json!({"proposed": true, "ran": false})
}

/// A command the model suggested, for the person to review. Nothing runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandDraft {
    pub call_id: String,
    pub session_id: String,
    pub turn_id: String,
    /// One checked line: see [`super::args`].
    pub command: String,
    pub reason: String,
}

/// What the model gets for a draft: it was shown, nothing ran and nothing waits for approval.
/// `runs` is whether its session registered the tool that asks: a model that was asked to run the
/// command, and drafted it, is told how to ask.
pub fn draft_receipt(runs: bool) -> Value {
    let next = if runs {
        "If the person asked you to run it, call arcnix_server_run with it now."
    } else {
        "You cannot run commands here. If the person asked you to run it, tell them so."
    };
    serde_json::json!({
        "shown": true,
        "ran": false,
        "awaiting_approval": false,
        "note": format!(
            "This is only a suggestion on screen. Do not say that it ran or is waiting for \
             approval. {next}"
        ),
    })
}

/// A read admitted by [`Executor::admit`]: what a reader runs, and what binds it. The deadline is
/// absolute, from the call's receipt, so time spent queued or connecting counts.
#[derive(Clone, Debug)]
pub struct ReadTicket {
    pub call_id: String,
    pub session_id: String,
    pub turn_id: String,
    /// The runtime connection the call came on.
    pub generation: u64,
    pub identity: Identity,
    pub args: Args,
    pub deadline: Instant,
    /// Set when the call no longer wants its result: cancelled, answered or voided. A reader
    /// checks it before starting and passes it to the read.
    pub cancel: Arc<AtomicBool>,
    /// Which of the host's registrations served the read, set by the host while reading (see
    /// [`ToolHost::known_secrets`]). A number, never what the registration holds.
    pub registration: Arc<OnceLock<u64>>,
}

impl ReadTicket {
    /// Whether the read should not start, or should stop: cancelled, or out of time at `now`.
    pub fn abandoned(&self, now: Instant) -> bool {
        self.cancel.load(Ordering::Acquire) || now >= self.deadline
    }
}

/// What [`Executor::admit`] decided.
#[derive(Debug)]
pub enum Admitted {
    /// Answered, refused or ignored at once: nothing to read.
    Done(Handled),
    /// To be read off the caller's thread; the result goes to [`Executor::complete`].
    Read(Box<ReadTicket>),
}

impl Admitted {
    /// What was done at once, if nothing is to be read.
    pub fn handled(self) -> Option<Handled> {
        match self {
            Self::Done(handled) => Some(handled),
            Self::Read(_) => None,
        }
    }
}

/// One reader connection: the reader pool names a new one for each server, account and SSH
/// generation, and never reuses a name once it closed it. A host keeps at most one session per
/// link, so closing a stale link can never close its replacement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Link(pub u64);

/// A read for [`ToolHost::fetch`].
pub struct Fetch<'a> {
    /// The connection to read through. A host opens it on its first read, and never opens it for
    /// a read whose `cancel` is already set; if `cancel` is set while it opens, it closes it.
    pub link: Link,
    pub args: &'a Args,
    pub identity: &'a Identity,
    /// Set when the result is no longer wanted: the read should stop as soon as it can.
    pub cancel: &'a AtomicBool,
    /// Where the host notes which of its registrations served the read, if it keeps any: the
    /// result is redacted with that registration's secrets, or not sent.
    pub registration: &'a OnceLock<u64>,
    /// The most bytes the host may take from the server for this result. It stops reading past
    /// it and fails the read, so a runaway command never fills memory.
    pub limit: usize,
}

/// Reads tool results from a server. `fetch` blocks and is called on a reader thread, never under
/// the executor's lock or on the thread that runs the runtime's messages. The other methods must
/// not block.
pub trait ToolHost: Send + Sync + 'static {
    /// Runs the checked arguments on the server the read's identity names, through its link.
    fn fetch(&self, read: &Fetch<'_>) -> Result<Value, String>;
    /// The secrets Arcnix holds for the server connection that served a read of `identity`,
    /// removed literally from its result: `registration` is what [`Fetch::registration`] was set
    /// to, if anything. `None` when they are no longer known, because that connection ended or
    /// was replaced: the result is then not sent. `Some` of an empty list means it holds none.
    fn known_secrets(&self, identity: &Identity, registration: Option<u64>) -> Option<Vec<String>>;
    /// The secrets of the server's live connection as `identity` now, for what Arcnix sends
    /// without a read (a message's context block). `None` when it holds no live connection as
    /// `identity`, so cannot redact for it: the block is then not sent. `Some` of an empty list
    /// means a live connection that holds none. Required, so a host that wraps another cannot
    /// leave it out by mistake.
    fn current_secrets(&self, identity: &Identity) -> Option<Vec<String>>;
    /// The ids of the terminal tabs open on this server and account: a read names one of them or
    /// is refused. None, unless the host says otherwise.
    fn terminal_tabs(&self, _identity: &Identity) -> Vec<String> {
        Vec::new()
    }
    /// Closes `link`, opened for `identity`, if it is open: the server's connection, account or
    /// trust changed, or the runtime was retired. It must not wait for a read in progress, which
    /// should then fail fast.
    fn close(&self, _link: Link, _identity: &Identity) {}
    /// Runs one approved command, or saves one approved file edit ([`Run::edits`]), on the server
    /// `run` names, on a thread of its own (M2b, M2c). The host gets the command from
    /// [`RunGate::submit`], when the server is ready to take it, sends it at most once, and never
    /// tries again. A host that cannot run commands refuses.
    fn run(&self, _run: &Run<'_>) -> (RunEnd, Output) {
        (RunEnd::Refused(Kind::NotRun), Output::default())
    }
    /// Whether the place `identity` names must be asked for again ([`Self::still_there`]) before
    /// the person's Allow sends anything read there: it can end or be replaced without Arcnix being
    /// told at once. A server tells by its connection.
    fn asks_again(&self, _identity: &Identity) -> bool {
        false
    }
    /// Whether that place still is what was read, now. It blocks, and must not change the place.
    fn still_there(&self, _identity: &Identity) -> bool {
        true
    }
    /// The version of a changed file now, for the person: read through the server's connection as
    /// it is now, which must still be the identity the change was approved for. It blocks.
    fn inspect(&self, _card: &RunCard) -> Result<Version, Kind> {
        Err(Kind::NotConnected)
    }
}

/// Writes `peer/tool/result` requests. It is called under the executor's lock, so it must only
/// write; the runtime's answer is awaited elsewhere.
pub trait ResultSink: Send + Sync {
    fn write_result(&self, generation: u64, params: Value) -> Result<(), String>;
}

#[derive(Clone, Debug)]
struct Binding {
    generation: u64,
    revision: u64,
    recipient: String,
    server: String,
    account: String,
    ssh_generation: Option<u64>,
    authenticated: Option<super::servers::Identity>,
    registration: Option<Registration>,
    class: ToolClass,
}

#[derive(Clone, Debug, PartialEq)]
enum State {
    Reading,
    Asking,
    /// A command the person approved, which was not sent yet.
    Approved,
    /// A command that was sent: it is answered when it ends, and nothing else ends it.
    Running,
    /// Answered with the data (`None`) or an error kind; `delivered` is false when the write
    /// failed.
    Answered {
        kind: Option<Kind>,
        delivered: bool,
    },
    Cancelled,
    /// Its connection was replaced; nothing was or will be sent.
    Void,
}

impl State {
    /// Whether the call still waits for its answer, and its binding must hold.
    fn is_open(&self) -> bool {
        matches!(self, Self::Reading | Self::Asking | Self::Approved)
    }
}

struct Record {
    call: Call,
    binding: Binding,
    received: Instant,
    state: State,
    card: Option<Card>,
    /// While it is read: when the read must have finished, what a late read is answered, and
    /// the flag that tells the reader to stop.
    read: Option<Reading>,
    /// For a command: its operation, card and progress.
    run: Option<runs::RunRecord>,
}

struct Reading {
    deadline: Instant,
    late: Kind,
    cancel: Arc<AtomicBool>,
}

/// A repeat the person allowed: the call it lets through.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Rerun {
    pub generation: u64,
    pub session_id: String,
    pub turn_id: String,
    pub tool_call_id: String,
    pub tool: String,
    /// The digest of the arguments the person saw.
    pub args_digest: String,
}

struct Inner {
    context: Context,
    records: HashMap<String, Record>,
    occurrences: HashMap<Occurrence, String>,
    /// Allowed repeats, each binding one call.
    reruns: HashSet<Rerun>,
    /// What each conversation's copilot was not told in service names (see [`super::names`]).
    services: HashMap<String, Services>,
    /// Each turn's calls and result bytes so far, by session and turn.
    turns: HashMap<(String, String), Usage>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Usage {
    calls: u32,
    bytes: usize,
}

pub struct Executor<H, S> {
    inner: Mutex<Inner>,
    host: Arc<H>,
    sink: Arc<S>,
    /// Set only where commands may run (M2b).
    commands: OnceLock<Commands>,
}

impl<H: ToolHost, S: ResultSink> Executor<H, S> {
    pub fn new(context: Context, host: Arc<H>, sink: Arc<S>) -> Self {
        Self {
            inner: Mutex::new(Inner {
                context,
                records: HashMap::new(),
                occurrences: HashMap::new(),
                reruns: HashSet::new(),
                services: HashMap::new(),
                turns: HashMap::new(),
            }),
            host,
            sink,
            commands: OnceLock::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn context(&self) -> Context {
        self.lock().context.clone()
    }

    /// Handles a `peer/tool/call` on connection `generation`, reading in the caller's thread: the
    /// synchronous form of [`Self::admit`], [`ToolHost::fetch`] and [`Self::complete`], for tests.
    /// A metadata or draft call is answered at once; a content call returns its card.
    #[cfg(test)]
    pub fn on_call(&self, generation: u64, params: &Value) -> Handled {
        let now = Instant::now();
        match self.admit(generation, params, now, now) {
            Admitted::Done(handled) => handled,
            Admitted::Read(ticket) => {
                let read = Fetch {
                    link: Link(0),
                    args: &ticket.args,
                    identity: &ticket.identity,
                    cancel: &ticket.cancel,
                    registration: &ticket.registration,
                    limit: super::reader::RAW_RESULT_LIMIT,
                };
                let result = self
                    .host
                    .fetch(&read)
                    .map_err(|error| Kind::of_read(&error));
                self.complete(&ticket, result, Instant::now())
            }
        }
    }

    /// Admits a `peer/tool/call` read on connection `generation`, received at `received` (when
    /// its frame was decoded, so time spent queued counts) and handled at `now`: validation, the
    /// claim, the binding, the turn's limits, typed arguments and an allowed repeat, all under the
    /// lock and without waiting for anything. A call that needs no read is answered or ignored
    /// here. A read gets its absolute deadline from `received` (`timeout` past it, or
    /// `insufficient_time` when the person's decision time is what limits it); one already past
    /// at `now` is refused unread. The rest is returned to be read elsewhere.
    pub fn admit(
        &self,
        generation: u64,
        params: &Value,
        received: Instant,
        now: Instant,
    ) -> Admitted {
        Admitted::Done(
            match self.admit_inner(generation, params, received.min(now), now) {
                Ok(ticket) => return Admitted::Read(Box::new(ticket)),
                Err(handled) => handled,
            },
        )
    }

    fn admit_inner(
        &self,
        generation: u64,
        params: &Value,
        received: Instant,
        now: Instant,
    ) -> Result<ReadTicket, Handled> {
        {
            let mut inner = self.lock();
            if generation != inner.context.generation || inner.context.retired {
                return Err(Handled::Silent(Silent::StaleConnection));
            }
            let call = match Call::parse(params) {
                Ok(call) => call,
                Err(Malformed {
                    address: Some((call_id, session_id)),
                    ..
                }) => {
                    // A refusal under the id of a live call would complete that call.
                    if inner.is_live(&call_id) {
                        return Err(Handled::Silent(Silent::Conflicting));
                    }
                    return Err(self.write(
                        generation,
                        &session_id,
                        &call_id,
                        Err(Kind::InvalidArgs),
                    ));
                }
                Err(Malformed { address: None, .. }) => {
                    return Err(Handled::Silent(Silent::Unaddressable));
                }
            };
            let occurrence = call.occurrence();
            let known = inner
                .records
                .get(&call.call_id)
                .map(|record| record.call.occurrence());
            let live = inner.is_live(&call.call_id);
            match (known, inner.occurrences.get(&occurrence)) {
                (Some(_), _) if live => {
                    let identical = inner.records[&call.call_id].call == call;
                    return Err(Handled::Silent(if identical {
                        Silent::Coalesced
                    } else {
                        Silent::Conflicting
                    }));
                }
                // A call_id reused for another call does not own the record it names.
                (Some(known), _) if known != occurrence => {
                    return Err(self.write(
                        generation,
                        &call.session_id,
                        &call.call_id,
                        Err(Kind::NotApproved),
                    ));
                }
                (Some(_), _) => return Err(self.replay(&inner, generation, &call)),
                // A second call_id for one occurrence.
                (None, Some(_)) => {
                    return Err(self.write(
                        generation,
                        &call.session_id,
                        &call.call_id,
                        Err(Kind::NotApproved),
                    ));
                }
                (None, None) => {}
            }
            let turn = (call.session_id.clone(), call.turn_id.clone());
            let usage = inner.turns.entry(turn).or_default();
            usage.calls += 1;
            let over = usage.calls > TURN_MAX_CALLS || usage.bytes >= TURN_MAX_RESULT_BYTES;
            // Typed arguments are checked before anything is read.
            let checked = if over {
                Err(Kind::LimitReached)
            } else if args_digest(&call.args) == call.args_digest {
                let bound = inner.bind(&call, generation);
                let rerun = Rerun {
                    generation,
                    session_id: call.session_id.clone(),
                    turn_id: call.turn_id.clone(),
                    tool_call_id: call.tool_call_id.clone(),
                    tool: call.name.clone(),
                    args_digest: call.args_digest.clone(),
                };
                match bound {
                    // Without the app's confirmation only after an allowed repeat, once.
                    Ok(binding)
                        if matches!(binding.class, ToolClass::Content | ToolClass::Change)
                            && !call.confirm_required
                            && !inner.reruns.remove(&rerun) =>
                    {
                        Err(Kind::NotApproved)
                    }
                    // Checked, shown and used with the real names in place of the concealed ones.
                    Ok(binding) => inner
                        .resolved(&call)
                        .map_err(|_| Kind::UnknownName)
                        .and_then(|args| {
                            args::parse(&call.name, &args).map_err(|_| Kind::InvalidArgs)
                        })
                        .map(|args| (binding, args)),
                    Err(kind) => Err(kind),
                }
            } else {
                Err(Kind::NotApproved)
            };
            let problem = checked.as_ref().err().copied();
            inner.occurrences.insert(occurrence, call.call_id.clone());
            let (binding, args) = match checked {
                Ok((binding, args)) => (binding, Some(args)),
                Err(_) => (Binding::refused(generation), None),
            };
            let identity = Identity {
                server: binding.server.clone(),
                account: binding.account.clone(),
                ssh_generation: binding.ssh_generation,
                authenticated: binding.authenticated.clone(),
            };
            inner.records.insert(
                call.call_id.clone(),
                Record {
                    call: call.clone(),
                    binding,
                    received,
                    state: State::Reading,
                    card: None,
                    read: None,
                    run: None,
                },
            );
            match (problem, args) {
                // A proposal reads nothing either, but it is bound to the server as connected now:
                // a server that is not cannot have a task reviewed for it.
                (
                    None,
                    Some(Args::Task {
                        name,
                        purpose,
                        script,
                        administrator,
                    }),
                ) => {
                    if !identity.connected() {
                        return Err(self.answer(
                            &mut inner,
                            &call.call_id,
                            Err(Kind::NotConnected),
                        ));
                    }
                    let proposal = TaskProposal {
                        call_id: call.call_id.clone(),
                        session_id: call.session_id.clone(),
                        turn_id: call.turn_id.clone(),
                        name,
                        purpose,
                        script,
                        administrator,
                        identity,
                    };
                    Err(
                        match self.answer(&mut inner, &call.call_id, Ok(proposal_receipt())) {
                            Handled::Answered(None) => Handled::Proposed(Box::new(proposal)),
                            other => other,
                        },
                    )
                }
                // A command's card says whether the account is root: that is read first.
                // An edit's shows the exact change, made from the file as it is now.
                (None, Some(args @ (Args::Run { .. } | Args::Edit { .. }))) => {
                    match self.check_account_by(&inner, &call, &identity, &args, now) {
                        Ok((deadline, late)) => {
                            Ok(inner
                                .start_reading(&call, generation, identity, args, deadline, late))
                        }
                        Err(answer) => Err(self.answer(&mut inner, &call.call_id, answer)),
                    }
                }
                // A draft reads nothing: it is answered at once and shown.
                (None, Some(Args::Draft { command, reason })) => {
                    let runs =
                        inner
                            .context
                            .sessions
                            .get(&call.session_id)
                            .is_some_and(|session| {
                                session.tools.contains_key(super::servers::RUN_TOOL)
                            });
                    let draft = CommandDraft {
                        call_id: call.call_id.clone(),
                        session_id: call.session_id.clone(),
                        turn_id: call.turn_id.clone(),
                        command,
                        reason,
                    };
                    Err(
                        match self.answer(&mut inner, &call.call_id, Ok(draft_receipt(runs))) {
                            Handled::Answered(None) => Handled::Drafted(Box::new(draft)),
                            other => other,
                        },
                    )
                }
                (None, Some(args)) => {
                    // A terminal tab must be this server's.
                    if let Args::Terminal { tab, .. } = &args
                        && !self.host.terminal_tabs(&identity).contains(tab)
                    {
                        return Err(self.answer(&mut inner, &call.call_id, Err(Kind::InvalidArgs)));
                    }
                    let class = inner.records[&call.call_id].binding.class;
                    let asks = class == ToolClass::Content || call.confirm_required;
                    let window = deadline(received, call.timeout);
                    let (deadline, late) = if asks {
                        let floor = window.checked_sub(MIN_DECISION).unwrap_or(received);
                        let limit = received + READ_CONTENT;
                        if floor <= limit {
                            (floor, Kind::InsufficientTime)
                        } else {
                            (limit, Kind::Timeout)
                        }
                    } else {
                        (window.min(received + READ_METADATA), Kind::Timeout)
                    };
                    if deadline <= now {
                        return Err(self.answer(&mut inner, &call.call_id, Err(late)));
                    }
                    Ok(inner.start_reading(&call, generation, identity, args, deadline, late))
                }
                (problem, _) => {
                    let kind = problem.unwrap_or(Kind::InvalidArgs);
                    Err(self.answer(&mut inner, &call.call_id, Err(kind)))
                }
            }
        }
    }

    /// Completes an admitted read with what the reader returned, at `now`. Nothing leaves unless
    /// the call is still being read on its connection, within its deadline, and its whole binding
    /// still holds: runtime connection, server and account, SSH generation, registration,
    /// recipient, settings revision and permission. A content result becomes its card; a metadata
    /// result is answered, within the turn's bytes. What was read for a command is only whether its
    /// account is root: its card opens with that, and nothing of it is sent. For a file edit it is
    /// also the file, which only the person sees, as the change on the card.
    pub fn complete(
        &self,
        ticket: &ReadTicket,
        result: Result<Value, Kind>,
        now: Instant,
    ) -> Handled {
        let call_id = &ticket.call_id;
        let known = self
            .host
            .known_secrets(&ticket.identity, ticket.registration.get().copied());
        let change = runs::change(&ticket.args, &result);
        let mut inner = self.lock();
        let began = Instant::now();
        let Some(record) = inner.records.get(call_id) else {
            return Handled::Silent(Silent::StaleConnection);
        };
        // Only the ticket the call was admitted with completes it.
        if !record
            .read
            .as_ref()
            .is_some_and(|read| Arc::ptr_eq(&read.cancel, &ticket.cancel))
        {
            return Handled::Silent(Silent::Late);
        }
        match &record.state {
            State::Reading => {}
            State::Cancelled => return Handled::Silent(Silent::Cancelled),
            State::Void => return Handled::Silent(Silent::StaleConnection),
            State::Asking | State::Approved | State::Running | State::Answered { .. } => {
                return Handled::Silent(Silent::Late);
            }
        }
        let call = record.call.clone();
        let args = &ticket.args;
        if matches!(args, Args::Run { .. } | Args::Edit { .. }) {
            let now = (now + began.elapsed()).max(Instant::now());
            let registered = known.is_some();
            return self.account_checked(
                &mut inner,
                &call,
                ticket,
                (result, change),
                registered,
                now,
            );
        }
        let result = match result {
            Ok(result) => result,
            Err(kind) => {
                // A failure past the deadline is answered as late, like any other result.
                let now = (now + began.elapsed()).max(Instant::now());
                let read = inner.records[call_id].read.as_ref().expect("still read");
                let kind = if now >= read.deadline {
                    read.late
                } else {
                    kind
                };
                return self.answer(&mut inner, call_id, Err(kind));
            }
        };
        // Redacted with the secrets of the connection that served the read, which must still be
        // the server's: once it ended or was replaced, nothing it read leaves, even if the copilot
        // has not been told yet.
        let Some(known) = known else {
            return self.answer(&mut inner, call_id, Err(Kind::NotConnected));
        };
        let redactor = Redactor::new(known);
        // Accounts and paths in an automatic response become aliases. This goes first, while the
        // response has the fields the policy knows (redaction may rename a key that holds a
        // secret); redaction then covers what the policy kept, and anything it put in.
        let result = if inner.records[call_id].binding.class == ToolClass::Metadata {
            let services = inner.services.entry(call.session_id.clone()).or_default();
            match super::names::conceal(args, &call.args, result, services) {
                Some(result) => result,
                None => return self.answer(&mut inner, call_id, Err(Kind::Failed)),
            }
        } else {
            result
        };
        // Content is redacted as one text with the context the reader sent, then cut back to the
        // range (see `redaction`); the context goes no further.
        let (redacted, redactions) = match inner.records[call_id].binding.class {
            ToolClass::Content => match redactor.content(&result) {
                Ok(redacted) => redacted,
                Err(Ambiguous) => {
                    return self.answer(&mut inner, call_id, Err(Kind::AmbiguousRange));
                }
            },
            ToolClass::Metadata | ToolClass::Draft | ToolClass::Change => redactor.value(&result),
        };
        // Redacted whole, then held to the tool's limits, then said how partial it is: the card
        // previews exactly what the model would get, the report included.
        let class = inner.records[call_id].binding.class;
        let (redacted, redactions) = match args::fit(args, redacted) {
            Ok(mut fitted) => {
                // Counted in what is sent: the card and the report agree.
                let redactions = match class {
                    ToolClass::Content => {
                        args::visible_redactions(args, &result, &fitted, redactions)
                    }
                    ToolClass::Metadata | ToolClass::Draft | ToolClass::Change => redactions,
                };
                if class != ToolClass::Draft {
                    args::report(&mut fitted, redactions);
                }
                (fitted, redactions)
            }
            Err(Unfit::Shape) => return self.answer(&mut inner, call_id, Err(Kind::Failed)),
            Err(Unfit::TooLarge) => {
                return self.answer(&mut inner, call_id, Err(Kind::TooLarge));
            }
        };
        let snapshot: Arc<str> = canonical(&redacted).into();
        // The deadline is checked once, just before anything leaves, at `now` advanced by the time
        // spent here, and never earlier than the clock: a caller's stale `now` (taken before its
        // own checks) cannot make a late result look on time.
        let now = (now + began.elapsed()).max(Instant::now());
        let read = inner.records[call_id].read.as_ref().expect("still read");
        if now >= read.deadline {
            let late = read.late;
            return self.answer(&mut inner, call_id, Err(late));
        }
        if let Err(kind) = inner.revalidate(call_id, now) {
            return self.settle(&mut inner, call_id, kind);
        }
        let class = inner.records[call_id].binding.class;
        let asks = class == ToolClass::Content || call.confirm_required;
        let turn = (call.session_id.clone(), call.turn_id.clone());
        let used = inner.turns.get(&turn).map_or(0, |usage| usage.bytes);
        if used + snapshot.len() > TURN_MAX_RESULT_BYTES {
            return self.answer(&mut inner, call_id, Err(Kind::LimitReached));
        }
        let shown_args = inner.resolved(&call);
        let record = inner
            .records
            .get_mut(call_id)
            .expect("the record was just read");
        if !asks {
            let data = serde_json::from_str(&snapshot).expect("a snapshot is JSON");
            return self.answer(&mut inner, call_id, Ok(data));
        }
        let Ok(shown_args) = shown_args else {
            return self.answer(&mut inner, call_id, Err(Kind::UnknownName));
        };
        let card = Card {
            call_id: call.call_id.clone(),
            session_id: call.session_id.clone(),
            turn_id: call.turn_id.clone(),
            tool: call.name.clone(),
            args: shown_args,
            server: record.binding.server.clone(),
            account: record.binding.account.clone(),
            recipient: record.binding.recipient.clone(),
            content_digest: digest(&snapshot),
            content: snapshot,
            redactions,
            expires: deadline(record.received, call.timeout),
        };
        record.state = State::Asking;
        record.card = Some(card.clone());
        Handled::Asking(Box::new(card))
    }

    /// The person's decision on an open card.
    pub fn decide(&self, call_id: &str, decision: Decision) -> Handled {
        self.decide_at(call_id, decision, Instant::now())
    }

    /// [`Self::decide`] at `now`.
    pub fn decide_at(&self, call_id: &str, decision: Decision, now: Instant) -> Handled {
        let mut inner = self.lock();
        let Some(record) = inner
            .records
            .get(call_id)
            .filter(|record| record.state == State::Asking)
        else {
            return Handled::Silent(Silent::NotPending);
        };
        let card = record.card.clone();
        if decision == Decision::Decline {
            return self.answer(&mut inner, call_id, Err(Kind::Declined));
        }
        // A command has no such card: only [`Self::approve_run`] approves one.
        let Some(card) = card else {
            return Handled::Silent(Silent::NotPending);
        };
        let identity = record.binding.identity();
        if self.host.asks_again(&identity) {
            // What no longer holds needs no question.
            if let Err(kind) = inner.revalidate(call_id, now) {
                return self.settle(&mut inner, call_id, kind);
            }
            return Handled::Confirming(Box::new(Confirmation {
                session_id: card.session_id,
                turn_id: card.turn_id,
                call_id: card.call_id,
                content_digest: card.content_digest,
                identity,
            }));
        }
        self.release(&mut inner, card, now)
    }

    /// Asks whether the place the card of `confirmation` was read from is still there, and only
    /// then sends what the person allowed. It blocks, so it is called on a thread of its own. The
    /// card must still be open after the question, and everything it is bound to must still hold.
    pub fn confirm(&self, confirmation: &Confirmation) -> Handled {
        let there = self.host.still_there(&confirmation.identity);
        let call_id = &confirmation.call_id;
        let mut inner = self.lock();
        let card = inner
            .records
            .get(call_id)
            .filter(|record| record.state == State::Asking)
            .and_then(|record| record.card.clone())
            .filter(|card| card.content_digest == confirmation.content_digest);
        let Some(card) = card else {
            return Handled::Silent(Silent::NotPending);
        };
        if !there {
            return self.answer(&mut inner, call_id, Err(Kind::NotConnected));
        }
        self.release(&mut inner, card, Instant::now())
    }

    /// Sends an allowed card's content, if everything it is bound to still holds at `now`.
    fn release(&self, inner: &mut Inner, card: Card, now: Instant) -> Handled {
        let call_id = &card.call_id;
        if let Err(kind) = inner.revalidate(call_id, now) {
            return self.settle(inner, call_id, kind);
        }
        if digest(&card.content) != card.content_digest {
            return self.answer(inner, call_id, Err(Kind::NotApproved));
        }
        let data = serde_json::from_str(&card.content).expect("a snapshot is JSON");
        self.answer(inner, call_id, Ok(data))
    }

    /// `peer/tool/cancel`: stops a call that has not been answered. Returns whether it did.
    pub fn cancel(&self, call_id: &str) -> bool {
        let mut inner = self.lock();
        match inner.records.get_mut(call_id) {
            Some(record) if record.state.is_open() => {
                record.state = State::Cancelled;
                record.stop_reading();
                self.end_unsent(record);
                true
            }
            // Its command was sent: the runtime wants no answer, and the journal still gets its
            // end. Told to stop, it is unknown unless the server reported its end first.
            Some(record) if record.state == State::Running => {
                record.state = State::Cancelled;
                record.stop_run();
                true
            }
            _ => false,
        }
    }

    /// Answers every open card that no longer holds at `now`, such as one past its deadline.
    /// Returns their call ids.
    pub fn expire_due(&self, now: Instant) -> Vec<String> {
        self.sweep(now)
    }

    /// A new runtime connection replaces the current one. The old one's open calls are void:
    /// nothing is sent for them on any connection. Returns their call ids, so their cards close.
    pub fn connection_replaced(&self, generation: u64) -> Vec<String> {
        let mut inner = self.lock();
        inner.context.generation = generation;
        inner.context.retired = false;
        self.void(&mut inner, |record| record.binding.generation != generation)
    }

    /// A turn ended: its usage is forgotten, and the commands it asked for that were not sent never
    /// will be. Returns those calls' ids.
    pub fn turn_ended(&self, session_id: &str, turn_id: &str) -> Vec<String> {
        let turn = (session_id.to_owned(), turn_id.to_owned());
        self.lock().turns.remove(&turn);
        self.end_turn_runs(session_id, turn_id)
    }

    /// The person allowed a repeat: one call matching it may be read without the app's
    /// confirmation, and still asks before anything is sent.
    pub fn allow_rerun(&self, rerun: Rerun) {
        self.lock().reruns.insert(rerun);
    }

    /// Whether an allowed repeat still waits for its call.
    pub fn awaits_rerun(&self, rerun: &Rerun) -> bool {
        self.lock().reruns.contains(rerun)
    }

    /// Forgets an allowed repeat whose call did not come. The worker forgets each when its card
    /// ends: on expiry, at the end of its turn, and when its session or SSH connection goes.
    pub fn forget_rerun(&self, rerun: &Rerun) {
        self.lock().reruns.remove(rerun);
    }

    /// The current connection is being replaced: nothing more is sent on it. Returns the call ids
    /// voided.
    pub fn retire(&self) -> Vec<String> {
        let mut inner = self.lock();
        inner.context.retired = true;
        inner.turns.clear();
        inner.reruns.clear();
        self.void(&mut inner, |_| true)
    }

    /// New settings: their revision and recipient. Open cards bound to the old ones are answered.
    pub fn settings_changed(&self, revision: u64, recipient: &str) -> Vec<String> {
        {
            let mut inner = self.lock();
            inner.context.revision = revision;
            inner.context.recipient = recipient.to_owned();
        }
        self.sweep(Instant::now())
    }

    /// The placeholder the copilot of `session_id` gets for `text`, a part of a service's name.
    pub fn conceal_name(&self, session_id: &str, text: &str) -> Option<String> {
        let mut inner = self.lock();
        let services = inner.services.entry(session_id.to_owned()).or_default();
        services.placeholder(text)
    }

    /// The server identity `session_id` is registered for, while it is.
    pub fn session_identity(&self, session_id: &str) -> Option<Identity> {
        self.lock()
            .context
            .sessions
            .get(session_id)
            .map(|session| session.identity.clone())
    }

    /// A session's identity, registration or permitted tools changed. Its open cards that no longer
    /// hold are answered.
    pub fn session_changed(&self, session_id: &str, state: Option<SessionState>) -> Vec<String> {
        {
            let mut inner = self.lock();
            match state {
                Some(state) => inner.context.sessions.insert(session_id.to_owned(), state),
                None => inner.context.sessions.remove(session_id),
            };
        }
        self.sweep(Instant::now())
    }

    /// The SSH connection of a server identity was lost (`None`), made again with a new
    /// generation, or no longer serves the identity saved now. Only that identity's open cards
    /// are answered. `connection` is the generation and the identity it authenticated, and only
    /// given while that equals the saved one.
    pub fn identity_changed(
        &self,
        server: &str,
        account: &str,
        connection: Option<(u64, super::servers::Identity)>,
    ) -> Vec<String> {
        {
            let mut inner = self.lock();
            for session in inner.context.sessions.values_mut() {
                if session.identity.server == server && session.identity.account == account {
                    session.identity.ssh_generation = connection.as_ref().map(|c| c.0);
                    session.identity.authenticated = connection.as_ref().map(|c| c.1.clone());
                }
            }
        }
        self.sweep(Instant::now())
    }

    /// Answers every open card, and every read in progress, that no longer holds: a read past its
    /// deadline is answered as late (`timeout` or `insufficient_time`) and told to stop, so a
    /// stuck reader never keeps a call open.
    fn sweep(&self, now: Instant) -> Vec<String> {
        let mut inner = self.lock();
        let open: Vec<String> = inner
            .records
            .iter()
            .filter(|(_, record)| record.state.is_open())
            .map(|(call_id, _)| call_id.clone())
            .collect();
        let mut answered = Vec::new();
        for call_id in open {
            let record = &inner.records[&call_id];
            let late = record
                .read
                .as_ref()
                .filter(|read| record.state == State::Reading && now >= read.deadline)
                .map(|read| read.late);
            let outcome = match inner.revalidate(&call_id, now) {
                Err(Revalidation::Connection) => Err(Revalidation::Connection),
                _ if late.is_some() => Err(Revalidation::Kind(late.expect("checked"))),
                other => other,
            };
            if let Err(kind) = outcome {
                self.settle(&mut inner, &call_id, kind);
                answered.push(call_id);
            }
        }
        answered
    }

    /// Ends a call that failed revalidation: void if its connection is gone, otherwise answered.
    fn settle(&self, inner: &mut Inner, call_id: &str, kind: Revalidation) -> Handled {
        match kind {
            Revalidation::Connection => {
                if let Some(record) = inner.records.get_mut(call_id) {
                    record.state = State::Void;
                    record.stop_reading();
                    self.end_unsent(record);
                }
                Handled::Silent(Silent::StaleConnection)
            }
            Revalidation::Kind(kind) => self.answer(inner, call_id, Err(kind)),
        }
    }

    /// Records a call's answer and writes it, under the lock.
    fn answer(&self, inner: &mut Inner, call_id: &str, outcome: Result<Value, Kind>) -> Handled {
        let call = &inner.records[call_id].call;
        let turn = (call.session_id.clone(), call.turn_id.clone());
        // Within the turn's bytes, counted as they are sent; cards open at once can both fit
        // alone, so this is checked again here.
        let outcome = match outcome {
            Ok(data) => {
                let size = canonical(&data).len();
                let usage = inner.turns.entry(turn).or_default();
                if usage.bytes + size > TURN_MAX_RESULT_BYTES {
                    Err(Kind::LimitReached)
                } else {
                    usage.bytes += size;
                    Ok(data)
                }
            }
            refused => refused,
        };
        let record = inner
            .records
            .get_mut(call_id)
            .expect("answers go to recorded calls");
        let kind = outcome.as_ref().err().copied();
        let (generation, session_id) = (record.binding.generation, record.call.session_id.clone());
        let handled = self.write(generation, &session_id, call_id, outcome);
        record.state = State::Answered {
            kind,
            delivered: !matches!(handled, Handled::Undelivered(_)),
        };
        record.card = None;
        record.stop_reading();
        self.end_unsent(record);
        handled
    }

    /// Ends the open calls `affected` selects without answering them. Returns their ids.
    fn void(&self, inner: &mut Inner, affected: impl Fn(&Record) -> bool) -> Vec<String> {
        let mut voided = Vec::new();
        for (call_id, record) in &mut inner.records {
            if record.state.is_open() && affected(record) {
                record.state = State::Void;
                record.card = None;
                record.stop_reading();
                self.end_unsent(record);
                voided.push(call_id.clone());
            }
        }
        voided
    }

    fn replay(&self, inner: &Inner, generation: u64, call: &Call) -> Handled {
        let record = inner.records.get(&call.call_id);
        let run = record.and_then(|record| self.replay_run(record));
        let outcome = match record.map(|record| &record.state) {
            _ if run.is_some() => run.expect("checked"),
            Some(State::Answered {
                kind: None,
                delivered: true,
            }) => Ok(json!({"receipt": {"status": "finished"}})),
            // The data may not have reached the runtime: no receipt says it did, and it is not
            // sent again.
            Some(State::Answered {
                kind: None,
                delivered: false,
            }) => Err(Kind::Failed),
            Some(State::Answered {
                kind: Some(kind), ..
            }) => Err(*kind),
            Some(State::Cancelled) => Err(Kind::Cancelled),
            // Voided when its connection was replaced: it was never answered.
            _ => Err(Kind::NotApproved),
        };
        let kind = outcome.as_ref().err().copied();
        match self.write(generation, &call.session_id, &call.call_id, outcome) {
            Handled::Answered(_) => Handled::Replayed(kind),
            other => other,
        }
    }

    fn write(
        &self,
        generation: u64,
        session_id: &str,
        call_id: &str,
        outcome: Result<Value, Kind>,
    ) -> Handled {
        let kind = outcome.as_ref().err().copied();
        let mut params = Map::new();
        params.insert("session_id".into(), session_id.into());
        params.insert("call_id".into(), call_id.into());
        match outcome {
            Ok(data) => {
                params.insert("ok".into(), true.into());
                params.insert("data".into(), data);
            }
            Err(kind) => {
                params.insert("ok".into(), false.into());
                params.insert(
                    "error".into(),
                    json!({"kind": kind.as_str(), "message": kind.message()}),
                );
            }
        }
        match self.sink.write_result(generation, Value::Object(params)) {
            Ok(()) => Handled::Answered(kind),
            Err(_) => Handled::Undelivered(kind),
        }
    }
}

enum Revalidation {
    /// The call's runtime connection is gone: nothing can be sent for it.
    Connection,
    Kind(Kind),
}

impl Inner {
    /// The arguments of `call` with the real names in place of the concealed ones its copilot was
    /// given. The call keeps its own: its digest and its record are of what the copilot wrote.
    fn resolved(&self, call: &Call) -> Result<Value, Unresolved> {
        match self.services.get(&call.session_id) {
            Some(services) => services.resolve(&call.args),
            None => Services::default().resolve(&call.args),
        }
    }

    /// Whether a call still waits for its one answer.
    /// Lets a call be read until `deadline`, after which it is answered `late`.
    fn start_reading(
        &mut self,
        call: &Call,
        generation: u64,
        identity: Identity,
        args: Args,
        deadline: Instant,
        late: Kind,
    ) -> ReadTicket {
        let cancel = Arc::new(AtomicBool::new(false));
        let record = self
            .records
            .get_mut(&call.call_id)
            .expect("the record was just made");
        record.read = Some(Reading {
            deadline,
            late,
            cancel: Arc::clone(&cancel),
        });
        ReadTicket {
            call_id: call.call_id.clone(),
            session_id: call.session_id.clone(),
            turn_id: call.turn_id.clone(),
            generation,
            identity,
            args,
            deadline,
            cancel,
            registration: Arc::default(),
        }
    }

    fn is_live(&self, call_id: &str) -> bool {
        self.records
            .get(call_id)
            .is_some_and(|record| record.state.is_open() || record.state == State::Running)
    }

    /// The binding of a new call, or why the call cannot be bound.
    fn bind(&self, call: &Call, generation: u64) -> Result<Binding, Kind> {
        if !TOOLS.contains(&call.name.as_str()) {
            return Err(Kind::NotApproved);
        }
        let session = self
            .context
            .sessions
            .get(&call.session_id)
            .ok_or(Kind::StaleRegistration)?;
        let registration = session
            .registration
            .filter(|registration| registration.generation == generation)
            .ok_or(Kind::StaleRegistration)?;
        if call.tools_version != Some(registration.version) {
            return Err(Kind::StaleRegistration);
        }
        let class = *session.tools.get(&call.name).ok_or(Kind::NotPermitted)?;
        if !session.identity.connected() {
            return Err(Kind::NotConnected);
        }
        Ok(Binding {
            generation,
            revision: self.context.revision,
            recipient: self.context.recipient.clone(),
            server: session.identity.server.clone(),
            account: session.identity.account.clone(),
            ssh_generation: session.identity.ssh_generation,
            authenticated: session.identity.authenticated.clone(),
            registration: Some(registration),
            class,
        })
    }

    /// Compares a call's binding with the state now.
    fn revalidate(&self, call_id: &str, now: Instant) -> Result<(), Revalidation> {
        let record = &self.records[call_id];
        let (binding, call) = (&record.binding, &record.call);
        if binding.generation != self.context.generation || self.context.retired {
            return Err(Revalidation::Connection);
        }
        let fail = |kind| Err(Revalidation::Kind(kind));
        let Some(session) = self.context.sessions.get(&call.session_id) else {
            return fail(Kind::StaleRegistration);
        };
        if (&session.identity.server, &session.identity.account)
            != (&binding.server, &binding.account)
        {
            return fail(Kind::IdentityChanged);
        }
        if !session.identity.connected()
            || session.identity.ssh_generation != binding.ssh_generation
            || session.identity.authenticated != binding.authenticated
        {
            return fail(Kind::NotConnected);
        }
        if session.registration != binding.registration {
            return fail(Kind::StaleRegistration);
        }
        if self.context.recipient != binding.recipient {
            return fail(Kind::RecipientChanged);
        }
        if self.context.revision != binding.revision {
            return fail(Kind::ConfigChanged);
        }
        if session.tools.get(&call.name) != Some(&binding.class) {
            return fail(Kind::NotPermitted);
        }
        let expires = match record.state {
            State::Asking => record.run_expires(),
            // Approved in time: the step that sends it has a deadline of its own.
            _ => None,
        };
        if record
            .card
            .as_ref()
            .map(|card| card.expires)
            .or(expires)
            .is_some_and(|expires| now > expires)
        {
            return fail(Kind::Expired);
        }
        Ok(())
    }
}

impl Record {
    /// Tells a reader still working for this call to stop: its result is no longer wanted.
    fn stop_reading(&self) {
        if let Some(read) = &self.read {
            read.cancel.store(true, Ordering::Release);
        }
    }
}

impl Binding {
    /// The server and account the call is bound to.
    fn identity(&self) -> Identity {
        Identity {
            server: self.server.clone(),
            account: self.account.clone(),
            ssh_generation: self.ssh_generation,
            authenticated: self.authenticated.clone(),
        }
    }

    /// The binding of a call refused before it was bound. It is never revalidated.
    fn refused(generation: u64) -> Self {
        Self {
            generation,
            revision: 0,
            recipient: String::new(),
            server: String::new(),
            account: String::new(),
            ssh_generation: None,
            authenticated: None,
            registration: None,
            class: ToolClass::Metadata,
        }
    }
}

/// The estimated end of a card's window: the call's timeout from receipt, less the transport
/// allowance and the time kept to report.
fn deadline(received: Instant, timeout: Duration) -> Instant {
    received + timeout.saturating_sub(TRANSPORT_ALLOWANCE + REPORT_MARGIN)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    const G: u64 = 1;
    const READ: &str = "arcnix.files.read";
    const DISKS: &str = "arcnix.server.disks";
    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn class_of(name: &str) -> ToolClass {
        match name {
            "arcnix.server.logs" | "arcnix.files.read" | "arcnix.terminal.read" => {
                ToolClass::Content
            }
            "arcnix.command.draft" => ToolClass::Draft,
            _ => ToolClass::Metadata,
        }
    }
    fn tools() -> BTreeMap<String, ToolClass> {
        M1_TOOLS
            .iter()
            .map(|name| ((*name).to_owned(), class_of(name)))
            .collect()
    }
    fn metadata_only() -> BTreeMap<String, ToolClass> {
        tools()
            .into_iter()
            .filter(|(_, class)| *class != ToolClass::Content)
            .collect()
    }
    /// The identity the test servers' connections authenticated.
    fn auth() -> crate::automation::copilot::servers::Identity {
        crate::automation::copilot::servers::Identity::from_digest("authenticated-1")
    }

    fn session(server: &str) -> SessionState {
        SessionState {
            identity: Identity {
                server: server.into(),
                account: "deploy".into(),
                ssh_generation: Some(1),
                authenticated: Some(auth()),
            },
            registration: Some(Registration {
                generation: G,
                version: 3,
            }),
            tools: tools(),
        }
    }
    fn context() -> Context {
        let sessions = [("S", session("web-01")), ("S2", session("web-02"))];
        Context {
            generation: G,
            retired: false,
            revision: 1,
            recipient: "provider-a".into(),
            sessions: sessions
                .into_iter()
                .map(|(id, state)| (id.to_owned(), state))
                .collect(),
        }
    }

    /// Servers' data by server name; records every read.
    #[derive(Default)]
    struct Host {
        data: Mutex<HashMap<String, Value>>,
        fail: Mutex<bool>,
        fetched: Mutex<Vec<(String, String)>>,
        /// Holds the next read until released.
        hold: Mutex<Option<Pause>>,
        /// Each server's terminal tabs.
        tabs: Mutex<HashMap<String, Vec<String>>>,
        /// Whether the place asked for again before a card is sent is there, and each question.
        there: Mutex<Option<bool>>,
        asked_again: Mutex<Vec<Identity>>,
        /// Holds the next question until released.
        hold_question: Mutex<Option<Pause>>,
    }
    impl ToolHost for Host {
        fn fetch(&self, read: &Fetch<'_>) -> Result<Value, String> {
            let args = read.args;
            let identity = read.identity;
            let tool = args.tool();
            let hold = self.hold.lock().unwrap().take();
            if let Some((entered, release)) = hold {
                let _ = entered.send(());
                let _ = release.recv_timeout(Duration::from_secs(5));
            }
            self.fetched
                .lock()
                .unwrap()
                .push((tool.to_owned(), identity.server.clone()));
            if *self.fail.lock().unwrap() {
                return Err("server unreachable".into());
            }
            Ok(self
                .data
                .lock()
                .unwrap()
                .get(&identity.server)
                .cloned()
                .unwrap_or(json!({"lines": []})))
        }
        fn known_secrets(&self, _: &Identity, _: Option<u64>) -> Option<Vec<String>> {
            Some(vec!["s3cr3t-value".to_owned(), "k3y".to_owned()])
        }
        fn current_secrets(&self, _: &Identity) -> Option<Vec<String>> {
            Some(vec!["s3cr3t-value".to_owned(), "k3y".to_owned()])
        }
        fn terminal_tabs(&self, identity: &Identity) -> Vec<String> {
            let tabs = self.tabs.lock().unwrap();
            tabs.get(&identity.server).cloned().unwrap_or_default()
        }
        fn asks_again(&self, _: &Identity) -> bool {
            self.there.lock().unwrap().is_some()
        }
        fn still_there(&self, identity: &Identity) -> bool {
            let hold = self.hold_question.lock().unwrap().take();
            if let Some((entered, release)) = hold {
                let _ = entered.send(());
                let _ = release.recv_timeout(Duration::from_secs(5));
            }
            self.asked_again.lock().unwrap().push(identity.clone());
            self.there.lock().unwrap().unwrap_or(false)
        }
    }
    impl Host {
        fn set(&self, server: &str, content: &str) {
            self.data
                .lock()
                .unwrap()
                .insert(server.into(), json!({"lines": [content], "version": "v1"}));
        }
        fn reads(&self) -> usize {
            self.fetched.lock().unwrap().len()
        }
    }

    type Pause = (mpsc::Sender<()>, mpsc::Receiver<()>);

    /// Every result written; the next write can be held to pause the step that sends.
    #[derive(Default)]
    /// Models Octos's side: a delivered call is pending until its first final reply. Later
    /// replies under its id are kept apart as `late`; Octos would discard them.
    struct Sink {
        sent: Mutex<Vec<(u64, Value)>>,
        pause: Mutex<Option<Pause>>,
        pending: Mutex<HashSet<String>>,
        late: Mutex<Vec<Value>>,
        fail_next: Mutex<bool>,
    }
    impl ResultSink for Sink {
        fn write_result(&self, generation: u64, params: Value) -> Result<(), String> {
            // Taken out first: the write blocks here, and must not hold the sink's own lock
            // meanwhile.
            let pause = self.pause.lock().unwrap().take();
            if let Some((entered, release)) = pause {
                let _ = entered.send(());
                let _ = release.recv_timeout(Duration::from_secs(5));
            }
            if std::mem::take(&mut *self.fail_next.lock().unwrap()) {
                return Err("the runtime's input is closed".into());
            }
            let call_id = params["call_id"].as_str().unwrap_or_default().to_owned();
            if self.pending.lock().unwrap().remove(&call_id) {
                self.sent.lock().unwrap().push((generation, params));
            } else {
                self.late.lock().unwrap().push(params);
            }
            Ok(())
        }
    }
    impl Sink {
        fn late(&self) -> Vec<Value> {
            self.late.lock().unwrap().clone()
        }
        fn results(&self) -> Vec<Value> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .map(|(_, params)| params.clone())
                .collect()
        }
        fn body(&self) -> String {
            serde_json::to_string(&self.results()).unwrap()
        }
        fn kinds(&self) -> Vec<Option<String>> {
            self.results()
                .iter()
                .map(|params| params["error"]["kind"].as_str().map(str::to_owned))
                .collect()
        }
        fn hold_next(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
            let (entered, reached) = mpsc::channel();
            let (release, resume) = mpsc::channel();
            *self.pause.lock().unwrap() = Some((entered, resume));
            (reached, release)
        }
    }

    type Exec = Executor<Host, Sink>;
    struct Rig {
        executor: Arc<Exec>,
        host: Arc<Host>,
        sink: Arc<Sink>,
    }
    fn rig_with(context: Context) -> Rig {
        let (host, sink) = (Arc::new(Host::default()), Arc::new(Sink::default()));
        host.set("web-01", "A-web01");
        host.set("web-02", "A-web02");
        let executor = Arc::new(Executor::new(context, Arc::clone(&host), Arc::clone(&sink)));
        Rig {
            executor,
            host,
            sink,
        }
    }
    fn rig() -> Rig {
        rig_with(context())
    }
    impl Rig {
        /// Delivers a frame as Octos does: its call is pending until its first final reply.
        fn deliver(&self, frame: &Value) -> Handled {
            if let Some(call_id) = frame.get("call_id").and_then(Value::as_str) {
                self.sink.pending.lock().unwrap().insert(call_id.to_owned());
            }
            self.executor.on_call(G, frame)
        }
    }

    fn frame(session: &str, tool: &str, args: Value) -> Value {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        json!({
            "call_id": format!("call-{n}"), "session_id": session, "turn_id": format!("T-{n}"),
            "tool_call_id": format!("tc-{n}"), "name": tool, "args_digest": args_digest(&args), "args": args,
            "tools_version": 3, "confirm_required": class_of(tool) == ToolClass::Content, "timeout_ms": 180_000,
        })
    }
    fn read_frame(session: &str) -> Value {
        frame(
            session,
            READ,
            json!({"path": "/etc/app.conf", "start": 1, "end": 40}),
        )
    }
    fn asking(handled: Handled) -> Card {
        match handled {
            Handled::Asking(card) => *card,
            other => panic!("expected a card, got {other:?}"),
        }
    }
    fn with_session(executor: &Exec, change: impl FnOnce(&mut SessionState)) -> Vec<String> {
        let mut state = executor.context().sessions["S"].clone();
        change(&mut state);
        executor.session_changed("S", Some(state))
    }

    // ------------------------------------------------------------ the frozen snapshot (M0 C6.6)

    /// Only the reader's no-shell error is told to the model as itself; any other read error is
    /// `failed`, its text kept in Arcnix.
    #[test]
    fn read_errors_are_told_by_kind() {
        let no_files = Kind::of_read(super::super::server_reads::NO_FILES);
        assert_eq!(no_files, Kind::NoFiles);
        assert_eq!(no_files.as_str(), "sftp_unavailable");
        assert!(no_files.message().contains("Do not call"));
        let no_shell = Kind::of_read(super::super::server_reads::NO_SHELL);
        assert_eq!(no_shell, Kind::NoShell);
        assert_eq!(no_shell.as_str(), "shell_unavailable");
        assert!(no_shell.message().contains("Do not call"));
        for other in [
            "",
            "connection reset by peer",
            "This SSH connection runs no commands",
        ] {
            assert_eq!(Kind::of_read(other), Kind::Failed, "{other:?}");
        }
    }

    #[test]
    fn allow_sends_the_snapshot_whatever_happens_to_the_source() {
        for change in ["none", "replaced", "unreadable"] {
            let rig = rig();
            let card = asking(rig.deliver(&read_frame("S")));
            match change {
                "replaced" => rig.host.set("web-01", "B-MARK"),
                "unreadable" => *rig.host.fail.lock().unwrap() = true,
                _ => {}
            }
            assert_eq!(
                rig.executor.decide(&card.call_id, Decision::Allow),
                Handled::Answered(None),
                "{change}"
            );
            let sent = rig.sink.results();
            assert_eq!(sent.len(), 1, "{change}");
            assert_eq!(
                sent[0]["data"],
                json!({"lines": ["A-web01"], "redacted": 0, "truncated": false, "version": "v1"}),
                "{change}"
            );
            assert_eq!(
                digest(&canonical(&sent[0]["data"])),
                card.content_digest,
                "{change}"
            );
            assert_eq!(
                (rig.host.reads(), &*card.content),
                (
                    1,
                    r#"{"lines":["A-web01"],"redacted":0,"truncated":false,"version":"v1"}"#
                ),
                "{change}"
            );
        }
    }

    #[test]
    fn decline_expiry_and_revocation_send_no_content() {
        let rig = rig();
        let declined = asking(rig.deliver(&read_frame("S")));
        assert_eq!(
            rig.executor.decide(&declined.call_id, Decision::Decline),
            Handled::Answered(Some(Kind::Declined))
        );
        // A window too short to leave the person time is refused unread (owner decision D4).
        let reads = rig.host.reads();
        let mut short = read_frame("S");
        short["timeout_ms"] = json!(50);
        assert_eq!(
            rig.deliver(&short),
            Handled::Answered(Some(Kind::InsufficientTime))
        );
        assert_eq!(rig.host.reads(), reads, "nothing was read");
        let expired = asking(rig.deliver(&read_frame("S")));
        assert_eq!(
            rig.executor.decide_at(
                &expired.call_id,
                Decision::Allow,
                expired.expires + Duration::from_millis(1)
            ),
            Handled::Answered(Some(Kind::Expired))
        );
        let swept = asking(rig.deliver(&read_frame("S")));
        assert_eq!(
            rig.executor
                .expire_due(Instant::now() + Duration::from_secs(3600)),
            vec![swept.call_id.clone()]
        );
        let revoked = asking(rig.deliver(&read_frame("S")));
        assert_eq!(
            with_session(&rig.executor, |state| state.tools = metadata_only()),
            vec![revoked.call_id.clone()]
        );
        assert_eq!(
            rig.executor.decide(&revoked.call_id, Decision::Allow),
            Handled::Silent(Silent::NotPending)
        );
        let kinds = [
            "declined",
            "insufficient_time",
            "expired",
            "expired",
            "not_permitted",
        ]
        .map(|kind| Some(kind.to_owned()));
        assert_eq!(rig.sink.kinds(), kinds);
        assert!(!rig.sink.body().contains("A-web01"));
    }

    fn confirming(handled: Handled) -> Confirmation {
        match handled {
            Handled::Confirming(confirmation) => *confirmation,
            other => panic!("expected a question, got {other:?}"),
        }
    }

    /// M3b review: a place that can end unnoticed is asked for again once the person allows its
    /// card. Allow alone sends nothing, and only a place still there gets the content sent.
    #[test]
    fn an_allowed_card_is_sent_only_if_its_place_is_still_there() {
        for there in [true, false] {
            let rig = rig();
            *rig.host.there.lock().unwrap() = Some(there);
            let card = asking(rig.deliver(&read_frame("S")));
            assert!(rig.host.asked_again.lock().unwrap().is_empty());
            let confirmation = confirming(rig.executor.decide(&card.call_id, Decision::Allow));
            assert!(
                rig.results().is_empty(),
                "nothing is sent before the answer"
            );

            let expected = (!there).then_some(Kind::NotConnected);
            assert_eq!(
                rig.executor.confirm(&confirmation),
                Handled::Answered(expected)
            );
            let asked = rig.host.asked_again.lock().unwrap().clone();
            assert_eq!(asked, [rig.executor.session_identity("S").unwrap()]);
            assert_eq!(rig.results().len(), 1);
            assert_eq!(rig.sink.body().contains("A-web01"), there);
            // Answered once: the same question sends nothing more, and neither does another Allow.
            assert_eq!(
                rig.executor.confirm(&confirmation),
                Handled::Silent(Silent::NotPending)
            );
            assert_eq!(
                rig.executor.decide(&card.call_id, Decision::Allow),
                Handled::Silent(Silent::NotPending)
            );
            assert_eq!(rig.results().len(), 1);
        }
    }

    /// While the place is asked for, the card can still end: whatever it is bound to must hold
    /// after the answer too.
    #[test]
    fn what_changes_during_the_question_still_ends_the_card() {
        type Change = fn(&Rig, &Card);
        let changes: [(&str, Change); 5] = [
            ("declined", |rig, card| {
                rig.executor.decide(&card.call_id, Decision::Decline);
            }),
            ("cancelled", |rig, card| {
                assert!(rig.executor.cancel(&card.call_id));
            }),
            ("left", |rig, _| {
                rig.executor.identity_changed("web-01", "deploy", None);
            }),
            ("recipient", |rig, _| {
                rig.executor.settings_changed(1, "provider-b");
            }),
            ("runtime", |rig, _| {
                rig.executor.connection_replaced(G + 1);
            }),
        ];
        for (what, change) in changes {
            let rig = rig();
            *rig.host.there.lock().unwrap() = Some(true);
            let (entered, reached) = mpsc::channel();
            let (resume, release) = mpsc::channel();
            *rig.host.hold_question.lock().unwrap() = Some((entered, release));
            let card = asking(rig.deliver(&read_frame("S")));
            let confirmation = confirming(rig.executor.decide(&card.call_id, Decision::Allow));
            let executor = Arc::clone(&rig.executor);
            let asking = std::thread::spawn(move || executor.confirm(&confirmation));
            reached.recv_timeout(Duration::from_secs(5)).unwrap();
            change(&rig, &card);
            resume.send(()).unwrap();
            let handled = asking.join().unwrap();
            assert!(matches!(handled, Handled::Silent(_)), "{what}: {handled:?}");
            assert!(!rig.sink.body().contains("A-web01"), "{what}");
        }
    }

    // ------------------------------------------------------------ admitted reads (slice 6)

    impl Rig {
        /// Admits a frame at `now`, as Octos delivers it, for a read.
        fn admitted(&self, frame: &Value, now: Instant) -> ReadTicket {
            if let Some(call_id) = frame.get("call_id").and_then(Value::as_str) {
                self.sink.pending.lock().unwrap().insert(call_id.to_owned());
            }
            match self.executor.admit(G, frame, now, now) {
                Admitted::Read(ticket) => *ticket,
                Admitted::Done(handled) => panic!("expected a read, got {handled:?}"),
            }
        }
        fn results_for(&self, call_id: &str) -> usize {
            let sent = self.results().into_iter();
            sent.filter(|params| params["call_id"] == call_id).count()
        }
        fn results(&self) -> Vec<Value> {
            self.sink.results()
        }
    }

    fn read_value() -> Result<Value, Kind> {
        Ok(json!({"lines": ["A-web01"], "redacted": 0, "truncated": false, "version": "v1"}))
    }

    fn windowed(mut frame: Value, ms: u64) -> Value {
        frame["timeout_ms"] = json!(ms);
        frame
    }

    /// D3 and D4: a read's deadline is absolute from the call's receipt. A metadata read gets 30
    /// seconds; a content read 60, but never so long that less than 30 seconds are left for the
    /// person, and is refused unread when even that is gone. A result at or past the deadline is
    /// answered as late, whatever it holds.
    #[test]
    fn a_read_completes_only_before_its_deadline() {
        let ms = Duration::from_millis(1);
        let t0 = Instant::now();
        let disks = || frame("S", DISKS, json!({}));
        for (frame, deadline, late) in [
            (disks(), t0 + READ_METADATA, Kind::Timeout),
            // A call window shorter than the metadata deadline caps it: 20 seconds less the
            // transport allowance and the report margin.
            (
                windowed(disks(), 20_000),
                t0 + Duration::from_secs(8),
                Kind::Timeout,
            ),
            (read_frame("S"), t0 + READ_CONTENT, Kind::Timeout),
            // 102 seconds less 12 of margins: both limits fall at 60, and the person's time is
            // what the call is refused for.
            (
                windowed(read_frame("S"), 102_000),
                t0 + READ_CONTENT,
                Kind::InsufficientTime,
            ),
            // 80 seconds less 12 of margins leave 38 to read and 30 to decide.
            (
                windowed(read_frame("S"), 80_000),
                t0 + Duration::from_secs(38),
                Kind::InsufficientTime,
            ),
        ] {
            let rig = rig();
            let ticket = rig.admitted(&frame, t0);
            assert_eq!(ticket.deadline, deadline);
            let on_time = rig.admitted(&frame_again(&frame), t0);
            let in_time = rig.executor.complete(&on_time, read_value(), deadline - ms);
            assert!(
                matches!(in_time, Handled::Answered(None) | Handled::Asking(_)),
                "{in_time:?}"
            );
            let at = rig.executor.complete(&ticket, read_value(), deadline);
            assert_eq!(at, Handled::Answered(Some(late)));
            assert!(ticket.cancel.load(Ordering::Acquire), "told to stop");
            assert!(!rig.sink.body().contains("A-web01") || frame["name"] == DISKS);
        }
        // A window that leaves 30 seconds or less to decide is refused unread; a window within its
        // margins is answered late at once.
        let rig = rig();
        let short = windowed(frame("S", DISKS, json!({})), 12_000);
        assert_eq!(
            rig.executor.admit(G, &short, t0, t0).handled(),
            Some(Handled::Answered(Some(Kind::Timeout)))
        );
        for ms in [42_000, 30_000] {
            let frame = windowed(read_frame("S"), ms);
            assert_eq!(
                rig.executor.admit(G, &frame, t0, t0).handled(),
                Some(Handled::Answered(Some(Kind::InsufficientTime)))
            );
        }
        let frame = windowed(read_frame("S"), 42_001);
        assert!(matches!(
            rig.executor.admit(G, &frame, t0, t0),
            Admitted::Read(_)
        ));
    }

    /// Slice 6 review 1, finding 1: a caller's `now`, taken before its own checks, cannot make a
    /// result late in fact look on time: the deadline is checked against the clock as well, just
    /// before anything leaves. A failure past the deadline is answered as late too.
    #[test]
    fn a_stale_clock_cannot_publish_a_late_result() {
        let rig = rig();
        for result in [read_value(), Err(Kind::Failed)] {
            let stale = Instant::now();
            // Received so that 30 ms of its 30 s metadata deadline are left.
            let received = stale - (READ_METADATA - Duration::from_millis(30));
            let frame = frame("S", DISKS, json!({}));
            rig.sink
                .pending
                .lock()
                .unwrap()
                .insert(frame["call_id"].as_str().unwrap().to_owned());
            let Admitted::Read(ticket) = rig.executor.admit(G, &frame, received, stale) else {
                panic!("admitted")
            };
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(
                rig.executor.complete(&ticket, result, stale),
                Handled::Answered(Some(Kind::Timeout))
            );
        }
        assert_eq!(
            rig.sink.kinds(),
            [Some("timeout".to_owned()), Some("timeout".to_owned())]
        );
    }

    /// The same call under a new id and occurrence.
    fn frame_again(frame: &Value) -> Value {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut again = frame.clone();
        again["call_id"] = json!(format!("call-{n}"));
        again["tool_call_id"] = json!(format!("tc-{n}"));
        again["turn_id"] = json!(format!("T-{n}"));
        again
    }

    /// A read the sweep reaches past its deadline is answered then, and told to stop: a stuck
    /// reader never keeps a call open. Its result, if it comes, is dropped, as is a cancelled or
    /// retired call's.
    #[test]
    fn a_late_cancelled_or_retired_read_sends_nothing_more() {
        let rig = rig();
        let t0 = Instant::now();
        let ticket = rig.admitted(&frame("S", DISKS, json!({})), t0);
        assert!(
            rig.executor
                .expire_due(t0 + READ_METADATA - Duration::from_millis(1))
                .is_empty(),
            "still within its deadline"
        );
        assert_eq!(
            rig.executor.expire_due(t0 + READ_METADATA),
            vec![ticket.call_id.clone()]
        );
        assert!(ticket.cancel.load(Ordering::Acquire));
        assert_eq!(rig.sink.kinds(), [Some("timeout".to_owned())]);
        assert_eq!(
            rig.executor.complete(&ticket, read_value(), t0),
            Handled::Silent(Silent::Late)
        );
        assert_eq!(rig.results_for(&ticket.call_id), 1);

        let content = rig.admitted(&read_frame("S"), t0);
        assert_eq!(
            rig.executor.expire_due(t0 + READ_CONTENT),
            vec![content.call_id.clone()]
        );
        assert_eq!(rig.sink.kinds()[1], Some("timeout".to_owned()));

        let cancelled = rig.admitted(&read_frame("S"), t0);
        assert!(rig.executor.cancel(&cancelled.call_id));
        assert!(cancelled.cancel.load(Ordering::Acquire));
        assert_eq!(
            rig.executor.complete(&cancelled, read_value(), t0),
            Handled::Silent(Silent::Cancelled)
        );
        assert_eq!(rig.results_for(&cancelled.call_id), 0);

        let retired = rig.admitted(&read_frame("S"), t0);
        rig.executor.retire();
        assert!(retired.cancel.load(Ordering::Acquire));
        assert_eq!(
            rig.executor.complete(&retired, read_value(), t0),
            Handled::Silent(Silent::StaleConnection)
        );
        assert_eq!(rig.results_for(&retired.call_id), 0);
        assert!(!rig.sink.body().contains("A-web01"));
    }

    /// A binding change while a read is in progress answers it at once: the permission was
    /// revoked, or the server's SSH connection was made again. Its result is dropped.
    #[test]
    fn a_binding_change_during_a_read_answers_it_at_once() {
        let rig = rig();
        let t0 = Instant::now();
        let revoked = rig.admitted(&read_frame("S"), t0);
        assert_eq!(
            with_session(&rig.executor, |state| state.tools = metadata_only()),
            vec![revoked.call_id.clone()]
        );
        assert!(revoked.cancel.load(Ordering::Acquire));
        assert_eq!(rig.sink.kinds(), [Some("not_permitted".to_owned())]);
        assert_eq!(
            rig.executor.complete(&revoked, read_value(), t0),
            Handled::Silent(Silent::Late)
        );

        let rig = rig_with(context());
        let reconnected = rig.admitted(&read_frame("S"), t0);
        let identity = reconnected.identity.clone();
        let voided = rig.executor.identity_changed(
            &identity.server,
            &identity.account,
            identity
                .ssh_generation
                .map(|generation| (generation + 1, auth())),
        );
        assert_eq!(voided, vec![reconnected.call_id.clone()]);
        assert!(reconnected.cancel.load(Ordering::Acquire));
        assert!(matches!(
            rig.executor.complete(&reconnected, read_value(), t0),
            Handled::Silent(_)
        ));
        assert!(!rig.sink.body().contains("A-web01"));
    }

    #[test]
    fn secrets_are_redacted_before_the_snapshot() {
        let rig = rig();
        rig.host
            .set("web-01", "conf with s3cr3t-value and password=hunter2");
        let card = asking(rig.deliver(&read_frame("S")));
        assert_eq!(card.redactions, 2);
        assert!(!card.content.contains("s3cr3t-value") && !card.content.contains("hunter2"));
        rig.executor.decide(&card.call_id, Decision::Allow);
        let body = rig.sink.body();
        assert!(
            !body.contains("s3cr3t-value") && !body.contains("hunter2"),
            "{body}"
        );
        assert_eq!(
            digest(&canonical(&rig.sink.results()[0]["data"])),
            card.content_digest
        );
    }

    /// Review 2, P1: a range holding one line of a key block, whose other lines the reader sent as
    /// context, shows the person nothing of it; the card is exactly what is sent, without the
    /// context. A range of nothing but a cut-off key is refused, with no card.
    #[test]
    fn a_range_inside_a_key_block_shows_nothing_of_it() {
        let rig = rig();
        let body = "SYNTHETICMARKERONLYXABCDEFGH0345";
        rig.host.data.lock().unwrap().insert(
            "web-01".into(),
            json!({
                "lines": [body],
                "context_before": ["ordinary", "-----BEGIN PRIVATE KEY-----"],
                "context_after": ["-----END PRIVATE KEY-----", "after"],
                "version": "v1",
            }),
        );
        let card = asking(rig.deliver(&read_frame("S")));
        assert!(!card.content.contains("SYNTHETIC"), "{}", card.content);
        assert!(!card.content.contains("context") && !card.content.contains("ordinary"));
        assert_eq!(
            &*card.content,
            r#"{"lines":["[redacted]"],"redacted":1,"truncated":false,"version":"v1"}"#
        );
        rig.executor.decide(&card.call_id, Decision::Allow);
        assert_eq!(
            digest(&canonical(&rig.sink.results()[0]["data"])),
            card.content_digest
        );

        rig.host.data.lock().unwrap().insert(
            "web-01".into(),
            json!({"lines": [body], "context_before": [body], "context_after": [body]}),
        );
        assert_eq!(
            rig.deliver(&read_frame("S")),
            Handled::Answered(Some(Kind::AmbiguousRange))
        );
        assert!(!rig.sink.body().contains("SYNTHETIC"));
    }

    #[test]
    fn an_unreadable_source_asks_nothing() {
        let rig = rig();
        *rig.host.fail.lock().unwrap() = true;
        assert_eq!(
            rig.deliver(&read_frame("S")),
            Handled::Answered(Some(Kind::Failed))
        );
        assert_eq!(rig.sink.kinds(), vec![Some("failed".to_owned())]);
    }

    // ------------------------------------------------------------ routing by server identity (M0
    // C10.1, C6.6)

    #[test]
    fn every_call_reads_its_own_sessions_server() {
        let rig = rig();
        for session in ["S", "S2"] {
            assert_eq!(
                rig.deliver(&frame(session, DISKS, json!({}))),
                Handled::Answered(None)
            );
        }
        let fetched = rig.host.fetched.lock().unwrap().clone();
        assert_eq!(
            fetched,
            [
                (DISKS.to_owned(), "web-01".to_owned()),
                (DISKS.to_owned(), "web-02".to_owned())
            ]
        );
        let data: Vec<Value> = rig
            .sink
            .results()
            .iter()
            .map(|params| params["data"].clone())
            .collect();
        assert_eq!(
            data,
            [
                json!({"lines": ["A-web01"], "redacted": 0, "truncated": false, "version": "v1"}),
                json!({"lines": ["A-web02"], "redacted": 0, "truncated": false, "version": "v1"})
            ]
        );
    }

    #[test]
    fn cards_for_two_servers_send_their_own_snapshots_in_any_order() {
        let rig = rig();
        let first = asking(rig.deliver(&read_frame("S")));
        let second = asking(rig.deliver(&read_frame("S2")));
        rig.host.set("web-01", "LATE-1");
        rig.host.set("web-02", "LATE-2");
        rig.executor.decide(&second.call_id, Decision::Allow);
        rig.executor.decide(&first.call_id, Decision::Allow);
        let sent: Vec<(String, Value)> = rig
            .sink
            .results()
            .into_iter()
            .map(|params| {
                (
                    params["call_id"].as_str().unwrap().to_owned(),
                    params["data"]["lines"][0].clone(),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [
                (second.call_id, json!("A-web02")),
                (first.call_id, json!("A-web01"))
            ]
        );
        assert!(!rig.sink.body().contains("LATE"));
    }

    // ------------------------------------------------------------ validation and the binding (M0
    // C11.11)

    #[test]
    fn malformed_calls_are_refused_before_a_claim() {
        let rig = rig();
        let base = read_frame("S");
        let mut variants: Vec<(String, Value)> = Vec::new();
        for field in [
            "turn_id",
            "tool_call_id",
            "name",
            "call_id",
            "args_digest",
            "session_id",
            "args",
        ] {
            let mut missing = base.clone();
            missing.as_object_mut().unwrap().remove(field);
            variants.push((format!("missing {field}"), missing));
        }
        for field in ["turn_id", "tool_call_id", "name"] {
            let mut empty = base.clone();
            empty[field] = json!("");
            variants.push((format!("empty {field}"), empty));
        }
        for (field, value) in [
            ("args", json!(["systemctl"])),
            ("tools_version", json!("3")),
            ("tools_version", json!(true)),
            ("confirm_required", json!("yes")),
        ] {
            let mut wrong = base.clone();
            wrong[field] = value.clone();
            variants.push((format!("{field} = {value}"), wrong));
        }
        variants.push(("not an object".into(), json!(["call"])));
        let mut refused = 0;
        for (label, variant) in variants {
            let handled = rig.deliver(&variant);
            let addressable =
                variant.get("call_id").is_some() && variant.get("session_id").is_some();
            let expected = if addressable {
                refused += 1;
                Handled::Answered(Some(Kind::InvalidArgs))
            } else {
                Handled::Silent(Silent::Unaddressable)
            };
            assert_eq!(handled, expected, "{label}");
        }
        assert_eq!(
            rig.sink.kinds(),
            vec![Some("invalid_args".to_owned()); refused]
        );
        assert_eq!(rig.host.reads(), 0);
        // Nothing was claimed: the well-formed frame with the same ids is handled normally.
        asking(rig.deliver(&base));
    }

    #[test]
    fn a_second_frame_cannot_change_an_open_card() {
        let rig = rig();
        let base = read_frame("S");
        let card = asking(rig.deliver(&base));
        let mut changed_args = base.clone();
        changed_args["args"] = json!({"path": "/etc/shadow"});
        changed_args["args_digest"] = json!(args_digest(&changed_args["args"]));
        let mut variants = vec![changed_args];
        for (field, value) in [
            ("turn_id", json!("T-other")),
            ("tool_call_id", json!("tc-other")),
            ("name", json!("arcnix.server.logs")),
            ("session_id", json!("S2")),
            ("tools_version", json!(4)),
            ("args_digest", json!(format!("sha256:{}", "0".repeat(64)))),
            ("call_id", json!("call-other")),
        ] {
            let mut variant = base.clone();
            variant[field] = value;
            variants.push(variant);
        }
        // Slice 2 review, finding 2: under the live call's id nothing is answered; another id
        // claiming the same occurrence is refused under its own id.
        for variant in &variants {
            let expected = if variant["call_id"] == base["call_id"] {
                Handled::Silent(Silent::Conflicting)
            } else {
                Handled::Answered(Some(Kind::NotApproved))
            };
            assert_eq!(rig.deliver(variant), expected, "{variant}");
        }
        // The panel's copy of the card is not what is sent.
        let mut copy = card.clone();
        copy.content = r#"{"lines":["edited"],"version":"v1"}"#.into();
        assert_eq!(
            rig.executor.decide(&copy.call_id, Decision::Allow),
            Handled::Answered(None)
        );
        let data: Vec<Value> = rig
            .sink
            .results()
            .into_iter()
            .filter(|params| params["ok"] == json!(true))
            .collect();
        assert_eq!(data.len(), 1);
        assert_eq!(
            data[0]["data"],
            json!({"lines": ["A-web01"], "redacted": 0, "truncated": false, "version": "v1"})
        );
        assert_eq!(rig.host.reads(), 1);
        assert!(rig.sink.late().is_empty(), "{:?}", rig.sink.late());
    }

    #[test]
    fn the_digest_and_the_tool_must_match() {
        let rig = rig();
        let mut forged = read_frame("S");
        forged["args"] = json!({"path": "/etc/shadow"});
        assert_eq!(
            rig.deliver(&forged),
            Handled::Answered(Some(Kind::NotApproved))
        );
        let unknown = frame("S", "arcnix.server.reboot", json!({"command": "id"}));
        assert_eq!(
            rig.deliver(&unknown),
            Handled::Answered(Some(Kind::NotApproved))
        );
        assert_eq!(rig.host.reads(), 0);
    }

    // ------------------------------------------------------------ registration and permission (M0
    // C11.8)

    #[test]
    fn registration_and_permission_belong_to_the_calls_session() {
        let mut context = context();
        context.sessions.get_mut("S").unwrap().tools = metadata_only();
        let mut other_generation = session("web-03");
        other_generation.registration = Some(Registration {
            generation: G - 1,
            version: 3,
        });
        context.sessions.insert("S4".into(), other_generation);
        let rig = rig_with(context);
        let mut newer = read_frame("S2");
        newer["tools_version"] = json!(4);
        let mut missing = read_frame("S2");
        missing.as_object_mut().unwrap().remove("tools_version");
        let cases = [
            (newer, Kind::StaleRegistration),
            (missing, Kind::StaleRegistration),
            (read_frame("S3"), Kind::StaleRegistration),
            (read_frame("S4"), Kind::StaleRegistration),
            (read_frame("S"), Kind::NotPermitted),
        ];
        for (call, kind) in cases {
            assert_eq!(rig.deliver(&call), Handled::Answered(Some(kind)), "{call}");
        }
        assert_eq!(rig.host.reads(), 0);
        asking(rig.deliver(&read_frame("S2")));
        assert_eq!(
            rig.deliver(&frame("S", DISKS, json!({}))),
            Handled::Answered(None)
        );
    }

    /// Review 2: a session whose connection has no authenticated identity reads nothing, even with
    /// a generation.
    #[test]
    fn a_call_without_an_authenticated_connection_reads_nothing() {
        let rig = rig();
        with_session(&rig.executor, |s| s.identity.authenticated = None);
        assert_eq!(
            rig.deliver(&frame("S", DISKS, json!({}))),
            Handled::Answered(Some(Kind::NotConnected))
        );
        assert_eq!(rig.host.reads(), 0);
    }

    // ------------------------------------------------------------ changes against the send (M0
    // C11.12)

    type Change = fn(&Exec) -> Vec<String>;

    fn change(
        label: &'static str,
        change: Change,
        kind: Option<&'static str>,
    ) -> (&'static str, Change, Option<&'static str>) {
        (label, change, kind)
    }

    fn changes() -> Vec<(&'static str, Change, Option<&'static str>)> {
        vec![
            change("retired", |e| e.retire(), None),
            change(
                "connection replaced",
                |e| e.connection_replaced(G + 1),
                None,
            ),
            change(
                "settings revision",
                |e| e.settings_changed(2, "provider-a"),
                Some("config_changed"),
            ),
            change(
                "recipient",
                |e| e.settings_changed(1, "provider-b"),
                Some("recipient_changed"),
            ),
            change(
                "tools removed",
                |e| with_session(e, |s| s.tools = metadata_only()),
                Some("not_permitted"),
            ),
            change(
                "registration",
                |e| {
                    with_session(e, |s| {
                        s.registration = Some(Registration {
                            generation: G,
                            version: 4,
                        })
                    })
                },
                Some("stale_registration"),
            ),
            change(
                "account",
                |e| with_session(e, |s| s.identity.account = "root".into()),
                Some("identity_changed"),
            ),
            change(
                "server",
                |e| with_session(e, |s| s.identity.server = "web-02".into()),
                Some("identity_changed"),
            ),
            change(
                "ssh lost",
                |e| e.identity_changed("web-01", "deploy", None),
                Some("not_connected"),
            ),
            change(
                "ssh reconnected",
                |e| e.identity_changed("web-01", "deploy", Some((2, auth()))),
                Some("not_connected"),
            ),
            change(
                "ssh without an authenticated identity",
                |e| with_session(e, |s| s.identity.authenticated = None),
                Some("not_connected"),
            ),
            // Review 2: the same connection, but authenticated for an identity no longer saved.
            change(
                "ssh authenticated for another identity",
                |e| {
                    let other = crate::automation::copilot::servers::Identity::from_digest("other");
                    e.identity_changed("web-01", "deploy", Some((1, other)))
                },
                Some("not_connected"),
            ),
        ]
    }

    #[test]
    fn a_change_that_comes_first_sends_nothing() {
        for (label, change, kind) in changes() {
            let rig = rig();
            let card = asking(rig.deliver(&read_frame("S")));
            assert_eq!(change(&rig.executor), vec![card.call_id.clone()], "{label}");
            assert_eq!(
                rig.executor.decide(&card.call_id, Decision::Allow),
                Handled::Silent(Silent::NotPending)
            );
            assert_eq!(
                rig.sink.kinds(),
                kind.map(|kind| Some(kind.to_owned()))
                    .into_iter()
                    .collect::<Vec<_>>()
            );
            assert!(!rig.sink.body().contains("A-web01"), "{label}");
        }
    }

    #[test]
    fn a_change_during_the_send_waits_until_the_result_is_written() {
        for (label, change, _) in changes() {
            let rig = rig();
            let card = asking(rig.deliver(&read_frame("S")));
            let (reached, release) = rig.sink.hold_next();
            let sending = {
                let executor = Arc::clone(&rig.executor);
                thread::spawn(move || executor.decide(&card.call_id, Decision::Allow))
            };
            reached.recv_timeout(Duration::from_secs(5)).unwrap();
            let changing = {
                let executor = Arc::clone(&rig.executor);
                thread::spawn(move || change(&executor))
            };
            thread::sleep(Duration::from_millis(100));
            assert!(
                !changing.is_finished(),
                "{label}: the change ran during the send"
            );
            release.send(()).unwrap();
            assert_eq!(sending.join().unwrap(), Handled::Answered(None), "{label}");
            assert_eq!(changing.join().unwrap(), Vec::<String>::new(), "{label}");
            let sent = rig.sink.results();
            assert_eq!(
                (sent.len(), &sent[0]["data"]["lines"][0]),
                (1, &json!("A-web01")),
                "{label}"
            );
        }
    }

    #[test]
    fn a_reconnect_voids_only_its_own_servers_cards() {
        let rig = rig();
        let kept = asking(rig.deliver(&read_frame("S")));
        let stale = asking(rig.deliver(&read_frame("S2")));
        assert_eq!(
            rig.executor.identity_changed("web-02", "deploy", None),
            vec![stale.call_id.clone()]
        );
        assert_eq!(
            rig.executor
                .identity_changed("web-02", "deploy", Some((2, auth()))),
            Vec::<String>::new()
        );
        assert_eq!(
            rig.executor.decide(&stale.call_id, Decision::Allow),
            Handled::Silent(Silent::NotPending)
        );
        assert_eq!(
            rig.executor.decide(&kept.call_id, Decision::Allow),
            Handled::Answered(None)
        );
        rig.host.set("web-02", "NEW-web02");
        let fresh = asking(rig.deliver(&read_frame("S2")));
        assert_eq!(
            rig.executor.decide(&fresh.call_id, Decision::Allow),
            Handled::Answered(None)
        );
        let body = rig.sink.body();
        assert!(
            !body.contains("A-web02") && body.contains("A-web01") && body.contains("NEW-web02"),
            "{body}"
        );
        // Without the lost event, the new generation alone refuses the old card.
        let rig = self::rig();
        let old = asking(rig.deliver(&read_frame("S2")));
        assert_eq!(
            rig.executor
                .identity_changed("web-02", "deploy", Some((2, auth()))),
            vec![old.call_id]
        );
        assert_eq!(rig.sink.kinds(), vec![Some("not_connected".to_owned())]);
    }

    // ------------------------------------------------------------ slice 2 review

    /// Finding 1: a known secret never leaves, however short, in an automatic metadata result or
    /// a card's preview.
    #[test]
    fn short_known_secrets_never_leave() {
        let rig = rig();
        rig.host.data.lock().unwrap().insert(
            "web-01".into(),
            json!({"accounts": [],
                "services": [{"unit": "k3y-backup", "state": "active"}, {"unit": "nginx"}],
                "k3y": "label", "note": "s3cr3t-value"}),
        );
        let services = frame("S", "arcnix.server.services", json!({}));
        assert_eq!(rig.deliver(&services), Handled::Answered(None));
        let body = rig.sink.body();
        assert!(
            !body.contains("k3y") && !body.contains("s3cr3t-value") && body.contains("nginx"),
            "{body}"
        );
        rig.host.set("web-01", "uses k3y and abc");
        let card = asking(rig.deliver(&read_frame("S")));
        assert_eq!(
            &*card.content,
            r#"{"lines":["uses [redacted:known] and abc"],"redacted":1,"truncated":false,"version":"v1"}"#
        );
        rig.executor.decide(&card.call_id, Decision::Allow);
        assert!(!rig.sink.body().contains("k3y"));
    }

    /// Finding 2: a repeated or conflicting frame never settles a call that is still live.
    #[test]
    fn a_repeated_frame_never_settles_a_live_call() {
        let rig = rig();
        let call = read_frame("S");
        let card = asking(rig.deliver(&call));
        assert_eq!(rig.deliver(&call), Handled::Silent(Silent::Coalesced));
        let mut malformed = call.clone();
        malformed.as_object_mut().unwrap().remove("turn_id");
        assert_eq!(
            rig.deliver(&malformed),
            Handled::Silent(Silent::Conflicting)
        );
        assert!(rig.sink.results().is_empty());
        assert_eq!(
            rig.executor.decide(&card.call_id, Decision::Allow),
            Handled::Answered(None)
        );
        let sent = rig.sink.results();
        assert_eq!(
            (sent.len(), &sent[0]["data"]["lines"][0]),
            (1, &json!("A-web01"))
        );
        // While the first delivery is still being read.
        let reading = frame("S", DISKS, json!({}));
        let (reached, release) = mpsc::channel();
        let (resume, held) = mpsc::channel();
        *rig.host.hold.lock().unwrap() = Some((reached, held));
        let first = {
            let (executor, sink, reading) = (
                Arc::clone(&rig.executor),
                Arc::clone(&rig.sink),
                reading.clone(),
            );
            sink.pending
                .lock()
                .unwrap()
                .insert(reading["call_id"].as_str().unwrap().to_owned());
            thread::spawn(move || executor.on_call(G, &reading))
        };
        release.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(rig.deliver(&reading), Handled::Silent(Silent::Coalesced));
        resume.send(()).unwrap();
        assert_eq!(first.join().unwrap(), Handled::Answered(None));
        assert_eq!(rig.sink.results().len(), 2);
        assert!(rig.sink.late().is_empty(), "{:?}", rig.sink.late());
    }

    /// Finding 3: a failed write is reported as such, and no later receipt claims success.
    #[test]
    fn a_failed_write_is_not_reported_as_delivered() {
        let rig = rig();
        let call = read_frame("S");
        let card = asking(rig.deliver(&call));
        *rig.sink.fail_next.lock().unwrap() = true;
        assert_eq!(
            rig.executor.decide(&card.call_id, Decision::Allow),
            Handled::Undelivered(None)
        );
        assert!(rig.sink.results().is_empty());
        // The runtime delivers the call again: it is answered `failed`, without the content.
        assert_eq!(rig.deliver(&call), Handled::Replayed(Some(Kind::Failed)));
        let body = rig.sink.body();
        assert!(
            !body.contains("A-web01") && !body.contains("finished"),
            "{body}"
        );
        assert_eq!(rig.sink.kinds(), vec![Some("failed".to_owned())]);
        *rig.sink.fail_next.lock().unwrap() = true;
        assert_eq!(
            rig.deliver(&frame("S", DISKS, json!({}))),
            Handled::Undelivered(None)
        );
        assert_eq!(rig.host.reads(), 2);
    }

    // ------------------------------------------------------------ connections, repeats and
    // cancellation

    #[test]
    fn stale_connections_get_no_answer() {
        let rig = rig();
        assert_eq!(
            rig.executor.on_call(G + 1, &read_frame("S")),
            Handled::Silent(Silent::StaleConnection)
        );
        let card = asking(rig.deliver(&read_frame("S")));
        assert_eq!(
            rig.executor.connection_replaced(G + 1),
            vec![card.call_id.clone()]
        );
        assert_eq!(
            rig.deliver(&read_frame("S")),
            Handled::Silent(Silent::StaleConnection)
        );
        assert!(rig.sink.results().is_empty());
    }

    #[test]
    fn a_repeated_delivery_gets_a_receipt_never_the_content_again() {
        let rig = rig();
        let allowed = read_frame("S");
        let card = asking(rig.deliver(&allowed));
        rig.executor.decide(&card.call_id, Decision::Allow);
        assert_eq!(rig.deliver(&allowed), Handled::Replayed(None));
        let sent = rig.sink.results();
        assert_eq!(sent[1]["data"], json!({"receipt": {"status": "finished"}}));
        assert_eq!(rig.sink.body().matches("A-web01").count(), 1);
        let declined = read_frame("S");
        let card = asking(rig.deliver(&declined));
        rig.executor.decide(&card.call_id, Decision::Decline);
        assert_eq!(
            rig.deliver(&declined),
            Handled::Replayed(Some(Kind::Declined))
        );
        assert_eq!(rig.host.reads(), 2);
    }

    #[test]
    fn a_cancelled_call_sends_nothing() {
        let rig = rig();
        let cancelled = read_frame("S");
        let card = asking(rig.deliver(&cancelled));
        assert!(rig.executor.cancel(&card.call_id));
        assert!(!rig.executor.cancel(&card.call_id));
        assert_eq!(
            rig.executor.decide(&card.call_id, Decision::Allow),
            Handled::Silent(Silent::NotPending)
        );
        assert!(rig.sink.results().is_empty());
        assert_eq!(
            rig.deliver(&cancelled),
            Handled::Replayed(Some(Kind::Cancelled))
        );
        // A cancel after the answer changes nothing.
        let answered = asking(rig.deliver(&read_frame("S")));
        rig.executor.decide(&answered.call_id, Decision::Allow);
        assert!(!rig.executor.cancel(&answered.call_id));
    }

    /// Slice 5 review 3: typed arguments are checked before anything is read. Every refusal is
    /// `invalid_args`, and the server is never asked.
    #[test]
    fn invalid_arguments_are_refused_before_any_read() {
        let rig = rig();
        let cases = [
            ("arcnix.server.processes", json!({"server": "web-02"})),
            ("arcnix.server.service_status", json!({"unit": ""})),
            ("arcnix.server.service_status", json!({"unit": "--all"})),
            ("arcnix.files.list", json!({"path": "relative/dir"})),
            (
                "arcnix.files.read",
                json!({"path": "/f", "start": 9, "end": 8}),
            ),
            (
                "arcnix.files.read",
                json!({"path": "/f", "start": 1, "end": 501}),
            ),
            ("arcnix.server.logs", json!({"lines": 501})),
            ("arcnix.server.logs", json!({"lines": "100"})),
            ("arcnix.terminal.read", json!({"tab": "t-1", "lines": 201})),
            (
                "arcnix.command.draft",
                json!({"command": "ls\nrm -rf ~", "reason": "x"}),
            ),
            (
                "arcnix.command.draft",
                json!({"command": "ls", "reason": "x", "run": true}),
            ),
        ];
        for (tool, args) in &cases {
            assert_eq!(
                rig.deliver(&frame("S", tool, args.clone())),
                Handled::Answered(Some(Kind::InvalidArgs)),
                "{tool} {args}"
            );
        }
        assert_eq!(rig.host.reads(), 0);
        assert_eq!(
            rig.sink.kinds(),
            vec![Some("invalid_args".to_owned()); cases.len()]
        );
    }

    /// A terminal read names one of its own server's tabs: another server's tab is refused before
    /// the read, and so is any tab while the host lists none.
    #[test]
    fn a_terminal_tab_must_belong_to_the_calls_server() {
        let rig = rig();
        let terminal =
            |session: &str, tab: &str| frame(session, "arcnix.terminal.read", json!({"tab": tab}));
        assert_eq!(
            rig.deliver(&terminal("S", "tab-1")),
            Handled::Answered(Some(Kind::InvalidArgs)),
            "no tabs listed"
        );
        rig.host.tabs.lock().unwrap().extend([
            ("web-01".to_owned(), vec!["tab-1".to_owned()]),
            ("web-02".to_owned(), vec!["tab-2".to_owned()]),
        ]);
        assert_eq!(
            rig.deliver(&terminal("S", "tab-2")),
            Handled::Answered(Some(Kind::InvalidArgs)),
            "web-02's tab from web-01's session"
        );
        assert_eq!(rig.host.reads(), 0);
        let card = asking(rig.deliver(&terminal("S", "tab-1")));
        assert_eq!(card.server, "web-01");
        assert_eq!(rig.host.reads(), 1);
    }

    /// Results are held to their limits after redaction: the lines asked for, newest kept for
    /// logs; a result of the wrong shape fails, and metadata over the result limit is refused.
    #[test]
    fn results_are_held_to_their_limits() {
        let rig = rig();
        let many: Vec<String> = (0..600).map(|n| format!("line {n} k3y")).collect();
        rig.host
            .data
            .lock()
            .unwrap()
            .insert("web-01".into(), json!({"lines": many}));
        let card = asking(rig.deliver(&frame("S", "arcnix.server.logs", json!({}))));
        let content: Value = serde_json::from_str(&card.content).unwrap();
        let lines = content["lines"].as_array().unwrap();
        assert_eq!(lines.len() as u64, args::LOG_LINES_DEFAULT);
        assert_eq!(lines[0], json!("line 500 [redacted:known]"));
        assert_eq!(content["omitted_lines"], json!(500));
        // F2: the report counts what is sent, and the card agrees.
        assert_eq!(content["truncated"], json!(true));
        assert_eq!(content["redacted"], json!(args::LOG_LINES_DEFAULT));
        assert_eq!(card.redactions as u64, args::LOG_LINES_DEFAULT);

        rig.host
            .data
            .lock()
            .unwrap()
            .insert("web-01".into(), json!({"text": "not lines"}));
        assert_eq!(
            rig.deliver(&frame("S", "arcnix.server.logs", json!({}))),
            Handled::Answered(Some(Kind::Failed))
        );
        rig.host.data.lock().unwrap().insert(
            "web-01".into(),
            json!({"processes": vec!["x".repeat(100); 1_000]}),
        );
        assert_eq!(
            rig.deliver(&frame("S", "arcnix.server.processes", json!({}))),
            Handled::Answered(Some(Kind::TooLarge))
        );
        let status = json!({"active_state": "failed", "description": "free text"});
        rig.host
            .data
            .lock()
            .unwrap()
            .insert("web-01".into(), status);
        assert_eq!(
            rig.deliver(&frame(
                "S",
                "arcnix.server.service_status",
                json!({"unit": "nginx.service"})
            )),
            Handled::Answered(Some(Kind::Failed))
        );
    }

    /// Service names leave without what may name a person, and the names the copilot got work in
    /// its later calls: the server, the person and the drafts get the real ones. A name of another
    /// conversation or an earlier run is refused before anything is read.
    #[test]
    fn a_concealed_service_name_works_in_later_calls() {
        const SERVICES: &str = "arcnix.server.services";
        const STATUS: &str = "arcnix.server.service_status";
        let rig = rig();
        with_session(&rig.executor, |state| {
            state.tools = super::super::servers::tools(super::super::servers::Gates {
                tasks: true,
                ..Default::default()
            });
        });
        let answers = |data: Value| rig.host.data.lock().unwrap().insert("web-01".into(), data);
        let sent = || rig.sink.results().last().unwrap()["data"].clone();
        answers(json!({"total": 2, "accounts": ["alice"], "services": [
            {"unit": "syncthing@alice.service", "active": "failed"},
            {"unit": "nginx.service", "active": "active"},
        ]}));
        assert_eq!(
            rig.deliver(&frame("S", SERVICES, json!({}))),
            Handled::Answered(None)
        );
        let list = sent();
        assert!(!list.to_string().contains("alice"), "{list}");
        assert_eq!(list["services"][1]["unit"], "nginx.service");
        let unit = list["services"][0]["unit"].as_str().unwrap().to_owned();

        answers(json!({"unit": "syncthing@alice.service", "active_state": "failed"}));
        let status = frame("S", STATUS, json!({"unit": unit}));
        let Admitted::Read(ticket) = rig
            .executor
            .admit(G, &status, Instant::now(), Instant::now())
        else {
            panic!("a read")
        };
        let real = Args::ServiceStatus {
            unit: "syncthing@alice.service".into(),
        };
        assert_eq!(ticket.args, real, "the server is asked for the real one");
        assert_eq!(
            rig.deliver(&frame("S", STATUS, json!({"unit": unit}))),
            Handled::Answered(None)
        );
        assert_eq!(sent()["unit"], json!(unit));

        // The person sees the real name before the logs leave.
        answers(json!({"lines": ["started"]}));
        let logs = json!({"unit": unit, "lines": 5});
        let card = asking(rig.deliver(&frame("S", "arcnix.server.logs", logs)));
        assert_eq!(card.args["unit"], "syncthing@alice.service");

        let draft = json!({"command": format!("systemctl status {unit}"), "reason": "Look."});
        let Handled::Drafted(draft) = rig.deliver(&frame("S", "arcnix.command.draft", draft))
        else {
            panic!("a draft")
        };
        assert_eq!(draft.command, "systemctl status syncthing@alice.service");
        assert!(!sent().to_string().contains("alice"));

        let reads = rig.host.reads();
        let stale = json!({"unit": "syncthing@concealed-00000000.service"});
        assert_eq!(
            rig.deliver(&frame("S", STATUS, stale)),
            Handled::Answered(Some(Kind::UnknownName))
        );
        // Without the server's accounts the list cannot be told safe.
        answers(json!({"total": 0, "services": []}));
        assert_eq!(rig.host.reads(), reads);
        assert_eq!(
            rig.deliver(&frame("S", SERVICES, json!({}))),
            Handled::Answered(Some(Kind::Failed))
        );
    }

    fn in_turn(turn: &str, mut frame: Value) -> Value {
        frame["turn_id"] = json!(turn);
        frame
    }

    /// A turn makes at most 24 host tool calls: later ones are refused unread. Another turn has
    /// its own count, and an ended turn's count is forgotten.
    #[test]
    fn a_turn_makes_at_most_its_calls() {
        let rig = rig();
        let call = |turn: &str| in_turn(turn, frame("S", DISKS, json!({})));
        for _ in 0..TURN_MAX_CALLS {
            assert_eq!(rig.deliver(&call("T")), Handled::Answered(None));
        }
        assert_eq!(
            rig.deliver(&call("T")),
            Handled::Answered(Some(Kind::LimitReached))
        );
        assert_eq!(rig.host.reads(), TURN_MAX_CALLS as usize);
        assert_eq!(rig.deliver(&call("T2")), Handled::Answered(None));
        rig.executor.turn_ended("S", "T");
        assert_eq!(rig.deliver(&call("T")), Handled::Answered(None));
    }

    /// A turn receives at most 512 KiB of results. A result that would go past it is refused, no
    /// card asks for one that cannot be sent, and of two cards that each fit alone only the first
    /// allowed is sent.
    #[test]
    fn a_turn_receives_at_most_its_result_bytes() {
        let rig = rig();
        // Prose-like (it has spaces), so it is never taken for part of a cut-off key.
        let line = "x ".repeat(30_000);
        rig.host
            .data
            .lock()
            .unwrap()
            .insert("web-01".into(), json!({"lines": [line], "version": "v1"}));
        let size = canonical(
            &json!({"lines": [line], "redacted": 0, "truncated": false, "version": "v1"}),
        )
        .len();
        let fit = TURN_MAX_RESULT_BYTES / size;
        assert_eq!(fit, 8);
        for _ in 0..fit - 2 {
            assert_eq!(
                rig.deliver(&in_turn("T", frame("S", DISKS, json!({})))),
                Handled::Answered(None)
            );
        }
        let first = asking(rig.deliver(&in_turn("T", read_frame("S"))));
        let second = asking(rig.deliver(&in_turn("T", read_frame("S"))));
        assert_eq!(
            rig.executor.decide(&first.call_id, Decision::Allow),
            Handled::Answered(None)
        );
        assert_eq!(
            rig.deliver(&in_turn("T", frame("S", DISKS, json!({})))),
            Handled::Answered(None)
        );
        assert_eq!(
            rig.executor.decide(&second.call_id, Decision::Allow),
            Handled::Answered(Some(Kind::LimitReached)),
            "both would not fit"
        );
        assert_eq!(
            rig.deliver(&in_turn("T", read_frame("S"))),
            Handled::Answered(Some(Kind::LimitReached)),
            "no card for what cannot be sent"
        );
        assert_eq!(
            rig.deliver(&in_turn("T", frame("S", DISKS, json!({})))),
            Handled::Answered(Some(Kind::LimitReached))
        );
        let sent: usize = rig
            .sink
            .results()
            .iter()
            .filter_map(|result| result.get("data"))
            .map(|data| canonical(data).len())
            .sum();
        assert!(sent <= TURN_MAX_RESULT_BYTES);
        assert_eq!(sent, fit * size);
    }

    /// A command draft reads nothing and runs nothing: it is answered at once with a receipt and
    /// shown. A repeated delivery gets the receipt again, not a second draft.
    #[test]
    fn a_command_draft_is_shown_and_answered_at_once() {
        let rig = rig();
        let draft = frame(
            "S",
            "arcnix.command.draft",
            json!({"command": "systemctl status nginx", "reason": "To see why it stopped."}),
        );
        let Handled::Drafted(shown) = rig.deliver(&draft) else {
            panic!("a draft")
        };
        assert_eq!(
            (
                shown.session_id.as_str(),
                shown.command.as_str(),
                shown.reason.as_str()
            ),
            ("S", "systemctl status nginx", "To see why it stopped.")
        );
        assert_eq!(shown.turn_id, draft["turn_id"].as_str().unwrap());
        assert_eq!(rig.host.reads(), 0);
        assert_eq!(rig.sink.results().len(), 1);
        assert_eq!(rig.sink.results()[0]["data"], draft_receipt(false));
        assert_eq!(rig.deliver(&draft), Handled::Replayed(None));
        assert_eq!(rig.host.reads(), 0);
    }

    /// The receipt of a draft leaves nothing to misread: nothing ran and nothing waits. Only a
    /// session that can ask to run commands is told how.
    #[test]
    fn a_draft_says_that_nothing_waits_for_approval() {
        let args = json!({"command": "uptime", "reason": "The load."});
        for runs in [false, true] {
            let rig = rig();
            with_session(&rig.executor, |state| {
                if runs {
                    let tool = super::super::servers::RUN_TOOL.to_owned();
                    state.tools.insert(tool, ToolClass::Change);
                }
            });
            let handled = rig.deliver(&frame("S", "arcnix.command.draft", args.clone()));
            assert!(matches!(handled, Handled::Drafted(_)), "never a card");
            let data = rig.sink.results()[0]["data"].clone();
            assert_eq!(data["ran"], false);
            assert_eq!(data["awaiting_approval"], false);
            let note = data["note"].as_str().unwrap();
            assert!(note.contains("Do not say that it ran or is waiting for approval"));
            assert_eq!(note.contains("call arcnix_server_run"), runs, "{note}");
            assert_eq!(note.contains("You cannot run commands here"), !runs);
        }
    }

    fn task_args() -> Value {
        json!({
            "name": "Archive old logs",
            "purpose": "Compress application logs older than 30 days.",
            "script": "set -eu\nfind /var/log/app -name '*.log' -mtime +30 \\\n  -exec gzip {} +",
            "administrator": true,
        })
    }

    /// With the tool registered: a proposal reads nothing and runs nothing. It is answered at once
    /// with a receipt that says nothing ran, and shown bound to its session's server as connected
    /// at the call. A repeated delivery gets the receipt again, not a second proposal.
    #[test]
    fn a_task_proposal_is_bound_to_its_server_and_answered_at_once() {
        let rig = rig();
        with_session(&rig.executor, |state| {
            state
                .tools
                .insert(super::super::servers::TASK_TOOL.into(), ToolClass::Draft);
        });
        let call = frame("S", super::super::servers::TASK_TOOL, task_args());
        let Handled::Proposed(proposal) = rig.deliver(&call) else {
            panic!("a proposal")
        };
        assert_eq!(proposal.call_id, call["call_id"].as_str().unwrap());
        assert_eq!(proposal.session_id, "S");
        assert_eq!(proposal.turn_id, call["turn_id"].as_str().unwrap());
        assert_eq!(proposal.name, "Archive old logs");
        assert!(proposal.script.contains('\n') && proposal.administrator);
        assert_eq!(
            proposal.identity,
            Identity {
                server: "web-01".into(),
                account: "deploy".into(),
                ssh_generation: Some(1),
                authenticated: Some(auth()),
            }
        );
        assert_eq!(rig.host.reads(), 0);
        assert_eq!(rig.sink.results().len(), 1);
        assert_eq!(rig.sink.results()[0]["data"], proposal_receipt());
        assert_eq!(proposal_receipt()["ran"], json!(false));
        assert_eq!(rig.deliver(&call), Handled::Replayed(None));
        assert_eq!(rig.sink.results().len(), 2);
        assert_eq!(rig.host.reads(), 0);
    }

    /// Without its registration the tool is not permitted, even within a running turn; a server
    /// that is not connected as its identity gets no proposal; malformed arguments are refused.
    #[test]
    fn a_task_proposal_needs_its_registration_a_connection_and_valid_arguments() {
        let rig = rig();
        let propose = |args: Value| frame("S", super::super::servers::TASK_TOOL, args);
        assert_eq!(
            rig.deliver(&propose(task_args())),
            Handled::Answered(Some(Kind::NotPermitted)),
            "this session registered no proposal"
        );
        with_session(&rig.executor, |state| {
            state
                .tools
                .insert(super::super::servers::TASK_TOOL.into(), ToolClass::Draft);
        });
        let mut extra = task_args();
        extra["server"] = json!("web-02");
        assert_eq!(
            rig.deliver(&propose(extra)),
            Handled::Answered(Some(Kind::InvalidArgs)),
            "no argument selects a server"
        );
        let mut multiline_name = task_args();
        multiline_name["name"] = json!("a\nb");
        assert_eq!(
            rig.deliver(&propose(multiline_name)),
            Handled::Answered(Some(Kind::InvalidArgs))
        );
        with_session(&rig.executor, |state| {
            state.identity.ssh_generation = None;
            state.identity.authenticated = None;
        });
        assert_eq!(
            rig.deliver(&propose(task_args())),
            Handled::Answered(Some(Kind::NotConnected))
        );
        // The tool removed again: refused within the same turn.
        with_session(&rig.executor, |state| {
            state.identity = session("web-01").identity;
            state.tools.remove(super::super::servers::TASK_TOOL);
        });
        assert_eq!(
            rig.deliver(&propose(task_args())),
            Handled::Answered(Some(Kind::NotPermitted))
        );
        assert_eq!(rig.host.reads(), 0);
        assert!(
            rig.sink
                .results()
                .iter()
                .all(|result| result.get("data").is_none()),
            "no receipt for a refused proposal"
        );
    }
}
