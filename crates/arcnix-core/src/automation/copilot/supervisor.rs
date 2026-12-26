//! The runtime across settings changes (design: Configuration freshness; slice 5 review 4).
//!
//! The supervisor holds the lifecycle lock for as long as the copilot runs, and the one host of
//! the current runtime. Its caller checks it after every input it handles and at least once a
//! second, so continuous event traffic cannot postpone the check. When the saved settings move
//! past the running snapshot (revision, key generation, a pending key update) or the launch
//! profile changed, it:
//!
//! 1. terminates the runtime at once, so it can start no further provider request, and retires the
//!    connection: no result, answer or turn is written to it again, and its consent cards and
//!    questions end;
//! 2. runs Configure and Start from the committed settings, unless they are not valid yet (a key
//!    update that did not finish, a missing key), in which case it waits for the next change;
//! 3. shows the earlier conversations again and opens those that may continue. Recipient binding
//!    decides: a conversation of another recipient or identity stays readable only. The text of an
//!    interrupted turn is offered back, never resent.
//!
//! A runtime that stops by itself is not restarted on its own: the panel offers Restart.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::connection::{Connection, Event};
use super::conversations::{Index, Refused};
use super::executor::ToolHost;
use super::host::{Command, ConversationView, Destination, Done, Handover, Host, Refusal};
use super::journal::{Journal, Log};
use super::local_runs::{self, LocalCommands};
use super::locals::Local;
use super::protected::Watch;
use super::reader::Pool;
use super::relay::Relay;
use super::runtime::{Layout, Owner, Snapshot};
use super::session::Blocked;
use super::settings::{self, Committed, Freshness, KeyStore, freshness, read_committed};
use super::worker::Worker;

/// How often, at least, the settings are compared with the running snapshot.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Starts a runtime for a configured snapshot. The app runs the pinned package; tests run a
/// scripted one.
pub trait Starter {
    /// Configure, before every start.
    fn configure(&mut self, owner: &Owner, committed: &Committed) -> Result<Snapshot, String> {
        owner.configure(committed).map_err(text)
    }

    fn start(
        &mut self,
        owner: &Owner,
        snapshot: &Snapshot,
        committed: &Committed,
    ) -> Result<Started, String>;
}

pub struct Started {
    pub connection: Arc<Connection>,
    pub events: Receiver<Event>,
    /// Terminates the runtime at once and reaps it.
    pub stop: Box<dyn FnOnce()>,
}

/// Starts the installed package's runtime.
pub struct Package {
    executable: PathBuf,
    /// The app's version, told to the runtime in the handshake.
    version: String,
    key_relay: bool,
    /// The relay the runtime was just configured with, until it starts.
    relay: Option<Relay>,
}

impl Package {
    pub fn new(executable: impl Into<PathBuf>, version: impl Into<String>) -> Self {
        Self {
            executable: executable.into(),
            version: version.into(),
            key_relay: false,
            relay: None,
        }
    }

    /// Keeps the provider key in Arcnix (see [`super::relay`]). The runtime then never starts with
    /// the key itself: where the relay cannot open, it does not start.
    pub fn with_key_relay(mut self, key_relay: bool) -> Self {
        self.key_relay = key_relay;
        self
    }
}

impl Starter for Package {
    fn configure(&mut self, owner: &Owner, committed: &Committed) -> Result<Snapshot, String> {
        self.relay = match committed.key() {
            Some(key) if self.key_relay && committed.route().keyed => {
                Some(Relay::open(committed.route(), key).map_err(text)?)
            }
            _ => None,
        };
        owner
            .configure_through(committed, self.relay.as_ref())
            .map_err(text)
    }

    fn start(
        &mut self,
        owner: &Owner,
        snapshot: &Snapshot,
        committed: &Committed,
    ) -> Result<Started, String> {
        // Octos's socket folder exists on Unix only; elsewhere the runtime starts without one.
        #[cfg(unix)]
        let directory = super::runtime::runtime_dir().ok();
        #[cfg(not(unix))]
        let directory: Option<PathBuf> = None;
        let (mut runtime, _) = owner
            .launch(
                &self.executable,
                snapshot,
                committed,
                directory.as_deref(),
                &self.version,
                self.relay.take(),
            )
            .map_err(|error| error.to_string())?;
        let events = std::mem::replace(&mut runtime.events, mpsc::channel().1);
        Ok(Started {
            connection: Arc::clone(&runtime.connection),
            events,
            // Terminated at once: it can start no further provider request.
            stop: Box::new(move || {
                let _ = runtime.stop(Duration::ZERO);
            }),
        })
    }
}

/// Read results completed per wakeup, so commands and runtime messages are handled in between.
pub const READS_PER_WAKE: usize = 4;

/// Whether the copilot runs, and why not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Running,
    Down(String),
}

pub struct Supervisor<H: ToolHost, S: Starter, K: KeyStore> {
    owner: Owner,
    layout: Layout,
    settings: PathBuf,
    keys: K,
    starter: S,
    /// Where server reads run: one pool for every runtime this supervisor starts, so its thread
    /// bound holds across restarts.
    pool: Arc<Pool<H>>,
    host: Option<Host<H>>,
    stop: Option<Box<dyn FnOnce()>>,
    /// The new runtime's messages, until the caller takes them.
    events: Option<Receiver<Event>>,
    /// Why it is down, and the settings it failed at: it tries again when they change.
    down: Option<(String, Option<Freshness>)>,
    /// The conversations of the last runtime, kept while none runs.
    handover: Option<Handover>,
    checked: Option<Instant>,
    /// Each server's SSH connection generation and the identity it authenticated, kept across
    /// restarts and while no runtime runs.
    ssh: HashMap<String, (Option<u64>, Option<super::servers::Identity>)>,
    /// Where messages go now, while a runtime runs; kept current with the saved configuration.
    destination: Option<Destination>,
    /// The provider, model and endpoint the running runtime was started with.
    label: String,
    /// The views last returned by [`Self::views_changed`].
    shown: Option<Vec<(String, ConversationView)>>,
    /// A digest of the configuration file as last checked: a change re-checks every session's
    /// server binding (identity, account, permission) without waiting for a command.
    saved: Option<u64>,
    /// Whether a provider outside [`settings::COPILOT_PRESETS`] may start the runtime: only test
    /// harnesses that send every request to loopback.
    any_provider: bool,
    /// Whether the hosts it starts register task proposals where a server allows them (M2a).
    changes: bool,
    /// The journal of the commands the copilot ran, while this build runs any (M2b): shared by
    /// every host, since a command outlives the runtime that asked for it. An error is why none
    /// may run.
    commands: bool,
    edits: bool,
    /// The local places opened since Arcnix started (M3b), for the hosts a restart makes; `None`
    /// while the build does not let the copilot work with them.
    locals: Option<HashMap<String, Local>>,
    /// What runs approved commands on this computer (M3b), while this build does.
    local_commands: Option<Arc<LocalCommands>>,
    /// Shared by commands and edits; `None` while the build allows neither.
    journal: Option<Result<Arc<Mutex<Journal>>, String>>,
    /// The journal's size and the hour the activity log was last given at.
    logged: Option<(u64, u64)>,
}

fn seconds_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// A digest of the configuration file's bytes, or `None` when it cannot be read.
fn stamp(settings: &std::path::Path) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let bytes = std::fs::read(settings).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    Some(hasher.finish())
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

impl<H: ToolHost, S: Starter, K: KeyStore> Supervisor<H, S, K> {
    pub fn new(owner: Owner, settings: PathBuf, keys: K, starter: S, tools: Arc<H>) -> Self {
        let pool = Arc::new(Pool::new(tools));
        Self {
            layout: owner.layout().clone(),
            owner,
            settings,
            keys,
            starter,
            pool,
            host: None,
            stop: None,
            events: None,
            down: Some(("The copilot has not started.".into(), None)),
            handover: None,
            checked: None,
            ssh: HashMap::new(),
            destination: None,
            label: String::new(),
            shown: None,
            saved: None,
            any_provider: false,
            changes: false,
            commands: false,
            edits: false,
            locals: None,
            local_commands: None,
            journal: None,
            logged: None,
        }
    }

    /// Lets the copilot ask to run commands, each on its own approval (M2b, see
    /// [`super::servers::tools`]). The desktop sets it only in builds with the `copilot-commands`
    /// feature. Opens the journal, which ends what an earlier process left. When
    /// that fails, no server registers the tool.
    #[must_use]
    pub fn with_commands(mut self, commands: bool) -> Self {
        self.commands = commands;
        self.with_journal()
    }

    /// Lets the copilot ask to edit files, each change on its own approval (M2c). As
    /// [`Self::with_commands`], for the desktop's `copilot-edits` feature.
    #[must_use]
    pub fn with_edits(mut self, edits: bool) -> Self {
        self.edits = edits;
        self.with_journal()
    }

    /// Lets the copilot ask to run commands on this computer, each on its own approval (M3b, see
    /// [`super::local_runs`]). `commands` is what the desktop's opener runs them with. The desktop
    /// gives it only in builds with the `copilot-local-commands` feature. Without a journal, or
    /// on a system it does not support, this computer registers no such tool.
    #[must_use]
    pub fn with_local_commands(mut self, commands: Option<Arc<LocalCommands>>) -> Self {
        self.local_commands = commands.filter(|_| local_runs::SUPPORTED);
        // Also when the journal below does not open.
        if let Some(commands) = &self.local_commands {
            commands.keep_alarm(self.layout.safety_stop());
        }
        self = self.with_journal();
        if let (Some(commands), Some(Ok(journal))) = (&self.local_commands, &self.journal) {
            commands.watch(Watch::new(
                self.settings.clone(),
                self.layout.clone(),
                Arc::clone(journal),
            ));
        }
        self
    }

    /// Opens the journal, once, if anything this build allows needs it.
    fn with_journal(mut self) -> Self {
        let needed = self.commands || self.edits || self.local_commands.is_some();
        if self.journal.is_none() && needed {
            let opened = Journal::open(&self.layout.journal(), seconds_now())
                .map(|journal| Arc::new(Mutex::new(journal)))
                .map_err(|error| format!("{error:#}"));
            self.journal = Some(opened);
        }
        self
    }

    /// Why commands cannot run, and edits cannot be saved, although this build allows them.
    pub fn commands_error(&self) -> Option<&str> {
        self.journal.as_ref()?.as_ref().err().map(String::as_str)
    }

    /// The activity log (M2d), when it changed since the last call: a record was written, or an
    /// hour passed, so that what is older than the journal keeps leaves it. It needs no runtime and
    /// no connection, and nothing in it can be approved or run.
    pub fn log_changed(&mut self) -> Option<Log> {
        let Some(Ok(journal)) = &self.journal else {
            return None;
        };
        let journal = journal.lock().unwrap_or_else(PoisonError::into_inner);
        let now = seconds_now();
        let current = (journal.size(), now / 3600);
        if self.logged == Some(current) {
            return None;
        }
        self.logged = Some(current);
        Some(journal.log(now))
    }

    /// Lets the copilot propose tasks (M2a, see [`super::servers::tools`]). The desktop sets it
    /// only in builds with the `copilot-tasks` feature.
    #[must_use]
    pub fn with_changes(mut self, changes: bool) -> Self {
        self.changes = changes;
        self
    }

    /// Lets the copilot work with this computer and WSL distributions (M3b, see
    /// [`super::locals`]). The desktop sets it only in builds with the `copilot-local` feature.
    #[must_use]
    pub fn with_locals(mut self, locals: bool) -> Self {
        self.locals = locals.then(HashMap::new);
        self
    }

    /// Lets every preset start the runtime, for tests whose providers are loopback stubs (the
    /// synthetic matrix, contract and thread tests). Never in a release build.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_any_provider(mut self) -> Self {
        self.any_provider = true;
        self
    }

    pub fn state(&self) -> State {
        match &self.down {
            Some((reason, _)) => State::Down(reason.clone()),
            None => State::Running,
        }
    }

    pub fn host(&self) -> Option<&Host<H>> {
        self.host.as_ref()
    }

    /// The recipient of the running runtime.
    pub fn recipient(&self) -> Option<&str> {
        self.host.as_ref().map(|host| host.snapshot().recipient())
    }

    /// The views, when they differ from those last returned. Called after each input and each
    /// tick, so what periodic work changed (an expired card, a saved server change, a restart)
    /// reaches the panel without waiting for another input.
    pub fn views_changed(&mut self) -> Option<Vec<(String, ConversationView)>> {
        let views = if let Some(host) = &self.host {
            host.snapshot_views(self.shown.as_deref_mut())?
        } else {
            let mut views = self.views();
            views.sort_by(|a, b| a.0.cmp(&b.0));
            if self.shown.as_ref() == Some(&views) {
                return None;
            }
            views
        };
        self.shown = Some(views.clone());
        Some(views)
    }

    /// Where messages go now, for the panel to show and to send with; `None` while no runtime
    /// runs.
    pub fn destination(&self) -> Option<&Destination> {
        self.destination.as_ref()
    }

    /// The messages of a runtime started since the last call, for the caller to deliver.
    pub fn take_events(&mut self) -> Option<Receiver<Event>> {
        self.events.take()
    }

    /// What tells the caller that read results wait, so it calls [`Self::on_reads_ready`]. Called
    /// from a reader thread, once until the results are taken; it must not block.
    pub fn set_read_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        self.pool.set_waker(waker);
    }

    /// Completes a few waiting read results, after the check: a runtime that is no longer current
    /// gets nothing, and a result for a runtime no longer running is dropped. If more wait, the
    /// waker runs again, so other input is handled in between. Returns how many were taken.
    pub fn on_reads_ready(&mut self) -> usize {
        self.check();
        let ready = self.pool.take_ready(READS_PER_WAKE);
        let taken = ready.len();
        for done in ready {
            if let Some(host) = &mut self.host {
                host.on_read_done(done);
            }
        }
        for news in self.pool.take_runs() {
            match (&mut self.host, &mut self.handover) {
                (Some(host), _) => {
                    host.on_run(news);
                }
                // While no runtime runs, the conversations are still shown.
                (None, Some(handover)) => handover.on_run(news),
                (None, None) => {}
            }
        }
        taken
    }

    /// The reader pool.
    pub fn pool(&self) -> &Arc<Pool<H>> {
        &self.pool
    }

    /// Applies every read result as it arrives, until no read is left. For tests.
    #[cfg(test)]
    pub(crate) fn finish_reads(&mut self) {
        while let Some(done) = self.pool.next_done() {
            self.check();
            if let Some(host) = &mut self.host {
                host.on_read_done(done);
            }
        }
    }

    /// Configure and Start from the committed settings, then show the earlier conversations.
    pub fn start(&mut self) -> Result<(), String> {
        self.checked = Some(Instant::now());
        match self.launch() {
            Ok(mut host) => {
                // Connections first: the conversations handed over are opened with them.
                for (server, local) in self.locals.iter().flatten() {
                    let _ = host.handle(Command::Local {
                        server: server.clone(),
                        local: local.clone(),
                    });
                }
                for (server, (generation, authenticated)) in &self.ssh {
                    let connected = Command::Connected {
                        server: server.clone(),
                        generation: *generation,
                        authenticated: authenticated.clone(),
                    };
                    let _ = host.handle(connected);
                }
                if let Some(handover) = self.handover.take() {
                    host.adopt(handover);
                }
                for news in self.pool.take_runs() {
                    host.on_run(news);
                }
                self.destination = Some(host.destination(&self.label));
                self.host = Some(host);
                self.down = None;
                Ok(())
            }
            Err(error) => {
                self.down = Some((error.clone(), freshness(&self.settings).ok()));
                Err(error)
            }
        }
    }

    fn launch(&mut self) -> Result<Host<H>, String> {
        if let Some(alarm) = self.alarm() {
            return Err(alarm);
        }
        let committed = read_committed(&self.settings, &self.keys).map_err(text)?;
        // Owner decision 10: only the presets of the first release start the copilot. The key
        // read above is never delivered for another one, and nothing switches provider.
        if !self.any_provider {
            settings::available(committed.settings()).map_err(text)?;
        }
        if committed.freshness().key_update_pending {
            return Err(Blocked::KeyPending.message().into());
        }
        // Before anything the copilot asks for could print it.
        if let (Some(commands), Some(key)) = (&self.local_commands, committed.key()) {
            commands.keep_out(key);
        }
        let snapshot = self.starter.configure(&self.owner, &committed)?;
        let started = self.starter.start(&self.owner, &snapshot, &committed)?;
        let worker = Worker::with_pool(
            Arc::clone(&started.connection),
            &snapshot,
            Arc::clone(&self.pool),
        );
        let index = match Index::load(self.layout.base()) {
            Ok(index) => index,
            Err(error) => {
                (started.stop)();
                return Err(text(error));
            }
        };
        let provider = committed
            .settings()
            .preset()
            .map(|preset| preset.label.to_owned())
            .unwrap_or_default();
        self.label = settings::label(committed.settings());
        self.stop = Some(started.stop);
        self.events = Some(started.events);
        let host = Host::new(
            worker,
            index,
            snapshot,
            self.layout.clone(),
            self.settings.clone(),
            provider,
        )
        .with_changes(self.changes)
        .with_locals(self.locals.is_some());
        let Some(Ok(journal)) = &self.journal else {
            return Ok(host);
        };
        let host = if self.commands {
            host.with_commands(Arc::clone(journal))
        } else {
            host
        };
        let host = if self.edits {
            host.with_edits(Arc::clone(journal))
        } else {
            host
        };
        Ok(if self.local_commands.is_some() {
            host.with_local_commands(Arc::clone(journal))
        } else {
            host
        })
    }

    /// Terminates the runtime at once, keeping its conversations for the next start.
    fn terminate(&mut self, reason: &str) {
        if let Some(host) = self.host.take() {
            self.handover = Some(host.retire());
        }
        if let Some(stop) = self.stop.take() {
            stop();
        }
        self.events = None;
        self.destination = None;
        self.down = Some((reason.into(), freshness(&self.settings).ok()));
    }

    /// Configuration freshness. Returns whether the runtime was stopped or started.
    pub fn check(&mut self) -> bool {
        self.check_at(Instant::now())
    }

    /// Why the copilot must not run: something else changed Arcnix's data while a command ran on
    /// this computer. Only [`Self::restart`] ends it.
    fn alarm(&self) -> Option<String> {
        self.local_commands.as_ref()?.alarm()
    }

    fn check_at(&mut self, now: Instant) -> bool {
        self.checked = Some(now);
        if let Some(alarm) = self.alarm() {
            let running = self.host.is_some();
            if running || self.state() != State::Down(alarm.clone()) {
                // Also in place of why it was down before: the person has to see it.
                self.terminate(&alarm);
            }
            return running;
        }
        let Some(host) = &self.host else {
            // Down: start again once the settings changed since the last attempt.
            let now = freshness(&self.settings).ok();
            if matches!(&self.down, Some((_, seen)) if seen.is_some() && *seen == now) {
                return false;
            }
            return self.start().is_ok();
        };
        if host.index_requires_reload() {
            self.terminate(Refused::ReloadRequired.message());
            return true;
        }
        if host.worker().closed().is_some() {
            self.terminate("The copilot stopped. Restart it to continue.");
            return true;
        }
        let snapshot = host.snapshot();
        let current = freshness(&self.settings).is_ok_and(|now| snapshot.is_current(&now))
            && snapshot.profile_unchanged(&self.layout);
        if current {
            let saved = stamp(&self.settings);
            if saved != self.saved {
                self.saved = saved;
                if let Some(host) = &mut self.host {
                    host.refresh_all();
                    self.destination = Some(host.destination(&self.label));
                }
            }
            return false;
        }
        self.terminate("The copilot settings changed. Restarting…");
        let _ = self.start();
        true
    }

    /// The check, when the last one is at least [`CHECK_INTERVAL`] old.
    pub fn maybe_check(&mut self, now: Instant) -> bool {
        let due = self
            .checked
            .is_none_or(|checked| now.saturating_duration_since(checked) >= CHECK_INTERVAL);
        due && self.check_at(now)
    }

    /// Starts again if it is down, because the panel was opened. That acknowledges nothing: an
    /// alarm stays.
    pub fn open(&mut self) -> Result<(), String> {
        if self.host.is_some() {
            return Ok(());
        }
        self.start()
    }

    /// Starts again on the person's request, whatever stopped it. `seen` is the reason they were
    /// shown: only an alarm they saw ends.
    pub fn restart(&mut self, seen: &str) -> Result<(), String> {
        if let Some(commands) = &self.local_commands {
            commands.acknowledge(seen);
        }
        if self.host.is_some() {
            self.terminate("Restarting the copilot…");
        }
        self.start()
    }

    /// Runs a command after the check, so it reaches the runtime of the current settings.
    pub fn handle(&mut self, command: Command) -> Result<Done, Refusal> {
        if let Command::Connected {
            server,
            generation,
            authenticated,
        } = &command
        {
            self.ssh
                .insert(server.clone(), (*generation, authenticated.clone()));
        }
        if let (Command::Local { server, local }, Some(locals)) = (&command, &mut self.locals)
            && locals.insert(server.clone(), local.clone()).as_ref() != Some(local)
        {
            self.ssh.remove(server);
        }
        self.check();
        match &mut self.host {
            None if matches!(command, Command::Connected { .. } | Command::Local { .. }) => {
                Ok(Done::Nothing)
            }
            Some(host) => {
                let local = matches!(command, Command::Local { .. });
                let done = host.handle(command);
                // It has an identity now, which no saved setting says.
                if local {
                    self.destination = Some(host.destination(&self.label));
                }
                done
            }
            None => Err(Refusal::Stopped(
                self.down
                    .as_ref()
                    .map(|(reason, _)| reason.clone())
                    .unwrap_or_default(),
            )),
        }
    }

    /// Applies a runtime message. A tool call waits for the check: a runtime that is no longer
    /// current gets no answer.
    pub fn on_event(&mut self, event: Event) -> Option<String> {
        if let Event::Inbound(inbound) = &event
            && inbound.method == "peer/tool/call"
        {
            self.check();
        }
        self.host.as_mut()?.on_event(event)
    }

    /// The periodic work: expired cards, and the check when due.
    pub fn tick(&mut self, now: Instant) {
        if let Some(host) = &mut self.host {
            host.tick(now);
        }
        self.maybe_check(now);
    }

    /// Every conversation the panel can show, by session: the running host's, or while none
    /// runs, the last runtime's, read-only.
    pub fn views(&self) -> Vec<(String, ConversationView)> {
        match (&self.host, &self.handover) {
            (Some(host), _) => host.views(),
            (None, Some(handover)) => handover.views(),
            (None, None) => Vec::new(),
        }
    }
}

impl<H: ToolHost, S: Starter, K: KeyStore> Drop for Supervisor<H, S, K> {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            drop(host.retire());
        }
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::Ordering;

    use serde_json::{Value, json};
    use zeroize::Zeroizing;

    use super::super::connection::Inbound;
    use super::super::executor;
    use super::super::host::Expected;
    use super::super::host::tests::{save_server, save_server_as};
    use super::super::session::tests::World;
    use super::super::settings::Account;
    use super::super::settings::tests::{FakeKeys, save_key_now, save_settings_now};
    use super::super::worker::Item;
    use super::*;

    /// Reads one line of any file range; every other read fails.
    struct NoReads;
    impl ToolHost for NoReads {
        fn fetch(&self, read: &executor::Fetch<'_>) -> Result<Value, String> {
            let args = read.args;
            match args {
                executor::Args::Read { .. } => {
                    Ok(json!({"lines": ["listen 80;"], "version": "v1"}))
                }
                _ => Err("not in this test".into()),
            }
        }
        fn known_secrets(&self, _: &executor::Identity, _: Option<u64>) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn current_secrets(&self, _: &executor::Identity) -> Option<Vec<String>> {
            Some(Vec::new())
        }
    }

    use super::super::testing::Scripted;

    /// The test's keys, shared with the supervisor.
    #[derive(Clone)]
    struct Keys(Rc<RefCell<FakeKeys>>);
    impl KeyStore for Keys {
        fn read(&self, provider: &str) -> anyhow::Result<Zeroizing<String>> {
            self.0.borrow().read(provider)
        }
        fn write(&self, provider: &str, key: &str) -> anyhow::Result<()> {
            self.0.borrow().write(provider, key)
        }
        fn delete(&self, provider: &str) -> anyhow::Result<()> {
            self.0.borrow().delete(provider)
        }
    }

    type Running = (
        Supervisor<NoReads, Scripted, Keys>,
        Scripted,
        Keys,
        PathBuf,
        tempfile::TempDir,
    );

    fn running() -> Running {
        let World {
            _root,
            _owner,
            settings,
            keys,
            ..
        } = World::new();
        save_server(&settings, 42);
        let scripted = Scripted::default();
        let keys = Keys(Rc::new(RefCell::new(keys)));
        let mut supervisor = Supervisor::new(
            _owner,
            settings.clone(),
            keys.clone(),
            scripted.clone(),
            Arc::new(NoReads),
        )
        .with_any_provider();
        supervisor.start().unwrap();
        (supervisor, scripted, keys, settings, _root)
    }

    /// The activity log is given once and then only when a record was written. It needs no running
    /// copilot, and a build that lets the copilot change nothing has none.
    #[test]
    fn the_activity_log_follows_the_journal() {
        use super::super::journal::{Operation, State as Journaled, Work};
        let (mut supervisor, ..) = running();
        assert_eq!(supervisor.log_changed(), None, "no commands, no edits");

        let World {
            _root,
            _owner,
            settings,
            keys,
            ..
        } = World::new();
        let mut supervisor = Supervisor::new(
            _owner,
            settings,
            Keys(Rc::new(RefCell::new(keys))),
            Scripted::default(),
            Arc::new(NoReads),
        )
        .with_edits(true);
        assert!(matches!(supervisor.state(), State::Down(_)));
        // An hour may pass between two calls: the log is then given again, as it was.
        assert!(supervisor.log_changed().unwrap().is_empty());
        assert!(supervisor.log_changed().is_none_or(|log| log.is_empty()));
        let operation = Operation {
            occurrence: "call".into(),
            effect: "effect".into(),
            server: "server".into(),
            administrator: true,
            timeout_secs: 30,
            work: Some(Work::Edit),
            privilege: None,
        };
        {
            let journal = supervisor.journal.as_ref().unwrap().as_ref().unwrap();
            let mut journal = journal.lock().unwrap();
            journal.prepared(operation, seconds_now()).unwrap();
        }
        let log = supervisor.log_changed().expect("a record was written");
        let logged = &log["server"][0];
        assert_eq!(
            (logged.work, logged.administrator, logged.state),
            (Some(Work::Edit), true, Journaled::Prepared)
        );
    }

    /// M3b, step 4: something other than Arcnix changed its data while a command ran here. The
    /// runtime is stopped at the next step, whatever that is, and nothing starts it again, neither
    /// a settings change nor time, until the person restarts it.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_alarm_stops_the_copilot_until_the_person_restarts_it() {
        let World {
            _root,
            _owner,
            settings,
            keys,
            ..
        } = World::new();
        let scripted = Scripted::default();
        let commands = Arc::new(LocalCommands::default());
        let mut supervisor = Supervisor::new(
            _owner,
            settings.clone(),
            Keys(Rc::new(RefCell::new(keys))),
            scripted.clone(),
            Arc::new(NoReads),
        )
        .with_any_provider()
        .with_local_commands(Some(Arc::clone(&commands)));
        assert_eq!(supervisor.commands_error(), None);
        supervisor.start().unwrap();
        let starts = || scripted.attempts.load(Ordering::SeqCst);
        assert_eq!((starts(), supervisor.check()), (1, false));

        // Down for another reason by then: what is shown is the alarm.
        supervisor.terminate("The copilot stopped. Restart it to continue.");
        commands.raise(vec![super::super::protected::Data::Settings]);
        let alarm = commands.alarm().unwrap();
        assert!(!supervisor.check());
        assert_eq!(supervisor.state(), State::Down(alarm.clone()));
        commands.acknowledge(&alarm);
        supervisor.open().unwrap();
        assert_eq!((starts(), supervisor.state()), (2, State::Running));
        // As it happens: the runtime runs.
        commands.raise(vec![super::super::protected::Data::Settings]);
        assert!(supervisor.check(), "stopped");
        assert_eq!(supervisor.state(), State::Down(alarm.clone()));
        save_settings_now(&settings, |ai| ai.model = "another".into()).unwrap();
        assert!(!supervisor.check());
        assert_eq!(supervisor.start(), Err(alarm.clone()));
        // The panel is closed and opened again, and Restart pressed for what was shown before.
        for _ in 0..3 {
            assert_eq!(supervisor.open(), Err(alarm.clone()));
        }
        let before = "The copilot stopped. Restart it to continue.";
        assert_eq!(supervisor.restart(before), Err(alarm.clone()));
        supervisor.tick(Instant::now() + Duration::from_secs(3600));
        assert_eq!(
            (starts(), supervisor.state()),
            (2, State::Down(alarm.clone()))
        );

        // Arcnix is closed and started again, even if the journal cannot be used then.
        let again = |supervisor: Supervisor<_, _, _>, commands: &Arc<LocalCommands>| {
            supervisor.with_local_commands(Some(Arc::clone(commands)))
        };
        let later = Arc::new(LocalCommands::default());
        supervisor.journal = Some(Err("damaged".into()));
        let mut supervisor = again(supervisor, &later);
        assert_eq!(later.alarm(), Some(alarm.clone()));
        assert_eq!(supervisor.open(), Err(alarm.clone()));
        assert_eq!(starts(), 2);

        supervisor.restart(&alarm).unwrap();
        assert_eq!((starts(), supervisor.state()), (3, State::Running));
        assert!(!supervisor.check());
        let later = Arc::new(LocalCommands::default());
        let supervisor = again(supervisor, &later);
        assert_eq!(later.alarm(), None, "acknowledged for good");
        // A record that cannot be read is no reason to go on.
        std::fs::write(supervisor.layout.safety_stop(), "?").unwrap();
        let later = Arc::new(LocalCommands::default());
        again(supervisor, &later);
        assert!(later.alarm().unwrap().contains("some of Arcnix's data"));
    }

    /// Owner decision 10: a preset outside the first release's four never starts the runtime and
    /// is never swapped for another; a supported one starts. The settings stay as saved.
    #[test]
    fn only_the_first_releases_providers_start_the_copilot() {
        let World {
            _root,
            _owner,
            settings,
            keys,
            ..
        } = World::new();
        let scripted = Scripted::default();
        let keys = Keys(Rc::new(RefCell::new(keys)));
        let mut supervisor = Supervisor::new(
            _owner,
            settings.clone(),
            keys.clone(),
            scripted.clone(),
            Arc::new(NoReads),
        );
        let error = supervisor.start().unwrap_err();
        assert!(error.contains("does not work with Custom"), "{error}");
        assert!(
            error.contains("DeepSeek, OpenAI, Anthropic or Gemini"),
            "{error}"
        );
        assert_eq!(
            scripted.attempts.load(Ordering::SeqCst),
            0,
            "nothing launched"
        );
        assert_eq!(supervisor.state(), State::Down(error));
        let saved = crate::config::store::ConfigStore::at(settings.clone())
            .load()
            .unwrap()
            .settings
            .ai;
        assert_eq!(saved.provider, "custom", "nothing switched provider");

        save_settings_now(&settings, |ai| {
            ai.provider = "deepseek".into();
            ai.model = "deepseek-chat".into();
            ai.endpoint = String::new();
        })
        .unwrap();
        save_key_now(&settings, &*keys.0.borrow(), "fake-key", Account::Same).unwrap();
        supervisor.start().unwrap();
        assert_eq!(supervisor.state(), State::Running);
        assert_eq!(scripted.attempts.load(Ordering::SeqCst), 1);
    }

    /// A message as the panel sends it: for the destination shown now.
    /// The identity saved for server-1, which its connections in these tests authenticated.
    fn saved_identity(settings: &std::path::Path) -> super::super::servers::Identity {
        let config = crate::config::store::ConfigStore::at(settings.to_path_buf())
            .load()
            .unwrap();
        let profile = config
            .servers
            .iter()
            .find(|profile| profile.id == "server-1")
            .unwrap();
        super::super::servers::identity(&config, profile).unwrap()
    }

    fn send(supervisor: &Supervisor<NoReads, Scripted, Keys>, session: Option<&str>) -> Command {
        let expected = supervisor.destination().map_or(
            Expected {
                recipient: String::new(),
                generation: 0,
                identity: None,
            },
            |destination| destination.expected("server-1"),
        );
        Command::Send {
            server: "server-1".into(),
            session: session.map(str::to_owned),
            text: "Why is nginx down?".into(),
            expected,
            context: None,
            attachments: Vec::new(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_lost_index_stops_the_runtime_and_allows_the_panel_to_restart_it() {
        let (mut supervisor, _, _, _, _root) = running();
        crate::config::store::BEFORE_DIRECTORY_SYNC.set(Some(|parent| {
            std::fs::remove_file(parent.join(super::super::conversations::FILE)).unwrap();
        }));
        assert!(supervisor.handle(send(&supervisor, None)).is_err());
        assert!(supervisor.check());
        let State::Down(reason) = supervisor.state() else {
            panic!("expected Restart")
        };
        assert_eq!(reason, Refused::ReloadRequired.message());
        supervisor.restart(&reason).unwrap();
        assert_eq!(supervisor.state(), State::Running);
        assert!(supervisor.handle(send(&supervisor, None)).is_ok());
    }

    fn envelope(
        generation: u64,
        session: &str,
        turn: &str,
        seq: u64,
        kind: &str,
        data: Value,
    ) -> Event {
        Event::Inbound(Inbound {
            generation,
            seq,
            method: "projection/envelope".into(),
            params: json!({
                "session_id": session, "thread_id": turn, "turn_id": turn, "seq": seq,
                "payload": {"type": kind, "data": data},
            }),
            id: None,
            received: std::time::Instant::now(),
        })
    }

    fn view(supervisor: &Supervisor<NoReads, Scripted, Keys>, session: &str) -> ConversationView {
        supervisor
            .views()
            .into_iter()
            .find(|(s, _)| s == session)
            .map(|(_, view)| view)
            .unwrap()
    }

    /// A model change while idle: the runtime is terminated and started again from the committed
    /// settings. The recipient is the same, so the conversation is opened again on the new
    /// runtime and continues there; nothing more is written to the old one.
    #[test]
    fn a_model_change_while_idle_restarts_and_the_conversation_continues() {
        let (mut supervisor, scripted, _keys, settings, _root) = running();
        let Ok(Done::Shown(session)) = supervisor.handle(send(&supervisor, None)) else {
            panic!("a new conversation")
        };
        let (first, _) = scripted.runtime(0);
        let turn = scripted.writes(0, "turn/start")[0]["turn_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let ended = envelope(
            first.generation(),
            &session,
            &turn,
            1,
            "turn_terminal",
            json!({"outcome": "completed"}),
        );
        supervisor.on_event(ended);
        let recipient = supervisor.recipient().unwrap().to_owned();

        save_settings_now(&settings, |ai| ai.model = "other-model".into()).unwrap();
        supervisor.tick(Instant::now() + CHECK_INTERVAL);
        assert_eq!(scripted.starts(), 2);
        assert_eq!(scripted.stops.load(Ordering::SeqCst), 1);
        assert!(first.is_retired());
        assert_eq!(supervisor.state(), State::Running);
        assert_eq!(supervisor.recipient(), Some(recipient.as_str()));
        let before = scripted.written(0);

        assert!(
            view(&supervisor, &session).registered,
            "opened again at once"
        );
        assert!(matches!(
            supervisor.handle(send(&supervisor, Some(&session))),
            Ok(Done::Shown(_))
        ));
        assert_eq!(scripted.writes(1, "turn/start").len(), 1);
        assert_eq!(
            scripted.written(0),
            before,
            "nothing more to the old runtime"
        );
    }

    /// An endpoint change while a reply streams in, with events arriving continuously: the check
    /// still runs within the interval. The old runtime's question ends, its later events change
    /// nothing, the interrupted prompt is offered back, and the conversation of the old recipient
    /// stays readable only.
    #[test]
    fn an_endpoint_change_during_streaming_restarts_within_the_interval() {
        let (mut supervisor, scripted, _keys, settings, _root) = running();
        let Ok(Done::Shown(session)) = supervisor.handle(send(&supervisor, None)) else {
            panic!("a new conversation")
        };
        let (first, _) = scripted.runtime(0);
        let g = first.generation();
        let turn = scripted.writes(0, "turn/start")[0]["turn_id"]
            .as_str()
            .unwrap()
            .to_owned();
        supervisor.on_event(Event::Inbound(Inbound {
            generation: g,
            seq: 0,
            method: "user_question/requested".into(),
            params: json!({"session_id": session, "question_id": "q-1", "turn_id": turn,
                           "title": "Which?", "body": "", "questions": []}),
            id: None,
            received: std::time::Instant::now(),
        }));
        assert_eq!(view(&supervisor, &session).questions.len(), 1);

        // The last check is the clock's start, whatever time the setup took.
        let start = Instant::now();
        supervisor.check_at(start);
        let mut restarted_at = None;
        for n in 1..=8u64 {
            let delta = envelope(
                g,
                &session,
                &turn,
                n,
                "assistant_delta",
                json!({"text": "x", "assistant_segment_id": "s1"}),
            );
            supervisor.on_event(delta);
            if n == 2 {
                save_settings_now(&settings, |ai| {
                    ai.endpoint = "http://127.0.0.1:10/v1".into()
                })
                .unwrap();
            }
            supervisor.tick(start + Duration::from_millis(300 * n));
            if restarted_at.is_none() && scripted.starts() == 2 {
                restarted_at = Some(n);
            }
        }
        // Changed at 600 ms; the first tick a second after the start's check restarts.
        assert_eq!(restarted_at, Some(4));
        assert!(first.is_retired());

        let after = view(&supervisor, &session);
        assert!(
            after.questions.is_empty(),
            "the old runtime's question ended"
        );
        assert!(!after.running && !after.registered);
        assert!(after.read_only.is_some(), "another recipient");
        assert_eq!(
            after.drafts,
            ["Why is nginx down?"],
            "offered back, not resent"
        );
        let text: String = after
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Reply { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            text, "xxxx",
            "the deltas before the restart, and none of the old runtime's after it"
        );
        assert!(matches!(after.items.last(), Some(Item::Notice(_))));

        assert!(
            supervisor
                .handle(send(&supervisor, Some(&session)))
                .is_err()
        );
        assert!(scripted.writes(1, "turn/start").is_empty());
        assert!(
            matches!(supervisor.handle(send(&supervisor, None)), Ok(Done::Shown(other)) if other != session)
        );
        assert_eq!(scripted.writes(1, "turn/start").len(), 1);
        assert!(scripted.writes(0, "user_question/respond").is_empty());
    }

    /// A key update that did not finish: the runtime is terminated and none starts until the key
    /// is entered again; then it starts at once.
    #[test]
    fn a_pending_key_update_waits_for_the_key() {
        let (mut supervisor, scripted, keys, settings, _root) = running();
        let failing = FakeKeys {
            fail_writes: true,
            ..FakeKeys::default()
        };
        assert!(save_key_now(&settings, &failing, "fake-key-two", Account::Same).is_err());
        let now = Instant::now();
        supervisor.tick(now + CHECK_INTERVAL);
        assert_eq!(scripted.stops.load(Ordering::SeqCst), 1);
        assert!(
            matches!(supervisor.state(), State::Down(reason) if reason.contains("again in Settings"))
        );
        supervisor.tick(now + 2 * CHECK_INTERVAL);
        assert_eq!(scripted.starts(), 1, "no attempt until the settings change");
        assert!(matches!(
            supervisor.handle(send(&supervisor, None)),
            Err(Refusal::Stopped(_))
        ));

        save_key_now(&settings, &*keys.0.borrow(), "fake-key-two", Account::Same).unwrap();
        supervisor.tick(now + 3 * CHECK_INTERVAL);
        assert_eq!(scripted.starts(), 2);
        assert_eq!(supervisor.state(), State::Running);
    }

    /// Between ticks, a tool call and a send each run the check first: a call from the runtime of
    /// the old settings gets no answer. A message sent before the launch profile was replaced is
    /// refused when the check restarts the runtime, and one sent after reaches only the runtime
    /// started for it.
    #[test]
    fn calls_and_sends_between_ticks_reach_only_a_current_runtime() {
        let (mut supervisor, scripted, _keys, settings, _root) = running();
        let Ok(Done::Shown(session)) = supervisor.handle(send(&supervisor, None)) else {
            panic!("a new conversation")
        };
        let (first, _) = scripted.runtime(0);
        save_settings_now(&settings, |ai| ai.model = "other-model".into()).unwrap();
        let args = json!({});
        supervisor.on_event(Event::Inbound(Inbound {
            generation: first.generation(),
            seq: 0,
            method: "peer/tool/call".into(),
            params: json!({
                "call_id": "call-1", "session_id": session, "turn_id": "T", "tool_call_id": "tc-1",
                "name": "arcnix.server.processes", "args_digest": super::super::canonical::args_digest(&args),
                "args": args, "tools_version": 1, "confirm_required": false, "timeout_ms": 180_000,
            }),
            id: None,
            received: std::time::Instant::now(),
        }));
        supervisor.finish_reads();
        assert_eq!(scripted.starts(), 2);
        std::thread::sleep(Duration::from_millis(100));
        assert!(scripted.writes(0, "peer/tool/result").is_empty());

        let layout = supervisor.host().unwrap().snapshot().clone();
        let profile = supervisor.layout.profile_path();
        std::fs::write(&profile, "{}").unwrap();
        assert!(!layout.profile_unchanged(&supervisor.layout));
        let queued = send(&supervisor, Some(&session));
        assert_eq!(supervisor.handle(queued), Err(Refusal::Moved));
        assert_eq!(scripted.starts(), 3, "the profile was configured again");
        assert!(matches!(
            supervisor.handle(send(&supervisor, Some(&session))),
            Ok(Done::Shown(_))
        ));
        assert!(scripted.writes(1, "turn/start").is_empty());
        assert_eq!(scripted.writes(2, "turn/start").len(), 1);
    }

    /// A start that fails is not tried again until the settings change, or the person restarts.
    #[test]
    fn a_failed_start_waits_for_a_change_or_restart() {
        let (mut supervisor, scripted, _keys, settings, _root) = running();
        scripted.failing.store(true, Ordering::SeqCst);
        assert!(supervisor.restart("").is_err());
        assert_eq!(
            supervisor.state(),
            State::Down("the runtime did not start".into())
        );
        assert!(supervisor.destination().is_none(), "nothing to send to");
        let now = Instant::now();
        for n in 1..=3 {
            supervisor.tick(now + n * CHECK_INTERVAL);
        }
        assert_eq!(scripted.attempts.load(Ordering::SeqCst), 2, "no retry loop");
        scripted.failing.store(false, Ordering::SeqCst);
        save_settings_now(&settings, |ai| ai.model = "other-model".into()).unwrap();
        supervisor.tick(now + 4 * CHECK_INTERVAL);
        assert_eq!(scripted.attempts.load(Ordering::SeqCst), 3);
        assert_eq!(supervisor.state(), State::Running);
        assert!(supervisor.destination().is_some());
    }

    /// A server's host key changed in the saved configuration: within the interval, without any
    /// command, its conversation is revoked and readable only.
    #[test]
    fn a_saved_server_change_is_applied_within_the_interval() {
        let (mut supervisor, _scripted, _keys, settings, _root) = running();
        let Ok(Done::Shown(session)) = supervisor.handle(send(&supervisor, None)) else {
            panic!("a new conversation")
        };
        assert!(view(&supervisor, &session).registered);
        save_server_as(&settings, 7, "deploy");
        supervisor.tick(Instant::now() + CHECK_INTERVAL);
        let after = view(&supervisor, &session);
        assert!(!after.registered);
        assert!(after.read_only.is_some());
    }

    /// The kind of the first result written to runtime `n`, once it is there.
    fn first_result_kind(scripted: &Scripted, n: usize) -> Value {
        for _ in 0..200 {
            if let Some(result) = scripted.writes(n, "peer/tool/result").first() {
                return result["error"]["kind"].clone();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("no result was written")
    }

    /// Connections outlive the runtime: after a restart, and after a connect that came while
    /// none ran, a call is bound to its server's current SSH connection, so it reaches the reader
    /// instead of being answered as not connected.
    #[test]
    fn connections_carry_across_restarts() {
        let (mut supervisor, scripted, _keys, settings, _root) = running();
        let connected = |generation| Command::Connected {
            server: "server-1".into(),
            generation: Some(generation),
            authenticated: Some(saved_identity(&settings)),
        };
        supervisor.handle(connected(4)).unwrap();
        let Ok(Done::Shown(session)) = supervisor.handle(send(&supervisor, None)) else {
            panic!("a new conversation")
        };
        scripted.failing.store(true, Ordering::SeqCst);
        save_settings_now(&settings, |ai| ai.model = "other-model".into()).unwrap();
        supervisor.tick(Instant::now() + CHECK_INTERVAL);
        assert!(matches!(supervisor.state(), State::Down(_)));
        assert!(matches!(supervisor.handle(connected(9)), Ok(Done::Nothing)));

        scripted.failing.store(false, Ordering::SeqCst);
        supervisor.restart("").unwrap();
        let n = scripted.starts() - 1;
        let (connection, _) = scripted.runtime(n);
        let args = json!({});
        supervisor.on_event(Event::Inbound(Inbound {
            generation: connection.generation(),
            seq: 0,
            method: "peer/tool/call".into(),
            params: json!({
                "call_id": "call-1", "session_id": session, "turn_id": "T", "tool_call_id": "tc-1",
                "name": "arcnix.server.processes", "args_digest": super::super::canonical::args_digest(&args),
                "args": args, "tools_version": 1, "confirm_required": false, "timeout_ms": 180_000,
            }),
            id: None,
            received: std::time::Instant::now(),
        }));
        supervisor.finish_reads();
        // The reader was asked, and this test's reader reads nothing.
        assert_eq!(first_result_kind(&scripted, n), json!("failed"));
    }

    /// Slice 5 review 5: a first message is bound to the destination shown when it was sent. Sent
    /// under recipient A and handled after endpoint B was saved, it is refused before any
    /// conversation starts: B's runtime gets no turn and the index no new conversation. The same
    /// text sent again for the destination now shown goes to B.
    #[test]
    fn a_queued_first_message_never_reaches_a_recipient_it_was_not_sent_for() {
        let (mut supervisor, scripted, _keys, settings, root) = running();
        let shown = supervisor.destination().unwrap().clone();
        let queued = send(&supervisor, None);
        save_settings_now(&settings, |ai| {
            ai.endpoint = "http://127.0.0.1:10/v1".into()
        })
        .unwrap();

        assert_eq!(supervisor.handle(queued), Err(Refusal::Moved));
        assert_eq!(scripted.starts(), 2);
        let now = supervisor.destination().unwrap().clone();
        assert_ne!(now.recipient, shown.recipient);
        assert!(now.label.contains("127.0.0.1:10"), "{}", now.label);
        assert!(scripted.writes(1, "turn/start").is_empty());
        assert!(
            scripted.writes(1, "session/open").is_empty(),
            "no conversation started"
        );
        let index = super::super::conversations::Index::load(supervisor.layout.base()).unwrap();
        let identity = &shown.identities["server-1"];
        for recipient in [&shown.recipient, &now.recipient] {
            assert!(
                index.resume(identity, recipient).is_none(),
                "no conversation started"
            );
        }
        let _ = root;

        assert!(matches!(
            supervisor.handle(send(&supervisor, None)),
            Ok(Done::Shown(_))
        ));
        assert_eq!(scripted.writes(1, "turn/start").len(), 1);
        assert!(scripted.writes(0, "turn/start").is_empty());

        // A model change keeps the recipient but replaces the runtime: a message sent before it is
        // refused too.
        let queued = send(&supervisor, None);
        save_settings_now(&settings, |ai| ai.model = "other-model".into()).unwrap();
        assert_eq!(supervisor.handle(queued), Err(Refusal::Moved));
        assert_eq!(scripted.starts(), 3);
        assert_eq!(supervisor.destination().unwrap().recipient, now.recipient);
        assert!(scripted.writes(2, "turn/start").is_empty());
    }

    /// The destination follows the saved configuration while idle: a new host key changes the
    /// server's identity there, and a message sent for the old one is refused.
    #[test]
    fn the_destination_follows_saved_identity_changes() {
        let (mut supervisor, _scripted, _keys, settings, _root) = running();
        let before = supervisor.destination().unwrap().identities["server-1"].clone();
        let queued = send(&supervisor, None);
        save_server_as(&settings, 7, "deploy");
        supervisor.tick(Instant::now() + CHECK_INTERVAL);
        let after = supervisor.destination().unwrap().identities["server-1"].clone();
        assert_ne!(before, after);
        assert_eq!(supervisor.handle(queued), Err(Refusal::Moved));
        assert!(matches!(
            supervisor.handle(send(&supervisor, None)),
            Ok(Done::Shown(_))
        ));
    }

    /// Slice 5 review 5: what periodic work changes reaches the panel with no further input. An
    /// open card's expiry and a saved username change while idle each produce new views; an
    /// unchanged tick produces none.
    #[test]
    fn idle_changes_are_reported_without_an_input() {
        let (mut supervisor, scripted, _keys, settings, _root) = running();
        let connected = Command::Connected {
            server: "server-1".into(),
            generation: Some(1),
            authenticated: Some(saved_identity(&settings)),
        };
        supervisor.handle(connected).unwrap();
        let Ok(Done::Shown(session)) = supervisor.handle(send(&supervisor, None)) else {
            panic!("a new conversation")
        };
        let (connection, _) = scripted.runtime(0);
        let args = json!({"path": "/etc/nginx/nginx.conf"});
        supervisor.on_event(Event::Inbound(Inbound {
            generation: connection.generation(),
            seq: 0,
            method: "peer/tool/call".into(),
            params: json!({
                "call_id": "call-1", "session_id": session, "turn_id": "T", "tool_call_id": "tc-1",
                "name": "arcnix.files.read", "args_digest": super::super::canonical::args_digest(&args),
                "args": args, "tools_version": 1, "confirm_required": true, "timeout_ms": 180_000,
            }),
            id: None,
            received: std::time::Instant::now(),
        }));
        supervisor.finish_reads();
        let views = supervisor.views_changed().unwrap();
        assert_eq!(views[0].1.cards.len(), 1);
        assert!(supervisor.views_changed().is_none(), "nothing new");

        let start = Instant::now();
        supervisor.tick(start + Duration::from_secs(60));
        assert!(
            supervisor.views_changed().is_none(),
            "the card is still open"
        );
        supervisor.tick(start + Duration::from_secs(181));
        let views = supervisor.views_changed().expect("the expiry is reported");
        assert!(views[0].1.cards.is_empty());

        save_server_as(&settings, 42, "root");
        supervisor.tick(start + Duration::from_secs(183));
        let views = supervisor
            .views_changed()
            .expect("the identity change is reported");
        assert!(views[0].1.read_only.is_some());
        assert!(!views[0].1.registered);
        supervisor.tick(start + Duration::from_secs(185));
        assert!(supervisor.views_changed().is_none());
    }
}
