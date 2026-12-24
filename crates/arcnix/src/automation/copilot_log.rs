//! The activity log (Octos M2d): what the copilot asked to do on this server, or this computer
//! (M3b), in the last days and how each ended, from Arcnix's own execution journal.
//!
//! The journal keeps no command, path, content, output, reason or password, so none can show here.
//! The log follows the server's identity, needs no connection, and offers nothing to approve, run
//! or repeat.
use arcnix_core::automation::copilot::executor::Privilege;
use arcnix_core::automation::copilot::journal::{Logged, State as Journaled, Work};
use arcnix_core::automation::copilot::locals::Place;

use super::copilot_local::place;
use super::copilot_runs::finish_text;
use crate::i18n::desktop as i18n;
use crate::*;

const ABOUT: &str = "What the copilot asked to do on this server in the last 7 days. Arcnix keeps when it asked, when you approved it and how it ended, never the command, file, content or output.";
const EMPTY: &str = "Nothing in the last 7 days. If this server's address, account or host key changed, what came before is not shown.";
const SENT: &str = "Sent to the server. No result yet.";
const NOT_YET: &str = "The activity log shows once the copilot has started.";

/// Whether this build lets the copilot ask for anything the journal records at `place`. In a WSL
/// distribution nothing ever is.
pub(super) const fn available(place: Place) -> bool {
    match place {
        Place::Server => super::COPILOT_COMMANDS || super::COPILOT_EDITS,
        Place::Computer => super::COPILOT_LOCAL_COMMANDS,
        Place::Wsl => false,
    }
}

/// `text`, written about a server, for `place` (an English source string or template).
fn about(place: Place, text: &str) -> String {
    match (place, text) {
        (Place::Server, _) => text.to_owned(),
        // This computer has no address or host key that could change.
        (_, EMPTY) => "Nothing in the last 7 days.".to_owned(),
        (_, SENT) => "Running, or about to. No result yet.".to_owned(),
        _ => place.says(text),
    }
}

/// The selected server's operations, newest first; `None` before the copilot's thread reported any
/// log.
fn logged(s: &State) -> Option<Vec<Logged>> {
    let log = s.copilot.log.as_ref()?;
    let identity = super::copilot_local::selected(s).map(|target| target.identity);
    Some(
        identity
            .and_then(|identity| log.get(identity.as_str()).cloned())
            .unwrap_or_default(),
    )
}

/// The line in place of a list (an English source string).
fn placeholder(s: &State) -> Option<&'static str> {
    match logged(s) {
        // Why there is no journal is said above it.
        None if s.copilot.commands_error.is_some() => None,
        None => Some(NOT_YET),
        Some(operations) => operations.is_empty().then_some(EMPTY),
    }
}

fn title(logged: &Logged) -> String {
    let work = i18n::translate(match logged.work {
        Some(Work::Command) => "Command",
        Some(Work::Edit) => "File edit",
        None => "Command or file edit",
    });
    match role(logged) {
        Some(role) => format!("{work} · {}", i18n::translate(role)),
        None => work,
    }
}

/// Root, however it comes about, as its card said it (`copilot_runs::privilege_text`). An account
/// that may be root is never listed as if it were known not to be.
fn role(logged: &Logged) -> Option<&'static str> {
    match (logged.privilege, logged.administrator) {
        (Some(Privilege::Root), _) => Some("As root"),
        (_, true) => Some("As administrator"),
        (Some(Privilege::Unknown), false) => Some("Privileges unknown, possibly root"),
        (None, false) => Some("Privileges not recorded"),
        (Some(Privilege::Account), false) => None,
    }
}

fn times(logged: &Logged) -> String {
    let at = |seconds| crate::shared::formatting::timestamp(Some(seconds));
    let mut line = i18n::translate(&format!("Asked {}", at(logged.asked)));
    if let Some(approved) = logged.approved {
        let approved = i18n::translate(&format!("Approved {}", at(approved)));
        line.push_str(&format!(" · {approved}"));
    }
    if logged.state == Journaled::Checked {
        let checked = i18n::translate(&format!("Checked {}", at(logged.at)));
        line.push_str(&format!(" · {checked}"));
    }
    line
}

/// How it ended, never more certain than the journal is (an English source string or template).
fn outcome(logged: &Logged) -> String {
    let edit = logged.work == Some(Work::Edit);
    match logged.state {
        Journaled::Prepared => "Waiting for your approval.",
        Journaled::Approved => "Approved. Nothing was sent yet.",
        Journaled::Dispatching | Journaled::Started => SENT,
        Journaled::Finished(finish) => return finish_text(&finish),
        Journaled::Applied => "Saved.",
        Journaled::Unchanged => "Not saved. The file was not changed.",
        Journaled::Cancelled => match (logged.approved.is_some(), edit) {
            (false, false) => "Not approved. Nothing ran.",
            (false, true) => "Not approved. Nothing was changed.",
            (true, false) => "Approved, but never sent. Nothing ran.",
            (true, true) => "Approved, but never sent. Nothing was changed.",
        },
        Journaled::Unknown => {
            "Outcome unknown. It may have taken effect in full or in part. Check it on the server."
        }
        Journaled::Checked => "The outcome was never reported. You marked it as checked.",
    }
    .to_owned()
}

fn row_of(logged: &Logged, place: Place) -> impl Widget + use<> {
    let class = if logged.state.unresolved() {
        "copilot-log-item unknown"
    } else {
        "copilot-log-item"
    };
    col().class(class).fill((
        text().class("copilot-log-title").content(title(logged)),
        text().content(i18n::translate(&about(place, &outcome(logged)))),
        text()
            .class("copilot-log-times subtle")
            .content(times(logged)),
    ))
}

impl Ui {
    pub(super) fn copilot_log(&self) {
        self.state.revise(|s| {
            let panel = &mut s.copilot_panel;
            panel.log = !panel.log;
            // One list at a time, also when History's answer is still on its way.
            panel.history = None;
            panel.listing = false;
        });
    }
}

pub(super) fn log_widget(ui: Ui) -> impl Widget {
    let state = ui.state;
    col()
        .class("copilot-history copilot-log")
        .name(i18n::bind("Activity log"))
        .fill((
            row().class("copilot-history-header").fill((
                text()
                    .class("copilot-history-heading")
                    .content(i18n::bind("Activity log")),
                icon_action("Close activity log", Icon::Close)
                    .class("icon-button")
                    .on_press(move || ui.copilot_log()),
            )),
            text()
                .class("subtle")
                .content(i18n::bind(state.map(|s| about(place(s), ABOUT)))),
            when(state.map(|s| placeholder(s).is_some()), move || {
                text().class("subtle").content(i18n::bind(
                    state.map(|s| about(place(s), placeholder(s).unwrap_or_default())),
                ))
            }),
            each(state.map(|s| {
                let place = place(s);
                let logged = logged(s).unwrap_or_default().into_iter();
                logged.map(|logged| (logged, place)).collect::<Vec<_>>()
            }))
            // A row is made anew when what it says changes.
            .key(|row| format!("{row:?}"))
            .children(|item| {
                let (logged, place) = item.value.get();
                row_of(&logged, place)
            }),
        ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use arcnix_core::automation::copilot::journal::{Finish, Log};

    use super::super::copilot_panel::tests::Bench;
    use super::*;

    fn entry(op: &str, work: Work, state: Journaled) -> Logged {
        Logged {
            op: op.into(),
            work: Some(work),
            administrator: false,
            privilege: Some(Privilege::Account),
            state,
            asked: 1_800_000_000,
            approved: Some(1_800_000_005),
            at: 1_800_000_009,
        }
    }

    fn report(bench: &Bench, server: &str, entries: Vec<Logged>) {
        let log = Log::from([(server.to_owned(), entries)]);
        bench.ui.state.revise(|s| {
            super::super::copilot_thread::apply(s, super::super::copilot_thread::Report::Log(log));
        });
    }

    fn identity(bench: &Bench) -> String {
        bench.ui.state.with(|s| {
            let identity = arcnix_core::automation::copilot::servers::identity(
                &s.config,
                &s.config.servers[0],
            );
            identity.unwrap().as_str().to_owned()
        })
    }

    /// M3b: the button is there where the build lets the copilot ask for something the log records,
    /// and never in WSL.
    #[test]
    fn the_log_is_offered_where_something_can_be_recorded() {
        assert_eq!(
            [Place::Server, Place::Computer, Place::Wsl].map(available),
            [
                super::super::COPILOT_COMMANDS || super::super::COPILOT_EDITS,
                super::super::COPILOT_LOCAL_COMMANDS,
                false
            ]
        );
    }

    /// The log shows this server's operations only, follows each as it goes on, and offers nothing
    /// but closing it. A server that became another one shows none of them.
    #[test]
    fn the_log_shows_the_selected_servers_operations() {
        let bench = Bench::new();
        bench.ui.copilot_log();
        let has = |text: &str| bench.texts().iter().any(|shown| shown == text);
        assert!(has("Activity log") && has(ABOUT) && has(NOT_YET));
        report(
            &bench,
            "another server",
            vec![entry("1", Work::Command, Journaled::Unknown)],
        );
        assert!(has(EMPTY) && !has("Command"));

        let server = identity(&bench);
        report(
            &bench,
            &server,
            vec![entry("1", Work::Command, Journaled::Started)],
        );
        assert!(!has(EMPTY) && has("Command") && has("Sent to the server. No result yet."));
        let finish = Finish {
            exit_code: 3,
            duration_ms: 1_500,
            stdout_bytes: 0,
            stderr_bytes: 0,
            complete: true,
        };
        let mut edit = entry("2", Work::Edit, Journaled::Applied);
        edit.administrator = true;
        let finished = entry("1", Work::Command, Journaled::Finished(finish));
        report(&bench, &server, vec![edit, finished]);
        assert!(has("File edit · As administrator") && has("Saved."));
        assert!(has("Exit status 3 · 1.5 s") && !has("Sent to the server. No result yet."));
        for button in ["Run", "Save", "Decline", "Run as administrator"] {
            assert!(!bench.offers(button), "{button}");
        }

        // Another account is another server to the copilot.
        bench
            .ui
            .state
            .revise(|s| s.config.servers[0].username = "other".into());
        assert!(has(EMPTY) && !has("Saved."));
        bench.press("Close activity log");
        assert!(!has(ABOUT));
    }

    /// The log says who it was as whenever that is or may be root, with a direct root account and
    /// an unknown one told apart from sudo and from an earlier version's records.
    #[test]
    fn root_is_never_left_out() {
        let bench = Bench::new();
        bench.ui.copilot_log();
        let server = identity(&bench);
        let (root, sudo) = ("As root", "As administrator");
        let (unknown, unrecorded) = (
            "Privileges unknown, possibly root",
            "Privileges not recorded",
        );
        for (privilege, administrator, said) in [
            (Some(Privilege::Account), false, None),
            (Some(Privilege::Account), true, Some(sudo)),
            (Some(Privilege::Root), false, Some(root)),
            (Some(Privilege::Root), true, Some(root)),
            (Some(Privilege::Unknown), false, Some(unknown)),
            (Some(Privilege::Unknown), true, Some(sudo)),
            (None, false, Some(unrecorded)),
            (None, true, Some(sudo)),
        ] {
            let mut logged = entry("1", Work::Command, Journaled::Applied);
            (logged.privilege, logged.administrator) = (privilege, administrator);
            report(&bench, &server, vec![logged]);
            let title = said.map_or("Command".to_owned(), |said| format!("Command · {said}"));
            assert!(bench.texts().contains(&title), "{title}");
        }
        for text in [root, sudo, unknown, unrecorded] {
            let chinese = crate::i18n::translate_for(text, Language::SimplifiedChinese);
            assert_ne!(chinese, text, "not translated");
        }
    }

    /// Opening the log does not hide a card that waits, and one list shows at a time.
    #[test]
    fn the_log_takes_the_place_of_the_conversation_only() {
        let bench = Bench::new();
        bench
            .ui
            .state
            .revise(|s| s.copilot_panel.history = Some(Vec::new()));
        bench.ui.copilot_log();
        bench.ui.state.with(|s| {
            assert!(s.copilot_panel.log && s.copilot_panel.history.is_none());
        });
        bench
            .ui
            .state
            .revise(|s| s.copilot_panel.new_conversation());
        bench.ui.state.with(|s| assert!(!s.copilot_panel.log));
        assert_eq!(bench.offers("Activity log"), available(Place::Server));
    }

    /// History's answer may come after the person opened the log instead, or closed that again: it
    /// shows only while History is what they last asked for.
    #[test]
    fn a_late_history_never_shows_beside_the_log() {
        use super::super::copilot_thread::{Report, apply};
        let bench = Bench::new();
        let panel = |read: fn(&copilot_panel::Panel) -> (bool, bool)| {
            bench.ui.state.with(|s| read(&s.copilot_panel))
        };
        let shown = || panel(|panel| (panel.history.is_some(), panel.log));
        let answer = || {
            bench.ui.state.revise(|s| {
                let (server, revision) = (s.selected.clone().unwrap(), s.copilot_panel.revision);
                let listed = Vec::new();
                apply(
                    s,
                    Report::History {
                        server,
                        revision,
                        listed,
                    },
                );
            });
        };
        bench.press("History");
        bench.ui.copilot_log();
        answer();
        assert_eq!(shown(), (false, true), "the log stays alone");
        assert!(bench.texts().iter().any(|text| text == ABOUT));
        bench.ui.copilot_log();
        answer();
        assert_eq!(shown(), (false, false), "closing the log asks for nothing");

        bench.ui.copilot_log();
        bench.press("History");
        assert_eq!(shown(), (false, false));
        answer();
        assert_eq!(shown(), (true, false));
        bench.press("History");
        answer();
        assert_eq!(shown(), (false, false), "closed History stays closed");
    }

    /// What it says is never more certain than the journal, and what was not sent says so.
    #[test]
    fn every_state_has_its_own_words() {
        let mut seen = HashMap::new();
        for state in [
            Journaled::Prepared,
            Journaled::Approved,
            Journaled::Started,
            Journaled::Applied,
            Journaled::Unchanged,
            Journaled::Cancelled,
            Journaled::Unknown,
            Journaled::Checked,
        ] {
            for work in [Work::Command, Work::Edit] {
                for approved in [None, Some(5)] {
                    let mut logged = entry("1", work, state);
                    logged.approved = approved;
                    let said = outcome(&logged);
                    for place in [Place::Server, Place::Computer] {
                        let said = about(place, &said);
                        let chinese =
                            crate::i18n::translate_for(&said, Language::SimplifiedChinese);
                        assert_ne!(chinese, said, "not translated");
                        assert!(place == Place::Server || !said.contains("server"), "{said}");
                    }
                    if let Some(earlier) = seen.insert(said.clone(), state) {
                        assert_eq!(earlier, state, "{said}");
                    }
                }
            }
        }
        let here = [ABOUT, EMPTY].map(|text| about(Place::Computer, text));
        assert!(here.iter().all(|text| !text.contains("server")));
        for text in [
            &here[0],
            &here[1],
            ABOUT,
            EMPTY,
            NOT_YET,
            "Activity log",
            "Close activity log",
            "Asked 1",
            "Approved 1",
            "Checked 1",
            "Command or file edit",
        ] {
            assert_ne!(
                crate::i18n::translate_for(text, Language::SimplifiedChinese),
                text
            );
        }
    }
}
