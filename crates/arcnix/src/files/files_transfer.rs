//! Upload native filesystem drops and download Files selections through the transfer queue.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::*;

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

#[derive(Deserialize)]
pub(crate) struct Destination {
    epoch: u64,
    server: String,
    directory: String,
    desktop: bool,
}

pub(crate) type DropSender = async_channel::Sender<Result<(Destination, Vec<PathBuf>)>>;

fn enqueue(s: &mut State, target: Destination, paths: Vec<PathBuf>) -> Result<()> {
    ensure!(
        s.epoch == target.epoch && s.selected.as_ref() == Some(&target.server),
        "SSH session changed"
    );
    let destination = if target.desktop {
        remote_join(
            desktop_customization_ui::upload_home(s).context("Desktop is unavailable")?,
            "Desktop",
        )
    } else {
        ensure!(
            upload_ready(s) && s.remote_path == target.directory,
            "Remote folder changed"
        );
        target.directory
    };
    ensure!(!paths.is_empty(), "Cannot read a dropped item");
    let mut jobs = Vec::with_capacity(paths.len());
    let mut names = HashSet::new();
    for path in paths {
        ensure!(path.is_absolute(), "Cannot read a dropped item");
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|name| safe_local_name(name))
            .context("Invalid dropped path")?;
        ensure!(
            names.insert(name.to_owned()),
            "Duplicate dropped item: {name}"
        );
        jobs.push(TransferJob {
            remote_path: remote_join(&destination, name),
            local_path: path,
            id: new_id(),
            server_id: target.server.clone(),
            direction: TransferDirection::Upload,
            total_bytes: 0,
            transferred_bytes: 0,
            status: TransferStatus::Queued,
        });
    }
    if target.desktop {
        s.desktop_uploads
            .extend(jobs.iter().map(|job| job.id.clone()));
    }
    enqueue_transfers(s, jobs);
    Ok(())
}

pub(crate) fn listen(ui: &Ui) -> glory::ui::Result<DropSender> {
    let (tx, rx) = async_channel::unbounded::<Result<(Destination, Vec<PathBuf>)>>();
    let uploads = ui.clone();
    ui.scope.spawn(async move {
        while let Ok(drop) = rx.recv().await {
            match drop
                .and_then(|(target, paths)| uploads.state.revise(|s| enqueue(s, target, paths)))
            {
                Ok(()) => uploads.schedule(),
                Err(error) => uploads.error(format!("无法上传拖入的文件：{error:#}")),
            }
        }
    })?;
    Ok(tx)
}

pub(crate) fn bridge(ui: Ui) -> impl Widget {
    fragment((
        text().class("files-upload-state hidden").content(ui.state.map(|s| {
            serde_json::json!({"epoch": s.epoch, "server": s.selected, "directory": s.remote_path}).to_string()
        })),
        btn("Cannot read a dropped item", move || ui.error("Cannot read a dropped item"))
            .class("files-upload-error hidden"),
    ))
}

#[cfg(windows)]
pub(crate) fn windows_drop(
    view: &wry::WebView,
    drops: DropSender,
) -> Result<(), glory::wry::shell::ShellError> {
    use std::os::windows::ffi::OsStringExt;

    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2File, ICoreWebView2WebMessageReceivedEventArgs2,
    };
    use webview2_com::{CoTaskMemPWSTR, WebMessageReceivedEventHandler};
    use windows::core::{Interface, PWSTR};
    use wry::WebViewExtWindows;

    // Wry also listens for string messages. Only WebView2 file objects supply paths.
    let handler = WebMessageReceivedEventHandler::create(Box::new(move |_, args| unsafe {
        let Some(args) = args else { return Ok(()) };
        // Ordinary renderer messages have no additional objects. Do not copy their payloads.
        let Ok(objects) = args
            .cast::<ICoreWebView2WebMessageReceivedEventArgs2>()
            .and_then(|args| args.AdditionalObjects())
        else {
            return Ok(());
        };
        let mut text = PWSTR::null();
        args.TryGetWebMessageAsString(&mut text)?;
        let text = CoTaskMemPWSTR::from(text).to_string();
        let Some(target) = text.strip_prefix("glory:native:upload:") else {
            return Ok(());
        };
        let drop = (|| -> Result<_> {
            let target = serde_json::from_str::<Destination>(target)?;
            let mut count = 0;
            objects.Count(&mut count)?;
            ensure!(count > 0, "Cannot read a dropped item");
            let paths = (0..count)
                .map(|index| -> Result<PathBuf> {
                    let file: ICoreWebView2File = objects.GetValueAtIndex(index)?.cast()?;
                    let mut path = PWSTR::null();
                    file.Path(&mut path)?;
                    let path = CoTaskMemPWSTR::from(path);
                    Ok(std::ffi::OsString::from_wide(path.as_ref().as_pcwstr().as_wide()).into())
                })
                .collect::<Result<Vec<_>>>()?;
            Ok((target, paths))
        })();
        let _ = drops.try_send(drop);
        Ok(())
    }));
    let mut token = 0;
    unsafe { view.webview().add_WebMessageReceived(&handler, &mut token) }
        .map_err(|e| glory::wry::shell::ShellError(e.to_string()))
}

#[cfg(not(windows))]
pub(crate) fn webkit_drop(
    view: &wry::WebView,
    paths: Vec<PathBuf>,
    (x, y): (i32, i32),
    drops: &DropSender,
) {
    let sender = drops.clone();
    let script = format!("window.arcnixUploadDestinationAt({x},{y})");
    if let Err(error) = view.evaluate_script_with_callback(&script, move |value| {
        // Null means the pointer landed outside an upload surface.
        if let Ok(Some(target)) = serde_json::from_str::<Option<Destination>>(&value) {
            let _ = sender.try_send(Ok((target, paths.clone())));
        }
    }) {
        let _ = drops.try_send(Err(anyhow::anyhow!(
            "Cannot locate the upload destination: {error}"
        )));
    }
}
