//! Git requests run on the connection's worker. Native repositories use Devet
//! directly. SSH uses the same status and diff models with a POSIX transport.
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use arcnix_core::automation::remote_tasks::quote;
use arcnix_core::connection::local_desktop::Target;
use arcnix_core::connection::remote::{CommandStream, RemoteSession};
use devet_git::{Change, Group, Job, Outcome, Patch, Status};
use i18n::desktop::{bind, icon_action};

use super::*;
use crate::server_apps_worker::{Action as AppAction, Reply};

const MAX_MESSAGE: usize = 4096;
const MAX_FILES: usize = 1000;
const MAX_LINES: usize = 1500;

enum Task {
    Refresh,
    Compare(Change),
    Toggle(Change),
    Commit(String),
}

pub(crate) struct Request {
    workspace: String,
    snapshot: Option<Arc<Status>>,
    task: Task,
}

pub(crate) enum Report {
    Status(Arc<Status>, bool),
    Diff(Arc<Preview>),
}

pub(crate) struct Preview {
    path: String,
    group: Group,
    lines: Vec<devet_git::Line>,
    additions: usize,
    removals: usize,
}

fn snapshot(status: Status, committed: bool) -> Result<Report> {
    ensure!(
        status.changes.len() <= MAX_FILES,
        "More than 1,000 changed paths. Narrow the change set before using Source Control."
    );
    Ok(Report::Status(Arc::new(status), committed))
}

fn preview(change: &Change, mut patch: Patch) -> Report {
    if patch.lines.len() > MAX_LINES {
        patch.lines.truncate(MAX_LINES);
        patch.lines.push(devet_git::Line {
            number: MAX_LINES,
            style: "meta",
            text: "Preview limited to 1,500 lines".into(),
            hunk: None,
        });
    }
    Report::Diff(Arc::new(Preview {
        path: change.path.display().to_string(),
        group: change.group,
        lines: patch.lines,
        additions: patch.additions,
        removals: patch.removals,
    }))
}

pub(crate) fn native(
    target: &Target,
    request: Request,
    active: &dyn Fn() -> bool,
) -> Result<Report> {
    ensure!(
        matches!(target, Target::Native),
        "Git requires a read-write native desktop or SSH connection."
    );
    ensure!(active(), "Workspace disconnected");
    #[cfg(windows)]
    let workspace = local_desktop::windows_host::physical(&request.workspace)?;
    #[cfg(not(windows))]
    let workspace = std::path::PathBuf::from(&request.workspace);
    let result = match &request.task {
        Task::Refresh => devet_git::run(0, &workspace, Job::Refresh),
        task => {
            let old = request
                .snapshot
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("Refresh Source Control first"))?;
            // A folder opened inside a worktree can be replaced by a nested
            // repository, or its original marker may have disappeared.
            let Outcome::Update(now) = devet_git::run(0, &workspace, Job::Refresh)
                .result
                .map_err(anyhow::Error::msg)?
            else {
                bail!("Unexpected Git response");
            };
            ensure!(
                old.root == now.root && old.head == now.head && old.branch == now.branch,
                "Repository changed. Refresh Source Control."
            );
            ensure!(active(), "Workspace disconnected");
            let job = match task {
                Task::Compare(change) => Job::Diff(change.clone()),
                Task::Toggle(change) => Job::Toggle(change.clone()),
                Task::Commit(message) => {
                    valid_message(message)?;
                    old.commit(message.clone())
                }
                Task::Refresh => unreachable!(),
            };
            devet_git::run_at(0, &old.root, job)
        }
    };
    ensure!(active(), "Workspace disconnected");
    match (result.result.map_err(anyhow::Error::msg)?, request.task) {
        (Outcome::Update(status), task) => snapshot(status, matches!(task, Task::Commit(_))),
        (Outcome::Diff(patch), Task::Compare(change)) => Ok(preview(&change, patch)),
        _ => bail!("Unexpected Git response"),
    }
}

fn valid_message(message: &str) -> Result<()> {
    ensure!(
        !message.trim().is_empty() && !message.contains('\0') && message.len() <= MAX_MESSAGE,
        "Enter a commit message of up to 4,096 bytes."
    );
    Ok(())
}

const GIT: &str = "git --no-pager --literal-pathspecs -c core.fsmonitor=false -c color.ui=false";
const STATUS: &str =
    "status --porcelain=v2 --branch -z --untracked-files=all --renames --ignore-submodules=dirty";
const DIFF: &str = "diff --no-ext-diff --no-textconv --no-color --submodule=short --unified=3";

fn command(root: &str, args: &str, discover: bool, for_commit: bool) -> Result<String> {
    ensure!(
        (root.starts_with('/') || (discover && root == ".")) && !root.contains(['\0', '\r', '\n']),
        "Invalid repository path"
    );
    let mut script = format!(
        "unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES CDPATH; export GIT_TERMINAL_PROMPT=0 GIT_OPTIONAL_LOCKS=0 LC_ALL=C; cd {} || exit 125; ",
        quote(root)
    );
    if !discover {
        script.push_str(&format!("test -d .git || test -f .git || exit 125; test \"$({GIT} rev-parse --show-toplevel)\" = \"$(pwd -P)\" || exit 125; "));
    }
    if for_commit {
        script.push_str(&format!("dir=$({GIT} rev-parse --git-dir) || exit 125; for marker in MERGE_HEAD CHERRY_PICK_HEAD REVERT_HEAD REBASE_HEAD rebase-merge rebase-apply sequencer; do test ! -e \"$dir/$marker\" || exit 124; done; "));
    }
    script.push_str(&format!("exec {GIT} {args}"));
    Ok(script)
}

fn paths(change: &Change) -> Result<String> {
    let mut paths = String::new();
    for file in std::iter::once(change.path.as_path()).chain(change.previous()) {
        let path = file
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("Invalid Git path"))?;
        ensure!(
            path.split('/').all(|p| !matches!(p, "" | "." | "..")),
            "Invalid Git path"
        );
        paths.push(' ');
        paths.push_str(&quote(path));
    }
    Ok(paths)
}

pub(crate) fn remote(
    session: &RemoteSession,
    request: Request,
    active: &dyn Fn() -> bool,
) -> Result<Report> {
    let run = |script: String, input: Option<&[u8]>, no_index: bool| -> Result<String> {
        ensure!(active(), "Workspace disconnected");
        let mut data = Vec::new();
        let output =
            session.exec_stream(&script, input, Duration::from_secs(30), |stream, bytes| {
                if matches!(stream, CommandStream::Stdout) && data.len() <= 2 * 1024 * 1024 {
                    data.extend_from_slice(bytes);
                }
            })?;
        ensure!(active(), "Workspace disconnected");
        match output.exit_code {
            0 => {}
            1 if no_index => {}
            124 => bail!("Finish the current Git operation first."),
            125 => bail!("Repository changed. Refresh Source Control."),
            _ => bail!(
                "{}",
                output
                    .stderr
                    .lines()
                    .find(|s| !s.is_empty())
                    .unwrap_or("Git command failed")
                    .chars()
                    .take(400)
                    .collect::<String>()
            ),
        }
        ensure!(data.len() <= 2 * 1024 * 1024, "Git output exceeds 2 MiB.");
        Ok(String::from_utf8(data)?)
    };
    run_posix(request, run)
}

fn run_posix(
    request: Request,
    run: impl Fn(String, Option<&[u8]>, bool) -> Result<String>,
) -> Result<Report> {
    let top = run(
        command(&request.workspace, "rev-parse --show-toplevel", true, false)?,
        None,
        false,
    )?;
    let root = top.trim_end_matches(['\r', '\n']);
    let status = || -> Result<Status> {
        let data = run(command(root, STATUS, false, false)?, None, false)?;
        let now =
            devet_git::parse_porcelain_v2(Path::new(root), &data).map_err(anyhow::Error::msg)?;
        ensure!(
            !now.branch.is_empty() && !now.head.is_empty(),
            "Invalid Git status"
        );
        Ok(now)
    };
    let now = status()?;
    if matches!(request.task, Task::Refresh) {
        return snapshot(now, false);
    }
    let Some(old) = request.snapshot else {
        bail!("Refresh Source Control first");
    };
    ensure!(
        old.root == now.root && old.branch == now.branch && old.head == now.head,
        "Repository changed. Refresh Source Control."
    );
    let committed = matches!(request.task, Task::Commit(_));
    match request.task {
        Task::Compare(change) => {
            ensure!(
                now.changes.contains(&change),
                "File changed. Refresh Source Control."
            );
            let flag = match change.group {
                Group::Untracked => "--no-index -- /dev/null",
                Group::Staged => "--cached --",
                Group::Changes => "--",
            };
            let args = format!("{DIFF} {flag}{}", paths(&change)?);
            let data = run(
                command(root, &args, false, false)?,
                None,
                change.group == Group::Untracked,
            )?;
            return Ok(preview(&change, devet_git::parse_patch(&data)));
        }
        Task::Toggle(change) => {
            ensure!(
                now.changes.contains(&change),
                "File changed. Refresh Source Control."
            );
            ensure!(
                change.kind != 'U',
                "Resolve conflicts in the terminal first."
            );
            let action = if change.group == Group::Staged {
                "reset -q --"
            } else {
                "add --"
            };
            run(
                command(root, &format!("{action}{}", paths(&change)?), false, false)?,
                None,
                false,
            )?;
        }
        Task::Commit(message) => {
            valid_message(&message)?;
            ensure!(
                now.staged().next().is_some() && old.staged().eq(now.staged()),
                "Index changed. Refresh and review staged changes."
            );
            run(
                command(root, "commit -F -", false, true)?,
                Some(message.as_bytes()),
                false,
            )?;
        }
        Task::Refresh => unreachable!(),
    }
    snapshot(status()?, committed)
}
#[derive(Clone, Default)]
pub(crate) struct Scm {
    pending: Option<u64>,
    status: Option<Arc<Status>>,
    preview: Option<Arc<Preview>>,
    diff_window: Option<u32>,
    message: String,
    feedback: String,
}

impl Scm {
    pub(crate) fn close_diff(&mut self) {
        self.preview = None;
        self.diff_window = None;
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

pub(crate) fn close_diff(s: &mut State) {
    s.desktop_editor.scm.close_diff();
}

fn scm(s: &State) -> &Scm {
    &s.desktop_editor.scm
}

fn enabled(s: &State) -> bool {
    scm(s).pending.is_none()
        && s.dialog.is_none()
        && s.connected
        && !s.demo_read_only()
        && !explorer::workspace(s).is_empty()
        && !s.system_task_running
}

fn submit(ui: &Ui, task: Task) {
    let Some(request) = ui.state.with(|s| {
        if !enabled(s) {
            return None;
        }
        Some(Request {
            workspace: explorer::workspace(s).into(),
            snapshot: scm(s).status.clone(),
            task,
        })
    }) else {
        return;
    };
    let compare = matches!(request.task, Task::Compare(_));
    let serial = ui.submit_worker(Action::ServerApps(AppAction::Git(Box::new(request))));
    ui.state.revise(|s| {
        let window = s.desktop_editor.groups.current;
        let pane = &mut s.desktop_editor.scm;
        pane.feedback.clear();
        pane.diff_window = compare.then_some(window);
        pane.preview = None;
        match serial {
            Ok(serial) => pane.pending = Some(serial),
            Err((_, error)) => pane.feedback = error.into(),
        }
    });
}

pub(crate) fn activate(ui: &Ui) {
    submit(ui, Task::Refresh);
}

pub(crate) fn apply(
    session: &mut SessionMut<'_>,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> Option<std::result::Result<Reply, String>> {
    let pane = &mut session.desktop_editor.scm;
    if pane.pending != Some(serial) {
        return match result {
            Ok(Reply::Git(_)) => None,
            other => Some(other),
        };
    }
    pane.pending = None;
    match result {
        Ok(Reply::Git(Report::Status(snapshot, committed))) => {
            pane.status = Some(snapshot);
            if committed {
                pane.message.clear();
                pane.feedback = "Commit created".into();
            }
        }
        Ok(Reply::Git(Report::Diff(patch))) => {
            if pane.diff_window.is_some() {
                pane.preview = Some(patch);
            }
        }
        Err(error) => {
            pane.feedback = error.chars().take(400).collect();
        }
        _ => pane.feedback = "Unexpected Git response".into(),
    }
    None
}

fn changes(ui: Ui, group: Group) -> impl Widget {
    let state = ui.state;
    let items = state
        .map(move |s| {
            scm(s)
                .status
                .iter()
                .flat_map(|v| v.changes.iter())
                .filter(|c| c.group == group)
                .cloned()
                .collect::<Vec<_>>()
        })
        .with_partial_eq();
    let staged = group == Group::Staged;
    col().class("scm-section").fill((
        row().class("scm-section-heading").fill((
            text().content(bind(group.title())),
            text()
                .class("scm-count")
                .content(state.map(move |_| items.with(|rows| rows.len().to_string()))),
        )),
        each(items)
            .key(|file| file.path.display().to_string())
            .children(move |item| {
                let file = item.value;
                let compare = ui.clone();
                let toggle = ui.clone();
                row().class("scm-file").fill((
                    sapid::button()
                        .class("scm-path")
                        .enabled(state.map(enabled))
                        .name(file.map(|c| c.path.display().to_string()))
                        .fill((
                            text()
                                .class(file.map(|c| format!("scm-kind scm-kind-{}", c.kind)))
                                .content(file.map(|c| c.kind.to_string())),
                            text().class("scm-label").content(file.map(|c| {
                                if let Some(old) = c.previous() {
                                    format!("{} → {}", old.display(), c.path.display())
                                } else {
                                    c.path.display().to_string()
                                }
                            })),
                        ))
                        .on_press(move || submit(&compare, Task::Compare(file.get()))),
                    icon_action(
                        if staged {
                            "Unstage changes"
                        } else {
                            "Stage changes"
                        },
                        if staged { Icon::Minus } else { Icon::Plus },
                    )
                    .class(if staged {
                        "icon-button scm-unstage"
                    } else {
                        "icon-button scm-stage"
                    })
                    .enabled(state.map(move |s| {
                        enabled(s) && s.file_pending.is_none() && file.with(|c| c.kind != 'U')
                    }))
                    .on_press(move || submit(&toggle, Task::Toggle(file.get()))),
                ))
            }),
    ))
}

pub(crate) fn pane(ui: Ui) -> impl Widget {
    let state = ui.state;
    let refresh = ui.clone();
    let commit_ui = ui.clone();
    col().class("editor-explorer scm-pane").fill((
        row().class("explorer-header").fill((
            text().content(bind("Source control")),
            icon_action("Refresh", Icon::Refresh)
                .class("icon-button scm-refresh")
                .enabled(state.map(enabled))
                .on_press(move || activate(&refresh)),
        )),
        row().class("scm-branch").fill((
            icons::glyph(Icon::Branch),
            text().class("scm-branch-name").content(state.map(|s| {
                scm(s)
                    .status
                    .as_ref()
                    .map(|st| {
                        if st.upstream.is_empty() {
                            st.branch.clone()
                        } else {
                            format!("{}  ↑{} ↓{}", st.branch, st.ahead, st.behind)
                        }
                    })
                    .unwrap_or_default()
            })),
        )),
        text()
            .class("scm-root")
            .selectable(true)
            .content(state.map(|s| {
                scm(s)
                    .status
                    .as_ref()
                    .map(|st| st.root.display().to_string())
                    .unwrap_or_default()
            })),
        input()
            .class("scm-message")
            .name(bind("Commit message"))
            .semantics(Some(Box::new(Semantics {
                placeholder: Some(i18n::desktop::translate("Commit message")),
                ..Default::default()
            })))
            .enabled(state.map(enabled))
            .value(state.map(|s| scm(s).message.clone()))
            .on(value_changed, move |event| {
                if let Event::ValueChanged { value, .. } = event {
                    state.revise(|s| s.desktop_editor.scm.message = value);
                }
            }),
        sapid::button()
            .class("button primary scm-commit")
            .label(bind("Commit staged changes"))
            .enabled(state.map(|s| {
                enabled(s)
                    && s.file_pending.is_none()
                    && valid_message(&scm(s).message).is_ok()
                    && scm(s).status.as_ref().is_some_and(|st| {
                        st.operation.is_none()
                            && st.staged().next().is_some()
                            && !st.changes.iter().any(|c| c.kind == 'U')
                    })
            }))
            .on_press(move || {
                submit(
                    &commit_ui,
                    Task::Commit(state.with(|s| scm(s).message.clone())),
                )
            }),
        text().class("scm-feedback").content(state.map(|s| {
            let pane = scm(s);
            let label = if s.demo_read_only() {
                "Git requires a read-write desktop"
            } else if pane.pending.is_some() {
                "Loading…"
            } else if !pane.feedback.is_empty() {
                &pane.feedback
            } else if pane.status.as_ref().is_some_and(|st| st.changes.is_empty()) {
                "Working tree clean"
            } else if s.desktop_editor.documents.values().any(|e| e.dirty) {
                "Git uses saved files only"
            } else {
                ""
            };
            i18n::desktop::translate(label)
        })),
        col().class("scm-sections").fill((
            changes(ui.clone(), Group::Staged),
            changes(ui.clone(), Group::Changes),
            changes(ui, Group::Untracked),
        )),
    ))
}

pub(crate) fn diff(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    when(
        state.map(move |s| scm(s).diff_window == Some(window) && scm(s).preview.is_some()),
        move || {
            let lines = state
                .map(|s| {
                    scm(s)
                        .preview
                        .as_ref()
                        .map(|p| p.lines.clone())
                        .unwrap_or_default()
                })
                .with_partial_eq();
            col().class("scm-diff").fill((
                row().class("scm-diff-header").fill((
                    text().class("scm-diff-label").content(state.map(|s| {
                        scm(s)
                            .preview
                            .as_ref()
                            .map(|p| {
                                format!(
                                    "{}  ·  {}",
                                    i18n::desktop::translate(p.group.title()),
                                    p.path
                                )
                            })
                            .unwrap_or_default()
                    })),
                    text().class("scm-additions").content(state.map(|s| {
                        scm(s)
                            .preview
                            .as_ref()
                            .map(|p| format!("+{}", p.additions))
                            .unwrap_or_default()
                    })),
                    text().class("scm-removals").content(state.map(|s| {
                        scm(s)
                            .preview
                            .as_ref()
                            .map(|p| format!("−{}", p.removals))
                            .unwrap_or_default()
                    })),
                    icon_action("Close diff", Icon::Close)
                        .class("icon-button scm-close")
                        .on_press(move || state.revise(close_diff)),
                )),
                col()
                    .class("scm-lines")
                    .fill(each(lines).key(|line| line.number).children(move |item| {
                        text()
                            .class(
                                item.value
                                    .map(|line| format!("scm-line scm-{}", line.style)),
                            )
                            .selectable(true)
                            .content(item.value.map(|line| line.text.clone()))
                    })),
            ))
        },
    )
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn remote_paths_and_commit_messages_remain_data() {
        let root = Path::new("/repo");
        let status = devet_git::parse_porcelain_v2(
            root,
            "# branch.head main\0# branch.oid (initial)\0? -n 'quoted' $(1).txt\0",
        )
        .unwrap();
        let command_line = command(
            "/repo's work",
            &format!("add --{}", paths(&status.changes[0]).unwrap()),
            false,
            false,
        )
        .unwrap();
        assert!(command_line.contains(r"cd '/repo'\''s work'"));
        assert!(command_line.ends_with(r"add -- '-n '\''quoted'\'' $(1).txt'"));
        assert!(command_line.contains("--literal-pathspecs"));
        assert!(command("/repo\nother", STATUS, false, false).is_err());
        assert!(valid_message(" \n ").is_err());
        assert!(valid_message(&"🦀".repeat(MAX_MESSAGE)).is_err());
    }

    #[test]
    fn remote_commit_rejects_a_different_staged_blob() {
        let old = "# branch.head main\0# branch.oid (initial)\x001 A. N... 000000 100644 100644 0000 1234 test.txt\0";
        let snapshot = devet_git::parse_porcelain_v2(Path::new("/repo"), old).unwrap();
        let req = Request {
            workspace: "/repo".into(),
            snapshot: Some(Arc::new(snapshot)),
            task: Task::Commit("reviewed".into()),
        };
        let response = run_posix(req, |script, _, _| {
            if script.ends_with(STATUS) {
                return Ok(old.replace("1234", "9876"));
            }
            assert!(script.ends_with("rev-parse --show-toplevel"));
            Ok("/repo\n".into())
        });
        assert!(
            response
                .err()
                .unwrap()
                .to_string()
                .contains("Index changed")
        );
    }

    #[test]
    fn native_git_roundtrip_uses_devet_index_and_diff() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let git = |args: &[&str]| -> Result<()> {
            let output = Command::new("git").current_dir(root).args(args).output()?;
            ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        };
        git(&["init", "-q", "--initial-branch=main"])?;
        git(&["config", "user.name", "Source control tests"])?;
        git(&["config", "user.email", "tests@example.invalid"])?;
        git(&["config", "commit.gpgSign", "false"])?;
        git(&["config", "core.hooksPath", ".git/no-hooks"])?;
        let subfolder = root.join("src");
        std::fs::create_dir(&subfolder)?;
        let workspace = subfolder.to_str().unwrap().to_owned();
        #[cfg(windows)]
        let workspace = format!("/{}", workspace.replace('\\', "/"));
        let request = |snapshot, task| Request {
            workspace: workspace.clone(),
            snapshot,
            task,
        };
        assert!(
            native(&Target::ReadOnlyHost, request(None, Task::Refresh), &|| {
                true
            })
            .is_err()
        );
        let execute = |snapshot, task| native(&Target::Native, request(snapshot, task), &|| true);
        std::fs::write(root.join("hello world.txt"), "original\n")?;
        let Report::Status(first, false) = execute(None, Task::Refresh)? else {
            unreachable!()
        };
        let new = first.changes[0].clone();
        assert_eq!(new.group, Group::Untracked);
        let Report::Status(second, false) = execute(Some(first), Task::Toggle(new))? else {
            unreachable!()
        };
        let staged = second.staged().next().unwrap().clone();
        let Report::Diff(diff) = execute(Some(second.clone()), Task::Compare(staged.clone()))?
        else {
            unreachable!()
        };
        assert_eq!(diff.additions, 1);
        let Report::Status(third, false) = execute(Some(second), Task::Toggle(staged))? else {
            unreachable!()
        };
        assert_eq!(third.changes[0].group, Group::Untracked);
        let Report::Status(fourth, false) =
            execute(Some(third.clone()), Task::Toggle(third.changes[0].clone()))?
        else {
            unreachable!()
        };
        let Report::Status(done, true) =
            execute(Some(fourth), Task::Commit("First commit".into()))?
        else {
            unreachable!()
        };
        assert!(done.changes.is_empty());
        assert_eq!(done.branch, "main");
        Ok(())
    }
}
