use arcnix_core::observability::processes::Process;

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::{btn, text_action};
use crate::server_apps_worker::{Action as AppAction, Reply};
use crate::*;

#[derive(Clone, Default)]
pub(crate) struct Runtime {
    pub(crate) pending: Option<u64>,
    /// The pending read started before a process was ended.
    pub(crate) stale: bool,
    snapshot: Option<Arc<[Process]>>,
    filter: String,
    filtered: Option<Arc<[usize]>>,
    pub(crate) error: String,
    port_details: bool,
    /// What the last action in the list did, such as ending a process.
    pub(crate) notice: String,
    pub(crate) details: process_details_ui::View,
}

pub(crate) fn port_details_visible(s: &State) -> bool {
    s.server_apps.processes.port_details
}

pub(crate) fn show_port_details(s: &mut State, show: bool) {
    s.server_apps.processes.port_details = show;
    if !show {
        resource_ports_ui::dismiss(s);
    }
}

fn ready(s: &State) -> bool {
    s.connected
        && !s.system_task_running
        && s.server_apps.processes.pending.is_none()
        && monitor_ui::active(s) == Some(monitor_ui::Section::Processes)
}

pub(crate) fn enter(ui: &Ui) {
    if ui.state.with(|s| {
        !port_details_visible(s)
            && s.server_apps.processes.snapshot.is_none()
            && s.server_apps.processes.error.is_empty()
    }) {
        refresh_processes(ui);
    }
    ui.ports_enter();
}

fn refresh(ui: &Ui) {
    ui.state.revise(|s| s.server_apps.processes.notice.clear());
    refresh_processes(ui);
    ui.ports_refresh_as_user();
}

/// Read the list again after the details dialog ended a process.
pub(crate) fn refresh_after_signal(ui: &Ui) {
    ui.state.revise(|s| {
        let hidden = monitor_ui::active(s) != Some(monitor_ui::Section::Processes);
        let view = &mut s.server_apps.processes;
        if view.pending.is_some() {
            // A list read before the signal may still show the process.
            view.stale = true;
        } else if hidden {
            // Not on the list now: reload it when Processes opens again.
            view.snapshot = None;
            view.filtered = None;
            view.error.clear();
        }
    });
    refresh_processes(ui);
    ui.ports_refresh_as_user();
}

fn refresh_processes(ui: &Ui) {
    if ui.state.with(ready) {
        let result = ui.submit_worker(Action::ServerApps(AppAction::Processes));
        ui.state.revise(|s| {
            super::track_read(
                result,
                &mut s.server_apps.processes.pending,
                &mut s.server_apps.processes.error,
            );
        });
    }
}

pub(crate) fn mark_stale_for_parked(session: &mut SessionMut<'_>) {
    let view = &mut session.server_apps.processes;
    if view.pending.is_some() {
        view.stale = true;
    } else {
        view.snapshot = None;
        view.filtered = None;
        view.error.clear();
    }
}

pub(crate) fn finish_stale_refresh(ui: &Ui) {
    if ui.state.with(ready) {
        refresh_processes(ui);
    } else {
        ui.state.revise(|s| {
            let hidden = monitor_ui::active(s) != Some(monitor_ui::Section::Processes);
            let view = &mut s.server_apps.processes;
            if hidden {
                // Read again when Processes opens.
                view.snapshot = None;
                view.filtered = None;
                view.error.clear();
            } else {
                // Shown but busy (a system task): keep the rows.
                let stale = i18n::translate("The list may be out of date; refresh it.");
                view.notice = if view.notice.is_empty() {
                    stale
                } else {
                    format!("{} {stale}", i18n::translate(&view.notice))
                };
            }
        });
    }
}

pub(crate) fn apply(
    session: &mut SessionMut<'_>,
    target: &session_routing::Target,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> std::result::Result<bool, Box<std::result::Result<Reply, String>>> {
    if session.server_apps.processes.pending != Some(serial) {
        return match result {
            Ok(Reply::Processes(_)) => Ok(false),
            other => Err(Box::new(other)),
        };
    }
    let view = &mut session.server_apps.processes;
    view.pending = None;
    if std::mem::take(&mut view.stale) {
        if *target == session_routing::Target::Parked {
            view.snapshot = None;
            view.filtered = None;
            view.error.clear();
            return Ok(false);
        }
        // Read before a process was ended: keep the rows on screen and
        // read again.
        return Ok(true);
    }
    match result {
        Ok(Reply::Processes(rows)) => {
            view.snapshot = Some(rows.into());
            update_filter_session(session);
        }
        Ok(_) => view.error = "Invalid process inventory response".into(),
        Err(error) => view.error = error,
    }
    Ok(false)
}

impl Runtime {
    fn count(&self) -> usize {
        self.filtered.as_deref().map_or_else(
            || self.snapshot.as_deref().unwrap_or_default().len(),
            |indices| indices.len(),
        )
    }

    fn process(&self, row: usize) -> Option<&Process> {
        let index = match &self.filtered {
            Some(indices) => *indices.get(row)?,
            None => row,
        };
        self.snapshot.as_ref()?.get(index)
    }
}

// Store indices into the sorted snapshot so scrolling never repeats a filter or port lookup
// across the inventory. An unfiltered list indexes the snapshot directly.
pub(crate) fn update_filter(s: &mut State) {
    update_filter_session(&mut s.session_mut());
}

fn update_filter_session(session: &mut SessionMut<'_>) {
    let has_linux_details = session.local_desktop.is_none()
        && session
            .metrics
            .remote_platform
            .is_none_or(|os| os == arcnix_core::connection::host::HostOs::Linux);
    let view = &session.server_apps.processes;
    let filter = view.filter.trim().to_lowercase();
    let indices = (!filter.is_empty()).then(|| {
        view.snapshot
            .as_deref()
            .unwrap_or_default()
            .iter()
            .enumerate()
            .filter_map(|(index, p)| {
                (p.program.to_lowercase().contains(&filter)
                    || p.pid.to_string().contains(&filter)
                    || p.uid.is_some_and(|uid| uid.to_string().contains(&filter))
                    || resource_ports_ui::process_ports_for(session.ports, has_linux_details, p)
                        .to_ascii_lowercase()
                        .contains(&filter))
                .then_some(index)
            })
            .collect()
    });
    session.server_apps.processes.filtered = indices;
}

fn status(s: &State) -> &'static str {
    let view = &s.server_apps.processes;
    if view.pending.is_some() {
        "Reading processes…"
    } else if view.snapshot.is_some() && !view.error.is_empty() {
        "Showing the previous process snapshot"
    } else {
        ""
    }
}

pub(crate) fn page(ui: Ui) -> impl Widget {
    let state = ui.state;
    let details = ui.clone();
    fragment((
        when(state.map(port_details_visible), move || {
            let back = details.clone();
            col().class("monitor-port-details").fill((
                row().fill(btn("Back to processes", move || {
                    state.revise(|s| show_port_details(s, false));
                    enter(&back);
                })),
                resource_ports_ui::panel(details.clone()),
            ))
        }),
        when(state.map(|s| !port_details_visible(s)), move || {
            inventory(ui.clone())
        }),
    ))
}

fn inventory(ui: Ui) -> impl Widget {
    let state = ui.state;
    let details = ui.clone();
    let rows = ui.clone();
    col().class("monitor-process-inventory").fill((
        row().class("monitor-process-toolbar").fill((
            input()
                .class("monitor-process-filter")
                .name(i18n::bind("Filter by program, PID, UID or port"))
                .semantics(state.map(|s| {
                    Some(Box::new(glory::render::Semantics {
                        placeholder: Some(crate::i18n::translate_for(
                            "Filter processes",
                            s.config.settings.language,
                        )),
                        ..Default::default()
                    }))
                }))
                .value(state.map(|s| s.server_apps.processes.filter.clone()))
                .on(value_changed, move |event| {
                    if let Event::ValueChanged { value, .. } = event {
                        state.revise(|s| {
                            s.server_apps.processes.filter = value;
                            update_filter(s);
                        });
                    }
                }),
            row().class("monitor-process-actions").fill((
                btn("Port details", move || {
                    state.revise(|s| show_port_details(s, true));
                    enter(&details);
                }),
                text_action("Refresh processes", Icon::Refresh)
                    .enabled(state.map(ready))
                    .on_press(move || refresh(&ui)),
            )),
        )),
        when(
            state.map(|s| {
                !status(s).is_empty()
                    || !s.server_apps.processes.notice.is_empty()
                    || !resource_ports_ui::process_port_status(s).is_empty()
                    || !s.server_apps.processes.error.is_empty()
            }),
            move || {
                col().class("monitor-process-feedback").fill((
                    text()
                        .class("subtle monitor-process-status")
                        .content(i18n::bind(state.map(|s| status(s).to_owned()))),
                    text()
                        .class("subtle monitor-process-status")
                        .content(i18n::bind(
                            state.map(|s| s.server_apps.processes.notice.clone()),
                        )),
                    text()
                        .class("subtle monitor-process-status")
                        .content(i18n::bind(
                            state.map(|s| resource_ports_ui::process_port_status(s).to_owned()),
                        )),
                    text()
                        .class("error monitor-process-error")
                        .content(i18n::bind(
                            state.map(|s| s.server_apps.processes.error.clone()),
                        )),
                ))
            },
        ),
        each(state.map(|s| {
            let view = &s.server_apps.processes;
            (view.count() > 0)
                .then(|| view.filter.clone())
                .into_iter()
                .collect::<Vec<_>>()
        }))
        .key(Clone::clone)
        .children(move |_| {
            col().class("monitor-process-table").fill((
                row()
                    .class("monitor-process-row monitor-process-header")
                    .fill((
                        text().content("PID"),
                        text().content(i18n::bind("Program")),
                        text().content("UID"),
                        text().content("CPU"),
                        text().content(i18n::bind("Memory")),
                        text()
                            .class("monitor-process-port-heading")
                            .content(i18n::bind("Listening ports")),
                        text()
                            .class("monitor-process-action-heading")
                            .content(i18n::bind("Process actions")),
                    )),
                process_list(rows.clone()),
            ))
        }),
        when(
            state.map(|s| {
                s.server_apps.processes.snapshot.is_some() && s.server_apps.processes.count() == 0
            }),
            || {
                text()
                    .class("subtle")
                    .content(i18n::bind("No matching processes"))
            },
        ),
    ))
}

fn process_list(ui: Ui) -> impl Widget {
    use glory::style::{Length, Style};
    let state = ui.state;

    glory::ui::widget(move |scope| {
        let offset = scope.cage(0.0_f64);
        let height = scope.cage(600.0_f64);
        let row_height = scope.cage(35.0_f64);
        let window = scope
            .bond(move || {
                const MARGIN: usize = 8;
                let count = state.with(|s| s.server_apps.processes.count());
                let step = row_height.get();
                let visible = (height.get() / step).ceil() as usize + 1;
                let first = ((offset.get() / step) as usize).min(count.saturating_sub(visible));
                (
                    first.saturating_sub(MARGIN)..(first + visible + MARGIN).min(count),
                    count,
                    step,
                )
            })
            .with_partial_eq();
        let spacer = |below: bool| {
            view().class("monitor-process-spacer").style(
                scope
                    .bond(move || {
                        window.with(|(rows, count, step)| {
                            let n = if below { count - rows.end } else { rows.start };
                            Style::new().height(Length::Px(n as f64 * step))
                        })
                    })
                    .with_partial_eq(),
            )
        };
        col()
            .class("monitor-process-viewport")
            .role(glory::render::Role::List)
            .name(i18n::bind("Processes"))
            .focus(FocusMode::TabStop)
            .on(scroll, move |event| {
                if let Event::Scroll { y, .. } = event {
                    offset.revise(|value| *value = y.max(0.0));
                }
            })
            .on(resize, move |event| {
                if let Event::Resize { viewport, .. } = event {
                    height.revise(|value| *value = viewport.height);
                    row_height
                        .revise(|value| *value = if viewport.width <= 510.0 { 66.0 } else { 35.0 });
                }
            })
            .fill((
                spacer(false),
                each(
                    scope.bond(move || window.with(|(rows, ..)| rows.clone().collect::<Vec<_>>())),
                )
                .key(|index| *index)
                .children({
                    let ui = ui.clone();
                    move |item| {
                        process_row(ui.clone(), item.value.get())
                            .style(row_height.map(|step| Style::new().height(Length::Px(*step))))
                    }
                }),
                spacer(true),
            ))
            .build(scope)
    })
}

fn process_row(ui: Ui, index: usize) -> glory::ui::View {
    let state = ui.state;
    let cell = move |format: fn(&State, &Process) -> String| {
        state
            .map(move |s| {
                s.server_apps
                    .processes
                    .process(index)
                    .map(|p| format(s, p))
                    .unwrap_or_default()
            })
            .with_partial_eq()
    };
    row()
        .class("monitor-process-row")
        .role(glory::render::Role::ListItem)
        .fill((
            text()
                .selectable(true)
                .content(cell(|_, p| p.pid.to_string())),
            text().selectable(true).content(cell(|_, p| {
                if p.program.is_empty() {
                    "—".into()
                } else {
                    p.program.clone()
                }
            })),
            text().content(cell(|_, p| {
                p.uid.map_or_else(|| "—".into(), |uid| uid.to_string())
            })),
            text().content(cell(|_, p| {
                p.cpu_percent
                    .map_or_else(|| "—".into(), |cpu| format!("{cpu:.1}%"))
            })),
            text().content(cell(|_, p| size(p.resident_bytes))),
            text()
                .class("monitor-process-ports")
                .selectable(true)
                .content(cell(|s, p| {
                    resource_ports_ui::process_ports(s, p).to_owned()
                })),
            icon_action("Process details", Icon::Info)
                .class("monitor-process-details")
                .enabled(state.map(|s| {
                    s.connected
                        && !s.system_task_running
                        && s.dialog.is_none()
                        && monitor_ui::has_linux_details(s)
                        && process_details_ui::idle_for_new(s)
                }))
                .on_press(move || {
                    let process = ui.state.with(|s| {
                        s.server_apps
                            .processes
                            .process(index)
                            .map(|p| (p.pid, p.program.clone()))
                    });
                    if let Some((pid, program)) = process {
                        process_details_ui::show(&ui, pid, program);
                    }
                }),
        ))
}
