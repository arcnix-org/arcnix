//! The copilot's thread (preview only): it starts the runtime once, then runs the panel's commands
//! and the runtime's messages through [`Host`], one at a time, and reports to the panels.
//!
//! Reading servers is not part of this slice: every server tool call is answered as not connected,
//! so no content leaves the computer and no consent card opens yet.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use arcnix_core::automation::copilot::connection::Event;
use arcnix_core::automation::copilot::conversations::Index;
use arcnix_core::automation::copilot::executor::{self, ToolHost};
use arcnix_core::automation::copilot::host::{Command, ConversationView, Done, Host};
use arcnix_core::automation::copilot::runtime::{self, Layout, Owner};
use arcnix_core::automation::copilot::settings::read_committed;
use arcnix_core::automation::copilot::worker::Worker;
use arcnix_core::software::octos;
use serde_json::Value;

use super::assistant_ui::Keychain;
use super::copilot_panel::{CardView, Phase, View};
use crate::*;

/// What the thread acts on, in order.
pub(crate) enum Input {
    Command(Command),
    Event(Event),
}

/// What the thread reports.
enum Report {
    Installed(bool),
    Phase(Phase),
    Started {
        commands: Sender<Input>,
        recipient: String,
    },
    Views(HashMap<String, View>),
    /// The conversation a server's panel should show.
    Shown {
        server: String,
        session: String,
    },
    Error {
        server: String,
        message: String,
    },
}

/// Server reads arrive in slice 6.
struct NoServerReads;
impl ToolHost for NoServerReads {
    fn fetch(&self, _: &str, _: &Value, _: &executor::Identity) -> Result<Value, String> {
        Err("Reading servers is not available yet.".into())
    }
    fn known_secrets(&self, _: &executor::Identity) -> Vec<String> {
        Vec::new()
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

/// Starts the runtime: the pinned package, the lifecycle lock, Configure, then Start with the
/// handshake.
fn launch(
    base: &Path,
    settings: &Path,
    report: &impl Fn(Report),
) -> Option<(Host<NoServerReads>, runtime::Runtime)> {
    let Some(component) = octos::installed(base) else {
        report(Report::Installed(false));
        return None;
    };
    report(Report::Installed(true));
    report(Report::Phase(Phase::Starting));
    let failed = |error: String| {
        report(Report::Phase(Phase::Failed(error)));
        None
    };
    let layout = match Layout::open(base) {
        Ok(layout) => layout,
        Err(error) => return failed(format!("{error:#}")),
    };
    let owner = match Owner::acquire(&layout) {
        Ok(Some(owner)) => owner,
        Ok(None) => {
            report(Report::Phase(Phase::Elsewhere));
            return None;
        }
        Err(error) => return failed(format!("{error:#}")),
    };
    let committed = match read_committed(settings, &Keychain) {
        Ok(committed) => committed,
        Err(error) => return failed(format!("{error:#}")),
    };
    let snapshot = match owner.configure(&committed) {
        Ok(snapshot) => snapshot,
        Err(error) => return failed(format!("{error:#}")),
    };
    // Octos's socket folder exists on Unix only; elsewhere the runtime is started without one.
    #[cfg(unix)]
    let directory = runtime::runtime_dir().ok();
    #[cfg(not(unix))]
    let directory: Option<PathBuf> = None;
    let (runtime, _) = match owner.launch(
        component.executable(),
        &snapshot,
        &committed,
        directory.as_deref(),
        env!("CARGO_PKG_VERSION"),
    ) {
        Ok(started) => started,
        Err(error) => return failed(error.to_string()),
    };
    let index = match Index::load(layout.base()) {
        Ok(index) => index,
        Err(error) => return failed(format!("{error:#}")),
    };
    let provider = committed
        .settings()
        .preset()
        .map(|preset| preset.label.to_owned())
        .unwrap_or_default();
    let worker = Worker::new(
        Arc::clone(&runtime.connection),
        &snapshot,
        Arc::new(NoServerReads),
    );
    // The owner's lock is held by the runtime it started; the owner itself is not needed again.
    drop(owner);
    let host = Host::new(
        worker,
        index,
        snapshot,
        layout,
        settings.to_path_buf(),
        provider,
    );
    Some((host, runtime))
}

fn run(base: PathBuf, settings: PathBuf, report: impl Fn(Report)) {
    let Some((mut host, mut runtime)) = launch(&base, &settings, &report) else {
        return;
    };
    let (sender, inputs) = mpsc::channel();
    let events = std::mem::replace(&mut runtime.events, mpsc::channel().1);
    let forward = sender.clone();
    std::thread::spawn(move || {
        for event in events {
            if forward.send(Input::Event(event)).is_err() {
                return;
            }
        }
    });
    report(Report::Started {
        commands: sender,
        recipient: host.snapshot().recipient().to_owned(),
    });
    report(Report::Phase(Phase::Running));
    loop {
        match inputs.recv_timeout(Duration::from_secs(1)) {
            Ok(Input::Command(command)) => {
                let server = server_of(&command).map(str::to_owned);
                match host.handle(command) {
                    Ok(Done::Shown(session)) => {
                        if let Some(server) = server {
                            report(Report::Shown { server, session });
                        }
                    }
                    Ok(Done::Nothing) => {}
                    Err(refusal) => {
                        if let Some(server) = server {
                            report(Report::Error {
                                server,
                                message: refusal.message(),
                            });
                        }
                    }
                }
            }
            Ok(Input::Event(event)) => {
                host.on_event(event);
            }
            Err(RecvTimeoutError::Timeout) => host.tick(Instant::now()),
            Err(RecvTimeoutError::Disconnected) => break,
        }
        report(Report::Views(
            host.views()
                .into_iter()
                .map(|(session, view)| (session, view_of(view)))
                .collect(),
        ));
        if host.worker().closed().is_some() {
            report(Report::Phase(Phase::Failed(
                "The copilot stopped. Close and open the panel to start it again.".into(),
            )));
            break;
        }
    }
    let _ = runtime.stop(Duration::from_secs(2));
}

fn apply(s: &mut State, report: Report) {
    match report {
        Report::Installed(installed) => s.copilot.installed = installed,
        Report::Phase(phase) => {
            if !matches!(phase, Phase::Running | Phase::Starting) {
                s.copilot.commands = None;
            }
            s.copilot.phase = phase;
        }
        Report::Started {
            commands,
            recipient,
        } => {
            s.copilot.commands = Some(commands);
            s.copilot.recipient = recipient;
        }
        Report::Views(views) => s.copilot.views = Arc::new(views),
        Report::Shown { server, session } => {
            if let Some(panel) = server_panel(s, &server) {
                panel.conversation = Some(session);
            }
        }
        Report::Error { server, message } => {
            if let Some(panel) = server_panel(s, &server) {
                panel.error = message;
            }
        }
    }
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
    /// Starts the copilot when it is not running or starting. Only the preview calls this.
    pub(crate) fn start_copilot(&self) {
        let idle = self
            .state
            .with(|s| s.copilot.commands.is_none() && !matches!(s.copilot.phase, Phase::Starting));
        if !idle || !runtime::validated_platform() {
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
            run(base, settings, |report| {
                let _ = tx.send_blocking(report);
            })
        });
        let ui = self.clone();
        let _ = self.scope.spawn(async move {
            while let Ok(report) = rx.recv().await {
                ui.state.revise(|s| apply(s, report));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppConfig, ServerSession};

    /// A report for a server lands in that server's panel, whether it is in front or parked, and
    /// a stopped runtime takes the panel's way to send with it.
    #[test]
    fn reports_reach_their_servers_panel() {
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        state.selected = Some("A".into());
        let mut parked = ServerSession::new(String::new());
        parked.selected = Some("B".into());
        state.parked.insert(Some("B".into()), parked);

        apply(
            &mut state,
            Report::Shown {
                server: "B".into(),
                session: "S-B".into(),
            },
        );
        apply(
            &mut state,
            Report::Error {
                server: "A".into(),
                message: "refused".into(),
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
        assert_eq!(state.copilot_panel.error, "refused");
        let b = &state.parked[&Some("B".into())].copilot_panel;
        assert_eq!(b.conversation.as_deref(), Some("S-B"));
        assert!(b.error.is_empty());

        let (commands, _inputs) = mpsc::channel();
        apply(
            &mut state,
            Report::Started {
                commands,
                recipient: "r1".into(),
            },
        );
        apply(&mut state, Report::Phase(Phase::Running));
        assert!(state.copilot.commands.is_some());
        apply(&mut state, Report::Phase(Phase::Failed("stopped".into())));
        assert!(state.copilot.commands.is_none());
    }
}
