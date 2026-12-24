//! The copilot's reads of the desktop itself (design decision D6): `arcnix.context.get` and
//! `arcnix.terminal.read`, answered on the UI thread, which owns that state.
//!
//! A reader thread hands the read to the UI as an [`Ask`] and waits for the answer for as long as
//! the read is wanted; the UI never waits for the copilot. Before it answers, the UI checks that
//! the read's server is still connected as the read was bound: the same epoch (the SSH
//! generation), the same SSH account, and the identity the connection authenticated equal to the
//! one saved for the server now. A terminal read must also name one of that server's tabs.
//!
//! A terminal read takes the tab's text from its xterm in `terminal.js`, which keeps each tab's
//! buffer once the tab was shown, even while its window is hidden. The UI puts the request in a
//! hidden element (`.terminal-capture`); `terminal.js` answers in another
//! (`.terminal-capture-reply`) with the newest lines and up to 200 lines or 16 KiB before them,
//! which are the context the lines are redacted with. The UI checks the read's binding and the
//! tab again before it passes the answer on. A tab never shown has no buffer, and a tab with
//! output still waiting to be shown would answer without it: both are refused, and the person is
//! asked to show the tab. Only one capture is asked at a time: a newer one replaces it, and the
//! older read fails.
//!
//! A read the copilot stops waiting for (cancelled, answered or out of time) is abandoned: the UI
//! answers nothing for it and asks `terminal.js` for nothing, the capture it was waiting for is
//! dropped, and the request is taken back from `terminal.js`. At most [`QUEUE`] asks wait for the
//! UI; past that, reads are refused.
//!
//! The context holds structured fields only (design: Context sent with each message): the
//! server's system, the focused window's kind, and the server's terminal tabs; and, while the
//! server's Send names and paths automatically is on, its display name, the SSH account and,
//! while a Files window has the focus, its folder. With the switch off, the server is "this
//! server", an account other than `root` is `user-1`, and no path or tab name is sent.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::time::Duration;

use arcnix_core::automation::copilot::args::Args;
use arcnix_core::automation::copilot::executor::{Fetch, Identity};
use arcnix_core::automation::copilot::redaction::{CONTEXT_AFTER, CONTEXT_BEFORE};
use arcnix_core::automation::copilot::servers;
use arcnix_core::connection::host::HostOs;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::*;

/// A read the UI answers.
pub(crate) struct Ask {
    identity: Identity,
    args: Args,
    reply: mpsc::Sender<Result<Value, String>>,
    /// Set once its reader stopped waiting.
    abandoned: Arc<AtomicBool>,
}

impl Ask {
    fn abandoned(&self) -> bool {
        self.abandoned.load(Ordering::Acquire)
    }
}

/// What reaches the UI from the reader threads.
pub(crate) enum Message {
    Ask(Ask),
    /// A reader stopped waiting: a capture asked for it is obsolete.
    Abandoned,
}

/// The most messages waiting for the UI.
const QUEUE: usize = 16;

/// The way from the copilot's reader threads to the UI.
pub(crate) struct Desktop {
    asks: async_channel::Sender<Message>,
    receiver: async_channel::Receiver<Message>,
    /// Each connected server's tabs, as the UI last reported them, for admission. The UI checks
    /// the tab again when it answers.
    tabs: Mutex<HashMap<String, (u64, Vec<String>)>>,
    /// The terminal read waiting for `terminal.js`.
    pending: Mutex<Option<Pending>>,
    next: AtomicU64,
}

/// What `terminal.js` is asked to read: the newest `lines` of tab `tab` in the workspace of
/// `epoch`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Capture {
    request: u64,
    epoch: u64,
    tab: u64,
    lines: u64,
}

struct Pending {
    request: u64,
    identity: Identity,
    tab: String,
    reply: mpsc::Sender<Result<Value, String>>,
    abandoned: Arc<AtomicBool>,
}

/// `terminal.js`'s answer.
#[derive(Debug, Deserialize)]
struct Captured {
    request: u64,
    /// The tab has no xterm: it was never shown.
    #[serde(default)]
    missing: bool,
    #[serde(default)]
    lines: Vec<String>,
    /// The lines before them, nearest last; absent when unknown.
    before: Option<Vec<String>>,
}

/// The longest answer taken from `terminal.js`.
const REPLY_MAX: usize = 400_000;

pub(crate) fn desktop() -> &'static Desktop {
    static DESKTOP: OnceLock<Desktop> = OnceLock::new();
    DESKTOP.get_or_init(Desktop::new)
}

/// How often a waiting reader looks at its cancel flag.
const POLL: Duration = Duration::from_millis(50);

impl Desktop {
    fn new() -> Self {
        let (asks, receiver) = async_channel::bounded(QUEUE);
        Self {
            asks,
            receiver,
            tabs: Mutex::new(HashMap::new()),
            pending: Mutex::new(None),
            next: AtomicU64::new(1),
        }
    }

    /// Asks the UI, and waits for its answer while the read is wanted. However it returns, the
    /// ask is abandoned then, so the UI does nothing more for it.
    pub(crate) fn ask(&self, read: &Fetch<'_>) -> Result<Value, String> {
        if read.cancel.load(Ordering::Acquire) {
            return Err("The read is no longer wanted.".into());
        }
        let (reply, answer) = mpsc::channel();
        let abandoned = Arc::new(AtomicBool::new(false));
        let ask = Ask {
            identity: read.identity.clone(),
            args: read.args.clone(),
            reply,
            abandoned: Arc::clone(&abandoned),
        };
        let _abandon = Abandon {
            desktop: self,
            abandoned,
        };
        self.asks.try_send(Message::Ask(ask)).map_err(|error| {
            if error.is_full() {
                "The desktop is busy: ask again shortly.".to_owned()
            } else {
                "The desktop is not running.".to_owned()
            }
        })?;
        loop {
            if read.cancel.load(Ordering::Acquire) {
                return Err("The read is no longer wanted.".into());
            }
            match answer.recv_timeout(POLL) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("The desktop did not answer.".into());
                }
            }
        }
    }

    /// The tabs of `identity`'s server, if the UI last saw it connected at that generation.
    pub(crate) fn terminal_tabs(&self, identity: &Identity) -> Vec<String> {
        let tabs = self.tabs.lock().unwrap_or_else(PoisonError::into_inner);
        match (tabs.get(&identity.server), identity.ssh_generation) {
            (Some((epoch, tabs)), Some(generation)) if *epoch == generation => tabs.clone(),
            _ => Vec::new(),
        }
    }

    /// Waits for `terminal.js` to capture for `ask`, a terminal read of `tab`, under a new
    /// request number. A capture still waiting is dropped, and its reader fails. `None` if the
    /// ask was abandoned meanwhile: nothing waits for it then.
    fn begin_capture(&self, ask: Ask, tab: String) -> Option<u64> {
        let request = self.next.fetch_add(1, Ordering::Relaxed);
        let abandoned = Arc::clone(&ask.abandoned);
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = Some(Pending {
            request,
            identity: ask.identity,
            tab,
            reply: ask.reply,
            abandoned: Arc::clone(&abandoned),
        });
        // Its reader marks it before it drops what waits for it, so one of the two sees the other.
        if abandoned.load(Ordering::Acquire) {
            self.take_capture(request);
            return None;
        }
        Some(request)
    }

    /// The request of the capture waiting, if any.
    fn waiting(&self) -> Option<u64> {
        let pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending.as_ref().map(|pending| pending.request)
    }

    /// Drops the capture waiting for an ask now abandoned.
    fn drop_abandoned(&self, abandoned: &Arc<AtomicBool>) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(&pending.abandoned, abandoned))
        {
            *pending = None;
        }
    }

    /// The capture waiting under `request`, if it is still the one waiting.
    fn take_capture(&self, request: u64) -> Option<Pending> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        match pending.as_ref() {
            Some(waiting) if waiting.request == request => pending.take(),
            _ => None,
        }
    }

    fn set_tabs(&self, now: HashMap<String, (u64, Vec<String>)>) {
        *self.tabs.lock().unwrap_or_else(PoisonError::into_inner) = now;
    }
}

/// Abandons an ask when its reader stops waiting, whatever the reason.
struct Abandon<'a> {
    desktop: &'a Desktop,
    abandoned: Arc<AtomicBool>,
}

impl Drop for Abandon<'_> {
    fn drop(&mut self) {
        self.abandoned.store(true, Ordering::Release);
        self.desktop.drop_abandoned(&self.abandoned);
        // So the UI takes the request back from terminal.js; if the queue is full, the UI looks at
        // the next message anyway.
        let _ = self.desktop.asks.try_send(Message::Abandoned);
    }
}

/// The session fields of one server, selected or parked.
struct Live<'a> {
    connected: bool,
    epoch: u64,
    authenticated: Option<&'a servers::Identity>,
    terminal: &'a crate::terminal::TerminalState,
    remote_path: &'a str,
    remote_ready: bool,
    page: WorkspacePage,
    platform: Option<HostOs>,
}

fn live<'a>(s: &'a State, server: &str) -> Option<Live<'a>> {
    if s.selected.as_deref() == Some(server) {
        return Some(Live {
            connected: s.connected,
            epoch: s.epoch,
            authenticated: s.authenticated.as_ref(),
            terminal: &s.terminal,
            remote_path: &s.remote_path,
            remote_ready: s.remote_ready,
            page: s.workspace_page,
            platform: s.metrics.remote_platform,
        });
    }
    let parked = s.parked.get(&Some(server.to_owned()))?;
    Some(Live {
        connected: parked.connected,
        epoch: parked.epoch,
        authenticated: parked.authenticated.as_ref(),
        terminal: &parked.terminal,
        remote_path: &parked.remote_path,
        remote_ready: parked.remote_ready,
        page: parked.workspace_page,
        platform: parked.metrics.remote_platform,
    })
}

/// The server's saved permission, if it is still connected as `identity` was bound (see
/// [`holding`]): what a task proposal is checked against again (M2a).
pub(crate) fn held_permission(s: &State, identity: &Identity) -> Option<servers::Permission> {
    holding(s, identity)
        .ok()
        .map(|(_, _, permission)| permission)
}

/// The server's session, if it is still connected as `identity` was bound; otherwise why not.
fn holding<'a>(
    s: &'a State,
    identity: &Identity,
) -> Result<
    (
        Live<'a>,
        &'a arcnix_core::config::model::ServerProfile,
        servers::Permission,
    ),
    String,
> {
    const MOVED: &str = "The server is no longer connected as this conversation's account.";
    let live = live(s, &identity.server).ok_or(MOVED)?;
    let profile = s
        .config
        .available_servers()
        .find(|profile| profile.id == identity.server)
        .ok_or(MOVED)?;
    let saved = servers::identity(&s.config, profile).ok_or(MOVED)?;
    let held = live.connected
        && Some(live.epoch) == identity.ssh_generation
        && profile.username == identity.account
        && live.authenticated == Some(&saved)
        && identity.authenticated.as_ref() == Some(&saved);
    if !held {
        return Err(MOVED.into());
    }
    let permission = servers::permission(profile, &saved);
    Ok((live, profile, permission))
}

fn tabs(live: &Live<'_>) -> Vec<String> {
    live.terminal
        .tab_ids()
        .into_iter()
        .map(|id| id.to_string())
        .collect()
}

/// The focused window's kind, in words that hold no name or path.
fn window(page: WorkspacePage) -> &'static str {
    match page {
        WorkspacePage::Desktop => "desktop",
        WorkspacePage::TransferFiles => "transfers",
        WorkspacePage::AppCenter => "app center",
        WorkspacePage::Monitor => "monitor",
        WorkspacePage::Terminal => "terminal",
        WorkspacePage::Files(_) => "files",
        WorkspacePage::Detached(..) => "app",
        WorkspacePage::Docker => "docker",
        WorkspacePage::Editor | WorkspacePage::Code => "editor",
        WorkspacePage::Player | WorkspacePage::ImageViewer | WorkspacePage::PdfReader => "viewer",
        WorkspacePage::Office => "office",
        WorkspacePage::Browser => "browser",
        WorkspacePage::Settings => "settings",
        WorkspacePage::PgAdmin => "pgadmin",
        WorkspacePage::Nginx => "nginx",
        WorkspacePage::Redis => "redis",
        WorkspacePage::Fail2ban => "fail2ban",
        WorkspacePage::Caddy => "caddy",
        WorkspacePage::Firewall => "firewall",
        WorkspacePage::Schedule => "schedule",
        WorkspacePage::PortForwarding => "port forwarding",
    }
}

/// `arcnix.context.get` for a server held as `identity`.
fn context(s: &State, identity: &Identity) -> Result<Value, String> {
    let (live, profile, permission) = holding(s, identity)?;
    let mut context = serde_json::Map::new();
    if permission.send_names {
        let name = if profile.name.is_empty() {
            &profile.host
        } else {
            &profile.name
        };
        context.insert("server".into(), name.clone().into());
        context.insert("account".into(), profile.username.clone().into());
    } else {
        context.insert("server".into(), "this server".into());
        let account = if profile.username == "root" {
            "root"
        } else {
            "user-1"
        };
        context.insert("account".into(), account.into());
    }
    let system = match live.platform {
        Some(HostOs::Linux) => Some("Linux"),
        Some(HostOs::MacOs) => Some("macOS"),
        Some(HostOs::Windows) => Some("Windows"),
        Some(HostOs::Unknown) | None => None,
    };
    if let Some(system) = system {
        context.insert("system".into(), system.into());
    }
    context.insert("window".into(), window(live.page).into());
    // The folder of the Files window, only while that window has the focus.
    if permission.send_names
        && matches!(live.page, WorkspacePage::Files(_))
        && live.remote_ready
        && live.remote_path.starts_with('/')
    {
        context.insert("folder".into(), live.remote_path.into());
    }
    context.insert("terminal_tabs".into(), json!(tabs(&live)));
    Ok(Value::Object(context))
}

/// The context block for a message to the conversation of `identity` (design: Context sent
/// with each message; F1): the server's system, the focused window's kind and the service
/// selected in it, and, while Send names and paths automatically is on, the server's display
/// name, the SSH account and the focused folder or file. `None` while `server` is not connected
/// with the `authenticated` identity the panel shows. The worker bounds and redacts it again
/// before it is sent.
pub(crate) fn message_context(
    s: &State,
    server: &str,
    authenticated: &servers::Identity,
) -> Option<MessageContext> {
    let profile = s
        .config
        .available_servers()
        .find(|profile| profile.id == server)?;
    let identity = Identity {
        server: server.to_owned(),
        account: profile.username.clone(),
        ssh_generation: live(s, server).map(|live| live.epoch),
        authenticated: Some(authenticated.clone()),
    };
    let (live, profile, permission) = holding(s, &identity).ok()?;
    let system = match live.platform {
        Some(HostOs::Linux) => Some("Linux"),
        Some(HostOs::MacOs) => Some("macOS"),
        Some(HostOs::Windows) => Some("Windows"),
        Some(HostOs::Unknown) | None => None,
    };
    let service = (matches!(live.page, WorkspacePage::Monitor)
        && s.metrics.section == crate::monitoring::monitor_ui::Section::Services)
        .then(|| s.operations.selected_service().map(str::to_owned))
        .flatten();
    let mut context = MessageContext {
        system: system.map(str::to_owned),
        window: Some(window(live.page).to_owned()),
        service,
        ..MessageContext::default()
    };
    if permission.send_names {
        let name = if profile.name.is_empty() {
            &profile.host
        } else {
            &profile.name
        };
        context.server = Some(name.clone());
        context.account = Some(profile.username.clone());
        context.path = match live.page {
            WorkspacePage::Files(_) if live.remote_ready && live.remote_path.starts_with('/') => {
                Some(live.remote_path.to_owned())
            }
            WorkspacePage::Editor => s
                .remote_editor
                .as_ref()
                .map(|editor| editor.file())
                .filter(|(path, epoch)| *epoch == live.epoch && path.starts_with('/'))
                .map(|(path, _)| path.to_owned()),
            _ => None,
        };
    }
    Some(context)
}

pub(crate) use arcnix_core::automation::copilot::context_block::Context as MessageContext;

/// What the UI does with an ask.
#[derive(Debug, PartialEq)]
enum Answer {
    Now(Result<Value, String>),
    /// Ask `terminal.js` to read this tab of the server's workspace.
    Capture {
        epoch: u64,
        tab: u64,
        lines: u64,
    },
}

/// A tab of the server held as `identity`: its epoch and number.
fn tab_of(s: &State, identity: &Identity, tab: &str) -> Result<(u64, u64), String> {
    let (live, ..) = holding(s, identity)?;
    let number = tab
        .parse::<u64>()
        .ok()
        .filter(|_| tabs(&live).iter().any(|id| id == tab))
        .ok_or("This tab is not one of this server's terminal tabs.")?;
    if !live.terminal.tab_output_shown(number) {
        return Err(
            "This tab has output Arcnix has not shown yet: show the tab, then ask again.".into(),
        );
    }
    Ok((live.epoch, number))
}

/// The answer to an ask, now. An abandoned ask gets none, and asks `terminal.js` for nothing.
fn answer(s: &State, ask: &Ask) -> Answer {
    if ask.abandoned() {
        return Answer::Now(Err("The read is no longer wanted.".into()));
    }
    match &ask.args {
        Args::Context => Answer::Now(context(s, &ask.identity)),
        Args::Terminal { tab, lines } => match tab_of(s, &ask.identity, tab) {
            Ok((epoch, tab)) => Answer::Capture {
                epoch,
                tab,
                lines: *lines,
            },
            Err(error) => Answer::Now(Err(error)),
        },
        _ => Answer::Now(Err("This tool does not read the desktop.".into())),
    }
}

/// `terminal.js`'s answer to `pending`, checked again: the read's server must still be held as
/// it was bound, and the tab still its own with nothing left unshown.
fn captured(s: &State, pending: &Pending, captured: Captured) -> Result<Value, String> {
    tab_of(s, &pending.identity, &pending.tab)?;
    if captured.missing {
        return Err(
            "This tab has not been shown in this window yet: show it, then ask again.".into(),
        );
    }
    let mut result = json!({
        "tab": pending.tab,
        "lines": captured.lines,
        // The newest line is the end of the tab's text for now.
        CONTEXT_AFTER: [],
    });
    if let Some(before) = captured.before {
        result[CONTEXT_BEFORE] = json!(before);
    }
    Ok(result)
}

/// The tabs of each connected server, for admission.
fn connected_tabs(s: &State) -> HashMap<String, (u64, Vec<String>)> {
    let mut servers: Vec<String> = s.parked.keys().flatten().cloned().collect();
    servers.extend(s.selected.clone());
    servers
        .into_iter()
        .filter_map(|server| {
            let live = live(s, &server)?;
            live.connected
                .then(|| (server.clone(), (live.epoch, tabs(&live))))
        })
        .collect()
}

/// The hidden element holding the capture `terminal.js` is asked for.
pub(crate) fn capture_request(state: Cage<State>) -> impl Widget {
    text()
        .class("terminal-capture hidden")
        .content(state.map(|s| {
            s.terminal_capture
                .as_ref()
                .and_then(|capture| serde_json::to_string(capture).ok())
                .unwrap_or_default()
        }))
}

/// The hidden input `terminal.js` answers a capture in.
pub(crate) fn capture_reply(ui: Ui) -> impl Widget {
    input()
        .class("terminal-capture-reply hidden")
        .value("")
        .on(value_changed, move |event| {
            if let Event::ValueChanged { value, .. } = event
                && value.len() <= REPLY_MAX
            {
                ui.terminal_captured(&value);
            }
        })
}

impl Ui {
    /// Answers the desktop reads the copilot asks for, until the app goes away. Only the preview
    /// starts it.
    pub(crate) fn serve_desktop_reads(&self) {
        let ui = self.clone();
        let receiver = desktop().receiver.clone();
        let _ = self.scope.spawn(async move {
            while let Ok(message) = receiver.recv().await {
                ui.take_back_obsolete_capture();
                if let Message::Ask(ask) = message {
                    ui.answer_desktop_read(ask);
                }
            }
        });
    }

    /// Takes back from `terminal.js` a capture nobody waits for any more.
    fn take_back_obsolete_capture(&self) {
        let waiting = desktop().waiting();
        let obsolete = self.state.with(|s| {
            s.terminal_capture
                .as_ref()
                .is_some_and(|capture| Some(capture.request) != waiting)
        });
        if obsolete {
            self.state.revise(|s| s.terminal_capture = None);
        }
    }

    fn answer_desktop_read(&self, ask: Ask) {
        match self.state.with(|s| answer(s, &ask)) {
            Answer::Now(result) => {
                let _ = ask.reply.send(result);
            }
            Answer::Capture { epoch, tab, lines } => {
                let Args::Terminal { tab: name, .. } = ask.args.clone() else {
                    return;
                };
                let Some(request) = desktop().begin_capture(ask, name) else {
                    return;
                };
                self.state.revise(|s| {
                    s.terminal_capture = Some(Capture {
                        request,
                        epoch,
                        tab,
                        lines,
                    });
                });
            }
        }
    }

    /// `terminal.js` answered a capture.
    fn terminal_captured(&self, value: &str) {
        let Ok(answer) = serde_json::from_str::<Captured>(value) else {
            return;
        };
        let pending = desktop().take_capture(answer.request);
        self.state.revise(|s| {
            if s.terminal_capture
                .as_ref()
                .is_some_and(|capture| capture.request == answer.request)
            {
                s.terminal_capture = None;
            }
        });
        if let Some(pending) = pending {
            let result = self.state.with(|s| captured(s, &pending, answer));
            let _ = pending.reply.send(result);
        }
    }

    /// Tells the copilot's admission which tabs each connected server has now.
    pub(crate) fn sync_copilot_tabs(&self) {
        desktop().set_tabs(self.state.with(connected_tabs));
    }
}

/// The UI's side of desktop reads for the full-app smoke test, through the functions the UI uses:
/// [`Ui::answer_desktop_read`] and [`Ui::terminal_captured`] without the state they keep for
/// `terminal.js`, whose reply the test gives.
#[cfg(all(test, feature = "copilot-preview"))]
pub(crate) mod smoke {
    use super::*;

    /// Tells admission which tabs each connected server in `state` has, as
    /// [`Ui::sync_copilot_tabs`] does.
    pub(crate) fn set_tabs(state: &State) {
        desktop().set_tabs(connected_tabs(state));
    }

    /// Answers the next ask waiting, if one comes within `within`. A terminal read is answered with
    /// what `terminal` replies for its tab number: the JSON `terminal.js` puts in the reply input.
    /// Returns the tool it answered.
    pub(crate) fn answer_next(
        state: &State,
        within: Duration,
        terminal: &dyn Fn(u64, u64) -> String,
    ) -> Option<&'static str> {
        let until = std::time::Instant::now() + within;
        let ask = loop {
            match desktop().receiver.try_recv() {
                Ok(Message::Ask(ask)) => break ask,
                Ok(Message::Abandoned) => {}
                Err(_) if std::time::Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return None,
            }
        };
        let tool = ask.args.tool();
        match answer(state, &ask) {
            Answer::Now(result) => {
                let _ = ask.reply.send(result);
            }
            Answer::Capture { tab, .. } => {
                let Args::Terminal { tab: name, .. } = ask.args.clone() else {
                    return Some(tool);
                };
                let Some(request) = desktop().begin_capture(ask, name) else {
                    return Some(tool);
                };
                let reply = terminal(request, tab);
                let Ok(reply) = serde_json::from_str::<Captured>(&reply) else {
                    return Some(tool);
                };
                if let Some(pending) = desktop().take_capture(reply.request) {
                    let result = captured(state, &pending, reply);
                    let _ = pending.reply.send(result);
                }
            }
        }
        Some(tool)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use arcnix_core::automation::copilot::executor::Link;
    use arcnix_core::config::model::ServerProfile;

    use super::*;
    use crate::{AppConfig, ServerSession};

    const KEY: &str = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    fn profile(username: &str) -> ServerProfile {
        ServerProfile {
            id: "server-1".into(),
            name: "Web".into(),
            host: "web-01.example.net".into(),
            port: 22,
            username: username.into(),
            ..ServerProfile::default()
        }
    }

    /// F1: the block for a message: the system and the window's kind always; the server's name,
    /// the account and the focused folder only with names on; the service selected in the
    /// services list; nothing for a server not connected as the panel's identity.
    #[test]
    fn a_message_carries_what_the_names_policy_allows() {
        let (mut state, identity) = connected(true);
        let authenticated = identity.authenticated.clone().unwrap();
        let block = |state: &State| message_context(state, "server-1", &authenticated).unwrap();
        assert_eq!(
            block(&state),
            MessageContext {
                system: Some("Linux".into()),
                window: Some("terminal".into()),
                server: Some("Web".into()),
                account: Some("deploy".into()),
                ..MessageContext::default()
            }
        );
        state.workspace_page = WorkspacePage::Files(Default::default());
        assert_eq!(block(&state).path.as_deref(), Some("/srv/app"));

        let (mut off, _) = connected(false);
        off.workspace_page = WorkspacePage::Files(Default::default());
        assert_eq!(
            block(&off),
            MessageContext {
                system: Some("Linux".into()),
                window: Some("files".into()),
                ..MessageContext::default()
            }
        );

        off.connected = false;
        assert_eq!(message_context(&off, "server-1", &authenticated), None);
    }

    /// server-1 selected and connected at epoch 4 as `deploy`, with terminal tabs 1 and 2 and tab 3
    /// with output not shown yet, the files at /srv/app, on Linux; `send_names` as given.
    fn connected(send_names: bool) -> (State, Identity) {
        let mut config = AppConfig::default();
        let mut profile = profile("deploy");
        config.trust_host(&profile.host, 22, KEY).unwrap();
        let saved = servers::identity(&config, &profile).unwrap();
        let permission = servers::Permission {
            level: servers::Level::AskBeforeContent,
            send_names,
        };
        servers::set_permission(&mut profile, &saved, permission);
        config.servers.push(profile);
        let mut state = State::new(config, String::new(), String::new());
        state.selected = Some("server-1".into());
        state.connected = true;
        state.epoch = 4;
        state.authenticated = Some(saved.clone());
        state.remote_path = "/srv/app".into();
        state.remote_ready = true;
        state.workspace_page = WorkspacePage::Terminal;
        state.metrics.remote_platform = Some(HostOs::Linux);
        state.terminal.add_tab_for_test(1, false);
        state.terminal.add_tab_for_test(2, false);
        state.terminal.add_tab_for_test(3, true);
        let identity = Identity {
            server: "server-1".into(),
            account: "deploy".into(),
            ssh_generation: Some(4),
            authenticated: Some(saved),
        };
        (state, identity)
    }

    fn ask(identity: &Identity, args: Args) -> Ask {
        Ask {
            identity: identity.clone(),
            args,
            reply: mpsc::channel().0,
            abandoned: Arc::default(),
        }
    }

    /// The context holds the server's structured fields, names and the folder included while
    /// they are sent automatically.
    #[test]
    fn the_context_holds_structured_fields() {
        let (mut state, identity) = connected(true);
        assert_eq!(
            answer(&state, &ask(&identity, Args::Context)),
            Answer::Now(Ok(json!({
                "server": "Web", "account": "deploy", "system": "Linux", "window": "terminal",
                "terminal_tabs": ["1", "2", "3"],
            }))),
            "no folder: the Files window is not in focus"
        );
        state.workspace_page = WorkspacePage::Files(1);
        assert_eq!(
            answer(&state, &ask(&identity, Args::Context)),
            Answer::Now(Ok(json!({
                "server": "Web", "account": "deploy", "system": "Linux", "window": "files",
                "folder": "/srv/app", "terminal_tabs": ["1", "2", "3"],
            })))
        );
    }

    /// With the switch off: no name, path or account other than root.
    #[test]
    fn with_names_off_the_context_names_nothing() {
        let (state, identity) = connected(false);
        let Answer::Now(Ok(context)) = answer(&state, &ask(&identity, Args::Context)) else {
            panic!("an answer")
        };
        assert_eq!(
            context,
            json!({
                "server": "this server", "account": "user-1", "system": "Linux",
                "window": "terminal", "terminal_tabs": ["1", "2", "3"],
            })
        );
        for name in ["Web", "web-01", "deploy", "/srv"] {
            assert!(!context.to_string().contains(name), "{name}");
        }
    }

    /// The server must still be connected as the read was bound: the same epoch, account and
    /// authenticated identity, saved as it is now. Parked servers are answered the same way.
    #[test]
    fn a_server_no_longer_held_as_bound_answers_nothing() {
        let (state, identity) = connected(true);
        type Change = Box<dyn Fn(&mut State, &mut Identity)>;
        let mut changes: Vec<(&str, Change)> = vec![
            ("disconnected", Box::new(|s, _| s.connected = false)),
            ("reconnected", Box::new(|s, _| s.epoch = 5)),
            (
                "another account",
                Box::new(|_, i| i.account = "root".into()),
            ),
            (
                "another key saved",
                Box::new(|s, _| {
                    let other = "SHA256:BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";
                    s.config.trusted_hosts.clear();
                    s.config
                        .trust_host("web-01.example.net", 22, other)
                        .unwrap();
                }),
            ),
            (
                "authenticated elsewhere",
                Box::new(|s, _| s.authenticated = Some(servers::Identity::from_digest("other"))),
            ),
            (
                "bound elsewhere",
                Box::new(|_, i| i.authenticated = Some(servers::Identity::from_digest("other"))),
            ),
            (
                "another server",
                Box::new(|_, i| i.server = "server-2".into()),
            ),
        ];
        for (name, change) in changes.drain(..) {
            let (mut changed, mut bound) = (state.clone(), identity.clone());
            change(&mut changed, &mut bound);
            assert!(
                matches!(
                    answer(&changed, &ask(&bound, Args::Context)),
                    Answer::Now(Err(_))
                ),
                "{name}"
            );
        }

        // Parked: the same server, in the background, still answers.
        let mut parked_state = state.clone();
        let mut parked = ServerSession::new(String::new());
        parked_state.swap_session(&mut parked);
        parked_state.parked.insert(Some("server-1".into()), parked);
        parked_state.selected = Some("server-2".into());
        let Answer::Now(Ok(context)) = answer(&parked_state, &ask(&identity, Args::Context)) else {
            panic!("a parked server answers")
        };
        assert_eq!(context["server"], "Web");
        assert_eq!(context["terminal_tabs"], json!(["1", "2", "3"]));
    }

    fn terminal(tab: &str) -> Args {
        Args::Terminal {
            tab: tab.into(),
            lines: 10,
        }
    }

    /// A terminal read of one of the server's tabs, all of whose output was shown, asks
    /// `terminal.js` for that tab of the server's workspace. Another tab is refused at once.
    #[test]
    fn a_terminal_read_asks_for_a_shown_tab_of_its_server() {
        let (state, identity) = connected(true);
        assert_eq!(
            answer(&state, &ask(&identity, terminal("1"))),
            Answer::Capture {
                epoch: 4,
                tab: 1,
                lines: 10
            }
        );
        let refused = |tab: &str| match answer(&state, &ask(&identity, terminal(tab))) {
            Answer::Now(Err(error)) => error,
            other => panic!("{tab}: {other:?}"),
        };
        assert!(refused("9").contains("not one of this server's"));
        assert!(refused("x").contains("not one of this server's"));
        assert!(
            refused("3").contains("not shown yet"),
            "output still waiting"
        );
        let mut moved = identity.clone();
        moved.ssh_generation = Some(5);
        assert!(matches!(
            answer(&state, &ask(&moved, terminal("1"))),
            Answer::Now(Err(_))
        ));
    }

    fn pending(identity: &Identity, tab: &str) -> Pending {
        Pending {
            request: 1,
            identity: identity.clone(),
            tab: tab.into(),
            reply: mpsc::channel().0,
            abandoned: Arc::default(),
        }
    }

    /// What `terminal.js` captured is checked again when it comes back, then passed on with its
    /// context; the newest line is the end.
    #[test]
    fn a_capture_is_checked_again_when_it_comes_back() {
        let (state, identity) = connected(true);
        let reply = |before: Option<Vec<&str>>, missing: bool| Captured {
            request: 1,
            missing,
            lines: vec!["$ uptime".into(), "up 3 days".into()],
            before: before.map(|lines| lines.into_iter().map(Into::into).collect()),
        };
        assert_eq!(
            captured(
                &state,
                &pending(&identity, "1"),
                reply(Some(vec!["$ ls"]), false)
            ),
            Ok(json!({
                "tab": "1", "lines": ["$ uptime", "up 3 days"],
                "context_before": ["$ ls"], "context_after": [],
            }))
        );
        let unknown = captured(&state, &pending(&identity, "1"), reply(None, false)).unwrap();
        assert!(
            unknown.get(CONTEXT_BEFORE).is_none(),
            "unknown context is left out"
        );
        assert!(captured(&state, &pending(&identity, "1"), reply(None, true)).is_err());

        let mut gone = state.clone();
        gone.connected = false;
        assert!(captured(&gone, &pending(&identity, "1"), reply(None, false)).is_err());
        assert!(
            captured(&state, &pending(&identity, "3"), reply(None, false)).is_err(),
            "output arrived meanwhile"
        );
        assert!(captured(&state, &pending(&identity, "9"), reply(None, false)).is_err());
    }

    /// A key block the capture cuts through is redacted with its context, as for any content.
    #[test]
    fn a_capture_is_redacted_with_its_context() {
        use arcnix_core::automation::copilot::redaction::Redactor;
        let (state, identity) = connected(true);
        let body = "SYNTHETICTERMINALMARKERONLYXYZ0";
        let captured = captured(
            &state,
            &pending(&identity, "1"),
            Captured {
                request: 1,
                missing: false,
                lines: vec![body.into(), "-----END PRIVATE KEY-----".into(), "$".into()],
                before: Some(vec![
                    "$ cat key.pem".into(),
                    "-----BEGIN PRIVATE KEY-----".into(),
                ]),
            },
        )
        .unwrap();
        let (redacted, _) = Redactor::new(Vec::new()).content(&captured).unwrap();
        assert_eq!(redacted["lines"], json!(["[redacted]", "[redacted]", "$"]));

        // Review 3, P1: a known secret of two lines, its first in the context, its second shown.
        let captured = super::captured(
            &state,
            &pending(&identity, "1"),
            Captured {
                request: 1,
                missing: false,
                lines: vec!["syntheticsecond".into(), "$ echo ok".into(), "ok".into()],
                before: Some(vec!["$ cat token".into(), "syntheticfirst".into()]),
            },
        )
        .unwrap();
        let known = Redactor::new(["syntheticfirst\r\nsyntheticsecond".to_owned()]);
        let (redacted, _) = known.content(&captured).unwrap();
        assert_eq!(
            redacted,
            json!({"tab": "1", "lines": ["[redacted:known]", "$ echo ok", "ok"]}),
            "the context goes no further"
        );
    }

    /// One capture waits at a time: a newer one drops the older, whose reader then fails, and an
    /// answer for the older is not taken for the newer.
    #[test]
    fn a_newer_capture_replaces_a_waiting_one() {
        let (_, identity) = connected(true);
        let desktop = Desktop::new();
        let (first, first_answer) = mpsc::channel();
        let mut older = ask(&identity, terminal("1"));
        older.reply = first;
        let older = desktop.begin_capture(older, "1".into()).unwrap();
        let (second, _second_answer) = mpsc::channel();
        let mut newer = ask(&identity, terminal("2"));
        newer.reply = second;
        let newer = desktop.begin_capture(newer, "2".into()).unwrap();
        assert!(newer > older);
        assert!(matches!(
            first_answer.recv_timeout(Duration::from_millis(10)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        assert!(desktop.take_capture(older).is_none());
        assert_eq!(desktop.take_capture(newer).map(|p| p.tab), Some("2".into()));
        assert!(desktop.take_capture(newer).is_none(), "taken once");
    }

    /// Admission sees the tabs of a server at the generation the UI saw it connected; a reader
    /// waits for the UI's answer only while its read is wanted.
    #[test]
    fn readers_wait_for_the_ui_only_while_wanted() {
        let (state, identity) = connected(true);
        let desktop = Desktop::new();
        desktop.set_tabs(connected_tabs(&state));
        assert_eq!(desktop.terminal_tabs(&identity), ["1", "2", "3"]);
        let mut old = identity.clone();
        old.ssh_generation = Some(3);
        assert!(desktop.terminal_tabs(&old).is_empty());

        let go = AtomicBool::new(false);
        let served = OnceLock::new();
        let fetch = |cancel| Fetch {
            link: Link(1),
            args: &Args::Context,
            identity: &identity,
            cancel,
            registration: &served,
            limit: 1024,
        };
        // The reader asks from its own thread; the UI (here) answers.
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| desktop.ask(&fetch(&go)));
            let Message::Ask(ask) = desktop.receiver.recv_blocking().unwrap() else {
                panic!("an ask")
            };
            let Answer::Now(result) = answer(&state, &ask) else {
                panic!("the context is answered now")
            };
            ask.reply.send(result).unwrap();
            assert_eq!(reader.join().unwrap().unwrap()["server"], "Web");
        });

        let stopped = AtomicBool::new(true);
        assert!(
            desktop.ask(&fetch(&stopped)).is_err(),
            "no answer is awaited"
        );
        assert!(
            matches!(desktop.receiver.try_recv(), Ok(Message::Abandoned)),
            "the first reader's end"
        );
        assert!(desktop.receiver.is_empty(), "a stopped read asks nothing");
    }

    /// A desktop with server-1 held as in [`connected`], and a reader asking it to read tab 1 from
    /// its own thread, until `cancel` is set.
    fn asking(
        desktop: &Arc<Desktop>,
        identity: &Identity,
        cancel: &Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<Result<Value, String>> {
        let (desktop, identity, cancel) =
            (Arc::clone(desktop), identity.clone(), Arc::clone(cancel));
        std::thread::spawn(move || {
            desktop.ask(&Fetch {
                link: Link(1),
                args: &terminal("1"),
                identity: &identity,
                cancel: &cancel,
                registration: &OnceLock::new(),
                limit: 1024,
            })
        })
    }

    fn next_ask(desktop: &Desktop) -> Ask {
        let until = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match desktop.receiver.try_recv() {
                Ok(Message::Ask(ask)) => return ask,
                Ok(Message::Abandoned) => {}
                Err(_) => {
                    assert!(std::time::Instant::now() < until, "nothing was asked");
                    std::thread::yield_now();
                }
            }
        }
    }

    /// Review 3, P2 (the reviewer's probe): a read cancelled while its ask waits for the UI asks
    /// `terminal.js` for nothing once the UI gets to it, and leaves nothing waiting.
    #[test]
    fn a_read_cancelled_before_the_ui_takes_it_captures_nothing() {
        let (state, identity) = connected(true);
        let desktop = Arc::new(Desktop::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let reader = asking(&desktop, &identity, &cancel);
        let stale = next_ask(&desktop);
        cancel.store(true, Ordering::Release);
        assert!(reader.join().unwrap().is_err());
        assert!(matches!(answer(&state, &stale), Answer::Now(Err(_))));
        assert!(desktop.begin_capture(stale, "1".into()).is_none());
        assert_eq!(desktop.waiting(), None, "nothing waits for it");
        assert!(matches!(
            desktop.receiver.try_recv(),
            Ok(Message::Abandoned)
        ));
    }

    /// A read abandoned while its capture waits for `terminal.js` drops it, so the UI takes the
    /// request back; it never drops a newer capture that replaced it.
    #[test]
    fn an_abandoned_capture_is_dropped_and_never_displaces_a_newer_one() {
        let (state, identity) = connected(true);
        let desktop = Arc::new(Desktop::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let reader = asking(&desktop, &identity, &cancel);
        let ask = next_ask(&desktop);
        assert!(matches!(answer(&state, &ask), Answer::Capture { .. }));
        let request = desktop.begin_capture(ask, "1".into()).unwrap();
        assert_eq!(desktop.waiting(), Some(request));
        cancel.store(true, Ordering::Release);
        assert!(reader.join().unwrap().is_err());
        assert_eq!(desktop.waiting(), None, "dropped by its reader");
        assert!(
            desktop.take_capture(request).is_none(),
            "a late reply finds nothing"
        );

        // An older reader that gives up after a newer read replaced its capture leaves the newer.
        let older_cancel = Arc::new(AtomicBool::new(false));
        let older = asking(&desktop, &identity, &older_cancel);
        let older_ask = next_ask(&desktop);
        desktop.begin_capture(older_ask, "1".into()).unwrap();
        let newer_cancel = Arc::new(AtomicBool::new(false));
        let newer = asking(&desktop, &identity, &newer_cancel);
        let newer_ask = next_ask(&desktop);
        let newer_request = desktop.begin_capture(newer_ask, "1".into()).unwrap();
        assert!(older.join().unwrap().is_err(), "replaced");
        older_cancel.store(true, Ordering::Release);
        assert_eq!(desktop.waiting(), Some(newer_request));
        newer_cancel.store(true, Ordering::Release);
        assert!(newer.join().unwrap().is_err());
        assert_eq!(desktop.waiting(), None);
    }

    /// At most [`QUEUE`] messages wait for the UI; past that a read is refused at once.
    #[test]
    fn asks_waiting_for_the_ui_are_bounded() {
        let (_, identity) = connected(true);
        let desktop = Desktop::new();
        for _ in 0..QUEUE {
            desktop.asks.try_send(Message::Abandoned).unwrap();
        }
        // Stopped after a while, so a queue that took it fails the test rather than wait forever.
        let stop = AtomicBool::new(false);
        let refused = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_secs(2));
                stop.store(true, Ordering::Release);
            });
            desktop.ask(&Fetch {
                link: Link(1),
                args: &Args::Context,
                identity: &identity,
                cancel: &stop,
                registration: &OnceLock::new(),
                limit: 1024,
            })
        });
        assert!(refused.unwrap_err().contains("busy"));
        assert_eq!(
            desktop.receiver.len(),
            QUEUE,
            "refused before it was queued"
        );
    }
}
