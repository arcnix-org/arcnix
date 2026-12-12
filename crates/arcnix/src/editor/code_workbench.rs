//! Files exposed to the embedded workbench from the active desktop.
use std::result::Result;

use arcnix_core::connection::file_capabilities::{
    DirectoryReader, DocumentReader, EntryKind, FileEntryCreator, TextPage, TextPageReader,
};
use arcnix_core::connection::remote::RemoteEditor;
use arcnix_core::files::text_files::{Document, TextSnapshot, Version};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::{btn, icon_action};
use crate::*;

#[derive(Clone, Default)]
pub(crate) struct Runtime {
    pub viewport: Option<native_viewport::Viewport>,
    pub open: Vec<String>,
    pub folder: String,
    pub root: String,
    pub terminals: crate::code_terminal::Sessions,
    pub commands: Vec<&'static str>,
    pub pending: std::collections::BTreeMap<u64, Pending>,
    pub background: std::collections::BTreeMap<u64, u64>,
    pub replies: Vec<Value>,
    pub dirty: bool,
    pub confirm: bool,
    pub error: String,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum FileRequest {
    #[serde(skip)]
    CloseEditor,
    Stat {
        path: String,
    },
    List {
        path: String,
    },
    SearchDirectory {
        path: String,
        max_bytes: Option<u64>,
    },
    Create {
        path: String,
    },
    Mkdir {
        path: String,
    },
    Read {
        path: String,
    },
    ReadRange {
        handle: Option<u64>,
        path: String,
        offset: u64,
        snapshot: arcnix_core::files::text_files::TextSnapshot,
        cursor: Option<u64>,
    },
    PollTail {
        handle: Option<u64>,
        path: String,
        snapshot: arcnix_core::files::text_files::TextSnapshot,
        stamp: Option<[u8; 32]>,
    },
    CountLines {
        handle: Option<u64>,
        path: String,
        offset: u64,
        snapshot: arcnix_core::files::text_files::TextSnapshot,
        cursor: u64,
    },
    ClosePage {
        handle: Option<u64>,
    },
    CloseRange {
        cursor: Option<u64>,
    },
    Image {
        path: String,
    },
}

#[derive(Deserialize)]
pub(crate) struct Write {
    path: String,
    version: Version,
    bom: bool,
    crlf: bool,
    content: String,
    #[serde(skip)]
    cancel: Arc<AtomicBool>,
}

impl Drop for Write {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub(crate) enum Pending {
    File(u64),
    Read { id: u64, elevated: bool },
    Page { id: u64, snapshot: TextSnapshot },
    Save { id: u64, write: Arc<Write> },
}

fn page_snapshot(
    file: bool,
    size: u64,
    modified: Option<u64>,
) -> Option<arcnix_core::files::text_files::TextSnapshot> {
    (file && size > arcnix_core::files::text_files::LIMIT as u64)
        .then_some(arcnix_core::files::text_files::TextSnapshot { size, modified })
}

/// File capabilities shared by local and remote editor requests.
pub(crate) trait EditorFiles: TextPageReader {
    fn storage(&self) -> &(impl DirectoryReader + FileEntryCreator + DocumentReader);
    fn stat(&self, path: &str) -> anyhow::Result<arcnix_core::files::permissions::Metadata>;
    fn image(
        &self,
        path: &str,
    ) -> anyhow::Result<arcnix_core::desktop::desktop_customization::WallpaperImage>;
}

impl EditorFiles for RemoteEditor<'_> {
    fn storage(&self) -> &(impl DirectoryReader + FileEntryCreator + DocumentReader) {
        self.remote()
    }

    fn stat(&self, path: &str) -> anyhow::Result<arcnix_core::files::permissions::Metadata> {
        self.remote().file_metadata(path)
    }

    fn image(
        &self,
        path: &str,
    ) -> anyhow::Result<arcnix_core::desktop::desktop_customization::WallpaperImage> {
        arcnix_core::desktop::desktop_customization::read_wallpaper(self.remote(), path, &|| true)
    }
}

impl EditorFiles for arcnix_core::connection::local_desktop::Target {
    fn storage(&self) -> &(impl DirectoryReader + FileEntryCreator + DocumentReader) {
        self
    }

    fn stat(&self, path: &str) -> anyhow::Result<arcnix_core::files::permissions::Metadata> {
        self.metadata(path)
    }

    fn image(
        &self,
        path: &str,
    ) -> anyhow::Result<arcnix_core::desktop::desktop_customization::WallpaperImage> {
        self.read_image(path)
    }
}

impl FileRequest {
    pub(crate) fn execute(
        self,
        files: &mut impl EditorFiles,
        check: impl Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<Value> {
        use base64::Engine;
        check()?;
        match self {
            Self::Create { path } => {
                files.storage().create_entry(&path, EntryKind::File)?;
                Ok(Value::Null)
            }
            Self::Mkdir { path } => {
                files.storage().create_entry(&path, EntryKind::Directory)?;
                Ok(Value::Null)
            }
            Self::Stat { path } => {
                let m = files.stat(&path)?;
                Ok(
                    json!({"type":if m.directory {2} else {1}, "size":m.size,"ctime":0,
                    "mtime":m.modified.unwrap_or_default()*1000,
                    "pageSnapshot":page_snapshot(!m.directory && !m.symlink, m.size, m.modified)}),
                )
            }
            Self::List { path } => {
                let listing = files.storage().list_entries(&path)?;
                let entries = listing
                    .entries
                    .into_iter()
                    .filter(|e| !e.is_symlink)
                    .map(|e| {
                        json!([
                            e.name,
                            if e.is_dir { 2 } else { 1 },
                            page_snapshot(!e.is_dir, e.size, e.modified)
                        ])
                    })
                    .collect::<Vec<_>>();
                Ok(json!({"entries": entries, "skipped": listing.skipped_unsupported}))
            }
            Self::Image { path } => {
                let image = files.image(&path)?;
                Ok(json!(format!(
                    "data:{};base64,{}",
                    image.mime,
                    base64::engine::general_purpose::STANDARD.encode(image.bytes)
                )))
            }
            Self::SearchDirectory { path, max_bytes } => {
                let listing = files.storage().list_entries(&path)?;
                anyhow::ensure!(listing.path == path, "Search directory changed");
                let entries = listing
                    .entries
                    .into_iter()
                    .filter(|entry| {
                        !entry.is_symlink
                            && (entry.is_dir
                                || (max_bytes
                                    .is_none_or(|limit| entry.size > 0 && entry.size <= limit)
                                    && entry
                                        .permissions
                                        .is_none_or(|mode| mode & 0o170000 == 0o100000)))
                    })
                    .map(|entry| {
                        let snapshot = arcnix_core::files::text_files::TextSnapshot {
                            size: entry.size,
                            modified: entry.modified,
                        };
                        let paged = entry.size > arcnix_core::files::text_files::LIMIT as u64;
                        json!([entry.name, entry.is_dir, snapshot, paged])
                    })
                    .collect::<Vec<_>>();
                Ok(json!({"entries": entries, "skipped": listing.skipped_unsupported}))
            }
            Self::Read { path } => {
                let d = files.storage().read_document(&path, &check)?;
                Ok(json!({"content":d.content,"version":d.version,"bom":d.bom,"crlf":d.crlf}))
            }
            Self::ReadRange {
                handle,
                path,
                offset,
                snapshot,
                cursor,
            } => Ok(serde_json::to_value(files.read_page(
                TextPage {
                    path: &path,
                    snapshot,
                    reviewed_handle: handle,
                },
                offset,
                cursor,
                &check,
            )?)?),
            Self::PollTail {
                handle,
                path,
                snapshot,
                stamp,
            } => {
                let (snapshot, stamp) = files.sample_page_tail(
                    TextPage {
                        path: &path,
                        snapshot,
                        reviewed_handle: handle,
                    },
                    stamp,
                )?;
                Ok(json!({ "snapshot": snapshot, "stamp": stamp }))
            }
            Self::CountLines {
                handle,
                path,
                offset,
                snapshot,
                cursor,
            } => {
                let page = files.read_page(
                    TextPage {
                        path: &path,
                        snapshot,
                        reviewed_handle: handle,
                    },
                    offset,
                    Some(cursor),
                    &check,
                )?;
                Ok(json!({"next":page.next, "breaks":page.breaks}))
            }
            Self::CloseEditor => {
                files.close_editor();
                Ok(Value::Null)
            }
            Self::ClosePage { handle } => {
                files.close_reviewed_page(handle);
                Ok(Value::Null)
            }
            Self::CloseRange { cursor } => {
                files.close_page_cursor(cursor);
                Ok(Value::Null)
            }
        }
    }
}

const MAX_IN_FLIGHT: usize = 128;

impl Runtime {
    fn admit(&mut self, id: u64, cleanup: bool) -> bool {
        if cleanup || self.pending.len() + self.background.len() < MAX_IN_FLIGHT {
            return true;
        }
        self.replies
            .push(json!({"id":id,"error":"Too many pending editor requests"}));
        false
    }
}

/// Only accepted work may enter the reply maps. Close operations must
/// remain available even when reads have filled the window.
pub(crate) fn submit(ui: &Ui, id: u64, action: Action) -> Option<u64> {
    let cleanup = matches!(
        &action,
        Action::CodeFile(FileRequest::ClosePage { .. } | FileRequest::CloseRange { .. })
    );
    if !ui.state.revise(|s| s.code.admit(id, cleanup)) {
        return None;
    }
    match ui.submit_worker(action) {
        Ok(serial) => Some(serial),
        Err(_) => {
            ui.state.revise(|s| {
                s.code
                    .replies
                    .push(json!({"id":id,"error":"Worker stopped"}))
            });
            None
        }
    }
}

pub(crate) fn save(ui: &Ui, id: u64, write: Arc<Write>, sudo: Option<worker::TextAuthorization>) {
    let Some(serial) = submit(
        ui,
        id,
        Action::TextSave {
            document: Document {
                path: write.path.clone(),
                version: write.version.clone(),
                bom: write.bom,
                crlf: write.crlf,
                content: String::new(),
            },
            content: write.content.clone(),
            cancel: write.cancel.clone(),
            sudo,
        },
    ) else {
        return;
    };
    ui.state
        .revise(|s| s.code.pending.insert(serial, Pending::Save { id, write }));
}

pub(crate) fn retry_save(ui: &Ui, serial: u64, authorization: worker::TextAuthorization) {
    if let Some(Pending::Save { id, write }) = ui.state.revise(|s| s.code.pending.remove(&serial)) {
        save(ui, id, write, Some(authorization));
    }
}

pub(crate) fn read(ui: &Ui, id: u64, path: String, sudo: Option<worker::TextAuthorization>) {
    let elevated = sudo.is_some();
    let Some(serial) = submit(
        ui,
        id,
        Action::TextRead {
            path,
            cancel: Arc::new(AtomicBool::new(false)),
            sudo,
        },
    ) else {
        return;
    };
    ui.state.revise(|s| {
        s.code
            .pending
            .insert(serial, Pending::Read { id, elevated })
    });
}

pub(crate) fn attach_page(
    ui: &Ui,
    id: u64,
    path: String,
    snapshot: TextSnapshot,
    sudo: Option<worker::TextAuthorization>,
) {
    let Some(serial) = submit(
        ui,
        id,
        Action::AttachCodePage {
            path,
            snapshot,
            sudo,
        },
    ) else {
        return;
    };
    ui.state.revise(|s| {
        s.code
            .pending
            .insert(serial, Pending::Page { id, snapshot })
    });
}

pub(crate) fn retry_read(
    ui: &Ui,
    serial: u64,
    retry: arcnix_core::connection::remote::AdminTextRetry,
    password: zeroize::Zeroizing<String>,
) {
    match ui.state.revise(|s| s.code.pending.remove(&serial)) {
        Some(Pending::Read { id, .. }) => read(ui, id, retry.path.clone(), Some((retry, password))),
        Some(Pending::Page { id, snapshot }) => attach_page(
            ui,
            id,
            retry.path.clone(),
            snapshot,
            Some((retry, password)),
        ),
        _ => {}
    }
}

pub(crate) fn document_reply(
    s: &mut State,
    serial: u64,
    result: Result<Document, worker::FileFailure>,
) {
    let request = s.code.pending.get(&serial);
    let reading = matches!(request, Some(Pending::Read { .. } | Pending::Page { .. }));
    let elevated = matches!(request, Some(Pending::Read { elevated: true, .. }));
    let value = match result {
        Ok(d) if reading => Ok(
            json!({"content":d.content,"version":d.version,"bom":d.bom,"crlf":d.crlf,"elevated":elevated}),
        ),
        Ok(d) => Ok(json!(d.version)),
        Err(error) => {
            let message = error.text_message(reading, crate::i18n::workspace_language(s));
            if available(s)
                && let Some(retry) = error.text_retry
            {
                file_elevation::show(
                    s,
                    if reading {
                        file_elevation::Retry::CodeRead(serial, retry)
                    } else {
                        file_elevation::Retry::CodeSave(serial, retry)
                    },
                );
                return;
            }
            Err(worker::FileFailure::new(error.kind, message))
        }
    };
    reply(s, serial, value);
}

pub(crate) fn reply(s: &mut State, serial: u64, result: Result<Value, worker::FileFailure>) {
    reply_to(&mut s.code, serial, result);
}

pub(crate) fn reply_to(
    code: &mut Runtime,
    serial: u64,
    result: Result<Value, worker::FileFailure>,
) {
    let id = match code.pending.remove(&serial) {
        Some(
            Pending::File(id)
            | Pending::Read { id, .. }
            | Pending::Page { id, .. }
            | Pending::Save { id, .. },
        ) => Some(id),
        None => code.background.remove(&serial),
    };
    if let Some(id) = id {
        code.replies.push(match result {
            Ok(value) => json!({"id":id,"value":value}),
            Err(error) => json!({"id":id,"error":error.message,"kind":error.kind}),
        });
    }
}
pub(crate) fn available(s: &State) -> bool {
    s.connected && s.sftp_available && s.dialog.is_none() && !s.system_task_running
}
pub(crate) fn open(ui: &Ui, path: &str) {
    if !ui.state.with(available) {
        return;
    }
    ui.state.revise(|s| s.code.open.push(path.to_owned()));
    ui.open_desktop_app(WorkspacePage::Code);
}
pub(crate) fn close(ui: &Ui) -> bool {
    ui.state.revise(|s| {
        if s.code.dirty
            || s.code
                .pending
                .values()
                .any(|op| matches!(op, Pending::Save { .. }))
        {
            s.code.confirm = true;
            return false;
        }
        true
    })
}
pub(crate) fn title_tools(ui: Ui) -> impl Widget {
    let state = ui.state;
    let command = move |id: &'static str| move || state.revise(|s| s.code.commands.push(id));
    row().class("code-title-tools").fill((
        #[cfg(any(windows, target_os = "macos"))]
        view().class("code-menu-slot"),
        icon_action("Back", Icon::Go)
            .class("icon-button code-back")
            .on_press(command("workbench.action.navigateBack")),
        icon_action("Forward", Icon::Go)
            .class("icon-button")
            .on_press(command("workbench.action.navigateForward")),
        sapid::button()
            .name(i18n::bind("Quick open"))
            .class("code-quick-open")
            .fill((
                icons::glyph(Icon::Search),
                text().content(state.map(|s| s.code.folder.clone())),
            ))
            .on_press(command("workbench.action.quickOpen")),
        icon_action("Customize layout", Icon::Grid)
            .class("icon-button code-layout")
            .on_press(command("workbench.action.customizeLayout")),
        icon_action("Toggle sidebar", Icon::Sidebar)
            .class("icon-button")
            .on_press(command("workbench.action.toggleSidebarVisibility")),
        icon_action("Toggle panel", Icon::Sidebar)
            .class("icon-button code-panel")
            .on_press(command("workbench.action.togglePanel")),
        icon_action("Toggle secondary sidebar", Icon::Sidebar)
            .class("icon-button code-secondary")
            .on_press(command("workbench.action.toggleAuxiliaryBar")),
    ))
}

pub(crate) fn page(ui: Ui) -> impl Widget {
    let state = ui.state;
    col().class("code-workbench").fill((
        input()
            .class("browser-viewport-input hidden")
            .value("")
            .on(value_changed, move |event| {
                if let Event::ValueChanged { value, .. } = event
                    && value.len() < 8192
                    && let Ok(v) = serde_json::from_str::<native_viewport::Viewport>(&value)
                    && v.valid()
                    && state.with(|s| s.epoch == v.epoch && s.code.viewport.as_ref() != Some(&v))
                {
                    state.revise(|s| s.code.viewport = Some(v));
                }
            }),
        text()
            .class("browser-epoch hidden")
            .content(state.map(|s| s.epoch.to_string())),
        when(state.map(|s| s.code.confirm), move || {
            let discard = ui.clone();
            col().class("editor-discard").fill((
                text().content(i18n::bind("Discard unsaved changes in all open files?")),
                row().class("choice-list").fill((
                    btn("Keep editing", move || {
                        state.revise(|s| s.code.confirm = false)
                    }),
                    btn("Discard changes", move || {
                        discard.finish_desktop_close(WorkspacePage::Code);
                    }),
                )),
            ))
        }),
        text()
            .class("code-workbench-error")
            .content(state.map(|s| s.code.error.clone())),
        col().class("browser-surface"),
    ))
}

#[cfg(test)]
mod file_tests {
    #[test]
    fn full_window_rejects_reads_without_losing_close_requests() {
        let mut code = Runtime::default();
        for id in 0..MAX_IN_FLIGHT as u64 {
            code.background.insert(id, id);
        }
        assert!(!code.admit(200, false));
        assert_eq!(code.replies[0]["id"], 200);
        assert!(code.admit(201, true));
        code.background.remove(&0);
        assert!(code.admit(202, false));
        assert_eq!(code.replies.len(), 1);
    }

    use arcnix_core::connection::local_desktop::Target;

    use super::*;

    #[test]
    fn editor_checks_read_only_access_and_cancellation_before_creation() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("new.txt");
        let path = file.to_string_lossy().replace('\\', "/");
        let request = || FileRequest::Create { path: path.clone() };
        let denied = request()
            .execute(&mut Target::ReadOnlyHost, || Ok(()))
            .unwrap_err();
        assert!(denied.to_string().contains("read-only"));
        let cancelled = request()
            .execute(&mut Target::Native, || anyhow::bail!("cancelled"))
            .unwrap_err();
        assert_eq!(cancelled.to_string(), "cancelled");
        assert!(!file.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn editor_creates_lists_stats_and_reads_native_documents() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut target = Target::Native;
        let mut run = |request: FileRequest| request.execute(&mut target, || Ok(()));
        let root = dir.path().canonicalize()?.to_str().unwrap().to_owned();
        let path = format!("{root}/note.txt");
        run(FileRequest::Create { path: path.clone() })?;
        std::fs::write(&path, b"hello")?;
        for request in [
            FileRequest::List { path: root.clone() },
            FileRequest::SearchDirectory {
                path: root,
                max_bytes: None,
            },
        ] {
            let listing = run(request)?;
            assert_eq!(listing["entries"][0][0], "note.txt");
            assert_eq!(listing["skipped"], 0);
        }
        assert_eq!(run(FileRequest::Stat { path: path.clone() })?["size"], 5);
        assert_eq!(run(FileRequest::Read { path })?["content"], "hello");
        Ok(())
    }
}
