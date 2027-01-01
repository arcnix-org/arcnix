//! Workspace search is scoped to this connection's editor, even when parked.
use std::collections::BTreeSet;

use devet_pattern::Options;
use i18n::desktop::{bind, translate};

use super::*;
use crate::server_apps_worker::{Action as AppAction, Reply};

#[path = "search_worker.rs"]
mod engine;
pub(crate) use engine::{Outcome, Request, run};
use engine::{Query, Report, Task};

#[derive(Clone)]
struct PendingSearch {
    serial: u64,
    writing: bool,
    cancel: Arc<AtomicBool>,
}

#[derive(Default, Clone)]
pub(crate) struct WorkspaceSearch {
    query: Query,
    pending: Option<PendingSearch>,
    report: Option<Arc<Report>>,
    revision: u64,
    selected: BTreeSet<usize>,
    rows: Arc<str>,
    message: String,
    jump: Option<(usize, usize)>,
}

impl WorkspaceSearch {
    pub(crate) fn applying(&self) -> bool {
        self.pending.as_ref().is_some_and(|job| job.writing)
    }
    pub(crate) fn reset(&mut self) {
        if self.applying() {
            return;
        }
        if let Some(job) = self.pending.take() {
            job.cancel.store(true, Ordering::Release);
        }
        *self = Self::default();
    }
    fn edit(&mut self, f: impl FnOnce(&mut Query)) {
        if self.applying() {
            return;
        }
        let mut query = self.query.clone();
        self.reset();
        f(&mut query);
        self.query = query;
    }
    fn show(&mut self, revision: u64, report: Arc<Report>) {
        self.selected.clear();
        self.revision = revision;
        let mut groups = vec![];
        for (i, file) in report.files.iter().enumerate() {
            let path = file
                .original
                .path
                .strip_prefix(report.root.trim_end_matches('/'))
                .unwrap_or(&file.original.path)
                .trim_start_matches('/');
            let enabled = !report.truncated
                && file
                    .changed
                    .as_ref()
                    .is_some_and(|new| new != &file.original.content);
            if enabled {
                self.selected.insert(i);
            }
            let hits = file
                .hits
                .iter()
                .map(|h| (&h.line, &h.left, &h.matched, &h.right, &h.replacement))
                .collect::<Vec<_>>();
            groups.push((path, enabled, file.draft, hits));
        }
        self.rows = serde_json::json!([revision, report.preview, groups])
            .to_string()
            .into();
        self.report = Some(report);
    }
    fn summary(&self) -> String {
        if let Some(job) = &self.pending {
            return translate(if job.writing {
                "Applying replacements…"
            } else {
                "Searching…"
            });
        }
        if !self.message.is_empty() {
            return self.message.clone();
        }
        let Some(r) = &self.report else {
            return translate(
                "UTF-8 files up to 1 MiB. Skips links, dependencies and build folders.",
            );
        };
        let mut info = format!(
            "{} {} · {} {}",
            r.count,
            translate(if r.count == 1 { "match" } else { "matches" }),
            r.files.len(),
            translate(if r.files.len() == 1 { "file" } else { "files" })
        );
        if r.skipped > 0 {
            info.push_str(&format!(" · {} {}", r.skipped, translate("skipped")));
        }
        if r.truncated {
            info.push_str(&format!(
                "\n{}",
                translate("Partial results. Narrow the search to replace.")
            ));
        }
        if r.preview && r.files.iter().any(|f| f.draft) {
            info.push_str(&format!(
                "\n{}",
                translate("Unsaved files are excluded from replacement.")
            ));
        }
        info
    }
}

fn current(s: &State) -> &WorkspaceSearch {
    &s.desktop_editor.search
}

fn start(ui: &Ui, task: Task) {
    let writing = matches!(task, Task::Replace(..));
    let cancel = Arc::new(AtomicBool::new(false));
    let request = Box::new(Request {
        task,
        cancel: cancel.clone(),
    });
    match ui.submit_read(Action::ServerApps(AppAction::EditorSearch(request))) {
        Ok(serial) => ui.state.revise(|s| {
            if writing {
                s.file_pending = Some(serial);
            }
            let v = &mut s.desktop_editor.search;
            v.edit(|_| {});
            v.pending = Some(PendingSearch {
                serial,
                writing,
                cancel,
            });
        }),
        Err(e) => ui
            .state
            .revise(|s| s.desktop_editor.search.message = e.into()),
    }
}

fn can_find(s: &State) -> bool {
    available(s)
        && !s.desktop_editor.explorer.root.is_empty()
        && current(s).pending.is_none()
        && !current(s).query.text.is_empty()
}

fn find(ui: &Ui, preview: bool) {
    if !ui
        .state
        .with(|s| can_find(s) && (!preview || !s.demo_read_only()))
    {
        return;
    }
    let task = ui.state.with(|s| {
        let query = current(s).query.clone();
        if query.text.len() > 4096 || query.replacement.len() > 4096 {
            return Err("Search input exceeds 4 KiB");
        }
        let root = s.desktop_editor.explorer.root.clone();
        let mut drafts = BTreeMap::new();
        let mut total = 0;
        for doc in s
            .desktop_editor
            .documents
            .values()
            .filter(|e| e.dirty && !e.path.is_empty() && e.epoch == s.epoch)
        {
            total += doc.buffer.text().len();
            if total > engine::MAX_SNAPSHOTS {
                return Err("Save pending changes first");
            }
            drafts.insert(doc.path.clone(), doc.buffer.text().to_owned());
        }
        Ok(Task::Find {
            root,
            query,
            preview,
            drafts,
        })
    });
    match task {
        Ok(task) => start(ui, task),
        Err(error) => ui.state.revise(|s| {
            s.desktop_editor.search.edit(|_| {});
            s.desktop_editor.search.message = translate(error);
        }),
    }
}

fn can_write(s: &State) -> bool {
    can_find(s)
        && file_context::can_change_files(s, true)
        && !busy(s)
        && !current(s).selected.is_empty()
}

fn replace(ui: &Ui) {
    if !ui.state.with(can_write) {
        return;
    }
    let task = ui.state.with(|s| {
        let v = current(s);
        let report = v.report.as_ref()?;
        for &i in &v.selected {
            let before = &report.files.get(i)?.original;
            if office_sync::uploading(s, &before.path)
                || s.desktop_editor
                    .documents
                    .values()
                    .chain(s.remote_editor.iter())
                    .any(|editor| {
                        editor.targets(&before.path)
                            && (editor.dirty
                                || editor.queued_read
                                || editor.pending.is_some()
                                || editor
                                    .document
                                    .as_ref()
                                    .is_none_or(|d| d.version != before.version))
                    })
            {
                return None;
            }
        }
        Some(Task::Replace(report.clone(), v.selected.clone()))
    });
    if let Some(task) = task {
        start(ui, task);
    } else {
        ui.state.revise(|s| {
            s.desktop_editor.search.message =
                translate("Files changed. Save or reload and preview again.")
        });
    }
}

pub(crate) fn apply(
    session: &mut SessionMut<'_>,
    serial: u64,
    result: Result<Reply, String>,
) -> Option<Result<Reply, String>> {
    let tabs = &mut *session.desktop_editor;
    let v = &mut tabs.search;
    if v.pending.as_ref().is_none_or(|p| p.serial != serial) {
        return match result {
            Ok(Reply::EditorSearch(_)) => None,
            other => Some(other),
        };
    }
    v.pending = None;
    if *session.file_pending == Some(serial) {
        *session.file_pending = None;
    }
    match result {
        Ok(Reply::EditorSearch(Outcome::Results(report))) => v.show(serial, report),
        Ok(Reply::EditorSearch(Outcome::Saved { documents, error })) => {
            v.message = format!(
                "{} {}",
                documents.len(),
                translate(if documents.len() == 1 {
                    "file updated"
                } else {
                    "files updated"
                })
            );
            if let Some(error) = error {
                v.message.push_str(&format!("\n{error}"));
            }
            for doc in documents {
                for e in tabs
                    .documents
                    .values_mut()
                    .chain(session.remote_editor.iter_mut())
                    .filter(|e| e.path == doc.path && !e.dirty && e.pending.is_none())
                {
                    if e.buffer.replace(&doc.content).is_err() {
                        e.buffer = crate::editor::devet::Buffer::open(&doc.path, &doc.content);
                    }
                    e.buffer.saved(&doc.path);
                    e.document = Some(doc.clone());
                    e.saved = true;
                    e.error.clear();
                    e.render_preview();
                }
            }
        }
        Ok(_) => v.message = "Invalid search response".into(),
        Err(e) => v.message = e,
    }
    None
}

pub(crate) fn reveal(s: &mut State) {
    let tabs = &mut s.desktop_editor;
    let v = &mut tabs.search;
    let Some((file, index)) = v.jump else {
        return;
    };
    let Some(found) = v.report.as_ref().and_then(|r| r.files.get(file)) else {
        return;
    };
    if let Some(e) = tabs
        .documents
        .values_mut()
        .find(|e| e.path == found.original.path && e.pending.is_none())
    {
        v.jump = None;
        if e.buffer.text() == found.original.content {
            e.buffer.reveal(found.hits[index].bytes.clone());
        } else {
            v.message = translate("Files changed. Save or reload and preview again.");
        }
    }
}

fn result_action(ui: &Ui, value: &str) {
    let Ok((revision, file, row)) = serde_json::from_str::<(u64, usize, Option<usize>)>(value)
    else {
        return;
    };
    let target = ui.state.revise(|s| {
        if !available(s) {
            return None;
        }
        let v = &mut s.desktop_editor.search;
        if revision != v.revision {
            return None;
        }
        let report = v.report.as_ref()?;
        let found = report.files.get(file)?;
        if let Some(index) = row {
            found.hits.get(index)?;
            v.jump = Some((file, index));
            Some(found.original.path.clone())
        } else {
            if !report.truncated
                && found
                    .changed
                    .as_ref()
                    .is_some_and(|after| after != &found.original.content)
                && !v.selected.remove(&file)
            {
                v.selected.insert(file);
            }
            None
        }
    });
    if let Some(path) = target {
        open_path(ui, &path, false);
        ui.state.revise(reveal);
    }
}

fn field(state: Cage<State>, replacement: bool) -> impl Widget {
    let label = if replacement { "Replace" } else { "Search" };
    input()
        .class(if replacement {
            "ws-replacement"
        } else {
            "ws-query"
        })
        .name(bind(label))
        .semantics(Some(Box::new(Semantics {
            placeholder: Some(translate(label)),
            ..Default::default()
        })))
        .enabled(state.map(|s| !current(s).applying()))
        .value(state.map(move |s| {
            let query = &current(s).query;
            if replacement {
                query.replacement.clone()
            } else {
                query.text.clone()
            }
        }))
        .on(value_changed, move |event| {
            if let Event::ValueChanged { value, .. } = event {
                state.revise(|s| {
                    s.desktop_editor.search.edit(|q| {
                        if replacement {
                            q.replacement = value
                        } else {
                            q.text = value
                        }
                    })
                });
            }
        })
}

fn option(
    state: Cage<State>,
    label: &'static str,
    symbol: &'static str,
    field: fn(&mut Options) -> &mut bool,
) -> impl Widget {
    sapid::button()
        .name(bind(label))
        .label(symbol)
        .class("ws-option")
        .pressed(state.map(move |s| {
            let mut options = current(s).query.options;
            *field(&mut options)
        }))
        .enabled(state.map(|s| !current(s).applying()))
        .on_press(move || {
            state.revise(|s| {
                s.desktop_editor.search.edit(|q| {
                    let value = field(&mut q.options);
                    *value = !*value;
                })
            })
        })
}

pub(crate) fn sidebar(ui: Ui) -> impl Widget {
    let state = ui.state;
    let search = ui.clone();
    let preview = ui.clone();
    let write = ui.clone();
    col().class("workspace-search editor-explorer").fill((
        row().class("explorer-header").fill((
            text().content(bind("Search")),
            option(state, "Match case", "Aa", |o| &mut o.case),
            option(state, "Whole word", "ab", |o| &mut o.word),
            option(state, "Regular expression", ".*", |o| &mut o.regex),
        )),
        text()
            .class("explorer-root")
            .content(state.map(|s| s.desktop_editor.explorer.root.clone())),
        col().class("ws-fields").fill((
            field(state, false),
            when(state.map(|s| !s.demo_read_only()), move || {
                field(state, true)
            }),
            row().class("ws-actions").fill((
                sapid::button()
                    .label(bind("Search"))
                    .class("button compact ws-run")
                    .enabled(state.map(can_find))
                    .on_press(move || find(&search, false)),
                when(state.map(|s| !s.demo_read_only()), move || {
                    let preview = preview.clone();
                    sapid::button()
                        .label(bind("Preview"))
                        .class("button compact ws-preview")
                        .enabled(state.map(can_find))
                        .on_press(move || find(&preview, true))
                }),
                when(
                    state.map(|s| current(s).pending.is_some() && !current(s).applying()),
                    move || {
                        sapid::button()
                            .label(bind("Cancel"))
                            .class("button compact ws-cancel")
                            .on_press(move || {
                                state.revise(|s| s.desktop_editor.search.edit(|_| {}))
                            })
                    },
                ),
            )),
            text()
                .class("ws-summary")
                .content(state.map(|s| current(s).summary())),
            when(
                state.map(|s| {
                    current(s)
                        .report
                        .as_ref()
                        .is_some_and(|r| r.preview && !r.truncated)
                        && !s.demo_read_only()
                }),
                move || {
                    let write = write.clone();
                    sapid::button()
                        .class("button primary compact ws-apply")
                        .label(state.map(|s| {
                            format!(
                                "{} ({})",
                                translate("Replace in files"),
                                current(s).selected.len()
                            )
                        }))
                        .enabled(state.map(can_write))
                        .on_press(move || replace(&write))
                },
            ),
        )),
        input()
            .class("ws-open hidden")
            .on(value_changed, move |event| {
                if let Event::ValueChanged { value, .. } = event {
                    result_action(&ui, &value);
                }
            }),
        text()
            .class("ws-data hidden")
            .content(state.map(|s| current(s).rows.to_string()).with_partial_eq()),
        text().class("ws-selected hidden").content(
            state
                .map(|s| serde_json::to_string(&current(s).selected).unwrap_or_default())
                .with_partial_eq(),
        ),
        view().class("ws-results"),
    ))
}
