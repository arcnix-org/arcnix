pub(crate) mod assistant_ui;
pub(crate) mod copilot_data;
pub(crate) mod copilot_desktop;
pub(crate) mod copilot_edits;
pub(crate) mod copilot_local;
pub(crate) mod copilot_log;
pub(crate) mod copilot_panel;
pub(crate) mod copilot_reads;
pub(crate) mod copilot_runs;
pub(crate) mod copilot_tasks;
pub(crate) mod copilot_thread;
pub(crate) mod operations;
pub(crate) mod operations_worker;
pub(crate) mod schedule_ui;
pub(crate) mod script_exchange_ui;
pub(crate) mod script_parameters_ui;
pub(crate) mod scripts_ui;
pub(crate) mod task_records_ui;
pub(crate) mod task_refresh_ui;
pub(crate) mod task_target_picker;

/// Whether this build shows the copilot (the `copilot-preview` feature). On in releases for macOS
/// on Apple silicon only. Only what a person can reach depends on it: the copilot's code is built
/// and tested in every build.
pub(crate) const COPILOT_PREVIEW: bool = cfg!(feature = "copilot-preview");

/// Whether the copilot may propose tasks (Octos M2a, the `copilot-tasks` feature): only then does a
/// session register `arcnix.task.propose`. It is independent of
/// [`COPILOT_PREVIEW`]: removing that gate never enables task proposals.
pub(crate) const COPILOT_TASKS: bool = cfg!(feature = "copilot-tasks");

/// Whether the copilot may ask to run commands (Octos M2b, the `copilot-commands` feature): only
/// then does a session register `arcnix.server.run`. Neither [`COPILOT_PREVIEW`] nor
/// [`COPILOT_TASKS`] turns it on. Even in a build with it, each command needs its own approval.
pub(crate) const COPILOT_COMMANDS: bool = cfg!(feature = "copilot-commands");

/// Whether the copilot may ask to change files (Octos M2c, the `copilot-edits` feature): only then
/// does a session register `arcnix.files.edit`. No other gate turns it on. Even in a build with it,
/// each change needs its own approval.
pub(crate) const COPILOT_EDITS: bool = cfg!(feature = "copilot-edits");
/// Keeps the provider key in Arcnix instead of the copilot runtime's environment. On macOS only so
/// far: elsewhere the feature changes nothing. A build that runs commands on this computer always
/// does it, whatever it was built with: a command could read the key there.
pub(crate) const COPILOT_KEY_RELAY: bool = COPILOT_LOCAL_COMMANDS
    || (cfg!(feature = "copilot-key-relay") && arcnix_core::automation::copilot::relay::SUPPORTED);

/// Whether the copilot may ask to run commands on this computer (Octos M3b, the
/// `copilot-local-commands` feature): only then does its session register `arcnix.server.run`. No
/// other gate turns it on, and it does nothing without [`COPILOT_LOCAL`]. On macOS only, never in
/// WSL. Each command needs its own approval.
pub(crate) const COPILOT_LOCAL_COMMANDS: bool = cfg!(feature = "copilot-local-commands")
    && COPILOT_LOCAL
    && arcnix_core::automation::copilot::local_runs::SUPPORTED;

/// Whether the copilot works on this computer and in WSL distributions opened directly (Octos M3b,
/// the `copilot-local` feature), and not only on servers over SSH. No other gate turns it on, and
/// none but [`COPILOT_LOCAL_COMMANDS`] lets it change anything there.
pub(crate) const COPILOT_LOCAL: bool = cfg!(feature = "copilot-local");

/// The features this build was made with, sorted, and `test-support` if the core has it. The
/// packager compares them with what the platform's release has (`tools/release_targets.py`).
pub(crate) fn build_features() -> Vec<&'static str> {
    let mut features = vec![
        ("copilot-commands", COPILOT_COMMANDS),
        ("copilot-edits", COPILOT_EDITS),
        // As asked for, also where the platform makes them do nothing.
        ("copilot-key-relay", cfg!(feature = "copilot-key-relay")),
        ("copilot-local", COPILOT_LOCAL),
        (
            "copilot-local-commands",
            cfg!(feature = "copilot-local-commands"),
        ),
        ("copilot-preview", COPILOT_PREVIEW),
        ("copilot-tasks", COPILOT_TASKS),
        ("native-desktop", cfg!(feature = "native-desktop")),
        ("octoscode", cfg!(feature = "octoscode")),
        (
            "test-support",
            arcnix_core::automation::copilot::TEST_SUPPORT,
        ),
    ];
    features.retain(|(_, enabled)| *enabled);
    features.into_iter().map(|(name, _)| name).collect()
}

#[cfg(test)]
mod tests {
    /// The features of the desktop crate's manifest, with what each turns on.
    fn manifest() -> Vec<(&'static str, &'static str)> {
        let features = include_str!("../../Cargo.toml")
            .split("[features]")
            .nth(1)
            .and_then(|rest| rest.split("\n[").next())
            .unwrap_or_default();
        features
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .filter_map(|line| line.split_once(" = "))
            .collect()
    }

    /// Nothing is on by default, and no feature brings another: a release has exactly the ones
    /// `tools/release_targets.py` names for its platform. `tools/test_release_targets.py` checks
    /// that list, and that the workflows take their features only from it.
    #[test]
    fn no_feature_is_on_by_default_or_brings_another() {
        assert_eq!(
            manifest(),
            [
                (
                    "native-desktop",
                    r#"["glory/apace-shell", "glory/apace-package", "dep:wingy", "dep:glory-apace", "dep:data-url"]"#,
                ),
                ("copilot-preview", "[]"),
                ("copilot-tasks", "[]"),
                ("copilot-commands", "[]"),
                ("copilot-edits", "[]"),
                ("copilot-local", "[]"),
                ("copilot-key-relay", "[]"),
                ("copilot-local-commands", "[]"),
                ("octoscode", "[]"),
            ]
        );
    }

    /// The packager trusts this list, so it must name every feature that is on. In a build of the
    /// tests that includes the core's `test-support`.
    #[test]
    fn a_build_names_every_feature_it_has() {
        let named = super::build_features();
        assert!(named.is_sorted() && named.contains(&"test-support"));
        let source = include_str!("mod.rs").split("fn build_features").nth(1);
        let source = source.and_then(|rest| rest.split("retain").next()).unwrap();
        for (feature, _) in manifest() {
            assert!(source.contains(&format!("\"{feature}\"")), "{feature}");
        }
        assert_eq!(
            named.contains(&"copilot-commands"),
            cfg!(feature = "copilot-commands")
        );
    }

    /// What the first public release has can change nothing: no task, command or file edit, on a
    /// server or on this Mac. CI runs this with the release's own features.
    #[test]
    fn the_released_copilot_changes_nothing() {
        let released = ["copilot-key-relay", "copilot-local", "copilot-preview"];
        let named: Vec<_> = super::build_features()
            .into_iter()
            .filter(|feature| *feature != "test-support")
            .collect();
        if named != released {
            return;
        }
        let changes = [
            super::COPILOT_TASKS,
            super::COPILOT_COMMANDS,
            super::COPILOT_EDITS,
            super::COPILOT_LOCAL_COMMANDS,
        ];
        assert_eq!(changes, [false; 4]);
        assert!(super::copilot_local::commands().is_none());
        assert_eq!(super::COPILOT_KEY_RELAY, cfg!(target_os = "macos"));
    }
}
