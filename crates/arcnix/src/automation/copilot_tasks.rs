//! Task proposals (Octos M2a): the copilot prepares a task, and the person reviews it in Arcnix's
//! own task dialog. Nothing here runs anything: the dialog's Check targets and the explicit start
//! are the only way a proposed task reaches the server, as for any other script.
//!
//! A proposal is bound to the server its conversation is bound to, as connected when the model
//! proposed it: the account, the SSH generation and the identity that connection authenticated
//! ([`TaskProposal::identity`]). It never follows the selection: the dialog's only target is the
//! proposal's own server.
//!
//! Each proposal has one entry in [`Registry`], kept in the window's copilot state, and the entry
//! alone decides what may happen to it. The task dialog keeps only its [`Key`], never a copy that
//! could authorize anything. Its [`Stage`] moves forward: Not run, Under review, Checked, then
//! Submitted, or Dismissed, or Expired. The last three are final. A proposal expires for good
//! once its runtime restarts, its session is revoked, its server no longer allows proposals, or
//! its connection, account or identity changes; undoing what expired it revives nothing. Each
//! step (review, Check targets, the start) checks the entry again, and the start consumes it, so
//! a proposal starts at most one task.
use std::collections::HashMap;

use arcnix_core::automation::copilot::executor::TaskProposal;
use arcnix_core::automation::copilot::worker::Item;
use arcnix_core::automation::operations::Snippet;
use arcnix_core::automation::scripts::Template;
use arcnix_core::automation::tasks::Status;

use crate::*;

/// Lines of the script the card shows before "+N lines".
pub(crate) const PREVIEW_LINES: usize = 6;

pub(crate) const UNAVAILABLE: &str = "Task proposals are not available in this build.";
pub(crate) const SWITCH: &str = "Show this server to review the task.";
pub(crate) const STALE: &str = "The server is no longer connected as it was when the task was proposed. Ask the copilot again.";
pub(crate) const NOT_ALLOWED: &str = "This server no longer allows task proposals. Change its copilot access to Ask before reading content, then ask again.";
pub(crate) const ONLY_TARGET: &str = "A proposed task runs only on the server it was proposed for.";
pub(crate) const BUSY: &str = "Finish or close the current task dialog first.";
/// The runtime restarted, the session was revoked, or the proposal is gone from it.
pub(crate) const WITHDRAWN: &str = arcnix_core::automation::copilot::worker::PROPOSAL_WITHDRAWN;
pub(crate) const SUBMITTED: &str =
    "This proposal was already submitted. Its task record shows what happened.";
pub(crate) const DISMISSED: &str = "This proposal was dismissed.";
pub(crate) const NOT_REVIEWING: &str = "Review this proposal from its card again.";

/// Which proposal: its conversation, turn and tool call.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub(crate) session: String,
    pub(crate) turn: String,
    pub(crate) call: String,
}

impl Key {
    pub(crate) fn of(proposal: &TaskProposal) -> Self {
        Self {
            session: proposal.session_id.clone(),
            turn: proposal.turn_id.clone(),
            call: proposal.call_id.clone(),
        }
    }
}

/// Where a proposal is in its life. Submitted, Dismissed and Expired are final.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Not run, offered for review.
    Open,
    /// Its task dialog is open.
    Reviewing,
    /// Its targets were checked: its task waits for the person's start.
    Checked,
    /// The person started its task. Never offered again, whatever the task's outcome: the task
    /// record says how it went.
    Submitted,
    Dismissed,
    /// No longer valid, and why.
    Expired(&'static str),
}

/// A proposal as this window tracks it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Tracked {
    pub(crate) proposal: TaskProposal,
    pub(crate) stage: Stage,
    /// The task its targets were checked for: once it has one, only that task's start can
    /// consume it.
    pub(crate) task: Option<String>,
    /// The runtime it came from: its recipient and connection generation.
    pub(crate) runtime: Option<(String, u64)>,
    /// Why the last attempt to review it was refused, while that may pass (another server shown,
    /// another dialog open).
    pub(crate) problem: Option<&'static str>,
}

impl Tracked {
    fn live(&self) -> bool {
        matches!(self.stage, Stage::Open | Stage::Reviewing | Stage::Checked)
    }

    fn expire(&mut self, why: &'static str) {
        if self.live() {
            self.stage = Stage::Expired(why);
            self.problem = None;
        }
    }
}

pub(crate) type Registry = HashMap<Key, Tracked>;

/// What the card shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Shown {
    NotRun,
    UnderReview,
    Checked,
    Submitted,
    Dismissed,
    Expired(&'static str),
}

/// Why `proposal` no longer holds, whatever server is shown: this build allows task proposals,
/// its server is still connected as the proposal was bound, and its level still allows them (the
/// core's own policy,
/// [`Permission::proposes_tasks`](arcnix_core::automation::copilot::servers::Permission::proposes_tasks)).
/// Each of these, once lost, expires the proposal for good.
pub(crate) fn revoked(s: &State, proposal: &TaskProposal, tasks: bool) -> Option<&'static str> {
    if !tasks {
        return Some(UNAVAILABLE);
    }
    let Some(permission) = super::copilot_desktop::held_permission(s, &proposal.identity) else {
        return Some(STALE);
    };
    if !permission.proposes_tasks(tasks) {
        return Some(NOT_ALLOWED);
    }
    None
}

/// Why `proposal` cannot be reviewed or started now, or `None` when it can: it holds, and its
/// server is the one shown.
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
    revoked(s, proposal, tasks)
}

/// The running runtime: its recipient and connection generation.
fn runtime(s: &State) -> Option<(String, u64)> {
    s.copilot
        .destination
        .as_ref()
        .map(|destination| (destination.recipient.clone(), destination.generation))
}

/// Takes in what the copilot thread reported: each new proposal is tracked, and each one its
/// runtime no longer offers expires for good. A proposal is offered only by the runtime that made
/// it, live in its conversation: a restart, another provider or recipient, a revoked session or a
/// lowered level withdraws it.
pub(crate) fn observe(s: &mut State) {
    observe_within(s, super::COPILOT_TASKS);
}

pub(crate) fn observe_within(s: &mut State, tasks: bool) {
    let now = runtime(s);
    let views = std::sync::Arc::clone(&s.copilot.views);
    let mut offered = HashMap::new();
    for view in views.values() {
        for item in &view.items {
            if let Item::Task {
                proposal,
                withdrawn,
            } = item
            {
                let key = Key::of(proposal);
                offered.insert(key.clone(), !*withdrawn);
                s.copilot.proposals.entry(key).or_insert_with(|| Tracked {
                    proposal: (**proposal).clone(),
                    stage: Stage::Open,
                    task: None,
                    runtime: now.clone(),
                    problem: None,
                });
            }
        }
    }
    for (key, tracked) in &mut s.copilot.proposals {
        if offered.get(key) != Some(&true) || now.is_none() || tracked.runtime != now {
            tracked.expire(WITHDRAWN);
        }
    }
    sweep_within(s, tasks);
}

/// Expires, for good, each live proposal that no longer holds. Run whenever what it depends on
/// may have changed (a saved server, settings or host key) and before each step, so that undoing
/// a change never revives a proposal.
pub(crate) fn sweep(s: &mut State) {
    sweep_within(s, super::COPILOT_TASKS);
}

pub(crate) fn sweep_within(s: &mut State, tasks: bool) {
    let lost: Vec<(Key, &'static str)> = s
        .copilot
        .proposals
        .iter()
        .filter(|(_, tracked)| tracked.live())
        .filter_map(|(key, tracked)| {
            revoked(s, &tracked.proposal, tasks).map(|why| (key.clone(), why))
        })
        .collect();
    for (key, why) in lost {
        if let Some(tracked) = s.copilot.proposals.get_mut(&key) {
            tracked.expire(why);
        }
    }
}

/// Whether the task dialog shows `key` now.
fn in_dialog(s: &State, key: &Key) -> bool {
    s.dialog == Some(Dialog::ScriptRun) && s.scripts.proposal.as_ref() == Some(key)
}

/// What the card for `key` shows. A proposal that no longer holds shows as expired at once,
/// before the next step expires it for good.
pub(crate) fn shown(s: &State, key: &Key) -> Shown {
    shown_within(s, key, super::COPILOT_TASKS)
}

pub(crate) fn shown_within(s: &State, key: &Key, tasks: bool) -> Shown {
    let Some(tracked) = s.copilot.proposals.get(key) else {
        return Shown::Expired(WITHDRAWN);
    };
    if tracked.live()
        && let Some(why) = revoked(s, &tracked.proposal, tasks)
    {
        return Shown::Expired(why);
    }
    match &tracked.stage {
        Stage::Open => Shown::NotRun,
        Stage::Reviewing if in_dialog(s, key) => Shown::UnderReview,
        // Its dialog was replaced without being closed: it may be reviewed again.
        Stage::Reviewing => Shown::NotRun,
        Stage::Checked => Shown::Checked,
        Stage::Submitted => Shown::Submitted,
        Stage::Dismissed => Shown::Dismissed,
        Stage::Expired(why) => Shown::Expired(why),
    }
}

/// Why `key` cannot be opened for review now; otherwise it is under review from now on, and its
/// template is returned for the dialog.
pub(crate) fn begin_review(s: &mut State, key: &Key) -> Result<Template, &'static str> {
    begin_review_within(s, key, super::COPILOT_TASKS)
}

pub(crate) fn begin_review_within(
    s: &mut State,
    key: &Key,
    tasks: bool,
) -> Result<Template, &'static str> {
    sweep_within(s, tasks);
    let busy = super::scripts_ui::busy(s) || s.dialog.is_some();
    let Some(tracked) = s.copilot.proposals.get(key) else {
        return Err(WITHDRAWN);
    };
    let refused = match tracked.stage {
        Stage::Open | Stage::Reviewing if busy => Some(BUSY),
        Stage::Open | Stage::Reviewing => problem_within(s, &tracked.proposal, tasks),
        Stage::Checked => Some(BUSY),
        Stage::Submitted => Some(SUBMITTED),
        Stage::Dismissed => Some(DISMISSED),
        Stage::Expired(why) => Some(why),
    };
    let tracked = s
        .copilot
        .proposals
        .get_mut(key)
        .expect("tracked just above");
    if let Some(why) = refused {
        if tracked.live() {
            tracked.problem = Some(why);
        }
        return Err(why);
    }
    tracked.stage = Stage::Reviewing;
    tracked.problem = None;
    Ok(template(&tracked.proposal))
}

/// The task dialog closed before its targets were checked: the proposal may be reviewed again,
/// while it holds.
pub(crate) fn end_review(s: &mut State) {
    end_review_within(s, super::COPILOT_TASKS);
}

pub(crate) fn end_review_within(s: &mut State, tasks: bool) {
    if let Some(key) = s.scripts.proposal.take()
        && let Some(tracked) = s.copilot.proposals.get_mut(&key)
        && tracked.stage == Stage::Reviewing
    {
        tracked.stage = Stage::Open;
    }
    sweep_within(s, tasks);
}

/// The proposal the dialog shows, checked again before its targets are: under review in this
/// dialog, still holding, with its own server as the only target, and a script the dialog
/// accepts. Returns the server.
pub(crate) fn check_targets(
    s: &State,
    key: &Key,
    targets: &HashSet<String>,
    script: &str,
) -> anyhow::Result<String> {
    check_targets_within(s, key, targets, script, super::COPILOT_TASKS)
}

pub(crate) fn check_targets_within(
    s: &State,
    key: &Key,
    targets: &HashSet<String>,
    script: &str,
    tasks: bool,
) -> anyhow::Result<String> {
    let tracked = s
        .copilot
        .proposals
        .get(key)
        .ok_or_else(|| anyhow::anyhow!("{}", i18n::translate(WITHDRAWN)))?;
    let refused = match tracked.stage {
        Stage::Reviewing if in_dialog(s, key) => problem_within(s, &tracked.proposal, tasks),
        Stage::Expired(why) => Some(why),
        Stage::Submitted => Some(SUBMITTED),
        _ => Some(NOT_REVIEWING),
    };
    if let Some(why) = refused {
        anyhow::bail!("{}", i18n::translate(why));
    }
    let server = &tracked.proposal.identity.server;
    anyhow::ensure!(
        targets.len() == 1 && targets.contains(server),
        "{}",
        i18n::translate(ONLY_TARGET)
    );
    arcnix_core::automation::operations::validate_command(script)?;
    Ok(server.clone())
}

/// Its targets were checked for `task`: only that task's start can consume it now.
pub(crate) fn checked(s: &mut State, key: &Key, task: &str) {
    if let Some(tracked) = s.copilot.proposals.get_mut(key)
        && tracked.stage == Stage::Reviewing
    {
        tracked.stage = Stage::Checked;
        tracked.task = Some(task.to_owned());
    }
}

/// The proposal `task` was made from, if it was one.
fn made(s: &State, task: &str) -> Option<Key> {
    s.copilot
        .proposals
        .iter()
        .find(|(_, tracked)| tracked.task.as_deref() == Some(task))
        .map(|(key, _)| key.clone())
}

/// Before `task` starts: `Ok(None)` for a task no proposal made, `Ok(Some(key))` when its proposal
/// was checked for it and still holds, on its own server only. Anything else refuses: the start
/// is the last boundary, and it fails closed.
pub(crate) fn check_start(s: &State, task: &str) -> anyhow::Result<Option<Key>> {
    check_start_within(s, task, super::COPILOT_TASKS)
}

pub(crate) fn check_start_within(
    s: &State,
    task: &str,
    tasks: bool,
) -> anyhow::Result<Option<Key>> {
    let Some(key) = made(s, task) else {
        return Ok(None);
    };
    let tracked = &s.copilot.proposals[&key];
    let refused = match tracked.stage {
        Stage::Checked => problem_within(s, &tracked.proposal, tasks),
        Stage::Submitted => Some(SUBMITTED),
        Stage::Expired(why) => Some(why),
        _ => Some(NOT_REVIEWING),
    };
    if let Some(why) = refused {
        anyhow::bail!("{}", i18n::translate(why));
    }
    let record = s
        .scripts
        .tasks
        .iter()
        .find(|record| record.id == task)
        .ok_or_else(|| anyhow::anyhow!("{}", i18n::translate(NOT_REVIEWING)))?;
    anyhow::ensure!(
        record.targets.len() == 1 && record.targets[0].id == tracked.proposal.identity.server,
        "{}",
        i18n::translate(ONLY_TARGET)
    );
    Ok(Some(key))
}

/// The start of its task was sent: the proposal is consumed, whatever the task's outcome.
pub(crate) fn consume(s: &mut State, key: &Key) {
    if let Some(tracked) = s.copilot.proposals.get_mut(key)
        && tracked.stage == Stage::Checked
    {
        tracked.stage = Stage::Submitted;
    }
}

/// `task` ended. Never started, its proposal may be reviewed again while it holds.
pub(crate) fn task_ended(s: &mut State, task: &str) {
    task_ended_within(s, task, super::COPILOT_TASKS);
}

pub(crate) fn task_ended_within(s: &mut State, task: &str, tasks: bool) {
    if let Some(key) = made(s, task)
        && let Some(tracked) = s.copilot.proposals.get_mut(&key)
        && tracked.stage == Stage::Checked
    {
        tracked.stage = Stage::Open;
        tracked.task = None;
    }
    sweep_within(s, tasks);
}

/// Dismissed, for good, unless its dialog is open or its targets were checked.
pub(crate) fn dismiss(s: &mut State, key: &Key) {
    let open = !in_dialog(s, key);
    if let Some(tracked) = s.copilot.proposals.get_mut(key)
        && matches!(tracked.stage, Stage::Open | Stage::Reviewing)
        && open
    {
        tracked.stage = Stage::Dismissed;
        tracked.problem = None;
    }
}

/// Whether the active task may be started, as far as its proposal goes.
pub(crate) fn startable(s: &State) -> bool {
    startable_within(s, super::COPILOT_TASKS)
}

pub(crate) fn startable_within(s: &State, tasks: bool) -> bool {
    s.scripts
        .active
        .as_deref()
        .is_none_or(|task| check_start_within(s, task, tasks).is_ok())
}

/// The task the card's View task opens: its record, while the history keeps it.
pub(crate) fn task_of(s: &State, key: &Key) -> Option<String> {
    let task = s.copilot.proposals.get(key)?.task.clone()?;
    s.scripts
        .tasks
        .iter()
        .any(|record| record.id == task)
        .then_some(task)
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

/// Whether the script dialog shows a copilot proposal.
pub(crate) fn proposing(s: &State) -> bool {
    s.scripts.proposal.is_some()
}

/// The server a proposal runs on, as "Web (deploy@web.example.net:22)".
fn named(s: &State, server: &str) -> Option<(String, String)> {
    s.config
        .available_servers()
        .find(|p| p.id == server)
        .map(|p| {
            (
                if p.name.is_empty() {
                    p.host.clone()
                } else {
                    p.name.clone()
                },
                format!("{}@{}:{}", p.username, p.host, p.port),
            )
        })
}

/// "Runs on Web (deploy@web.example.net:22)": the proposal's server, named again in the dialog.
fn target_line(s: &State) -> String {
    let Some(tracked) = s
        .scripts
        .proposal
        .as_ref()
        .and_then(|key| s.copilot.proposals.get(key))
    else {
        return String::new();
    };
    match named(s, &tracked.proposal.identity.server) {
        Some((name, address)) => i18n::translate(&format!("Runs on {name} ({address})")),
        None => i18n::translate(STALE),
    }
}

/// "This task will run as administrator on Web (deploy@web.example.net:22)."
fn as_administrator(s: &State, server: &str) -> String {
    let (name, address) = named(s, server).unwrap_or_else(|| (server.to_owned(), String::new()));
    i18n::translate(&format!(
        "This task will run as administrator on {name} ({address})."
    ))
}

/// In the task dialog, before its targets are checked: the proposal asks for administrator
/// rights, or its account is root.
pub(crate) fn dialog_privilege(s: &State) -> String {
    let Some(tracked) = s
        .scripts
        .proposal
        .as_ref()
        .and_then(|key| s.copilot.proposals.get(key))
    else {
        return String::new();
    };
    let server = &tracked.proposal.identity.server;
    let administrator = s
        .scripts
        .template
        .as_ref()
        .is_some_and(|template| template.snippet.administrator);
    let root = s
        .config
        .available_servers()
        .any(|p| &p.id == server && p.username == "root");
    if administrator || root {
        as_administrator(s, server)
    } else {
        String::new()
    }
}

/// Next to the start of a proposed task: whether it runs as root, as its targets' checks found
/// it would. That covers an administrator task, elevated with sudo whether or not a password is
/// asked, and a root account. Empty for any other task.
pub(crate) fn start_privilege(s: &State) -> String {
    let Some(task) = s.scripts.active.as_deref() else {
        return String::new();
    };
    let Some(key) = made(s, task) else {
        return String::new();
    };
    let Some(record) = s.scripts.tasks.iter().find(|record| record.id == task) else {
        return String::new();
    };
    let root = record.targets.iter().any(|target| {
        target.status == Status::Ready
            && s.scripts.runs_as.get(&(task.to_owned(), target.id.clone())) == Some(&0)
    });
    if root {
        as_administrator(s, &s.copilot.proposals[&key].proposal.identity.server)
    } else {
        String::new()
    }
}

/// What the dialog adds for a proposal: where it runs, whether as administrator, that nothing ran
/// yet, and the script as a field the person can edit. Their edits are checked like any script
/// before the targets are.
pub(crate) fn dialog_part(ui: Ui) -> impl Widget {
    let state = ui.state;
    when(state.map(proposing), move || {
        col().class("form-stack copilot-task-review").fill((
            text()
                .class("copilot-task-target")
                .content(state.map(target_line)),
            text()
                .class(state.map(|s| {
                    if dialog_privilege(s).is_empty() {
                        "hidden"
                    } else {
                        "copilot-task-admin"
                    }
                    .to_owned()
                }))
                .content(state.map(dialog_privilege)),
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

/// Next to the start of a proposed task that runs as root: says so, with the server and account.
pub(crate) fn start_notice(ui: Ui) -> impl Widget {
    let state = ui.state;
    text()
        .class(state.map(|s| {
            if start_privilege(s).is_empty() {
                "hidden"
            } else {
                "copilot-task-admin"
            }
            .to_owned()
        }))
        .content(state.map(start_privilege))
}

impl Ui {
    /// Opens a proposal in the task dialog, for its own server, after checking it still holds.
    /// The dialog runs nothing: the person checks the targets and starts the task, or cancels.
    pub(crate) fn copilot_review_task(&self, key: &Key) {
        let mut opened = Err(BUSY);
        self.state.revise(|s| opened = begin_review(s, key));
        let Ok(template) = opened else {
            return;
        };
        let server = template.only_target().map(str::to_owned);
        self.open_script(template, server, Dialog::ScriptRun);
        self.state.revise(|s| {
            if s.dialog == Some(Dialog::ScriptRun) {
                s.scripts.proposal = Some(key.clone());
            } else if let Some(tracked) = s.copilot.proposals.get_mut(key)
                && tracked.stage == Stage::Reviewing
            {
                tracked.stage = Stage::Open;
            }
        });
    }

    /// Hides a proposal's actions for good. Nothing is sent: the model already knows nothing ran.
    pub(crate) fn copilot_dismiss_task(&self, key: &Key) {
        self.state.revise(|s| dismiss(s, key));
    }

    /// Opens the record of the task a proposal was checked or submitted as.
    pub(crate) fn copilot_view_task(&self, key: &Key) {
        self.state.revise(|s| {
            if let Some(task) = task_of(s, key) {
                s.scripts.selected_task = Some(task);
                super::task_records_ui::recent(s);
                navigation::change_page(s, navigation::Page::Tasks, "copilot-task");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use arcnix_core::automation::copilot::executor::Identity;
    use arcnix_core::automation::copilot::servers::{self, Level};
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
        let (state, proposal) = connected(Level::AskBeforeContent);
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
        for level in [Level::Off, Level::MetadataOnly] {
            let (lowered, proposal) = connected(level);
            assert_eq!(
                problem_within(&lowered, &proposal, true),
                Some(NOT_ALLOWED),
                "{level:?}"
            );
        }
    }

    // --- The proposal's life (M2a review): each step checks the registry, and every end is final.

    use std::sync::Arc;

    use arcnix_core::automation::copilot::host::Destination;
    use arcnix_core::automation::copilot::servers::Permission;

    use super::super::copilot_panel::View;

    fn runtime(recipient: &str, generation: u64) -> Option<Destination> {
        Some(Destination {
            recipient: recipient.into(),
            label: "Synthetic".into(),
            generation,
            identities: Default::default(),
        })
    }

    /// The copilot thread reports these proposals, each in its own conversation.
    fn report(s: &mut State, proposals: &[(&TaskProposal, bool)]) {
        let mut views: HashMap<String, View> = HashMap::new();
        for (proposal, withdrawn) in proposals {
            views
                .entry(proposal.session_id.clone())
                .or_default()
                .items
                .push(Item::Task {
                    proposal: Box::new((*proposal).clone()),
                    withdrawn: *withdrawn,
                });
        }
        s.copilot.views = Arc::new(views);
        observe_within(s, true);
    }

    /// A proposal on server-1, connected, at the default level, as the thread reported it.
    fn offered() -> (State, TaskProposal, Key) {
        let (mut s, proposal) = connected(Level::AskBeforeContent);
        s.copilot.destination = runtime("r1", 1);
        report(&mut s, &[(&proposal, false)]);
        let key = Key::of(&proposal);
        assert_eq!(shown_within(&s, &key, true), Shown::NotRun);
        (s, proposal, key)
    }

    /// Review task…, as the card's button opens the dialog.
    fn review(s: &mut State, key: &Key) -> Result<Template, &'static str> {
        let opened = begin_review_within(s, key, true);
        if opened.is_ok() {
            s.dialog = Some(Dialog::ScriptRun);
            s.scripts.proposal = Some(key.clone());
        }
        opened
    }

    fn only(server: &str) -> HashSet<String> {
        HashSet::from([server.to_owned()])
    }

    fn check(s: &State, key: &Key) -> anyhow::Result<String> {
        check_targets_within(s, key, &only("server-1"), "echo hi", true)
    }

    /// Check targets succeeded: the task record exists, the dialog closed, the task waits.
    fn prepared(s: &mut State, key: &Key, task: &str) {
        check(s, key).unwrap();
        let record = serde_json::json!({
            "id": task, "name": "Archive old logs", "script_id": "copilot:call-1",
            "revision": "", "created": 1,
            "targets": [{
                "id": "server-1", "name": "Web", "endpoint": "deploy@web.example.net:22",
                "fingerprint": "f", "status": Status::Ready, "preview": "", "output": "",
                "exit_code": null,
            }],
        });
        s.scripts
            .tasks
            .insert(0, serde_json::from_value(record).unwrap());
        s.scripts.proposal = None;
        s.dialog = None;
        checked(s, key, task);
        s.scripts.active = Some(task.to_owned());
        assert_eq!(shown_within(s, key, true), Shown::Checked);
    }

    fn set_level(s: &mut State, level: Level) {
        let identity = servers::identity(&s.config, &s.config.servers[0]).unwrap();
        servers::set_permission(
            &mut s.config.servers[0],
            &identity,
            Permission {
                level,
                send_names: false,
            },
        );
    }

    fn stage(s: &State, key: &Key) -> Stage {
        s.copilot.proposals[key].stage.clone()
    }

    #[test]
    fn a_revoked_level_restored_revives_nothing() {
        let (mut s, _, key) = offered();
        set_level(&mut s, Level::MetadataOnly);
        sweep_within(&mut s, true);
        assert_eq!(stage(&s, &key), Stage::Expired(NOT_ALLOWED));
        set_level(&mut s, Level::AskBeforeContent);
        sweep_within(&mut s, true);
        assert_eq!(stage(&s, &key), Stage::Expired(NOT_ALLOWED));
        assert_eq!(review(&mut s, &key).err(), Some(NOT_ALLOWED));
        // Even with no sweep in between: review sweeps first.
        let (mut s, _, key) = offered();
        set_level(&mut s, Level::Off);
        assert!(review(&mut s, &key).is_err());
        set_level(&mut s, Level::AskBeforeContent);
        assert_eq!(review(&mut s, &key).err(), Some(NOT_ALLOWED));
    }

    /// Option B: on a server whose copilot settings were never touched, a proposal can be reviewed,
    /// checked and started with no other permission. Only the person's start submits it, once, and
    /// that authorizes nothing else: another proposal still needs its own review and start.
    #[test]
    fn a_proposal_on_an_untouched_server_needs_only_its_own_start() {
        let (mut s, proposal) = connected(Level::AskBeforeContent);
        s.config.servers[0].copilot = None;
        s.copilot.destination = runtime("r1", 1);
        let mut next = proposal.clone();
        next.call_id = "call-2".into();
        report(&mut s, &[(&proposal, false), (&next, false)]);
        let (key, other) = (Key::of(&proposal), Key::of(&next));
        let idle = |s: &State| !s.scripts.submitted && !s.scripts.auto_submit;
        assert_eq!(shown_within(&s, &key, true), Shown::NotRun);
        review(&mut s, &key).unwrap();
        assert!(idle(&s));
        prepared(&mut s, &key, "task-1");
        assert!(idle(&s), "reviewed and checked, nothing was started");
        let started = check_start_within(&s, "task-1", true).unwrap().unwrap();
        consume(&mut s, &started);
        assert!(check_start_within(&s, "task-1", true).is_err(), "once");
        assert_eq!(s.config.servers[0].copilot, None, "no permission changed");
        assert_eq!(stage(&s, &other), Stage::Open);
        assert!(review(&mut s, &other).is_err(), "while the task runs");
    }

    /// Lowering the level to either lower one expires a proposal at every step before its start,
    /// and restoring the level revives nothing: not the card, the open dialog or the checked task.
    #[test]
    fn a_downgrade_at_any_step_is_final() {
        for level in [Level::Off, Level::MetadataOnly] {
            for steps in 0..3 {
                let (mut s, proposal, key) = offered();
                if steps > 0 {
                    review(&mut s, &key).unwrap();
                }
                if steps > 1 {
                    prepared(&mut s, &key, "task-1");
                    assert!(startable_within(&s, true));
                }
                set_level(&mut s, level);
                assert_eq!(shown_within(&s, &key, true), Shown::Expired(NOT_ALLOWED));
                sweep_within(&mut s, true);
                set_level(&mut s, Level::AskBeforeContent);
                report(&mut s, &[(&proposal, false)]);
                assert_eq!(stage(&s, &key), Stage::Expired(NOT_ALLOWED));
                assert_eq!(review(&mut s, &key).err(), Some(NOT_ALLOWED));
                assert!(check(&s, &key).is_err());
                if steps > 1 {
                    assert!(check_start_within(&s, "task-1", true).is_err());
                    assert!(!startable_within(&s, true), "the start stays disabled");
                }
            }
        }
    }

    /// Without the `copilot-tasks` gate, no level lets a proposal be reviewed, checked or started.
    #[test]
    fn a_build_without_task_proposals_refuses_every_step() {
        let (mut s, _, key) = offered();
        review(&mut s, &key).unwrap();
        assert!(check_targets_within(&s, &key, &only("server-1"), "echo hi", false).is_err());
        prepared(&mut s, &key, "task-1");
        assert!(check_start_within(&s, "task-1", false).is_err());
        assert_eq!(shown_within(&s, &key, false), Shown::Expired(UNAVAILABLE));
        sweep_within(&mut s, false);
        assert_eq!(stage(&s, &key), Stage::Expired(UNAVAILABLE));
        // This build's own gate, as the window uses it.
        let (s, _, key) = offered();
        assert_eq!(
            shown(&s, &key) == Shown::NotRun,
            cfg!(feature = "copilot-tasks")
        );
    }

    #[test]
    fn a_runtime_restart_expires_a_shown_proposal() {
        let (mut s, proposal, key) = offered();
        s.copilot.destination = runtime("r1", 2);
        report(&mut s, &[(&proposal, true)]);
        assert_eq!(stage(&s, &key), Stage::Expired(WITHDRAWN));
        // The new runtime offering the same call again revives nothing.
        report(&mut s, &[(&proposal, false)]);
        assert_eq!(shown_within(&s, &key, true), Shown::Expired(WITHDRAWN));
        assert!(review(&mut s, &key).is_err());
        // A runtime that stopped, too.
        let (mut s, _, key) = offered();
        s.copilot.destination = None;
        observe_within(&mut s, true);
        assert_eq!(stage(&s, &key), Stage::Expired(WITHDRAWN));
    }

    #[test]
    fn a_restart_while_its_dialog_is_open_refuses_check_and_start() {
        let (mut s, proposal, key) = offered();
        review(&mut s, &key).unwrap();
        s.copilot.destination = runtime("r1", 2);
        report(&mut s, &[(&proposal, true)]);
        assert!(
            check(&s, &key).is_err(),
            "the dialog's key authorizes nothing"
        );
        // Checked before the restart: the start refuses.
        let (mut s, proposal, key) = offered();
        review(&mut s, &key).unwrap();
        prepared(&mut s, &key, "task-1");
        assert!(check_start_within(&s, "task-1", true).is_ok());
        s.copilot.destination = runtime("r1", 2);
        report(&mut s, &[(&proposal, true)]);
        assert!(check_start_within(&s, "task-1", true).is_err());
    }

    #[test]
    fn a_revoked_session_while_its_dialog_is_open_refuses_check() {
        let (mut s, proposal, key) = offered();
        review(&mut s, &key).unwrap();
        report(&mut s, &[(&proposal, true)]);
        assert_eq!(stage(&s, &key), Stage::Expired(WITHDRAWN));
        assert!(check(&s, &key).is_err());
        // A conversation gone from the runtime's views, the same.
        let (mut s, _, key) = offered();
        report(&mut s, &[]);
        assert_eq!(stage(&s, &key), Stage::Expired(WITHDRAWN));
    }

    #[test]
    fn another_provider_or_recipient_expires_it() {
        let (mut s, proposal, key) = offered();
        s.copilot.destination = runtime("r2", 1);
        report(&mut s, &[(&proposal, false)]);
        assert_eq!(stage(&s, &key), Stage::Expired(WITHDRAWN));
    }

    #[test]
    fn a_disconnect_or_reconnect_never_revives_it() {
        let (mut s, _, key) = offered();
        s.connected = false;
        assert_eq!(shown_within(&s, &key, true), Shown::Expired(STALE));
        sweep_within(&mut s, true);
        s.connected = true;
        assert_eq!(stage(&s, &key), Stage::Expired(STALE));
        assert_eq!(review(&mut s, &key).err(), Some(STALE));
        let (mut s, _, key) = offered();
        s.epoch = 5;
        sweep_within(&mut s, true);
        s.epoch = 4;
        assert_eq!(review(&mut s, &key).err(), Some(STALE));
    }

    #[test]
    fn another_identity_or_account_never_revives_it() {
        let (mut s, _, key) = offered();
        s.config.servers[0].username = "root".into();
        sweep_within(&mut s, true);
        s.config.servers[0].username = "deploy".into();
        assert_eq!(review(&mut s, &key).err(), Some(STALE));
        let (mut s, _, key) = offered();
        let trusted = s.config.trusted_hosts.clone();
        s.config.trusted_hosts.clear();
        s.config
            .trust_host("web.example.net", 22, &key_of(7))
            .unwrap();
        sweep_within(&mut s, true);
        s.config.trusted_hosts = trusted;
        assert_eq!(review(&mut s, &key).err(), Some(STALE));
    }

    fn key_of(byte: u8) -> String {
        key(byte)
    }

    #[test]
    fn check_targets_refuses_what_no_longer_holds() {
        let (mut s, _, key) = offered();
        review(&mut s, &key).unwrap();
        assert_eq!(check(&s, &key).unwrap(), "server-1");
        assert!(
            check_targets_within(&s, &key, &only("server-2"), "echo hi", true).is_err(),
            "another target"
        );
        assert!(
            check_targets_within(
                &s,
                &key,
                &HashSet::from(["server-1".into(), "server-2".into()]),
                "echo hi",
                true
            )
            .is_err(),
            "a second target"
        );
        s.selected = Some("server-2".into());
        assert!(check(&s, &key).is_err(), "another server shown");
        s.selected = Some("server-1".into());
        set_level(&mut s, Level::MetadataOnly);
        sweep_within(&mut s, true);
        set_level(&mut s, Level::AskBeforeContent);
        assert!(check(&s, &key).is_err(), "lowered meanwhile");
        // Not opened through its card: refused.
        let (s, _, key) = offered();
        assert!(check(&s, &key).is_err());
    }

    #[test]
    fn the_start_refuses_what_no_longer_holds() {
        let (mut s, _, key) = offered();
        review(&mut s, &key).unwrap();
        prepared(&mut s, &key, "task-1");
        assert_eq!(
            check_start_within(&s, "task-1", true).unwrap(),
            Some(key.clone())
        );
        assert_eq!(check_start_within(&s, "other", true).unwrap(), None);
        s.selected = Some("server-2".into());
        assert!(check_start_within(&s, "task-1", true).is_err());
        s.selected = Some("server-1".into());
        set_level(&mut s, Level::MetadataOnly);
        sweep_within(&mut s, true);
        set_level(&mut s, Level::AskBeforeContent);
        assert!(check_start_within(&s, "task-1", true).is_err());
        // Never started, it ends; expired, it stays expired.
        task_ended_within(&mut s, "task-1", true);
        assert_eq!(stage(&s, &key), Stage::Expired(NOT_ALLOWED));
    }

    #[test]
    fn a_cancelled_review_may_be_reviewed_again() {
        let (mut s, _, key) = offered();
        review(&mut s, &key).unwrap();
        assert_eq!(shown_within(&s, &key, true), Shown::UnderReview);
        assert_eq!(review(&mut s, &key).err(), Some(BUSY), "twice");
        s.dialog = None;
        end_review_within(&mut s, true);
        assert_eq!(shown_within(&s, &key, true), Shown::NotRun);
        review(&mut s, &key).unwrap();
        // Checked, then the task ended without a start: reviewable again.
        prepared(&mut s, &key, "task-1");
        assert_eq!(review(&mut s, &key).err(), Some(BUSY));
        s.scripts.active = None;
        task_ended_within(&mut s, "task-1", true);
        assert_eq!(shown_within(&s, &key, true), Shown::NotRun);
        assert!(review(&mut s, &key).is_ok());
    }

    #[test]
    fn a_started_proposal_never_starts_again() {
        let (mut s, proposal, key) = offered();
        review(&mut s, &key).unwrap();
        prepared(&mut s, &key, "task-1");
        let started = check_start_within(&s, "task-1", true).unwrap().unwrap();
        consume(&mut s, &started);
        assert_eq!(shown_within(&s, &key, true), Shown::Submitted);
        // Another click, a duplicate event, the task's end, the same call delivered again.
        assert!(check_start_within(&s, "task-1", true).is_err());
        consume(&mut s, &started);
        task_ended_within(&mut s, "task-1", true);
        report(&mut s, &[(&proposal, false)]);
        assert_eq!(stage(&s, &key), Stage::Submitted);
        assert_eq!(review(&mut s, &key).err(), Some(SUBMITTED));
        assert_eq!(task_of(&s, &key).as_deref(), Some("task-1"), "View task");
        // A restart after: still Submitted, never expired, never offered again.
        s.copilot.destination = runtime("r1", 2);
        report(&mut s, &[(&proposal, true)]);
        assert_eq!(shown_within(&s, &key, true), Shown::Submitted);
    }

    #[test]
    fn dismissed_and_expired_proposals_are_final() {
        let (mut s, _, key) = offered();
        dismiss(&mut s, &key);
        assert_eq!(shown_within(&s, &key, true), Shown::Dismissed);
        assert_eq!(review(&mut s, &key).err(), Some(DISMISSED));
        // Not while its dialog is open.
        let (mut s, _, key) = offered();
        review(&mut s, &key).unwrap();
        dismiss(&mut s, &key);
        assert_eq!(stage(&s, &key), Stage::Reviewing);
        // Expired: neither dismissed nor reviewed.
        let (mut s, _, key) = offered();
        s.connected = false;
        sweep_within(&mut s, true);
        dismiss(&mut s, &key);
        assert_eq!(stage(&s, &key), Stage::Expired(STALE));
    }

    #[test]
    fn each_card_is_its_own_proposal_in_its_own_conversation() {
        let (mut s, first, key) = offered();
        let mut second = first.clone();
        second.session_id = "S2".into();
        second.name = "Rotate logs".into();
        report(&mut s, &[(&first, false), (&second, false)]);
        let other = Key::of(&second);
        assert_ne!(key, other, "the same call id in another conversation");
        assert_eq!(s.copilot.proposals.len(), 2);
        review(&mut s, &key).unwrap();
        prepared(&mut s, &key, "task-1");
        let started = check_start_within(&s, "task-1", true).unwrap().unwrap();
        consume(&mut s, &started);
        assert_eq!(shown_within(&s, &key, true), Shown::Submitted);
        assert_eq!(shown_within(&s, &other, true), Shown::NotRun);
        assert_eq!(
            review(&mut s, &other).err(),
            Some(BUSY),
            "while a task runs"
        );
        s.scripts.active = None;
        task_ended_within(&mut s, "task-1", true);
        assert_eq!(shown_within(&s, &key, true), Shown::Submitted);
        assert_eq!(review(&mut s, &other).unwrap().snippet.name, "Rotate logs");
        assert_eq!(s.scripts.proposal.as_ref(), Some(&other));
    }

    #[test]
    fn administrator_work_is_named_before_and_at_the_start() {
        let (mut s, mut proposal, _) = offered();
        proposal.call_id = "call-admin".into();
        proposal.administrator = true;
        report(&mut s, &[(&proposal, false)]);
        let key = Key::of(&proposal);
        let template = review(&mut s, &key).unwrap();
        s.scripts.template = Some(template);
        let named = "This task will run as administrator on Web (deploy@web.example.net:22).";
        assert_eq!(dialog_privilege(&s), named);
        prepared(&mut s, &key, "task-1");
        assert_eq!(start_privilege(&s), "", "until its check says how it runs");
        // As root, whether by sudo with or without a password: the worker reports uid 0.
        s.scripts
            .runs_as
            .insert(("task-1".into(), "server-1".into()), 0);
        assert_eq!(start_privilege(&s), named);

        // Not asked for, but the account is root: still named, at the start.
        let (mut s, _, key) = offered();
        review(&mut s, &key).unwrap();
        s.scripts.template = Some(template_of(&s, &key));
        assert_eq!(dialog_privilege(&s), "");
        prepared(&mut s, &key, "task-2");
        s.scripts
            .runs_as
            .insert(("task-2".into(), "server-1".into()), 0);
        assert!(start_privilege(&s).contains("as administrator"));
        s.scripts
            .runs_as
            .insert(("task-2".into(), "server-1".into()), 1000);
        assert_eq!(start_privilege(&s), "", "an ordinary account");
        // A task no proposal made shows nothing new.
        s.scripts.active = Some("someone-else".into());
        assert_eq!(start_privilege(&s), "");
    }

    fn template_of(s: &State, key: &Key) -> Template {
        template(&s.copilot.proposals[key].proposal)
    }

    #[test]
    fn nothing_here_starts_or_submits_a_task() {
        let (mut s, _, key) = offered();
        review(&mut s, &key).unwrap();
        prepared(&mut s, &key, "task-1");
        end_review_within(&mut s, true);
        sweep_within(&mut s, true);
        assert!(!s.scripts.submitted && !s.scripts.auto_submit);
        assert_eq!(
            stage(&s, &key),
            Stage::Checked,
            "only the start consumes it"
        );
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
            "Task proposal",
            "Preparing a task…",
            "Not run",
            "Dismissed. Nothing ran.",
            "1 more line",
            "Nothing runs until you review it and start it yourself.",
            "Review task…",
            "Proposed by the copilot. Nothing has run. Edit the script if needed, check the target, then start the task yourself.",
            WITHDRAWN,
            SUBMITTED,
            DISMISSED,
            NOT_REVIEWING,
            "Under review",
            "Checked",
            "Submitted",
            "Dismissed",
            "Expired",
            "View task",
            "Open in the task dialog. Nothing has run.",
            "Its target was checked. Nothing runs until you start the task.",
            "You started this task. Its task record shows whether it ran and how it ended.",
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
        assert_eq!(
            translate_for(
                "This task will run as administrator on Web (deploy@web.example.net:22).",
                SimplifiedChinese
            ),
            "此任务将以管理员身份在 Web（deploy@web.example.net:22）上运行。"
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
        let (_, mut proposal) = connected(Level::AskBeforeContent);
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
