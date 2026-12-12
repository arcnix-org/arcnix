//! What the server itself schedules: systemd timers and cron.
//!
//! Arcnix has no scheduler of its own; the server keeps owning its schedule.
//! This reads, as the SSH account, the system timers and the account's user
//! timers with their last result, the account's crontab, `/etc/crontab`,
//! `/etc/cron.d`, the periodic folders and anacron. Other users' crontabs
//! are read through sudo, only when asked for. Nothing is written here;
//! [`crate::automation::schedule_changes`] edits the only two places Arcnix may change.
//!
//! Cron runs jobs by the wall clock of the server's time zone (or of
//! `CRON_TZ` where the implementation supports it), so next runs are computed
//! as wall-clock times from the server's own "now" in that zone and shown
//! with the zone's name.
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Result, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};
use time::{Date, Month, PrimitiveDateTime, Time};

use crate::automation::administrator::{self, Access, Ran};
use crate::connection::remote::RemoteSession;

const RESPONSE_LIMIT: usize = 8 * 1024 * 1024;
const FILE_LIMIT: usize = 64 * 1024;
const TIMER_PROPERTIES: &str = "Id,Description,Unit,NextElapseUSecRealtime,LastTriggerUSec,TimersCalendar,TimersMonotonic,ActiveState,UnitFileState,Persistent,FragmentPath";
const SERVICE_PROPERTIES: &str =
    "Id,Result,ExecMainStatus,ExecMainExitTimestamp,ActiveState,SubState,User";
/// Arcnix pauses a job in the account's crontab by putting this in front of
/// the line, and takes exactly this off again to resume it, so the line
/// comes back byte for byte.
pub const DISABLED: &str = "# arcnix-disabled: ";
/// The prefix of the timers Arcnix creates.
pub const ARCNIX_TIMER: &str = "arcnix-schedule-";

/// The read, as the SSH account.
const READ: &str = r#"# arcnix:schedule:read
export LC_ALL=C
cd /
file() {
  # kind, path: the file's state, then its text in base64 on one line.
  if [ ! -e "$2" ]; then printf 'ARCNIX_FILE\t%s\t%s\tmissing\n' "$1" "$2"; return; fi
  if [ ! -r "$2" ]; then printf 'ARCNIX_FILE\t%s\t%s\tpermission\n' "$1" "$2"; return; fi
  printf 'ARCNIX_FILE\t%s\t%s\tok\n' "$1" "$2"
  head -c 65537 -- "$2" | base64 | tr -d '\n'; printf '\n'
}
printf 'ARCNIX_SCHEDULE_V1\n'
printf 'ARCNIX_NOW\t%s\t%s\t%s\n' "$(date +%s)" "$(date '+%Y-%m-%d %H:%M:%S')" "$(date +%z)"
zone=$(timedatectl show --property=Timezone --value 2>/dev/null)
if [ -z "$zone" ] && [ -L /etc/localtime ]; then zone=$(readlink /etc/localtime | sed 's#.*/zoneinfo/##'); fi
if [ -z "$zone" ] && [ -r /etc/timezone ]; then zone=$(head -n 1 /etc/timezone); fi
printf 'ARCNIX_ZONE\t%s\t%s\n' "$zone" "$(date +%Z)"
printf 'ARCNIX_USER\t%s\t%s\n' "$(id -un)" "$(id -u)"
cron=none
if [ -x /lib/systemd/system-generators/systemd-crontab-generator ] || [ -x /usr/lib/systemd/system-generators/systemd-crontab-generator ]; then cron=systemd-cron
elif command -v crond >/dev/null 2>&1 || [ -x /usr/sbin/crond ]; then cron=cronie
elif command -v cron >/dev/null 2>&1 || [ -x /usr/sbin/cron ]; then cron=debian
fi
state=
for unit in cron.service crond.service; do
  s=$(systemctl is-active "$unit" 2>/dev/null) && { state=$s; break; }
  [ "$s" = inactive ] || [ "$s" = failed ] && [ -z "$state" ] && state=$s
done
printf 'ARCNIX_CRON\t%s\t%s\n' "$cron" "$state"
if command -v anacron >/dev/null 2>&1 || [ -x /usr/sbin/anacron ]; then printf 'ARCNIX_ANACRON\t1\n'; else printf 'ARCNIX_ANACRON\t0\n'; fi
# The x keeps the crontab's trailing newlines, so it is read byte for byte.
own=$(crontab -l 2>/dev/null && printf x)
case $own in
  *x)
    own=${own%x}
    printf 'ARCNIX_FILE\tuser\tcrontab -l\tok\n'
    printf '%s' "$own" | head -c 65537 | base64 | tr -d '\n'; printf '\n'
    # The digest of crontab -l itself: a crontab the shell can't hold
    # exactly (a NUL byte) then doesn't match and isn't offered for editing.
    if command -v sha256sum >/dev/null 2>&1; then
      printf 'ARCNIX_OWN_DIGEST\t%s\n' "$(crontab -l 2>/dev/null | sha256sum | cut -d' ' -f1)"
    fi
    ;;
  *)
    own=
    if crontab -l 2>&1 | grep -qi 'no crontab'; then
      printf 'ARCNIX_FILE\tuser\tcrontab -l\tmissing\n'
      command -v sha256sum >/dev/null 2>&1 && printf 'ARCNIX_OWN_DIGEST\t%s\n' "$(printf '' | sha256sum | cut -d' ' -f1)"
    else
      printf 'ARCNIX_FILE\tuser\tcrontab -l\tunavailable\n'
    fi
    ;;
esac
file system /etc/crontab
file anacrontab /etc/anacrontab
if [ -d /etc/cron.d ]; then
  for f in /etc/cron.d/*; do [ -f "$f" ] && file crond "$f"; done
fi
for period in hourly daily weekly monthly; do
  d=/etc/cron.$period
  [ -d "$d" ] || continue
  for f in "$d"/*; do
    [ -e "$f" ] || continue
    if [ -x "$f" ] && [ -f "$f" ]; then x=1; else x=0; fi
    printf 'ARCNIX_PERIODIC\t%s\t%s\t%s\n' "$period" "${f##*/}" "$x"
  done
done
# Now in each CRON_TZ zone, for jobs that set one.
{ printf '%s\n' "$own"; for f in /etc/crontab /etc/cron.d/*; do [ -f "$f" ] && [ -r "$f" ] && head -c 65537 -- "$f"; printf '\n'; done; } | sed -n 's/^[[:space:]]*CRON_TZ[[:space:]]*=[[:space:]]*[^A-Za-z0-9_+/-]*\([A-Za-z0-9_+/-]*\).*/\1/p' | sort -u | head -n 20 | while IFS= read -r z; do
  [ -n "$z" ] && printf 'ARCNIX_TZNOW\t%s\t%s\n' "$z" "$(TZ=$z date '+%Y-%m-%d %H:%M:%S')"
done
timers() {
  # scope, systemctl options
  scope=$1; shift
  list=$(systemctl "$@" list-units --all --type=timer --plain --no-legend --no-pager 2>/dev/null) || { printf 'ARCNIX_TIMERS_ERROR\t%s\n' "$scope"; return; }
  # A stopped, disabled timer isn't loaded, so list-units misses it; Arcnix's
  # own come from their unit files too, so they can be enabled again.
  ids=$({
    printf '%s\n' "$list" | awk '$1 ~ /\.timer$/ { print $1 }'
    systemctl "$@" list-unit-files --type=timer --no-legend --no-pager 'arcnix-schedule-*.timer' 2>/dev/null | awk '$1 ~ /\.timer$/ { print $1 }'
  } | sort -u | head -n 200)
  [ -n "$ids" ] || return
  # list-timers converts monotonic deadlines to wall-clock time and selects
  # the earliest deadline for timers with both kinds of trigger.
  TZ=UTC SYSTEMD_COLORS=0 systemctl "$@" list-timers --all --full --no-legend --no-pager 2>/dev/null |
    awk 'NF >= 6 && $(NF-1) ~ /\.timer$/ && $2 ~ /^[0-9]+-[0-9]+-[0-9]+$/ && $4 == "UTC" {print $(NF-1), $2, $3}' |
    head -n 200 | while read -r timer day clock; do
      v="$day $clock UTC"
      e=$(date -d "$v" +%s 2>/dev/null) && printf 'ARCNIX_NEXT\t%s\t%s\t%s\t%s\n' "$scope" "$timer" "$v" "$e"
    done
  printf 'ARCNIX_TIMERS\t%s\n' "$scope"
  # shellcheck disable=SC2086
  shown=$(systemctl "$@" show --no-pager --property=__TIMERS__ -- $ids 2>/dev/null)
  printf '%s\n' "$shown"
  printf 'ARCNIX_SERVICES\t%s\n' "$scope"
  units=$(printf '%s\n' "$shown" | sed -n 's/^Unit=//p' | sort -u)
  # shellcheck disable=SC2086
  [ -n "$units" ] && services=$(systemctl "$@" show --no-pager --property=__SERVICES__ -- $units 2>/dev/null) && printf '%s\n' "$services"
  printf 'ARCNIX_END_UNITS\n'
  printf '%s\n%s\n' "$shown" "${services:-}" | sed -n 's/^\(NextElapseUSecRealtime\|LastTriggerUSec\|ExecMainExitTimestamp\)=//p' | sort -u | while IFS= read -r v; do
    [ -n "$v" ] && [ "$v" != n/a ] || continue
    e=$(date -d "$v" +%s 2>/dev/null) && printf 'ARCNIX_STAMP\t%s\t%s\n' "$v" "$e"
  done
}
timers system
if [ -z "${XDG_RUNTIME_DIR:-}" ] && [ -d "/run/user/$(id -u)" ]; then export XDG_RUNTIME_DIR="/run/user/$(id -u)"; fi
[ "$(id -u)" -ne 0 ] && timers user --user
printf 'ARCNIX_LINGER\t%s\n' "$(loginctl show-user "$(id -un)" --property=Linger --value 2>/dev/null)"
printf 'ARCNIX_END\n'
"#;

/// Other users' crontabs, as administrator.
const SPOOL: &str = r#"export LC_ALL=C
cd /
printf 'ARCNIX_SPOOL_V1\n'
# Keep crontab records on the response stream and send only zone names to sort.
exec 3>&1
for d in /var/spool/cron/crontabs /var/spool/cron; do
  [ -d "$d" ] || continue
  for f in "$d"/*; do
    [ -f "$f" ] && [ ! -L "$f" ] || continue
    printf 'ARCNIX_FILE\tspool\t%s\tok\n' "$f" >&3
    head -c 65537 -- "$f" | base64 | tr -d '\n' >&3; printf '\n' >&3
    head -c 65537 -- "$f" | sed -n 's/^[[:space:]]*CRON_TZ[[:space:]]*=[[:space:]]*[^A-Za-z0-9_+/-]*\([A-Za-z0-9_+/-]*\).*/\1/p'
  done
done | sort -u | head -n 20 | while IFS= read -r z; do
  [ -n "$z" ] && printf 'ARCNIX_TZNOW\t%s\t%s\n' "$z" "$(TZ=$z date '+%Y-%m-%d %H:%M:%S')"
done
printf 'ARCNIX_END\n'
"#;

pub fn read_command() -> String {
    READ.replace("__TIMERS__", TIMER_PROPERTIES)
        .replace("__SERVICES__", SERVICE_PROPERTIES)
}

/// The cron daemon in use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Implementation {
    /// Debian's Vixie cron: no `CRON_TZ`; `/etc/cron.d` names must be
    /// letters, digits, `_` and `-`.
    Debian,
    /// cronie (RHEL, Fedora, Arch), which supports `CRON_TZ`.
    Cronie,
    /// systemd-cron, which turns crontabs into timers.
    SystemdCron,
    #[default]
    None,
}

impl Implementation {
    pub fn label(self) -> &'static str {
        match self {
            Self::Debian => "Debian cron",
            Self::Cronie => "cronie",
            Self::SystemdCron => "systemd-cron",
            Self::None => "no cron daemon",
        }
    }
    fn supports_cron_tz(self) -> bool {
        matches!(self, Self::Cronie | Self::SystemdCron)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    /// The SSH account's crontab.
    Own,
    /// `/etc/crontab`.
    System,
    /// A file in `/etc/cron.d`.
    CronD,
    /// Another user's crontab, read through sudo.
    Spool,
}

impl Source {
    /// System crontabs name the user each job runs as.
    pub fn has_user(self) -> bool {
        matches!(self, Self::System | Self::CronD)
    }
}

/// A set of values of one cron field, as bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Set(u64);

impl Set {
    fn contains(self, value: u32) -> bool {
        value < 64 && self.0 & (1 << value) != 0
    }
    fn values(self, low: u32, high: u32) -> Vec<u32> {
        (low..=high).filter(|v| self.contains(*v)).collect()
    }
}

/// A parsed five-field schedule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fields {
    pub minute: Set,
    pub hour: Set,
    pub day: Set,
    pub month: Set,
    /// Sunday is 0; 7 is folded into 0.
    pub weekday: Set,
    /// The field started with `*`, which matters for the day rule.
    pub day_any: bool,
    pub weekday_any: bool,
    /// The fields as written, or the macro.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Schedule {
    Reboot,
    Fields(Fields),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub line: usize,
    /// Paused by Arcnix: the line starts with [`DISABLED`], so cron skips it.
    pub disabled: bool,
    pub schedule: Schedule,
    /// The user it runs as, for system crontabs.
    pub user: String,
    pub command: String,
    /// The `CRON_TZ` in effect, if the implementation honours it.
    pub zone: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Line {
    Job(Job),
    /// `NAME=value`.
    Variable {
        line: usize,
        name: String,
        value: String,
    },
    /// Text that isn't a job, a variable, a comment or blank.
    Unparsed {
        line: usize,
        text: String,
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Crontab {
    pub source: Source,
    /// The file, or the user for `crontab -l` and spool files.
    pub path: String,
    /// The owner of a spool file.
    pub owner: String,
    /// "ok", "missing", "permission", "unavailable", "large".
    pub status: String,
    pub lines: Vec<Line>,
    /// Debian cron skips `/etc/cron.d` files with other names.
    pub ignored: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Periodic {
    /// "hourly", "daily", "weekly", "monthly".
    pub period: String,
    pub name: String,
    pub executable: bool,
    /// run-parts runs only names of letters, digits, `_` and `-`.
    pub runs: bool,
}

/// A time systemd reported, and its Unix time when it could be read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stamp {
    pub text: String,
    pub epoch: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Run {
    /// The user the service runs as; empty for root or a user unit.
    pub user: String,
    pub result: String,
    pub status: Option<i32>,
    pub exited: Option<Stamp>,
    pub active: String,
    pub sub: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timer {
    /// True for the SSH account's own user timers.
    pub user: bool,
    pub id: String,
    pub description: String,
    /// The unit it starts.
    pub unit: String,
    /// `OnCalendar=` expressions.
    pub calendar: Vec<String>,
    /// `OnBootSec=`, `OnUnitActiveSec=` and the like.
    pub monotonic: Vec<String>,
    pub next: Option<Stamp>,
    pub last: Option<Stamp>,
    pub active: String,
    pub enabled: String,
    pub persistent: bool,
    pub run: Option<Run>,
    /// The unit file systemd loaded the timer from.
    pub path: String,
}

impl Timer {
    /// The name of a timer Arcnix created, `arcnix-schedule-<name>.timer`
    /// loaded from `/etc/systemd/system` or the account's
    /// `~/.config/systemd/user`. Only these may be changed. A transient or
    /// distribution unit with a similar name is not one.
    pub fn arcnix_name(&self) -> Option<&str> {
        let name = self.id.strip_prefix(ARCNIX_TIMER)?.strip_suffix(".timer")?;
        crate::automation::schedule_changes::validate_name(name).ok()?;
        let expected = if self.user {
            self.path
                .strip_suffix(&format!("/.config/systemd/user/{}", self.id))
                .is_some_and(|home| home.starts_with('/'))
        } else {
            self.path == format!("/etc/systemd/system/{}", self.id)
        };
        expected.then_some(name)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Clock {
    pub epoch: i64,
    /// The server's wall clock.
    pub local: Option<PrimitiveDateTime>,
    pub offset: String,
    /// Such as `Europe/Berlin`; may be empty.
    pub zone: String,
    /// Such as `CET`.
    pub abbreviation: String,
}

impl Clock {
    pub fn zone_label(&self) -> String {
        match (self.zone.is_empty(), self.abbreviation.is_empty()) {
            (false, _) => self.zone.clone(),
            (true, false) => format!("{} (UTC{})", self.abbreviation, self.offset),
            (true, true) => format!("UTC{}", self.offset),
        }
    }
}

/// The account's crontab exactly as `crontab -l` printed it, when Arcnix
/// can edit it: read whole, valid UTF-8, and matching the server's digest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnCrontab {
    /// Empty when the account has no crontab.
    pub text: String,
    /// SHA-256 of `text`, in hex; a save goes through only while
    /// `crontab -l` still has this digest.
    pub digest: String,
}

pub fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reading {
    pub clock: Clock,
    /// Now in each `CRON_TZ` zone the crontabs use.
    pub zones: BTreeMap<String, PrimitiveDateTime>,
    pub user: String,
    pub implementation: Implementation,
    /// The cron service's state, such as "active".
    pub cron_state: String,
    pub anacron: bool,
    pub crontabs: Vec<Crontab>,
    /// `/etc/anacrontab`, when readable.
    pub anacrontab: Option<String>,
    pub periodic: Vec<Periodic>,
    pub timers: Vec<Timer>,
    /// The user manager didn't answer, so user timers aren't listed.
    pub user_timers_unavailable: bool,
    /// The account's crontab, when it can be edited.
    pub own: Option<OwnCrontab>,
    /// Whether the account's user manager keeps running after logout
    /// (`loginctl enable-linger`); `None` when loginctl didn't say.
    pub linger: Option<bool>,
}

impl Reading {
    /// Periodic folders anacron runs, from `/etc/anacrontab`.
    pub fn anacron_folders(&self) -> Vec<String> {
        let Some(text) = &self.anacrontab else {
            return vec![];
        };
        ["hourly", "daily", "weekly", "monthly"]
            .iter()
            .filter(|p| {
                text.lines().any(|l| {
                    !l.trim_start().starts_with('#') && l.contains(&format!("/etc/cron.{p}"))
                })
            })
            .map(|p| (*p).to_owned())
            .collect()
    }

    /// The wall clock now for a job: in its `CRON_TZ`, or the server's.
    pub fn now_for(&self, job: &Job) -> Option<PrimitiveDateTime> {
        if job.zone.is_empty() {
            self.clock.local
        } else {
            self.zones.get(&job.zone).copied()
        }
    }
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

fn value(text: &str, names: &[&str], offset: u32) -> Result<u32> {
    if let Some(index) = names.iter().position(|n| n.eq_ignore_ascii_case(text)) {
        return Ok(index as u32 + offset);
    }
    ensure!(
        !text.is_empty() && text.len() <= 2 && text.bytes().all(|b| b.is_ascii_digit()),
        "{text:?} is not a number"
    );
    Ok(text.parse()?)
}

/// One field: `*`, `5`, `1-5`, `*/15`, `1-30/2`, `5/10`, names, and lists.
fn field(text: &str, low: u32, high: u32, names: &[&str], offset: u32) -> Result<Set> {
    ensure!(!text.is_empty() && text.len() <= 200, "empty field");
    let mut set = 0u64;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step: u32 = step
                    .parse()
                    .map_err(|_| anyhow::anyhow!("bad step {step:?}"))?;
                ensure!(step >= 1 && step <= high, "bad step {step}");
                (range, step)
            }
            None => (part, 1),
        };
        let (start, end) = if range == "*" {
            (low, high)
        } else if let Some((a, b)) = range.split_once('-') {
            (value(a, names, offset)?, value(b, names, offset)?)
        } else {
            let start = value(range, names, offset)?;
            // `5/10` means from 5 to the end, every 10.
            (start, if part.contains('/') { high } else { start })
        };
        ensure!(
            start >= low && end <= high && start <= end,
            "{range:?} is outside {low}-{high}"
        );
        let mut v = start;
        while v <= end {
            set |= 1 << v;
            v += step;
        }
    }
    Ok(Set(set))
}

fn fields(parts: &[&str]) -> Result<Fields> {
    let [minute, hour, day, month, weekday] = parts else {
        anyhow::bail!("a schedule has five fields");
    };
    let mut weekdays = field(weekday, 0, 7, &DAYS, 0)?;
    if weekdays.contains(7) {
        weekdays.0 = (weekdays.0 | 1) & !(1 << 7);
    }
    Ok(Fields {
        minute: field(minute, 0, 59, &[], 0)?,
        hour: field(hour, 0, 23, &[], 0)?,
        day: field(day, 1, 31, &[], 0)?,
        month: field(month, 1, 12, &MONTHS, 1)?,
        weekday: weekdays,
        day_any: day.starts_with('*'),
        weekday_any: weekday.starts_with('*'),
        text: parts.join(" "),
    })
}

fn macro_fields(name: &str) -> Option<Fields> {
    let parts: &[&str] = match name {
        "@yearly" | "@annually" => &["0", "0", "1", "1", "*"],
        "@monthly" => &["0", "0", "1", "*", "*"],
        "@weekly" => &["0", "0", "*", "*", "0"],
        "@daily" | "@midnight" => &["0", "0", "*", "*", "*"],
        "@hourly" => &["0", "*", "*", "*", "*"],
        _ => return None,
    };
    let mut fields = fields(parts).ok()?;
    fields.text = name.into();
    Some(fields)
}

/// Splits off the first `count` whitespace-separated words of a line.
fn words(text: &str, count: usize) -> Option<(Vec<&str>, &str)> {
    let mut rest = text.trim_start();
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let end = rest.find(char::is_whitespace)?;
        out.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    Some((out, rest))
}

/// A schedule as written in a crontab: five fields or a macro.
pub fn parse_schedule(text: &str) -> Result<Schedule> {
    let text = text.trim();
    if text.starts_with('@') {
        ensure!(
            !text.contains(char::is_whitespace),
            "A macro schedule is one word"
        );
        if text == "@reboot" {
            return Ok(Schedule::Reboot);
        }
        // cron compares macro names exactly: `@Daily` is refused.
        return macro_fields(text)
            .map(Schedule::Fields)
            .ok_or_else(|| anyhow::anyhow!("Unknown schedule {text}"));
    }
    let parts: Vec<&str> = text.split_whitespace().collect();
    Ok(Schedule::Fields(fields(&parts)?))
}

/// One job line, or why it isn't one.
fn parse_job(
    line: &str,
    number: usize,
    source: Source,
    zone: &str,
) -> std::result::Result<Job, String> {
    let user_field = usize::from(source.has_user());
    let (schedule, rest) = if line.starts_with('@') {
        let Some((head, rest)) = words(line, 1 + user_field).or_else(|| {
            // A macro with nothing after it.
            (user_field == 0 && !line.contains(char::is_whitespace)).then_some((vec![line], ""))
        }) else {
            return Err("Missing command".into());
        };
        let schedule = if head[0] == "@reboot" {
            Schedule::Reboot
        } else if let Some(fields) = macro_fields(head[0]) {
            Schedule::Fields(fields)
        } else {
            return Err(format!("Unknown schedule {}", head[0]));
        };
        (schedule, (head.get(1).copied().unwrap_or_default(), rest))
    } else {
        let Some((head, rest)) = words(line, 5 + user_field) else {
            return Err("A job has five schedule fields and a command".into());
        };
        let fields = fields(&head[..5]).map_err(|error| format!("{error:#}"))?;
        (
            Schedule::Fields(fields),
            (head.get(5).copied().unwrap_or_default(), rest),
        )
    };
    let (user, command) = rest;
    if command.is_empty() {
        return Err("Missing command".into());
    }
    Ok(Job {
        line: number,
        disabled: false,
        schedule,
        user: user.to_owned(),
        command: command.to_owned(),
        zone: zone.to_owned(),
    })
}

/// Reads a crontab. System crontabs (`/etc/crontab`, `/etc/cron.d`) have a
/// user field after the schedule. In a user's crontab (the account's own, or
/// another user's read through sudo, which that user may have edited with
/// Arcnix), a job Arcnix paused (a line starting with [`DISABLED`]) is listed
/// as disabled. Other comments, and the marker in `/etc/crontab` and
/// `/etc/cron.d`, which Arcnix never edits, are skipped.
pub fn parse_crontab(text: &str, source: Source, implementation: Implementation) -> Vec<Line> {
    let mut out = Vec::new();
    let mut zone = String::new();
    for (index, raw) in text.lines().enumerate() {
        let number = index + 1;
        if let Some(paused) = raw
            .strip_prefix(DISABLED)
            .filter(|_| matches!(source, Source::Own | Source::Spool))
        {
            if let Ok(job) = parse_job(paused.trim(), number, source, &zone) {
                out.push(Line::Job(Job {
                    disabled: true,
                    ..job
                }));
            }
            continue;
        }
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // `NAME = value`, before a schedule could be read from it.
        if let Some((name, value)) = line.split_once('=') {
            let name = name.trim();
            if !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !name.as_bytes()[0].is_ascii_digit()
            {
                let value = value.trim().trim_matches(['"', '\'']).to_owned();
                if name == "CRON_TZ" && implementation.supports_cron_tz() {
                    zone = value.clone();
                }
                out.push(Line::Variable {
                    line: number,
                    name: name.to_owned(),
                    value,
                });
                continue;
            }
        }
        out.push(match parse_job(line, number, source, &zone) {
            Ok(job) => Line::Job(job),
            Err(reason) => Line::Unparsed {
                line: number,
                text: raw.to_owned(),
                reason,
            },
        });
    }
    out
}

fn matches_day(fields: &Fields, date: Date) -> bool {
    let day = fields.day.contains(u32::from(date.day()));
    let weekday = fields
        .weekday
        .contains(u32::from(date.weekday().number_days_from_sunday()));
    // Vixie cron and cronie: when either field starts with `*`, both must
    // match; only when neither does is either one enough.
    if fields.day_any || fields.weekday_any {
        day && weekday
    } else {
        day || weekday
    }
}

/// The next `count` wall-clock times after `after` that the schedule
/// matches, searching up to about five years ahead.
pub fn next_runs(
    fields: &Fields,
    after: PrimitiveDateTime,
    count: usize,
) -> Vec<PrimitiveDateTime> {
    let mut out = Vec::new();
    if count == 0 {
        return out;
    }
    let minutes = fields.minute.values(0, 59);
    let hours = fields.hour.values(0, 23);
    let mut date = after.date();
    for _ in 0..(366 * 5) {
        if fields.month.contains(u32::from(u8::from(date.month()))) && matches_day(fields, date) {
            for &hour in &hours {
                for &minute in &minutes {
                    let Ok(time) = Time::from_hms(hour as u8, minute as u8, 0) else {
                        continue;
                    };
                    let at = PrimitiveDateTime::new(date, time);
                    if at > after {
                        out.push(at);
                        if out.len() == count {
                            return out;
                        }
                    }
                }
            }
        }
        let Some(next) = date.next_day() else { break };
        date = next;
    }
    out
}

fn list(values: &[u32], name: impl Fn(u32) -> String) -> String {
    // Runs of three or more consecutive values read as a range.
    let mut parts = Vec::new();
    let mut index = 0;
    while index < values.len() {
        let start = index;
        while index + 1 < values.len() && values[index + 1] == values[index] + 1 {
            index += 1;
        }
        if index - start >= 2 {
            parts.push(format!("{}–{}", name(values[start]), name(values[index])));
        } else {
            for v in &values[start..=index] {
                parts.push(name(*v));
            }
        }
        index += 1;
    }
    parts.join(", ")
}

const WEEKDAY_NAMES: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// A step that covers the whole field evenly, such as `*/15`.
fn every(set: Set, low: u32, high: u32) -> Option<u32> {
    let values = set.values(low, high);
    if values.len() < 2 || values[0] != low {
        return None;
    }
    let step = values[1] - values[0];
    (values.windows(2).all(|w| w[1] - w[0] == step) && values.last()? + step > high).then_some(step)
}

/// The schedule in plain words, in English (the window translates the
/// pieces it knows).
pub fn describe(schedule: &Schedule) -> String {
    let fields = match schedule {
        Schedule::Reboot => return "At every boot".into(),
        Schedule::Fields(fields) => fields,
    };
    let minutes = fields.minute.values(0, 59);
    let hours = fields.hour.values(0, 23);
    let time = if minutes.len() == 60 && hours.len() == 24 {
        "Every minute".to_owned()
    } else if let (Some(step), true) = (every(fields.minute, 0, 59), hours.len() == 24) {
        format!("Every {step} minutes")
    } else if minutes.len() == 1 && hours.len() == 24 {
        format!("Every hour at minute {}", minutes[0])
    } else if minutes.len() == 1 && hours.len() <= 6 {
        let times: Vec<String> = hours
            .iter()
            .map(|h| format!("{h:02}:{:02}", minutes[0]))
            .collect();
        format!("At {}", times.join(", "))
    } else if minutes.len() == 1 {
        format!(
            "At minute {} past hours {}",
            minutes[0],
            list(&hours, |h| h.to_string())
        )
    } else if minutes.len() == 60 {
        format!(
            "Every minute during hours {}",
            list(&hours, |h| h.to_string())
        )
    } else {
        format!(
            "At minutes {} past {}",
            list(&minutes, |m| m.to_string()),
            if hours.len() == 24 {
                "every hour".to_owned()
            } else {
                format!("hours {}", list(&hours, |h| h.to_string()))
            }
        )
    };
    let days = fields.day.values(1, 31);
    let weekdays = fields.weekday.values(0, 6);
    let months = fields.month.values(1, 12);
    let day_text = list(&days, |d| d.to_string());
    let weekday_text = list(&weekdays, |d| WEEKDAY_NAMES[d as usize].to_owned());
    let mut out = time;
    match (days.len() == 31, weekdays.len() == 7) {
        (true, true) => {
            if months.len() == 12 {
                out.push_str(" every day");
            }
        }
        (true, false) => out.push_str(&format!(" on {weekday_text}")),
        (false, true) => out.push_str(&format!(" on day {day_text} of the month")),
        // A field starting with `*` makes cron require both.
        (false, false) if fields.day_any || fields.weekday_any => out.push_str(&format!(
            " on day {day_text} of the month when it is a {weekday_text}"
        )),
        (false, false) => out.push_str(&format!(
            " on day {day_text} of the month, and on {weekday_text}"
        )),
    }
    if months.len() < 12 {
        out.push_str(&format!(
            " in {}",
            list(&months, |m| MONTH_NAMES[m as usize - 1].to_owned())
        ));
    }
    out
}

fn parse_local(text: &str) -> Option<PrimitiveDateTime> {
    let (date, time) = text.trim().split_once(' ')?;
    let mut d = date.split('-').map(str::parse::<u32>);
    let (y, m, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let mut t = time.split(':').map(str::parse::<u8>);
    let (h, min, s) = (t.next()?.ok()?, t.next()?.ok()?, t.next()?.ok()?);
    let date =
        Date::from_calendar_date(y as i32, Month::try_from(m as u8).ok()?, day as u8).ok()?;
    Some(PrimitiveDateTime::new(
        date,
        Time::from_hms(h, min, s).ok()?,
    ))
}

fn decode_bytes(line: Option<&str>) -> Result<Option<Vec<u8>>> {
    let Some(line) = line else {
        return Ok(None);
    };
    let bytes = STANDARD.decode(line.trim())?;
    ensure!(bytes.len() <= FILE_LIMIT + 1, "File too large");
    Ok(Some(bytes))
}

fn decode(line: Option<&str>) -> Result<Option<String>> {
    Ok(decode_bytes(line)?.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

/// Debian cron reads /etc/cron.d files only with run-parts style names.
fn run_parts_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Whether run-parts runs a periodic script with this name: Debian's
/// run-parts runs only letters, digits, `_` and `-`; cronie's skips backup
/// and package leftovers.
fn runs_periodic(implementation: Implementation, name: &str) -> bool {
    match implementation {
        Implementation::Cronie => {
            !name.starts_with('.')
                && ![
                    "~", ",", ",v", ".rpmsave", ".rpmorig", ".rpmnew", ".swp", ".cfsaved",
                ]
                .iter()
                .any(|suffix| name.ends_with(suffix))
        }
        _ => run_parts_name(name),
    }
}

/// `{ OnCalendar=*-*-* 06:00:00 ; next_elapse=... }` → `*-*-* 06:00:00`.
fn timer_specs(value: &str) -> Vec<String> {
    value
        .split("} {")
        .filter_map(|part| {
            let part = part.trim().trim_start_matches('{').trim_end_matches('}');
            let (kind, rest) = part.trim().split_once('=')?;
            let spec = rest.split(" ;").next()?.trim();
            (!spec.is_empty()).then(|| {
                if kind == "OnCalendar" {
                    spec.to_owned()
                } else {
                    format!("{kind}={spec}")
                }
            })
        })
        .collect()
}

fn units(block: &str) -> Vec<BTreeMap<String, String>> {
    block
        .split("\n\n")
        .map(|unit| {
            // systemctl prints each entry of a list property on its own line.
            let mut fields: BTreeMap<String, String> = BTreeMap::new();
            for (key, value) in unit.lines().filter_map(|l| l.split_once('=')) {
                fields
                    .entry(key.to_owned())
                    .and_modify(|v| {
                        v.push(' ');
                        v.push_str(value);
                    })
                    .or_insert_with(|| value.to_owned());
            }
            fields
        })
        .filter(|u| !u.is_empty())
        .collect()
}

fn stamp(value: Option<&String>, stamps: &BTreeMap<String, i64>) -> Option<Stamp> {
    let text = value?.trim();
    if text.is_empty() || text == "n/a" || text == "0" {
        return None;
    }
    let epoch = stamps.get(text).copied().or_else(|| {
        // Old systemd prints microseconds.
        text.parse::<i64>().ok().map(|us| us / 1_000_000)
    });
    Some(Stamp {
        text: text.to_owned(),
        epoch,
    })
}

fn file_status(status: &str) -> &str {
    match status {
        "ok" | "missing" | "permission" | "unavailable" => status,
        _ => "unavailable",
    }
}

pub fn parse(output: &str) -> Result<Reading> {
    let mut lines = output.lines();
    ensure!(
        lines.next() == Some("ARCNIX_SCHEDULE_V1"),
        "Invalid schedule response"
    );
    let mut reading = Reading::default();
    let mut files: Vec<(String, String, String, Option<String>)> = Vec::new();
    // The account's crontab byte for byte, and the server's digest of it.
    let mut own_exact: Option<String> = None;
    let mut own_digest: Option<String> = None;
    let mut stamps = BTreeMap::new();
    let mut deadlines = BTreeMap::new();
    // (user scope, timers block, services block)
    let mut blocks: Vec<(bool, String, String)> = Vec::new();
    let mut collecting: Option<(bool, bool)> = None;
    let mut ended = false;
    while let Some(line) = lines.next() {
        ensure!(!ended, "Invalid schedule response");
        if let Some((user, services)) = collecting {
            if line == "ARCNIX_END_UNITS" {
                collecting = None;
            } else if let Some(scope) = line.strip_prefix("ARCNIX_SERVICES\t") {
                ensure!(
                    scope == if user { "user" } else { "system" },
                    "Invalid schedule response"
                );
                collecting = Some((user, true));
            } else if let Some(block) = blocks.last_mut() {
                let target = if services { &mut block.2 } else { &mut block.1 };
                target.push_str(line);
                target.push('\n');
            }
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        match fields.as_slice() {
            ["ARCNIX_END"] => ended = true,
            ["ARCNIX_NEXT", scope @ ("system" | "user"), id, text, epoch] => {
                if let Ok(epoch) = epoch.parse() {
                    deadlines.insert(
                        (*scope == "user", (*id).to_owned()),
                        Stamp {
                            text: (*text).to_owned(),
                            epoch: Some(epoch),
                        },
                    );
                }
            }
            ["ARCNIX_NOW", epoch, local, offset] => {
                reading.clock.epoch = epoch.parse().unwrap_or_default();
                reading.clock.local = parse_local(local);
                reading.clock.offset = (*offset).to_owned();
            }
            ["ARCNIX_ZONE", zone, abbreviation] => {
                reading.clock.zone = (*zone).to_owned();
                reading.clock.abbreviation = (*abbreviation).to_owned();
            }
            ["ARCNIX_USER", name, _] => reading.user = (*name).to_owned(),
            ["ARCNIX_CRON", kind, state] => {
                reading.implementation = match *kind {
                    "debian" => Implementation::Debian,
                    "cronie" => Implementation::Cronie,
                    "systemd-cron" => Implementation::SystemdCron,
                    _ => Implementation::None,
                };
                reading.cron_state = (*state).to_owned();
            }
            ["ARCNIX_ANACRON", present] => reading.anacron = *present == "1",
            ["ARCNIX_OWN_DIGEST", value] => own_digest = Some((*value).to_owned()),
            ["ARCNIX_LINGER", value] => {
                reading.linger = match *value {
                    "yes" => Some(true),
                    "no" => Some(false),
                    _ => None,
                }
            }
            ["ARCNIX_FILE", kind, path, status] => {
                let text = if *status == "ok" {
                    let bytes = decode_bytes(lines.next())?;
                    if *kind == "user" {
                        own_exact = bytes
                            .clone()
                            .filter(|b| b.len() <= FILE_LIMIT)
                            .and_then(|b| String::from_utf8(b).ok());
                    }
                    bytes.map(|b| String::from_utf8_lossy(&b).into_owned())
                } else {
                    if *kind == "user" && *status == "missing" {
                        own_exact = Some(String::new());
                    }
                    None
                };
                ensure!(files.len() < 1000, "Too many crontab files");
                files.push((
                    (*kind).to_owned(),
                    (*path).to_owned(),
                    file_status(status).to_owned(),
                    text,
                ));
            }
            ["ARCNIX_PERIODIC", period, name, executable] => {
                ensure!(reading.periodic.len() < 2000, "Too many periodic jobs");
                reading.periodic.push(Periodic {
                    period: (*period).to_owned(),
                    name: (*name).to_owned(),
                    executable: *executable == "1",
                    runs: *executable == "1" && runs_periodic(reading.implementation, name),
                });
            }
            ["ARCNIX_TZNOW", zone, local] => {
                if let Some(now) = parse_local(local) {
                    reading.zones.insert((*zone).to_owned(), now);
                }
            }
            ["ARCNIX_TIMERS", scope] => {
                let user = *scope == "user";
                blocks.push((user, String::new(), String::new()));
                collecting = Some((user, false));
            }
            ["ARCNIX_TIMERS_ERROR", scope] => {
                if *scope == "user" {
                    reading.user_timers_unavailable = true;
                }
            }
            ["ARCNIX_STAMP", text, epoch] => {
                if let Ok(epoch) = epoch.parse() {
                    stamps.insert((*text).to_owned(), epoch);
                }
            }
            _ => {}
        }
    }
    ensure!(ended, "Incomplete schedule response");
    reading.own = own_exact.and_then(|text| {
        let digest = digest(&text);
        (own_digest.as_deref() == Some(digest.as_str())).then_some(OwnCrontab { text, digest })
    });
    for (kind, path, status, text) in files {
        let source = match kind.as_str() {
            "user" => Source::Own,
            "system" => Source::System,
            "crond" => Source::CronD,
            "anacrontab" => {
                reading.anacrontab = text;
                continue;
            }
            _ => continue,
        };
        let name = path.rsplit('/').next().unwrap_or_default();
        let large = text.as_ref().is_some_and(|t| t.len() > FILE_LIMIT);
        reading.crontabs.push(Crontab {
            source,
            path: if source == Source::Own {
                reading.user.clone()
            } else {
                path.clone()
            },
            owner: String::new(),
            status: if large { "large".into() } else { status },
            lines: text
                .filter(|_| !large)
                .map(|t| parse_crontab(&t, source, reading.implementation))
                .unwrap_or_default(),
            ignored: source == Source::CronD
                && reading.implementation == Implementation::Debian
                && !run_parts_name(name),
        });
    }
    for (user, timers, services) in blocks {
        let runs: BTreeMap<String, Run> = units(&services)
            .into_iter()
            .filter_map(|u| {
                Some((
                    u.get("Id")?.clone(),
                    Run {
                        user: u.get("User").cloned().unwrap_or_default(),
                        result: u.get("Result").cloned().unwrap_or_default(),
                        status: u.get("ExecMainStatus").and_then(|s| s.parse().ok()),
                        exited: stamp(u.get("ExecMainExitTimestamp"), &stamps),
                        active: u.get("ActiveState").cloned().unwrap_or_default(),
                        sub: u.get("SubState").cloned().unwrap_or_default(),
                    },
                ))
            })
            .collect();
        for u in units(&timers) {
            let Some(id) = u.get("Id").filter(|id| id.ends_with(".timer")) else {
                continue;
            };
            let unit = u.get("Unit").cloned().unwrap_or_default();
            reading.timers.push(Timer {
                user,
                id: id.clone(),
                description: u.get("Description").cloned().unwrap_or_default(),
                run: runs.get(&unit).cloned(),
                unit,
                calendar: u
                    .get("TimersCalendar")
                    .map(|v| timer_specs(v))
                    .unwrap_or_default(),
                monotonic: u
                    .get("TimersMonotonic")
                    .map(|v| timer_specs(v))
                    .unwrap_or_default(),
                next: deadlines
                    .remove(&(user, id.clone()))
                    .or_else(|| stamp(u.get("NextElapseUSecRealtime"), &stamps)),
                last: stamp(u.get("LastTriggerUSec"), &stamps),
                active: u.get("ActiveState").cloned().unwrap_or_default(),
                enabled: u.get("UnitFileState").cloned().unwrap_or_default(),
                persistent: u.get("Persistent").is_some_and(|p| p == "yes"),
                path: u.get("FragmentPath").cloned().unwrap_or_default(),
            });
        }
    }
    reading.timers.sort_by_key(|t| {
        (
            t.next.as_ref().and_then(|s| s.epoch).unwrap_or(i64::MAX),
            t.id.clone(),
        )
    });
    Ok(reading)
}

pub fn read(session: &RemoteSession) -> Result<Reading> {
    session.require_linux_capability("Scheduled jobs")?;
    let output = crate::desktop::server_apps::execute(session, &read_command(), RESPONSE_LIMIT)?;
    ensure!(
        output.exit_code == 0,
        "Could not read the schedule (exit {}): {}",
        output.exit_code,
        output.stderr.trim()
    );
    parse(&output.stdout)
}

/// Other users' crontabs, or how sudo refused.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spool {
    pub access: Access,
    pub crontabs: Vec<Crontab>,
    /// Now in each `CRON_TZ` zone these crontabs use.
    pub zones: BTreeMap<String, PrimitiveDateTime>,
}

/// The administrator script that prints other users' crontabs.
pub fn spool_command() -> &'static str {
    SPOOL
}

pub fn parse_spool(output: &str, implementation: Implementation, own: &str) -> Result<Spool> {
    let mut lines = output.lines();
    let mut zones = BTreeMap::new();
    ensure!(
        lines.next() == Some("ARCNIX_SPOOL_V1"),
        "Invalid crontab response"
    );
    let mut out = Vec::new();
    let mut ended = false;
    while let Some(line) = lines.next() {
        ensure!(!ended, "Invalid crontab response");
        if line == "ARCNIX_END" {
            ended = true;
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        if let ["ARCNIX_TZNOW", zone, local] = fields.as_slice() {
            if let Some(now) = parse_local(local) {
                zones.insert((*zone).to_owned(), now);
            }
            continue;
        }
        if let ["ARCNIX_FILE", "spool", path, "ok"] = fields.as_slice() {
            let text = decode(lines.next())?.unwrap_or_default();
            let owner = path.rsplit('/').next().unwrap_or_default().to_owned();
            if owner == own || owner.starts_with('.') || owner.contains('~') {
                continue;
            }
            ensure!(out.len() < 1000, "Too many crontabs");
            let large = text.len() > FILE_LIMIT;
            out.push(Crontab {
                source: Source::Spool,
                path: (*path).to_owned(),
                owner,
                status: if large { "large" } else { "ok" }.into(),
                lines: if large {
                    vec![]
                } else {
                    parse_crontab(&text, Source::Spool, implementation)
                },
                ignored: false,
            });
        }
    }
    ensure!(ended, "Incomplete crontab response");
    out.sort_by(|a, b| a.owner.cmp(&b.owner));
    Ok(Spool {
        access: Access::Granted,
        crontabs: out,
        zones,
    })
}

/// The SSH account, and whether it can reach root.
pub(crate) struct Account {
    pub root: bool,
    pub name: String,
    pub sudo: bool,
}

impl Account {
    pub(crate) fn probe(session: &RemoteSession) -> Result<Self> {
        let probe = session.exec(
            "# arcnix:schedule:probe\nprintf '%s\\t%s\\t' \"$(id -u)\" \"$(id -un)\"\nif command -v sudo >/dev/null 2>&1; then printf 1; else printf 0; fi",
        )?;
        ensure!(probe.exit_code == 0, "Cannot inspect the server account");
        let parts: Vec<&str> = probe.stdout.trim().split('\t').collect();
        let [uid, name, sudo] = parts.as_slice() else {
            anyhow::bail!("Cannot inspect the server account");
        };
        Ok(Self {
            root: *uid == "0",
            name: (*name).to_owned(),
            sudo: *sudo == "1",
        })
    }
}

/// Reads other users' crontabs through sudo (or as root).
pub fn read_spool(
    session: &RemoteSession,
    sudo: Option<&str>,
    implementation: Implementation,
    cancel: &AtomicBool,
) -> Result<Spool> {
    let account = Account::probe(session)?;
    let (root, own) = (account.root, account.name.as_str());
    if !root && !account.sudo {
        return Ok(Spool {
            access: Access::Unavailable(
                "Other users' crontabs need root. This account isn't root and the server has no sudo.".into(),
            ),
            crontabs: vec![],
            zones: BTreeMap::new(),
        });
    }
    let ran = administrator::run(
        session,
        administrator::Request {
            label: "Crontab",
            script: SPOOL.into(),
            root,
            sudo: !root,
            password: sudo,
            limit: RESPONSE_LIMIT,
            timeout: Duration::from_secs(60),
        },
        cancel,
    )?;
    Ok(match ran {
        Ran::Output(output) => parse_spool(&output, implementation, own)?,
        Ran::Refused(access) => Spool {
            access,
            crontabs: vec![],
            zones: BTreeMap::new(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> PrimitiveDateTime {
        parse_local(text).unwrap()
    }

    fn job(text: &str, source: Source) -> Job {
        match parse_crontab(text, source, Implementation::Cronie).remove(0) {
            Line::Job(job) => job,
            other => panic!("{other:?}"),
        }
    }

    fn fields_of(text: &str) -> Fields {
        match job(&format!("{text} true"), Source::Own).schedule {
            Schedule::Fields(fields) => fields,
            Schedule::Reboot => panic!(),
        }
    }

    fn runs(text: &str, after: &str, count: usize) -> Vec<String> {
        next_runs(&fields_of(text), at(after), count)
            .iter()
            .map(|t| {
                format!(
                    "{}-{:02}-{:02} {:02}:{:02}",
                    t.year(),
                    u8::from(t.month()),
                    t.day(),
                    t.hour(),
                    t.minute()
                )
            })
            .collect()
    }

    #[test]
    fn parses_fields() {
        let f = fields_of("*/15 9-17 * * mon-fri");
        assert_eq!(f.minute.values(0, 59), [0, 15, 30, 45]);
        assert_eq!(f.hour.values(0, 23), (9..=17).collect::<Vec<_>>());
        assert_eq!(f.weekday.values(0, 6), [1, 2, 3, 4, 5]);
        assert!(f.day_any && !f.weekday_any);
        let f = fields_of("5/20 0 1,15 JAN,Jul 7");
        assert_eq!(f.minute.values(0, 59), [5, 25, 45]);
        assert_eq!(f.month.values(1, 12), [1, 7]);
        // 7 is Sunday.
        assert_eq!(f.weekday.values(0, 6), [0]);
        let f = fields_of("0-30/10 */6 */2 * *");
        assert_eq!(f.minute.values(0, 59), [0, 10, 20, 30]);
        assert_eq!(f.hour.values(0, 23), [0, 6, 12, 18]);
        assert_eq!(f.day.values(1, 31)[..3], [1, 3, 5]);
        assert!(f.day_any);
    }

    #[test]
    fn reads_crontab_lines() {
        let text = "# comment\n\nSHELL=/bin/bash\nMAILTO = \"ops@example.com\"\nCRON_TZ=Asia/Tokyo\n0 3 * * * root /usr/local/bin/backup --full\n@reboot root /usr/bin/warm\n@daily\troot\trun-parts /etc/cron.daily\n61 * * * * root nope\n* * * * root\n@fortnightly root x\n*/5 * * * * root /bin/echo % done\n";
        let lines = parse_crontab(text, Source::System, Implementation::Cronie);
        assert!(
            matches!(&lines[0], Line::Variable { name, value, .. } if name == "SHELL" && value == "/bin/bash")
        );
        assert!(
            matches!(&lines[1], Line::Variable { name, value, .. } if name == "MAILTO" && value == "ops@example.com")
        );
        let Line::Job(backup) = &lines[3] else {
            panic!("{:?}", lines[3])
        };
        assert_eq!((backup.line, backup.user.as_str()), (6, "root"));
        assert_eq!(backup.command, "/usr/local/bin/backup --full");
        assert_eq!(backup.zone, "Asia/Tokyo");
        assert!(
            matches!(&lines[4], Line::Job(Job { schedule: Schedule::Reboot, user, .. }) if user == "root")
        );
        let Line::Job(daily) = &lines[5] else {
            panic!()
        };
        assert!(matches!(&daily.schedule, Schedule::Fields(f) if f.text == "@daily"));
        assert_eq!(daily.command, "run-parts /etc/cron.daily");
        for (index, line) in [(6, 9), (7, 10), (8, 11)] {
            assert!(
                matches!(&lines[index], Line::Unparsed { line: l, .. } if *l == line),
                "{:?}",
                lines[index]
            );
        }
        let Line::Job(echo) = &lines[9] else { panic!() };
        assert_eq!(echo.command, "/bin/echo % done");
        // A user crontab has no user field.
        let own = job("30 2 * * 0 /home/a/run.sh arg", Source::Own);
        assert_eq!(
            (own.user.as_str(), own.command.as_str()),
            ("", "/home/a/run.sh arg")
        );
        // Debian cron ignores CRON_TZ.
        let debian = parse_crontab(
            "CRON_TZ=UTC\n0 1 * * * x\n",
            Source::Own,
            Implementation::Debian,
        );
        assert!(matches!(&debian[1], Line::Job(j) if j.zone.is_empty()));
    }

    #[test]
    fn computes_next_runs() {
        assert!(runs("* * * * *", "2026-12-01 09:50:30", 0).is_empty());
        assert_eq!(
            runs("*/15 9-10 * * *", "2026-12-01 09:50:30", 3),
            ["2026-12-01 10:00", "2026-12-01 10:15", "2026-12-01 10:30"]
        );
        assert_eq!(
            runs("0 0 1 * *", "2026-12-15 12:00:00", 2),
            ["2027-01-01 00:00", "2027-02-01 00:00"]
        );
        // Leap day.
        assert_eq!(
            runs("0 12 29 2 *", "2026-03-01 00:00:00", 1),
            ["2028-02-29 12:00"]
        );
        // 2026-12-01 is a Tuesday.
        assert_eq!(
            runs("30 8 * * mon,fri", "2026-12-01 00:00:00", 2),
            ["2026-12-04 08:30", "2026-12-07 08:30"]
        );
        // An exact minute that has passed moves to the next day.
        assert_eq!(
            runs("0 9 * * *", "2026-12-01 09:00:00", 1),
            ["2026-12-02 09:00"]
        );
        // A day that never comes gives nothing.
        assert!(runs("0 0 31 2 *", "2026-01-01 00:00:00", 1).is_empty());
    }

    #[test]
    fn day_of_month_and_weekday_combine_with_or() {
        // Both restricted: the 13th, or any Friday.
        assert_eq!(
            runs("0 0 13 * 5", "2026-12-01 00:00:00", 4),
            [
                "2026-12-04 00:00",
                "2026-12-11 00:00",
                "2026-12-13 00:00",
                "2026-12-18 00:00"
            ]
        );
        // A field starting with `*` (even with a step) makes both required.
        assert_eq!(
            runs("0 0 */1 * 5", "2026-12-01 00:00:00", 2),
            ["2026-12-04 00:00", "2026-12-11 00:00"]
        );
        assert_eq!(
            runs("0 0 13 * *", "2026-12-01 00:00:00", 1),
            ["2026-12-13 00:00"]
        );
    }

    #[test]
    fn a_starred_field_makes_both_day_fields_required() {
        assert_eq!(
            runs("0 0 */2 * *", "2026-11-30 12:00:00", 3),
            ["2026-12-01 00:00", "2026-12-03 00:00", "2026-12-05 00:00"]
        );
        // Odd days that are Mondays: 2026-12-07 is the first, then 2026-12-21.
        assert_eq!(
            runs("0 0 */2 * 1", "2026-12-01 00:00:00", 2),
            ["2026-12-07 00:00", "2026-12-21 00:00"]
        );
        assert_eq!(
            runs("0 0 * * */2", "2026-11-30 12:00:00", 2),
            ["2026-12-01 00:00", "2026-12-03 00:00"]
        );
        let say = |text: &str| describe(&job(&format!("{text} true"), Source::Own).schedule);
        assert!(
            say("0 3 */2 * *").starts_with("At 03:00 on day 1, 3, 5"),
            "{}",
            say("0 3 */2 * *")
        );
        assert_eq!(
            say("0 3 * * */2"),
            "At 03:00 on Sunday, Tuesday, Thursday, Saturday"
        );
        assert!(say("0 0 */2 * 1").ends_with("of the month when it is a Monday"));
    }

    #[test]
    fn periodic_rules_follow_the_implementation() {
        assert!(runs_periodic(Implementation::Cronie, "backup.sh"));
        assert!(!runs_periodic(Implementation::Cronie, "backup.sh.rpmsave"));
        assert!(!runs_periodic(Implementation::Cronie, "notes~"));
        assert!(!runs_periodic(Implementation::Debian, "backup.sh"));
        assert!(runs_periodic(Implementation::Debian, "logrotate"));
    }

    #[test]
    fn describes_schedules() {
        let say = |text: &str| describe(&job(&format!("{text} true"), Source::Own).schedule);
        assert_eq!(say("* * * * *"), "Every minute every day");
        assert_eq!(say("*/5 * * * *"), "Every 5 minutes every day");
        assert_eq!(say("0 * * * *"), "Every hour at minute 0 every day");
        assert_eq!(say("0 3 * * *"), "At 03:00 every day");
        assert_eq!(
            say("30 6,18 * * mon-fri"),
            "At 06:30, 18:30 on Monday–Friday"
        );
        assert_eq!(say("0 0 1 * *"), "At 00:00 on day 1 of the month");
        assert_eq!(
            say("0 0 13 * 5"),
            "At 00:00 on day 13 of the month, and on Friday"
        );
        assert_eq!(say("15 4 * 1,7 *"), "At 04:15 in January, July");
        assert_eq!(say("@weekly"), "At 00:00 on Sunday");
        assert_eq!(say("@reboot"), "At every boot");
        assert_eq!(
            say("0,30 9-17 * * *"),
            "At minutes 0, 30 past hours 9–17 every day"
        );
    }

    #[test]
    fn parses_a_reading() {
        let encode = |text: &str| STANDARD.encode(text);
        let output = format!(
            "ARCNIX_SCHEDULE_V1
ARCNIX_NOW\t1764576000\t2026-12-01 09:00:00\t+0100
ARCNIX_ZONE\tEurope/Berlin\tCET
ARCNIX_USER\tdeploy\t1000
ARCNIX_CRON\tdebian\tactive
ARCNIX_ANACRON\t1
ARCNIX_FILE\tuser\tcrontab -l\tok
{}
ARCNIX_FILE\tsystem\t/etc/crontab\tok
{}
ARCNIX_FILE\tanacrontab\t/etc/anacrontab\tok
{}
ARCNIX_FILE\tcrond\t/etc/cron.d/php.dpkg-dist\tok
{}
ARCNIX_FILE\tcrond\t/etc/cron.d/secret\tpermission
ARCNIX_PERIODIC\tdaily\tlogrotate\t1
ARCNIX_PERIODIC\tdaily\told.sh\t1
ARCNIX_PERIODIC\tweekly\tman-db\t0
ARCNIX_TZNOW\tAsia/Tokyo\t2026-12-01 17:00:00
ARCNIX_TIMERS\tsystem
Id=logrotate.timer
Description=Daily rotation of log files
Unit=logrotate.service
NextElapseUSecRealtime=Wed 2026-12-02 00:00:00 CET
LastTriggerUSec=Tue 2026-12-01 00:00:03 CET
TimersCalendar={{ OnCalendar=*-*-* 00:00:00 ; next_elapse=Wed 2026-12-02 00:00:00 CET }}
TimersMonotonic=
ActiveState=active
UnitFileState=enabled
Persistent=yes

Id=fstrim.timer
Description=Discard unused blocks once a week
Unit=fstrim.service
NextElapseUSecRealtime=
LastTriggerUSec=n/a
TimersCalendar=
TimersMonotonic={{ OnBootUSec=15min ; next_elapse=0 }}
TimersMonotonic={{ OnUnitActiveUSec=1w ; next_elapse=0 }}
ActiveState=inactive
UnitFileState=disabled
Persistent=no
ARCNIX_SERVICES\tsystem
Id=logrotate.service
Result=exit-code
ExecMainStatus=1
ExecMainExitTimestamp=Tue 2026-12-01 00:00:04 CET
ActiveState=failed
SubState=failed
ARCNIX_END_UNITS
ARCNIX_STAMP\tWed 2026-12-02 00:00:00 CET\t1764630000
ARCNIX_STAMP\tTue 2026-12-01 00:00:03 CET\t1764543603
ARCNIX_NEXT\tsystem\tfstrim.timer\t2026-12-03 00:00:00 UTC\t1796256000
ARCNIX_TIMERS_ERROR\tuser
ARCNIX_END
",
            encode("CRON_TZ=Asia/Tokyo\n0 18 * * * /home/deploy/report\n"),
            encode("17 * * * * root cd / && run-parts --report /etc/cron.hourly\n"),
            encode(
                "1\t5\tcron.daily\trun-parts --report /etc/cron.daily\n7\t10\tcron.weekly\trun-parts --report /etc/cron.weekly\n"
            ),
            encode("0 0 * * * root php\n"),
        );
        let reading = parse(&output).unwrap();
        assert_eq!(reading.clock.zone_label(), "Europe/Berlin");
        assert_eq!(reading.clock.local, Some(at("2026-12-01 09:00:00")));
        assert_eq!(reading.user, "deploy");
        assert_eq!(reading.implementation, Implementation::Debian);
        assert!(reading.anacron);
        assert_eq!(reading.anacron_folders(), ["daily", "weekly"]);
        assert_eq!(reading.crontabs.len(), 4);
        let own = &reading.crontabs[0];
        assert_eq!((own.source, own.path.as_str()), (Source::Own, "deploy"));
        // Debian cron doesn't honour CRON_TZ, so the job keeps the server zone.
        let Line::Job(report) = &own.lines[1] else {
            panic!()
        };
        assert!(report.zone.is_empty());
        assert_eq!(reading.now_for(report), reading.clock.local);
        assert!(reading.crontabs[2].ignored);
        assert_eq!(reading.crontabs[3].status, "permission");
        assert_eq!(
            reading.periodic.iter().map(|p| p.runs).collect::<Vec<_>>(),
            [true, false, false]
        );
        assert_eq!(reading.zones["Asia/Tokyo"], at("2026-12-01 17:00:00"));
        assert!(reading.user_timers_unavailable);
        let logrotate = &reading.timers[0];
        assert_eq!(logrotate.id, "logrotate.timer");
        assert_eq!(logrotate.calendar, ["*-*-* 00:00:00"]);
        assert_eq!(logrotate.next.as_ref().unwrap().epoch, Some(1_764_630_000));
        assert!(logrotate.persistent && !logrotate.user);
        let run = logrotate.run.as_ref().unwrap();
        assert_eq!((run.result.as_str(), run.status), ("exit-code", Some(1)));
        let fstrim = &reading.timers[1];
        assert_eq!(
            fstrim.monotonic,
            ["OnBootUSec=15min", "OnUnitActiveUSec=1w"]
        );
        assert_eq!(fstrim.next.as_ref().unwrap().epoch, Some(1_796_256_000));
        assert!(fstrim.last.is_none() && fstrim.run.is_none());
        assert!(parse("ARCNIX_SCHEDULE_V1\nARCNIX_NOW\t1\t2\t3\n").is_err());
    }

    #[test]
    fn offers_the_own_crontab_for_editing_only_when_exact() {
        let text = "MAILTO=me\n# arcnix-disabled: 0 3 * * * /bin/backup\n\n";
        let output = |digest: &str| {
            format!(
                "ARCNIX_SCHEDULE_V1\nARCNIX_USER\tdeploy\t1000\nARCNIX_CRON\tdebian\tactive\nARCNIX_FILE\tuser\tcrontab -l\tok\n{}\nARCNIX_OWN_DIGEST\t{digest}\nARCNIX_TIMERS\tsystem\nId=arcnix-schedule-nightly.timer\nUnit=arcnix-schedule-nightly.service\nFragmentPath=/etc/systemd/system/arcnix-schedule-nightly.timer\n\nId=arcnix-schedule-ci.timer\nFragmentPath=/run/systemd/transient/arcnix-schedule-ci.timer\nARCNIX_SERVICES\tsystem\nId=arcnix-schedule-nightly.service\nUser=deploy\nARCNIX_END_UNITS\nARCNIX_TIMERS\tuser\nId=arcnix-schedule-mine.timer\nFragmentPath=/home/deploy/.config/systemd/user/arcnix-schedule-mine.timer\nARCNIX_SERVICES\tuser\nARCNIX_END_UNITS\nARCNIX_LINGER\tno\nARCNIX_END\n",
                STANDARD.encode(text)
            )
        };
        let reading = parse(&output(&digest(text))).unwrap();
        let own = reading.own.as_ref().unwrap();
        assert_eq!(own.text, text);
        assert_eq!(reading.linger, Some(false));
        let lines = &reading.crontabs[0].lines;
        assert!(
            matches!(&lines[1], Line::Job(j) if j.disabled && j.line == 2 && j.command == "/bin/backup")
        );
        // Sorted by name when nothing is scheduled; the transient one isn't Arcnix's.
        let names: Vec<Option<&str>> = reading.timers.iter().map(Timer::arcnix_name).collect();
        assert_eq!(names, [None, Some("mine"), Some("nightly")]);
        assert_eq!(reading.timers[2].run.as_ref().unwrap().user, "deploy");
        // It counts in other users' crontabs, but not in system files.
        assert!(
            parse_crontab(text, Source::Spool, Implementation::Debian)
                .iter()
                .any(|l| matches!(l, Line::Job(j) if j.disabled))
        );
        assert!(
            parse_crontab(text, Source::CronD, Implementation::Debian)
                .iter()
                .all(|l| !matches!(l, Line::Job(_)))
        );
        // A digest that doesn't match the text read means it can't be edited.
        assert!(parse(&output(&digest("other"))).unwrap().own.is_none());
        // No crontab yet: an empty one can be edited.
        let missing = "ARCNIX_SCHEDULE_V1\nARCNIX_FILE\tuser\tcrontab -l\tmissing\nARCNIX_OWN_DIGEST\te3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\nARCNIX_END\n";
        assert_eq!(parse(missing).unwrap().own.unwrap().text, "");
    }

    #[test]
    fn reads_other_users_crontabs() {
        let output = format!(
            "ARCNIX_SPOOL_V1\nARCNIX_FILE\tspool\t/var/spool/cron/crontabs/www-data\tok\n{}\nARCNIX_FILE\tspool\t/var/spool/cron/crontabs/deploy\tok\n{}\nARCNIX_END\n",
            STANDARD.encode("*/10 * * * * php /var/www/artisan schedule:run\n"),
            STANDARD.encode("0 1 * * * x\n")
        );
        let spool = parse_spool(
            &output.replace(
                "ARCNIX_END\n",
                "ARCNIX_TZNOW\tAsia/Tokyo\t2026-12-01 17:00:00\nARCNIX_END\n",
            ),
            Implementation::Debian,
            "deploy",
        )
        .unwrap();
        assert_eq!(spool.crontabs.len(), 1);
        assert_eq!(spool.crontabs[0].owner, "www-data");
        assert!(
            matches!(&spool.crontabs[0].lines[0], Line::Job(j) if j.command.starts_with("php"))
        );
        assert_eq!(spool.zones["Asia/Tokyo"], at("2026-12-01 17:00:00"));
    }

    #[test]
    fn read_command_fills_in_properties() {
        let command = read_command();
        assert!(command.contains(TIMER_PROPERTIES) && command.contains(SERVICE_PROPERTIES));
        assert!(!command.contains("__TIMERS__"));
    }
}
