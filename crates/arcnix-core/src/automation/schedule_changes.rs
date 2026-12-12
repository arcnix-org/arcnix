//! Changes to what the server schedules, in the only two places Arcnix edits.
//!
//! 1. The SSH account's own crontab. An edit changes one line of the text `crontab -l` printed and
//!    leaves every other byte as it was. The new crontab is installed with `crontab -` only while
//!    `crontab -l` still has the digest of the text the edit was made on.
//! 2. Timers Arcnix creates: `arcnix-schedule-<name>.timer` and `.service`, in
//!    `/etc/systemd/system` (through sudo) or the account's `~/.config/systemd/user`. Their first
//!    line marks them as Arcnix's, and every change checks that mark, so a distribution's timer or
//!    one written by hand is never changed. The script a timer runs lives in the run-as user's
//!    `~/.arcnix/schedules/<system|user>/<name>/run.sh`, readable by that user only.
//!
//! The server keeps running everything; Arcnix only writes the files cron and
//! systemd read.
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::automation::administrator::{self, Access, Ran};
use crate::automation::remote_tasks::quote as q;
use crate::automation::scheduled_jobs::{
    self, ARCNIX_TIMER, Account, DISABLED, Implementation, Line, OwnCrontab, Source,
};
use crate::connection::remote::RemoteSession;

/// The first line of every unit file Arcnix writes for a schedule.
pub const UNIT_MARK: &str = "# arcnix-schedule v1: created by the Arcnix Scheduled jobs app";
const CRONTAB_LIMIT: usize = 64 * 1024;
const COMMAND_LIMIT: usize = 4096;
const SCRIPT_LIMIT: usize = 32 * 1024;
const RESPONSE_LIMIT: usize = 64 * 1024;
/// The longest `RandomizedDelaySec=` the form offers: a day.
pub const DELAY_LIMIT: u32 = 86_400;

/// A change to one line of the account's crontab, by its 1-based line number
/// in the text it was read from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CrontabEdit {
    Add {
        schedule: String,
        command: String,
    },
    Replace {
        line: usize,
        schedule: String,
        command: String,
    },
    Disable {
        line: usize,
    },
    Enable {
        line: usize,
    },
    Delete {
        line: usize,
    },
}

/// Where an Arcnix timer lives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    /// `/etc/systemd/system`, through sudo; it can run as any user.
    #[default]
    System,
    /// The account's own `~/.config/systemd/user`; it runs as the account.
    User,
}

/// A timer to create.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Definition {
    /// `arcnix-schedule-<name>`.
    pub name: String,
    pub description: String,
    pub scope: Scope,
    /// Who runs it, for a system timer.
    pub user: String,
    /// An `OnCalendar=` expression.
    pub calendar: String,
    /// Catch up on a run missed while the server was off.
    pub persistent: bool,
    pub delay_seconds: u32,
    /// The script, run by `/bin/sh` unless it starts with `#!`.
    pub script: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerAction {
    Enable,
    Disable,
    /// Starts the service once now, without waiting for it.
    Run,
    /// Stops it and removes both units and its script.
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Crontab {
        base: OwnCrontab,
        edit: CrontabEdit,
        implementation: Implementation,
    },
    Create(Definition),
    Timer {
        scope: Scope,
        name: String,
        action: TimerAction,
    },
}

impl Change {
    /// Whether the change runs as administrator.
    pub fn administrator(&self) -> bool {
        match self {
            Self::Crontab { .. } => false,
            Self::Create(definition) => definition.scope == Scope::System,
            Self::Timer { scope, .. } => *scope == Scope::System,
        }
    }
}

/// The name of an Arcnix timer: lowercase letters, digits and hyphens.
pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        (1..=40).contains(&name.len())
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && !name.ends_with('-')
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "Use a name of lowercase letters, digits and hyphens (40 at most)"
    );
    Ok(())
}

/// A name for a timer made from free text, such as a saved script's name.
pub fn suggest_name(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 40 {
            break;
        }
    }
    let out = out.trim_end_matches('-').to_owned();
    if out.is_empty() { "job".into() } else { out }
}

fn validate_user(user: &str) -> Result<()> {
    ensure!(
        (1..=32).contains(&user.len())
            && !user.starts_with('-')
            && user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
        "Enter the name of a user on the server"
    );
    Ok(())
}

/// Checks the schedule and command of a crontab job and gives its line.
pub fn job_line(schedule: &str, command: &str, implementation: Implementation) -> Result<String> {
    let schedule = schedule.split_whitespace().collect::<Vec<_>>().join(" ");
    scheduled_jobs::parse_schedule(&schedule)?;
    let command = command.trim();
    ensure!(!command.is_empty(), "Enter a command");
    ensure!(
        command.len() <= COMMAND_LIMIT && !command.contains(['\n', '\r', '\0']),
        "Enter the command on one line, {COMMAND_LIMIT} bytes at most"
    );
    let line = format!("{schedule} {command}");
    // Read it back as cron will: one job with this command, not a variable.
    match scheduled_jobs::parse_crontab(&line, Source::Own, implementation).as_slice() {
        [Line::Job(job)] if job.command == command => Ok(line),
        _ => bail!("cron would not read this as a job"),
    }
}

/// Whether cron turns part of the command into standard input: an unescaped
/// `%` ends the command, and the rest goes to its input.
pub fn has_percent(command: &str) -> bool {
    let mut escaped = false;
    for c in command.chars() {
        match c {
            '\\' if !escaped => escaped = true,
            '%' if !escaped => return true,
            _ => escaped = false,
        }
    }
    false
}

/// The crontab after `edit`. Every line it doesn't touch keeps its bytes,
/// including its line ending.
pub fn apply(text: &str, edit: &CrontabEdit, implementation: Implementation) -> Result<String> {
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    let job = |lines: &[String], line: usize| -> Result<(usize, bool)> {
        let index = line
            .checked_sub(1)
            .filter(|i| *i < lines.len())
            .ok_or_else(|| anyhow::anyhow!("Line {line} is not in the crontab"))?;
        let parsed = scheduled_jobs::parse_crontab(
            // Variables before the line set its CRON_TZ; only the job matters.
            lines[index].trim_end_matches(['\n', '\r']),
            Source::Own,
            implementation,
        );
        match parsed.as_slice() {
            [Line::Job(job)] => Ok((index, job.disabled)),
            _ => bail!("Line {line} is not a job"),
        }
    };
    let ending = |line: &str| -> String {
        if line.ends_with("\r\n") {
            "\r\n".into()
        } else if line.ends_with('\n') {
            "\n".into()
        } else {
            String::new()
        }
    };
    match edit {
        CrontabEdit::Add { schedule, command } => {
            let line = job_line(schedule, command, implementation)?;
            if let Some(last) = lines.last_mut()
                && !last.ends_with('\n')
            {
                last.push('\n');
            }
            lines.push(format!("{line}\n"));
        }
        CrontabEdit::Replace {
            line,
            schedule,
            command,
        } => {
            let (index, disabled) = job(&lines, *line)?;
            let text = job_line(schedule, command, implementation)?;
            let prefix = if disabled { DISABLED } else { "" };
            lines[index] = format!("{prefix}{text}{}", ending(&lines[index]));
        }
        CrontabEdit::Disable { line } => {
            let (index, disabled) = job(&lines, *line)?;
            ensure!(!disabled, "Line {line} is already paused");
            lines[index] = format!("{DISABLED}{}", lines[index]);
        }
        CrontabEdit::Enable { line } => {
            let (index, disabled) = job(&lines, *line)?;
            ensure!(disabled, "Line {line} is not paused");
            lines[index] = lines[index][DISABLED.len()..].to_owned();
        }
        CrontabEdit::Delete { line } => {
            let (index, _) = job(&lines, *line)?;
            lines.remove(index);
        }
    }
    let mut out = lines.concat();
    // crontab refuses a file whose last line has no newline.
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    ensure!(
        out.len() <= CRONTAB_LIMIT,
        "The crontab would be larger than 64 KiB"
    );
    Ok(out)
}

/// Installs `text` as the account's crontab if `crontab -l` still has the
/// digest `expected`, then checks what `crontab -l` prints.
pub fn crontab_command(expected: &str, text: &str) -> Result<String> {
    ensure!(
        expected.len() == 64 && expected.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid crontab digest"
    );
    ensure!(text.len() <= CRONTAB_LIMIT, "The crontab is too large");
    Ok(format!(
        r#"# arcnix:schedule:crontab
export LC_ALL=C
cd /
one_line() {{ head -n 4 | tr '\t\n' '  '; }}
command -v sha256sum >/dev/null 2>&1 || {{ printf 'ARCNIX_CRONTAB\tunsupported\n'; exit 0; }}
# Serialize Arcnix writers for this account, including the final read-back.
exec 9<"$HOME" || exit 1
flock -x 9 || exit 1
tmp=$(mktemp) || exit 1
trap 'rm -f -- "$tmp"' EXIT
if errors=$(crontab -l 2>&1 > "$tmp"); then
  :
elif printf '%s' "$errors" | grep -qi 'no crontab'; then
  : > "$tmp"
else
  printf 'ARCNIX_CRONTAB\tunavailable\t%s\n' "$(printf '%s' "$errors" | one_line)"
  exit 0
fi
current=$(sha256sum < "$tmp") || exit 1
current=${{current%% *}}
if [ "$current" != {expected} ]; then printf 'ARCNIX_CRONTAB\tchanged\n'; exit 0; fi
if ! errors=$(printf '%s' {encoded} | base64 -d | crontab - 2>&1); then
  printf 'ARCNIX_CRONTAB\trejected\t%s\n' "$(printf '%s' "$errors" | one_line)"
  exit 0
fi
crontab -l > "$tmp" || exit 1
after=$(sha256sum < "$tmp") || exit 1
printf 'ARCNIX_CRONTAB\tsaved\t%s\n' "${{after%% *}}"
"#,
        expected = q(expected),
        encoded = q(&STANDARD.encode(text)),
    ))
}

/// What the crontab command printed, as an error unless the crontab was
/// saved as sent.
pub fn crontab_result(output: &str, text: &str) -> Result<()> {
    let line = output
        .lines()
        .find(|l| l.starts_with("ARCNIX_CRONTAB\t"))
        .ok_or_else(|| anyhow::anyhow!("Invalid crontab response"))?;
    let fields: Vec<&str> = line.split('\t').collect();
    match fields.as_slice() {
        [_, "saved", after] if *after == scheduled_jobs::digest(text) => Ok(()),
        [_, "saved", _] => bail!(
            "The crontab was installed, but crontab -l now shows different text. Check it before editing again."
        ),
        [_, "changed"] => bail!(
            "The crontab changed on the server after Arcnix read it, so nothing was saved. Arcnix read it again; make the change once more."
        ),
        [_, "rejected", message] => bail!("crontab refused the change: {}", message.trim()),
        [_, "unavailable", message] => bail!("crontab -l failed: {}", message.trim()),
        [_, "unsupported"] => {
            bail!("The server has no sha256sum, so Arcnix can't check the crontab before saving.")
        }
        _ => bail!("Invalid crontab response"),
    }
}

fn validate_calendar(calendar: &str) -> Result<()> {
    let calendar = calendar.trim();
    ensure!(
        !calendar.is_empty()
            && calendar.len() <= 200
            // `%` starts a unit file specifier and `\` an escape.
            && !calendar.contains(['%', '\\'])
            && calendar.chars().all(|c| !c.is_control()),
        "Enter an OnCalendar expression such as daily or Mon..Fri 03:00"
    );
    Ok(())
}

/// What `systemd-analyze calendar` made of an expression.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Calendar {
    pub normalized: String,
    /// The next elapses, as systemd prints them in the server's zone.
    pub next: Vec<String>,
}

pub fn calendar_command(calendar: &str) -> Result<String> {
    validate_calendar(calendar)?;
    let calendar = q(calendar.trim());
    Ok(format!(
        r#"# arcnix:schedule:calendar
export LC_ALL=C
cd /
command -v systemd-analyze >/dev/null 2>&1 || {{ echo 'The server has no systemd-analyze.' >&2; exit 2; }}
systemd-analyze calendar --iterations=3 -- {calendar} 2>/dev/null || systemd-analyze calendar -- {calendar}
"#
    ))
}

pub fn parse_calendar(output: &str) -> Result<Calendar> {
    let mut calendar = Calendar::default();
    for line in output.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if key == "Normalized form" {
            calendar.normalized = value.to_owned();
        } else if (key == "Next elapse" || key.starts_with("Iteration #"))
            && calendar.next.len() < 3
        {
            calendar.next.push(value.to_owned());
        }
    }
    ensure!(
        !calendar.normalized.is_empty(),
        "systemd did not read this OnCalendar expression"
    );
    Ok(calendar)
}

/// Checks an `OnCalendar=` expression with the server's systemd.
pub fn check_calendar(session: &RemoteSession, calendar: &str) -> Result<Calendar> {
    session.require_linux_capability("Scheduled jobs")?;
    let output = crate::desktop::server_apps::execute_lossy(
        session,
        &calendar_command(calendar)?,
        RESPONSE_LIMIT,
    )?;
    if output.exit_code != 0 {
        let error = output.stderr.trim();
        bail!(
            "{}",
            if error.is_empty() {
                "systemd did not read this OnCalendar expression"
            } else {
                error
            }
        );
    }
    parse_calendar(&output.stdout)
}

impl Scope {
    fn folder(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
        }
    }
}

/// The folder of a timer's script under the run-as user's home. System and
/// user timers of the same name keep separate scripts.
fn script_dir(scope: Scope, name: &str) -> String {
    format!(".arcnix/schedules/{}/{name}", scope.folder())
}

/// Escapes `%` for a unit file value, where it starts a specifier.
fn unit_value(text: &str) -> String {
    text.replace('%', "%%")
}

impl Definition {
    pub fn validate(&self) -> Result<()> {
        validate_name(&self.name)?;
        if self.scope == Scope::System {
            validate_user(&self.user)?;
        }
        validate_calendar(&self.calendar)?;
        ensure!(
            self.description.len() <= 120 && self.description.chars().all(|c| !c.is_control()),
            "Keep the description to one line of 120 bytes"
        );
        ensure!(
            self.delay_seconds <= DELAY_LIMIT,
            "Keep the random delay to a day at most"
        );
        ensure!(
            !self.script.trim().is_empty()
                && self.script.len() <= SCRIPT_LIMIT
                && !self.script.contains(['\0', '\r']),
            "Enter a command or script of up to 32 KiB"
        );
        Ok(())
    }

    fn description_text(&self) -> String {
        let text = self.description.trim();
        if text.is_empty() {
            format!("Arcnix schedule {}", self.name)
        } else {
            unit_value(text)
        }
    }

    pub fn timer_unit(&self) -> String {
        let mut out = format!(
            "{UNIT_MARK}\n[Unit]\nDescription={}\n\n[Timer]\nOnCalendar={}\nPersistent={}\n",
            self.description_text(),
            self.calendar.trim(),
            self.persistent
        );
        if self.delay_seconds > 0 {
            out.push_str(&format!("RandomizedDelaySec={}\n", self.delay_seconds));
        }
        out.push_str("\n[Install]\nWantedBy=timers.target\n");
        out
    }

    pub fn service_unit(&self) -> String {
        let user = match self.scope {
            Scope::System => format!("User={}\n", self.user),
            Scope::User => String::new(),
        };
        format!(
            "{UNIT_MARK}\n[Unit]\nDescription={}\n\n[Service]\nType=oneshot\n{user}WorkingDirectory=~\nExecStart=/bin/sh -c 'exec \"$$HOME/{}/run.sh\"'\n",
            self.description_text(),
            script_dir(self.scope, &self.name)
        )
    }

    /// The script file: the script as given, with `/bin/sh` unless it names
    /// its own interpreter.
    pub fn script_file(&self) -> String {
        let mut out = if self.script.starts_with("#!") {
            self.script.clone()
        } else {
            format!("#!/bin/sh\n{}", self.script)
        };
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out
    }

    /// The command that creates the timer. It checks the calendar and the
    /// units with systemd before installing anything, writes the script as
    /// the user who runs it, and removes what it wrote if a step fails.
    pub fn command(&self) -> Result<String> {
        self.validate()?;
        let name = &self.name;
        let dir = script_dir(self.scope, name);
        let folder = self.scope.folder();
        // Runs as the user who runs the timer, with that user's HOME.
        let write = format!(
            r#"set -eu
umask 077
case "$HOME" in /*) ;; *) echo "The user has no home folder." >&2; exit 1;; esac
for d in "$HOME/.arcnix" "$HOME/.arcnix/schedules" "$HOME/.arcnix/schedules/{folder}" "$HOME/{dir}"; do
  if [ -L "$d" ]; then echo "$d is a symbolic link." >&2; exit 1; fi
done
mkdir -p "$HOME/.arcnix/schedules/{folder}"
mkdir -m 700 -- "$HOME/{dir}"
trap 'rm -f -- "$HOME/{dir}/run.sh.new"; rmdir -- "$HOME/{dir}"' EXIT
printf '%s' {script} | base64 -d > "$HOME/{dir}/run.sh.new"
chmod 700 "$HOME/{dir}/run.sh.new"
mv -- "$HOME/{dir}/run.sh.new" "$HOME/{dir}/run.sh"
trap - EXIT
"#,
            script = q(&STANDARD.encode(self.script_file())),
        );
        let (setup, as_user, remove_script) = match self.scope {
            Scope::System => (
                format!(
                    r#"[ "$(id -u)" = 0 ] || {{ echo 'The timer command did not run as root.' >&2; exit 1; }}
command -v runuser >/dev/null 2>&1 || {{ echo 'The server has no runuser.' >&2; exit 1; }}
run_user={user}
run_home=$(getent passwd "$run_user" | cut -d: -f6)
case "$run_home" in /*) ;; *) printf 'ARCNIX_SCHEDULE\tuser\n'; exit 0;; esac
unit_dir=/etc/systemd/system
sc() {{ systemctl "$@"; }}
analyze() {{ systemd-analyze "$@"; }}
"#,
                    user = q(&self.user)
                ),
                format!(
                    r#"runuser -u "$run_user" -- env HOME="$run_home" /bin/sh -c {}"#,
                    q(&write)
                ),
                format!(r#"runuser -u "$run_user" -- rm -f -- "$run_home/{dir}/run.sh" && runuser -u "$run_user" -- rmdir -- "$run_home/{dir}""#),
            ),
            Scope::User => (
                r#"case "$HOME" in /*) ;; *) echo "The account has no home folder." >&2; exit 1;; esac
if [ -z "${XDG_RUNTIME_DIR:-}" ] && [ -d "/run/user/$(id -u)" ]; then export XDG_RUNTIME_DIR="/run/user/$(id -u)"; fi
unit_dir=$HOME/.config/systemd/user
sc() { systemctl --user "$@"; }
analyze() { systemd-analyze --user "$@"; }
"#
                .to_owned(),
                format!("/bin/sh -c {}", q(&write)),
                format!(r#"rm -f -- "$HOME/{dir}/run.sh" && rmdir -- "$HOME/{dir}""#),
            ),
        };
        let command = format!(
            r#"# arcnix:schedule:create
set -eu
export LC_ALL=C
cd /
one_line() {{ head -n 6 | tr '\t\n' '  '; }}
command -v systemctl >/dev/null 2>&1 || {{ echo 'The server has no systemd.' >&2; exit 1; }}
{setup}id=arcnix-schedule-{name}
timer=$unit_dir/$id.timer
service=$unit_dir/$id.service
mkdir -p "$unit_dir"
exec 9<"$unit_dir"
flock -x 9
for f in "$timer" "$service"; do
  if [ -e "$f" ] || [ -L "$f" ]; then printf 'ARCNIX_SCHEDULE\texists\n'; exit 0; fi
done
if ! errors=$(systemd-analyze calendar -- {calendar} 2>&1 >/dev/null); then
  printf 'ARCNIX_SCHEDULE\tcalendar\t%s\n' "$(printf '%s' "$errors" | one_line)"
  exit 0
fi
work=$(mktemp -d)
installed=
script_written=
cleanup() {{
  rm -rf -- "$work"
  if [ -n "$installed" ]; then
    sc disable --now -- "$id.timer" >/dev/null 2>&1 || true
    # Only the files this command linked, never one that appeared meanwhile.
    for unit in $installed; do rm -f -- "$unit_dir/$unit"; done
    sc daemon-reload >/dev/null 2>&1 || true
  fi
  if [ -n "$script_written" ]; then {remove_script} || true; fi
}}
trap 'cleanup' EXIT
trap 'exit 1' HUP INT TERM
printf '%s' {timer_unit} | base64 -d > "$work/$id.timer"
printf '%s' {service_unit} | base64 -d > "$work/$id.service"
# Problems in other units the check loads don't count; problems in these do.
if ! errors=$(analyze verify -- "$work/$id.timer" "$work/$id.service" 2>&1); then
  if printf '%s' "$errors" | grep -q "$id"; then
    printf 'ARCNIX_SCHEDULE\tinvalid\t%s\n' "$(printf '%s' "$errors" | grep "$id" | one_line)"
    exit 0
  fi
fi
{as_user}
script_written=1
for unit in "$id.timer" "$id.service"; do
  chmod 644 "$work/$unit"
  # Same file system as the unit folder, so the link is atomic and never
  # replaces a file that appeared meanwhile.
  temp=$(mktemp "$unit_dir/.arcnix-schedule.XXXXXXXX")
  cat "$work/$unit" > "$temp"
  chmod 644 "$temp"
  if ! errors=$(ln -- "$temp" "$unit_dir/$unit" 2>&1); then
    rm -f -- "$temp"
    if [ -e "$unit_dir/$unit" ] || [ -L "$unit_dir/$unit" ]; then printf 'ARCNIX_SCHEDULE\texists\n'; exit 0; fi
    printf 'ARCNIX_SCHEDULE\tinstall\t%s\n' "$(printf '%s' "$errors" | one_line)"
    exit 0
  fi
  installed="$installed $unit"
  rm -f -- "$temp"
done
sc daemon-reload
if ! errors=$(sc enable --now -- "$id.timer" 2>&1); then
  printf 'ARCNIX_SCHEDULE\tenable\t%s\n' "$(printf '%s' "$errors" | one_line)"
  exit 0
fi
installed=
script_written=
printf 'ARCNIX_SCHEDULE\tcreated\n'
"#,
            calendar = q(self.calendar.trim()),
            timer_unit = q(&STANDARD.encode(self.timer_unit())),
            service_unit = q(&STANDARD.encode(self.service_unit())),
        );
        Ok(command)
    }
}

/// The command for an action on an Arcnix timer. It refuses unless both unit
/// files are regular files that start with [`UNIT_MARK`].
pub fn timer_command(scope: Scope, name: &str, action: TimerAction) -> Result<String> {
    validate_name(name)?;
    let setup = match scope {
        Scope::System => {
            r#"[ "$(id -u)" = 0 ] || { echo 'The timer command did not run as root.' >&2; exit 1; }
unit_dir=/etc/systemd/system
sc() { systemctl "$@"; }
"#
        }
        Scope::User => {
            r#"case "$HOME" in /*) ;; *) echo "The account has no home folder." >&2; exit 1;; esac
if [ -z "${XDG_RUNTIME_DIR:-}" ] && [ -d "/run/user/$(id -u)" ]; then export XDG_RUNTIME_DIR="/run/user/$(id -u)"; fi
unit_dir=$HOME/.config/systemd/user
sc() { systemctl --user "$@"; }
"#
        }
    };
    // The operator may have added files alongside the script after creation.
    let remove_script = match scope {
        Scope::System => {
            r#"if [ -n "$run_home" ]; then
  dir="$run_home/.arcnix/schedules/system/$name"
  runuser -u "$run_user" -- rm -f -- "$dir/run.sh"
  runuser -u "$run_user" -- rmdir -- "$dir" 2>/dev/null || true
fi"#
        }
        Scope::User => {
            r#"dir="$HOME/.arcnix/schedules/user/$name"
rm -f -- "$dir/run.sh"
rmdir -- "$dir" 2>/dev/null || true"#
        }
    };
    let act = match action {
        TimerAction::Enable => r#"sc enable --now -- "$id.timer""#.to_owned(),
        TimerAction::Disable => r#"sc disable --now -- "$id.timer""#.to_owned(),
        TimerAction::Run => r#"sc start --no-block -- "$id.service""#.to_owned(),
        // Checked before anything stops, so a refusal leaves the timer as it was.
        TimerAction::Delete => format!(
            r#"{precheck}sc disable --now -- "$id.timer" || true
sc stop -- "$id.service" || true
{remove_script}
rm -f -- "$timer" "$service"
sc daemon-reload
sc reset-failed -- "$id.timer" "$id.service" >/dev/null 2>&1 || true"#,
            // runuser is needed only to remove another user's script; a
            // timer of a deleted user loses only its units.
            precheck = match scope {
                Scope::System => {
                    r#"run_user=$(sed -n 's/^User=//p' "$service" | head -n 1)
run_user=${run_user:-root}
run_home=$(getent passwd "$run_user" | cut -d: -f6 || true)
case "$run_home" in /*) ;; *) run_home=;; esac
if [ -n "$run_home" ] && ! command -v runuser >/dev/null 2>&1; then
  echo 'The server has no runuser, so Arcnix cannot remove the script as its user.' >&2
  exit 1
fi
"#
                }
                Scope::User => "",
            }
        ),
    };
    Ok(format!(
        r#"# arcnix:schedule:timer
set -eu
export LC_ALL=C
cd /
{setup}name={name}
id=arcnix-schedule-$name
timer=$unit_dir/$id.timer
service=$unit_dir/$id.service
[ -d "$unit_dir" ] || {{ printf 'ARCNIX_SCHEDULE\tforeign\n'; exit 0; }}
exec 9<"$unit_dir"
flock -x 9
for f in "$timer" "$service"; do
  if [ ! -f "$f" ] || [ -L "$f" ] || [ "$(head -n 1 -- "$f")" != {mark} ]; then
    printf 'ARCNIX_SCHEDULE\tforeign\n'
    exit 0
  fi
done
{act}
printf 'ARCNIX_SCHEDULE\tdone\n'
"#,
        name = q(name),
        mark = q(UNIT_MARK),
    ))
}

/// What a timer command printed, as an error unless it did what was asked.
pub fn timer_result(output: &str) -> Result<()> {
    let line = output
        .lines()
        .find(|l| l.starts_with("ARCNIX_SCHEDULE\t"))
        .ok_or_else(|| anyhow::anyhow!("Invalid schedule response"))?;
    let fields: Vec<&str> = line.split('\t').collect();
    match fields.as_slice() {
        [_, "created" | "done"] => Ok(()),
        [_, "exists"] => bail!("A timer with this name already exists. Choose another name."),
        [_, "user"] => bail!("There is no user of that name on the server."),
        [_, "calendar", message] => {
            bail!("systemd did not accept the schedule: {}", message.trim())
        }
        [_, "invalid", message] => {
            bail!("systemd found a problem in the timer: {}", message.trim())
        }
        [_, "install", message] => bail!("Could not install the timer: {}", message.trim()),
        [_, "enable", message] => bail!(
            "systemd could not start the timer, so nothing was kept: {}",
            message.trim()
        ),
        [_, "foreign"] => bail!(
            "This timer was not created by Arcnix, or its files changed, so Arcnix leaves it alone."
        ),
        _ => bail!("Invalid schedule response"),
    }
}

/// Applies a change. A change that needs root returns sudo's refusal instead
/// of running when sudo wants a password or won't allow it.
pub fn change(
    session: &RemoteSession,
    change: &Change,
    sudo: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Access> {
    session.require_linux_capability("Scheduled jobs")?;
    let command = match change {
        Change::Crontab {
            base,
            edit,
            implementation,
        } => {
            let text = apply(&base.text, edit, *implementation)?;
            let command = crontab_command(&base.digest, &text)?;
            let output =
                crate::desktop::server_apps::execute_lossy(session, &command, RESPONSE_LIMIT)?;
            ensure!(
                output.exit_code == 0,
                "Could not save the crontab (exit {}): {}",
                output.exit_code,
                output.stderr.trim()
            );
            crontab_result(&output.stdout, &text)?;
            return Ok(Access::Granted);
        }
        Change::Create(definition) => definition.command()?,
        Change::Timer {
            scope,
            name,
            action,
        } => timer_command(*scope, name, *action)?,
    };
    let output = if change.administrator() {
        let account = Account::probe(session)?;
        if !account.root && !account.sudo {
            return Ok(Access::Unavailable(
                "System timers need root. This account isn't root and the server has no sudo."
                    .into(),
            ));
        }
        match administrator::run(
            session,
            administrator::Request {
                label: "Scheduled jobs",
                script: command,
                root: account.root,
                sudo: !account.root,
                password: sudo,
                limit: RESPONSE_LIMIT,
                timeout: Duration::from_secs(120),
            },
            cancel,
        )? {
            Ran::Output(output) => output,
            Ran::Refused(access) => return Ok(access),
        }
    } else {
        let output = crate::desktop::server_apps::execute_lossy(session, &command, RESPONSE_LIMIT)?;
        ensure!(
            output.exit_code == 0,
            "The timer command failed (exit {}): {}",
            output.exit_code,
            output.stderr.trim()
        );
        output.stdout
    };
    timer_result(&output)?;
    Ok(Access::Granted)
}

/// The unit name of an Arcnix timer.
pub fn timer_id(name: &str) -> String {
    format!("{ARCNIX_TIMER}{name}.timer")
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEBIAN: Implementation = Implementation::Debian;

    #[test]
    fn edits_keep_other_lines_byte_for_byte() {
        let text = "# m h dom mon dow command\r\nMAILTO=me\n0 3 * * * /bin/backup  --full\n\n*/5 * * * * /bin/poll\n";
        let paused = apply(text, &CrontabEdit::Disable { line: 3 }, DEBIAN).unwrap();
        assert_eq!(
            paused,
            "# m h dom mon dow command\r\nMAILTO=me\n# arcnix-disabled: 0 3 * * * /bin/backup  --full\n\n*/5 * * * * /bin/poll\n"
        );
        let lines = scheduled_jobs::parse_crontab(&paused, Source::Own, DEBIAN);
        assert!(
            lines
                .iter()
                .any(|l| matches!(l, Line::Job(j) if j.line == 3 && j.disabled))
        );
        // Resuming takes exactly the mark off again.
        assert_eq!(
            apply(&paused, &CrontabEdit::Enable { line: 3 }, DEBIAN).unwrap(),
            text
        );
        assert_eq!(
            apply(text, &CrontabEdit::Delete { line: 5 }, DEBIAN).unwrap(),
            "# m h dom mon dow command\r\nMAILTO=me\n0 3 * * * /bin/backup  --full\n\n"
        );
        let replaced = apply(
            text,
            &CrontabEdit::Replace {
                line: 5,
                schedule: " */10   * * * *".into(),
                command: "/bin/poll --fast".into(),
            },
            DEBIAN,
        )
        .unwrap();
        assert!(replaced.ends_with("\n\n*/10 * * * * /bin/poll --fast\n"));
        assert!(replaced.starts_with(
            "# m h dom mon dow command\r\nMAILTO=me\n0 3 * * * /bin/backup  --full\n"
        ));
        // Editing a paused job keeps it paused.
        let edited = apply(
            &paused,
            &CrontabEdit::Replace {
                line: 3,
                schedule: "@daily".into(),
                command: "/bin/backup".into(),
            },
            DEBIAN,
        )
        .unwrap();
        assert!(edited.contains("\n# arcnix-disabled: @daily /bin/backup\n"));
    }

    #[test]
    fn adds_jobs_with_a_final_newline() {
        let add = CrontabEdit::Add {
            schedule: "0 4 * * *".into(),
            command: "/bin/true".into(),
        };
        assert_eq!(apply("", &add, DEBIAN).unwrap(), "0 4 * * * /bin/true\n");
        assert_eq!(
            apply("MAILTO=me", &add, DEBIAN).unwrap(),
            "MAILTO=me\n0 4 * * * /bin/true\n"
        );
    }

    #[test]
    fn refuses_edits_that_are_not_jobs() {
        let text = "MAILTO=me\n# note\n0 3 * * * /bin/backup\n";
        assert!(apply(text, &CrontabEdit::Delete { line: 1 }, DEBIAN).is_err());
        assert!(apply(text, &CrontabEdit::Disable { line: 2 }, DEBIAN).is_err());
        assert!(apply(text, &CrontabEdit::Delete { line: 9 }, DEBIAN).is_err());
        assert!(apply(text, &CrontabEdit::Enable { line: 3 }, DEBIAN).is_err());
        for (schedule, command) in [
            ("61 * * * *", "x"),
            ("0 3 * *", "x"),
            ("@fortnightly", "x"),
            // cron matches macro names exactly.
            ("@Daily", "x"),
            ("0 3 * * *", ""),
            ("0 3 * * *", "one\ntwo"),
        ] {
            assert!(
                job_line(schedule, command, DEBIAN).is_err(),
                "{schedule} {command}"
            );
        }
        assert_eq!(
            job_line("@reboot", "/bin/warm", DEBIAN).unwrap(),
            "@reboot /bin/warm"
        );
    }

    #[test]
    fn finds_percent_signs_cron_would_split_on() {
        assert!(has_percent("date +%F"));
        assert!(!has_percent("date +\\%F"));
        assert!(!has_percent("/bin/true"));
    }

    #[test]
    fn reads_crontab_results() {
        let text = "0 4 * * * /bin/true\n";
        let saved = format!("ARCNIX_CRONTAB\tsaved\t{}\n", scheduled_jobs::digest(text));
        assert!(crontab_result(&saved, text).is_ok());
        assert!(crontab_result(&saved, "other\n").is_err());
        let changed = crontab_result("ARCNIX_CRONTAB\tchanged\n", text).unwrap_err();
        assert!(format!("{changed}").contains("changed on the server"));
        assert!(crontab_command("nope", text).is_err());
        let command = crontab_command(&scheduled_jobs::digest(""), text).unwrap();
        assert!(command.contains(&STANDARD.encode(text)));
    }

    fn definition() -> Definition {
        Definition {
            name: "nightly-backup".into(),
            description: "Back up 100% of /srv".into(),
            scope: Scope::System,
            user: "deploy".into(),
            calendar: "*-*-* 03:00".into(),
            persistent: true,
            delay_seconds: 300,
            script: "restic backup /srv".into(),
        }
    }

    #[test]
    fn writes_marked_units() {
        let d = definition();
        let timer = d.timer_unit();
        assert!(timer.starts_with(&format!("{UNIT_MARK}\n")));
        assert!(timer.contains("Description=Back up 100%% of /srv\n"));
        assert!(
            timer.contains("OnCalendar=*-*-* 03:00\nPersistent=true\nRandomizedDelaySec=300\n")
        );
        let service = d.service_unit();
        assert!(service.starts_with(&format!("{UNIT_MARK}\n")));
        assert!(service.contains("Type=oneshot\nUser=deploy\n"));
        assert!(service.contains("$$HOME/.arcnix/schedules/system/nightly-backup/run.sh"));
        assert_eq!(d.script_file(), "#!/bin/sh\nrestic backup /srv\n");
        let user = Definition {
            scope: Scope::User,
            user: String::new(),
            script: "#!/bin/bash\necho hi".into(),
            delay_seconds: 0,
            ..d
        };
        assert!(!user.service_unit().contains("User="));
        assert!(
            user.service_unit()
                .contains("/.arcnix/schedules/user/nightly-backup/run.sh")
        );
        assert!(!user.timer_unit().contains("RandomizedDelaySec"));
        assert_eq!(user.script_file(), "#!/bin/bash\necho hi\n");
        assert!(user.command().unwrap().contains("systemctl --user"));
    }

    #[test]
    fn validates_definitions() {
        assert!(definition().command().is_ok());
        for bad in [
            Definition {
                name: "Bad_Name".into(),
                ..definition()
            },
            Definition {
                name: "trailing-".into(),
                ..definition()
            },
            Definition {
                user: "root\nExecStart=id".into(),
                ..definition()
            },
            Definition {
                calendar: "daily\nOnBootSec=1".into(),
                ..definition()
            },
            Definition {
                calendar: "%H".into(),
                ..definition()
            },
            Definition {
                script: " ".into(),
                ..definition()
            },
            Definition {
                delay_seconds: DELAY_LIMIT + 1,
                ..definition()
            },
        ] {
            assert!(bad.command().is_err(), "{bad:?}");
        }
        assert_eq!(suggest_name("Nightly DB backup!"), "nightly-db-backup");
        assert_eq!(suggest_name("备份"), "job");
        assert!(validate_name(&suggest_name(&"x".repeat(60))).is_ok());
    }

    #[test]
    fn timer_commands_check_the_mark() {
        let command = timer_command(Scope::User, "nightly", TimerAction::Delete).unwrap();
        assert!(command.contains(&q(UNIT_MARK)));
        assert!(command.contains("systemctl --user"));
        assert!(timer_command(Scope::System, "../x", TimerAction::Run).is_err());
        assert!(timer_result("ARCNIX_SCHEDULE\tdone\n").is_ok());
        assert!(timer_result("ARCNIX_SCHEDULE\tforeign\n").is_err());
        assert!(timer_result("").is_err());
    }

    #[test]
    fn reads_calendar_checks() {
        let output = "  Original form: daily\nNormalized form: *-*-* 00:00:00\n    Next elapse: Wed 2026-12-02 00:00:00 UTC\n       From now: 9h left\n   Iteration #2: Thu 2026-12-03 00:00:00 UTC\n   Iteration #3: Fri 2026-12-04 00:00:00 UTC\n";
        let calendar = parse_calendar(output).unwrap();
        assert_eq!(calendar.normalized, "*-*-* 00:00:00");
        assert_eq!(
            calendar.next,
            [
                "Wed 2026-12-02 00:00:00 UTC",
                "Thu 2026-12-03 00:00:00 UTC",
                "Fri 2026-12-04 00:00:00 UTC"
            ]
        );
        assert!(parse_calendar("").is_err());
    }
}
