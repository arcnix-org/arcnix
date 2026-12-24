//! Server identity, and the tools every session registers (design: Server identity).
//!
//! A profile keeps its id when its host, port or username is edited, so the copilot binds to a
//! digest of the profile id, the normalized host, the port, the SSH username and the trusted
//! host-key fingerprint. Conversations and cards belong to that identity. An edit or a replaced
//! host key makes another identity: the earlier conversations are read-only while the server has
//! it.
//!
//! The identity is the digest and nothing else (slice 5 review 2). Editing the profile back to the
//! same id, address, account and host key is the earlier identity again: its conversations can be
//! resumed, because tools would again act as the same account on the same verified host.
//!
//! No server has copilot permissions of its own (owner decision, 2026-12-22): every trusted server
//! registers the same [`tools`], and the person decides when the copilot asks. Redacted metadata,
//! with accounts and paths concealed ([`super::names`]), is read without asking. Everything else
//! asks each time. What earlier versions saved per server (`copilot`, `copilot_commands`) is
//! ignored and left out of the next save: it never stands in for a decision.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::canonical::{canonical, digest};
use super::executor::ToolClass;
use crate::config::model::{AppConfig, ServerProfile};
use crate::config::store::host_key;

/// A server identity: a SHA-256 digest, hex, that never holds a secret.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Identity(String);

impl Identity {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The identity `fields` stand for. The first names the kind of identity and its version.
    pub(super) fn of(fields: &serde_json::Value) -> Self {
        Self(digest(&canonical(fields)))
    }

    /// An identity from its digest text, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_digest(digest: &str) -> Self {
        Self(digest.into())
    }
}

/// The identity of `profile`, or `None` while its host key has not been trusted: the copilot works
/// only with a server whose key Arcnix has verified.
pub fn identity(config: &AppConfig, profile: &ServerProfile) -> Option<Identity> {
    let fingerprint = config.trusted_fingerprint(&profile.host, profile.port)?;
    Some(authenticated(profile, fingerprint))
}

/// The identity an SSH connection authenticated: `profile` as it connected, at the host key it
/// verified. Reads go through a connection only while this equals the saved [`identity`], so a
/// connection made for another host, port, account or key never serves them.
pub fn authenticated(profile: &ServerProfile, fingerprint: &str) -> Identity {
    let fields = json!([
        "arcnix.server-identity.v1",
        profile.id,
        host_key(&profile.host),
        profile.port,
        profile.username,
        fingerprint,
    ]);
    Identity::of(&fields)
}

/// The host and SSH port of `profile` as the person approves them: whole, and the port always said.
/// An IPv6 address is in brackets, so the port cannot be read as a part of it.
pub fn address(profile: &ServerProfile) -> String {
    let host = profile.host.trim_start_matches('[').trim_end_matches(']');
    if host.contains(':') {
        format!("[{host}]:{}", profile.port)
    } else {
        format!("{host}:{}", profile.port)
    }
}

/// What a build lets the copilot ask for beyond reading: the desktop's `copilot-tasks`,
/// `copilot-commands` and `copilot-edits` features. None implies another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gates {
    /// Task proposals (M2a).
    pub tasks: bool,
    /// Commands (M2b).
    pub commands: bool,
    /// File edits (M2c).
    pub edits: bool,
}

/// The tools every session registers, and how each is gated (design: Tools), in a build with
/// `gates`.
///
/// Registering a tool authorizes nothing. Content is sent only from a card the person allowed, a
/// task starts only when the person starts it, and a command runs, or a file edit is saved, once,
/// on the person's approval of exactly it.
pub fn tools(gates: Gates) -> BTreeMap<String, ToolClass> {
    use ToolClass::{Change, Content, Draft, Metadata};
    let mut tools = BTreeMap::from(
        [
            ("arcnix.context.get", Metadata),
            ("arcnix.server.processes", Metadata),
            ("arcnix.server.services", Metadata),
            ("arcnix.server.service_status", Metadata),
            ("arcnix.server.disks", Metadata),
            ("arcnix.command.draft", Draft),
            // Real names and paths.
            ("arcnix.files.list", Content),
            ("arcnix.files.read", Content),
            ("arcnix.server.logs", Content),
            ("arcnix.terminal.read", Content),
        ]
        .map(|(name, class)| (name.to_owned(), class)),
    );
    if gates.tasks {
        tools.insert(TASK_TOOL.to_owned(), Draft);
    }
    if gates.commands {
        tools.insert(RUN_TOOL.to_owned(), Change);
    }
    if gates.edits {
        tools.insert(EDIT_TOOL.to_owned(), Change);
    }
    tools
}

/// The M2b tool: one command, run only after the person approved exactly it (design: Commands).
pub const RUN_TOOL: &str = "arcnix.server.run";

/// The M2c tool: an edit of one file, saved only after the person approved the exact change
/// (design: File edits).
pub const EDIT_TOOL: &str = "arcnix.files.edit";

/// The M2a tool: a task proposal for the person to review (design: Tools, catalog by phase).
pub const TASK_TOOL: &str = "arcnix.task.propose";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::copilot::executor::M1_TOOLS;

    fn fingerprint(byte: u8) -> String {
        use base64::Engine;
        format!(
            "SHA256:{}",
            base64::engine::general_purpose::STANDARD_NO_PAD.encode([byte; 32])
        )
    }

    fn setup() -> (AppConfig, ServerProfile) {
        let profile = ServerProfile {
            id: "server-1".into(),
            name: "Web".into(),
            host: "Web-01.Example.net".into(),
            port: 22,
            username: "deploy".into(),
            ..ServerProfile::default()
        };
        let mut config = AppConfig::default();
        config
            .trust_host(&profile.host, 22, &fingerprint(42))
            .unwrap();
        (config, profile)
    }

    /// The port is always said, and an IPv6 address never runs into it.
    #[test]
    fn an_address_names_the_host_and_the_port() {
        for (host, port, address) in [
            ("web.example.net", 22, "web.example.net:22"),
            ("192.0.2.7", 2222, "192.0.2.7:2222"),
            ("2001:db8::7", 22, "[2001:db8::7]:22"),
            ("[2001:db8::7]", 2222, "[2001:db8::7]:2222"),
        ] {
            let profile = ServerProfile {
                host: host.into(),
                port,
                ..Default::default()
            };
            assert_eq!(super::address(&profile), address);
        }
    }

    #[test]
    fn the_identity_follows_address_account_and_host_key_but_not_the_name() {
        let (mut config, profile) = setup();
        let first = identity(&config, &profile).unwrap();
        assert!(first.as_str().starts_with("sha256:") && first.as_str().len() == 71);
        let renamed = ServerProfile {
            name: "Renamed".into(),
            host: "web-01.example.net".into(),
            ..profile.clone()
        };
        assert_eq!(identity(&config, &renamed).as_ref(), Some(&first));

        for edited in [
            ServerProfile {
                id: "server-2".into(),
                ..profile.clone()
            },
            ServerProfile {
                username: "root".into(),
                ..profile.clone()
            },
        ] {
            assert_ne!(identity(&config, &edited).as_ref(), Some(&first));
        }
        // Another address has no trusted key until it is verified.
        for edited in [
            ServerProfile {
                host: "web-02.example.net".into(),
                ..profile.clone()
            },
            ServerProfile {
                port: 2222,
                ..profile.clone()
            },
        ] {
            assert_eq!(identity(&config, &edited), None);
            config
                .trust_host(&edited.host, edited.port, &fingerprint(42))
                .unwrap();
            let other = identity(&config, &edited).unwrap();
            assert_ne!(other, first);
        }
        // A replaced host key is a new identity.
        config
            .trust_host(&profile.host, 22, &fingerprint(43))
            .unwrap();
        assert_ne!(identity(&config, &profile).unwrap(), first);
    }

    /// Slice 5 review 2: A → B → A. The edited-back profile is identity A again.
    #[test]
    fn an_identity_edited_back_is_that_identity_again() {
        let (config, mut profile) = setup();
        let a = identity(&config, &profile).unwrap();
        profile.username = "root".into();
        assert_ne!(identity(&config, &profile).unwrap(), a);
        profile.username = "deploy".into();
        assert_eq!(identity(&config, &profile), Some(a));
    }

    /// Everything is there from the start, and what holds real names, paths, files, logs or
    /// terminal text asks. The build's gates add one tool each, and change no other.
    #[test]
    fn every_tool_is_registered_and_gated_by_what_it_reveals() {
        use ToolClass::{Change, Content, Draft, Metadata};
        let base = tools(Gates::default());
        let mut all = M1_TOOLS.to_vec();
        all.sort_unstable();
        assert_eq!(base.keys().map(String::as_str).collect::<Vec<_>>(), all);
        let of = |class| -> Vec<&str> {
            let of_class = base.iter().filter(|(_, c)| **c == class);
            of_class.map(|(name, _)| name.as_str()).collect()
        };
        assert_eq!(
            of(Content),
            [
                "arcnix.files.list",
                "arcnix.files.read",
                "arcnix.server.logs",
                "arcnix.terminal.read"
            ]
        );
        assert_eq!(of(Draft), ["arcnix.command.draft"]);
        assert_eq!(of(Metadata).len(), 5);
        assert!(of(Change).is_empty());
        for bits in 1..8u8 {
            let gates = Gates {
                tasks: bits & 1 != 0,
                commands: bits & 2 != 0,
                edits: bits & 4 != 0,
            };
            let mut gated = tools(gates);
            assert_eq!(gated.remove(TASK_TOOL), gates.tasks.then_some(Draft));
            assert_eq!(gated.remove(RUN_TOOL), gates.commands.then_some(Change));
            assert_eq!(gated.remove(EDIT_TOOL), gates.edits.then_some(Change));
            assert_eq!(gated, base);
        }
    }

    /// The copilot settings earlier versions saved for a server, whatever they say and also when
    /// this version could not read them, neither stop the configuration from loading nor say
    /// anything about the server. The next save leaves them out and keeps the rest.
    #[test]
    fn what_earlier_versions_saved_is_ignored_and_left_out() {
        use crate::config::store::ConfigStore;
        let (mut config, profile) = setup();
        let first = identity(&config, &profile).unwrap();
        config.upsert_server(profile).unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.json");
        let store = ConfigStore::at(path.clone());
        store.save(&config).unwrap();
        let clean = std::fs::read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&clean).contains("copilot"));

        let set = |level: &str, names: bool| json!({"identity": first, "level": level, "send_names": names});
        let grant = json!({"identity": first, "id": "00ff"});
        for (copilot, commands) in [
            (set("off", false), None),
            (set("metadata_only", true), None),
            (set("ask_before_content", true), Some(grant.clone())),
            (set("ask_before_changes", false), Some(grant)),
            (json!({"level": "unheard_of", "more": 1}), Some(json!(true))),
            (json!("broken"), Some(json!([]))),
        ] {
            let mut document: serde_json::Value = serde_json::from_slice(&clean).unwrap();
            let server = &mut document["config"]["servers"][0];
            server["copilot"] = copilot.clone();
            if let Some(commands) = commands {
                server["copilot_commands"] = commands;
            }
            std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
            let store = ConfigStore::at(path.clone());
            let loaded = store.load().unwrap();
            assert_eq!(loaded, config, "{copilot}");
            store.save(&loaded).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), clean, "{copilot}");
        }
    }

    /// The identity of a saved server is what earlier versions kept with its conversations: a
    /// change here would make every one of them read-only.
    #[test]
    fn a_servers_identity_is_the_one_earlier_versions_kept() {
        let profile = ServerProfile {
            id: "server-1".into(),
            host: "Web-01.example.net".into(),
            port: 2222,
            username: "deploy".into(),
            ..ServerProfile::default()
        };
        assert_eq!(
            authenticated(&profile, "SHA256:key").as_str(),
            "sha256:e8c584b639665e93b994d9ba4a25f9e1e2e7bde4ec86f47e0fc5f85b20e83dc2"
        );
    }
}
