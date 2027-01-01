//! One workspace per connection. Directory replies never change the Files pane.
use desktop_file_picker::parent;
use i18n::desktop::{bind, icon_action};

use super::*;

#[derive(Clone, Default)]
pub(crate) struct Tree {
    pub(crate) root: String,
    pane: Pane,
    shell_opened: bool,
    mutation: Option<Mutation>,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Pane {
    #[default]
    Explorer,
    Search,
    Git,
}

pub(super) fn workspace(s: &State) -> &str {
    &tree(s).root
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
        if root && tree(s).root != path {
            if s.desktop_editor.search.applying() {
                return;
            }
            s.desktop_editor.search.reset();
            s.desktop_editor.scm.reset();
        }
        let t = &mut s.desktop_editor.explorer;
        if root {
            t.pane = Pane::Explorer;
            if t.root != path {
                t.shell_opened = false;
            }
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
    let folder = ui.clone();
    let shell = ui.clone();
    let git = ui.clone();
    col().class("editor-rail").fill((
        sapid::button()
            .class("icon-button explorer-toggle")
            .name(bind("Toggle sidebar"))
            .pressed(
                state.map(|s| !tree(s).hidden && tree(s).pane == Pane::Explorer && !tree(s).search),
            )
            .fill(icons::glyph(Icon::Folder))
            .on_press(move || {
                state.revise(|s| {
                    source_control::close_diff(s);
                    let t = &mut s.desktop_editor.explorer;
                    t.hidden = t.pane == Pane::Explorer && !t.hidden && !t.search;
                    t.pane = Pane::Explorer;
                    t.search = false;
                    t.query.clear();
                })
            }),
        sapid::button()
            .class("icon-button editor-search-workspace")
            .name(bind("Search workspace"))
            .pressed(state.map(|s| tree(s).pane == Pane::Search && !tree(s).hidden))
            .fill(icons::glyph(Icon::Search))
            .on_press(move || {
                state.revise(|s| {
                    source_control::close_diff(s);
                    let t = &mut s.desktop_editor.explorer;
                    t.hidden = t.pane == Pane::Search && !t.hidden;
                    t.pane = Pane::Search;
                })
            }),
        sapid::button()
            .class("icon-button editor-scm-toggle")
            .name(bind("Source control"))
            .pressed(state.map(|s| tree(s).pane == Pane::Git && !tree(s).hidden))
            .fill(icons::glyph(Icon::Branch))
            .on_press(move || {
                let open = state.revise(|s| {
                    let t = &mut s.desktop_editor.explorer;
                    t.hidden = t.pane == Pane::Git && !t.hidden;
                    t.pane = Pane::Git;
                    !t.hidden
                });
                if open {
                    source_control::activate(&git);
                }
            }),
        sapid::button()
            .class("icon-button explorer-search")
            .name(bind("Search by filename"))
            .pressed(
                state.map(|s| tree(s).pane == Pane::Explorer && tree(s).search && !tree(s).hidden),
            )
            .fill(icons::glyph(Icon::Filter))
            .on_press(move || {
                state.revise(|s| {
                    source_control::close_diff(s);
                    let t = &mut s.desktop_editor.explorer;
                    t.hidden = false;
                    t.search = t.pane != Pane::Explorer || !t.search;
                    t.pane = Pane::Explorer;
                    t.query.clear();
                })
            }),
        icon_action("Open Folder…", Icon::Folder)
            .class("icon-button explorer-open-folder")
            .enabled(state.map(can_browse))
            .on_press(move || choose_folder(&folder)),
        sapid::button()
            .class("icon-button editor-terminal-toggle")
            .name(bind("Terminal"))
            .enabled(state.map(State::terminal_available))
            .pressed(state.map(|s| s.desktop_editor.panel))
            .fill(icons::glyph(Icon::Terminal))
            .on_press(move || toggle_terminal(&shell)),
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
    let find = ui.clone();
    let git = ui.clone();
    fragment((
        when(
            state.map(|s| tree(s).pane == Pane::Search && !tree(s).hidden),
            move || search::sidebar(find.clone()),
        ),
        when(
            state.map(|s| tree(s).pane == Pane::Git && !tree(s).hidden),
            move || source_control::pane(git.clone()),
        ),
        explorer_sidebar(ui, window),
    ))
}

fn explorer_sidebar(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    let up = ui.clone();
    let refresh = ui.clone();
    let rows = state.map(|s| tree(s).rows()).with_partial_eq();
    col()
        .class(state.map(|s| {
            if tree(s).hidden || tree(s).pane != Pane::Explorer {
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
                                        .class("hidden explorer-path")
                                        .content(node.map(|n| n.file.path.clone())),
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

use devet_explorer::Kind;

#[derive(Clone)]
struct Mutation {
    serial: u64,
    kind: Kind,
    directory: String,
    source: String,
    destination: String,
}

pub(super) fn root(ui: &Ui) -> Option<String> {
    ui.state
        .with(|s| (!tree(s).root.is_empty()).then(|| tree(s).root.clone()))
}
pub(super) fn choose_folder(ui: &Ui) {
    desktop_file_picker::open(ui, desktop_file_picker::Purpose::EditorFolder, root(ui));
}
pub(crate) fn open_folder(ui: &Ui, path: &str) {
    if ui.state.with(can_browse) {
        read(ui, path.into(), true);
    }
}
fn toggle_terminal(ui: &Ui) {
    if ui.state.with(|s| s.desktop_editor.panel) {
        ui.state.revise(|s| s.desktop_editor.panel = false);
    } else if ui
        .state
        .with(|s| s.terminal.session_count() > 0 && tree(s).shell_opened)
    {
        ui.state.revise(|s| s.desktop_editor.panel = true);
    } else if let Some(path) = root(ui) {
        start_shell(ui, path);
    }
}
fn start_shell(ui: &Ui, path: String) {
    if ui.state.with(State::terminal_available) {
        terminal::open_editor_shell(ui, path);
        ui.state
            .revise(|s| s.desktop_editor.explorer.shell_opened = true);
    }
}
fn contains(base: &str, path: &str) -> bool {
    base == path
        || path
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn command(ui: &Ui, window: u32, json: &str) {
    if json.len() > 65536 {
        return;
    }
    let Ok((epoch, root, path, cmd, name)) =
        serde_json::from_str::<(u64, String, String, String, String)>(json)
    else {
        return;
    };
    let Some(entry) = ui.state.with(|s| {
        if s.epoch != epoch
            || s.workspace_page != window_page(window)
            || tree(s).root != root
            || s.dialog.is_some()
            || root.is_empty()
        {
            return None;
        }
        if path == root {
            return Some(None);
        }
        tree(s)
            .rows()
            .into_iter()
            .find(|n| n.file.path == path)
            .map(|n| Some(n.file))
    }) else {
        return;
    };
    let directory = if entry.as_ref().is_none_or(|e| e.is_dir) {
        path.clone()
    } else {
        parent(&path).unwrap_or_default()
    };
    if cmd == "shell" {
        start_shell(ui, directory);
        return;
    }
    if cmd == "folder" {
        open_folder(ui, &directory);
        return;
    }
    if !ui.state.with(|s| {
        file_context::can_change_files(s, true) && tree(s).mutation.is_none() && !desktop_busy(s)
    }) {
        return;
    }
    let kind = match cmd.as_str() {
        "file" => Kind::File,
        "mkdir" => Kind::Folder,
        "rename" if entry.is_some() => Kind::Move,
        "delete" if entry.is_some() => Kind::Trash,
        _ => return,
    };
    if matches!(kind, Kind::Move | Kind::Trash)
        && ui.state.with(|s| {
            s.desktop_editor
                .documents
                .values()
                .chain(s.remote_editor.iter())
                .any(|e| {
                    contains(&path, &e.path) && (e.dirty || e.pending.is_some() || e.queued_read)
                })
                || office_sync::uploading(s, &path)
        })
    {
        ui.error(i18n::desktop::translate("Save pending changes first"));
        return;
    }
    if kind == Kind::Trash {
        if !ui.state.with(deletion_supported) {
            return;
        }
        ui.open_dialog(Dialog::DeleteFiles {
            remote: true,
            targets: vec![arcnix_core::files::deletion::Target::from(
                entry.as_ref().unwrap(),
            )],
        });
        return;
    }
    if let Err(e) = devet_explorer::validate_name(&name) {
        ui.error(e);
        return;
    }
    let directory = if kind == Kind::Move {
        let Some(base) = parent(&path) else {
            return;
        };
        base
    } else {
        directory
    };
    let destination = local_desktop::join(&directory, &name);
    if destination == path {
        return;
    }
    if ui.state.with(|s| {
        s.desktop_editor
            .documents
            .values()
            .any(|e| contains(&destination, &e.path))
    }) {
        ui.error(i18n::desktop::translate("File already open"));
        return;
    }
    let action = if kind == Kind::Move {
        Action::RemoteRename(path.clone(), destination.clone())
    } else {
        Action::CreateEntry {
            remote: true,
            parent: directory.clone(),
            default_name: name,
            directory: kind == Kind::Folder,
            exact: true,
        }
    };
    let serial = ui.send(action);
    ui.state.revise(|s| {
        s.file_pending = Some(serial);
        s.desktop_editor.explorer.mutation = Some(Mutation {
            serial,
            kind,
            directory,
            source: path,
            destination,
        });
    });
}

fn deletion_supported(s: &State) -> bool {
    matches!(s.local_desktop, None | Some(local_desktop::Target::Native))
}

fn forget_branch(t: &mut Tree, path: &str) {
    t.pending.retain(|p, _| !contains(path, p));
    t.branches.retain(|p, _| !contains(path, p));
}

pub(crate) fn completed(ui: &Ui, serial: u64, error: Option<&str>) -> bool {
    if !ui.state.with(|s| {
        tree(s)
            .mutation
            .as_ref()
            .is_some_and(|m| m.serial == serial)
    }) {
        return false;
    }
    let m = ui.state.revise(|s| {
        if s.file_pending == Some(serial) {
            s.file_pending = None;
        }
        let m = s.desktop_editor.explorer.mutation.take().unwrap();
        if error.is_none() && m.kind == Kind::Move {
            forget_branch(&mut s.desktop_editor.explorer, &m.source);
            for e in s
                .desktop_editor
                .documents
                .values_mut()
                .filter(|e| contains(&m.source, &e.path))
            {
                // SFTP paths are slash-separated even on a Windows host.
                let suffix = &e.path[m.source.len()..];
                let moved = devet_explorer::relocated(
                    e.path.as_ref(),
                    m.source.as_ref(),
                    m.destination.as_ref(),
                );
                e.path = if cfg!(windows) && suffix.contains('\\') {
                    format!("{}{suffix}", m.destination)
                } else {
                    moved
                        .to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/")
                };
                if let Some(doc) = &mut e.document {
                    doc.path.clone_from(&e.path);
                }
                e.markdown = markdown(&e.path);
                e.preview &= e.markdown;
                if !e.dirty {
                    e.buffer.saved(&e.path);
                }
                e.render_preview();
            }
        }
        m
    });
    if let Some(e) = error {
        ui.error(e);
        return true;
    }
    refresh_container(ui, &m.directory, true);
    if m.kind == Kind::File {
        open_path(ui, &m.destination, false);
    }
    if ui.state.with(|s| s.remote_path == m.directory) {
        ui.refresh(true);
    }
    ui.refresh_desktop_items(true);
    true
}

pub(crate) fn deleted(ui: &Ui, targets: &[arcnix_core::files::deletion::Target]) {
    if targets.is_empty() || root(ui).is_none() {
        return;
    }
    let mut reload = std::collections::BTreeSet::new();
    ui.state.revise(|s| {
        let tabs = &mut s.desktop_editor;
        for target in targets {
            let path = &target.path;
            let ids = tabs
                .documents
                .iter()
                .filter_map(|(&id, e)| {
                    (!e.dirty && e.pending.is_none() && contains(path, &e.path)).then_some(id)
                })
                .collect::<Vec<_>>();
            for id in ids {
                tabs.remove(id);
            }
            let t = &mut tabs.explorer;
            forget_branch(t, path);
            if let Some(dir) = parent(path)
                && t.branches.contains_key(&dir)
            {
                reload.insert(dir);
            }
        }
    });
    for path in reload {
        refresh_container(ui, &path, false);
    }
}

// Both the entry and its parent can acquire a new modification time.
// Keep the reviewed deletion stamps current without weakening preflight.
pub(super) fn refresh_container(ui: &Ui, directory: &str, expand: bool) {
    let loaded = |path: &str| ui.state.with(|s| tree(s).branches.contains_key(path));
    if expand || loaded(directory) {
        read(ui, directory.to_owned(), false);
    }
    if let Some(up) = parent(directory)
        && loaded(&up)
    {
        read(ui, up, false);
    }
}

pub(super) fn mutating(tabs: &Tabs) -> bool {
    tabs.explorer.mutation.is_some()
}

pub(super) fn bridge(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    let labels = [
        ("file", "New file"),
        ("mkdir", "New folder"),
        ("rename", "Rename"),
        ("delete", "Delete"),
        ("shell", "Open in Integrated Terminal"),
        ("folder", "Open Folder…"),
        ("cancel", "Cancel"),
        ("ok", "OK"),
        ("copy", "Copy path"),
    ];
    col().class("hidden explorer-commands").fill((
        text()
            .class("explorer-capabilities")
            .content(state.map(|s| {
                serde_json::json!([
                    s.epoch,
                    tree(s).root,
                    !s.demo_read_only(),
                    deletion_supported(s),
                    s.terminal_available()
                ])
                .to_string()
            })),
        fragment(
            labels
                .into_iter()
                .map(|(op, label)| {
                    text()
                        .class(format!("explorer-label-{op}"))
                        .content(bind(label))
                })
                .collect::<Vec<_>>(),
        ),
        input()
            .class("explorer-command")
            .on(value_changed, move |event| {
                if let Event::ValueChanged { value, .. } = event {
                    command(&ui, window, &value);
                }
            }),
    ))
}
