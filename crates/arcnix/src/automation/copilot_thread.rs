//! The copilot's thread (preview only). It holds the lifecycle lock through a [`Supervisor`],
//! runs the panel's commands and the runtime's messages one at a time, checks the settings after
//! each of them and at least once a second, and reports to the panels.
//!
//! Server reads go through [`super::copilot_reads`]: in Copilot Preview, the connections the SSH
//! worker authenticated; elsewhere none, and every server tool call is answered as not available.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use arcnix_core::automation::copilot::attachments::Attachment;
use arcnix_core::automation::copilot::connection::Event;
use arcnix_core::automation::copilot::executor::ToolHost;
use arcnix_core::automation::copilot::host::{
    Command, ConversationView, Destination, Done, Listed,
};
use arcnix_core::automation::copilot::journal::Log;
use arcnix_core::automation::copilot::locals::Local;
use arcnix_core::automation::copilot::runtime::{self, Layout, Owner};
use arcnix_core::automation::copilot::servers::Identity;
use arcnix_core::automation::copilot::settings::KeyStore;
use arcnix_core::automation::copilot::supervisor::{self, Package, Starter, Supervisor};
use arcnix_core::software::octos;

use super::assistant_ui::Keychain;
use super::copilot_panel::{CardView, Phase, RerunView, RuntimeDownload, View};
use crate::*;

/// How long the thread waits for input before its periodic work.
const IDLE: Duration = Duration::from_millis(250);

/// What the thread acts on, in order.
pub(crate) enum Input {
    Command(Command, u64),
    Event(Event),
    /// Server reads finished: their results wait in the reader pool, bounded, until taken. One
    /// wakeup stands for however many wait.
    ReadsReady,
    /// The panel was opened: start again after a failure, unless only the person may end it.
    Open,
    /// The person pressed Restart, next to the reason it carries.
    Restart(String),
    /// The person confirmed Delete all copilot data: ends the loop, for [`run`] to delete it.
    DeleteAll,
    /// Ends the loop; in the app it runs until the app exits.
    #[cfg(test)]
    Quit,
    /// Moves the clock the loop's periodic work sees forward, for limits measured in minutes.
    #[cfg(test)]
    Advance(Duration),
}

/// What the thread reports.
pub(super) enum Report {
    Installed(bool),
    /// The thread accepts input.
    Ready(Sender<Input>),
    /// The thread ended: the next opening starts a new one.
    Exited,
    Phase(Phase),
    /// Where messages go now; `None` while no runtime runs.
    Destination(Option<Destination>),
    Views(HashMap<String, View>),
    /// The activity log changed (M2d).
    Log(Log),
    /// Why no command can run (M2b), when its journal cannot be used.
    CommandsError(Option<String>),
    /// Each report a panel's command caused carries the panel's revision when it was sent: one
    /// the person has moved on from since (New conversation, another conversation) is ignored
    /// (from 1244aa5).
    ///
    /// The conversation a server's panel should show.
    Shown {
        revision: u64,
        server: String,
        session: String,
    },
    /// Opening a conversation showed none: nothing to resume, or it was refused quietly.
    Empty {
        server: String,
        revision: u64,
    },
    /// A server's conversations, for its History list.
    History {
        server: String,
        revision: u64,
        listed: Vec<Listed>,
    },
    /// An attachment for a server's composer, from Ask Copilot.
    Attached {
        server: String,
        attachment: Attachment,
    },
    /// Deleting everything ended, after the runtime did.
    Deleted(Result<(), String>),
    /// A command did nothing. A refused send's text and attachments go back to its panel.
    Refused {
        revision: u64,
        server: String,
        session: Option<String>,
        text: Option<String>,
        attachments: Vec<Attachment>,
        message: String,
    },
}

/// Starts the pinned package.
fn view_of(view: ConversationView) -> View {
    View {
        items: view.items,
        cards: view.cards.iter().map(CardView::of).collect(),
        questions: view.questions,
        reruns: view.reruns.iter().map(RerunView::of).collect(),
        runs: view.runs,
        drafts: view.drafts,
        running: view.running,
        registered: view.registered,
        read_only: view.read_only,
        title: view.title,
        other_provider: view.other_provider,
    }
}

fn server_of(command: &Command) -> Option<&str> {
    match command {
        Command::Send { server, .. }
        | Command::Answer { server, .. }
        | Command::Connected { server, .. }
        | Command::Local { server, .. }
        | Command::Refresh { server }
        | Command::CheckRuns { server, .. }
        | Command::Open { server, .. }
        | Command::History { server }
        | Command::Rename { server, .. }
        | Command::Continue { server, .. }
        | Command::Attach { server, .. } => Some(server),
        Command::Stop { .. }
        | Command::Decide { .. }
        | Command::ApproveRun(_)
        | Command::StopRun { .. }
        | Command::InspectRun { .. }
        | Command::Rerun { .. } => None,
    }
}

fn phase_of(state: &supervisor::State) -> Phase {
    match state {
        supervisor::State::Running => Phase::Running,
        supervisor::State::Down(reason) => Phase::Failed(reason.clone()),
    }
}

/// Only development builds accept an explicit local package. Reopening an installed
/// runtime never replaces it or requires the original archive.
fn component(base: &Path, archive: Option<&Path>) -> anyhow::Result<Option<octos::Component>> {
    if let Some(installed) = octos::installed(base) {
        return Ok(Some(installed));
    }
    archive
        .map(|path| octos::install_local(base, path, || Ok(())))
        .transpose()
}

fn run(base: &Path, settings: PathBuf, report: impl Fn(Report)) {
    let component = match component(base, octos::local_package().as_deref()) {
        Ok(Some(component)) => component,
        Ok(None) => {
            report(Report::Installed(false));
            report(Report::Phase(Phase::Stopped));
            report(Report::Exited);
            return;
        }
        Err(error) => {
            report(Report::Installed(false));
            report(Report::Phase(Phase::Failed(format!("{error:#}"))));
            report(Report::Exited);
            return;
        }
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
    let starter = Package::new(
        component.executable().to_path_buf(),
        env!("CARGO_PKG_VERSION"),
    )
    .with_key_relay(super::COPILOT_KEY_RELAY);
    let tools = super::copilot_reads::tool_host();
    let supervisor = Supervisor::new(owner, settings, Keychain, starter, tools)
        .with_changes(super::COPILOT_TASKS)
        .with_commands(super::COPILOT_COMMANDS)
        .with_edits(super::COPILOT_EDITS)
        .with_locals(super::copilot_local::LOCAL)
        .with_local_commands(super::copilot_local::commands());
    serve(base, supervisor, &sender, &inputs, &report);
}

/// Only streamed text can share a panel refresh. Other inputs must see the snapshot
/// preceding them, including the last text of a turn before its terminal event.
fn streams_text(event: &Event) -> bool {
    matches!(event, Event::Inbound(frame)
        if frame.method == "projection/envelope"
            && matches!(frame.params.pointer("/payload/type").and_then(|kind| kind.as_str()),
                Some("assistant_delta" | "reasoning_delta")))
}

/// Wait at most one display frame for further text. Wake immediately for any other input,
/// returning it for the next iteration without putting it behind newer inputs.
fn stream_frame(
    inputs: &Receiver<Input>,
    until: Instant,
    mut apply: impl FnMut(Event),
) -> Option<Input> {
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        match inputs.recv_timeout(left).ok()? {
            Input::Event(event) if streams_text(&event) => apply(event),
            other => return Some(other),
        }
    }
    None
}

/// Runs the panel's commands and the runtime's messages one at a time, until the app goes away.
/// After each input or frame of text, and after each quiet [`IDLE`], it reports what changed: the
/// phase, where messages go, and the conversations, whatever changed them.
fn serve<H: ToolHost + 'static, S: Starter, K: KeyStore>(
    base: &Path,
    mut supervisor: Supervisor<H, S, K>,
    sender: &Sender<Input>,
    inputs: &Receiver<Input>,
    report: &impl Fn(Report),
) {
    let _ = supervisor.start();
    // Reads finish on reader threads and their results stay in the pool; only a wakeup waits
    // here, with everything else.
    let waker = sender.clone();
    supervisor.set_read_waker(move || {
        let _ = waker.send(Input::ReadsReady);
    });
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
    let mut commands_error = None;
    // Only tests move it, with `Input::Advance`.
    #[cfg_attr(not(test), allow(unused_mut))]
    let mut skew = Duration::ZERO;
    let mut next = None;
    loop {
        if let Some(events) = supervisor.take_events() {
            forward(events);
        }
        let state = (supervisor.state(), supervisor.destination().cloned());
        if shown.as_ref() != Some(&state) {
            report(Report::Phase(phase_of(&state.0)));
            report(Report::Destination(state.1.clone()));
            shown = Some(state);
        }
        let error = supervisor.commands_error().map(str::to_owned);
        if commands_error != error {
            report(Report::CommandsError(error.clone()));
            commands_error = error;
        }
        if let Some(log) = supervisor.log_changed() {
            report(Report::Log(log));
        }
        // Whatever changed them: an input, or the periodic work after a timeout.
        if let Some(views) = supervisor.views_changed() {
            report(Report::Views(
                views
                    .into_iter()
                    .map(|(session, view)| (session, view_of(view)))
                    .collect(),
            ));
        }
        match next.take().map_or_else(|| inputs.recv_timeout(IDLE), Ok) {
            Ok(Input::Command(command, revision)) => {
                let opening = matches!(command, Command::Open { .. });
                let server = server_of(&command).map(str::to_owned);
                let sent = match &command {
                    Command::Send {
                        session,
                        text,
                        attachments,
                        ..
                    } => Some((session.clone(), text.clone(), attachments.clone())),
                    _ => None,
                };
                // Resuming on opening the panel is not the person's request: when nothing can be
                // resumed, the panel's state line already says why.
                let quiet = matches!(command, Command::Open { session: None, .. });
                match supervisor.handle(command) {
                    Ok(Done::Shown(session)) => {
                        if let Some(server) = server {
                            report(Report::Shown {
                                server,
                                session,
                                revision,
                            });
                        }
                    }
                    Ok(Done::History(listed)) => {
                        if let Some(server) = server {
                            report(Report::History {
                                server,
                                revision,
                                listed,
                            });
                        }
                    }
                    Ok(Done::Attached { server, attachment }) => {
                        report(Report::Attached { server, attachment });
                    }
                    // Nothing to resume, or resuming was refused quietly: the selection ends.
                    Ok(Done::Nothing) | Err(_) if quiet => {
                        if let Some(server) = server {
                            report(Report::Empty { server, revision });
                        }
                    }
                    Ok(Done::Nothing) => {
                        if opening && let Some(server) = server {
                            report(Report::Empty { server, revision });
                        }
                    }
                    Err(refusal) => {
                        if let Some(server) = server {
                            let (session, text, attachments) = match sent {
                                Some((session, text, attachments)) => {
                                    (session, Some(text), attachments)
                                }
                                None => (None, None, Vec::new()),
                            };
                            report(Report::Refused {
                                revision,
                                server,
                                session,
                                text,
                                attachments,
                                message: refusal.message(),
                            });
                        }
                    }
                }
            }
            Ok(Input::Event(event)) if streams_text(&event) => {
                let until = Instant::now() + Duration::from_millis(16);
                supervisor.on_event(event);
                next = stream_frame(inputs, until, |event| {
                    // Keep every deadline check between inputs, even within a frame.
                    supervisor.tick(Instant::now() + skew);
                    supervisor.on_event(event);
                });
            }
            Ok(Input::Event(event)) => {
                supervisor.on_event(event);
            }
            Ok(Input::ReadsReady) => {
                supervisor.on_reads_ready();
            }
            Ok(Input::Open) => {
                let _ = supervisor.open();
            }
            Ok(Input::Restart(seen)) => {
                let _ = supervisor.restart(&seen);
            }
            Ok(Input::DeleteAll) => {
                // Stop the runtime and release its lifecycle lock before deleting.
                drop(supervisor);
                report(Report::Deleted(super::copilot_data::delete(base)));
                return;
            }
            #[cfg(test)]
            Ok(Input::Quit) => return,
            #[cfg(test)]
            Ok(Input::Advance(by)) => skew += by,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // After every input, and at least once a second under continuous traffic.
        supervisor.tick(Instant::now() + skew);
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

/// A thread that ends drops the commands it had not handled: no selection waits on them.
fn end_selections(s: &mut State) {
    s.copilot_panel.selecting = false;
    for session in s.parked.values_mut() {
        session.copilot_panel.selecting = false;
    }
}

pub(super) fn apply(s: &mut State, report: Report) {
    // What decides whether a task proposal is still offered: its runtime and conversations.
    let proposals = matches!(
        report,
        Report::Views(_)
            | Report::Destination(_)
            | Report::Ready(_)
            | Report::Exited
            | Report::Deleted(_)
    );
    apply_report(s, report);
    if proposals {
        crate::copilot_tasks::observe(s);
    }
}

fn apply_report(s: &mut State, report: Report) {
    match report {
        Report::Installed(installed) => {
            s.copilot.installed = installed;
            if !installed {
                // Nothing starts until the runtime is downloaded; then opening starts it again.
                s.copilot.phase = Phase::Stopped;
            }
        }
        // A new thread hears every connection again.
        Report::Ready(commands) => {
            s.copilot.commands = Some(commands);
            s.copilot.connections.clear();
            end_selections(s);
        }
        Report::Exited => {
            s.copilot.commands = None;
            end_selections(s);
        }
        Report::Deleted(result) => super::copilot_data::deleted(s, result),
        Report::Phase(phase) => s.copilot.phase = phase,
        Report::Destination(destination) => {
            if let Some(destination) = &destination {
                // What Ask Copilot chose for another recipient is dropped, never moved
                // (review 4).
                copilot_panel::drop_moved(&mut s.copilot_panel, &destination.recipient);
                for session in s.parked.values_mut() {
                    copilot_panel::drop_moved(&mut session.copilot_panel, &destination.recipient);
                }
                s.copilot.recipient = destination.recipient.clone();
                // Attachments are made for one recipient: a new one drops them (design: Context
                // and attachments).
                let recipient = destination.recipient.as_str();
                s.copilot_panel
                    .attachments
                    .retain(|attachment| attachment.recipient == recipient);
                for session in s.parked.values_mut() {
                    session
                        .copilot_panel
                        .attachments
                        .retain(|attachment| attachment.recipient == recipient);
                }
            }
            s.copilot.destination = destination;
        }
        Report::Log(log) => s.copilot.log = Some(Arc::new(log)),
        Report::CommandsError(error) => s.copilot.commands_error = error,
        Report::Views(views) => {
            super::copilot_runs::sweep(&mut s.copilot.runs, &views);
            s.copilot.views = Arc::new(views);
        }
        Report::History {
            server,
            revision,
            listed,
        } => {
            if let Some(panel) = server_panel(s, &server)
                && panel.revision == revision
                && std::mem::take(&mut panel.listing)
            {
                panel.history = Some(listed);
            }
        }
        Report::Empty { server, revision } => {
            if let Some(panel) = server_panel(s, &server)
                && panel.revision == revision
            {
                panel.selecting = false;
            }
        }
        Report::Shown {
            server,
            session,
            revision,
        } => {
            if let Some(panel) = server_panel(s, &server)
                && panel.revision == revision
            {
                panel.selecting = false;
                panel.conversation = Some(session);
            }
        }
        Report::Attached { server, attachment } => {
            let recipient = s.copilot.recipient.clone();
            if let Some(panel) = server_panel(s, &server)
                && attachment.recipient == recipient
            {
                panel.attach(attachment);
            }
        }
        Report::Refused {
            revision,
            server,
            session,
            text,
            attachments,
            message,
        } => {
            let recipient = s.copilot.recipient.clone();
            if let Some(panel) = server_panel(s, &server) {
                if panel.revision == revision {
                    panel.selecting = false;
                    panel.error = message;
                }
                // Back on the composer, unless the recipient they were made for changed.
                for attachment in attachments {
                    if attachment.recipient == recipient {
                        panel.attach(attachment);
                    }
                }
                if let Some(text) = text {
                    // Back where it was written, unless the person has written something since.
                    if panel.revision == revision
                        && panel.composer.trim().is_empty()
                        && panel.conversation == session
                    {
                        panel.composer = text;
                    } else {
                        panel.returned.push(text);
                    }
                }
            }
        }
    }
}

/// A server's SSH connection: its generation (the session's epoch, which every connect advances)
/// and the server identity it authenticated. For a local place, also what it is now: its desktop's
/// mode can change.
pub(crate) type Connection = (u64, Option<Identity>, Option<Local>);

/// Each connected server's SSH connection.
fn connections(s: &State) -> HashMap<String, Connection> {
    let mut connections: HashMap<String, Connection> = s
        .parked
        .values()
        // A local place is connected only while it is shown.
        .filter(|session| session.connected && session.copilot_local.is_none())
        .filter_map(|session| {
            let connection = (session.epoch, session.authenticated.clone(), None);
            Some((session.selected.clone()?, connection))
        })
        .collect();
    if super::copilot_local::selected_connected(s)
        && let Some(server) = &s.selected
    {
        let local = super::copilot_local::shown(s, server);
        connections.insert(server.clone(), (s.epoch, s.authenticated.clone(), local));
    }
    connections
}

/// What changed since the thread last heard, as commands, now recorded as heard. A connection
/// that ended or was replaced voids its server's cards in the executor.
pub(super) fn connection_changes(s: &mut State) -> Vec<Command> {
    if s.copilot.commands.is_none() {
        return Vec::new();
    }
    let now = connections(s);
    let before = std::mem::replace(&mut s.copilot.connections, now.clone());
    let mut changes: Vec<(String, Option<Connection>)> = now
        .iter()
        .filter(|(server, connection)| before.get(*server) != Some(connection))
        .map(|(server, connection)| (server.clone(), Some(connection.clone())))
        .chain(
            before
                .keys()
                .filter(|server| !now.contains_key(*server))
                .map(|server| (server.clone(), None)),
        )
        .collect();
    changes.sort_by(|a, b| a.0.cmp(&b.0));
    changes
        .into_iter()
        .flat_map(|(server, connection)| {
            let (generation, authenticated, local) = match connection {
                Some((generation, authenticated, local)) => {
                    (Some(generation), authenticated, local)
                }
                None => (None, None, None),
            };
            // What a local place is goes before its connection.
            let local = local.map(|local| Command::Local {
                server: server.clone(),
                local,
            });
            local.into_iter().chain([Command::Connected {
                server,
                generation,
                authenticated,
            }])
        })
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
        self.sync_copilot_local();
        let (commands, changes) = self
            .state
            .revise(|s| (s.copilot.commands.clone(), connection_changes(s)));
        if let Some(commands) = commands {
            for change in changes {
                let _ = commands.send(Input::Command(change, 0));
            }
            self.sync_copilot_tabs();
        }
    }

    /// The person pressed Restart, next to why the copilot stopped. Nothing else calls this: it
    /// also acknowledges a safety stop.
    pub(crate) fn restart_copilot(&self) {
        let (commands, phase) = self
            .state
            .with(|s| (s.copilot.commands.clone(), s.copilot.phase.clone()));
        match (commands, phase) {
            (Some(commands), Phase::Failed(seen)) => {
                let _ = commands.send(Input::Restart(seen));
            }
            _ => self.start_copilot(),
        }
    }

    /// Starts the copilot's thread, or asks it to start the runtime again after a failure, because
    /// the panel opened. That never ends a safety stop. Only the preview calls this.
    pub(crate) fn start_copilot(&self) {
        let (commands, phase) = self
            .state
            .with(|s| (s.copilot.commands.clone(), s.copilot.phase.clone()));
        if let Some(commands) = commands {
            if matches!(phase, Phase::Failed(_)) {
                let _ = commands.send(Input::Open);
            }
            return;
        }
        if matches!(phase, Phase::Starting)
            || !runtime::validated_platform()
            || self.state.with(|s| s.copilot.deleting)
        {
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
        if super::copilot_reads::SERVER_READS {
            self.serve_desktop_reads();
        }
        let ui = self.clone();
        let _ = self.scope.spawn(async move {
            while let Ok(report) = rx.recv().await {
                ui.state.revise(|s| apply(s, report));
                ui.sync_copilot_connections();
                ui.resume_copilot();
            }
        });
    }
}

/// The pinned package's size for the Download row: `Some(0)` for a local package (development
/// builds), `None` when no package is published for this system.
pub(crate) fn runtime_download_size() -> Option<u64> {
    octos::local_package()
        .map(|_| 0)
        .or_else(|| octos::package().map(|asset| asset.size))
}

#[derive(Debug, PartialEq)]
enum DownloadEvent {
    Progress(u64),
    Finished(Result<(), String>),
}

/// Where the runtime comes from: a local package in development builds, otherwise the pinned
/// release, if this system has one.
enum Origin {
    Local(PathBuf),
    Published(arcnix_core::software::updates::Asset),
}

fn origin() -> Option<Origin> {
    octos::local_package()
        .map(Origin::Local)
        .or_else(|| octos::package().map(Origin::Published))
}

/// Downloads, verifies and installs the pinned runtime into `base`, as pgAdmin's component is.
fn download_runtime(
    base: &Path,
    origin: Option<Origin>,
    cancel: &AtomicBool,
    reply: impl Fn(DownloadEvent),
) {
    use arcnix_core::software::updates;

    let check = || {
        anyhow::ensure!(!cancel.load(Ordering::Acquire), "Download cancelled");
        Ok(())
    };
    let mut shown = 0;
    let result = match origin {
        Some(Origin::Local(package)) => octos::install_local(base, &package, check),
        Some(Origin::Published(asset)) => octos::install(
            base,
            &updates::Source::github(),
            &asset,
            check,
            |done, total| {
                let percent = done * 100 / total.max(1);
                if percent != shown {
                    shown = percent;
                    reply(DownloadEvent::Progress(percent));
                }
            },
        ),
        None => Err(anyhow::anyhow!(
            "The copilot runtime is not available for this system yet"
        )),
    };
    if result.is_ok() {
        // Older versions are not needed by this Arcnix; newer ones stay for the one that
        // installed them.
        let _ = octos::remove_superseded(base);
    }
    reply(DownloadEvent::Finished(
        result.map(drop).map_err(|error| format!("{error:#}")),
    ));
}

impl Ui {
    /// Downloads the runtime, then starts the copilot. Only the preview offers it.
    pub(crate) fn download_copilot_runtime(&self) {
        let Ok(root) = self.store.local_data_root() else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let began = self.state.revise(|s| {
            if s.copilot.download.downloading() {
                return false;
            }
            s.copilot.download = RuntimeDownload::Downloading {
                cancel: cancel.clone(),
                percent: 0,
            };
            true
        });
        if !began {
            return;
        }
        let base = root.join("apps").join("octos");
        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || {
            download_runtime(&base, origin(), &cancel, |event| {
                let _ = tx.send_blocking(event);
            })
        });
        let ui = self.clone();
        let _ = self.scope.spawn(async move {
            while let Ok(event) = rx.recv().await {
                let finished = ui.state.revise(|s| match event {
                    DownloadEvent::Progress(value) => {
                        if let RuntimeDownload::Downloading { percent, .. } =
                            &mut s.copilot.download
                        {
                            *percent = value;
                        }
                        false
                    }
                    DownloadEvent::Finished(result) => {
                        s.copilot.download = match result {
                            Ok(()) => RuntimeDownload::Idle,
                            Err(error) => RuntimeDownload::Failed(error),
                        };
                        true
                    }
                });
                if finished {
                    if !ui
                        .state
                        .with(|s| matches!(s.copilot.download, RuntimeDownload::Failed(_)))
                    {
                        ui.start_copilot();
                    }
                    break;
                }
            }
        });
    }

    pub(crate) fn cancel_copilot_download(&self) {
        self.state.with(|s| {
            if let RuntimeDownload::Downloading { cancel, .. } = &s.copilot.download {
                cancel.store(true, Ordering::Release);
            }
        });
    }
}

#[cfg(all(test, feature = "copilot-preview"))]
#[path = "copilot_smoke.rs"]
mod smoke;

#[cfg(test)]
mod tests {
    use arcnix_core::automation::copilot::executor;

    use super::*;
    use crate::{AppConfig, ServerSession};

    #[test]
    fn frames_preserve_every_delta_and_stop_at_the_first_other_input() {
        use arcnix_core::automation::copilot::connection::Inbound;

        let event = |kind: &str| {
            Event::Inbound(Inbound {
                generation: 1,
                seq: 0,
                method: "projection/envelope".into(),
                params: serde_json::json!({"payload": {"type": kind}}),
                id: None,
                received: Instant::now(),
            })
        };
        let (tx, rx) = mpsc::channel();
        let deltas = [event("assistant_delta"), event("reasoning_delta")];
        let end = event("turn_terminal");
        for input in deltas.iter().chain([&end]) {
            tx.send(Input::Event(input.clone())).unwrap();
        }
        tx.send(Input::ReadsReady).unwrap();
        tx.send(Input::Event(event("assistant_delta"))).unwrap();
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let next = stream_frame(&rx, deadline, |event| seen.push(event));
        assert_eq!(seen, deltas);
        assert!(matches!(next, Some(Input::Event(event)) if event == end));
        assert!(matches!(
            stream_frame(&rx, deadline, |_| panic!()),
            Some(Input::ReadsReady)
        ));
        assert!(stream_frame(&rx, Instant::now() - IDLE, |_| panic!()).is_none());
        assert!(matches!(rx.try_recv(), Ok(Input::Event(_))));
    }

    /// Queue both sides of Stop before the worker can consume any deltas.
    /// Check progress by protocol order, independent of the machine's frame rate.
    #[test]
    fn stop_interrupts_between_two_stream_bursts_without_losing_text() {
        use std::cell::Cell;

        use arcnix_core::automation::copilot::connection::Inbound;
        use arcnix_core::automation::copilot::testing::Scripted;
        use arcnix_core::automation::copilot::worker::Item;
        use serde_json::json;

        const BURST: usize = 4096;
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("apps").join("octos");
        let path = settings_at(root.path(), "http://127.0.0.1:9/v1");
        save_server_as(&path, "deploy");
        let layout = Layout::open(&base).unwrap();
        let owner = Owner::acquire(&layout).unwrap().unwrap();
        let scripted = Scripted::default();
        let supervisor =
            Supervisor::new(owner, path, Keys, scripted.clone(), Arc::new(NoServerReads))
                .with_any_provider();
        let (sender, inputs) = mpsc::channel();
        let stop_queued = Cell::new(None::<Instant>);
        let frames = Cell::new(0usize);
        let last = Cell::new(0usize);
        let report = |report| match report {
            Report::Phase(Phase::Failed(reason)) => panic!("{reason}"),
            Report::Refused { message, .. } => panic!("{message}"),
            Report::Destination(Some(shown)) => {
                sender
                    .send(Input::Command(
                        Command::Send {
                            server: "server-1".into(),
                            session: None,
                            text: "Inspect".into(),
                            expected: shown.expected("server-1"),
                            context: None,
                            attachments: Vec::new(),
                        },
                        0,
                    ))
                    .unwrap();
            }
            Report::Shown { session, .. } => {
                let generation = scripted.runtime(0).0.generation();
                let turn = scripted.writes(0, "turn/start")[0]["turn_id"].clone();
                for seq in 1..=2 * BURST {
                    if seq == BURST + 1 {
                        stop_queued.set(Some(Instant::now()));
                        sender
                            .send(Input::Command(
                                Command::Stop {
                                    session: session.clone(),
                                },
                                0,
                            ))
                            .unwrap();
                    }
                    let text = if seq <= BURST { "a" } else { "b" };
                    let params = json!({
                        "session_id": session, "turn_id": turn, "thread_id": turn, "seq": seq,
                        "payload": {
                            "type": "assistant_delta",
                            "data": {"assistant_segment_id":"s", "text":text}
                        }
                    });
                    let frame = Inbound {
                        generation,
                        seq: seq as u64,
                        method: "projection/envelope".into(),
                        params,
                        id: None,
                        received: Instant::now(),
                    };
                    sender.send(Input::Event(Event::Inbound(frame))).unwrap();
                }
                sender.send(Input::Quit).unwrap();
            }
            Report::Views(views) => {
                let Some(Item::Reply { text, .. }) =
                    views.values().next().and_then(|view| view.items.last())
                else {
                    return;
                };
                let interrupts = scripted.writes(0, "turn/interrupt");
                let length = text.len();
                assert!(length > last.get());
                if length <= BURST {
                    assert!(interrupts.is_empty());
                } else {
                    assert_eq!(interrupts.len(), 1);
                    assert_eq!(
                        interrupts[0]["turn_id"],
                        scripted.writes(0, "turn/start")[0]["turn_id"]
                    );
                    if last.get() <= BURST {
                        assert_eq!(
                            last.get(),
                            BURST,
                            "the complete pre-stop frame was delivered"
                        );
                        eprintln!(
                            "Stop queued to first post-interrupt frame in {:?}",
                            stop_queued.get().unwrap().elapsed()
                        );
                    }
                }
                assert_eq!(
                    *text,
                    "a".repeat(length.min(BURST)) + &"b".repeat(length.saturating_sub(BURST))
                );
                frames.set(frames.get() + 1);
                last.set(length);
            }
            _ => {}
        };
        serve(&base, supervisor, &sender, &inputs, &report);
        assert_eq!(last.get(), 2 * BURST);
        assert!(frames.get() < 2 * BURST, "text updates shared frames");
    }

    /// A host that reads nothing, for tests: every read fails.
    struct NoServerReads;
    impl ToolHost for NoServerReads {
        fn fetch(&self, _: &executor::Fetch<'_>) -> Result<serde_json::Value, String> {
            Err("Reading servers is not available yet.".into())
        }
        fn known_secrets(&self, _: &executor::Identity, _: Option<u64>) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn current_secrets(&self, _: &executor::Identity) -> Option<Vec<String>> {
            Some(Vec::new())
        }
    }

    /// A safety stop ends only by its own button, which says what the person was shown. Opening
    /// the panel, by itself or with Ask Copilot, asks for a start that acknowledges nothing.
    #[test]
    fn only_the_restart_button_acknowledges_why_the_copilot_stopped() {
        use arcnix_core::automation::copilot::attachments::Source;
        let bench = copilot_panel::tests::Bench::new();
        let (commands, inputs) = mpsc::channel();
        let alarm = "The copilot stopped: a reason.";
        bench.ui.state.revise(|s| {
            s.copilot.commands = Some(commands);
            s.copilot.phase = Phase::Failed(alarm.into());
        });
        let sent = || {
            let sent = inputs.try_iter().filter_map(|input| match input {
                Input::Open => Some(None),
                Input::Restart(seen) => Some(Some(seen)),
                _ => None,
            });
            sent.collect::<Vec<_>>()
        };
        let opened = if crate::COPILOT_PREVIEW { 1 } else { 0 };
        for _ in 0..2 {
            bench.ui.toggle_copilot();
            assert!(sent().is_empty(), "closed");
            bench.ui.toggle_copilot();
            assert_eq!(sent(), vec![None; opened]);
        }
        bench.ui.toggle_copilot();
        bench.ui.ask_copilot(Source::Logs, "Log", Ok("line".into()));
        assert_eq!(sent(), vec![None; opened]);
        bench.ui.resume_copilot();
        bench.ui.start_copilot();
        assert_eq!(sent(), [None]);

        bench.ui.state.revise(|s| s.copilot_panel.open = true);
        // What the button does; a platform without the copilot shows another reason, and no button.
        if bench.offers("Restart") {
            bench.press("Restart");
        } else {
            assert!(!runtime::validated_platform() || !crate::COPILOT_PREVIEW);
            bench.ui.restart_copilot();
        }
        assert_eq!(sent(), [Some(alarm.to_owned())]);
    }

    #[test]
    fn missing_or_invalid_packages_never_start_a_runtime() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("apps").join("octos");
        assert!(component(&base, None).unwrap().is_none());
        let archive = root.path().join("broken.zip");
        std::fs::write(&archive, b"not a package").unwrap();
        assert!(component(&base, Some(&archive)).is_err());
        assert!(octos::installed(&base).is_none());
    }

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
    fn attachment(recipient: &str, label: &str) -> Attachment {
        Attachment::prepare(
            arcnix_core::automation::copilot::attachments::Source::Logs,
            label,
            "nginx: bind() failed",
            &arcnix_core::automation::copilot::redaction::Redactor::new([]),
            serde_json::from_value(serde_json::json!("sha256:a")).unwrap(),
            recipient,
        )
    }

    fn identity(name: &str) -> Identity {
        serde_json::from_value(serde_json::json!(format!("sha256:{name}"))).unwrap()
    }

    /// A runtime's destination for recipient `name`, with server A at `identity`.
    fn destination_for(name: &str, identity_of_a: &str) -> Destination {
        Destination {
            recipient: name.into(),
            label: String::new(),
            generation: 1,
            identities: [("A".to_owned(), identity(identity_of_a))].into(),
        }
    }

    /// Settings for `provider` and `model`, as this window would show them; their recipient.
    fn configure(s: &mut State, provider: &str, model: &str) -> String {
        s.config.settings.ai.provider = provider.into();
        s.config.settings.ai.model = model.into();
        arcnix_core::automation::copilot::settings::recipient_of(&s.config.settings.ai, true)
            .unwrap()
    }

    /// Ask Copilot chose something for the selected server, as the panel does: for the
    /// destination this window knows now.
    fn ask(s: &mut State, marker: &str) {
        let bound = copilot_panel::Bound::now(s);
        s.copilot_panel.waiting.push(copilot_panel::Asked {
            source: arcnix_core::automation::copilot::attachments::Source::Logs,
            label: "Log".into(),
            content: Ok(marker.into()),
            bound,
        });
    }

    /// The runtime runs, and the panel can send to it.
    fn running(s: &mut State) {
        let (tx, _rx) = std::sync::mpsc::channel();
        s.copilot.commands = Some(tx);
        s.copilot.phase = Phase::Running;
    }

    #[test]
    fn review5_unchanged_first_recipient_still_works() {
        use arcnix_core::automation::copilot::settings::recipient_of;
        let mut s = state_with_b_parked();
        s.authenticated = Some(identity("a"));
        s.config.settings.ai.provider = "deepseek".into();
        s.config.settings.ai.model = "deepseek-chat".into();
        let first = recipient_of(&s.config.settings.ai, true).unwrap();
        ask(&mut s, "SYNTHETIC-UNCHANGED");
        running(&mut s);
        apply(
            &mut s,
            Report::Destination(Some(destination_for(&first, "a"))),
        );
        assert_eq!(attached_for(&mut s), [first]);
    }

    #[test]
    fn review5_first_ask_uses_the_configured_recipient() {
        use arcnix_core::automation::copilot::settings::recipient_of;
        let mut s = state_with_b_parked();
        s.authenticated = Some(identity("a"));
        s.config.settings.ai.provider = "deepseek".into();
        s.config.settings.ai.model = "deepseek-chat".into();
        let first = recipient_of(&s.config.settings.ai, true).unwrap();
        ask(&mut s, "SYNTHETIC-FIRST");
        s.config.settings.ai.provider = "openai".into();
        s.config.settings.ai.model = "gpt-4o".into();
        let second = recipient_of(&s.config.settings.ai, true).unwrap();
        assert_ne!(first, second);
        running(&mut s);
        apply(
            &mut s,
            Report::Destination(Some(destination_for(&second, "a"))),
        );
        assert!(
            attached_for(&mut s).is_empty(),
            "first pending item rebound to a different provider"
        );
    }

    #[test]
    fn review5_inflight_read_does_not_cross_two_reported_destinations() {
        use copilot_panel::{Bound, Reading, file_answer};
        let mut s = state_with_b_parked();
        s.authenticated = Some(identity("a"));
        use arcnix_core::automation::copilot::settings::recipient_of;
        s.config.settings.ai.provider = "deepseek".into();
        s.config.settings.ai.model = "deepseek-chat".into();
        let first = recipient_of(&s.config.settings.ai, true).unwrap();
        let bound = Bound::now(&s);
        s.copilot_panel.reading.push(Reading {
            serial: 7,
            source: arcnix_core::automation::copilot::attachments::Source::File,
            path: "/srv/app.conf".into(),
            draft: None,
            bound,
        });
        running(&mut s);
        apply(
            &mut s,
            Report::Destination(Some(destination_for(&first, "a"))),
        );
        apply(&mut s, Report::Destination(None));
        s.config.settings.ai.provider = "openai".into();
        s.config.settings.ai.model = "gpt-4o".into();
        let second = recipient_of(&s.config.settings.ai, true).unwrap();
        assert_ne!(first, second);
        apply(
            &mut s,
            Report::Destination(Some(destination_for(&second, "a"))),
        );
        if let Some(asked) = file_answer(&mut s, 7, Ok(Ok(b"SYNTHETIC-READ".to_vec()))) {
            s.copilot_panel.waiting.push(asked);
        }
        assert!(
            attached_for(&mut s).is_empty(),
            "a read pending across r1 and r2 was attached to r2"
        );
    }

    /// Review 5: on the window's first start, what Ask Copilot chose is bound to the recipient
    /// the header shows from this window's settings. If settings name another provider by the
    /// time the runtime reports one, it is dropped from every server's panel, still being read
    /// or waiting, and said so.
    #[test]
    fn first_start_items_keep_the_recipient_the_header_showed() {
        use copilot_panel::{Reading, file_answer};
        let mut s = state_with_b_parked();
        s.authenticated = Some(identity("a"));
        configure(&mut s, "deepseek", "deepseek-chat");
        ask(&mut s, "SYNTHETIC-ACTIVE");
        let bound = s.copilot_panel.waiting[0].bound.clone();
        let parked = &mut s.parked.get_mut(&Some("B".into())).unwrap().copilot_panel;
        parked.waiting = s.copilot_panel.waiting.clone();
        parked.reading.push(Reading {
            serial: 3,
            source: arcnix_core::automation::copilot::attachments::Source::File,
            path: "/srv/app.conf".into(),
            draft: None,
            bound,
        });
        let other = configure(&mut s, "openai", "gpt-4o");
        running(&mut s);
        apply(
            &mut s,
            Report::Destination(Some(destination_for(&other, "a"))),
        );
        assert!(attached_for(&mut s).is_empty());
        let parked = &s.parked[&Some("B".into())].copilot_panel;
        assert!(parked.waiting.is_empty() && parked.reading.is_empty());
        assert_eq!(parked.error, copilot_panel::DROPPED);
        assert_eq!(s.copilot_panel.error, copilot_panel::DROPPED);
        // The parked read's answer, when it comes, adds nothing.
        let parked = &mut s.parked.get_mut(&Some("B".into())).unwrap();
        std::mem::swap(&mut s.copilot_panel, &mut parked.copilot_panel);
        assert!(file_answer(&mut s, 3, Ok(Ok(b"SYNTHETIC-READ".to_vec()))).is_none());
    }

    /// Review 5: Custom's keyed and keyless routes make different recipients, and whether a key
    /// is saved is not known while no runtime runs. What Ask Copilot chose then is bound to no
    /// recipient: it is attached to none, and the person is asked to add it again. While the
    /// runtime runs, its destination is the one shown, and the item goes there.
    #[test]
    fn an_unknown_recipient_is_never_a_wildcard() {
        let mut s = state_with_b_parked();
        s.authenticated = Some(identity("a"));
        s.config.settings.ai.provider = "custom".into();
        s.config.settings.ai.model = "m".into();
        s.config.settings.ai.endpoint = "http://127.0.0.1:9/v1".into();
        let keyed =
            arcnix_core::automation::copilot::settings::recipient_of(&s.config.settings.ai, true)
                .unwrap();
        ask(&mut s, "SYNTHETIC-CUSTOM");
        assert_eq!(s.copilot_panel.waiting[0].bound.recipient, None);
        let parked = &mut s.parked.get_mut(&Some("B".into())).unwrap().copilot_panel;
        parked.waiting = s.copilot_panel.waiting.clone();
        running(&mut s);
        apply(
            &mut s,
            Report::Destination(Some(destination_for(&keyed, "a"))),
        );
        assert!(
            attached_for(&mut s).is_empty(),
            "not taken for the first recipient"
        );
        assert_eq!(s.copilot_panel.error, copilot_panel::UNKNOWN_RECIPIENT);
        assert_eq!(
            s.parked[&Some("B".into())].copilot_panel.error,
            copilot_panel::UNKNOWN_RECIPIENT
        );
        assert!(s.parked[&Some("B".into())].copilot_panel.waiting.is_empty());

        // Running: the destination is known, and what is chosen now goes to it.
        s.copilot_panel.error.clear();
        ask(&mut s, "SYNTHETIC-KNOWN");
        assert_eq!(attached_for(&mut s), [keyed]);
        assert!(s.copilot_panel.error.is_empty());
    }

    fn attached_for(s: &mut State) -> Vec<String> {
        copilot_panel::attach_commands(s)
            .into_iter()
            .map(|command| match command {
                Command::Attach { expected, .. } => expected.recipient,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    /// Review 4: what Ask Copilot queued while the runtime was between r1 and r2 is dropped, in
    /// every server's panel, and said so; it is never made into an attachment for r2.
    #[test]
    fn pending_ask_does_not_move_to_a_new_recipient() {
        let mut s = state_with_b_parked();
        s.authenticated = Some(identity("a"));
        let r1 = configure(&mut s, "deepseek", "deepseek-chat");
        apply(&mut s, Report::Destination(Some(destination_for(&r1, "a"))));
        s.copilot_panel.open = true;
        apply(&mut s, Report::Destination(None));
        ask(&mut s, "SYNTHETIC-PENDING-MARKER");
        let parked = &mut s.parked.get_mut(&Some("B".into())).unwrap().copilot_panel;
        parked.waiting = s.copilot_panel.waiting.clone();
        assert!(copilot_panel::attach_commands(&mut s).is_empty());
        running(&mut s);
        apply(
            &mut s,
            Report::Destination(Some(destination_for("r2", "a"))),
        );
        assert!(
            copilot_panel::attach_commands(&mut s).is_empty(),
            "queued attachment reassigned to r2"
        );
        assert!(s.copilot_panel.waiting.is_empty());
        assert!(s.parked[&Some("B".into())].copilot_panel.waiting.is_empty());
        assert_eq!(s.copilot_panel.error, copilot_panel::DROPPED);
        assert_eq!(
            s.parked[&Some("B".into())].copilot_panel.error,
            copilot_panel::DROPPED
        );
    }

    /// Review 4, positive controls: on the window's first start, what was asked goes to the
    /// first recipient the runtime reports; across a restart with the same recipient it is kept.
    /// The server's identity changing drops it, and says so.
    #[test]
    fn pending_asks_go_to_the_destination_they_were_asked_for() {
        let mut s = state_with_b_parked();
        s.authenticated = Some(identity("a"));
        let r1 = configure(&mut s, "deepseek", "deepseek-chat");
        let r1 = r1.as_str();
        ask(&mut s, "FIRST");
        running(&mut s);
        assert!(
            attached_for(&mut s).is_empty(),
            "nothing before a destination"
        );
        apply(&mut s, Report::Destination(Some(destination_for(r1, "a"))));
        assert_eq!(attached_for(&mut s), [r1], "first start");

        apply(&mut s, Report::Destination(None));
        ask(&mut s, "AGAIN");
        apply(&mut s, Report::Destination(Some(destination_for(r1, "a"))));
        assert_eq!(attached_for(&mut s), [r1], "the same recipient");
        assert!(s.copilot_panel.error.is_empty());

        // The server's identity changed (another host key): dropped, not moved.
        ask(&mut s, "MOVED");
        s.authenticated = Some(identity("b"));
        apply(&mut s, Report::Destination(Some(destination_for(r1, "b"))));
        assert!(attached_for(&mut s).is_empty());
        assert!(s.copilot_panel.waiting.is_empty());
        assert_eq!(s.copilot_panel.error, copilot_panel::DROPPED);
    }

    /// Review 4: a file check or read is answered for the destination it was asked for, and an
    /// answer nobody waits for adds nothing. The editor's text goes once its path is checked; a
    /// path that goes through a link, or could not be checked, is skipped and says why.
    #[test]
    fn file_answers_keep_their_request() {
        use arcnix_core::automation::copilot::host::{NEVER_SENT, PATH_UNCHECKED, THROUGH_A_LINK};
        use arcnix_core::automation::copilot::local_files::OTHER_NAMES;
        use arcnix_core::automation::copilot::server_tools::Unsent;
        use copilot_panel::{Bound, Reading, file_answer};
        let mut s = state_with_b_parked();
        let asked_for = Bound {
            recipient: Some("r1".into()),
            identity: Some(identity("a")),
        };
        let reading = |serial, draft: Option<&str>| Reading {
            serial,
            source: if draft.is_some() {
                arcnix_core::automation::copilot::attachments::Source::Editor
            } else {
                arcnix_core::automation::copilot::attachments::Source::File
            },
            path: "/srv/app.conf".into(),
            draft: draft.map(str::to_owned),
            bound: asked_for.clone(),
        };
        s.copilot_panel.reading = vec![reading(7, None), reading(8, Some("DRAFT"))];
        // Answered after the destination changed: it still belongs to the one asked for.
        s.copilot.recipient = "r2".into();
        s.authenticated = Some(identity("b"));

        assert!(file_answer(&mut s, 99, Ok(Ok(b"STALE".to_vec()))).is_none());
        assert_eq!(
            s.copilot_panel.reading.len(),
            2,
            "a stale answer changes nothing"
        );
        let file = file_answer(&mut s, 7, Ok(Ok(b"server text".to_vec()))).unwrap();
        assert_eq!(file.content, Ok("server text".into()));
        assert_eq!(file.bound, asked_for);
        assert!(
            file_answer(&mut s, 7, Ok(Ok(b"AGAIN".to_vec()))).is_none(),
            "once"
        );
        let editor = file_answer(&mut s, 8, Ok(Ok(Vec::new()))).unwrap();
        assert_eq!(editor.content, Ok("DRAFT".into()));

        for (result, reason) in [
            (Ok(Err(Unsent::NeverSent)), NEVER_SENT),
            (Ok(Err(Unsent::Link)), THROUGH_A_LINK),
            (Ok(Err(Unsent::OtherNames)), OTHER_NAMES),
            (Err("connection lost".to_owned()), PATH_UNCHECKED),
        ] {
            s.copilot_panel.reading = vec![reading(9, Some("DRAFT"))];
            let skipped = file_answer(&mut s, 9, result).unwrap();
            assert_eq!(skipped.content, Err(reason.to_owned()));
        }
        // A Files read that failed adds nothing, and says why.
        s.copilot_panel.reading = vec![reading(10, None)];
        assert!(file_answer(&mut s, 10, Err("File exceeds 256 KiB".into())).is_none());
        assert!(s.copilot_panel.error.ends_with("File exceeds 256 KiB"));
    }

    /// Attachments are made for one recipient (design: Context and attachments): one made for
    /// another is not added, a new recipient drops them from every server's panel, and a refused
    /// message's attachments come back only while their recipient is still the one.
    #[test]
    fn attachments_follow_their_recipient() {
        let mut state = state_with_b_parked();
        let destination = |recipient: &str| Destination {
            recipient: recipient.into(),
            label: "Custom · m · e".into(),
            generation: 1,
            identities: Default::default(),
        };
        apply(&mut state, Report::Destination(Some(destination("r1"))));
        for (server, recipient, label) in [("A", "r1", "a"), ("B", "r1", "b"), ("A", "r0", "old")] {
            apply(
                &mut state,
                Report::Attached {
                    server: server.into(),
                    attachment: attachment(recipient, label),
                },
            );
        }
        let labels = |panel: &copilot_panel::Panel| -> Vec<String> {
            panel.attachments.iter().map(|a| a.label.clone()).collect()
        };
        assert_eq!(labels(&state.copilot_panel), ["a"], "not one made for r0");
        assert_eq!(
            labels(&state.parked[&Some("B".into())].copilot_panel),
            ["b"]
        );

        apply(&mut state, Report::Destination(None));
        assert_eq!(labels(&state.copilot_panel), ["a"], "kept while none runs");
        apply(&mut state, Report::Destination(Some(destination("r2"))));
        assert!(state.copilot_panel.attachments.is_empty());
        assert!(
            state.parked[&Some("B".into())]
                .copilot_panel
                .attachments
                .is_empty()
        );

        apply(
            &mut state,
            Report::Refused {
                revision: 0,
                server: "A".into(),
                session: None,
                text: Some("Why?".into()),
                attachments: vec![attachment("r2", "back"), attachment("r1", "gone")],
                message: "refused".into(),
            },
        );
        assert_eq!(labels(&state.copilot_panel), ["back"]);
    }

    #[test]
    fn reports_reach_their_servers_panel() {
        let mut state = state_with_b_parked();
        apply(
            &mut state,
            Report::Shown {
                revision: 0,
                server: "B".into(),
                session: "S-B".into(),
            },
        );
        apply(
            &mut state,
            Report::Shown {
                revision: 0,
                server: "C".into(),
                session: "S-C".into(),
            },
        );
        assert_eq!(state.copilot_panel.conversation, None);
        let b = &state.parked[&Some("B".into())].copilot_panel;
        assert_eq!(b.conversation.as_deref(), Some("S-B"));

        let destination = Destination {
            recipient: "r1".into(),
            label: "Custom · m · e".into(),
            generation: 1,
            identities: Default::default(),
        };
        apply(&mut state, Report::Destination(Some(destination.clone())));
        assert_eq!(state.copilot.destination.as_ref(), Some(&destination));
        assert_eq!(state.copilot.recipient, "r1");
        apply(&mut state, Report::Destination(None));
        assert_eq!(state.copilot.destination, None, "nothing to send for");

        let (commands, _inputs) = mpsc::channel();
        apply(&mut state, Report::Ready(commands));
        apply(&mut state, Report::Phase(Phase::Failed("stopped".into())));
        assert!(state.copilot.commands.is_some(), "a stop keeps the thread");
        apply(&mut state, Report::Exited);
        assert!(state.copilot.commands.is_none());
    }

    #[test]
    fn new_conversation_ignores_late_selection_and_preserves_refused_text() {
        let mut state = state_with_b_parked();
        state.copilot_panel.new_conversation();
        apply(
            &mut state,
            Report::Shown {
                server: "A".into(),
                session: "old".into(),
                revision: 0,
            },
        );
        apply(&mut state, refused("A", None));
        assert_eq!(state.copilot_panel.conversation, None);
        assert!(state.copilot_panel.composer.is_empty());
        assert_eq!(state.copilot_panel.returned, ["Why is nginx down?"]);
    }

    /// Selection tracking (from 1244aa5) in #257's paths: a resume that shows nothing ends the
    /// selection, so sending is not held; a late resume does not replace the conversation chosen
    /// from History since; History lists only for the revision that asked.
    #[test]
    fn a_late_resume_never_replaces_a_conversation_chosen_since() {
        let mut state = state_with_b_parked();
        state.copilot_panel.select();
        let resume = state.copilot_panel.revision;
        assert!(state.copilot_panel.selecting);
        apply(
            &mut state,
            Report::Empty {
                server: "A".into(),
                revision: resume,
            },
        );
        assert!(!state.copilot_panel.selecting, "nothing to resume");
        state.copilot_panel.select();
        apply(&mut state, Report::Exited);
        assert!(!state.copilot_panel.selecting, "the thread ended");

        state.copilot_panel.select();
        let resume = state.copilot_panel.revision;
        state.copilot_panel.select();
        let chosen = state.copilot_panel.revision;
        for (revision, session) in [(resume, "latest"), (chosen, "chosen"), (resume, "late")] {
            apply(
                &mut state,
                Report::Shown {
                    revision,
                    server: "A".into(),
                    session: session.into(),
                },
            );
        }
        assert_eq!(state.copilot_panel.conversation.as_deref(), Some("chosen"));
        assert!(!state.copilot_panel.selecting);
        state.copilot_panel.listing = true;
        apply(
            &mut state,
            Report::History {
                server: "A".into(),
                revision: resume,
                listed: Vec::new(),
            },
        );
        assert!(
            state.copilot_panel.history.is_none(),
            "asked before the choice"
        );
        apply(
            &mut state,
            Report::History {
                server: "A".into(),
                revision: chosen,
                listed: Vec::new(),
            },
        );
        assert!(state.copilot_panel.history.is_some());
    }

    fn refused(server: &str, session: Option<&str>) -> Report {
        Report::Refused {
            revision: 0,
            server: server.into(),
            session: session.map(str::to_owned),
            text: Some("Why is nginx down?".into()),
            attachments: Vec::new(),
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
                Command::Connected {
                    server, generation, ..
                } => (server, generation),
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

    const KEY: &str = "fake-key-thread";

    /// A fake key store: one synthetic key, never the person's.
    struct Keys;
    impl KeyStore for Keys {
        fn read(&self, _: &str) -> anyhow::Result<zeroize::Zeroizing<String>> {
            Ok(zeroize::Zeroizing::new(KEY.into()))
        }
        fn write(&self, _: &str, key: &str) -> anyhow::Result<()> {
            anyhow::ensure!(key == KEY, "only the fake key");
            Ok(())
        }
        fn delete(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// Settings in `root` for a custom provider at `endpoint`, with the fake key saved.
    fn settings_at(root: &Path, endpoint: &str) -> PathBuf {
        use arcnix_core::automation::copilot::settings::{
            Account, Expected, current, save_key, save_settings,
        };
        let path = root.join("config.json");
        let saved = save_settings(&path, &Expected::of(&current(&path).unwrap()), |ai| {
            ai.provider = "custom".into();
            ai.model = "mock-model".into();
            ai.endpoint = endpoint.into();
        })
        .unwrap();
        let expected = Expected::of(&saved.settings.ai);
        save_key(&path, &Keys, &expected, KEY, Account::Same).unwrap();
        path
    }

    /// Saves server-1 as `username`, trusted with a synthetic host key.
    fn save_server_as(path: &Path, username: &str) {
        use arcnix_core::config::model::ServerProfile;
        use arcnix_core::config::store::ConfigStore;
        let store = ConfigStore::at(path.to_path_buf());
        let mut config = store.load().unwrap();
        let profile = ServerProfile {
            id: "server-1".into(),
            name: "Web".into(),
            host: "web-01.example.net".into(),
            port: 22,
            username: username.into(),
            ..ServerProfile::default()
        };
        if config.trusted_hosts.is_empty() {
            use base64::Engine;
            let key = base64::engine::general_purpose::STANDARD_NO_PAD.encode([42u8; 32]);
            config
                .trust_host(&profile.host, 22, &format!("SHA256:{key}"))
                .unwrap();
        }
        config.servers.retain(|p| p.id != profile.id);
        config.servers.push(profile);
        store.save(&config).unwrap();
    }

    /// The identity saved for server-1 at `settings`, which its connections in these tests
    /// authenticated.
    fn saved_identity(settings: &Path) -> arcnix_core::automation::copilot::servers::Identity {
        let config = arcnix_core::config::store::ConfigStore::at(settings.to_path_buf())
            .load()
            .unwrap();
        let profile = config.servers.iter().find(|p| p.id == "server-1").unwrap();
        arcnix_core::automation::copilot::servers::identity(&config, profile).unwrap()
    }

    /// Slice 6 review 1: a gated server reader through the thread's own loop, with a scripted
    /// runtime, fake keys and no server. While reads are held on their reader threads the loop
    /// keeps working:
    ///
    /// 0. (not held) a read's result comes back through the loop's wakeup and opens its card;
    /// 1. a cancel stops a held read at once and cuts its connection, and nothing is answered for
    ///    it;
    /// 2. with no input at all, the idle tick answers a held read past its deadline as `timeout`,
    ///    and cuts its connection;
    /// 3. the turn's call limit is reached and answered while the lane is full and held, with the
    ///    calls beyond the lane refused at once;
    /// 4. Restart retires the runtime: its held reads are told to stop and their connection is
    ///    closed, though one of them ignores the stop;
    /// 5. the loop ends at Quit at once, with that read still stuck.
    #[test]
    fn held_server_reads_never_hold_up_the_thread() {
        use arcnix_core::automation::copilot::connection::Inbound;
        use arcnix_core::automation::copilot::executor::{Identity, TURN_MAX_CALLS};
        use arcnix_core::automation::copilot::testing::{Gate, Scripted, until};
        use serde_json::json;

        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("apps").join("octos");
        let path = settings_at(root.path(), "http://127.0.0.1:9/v1");
        save_server_as(&path, "deploy");

        let scripted = Scripted::default();
        let gate = Arc::new(Gate::default());
        let (sender, inputs) = mpsc::channel();
        let (reports, received) = mpsc::channel();
        let (loop_sender, starter, tools, settings) = (
            sender.clone(),
            scripted.clone(),
            Arc::clone(&gate),
            path.clone(),
        );
        let thread = std::thread::spawn(move || {
            let layout = Layout::open(&base).unwrap();
            let owner = Owner::acquire(&layout).unwrap().unwrap();
            let supervisor =
                Supervisor::new(owner, settings, Keys, starter, tools).with_any_provider();
            serve(&base, supervisor, &loop_sender, &inputs, &|report| {
                let _ = reports.send(report);
            });
        });
        let next = |want: &dyn Fn(&Report) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                match received.recv_timeout(left) {
                    Ok(report) if want(&report) => return Some(report),
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            None
        };
        let Some(Report::Destination(Some(shown))) =
            next(&|r| matches!(r, Report::Destination(Some(_))))
        else {
            panic!("the scripted runtime started")
        };
        let connected = Command::Connected {
            server: "server-1".into(),
            generation: Some(1),
            authenticated: Some(saved_identity(&path)),
        };
        sender.send(Input::Command(connected, 0)).unwrap();
        sender
            .send(Input::Command(
                Command::Send {
                    server: "server-1".into(),
                    session: None,
                    text: "Why is nginx down?".into(),
                    expected: shown.expected("server-1"),
                    context: None,
                    attachments: Vec::new(),
                },
                0,
            ))
            .unwrap();
        let Some(Report::Shown { session, .. }) = next(&|r| matches!(r, Report::Shown { .. }))
        else {
            panic!("a new conversation")
        };
        let (connection, _) = scripted.runtime(0);
        let turn = scripted.writes(0, "turn/start")[0]["turn_id"].clone();
        let event = |method: &str, params: serde_json::Value| {
            Input::Event(Event::Inbound(Inbound {
                generation: connection.generation(),
                seq: 0,
                method: method.into(),
                params,
                id: None,
                received: Instant::now(),
            }))
        };
        let call = |n: usize, tool: &str, args: serde_json::Value, timeout_ms: u64| {
            event(
                "peer/tool/call",
                json!({
                    "call_id": format!("call-{n}"), "session_id": session, "turn_id": turn,
                    "tool_call_id": format!("tc-{n}"), "name": tool,
                    "args_digest": arcnix_core::automation::copilot::canonical::args_digest(&args),
                    "args": args, "tools_version": 1,
                    "confirm_required": tool == "arcnix.files.read", "timeout_ms": timeout_ms,
                }),
            )
        };
        let read = |n| {
            call(
                n,
                "arcnix.files.read",
                json!({"path": "/etc/nginx/nginx.conf"}),
                180_000,
            )
        };
        let disks = |n, timeout_ms| call(n, "arcnix.server.disks", json!({}), timeout_ms);
        let results = || scripted.writes(0, "peer/tool/result");
        let kind = |call_id: &str| {
            results()
                .iter()
                .find(|result| result["call_id"] == call_id)
                .map(|result| result["error"]["kind"].clone())
        };
        // 0. Not held: the result wakes the loop, which completes it into a card.
        sender.send(read(0)).unwrap();
        let carded = |r: &Report| {
            matches!(r, Report::Views(views) if views.iter().any(|(id, view)| {
                *id == session && view.cards.iter().any(|card| card.call_id == "call-0")
            }))
        };
        assert!(next(&carded).is_some(), "the card reached the panel");
        let before = gate.entered();
        gate.hold("server-1");

        // 1. Cancelled while held. The read notices its stop only after its connection was cut: one
        // that ended by itself first would leave nothing to cut.
        gate.set_stubborn(true);
        sender.send(read(1)).unwrap();
        until("the read starts", || gate.entered() == before + 1);
        let cancel = json!({"session_id": session, "call_id": "call-1"});
        sender.send(event("peer/tool/cancel", cancel)).unwrap();
        until("its connection is cut", || gate.closed().len() == 1);
        gate.set_stubborn(false);
        until("the read stops", || gate.stopped() == 1);
        gate.set_stubborn(true);

        // 2. Held past its deadline with no input: 12.3 s less 12 s of margins leave 300 ms.
        sender.send(disks(2, 12_300)).unwrap();
        until("the read starts", || gate.entered() == before + 2);
        until("the idle tick answers it", || kind("call-2").is_some());
        assert_eq!(kind("call-2"), Some(json!("timeout")));
        until("its connection is cut", || gate.closed().len() == 2);
        gate.set_stubborn(false);
        until("the read stops", || gate.stopped() == 2);
        assert_eq!(kind("call-1"), None, "a cancelled call is not answered");

        // 3. The turn's call limit while the lane is full and held.
        // Calls 0 to 23 are the turn's 24; call 24 is one too many.
        let most = TURN_MAX_CALLS as usize;
        for n in 3..=most {
            sender.send(disks(n, 180_000)).unwrap();
        }
        let limit = format!("call-{most}");
        until("the limit is answered", || kind(&limit).is_some());
        assert_eq!(kind(&limit), Some(json!("limit_reached")));
        let refused = results()
            .iter()
            .filter(|result| result["error"]["kind"] == "failed")
            .count();
        assert_eq!(refused, most - 3 - 5, "beyond the lane's five");
        until("the next read starts", || gate.entered() == before + 3);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(gate.entered(), before + 3, "one in progress, four waiting");

        // 4. Restart with a read that ignores its stop.
        gate.set_stubborn(true);
        sender.send(Input::Restart(String::new())).unwrap();
        until("restarted", || scripted.starts() == 2);
        let stopped = Identity {
            server: "server-1".into(),
            account: "deploy".into(),
            ssh_generation: Some(1),
            authenticated: Some(saved_identity(&path)),
        };
        until("its connection closes", || {
            gate.closed() == vec![stopped.clone(); 3]
        });
        assert!(gate.open_links().is_empty());
        let answered = results().len();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            results().len(),
            answered,
            "nothing more on the retired runtime"
        );

        // 5. Quit with the read still stuck.
        let quit = Instant::now();
        sender.send(Input::Quit).unwrap();
        thread.join().unwrap();
        assert!(
            quit.elapsed() < Duration::from_secs(2),
            "the loop did not wait for it"
        );
        gate.release("server-1");
    }

    /// Slice 6 review 2: the rest of the loop's work while a server read is held on its reader
    /// thread, through the thread's own loop, with a scripted runtime, fake keys and no server.
    ///
    /// 1. Another conversation's card is allowed and its result sent.
    /// 2. Stop interrupts the other conversation's turn, and only it.
    /// 3. A re-run card expires and is declined; the held read, past its own deadline, is answered
    ///    `timeout` and its connection cut, though its reader ignores the stop.
    /// 4. The 20-minute turn limit interrupts the held read's turn, its reader still stuck.
    ///
    /// No call starts after the clock moves: its deadline, from the real clock, would already be
    /// past in the loop's view.
    #[test]
    fn held_server_reads_leave_consent_expiry_and_stop_working() {
        use arcnix_core::automation::copilot::connection::Inbound;
        use arcnix_core::automation::copilot::testing::{Gate, Scripted, until};
        use arcnix_core::automation::copilot::worker::{RERUN_TTL, TURN_MAX_DURATION};
        use serde_json::json;

        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("apps").join("octos");
        let path = settings_at(root.path(), "http://127.0.0.1:9/v1");
        save_server_as(&path, "deploy");
        let scripted = Scripted::default();
        let gate = Arc::new(Gate::default());
        let (sender, inputs) = mpsc::channel();
        let (reports, received) = mpsc::channel();
        let (loop_sender, starter, tools, settings) = (
            sender.clone(),
            scripted.clone(),
            Arc::clone(&gate),
            path.clone(),
        );
        let thread = std::thread::spawn(move || {
            let layout = Layout::open(&base).unwrap();
            let owner = Owner::acquire(&layout).unwrap().unwrap();
            let supervisor =
                Supervisor::new(owner, settings, Keys, starter, tools).with_any_provider();
            serve(&base, supervisor, &loop_sender, &inputs, &|report| {
                let _ = reports.send(report);
            });
        });
        let next = |want: &dyn Fn(&Report) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                match received.recv_timeout(left) {
                    Ok(report) if want(&report) => return Some(report),
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            None
        };
        let Some(Report::Destination(Some(shown))) =
            next(&|r| matches!(r, Report::Destination(Some(_))))
        else {
            panic!("the scripted runtime started")
        };
        sender
            .send(Input::Command(
                Command::Connected {
                    server: "server-1".into(),
                    generation: Some(1),
                    authenticated: Some(saved_identity(&path)),
                },
                0,
            ))
            .unwrap();
        let mut sessions = Vec::new();
        for text in ["Why is nginx down?", "And the disks?"] {
            sender
                .send(Input::Command(
                    Command::Send {
                        server: "server-1".into(),
                        session: None,
                        text: text.into(),
                        expected: shown.expected("server-1"),
                        context: None,
                        attachments: Vec::new(),
                    },
                    0,
                ))
                .unwrap();
            let Some(Report::Shown { session, .. }) = next(&|r| matches!(r, Report::Shown { .. }))
            else {
                panic!("a new conversation")
            };
            sessions.push(session);
        }
        let (a, b) = (sessions[0].clone(), sessions[1].clone());
        let (connection, _) = scripted.runtime(0);
        let turn_of = |session: &str| {
            scripted
                .writes(0, "turn/start")
                .into_iter()
                .find(|start| start["session_id"] == session)
                .map(|start| start["turn_id"].clone())
                .expect("its turn")
        };
        let (turn_a, turn_b) = (turn_of(&a), turn_of(&b));
        let event = |method: &str, params: serde_json::Value| {
            Input::Event(Event::Inbound(Inbound {
                generation: connection.generation(),
                seq: 0,
                method: method.into(),
                params,
                id: None,
                received: Instant::now(),
            }))
        };
        let args = json!({"path": "/etc/nginx/nginx.conf"});
        let read = |id: &str, session: &str, turn: &serde_json::Value| {
            event(
                "peer/tool/call",
                json!({
                    "call_id": id, "session_id": session, "turn_id": turn,
                    "tool_call_id": format!("tc-{id}"), "name": "arcnix.files.read",
                    "args_digest": arcnix_core::automation::copilot::canonical::args_digest(&args),
                    "args": args, "tools_version": 1, "confirm_required": true,
                    "timeout_ms": 180_000,
                }),
            )
        };
        let results = || scripted.writes(0, "peer/tool/result");
        let result = |call_id: &str| {
            results()
                .into_iter()
                .find(|result| result["call_id"] == call_id)
        };
        let responded = |approval_id: &str| {
            scripted
                .writes(0, "approval/respond")
                .into_iter()
                .find(|respond| respond["approval_id"] == approval_id)
                .map(|respond| respond["decision"].clone())
        };
        let interrupted = |turn: &serde_json::Value| {
            scripted
                .writes(0, "turn/interrupt")
                .iter()
                .any(|interrupt| interrupt["turn_id"] == *turn)
        };

        // B's card, before anything is held; A's re-run card.
        sender.send(read("b-0", &b, &turn_b)).unwrap();
        let carded = |r: &Report| {
            matches!(r, Report::Views(views) if views.iter().any(|(id, view)| {
                *id == b && view.cards.iter().any(|card| card.call_id == "b-0")
            }))
        };
        assert!(next(&carded).is_some(), "B's card reached the panel");
        let approval = json!({
            "session_id": a, "approval_id": "ap-1", "turn_id": turn_a,
            "tool_name": "arcnix_files_read", "title": "Run again?", "body": "",
            "typed_details": {"kind": "host_tool", "host_tool": {
                "app": "arcnix", "tool": "arcnix.files.read", "args": args, "risk": "read",
                "outward": true, "calling_kind": "system", "calling_session_id": a,
                "tool_call_id": "tc-earlier", "outcome_unknown_before": true,
            }},
        });
        sender.send(event("approval/requested", approval)).unwrap();
        let rerun_card = |r: &Report| {
            matches!(r, Report::Views(views) if views.iter().any(|(id, view)| {
                *id == a && view.reruns.iter().any(|rerun| rerun.approval_id == "ap-1")
            }))
        };
        assert!(
            next(&rerun_card).is_some(),
            "A's re-run card reached the panel"
        );

        // A read of A held on its reader thread.
        let before = gate.entered();
        gate.hold("server-1");
        sender.send(read("a-1", &a, &turn_a)).unwrap();
        until("A's read starts", || gate.entered() == before + 1);

        // 1. B's card is allowed and its result sent.
        sender
            .send(Input::Command(
                Command::Decide {
                    call_id: "b-0".into(),
                    allow: true,
                },
                0,
            ))
            .unwrap();
        until("B's result is sent", || result("b-0").is_some());
        assert!(
            result("b-0").unwrap().get("data").is_some(),
            "sent, not refused"
        );
        assert_eq!(gate.stopped(), 0, "A's read still held");

        // 2. Stop B while A's read holds; from here on that read ignores its stop.
        sender
            .send(Input::Command(Command::Stop { session: b.clone() }, 0))
            .unwrap();
        until("B's turn is interrupted", || interrupted(&turn_b));
        assert!(!interrupted(&turn_a), "only B's");
        gate.set_stubborn(true);

        // 3. The re-run card's time runs out: declined, and the held read, past its own deadline,
        //    answered and its connection cut, though its reader is still stuck.
        sender.send(Input::Advance(RERUN_TTL)).unwrap();
        until("the re-run card is declined", || {
            responded("ap-1").is_some()
        });
        assert_eq!(responded("ap-1"), Some(json!("deny")));
        until("A's read is answered", || result("a-1").is_some());
        assert_eq!(result("a-1").unwrap()["error"]["kind"], "timeout");
        until("its connection is cut", || !gate.closed().is_empty());
        assert_eq!(gate.stopped(), 0, "the reader is still stuck");

        // 4. A's turn reaches 20 minutes with that reader still stuck.
        sender.send(Input::Advance(TURN_MAX_DURATION)).unwrap();
        until("A's turn is interrupted", || interrupted(&turn_a));
        assert_eq!(gate.stopped(), 0);

        sender.send(Input::Quit).unwrap();
        thread.join().unwrap();
        gate.release("server-1");
    }

    /// Slice 5 review 5, with the pinned runtime from `ARCNIX_TEST_OCTOS_PACKAGE`, fake keys and
    /// two loopback providers, through the thread's own loop and command channel.
    ///
    /// 1. The loop is held at its first Views report under A while a first message is queued and
    ///    endpoint B is saved. Released, it returns the text as refused, and neither provider
    ///    receives a completion. Sent again for the destination now shown, it reaches B only.
    /// 2. A username change saved with no input after it reaches the panel as a read-only view.
    #[test]
    #[ignore = "requires ARCNIX_TEST_OCTOS_PACKAGE, the pinned Octos package"]
    fn the_thread_binds_messages_and_reports_idle_changes() {
        use std::sync::Mutex;

        use arcnix_core::automation::copilot::settings::{Expected, current, save_settings};
        use arcnix_core::automation::copilot::worker::Item;
        use arcnix_core::software::octos;

        let Some(package) = std::env::var_os("ARCNIX_TEST_OCTOS_PACKAGE") else {
            panic!("set ARCNIX_TEST_OCTOS_PACKAGE");
        };
        let (a, b) = (Provider::start(), Provider::start());
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("apps").join("octos");
        #[cfg(all(windows, target_arch = "x86_64"))]
        assert!(runtime::validated_platform());
        let component = component(&base, Some(Path::new(&package)))
            .unwrap()
            .unwrap();
        assert_eq!(octos::installed(&base).as_ref(), Some(&component));
        let path = settings_at(root.path(), &a.url);
        let save_server = |username: &str| save_server_as(&path, username);
        save_server("deploy");

        let package = Package::new(component.executable().to_path_buf(), "thread-test");
        let settings = path.clone();
        let (sender, inputs) = mpsc::channel();
        let (reports, received) = mpsc::channel();
        // The consumer is held at the first Views report until the test releases it.
        let (release, held) = mpsc::channel::<()>();
        let held = Mutex::new(Some(held));
        let loop_sender = sender.clone();
        let thread = std::thread::spawn(move || {
            let layout = Layout::open(&base).unwrap();
            let owner = Owner::acquire(&layout).unwrap().unwrap();
            let tools = Arc::new(NoServerReads);
            let supervisor =
                Supervisor::new(owner, settings, Keys, package, tools).with_any_provider();
            serve(&base, supervisor, &loop_sender, &inputs, &|report| {
                let first_views = matches!(report, Report::Views(_));
                let _ = reports.send(report);
                if first_views && let Some(held) = held.lock().unwrap().take() {
                    let _ = held.recv();
                }
            });
        });
        let next = |want: &dyn Fn(&Report) -> bool, within: Duration| {
            let deadline = Instant::now() + within;
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                match received.recv_timeout(left) {
                    Ok(report) if want(&report) => return Some(report),
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            None
        };
        let destination = |report: &Report| matches!(report, Report::Destination(Some(_)));
        let Some(Report::Destination(Some(shown))) = next(&destination, Duration::from_secs(30))
        else {
            panic!("the runtime started under A")
        };
        assert!(next(&|r| matches!(r, Report::Views(_)), Duration::from_secs(5)).is_some());

        // Held: queue a first message, then save B.
        let marker = format!("queued-{}", std::process::id());
        let send = |expected| {
            Input::Command(
                Command::Send {
                    server: "server-1".into(),
                    session: None,
                    text: format!("Is {marker} up?"),
                    expected,
                    context: None,
                    attachments: Vec::new(),
                },
                0,
            )
        };
        sender.send(send(shown.expected("server-1"))).unwrap();
        save_settings(&path, &Expected::of(&current(&path).unwrap()), |ai| {
            ai.endpoint = b.url.clone();
        })
        .unwrap();
        release.send(()).unwrap();

        let refused = next(
            &|r| matches!(r, Report::Refused { text: Some(text), .. } if text.contains(&marker)),
            Duration::from_secs(30),
        );
        assert!(refused.is_some(), "the queued text came back");
        let Some(Report::Destination(Some(now))) = next(&destination, Duration::from_secs(30))
        else {
            panic!("the runtime restarted under B")
        };
        assert_ne!(now.recipient, shown.recipient);
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!((a.completions(), b.completions()), (0, 0));

        sender.send(send(now.expected("server-1"))).unwrap();
        let Some(Report::Shown { session, .. }) = next(
            &|r| matches!(r, Report::Shown { .. }),
            Duration::from_secs(30),
        ) else {
            panic!("the fresh message was sent")
        };
        let done = |r: &Report| {
            matches!(r, Report::Views(views) if views.iter().any(|(id, view)| {
                *id == session && !view.running && view.items.iter().any(|item| {
                    matches!(item, Item::Reply { done: true, .. })
                })
            }))
        };
        assert!(
            next(&done, Duration::from_secs(30)).is_some(),
            "the turn finished"
        );
        assert_eq!((a.completions(), b.completions()), (0, 1));
        assert!(b.carried(&marker));

        // Idle: a username change with no input after it.
        save_server("root");
        let read_only = |r: &Report| {
            matches!(r, Report::Views(views) if views.iter().any(|(id, view)| {
                *id == session && view.read_only.is_some()
            }))
        };
        assert!(
            next(&read_only, Duration::from_secs(3)).is_some(),
            "the identity change reached the panel without an input"
        );
        sender.send(Input::Quit).unwrap();
        thread.join().unwrap();
    }

    /// An OpenAI-compatible provider on loopback: the model list, and one streamed reply to each
    /// completion. It counts completions and keeps their bodies.
    struct Provider {
        url: String,
        bodies: Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl Provider {
        fn start() -> Self {
            use std::io::{BufRead, BufReader, Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/v1", listener.local_addr().unwrap());
            let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
            let kept = Arc::clone(&bodies);
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line);
                    let mut length = 0;
                    loop {
                        let mut header = String::new();
                        let _ = reader.read_line(&mut header);
                        if header.trim().is_empty() {
                            break;
                        }
                        if let Some((name, value)) = header.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            length = value.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = vec![0; length];
                    let _ = reader.read_exact(&mut body);
                    let reply = if line.starts_with("POST") {
                        kept.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body).into_owned());
                        let chunk = serde_json::json!({"id": "s", "object": "chat.completion.chunk",
                            "model": "mock-model", "choices": [{"index": 0,
                            "delta": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]});
                        format!(
                            "HTTP/1.0 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {chunk}\n\ndata: [DONE]\n\n"
                        )
                    } else {
                        let list = serde_json::json!({"object": "list",
                            "data": [{"id": "mock-model", "object": "model"}]})
                        .to_string();
                        format!(
                            "HTTP/1.0 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{list}",
                            list.len()
                        )
                    };
                    let _ = stream.write_all(reply.as_bytes());
                }
            });
            Self { url, bodies }
        }
        fn completions(&self) -> usize {
            self.bodies.lock().unwrap().len()
        }
        fn carried(&self, marker: &str) -> bool {
            self.bodies
                .lock()
                .unwrap()
                .iter()
                .any(|body| body.contains(marker))
        }
    }

    /// A missing runtime leaves the copilot stopped, not starting, so a download can start it.
    #[test]
    fn a_missing_runtime_stops_so_a_download_can_start_it() {
        let mut state = state_with_b_parked();
        state.copilot.phase = Phase::Starting;
        apply(&mut state, Report::Installed(false));
        assert!(!state.copilot.installed);
        assert_eq!(state.copilot.phase, Phase::Stopped);
        state.copilot.phase = Phase::Starting;
        apply(&mut state, Report::Installed(true));
        assert!(state.copilot.installed);
        assert_eq!(state.copilot.phase, Phase::Starting);
    }

    /// A package with this build's manifest, for the download tests.
    fn runtime_package(folder: &Path) -> PathBuf {
        use std::io::Write;

        let path = folder.join("octos.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let manifest = serde_json::json!({"version": octos::VERSION, "commit": octos::COMMIT,
            "build": octos::BUILD, "platform": octos::platform().unwrap(), "octos": "bin/octos"});
        for (name, content, mode) in [
            ("component.json", manifest.to_string(), 0o644),
            ("LICENSE", "Apache License".into(), 0o644),
            ("bin/octos", "#!/bin/sh\n".into(), 0o755),
        ] {
            zip.start_file(
                name,
                zip::write::SimpleFileOptions::default().unix_permissions(mode),
            )
            .unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        path
    }

    fn download(base: &Path, origin: Option<Origin>, cancelled: bool) -> Vec<DownloadEvent> {
        let events = std::cell::RefCell::new(Vec::new());
        download_runtime(base, origin, &AtomicBool::new(cancelled), |event| {
            events.borrow_mut().push(event)
        });
        events.into_inner()
    }

    /// The Download row installs the package through the pinned installer, which the thread then
    /// finds; a cancelled or unavailable download installs nothing and says why.
    #[test]
    fn the_download_installs_the_runtime_the_thread_then_finds() {
        let folder = tempfile::tempdir().unwrap();
        let package = runtime_package(folder.path());
        let base = folder.path().join("octos");

        let cancelled = download(&base, Some(Origin::Local(package.clone())), true);
        assert_eq!(
            cancelled,
            [DownloadEvent::Finished(Err("Download cancelled".into()))]
        );
        assert!(octos::installed(&base).is_none());

        let unavailable = download(&base, None, false);
        assert_eq!(
            unavailable,
            [DownloadEvent::Finished(Err(
                "The copilot runtime is not available for this system yet".into()
            ))]
        );
        assert!(octos::installed(&base).is_none());

        let installed = download(&base, Some(Origin::Local(package)), false);
        assert_eq!(installed, [DownloadEvent::Finished(Ok(()))]);
        let component = octos::installed(&base).unwrap();
        assert!(component.executable().ends_with("bin/octos"));
        assert!(component.executable().starts_with(base.join("runtime")));
    }

    /// Before a download, the row names the size, a local package, or that there is none; each
    /// is translated.
    #[test]
    fn the_download_row_names_the_size_and_translates() {
        use arcnix_core::config::model::Language::SimplifiedChinese;

        let sized = copilot_panel::download_text(Some(52_605_823));
        assert_eq!(
            sized,
            "Download the copilot runtime (53 MB). It is verified before it is installed."
        );
        for (text, chinese) in [
            (sized, "下载 Copilot 运行时（53 MB），安装前会先校验。"),
            (
                copilot_panel::download_text(Some(0)),
                "从本地软件包安装 Copilot 运行时。",
            ),
            (
                copilot_panel::download_text(None),
                "此系统暂不提供 Copilot 运行时。",
            ),
            (
                "Downloading the copilot runtime… 42%".into(),
                "正在下载 Copilot 运行时… 42%",
            ),
        ] {
            assert_eq!(
                crate::shared::i18n::translate_for(&text, SimplifiedChinese),
                chinese
            );
        }
    }
}
