//! The copilot's reads of the desktop itself (design decision D6): `arcnix.context.get` and
//! `arcnix.terminal.read`, answered on the UI thread, which owns that state.
//!
//! A reader thread hands the read to the UI as an [`Ask`] and waits for the answer for as long as
//! the read is wanted; the UI never waits for the copilot. Before it answers, the UI checks that
//! the read's server is still connected as the read was bound: the same epoch (the SSH
//! generation), the same SSH account, and the identity the connection authenticated equal to the
//! one saved for the server now. A terminal read must also name one of that server's tabs.
//!
//! The context holds structured fields only (design: Context sent with each message): the
//! server's system, the focused window's kind, and the server's terminal tabs; and, while the
//! server's Send names and paths automatically is on, its display name, the SSH account and the
//! focused folder. With the switch off, the server is "this server", an account other than
//! `root` is `user-1`, and no path or tab name is sent.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError, mpsc};
use std::time::Duration;

use arcnix_core::automation::copilot::args::Args;
use arcnix_core::automation::copilot::executor::{Fetch, Identity};
use arcnix_core::automation::copilot::servers;
use arcnix_core::connection::host::HostOs;
use serde_json::{Value, json};

use crate::{State, Ui, WorkspacePage};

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
}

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

/// The answer to an ask, now.
fn answer(s: &State, ask: &Ask) -> Result<Value, String> {
    match &ask.args {
        Args::Context => context(s, &ask.identity),
        Args::Terminal { tab, .. } => {
            let (live, ..) = holding(s, &ask.identity)?;
            if !tabs(&live).contains(tab) {
                return Err("This tab is not one of this server's terminal tabs.".into());
            }
            Err("Reading terminals is not available yet.".into())
        }
        _ => Err("This tool does not read the desktop.".into()),
    }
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

impl Ui {
    /// Answers the desktop reads the copilot asks for, until the app goes away. Only the preview
    /// starts it.
    pub(crate) fn serve_desktop_reads(&self) {
        let ui = self.clone();
        let receiver = desktop().receiver.clone();
        let _ = self.scope.spawn(async move {
            while let Ok(ask) = receiver.recv().await {
                let result = ui.state.with(|s| answer(s, &ask));
                let _ = ask.reply.send(result);
            }
        });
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

    /// server-1 selected and connected at epoch 4 as `deploy`, with two terminal tabs, the files
    /// at /srv/app, on Linux; `send_names` as given.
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
        state.terminal.add_tab_for_test(1);
        state.terminal.add_tab_for_test(2);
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
            Ok(json!({
                "server": "Web", "account": "deploy", "system": "Linux", "window": "terminal",
                "folder": "/srv/app", "terminal_tabs": ["1", "2"],
            }))
        );
    }

    /// With the switch off: no name, path or account other than root.
    #[test]
    fn with_names_off_the_context_names_nothing() {
        let (state, identity) = connected(false);
        let context = answer(&state, &ask(&identity, Args::Context)).unwrap();
        assert_eq!(
            context,
            json!({
                "server": "this server", "account": "user-1", "system": "Linux",
                "window": "terminal", "terminal_tabs": ["1", "2"],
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
                answer(&changed, &ask(&bound, Args::Context)).is_err(),
                "{name}"
            );
        }

        // Parked: the same server, in the background, still answers.
        let mut parked_state = state.clone();
        let mut parked = ServerSession::new(String::new());
        parked_state.swap_session(&mut parked);
        parked_state.parked.insert(Some("server-1".into()), parked);
        parked_state.selected = Some("server-2".into());
        let context = answer(&parked_state, &ask(&identity, Args::Context)).unwrap();
        assert_eq!(context["server"], "Web");
        assert_eq!(context["terminal_tabs"], json!(["1", "2"]));
    }

    /// A terminal read names one of the server's tabs; reading it is not built yet.
    #[test]
    fn a_terminal_read_names_one_of_its_servers_tabs() {
        let (state, identity) = connected(true);
        let read = |tab: &str| {
            answer(
                &state,
                &ask(
                    &identity,
                    Args::Terminal {
                        tab: tab.into(),
                        lines: 10,
                    },
                ),
            )
        };
        assert_eq!(
            read("3"),
            Err("This tab is not one of this server's terminal tabs.".into())
        );
        assert_eq!(
            read("1"),
            Err("Reading terminals is not available yet.".into())
        );
    }

    /// Admission sees the tabs of a server at the generation the UI saw it connected; a reader
    /// waits for the UI's answer only while its read is wanted.
    #[test]
    fn readers_wait_for_the_ui_only_while_wanted() {
        let (state, identity) = connected(true);
        let desktop = Desktop::new();
        desktop.set_tabs(connected_tabs(&state));
        assert_eq!(desktop.terminal_tabs(&identity), ["1", "2"]);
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
            ask.reply.send(answer(&state, &ask)).unwrap();
            assert_eq!(reader.join().unwrap().unwrap()["server"], "Web");
        });

        let stopped = AtomicBool::new(true);
        assert!(
            desktop.ask(&fetch(&stopped)).is_err(),
            "no answer is awaited"
        );
    }
}
