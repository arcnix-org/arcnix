//! The copilot's reads of connected servers, behind one switch.
//!
//! **Off** ([`SERVER_READS`] is false, as in every build until the owner approves real reads):
//! the desktop makes no reader and copies no secret, and every server read is answered that
//! reading servers is not available yet.
//!
//! **On:** when the SSH worker authenticates a server, it registers an [`SshOpener`] for that
//! connection: the profile as connected, the host key it verified, the secret it used and its
//! epoch, which is the SSH generation the copilot is told. The copilot's reader threads open their
//! own sessions through it. The registration lives with the worker's connection: when the
//! connection ends, for whatever reason, the opener of that epoch is forgotten, and with it the
//! secret. The context and terminal tools are answered by the UI instead, through
//! [`super::copilot_desktop`], behind the same switch. No sudo password is held: Arcnix asks for
//! one for each action and never keeps it, so the login secret is the only one the copilot's
//! redaction is given.

use std::sync::{Arc, OnceLock};

use arcnix_core::automation::copilot::args::Args;
use arcnix_core::automation::copilot::executor::{self, Link, ToolHost};
use arcnix_core::automation::copilot::server_reads::{ServerReads, SshOpener};
use arcnix_core::config::model::ServerProfile;
use serde_json::Value;

/// Whether the copilot reads servers. Off until the owner approves real reads.
pub(crate) const SERVER_READS: bool = false;

fn readers() -> &'static Arc<ServerReads> {
    static READERS: OnceLock<Arc<ServerReads>> = OnceLock::new();
    READERS.get_or_init(Arc::default)
}

/// A server connection's opener, forgotten when this is dropped with the connection.
pub(crate) struct Registration {
    readers: Arc<ServerReads>,
    server: String,
    epoch: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        // Only this epoch's: a later connection's opener stays.
        self.readers.disconnected(&self.server, self.epoch);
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
    readers.connected(SshOpener::new(profile, fingerprint, secret, epoch));
    Some(Registration {
        readers: Arc::clone(readers),
        server: profile.id.clone(),
        epoch,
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
        Reads::On(Arc::clone(readers()))
    } else {
        Reads::Off
    })
}

pub(crate) enum Reads {
    /// Every read fails, and no secret is known.
    Off,
    On(Arc<ServerReads>),
}

impl ToolHost for Reads {
    fn fetch(&self, read: &executor::Fetch<'_>) -> Result<Value, String> {
        match self {
            Self::Off => Err("Reading servers is not available yet.".into()),
            Self::On(_) if matches!(read.args, Args::Context | Args::Terminal { .. }) => {
                super::copilot_desktop::desktop().ask(read)
            }
            Self::On(readers) => readers.fetch(read),
        }
    }
    fn terminal_tabs(&self, identity: &executor::Identity) -> Vec<String> {
        match self {
            Self::Off => Vec::new(),
            Self::On(_) => super::copilot_desktop::desktop().terminal_tabs(identity),
        }
    }
    fn known_secrets(&self, identity: &executor::Identity) -> Vec<String> {
        match self {
            Self::Off => Vec::new(),
            Self::On(readers) => readers.known_secrets(identity),
        }
    }
    fn close(&self, link: Link, identity: &executor::Identity) {
        if let Self::On(readers) = self {
            readers.close(link, identity);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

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

    /// Off, as built: an authenticated connection registers nothing, and the copilot's host reads
    /// nothing and knows no secret.
    #[test]
    fn off_nothing_is_registered_and_nothing_read() {
        const {
            assert!(
                !SERVER_READS,
                "real reads stay off until the owner approves them"
            )
        };
        let own = Arc::new(ServerReads::default());
        let registered = register(false, &own, &profile("a"), "SHA256:x", "s3cret", 1);
        assert!(registered.is_none());
        assert!(own.connections().is_empty());
        assert!(connected(&profile("a"), "SHA256:x", "s3cret", 1).is_none());
        assert!(readers().connections().is_empty());

        let host = tool_host();
        assert!(matches!(*host, Reads::Off));
        let identity = executor::Identity {
            server: "a".into(),
            account: "deploy".into(),
            ssh_generation: Some(1),
            authenticated: None,
        };
        let read = executor::Fetch {
            link: Link(1),
            args: &Args::Processes,
            identity: &identity,
            cancel: &AtomicBool::new(false),
            limit: 1024,
        };
        assert!(host.fetch(&read).is_err());
        assert!(host.known_secrets(&identity).is_empty());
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
}
