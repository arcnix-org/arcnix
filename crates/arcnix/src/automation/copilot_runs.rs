//! A command the copilot asked to run (Octos M2b), as the panel shows it: its card, then what
//! became of it, in one place of the conversation. A file edit (M2c) has the same row and the same
//! approval; what only it shows is in `copilot_edits.rs`.
//!
//! The card shows exactly what the approval covers, and approving sends the digest of the card
//! shown. Whether that still holds is decided in the core, which runs one approval at most once
//! whatever the panel sends. What the command printed is shown here only: the copilot learns how it
//! ended, and gets output only if the person attaches it to a message.
use std::collections::HashMap;

use arcnix_core::automation::copilot::attachments::{MAY_BE_INCOMPLETE, Source};
use arcnix_core::automation::copilot::executor::{
    Approval, Asks, Doubt, Kind, OUTPUT_TAIL, Output, Password, Privilege, RunCard, Work,
};
use arcnix_core::automation::copilot::host::Command;
use arcnix_core::automation::copilot::journal::Finish;
use arcnix_core::automation::copilot::locals::{HERE, Place};
use arcnix_core::automation::copilot::worker::{Item, Look, RunShown};
use zeroize::Zeroizing;

use super::copilot_edits;
use super::copilot_panel::View;
use crate::i18n::desktop as i18n;
use crate::*;

/// Output up to this long is shown at once; longer output opens on request.
const SHORT_LINES: usize = 6;
const SHORT_CHARS: usize = 600;
/// A command longer than this is said to be long: its box scrolls.
const LONG_LINES: usize = 8;
const LONG_CHARS: usize = 480;

/// What the person typed or chose at a command, by its call. Never saved.
#[derive(Clone, Default)]
pub(crate) struct Form {
    password: Zeroizing<String>,
    /// The card was answered, and the copilot's thread has not said what came of it.
    deciding: bool,
    /// Whether the output is open, once the person chose.
    open: Option<bool>,
}

/// A command as its row shows it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RunView {
    pub(crate) card: RunCard,
    pub(crate) shown: RunShown,
    /// Whether its card can be approved now: only the thread's own list says so. A row alone, such
    /// as one the runtime's end left behind, offers nothing.
    pub(crate) asks: bool,
}

impl RunView {
    /// The row of a transcript's entry, with the card as it can be approved now.
    pub(crate) fn of(view: &View, card: &RunCard, shown: &RunShown) -> Self {
        let waiting = view.runs.iter().find(|run| run.call_id == card.call_id);
        Self {
            card: waiting.unwrap_or(card).clone(),
            shown: shown.clone(),
            asks: waiting.is_some() && *shown == RunShown::Asking,
        }
    }

    /// Whether it still goes on: the row itself shows what the copilot waits for.
    pub(crate) fn live(&self) -> bool {
        matches!(
            self.shown,
            RunShown::Asking | RunShown::Preparing | RunShown::Running
        )
    }

    /// What a built row holds: anything else builds it again.
    fn key(&self) -> (String, String, bool, u8, Look) {
        let stage = match (&self.shown, self.card.password) {
            (RunShown::Asking, Asks::NotYet) => 0,
            (RunShown::Asking, Asks::Needed) => 1,
            (RunShown::Asking, Asks::Rejected) => 2,
            (RunShown::Preparing, _) => 3,
            (RunShown::Running, _) => 4,
            (RunShown::NotRun(_), _) => 5,
            (RunShown::Finished { .. }, _) => 6,
            (RunShown::Unknown { checked: false, .. }, _) => 7,
            (RunShown::Unknown { checked: true, .. }, _) => 8,
            (RunShown::Saved, _) => 9,
        };
        let look = match self.shown {
            RunShown::Unknown { look, .. } => look,
            _ => Look::NotYet,
        };
        let card = &self.card;
        (
            card.call_id.clone(),
            card.digest.clone(),
            self.asks,
            stage,
            look,
        )
    }
}

/// Drops the password and the pending answer of every command whose card is no longer the one they
/// were for, after the thread reported `views`.
pub(crate) fn sweep(forms: &mut HashMap<String, Form>, views: &HashMap<String, View>) {
    forms.retain(|call_id, form| {
        let mut rows = views.values().flat_map(|view| &view.items);
        let shown = rows.find_map(|item| match item {
            Item::Run { card, shown } if card.call_id == *call_id => Some(shown),
            _ => None,
        });
        if shown.is_some_and(|shown| *shown != RunShown::Asking) {
            form.password = Zeroizing::default();
            form.deciding = false;
        }
        shown.is_some()
    });
}

/// The badge: where the command, or the edit, is in its life. The card that asks has none.
fn badge(shown: &RunShown, edit: bool) -> Option<&'static str> {
    Some(match shown {
        RunShown::Asking => return None,
        RunShown::Preparing => "Preparing",
        RunShown::Running if edit => "Saving…",
        RunShown::Running => "Running",
        RunShown::Saved => "Saved",
        RunShown::Finished { finish, .. } if finish.exit_code == 0 => "Completed",
        RunShown::Finished { .. } => "Failed",
        // Of an edit only: what became of it is known, and it is not what was approved.
        RunShown::Unknown {
            why: Doubt::AccessDiffers,
            ..
        } => "Permissions differ",
        RunShown::Unknown { .. } => "Outcome unknown",
        RunShown::NotRun(Kind::Declined) => "Declined",
        RunShown::NotRun(Kind::Cancelled) => "Cancelled",
        RunShown::NotRun(Kind::Expired | Kind::InsufficientTime) => "Expired",
        RunShown::NotRun(_) if edit => "Not saved",
        RunShown::NotRun(_) => "Not run",
    })
}

fn class(shown: &RunShown) -> &'static str {
    match shown {
        RunShown::Asking => "copilot-run asking",
        RunShown::Preparing | RunShown::Running => "copilot-run live",
        RunShown::Saved => "copilot-run done",
        RunShown::Finished { finish, .. } if finish.exit_code == 0 => "copilot-run done",
        RunShown::Finished { .. } => "copilot-run failed",
        RunShown::Unknown { checked: false, .. } => "copilot-run unknown",
        RunShown::Unknown { checked: true, .. } => "copilot-run unknown checked",
        RunShown::NotRun(_) => "copilot-run ended",
    }
}

/// How long it took, as people say it.
fn duration_text(ms: u64) -> String {
    match ms {
        ..1000 => format!("{ms} ms"),
        1000..60_000 => format!("{:.1} s", ms as f64 / 1000.0),
        _ => format!("{} min {} s", ms / 60_000, ms % 60_000 / 1000),
    }
}

/// How a command ended, as the server reported it (an English template).
pub(super) fn finish_text(finish: &Finish) -> String {
    format!(
        "Exit status {} · {}",
        finish.exit_code,
        duration_text(finish.duration_ms)
    )
}

/// Whether it is for this computer and not for a server. Only a server's address has a port.
fn here(card: &RunCard) -> bool {
    card.address == HERE
}

/// What a card for this computer always says. The command has no sandbox, and Arcnix cannot tell
/// every way there is to become administrator.
const HERE_WARNING: &str = "Runs as your user account on this computer, without a sandbox. It can do whatever your account and Arcnix's macOS permissions allow: read, change, delete or send your files, Arcnix's own data and saved keys.";
const HERE_PASSWORD: &str = "Arcnix refuses commands that name sudo or another known way to become administrator. It checks only the command's words, so a script or program it starts could still become administrator, for example where sudo needs no password. If a password or Touch ID is asked for, refuse.";

/// [`outcome`] on this computer (an English source string or template), where it says something
/// else than on a server.
fn outcome_here(card: &RunCard, shown: &RunShown) -> Option<String> {
    let text = match shown {
        RunShown::Preparing => "Getting ready. Nothing ran yet.",
        RunShown::Running => "Running on this computer.",
        RunShown::Unknown { why, .. } => match why {
            Doubt::Stopped => {
                "You stopped it. It may have taken effect in part, and something it started may still be running."
            }
            Doubt::TimedOut => {
                return Some(format!(
                    "Arcnix stopped it after {} s. It may have taken effect in part, and something it started may still be running.",
                    card.timeout.as_secs()
                ));
            }
            _ => {
                "Arcnix lost track of it. It may have run in full or in part, or may still be running."
            }
        },
        RunShown::NotRun(why) => match why {
            Kind::NotConnected | Kind::StaleRegistration => {
                "You left this computer's desktop, or the settings or the copilot changed first. Nothing ran."
            }
            Kind::IdentityChanged | Kind::ConfigChanged | Kind::RecipientChanged => {
                "The account or copilot settings changed. Nothing ran."
            }
            Kind::NoAdministrator => {
                "Arcnix runs nothing as administrator on this computer. Nothing ran."
            }
            Kind::Busy => {
                "Another command was still running on this computer, and one runs at a time. Nothing ran. The copilot can ask again."
            }
            // The last two are a server's only.
            Kind::NotRun | Kind::SudoUnavailable | Kind::NoShell => {
                "It could not be started. Nothing ran."
            }
            _ => return None,
        },
        _ => return None,
    };
    Some(text.to_owned())
}

/// The line that says what happened, never more certain than what is known (an English source
/// string or template).
fn outcome(card: &RunCard, shown: &RunShown) -> Option<String> {
    if card.work.change().is_some() {
        return copilot_edits::outcome(shown).map(str::to_owned);
    }
    if here(card)
        && let Some(text) = outcome_here(card, shown)
    {
        return Some(text);
    }
    let text = match shown {
        // Not a command's end: the core never reports it for one.
        RunShown::Saved => return None,
        RunShown::Asking => return None,
        RunShown::Preparing => "Signing in to the server. Nothing was sent yet.",
        RunShown::Running => "Running on the server. If you stop waiting, it may go on there.",
        RunShown::Finished { finish, .. } => {
            return Some(finish_text(finish));
        }
        RunShown::Unknown { why, .. } => match why {
            Doubt::Stopped => {
                "Arcnix stopped waiting. The command may still be running on the server."
            }
            Doubt::TimedOut => {
                return Some(format!(
                    "It did not end within {} s. It may still be running on the server.",
                    card.timeout.as_secs()
                ));
            }
            Doubt::NoReport => {
                "The connection ended before the server reported a result. The command may have run in full or in part, or may still be running."
            }
            // An edit's only.
            Doubt::AccessDiffers => return None,
            Doubt::Conflicting => {
                "What the server reported about the result does not agree. The command ran, but how it ended is not known."
            }
        },
        RunShown::NotRun(why) => match why {
            Kind::Declined => "You declined it. Nothing ran.",
            Kind::Cancelled => "It was cancelled before it was sent. Nothing ran.",
            Kind::Expired | Kind::InsufficientTime => "The request ran out of time. Nothing ran.",
            Kind::SudoUnavailable => {
                "This account cannot use sudo for this on the server. Nothing ran."
            }
            Kind::NotPermitted => "The copilot cannot run commands here. Nothing ran.",
            Kind::NotConnected | Kind::StaleRegistration => {
                "The connection, the settings or the copilot changed first. Nothing ran."
            }
            Kind::IdentityChanged | Kind::ConfigChanged | Kind::RecipientChanged => {
                "The server or copilot settings changed. Nothing ran."
            }
            Kind::NoShell => "This server's SSH connection runs no commands. Nothing ran.",
            _ => "It could not be sent. Nothing ran.",
        },
    };
    Some(text.to_owned())
}

/// Captured output as plain text: colors and other terminal controls are left out.
fn plain(text: &str) -> String {
    let mut parser = crate::ansi::Parser::default();
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let mut spans = Vec::new();
        parser.line(line, &mut spans);
        spans.iter().for_each(|span| out.push_str(&span.text));
    }
    out.truncate(out.trim_end_matches('\n').len());
    out
}

/// How long a command that scrolls is.
fn long_text(command: &str) -> Option<String> {
    let (lines, chars) = (command.lines().count(), command.chars().count());
    let long = lines > LONG_LINES || chars > LONG_CHARS;
    long.then(|| match lines {
        ..=1 => format!("1 line, {chars} characters. Scroll to read all of it."),
        _ => format!("{lines} lines, {chars} characters. Scroll to read all of it."),
    })
}

/// The button that opens or closes the output.
fn toggle_text(open: bool, lines: usize) -> String {
    let verb = if open { "Hide" } else { "Show" };
    match lines {
        1 => format!("{verb} output (1 line)"),
        _ => format!("{verb} output ({lines} lines)"),
    }
}

/// One stream of the output: its name, its text, and how much of its start is not kept.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stream {
    name: &'static str,
    text: String,
    dropped: u64,
}

fn streams(output: &Output) -> Vec<Stream> {
    let ((stdout, stderr), (out_size, err_size)) = (output.text(), output.sizes());
    let dropped = |size: u64| size.saturating_sub(OUTPUT_TAIL as u64);
    [
        ("Output", stdout, out_size),
        ("Error output", stderr, err_size),
    ]
    .into_iter()
    .filter(|(.., size)| *size > 0)
    .map(|(name, text, size)| Stream {
        name,
        text: plain(&text),
        dropped: dropped(size),
    })
    .collect()
}

/// How sure Arcnix is that it has all the command printed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coverage {
    /// All of it arrived.
    Whole,
    /// It ended, and not all of its output arrived.
    Missing,
    /// Its outcome is unknown: it may have printed more, before or after Arcnix lost track of it.
    Unknown,
}

impl Coverage {
    /// Of the output beside `shown`, if there is any to show.
    fn of(shown: &RunShown) -> Option<(Self, &Output)> {
        match shown {
            RunShown::Finished { finish, output } if finish.complete => Some((Self::Whole, output)),
            RunShown::Finished { output, .. } => Some((Self::Missing, output)),
            RunShown::Unknown { output, .. } => Some((Self::Unknown, output)),
            _ => None,
        }
    }

    /// What the output says of itself (an English source string).
    fn warning(self) -> Option<&'static str> {
        match self {
            Self::Whole => None,
            Self::Missing => Some("Some output may be missing: not all of it arrived."),
            Self::Unknown => {
                Some("This output may be incomplete: Arcnix does not know how the command ended.")
            }
        }
    }

    /// The first line of an attachment of it, for the person's preview and for the model. First,
    /// so an attachment that is cut keeps it.
    fn note(self) -> Option<&'static str> {
        match self {
            Self::Whole => None,
            Self::Missing => Some("[This output may be incomplete: not all of it arrived.]"),
            Self::Unknown => {
                Some("[This output may be incomplete: the outcome of the command is unknown.]")
            }
        }
    }

    /// What the attachment is called on its chip, and under the message once sent.
    fn label(self) -> &'static str {
        match self {
            Self::Whole => Source::CommandOutput.name(),
            Self::Missing | Self::Unknown => MAY_BE_INCOMPLETE,
        }
    }
}

/// What an attachment of the output carries: whether it may be incomplete, then both streams,
/// named, and what is missing from them.
fn attached(streams: &[Stream], coverage: Coverage) -> String {
    let mut out = coverage.note().unwrap_or_default().to_owned();
    for stream in streams {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(if stream.name == "Output" {
            "stdout:"
        } else {
            "stderr:"
        });
        if stream.dropped > 0 {
            out.push_str(&format!(
                " (the first {} bytes are left out)",
                stream.dropped
            ));
        }
        out.push('\n');
        out.push_str(&stream.text);
    }
    out
}

impl Ui {
    /// Answers a command's card as it is shown. A second press while the first is on its way does
    /// nothing, and the core would refuse it.
    fn copilot_run(&self, card: &RunCard, run: bool) {
        let wants_password = card.password != Asks::NotYet;
        let password = self.state.revise(|s| {
            let form = s.copilot.runs.entry(card.call_id.clone()).or_default();
            let ready = !run || !wants_password || !form.password.is_empty();
            if form.deciding || !ready {
                return None;
            }
            form.deciding = true;
            Some(std::mem::take(&mut form.password))
        });
        let Some(password) = password else {
            return;
        };
        let command = if run {
            Command::ApproveRun(Approval {
                call_id: card.call_id.clone(),
                digest: card.digest.clone(),
                password: wants_password.then(|| Password::new(password.to_string())),
            })
        } else {
            Command::Decide {
                call_id: card.call_id.clone(),
                allow: false,
            }
        };
        if !self.copilot_command(command) {
            self.state.revise(|s| {
                s.copilot.runs.remove(&card.call_id);
            });
        }
    }

    fn copilot_check_runs(&self, ops: Vec<String>) {
        if let Some(server) = self.state.with(|s| s.selected.clone()) {
            self.copilot_command(Command::CheckRuns { server, ops });
        }
    }
}

/// The row of one command.
pub(crate) fn widget(ui: Ui, run: Bond<Vec<RunView>>) -> impl Widget {
    each(run)
        .key(RunView::key)
        .children(move |item| built(ui.clone(), item.value.get()))
}

fn built(ui: Ui, run: RunView) -> impl Widget {
    let RunView { card, shown, asks } = run;
    let edit = card.work.change().cloned();
    let (icon, title) = match (edit.is_some(), shown == RunShown::Asking) {
        (false, true) => (Icon::Terminal, "Run this command?"),
        (false, false) => (Icon::Terminal, "Command"),
        (true, asking) => (Icon::Edit, copilot_edits::title(&card, asking)),
    };
    let looked = match shown {
        RunShown::Unknown { look, .. } if edit.is_some() => Some(look),
        _ => None,
    };
    let asking = shown == RunShown::Asking;
    let text_of = outcome(&card, &shown);
    col()
        .class(class(&shown))
        .name(i18n::bind(title.to_owned()))
        .fill((
            row().class("copilot-run-head").fill((
                icons::glyph(icon),
                text()
                    .class("copilot-run-title")
                    .content(i18n::bind(title.to_owned())),
                badge(&shown, edit.is_some()).map(|badge| {
                    text()
                        .class("copilot-run-badge")
                        .content(i18n::bind(badge.to_owned()))
                }),
            )),
            text()
                .class("copilot-run-purpose")
                .selectable(true)
                .content(card.reason.clone()),
            fragment((command_box(&card), copilot_edits::change_box(&card, asking))),
            target(&ui, &card, &shown),
            asking.then(|| warnings(&card)),
            asking.then(|| earlier(&ui, &card, asks)).flatten(),
            asks.then(|| password(&ui, &card)).flatten(),
            asking.then(|| actions(&ui, &card, asks)),
            text_of.map(|line| {
                text()
                    .class("copilot-run-outcome")
                    .content(i18n::bind(line))
            }),
            looked.map(|look| copilot_edits::look_box(&ui, &card, look)),
            after(&ui, &card, &shown),
            Coverage::of(&shown)
                .filter(|_| edit.is_none())
                .map(|(coverage, output)| either_output(&ui, &card, output, coverage)),
        ))
}

/// The exact command. A long one scrolls in its box, and says how long it is.
fn command_box(card: &RunCard) -> Option<impl Widget + use<>> {
    let Work::Command(command) = &card.work else {
        return None;
    };
    Some(
        col().class("copilot-run-line").fill((
            text()
                .class("copilot-run-command")
                .selectable(true)
                .content(command.clone()),
            long_text(command)
                .map(|size| text().class("copilot-run-long").content(i18n::bind(size))),
        )),
    )
}

/// Where it runs: the account, the server's name, and the host and SSH port the approval is for,
/// whole. While it asks, also how long Arcnix waits, and once it was answered, whether it was as
/// root: until then a line of its own says that.
fn target(ui: &Ui, card: &RunCard, shown: &RunShown) -> impl Widget + use<> {
    let (server, account) = (card.server.clone(), card.account.clone());
    // From the card, never from the server as saved now: it is what the approval covers.
    let address = card.address.clone();
    let asking = *shown == RunShown::Asking;
    let role = match (asking, card.privilege, card.administrator) {
        (true, ..) => None,
        (_, Privilege::Root, _) => Some("As root"),
        (_, _, true) => Some("As administrator"),
        _ => None,
    };
    // A command's limit is the copilot's choice. An edit has none to choose.
    let seconds = (asking && card.work.change().is_none()).then_some(card.timeout.as_secs());
    let here = here(card);
    text()
        .class("copilot-run-target")
        .selectable(true)
        .content(ui.state.map(move |s| {
            let profile = s.config.servers.iter().find(|p| p.id == server);
            let name = profile.map_or(server.as_str(), |p| p.name.as_str());
            let mut line = if here {
                format!("{account} · {}", i18n::translate("This computer"))
            } else {
                format!("{account} @ {name} ({address})")
            };
            if let Some(role) = role {
                line.push_str(&format!(" · {}", i18n::translate(role)));
            }
            if let Some(seconds) = seconds {
                let limit = format!("Time limit {seconds} s");
                line.push_str(&format!(" · {}", i18n::translate(&limit)));
            }
            line
        }))
}

/// Root, however it comes about: because the account's effective user id is 0, whatever its name,
/// or through sudo. When the server did not say, the card does not take the account for harmless.
fn privilege_text(card: &RunCard) -> Option<&'static str> {
    if card.work.change().is_some() {
        return copilot_edits::privilege_text(card);
    }
    match (card.privilege, card.administrator) {
        (Privilege::Root, _) => {
            Some("Runs as root: this account can change anything on the server.")
        }
        (_, true) => Some("Runs as administrator (root) through sudo."),
        (Privilege::Unknown, false) => {
            Some("May run as root: Arcnix could not check this account's privileges.")
        }
        (Privilege::Account, false) => None,
    }
}

/// What the card warns of before it can be approved: root, and what a command here can reach.
fn warnings(card: &RunCard) -> impl Widget + use<> {
    let line = |line: &str| {
        text()
            .class("copilot-task-admin")
            .content(i18n::bind(line.to_owned()))
    };
    let here = here(card);
    fragment((
        privilege_line(card),
        here.then(|| line(HERE_WARNING)),
        here.then(|| line(HERE_PASSWORD)),
    ))
}

fn privilege_line(card: &RunCard) -> Option<impl Widget + use<>> {
    let line = privilege_text(card)?;
    Some(
        text()
            .class("copilot-task-admin")
            .content(i18n::bind(line.to_owned())),
    )
}

/// The same command was sent before, and nobody knows what became of it. Checking that is a step of
/// its own and approves nothing: the card asks again after it.
fn earlier(ui: &Ui, card: &RunCard, asks: bool) -> Option<impl Widget + use<>> {
    let last = card.unresolved.iter().max_by_key(|earlier| earlier.at)?;
    let running = card.unresolved.iter().any(|earlier| earlier.running);
    let at = crate::formatting::timestamp(Some(last.at));
    let line = if card.work.change().is_some() {
        copilot_edits::earlier_text(&at, running)
    } else if running {
        format!(
            "This command was already sent at {at} and may still be running. Wait for it to end, or stop waiting for it, before you run it again."
        )
    } else {
        format!(
            "This command was already sent at {at}, and its outcome is unknown. It may have run. Check the server before you run it again."
        )
    };
    let line = if here(card) {
        Place::Computer.says(&line)
    } else {
        line
    };
    let ops: Vec<String> = card.unresolved.iter().map(|u| u.op.clone()).collect();
    let ui = ui.clone();
    Some(col().class("copilot-run-warning").fill((
        text().content(i18n::bind(line)),
        (asks && !running).then(|| {
            sapid::button()
                .class("button compact")
                .label(i18n::bind("I checked it"))
                .on_press(move || ui.copilot_check_runs(ops.clone()))
        }),
    )))
}

/// The password sudo asked for, after an attempt that sent nothing.
fn password(ui: &Ui, card: &RunCard) -> Option<impl Widget + use<>> {
    let line = match card.password {
        Asks::NotYet => return None,
        Asks::Needed => format!("sudo needs the password of {}.", card.account),
        Asks::Rejected if card.work.is_edit() => {
            "sudo did not accept that password. Nothing was changed.".to_owned()
        }
        Asks::Rejected => "sudo did not accept that password. Nothing ran.".to_owned(),
    };
    let class = if card.password == Asks::Rejected {
        "copilot-card-warning"
    } else {
        "copilot-run-ask"
    };
    let (state, id, typed) = (ui.state, card.call_id.clone(), card.call_id.clone());
    Some(
        col().class("copilot-run-password").fill((
            text().class(class).content(i18n::bind(line)),
            input()
                .purpose(Purpose::Password)
                .name(i18n::bind("sudo password"))
                .value(state.map(move |s| {
                    let form = s.copilot.runs.get(&id);
                    form.map(|form| form.password.to_string())
                        .unwrap_or_default()
                }))
                .on(value_changed, move |event| {
                    if let Event::ValueChanged { value, .. } = event {
                        state.revise(|s| {
                            let form = s.copilot.runs.entry(typed.clone()).or_default();
                            if !form.deciding {
                                form.password = Zeroizing::new(value.clone());
                            }
                        });
                    }
                }),
            text().class("subtle").content(i18n::bind(if card.work.is_edit() {
                "Used once, to save this change. It is not saved and never sent to the AI provider."
            } else {
                "Used once, for this command. It is not saved and never sent to the AI provider."
            })),
        )),
    )
}

/// Run, or Save change, and Decline. Nothing here takes the focus, and only a press on the first
/// approves.
fn actions(ui: &Ui, card: &RunCard, asks: bool) -> impl Widget + use<> {
    let state = ui.state;
    let (id, wants) = (card.call_id.clone(), card.password != Asks::NotYet);
    let deciding = {
        let id = id.clone();
        move |s: &State| s.copilot.runs.get(&id).is_some_and(|form| form.deciding)
    };
    let blocked = !asks || !card.unresolved.is_empty();
    let can_run = {
        let deciding = deciding.clone();
        move |s: &State| {
            let typed = s
                .copilot
                .runs
                .get(&id)
                .is_some_and(|f| !f.password.is_empty());
            !blocked && !deciding(s) && (!wants || typed)
        }
    };
    let ((run, ran), (decline, declined)) =
        ((ui.clone(), card.clone()), (ui.clone(), card.clone()));
    row().class("copilot-card-actions").fill((
        sapid::button()
            .class("button primary copilot-run-approve")
            .label(i18n::bind(
                if card.work.is_edit() {
                    copilot_edits::save_label(card)
                } else if card.administrator {
                    "Run as administrator"
                } else {
                    "Run"
                }
                .to_owned(),
            ))
            .enabled(state.map(can_run))
            .on_press(move || run.copilot_run(&ran, true)),
        sapid::button()
            .class("button")
            .label(i18n::bind("Decline"))
            .enabled(state.map(move |s| asks && !deciding(s)))
            .on_press(move || decline.copilot_run(&declined, false)),
    ))
}

/// What can be done about a command that was approved: stop it before it is sent, stop waiting for
/// it after, or say that its unknown outcome was checked.
fn after(ui: &Ui, card: &RunCard, shown: &RunShown) -> Option<impl Widget + use<>> {
    let (ui, call_id, op) = (ui.clone(), card.call_id.clone(), card.op.clone());
    let label = match shown {
        RunShown::Preparing => "Cancel",
        RunShown::Running if card.work.change().is_some() || here(card) => "Stop",
        RunShown::Running => "Stop waiting",
        RunShown::Unknown { checked: false, .. } => "I checked it",
        RunShown::Unknown { checked: true, .. } => "",
        _ => return None,
    };
    let stops = matches!(shown, RunShown::Preparing | RunShown::Running);
    Some(col().class("copilot-run-after").fill((
        (!label.is_empty()).then(|| {
            sapid::button()
                .class("button compact")
                .label(i18n::bind(label.to_owned()))
                .on_press(move || {
                    if stops {
                        let call_id = call_id.clone();
                        ui.copilot_command(Command::StopRun { call_id });
                    } else {
                        ui.copilot_check_runs(vec![op.clone()]);
                    }
                })
        }),
        label.is_empty().then(|| {
            text()
                .class("subtle")
                .content(i18n::bind("You marked this outcome as checked."))
        }),
    )))
}

/// The output, or that none arrived: that a command printed nothing is said only when it is known.
fn either_output(
    ui: &Ui,
    card: &RunCard,
    output: &Output,
    coverage: Coverage,
) -> impl Widget + use<> {
    let streams = streams(output);
    let none = streams.is_empty() && coverage == Coverage::Unknown;
    fragment((
        none.then(|| {
            text().class("copilot-card-warning").content(i18n::bind(
                "No output was received. The command may still have printed some.",
            ))
        }),
        (!streams.is_empty()).then(|| output_box(ui, card, streams, coverage)),
    ))
}

/// What it printed, in Arcnix only. Long output stays folded until the person opens it; that it may
/// be incomplete is said either way.
fn output_box(
    ui: &Ui,
    card: &RunCard,
    streams: Vec<Stream>,
    coverage: Coverage,
) -> impl Widget + use<> {
    let state = ui.state;
    let count: usize = streams.iter().map(|s| s.text.lines().count()).sum();
    let chars: usize = streams.iter().map(|s| s.text.len()).sum();
    let short = count <= SHORT_LINES && chars <= SHORT_CHARS;
    let (id, toggled) = (card.call_id.clone(), card.call_id.clone());
    let open = move |s: &State| {
        let form = s.copilot.runs.get(&id);
        form.and_then(|form| form.open).unwrap_or(short)
    };
    let (label, shown) = (open.clone(), open.clone());
    let attach = (ui.clone(), attached(&streams, coverage));
    col().class("copilot-run-output").fill((
        row().class("copilot-run-output-head").fill((
            sapid::button()
                .class("button compact copilot-run-toggle")
                .pressed(state.map(open.clone()))
                .label(i18n::bind(state.map(move |s| toggle_text(label(s), count))))
                .on_press(move || {
                    state.revise(|s| {
                        let form = s.copilot.runs.entry(toggled.clone()).or_default();
                        form.open = Some(!form.open.unwrap_or(short));
                    });
                }),
            sapid::button()
                .class("button compact")
                .label(i18n::bind("Attach to message"))
                .on_press(move || {
                    let (ui, text) = &attach;
                    let source = Source::CommandOutput;
                    ui.ask_copilot(source, coverage.label(), Ok(text.clone()));
                }),
        )),
        coverage.warning().map(|warning| {
            text()
                .class("copilot-card-warning")
                .content(i18n::bind(warning))
        }),
        when(state.map(shown), move || {
            let streams = streams.clone();
            fragment(streams.into_iter().map(stream_box).collect::<Vec<_>>())
        }),
        text().class("subtle").content(i18n::bind(
            "The output stays in Arcnix. The copilot only sees how the command ended.",
        )),
    ))
}

fn stream_box(stream: Stream) -> impl Widget {
    let kept = OUTPUT_TAIL / 1024;
    col().class("copilot-code copilot-run-stream").fill((
        row().class("copilot-run-stream-head").fill((
            text()
                .class("copilot-run-stream-name")
                .content(i18n::bind(stream.name.to_owned())),
            sapid::button()
                .class("button copilot-copy")
                .label(i18n::bind("Copy"))
                .on_press(|| {}),
        )),
        (stream.dropped > 0).then(|| {
            text().class("copilot-run-cut").content(i18n::bind(format!(
                "Only the last {kept} KB are kept. The first {} bytes are left out.",
                stream.dropped
            )))
        }),
        text()
            .class("copilot-code-text")
            .selectable(true)
            .content(stream.text),
    ))
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use arcnix_core::automation::copilot::journal::{Finish, Unresolved};
    use arcnix_core::config::model::Language::SimplifiedChinese;

    use super::super::copilot_panel::tests::Bench;
    use super::super::copilot_thread::{Input, Report, apply};
    use super::*;
    use crate::shared::i18n::translate_for;

    pub(crate) fn card(call_id: &str) -> RunCard {
        RunCard {
            call_id: call_id.into(),
            op: format!("op-{call_id}"),
            session_id: "S1".into(),
            turn_id: "T1".into(),
            work: Work::Command("systemctl restart worker && echo 'done'".into()),
            reason: "Restart the worker after its settings changed.".into(),
            administrator: false,
            timeout: Duration::from_secs(30),
            server: "server-1".into(),
            account: "arcnix".into(),
            authenticated: None,
            address: "web.example.net:22".into(),
            privilege: Privilege::Account,
            unresolved: Vec::new(),
            password: Asks::NotYet,
            expires: Instant::now() + Duration::from_secs(60),
            digest: format!("sha256:{call_id}"),
        }
    }

    fn output(stdout: &str, stderr: &str) -> Output {
        let mut output = Output::default();
        output.stdout(stdout.as_bytes());
        output.stderr(stderr.as_bytes());
        output
    }

    fn finished(exit_code: i32, output: Output) -> RunShown {
        let (stdout_bytes, stderr_bytes) = output.sizes();
        RunShown::Finished {
            finish: Finish {
                exit_code,
                duration_ms: 1240,
                stdout_bytes,
                stderr_bytes,
                complete: true,
            },
            output,
        }
    }

    /// The panel over one conversation, and what it sends to the copilot's thread.
    pub(crate) struct Shown {
        pub(crate) bench: Bench,
        sent: mpsc::Receiver<Input>,
    }
    impl Shown {
        pub(crate) fn new() -> Self {
            let bench = Bench::new();
            let (commands, sent) = mpsc::channel();
            bench
                .ui
                .state
                .revise(|s| s.copilot.commands = Some(commands));
            Self { bench, sent }
        }
        /// The thread reports one command; its card can be approved while it asks.
        pub(crate) fn report(&self, card: &RunCard, shown: RunShown) {
            let runs = if shown == RunShown::Asking {
                vec![card.clone()]
            } else {
                Vec::new()
            };
            self.report_with(card, shown, runs);
        }
        fn report_with(&self, card: &RunCard, shown: RunShown, runs: Vec<RunCard>) {
            let view = View {
                items: vec![Item::Run {
                    card: Box::new(card.clone()),
                    shown,
                }],
                runs,
                registered: true,
                running: true,
                ..View::default()
            };
            let views = HashMap::from([("S1".to_owned(), view)]);
            self.bench
                .ui
                .state
                .revise(|s| apply(s, Report::Views(views)));
        }
        pub(crate) fn sent(&self) -> Vec<Command> {
            self.sent
                .try_iter()
                .map(|input| match input {
                    Input::Command(command, _) => command,
                    _ => panic!("only commands"),
                })
                .collect()
        }
        pub(crate) fn has(&self, text: &str) -> bool {
            self.bench.texts().iter().any(|shown| shown == text)
        }
        pub(crate) fn says(&self, part: &str) -> bool {
            self.bench.texts().iter().any(|shown| shown.contains(part))
        }
    }

    /// The card shows all of what is approved, and shows it without doing anything. One press on
    /// Run sends one approval of exactly that card, however often it is pressed.
    #[test]
    fn a_card_shows_everything_and_approves_once() {
        let shown = Shown::new();
        let mut asked = card("call-1");
        let command = format!("echo start\n{}\necho end", "x".repeat(5000));
        asked.work = Work::Command(command.clone());
        asked.administrator = true;
        shown.report(&asked, RunShown::Asking);
        assert!(shown.has("Run this command?") && shown.has(&command));
        assert!(shown.has(&asked.reason));
        assert!(shown.has("Runs as administrator (root) through sudo."));
        assert!(shown.says("3 lines, 5020 characters. Scroll to read all of it."));
        assert!(
            shown.has("arcnix @ Test (web.example.net:22) · Time limit 30 s"),
            "{:?}",
            shown.bench.texts()
        );
        assert!(!shown.has("Thinking…"), "the card is what it waits for");
        assert!(shown.sent().is_empty(), "showing it does nothing");
        let html = shown.bench.html().to_lowercase();
        assert!(!html.contains("autofocus"), "nothing takes the focus");

        for _ in 0..3 {
            shown.bench.press("Run as administrator");
        }
        shown.bench.press("Decline");
        let expected = Approval {
            call_id: "call-1".into(),
            digest: "sha256:call-1".into(),
            password: None,
        };
        let sent = shown.sent();
        assert!(
            matches!(sent.as_slice(), [Command::ApproveRun(approval)] if *approval == expected),
            "one answer only"
        );
        // An older report arriving late leaves it answered.
        shown.report(&asked, RunShown::Asking);
        shown.bench.press("Run as administrator");
        assert!(shown.sent().is_empty());

        shown.report(&asked, RunShown::Preparing);
        assert!(!shown.bench.offers("Run as administrator"));
        assert!(shown.has("arcnix @ Test (web.example.net:22) · As administrator"));
        shown.bench.press("Cancel");
        assert!(matches!(
            shown.sent().as_slice(),
            [Command::StopRun { call_id }] if call_id == "call-1"
        ));
    }

    #[test]
    fn declining_sends_no_approval() {
        let shown = Shown::new();
        shown.report(&card("call-1"), RunShown::Asking);
        shown.bench.press("Decline");
        shown.bench.press("Run");
        assert!(matches!(
            shown.sent().as_slice(),
            [Command::Decide { call_id, allow: false }] if call_id == "call-1"
        ));
        shown.report(&card("call-1"), RunShown::NotRun(Kind::Declined));
        assert!(shown.has("Declined") && shown.has("You declined it. Nothing ran."));
        assert!(!shown.bench.offers("Run"));
    }

    /// An entry whose card the thread no longer lists offers nothing, whatever it shows: the
    /// runtime ended, the permission went, or another server is shown.
    #[test]
    fn a_stale_card_offers_nothing() {
        let shown = Shown::new();
        shown.report_with(&card("call-1"), RunShown::Asking, vec![card("call-2")]);
        for label in ["Run", "Decline"] {
            shown.bench.press(label);
        }
        assert!(shown.sent().is_empty());
    }

    /// sudo's password: asked for only when sudo wants it, sent with the approval once, and gone
    /// from the panel at once.
    #[test]
    fn the_password_is_asked_for_only_when_sudo_wants_it() {
        let shown = Shown::new();
        let mut asked = card("call-1");
        asked.administrator = true;
        shown.report(&asked, RunShown::Asking);
        assert!(!shown.bench.types("secret-1"), "no field before sudo asks");
        for (asks, line) in [
            (Asks::Needed, "sudo needs the password of arcnix."),
            (
                Asks::Rejected,
                "sudo did not accept that password. Nothing ran.",
            ),
        ] {
            shown.report(&asked, RunShown::Preparing);
            asked.password = asks;
            shown.report(&asked, RunShown::Asking);
            assert!(shown.has(line));
            shown.bench.press("Run as administrator");
            assert!(shown.sent().is_empty(), "not without a password");
            assert!(shown.bench.types("secret-1"));
            shown.bench.press("Run as administrator");
            shown.bench.press("Run as administrator");
            let sent = shown.sent();
            let [Command::ApproveRun(approval)] = sent.as_slice() else {
                panic!("one approval")
            };
            assert_eq!(approval.password, Some(Password::new("secret-1".into())));
            let kept = shown
                .bench
                .ui
                .state
                .with(|s| s.copilot.runs["call-1"].password.to_string());
            assert!(kept.is_empty(), "the panel keeps no copy");
        }
    }

    /// An earlier attempt with an unknown outcome blocks Run. Marking it as checked is another
    /// command, which approves nothing, and the card asks again after it.
    #[test]
    fn an_unknown_attempt_is_checked_before_and_apart_from_the_approval() {
        let shown = Shown::new();
        let mut asked = card("call-2");
        let earlier = |running| Unresolved {
            op: "op-call-1".into(),
            at: 1_797_986_398,
            running,
        };
        asked.unresolved = vec![earlier(true)];
        shown.report(&asked, RunShown::Asking);
        assert!(shown.says("may still be running"));
        assert!(!shown.bench.offers("I checked it"));
        asked.unresolved = vec![earlier(false)];
        asked.digest = "sha256:again".into();
        shown.report(&asked, RunShown::Asking);
        assert!(shown.says("It may have run."));
        shown.bench.press("Run");
        assert!(shown.sent().is_empty(), "blocked");
        shown.bench.press("I checked it");
        assert!(matches!(
            shown.sent().as_slice(),
            [Command::CheckRuns { server, ops }] if server == "server-1" && *ops == ["op-call-1"]
        ));
        asked.unresolved.clear();
        asked.digest = "sha256:checked".into();
        shown.report(&asked, RunShown::Asking);
        assert!(shown.sent().is_empty(), "it still asks");
        shown.bench.press("Run");
        assert!(matches!(
            shown.sent().as_slice(),
            [Command::ApproveRun(approval)] if approval.digest == "sha256:checked"
        ));
    }

    /// Each end says what is known and no more, with the output beside it.
    #[test]
    fn ends_and_their_output() {
        let shown = Shown::new();
        let asked = card("call-1");
        shown.report(&asked, finished(0, output("\u{1b}[32mok\u{1b}[0m\n", "")));
        assert!(shown.has("Completed") && shown.has("Exit status 0 · 1.2 s"));
        assert!(
            shown.has("ok"),
            "short output shows at once, without its colors"
        );
        assert!(!shown.has("Error output"));

        let long: String = (0..400).map(|n| format!("line {n}\n")).collect();
        let other = card("call-2");
        shown.report(&other, finished(3, output(&long, "disk full\n")));
        assert!(shown.has("Failed") && shown.has("Exit status 3 · 1.2 s"));
        assert!(!shown.says("line 399"), "long output waits");
        shown.bench.press("Show output (401 lines)");
        assert!(shown.says("line 399") && shown.has("disk full") && shown.has("Error output"));
        shown.bench.press("Hide output (401 lines)");
        assert!(!shown.says("line 399"));

        let huge = "y".repeat(OUTPUT_TAIL + 10);
        shown.report(&card("call-3"), finished(0, output(&huge, "")));
        shown.bench.press("Show output (1 line)");
        assert!(shown.has("Only the last 64 KB are kept. The first 10 bytes are left out."));

        for (why, part) in [
            (Doubt::Stopped, "may still be running"),
            (Doubt::TimedOut, "did not end within 30 s"),
            (Doubt::NoReport, "may have run in full or in part"),
            (Doubt::Conflicting, "how it ended is not known"),
        ] {
            let unknown = |checked| RunShown::Unknown {
                why,
                output: Output::default(),
                look: Look::NotYet,
                checked,
            };
            shown.report(&asked, unknown(false));
            assert!(shown.has("Outcome unknown") && shown.says(part), "{why:?}");
            assert!(!shown.has("Completed") && !shown.has("Failed"));
            shown.bench.press("I checked it");
            assert_eq!(shown.sent().len(), 1);
            shown.report(&asked, unknown(true));
            assert!(shown.has("You marked this outcome as checked."));
            assert!(!shown.bench.offers("I checked it"));
        }
        shown.report(&asked, RunShown::Running);
        shown.bench.press("Stop waiting");
        assert!(matches!(shown.sent().as_slice(), [Command::StopRun { .. }]));
    }

    /// Root is told by the effective user id, whatever the account is called, and an account nobody
    /// could check is not taken for harmless.
    #[test]
    fn a_card_warns_of_root_by_what_the_account_is() {
        let root = "Runs as root: this account can change anything on the server.";
        let sudo = "Runs as administrator (root) through sudo.";
        let unknown = "May run as root: Arcnix could not check this account's privileges.";
        for (account, privilege, administrator, line) in [
            ("ops", Privilege::Root, false, Some(root)),
            ("ops", Privilege::Root, true, Some(root)),
            ("root", Privilege::Root, false, Some(root)),
            ("deploy", Privilege::Account, false, None),
            ("deploy", Privilege::Account, true, Some(sudo)),
            ("deploy", Privilege::Unknown, true, Some(sudo)),
            ("deploy", Privilege::Unknown, false, Some(unknown)),
            ("root", Privilege::Unknown, false, Some(unknown)),
        ] {
            let shown = Shown::new();
            let mut asked = card("call-1");
            asked.account = account.into();
            (asked.privilege, asked.administrator) = (privilege, administrator);
            shown.report(&asked, RunShown::Asking);
            for text in [root, sudo, unknown] {
                let case = format!("{account} {privilege:?} {administrator}: {text}");
                assert_eq!(shown.has(text), line == Some(text), "{case}");
            }
        }
        // Once answered, the row keeps saying it.
        let shown = Shown::new();
        let mut asked = card("call-1");
        asked.privilege = Privilege::Root;
        shown.report(&asked, finished(0, Output::default()));
        assert!(shown.has("arcnix @ Test (web.example.net:22) · As root"));
    }

    /// The host and port are the approved identity's: whole however long, the default port said
    /// too, and never what the server's profile says by now.
    #[test]
    fn a_card_names_the_approved_host_and_port() {
        let long = format!("{}.example.net:2222", "a".repeat(180));
        for address in ["[2001:db8::7]:22", "web.example.net:22", long.as_str()] {
            let shown = Shown::new();
            let mut asked = card("call-1");
            asked.address = address.into();
            shown.bench.ui.state.revise(|s| {
                s.config.servers[0].host = "moved.example.net".into();
                s.config.servers[0].port = 2022;
            });
            for row in [RunShown::Asking, finished(0, Output::default())] {
                shown.report(&asked, row);
                assert!(
                    shown.says(&format!("arcnix @ Test ({address})")),
                    "{address}"
                );
                assert!(!shown.says("moved.example.net"));
            }
        }
    }

    /// Output beside an unknown outcome says it may be incomplete, folded or not and checked or
    /// not, and takes that along into a message.
    #[test]
    fn output_of_an_unknown_outcome_may_be_incomplete() {
        let warning = "This output may be incomplete: Arcnix does not know how the command ended.";
        let nothing = "No output was received. The command may still have printed some.";
        let long = "line\n".repeat(400);
        for why in [
            Doubt::Stopped,
            Doubt::TimedOut,
            Doubt::NoReport,
            Doubt::Conflicting,
        ] {
            for checked in [false, true] {
                let unknown = |output| RunShown::Unknown {
                    why,
                    output,
                    look: Look::NotYet,
                    checked,
                };
                let shown = Shown::new();
                for (id, printed) in [("call-1", "half\n"), ("call-2", long.as_str())] {
                    shown.report(&card(id), unknown(output(printed, "")));
                    assert!(shown.has(warning), "{why:?}");
                }
                shown.report(&card("call-3"), unknown(Output::default()));
                assert!(shown.has(nothing) && !shown.has(warning));
                assert!(!shown.bench.offers("Attach to message"));
            }
        }
        // A command whose whole output is known to have arrived says neither.
        let shown = Shown::new();
        for (id, output) in [
            ("call-1", output("all\n", "")),
            ("call-2", Output::default()),
        ] {
            shown.report(&card(id), finished(0, output));
            assert!(!shown.has(warning) && !shown.has(nothing));
        }

        let one = streams(&output("half\n", ""));
        assert_eq!(
            attached(&one, Coverage::Unknown),
            "[This output may be incomplete: the outcome of the command is unknown.]\n\nstdout:\nhalf"
        );
        assert_eq!(attached(&one, Coverage::Whole), "stdout:\nhalf");
        assert!(attached(&one, Coverage::Missing).starts_with("[This output may be incomplete:"));
    }

    #[test]
    fn an_attachment_names_both_streams_and_what_is_missing() {
        let huge = "y".repeat(OUTPUT_TAIL + 10);
        let text = attached(&streams(&output(&huge, "bad\n")), Coverage::Whole);
        assert!(text.starts_with("stdout: (the first 10 bytes are left out)\nyyy"));
        assert!(text.ends_with("\n\nstderr:\nbad"));
    }

    /// M3b: on this computer the card says what the command can reach and what to refuse, before
    /// anything else can be pressed, and no text speaks of a server. A server's card says none of
    /// it.
    #[test]
    fn a_card_for_this_computer_says_what_it_can_reach() {
        let shown = Shown::new();
        shown.report(&card("call-1"), RunShown::Asking);
        assert!(!shown.has(HERE_WARNING) && !shown.has(HERE_PASSWORD));

        let shown = Shown::new();
        let mut asked = card("call-1");
        asked.address = HERE.into();
        asked.privilege = Privilege::Account;
        shown.report(&asked, RunShown::Asking);
        assert!(shown.has(HERE_WARNING) && shown.has(HERE_PASSWORD));
        assert!(shown.has("arcnix · This computer · Time limit 30 s"));
        assert!(shown.bench.offers("Run") && shown.bench.offers("Decline"));
        shown.report(&asked, RunShown::Running);
        assert!(shown.has("Running on this computer."));
        assert!(!shown.bench.offers("Stop waiting"));
        shown.bench.press("Stop");
        assert!(matches!(shown.sent().as_slice(), [Command::StopRun { .. }]));
        for row in ends() {
            let line = outcome(&asked, &row).unwrap();
            assert!(!line.contains("server"), "{line}");
        }
    }

    #[test]
    fn every_command_text_is_translated() {
        let mut root = card("c");
        root.privilege = Privilege::Root;
        let mut texts: Vec<String> = [
            "Run this command?",
            "Command",
            "Runs as root: this account can change anything on the server.",
            "Runs as administrator (root) through sudo.",
            "May run as root: Arcnix could not check this account's privileges.",
            "As root",
            "As administrator",
            "This output may be incomplete: Arcnix does not know how the command ended.",
            "No output was received. The command may still have printed some.",
            "Command output (cut)",
            "Command output (may be incomplete)",
            "Command output (may be incomplete, cut)",
            "Run",
            "Run as administrator",
            "Decline",
            "Cancel",
            "Stop waiting",
            "I checked it",
            "You marked this outcome as checked.",
            "sudo password",
            "sudo needs the password of deploy.",
            "sudo did not accept that password. Nothing ran.",
            "Used once, for this command. It is not saved and never sent to the AI provider.",
            "Output",
            "Error output",
            "Copy",
            "Attach to message",
            "Show output (12 lines)",
            "Hide output (1 line)",
            "Some output may be missing: not all of it arrived.",
            "The output stays in Arcnix. The copilot only sees how the command ended.",
            "Only the last 64 KB are kept. The first 10 bytes are left out.",
            "Time limit 30 s",
            "1 line, 900 characters. Scroll to read all of it.",
            "3 lines, 5020 characters. Scroll to read all of it.",
            "Show output (1 line)",
            "This command was already sent at 2026-12-22 10:00 and may still be running. Wait for it to end, or stop waiting for it, before you run it again.",
            "This command was already sent at 2026-12-22 10:00, and its outcome is unknown. It may have run. Check the server before you run it again.",
            "Nothing runs yet. Arcnix shows you the command again, to run or decline.",
        ]
        .map(str::to_owned)
        .to_vec();
        texts.push(Source::CommandOutput.name().into());
        texts.push(super::super::copilot_panel::attachment_scope(Source::CommandOutput).into());
        texts.extend(
            [
                HERE_WARNING,
                HERE_PASSWORD,
                "This computer",
                "Stop",
                "This command was already sent at 2026-12-22 10:00, and its outcome is unknown. It may have run. Check this computer before you run it again.",
            ]
            .map(str::to_owned),
        );
        let mut here = card("c");
        here.address = HERE.into();
        use arcnix_core::automation::copilot::protected::{Data, stopped};
        let all = [
            Data::Settings,
            Data::Conversations,
            Data::Activity,
            Data::Runtime,
            Data::Program,
            Data::Unrecorded,
        ];
        for changed in 1..=all.len() {
            let text = stopped(&all[..changed]);
            let translated = translate_for(&text, SimplifiedChinese);
            assert!(
                !translated.contains(" the ") && !translated.contains("and also"),
                "{translated}"
            );
            texts.push(text);
        }
        for kind in [Kind::NoAdministrator, Kind::Busy] {
            texts.push(outcome(&here, &RunShown::NotRun(kind)).unwrap());
        }
        for shown in &ends() {
            texts.push(badge(shown, false).unwrap().into());
            texts.push(outcome(&root, shown).unwrap());
            texts.push(outcome(&here, shown).unwrap());
        }
        for text in texts {
            let translated = translate_for(&text, SimplifiedChinese);
            assert_ne!(translated, text, "{text}");
            assert!(
                !translated.contains('{') && !translated.contains("line"),
                "{translated}"
            );
        }
    }

    /// Every row a command can end in, or go through.
    fn ends() -> Vec<RunShown> {
        let mut shown = vec![
            RunShown::Preparing,
            RunShown::Running,
            finished(0, Output::default()),
            finished(1, Output::default()),
        ];
        for why in [
            Doubt::Stopped,
            Doubt::TimedOut,
            Doubt::NoReport,
            Doubt::Conflicting,
        ] {
            shown.push(RunShown::Unknown {
                why,
                output: Output::default(),
                look: Look::NotYet,
                checked: false,
            });
        }
        shown.extend(
            [
                Kind::Declined,
                Kind::Cancelled,
                Kind::Expired,
                Kind::SudoUnavailable,
                Kind::NotPermitted,
                Kind::NotConnected,
                Kind::IdentityChanged,
                Kind::NoShell,
                Kind::NotRun,
            ]
            .map(RunShown::NotRun),
        );
        shown
    }
}
