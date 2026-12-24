//! Delete all copilot data, in Settings → Copilot (design: Retention and deletion). It is the only
//! way to delete conversations: the runtime cannot delete a single one completely (decision 7).
//!
//! The runtime has to be stopped, and no other window may use the folders. So a running copilot
//! thread ends first, and [`delete`] then takes the lifecycle lock itself.
use std::path::Path;

use anyhow::{Context, bail};
use arcnix_core::automation::copilot::runtime::{Layout, Owner};
use glory::prelude::*;

use super::copilot_panel::{Panel, Phase};
use super::copilot_thread::Input;
use crate::*;

/// What the button says before it deletes anything.
const ASK: &str = "This deletes every copilot conversation on this computer, for all servers, with their history and the copilot's records. It cannot be undone. A reply under way stops. The downloaded runtime, your settings and your API key stay.";

/// Deletes everything the copilot keeps in `base`, except the installed runtime and a safety stop,
/// which ends only through Restart. Nothing is deleted while a runtime or another window uses it.
pub(super) fn delete(base: &Path) -> Result<(), String> {
    let run = || {
        let Some(layout) =
            Layout::for_deletion(base).context("Cannot verify the copilot data folder")?
        else {
            return Ok(());
        };
        let Some(owner) = Owner::acquire(&layout)? else {
            bail!(
                "The copilot's data is in use, probably by another Arcnix window. Close that window and try again."
            );
        };
        #[cfg(unix)]
        let sockets = arcnix_core::automation::copilot::runtime::runtime_dir().ok();
        #[cfg(not(unix))]
        let sockets: Option<std::path::PathBuf> = None;
        owner
            .delete_all(sockets.as_deref())
            .context("Not everything was deleted. Try again")
    };
    run().map_err(|error| format!("{error:#}"))
}

/// Records how deleting ended. When it ended the copilot's thread, nothing of the runtime is left
/// to show; its panels close, and opening one starts it again.
pub(super) fn deleted(s: &mut State, result: Result<(), String>) {
    s.copilot.deleting = false;
    let ended = s.copilot.commands.take().is_some();
    if ended {
        s.copilot.phase = Phase::Stopped;
        s.copilot.destination = None;
        s.copilot.connections.clear();
        s.copilot.views = Default::default();
        s.copilot.runs.clear();
        s.copilot.commands_error = None;
    }
    let gone = result.is_ok();
    if gone {
        s.copilot.log = None;
    }
    let parked = s
        .parked
        .values_mut()
        .map(|session| &mut session.copilot_panel);
    for panel in std::iter::once(&mut s.copilot_panel).chain(parked) {
        // A late answer to what an earlier panel asked is not this one's.
        let revision = panel.revision + 1;
        if gone {
            *panel = Panel {
                revision,
                ..Panel::default()
            };
        } else if ended {
            panel.open = false;
            panel.conversation = None;
            panel.history = None;
            panel.listing = false;
            panel.selecting = false;
            panel.resumed = false;
            panel.revision = revision;
        }
    }
    s.settings
        .assistant
        .say(result.map(|()| "All copilot data was deleted.".into()));
}

/// Whether the button can be pressed: not while a start decides whether there is a thread to end.
fn ready(s: &State) -> bool {
    !s.copilot.deleting && s.copilot.phase != Phase::Starting
}

impl Ui {
    /// The person confirmed.
    fn delete_copilot_data(&self) {
        let Some(commands) = self.state.revise(|s| {
            s.settings.assistant.deletes = false;
            ready(s).then(|| {
                s.copilot.deleting = true;
                s.settings.assistant.say(Ok("Deleting…".into()));
                s.copilot.commands.clone()
            })
        }) else {
            return;
        };
        if commands.is_some_and(|commands| commands.send(Input::DeleteAll).is_ok()) {
            return;
        }
        let base = self
            .store
            .local_data_root()
            .map(|root| root.join("apps/octos"));
        self.assistant_request(move || delete(&base?).map_err(anyhow::Error::msg), deleted);
    }
}

/// The button, and its question once pressed.
pub(super) fn delete_control(ui: &Ui) -> impl Widget + use<> {
    let state = ui.state;
    let (ask, asked) = (ui.clone(), ui.clone());
    fragment((
        when(state.map(|s| !s.settings.assistant.deletes), move || {
            let ui = ask.clone();
            row().class("choice-list").fill(
                sapid::button()
                    .class("button")
                    .label(i18n::bind("Delete all copilot data"))
                    .enabled(state.map(ready))
                    .on_press(move || ui.state.revise(|s| s.settings.assistant.deletes = true)),
            )
        }),
        when(state.map(|s| s.settings.assistant.deletes), move || {
            let (yes, no) = (asked.clone(), asked.clone());
            col().class("preferences-stack").fill((
                text().class("subtle").content(i18n::bind(ASK)),
                row().class("choice-list").fill((
                    sapid::button()
                        .class("button danger")
                        .label(i18n::bind("Delete everything"))
                        .enabled(state.map(ready))
                        .on_press(move || yes.delete_copilot_data()),
                    sapid::button()
                        .class("button")
                        .label(i18n::bind("Cancel"))
                        .on_press(move || {
                            no.state.revise(|s| s.settings.assistant.deletes = false)
                        }),
                )),
            ))
        }),
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, mpsc};

    use super::*;
    use crate::automation::copilot_panel::View;
    use crate::automation::copilot_panel::tests::Bench;

    const PRIVATE: &str = "made-up conversation";

    /// A folder as a used copilot leaves it.
    fn used(base: &Path) -> Layout {
        let layout = Layout::open(base).unwrap();
        for (folder, name) in [
            (layout.runtime(), "bin"),
            (layout.data_dir(), "ledger"),
            (layout.journal(), "commands.jsonl"),
            (layout.logs(), "octos.stderr.log"),
        ] {
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(name), PRIVATE).unwrap();
        }
        std::fs::write(base.join("conversations.json"), PRIVATE).unwrap();
        layout
    }

    fn left(base: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(base).unwrap();
        let mut names: Vec<_> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| !name.ends_with(".lock"))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn everything_but_the_runtime_is_deleted() {
        let folder = tempfile::tempdir().unwrap();
        let base = folder.path().join("apps/octos");
        delete(&base).unwrap();
        assert!(!base.exists(), "nothing to delete makes nothing");
        used(&base);
        delete(&base).unwrap();
        assert_eq!(left(&base), ["runtime"]);
    }

    #[test]
    fn nothing_is_deleted_while_it_is_in_use() {
        let folder = tempfile::tempdir().unwrap();
        let base = folder.path().join("apps/octos");
        let layout = used(&base);
        let before = left(&base);
        let owner = Owner::acquire(&layout).unwrap().unwrap();
        assert!(delete(&base).unwrap_err().contains("in use"));
        assert_eq!(left(&base), before);
        drop(owner);
        delete(&base).unwrap();
        assert_eq!(left(&base), ["runtime"]);
    }

    #[test]
    fn unexpected_folders_and_entries_are_left_intact() {
        let folder = tempfile::tempdir().unwrap();
        used(folder.path());
        assert!(delete(folder.path()).is_err());
        assert!(folder.path().join("conversations.json").exists());
        let base = folder.path().join("apps/octos");
        used(&base);
        std::fs::write(base.join("personal.txt"), "keep").unwrap();
        let before = left(&base);
        assert!(delete(&base).is_err());
        assert_eq!(left(&base), before);
    }

    #[cfg(unix)]
    #[test]
    fn deleting_never_follows_redirected_data_folders() {
        use std::os::unix::fs::symlink;
        for part in ["apps", "apps/octos", "apps/octos/state"] {
            let folder = tempfile::tempdir().unwrap();
            let outside = folder.path().join("other/apps/octos");
            used(&outside);
            let link = folder.path().join(part);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            let target = if part == "apps" {
                outside.parent().unwrap()
            } else {
                &outside
            };
            symlink(target, &link).unwrap();
            assert!(delete(&folder.path().join("apps/octos")).is_err(), "{part}");
            assert!(outside.join("conversations.json").exists());
            assert!(!outside.join("lifecycle.lock").exists());
        }
    }

    /// Only Restart ends a safety stop. A build without commands on this Mac never shows one, so
    /// it must not keep the rest from being deleted either.
    #[test]
    fn a_safety_stop_outlives_the_data() {
        let folder = tempfile::tempdir().unwrap();
        let base = folder.path().join("apps/octos");
        let layout = used(&base);
        std::fs::write(layout.safety_stop(), "[]").unwrap();
        delete(&base).unwrap();
        assert_eq!(left(&base), ["runtime", "safety-stop.json"]);
        assert_eq!(std::fs::read(layout.safety_stop()).unwrap(), b"[]");
    }

    fn state_in_use() -> (State, mpsc::Receiver<Input>) {
        let mut s = State::new(Default::default(), String::new(), String::new());
        let (sender, inputs) = mpsc::channel();
        s.copilot.commands = Some(sender);
        s.copilot.phase = Phase::Running;
        s.copilot.deleting = true;
        s.copilot.views = Arc::new(HashMap::from([("S1".into(), View::default())]));
        s.copilot_panel.open = true;
        s.copilot_panel.conversation = Some("S1".into());
        s.copilot_panel.composer = PRIVATE.into();
        s.copilot_panel.revision = 4;
        (s, inputs)
    }

    #[test]
    fn nothing_of_it_stays_on_screen() {
        let (mut s, _inputs) = state_in_use();
        deleted(&mut s, Ok(()));
        assert!(s.copilot.views.is_empty() && s.copilot.commands.is_none());
        assert!(!s.copilot_panel.open && s.copilot_panel.conversation.is_none());
        assert!(s.copilot_panel.composer.is_empty());
        assert_eq!(s.copilot_panel.revision, 5);
        assert!(!s.copilot.deleting && s.copilot.phase == Phase::Stopped);
    }

    /// The copilot's thread ended for it: opening the panel has to start and resume again.
    #[test]
    fn a_failure_loses_nothing_the_person_wrote() {
        let (mut s, _inputs) = state_in_use();
        s.copilot_panel.resumed = true;
        deleted(&mut s, Err("no".into()));
        assert_eq!(s.copilot_panel.composer, PRIVATE);
        assert!(!s.copilot_panel.open && !s.copilot_panel.resumed);
        assert!(s.copilot.commands.is_none() && !s.copilot.deleting);

        // Another window's copilot: there was no thread here, and nothing changes.
        let (mut s, _inputs) = state_in_use();
        s.copilot.commands = None;
        s.copilot.phase = Phase::Elsewhere;
        deleted(&mut s, Err("in use".into()));
        assert!(s.copilot_panel.open && s.copilot.phase == Phase::Elsewhere);
    }

    #[test]
    fn it_is_deleted_only_after_the_question() {
        let bench = Bench::showing(|ui| delete_control(&ui));
        let (sender, inputs) = mpsc::channel();
        bench.ui.state.revise(|s| s.copilot.commands = Some(sender));
        bench.press("Delete all copilot data");
        assert!(bench.texts().iter().any(|text| text == ASK));
        assert!(inputs.try_recv().is_err());
        bench.press("Cancel");
        assert!(!bench.offers("Delete everything"));
        assert!(inputs.try_recv().is_err());

        bench.press("Delete all copilot data");
        bench.press("Delete everything");
        assert!(matches!(inputs.try_recv(), Ok(Input::DeleteAll)));
        // Not twice.
        assert!(!bench.offers("Delete all copilot data"));
        assert!(inputs.try_recv().is_err());
        bench.ui.state.revise(|s| deleted(s, Ok(())));
        assert!(bench.offers("Delete all copilot data"));
        bench.ui.state.revise(|s| s.copilot.phase = Phase::Starting);
        assert!(!bench.offers("Delete all copilot data"));
    }

    #[test]
    fn nothing_starts_while_it_is_deleted() {
        let bench = Bench::showing(|ui| delete_control(&ui));
        bench.ui.state.revise(|s| {
            s.copilot.phase = Phase::Stopped;
            s.copilot.deleting = true;
        });
        bench.ui.start_copilot();
        assert!(bench.ui.state.with(|s| s.copilot.phase == Phase::Stopped));
        assert!(bench.ui.state.with(|s| s.copilot.commands.is_none()));
    }
}
