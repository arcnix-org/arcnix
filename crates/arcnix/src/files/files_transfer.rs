//! Stages files dropped into the WebView and handles Files-to-local-disk drops.
use std::fs;
use std::io::Write;

use anyhow::{Context, Result, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;

use crate::*;

const CHUNK_BYTES: usize = 256 * 1024;
const MAX_PACKET_BYTES: usize = CHUNK_BYTES.div_ceil(3) * 4 + 1024;

pub(crate) fn choose_download(ui: &Ui, entries: Vec<FileEntry>) {
    if !entries.is_empty() && ui.state.with(|s| s.local_desktop.is_none()) {
        let (epoch, destination) = ui.state.with(|s| (s.epoch, s.local_path.clone()));
        ui.open_dialog(Dialog::FilesDownload {
            epoch,
            destination,
            entries,
        });
    }
}

fn finish_download(ui: &Ui) {
    let Some((ready, destination, entries)) = ui.state.with(|s| match &s.dialog {
        Some(Dialog::FilesDownload {
            epoch,
            destination,
            entries,
        }) => Some((
            *epoch == s.epoch && file_browser::transfer_ready(s),
            PathBuf::from(destination),
            entries.clone(),
        )),
        _ => None,
    }) else {
        return;
    };
    if !ready {
        ui.state
            .revise(|s| s.dialog_error = "The connection changed. Drag the items again.".into());
        return;
    }
    if !destination.is_absolute() || !destination.is_dir() {
        ui.state
            .revise(|s| s.dialog_error = "Choose an existing local directory.".into());
        return;
    }
    ui.close_dialog();
    ui.transfer_entries_to(TransferDirection::Download, entries, &destination);
}

pub(crate) fn download_dialog(ui: Ui) -> impl Widget {
    let state = ui.state;
    when(
        state.map(|s| matches!(s.dialog, Some(Dialog::FilesDownload { .. }))),
        move || {
            let browse = ui.clone();
            let submit = ui.clone();
            let enter = ui.clone();
            let cancel = ui.clone();
            let destination = state.map(|s| match &s.dialog {
                Some(Dialog::FilesDownload { destination, .. }) => destination.clone(),
                _ => String::new(),
            });
            modal(
                ui.clone(),
                "Download directory",
                row().class("file-picker-field").fill((
                    input()
                        .name(i18n::bind("Local folder"))
                        .value(destination)
                        .on(value_changed, move |event| {
                            if let Event::ValueChanged { value, .. } = event {
                                state.revise(|s| {
                                    if let Some(Dialog::FilesDownload { destination, .. }) =
                                        &mut s.dialog
                                    {
                                        *destination = value;
                                        s.dialog_error.clear();
                                    }
                                });
                            }
                        })
                        .on(commit, move |_| finish_download(&enter)),
                    when(cfg!(windows), move || {
                        let browse = browse.clone();
                        btn("Browse…", move || {
                            let path = PathBuf::from(destination.get());
                            match file_picker::folder(
                                Some(&path),
                                &i18n::translate("Download directory"),
                            ) {
                                Ok(Some(path)) => browse.state.revise(|s| {
                                    if let Some(Dialog::FilesDownload { destination, .. }) =
                                        &mut s.dialog
                                    {
                                        *destination = local_display(&path);
                                        s.dialog_error.clear();
                                    }
                                }),
                                Ok(None) => {}
                                Err(error) => {
                                    browse.state.revise(|s| s.dialog_error = error.to_string())
                                }
                            }
                        })
                        .class("button browse-button")
                    }),
                )),
                (
                    btn("取消", move || cancel.close_dialog()),
                    sapid::button()
                        .class("button primary")
                        .label(i18n::bind("下载"))
                        .on_press(move || finish_download(&submit)),
                ),
            )
        },
    )
}

#[derive(Clone, Default)]
pub(crate) struct Uploads {
    pending: Option<Batch>,
    staged: HashMap<String, StagedSource>,
    ack: String,
}

#[derive(Clone)]
struct StagedSource {
    folder: Arc<tempfile::TempDir>,
    desktop: bool,
}

impl Uploads {
    pub fn is_desktop_drop(&self, id: &str) -> bool {
        self.staged.get(id).is_some_and(|source| source.desktop)
    }

    pub fn abort(&mut self) {
        self.pending = None;
    }

    pub fn source_label(&self, id: &str, path: &Path) -> Option<String> {
        let relative = path.strip_prefix(self.staged.get(id)?.folder.path()).ok()?;
        Some(local_display(relative))
    }

    pub fn retry(&mut self, old: &str, new: String) {
        if let Some(staged) = self.staged.remove(old) {
            self.staged.insert(new, staged);
        }
    }

    pub fn finish(&mut self, id: &str, status: &TransferStatus) {
        if *status == TransferStatus::Completed {
            self.staged.remove(id);
        }
    }

    pub fn retain(&mut self, jobs: &[TransferJob]) {
        self.staged
            .retain(|id, _| jobs.iter().any(|job| &job.id == id));
    }
}

#[derive(Clone)]
struct Batch {
    id: u64,
    epoch: u64,
    server: String,
    destination: String,
    desktop: bool,
    current: Option<PendingFile>,
    roots: Vec<Root>,
    names: HashSet<String>,
}

#[derive(Clone)]
struct Root {
    name: String,
    folder: Arc<tempfile::TempDir>,
    size: u64,
}

#[derive(Clone)]
struct PendingFile {
    handle: Arc<fs::File>,
    remaining: u64,
    modified_ms: Option<u64>,
}

impl Batch {
    fn add(&mut self, parts: &[String], file: Option<(u64, Option<u64>)>) -> Result<()> {
        ensure!(self.current.is_none(), "Previous file is incomplete");
        ensure!(
            !parts.is_empty() && parts.iter().all(|part| safe_local_name(part)),
            "无效的拖入路径"
        );
        let root_name = parts[0].as_str();
        let children = &parts[1..];
        if children.is_empty() {
            ensure!(
                self.names.insert(root_name.to_owned()),
                "Duplicate dropped item: {root_name}"
            );
            let mut builder = tempfile::Builder::new();
            builder.prefix("arcnix-upload-");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(fs::Permissions::from_mode(0o700));
            }
            let folder = builder.tempdir()?;
            self.roots.push(Root {
                name: root_name.into(),
                folder: Arc::new(folder),
                size: 0,
            });
        }
        let root = self
            .roots
            .last_mut()
            .filter(|root| root.name == root_name)
            .context("Missing dropped parent folder")?;
        let mut path = root.folder.path().join(root_name);
        path.extend(children);
        let relative = parts.join("/");
        if let Some((size, modified_ms)) = file {
            let handle =
                fs::File::create_new(path).with_context(|| format!("Cannot stage {relative}"))?;
            root.size = root.size.checked_add(size).context("Drop is too large")?;
            self.current = Some(PendingFile {
                handle: Arc::new(handle),
                remaining: size,
                modified_ms,
            });
        } else {
            fs::create_dir(path).with_context(|| format!("Cannot stage folder {relative}"))?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Packet {
    id: u64,
    serial: u64,
    #[serde(flatten)]
    event: DropEvent,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum DropEvent {
    Begin {
        epoch: u64,
        server: String,
        directory: String,
        desktop: bool,
    },
    Directory {
        path: Vec<String>,
    },
    File {
        path: Vec<String>,
        size: u64,
        modified_ms: Option<u64>,
    },
    Chunk {
        data: String,
    },
    FinishFile,
    Commit,
    Abort {
        reason: Option<String>,
    },
}

pub(crate) fn upload_ready(s: &State) -> bool {
    s.local_desktop.is_none()
        && s.connected
        && s.sftp_available
        && file_browser::current_remote_folder_listed(s)
        && s.dialog.is_none()
        && (navigation::workspace_visible(s)
            && s.workbench.active == server_desktop::Tab::TransferFiles
            || server_desktop::visible(s)
                && s.server_apps.files_tag.is_none()
                && s.workbench.files.location == files_tabs::Location::Directory)
}

fn receive(s: &mut State, packet: Packet) -> Result<bool> {
    if let DropEvent::Begin {
        epoch,
        server,
        directory,
        desktop,
    } = packet.event
    {
        ensure!(
            s.files_uploads.pending.is_none(),
            "Another drop is being prepared"
        );
        ensure!(
            epoch == s.epoch && s.selected.as_ref() == Some(&server),
            "SSH session changed"
        );
        let destination = if desktop {
            remote_join(
                desktop_customization_ui::upload_home(s).context("Desktop is unavailable")?,
                "Desktop",
            )
        } else {
            ensure!(
                upload_ready(s) && directory == s.remote_path,
                "Remote folder changed"
            );
            s.remote_path.clone()
        };
        s.files_uploads.pending = Some(Batch {
            id: packet.id,
            epoch,
            server,
            destination,
            desktop,
            names: HashSet::new(),
            roots: Vec::new(),
            current: None,
        });
        return Ok(false);
    }

    let batch = s.files_uploads.pending.as_mut().context("No active drop")?;
    ensure!(
        batch.id == packet.id
            && batch.epoch == s.epoch
            && Some(&batch.server) == s.selected.as_ref()
            && s.connected
            && s.sftp_available,
        "SSH session changed"
    );
    match packet.event {
        DropEvent::Begin { .. } => unreachable!(),
        DropEvent::Directory { path } => batch.add(&path, None)?,
        DropEvent::File {
            path,
            size,
            modified_ms,
        } => batch.add(&path, Some((size, modified_ms)))?,
        DropEvent::Chunk { data } => {
            let file = batch.current.as_mut().context("No active file")?;
            let bytes = STANDARD.decode(data)?;
            ensure!(
                !bytes.is_empty()
                    && bytes.len() <= CHUNK_BYTES
                    && bytes.len() as u64 <= file.remaining,
                "Unexpected file chunk length"
            );
            (&*file.handle).write_all(&bytes)?;
            file.remaining -= bytes.len() as u64;
        }
        DropEvent::FinishFile => {
            let file = batch.current.take().context("No active file")?;
            ensure!(file.remaining == 0, "Incomplete file");
            if let Some(time) = file.modified_ms.and_then(|ms| {
                std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_millis(ms))
            }) {
                file.handle.set_modified(time)?;
            }
        }
        DropEvent::Commit => {
            ensure!(
                batch.current.is_none() && !batch.roots.is_empty(),
                "Incomplete file drop"
            );
            let batch = s.files_uploads.pending.take().unwrap();
            let jobs = batch
                .roots
                .into_iter()
                .map(|root| {
                    let id = new_id();
                    let job = TransferJob {
                        local_path: root.folder.path().join(&root.name),
                        remote_path: remote_join(&batch.destination, &root.name),
                        id: id.clone(),
                        server_id: batch.server.clone(),
                        direction: TransferDirection::Upload,
                        total_bytes: root.size,
                        transferred_bytes: 0,
                        status: TransferStatus::Queued,
                    };
                    s.files_uploads.staged.insert(
                        id,
                        StagedSource {
                            folder: root.folder,
                            desktop: batch.desktop,
                        },
                    );
                    job
                })
                .collect();
            enqueue_transfers(s, jobs);
            return Ok(true);
        }
        DropEvent::Abort { reason } => {
            s.files_uploads.abort();
            if let Some(reason) = reason {
                anyhow::bail!("{reason}");
            }
        }
    }
    Ok(false)
}

fn handle(ui: &Ui, value: String) {
    if value.len() > MAX_PACKET_BYTES {
        return;
    }
    let Ok(packet) = serde_json::from_str::<Packet>(&value) else {
        return;
    };
    let id = packet.id;
    let serial = packet.serial;
    let aborting = matches!(packet.event, DropEvent::Abort { reason: None });
    let result = ui.state.revise(|s| {
        let result = receive(s, packet);
        if result.is_err()
            && s.files_uploads
                .pending
                .as_ref()
                .is_some_and(|batch| batch.id == id)
        {
            s.files_uploads.abort();
        }
        s.files_uploads.ack = format!("{id}:{serial}:{}", u8::from(result.is_ok()));
        result
    });
    match result {
        Ok(true) => ui.schedule(),
        Ok(false) => {}
        Err(error) if !aborting => ui.error(format!("无法上传拖入的文件：{error:#}")),
        Err(_) => {}
    }
}

pub(crate) fn bridge(ui: Ui) -> impl Widget {
    let state = ui.state;
    fragment((
        text()
            .class("files-upload-state hidden")
            .content(state.map(|s| {
                serde_json::json!({"epoch":s.epoch, "server":s.selected, "directory":s.remote_path})
                    .to_string()
            })),
        input()
            .class("files-upload-input hidden")
            .value("")
            .on(value_changed, move |event| {
                if let Event::ValueChanged { value, .. } = event {
                    handle(&ui, value);
                }
            }),
        text()
            .class("files-upload-ack hidden")
            .content(state.map(|s| s.files_uploads.ack.clone())),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_drop_does_not_publish_a_partial_tree() -> Result<()> {
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        state.connected = true;
        state.sftp_available = true;
        state.selected = Some("server".into());
        state.files_uploads.pending = Some(Batch {
            id: 1,
            epoch: state.epoch,
            server: "server".into(),
            destination: "/incoming".into(),
            desktop: false,
            roots: vec![],
            names: HashSet::new(),
            current: None,
        });
        let mut serial = 0;
        let mut send = |s: &mut State, event| {
            serial += 1;
            receive(
                s,
                Packet {
                    id: 1,
                    serial,
                    event,
                },
            )
        };
        send(
            &mut state,
            DropEvent::Directory {
                path: vec!["tree".into()],
            },
        )?;
        let staging = state.files_uploads.pending.as_ref().unwrap().roots[0]
            .folder
            .path()
            .to_owned();
        for invalid in ["..", ".", "a/b", "a\\b", ""] {
            assert!(
                send(
                    &mut state,
                    DropEvent::Directory {
                        path: vec!["tree".into(), invalid.into()]
                    }
                )
                .is_err()
            );
        }
        send(
            &mut state,
            DropEvent::File {
                path: vec!["tree".into(), "partial".into()],
                size: 10,
                modified_ms: None,
            },
        )?;
        assert!(send(&mut state, DropEvent::Commit).is_err());
        state.files_uploads.abort();
        assert!(!staging.exists());
        assert!(state.jobs.is_empty());
        Ok(())
    }
}
