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
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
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
            Self::TimedOut => f.write_str("the copilot runtime did not answer in time"),
            Self::Write(kind) => write!(f, "cannot write to the copilot runtime: {kind}"),
        }
    }
}
impl std::error::Error for CallError {}

type Answer = Result<Value, CallError>;

struct Shared {
    generation: u64,
    /// Requests waiting for an answer. `None` once the connection has ended.
    pending: Mutex<Option<HashMap<String, SyncSender<Answer>>>>,
    retired: AtomicBool,
    next_id: AtomicU64,
}
impl Shared {
    fn pending(&self) -> std::sync::MutexGuard<'_, Option<HashMap<String, SyncSender<Answer>>>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn close(&self) {
        if let Some(waiting) = self.pending().take() {
            for (_, answer) in waiting {
                let _ = answer.try_send(Err(CallError::Closed));
            }
        }
    }
}

/// A request that has been written and not yet answered.
#[derive(Debug)]
pub struct Ticket {
    id: String,
    answer: Receiver<Answer>,
    sent_at: Instant,
}
impl Ticket {
    pub fn id(&self) -> &str {
        &self.id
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
            pending: Mutex::new(Some(HashMap::new())),
            retired: AtomicBool::new(false),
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

    /// Whether the connection has ended.
    pub fn is_closed(&self) -> bool {
        self.shared.pending().is_none()
    }

    /// Marks the connection as replaced. Its frames and answers are no longer acted on.
    pub fn retire(&self) {
        self.shared.retired.store(true, Ordering::SeqCst);
    }

    pub fn is_retired(&self) -> bool {
        self.shared.retired.load(Ordering::SeqCst)
    }

    /// Writes a request. Its answer is registered before the line is written, so it cannot be
    /// missed. Writing blocks while the runtime does not read its input; only stopping the runtime
    /// ends such a wait.
    pub fn begin(&self, method: &str, params: Value) -> Result<Ticket, CallError> {
        let id = format!("r{}", self.shared.next_id.fetch_add(1, Ordering::Relaxed));
        let (answer, receiver) = mpsc::sync_channel(1);
        match self.shared.pending().as_mut() {
            Some(waiting) => waiting.insert(id.clone(), answer),
            None => return Err(CallError::Closed),
        };
        let line = request_line(&id, method, params);
        let written = {
            let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
            writer.write_all(&line).and_then(|()| writer.flush())
        };
        if let Err(error) = written {
            self.forget(&id);
            return Err(CallError::Write(error.kind()));
        }
        Ok(Ticket {
            id,
            answer: receiver,
            sent_at: Instant::now(),
        })
    }

    /// Waits for a request's answer, at most `timeout` after it was written.
    pub fn finish(&self, ticket: Ticket, timeout: Duration) -> Result<Value, CallError> {
        let left = timeout.saturating_sub(ticket.sent_at.elapsed());
        match ticket.answer.recv_timeout(left) {
            Ok(answer) => answer,
            Err(RecvTimeoutError::Timeout) => {
                self.forget(&ticket.id);
                Err(CallError::TimedOut)
            }
            Err(RecvTimeoutError::Disconnected) => Err(CallError::Closed),
        }
    }

    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, CallError> {
        let ticket = self.begin(method, params)?;
        self.finish(ticket, timeout)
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

    fn forget(&self, id: &str) {
        if let Some(waiting) = self.shared.pending().as_mut() {
            waiting.remove(id);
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
                let waiting = shared
                    .pending()
                    .as_mut()
                    .and_then(|waiting| waiting.remove(&id));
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
