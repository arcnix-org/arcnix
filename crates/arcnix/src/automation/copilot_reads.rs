//! The copilot's reads of connected servers, behind one switch.
//!
//! [`SERVER_READS`] is on exactly in Copilot Preview builds (the `copilot-preview` feature),
//! as the owner approved on Dec 17, 2026, with synthetic credentials and loopback fixtures until
//! R-1 passes. Default builds, which show no copilot, keep it off.
//!
//! **Off:** the desktop makes no reader and copies no secret, and every server read is answered
//! that reading servers is not available yet.
//!
//! **On:** when the SSH worker authenticates a server, it registers an [`SshOpener`] for that
//! connection: the profile as connected, the host key it verified, the secret it used and its
//! epoch, which is the SSH generation the copilot is told. The copilot's reader threads open their
//! own sessions through it. The registration lives with the worker's connection: when the
//! connection ends, for whatever reason, the opener of that epoch is forgotten, and with it the
//! secret. The context and terminal tools are answered by the UI instead, through
//! [`super::copilot_desktop`], behind the same switch, bound like server reads to the
//! registration live when they were asked: a result is redacted with that registration's secrets,
//! and is not sent once it is gone, even before the copilot hears that the connection ended. No
//! sudo password is held: Arcnix asks for
//! one for each action and never keeps it, so the login secret is the only one the copilot's
//! redaction is given.

use std::sync::{Arc, OnceLock};

use arcnix_core::automation::copilot::args::Args;
use arcnix_core::automation::copilot::executor::{self, Link, ToolHost};
use arcnix_core::automation::copilot::local_reads::LocalOpener;
use arcnix_core::automation::copilot::server_reads::{Connect, ServerReads, SshOpener};
use arcnix_core::config::model::ServerProfile;
use serde_json::Value;

/// Whether the copilot reads servers: only in builds that show it. A default build registers no
/// opener and keeps no copy of a login secret.
pub(crate) const SERVER_READS: bool = super::COPILOT_PREVIEW;

fn readers() -> &'static Arc<ServerReads> {
    static READERS: OnceLock<Arc<ServerReads>> = OnceLock::new();
    READERS.get_or_init(Arc::default)
}

/// The reads of local places (M3b), apart from the servers': neither host has the other's openers.
fn local_readers() -> &'static Arc<ServerReads<LocalOpener>> {
    static READERS: OnceLock<Arc<ServerReads<LocalOpener>>> = OnceLock::new();
    READERS.get_or_init(Arc::default)
}

/// Registers the opener of the local place shown now.
pub(crate) fn register_local(opener: LocalOpener) -> Registration<LocalOpener> {
    let readers = Arc::clone(local_readers());
    let server = opener.identity().server;
    Registration {
        number: readers.connected(opener),
        readers,
        server,
    }
}

/// A server connection's opener, forgotten when this is dropped with the connection.
pub(crate) struct Registration<C: Connect = SshOpener> {
    readers: Arc<ServerReads<C>>,
    server: String,
    number: u64,
}

impl<C: Connect> Drop for Registration<C> {
    fn drop(&mut self) {
        // Only this one: a later connection's opener stays, even at the same epoch.
        self.readers.forget(&self.server, self.number);
    }
}

/// Registers the opener of a connection the worker just authenticated, if server reads are on.
pub(crate) fn connected(
    profile: &ServerProfile,
    fingerprint: &str,
    secret: &str,
    epoch: u64,
) -> Option<Registration> {
    register(SERVER_READS, readers(), profile, fingerprint, secret, epoch)
}

fn register(
    enabled: bool,
    readers: &Arc<ServerReads>,
    profile: &ServerProfile,
    fingerprint: &str,
    secret: &str,
    epoch: u64,
) -> Option<Registration> {
    if !enabled {
        return None;
    }
    let number = readers.connected(SshOpener::new(profile, fingerprint, secret, epoch));
    Some(Registration {
        readers: Arc::clone(readers),
        server: profile.id.clone(),
        number,
    })
}

/// The servers the copilot could read now, and at which epoch.
#[cfg(test)]
pub(crate) fn connections() -> Vec<(String, Option<u64>)> {
    readers().connections()
}

/// The copilot's tool host: the server readers if they are on, otherwise one that reads nothing.
pub(crate) fn tool_host() -> Arc<Reads> {
    Arc::new(if SERVER_READS {
        Reads::On {
            servers: Arc::clone(readers()),
            locals: Arc::clone(local_readers()),
        }
    } else {
        Reads::Off
    })
}

pub(crate) enum Reads {
    /// Every read fails, and no secret is known.
    Off,
    On {
        servers: Arc<ServerReads>,
        locals: Arc<ServerReads<LocalOpener>>,
    },
}

/// Whether `identity` is the local place registered now. Its identity is no server's (see
/// `locals`), so whatever this says no is the servers' to answer or refuse.
fn local(locals: &ServerReads<LocalOpener>, identity: &executor::Identity) -> bool {
    locals.current_secrets(identity).is_some()
}

impl ToolHost for Reads {
    fn fetch(&self, read: &executor::Fetch<'_>) -> Result<Value, String> {
        match self {
            Self::Off => Err("Reading servers is not available yet.".into()),
            Self::On { servers, locals } => {
                let local = local(locals, read.identity);
                if !matches!(read.args, Args::Context | Args::Terminal { .. }) {
                    return if local {
                        locals.fetch(read)
                    } else {
                        servers.fetch(read)
                    };
                }
                if local {
                    locals.bind(read)?;
                } else {
                    servers.bind(read)?;
                }
                super::copilot_desktop::desktop().ask(read)
            }
        }
    }
    fn terminal_tabs(&self, identity: &executor::Identity) -> Vec<String> {
        match self {
            Self::Off => Vec::new(),
            Self::On { .. } => super::copilot_desktop::desktop().terminal_tabs(identity),
        }
    }
    fn known_secrets(
        &self,
        identity: &executor::Identity,
        registration: Option<u64>,
    ) -> Option<Vec<String>> {
        match self {
            Self::Off => None,
            Self::On { servers, locals } if local(locals, identity) => {
                debug_assert!(servers.current_secrets(identity).is_none());
                locals.known_secrets(identity, registration)
            }
            Self::On { servers, .. } => servers.known_secrets(identity, registration),
        }
    }
    fn current_secrets(&self, identity: &executor::Identity) -> Option<Vec<String>> {
        match self {
            Self::Off => None,
            Self::On { servers, locals } => locals
                .current_secrets(identity)
                .or_else(|| servers.current_secrets(identity)),
        }
    }
    fn close(&self, link: Link, identity: &executor::Identity) {
        // A link's number is its own, whichever host it is for.
        if let Self::On { servers, locals } = self {
            servers.close(link, identity);
            locals.close(link, identity);
        }
    }
    fn asks_again(&self, identity: &executor::Identity) -> bool {
        match self {
            Self::Off => false,
            // What nothing serves any more is asked for too, and then is not there.
            Self::On { locals, .. } => {
                locals.asks_again(identity) || self.current_secrets(identity).is_none()
            }
        }
    }
    fn still_there(&self, identity: &executor::Identity) -> bool {
        match self {
            Self::Off => false,
            Self::On { servers, locals } => {
                locals.still_there(identity) || servers.still_there(identity)
            }
        }
    }
    fn inspect(
        &self,
        card: &executor::RunCard,
    ) -> Result<arcnix_core::files::text_files::Version, executor::Kind> {
        match self {
            Self::Off => Err(executor::Kind::NotConnected),
            // No file of a local place is edited, so only servers are asked.
            Self::On { servers, .. } => servers.inspect(card),
        }
    }
    fn run(&self, run: &executor::Run<'_>) -> (executor::RunEnd, executor::Output) {
        match self {
            Self::Off => (
                executor::RunEnd::Refused(executor::Kind::NotRun),
                executor::Output::default(),
            ),
            // A place left since is no longer there, and the servers do not know it.
            Self::On { servers, locals } => {
                if local(locals, run.identity()) {
                    locals.run(run)
                } else {
                    servers.run(run)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicBool;

    use arcnix_core::automation::copilot::server_reads::Connect;

    use super::*;

    fn profile(id: &str) -> ServerProfile {
        ServerProfile {
            id: id.into(),
            host: "web-01.example.net".into(),
            port: 22,
            username: "deploy".into(),
            ..ServerProfile::default()
        }
    }

    fn identity() -> executor::Identity {
        executor::Identity {
            server: "a".into(),
            account: "deploy".into(),
            ssh_generation: Some(1),
            authenticated: None,
        }
    }

    /// Off, in either build: nothing is registered, nothing read, and no secret known.
    #[test]
    fn the_off_path_registers_and_reads_nothing() {
        let own = Arc::new(ServerReads::default());
        let registered = register(false, &own, &profile("a"), "SHA256:x", "s3cret", 1);
        assert!(registered.is_none());
        assert!(own.connections().is_empty());
        let identity = identity();
        let read = executor::Fetch {
            link: Link(1),
            args: &Args::Processes,
            identity: &identity,
            cancel: &AtomicBool::new(false),
            registration: &OnceLock::new(),
            limit: 1024,
        };
        assert!(Reads::Off.fetch(&read).is_err());
        assert!(Reads::Off.known_secrets(&identity, None).is_none());
        assert!(Reads::Off.current_secrets(&identity).is_none());
        assert!(Reads::Off.terminal_tabs(&identity).is_empty());
    }

    /// A default build, which shows no copilot, never reads servers: an authenticated connection
    /// registers nothing, and the host is off.
    #[cfg(not(feature = "copilot-preview"))]
    #[test]
    fn a_default_build_never_reads_servers() {
        const { assert!(!SERVER_READS, "only Copilot Preview reads servers") };
        assert!(connected(&profile("a"), "SHA256:x", "s3cret", 1).is_none());
        assert!(readers().connections().is_empty());
        assert!(matches!(*tool_host(), Reads::Off));
    }

    /// Copilot Preview reads servers (owner approval, Dec 17, 2026). The worker's loopback test
    /// reads through it for real, and checks the refusal once the connection is lost.
    #[cfg(feature = "copilot-preview")]
    #[test]
    fn the_preview_reads_servers() {
        const { assert!(SERVER_READS, "Copilot Preview reads servers") };
        assert!(matches!(*tool_host(), Reads::On { .. }));
    }

    /// On: a connection's opener lives as long as its registration, and a late end of an older
    /// connection leaves its replacement's.
    #[test]
    fn on_an_opener_lives_with_its_connection() {
        let readers = Arc::new(ServerReads::default());
        let first = register(true, &readers, &profile("a"), "SHA256:x", "s3cret", 1).unwrap();
        assert_eq!(readers.connections(), [("a".to_owned(), Some(1))]);
        let second = register(true, &readers, &profile("a"), "SHA256:x", "s3cret", 2).unwrap();
        drop(first);
        assert_eq!(
            readers.connections(),
            [("a".to_owned(), Some(2))],
            "replacement kept"
        );
        drop(second);
        assert!(readers.connections().is_empty());
    }

    /// Review 3, P1: a desktop read (context, terminals) is bound to the registration live when it
    /// was asked. Once that connection ends, or another login replaces it at the same epoch, its
    /// result has no secrets to be redacted with, and is not sent, even before the copilot hears.
    #[test]
    fn desktop_reads_are_bound_to_the_live_registration() {
        let readers = Arc::new(ServerReads::default());
        let host = Reads::On {
            servers: Arc::clone(&readers),
            locals: Arc::default(),
        };
        let identity = SshOpener::new(&profile("a"), "SHA256:x", "s3cret", 1).identity();
        let stopped = AtomicBool::new(true);
        let fetch = |registration| executor::Fetch {
            link: Link(1),
            args: &Args::Context,
            identity: &identity,
            cancel: &stopped,
            registration,
            limit: 1024,
        };
        let unbound = OnceLock::new();
        assert!(host.fetch(&fetch(&unbound)).is_err());
        assert!(unbound.get().is_none(), "not connected: nothing to bind");

        let registration = register(true, &readers, &profile("a"), "SHA256:x", "s3cret", 1);
        let served = OnceLock::new();
        assert!(
            host.fetch(&fetch(&served)).is_err(),
            "stopped before the UI"
        );
        let served = served.get().copied();
        assert!(served.is_some());
        assert_eq!(
            host.known_secrets(&identity, served),
            Some(vec!["s3cret".to_owned()])
        );
        drop(registration);
        assert_eq!(host.known_secrets(&identity, served), None, "ended");

        let served = OnceLock::new();
        let first = register(true, &readers, &profile("a"), "SHA256:x", "s3cret", 1);
        assert!(host.fetch(&fetch(&served)).is_err());
        let again = register(
            true,
            &readers,
            &profile("a"),
            "SHA256:x",
            "second-s3cret",
            1,
        );
        assert_eq!(
            host.known_secrets(&identity, served.get().copied()),
            None,
            "replaced at the same epoch"
        );
        drop(first);
        assert_eq!(readers.connections(), [("a".to_owned(), Some(1))], "kept");
        drop(again);
    }

    /// M3b review: the desktop's host passes on that a distribution is asked for again before an
    /// allowed card is sent, and its answer. A server and this computer need no question while
    /// they are connected; what nothing serves any more is refused.
    #[test]
    fn a_distribution_is_asked_for_again_through_the_host() {
        use arcnix_core::automation::copilot::locals::{Local, Site};
        let locals = Arc::<ServerReads<LocalOpener>>::default();
        let servers = Arc::new(ServerReads::default());
        let host = Reads::On {
            servers: Arc::clone(&servers),
            locals: Arc::clone(&locals),
        };
        let open = |site| {
            let local = Local::new(site, "{id-1}", 1000, "alice").unwrap();
            let opener = LocalOpener::new("place", local, 1, Arc::default());
            let identity = opener.identity();
            locals.connected(opener);
            identity
        };
        let computer = open(Site::Computer);
        assert!(!host.asks_again(&computer) && host.still_there(&computer));
        // No such distribution runs where the tests do.
        let distribution = open(Site::Wsl("arcnix-test-none".into()));
        assert!(host.asks_again(&distribution) && !host.still_there(&distribution));
        assert!(host.asks_again(&computer) && !host.still_there(&computer));

        let server = SshOpener::new(&profile("a"), "SHA256:x", "s3cret", 1).identity();
        assert!(host.asks_again(&server) && !host.still_there(&server));
        let registration = register(true, &servers, &profile("a"), "SHA256:x", "s3cret", 1);
        assert!(!host.asks_again(&server) && host.still_there(&server));
        drop(registration);
    }

    /// R-2 review 3, F1: the desktop's host passes on the secrets of the connection live now, which
    /// a message's context block is redacted with: none while there is no connection (the block is
    /// then left out), and those of a replacement once it replaces the first.
    #[test]
    fn the_host_gives_the_live_connections_secrets() {
        let readers = Arc::new(ServerReads::default());
        let host = Reads::On {
            servers: Arc::clone(&readers),
            locals: Arc::default(),
        };
        let identity = SshOpener::new(&profile("a"), "SHA256:x", "s3cret", 1).identity();
        assert_eq!(host.current_secrets(&identity), None, "not connected");
        let first = register(true, &readers, &profile("a"), "SHA256:x", "s3cret", 1);
        assert_eq!(
            host.current_secrets(&identity),
            Some(vec!["s3cret".to_owned()])
        );
        let again = register(
            true,
            &readers,
            &profile("a"),
            "SHA256:x",
            "second-s3cret",
            1,
        );
        drop(first);
        assert_eq!(
            host.current_secrets(&identity),
            Some(vec!["second-s3cret".to_owned()]),
            "replaced"
        );
        drop(again);
        assert_eq!(host.current_secrets(&identity), None, "ended");
    }
}
