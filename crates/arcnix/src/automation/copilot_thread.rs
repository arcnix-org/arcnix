//! The copilot's thread (preview only). It holds the lifecycle lock through a [`Supervisor`],
//! runs the panel's commands and the runtime's messages one at a time, checks the settings after
//! each of them and at least once a second, and reports to the panels.
//!
//! Reading servers is not part of this slice: every server tool call is answered as not connected,
//! so no content leaves the computer and no consent card opens yet.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use arcnix_core::automation::copilot::connection::Event;
use arcnix_core::automation::copilot::executor::{self, ToolHost};
use arcnix_core::automation::copilot::host::{Command, ConversationView, Done};
use arcnix_core::automation::copilot::runtime::{self, Layout, Owner, Snapshot};
use arcnix_core::automation::copilot::settings::Committed;
use arcnix_core::automation::copilot::supervisor::{self, Started, Starter, Supervisor};
use arcnix_core::software::octos;
use serde_json::Value;

use super::assistant_ui::Keychain;
use super::copilot_panel::{CardView, Phase, View};
use crate::*;

/// How long the thread waits for input before its periodic work.
const IDLE: Duration = Duration::from_millis(250);

/// What the thread acts on, in order.
pub(crate) enum Input {
    Command(Command),
    Event(Event),
    /// The person asked to start again after a stop or failure.
    Restart,
}

/// What the thread reports.
enum Report {
    Installed(bool),
    /// The thread accepts input.
    Ready(Sender<Input>),
    /// The thread ended: the next opening starts a new one.
    Exited,
    Phase(Phase),
    Recipient(String),
    Views(HashMap<String, View>),
    /// The conversation a server's panel should show.
    Shown {
        server: String,
        session: String,
    },
    /// A command did nothing. A refused send's text goes back to its panel.
    Refused {
        server: String,
        session: Option<String>,
        text: Option<String>,
        message: String,
    },
}

/// Server reads arrive in slice 6.
struct NoServerReads;
impl ToolHost for NoServerReads {
    fn fetch(&self, _: &executor::Args, _: &executor::Identity) -> Result<Value, String> {
        Err("Reading servers is not available yet.".into())
    }
    fn known_secrets(&self, _: &executor::Identity) -> Vec<String> {
        Vec::new()
    }
}

/// Starts the pinned package.
struct Package {
    executable: PathBuf,
}

impl Starter for Package {
    fn start(
        &mut self,
        owner: &Owner,
        snapshot: &Snapshot,
        committed: &Committed,
    ) -> Result<Started, String> {
        // Octos's socket folder exists on Unix only; elsewhere the runtime starts without one.
        #[cfg(unix)]
        let directory = runtime::runtime_dir().ok();
        #[cfg(not(unix))]
        let directory: Option<PathBuf> = None;
        let (mut runtime, _) = owner
            .launch(
                &self.executable,
                snapshot,
                committed,
                directory.as_deref(),
                env!("CARGO_PKG_VERSION"),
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

fn view_of(view: ConversationView) -> View {
    View {
        items: view.items,
        cards: view.cards.iter().map(CardView::of).collect(),
        questions: view.questions,
        drafts: view.drafts,
        running: view.running,
        registered: view.registered,
        read_only: view.read_only,
    }
}

fn server_of(command: &Command) -> Option<&str> {
    match command {
        Command::Send { server, .. }
        | Command::Answer { server, .. }
        | Command::Connected { server, .. }
        | Command::Refresh { server } => Some(server),
        Command::Stop { .. } | Command::Decide { .. } => None,
    }
}

fn phase_of(state: &supervisor::State) -> Phase {
    match state {
        supervisor::State::Running => Phase::Running,
        supervisor::State::Down(reason) => Phase::Failed(reason.clone()),
    }
}

fn run(base: &Path, settings: PathBuf, report: impl Fn(Report)) {
    let Some(component) = octos::installed(base) else {
        report(Report::Installed(false));
        report(Report::Exited);
        return;
    };
    report(Report::Installed(true));
    let owner = match Layout::open(base).and_then(|layout| Owner::acquire(&layout)) {
        Ok(Some(owner)) => owner,
        Ok(None) => {
            report(Report::Phase(Phase::Elsewhere));
            report(Report::Exited);
            return;
        }
        Err(error) => {
            report(Report::Phase(Phase::Failed(format!("{error:#}"))));
            report(Report::Exited);
            return;
        }
    };
    let (sender, inputs) = mpsc::channel();
    report(Report::Ready(sender.clone()));
    let starter = Package {
        executable: component.executable().to_path_buf(),
    };
    let mut supervisor =
        Supervisor::new(owner, settings, Keychain, starter, Arc::new(NoServerReads));
    let _ = supervisor.start();
    let forward = |events: mpsc::Receiver<Event>| {
        let sender = sender.clone();
        std::thread::spawn(move || {
            for event in events {
                if sender.send(Input::Event(event)).is_err() {
                    return;
                }
            }
        });
    };
    let mut shown = None;
    let mut changed = true;
    loop {
        if let Some(events) = supervisor.take_events() {
            forward(events);
        }
        let state = (
            supervisor.state(),
            supervisor.recipient().map(str::to_owned),
        );
        if shown.as_ref() != Some(&state) {
            report(Report::Phase(phase_of(&state.0)));
            if let Some(recipient) = &state.1 {
                report(Report::Recipient(recipient.clone()));
            }
            shown = Some(state);
            changed = true;
        }
        if changed {
            report(Report::Views(
                supervisor
                    .views()
                    .into_iter()
                    .map(|(session, view)| (session, view_of(view)))
                    .collect(),
            ));
        }
        let input = inputs.recv_timeout(IDLE);
        changed = input.is_ok();
        match input {
            Ok(Input::Command(command)) => {
                let server = server_of(&command).map(str::to_owned);
                let sent = match &command {
                    Command::Send { session, text, .. } => Some((session.clone(), text.clone())),
                    _ => None,
                };
                match supervisor.handle(command) {
                    Ok(Done::Shown(session)) => {
                        if let Some(server) = server {
                            report(Report::Shown { server, session });
                        }
                    }
                    Ok(Done::Nothing) => {}
                    Err(refusal) => {
                        if let Some(server) = server {
                            let (session, text) = sent.unzip();
                            report(Report::Refused {
                                server,
                                session: session.flatten(),
                                text,
                                message: refusal.message(),
                            });
                        }
                    }
                }
            }
            Ok(Input::Event(event)) => {
                supervisor.on_event(event);
            }
            Ok(Input::Restart) => {
                let _ = supervisor.restart();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // After every input, and at least once a second under continuous traffic.
        supervisor.tick(Instant::now());
    }
}

/// Puts text back into a composer without losing what is there: appended on a new line.
pub(crate) fn put_back(composer: &mut String, text: &str) {
    if composer.trim().is_empty() {
        *composer = text.to_owned();
    } else {
        composer.push('\n');
        composer.push_str(text);
    }
}

fn apply(s: &mut State, report: Report) {
    match report {
        Report::Installed(installed) => s.copilot.installed = installed,
        // A new thread hears every connection again.
        Report::Ready(commands) => {
            s.copilot.commands = Some(commands);
            s.copilot.connections.clear();
        }
        Report::Exited => s.copilot.commands = None,
        Report::Phase(phase) => s.copilot.phase = phase,
        Report::Recipient(recipient) => s.copilot.recipient = recipient,
        Report::Views(views) => s.copilot.views = Arc::new(views),
        Report::Shown { server, session } => {
            if let Some(panel) = server_panel(s, &server) {
                panel.conversation = Some(session);
            }
        }
        Report::Refused {
            server,
            session,
            text,
            message,
        } => {
            if let Some(panel) = server_panel(s, &server) {
                panel.error = message;
                if let Some(text) = text {
                    // Back where it was written, unless the person has written something since.
                    if panel.composer.trim().is_empty() && panel.conversation == session {
                        panel.composer = text;
                    } else {
                        panel.returned.push(text);
                    }
                }
            }
        }
    }
}

/// Each connected server's SSH connection generation: its session's epoch, which every connect
/// advances.
fn connections(s: &State) -> HashMap<String, u64> {
    let mut connections: HashMap<String, u64> = s
        .parked
        .values()
        .filter(|session| session.connected)
        .filter_map(|session| Some((session.selected.clone()?, session.epoch)))
        .collect();
    if s.connected
        && let Some(server) = &s.selected
    {
        connections.insert(server.clone(), s.epoch);
    }
    connections
}

/// What changed since the thread last heard, as commands, now recorded as heard. A connection
/// that ended or was replaced voids its server's cards in the executor.
fn connection_changes(s: &mut State) -> Vec<Command> {
    if s.copilot.commands.is_none() {
        return Vec::new();
    }
    let now = connections(s);
    let before = std::mem::replace(&mut s.copilot.connections, now.clone());
    let mut changes: Vec<(String, Option<u64>)> = now
        .iter()
        .filter(|(server, epoch)| before.get(*server) != Some(epoch))
        .map(|(server, epoch)| (server.clone(), Some(*epoch)))
        .chain(
            before
                .keys()
                .filter(|server| !now.contains_key(*server))
                .map(|server| (server.clone(), None)),
        )
        .collect();
    changes.sort();
    changes
        .into_iter()
        .map(|(server, generation)| Command::Connected { server, generation })
        .collect()
}

/// A server's panel, wherever its session is kept.
fn server_panel<'a>(s: &'a mut State, server: &str) -> Option<&'a mut copilot_panel::Panel> {
    if s.selected.as_deref() == Some(server) {
        return Some(&mut s.copilot_panel);
    }
    s.parked
        .get_mut(&Some(server.to_owned()))
        .map(|session| &mut session.copilot_panel)
}

impl Ui {
    /// Tells the copilot's thread which servers are connected, and on which connection, when that
    /// changed.
    pub(crate) fn sync_copilot_connections(&self) {
        let (commands, changes) = self
            .state
            .revise(|s| (s.copilot.commands.clone(), connection_changes(s)));
        if let Some(commands) = commands {
            for change in changes {
                let _ = commands.send(Input::Command(change));
            }
        }
    }

    /// Starts the copilot's thread, or asks it to start the runtime again after a stop. Only the
    /// preview calls this.
    pub(crate) fn start_copilot(&self) {
        let (commands, phase) = self
            .state
            .with(|s| (s.copilot.commands.clone(), s.copilot.phase.clone()));
        if let Some(commands) = commands {
            if matches!(phase, Phase::Failed(_)) {
                let _ = commands.send(Input::Restart);
            }
            return;
        }
        if matches!(phase, Phase::Starting) || !runtime::validated_platform() {
            return;
        }
        let Ok(root) = self.store.local_data_root() else {
            return;
        };
        let base = root.join("apps").join("octos");
        let settings = self.store.path().to_path_buf();
        self.state.revise(|s| s.copilot.phase = Phase::Starting);
        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || {
            run(&base, settings, |report| {
                let _ = tx.send_blocking(report);
            })
        });
        let ui = self.clone();
        let _ = self.scope.spawn(async move {
            while let Ok(report) = rx.recv().await {
                ui.state.revise(|s| apply(s, report));
                ui.sync_copilot_connections();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppConfig, ServerSession};

    fn state_with_b_parked() -> State {
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        state.selected = Some("A".into());
        let mut parked = ServerSession::new(String::new());
        parked.selected = Some("B".into());
        state.parked.insert(Some("B".into()), parked);
        state
    }

    /// A report for a server lands in that server's panel, whether it is in front or parked, and
    /// the thread's end takes the panel's way to send with it.
    #[test]
    fn reports_reach_their_servers_panel() {
        let mut state = state_with_b_parked();
        apply(
            &mut state,
            Report::Shown {
                server: "B".into(),
                session: "S-B".into(),
            },
        );
        apply(
            &mut state,
            Report::Shown {
                server: "C".into(),
                session: "S-C".into(),
            },
        );
        assert_eq!(state.copilot_panel.conversation, None);
        let b = &state.parked[&Some("B".into())].copilot_panel;
        assert_eq!(b.conversation.as_deref(), Some("S-B"));

        let (commands, _inputs) = mpsc::channel();
        apply(&mut state, Report::Ready(commands));
        apply(&mut state, Report::Phase(Phase::Failed("stopped".into())));
        assert!(state.copilot.commands.is_some(), "a stop keeps the thread");
        apply(&mut state, Report::Exited);
        assert!(state.copilot.commands.is_none());
    }

    fn refused(server: &str, session: Option<&str>) -> Report {
        Report::Refused {
            server: server.into(),
            session: session.map(str::to_owned),
            text: Some("Why is nginx down?".into()),
            message: "The copilot settings changed.".into(),
        }
    }

    /// Slice 5 review 4: a refused send's text returns to the panel it was written in. It fills
    /// an empty composer on the same conversation; otherwise it waits beside newer edits, and it is
    /// never sent again on its own.
    #[test]
    fn refused_text_returns_without_overwriting_newer_edits() {
        let mut state = state_with_b_parked();
        state.copilot_panel.conversation = Some("S-A".into());
        apply(&mut state, refused("A", Some("S-A")));
        assert_eq!(state.copilot_panel.composer, "Why is nginx down?");
        assert_eq!(state.copilot_panel.error, "The copilot settings changed.");

        state.copilot_panel.composer = "a newer question".into();
        apply(&mut state, refused("A", Some("S-A")));
        assert_eq!(state.copilot_panel.composer, "a newer question");
        assert_eq!(state.copilot_panel.returned, ["Why is nginx down?"]);

        // The panel moved to another conversation: kept aside, not put into the new one.
        state.copilot_panel.composer.clear();
        state.copilot_panel.conversation = Some("S-A2".into());
        apply(&mut state, refused("A", Some("S-A")));
        assert!(state.copilot_panel.composer.is_empty());
        assert_eq!(state.copilot_panel.returned.len(), 2);

        // A parked server's text goes to its own panel.
        apply(&mut state, refused("B", None));
        let b = &state.parked[&Some("B".into())].copilot_panel;
        assert_eq!(b.composer, "Why is nginx down?");
        assert_eq!(state.copilot_panel.returned.len(), 2);

        let mut composer = "newer".to_owned();
        put_back(&mut composer, "older");
        assert_eq!(composer, "newer\nolder");
    }

    fn heard(state: &mut State) -> Vec<(String, Option<u64>)> {
        connection_changes(state)
            .into_iter()
            .map(|command| match command {
                Command::Connected { server, generation } => (server, generation),
                _ => unreachable!("only connections"),
            })
            .collect()
    }

    /// The executor learns each server's connection: a connect, a reconnect (a new epoch) and a
    /// disconnect, in front or parked, each once; a new thread hears them all again.
    #[test]
    fn connections_reach_the_copilot_once_per_change() {
        let mut state = state_with_b_parked();
        state.connected = true;
        state.epoch = 3;
        assert!(heard(&mut state).is_empty(), "no thread to tell");

        let (commands, _inputs) = mpsc::channel();
        apply(&mut state, Report::Ready(commands.clone()));
        assert_eq!(heard(&mut state), [("A".to_owned(), Some(3))]);
        assert!(heard(&mut state).is_empty());

        let b = state.parked.get_mut(&Some("B".into())).unwrap();
        b.connected = true;
        b.epoch = 5;
        assert_eq!(heard(&mut state), [("B".to_owned(), Some(5))]);

        state.epoch = 7;
        assert_eq!(
            heard(&mut state),
            [("A".to_owned(), Some(7))],
            "reconnected"
        );
        state.parked.get_mut(&Some("B".into())).unwrap().connected = false;
        assert_eq!(heard(&mut state), [("B".to_owned(), None)]);

        apply(&mut state, Report::Exited);
        apply(&mut state, Report::Ready(commands));
        assert_eq!(heard(&mut state), [("A".to_owned(), Some(7))]);
    }
}
