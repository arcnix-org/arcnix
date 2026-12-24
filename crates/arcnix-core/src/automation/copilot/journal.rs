//! The execution journal: what became of each command the copilot asked to run and each file edit
//! it asked to save (design: Execution contract, Journal; M2b, M2c). Below, a command stands for
//! both.
//!
//! An append-only file of JSON lines under the copilot's data. Each record is written and synced
//! before the step it allows: `dispatching` is on the disk before a command can be sent, so a crash
//! at any point leaves either proof that nothing was sent, or a record that something may have
//! been.
//!
//! - **States.** `prepared` (the call arrived, before its card), `approved`, `dispatching` (the
//!   command may be sent from here on), `started` (the server confirmed it), then one end:
//!   `finished`, `cancelled` (never sent) or `unknown` (perhaps sent, and its result is not known).
//!   A file edit ends as `applied`, or as `unchanged` when it was stopped before the file was
//!   replaced, in place of `finished`. Only the person makes an `unknown` one `checked`: they
//!   looked at what became of it. Only the transitions in `State::may_become` are written.
//! - **Recovery.** Opening the journal ends what an earlier process left: `prepared` and `approved`
//!   become `cancelled`, `dispatching` and `started` become `unknown`. Nothing is ever run again.
//! - **Unresolved operations.** [`Journal::unresolved`] finds earlier attempts at the same effect
//!   (server, account, privilege and exact command, or file, version and result) whose outcome is
//!   not known, whatever conversation they came from. They only warn; they never authorize.
//! - **Privacy.** It keeps digests, states, times, exit codes, sizes, whether it was a command or a
//!   file edit, and whether the account is root (not which account it is). No command, path, file
//!   content, reason, output, conversation text or password is ever written.
//! - **Activity log (M2d).** [`Journal::log`] is what the person sees of it, by server. It reads
//!   the same records, so it can show nothing the journal does not keep, and it changes nothing.
//! - **Failing closed.** A record that cannot be written and synced is taken back and the step it
//!   allows is refused. If it cannot be taken back, or the file is not as this journal left it, the
//!   journal refuses every later step.
//!
//! One process owns it: the holder of the copilot's lifecycle lock.
use std::collections::HashMap;
#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::executor::Privilege;

/// How long an operation is kept, and how long an unknown outcome warns, in seconds: 7 days.
pub const RETENTION: u64 = 7 * 24 * 60 * 60;
const FILE: &str = "commands.jsonl";
const VERSION: u32 = 1;

/// How a command ended, as the server reported it. Never its output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finish {
    pub exit_code: i32,
    pub duration_ms: u64,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    /// Whether all of the output was read before the connection to the command was closed.
    pub complete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Prepared,
    Approved,
    Dispatching,
    Started,
    Finished(Finish),
    /// The file has the approved change.
    Applied,
    /// The edit was stopped, or refused by the server, before the file was replaced.
    Unchanged,
    Cancelled,
    Unknown,
    /// The outcome was never reported, and the person checked it.
    Checked,
}

impl State {
    /// The transitions a journal holds. Nothing leaves an end, and nothing that may have been sent
    /// becomes `cancelled`.
    fn may_become(self, next: State) -> bool {
        use State::{
            Applied, Approved, Cancelled, Checked, Dispatching, Finished, Prepared, Started,
            Unchanged, Unknown,
        };
        matches!(
            (self, next),
            (Prepared, Approved | Cancelled)
                // Approved again: the person entered sudo's password for the same command.
                | (Approved, Approved | Dispatching | Cancelled)
                | (Dispatching, Started | Finished(_) | Applied | Unchanged | Unknown)
                | (Started, Finished(_) | Applied | Unchanged | Unknown)
                | (Unknown, Checked)
        )
    }

    /// Whether the command may have been sent and its result is not known.
    pub fn unresolved(self) -> bool {
        matches!(self, State::Dispatching | State::Started | State::Unknown)
    }

    /// What an earlier process's operation becomes.
    fn recovered(self) -> Option<State> {
        match self {
            State::Prepared | State::Approved => Some(State::Cancelled),
            State::Dispatching | State::Started => Some(State::Unknown),
            State::Finished(_)
            | State::Applied
            | State::Unchanged
            | State::Cancelled
            | State::Unknown
            | State::Checked => None,
        }
    }
}

/// What was asked for. Nothing of what it would do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Work {
    Command,
    Edit,
}

/// What identifies an operation. Every field but the kinds, flags and numbers is a digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    /// The call it came from: session, turn, tool call and arguments.
    pub occurrence: String,
    /// What it would do: server identity, account, privilege and the exact command, or the file,
    /// the version it was made for and the result.
    pub effect: String,
    /// The server identity.
    pub server: String,
    pub administrator: bool,
    pub timeout_secs: u64,
    /// Missing in records written before the activity log (M2d).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<Work>,
    /// What the account is without `administrator`. Missing in earlier records, which is not the
    /// same as [`Privilege::Unknown`]: there, the server was asked and did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privilege: Option<Privilege>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Record {
    Prepared(Operation),
    Approved {
        /// The digest of the card the person approved.
        approval: String,
    },
    Dispatching,
    Started,
    Finished(Finish),
    Applied,
    Unchanged,
    Cancelled,
    Unknown,
    Checked,
}

impl Record {
    fn state(&self) -> State {
        match self {
            Self::Prepared(_) => State::Prepared,
            Self::Approved { .. } => State::Approved,
            Self::Dispatching => State::Dispatching,
            Self::Started => State::Started,
            Self::Finished(finish) => State::Finished(*finish),
            Self::Applied => State::Applied,
            Self::Unchanged => State::Unchanged,
            Self::Cancelled => State::Cancelled,
            Self::Unknown => State::Unknown,
            Self::Checked => State::Checked,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Line {
    v: u32,
    op: String,
    /// Seconds since the epoch.
    at: u64,
    #[serde(flatten)]
    record: Record,
}

struct Entry {
    operation: Operation,
    state: State,
    /// When it was last changed; for an unresolved one, about when it was sent.
    at: u64,
    /// Its place among the operations, in the order they were written.
    order: u64,
    /// When the copilot asked.
    asked: u64,
    /// When the person last approved it.
    approved: Option<u64>,
}

/// One operation as the activity log shows it (M2d).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Logged {
    pub op: String,
    /// `None` when an earlier version recorded it and its end does not tell.
    pub work: Option<Work>,
    pub administrator: bool,
    /// What the account is without `administrator`; `None` when an earlier version recorded it.
    pub privilege: Option<Privilege>,
    pub state: State,
    /// When the copilot asked. All times are seconds since the epoch.
    pub asked: u64,
    /// When the person approved it, if they did.
    pub approved: Option<u64>,
    /// When its state was last recorded.
    pub at: u64,
}

/// The activity log: each server's operations, by server identity, newest first.
pub type Log = HashMap<String, Vec<Logged>>;

/// An earlier attempt at the same effect whose outcome is not known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unresolved {
    pub op: String,
    /// Seconds since the epoch.
    pub at: u64,
    /// Whether it may still be running in this Arcnix.
    pub running: bool,
}

/// Where a test makes the disk fail while a record is written.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Nothing could be written.
    Write,
    /// Part of the record was written.
    Torn,
    /// The record was written, but not known to be on the disk.
    Sync,
    /// As [`Fault::Sync`], and the record cannot be taken back.
    Stuck,
}

#[cfg(any(test, feature = "test-support"))]
type Faults = Box<dyn FnMut(State) -> Option<Fault> + Send>;

pub struct Journal {
    path: PathBuf,
    /// The file's length after the last record. Any other length means someone else wrote it.
    len: u64,
    /// What the file holds up to there. `None` once a record could not be taken back.
    content: Option<Sha256>,
    entries: HashMap<String, Entry>,
    broken: bool,
    #[cfg(any(test, feature = "test-support"))]
    faults: Option<Faults>,
}

fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn encode(line: &Line) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(line)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn operation_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| anyhow!("Cannot name an operation: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

impl Journal {
    /// Opens the journal in `dir` at `now`, ending what an earlier process left (see the module)
    /// and forgetting operations older than [`RETENTION`]. A last line cut short by a crash is
    /// dropped: its sync had not returned, so the step it allows was never taken. Any other line
    /// that cannot be read is an error, and no command runs.
    pub fn open(dir: &Path, now: u64) -> Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(dir)
            .context("Cannot create the copilot's journal folder")?;
        let path = dir.join(FILE);
        let text = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error).context("Cannot read the copilot's journal"),
        };
        let whole = text
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |end| end + 1);
        let mut entries: HashMap<String, Entry> = HashMap::new();
        let mut lines: Vec<Line> = Vec::new();
        for (index, bytes) in text[..whole].split(|byte| *byte == b'\n').enumerate() {
            if bytes.is_empty() {
                continue;
            }
            let line: Line = serde_json::from_slice(bytes)
                .with_context(|| format!("Line {} of the copilot's journal", index + 1))?;
            apply(&mut entries, &line)
                .with_context(|| format!("Line {} of the copilot's journal", index + 1))?;
            lines.push(line);
        }
        let mut left: Vec<(String, State)> = entries
            .iter()
            .filter_map(|(op, entry)| Some((op.clone(), entry.state.recovered()?)))
            .collect();
        left.sort_by(|a, b| a.0.cmp(&b.0));
        for (op, state) in left {
            let line = Line {
                v: VERSION,
                // An unknown outcome is dated by when it may have been sent, not by the recovery.
                at: entries[&op].at,
                op,
                record: match state {
                    State::Cancelled => Record::Cancelled,
                    _ => Record::Unknown,
                },
            };
            apply(&mut entries, &line)?;
            lines.push(line);
        }
        entries.retain(|_, entry| now.saturating_sub(entry.at) < RETENTION);
        // Written anew beside it, then put in its place: a crash leaves one or the other whole.
        let staged = dir.join(format!("{FILE}.tmp"));
        let mut len = 0;
        let mut content = Sha256::new();
        {
            let mut options = OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options
                .open(&staged)
                .context("Cannot write the copilot's journal")?;
            for line in lines.iter().filter(|line| entries.contains_key(&line.op)) {
                let bytes = encode(line)?;
                file.write_all(&bytes)?;
                content.update(&bytes);
                len += bytes.len() as u64;
            }
            file.sync_all()?;
        }
        fs::rename(&staged, &path).context("Cannot replace the copilot's journal")?;
        sync_dir(dir)?;
        Ok(Self {
            path,
            len,
            content: Some(content),
            entries,
            broken: false,
            #[cfg(any(test, feature = "test-support"))]
            faults: None,
        })
    }

    /// Makes writing chosen records fail, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_when(&mut self, faults: impl FnMut(State) -> Option<Fault> + Send + 'static) {
        self.faults = Some(Box::new(faults));
    }

    /// A call arrived. Returns the operation's id.
    pub fn prepared(&mut self, operation: Operation, now: u64) -> Result<String> {
        ensure!(
            self.occurrence(&operation.occurrence).is_none(),
            "This call is already in the journal"
        );
        let op = operation_id()?;
        self.append(&op, Record::Prepared(operation), now)?;
        Ok(op)
    }

    /// The person approved it, as the card with digest `approval` showed it.
    pub fn approved(&mut self, op: &str, approval: &str, now: u64) -> Result<()> {
        let approval = approval.to_owned();
        self.append(op, Record::Approved { approval }, now)
    }

    /// It may be sent once this returns, and not before.
    pub fn dispatching(&mut self, op: &str, now: u64) -> Result<()> {
        self.append(op, Record::Dispatching, now)
    }

    /// The server confirmed it started.
    pub fn started(&mut self, op: &str, now: u64) -> Result<()> {
        self.append(op, Record::Started, now)
    }

    pub fn finished(&mut self, op: &str, finish: Finish, now: u64) -> Result<()> {
        self.append(op, Record::Finished(finish), now)
    }

    /// The file has the change.
    pub fn applied(&mut self, op: &str, now: u64) -> Result<()> {
        self.append(op, Record::Applied, now)
    }

    /// The file was not replaced, and will not be.
    pub fn unchanged(&mut self, op: &str, now: u64) -> Result<()> {
        self.append(op, Record::Unchanged, now)
    }

    /// It was never sent, and never will be.
    pub fn cancelled(&mut self, op: &str, now: u64) -> Result<()> {
        self.append(op, Record::Cancelled, now)
    }

    /// It may have been sent, and its result is not known.
    pub fn unknown(&mut self, op: &str, now: u64) -> Result<()> {
        self.append(op, Record::Unknown, now)
    }

    /// The person checked what became of an operation whose outcome is unknown: it no longer warns.
    pub fn checked(&mut self, op: &str, now: u64) -> Result<()> {
        self.append(op, Record::Checked, now)
    }

    pub fn state(&self, op: &str) -> Option<State> {
        self.entries.get(op).map(|entry| entry.state)
    }

    /// What became of the call `occurrence`, if it is in the journal.
    pub fn occurrence(&self, occurrence: &str) -> Option<State> {
        self.entries
            .values()
            .find(|entry| entry.operation.occurrence == occurrence)
            .map(|entry| entry.state)
    }

    /// Earlier attempts at `effect`, other than `op`, whose outcome is not known at `now`, oldest
    /// first.
    pub fn unresolved(&self, effect: &str, op: &str, now: u64) -> Vec<Unresolved> {
        let mut found: Vec<Unresolved> = self
            .entries
            .iter()
            .filter(|(id, entry)| {
                id.as_str() != op
                    && entry.operation.effect == effect
                    && entry.state.unresolved()
                    && now.saturating_sub(entry.at) < RETENTION
            })
            .map(|(id, entry)| Unresolved {
                op: id.clone(),
                at: entry.at,
                running: entry.state != State::Unknown,
            })
            .collect();
        found.sort_by(|a, b| (a.at, &a.op).cmp(&(b.at, &b.op)));
        found
    }

    /// What the journal holds at `now`, for the person: every operation kept, by server identity.
    pub fn log(&self, now: u64) -> Log {
        let mut log = Log::new();
        let mut entries: Vec<_> = self.entries.iter().collect();
        entries.sort_by_key(|(_, entry)| std::cmp::Reverse(entry.order));
        for (op, entry) in entries {
            if now.saturating_sub(entry.at) >= RETENTION {
                continue;
            }
            let work = entry.operation.work.or(match entry.state {
                State::Finished(_) => Some(Work::Command),
                State::Applied | State::Unchanged => Some(Work::Edit),
                _ => None,
            });
            let logged = Logged {
                op: op.clone(),
                work,
                administrator: entry.operation.administrator,
                privilege: entry.operation.privilege,
                state: entry.state,
                asked: entry.asked,
                approved: entry.approved,
                at: entry.at,
            };
            log.entry(entry.operation.server.clone())
                .or_default()
                .push(logged);
        }
        log
    }

    /// Grows with every record, so a reader can tell whether [`Self::log`] changed.
    pub fn size(&self) -> u64 {
        self.len
    }

    /// Whether the file holds exactly what this journal wrote. One that failed to take a record
    /// back cannot tell, and says so by refusing every later step, not here.
    pub(super) fn as_left(&self) -> bool {
        let Some(content) = &self.content else {
            return true;
        };
        let plain = fs::symlink_metadata(&self.path).is_ok_and(|meta| meta.is_file());
        plain
            && fs::read(&self.path)
                .is_ok_and(|bytes| Sha256::digest(bytes) == content.clone().finalize())
    }

    /// Writes one record and syncs it. On an error nothing changed: the record is taken back, or,
    /// when that fails too, the journal refuses everything from then on.
    fn append(&mut self, op: &str, record: Record, now: u64) -> Result<()> {
        ensure!(!self.broken, "The copilot's journal cannot be written");
        let line = Line {
            v: VERSION,
            op: op.to_owned(),
            at: now,
            record,
        };
        check(&self.entries, &line)?;
        let bytes = encode(&line)?;
        #[cfg(any(test, feature = "test-support"))]
        let fault = self
            .faults
            .as_mut()
            .and_then(|faults| faults(line.record.state()));
        // Opened each time, and never created: once the copilot's data was deleted, a record would
        // otherwise go to a file nobody can read again.
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
            .and_then(|file| Ok((file.metadata()?.len(), file)));
        let mut file = match opened {
            Ok((len, file)) if len == self.len => file,
            Ok(_) => {
                self.broken = true;
                bail!("The copilot's journal was changed by something else");
            }
            Err(error) => {
                self.broken = true;
                return Err(error).context("Cannot open the copilot's journal");
            }
        };
        let written = (|| -> std::io::Result<()> {
            file.seek(SeekFrom::Start(self.len))?;
            #[cfg(any(test, feature = "test-support"))]
            match fault {
                Some(Fault::Write) => return Err(std::io::Error::other("test: write")),
                Some(Fault::Torn) => {
                    file.write_all(&bytes[..bytes.len() / 2])?;
                    return Err(std::io::Error::other("test: torn write"));
                }
                Some(Fault::Sync | Fault::Stuck) => {
                    file.write_all(&bytes)?;
                    return Err(std::io::Error::other("test: sync"));
                }
                None => {}
            }
            file.write_all(&bytes)?;
            file.sync_all()
        })();
        if let Err(error) = written {
            #[cfg(any(test, feature = "test-support"))]
            let stuck = fault == Some(Fault::Stuck);
            #[cfg(not(any(test, feature = "test-support")))]
            let stuck = false;
            if stuck
                || file
                    .set_len(self.len)
                    .and_then(|()| file.sync_all())
                    .is_err()
            {
                self.broken = true;
                self.content = None;
            }
            return Err(error).context("Cannot write the copilot's journal");
        }
        self.len += bytes.len() as u64;
        if let Some(content) = &mut self.content {
            content.update(&bytes);
        }
        apply(&mut self.entries, &line)
    }
}

/// Whether `line` may follow what `entries` hold.
fn check(entries: &HashMap<String, Entry>, line: &Line) -> Result<()> {
    ensure!(line.v == VERSION, "Unknown journal version {}", line.v);
    match (entries.get(&line.op), &line.record) {
        (None, Record::Prepared(_)) => Ok(()),
        (Some(entry), record) if entry.state.may_become(record.state()) => Ok(()),
        (entry, record) => bail!(
            "An operation cannot go from {:?} to {:?}",
            entry.map(|entry| entry.state),
            record.state()
        ),
    }
}

fn apply(entries: &mut HashMap<String, Entry>, line: &Line) -> Result<()> {
    check(entries, line)?;
    let state = line.record.state();
    if let Record::Prepared(operation) = &line.record {
        let entry = Entry {
            operation: operation.clone(),
            state,
            at: line.at,
            order: entries.values().map(|e| e.order + 1).max().unwrap_or(0),
            asked: line.at,
            approved: None,
        };
        entries.insert(line.op.clone(), entry);
    } else if let Some(entry) = entries.get_mut(&line.op) {
        if state == State::Approved {
            entry.approved = Some(line.at);
        }
        entry.state = state;
        entry.at = line.at;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;
    const DONE: Finish = Finish {
        exit_code: 3,
        duration_ms: 12,
        stdout_bytes: 5,
        stderr_bytes: 0,
        complete: true,
    };

    fn operation(call: &str, effect: &str) -> Operation {
        Operation {
            occurrence: call.into(),
            effect: effect.into(),
            server: "sha256:server".into(),
            administrator: false,
            timeout_secs: 30,
            work: Some(Work::Command),
            privilege: Some(Privilege::Account),
        }
    }
    fn file(dir: &Path) -> PathBuf {
        dir.join(FILE)
    }
    /// An operation brought to each state in turn.
    fn at(journal: &mut Journal, call: &str, steps: usize) -> String {
        let op = journal.prepared(operation(call, "E"), NOW).unwrap();
        if steps > 0 {
            journal.approved(&op, "A", NOW).unwrap();
        }
        if steps > 1 {
            journal.dispatching(&op, NOW).unwrap();
        }
        if steps > 2 {
            journal.started(&op, NOW).unwrap();
        }
        if steps > 3 {
            journal.finished(&op, DONE, NOW).unwrap();
        }
        op
    }

    /// A process that stops in any state: what had not been sent is cancelled, what may have been
    /// is unknown, and an end stays what it was. A second restart changes nothing more.
    #[test]
    fn recovery_ends_every_state_honestly() {
        for (steps, expected) in [
            (0, State::Cancelled),
            (1, State::Cancelled),
            (2, State::Unknown),
            (3, State::Unknown),
            (4, State::Finished(DONE)),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let op = at(&mut Journal::open(dir.path(), NOW).unwrap(), "call", steps);
            for _ in 0..2 {
                let journal = Journal::open(dir.path(), NOW + 60).unwrap();
                assert_eq!(journal.state(&op), Some(expected), "after {steps} steps");
                assert_eq!(journal.occurrence("call"), Some(expected));
                let warned = journal.unresolved("E", "", NOW + 60);
                assert_eq!(warned.len(), usize::from(expected == State::Unknown));
                assert!(warned.iter().all(|u| u.at == NOW && !u.running));
            }
        }
    }

    /// Cutting the file at every byte, as a crash can, never makes a command that may have been
    /// sent look as if it was not: with the whole `dispatching` record on the disk it is unknown or
    /// finished, and without it, it was not sent.
    #[test]
    fn a_crash_at_any_byte_is_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let op = at(&mut Journal::open(dir.path(), NOW).unwrap(), "call", 4);
        let whole = fs::read(file(dir.path())).unwrap();
        let sent = {
            let text = String::from_utf8(whole.clone()).unwrap();
            let line = text.find("dispatching").unwrap();
            line + text[line..].find('\n').unwrap() + 1
        };
        for cut in 0..=whole.len() {
            let dir = tempfile::tempdir().unwrap();
            fs::write(file(dir.path()), &whole[..cut]).unwrap();
            let journal = Journal::open(dir.path(), NOW).unwrap();
            let state = journal.state(&op);
            if cut < sent {
                assert!(matches!(state, None | Some(State::Cancelled)), "{cut}");
            } else if cut < whole.len() {
                assert_eq!(state, Some(State::Unknown), "{cut}");
            } else {
                assert_eq!(state, Some(State::Finished(DONE)));
            }
        }
    }

    /// A record that could not be written or synced is not taken as written, and the next one goes
    /// on from what was there. Once a record cannot be taken back, nothing more is allowed.
    #[test]
    fn a_failed_write_allows_nothing() {
        for fault in [Fault::Write, Fault::Torn, Fault::Sync, Fault::Stuck] {
            let dir = tempfile::tempdir().unwrap();
            let mut journal = Journal::open(dir.path(), NOW).unwrap();
            let op = at(&mut journal, "call", 1);
            let mut once = Some(fault);
            journal.fail_when(move |state| (state == State::Dispatching).then(|| once.take())?);
            assert!(journal.dispatching(&op, NOW).is_err());
            assert_eq!(journal.state(&op), Some(State::Approved), "{fault:?}");
            let next = journal.cancelled(&op, NOW);
            assert_eq!(next.is_err(), fault == Fault::Stuck, "{fault:?}");
            if fault == Fault::Stuck {
                assert!(journal.prepared(operation("other", "E"), NOW).is_err());
            }
            drop(journal);
            let state = Journal::open(dir.path(), NOW).unwrap().state(&op);
            let expected = match fault {
                // It could not be taken back, so it warns.
                Fault::Stuck => State::Unknown,
                _ => State::Cancelled,
            };
            assert_eq!(state, Some(expected), "{fault:?}");
        }
    }

    /// A file edit's two certain ends stay what they are, warn about nothing, and are reached only
    /// from the step that let it be written.
    #[test]
    fn an_edits_certain_ends_are_kept() {
        type End = fn(&mut Journal, &str, u64) -> Result<()>;
        let ends: [(End, State); 2] = [
            (Journal::applied, State::Applied),
            (Journal::unchanged, State::Unchanged),
        ];
        for (end, state) in ends {
            let dir = tempfile::tempdir().unwrap();
            let mut journal = Journal::open(dir.path(), NOW).unwrap();
            let approved = at(&mut journal, "a", 1);
            assert!(end(&mut journal, &approved, NOW).is_err());
            // Whether or not the server confirmed that it started.
            let started = at(&mut journal, "c", 2);
            journal.started(&started, NOW).unwrap();
            end(&mut journal, &started, NOW).unwrap();
            assert_eq!(journal.state(&started), Some(state));
            let op = at(&mut journal, "b", 2);
            end(&mut journal, &op, NOW).unwrap();
            assert!(journal.unknown(&op, NOW).is_err());
            assert!(journal.checked(&op, NOW).is_err());
            assert!(journal.dispatching(&op, NOW).is_err());
            drop(journal);
            let journal = Journal::open(dir.path(), NOW).unwrap();
            assert_eq!(journal.state(&op), Some(state));
            assert!(journal.unresolved("E", "", NOW).is_empty());
        }
    }

    #[test]
    fn only_the_contracts_transitions_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path(), NOW).unwrap();
        let prepared = at(&mut journal, "a", 0);
        assert!(journal.dispatching(&prepared, NOW).is_err(), "not approved");
        assert!(journal.unknown(&prepared, NOW).is_err());
        let sent = at(&mut journal, "b", 2);
        assert!(journal.dispatching(&sent, NOW).is_err(), "sent once");
        assert!(journal.approved(&sent, "A", NOW).is_err());
        assert!(journal.cancelled(&sent, NOW).is_err(), "it may have run");
        let finished = at(&mut journal, "c", 4);
        assert!(journal.unknown(&finished, NOW).is_err());
        assert!(journal.dispatching(&finished, NOW).is_err());
        assert!(journal.started("nothing", NOW).is_err());
        assert!(
            journal.prepared(operation("c", "E"), NOW).is_err(),
            "one operation a call"
        );
    }

    /// The activity log: each server has its own operations, newest first, with when they were
    /// asked for, approved and ended. What is older than the journal keeps is not in it.
    #[test]
    fn the_log_has_each_servers_operations_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path(), NOW).unwrap();
        let empty = journal.size();
        assert!(journal.log(NOW).is_empty());
        let finished = journal.prepared(operation("a", "E"), NOW).unwrap();
        journal.approved(&finished, "A", NOW + 5).unwrap();
        journal.dispatching(&finished, NOW + 6).unwrap();
        journal.finished(&finished, DONE, NOW + 7).unwrap();
        let edit = Operation {
            work: Some(Work::Edit),
            administrator: true,
            ..operation("b", "F")
        };
        let declined = journal.prepared(edit, NOW + 10).unwrap();
        journal.cancelled(&declined, NOW + 11).unwrap();
        let elsewhere = Operation {
            server: "sha256:other".into(),
            privilege: Some(Privilege::Root),
            ..operation("c", "G")
        };
        let other = journal.prepared(elsewhere, NOW + 12).unwrap();
        assert!(journal.size() > empty);

        let log = journal.log(NOW + 12);
        let first = Logged {
            op: finished,
            work: Some(Work::Command),
            administrator: false,
            privilege: Some(Privilege::Account),
            state: State::Finished(DONE),
            asked: NOW,
            approved: Some(NOW + 5),
            at: NOW + 7,
        };
        let second = Logged {
            op: declined,
            work: Some(Work::Edit),
            administrator: true,
            privilege: Some(Privilege::Account),
            state: State::Cancelled,
            asked: NOW + 10,
            approved: None,
            at: NOW + 11,
        };
        assert_eq!(log["sha256:server"], [second, first]);
        let ops = |log: &Log, server: &str| log[server].iter().map(|l| l.op.clone()).collect();
        let others: Vec<String> = ops(&log, "sha256:other");
        assert_eq!((log.len(), others), (2, vec![other]));

        // Reading it wrote nothing, and a later Arcnix shows the same, with what it had to end.
        let written = journal.size();
        drop(journal);
        let journal = Journal::open(dir.path(), NOW + 20).unwrap();
        let again = journal.log(NOW + 20);
        assert_eq!(again["sha256:server"], log["sha256:server"]);
        assert_eq!(again["sha256:other"][0].privilege, Some(Privilege::Root));
        assert_eq!(again["sha256:other"][0].state, State::Cancelled);
        assert!(journal.size() > written, "the cancellation");
        let expired = journal.log(NOW + 8 + RETENTION);
        assert_eq!(expired["sha256:server"].len(), 1);
        assert!(journal.log(NOW + 12 + RETENTION).is_empty());
    }

    /// Several asked for within one second, or while the clock was set back, stay in order, also
    /// after the oldest expired and the journal was opened again.
    #[test]
    fn the_log_keeps_the_order_they_were_asked_in() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path(), NOW).unwrap();
        let old = NOW - RETENTION;
        let mut asked = Vec::new();
        for n in 0..12 {
            let at = if n < 4 { old } else { NOW - n % 3 };
            let op = journal.prepared(operation(&n.to_string(), "E"), at);
            asked.push(op.unwrap());
        }
        drop(journal);
        let mut journal = Journal::open(dir.path(), NOW).unwrap();
        for n in 12..16 {
            let op = journal.prepared(operation(&n.to_string(), "E"), NOW - 1);
            asked.push(op.unwrap());
        }
        asked.drain(..4);
        asked.reverse();
        let log = journal.log(NOW);
        let shown: Vec<&str> = log["sha256:server"].iter().map(|l| l.op.as_str()).collect();
        assert_eq!(shown, asked);
    }

    /// Records from before the activity log do not say what they were. They are read as before, and
    /// the log says it where the end tells.
    #[test]
    fn earlier_records_are_read_and_logged() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path(), NOW).unwrap();
        for (call, steps) in [("a", 4), ("b", 2), ("c", 2)] {
            let op = Operation {
                work: None,
                ..operation(call, call)
            };
            let op = journal.prepared(op, NOW).unwrap();
            journal.approved(&op, "A", NOW).unwrap();
            journal.dispatching(&op, NOW).unwrap();
            match (call, steps) {
                (_, 4) => journal.finished(&op, DONE, NOW).unwrap(),
                ("b", _) => journal.applied(&op, NOW).unwrap(),
                _ => {}
            }
        }
        drop(journal);
        let text = fs::read_to_string(file(dir.path())).unwrap();
        assert!(!text.contains("work"), "as an earlier version wrote it");
        let journal = Journal::open(dir.path(), NOW).unwrap();
        let mut works: Vec<_> = journal.log(NOW)["sha256:server"]
            .iter()
            .map(|logged| (format!("{:?}", logged.state), logged.work))
            .collect();
        works.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            works,
            [
                ("Applied".to_owned(), Some(Work::Edit)),
                (format!("{:?}", State::Finished(DONE)), Some(Work::Command)),
                ("Unknown".to_owned(), None),
            ]
        );
    }

    /// An unknown outcome warns about the same effect only, from any conversation, for 7 days.
    #[test]
    fn unresolved_operations_match_the_effect_until_they_expire() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path(), NOW).unwrap();
        let sent = at(&mut journal, "a", 2);
        assert!(journal.unresolved("E", "", NOW)[0].running);
        assert!(journal.unresolved("E", &sent, NOW).is_empty(), "itself");
        journal.unknown(&sent, NOW).unwrap();
        assert_eq!(journal.unresolved("E", "", NOW).len(), 1);
        assert!(journal.unresolved("F", "", NOW).is_empty());
        let last = NOW + RETENTION - 1;
        assert_eq!(journal.unresolved("E", "", last).len(), 1);
        assert!(journal.unresolved("E", "", last + 1).is_empty());
        drop(journal);
        assert!(
            Journal::open(dir.path(), last)
                .unwrap()
                .state(&sent)
                .is_some()
        );
        let journal = Journal::open(dir.path(), last + 1).unwrap();
        assert!(journal.state(&sent).is_none());
        assert_eq!(fs::read(file(dir.path())).unwrap(), b"");
    }

    /// A damaged journal, one changed by something else and one deleted all refuse.
    #[test]
    fn a_journal_not_as_it_was_left_refuses() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(file(dir.path()), "{\"v\":1}\n").unwrap();
        assert!(Journal::open(dir.path(), NOW).is_err());
        fs::remove_file(file(dir.path())).unwrap();

        let mut journal = Journal::open(dir.path(), NOW).unwrap();
        let op = at(&mut journal, "a", 1);
        fs::write(file(dir.path()), "").unwrap();
        assert!(journal.dispatching(&op, NOW).is_err());

        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path(), NOW).unwrap();
        let op = at(&mut journal, "a", 1);
        fs::remove_dir_all(dir.path()).unwrap();
        assert!(journal.dispatching(&op, NOW).is_err());
        assert!(!dir.path().exists(), "deleted data is not made again");
    }

    #[cfg(unix)]
    #[test]
    fn only_the_account_reads_the_journal() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal");
        Journal::open(&journal, NOW).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&journal), mode(&file(&journal))), (0o700, 0o600));
    }
}
