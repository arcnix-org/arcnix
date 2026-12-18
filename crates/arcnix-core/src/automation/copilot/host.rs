//! The copilot's command side: what the panel asks for, handled on the worker's thread.
//!
//! The panel sends the server's id and what the person did. Everything else is read from the
//! saved configuration when the command is handled: the server's identity, account and permission,
//! and so the tools its session registers. A message queued before a permission change can
//! therefore never register the tools that were taken away, and a conversation of another
//! identity is never opened at all.
//!
//! A message also carries the [`Destination`] the panel showed when it was sent: the recipient,
//! the runtime connection and the server's identity. A message handled after any of them changed
//! is refused before a conversation is started, so a first message never goes to a provider the
//! person did not see (design: Registration lifecycle). Its text goes back to the panel.
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::connection::Event;
use super::conversations::{Index, Standing};
use super::executor::{self, Card, Decision, ToolClass, ToolHost};
use super::runtime::{Layout, Snapshot};
use super::servers::{self, Identity, Level};
use super::session::{Blocked, SendError};
use super::worker::{Bound, Carried, Checks, Item, Question, RerunCard, Sent, Worker};
use crate::config::model::ServerProfile;
use crate::config::store::ConfigStore;

/// What the panel asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    History {
        server: String,
    },
    /// No selection means resume the latest compatible conversation, if any.
    Show {
        server: String,
        session: Option<String>,
    },
    /// Sends text in `session`, or in a new conversation with the server when `session` is `None`.
    Send {
        server: String,
        session: Option<String>,
        text: String,
        /// The destination the panel showed when the person sent it.
        expected: Expected,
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
    /// The person's answer to a re-run card.
    Rerun {
        approval_id: String,
        allow: bool,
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

/// Where messages go now, as the panel shows it: the runtime's recipient, what the person reads
/// of it, its connection, and the identity of each server that has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination {
    pub recipient: String,
    /// The provider, model and endpoint the runtime was started with.
    pub label: String,
    pub generation: u64,
    pub identities: BTreeMap<String, Identity>,
}

/// What a message was sent for, as the panel showed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expected {
    pub recipient: String,
    pub generation: u64,
    /// The server's identity; `None` when it had none.
    pub identity: Option<Identity>,
}

impl Destination {
    /// What a message to `server` is sent for.
    pub fn expected(&self, server: &str) -> Expected {
        Expected {
            recipient: self.recipient.clone(),
            generation: self.generation,
            identity: self.identities.get(server).cloned(),
        }
    }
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
    /// No runtime runs: why.
    Stopped(String),
    /// The recipient, the runtime or the server's identity changed after the message was sent.
    Moved,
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
            Self::Config(error) | Self::Index(error) | Self::Open(error) | Self::Stopped(error) => {
                error.clone()
            }
            Self::Moved => "Where this message would go changed after you sent it, so it was not \
                            sent. Check the panel and send it again."
                .into(),
            Self::Send(SendError::Blocked(blocked)) => blocked.message().into(),
            Self::Send(SendError::Command(error)) => error.to_string(),
            Self::Send(SendError::Call(error)) => error.to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub session: String,
    pub provider: String,
    pub title: String,
    pub read_only: bool,
}

/// What a handled command means for the panel.
#[derive(Debug, PartialEq)]
pub enum Done {
    History(Vec<HistoryEntry>),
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
    /// Requests to repeat a read whose outcome is unknown.
    pub reruns: Vec<RerunCard>,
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
    /// What each registered session was opened for. Any difference from the saved configuration
    /// revokes or renews the registration (slice 5 review 4).
    bindings: HashMap<String, Binding>,
    /// Text a restart interrupted, offered back by session.
    returned: HashMap<String, Vec<String>>,
}

/// A session's registration binding: the server identity, account and tools it was opened with.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Binding {
    identity: Identity,
    account: String,
    tools: BTreeMap<String, ToolClass>,
}

/// What a restart hands to the next host.
pub struct Handover {
    ledger: super::drafts::Ledger,
    carried: Vec<Carried>,
    returned: HashMap<String, Vec<String>>,
}

impl Handover {
    /// The conversations as they were, while no runtime runs: nothing is registered or running.
    pub fn views(&self) -> Vec<(String, ConversationView)> {
        self.carried
            .iter()
            .map(|carried| {
                let drafts = self
                    .returned
                    .get(&carried.session)
                    .into_iter()
                    .flatten()
                    .chain(
                        self.ledger
                            .offered(&carried.session)
                            .map(|draft| &draft.text),
                    )
                    .chain(&carried.interrupted)
                    .cloned()
                    .collect();
                let view = ConversationView {
                    items: carried.transcript.items().to_vec(),
                    drafts,
                    ..ConversationView::default()
                };
                (carried.session.clone(), view)
            })
            .collect()
    }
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
            bindings: HashMap::new(),
            returned: HashMap::new(),
        }
    }

    /// Retires this host's connection: its registrations, cards and questions end, and nothing more
    /// is written on it. Its conversations are handed to the next host.
    pub fn retire(mut self) -> Handover {
        let carried = self.worker.carry();
        self.worker.retire();
        Handover {
            ledger: self.worker.ledger,
            carried,
            returned: self.returned,
        }
    }

    /// Shows the conversations of the host before a restart, and opens again those that may
    /// continue: the server's identity and the recipient are still theirs.
    pub fn adopt(&mut self, handover: Handover) {
        self.worker.ledger = handover.ledger;
        self.returned = handover.returned;
        let sessions: Vec<String> = handover
            .carried
            .iter()
            .map(|carried| carried.session.clone())
            .collect();
        for carried in handover.carried {
            if let Some(text) = &carried.interrupted {
                self.returned
                    .entry(carried.session.clone())
                    .or_default()
                    .push(text.clone());
            }
            self.worker.adopt(carried);
        }
        for session in sessions {
            self.refresh_session(&session);
        }
    }

    /// Checks a session's binding against the saved configuration and the recipient. A session
    /// that may not continue is revoked: no registration, its cards answered without sending. One
    /// whose identity, account or tools changed is registered again with what holds now.
    fn refresh_session(&mut self, session: &str) {
        let Some(server) = self.worker.server_of(session) else {
            return;
        };
        let target = match self.target(&server) {
            Ok(target)
                if self
                    .index
                    .check(session, &target.identity, self.snapshot.recipient())
                    .is_ok() =>
            {
                target
            }
            _ => {
                self.bindings.remove(session);
                self.worker.revoke(session);
                return;
            }
        };
        if self.ensure_open(session, &target).is_err() {
            self.bindings.remove(session);
            self.worker.revoke(session);
        }
    }

    pub fn worker(&self) -> &Worker<H> {
        &self.worker
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// Where messages go now: read from the saved configuration. `label` names the recipient.
    pub fn destination(&self, label: &str) -> Destination {
        let identities = ConfigStore::at(self.settings.clone())
            .load()
            .map(|config| {
                config
                    .servers
                    .iter()
                    .filter_map(|profile| {
                        let identity = servers::identity(&config, profile)?;
                        Some((profile.id.clone(), identity))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Destination {
            recipient: self.snapshot.recipient().to_owned(),
            label: label.to_owned(),
            generation: self.worker.generation(),
            identities,
        }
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
        let binding = Binding {
            identity: target.identity.clone(),
            account: target.profile.username.clone(),
            tools: target.tools.clone(),
        };
        if self.bindings.get(session) == Some(&binding)
            && self
                .worker
                .ticket(session)
                .is_some_and(|ticket| ticket.tools == target.tools)
        {
            return Ok(());
        }
        self.bindings.remove(session);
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
            .map_err(|error| Refusal::Open(format!("{error:?}")))?;
        self.bindings.insert(session.to_owned(), binding);
        Ok(())
    }

    /// Selection is local. Only a compatible session can be opened for further turns.
    fn show(&mut self, server: String, session: Option<String>) -> Result<Done, Refusal> {
        let target = self.target(&server).ok();
        let identity = target.as_ref().map(|t| &t.identity);
        let recipient = self.snapshot.recipient();
        let (selected, register) = if let Some(id) = session {
            // Only this server's indexed conversations can be hydrated, never probes.
            let (conversation, standing) = self
                .index
                .history(&server, identity, recipient)
                .into_iter()
                .find(|(c, _)| c.session_id == id)
                .ok_or_else(|| {
                    Refusal::Index(super::conversations::Refused::Unknown.message().into())
                })?;
            (
                id,
                standing == Standing::Current && conversation.tool_list_version.is_some(),
            )
        } else {
            let Some(identity) = identity else {
                return Ok(Done::Nothing);
            };
            let Some(latest) = self.index.resume(identity, recipient) else {
                return Ok(Done::Nothing);
            };
            // An interrupted first open must not hide the previous usable session.
            let id = if latest.tool_list_version.is_some() {
                latest.session_id.clone()
            } else {
                let Some((previous, _)) = self
                    .index
                    .history(&server, Some(identity), recipient)
                    .into_iter()
                    .find(|(c, standing)| {
                        *standing == Standing::Current && c.tool_list_version.is_some()
                    })
                else {
                    return Ok(Done::Nothing);
                };
                previous.session_id
            };
            (id, true)
        };
        if self.worker.server_of(&selected).is_none() {
            let transcript = self.worker.history(&selected).map_err(Refusal::Open)?;
            self.worker.adopt(Carried {
                session: selected.clone(),
                bound: Bound {
                    conversation: selected.clone(),
                    server,
                    account: target
                        .as_ref()
                        .map(|t| t.profile.username.clone())
                        .unwrap_or_default(),
                },
                transcript,
                interrupted: None,
            });
        }
        if let Some(target) = target
            && register
        {
            self.ensure_open(&selected, &target)?;
        } else {
            self.bindings.remove(&selected);
            self.worker.revoke(&selected);
        }
        Ok(Done::Shown(selected))
    }

    pub fn handle(&mut self, command: Command) -> Result<Done, Refusal> {
        match command {
            Command::History { server } => {
                let identity = self.target(&server).ok().map(|t| t.identity);
                let entries = self
                    .index
                    .history(&server, identity.as_ref(), self.snapshot.recipient())
                    .into_iter()
                    .map(|(c, standing)| HistoryEntry {
                        session: c.session_id,
                        provider: c.provider,
                        title: c.title,
                        read_only: standing != Standing::Current || c.tool_list_version.is_none(),
                    })
                    .collect();
                Ok(Done::History(entries))
            }
            Command::Show { server, session } => self.show(server, session),
            Command::Send {
                server,
                session,
                text,
                expected,
            } => {
                let target = self.target(&server)?;
                // After the freshness check, before a conversation is started; the send still
                // passes the checkpoint. A runtime has one recipient, so a new recipient also
                // means a new generation; both are compared, as the panel showed them.
                if expected.recipient != self.snapshot.recipient()
                    || expected.generation != self.worker.generation()
                    || expected.identity.as_ref() != Some(&target.identity)
                {
                    return Err(Refusal::Moved);
                }
                let new = session.is_none();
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
                        if new {
                            let _ = self.index.set_title(&session, &text);
                        }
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
                    // Allow sends: the card's session must still hold, as saved now.
                    let session = self
                        .worker
                        .cards()
                        .find(|card| card.call_id == call_id)
                        .map(|card| card.session_id.clone());
                    if let Some(session) = session {
                        self.refresh_session(&session);
                    }
                    Decision::Allow
                } else {
                    Decision::Decline
                };
                self.worker.decide(&call_id, decision);
                Ok(Done::Nothing)
            }
            Command::Rerun { approval_id, allow } => {
                if allow {
                    // Allow lets a read through: the card's session must still hold, as saved now.
                    let session = self
                        .worker
                        .reruns()
                        .find(|card| card.approval_id == approval_id)
                        .map(|card| card.rerun.session_id.clone());
                    if let Some(session) = session {
                        self.refresh_session(&session);
                    }
                }
                self.worker.rerun(&approval_id, allow, Instant::now());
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
                for session in self.worker.sessions_of(&server) {
                    self.refresh_session(&session);
                }
                Ok(Done::Nothing)
            }
        }
    }

    /// Checks every session's binding against the saved configuration, as Refresh does for one
    /// server.
    pub fn refresh_all(&mut self) {
        for (session, _) in self.worker.sessions() {
            self.refresh_session(&session);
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

    /// Applies what the runtime sent. A tool call is answered only after its session's binding
    /// was checked against the saved configuration.
    pub fn on_event(&mut self, event: Event) -> Option<String> {
        if let Event::Inbound(inbound) = &event
            && inbound.method == "peer/tool/call"
            && inbound.generation == self.worker.generation()
            && let Some(session) = inbound.params.get("session_id").and_then(Value::as_str)
        {
            let session = session.to_owned();
            self.refresh_session(&session);
        }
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
                .map(|refused| refused.message())
                .or_else(|| self.index.opening(session).err().map(|e| e.message())),
            Err(_) => Some("Read-only"),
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
            reruns: self
                .worker
                .reruns()
                .filter(|card| card.rerun.session_id == session)
                .cloned()
                .collect(),
            drafts: self
                .worker
                .drafts(session)
                .map(|draft| draft.text.clone())
                .chain(self.returned.get(session).into_iter().flatten().cloned())
                .collect(),
            running: self.worker.running(session).is_some(),
            registered: self.worker.ticket(session).is_some(),
            read_only,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use super::super::servers::{Permission, set_permission};
    use super::super::session::tests::{World, faithful, methods, runtime};
    use super::*;

    struct NoTools;
    impl ToolHost for NoTools {
        fn fetch(&self, _: &executor::Args, _: &executor::Identity) -> Result<Value, String> {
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
    pub(crate) fn save_server(settings: &std::path::Path, key: u8, level: Level) {
        save_server_as(settings, key, level, "deploy");
    }

    pub(crate) fn save_server_as(
        settings: &std::path::Path,
        key: u8,
        level: Level,
        username: &str,
    ) {
        let store = ConfigStore::at(settings.to_path_buf());
        let mut config = store.load().unwrap();
        let mut profile = ServerProfile {
            id: "server-1".into(),
            name: "Web".into(),
            host: "web-01.example.net".into(),
            port: 22,
            username: username.into(),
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
        host_with(level, NoTools)
    }

    fn host_with<H: ToolHost>(level: Level, tools: H) -> (Host<H>, Asked, tempfile::TempDir) {
        let world = World::new();
        save_server(&world.settings, 42, level);
        let (connection, asked) = runtime(Box::new(faithful));
        let worker = Worker::new(Arc::new(connection), &world.snapshot, Arc::new(tools));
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

    /// A message as the panel sends it: for the destination shown now.
    fn send<H: ToolHost>(host: &Host<H>, server: &str, session: Option<&str>) -> Command {
        let expected = host.destination("").expected(server);
        Command::Send {
            server: server.into(),
            session: session.map(str::to_owned),
            text: "Why is nginx down?".into(),
            expected,
        }
    }

    #[test]
    fn history_restores_local_messages_and_registers_only_current_sessions() {
        let (mut host, _, _root) = host(Level::AskBeforeContent);
        let server = "server-1";
        let show = |session| Command::Show {
            server: server.into(),
            session,
        };
        assert_eq!(host.handle(show(None)), Ok(Done::Nothing));
        let Ok(Done::Shown(current)) = host.handle(send(&host, server, None)) else {
            panic!()
        };
        let identity = host.target(server).unwrap().identity;
        let old = host
            .index
            .start(server, &identity, "old-recipient", "Other", now())
            .unwrap()
            .session_id;
        host.index.opened(&old, 3, None).unwrap();
        let probe = host.index.start_probe(now()).unwrap();
        // Cold start, with no in-memory transcript or registrations.
        host.index = Index::load(host.layout.base()).unwrap();
        let (connection, asked) = runtime(Box::new(|method, params| match method {
            "session/hydrate" => serde_json::json!({"messages":[
                {"role":"user","content":"question","thread_id":"first"},
                {"role":"assistant","content":"answer"}
            ]}),
            _ => faithful(method, params),
        }));
        host.worker = Worker::new(Arc::new(connection), &host.snapshot, Arc::new(NoTools));
        host.bindings.clear();
        let Ok(Done::History(entries)) = host.handle(Command::History {
            server: server.into(),
        }) else {
            panic!()
        };
        // World also seeds two conversations for an earlier identity of this profile.
        assert_eq!(entries.len(), 4);
        assert_eq!(entries.iter().filter(|entry| !entry.read_only).count(), 1);
        assert!(!entries.iter().any(|entry| entry.session == probe));
        assert!(
            entries
                .iter()
                .any(|e| e.session == old && e.read_only && e.provider == "Other")
        );
        assert!(
            entries
                .iter()
                .any(|e| e.session == current && !e.read_only && e.title == "Why is nginx down?")
        );
        assert!(host.handle(show(Some(probe))).is_err());
        assert!(
            host.handle(Command::Show {
                server: "server-2".into(),
                session: Some(current.clone())
            })
            .is_err()
        );
        assert!(methods(&asked).is_empty());
        assert_eq!(
            host.handle(show(Some(old.clone()))),
            Ok(Done::Shown(old.clone()))
        );
        assert_eq!(methods(&asked), ["session/hydrate"]);
        let view = host.view(server, &old);
        assert!(view.read_only.is_some() && !view.registered);
        assert!(
            matches!(&view.items[..], [Item::User {text:q,..}, Item::Reply {text:a,done:true,..}] if q=="question" && a=="answer")
        );
        host.index
            .start(
                server,
                &identity,
                host.snapshot.recipient(),
                "Custom",
                now() + 10,
            )
            .unwrap();
        assert_eq!(host.handle(show(None)), Ok(Done::Shown(current.clone())));
        assert!(host.view(server, &current).registered);
        assert_eq!(registered_tools(&asked), [10]);
        assert!(!methods(&asked).iter().any(|m| m.starts_with("turn/")));
    }

    #[test]
    fn refused_steers_survive_a_restart_without_resending() {
        let (mut first, _, _root) = host(Level::AskBeforeContent);
        let Ok(Done::Shown(session)) = first.handle(send(&first, "server-1", None)) else {
            panic!()
        };
        let mut steer = send(&first, "server-1", Some(&session));
        if let Command::Send { text, .. } = &mut steer {
            *text = "keep me".into();
        }
        first.handle(steer).unwrap();
        let handover = first.retire();
        assert!(
            handover.views()[0]
                .1
                .drafts
                .contains(&"keep me".to_string())
        );
        let (mut second, asked, _other) = host(Level::AskBeforeContent);
        second.adopt(handover);
        assert_eq!(
            second.worker.drafts(&session).next().unwrap().text,
            "keep me"
        );
        assert!(!methods(&asked).iter().any(|m| m.starts_with("turn/")));
    }

    #[test]
    fn a_first_message_starts_a_conversation_with_what_the_server_allows() {
        let (mut host, asked, _root) = host(Level::AskBeforeContent);
        let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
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
            host.handle(send(&host, "server-2", None)),
            Err(Refusal::UnknownServer)
        );
    }

    /// Slice 5 review 3: what a session registers is read from the saved settings when the message
    /// is handled, never from when it was queued. A lowered level registers the lower tool set
    /// before the turn; Off sends nothing.
    #[test]
    fn a_message_registers_only_what_the_server_allows_when_it_is_handled() {
        let (mut host, asked, _root) = host(Level::AskBeforeContent);
        let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
            panic!("a new conversation")
        };
        // Lowered while the message waited: the send itself registers the lower set first.
        save_server(&host.settings.clone(), 42, Level::MetadataOnly);
        host.handle(send(&host, "server-1", Some(&session)))
            .unwrap();
        assert_eq!(registered_tools(&asked), [10, 7]);
        // Raised, then refreshed: registered again at once with the new tools (review 4).
        save_server(&host.settings.clone(), 42, Level::AskBeforeContent);
        host.handle(Command::Refresh {
            server: "server-1".into(),
        })
        .unwrap();
        assert!(host.view("server-1", &session).registered);
        assert_eq!(registered_tools(&asked), [10, 7, 10]);
        host.handle(send(&host, "server-1", Some(&session)))
            .unwrap();
        assert_eq!(registered_tools(&asked), [10, 7, 10], "nothing to renew");

        save_server(&host.settings.clone(), 42, Level::Off);
        let before = asked.lock().unwrap().len();
        assert_eq!(
            host.handle(send(&host, "server-1", Some(&session))),
            Err(Refusal::Off)
        );
        assert_eq!(asked.lock().unwrap().len(), before, "nothing written");
    }

    /// A conversation of the server's earlier identity is never opened again: it is read-only.
    #[test]
    fn a_conversation_of_another_identity_stays_read_only() {
        let (mut host, asked, _root) = host(Level::AskBeforeContent);
        let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
            panic!("a new conversation")
        };
        // Another host key, and other tools: nothing about the old conversation is opened.
        save_server(&host.settings.clone(), 7, Level::MetadataOnly);
        let before = asked.lock().unwrap().len();
        assert!(matches!(
            host.handle(send(&host, "server-1", Some(&session))),
            Err(Refusal::Send(SendError::Blocked(Blocked::Conversation(_))))
        ));
        assert_eq!(asked.lock().unwrap().len(), before, "nothing written");
        assert!(host.view("server-1", &session).read_only.is_some());
        // A new conversation with the new identity works.
        assert!(matches!(
            host.handle(send(&host, "server-1", None)),
            Ok(Done::Shown(other)) if other != session
        ));
    }

    /// A server read that succeeds, so content calls open cards.
    struct Reads;
    impl ToolHost for Reads {
        fn fetch(&self, _: &executor::Args, _: &executor::Identity) -> Result<Value, String> {
            Ok(serde_json::json!({"lines": ["listen 80;"], "version": "v1"}))
        }
        fn known_secrets(&self, _: &executor::Identity) -> Vec<String> {
            Vec::new()
        }
    }

    fn read_call(host: &Host<Reads>, session: &str, n: u32) -> Event {
        let args = serde_json::json!({"path": "/etc/nginx/nginx.conf"});
        Event::Inbound(super::super::connection::Inbound {
            generation: host.worker().generation(),
            seq: 0,
            method: "peer/tool/call".into(),
            params: serde_json::json!({
                "call_id": format!("call-{n}"), "session_id": session, "turn_id": "T",
                "tool_call_id": format!("tc-{n}"), "name": "arcnix.files.read",
                "args_digest": super::super::canonical::args_digest(&args), "args": args,
                "tools_version": 1, "confirm_required": true, "timeout_ms": 180_000,
            }),
            id: None,
        })
    }

    fn results(asked: &Asked) -> Vec<Value> {
        for _ in 0..200 {
            if asked
                .lock()
                .unwrap()
                .iter()
                .any(|(m, _)| m == "peer/tool/result")
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "peer/tool/result")
            .map(|(_, params)| params.clone())
            .collect()
    }

    /// A conversation with a pending consent card, on a connected server.
    fn with_a_card() -> (Host<Reads>, Asked, tempfile::TempDir, String) {
        let (mut host, asked, root) = host_with(Level::AskBeforeContent, Reads);
        host.handle(Command::Connected {
            server: "server-1".into(),
            generation: Some(1),
        })
        .unwrap();
        let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
            panic!("a new conversation")
        };
        let call = read_call(&host, &session, 1);
        host.on_event(call);
        assert_eq!(host.view("server-1", &session).cards.len(), 1);
        (host, asked, root, session)
    }

    /// Slice 5 review 4: a host key or account change with the same permissions revokes the
    /// session's registration and answers its open cards without sending their content. The
    /// conversation stays readable.
    #[test]
    fn an_identity_change_revokes_registration_and_cards() {
        for (name, key, username) in [("host key", 7, "deploy"), ("account", 42, "root")] {
            let (mut host, asked, _root, session) = with_a_card();
            save_server_as(
                &host.settings.clone(),
                key,
                Level::AskBeforeContent,
                username,
            );
            host.handle(Command::Refresh {
                server: "server-1".into(),
            })
            .unwrap();
            let view = host.view("server-1", &session);
            assert!(view.cards.is_empty(), "{name}");
            assert!(!view.registered, "{name}");
            assert!(view.read_only.is_some(), "{name}");
            let answered = results(&asked);
            assert_eq!(answered.len(), 1, "{name}");
            assert!(!answered[0].to_string().contains("listen 80"), "{name}");
        }
    }

    /// Run again on a re-run card checks the binding as saved first: after a host-key change the
    /// card ends and the runtime is told no; unchanged, the repeat is approved.
    #[test]
    fn run_again_checks_the_saved_binding_first() {
        for changed in [true, false] {
            let (mut host, asked, _root) = host_with(Level::AskBeforeContent, Reads);
            let connected = Command::Connected {
                server: "server-1".into(),
                generation: Some(1),
            };
            host.handle(connected).unwrap();
            let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
                panic!("a new conversation")
            };
            let turn = host.worker().running(&session).unwrap().to_owned();
            let args = serde_json::json!({"path": "/etc/nginx/nginx.conf"});
            host.on_event(Event::Inbound(super::super::connection::Inbound {
                generation: host.worker().generation(),
                seq: 0,
                method: "approval/requested".into(),
                params: serde_json::json!({
                    "session_id": session, "approval_id": "ap-1", "turn_id": turn,
                    "tool_name": "arcnix_files_read", "title": "Run again?", "body": "",
                    "typed_details": {"kind": "host_tool", "host_tool": {
                        "app": "arcnix", "tool": "arcnix.files.read", "args": args,
                        "risk": "read", "outward": true, "calling_session_id": session,
                        "tool_call_id": "tc-1",
                    }},
                }),
                id: None,
            }));
            assert_eq!(host.view("server-1", &session).reruns.len(), 1);
            if changed {
                save_server(&host.settings.clone(), 7, Level::AskBeforeContent);
            }
            let rerun = Command::Rerun {
                approval_id: "ap-1".into(),
                allow: true,
            };
            host.handle(rerun).unwrap();
            let decisions = || {
                asked
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(method, _)| method == "approval/respond")
                    .map(|(_, params)| params["decision"].clone())
                    .collect::<Vec<_>>()
            };
            for _ in 0..200 {
                if !decisions().is_empty() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let expected = if changed { "deny" } else { "approve" };
            assert_eq!(decisions(), [serde_json::json!(expected)], "{changed}");
            assert!(host.view("server-1", &session).reruns.is_empty());
        }
    }

    /// Without a Refresh, a tool call and an Allow each check the binding as saved first.
    #[test]
    fn calls_and_allow_check_the_saved_binding_first() {
        // Allow on a card whose server changed host key: nothing of it is sent.
        let (mut host, asked, _root, session) = with_a_card();
        save_server(&host.settings.clone(), 7, Level::AskBeforeContent);
        host.handle(Command::Decide {
            call_id: "call-1".into(),
            allow: true,
        })
        .unwrap();
        let answered = results(&asked);
        assert_eq!(answered.len(), 1);
        assert!(!answered[0].to_string().contains("listen 80"));
        assert!(host.view("server-1", &session).cards.is_empty());

        // A new call after an account change opens no card, and the earlier card is answered.
        let (mut host, asked, _root, session) = with_a_card();
        save_server_as(&host.settings.clone(), 42, Level::AskBeforeContent, "root");
        let call = read_call(&host, &session, 2);
        host.on_event(call);
        assert!(host.view("server-1", &session).cards.is_empty());
        assert!(
            results(&asked)
                .iter()
                .all(|result| !result.to_string().contains("listen 80"))
        );

        // The control: Allow with the binding unchanged sends the snapshot.
        let (mut host, asked, _root, _) = with_a_card();
        host.handle(Command::Decide {
            call_id: "call-1".into(),
            allow: true,
        })
        .unwrap();
        assert!(results(&asked)[0].to_string().contains("listen 80"));
    }
}
