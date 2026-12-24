//! The copilot's server reader (Slice 6, owner decision D1): a lazy, dedicated SSH session per
//! reader link, opened through an opener that the connection layer bound to one authenticated
//! server identity and generation.
//!
//! - **Openers.** When a server connection authenticates, the connection layer makes an
//!   [`SshOpener`] from what it authenticated with: the profile, the pinned host key and the
//!   secret. The opener is opaque: the copilot can open sessions with it, never read its secret,
//!   and it never prompts. It serves only reads of its own server, account, SSH generation and
//!   authenticated identity (host, port, account and host key), and is forgotten when that
//!   connection ends.
//! - **One session per link.** The reader pool names a [`Link`] per server, account and generation,
//!   never reused once closed. A link's session is opened on its first read, never for a read
//!   already told to stop, and dropped if its read was told to stop while it opened.
//! - **Redaction stays with the connection.** Each registration has a number of its own. A read
//!   notes the number of the one that served it, and its result is redacted with that
//!   registration's secrets only while it is still the server's: once it is forgotten or replaced,
//!   [`ToolHost::known_secrets`] has nothing for it, and the result is not sent.
//! - **Closing does not wait.** Closing a link shuts its connection down from the closing thread
//!   ([`Interrupter`]); a read blocked on it fails on its own thread, at once on Unix and by the
//!   session's timeout on Windows. Nobody waits for it meanwhile.
//!
//! Each tool's read through a session is [`Connect::read`], which [`super::server_tools`] does for
//! [`SshOpener`]. Until the tools' readers and their safety checks are complete, the desktop
//! neither makes openers nor uses this host: real server reads stay off.
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;
use zeroize::Zeroizing;

use super::args::Needs;
use super::edits::Change;
use super::executor::{
    Fetch, Identity, Kind, Link, Output, Run, RunCard, RunEnd, RunGate, Submission, ToolHost,
};
use crate::config::model::ServerProfile;
use crate::connection::remote::{Interrupter, PendingConnection, RemoteSession};
use crate::files::text_files::Version;

/// A read's error when the server's SSH connection runs no commands. The executor answers it as
/// [`super::executor::Kind::NoShell`]: the model is told not to try again, and the person why.
pub const NO_SHELL: &str = "This SSH connection runs no commands.";

/// A read's error when the server's SSH connection offers no file access (SFTP), answered as
/// [`super::executor::Kind::NoFiles`].
pub const NO_FILES: &str = "This SSH connection offers no file access.";

/// What a registration's connection was found not to offer, asked only when a tool first needs
/// it. Each holds for that registration only: a reconnect asks again, and a lost or slow
/// connection is never taken for it.
#[derive(Clone, Copy, Debug, Default)]
struct Missing {
    commands: bool,
    files: bool,
}

impl Missing {
    /// The error a read needing `needs` gets at once, if its registration lacks it.
    fn refusal(self, needs: Needs) -> Option<&'static str> {
        match needs {
            Needs::Commands if self.commands => Some(NO_SHELL),
            Needs::Files if self.files => Some(NO_FILES),
            _ => None,
        }
    }

    /// Notes what a read's error says the connection lacks.
    fn note(&mut self, error: &str) {
        if error == NO_SHELL {
            self.commands = true;
        } else if error == NO_FILES {
            self.files = true;
        }
    }
}

/// Shuts one reader session's connection down from any thread, without waiting for it.
pub type Interrupt = Box<dyn Fn() + Send + Sync>;

/// Opens reader sessions for one authenticated server connection, and reads through them.
pub trait Connect: Send + Sync + 'static {
    type Session: Send + 'static;
    /// The server, account and SSH generation it was authenticated for.
    fn identity(&self) -> Identity;
    /// A new session, and what shuts its connection down from another thread.
    fn open(&self) -> Result<(Self::Session, Interrupt)>;
    /// One tool's read through `session`, taking at most `read.limit` bytes from the server.
    fn read(&self, session: &mut Self::Session, read: &Fetch<'_>) -> Result<Value, String>;
    /// Secrets the server's output must never carry to the model: what it authenticated with.
    fn secrets(&self) -> Vec<String>;

    /// See [`ToolHost::asks_again`]. A server needs no question.
    fn asks_again(&self) -> bool {
        false
    }
    /// See [`ToolHost::still_there`].
    fn still_there(&self) -> bool {
        true
    }
    /// The version now of the file a card's change is for, read through `session`.
    fn inspect(&self, _session: &mut Self::Session, _change: &Change) -> Result<Version, Kind> {
        Err(Kind::NotConnected)
    }
    /// Runs one approved command, or saves one approved edit, through `session`, opened for it
    /// alone.
    fn run(&self, _session: &mut Self::Session, _run: &Run<'_>) -> (RunEnd, Output) {
        (RunEnd::Refused(Kind::NotRun), Output::default())
    }
    /// Whether `session` still answers, asked only after one of its reads failed: one that does
    /// not is dropped, so the link's next read opens a new one.
    fn alive(&self, session: &mut Self::Session) -> bool;
}

/// What a server connection authenticated with, for the copilot's own sessions to the same
/// server. Made only by the connection layer; its secret never leaves it.
pub struct SshOpener {
    profile: ServerProfile,
    fingerprint: String,
    secret: Zeroizing<String>,
    generation: u64,
}

impl SshOpener {
    /// For the connection of `profile` at SSH `generation`, which authenticated with `secret`
    /// against the trusted host key `fingerprint`.
    pub fn new(profile: &ServerProfile, fingerprint: &str, secret: &str, generation: u64) -> Self {
        Self {
            profile: profile.clone(),
            fingerprint: fingerprint.to_owned(),
            secret: Zeroizing::new(secret.to_owned()),
            generation,
        }
    }
}

impl fmt::Debug for SshOpener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshOpener")
            .field("server", &self.profile.id)
            .field("account", &self.profile.username)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl Connect for SshOpener {
    type Session = RemoteSession;

    fn identity(&self) -> Identity {
        Identity {
            server: self.profile.id.clone(),
            account: self.profile.username.clone(),
            ssh_generation: Some(self.generation),
            authenticated: Some(super::servers::authenticated(
                &self.profile,
                &self.fingerprint,
            )),
        }
    }

    /// The pinned host key only, and the secret already used: a server that wants anything more
    /// (another key, a second factor) fails here, without a prompt.
    fn open(&self) -> Result<(RemoteSession, Interrupt)> {
        let session = PendingConnection::open_for_known_host(&self.profile, &self.fingerprint)?
            .authenticate(&self.secret, &self.fingerprint)?;
        let interrupter: Option<Interrupter> = session.interrupter();
        let interrupt = move || {
            if let Some(interrupter) = &interrupter {
                interrupter.interrupt();
            }
        };
        Ok((session, Box::new(interrupt)))
    }

    /// A tool that needs what the connection does not offer is refused as such: file access is
    /// known from authenticating, and commands are asked about (with `host_os`'s probes) the first
    /// time a tool needs them. Only a lost connection fails the asking.
    fn read(&self, session: &mut RemoteSession, read: &Fetch<'_>) -> Result<Value, String> {
        match read.args.needs() {
            Needs::Files if !session.sftp_available() => return Err(NO_FILES.into()),
            Needs::Commands => match session.command_shell() {
                Ok(true) => {}
                Ok(false) => return Err(NO_SHELL.into()),
                Err(error) => return Err(format!("{error:#}")),
            },
            _ => {}
        }
        super::server_tools::read(session, read)
    }

    /// The server must run commands at all: a Git-only or SFTP-only account is refused before the
    /// command exists here. An edit needs file access too, and looks for both itself.
    fn run(&self, session: &mut RemoteSession, run: &Run<'_>) -> (RunEnd, Output) {
        let refused = |kind| (RunEnd::Refused(kind), Output::default());
        if let Some((path, base)) = run.edits() {
            return if session.sftp_available() {
                (
                    super::server_edits::save(session, run, path, base),
                    Output::default(),
                )
            } else {
                refused(Kind::NoFiles)
            };
        }
        match session.command_shell() {
            Ok(true) => super::server_runs::run(session, run),
            Ok(false) => refused(Kind::NoShell),
            Err(_) => refused(Kind::NotConnected),
        }
    }

    fn inspect(&self, session: &mut RemoteSession, change: &Change) -> Result<Version, Kind> {
        super::server_edits::version(session, change)
    }

    /// One SFTP round trip on the channel file reads use, or an SSH keepalive where the
    /// connection offers no SFTP.
    fn alive(&self, session: &mut RemoteSession) -> bool {
        if session.sftp_available() {
            session.resolve_path("/").is_ok()
        } else {
            session.keepalive().is_ok()
        }
    }

    fn secrets(&self) -> Vec<String> {
        if self.secret.is_empty() {
            Vec::new()
        } else {
            vec![self.secret.to_string()]
        }
    }
}

type Shared<S> = Arc<Mutex<S>>;

enum Slot<S> {
    /// Its session is being opened, outside the lock, by the read holding this token.
    Opening(u64),
    /// A session, opened through the registration numbered first: it serves no other.
    Open(u64, Shared<S>, Arc<dyn Fn() + Send + Sync>),
}

/// The copilot's [`ToolHost`] over [`Connect`] openers: one per server, for its connection now,
/// under its registration's number.
pub struct ServerReads<C: Connect = SshOpener> {
    openers: Mutex<HashMap<String, (u64, Arc<C>)>>,
    links: Mutex<HashMap<Link, Slot<C::Session>>>,
    /// What each registration's connection was found not to offer: reads that need it are
    /// refused without opening or asking again. Forgotten with the registration.
    missing: Mutex<HashMap<u64, Missing>>,
    /// The next opening's token.
    next: std::sync::atomic::AtomicU64,
}

impl<C: Connect> Default for ServerReads<C> {
    fn default() -> Self {
        Self {
            openers: Mutex::new(HashMap::new()),
            links: Mutex::new(HashMap::new()),
            missing: Mutex::new(HashMap::new()),
            next: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

fn not_connected() -> String {
    "The server is not connected as this conversation's account.".to_owned()
}

/// Notes that `registration` serves `read`; a read is only ever served by one.
fn note(read: &Fetch<'_>, registration: u64) -> Result<(), String> {
    if *read.registration.get_or_init(|| registration) == registration {
        Ok(())
    } else {
        Err("The server's connection changed during the read.".into())
    }
}

/// How long past its own limit a save may hang before its connection is shut down.
const SAVE_GRACE: Duration = Duration::from_secs(3);
/// How long looking at a file again may take.
const INSPECT_TIME: Duration = Duration::from_secs(30);

/// Does `work`, and shuts its connection down if it is not done by `until`: it then ends soon.
fn within<T>(until: Instant, interrupt: &Interrupt, work: impl FnOnce() -> T) -> T {
    std::thread::scope(|scope| {
        let (done, waiting) = mpsc::channel::<()>();
        scope.spawn(move || {
            let left = until.saturating_duration_since(Instant::now());
            if waiting.recv_timeout(left) == Err(mpsc::RecvTimeoutError::Timeout) {
                interrupt();
            }
        });
        let result = work();
        drop(done);
        result
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<C: Connect> ServerReads<C> {
    /// A server connection authenticated: reads of its identity and generation may use `opener`,
    /// and no earlier one of the server. Returns the registration's number, never used again.
    pub fn connected(&self, opener: C) -> u64 {
        let server = opener.identity().server;
        let registration = self.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.openers).insert(server, (registration, Arc::new(opener)));
        self.prune();
        registration
    }

    /// Keeps what current registrations were found to lack, only.
    fn prune(&self) {
        let current: HashSet<u64> = lock(&self.openers)
            .values()
            .map(|(registration, _)| *registration)
            .collect();
        lock(&self.missing).retain(|registration, _| current.contains(registration));
    }

    /// A server connection ended. Only the opener of that generation is forgotten, so a late
    /// notice for an old connection cannot remove its replacement's.
    pub fn disconnected(&self, server: &str, generation: u64) {
        let mut openers = lock(&self.openers);
        if openers
            .get(server)
            .is_some_and(|(_, opener)| opener.identity().ssh_generation == Some(generation))
        {
            openers.remove(server);
        }
        drop(openers);
        self.prune();
    }

    /// Forgets the registration numbered `registration`, if it is still the server's.
    pub fn forget(&self, server: &str, registration: u64) {
        let mut openers = lock(&self.openers);
        if openers
            .get(server)
            .is_some_and(|(number, _)| *number == registration)
        {
            openers.remove(server);
        }
        drop(openers);
        self.prune();
    }

    /// Notes in `read` the registration that serves it now, for reads answered elsewhere (the
    /// desktop's): an error if the server is not connected as the read's identity.
    pub fn bind(&self, read: &Fetch<'_>) -> Result<(), String> {
        let (registration, _) = self.opener(read.identity).ok_or_else(not_connected)?;
        note(read, registration)
    }

    /// The servers with an opener, and the SSH generation each was authenticated at.
    pub fn connections(&self) -> Vec<(String, Option<u64>)> {
        let mut connections: Vec<_> = lock(&self.openers)
            .iter()
            .map(|(server, (_, opener))| (server.clone(), opener.identity().ssh_generation))
            .collect();
        connections.sort();
        connections
    }

    /// The opener for exactly `identity`, and its registration's number.
    fn opener(&self, identity: &Identity) -> Option<(u64, Arc<C>)> {
        let openers = lock(&self.openers);
        let (registration, opener) = openers.get(&identity.server)?;
        (opener.identity() == *identity).then(|| (*registration, Arc::clone(opener)))
    }

    /// The link's session, opened now if this is its first read. `None` when the read no longer
    /// wants it, or the link was closed while it opened.
    ///
    /// Whatever the open's outcome, the opening slot it put in is taken out again unless the
    /// session replaces it, so a read stopped or failed while opening leaves the link free for the
    /// next one. A slot put in by another read (after a close) is left alone.
    ///
    /// A session serves only reads of the registration that opened it. One left from an earlier
    /// registration (the server's connection was replaced under the same identity) is shut down,
    /// outside the lock, and a new one is opened through `opener`, numbered `registration`. A
    /// session that finishes opening after its registration was replaced is shut down unused.
    fn session(
        &self,
        registration: u64,
        opener: &C,
        read: &Fetch<'_>,
    ) -> Result<Option<Shared<C::Session>>, String> {
        let (token, obsolete) = {
            let mut links = lock(&self.links);
            if read.cancel.load(Ordering::Acquire) {
                return Ok(None);
            }
            let obsolete = match links.get(&read.link) {
                Some(Slot::Open(number, session, _)) if *number == registration => {
                    return Ok(Some(Arc::clone(session)));
                }
                Some(Slot::Open(..)) => match links.remove(&read.link) {
                    Some(Slot::Open(_, _, interrupt)) => Some(interrupt),
                    _ => None,
                },
                Some(Slot::Opening(_)) => return Err("The connection is still opening.".into()),
                None => None,
            };
            let token = self.next.fetch_add(1, Ordering::Relaxed);
            links.insert(read.link, Slot::Opening(token));
            (token, obsolete)
        };
        if let Some(interrupt) = obsolete {
            interrupt();
        }
        let opened = opener.open();
        let current = self
            .opener(read.identity)
            .is_some_and(|(number, _)| number == registration);
        let mut links = lock(&self.links);
        let ours = matches!(links.get(&read.link), Some(Slot::Opening(t)) if *t == token);
        if ours {
            links.remove(&read.link);
        }
        let wanted = ours && current && !read.cancel.load(Ordering::Acquire);
        match opened {
            Ok((session, interrupt)) if wanted => {
                let session = Arc::new(Mutex::new(session));
                let interrupt: Arc<dyn Fn() + Send + Sync> = Arc::from(interrupt);
                links.insert(
                    read.link,
                    Slot::Open(registration, Arc::clone(&session), interrupt),
                );
                Ok(Some(session))
            }
            Ok((_, interrupt)) if ours && !current => {
                // Its registration was replaced while it opened: it serves nobody.
                drop(links);
                interrupt();
                Err("The server's connection changed during the read.".into())
            }
            Ok((_, interrupt)) => {
                // Closed or unwanted while it opened: it never serves a read.
                drop(links);
                interrupt();
                Ok(None)
            }
            Err(error) => Err(format!("{error:#}")),
        }
    }

    /// Drops the link's session if it is still `session`, and shuts its connection down.
    fn evict(&self, link: Link, session: &Shared<C::Session>) {
        let mut links = lock(&self.links);
        if matches!(links.get(&link), Some(Slot::Open(_, open, _)) if Arc::ptr_eq(open, session))
            && let Some(Slot::Open(_, _, interrupt)) = links.remove(&link)
        {
            drop(links);
            interrupt();
        }
    }

    /// Links with an open session.
    pub fn open_links(&self) -> usize {
        let links = lock(&self.links);
        links
            .values()
            .filter(|slot| matches!(slot, Slot::Open(..)))
            .count()
    }
}

impl<C: Connect> ToolHost for ServerReads<C> {
    fn fetch(&self, read: &Fetch<'_>) -> Result<Value, String> {
        let (registration, opener) = self.opener(read.identity).ok_or_else(not_connected)?;
        note(read, registration)?;
        let needs = read.args.needs();
        let known = lock(&self.missing).get(&registration).copied();
        if let Some(refusal) = known.unwrap_or_default().refusal(needs) {
            return Err(refusal.into());
        }
        let Some(session) = self.session(registration, &opener, read)? else {
            return Err("The read is no longer wanted.".into());
        };
        let mut guard = lock(&session);
        let result = opener.read(&mut guard, read);
        if let Err(error) = &result
            && (error == NO_SHELL || error == NO_FILES)
        {
            // Kept only while the registration is the server's, so a replaced one leaves no mark.
            if self
                .opener(read.identity)
                .is_some_and(|(number, _)| number == registration)
            {
                lock(&self.missing)
                    .entry(registration)
                    .or_default()
                    .note(error);
            }
            return result;
        }
        // A failed read may have lost the connection: a session that no longer answers is dropped,
        // so the link's next read opens another. The read itself is never tried again.
        if result.is_err() && (read.cancel.load(Ordering::Acquire) || !opener.alive(&mut guard)) {
            drop(guard);
            self.evict(read.link, &session);
        }
        result
    }

    /// Only the secrets of the registration that served the read, while it is still the server's.
    fn known_secrets(&self, identity: &Identity, registration: Option<u64>) -> Option<Vec<String>> {
        let (now, opener) = self.opener(identity)?;
        (Some(now) == registration).then(|| opener.secrets())
    }

    fn current_secrets(&self, identity: &Identity) -> Option<Vec<String>> {
        self.opener(identity).map(|(_, opener)| opener.secrets())
    }

    /// Opens a session for this command alone, as the identity it was approved for, and closes it
    /// after. The connection must still be the server's when the command is sent. The command
    /// outlives a server connection that ends later: its own session goes on to its end.
    fn run(&self, run: &Run<'_>) -> (RunEnd, Output) {
        struct Current<'a, C: Connect>(&'a ServerReads<C>, &'a Run<'a>, u64);
        impl<C: Connect> RunGate for Current<'_, C> {
            fn submit(&self) -> Result<Submission, Kind> {
                let Self(reads, run, registration) = self;
                match reads.opener(run.identity()) {
                    Some((now, _)) if now == *registration => run.submit(),
                    _ => Err(Kind::NotConnected),
                }
            }
            fn started(&self) {
                self.1.started();
            }
        }
        let refused = |kind| (RunEnd::Refused(kind), Output::default());
        let Some((registration, opener)) = self.opener(run.identity()) else {
            return refused(Kind::NotConnected);
        };
        if run.cancelled() {
            return refused(Kind::Cancelled);
        }
        let Ok((mut session, interrupt)) = opener.open() else {
            return refused(Kind::NotConnected);
        };
        let gate = Current(self, run, registration);
        let run = run.behind(&gate);
        let ended = if run.edits().is_some() {
            // A command watches its own time while it waits; a file operation may just hang.
            let until = run.ready_by() + run.timeout() + SAVE_GRACE;
            within(until, &interrupt, || opener.run(&mut session, &run))
        } else {
            opener.run(&mut session, &run)
        };
        interrupt();
        ended
    }

    fn asks_again(&self, identity: &Identity) -> bool {
        self.opener(identity)
            .is_some_and(|(_, opener)| opener.asks_again())
    }

    /// The registration must be the same before and after the question.
    fn still_there(&self, identity: &Identity) -> bool {
        self.opener(identity).is_some_and(|(before, opener)| {
            opener.still_there()
                && self
                    .opener(identity)
                    .is_some_and(|(after, _)| after == before)
        })
    }

    /// Through the server's connection now, whichever it is, if it is the same account of the same
    /// server identity.
    fn inspect(&self, card: &RunCard) -> Result<Version, Kind> {
        let change = card.work.change().ok_or(Kind::Failed)?;
        let opener = {
            let openers = lock(&self.openers);
            let (_, opener) = openers.get(&card.server).ok_or(Kind::NotConnected)?;
            let now = opener.identity();
            if now.account != card.account
                || now.authenticated.is_none()
                || now.authenticated != card.authenticated
            {
                return Err(Kind::NotConnected);
            }
            Arc::clone(opener)
        };
        let (mut session, interrupt) = opener.open().map_err(|_| Kind::NotConnected)?;
        let until = Instant::now() + INSPECT_TIME;
        let found = within(until, &interrupt, || opener.inspect(&mut session, change));
        interrupt();
        found
    }

    fn close(&self, link: Link, _: &Identity) {
        let slot = lock(&self.links).remove(&link);
        if let Some(Slot::Open(_, _, interrupt)) = slot {
            interrupt();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use serde_json::json;

    use super::*;
    use crate::automation::copilot::executor::Args;

    /// A place is still there only if it says so and is the same registration before and after:
    /// one opened again during the question is another. A server needs no question.
    #[test]
    fn a_place_is_still_there_only_as_the_same_registration() {
        let id = identity("server-1", "deploy", 1);
        let reads = Arc::new(ServerReads::<Fake>::default());
        assert!(
            !reads.asks_again(&id) && !reads.still_there(&id),
            "not connected"
        );
        reads.connected(Fake::new("server-1", "deploy", 1));
        assert!(!reads.asks_again(&id));
        for there in [true, false] {
            let mut place = Fake::new("server-1", "deploy", 1);
            place.there = Some(Box::new(move || there));
            reads.connected(place);
            assert!(reads.asks_again(&id));
            assert_eq!(reads.still_there(&id), there);
        }
        let mut place = Fake::new("server-1", "deploy", 1);
        let during = Arc::downgrade(&reads);
        place.there = Some(Box::new(move || {
            let reads = during.upgrade().unwrap();
            reads.connected(Fake::new("server-1", "deploy", 1));
            true
        }));
        reads.connected(place);
        assert!(!reads.still_there(&id), "replaced during the question");
    }

    /// A save or a look that hangs is let go by shutting its connection down, and one that ends in
    /// time keeps its connection.
    #[test]
    fn work_that_hangs_is_interrupted_and_other_work_is_not() {
        let (cut, waiting) = mpsc::channel::<()>();
        let interrupt: Interrupt = Box::new(move || cut.send(()).unwrap());
        let soon = Instant::now() + Duration::from_millis(50);
        let hung = within(soon, &interrupt, || {
            waiting.recv_timeout(Duration::from_secs(10)).is_ok()
        });
        assert!(hung, "it hung until its connection was shut down");
        let later = Instant::now() + Duration::from_secs(60);
        assert_eq!(within(later, &interrupt, || 7), 7);
        assert!(waiting.try_recv().is_err());
    }

    /// Opens fake sessions, counting opens and interrupts; opens can be held until released, in
    /// turn. Its reads can fail, and its sessions stop answering.
    struct Fake {
        identity: Identity,
        opened: Arc<AtomicUsize>,
        interrupted: Arc<AtomicUsize>,
        hold: Mutex<Vec<mpsc::Receiver<()>>>,
        entered: Mutex<Vec<mpsc::Sender<()>>>,
        failing: AtomicBool,
        dead: AtomicBool,
        probes: AtomicUsize,
        /// Its connection runs no commands: reads that need them say so, counting each.
        no_shell: Option<Arc<AtomicUsize>>,
        /// Its connection offers no file access: reads that need it say so, counting each.
        no_files: Option<Arc<AtomicUsize>>,
        /// Asked whether it is still there; if none, it needs no question.
        there: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    }

    impl Fake {
        fn new(server: &str, account: &str, generation: u64) -> Self {
            Self {
                identity: identity(server, account, generation),
                opened: Arc::default(),
                interrupted: Arc::default(),
                hold: Mutex::new(Vec::new()),
                entered: Mutex::new(Vec::new()),
                failing: AtomicBool::new(false),
                dead: AtomicBool::new(false),
                probes: AtomicUsize::new(0),
                no_shell: None,
                no_files: None,
                there: None,
            }
        }
    }

    impl Connect for Fake {
        type Session = u64;
        fn identity(&self) -> Identity {
            self.identity.clone()
        }
        fn asks_again(&self) -> bool {
            self.there.is_some()
        }
        fn still_there(&self) -> bool {
            self.there.as_ref().is_none_or(|there| there())
        }
        fn open(&self) -> Result<(u64, Interrupt)> {
            // Both taken before it says it entered, so the next open takes the next pair.
            let hold = self.hold.lock().unwrap().pop();
            let entered = self.entered.lock().unwrap().pop();
            if let Some(entered) = entered {
                let _ = entered.send(());
            }
            if let Some(hold) = hold {
                let _ = hold.recv_timeout(Duration::from_secs(5));
            }
            let n = self.opened.fetch_add(1, Ordering::SeqCst) as u64;
            let interrupted = Arc::clone(&self.interrupted);
            Ok((
                n,
                Box::new(move || {
                    interrupted.fetch_add(1, Ordering::SeqCst);
                }),
            ))
        }
        fn read(&self, session: &mut u64, read: &Fetch<'_>) -> Result<Value, String> {
            match (read.args.needs(), &self.no_shell, &self.no_files) {
                (Needs::Commands, Some(tries), _) => {
                    tries.fetch_add(1, Ordering::SeqCst);
                    return Err(NO_SHELL.into());
                }
                (Needs::Files, _, Some(tries)) => {
                    tries.fetch_add(1, Ordering::SeqCst);
                    return Err(NO_FILES.into());
                }
                _ => {}
            }
            if self.failing.load(Ordering::SeqCst) {
                return Err("read failed".into());
            }
            Ok(json!({"session": *session}))
        }
        fn alive(&self, _: &mut u64) -> bool {
            self.probes.fetch_add(1, Ordering::SeqCst);
            !self.dead.load(Ordering::SeqCst)
        }
        fn secrets(&self) -> Vec<String> {
            vec!["s3cret".into()]
        }
    }

    fn read<'a>(link: u64, identity: &'a Identity, cancel: &'a AtomicBool) -> Fetch<'a> {
        Fetch {
            link: Link(link),
            args: &Args::Processes,
            identity,
            cancel,
            registration: Box::leak(Box::default()),
            limit: 1024,
        }
    }

    fn identity(server: &str, account: &str, generation: u64) -> Identity {
        Identity {
            server: server.into(),
            account: account.into(),
            ssh_generation: Some(generation),
            authenticated: Some(super::super::servers::Identity::from_digest(
                "authenticated",
            )),
        }
    }

    /// A link opens its session once, on its first read, and reuses it; another link opens its
    /// own. Closing a link shuts its session down and the next read of it opens none.
    #[test]
    fn a_link_opens_one_session_and_closing_interrupts_it() {
        let reads = ServerReads::<Fake>::default();
        let fake = Fake::new("a", "deploy", 1);
        let (opened, interrupted) = (Arc::clone(&fake.opened), Arc::clone(&fake.interrupted));
        let registration = reads.connected(fake);
        let id = identity("a", "deploy", 1);
        let go = AtomicBool::new(false);
        assert_eq!(reads.fetch(&read(1, &id, &go)), Ok(json!({"session": 0})));
        assert_eq!(reads.fetch(&read(1, &id, &go)), Ok(json!({"session": 0})));
        assert_eq!(reads.fetch(&read(2, &id, &go)), Ok(json!({"session": 1})));
        assert_eq!(opened.load(Ordering::SeqCst), 2);
        assert_eq!(reads.open_links(), 2);
        reads.close(Link(1), &id);
        assert_eq!(interrupted.load(Ordering::SeqCst), 1);
        assert_eq!(reads.open_links(), 1);
        reads.close(Link(1), &id);
        assert_eq!(interrupted.load(Ordering::SeqCst), 1, "closed once");
        assert_eq!(
            reads.known_secrets(&id, Some(registration)),
            Some(vec!["s3cret".into()])
        );
    }

    fn read_args<'a>(
        link: u64,
        identity: &'a Identity,
        cancel: &'a AtomicBool,
        args: &'a Args,
    ) -> Fetch<'a> {
        Fetch {
            args,
            ..read(link, identity, cancel)
        }
    }

    /// A connection that runs no commands but offers files (an SFTP-only account): tools that
    /// need commands are refused as such, once asked, and file tools still read through the same
    /// registration and session. The mark holds for its registration only: a reconnect asks
    /// again, and another server is not affected.
    #[test]
    fn commands_and_files_are_separate_capabilities() {
        let reads = ServerReads::<Fake>::default();
        let tries = Arc::new(AtomicUsize::new(0));
        let mut sftp_only = Fake::new("s", "deploy", 1);
        sftp_only.no_shell = Some(Arc::clone(&tries));
        let opened = Arc::clone(&sftp_only.opened);
        reads.connected(sftp_only);
        reads.connected(Fake::new("a", "deploy", 1));
        let go = AtomicBool::new(false);
        let id = identity("s", "deploy", 1);
        let list = Args::List { path: "/".into() };
        let file = Args::Read {
            path: "/welcome.txt".into(),
            start: 1,
            end: 2,
        };
        for (link, args) in [(1, &Args::Disks), (1, &Args::Processes), (2, &Args::Disks)] {
            assert_eq!(
                reads.fetch(&read_args(link, &id, &go, args)),
                Err(NO_SHELL.into())
            );
        }
        assert_eq!(tries.load(Ordering::SeqCst), 1, "asked once");
        assert_eq!(
            reads.fetch(&read_args(1, &id, &go, &list)),
            Ok(json!({"session": 0}))
        );
        assert_eq!(
            reads.fetch(&read_args(1, &id, &go, &file)),
            Ok(json!({"session": 0}))
        );
        assert_eq!(opened.load(Ordering::SeqCst), 1, "one session served both");
        let other = identity("a", "deploy", 1);
        assert_eq!(
            reads.fetch(&read_args(3, &other, &go, &Args::Disks)),
            Ok(json!({"session": 0}))
        );

        // A reconnect is a new registration: it is asked again, and this time it answers.
        reads.disconnected("s", 1);
        reads.connected(Fake::new("s", "deploy", 2));
        let id = identity("s", "deploy", 2);
        assert_eq!(
            reads.fetch(&read_args(4, &id, &go, &Args::Disks)),
            Ok(json!({"session": 0}))
        );
        assert!(
            lock(&reads.missing).is_empty(),
            "forgotten with its registration"
        );
    }

    /// A connection that offers neither (a Git-only host) is refused for each, asked once each.
    #[test]
    fn a_git_only_connection_is_asked_once_for_each_capability() {
        let reads = ServerReads::<Fake>::default();
        let (commands, files) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let mut git = Fake::new("git", "git", 1);
        git.no_shell = Some(Arc::clone(&commands));
        git.no_files = Some(Arc::clone(&files));
        reads.connected(git);
        let go = AtomicBool::new(false);
        let id = identity("git", "git", 1);
        let list = Args::List { path: "/".into() };
        for link in [1, 2, 1] {
            assert_eq!(
                reads.fetch(&read_args(link, &id, &go, &Args::Services)),
                Err(NO_SHELL.into())
            );
            assert_eq!(
                reads.fetch(&read_args(link, &id, &go, &list)),
                Err(NO_FILES.into())
            );
        }
        assert_eq!(commands.load(Ordering::SeqCst), 1);
        assert_eq!(files.load(Ordering::SeqCst), 1);
        // Neither refusal evicts the session: the connection itself is fine.
        assert_eq!(reads.open_links(), 1);
    }

    /// An opener serves only its own server, account and generation; a late disconnect of an
    /// old generation leaves its replacement.
    #[test]
    fn an_opener_serves_only_its_own_identity() {
        let reads = ServerReads::<Fake>::default();
        let registration = reads.connected(Fake::new("a", "deploy", 2));
        let go = AtomicBool::new(false);
        let mut moved = identity("a", "deploy", 2);
        moved.authenticated = Some(super::super::servers::Identity::from_digest("another key"));
        for other in [
            identity("a", "deploy", 1),
            identity("a", "root", 2),
            identity("b", "deploy", 2),
            moved,
        ] {
            assert!(reads.fetch(&read(1, &other, &go)).is_err(), "{other:?}");
            assert!(reads.known_secrets(&other, Some(registration)).is_none());
        }
        assert_eq!(reads.open_links(), 0, "nothing was opened for them");
        reads.disconnected("a", 1);
        let id = identity("a", "deploy", 2);
        assert!(reads.fetch(&read(1, &id, &go)).is_ok(), "still connected");
        reads.disconnected("a", 2);
        assert!(reads.fetch(&read(2, &id, &go)).is_err());
    }

    /// Review 3, P1: a result is redacted with the secrets of the registration that served it,
    /// and only while that registration is still the server's. Once its connection is forgotten,
    /// or replaced (even under the same identity, with another secret), its secrets are unknown,
    /// which is not the same as having none, and the result is not sent.
    #[test]
    fn secrets_are_known_only_for_the_live_registration_that_served_the_read() {
        let reads = ServerReads::<Fake>::default();
        let id = identity("a", "deploy", 1);
        let go = AtomicBool::new(false);
        let first = reads.connected(Fake::new("a", "deploy", 1));
        let served = OnceLock::new();
        let fetch = |served| Fetch {
            link: Link(1),
            args: &Args::Processes,
            identity: &id,
            cancel: &go,
            registration: served,
            limit: 1024,
        };
        assert!(reads.fetch(&fetch(&served)).is_ok());
        assert_eq!(served.get(), Some(&first));
        let secrets = Some(vec!["s3cret".to_owned()]);
        assert_eq!(reads.known_secrets(&id, Some(first)), secrets);
        assert_eq!(
            reads.known_secrets(&id, None),
            None,
            "served by no registration"
        );

        // Replaced under the same identity: the first one's result has no secrets now.
        let second = reads.connected(Fake::new("a", "deploy", 1));
        assert_ne!(first, second);
        assert_eq!(reads.known_secrets(&id, Some(first)), None);
        assert_eq!(reads.known_secrets(&id, Some(second)), secrets);
        // A read noted for the first is not served by the second.
        assert!(reads.fetch(&fetch(&served)).is_err());
        reads.forget("a", first);
        assert_eq!(
            reads.known_secrets(&id, Some(second)),
            secrets,
            "stale forget"
        );

        // The desktop's reads are bound the same way.
        let desktop = OnceLock::new();
        reads.bind(&fetch(&desktop)).unwrap();
        assert_eq!(desktop.get(), Some(&second));

        reads.forget("a", second);
        assert_eq!(reads.known_secrets(&id, Some(second)), None);
        let (unbound, unread) = (OnceLock::new(), OnceLock::new());
        assert!(reads.bind(&fetch(&unbound)).is_err());
        assert!(reads.fetch(&fetch(&unread)).is_err());
        assert!(unbound.get().is_none() && unread.get().is_none());
    }

    /// Review 4, P2: a link's cached session serves only the registration that opened it. Once
    /// another registration replaces it under the same identity and epoch, the next read on the
    /// link shuts the old session down and opens one through the new registration, whose secrets
    /// its result is then redacted with.
    #[test]
    fn a_cached_session_serves_only_the_registration_that_opened_it() {
        let reads = ServerReads::<Fake>::default();
        let id = identity("a", "deploy", 1);
        let go = AtomicBool::new(false);
        let fetch = |served: &OnceLock<u64>| {
            reads.fetch(&Fetch {
                link: Link(1),
                args: &Args::Processes,
                identity: &id,
                cancel: &go,
                registration: served,
                limit: 1024,
            })
        };
        let first = Fake::new("a", "deploy", 1);
        let first_interrupted = Arc::clone(&first.interrupted);
        reads.connected(first);
        assert_eq!(fetch(&OnceLock::new()), Ok(json!({"session": 0})));

        // Same identity and epoch; its sessions are numbered from 10.
        let second = Fake::new("a", "deploy", 1);
        second.opened.store(10, Ordering::SeqCst);
        let second_opened = Arc::clone(&second.opened);
        let now = reads.connected(second);
        let served = OnceLock::new();
        assert_eq!(fetch(&served), Ok(json!({"session": 10})), "a new session");
        assert_eq!(
            first_interrupted.load(Ordering::SeqCst),
            1,
            "the old one shut down"
        );
        assert_eq!(served.get(), Some(&now));
        assert_eq!(
            reads.known_secrets(&id, Some(now)),
            Some(vec!["s3cret".into()])
        );
        assert_eq!(
            fetch(&OnceLock::new()),
            Ok(json!({"session": 10})),
            "then reused"
        );
        assert_eq!(second_opened.load(Ordering::SeqCst), 11, "opened once");
        assert_eq!(reads.open_links(), 1);
    }

    /// Review 4, P2: a session that finishes opening after its registration was replaced serves
    /// nobody: it is shut down, its read fails, and the link's next read opens one through the
    /// registration in place.
    #[test]
    fn a_session_opened_for_a_replaced_registration_is_not_kept() {
        let reads = Arc::new(ServerReads::<Fake>::default());
        let first = Fake::new("a", "deploy", 1);
        let first_interrupted = Arc::clone(&first.interrupted);
        let (release, hold) = mpsc::channel();
        let (entered, opening) = mpsc::channel();
        first.hold.lock().unwrap().push(hold);
        first.entered.lock().unwrap().push(entered);
        reads.connected(first);
        let reader = Arc::clone(&reads);
        let pending = std::thread::spawn(move || {
            let go = AtomicBool::new(false);
            reader.fetch(&read(1, &identity("a", "deploy", 1), &go))
        });
        opening.recv_timeout(Duration::from_secs(5)).unwrap();
        let second = Fake::new("a", "deploy", 1);
        second.opened.store(10, Ordering::SeqCst);
        reads.connected(second);
        release.send(()).unwrap();
        assert!(pending.join().unwrap().is_err());
        assert_eq!(
            first_interrupted.load(Ordering::SeqCst),
            1,
            "shut down unused"
        );
        assert_eq!(reads.open_links(), 0);
        let go = AtomicBool::new(false);
        let id = identity("a", "deploy", 1);
        assert_eq!(reads.fetch(&read(1, &id, &go)), Ok(json!({"session": 10})));
    }

    /// A read already told to stop opens nothing. A link closed while its session opens never
    /// gets it: the session is shut down as soon as it opens.
    #[test]
    fn a_stopped_or_closed_link_never_keeps_a_session() {
        let reads = Arc::new(ServerReads::<Fake>::default());
        let fake = Fake::new("a", "deploy", 1);
        let (opened, interrupted) = (Arc::clone(&fake.opened), Arc::clone(&fake.interrupted));
        let (release, hold) = mpsc::channel();
        let (entered, opening) = mpsc::channel();
        fake.hold.lock().unwrap().push(hold);
        fake.entered.lock().unwrap().push(entered);
        reads.connected(fake);
        let id = identity("a", "deploy", 1);

        let stopped = AtomicBool::new(true);
        assert!(reads.fetch(&read(1, &id, &stopped)).is_err());
        assert_eq!(opened.load(Ordering::SeqCst), 0);

        let reader = Arc::clone(&reads);
        let pending = std::thread::spawn(move || {
            let go = AtomicBool::new(false);
            reader.fetch(&read(2, &identity("a", "deploy", 1), &go))
        });
        opening.recv_timeout(Duration::from_secs(5)).unwrap();
        reads.close(Link(2), &id);
        release.send(()).unwrap();
        assert!(pending.join().unwrap().is_err());
        assert_eq!(opened.load(Ordering::SeqCst), 1);
        assert_eq!(
            interrupted.load(Ordering::SeqCst),
            1,
            "shut down once it opened"
        );
        assert_eq!(reads.open_links(), 0);
    }

    /// Review 2, P2: a read stopped while its link's session opens leaves the link free, so the
    /// next read of it opens one and reads.
    #[test]
    fn a_read_stopped_while_opening_frees_its_link() {
        let reads = Arc::new(ServerReads::<Fake>::default());
        let fake = Fake::new("a", "deploy", 1);
        let (opened, interrupted) = (Arc::clone(&fake.opened), Arc::clone(&fake.interrupted));
        let (release, hold) = mpsc::channel();
        let (entered, opening) = mpsc::channel();
        fake.hold.lock().unwrap().push(hold);
        fake.entered.lock().unwrap().push(entered);
        reads.connected(fake);
        let id = identity("a", "deploy", 1);
        let cancel = Arc::new(AtomicBool::new(false));
        let (reader, stop) = (Arc::clone(&reads), Arc::clone(&cancel));
        let pending =
            std::thread::spawn(move || reader.fetch(&read(2, &identity("a", "deploy", 1), &stop)));
        opening.recv_timeout(Duration::from_secs(5)).unwrap();
        cancel.store(true, Ordering::Release);
        release.send(()).unwrap();
        assert!(pending.join().unwrap().is_err());
        assert_eq!(
            interrupted.load(Ordering::SeqCst),
            1,
            "its session shut down"
        );
        let go = AtomicBool::new(false);
        assert_eq!(reads.fetch(&read(2, &id, &go)), Ok(json!({"session": 1})));
        assert_eq!(opened.load(Ordering::SeqCst), 2);
    }

    /// An open that ends after its link was closed and opened again by another read takes out
    /// only its own slot: the replacement's open finishes and its session serves the link.
    #[test]
    fn a_late_open_leaves_its_replacement() {
        let reads = Arc::new(ServerReads::<Fake>::default());
        let fake = Fake::new("a", "deploy", 1);
        let interrupted = Arc::clone(&fake.interrupted);
        let (first_release, first_hold) = mpsc::channel();
        let (second_release, second_hold) = mpsc::channel();
        let (first_entered, first_opening) = mpsc::channel();
        let (second_entered, second_opening) = mpsc::channel();
        // Popped from the end: the first open takes the last pushed.
        fake.hold.lock().unwrap().extend([second_hold, first_hold]);
        fake.entered
            .lock()
            .unwrap()
            .extend([second_entered, first_entered]);
        reads.connected(fake);
        let id = identity("a", "deploy", 1);
        let spawn = |reads: &Arc<ServerReads<Fake>>| {
            let reader = Arc::clone(reads);
            std::thread::spawn(move || {
                let go = AtomicBool::new(false);
                reader.fetch(&read(3, &identity("a", "deploy", 1), &go))
            })
        };
        let first = spawn(&reads);
        first_opening.recv_timeout(Duration::from_secs(5)).unwrap();
        reads.close(Link(3), &id);
        let second = spawn(&reads);
        second_opening.recv_timeout(Duration::from_secs(5)).unwrap();
        first_release.send(()).unwrap();
        assert!(first.join().unwrap().is_err(), "closed while it opened");
        assert_eq!(interrupted.load(Ordering::SeqCst), 1);
        second_release.send(()).unwrap();
        assert_eq!(second.join().unwrap(), Ok(json!({"session": 1})));
        let go = AtomicBool::new(false);
        assert_eq!(reads.fetch(&read(3, &id, &go)), Ok(json!({"session": 1})));
        assert_eq!(reads.open_links(), 1);
    }

    /// Review 2, P2: a failed read whose session no longer answers drops it, and the link's next
    /// read opens another; the failed read is not tried again. A failure on a session that still
    /// answers keeps it.
    #[test]
    fn a_session_that_stops_answering_is_replaced() {
        let reads = ServerReads::<Fake>::default();
        let fake = Fake::new("a", "deploy", 1);
        let (opened, interrupted) = (Arc::clone(&fake.opened), Arc::clone(&fake.interrupted));
        reads.connected(fake);
        let fake = || Arc::clone(&lock(&reads.openers)["a"].1);
        let id = identity("a", "deploy", 1);
        let go = AtomicBool::new(false);
        assert_eq!(reads.fetch(&read(1, &id, &go)), Ok(json!({"session": 0})));

        fake().failing.store(true, Ordering::SeqCst);
        assert!(reads.fetch(&read(1, &id, &go)).is_err());
        assert_eq!(fake().probes.load(Ordering::SeqCst), 1);
        fake().failing.store(false, Ordering::SeqCst);
        assert_eq!(
            reads.fetch(&read(1, &id, &go)),
            Ok(json!({"session": 0})),
            "kept"
        );

        fake().failing.store(true, Ordering::SeqCst);
        fake().dead.store(true, Ordering::SeqCst);
        assert!(reads.fetch(&read(1, &id, &go)).is_err());
        assert_eq!(
            fake().probes.load(Ordering::SeqCst),
            2,
            "probed once, not read again"
        );
        assert_eq!(interrupted.load(Ordering::SeqCst), 1);
        assert_eq!(reads.open_links(), 0);
        fake().failing.store(false, Ordering::SeqCst);
        fake().dead.store(false, Ordering::SeqCst);
        assert_eq!(reads.fetch(&read(1, &id, &go)), Ok(json!({"session": 1})));
        assert_eq!(opened.load(Ordering::SeqCst), 2);
    }

    /// Eviction drops only the session it was asked about: one that replaced it on the link stays.
    #[test]
    fn eviction_leaves_a_replacement_session() {
        let reads = ServerReads::<Fake>::default();
        let fake = Fake::new("a", "deploy", 1);
        let interrupted = Arc::clone(&fake.interrupted);
        reads.connected(fake);
        let id = identity("a", "deploy", 1);
        let go = AtomicBool::new(false);
        assert!(reads.fetch(&read(1, &id, &go)).is_ok());
        let stale: Shared<u64> = Arc::new(Mutex::new(0));
        reads.evict(Link(1), &stale);
        assert_eq!(
            (reads.open_links(), interrupted.load(Ordering::SeqCst)),
            (1, 0)
        );
        let current = match &lock(&reads.links)[&Link(1)] {
            Slot::Open(_, session, _) => Arc::clone(session),
            Slot::Opening(_) => panic!("open"),
        };
        reads.evict(Link(1), &current);
        assert_eq!(
            (reads.open_links(), interrupted.load(Ordering::SeqCst)),
            (0, 1)
        );
    }

    /// The opener's debug form never shows its secret.
    #[test]
    fn an_opener_never_shows_its_secret() {
        let profile = ServerProfile {
            id: "a".into(),
            username: "deploy".into(),
            ..ServerProfile::default()
        };
        let opener = SshOpener::new(&profile, "SHA256:x", "hunter2-secret", 3);
        let shown = format!("{opener:?}");
        assert!(!shown.contains("hunter2-secret"), "{shown}");
        let mut expected = identity("a", "deploy", 3);
        expected.authenticated = Some(super::super::servers::authenticated(&profile, "SHA256:x"));
        assert_eq!(opener.identity(), expected);
        assert_eq!(opener.secrets(), ["hunter2-secret"]);
    }
}
