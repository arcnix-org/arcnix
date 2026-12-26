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
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::attachments::{Attachment, Source};
use super::connection::Event;
use super::conversations::{Index, Refused, Standing};
use super::executor::{self, Card, Decision, Kind, RunCard, ToolClass, ToolHost};
use super::journal::Journal;
use super::locals::{self, Local, Place, Site};
use super::reader::{ReadDone, RunNews};
use super::redaction::Redactor;
use super::runtime::{Layout, Snapshot};
use super::servers::{self, Identity};
use super::session::{Blocked, SendError};
use super::settings::freshness;
use super::worker::{Bound, Carried, Checks, Item, Question, RerunCard, Sent, Worker};
use super::{local_files, server_tools};
use crate::config::model::AppConfig;
use crate::config::store::ConfigStore;

const REOPEN_HISTORY: &str = "This conversation is read-only. Reopen it from History to retry.";
const RETRY_SYNC: &str = "The conversation could not be synced. Reopen it from History to retry.";

/// What the panel asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Sends text in `session`, or in a new conversation with the server when `session` is `None`.
    Send {
        server: String,
        session: Option<String>,
        text: String,
        /// The destination the panel showed when the person sent it.
        expected: Expected,
        /// The context block the panel showed as chips (F1), bounded and redacted again here.
        context: Option<Box<super::context_block::Context>>,
        /// The attachments the person added, as their chips previewed them. Each must have been
        /// made for this server identity and recipient; they are redacted again when sent.
        attachments: Vec<super::attachments::Attachment>,
    },
    /// Ask Copilot (design: Entry points): makes an attachment of what the person chose, redacted
    /// with the server's live connection. `content` is what the desktop read, or why it could
    /// not. Nothing is sent.
    Attach {
        server: String,
        source: super::attachments::Source,
        label: String,
        content: Result<String, String>,
        /// The destination the panel showed.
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
    /// The person approved the card of a command (M2b) or a file edit (M2c), as it was shown to
    /// them. Declining one is
    /// [`Command::Decide`].
    ApproveRun(super::executor::Approval),
    /// The person checked what became of earlier commands whose outcome is unknown, by their
    /// operations. It approves nothing.
    CheckRuns {
        server: String,
        ops: Vec<String>,
    },
    /// Stops waiting for an approved command. One that was sent may go on on the server.
    StopRun {
        call_id: String,
    },
    /// Looks at the file of an edit whose outcome is unknown (M2c). It settles nothing.
    InspectRun {
        call_id: String,
    },
    /// The person's answer to a re-run card.
    Rerun {
        approval_id: String,
        allow: bool,
    },
    /// The server's SSH connection was made (its generation, and the server identity it
    /// authenticated: [`servers::authenticated`]) or lost (`None` for both). Reads go through it
    /// only while that identity is the one saved for the server.
    Connected {
        server: String,
        generation: Option<u64>,
        authenticated: Option<Identity>,
    },
    /// A local place's workspace opened (M3b): what `server` names is `local`, not a server. Sent
    /// before its [`Command::Connected`]. Refused in a build that does not let the copilot work
    /// with local places.
    Local {
        server: String,
        local: Local,
    },
    /// The server's settings may have changed: sessions whose tools no longer match are
    /// unregistered until their next message.
    Refresh {
        server: String,
    },
    /// Shows a saved conversation of the server: `session`, from History, or with `None` the most
    /// recent one the server's identity can continue with the current provider, if any (design:
    /// Conversations, Default). One this process has not shown yet is rebuilt from the runtime's
    /// transcript. One of an earlier identity or another provider is opened only to be read.
    Open {
        server: String,
        session: Option<String>,
    },
    /// Lists the server's conversations for History.
    History {
        server: String,
    },
    /// Continue with this provider (design: Recipient binding): rebinds a conversation bound to
    /// another provider to the current one, after the panel showed what its next message sends.
    /// `expected` is the destination the panel showed; if it moved, nothing is rebound.
    Continue {
        server: String,
        session: String,
        expected: Expected,
    },
    /// Renames a conversation of the server.
    Rename {
        server: String,
        session: String,
        title: String,
    },
}

/// A conversation as History lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub session: String,
    /// Empty while it has none.
    pub title: String,
    /// The provider it is bound to.
    pub provider: String,
    /// Unix seconds.
    pub last_used: i64,
    /// Why it can only be read, when it can.
    pub read_only: Option<&'static str>,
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
    /// A WSL distribution not opened since Arcnix started, so its identity is not known.
    NotOpened,
    Config(String),
    Index(String),
    Open(String),
    Send(SendError),
    /// No runtime runs: why.
    Stopped(String),
    /// The recipient, the runtime or the server's identity changed after the message was sent.
    Moved,
    /// The journal could not record that an earlier command was checked.
    NotRecorded,
}

impl Refusal {
    pub fn message(&self) -> String {
        match self {
            Self::UnknownServer => "This server is no longer in Arcnix.".into(),
            Self::Untrusted => {
                "Connect to this server once and trust its host key to use the copilot.".into()
            }
            Self::NotOpened => NOT_OPENED.into(),
            Self::Config(error) | Self::Index(error) | Self::Open(error) | Self::Stopped(error) => {
                error.clone()
            }
            Self::Moved => "Where this message would go changed after you sent it, so it was not \
                            sent. Check the panel and send it again."
                .into(),
            Self::NotRecorded => {
                "Arcnix could not record that you checked it. Nothing changed.".into()
            }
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
    /// The server's conversations, most recently used first.
    History(Vec<Listed>),
    /// An attachment for the server's composer.
    Attached {
        server: String,
        attachment: Attachment,
    },
    Nothing,
}

/// Why a WSL distribution's conversations cannot be used yet. Arcnix never starts one for this.
pub const NOT_OPENED: &str = "Open this WSL distribution to use the copilot.";
/// Why an attachment was skipped.
pub const NO_LOCAL_FILES: &str = "Arcnix cannot check files here yet, so it does not send this.";
pub const NOT_CONNECTED: &str =
    "Arcnix is not connected to this server, so it cannot redact this. Reconnect and add it again.";
/// The same for a local place.
pub const NOT_IN_FRONT: &str = "The copilot works here only while this workspace is open in front. Open it and add this again.";
pub const NEVER_SENT: &str = "Arcnix never sends this file.";
pub const THROUGH_A_LINK: &str = "This path goes through a link, so Arcnix does not send it. Ask Copilot on the file it leads to.";
pub const PATH_UNCHECKED: &str =
    "Arcnix could not check this file's path on the server, so it does not send it.";

/// A conversation as the panel shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConversationView {
    pub items: Vec<Item>,
    pub cards: Vec<Card>,
    pub questions: Vec<Question>,
    /// Requests to repeat a read whose outcome is unknown.
    pub reruns: Vec<RerunCard>,
    /// The commands waiting for the person's approval (M2b).
    pub runs: Vec<RunCard>,
    pub drafts: Vec<String>,
    pub running: bool,
    /// Whether the session's tools are registered on the current connection.
    pub registered: bool,
    /// Why the conversation can only be read, when it can.
    pub read_only: Option<&'static str>,
    /// Its title; empty while it has none.
    pub title: String,
    /// The provider it is bound to, while that is another than the runtime's: it can be continued
    /// with the current one.
    pub other_provider: Option<String>,
}

/// The server as the saved configuration has it now, or a local place as its workspace found it.
struct Target {
    server: String,
    account: String,
    place: Place,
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
    /// Each server's SSH connection: its generation and the identity it authenticated.
    ssh: HashMap<String, Option<(u64, Identity)>>,
    /// What each registered session was opened for. Any difference from the saved configuration
    /// revokes or renews the registration (slice 5 review 4).
    bindings: HashMap<String, Binding>,
    /// A first send blocked before the runtime received it. The panel still
    /// sends session=None on retry, so remember this server's empty session.
    pending_starts: HashMap<String, String>,
    /// Text a restart interrupted, offered back by session.
    returned: HashMap<String, Vec<String>>,
    /// What each server's reads may use, as last seen: its account and connected SSH generation,
    /// authenticated as the identity saved; `None` when it may read through nothing.
    transports: HashMap<String, Option<executor::Identity>>,
    /// What this build lets the copilot ask for: no session registers the tools of any other.
    gates: servers::Gates,
    /// The local places opened since Arcnix started (M3b), by the id of their target. `None` in a
    /// build that does not let the copilot work with them.
    locals: Option<HashMap<String, Local>>,
    /// Whether this build runs approved commands on this computer.
    local_commands: bool,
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
    /// News of a command approved before the runtime stopped. Its card can no longer be approved.
    pub fn on_run(&mut self, news: RunNews) {
        let (session, _) = news.of();
        if let Some(carried) = self.carried.iter_mut().find(|c| c.session == session) {
            carried.transcript.on_run(news, false);
        }
    }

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

/// Reads the saved configuration in the step that sends a command: the settings, the server's
/// identity, account and address must be what the command was approved for, also when nothing
/// applied a change yet.
fn authority(settings: PathBuf, snapshot: Snapshot) -> executor::Authority {
    Box::new(move |connected| {
        let current = freshness(&settings).is_ok_and(|now| snapshot.is_current(&now));
        if !current {
            return Err(Kind::ConfigChanged);
        }
        let config = ConfigStore::at(settings.clone())
            .load()
            .map_err(|_| Kind::ConfigChanged)?;
        let mut known = config.servers.iter();
        let Some(profile) = known.find(|profile| profile.id == connected.server) else {
            // No saved server. This computer is asked anew what it is: nothing said earlier counts.
            // A distribution is always a saved profile, so it never gets here.
            return Local::this_computer()
                .filter(|local| {
                    local.account == connected.account
                        && connected.authenticated == Some(local.identity(&connected.server))
                })
                .map(|_| locals::HERE.to_owned())
                .ok_or(Kind::IdentityChanged);
        };
        if profile.username != connected.account {
            return Err(Kind::IdentityChanged);
        }
        // The address of the very profile whose identity was just compared.
        servers::identity(&config, profile)
            .filter(|identity| connected.authenticated.as_ref() == Some(identity))
            .map(|_| servers::address(profile))
            .ok_or(Kind::IdentityChanged)
    })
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
            pending_starts: HashMap::new(),
            returned: HashMap::new(),
            transports: HashMap::new(),
            gates: servers::Gates::default(),
            locals: None,
            local_commands: false,
        }
    }

    /// Lets the copilot work with this computer and WSL distributions (M3b), each once its
    /// workspace opened. They register the tools of [`locals::tools`], whatever servers may do.
    pub fn with_locals(mut self, locals: bool) -> Self {
        self.locals = locals.then(HashMap::new);
        self
    }

    /// Lets this host register the command tool where a server allows it, and run what the person
    /// approves (M2b). `journal` outlives the host: commands do.
    pub fn with_commands(mut self, journal: Arc<Mutex<Journal>>) -> Self {
        self.carry_out(journal);
        self.gates.commands = true;
        self
    }

    /// As [`Self::with_commands`], for file edits (M2c). Both use the same journal.
    pub fn with_edits(mut self, journal: Arc<Mutex<Journal>>) -> Self {
        self.carry_out(journal);
        self.gates.edits = true;
        self
    }

    /// As [`Self::with_commands`], for commands on this computer (M3b), whatever servers may do.
    pub fn with_local_commands(mut self, journal: Arc<Mutex<Journal>>) -> Self {
        self.carry_out(journal);
        self.local_commands = true;
        self
    }

    fn carry_out(&self, journal: Arc<Mutex<Journal>>) {
        self.worker.enable_commands(executor::Commands {
            journal,
            authority: authority(self.settings.clone(), self.snapshot.clone()),
        });
    }

    /// Lets this host register task proposals (M2a).
    pub fn with_changes(mut self, changes: bool) -> Self {
        self.gates.tasks = changes;
        self
    }

    /// Retires this host's connection: its registrations, cards and questions end, and nothing more
    /// is written on it. Its conversations are handed to the next host.
    pub fn retire(mut self) -> Handover {
        self.worker.flush_cursors(&mut self.index, None);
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
        let target = self.target(&server);
        self.retire_transports(&server, target.as_ref().ok());
        let target = match target {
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

    pub(super) fn index_requires_reload(&self) -> bool {
        self.index.reload_required()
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
                    .map(|profile| profile.id.as_str())
                    .chain(self.locals.iter().flatten().map(|(id, _)| id.as_str()))
                    .filter_map(|id| Some((id.to_owned(), self.find(&config, id).ok()?.identity)))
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
        self.find(&config, server)
    }

    /// What `server` names now. A server is known by its saved profile and trusted host key only,
    /// and a local place by what its workspace found only: neither ever stands in for the other. A
    /// WSL profile is one or the other by how it is saved to connect now.
    fn find(&self, config: &AppConfig, server: &str) -> Result<Target, Refusal> {
        #[cfg(test)]
        tests::TARGET_LOOKUPS.set(tests::TARGET_LOOKUPS.get() + 1);
        let profile = config.servers.iter().find(|profile| profile.id == server);
        if let Some(opened) = &self.locals {
            let distribution = profile.and_then(|profile| profile.direct_wsl());
            let local = opened.get(server).filter(|local| match &local.site {
                Site::Computer => profile.is_none(),
                Site::Wsl(name) => distribution == Some(name),
            });
            if let Some(local) = local {
                let place = local.place();
                return Ok(Target {
                    server: server.to_owned(),
                    account: local.account.clone(),
                    place,
                    identity: local.identity(server),
                    tools: locals::tools(place, self.local_commands && local.takes_commands())
                        .unwrap_or_default(),
                });
            }
            if distribution.is_some() {
                return Err(Refusal::NotOpened);
            }
        }
        let profile = profile.ok_or(Refusal::UnknownServer)?;
        Ok(Target {
            server: server.to_owned(),
            account: profile.username.clone(),
            place: Place::Server,
            identity: servers::identity(config, profile).ok_or(Refusal::Untrusted)?,
            tools: servers::tools(self.gates),
        })
    }

    /// The server's SSH connection, if it authenticated the identity saved now. One made for
    /// another host, port, account or host key serves no read until the server connects again.
    fn connection(&self, target: &Target) -> Option<(u64, Identity)> {
        self.ssh
            .get(&target.server)
            .cloned()
            .flatten()
            .filter(|(_, authenticated)| *authenticated == target.identity)
    }

    fn executor_identity(&self, target: &Target) -> executor::Identity {
        let connection = self.connection(target);
        executor::Identity {
            server: target.server.clone(),
            account: target.account.clone(),
            ssh_generation: connection.as_ref().map(|(generation, _)| *generation),
            authenticated: connection.map(|(_, authenticated)| authenticated),
        }
    }

    /// The server's conversations for History, with what each allows now. Readable whatever the
    /// server allows now: without an identity, every one is read-only.
    fn listed(&self, server: &str) -> Vec<Listed> {
        // Keep history accessible without opening a session for an unconfirmed binding.
        let binding_error = self
            .index
            .pending_refusal()
            .map(|refused| refused.message());
        let identity = self.target(server).ok().map(|target| target.identity);
        self.index
            .history(server, identity.as_ref(), self.snapshot.recipient())
            .into_iter()
            .map(|(conversation, standing)| Listed {
                read_only: match standing {
                    // An interrupted first open cannot be resumed; it can still be read.
                    Standing::Current => self
                        .index
                        .opening(&conversation.session_id)
                        .err()
                        .map(|refused| refused.message())
                        .or(binding_error),
                    Standing::PreviousIdentity => Some(Refused::PreviousIdentity.message()),
                    Standing::OtherRecipient => Some(Refused::OtherRecipient.message()),
                },
                session: conversation.session_id,
                title: conversation.title,
                provider: conversation.provider,
                last_used: conversation.last_used,
            })
            .collect()
    }

    /// [`Command::Open`].
    fn open(&mut self, server: &str, session: Option<String>) -> Result<Done, Refusal> {
        let target = self.target(server)?;
        let session = match session {
            Some(session) => session,
            // The most recent one that can continue: an interrupted first open must not hide the
            // previous usable conversation.
            None => match self.listed(server).into_iter().find(|listed| {
                listed.read_only.is_none()
                    || listed.read_only == Some(Refused::UnconfirmedBinding.message())
            }) {
                Some(listed) => listed.session,
                None => return Ok(Done::Nothing),
            },
        };
        let listed = self
            .listed(server)
            .into_iter()
            .find(|listed| listed.session == session)
            .ok_or_else(|| Refusal::Open(Refused::Unknown.message().into()))?;
        // Opening from History retries registration. A failed retry need not
        // hide messages the worker can still show without a registration.
        let writable = listed.read_only.is_none()
            || listed.read_only == Some(Refused::UnconfirmedBinding.message());
        if writable && let Err(error) = self.ensure_open(&session, &target) {
            self.worker.revoke(&session);
            self.bindings.remove(&session);
            if !self.worker.shows(&session)
                && self.items(&session).is_empty()
                && !matches!(
                    error,
                    Refusal::Send(SendError::Blocked(Blocked::Conversation(
                        Refused::UnconfirmedBinding
                    )))
                )
            {
                return Err(error);
            }
        }
        if self.worker.server_of(&session).is_none() {
            // Read from the runtime's local transcript: the session is not opened, and no
            // tool is registered for it.
            let bound = Bound {
                conversation: session.clone(),
                server: server.to_owned(),
                account: target.account.clone(),
                place: target.place,
            };
            self.worker
                .show_to_read(&session, bound)
                .map_err(|error| Refusal::Open(format!("{error:?}")))?;
        }
        self.worker.restore(&session);
        if self.pending_starts.get(server) == Some(&session) {
            self.pending_starts.remove(server);
        }
        Ok(Done::Shown(session))
    }

    /// A title as the index keeps it (design: Titles): redacted like what is sent automatically,
    /// with the secrets of the server's live connection when it has one. The index cuts it to one
    /// line of 60 characters. Titles are never sent anywhere.
    fn redacted_title(&self, target: Option<&Target>, title: &str) -> String {
        let secrets = target
            .and_then(|target| {
                self.worker
                    .pool()
                    .host()
                    .current_secrets(&self.executor_identity(target))
            })
            .unwrap_or_default();
        super::redaction::Redactor::new(secrets).text(title).0
    }

    /// Titles an untitled conversation from the person's first message.
    fn title_untitled(&mut self, session: &str, target: &Target, text: &str) {
        if self
            .index
            .conversation(session)
            .is_some_and(|conversation| conversation.title.is_empty())
        {
            let title = self.redacted_title(Some(target), text);
            let _ = self.index.set_title(session, &title);
        }
    }

    /// Registers the session with what the server allows now, unless that is what it holds.
    fn ensure_open(&mut self, session: &str, target: &Target) -> Result<(), Refusal> {
        self.index
            .check(session, &target.identity, self.snapshot.recipient())
            .map_err(|refused| Refusal::Send(SendError::Blocked(Blocked::Conversation(refused))))?;
        self.register(session, target)
    }

    /// The caller checked the binding or has explicit consent to change its recipient.
    fn register(&mut self, session: &str, target: &Target) -> Result<(), Refusal> {
        let binding = Binding {
            identity: target.identity.clone(),
            account: target.account.clone(),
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
            server: target.server.clone(),
            account: target.account.clone(),
            place: target.place,
        };
        let identity = self.executor_identity(target);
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

    pub fn handle(&mut self, command: Command) -> Result<Done, Refusal> {
        match command {
            Command::Send {
                server,
                session,
                text,
                expected,
                context,
                attachments,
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
                // An attachment made for another identity or recipient never goes (the panel
                // drops them when the recipient changes).
                if attachments.iter().any(|attachment| {
                    attachment.identity != target.identity
                        || attachment.recipient != self.snapshot.recipient()
                }) {
                    return Err(Refusal::Moved);
                }
                let new = session.is_none();
                let session = match session {
                    Some(session) => session,
                    None => match self.pending_starts.remove(&server).filter(|session| {
                        self.index
                            .conversation(session)
                            .is_some_and(|conversation| {
                                conversation.identity == target.identity
                                    && conversation.recipient == self.snapshot.recipient()
                            })
                    }) {
                        Some(pending) => pending,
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
                    },
                };
                if let Err(error) = self.ensure_open(&session, &target) {
                    if new
                        && matches!(
                            error,
                            Refusal::Send(SendError::Blocked(Blocked::Conversation(
                                Refused::UnconfirmedBinding
                            )))
                        )
                    {
                        self.pending_starts.insert(server, session);
                    }
                    return Err(error);
                }
                if self.pending_starts.get(&server) == Some(&session) {
                    self.pending_starts.remove(&server);
                }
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
                match self.worker.send_with(
                    &checks,
                    &ticket,
                    &text,
                    attachments,
                    context.map(|context| *context),
                ) {
                    Ok(sent) => {
                        let _ = self.index.touch(&session, now());
                        if matches!(sent, Sent::Turn(_)) {
                            self.title_untitled(&session, &target, &text);
                        }
                        Ok(Done::Shown(session))
                    }
                    Err(error) => {
                        // A failed first tool-list flush can block the final checkpoint too.
                        if new
                            && matches!(
                                error,
                                SendError::Blocked(Blocked::Conversation(
                                    Refused::UnconfirmedBinding
                                ))
                            )
                        {
                            self.pending_starts.insert(server, session);
                        }
                        Err(Refusal::Send(error))
                    }
                }
            }
            Command::Open { server, session } => self.open(&server, session),
            Command::History { server } => Ok(Done::History(self.listed(&server))),
            Command::Attach {
                server,
                source,
                label,
                content,
                expected,
            } => {
                let target = self.target(&server)?;
                if expected.recipient != self.snapshot.recipient()
                    || expected.identity.as_ref() != Some(&target.identity)
                {
                    return Err(Refusal::Moved);
                }
                let recipient = self.snapshot.recipient().to_owned();
                let secrets = self
                    .worker
                    .pool()
                    .host()
                    .current_secrets(&self.executor_identity(&target));
                let not_connected = match target.place {
                    Place::Server => NOT_CONNECTED,
                    Place::Computer | Place::Wsl => NOT_IN_FRONT,
                };
                let attachment = match secrets {
                    None => Attachment::skipped(
                        source,
                        &label,
                        not_connected,
                        &Redactor::new([]),
                        target.identity,
                        &recipient,
                    ),
                    Some(secrets) => {
                        let redactor = Redactor::new(secrets);
                        // The never-sent list holds for every entry point that names a file
                        // (review 4): Files and the editor alike.
                        let file = matches!(source, Source::File | Source::Editor);
                        let excluded = file
                            && match target.place {
                                Place::Server => server_tools::excluded(&label),
                                // Arcnix's own folders were checked when the file was read.
                                Place::Computer | Place::Wsl => local_files::never_read(&label),
                            };
                        match content {
                            _ if file && target.place == Place::Wsl => Attachment::skipped(
                                source,
                                &label,
                                NO_LOCAL_FILES,
                                &redactor,
                                target.identity,
                                &recipient,
                            ),
                            _ if excluded => Attachment::skipped(
                                source,
                                &label,
                                NEVER_SENT,
                                &redactor,
                                target.identity,
                                &recipient,
                            ),
                            Ok(content) => Attachment::prepare(
                                source,
                                &label,
                                &content,
                                &redactor,
                                target.identity,
                                &recipient,
                            ),
                            Err(reason) => Attachment::skipped(
                                source,
                                &label,
                                &reason,
                                &redactor,
                                target.identity,
                                &recipient,
                            ),
                        }
                    }
                };
                Ok(Done::Attached { server, attachment })
            }
            Command::Continue {
                server,
                session,
                expected,
            } => {
                let target = self.target(&server)?;
                // As for a send: the provider the panel named is the one it binds to.
                if expected.recipient != self.snapshot.recipient()
                    || expected.generation != self.worker.generation()
                    || expected.identity.as_ref() != Some(&target.identity)
                {
                    return Err(Refusal::Moved);
                }
                let recipient = self.snapshot.recipient().to_owned();
                match self.index.check(&session, &target.identity, &recipient) {
                    Ok(_) | Err(Refused::OtherRecipient) => {}
                    Err(refused) => return Err(Refusal::Index(refused.message().into())),
                }
                // Keep the original read-only binding until the checked reopen succeeds.
                // The host handles no sends or tool calls between registration and rebind.
                self.register(&session, &target)?;
                if let Err(error) =
                    self.index
                        .rebind(&session, &target.identity, &recipient, &self.provider)
                {
                    self.worker.revoke(&session);
                    self.bindings.remove(&session);
                    return Err(Refusal::Index(format!("{error:#}")));
                }
                Ok(Done::Shown(session))
            }
            Command::Rename {
                server,
                session,
                title,
            } => {
                if !self.listed(&server).iter().any(|c| c.session == session) {
                    return Err(Refusal::Index(
                        super::conversations::Refused::Unknown.message().into(),
                    ));
                }
                let target = self.target(&server).ok();
                let title = self.redacted_title(target.as_ref(), &title);
                self.index
                    .set_title(&session, &title)
                    .map_err(|error| Refusal::Index(format!("{error:#}")))?;
                Ok(Done::History(self.listed(&server)))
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
            Command::ApproveRun(approval) => {
                // The card's session must still hold, as saved now.
                let session = self
                    .worker
                    .runs()
                    .find(|card| card.call_id == approval.call_id)
                    .map(|card| card.session_id.clone());
                if let Some(session) = session {
                    self.refresh_session(&session);
                }
                self.worker.approve_run(approval, Instant::now());
                Ok(Done::Nothing)
            }
            Command::CheckRuns { ops, .. } => {
                if self.worker.check_runs(&ops) {
                    Ok(Done::Nothing)
                } else {
                    Err(Refusal::NotRecorded)
                }
            }
            Command::StopRun { call_id } => {
                self.worker.stop_run(&call_id);
                Ok(Done::Nothing)
            }
            Command::InspectRun { call_id } => {
                self.worker.inspect_run(&call_id);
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
            Command::Connected {
                server,
                generation,
                authenticated,
            } => {
                self.ssh
                    .insert(server.clone(), generation.zip(authenticated));
                let target = self.target(&server);
                // Whatever the server's permission or trust now: the old connection goes.
                self.retire_transports(&server, target.as_ref().ok());
                Ok(Done::Nothing)
            }
            Command::Local { server, local } => {
                let Some(locals) = &mut self.locals else {
                    return Err(Refusal::UnknownServer);
                };
                if locals.insert(server.clone(), local.clone()) != Some(local) {
                    // Another distribution or account under the same id: nothing bound to the one
                    // before may go on, whatever connection was reported.
                    self.ssh.remove(&server);
                    for session in self.worker.sessions_of(&server) {
                        self.refresh_session(&session);
                    }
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
        // Servers whose sessions are gone may still have connections.
        let servers: Vec<String> = self.transports.keys().cloned().collect();
        for server in servers {
            let target = self.target(&server);
            self.retire_transports(&server, target.as_ref().ok());
        }
    }

    /// Closes every reader connection of `server` that reads may no longer use: any but the
    /// one of its saved account at the SSH generation connected now, and only if that connection
    /// authenticated the identity saved now. When the server is gone or untrusted (`target` is
    /// `None`), or disconnected, that is all of them; when its identity or account changed, the
    /// connection of the same generation closes too, since it was authenticated for the old one.
    /// When what reads may use changed, the server's sessions are told, so their open cards and
    /// reads are answered and no new read is admitted until it connects again as saved. It never
    /// opens anything and does not wait.
    fn retire_transports(&mut self, server: &str, target: Option<&Target>) {
        let now = target
            .map(|target| self.executor_identity(target))
            .filter(executor::Identity::connected);
        let before = self.transports.insert(server.to_owned(), now.clone());
        self.worker.pool().end_server(server, now.as_ref());
        if let Some(target) = target
            && before.as_ref() != Some(&now)
        {
            let connection = self.connection(target);
            self.worker
                .identity_changed(server, &target.account, connection);
        }
    }

    /// Answers the consent cards whose time ran out.
    pub fn tick(&mut self, now: Instant) {
        self.worker.expire_due(now);
        self.worker.flush_cursors(&mut self.index, Some(now));
    }

    /// Every opened conversation as the panel shows it, by session.
    pub fn views(&self) -> Vec<(String, ConversationView)> {
        self.snapshot_views(None).unwrap_or_default()
    }

    /// Compare with the sorted panel snapshot before copying any transcript. Read the
    /// configuration once for this snapshot only. Sends and tool calls still check it afresh.
    pub(super) fn snapshot_views(
        &self,
        previous: Option<&mut [(String, ConversationView)]>,
    ) -> Option<Vec<(String, ConversationView)>> {
        let mut sessions = self.worker.sessions();
        sessions.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let config = (!sessions.is_empty())
            .then(|| ConfigStore::at(self.settings.clone()).load().ok())
            .flatten();
        // Resolve each server only once, even when many conversations share
        // it. Neither a successful lookup nor a refusal outlives this snapshot.
        let mut targets = HashMap::new();
        let mut views: Vec<_> = sessions
            .into_iter()
            .map(|(session, server)| {
                let target = targets.entry(server).or_insert_with_key(|server| {
                    config
                        .as_ref()
                        .and_then(|config| self.find(config, server).ok())
                });
                let view = self.view_details(&session, target.as_ref());
                (session, view)
            })
            .collect();
        if let Some(previous) = previous
            && previous.len() == views.len()
            && previous
                .iter_mut()
                .zip(&views)
                .all(|((id, old), (session, details))| {
                    if id != session || old.items != self.items(session) {
                        return false;
                    }
                    // Compare all remaining fields with derived equality, without cloning the
                    // items.
                    let items = std::mem::take(&mut old.items);
                    let same = old == details;
                    old.items = items;
                    same
                })
        {
            return None;
        }
        for (session, view) in &mut views {
            view.items = self.items(session).to_vec();
        }
        Some(views)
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

    /// A read finished. Its session's binding is checked against the saved configuration first,
    /// as for a call, so a server or permission change saved while it was read is applied before
    /// anything it read can leave.
    pub fn on_read_done(&mut self, done: ReadDone) -> Option<String> {
        if done.ticket.generation != self.worker.generation() {
            return None;
        }
        let session = done.ticket.session_id.clone();
        self.refresh_session(&session);
        // The clock after the checks: the time they took counts against the read's deadline.
        self.worker.on_read_done(done, Instant::now())
    }

    /// Applies every read result as it arrives, until no read is left. For tests.
    #[cfg(test)]
    pub(crate) fn finish_reads(&mut self) {
        while let Some(done) = self.worker.next_read() {
            self.on_read_done(done);
        }
    }

    /// News of an approved command, perhaps one an earlier runtime asked for.
    pub fn on_run(&mut self, news: RunNews) -> String {
        self.worker.on_run(news)
    }

    /// A conversation as the panel shows it, read-only when it is not the server's current
    /// identity's or not bound to the runtime's recipient.
    pub fn view(&self, server: &str, session: &str) -> ConversationView {
        let mut view = self.view_details(session, self.target(server).ok().as_ref());
        view.items = self.items(session).to_vec();
        view
    }

    fn items(&self, session: &str) -> &[Item] {
        self.worker
            .transcript(session)
            .map(|transcript| transcript.items())
            .unwrap_or_default()
    }

    fn view_details(&self, session: &str, target: Option<&Target>) -> ConversationView {
        let registered = self.worker.ticket(session).is_some();
        let read_only = match target {
            Some(target) => self
                .index
                .binding(session, &target.identity, self.snapshot.recipient())
                .err()
                .map(|refused| refused.message())
                .or_else(|| self.index.opening(session).err().map(|e| e.message()))
                .or_else(|| self.index.pending_refusal().map(|_| RETRY_SYNC))
                .or_else(|| (!registered).then_some(REOPEN_HISTORY)),
            None => Some("Read-only"),
        };
        ConversationView {
            items: Vec::new(),
            cards: self
                .worker
                .cards()
                .filter(|card| card.session_id == session)
                .cloned()
                .collect(),
            runs: self
                .worker
                .runs()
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
            registered,
            read_only,
            title: self
                .index
                .conversation(session)
                .map(|conversation| conversation.title.clone())
                .unwrap_or_default(),
            other_provider: self
                .index
                .conversation(session)
                .filter(|_| read_only == Some(Refused::OtherRecipient.message()))
                .map(|conversation| {
                    self.index
                        .previous_provider(session)
                        .unwrap_or(&conversation.provider)
                        .to_owned()
                }),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use super::super::conversations::OpenRefused;
    use super::super::session::tests::{World, faithful, methods, runtime};
    use super::super::testing::Gate;
    use super::*;
    use crate::config::model::ServerProfile;

    struct NoTools;
    impl ToolHost for NoTools {
        fn fetch(&self, _: &executor::Fetch<'_>) -> Result<Value, String> {
            Err("not in this test".into())
        }
        fn known_secrets(&self, _: &executor::Identity, _: Option<u64>) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn current_secrets(&self, _: &executor::Identity) -> Option<Vec<String>> {
            Some(Vec::new())
        }
    }

    fn fingerprint(byte: u8) -> String {
        use base64::Engine;
        format!(
            "SHA256:{}",
            base64::engine::general_purpose::STANDARD_NO_PAD.encode([byte; 32])
        )
    }

    /// Saves the server at host key `key`.
    pub(crate) fn save_server(settings: &std::path::Path, key: u8) {
        save_server_as(settings, key, "deploy");
    }

    pub(crate) fn save_server_as(settings: &std::path::Path, key: u8, username: &str) {
        save_server_at(settings, key, username, ("web-01.example.net", 22));
    }

    /// Saves the server at `address`, trusting host key `key` there.
    pub(crate) fn save_server_at(
        settings: &std::path::Path,
        key: u8,
        username: &str,
        (address, port): (&str, u16),
    ) {
        let store = ConfigStore::at(settings.to_path_buf());
        let mut config = store.load().unwrap();
        let profile = ServerProfile {
            id: "server-1".into(),
            name: "Web".into(),
            host: address.into(),
            port,
            username: username.into(),
            ..ServerProfile::default()
        };
        config.trusted_hosts.clear();
        config
            .trust_host(&profile.host, port, &fingerprint(key))
            .unwrap();
        config.servers.retain(|p| p.id != profile.id);
        config.servers.push(profile);
        store.save(&config).unwrap();
    }

    type Asked = super::super::session::tests::Asked;

    fn host() -> (Host<NoTools>, Asked, tempfile::TempDir) {
        host_with(NoTools)
    }

    /// The server's SSH connection at `generation`, authenticated as the identity saved now.
    pub(crate) fn connected<H: ToolHost>(host: &Host<H>, server: &str, generation: u64) -> Command {
        let target = host.target(server).expect("a saved, trusted server");
        Command::Connected {
            server: server.into(),
            generation: Some(generation),
            authenticated: Some(target.identity),
        }
    }

    fn host_with<H: ToolHost>(tools: H) -> (Host<H>, Asked, tempfile::TempDir) {
        let world = World::new();
        save_server(&world.settings, 42);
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
            context: None,
            attachments: Vec::new(),
        }
    }

    /// A message with its own text, as the panel sends it.
    fn send_text<H: ToolHost>(host: &Host<H>, session: Option<&str>, text: &str) -> Command {
        let Command::Send {
            server,
            session,
            expected,
            context,
            ..
        } = send(host, "server-1", session)
        else {
            unreachable!()
        };
        Command::Send {
            server,
            session,
            text: text.into(),
            expected,
            context,
            attachments: Vec::new(),
        }
    }

    /// What the runtime keeps of a short conversation, as `session/hydrate` gives it.
    fn kept(question: &str) -> Value {
        serde_json::json!({
            "session_id": "S",
            "cursor": {"stream": "S", "seq": 9},
            "messages": [
                {"seq": 0, "role": "user", "thread_id": "T1", "content": question,
                 "persisted_at": "2026-12-18T00:00:00Z"},
                {"seq": 1, "role": "assistant", "thread_id": "T1", "message_id": "m1",
                 "content": "nginx is stopped.", "persisted_at": "2026-12-18T00:00:01Z"},
            ],
            "projection_thread_sequences": {"T1": 5},
        })
    }

    /// Arcnix started again over the same copilot folder and settings: a new runtime, whose
    /// `session/hydrate` answers `transcript`, and a host that has shown nothing yet.
    fn restarted<H: ToolHost>(host: Host<H>, transcript: Value) -> (Host<NoTools>, Asked) {
        restarted_with(
            host,
            Box::new(move |method, params| {
                if method == "session/hydrate" {
                    transcript.clone()
                } else {
                    faithful(method, params)
                }
            }),
        )
    }

    fn restarted_with<H: ToolHost>(
        host: Host<H>,
        answer: super::super::testing::Answer,
    ) -> (Host<NoTools>, Asked) {
        let Host {
            snapshot,
            layout,
            settings,
            provider,
            ..
        } = host;
        let (connection, asked) = runtime(answer);
        let worker = Worker::new(Arc::new(connection), &snapshot, Arc::new(NoTools));
        let index = Index::load(layout.base()).unwrap();
        let host = Host::new(worker, index, snapshot, layout, settings, provider);
        (host, asked)
    }

    fn count(asked: &Asked, method: &str) -> usize {
        methods(asked).iter().filter(|m| *m == method).count()
    }

    thread_local! {
        pub(super) static TARGET_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn idle_snapshots_read_once_and_resolve_each_distinct_server_once() {
        use crate::config::store::DOCUMENT_READS;

        let (mut host, _, _root) = host();
        let target = host.target("server-1").unwrap();
        let mut opened = 0;
        for size in [0, 1, 20, 100] {
            while opened < size {
                let session = host
                    .index
                    .start("server-1", &target.identity, "other", "Other", opened)
                    .unwrap()
                    .session_id;
                host.worker
                    .show_to_read(
                        &session,
                        Bound {
                            conversation: session.clone(),
                            server: target.server.clone(),
                            account: target.account.clone(),
                            place: target.place,
                        },
                    )
                    .unwrap();
                opened += 1;
            }
            let mut views = host.views();
            assert_eq!(views.len(), size as usize);
            let reads = DOCUMENT_READS.get();
            let lookups = TARGET_LOOKUPS.get();
            for _ in 0..3 {
                assert!(host.snapshot_views(Some(&mut views)).is_none());
            }
            let expected = if size == 0 { 0 } else { 3 };
            assert_eq!(DOCUMENT_READS.get() - reads, expected, "{size} sessions");
            assert_eq!(TARGET_LOOKUPS.get() - lookups, expected, "{size} sessions");
        }

        // A missing server is a separate lookup, shared only by its own sessions.
        for session in ["missing-a", "missing-b"] {
            host.worker
                .show_to_read(
                    session,
                    Bound {
                        conversation: session.into(),
                        server: "missing".into(),
                        account: target.account.clone(),
                        place: target.place,
                    },
                )
                .unwrap();
        }
        let lookups = TARGET_LOOKUPS.get();
        let views = host.views();
        assert_eq!(TARGET_LOOKUPS.get() - lookups, 2);
        for (id, view) in views {
            let expected = if id.starts_with("missing-") {
                "Read-only"
            } else {
                Refused::OtherRecipient.message()
            };
            assert_eq!(view.read_only, Some(expected));
        }
    }

    #[test]
    fn snapshots_recheck_saved_identity_and_keep_unchanged_transcripts() {
        let (mut host, _, _root) = host();
        for text in ["one", "two"] {
            host.handle(send_text(&host, None, text)).unwrap();
        }
        let mut views = host.views();
        assert_eq!(views.len(), 2);
        assert!(
            views
                .iter()
                .all(|(_, v)| v.read_only.is_none() && !v.items.is_empty())
        );
        assert!(host.snapshot_views(Some(&mut views)).is_none());
        assert_eq!(views, host.views());
        std::fs::write(&host.settings, "{").unwrap();
        let mut locked = host.snapshot_views(Some(&mut views)).unwrap();
        assert!(locked.iter().all(|(_, v)| v.read_only == Some("Read-only")));
        assert!(host.snapshot_views(Some(&mut locked)).is_none());
    }

    /// History (design: Conversations, Default): after a restart, opening the panel resumes the
    /// most recently used conversation this identity can continue with this provider, rebuilt
    /// from the runtime's transcript and registered for sending. A conversation shown already is
    /// not rebuilt again. With none saved, nothing is resumed.
    #[test]
    fn opening_the_panel_resumes_the_latest_conversation_after_a_restart() {
        let (mut host, _, _root) = host();
        let Ok(Done::Shown(first)) = host.handle(send_text(&host, None, "First question")) else {
            panic!("a conversation")
        };
        let Ok(Done::Shown(second)) = host.handle(send_text(&host, None, "Why is nginx down?"))
        else {
            panic!("a conversation")
        };
        host.index.touch(&second, now() + 60).unwrap();

        let (mut host, asked) = restarted(host, kept("Why is nginx down?"));
        let resume = Command::Open {
            server: "server-1".into(),
            session: None,
        };
        assert_eq!(host.handle(resume.clone()), Ok(Done::Shown(second.clone())));
        let view = host.view("server-1", &second);
        assert!(view.registered && view.read_only.is_none());
        assert_eq!(view.title, "Why is nginx down?");
        assert_eq!(
            view.items,
            [
                Item::User {
                    turn_id: "T1".into(),
                    text: "Why is nginx down?".into(),
                    confirmed: true,
                },
                Item::Reply {
                    segment: "m1".into(),
                    text: "nginx is stopped.".into(),
                    done: true,
                },
            ]
        );
        assert_eq!(registered_tools(&asked), [10]);
        assert_eq!(count(&asked, "session/hydrate"), 1);
        assert_eq!(host.handle(resume), Ok(Done::Shown(second.clone())));
        assert_eq!(count(&asked, "session/hydrate"), 1, "shown already");

        // From History: the other one, rebuilt in turn.
        assert_eq!(
            host.handle(Command::Open {
                server: "server-1".into(),
                session: Some(first.clone()),
            }),
            Ok(Done::Shown(first))
        );
        assert_eq!(count(&asked, "session/hydrate"), 2);

        let (mut fresh, _, _root) = super::tests::host();
        assert_eq!(
            fresh.handle(Command::Open {
                server: "server-1".into(),
                session: None,
            }),
            Ok(Done::Nothing)
        );
        assert!(matches!(
            fresh.handle(Command::Open {
                server: "server-1".into(),
                session: Some("_main:api:00000000-0000-4000-8000-000000000000".into()),
            }),
            Err(Refusal::Open(_))
        ));
    }

    /// Drop the host without a tick, terminal or shutdown flush. The new
    /// runtime replays the missing delta even though hydrate already saw it.
    #[test]
    fn restart_before_a_stream_checkpoint_does_not_duplicate_the_reply_or_resend() {
        use serde_json::json;

        use super::super::connection::Inbound;

        let (mut host, asked, _root) = host();
        let Ok(Done::Shown(session)) = host.handle(send_text(&host, None, "Status?")) else {
            panic!("a conversation")
        };
        let turn = asked
            .lock()
            .unwrap()
            .iter()
            .find(|(m, _)| m == "turn/start")
            .unwrap()
            .1["turn_id"]
            .clone();
        let delta = |generation| {
            Event::Inbound(Inbound {
                generation,
                seq: 1,
                method: "projection/envelope".into(),
                params: json!({
                    "session_id":session,"turn_id":turn,"thread_id":"T1","seq":5,
                    "cursor":{"stream":"s1","seq":5},
                    "payload":{"type":"assistant_delta","data":{"assistant_segment_id":"s","text":"nginx is stopped."}}
                }),
                id: None,
                received: Instant::now(),
            })
        };
        let saved = |host: &Host<NoTools>| {
            Index::load(host.layout.base())
                .unwrap()
                .conversation(&session)
                .unwrap()
                .cursor
                .clone()
                .unwrap()
        };
        let before = saved(&host);
        assert_eq!(before.seq, 4);
        host.on_event(delta(host.worker.generation()));
        assert!(matches!(host.view("server-1",&session).items.last(),
            Some(Item::Reply{text,done:false,..}) if text=="nginx is stopped."));
        assert_eq!(saved(&host), before);

        let mut history = kept("Status?");
        history["session_id"] = json!(session);
        history["cursor"] = json!({"stream":"s1","seq":5});
        history["messages"][0]["turn_id"] = turn.clone();
        history["messages"][1]["turn_id"] = turn.clone();
        let (mut host, asked) = restarted(host, history);
        host.handle(Command::Open {
            server: "server-1".into(),
            session: Some(session.clone()),
        })
        .unwrap();
        let after = asked
            .lock()
            .unwrap()
            .iter()
            .find(|(m, _)| m == "session/open")
            .unwrap()
            .1["after"]
            .clone();
        assert_eq!(after, json!(before));
        host.on_event(delta(host.worker.generation()));
        let view = host.view("server-1", &session);
        assert!(
            matches!(&view.items[..], [Item::User{text:question,..},Item::Reply{text,done:true,..}]
            if question=="Status?" && text=="nginx is stopped.")
        );
        assert_eq!(count(&asked, "turn/start"), 0);
        assert_eq!(count(&asked, "turn/steer"), 0);
    }

    #[test]
    fn reopening_retries_failed_history_and_keeps_live_turns_once() {
        use serde_json::json;

        let (mut host, _, _root) = host();
        let Ok(Done::Shown(session)) = host.handle(send_text(&host, None, "Earlier")) else {
            panic!("a conversation")
        };
        let sent = std::cell::Cell::new(None);
        let (mut host, asked) = restarted_with(
            host,
            Box::new(move |method, params| {
                match method {
                    "turn/start" => sent.set(Some(params["turn_id"].clone())),
                    "session/hydrate" => {
                        let Some(turn) = sent.take() else {
                            return json!({});
                        };
                        let mut history = kept("Earlier");
                        history["messages"].as_array_mut().unwrap().push(json!({
                            "role": "user", "turn_id": turn, "thread_id": "T2", "content": "Later"
                        }));
                        history["messages"].as_array_mut().unwrap().push(json!({
                            "role": "assistant", "thread_id": "T2", "content": "Already streaming"
                        }));
                        return history;
                    }
                    _ => {}
                }
                faithful(method, params)
            }),
        );
        let open = Command::Open {
            server: "server-1".into(),
            session: Some(session.clone()),
        };
        host.handle(open.clone()).unwrap();
        let view = host.view("server-1", &session);
        assert!(view.registered && matches!(&view.items[..], [Item::Notice(_)]));
        host.handle(send_text(&host, Some(&session), "Later"))
            .unwrap();
        host.handle(open.clone()).unwrap();
        host.handle(open).unwrap();
        assert_eq!(count(&asked, "session/hydrate"), 2);
        assert_eq!(count(&asked, "peer/tools/register"), 1);
        assert_eq!(count(&asked, "turn/start"), 1);
        assert!(matches!(&host.view("server-1", &session).items[..],
            [Item::User { text: first, .. }, Item::Reply { .. }, Item::User { text: second, confirmed: false, .. }]
            if first == "Earlier" && second == "Later"
        ));
    }

    #[test]
    fn an_empty_history_is_cached_even_when_registration_needs_renewal() {
        let (mut host, _, _root) = host();
        let Ok(Done::Shown(session)) = host.handle(send_text(&host, None, "Earlier")) else {
            panic!("a conversation")
        };
        let (mut host, asked) = restarted(host, serde_json::json!({"messages": []}));
        let open = Command::Open {
            server: "server-1".into(),
            session: Some(session.clone()),
        };
        host.handle(open.clone()).unwrap();
        host.worker.revoke(&session);
        host.handle(open).unwrap();
        let view = host.view("server-1", &session);
        assert!(view.registered && view.items.is_empty());
        assert_eq!(count(&asked, "session/hydrate"), 1);
        assert_eq!(count(&asked, "peer/tools/register"), 2);
    }

    #[test]
    fn same_second_resume_uses_the_last_usable_insertion_after_restart() {
        let (mut host, _, _root) = host();
        let identity = host.target("server-1").unwrap().identity;
        let recipient = host.snapshot.recipient().to_owned();
        let [first, second, interrupted] = std::array::from_fn(|_| {
            host.index
                .start("server-1", &identity, &recipient, "Custom", 1_000)
                .unwrap()
                .session_id
        });
        host.index.opened(&first, 3, None).unwrap();
        host.index.opened(&second, 3, None).unwrap();
        host.index.touch(&second, 999).unwrap();
        assert_eq!(
            host.index.resume(&identity, &recipient).unwrap().session_id,
            interrupted
        );

        let (mut host, _) = restarted(host, kept("Second"));
        let listed = host.listed("server-1");
        assert_eq!(listed[0].session, interrupted);
        assert!(listed[0].read_only.is_some());
        assert_eq!(listed[1].session, second);
        assert_eq!(listed[2].session, first);
        assert_eq!(
            host.handle(Command::Open {
                server: "server-1".into(),
                session: None
            }),
            Ok(Done::Shown(second))
        );
    }

    /// History lists the server's conversations, most recent first, with those of another
    /// provider or an earlier identity read-only. Opening one of those only reads it: its session
    /// is opened without a kernel list or registered tools, and nothing can be sent in it.
    #[test]
    fn history_opens_other_providers_and_identities_read_only() {
        let (mut host, _, _root) = host();
        let Ok(Done::Shown(current)) = host.handle(send_text(&host, None, "Current")) else {
            panic!("a conversation")
        };
        let identity = host.target("server-1").unwrap().identity;
        let other = host
            .index
            .start("server-1", &identity, "recipient-b", "Other AI", now() + 10)
            .unwrap()
            .session_id;
        let earlier: Identity =
            serde_json::from_value(serde_json::json!("sha256:earlier")).unwrap();
        let previous = host
            .index
            .start(
                "server-1",
                &earlier,
                host.snapshot.recipient(),
                "Custom",
                now() + 5,
            )
            .unwrap()
            .session_id;

        let (mut host, asked) = restarted(host, kept("Earlier question"));
        let Ok(Done::History(listed)) = host.handle(Command::History {
            server: "server-1".into(),
        }) else {
            panic!("History")
        };
        // Most recent first; the fixture's own older conversations follow.
        let order: Vec<&str> = listed.iter().take(3).map(|l| l.session.as_str()).collect();
        assert_eq!(order, [other.as_str(), previous.as_str(), current.as_str()]);
        assert_eq!(listed[0].provider, "Other AI");
        assert_eq!(listed[0].read_only, Some(Refused::OtherRecipient.message()));
        assert_eq!(
            listed[1].read_only,
            Some(Refused::PreviousIdentity.message())
        );
        assert_eq!(listed[2].read_only, None);
        assert_eq!(listed[2].title, "Current");

        for session in [&other, &previous] {
            assert_eq!(
                host.handle(Command::Open {
                    server: "server-1".into(),
                    session: Some(session.clone()),
                }),
                Ok(Done::Shown(session.clone()))
            );
            let view = host.view("server-1", session);
            assert!(view.read_only.is_some() && !view.registered);
            assert!(matches!(
                &view.items[..],
                [Item::User { .. }, Item::Reply { .. }]
            ));
            assert!(matches!(
                host.handle(send_text(&host, Some(session), "more")),
                Err(Refusal::Send(SendError::Blocked(Blocked::Conversation(_))))
            ));
        }
        // Read from the local transcript: never opened (1244aa5).
        assert_eq!(count(&asked, "session/open"), 0);
        assert_eq!(count(&asked, "session/hydrate"), 2);
        assert_eq!(
            count(&asked, "peer/tools/register"),
            0,
            "nothing registered"
        );
        assert_eq!(count(&asked, "session/tool_list/get"), 0);
        assert_eq!(count(&asked, "turn/start"), 0, "nothing sent");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_first_send_reuses_its_empty_session_on_retry() {
        use crate::config::store::{BEFORE_DIRECTORY_SYNC, FAIL_NEXT_DIRECTORY_SYNC};
        fn keep_failing(_: &std::path::Path) {
            FAIL_NEXT_DIRECTORY_SYNC.set(true);
            BEFORE_DIRECTORY_SYNC.set(Some(keep_failing));
        }
        let (mut host, asked, _root) = host();
        let initial = host.listed("server-1").len();
        BEFORE_DIRECTORY_SYNC.set(Some(keep_failing));
        for _ in 0..3 {
            assert!(matches!(
                host.handle(send_text(&host, None, "First question")),
                Err(Refusal::Send(SendError::Blocked(Blocked::Conversation(
                    Refused::UnconfirmedBinding
                ))))
            ));
            assert_eq!(host.listed("server-1").len(), initial + 1);
        }
        BEFORE_DIRECTORY_SYNC.set(None);
        assert_eq!(count(&asked, "turn/start"), 0);
        let pending = host.pending_starts["server-1"].clone();
        assert_eq!(
            host.handle(send_text(&host, None, "First question")),
            Ok(Done::Shown(pending))
        );
        assert_eq!(host.listed("server-1").len(), initial + 1);
        assert!(host.pending_starts.is_empty());
        assert_eq!(count(&asked, "turn/start"), 1);
    }

    #[test]
    fn a_cached_transcript_remains_readable_when_registration_cannot_save_the_index() {
        let (mut host, _, _root) = host();
        let Done::Shown(session) = host
            .handle(send_text(&host, None, "First question"))
            .unwrap()
        else {
            panic!("expected a conversation")
        };
        let open = Command::Open {
            server: "server-1".into(),
            session: Some(session.clone()),
        };
        let file = host.layout.base().join(super::super::conversations::FILE);
        let backup = file.with_extension("saved");
        std::fs::rename(&file, &backup).unwrap();
        std::fs::create_dir(&file).unwrap();
        host.worker.revoke(&session);
        assert_eq!(host.handle(open.clone()), Ok(Done::Shown(session.clone())));
        let view = host.view("server-1", &session);
        assert!(!view.items.is_empty() && !view.registered);
        assert_eq!(view.read_only, Some(REOPEN_HISTORY));
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(backup, file).unwrap();
        host.handle(open).unwrap();
        assert!(host.view("server-1", &session).registered);
    }

    #[cfg(unix)]
    #[test]
    fn cached_history_stays_readable_without_authorizing_sends_during_a_flush_failure() {
        use crate::config::store::FAIL_NEXT_DIRECTORY_SYNC;
        let (mut host, _, _root) = host();
        let Done::Shown(session) = host
            .handle(send_text(&host, None, "First question"))
            .unwrap()
        else {
            panic!("expected a conversation")
        };
        FAIL_NEXT_DIRECTORY_SYNC.set(true);
        host.index = Index::load(host.layout.base()).unwrap();
        let open = Command::Open {
            server: "server-1".into(),
            session: Some(session.clone()),
        };
        FAIL_NEXT_DIRECTORY_SYNC.set(true);
        assert_eq!(host.handle(open.clone()), Ok(Done::Shown(session.clone())));
        FAIL_NEXT_DIRECTORY_SYNC.set(true);
        let view = host.view("server-1", &session);
        assert!(!view.items.is_empty() && !view.registered);
        assert_eq!(view.read_only, Some(RETRY_SYNC));
        FAIL_NEXT_DIRECTORY_SYNC.set(true);
        assert!(
            host.handle(send_text(&host, Some(&session), "blocked"))
                .is_err()
        );
        host.handle(open).unwrap();
        assert!(host.view("server-1", &session).registered);
    }

    #[cfg(unix)]
    #[test]
    fn opening_a_cached_transcript_registers_it_again_after_a_flush_recovers() {
        use crate::config::store::FAIL_NEXT_DIRECTORY_SYNC;
        let (mut host, _, _root) = host();
        let Done::Shown(session) = host
            .handle(send_text(&host, None, "First question"))
            .unwrap()
        else {
            panic!("expected a conversation")
        };
        FAIL_NEXT_DIRECTORY_SYNC.set(true);
        host.index = Index::load(host.layout.base()).unwrap();
        FAIL_NEXT_DIRECTORY_SYNC.set(true);
        host.refresh_session(&session);
        FAIL_NEXT_DIRECTORY_SYNC.set(true);
        for _ in 0..3 {
            let view = host.view("server-1", &session);
            assert!(!view.items.is_empty() && !view.registered);
            assert_eq!(view.read_only, Some(RETRY_SYNC));
            let _ = host.snapshot_views(None);
            let _ = host.listed("server-1");
        }
        assert!(
            FAIL_NEXT_DIRECTORY_SYNC.replace(false),
            "display must never retry a folder flush"
        );
        host.handle(Command::Open {
            server: "server-1".into(),
            session: Some(session.clone()),
        })
        .unwrap();
        assert!(host.view("server-1", &session).registered);
    }

    #[cfg(unix)]
    #[test]
    fn a_published_but_unconfirmed_continue_keeps_the_retry_action_until_registration() {
        let (mut host, asked, _root) = host();
        let identity = host.target("server-1").unwrap().identity;
        let session = host
            .index
            .start("server-1", &identity, "recipient-b", "Other AI", now())
            .unwrap()
            .session_id;
        host.index.opened(&session, 3, None).unwrap();
        host.handle(Command::Open {
            server: "server-1".into(),
            session: Some(session.clone()),
        })
        .unwrap();
        let recipient = host.snapshot.recipient().to_owned();
        crate::config::store::FAIL_NEXT_DIRECTORY_SYNC.set(true);
        assert!(
            host.index
                .rebind(&session, &identity, &recipient, "Custom")
                .is_err()
        );
        for _ in 0..2 {
            let view = host.view("server-1", &session);
            assert!(view.read_only.is_some() && !view.registered);
            assert_eq!(view.other_provider.as_deref(), Some("Other AI"));
        }
        assert!(
            host.handle(send_text(&host, Some(&session), "blocked"))
                .is_err()
        );
        assert_eq!(count(&asked, "turn/start"), 0);
        host.handle(Command::Continue {
            server: "server-1".into(),
            session: session.clone(),
            expected: host.destination("").expected("server-1"),
        })
        .unwrap();
        let view = host.view("server-1", &session);
        assert!(view.registered && view.read_only.is_none() && view.other_provider.is_none());
    }

    /// Continue with this provider (design: Recipient binding): a conversation bound to another
    /// provider is rebound to the current one only for the destination the panel showed, and is
    /// then registered and can be sent in. One of an earlier identity is never rebound.
    #[test]
    fn continue_with_this_provider_rebinds_for_the_destination_shown() {
        let (mut host, asked, _root) = host();
        let identity = host.target("server-1").unwrap().identity;
        let other = host
            .index
            .start("server-1", &identity, "recipient-b", "Other AI", now())
            .unwrap()
            .session_id;
        // Its first opening never happened in this test's runtime: give it a checked list.
        host.index.opened(&other, 3, None).unwrap();
        let earlier: Identity =
            serde_json::from_value(serde_json::json!("sha256:earlier")).unwrap();
        let previous = host
            .index
            .start("server-1", &earlier, "recipient-b", "Other AI", now())
            .unwrap()
            .session_id;
        let open = |session: &str| Command::Open {
            server: "server-1".into(),
            session: Some(session.into()),
        };
        host.handle(open(&other)).unwrap();
        let view = host.view("server-1", &other);
        assert_eq!(view.other_provider.as_deref(), Some("Other AI"));
        assert!(!view.registered);

        let mut stale = host.destination("").expected("server-1");
        stale.recipient = "recipient-b".into();
        let rebind = |expected| Command::Continue {
            server: "server-1".into(),
            session: other.clone(),
            expected,
        };
        assert_eq!(host.handle(rebind(stale)), Err(Refusal::Moved));
        assert!(
            host.view("server-1", &other).read_only.is_some(),
            "not rebound"
        );

        let shown = host.destination("").expected("server-1");
        assert_eq!(host.handle(rebind(shown)), Ok(Done::Shown(other.clone())));
        let view = host.view("server-1", &other);
        assert!(view.read_only.is_none() && view.registered && view.other_provider.is_none());
        assert_eq!(
            host.index.conversation(&other).unwrap().provider,
            "Custom",
            "bound to the current provider"
        );
        host.handle(send_text(&host, Some(&other), "Go on"))
            .unwrap();
        assert_eq!(count(&asked, "turn/start"), 1);

        host.handle(open(&previous)).unwrap();
        assert_eq!(host.view("server-1", &previous).other_provider, None);
        assert!(matches!(
            host.handle(Command::Continue {
                server: "server-1".into(),
                session: previous,
                expected: host.destination("").expected("server-1"),
            }),
            Err(Refusal::Index(_))
        ));
    }

    #[test]
    fn a_failed_continue_preserves_the_provider_and_can_be_retried() {
        let (mut host, _, _root) = host();
        let identity = host.target("server-1").unwrap().identity;
        let session = host
            .index
            .start("server-1", &identity, "recipient-b", "Other AI", now())
            .unwrap()
            .session_id;
        host.index.opened(&session, 3, None).unwrap();
        let first = std::cell::Cell::new(true);
        let (mut host, asked) = restarted_with(
            host,
            Box::new(move |method, params| {
                if method == "session/hydrate" {
                    return kept("Earlier");
                }
                let mut response = faithful(method, params);
                if method == "session/tool_list/get" && first.replace(false) {
                    response["version"] = serde_json::json!(55);
                }
                response
            }),
        );
        let open = Command::Open {
            server: "server-1".into(),
            session: Some(session.clone()),
        };
        let change = Command::Continue {
            server: "server-1".into(),
            session: session.clone(),
            expected: host.destination("").expected("server-1"),
        };
        host.handle(open.clone()).unwrap();
        assert!(matches!(host.handle(change.clone()), Err(Refusal::Open(_))));
        let saved = Index::load(host.layout.base()).unwrap();
        let original = saved.check(&session, &identity, "recipient-b").unwrap();
        assert_eq!(original.provider, "Other AI");
        assert_eq!(original.tool_list_version, Some(3));
        host.handle(open.clone()).unwrap();
        let view = host.view("server-1", &session);
        assert_eq!(view.other_provider.as_deref(), Some("Other AI"));
        assert!(view.read_only.is_some() && !view.registered);
        assert_eq!(count(&asked, "peer/tools/register"), 0);

        host.handle(change).unwrap();
        let saved = Index::load(host.layout.base()).unwrap();
        assert_eq!(
            saved
                .check(&session, &identity, host.snapshot.recipient())
                .unwrap()
                .provider,
            "Custom"
        );
        host.worker.revoke(&session);
        host.handle(open).unwrap();
        let view = host.view("server-1", &session);
        assert!(view.read_only.is_none() && view.registered);
        assert_eq!(view.items.len(), 2);
        assert_eq!(count(&asked, "session/hydrate"), 1);
        assert_eq!(count(&asked, "session/tool_list/get"), 3);
        assert_eq!(count(&asked, "peer/tools/register"), 2);
        assert_eq!(count(&asked, "turn/start"), 0);
    }

    /// A host whose server connection holds the login `hunter2`.
    struct Login;
    impl ToolHost for Login {
        fn fetch(&self, _: &executor::Fetch<'_>) -> Result<Value, String> {
            Err("not in this test".into())
        }
        fn known_secrets(&self, _: &executor::Identity, _: Option<u64>) -> Option<Vec<String>> {
            Some(vec!["hunter2".into()])
        }
        fn current_secrets(&self, _: &executor::Identity) -> Option<Vec<String>> {
            Some(vec!["hunter2".into()])
        }
    }

    /// A host that holds no live connection to the server: nothing can be redacted for it.
    struct Gone;
    impl ToolHost for Gone {
        fn fetch(&self, _: &executor::Fetch<'_>) -> Result<Value, String> {
            Err("not in this test".into())
        }
        fn known_secrets(&self, _: &executor::Identity, _: Option<u64>) -> Option<Vec<String>> {
            None
        }
        fn current_secrets(&self, _: &executor::Identity) -> Option<Vec<String>> {
            None
        }
    }

    fn attach<H: ToolHost>(
        host: &mut Host<H>,
        source: Source,
        label: &str,
        content: Result<String, String>,
    ) -> Attachment {
        let expected = host.destination("").expected("server-1");
        match host.handle(Command::Attach {
            server: "server-1".into(),
            source,
            label: label.into(),
            content,
            expected,
        }) {
            Ok(Done::Attached { attachment, .. }) => attachment,
            other => panic!("not attached: {other:?}"),
        }
    }

    fn with_attachments(mut command: Command, added: Vec<Attachment>) -> Command {
        if let Command::Send { attachments, .. } = &mut command {
            *attachments = added;
        }
        command
    }

    /// Attachments (design: Context and attachments; Entry points): what the person attaches is
    /// redacted with the live connection's secrets and the pattern rules, and sent as previewed,
    /// as its own text item. A never-sent path is skipped and sends nothing. A message's
    /// attachments must have been made for its server identity and recipient, and a steer carries
    /// none: either way nothing is sent. The transcript shows them under the message.
    #[test]
    fn attachments_are_redacted_rechecked_and_sent_as_previewed() {
        let (mut host, asked, _root) = host_with(Login);
        let log = attach(
            &mut host,
            Source::Logs,
            "journal",
            Ok("login hunter2 failed\npassword=Sw0rdfish-91\nATT-MARK".into()),
        );
        assert!(log.skipped.is_none() && log.content.contains("ATT-MARK"));
        assert!(!log.content.contains("hunter2") && !log.content.contains("Sw0rdfish"));
        assert_eq!(log.redactions, 2);
        let key = attach(
            &mut host,
            Source::File,
            "/home/deploy/.ssh/id_ed25519",
            Ok("PRIVATE-MARK".into()),
        );
        assert_eq!(key.skipped.as_deref(), Some(NEVER_SENT));
        assert!(key.content.is_empty());
        // Review 4: the editor names its file too, and the same list holds for it.
        let editor = attach(
            &mut host,
            Source::Editor,
            "/home/demo/.ssh/config",
            Ok("EDITOR-MARK".into()),
        );
        assert_eq!(editor.skipped.as_deref(), Some(NEVER_SENT));
        assert!(editor.content.is_empty());
        let ordinary = attach(
            &mut host,
            Source::Editor,
            "/etc/nginx/nginx.conf",
            Ok("ORDINARY-MARK".into()),
        );
        assert!(ordinary.skipped.is_none() && ordinary.content.contains("ORDINARY-MARK"));
        let unreadable = attach(
            &mut host,
            Source::File,
            "/srv/app.bin",
            Err("This file is not text.".into()),
        );
        assert_eq!(
            unreadable.skipped.as_deref(),
            Some("This file is not text.")
        );

        let message = with_attachments(
            send_text(&host, None, "What failed?"),
            vec![log.clone(), key.clone(), editor, unreadable],
        );
        let Ok(Done::Shown(session)) = host.handle(message) else {
            panic!("sent")
        };
        let started: Vec<Value> = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "turn/start")
            .map(|(_, params)| params["input"].clone())
            .collect();
        assert_eq!(started.len(), 1);
        let input = started[0].as_array().unwrap();
        assert_eq!(
            input.len(),
            2,
            "the text, then the one attachment sent: {input:?}"
        );
        assert_eq!(input[1]["text"], log.text().unwrap());
        let written = format!("{:?}", asked.lock().unwrap());
        assert!(!written.contains("PRIVATE-MARK") && !written.contains("hunter2"));
        assert!(!written.contains("EDITOR-MARK"));
        assert!(
            host.view("server-1", &session)
                .items
                .iter()
                .any(|item| matches!(
                    item,
                    Item::Attached { attachments, .. } if attachments == &[log.sent()]
                ))
        );

        // A reply runs: a steer carries no attachment.
        let steer = with_attachments(
            send_text(&host, Some(&session), "And this?"),
            vec![log.clone()],
        );
        assert_eq!(
            host.handle(steer),
            Err(Refusal::Send(SendError::Blocked(
                Blocked::AttachmentsWhileRunning
            )))
        );
        // Made for another recipient, or another identity: refused before anything is sent.
        let mut elsewhere = log.clone();
        elsewhere.recipient = "recipient-b".into();
        let mut earlier = log;
        earlier.identity = serde_json::from_value(serde_json::json!("sha256:earlier")).unwrap();
        for stale in [elsewhere, earlier] {
            let message = with_attachments(send_text(&host, None, "Again"), vec![stale]);
            assert_eq!(host.handle(message), Err(Refusal::Moved));
        }
        assert_eq!(count(&asked, "turn/start"), 1);
        assert_eq!(count(&asked, "turn/steer"), 0);
    }

    /// Without a live connection to redact with, an attachment is skipped when it is made, and a
    /// message that carries one is not sent at all: it is never sent without it, silently.
    #[test]
    fn without_a_live_connection_attachments_are_skipped_and_never_sent() {
        let (mut host, asked, _root) = host_with(Gone);
        let skipped = attach(
            &mut host,
            Source::TerminalSelection,
            "Terminal selection",
            Ok("ATT-MARK".into()),
        );
        assert_eq!(skipped.skipped.as_deref(), Some(NOT_CONNECTED));
        assert!(skipped.content.is_empty());

        let (mut live, _, _other) = host_with(Login);
        let made = attach(
            &mut live,
            Source::TerminalSelection,
            "Terminal selection",
            Ok("ATT-MARK".into()),
        );
        let mut made = made;
        made.identity = host.target("server-1").unwrap().identity;
        made.recipient = host.snapshot.recipient().to_owned();
        let message = with_attachments(send_text(&host, None, "What is this?"), vec![made]);
        assert_eq!(
            host.handle(message),
            Err(Refusal::Send(SendError::Blocked(
                Blocked::AttachmentsUnredactable
            )))
        );
        assert_eq!(count(&asked, "turn/start"), 0);
        assert!(!format!("{:?}", asked.lock().unwrap()).contains("ATT-MARK"));
    }

    /// Titles (design: Titles): taken from the person's first message after redaction, cut to one
    /// line of 60 characters, and editable. A later message keeps it; a rename is redacted the same
    /// way. Titles stay in the index: nothing sends them to the runtime.
    #[test]
    fn titles_come_from_the_first_message_redacted_and_can_be_renamed() {
        let (mut host, asked, _root) = host_with(Login);
        let first = "Log in with hunter2 and password=Sw0rdfish-91 then check why nginx keeps failing every night";
        let Ok(Done::Shown(session)) = host.handle(send_text(&host, None, first)) else {
            panic!("a conversation")
        };
        let title = host.view("server-1", &session).title;
        assert!(
            !title.contains("hunter2") && !title.contains("Sw0rdfish"),
            "{title}"
        );
        assert!(title.starts_with("Log in with [redacted:known]"), "{title}");
        assert_eq!(
            title.chars().count(),
            super::super::conversations::MAX_TITLE_CHARS
        );
        host.handle(send_text(&host, Some(&session), "A later message"))
            .unwrap();
        assert_eq!(host.view("server-1", &session).title, title);

        let Ok(Done::History(listed)) = host.handle(Command::Rename {
            server: "server-1".into(),
            session: session.clone(),
            title: "  Nginx   502s\nfor hunter2 TITLE-MARK".into(),
        }) else {
            panic!("renamed")
        };
        assert_eq!(
            listed[0].title,
            "Nginx 502s for [redacted:known] TITLE-MARK"
        );
        assert_eq!(host.view("server-1", &session).title, listed[0].title);
        let index =
            std::fs::read_to_string(host.layout.base().join(super::super::conversations::FILE))
                .unwrap();
        assert!(index.contains("TITLE-MARK") && !index.contains("hunter2"));
        let written = format!("{:?}", asked.lock().unwrap());
        assert!(
            !written.contains("TITLE-MARK"),
            "a title never goes to the runtime"
        );
        assert_eq!(count(&asked, "session/title.set"), 0);
        assert!(matches!(
            host.handle(Command::Rename {
                server: "server-1".into(),
                session: "_main:api:00000000-0000-4000-8000-000000000000".into(),
                title: "x".into(),
            }),
            Err(Refusal::Index(_))
        ));
    }

    /// From 1244aa5 (Chris Young): a cold start reads History from the saved index, and a
    /// read-only conversation from the runtime's local transcript, without opening its session or
    /// registering anything. Resuming skips a conversation whose first open was interrupted.
    #[test]
    fn history_restores_local_messages_and_registers_only_current_sessions() {
        let (mut host, _, _root) = host();
        let server = "server-1";
        let open = |session| Command::Open {
            server: server.into(),
            session,
        };
        assert_eq!(host.handle(open(None)), Ok(Done::Nothing));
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
        // The latest, whose first open did not finish before the restart.
        let interrupted = host
            .index
            .start(
                server,
                &identity,
                host.snapshot.recipient(),
                "Custom",
                now() + 10,
            )
            .unwrap()
            .session_id;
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
        assert_eq!(entries.len(), 5);
        assert_eq!(entries.iter().filter(|e| e.read_only.is_none()).count(), 1);
        assert!(!entries.iter().any(|entry| entry.session == probe));
        assert!(
            entries
                .iter()
                .any(|e| e.session == old && e.read_only.is_some() && e.provider == "Other")
        );
        assert!(
            entries.iter().any(|e| e.session == interrupted
                && e.read_only == Some(OpenRefused::Interrupted.message()))
        );
        assert!(entries.iter().any(|e| e.session == current
            && e.read_only.is_none()
            && e.title == "Why is nginx down?"));
        assert!(host.handle(open(Some(probe))).is_err());
        assert!(
            host.handle(Command::Open {
                server: "server-2".into(),
                session: Some(current.clone())
            })
            .is_err()
        );
        assert!(methods(&asked).is_empty());
        assert_eq!(
            host.handle(open(Some(old.clone()))),
            Ok(Done::Shown(old.clone()))
        );
        assert_eq!(methods(&asked), ["session/hydrate"], "not opened");
        let view = host.view(server, &old);
        assert!(view.read_only.is_some() && !view.registered);
        assert!(
            matches!(&view.items[..], [Item::User {text:q,..}, Item::Reply {text:a,done:true,..}] if q=="question" && a=="answer"),
            "{:?}",
            view.items
        );
        assert_eq!(host.handle(open(None)), Ok(Done::Shown(current.clone())));
        assert!(host.view(server, &current).registered);
        assert_eq!(registered_tools(&asked), [10]);
        assert_eq!(
            host.handle(open(Some(interrupted.clone()))),
            Ok(Done::Shown(interrupted.clone()))
        );
        assert_eq!(
            host.view(server, &interrupted).read_only,
            Some(OpenRefused::Interrupted.message())
        );
        assert_eq!(registered_tools(&asked), [10], "read only");
        assert!(!methods(&asked).iter().any(|m| m.starts_with("turn/")));
    }

    /// From 1244aa5 (Chris Young): a refused steer's draft survives a restart, and is not resent.
    #[test]
    fn refused_steers_survive_a_restart_without_resending() {
        let (mut first, _, _root) = host();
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
        let (mut second, asked, _other) = host();
        second.adopt(handover);
        assert_eq!(
            second.worker.drafts(&session).next().unwrap().text,
            "keep me"
        );
        assert!(!methods(&asked).iter().any(|m| m.starts_with("turn/")));
    }

    #[test]
    fn a_first_message_starts_a_conversation_with_what_the_server_allows() {
        let (mut host, asked, _root) = host();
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

    /// The server's settings as an earlier version saved them, when each server had copilot
    /// permissions of its own.
    fn save_earlier_settings(settings: &std::path::Path, level: &str, names: bool, commands: bool) {
        let config = ConfigStore::at(settings.to_path_buf()).load().unwrap();
        let identity = servers::identity(&config, &config.servers[0]).unwrap();
        let mut document: Value =
            serde_json::from_slice(&std::fs::read(settings).unwrap()).unwrap();
        let server = &mut document["config"]["servers"][0];
        server["copilot"] =
            serde_json::json!({"identity": identity, "level": level, "send_names": names});
        if commands {
            server["copilot_commands"] = serde_json::json!({"identity": identity, "id": "00ff"});
        }
        std::fs::write(settings, serde_json::to_vec(&document).unwrap()).unwrap();
    }

    /// Every server registers the same tools, whatever an earlier version saved for it: only the
    /// build's gates decide about task proposals (M2a), commands (M2b) and file edits (M2c), each
    /// about its own.
    #[test]
    fn only_the_builds_gates_decide_what_registers() {
        let names = |asked: &Asked| -> Vec<String> {
            let asked = asked.lock().unwrap();
            let (_, params) = asked
                .iter()
                .rfind(|(m, _)| m == "peer/tools/register")
                .unwrap();
            let tools = params["tools"].as_array().unwrap();
            let name = |tool: &Value| tool["name"].as_str().unwrap().to_owned();
            tools.iter().map(name).collect()
        };
        let earlier = [
            None,
            Some(("off", false, false)),
            Some(("metadata_only", true, false)),
            Some(("ask_before_content", true, true)),
            Some(("ask_before_changes", false, true)),
        ];
        for bits in 0..8u8 {
            let gates = servers::Gates {
                tasks: bits & 1 != 0,
                commands: bits & 2 != 0,
                edits: bits & 4 != 0,
            };
            for saved in earlier {
                let (host, asked, _root) = host();
                let journal = Journal::open(&host.layout.journal(), 1).unwrap();
                let journal = Arc::new(Mutex::new(journal));
                let mut host = host.with_changes(gates.tasks);
                if gates.commands {
                    host = host.with_commands(Arc::clone(&journal));
                }
                if gates.edits {
                    host = host.with_edits(journal);
                }
                if let Some((level, names, granted)) = saved {
                    save_earlier_settings(&host.settings, level, names, granted);
                }
                let Ok(Done::Shown(_)) = host.handle(send(&host, "server-1", None)) else {
                    panic!("a new conversation")
                };
                let expected: Vec<_> = servers::tools(gates).into_keys().collect();
                assert_eq!(names(&asked), expected, "{saved:?}");
                let has = |tool: &str| expected.iter().any(|name| name == tool);
                let registered = servers::Gates {
                    tasks: has(servers::TASK_TOOL),
                    commands: has(servers::RUN_TOOL),
                    edits: has(servers::EDIT_TOOL),
                };
                assert_eq!(registered, gates);
            }
        }
    }

    /// Runs commands without a server, counting them. `ready` is called just before each is taken.
    #[derive(Default)]
    struct Runs {
        executed: Mutex<Vec<String>>,
        ready: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }
    impl ToolHost for Runs {
        fn fetch(&self, _: &executor::Fetch<'_>) -> Result<Value, String> {
            Ok(serde_json::json!({"euid": 1000}))
        }
        fn known_secrets(&self, _: &executor::Identity, _: Option<u64>) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn current_secrets(&self, _: &executor::Identity) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn run(&self, run: &executor::Run<'_>) -> (executor::RunEnd, executor::Output) {
            if let Some(ready) = self.ready.lock().unwrap().take() {
                ready();
            }
            let mut output = executor::Output::default();
            match run.submit() {
                Ok(command) => self
                    .executed
                    .lock()
                    .unwrap()
                    .push(command.into_line().unwrap()),
                Err(kind) => return (executor::RunEnd::Refused(kind), output),
            }
            output.stdout(b"marker-output");
            let finish = super::super::journal::Finish {
                exit_code: 0,
                duration_ms: 1,
                stdout_bytes: 13,
                stderr_bytes: 0,
                complete: true,
            };
            (executor::RunEnd::Finished(finish), output)
        }
    }

    fn commands_host() -> (Host<Runs>, Asked, tempfile::TempDir) {
        let (host, asked, root) = host_with(Runs::default());
        let journal = Journal::open(&host.layout.journal(), 1).unwrap();
        let host = host.with_commands(Arc::new(Mutex::new(journal)));
        (host, asked, root)
    }

    /// An open command card in a new conversation, which the person was shown.
    fn with_a_run() -> (Host<Runs>, Asked, tempfile::TempDir, String, RunCard) {
        let (mut host, asked, root) = commands_host();
        host.handle(connected(&host, "server-1", 1)).unwrap();
        let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
            panic!("a new conversation")
        };
        let args = serde_json::json!({"command": "uptime", "reason": "To see the load."});
        host.on_event(Event::Inbound(super::super::connection::Inbound {
            generation: host.worker().generation(),
            seq: 0,
            method: "peer/tool/call".into(),
            params: serde_json::json!({
                "call_id": "call-1", "session_id": session, "turn_id": "T",
                "tool_call_id": "tc-1", "name": "arcnix.server.run",
                "args_digest": super::super::canonical::args_digest(&args), "args": args,
                "tools_version": 1, "confirm_required": true, "timeout_ms": 180_000,
            }),
            id: None,
            received: std::time::Instant::now(),
        }));
        host.finish_reads();
        let card = host.view("server-1", &session).runs[0].clone();
        (host, asked, root, session, card)
    }
    fn approve<H: ToolHost>(host: &mut Host<H>, card: &RunCard) {
        let approval = executor::Approval {
            call_id: card.call_id.clone(),
            digest: card.digest.clone(),
            password: None,
        };
        host.handle(Command::ApproveRun(approval)).unwrap();
    }
    /// What the panel shows of the command once it ended.
    fn shown<H: ToolHost>(host: &mut Host<H>, session: &str) -> super::super::worker::RunShown {
        use super::super::worker::RunShown;
        let until = Instant::now() + std::time::Duration::from_secs(10);
        loop {
            for done in host.worker().pool().take_runs() {
                host.on_run(done);
            }
            let view = host.view("server-1", session);
            assert!(view.runs.is_empty(), "the card is gone");
            for item in view.items {
                match item {
                    Item::Run { shown, .. }
                        if !matches!(shown, RunShown::Preparing | RunShown::Running) =>
                    {
                        return shown;
                    }
                    _ => {}
                }
            }
            assert!(Instant::now() < until, "the command did not end");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    fn answers(asked: &Asked) -> Vec<Value> {
        let asked = asked.lock().unwrap();
        let results = asked.iter().filter(|(m, _)| m == "peer/tool/result");
        results.map(|(_, params)| params.clone()).collect()
    }

    #[test]
    fn an_approved_command_shows_its_output_and_sends_a_receipt() {
        use super::super::worker::RunShown;
        let (mut host, asked, _root, session, card) = with_a_run();
        assert!(answers(&asked).is_empty());
        // Allow for a consent card is no approval of a command.
        let allow = Command::Decide {
            call_id: card.call_id.clone(),
            allow: true,
        };
        host.handle(allow).unwrap();
        assert!(
            host.worker()
                .pool()
                .host()
                .executed
                .lock()
                .unwrap()
                .is_empty()
        );
        approve(&mut host, &card);
        let RunShown::Finished { output, .. } = shown(&mut host, &session) else {
            panic!("it finished")
        };
        assert_eq!(output.text().0, "marker-output");
        assert_eq!(
            *host.worker().pool().host().executed.lock().unwrap(),
            ["uptime"]
        );
        let answers = answers(&asked);
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0]["data"]["exit_code"], 0);
        assert!(!answers[0].to_string().contains("marker-output"));
    }

    /// One file, whose save is never confirmed (M2c).
    struct Unconfirmed(Mutex<String>);
    impl Unconfirmed {
        fn version(&self) -> crate::files::text_files::Version {
            use sha2::Digest;
            let text = self.0.lock().unwrap();
            crate::files::text_files::Version {
                hash: sha2::Sha256::digest(text.as_bytes()).into(),
                size: text.len() as u64,
                modified: None,
                mode: 0o600,
                uid: Some(1000),
                gid: Some(1000),
            }
        }
    }
    impl ToolHost for Unconfirmed {
        fn fetch(&self, _: &executor::Fetch<'_>) -> Result<Value, String> {
            let text = self.0.lock().unwrap().clone();
            Ok(serde_json::json!({"text": text, "version": self.version(), "euid": 1000}))
        }
        fn known_secrets(&self, _: &executor::Identity, _: Option<u64>) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn current_secrets(&self, _: &executor::Identity) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn run(&self, run: &executor::Run<'_>) -> (executor::RunEnd, executor::Output) {
            let change = run.submit().unwrap().into_change().unwrap();
            *self.0.lock().unwrap() = String::from_utf8(change.bytes().to_vec()).unwrap();
            let lost = executor::RunEnd::Unknown(executor::Doubt::NoReport);
            (lost, executor::Output::default())
        }
        fn inspect(&self, card: &RunCard) -> Result<crate::files::text_files::Version, Kind> {
            assert!(card.authenticated.is_some());
            if self.0.lock().unwrap().is_empty() {
                return Err(Kind::Failed);
            }
            Ok(self.version())
        }
    }

    /// The outcome of a save is unknown. The person may look at the file as often as they like:
    /// the row says what it is now, and the outcome stays unknown until they say they checked it.
    #[test]
    fn looking_at_the_file_never_settles_an_unknown_save() {
        use super::super::edits::Found;
        use super::super::worker::{Look, RunShown};
        let (host, asked, _root) = host_with(Unconfirmed(Mutex::new("a\n".into())));
        let journal = Journal::open(&host.layout.journal(), 1).unwrap();
        let journal = Arc::new(Mutex::new(journal));
        let mut host = host.with_edits(Arc::clone(&journal));
        host.handle(connected(&host, "server-1", 1)).unwrap();
        let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
            panic!("a new conversation")
        };
        let file = Arc::clone(host.worker().pool().host());
        let token = super::super::server_tools::version_token("/f", &file.version()).unwrap();
        let args = serde_json::json!({
            "path": "/f", "version": token, "reason": "A test.",
            "edits": [{"current": "a", "replacement": "b"}],
        });
        host.on_event(Event::Inbound(super::super::connection::Inbound {
            generation: host.worker().generation(),
            seq: 0,
            method: "peer/tool/call".into(),
            params: serde_json::json!({
                "call_id": "call-1", "session_id": session, "turn_id": "T",
                "tool_call_id": "tc-1", "name": servers::EDIT_TOOL,
                "args_digest": super::super::canonical::args_digest(&args), "args": args,
                "tools_version": 1, "confirm_required": true, "timeout_ms": 180_000,
            }),
            id: None,
            received: std::time::Instant::now(),
        }));
        host.finish_reads();
        let card = host.view("server-1", &session).runs[0].clone();
        let look = |host: &mut Host<Unconfirmed>| {
            let call_id = "call-1".to_owned();
            host.handle(Command::InspectRun { call_id }).unwrap();
        };
        look(&mut host);
        assert_eq!(
            *file.0.lock().unwrap(),
            "a\n",
            "only a card that ended is looked at"
        );
        approve(&mut host, &card);
        let unknown = |look, checked| RunShown::Unknown {
            why: executor::Doubt::NoReport,
            output: executor::Output::default(),
            look,
            checked,
        };
        assert_eq!(shown(&mut host, &session), unknown(Look::NotYet, false));
        assert_eq!(answers(&asked)[0]["error"]["kind"], "outcome_unknown");
        for (now, found) in [
            ("b\n", Found::Result),
            ("a\n", Found::Base),
            ("c\n", Found::Other),
            ("", Found::Unread),
        ] {
            *file.0.lock().unwrap() = now.to_owned();
            look(&mut host);
            look(&mut host);
            let until = Instant::now() + std::time::Duration::from_secs(10);
            while shown(&mut host, &session) == unknown(Look::Looking, false) {
                assert!(Instant::now() < until, "it was looked at");
            }
            let expected = unknown(Look::Found(found), false);
            assert_eq!(shown(&mut host, &session), expected);
            let state = journal.lock().unwrap().state(&card.op);
            assert_eq!(state, Some(super::super::journal::State::Unknown));
        }
        let check = Command::CheckRuns {
            server: "server-1".into(),
            ops: vec![card.op],
        };
        host.handle(check).unwrap();
        let checked = unknown(Look::Found(Found::Unread), true);
        assert_eq!(shown(&mut host, &session), checked);
        assert_eq!(answers(&asked).len(), 1, "the model is told nothing more");
    }

    /// A change that was only saved, after the approval and before the server was ready: nothing
    /// told the host, and the step that sends reads it itself.
    #[test]
    fn a_change_only_saved_stops_an_approved_command() {
        use super::super::worker::RunShown;
        type Save = fn(&std::path::Path);
        let changes: [(&str, Save, Kind); 5] = [
            (
                "another address",
                |s| save_server_at(s, 42, "deploy", ("web-02.example.net", 22)),
                Kind::IdentityChanged,
            ),
            (
                "another host key",
                |s| {
                    save_server(s, 43);
                },
                Kind::IdentityChanged,
            ),
            (
                "another account",
                |s| {
                    save_server_as(s, 42, "root");
                },
                Kind::IdentityChanged,
            ),
            (
                "server removed",
                |s| {
                    let store = ConfigStore::at(s.to_path_buf());
                    let mut config = store.load().unwrap();
                    config.servers.clear();
                    store.save(&config).unwrap();
                },
                Kind::IdentityChanged,
            ),
            (
                "unreadable",
                |s| std::fs::write(s, "{").unwrap(),
                Kind::ConfigChanged,
            ),
        ];
        for (name, save, kind) in changes {
            let (mut host, asked, _root, session, card) = with_a_run();
            let settings = host.settings.clone();
            let runs = Arc::clone(host.worker().pool().host());
            *runs.ready.lock().unwrap() = Some(Box::new(move || save(&settings)));
            approve(&mut host, &card);
            // The thread it runs on ends before anything else reads the configuration.
            let until = Instant::now() + std::time::Duration::from_secs(10);
            while answers(&asked).is_empty() && Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(answers(&asked)[0]["error"]["kind"], kind.as_str(), "{name}");
            assert!(runs.executed.lock().unwrap().is_empty(), "{name}");
            assert_eq!(shown(&mut host, &session), RunShown::NotRun(kind), "{name}");
        }
    }

    fn executed(host: &Host<Runs>) -> Vec<String> {
        host.worker().pool().host().executed.lock().unwrap().clone()
    }

    /// Whatever ends a waiting card ends it for good: going back revives nothing, and approving
    /// what was shown runs nothing.
    #[test]
    fn a_closed_card_is_never_revived() {
        use super::super::worker::RunShown;
        type Change = fn(&mut Host<Runs>);
        fn refresh(host: &mut Host<Runs>) {
            let server = "server-1".to_owned();
            host.handle(Command::Refresh { server }).unwrap();
        }
        fn reconnect(host: &mut Host<Runs>, generation: u64) {
            let connected = connected(host, "server-1", generation);
            host.handle(connected).unwrap();
        }
        let changes: [(&str, Change, Change); 5] = [
            (
                "another host key",
                |h| save_server(&h.settings, 43),
                |h| {
                    save_server(&h.settings, 42);
                },
            ),
            (
                "another account",
                |h| save_server_as(&h.settings, 42, "root"),
                |h| {
                    save_server(&h.settings, 42);
                },
            ),
            ("reconnected", |h| reconnect(h, 2), |h| reconnect(h, 1)),
            (
                "disconnected",
                |h| {
                    let gone = Command::Connected {
                        server: "server-1".into(),
                        generation: None,
                        authenticated: None,
                    };
                    h.handle(gone).unwrap();
                },
                |h| reconnect(h, 1),
            ),
            (
                "expired",
                |h| h.tick(Instant::now() + std::time::Duration::from_secs(300)),
                |_| {},
            ),
        ];
        for (name, change, back) in changes {
            let (mut host, _asked, _root, session, card) = with_a_run();
            change(&mut host);
            refresh(&mut host);
            let closed = shown(&mut host, &session);
            let expired = name == "expired";
            assert!(
                matches!(closed, RunShown::NotRun(why) if (why == Kind::Expired) == expired),
                "{name}: {closed:?}"
            );
            back(&mut host);
            refresh(&mut host);
            approve(&mut host, &card);
            assert_eq!(
                shown(&mut host, &session),
                closed,
                "{name}: it stays closed"
            );
            assert!(executed(&host).is_empty(), "{name}");
        }
    }

    /// The runtime went (a restart, another provider): its cards go with it, and the conversation
    /// kept from it offers nothing. A command that was already sent is still told.
    #[test]
    fn a_retired_runtime_leaves_no_card_to_approve() {
        use super::super::worker::RunShown;
        let (host, _asked, _root, session, _card) = with_a_run();
        let runs = Arc::clone(host.worker().pool().host());
        let handover = host.retire();
        let (_, view) = handover
            .views()
            .into_iter()
            .find(|(id, _)| *id == session)
            .unwrap();
        assert!(view.runs.is_empty());
        assert!(view.items.iter().all(|item| !matches!(
            item,
            Item::Run {
                shown: RunShown::Asking | RunShown::Preparing,
                ..
            }
        )));
        assert!(runs.executed.lock().unwrap().is_empty());
    }

    /// Two servers: what happens to the other one leaves this one's card, and one approval, sent
    /// twice, runs once.
    #[test]
    fn a_card_belongs_to_its_server_and_runs_once() {
        let (mut host, asked, _root, session, card) = with_a_run();
        let other = "server-2".to_owned();
        let connected = Command::Connected {
            server: other.clone(),
            generation: Some(5),
            authenticated: None,
        };
        host.handle(connected).unwrap();
        host.handle(Command::Refresh { server: other }).unwrap();
        assert_eq!(
            host.view("server-1", &session).runs,
            std::slice::from_ref(&card)
        );
        approve(&mut host, &card);
        approve(&mut host, &card);
        shown(&mut host, &session);
        approve(&mut host, &card);
        assert_eq!(executed(&host), ["uptime"]);
        assert_eq!(answers(&asked).len(), 1);
    }

    /// A proposal on a connected server, then another host key and the first again: withdrawn with
    /// the change, and still withdrawn once it is changed back (M2a review).
    #[test]
    fn a_changed_server_withdraws_task_proposals_for_good() {
        let (host, _asked, _root) = host_with(Reads);
        let mut host = host.with_changes(true);
        host.handle(connected(&host, "server-1", 1)).unwrap();
        let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
            panic!("a new conversation")
        };
        let args = serde_json::json!({
            "name": "Archive old logs", "purpose": "Old logs.", "script": "echo archived",
        });
        host.on_event(Event::Inbound(super::super::connection::Inbound {
            generation: host.worker().generation(),
            seq: 0,
            method: "peer/tool/call".into(),
            params: serde_json::json!({
                "call_id": "call-1", "session_id": session, "turn_id": "T",
                "tool_call_id": "tc-1", "name": "arcnix.task.propose",
                "args_digest": super::super::canonical::args_digest(&args), "args": args,
                "tools_version": 1, "confirm_required": false, "timeout_ms": 180_000,
            }),
            id: None,
            received: std::time::Instant::now(),
        }));
        let withdrawn = |host: &Host<Reads>| -> Vec<bool> {
            host.worker()
                .transcript(&session)
                .unwrap()
                .items()
                .iter()
                .filter_map(|item| match item {
                    Item::Task { withdrawn, .. } => Some(*withdrawn),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(withdrawn(&host), [false]);
        let refresh = |host: &mut Host<Reads>| {
            host.handle(Command::Refresh {
                server: "server-1".into(),
            })
            .unwrap();
        };
        refresh(&mut host);
        assert_eq!(withdrawn(&host), [false], "an unchanged server keeps it");
        let settings = host.settings.clone();
        save_server(&settings, 7);
        refresh(&mut host);
        assert_eq!(withdrawn(&host), [true], "another host key withdraws it");
        save_server(&settings, 42);
        refresh(&mut host);
        assert_eq!(withdrawn(&host), [true], "changed back, it stays withdrawn");
    }

    /// A conversation of the server's earlier identity is never opened again: it is read-only.
    #[test]
    fn a_conversation_of_another_identity_stays_read_only() {
        let (mut host, asked, _root) = host();
        let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
            panic!("a new conversation")
        };
        // Another host key: nothing about the old conversation is opened.
        save_server(&host.settings.clone(), 7);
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
        fn fetch(&self, _: &executor::Fetch<'_>) -> Result<Value, String> {
            Ok(serde_json::json!({"lines": ["listen 80;"], "version": "v1"}))
        }
        fn known_secrets(&self, _: &executor::Identity, _: Option<u64>) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn current_secrets(&self, _: &executor::Identity) -> Option<Vec<String>> {
            Some(Vec::new())
        }
    }

    fn read_call<H: ToolHost>(host: &Host<H>, session: &str, n: u32) -> Event {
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
            received: std::time::Instant::now(),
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
        let (mut host, asked, root) = host_with(Reads);
        host.handle(connected(&host, "server-1", 1)).unwrap();
        let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
            panic!("a new conversation")
        };
        let call = read_call(&host, &session, 1);
        host.on_event(call);
        host.finish_reads();
        assert_eq!(host.view("server-1", &session).cards.len(), 1);
        (host, asked, root, session)
    }

    /// A host on a gated reader with a conversation on server-1, connected at generation 1.
    fn gated() -> (Host<Gate>, Asked, tempfile::TempDir, String, Arc<Gate>) {
        let (mut host, asked, root) = host_with(Gate::default());
        host.handle(connected(&host, "server-1", 1)).unwrap();
        let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
            panic!("a new conversation")
        };
        let gate = Arc::clone(host.worker().pool().host());
        (host, asked, root, session, gate)
    }

    /// The same call, received `ago` before it is handled.
    fn received_ago(mut call: Event, ago: std::time::Duration, timeout_ms: u64) -> Event {
        if let Event::Inbound(inbound) = &mut call {
            inbound.params["timeout_ms"] = serde_json::json!(timeout_ms);
            inbound.received = Instant::now() - ago;
        }
        call
    }

    fn kinds(asked: &Asked) -> Vec<Value> {
        results(asked)
            .iter()
            .map(|result| result["error"]["kind"].clone())
            .collect()
    }

    /// Slice 6 review 1, finding 1: a call's time runs from when its frame was decoded. Queued
    /// 450 ms with a window of 42.25 s, it has 250 ms to read once the margins (12 s) and the
    /// person's 30 s are kept; by the time it is handled that is gone, and it is refused unread.
    /// Queued 200 ms, it is read and asked.
    #[test]
    fn time_a_call_spent_queued_counts_against_its_read() {
        use std::time::Duration;
        let (mut host, asked, _root, session, gate) = gated();
        let late = received_ago(
            read_call(&host, &session, 1),
            Duration::from_millis(450),
            42_250,
        );
        host.on_event(late);
        host.finish_reads();
        assert_eq!(gate.entered(), 0, "nothing was read");
        assert_eq!(kinds(&asked), [serde_json::json!("insufficient_time")]);

        let on_time = received_ago(
            read_call(&host, &session, 2),
            Duration::from_millis(200),
            42_250,
        );
        host.on_event(on_time);
        host.finish_reads();
        assert_eq!(gate.entered(), 1);
        assert_eq!(host.view("server-1", &session).cards.len(), 1);
    }

    /// Slice 6 review 1, finding 1: a result taken after its deadline is answered late, with no
    /// tick in between; the clock is read after the checks that precede completion.
    #[test]
    fn a_result_taken_after_its_deadline_is_late_without_a_tick() {
        use std::time::Duration;
        let (mut host, asked, _root, session, gate) = gated();
        // 100 ms of its 60 s content deadline are left.
        let ago = executor::READ_CONTENT - Duration::from_millis(100);
        host.on_event(received_ago(read_call(&host, &session, 1), ago, 180_000));
        super::super::reader::tests::until("the read is done", || {
            host.worker().pool().ready() == 1
        });
        assert_eq!(gate.entered(), 1);
        std::thread::sleep(Duration::from_millis(150));
        host.finish_reads();
        assert_eq!(kinds(&asked), [serde_json::json!("timeout")]);
        assert!(host.view("server-1", &session).cards.is_empty());
    }

    /// Slice 6 review 1, finding 2: a server's reader connection closes when the server may no
    /// longer be read through it, whatever it became: untrusted and then disconnected, removed,
    /// another account, another trusted host key for the same account, or reconnected. A saved
    /// change closes it on the next refresh, or on the next call if that comes first. It closes
    /// once; a refresh with nothing changed closes nothing.
    #[test]
    fn the_old_transport_closes_whatever_the_server_became() {
        let disconnected = Command::Connected {
            server: "server-1".into(),
            generation: None,
            authenticated: None,
        };
        type Change = fn(&mut Host<Gate>);
        let changes: [(&str, Change); 5] = [
            ("untrusted, then disconnected", |host| {
                let store = ConfigStore::at(host.settings.clone());
                let mut config = store.load().unwrap();
                config.trusted_hosts.clear();
                store.save(&config).unwrap();
            }),
            ("removed", |host| {
                let store = ConfigStore::at(host.settings.clone());
                let mut config = store.load().unwrap();
                config.servers.clear();
                store.save(&config).unwrap();
            }),
            ("another account", |host| {
                save_server_as(&host.settings.clone(), 42, "root");
            }),
            ("another host key", |host| {
                save_server(&host.settings.clone(), 7);
            }),
            ("reconnected", |_| {}),
        ];
        for (change, save) in changes {
            for by_call in [false, true] {
                let (mut host, _asked, _root, session, gate) = gated();
                let identity = host.transports["server-1"].clone().expect("connected");
                host.on_event(read_call(&host, &session, 1));
                host.finish_reads();
                assert_eq!(gate.open_links().len(), 1, "{change}");
                host.refresh_all();
                assert!(gate.closed().is_empty(), "{change}: nothing changed yet");
                save(&mut host);
                match change {
                    "reconnected" => drop(host.handle(connected(&host, "server-1", 2))),
                    _ if by_call => drop(host.on_event(read_call(&host, &session, 2))),
                    _ => host.refresh_all(),
                }
                assert_eq!(
                    gate.closed(),
                    std::slice::from_ref(&identity),
                    "{change}, by call {by_call}"
                );
                assert!(gate.open_links().is_empty(), "{change}");
                if change == "untrusted, then disconnected" {
                    host.handle(disconnected.clone()).unwrap();
                }
                host.refresh_all();
                assert_eq!(gate.closed().len(), 1, "{change}: closed once");
            }
        }
    }

    /// Slice 6 review 2, P1: a connection authenticated for one identity never serves another.
    /// After a saved change of the host key, the host or the port with no new connection, a new
    /// conversation's read reaches no reader, and neither does one through a connection reported
    /// for the old identity. Once the server connects again as saved, it reads.
    #[test]
    fn a_changed_identity_needs_a_fresh_authenticated_connection() {
        let changes: [(&str, u8, (&str, u16)); 3] = [
            ("host key", 7, ("web-01.example.net", 22)),
            ("host", 42, ("web-02.example.net", 22)),
            ("port", 42, ("web-01.example.net", 2222)),
        ];
        for (change, key, address) in changes {
            let (mut host, asked, _root, old, gate) = gated();
            let before = host.target("server-1").unwrap().identity;
            host.on_event(read_call(&host, &old, 1));
            host.finish_reads();
            assert_eq!(gate.entered(), 1);
            let settings = host.settings.clone();
            save_server_at(&settings, key, "deploy", address);
            host.refresh_all();
            assert_eq!(gate.closed().len(), 1, "{change}: the old link closes");
            let Ok(Done::Shown(new)) = host.handle(send(&host, "server-1", None)) else {
                panic!("{change}: a new conversation");
            };
            assert_ne!(new, old);
            host.on_event(read_call(&host, &new, 2));
            host.finish_reads();
            assert_eq!(
                gate.entered(),
                1,
                "{change}: nothing read without a new connection"
            );
            assert!(host.view("server-1", &new).cards.is_empty(), "{change}");
            assert_eq!(
                kinds(&asked).last(),
                Some(&serde_json::json!("not_connected"))
            );

            // A new generation that authenticated the old identity serves nothing either.
            host.handle(Command::Connected {
                server: "server-1".into(),
                generation: Some(2),
                authenticated: Some(before),
            })
            .unwrap();
            host.on_event(read_call(&host, &new, 3));
            host.finish_reads();
            assert_eq!(
                gate.entered(),
                1,
                "{change}: not through a connection for the old one"
            );

            host.handle(connected(&host, "server-1", 3)).unwrap();
            host.on_event(read_call(&host, &new, 4));
            host.finish_reads();
            assert_eq!(
                gate.entered(),
                2,
                "{change}: a fresh connection as saved reads"
            );
            assert_eq!(host.view("server-1", &new).cards.len(), 1, "{change}");
        }
    }

    /// The replacement's link stays open: closing the old generation's never reaches it, and
    /// later refreshes with nothing changed leave it.
    #[test]
    fn a_reconnected_servers_new_transport_stays_open() {
        let (mut host, _asked, _root, session, gate) = gated();
        host.on_event(read_call(&host, &session, 1));
        host.finish_reads();
        let old = gate.open_links();
        host.handle(connected(&host, "server-1", 2)).unwrap();
        host.on_event(read_call(&host, &session, 2));
        host.finish_reads();
        let new = gate.open_links();
        assert_eq!(new.len(), 1);
        assert_ne!(new, old);
        host.refresh_all();
        host.refresh_all();
        assert_eq!(gate.open_links(), new);
        assert_eq!(gate.closed_links(), old);
    }

    /// Slice 6: what a read returns is checked against the saved configuration before it can
    /// leave. An account change saved while the server was read, with no tick or command since,
    /// answers the call without a card and without anything it read.
    #[test]
    fn a_read_finishing_after_a_saved_change_sends_nothing_it_read() {
        use super::super::reader::tests::until;
        let (mut host, asked, _root) = host_with(Gate::default());
        host.handle(connected(&host, "server-1", 1)).unwrap();
        let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
            panic!("a new conversation")
        };
        let gate = Arc::clone(host.worker().pool().host());
        gate.hold("server-1");
        host.on_event(read_call(&host, &session, 1));
        until("the read starts", || gate.entered() == 1);
        save_server_as(&host.settings.clone(), 42, "root");
        gate.release("server-1");
        host.finish_reads();
        assert!(host.view("server-1", &session).cards.is_empty());
        let sent = results(&asked);
        assert_eq!(sent.len(), 1);
        assert!(sent[0]["error"].is_object(), "{sent:?}");
        assert!(!sent[0].to_string().contains("server-1"));
    }

    /// Slice 5 review 4: a host key or account change with the same permissions revokes the
    /// session's registration and answers its open cards without sending their content. The
    /// conversation stays readable.
    #[test]
    fn an_identity_change_revokes_registration_and_cards() {
        for (name, key, username) in [("host key", 7, "deploy"), ("account", 42, "root")] {
            let (mut host, asked, _root, session) = with_a_card();
            save_server_as(&host.settings.clone(), key, username);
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
            let (mut host, asked, _root) = host_with(Reads);
            host.handle(connected(&host, "server-1", 1)).unwrap();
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
                received: std::time::Instant::now(),
            }));
            assert_eq!(host.view("server-1", &session).reruns.len(), 1);
            if changed {
                save_server(&host.settings.clone(), 7);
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
        save_server(&host.settings.clone(), 7);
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
        save_server_as(&host.settings.clone(), 42, "root");
        let call = read_call(&host, &session, 2);
        host.on_event(call);
        host.finish_reads();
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

    /// Review 3, P1 (after the reviewer's probe): the server connection that served a read ends,
    /// or another login replaces it, before the copilot hears of it. The result was read with that
    /// connection's secret in it, and leaves nowhere: it is answered `not_connected`. Both for a
    /// server read and for a read the desktop answers (bound the same way).
    #[test]
    fn a_result_whose_connection_ended_before_completion_is_not_sent() {
        use super::super::server_reads::{Connect, Interrupt, ServerReads};
        const MARK: &str = "SYNTHETIC-MARKER-42";
        struct Login(executor::Identity, &'static str);
        impl Connect for Login {
            type Session = ();
            fn identity(&self) -> executor::Identity {
                self.0.clone()
            }
            fn open(&self) -> anyhow::Result<((), Interrupt)> {
                Ok(((), Box::new(|| {})))
            }
            fn secrets(&self) -> Vec<String> {
                vec![self.1.into()]
            }
            fn read(&self, _: &mut (), _: &executor::Fetch<'_>) -> Result<Value, String> {
                Ok(serde_json::json!({"processes": [{"program": MARK}], "server": MARK}))
            }
            fn alive(&self, _: &mut ()) -> bool {
                true
            }
        }
        #[derive(Debug, Clone, Copy)]
        enum Change {
            None,
            Ended,
            Replaced,
        }
        for tool in ["arcnix.server.processes", "arcnix.context.get"] {
            for change in [Change::None, Change::Ended, Change::Replaced] {
                let (mut host, asked, _root) = host_with(ServerReads::<Login>::default());
                host.handle(connected(&host, "server-1", 1)).unwrap();
                let readers = Arc::clone(host.worker.pool().host());
                let id = host.executor_identity(&host.target("server-1").unwrap());
                let registration = readers.connected(Login(id.clone(), MARK));
                let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
                    panic!("a conversation")
                };
                let mut call = read_call(&host, &session, 1);
                let Event::Inbound(ref mut inbound) = call else {
                    panic!("a call")
                };
                let args = serde_json::json!({});
                inbound.params["name"] = tool.into();
                inbound.params["args_digest"] = super::super::canonical::args_digest(&args).into();
                inbound.params["args"] = args;
                inbound.params["confirm_required"] = false.into();
                host.on_event(call);
                let done = host.worker.next_read().unwrap();
                // The copilot has not been told: its generation still matches.
                match change {
                    Change::None => {}
                    Change::Ended => readers.forget("server-1", registration),
                    Change::Replaced => {
                        readers.connected(Login(id.clone(), "second-s3cret"));
                    }
                }
                host.on_read_done(done);
                let sent = results(&asked);
                assert_eq!(sent.len(), 1, "{tool} {change:?}");
                assert!(
                    !sent[0].to_string().contains(MARK),
                    "{tool} {change:?}: {sent:?}"
                );
                match change {
                    Change::None => assert!(sent[0]["ok"] == true, "{tool}: {sent:?}"),
                    _ => assert_eq!(
                        sent[0]["error"]["kind"], "not_connected",
                        "{tool} {change:?}"
                    ),
                }
            }
        }
    }

    /// The responses as they leave for the runtime: automatic ones carry aliases (stable within one
    /// response, `root` and `/` kept), and the listing asks like content, its card sent as
    /// previewed once allowed. An earlier version's saved choice to send names changes nothing.
    #[test]
    fn automatic_responses_hold_no_names() {
        use super::super::server_reads::{Connect, Interrupt, ServerReads};
        struct Server(executor::Identity);
        impl Connect for Server {
            type Session = ();
            fn identity(&self) -> executor::Identity {
                self.0.clone()
            }
            fn open(&self) -> anyhow::Result<((), Interrupt)> {
                Ok(((), Box::new(|| {})))
            }
            fn secrets(&self) -> Vec<String> {
                Vec::new()
            }
            fn read(&self, _: &mut (), read: &executor::Fetch<'_>) -> Result<Value, String> {
                use super::super::args::Args;
                Ok(match read.args {
                    Args::Processes => serde_json::json!({"total": 3, "processes": [
                        {"pid": 1, "uid": 0, "program": "systemd"},
                        {"pid": 7, "uid": 1000, "program": "worker"},
                        {"pid": 9, "uid": 1000, "program": "worker"},
                    ]}),
                    Args::Disks => serde_json::json!({"disks": [], "pools": [], "filesystems": [
                        {"source": "/dev/sda1", "target": "/", "kind": "ext4"},
                        {"source": "/dev/sdb1", "target": "/home/alice-data", "kind": "xfs"},
                    ]}),
                    Args::List { .. } => serde_json::json!({"path": "/home/alice-data",
                        "total": 1, "entries": [{"name": "alice-notes.txt", "type": "file"}]}),
                    _ => return Err("not in this test".into()),
                })
            }
            fn alive(&self, _: &mut ()) -> bool {
                true
            }
        }
        // Octos asks for confirmation of what is declared content: the listing.
        let call =
            |host: &Host<ServerReads<Server>>, session: &str, n: u32, tool: &str, asks: bool| {
                let args = if tool == "arcnix.files.list" {
                    serde_json::json!({"path": "/home/alice-data"})
                } else {
                    serde_json::json!({})
                };
                let mut call = read_call(host, session, n);
                let Event::Inbound(ref mut inbound) = call else {
                    panic!("a call")
                };
                inbound.params["name"] = tool.into();
                inbound.params["args_digest"] = super::super::canonical::args_digest(&args).into();
                inbound.params["args"] = args;
                inbound.params["confirm_required"] = asks.into();
                call
            };
        for chosen_earlier in [false, true] {
            let (mut host, asked, _root) = host_with(ServerReads::<Server>::default());
            if chosen_earlier {
                save_earlier_settings(&host.settings, "ask_before_content", true, true);
            }
            host.handle(connected(&host, "server-1", 1)).unwrap();
            let readers = Arc::clone(host.worker.pool().host());
            let id = host.executor_identity(&host.target("server-1").unwrap());
            readers.connected(Server(id));
            let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
                panic!("a conversation")
            };
            let tools = [
                "arcnix.server.processes",
                "arcnix.server.disks",
                "arcnix.files.list",
            ];
            for (n, tool) in (1..).zip(tools) {
                let asks = tool == "arcnix.files.list";
                host.on_event(call(&host, &session, n, tool, asks));
                host.finish_reads();
            }
            let cards = host.view("server-1", &session).cards;
            let sent = |call_id: &str| {
                results(&asked)
                    .into_iter()
                    .find(|params| params["call_id"] == call_id)
                    .map(|params| params.to_string())
            };
            // A result is written without waiting for the runtime to read it: wait for it to
            // arrive (the Intel Mac runner was slow enough to look too early).
            let arrived = |call_id: &str| {
                (0..500)
                    .find_map(|_| {
                        sent(call_id).or_else(|| {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                            None
                        })
                    })
                    .unwrap_or_else(|| panic!("{call_id} was sent"))
            };
            let (processes, disks) = (arrived("call-1"), arrived("call-2"));
            assert!(processes.contains("user-1") && !processes.contains("1000"));
            assert!(processes.contains("systemd") && processes.contains("worker"));
            assert_eq!(
                processes.matches("user-1").count(),
                2,
                "stable: {processes}"
            );
            assert!(
                !disks.contains("alice") && !disks.contains("/dev/sd"),
                "{disks}"
            );
            assert!(disks.contains("path-1") && disks.contains("\"target\":\"/\""));
            // The listing asks; allowed, it is sent as previewed, names included.
            assert!(sent("call-3").is_none(), "nothing sent before the decision");
            assert_eq!(cards.len(), 1);
            assert!(cards[0].content.contains("alice-notes.txt"));
            host.handle(Command::Decide {
                call_id: "call-3".into(),
                allow: true,
            })
            .unwrap();
            let listing = (0..200)
                .find_map(|_| {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    sent("call-3")
                })
                .expect("sent once allowed");
            assert!(listing.contains("alice-notes.txt"), "{listing}");
        }
    }

    /// Review 4, P1: the names policy applies while the response has the fields it knows, before
    /// redaction can rename a key that holds a known secret. For every parent and leaf key of
    /// the process and disk responses as a known secret, the final reply keeps no owner or
    /// path, and no known secret is sent, the aliases' own included.
    #[test]
    fn the_names_policy_holds_when_a_known_secret_renames_a_key() {
        struct Source(String);
        impl ToolHost for Source {
            fn known_secrets(&self, _: &executor::Identity, _: Option<u64>) -> Option<Vec<String>> {
                Some(vec![self.0.clone()])
            }
            fn current_secrets(&self, _: &executor::Identity) -> Option<Vec<String>> {
                Some(vec![self.0.clone()])
            }
            fn fetch(&self, read: &executor::Fetch<'_>) -> Result<Value, String> {
                Ok(match read.args {
                    super::super::args::Args::Processes => serde_json::json!({"total": 2,
                    "processes": [
                        {"pid": 1, "uid": 0, "program": "systemd"},
                        {"pid": 7, "uid": 4242, "program": "/home/MARK/bin/tool"},
                    ]}),
                    _ => serde_json::json!({
                        "disks": [{"path": "/dev/MARKa", "model": "QEMU", "partitions": [
                            {"path": "/dev/MARKa1", "mounts": ["/", "/srv/MARK"], "pool": "/dev/MARKvg"},
                        ]}],
                        "pools": [{"path": "/dev/MARKvg", "stores": ["/dev/MARKa1"], "volumes": [
                            {"source": "/dev/mapper/MARKvg-data", "target": "/srv/MARKdata", "kind": "xfs"},
                        ]}],
                        "filesystems": [
                            {"source": "/dev/MARKa1", "target": "/", "kind": "ext4"},
                            {"source": "nfs.MARK.example:/export", "target": "/mnt/MARK", "kind": "nfs"},
                        ],
                    }),
                })
            }
        }
        let reply = |secret: &str, tool: &str| {
            let (mut host, asked, _root) = host_with(Source(secret.into()));
            host.handle(connected(&host, "server-1", 1)).unwrap();
            let Ok(Done::Shown(session)) = host.handle(send(&host, "server-1", None)) else {
                panic!("a conversation")
            };
            let mut call = read_call(&host, &session, 1);
            let Event::Inbound(ref mut inbound) = call else {
                panic!("a call")
            };
            let args = serde_json::json!({});
            inbound.params["name"] = tool.into();
            inbound.params["args_digest"] = super::super::canonical::args_digest(&args).into();
            inbound.params["args"] = args;
            inbound.params["confirm_required"] = false.into();
            host.on_event(call);
            host.finish_reads();
            assert!(
                host.view("server-1", &session).cards.is_empty(),
                "automatic"
            );
            let sent = results(&asked);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["ok"], true, "{}", sent[0]);
            // The result alone: the reply's random session id may hold any digits.
            sent[0]["data"].to_string()
        };
        let keys = [
            ("arcnix.server.processes", "processes"),
            ("arcnix.server.processes", "uid"),
            ("arcnix.server.processes", "program"),
            ("arcnix.server.disks", "disks"),
            ("arcnix.server.disks", "partitions"),
            ("arcnix.server.disks", "mounts"),
            ("arcnix.server.disks", "pool"),
            ("arcnix.server.disks", "pools"),
            ("arcnix.server.disks", "stores"),
            ("arcnix.server.disks", "volumes"),
            ("arcnix.server.disks", "filesystems"),
            ("arcnix.server.disks", "path"),
            ("arcnix.server.disks", "source"),
            ("arcnix.server.disks", "target"),
            // Values the policy itself puts in.
            ("arcnix.server.disks", "path-1"),
            ("arcnix.server.processes", "user-1"),
        ];
        for (tool, secret) in keys {
            let hidden = reply(secret, tool);
            assert!(!hidden.contains("MARK"), "{tool} {secret}: {hidden}");
            assert!(!hidden.contains("4242"), "{tool} {secret}: {hidden}");
            assert!(
                !hidden.contains(&format!("\"{secret}\"")),
                "{secret} sent: {hidden}"
            );
        }
        // Without a collision: stable aliases, and root and / kept.
        let processes = reply("unrelated-s3cret", "arcnix.server.processes");
        assert!(processes.contains("\"uid\":0") && processes.contains("\"uid\":\"user-1\""));
        assert!(processes.contains("\"program\":\"tool\""), "{processes}");
        let disks = reply("unrelated-s3cret", "arcnix.server.disks");
        assert!(disks.contains("\"target\":\"/\"") && disks.contains("\"mounts\":[\"/\""));
        let pool = |text: &str, key: &str| {
            let at = text.find(key).unwrap() + key.len();
            text[at..].split('"').nth(1).unwrap().to_owned()
        };
        assert_eq!(
            pool(&disks, "\"pool\":"),
            pool(&disks, "\"pools\":[{\"path\":")
        );
    }

    const COMPUTER: &str = "@local-macos";

    fn local(site: Site, unique: &str, account: &str) -> Local {
        Local::new(site, unique, 501, account).unwrap()
    }

    fn this_computer(account: &str) -> Local {
        local(Site::Computer, "machine-1", account)
    }

    fn ubuntu(unique: &str) -> Local {
        local(Site::Wsl("Ubuntu".into()), unique, "alice")
    }

    fn opened(server: &str, local: Local) -> Command {
        Command::Local {
            server: server.into(),
            local,
        }
    }

    /// Changes the saved profile `server-1` into a WSL distribution's, as Arcnix saves one: at the
    /// distribution's own address, whose host key is trusted.
    fn save_wsl(settings: &std::path::Path, name: &str, over_ssh: bool) {
        let store = ConfigStore::at(settings.to_path_buf());
        let mut config = store.load().unwrap();
        let profile = &mut config.servers[0];
        profile.wsl_distribution = Some(name.into());
        profile.wsl_use_ssh = over_ssh;
        profile.host = crate::connection::wsl::profile_host(name).unwrap();
        let (host, port) = (profile.host.clone(), profile.port);
        if config.trusted_fingerprint(&host, port).is_none() {
            config.trust_host(&host, port, &fingerprint(43)).unwrap();
        }
        store.save(&config).unwrap();
    }

    fn started<H: ToolHost>(host: &mut Host<H>, server: &str) -> String {
        match host.handle(send(host, server, None)) {
            Ok(Done::Shown(session)) => session,
            other => panic!("a new conversation with {server}: {other:?}"),
        }
    }

    /// M3b: this computer has conversations of its own, listed nowhere else, and a server has
    /// none of them, whichever id is asked with. A message shown for one is refused for the other.
    #[test]
    fn a_local_place_and_a_server_share_no_conversation() {
        let (host, asked, _root) = host();
        let mut host = host.with_locals(true);
        host.handle(opened(COMPUTER, this_computer("alice")))
            .unwrap();
        let server = started(&mut host, "server-1");
        let computer = started(&mut host, COMPUTER);
        let listed = |host: &Host<NoTools>, of: &str| -> Vec<(String, bool)> {
            let current = |c: Listed| (c.session, c.read_only.is_none());
            host.listed(of).into_iter().map(current).collect()
        };
        assert_eq!(listed(&host, COMPUTER), [(computer.clone(), true)]);
        assert!(!listed(&host, "server-1").iter().any(|c| c.0 == computer));
        for (of, session) in [("server-1", &computer), (COMPUTER, &server)] {
            assert!(host.handle(send(&host, of, Some(session))).is_err());
            let open = Command::Open {
                server: of.into(),
                session: Some(session.clone()),
            };
            assert!(host.handle(open).is_err());
        }
        // What the panel showed for the server does not send to this computer.
        let Command::Send { expected, .. } = send(&host, "server-1", None) else {
            unreachable!()
        };
        let crossed = Command::Send {
            server: COMPUTER.into(),
            session: None,
            text: "hello".into(),
            expected,
            context: None,
            attachments: Vec::new(),
        };
        assert_eq!(host.handle(crossed), Err(Refusal::Moved));

        // Each is told its own tools, in its own words.
        let asked = asked.lock().unwrap();
        let registered: Vec<&Value> = asked
            .iter()
            .filter(|(method, _)| method == "peer/tools/register")
            .map(|(_, params)| &params["tools"])
            .collect();
        assert_eq!(registered.len(), 2);
        assert!(registered[0].to_string().contains("this server"));
        assert!(!registered[1].to_string().contains("server\""));
        assert!(!registered[1].to_string().contains("this server"));
        assert!(registered[1].to_string().contains("this computer"));
    }

    /// M3b: whatever a build lets servers do, a local place registers no tool that changes it.
    #[test]
    fn a_local_place_registers_no_task_command_or_edit() {
        let (host, asked, _root) = host();
        let journal = Journal::open(&host.layout.journal(), 1).unwrap();
        let journal = Arc::new(Mutex::new(journal));
        let mut host = host
            .with_locals(true)
            .with_changes(true)
            .with_commands(Arc::clone(&journal))
            .with_edits(journal);
        save_wsl(&host.settings, "Ubuntu", false);
        host.handle(opened(COMPUTER, this_computer("alice")))
            .unwrap();
        host.handle(opened("server-1", ubuntu("id-1"))).unwrap();
        for (server, place) in [(COMPUTER, Place::Computer), ("server-1", Place::Wsl)] {
            started(&mut host, server);
            let asked = asked.lock().unwrap();
            let (_, params) = asked
                .iter()
                .rfind(|(method, _)| method == "peer/tools/register")
                .unwrap();
            let names: Vec<&str> = params["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect();
            let expected = locals::tools(place, false).unwrap();
            assert_eq!(names, expected.keys().collect::<Vec<_>>());
            for tool in [servers::TASK_TOOL, servers::RUN_TOOL, servers::EDIT_TOOL] {
                assert!(!names.contains(&tool), "{tool}");
            }
        }
        // Were a card ever approved, the step that sends a command would refuse it too: it knows
        // saved servers only.
        let authority = authority(host.settings.clone(), host.snapshot.clone());
        for server in [COMPUTER, "server-1"] {
            let target = host.target(server).unwrap();
            let identity = executor::Identity {
                server: server.into(),
                account: target.account,
                ssh_generation: Some(1),
                authenticated: Some(target.identity),
            };
            assert_eq!(authority(&identity), Err(Kind::IdentityChanged));
        }
    }

    /// M3b, step 4: a build that runs commands on this computer registers that one tool there, and
    /// nothing in a distribution or for servers. The step that sends a command takes this very
    /// computer and account only, asked anew, and gives no address of a server for it.
    #[cfg(target_os = "macos")]
    #[test]
    fn only_this_computer_registers_local_commands() {
        let (host, asked, _root) = host();
        let journal = Journal::open(&host.layout.journal(), 1).unwrap();
        let mut host = host
            .with_locals(true)
            .with_local_commands(Arc::new(Mutex::new(journal)));
        assert_eq!(host.gates, servers::Gates::default());
        save_wsl(&host.settings, "Ubuntu", false);
        let here = Local::this_computer().unwrap().in_mode(true);
        host.handle(opened(COMPUTER, here.clone())).unwrap();
        host.handle(opened("server-1", ubuntu("id-1"))).unwrap();
        for (server, runs) in [(COMPUTER, true), ("server-1", false)] {
            started(&mut host, server);
            let asked = asked.lock().unwrap();
            let mut registered = asked.iter().rev();
            let (_, params) = registered
                .find(|(method, _)| method == "peer/tools/register")
                .unwrap();
            let tools = params["tools"].as_array().unwrap();
            let run = tools.iter().find(|tool| tool["name"] == servers::RUN_TOOL);
            assert_eq!(run.is_some(), runs, "{server}");
            for tool in [servers::TASK_TOOL, servers::EDIT_TOOL] {
                assert!(!tools.iter().any(|t| t["name"] == tool), "{tool}");
            }
            if let Some(run) = run {
                assert_eq!(
                    (&run["risk"], &run["confirm"]),
                    (&Value::from("destructive"), &Value::from("app"))
                );
                let asks = run["input_schema"]["properties"].as_object().unwrap();
                assert!(asks.contains_key("command") && !asks.contains_key("administrator"));
                let said = run["description"].as_str().unwrap();
                assert!(said.contains("Never as administrator") && said.len() <= 2048);
                assert!(!said.contains("server "), "{said}");
            }
        }
        let authority = authority(host.settings.clone(), host.snapshot.clone());
        let identity = |server: &str, local: &Local| executor::Identity {
            server: server.into(),
            account: local.account.clone(),
            ssh_generation: Some(1),
            authenticated: Some(local.identity(server)),
        };
        assert_eq!(
            authority(&identity(COMPUTER, &here)).as_deref(),
            Ok(locals::HERE)
        );
        let mut renamed = identity(COMPUTER, &here);
        renamed.account = "someone-else".into();
        let mut elsewhere = identity(COMPUTER, &here);
        elsewhere.server = "server-2".into();
        let mut unknown = identity(COMPUTER, &here);
        unknown.authenticated = None;
        for other in [
            identity(COMPUTER, &this_computer("alice")),
            identity("server-1", &ubuntu("id-1")),
            // This computer's own identity does not stand in for a saved profile.
            identity("server-1", &here),
            renamed,
            elsewhere,
            unknown,
        ] {
            assert_eq!(authority(&other), Err(Kind::IdentityChanged), "{other:?}");
        }
        // Other settings than the runtime was started with.
        crate::automation::copilot::settings::tests::save_settings_now(&host.settings, |ai| {
            ai.model = "another".into();
        })
        .unwrap();
        assert_eq!(
            authority(&identity(COMPUTER, &here)),
            Err(Kind::ConfigChanged)
        );
    }

    /// The local desktop in Read-only mode: the conversation goes on with its reads and
    /// suggestions, and nothing offers or runs a command. A card from Read-write mode ends with the
    /// mode, and coming back does not bring it back.
    #[cfg(target_os = "macos")]
    #[test]
    fn read_only_mode_offers_and_runs_no_command() {
        let (host, asked, _root) = host_with(Runs::default());
        let journal = Journal::open(&host.layout.journal(), 1).unwrap();
        let mut host = host
            .with_locals(true)
            .with_local_commands(Arc::new(Mutex::new(journal)));
        let here = Local::this_computer().unwrap();
        // As the desktop reports a place shown in this mode.
        let show = |host: &mut Host<Runs>, read_write: bool| {
            host.handle(opened(COMPUTER, here.clone().in_mode(read_write)))
                .unwrap();
            host.handle(connected(host, COMPUTER, 4)).unwrap();
        };
        let registered = |asked: &Asked| -> Vec<String> {
            let asked = asked.lock().unwrap();
            let mut calls = asked.iter().rev();
            let (_, params) = calls.find(|(m, _)| m == "peer/tools/register").unwrap();
            let tools = params["tools"].as_array().unwrap().iter();
            tools
                .map(|tool| tool["name"].as_str().unwrap().to_owned())
                .collect()
        };
        let mut calls = 0;
        let mut call = |host: &mut Host<Runs>, session: &str| {
            calls += 1;
            let call_id = format!("call-{calls}");
            let args = serde_json::json!({"command": format!("true {calls}"), "reason": "Why."});
            host.on_event(Event::Inbound(super::super::connection::Inbound {
                generation: host.worker().generation(),
                seq: 0,
                method: "peer/tool/call".into(),
                params: serde_json::json!({
                    "call_id": call_id, "session_id": session, "turn_id": "T",
                    "tool_call_id": format!("tc-{calls}"), "name": servers::RUN_TOOL,
                    "args_digest": super::super::canonical::args_digest(&args), "args": args,
                    "tools_version": 1, "confirm_required": true, "timeout_ms": 180_000,
                }),
                id: None,
                received: Instant::now(),
            }));
            host.finish_reads();
            call_id
        };
        // The mock runtime records results on a separate thread. A previous call's
        // cancellation may still be the last result when a new call is refused.
        let result_for = |id: &str| {
            let until = Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if let Some(result) = answers(&asked).into_iter().find(|r| r["call_id"] == id) {
                    return result;
                }
                assert!(
                    Instant::now() < until,
                    "missing result for {id}: {:?}",
                    answers(&asked)
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let cards = |host: &Host<Runs>, session: &str| host.view(COMPUTER, session).runs.clone();
        let executed =
            |host: &Host<Runs>| host.worker().pool().host().executed.lock().unwrap().len();
        let run = servers::RUN_TOOL.to_owned();

        show(&mut host, true);
        let session = started(&mut host, COMPUTER);
        assert!(registered(&asked).contains(&run));
        call(&mut host, &session);
        let [card] = &cards(&host, &session)[..] else {
            panic!("a card in Read-write mode: {:?}", answers(&asked))
        };

        // Read-only: the card is gone, and its approval, however late, runs nothing.
        show(&mut host, false);
        assert!(cards(&host, &session).is_empty());
        result_for(&card.call_id);
        assert_eq!(answers(&asked).len(), 1, "the card was answered");
        approve(&mut host, card);
        let reads = locals::tools(Place::Computer, false).unwrap();
        assert_eq!(registered(&asked), reads.into_keys().collect::<Vec<_>>());
        assert!(host.view(COMPUTER, &session).registered, "it goes on");
        host.handle(send(&host, COMPUTER, Some(&session))).unwrap();
        // The runtime asks for the tool all the same.
        let id = call(&mut host, &session);
        assert!(cards(&host, &session).is_empty());
        assert_eq!(result_for(&id)["error"]["kind"], "not_permitted");
        // Straight to what is new there: a conversation started in Read-only mode.
        let other = started(&mut host, COMPUTER);
        assert!(!registered(&asked).contains(&run));
        let id = call(&mut host, &other);
        assert!(cards(&host, &other).is_empty());
        assert_eq!(result_for(&id)["error"]["kind"], "not_permitted");

        // Read-write again: the old approval is still void, and a new request asks anew.
        show(&mut host, true);
        assert!(cards(&host, &session).is_empty());
        approve(&mut host, card);
        assert!(host.worker().pool().take_runs().is_empty());
        assert_eq!(executed(&host), 0);
        call(&mut host, &session);
        let [card] = &cards(&host, &session)[..] else {
            panic!("a new card: {:?}", answers(&asked).pop())
        };
        approve(&mut host, card);
        let until = Instant::now() + std::time::Duration::from_secs(10);
        while executed(&host) == 0 {
            assert!(Instant::now() < until, "it runs");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(executed(&host), 1);
    }

    /// M3b: a build without local places has none, whatever it is told, and a saved WSL profile is
    /// what it always was there.
    #[test]
    fn without_the_build_feature_there_are_no_local_places() {
        let (mut host, _, _root) = host();
        save_wsl(&host.settings, "Ubuntu", true);
        let before = host.target("server-1").unwrap().identity;
        save_wsl(&host.settings, "Ubuntu", false);
        for (server, local) in [
            (COMPUTER, this_computer("alice")),
            ("server-1", ubuntu("id-1")),
        ] {
            assert_eq!(
                host.handle(opened(server, local)),
                Err(Refusal::UnknownServer)
            );
        }
        assert_eq!(host.target(COMPUTER).err(), Some(Refusal::UnknownServer));
        assert_eq!(host.target("server-1").unwrap().identity, before);
        assert_eq!(host.destination("").identities.len(), 1);
    }

    /// M3b: a WSL profile is a server while it connects over SSH, and the distribution itself
    /// while it is opened directly. Neither has the other's conversations, one not opened yet has
    /// no identity, and a distribution installed again under the same name is another.
    #[test]
    fn a_wsl_profile_is_a_server_or_a_distribution_never_both() {
        let (host, _, _root) = host();
        let mut host = host.with_locals(true);
        save_wsl(&host.settings, "Ubuntu", true);
        let over_ssh = started(&mut host, "server-1");
        let server = host.target("server-1").unwrap().identity;

        save_wsl(&host.settings, "Ubuntu", false);
        assert_eq!(host.target("server-1").err(), Some(Refusal::NotOpened));
        assert!(host.destination("").identities.is_empty());
        assert!(
            host.handle(send(&host, "server-1", Some(&over_ssh)))
                .is_err()
        );

        host.handle(opened("server-1", ubuntu("id-1"))).unwrap();
        let direct = started(&mut host, "server-1");
        let read_only = |host: &Host<NoTools>, session: &str| {
            let listed = host.listed("server-1");
            let found = listed.iter().find(|c| c.session == session).unwrap();
            found.read_only.is_some()
        };
        assert!(read_only(&host, &over_ssh) && !read_only(&host, &direct));

        // Another distribution's workspace says nothing about this profile's.
        save_wsl(&host.settings, "Debian", false);
        assert_eq!(host.target("server-1").err(), Some(Refusal::NotOpened));
        save_wsl(&host.settings, "Ubuntu", false);
        assert!(!read_only(&host, &direct));

        // Installed again: the same name, another id.
        host.handle(opened("server-1", ubuntu("id-2"))).unwrap();
        assert!(read_only(&host, &direct));
        assert!(!host.view("server-1", &direct).registered);

        // Over SSH again: the server's own conversation, and not the distribution's.
        save_wsl(&host.settings, "Ubuntu", true);
        assert_eq!(host.target("server-1").unwrap().identity, server);
        assert!(!read_only(&host, &over_ssh) && read_only(&host, &direct));
    }

    /// M3b: another account or machine under the same id ends what the earlier one was connected
    /// as, before any connection is reported again.
    #[test]
    fn a_changed_local_place_keeps_no_connection() {
        let (host, _, _root) = host();
        let mut host = host.with_locals(true);
        let connection = |host: &Host<NoTools>| {
            let target = host.target(COMPUTER).unwrap();
            host.connection(&target).map(|(generation, _)| generation)
        };
        host.handle(opened(COMPUTER, this_computer("alice")))
            .unwrap();
        host.handle(connected(&host, COMPUTER, 3)).unwrap();
        assert_eq!(connection(&host), Some(3));
        // Opened again unchanged: nothing ends.
        host.handle(opened(COMPUTER, this_computer("alice")))
            .unwrap();
        assert_eq!(connection(&host), Some(3));
        host.handle(opened(COMPUTER, this_computer("bob"))).unwrap();
        assert_eq!(connection(&host), None);
    }
}
