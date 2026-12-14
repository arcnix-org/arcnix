use arcnix_core::automation::tasks;
use arcnix_core::connection::host;
use arcnix_core::software::system_update::{self, Operation, Snapshot};

use crate::desktop_customization_ui::settings_row;
use crate::i18n::desktop as i18n;
use crate::server_apps_worker::{Action as AppAction, Reply};
use crate::*;

#[derive(Clone, Default)]
pub(crate) struct Runtime {
    pub pending: Option<u64>,
    snapshot: Option<Snapshot>,
    pub(crate) error: String,
}

pub(crate) fn visible(s: &State) -> bool {
    s.local_desktop.is_none()
        && s.metrics
            .remote_platform
            .is_none_or(|os| os == host::HostOs::Linux)
}

fn snapshot(s: &State) -> Option<&Snapshot> {
    s.server_apps.system_update.snapshot.as_ref()
}

pub(crate) fn refresh(ui: &Ui) {
    if ui
        .state
        .with(|s| s.connected && visible(s) && s.server_apps.system_update.pending.is_none())
    {
        let serial = ui.send(Action::ServerApps(AppAction::SystemUpdate));
        ui.state.revise(|s| {
            s.server_apps.system_update = Runtime {
                pending: Some(serial),
                ..Default::default()
            }
        });
    }
}

pub(crate) fn apply(
    session: &mut SessionMut<'_>,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> Option<std::result::Result<Reply, String>> {
    if session.server_apps.system_update.pending != Some(serial) {
        return match result {
            Ok(Reply::SystemUpdate(_)) => None,
            other => Some(other),
        };
    }
    let state = &mut session.server_apps.system_update;
    state.pending = None;
    match result {
        Ok(Reply::SystemUpdate(info)) => state.snapshot = Some(info),
        Err(err) => state.error = err,
        _ => state.error = "Unexpected software update response".into(),
    }
    None
}

pub(crate) fn needs_sudo(s: &State) -> bool {
    snapshot(s).is_some_and(|info| !info.environment.is_root && info.environment.sudo_available)
}

fn ready(s: &State) -> bool {
    s.connected
        && visible(s)
        && !s.system_task_running
        && !scripts_ui::busy(s)
        && snapshot(s).is_some_and(|info| {
            info.provider.is_some()
                && info.hosted
                && (info.environment.is_root || info.environment.sudo_available)
        })
}

fn action(ui: &Ui, operation: Operation) -> impl Widget + use<> {
    let ui = ui.clone();
    let state = ui.state;
    i18n::btn(operation.label(), move || {
        let request = state.with(|s| {
            if !ready(s) {
                return None;
            }
            Some((
                s.selected.clone()?,
                system_update::template(snapshot(s)?, operation),
            ))
        });
        if let Some((target, result)) = request {
            match result {
                Ok(template) => {
                    ui.open_script(template, Some(target), Dialog::SystemUpdate(operation))
                }
                Err(error) => ui.error(error.to_string()),
            }
        }
    })
    .enabled(state.map(ready))
}

fn recent(s: &State) -> Option<(&tasks::Task, &tasks::Target)> {
    let selected = s.selected.as_ref()?;
    s.scripts
        .tasks
        .iter()
        .filter(|t| t.script_id == system_update::SCRIPT_ID)
        .find_map(|t| Some((t, t.targets.iter().find(|target| &target.id == selected)?)))
}

pub(crate) fn completed(ui: &Ui, id: &str) {
    if ui
        .state
        .with(|s| recent(s).is_some_and(|(t, _)| t.id == id))
    {
        refresh(ui);
    }
}

fn update_section(
    title: &'static str,
    actions: impl glory::ui::IntoChildren,
    rows: impl glory::ui::IntoChildren,
) -> impl Widget {
    col().class("desktop-settings-group").fill((
        settings::section_heading(title, true, actions),
        col()
            .class("desktop-settings-card software-update-card")
            .fill(rows),
    ))
}

fn summary(s: &State) -> String {
    let label = match snapshot(s) {
        None if s.server_apps.system_update.pending.is_some() => "Detecting system…",
        None => "",
        Some(info) if info.provider.is_none() => {
            "Package updates are unavailable for this distribution."
        }
        Some(info) if !info.hosted => {
            "Server-owned jobs require a running systemd manager and systemd-run"
        }
        Some(info) if !info.environment.is_root && !info.environment.sudo_available => {
            "To change system software, connect with an account that can use sudo or log in as root."
        }
        Some(_) => "Refresh repository metadata and upgrade installed system packages.",
    };
    label.to_owned()
}

pub(crate) fn page(ui: Ui) -> impl Widget {
    let state = ui.state;
    let reload = ui.clone();
    let mirrors = ui.clone();
    let details = ui.clone();
    col().class("desktop-settings-pane").fill((
        update_section(
            "Software Update",
            sapid::button()
                .class("icon-button settings-restore")
                .name(i18n::bind("Refresh"))
                .fill(icons::glyph(Icon::Refresh))
                .on_press(move || refresh(&reload))
                .enabled(state.map(|s| s.server_apps.system_update.pending.is_none())),
            (
                when(
                    state.map(|s| {
                        snapshot(s).is_some() || s.server_apps.system_update.pending.is_some()
                    }),
                    move || {
                        col().class("software-update-summary").fill((
                            when(state.map(|s| snapshot(s).is_some()), move || {
                                text().content(state.map(|s| {
                                    snapshot(s).map_or_else(String::new, |info| {
                                        format!(
                                            "{} · {}",
                                            info.environment.distribution,
                                            info.environment.manager.label()
                                        )
                                    })
                                }))
                            }),
                            text()
                                .class("subtle")
                                .content(i18n::bind(state.map(summary))),
                        ))
                    },
                ),
                when(
                    state.map(|s| snapshot(s).is_some_and(|i| i.provider.is_some())),
                    move || col().fill(action(&ui, Operation::Upgrade)),
                ),
                settings::feedback(
                    &details,
                    |s| s.server_apps.system_update.error.clone(),
                    "error",
                ),
            ),
        ),
        when(
            state.map(|s| snapshot(s).is_some_and(|i| i.provider.is_some_and(|p| p.apt()))),
            move || {
                let mirrors = mirrors.clone();
                update_section(
                    "Package mirror",
                    (),
                    when(
                        state.map(|s| snapshot(s).is_some_and(|i| !i.archives.is_empty())),
                        move || {
                            fragment((
                                settings_row(
                                    "Current archive",
                                    text().selectable(true).content(state.map(|s| {
                                        snapshot(s)
                                            .map_or_else(String::new, |i| i.archives.join("\n"))
                                    })),
                                ),
                                row().class("choice-list").fill((
                                    action(&mirrors, Operation::Official),
                                    action(&mirrors, Operation::Tsinghua),
                                )),
                            ))
                        },
                    )
                    .otherwise(move || {
                        text().class("subtle").content(i18n::bind(
                            state.map(|s| snapshot(s).map_or("", |i| i.archive_notice).to_owned()),
                        ))
                    }),
                )
            },
        ),
        when(state.map(|s| recent(s).is_some()), move || {
            let details = details.clone();
            update_section(
                "Latest operation",
                (),
                (
                    text().content(state.map(|s| {
                        recent(s).map_or_else(String::new, |(t, target)| {
                            let language = desktop_system_settings::language(s);
                            format!(
                                "{} · {}",
                                crate::i18n::translate_for(&t.name, language),
                                crate::i18n::translate_for(target.status.label(), language)
                            )
                        })
                    })),
                    col().fill(i18n::btn("View progress", move || {
                        if let Some(id) = state.with(|s| recent(s).map(|(t, _)| t.id.clone())) {
                            details.open_dialog(Dialog::DesktopTask(id));
                        }
                    })),
                ),
            )
        }),
    ))
}

pub(crate) fn dialog(ui: Ui) -> impl Widget {
    let state = ui.state;
    each(state.map(|s| match s.dialog {
        Some(Dialog::SystemUpdate(operation)) => vec![operation],
        _ => vec![],
    })).key(|op| *op as u8).children(move |item| {
        let op = item.value.get();
        let submit = ui.clone();
        let cancel = ui.clone();
        modal(ui.clone(), op.label(), col().class("form-stack").fill((
            text().content(i18n::bind(if op == Operation::Upgrade {
                "Installed packages and their dependencies may change. Services may restart during the update."
            } else {
                "Verify the selected mirror and save the main archive URL on this server."
            })),
            software_install_ui::access_options(state, false),
        )), (
            i18n::btn("Cancel", move || cancel.close_dialog()),
            i18n::btn("Run operation", move || submit.prepare_script(scripts_ui::Submission::ApplySoftware))
                .class("button primary").enabled(state.map(ready)),
        ))
    })
}
