//! Independent SSH transports keep interactive sessions responsive during SFTP
//! and while another terminal connects.
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use arcnix_core::config::model::ServerProfile;
use arcnix_core::connection::local_shells::{self, WindowsProfile};
use arcnix_core::connection::remote::PendingConnection;
use arcnix_core::connection::terminal::{Pty, TerminalMode, TerminalSessionOpener};
use zeroize::Zeroizing;

use super::glitty::Grid;
use super::terminal_colors::{Colors, Question, Questions};
use crate::worker::{Response, Update};

pub const OUTPUT_WINDOW: usize = 256 * 1024;
pub use arcnix_core::desktop::server_apps::TERMINAL_TAB_LIMIT as SESSION_LIMIT;
pub enum Action {
    Resume {
        grid: Option<Grid>,
        id: u64,
        columns: u32,
        rows: u32,
        session: String,
        directory: Option<String>,
    },
    /// `shell` picks an installed local shell; SSH sessions ignore it.
    Open {
        grid: Option<Grid>,
        id: u64,
        columns: u32,
        rows: u32,
        shell: Option<String>,
    },
    OpenHere {
        grid: Option<Grid>,
        id: u64,
        columns: u32,
        rows: u32,
        directory: String,
        shell: Option<String>,
    },
    #[cfg(test)]
    Input {
        id: u64,
        bytes: Vec<u8>,
    },
    Resize {
        id: u64,
        columns: u32,
        rows: u32,
    },
    Consumed {
        id: u64,
        bytes: usize,
    },
    Close {
        id: u64,
    },
    Detach,
}
pub enum Command {
    Attach {
        epoch: u64,
        target: Target,
    },
    Request {
        epoch: u64,
        serial: u64,
        action: Action,
    },
    Reset,
}
pub enum Event {
    GridChanged {
        id: u64,
    },
    Started {
        id: u64,
        input: InputPort,
    },
    Output {
        id: u64,
        bytes: Vec<u8>,
    },
    Exited {
        id: u64,
        code: Option<i32>,
    },
    Failed {
        id: u64,
        message: String,
    },
    /// A note to show in the session before its output, such as a missing
    /// saved shell. The receiver translates it.
    Notice {
        id: u64,
        message: String,
        /// The tab's saved shell is gone and can be forgotten.
        forget: bool,
    },
}
pub enum Target {
    Ssh {
        profile: Box<ServerProfile>,
        fingerprint: String,
        secret: Zeroizing<String>,
    },
    Local(arcnix_core::connection::local_desktop::Target),
}
struct Credentials {
    epoch: u64,
    target: Target,
}

pub(super) trait TerminalIo {
    /// Returns the intact packet for retry if the writer is backpressured.
    fn try_input(&mut self, bytes: Vec<u8>) -> anyhow::Result<Option<Vec<u8>>>;
    fn resize(&mut self, columns: u32, rows: u32) -> anyhow::Result<()>;
    fn poll(&mut self, budget: usize) -> anyhow::Result<arcnix_core::connection::terminal::Output>;
}
impl TerminalIo for Pty {
    fn try_input(&mut self, bytes: Vec<u8>) -> anyhow::Result<Option<Vec<u8>>> {
        if bytes.len() > self.input_capacity() {
            return Ok(Some(bytes));
        }
        Pty::input(self, bytes)?;
        Ok(None)
    }
    fn resize(&mut self, columns: u32, rows: u32) -> anyhow::Result<()> {
        Pty::resize(self, columns, rows)
    }
    fn poll(&mut self, budget: usize) -> anyhow::Result<arcnix_core::connection::terminal::Output> {
        Pty::poll(self, budget)
    }
}
const INPUT_WINDOW: usize = 1024 * 1024;
const PACKET: usize = 16_384;

#[derive(Default)]
struct Pending {
    input: VecDeque<u8>,
    resize: Option<(u32, u32)>,
    consumed: usize,
}

/// A full wake channel already guarantees a poll. Only input needs a FIFO.
#[derive(Clone)]
pub struct InputPort {
    pending: Arc<Mutex<Pending>>,
    /// The colours the session is shown in, once the interface said them.
    colors: Arc<Mutex<Option<Colors>>>,
    wake: mpsc::SyncSender<()>,
    stop: Arc<AtomicBool>,
}
impl InputPort {
    fn new(stop: Arc<AtomicBool>) -> (Self, mpsc::Receiver<()>) {
        let (wake, rx) = mpsc::sync_channel(1);
        (
            Self {
                pending: Arc::default(),
                colors: Arc::default(),
                wake,
                stop,
            },
            rx,
        )
    }
    pub(super) fn write(&self, bytes: &[u8]) -> bool {
        let mut pending = self.pending.lock().unwrap();
        if self.stop.load(Ordering::Acquire) || bytes.len() > INPUT_WINDOW - pending.input.len() {
            return false;
        }
        pending.input.extend(bytes);
        self.notify();
        true
    }
    #[cfg(test)]
    pub(super) fn for_test() -> Self {
        Self::new(Arc::default()).0
    }
    #[cfg(all(test, windows, feature = "native-desktop"))]
    pub(super) fn queued_input(&self) -> Vec<u8> {
        self.pending.lock().unwrap().input.iter().copied().collect()
    }
    pub(super) fn shown_in(&self) -> Option<Colors> {
        *self.colors.lock().unwrap()
    }
    pub(super) fn show_in(&self, colors: Colors) {
        *self.colors.lock().unwrap() = Some(colors);
    }
    /// Answers a program's question behind what was typed so far, if the colours are known.
    fn answer(&self, question: Question) -> bool {
        let colors = *self.colors.lock().unwrap();
        colors.is_some_and(|colors| self.write(colors.answer(question).as_bytes()))
    }
    fn resize(&self, columns: u32, rows: u32) {
        self.pending.lock().unwrap().resize = Some((columns, rows));
        self.notify();
    }
    fn consumed(&self, bytes: usize) {
        let mut pending = self.pending.lock().unwrap();
        pending.consumed = pending.consumed.saturating_add(bytes).min(OUTPUT_WINDOW);
        self.notify();
    }
    fn notify(&self) {
        let _ = self.wake.try_send(());
    }

    fn flush(
        &self,
        terminal: &mut dyn TerminalIo,
        retry: &mut Option<Vec<u8>>,
        unconsumed: &mut usize,
    ) -> anyhow::Result<Option<(u32, u32)>> {
        let (resize, packet) = {
            let mut pending = self.pending.lock().unwrap();
            *unconsumed = unconsumed.saturating_sub(std::mem::take(&mut pending.consumed));
            let packet = retry.take().or_else(|| {
                let len = pending.input.len().min(PACKET);
                (len > 0).then(|| pending.input.drain(..len).collect())
            });
            (pending.resize.take(), packet)
        };
        if let Some((columns, rows)) = resize {
            terminal.resize(columns, rows)?;
        }
        if let Some(bytes) = packet {
            *retry = terminal.try_input(bytes)?;
            if retry.is_none() && !self.pending.lock().unwrap().input.is_empty() {
                self.notify();
            }
        }
        Ok(resize)
    }
}

/// What a session's thread keeps between its turns.
#[derive(Default)]
struct Turns {
    grid: Option<Grid>,
    notify_grid: bool,
    unconsumed: usize,
    retry: Option<Vec<u8>>,
    questions: Questions,
}
impl Turns {
    /// One turn: writes what waits, and reads what the interface has room for. Questions about the
    /// terminal's colours are answered here, not by the interface (see `terminal_colors`).
    fn take(
        &mut self,
        input: &InputPort,
        terminal: &mut dyn TerminalIo,
        now: Instant,
    ) -> anyhow::Result<arcnix_core::connection::terminal::Output> {
        let resize = input.flush(terminal, &mut self.retry, &mut self.unconsumed)?;
        // Both engines get the same read budget. Only raw packets use byte
        // credits. The grid acknowledges frames and never accrues byte debt.
        let room = OUTPUT_WINDOW.saturating_sub(self.unconsumed).min(PACKET);
        let mut output = terminal.poll(room)?;
        // Don't sleep for a poll interval after a full local (8 KiB) or SSH
        // (16 KiB) read. The next turn still flushes input before reading.
        if output.bytes.len() >= 8192 {
            input.notify();
        }
        if let Some(grid) = &self.grid {
            self.notify_grid = grid.advance(
                &output.bytes,
                resize,
                output.exit_code.is_some(),
                now,
                input,
            )?;
            output.bytes.clear();
            return Ok(output);
        }
        let answer = |question| input.answer(question);
        let ended = output.exit_code.is_some();
        output.bytes = self.questions.read(&output.bytes, now, answer);
        output.bytes.extend(self.questions.release(now, ended));
        self.unconsumed += output.bytes.len();
        Ok(output)
    }
}

struct SessionControl {
    input: InputPort,
    alive: Arc<AtomicBool>,
}
impl Drop for SessionControl {
    fn drop(&mut self) {
        self.input.stop.store(true, Ordering::Release);
        self.input.notify();
    }
}
struct Alive(Arc<AtomicBool>);
impl Drop for Alive {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
fn publish(
    events: &async_channel::Sender<Response>,
    epoch: u64,
    serial: u64,
    event: Event,
) -> bool {
    events
        .send_blocking(Response {
            epoch,
            serial,
            update: Update::Terminal(event),
        })
        .is_ok()
}
fn current(credentials: &Credentials, generation: &AtomicU64, stop: &AtomicBool) -> bool {
    !stop.load(Ordering::Acquire) && credentials.epoch == generation.load(Ordering::Acquire)
}
struct OpenRequest {
    grid: Option<Grid>,
    id: u64,
    columns: u32,
    rows: u32,
    directory: Option<String>,
    persistent: Option<String>,
    shell: Option<String>,
    serial: u64,
}
fn spawn_session(
    request: OpenRequest,
    credentials: Arc<Credentials>,
    generation: Arc<AtomicU64>,
    events: async_channel::Sender<Response>,
) -> SessionControl {
    let OpenRequest {
        grid,
        id,
        columns,
        rows,
        directory,
        persistent,
        shell,
        serial,
    } = request;
    let stop = Arc::new(AtomicBool::new(false));
    let (input, rx) = InputPort::new(stop.clone());
    let alive = Arc::new(AtomicBool::new(true));
    let control = SessionControl {
        input: input.clone(),
        alive: alive.clone(),
    };
    std::thread::spawn(move || {
        let _alive = Alive(alive);
        let mut notice = None;
        let opened = (|| -> anyhow::Result<Box<dyn TerminalIo>> {
            anyhow::ensure!(
                current(&credentials, &generation, &stop),
                "Terminal connection was cancelled"
            );
            let (profile, fingerprint, secret) = match &credentials.target {
                Target::Ssh {
                    profile,
                    fingerprint,
                    secret,
                } => (profile, fingerprint, secret),
                Target::Local(target) => {
                    let mut terminal = super::local_terminal::LocalTerminal::open(
                        target,
                        directory.as_deref(),
                        shell.as_deref(),
                        columns,
                        rows,
                    )?;
                    notice = terminal.notice.take();
                    return Ok(Box::new(terminal));
                }
            };
            let pending = PendingConnection::open_for_known_host(profile, fingerprint)?;
            anyhow::ensure!(
                current(&credentials, &generation, &stop),
                "Terminal connection was cancelled"
            );
            let remote = pending.authenticate(secret, fingerprint)?;
            anyhow::ensure!(
                current(&credentials, &generation, &stop),
                "Terminal connection was cancelled"
            );
            let profile = shell.as_deref().and_then(WindowsProfile::from_id);
            let mode = if let Some(profile) = profile
                && remote.host_os()? == arcnix_core::connection::host::HostOs::Windows
            {
                if local_shells::remote_windows_profiles(&remote)
                    .is_ok_and(|profiles| profiles.contains(&profile))
                {
                    TerminalMode::WindowsProfile {
                        profile,
                        directory: directory.as_deref(),
                    }
                } else {
                    notice = Some(super::local_terminal::Notice {
                        message: format!("{} is unavailable on this server.", profile.name()),
                        gone: false,
                    });
                    TerminalMode::Interactive
                }
            } else if let Some(session) = persistent.as_deref() {
                TerminalMode::Persistent {
                    session,
                    directory: directory.as_deref(),
                }
            } else if let Some(directory) = directory.as_deref() {
                TerminalMode::Directory(directory)
            } else {
                TerminalMode::Interactive
            };
            anyhow::ensure!(
                current(&credentials, &generation, &stop),
                "Terminal connection was cancelled"
            );
            let pty = remote.open_terminal(columns, rows, mode)?;
            Ok(Box::new(pty))
        })();
        let mut terminal = match opened {
            Ok(terminal) if current(&credentials, &generation, &stop) => terminal,
            Ok(_) => return,
            Err(error) => {
                if current(&credentials, &generation, &stop) {
                    publish(
                        &events,
                        credentials.epoch,
                        serial,
                        Event::Failed {
                            id,
                            message: format!("{error:#}"),
                        },
                    );
                }
                return;
            }
        };
        if !publish(
            &events,
            credentials.epoch,
            serial,
            Event::Started {
                id,
                input: input.clone(),
            },
        ) {
            return;
        }
        if let Some(notice) = notice
            && !publish(
                &events,
                credentials.epoch,
                0,
                Event::Notice {
                    id,
                    message: notice.message,
                    forget: notice.gone,
                },
            )
        {
            return;
        }
        let mut turns = Turns {
            grid,
            ..Default::default()
        };
        while current(&credentials, &generation, &stop) {
            let result: anyhow::Result<()> = (|| {
                let _ = rx.recv_timeout(Duration::from_millis(12));
                if !current(&credentials, &generation, &stop) {
                    return Ok(());
                }
                let output = turns.take(&input, terminal.as_mut(), Instant::now())?;
                if turns.notify_grid
                    && !publish(&events, credentials.epoch, 0, Event::GridChanged { id })
                {
                    anyhow::bail!("Terminal receiver stopped");
                }
                if !output.bytes.is_empty() {
                    anyhow::ensure!(
                        publish(
                            &events,
                            credentials.epoch,
                            0,
                            Event::Output {
                                id,
                                bytes: output.bytes
                            }
                        ),
                        "Terminal receiver stopped"
                    );
                }
                if let Some(code) = output.exit_code {
                    stop.store(true, Ordering::Release);
                    publish(
                        &events,
                        credentials.epoch,
                        0,
                        Event::Exited {
                            id,
                            code: Some(code),
                        },
                    );
                }
                Ok(())
            })();
            if let Err(error) = result {
                if current(&credentials, &generation, &stop) {
                    publish(
                        &events,
                        credentials.epoch,
                        0,
                        Event::Failed {
                            id,
                            message: format!("{error:#}"),
                        },
                    );
                }
                break;
            }
        }
    });
    control
}
fn close_all(sessions: &mut HashMap<u64, SessionControl>) {
    sessions.clear();
}
pub fn start(
    events: async_channel::Sender<Response>,
    generation: Arc<AtomicU64>,
) -> mpsc::Sender<Command> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut credentials: Option<Arc<Credentials>> = None;
        let mut sessions = HashMap::<u64, SessionControl>::new();
        loop {
            if credentials
                .as_ref()
                .is_some_and(|credentials| credentials.epoch != generation.load(Ordering::Acquire))
            {
                close_all(&mut sessions);
                credentials = None;
            }
            sessions.retain(|_, session| session.alive.load(Ordering::Acquire));
            match rx.recv_timeout(Duration::from_millis(12)) {
                Ok(Command::Reset) => {
                    close_all(&mut sessions);
                    credentials = None;
                }
                Ok(Command::Attach { epoch, target }) => {
                    if epoch != generation.load(Ordering::Acquire) {
                        continue;
                    }
                    close_all(&mut sessions);
                    credentials = Some(Arc::new(Credentials { epoch, target }));
                }
                Ok(Command::Request {
                    epoch,
                    serial,
                    action,
                }) => {
                    if epoch != generation.load(Ordering::Acquire) {
                        continue;
                    }
                    match action {
                        Action::Open {
                            id,
                            columns,
                            rows,
                            ref grid,
                            ..
                        }
                        | Action::OpenHere {
                            id,
                            columns,
                            rows,
                            ref grid,
                            ..
                        }
                        | Action::Resume {
                            id,
                            columns,
                            rows,
                            ref grid,
                            ..
                        } => {
                            let grid = grid.clone();
                            let (directory, persistent, shell) = match action {
                                Action::OpenHere {
                                    directory, shell, ..
                                } => (Some(directory), None, shell),
                                Action::Resume {
                                    directory, session, ..
                                } => (directory, Some(session), None),
                                Action::Open { shell, .. } => (None, None, shell),
                                _ => (None, None, None),
                            };
                            let result: anyhow::Result<()> = (|| {
                                if let Some(directory) = &directory {
                                    arcnix_core::connection::terminal::validate_directory(
                                        directory,
                                    )?;
                                }
                                if let Some(shell) = &shell {
                                    arcnix_core::connection::local_shells::validate_id(shell)?;
                                }
                                if let Some(session) = &persistent {
                                    arcnix_core::connection::terminal::validate_session(session)?;
                                }
                                let credentials = credentials
                                    .as_ref()
                                    .filter(|credentials| credentials.epoch == epoch)
                                    .cloned()
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("Reconnect SSH before opening a terminal")
                                    })?;
                                sessions.remove(&id);
                                anyhow::ensure!(
                                    sessions.len() < SESSION_LIMIT,
                                    "At most {SESSION_LIMIT} terminal sessions can be open"
                                );
                                sessions.insert(
                                    id,
                                    spawn_session(
                                        OpenRequest {
                                            grid,
                                            id,
                                            columns,
                                            rows,
                                            directory,
                                            persistent,
                                            shell,
                                            serial,
                                        },
                                        credentials,
                                        generation.clone(),
                                        events.clone(),
                                    ),
                                );
                                Ok(())
                            })();
                            if let Err(error) = result {
                                publish(
                                    &events,
                                    epoch,
                                    serial,
                                    Event::Failed {
                                        id,
                                        message: format!("{error:#}"),
                                    },
                                );
                            }
                        }
                        Action::Close { id } => {
                            if sessions.remove(&id).is_some() {
                                publish(&events, epoch, serial, Event::Exited { id, code: None });
                            }
                        }
                        Action::Detach => {
                            close_all(&mut sessions);
                            credentials = None;
                        }
                        Action::Resize { id, columns, rows } => {
                            if let Some(session) = sessions.get(&id) {
                                session.input.resize(columns, rows);
                            }
                        }
                        Action::Consumed { id, bytes } => {
                            if let Some(session) = sessions.get(&id) {
                                session.input.consumed(bytes);
                            }
                        }
                        #[cfg(test)]
                        Action::Input { id, bytes } => {
                            // The raw test transport has no retransmission token. If it exceeds
                            // the hard byte budget, never run a truncated input stream.
                            if let Some(session) = sessions.get(&id)
                                && !session.input.stop.load(Ordering::Acquire)
                                && !session.input.write(&bytes)
                            {
                                session.input.stop.store(true, Ordering::Release);
                                publish(
                                    &events,
                                    epoch,
                                    serial,
                                    Event::Failed {
                                        id,
                                        message: "Terminal input queue is full".into(),
                                    },
                                );
                            }
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        close_all(&mut sessions);
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakePty {
        output: VecDeque<u8>,
        blocked: bool,
        received: Vec<u8>,
        sizes: Vec<(u32, u32)>,
    }
    impl TerminalIo for FakePty {
        fn try_input(&mut self, bytes: Vec<u8>) -> anyhow::Result<Option<Vec<u8>>> {
            assert!(bytes.len() <= PACKET);
            if self.blocked {
                return Ok(Some(bytes));
            }
            self.received.extend(bytes);
            Ok(None)
        }
        fn resize(&mut self, columns: u32, rows: u32) -> anyhow::Result<()> {
            self.sizes.push((columns, rows));
            Ok(())
        }
        fn poll(
            &mut self,
            budget: usize,
        ) -> anyhow::Result<arcnix_core::connection::terminal::Output> {
            Ok(arcnix_core::connection::terminal::Output {
                bytes: self.output.drain(..budget.min(self.output.len())).collect(),
                exit_code: None,
            })
        }
    }

    #[test]
    fn burst_wakes_glitty_and_obeys_raw_transport_credits() -> anyhow::Result<()> {
        for use_grid in [false, true] {
            let (port, wake) = InputPort::new(Arc::default());
            let mut pty = FakePty {
                output: VecDeque::from(vec![b'x'; OUTPUT_WINDOW + PACKET]),
                ..Default::default()
            };
            let mut turns = Turns {
                grid: use_grid.then(|| Grid::new(80, 24)),
                ..Default::default()
            };
            for i in 0..OUTPUT_WINDOW / PACKET {
                let out = turns.take(&port, &mut pty, Instant::now())?;
                assert_eq!(out.bytes.is_empty(), use_grid);
                assert_eq!(turns.notify_grid, use_grid && i == 0);
                assert!(wake.try_recv().is_ok());
            }
            turns.take(&port, &mut pty, Instant::now())?;
            if use_grid {
                assert!(pty.output.is_empty());
                assert_eq!(turns.unconsumed, 0);
            } else {
                assert_eq!(pty.output.len(), PACKET);
                assert!(wake.try_recv().is_err());
                port.consumed(PACKET);
                turns.take(&port, &mut pty, Instant::now())?;
                assert!(pty.output.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn suggestion_requires_live_frame_and_is_forgotten_when_disabled() -> anyhow::Result<()> {
        let grid = Grid::new(80, 4);
        let port = InputPort::for_test();
        grid.suggestions(true);
        grid.advance(b"$ echo my-project", None, false, Instant::now(), &port)?;
        assert!(grid.submit(&port));
        grid.advance(b"\r\n$ echo my", None, false, Instant::now(), &port)?;
        let packet: serde_json::Value = serde_json::from_str(&grid.take().unwrap())?;
        let revision = packet["revision"].as_u64().unwrap();
        assert_eq!(packet["suggestion"], "-project");
        assert!(grid.accept(&port, revision + 1, "-project"));
        assert!(grid.accept(&port, revision, "fake"));
        assert!(grid.accept(&port, revision, "-project"));
        let mut pty = FakePty::default();
        port.flush(&mut pty, &mut None, &mut 0)?;
        assert_eq!(pty.received, b"\r-project");
        grid.suggestions(false);
        grid.suggestions(true);
        grid.advance(b"-", None, false, Instant::now(), &port)?;
        let packet: serde_json::Value = serde_json::from_str(&grid.take().unwrap())?;
        assert!(packet["suggestion"].is_null());
        Ok(())
    }

    #[test]
    fn grid_answers_without_a_page_and_disables_osc52() -> anyhow::Result<()> {
        let grid = Grid::new(80, 24);
        let port = InputPort::for_test();
        port.show_in(Colors::of(Default::default(), true));
        let bytes = b"\x1b]52;c;YWJj\x07\x1b]52;c;?\x07\x1b[6n\x1b]10;?\x1b\\\x1b]11;#123456\x07\x1b]11;?\x07\x1b]11;#abcdef\x07";
        assert!(grid.advance(bytes, None, false, Instant::now(), &port)?);
        let mut pty = FakePty::default();
        port.flush(&mut pty, &mut None, &mut 0)?;
        assert_eq!(
            pty.received,
            b"\x1b[1;1R\x1b]10;rgb:dcdc/e4e4/ecec\x1b\\\x1b]11;rgb:1212/3434/5656\x07"
        );
        Ok(())
    }

    #[test]
    fn a_blocked_writer_preserves_input_order_and_drains_control_updates() -> anyhow::Result<()> {
        let (port, wake) = InputPort::new(Arc::default());
        let mut pty = FakePty {
            blocked: true,
            ..Default::default()
        };
        let mut retry = None;
        let mut unconsumed = OUTPUT_WINDOW;
        let text = "中文🙂".repeat(PACKET);
        for bytes in text.as_bytes().chunks(257) {
            assert!(port.write(bytes));
            port.resize(80, 24);
        }
        port.resize(132, 40);
        assert!(wake.try_recv().is_ok() && wake.try_recv().is_err());
        port.flush(&mut pty, &mut retry, &mut unconsumed)?;
        assert!(retry.is_some());
        for n in 1..=256 {
            port.resize(n, 36);
            port.consumed(5);
        }
        port.flush(&mut pty, &mut retry, &mut unconsumed)?;
        assert_eq!(unconsumed, OUTPUT_WINDOW - 256 * 5);
        assert_eq!(pty.sizes, [(132, 40), (256, 36)]);
        assert!(pty.received.is_empty());
        assert!(port.write(b"end"));
        pty.blocked = false;
        for _ in 0..=text.len() / PACKET {
            port.flush(&mut pty, &mut retry, &mut unconsumed)?;
        }
        assert_eq!(pty.received, format!("{text}end").as_bytes());
        assert_eq!(unconsumed, OUTPUT_WINDOW - 256 * 5);
        Ok(())
    }

    /// Octoscode 0.3.1 as it starts: it asks for both colours, waits 100 ms for the answers, and
    /// takes whatever comes later for typing, without the escape characters.
    #[derive(Default)]
    struct Octoscode {
        clock: Duration,
        asked: bool,
        reply: Vec<u8>,
        colors: bool,
        composer: Vec<u8>,
    }
    const ASKED: &[u8] = b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\";
    impl TerminalIo for Octoscode {
        fn try_input(&mut self, bytes: Vec<u8>) -> anyhow::Result<Option<Vec<u8>>> {
            if self.clock <= Duration::from_millis(100) && !self.colors {
                self.reply.extend(bytes);
                self.colors = self.reply.iter().filter(|byte| **byte == b'\\').count() == 2;
            } else {
                let text = String::from_utf8(bytes)?;
                let text = text.replace("\x1b]", "").replace("\x1b\\", "");
                self.composer.extend(text.bytes());
            }
            Ok(None)
        }
        fn resize(&mut self, _: u32, _: u32) -> anyhow::Result<()> {
            Ok(())
        }
        fn poll(&mut self, _: usize) -> anyhow::Result<arcnix_core::connection::terminal::Output> {
            let first = !std::mem::replace(&mut self.asked, true);
            Ok(arcnix_core::connection::terminal::Output {
                bytes: if first { ASKED.to_vec() } else { Vec::new() },
                exit_code: None,
            })
        }
    }

    /// Runs it for a second while the page answers 400 ms after it got a question, as xterm does,
    /// and the person types at 300 and 600 ms.
    fn start_octoscode(colors: Option<Colors>) -> anyhow::Result<Octoscode> {
        let (port, _wake) = InputPort::new(Arc::default());
        if let Some(colors) = colors {
            port.show_in(colors);
        }
        let (mut program, mut turns) = (Octoscode::default(), Turns::default());
        let (start, tick) = (Instant::now(), Duration::from_millis(10));
        let (mut page, mut late) = (Vec::new(), None);
        for turn in 0..100 {
            let clock = tick * turn;
            program.clock = clock;
            let output = turns.take(&port, &mut program, start + clock)?;
            page.extend(output.bytes);
            if late.is_none() && page.ends_with(ASKED) {
                late = Some(turn + 40);
            }
            if late == Some(turn) {
                let light = Colors::of(Default::default(), false);
                assert!(port.write(light.answer(Question::Foreground).as_bytes()));
                assert!(port.write(light.answer(Question::Background).as_bytes()));
            }
            match turn {
                30 => assert!(port.write("say 10;rgb:".as_bytes())),
                60 => assert!(port.write("2525/3333/4141 中文\r".as_bytes())),
                _ => {}
            }
        }
        Ok(program)
    }

    #[test]
    fn a_late_page_does_not_type_the_colors_into_a_program() -> anyhow::Result<()> {
        // Without the colours only the page can answer: this is what the person saw.
        let before = start_octoscode(None)?;
        let late = "10;rgb:2525/3333/414111;rgb:eded/f1f1/f5f5";
        assert!(!before.colors);
        assert!(String::from_utf8(before.composer)?.contains(late));

        // With them the program has its answer in time, and gets every typed byte and no other.
        let now = start_octoscode(Some(Colors::of(Default::default(), false)))?;
        assert!(now.colors);
        let typed = "say 10;rgb:2525/3333/4141 中文\r";
        assert_eq!(String::from_utf8(now.composer)?, typed);
        Ok(())
    }

    #[test]
    fn full_input_rejects_whole_packets_and_close_bypasses_the_queue() -> anyhow::Result<()> {
        let (input, _wake) = InputPort::new(Arc::default());
        let session = SessionControl {
            input: input.clone(),
            alive: Arc::default(),
        };
        let mut pty = FakePty::default();
        assert!(input.write(&vec![1; INPUT_WINDOW - 1]));
        assert!(!input.write(&[2, 3]));
        let mut retry = None;
        let mut unconsumed = 0;
        input.flush(&mut pty, &mut retry, &mut unconsumed)?;
        assert!(input.write(&[2, 3]));
        let pending = input.pending.lock().unwrap();
        assert_eq!(pending.input.len(), INPUT_WINDOW - PACKET + 1);
        assert!(pending.input.iter().rev().take(3).copied().eq([3, 2, 1]));
        drop(pending);
        drop(session);
        assert!(input.stop.load(Ordering::Acquire));
        assert!(!input.write(b"late"));
        Ok(())
    }
}
