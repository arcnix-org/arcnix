//! What a command's row shows instead when it is a file edit (Octos M2c): the exact change, and
//! what became of it. The row itself, its buttons and its approval are the command's
//! (`copilot_runs.rs`).
//!
//! The diff is the approved one, made in the core from the real file: it has text the copilot never
//! saw, and stays here. All of it is in the box, wrapped and never cut.
use arcnix_core::automation::copilot::edits::{Change, Found, Line, Tag, codes, visible};
use arcnix_core::automation::copilot::executor::{Doubt, Kind, Privilege, RunCard};
use arcnix_core::automation::copilot::host::Command;
use arcnix_core::automation::copilot::worker::{Look, RunShown};

use crate::i18n::desktop as i18n;
use crate::*;

/// Said on the card: what the check does, and what it cannot do.
const CHECKS: &str = "Before saving, Arcnix checks that the file is still the version shown here. It cannot lock the file, so a change made at the same moment could be lost.";
/// Said beside it when the file is saved as root.
const ROOT_CHECKS: &str = "Permissions, owner, group, access control lists and SELinux labels are kept. If the file has hard links or anything else Arcnix cannot keep, nothing is changed.";
/// Said instead when it is not: this way there is no telling whether the file has either.
const ACCOUNT_CHECKS: &str =
    "Permissions, owner and group are kept. Hard links and access control lists are not.";
/// Said when the diff may be longer than its box.
const SCROLL: &str = "The change is longer than this box. Scroll to read all of it.";
/// The most parts one block is cut into to mark its codes: more would only slow the panel down.
const MARKS_MAX: usize = 4_000;
const LONG_LINES: usize = 12;
const LONG_CHARS: usize = 400;
const NO_BREAK: &str = "No line break at the end of the file";

/// The line that says what happened, never more certain than what is known.
pub(super) fn outcome(shown: &RunShown) -> Option<&'static str> {
    Some(match shown {
        RunShown::Asking => return None,
        RunShown::Preparing => "Checking the file on the server. Nothing was changed yet.",
        RunShown::Running => "Saving the file on the server.",
        RunShown::Saved => "The file was saved with exactly this change.",
        // Not an edit's end: the core never reports it for one.
        RunShown::Finished { .. } => "It is not known whether the change was saved.",
        RunShown::Unknown { why, .. } => match why {
            Doubt::Stopped => {
                "Arcnix stopped waiting while the file was being replaced. The change may have been saved."
            }
            Doubt::TimedOut => {
                "The server did not confirm the save in time. The change may have been saved, or may still be."
            }
            Doubt::NoReport => {
                "The server did not confirm the save before the connection ended or failed. The change may have been saved."
            }
            Doubt::Conflicting => {
                "After the save, the file was not the approved result. Something else may have changed it at the same time."
            }
            Doubt::AccessDiffers => {
                "The new content is in the file, but its permissions, owner or group are not what they were. Arcnix does not try to repair this. Check the file on the server."
            }
        },
        RunShown::NotRun(why) => match why {
            Kind::Declined => "You declined it. Nothing was changed.",
            Kind::Cancelled => "It was stopped before the file was replaced. Nothing was changed.",
            Kind::Expired | Kind::InsufficientTime => {
                "The request ran out of time. Nothing was changed."
            }
            Kind::Conflict => {
                "The file is no longer the version shown here, or is gone. Arcnix changed nothing."
            }
            Kind::NotPermitted => "The copilot cannot edit files here. Nothing was changed.",
            Kind::NotConnected | Kind::StaleRegistration => {
                "The connection, the settings or the copilot changed first. Nothing was changed."
            }
            Kind::IdentityChanged | Kind::ConfigChanged | Kind::RecipientChanged => {
                "The server or copilot settings changed. Nothing was changed."
            }
            Kind::NoFiles => {
                "This server's SSH connection offers no file access. Nothing was changed."
            }
            Kind::SudoUnavailable => {
                "This account cannot use sudo for this on the server. Nothing was changed."
            }
            Kind::NoHelper => {
                "Saving as root needs a Linux server with Python 3 in /usr/bin. Nothing was changed."
            }
            Kind::HardLinked => {
                "The file has another name (a hard link), which would keep the old content. Nothing was changed."
            }
            Kind::Attributes => {
                "The file has special permissions, attributes or flags that would be lost. Nothing was changed."
            }
            Kind::AccessNotKept => {
                "The server could not keep the file's permissions, owner or group, so Arcnix did not save. Nothing was changed."
            }
            _ => "It could not be saved. Nothing was changed.",
        },
    })
}

/// Root may save any file, and an account nobody could check is not taken for harmless.
pub(super) fn privilege_text(card: &RunCard) -> Option<&'static str> {
    match (card.privilege, card.administrator) {
        (Privilege::Root, _) => {
            Some("Saves as root: this account can change any file on the server.")
        }
        (_, true) => Some(
            "Saves as administrator (root) through sudo, which can change any file on the server, also one this account may not change.",
        ),
        (Privilege::Unknown, false) => {
            Some("May save as root: Arcnix could not check this account's privileges.")
        }
        (Privilege::Account, false) => None,
    }
}

pub(super) fn title(card: &RunCard, asking: bool) -> &'static str {
    match (asking, card.administrator) {
        (true, false) => "Save this change?",
        (true, true) => "Save this change as administrator?",
        (false, _) => "File edit",
    }
}

pub(super) fn save_label(card: &RunCard) -> &'static str {
    if card.administrator {
        "Save as administrator"
    } else {
        "Save change"
    }
}

/// The same change was sent before, and nobody knows what became of it.
pub(super) fn earlier_text(at: &str, running: bool) -> String {
    if running {
        format!(
            "This change was already sent at {at} and may still be saving. Wait for it to end, or stop it, before you save it again."
        )
    } else {
        format!(
            "This change was already sent at {at}, and its outcome is unknown. It may have been saved. Check the file before you save it again."
        )
    }
}

/// How much changes.
fn size_text(change: &Change) -> String {
    let (added, removed) = change.counts();
    format!("Lines added: {added}. Lines removed: {removed}.")
}

fn long(change: &Change) -> bool {
    let lines = || change.hunks().iter().flatten();
    let chars: usize = lines().map(|line| line.text.chars().count()).sum();
    lines().count() > LONG_LINES || chars > LONG_CHARS
}

/// Lines of one kind in a row, as one text: number, sign and line. The number is the line's in the
/// file as it is, or for an added one as it would be.
fn blocks(hunk: &[Line]) -> Vec<(Tag, String, bool)> {
    let mut blocks: Vec<(Tag, String, bool)> = Vec::new();
    for line in hunk {
        let (number, sign) = match line.tag {
            Tag::Same => (line.old, ' '),
            Tag::Removed => (line.old, '-'),
            Tag::Added => (line.new, '+'),
        };
        let text = format!("{:>5} {sign} {}", number.unwrap_or_default(), line.text);
        match blocks.last_mut() {
            Some((tag, block, unended)) if *tag == line.tag && !*unended => {
                block.push('\n');
                block.push_str(&text);
                *unended = line.unended;
            }
            _ => blocks.push((line.tag, text, line.unended)),
        }
    }
    blocks
}

/// `content` with the codes of hidden characters marked, as text of its own. Without the marks too,
/// a code reads differently from the same letters in the file ([`visible`]).
fn marked(class: &'static str, content: String) -> impl Widget {
    let parts = codes(&content);
    let coded = parts.iter().any(|(code, _)| *code);
    let spans = (coded && parts.len() <= MARKS_MAX).then(|| {
        let spans = parts.iter().map(|(code, part)| {
            text()
                .kind(TextKind::Inline)
                .selectable(true)
                .class(if *code { "copilot-diff-code" } else { "" })
                .content((*part).to_owned())
        });
        view().class(class).fill(spans.collect::<Vec<_>>())
    });
    let plain = spans.is_none();
    fragment((
        spans,
        plain.then(|| text().class(class).selectable(true).content(content)),
    ))
}

fn block(tag: Tag, content: String, unended: bool) -> impl Widget {
    let class = match tag {
        Tag::Same => "copilot-diff-lines",
        Tag::Removed => "copilot-diff-lines removed",
        Tag::Added => "copilot-diff-lines added",
    };
    fragment((
        marked(class, content),
        unended.then(|| {
            text()
                .class("copilot-diff-note")
                .content(i18n::bind(NO_BREAK))
        }),
    ))
}

/// The file, how much changes, and the whole diff in a box that scrolls.
pub(super) fn change_box(card: &RunCard, asking: bool) -> Option<impl Widget + use<>> {
    let change = card.work.change()?;
    let root = card.administrator || card.privilege == Privilege::Root;
    let hunks = change.hunks().iter().map(|hunk| {
        let blocks = blocks(hunk).into_iter();
        let blocks = blocks.map(|(tag, text, unended)| block(tag, text, unended));
        col()
            .class("copilot-diff-hunk")
            .fill(fragment(blocks.collect::<Vec<_>>()))
    });
    Some(
        col().class("copilot-run-line").fill((
            marked("copilot-edit-path", visible(change.path())),
            text()
                .class("copilot-run-long")
                .content(i18n::bind(size_text(change))),
            long(change).then(|| text().class("copilot-run-long").content(i18n::bind(SCROLL))),
            col()
                .class("copilot-diff")
                .name(i18n::bind("Changes to the file"))
                .fill(fragment(hunks.collect::<Vec<_>>())),
            asking.then(|| text().class("subtle").content(i18n::bind(CHECKS))),
            asking.then(|| {
                let kept = if root { ROOT_CHECKS } else { ACCOUNT_CHECKS };
                text().class("subtle").content(i18n::bind(kept))
            }),
        )),
    )
}

/// What the file is now, which never says what became of the edit.
fn look_text(look: Look) -> Option<&'static str> {
    Some(match look {
        Look::NotYet => return None,
        Look::Looking => "Looking at the file…",
        Look::Found(Found::Result) => {
            "The file currently matches the approved result. The earlier outcome is unknown."
        }
        Look::Found(Found::Content) => {
            "The file currently has the approved content, but its permissions, owner or group are not what they were before the edit."
        }
        Look::Found(Found::Base) => {
            "The file currently matches the version before the edit. The earlier outcome is unknown."
        }
        Look::Found(Found::Other) => {
            "The file has changed to something else. The earlier outcome is unknown."
        }
        Look::Found(Found::Unread) => {
            "The file could not be read now. The earlier outcome is unknown."
        }
    })
}

/// Beside an unknown outcome: a look at the file as it is now, as often as the person likes.
pub(super) fn look_box(ui: &Ui, card: &RunCard, look: Look) -> impl Widget + use<> {
    let (ui, call_id) = (ui.clone(), card.call_id.clone());
    col().class("copilot-run-line").fill((
        look_text(look).map(|line| {
            text()
                .class("copilot-run-outcome")
                .content(i18n::bind(line))
        }),
        (look != Look::Looking).then(|| {
            sapid::button()
                .class("button compact copilot-edit-look")
                .label(i18n::bind("Look at the file now"))
                .on_press(move || {
                    let call_id = call_id.clone();
                    ui.copilot_command(Command::InspectRun { call_id });
                })
        }),
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arcnix_core::automation::copilot::edits::{Edit, plan};
    use arcnix_core::automation::copilot::executor::{Approval, Asks, Output, Password, Work};
    use arcnix_core::automation::copilot::journal::Unresolved;
    use arcnix_core::automation::copilot::server_tools::version_token;
    use arcnix_core::config::model::Language::SimplifiedChinese;
    use arcnix_core::files::text_files::Version;
    use sha2::{Digest, Sha256};

    use super::super::copilot_runs::tests::{Shown, card};
    use super::*;
    use crate::shared::i18n::translate_for;

    const PATH: &str = "/etc/app/app.conf";

    fn change(before: &str, edits: &[(&str, &str)]) -> Work {
        let version = Version {
            hash: Sha256::digest(before.as_bytes()).into(),
            size: before.len() as u64,
            modified: Some(1),
            mode: 0o644,
            uid: Some(1000),
            gid: Some(1000),
        };
        let edits: Vec<Edit> = edits
            .iter()
            .map(|(current, replacement)| Edit {
                current: (*current).into(),
                replacement: (*replacement).into(),
            })
            .collect();
        let token = version_token(PATH, &version).unwrap();
        let change = plan(PATH, &token, &edits, before.into(), &version).unwrap();
        Work::Edit(Arc::new(change))
    }
    fn edit(call_id: &str) -> RunCard {
        let before = "# app\nport = 80\nname = one";
        let work = change(
            before,
            &[
                ("port = 80", "port = 8080\nhost = a\u{202E}b"),
                ("one", "two"),
            ],
        );
        RunCard {
            work,
            ..card(call_id)
        }
    }
    fn unknown(why: Doubt, look: Look, checked: bool) -> RunShown {
        RunShown::Unknown {
            why,
            output: Output::default(),
            look,
            checked,
        }
    }

    /// The card shows the file and every line of the change, says what the check cannot do, and
    /// does nothing by itself. Any number of presses sends one approval of exactly that card.
    #[test]
    fn a_card_shows_the_whole_change_and_approves_once() {
        let shown = Shown::new();
        let asked = edit("call-1");
        shown.report(&asked, RunShown::Asking);
        for text in [
            "Save this change?",
            PATH,
            &asked.reason,
            "Lines added: 3. Lines removed: 2.",
            "    1   # app",
            "    2 - port = 80\n    3 - name = one",
            "    2 + port = 8080\n    3 + host = a",
            "⟨U+202E⟩",
            "b\n    4 + name = two",
            NO_BREAK,
            CHECKS,
            ACCOUNT_CHECKS,
            "arcnix @ Test (web.example.net:22)",
        ] {
            assert!(shown.has(text), "{text:?} in {:#?}", shown.bench.texts());
        }
        assert!(!shown.has(SCROLL), "all of it is in view");
        assert!(!shown.has("Run this command?") && !shown.bench.offers("Run"));
        assert!(!shown.bench.html().to_lowercase().contains("autofocus"));
        assert!(shown.sent().is_empty(), "showing it does nothing");
        for _ in 0..3 {
            shown.bench.press("Save change");
        }
        shown.bench.press("Decline");
        let expected = Approval {
            call_id: "call-1".into(),
            digest: "sha256:call-1".into(),
            password: None,
        };
        let sent = shown.sent();
        assert!(
            matches!(sent.as_slice(), [Command::ApproveRun(approval)] if *approval == expected)
        );

        shown.report(&asked, RunShown::Running);
        assert!(!shown.bench.offers("Save change") && !shown.has(CHECKS));
        shown.bench.press("Stop");
        assert!(matches!(shown.sent().as_slice(), [Command::StopRun { .. }]));
        shown.report(&asked, RunShown::Saved);
        assert!(shown.has("Saved") && shown.has("The file was saved with exactly this change."));
        assert!(!shown.bench.offers("Look at the file now"));
    }

    /// A hidden character is a marked part of its own. The same letters written in the file are
    /// plain text there, and read differently even without the mark.
    #[test]
    fn a_written_code_and_a_hidden_character_look_different() {
        let shown = Shown::new();
        for (call_id, text, code, rest) in [
            ("call-1", "x\u{200B}y", "⟨U+200B⟩", "y"),
            ("call-2", "x⟨U+200B⟩y", "⟨U+27E8⟩", "U+200B⟩y"),
        ] {
            let mut asked = edit(call_id);
            asked.work = change("a\n", &[("a", text)]);
            shown.report(&asked, RunShown::Asking);
            let texts = shown.bench.texts();
            let at = texts.iter().rposition(|text| text == "    1 + x").unwrap();
            assert_eq!(texts[at + 1..at + 3], [code, rest]);
            let html = shown.bench.html();
            assert_eq!(html.matches("copilot-diff-code").count(), 1);
        }
        // Too many to mark one by one: all of them are still there, as text.
        let mut asked = edit("call-3");
        asked.work = change("a\n", &[("a", &"b\u{200B}".repeat(MARKS_MAX))]);
        shown.report(&asked, RunShown::Asking);
        let whole = format!("    1 + {}", "b⟨U+200B⟩".repeat(MARKS_MAX));
        assert!(shown.has(&whole));
    }

    /// A large change is in the card to its last line.
    #[test]
    fn a_long_change_is_never_cut() {
        let long: Vec<String> = (0..3_900).map(|n| format!("line {n}")).collect();
        let mut asked = edit("call-1");
        asked.work = change("a\n", &[("a", &long.join("\n"))]);
        let shown = Shown::new();
        shown.report(&asked, RunShown::Asking);
        assert!(shown.has("Lines added: 3900. Lines removed: 1.") && shown.has(SCROLL));
        let texts = shown.bench.texts();
        let added = texts.iter().find(|text| text.contains("+ line 0\n"));
        let added = added.unwrap();
        assert_eq!(added.lines().count(), 3_900);
        assert!(added.ends_with(" 3900 + line 3899"));
    }

    /// The new content under other permissions is not shown as saved, nor as unknown: the card says
    /// what is known, and offers no second try.
    #[test]
    fn a_save_under_other_permissions_is_no_success() {
        let shown = Shown::new();
        let asked = edit("call-1");
        shown.report(&asked, unknown(Doubt::AccessDiffers, Look::NotYet, false));
        assert!(shown.has("Permissions differ"));
        assert!(shown.says("its permissions, owner or group are not what they were"));
        assert!(!shown.has("Saved") && !shown.has("Outcome unknown"));
        assert!(!shown.bench.offers("Save change") && shown.bench.offers("I checked it"));
        shown.report(&edit("call-2"), RunShown::NotRun(Kind::AccessNotKept));
        assert!(shown.has("Not saved") && shown.says("so Arcnix did not save"));
    }

    #[test]
    fn declining_or_a_conflict_says_that_nothing_changed() {
        let shown = Shown::new();
        let asked = edit("call-1");
        shown.report(&asked, RunShown::Asking);
        shown.bench.press("Decline");
        shown.bench.press("Save change");
        assert!(matches!(
            shown.sent().as_slice(),
            [Command::Decide { allow: false, .. }]
        ));
        shown.report(&asked, RunShown::NotRun(Kind::Declined));
        assert!(shown.has("Declined") && shown.has("You declined it. Nothing was changed."));
        shown.report(&edit("call-2"), RunShown::NotRun(Kind::Conflict));
        assert!(shown.has("Not saved") && shown.says("Arcnix changed nothing."));
        assert!(!shown.bench.offers("Save change"));
    }

    /// Looking at the file says what it is now beside the unknown outcome, which stays: only "I
    /// checked it" marks it, and the same change is blocked until then.
    #[test]
    fn looking_at_the_file_leaves_the_outcome_unknown() {
        let shown = Shown::new();
        let asked = edit("call-1");
        for (look, line) in [
            (Look::NotYet, None),
            (Look::Looking, Some("Looking at the file…")),
            (
                Look::Found(Found::Result),
                Some(
                    "The file currently matches the approved result. The earlier outcome is unknown.",
                ),
            ),
            (
                Look::Found(Found::Content),
                Some(
                    "The file currently has the approved content, but its permissions, owner or group are not what they were before the edit.",
                ),
            ),
            (
                Look::Found(Found::Base),
                Some(
                    "The file currently matches the version before the edit. The earlier outcome is unknown.",
                ),
            ),
            (
                Look::Found(Found::Other),
                Some("The file has changed to something else. The earlier outcome is unknown."),
            ),
            (
                Look::Found(Found::Unread),
                Some("The file could not be read now. The earlier outcome is unknown."),
            ),
        ] {
            shown.report(&asked, unknown(Doubt::NoReport, look, false));
            assert!(shown.has("Outcome unknown") && shown.says("may have been saved"));
            assert!(line.is_none_or(|line| shown.has(line)), "{look:?}");
            assert!(!shown.has("Saved") && !shown.says("output"), "{look:?}");
            assert!(shown.bench.offers("I checked it"));
            shown.bench.press("Look at the file now");
            let sent = shown.sent();
            assert_eq!(sent.is_empty(), look == Look::Looking);
            assert!(sent.iter().all(
                |command| matches!(command, Command::InspectRun { call_id } if call_id == "call-1")
            ));
        }
        let mut again = edit("call-2");
        again.unresolved = vec![Unresolved {
            op: "op-call-1".into(),
            at: 1_797_986_398,
            running: false,
        }];
        shown.report(&again, RunShown::Asking);
        assert!(shown.says("Check the file before you save it again."));
        shown.bench.press("Save change");
        assert!(shown.sent().is_empty(), "blocked");
        shown.bench.press("I checked it");
        assert!(matches!(
            shown.sent().as_slice(),
            [Command::CheckRuns { .. }]
        ));
    }

    /// Saving as administrator is said in the title, in a line of its own and on the button. sudo's
    /// password is asked for on the same card, once for each press, and is forgotten after it.
    #[test]
    fn an_administrators_save_says_so_and_asks_for_the_password() {
        let shown = Shown::new();
        let mut asked = edit("call-1");
        asked.administrator = true;
        shown.report(&asked, RunShown::Asking);
        for text in [
            "Save this change as administrator?",
            PATH,
            ROOT_CHECKS,
            CHECKS,
        ] {
            assert!(shown.has(text), "{text}");
        }
        assert!(shown.says("Saves as administrator (root) through sudo"));
        assert!(!shown.has("Save this change?") && !shown.bench.offers("Save change"));
        assert!(!shown.bench.types("typed"), "not before sudo asks");
        shown.bench.press("Save as administrator");
        shown.bench.press("Save as administrator");
        assert_eq!(shown.sent().len(), 1);

        for (asks, line) in [
            (Asks::Needed, "sudo needs the password of arcnix."),
            (
                Asks::Rejected,
                "sudo did not accept that password. Nothing was changed.",
            ),
        ] {
            shown.report(&asked, RunShown::Preparing);
            asked.password = asks;
            shown.report(&asked, RunShown::Asking);
            assert!(shown.has(line), "{line}");
            assert!(shown.says("Used once, to save this change."));
            assert!(!shown.says("Nothing ran") && !shown.says("for this command"));
            shown.bench.press("Save as administrator");
            assert!(shown.sent().is_empty(), "it needs the password");
            assert!(shown.bench.types("typed"));
            shown.bench.press("Save as administrator");
            let sent = shown.sent();
            let [Command::ApproveRun(approval)] = sent.as_slice() else {
                panic!("{sent:?}")
            };
            assert_eq!(approval.password, Some(Password::new("typed".into())));
        }
        shown.report(&asked, RunShown::Saved);
        assert!(shown.has("arcnix @ Test (web.example.net:22) · As administrator"));
        for kind in [
            Kind::SudoUnavailable,
            Kind::NoHelper,
            Kind::HardLinked,
            Kind::Attributes,
        ] {
            shown.report(&asked, RunShown::NotRun(kind));
            assert!(shown.has("Not saved") && shown.says("Nothing was changed."));
            assert!(!shown.bench.offers("Save as administrator"), "{kind}");
        }
    }

    #[test]
    fn a_card_warns_of_root() {
        for (privilege, line) in [
            (
                Privilege::Root,
                "Saves as root: this account can change any file on the server.",
            ),
            (
                Privilege::Unknown,
                "May save as root: Arcnix could not check this account's privileges.",
            ),
        ] {
            let shown = Shown::new();
            let asked = RunCard {
                privilege,
                ..edit("call-1")
            };
            shown.report(&asked, RunShown::Asking);
            assert!(shown.has(line));
            let kept = [ROOT_CHECKS, ACCOUNT_CHECKS].map(|line| shown.has(line));
            let root = privilege == Privilege::Root;
            assert_eq!(kept, [root, !root]);
        }
    }

    #[test]
    fn every_edit_text_is_translated() {
        let mut texts: Vec<String> = [
            "Save this change?",
            "File edit",
            "Save change",
            "Stop",
            "Saved",
            "Saving…",
            "Not saved",
            "Permissions differ",
            "Changes to the file",
            "Look at the file now",
            "Asking to change a file…",
            "Nothing is changed yet. Arcnix shows you the change again, to save or decline.",
            "Save this change as administrator?",
            "Save as administrator",
            "sudo did not accept that password. Nothing was changed.",
            "Used once, to save this change. It is not saved and never sent to the AI provider.",
            CHECKS,
            ROOT_CHECKS,
            ACCOUNT_CHECKS,
            SCROLL,
            NO_BREAK,
        ]
        .map(str::to_owned)
        .to_vec();
        let Work::Edit(change) = edit("c").work else {
            unreachable!()
        };
        texts.push(size_text(&change));
        texts.extend([true, false].map(|running| earlier_text("2026-12-22 10:00", running)));
        for privilege in [Privilege::Root, Privilege::Unknown] {
            let asked = RunCard {
                privilege,
                ..edit("c")
            };
            texts.push(privilege_text(&asked).unwrap().into());
        }
        let mut asked = edit("c");
        asked.administrator = true;
        texts.push(privilege_text(&asked).unwrap().into());
        let looks = [
            Found::Result,
            Found::Content,
            Found::Base,
            Found::Other,
            Found::Unread,
        ]
        .map(Look::Found);
        let looks = looks.into_iter().chain([Look::Looking]);
        texts.extend(looks.map(|look| look_text(look).unwrap().to_owned()));
        let mut rows = vec![RunShown::Preparing, RunShown::Running, RunShown::Saved];
        rows.extend(
            [
                Doubt::Stopped,
                Doubt::TimedOut,
                Doubt::NoReport,
                Doubt::Conflicting,
                Doubt::AccessDiffers,
            ]
            .map(|why| unknown(why, Look::NotYet, false)),
        );
        rows.extend(
            [
                Kind::Declined,
                Kind::Cancelled,
                Kind::Expired,
                Kind::Conflict,
                Kind::NotPermitted,
                Kind::NotConnected,
                Kind::IdentityChanged,
                Kind::NoFiles,
                Kind::NotSaved,
                Kind::AccessNotKept,
                Kind::SudoUnavailable,
                Kind::NoHelper,
                Kind::HardLinked,
                Kind::Attributes,
            ]
            .map(RunShown::NotRun),
        );
        texts.extend(rows.iter().map(|row| outcome(row).unwrap().to_owned()));
        for text in texts {
            let translated = translate_for(&text, SimplifiedChinese);
            assert_ne!(translated, text, "{text}");
            assert!(!translated.contains('{'), "{translated}");
        }
    }
}
