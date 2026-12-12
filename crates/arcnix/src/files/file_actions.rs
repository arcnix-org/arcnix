use std::result::Result;

use arcnix_core::connection::remote::{DesktopDrop, FileAction};
use arcnix_core::desktop::server_apps::FolderColor;
use serde::Deserialize;

use crate::*;

pub(crate) fn available(s: &State) -> bool {
    s.local_desktop.is_none()
        && s.workspace_page.is_files()
        && server_desktop::visible(s)
        && s.sftp_available
        && s.dialog.is_none()
        && file_context::can_change_files(s, true)
}

fn selected(s: &State) -> Vec<String> {
    file_context::targets(s, true)
        .into_iter()
        .filter(|item| !item.symlink)
        .map(|item| item.path)
        .collect()
}

pub(crate) fn has_selection(s: &State) -> bool {
    s.local_desktop.is_none() && !selected(s).is_empty()
}

/// Items copied in Files and the server they are on. Pasting them on another
/// connected server relays them there through Arcnix.
#[derive(Clone)]
pub(crate) struct Clipboard {
    pub server_id: String,
    pub paths: Vec<String>,
}

pub(crate) fn copy(ui: &Ui) {
    ui.state.revise(|s| {
        let paths = selected(s);
        if s.workspace_page.is_files()
            && !paths.is_empty()
            && let Some(server_id) = s.selected.clone()
        {
            s.file_clipboard = Some(Clipboard { server_id, paths });
        }
    });
}

/// Whether a background session can take part in a relay: a connected
/// server with SFTP.
fn relay_ready(session: &ServerSession) -> bool {
    session.connected && session.sftp_available && session.local_desktop.is_none()
}

/// Whether `id` is another connected server a relay can read from or write to.
pub(crate) fn relay_server(s: &State, id: &str) -> bool {
    s.selected.as_deref() != Some(id)
        && s.parked.get(&Some(id.to_owned())).is_some_and(relay_ready)
        && s.config.servers.iter().any(|p| p.id == id)
}

/// Other connected servers with SFTP and their names, sorted by name.
pub(crate) fn relay_servers(s: &State) -> Vec<(String, String)> {
    let mut servers = s
        .parked
        .iter()
        .filter_map(|(id, session)| {
            let id = id.as_ref()?;
            if !relay_ready(session) || s.selected.as_ref() == Some(id) {
                return None;
            }
            let name = s.config.servers.iter().find(|p| &p.id == id)?.name.clone();
            Some((id.clone(), name))
        })
        .collect::<Vec<_>>();
    servers.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    servers
}

fn clipboard_ready(s: &State) -> bool {
    s.file_clipboard.as_ref().is_some_and(|clipboard| {
        Some(&clipboard.server_id) == s.selected.as_ref() || relay_server(s, &clipboard.server_id)
    })
}

fn current_folder(s: &State) -> Option<&str> {
    files_tabs::directory(s, s.workspace_page.files_window_id()?)
}

pub(crate) fn can_paste(s: &State) -> bool {
    available(s) && current_folder(s).is_some() && clipboard_ready(s)
}

/// Copies the clipboard into the current folder: on the server itself, or
/// relayed from the server the items were copied on.
pub(crate) fn paste(ui: &Ui) {
    let request = ui.state.with(|s| {
        can_paste(s).then(|| {
            let clipboard = s.file_clipboard.clone().unwrap();
            let local = Some(&clipboard.server_id) == s.selected.as_ref();
            (current_folder(s).unwrap().to_owned(), clipboard, local)
        })
    });
    match request {
        Some((directory, clipboard, true)) => {
            start(ui, FileAction::Copy(Some(directory)), clipboard.paths)
        }
        Some((directory, clipboard, false)) => {
            let target = ui.state.with(|s| s.selected.clone().unwrap_or_default());
            files_transfer::relay(
                ui,
                &clipboard.server_id,
                &clipboard.paths,
                &target,
                &directory,
            );
        }
        None => {}
    }
}

pub(crate) fn can_send_to_server(s: &State) -> bool {
    has_selection(s)
        && s.selected.is_some()
        && s.parked
            .iter()
            .any(|(id, session)| id.is_some() && *id != s.selected && relay_ready(session))
}

/// Opens "Send to server…" for the selection.
pub(crate) fn send_to_server(ui: &Ui) {
    let dialog = ui.state.with(|s| {
        let source = s.selected.clone()?;
        let paths = selected(s);
        let target = relay_servers(s).into_iter().next()?.0;
        let destination = files_transfer::relay_folder(s, &target);
        (can_send_to_server(s)).then_some(Dialog::SendToServer {
            source,
            paths,
            target,
            destination,
            direct: false,
            replace: false,
        })
    });
    if let Some(dialog) = dialog {
        ui.open_dialog(dialog);
    }
}

pub(crate) fn duplicate(ui: &Ui) {
    start(ui, FileAction::Copy(None), ui.state.with(selected));
}

pub(crate) fn make_alias(ui: &Ui) {
    start(ui, FileAction::Alias, ui.state.with(selected));
}

fn compress(ui: &Ui, action: fn(String) -> FileAction) {
    if let Some((dir, paths)) = ui
        .state
        .with(|s| Some((current_folder(s)?.to_owned(), selected(s))))
    {
        start(ui, action(dir), paths);
    }
}

pub(crate) fn compress_zip(ui: &Ui) {
    compress(ui, FileAction::Compress);
}

pub(crate) fn compress_tar_gz(ui: &Ui) {
    compress(ui, FileAction::CompressTarGz);
}

/// The selected archive, when exactly one ZIP, tar or tar.gz file is selected.
pub(crate) fn extractable(s: &State) -> Option<String> {
    let [item] = file_context::targets(s, true).try_into().ok()?;
    let name = item.path.rsplit('/').next()?;
    (!item.directory && !item.symlink && arcnix_core::connection::remote::is_archive_name(name))
        .then_some(item.path)
}

pub(crate) fn extract(ui: &Ui) {
    if let Some((dir, path)) = ui
        .state
        .with(|s| Some((current_folder(s)?.to_owned(), extractable(s)?)))
    {
        start(ui, FileAction::Extract(dir), vec![path]);
    }
}

fn start(ui: &Ui, action: FileAction, paths: Vec<String>) {
    if paths.is_empty() || !ui.state.with(available) {
        return;
    }
    let serial = ui.send(Action::ManageRemoteFiles(action, paths));
    ui.state.revise(|s| s.file_pending = Some(serial));
}

pub(crate) fn offer_retry(
    ui: &Ui,
    serial: u64,
    retry: arcnix_core::connection::remote::ManagedFileRetry,
) {
    if !release(ui, serial) {
        return;
    }
    let busy = ui.state.revise(|s| {
        if !s.connected || s.local_desktop.is_some() {
            return false;
        }
        if s.dialog.is_some() {
            return true;
        }
        file_elevation::show(s, file_elevation::Retry::Manage(retry));
        false
    });
    if busy {
        ui.error(
            "Administrator permission required. Close the dialog and retry the remaining items.",
        );
    }
    ui.refresh(true);
    files_tabs::refresh_windows(ui);
    ui.refresh_desktop_items(true);
    ui.schedule();
}

pub(crate) fn retry_as_admin(
    ui: &Ui,
    retry: arcnix_core::connection::remote::ManagedFileRetry,
    password: zeroize::Zeroizing<String>,
) {
    let serial = ui.send(Action::ManageFilesAsAdmin(retry, password));
    ui.state.revise(|s| s.file_pending = Some(serial));
}

pub(crate) fn completed(ui: &Ui, serial: u64, result: Result<(), String>) {
    if !release(ui, serial) {
        return;
    }
    match result {
        Ok(()) => ui.log("File operation completed"),
        Err(error) => ui.error(error),
    }
    ui.refresh(true);
    files_tabs::refresh_windows(ui);
    ui.refresh_desktop_items(true);
    ui.schedule();
}

fn release(ui: &Ui, serial: u64) -> bool {
    ui.state.revise(|s| {
        if s.file_pending != Some(serial) {
            return false;
        }
        s.file_pending = None;
        true
    })
}

pub(crate) fn open_alias(ui: &Ui, path: &str) {
    if !ui.state.with(|s| {
        available(s)
            || (server_desktop::visible(s)
                && s.sftp_available
                && s.dialog.is_none()
                && file_context::can_change_files(s, true))
    }) {
        return;
    }
    let serial = ui.send(Action::ResolveFileAlias(path.to_owned()));
    ui.state.revise(|s| s.file_pending = Some(serial));
}

pub(crate) fn alias_resolved(ui: &Ui, serial: u64, result: Result<(String, bool), String>) {
    if !release(ui, serial) {
        return;
    }
    match result {
        Ok((path, true)) => {
            if !ui.state.with(|s| s.workspace_page.is_files()) {
                ui.open_desktop_app(WorkspacePage::Files(0));
            }
            file_browser::navigate(ui, true, path);
        }
        Ok((path, false)) => file_browser::open_remote_file(ui, &path),
        Err(error) => ui.error(error),
    }
    ui.schedule();
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum DropTarget {
    Directory { path: Option<String> },
    Location { path: String },
    Trash,
    Tag { color: FolderColor },
    Favorite { anchor: Option<String>, after: bool },
    Desktop { action: DesktopDrop },
    TextEditor { window: u32 },
    Terminal { session: u64 },
}

#[derive(Deserialize)]
struct Drop {
    epoch: u64,
    request: u64,
    source: u32,
    source_directory: String,
    path: String,
    copy: bool,
    target: DropTarget,
}

pub(crate) fn drop_input(ui: Ui, window: u32) -> impl Widget {
    input()
        .class("files-item-drop-input hidden")
        .on(value_changed, move |event| {
            if let Event::ValueChanged { value, .. } = event
                && value.len() <= 8192
                && let Ok(drop) = serde_json::from_str::<Drop>(&value)
            {
                drop_files(&ui, window, drop);
            }
        })
}

fn drop_files(ui: &Ui, window: u32, drop: Drop) {
    let valid = ui.state.with(|s| {
        (match drop.target {
            DropTarget::TextEditor { window } => text_editor::accepts_drop(s, window),
            DropTarget::Terminal { .. } => server_desktop::visible(s) && s.dialog.is_none(),
            _ => available(s),
        }) && s.workbench.window_visible(WorkspacePage::Files(window))
            && s.workbench
                .window_visible(WorkspacePage::Files(drop.source))
            && s.epoch == drop.epoch
            && files_tabs::directory(s, drop.source) == Some(drop.source_directory.as_str())
            && (!s.workbench.files.is_live(drop.source) || s.remote_request == drop.request)
    });
    if !valid {
        return;
    }
    let entries = ui
        .state
        .with(|s| files_tabs::dragged_entries(s, drop.source, &drop.path));
    let paths: Vec<_> = entries
        .iter()
        .filter(|item| !item.symlink)
        .map(|item| item.path.clone())
        .collect();
    match drop.target {
        DropTarget::Terminal { session } => ui.terminal_drop_paths(session, &paths),
        DropTarget::TextEditor { window } => {
            ui.focus_desktop_app(text_editor::window_page(window));
            for entry in entries
                .iter()
                .filter(|entry| !entry.directory && !entry.symlink)
            {
                text_editor::open(ui, &entry.path);
            }
        }
        DropTarget::Desktop { action } => start(ui, FileAction::Desktop(action), paths),
        DropTarget::Trash if !drop.copy => trash_ui::move_targets(ui, true, entries),
        DropTarget::Trash => (),
        DropTarget::Tag { color } => ui.set_file_colors(paths, color),
        DropTarget::Favorite { anchor, after } if !paths.is_empty() => {
            ui.insert_file_favorite(drop.path, anchor.as_deref(), after)
        }
        DropTarget::Favorite { .. } => (),
        target => {
            let directory = ui.state.with(|s| match target {
                DropTarget::Directory { ref path } => {
                    files_tabs::drop_folder(s, window, path.as_deref())
                }
                DropTarget::Location { ref path } => {
                    files_ui::drop_location(s, path).then(|| path.clone())
                }
                _ => None,
            });
            if let Some(directory) = directory {
                let action = if drop.copy {
                    FileAction::Copy(Some(directory))
                } else {
                    FileAction::Move(directory)
                };
                start(ui, action, paths);
            }
        }
    }
}
