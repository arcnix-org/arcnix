//! The copilot's command side: what the panel asks for, handled on the worker's thread.
//!
//! The panel sends only the server's id and what the person did. Everything else is read from the
//! saved configuration when the command is handled: the server's identity, account and permission,
//! and so the tools its session registers. A message queued before a permission change can
//! therefore never register the tools that were taken away, and a conversation of another
//! identity is never opened at all.
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::connection::Event;
use super::conversations::Index;
use super::executor::{self, Card, Decision, ToolClass, ToolHost};
use super::runtime::{Layout, Snapshot};
use super::servers::{self, Identity, Level};
use super::session::{Blocked, SendError};
use super::worker::{Bound, Checks, Item, Question, Sent, Worker};
use crate::config::model::ServerProfile;
use crate::config::store::ConfigStore;

/// What the panel asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Sends text in `session`, or in a new conversation with the server when `session` is `None`.
    Send {
        server: String,
        session: Option<String>,
        text: String,
    },
    Stop {
        session: String,
    },
    Decide {
        call_id: String,
        allow: bool,
    },
    Answer {
        server: String,
        session: String,
        question_id: String,
        answers: Value,
    },
    /// The server's SSH connection was made (its generation) or lost (`None`).
    Connected {
        server: String,
        generation: Option<u64>,
    },
    /// The server's settings may have changed: sessions whose tools no longer match are
    /// unregistered until their next message.
    Refresh {
        server: String,
    },
}

/// Why a command did nothing.
#[derive(Debug, PartialEq)]
pub enum Refusal {
    UnknownServer,
    /// The server's host key is not trusted, so it has no identity.
    Untrusted,
    /// The server's permission level is Off.
    Off,
    Config(String),
    Index(String),
    Open(String),
    Send(SendError),
}

impl Refusal {
    pub fn message(&self) -> String {
        match self {
            Self::UnknownServer => "This server is no longer in Arcnix.".into(),
            Self::Untrusted => {
                "Connect to this server once and trust its host key to use the copilot.".into()
            }
            Self::Off => {
                "The copilot is off for this server. Turn it on in the server's settings.".into()
            }
            Self::Config(error) | Self::Index(error) | Self::Open(error) => error.clone(),
            Self::Send(SendError::Blocked(blocked)) => blocked.message().into(),
            Self::Send(SendError::Command(error)) => error.to_string(),
            Self::Send(SendError::Call(error)) => error.to_string(),
        }
    }
}

/// What a handled command means for the panel.
#[derive(Debug, PartialEq)]
pub enum Done {
    /// Show this conversation: it was used or started.
    Shown(String),
    Nothing,
}

/// A conversation as the panel shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConversationView {
    pub items: Vec<Item>,
    pub cards: Vec<Card>,
    pub questions: Vec<Question>,
    pub drafts: Vec<String>,
    pub running: bool,
    /// Whether the session's tools are registered on the current connection.
    pub registered: bool,
    /// Why the conversation can only be read, when it can.
    pub read_only: Option<&'static str>,
}

/// The server as the saved configuration has it now.
struct Target {
    profile: ServerProfile,
    identity: Identity,
    tools: BTreeMap<String, ToolClass>,
}

pub struct Host<H: ToolHost> {
    worker: Worker<H>,
    index: Index,
    snapshot: Snapshot,
    layout: Layout,
    settings: PathBuf,
    /// The provider's name, kept with each new conversation.
    provider: String,
    ssh: HashMap<String, Option<u64>>,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

impl<H: ToolHost> Host<H> {
    pub fn new(
        worker: Worker<H>,
        index: Index,
        snapshot: Snapshot,
        layout: Layout,
        settings: PathBuf,
        provider: String,
    ) -> Self {
        Self {
            worker,
            index,
            snapshot,
            layout,
            settings,
            provider,
            ssh: HashMap::new(),
        }
    }

    pub fn worker(&self) -> &Worker<H> {
        &self.worker
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    fn target(&self, server: &str) -> Result<Target, Refusal> {
        let config = ConfigStore::at(self.settings.clone())
            .load()
            .map_err(|error| Refusal::Config(format!("{error:#}")))?;
        let profile = config
            .servers
            .iter()
            .find(|profile| profile.id == server)
            .cloned()
            .ok_or(Refusal::UnknownServer)?;
        let identity = servers::identity(&config, &profile).ok_or(Refusal::Untrusted)?;
        let permission = servers::permission(&profile, &identity);
        if permission.level == Level::Off {
            return Err(Refusal::Off);
        }
        Ok(Target {
            tools: servers::tools(permission),
            identity,
            profile,
        })
    }

    fn executor_identity(&self, profile: &ServerProfile) -> executor::Identity {
        executor::Identity {
            server: profile.id.clone(),
            account: profile.username.clone(),
            ssh_generation: self.ssh.get(&profile.id).copied().flatten(),
        }
    }

    /// Registers the session with what the server allows now, unless that is what it holds.
    fn ensure_open(&mut self, session: &str, target: &Target) -> Result<(), Refusal> {
        self.index
            .check(session, &target.identity, self.snapshot.recipient())
            .map_err(|refused| Refusal::Send(SendError::Blocked(Blocked::Conversation(refused))))?;
        if self
            .worker
            .ticket(session)
            .is_some_and(|ticket| ticket.tools == target.tools)
        {
            return Ok(());
        }
        let bound = Bound {
            conversation: session.to_owned(),
            server: target.profile.id.clone(),
            account: target.profile.username.clone(),
        };
        let identity = self.executor_identity(&target.profile);
        self.worker
            .open(
                &mut self.index,
                session,
                bound,
                identity,
                target.tools.clone(),
            )
            .map_err(|error| Refusal::Open(format!("{error:?}")))
    }

    pub fn handle(&mut self, command: Command) -> Result<Done, Refusal> {
        match command {
            Command::Send {
                server,
                session,
                text,
            } => {
                let target = self.target(&server)?;
                let session = match session {
                    Some(session) => session,
                    None => {
                        self.index
                            .start(
                                &server,
                                &target.identity,
                                self.snapshot.recipient(),
                                &self.provider,
                                now(),
                            )
                            .map_err(|error| Refusal::Index(format!("{error:#}")))?
                            .session_id
                    }
                };
                self.ensure_open(&session, &target)?;
                let ticket = self
                    .worker
                    .ticket(&session)
                    .ok_or(Refusal::Send(SendError::Blocked(Blocked::NotRegistered)))?;
                let checks = Checks {
                    snapshot: &self.snapshot,
                    layout: &self.layout,
                    settings: &self.settings,
                    index: &self.index,
                    identity: &target.identity,
                    permitted: &target.tools,
                };
                match self.worker.send(&checks, &ticket, &text) {
                    Ok(Sent::Turn(_) | Sent::Steered | Sent::SteerRefused) => {
                        let _ = self.index.touch(&session, now());
                        Ok(Done::Shown(session))
                    }
                    Err(error) => Err(Refusal::Send(error)),
                }
            }
            Command::Stop { session } => {
                self.worker
                    .interrupt(&session)
                    .map_err(|error| Refusal::Send(SendError::Call(error)))?;
                Ok(Done::Nothing)
            }
            Command::Decide { call_id, allow } => {
                let decision = if allow {
                    Decision::Allow
                } else {
                    Decision::Decline
                };
                self.worker.decide(&call_id, decision);
                Ok(Done::Nothing)
            }
            Command::Answer {
                server,
                session,
                question_id,
                answers,
            } => {
                let target = self.target(&server)?;
                let ticket = self
                    .worker
                    .ticket(&session)
                    .ok_or(Refusal::Send(SendError::Blocked(Blocked::NotRegistered)))?;
                let checks = Checks {
                    snapshot: &self.snapshot,
                    layout: &self.layout,
                    settings: &self.settings,
                    index: &self.index,
                    identity: &target.identity,
                    permitted: &target.tools,
                };
                self.worker
                    .answer(&checks, &ticket, &question_id, answers)
                    .map_err(Refusal::Send)?;
                Ok(Done::Nothing)
            }
            Command::Connected { server, generation } => {
                self.ssh.insert(server.clone(), generation);
                if let Ok(target) = self.target(&server) {
                    self.worker
                        .identity_changed(&server, &target.profile.username, generation);
                }
                Ok(Done::Nothing)
            }
            Command::Refresh { server } => {
                let now = self.target(&server).ok();
                for session in self.worker.sessions_of(&server) {
                    let holds = now.as_ref().is_some_and(|target| {
                        self.worker
                            .ticket(&session)
                            .is_some_and(|ticket| ticket.tools == target.tools)
                    });
                    if !holds {
                        let (identity, tools) = match &now {
                            Some(target) => (
                                self.executor_identity(&target.profile),
                                target.tools.clone(),
                            ),
                            None => (
                                executor::Identity {
                                    server: server.clone(),
                                    account: String::new(),
                                    ssh_generation: None,
                                },
                                BTreeMap::new(),
                            ),
                        };
                        self.worker.unregister(&session, &identity, &tools);
                    }
                }
                Ok(Done::Nothing)
            }
        }
    }

    /// Answers the consent cards whose time ran out.
    pub fn tick(&mut self, now: Instant) {
        self.worker.expire_due(now);
    }

    /// Every opened conversation as the panel shows it, by session.
    pub fn views(&self) -> Vec<(String, ConversationView)> {
        self.worker
            .sessions()
            .into_iter()
            .map(|(session, server)| {
                let view = self.view(&server, &session);
                (session, view)
            })
            .collect()
    }

    pub fn on_event(&mut self, event: Event) -> Option<String> {
        self.worker.on_event(&mut self.index, event)
    }

    /// A conversation as the panel shows it, read-only when it is not the server's current
    /// identity's or not bound to the runtime's recipient.
    pub fn view(&self, server: &str, session: &str) -> ConversationView {
        let read_only = match self.target(server) {
            Ok(target) => self
                .index
                .check(session, &target.identity, self.snapshot.recipient())
                .err()
                .map(|refused| refused.message()),
            Err(_) => None,
        };
        ConversationView {
            items: self
                .worker
                .transcript(session)
                .map(|transcript| transcript.items().to_vec())
                .unwrap_or_default(),
            cards: self
                .worker
                .cards()
                .filter(|card| card.session_id == session)
                .cloned()
                .collect(),
            questions: self
                .worker
                .questions()
                .filter(|question| question.session_id == session)
                .cloned()
                .collect(),
            drafts: self
                .worker
                .drafts(session)
                .map(|draft| draft.text.clone())
                .collect(),
            running: self.worker.running(session).is_some(),
            registered: self.worker.ticket(session).is_some(),
            read_only,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::servers::{Permission, set_permission};
    use super::super::session::tests::{World, faithful, methods, runtime};
    use super::*;

    struct NoTools;
    impl ToolHost for NoTools {
        fn fetch(&self, _: &str, _: &Value, _: &executor::Identity) -> Result<Value, String> {
            Err("not in this test".into())
        }
        fn known_secrets(&self, _: &executor::Identity) -> Vec<String> {
            Vec::new()
        }
    }

    fn fingerprint(byte: u8) -> String {
        use base64::Engine;
        format!(
            "SHA256:{}",
            base64::engine::general_purpose::STANDARD_NO_PAD.encode([byte; 32])
        )
    }

    /// Saves the server with `level` for its identity at host key `key`.
    fn save_server(settings: &std::path::Path, key: u8, level: Level) {
        let store = ConfigStore::at(settings.to_path_buf());
        let mut config = store.load().unwrap();
        let mut profile = ServerProfile {
            id: "server-1".into(),
            name: "Web".into(),
            host: "web-01.example.net".into(),
            port: 22,
            username: "deploy".into(),
            ..ServerProfile::default()
        };
        config.trusted_hosts.clear();
        config
            .trust_host(&profile.host, 22, &fingerprint(key))
            .unwrap();
        let identity = servers::identity(&config, &profile).unwrap();
        set_permission(
            &mut profile,
            &identity,
            Permission {
                level,
                send_names: true,
            },
        );
        config.servers.retain(|p| p.id != profile.id);
        config.servers.push(profile);
        store.save(&config).unwrap();
    }

    type Asked = super::super::session::tests::Asked;

    fn host(level: Level) -> (Host<NoTools>, Asked, tempfile::TempDir) {
        let world = World::new();
        save_server(&world.settings, 42, level);
        let (connection, asked) = runtime(Box::new(faithful));
        let worker = Worker::new(Arc::new(connection), &world.snapshot, Arc::new(NoTools));
        let World {
            _root,
            layout,
            snapshot,
            settings,
            ..
        } = world;
        let index = Index::load(layout.base()).unwrap();
        let host = Host::new(worker, index, snapshot, layout, settings, "Custom".into());
        (host, asked, _root)
    }

    fn registered_tools(asked: &Asked) -> Vec<usize> {
        asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "peer/tools/register")
            .map(|(_, params)| params["tools"].as_array().unwrap().len())
            .collect()
    }

    fn send(server: &str, session: Option<&str>) -> Command {
        Command::Send {
            server: server.into(),
            session: session.map(str::to_owned),
            text: "Why is nginx down?".into(),
        }
    }

    #[test]
    fn a_first_message_starts_a_conversation_with_what_the_server_allows() {
        let (mut host, asked, _root) = host(Level::AskBeforeContent);
        let Ok(Done::Shown(session)) = host.handle(send("server-1", None)) else {
            panic!("a new conversation")
        };
        assert_eq!(registered_tools(&asked), [10]);
        assert_eq!(
            methods(&asked)
                .iter()
                .filter(|m| *m == "turn/start")
                .count(),
            1
        );
        let view = host.view("server-1", &session);
        assert!(view.registered && view.running && view.read_only.is_none());
        assert!(matches!(
            &view.items[..],
            [Item::User {
                confirmed: false,
                ..
            }]
        ));
        assert_eq!(
            host.handle(send("server-2", None)),
            Err(Refusal::UnknownServer)
        );
    }

    /// Slice 5 review 3: what a session registers is read from the saved settings when the message
    /// is handled, never from when it was queued. A lowered level registers the lower tool set
    /// before the turn; Off sends nothing.
    #[test]
    fn a_message_registers_only_what_the_server_allows_when_it_is_handled() {
        let (mut host, asked, _root) = host(Level::AskBeforeContent);
        let Ok(Done::Shown(session)) = host.handle(send("server-1", None)) else {
            panic!("a new conversation")
        };
        // Lowered while the message waited: the send itself registers the lower set first.
        save_server(&host.settings.clone(), 42, Level::MetadataOnly);
        host.handle(send("server-1", Some(&session))).unwrap();
        assert_eq!(registered_tools(&asked), [10, 7]);
        // Raised, then refreshed: unregistered at once, registered again with the next message.
        save_server(&host.settings.clone(), 42, Level::AskBeforeContent);
        host.handle(Command::Refresh {
            server: "server-1".into(),
        })
        .unwrap();
        assert!(
            !host.view("server-1", &session).registered,
            "unregistered at once"
        );
        host.handle(send("server-1", Some(&session))).unwrap();
        assert_eq!(registered_tools(&asked), [10, 7, 10]);

        save_server(&host.settings.clone(), 42, Level::Off);
        let before = asked.lock().unwrap().len();
        assert_eq!(
            host.handle(send("server-1", Some(&session))),
            Err(Refusal::Off)
        );
        assert_eq!(asked.lock().unwrap().len(), before, "nothing written");
    }

    /// A conversation of the server's earlier identity is never opened again: it is read-only.
    #[test]
    fn a_conversation_of_another_identity_stays_read_only() {
        let (mut host, asked, _root) = host(Level::AskBeforeContent);
        let Ok(Done::Shown(session)) = host.handle(send("server-1", None)) else {
            panic!("a new conversation")
        };
        // Another host key, and other tools: nothing about the old conversation is opened.
        save_server(&host.settings.clone(), 7, Level::MetadataOnly);
        let before = asked.lock().unwrap().len();
        assert!(matches!(
            host.handle(send("server-1", Some(&session))),
            Err(Refusal::Send(SendError::Blocked(Blocked::Conversation(_))))
        ));
        assert_eq!(asked.lock().unwrap().len(), before, "nothing written");
        assert!(host.view("server-1", &session).read_only.is_some());
        // A new conversation with the new identity works.
        assert!(matches!(
            host.handle(send("server-1", None)),
            Ok(Done::Shown(other)) if other != session
        ));
    }
}
