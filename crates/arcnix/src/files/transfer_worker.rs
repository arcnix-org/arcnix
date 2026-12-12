//! A bounded pool of independent SSH sessions, shared by uploads and downloads.
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

use anyhow::Result;
use arcnix_core::config::model::{ServerProfile, TransferDirection, TransferJob};
use arcnix_core::connection::file_capabilities::FileTransfers;
use arcnix_core::connection::remote::{
    DirectCopy, PendingConnection, RemoteSession, TransferCancelled,
};
use arcnix_core::files::transfer::{
    ConflictAction, FileProgress, FileStatus, RelaySource, TransferPlan, TransferSummary,
};
use zeroize::Zeroizing;

use crate::worker::{ConflictScope, Response, Update};

/// Whether two jobs touch overlapping paths: the same local path, or the
/// same path on one server. A relay touches its source server too, and no
/// local path.
pub(crate) fn overlap(left: &TransferJob, right: &TransferJob) -> bool {
    fn remote_overlap(left: &str, right: &str) -> bool {
        let left = left.trim_end_matches('/');
        let right = right.trim_end_matches('/');
        left == right
            || left
                .strip_prefix(right)
                .is_some_and(|tail| tail.starts_with('/'))
            || right
                .strip_prefix(left)
                .is_some_and(|tail| tail.starts_with('/'))
    }
    #[cfg(windows)]
    let local_overlap = {
        let left = left
            .local_path
            .to_string_lossy()
            .replace('/', "\\")
            .to_lowercase();
        let right = right
            .local_path
            .to_string_lossy()
            .replace('/', "\\")
            .to_lowercase();
        let left = std::path::Path::new(&left);
        let right = std::path::Path::new(&right);
        left.starts_with(right) || right.starts_with(left)
    };
    #[cfg(not(windows))]
    let local_overlap = left.local_path.starts_with(&right.local_path)
        || right.local_path.starts_with(&left.local_path);
    fn remote_paths(job: &TransferJob) -> impl Iterator<Item = (&str, &str)> {
        std::iter::once((job.server_id.as_str(), job.remote_path.as_str())).chain(
            job.relay
                .iter()
                .map(|relay| (relay.server_id.as_str(), relay.path.as_str())),
        )
    }
    (left.relay.is_none() && right.relay.is_none() && local_overlap)
        || remote_paths(left).any(|(server, path)| {
            remote_paths(right)
                .any(|(other, other_path)| server == other && remote_overlap(path, other_path))
        })
}

const WORKERS: usize = 16;
/// Reconnect attempts after a file's SSH connection is lost. The count starts
/// again whenever the file made progress since the previous loss.
const RECONNECT_ATTEMPTS: u32 = 5;

/// Delay before reconnect attempt `attempt` (1-based): 2, 4, 8, 16, 30 s.
fn reconnect_delay(attempt: u32) -> Duration {
    Duration::from_secs((1u64 << attempt.clamp(1, 5)).min(30))
}

/// A failed connection attempt. `retry` is false for failures another attempt
/// cannot fix: a changed host key, rejected credentials, missing SFTP or a
/// stopped transfer.
struct ConnectFailure {
    error: anyhow::Error,
    retry: bool,
}

/// Opens a session with `access`: the run's server, or a relay's source.
fn connect(run: &Run, access: &Credentials) -> std::result::Result<RemoteSession, ConnectFailure> {
    let remote = open_session(access, || run.check())?;
    run.check().map_err(|error| ConnectFailure {
        error,
        retry: false,
    })?;
    Ok(remote)
}

/// Opens an SFTP session with `access`, calling `check` between the
/// handshake and authentication.
fn open_session(
    access: &Credentials,
    check: impl FnOnce() -> Result<()>,
) -> std::result::Result<RemoteSession, ConnectFailure> {
    let permanent = |error| ConnectFailure {
        error,
        retry: false,
    };
    // Network failures (refused, unreachable, DNS, handshake) are I/O or
    // transport errors; a host key mismatch is neither.
    let pending = PendingConnection::open_for_known_host(&access.profile, &access.fingerprint)
        .map_err(|error| ConnectFailure {
            retry: error.chain().any(|cause| cause.is::<std::io::Error>())
                || arcnix_core::connection::transport_error::is_connection_error(&error),
            error,
        })?;
    check().map_err(permanent)?;
    let remote = pending
        .authenticate(&access.secret, &access.fingerprint)
        .map_err(|error| ConnectFailure {
            retry: arcnix_core::connection::transport_error::is_connection_error(&error),
            error,
        })?;
    if !remote.sftp_available() {
        return Err(permanent(anyhow::anyhow!(
            "SFTP is unavailable for this connection"
        )));
    }
    Ok(remote)
}
struct Credentials {
    epoch: u64,
    /// The owning pool's generation: the credentials are stale once it moves
    /// past `epoch`.
    generation: Arc<AtomicU64>,
    profile: ServerProfile,
    fingerprint: String,
    secret: Zeroizing<String>,
    revoked: AtomicBool,
}
impl Credentials {
    /// Whether the server's session that attached these is still current.
    fn current(&self) -> bool {
        self.epoch == self.generation.load(Ordering::Acquire)
            && !self.revoked.load(Ordering::Acquire)
    }
}
/// The sessions one pool thread holds: the run's server, and a relay's source.
#[derive(Default)]
struct Sessions {
    destination: Option<(Weak<Credentials>, RemoteSession)>,
    source: Option<(Weak<Credentials>, RemoteSession)>,
}
impl Sessions {
    fn held(slot: &Option<(Weak<Credentials>, RemoteSession)>, access: &Arc<Credentials>) -> bool {
        slot.as_ref()
            .is_some_and(|(held, _)| held.ptr_eq(&Arc::downgrade(access)))
    }
    /// Drops sessions whose server was disconnected or switched.
    fn drop_stale(&mut self) {
        for slot in [&mut self.destination, &mut self.source] {
            if slot
                .as_ref()
                .is_some_and(|(access, _)| access.upgrade().is_none_or(|access| !access.current()))
            {
                *slot = None;
            }
        }
    }
    /// Opens the sessions `run` needs that this thread does not hold yet.
    fn open(&mut self, run: &Run) -> std::result::Result<(), ConnectFailure> {
        if !Self::held(&self.destination, &run.access) {
            self.destination = None;
            self.destination = Some((Arc::downgrade(&run.access), connect(run, &run.access)?));
        }
        if let Some(source) = &run.source
            && !Self::held(&self.source, source)
        {
            self.source = None;
            self.source = Some((Arc::downgrade(source), connect(run, source)?));
        }
        Ok(())
    }
    /// Forgets the sessions after a lost connection; it is unknown which of a
    /// relay's two servers dropped.
    fn lost(&mut self) {
        self.destination = None;
        self.source = None;
    }
    fn destination(&self) -> &RemoteSession {
        &self.destination.as_ref().unwrap().1
    }
    /// The relay source's session, when `run` is a relay.
    fn source(&self, run: &Run) -> Option<&RemoteSession> {
        run.source
            .as_ref()
            .map(|_| &self.source.as_ref().unwrap().1)
    }
}
struct Capacity {
    active: usize,
    limit: usize,
    destinations: HashSet<String>,
}
/// Shared by every server's pool: bounds concurrent files across servers and
/// lets a relay borrow its source server's credentials.
pub(crate) struct Limiter {
    state: Mutex<Capacity>,
    changed: Condvar,
    /// The credentials each connected server's pool holds, by profile id.
    servers: Mutex<HashMap<String, Weak<Credentials>>>,
}
impl Default for Limiter {
    fn default() -> Self {
        Self {
            state: Mutex::new(Capacity {
                active: 0,
                limit: 5,
                destinations: HashSet::new(),
            }),
            changed: Condvar::new(),
            servers: Mutex::default(),
        }
    }
}
struct Permit<'a> {
    limiter: &'a Limiter,
    destination: Option<String>,
    // Progress and conflict callbacks share the reservation on one worker.
    active: Cell<bool>,
}
impl Permit<'_> {
    /// Reserve the destination through a wait without holding a global copy slot.
    fn suspend(&self) {
        if self.active.replace(false) {
            self.limiter.state.lock().unwrap().active -= 1;
            self.limiter.changed.notify_all();
        }
    }

    fn resume(&self, run: &Run) -> Result<()> {
        debug_assert!(!self.active.get());
        self.limiter.wait_for_slot(run, None)?;
        self.active.set(true);
        Ok(())
    }

    fn checkpoint(&self, run: &Run) -> Result<()> {
        if run.paused.load(Ordering::Acquire) {
            self.suspend();
            self.resume(run)?;
        }
        run.check()
    }
}
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut state = self.limiter.state.lock().unwrap();
        if self.active.get() {
            state.active -= 1;
        }
        if let Some(destination) = &self.destination {
            state.destinations.remove(destination);
        }
        self.limiter.changed.notify_all();
    }
}
impl Limiter {
    fn register(&self, access: &Arc<Credentials>) {
        self.servers
            .lock()
            .unwrap()
            .insert(access.profile.id.clone(), Arc::downgrade(access));
    }
    fn unregister(&self, access: &Arc<Credentials>) {
        let mut servers = self.servers.lock().unwrap();
        if servers
            .get(&access.profile.id)
            .is_some_and(|held| held.ptr_eq(&Arc::downgrade(access)))
        {
            servers.remove(&access.profile.id);
        }
    }
    /// The current credentials of a connected server, for a relay's source.
    fn server(&self, id: &str) -> Option<Arc<Credentials>> {
        self.servers
            .lock()
            .unwrap()
            .get(id)
            .and_then(Weak::upgrade)
            .filter(|access| access.current())
    }
    pub(crate) fn set_limit(&self, limit: u8) {
        self.state.lock().unwrap().limit = usize::from(limit.clamp(1, WORKERS as u8));
        self.changed.notify_all();
    }

    // Explorer may call GetData on the UI thread. Never queue behind a
    // transfer that could itself be waiting for user interaction.
    #[cfg(any(windows, test))]
    pub(crate) fn try_stage_drag(&self) -> Result<impl Drop + '_> {
        let mut state = self.state.lock().unwrap();
        anyhow::ensure!(
            state.active < state.limit,
            "All transfer slots are busy. Retry the drag or use Download."
        );
        state.active += 1;
        Ok(Permit {
            limiter: self,
            destination: None,
            active: Cell::new(true),
        })
    }

    fn acquire(&self, run: &Run, destination: Option<String>) -> Result<Permit<'_>> {
        self.wait_for_slot(run, destination.as_deref())?;
        Ok(Permit {
            limiter: self,
            destination,
            active: Cell::new(true),
        })
    }

    /// On resume the caller already owns its destination.
    fn wait_for_slot(&self, run: &Run, destination: Option<&str>) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        loop {
            run.check()?;
            if !run.paused.load(Ordering::Acquire)
                && state.active < state.limit
                && destination.is_none_or(|key| !state.destinations.contains(key))
            {
                state.active += 1;
                if let Some(key) = destination {
                    state.destinations.insert(key.to_owned());
                }
                return Ok(());
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(50))
                .unwrap()
                .0;
        }
    }
}
struct FileMeter {
    done: u64,
    actual: u64,
    emitted: Instant,
}
struct Aggregate {
    files: Vec<FileMeter>,
    done: u64,
    actual: u64,
    emitted: Instant,
}
#[derive(Default)]
pub(crate) struct Options {
    pub policy: Option<ConflictAction>,
    pub desktop_upload: bool,
    /// For a relay: try a direct rsync copy between the servers first.
    /// `Some(true)` replaces existing files that differ; `Some(false)` keeps
    /// them.
    pub direct: Option<bool>,
}

struct Run {
    desktop_upload: bool,
    access: Arc<Credentials>,
    /// A relay's source server.
    source: Option<Arc<Credentials>>,
    /// See `Options::direct`.
    direct: Option<bool>,
    serial: u64,
    job: TransferJob,
    cancel: Arc<AtomicBool>,
    /// Set by the user's explicit cancel before `cancel`: remove the partials
    /// of interrupted files instead of keeping them for a retry.
    discard: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    stop: AtomicBool,
    events: async_channel::Sender<Response>,
    policy: Mutex<Option<ConflictAction>>,
    plan: OnceLock<Arc<TransferPlan>>,
    progress: Mutex<Aggregate>,
    failure: Mutex<Option<String>>,
}
impl Run {
    fn failed(&self, error: &anyhow::Error) {
        if !self.stop.load(Ordering::Relaxed) {
            self.failure
                .lock()
                .unwrap()
                .get_or_insert_with(|| format!("{error:#}"));
        }
        self.stop.store(true, Ordering::Relaxed);
    }
    /// Whether the user cancelled and asked to discard partials. Acquiring
    /// `cancel` makes the `discard` stored before it visible.
    fn discarding(&self) -> bool {
        self.cancel.load(Ordering::Acquire) && self.discard.load(Ordering::Relaxed)
    }
    fn check(&self) -> Result<()> {
        // Disconnecting either server of a relay stops it.
        if self.cancel.load(Ordering::Acquire)
            || !self.access.current()
            || self.source.as_ref().is_some_and(|source| !source.current())
        {
            self.stop.store(true, Ordering::Relaxed);
        }
        if self.stop.load(Ordering::Relaxed) {
            return Err(TransferCancelled.into());
        }
        Ok(())
    }
    fn wait_if_paused(&self) -> Result<()> {
        while self.paused.load(Ordering::Acquire) {
            self.check()?;
            std::thread::sleep(Duration::from_millis(40));
        }
        self.check()
    }

    fn send(&self, update: Update) {
        let _ = self.events.send_blocking(Response {
            epoch: self.access.epoch,
            serial: self.serial,
            update,
        });
    }
    fn file_progress(&self, index: usize, done: u64, actual: u64, status: FileStatus, force: bool) {
        let plan = self.plan.get().unwrap();
        let total = plan.files[index].size;
        let done = done.min(total);
        let mut aggregate = self.progress.lock().unwrap();
        let meter = &mut aggregate.files[index];
        let previous_done = meter.done;
        let done_delta = done.saturating_sub(meter.done);
        let actual_delta = actual.saturating_sub(meter.actual);
        meter.done = done;
        meter.actual = actual;
        let emit_file = force || meter.emitted.elapsed() >= Duration::from_millis(100);
        if emit_file {
            meter.emitted = Instant::now();
        }
        // A restarted file can move backwards; keep the total equal to the sum.
        aggregate.done = aggregate
            .done
            .saturating_add(done_delta)
            .saturating_sub(previous_done.saturating_sub(done));
        aggregate.actual = aggregate.actual.saturating_add(actual_delta);
        // Send while holding this lock so concurrent callbacks cannot publish an
        // older aggregate after a newer one and make progress move backwards.
        if emit_file {
            self.send(Update::TransferFile(
                self.job.id.clone(),
                FileProgress {
                    index,
                    transferred_bytes: done,
                    total_bytes: total,
                    status,
                },
            ));
        }
        if force || aggregate.emitted.elapsed() >= Duration::from_millis(100) {
            aggregate.emitted = Instant::now();
            self.send(Update::Progress(
                self.job.id.clone(),
                aggregate.done,
                plan.total_bytes,
                aggregate.actual,
            ));
        }
    }
    /// Bytes this file has actually sent so far, across copy attempts.
    fn actual(&self, index: usize) -> u64 {
        self.progress.lock().unwrap().files[index].actual
    }
    fn done(&self, index: usize) -> u64 {
        self.progress.lock().unwrap().files[index].done
    }
    /// Waits out the reconnect delay (and any pause), then opens the
    /// sessions the file needs. Failed connection attempts count toward
    /// `attempt`; a failure another attempt cannot fix ends the wait at once.
    fn reconnect(
        &self,
        index: usize,
        attempt: &mut u32,
        sessions: &mut Sessions,
        permit: &Permit<'_>,
    ) -> Result<()> {
        loop {
            permit.suspend();
            *attempt += 1;
            self.state(index, FileStatus::Reconnecting(*attempt));
            let until = Instant::now() + reconnect_delay(*attempt);
            while Instant::now() < until {
                self.check()?;
                std::thread::sleep(Duration::from_millis(50));
            }
            permit.resume(self)?;
            match sessions.open(self) {
                Ok(()) => return Ok(()),
                Err(failure) if !failure.retry || *attempt >= RECONNECT_ATTEMPTS => {
                    return Err(failure.error);
                }
                Err(_) => {}
            }
        }
    }
    fn state(&self, index: usize, status: FileStatus) {
        let (done, actual) = {
            let aggregate = self.progress.lock().unwrap();
            let meter = &aggregate.files[index];
            (meter.done, meter.actual)
        };
        self.file_progress(index, done, actual, status, true);
    }
    fn resolve(
        &self,
        index: usize,
        conflict: &arcnix_core::files::transfer::TransferConflict,
        permit: &Permit<'_>,
    ) -> Result<ConflictAction> {
        self.check()?;
        if let Some(action) = *self.policy.lock().unwrap() {
            return Ok(action);
        }
        permit.suspend();
        self.state(index, FileStatus::Waiting);
        let (reply, answer) = mpsc::channel();
        self.send(Update::TransferConflict(
            self.job.id.clone(),
            conflict.clone(),
            reply,
        ));
        loop {
            self.check()?;
            match answer.recv_timeout(Duration::from_millis(50)) {
                Ok(decision) => {
                    if decision.action == ConflictAction::Cancel {
                        self.stop.store(true, Ordering::Relaxed);
                        return Ok(decision.action);
                    }
                    if decision.scope != ConflictScope::ThisFile {
                        *self.policy.lock().unwrap() = Some(decision.action);
                    }
                    permit.resume(self)?;
                    self.state(index, FileStatus::Running);
                    return Ok(decision.action);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(TransferCancelled.into()),
            }
        }
    }
}
/// The outcome of a direct copy: `Ok(None)` when copied, `Ok(Some(reason))`
/// when it was unavailable and the relay should run instead.
type DirectReply = std::result::Result<Option<String>, String>;

// The coordinator keeps a sender while admitting more files. A dropped task
// must still retire its place in the window, even if its worker unwinds.
type FileResult = std::result::Result<TransferSummary, String>;
struct FileReply(Option<mpsc::Sender<FileResult>>);
impl FileReply {
    fn send(mut self, result: FileResult) {
        let _ = self.0.take().unwrap().send(result);
    }
}
impl Drop for FileReply {
    fn drop(&mut self) {
        if let Some(reply) = self.0.take() {
            let _ = reply.send(Err("Transfer worker stopped".into()));
        }
    }
}

enum Task {
    Plan(
        Arc<Run>,
        mpsc::Sender<std::result::Result<TransferPlan, String>>,
    ),
    Direct(Arc<Run>, mpsc::Sender<DirectReply>),
    File(Arc<Run>, usize, FileReply),
}
impl Task {
    fn run(&self) -> &Arc<Run> {
        match self {
            Self::Plan(run, _) | Self::Direct(run, _) | Self::File(run, ..) => run,
        }
    }
}
pub(crate) struct Pool {
    tx: OnceLock<mpsc::SyncSender<Task>>,
    limiter: Arc<Limiter>,
    generation: Arc<AtomicU64>,
    events: async_channel::Sender<Response>,
    access: Option<Arc<Credentials>>,
}
impl Pool {
    #[cfg(test)]
    pub fn new(events: async_channel::Sender<Response>, generation: Arc<AtomicU64>) -> Self {
        Self::with_limiter(events, generation, Arc::new(Limiter::default()))
    }

    pub fn with_limiter(
        events: async_channel::Sender<Response>,
        generation: Arc<AtomicU64>,
        limiter: Arc<Limiter>,
    ) -> Self {
        Self {
            tx: OnceLock::new(),
            limiter,
            generation,
            events,
            access: None,
        }
    }

    fn start_workers(&self) -> mpsc::SyncSender<Task> {
        let (tx, rx) = mpsc::sync_channel::<Task>(WORKERS * 2);
        let rx = Arc::new(Mutex::new(rx));
        for _ in 0..WORKERS {
            let (rx, limiter) = (rx.clone(), self.limiter.clone());
            std::thread::spawn(move || {
                let mut sessions = Sessions::default();
                loop {
                    sessions.drop_stale();
                    let task = match rx.lock().unwrap().recv_timeout(Duration::from_millis(50)) {
                        Ok(task) => task,
                        // An idle thread closes its relay source session, so
                        // pools do not hold idle connections to other servers.
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            sessions.source = None;
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    let run = task.run();
                    // Reconnect attempts for this task's file, shared by the
                    // first connection and the copy below.
                    let mut attempt = 0;
                    let result = (|| -> Result<Permit<'_>> {
                        let destination = match &task {
                            Task::File(run, index, _) => {
                                let file = &run.plan.get().unwrap().files[*index];
                                Some(if run.job.direction == TransferDirection::Upload {
                                    format!("{}:{}", run.job.server_id, file.remote_path)
                                } else {
                                    let path = file.local_path.to_string_lossy().into_owned();
                                    #[cfg(windows)]
                                    let path = path.replace('/', "\\").to_lowercase();
                                    format!("local:{path}")
                                })
                            }
                            _ => None,
                        };
                        let permit = limiter.acquire(run, destination)?;
                        if let Err(failure) = sessions.open(run) {
                            // A file waits out an outage like a copy that lost
                            // its connection, instead of failing the whole job.
                            match &task {
                                Task::File(_, index, _) if failure.retry => {
                                    run.reconnect(*index, &mut attempt, &mut sessions, &permit)?
                                }
                                _ => return Err(failure.error),
                            }
                        }
                        Ok(permit)
                    })();
                    let permit = match result {
                        Ok(permit) => permit,
                        Err(error) => {
                            match task {
                                Task::Plan(_, reply) => {
                                    let _ = reply.send(Err(format!("{error:#}")));
                                }
                                Task::Direct(_, reply) => {
                                    let _ = reply.send(Err(format!("{error:#}")));
                                }
                                Task::File(run, index, reply) => {
                                    let status = if run.stop.load(Ordering::Relaxed) {
                                        FileStatus::Cancelled
                                    } else {
                                        FileStatus::Failed(format!("{error:#}"))
                                    };
                                    run.state(index, status);
                                    run.failed(&error);
                                    reply.send(Err(format!("{error:#}")));
                                }
                            }
                            continue;
                        }
                    };
                    match task {
                        Task::Plan(run, reply) => {
                            let remote = sessions.destination();
                            let result = (|| match (&run.job.relay, sessions.source(&run)) {
                                (Some(relay), Some(source)) => remote.plan_relay(
                                    source,
                                    relay,
                                    &run.job.remote_path,
                                    &run.stop,
                                ),
                                _ => {
                                    if run.desktop_upload {
                                        remote
                                            .ensure_desktop_upload_parent(&run.job.remote_path)?;
                                    }
                                    remote.plan_transfer(
                                        run.job.direction,
                                        &run.job.local_path,
                                        &run.job.remote_path,
                                        &run.stop,
                                    )
                                }
                            })();
                            if result.is_err() {
                                sessions.lost();
                            }
                            let _ = reply.send(result.map_err(|error| format!("{error:#}")));
                        }
                        Task::Direct(run, reply) => {
                            let result = direct_copy(&run, &sessions);
                            // A check that failed on a lost connection comes back as
                            // unavailable; the relay that follows reconnects. An rsync
                            // error leaves both sessions usable.
                            if match &result {
                                Ok(DirectCopy::Copied) => false,
                                Ok(DirectCopy::Unavailable(_)) => true,
                                Err(error) => {
                                    arcnix_core::connection::transport_error::is_connection_error(
                                        error,
                                    )
                                }
                            } {
                                sessions.lost();
                            }
                            let _ = reply.send(match result {
                                Ok(DirectCopy::Copied) => Ok(None),
                                Ok(DirectCopy::Unavailable(reason)) => Ok(Some(reason)),
                                Err(error) => Err(format!("{error:#}")),
                            });
                        }
                        Task::File(run, index, reply) => {
                            run.state(index, FileStatus::Running);
                            let file = &run.plan.get().unwrap().files[index];
                            let mut furthest_loss = 0;
                            // A conflict decision from an interrupted attempt answers
                            // the same question when the retry asks it again.
                            let mut decided = None;
                            let result = loop {
                                let base = run.actual(index);
                                let mut progress = |done, _, actual| {
                                    run.file_progress(
                                        index,
                                        done,
                                        base + actual,
                                        FileStatus::Running,
                                        false,
                                    );
                                    // The copy checks the stop flag before writing the next
                                    // block.
                                    let _ = permit.checkpoint(&run);
                                };
                                let mut on_conflict = |conflict: &_| {
                                    if let Some((previous, action)) = &decided
                                        && previous == conflict
                                    {
                                        return Ok(*action);
                                    }
                                    let action = run.resolve(index, conflict, &permit)?;
                                    decided = Some((conflict.clone(), action));
                                    Ok(action)
                                };
                                let remote = sessions.destination();
                                let result = match sessions.source(&run) {
                                    Some(source) => remote.relay_planned_file(
                                        source,
                                        file,
                                        &run.stop,
                                        &mut progress,
                                        &mut on_conflict,
                                    ),
                                    None => remote.copy_planned_file(
                                        run.job.direction,
                                        file,
                                        &run.stop,
                                        &mut progress,
                                        &mut on_conflict,
                                    ),
                                };
                                let Err(error) = &result else { break result };
                                if run.stop.load(Ordering::Relaxed)
                                    || !arcnix_core::connection::transport_error::is_connection_error(error)
                                {
                                    break result;
                                }
                                // Large files resume from their partial on the new session.
                                // Only progress past the furthest loss restores attempts,
                                // so a connection failing behind it cannot retry forever.
                                let done = run.done(index);
                                if done > furthest_loss {
                                    attempt = 0;
                                    furthest_loss = done;
                                }
                                if attempt >= RECONNECT_ATTEMPTS {
                                    break result;
                                }
                                sessions.lost();
                                match run.reconnect(index, &mut attempt, &mut sessions, &permit) {
                                    Ok(()) => run.state(index, FileStatus::Running),
                                    Err(error) => break Err(error),
                                }
                            };
                            match &result {
                                Ok(summary) if summary.skipped_files > 0 => run.file_progress(
                                    index,
                                    file.size,
                                    0,
                                    FileStatus::Skipped,
                                    true,
                                ),
                                Ok(_) => run.file_progress(
                                    index,
                                    file.size,
                                    run.actual(index),
                                    FileStatus::Completed,
                                    true,
                                ),
                                Err(error) => {
                                    let status = if run.stop.load(Ordering::Relaxed) {
                                        FileStatus::Cancelled
                                    } else {
                                        FileStatus::Failed(format!("{error:#}"))
                                    };
                                    // A partial survives a cancel for the next attempt
                                    // unless the user asked to discard it. Partials of
                                    // uploads and relays live on the destination, which
                                    // may still be reachable after a relay lost only
                                    // its source.
                                    if run.discarding() {
                                        if let Some((_, remote)) = &sessions.destination {
                                            let _ = remote
                                                .discard_planned_partial(run.job.direction, file);
                                        } else if run.job.direction == TransferDirection::Upload {
                                            if let Ok(remote) = open_session(&run.access, || Ok(()))
                                            {
                                                let _ = remote.discard_planned_partial(
                                                    run.job.direction,
                                                    file,
                                                );
                                            }
                                        } else {
                                            let _ = RemoteSession::discard_disconnected_download(
                                                &run.access.profile,
                                                &run.access.fingerprint,
                                                file,
                                            );
                                        }
                                    }
                                    run.state(index, status);
                                    run.failed(error);
                                    sessions.lost();
                                }
                            }
                            reply.send(result.map_err(|error| format!("{error:#}")));
                        }
                    }
                    drop(permit);
                }
            });
        }
        tx
    }
    pub fn attach(
        &mut self,
        epoch: u64,
        profile: ServerProfile,
        fingerprint: String,
        secret: Zeroizing<String>,
    ) {
        self.reset();
        let access = Arc::new(Credentials {
            epoch,
            generation: self.generation.clone(),
            profile,
            fingerprint,
            secret,
            revoked: AtomicBool::new(false),
        });
        self.limiter.register(&access);
        self.access = Some(access);
    }
    /// Drops the pool's credentials without stopping running transfers: they
    /// keep their own sessions and reconnect after an outage, and the secret is
    /// zeroized when the last of them ends. New transfers, and new relays from
    /// this server, are refused.
    pub fn release(&mut self) {
        if let Some(access) = self.access.take() {
            self.limiter.unregister(&access);
        }
    }
    pub fn reset(&mut self) {
        if let Some(access) = self.access.take() {
            self.limiter.unregister(&access);
            access.revoked.store(true, Ordering::Release);
        }
    }
    #[cfg(test)]
    pub fn set_limit(&self, limit: u8) {
        self.limiter.set_limit(limit);
    }
    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &self,
        epoch: u64,
        serial: u64,
        job: TransferJob,
        cancel: Arc<AtomicBool>,
        discard: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
        options: Options,
    ) {
        let access = self.access.as_ref().filter(|access| {
            access.epoch == epoch
                && access.profile.id == job.server_id
                && epoch == self.generation.load(Ordering::Acquire)
        });
        let refuse = |job: TransferJob, message: &str| {
            let _ = self.events.send_blocking(Response {
                epoch,
                serial,
                update: Update::Finished(job.id, Err(message.into())),
            });
        };
        let Some(access) = access.cloned() else {
            let message = if self
                .access
                .as_ref()
                .is_some_and(|access| access.profile.id != job.server_id)
            {
                "服务器会话已变化，拒绝传输"
            } else {
                "连接已断开，请重新连接后重试"
            };
            return refuse(job, message);
        };
        let source = match &job.relay {
            None => None,
            Some(RelaySource { server_id, .. }) if *server_id == job.server_id => {
                return refuse(job, "源服务器和目标服务器相同，请使用复制");
            }
            Some(RelaySource { server_id, .. }) => match self.limiter.server(server_id) {
                Some(source) => Some(source),
                None => return refuse(job, "源服务器未连接，请连接后重试"),
            },
        };
        let run = Arc::new(Run {
            access,
            direct: options.direct.filter(|_| source.is_some()),
            source,
            serial,
            job,
            cancel,
            discard,
            paused,
            stop: AtomicBool::new(false),
            events: self.events.clone(),
            desktop_upload: options.desktop_upload,
            policy: Mutex::new(options.policy),
            plan: OnceLock::new(),
            progress: Mutex::new(Aggregate {
                files: Vec::new(),
                done: 0,
                actual: 0,
                emitted: Instant::now(),
            }),
            failure: Mutex::new(None),
        });
        let tx = self.tx.get_or_init(|| self.start_workers()).clone();
        let limiter = self.limiter.clone();
        std::thread::spawn(move || {
            let result = run_job(&tx, &run, &limiter);
            run.send(Update::Finished(
                run.job.id.clone(),
                result.map_err(|error| format!("{error:#}")),
            ));
        });
    }
}
fn enqueue(tx: &mpsc::SyncSender<Task>, mut task: Task) -> Result<()> {
    loop {
        task.run().check()?;
        match tx.try_send(task) {
            Ok(()) => return Ok(()),
            Err(mpsc::TrySendError::Full(returned)) => {
                task = returned;
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => anyhow::bail!("Transfer workers stopped"),
        }
    }
}
/// Copies a relay's source straight from its server with rsync. Progress
/// counts the bytes rsync reports, without a file list.
fn direct_copy(run: &Run, sessions: &Sessions) -> Result<DirectCopy> {
    let (Some(relay), Some(source), Some(access), Some(replace)) = (
        &run.job.relay,
        sessions.source(run),
        &run.source,
        run.direct,
    ) else {
        return Ok(DirectCopy::Unavailable("Not a relay".into()));
    };
    // The job copies the source's name into the destination's folder.
    let (folder, name) = run.job.remote_path.rsplit_once('/').unwrap_or_default();
    if relay.path.rsplit('/').next() != Some(name) {
        return Ok(DirectCopy::Unavailable(
            "The destination name differs from the source".into(),
        ));
    }
    let folder = if folder.is_empty() { "/" } else { folder };
    let mut emitted: Option<Instant> = None;
    let mut copied = 0;
    let result = sessions.destination().direct_copy(
        source,
        &access.profile,
        relay,
        folder,
        replace,
        &run.stop,
        |done, total| {
            copied = done;
            if emitted.is_none_or(|at| at.elapsed() >= Duration::from_millis(100)) {
                emitted = Some(Instant::now());
                run.send(Update::Progress(run.job.id.clone(), done, total, done));
            }
        },
    );
    // The last progress line may have been throttled away.
    if matches!(result, Ok(DirectCopy::Copied)) {
        run.send(Update::Progress(run.job.id.clone(), copied, copied, copied));
    }
    result
}

/// Runs a direct copy when the job asks for one. Returns whether it copied
/// everything; otherwise the caller relays.
fn try_direct(tx: &mpsc::SyncSender<Task>, run: &Arc<Run>) -> Result<bool> {
    if run.direct.is_none() {
        return Ok(false);
    }
    let (reply, answer) = mpsc::channel();
    enqueue(tx, Task::Direct(run.clone(), reply))?;
    let outcome = loop {
        let _ = run.check(); // Propagate cancellation to the copy.
        match answer.recv_timeout(Duration::from_millis(50)) {
            Ok(result) => break result.map_err(anyhow::Error::msg)?,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("Transfer workers stopped"),
        }
    };
    run.check()?;
    match outcome {
        None => Ok(true),
        Some(reason) => {
            run.send(Update::TransferNotice(run.job.id.clone(), reason));
            Ok(false)
        }
    }
}

fn run_job(tx: &mpsc::SyncSender<Task>, run: &Arc<Run>, limiter: &Limiter) -> Result<()> {
    if try_direct(tx, run)? {
        return Ok(());
    }
    let (reply, answer) = mpsc::channel();
    enqueue(tx, Task::Plan(run.clone(), reply))?;
    let plan = loop {
        let _ = run.check(); // Propagate cancellation to a scan already in flight.
        match answer.recv_timeout(Duration::from_millis(50)) {
            Ok(result) => break result.map_err(anyhow::Error::msg)?,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("Transfer planner stopped"),
        }
    };
    run.wait_if_paused()?;
    run.progress.lock().unwrap().files = plan
        .files
        .iter()
        .map(|_| FileMeter {
            done: 0,
            actual: 0,
            emitted: Instant::now(),
        })
        .collect();
    let plan = Arc::new(plan);
    run.send(Update::TransferPlan(run.job.id.clone(), plan.clone()));
    let count = plan.files.len();
    let total = plan.total_bytes;
    let _ = run.plan.set(plan);
    run.send(Update::Progress(run.job.id.clone(), 0, total, 0));
    let summary = copy_files(tx, run, limiter, count)?;
    run.send(Update::TransferReport(run.job.id.clone(), summary));
    Ok(())
}

fn copy_files(
    tx: &mpsc::SyncSender<Task>,
    run: &Arc<Run>,
    limiter: &Limiter,
    count: usize,
) -> Result<TransferSummary> {
    // Keep at most one window of outstanding files per job. Suspended files
    // still occupy this window, so unanswered conflicts cannot flood the UI.
    let (reply, answer) = mpsc::channel();
    let mut next = 0;
    let mut outstanding = 0;
    let mut failure = None;
    let mut summary = TransferSummary::default();
    loop {
        let limit = limiter.state.lock().unwrap().limit;
        while next < count && outstanding < limit && failure.is_none() {
            let task = Task::File(run.clone(), next, FileReply(Some(reply.clone())));
            // Enqueue failure drops the task, which also produces a reply.
            outstanding += 1;
            if let Err(error) = enqueue(tx, task) {
                failure = Some(error.to_string());
                break;
            }
            next += 1;
        }
        if outstanding == 0 {
            break;
        }
        let _ = run.check();
        match answer.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(report)) => {
                outstanding -= 1;
                summary.transferred_files += report.transferred_files;
                summary.skipped_files += report.skipped_files;
            }
            Ok(Err(error)) => {
                outstanding -= 1;
                if failure.is_none() {
                    failure = Some(error);
                }
                run.stop.store(true, Ordering::Relaxed);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("Transfer workers stopped"),
        }
    }
    if let Some(error) = run.failure.lock().unwrap().clone().or(failure) {
        return Err(anyhow::Error::msg(error));
    }
    run.check()?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(server: &str, local: &str, remote: &str, relay: Option<(&str, &str)>) -> TransferJob {
        TransferJob {
            id: arcnix_core::config::model::new_id(),
            server_id: server.into(),
            direction: TransferDirection::Upload,
            local_path: local.into(),
            remote_path: remote.into(),
            total_bytes: 0,
            transferred_bytes: 0,
            status: arcnix_core::config::model::TransferStatus::Queued,
            relay: relay.map(|(server_id, path)| RelaySource {
                server_id: server_id.into(),
                path: path.into(),
            }),
        }
    }

    #[test]
    fn drag_staging_shares_global_capacity_without_waiting() -> Result<()> {
        let limiter = Limiter::default();
        limiter.set_limit(1);
        let (run, _events) = test_run("a");
        let normal = limiter.acquire(&run, None)?;
        assert!(limiter.try_stage_drag().is_err());
        drop(normal);
        let drag = limiter.try_stage_drag()?;
        assert!(limiter.try_stage_drag().is_err());
        drop(drag);
        assert_eq!(limiter.state.lock().unwrap().active, 0);
        Ok(())
    }

    #[test]
    fn waiting_files_yield_capacity_but_keep_their_destination() -> Result<()> {
        let limiter = Limiter::default();
        limiter.set_limit(1);
        for reason in ["pause", "conflict", "reconnect"] {
            let (run, events) = test_run("a");
            let (other, _) = test_run("b");
            let permit = limiter.acquire(&run, Some("a:/file".into()))?;
            std::thread::scope(|scope| -> Result<()> {
                let first = &run;
                let worker = scope.spawn(move || -> Result<()> {
                    match reason {
                        "pause" => {
                            first.paused.store(true, Ordering::Release);
                            permit.checkpoint(first)
                        }
                        "conflict" => {
                            let conflict = arcnix_core::files::transfer::TransferConflict {
                                direction: TransferDirection::Upload,
                                source_path: "file".into(),
                                destination_path: "/file".into(),
                                source_size: 1,
                                destination_size: 2,
                                source_modified: None,
                                destination_modified: None,
                            };
                            first.resolve(0, &conflict, &permit).map(|_| ())
                        }
                        _ => first.reconnect(0, &mut 0, &mut Sessions::default(), &permit),
                    }
                });
                let (state, timeout) = limiter
                    .changed
                    .wait_timeout_while(
                        limiter.state.lock().unwrap(),
                        Duration::from_secs(1),
                        |s| s.active != 0,
                    )
                    .unwrap();
                if timeout.timed_out() {
                    run.cancel.store(true, Ordering::Release);
                    drop(state);
                    anyhow::bail!("{reason} held the last copy slot");
                }
                let reserved = state.destinations.contains("a:/file");
                drop(state);
                let second = limiter.acquire(&other, Some("b:/file".into()))?;
                // Cancelling a suspended file must not retire the other job's slot.
                run.cancel.store(true, Ordering::Release);
                let result = worker.join().unwrap();
                assert!(reserved);
                assert!(result.unwrap_err().is::<TransferCancelled>());
                assert_eq!(limiter.state.lock().unwrap().active, 1);
                assert!(
                    !limiter
                        .state
                        .lock()
                        .unwrap()
                        .destinations
                        .contains("a:/file")
                );
                drop(second);
                drop(events);
                Ok(())
            })?;
            assert_eq!(limiter.state.lock().unwrap().active, 0);
            assert!(limiter.state.lock().unwrap().destinations.is_empty());
        }
        Ok(())
    }

    fn test_run(server: &str) -> (Arc<Run>, async_channel::Receiver<Response>) {
        let (events, rx) = async_channel::bounded(16);
        let plan = TransferPlan {
            files: vec![arcnix_core::files::transfer::PlannedFile {
                relative_path: "file".into(),
                local_path: "file".into(),
                remote_path: "/file".into(),
                size: 1,
                source_modified: None,
                relay: None,
            }],
            total_bytes: 1,
            is_directory: false,
            merged_directory: false,
        };
        let run = Run {
            access: Arc::new(Credentials {
                epoch: 1,
                generation: Arc::new(AtomicU64::new(1)),
                profile: ServerProfile::default(),
                fingerprint: String::new(),
                secret: Zeroizing::new(String::new()),
                revoked: AtomicBool::new(false),
            }),
            desktop_upload: false,
            direct: None,
            source: None,
            serial: 1,
            job: job(server, "file", "/file", None),
            cancel: Arc::default(),
            discard: Arc::default(),
            paused: Arc::default(),
            stop: AtomicBool::new(false),
            events,
            policy: Mutex::default(),
            plan: OnceLock::from(Arc::new(plan)),
            progress: Mutex::new(Aggregate {
                files: vec![FileMeter {
                    done: 0,
                    actual: 0,
                    emitted: Instant::now(),
                }],
                done: 0,
                actual: 0,
                emitted: Instant::now(),
            }),
            failure: Mutex::default(),
        };
        (Arc::new(run), rx)
    }

    #[test]
    fn resuming_retakes_exactly_one_slot() -> Result<()> {
        let limiter = Limiter::default();
        limiter.set_limit(1);
        let (run, _) = test_run("a");
        let permit = limiter.acquire(&run, Some("a:/file".into()))?;
        permit.suspend();
        permit.resume(&run)?;
        assert_eq!(limiter.state.lock().unwrap().active, 1);
        drop(permit);
        assert_eq!(limiter.state.lock().unwrap().active, 0);
        Ok(())
    }

    #[test]
    fn job_refills_its_window_as_files_finish_and_handles_lost_replies() -> Result<()> {
        let limiter = Limiter::default();
        limiter.set_limit(2);
        let (run, _) = test_run("a");
        let (tx, rx) = mpsc::sync_channel(8);
        std::thread::scope(|scope| -> Result<()> {
            let task = scope.spawn(|| copy_files(&tx, &run, &limiter, 4));
            let file = || match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
                Task::File(_, index, reply) => (index, reply),
                _ => unreachable!(),
            };
            let (i, first) = file();
            let (j, second) = file();
            assert_eq!((i, j), (0, 1));
            assert!(rx.try_recv().is_err());
            second.send(Ok(TransferSummary::default()));
            let (k, third) = file();
            assert_eq!(k, 2);
            drop(third);
            first.send(Ok(TransferSummary::default()));
            assert!(
                task.join()
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .contains("worker stopped")
            );
            assert!(rx.try_recv().is_err());
            Ok(())
        })
    }

    #[test]
    fn relays_overlap_on_both_servers_but_never_on_a_local_path() {
        let relay = job("b", "", "/backup/site", Some(("a", "/srv/site")));
        // Writing into the relay's source, or reading its destination.
        assert!(overlap(
            &relay,
            &job("a", "/tmp/x", "/srv/site/index.html", None)
        ));
        assert!(overlap(&relay, &job("b", "/tmp/x", "/backup", None)));
        assert!(overlap(
            &relay,
            &job("c", "", "/srv/site", Some(("b", "/backup/site/a")))
        ));
        // The empty local path of a relay matches no local path.
        assert!(!overlap(&relay, &job("c", "/tmp/x", "/srv/site", None)));
        assert!(!overlap(
            &relay,
            &job("c", "", "/elsewhere", Some(("d", "/srv/site")))
        ));
        assert!(!overlap(&relay, &job("a", "/tmp/x", "/srv/sites", None)));
        // Ordinary transfers still overlap on local paths.
        assert!(overlap(
            &job("a", "/tmp/x", "/one", None),
            &job("b", "/tmp/x/y", "/two", None)
        ));
    }
}
