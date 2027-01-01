//! One workspace per connection. Directory replies never change the Files pane.
use super::*;
use desktop_file_picker::parent;
use i18n::desktop::{bind, icon_action};

#[derive(Clone, Default)]
pub(crate) struct Tree {
    root: String,
    branches: BTreeMap<String, Vec<FileEntry>>,
    pending: BTreeMap<String, u64>,
    error: String,
    hidden: bool,
    search: bool,
    query: String,
}

#[derive(Clone, PartialEq)]
struct Node {
    file: FileEntry,
    depth: usize,
    expanded: bool,
}

impl Tree {
    pub(crate) fn awaiting(&self, path: &str, serial: u64) -> bool {
        self.pending.get(path) == Some(&serial)
    }
    pub(crate) fn listed(&mut self, path: String, result: Result<Vec<FileEntry>, String>) {
        self.pending.remove(&path);
        match result {
            Ok(mut files) => {
                files.retain(|e| !e.is_symlink);
                files.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));
                self.branches.insert(path, files);
            }
            Err(error) => self.error = error,
        }
    }
    fn rows(&self) -> Vec<Node> {
        let mut rows = vec![];
        let query = self.query.to_lowercase();
        let mut stack = vec![];
        if let Some(root) = self.branches.get(&self.root) {
            stack.extend(root.iter().rev().map(|f| (f, 0)));
        }
        while let Some((file, depth)) = stack.pop() {
            let children = self.branches.get(&file.path);
            if let Some(children) = children {
                stack.extend(children.iter().rev().map(|f| (f, depth + 1)));
            }
            if query.is_empty() || file.name.to_lowercase().contains(&query) {
                rows.push(Node {
                    file: file.clone(),
                    depth: if query.is_empty() { depth } else { 0 },
                    expanded: children.is_some() || self.pending.contains_key(&file.path),
                });
            }
        }
        rows
    }
}

fn tree(s: &State) -> &Tree {
    &s.desktop_editor.explorer
}
fn read(ui: &Ui, path: String, root: bool) {
    let result = ui.submit_read(Action::Children {
        remote: true,
        path: path.clone(),
    });
    ui.state.revise(|s| {
        let t = &mut s.desktop_editor.explorer;
        if root {
            t.root = path.clone();
            t.hidden = false;
            t.branches.clear();
            t.pending.clear();
            t.query.clear();
        }
        t.error.clear();
        match result {
            Ok(serial) => {
                t.pending.insert(path, serial);
            }
            Err(message) => t.error = message.to_owned(),
        }
    });
}

pub(crate) fn enter(ui: &Ui) {
    if let Some(path) = ui.state.with(|s| {
        if s.workspace_page.base() != WorkspacePage::Editor
            || !s.sftp_available
            || !tree(s).root.is_empty()
        {
            return None;
        }
        Some(
            selected_path(s, s.desktop_editor.groups.current)
                .and_then(parent)
                .unwrap_or_else(|| {
                    if s.remote_path.is_empty() {
                        ".".into()
                    } else {
                        s.remote_path.clone()
                    }
                }),
        )
    }) {
        read(ui, path, true);
    }
}

fn selected_path(s: &State, window: u32) -> Option<&str> {
    let tabs = &s.desktop_editor;
    let doc = tabs.documents.get(&tabs.groups.selected(window)?)?;
    (!doc.path.is_empty()).then_some(doc.path.as_str())
}

fn activate_entry(ui: &Ui, file: FileEntry) {
    if !file.is_dir {
        open_path(ui, &file.path, false);
        return;
    }
    let path = file.path;
    if ui.state.with(|s| !tree(s).query.is_empty()) {
        read(ui, path, true);
        return;
    }
    let collapsed = ui.state.revise(|s| {
        let t = &mut s.desktop_editor.explorer;
        let prefix = format!("{path}/");
        let expanded = t.pending.contains_key(&path) || t.branches.contains_key(&path);
        if expanded {
            t.pending
                .retain(|p, _| p != &path && !p.starts_with(&prefix));
            t.branches
                .retain(|p, _| p != &path && !p.starts_with(&prefix));
        }
        expanded
    });
    if !collapsed {
        read(ui, path, false);
    }
}

pub(super) fn rail(ui: Ui) -> impl Widget {
    let state = ui.state;
    let new = ui.clone();
    col().class("editor-rail").fill((
        sapid::button()
            .class("icon-button explorer-toggle")
            .name(bind("Toggle sidebar"))
            .pressed(state.map(|s| !tree(s).hidden && !tree(s).search))
            .fill(icons::glyph(Icon::Folder))
            .on_press(move || {
                state.revise(|s| {
                    let t = &mut s.desktop_editor.explorer;
                    t.hidden = !t.hidden && !t.search;
                    t.search = false;
                    t.query.clear();
                })
            }),
        sapid::button()
            .class("icon-button explorer-search")
            .name(bind("Search by filename"))
            .pressed(state.map(|s| tree(s).search && !tree(s).hidden))
            .fill(icons::glyph(Icon::Search))
            .on_press(move || {
                state.revise(|s| {
                    let t = &mut s.desktop_editor.explorer;
                    t.hidden = false;
                    t.search = !t.search;
                    t.query.clear();
                })
            }),
        icon_action("New document", Icon::Plus)
            .enabled(state.map(|s| available(s) && !s.demo_read_only()))
            .on_press(move || new_document(&new)),
        icon_action("Open file…", Icon::File)
            .enabled(state.map(can_browse))
            .on_press(move || browse(&ui)),
    ))
}

pub(super) fn sidebar(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    let up = ui.clone();
    let refresh = ui.clone();
    let rows = state.map(|s| tree(s).rows()).with_partial_eq();
    col()
        .class(state.map(|s| {
            if tree(s).hidden {
                "editor-explorer hidden"
            } else {
                "editor-explorer"
            }
            .to_owned()
        }))
        .fill((
            row().class("explorer-header").fill((
                text().content(bind("Explorer")),
                icon_action("Parent folder", Icon::Up)
                    .enabled(state.map(|s| parent(&tree(s).root).is_some()))
                    .on_press(move || {
                        if let Some(path) = state.with(|s| parent(&tree(s).root)) {
                            read(&up, path, true);
                        }
                    }),
                icon_action("Refresh", Icon::Refresh)
                    .on_press(move || read(&refresh, state.with(|s| tree(s).root.clone()), true)),
            )),
            when(state.map(|s| tree(s).search), move || {
                input()
                    .class("explorer-filter")
                    .name(bind("Filter expanded folders"))
                    .semantics(Some(Box::new(Semantics {
                        placeholder: Some(i18n::desktop::translate("Filter expanded folders")),
                        ..Default::default()
                    })))
                    .value(state.map(|s| tree(s).query.clone()))
                    .on(value_changed, move |e| {
                        if let Event::ValueChanged { value, .. } = e {
                            state.revise(|s| s.desktop_editor.explorer.query = value)
                        }
                    })
            }),
            text()
                .class("explorer-root")
                .content(state.map(|s| tree(s).root.clone())),
            text().class("explorer-message").content(state.map(|s| {
                let t = tree(s);
                if !t.error.is_empty() {
                    t.error.clone()
                } else if !t.pending.is_empty() {
                    i18n::desktop::translate("Loading…")
                } else {
                    String::new()
                }
            })),
            col()
                .class("explorer-tree")
                .fill(
                    each(rows)
                        .key(|n| n.file.path.clone())
                        .children(move |item| {
                            let node = item.value;
                            let ui = ui.clone();
                            sapid::button()
                                .name(node.map(|n| n.file.name.clone()))
                                .class(state.map(move |s| {
                                    node.with(|n| {
                                        let mut c = String::from("explorer-row");
                                        if n.file.is_dir {
                                            c.push_str(" directory");
                                        }
                                        if n.expanded {
                                            c.push_str(" expanded");
                                        }
                                        if selected_path(s, window) == Some(n.file.path.as_str()) {
                                            c.push_str(" current");
                                        }
                                        c
                                    })
                                }))
                                .enabled(state.map(move |s| {
                                    node.with(|n| {
                                        n.file.is_dir
                                            || (available(s)
                                                && !office_sync::uploading(s, &n.file.path))
                                    })
                                }))
                                .fill((
                                    text()
                                        .class("explorer-indent")
                                        .content(node.map(|n| "  ".repeat(n.depth))),
                                    icons::glyph(Icon::ChevronRight),
                                    text()
                                        .class(state.map(move |s| {
                                            node.with(|n| {
                                                file_browser::entry_icon_class(s, &n.file, true)
                                            })
                                        }))
                                        .content(""),
                                    text()
                                        .class("explorer-name")
                                        .content(node.map(|n| n.file.name.clone())),
                                ))
                                .on_press(move || activate_entry(&ui, node.get().file))
                        }),
                ),
        ))
}

pub(super) fn breadcrumbs(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    row()
        .class("editor-crumbs")
        .fill(file_browser::breadcrumb_bar(
            state,
            move |s| selected_path(s, window).unwrap_or(""),
            true,
            bind("File path"),
            move |s| selected_path(s, window).is_none(),
            true,
            move |path| {
                if !state.with(|s| selected_path(s, window) == Some(path.as_str())) {
                    read(&ui, path, true);
                }
            },
        ))
}
