//! Server reads off the copilot's thread (Slice 6).
//!
//! The thread that runs the runtime's messages must never wait for a server: retiring the runtime,
//! cancelling a call, expiring a card and the turn limits all run there. [`Executor::admit`] turns
//! a read into a [`ReadTicket`], and this pool reads it on a thread of its own. The result waits in
//! the pool, and the copilot's thread takes it when woken; [`Executor::complete`] then decides
//! what, if anything, leaves.
//!
//! The rules (owner decisions D1–D3, Slice 5 review 8, Slice 6 review 1):
//!
//! - **A lane per server generation.** Reads of one server, account and SSH connection generation
//!   run one at a time, in order. A lane holds at most [`LANE_READS`] reads, the one in progress
//!   included, and refuses any more at once. Servers read in parallel.
//! - **Deadlines before work.** A waiting read whose deadline passed, or whose call no longer wants
//!   it, is skipped before it starts. Its deadline is absolute from the call's receipt, so time
//!   spent queued anywhere counts.
//! - **Bounded threads.** At most [`MAX_THREADS`] reader threads live at once, counting threads
//!   whose lane was closed while they were stuck in a read. Past that, reads are refused until one
//!   ends: repeated reconnects or restarts cannot pile up threads.
//! - **Bounded results, until consumed.** A host reads at most [`RAW_RESULT_LIMIT`] bytes of a
//!   result ([`Fetch::limit`]), and the pool checks it again. Results wait in the pool, at most
//!   [`COMPLETIONS`] of them; a reader that finds it full waits, never the copilot's thread, and
//!   gives up when its call no longer wants it. The copilot's thread gets one wakeup however many
//!   results wait, and takes them a few at a time ([`Pool::take_ready`]), so its other input stays
//!   responsive.
//! - **Links.** Each lane key reads through one [`Link`] until the key is closed; a key read again
//!   after that gets a new link. Closing tells the key's reads to stop and closes its link
//!   ([`ToolHost::close`]), without waiting for a read in progress, whose result is dropped.
//!
//! [`Executor::admit`]: super::executor::Executor::admit
//! [`Executor::complete`]: super::executor::Executor::complete
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::canonical::canonical;
use super::edits::Found;
use super::executor::{Fetch, Handled, Identity, Kind, Link, Output, ReadTicket, RunEnd, ToolHost};

/// Reads a lane holds, the one in progress included (owner decision D2: one running, four
/// waiting).
pub const LANE_READS: usize = 5;
/// Reader threads alive at once, including those still stuck in a read after their lane closed.
pub const MAX_THREADS: usize = 8;
/// The largest raw result a host may read. The tools' own limits are far smaller (64 KiB after
/// fitting); this only keeps a runaway command from filling memory.
pub const RAW_RESULT_LIMIT: usize = 4 * 1024 * 1024;
/// Results waiting for the copilot's thread at most.
pub const COMPLETIONS: usize = MAX_THREADS * LANE_READS;
/// How often a reader waiting for room checks whether its result is still wanted.
const RECHECK: Duration = Duration::from_millis(50);

/// A read's result, for [`super::executor::Executor::complete`].
#[derive(Debug)]
pub struct ReadDone {
    pub ticket: ReadTicket,
    pub result: Result<Value, Kind>,
}

/// An approved command that ended (M2b). Its call was already answered and its end journaled, on
/// the thread it ran on; this only tells the panel.
#[derive(Debug)]
pub struct RunDone {
    pub session_id: String,
    pub call_id: String,
    pub handled: Handled,
    pub end: RunEnd,
    pub output: Output,
}

/// What happened to an approved command, or to an allowed card, for the panel.
#[derive(Debug)]
pub enum RunNews {
    /// It was sent.
    Sent {
        session_id: String,
        call_id: String,
    },
    Ended(RunDone),
    /// A card the person allowed was sent or refused, after its place was asked for again (M3b).
    /// It is no command's.
    Decided {
        session_id: String,
        turn_id: String,
        call_id: String,
        handled: Handled,
    },
    /// What the file of an edit whose outcome is unknown is now (M2c). It ends nothing.
    Found {
        session_id: String,
        call_id: String,
        found: Found,
    },
}
impl RunNews {
    /// Its session and call.
    pub fn of(&self) -> (String, String) {
        let (Self::Sent {
            session_id,
            call_id,
        }
        | Self::Ended(RunDone {
            session_id,
            call_id,
            ..
        })
        | Self::Decided {
            session_id,
            call_id,
            ..
        }
        | Self::Found {
            session_id,
            call_id,
            ..
        }) = self;
        (session_id.clone(), call_id.clone())
    }
}

/// A lane per identity: server, account, SSH connection generation and the identity it
/// authenticated.
type LaneKey = Identity;

fn key(identity: &Identity) -> LaneKey {
    identity.clone()
}

fn identity(key: &LaneKey) -> Identity {
    key.clone()
}

struct Lane {
    /// Which thread serves it: a lane closed and opened again gets a new id, so a thread still
    /// stuck in the old one's read never serves the new one.
    id: u64,
    link: Link,
    waiting: VecDeque<ReadTicket>,
    running: Option<ReadTicket>,
}

impl Lane {
    fn reads(&self) -> usize {
        self.waiting.len() + usize::from(self.running.is_some())
    }
    fn stop(&self) {
        for ticket in self.waiting.iter().chain(&self.running) {
            ticket.cancel.store(true, Ordering::Release);
        }
    }
}

struct Lanes {
    lanes: HashMap<LaneKey, Lane>,
    /// The link of every key read since it was last closed: its connection may be open.
    links: HashMap<LaneKey, Link>,
}

type Waker = Arc<dyn Fn() + Send + Sync>;

struct Shared<H> {
    host: Arc<H>,
    lanes: Mutex<Lanes>,
    threads: AtomicUsize,
    next: AtomicU64,
    ready: Mutex<VecDeque<ReadDone>>,
    /// News of commands. The person approved each, so there are few.
    runs: Mutex<Vec<RunNews>>,
    room: Condvar,
    /// Whether a wakeup is on its way: one is enough however many results wait.
    signalled: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl<H> Shared<H> {
    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn ready(&self) -> MutexGuard<'_, VecDeque<ReadDone>> {
        self.ready.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn wake(&self) {
        if !self.signalled.swap(true, Ordering::AcqRel) {
            let waker = self
                .waker
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(waker) = waker {
                waker();
            }
        }
    }
    /// Keeps a result until the copilot's thread takes it, waiting for room. Returns `false` when
    /// its call stopped wanting it meanwhile.
    fn keep(&self, done: ReadDone) -> bool {
        let mut ready = self.ready();
        while ready.len() >= COMPLETIONS {
            if done.ticket.cancel.load(Ordering::Acquire) {
                return false;
            }
            ready = self
                .room
                .wait_timeout(ready, RECHECK)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        ready.push_back(done);
        drop(ready);
        self.wake();
        true
    }
}

/// The reader threads and their lanes. One pool outlives runtime restarts, so its thread bound
/// holds across them.
pub struct Pool<H: ToolHost> {
    shared: Arc<Shared<H>>,
}

impl<H: ToolHost> Pool<H> {
    pub fn new(host: Arc<H>) -> Self {
        Self {
            shared: Arc::new(Shared {
                host,
                lanes: Mutex::new(Lanes {
                    lanes: HashMap::new(),
                    links: HashMap::new(),
                }),
                threads: AtomicUsize::new(0),
                next: AtomicU64::new(1),
                ready: Mutex::new(VecDeque::new()),
                runs: Mutex::new(Vec::new()),
                room: Condvar::new(),
                signalled: AtomicBool::new(false),
                waker: Mutex::new(None),
            }),
        }
    }

    pub fn host(&self) -> &Arc<H> {
        &self.shared.host
    }

    /// What tells the copilot's thread that results wait: called once, from a reader thread, until
    /// [`Self::take_ready`] next runs. It must not block.
    pub fn set_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        *self
            .shared
            .waker
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(waker));
        let runs = !self
            .shared
            .runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty();
        if runs || !self.shared.ready().is_empty() {
            self.shared.signalled.store(false, Ordering::Release);
            self.shared.wake();
        }
    }

    /// Up to `most` waiting results, oldest first. If more wait, the copilot's thread is woken
    /// again for them, so it can run other input in between.
    pub fn take_ready(&self, most: usize) -> Vec<ReadDone> {
        // Cleared first: a result kept after the take below wakes the thread again.
        self.shared.signalled.store(false, Ordering::Release);
        let mut ready = self.shared.ready();
        let taken: Vec<ReadDone> = (0..most).map_while(|_| ready.pop_front()).collect();
        let more = !ready.is_empty();
        drop(ready);
        self.shared.room.notify_all();
        if more {
            self.shared.wake();
        }
        taken
    }

    /// Keeps news of a command until the copilot's thread takes it, and wakes that thread.
    pub fn run_news(&self, news: RunNews) {
        let mut runs = self
            .shared
            .runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        runs.push(news);
        drop(runs);
        self.shared.wake();
    }

    /// The news of commands since the last call, in order. Called after [`Self::take_ready`], which
    /// lets the next one wake the thread again.
    pub fn take_runs(&self) -> Vec<RunNews> {
        std::mem::take(
            &mut *self
                .shared
                .runs
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Results waiting to be taken.
    pub fn ready(&self) -> usize {
        self.shared.ready().len()
    }

    /// Queues a read on its lane, starting a thread for the lane if none serves it. Refused, with
    /// the kind to answer, when the lane is full or no thread may start.
    pub fn submit(&self, ticket: ReadTicket) -> Result<(), Kind> {
        let key = key(&ticket.identity);
        let mut lanes = self.shared.lock();
        if let Some(lane) = lanes.lanes.get_mut(&key) {
            if lane.reads() >= LANE_READS {
                return Err(Kind::Failed);
            }
            lane.waiting.push_back(ticket);
            return Ok(());
        }
        // Counted before the thread starts, and only released when it ends.
        if self
            .shared
            .threads
            .try_update(Ordering::AcqRel, Ordering::Acquire, |threads| {
                (threads < MAX_THREADS).then_some(threads + 1)
            })
            .is_err()
        {
            return Err(Kind::Failed);
        }
        let id = self.shared.next.fetch_add(1, Ordering::Relaxed);
        let link = *lanes.links.entry(key.clone()).or_insert(Link(id));
        lanes.lanes.insert(
            key.clone(),
            Lane {
                id,
                link,
                waiting: VecDeque::from([ticket]),
                running: None,
            },
        );
        drop(lanes);
        let shared = Arc::clone(&self.shared);
        let served = key.clone();
        let spawned = thread::Builder::new()
            .name("copilot-reader".into())
            .spawn(move || serve(&shared, &served, id));
        if spawned.is_err() {
            // The thread never ran: release its count and its lane here. The ticket is dropped
            // unread; the executor answers it at its deadline.
            self.shared.threads.fetch_sub(1, Ordering::AcqRel);
            let mut lanes = self.shared.lock();
            if lanes.lanes.get(&key).is_some_and(|lane| lane.id == id) {
                lanes.lanes.remove(&key);
            }
            return Err(Kind::Failed);
        }
        Ok(())
    }

    /// A server's reads may now use only `keep`: the identity connected now, at its account, SSH
    /// generation and the identity it authenticated, or nothing (it is disconnected, removed, or
    /// its account or trust changed). Every other lane of the server closes, with its link.
    pub fn end_server(&self, server: &str, keep: Option<&Identity>) {
        self.close_where(|lane| lane.server == server && keep != Some(lane));
    }

    /// The runtime connection is retired: every lane closes, and every link with it. The next
    /// read opens what it needs again.
    pub fn close_all(&self) {
        self.close_where(|_| true);
    }

    fn close_where(&self, matching: impl Fn(&LaneKey) -> bool) {
        let closed: Vec<(LaneKey, Link)> = {
            let mut lanes = self.shared.lock();
            let keys: Vec<LaneKey> = lanes
                .links
                .keys()
                .filter(|k| matching(k))
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| {
                    if let Some(lane) = lanes.lanes.remove(&key) {
                        lane.stop();
                    }
                    lanes.links.remove(&key).map(|link| (key, link))
                })
                .collect()
        };
        // Outside the lock, and the host does not wait: closing must not hold up submissions or
        // the copilot's thread.
        for (key, link) in closed {
            self.shared.host.close(link, &identity(&key));
        }
    }

    /// Cuts the reads in progress that are no longer wanted at `now` (cancelled, answered, or past
    /// their deadline): each one's link closes, which stops its connection without waiting for
    /// it. The lane's waiting reads move to a new link and thread, so they never wait behind it;
    /// one that cannot get a thread is dropped unread, and the executor answers it at its deadline.
    pub fn cut_abandoned(&self, now: Instant) {
        let mut cut = Vec::new();
        let mut moved = Vec::new();
        {
            let mut lanes = self.shared.lock();
            let keys: Vec<LaneKey> = lanes
                .lanes
                .iter()
                .filter(|(_, lane)| lane.running.as_ref().is_some_and(|t| t.abandoned(now)))
                .map(|(key, _)| key.clone())
                .collect();
            for key in keys {
                if let Some(mut lane) = lanes.lanes.remove(&key) {
                    if let Some(running) = &lane.running {
                        running.cancel.store(true, Ordering::Release);
                    }
                    moved.extend(lane.waiting.drain(..));
                }
                if let Some(link) = lanes.links.remove(&key) {
                    cut.push((key, link));
                }
            }
        }
        for (key, link) in cut {
            self.shared.host.close(link, &identity(&key));
        }
        for ticket in moved {
            let _ = self.submit(ticket);
        }
    }

    /// Reader threads alive, including any stuck in a read after their lane closed.
    pub fn threads(&self) -> usize {
        self.shared.threads.load(Ordering::Acquire)
    }

    /// Reads waiting or in progress on open lanes.
    pub fn pending(&self) -> usize {
        let lanes = self.shared.lock();
        lanes.lanes.values().map(Lane::reads).sum()
    }

    /// The next result, waiting while reads are still waiting or in progress; `None` once none is
    /// left. For tests, whose fake reads return at once.
    #[cfg(any(test, feature = "test-support"))]
    pub fn next_done(&self) -> Option<ReadDone> {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(done) = self.take_ready(1).pop() {
                return Some(done);
            }
            // A thread keeps its result before it looks for its next read, so once none is
            // pending every result is kept.
            if self.pending() == 0 {
                return self.take_ready(1).pop();
            }
            assert!(Instant::now() < until, "a fake read did not finish");
            thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Releases a thread's count when it ends, however it ends.
struct Slot<'a>(&'a AtomicUsize);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A lane's thread: reads its tickets in order until the lane is empty or closed.
fn serve<H: ToolHost>(shared: &Shared<H>, key: &LaneKey, id: u64) {
    let _slot = Slot(&shared.threads);
    loop {
        let (ticket, link) = {
            let mut lanes = shared.lock();
            let Some(lane) = lanes.lanes.get_mut(key).filter(|lane| lane.id == id) else {
                return;
            };
            lane.running = None;
            let next = loop {
                match lane.waiting.pop_front() {
                    // Skipped before it starts: the executor answers it on its own.
                    Some(ticket) if ticket.abandoned(Instant::now()) => {}
                    other => break other,
                }
            };
            let Some(ticket) = next else {
                lanes.lanes.remove(key);
                return;
            };
            lane.running = Some(ticket.clone());
            (ticket, lane.link)
        };
        let read = Fetch {
            link,
            args: &ticket.args,
            identity: &ticket.identity,
            cancel: &ticket.cancel,
            registration: &ticket.registration,
            limit: RAW_RESULT_LIMIT,
        };
        let result = shared
            .host
            .fetch(&read)
            .map_err(|error| Kind::of_read(&error))
            .and_then(|value| {
                if canonical(&value).len() > RAW_RESULT_LIMIT {
                    Err(Kind::TooLarge)
                } else {
                    Ok(value)
                }
            });
        // Nobody wants it: the call was answered, cancelled or voided meanwhile.
        if ticket.cancel.load(Ordering::Acquire) {
            continue;
        }
        shared.keep(ReadDone { ticket, result });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::automation::copilot::executor::Args;
    pub(crate) use crate::automation::copilot::testing::{Gate, until};

    fn identity(server: &str, generation: u64) -> Identity {
        identity_as(server, "deploy", generation)
    }

    fn identity_as(server: &str, account: &str, generation: u64) -> Identity {
        Identity {
            server: server.into(),
            account: account.into(),
            ssh_generation: Some(generation),
            authenticated: Some(crate::automation::copilot::servers::Identity::from_digest(
                "authenticated",
            )),
        }
    }

    fn ticket(call_id: &str, identity: Identity, deadline: Instant) -> ReadTicket {
        ReadTicket {
            call_id: call_id.into(),
            session_id: "S".into(),
            turn_id: "T".into(),
            generation: 1,
            identity,
            args: Args::Processes,
            deadline,
            cancel: Arc::new(AtomicBool::new(false)),
            registration: Arc::default(),
        }
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    fn pool() -> (Pool<Gate>, Arc<Gate>) {
        let gate = Arc::new(Gate::default());
        (Pool::new(Arc::clone(&gate)), gate)
    }

    /// The ids of the next `count` results, as the copilot's thread takes them.
    fn ids(pool: &Pool<Gate>, count: usize) -> Vec<String> {
        let mut ids = Vec::new();
        until("the results", || {
            ids.extend(
                pool.take_ready(count - ids.len())
                    .into_iter()
                    .map(|done| done.ticket.call_id),
            );
            ids.len() == count
        });
        ids
    }

    /// D2: a lane holds five reads, the one in progress included, and refuses a sixth at once,
    /// whether or not its thread has started; its reads finish in order (Slice 6 review 1).
    #[test]
    fn a_lane_holds_five_reads_and_refuses_the_sixth() {
        for _ in 0..30 {
            let (pool, gate) = pool();
            gate.hold("a");
            let accepted: Vec<bool> = (1..=LANE_READS + 1)
                .map(|n| {
                    pool.submit(ticket(&n.to_string(), identity("a", 1), later()))
                        .is_ok()
                })
                .collect();
            assert_eq!(accepted, [true, true, true, true, true, false]);
            assert_eq!(pool.pending(), LANE_READS);
            gate.release("a");
            assert_eq!(ids(&pool, 5), ["1", "2", "3", "4", "5"]);
            until("the lane ends", || pool.threads() == 0);
        }
        // Started: still five in all.
        let (pool, gate) = pool();
        gate.hold("a");
        pool.submit(ticket("1", identity("a", 1), later())).unwrap();
        until("the first read starts", || gate.entered() == 1);
        for n in 2..=LANE_READS {
            pool.submit(ticket(&n.to_string(), identity("a", 1), later()))
                .unwrap();
        }
        let overflow = ticket("6", identity("a", 1), later());
        assert_eq!(pool.submit(overflow), Err(Kind::Failed));
        assert_eq!(gate.entered(), 1, "the waiting reads have not started");
        gate.release("a");
        assert_eq!(ids(&pool, 5), ["1", "2", "3", "4", "5"]);
    }

    /// Servers read in parallel: a stuck server holds up only its own lane.
    #[test]
    fn a_stuck_server_holds_up_only_its_own_lane() {
        let (pool, gate) = pool();
        gate.hold("a");
        pool.submit(ticket("a-1", identity("a", 1), later()))
            .unwrap();
        until("a's read starts", || gate.entered() == 1);
        pool.submit(ticket("b-1", identity("b", 1), later()))
            .unwrap();
        assert_eq!(ids(&pool, 1), ["b-1"]);
        gate.release("a");
        assert_eq!(ids(&pool, 1), ["a-1"]);
    }

    /// A waiting read whose deadline passed, or whose call no longer wants it, never starts.
    #[test]
    fn a_waiting_read_out_of_time_or_unwanted_never_starts() {
        let (pool, gate) = pool();
        gate.hold("a");
        pool.submit(ticket("1", identity("a", 1), later())).unwrap();
        until("the first read starts", || gate.entered() == 1);
        let soon = Instant::now() + Duration::from_millis(20);
        pool.submit(ticket("late", identity("a", 1), soon)).unwrap();
        let unwanted = ticket("unwanted", identity("a", 1), later());
        pool.submit(unwanted.clone()).unwrap();
        pool.submit(ticket("4", identity("a", 1), later())).unwrap();
        unwanted.cancel.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(30));
        gate.release("a");
        assert_eq!(ids(&pool, 2), ["1", "4"]);
        until("the lane ends", || pool.threads() == 0);
        assert_eq!(gate.entered(), 2, "only two reads started");
        assert_eq!(pool.ready(), 0);
    }

    /// A server's connection changes: its other lanes' reads are told to stop and their links
    /// close, whatever the reason (another generation, another account, or none allowed). A
    /// stopped read sends nothing; the other server's lane carries on. Retiring the runtime closes
    /// every link read since.
    #[test]
    fn ending_a_server_stops_only_its_other_lanes() {
        let (pool, gate) = pool();
        gate.hold("a");
        gate.hold("b");
        let running = ticket("a-1", identity("a", 1), later());
        let waiting = ticket("a-2", identity("a", 1), later());
        let other = ticket("b-1", identity("b", 1), later());
        pool.submit(running.clone()).unwrap();
        pool.submit(waiting.clone()).unwrap();
        pool.submit(other.clone()).unwrap();
        until("both reads start", || gate.entered() == 2);

        pool.end_server("a", Some(&identity("a", 2)));
        assert!(running.cancel.load(Ordering::Acquire));
        assert!(waiting.cancel.load(Ordering::Acquire));
        assert!(!other.cancel.load(Ordering::Acquire));
        assert_eq!(gate.closed(), [identity("a", 1)]);
        until("a's read stops", || gate.stopped() == 1);
        until("a's thread ends", || pool.threads() == 1);
        assert_eq!(pool.pending(), 1, "only b's read is left");

        // A new generation reads on a new lane and link.
        pool.submit(ticket("a-3", identity("a", 2), later()))
            .unwrap();
        gate.release("a");
        assert_eq!(ids(&pool, 1), ["a-3"]);
        gate.release("b");
        assert_eq!(ids(&pool, 1), ["b-1"]);
        until("the lanes end", || pool.threads() == 0);
        assert_eq!(pool.ready(), 0, "the stopped reads sent nothing");

        // Another account on the same server, or no transport at all: the lane closes.
        pool.end_server("b", Some(&identity_as("b", "root", 1)));
        assert_eq!(gate.closed()[1..], [identity("b", 1)]);
        pool.submit(ticket("a-4", identity_as("a", "root", 2), later()))
            .unwrap();
        assert_eq!(ids(&pool, 1), ["a-4"]);
        pool.end_server("a", Some(&identity_as("a", "root", 2)));
        assert_eq!(gate.closed()[2..], [identity("a", 2)]);
        // Review 2: the same generation, authenticated for an identity no longer saved.
        let mut moved = identity_as("a", "root", 2);
        moved.authenticated = Some(crate::automation::copilot::servers::Identity::from_digest(
            "another host key",
        ));
        pool.end_server("a", Some(&moved));
        assert_eq!(gate.closed()[3..], [identity_as("a", "root", 2)]);
        assert!(gate.open_links().is_empty());
        pool.end_server("a", None);
        pool.close_all();
        assert_eq!(gate.closed().len(), 4, "nothing was left to close");
    }

    /// A link is never reused once closed, so a stale close or a stuck read of the old link
    /// cannot touch its replacement, even on the same server, account and generation.
    #[test]
    fn a_stale_link_never_reaches_its_replacement() {
        let (pool, gate) = pool();
        gate.set_stubborn(true);
        gate.hold("a");
        pool.submit(ticket("old", identity("a", 1), later()))
            .unwrap();
        until("the read starts", || gate.entered() == 1);
        let old = gate.open_links();
        pool.close_all();
        assert_eq!(gate.closed_links(), old);

        gate.set_stubborn(false);
        gate.release("a");
        pool.submit(ticket("new", identity("a", 1), later()))
            .unwrap();
        assert_eq!(ids(&pool, 1), ["new"]);
        let new = gate.open_links();
        assert_eq!(new.len(), 1);
        assert_ne!(new, old);
        until("the stuck read ends", || pool.threads() == 0);
        assert_eq!(gate.open_links(), new, "the replacement is still open");
        assert_eq!(gate.closed_links(), old);
        assert_eq!(pool.ready(), 0, "the stuck read's result was dropped");
    }

    /// Reads stuck in the network, ignoring their stop, keep their threads; repeated reconnects
    /// cannot pile up more than [`MAX_THREADS`]. Past it, reads are refused until one ends.
    #[test]
    fn stuck_reads_cannot_pile_up_threads_across_reconnects() {
        let (pool, gate) = pool();
        gate.set_stubborn(true);
        gate.hold("a");
        for generation in 1..=MAX_THREADS as u64 {
            let read = ticket("stuck", identity("a", generation), later());
            pool.submit(read).unwrap();
            until("the read starts", || gate.entered() == generation as usize);
            pool.end_server("a", Some(&identity("a", generation + 1)));
        }
        assert_eq!(pool.threads(), MAX_THREADS);
        assert_eq!(pool.pending(), 0, "every lane was closed");
        let next = ticket("next", identity("a", MAX_THREADS as u64 + 1), later());
        assert_eq!(pool.submit(next.clone()), Err(Kind::Failed));
        let other = ticket("other", identity("b", 1), later());
        assert_eq!(pool.submit(other), Err(Kind::Failed));

        gate.release("a");
        until("the stuck threads end", || pool.threads() == 0);
        assert_eq!(pool.ready(), 0, "their results were not wanted");
        pool.submit(next).unwrap();
        assert_eq!(ids(&pool, 1), ["next"]);
    }

    /// Results stay in the pool, bounded, until the copilot's thread takes them: readers wait for
    /// room, and give up when their call no longer wants the result. However many wait, one
    /// wakeup is pending; a take that leaves some behind wakes the thread again (Slice 6 review
    /// 1, replacing the unbounded relay).
    /// A read in progress that was cancelled or ran out of time has its link closed at the next
    /// cut, even while its reader ignores its stop. The lane's waiting reads go on through a new
    /// link and thread, and a read still wanted is never cut.
    #[test]
    fn an_unwanted_read_in_progress_is_cut_and_its_lane_goes_on() {
        for expired in [false, true] {
            let (pool, gate) = pool();
            gate.hold("web-01");
            gate.set_stubborn(true);
            let now = Instant::now();
            let deadline = now + Duration::from_secs(30);
            let first = ticket("first", identity("web-01", 1), deadline);
            pool.submit(first.clone()).unwrap();
            until("the first read starts", || gate.entered() == 1);
            let old = gate.open_links();
            pool.submit(ticket("second", identity("web-01", 1), later()))
                .unwrap();
            pool.cut_abandoned(now);
            assert!(gate.closed().is_empty(), "a wanted read is never cut");
            let at = if expired {
                deadline
            } else {
                first.cancel.store(true, Ordering::Release);
                now
            };
            pool.cut_abandoned(at);
            assert_eq!(gate.closed(), [identity("web-01", 1)], "expired {expired}");
            assert_eq!(gate.closed_links(), old);
            assert!(
                first.cancel.load(Ordering::Acquire),
                "its reader is told to stop"
            );
            until("the waiting read starts", || gate.entered() == 2);
            let new = gate.open_links();
            assert_eq!(new.len(), 1);
            assert_ne!(new, old, "on a new link");
            gate.release("web-01");
            let done = pool.next_done().expect("the waiting read goes on");
            assert_eq!(done.ticket.call_id, "second");
            assert!(pool.next_done().is_none(), "the cut read sends nothing");
            until("both threads end", || pool.threads() == 0);
        }
    }

    #[test]
    fn results_stay_bounded_until_taken() {
        let (pool, _gate) = pool();
        let wakeups = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&wakeups);
        pool.set_waker(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        });
        let total = COMPLETIONS + 3;
        let mut tickets = Vec::new();
        for n in 0..total {
            until("room on the lane", || pool.pending() < LANE_READS);
            let read = ticket(&n.to_string(), identity("a", 1), later());
            tickets.push(read.clone());
            pool.submit(read).unwrap();
            assert!(pool.ready() <= COMPLETIONS);
        }
        until("the pool is full", || pool.ready() == COMPLETIONS);
        thread::sleep(Duration::from_millis(20));
        assert_eq!(pool.ready(), COMPLETIONS, "never more than it holds");
        assert_eq!(pool.pending(), 3, "the rest wait for room");
        assert_eq!(wakeups.load(Ordering::SeqCst), 1);

        let first = pool.take_ready(4);
        assert_eq!(first.len(), 4);
        // By this thread, or by a reader that took the room first and is about to.
        until("more wait: woken again", || {
            wakeups.load(Ordering::SeqCst) == 2
        });
        // Four taken, three were waiting: one slot is left.
        until("the waiting readers take the room", || pool.pending() == 0);
        assert_eq!(pool.ready(), COMPLETIONS - 1);
        pool.submit(ticket("last", identity("a", 1), later()))
            .unwrap();
        until("the pool is full again", || pool.ready() == COMPLETIONS);

        // A reader waiting for room gives up once its result is no longer wanted.
        let unwanted = ticket("unwanted", identity("a", 1), later());
        pool.submit(unwanted.clone()).unwrap();
        thread::sleep(Duration::from_millis(20));
        assert_eq!(pool.pending(), 1, "waiting for room");
        unwanted.cancel.store(true, Ordering::Release);
        until("it gives up", || pool.threads() == 0);

        let mut taken = first.len();
        loop {
            let batch = pool.take_ready(4);
            if batch.is_empty() {
                break;
            }
            assert!(batch.iter().all(|done| done.ticket.call_id != "unwanted"));
            taken += batch.len();
        }
        assert_eq!(taken, total + 1);
    }

    /// A runaway result is refused: the host is told the limit, and the pool checks it again.
    #[test]
    fn an_oversized_result_is_refused_before_it_is_kept() {
        let (pool, gate) = pool();
        gate.size.store(RAW_RESULT_LIMIT + 1, Ordering::SeqCst);
        pool.submit(ticket("over", identity("a", 1), later()))
            .unwrap();
        until("a result", || pool.ready() == 1);
        assert_eq!(
            pool.take_ready(1)[0].result,
            Err(Kind::Failed),
            "the host stopped"
        );
        gate.size.store(RAW_RESULT_LIMIT, Ordering::SeqCst);
        pool.submit(ticket("big", identity("a", 1), later()))
            .unwrap();
        until("a result", || pool.ready() == 1);
        assert_eq!(pool.take_ready(1)[0].result, Err(Kind::TooLarge));
        gate.size.store(RAW_RESULT_LIMIT - 1024, Ordering::SeqCst);
        pool.submit(ticket("fits", identity("a", 1), later()))
            .unwrap();
        until("a result", || pool.ready() == 1);
        assert!(pool.take_ready(1)[0].result.is_ok());
    }
}
