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
                    when(cfg!(any(windows, target_os = "macos")), move || {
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
            relay: None,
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

pub(crate) const UPLOAD_PREFIX: &str = "glory:native:upload:";

pub(crate) fn file_events_script() -> String {
    include_str!("../../assets/file-list-events.js")
        .replace("__ARCNIX_UPLOAD_PREFIX__", UPLOAD_PREFIX)
}

#[test]
fn only_uploads_use_the_registered_native_route() {
    let script = file_events_script();
    assert_eq!(script.matches(UPLOAD_PREFIX).count(), 1);
    assert!(!"glory:native:other:".starts_with(UPLOAD_PREFIX));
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
        let Some(target) = text.strip_prefix(UPLOAD_PREFIX) else {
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

/// The folder a relay to `server` starts in: that server's current folder.
pub(crate) fn relay_folder(s: &State, server: &str) -> String {
    s.parked
        .get(&Some(server.to_owned()))
        .map(|session| session.remote_path.clone())
        .filter(|path| path.starts_with('/'))
        .unwrap_or_default()
}

/// Queues relays of `paths` on server `source` into `directory` on server
/// `target`. Each item keeps its name; folders merge like uploads.
fn queue_relay(
    s: &mut State,
    source: &str,
    paths: &[String],
    target: &str,
    directory: &str,
    direct: Option<bool>,
) -> Result<()> {
    ensure!(source != target, "Choose a different server");
    ensure!(
        directory.starts_with('/') && !directory.contains(['\0', '\\']),
        "Enter an absolute folder path on the destination server"
    );
    ensure!(!paths.is_empty(), "Nothing is selected");
    let mut names = HashSet::new();
    let mut jobs = Vec::with_capacity(paths.len());
    for path in paths {
        let name = path
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty() && *name != "." && *name != "..")
            .context("Cannot copy a server's root folder")?;
        ensure!(names.insert(name), "Duplicate item: {name}");
        jobs.push(TransferJob {
            id: new_id(),
            server_id: target.to_owned(),
            direction: TransferDirection::Upload,
            local_path: PathBuf::new(),
            remote_path: remote_join(directory, name),
            total_bytes: 0,
            transferred_bytes: 0,
            status: TransferStatus::Queued,
            relay: Some(arcnix_core::files::transfer::RelaySource {
                server_id: source.to_owned(),
                path: path.clone(),
            }),
        });
    }
    if let Some(replace) = direct {
        s.direct_copies
            .extend(jobs.iter().map(|job| (job.id.clone(), replace)));
    }
    enqueue_transfers(s, jobs);
    Ok(())
}

/// Copies `paths` from server `source` to `directory` on server `target`,
/// streaming through Arcnix. Both servers must stay connected.
pub(crate) fn relay(ui: &Ui, source: &str, paths: &[String], target: &str, directory: &str) {
    match ui
        .state
        .revise(|s| queue_relay(s, source, paths, target, directory, None))
    {
        Ok(()) => ui.schedule(),
        Err(error) => ui.error(format!("无法复制到其他服务器：{error:#}")),
    }
}

fn finish_send(ui: &Ui) {
    let Some((source, paths, target, destination, direct)) = ui.state.with(|s| match &s.dialog {
        Some(Dialog::SendToServer {
            source,
            paths,
            target,
            destination,
            direct,
            replace,
        }) => Some((
            source.clone(),
            paths.clone(),
            target.clone(),
            destination.trim().to_owned(),
            direct.then_some(*replace),
        )),
        _ => None,
    }) else {
        return;
    };
    let ready = ui
        .state
        .with(|s| s.selected.as_ref() == Some(&source) && file_actions::relay_server(s, &target));
    if !ready {
        ui.state.revise(|s| {
            s.dialog_error = "Both servers must stay connected. Select the items again.".into()
        });
        return;
    }
    let queued = ui
        .state
        .revise(|s| queue_relay(s, &source, &paths, &target, &destination, direct));
    match queued {
        // The relay runs in the destination's session, where its queue row and
        // any conflict prompt appear, so show that server.
        Ok(()) => {
            ui.close_dialog();
            ui.activate_server(target);
            ui.schedule();
        }
        Err(error) => ui.state.revise(|s| s.dialog_error = format!("{error:#}")),
    }
}

pub(crate) fn send_dialog(ui: Ui) -> impl Widget {
    let state = ui.state;
    when(
        state.map(|s| matches!(s.dialog, Some(Dialog::SendToServer { .. }))),
        move || {
            let submit = ui.clone();
            let enter = ui.clone();
            let cancel = ui.clone();
            let destination = state.map(|s| match &s.dialog {
                Some(Dialog::SendToServer { destination, .. }) => destination.clone(),
                _ => String::new(),
            });
            modal(
                ui.clone(),
                "Send to server",
                col().class("form-stack").fill((
                    text().class("dialog-description").content(i18n::bind(state.map(|s| {
                        match &s.dialog {
                            Some(Dialog::SendToServer { paths, .. }) if paths.len() == 1 => {
                                "The item is copied through Arcnix. Both servers must stay connected until it finishes."
                            }
                            _ => "The items are copied through Arcnix. Both servers must stay connected until they finish.",
                        }
                        .to_owned()
                    }))),
                    text().class("file-properties").selectable(true).content(state.map(|s| {
                        match &s.dialog {
                            Some(Dialog::SendToServer { paths, .. }) => paths.join("\n"),
                            _ => String::new(),
                        }
                    })),
                    col().class("field").fill((
                        text().class("field-label").content(i18n::bind("Destination server")),
                        row().class("choice-list").fill(
                            each(state.map(file_actions::relay_servers))
                                .key(|(id, _)| id.clone())
                                .children(move |item| {
                                    let (id, name) = item.value.get();
                                    let chosen = id.clone();
                                    sapid::button()
                                        .class(state.map(move |s| {
                                            match &s.dialog {
                                                Some(Dialog::SendToServer { target, .. })
                                                    if *target == id =>
                                                {
                                                    "choice active"
                                                }
                                                _ => "choice",
                                            }
                                            .to_owned()
                                        }))
                                        .label(name)
                                        .on_press(move || {
                                            state.revise(|s| {
                                                let folder = relay_folder(s, &chosen);
                                                if let Some(Dialog::SendToServer {
                                                    target,
                                                    destination,
                                                    ..
                                                }) = &mut s.dialog
                                                {
                                                    *target = chosen.clone();
                                                    *destination = folder;
                                                    s.dialog_error.clear();
                                                }
                                            })
                                        })
                                }),
                        ),
                    )),
                    col().class("field").fill((
                        text().class("field-label").content(i18n::bind("Destination folder")),
                        input()
                            .name(i18n::bind("Destination folder"))
                            .value(destination)
                            .on(value_changed, move |event| {
                                if let Event::ValueChanged { value, .. } = event {
                                    state.revise(|s| {
                                        if let Some(Dialog::SendToServer { destination, .. }) =
                                            &mut s.dialog
                                        {
                                            *destination = value;
                                            s.dialog_error.clear();
                                        }
                                    });
                                }
                            })
                            .on(commit, move |_| finish_send(&enter)),
                    )),
                    direct_option(state),
                )),
                (
                    btn("取消", move || cancel.close_dialog()),
                    sapid::button()
                        .class("button primary")
                        .label(i18n::bind("Copy to server"))
                        .on_press(move || finish_send(&submit)),
                ),
            )
        },
    )
}

/// The "copy directly" option of Send to server and what it writes.
fn direct_option(state: Cage<State>) -> impl Widget {
    let set = move |change: fn(&mut bool, &mut bool)| {
        state.revise(|s| {
            if let Some(Dialog::SendToServer {
                direct, replace, ..
            }) = &mut s.dialog
            {
                change(direct, replace);
            }
        })
    };
    let flag = move |pick: fn(bool, bool) -> bool| {
        state.map(move |s| match &s.dialog {
            Some(Dialog::SendToServer {
                direct, replace, ..
            }) => pick(*direct, *replace),
            _ => false,
        })
    };
    col().class("field").fill((
        sapid::checkbox()
            .label(i18n::bind("Copy directly between the servers with rsync"))
            .checked(flag(|direct, _| direct))
            .on_checked_change(move |_| set(|direct, _| *direct = !*direct)),
        when(flag(|direct, _| direct), move || {
            col().class("form-stack").fill((
                text().class("subtle").content(i18n::bind(
                    "Faster when the destination can reach the source's SSH port and both have rsync. \
                     For the copy, a temporary key is added to authorized_keys on the source server. \
                     It can only read the selected items with rsync, only from the destination's address, \
                     and only for 15 minutes; it is removed when the copy ends. The key pair stays in a private \
                     temporary folder on the destination. If a check fails, the items are relayed through Arcnix \
                     instead. Symbolic links are copied as links, and Pause does not apply.",
                )),
                sapid::checkbox()
                    .label(i18n::bind("Replace existing files that differ"))
                    .checked(flag(|_, replace| replace))
                    .on_checked_change(move |_| set(|_, replace| *replace = !*replace)),
            ))
        }),
    ))
}

#[cfg(test)]
mod relay_tests {
    use super::*;

    #[test]
    fn relays_queue_uploads_that_read_from_the_source_server() {
        let mut s = State::new(AppConfig::default(), String::new(), String::new());
        let paths = vec!["/srv/site".to_owned(), "/srv/notes.txt".to_owned()];
        queue_relay(&mut s, "a", &paths, "b", "/backup/", None).unwrap();
        assert_eq!(s.jobs.len(), 2);
        let job = &s.jobs[0];
        assert_eq!(job.server_id, "b");
        assert_eq!(job.direction, TransferDirection::Upload);
        assert_eq!(job.remote_path, "/backup/site");
        assert!(job.local_path.as_os_str().is_empty());
        assert_eq!(
            job.relay,
            Some(arcnix_core::files::transfer::RelaySource {
                server_id: "a".into(),
                path: "/srv/site".into(),
            })
        );
        // One batch, so a conflict rule for "this transfer" covers both.
        assert_eq!(
            s.batch(&s.jobs[0].id).unwrap(),
            s.batch(&s.jobs[1].id).unwrap()
        );

        for (source, paths, target, directory) in [
            ("a", vec!["/srv/site"], "a", "/backup"),
            ("a", vec!["/srv/site"], "b", "backup"),
            ("a", vec!["/srv/site"], "b", "/back\\up"),
            ("a", vec!["/"], "b", "/backup"),
            ("a", vec!["/one/site", "/two/site"], "b", "/backup"),
            ("a", vec![], "b", "/backup"),
        ] {
            let paths = paths.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(queue_relay(&mut s, source, &paths, target, directory, Some(false)).is_err());
        }
        assert_eq!(s.jobs.len(), 2);
        assert!(s.direct_copies.is_empty());

        // A direct copy is remembered per job, with its choice for existing files.
        queue_relay(&mut s, "a", &paths[..1], "b", "/backup", Some(true)).unwrap();
        assert_eq!(s.direct_copies.get(&s.jobs[2].id), Some(&true));
    }
}
