//! Server identity and per-server permissions (design: Server identity, Per-server permissions).
//!
//! A profile keeps its id when its host, port or username is edited, so the copilot binds to a
//! digest of the profile id, the normalized host, the port, the SSH username and the trusted
//! host-key fingerprint. Conversations, cards and permissions belong to that identity. An edit or
//! a replaced host key makes another identity: the earlier conversations are read-only while the
//! server has it, and the permissions are the defaults.
//!
//! The identity is the digest and nothing else (slice 5 review 2). Editing the profile back to the
//! same id, address, account and host key is the earlier identity again: its conversations can be
//! resumed, because tools would again act as the same account on the same verified host. Its saved
//! permissions apply again too, unless permissions were saved for another identity in between: a
//! profile keeps one set, for the identity it was last set for.
//!
//! The permission level decides which tools a session registers. Lowering it registers the smaller
//! set; the executor answers open cards that no longer hold and refuses calls to excluded tools
//! (`not_permitted`), also within the running turn.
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
    Identity(digest(&canonical(&fields)))
}

/// A server's copilot permission level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// No tools; the panel explains how to turn the copilot on.
    Off,
    /// Structured metadata tools and command drafts.
    MetadataOnly,
    /// Plus the content tools, each asking before it sends.
    #[default]
    AskBeforeContent,
    /// Plus task proposals (M2a): the copilot may prepare a task for the person to review in the
    /// task dialog. Nothing runs until the person starts it. Only builds with changes enabled
    /// offer it; elsewhere it holds as [`Level::AskBeforeContent`] (see [`Permission::within`]).
    AskBeforeChanges,
}

/// A server's copilot settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Permission {
    pub level: Level,
    /// Send names and paths automatically. Off by default (owner decision 5, Dec 18): a new
    /// profile, a server without saved settings and a server whose identity changed all start
    /// off. Off, the context block and tool responses replace them, and `arcnix.files.list` asks
    /// like content.
    pub send_names: bool,
}

impl Permission {
    /// The permission as a build applies it: without changes enabled (the `copilot-tasks`
    /// feature), "Ask before changes" holds as "Ask before reading content", so no build without
    /// M2a ever registers a change tool, whatever a newer build saved.
    pub fn within(self, changes: bool) -> Self {
        Self {
            level: if self.level == Level::AskBeforeChanges && !changes {
                Level::AskBeforeContent
            } else {
                self.level
            },
            ..self
        }
    }
}

impl Default for Permission {
    fn default() -> Self {
        Self {
            level: Level::AskBeforeContent,
            send_names: false,
        }
    }
}

/// A server's saved copilot settings, with the identity they were set for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerCopilot {
    identity: Identity,
    level: Level,
    send_names: bool,
}

/// The settings that hold for `profile` at `identity`: those saved for that identity, or the
/// defaults once the identity has changed.
pub fn permission(profile: &ServerProfile, identity: &Identity) -> Permission {
    match &profile.copilot {
        Some(saved) if saved.identity == *identity => Permission {
            level: saved.level,
            send_names: saved.send_names,
        },
        _ => Permission::default(),
    }
}

/// Saves `permission` for `profile` at `identity`.
pub fn set_permission(profile: &mut ServerProfile, identity: &Identity, permission: Permission) {
    profile.copilot = Some(ServerCopilot {
        identity: identity.clone(),
        level: permission.level,
        send_names: permission.send_names,
    });
}

/// Whether a session registered `tools` with names and paths sent automatically: exactly when
/// `arcnix.files.list` is metadata (see [`tools`]). Off, its automatic responses are concealed
/// ([`super::names`]).
pub fn names_sent(tools: &BTreeMap<String, ToolClass>) -> bool {
    tools.get("arcnix.files.list") == Some(&ToolClass::Metadata)
}

/// The tools a session registers under `permission`, and how each is gated (design: Tools).
pub fn tools(permission: Permission) -> BTreeMap<String, ToolClass> {
    use ToolClass::{Content, Draft, Metadata};
    let mut tools = BTreeMap::new();
    if permission.level == Level::Off {
        return tools;
    }
    for name in [
        "arcnix.context.get",
        "arcnix.server.processes",
        "arcnix.server.services",
        "arcnix.server.service_status",
        "arcnix.server.disks",
    ] {
        tools.insert(name.to_owned(), Metadata);
    }
    tools.insert("arcnix.command.draft".to_owned(), Draft);
    // Names and paths: metadata while they are sent automatically, content otherwise.
    let listing = if permission.send_names {
        Some(Metadata)
    } else {
        (permission.level >= Level::AskBeforeContent).then_some(Content)
    };
    if let Some(class) = listing {
        tools.insert("arcnix.files.list".to_owned(), class);
    }
    if permission.level >= Level::AskBeforeContent {
        for name in [
            "arcnix.server.logs",
            "arcnix.files.read",
            "arcnix.terminal.read",
        ] {
            tools.insert(name.to_owned(), Content);
        }
    }
    if permission.level == Level::AskBeforeChanges {
        tools.insert(TASK_TOOL.to_owned(), Draft);
    }
    tools
}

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

    /// The registration says whether names are sent, for every permission.
    #[test]
    fn the_registered_tools_say_whether_names_are_sent() {
        for level in [Level::Off, Level::MetadataOnly, Level::AskBeforeContent] {
            for send_names in [false, true] {
                let tools = tools(Permission { level, send_names });
                let expected = send_names && level != Level::Off;
                assert_eq!(names_sent(&tools), expected, "{level:?} {send_names}");
            }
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

    #[test]
    fn permissions_belong_to_the_identity_they_were_set_for() {
        let (mut config, mut profile) = setup();
        let first = identity(&config, &profile).unwrap();
        assert_eq!(permission(&profile, &first), Permission::default());
        let lowered = Permission {
            level: Level::MetadataOnly,
            send_names: false,
        };
        set_permission(&mut profile, &first, lowered);
        assert_eq!(permission(&profile, &first), lowered);

        // Saved and read back with the configuration.
        let saved: ServerProfile =
            serde_json::from_str(&serde_json::to_string(&profile).unwrap()).unwrap();
        assert_eq!(permission(&saved, &first), lowered);

        config
            .trust_host(&profile.host, 22, &fingerprint(43))
            .unwrap();
        let replaced = identity(&config, &profile).unwrap();
        assert_eq!(permission(&profile, &replaced), Permission::default());
        assert_eq!(
            serde_json::to_value(ServerProfile::default()).unwrap()["copilot"],
            serde_json::Value::Null,
            "nothing is saved for a server never set"
        );
    }

    /// Owner decision 5 (Dec 18): names and paths are off until the person turns them on, for a
    /// server never set and for a new identity, while a saved opt-in holds for its identity.
    #[test]
    fn names_and_paths_are_off_until_turned_on_for_the_identity() {
        let (mut config, mut profile) = setup();
        let first = identity(&config, &profile).unwrap();
        let default = permission(&profile, &first);
        assert_eq!(default.level, Level::AskBeforeContent);
        assert!(!default.send_names);
        assert!(!names_sent(&tools(default)));
        assert_eq!(tools(default)["arcnix.files.list"], ToolClass::Content);

        let opted_in = Permission {
            send_names: true,
            ..default
        };
        set_permission(&mut profile, &first, opted_in);
        let saved: ServerProfile =
            serde_json::from_str(&serde_json::to_string(&profile).unwrap()).unwrap();
        assert_eq!(
            permission(&saved, &first),
            opted_in,
            "the saved choice holds"
        );
        assert!(names_sent(&tools(permission(&saved, &first))));

        config
            .trust_host(&profile.host, 22, &fingerprint(43))
            .unwrap();
        let replaced = identity(&config, &profile).unwrap();
        assert!(
            !permission(&saved, &replaced).send_names,
            "a new identity starts off"
        );
    }

    /// Slice 5 review 2: A → B → A. The edited-back profile is identity A again.
    #[test]
    fn an_identity_edited_back_is_that_identity_again() {
        let (config, mut profile) = setup();
        let a = identity(&config, &profile).unwrap();
        let metadata = Permission {
            level: Level::MetadataOnly,
            send_names: false,
        };
        set_permission(&mut profile, &a, metadata);

        profile.username = "root".into();
        let b = identity(&config, &profile).unwrap();
        assert_ne!(b, a);
        assert_eq!(permission(&profile, &b), Permission::default());

        profile.username = "deploy".into();
        assert_eq!(identity(&config, &profile).as_ref(), Some(&a));
        assert_eq!(permission(&profile, &a), metadata, "nothing was set for B");

        // Settings saved for B replace A's: back at A, the defaults hold.
        let off = Permission {
            level: Level::Off,
            send_names: false,
        };
        set_permission(&mut profile, &b, off);
        assert_eq!(permission(&profile, &b), off);
        assert_eq!(permission(&profile, &a), Permission::default());
    }

    #[test]
    fn each_level_registers_its_own_tools() {
        let at = |level, send_names| tools(Permission { level, send_names });
        assert!(at(Level::Off, true).is_empty());
        assert!(at(Level::Off, false).is_empty());

        let metadata = at(Level::MetadataOnly, true);
        assert!(metadata.values().all(|class| *class != ToolClass::Content));
        assert_eq!(metadata["arcnix.files.list"], ToolClass::Metadata);
        assert_eq!(metadata["arcnix.command.draft"], ToolClass::Draft);
        assert!(!metadata.contains_key("arcnix.files.read"));
        // Without names and paths, listing a folder asks like content, which this level excludes.
        assert!(!at(Level::MetadataOnly, false).contains_key("arcnix.files.list"));

        let full = at(Level::AskBeforeContent, true);
        assert_eq!(
            full.keys().map(String::as_str).collect::<Vec<_>>(),
            {
                let mut all = M1_TOOLS.to_vec();
                all.sort_unstable();
                all
            },
            "the default registers every M1 tool"
        );
        for content in [
            "arcnix.server.logs",
            "arcnix.files.read",
            "arcnix.terminal.read",
        ] {
            assert_eq!(full[content], ToolClass::Content);
        }
        assert_eq!(full["arcnix.files.list"], ToolClass::Metadata);
        assert_eq!(
            at(Level::AskBeforeContent, false)["arcnix.files.list"],
            ToolClass::Content
        );
        // A lower level never registers a tool a higher one does not.
        for send_names in [true, false] {
            let (low, high) = (
                at(Level::MetadataOnly, send_names),
                at(Level::AskBeforeContent, send_names),
            );
            assert!(low.keys().all(|name| high.contains_key(name)));
        }
    }

    /// "Ask before changes" registers exactly the default's tools plus the task proposal, a
    /// draft; no other level registers it.
    #[test]
    fn only_ask_before_changes_registers_task_proposals() {
        for send_names in [false, true] {
            let at = |level| tools(Permission { level, send_names });
            let changes = at(Level::AskBeforeChanges);
            assert_eq!(changes[TASK_TOOL], ToolClass::Draft);
            let mut without = changes.clone();
            without.remove(TASK_TOOL);
            assert_eq!(without, at(Level::AskBeforeContent), "{send_names}");
            for level in [Level::Off, Level::MetadataOnly, Level::AskBeforeContent] {
                assert!(!at(level).contains_key(TASK_TOOL), "{level:?}");
            }
            assert_eq!(names_sent(&changes), send_names);
        }
        assert_eq!(Permission::default().level, Level::AskBeforeContent);
        assert!(!Permission::default().send_names);
    }

    /// Without changes enabled, a saved "Ask before changes" holds as the default level, keeping
    /// its names switch; every other level is unchanged either way.
    #[test]
    fn a_build_without_changes_never_registers_them() {
        for send_names in [false, true] {
            let saved = Permission {
                level: Level::AskBeforeChanges,
                send_names,
            };
            assert_eq!(
                saved.within(false),
                Permission {
                    level: Level::AskBeforeContent,
                    send_names
                }
            );
            assert!(!tools(saved.within(false)).contains_key(TASK_TOOL));
            assert_eq!(saved.within(true), saved);
            for level in [Level::Off, Level::MetadataOnly, Level::AskBeforeContent] {
                let other = Permission { level, send_names };
                assert_eq!(other.within(false), other);
                assert_eq!(other.within(true), other);
            }
        }
    }

    /// The level saves as `ask_before_changes` and reads back for its identity only.
    #[test]
    fn ask_before_changes_is_saved_per_identity() {
        let (config, mut profile) = setup();
        let identity = identity(&config, &profile).unwrap();
        let changes = Permission {
            level: Level::AskBeforeChanges,
            send_names: false,
        };
        set_permission(&mut profile, &identity, changes);
        let text = serde_json::to_string(&profile.copilot).unwrap();
        assert!(text.contains(r#""level":"ask_before_changes""#), "{text}");
        let back: ServerCopilot = serde_json::from_str(&text).unwrap();
        profile.copilot = Some(back);
        assert_eq!(permission(&profile, &identity), changes);
        let other = authenticated(&profile, &fingerprint(7));
        assert_eq!(permission(&profile, &other), Permission::default());
    }
}
