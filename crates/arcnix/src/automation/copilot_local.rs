//! The copilot on this computer and in WSL distributions opened directly (Octos M3b), behind the
//! `copilot-local` feature.
//!
//! A local place is not a saved server with a trusted host key, so its session says what it is
//! ([`ServerSession`]'s `copilot_local`) when its workspace opens, and its identity goes where an
//! SSH connection's authenticated identity goes. Everything downstream (conversations, cards,
//! reads, terminals) is bound to that identity and to the workspace's epoch, as for a server.
//!
//! **Only while it is in front.** A server left in the background stays connected, and so does its
//! copilot. A local place does not (owner decision, 2026-12-23: approvals expire on leaving it):
//! [`front`] is its session only while it is the one shown, so leaving it for any server or closing
//! it ends the registration at once. A read still running then has nobody to answer to, its cards
//! are answered without sending or running anything, and coming back starts a new registration. A
//! command already running on this computer goes on to its end and is recorded, unless Arcnix
//! quits.
//!
//! **The desktop's mode holds here too.** In Read-only mode nothing runs a command: the place is
//! registered without the tool, and its opener cannot run one. The mode is read from the session
//! each time, and a change of it ends the registration and the waiting cards like leaving does.
//!
//! In a build without the feature no session says it is a local place, and nothing here does
//! anything.
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::time::Instant;

use arcnix_core::automation::copilot::local_files::Guard;
use arcnix_core::automation::copilot::local_reads::LocalOpener;
use arcnix_core::automation::copilot::local_runs::LocalCommands;
use arcnix_core::automation::copilot::locals::{Local, Place, Site};
use arcnix_core::automation::copilot::servers::{self, Identity};
use arcnix_core::connection::local_desktop::Target as Desktop;

use super::copilot_reads::{self, Registration};
use crate::*;

/// Whether this build lets the copilot work with local places.
pub(crate) const LOCAL: bool = super::COPILOT_PREVIEW && super::COPILOT_LOCAL;

/// What kind of place the selected session is, for words. A build without local places calls each
/// one a server, as before.
pub(crate) fn place(s: &State) -> Place {
    if !LOCAL {
        Place::Server
    } else if matches!(
        s.local_desktop,
        Some(Desktop::Native | Desktop::ReadOnlyHost)
    ) {
        Place::Computer
    } else if s.local_wsl_selected() {
        Place::Wsl
    } else {
        Place::Server
    }
}

/// `text`, written about a server, in words for the selected session, translated.
pub(crate) fn said(s: &State, text: &str) -> String {
    i18n::translate(&place(s).says(text))
}

/// This computer, when the selected session is its desktop and the copilot runs on it.
pub(crate) fn this_computer(s: &State) -> Option<Local> {
    let supported = LOCAL && arcnix_core::automation::copilot::runtime::validated_platform();
    (supported && place(s) == Place::Computer)
        .then(Local::this_computer)
        .flatten()
}

/// The WSL distribution just opened directly, if the copilot runs here.
#[cfg(windows)]
pub(crate) fn distribution(name: &str) -> Option<Local> {
    let supported = LOCAL && arcnix_core::automation::copilot::runtime::validated_platform();
    supported.then(|| Local::distribution(name)).flatten()
}

/// The page the selected session shows. A distribution's workspace has two of its own.
pub(crate) fn page(s: &State) -> WorkspacePage {
    #[cfg(windows)]
    if s.local_wsl_selected() {
        return if s.wsl.terminal_visible() {
            WorkspacePage::Terminal
        } else {
            WorkspacePage::Files(Default::default())
        };
    }
    s.workspace_page
}

/// The selected session's workspace opened as `local`, or as nothing the copilot can tell from
/// another place.
pub(crate) fn opened(s: &mut State, local: Option<Local>) {
    let local = local.filter(|_| LOCAL);
    s.authenticated = s
        .selected
        .as_deref()
        .zip(local.as_ref())
        .map(|(id, local)| local.identity(id));
    s.copilot_local = local;
}

/// Whether the selected session is connected, whichever way it is.
pub(crate) fn selected_connected(s: &State) -> bool {
    if s.copilot_local.is_some() {
        !s.background && s.connection_active()
    } else {
        s.connected
    }
}

/// The local place shown now: its target, its epoch, and what it is, in the mode its desktop is
/// open in now.
fn front(s: &State) -> Option<(&str, u64, Local)> {
    let read_write = s.local_desktop == Some(Desktop::Native);
    let local = s.copilot_local.clone()?.in_mode(read_write);
    selected_connected(s).then_some((s.selected.as_deref()?, s.epoch, local))
}

/// The local place `server` names, if it is the one shown now.
pub(crate) fn shown(s: &State, server: &str) -> Option<Local> {
    front(s)
        .filter(|(id, ..)| *id == server)
        .map(|(.., local)| local)
}

/// What the copilot calls `server` by now: its account, and the identity a connection must have
/// to serve it.
pub(crate) struct Target {
    pub(crate) account: String,
    pub(crate) identity: Identity,
    pub(crate) place: Place,
}

/// `server` as it is now: a local place as its session found it, or a saved server by its trusted
/// host key. `None` when the copilot has no identity for it.
pub(crate) fn target(s: &State, server: &str) -> Option<Target> {
    let session = if s.selected.as_deref() == Some(server) {
        s.copilot_local.as_ref()
    } else {
        s.parked
            .get(&Some(server.to_owned()))?
            .copilot_local
            .as_ref()
    };
    if let Some(local) = session {
        return Some(Target {
            account: local.account.clone(),
            identity: local.identity(server),
            place: local.place(),
        });
    }
    let profile = s
        .config
        .available_servers()
        .find(|profile| profile.id == server)?;
    // Opened directly, a distribution is known only by what its workspace found.
    if LOCAL && profile.direct_wsl().is_some() {
        return None;
    }
    Some(Target {
        account: profile.username.clone(),
        identity: servers::identity(&s.config, profile)?,
        place: Place::Server,
    })
}

/// The selected session's [`target`].
pub(crate) fn selected(s: &State) -> Option<Target> {
    target(s, s.selected.as_deref()?)
}

/// The name of `server` as its cards say it.
pub(crate) fn name(s: &State, server: &str) -> String {
    match s.config.available_servers().find(|p| p.id == server) {
        Some(profile) => profile.name.clone(),
        None if LOCAL && s.selected.as_deref() == Some(server) && s.local_desktop.is_some() => {
            i18n::translate("This computer")
        }
        None => server.to_owned(),
    }
}

/// What runs approved commands on this computer, for the opener of its desktop and for the
/// copilot's thread; `None` in a build that runs none.
pub(super) fn commands() -> Option<Arc<LocalCommands>> {
    static COMMANDS: OnceLock<Arc<LocalCommands>> = OnceLock::new();
    super::COPILOT_LOCAL_COMMANDS.then(|| {
        Arc::clone(COMMANDS.get_or_init(|| {
            let commands = Arc::<LocalCommands>::default();
            // Quitting Arcnix, also for an update, ends the command that runs.
            #[cfg(target_os = "macos")]
            commands.end_with_this_process();
            commands
        }))
    })
}

/// The registration of the local place shown, and which one it is for.
pub(super) type Current = Option<((String, u64, Local), Registration<LocalOpener>)>;

/// Registers the local place shown now for reads, and forgets the one before it, if they differ.
/// Nothing the one before read can be sent after this returns. `guard` is asked for a new one.
pub(super) fn register(current: &Mutex<Current>, s: &State, guard: impl FnOnce(&State) -> Guard) {
    let now = front(s).map(|(id, epoch, local)| (id.to_owned(), epoch, local));
    let mut current = current.lock().unwrap_or_else(PoisonError::into_inner);
    if current.as_ref().map(|(key, _)| key) == now.as_ref() {
        return;
    }
    *current = None;
    *current = now.map(|key| {
        let (id, epoch, local) = &key;
        let opener = LocalOpener::new(id, local.clone(), *epoch, Arc::new(guard(s)))
            .with_commands(commands());
        let registration = copilot_reads::register_local(opener);
        (key, registration)
    });
}

/// The files of this computer the copilot never gets: the usual private ones, and Arcnix's own,
/// wherever this window's configuration, data and log are.
pub(super) fn guard(store: &ConfigStore, s: &State) -> Guard {
    let mut own = vec![store.path().to_owned()];
    let folder = store.path().parent();
    own.extend(folder.map(std::path::Path::to_owned));
    own.extend(store.local_data_root().ok());
    if let Some(folder) = folder {
        own.extend(client_logs::files(&s.config.settings.logging, folder));
    }
    match s.copilot_local.as_ref().map(|local| &local.site) {
        Some(Site::Wsl(name)) => Guard::distribution(name, own),
        _ => Guard::this_computer(own),
    }
}

/// How often a distribution is asked for while the copilot works there.
const EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Which distribution is watched, for which opening of its workspace, and the question under way.
#[derive(Default)]
struct Watch {
    of: Option<(u64, Local)>,
    asked: Option<Instant>,
    answer: Option<mpsc::Receiver<bool>>,
}

impl Watch {
    /// Whether the distribution shown stopped, or is another one by now. Asks `ask` again when it
    /// is time; the answer comes with a later step. A question that ended without an answer counts
    /// as stopped.
    fn step(
        &mut self,
        shown: Option<(u64, Local)>,
        now: Instant,
        ask: impl FnOnce(Local) -> mpsc::Receiver<bool>,
    ) -> bool {
        if self.of != shown {
            *self = Self {
                of: shown,
                asked: Some(now),
                answer: None,
            };
        }
        let Some((_, local)) = &self.of else {
            return false;
        };
        match self.answer.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(true)) => self.answer = None,
            Some(Err(mpsc::TryRecvError::Empty)) => {}
            Some(Ok(false) | Err(mpsc::TryRecvError::Disconnected)) => return true,
            None if self.asked.is_none_or(|at| now.duration_since(at) >= EVERY) => {
                self.asked = Some(now);
                self.answer = Some(ask(local.clone()));
            }
            None => {}
        }
        false
    }
}

/// Said when a distribution stopped while the copilot worked there.
const STOPPED: &str = "This WSL distribution stopped, so the copilot's work there ended. Disconnect and open it again.";

/// Ends the copilot's work in a distribution that stopped (owner decision, 2026-12-23): its cards,
/// its reads and its approvals. Called every second.
pub(crate) fn tick(ui: &Ui) {
    static WATCH: Mutex<Option<Watch>> = Mutex::new(None);
    if !LOCAL {
        return;
    }
    let shown = ui.state.with(|s| {
        front(s)
            .filter(|(_, _, local)| local.place() == Place::Wsl)
            .map(|(_, epoch, local)| (epoch, local))
    });
    let stopped = {
        let mut watch = WATCH.lock().unwrap_or_else(PoisonError::into_inner);
        let watch = watch.get_or_insert_default();
        watch.step(shown, Instant::now(), |local| {
            let (tell, answer) = mpsc::channel();
            std::thread::spawn(move || tell.send(local.runs()));
            answer
        })
    };
    if stopped {
        ui.state.revise(|s| {
            opened(s, None);
            s.notice = i18n::translate(STOPPED);
        });
        ui.copilot_session_changed();
    }
}

impl Ui {
    /// The [`guard`] of the selected session, if it is a local place the copilot works with.
    pub(crate) fn copilot_guard(&self) -> Option<Arc<Guard>> {
        self.state.with(|s| {
            s.copilot_local
                .is_some()
                .then(|| Arc::new(guard(&self.store, s)))
        })
    }

    /// Tells the copilot which local place is shown now, if any, as soon as that changed: before
    /// anything else can run in a session just left. Does nothing in a build without them.
    pub(crate) fn sync_copilot_local(&self) {
        static CURRENT: Mutex<Current> = Mutex::new(None);
        // A background session is in front only while it handles a reply.
        if !LOCAL || self.state.with(|s| s.background) {
            return;
        }
        self.state
            .with(|s| register(&CURRENT, s, |s| guard(&self.store, s)));
    }

    /// [`Self::sync_copilot_local`], and the copilot's thread, after the session shown changed.
    pub(crate) fn copilot_session_changed(&self) {
        if LOCAL && !self.state.with(|s| s.background) {
            self.sync_copilot_connections();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The local desktop open at epoch 4, with a server's session parked, connected.
    fn desktop(id: &str) -> State {
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        state.selected = Some(id.into());
        state.local_desktop = Some(Desktop::Native);
        state.epoch = 4;
        state.connected = true;
        let mut server = ServerSession::new(String::new());
        server.selected = Some("server-1".into());
        server.connected = true;
        server.epoch = 3;
        state.parked.insert(Some("server-1".into()), server);
        state
    }

    /// A build without local places treats the local desktop as it always did: no identity, no
    /// connection of its own kind, and a server's words.
    #[cfg(not(feature = "copilot-local"))]
    #[test]
    fn without_the_feature_a_local_desktop_is_no_place_of_the_copilots() {
        const { assert!(!LOCAL, "only the feature brings local places") };
        let mut state = desktop("@off");
        let found = this_computer(&state);
        assert!(found.is_none());
        opened(&mut state, found);
        assert!(state.copilot_local.is_none() && state.authenticated.is_none());
        assert!(selected(&state).is_none() && front(&state).is_none());
        assert_eq!(place(&state), Place::Server);
    }

    #[cfg(all(feature = "copilot-preview", feature = "copilot-local"))]
    mod local {
        use std::sync::OnceLock;
        use std::sync::atomic::AtomicBool;

        use arcnix_core::automation::copilot::args::Args;
        use arcnix_core::automation::copilot::executor::{self, Fetch, Link, ToolHost};
        use arcnix_core::automation::copilot::host::Command;

        use super::super::super::{copilot_desktop, copilot_thread};
        use super::*;

        fn alice() -> Local {
            Local::new(Site::Computer, "machine-1", 501, "alice").unwrap()
        }

        fn opened_desktop(id: &str) -> State {
            let mut state = desktop(id);
            opened(&mut state, Some(alice()));
            let (commands, _) = std::sync::mpsc::channel();
            state.copilot.commands = Some(commands);
            state
        }

        /// Shows `id`'s session, as choosing it in the sidebar does.
        fn show(state: &mut State, id: &str) {
            let key = Some(id.to_owned());
            let mut session = state.parked.remove(&key).unwrap();
            state.swap_session(&mut session);
            state.parked.insert(session.selected.clone(), session);
        }

        fn identity(id: &str) -> executor::Identity {
            executor::Identity {
                server: id.into(),
                account: "alice".into(),
                ssh_generation: Some(4),
                authenticated: Some(alice().identity(id)),
            }
        }

        /// The copilot hears what the place is before that it is open. Leaving it for a server
        /// ends it, while the server's own connection is not touched, and coming back opens it
        /// anew.
        #[test]
        fn a_local_place_is_connected_only_while_shown() {
            let id = "@shown";
            let mut state = opened_desktop(id);
            let up = [
                Command::Local {
                    server: id.into(),
                    local: alice().in_mode(true),
                },
                Command::Connected {
                    server: id.into(),
                    generation: Some(4),
                    authenticated: Some(alice().identity(id)),
                },
            ];
            let first = copilot_thread::connection_changes(&mut state);
            assert_eq!(first[..2], up);
            assert_eq!(first.len(), 3, "and the server's connection");
            assert!(copilot_desktop::held(&state, &identity(id)));

            show(&mut state, "server-1");
            assert_eq!(
                copilot_thread::connection_changes(&mut state),
                [Command::Connected {
                    server: id.into(),
                    generation: None,
                    authenticated: None,
                }]
            );
            assert!(!copilot_desktop::held(&state, &identity(id)));

            show(&mut state, id);
            assert_eq!(copilot_thread::connection_changes(&mut state), up);

            // Closed: its session stays, disconnected.
            state.connected = false;
            assert_eq!(copilot_thread::connection_changes(&mut state).len(), 1);
            assert!(!copilot_desktop::held(&state, &identity(id)));
        }

        /// What was read before leaving is not sent after, also when the person came back
        /// meanwhile and before the copilot's thread heard of any of it.
        #[test]
        fn a_read_from_before_leaving_is_never_sent() {
            let id = "@read";
            let current = Mutex::new(None);
            let host = copilot_reads::tool_host();
            let mut state = opened_desktop(id);
            register(&current, &state, |_| Guard::default());
            let identity = identity(id);
            let served = OnceLock::new();
            let stopped = AtomicBool::new(true);
            let read = Fetch {
                link: Link(1),
                args: &Args::Context,
                identity: &identity,
                cancel: &stopped,
                registration: &served,
                limit: 1024,
            };
            assert!(host.fetch(&read).is_err(), "stopped before the desktop");
            let served = served.get().copied();
            assert_eq!(host.known_secrets(&identity, served), Some(Vec::new()));
            register(&current, &state, |_| Guard::default());
            assert_eq!(
                host.known_secrets(&identity, served),
                Some(Vec::new()),
                "nothing changed"
            );

            show(&mut state, "server-1");
            register(&current, &state, |_| Guard::default());
            assert_eq!(host.known_secrets(&identity, served), None);
            assert_eq!(host.current_secrets(&identity), None);
            show(&mut state, id);
            register(&current, &state, |_| Guard::default());
            assert_eq!(host.current_secrets(&identity), Some(Vec::new()));
            assert_eq!(
                host.known_secrets(&identity, served),
                None,
                "another opening"
            );
            state.connected = false;
            register(&current, &state, |_| Guard::default());
            assert_eq!(host.current_secrets(&identity), None);
        }

        /// The desktop's own mode says whether commands may run, each time anew. Read-only mode is
        /// reported and registered as such, and a change of it ends what was registered before,
        /// also in the same session and on the same connection.
        #[test]
        fn the_desktops_mode_decides_about_commands() {
            let id = "@mode";
            let mut state = opened_desktop(id);
            state.parked.clear();
            let changes = |state: &mut State| copilot_thread::connection_changes(state);
            let told = |read_write: bool| {
                [
                    Command::Local {
                        server: id.into(),
                        local: alice().in_mode(read_write),
                    },
                    Command::Connected {
                        server: id.into(),
                        generation: Some(4),
                        authenticated: Some(alice().identity(id)),
                    },
                ]
            };
            let current = Mutex::new(None);
            // Whether the place is registered to take commands, and its registration ended the
            // one before.
            let registered = |state: &State| {
                let before = {
                    let current: &Current = &current.lock().unwrap();
                    current.as_ref().map(|((.., local), _)| local.clone())
                };
                register(&current, state, |_| Guard::default());
                let current: &Current = &current.lock().unwrap();
                let ((.., local), _) = current.as_ref().unwrap();
                (local.takes_commands(), before.as_ref() != Some(local))
            };
            assert_eq!(changes(&mut state), told(true));
            assert_eq!(registered(&state), (true, true));
            assert_eq!(registered(&state), (true, false), "nothing changed");
            for read_write in [false, true, false] {
                state.local_desktop = Some(if read_write {
                    Desktop::Native
                } else {
                    Desktop::ReadOnlyHost
                });
                assert_eq!(changes(&mut state), told(read_write));
                assert!(changes(&mut state).is_empty(), "told once");
                assert_eq!(registered(&state), (read_write, true));
            }
            // Conversations and reads go on: it is connected, as the same place.
            assert_eq!(place(&state), Place::Computer);
            assert!(copilot_desktop::held(&state, &identity(id)));
            assert!(shown(&state, id).is_some_and(|local| !local.takes_commands()));
        }

        /// The context says which place it is and nothing that names it, and the panel's words
        /// follow the session shown.
        #[test]
        fn a_local_place_is_called_what_it_is() {
            let id = "@words";
            let mut state = opened_desktop(id);
            assert_eq!(place(&state), Place::Computer);
            assert_eq!(name(&state, id), "This computer");
            let message = |state: &State, server: &str, identity: &Identity| {
                copilot_desktop::message_context(state, server, identity)
            };
            let context = message(&state, id, &alice().identity(id)).unwrap();
            assert_eq!(context.place.as_deref(), Some("this computer"));
            assert!(!context.text().contains("alice"));
            assert_eq!(message(&state, "server-1", &alice().identity(id)), None);
            show(&mut state, "server-1");
            assert_eq!(place(&state), Place::Server);
            assert_eq!(message(&state, id, &alice().identity(id)), None);
        }

        /// A distribution is asked for every few seconds while it is shown, one question at a
        /// time, and its work ends when it stopped or nobody answers. Another opening starts over.
        #[test]
        fn a_stopped_distribution_ends_the_work_there() {
            let ubuntu = || Local::new(Site::Wsl("Ubuntu".into()), "{a}", 1000, "alice").unwrap();
            let start = Instant::now();
            let at = |seconds| start + std::time::Duration::from_secs(seconds);
            let never = |_: Local| -> mpsc::Receiver<bool> { panic!("not asked") };
            let mut watch = Watch::default();
            assert!(!watch.step(None, at(100), never), "none is shown");

            let shown = || Some((4, ubuntu()));
            assert!(!watch.step(shown(), at(100), never), "just opened");
            assert!(!watch.step(shown(), at(104), never));
            let (tell, answer) = mpsc::channel();
            assert!(!watch.step(shown(), at(105), |_| answer));
            assert!(!watch.step(shown(), at(120), never), "still asking");
            tell.send(true).unwrap();
            assert!(!watch.step(shown(), at(121), never), "it runs");
            let (tell, answer) = mpsc::channel();
            assert!(!watch.step(shown(), at(122), |_| answer));
            tell.send(false).unwrap();
            assert!(watch.step(shown(), at(123), never), "it stopped");

            // The answer about an earlier opening says nothing about this one.
            assert!(!watch.step(Some((5, ubuntu())), at(123), never));
            let (tell, answer) = mpsc::channel::<bool>();
            assert!(!watch.step(Some((5, ubuntu())), at(128), |_| answer));
            drop(tell);
            assert!(watch.step(Some((5, ubuntu())), at(129), never), "no answer");
        }

        /// Arcnix's own files, wherever this window keeps them, are on the list its reads and Ask
        /// Copilot share; the person's other files beside them are not.
        #[test]
        fn this_windows_own_files_are_guarded() {
            let root = tempfile::tempdir().unwrap();
            let home = root.path().join("portable");
            let store = ConfigStore::at(home.join("config.json"));
            let mut state = opened_desktop("@guard");
            state.config.settings.logging.directory = Some(root.path().join("logs"));
            let guard = guard(&store, &state);
            let never = |path: &str| guard.never_read(&root.path().join(path).to_string_lossy());
            for own in [
                "portable/config.json",
                "portable/apps/octos/journal",
                "logs/arcnix.log",
                "logs/arcnix.log.1",
            ] {
                assert!(never(own), "{own}");
            }
            assert!(!never("logs/other.log") && !never("notes.txt"));
        }

        /// A saved WSL profile opened directly has no identity from its settings, even with a host
        /// key trusted when it once connected over SSH.
        #[test]
        fn a_direct_distribution_never_uses_a_trusted_host_key() {
            let mut config = AppConfig::default();
            let profile = ServerProfile {
                id: "wsl-1".into(),
                host: "Ubuntu.wsl.localhost".into(),
                port: 22,
                username: "alice".into(),
                wsl_distribution: Some("Ubuntu".into()),
                wsl_use_ssh: true,
                ..ServerProfile::default()
            };
            let key = "SHA256:KioqKioqKioqKioqKioqKioqKioqKioqKioqKioqKio";
            config.trust_host(&profile.host, 22, key).unwrap();
            config.servers.push(profile);
            let mut state = State::new(config, String::new(), String::new());
            state.selected = Some("wsl-1".into());
            let available = state.config.available_servers().count() == 1;
            assert_eq!(selected(&state).is_some(), available, "over SSH, a server");
            state.config.servers[0].wsl_use_ssh = false;
            assert!(selected(&state).is_none());
        }
    }
}
