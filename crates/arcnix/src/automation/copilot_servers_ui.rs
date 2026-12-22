//! A server's copilot settings, in its editor's Copilot tab (design: Per-server permissions). Only
//! builds with the copilot preview show the tab.
//!
//! The settings belong to the server identity the editor's fields make, with the host key Arcnix
//! trusts for that address. Without a trusted key there is no identity yet, and nothing can be set.
//! Editing the address or account makes another identity, whose settings start at the defaults.
//! Saving copilot settings alone keeps the server connected, like its labels.
use arcnix_core::automation::copilot::servers::{
    Identity, Level, Permission, identity, permission, set_permission,
};

use crate::*;

/// The identity the editor's fields make, if Arcnix trusts a host key for that address.
fn editor_identity(s: &State) -> Option<Identity> {
    identity(&s.config, &s.editor)
}

/// The copilot settings that hold for the edited profile, or `None` without an identity.
fn editor_permission(s: &State) -> Option<Permission> {
    editor_identity(s).map(|identity| permission(&s.editor, &identity))
}

/// The levels, the same in every build: task proposals (M2a) have none of their own.
const LEVELS: [(Level, &str); 3] = [
    (Level::Off, "Off"),
    (Level::MetadataOnly, "Metadata only"),
    (Level::AskBeforeContent, "Ask before reading content"),
];

/// Changes the edited profile's copilot settings, for the identity its fields make. Without an
/// identity nothing changes, and `false` says so.
fn change_editor_permission(s: &mut State, change: impl FnOnce(&mut Permission)) -> bool {
    let Some(identity) = editor_identity(s) else {
        return false;
    };
    let mut now = permission(&s.editor, &identity);
    change(&mut now);
    set_permission(&mut s.editor, &identity, now);
    true
}

/// What the copilot may do on the server, as the registered tools say (slice 5 review 3): folder
/// listings are metadata only while names and paths are sent, and ask first otherwise. `tasks` is
/// the build's gate for task proposals (M2a).
fn level_note(permission: Permission, tasks: bool) -> &'static str {
    let proposes = permission.proposes_tasks(tasks);
    match (permission.level, permission.send_names) {
        (Level::Off, _) => "The copilot has no tools on this server.",
        (Level::MetadataOnly, true) => {
            "The copilot can look up processes, services, disks and folder listings, and suggest commands for you to run. It cannot read logs, files or terminal output."
        }
        (Level::MetadataOnly, false) => {
            "The copilot can look up processes, services and disks, and suggest commands for you to run. It cannot list folders or read logs, files or terminal output."
        }
        (Level::AskBeforeContent, true) if proposes => {
            "The copilot can look up processes, services, disks and folder listings, suggest commands, and ask to read logs, files and terminal output, each shown to you first. It can also prepare tasks for you to review in the task dialog. It cannot run them: nothing runs until you start a task yourself."
        }
        (Level::AskBeforeContent, false) if proposes => {
            "The copilot can look up processes, services and disks, suggest commands, and ask to list folders or read logs, files and terminal output, each shown to you first. It can also prepare tasks for you to review in the task dialog. It cannot run them: nothing runs until you start a task yourself."
        }
        (Level::AskBeforeContent, true) => {
            "The copilot can look up processes, services, disks and folder listings, suggest commands, and ask to read logs, files and terminal output. Each one is shown to you first and sent only if you allow it."
        }
        (Level::AskBeforeContent, false) => {
            "The copilot can look up processes, services and disks, suggest commands, and ask to list folders or read logs, files and terminal output. Each one is shown to you first and sent only if you allow it."
        }
    }
}

pub(crate) fn editor_tab(ui: Ui) -> impl Widget {
    let state = ui.state;
    let names = ui.clone();
    col()
        .class(state.map(|s| {
            if s.server_editor_tab == 4 {
                "form-stack"
            } else {
                "hidden"
            }
            .to_owned()
        }))
        .fill((
            text().class("section-title").content(i18n::bind("Copilot")),
            when(state.map(|s| editor_identity(s).is_none()), || {
                text().class("subtle").content(i18n::bind(
                    "Connect to this server once so Arcnix can verify its host key. Then you can choose its copilot settings.",
                ))
            }),
            row()
                .class("preference-select-row preference-item")
                .fill((
                    text().content(i18n::bind("Copilot access")),
                    settings::select_control(
                        &ui,
                        false,
                        ("Copilot access", settings::ControlStyle::Dropdown),
                        LEVELS.to_vec(),
                        |s| editor_permission(s).unwrap_or_default().level,
                        |s| editor_identity(s).is_some(),
                        |ui, level| {
                            ui.state
                                .revise(|s| change_editor_permission(s, |p| p.level = level));
                        },
                    ),
                )),
            text().class("subtle").content(i18n::bind(
                state.map(|s| {
                    level_note(editor_permission(s).unwrap_or_default(), super::COPILOT_TASKS)
                        .to_owned()
                }),
            )),
            sapid::switch()
                .size(sapid::Size::Small)
                .label_position(sapid::SwitchLabelPosition::Before)
                .label(i18n::bind("Send names and paths automatically"))
                .checked(
                    state
                        .map(|s| editor_permission(s).unwrap_or_default().send_names)
                        .with_partial_eq(),
                )
                .enabled(state.map(|s| editor_identity(s).is_some()))
                .on_checked_change(move |send| {
                    names
                        .state
                        .revise(|s| change_editor_permission(s, |p| p.send_names = send));
                }),
            text().class("subtle").content(i18n::bind(
                "Off by default. While it is off, the copilot sees \"this server\" instead of its name, and placeholders instead of accounts and paths. Listing a folder then asks first, and Metadata only cannot list folders. Attachments and content you allow are sent as previewed.",
            )),
            text().class("subtle").content(i18n::bind(
                "These settings belong to this server's address, account and host key. Changing any of them starts again from the defaults.",
            )),
        ))
}

#[cfg(test)]
mod tests {
    use arcnix_core::config::model::ServerProfile;
    use base64::Engine;

    use super::*;

    fn trusted_state() -> State {
        let mut config = AppConfig::default();
        let fingerprint = format!(
            "SHA256:{}",
            base64::engine::general_purpose::STANDARD_NO_PAD.encode([42_u8; 32])
        );
        config
            .trust_host("web.example.net", 22, &fingerprint)
            .unwrap();
        let mut state = State::new(config, String::new(), String::new());
        state.editor = ServerProfile {
            id: "server-1".into(),
            host: "web.example.net".into(),
            port: 22,
            username: "deploy".into(),
            ..ServerProfile::default()
        };
        state
    }

    /// Slice 5 review 3: the help text promises exactly what the registered tools allow.
    #[test]
    fn each_levels_note_matches_its_tools() {
        use arcnix_core::automation::copilot::executor::ToolClass;
        use arcnix_core::automation::copilot::servers::tools;
        use arcnix_core::config::model::Language::SimplifiedChinese;
        for (level, _) in LEVELS {
            for (send_names, tasks) in [(true, true), (false, true), (true, false), (false, false)]
            {
                let permission = Permission { level, send_names };
                let (tools, note) = (tools(permission, tasks), level_note(permission, tasks));
                assert_ne!(
                    crate::shared::i18n::translate_for(note, SimplifiedChinese),
                    note
                );
                for promised in ["prepare tasks", "It cannot run them"] {
                    assert_eq!(
                        note.contains(promised),
                        tools.contains_key("arcnix.task.propose"),
                        "{permission:?} {tasks}"
                    );
                }
                let listing = tools.get("arcnix.files.list");
                assert_eq!(
                    note.contains("folder listings"),
                    listing == Some(&ToolClass::Metadata),
                    "{permission:?}"
                );
                assert_eq!(
                    note.contains("ask to list folders"),
                    listing == Some(&ToolClass::Content),
                    "{permission:?}"
                );
                assert_eq!(
                    note.contains("read logs")
                        && !note.contains("It cannot list")
                        && !note.contains("It cannot read"),
                    tools.contains_key("arcnix.files.read"),
                    "{permission:?}"
                );
                assert_eq!(
                    note.contains("no tools"),
                    tools.is_empty(),
                    "{permission:?}"
                );
            }
        }
    }

    /// Task proposals have no level of their own, in any build: a server an M2a preview saved as
    /// "Ask before changes" shows as "Ask before reading content", and its names switch is kept.
    #[test]
    fn a_saved_ask_before_changes_shows_as_ask_before_reading_content() {
        assert_eq!(LEVELS.last().unwrap().0, Permission::default().level);
        for send_names in [false, true] {
            let mut state = trusted_state();
            assert!(change_editor_permission(&mut state, |p| p.send_names = send_names));
            let saved = serde_json::to_string(&state.editor).unwrap();
            assert!(saved.contains("ask_before_content"));
            let legacy = saved.replace("ask_before_content", "ask_before_changes");
            state.editor = serde_json::from_str(&legacy).unwrap();
            assert_eq!(
                editor_permission(&state),
                Some(Permission {
                    level: Level::AskBeforeContent,
                    send_names,
                })
            );
        }
    }

    #[test]
    fn copilot_settings_follow_the_identity_the_editor_makes() {
        let mut state = trusted_state();
        assert_eq!(editor_permission(&state), Some(Permission::default()));
        assert!(change_editor_permission(&mut state, |p| p.level = Level::MetadataOnly));
        assert!(change_editor_permission(&mut state, |p| p.send_names = false));
        let lowered = Permission {
            level: Level::MetadataOnly,
            send_names: false,
        };
        assert_eq!(editor_permission(&state), Some(lowered));
        let identity = editor_identity(&state).unwrap();
        assert_eq!(permission(&state.editor, &identity), lowered);

        // Another account on the same host is another identity: the defaults hold.
        state.editor.username = "root".into();
        assert_eq!(editor_permission(&state), Some(Permission::default()));

        // An address without a trusted key has no identity, and nothing can be set.
        state.editor.username = "deploy".into();
        state.editor.host = "db.example.net".into();
        let before = state.editor.clone();
        assert_eq!(editor_permission(&state), None);
        assert!(!change_editor_permission(&mut state, |p| p.level = Level::Off));
        assert_eq!(state.editor, before);
    }
}
