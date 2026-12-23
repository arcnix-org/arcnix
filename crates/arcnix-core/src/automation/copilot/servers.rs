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

/// A server's copilot permission level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// No tools; the panel explains how to turn the copilot on.
    Off,
    /// Structured metadata tools and command drafts.
    MetadataOnly,
    /// Plus the content tools, each asking before it sends, and, in builds with changes enabled,
    /// task proposals (M2a, see [`Permission::proposes_tasks`]).
    ///
    /// M2a's previews had a level above this one for proposals, saved as `ask_before_changes`. It
    /// is read as this level, which every save writes.
    #[default]
    #[serde(alias = "ask_before_changes")]
    AskBeforeContent,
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
    /// Whether the copilot may propose tasks (M2a): the one policy behind the tool's registration,
    /// the withdrawal of its proposals, and each of the desktop's checks up to the start. `changes`
    /// is the build's gate (the desktop's `copilot-tasks` feature): without it nothing is ever
    /// proposed, whatever was saved.
    ///
    /// It lets the copilot prepare a task and nothing more. What authorizes a task is the person
    /// starting it, once, after reviewing it.
    pub fn proposes_tasks(self, changes: bool) -> bool {
        changes && self.level == Level::AskBeforeContent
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

/// Saves `permission` for `profile` at `identity`. A lower level than commands need takes their
/// grant away: raising it again does not bring them back.
pub fn set_permission(profile: &mut ServerProfile, identity: &Identity, permission: Permission) {
    profile.copilot = Some(ServerCopilot {
        identity: identity.clone(),
        level: permission.level,
        send_names: permission.send_names,
    });
    if permission.level != Level::AskBeforeContent {
        profile.copilot_commands = None;
    }
}

/// Whether a session registered `tools` with names and paths sent automatically: exactly when
/// `arcnix.files.list` is metadata (see [`tools`]). Off, its automatic responses are concealed
/// ([`super::names`]).
pub fn names_sent(tools: &BTreeMap<String, ToolClass>) -> bool {
    tools.get("arcnix.files.list") == Some(&ToolClass::Metadata)
}

/// The tools a session registers under `permission`, and how each is gated (design: Tools).
/// `changes` is the build's gate for task proposals (see [`Permission::proposes_tasks`]).
pub fn tools(permission: Permission, changes: bool) -> BTreeMap<String, ToolClass> {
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
        (permission.level == Level::AskBeforeContent).then_some(Content)
    };
    if let Some(class) = listing {
        tools.insert("arcnix.files.list".to_owned(), class);
    }
    if permission.level == Level::AskBeforeContent {
        for name in [
            "arcnix.server.logs",
            "arcnix.files.read",
            "arcnix.terminal.read",
        ] {
            tools.insert(name.to_owned(), Content);
        }
    }
    if permission.proposes_tasks(changes) {
        tools.insert(TASK_TOOL.to_owned(), Draft);
    }
    tools
}

/// The M2b tool: one command, run only after the person approved exactly it (design: Commands).
pub const RUN_TOOL: &str = "arcnix.server.run";

/// The person allowed the copilot to ask to run commands on a server (M2b), for one identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandGrant {
    identity: Identity,
    /// Made anew each time the person allows it: a card asked for under an earlier grant is never
    /// approved under a later one, however soon it was given back.
    #[serde(default)]
    id: String,
}

/// Whether the copilot may ask to run a command on `profile` at `identity` (M2b): the one policy
/// behind the tool's registration and the check in the step that sends a command. All of these
/// must hold:
///
/// - `commands`, the build's gate (the desktop's `copilot-commands` feature);
/// - a grant the person gave for exactly this identity. A server never set, or whose address,
///   account or host key changed, has none. Allowing task proposals (M2a) never gives one;
/// - the "Ask before reading content" level, so lowering the level takes commands away too.
///
/// It lets the copilot ask, and nothing more: each command still needs its own approval.
pub fn may_run_commands(profile: &ServerProfile, identity: &Identity, commands: bool) -> bool {
    commands && command_grant(profile, identity).is_some()
}

/// The id of the grant that lets the copilot ask to run commands on `profile` at `identity`.
pub fn command_grant<'a>(profile: &'a ServerProfile, identity: &Identity) -> Option<&'a str> {
    profile
        .copilot_commands
        .as_ref()
        .filter(|grant| grant.identity == *identity)
        .filter(|_| permission(profile, identity).level == Level::AskBeforeContent)
        .map(|grant| grant.id.as_str())
}

/// Allows or stops the copilot asking to run commands on `profile` at `identity`. Allowing it where
/// it already is changes nothing.
pub fn allow_commands(profile: &mut ServerProfile, identity: &Identity, allow: bool) {
    if allow && command_grant(profile, identity).is_some() {
        return;
    }
    let mut id = [0_u8; 16];
    // Without a random id there is no grant.
    let allow = allow && getrandom::fill(&mut id).is_ok();
    profile.copilot_commands = allow.then(|| CommandGrant {
        identity: identity.clone(),
        id: id.iter().map(|byte| format!("{byte:02x}")).collect(),
    });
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
    fn the_registered_tools_say_whether_names_are_sent() {
        for level in [Level::Off, Level::MetadataOnly, Level::AskBeforeContent] {
            for send_names in [false, true] {
                let tools = tools(Permission { level, send_names }, false);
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

    /// M2b's own policy: the build's gate, a grant for exactly this identity and the default level,
    /// all of them. Nothing M2a allows gives it, and what a preview of M2a saved does not either.
    #[test]
    fn commands_need_their_own_grant_for_the_identity() {
        let (mut config, mut profile) = setup();
        let first = identity(&config, &profile).unwrap();
        for changes in [false, true] {
            assert!(!tools(permission(&profile, &first), changes).contains_key(RUN_TOOL));
        }
        assert!(!may_run_commands(&profile, &first, true), "never granted");
        allow_commands(&mut profile, &first, true);
        assert!(may_run_commands(&profile, &first, true));
        assert!(
            !may_run_commands(&profile, &first, false),
            "the build's gate"
        );
        // Allowed twice it is the same grant; taken away and given back, it is another.
        let granted = |profile: &ServerProfile| command_grant(profile, &first).unwrap().to_owned();
        let (mut again, id) = (profile.clone(), granted(&profile));
        allow_commands(&mut again, &first, true);
        assert_eq!(granted(&again), id);
        allow_commands(&mut again, &first, false);
        allow_commands(&mut again, &first, true);
        assert_ne!(granted(&again), id);
        let saved = serde_json::to_string(&profile).unwrap();
        let read: ServerProfile = serde_json::from_str(&saved).unwrap();
        assert!(may_run_commands(&read, &first, true));

        for level in [Level::Off, Level::MetadataOnly] {
            let mut lowered = profile.clone();
            let send_names = true;
            set_permission(&mut lowered, &first, Permission { level, send_names });
            assert!(!may_run_commands(&lowered, &first, true), "{level:?}");
            set_permission(&mut lowered, &first, Permission::default());
            assert!(!may_run_commands(&lowered, &first, true), "raised again");
        }
        config
            .trust_host(&profile.host, 22, &fingerprint(43))
            .unwrap();
        let replaced = identity(&config, &profile).unwrap();
        assert!(!may_run_commands(&profile, &replaced, true));
        allow_commands(&mut profile, &first, false);
        assert!(!may_run_commands(&profile, &first, true));
        assert!(
            serde_json::to_value(&profile)
                .unwrap()
                .get("copilot_commands")
                .is_none(),
            "nothing is saved once it is off"
        );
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
        assert!(!names_sent(&tools(default, false)));
        assert_eq!(
            tools(default, false)["arcnix.files.list"],
            ToolClass::Content
        );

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
        assert!(names_sent(&tools(permission(&saved, &first), false)));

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
        let at = |level, send_names| tools(Permission { level, send_names }, false);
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

    /// With changes enabled, "Ask before reading content" (the default) registers its M1 tools,
    /// gated as before, plus the task proposal, a draft. No lower level registers it, and without
    /// changes no level does.
    #[test]
    fn only_the_default_level_with_changes_registers_task_proposals() {
        for send_names in [false, true] {
            for level in [Level::Off, Level::MetadataOnly, Level::AskBeforeContent] {
                let permission = Permission { level, send_names };
                let gated = tools(permission, false);
                assert!(!permission.proposes_tasks(false));
                assert!(!gated.contains_key(TASK_TOOL), "{permission:?}");
                let mut enabled = tools(permission, true);
                assert_eq!(
                    enabled.remove(TASK_TOOL),
                    (level == Level::AskBeforeContent).then_some(ToolClass::Draft),
                    "{permission:?}"
                );
                assert_eq!(enabled, gated, "the other tools are unchanged");
                assert_eq!(names_sent(&enabled), send_names && level != Level::Off);
            }
        }
        assert_eq!(Permission::default().level, Level::AskBeforeContent);
        assert!(!Permission::default().send_names);
        assert!(Permission::default().proposes_tasks(true));
    }

    /// M2a-F1: a configuration an M2a preview saved with `ask_before_changes` loads as "Ask before
    /// reading content" and is saved so. The names switch, the other levels and the identity the
    /// settings hold for are unchanged, and the document's format is too.
    #[test]
    fn a_saved_ask_before_changes_loads_and_saves_as_the_default_level() {
        use crate::config::store::ConfigStore;
        for (saved, level) in [
            ("ask_before_changes", Level::AskBeforeContent),
            ("ask_before_content", Level::AskBeforeContent),
            ("metadata_only", Level::MetadataOnly),
            ("off", Level::Off),
        ] {
            for send_names in [false, true] {
                let (mut config, mut profile) = setup();
                let first = identity(&config, &profile).unwrap();
                let expected = Permission { level, send_names };
                set_permission(&mut profile, &first, expected);
                config.upsert_server(profile).unwrap();

                let root = tempfile::tempdir().unwrap();
                let path = root.path().join("config.json");
                ConfigStore::at(path.clone()).save(&config).unwrap();
                let canonical = std::fs::read(&path).unwrap();
                let mut document: serde_json::Value = serde_json::from_slice(&canonical).unwrap();
                document["config"]["servers"][0]["copilot"]["level"] = saved.into();
                std::fs::write(&path, serde_json::to_vec_pretty(&document).unwrap()).unwrap();

                let store = ConfigStore::at(path.clone());
                let loaded = store.load().unwrap();
                assert_eq!(loaded, config, "{saved}");
                let profile = &loaded.servers[0];
                assert_eq!(permission(profile, &first), expected, "{saved}");
                let other = authenticated(profile, &fingerprint(7));
                assert_eq!(permission(profile, &other), Permission::default());
                store.save(&loaded).unwrap();
                assert_eq!(std::fs::read(&path).unwrap(), canonical, "{saved}");
            }
        }
        assert!(serde_json::from_str::<Level>(r#""ask_before_anything""#).is_err());
    }
}
