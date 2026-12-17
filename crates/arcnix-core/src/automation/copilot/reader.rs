//! Server reads off the copilot's thread (Slice 6).
//!
//! The thread that runs the runtime's messages must never wait for a server: retiring the runtime,
//! cancelling a call, expiring a card and the turn limits all run there. [`Executor::admit`] turns
//! a read into a [`ReadTicket`], and this pool reads it on a thread of its own and returns a
//! [`ReadDone`] through a bounded channel. The executor's [`Executor::complete`] then decides what,
//! if anything, leaves.
//!
//! The rules (owner decisions D1–D3, Slice 5 review 8):
//!
//! - **A lane per server generation.** Reads of one server, account and SSH connection generation
//!   run one at a time, in order; at most [`LANE_WAITING`] wait behind the one in progress, and any
//!   more are refused. Servers read in parallel.
//! - **Deadlines before work.** A waiting read whose deadline passed, or whose call no longer wants
//!   it, is skipped before it starts. Its deadline is absolute, so time spent waiting counts.
//! - **Bounded threads.** At most [`MAX_THREADS`] reader threads live at once, counting threads
//!   whose lane was closed while they were stuck in a read. Past that, reads are refused until one
//!   ends: repeated reconnects or restarts cannot pile up threads.
//! - **Bounded results.** A raw result larger than [`RAW_RESULT_LIMIT`] is refused on the reader's
//!   thread, before it is queued. The completion channel holds at most [`COMPLETIONS`] results; a
//!   reader that finds it full waits, never the copilot's thread.
//! - **Closing.** When a server's SSH generation ends, or the runtime connection is retired, its
//!   lanes close: their reads are told to stop and their connections closed ([`ToolHost::close`]).
//!   A read already in progress finishes or fails on its own thread, and its result is dropped.
//!
//! [`Executor::admit`]: super::executor::Executor::admit
//! [`Executor::complete`]: super::executor::Executor::complete
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Instant;

use serde_json::Value;

use super::canonical::canonical;
use super::executor::{Identity, Kind, ReadTicket, ToolHost};

/// Reads that may wait behind the one in progress on a lane (owner decision D2).
pub const LANE_WAITING: usize = 4;
/// Reader threads alive at once, including those still stuck in a read after their lane closed.
pub const MAX_THREADS: usize = 8;
/// The largest raw result a reader passes on. The tools' own limits are far smaller (64 KiB after
/// fitting); this only keeps a runaway reader from queueing unbounded memory.
pub const RAW_RESULT_LIMIT: usize = 4 * 1024 * 1024;
/// Results the completion channel holds.
pub const COMPLETIONS: usize = MAX_THREADS * (1 + LANE_WAITING);

/// A read's result, for [`super::executor::Executor::complete`].
#[derive(Debug)]
pub struct ReadDone {
    pub ticket: ReadTicket,
    pub result: Result<Value, Kind>,
}

/// Server, account and SSH connection generation.
type LaneKey = (String, String, Option<u64>);

fn key(identity: &Identity) -> LaneKey {
    (
        identity.server.clone(),
        identity.account.clone(),
        identity.ssh_generation,
    )
}

struct Lane {
    /// Which thread serves it: a lane closed and opened again gets a new id, so a thread still
    /// stuck in the old one's read never serves the new one.
    id: u64,
    waiting: VecDeque<ReadTicket>,
    running: Option<ReadTicket>,
}

impl Lane {
    fn stop(&self) {
        for ticket in self.waiting.iter().chain(&self.running) {
            ticket.cancel.store(true, Ordering::Release);
        }
    }
}

struct Lanes {
    lanes: HashMap<LaneKey, Lane>,
    /// Every server generation read since it was last closed: its connection may be open.
    opened: HashSet<LaneKey>,
}

struct Shared<H> {
    host: Arc<H>,
    lanes: Mutex<Lanes>,
    threads: AtomicUsize,
    next: AtomicU64,
    done: SyncSender<ReadDone>,
}

impl<H> Shared<H> {
    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The reader threads and their lanes. One pool outlives runtime restarts, so its thread bound
/// holds across them.
pub struct Pool<H: ToolHost> {
    shared: Arc<Shared<H>>,
    completions: Mutex<Option<Receiver<ReadDone>>>,
}

impl<H: ToolHost> Pool<H> {
    pub fn new(host: Arc<H>) -> Self {
        let (done, completions) = mpsc::sync_channel(COMPLETIONS);
        Self {
            shared: Arc::new(Shared {
                host,
                lanes: Mutex::new(Lanes {
                    lanes: HashMap::new(),
                    opened: HashSet::new(),
                }),
                threads: AtomicUsize::new(0),
                next: AtomicU64::new(0),
                done,
            }),
            completions: Mutex::new(Some(completions)),
        }
    }

    pub fn host(&self) -> &Arc<H> {
        &self.shared.host
    }

    /// The results, once: the copilot's thread delivers them as its own input.
    pub fn take_completions(&self) -> Option<Receiver<ReadDone>> {
        self.completions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Queues a read on its lane, starting a thread for the lane if none serves it. Refused, with
    /// the kind to answer, when the lane is full or no thread may start.
    pub fn submit(&self, ticket: ReadTicket) -> Result<(), Kind> {
        let key = key(&ticket.identity);
        let mut lanes = self.shared.lock();
        if let Some(lane) = lanes.lanes.get_mut(&key) {
            if lane.waiting.len() >= LANE_WAITING {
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
        lanes.lanes.insert(
            key.clone(),
            Lane {
                id,
                waiting: VecDeque::from([ticket]),
                running: None,
            },
        );
        lanes.opened.insert(key.clone());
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

    /// A server's SSH connection is now `account` at generation `keep` (`None`: disconnected).
    /// Its lanes for any other account or generation close, and their connections with them.
    pub fn end_generation(&self, server: &str, account: &str, keep: Option<u64>) {
        self.close_where(|(s, a, generation)| s == server && (a != account || *generation != keep));
    }

    /// The runtime connection is retired: every lane closes, and every connection with it. The next
    /// read opens what it needs again.
    pub fn close_all(&self) {
        self.close_where(|_| true);
    }

    fn close_where(&self, matching: impl Fn(&LaneKey) -> bool) {
        let closed: Vec<LaneKey> = {
            let mut lanes = self.shared.lock();
            let keys: Vec<LaneKey> = lanes
                .opened
                .iter()
                .filter(|k| matching(k))
                .cloned()
                .collect();
            for key in &keys {
                lanes.opened.remove(key);
                if let Some(lane) = lanes.lanes.remove(key) {
                    lane.stop();
                }
            }
            keys
        };
        // Outside the lock: closing must not block submissions.
        for (server, account, ssh_generation) in closed {
            self.shared.host.close(&Identity {
                server,
                account,
                ssh_generation,
            });
        }
    }

    /// Reader threads alive, including any stuck in a read after their lane closed.
    pub fn threads(&self) -> usize {
        self.shared.threads.load(Ordering::Acquire)
    }

    /// The next result from `completions`, waiting while reads are still waiting or in progress;
    /// `None` once none is left. For tests, whose fake reads return at once.
    #[cfg(test)]
    pub(crate) fn next_done(&self, completions: &Receiver<ReadDone>) -> Option<ReadDone> {
        let until = Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Ok(done) = completions.try_recv() {
                return Some(done);
            }
            // A thread sends its result before it looks for its next read, so once none is
            // pending every result is in the channel.
            if self.pending() == 0 {
                return completions.try_recv().ok();
            }
            assert!(Instant::now() < until, "a fake read did not finish");
            thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Reads waiting or in progress on open lanes.
    pub fn pending(&self) -> usize {
        let lanes = self.shared.lock();
        lanes
            .lanes
            .values()
            .map(|lane| lane.waiting.len() + usize::from(lane.running.is_some()))
            .sum()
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
        let ticket = {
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
            ticket
        };
        let result = shared
            .host
            .fetch(&ticket.args, &ticket.identity, &ticket.cancel)
            .map_err(|_| Kind::Failed)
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
        if shared.done.send(ReadDone { ticket, result }).is_err() {
            return;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::automation::copilot::executor::Args;

    /// A server reader whose reads of held servers wait until released, or until told to stop,
    /// unless it is stubborn: then they ignore the stop, as a read stuck in the network would.
    #[derive(Default)]
    pub(crate) struct Gate {
        held: Mutex<HashSet<String>>,
        stubborn: AtomicBool,
        /// Each read's result is this many bytes of text.
        size: AtomicUsize,
        /// Reads that started, and those that saw their stop.
        entered: AtomicUsize,
        stopped: AtomicUsize,
        fetched: Mutex<Vec<String>>,
        closed: Mutex<Vec<Identity>>,
    }

    impl Gate {
        pub(crate) fn hold(&self, server: &str) {
            self.held.lock().unwrap().insert(server.into());
        }
        pub(crate) fn release(&self, server: &str) {
            self.held.lock().unwrap().remove(server);
        }
        pub(crate) fn entered(&self) -> usize {
            self.entered.load(Ordering::SeqCst)
        }
        pub(crate) fn stopped(&self) -> usize {
            self.stopped.load(Ordering::SeqCst)
        }
        pub(crate) fn closed(&self) -> Vec<Identity> {
            self.closed.lock().unwrap().clone()
        }
        pub(crate) fn set_stubborn(&self, stubborn: bool) {
            self.stubborn.store(stubborn, Ordering::SeqCst);
        }
    }

    impl ToolHost for Gate {
        fn fetch(
            &self,
            _: &Args,
            identity: &Identity,
            cancel: &AtomicBool,
        ) -> Result<Value, String> {
            self.entered.fetch_add(1, Ordering::SeqCst);
            let until = Instant::now() + Duration::from_secs(10);
            while self.held.lock().unwrap().contains(&identity.server) {
                if cancel.load(Ordering::Acquire) && !self.stubborn.load(Ordering::SeqCst) {
                    self.stopped.fetch_add(1, Ordering::SeqCst);
                    return Err("stopped".into());
                }
                assert!(Instant::now() < until, "a held read was never released");
                thread::sleep(Duration::from_millis(1));
            }
            self.fetched.lock().unwrap().push(identity.server.clone());
            let size = self.size.load(Ordering::SeqCst);
            Ok(json!({"lines": [identity.server.clone(), "x".repeat(size)], "version": "v1"}))
        }
        fn known_secrets(&self, _: &Identity) -> Vec<String> {
            Vec::new()
        }
        fn close(&self, identity: &Identity) {
            self.closed.lock().unwrap().push(identity.clone());
        }
    }

    fn identity(server: &str, generation: u64) -> Identity {
        identity_as(server, "deploy", generation)
    }

    fn identity_as(server: &str, account: &str, generation: u64) -> Identity {
        Identity {
            server: server.into(),
            account: account.into(),
            ssh_generation: Some(generation),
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
        }
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    pub(crate) fn until(what: &str, done: impl Fn() -> bool) {
        let limit = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < limit, "timed out waiting: {what}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn pool() -> (Pool<Gate>, Arc<Gate>, Receiver<ReadDone>) {
        let gate = Arc::new(Gate::default());
        let pool = Pool::new(Arc::clone(&gate));
        let done = pool.take_completions().unwrap();
        (pool, gate, done)
    }

    fn ids(done: &Receiver<ReadDone>, count: usize) -> Vec<String> {
        (0..count)
            .map(|_| {
                done.recv_timeout(Duration::from_secs(10))
                    .expect("a result")
                    .ticket
                    .call_id
            })
            .collect()
    }

    /// D2: one read at a time per server generation, four waiting, the rest refused; the lane's
    /// reads finish in order.
    #[test]
    fn a_lane_reads_one_at_a_time_and_refuses_overflow() {
        let (pool, gate, done) = pool();
        gate.hold("a");
        pool.submit(ticket("1", identity("a", 1), later())).unwrap();
        until("the first read starts", || gate.entered() == 1);
        for n in 2..=1 + LANE_WAITING {
            pool.submit(ticket(&n.to_string(), identity("a", 1), later()))
                .unwrap();
        }
        let overflow = ticket("6", identity("a", 1), later());
        assert_eq!(pool.submit(overflow), Err(Kind::Failed));
        assert_eq!(pool.pending(), 1 + LANE_WAITING);
        assert_eq!(gate.entered(), 1, "the waiting reads have not started");
        gate.release("a");
        assert_eq!(ids(&done, 5), ["1", "2", "3", "4", "5"]);
        until("the lane ends", || pool.threads() == 0);
    }

    /// Servers read in parallel: a stuck server holds up only its own lane.
    #[test]
    fn a_stuck_server_holds_up_only_its_own_lane() {
        let (pool, gate, done) = pool();
        gate.hold("a");
        pool.submit(ticket("a-1", identity("a", 1), later()))
            .unwrap();
        until("a's read starts", || gate.entered() == 1);
        pool.submit(ticket("b-1", identity("b", 1), later()))
            .unwrap();
        assert_eq!(ids(&done, 1), ["b-1"]);
        gate.release("a");
        assert_eq!(ids(&done, 1), ["a-1"]);
    }

    /// A waiting read whose deadline passed, or whose call no longer wants it, never starts.
    #[test]
    fn a_waiting_read_out_of_time_or_unwanted_never_starts() {
        let (pool, gate, done) = pool();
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
        assert_eq!(ids(&done, 2), ["1", "4"]);
        until("the lane ends", || pool.threads() == 0);
        assert_eq!(gate.entered(), 2, "only two reads started");
        assert!(done.try_recv().is_err());
    }

    /// A server's SSH generation ends: its reads are told to stop and its connection closes. Its
    /// stopped read sends nothing; the other server's lane carries on. Retiring the runtime closes
    /// every connection read since.
    #[test]
    fn ending_a_generation_stops_only_its_own_reads() {
        let (pool, gate, done) = pool();
        gate.hold("a");
        gate.hold("b");
        let running = ticket("a-1", identity("a", 1), later());
        let waiting = ticket("a-2", identity("a", 1), later());
        let other = ticket("b-1", identity("b", 1), later());
        pool.submit(running.clone()).unwrap();
        pool.submit(waiting.clone()).unwrap();
        pool.submit(other.clone()).unwrap();
        until("both reads start", || gate.entered() == 2);

        pool.end_generation("a", "deploy", Some(2));
        assert!(running.cancel.load(Ordering::Acquire));
        assert!(waiting.cancel.load(Ordering::Acquire));
        assert!(!other.cancel.load(Ordering::Acquire));
        assert_eq!(gate.closed(), [identity("a", 1)]);
        until("a's read stops", || gate.stopped() == 1);
        until("a's thread ends", || pool.threads() == 1);
        assert_eq!(pool.pending(), 1, "only b's read is left");

        // A new generation reads on a new lane.
        pool.submit(ticket("a-3", identity("a", 2), later()))
            .unwrap();
        gate.release("a");
        assert_eq!(ids(&done, 1), ["a-3"]);
        gate.release("b");
        assert_eq!(ids(&done, 1), ["b-1"]);
        assert!(done.try_recv().is_err(), "the stopped reads sent nothing");

        // Another account on the same server: the old account's lane closes with it.
        pool.submit(ticket("b-2", identity("b", 1), later()))
            .unwrap();
        assert_eq!(ids(&done, 1), ["b-2"]);
        pool.end_generation("b", "root", Some(1));
        assert_eq!(gate.closed()[1..], [identity("b", 1)]);

        pool.close_all();
        let mut closed = gate.closed();
        closed.sort_by(|x, y| (&x.server, x.ssh_generation).cmp(&(&y.server, y.ssh_generation)));
        assert_eq!(
            closed,
            [identity("a", 1), identity("a", 2), identity("b", 1)]
        );
    }

    /// Reads stuck in the network, ignoring their stop, keep their threads; repeated reconnects
    /// cannot pile up more than [`MAX_THREADS`]. Past it, reads are refused until one ends.
    #[test]
    fn stuck_reads_cannot_pile_up_threads_across_reconnects() {
        let (pool, gate, done) = pool();
        gate.set_stubborn(true);
        gate.hold("a");
        for generation in 1..=MAX_THREADS as u64 {
            let read = ticket("stuck", identity("a", generation), later());
            pool.submit(read).unwrap();
            until("the read starts", || gate.entered() == generation as usize);
            pool.end_generation("a", "deploy", Some(generation + 1));
        }
        assert_eq!(pool.threads(), MAX_THREADS);
        assert_eq!(pool.pending(), 0, "every lane was closed");
        let next = ticket("next", identity("a", MAX_THREADS as u64 + 1), later());
        assert_eq!(pool.submit(next.clone()), Err(Kind::Failed));
        let other = ticket("other", identity("b", 1), later());
        assert_eq!(pool.submit(other), Err(Kind::Failed));

        gate.release("a");
        until("the stuck threads end", || pool.threads() == 0);
        assert!(done.try_recv().is_err(), "their results were not wanted");
        pool.submit(next).unwrap();
        assert_eq!(ids(&done, 1), ["next"]);
    }

    /// A runaway result is refused on the reader's thread, before it is queued.
    #[test]
    fn an_oversized_result_is_refused_before_it_is_queued() {
        let (pool, gate, done) = pool();
        gate.size.store(RAW_RESULT_LIMIT, Ordering::SeqCst);
        pool.submit(ticket("big", identity("a", 1), later()))
            .unwrap();
        let result = done.recv_timeout(Duration::from_secs(10)).unwrap().result;
        assert_eq!(result, Err(Kind::TooLarge));
        gate.size.store(RAW_RESULT_LIMIT - 1024, Ordering::SeqCst);
        pool.submit(ticket("fits", identity("a", 1), later()))
            .unwrap();
        assert!(
            done.recv_timeout(Duration::from_secs(10))
                .unwrap()
                .result
                .is_ok()
        );
    }
}
