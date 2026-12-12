//! Real SFTP transfers verify the pool's global file limit and cancellation.
use std::collections::HashSet;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use arcnix_core::config::model::{
    ServerProfile, TransferDirection, TransferJob, TransferStatus, new_id,
};
use arcnix_core::connection::remote::{PendingConnection, RemoteSession};
use arcnix_core::files::transfer::{ConflictAction, FileProgress, FileStatus};
use zeroize::Zeroizing;

use crate::transfer_worker::Pool;
use crate::worker::{ConflictDecision, ConflictScope, Response, Update};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("arcnix-transfer-pool-{}", new_id()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn receive_until(
    events: &async_channel::Receiver<Response>,
    deadline: Instant,
) -> Result<Option<Response>> {
    loop {
        match events.try_recv() {
            Ok(response) => return Ok(Some(response)),
            Err(async_channel::TryRecvError::Closed) => bail!("transfer event channel closed"),
            Err(async_channel::TryRecvError::Empty) if Instant::now() >= deadline => {
                return Ok(None);
            }
            Err(async_channel::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

fn receive(events: &async_channel::Receiver<Response>) -> Result<Response> {
    receive_until(events, Instant::now() + Duration::from_secs(15))?
        .context("transfer event timed out")
}

fn job(profile: &ServerProfile, local: &Path, remote: &str) -> TransferJob {
    TransferJob {
        id: new_id(),
        server_id: profile.id.clone(),
        direction: TransferDirection::Upload,
        local_path: local.to_owned(),
        remote_path: remote.to_owned(),
        total_bytes: 0,
        transferred_bytes: 0,
        status: TransferStatus::Queued,
        relay: None,
    }
}

fn track(
    progress: FileProgress,
    active: &mut HashSet<usize>,
    completed: &mut HashSet<usize>,
    limit: usize,
) -> Result<()> {
    ensure!(
        progress.transferred_bytes <= progress.total_bytes,
        "file progress exceeded its total"
    );
    match progress.status {
        FileStatus::Running | FileStatus::Waiting => {
            active.insert(progress.index);
        }
        FileStatus::Completed => {
            active.remove(&progress.index);
            completed.insert(progress.index);
        }
        FileStatus::Failed(error) => bail!("fixture file failed: {error}"),
        FileStatus::Cancelled => bail!("fixture file was unexpectedly cancelled"),
        _ => {}
    }
    ensure!(
        active.len() <= limit,
        "more than {limit} file transfers are active"
    );
    Ok(())
}

fn roundtrip_with_limit(
    pool: &Pool,
    events: &async_channel::Receiver<Response>,
    session: &RemoteSession,
    profile: &ServerProfile,
    root: &Path,
    limit: usize,
    reduce_to: Option<usize>,
) -> Result<()> {
    const COUNT: usize = 12;
    let round_limit = limit;
    let source = root.join(format!("source-{limit}"));
    fs::create_dir(&source)?;
    let remote = format!("/pool-limit-{limit}-{}", new_id());
    session.mkdir(&remote)?;
    let seed = root.join("existing-target");
    fs::write(&seed, b"existing bytes")?;
    for index in 0..COUNT {
        let name = format!("file-{index:02}.bin");
        fs::write(source.join(&name), vec![index as u8; 96 * 1024])?;
        session.upload(
            &seed,
            &format!("{remote}/{name}"),
            &AtomicBool::new(false),
            |_, _| {},
        )?;
    }
    let transfer = job(profile, &source, &remote);
    let id = transfer.id.clone();
    pool.submit(
        91,
        limit as u64,
        transfer,
        Arc::new(AtomicBool::new(false)),
        Arc::default(),
        Arc::default(),
        Default::default(),
    );
    let mut active = HashSet::new();
    let mut completed = HashSet::new();
    let mut replies = Vec::new();
    let mut saw_plan = false;
    // Existing target conflicts keep every admitted file active. A serial
    // implementation cannot reach the barrier, and an unbounded one exceeds it.
    while replies.len() < limit {
        match receive(events)?.update {
            Update::TransferPlan(actual, plan) => {
                ensure!(
                    actual == id && plan.is_directory && plan.files.len() == COUNT,
                    "wrong file manifest"
                );
                saw_plan = true;
            }
            Update::TransferFile(actual, progress) => {
                ensure!(actual == id, "file event belongs to another job");
                track(progress, &mut active, &mut completed, limit)?;
            }
            Update::TransferConflict(actual, _, reply) => {
                ensure!(actual == id, "conflict belongs to another job");
                replies.push(reply);
            }
            Update::Progress(..) => {}
            Update::Finished(_, result) => {
                bail!("transfer finished before concurrency barrier: {result:?}")
            }
            _ => bail!("unexpected event before concurrency barrier"),
        }
    }
    ensure!(
        saw_plan && active.len() == limit,
        "the configured number of files did not run concurrently"
    );
    let barrier = Instant::now() + Duration::from_millis(200);
    while let Some(response) = receive_until(events, barrier)? {
        match response.update {
            Update::Progress(..) => {}
            Update::TransferFile(actual, progress) => {
                ensure!(actual == id, "unexpected file event");
                track(progress, &mut active, &mut completed, limit)?;
            }
            Update::TransferConflict(..) => {
                bail!("another file bypassed the configured concurrency limit")
            }
            _ => bail!("unexpected event while all file slots were held"),
        }
    }
    if let Some(reduced) = reduce_to {
        pool.set_limit(reduced as u8);
    }
    for reply in replies {
        reply.send(ConflictDecision {
            action: ConflictAction::Overwrite,
            scope: ConflictScope::ThisFile,
        })?;
    }
    let limit = if let Some(reduced) = reduce_to {
        let original = limit;
        let mut replies = Vec::new();
        while replies.len() < reduced {
            match receive(events)?.update {
                Update::TransferFile(actual, progress) => {
                    ensure!(actual == id, "unexpected file event during limit reduction");
                    track(progress, &mut active, &mut completed, original)?;
                }
                Update::TransferConflict(actual, _, reply) => {
                    ensure!(actual == id, "unexpected conflict during limit reduction");
                    replies.push(reply);
                }
                Update::Progress(..) => {}
                _ => bail!("unexpected event while reducing the live file limit"),
            }
        }
        ensure!(
            completed.len() == original && active.len() == reduced,
            "lowering the live limit admitted extra files before active transfers finished"
        );
        let barrier = Instant::now() + Duration::from_millis(200);
        while let Some(response) = receive_until(events, barrier)? {
            match response.update {
                Update::TransferFile(actual, progress) => {
                    ensure!(actual == id, "unexpected file event after limit reduction");
                    track(progress, &mut active, &mut completed, reduced)?;
                }
                Update::Progress(..) => {}
                Update::TransferConflict(..) => {
                    bail!("a third file bypassed the reduced live limit")
                }
                _ => bail!("unexpected event while holding the reduced file slots"),
            }
        }
        for reply in replies {
            reply.send(ConflictDecision {
                action: ConflictAction::Overwrite,
                scope: ConflictScope::ThisFile,
            })?;
        }
        reduced
    } else {
        limit
    };
    let mut report = None;
    let mut last = 0;
    loop {
        match receive(events)?.update {
            Update::TransferFile(actual, progress) => {
                ensure!(actual == id, "unexpected file event");
                track(progress, &mut active, &mut completed, limit)?;
            }
            Update::TransferConflict(actual, _, reply) => {
                ensure!(actual == id, "unexpected conflict");
                reply.send(ConflictDecision {
                    action: ConflictAction::Overwrite,
                    scope: ConflictScope::ThisFile,
                })?;
            }
            Update::Progress(actual, done, total, _) => {
                ensure!(
                    actual == id && done >= last && done <= total,
                    "aggregate progress went backwards"
                );
                last = done;
            }
            Update::TransferReport(actual, summary) => {
                ensure!(
                    actual == id && summary.transferred_files == COUNT as u64,
                    "wrong transfer report"
                );
                report = Some(summary);
            }
            Update::Finished(actual, result) => {
                ensure!(actual == id, "unexpected completion");
                result.map_err(anyhow::Error::msg)?;
                break;
            }
            _ => bail!("unexpected event while completing the file transfer"),
        }
    }
    ensure!(
        report.is_some() && completed.len() == COUNT && active.is_empty(),
        "not all files completed"
    );
    for index in 0..COUNT {
        let name = format!("file-{index:02}.bin");
        let saved = root.join(format!("verify-{round_limit}-{index}"));
        session.download(
            &format!("{remote}/{name}"),
            &saved,
            &AtomicBool::new(false),
            |_, _| {},
        )?;
        ensure!(
            fs::read(saved)? == fs::read(source.join(name))?,
            "transferred file contents differ"
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires tools/sftp_fixture.py and ARCNIX_TEST_SSH_ADDR"]
fn directory_file_pool_obeys_default_and_custom_limits_and_cancels_queued_files() -> Result<()> {
    let address: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")?.parse()?;
    ensure!(address.ip().is_loopback(), "fixture must be loopback");
    let profile = ServerProfile {
        id: new_id(),
        host: address.ip().to_string(),
        port: address.port(),
        username: "arcnix".into(),
        ..Default::default()
    };
    let pending = PendingConnection::open(&profile)?;
    let fingerprint = pending.fingerprint().to_owned();
    let session = pending.authenticate("arcnix-test", &fingerprint)?;
    let (send, events) = async_channel::bounded(256);
    let generation = Arc::new(AtomicU64::new(91));
    let mut pool = Pool::new(send, generation);
    pool.attach(
        91,
        profile.clone(),
        fingerprint,
        Zeroizing::new("arcnix-test".into()),
    );
    let root = Temp::new()?;
    roundtrip_with_limit(&pool, &events, &session, &profile, &root.0, 5, Some(2))?;
    pool.set_limit(2);
    roundtrip_with_limit(&pool, &events, &session, &profile, &root.0, 2, None)?;

    // More files than active workers plus queue capacity exercise cancellation
    // while the producer is still submitting work, not just a small running job.
    let source = root.0.join("cancel-source");
    fs::create_dir(&source)?;
    for index in 0..96 {
        fs::write(
            source.join(format!("file-{index:03}")),
            b"fixture-only payload",
        )?;
    }
    let remote = format!("/pool-cancel-{}", new_id());
    session.mkdir(&remote)?;
    for index in 0..96 {
        session.upload(
            &source.join(format!("file-{index:03}")),
            &format!("{remote}/file-{index:03}"),
            &AtomicBool::new(false),
            |_, _| {},
        )?;
    }
    let transfer = job(&profile, &source, &remote);
    let id = transfer.id.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    pool.submit(
        91,
        30,
        transfer,
        cancel.clone(),
        Arc::default(),
        Arc::default(),
        Default::default(),
    );
    let mut prompts = Vec::new();
    loop {
        match receive(&events)?.update {
            Update::TransferPlan(actual, plan) => {
                ensure!(
                    actual == id && plan.files.len() == 96,
                    "wrong cancellation manifest"
                );
            }
            Update::TransferConflict(actual, _, reply) => {
                ensure!(actual == id, "wrong cancellation conflict");
                prompts.push(reply);
                if prompts.len() == 2 {
                    cancel.store(true, Ordering::Release);
                }
            }
            Update::Finished(actual, result) => {
                ensure!(
                    actual == id && result.is_err(),
                    "cancelled transfer did not terminate"
                );
                break;
            }
            Update::TransferFile(..) | Update::Progress(..) => {}
            _ => bail!("unexpected cancellation event"),
        }
    }
    ensure!(
        prompts.len() == 2,
        "expected both available file slots to be held during cancellation"
    );
    for reply in prompts {
        ensure!(
            reply
                .send(ConflictDecision {
                    action: ConflictAction::Overwrite,
                    scope: ConflictScope::ThisFile
                })
                .is_err(),
            "cancelled prompt still accepted a reply"
        );
    }
    let fresh_source = root.0.join("after-cancel");
    fs::write(&fresh_source, b"pool still available")?;
    let fresh_remote = format!("/pool-after-cancel-{}", new_id());
    let fresh = job(&profile, &fresh_source, &fresh_remote);
    let fresh_id = fresh.id.clone();
    pool.submit(
        91,
        31,
        fresh,
        Arc::new(AtomicBool::new(false)),
        Arc::default(),
        Arc::default(),
        crate::transfer_worker::Options {
            policy: Some(ConflictAction::Overwrite),
            ..Default::default()
        },
    );
    loop {
        match receive(&events)?.update {
            Update::Finished(actual, result) => {
                ensure!(actual == fresh_id, "unexpected transfer completion");
                result.map_err(anyhow::Error::msg)?;
                break;
            }
            Update::TransferPlan(..)
            | Update::TransferFile(..)
            | Update::Progress(..)
            | Update::TransferReport(..) => {}
            _ => bail!("unexpected event after cancellation"),
        }
    }
    let verify = root.0.join("after-cancel-result");
    session.download(&fresh_remote, &verify, &AtomicBool::new(false), |_, _| {})?;
    ensure!(
        fs::read(verify)? == b"pool still available",
        "post-cancellation transfer differs"
    );
    Ok(())
}

#[test]
#[ignore = "requires tools/sftp_fixture.py, ARCNIX_TEST_SSH_ADDR and ARCNIX_TEST_FIXTURE"]
fn dropped_connection_reconnects_and_resumes_the_file() -> Result<()> {
    const SIZE: usize = 12 * 1024 * 1024;
    let address: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")?.parse()?;
    ensure!(address.ip().is_loopback(), "fixture must be loopback");
    let fixture: serde_json::Value =
        serde_json::from_slice(&fs::read(std::env::var("ARCNIX_TEST_FIXTURE")?)?)?;
    let server_root = fs::canonicalize(fixture["root"].as_str().context("Missing fixture root")?)?;
    let marker = server_root
        .parent()
        .context("fixture root has no parent")?
        .join("drop-transfer-after");
    let profile = ServerProfile {
        id: new_id(),
        host: address.ip().to_string(),
        port: address.port(),
        username: "arcnix".into(),
        ..Default::default()
    };
    let fingerprint = PendingConnection::open(&profile)?.fingerprint().to_owned();
    let (send, events) = async_channel::bounded(256);
    let mut pool = Pool::new(send, Arc::new(AtomicU64::new(92)));
    pool.attach(
        92,
        profile.clone(),
        fingerprint,
        Zeroizing::new("arcnix-test".into()),
    );
    let root = Temp::new()?;
    let source = root.0.join("large.img");
    let content: Vec<u8> = (0..SIZE).map(|i| (i % 253) as u8).collect();
    fs::write(&source, &content)?;
    let remote = format!("/pool-reconnect-{}.img", new_id());
    let destination = server_root.join(remote.trim_start_matches('/'));
    fs::write(&destination, b"old")?;
    let mut conflicts = Vec::new();
    // The server drops the upload's connection once 4 MiB have been written.
    fs::write(&marker, (4 * 1024 * 1024).to_string())?;
    let transfer = job(&profile, &source, &remote);
    let id = transfer.id.clone();
    pool.submit(
        92,
        40,
        transfer,
        Arc::new(AtomicBool::new(false)),
        Arc::default(),
        Arc::default(),
        Default::default(),
    );
    let mut reconnects = Vec::new();
    let mut sent = 0;
    let mut summary = None;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let event = receive_until(&events, deadline)?.context("reconnect test timed out")?;
        match event.update {
            Update::TransferFile(actual, progress) => {
                ensure!(actual == id, "wrong transfer");
                if let FileStatus::Reconnecting(attempt) = progress.status {
                    reconnects.push(attempt);
                    pool.release();
                    fs::write(&destination, b"edited during outage")?;
                }
            }
            Update::TransferConflict(actual, conflict, reply) => {
                ensure!(actual == id, "wrong conflict");
                conflicts.push(conflict.destination_size);
                reply.send(ConflictDecision {
                    action: ConflictAction::Overwrite,
                    scope: ConflictScope::ThisFile,
                })?;
            }
            Update::TransferReport(actual, report) => {
                ensure!(actual == id, "wrong transfer report");
                summary = Some(report);
            }
            Update::Finished(actual, result) => {
                ensure!(actual == id, "wrong transfer finished");
                result.map_err(anyhow::Error::msg)?;
                break;
            }
            Update::Progress(actual, _, _, bytes) => {
                ensure!(actual == id, "wrong transfer progress");
                sent = bytes;
            }
            Update::TransferPlan(..) => {}
            _ => bail!("unexpected reconnect event"),
        }
    }
    assert_eq!(conflicts, [3, 20]);
    ensure!(!marker.exists(), "the fixture never dropped the connection");
    ensure!(
        reconnects == [1],
        "expected one reconnect, saw {reconnects:?}"
    );
    // Restarting would send the 4 MiB before the drop plus all 12 MiB again.
    ensure!(
        (SIZE as u64..SIZE as u64 + 2 * 1024 * 1024).contains(&sent),
        "expected the file to resume, but {sent} bytes were sent"
    );
    ensure!(
        summary.is_some_and(|report| report.transferred_files == 1),
        "missing transfer report"
    );
    ensure!(
        fs::read(server_root.join(remote.trim_start_matches('/')))? == content,
        "resumed upload differs from the source"
    );
    Ok(())
}

/// Starts a gated upload, cancels it once the fixture holds the first write,
/// and returns after the job finishes.
fn cancel_gated_upload(
    pool: &Pool,
    events: &async_channel::Receiver<Response>,
    job: TransferJob,
    gate: &Path,
    discard: bool,
) -> Result<()> {
    let started = gate.with_extension("started");
    let _ = fs::remove_file(&started);
    fs::write(gate, b"")?;
    let id = job.id.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let discard_flag = Arc::new(AtomicBool::new(false));
    pool.submit(
        93,
        50,
        job,
        cancel.clone(),
        discard_flag.clone(),
        Arc::default(),
        Default::default(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !started.exists() {
        ensure!(Instant::now() < deadline, "upload never reached the gate");
        std::thread::sleep(Duration::from_millis(10));
    }
    discard_flag.store(discard, Ordering::Relaxed);
    cancel.store(true, Ordering::Release);
    fs::remove_file(gate)?;
    loop {
        let event = receive_until(events, deadline)?.context("cancel timed out")?;
        if let Update::Finished(actual, result) = event.update {
            ensure!(actual == id && result.is_err(), "cancelled upload finished");
            return Ok(());
        }
    }
}

#[test]
#[ignore = "requires tools/sftp_fixture.py, ARCNIX_TEST_SSH_ADDR and ARCNIX_TEST_FIXTURE"]
fn user_cancel_discards_resume_partials_and_other_cancels_keep_them() -> Result<()> {
    const SIZE: usize = 12 * 1024 * 1024;
    let address: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")?.parse()?;
    ensure!(address.ip().is_loopback(), "fixture must be loopback");
    let fixture: serde_json::Value =
        serde_json::from_slice(&fs::read(std::env::var("ARCNIX_TEST_FIXTURE")?)?)?;
    let server_root = fs::canonicalize(fixture["root"].as_str().context("Missing fixture root")?)?;
    // Holds the first write to a new Arcnix partial until it is removed.
    let gate = server_root
        .parent()
        .context("fixture root has no parent")?
        .join("pause-office-upload");
    let profile = ServerProfile {
        id: new_id(),
        host: address.ip().to_string(),
        port: address.port(),
        username: "arcnix".into(),
        ..Default::default()
    };
    let pending = PendingConnection::open(&profile)?;
    let fingerprint = pending.fingerprint().to_owned();
    let session = pending.authenticate("arcnix-test", &fingerprint)?;
    let (send, events) = async_channel::bounded(256);
    let mut pool = Pool::new(send, Arc::new(AtomicU64::new(93)));
    pool.attach(
        93,
        profile.clone(),
        fingerprint,
        Zeroizing::new("arcnix-test".into()),
    );
    let root = Temp::new()?;
    let source = root.0.join("large.img");
    fs::write(&source, vec![7u8; SIZE])?;
    let folder = format!("/pool-discard-{}", new_id());
    session.mkdir(&folder)?;
    let server_folder = server_root.join(folder.trim_start_matches('/'));
    let partials = || -> Result<usize> {
        Ok(fs::read_dir(&server_folder)?
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".part"))
            .count())
    };
    let remote = format!("{folder}/large.img");

    // A cancel the user did not ask to discard (e.g. reconnecting) keeps it.
    cancel_gated_upload(
        &pool,
        &events,
        job(&profile, &source, &remote),
        &gate,
        false,
    )?;
    ensure!(partials()? == 1, "a plain cancel removed the partial");

    // The user's cancel removes it.
    let _ = fs::remove_file(&gate);
    cancel_gated_upload(&pool, &events, job(&profile, &source, &remote), &gate, true)?;
    ensure!(
        partials()? == 0,
        "the user's cancel left the partial behind"
    );
    Ok(())
}

/// A relay job on `destination` that copies `path` from `source`.
fn relay_job(
    destination: &ServerProfile,
    source: &ServerProfile,
    path: &str,
    target: &str,
) -> TransferJob {
    TransferJob {
        id: new_id(),
        server_id: destination.id.clone(),
        direction: TransferDirection::Upload,
        local_path: PathBuf::new(),
        remote_path: target.to_owned(),
        total_bytes: 0,
        transferred_bytes: 0,
        status: TransferStatus::Queued,
        relay: Some(arcnix_core::files::transfer::RelaySource {
            server_id: source.id.clone(),
            path: path.to_owned(),
        }),
    }
}

#[test]
#[ignore = "requires tools/sftp_fixture.py, ARCNIX_TEST_SSH_ADDR and ARCNIX_TEST_FIXTURE"]
fn relays_borrow_the_source_server_and_resume_after_a_drop() -> Result<()> {
    const SIZE: usize = 12 * 1024 * 1024;
    let address: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")?.parse()?;
    ensure!(address.ip().is_loopback(), "fixture must be loopback");
    let fixture: serde_json::Value =
        serde_json::from_slice(&fs::read(std::env::var("ARCNIX_TEST_FIXTURE")?)?)?;
    let server_root = fs::canonicalize(fixture["root"].as_str().context("Missing fixture root")?)?;
    let marker = server_root
        .parent()
        .context("fixture root has no parent")?
        .join("drop-transfer-after");
    // Two saved servers on one fixture stand in for two machines.
    let profile = || ServerProfile {
        id: new_id(),
        host: address.ip().to_string(),
        port: address.port(),
        username: "arcnix".into(),
        ..Default::default()
    };
    let (source, destination) = (profile(), profile());
    let fingerprint = PendingConnection::open(&source)?.fingerprint().to_owned();
    let limiter = Arc::new(crate::transfer_worker::Limiter::default());
    let (source_send, _source_events) = async_channel::bounded(256);
    let mut source_pool =
        Pool::with_limiter(source_send, Arc::new(AtomicU64::new(93)), limiter.clone());
    source_pool.attach(
        93,
        source.clone(),
        fingerprint.clone(),
        Zeroizing::new("arcnix-test".into()),
    );
    let (send, events) = async_channel::bounded(256);
    let mut pool = Pool::with_limiter(send, Arc::new(AtomicU64::new(94)), limiter);
    pool.attach(
        94,
        destination.clone(),
        fingerprint,
        Zeroizing::new("arcnix-test".into()),
    );
    let folder = format!("/relay-fixture-drop-once-{}", new_id());
    let source_folder = server_root.join(folder.trim_start_matches('/'));
    fs::create_dir_all(source_folder.join("empty"))?;
    let content: Vec<u8> = (0..SIZE).map(|i| (i % 241) as u8).collect();
    fs::write(source_folder.join("large.img"), &content)?;
    let target = format!("/relay-copy-{}", new_id());
    let target_folder = server_root.join(target.trim_start_matches('/'));

    // A connection drops once 4 MiB have streamed; the file resumes.
    fs::write(&marker, (4 * 1024 * 1024).to_string())?;
    let transfer = relay_job(&destination, &source, &folder, &target);
    let id = transfer.id.clone();
    pool.submit(
        94,
        50,
        transfer,
        Arc::new(AtomicBool::new(false)),
        Arc::default(),
        Arc::default(),
        Default::default(),
    );
    let mut reconnects = Vec::new();
    let mut sent = 0;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let event = receive_until(&events, deadline)?.context("relay test timed out")?;
        ensure!(event.epoch == 94, "relay events belong to the destination");
        match event.update {
            Update::TransferFile(actual, progress) => {
                ensure!(actual == id, "wrong transfer");
                if let FileStatus::Reconnecting(attempt) = progress.status {
                    reconnects.push(attempt);
                }
            }
            Update::Progress(actual, _, _, bytes) => {
                ensure!(actual == id, "wrong transfer progress");
                sent = bytes;
            }
            Update::Finished(actual, result) => {
                ensure!(actual == id, "wrong transfer finished");
                result.map_err(anyhow::Error::msg)?;
                break;
            }
            Update::TransferPlan(..) | Update::TransferReport(..) => {}
            _ => bail!("unexpected relay event"),
        }
    }
    ensure!(!marker.exists(), "the fixture never dropped the connection");
    ensure!(
        reconnects == [1],
        "expected one reconnect, saw {reconnects:?}"
    );
    ensure!(
        (SIZE as u64..SIZE as u64 + 2 * 1024 * 1024).contains(&sent),
        "expected the relay to resume, but {sent} bytes were sent"
    );
    ensure!(
        fs::read(target_folder.join("large.img"))? == content,
        "relayed file differs from the source"
    );
    ensure!(target_folder.join("empty").is_dir(), "empty folder missing");

    // Relays from a server that is no longer connected, or to the server
    // itself, are refused before they start.
    for (from, message) in [
        (&destination, "源服务器和目标服务器相同"),
        (&source, "源服务器未连接"),
    ] {
        if from.id == source.id {
            source_pool.reset();
        }
        let transfer = relay_job(&destination, from, &folder, &format!("{target}-again"));
        let id = transfer.id.clone();
        pool.submit(
            94,
            51,
            transfer,
            Arc::new(AtomicBool::new(false)),
            Arc::default(),
            Arc::default(),
            Default::default(),
        );
        match receive(&events)?.update {
            Update::Finished(actual, Err(error)) if actual == id && error.contains(message) => {}
            _ => bail!("expected the relay to be refused with {message}"),
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires tools/sftp_fixture.py, ARCNIX_TEST_SSH_ADDR and ARCNIX_TEST_FIXTURE"]
fn unavailable_direct_copies_fall_back_to_the_relay() -> Result<()> {
    let address: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")?.parse()?;
    ensure!(address.ip().is_loopback(), "fixture must be loopback");
    let fixture: serde_json::Value =
        serde_json::from_slice(&fs::read(std::env::var("ARCNIX_TEST_FIXTURE")?)?)?;
    let server_root = fs::canonicalize(fixture["root"].as_str().context("Missing fixture root")?)?;
    let profile = || ServerProfile {
        id: new_id(),
        host: address.ip().to_string(),
        port: address.port(),
        username: "arcnix".into(),
        ..Default::default()
    };
    let (source, destination) = (profile(), profile());
    let fingerprint = PendingConnection::open(&source)?.fingerprint().to_owned();
    let limiter = Arc::new(crate::transfer_worker::Limiter::default());
    let (source_send, _source_events) = async_channel::bounded(256);
    let mut source_pool =
        Pool::with_limiter(source_send, Arc::new(AtomicU64::new(95)), limiter.clone());
    source_pool.attach(
        95,
        source.clone(),
        fingerprint.clone(),
        Zeroizing::new("arcnix-test".into()),
    );
    let (send, events) = async_channel::bounded(256);
    let mut pool = Pool::with_limiter(send, Arc::new(AtomicU64::new(96)), limiter);
    pool.attach(
        96,
        destination.clone(),
        fingerprint,
        Zeroizing::new("arcnix-test".into()),
    );
    let file = format!("/direct-source-{}.txt", new_id());
    fs::write(server_root.join(file.trim_start_matches('/')), b"relayed")?;
    let target = format!("/direct-copy-{}.txt", new_id());
    let transfer = relay_job(&destination, &source, &file, &target);
    let id = transfer.id.clone();
    // The fixture runs no shell commands, so the direct copy's checks fail.
    pool.submit(
        96,
        60,
        transfer,
        Arc::new(AtomicBool::new(false)),
        Arc::default(),
        Arc::default(),
        crate::transfer_worker::Options {
            direct: Some(false),
            ..Default::default()
        },
    );
    let mut notices = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let event = receive_until(&events, deadline)?.context("fallback test timed out")?;
        match event.update {
            Update::TransferNotice(actual, message) => {
                ensure!(actual == id, "wrong transfer notice");
                ensure!(notices.is_empty(), "the relay must start after one notice");
                notices.push(message);
            }
            Update::Finished(actual, result) => {
                ensure!(actual == id, "wrong transfer finished");
                result.map_err(anyhow::Error::msg)?;
                break;
            }
            Update::TransferPlan(..)
            | Update::TransferFile(..)
            | Update::Progress(..)
            | Update::TransferReport(..) => {
                ensure!(!notices.is_empty(), "the relay ran before the direct copy");
            }
            _ => bail!("unexpected fallback event"),
        }
    }
    ensure!(notices.len() == 1, "expected one fallback notice");
    ensure!(
        fs::read(server_root.join(target.trim_start_matches('/')))? == b"relayed",
        "the fallback relay did not copy the file"
    );
    Ok(())
}
