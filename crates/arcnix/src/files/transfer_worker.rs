//! A bounded pool of independent SSH sessions, shared by uploads and downloads.
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

use anyhow::Result;
use arcnix_core::file_capabilities::FileTransfers;
use arcnix_core::remote::{PendingConnection, RemoteSession, TransferCancelled};
use arcnix_core::transfer::{
    ConflictAction, FileProgress, FileStatus, TransferPlan, TransferSummary,
};
use arcnix_core::{ServerProfile, TransferDirection, TransferJob};
use zeroize::Zeroizing;

use crate::worker::{ConflictScope, Response, Update};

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
    local_overlap
        || (left.server_id == right.server_id
            && remote_overlap(&left.remote_path, &right.remote_path))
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

fn connect(run: &Run) -> std::result::Result<RemoteSession, ConnectFailure> {
    let permanent = |error| ConnectFailure {
        error,
        retry: false,
    };
    let access = &run.access;
    // Network failures (refused, unreachable, DNS, handshake) are I/O or
    // transport errors; a host key mismatch is neither.
    let pending = PendingConnection::open_for_known_host(&access.profile, &access.fingerprint)
        .map_err(|error| ConnectFailure {
            retry: error.chain().any(|cause| cause.is::<std::io::Error>())
                || arcnix_core::transport_error::is_connection_error(&error),
            error,
        })?;
    run.check().map_err(permanent)?;
    let remote = pending
        .authenticate(&access.secret, &access.fingerprint)
        .map_err(|error| ConnectFailure {
            retry: arcnix_core::transport_error::is_connection_error(&error),
            error,
        })?;
    if !remote.sftp_available() {
        return Err(permanent(anyhow::anyhow!(
            "SFTP is unavailable for this connection"
        )));
    }
    run.check().map_err(permanent)?;
    Ok(remote)
}
struct Credentials {
    epoch: u64,
    profile: ServerProfile,
    fingerprint: String,
    secret: Zeroizing<String>,
    revoked: AtomicBool,
}
struct Capacity {
    active: usize,
    limit: usize,
    destinations: HashSet<String>,
}
pub(crate) struct Limiter {
    state: Mutex<Capacity>,
    changed: Condvar,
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
        }
    }
}
struct Permit<'a> {
    limiter: &'a Limiter,
    destination: Option<String>,
}
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut state = self.limiter.state.lock().unwrap();
        state.active -= 1;
        if let Some(destination) = &self.destination {
            state.destinations.remove(destination);
        }
        self.limiter.changed.notify_all();
    }
}
impl Limiter {
    pub(crate) fn set_limit(&self, limit: u8) {
        self.state.lock().unwrap().limit = usize::from(limit.clamp(1, WORKERS as u8));
        self.changed.notify_all();
    }

    fn acquire(&self, run: &Run, destination: Option<String>) -> Result<Permit<'_>> {
        let mut state = self.state.lock().unwrap();
        loop {
            run.check()?;
            if state.active < state.limit
                && destination
                    .as_ref()
                    .is_none_or(|key| !state.destinations.contains(key))
            {
                state.active += 1;
                if let Some(key) = &destination {
                    state.destinations.insert(key.clone());
                }
                return Ok(Permit {
                    limiter: self,
                    destination,
                });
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
}

struct Run {
    desktop_upload: bool,
    access: Arc<Credentials>,
    serial: u64,
    job: TransferJob,
    cancel: Arc<AtomicBool>,
    /// Set by the user's explicit cancel before `cancel`: remove the partials
    /// of interrupted files instead of keeping them for a retry.
    discard: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    stop: AtomicBool,
    generation: Arc<AtomicU64>,
    events: async_channel::Sender<Response>,
    policy: Mutex<Option<ConflictAction>>,
    plan: OnceLock<TransferPlan>,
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
        if self.cancel.load(Ordering::Acquire)
            || self.access.epoch != self.generation.load(Ordering::Acquire)
            || self.access.revoked.load(Ordering::Acquire)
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
    /// Waits out the reconnect delay (and any pause), then opens a new
    /// session. Failed connection attempts count toward `attempt`; a failure
    /// another attempt cannot fix ends the wait at once.
    fn reconnect(&self, index: usize, attempt: &mut u32) -> Result<RemoteSession> {
        loop {
            *attempt += 1;
            self.state(index, FileStatus::Reconnecting(*attempt));
            let until = Instant::now() + reconnect_delay(*attempt);
            while Instant::now() < until {
                self.check()?;
                std::thread::sleep(Duration::from_millis(50));
            }
            self.wait_if_paused()?;
            match connect(self) {
                Ok(remote) => return Ok(remote),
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
        conflict: &arcnix_core::transfer::TransferConflict,
    ) -> Result<ConflictAction> {
        self.check()?;
        if let Some(action) = *self.policy.lock().unwrap() {
            return Ok(action);
        }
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
                    } else if decision.scope != ConflictScope::ThisFile {
                        *self.policy.lock().unwrap() = Some(decision.action);
                    }
                    self.state(index, FileStatus::Running);
                    return Ok(decision.action);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(TransferCancelled.into()),
            }
        }
    }
}
enum Task {
    Plan(
        Arc<Run>,
        mpsc::Sender<std::result::Result<TransferPlan, String>>,
    ),
    File(
        Arc<Run>,
        usize,
        mpsc::Sender<std::result::Result<TransferSummary, String>>,
    ),
}
impl Task {
    fn run(&self) -> &Arc<Run> {
        match self {
            Self::Plan(run, _) | Self::File(run, ..) => run,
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
            let (rx, limiter, generation) =
                (rx.clone(), self.limiter.clone(), self.generation.clone());
            std::thread::spawn(move || {
                let mut connection: Option<(Weak<Credentials>, RemoteSession)> = None;
                loop {
                    if connection.as_ref().is_some_and(|(access, _)| {
                        access.upgrade().is_none_or(|access| {
                            access.epoch != generation.load(Ordering::Acquire)
                                || access.revoked.load(Ordering::Acquire)
                        })
                    }) {
                        connection = None;
                    }
                    let task = match rx.lock().unwrap().recv_timeout(Duration::from_millis(50)) {
                        Ok(task) => task,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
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
                        run.wait_if_paused()?;
                        let permit = limiter.acquire(run, destination)?;
                        if connection
                            .as_ref()
                            .is_none_or(|(access, _)| !access.ptr_eq(&Arc::downgrade(&run.access)))
                        {
                            connection = None;
                            let remote = match connect(run) {
                                Ok(remote) => remote,
                                // A file waits out an outage like a copy that lost
                                // its connection, instead of failing the whole job.
                                Err(failure) => match &task {
                                    Task::File(_, index, _) if failure.retry => {
                                        run.reconnect(*index, &mut attempt)?
                                    }
                                    _ => return Err(failure.error),
                                },
                            };
                            connection = Some((Arc::downgrade(&run.access), remote));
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
                                Task::File(run, index, reply) => {
                                    let status = if run.stop.load(Ordering::Relaxed) {
                                        FileStatus::Cancelled
                                    } else {
                                        FileStatus::Failed(format!("{error:#}"))
                                    };
                                    run.state(index, status);
                                    run.failed(&error);
                                    let _ = reply.send(Err(format!("{error:#}")));
                                }
                            }
                            continue;
                        }
                    };
                    let remote = &connection.as_ref().unwrap().1;
                    match task {
                        Task::Plan(run, reply) => {
                            let result = (|| {
                                if run.desktop_upload {
                                    remote.ensure_desktop_upload_parent(&run.job.remote_path)?;
                                }
                                remote.plan_transfer(
                                    run.job.direction,
                                    &run.job.local_path,
                                    &run.job.remote_path,
                                    &run.stop,
                                )
                            })();
                            if result.is_err() {
                                connection = None;
                            }
                            let _ = reply.send(result.map_err(|error| format!("{error:#}")));
                        }
                        Task::File(run, index, reply) => {
                            run.state(index, FileStatus::Running);
                            let file = &run.plan.get().unwrap().files[index];
                            let mut remote = remote;
                            let mut furthest_loss = 0;
                            // A conflict decision from an interrupted attempt answers
                            // the same question when the retry asks it again.
                            let mut decided = None;
                            let result = loop {
                                let base = run.actual(index);
                                let result = remote.copy_planned_file(
                                    run.job.direction,
                                    file,
                                    &run.stop,
                                    &mut |done, _, actual| {
                                        run.file_progress(
                                            index,
                                            done,
                                            base + actual,
                                            FileStatus::Running,
                                            false,
                                        );
                                        // The copy checks the stop flag before writing the next
                                        // block.
                                        let _ = run.wait_if_paused();
                                    },
                                    &mut |conflict| {
                                        if let Some((previous, action)) = &decided
                                            && previous == conflict
                                        {
                                            return Ok(*action);
                                        }
                                        let action = run.resolve(index, conflict)?;
                                        decided = Some((conflict.clone(), action));
                                        Ok(action)
                                    },
                                );
                                let Err(error) = &result else { break result };
                                if run.stop.load(Ordering::Relaxed)
                                    || !arcnix_core::transport_error::is_connection_error(error)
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
                                connection = None;
                                match run.reconnect(index, &mut attempt) {
                                    Ok(session) => {
                                        connection = Some((Arc::downgrade(&run.access), session));
                                        remote = &connection.as_ref().unwrap().1;
                                        run.state(index, FileStatus::Running);
                                    }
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
                                    // unless the user asked to discard it.
                                    if run.discarding() {
                                        if let Some((_, remote)) = &connection {
                                            let _ = remote
                                                .discard_planned_partial(run.job.direction, file);
                                        } else if run.job.direction == TransferDirection::Download {
                                            let _ = RemoteSession::discard_disconnected_download(
                                                &run.access.profile,
                                                &run.access.fingerprint,
                                                file,
                                            );
                                        }
                                    }
                                    run.state(index, status);
                                    run.failed(error);
                                    connection = None;
                                }
                            }
                            let _ = reply.send(result.map_err(|error| format!("{error:#}")));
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
        self.access = Some(Arc::new(Credentials {
            epoch,
            profile,
            fingerprint,
            secret,
            revoked: AtomicBool::new(false),
        }));
    }
    /// Drops the pool's credentials without stopping running transfers: they
    /// keep their own sessions and reconnect after an outage, and the secret is
    /// zeroized when the last of them ends. New transfers are refused.
    pub fn release(&mut self) {
        self.access = None;
    }
    pub fn reset(&mut self) {
        if let Some(access) = self.access.take() {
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
            let _ = self.events.send_blocking(Response {
                epoch,
                serial,
                update: Update::Finished(job.id, Err(message.into())),
            });
            return;
        };
        let run = Arc::new(Run {
            access,
            serial,
            job,
            cancel,
            discard,
            paused,
            stop: AtomicBool::new(false),
            generation: self.generation.clone(),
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
        std::thread::spawn(move || {
            let result = run_job(&tx, &run);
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
fn run_job(tx: &mpsc::SyncSender<Task>, run: &Arc<Run>) -> Result<()> {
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
    run.send(Update::TransferPlan(run.job.id.clone(), plan.clone()));
    let count = plan.files.len();
    let total = plan.total_bytes;
    let _ = run.plan.set(plan);
    run.send(Update::Progress(run.job.id.clone(), 0, total, 0));
    let (reply, answer) = mpsc::channel();
    let mut submitted = 0;
    let mut failure = None;
    for index in 0..count {
        if let Err(error) = enqueue(tx, Task::File(run.clone(), index, reply.clone())) {
            failure = Some(error.to_string());
            break;
        }
        submitted += 1;
    }
    drop(reply);
    let mut summary = TransferSummary::default();
    while submitted > 0 {
        let _ = run.check();
        match answer.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(report)) => {
                submitted -= 1;
                summary.transferred_files += report.transferred_files;
                summary.skipped_files += report.skipped_files;
            }
            Ok(Err(error)) => {
                submitted -= 1;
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
    run.send(Update::TransferReport(run.job.id.clone(), summary));
    Ok(())
}
