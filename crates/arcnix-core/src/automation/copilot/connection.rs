//! One OUP connection to the runtime: line framing, request ids and routing.
//!
//! A reader thread parses the runtime's stdout line by line, with a [`MAX_LINE_BYTES`] limit.
//! Answers go to the request that is waiting for them, and everything else is delivered in order as
//! [`Event`]s. An overlong or invalid line ends the connection, and every waiting request fails
//! with [`CallError::Closed`].
//!
//! Each connection has its own generation, and everything it reads carries it. A runtime restart
//! makes a new connection, so a consumer can refuse anything stamped with an older generation.
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};
use std::{fmt, thread};

use serde_json::Value;

use super::protocol::{Frame, FrameError, MAX_LINE_BYTES, RpcError, parse_frame, request_line};

static GENERATIONS: AtomicU64 = AtomicU64::new(1);

/// A notification, or a request the runtime makes of Arcnix.
#[derive(Clone, Debug, PartialEq)]
pub struct Inbound {
    /// The connection that read it.
    pub generation: u64,
    /// Its position among the connection's inbound messages, from 0.
    pub seq: u64,
    pub method: String,
    pub params: Value,
    pub id: Option<Value>,
    /// When it was decoded: a call's time runs from here, however long it then waits in a queue.
    pub received: Instant,
}

/// What a connection delivers, in the order it read it.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Inbound(Inbound),
    /// The connection ended. Nothing follows.
    Closed {
        generation: u64,
        reason: CloseReason,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    EndOfStream,
    LineTooLong,
    InvalidLine(FrameError),
    ReadFailed(io::ErrorKind),
}

/// Why a request got no result.
#[derive(Clone, Debug, PartialEq)]
pub enum CallError {
    /// The runtime answered with an error.
    Rpc(RpcError),
    /// The connection ended before the answer arrived.
    Closed,
    /// The connection was retired before the answer arrived, or before the request was written. A
    /// request that was written may still have reached the runtime: it is not sent again.
    Retired,
    /// No answer arrived in time. A late answer is discarded.
    TimedOut,
    /// The request could not be written.
    Write(io::ErrorKind),
}
impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rpc(error) => write!(f, "the copilot runtime refused the request: {error}"),
            Self::Closed => f.write_str("the copilot runtime connection ended"),
            Self::Retired => f.write_str("the copilot runtime connection was replaced"),
            Self::TimedOut => f.write_str("the copilot runtime did not answer in time"),
            Self::Write(kind) => write!(f, "cannot write to the copilot runtime: {kind}"),
        }
    }
}
impl std::error::Error for CallError {}

type Answer = Result<Value, CallError>;

/// The requests waiting for an answer, and whether more may be written.
struct Waiting {
    /// False once the reader has stopped.
    open: bool,
    /// Set by [`Connection::retire`]: nothing more is admitted.
    retired: bool,
    pending: HashMap<String, SyncSender<Answer>>,
}
impl Waiting {
    fn fail_all(&mut self, error: &CallError) {
        for (_, answer) in self.pending.drain() {
            let _ = answer.try_send(Err(error.clone()));
        }
    }
}

struct Shared {
    generation: u64,
    waiting: Mutex<Waiting>,
    next_id: AtomicU64,
}
impl Shared {
    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn close(&self) {
        let mut waiting = self.waiting();
        waiting.open = false;
        waiting.fail_all(&CallError::Closed);
    }
    fn forget(&self, id: &str) {
        self.waiting().pending.remove(id);
    }
}

/// A request that has been written and not yet answered. It belongs to the connection that wrote
/// it: waiting for it, and giving up on it, only ever touch that connection.
pub struct Ticket {
    id: String,
    answer: Receiver<Answer>,
    sent_at: Instant,
    owner: Arc<Shared>,
}
impl Ticket {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The generation of the connection that wrote the request.
    pub fn generation(&self) -> u64 {
        self.owner.generation
    }

    /// Waits for the answer, at most `timeout` after the request was written.
    pub fn wait(self, timeout: Duration) -> Result<Value, CallError> {
        let left = timeout.saturating_sub(self.sent_at.elapsed());
        match self.answer.recv_timeout(left) {
            Ok(answer) => answer,
            Err(RecvTimeoutError::Timeout) => {
                self.owner.forget(&self.id);
                Err(CallError::TimedOut)
            }
            Err(RecvTimeoutError::Disconnected) => Err(CallError::Closed),
        }
    }
}
impl fmt::Debug for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ticket")
            .field("id", &self.id)
            .field("generation", &self.owner.generation)
            .finish_non_exhaustive()
    }
}

pub struct Connection {
    shared: Arc<Shared>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Option<Child>>,
}
impl Connection {
    /// Starts `command` with piped stdin and stdout. Its stderr is left as the caller configured
    /// it. Dropping the connection does not stop the process: call [`Connection::kill`].
    pub fn spawn(command: &mut Command) -> io::Result<(Self, Receiver<Event>)> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let (connection, events) = Self::from_streams(io::BufReader::new(stdout), stdin);
        *connection
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(child);
        Ok((connection, events))
    }

    /// A connection over any pair of streams. The reader thread ends when `reader` does.
    pub fn from_streams(
        reader: impl BufRead + Send + 'static,
        writer: impl Write + Send + 'static,
    ) -> (Self, Receiver<Event>) {
        let shared = Arc::new(Shared {
            generation: GENERATIONS.fetch_add(1, Ordering::Relaxed),
            waiting: Mutex::new(Waiting {
                open: true,
                retired: false,
                pending: HashMap::new(),
            }),
            next_id: AtomicU64::new(1),
        });
        let (events, received) = mpsc::channel();
        let reading = Arc::clone(&shared);
        thread::Builder::new()
            .name(format!("copilot-oup-{}", shared.generation))
            .spawn(move || read_loop(reader, &reading, &events))
            .expect("the reader thread starts");
        (
            Self {
                shared,
                writer: Mutex::new(Box::new(writer)),
                child: Mutex::new(None),
            },
            received,
        )
    }

    pub fn generation(&self) -> u64 {
        self.shared.generation
    }

    /// The process this connection started, if it started one.
    pub fn process(&self) -> Option<u32> {
        let child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        child.as_ref().map(Child::id)
    }

    /// Whether the connection has ended.
    pub fn is_closed(&self) -> bool {
        !self.shared.waiting().open
    }

    /// Marks the connection as replaced. From then on no request is admitted, every request still
    /// waiting fails with [`CallError::Retired`], and a later answer is discarded. A request
    /// admitted just before may still finish writing; it counts as possibly delivered. Messages
    /// already queued as [`Event`]s keep their generation, so consumers refuse them by it.
    pub fn retire(&self) {
        let mut waiting = self.shared.waiting();
        waiting.retired = true;
        waiting.fail_all(&CallError::Retired);
    }

    pub fn is_retired(&self) -> bool {
        self.shared.waiting().retired
    }

    /// Writes a request. Its answer is registered before the line is written, so it cannot be
    /// missed. Writing blocks while the runtime does not read its input; only stopping the runtime
    /// ends such a wait, and the request then fails with [`CallError::Retired`]: it was admitted,
    /// so part of it may have reached the runtime.
    pub fn begin(&self, method: &str, params: Value) -> Result<Ticket, CallError> {
        let id = format!("r{}", self.shared.next_id.fetch_add(1, Ordering::Relaxed));
        let (answer, receiver) = mpsc::sync_channel(1);
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        {
            // Admission and retirement take the same lock: a request is admitted before
            // retirement, or refused.
            let mut waiting = self.shared.waiting();
            if waiting.retired {
                return Err(CallError::Retired);
            }
            if !waiting.open {
                return Err(CallError::Closed);
            }
            waiting.pending.insert(id.clone(), answer);
        }
        let line = request_line(&id, method, params);
        if let Err(error) = writer.write_all(&line).and_then(|()| writer.flush()) {
            self.shared.forget(&id);
            if self.is_retired() {
                return Err(CallError::Retired);
            }
            return Err(CallError::Write(error.kind()));
        }
        Ok(Ticket {
            id,
            answer: receiver,
            sent_at: Instant::now(),
            owner: Arc::clone(&self.shared),
        })
    }

    /// Waits for a request's answer, at most `timeout` after it was written. The ticket is finished
    /// against the connection that wrote it, whichever connection this is.
    pub fn finish(&self, ticket: Ticket, timeout: Duration) -> Result<Value, CallError> {
        ticket.wait(timeout)
    }

    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, CallError> {
        self.begin(method, params)?.wait(timeout)
    }

    /// The child's stderr, if it was piped and has not been taken yet.
    pub fn take_stderr(&self) -> Option<ChildStderr> {
        self.child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(|child| child.stderr.take())
    }

    /// Retires the connection and closes the runtime's input, which asks it to exit. A child that
    /// has not exited `grace` after the call is killed and reaped. Returns whether it exited by
    /// itself.
    ///
    /// A request still being written holds the input while the runtime does not read it. The input
    /// is then closed as soon as that write ends, and the deadline does not wait for it: killing
    /// the child is what ends the write.
    pub fn stop(&self, grace: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + grace;
        self.retire();
        let mut input_open = !self.close_input();
        let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(child) = child.as_mut() else {
            return Ok(true);
        };
        loop {
            if child.try_wait()?.is_some() {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                child.kill()?;
                child.wait()?;
                return Ok(false);
            }
            if input_open {
                input_open = !self.close_input();
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Replaces the runtime's input with a sink, which closes it, unless a write holds it.
    fn close_input(&self) -> bool {
        let mut writer = match self.writer.try_lock() {
            Ok(writer) => writer,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        *writer = Box::new(io::sink());
        true
    }

    /// Stops the child process, if this connection started one.
    pub fn kill(&self) -> io::Result<()> {
        match self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            Some(child) => child.kill().and_then(|()| child.wait().map(drop)),
            None => Ok(()),
        }
    }
}

fn read_loop(mut reader: impl BufRead, shared: &Shared, events: &Sender<Event>) {
    let mut line = Vec::new();
    let mut seq = 0;
    let reason = loop {
        line.clear();
        match read_line(&mut reader, &mut line) {
            Ok(Line::End) => break CloseReason::EndOfStream,
            Ok(Line::TooLong) => break CloseReason::LineTooLong,
            Ok(Line::Read) if line.iter().all(u8::is_ascii_whitespace) => continue,
            Ok(Line::Read) => {}
            Err(error) => break CloseReason::ReadFailed(error.kind()),
        }
        match parse_frame(&line) {
            Ok(Frame::Response { id, outcome }) => {
                // A request failed by retirement or a timeout is no longer here: its answer is
                // discarded.
                let waiting = shared.waiting().pending.remove(&id);
                if let Some(answer) = waiting {
                    let _ = answer.try_send(outcome.map_err(CallError::Rpc));
                }
            }
            Ok(Frame::Inbound { method, params, id }) => {
                let inbound = Inbound {
                    generation: shared.generation,
                    seq,
                    method,
                    params,
                    id,
                    received: Instant::now(),
                };
                seq += 1;
                // Nobody may listen any more, but answers can still be awaited.
                let _ = events.send(Event::Inbound(inbound));
            }
            Err(error) => break CloseReason::InvalidLine(error),
        }
    };
    shared.close();
    let _ = events.send(Event::Closed {
        generation: shared.generation,
        reason,
    });
}

enum Line {
    Read,
    TooLong,
    End,
}

/// Reads one line into `line`, without its newline, stopping at [`MAX_LINE_BYTES`].
fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<Line> {
    loop {
        let buffer = match reader.fill_buf() {
            Ok(buffer) => buffer,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if buffer.is_empty() {
            // A last line without a newline is still a line; an empty one means the stream ended.
            return Ok(if line.is_empty() {
                Line::End
            } else {
                Line::Read
            });
        }
        let (take, done) = match buffer.iter().position(|byte| *byte == b'\n') {
            Some(newline) => (newline, true),
            None => (buffer.len(), false),
        };
        if line.len() + take > MAX_LINE_BYTES {
            return Ok(Line::TooLong);
        }
        line.extend_from_slice(&buffer[..take]);
        reader.consume(if done { take + 1 } else { take });
        if done {
            return Ok(Line::Read);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, PipeWriter, Read};

    use serde_json::json;

    use super::*;

    /// A connection whose runtime side the test writes and reads by hand.
    struct Peer {
        connection: Connection,
        events: Receiver<Event>,
        to_client: PipeWriter,
        from_client: BufReader<io::PipeReader>,
    }
    impl Peer {
        fn new() -> Self {
            let (client_reads, to_client) = io::pipe().unwrap();
            let (from_client, client_writes) = io::pipe().unwrap();
            let (connection, events) =
                Connection::from_streams(BufReader::new(client_reads), client_writes);
            Self {
                connection,
                events,
                to_client,
                from_client: BufReader::new(from_client),
            }
        }
        fn write(&mut self, value: Value) {
            let mut line = serde_json::to_vec(&value).unwrap();
            line.push(b'\n');
            self.to_client.write_all(&line).unwrap();
        }
        fn read_request(&mut self) -> Value {
            let mut line = String::new();
            self.from_client.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        }
        fn next_event(&self) -> Event {
            self.events.recv_timeout(Duration::from_secs(5)).unwrap()
        }
    }

    #[test]
    fn answers_reach_their_requests_and_messages_keep_their_order() {
        let mut peer = Peer::new();
        let first = peer
            .connection
            .begin("session/open", json!({"a": 1}))
            .unwrap();
        let second = peer.connection.begin("session/hydrate", json!({})).unwrap();
        let (one, two) = (peer.read_request(), peer.read_request());
        assert_eq!(
            (one["method"].as_str(), one["params"]["a"].as_i64()),
            (Some("session/open"), Some(1))
        );
        assert_ne!(one["id"], two["id"]);
        peer.write(json!({"jsonrpc": "2.0", "method": "projection/envelope", "params": {"n": 1}}));
        peer.write(json!({"jsonrpc": "2.0", "id": two["id"], "result": "second"}));
        peer.write(json!({"jsonrpc": "2.0", "method": "turn/steer_dropped", "params": {"n": 2}}));
        peer.write(
            json!({"jsonrpc": "2.0", "id": one["id"], "error": {"code": -32602, "message": "no"}}),
        );
        let wait = Duration::from_secs(5);
        assert_eq!(peer.connection.finish(second, wait), Ok(json!("second")));
        assert_eq!(
            peer.connection.finish(first, wait),
            Err(CallError::Rpc(RpcError {
                code: -32602,
                message: "no".into(),
                data: None
            }))
        );
        let generation = peer.connection.generation();
        for (seq, method) in [(0, "projection/envelope"), (1, "turn/steer_dropped")] {
            match peer.next_event() {
                Event::Inbound(inbound) => {
                    assert_eq!(
                        (inbound.generation, inbound.seq, inbound.method.as_str()),
                        (generation, seq, method)
                    )
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[test]
    fn every_connection_has_its_own_generation() {
        let (one, two) = (Peer::new(), Peer::new());
        assert_ne!(one.connection.generation(), two.connection.generation());
        assert!(!one.connection.is_retired());
        one.connection.retire();
        assert!(one.connection.is_retired() && !two.connection.is_retired());
    }

    /// Slice 1 review, finding 1: a retired connection admits nothing, wakes its waiters and
    /// discards a later answer.
    #[test]
    fn a_retired_connection_admits_nothing_and_drops_late_answers() {
        let mut peer = Peer::new();
        let pending = peer.connection.begin("session/hydrate", json!({})).unwrap();
        let waited = peer.connection.begin("session/open", json!({})).unwrap();
        let (first, _) = (peer.read_request(), peer.read_request());
        let waiter = thread::spawn(move || waited.wait(Duration::from_secs(20)));
        thread::sleep(Duration::from_millis(50));
        let retired_at = Instant::now();
        peer.connection.retire();
        assert_eq!(waiter.join().unwrap(), Err(CallError::Retired));
        assert!(retired_at.elapsed() < Duration::from_secs(5));
        assert_eq!(
            peer.connection.begin("turn/start", json!({})).unwrap_err(),
            CallError::Retired
        );
        peer.write(json!({"jsonrpc": "2.0", "id": first["id"], "result": "after retirement"}));
        peer.write(json!({"jsonrpc": "2.0", "method": "projection/envelope", "params": {}}));
        assert!(matches!(peer.next_event(), Event::Inbound(_)));
        assert_eq!(
            peer.connection.finish(pending, Duration::from_secs(1)),
            Err(CallError::Retired)
        );
        assert!(!peer.connection.is_closed());
    }

    /// Slice 1 review, finding 1: a ticket only ever touches the connection that wrote it.
    #[test]
    fn a_ticket_belongs_to_its_own_connection() {
        let (mut a, mut b) = (Peer::new(), Peer::new());
        let from_a = a.connection.begin("session/hydrate", json!({})).unwrap();
        let from_b = b.connection.begin("session/hydrate", json!({})).unwrap();
        assert_eq!(from_a.id(), from_b.id());
        assert_eq!(
            (from_a.generation(), from_b.generation()),
            (a.connection.generation(), b.connection.generation())
        );
        let (request_a, request_b) = (a.read_request(), b.read_request());
        // Finishing A's ticket through B times out against A, and leaves B's own request waiting.
        assert_eq!(
            b.connection.finish(from_a, Duration::ZERO),
            Err(CallError::TimedOut)
        );
        b.write(json!({"jsonrpc": "2.0", "id": request_b["id"], "result": "b"}));
        assert_eq!(
            b.connection.finish(from_b, Duration::from_secs(5)),
            Ok(json!("b"))
        );
        // A's request was given up, so its answer is discarded.
        a.write(json!({"jsonrpc": "2.0", "id": request_a["id"], "result": "a"}));
        let again = a.connection.begin("session/hydrate", json!({})).unwrap();
        let request = a.read_request();
        a.write(json!({"jsonrpc": "2.0", "id": request["id"], "result": "a2"}));
        assert_eq!(again.wait(Duration::from_secs(5)), Ok(json!("a2")));
    }

    #[test]
    fn an_overlong_line_ends_the_connection_and_fails_waiting_requests() {
        let mut peer = Peer::new();
        let ticket = peer.connection.begin("session/hydrate", json!({})).unwrap();
        peer.read_request();
        let writer = thread::spawn(move || {
            let chunk = vec![b'x'; 1 << 20];
            for _ in 0..=MAX_LINE_BYTES / chunk.len() {
                if peer.to_client.write_all(&chunk).is_err() {
                    break;
                }
            }
            peer.events
        });
        assert_eq!(
            peer.connection.finish(ticket, Duration::from_secs(20)),
            Err(CallError::Closed)
        );
        let events = writer.join().unwrap();
        assert_eq!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            Event::Closed {
                generation: peer.connection.generation(),
                reason: CloseReason::LineTooLong
            }
        );
        assert!(peer.connection.is_closed());
        assert_eq!(
            peer.connection.begin("turn/start", json!({})).unwrap_err(),
            CallError::Closed
        );
    }

    #[test]
    fn an_invalid_line_ends_the_connection() {
        let mut peer = Peer::new();
        peer.to_client.write_all(b"{not json\n").unwrap();
        assert_eq!(
            peer.next_event(),
            Event::Closed {
                generation: peer.connection.generation(),
                reason: CloseReason::InvalidLine(FrameError::NotJson)
            }
        );
    }

    #[test]
    fn a_late_answer_after_a_timeout_is_discarded() {
        let mut peer = Peer::new();
        let ticket = peer.connection.begin("session/hydrate", json!({})).unwrap();
        let request = peer.read_request();
        assert_eq!(
            peer.connection.finish(ticket, Duration::from_millis(50)),
            Err(CallError::TimedOut)
        );
        peer.write(json!({"jsonrpc": "2.0", "id": request["id"], "result": "late"}));
        peer.write(json!({"jsonrpc": "2.0", "method": "projection/envelope", "params": {}}));
        assert!(matches!(peer.next_event(), Event::Inbound(_)));
    }

    #[test]
    fn the_end_of_the_stream_closes_the_connection() {
        let Peer {
            connection,
            events,
            to_client,
            mut from_client,
        } = Peer::new();
        let ticket = connection.begin("session/hydrate", json!({})).unwrap();
        let mut request = String::new();
        from_client.read_line(&mut request).unwrap();
        drop(to_client);
        assert_eq!(
            connection.finish(ticket, Duration::from_secs(5)),
            Err(CallError::Closed)
        );
        assert_eq!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            Event::Closed {
                generation: connection.generation(),
                reason: CloseReason::EndOfStream
            }
        );
        let mut rest = Vec::new();
        drop(connection);
        from_client.read_to_end(&mut rest).unwrap();
    }

    /// A runtime that no longer reads its input cannot keep `stop` waiting on a request stuck in
    /// that input. The request was admitted, so it fails as possibly delivered.
    #[cfg(unix)]
    #[test]
    fn stop_ends_a_child_that_no_longer_reads() {
        let mut sleeper = Command::new("/bin/sleep");
        sleeper.arg("30");
        let (connection, _events) = Connection::spawn(&mut sleeper).unwrap();
        let connection = Arc::new(connection);
        let (written, writes) = mpsc::channel();
        let writing = Arc::clone(&connection);
        thread::spawn(move || {
            let text = "x".repeat(1024 * 1024);
            let begun = writing.begin("turn/start", json!({ "text": text }));
            let _ = written.send(begun.map(|ticket| ticket.id().to_owned()));
        });
        // A pipe holds far less than a mebibyte, so the write is stuck by now.
        thread::sleep(Duration::from_millis(200));
        assert_eq!(writes.try_recv(), Err(mpsc::TryRecvError::Empty));

        let started = Instant::now();
        let (stopped, stops) = mpsc::channel();
        let stopping = Arc::clone(&connection);
        thread::spawn(move || {
            let outcome = stopping.stop(Duration::from_millis(40));
            let _ = stopped.send(outcome.map_err(|error| error.kind()));
        });
        let outcome = stops.recv_timeout(Duration::from_secs(3));
        if outcome.is_err() {
            // Rescue the test run, not the check: stop already failed it.
            let _ = connection.kill();
        }
        assert_eq!(outcome.expect("stop returns by itself"), Ok(false));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            writes.recv_timeout(Duration::from_secs(3)).unwrap(),
            Err(CallError::Retired)
        );
    }

    #[test]
    fn lines_are_read_up_to_the_limit() {
        let mut exact = vec![b'a'; MAX_LINE_BYTES];
        exact.push(b'\n');
        let mut reader = BufReader::with_capacity(4096, exact.as_slice());
        let mut line = Vec::new();
        assert!(matches!(read_line(&mut reader, &mut line), Ok(Line::Read)));
        assert_eq!(line.len(), MAX_LINE_BYTES);
        let over = vec![b'a'; MAX_LINE_BYTES + 1];
        let mut reader = BufReader::with_capacity(4096, over.as_slice());
        line.clear();
        assert!(matches!(
            read_line(&mut reader, &mut line),
            Ok(Line::TooLong)
        ));
        let mut reader = BufReader::new(&b"last"[..]);
        line.clear();
        assert!(matches!(read_line(&mut reader, &mut line), Ok(Line::Read)));
        assert_eq!(line, b"last");
    }
}
