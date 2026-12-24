//! Approved commands and file edits (Octos M2b and M2c; design: Approvals, Revalidation, Commands,
//! File edits).
//!
//! Both go the same way, told here for a command. For an edit, [`Work::Edit`], "sent" means that
//! Arcnix may have begun to write: its card opens only on the exact change made from the real file
//! ([`super::super::edits`]), and it ends as saved, as not changed, or as unknown.
//!
//! A command goes one way, each step under the executor's lock:
//!
//! 1. **Prepared.** The account's effective user id is read. Then the call is journaled, and its
//!    card shows the exact command, where it would run and whether that is as root ([`RunCard`]).
//!    Nothing of the command is sent.
//! 2. **Approved.** The person approves the card by its digest, which covers the command, the
//!    server identity, address and account, the privilege, the timeout, the conversation, the turn,
//!    the tool call, both connection generations, the registration, the recipient, the settings
//!    revision and every earlier attempt the card warned about. A card that changed since is shown
//!    again.
//! 3. **Dispatching.** Once the server is ready, [`RunGate::submit`] checks all of it again, with
//!    the configuration as saved at that moment, uses up the approval and syncs the journal. Only
//!    then does it hand out the command line, once. Retirement, disconnects, revocations and
//!    cancellations take the same lock: each comes before it, and nothing is sent, or after it, and
//!    the command is accounted for.
//! 4. **An end.** What the server reported is `finished`. A command that was handed out without
//!    such a report is `outcome_unknown`, whatever the reason. Nothing is ever sent again: another
//!    attempt is another call with another approval, and its card warns about this one until the
//!    person says they checked it ([`Executor::check_runs`]). That approves nothing.
//!
//! The model gets a receipt: the exit code, the duration and the sizes, or that the change was
//! saved. The output goes to the
//! panel only ([`Output`] cannot be serialized), and there is no way here to send it.
use std::sync::MutexGuard;
use std::time::SystemTime;

use zeroize::{Zeroize, Zeroizing};

use super::super::edits::{self, Change};
use super::super::journal::{
    Finish, Journal, Operation, State as Journaled, Unresolved, Work as Asked,
};
use super::*;

/// How long saving a file edit may take once it began.
pub const SAVE_TIME: Duration = Duration::from_secs(30);
/// Kept, besides the command's own timeout, to connect and sign in before it is sent.
pub const RUN_PREPARE: Duration = Duration::from_secs(15);
/// The least time the person has for a card once its account was checked. The call itself must
/// leave [`MIN_DECISION`], so checking takes at most the difference from a call that leaves no
/// more.
pub const RUN_DECISION: Duration = Duration::from_secs(20);
/// The most output kept for the panel of each stream, newest last.
pub const OUTPUT_TAIL: usize = 64 * 1024;

/// What runs commands need: the journal, and the configuration as saved now.
pub struct Commands {
    /// Shared by every runtime of a supervisor: a command outlives the runtime that asked for it.
    pub journal: Arc<Mutex<Journal>>,
    pub authority: Authority,
}

/// The address the server identity is reached at, by the configuration as saved now: the host and
/// the SSH port of the very profile whose identity was just compared, both always said. It is asked
/// for when a card opens, when it is approved and in the step that sends the command, and must be
/// the same each time: a change nobody applied yet counts.
pub type Authority = Box<dyn Fn(&Identity) -> Result<String, Kind> + Send + Sync>;

/// Whether the account a command runs as is root, by its effective user id and not its name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Privilege {
    /// Its effective user id is 0.
    Root,
    /// It is another.
    Account,
    /// The server did not say: it may be root.
    #[default]
    Unknown,
}
impl Privilege {
    /// By what the host read for the command (`server_runs::account`).
    fn of(read: &Value) -> Self {
        match read["euid"].as_u64() {
            Some(0) => Self::Root,
            Some(_) => Self::Account,
            None => Self::Unknown,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Account => "account",
            Self::Unknown => "unknown",
        }
    }
}

/// A secret the person typed. It is never shown, logged or saved.
#[derive(Clone, PartialEq, Eq)]
pub struct Password(Zeroizing<String>);
impl Password {
    pub fn new(text: String) -> Self {
        Self(Zeroizing::new(text))
    }
}
impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password")
    }
}

/// Whether sudo needs a password, as the last attempt found out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Asks {
    #[default]
    NotYet,
    Needed,
    Rejected,
}

/// What an approval is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Work {
    /// The exact command line (M2b).
    Command(String),
    /// The exact change to one file (M2c).
    Edit(Arc<Change>),
}
impl Work {
    pub fn is_edit(&self) -> bool {
        matches!(self, Self::Edit(_))
    }
    pub fn change(&self) -> Option<&Arc<Change>> {
        match self {
            Self::Command(_) => None,
            Self::Edit(change) => Some(change),
        }
    }
    /// What an approval binds of it.
    fn bound(&self) -> Value {
        match self {
            Self::Command(command) => json!({"command": command}),
            Self::Edit(change) => json!({"edit": change.digest()}),
        }
    }
}

/// How work that was not done is answered when no more is known.
fn undone(edit: bool) -> Kind {
    if edit { Kind::NotSaved } else { Kind::NotRun }
}

/// How work whose outcome is not known is answered.
fn doubtful(edit: bool) -> Kind {
    if edit {
        Kind::SaveUnknown
    } else {
        Kind::OutcomeUnknown
    }
}

/// What the person approves: one command, or one change to a file, on one server, once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunCard {
    pub call_id: String,
    /// The operation's id in the journal.
    pub op: String,
    pub session_id: String,
    pub turn_id: String,
    pub work: Work,
    pub reason: String,
    pub administrator: bool,
    pub timeout: Duration,
    pub server: String,
    pub account: String,
    /// The host and SSH port of the server identity it is approved for ([`Authority`]).
    pub address: String,
    /// That server identity.
    pub authenticated: Option<super::super::servers::Identity>,
    /// What the account is without `administrator`, which is root in any case.
    pub privilege: Privilege,
    /// Earlier attempts at the same work here whose outcome is not known. While there are any,
    /// it cannot be approved: the person checks them first, which is a decision of its own.
    pub unresolved: Vec<Unresolved>,
    pub password: Asks,
    /// When it stops accepting an approval. An estimate (design: Deadlines).
    pub expires: Instant,
    /// Covers all of the above but `password` and `expires`, and everything the call is bound to.
    pub digest: String,
}

/// The person's approval of a card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approval {
    pub call_id: String,
    /// The digest of the card as it was shown.
    pub digest: String,
    pub password: Option<Password>,
}

/// What approving did.
#[derive(Debug, PartialEq)]
pub enum Approved {
    /// Run it: [`Executor::finish_run`] must be given its end.
    Run(Box<RunTicket>),
    /// Nothing was approved.
    Done(Handled),
}

/// The right to run one approved command once. It names the approval and holds nothing of what
/// runs: [`Executor::run`] takes the server, the privilege and the timeout from the approved record
/// itself, and only [`RunGate::submit`] gives the command.
#[derive(Clone, Debug)]
pub struct RunTicket {
    call_id: String,
    session_id: String,
    password: Option<Password>,
    /// The server must be ready to take the command by then.
    ready_by: Instant,
    /// Made for this approval alone: it is what the record recognizes the ticket by.
    cancel: Arc<AtomicBool>,
}
impl RunTicket {
    pub fn call_id(&self) -> &str {
        &self.call_id
    }
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}
impl PartialEq for RunTicket {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cancel, &other.cancel)
    }
}

/// The approved work. Made only by the step that sends it, once for each approval.
pub struct Submission(Work);
impl Submission {
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn of_test(command: &str) -> Self {
        Self(Work::Command(command.to_owned()))
    }
    /// The command line, unless a file edit was approved.
    pub fn into_line(mut self) -> Option<String> {
        match &mut self.0 {
            Work::Command(command) => Some(std::mem::take(command)),
            Work::Edit(_) => None,
        }
    }
    /// The change to save, unless a command was approved.
    pub fn into_change(self) -> Option<Arc<Change>> {
        self.0.change().cloned()
    }
}
impl Drop for Submission {
    fn drop(&mut self) {
        if let Work::Command(command) = &mut self.0 {
            command.zeroize();
        }
    }
}
impl fmt::Debug for Submission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Submission")
    }
}

/// What a host calls while it runs a command.
pub trait RunGate: Sync {
    /// The server is ready to take the command: the step that sends it. From the moment this
    /// returns the command, it counts as sent. On an error nothing may be sent.
    fn submit(&self) -> Result<Submission, Kind>;
    /// The server confirmed that it started.
    fn started(&self);
}

/// A command for [`ToolHost::run`]. Only [`Executor::run`] makes one, from the approved record, and
/// nobody can change it.
#[derive(Clone, Copy)]
pub struct Run<'a> {
    identity: &'a Identity,
    edits: Option<&'a Change>,
    administrator: bool,
    root: Option<bool>,
    password: Option<&'a str>,
    timeout: Duration,
    ready_by: Instant,
    cancel: &'a AtomicBool,
    gate: &'a dyn RunGate,
}
impl<'a> Run<'a> {
    pub fn identity(&self) -> &'a Identity {
        self.identity
    }
    /// For a file edit, the file and the version it must still be. A host may look at it before it
    /// asks for the change with [`Self::submit`].
    pub fn edits(&self) -> Option<(&'a str, &'a Version)> {
        self.edits.map(|change| (change.path(), change.base()))
    }
    pub fn administrator(&self) -> bool {
        self.administrator
    }
    /// Whether the card said that it runs as root, through sudo or because the account is root.
    /// `None` if the card said that nobody could tell.
    pub fn root(&self) -> Option<bool> {
        self.root
    }
    pub fn password(&self) -> Option<&'a str> {
        self.password
    }
    /// How long the command may run, or the save may take, once sent.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
    pub fn ready_by(&self) -> Instant {
        self.ready_by
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
    /// See [`RunGate::submit`].
    pub fn submit(&self) -> Result<Submission, Kind> {
        self.gate.submit()
    }
    /// See [`RunGate::started`].
    pub fn started(&self) {
        self.gate.started();
    }
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn of_test(
        identity: &'a Identity,
        (administrator, root): (bool, Option<bool>),
        timeout: Duration,
        cancel: &'a AtomicBool,
        gate: &'a dyn RunGate,
    ) -> Self {
        Self {
            identity,
            edits: None,
            administrator,
            root,
            password: None,
            timeout,
            ready_by: Instant::now() + RUN_PREPARE,
            cancel,
            gate,
        }
    }
    /// The same command, behind `gate`, which may only refuse more.
    pub(crate) fn behind<'b>(&self, gate: &'b dyn RunGate) -> Run<'b>
    where
        'a: 'b,
    {
        Run { gate, ..*self }
    }
}

/// How a run ended, as the host saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunEnd {
    /// It was not sent.
    Refused(Kind),
    /// sudo wants a password, or refused the one it got. It was not sent.
    Password { rejected: bool },
    /// The server reported its end.
    Finished(Finish),
    /// The file has the approved change.
    Applied { duration: Duration },
    /// The edit was handed out, and ended for certain before the file was replaced.
    Unchanged(Kind),
    /// It was sent, and what became of it is not known.
    Unknown(Doubt),
}

/// Why the outcome of a command that was sent is not known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Doubt {
    /// The person, or the runtime, stopped waiting for it.
    Stopped,
    /// It did not end within its timeout.
    TimedOut,
    /// The connection ended, or the server ended the helper, before an end was reported.
    NoReport,
    /// What the server said about its end does not agree. For an edit: the server replaced the
    /// file, which was something else right after.
    Conflicting,
    /// An edit's file has the approved content, and not the mode, owner and group it had. It is no
    /// success, and the person checks it like any other end that is not one.
    AccessDiffers,
}

/// What a command printed, for the panel. It is not serializable, and its text shows in no log.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Output {
    stdout: Tail,
    stderr: Tail,
}
#[derive(Clone, Default, PartialEq, Eq)]
struct Tail {
    kept: Vec<u8>,
    total: u64,
    /// Whether what is kept begins in the middle of what was printed.
    cut: bool,
}
impl Tail {
    fn push(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        self.kept.extend_from_slice(bytes);
        let excess = self.kept.len().saturating_sub(OUTPUT_TAIL);
        self.kept.drain(..excess);
        self.cut |= excess > 0;
    }
}
impl Output {
    pub fn stdout(&mut self, bytes: &[u8]) {
        self.stdout.push(bytes);
    }
    pub fn stderr(&mut self, bytes: &[u8]) {
        self.stderr.push(bytes);
    }
    /// The bytes each stream had, kept or not.
    pub fn sizes(&self) -> (u64, u64) {
        (self.stdout.total, self.stderr.total)
    }
    /// The end of each stream, as text.
    pub fn text(&self) -> (String, String) {
        let text = |tail: &Tail| String::from_utf8_lossy(&tail.kept).into_owned();
        (text(&self.stdout), text(&self.stderr))
    }
    /// Takes `secret` out of what is kept, also the end of one whose start was not kept, unless
    /// that is only a few characters.
    pub fn redact(&mut self, secret: &str) {
        let secret = secret.as_bytes();
        if secret.is_empty() {
            return;
        }
        for tail in [&mut self.stdout, &mut self.stderr] {
            let mut clean = Vec::with_capacity(tail.kept.len());
            let mut rest = tail.kept.as_slice();
            let ends = (1..secret.len().saturating_sub(3)).map(|from| &secret[from..]);
            if let Some(end) = ends
                .into_iter()
                .find(|end| tail.cut && rest.starts_with(end))
            {
                clean.extend_from_slice(b"[redacted]");
                rest = &rest[end.len()..];
            }
            while let Some(at) = rest.windows(secret.len()).position(|part| part == secret) {
                clean.extend_from_slice(&rest[..at]);
                clean.extend_from_slice(b"[redacted]");
                rest = &rest[at + secret.len()..];
            }
            clean.extend_from_slice(rest);
            tail.kept.zeroize();
            tail.kept = clean;
        }
    }
}
impl fmt::Debug for Output {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (stdout, stderr) = self.sizes();
        write!(f, "Output({stdout} + {stderr} bytes)")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// A card asks for it, or asks again.
    Prepared,
    /// Approved, and not sent.
    Approved,
    /// Handed out by [`RunGate::submit`]: it may have run.
    Sent,
    /// Journaled as ended.
    Ended,
}

/// A command call's part of its record.
pub(super) struct RunRecord {
    op: String,
    effect: String,
    phase: Phase,
    card: RunCard,
    /// The wall clock when the call was received: it goes on while the computer sleeps, and
    /// [`Instant`] may not.
    wall: SystemTime,
    cancel: Arc<AtomicBool>,
}

impl RunRecord {
    fn unsent(&self) -> bool {
        matches!(self.phase, Phase::Prepared | Phase::Approved)
    }
}

/// Whether the server is still the one `card` was opened for.
fn still_there(commands: &Commands, identity: &Identity, card: &RunCard) -> Result<(), Kind> {
    let now = (commands.authority)(identity)?;
    (now == card.address)
        .then_some(())
        .ok_or(Kind::IdentityChanged)
}

fn epoch(wall: SystemTime) -> u64 {
    wall.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn seconds_now() -> u64 {
    epoch(SystemTime::now())
}

/// Whether the computer slept, or its clock jumped, between two moments: the time the runtime
/// counted is then not known (design: Deadlines).
fn suspended(from: (Instant, SystemTime), to: (Instant, SystemTime)) -> bool {
    let counted = to.0.saturating_duration_since(from.0);
    let passed = to.1.duration_since(from.1).unwrap_or_default();
    passed > counted + TRANSPORT_ALLOWANCE
}

/// What the work would do: the same for every attempt at it on this server and account, and for a
/// command with the same privilege.
fn effect(identity: &Identity, administrator: bool, work: &Work) -> String {
    let server = identity
        .authenticated
        .as_ref()
        .map(|server| server.as_str());
    let privilege = if administrator { "root" } else { "account" };
    let (operation, privilege, exactly) = match work {
        Work::Command(command) => ("command", privilege, json!(command)),
        // The same file gets the same content, whoever saves it: an attempt as the account warns
        // about one as root, and the other way around.
        Work::Edit(change) => ("edit", "any", change.effect()),
    };
    digest(&canonical(&json!([
        "arcnix.effect.v1",
        server,
        identity.account,
        privilege,
        operation,
        exactly
    ])))
}

fn occurrence_digest(call: &Call) -> String {
    digest(&canonical(&json!([
        "arcnix.occurrence.v1",
        call.session_id,
        call.turn_id,
        call.tool_call_id,
        call.args_digest
    ])))
}

/// The digest an approval names: everything the command is bound to.
fn approval_digest(call: &Call, binding: &Binding, op: &str, card: &RunCard) -> String {
    let registration = binding.registration.map(|r| (r.generation, r.version));
    let unresolved: Vec<&str> = card.unresolved.iter().map(|u| u.op.as_str()).collect();
    digest(&canonical(&json!({
        "v": "arcnix.approval.v1",
        "op": op,
        "tool": call.name,
        "call": [call.call_id, call.session_id, call.turn_id, call.tool_call_id, call.args_digest],
        "work": card.work.bound(),
        "administrator": card.administrator,
        "timeout_secs": card.timeout.as_secs(),
        "server": binding.server,
        "address": card.address,
        "account": binding.account,
        "privilege": card.privilege.as_str(),
        "identity": binding.authenticated.as_ref().map(|identity| identity.as_str()),
        "ssh_generation": binding.ssh_generation,
        "generation": binding.generation,
        "registration": registration,
        "revision": binding.revision,
        "recipient": binding.recipient,
        "unresolved": unresolved,
    })))
}

/// What the model gets for a finished command. It names no output, and none is sent with it.
fn receipt(finish: &Finish) -> Value {
    json!({
        "status": "finished",
        "exit_code": finish.exit_code,
        "duration_ms": finish.duration_ms,
        "stdout_bytes": finish.stdout_bytes,
        "stderr_bytes": finish.stderr_bytes,
        "output_complete": finish.complete,
        "output": "Kept in Arcnix. The person can see it; you cannot.",
    })
}

/// What the model gets for a saved edit: nothing of the file.
fn saved_receipt() -> Value {
    json!({
        "status": "saved",
        "note": "The file has exactly the change the person approved. Its version changed: read \
                 it again before another edit.",
    })
}

/// What a call already in the journal is answered.
fn journaled(state: Journaled, edit: bool) -> Result<Value, Kind> {
    match state {
        Journaled::Finished(finish) => Ok(receipt(&finish)),
        Journaled::Applied => Ok(saved_receipt()),
        Journaled::Unchanged => Err(Kind::NotSaved),
        Journaled::Dispatching | Journaled::Started | Journaled::Unknown | Journaled::Checked => {
            Err(doubtful(edit))
        }
        Journaled::Prepared | Journaled::Approved | Journaled::Cancelled => Err(Kind::Cancelled),
    }
}

/// The change an edit's call asks for, made from what was just read for it. `None` for a command.
/// It takes a while for a long file, so it is made before the executor's lock is taken.
pub(super) fn change(args: &Args, read: &Result<Value, Kind>) -> Option<Result<Change, Kind>> {
    let Args::Edit {
        path,
        version,
        edits,
        ..
    } = args
    else {
        return None;
    };
    Some(read.as_ref().map_err(|kind| *kind).and_then(|read| {
        let text = read["text"].as_str().ok_or(Kind::Failed)?.to_owned();
        let now: Version =
            serde_json::from_value(read["version"].clone()).map_err(|_| Kind::Failed)?;
        edits::plan(path, version, edits, text, &now)
    }))
}

fn journal(commands: &Commands) -> MutexGuard<'_, Journal> {
    commands
        .journal
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// When a command must be ready to be sent, so that it can run its whole timeout and be reported
/// within the call's window.
fn ready_by(received: Instant, call: &Call, timeout: Duration) -> Option<Instant> {
    deadline(received, call.timeout).checked_sub(timeout)
}

impl<H: ToolHost, S: ResultSink> Executor<H, S> {
    /// The person checked what became of earlier commands whose outcome is unknown. It approves
    /// nothing. Returns whether each is recorded as checked; [`Self::refresh_runs`] then gives the
    /// cards that warned about them.
    pub fn check_runs(&self, ops: &[String]) -> bool {
        let _guard = self.lock();
        let Some(commands) = self.commands.get() else {
            return false;
        };
        let mut journal = journal(commands);
        let mut all = true;
        for op in ops {
            all &= journal.state(op) == Some(Journaled::Checked)
                || journal.checked(op, seconds_now()).is_ok();
        }
        all
    }

    /// Looks again for earlier attempts at each command that waits for an approval, and returns the
    /// cards that changed. An approval of the card as it was no longer counts.
    pub fn refresh_runs(&self) -> Vec<RunCard> {
        let mut inner = self.lock();
        let Some(commands) = self.commands.get() else {
            return Vec::new();
        };
        let journal = journal(commands);
        let mut changed = Vec::new();
        for record in inner.records.values_mut() {
            let asking = record.state == State::Asking;
            let Some(run) = record.run.as_mut().filter(|_| asking) else {
                continue;
            };
            let earlier = journal.unresolved(&run.effect, &run.op, seconds_now());
            if run.phase == Phase::Prepared && earlier != run.card.unresolved {
                run.card.unresolved = earlier;
                run.card.digest =
                    approval_digest(&record.call, &record.binding, &run.op, &run.card);
                changed.push(run.card.clone());
            }
        }
        changed
    }

    /// Lets this executor run approved commands. Without it, every one is refused.
    pub fn enable_commands(&self, commands: Commands) {
        let _ = self.commands.set(commands);
    }

    /// What must hold before a command is asked about, checked before its account is read and again
    /// before its card opens: where its server is reached, and when its card would expire, with at
    /// least `decision` left from `now`. Otherwise the call's answer.
    fn may_ask(
        &self,
        inner: &Inner,
        call: &Call,
        identity: &Identity,
        timeout_secs: u64,
        (now, decision): (Instant, Duration),
    ) -> Result<(&Commands, String, Instant), Result<Value, Kind>> {
        let commands = self.commands.get().ok_or(Err(Kind::NotPermitted))?;
        if !identity.connected() {
            return Err(Err(Kind::NotConnected));
        }
        let address = (commands.authority)(identity).map_err(Err)?;
        let received = inner.records[&call.call_id].received;
        let expires = ready_by(received, call, Duration::from_secs(timeout_secs))
            .and_then(|ready| ready.checked_sub(RUN_PREPARE))
            .filter(|expires| *expires >= now + decision)
            .ok_or(Err(Kind::InsufficientTime))?;
        // The same call before a restart: it is answered with what became of it.
        if let Some(state) = journal(commands).occurrence(&occurrence_digest(call)) {
            return Err(journaled(
                state,
                call.name == super::super::servers::EDIT_TOOL,
            ));
        }
        Ok((commands, address, expires))
    }

    /// A checked and bound call of the command tool: until when its account may be read, and what
    /// the call is answered after that. Otherwise its answer now.
    pub(super) fn check_account_by(
        &self,
        inner: &Inner,
        call: &Call,
        identity: &Identity,
        args: &Args,
        now: Instant,
    ) -> Result<(Instant, Kind), Result<Value, Kind>> {
        let timeout_secs = match args {
            Args::Run { timeout_secs, .. } => *timeout_secs,
            Args::Edit { .. } => SAVE_TIME.as_secs(),
            _ => return Err(Err(Kind::InvalidArgs)),
        };
        let time = (now, MIN_DECISION);
        let (.., expires) = self.may_ask(inner, call, identity, timeout_secs, time)?;
        let limit = inner.records[&call.call_id].received + READ_METADATA;
        let floor = expires.checked_sub(RUN_DECISION).unwrap_or(now);
        Ok(if floor <= limit {
            (floor, Kind::InsufficientTime)
        } else {
            (limit, Kind::Timeout)
        })
    }

    /// The account of a command was read, or could not be: its card opens either way, and says
    /// which. Nothing opens for a connection that ended or runs no commands at all. For an edit,
    /// `change` is what it would do to the file as just read; without one, no card opens.
    pub(super) fn account_checked(
        &self,
        inner: &mut Inner,
        call: &Call,
        ticket: &ReadTicket,
        (read, change): (Result<Value, Kind>, Option<Result<Change, Kind>>),
        registered: bool,
        now: Instant,
    ) -> Handled {
        let reading = inner.records[&call.call_id].read.as_ref();
        let reading = reading.expect("still read");
        if now >= reading.deadline {
            let late = reading.late;
            return self.answer(inner, &call.call_id, Err(late));
        }
        if let Err(kind) = inner.revalidate(&call.call_id, now) {
            return self.settle(inner, &call.call_id, kind);
        }
        let privilege = match read {
            Ok(_) if !registered => {
                return self.answer(inner, &call.call_id, Err(Kind::NotConnected));
            }
            Ok(read) => Privilege::of(&read),
            Err(kind @ (Kind::NoShell | Kind::NoAdministrator | Kind::NotPermitted)) => {
                return self.answer(inner, &call.call_id, Err(kind));
            }
            Err(_) => Privilege::Unknown,
        };
        let change = match change.transpose() {
            Ok(change) => change,
            Err(kind) => return self.answer(inner, &call.call_id, Err(kind)),
        };
        self.prepare_run(inner, call, ticket, (privilege, change), now)
    }

    /// Journals the work and opens its card.
    fn prepare_run(
        &self,
        inner: &mut Inner,
        call: &Call,
        ticket: &ReadTicket,
        (privilege, change): (Privilege, Option<Change>),
        now: Instant,
    ) -> Handled {
        let identity = &ticket.identity;
        let (work, reason, administrator, timeout_secs) = match (ticket.args.clone(), change) {
            (
                Args::Run {
                    command,
                    reason,
                    administrator,
                    timeout_secs,
                },
                None,
            ) => (Work::Command(command), reason, administrator, timeout_secs),
            (
                Args::Edit {
                    reason,
                    administrator,
                    ..
                },
                Some(change),
            ) => {
                let work = Work::Edit(Arc::new(change));
                (work, reason, administrator, SAVE_TIME.as_secs())
            }
            _ => return self.answer(inner, &call.call_id, Err(Kind::InvalidArgs)),
        };
        let time = (now, RUN_DECISION);
        let (commands, address, expires) =
            match self.may_ask(inner, call, identity, timeout_secs, time) {
                Ok(holds) => holds,
                Err(answer) => return self.answer(inner, &call.call_id, answer),
            };
        let received = inner.records[&call.call_id].received;
        let timeout = Duration::from_secs(timeout_secs);
        let effect = effect(identity, administrator, &work);
        let occurrence = occurrence_digest(call);
        let mut journal = journal(commands);
        let wall = SystemTime::now();
        let operation = Operation {
            occurrence,
            effect: effect.clone(),
            server: identity
                .authenticated
                .as_ref()
                .map(|server| server.as_str().to_owned())
                .unwrap_or_default(),
            administrator,
            timeout_secs,
            work: Some(match work {
                Work::Command(_) => Asked::Command,
                Work::Edit(_) => Asked::Edit,
            }),
            privilege: Some(privilege),
        };
        let Ok(op) = journal.prepared(operation, epoch(wall)) else {
            drop(journal);
            return self.answer(inner, &call.call_id, Err(undone(work.is_edit())));
        };
        let unresolved = journal.unresolved(&effect, &op, epoch(wall));
        drop(journal);
        let record = inner
            .records
            .get_mut(&call.call_id)
            .expect("the record was just made");
        let mut card = RunCard {
            call_id: call.call_id.clone(),
            op: op.clone(),
            session_id: call.session_id.clone(),
            turn_id: call.turn_id.clone(),
            work,
            reason,
            administrator,
            timeout,
            server: record.binding.server.clone(),
            account: record.binding.account.clone(),
            address,
            authenticated: record.binding.authenticated.clone(),
            privilege,
            unresolved,
            password: Asks::NotYet,
            expires,
            digest: String::new(),
        };
        card.digest = approval_digest(call, &record.binding, &op, &card);
        let waited = now.saturating_duration_since(received);
        record.run = Some(RunRecord {
            op,
            effect,
            phase: Phase::Prepared,
            card: card.clone(),
            wall: wall.checked_sub(waited).unwrap_or(wall),
            cancel: Arc::new(AtomicBool::new(false)),
        });
        record.state = State::Asking;
        Handled::AskingRun(Box::new(card))
    }

    /// The person approved a card. The approval holds for exactly what the card showed; if that is
    /// not what would run now, or an earlier attempt it did not list turned up, the card is shown
    /// again and nothing is approved. Only the panel calls this: nothing the runtime sends can.
    pub fn approve_run(&self, approval: Approval, now: Instant) -> Approved {
        let mut guard = self.lock();
        let inner = &mut *guard;
        let call_id = approval.call_id.as_str();
        let pending = inner.records.get(call_id).is_some_and(|record| {
            record.state == State::Asking
                && record
                    .run
                    .as_ref()
                    .is_some_and(|run| run.phase == Phase::Prepared)
        });
        let Some(commands) = self.commands.get().filter(|_| pending) else {
            return Approved::Done(Handled::Silent(Silent::NotPending));
        };
        if let Err(kind) = inner.revalidate(call_id, now) {
            return Approved::Done(self.settle(inner, call_id, kind));
        }
        let record = inner.records.get_mut(call_id).expect("it is pending");
        let run = record.run.as_mut().expect("it is a command");
        if let Err(kind) = still_there(commands, &record.binding.identity(), &run.card) {
            return Approved::Done(self.answer(inner, call_id, Err(kind)));
        }
        let mut journal = journal(commands);
        let earlier = journal.unresolved(&run.effect, &run.op, seconds_now());
        run.card.unresolved = earlier;
        run.card.digest = approval_digest(&record.call, &record.binding, &run.op, &run.card);
        if approval.digest != run.card.digest || !run.card.unresolved.is_empty() {
            return Approved::Done(Handled::AskingRun(Box::new(run.card.clone())));
        }
        if journal
            .approved(&run.op, &run.card.digest, seconds_now())
            .is_err()
        {
            drop(journal);
            let kind = undone(run.card.work.is_edit());
            return Approved::Done(self.answer(inner, call_id, Err(kind)));
        }
        run.phase = Phase::Approved;
        run.cancel = Arc::new(AtomicBool::new(false));
        record.state = State::Approved;
        let ready_by = ready_by(record.received, &record.call, run.card.timeout)
            .expect("checked when its card opened")
            .min(now + RUN_PREPARE);
        Approved::Run(Box::new(RunTicket {
            call_id: call_id.to_owned(),
            session_id: record.call.session_id.clone(),
            password: approval.password,
            ready_by,
            cancel: Arc::clone(&run.cancel),
        }))
    }

    /// The step that sends a command (see the module). At most one call for each approval gets it.
    fn submit(&self, ticket: &RunTicket, now: (Instant, SystemTime)) -> Result<Submission, Kind> {
        let mut guard = self.lock();
        let inner = &mut *guard;
        let commands = self.commands.get().ok_or(Kind::NotPermitted)?;
        let record = inner
            .records
            .get(&ticket.call_id)
            .ok_or(Kind::NotApproved)?;
        let run = record.run.as_ref().ok_or(Kind::NotApproved)?;
        if !Arc::ptr_eq(&run.cancel, &ticket.cancel) {
            return Err(Kind::NotApproved);
        }
        if record.state != State::Approved || run.phase != Phase::Approved {
            return Err(match record.state {
                State::Cancelled => Kind::Cancelled,
                _ => Kind::NotApproved,
            });
        }
        let checked = (|| {
            if ticket.cancel.load(Ordering::Acquire) {
                return Err(Kind::Cancelled);
            }
            inner
                .revalidate(&ticket.call_id, now.0)
                .map_err(|failed| match failed {
                    Revalidation::Connection => Kind::StaleRegistration,
                    Revalidation::Kind(kind) => kind,
                })?;
            still_there(commands, &record.binding.identity(), &run.card)?;
            let ready = ready_by(record.received, &record.call, run.card.timeout);
            if ready.is_none_or(|ready| now.0 > ready)
                || suspended((record.received, run.wall), now)
            {
                return Err(Kind::InsufficientTime);
            }
            // What runs is what was approved: the digest is made again from the record.
            let mut journal = journal(commands);
            let earlier = journal.unresolved(&run.effect, &run.op, seconds_now());
            let mut card = run.card.clone();
            card.unresolved = earlier;
            if args_digest(&record.call.args) != record.call.args_digest
                || approval_digest(&record.call, &record.binding, &run.op, &card) != run.card.digest
            {
                return Err(Kind::NotApproved);
            }
            journal
                .dispatching(&run.op, seconds_now())
                .map_err(|_| undone(run.card.work.is_edit()))
        })();
        if let Err(kind) = checked {
            // Used up: the host's end answers it, and nothing may ask for this command again.
            ticket.cancel.store(true, Ordering::Release);
            return Err(kind);
        }
        let record = inner
            .records
            .get_mut(&ticket.call_id)
            .expect("it was checked");
        record.state = State::Running;
        let run = record.run.as_mut().expect("it was checked");
        run.phase = Phase::Sent;
        Ok(Submission(run.card.work.clone()))
    }

    fn run_started(&self, ticket: &RunTicket) {
        let inner = self.lock();
        let run = inner
            .records
            .get(&ticket.call_id)
            .and_then(|record| record.run.as_ref())
            .filter(|run| run.phase == Phase::Sent && Arc::ptr_eq(&run.cancel, &ticket.cancel));
        if let Some((run, commands)) = run.zip(self.commands.get()) {
            // Failing changes nothing: `dispatching` already says it may have run.
            let _ = journal(commands).started(&run.op, seconds_now());
        }
    }

    /// What the ticket's approval covers, from the record as it is now: the server, and the card
    /// with the work, the privilege and the timeout. `None` unless the record still is what the
    /// person approved.
    fn approved_run(&self, ticket: &RunTicket) -> Option<(Identity, RunCard)> {
        let inner = self.lock();
        let record = inner.records.get(&ticket.call_id)?;
        let run = record.run.as_ref()?;
        let holds = record.state == State::Approved
            && run.phase == Phase::Approved
            && Arc::ptr_eq(&run.cancel, &ticket.cancel)
            && approval_digest(&record.call, &record.binding, &run.op, &run.card)
                == run.card.digest;
        holds.then(|| (record.binding.identity(), run.card.clone()))
    }

    /// Runs an approved command to its end on this thread, and answers its call. `sent` is called
    /// once if the command is sent.
    pub fn run(&self, ticket: &RunTicket, sent: &(dyn Fn() + Sync)) -> (Handled, RunEnd, Output) {
        struct Gate<'a, H, S>(&'a Executor<H, S>, &'a RunTicket, &'a (dyn Fn() + Sync));
        impl<H: ToolHost, S: ResultSink> RunGate for Gate<'_, H, S> {
            fn submit(&self) -> Result<Submission, Kind> {
                let now = (Instant::now(), SystemTime::now());
                let command = self.0.submit(self.1, now)?;
                (self.2)();
                Ok(command)
            }
            fn started(&self) {
                self.0.run_started(self.1);
            }
        }
        let Some((identity, card)) = self.approved_run(ticket) else {
            let end = RunEnd::Refused(Kind::NotApproved);
            let (handled, end) = self.finish_run(ticket, end, Instant::now());
            return (handled, end, Output::default());
        };
        let run = Run {
            identity: &identity,
            edits: card.work.change().map(Arc::as_ref),
            administrator: card.administrator,
            root: match card.privilege {
                _ if card.administrator => Some(true),
                Privilege::Root => Some(true),
                Privilege::Account => Some(false),
                Privilege::Unknown => None,
            },
            password: ticket.password.as_ref().map(|password| password.0.as_str()),
            timeout: card.timeout,
            ready_by: ticket.ready_by,
            cancel: &ticket.cancel,
            gate: &Gate(self, ticket, sent),
        };
        // A host that panicked reported no end: what was sent decides what it means.
        let (end, output) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.host.run(&run)))
                .unwrap_or((RunEnd::Refused(Kind::NotRun), Output::default()));
        let (handled, end) = self.finish_run(ticket, end, Instant::now());
        (handled, end, output)
    }

    /// The end of a run. Whether the command was sent is this executor's own knowledge, never the
    /// host's: one that was sent is `finished` only with the server's report and otherwise unknown,
    /// and one that was not sent was not run, whatever the host says. An edit that was handed out
    /// is saved or not changed only when the host says which. Returns the end that holds.
    pub fn finish_run(&self, ticket: &RunTicket, end: RunEnd, now: Instant) -> (Handled, RunEnd) {
        let mut guard = self.lock();
        let inner = &mut *guard;
        let late = (Handled::Silent(Silent::Late), RunEnd::Refused(Kind::NotRun));
        let call_id = ticket.call_id.as_str();
        let Some((record, commands)) = inner.records.get_mut(call_id).zip(self.commands.get())
        else {
            return late;
        };
        let state = record.state.clone();
        let Some(run) = record
            .run
            .as_mut()
            .filter(|run| Arc::ptr_eq(&run.cancel, &ticket.cancel))
        else {
            return late;
        };
        let edit = run.card.work.is_edit();
        match run.phase {
            Phase::Sent => {
                run.phase = Phase::Ended;
                let end = match end {
                    RunEnd::Finished(_) if !edit => end,
                    RunEnd::Applied { .. } | RunEnd::Unchanged(_) if edit => end,
                    RunEnd::Unknown(_) => end,
                    _ => RunEnd::Unknown(Doubt::NoReport),
                };
                let op = run.op.clone();
                {
                    // Failing leaves `dispatching`, which is read as unknown: the answer below is
                    // still what happened.
                    let mut journal = journal(commands);
                    let _ = match end {
                        RunEnd::Finished(finish) => journal.finished(&op, finish, seconds_now()),
                        RunEnd::Applied { .. } => journal.applied(&op, seconds_now()),
                        RunEnd::Unchanged(_) => journal.unchanged(&op, seconds_now()),
                        _ => journal.unknown(&op, seconds_now()),
                    };
                }
                let outcome = match &end {
                    RunEnd::Finished(finish) => Ok(receipt(finish)),
                    RunEnd::Applied { .. } => Ok(saved_receipt()),
                    RunEnd::Unchanged(kind) => Err(*kind),
                    RunEnd::Unknown(Doubt::AccessDiffers) if edit => Err(Kind::AccessDiffers),
                    _ => Err(doubtful(edit)),
                };
                let handled = match state {
                    State::Running => self.answer_run(inner, call_id, outcome),
                    State::Cancelled => Handled::Silent(Silent::Cancelled),
                    _ => Handled::Silent(Silent::StaleConnection),
                };
                (handled, end)
            }
            Phase::Approved => {
                if let RunEnd::Password { rejected } = end
                    && run.card.administrator
                    && state == State::Approved
                    && now <= run.card.expires
                {
                    // Nothing was sent: the same card asks again, with the password.
                    run.phase = Phase::Prepared;
                    run.cancel.store(true, Ordering::Release);
                    run.card.password = if rejected {
                        Asks::Rejected
                    } else {
                        Asks::Needed
                    };
                    let card = run.card.clone();
                    record.state = State::Asking;
                    if let Err(kind) = inner.revalidate(call_id, now) {
                        return (self.settle(inner, call_id, kind), end);
                    }
                    return (Handled::AskingRun(Box::new(card)), end);
                }
                let kind = match end {
                    // A host that gave up says no more than that nothing ran.
                    RunEnd::Refused(Kind::NotRun) => undone(edit),
                    RunEnd::Refused(kind) => kind,
                    RunEnd::Password { .. } if run.card.administrator => Kind::SudoUnavailable,
                    _ => undone(edit),
                };
                let handled = self.answer(inner, call_id, Err(kind));
                (handled, RunEnd::Refused(kind))
            }
            Phase::Prepared | Phase::Ended => late,
        }
    }

    /// Why a command's card closed without an approval, for the panel.
    pub fn run_refusal(&self, call_id: &str) -> Kind {
        match self.lock().records.get(call_id).map(|record| &record.state) {
            Some(State::Answered {
                kind: Some(kind), ..
            }) => *kind,
            _ => Kind::Cancelled,
        }
    }

    /// Whether the command's card still waits for the person.
    pub fn asks_run(&self, call_id: &str) -> bool {
        let inner = self.lock();
        let record = inner.records.get(call_id);
        record.is_some_and(|record| record.run.is_some() && record.state == State::Asking)
    }

    /// Asks a command that is running, or about to, to stop. One that was sent may go on on the
    /// server: its outcome is then unknown. Returns whether there was one.
    pub fn stop_run(&self, call_id: &str) -> bool {
        let mut guard = self.lock();
        let inner = &mut *guard;
        let Some(record) = inner.records.get(call_id) else {
            return false;
        };
        match record.state {
            State::Approved => {
                self.answer(inner, call_id, Err(Kind::Cancelled));
                true
            }
            State::Running => {
                if let Some(run) = &record.run {
                    run.cancel.store(true, Ordering::Release);
                }
                true
            }
            _ => false,
        }
    }

    /// Ends the command cards and approvals of a turn that ended. A command already sent goes on
    /// and is journaled. Returns their call ids.
    pub(super) fn end_turn_runs(&self, session_id: &str, turn_id: &str) -> Vec<String> {
        self.void(&mut self.lock(), |record| {
            record.run.is_some()
                && record.call.session_id == session_id
                && record.call.turn_id == turn_id
        })
    }

    /// Records that a command which was not sent never will be. Called wherever a call ends.
    pub(super) fn end_unsent(&self, record: &mut Record) {
        let Some((run, commands)) = record.run.as_mut().zip(self.commands.get()) else {
            return;
        };
        if run.unsent() {
            run.phase = Phase::Ended;
            run.cancel.store(true, Ordering::Release);
            // Failing leaves `prepared` or `approved`, which is read as cancelled.
            let _ = journal(commands).cancelled(&run.op, seconds_now());
        }
    }

    /// What a repeated delivery of a command call is answered: what became of it, never a new run.
    pub(super) fn replay_run(&self, record: &Record) -> Option<Result<Value, Kind>> {
        let run = record.run.as_ref()?;
        let state = self
            .commands
            .get()
            .and_then(|commands| journal(commands).state(&run.op));
        let edit = run.card.work.is_edit();
        Some(match (state, &record.state) {
            (
                None | Some(Journaled::Cancelled | Journaled::Unchanged),
                State::Answered {
                    kind: Some(kind), ..
                },
            ) => Err(*kind),
            // The journal knows it as unknown. This process knows more.
            (
                Some(Journaled::Unknown | Journaled::Checked),
                State::Answered {
                    kind: Some(Kind::AccessDiffers),
                    ..
                },
            ) => Err(Kind::AccessDiffers),
            (Some(state), _) => journaled(state, edit),
            (None, _) => Err(undone(edit)),
        })
    }

    /// Answers a command that was sent. The turn's limits do not apply: what happened is told.
    fn answer_run(
        &self,
        inner: &mut Inner,
        call_id: &str,
        outcome: Result<Value, Kind>,
    ) -> Handled {
        let record = inner.records.get_mut(call_id).expect("it was running");
        let kind = outcome.as_ref().err().copied();
        let handled = self.write(
            record.binding.generation,
            &record.call.session_id,
            call_id,
            outcome,
        );
        record.state = State::Answered {
            kind,
            delivered: !matches!(handled, Handled::Undelivered(_)),
        };
        handled
    }
}

impl Record {
    /// Tells a command that was sent to stop, as far as this side can.
    pub(super) fn stop_run(&self) {
        if let Some(run) = &self.run {
            run.cancel.store(true, Ordering::Release);
        }
    }

    /// When a command's card stops accepting an approval.
    pub(super) fn run_expires(&self) -> Option<Instant> {
        self.run.as_ref().map(|run| run.card.expires)
    }
}

#[cfg(test)]
#[path = "runs_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "edits_tests.rs"]
mod edits_tests;
