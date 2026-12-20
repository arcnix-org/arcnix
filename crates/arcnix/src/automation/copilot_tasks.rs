//! Task proposals (Octos M2a): the copilot prepares a task, and the person reviews it in Arcnix's
//! own task dialog. Nothing here runs anything: the dialog's Check targets and the explicit start
//! are the only way a proposed task reaches the server, as for any other script.
//!
//! A proposal is bound to the server its conversation is bound to, as connected when the model
//! proposed it: the account, the SSH generation and the identity that connection authenticated
//! ([`TaskProposal::identity`]). [`problem`] checks that binding again, with the server's level, at
//! each step that matters: opening the dialog, checking the targets and starting the task. A
//! proposal never follows the selection: the dialog's only target is the proposal's own server,
//! and any other is refused. After a reconnect, an identity or account change, a lowered level
//! or a disconnect the proposal is stale, and the person asks the copilot again.
use arcnix_core::automation::copilot::executor::TaskProposal;
use arcnix_core::automation::copilot::servers::Level;
use arcnix_core::automation::operations::Snippet;
use arcnix_core::automation::scripts::Template;

use crate::*;

/// Lines of the script the card shows before "+N lines".
pub(crate) const PREVIEW_LINES: usize = 6;

pub(crate) const UNAVAILABLE: &str = "Task proposals are not available in this build.";
pub(crate) const SWITCH: &str = "Show this server to review the task.";
pub(crate) const STALE: &str = "The server is no longer connected as it was when the task was proposed. Ask the copilot again.";
pub(crate) const NOT_ALLOWED: &str = "This server no longer allows task proposals. Change its copilot access to Ask before changes, then ask again.";
pub(crate) const ONLY_TARGET: &str = "A proposed task runs only on the server it was proposed for.";
pub(crate) const BUSY: &str = "Finish or close the current task dialog first.";

/// Why `proposal` cannot be reviewed or started now, or `None` when it can: this build allows
/// task proposals, its server is the one shown, still connected as the proposal was bound, and
/// still set to "Ask before changes".
pub(crate) fn problem(s: &State, proposal: &TaskProposal) -> Option<&'static str> {
    problem_within(s, proposal, super::COPILOT_TASKS)
}

pub(crate) fn problem_within(
    s: &State,
    proposal: &TaskProposal,
    tasks: bool,
) -> Option<&'static str> {
    if !tasks {
        return Some(UNAVAILABLE);
    }
    if s.selected.as_deref() != Some(proposal.identity.server.as_str()) {
        return Some(SWITCH);
    }
    let Some(permission) = super::copilot_desktop::held_permission(s, &proposal.identity) else {
        return Some(STALE);
    };
    if permission.within(tasks).level != Level::AskBeforeChanges {
        return Some(NOT_ALLOWED);
    }
    None
}

/// The script's first lines, and how many more it has.
pub(crate) fn preview(script: &str) -> (String, usize) {
    let lines: Vec<&str> = script.trim_end_matches('\n').split('\n').collect();
    let shown = lines.len().min(PREVIEW_LINES);
    (lines[..shown].join("\n"), lines.len() - shown)
}

/// The task the dialog opens for `proposal`: a custom script, as the person's own scripts are,
/// with nothing to fill in. The script is taken literally: no parameter is expanded in it.
pub(crate) fn template(proposal: &TaskProposal) -> Template {
    Template::custom(Snippet {
        parameters: vec![],
        id: format!("copilot:{}", proposal.call_id),
        name: proposal.name.clone(),
        description: proposal.purpose.clone(),
        command: proposal.script.clone(),
        administrator: proposal.administrator,
    })
    .for_only_target(&proposal.identity.server)
}

/// Before the task dialog checks or starts a proposed task: the proposal still holds, its only
/// target is its own server, and the script, as the person may have edited it, is one the dialog
/// accepts.
pub(crate) fn check_task(
    s: &State,
    proposal: &TaskProposal,
    targets: &HashSet<String>,
    script: &str,
) -> anyhow::Result<()> {
    if let Some(problem) = problem(s, proposal) {
        anyhow::bail!("{}", i18n::translate(problem));
    }
    anyhow::ensure!(
        targets.len() == 1 && targets.contains(&proposal.identity.server),
        "{}",
        i18n::translate(ONLY_TARGET)
    );
    arcnix_core::automation::operations::validate_command(script)
}

/// Whether the script dialog shows a copilot proposal whose targets were not checked yet.
pub(crate) fn proposing(s: &State) -> bool {
    s.scripts
        .proposal
        .as_ref()
        .is_some_and(|proposed| proposed.task.is_none())
}

/// "Runs on Web (deploy@web.example.net:22)": the proposal's server, named again in the dialog.
fn target_line(s: &State) -> String {
    let Some(proposed) = s.scripts.proposal.as_ref().filter(|_| proposing(s)) else {
        return String::new();
    };
    let server = &proposed.proposal.identity.server;
    match s.config.available_servers().find(|p| &p.id == server) {
        Some(p) => i18n::translate(&format!(
            "Runs on {} ({}@{}:{})",
            if p.name.is_empty() { &p.host } else { &p.name },
            p.username,
            p.host,
            p.port
        )),
        None => i18n::translate(STALE),
    }
}

/// What the dialog adds for a proposal: where it runs, that nothing ran yet, and the script as a
/// field the person can edit. Their edits are checked like any script before the targets are.
pub(crate) fn dialog_part(ui: Ui) -> impl Widget {
    let state = ui.state;
    when(state.map(proposing), move || {
        col().class("form-stack copilot-task-review").fill((
            text()
                .class("copilot-task-target")
                .content(state.map(target_line)),
            text().class("hint").content(i18n::bind(
                "Proposed by the copilot. Nothing has run. Edit the script if needed, check the target, then start the task yourself.",
            )),
            text()
                .class("field-label")
                .content(i18n::bind("Script")),
            input()
                .class("command-editor")
                .name(i18n::bind("Script"))
                .multiline(true)
                .value(state.map(|s| {
                    s.scripts
                        .template
                        .as_ref()
                        .map(|t| t.snippet.command.clone())
                        .unwrap_or_default()
                }))
                .on(value_changed, move |e| {
                    if let Event::ValueChanged { value, .. } = e {
                        state.revise(|s| {
                            if proposing(s)
                                && let Some(template) = &mut s.scripts.template
                            {
                                template.snippet.command = value.replace("\r\n", "\n");
                            }
                        });
                    }
                }),
        ))
    })
}

impl Ui {
    /// Opens a proposal in the task dialog, for its own server, after checking it still holds.
    /// The dialog runs nothing: the person checks the targets and starts the task, or cancels.
    pub(crate) fn copilot_review_task(&self, proposal: &TaskProposal) {
        let refused = self.state.with(|s| {
            if super::scripts_ui::busy(s) || s.dialog.is_some() {
                return Some(BUSY);
            }
            problem(s, proposal)
        });
        if let Some(problem) = refused {
            self.state.revise(|s| {
                s.copilot_panel
                    .task_problems
                    .insert(proposal.call_id.clone(), problem.to_owned());
            });
            return;
        }
        self.open_script(
            template(proposal),
            Some(proposal.identity.server.clone()),
            Dialog::ScriptRun,
        );
        self.state.revise(|s| {
            s.copilot_panel.task_problems.remove(&proposal.call_id);
            if s.dialog == Some(Dialog::ScriptRun) {
                s.scripts.proposal = Some(super::scripts_ui::Proposed {
                    task: None,
                    proposal: proposal.clone(),
                });
            }
        });
    }

    /// Hides a proposal's card. Nothing is sent: the model already knows nothing ran.
    pub(crate) fn copilot_dismiss_task(&self, call_id: &str) {
        self.state.revise(|s| {
            s.copilot_panel.dismissed_tasks.insert(call_id.to_owned());
            s.copilot_panel.task_problems.remove(call_id);
        });
    }
}

#[cfg(test)]
mod tests {
    use arcnix_core::automation::copilot::executor::Identity;
    use arcnix_core::automation::copilot::servers;
    use arcnix_core::config::model::ServerProfile;

    use super::*;

    fn key(byte: u8) -> String {
        use base64::Engine;
        format!(
            "SHA256:{}",
            base64::engine::general_purpose::STANDARD_NO_PAD.encode([byte; 32])
        )
    }

    /// Server-1 connected as deploy at epoch 4, set to `level`, and a proposal bound to that.
    fn connected(level: Level) -> (State, TaskProposal) {
        let mut config = AppConfig::default();
        let mut profile = ServerProfile {
            id: "server-1".into(),
            name: "Web".into(),
            host: "web.example.net".into(),
            port: 22,
            username: "deploy".into(),
            ..ServerProfile::default()
        };
        config.trust_host(&profile.host, 22, &key(42)).unwrap();
        let saved = servers::identity(&config, &profile).unwrap();
        servers::set_permission(
            &mut profile,
            &saved,
            servers::Permission {
                level,
                send_names: false,
            },
        );
        config.servers.push(profile);
        let mut state = State::new(config, String::new(), String::new());
        state.selected = Some("server-1".into());
        state.connected = true;
        state.epoch = 4;
        state.authenticated = Some(saved.clone());
        let proposal = TaskProposal {
            call_id: "call-1".into(),
            session_id: "S".into(),
            turn_id: "T".into(),
            name: "Archive old logs".into(),
            purpose: "Compress logs older than 30 days.".into(),
            script: "set -eu\nfind /var/log/app -mtime +30 -exec gzip {} +\n".into(),
            administrator: false,
            identity: Identity {
                server: "server-1".into(),
                account: "deploy".into(),
                ssh_generation: Some(4),
                authenticated: Some(saved),
            },
        };
        (state, proposal)
    }

    #[test]
    fn a_proposal_holds_only_while_its_binding_and_level_do() {
        let (state, proposal) = connected(Level::AskBeforeChanges);
        assert_eq!(problem_within(&state, &proposal, true), None);
        assert_eq!(
            problem_within(&state, &proposal, false),
            Some(UNAVAILABLE),
            "a build without task proposals opens none"
        );

        // Another server shown: the proposal never follows the selection.
        let mut switched = state.clone();
        switched.selected = Some("server-2".into());
        assert_eq!(problem_within(&switched, &proposal, true), Some(SWITCH));

        // Reconnected: another SSH generation.
        let mut reconnected = state.clone();
        reconnected.epoch = 5;
        assert_eq!(problem_within(&reconnected, &proposal, true), Some(STALE));

        // Disconnected.
        let mut disconnected = state.clone();
        disconnected.connected = false;
        assert_eq!(problem_within(&disconnected, &proposal, true), Some(STALE));

        // Another account, or another host key: another identity.
        let mut account = state.clone();
        account.config.servers[0].username = "root".into();
        assert_eq!(problem_within(&account, &proposal, true), Some(STALE));
        let mut rekeyed = state.clone();
        rekeyed.config.trusted_hosts.clear();
        rekeyed
            .config
            .trust_host("web.example.net", 22, &key(7))
            .unwrap();
        assert_eq!(problem_within(&rekeyed, &proposal, true), Some(STALE));

        // A connection that authenticated something else.
        let mut other = proposal.clone();
        other.identity.authenticated = Some(servers::Identity::from_digest("sha256:other"));
        assert_eq!(problem_within(&state, &other, true), Some(STALE));

        // Lowered: revoked for this and every later step.
        for level in [Level::Off, Level::MetadataOnly, Level::AskBeforeContent] {
            let (lowered, proposal) = connected(level);
            assert_eq!(
                problem_within(&lowered, &proposal, true),
                Some(NOT_ALLOWED),
                "{level:?}"
            );
        }
    }

    /// Every text M2a shows has its Simplified Chinese, the values kept.
    #[test]
    fn every_task_proposal_text_is_translated() {
        use arcnix_core::config::model::Language::SimplifiedChinese;

        use crate::shared::i18n::translate_for;
        for text in [
            UNAVAILABLE,
            SWITCH,
            STALE,
            NOT_ALLOWED,
            ONLY_TARGET,
            BUSY,
            "Ask before changes",
            "Task proposal",
            "Preparing a task…",
            "Not run",
            "Dismissed. Nothing ran.",
            "1 more line",
            "Nothing runs until you review it and start it yourself.",
            "Review task…",
            "Proposed by the copilot. Nothing has run. Edit the script if needed, check the target, then start the task yourself.",
            arcnix_core::automation::copilot::worker::PROPOSAL_WITHDRAWN,
        ] {
            assert_ne!(translate_for(text, SimplifiedChinese), text, "{text}");
        }
        assert_eq!(
            translate_for("Target server: Web", SimplifiedChinese),
            "目标服务器：Web"
        );
        assert_eq!(
            translate_for("12 more lines", SimplifiedChinese),
            "还有 12 行"
        );
        assert_eq!(
            translate_for("Runs on Web (deploy@web.example.net:22)", SimplifiedChinese),
            "在 Web 上运行（deploy@web.example.net:22）"
        );
    }

    /// The only way a proposed task runs is the person's own Check targets and start in the task
    /// dialog: the copilot's code opens the dialog and never checks, submits, schedules or starts
    /// a task itself.
    #[test]
    fn the_copilot_never_starts_a_task_itself() {
        for (name, source) in [
            ("copilot_tasks.rs", include_str!("copilot_tasks.rs")),
            ("copilot_panel.rs", include_str!("copilot_panel.rs")),
            ("copilot_thread.rs", include_str!("copilot_thread.rs")),
            ("copilot_desktop.rs", include_str!("copilot_desktop.rs")),
            ("copilot_reads.rs", include_str!("copilot_reads.rs")),
        ] {
            let code = source.split("#[cfg(test)]").next().unwrap();
            for call in [
                "prepare_script",
                "submit_script",
                "schedule_saved_script",
                "batch_worker",
                "batch_controller",
                "Submission::",
            ] {
                assert!(!code.contains(call), "{name} calls {call}");
            }
        }
    }

    #[test]
    fn the_card_previews_the_first_lines() {
        assert_eq!(preview("a\nb\n"), ("a\nb".into(), 0));
        let long: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        let (shown, more) = preview(&long);
        assert_eq!(shown.lines().count(), PREVIEW_LINES);
        assert_eq!(more, 10 - PREVIEW_LINES);
        assert!(shown.starts_with("line 1\n") && shown.ends_with("line 6"));
    }

    /// The dialog's template is the proposal, literally: a custom script with nothing to fill in
    /// (the tool refuses `{{`), for its own server only.
    #[test]
    fn the_template_is_the_proposal_literally() -> anyhow::Result<()> {
        let (_, mut proposal) = connected(Level::AskBeforeChanges);
        proposal.script = "echo \"$1\" '${HOME}' {} %s\nprintf '%s\\n' \"$(date)\"\n".into();
        proposal.administrator = true;
        let template = template(&proposal);
        assert_eq!(template.snippet.command, proposal.script);
        assert!(template.snippet.administrator);
        assert_eq!(template.snippet.name, proposal.name);
        assert_eq!(template.snippet.description, proposal.purpose);
        assert!(template.parameters()?.is_empty());
        assert_eq!(template.only_target(), Some("server-1"));
        assert!(!template.allows_target("server-2"));
        assert_eq!(
            template.render(&Default::default())?.command,
            proposal.script
        );
        Ok(())
    }
}
