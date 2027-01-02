//! The Copilot panel (design: Copilot panel). It is built and tested in every build, and shown only
//! with the `copilot-preview` feature.
//!
//! The panel never talks to the runtime itself. It shows what the worker reports for the server's
//! conversation, and queues the person's actions for the worker, which checks each one again
//! before anything is written. What the panel checks here decides only what it offers: Allow on a
//! consent card is offered only while the card's frozen destination is still the panel's.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::Instant;

use arcnix_core::automation::copilot::attachments::{self, Attachment, MAY_BE_INCOMPLETE, Source};
use arcnix_core::automation::copilot::executor::Card;
use arcnix_core::automation::copilot::host::{Command, Listed};
use arcnix_core::automation::copilot::locals::Place;
use arcnix_core::automation::copilot::redaction::Redactor;
use arcnix_core::automation::copilot::server_tools::Unsent;
use arcnix_core::automation::copilot::worker::{self, Item, Question, RerunCard};
use arcnix_core::automation::copilot::{
    runtime as copilot_runtime, servers as copilot_servers, settings as copilot_settings,
};
use serde_json::Value;

use super::copilot_local;
use super::copilot_runs::RunView;
use crate::automation::copilot_desktop::{self, MessageContext};
use crate::i18n::desktop as i18n;
use crate::i18n::desktop::icon_action;
use crate::*;

/// A server tab's panel. It is kept with the server's session, so it stays as it was while the
/// person moves between servers.
#[derive(Clone, Default)]
pub(crate) struct Panel {
    pub(crate) open: bool,
    /// Per-server display preference only. Never changes the context of a message.
    pub(crate) show_context: bool,
    pub(crate) composer: String,
    /// The conversation shown: its session id. `None` starts a new one with the next message.
    pub(crate) conversation: Option<String>,
    /// Free text typed into each question card, by question id.
    pub(crate) answers: HashMap<String, String>,
    pub(crate) error: String,
    /// Refused text that could not go back into the composer without overwriting newer edits.
    pub(crate) returned: Vec<String>,
    /// The activity rows opened to their steps: by conversation and the row's first entry.
    pub(crate) expanded: HashSet<(Option<String>, usize)>,
    /// The server's conversations while History is open.
    pub(crate) history: Option<Vec<Listed>>,
    /// History was asked for and nothing took its place since: an answer that comes when this is
    /// off is dropped.
    pub(crate) listing: bool,
    /// Whether the activity log is open in place of the conversation (M2d).
    pub(crate) log: bool,
    /// The title being typed while the conversation is renamed.
    pub(crate) renaming: Option<String>,
    /// Whether opening the panel already resumed a conversation, or the person chose one: it
    /// resumes once.
    pub(crate) resumed: bool,
    /// Bumped when the person moves to another conversation or a new one: what an earlier command
    /// shows or returns is then ignored (from 1244aa5).
    pub(crate) revision: u64,
    /// A conversation is being chosen (resumed, opened from History, or a first message is on its
    /// way): nothing is sent meanwhile.
    pub(crate) selecting: bool,
    /// The attachments the next message carries, redacted, as their chips preview them.
    pub(crate) attachments: Vec<Attachment>,
    /// The attachment chip whose content is shown, by its position.
    pub(crate) previewing: Option<usize>,
    /// What Ask Copilot chose while the runtime was not running yet: made into attachments
    /// once it runs, for the destination it was chosen for.
    pub(crate) waiting: Vec<Asked>,
    /// Ask Copilot's file checks and reads the server has not answered yet, by request serial: a
    /// reply nobody waits for is dropped.
    pub(crate) reading: Vec<Reading>,
}

/// What Ask Copilot chose, before it is redacted into an attachment.
#[derive(Clone)]
pub(crate) struct Asked {
    pub(crate) source: Source,
    pub(crate) label: String,
    /// What was read, or why it could not be.
    pub(crate) content: Result<String, String>,
    pub(crate) bound: Bound,
}

/// The destination something was asked for, as this window knew it then (review 4): it is
/// attached for that destination or not at all, never moved to another one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Bound {
    /// The recipient the panel showed when it was chosen: the runtime's while one runs, otherwise
    /// the one this window's settings name (review 5). `None` when that cannot be known; such an
    /// item is attached nowhere, and the person is asked to add it again.
    pub(crate) recipient: Option<String>,
    /// The server identity the session had authenticated.
    pub(crate) identity: Option<arcnix_core::automation::copilot::servers::Identity>,
}

impl Bound {
    /// What the selected session is asked for now.
    pub(crate) fn now(s: &State) -> Self {
        Self {
            recipient: intended_recipient(s),
            identity: s.authenticated.clone(),
        }
    }

    /// Whether what was asked for this destination may be attached for `expected`.
    fn fits(&self, expected: &arcnix_core::automation::copilot::host::Expected) -> bool {
        self.recipient.as_deref() == Some(expected.recipient.as_str())
            && self.identity.is_some()
            && self.identity == expected.identity
    }
}

/// The recipient the panel's header names now (see `recipient_label`): the running runtime's
/// destination, or else the one this window's settings make. Settings make one recipient for
/// every preset whether a key is saved or not, except Custom, whose keyed and keyless routes
/// differ; while no runtime says which, its recipient is not known.
fn intended_recipient(s: &State) -> Option<String> {
    if let Some(destination) = &s.copilot.destination {
        return Some(destination.recipient.clone());
    }
    let ai = &s.config.settings.ai;
    let keyed = copilot_settings::recipient_of(ai, true)?;
    (copilot_settings::recipient_of(ai, false).as_deref() == Some(keyed.as_str())).then_some(keyed)
}

/// An Ask Copilot file check or read the server has not answered yet.
#[derive(Clone)]
pub(crate) struct Reading {
    pub(crate) serial: u64,
    pub(crate) source: Source,
    pub(crate) path: String,
    /// The editor's text, which goes once its path is checked.
    pub(crate) draft: Option<String>,
    pub(crate) bound: Bound,
}

/// Said when Ask Copilot items were dropped rather than moved to another destination.
pub(crate) const DROPPED: &str = "Arcnix dropped what Ask Copilot added, because the provider or the server connection changed. Ask Copilot again to add it.";
/// Said when Ask Copilot items were dropped because the panel could not tell which provider
/// they would go to.
pub(crate) const UNKNOWN_RECIPIENT: &str = "Arcnix dropped what Ask Copilot added, because it could not tell which provider would receive it. Ask Copilot again now that the provider is shown.";

/// The notice for items dropped from a panel: any chosen while the recipient was unknown, or
/// else moved ones.
fn dropped_notice<'a>(bounds: impl IntoIterator<Item = &'a Bound>) -> Option<&'static str> {
    let mut notice = None;
    for bound in bounds {
        if bound.recipient.is_none() {
            return Some(UNKNOWN_RECIPIENT);
        }
        notice = Some(DROPPED);
    }
    notice
}

/// Drops this panel's Ask Copilot items that were not chosen for `recipient`, waiting or still
/// being read, and says so. An item whose recipient was not known is dropped too: it is never
/// taken for whichever recipient comes first.
pub(crate) fn drop_moved(panel: &mut Panel, recipient: &str) {
    let kept = |bound: &Bound| bound.recipient.as_deref() == Some(recipient);
    let (waiting, dropped): (Vec<Asked>, Vec<Asked>) = std::mem::take(&mut panel.waiting)
        .into_iter()
        .partition(|asked| kept(&asked.bound));
    let (reading, unread): (Vec<Reading>, Vec<Reading>) = std::mem::take(&mut panel.reading)
        .into_iter()
        .partition(|read| kept(&read.bound));
    panel.waiting = waiting;
    panel.reading = reading;
    let bounds = dropped
        .iter()
        .map(|asked| &asked.bound)
        .chain(unread.iter().map(|read| &read.bound));
    if let Some(notice) = dropped_notice(bounds) {
        panel.error = notice.into();
    }
}

impl Panel {
    /// Adds an attachment to the composer: at most [`attachments::MAX_PER_MESSAGE`], and the
    /// same one once.
    pub(crate) fn attach(&mut self, attachment: Attachment) {
        if self.attachments.contains(&attachment) {
            return;
        }
        if self.attachments.len() >= attachments::MAX_PER_MESSAGE {
            self.error = "A message carries at most 8 attachments.".into();
            return;
        }
        self.attachments.push(attachment);
    }
}

impl Panel {
    /// New conversation: the next message starts one, and nothing resumes or shows another until
    /// the person chooses it.
    pub(crate) fn new_conversation(&mut self) {
        self.revision += 1;
        self.selecting = false;
        self.conversation = None;
        self.history = None;
        self.listing = false;
        self.log = false;
        self.renaming = None;
        self.resumed = true;
        self.error.clear();
    }

    /// The person, or opening the panel, chose to show another conversation.
    pub(crate) fn select(&mut self) {
        self.revision += 1;
        self.selecting = true;
        self.history = None;
        self.listing = false;
        self.log = false;
        self.renaming = None;
        self.resumed = true;
        self.error.clear();
    }
}

/// The runtime as every panel sees it: one runtime serves all servers.
#[derive(Clone, Default)]
pub(crate) struct Shared {
    /// Whether the pinned runtime is installed, as the worker last found it.
    pub(crate) installed: bool,
    pub(crate) phase: Phase,
    /// The running runtime's recipient: where a card's content would go now.
    pub(crate) recipient: String,
    /// What the worker reports, by session id.
    pub(crate) views: Arc<HashMap<String, View>>,
    pub(crate) commands: Option<Sender<copilot_thread::Input>>,
    /// Where messages go now, as the thread last reported it: what the panel shows, and what a
    /// message is sent for.
    pub(crate) destination: Option<arcnix_core::automation::copilot::host::Destination>,
    /// Each server's SSH connection, as the thread last heard it.
    pub(crate) connections: HashMap<String, super::copilot_thread::Connection>,
    /// Downloading the pinned runtime, when it is not installed.
    pub(crate) download: RuntimeDownload,
    /// Every task proposal this window saw, and where each is in its life (M2a).
    pub(crate) proposals: crate::copilot_tasks::Registry,
    /// What the person typed or chose at each command (M2b).
    pub(crate) runs: HashMap<String, super::copilot_runs::Form>,
    /// Why no command can run here, when Arcnix cannot keep its record of them (M2b).
    pub(crate) commands_error: Option<String>,
    /// What the copilot asked to do, by server identity, from Arcnix's journal (M2d); `None` until
    /// the copilot's thread read it.
    pub(crate) log: Option<Arc<arcnix_core::automation::copilot::journal::Log>>,
    /// All of its data is being deleted: nothing starts meanwhile.
    pub(crate) deleting: bool,
}

/// The runtime's download, offered while it is not installed (design: States, "Runtime not
/// installed": its size, a Download button, progress and Cancel).
#[derive(Clone, Debug, Default)]
pub(crate) enum RuntimeDownload {
    #[default]
    Idle,
    Downloading {
        cancel: Arc<std::sync::atomic::AtomicBool>,
        percent: u64,
    },
    Failed(String),
}

impl RuntimeDownload {
    pub(crate) fn downloading(&self) -> bool {
        matches!(self, Self::Downloading { .. })
    }
}

/// What the Download row says before a download: the package's size, a local package in
/// development builds, or that none is published for this system.
pub(crate) fn download_text(size: Option<u64>) -> String {
    match size {
        Some(0) => "Install the copilot runtime from the local package.".into(),
        Some(size) => format!(
            "Download the copilot runtime ({} MB). It is verified before it is installed.",
            size.div_ceil(1_000_000)
        ),
        None => "The copilot runtime is not available for this system yet.".into(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Phase {
    #[default]
    Stopped,
    Starting,
    /// The start failed: the reason and the end of the runtime's stderr.
    Failed(String),
    Running,
    /// Another Arcnix window holds the runtime.
    Elsewhere,
}

/// A conversation as the worker reports it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct View {
    pub(crate) items: Vec<Item>,
    pub(crate) cards: Vec<CardView>,
    pub(crate) questions: Vec<Question>,
    /// Requests to repeat a read whose outcome is unknown.
    pub(crate) reruns: Vec<RerunView>,
    /// The commands waiting for the person's approval (M2b).
    pub(crate) runs: Vec<arcnix_core::automation::copilot::executor::RunCard>,
    /// Text the runtime did not keep, offered back for the composer.
    pub(crate) drafts: Vec<String>,
    pub(crate) running: bool,
    /// Whether the session's tools are registered on the current connection.
    pub(crate) registered: bool,
    /// Why the conversation can only be read, when it can.
    pub(crate) read_only: Option<&'static str>,
    /// Its title; empty while it has none.
    pub(crate) title: String,
    /// The provider it is bound to, while that is another than the runtime's.
    pub(crate) other_provider: Option<String>,
}

/// The design's States table, for one server tab, in the order the panel checks them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    /// The runtime is not validated on this platform yet.
    NotValidated,
    NotInstalled,
    NoProvider,
    /// The provider cannot be used by the copilot, with the reason.
    Unavailable(String),
    /// The server's host key is not trusted, so it has no identity.
    Untrusted,
    /// The copilot does not work on this computer.
    NoComputer,
    /// The distribution is open, but as root, or Arcnix could not tell which one it is.
    NoDistribution,
    /// A local place whose workspace is not open.
    Closed(Place),
    Elsewhere,
    Starting,
    Failed(String),
    /// The server is not connected: history stays readable, sending is off.
    NotConnected,
    /// The conversation's tools are being registered on this connection.
    Reconnecting,
    Ready,
}

/// What [`status`] is decided from.
pub(crate) struct Inputs<'a> {
    pub(crate) validated: bool,
    pub(crate) installed: bool,
    /// `None` without a provider; otherwise whether the copilot can use it.
    pub(crate) provider: Option<Result<(), String>>,
    pub(crate) trusted: bool,
    pub(crate) place: Place,
    pub(crate) phase: &'a Phase,
    pub(crate) connected: bool,
    /// The shown conversation, if any.
    pub(crate) view: Option<&'a View>,
}

pub(crate) fn status(inputs: &Inputs) -> Status {
    if !inputs.validated {
        return Status::NotValidated;
    }
    if !inputs.installed {
        return match inputs.phase {
            Phase::Failed(reason) => Status::Failed(reason.clone()),
            Phase::Starting => Status::Starting,
            _ => Status::NotInstalled,
        };
    }
    match &inputs.provider {
        None => return Status::NoProvider,
        Some(Err(reason)) => return Status::Unavailable(reason.clone()),
        Some(Ok(())) => {}
    }
    if !inputs.trusted {
        return match inputs.place {
            Place::Server => Status::Untrusted,
            Place::Computer if inputs.connected => Status::NoComputer,
            Place::Wsl if inputs.connected => Status::NoDistribution,
            // Its identity is known once its workspace opens.
            place => Status::Closed(place),
        };
    }
    match inputs.phase {
        Phase::Elsewhere => return Status::Elsewhere,
        Phase::Stopped | Phase::Starting => return Status::Starting,
        Phase::Failed(reason) => return Status::Failed(reason.clone()),
        Phase::Running => {}
    }
    if !inputs.connected {
        return match inputs.place {
            Place::Server => Status::NotConnected,
            place => Status::Closed(place),
        };
    }
    match inputs.view {
        Some(view) if !view.registered && view.read_only.is_none() => Status::Reconnecting,
        _ => Status::Ready,
    }
}

impl Status {
    /// The line the panel shows instead of the composer, when it cannot send.
    pub(crate) fn message(&self) -> Option<String> {
        Some(match self {
            Self::NotValidated => "The copilot is not available on this platform yet.".into(),
            Self::NotInstalled => "The copilot runtime is not installed.".into(),
            Self::NoProvider => "Choose an AI provider in Settings to use the copilot.".into(),
            Self::Unavailable(reason) => reason.clone(),
            Self::Untrusted => {
                "Connect to this server once and trust its host key to use the copilot.".into()
            }
            Self::NoComputer => "The copilot cannot work on this computer yet.".into(),
            Self::NoDistribution => "The copilot does not work in this WSL distribution. It has to be running, and to open as an ordinary user, not as root.".into(),
            Self::Closed(Place::Wsl) => {
                "Open this WSL distribution to use the copilot. Earlier messages stay readable."
                    .into()
            }
            Self::Closed(_) => {
                "Open this computer's desktop to use the copilot. Earlier messages stay readable."
                    .into()
            }
            Self::Elsewhere => "The copilot is open in another Arcnix window.".into(),
            Self::Starting => "Starting the copilot…".into(),
            Self::Failed(reason) => match reason.as_str() {
                arcnix_core::automation::ai::MISSING_KEY => "Enter an API key in Settings → Copilot".into(),
                arcnix_core::automation::ai::MISSING_MODEL => "Enter a model in Settings → Copilot".into(),
                _ => reason.clone(),
            },
            Self::NotConnected => {
                "This server is not connected. Earlier messages stay readable.".into()
            }
            Self::Reconnecting => "Reconnecting the copilot's tools…".into(),
            Self::Ready => return None,
        })
    }
}

/// Whether the composer can send now.
pub(crate) fn can_send(status: &Status, view: Option<&View>, composer: &str) -> bool {
    *status == Status::Ready
        && view.is_none_or(|view| view.read_only.is_none())
        && !composer.trim().is_empty()
}

/// A re-run card (design: Re-run path): what the copilot asks to read again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RerunView {
    pub(crate) approval_id: String,
    pub(crate) tool: String,
    /// The arguments, as the runtime asked to repeat them.
    pub(crate) args: String,
}

impl RerunView {
    pub(crate) fn of(card: &RerunCard) -> Self {
        Self {
            approval_id: card.approval_id.clone(),
            tool: card.rerun.tool.clone(),
            args: card.args.to_string(),
        }
    }
}

/// A consent card: the frozen snapshot and destination the executor made, and what the panel
/// shows of them.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CardView {
    pub(crate) call_id: String,
    pub(crate) tool: String,
    /// The tool's arguments, as the model gave them.
    pub(crate) args: String,
    pub(crate) server: String,
    pub(crate) account: String,
    pub(crate) recipient: String,
    /// Exactly what Allow sends: the redacted result, decoded.
    pub(crate) content: Arc<str>,
    pub(crate) redactions: usize,
    pub(crate) expires: Instant,
    /// A warning line for a source named like a secrets file.
    pub(crate) warning: Option<&'static str>,
}

/// Said on a card whose content was cut (F2): what Allow sends is not the whole.
const PARTIAL: &str = "partial: part of it was left out";

impl CardView {
    /// Whether the content says it was cut (the result's `truncated` report).
    fn truncated(&self) -> bool {
        serde_json::from_str::<Value>(&self.content)
            .ok()
            .and_then(|content| content.get("truncated").and_then(Value::as_bool))
            == Some(true)
    }

    pub(crate) fn of(card: &Card) -> Self {
        let path = card
            .args
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Self {
            call_id: card.call_id.clone(),
            tool: card.tool.clone(),
            args: card.args.to_string(),
            server: card.server.clone(),
            account: card.account.clone(),
            recipient: card.recipient.clone(),
            content: Arc::clone(&card.content),
            redactions: card.redactions,
            expires: card.expires,
            warning: secrets_like(path).then_some(
                "This file's name suggests it holds secrets. Check the content before allowing.",
            ),
        }
    }

    /// The size the person is shown: the bytes Allow sends.
    pub(crate) fn size(&self) -> usize {
        self.content.len()
    }
}

/// Said before the reason the journal of commands (M2b) and file edits (M2c) cannot be used.
const NO_COMMANDS: &str = no_changes(super::COPILOT_COMMANDS, super::COPILOT_EDITS);
const fn no_changes(commands: bool, edits: bool) -> &'static str {
    match (commands, edits) {
        (true, true) => {
            "The copilot cannot run commands or change files: Arcnix cannot keep its record of them."
        }
        (false, true) => {
            "The copilot cannot change files: Arcnix cannot keep its record of the changes."
        }
        _ => "The copilot cannot run commands: Arcnix cannot keep its record of them.",
    }
}

/// What the runtime may still hide after Allow (follow-up F3/F4): said on every card.
const RUNTIME_MASKING: &str = "The copilot runtime may also hide long hexadecimal or base64 runs before the provider gets this.";

/// Files named like `.env` or `*credentials*` (design: Redaction inside Arcnix, Paths).
fn secrets_like(path: &str) -> bool {
    let name = path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    name == ".env" || name.starts_with(".env.") || name.contains("credentials")
}

/// Where the panel would send a card's content now.
pub(crate) struct Destination<'a> {
    pub(crate) server: &'a str,
    pub(crate) account: &'a str,
    pub(crate) recipient: &'a str,
}

/// Why Allow is not offered on a card: its frozen destination is no longer the panel's, or its
/// time ran out. The executor revalidates all of it again on Allow.
pub(crate) fn allow_problem(
    card: &CardView,
    now: &Destination,
    at: Instant,
) -> Option<&'static str> {
    if card.server != now.server || card.account != now.account {
        Some("This request was made for another server or account. Decline it.")
    } else if card.recipient != now.recipient {
        Some("The AI provider changed after this was asked. Decline it, and ask again if needed.")
    } else if at >= card.expires {
        Some("This request expired.")
    } else {
        None
    }
}

/// The selected server's panel.
fn panel(s: &State) -> &Panel {
    &s.copilot_panel
}

fn panel_mut(s: &mut State) -> &mut Panel {
    &mut s.copilot_panel
}

/// Whether the conversation has its place, and not History or the activity log.
fn shows_conversation(s: &State) -> bool {
    panel(s).history.is_none() && !panel(s).log
}

/// The conversation the panel shows, as the worker reports it.
fn view(s: &State) -> Option<&View> {
    panel(s)
        .conversation
        .as_ref()
        .and_then(|session| s.copilot.views.get(session))
}

/// Whether the copilot has an identity for the selected session: a server whose host key Arcnix
/// trusts, or a local place its workspace found.
fn trusted(s: &State) -> bool {
    copilot_local::selected(s).is_some()
}

/// `None` without a provider; otherwise whether the copilot can use it, and why not (owner
/// decision 10: only the first release's four, and nothing switches provider).
fn provider_check(ai: &arcnix_core::automation::ai::AiSettings) -> Option<Result<(), String>> {
    (!ai.is_off()).then(|| {
        copilot_settings::available(ai)
            .and_then(|()| copilot_settings::route(ai, true))
            .map(drop)
            .map_err(|error| format!("{error:#}"))
    })
}

pub(crate) fn current_status(s: &State) -> Status {
    if (panel(s).selecting || (panel(s).conversation.is_some() && view(s).is_none()))
        && matches!(s.copilot.phase, Phase::Running)
    {
        return Status::Reconnecting;
    }
    let ai = &s.config.settings.ai;
    status(&Inputs {
        validated: copilot_runtime::validated_platform(),
        installed: s.copilot.installed,
        provider: provider_check(ai),
        trusted: trusted(s),
        phase: &s.copilot.phase,
        // An open distribution without an identity says why it has none.
        connected: copilot_local::selected_connected(s)
            || (copilot_local::place(s) == Place::Wsl && s.connection_active()),
        place: copilot_local::place(s),
        view: view(s),
    })
}

/// The message in the composer, sent for the destination the panel shows now; none while no
/// runtime runs.
fn send_command(s: &State) -> Option<Command> {
    let server = s.selected.clone()?;
    let panel = panel(s);
    let expected = s.copilot.destination.as_ref()?.expected(&server);
    let context = expected
        .identity
        .as_ref()
        .and_then(|identity| copilot_desktop::message_context(s, &server, identity));
    Some(Command::Send {
        expected,
        server,
        session: panel.conversation.clone(),
        text: panel.composer.clone(),
        context: context.map(Box::new),
        attachments: panel.attachments.clone(),
    })
}

/// The attachments Ask Copilot chose for the selected server, for the copilot to redact, once it
/// runs and the server has an identity.
pub(crate) fn attach_commands(s: &mut State) -> Vec<Command> {
    if s.copilot.phase != Phase::Running || s.copilot.commands.is_none() {
        return Vec::new();
    }
    let Some(server) = s.selected.clone() else {
        return Vec::new();
    };
    let Some(expected) = s
        .copilot
        .destination
        .as_ref()
        .map(|destination| destination.expected(&server))
        .filter(|expected| expected.identity.is_some())
    else {
        return Vec::new();
    };
    let panel = panel_mut(s);
    let (fit, moved): (Vec<Asked>, Vec<Asked>) = std::mem::take(&mut panel.waiting)
        .into_iter()
        .partition(|asked| asked.bound.fits(&expected));
    if let Some(notice) = dropped_notice(moved.iter().map(|asked| &asked.bound)) {
        panel.error = notice.into();
    }
    fit.into_iter()
        .map(|asked| Command::Attach {
            server: server.clone(),
            source: asked.source,
            label: asked.label,
            content: asked.content,
            expected: expected.clone(),
        })
        .collect()
}

/// The server's answer to an Ask Copilot file check or read, as what to add for the destination
/// it was asked for: text, or why nothing of it is sent. An answer nobody waits for (a stale
/// request, or one dropped since) adds nothing; a Files read that failed says so instead.
pub(crate) fn file_answer(
    s: &mut State,
    serial: u64,
    result: Result<Result<Vec<u8>, Unsent>, String>,
) -> Option<Asked> {
    use arcnix_core::automation::copilot::host::{NEVER_SENT, PATH_UNCHECKED, THROUGH_A_LINK};
    use arcnix_core::automation::copilot::local_files::OTHER_NAMES;
    let place = copilot_local::place(s);
    let panel = panel_mut(s);
    let at = panel
        .reading
        .iter()
        .position(|read| read.serial == serial)?;
    let reading = panel.reading.remove(at);
    let content = match (result, reading.draft) {
        (Ok(Ok(_)), Some(draft)) => Ok(draft),
        (Ok(Ok(bytes)), None) => String::from_utf8(bytes)
            .ok()
            .filter(|text| !text.contains('\0'))
            .ok_or_else(|| "This file is not text.".to_owned()),
        (Ok(Err(Unsent::NeverSent)), _) => Err(NEVER_SENT.to_owned()),
        (Ok(Err(Unsent::Link)), _) => Err(THROUGH_A_LINK.to_owned()),
        (Ok(Err(Unsent::OtherNames)), _) => Err(OTHER_NAMES.to_owned()),
        (Err(_), Some(_)) => Err(place.says(PATH_UNCHECKED)),
        (Err(error), None) => {
            panel.open = true;
            panel.error = format!(
                "{} {error}",
                i18n::translate("Arcnix could not read the file:")
            );
            return None;
        }
    };
    Some(Asked {
        source: reading.source,
        label: reading.path,
        content,
        bound: reading.bound,
    })
}

/// Whether an attachment is command output that may not be all there is.
fn incomplete(source: Source, label: &str) -> bool {
    source == Source::CommandOutput && label == MAY_BE_INCOMPLETE
}

/// An attachment chip's title: where it came from, and what it is.
pub(crate) fn attachment_title(attachment: &Attachment) -> String {
    if incomplete(attachment.source, &attachment.label) {
        return i18n::translate("Command output (may be incomplete)");
    }
    let source = i18n::translate(attachment.source.name());
    if attachment.label == attachment.source.name() {
        return source;
    }
    format!("{source}: {}", attachment.label)
}

/// What an attachment chip says of how much is sent: all of it, cut, or nothing, and why.
pub(crate) fn attachment_note(attachment: &Attachment, place: Place) -> String {
    if let Some(reason) = &attachment.skipped {
        return format!(
            "{} {}",
            i18n::translate("Skipped:"),
            i18n::translate(reason)
        );
    }
    let size = crate::shared::formatting::bytes(attachment.content.len() as u64);
    let lines = match attachment.lines {
        1 => i18n::translate("1 line."),
        n => i18n::translate(&format!("{n} lines.")),
    };
    let sent = match attachment.cut_from {
        Some(total) => i18n::translate(&format!(
            "Cut: the first {size} of {} is sent.",
            crate::shared::formatting::bytes(total as u64)
        )),
        None => i18n::translate(&format!("{size}, sent whole.")),
    };
    let mut note = format!(
        "{} {lines} {sent}",
        i18n::translate(&place.says(attachment_scope(attachment.source)))
    );
    if attachment.redactions > 0 {
        note.push(' ');
        note.push_str(&i18n::translate(&format!(
            "{} redacted.",
            attachment.redactions
        )));
    }
    note
}

/// What an entry point attaches, as its chip says before anything is sent (review 4): the editor
/// and Logs attach more than a selection, and say so.
pub(crate) fn attachment_scope(source: Source) -> &'static str {
    match source {
        Source::TerminalSelection => "The text selected in the terminal.",
        Source::Editor => "The whole text in the editor, unsaved edits included, not a selection.",
        Source::Logs => "Every line Logs shows with its current filter.",
        Source::Service => "The selected row of Services.",
        Source::File => "The whole file, as saved on the server.",
        Source::CommandOutput => "What the command printed, as far as Arcnix kept it.",
    }
}

/// The command that resumes the selected server's conversation when its panel opens: once per
/// panel, while it shows none and the person did not choose New conversation or another one,
/// and only while the runtime runs and the server has an identity. Marks it done.
pub(crate) fn resume_command(s: &mut State) -> Option<Command> {
    if s.copilot.phase != Phase::Running || s.copilot.commands.is_none() {
        return None;
    }
    let server = s.selected.clone()?;
    s.copilot.destination.as_ref()?.identities.get(&server)?;
    let panel = panel_mut(s);
    if !panel.open || panel.conversation.is_some() || panel.resumed {
        return None;
    }
    panel.select();
    Some(Command::Open {
        server,
        session: None,
    })
}

/// What continuing a conversation with the current provider sends, said before it is done
/// (design: Recipient binding): the provider, and the whole history with its tool results.
pub(crate) fn continue_text(s: &State) -> Option<String> {
    let view = view(s)?;
    view.other_provider.as_ref()?;
    let tools = view
        .items
        .iter()
        .filter(|item| matches!(item, Item::Tool { .. }))
        .count();
    Some(format!(
        "Continue this conversation with {}? With your next message, its whole history goes there, including {} tool results and any summaries.",
        recipient_label(s),
        tools
    ))
}

/// A conversation's title as the panel shows it.
fn title_text(title: &str) -> String {
    if title.trim().is_empty() {
        i18n::translate("Untitled conversation")
    } else {
        title.to_owned()
    }
}

/// A History entry's second line: the provider it is bound to and when it was last used.
fn listed_meta(listed: &Listed) -> String {
    let when = crate::shared::formatting::timestamp(u64::try_from(listed.last_used).ok());
    format!("{} · {when}", listed.provider)
}

/// The chips of the context block the next message would carry (F1). The worker may leave out more
/// (a field redaction would change), and the chips under the sent message show what went. None
/// while a turn runs, as a steer carries none.
fn composer_chips(s: &State) -> Vec<(String, String)> {
    if view(s).is_some_and(|v| v.running) {
        return Vec::new();
    }
    let Some(Command::Send {
        context: Some(context),
        ..
    }) = send_command(s)
    else {
        return Vec::new();
    };
    // The worker makes the placeholders: the name says here only that a part will be hidden.
    chips(&context.bounded(&Redactor::new([]), |_| Some("concealed".into())))
}

/// A block's fields as chips: label and value.
fn chips(context: &MessageContext) -> Vec<(String, String)> {
    context
        .fields()
        .into_iter()
        .map(|(label, value)| (label.to_owned(), value.to_owned()))
        .collect()
}

/// A row of chips, each "label: value", the label translated.
fn chip_row(chips: impl Into<Bond<Vec<(String, String)>>>) -> impl Widget {
    let chips: Bond<Vec<(String, String)>> = chips.into();
    row().class("copilot-chips").fill(
        each(chips)
            .key(|(label, value)| format!("{label}\u{0}{value}"))
            .children(|chip| {
                text()
                    .class("copilot-chip")
                    .content(chip.value.map(|(label, value)| {
                        let label = i18n::translate(label.as_str());
                        if value.is_empty() {
                            label
                        } else {
                            format!("{label}: {value}")
                        }
                    }))
            }),
    )
}

/// The attachments the next message carries (design: Context chips): each with what it is, how
/// much of it is sent, a preview of exactly that, and Remove.
fn attachment_chips(ui: Ui) -> impl Widget {
    let state = ui.state;
    let items = state.map(|s| {
        panel(s)
            .attachments
            .iter()
            .enumerate()
            .map(|(index, attachment)| (index, attachment.clone()))
            .collect::<Vec<_>>()
    });
    col().class("copilot-attachments").fill(
        each(items)
            .key(|(index, attachment)| format!("{index}\u{0}{}", attachment.label))
            .children(move |item| {
                let index = item.value.get().0;
                let preview = ui.clone();
                let remove = ui.clone();
                let open = state.map(move |s| panel(s).previewing == Some(index));
                col()
                    .class(item.value.map(|(_, a)| {
                        if a.skipped.is_some() {
                            "copilot-attachment skipped".to_owned()
                        } else {
                            "copilot-attachment".to_owned()
                        }
                    }))
                    .fill((
                        row().class("copilot-attachment-head").fill((
                            text()
                                .class("copilot-attachment-title")
                                .content(item.value.map(|(_, a)| attachment_title(a))),
                            when(item.value.map(|(_, a)| a.skipped.is_none()), move || {
                                let preview = preview.clone();
                                icon_action("Preview attachment", Icon::OpenDocument).on_press(
                                    move || {
                                        preview.state.revise(|s| {
                                            let panel = panel_mut(s);
                                            panel.previewing = match panel.previewing {
                                                Some(shown) if shown == index => None,
                                                _ => Some(index),
                                            };
                                        })
                                    },
                                )
                            }),
                            icon_action("Remove attachment", Icon::Close).on_press(move || {
                                remove.state.revise(|s| {
                                    let panel = panel_mut(s);
                                    if index < panel.attachments.len() {
                                        panel.attachments.remove(index);
                                    }
                                    panel.previewing = None;
                                })
                            }),
                        )),
                        text()
                            .class("copilot-attachment-note")
                            .content(item.value.map(move |(_, a)| {
                                attachment_note(a, state.with(copilot_local::place))
                            })),
                        when(open, move || {
                            text()
                                .class("copilot-attachment-preview")
                                .selectable(true)
                                .content(item.value.map(|(_, a)| a.content.clone()))
                        }),
                    ))
            }),
    )
}

/// Who receives what the copilot sends: the running runtime's recipient, whichever window saved
/// it; while none runs, what this window's settings name.
fn recipient_label(s: &State) -> String {
    match &s.copilot.destination {
        Some(destination) => destination.label.clone(),
        None => copilot_settings::label(&s.config.settings.ai),
    }
}

/// The short header uses the active route, even after a change in another window.
/// Keep the full label available in the details and on consent cards.
fn model_text(label: &str) -> String {
    if let Some((route, url)) = label.rsplit_once(" · ")
        && url.contains("://")
        && let Some((_, model)) = route.split_once(" · ")
        && !model.is_empty()
    {
        return model.to_owned();
    }
    label.to_owned()
}

/// Expanded provider details.
fn recipient_text(label: &str) -> String {
    let parts: Vec<&str> = label.split(" · ").collect();
    match parts.split_last() {
        Some((last, rest)) if !rest.is_empty() && last.contains("://") => {
            format!("{} · {last}", rest.join(" / "))
        }
        _ => label.to_owned(),
    }
}

/// When the copilot asks, on every server: it has no permissions to set. A read comes before its
/// card, which shows what was read.
const ASKS: &str = asks(super::COPILOT_COMMANDS, super::COPILOT_EDITS);
const fn asks(commands: bool, edits: bool) -> &'static str {
    match (commands, edits) {
        (true, true) => {
            "Arcnix may read a folder, file, log or terminal on this computer first and hide the secrets it finds. Copilot then asks before any of it is sent to the AI provider. It also asks before it runs a command or changes a file."
        }
        (true, false) => {
            "Arcnix may read a folder, file, log or terminal on this computer first and hide the secrets it finds. Copilot then asks before any of it is sent to the AI provider. It also asks before it runs a command."
        }
        (false, true) => {
            "Arcnix may read a folder, file, log or terminal on this computer first and hide the secrets it finds. Copilot then asks before any of it is sent to the AI provider. It also asks before it changes a file."
        }
        (false, false) => {
            "Arcnix may read a folder, file, log or terminal on this computer first and hide the secrets it finds. Copilot then asks before any of it is sent to the AI provider."
        }
    }
}

/// The same for a local place, where the process list asks too.
const LOCAL_ASKS: &str = "Arcnix may read a folder, file, log, terminal or the process list here first and hide the secrets it finds. Copilot then asks before any of it is sent to the AI provider. It runs no commands and changes no files here.";

/// Arcnix's tools by the name the panel shows, and what it says while one runs.
const TOOLS: [(&str, &str, &str); 13] = [
    (
        "arcnix.context.get",
        "Server context",
        "Looking at the server…",
    ),
    (
        "arcnix.server.processes",
        "Process list",
        "Reading the process list…",
    ),
    (
        "arcnix.server.services",
        "Service list",
        "Reading the services…",
    ),
    (
        "arcnix.server.service_status",
        "Service status",
        "Checking a service…",
    ),
    ("arcnix.server.disks", "Disk usage", "Reading disk usage…"),
    ("arcnix.server.logs", "System logs", "Reading the logs…"),
    ("arcnix.files.list", "Folder listing", "Listing a folder…"),
    ("arcnix.files.read", "File contents", "Reading a file…"),
    (
        "arcnix.terminal.read",
        "Terminal output",
        "Reading the terminal…",
    ),
    (
        "arcnix.command.draft",
        "Command suggestion",
        "Suggesting a command…",
    ),
    ("arcnix.task.propose", "Task proposal", "Preparing a task…"),
    ("arcnix.server.run", "Command", "Asking to run a command…"),
    ("arcnix.files.edit", "File edit", "Asking to change a file…"),
];

/// The tool `name` names, however the runtime spelled it (`arcnix.server.disks`,
/// `arcnix_server_disks`).
fn known_tool(name: &str) -> Option<&'static (&'static str, &'static str, &'static str)> {
    let plain = |name: &str| -> String {
        name.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let wanted = plain(name);
    TOOLS.iter().find(|(id, ..)| plain(id) == wanted)
}

/// One tool call of the copilot's work, by the name the panel shows: Arcnix's label for its own
/// tools (an English source string), otherwise the runtime's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Step {
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) state: StepState,
    pub(crate) duration_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepState {
    Running,
    Done,
    Failed,
    Skipped,
}

/// The copilot's work between two messages, shown as one line that opens to its steps. Its
/// reasoning is never shown, only that it is thinking.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Activity {
    pub(crate) steps: Vec<Step>,
    /// What it is doing now, while its turn runs and nothing came after it.
    pub(crate) live: Option<&'static str>,
    /// The turn's token use, when this is the turn's last activity.
    pub(crate) tokens: Option<(u64, u64)>,
}

impl Activity {
    /// The line the panel shows for it: an English source string, whose counts the catalog
    /// translates as a template.
    pub(crate) fn summary(&self) -> String {
        if let Some(live) = self.live {
            return live.to_owned();
        }
        let failed = self
            .steps
            .iter()
            .filter(|step| step.state == StepState::Failed)
            .count();
        let used = match self.steps.len() {
            0 => return "Details".to_owned(),
            1 => "Used 1 tool".to_owned(),
            count => format!("Used {count} tools"),
        };
        match failed {
            0 => used,
            failed => format!("{used} · {failed} failed"),
        }
    }

    fn failed(&self) -> bool {
        self.steps
            .iter()
            .any(|step| step.state == StepState::Failed)
    }
}

/// A row of the conversation as the panel shows it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Row {
    User {
        text: String,
        pending: bool,
        /// The context block it carried, as chips (F1).
        context: Vec<(String, String)>,
        /// The attachments it carried, as chips: where each came from, and what it is.
        attached: Vec<(String, String)>,
    },
    /// A reply or a command draft.
    Answer(Item),
    Activity(Activity),
    /// A task the copilot proposed (M2a); nothing ran.
    Task(Box<arcnix_core::automation::copilot::executor::TaskProposal>),
    /// A command the copilot asked to run (M2b), and what became of it.
    Run(Box<RunView>),
    /// Something the person should read, never folded away: a notice, or why a turn ended early.
    /// `text` is an English source string; `detail` is shown as it came, after it.
    Notice {
        text: String,
        detail: Option<String>,
        problem: bool,
    },
}

impl Row {
    /// Rows are kept by their first entry and kind: one that changes kind is built again.
    fn kind(&self) -> u8 {
        match self {
            Self::User { .. } => 0,
            Self::Answer(_) => 1,
            Self::Activity(_) => 2,
            Self::Notice { .. } => 3,
            Self::Task(_) => 4,
            Self::Run(_) => 5,
        }
    }
}

/// Why a turn ended without completing, for the person.
fn ended_text(outcome: &str) -> String {
    match outcome {
        "errored" => "The reply failed.",
        "rate_limited" => "The provider is limiting requests. Wait a moment, then send again.",
        other => other,
    }
    .to_owned()
}

/// The conversation's rows, each with the index of its first entry: messages and replies as they
/// are, each run of reasoning and tool calls folded into one activity row, and notices.
pub(crate) fn rows(view: &View) -> Vec<(usize, Row)> {
    let mut rows: Vec<(usize, Row)> = Vec::new();
    for (index, item) in view.items.iter().enumerate() {
        match item {
            Item::User {
                text, confirmed, ..
            } => rows.push((
                index,
                Row::User {
                    text: text.clone(),
                    pending: !confirmed,
                    context: Vec::new(),
                    attached: Vec::new(),
                },
            )),
            Item::Attached { attachments, .. } => {
                if let Some((_, Row::User { attached, .. })) = rows
                    .iter_mut()
                    .rev()
                    .find(|(_, row)| matches!(row, Row::User { .. }))
                {
                    *attached = attachments
                        .iter()
                        .map(|sent| {
                            let incomplete = incomplete(sent.source, &sent.label);
                            let name = sent.source.name();
                            let source = match (incomplete, sent.cut) {
                                (true, true) => format!("{name} (may be incomplete, cut)"),
                                (true, false) => format!("{name} (may be incomplete)"),
                                (false, true) => format!("{name} (cut)"),
                                (false, false) => name.to_owned(),
                            };
                            // A label that only repeats the source is not said twice.
                            let label = if incomplete || sent.label == name {
                                String::new()
                            } else {
                                sent.label.clone()
                            };
                            (source, label)
                        })
                        .collect();
                }
            }
            Item::Context { context, .. } => {
                if let Some((
                    _,
                    Row::User {
                        context: chips_of, ..
                    },
                )) = rows
                    .iter_mut()
                    .rev()
                    .find(|(_, row)| matches!(row, Row::User { .. }))
                {
                    *chips_of = chips(context);
                }
            }
            Item::Reply { .. } | Item::Command { .. } => {
                rows.push((index, Row::Answer(item.clone())));
            }
            Item::Task { proposal, .. } => rows.push((index, Row::Task(proposal.clone()))),
            Item::Run { card, shown } => {
                rows.push((index, Row::Run(Box::new(RunView::of(view, card, shown)))));
            }
            Item::Thinking { .. } | Item::Tool { .. } => {
                if !matches!(rows.last(), Some((_, Row::Activity(_)))) {
                    rows.push((index, Row::Activity(Activity::default())));
                }
                if let (
                    Some((_, Row::Activity(activity))),
                    Item::Tool {
                        name,
                        ended,
                        duration_ms,
                        ..
                    },
                ) = (rows.last_mut(), item)
                {
                    activity.steps.push(Step {
                        name: name.clone(),
                        label: known_tool(name).map_or_else(|| name.clone(), |t| t.1.to_owned()),
                        state: match ended.as_deref() {
                            None => StepState::Running,
                            // Restored from History without its outcome: shown as done, untimed.
                            Some("complete" | worker::RESTORED) => StepState::Done,
                            Some("skipped" | "aborted") => StepState::Skipped,
                            Some(_) => StepState::Failed,
                        },
                        duration_ms: *duration_ms,
                    });
                }
            }
            Item::Ended {
                outcome,
                error,
                tokens,
                ..
            } => {
                if let Some(tokens) = tokens {
                    let turn = rows
                        .iter()
                        .rposition(|(_, row)| matches!(row, Row::User { .. }))
                        .map_or(0, |at| at + 1);
                    let last = rows[turn..]
                        .iter_mut()
                        .rev()
                        .find_map(|(_, row)| match row {
                            Row::Activity(activity) => Some(activity),
                            _ => None,
                        });
                    match last {
                        Some(activity) => activity.tokens = Some(*tokens),
                        None => rows.push((
                            index,
                            Row::Activity(Activity {
                                tokens: Some(*tokens),
                                ..Activity::default()
                            }),
                        )),
                    }
                }
                match outcome.as_str() {
                    "completed" => {}
                    "interrupted" => rows.push((
                        index,
                        Row::Notice {
                            text: "Stopped.".into(),
                            detail: None,
                            problem: false,
                        },
                    )),
                    outcome => rows.push((
                        index,
                        Row::Notice {
                            text: ended_text(outcome),
                            detail: error.clone(),
                            problem: true,
                        },
                    )),
                }
            }
            Item::Notice(text) => rows.push((
                index,
                Row::Notice {
                    text: text.clone(),
                    detail: None,
                    problem: true,
                },
            )),
        }
    }
    if view.running {
        match rows.last_mut() {
            Some((_, Row::Activity(activity))) => {
                let running = activity
                    .steps
                    .iter()
                    .rev()
                    .find(|step| step.state == StepState::Running);
                activity.live = Some(match running {
                    Some(step) => known_tool(&step.name).map_or("Working…", |t| t.2),
                    None => "Thinking…",
                });
            }
            // The reply streaming in shows the progress itself.
            Some((_, Row::Answer(Item::Reply { done: false, .. }))) => {}
            // So does a command that waits for the person or the server.
            Some((_, Row::Run(run))) if run.live() => {}
            _ => rows.push((
                view.items.len(),
                Row::Activity(Activity {
                    live: Some("Thinking…"),
                    ..Activity::default()
                }),
            )),
        }
    }
    rows
}

/// A step's line in an opened activity.
fn step_text(step: &Step, place: Place) -> String {
    let label = match step.label.as_str() {
        "Server context" if place != Place::Server => "Context",
        label => label,
    };
    let label = i18n::translate(label);
    match (step.state, step.duration_ms) {
        (StepState::Running, _) => format!("{label} · {}", i18n::translate("running")),
        (StepState::Failed, _) => format!("{label} · {}", i18n::translate("failed")),
        (StepState::Skipped, _) => format!("{label} · {}", i18n::translate("skipped")),
        (StepState::Done, Some(ms)) if ms >= 1000 => {
            format!("{label} · {:.1} s", ms as f64 / 1000.0)
        }
        (StepState::Done, Some(ms)) => format!("{label} · {ms} ms"),
        (StepState::Done, None) => label,
    }
}

/// The turn's token use, in an opened activity.
fn tokens_text(tokens: (u64, u64)) -> String {
    format!(
        "{} {} · {} {}",
        i18n::translate("Tokens in"),
        tokens.0,
        i18n::translate("out"),
        tokens.1
    )
}

/// A part of a reply: prose as rendered HTML, or a top-level code block's text.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Prose(String),
    Code(String),
}

/// A reply split at its top-level code blocks, which are shown as text with Copy. Prose is
/// rendered in the same single parser pass with links/images stripped and raw HTML escaped: a
/// reply cannot load or open anything. A code block inside a list or quote stays in its prose.
fn parts(text: &str) -> Vec<Part> {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd, html};
    const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
    let flush_prose = |source: &str, events: &mut Vec<Event<'_>>| {
        if source.trim().is_empty() {
            events.clear();
            return None;
        }
        let mut rendered = String::new();
        html::push_html(&mut rendered, events.drain(..));
        if rendered.len() <= MAX_HTML_BYTES {
            return Some(Part::Prose(rendered));
        }
        // Too large to render: shown as text.
        let mut escaped = String::new();
        html::push_html(&mut escaped, std::iter::once(Event::Text(source.into())));
        Some(Part::Prose(escaped))
    };
    let mut parts = Vec::new();
    let (mut from, mut depth) = (0, 0usize);
    let mut code: Option<String> = None;
    let mut prose_events: Vec<Event<'_>> = Vec::new();
    let options = crate::editor::code_editor::MARKDOWN_OPTIONS;
    for (event, range) in Parser::new_ext(text, options).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_)) if depth == 0 => {
                parts.extend(flush_prose(&text[from..range.start], &mut prose_events));
                code = Some(String::new());
            }
            Event::End(TagEnd::CodeBlock) if code.is_some() => {
                parts.extend(code.take().map(Part::Code));
                from = range.end;
            }
            Event::Text(chunk) if code.is_some() => {
                if let Some(code) = &mut code {
                    code.push_str(&chunk);
                }
            }
            _ if code.is_some() => {}
            event => {
                match &event {
                    Event::Start(_) => depth += 1,
                    Event::End(_) => depth = depth.saturating_sub(1),
                    _ => {}
                }
                match event {
                    Event::Html(raw) | Event::InlineHtml(raw) => {
                        prose_events.push(Event::Text(raw));
                    }
                    Event::Start(Tag::Link { .. } | Tag::Image { .. })
                    | Event::End(TagEnd::Link | TagEnd::Image) => {}
                    other => prose_events.push(other),
                }
            }
        }
    }
    if from < text.len() {
        parts.extend(flush_prose(&text[from..], &mut prose_events));
    }
    parts
}

/// On every card for something that was read.
const NOT_SENT: &str = "Read and redacted by Arcnix. Nothing has been sent to the provider yet.";

/// Under every suggested command.
const SUGGESTION_NOTE: &str = "Not run, and not waiting for approval.";

/// A reply's parts; a command draft is one code block, shown after its reason. Nothing runs it:
/// the person copies it.
fn reply_parts(item: &Item) -> Vec<(usize, Part)> {
    match item {
        Item::Reply { text, .. } => parts(text).into_iter().enumerate().collect(),
        Item::Command { command, .. } => vec![(0, Part::Code(command.clone()))],
        _ => Vec::new(),
    }
}

/// The answers a question card sends: the chosen option of its first question, or the typed text.
fn answers(question: &Question, label: Option<&str>, typed: &str) -> Value {
    let count = question.questions.as_array().map_or(1, Vec::len).max(1);
    let mut answers = vec![serde_json::json!({}); count];
    answers[0] = match label {
        Some(label) => serde_json::json!({"selected_labels": [label]}),
        None => serde_json::json!({"free_text": typed}),
    };
    Value::Array(answers)
}

impl Ui {
    pub(crate) fn toggle_copilot(&self) {
        let open = self.state.revise(|s| {
            let panel = panel_mut(s);
            panel.open = !panel.open;
            panel.open
        });
        if open && COPILOT_PREVIEW {
            self.start_copilot();
            self.resume_copilot();
        }
    }

    /// Opening the panel resumes the server's most recent conversation it can continue (design:
    /// Conversations, Default), once the runtime runs.
    pub(crate) fn resume_copilot(&self) {
        if let Some(command) = self.state.revise(resume_command) {
            self.copilot_command(command);
        }
        for command in self.state.revise(attach_commands) {
            self.copilot_command(command);
        }
    }

    /// Ask Copilot on a Files entry: the file is read once its path, as asked for and as the
    /// server resolves it, passes the copilot's read policy. A never-sent path is not read: its
    /// chip says it is skipped.
    pub(crate) fn ask_copilot_file(&self, path: &str) {
        self.ask_copilot_path(Source::File, path, None);
    }

    /// Ask Copilot on the editor's file: its whole text, saved or not, once its path passes the
    /// same policy as a Files entry's.
    pub(crate) fn ask_copilot_editor(&self, path: &str, draft: String) {
        self.ask_copilot_path(Source::Editor, path, Some(draft));
    }

    fn ask_copilot_path(&self, source: Source, path: &str, draft: Option<String>) {
        if !COPILOT_PREVIEW {
            return;
        }
        let guard = self.copilot_guard();
        let excluded = match &guard {
            Some(guard) => guard.never_read(path),
            None => arcnix_core::automation::copilot::server_tools::excluded(path),
        };
        if excluded {
            self.ask_copilot(
                source,
                path,
                Err(arcnix_core::automation::copilot::host::NEVER_SENT.into()),
            );
            return;
        }
        let bound = self.state.with(Bound::now);
        let serial = self.send(crate::worker::Action::CopilotFile {
            path: path.to_owned(),
            read: draft.is_none(),
            guard,
        });
        self.state.revise(|s| {
            panel_mut(s).reading.push(Reading {
                serial,
                source,
                path: path.to_owned(),
                draft,
                bound,
            })
        });
    }

    /// The server's answer to an Ask Copilot file check or read (see [`file_answer`]).
    pub(crate) fn copilot_file_read(
        &self,
        serial: u64,
        result: Result<Result<Vec<u8>, Unsent>, String>,
    ) {
        if let Some(asked) = self.state.revise(|s| file_answer(s, serial, result)) {
            self.ask(asked);
        }
    }

    /// Ask Copilot (design: Entry points): opens the selected server's panel with what the person
    /// chose as an attachment chip, once the copilot has redacted it. Nothing is sent until they
    /// send a message.
    pub(crate) fn ask_copilot(&self, source: Source, label: &str, content: Result<String, String>) {
        if !COPILOT_PREVIEW {
            return;
        }
        let bound = self.state.with(Bound::now);
        self.ask(Asked {
            source,
            label: label.to_owned(),
            content,
            bound,
        });
    }

    /// Adds what Ask Copilot chose, for the destination it was chosen for, and opens the panel.
    fn ask(&self, asked: Asked) {
        let opened = self.state.revise(|s| {
            let panel = panel_mut(s);
            panel.waiting.push(asked);
            panel.history = None;
            panel.listing = false;
            panel.error.clear();
            !std::mem::replace(&mut panel.open, true)
        });
        if opened {
            self.start_copilot();
        }
        self.resume_copilot();
    }

    /// Opens History, or closes it.
    fn copilot_history(&self) {
        let server = self.state.revise(|s| {
            let server = s.selected.clone()?;
            let panel = panel_mut(s);
            panel.log = false;
            panel.listing = panel.history.take().is_none();
            panel.listing.then_some(server)
        });
        if let Some(server) = server {
            self.copilot_command(Command::History { server });
        }
    }

    /// Shows a conversation chosen in History.
    fn copilot_open(&self, session: String) {
        let Some(server) = self.state.revise(|s| {
            let server = s.selected.clone()?;
            panel_mut(s).select();
            Some(server)
        }) else {
            return;
        };
        self.copilot_command(Command::Open {
            server,
            session: Some(session),
        });
    }

    /// Continue with this provider: the conversation shown, bound to another provider, is bound
    /// to the one the panel names now.
    fn copilot_continue(&self) {
        let command = self.state.with(|s| {
            let server = s.selected.clone()?;
            let session = panel(s).conversation.clone()?;
            let expected = s.copilot.destination.as_ref()?.expected(&server);
            Some(Command::Continue {
                server,
                session,
                expected,
            })
        });
        if let Some(command) = command {
            self.copilot_command(command);
        }
    }

    /// Starts renaming the conversation shown, with its title.
    fn copilot_rename(&self) {
        self.state.revise(|s| {
            let title = view(s).map(|v| v.title.clone()).unwrap_or_default();
            let panel = panel_mut(s);
            if panel.conversation.is_some() {
                panel.renaming = Some(title);
            }
        });
    }

    /// Saves the title typed, or with `false` drops it.
    fn copilot_rename_done(&self, save: bool) {
        let command = self.state.revise(|s| {
            let server = s.selected.clone();
            let panel = panel_mut(s);
            let title = panel.renaming.take()?;
            if !save || title.trim().is_empty() {
                return None;
            }
            Some(Command::Rename {
                server: server?,
                session: panel.conversation.clone()?,
                title,
            })
        });
        if let Some(command) = command {
            self.copilot_command(command);
        }
    }

    pub(super) fn copilot_command(&self, command: Command) -> bool {
        let (sender, revision) = self
            .state
            .with(|s| (s.copilot.commands.clone(), panel(s).revision));
        let sent = sender.is_some_and(|sender| {
            sender
                .send(copilot_thread::Input::Command(command, revision))
                .is_ok()
        });
        if !sent {
            self.state.revise(|s| {
                panel_mut(s).selecting = false;
                panel_mut(s).error = "The copilot is not running.".into();
            });
        }
        sent
    }

    fn copilot_send(&self) {
        let command = self.state.with(|s| {
            let status = current_status(s);
            let panel = panel(s);
            if !can_send(&status, view(s), &panel.composer) {
                return None;
            }
            send_command(s)
        });
        if let Some(command) = command
            && self.copilot_command(command)
        {
            self.state.revise(|s| {
                let panel = panel_mut(s);
                panel.selecting = panel.conversation.is_none();
                panel.composer.clear();
                panel.error.clear();
                panel.attachments.clear();
                panel.previewing = None;
            });
        }
    }

    fn copilot_stop(&self) {
        let session = self.state.with(|s| panel(s).conversation.clone());
        if let Some(session) = session {
            self.copilot_command(Command::Stop { session });
        }
    }

    fn copilot_decide(&self, call_id: String, allow: bool) {
        self.copilot_command(Command::Decide { call_id, allow });
    }

    fn copilot_rerun(&self, approval_id: String, allow: bool) {
        self.copilot_command(Command::Rerun { approval_id, allow });
    }

    fn copilot_answer(&self, question_id: &str, label: Option<String>) {
        let command = self.state.with(|s| {
            let server = s.selected.clone()?;
            let session = panel(s).conversation.clone()?;
            let question = view(s)?
                .questions
                .iter()
                .find(|q| q.question_id == question_id)?;
            let typed = panel(s)
                .answers
                .get(question_id)
                .cloned()
                .unwrap_or_default();
            if label.is_none() && typed.trim().is_empty() {
                return None;
            }
            Some(Command::Answer {
                server,
                session,
                question_id: question_id.to_owned(),
                answers: answers(question, label.as_deref(), &typed),
            })
        });
        if let Some(command) = command {
            self.copilot_command(command);
        }
    }

    fn copilot_new_conversation(&self) {
        self.state.revise(Self::copilot_new_conversation_in);
    }

    fn copilot_new_conversation_in(s: &mut State) {
        panel_mut(s).new_conversation();
    }
}

fn text_widget(content: String) -> impl Widget {
    text().class("subtle").content(content)
}

fn part_content(part: Cage<(usize, Part)>) -> Bond<String> {
    part.map(|(_, p)| match p {
        Part::Code(s) | Part::Prose(s) => s.clone(),
    })
}

/// Prose is injected by `copilot-panel.js` from its hidden source; a code block is text with
/// Copy, which the script also handles.
fn part_widget(part: Cage<(usize, Part)>) -> impl Widget {
    // The key fixes the kind. The value keeps changing as the reply streams.
    let is_code = part.with(|(_, p)| matches!(p, Part::Code(_)));
    let content = part_content(part);
    col().fill((
        (!is_code).then(|| {
            col().class("copilot-markdown-host").fill((
                text()
                    .class("copilot-markdown-source hidden")
                    .content(content),
                col().class("markdown-preview copilot-markdown"),
            ))
        }),
        is_code.then(|| {
            col().class("copilot-code").fill((
                sapid::button()
                    .class("button copilot-copy")
                    .label(i18n::bind("Copy"))
                    .on_press(|| {}),
                text()
                    .class("copilot-code-text")
                    .selectable(true)
                    .content(content),
            ))
        }),
    ))
}

/// The panel's width in pixels: the default, and the bounds of its splitter.
pub(crate) const WIDTH_DEFAULT: u16 = 380;
pub(crate) const WIDTH_MIN: u16 = 300;
pub(crate) const WIDTH_MAX: u16 = 720;

/// The selected server's panel width.
pub(crate) fn panel_width(s: &State) -> u16 {
    s.selected
        .as_ref()
        .and_then(|server| s.config.settings.copilot_panel_widths.get(server))
        .copied()
        .unwrap_or(WIDTH_DEFAULT)
        .clamp(WIDTH_MIN, WIDTH_MAX)
}

/// Saves a width the splitter set, for the selected server.
fn save_width(ui: &Ui, width: u16) {
    let Some(server) = ui.state.with(|s| s.selected.clone()) else {
        return;
    };
    if (WIDTH_MIN..=WIDTH_MAX).contains(&width) && ui.state.with(panel_width) != width {
        ui.update_preferences(|prefs| {
            prefs.copilot_panel_widths.insert(server, width);
        });
    }
}

/// The splitter on the panel's left edge; `copilot-panel.js` drags it and commits the width
/// through the hidden input.
fn splitter(ui: Ui) -> impl Widget {
    fragment((
        crate::view()
            .class("copilot-splitter")
            .role(Role::Group)
            .focus(FocusMode::TabStop)
            .name(i18n::bind("Resize copilot panel")),
        input()
            .class("copilot-width-input hidden")
            .on(value_changed, move |event| {
                if let Event::ValueChanged { value, .. } = event
                    && let Ok(width) = value.parse::<u16>()
                {
                    save_width(&ui, width);
                }
            }),
    ))
}

/// The Copilot button for the server tab bar.
pub(crate) fn toggle(ui: Ui) -> impl Widget {
    let state = ui.state;
    sapid::button()
        .class("workbench-tab-select copilot-toggle")
        .name(i18n::bind("Copilot"))
        .pressed(state.map(|s| panel(s).open))
        .fill((
            icons::glyph(Icon::Assistant),
            // Hidden in a narrow header; the button keeps its accessible name.
            text()
                .class("copilot-toggle-label")
                .content(i18n::bind("Copilot")),
        ))
        .on_press(move || ui.toggle_copilot())
}

fn card_widget(ui: Ui, card: CardView) -> impl Widget {
    let state = ui.state;
    let (allow, decline) = (ui.clone(), ui);
    let (allow_id, decline_id) = (card.call_id.clone(), card.call_id.clone());
    let problem = {
        let card = card.clone();
        move |s: &State| {
            let account = copilot_local::selected(s)
                .map(|target| target.account)
                .unwrap_or_default();
            allow_problem(
                &card,
                &Destination {
                    server: s.selected.as_deref().unwrap_or_default(),
                    account: &account,
                    recipient: &s.copilot.recipient,
                },
                Instant::now(),
            )
        }
    };
    let problem_text = problem.clone();
    let problem_enabled = problem.clone();
    col()
        .class("copilot-card")
        .name(i18n::bind("Send this to the AI provider?"))
        .fill((
            text()
                .class("copilot-card-title")
                .content(i18n::bind("Send this to the AI provider?")),
            text().class("subtle").content(i18n::bind(NOT_SENT)),
            text().class("copilot-card-meta").content(state.map({
                let card = card.clone();
                move |s| {
                    let tool = known_tool(&card.tool).map_or(card.tool.as_str(), |t| t.1);
                    let server = copilot_local::name(s, &card.server);
                    format!(
                        "{} · {}@{} · {}",
                        i18n::translate(tool),
                        card.account,
                        server,
                        card.args
                    )
                }
            })),
            text()
                .class("copilot-card-content")
                .selectable(true)
                .content(card.content.to_string()),
            text().class("subtle").content(format!(
                "{} {} · {} {}{}",
                card.size(),
                i18n::translate("bytes"),
                card.redactions,
                i18n::translate("redactions"),
                if card.truncated() {
                    format!(" · {}", i18n::translate(PARTIAL))
                } else {
                    String::new()
                }
            )),
            text().class("subtle").content(
                state.map(|s| format!("{} {}", i18n::translate("Goes to"), recipient_label(s))),
            ),
            text().class("subtle").content(i18n::bind(RUNTIME_MASKING)),
            when(card.warning.is_some(), move || {
                text()
                    .class("copilot-card-warning")
                    .content(i18n::bind(card.warning.unwrap_or_default()))
            }),
            when(state.map(move |s| problem(s).is_some()), move || {
                let problem_text = problem_text.clone();
                text().class("copilot-card-warning").content(i18n::bind(
                    state.map(move |s| problem_text(s).unwrap_or_default().to_owned()),
                ))
            }),
            row().class("copilot-card-actions").fill((
                sapid::button()
                    .class("button primary")
                    .label(i18n::bind("Allow"))
                    .enabled(state.map(move |s| problem_enabled(s).is_none()))
                    .on_press(move || allow.copilot_decide(allow_id.clone(), true)),
                sapid::button()
                    .class("button")
                    .label(i18n::bind("Decline"))
                    .on_press(move || decline.copilot_decide(decline_id.clone(), false)),
            )),
        ))
}

/// "Run again?": the read whose outcome is unknown, and what allowing it does.
fn rerun_widget(ui: Ui, rerun: RerunView) -> impl Widget {
    let (run, decline) = (ui.clone(), ui);
    let (run_id, decline_id) = (rerun.approval_id.clone(), rerun.approval_id.clone());
    // Allowing a command or an edit here only lets the copilot ask for it: its own card decides.
    let again = match known_tool(&rerun.tool).map(|tool| tool.0) {
        Some(copilot_servers::RUN_TOOL) => {
            "Nothing runs yet. Arcnix shows you the command again, to run or decline."
        }
        Some(copilot_servers::EDIT_TOOL) => {
            "Nothing is changed yet. Arcnix shows you the change again, to save or decline."
        }
        _ => "The copilot reads it again. You see what it read before anything is sent.",
    };
    col()
        .class("copilot-card")
        .name(i18n::bind("Run again? The earlier outcome is unknown"))
        .fill((
            text()
                .class("copilot-card-title")
                .content(i18n::bind("Run again? The earlier outcome is unknown")),
            text()
                .class("subtle")
                .selectable(true)
                .content(format!("{} · {}", rerun.tool, rerun.args)),
            text().class("subtle").content(i18n::bind(again.to_owned())),
            row().class("copilot-card-actions").fill((
                sapid::button()
                    .class("button primary")
                    .label(i18n::bind("Run again"))
                    .on_press(move || run.copilot_rerun(run_id.clone(), true)),
                sapid::button()
                    .class("button")
                    .label(i18n::bind("Decline"))
                    .on_press(move || decline.copilot_rerun(decline_id.clone(), false)),
            )),
        ))
}

fn question_widget(ui: Ui, question: Question) -> impl Widget {
    let state = ui.state;
    let options: Vec<String> = question
        .questions
        .pointer("/0/options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|o| o.get("label").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let prompt = question
        .questions
        .pointer("/0/question")
        .and_then(Value::as_str)
        .map_or_else(|| question.body.clone(), str::to_owned);
    let id = question.question_id.clone();
    let (typing, submit) = (ui.clone(), ui.clone());
    let (typed_id, submit_id, value_id) = (id.clone(), id.clone(), id.clone());
    col()
        .class("copilot-card")
        .name(i18n::bind("Question"))
        .fill((
            text()
                .class("copilot-card-title")
                .content(question.title.clone()),
            text().content(prompt),
            row().class("copilot-card-actions").fill(
                each(state.map(move |_| options.clone()))
                    .key(|label| label.clone())
                    .children(move |item| {
                        let label = item.value.get();
                        let ui = ui.clone();
                        let id = id.clone();
                        sapid::button()
                            .class("button")
                            .label(label.clone())
                            .on_press(move || ui.copilot_answer(&id, Some(label.clone())))
                    }),
            ),
            row().class("copilot-card-actions").fill((
                sapid::text_field()
                    .name(i18n::bind("Your answer"))
                    .placeholder(i18n::bind("Your answer"))
                    .value(
                        state.map(move |s| {
                            panel(s).answers.get(&value_id).cloned().unwrap_or_default()
                        }),
                    )
                    .on_value_change(move |value| {
                        let id = typed_id.clone();
                        typing.state.revise(|s| {
                            panel_mut(s).answers.insert(id, value);
                        })
                    }),
                sapid::button()
                    .class("button")
                    .label(i18n::bind("Answer"))
                    .on_press(move || submit.copilot_answer(&submit_id, None)),
            )),
        ))
}

/// Opens or closes an activity row of the conversation shown.
fn toggle_activity(ui: &Ui, first: usize) {
    ui.state.revise(|s| {
        let panel = panel_mut(s);
        let key = (panel.conversation.clone(), first);
        if !panel.expanded.remove(&key) {
            panel.expanded.insert(key);
        }
    });
}

/// The activity in `row`, which stays an activity: rows are rebuilt when their kind changes.
fn activity_of(row: &(usize, Row)) -> Activity {
    match &row.1 {
        Row::Activity(activity) => activity.clone(),
        _ => Activity::default(),
    }
}

fn activity_class(activity: &Activity) -> String {
    if activity.live.is_some() {
        "copilot-activity-summary live"
    } else if activity.failed() {
        "copilot-activity-summary failed"
    } else {
        "copilot-activity-summary"
    }
    .to_owned()
}

/// One line for the copilot's work, which opens to its steps and the turn's token use.
fn activity_widget(ui: Ui, row: Cage<(usize, Row)>) -> impl Widget {
    let state = ui.state;
    let first = row.get().0;
    let open = state.map(move |s| {
        let panel = panel(s);
        panel
            .expanded
            .contains(&(panel.conversation.clone(), first))
    });
    let summary = move |row: &(usize, Row)| {
        let place = state.with(copilot_local::place);
        place.says(&activity_of(row).summary())
    };
    col().class("copilot-activity").fill((
        sapid::button()
            .class(row.map(|row| activity_class(&activity_of(row))))
            .pressed(open)
            .name(i18n::bind(row.map(summary)))
            .fill((
                text().class("copilot-activity-mark"),
                text()
                    .class("copilot-activity-text")
                    .content(i18n::bind(row.map(summary))),
                text().class("copilot-activity-chevron"),
            ))
            .on_press(move || toggle_activity(&ui, first)),
        when(open, move || {
            col().class("copilot-activity-details").fill((
                each(row.map(|row| {
                    activity_of(row)
                        .steps
                        .into_iter()
                        .enumerate()
                        .collect::<Vec<_>>()
                }))
                .key(|(index, _)| *index)
                .children(move |step| {
                    let step = step.value;
                    text()
                        .class(step.map(|(_, step)| {
                            if step.state == StepState::Failed {
                                "copilot-step failed"
                            } else {
                                "copilot-step"
                            }
                            .to_owned()
                        }))
                        .content(step.map(move |(_, step)| {
                            step_text(step, state.with(copilot_local::place))
                        }))
                }),
                when(
                    row.map(|row| activity_of(row).tokens.is_some()),
                    move || {
                        text().class("copilot-step").content(row.map(|row| {
                            activity_of(row).tokens.map(tokens_text).unwrap_or_default()
                        }))
                    },
                ),
            ))
        }),
    ))
}

/// A row of the conversation. Rows are kept while their content changes (a reply streams in, an
/// activity gains steps), so everything shown is bound to the row's value.
fn row_widget(ui: Ui, row: Cage<(usize, Row)>) -> impl Widget {
    let state = ui.state;
    let kind = row.get().1.kind();
    let user = |row: &(usize, Row)| match &row.1 {
        Row::User { text, .. } => text.clone(),
        _ => String::new(),
    };
    let notice = |row: &(usize, Row)| match &row.1 {
        Row::Notice { text, .. } => text.clone(),
        _ => String::new(),
    };
    let detail = |row: &(usize, Row)| match &row.1 {
        Row::Notice { detail, .. } => detail.clone().unwrap_or_default(),
        _ => String::new(),
    };
    col().class("copilot-row").fill((
        (kind == 0).then(|| {
            col().class("copilot-sent").fill((
                text()
                    .class(row.map(|row| {
                        match row.1 {
                            Row::User { pending: true, .. } => "copilot-bubble pending",
                            _ => "copilot-bubble",
                        }
                        .to_owned()
                    }))
                    .selectable(true)
                    .content(row.map(user)),
                chip_row(row.map(|row| match &row.1 {
                    Row::User { attached, .. } => attached.clone(),
                    _ => Vec::new(),
                })),
                when(state.map(|s| panel(s).show_context), move || {
                    chip_row(row.map(|row| match &row.1 {
                        Row::User { context, .. } => context.clone(),
                        _ => Vec::new(),
                    }))
                }),
            ))
        }),
        (kind == 1).then(|| {
            let command = matches!(row.get().1, Row::Answer(Item::Command { .. }));
            let cached = std::cell::RefCell::new(None::<(Item, Vec<(usize, Part)>)>);
            col()
                .class(if command {
                    "copilot-answer copilot-command"
                } else {
                    "copilot-answer"
                })
                .fill((
                    command.then(|| {
                        text().class("copilot-command-reason").content(
                            row.map(|row| match &row.1 {
                                Row::Answer(Item::Command { reason, .. }) => {
                                    format!("{} {reason}", i18n::translate("Suggested command:"))
                                }
                                _ => String::new(),
                            })
                            .with_partial_eq(),
                        )
                    }),
                    each(
                        row.map(move |row| match &row.1 {
                            Row::Answer(item) => {
                                let mut cache = cached.borrow_mut();
                                if let Some((previous, parts)) = cache.as_ref()
                                    && previous == item
                                {
                                    return parts.clone();
                                }
                                let parts = reply_parts(item);
                                *cache = Some((item.clone(), parts.clone()));
                                parts
                            }
                            _ => Vec::new(),
                        })
                        .with_partial_eq(),
                    )
                    .key(|(index, part)| (*index, matches!(part, Part::Code(_))))
                    .children(|part| part_widget(part.value)),
                    // Whatever the reply says: a suggestion runs nothing and asks nothing.
                    command.then(|| text().class("subtle").content(i18n::bind(SUGGESTION_NOTE))),
                ))
        }),
        (kind == 2).then(|| activity_widget(ui.clone(), row)),
        // Keyed by the proposal itself: a row reused for another conversation never keeps the
        // card, or the actions, of another proposal.
        (kind == 4).then(|| {
            let ui = ui.clone();
            each(row.map(|row| match &row.1 {
                Row::Task(proposal) => vec![(**proposal).clone()],
                _ => Vec::new(),
            }))
            .key(crate::copilot_tasks::Key::of)
            .children(move |item| task_widget(ui.clone(), item.value.get()))
        }),
        (kind == 5).then(|| {
            let run = row.map(|row| match &row.1 {
                Row::Run(run) => vec![(**run).clone()],
                _ => Vec::new(),
            });
            super::copilot_runs::widget(ui.clone(), run)
        }),
        (kind == 3).then(|| {
            col()
                .class(row.map(|row| {
                    match row.1 {
                        Row::Notice { problem: true, .. } => "copilot-notice problem",
                        _ => "copilot-notice",
                    }
                    .to_owned()
                }))
                .fill((
                    text().content(i18n::bind(row.map(notice))),
                    when(row.map(move |row| !detail(row).is_empty()), move || {
                        text()
                            .class("copilot-notice-detail")
                            .selectable(true)
                            .content(row.map(detail))
                    }),
                ))
        }),
    ))
}

/// A task proposal's card (M2a): what it is for, where it would run, the start of its script, and
/// where it is in its life (Not run, Under review, Checked, Submitted, Dismissed, Expired). Review
/// task… opens the task dialog after checking the proposal still holds; Dismiss hides its actions;
/// View task opens the record of the task made from it, which alone says how it went. None of
/// this tells the model anything.
fn task_widget(
    ui: Ui,
    proposal: arcnix_core::automation::copilot::executor::TaskProposal,
) -> impl Widget {
    use crate::copilot_tasks::{Key, Shown, shown};
    let state = ui.state;
    let key = Key::of(&proposal);
    let stage = {
        let key = key.clone();
        move |s: &State| shown(s, &key)
    };
    let (preview, more) = crate::copilot_tasks::preview(&proposal.script);
    let server = proposal.identity.server.clone();
    let administrator = proposal.administrator;
    let (review, dismiss, view) = (ui.clone(), ui.clone(), ui);
    let has_task = {
        let key = key.clone();
        move |s: &State| crate::copilot_tasks::task_of(s, &key).is_some()
    };
    let problem = {
        let key = key.clone();
        move |s: &State| {
            s.copilot
                .proposals
                .get(&key)
                .and_then(|tracked| tracked.problem)
                .filter(|_| shown(s, &key) == Shown::NotRun)
        }
    };
    col()
        .class(state.map({
            let stage = stage.clone();
            move |s| {
                match stage(s) {
                    Shown::Dismissed => "copilot-task dismissed",
                    Shown::Expired(_) => "copilot-task expired",
                    Shown::Submitted => "copilot-task submitted",
                    _ => "copilot-task",
                }
                .to_owned()
            }
        }))
        .name(i18n::bind("Task proposal"))
        .fill((
            row().class("copilot-task-head").fill((
                text()
                    .class("copilot-task-title")
                    .selectable(true)
                    .content(proposal.name.clone()),
                text().class("copilot-task-badge").content(i18n::bind(state.map({
                    let stage = stage.clone();
                    move |s| {
                        match stage(s) {
                            Shown::NotRun => "Not run",
                            Shown::UnderReview => "Under review",
                            Shown::Checked => "Checked",
                            Shown::Submitted => "Submitted",
                            Shown::Dismissed => "Dismissed",
                            Shown::Expired(_) => "Expired",
                        }
                        .to_owned()
                    }
                }))),
            )),
            when(
                state.map({
                    let stage = stage.clone();
                    move |s| stage(s) != Shown::Dismissed
                }),
                move || {
                    let server = server.clone();
                    col().class("copilot-task-body").fill((
                        text()
                            .class("copilot-task-purpose")
                            .selectable(true)
                            .content(proposal.purpose.clone()),
                        text().class("copilot-task-meta").content(state.map(move |s| {
                            let name = s
                                .config
                                .servers
                                .iter()
                                .find(|p| p.id == server)
                                .map_or(server.as_str(), |p| p.name.as_str());
                            let mut meta = i18n::translate(&format!("Target server: {name}"));
                            if administrator {
                                meta.push_str(" · ");
                                meta.push_str(&i18n::translate("As administrator"));
                            }
                            meta
                        })),
                        text()
                            .class("script-code copilot-task-script")
                            .selectable(true)
                            .content(preview.clone()),
                        (more > 0).then(|| {
                            text()
                                .class("subtle")
                                .content(i18n::translate(&if more == 1 {
                                    "1 more line".to_owned()
                                } else {
                                    format!("{more} more lines")
                                }))
                        }),
                    ))
                },
            ),
            text()
                .class(state.map({
                    let stage = stage.clone();
                    move |s| {
                        if matches!(stage(s), Shown::Expired(_)) {
                            "copilot-card-warning"
                        } else {
                            "subtle"
                        }
                        .to_owned()
                    }
                }))
                .content(i18n::bind(state.map({
                    let stage = stage.clone();
                    move |s| {
                        match stage(s) {
                            Shown::NotRun => {
                                "Nothing runs until you review it and start it yourself."
                            }
                            Shown::UnderReview => "Open in the task dialog. Nothing has run.",
                            Shown::Checked => {
                                "Its target was checked. Nothing runs until you start the task."
                            }
                            Shown::Submitted => {
                                "You started this task. Its task record shows whether it ran and how it ended."
                            }
                            Shown::Dismissed => "Dismissed. Nothing ran.",
                            Shown::Expired(why) => why,
                        }
                        .to_owned()
                    }
                }))),
            when(
                state.map({
                    let problem = problem.clone();
                    move |s| problem(s).is_some()
                }),
                move || {
                    let problem = problem.clone();
                    text()
                        .class("copilot-card-warning")
                        .content(i18n::bind(state.map(move |s| {
                            problem(s).unwrap_or_default().to_owned()
                        })))
                },
            ),
            when(
                state.map({
                    let stage = stage.clone();
                    move |s| stage(s) == Shown::NotRun
                }),
                {
                    let key = key.clone();
                    move || {
                        let (review, dismiss) = (review.clone(), dismiss.clone());
                        let (reviewed, dismissed) = (key.clone(), key.clone());
                        row().class("copilot-card-actions").fill((
                            sapid::button()
                                .class("button primary")
                                .label(i18n::bind("Review task…"))
                                .on_press(move || review.copilot_review_task(&reviewed)),
                            sapid::button()
                                .class("button")
                                .label(i18n::bind("Dismiss"))
                                .on_press(move || dismiss.copilot_dismiss_task(&dismissed)),
                        ))
                    }
                },
            ),
            when(
                state.map(move |s| {
                    matches!(stage(s), Shown::Checked | Shown::Submitted) && has_task(s)
                }),
                move || {
                    let view = view.clone();
                    let key = key.clone();
                    row().class("copilot-card-actions").fill(
                        sapid::button()
                            .class("button")
                            .label(i18n::bind("View task"))
                            .on_press(move || view.copilot_view_task(&key)),
                    )
                },
            ),
        ))
}

/// The conversation's title, with Rename; while renaming, the title being typed.
fn title_row(ui: Ui) -> impl Widget {
    let state = ui.state;
    let (start, save, done, typing) = (ui.clone(), ui.clone(), ui.clone(), ui.clone());
    let cancel = ui.clone();
    fragment((
        when(
            state.map(|s| panel(s).conversation.is_some() && panel(s).renaming.is_none()),
            move || {
                let start = start.clone();
                row().class("copilot-title-row").fill((
                    text()
                        .class("copilot-conversation-title")
                        .content(state.map(|s| {
                            title_text(&view(s).map(|v| v.title.clone()).unwrap_or_default())
                        })),
                    icon_action("Rename conversation", Icon::Edit)
                        .class("icon-button")
                        .on_press(move || start.copilot_rename()),
                ))
            },
        ),
        when(state.map(|s| panel(s).renaming.is_some()), move || {
            let (save, done, typing, cancel) =
                (save.clone(), done.clone(), typing.clone(), cancel.clone());
            row().class("copilot-title-row").fill((
                sapid::text_field()
                    .class("copilot-title-input")
                    .name(i18n::bind("Conversation title"))
                    .value(state.map(|s| panel(s).renaming.clone().unwrap_or_default()))
                    .on_value_change(move |value| {
                        typing.state.revise(|s| panel_mut(s).renaming = Some(value))
                    })
                    .on(
                        glory::render::EventKind::Keyboard,
                        move |event| match event {
                            Event::Keyboard {
                                command: glory::render::KeyboardCommand::Submit,
                                ..
                            } => done.copilot_rename_done(true),
                            Event::Keyboard {
                                command: glory::render::KeyboardCommand::Dismiss,
                                ..
                            } => done.copilot_rename_done(false),
                            _ => {}
                        },
                    ),
                sapid::button()
                    .class("button compact primary")
                    .label(i18n::bind("Save"))
                    .on_press(move || save.copilot_rename_done(true)),
                sapid::button()
                    .class("button compact")
                    .label(i18n::bind("Cancel"))
                    .on_press(move || cancel.copilot_rename_done(false)),
            ))
        }),
    ))
}

/// History: the server's conversations, most recently used first. Those of an earlier identity
/// or another provider open read-only.
fn history_widget(ui: Ui) -> impl Widget {
    let state = ui.state;
    let close = ui.clone();
    col().class("copilot-history").fill((
        row().class("copilot-history-header").fill((
            text()
                .class("copilot-history-heading")
                .content(i18n::bind("History")),
            icon_action("Close History", Icon::Close)
                .class("icon-button")
                .on_press(move || close.copilot_history()),
        )),
        when(
            state.map(|s| panel(s).history.as_ref().is_some_and(Vec::is_empty)),
            move || {
                text().class("subtle").content(
                    state.map(|s| copilot_local::said(s, "No conversations with this server yet.")),
                )
            },
        ),
        each(state.map(|s| panel(s).history.clone().unwrap_or_default()))
            .key(|listed| listed.session.clone())
            .children(move |item| {
                let listed = item.value.get();
                let open = ui.clone();
                let session = listed.session.clone();
                let current = state.map({
                    let session = session.clone();
                    move |s| panel(s).conversation.as_deref() == Some(session.as_str())
                });
                sapid::button()
                    .class("copilot-history-item")
                    .pressed(current)
                    .on_press(move || open.copilot_open(session.clone()))
                    .fill((
                        text()
                            .class("copilot-history-title")
                            .content(title_text(&listed.title)),
                        text()
                            .class("copilot-history-meta subtle")
                            .content(listed_meta(&listed)),
                        when(listed.read_only.is_some(), move || {
                            text()
                                .class("copilot-history-meta subtle")
                                .content(i18n::translate("Read-only"))
                        }),
                    ))
            }),
    ))
}

/// The panel, docked beside the server's workspace.
/// Downloads the runtime while it is not installed: its size and Download, then progress and
/// Cancel, then the error and Download again.
fn download_row(ui: Ui) -> impl Widget {
    let state = ui.state;
    let size = copilot_thread::runtime_download_size();
    let (start, cancel) = (ui.clone(), ui.clone());
    col().class("copilot-status copilot-download").fill((
        text()
            .class("subtle")
            .content(i18n::bind(state.map(move |s| match &s.copilot.download {
                RuntimeDownload::Idle => download_text(size),
                RuntimeDownload::Downloading { percent, .. } => {
                    format!("Downloading the copilot runtime… {percent}%")
                }
                RuntimeDownload::Failed(error) => error.clone(),
            }))),
        when(state.map(|s| s.copilot.download.downloading()), move || {
            let cancel = cancel.clone();
            sapid::button()
                .class("button compact")
                .label(i18n::bind("Cancel"))
                .on_press(move || cancel.cancel_copilot_download())
        }),
        when(
            state.map(move |s| size.is_some() && !s.copilot.download.downloading()),
            move || {
                let start = start.clone();
                sapid::button()
                    .class("button compact primary")
                    .label(i18n::bind(if size == Some(0) {
                        "Install"
                    } else {
                        "Download"
                    }))
                    .on_press(move || start.download_copilot_runtime())
            },
        ),
    ))
}

pub(crate) fn panel_widget(ui: Ui) -> impl Widget {
    let state = ui.state;
    let (new, close, compose, submit, dismiss) =
        (ui.clone(), ui.clone(), ui.clone(), ui.clone(), ui.clone());
    let (send, stop, cards, questions, drafts) =
        (ui.clone(), ui.clone(), ui.clone(), ui.clone(), ui.clone());
    let (returned, restart, sizing, reruns) = (ui.clone(), ui.clone(), ui.clone(), ui.clone());
    let download = ui.clone();
    let (conversation, history, titles) = (ui.clone(), ui.clone(), ui.clone());
    let log = ui.clone();
    col()
        .class("copilot-panel")
        .name(i18n::bind("Copilot"))
        .style(state.map(|s| {
            glory::style::Style::new().width(glory::style::Length::Px(f64::from(panel_width(s))))
        }))
        .fill((
            splitter(sizing),
            row().class("copilot-header").fill((
                icons::glyph(Icon::Assistant),
                text().class("copilot-title").content(i18n::bind("Copilot")),
                text().class("copilot-target").content(state.map(|s| {
                    s.selected
                        .as_deref()
                        .map(|server| copilot_local::name(s, server))
                        .unwrap_or_default()
                })),
                icon_action("History", Icon::History)
                    .class(state.map(|s| {
                        if panel(s).history.is_some() {
                            "icon-button copilot-history-toggle active"
                        } else {
                            "icon-button copilot-history-toggle"
                        }
                        .to_owned()
                    }))
                    .on_press(move || history.copilot_history()),
                when(
                    state.map(|s| super::copilot_log::available(copilot_local::place(s))),
                    move || {
                        let log = log.clone();
                        icon_action("Activity log", Icon::List)
                            .class(state.map(|s| {
                                if panel(s).log {
                                    "icon-button copilot-history-toggle active"
                                } else {
                                    "icon-button copilot-history-toggle"
                                }
                                .to_owned()
                            }))
                            .on_press(move || log.copilot_log())
                    },
                ),
                icon_action("New conversation", Icon::Plus)
                    .class("icon-button")
                    .on_press(move || new.copilot_new_conversation()),
                icon_action("Close Copilot", Icon::Close)
                    .class("icon-button")
                    .on_press(move || close.toggle_copilot()),
            )),
            col().class("copilot-meta").fill((
                row().class("copilot-meta-line").fill((
                    crate::view().class(state.map(|s| {
                        if current_status(s) == Status::Ready {
                            "copilot-dot ready"
                        } else {
                            "copilot-dot"
                        }
                        .to_owned()
                    })),
                    text()
                        .class("copilot-model")
                        .content(state.map(|s| model_text(&recipient_label(s)))),
                    sapid::button()
                        .class("copilot-activity-summary copilot-context-toggle")
                        .name(i18n::bind("Provider and message context"))
                        .pressed(state.map(|s| panel(s).show_context))
                        .fill((
                            text().content(i18n::bind("Context")),
                            text().class("copilot-activity-chevron"),
                        ))
                        .on_press(move || {
                            state.revise(|s| {
                                let panel = panel_mut(s);
                                panel.show_context = !panel.show_context;
                            });
                        }),
                )),
                when(state.map(|s| panel(s).show_context), move || {
                    col().class("copilot-context-details").fill((
                        text().content(i18n::bind(state.map(|s| {
                            match copilot_local::place(s) {
                                Place::Server => ASKS,
                                // Whatever servers may be asked for, nothing runs or changes there.
                                Place::Computer | Place::Wsl => LOCAL_ASKS,
                            }
                            .to_owned()
                        }))),
                        text()
                            .class("copilot-destination")
                            .selectable(true)
                            .content(state.map(|s| recipient_text(&recipient_label(s)))),
                    ))
                }),
            )),
            when(state.map(shows_conversation), move || {
                title_row(titles.clone())
            }),
            when(
                state.map(|s| current_status(s).message().is_some()),
                move || {
                    text().class("copilot-status subtle").content(i18n::bind(
                        state.map(|s| current_status(s).message().unwrap_or_default()),
                    ))
                },
            ),
            fragment((
                when(
                    state.map(|s| {
                        current_status(s) == Status::NotInstalled
                            && s.copilot.phase != Phase::Starting
                    }),
                    move || download_row(download.clone()),
                ),
                when(
                    state.map(|s| matches!(current_status(s), Status::Failed(_))),
                    move || {
                        let restart = restart.clone();
                        sapid::button()
                            .class("button")
                            .label(i18n::bind("Restart"))
                            .on_press(move || restart.restart_copilot())
                    },
                ),
            )),
            fragment((
                when(
                    state.map(|s| s.copilot.commands_error.is_some()),
                    move || {
                        text()
                            .class("copilot-status subtle")
                            .content(state.map(|s| {
                                format!(
                                    "{} {}",
                                    i18n::translate(NO_COMMANDS),
                                    s.copilot.commands_error.as_deref().unwrap_or_default()
                                )
                            }))
                    },
                ),
                when(
                    state.map(|s| view(s).and_then(|v| v.read_only).is_some()),
                    move || {
                        text()
                            .class("copilot-status subtle")
                            .content(i18n::bind(state.map(|s| {
                                view(s)
                                    .and_then(|v| v.read_only)
                                    .unwrap_or_default()
                                    .to_owned()
                            })))
                    },
                ),
                when(state.map(|s| continue_text(s).is_some()), {
                    let ui = conversation.clone();
                    move || {
                        let ui = ui.clone();
                        col().class("copilot-status copilot-continue").fill((
                            text().content(i18n::bind(
                                state.map(|s| continue_text(s).unwrap_or_default()),
                            )),
                            sapid::button()
                                .class("button compact primary")
                                .label(i18n::bind("Continue with this provider"))
                                .enabled(state.map(|s| current_status(s) == Status::Ready))
                                .on_press(move || ui.copilot_continue()),
                        ))
                    }
                }),
            )),
            fragment((
                when(state.map(|s| panel(s).history.is_some()), {
                    let ui = conversation.clone();
                    move || history_widget(ui.clone())
                }),
                when(state.map(|s| panel(s).log), {
                    let ui = conversation.clone();
                    move || super::copilot_log::log_widget(ui.clone())
                }),
            )),
            when(state.map(shows_conversation), move || {
                let conversation = conversation.clone();
                col().class("copilot-conversation").fill(
                    each(
                        state
                            .map(|s| view(s).map(rows).unwrap_or_default())
                            .with_partial_eq(),
                    )
                    .key(|(index, row)| (*index, row.kind()))
                    .children(move |row| row_widget(conversation.clone(), row.value)),
                )
            }),
            col().class("copilot-cards").fill((
                each(state.map(|s| view(s).map(|v| v.cards.clone()).unwrap_or_default()))
                    .key(|card| card.call_id.clone())
                    .children(move |item| card_widget(cards.clone(), item.value.get())),
                each(state.map(|s| view(s).map(|v| v.reruns.clone()).unwrap_or_default()))
                    .key(|rerun| rerun.approval_id.clone())
                    .children(move |item| rerun_widget(reruns.clone(), item.value.get())),
                each(state.map(|s| view(s).map(|v| v.questions.clone()).unwrap_or_default()))
                    .key(|question| question.question_id.clone())
                    .children(move |item| question_widget(questions.clone(), item.value.get())),
                each(state.map(|s| {
                    view(s)
                        .map(|v| v.drafts.iter().cloned().enumerate().collect::<Vec<_>>())
                        .unwrap_or_default()
                }))
                .key(|draft| draft.clone())
                .children(move |item| {
                    let (_, draft) = item.value.get();
                    let ui = drafts.clone();
                    row().class("copilot-draft").fill((
                        text().class("subtle").content(draft.clone()),
                        sapid::button()
                            .class("button")
                            .label(i18n::bind("Edit in composer"))
                            .on_press(move || {
                                ui.state.revise(|s| {
                                    copilot_thread::put_back(&mut panel_mut(s).composer, &draft)
                                });
                            }),
                    ))
                }),
                each(state.map(|s| {
                    panel(s)
                        .returned
                        .iter()
                        .cloned()
                        .enumerate()
                        .collect::<Vec<_>>()
                }))
                .key(|(index, text)| format!("{index}:{text}"))
                .children(move |item| {
                    let (index, text) = item.value.get();
                    let ui = returned.clone();
                    row().class("copilot-draft").fill((
                        text_widget(text.clone()),
                        sapid::button()
                            .class("button")
                            .label(i18n::bind("Edit in composer"))
                            .on_press(move || {
                                ui.state.revise(|s| {
                                    let panel = panel_mut(s);
                                    if index < panel.returned.len() {
                                        let text = panel.returned.remove(index);
                                        copilot_thread::put_back(&mut panel.composer, &text);
                                    }
                                });
                            }),
                    ))
                }),
            )),
            when(state.map(|s| !panel(s).error.is_empty()), move || {
                text()
                    .class("error")
                    .content(i18n::bind(state.map(|s| panel(s).error.clone())))
            }),
            col().class("copilot-compose").fill((
                attachment_chips(ui.clone()),
                when(state.map(|s| panel(s).show_context), move || {
                    chip_row(state.map(composer_chips))
                }),
                sapid::text_field()
                    .class("copilot-input")
                    .multiline(true)
                    .name(i18n::bind("Message the copilot"))
                    .placeholder(state.map(|s| copilot_local::said(s, "Ask about this server")))
                    .value(state.map(|s| panel(s).composer.clone()))
                    .readonly(state.map(|s| {
                        current_status(s) != Status::Ready
                            || view(s).is_some_and(|v| v.read_only.is_some())
                    }))
                    .on_value_change(move |value| {
                        compose.state.revise(|s| panel_mut(s).composer = value)
                    })
                    .on(
                        glory::render::EventKind::Keyboard,
                        move |event| match event {
                            Event::Keyboard {
                                command: glory::render::KeyboardCommand::Submit,
                                ..
                            } => submit.copilot_send(),
                            Event::Keyboard {
                                command: glory::render::KeyboardCommand::Dismiss,
                                ..
                            } => dismiss.toggle_copilot(),
                            _ => {}
                        },
                    ),
                row().class("copilot-compose-actions").fill((
                    when(
                        state.map(|s| view(s).is_some_and(|v| v.running)),
                        move || {
                            let stop = stop.clone();
                            sapid::button()
                                .class("button compact")
                                .label(i18n::bind("Stop"))
                                .on_press(move || stop.copilot_stop())
                        },
                    ),
                    sapid::button()
                        .class("button compact primary")
                        .label(i18n::bind(state.map(|s| {
                            if view(s).is_some_and(|v| v.running) {
                                "Steer"
                            } else {
                                "Send"
                            }
                            .to_owned()
                        })))
                        .enabled(
                            state
                                .map(|s| can_send(&current_status(s), view(s), &panel(s).composer)),
                        )
                        .on_press(move || send.copilot_send()),
                )),
            )),
        ))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;

    /// Owner decision 10: a provider outside the first release's four makes the panel say why,
    /// in both languages; one of the four does not. Checked apart from the platform, which comes
    /// first in the panel's order (CI runs on platforms not yet validated).
    #[test]
    fn an_unavailable_provider_is_explained_in_the_panel() {
        use arcnix_core::config::model::Language::SimplifiedChinese;

        let mut state = State::new(crate::AppConfig::default(), String::new(), String::new());
        let ai = &mut state.config.settings.ai;
        ai.provider = "ollama".into();
        ai.model = "llama3".into();
        let Some(Err(reason)) = provider_check(ai) else {
            panic!("{:?}", provider_check(ai))
        };
        assert!(
            reason.starts_with("The copilot does not work with Ollama"),
            "{reason}"
        );
        assert_eq!(
            crate::shared::i18n::translate_for(&reason, SimplifiedChinese),
            "Copilot 暂不支持 Ollama（本机）。请在设置中选择 DeepSeek、OpenAI、Anthropic 或 Gemini 后使用。提问和解释仍可使用 Ollama（本机）。"
        );
        assert_eq!(ai.provider, "ollama", "not switched");
        let phase = Phase::Running;
        let inputs = Inputs {
            provider: Some(Err(reason.clone())),
            ..ready(&phase, None)
        };
        assert_eq!(status(&inputs), Status::Unavailable(reason));

        ai.provider = "deepseek".into();
        ai.model = "deepseek-chat".into();
        assert_eq!(provider_check(ai), Some(Ok(())));
        ai.provider = String::new();
        assert_eq!(provider_check(ai), None);
    }

    fn ready<'a>(phase: &'a Phase, view: Option<&'a View>) -> Inputs<'a> {
        Inputs {
            validated: true,
            installed: true,
            provider: Some(Ok(())),
            trusted: true,
            phase,
            place: Place::Server,
            connected: true,
            view,
        }
    }

    /// Every row of the design's States table, each in its place in the order.
    #[test]
    fn the_panel_shows_each_state_of_the_design() {
        let running = Phase::Running;
        let registered = View {
            registered: true,
            ..View::default()
        };
        assert_eq!(status(&ready(&running, Some(&registered))), Status::Ready);
        assert_eq!(status(&ready(&running, None)), Status::Ready);
        type Change = Box<dyn Fn(&mut Inputs)>;
        let cases: [(&str, Change, Status); 12] = [
            (
                "platform",
                Box::new(|i| i.validated = false),
                Status::NotValidated,
            ),
            (
                "install",
                Box::new(|i| i.installed = false),
                Status::NotInstalled,
            ),
            (
                "provider",
                Box::new(|i| i.provider = None),
                Status::NoProvider,
            ),
            (
                "unsupported",
                Box::new(|i| i.provider = Some(Err("Azure is not supported yet.".into()))),
                Status::Unavailable("Azure is not supported yet.".into()),
            ),
            (
                "untrusted",
                Box::new(|i| i.trusted = false),
                Status::Untrusted,
            ),
            (
                "a distribution not opened yet",
                Box::new(|i| (i.trusted, i.connected, i.place) = (false, false, Place::Wsl)),
                Status::Closed(Place::Wsl),
            ),
            (
                "a distribution opened as root",
                Box::new(|i| (i.trusted, i.connected, i.place) = (false, true, Place::Wsl)),
                Status::NoDistribution,
            ),
            (
                "elsewhere",
                Box::new(|i| i.phase = &Phase::Elsewhere),
                Status::Elsewhere,
            ),
            (
                "starting",
                Box::new(|i| i.phase = &Phase::Starting),
                Status::Starting,
            ),
            (
                "failed",
                Box::new(|i| i.phase = &FAILED),
                Status::Failed(String::new()),
            ),
            (
                "disconnected",
                Box::new(|i| i.connected = false),
                Status::NotConnected,
            ),
            (
                "registering",
                Box::new(|i| i.view = Some(&UNREGISTERED)),
                Status::Reconnecting,
            ),
        ];
        for (name, change, expected) in cases {
            let mut inputs = ready(&running, Some(&registered));
            change(&mut inputs);
            let status = status(&inputs);
            assert_eq!(status, expected, "{name}");
            assert!(status.message().is_some(), "{name} says why");
            assert!(
                !can_send(&status, inputs.view, "hello"),
                "{name} cannot send"
            );
        }
        let mut installing = ready(&Phase::Starting, None);
        installing.installed = false;
        assert_eq!(status(&installing), Status::Starting);
        installing.phase = &FAILED;
        assert_eq!(status(&installing), Status::Failed(String::new()));
        // Earlier states win: an unvalidated platform says so whatever else is wrong.
        let mut inputs = ready(&Phase::Elsewhere, None);
        inputs.validated = false;
        inputs.trusted = false;
        assert_eq!(status(&inputs), Status::NotValidated);
        // A read-only conversation is readable, not reconnecting, and never sends.
        let history = View {
            read_only: Some("previous identity"),
            ..View::default()
        };
        let inputs = ready(&running, Some(&history));
        assert_eq!(status(&inputs), Status::Ready);
        assert!(!can_send(&Status::Ready, Some(&history), "hello"));
        assert!(!can_send(&Status::Ready, None, "   "));
        assert!(can_send(&Status::Ready, Some(&registered), "hello"));
    }

    static FAILED: Phase = Phase::Failed(String::new());
    static UNREGISTERED: View = View {
        items: Vec::new(),
        cards: Vec::new(),
        questions: Vec::new(),
        reruns: Vec::new(),
        runs: Vec::new(),
        drafts: Vec::new(),
        running: false,
        registered: false,
        read_only: None,
        title: String::new(),
        other_provider: None,
    };

    fn card(path: &str, expires: Instant) -> CardView {
        CardView::of(&Card {
            call_id: "call-1".into(),
            session_id: "S".into(),
            turn_id: "T".into(),
            tool: "arcnix.files.read".into(),
            args: json!({"path": path}),
            server: "server-1".into(),
            account: "deploy".into(),
            recipient: "r1".into(),
            content: Arc::from("listen 80;\n"),
            content_digest: "sha256:x".into(),
            redactions: 2,
            expires,
        })
    }

    /// F2: a card says when what Allow sends was cut, from the result's own report.
    #[test]
    fn a_cut_result_is_said_to_be_partial() {
        let later = Instant::now() + Duration::from_secs(60);
        let mut cut = card("/var/log/syslog", later);
        assert!(!cut.truncated(), "text that is not a report");
        cut.content = Arc::from(r#"{"lines":["a"],"redacted":0,"truncated":true}"#);
        assert!(cut.truncated());
        cut.content = Arc::from(r#"{"lines":["a"],"redacted":0,"truncated":false}"#);
        assert!(!cut.truncated());
    }

    /// Allow is offered only while the card's frozen server, account and recipient are still the
    /// panel's, and before the card expires.
    #[test]
    fn allow_is_offered_only_for_the_cards_own_destination() {
        let now = Instant::now();
        let later = now + Duration::from_secs(60);
        let card = card("/etc/nginx/nginx.conf", later);
        let here = Destination {
            server: "server-1",
            account: "deploy",
            recipient: "r1",
        };
        assert_eq!(allow_problem(&card, &here, now), None);
        assert_eq!(card.size(), 11);
        assert_eq!(card.warning, None);
        for (name, there) in [
            (
                "server",
                Destination {
                    server: "server-2",
                    ..here
                },
            ),
            (
                "account",
                Destination {
                    account: "root",
                    ..here
                },
            ),
            (
                "recipient",
                Destination {
                    recipient: "r2",
                    ..here
                },
            ),
        ] {
            assert!(allow_problem(&card, &there, now).is_some(), "{name}");
        }
        assert!(allow_problem(&card, &here, later).is_some(), "expired");
    }

    #[test]
    fn files_named_like_secrets_get_a_warning() {
        let at = Instant::now();
        for path in [
            "/srv/app/.env",
            "/srv/app/.env.production",
            "/root/aws_credentials.json",
        ] {
            assert!(card(path, at).warning.is_some(), "{path}");
        }
        for path in ["/srv/app/env.md", "/etc/hosts", ""] {
            assert!(card(path, at).warning.is_none(), "{path}");
        }
    }

    fn prose(part: &Part) -> &str {
        match part {
            Part::Prose(html) => html,
            Part::Code(_) => panic!("prose expected"),
        }
    }

    /// From 1244aa5: a reply part's text stays bound to its row while it streams and when the
    /// final reply replaces it, so the rendered reply and Copy follow the live value.
    #[test]
    fn streamed_parts_keep_the_same_binding_through_the_final_reply() {
        let runtime = glory::Runtime::new();
        let scope = runtime.scope();
        for kind in [Part::Prose as fn(String) -> Part, Part::Code] {
            let row = scope.cage((0, kind("first".into())));
            let content = part_content(row);
            assert_eq!(content.get(), "first");
            for value in ["first delta", "persisted replacement"] {
                row.revise(|row| row.1 = kind(value.into()));
                runtime.flush().unwrap();
                assert_eq!(content.get(), value);
            }
        }
    }

    /// Top-level code blocks become text with Copy; prose around them is rendered.
    #[test]
    fn replies_split_at_top_level_code_blocks() {
        let reply = "Restart it:\n\n```sh\nsystemctl restart nginx\n```\n\nThen check **status**.";
        let split = parts(reply);
        assert_eq!(split.len(), 3);
        assert_eq!(prose(&split[0]).trim(), "<p>Restart it:</p>");
        assert_eq!(split[1], Part::Code("systemctl restart nginx\n".into()));
        assert_eq!(
            prose(&split[2]).trim(),
            "<p>Then check <strong>status</strong>.</p>"
        );

        // Inside a list it stays in place, rendered.
        let nested = parts("1. List them:\n\n   ```sh\n   ls -l\n   ```\n2. Read one.");
        assert_eq!(nested.len(), 1);
        assert!(prose(&nested[0]).contains("<pre><code"));

        // While streaming, an unclosed block is still code.
        assert_eq!(parts("```sh\nls"), [Part::Code("ls".into())]);
        assert!(parts("").is_empty());
    }

    /// A reply can neither load nor open anything: raw HTML is text, links and images are left
    /// out with their addresses.
    #[test]
    fn replies_render_without_html_links_or_images() {
        let reply = "<img src=x onerror=alert(1)> [docs](https://example.invalid/a) \
                     ![chart](https://example.invalid/track.png) <script>x()</script>";
        let html = parts(reply).iter().map(prose).collect::<String>();
        assert!(html.contains("&lt;img"));
        for absent in ["<img", "<script", "<a ", "href", "example.invalid"] {
            assert!(!html.contains(absent), "{absent} in {html}");
        }
        assert!(
            html.contains("docs") && html.contains("chart"),
            "the link text stays"
        );
    }

    /// A re-run card shows the tool and the arguments the runtime asked to repeat.
    #[test]
    fn a_rerun_card_shows_what_would_be_read_again() {
        use arcnix_core::automation::copilot::executor::Rerun;
        let args = serde_json::json!({"path": "/etc/nginx/nginx.conf"});
        let card = RerunCard {
            approval_id: "ap-1".into(),
            rerun: Rerun {
                generation: 1,
                session_id: "S".into(),
                turn_id: "T".into(),
                tool_call_id: "tc-1".into(),
                tool: "arcnix.files.read".into(),
                args_digest: "sha256:x".into(),
            },
            args,
            allowed: false,
            until: Instant::now(),
        };
        assert_eq!(
            RerunView::of(&card),
            RerunView {
                approval_id: "ap-1".into(),
                tool: "arcnix.files.read".into(),
                args: r#"{"path":"/etc/nginx/nginx.conf"}"#.into(),
            }
        );
    }

    /// Slice 5 review 5: a message carries the destination the panel shows (recipient, runtime and
    /// the server's identity), and the panel names that destination's recipient.
    /// The composer holds at most eight attachments, each once, and each chip says how much of it
    /// is sent: all of it, cut, or nothing and why; and how many redactions it carries.
    #[test]
    fn attachment_chips_say_what_is_sent() {
        use arcnix_core::automation::copilot::attachments::MAX_BYTES;
        let make_from = |source: Source, content: &str| {
            Attachment::prepare(
                source,
                "journal",
                content,
                &Redactor::new(["hunter2".to_owned()]),
                serde_json::from_value(serde_json::json!("sha256:a")).unwrap(),
                "r",
            )
        };
        let make = |content: &str| make_from(Source::Logs, content);
        let mut panel = Panel::default();
        panel.attach(make("one"));
        panel.attach(make("one"));
        assert_eq!(panel.attachments.len(), 1, "the same one once");
        for n in 0..10 {
            panel.attach(make(&format!("line {n}")));
        }
        assert_eq!(panel.attachments.len(), attachments::MAX_PER_MESSAGE);
        assert_eq!(panel.error, "A message carries at most 8 attachments.");

        let whole = make("login hunter2");
        assert_eq!(attachment_title(&whole), "Logs: journal");
        assert_eq!(
            attachment_note(&whole, Place::Server),
            "Every line Logs shows with its current filter. 1 line. 22 B, sent whole. 1 redacted."
        );
        // Review 4: what Logs attaches is every line shown, counted before it is cut.
        let cut = make(&"0123456789abcdef\n".repeat(MAX_BYTES / 17 + 10));
        assert!(
            attachment_note(&cut, Place::Server).starts_with(
                "Every line Logs shows with its current filter. 3865 lines. Cut: the first "
            ),
            "{}",
            attachment_note(&cut, Place::Server)
        );
        // The editor attaches its whole text, and does not claim a selection.
        let editor = make_from(Source::Editor, "a\nb\nc\n");
        let note = attachment_note(&editor, Place::Server);
        assert_eq!(
            note,
            "The whole text in the editor, unsaved edits included, not a selection. 3 lines. 6 B, sent whole."
        );
        let zh = crate::shared::i18n::translate_for(
            attachment_scope(Source::Editor),
            arcnix_core::config::model::Language::SimplifiedChinese,
        );
        assert_eq!(zh, "编辑器中的全部文本（包括未保存的修改），而非选中部分。");
        let count = crate::shared::i18n::translate_for(
            "3 lines.",
            arcnix_core::config::model::Language::SimplifiedChinese,
        );
        assert_eq!(count, "3 行。");
        let skipped = make("   ");
        assert_eq!(
            attachment_note(&skipped, Place::Server),
            "Skipped: There is nothing to send."
        );
    }

    /// Continue with this provider says, before anything is rebound, which provider gets the
    /// conversation and how many tool results its history holds; in both languages.
    #[test]
    fn continuing_says_what_goes_where() {
        let mut state = State::new(crate::AppConfig::default(), String::new(), String::new());
        state.selected = Some("A".into());
        state.copilot_panel.conversation = Some("S".into());
        let tool = |id: &str| Item::Tool {
            tool_call_id: id.into(),
            name: "arcnix_server_processes".into(),
            ended: Some("complete".into()),
            duration_ms: None,
        };
        let mut shown = View {
            items: vec![tool("c1"), tool("c2")],
            read_only: Some(
                "This conversation is bound to another provider. Continue with this provider first.",
            ),
            ..View::default()
        };
        state.copilot.views = Arc::new(HashMap::from([("S".to_owned(), shown.clone())]));
        assert_eq!(continue_text(&state), None, "bound to this provider");
        shown.other_provider = Some("Other AI".into());
        state.copilot.views = Arc::new(HashMap::from([("S".to_owned(), shown)]));
        state.copilot.destination = Some(arcnix_core::automation::copilot::host::Destination {
            recipient: "r".into(),
            label: "DeepSeek · deepseek-chat · https://api.deepseek.com".into(),
            generation: 1,
            identities: Default::default(),
        });
        let text = continue_text(&state).unwrap();
        assert!(text.contains("with DeepSeek · deepseek-chat · https://api.deepseek.com?"));
        assert!(text.contains("including 2 tool results"), "{text}");
        let zh = crate::shared::i18n::translate_for(
            &text,
            arcnix_core::config::model::Language::SimplifiedChinese,
        );
        assert!(
            zh.starts_with("要用 DeepSeek · deepseek-chat · https://api.deepseek.com 继续")
                && zh.contains("包括 2 个工具结果"),
            "{zh}"
        );
    }

    /// A restored tool call whose outcome the runtime did not keep shows as done, not failed.
    #[test]
    fn a_restored_step_without_its_outcome_is_not_a_failure() {
        let view = View {
            items: vec![Item::Tool {
                tool_call_id: "c1".into(),
                name: "arcnix_server_processes".into(),
                ended: Some(worker::RESTORED.into()),
                duration_ms: None,
            }],
            ..View::default()
        };
        let [(_, Row::Activity(activity))] = &rows(&view)[..] else {
            panic!("one activity row")
        };
        assert_eq!(activity.steps[0].state, StepState::Done);
    }

    /// History (design: Conversations, Default): an open panel showing no conversation asks once
    /// to resume the server's latest, only while the runtime runs and the server has an identity;
    /// not again, not after New conversation, and not over a conversation shown.
    #[test]
    fn an_opened_panel_resumes_once() {
        use arcnix_core::automation::copilot::host::Destination;
        use arcnix_core::automation::copilot::servers::Identity;

        let mut state = State::new(crate::AppConfig::default(), String::new(), String::new());
        state.selected = Some("A".into());
        state.copilot_panel.open = true;
        assert_eq!(resume_command(&mut state), None, "no runtime");
        let (commands, _inputs) = std::sync::mpsc::channel();
        state.copilot.commands = Some(commands);
        state.copilot.phase = Phase::Running;
        assert_eq!(resume_command(&mut state), None, "no destination yet");
        let identity: Identity = serde_json::from_value(serde_json::json!("sha256:a")).unwrap();
        state.copilot.destination = Some(Destination {
            recipient: "r".into(),
            label: String::new(),
            generation: 1,
            identities: [("A".to_owned(), identity)].into(),
        });
        state.copilot_panel.open = false;
        assert_eq!(resume_command(&mut state), None, "closed");
        state.copilot_panel.open = true;
        let resume = Some(Command::Open {
            server: "A".into(),
            session: None,
        });
        assert_eq!(resume_command(&mut state), resume);
        assert_eq!(resume_command(&mut state), None, "once");

        state.copilot_panel = Panel {
            open: true,
            conversation: Some("S".into()),
            ..Panel::default()
        };
        assert_eq!(resume_command(&mut state), None, "one is shown");
        state.copilot_panel.conversation = None;
        state.selected = Some("B".into());
        assert_eq!(resume_command(&mut state), None, "B has no identity");
        state.selected = Some("A".into());
        Ui::copilot_new_conversation_in(&mut state);
        assert_eq!(resume_command(&mut state), None, "the person chose New");
    }

    #[test]
    fn a_message_is_sent_for_the_destination_shown() {
        use arcnix_core::automation::copilot::host::{Destination, Expected};
        use arcnix_core::automation::copilot::servers::Identity;

        let mut state = State::new(crate::AppConfig::default(), String::new(), String::new());
        state.selected = Some("A".into());
        state.copilot_panel.composer = "Why is nginx down?".into();
        assert_eq!(send_command(&state), None, "no runtime runs");
        assert_eq!(
            recipient_label(&state),
            copilot_settings::label(&state.config.settings.ai)
        );

        let identity: Identity = serde_json::from_value(serde_json::json!("sha256:a")).unwrap();
        state.copilot.destination = Some(Destination {
            recipient: "r2".into(),
            label: "Custom · mock-model · http://127.0.0.1:2/v1".into(),
            generation: 3,
            identities: [("A".to_owned(), identity.clone())].into(),
        });
        assert_eq!(
            recipient_label(&state),
            "Custom · mock-model · http://127.0.0.1:2/v1",
            "the runtime's recipient, whichever window saved it"
        );
        let expected = Expected {
            recipient: "r2".into(),
            generation: 3,
            identity: Some(identity),
        };
        assert_eq!(
            send_command(&state),
            Some(Command::Send {
                server: "A".into(),
                session: None,
                text: "Why is nginx down?".into(),
                expected,
                context: None,
                attachments: Vec::new(),
            })
        );
        state.selected = Some("B".into());
        let Some(Command::Send { expected, .. }) = send_command(&state) else {
            panic!("sent, for the host to say why not")
        };
        assert_eq!(expected.identity, None);
    }

    /// The panel's width is the selected server's, within the splitter's bounds; without one it
    /// is the default. A configuration that never set one is saved as before.
    #[test]
    fn the_panel_width_is_saved_per_server() {
        let mut state = State::new(crate::AppConfig::default(), String::new(), String::new());
        assert_eq!(panel_width(&state), WIDTH_DEFAULT, "no server selected");
        let widths = &mut state.config.settings.copilot_panel_widths;
        widths.extend([
            ("A".to_owned(), 500),
            ("B".to_owned(), 320),
            ("C".to_owned(), 5_000),
        ]);
        widths.insert("D".to_owned(), 10);
        for (server, width) in [
            ("A", 500),
            ("B", 320),
            ("C", WIDTH_MAX),
            ("D", WIDTH_MIN),
            ("E", WIDTH_DEFAULT),
        ] {
            state.selected = Some(server.to_owned());
            assert_eq!(panel_width(&state), width, "{server}");
        }

        let settings = arcnix_core::config::model::AppSettings::default();
        let saved = serde_json::to_value(&settings).unwrap();
        assert!(saved.get("copilot_panel_widths").is_none());
        let mut set = settings;
        set.copilot_panel_widths.insert("A".into(), 500);
        let saved = serde_json::to_value(&set).unwrap();
        assert_eq!(saved["copilot_panel_widths"], serde_json::json!({"A": 500}));
        let loaded: arcnix_core::config::model::AppSettings =
            serde_json::from_value(saved).unwrap();
        assert_eq!(loaded.copilot_panel_widths, set.copilot_panel_widths);
    }
    #[test]
    fn streaming_parts_follow_text_changes_in_retained_rows() {
        let app = glory::ui::App::memory();
        let rows = app.scope().cage(vec![
            (0usize, Part::Prose("<p>服务器</p>".into())),
            (1, Part::Code("pri".into())),
        ]);
        app.mount(
            each(rows)
                .key(|(index, part)| (*index, matches!(part, Part::Code(_))))
                .children(|part| part_widget(part.value)),
        )
        .unwrap();
        for (html, code) in [
            ("<p>服务器运行正常。</p>", "print(1)"),
            ("<p>完整的最终回复</p>", "print(2)"),
            ("<p>另一段对话</p>", "print(3)"),
        ] {
            rows.revise(|rows| {
                rows[0].1 = Part::Prose(html.into());
                rows[1].1 = Part::Code(code.into());
            });
            app.flush().unwrap();
            let tree = app.tree();
            let mut nodes = tree.roots().to_vec();
            let mut texts = Vec::new();
            while let Some(id) = nodes.pop() {
                let node = tree.node(id).unwrap();
                nodes.extend_from_slice(&node.children);
                if let glory::render::Props::Text(t) = node.descriptor.view().props {
                    texts.push(t.content.to_string());
                }
            }
            assert!(texts.iter().any(|t| t == html), "{texts:?}");
            assert!(texts.iter().any(|t| t == code), "{texts:?}");
            assert!(!texts.iter().any(|t| t == "<p>服务器</p>" || t == "pri"));
        }
    }

    const REASONING: &str = "private chain of thought that the panel must never show";

    fn tool(id: &str, name: &str, ended: Option<&str>, ms: Option<u64>) -> Item {
        Item::Tool {
            tool_call_id: id.into(),
            name: name.into(),
            ended: ended.map(str::to_owned),
            duration_ms: ms,
        }
    }

    fn user(turn: &str, text: &str) -> Item {
        Item::User {
            turn_id: turn.into(),
            text: text.into(),
            confirmed: true,
        }
    }

    fn thinking(turn: &str) -> Item {
        Item::Thinking {
            turn_id: turn.into(),
            text: REASONING.into(),
        }
    }

    fn keys(rows: &[(usize, Row)]) -> Vec<(usize, u8)> {
        rows.iter()
            .map(|(index, row)| (*index, row.kind()))
            .collect()
    }

    fn activity(row: &(usize, Row)) -> &Activity {
        match &row.1 {
            Row::Activity(activity) => activity,
            other => panic!("not an activity: {other:?}"),
        }
    }

    /// Reasoning and tool calls between two messages fold into one activity row, by readable
    /// names; reasoning text is in no row; the turn's tokens go into its last activity.
    #[test]
    fn work_folds_into_one_activity_row_without_reasoning() {
        let view = View {
            items: vec![
                user("T1", "How is it?"),
                thinking("T1"),
                tool(
                    "tc-1",
                    "arcnix_server_processes",
                    Some("complete"),
                    Some(40),
                ),
                tool(
                    "tc-2",
                    "arcnix.server.service_status",
                    Some("error"),
                    Some(1500),
                ),
                thinking("T1"),
                Item::Reply {
                    segment: "s1".into(),
                    text: "All good.".into(),
                    done: true,
                },
                Item::Ended {
                    turn_id: "T1".into(),
                    outcome: "completed".into(),
                    error: None,
                    tokens: Some((1200, 80)),
                },
            ],
            ..View::default()
        };
        let rows = rows(&view);
        assert_eq!(keys(&rows), [(0, 0), (1, 2), (5, 1)]);
        let work = activity(&rows[1]);
        assert_eq!(
            work.steps
                .iter()
                .map(|step| (step.label.as_str(), step.state))
                .collect::<Vec<_>>(),
            [
                ("Process list", StepState::Done),
                ("Service status", StepState::Failed)
            ]
        );
        assert_eq!(work.tokens, Some((1200, 80)));
        assert_eq!(work.live, None);
        assert_eq!(work.summary(), "Used 2 tools · 1 failed");
        assert_eq!(
            step_text(&work.steps[0], Place::Server),
            "Process list · 40 ms"
        );
        assert_eq!(
            step_text(&work.steps[1], Place::Server),
            "Service status · failed"
        );
        assert!(!format!("{rows:?}").contains(REASONING));
        // A tool Arcnix has no label for keeps the runtime's name; one tool is said so.
        let other = super::rows(&View {
            items: vec![tool("tc-3", "web_search", Some("complete"), Some(2500))],
            ..View::default()
        });
        assert_eq!(activity(&other[0]).summary(), "Used 1 tool");
        assert_eq!(
            step_text(&activity(&other[0]).steps[0], Place::Server),
            "web_search · 2.5 s"
        );
    }

    /// While a turn runs, its last activity says what it is doing (never the reasoning); before
    /// anything arrived, a Thinking row stands in; a reply streaming in needs none.
    #[test]
    fn a_running_turn_says_what_it_is_doing() {
        let running = |items: Vec<Item>| {
            rows(&View {
                items,
                running: true,
                ..View::default()
            })
        };
        let waiting = running(vec![user("T1", "Hi")]);
        assert_eq!(keys(&waiting), [(0, 0), (1, 2)]);
        assert_eq!(activity(&waiting[1]).summary(), "Thinking…");

        let thinking_rows = running(vec![user("T1", "Hi"), thinking("T1")]);
        assert_eq!(keys(&thinking_rows), [(0, 0), (1, 2)]);
        assert_eq!(activity(&thinking_rows[1]).summary(), "Thinking…");

        let reading = running(vec![
            user("T1", "Hi"),
            thinking("T1"),
            tool("tc-1", "arcnix.server.services", Some("complete"), Some(9)),
            tool("tc-2", "arcnix.server.logs", None, None),
        ]);
        assert_eq!(activity(&reading[1]).summary(), "Reading the logs…");
        assert_eq!(
            step_text(&activity(&reading[1]).steps[1], Place::Server),
            "System logs · running"
        );

        let streaming = running(vec![
            user("T1", "Hi"),
            Item::Reply {
                segment: "s1".into(),
                text: "Part".into(),
                done: false,
            },
        ]);
        assert_eq!(keys(&streaming), [(0, 0), (1, 1)]);
        assert!(!format!("{reading:?}{thinking_rows:?}").contains(REASONING));
    }

    /// F1: a message's context block shows as chips under it, exactly the fields it carried; a
    /// message without one has none.
    #[test]
    fn a_message_shows_the_context_it_carried() {
        let sent = MessageContext {
            system: Some("Linux".into()),
            window: Some("files".into()),
            ..MessageContext::default()
        };
        let rows = rows(&View {
            items: vec![
                user("T1", "Hi"),
                Item::Context {
                    turn_id: "T1".into(),
                    context: sent,
                },
                user("T2", "Again"),
            ],
            ..View::default()
        });
        let chips: Vec<_> = rows
            .iter()
            .map(|(_, row)| match row {
                Row::User { context, .. } => context.clone(),
                _ => panic!("only messages"),
            })
            .collect();
        assert_eq!(
            chips,
            [
                vec![
                    ("System".to_owned(), "Linux".to_owned()),
                    ("Window".to_owned(), "files".to_owned())
                ],
                vec![]
            ]
        );
    }

    /// A turn that failed, was stopped or hit a limit says so in a row of its own, which is never
    /// folded into an activity; a turn without tool calls keeps its tokens in a Details row.
    #[test]
    fn early_ends_and_notices_stay_in_view() {
        let rows = rows(&View {
            items: vec![
                user("T1", "Hi"),
                Item::Ended {
                    turn_id: "T1".into(),
                    outcome: "errored".into(),
                    error: Some("401 Unauthorized".into()),
                    tokens: None,
                },
                user("T2", "Again"),
                Item::Ended {
                    turn_id: "T2".into(),
                    outcome: "interrupted".into(),
                    error: None,
                    tokens: Some((10, 0)),
                },
                Item::Notice(CALL_LIMIT.into()),
            ],
            ..View::default()
        });
        assert_eq!(
            keys(&rows),
            [(0, 0), (1, 3), (2, 0), (3, 2), (3, 3), (4, 3)]
        );
        assert_eq!(
            rows[1].1,
            Row::Notice {
                text: "The reply failed.".into(),
                detail: Some("401 Unauthorized".into()),
                problem: true,
            }
        );
        assert_eq!(activity(&rows[3]).summary(), "Details");
        assert_eq!(activity(&rows[3]).tokens, Some((10, 0)));
        assert_eq!(
            rows[4].1,
            Row::Notice {
                text: "Stopped.".into(),
                detail: None,
                problem: false,
            }
        );
        assert!(
            matches!(&rows[5].1, Row::Notice { text, problem: true, .. } if text == CALL_LIMIT)
        );
    }

    const CALL_LIMIT: &str = arcnix_core::automation::copilot::worker::CALL_LIMIT_NOTICE;

    /// A row keeps its key (first entry and kind) as the conversation grows, so the panel updates
    /// it in place instead of building it again.
    #[test]
    fn a_task_proposal_is_a_card_of_its_own_after_its_tool_step() {
        use arcnix_core::automation::copilot::executor::{Identity, TaskProposal};
        let proposal = TaskProposal {
            call_id: "call-1".into(),
            session_id: "S".into(),
            turn_id: "T1".into(),
            name: "Archive old logs".into(),
            purpose: "Compress logs older than 30 days.".into(),
            script: "set -eu\nfind /var/log/app -mtime +30 -exec gzip {} +".into(),
            administrator: false,
            identity: Identity {
                server: "server-1".into(),
                account: "deploy".into(),
                ssh_generation: Some(1),
                authenticated: None,
            },
        };
        let shown = rows(&View {
            items: vec![
                user("T1", "Prepare a task to archive logs older than 30 days."),
                tool("tc-1", "arcnix.task.propose", Some("complete"), Some(3)),
                Item::Task {
                    proposal: Box::new(proposal.clone()),
                    withdrawn: false,
                },
            ],
            ..View::default()
        });
        assert_eq!(keys(&shown), [(0, 0), (1, 2), (2, 4)]);
        assert!(matches!(&shown[2].1, Row::Task(task) if **task == proposal));
        assert_eq!(
            known_tool("arcnix_task_propose").map(|tool| tool.1),
            Some("Task proposal")
        );
    }

    #[test]
    fn rows_keep_their_keys_as_the_conversation_grows() {
        let items = vec![
            user("T1", "How is it?"),
            thinking("T1"),
            tool("tc-1", "arcnix.server.disks", Some("complete"), Some(5)),
            tool("tc-2", "arcnix.server.logs", Some("complete"), Some(5)),
            Item::Reply {
                segment: "s1".into(),
                text: "Fine.".into(),
                done: true,
            },
            Item::Ended {
                turn_id: "T1".into(),
                outcome: "completed".into(),
                error: None,
                tokens: Some((1, 1)),
            },
            user("T2", "And now?"),
            tool("tc-3", "arcnix.context.get", Some("complete"), Some(5)),
        ];
        let full = keys(&rows(&View {
            items: items.clone(),
            ..View::default()
        }));
        for end in 1..=items.len() {
            let prefix = keys(&rows(&View {
                items: items[..end].to_vec(),
                ..View::default()
            }));
            assert!(
                prefix.iter().all(|key| full.contains(key)),
                "{end}: {prefix:?} / {full:?}"
            );
        }
    }

    /// The compact header shows the model. Its details still name the full destination.
    #[test]
    fn the_header_names_the_provider_model_and_destination() {
        assert_eq!(
            model_text("DeepSeek · deepseek-chat · https://api.deepseek.com"),
            "deepseek-chat"
        );
        assert_eq!(model_text("Custom"), "Custom");
        assert_eq!(model_text(""), "");
        assert_eq!(
            recipient_text("DeepSeek · deepseek-chat · https://api.deepseek.com"),
            "DeepSeek / deepseek-chat · https://api.deepseek.com"
        );
        assert_eq!(recipient_text(""), "");
        assert_eq!(recipient_text("Custom"), "Custom");
    }

    /// The panel of a connected server, mounted without a window.
    pub(crate) struct Bench {
        pub(crate) ui: Ui,
        renderer: glory::App,
        _window: WindowApp,
        _root: tempfile::TempDir,
    }

    impl Bench {
        /// The panel shows the conversation `S1` of the server `server-1`.
        pub(crate) fn new() -> Self {
            Self::showing(panel_widget)
        }

        /// The same state, with another widget on screen.
        pub(crate) fn showing<W: Widget + 'static>(widget: impl FnOnce(Ui) -> W) -> Self {
            use base64::Engine as _;
            use glory::render::memory::Memory;

            let root = tempfile::tempdir().unwrap();
            let store = Rc::new(ConfigStore::at(root.path().join("config.json")));
            let mut config = AppConfig::default();
            let fingerprint = format!(
                "SHA256:{}",
                base64::engine::general_purpose::STANDARD_NO_PAD.encode([7_u8; 32])
            );
            config
                .trust_host("web.example.net", 22, &fingerprint)
                .unwrap();
            config.servers = vec![ServerProfile {
                id: "server-1".into(),
                name: "Test".into(),
                host: "web.example.net".into(),
                port: 22,
                username: "arcnix".into(),
                ..ServerProfile::default()
            }];
            config.settings.ai.provider = "deepseek".into();
            config.settings.ai.model = "deepseek-chat".into();
            let host_window = WindowApp::new();
            let renderer = glory::App::new(Memory::new);
            let scope = renderer.scope().clone();
            crate::i18n::init(&scope, config.settings.resolved_language());
            let state = scope.cage(State::new(
                config,
                root.path().to_string_lossy().into_owned(),
                String::new(),
            ));
            crate::i18n::desktop::init(&scope, state);
            let (update_controller, _) = updates_ui::start().unwrap();
            let (batch_events, _) = async_channel::bounded(16);
            let ui = Ui {
                #[cfg(windows)]
                webview_data_root: Rc::new(store.webview_data_root().unwrap()),
                player: video_player::Player::new(host_window.renderer().clone(), &scope),
                update_controller,
                transfer_limiter: Default::default(),
                batch_controller: Rc::new(std::cell::RefCell::new(None)),
                batch_events,
                logger: Rc::new(client_logs::Logger::new(store.path())),
                state,
                store,
                writable: scope.cage(true),
                scope,
                shell_focus: renderer.scope().cage(None),
            };
            ui.state.revise(|s| {
                s.selected = Some("server-1".into());
                s.connected = true;
                s.copilot_panel.open = true;
                s.copilot_panel.conversation = Some("S1".into());
                s.copilot.installed = true;
                s.copilot.phase = Phase::Running;
            });
            ui.state.revise(|s| {
                let view = View {
                    registered: true,
                    ..View::default()
                };
                s.copilot.views = Arc::new(HashMap::from([("S1".to_owned(), view)]));
            });
            renderer.mount(widget(ui.clone())).unwrap();
            Self {
                ui,
                renderer,
                _window: host_window,
                _root: root,
            }
        }

        /// Shows a dialog or another widget beside the panel.
        pub(crate) fn mount(&self, widget: impl Widget + 'static) {
            self.renderer.mount(widget).unwrap();
        }

        /// The nodes a person can see, in order.
        fn visible(&self) -> Vec<glory::render::NodeId> {
            self.renderer.flush().unwrap();
            let tree = self.renderer.tree();
            let mut pending: Vec<_> = tree.roots().iter().rev().copied().collect();
            let mut out = Vec::new();
            while let Some(id) = pending.pop() {
                let node = tree.node(id).unwrap();
                if !node.placed || node.suspended || node.descriptor.view().hidden() {
                    continue;
                }
                out.push(id);
                pending.extend(node.children.iter().rev().copied());
            }
            out
        }

        pub(crate) fn texts(&self) -> Vec<String> {
            let visible = self.visible();
            let tree = self.renderer.tree();
            visible
                .into_iter()
                .filter_map(|id| match tree.node(id).unwrap().descriptor.view().props {
                    glory::render::Props::Text(t) if !t.content.is_empty() => {
                        Some(t.content.to_string())
                    }
                    _ => None,
                })
                .collect()
        }

        fn button(&self, label: &str) -> Option<glory::render::NodeId> {
            self.buttons(label).first().copied()
        }

        fn buttons(&self, label: &str) -> Vec<glory::render::NodeId> {
            let mut visible = self.visible();
            let tree = self.renderer.tree();
            visible.retain(|id| {
                let node = tree.node(*id).unwrap();
                let view = node.descriptor.view();
                matches!(view.props, glory::render::Props::Button(button) if button.label == label)
                    || view.name.as_deref() == Some(label)
                        && matches!(view.props, glory::render::Props::Button(_))
            });
            visible
        }

        /// Presses the last button with `label`: the newest row's.
        #[cfg(feature = "copilot-commands")]
        pub(crate) fn press_last(&self, label: &str) {
            if let Some(id) = self.buttons(label).last() {
                let _ = self.renderer.dispatch(*id, Event::Activate);
            }
        }

        /// Whether a button with `label` shows and can be pressed.
        pub(crate) fn offers(&self, label: &str) -> bool {
            self.button(label)
                .is_some_and(|id| self.renderer.tree().enabled(id))
        }

        /// Presses the button, if it shows. One that is disabled takes no press.
        pub(crate) fn press(&self, label: &str) {
            if let Some(id) = self.button(label) {
                let _ = self.renderer.dispatch(id, Event::Activate);
            }
        }

        /// Types into the password field, if one shows.
        pub(crate) fn types(&self, text: &str) -> bool {
            let field = self.visible().into_iter().find_map(|id| {
                let tree = self.renderer.tree();
                match tree.node(id).unwrap().descriptor.view().props {
                    glory::render::Props::Input(input)
                        if input.purpose == glory::render::Purpose::Password =>
                    {
                        Some((id, input.revision))
                    }
                    _ => None,
                }
            });
            let Some((field, revision)) = field else {
                return false;
            };
            let event = Event::ValueChanged {
                value: text.into(),
                composing: false,
                revision,
            };
            self.renderer.dispatch(field, event).is_ok()
        }

        pub(crate) fn html(&self) -> String {
            self.renderer.flush().unwrap();
            let key = std::cell::Cell::new(0);
            glory::html::serialize(&self.renderer.tree(), |_| Some(key.replace(key.get() + 1)))
                .unwrap()
        }
    }

    /// On this computer the panel never calls it a server, whatever it shows: History, a tool that
    /// looks around, and the composer; and it never says that a command may run there.
    #[cfg(feature = "copilot-local")]
    #[test]
    fn this_computers_panel_never_says_server() {
        use arcnix_core::automation::copilot::locals::{Local, Site};
        let bench = Bench::new();
        bench.ui.state.revise(|s| {
            s.selected = Some("@local-panel".into());
            s.local_desktop = Some(crate::local_desktop::Target::Native);
            copilot_local::opened(s, Local::new(Site::Computer, "machine-1", 501, "alice"));
            let looking = View {
                registered: true,
                running: true,
                items: vec![tool("tc-1", "arcnix.context.get", None, None)],
                ..View::default()
            };
            s.copilot.views = Arc::new(HashMap::from([("S1".to_owned(), looking)]));
        });
        let says = |bench: &Bench, wanted: &str| {
            let html = bench.html();
            assert!(html.contains(wanted), "{wanted}: {html}");
            let shown = bench.texts().join("\n");
            assert!(!shown.to_lowercase().contains("server"), "{shown}");
            assert!(!shown.contains("before it runs a command"), "{shown}");
        };
        says(&bench, "This computer");
        says(&bench, "Looking at this computer");
        says(&bench, "Ask about this computer");
        bench
            .ui
            .state
            .revise(|s| s.copilot_panel.show_context = true);
        says(&bench, "Copilot then asks before any of it is sent");
        bench.ui.state.revise(|s| {
            s.copilot_panel.show_context = false;
            s.copilot_panel.history = Some(Vec::new());
        });
        says(&bench, "No conversations with this computer yet.");
        // Its desktop closed, and one the copilot cannot tell from another computer.
        bench.ui.state.revise(|s| {
            s.copilot_panel.history = None;
            s.connected = false;
        });
        says(
            &bench,
            "Open this computer&#39;s desktop to use the copilot.",
        );
        bench.ui.state.revise(|s| {
            s.connected = true;
            copilot_local::opened(s, None);
        });
        says(&bench, "The copilot cannot work on this computer yet.");
    }

    /// A suggested command says that it did not run and waits for nothing, whatever the reply after
    /// it claims, and it offers nothing to approve. The context line says when the copilot asks.
    #[test]
    fn a_suggested_command_never_looks_like_a_request() {
        use arcnix_core::config::model::Language::SimplifiedChinese;
        let bench = Bench::new();
        let command = Item::Command {
            command: "uptime".into(),
            reason: "To see the load.".into(),
        };
        let view = View {
            registered: true,
            items: vec![
                command,
                Item::Reply {
                    segment: "T1".into(),
                    text: "The command is waiting for your approval.".into(),
                    done: true,
                },
            ],
            ..View::default()
        };
        bench.ui.state.revise(|s| {
            s.copilot.views = Arc::new(HashMap::from([("S1".to_owned(), view)]));
            s.copilot_panel.show_context = true;
        });
        let texts = bench.texts();
        let has = |text: &str| texts.iter().any(|line| line == text);
        assert!(has("Suggested command: To see the load.") && has("uptime"));
        assert!(has(SUGGESTION_NOTE) && has(ASKS), "{texts:?}");
        for asks in ["Run this command?", "Run", "Decline"] {
            assert!(!has(asks), "{asks}");
        }
        let gates = [(false, false), (true, false), (false, true), (true, true)];
        for text in [
            SUGGESTION_NOTE,
            NOT_SENT,
            "Command suggestion",
            "Suggesting a command…",
            "Provider and message context",
        ]
        .into_iter()
        .chain(gates.map(|(commands, edits)| asks(commands, edits)))
        .chain([LOCAL_ASKS])
        .chain(gates.map(|(commands, edits)| no_changes(commands, edits)))
        {
            let zh = crate::shared::i18n::translate_for(text, SimplifiedChinese);
            assert_ne!(zh, text);
        }
    }

    /// The whole panel, mounted on Glory's in-memory renderer, through one turn: what it is doing
    /// while it runs, the consent card in full beside the folded work, the reply streaming into
    /// its row, the folded work opening to its steps, and a failure said in its own row. The
    /// reasoning never shows.
    #[test]
    fn the_panel_streams_folds_its_work_and_keeps_consent_in_view() {
        let bench = Bench::new();
        let (ui, state) = (bench.ui.clone(), bench.ui.state);
        let show = |items: Vec<Item>, running: bool, cards: Vec<CardView>| {
            ui.state.revise(|s| {
                s.copilot.views = Arc::new(HashMap::from([(
                    "S1".to_owned(),
                    View {
                        items,
                        cards,
                        running,
                        registered: true,
                        ..View::default()
                    },
                )]));
            });
        };
        show(Vec::new(), false, Vec::new());
        let visible = || bench.texts();
        let has = |texts: &[String], text: &str| texts.iter().any(|t| t == text);

        // A short header and no repeated context by default. Expanding shows the actual
        // fields on the sent message. History never shows the active title above its list.
        let view = View {
            registered: true,
            title: "Current conversation".into(),
            items: vec![
                user("T0", "A test"),
                Item::Context {
                    turn_id: "T0".into(),
                    context: MessageContext {
                        system: Some("Linux".into()),
                        ..MessageContext::default()
                    },
                },
            ],
            ..View::default()
        };
        state.revise(|s| {
            s.copilot.views = Arc::new(HashMap::from([("S1".to_owned(), view)]));
        });
        let texts = visible();
        assert!(has(&texts, "deepseek-chat"), "{texts:?}");
        assert!(has(&texts, "Current conversation"), "{texts:?}");
        assert!(!has(&texts, "System: Linux"));
        assert!(!texts.iter().any(|t| t.contains("api.deepseek.com")));
        state.revise(|s| s.copilot_panel.show_context = true);
        let texts = visible();
        assert!(has(&texts, "System: Linux"), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("api.deepseek.com")));
        state.revise(|s| {
            s.copilot_panel.show_context = false;
            s.copilot_panel.history = Some(Vec::new());
        });
        let texts = visible();
        assert!(has(&texts, "History"), "{texts:?}");
        assert!(!has(&texts, "Current conversation"));
        state.revise(|s| s.copilot_panel.history = None);
        assert!(has(&visible(), "Current conversation"));

        // Running, reading the logs, with a card waiting.
        let mut items = vec![
            user("T1", "Check the worker"),
            thinking("T1"),
            tool("tc-1", "arcnix.server.services", Some("complete"), Some(12)),
            tool("tc-2", "arcnix.server.logs", None, None),
        ];
        show(
            items.clone(),
            true,
            vec![card("", Instant::now() + Duration::from_secs(60))],
        );
        let texts = visible();
        assert!(has(&texts, "Reading the logs…"), "{texts:?}");
        assert!(has(&texts, "Send this to the AI provider?"), "{texts:?}");
        assert!(has(&texts, "listen 80;\n"), "the card's content: {texts:?}");
        assert!(has(&texts, NOT_SENT), "{texts:?}");
        assert!(has(&texts, RUNTIME_MASKING), "{texts:?}");
        assert!(!has(&texts, "Service list · 12 ms"), "folded: {texts:?}");
        assert!(!texts.iter().any(|t| t.contains(REASONING)), "{texts:?}");

        // The read finished and the reply streams in, in the same rows.
        items[3] = tool("tc-2", "arcnix.server.logs", Some("complete"), Some(640));
        items.push(Item::Reply {
            segment: "s1".into(),
            text: "The worker".into(),
            done: false,
        });
        show(items.clone(), true, Vec::new());
        let texts = visible();
        assert!(has(&texts, "Used 2 tools"), "{texts:?}");
        assert!(has(&texts, "<p>The worker</p>\n"), "{texts:?}");
        if let Some(Item::Reply { text, .. }) = items.last_mut() {
            text.push_str(" stopped: redis is down.");
        }
        show(items.clone(), true, Vec::new());
        let texts = visible();
        assert!(
            has(&texts, "<p>The worker stopped: redis is down.</p>\n"),
            "{texts:?}"
        );
        assert!(!has(&texts, "<p>The worker</p>\n"), "{texts:?}");
        assert!(!has(&texts, "Send this to the AI provider?"), "{texts:?}");

        // Opened, the work lists its steps; the reasoning still never shows.
        ui.state.revise(|s| {
            s.copilot_panel.expanded.insert((Some("S1".into()), 1));
        });
        let texts = visible();
        assert!(has(&texts, "Service list · 12 ms"), "{texts:?}");
        assert!(has(&texts, "System logs · 640 ms"), "{texts:?}");
        assert!(!texts.iter().any(|t| t.contains(REASONING)), "{texts:?}");

        // A failed turn says so, with the provider's reason.
        items.push(Item::Ended {
            turn_id: "T1".into(),
            outcome: "errored".into(),
            error: Some("401 Unauthorized".into()),
            tokens: Some((900, 40)),
        });
        show(items, false, Vec::new());
        let texts = visible();
        assert!(has(&texts, "The reply failed."), "{texts:?}");
        assert!(has(&texts, "401 Unauthorized"), "{texts:?}");
        assert!(has(&texts, "Tokens in 900 · out 40"), "{texts:?}");

        // Another conversation with rows at the same indices shows its own text, and back.
        let first = ui.state.get().copilot.views["S1"].clone();
        let other = View {
            items: vec![
                user("T9", "Another question"),
                thinking("T9"),
                tool("tc-9", "arcnix.server.disks", Some("complete"), Some(3)),
                Item::Reply {
                    segment: "s9".into(),
                    text: "```\ndf -h\n```".into(),
                    done: true,
                },
            ],
            registered: true,
            ..View::default()
        };
        ui.state.revise(|s| {
            s.copilot.views = Arc::new(HashMap::from([
                ("S1".to_owned(), first.clone()),
                ("S2".to_owned(), other),
            ]));
            s.copilot_panel.conversation = Some("S2".into());
        });
        let texts = visible();
        assert!(has(&texts, "Another question"), "{texts:?}");
        assert!(has(&texts, "Used 1 tool"), "{texts:?}");
        assert!(has(&texts, "df -h\n"), "the copied code follows: {texts:?}");
        assert!(!has(&texts, "Check the worker"), "{texts:?}");
        assert!(!has(&texts, "The reply failed."), "{texts:?}");
        ui.state
            .revise(|s| s.copilot_panel.conversation = Some("S1".into()));
        let texts = visible();
        assert!(has(&texts, "Check the worker"), "{texts:?}");
        assert!(
            has(&texts, "<p>The worker stopped: redis is down.</p>\n"),
            "{texts:?}"
        );
        assert!(!texts.iter().any(|t| t.starts_with("df -h")), "{texts:?}");
    }

    #[test]
    fn single_pass_reply_parts_preserve_nested_code_sanitization_and_top_level_splits() {
        let reply = concat!(
            "# Summary\n\n",
            "Check [runbook](https://example.invalid/r) ![img](https://example.invalid/a.png) ",
            "and <script>alert(1)</script>.\n\n",
            "- Nested item:\n\n  ```sh\n  systemctl status nginx\n  ```\n\n",
            "```bash\njournalctl -u nginx -n 50\n```\n\n",
            "| Host | State |\n| --- | --- |\n| web-1 | ~~old~~ ok |\n"
        );
        let parsed = parts(reply);
        assert_eq!(parsed.len(), 3, "{parsed:?}");
        let Part::Prose(first) = &parsed[0] else {
            panic!("expected leading prose: {parsed:?}");
        };
        assert!(first.contains("<h1>Summary</h1>"));
        assert!(first.contains("Check runbook img and &lt;script&gt;alert(1)&lt;/script&gt;."));
        assert!(
            !first.contains("example.invalid") && !first.contains("<script>"),
            "{first}"
        );
        // Nested code block inside a list remains inline prose HTML rather than splitting the
        // reply.
        assert!(
            first
                .contains("<pre><code class=\"language-sh\">systemctl status nginx\n</code></pre>"),
            "{first}"
        );
        assert_eq!(
            parsed[1],
            Part::Code("journalctl -u nginx -n 50\n".to_owned())
        );
        let Part::Prose(last) = &parsed[2] else {
            panic!("expected trailing table prose: {parsed:?}");
        };
        assert!(
            last.contains("<table>") && last.contains("<del>old</del> ok"),
            "{last}"
        );
    }
}
