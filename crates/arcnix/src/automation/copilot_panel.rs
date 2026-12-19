//! The Copilot panel (design: Copilot panel). It is built and tested in every build, and shown only
//! with the `copilot-preview` feature.
//!
//! The panel never talks to the runtime itself. It shows what the worker reports for the server's
//! conversation, and queues the person's actions for the worker, which checks each one again
//! before anything is written. What the panel checks here decides only what it offers: Allow on a
//! consent card is offered only while the card's frozen destination is still the panel's.
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::Instant;

use arcnix_core::automation::copilot::executor::Card;
use arcnix_core::automation::copilot::host::Command;
pub(crate) use arcnix_core::automation::copilot::host::HistoryEntry;
use arcnix_core::automation::copilot::servers::Level;
use arcnix_core::automation::copilot::worker::{Item, Question, RerunCard};
use arcnix_core::automation::copilot::{
    runtime as copilot_runtime, servers as copilot_servers, settings as copilot_settings,
};
use serde_json::Value;

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::icon_action;
use crate::*;

/// A server tab's panel. It is kept with the server's session, so it stays as it was while the
/// person moves between servers.
#[derive(Clone, Default)]
pub(crate) struct Panel {
    pub(crate) open: bool,
    pub(crate) revision: u64,
    pub(crate) selecting: bool,
    pub(crate) history: Option<Vec<HistoryEntry>>,
    initialized: bool,
    pub(crate) composer: String,
    /// The conversation shown: its session id. `None` starts a new one with the next message.
    pub(crate) conversation: Option<String>,
    /// Free text typed into each question card, by question id.
    pub(crate) answers: HashMap<String, String>,
    pub(crate) error: String,
    /// Refused text that could not go back into the composer without overwriting newer edits.
    pub(crate) returned: Vec<String>,
}

impl Panel {
    pub(crate) fn new_conversation(&mut self) {
        self.revision += 1;
        self.initialized = true;
        self.selecting = false;
        self.conversation = None;
        self.history = None;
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
    /// Each server's SSH connection generation, as the thread last heard it.
    pub(crate) connections: HashMap<String, u64>,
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
    /// Text the runtime did not keep, offered back for the composer.
    pub(crate) drafts: Vec<String>,
    pub(crate) running: bool,
    /// Whether the session's tools are registered on the current connection.
    pub(crate) registered: bool,
    /// Why the conversation can only be read, when it can.
    pub(crate) read_only: Option<&'static str>,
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
    /// The server's permission level is Off.
    Off,
    /// The server's host key is not trusted, so it has no identity.
    Untrusted,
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
    pub(crate) level: Level,
    pub(crate) trusted: bool,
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
    if inputs.level == Level::Off {
        return Status::Off;
    }
    if !inputs.trusted {
        return Status::Untrusted;
    }
    match inputs.phase {
        Phase::Elsewhere => return Status::Elsewhere,
        Phase::Stopped | Phase::Starting => return Status::Starting,
        Phase::Failed(reason) => return Status::Failed(reason.clone()),
        Phase::Running => {}
    }
    if !inputs.connected {
        return Status::NotConnected;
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
            Self::Off => {
                "The copilot is off for this server. Turn it on in the server's settings.".into()
            }
            Self::Untrusted => {
                "Connect to this server once and trust its host key to use the copilot.".into()
            }
            Self::Elsewhere => "The copilot is open in another Arcnix window.".into(),
            Self::Starting => "Starting the copilot…".into(),
            Self::Failed(reason) => reason.clone(),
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

impl CardView {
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

/// The conversation the panel shows, as the worker reports it.
fn view(s: &State) -> Option<&View> {
    panel(s)
        .conversation
        .as_ref()
        .and_then(|session| s.copilot.views.get(session))
}

/// The selected server and its copilot identity and permission level.
fn server(s: &State) -> Option<(&ServerProfile, Option<Level>)> {
    let profile = selected_profile(s)?;
    let level = copilot_servers::identity(&s.config, profile)
        .map(|identity| copilot_servers::permission(profile, &identity).level);
    Some((profile, level))
}

pub(crate) fn current_status(s: &State) -> Status {
    if (panel(s).selecting || (panel(s).conversation.is_some() && view(s).is_none()))
        && matches!(s.copilot.phase, Phase::Running)
    {
        return Status::Reconnecting;
    }
    let ai = &s.config.settings.ai;
    let (trusted, level) = match server(s) {
        Some((_, Some(level))) => (true, level),
        _ => (false, Level::MetadataOnly),
    };
    status(&Inputs {
        validated: copilot_runtime::validated_platform(),
        installed: s.copilot.installed,
        provider: (!ai.is_off()).then(|| {
            copilot_settings::route(ai, true)
                .map(drop)
                .map_err(|error| format!("{error:#}"))
        }),
        level,
        trusted,
        phase: &s.copilot.phase,
        connected: s.connected,
        view: view(s),
    })
}

/// The message in the composer, sent for the destination the panel shows now; none while no
/// runtime runs.
fn send_command(s: &State) -> Option<Command> {
    let server = s.selected.clone()?;
    let panel = panel(s);
    Some(Command::Send {
        expected: s.copilot.destination.as_ref()?.expected(&server),
        server,
        session: panel.conversation.clone(),
        text: panel.composer.clone(),
    })
}

/// Who receives what the copilot sends: the running runtime's recipient, whichever window saved
/// it; while none runs, what this window's settings name.
fn recipient_label(s: &State) -> String {
    match &s.copilot.destination {
        Some(destination) => destination.label.clone(),
        None => copilot_settings::label(&s.config.settings.ai),
    }
}

fn level_label(level: Level) -> &'static str {
    match level {
        Level::Off => "Off",
        Level::MetadataOnly => "Metadata only",
        Level::AskBeforeContent => "Ask before reading content",
    }
}

/// One line for a conversation entry. Replies are plain text: nothing in them is fetched.
fn item_text(item: &Item) -> String {
    match item {
        Item::User { text, .. } | Item::Reply { text, .. } => text.clone(),
        Item::Thinking { text, .. } => {
            let first: String = text.chars().take(120).collect();
            format!("{} {first}", i18n::translate("Thinking:"))
        }
        Item::Tool {
            name,
            ended,
            duration_ms,
            ..
        } => {
            let state = match ended.as_deref() {
                None => i18n::translate("running"),
                Some(status) => i18n::translate(status),
            };
            match duration_ms {
                Some(ms) => format!("{name} · {state} · {ms} ms"),
                None => format!("{name} · {state}"),
            }
        }
        Item::Ended { outcome, error, .. } => match (outcome.as_str(), error) {
            ("completed", _) => String::new(),
            (_, Some(error)) => format!("{} {error}", i18n::translate(outcome)),
            (_, None) => i18n::translate(outcome),
        },
        Item::Command { reason, .. } => {
            format!("{} {reason}", i18n::translate("Suggested command:"))
        }
        Item::Notice(text) => i18n::translate(text),
    }
}

/// A part of a reply: prose as rendered HTML, or a top-level code block's text.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Prose(String),
    Code(String),
}

/// A reply split at its top-level code blocks, which are shown as text with Copy. Prose goes
/// through the editor's renderer: a reply cannot load or open anything. A code block inside a
/// list or quote stays in its prose.
fn parts(text: &str) -> Vec<Part> {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    let prose = |source: &str| {
        (!source.trim().is_empty()).then(|| {
            let html = crate::editor::text_editor::render_markdown(source).map(|h| h.to_string());
            Part::Prose(html.unwrap_or_else(|| {
                // Too large to render: shown as text.
                let mut escaped = String::new();
                pulldown_cmark::html::push_html(
                    &mut escaped,
                    std::iter::once(Event::Text(source.into())),
                );
                escaped
            }))
        })
    };
    let mut parts = Vec::new();
    let (mut from, mut depth) = (0, 0usize);
    let mut code: Option<String> = None;
    let options = crate::editor::text_editor::MARKDOWN_OPTIONS;
    for (event, range) in Parser::new_ext(text, options).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_)) if depth == 0 => {
                parts.extend(prose(&text[from..range.start]));
                code = Some(String::new());
            }
            Event::End(TagEnd::CodeBlock) if code.is_some() => {
                parts.extend(code.take().map(Part::Code));
                from = range.end;
            }
            Event::Text(chunk) => {
                if let Some(code) = &mut code {
                    code.push_str(&chunk);
                }
            }
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    if from < text.len() {
        parts.extend(prose(&text[from..]));
    }
    parts
}

/// A reply's parts; a command draft is one code block, shown after its reason. Nothing runs it:
/// the person copies it.
fn reply_parts(item: &Item) -> Vec<(usize, Part)> {
    match item {
        Item::Reply { text, .. } => parts(text).into_iter().enumerate().collect(),
        Item::Command { command, .. } => vec![(0, Part::Code(command.clone()))],
        _ => Vec::new(),
    }
}

fn item_class(item: &Item) -> &'static str {
    match item {
        Item::User {
            confirmed: false, ..
        } => "copilot-item copilot-user pending",
        Item::User { .. } => "copilot-item copilot-user",
        Item::Reply { .. } => "copilot-item copilot-reply",
        Item::Command { .. } => "copilot-item copilot-command",
        Item::Thinking { .. } => "copilot-item copilot-thinking subtle",
        Item::Tool { .. } => "copilot-item copilot-tool subtle",
        Item::Ended { .. } | Item::Notice(_) => "copilot-item copilot-notice subtle",
    }
}

/// The last turn's token use, for the footer.
fn tokens(view: &View) -> Option<(u64, u64)> {
    view.items.iter().rev().find_map(|item| match item {
        Item::Ended { tokens, .. } => *tokens,
        _ => None,
    })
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

    pub(crate) fn resume_copilot(&self) {
        if self.state.with(|s| {
            panel(s).open
                && !panel(s).initialized
                && s.copilot.destination.is_some()
                && s.copilot.commands.is_some()
        }) {
            self.select_copilot(None);
        }
    }

    fn select_copilot(&self, session: Option<String>) {
        let Some(server) = self.state.with(|s| s.selected.clone()) else {
            return;
        };
        self.state.revise(|s| {
            let p = panel_mut(s);
            p.revision += 1;
            p.initialized = true;
            p.selecting = true;
            p.history = None;
            p.error.clear();
        });
        self.copilot_command(Command::Show { server, session });
    }

    fn copilot_command(&self, command: Command) -> bool {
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
        self.state.revise(|s| {
            panel_mut(s).new_conversation();
        });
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
            let account = selected_profile(s)
                .map(|p| p.username.clone())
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
            text().class("subtle").content(format!(
                "{} · {}@{} · {}",
                card.tool, card.account, card.server, card.args
            )),
            text()
                .class("copilot-card-content")
                .selectable(true)
                .content(card.content.to_string()),
            text().class("subtle").content(format!(
                "{} {} · {} {}",
                card.size(),
                i18n::translate("bytes"),
                card.redactions,
                i18n::translate("redactions")
            )),
            text().class("subtle").content(
                state.map(|s| format!("{} {}", i18n::translate("Goes to"), recipient_label(s))),
            ),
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
            text().class("subtle").content(i18n::bind(
                "The copilot reads it again. You see what it read before anything is sent.",
            )),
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

/// The panel, docked beside the server's workspace.
pub(crate) fn panel_widget(ui: Ui) -> impl Widget {
    let state = ui.state;
    let history = ui.clone();
    let choose = ui.clone();
    let (new, close, compose, submit, dismiss) =
        (ui.clone(), ui.clone(), ui.clone(), ui.clone(), ui.clone());
    let (send, stop, cards, questions, drafts) =
        (ui.clone(), ui.clone(), ui.clone(), ui.clone(), ui.clone());
    let (returned, restart, sizing, reruns) = (ui.clone(), ui.clone(), ui.clone(), ui.clone());
    col()
        .class("copilot-panel")
        .name(i18n::bind("Copilot"))
        .style(state.map(|s| {
            glory::style::Style::new().width(glory::style::Length::Px(f64::from(panel_width(s))))
        }))
        .fill((
            splitter(sizing),
            row().class("copilot-header").fill((
                col().class("copilot-header-text").fill((
                    text().class("copilot-title").content(
                        state.map(|s| server(s).map(|(p, _)| p.name.clone()).unwrap_or_default()),
                    ),
                    text().class("subtle").content(i18n::bind(state.map(|s| {
                        server(s)
                            .and_then(|(_, level)| level)
                            .map(level_label)
                            .unwrap_or_default()
                            .to_owned()
                    }))),
                    text().class("subtle").content(state.map(recipient_label)),
                )),
                col().class("copilot-actions").fill((
                    sapid::button()
                        .class("button")
                        .label(i18n::bind("History"))
                        .on_press(move || {
                            if history.state.with(|s| panel(s).history.is_some()) {
                                history.state.revise(|s| panel_mut(s).history = None);
                            } else if let Some(server) = history.state.with(|s| s.selected.clone())
                            {
                                history.copilot_command(Command::History { server });
                            }
                        }),
                    sapid::button()
                        .class("button")
                        .label(i18n::bind("New conversation"))
                        .on_press(move || new.copilot_new_conversation()),
                )),
                icon_action("Close Copilot", Icon::Close)
                    .class("icon-button")
                    .on_press(move || close.toggle_copilot()),
            )),
            when(
                state.map(|s| current_status(s).message().is_some()),
                move || {
                    text().class("copilot-status subtle").content(i18n::bind(
                        state.map(|s| current_status(s).message().unwrap_or_default()),
                    ))
                },
            ),
            when(
                state.map(|s| matches!(current_status(s), Status::Failed(_))),
                move || {
                    let restart = restart.clone();
                    sapid::button()
                        .class("button")
                        .label(i18n::bind("Restart"))
                        .on_press(move || restart.start_copilot())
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
            when(state.map(|s| panel(s).history.is_some()), move || {
                let choose = choose.clone();
                col().class("copilot-history").fill((
                    when(
                        state.map(|s| panel(s).history.as_ref().is_some_and(Vec::is_empty)),
                        || {
                            text()
                                .class("subtle")
                                .content(i18n::bind("No conversations yet."))
                        },
                    ),
                    each(state.map(|s| panel(s).history.clone().unwrap_or_default()))
                        .key(|entry| entry.session.clone())
                        .children(move |row| {
                            let choose = choose.clone();
                            let id = row.value.get().session;
                            col().fill((
                                sapid::button()
                                    .class("button")
                                    .label(row.value.map(|entry| {
                                        let title = if entry.title.is_empty() {
                                            &entry.session
                                        } else {
                                            &entry.title
                                        };
                                        format!("{} · {title}", entry.provider)
                                    }))
                                    .on_press(move || choose.select_copilot(Some(id.clone()))),
                                when(row.value.map(|entry| entry.read_only), || {
                                    text().class("subtle").content(i18n::bind("Read-only"))
                                }),
                            ))
                        }),
                ))
            }),
            col().class("copilot-conversation").fill(
                each(state.map(|s| {
                    view(s)
                        .map(|v| v.items.iter().cloned().enumerate().collect::<Vec<_>>())
                        .unwrap_or_default()
                }))
                .key(|(index, _)| *index)
                .children(|item| {
                    let entry = item.value;
                    let reply = |item: &Item| matches!(item, Item::Reply { .. });
                    let command = |item: &Item| matches!(item, Item::Command { .. });
                    col()
                        .class(entry.map(|(_, item)| item_class(item).to_owned()))
                        .fill((
                            when(entry.map(move |(_, item)| !reply(item)), move || {
                                text()
                                    .selectable(true)
                                    .content(entry.map(|(_, item)| item_text(item)))
                            }),
                            when(
                                entry.map(move |(_, item)| reply(item) || command(item)),
                                move || {
                                    each(entry.map(|(_, item)| reply_parts(item)))
                                        .key(|(index, part)| {
                                            (*index, matches!(part, Part::Code(_)))
                                        })
                                        .children(|part| part_widget(part.value))
                                },
                            ),
                        ))
                }),
            ),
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
            row().class("copilot-composer").fill((
                sapid::text_field()
                    .class("copilot-input")
                    .multiline(true)
                    .name(i18n::bind("Message the copilot"))
                    .placeholder(i18n::bind("Ask about this server"))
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
                sapid::button()
                    .class("button primary")
                    .label(i18n::bind(state.map(|s| {
                        if view(s).is_some_and(|v| v.running) {
                            "Steer"
                        } else {
                            "Send"
                        }
                        .to_owned()
                    })))
                    .enabled(
                        state.map(|s| can_send(&current_status(s), view(s), &panel(s).composer)),
                    )
                    .on_press(move || send.copilot_send()),
                when(
                    state.map(|s| view(s).is_some_and(|v| v.running)),
                    move || {
                        let stop = stop.clone();
                        sapid::button()
                            .class("button")
                            .label(i18n::bind("Stop"))
                            .on_press(move || stop.copilot_stop())
                    },
                ),
            )),
            when(
                state.map(|s| view(s).and_then(tokens).is_some()),
                move || {
                    text()
                        .class("copilot-footer subtle")
                        .content(state.map(|s| {
                            let (input, output) = view(s).and_then(tokens).unwrap_or_default();
                            format!(
                                "{} {input} · {} {output}",
                                i18n::translate("Tokens in"),
                                i18n::translate("out")
                            )
                        }))
                },
            ),
        ))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;

    fn ready<'a>(phase: &'a Phase, view: Option<&'a View>) -> Inputs<'a> {
        Inputs {
            validated: true,
            installed: true,
            provider: Some(Ok(())),
            level: Level::MetadataOnly,
            trusted: true,
            phase,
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
        let cases: [(&str, Change, Status); 11] = [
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
            ("off", Box::new(|i| i.level = Level::Off), Status::Off),
            (
                "untrusted",
                Box::new(|i| i.trusted = false),
                Status::Untrusted,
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
        inputs.level = Level::Off;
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
        drafts: Vec::new(),
        running: false,
        registered: false,
        read_only: None,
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

    /// Top-level code blocks become text with Copy; prose around them is rendered.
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
}
