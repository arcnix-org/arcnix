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
//! The context holds structured fields only (design: Context sent with each message): the
//! server's system, the focused window's kind, and the server's terminal tabs; and, while the
//! server's Send names and paths automatically is on, its display name, the SSH account and the
//! focused folder. With the switch off, the server is "this server", an account other than
//! `root` is `user-1`, and no path or tab name is sent.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError, mpsc};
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
}

/// The way from the copilot's reader threads to the UI.
pub(crate) struct Desktop {
    asks: async_channel::Sender<Ask>,
    receiver: async_channel::Receiver<Ask>,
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
        let (asks, receiver) = async_channel::unbounded();
        Self {
            asks,
            receiver,
            tabs: Mutex::new(HashMap::new()),
            pending: Mutex::new(None),
            next: AtomicU64::new(1),
        }
    }

    /// Asks the UI, and waits for its answer while the read is wanted.
    pub(crate) fn ask(&self, read: &Fetch<'_>) -> Result<Value, String> {
        let (reply, answer) = mpsc::channel();
        let ask = Ask {
            identity: read.identity.clone(),
            args: read.args.clone(),
            reply,
        };
        self.asks
            .send_blocking(ask)
            .map_err(|_| "The desktop is not running.".to_owned())?;
        loop {
            if read.cancel.load(std::sync::atomic::Ordering::Acquire) {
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

    /// Waits for `terminal.js` to capture for `pending`'s read, under a new request number. A
    /// capture still waiting is dropped, and its reader fails.
    fn begin_capture(
        &self,
        identity: Identity,
        tab: String,
        reply: mpsc::Sender<Result<Value, String>>,
    ) -> u64 {
        let request = self.next.fetch_add(1, Ordering::Relaxed);
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = Some(Pending {
            request,
            identity,
            tab,
            reply,
        });
        request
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
    if permission.send_names && live.remote_ready && live.remote_path.starts_with('/') {
        context.insert("folder".into(), live.remote_path.into());
    }
    context.insert("terminal_tabs".into(), json!(tabs(&live)));
    Ok(Value::Object(context))
}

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

/// The answer to an ask, now.
fn answer(s: &State, ask: &Ask) -> Answer {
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
            while let Ok(ask) = receiver.recv().await {
                ui.answer_desktop_read(ask);
            }
        });
    }

    fn answer_desktop_read(&self, ask: Ask) {
        match self.state.with(|s| answer(s, &ask)) {
            Answer::Now(result) => {
                let _ = ask.reply.send(result);
            }
            Answer::Capture { epoch, tab, lines } => {
                let Args::Terminal { tab: name, .. } = ask.args else {
                    return;
                };
                let request = desktop().begin_capture(ask.identity, name, ask.reply);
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
        }
    }

    /// The context holds the server's structured fields, names and the folder included while
    /// they are sent automatically.
    #[test]
    fn the_context_holds_structured_fields() {
        let (state, identity) = connected(true);
        assert_eq!(
            answer(&state, &ask(&identity, Args::Context)),
            Answer::Now(Ok(json!({
                "server": "Web", "account": "deploy", "system": "Linux", "window": "terminal",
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
    }

    /// One capture waits at a time: a newer one drops the older, whose reader then fails, and an
    /// answer for the older is not taken for the newer.
    #[test]
    fn a_newer_capture_replaces_a_waiting_one() {
        let (_, identity) = connected(true);
        let desktop = Desktop::new();
        let (first, first_answer) = mpsc::channel();
        let older = desktop.begin_capture(identity.clone(), "1".into(), first);
        let (second, _second_answer) = mpsc::channel();
        let newer = desktop.begin_capture(identity, "2".into(), second);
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
        let fetch = |cancel| Fetch {
            link: Link(1),
            args: &Args::Context,
            identity: &identity,
            cancel,
            limit: 1024,
        };
        // The reader asks from its own thread; the UI (here) answers.
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| desktop.ask(&fetch(&go)));
            let ask = desktop.receiver.recv_blocking().unwrap();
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
    }
}
