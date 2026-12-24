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

/// Whether this build shows the copilot (the `copilot-preview` feature). Off in every release until
/// the M1 acceptance criteria pass on macOS ARM64 (R-2). Only what a person can reach depends on
/// it: the copilot's code is built and tested in every build.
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

#[cfg(test)]
mod tests {
    /// R-2: no build the workflows make, released or not, shows the copilot before the M1 criteria
    /// pass, and nothing turns the preview on by default.
    #[test]
    fn no_workflow_or_default_enables_the_copilot_preview() {
        for (name, workflow) in [
            (
                "ci.yml",
                include_str!("../../../../.github/workflows/ci.yml"),
            ),
            (
                "release.yml",
                include_str!("../../../../.github/workflows/release.yml"),
            ),
            (
                "workbench.yml",
                include_str!("../../../../.github/workflows/workbench.yml"),
            ),
        ] {
            assert!(
                !workflow.contains("copilot-preview") && !workflow.contains("--all-features"),
                "{name} must not build the copilot preview"
            );
            assert!(
                !workflow.contains("copilot-tasks"),
                "{name} must not build task proposals"
            );
            assert!(
                !workflow.contains("copilot-commands"),
                "{name} must not build command execution"
            );
            assert!(
                !workflow.contains("copilot-edits"),
                "{name} must not build file edits"
            );
            assert!(
                !workflow.contains("copilot-local"),
                "{name} must not build the copilot for local places"
            );
            assert!(
                !workflow.contains("copilot-local-commands"),
                "{name} must not build commands on this computer"
            );
            assert!(
                !workflow.contains("copilot-key-relay"),
                "{name} must not build the key relay"
            );
        }
        let manifest = include_str!("../../Cargo.toml");
        let features = manifest
            .split("[features]")
            .nth(1)
            .and_then(|rest| rest.split("\n[").next())
            .unwrap_or_default();
        assert!(
            features
                .lines()
                .all(|line| !line.trim_start().starts_with("default")),
            "the desktop crate has no default features"
        );
        // No gate implies another: removing the preview gate leaves M2a off, M2a leaves M2b off,
        // M2b leaves M2c off, and none of them brings local places (M3b).
        let gates: Vec<&str> = features
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("copilot-"))
            .collect();
        assert_eq!(
            gates,
            [
                "copilot-preview = []",
                "copilot-tasks = []",
                "copilot-commands = []",
                "copilot-edits = []",
                "copilot-local = []",
                "copilot-key-relay = []",
                "copilot-local-commands = []"
            ]
        );
    }
}
