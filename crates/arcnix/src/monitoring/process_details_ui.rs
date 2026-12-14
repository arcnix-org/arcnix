//! The process details dialog in Monitor → Processes: one Linux process read
//! on demand, with End process (SIGTERM) and Force end (SIGKILL).
use arcnix_core::automation::administrator::Access;
use arcnix_core::observability::process_actions::{Details, Outcome, Signal};
use zeroize::Zeroizing;

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::btn;
use crate::server_apps_worker::{Action as AppAction, Reply};
use crate::*;

#[derive(Clone, Default)]
pub(crate) struct View {
    /// Tells this dialog's results from those of one opened earlier.
    identity: String,
    pid: u32,
    program: String,
    reading: Option<u64>,
    details: Option<Arc<Details>>,
    error: String,
    signalling: Option<(u64, Signal)>,
    /// What the last signal did, when the dialog stays open after it.
    outcome: String,
    administrator: bool,
    password: Zeroizing<String>,
    cancel: Arc<AtomicBool>,
}

/// Forget the typed password when the dialog closes. A signal still running
/// keeps its place, so its result is reported after the dialog is gone.
pub(crate) fn dismiss(s: &mut State) {
    if open(s) {
        view_mut(s).password = Zeroizing::default();
    }
}

impl View {
    /// Stop the old dialog's worker before its desktop state is discarded.
    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }
}

/// No signal from an earlier dialog is still waiting for its result.
pub(crate) fn idle_for_new(s: &State) -> bool {
    view(s).signalling.is_none()
}

fn view(s: &State) -> &View {
    &s.server_apps.processes.details
}

fn view_mut(s: &mut State) -> &mut View {
    &mut s.server_apps.processes.details
}

fn open(s: &State) -> bool {
    s.dialog == Some(Dialog::ProcessDetails)
}

fn idle(s: &State) -> bool {
    s.connected && !s.system_task_running && open(s) && view(s).signalling.is_none()
}

/// Why ending this process isn't offered, or `None` when it is.
fn unavailable(details: &Details) -> Option<&'static str> {
    if details.state == "Z" && details.threads <= 1 {
        Some(
            "This process has already exited. It stays listed until its parent process collects it.",
        )
    } else if details.protected {
        Some("This process runs the system or serves an SSH session, so Arcnix won't end it.")
    } else if !details.signals {
        Some("Ending processes needs Python 3.9 or newer on the server.")
    } else {
        None
    }
}

fn can_signal(s: &State) -> bool {
    idle(s)
        && view(s)
            .details
            .as_deref()
            .is_some_and(|details| unavailable(details).is_none())
}

/// Open the dialog for `pid` and read its details.
pub(crate) fn show(ui: &Ui, pid: u32, program: String) {
    let ready = ui.state.revise(|s| {
        // A signal from an earlier dialog is still running: wait for its result.
        if !s.connected
            || s.system_task_running
            || s.dialog.is_some()
            || pid == 0
            || view(s).signalling.is_some()
        {
            return false;
        }
        view(s).cancel();
        *view_mut(s) = View {
            identity: new_id(),
            pid,
            program,
            ..View::default()
        };
        true
    });
    if !ready {
        return;
    }
    ui.open_dialog(Dialog::ProcessDetails);
    read(ui);
}

fn read(ui: &Ui) {
    let pid = ui
        .state
        .with(|s| (idle(s) && view(s).reading.is_none()).then(|| view(s).pid));
    if let Some(pid) = pid {
        let result = ui.submit_worker(Action::ServerApps(AppAction::ProcessDetails(pid)));
        ui.state.revise(|s| {
            let view = view_mut(s);
            super::track_read(result, &mut view.reading, &mut view.error);
        });
    }
}

fn signal(ui: &Ui, signal: Signal) {
    let request = ui.state.revise(|s| {
        if !can_signal(s) {
            return None;
        }
        let view = view_mut(s);
        if view.administrator
            && !arcnix_core::automation::administrator::password_valid(&view.password)
        {
            s.dialog_error = i18n::translate("Invalid administrator password");
            return None;
        }
        view.cancel = Arc::new(AtomicBool::new(false));
        let request = (
            Box::new(view.details.as_deref()?.target(signal)),
            view.administrator,
            // Kept until the dialog closes, so Force end can follow End.
            view.password.clone(),
            view.cancel.clone(),
        );
        view.outcome.clear();
        view.error.clear();
        s.dialog_error.clear();
        Some(request)
    });
    if let Some((target, administrator, sudo, cancel)) = request {
        let serial = ui.send(Action::ServerApps(AppAction::ProcessSignal {
            target,
            administrator,
            sudo,
            cancel,
        }));
        ui.state
            .revise(|s| view_mut(s).signalling = Some((serial, signal)));
    }
}

/// Take a reply for this dialog; others are handed back.
pub(crate) fn apply(
    session: &mut SessionMut<'_>,
    target: &session_routing::Target,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> std::result::Result<bool, Box<std::result::Result<Reply, String>>> {
    let reading = session.server_apps.processes.details.reading;
    let signalling = session
        .server_apps
        .processes
        .details
        .signalling
        .map(|(serial, _)| serial);
    if reading == Some(serial) {
        let view = &mut session.server_apps.processes.details;
        view.reading = None;
        match result {
            Ok(Reply::ProcessDetails(details)) if details.pid == view.pid => {
                view.details = Some(Arc::from(details));
            }
            Ok(_) => view.error = "Invalid process details response".into(),
            Err(error) => view.error = error,
        }
        return Ok(false);
    }
    if signalling != Some(serial) {
        return match result {
            Ok(Reply::ProcessDetails(_) | Reply::ProcessSignal(_)) => Ok(false),
            other => Err(Box::new(other)),
        };
    }
    let showing = *session.dialog == Some(Dialog::ProcessDetails);
    let view = &mut session.server_apps.processes.details;
    let Some((_, sent)) = view.signalling.take() else {
        return Ok(false);
    };
    if !showing {
        view.password = Zeroizing::default();
    }
    let ended = match result {
        Ok(Reply::ProcessSignal(Outcome::Signalled(receipt))) if receipt.exited => {
            let message = format!("Process {} ended", view.pid);
            view.password = Zeroizing::default();
            if showing {
                *session.dialog = None;
                session.dialog_error.clear();
            }
            session.server_apps.processes.notice = message;
            true
        }
        Ok(Reply::ProcessSignal(Outcome::Signalled(_))) => {
            let outcome = match sent {
                Signal::Term => {
                    "The process is still running. It may need more time to shut down, or it ignores the request; Force end stops it now."
                }
                Signal::Kill => {
                    "SIGKILL was sent, but the process hasn't exited yet. It may be waiting on a disk or network operation."
                }
            };
            if showing {
                view.outcome = outcome.into();
            } else {
                session.server_apps.processes.notice = outcome.into();
            }
            false
        }
        Ok(Reply::ProcessSignal(Outcome::Refused(access))) => {
            view.administrator = true;
            let message = match access {
                Access::PasswordRequired { error } if !error.is_empty() => error,
                Access::PasswordRequired { .. } => {
                    "Enter the administrator password to end this process.".into()
                }
                Access::Unavailable(message) => message,
                Access::Granted => String::new(),
            };
            if showing {
                *session.dialog_error = i18n::translate(&message);
            } else {
                // Closed meanwhile: the process wasn't ended, so say so in the list.
                session.server_apps.processes.error = message;
            }
            false
        }
        Ok(_) => {
            let message = "Invalid process signal response".to_owned();
            if showing {
                view.error = message;
            } else {
                session.server_apps.processes.error = message;
            }
            false
        }
        Err(error) => {
            if showing {
                *session.dialog_error = error;
            } else {
                session.server_apps.processes.error = error;
            }
            false
        }
    };
    if ended && *target == session_routing::Target::Parked {
        processes_ui::mark_stale_for_parked(session);
        return Ok(false);
    }
    Ok(ended && *target == session_routing::Target::Active)
}

fn fact(
    label: &'static str,
    value: impl Fn(&Details) -> String + 'static,
    state: Cage<State>,
) -> impl Widget {
    row().class("process-details-fact").fill((
        text().class("subtle").content(i18n::bind(label)),
        text().selectable(true).content(
            state
                .map(move |s| view(s).details.as_deref().map(&value).unwrap_or_default())
                .with_partial_eq(),
        ),
    ))
}

fn copy_command_line(ui: &Ui) {
    let line = ui
        .state
        .with(|s| view(s).details.as_ref().map(|d| d.command_line.clone()));
    let line = ui.state.with(|s| {
        view(s)
            .details
            .as_ref()
            .filter(|d| !d.command_line_truncated)
            .and(line)
    });
    if let Some(line) = line.filter(|line| !line.is_empty()) {
        match clipboard::copy(&line) {
            Ok(()) => ui.log(i18n::translate("Command line copied")),
            Err(error) => ui.error(format!("{error:#}")),
        }
    }
}

fn open_folder(ui: &Ui) {
    let folder = ui.state.with(|s| {
        s.sftp_available
            .then(|| view(s).details.as_ref()?.directory.clone())
            .flatten()
    });
    if let Some(folder) = folder {
        ui.close_dialog();
        ui.open_desktop_app(WorkspacePage::Files(0));
        file_browser::navigate(ui, true, folder);
    }
}

pub(crate) fn dialog(ui: Ui) -> impl Widget {
    let state = ui.state;
    each(state.map(|s| {
        open(s)
            .then(|| view(s).identity.clone())
            .into_iter()
            .collect::<Vec<_>>()
    }))
    .key(Clone::clone)
    .children(move |item| {
        let _ = item;
        let (cancel, term, kill, copy, folder) =
            (ui.clone(), ui.clone(), ui.clone(), ui.clone(), ui.clone());
        let loaded = state.map(|s| view(s).details.is_some());
        modal(
            ui.clone(),
            "Process details",
            col().class("form-stack process-details").fill((
                text().class("process-details-title").selectable(true).content(state.map(|s| {
                    let view = view(s);
                    let name = view
                        .details
                        .as_ref()
                        .map_or(view.program.as_str(), |d| d.command.as_str());
                    format!("{name} · PID {}", view.pid)
                })),
                when(state.map(|s| view(s).reading.is_some()), || {
                    text().class("subtle").content(i18n::bind("Reading process details…"))
                }),
                text()
                    .class("error process-details-error")
                    .content(i18n::bind(state.map(|s| view(s).error.clone()))),
                when(loaded, move || {
                    col().class("process-details-facts").fill((
                        fact(
                            "User",
                            |d| match &d.user {
                                Some(user) => format!("{user} ({})", d.uid),
                                None => d.uid.to_string(),
                            },
                            state,
                        ),
                        fact("Parent PID", |d| d.ppid.to_string(), state),
                        fact("State", |d| d.state.clone(), state),
                        fact("Threads", |d| d.threads.to_string(), state),
                        fact("Nice", |d| d.nice.to_string(), state),
                        fact("Started", |d| formatting::timestamp(Some(d.started)), state),
                        fact(
                            "Executable",
                            |d| d.executable.clone().unwrap_or_else(|| "—".into()),
                            state,
                        ),
                        fact(
                            "Working folder",
                            |d| d.directory.clone().unwrap_or_else(|| "—".into()),
                            state,
                        ),
                        col().class("field").fill((
                            text().class("field-label").content(i18n::bind("Command line")),
                            text()
                                .class("process-details-command")
                                .selectable(true)
                                .content(state.map(|s| {
                                    view(s)
                                        .details
                                        .as_ref()
                                        .map(|d| {
                                            if d.command_line.is_empty() {
                                                "—".into()
                                            } else {
                                                d.command_line.clone()
                                            }
                                        })
                                        .unwrap_or_default()
                                })),
                            when(
                                state.map(|s| {
                                    view(s)
                                        .details
                                        .as_ref()
                                        .is_some_and(|d| d.command_line_truncated)
                                }),
                                || {
                                    text().class("subtle").content(i18n::bind(
                                        "This command line is too long to show in full, so it can't be copied.",
                                    ))
                                },
                            ),
                        )),
                        row().class("process-details-tools").fill((
                            btn("Copy command line", {
                                let copy = copy.clone();
                                move || copy_command_line(&copy)
                            })
                                .class("button compact")
                                .enabled(state.map(|s| {
                                    view(s)
                                        .details
                                        .as_ref()
                                        .is_some_and(|d| {
                                            !d.command_line.is_empty() && !d.command_line_truncated
                                        })
                                })),
                            btn("Open working folder in Files", {
                                let folder = folder.clone();
                                move || open_folder(&folder)
                            })
                                .class("button compact")
                                .enabled(state.map(|s| {
                                    s.sftp_available
                                        && view(s)
                                            .details
                                            .as_ref()
                                            .is_some_and(|d| d.directory.is_some())
                                })),
                        )),
                        text().class("subtle").content(i18n::bind(state.map(|s| {
                            view(s)
                                .details
                                .as_deref()
                                .and_then(unavailable)
                                .unwrap_or_default()
                                .to_owned()
                        }))),
                    ))
                }),
                when(
                    state.map(|s| view(s).details.as_deref().is_some_and(|d| unavailable(d).is_none())),
                    move || {
                        col().class("form-stack").fill((
                            text().class("observability-warning").content(i18n::bind(
                                "End process asks the process to exit (SIGTERM) and waits up to 3 seconds. Force end stops it at once (SIGKILL) and may lose unsaved data. A service manager may start it again.",
                            )),
                            sapid::checkbox()
                                .class("process-details-admin")
                                .label(i18n::bind("End as administrator"))
                                .checked(state.map(|s| view(s).administrator))
                                .enabled(state.map(idle))
                                .on_checked_change(move |checked| {
                                    state.revise(|s| {
                                        if idle(s) {
                                            let view = view_mut(s);
                                            view.administrator = checked;
                                            view.password = Zeroizing::default();
                                            s.dialog_error.clear();
                                        }
                                    })
                                }),
                            when(state.map(|s| view(s).administrator), move || {
                                col().class("field").fill((
                                    text()
                                        .class("field-label")
                                        .content(i18n::bind("Administrator password (optional)")),
                                    input()
                                        .class("process-details-password")
                                        .purpose(Purpose::Password)
                                        .name(i18n::bind("Administrator password (optional)"))
                                        .value(state.map(|s| view(s).password.to_string()))
                                        .enabled(state.map(idle))
                                        .on(value_changed, move |event| {
                                            if let Event::ValueChanged { value, .. } = event {
                                                state.revise(|s| {
                                                    if idle(s) {
                                                        view_mut(s).password = Zeroizing::new(value);
                                                        s.dialog_error.clear();
                                                    }
                                                });
                                            }
                                        }),
                                ))
                            }),
                            text()
                                .class("subtle process-details-outcome")
                                .content(i18n::bind(state.map(|s| view(s).outcome.clone()))),
                            when(state.map(|s| view(s).signalling.is_some()), || {
                                text().class("subtle").content(i18n::bind("Ending process…"))
                            }),
                        ))
                    },
                ),
            )),
            (
                btn("Close", move || cancel.close_dialog()),
                btn("End process", move || signal(&term, Signal::Term))
                    .class("button process-details-end")
                    .enabled(state.map(can_signal)),
                btn("Force end", move || signal(&kill, Signal::Kill))
                    .class("button danger process-details-kill")
                    .enabled(state.map(can_signal)),
            ),
        )
    })
}

#[cfg(test)]
mod teardown_tests {
    use super::*;

    #[test]
    fn connection_reset_cancels_the_old_process_view_only() {
        let mut s = State::new(AppConfig::default(), String::new(), String::new());
        let other = ServerSession::new(String::new());
        let parked = other.server_apps.processes.details.cancel.clone();
        s.parked.insert(Some("other".into()), other);
        s.dialog = Some(Dialog::ProcessDetails);
        s.dialog_error = "old".into();
        let running = view(&s).cancel.clone();
        s.reset_connection_apps();
        assert!(running.load(Ordering::Acquire));
        assert!(!view(&s).cancel.load(Ordering::Acquire));
        assert!(!parked.load(Ordering::Acquire));
        assert!(s.dialog.is_none());
        assert!(s.dialog_error.is_empty());
    }

    #[test]
    fn parked_process_details_and_signal_replies_stay_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let mut s = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("A".to_owned());
        s.selected = Some("B".into());
        s.dialog = Some(Dialog::ProcessDetails);
        s.dialog_error = "foreground".into();
        s.server_apps.processes.details.reading = Some(20);

        let mut parked = ServerSession::new(String::new());
        parked.selected = key.clone();
        parked.dialog = Some(Dialog::ProcessDetails);
        parked.server_apps.processes.details.pid = 42;
        parked.server_apps.processes.details.reading = Some(10);
        parked.server_apps.processes.details.signalling = Some((11, Signal::Term));
        parked.server_apps.processes.pending = Some(12);
        s.parked.insert(key.clone(), parked);

        // Stale error for another serial does not touch parked or foreground.
        assert!(
            s.apply_session_server_app_reply(
                &session_routing::Target::Parked,
                &key,
                9,
                Err("stale".into()),
                &store,
            )
            .is_err()
        );
        assert_eq!(
            s.parked[&key].server_apps.processes.details.reading,
            Some(10)
        );
        assert!(
            s.parked[&key]
                .server_apps
                .processes
                .details
                .error
                .is_empty()
        );

        // Matching read error settles only the parked owner.
        assert!(matches!(
            s.apply_session_server_app_reply(
                &session_routing::Target::Parked,
                &key,
                10,
                Err("read failed".into()),
                &store,
            ),
            Ok(server_apps_ui::SessionFollowUp::None)
        ));
        assert!(
            s.parked[&key]
                .server_apps
                .processes
                .details
                .reading
                .is_none()
        );
        assert_eq!(
            s.parked[&key].server_apps.processes.details.error,
            "read failed"
        );

        // Duplicate error for settled serial 10 is ignored and does not overwrite a newer read.
        s.parked
            .get_mut(&key)
            .unwrap()
            .server_apps
            .processes
            .details
            .reading = Some(15);
        s.parked
            .get_mut(&key)
            .unwrap()
            .server_apps
            .processes
            .details
            .error
            .clear();
        assert!(
            s.apply_session_server_app_reply(
                &session_routing::Target::Parked,
                &key,
                10,
                Err("duplicate".into()),
                &store,
            )
            .is_err()
        );
        assert_eq!(
            s.parked[&key].server_apps.processes.details.reading,
            Some(15)
        );
        assert!(
            s.parked[&key]
                .server_apps
                .processes
                .details
                .error
                .is_empty()
        );

        // Exited signal closes parked dialog and marks parked process list stale without touching
        // foreground.
        assert!(matches!(
            s.apply_session_server_app_reply(
                &session_routing::Target::Parked,
                &key,
                11,
                Ok(Reply::ProcessSignal(Outcome::Signalled(
                    arcnix_core::observability::process_actions::Receipt {
                        signal: Signal::Term,
                        exited: true,
                    }
                ))),
                &store,
            ),
            Ok(server_apps_ui::SessionFollowUp::None)
        ));
        let owner = &s.parked[&key];
        assert!(owner.dialog.is_none());
        assert!(owner.server_apps.processes.stale);
        assert_eq!(owner.server_apps.processes.notice, "Process 42 ended");
        assert!(s.dialog == Some(Dialog::ProcessDetails));
        assert_eq!(s.dialog_error, "foreground");
        assert_eq!(s.server_apps.processes.details.reading, Some(20));
        assert!(!s.server_apps.processes.stale);
    }
}
