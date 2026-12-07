//! Application navigation is independent of the active SSH workspace.
use crate::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Page {
    #[default]
    Servers,
    Scripts,
    Tasks,
    Backups,
    Notifications,
    Settings,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SettingsSection {
    #[default]
    General,
    Connection,
    Files,
    Transfers,
    Monitoring,
    Assistant,
    Logging,
    Updates,
    About,
}

impl SettingsSection {
    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Connection => "Connection",
            Self::Files => "Files",
            Self::Transfers => "Transfers",
            Self::Monitoring => "Monitoring",
            Self::Assistant => "AI assistant",
            Self::Logging => "Logging",
            Self::Updates => "Updates",
            Self::About => "About",
        }
    }
}

impl Ui {
    pub(crate) fn navigate(&self, page: Page) {
        self.navigate_from(page, "action");
    }

    fn navigate_from(&self, page: Page, source: &'static str) {
        self.state.revise(|s| {
            change_page(s, page, source);
            s.host_menu = None;
            s.group_menu = None;
            s.file_menu = None;
            if page == Page::Notifications {
                s.unread_notifications = 0;
            }
        });
        if page == Page::Servers {
            self.observability_enter();
            self.terminal_enter();
        }
        if page == Page::Settings
            && self
                .state
                .with(|s| s.settings_section == SettingsSection::Assistant)
        {
            self.check_ai_key();
        }
    }
}

/// Keep leaving-page cleanup consistent for rail and application actions.
pub(crate) fn change_page(s: &mut State, page: Page, _source: &'static str) {
    if page != Page::Servers {
        s.suspend_transfer_progress();
        s.workbench.fullscreen = false;
    }
    if s.navigation != page {
        s.terminal.menu = None;
    }
    if s.navigation == Page::Servers && page != Page::Servers {
        observability::metrics_leave(s);
    }
    #[cfg(debug_assertions)]
    let backup_access_before = backups_ui::access_retained(s);
    if page != Page::Scripts {
        crate::script_exchange_ui::forget(s);
    }
    if page != Page::Settings {
        configuration_backup_ui::forget(s);
    }
    if page != Page::Backups {
        backups_ui::forget(s);
    }
    if page != Page::Tasks {
        crate::task_refresh_ui::dismiss(s);
        task_records_ui::forget(s);
        record_maintenance_ui::forget(s);
        cleanup_records_ui::forget(s);
    }
    #[cfg(debug_assertions)]
    if std::env::var_os("ARCNIX_TEST_TRACE_INPUT").as_deref() == Some(std::ffi::OsStr::new("1")) {
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        eprintln!(
            "ARCNIX_NAVIGATION {}",
            serde_json::json!({
                "sequence": SEQUENCE.fetch_add(1, Ordering::Relaxed),
                "at": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis(),
                "from": format!("{:?}", s.navigation), "to": format!("{page:?}"), "source": _source,
                "backup_access_before": backup_access_before, "backup_access_after": backups_ui::access_retained(s),
            })
        );
    }
    s.navigation = page;
    if page == Page::Servers {
        s.resume_transfer_progress();
    }
}

pub(crate) fn workspace_visible(s: &State) -> bool {
    !s.background
        && s.navigation == Page::Servers
        && s.connected
        && s.workbench.active != server_desktop::Tab::Home
        && s.workspace_page != WorkspacePage::Desktop
        && (s.local_desktop.is_some() || selected_profile(s).is_some())
}

fn rail_button(
    ui: &Ui,
    page: Page,
    label: &'static str,
    icon: Icon,
    class: &'static str,
) -> impl Widget {
    let state = ui.state;
    let ui = ui.clone();
    sapid::button()
        .name(i18n::bind(label))
        .class(state.map(move |s| {
            format!(
                "rail-item {class}{}",
                if s.navigation == page { " active" } else { "" }
            )
        }))
        .fill(icons::glyph(icon))
        .on_press(move || ui.navigate_from(page, "rail"))
}

fn rail(ui: Ui) -> impl Widget {
    col()
        .class("navigation-rail")
        .name(i18n::bind("主导航"))
        .fill((
            col().class("rail-primary").fill((
                row()
                    .class("rail-item rail-logo")
                    .fill(text().class("brand-icon").content("")),
                text().class("rail-divider").content(""),
                rail_button(&ui, Page::Servers, "服务器", Icon::Server, "rail-servers"),
                rail_button(&ui, Page::Scripts, "Scripts", Icon::File, "rail-scripts"),
                rail_button(&ui, Page::Tasks, "Tasks", Icon::List, "rail-tasks"),
                rail_button(
                    &ui,
                    Page::Backups,
                    "Backups",
                    Icon::Download,
                    "rail-backups",
                ),
            )),
            col().class("rail-bottom").fill((
                when(ui.state.map(|s| !s.office_syncs.is_empty()), {
                    let ui = ui.clone();
                    move || office_sync::rail(ui.clone())
                }),
                updates_ui::rail_item(ui.clone()),
                rail_button(
                    &ui,
                    Page::Settings,
                    "Settings",
                    Icon::Settings,
                    "settings-link",
                ),
            )),
        ))
}

fn sidebar_link(
    ui: &Ui,
    label: &'static str,
    icon: Icon,
    action: impl FnMut() + 'static,
) -> sapid::Button {
    let _ = ui;
    text_action(label, icon)
        .class("button with-icon context-link")
        .on_press(action)
}

fn context_sidebar(ui: Ui) -> impl Widget {
    let state = ui.state;
    col().class("context-sidebar").fill((
        text()
            .class("context-title")
            .content(i18n::bind(state.map(|s| {
                match s.navigation {
                    Page::Notifications => "通知",
                    Page::Settings => "Settings",
                    Page::Servers => "服务器",
                    Page::Scripts => "Scripts",
                    Page::Tasks => "Tasks",
                    Page::Backups => "Backups",
                }
                .to_owned()
            }))),
        when(state.map(|s| s.navigation == Page::Notifications), {
            let ui = ui.clone();
            move || {
                col().class("context-links").fill((
                    sidebar_link(&ui, "所有活动", Icon::Bell, || {})
                        .class("button with-icon context-link active"),
                    text()
                        .class("context-hint")
                        .content(i18n::bind("连接、传输和操作记录集中显示在这里。")),
                ))
            }
        }),
        when(state.map(|s| s.navigation == Page::Settings), {
            let ui = ui.clone();
            move || {
                col().class("context-links").fill(
                    each(vec![
                        SettingsSection::General,
                        SettingsSection::Connection,
                        SettingsSection::Files,
                        SettingsSection::Transfers,
                        SettingsSection::Monitoring,
                        SettingsSection::Assistant,
                        SettingsSection::Logging,
                        SettingsSection::Updates,
                        SettingsSection::About,
                    ])
                    .key(|section| *section as u8)
                    .children({
                        let ui = ui.clone();
                        move |item| {
                            let section = item.value.get();
                            let choose = ui.clone();
                            sapid::button()
                                .class(state.map(move |s| {
                                    if s.settings_section == section {
                                        "context-link active"
                                    } else {
                                        "context-link"
                                    }
                                    .to_owned()
                                }))
                                .label(i18n::bind(section.label()))
                                .on_press(move || {
                                    choose.state.revise(|s| s.settings_section = section);
                                    if section == SettingsSection::Assistant {
                                        choose.check_ai_key();
                                    }
                                })
                        }
                    }),
                )
            }
        }),
        col().class("context-footer").fill((
            text()
                .class("context-footer-title")
                .content(i18n::bind("你的服务器工作台")),
            text()
                .class("subtle")
                .content(i18n::bind("通过 SSH 连接，无需远程 Agent。")),
            text()
                .class(state.map(|s| {
                    if s.active_connections() > 0 {
                        "session-indicator online"
                    } else {
                        "session-indicator"
                    }
                    .to_owned()
                }))
                .content(i18n::bind(state.map(|s| match s.active_connections() {
                    0 => "当前没有活动连接".to_owned(),
                    1 => "一个活动连接".to_owned(),
                    count => format!("{count} 个活动连接"),
                }))),
        )),
    ))
}

fn empty_state(
    title: &'static str,
    description: &'static str,
    actions: impl IntoChildren + 'static,
) -> impl Widget {
    col().class("navigation-empty").fill((
        icons::glyph(Icon::Server),
        text().class("empty-title").content(i18n::bind(title)),
        text()
            .class("empty-description")
            .content(i18n::bind(description)),
        row().class("empty-actions").fill(actions),
    ))
}

pub(crate) fn local_desktop_name(target: &local_desktop::Target, language: Language) -> String {
    match target {
        #[cfg(windows)]
        local_desktop::Target::Wsl(name) => format!("WSL · {name}"),
        local_desktop::Target::Native | local_desktop::Target::ReadOnlyHost => {
            let name = if cfg!(windows) {
                "Local Windows"
            } else if cfg!(target_os = "macos") {
                "本机 Mac"
            } else {
                "本机 Linux"
            };
            i18n::translate_for(name, language)
        }
    }
}

pub(crate) fn local_desktop_mode(target: &local_desktop::Target) -> &'static str {
    if target.read_only() {
        "Read-only mode"
    } else {
        "Read-write mode"
    }
}

pub(crate) fn local_desktop_entry(ui: Ui) -> impl Widget {
    text_action("体验本机桌面", Icon::Grid)
        .class("button with-icon local-desktop-entry")
        .enabled(ui.state.map(|s| !s.system_task_running))
        .on_press(move || ui.open_dialog(Dialog::LocalDemo))
}

/// List this computer's shells, then ask which one to open.
pub(crate) fn open_local_terminal_dialog(ui: &Ui) {
    let shells = if terminals::check_local_terminal(&local_desktop::Target::Native).is_ok() {
        arcnix_core::local_shells::discover()
    } else {
        Vec::new()
    };
    ui.state.revise(|s| s.local_shells = shells);
    ui.open_dialog(Dialog::LocalTerminal);
}

fn server_landing(ui: Ui) -> impl Widget {
    let state = ui.state;
    col().class("server-landing page-scroll").fill((
        when(state.map(|s| s.selected.is_none()), {
            let ui = ui.clone();
            move || {
                empty_state(
                    "选择一台服务器",
                    "选择服务器，或在本机体验 Arcnix 桌面。",
                    text_action("新建服务器", Icon::Plus)
                        .class("button with-icon primary")
                        .on_press({
                            let ui = ui.clone();
                            move || servers::new_server(&ui)
                        }),
                )
            }
        }),
        when(state.map(|s| s.local_desktop.is_some()), {
            let ui = ui.clone();
            move || server_desktop::entry(ui.clone(), server_desktop::Tab::Desktop)
        }),
        when(
            state.map(|s| s.selected.is_some() && s.local_desktop.is_none()),
            {
                let ui = ui.clone();
                move || {
                    let edit = ui.clone();
                    col().class("server-overview").fill((
                        text()
                            .class("overview-server-icon action-glyph glyph-server")
                            .content(""),
                        icon_action("编辑服务器", Icon::Settings)
                            .class("icon-button overview-edit")
                            .on_press(move || {
                                if let Some(id) = state.with(|s| s.selected.clone()) {
                                    servers::edit_server(&edit, &id);
                                }
                            }),
                        text().class("home-title").content(state.map(|s| {
                            s.config
                                .servers
                                .iter()
                                .find(|p| Some(&p.id) == s.selected.as_ref())
                                .map(|p| p.name.clone())
                                .unwrap_or_default()
                        })),
                        text()
                            .class("home-description")
                            .content(i18n::bind(state.map(|s| {
                                if s.connecting {
                                    "正在建立安全连接…"
                                } else {
                                    "选择服务器桌面，或打开独立的文件传输与端口映射工作区。"
                                }
                                .to_owned()
                            }))),
                        row().class("server-facts").fill((
                            detail("主机", &ui, |p| p.host.clone()),
                            detail("端口", &ui, |p| p.port.to_string()),
                            detail("用户", &ui, |p| p.username.clone()),
                            detail("认证方式", &ui, |p| {
                                i18n::translate(if p.auth == AuthMethod::Password {
                                    "密码"
                                } else {
                                    "私钥"
                                })
                            }),
                        )),
                        row().class("workspace-entries").fill((
                            server_desktop::entry(ui.clone(), server_desktop::Tab::Desktop),
                            server_desktop::entry(ui.clone(), server_desktop::Tab::TransferFiles),
                            server_desktop::entry(ui.clone(), server_desktop::Tab::PortForwarding),
                        )),
                        text()
                            .class("overview-footnote subtle")
                            .content(i18n::bind("密码与私钥口令仅用于本次连接，不会保存到配置。")),
                    ))
                }
            },
        ),
    ))
}

fn detail(label: &'static str, ui: &Ui, value: fn(&ServerProfile) -> String) -> impl Widget {
    col().class("server-fact").fill((
        text().class("subtle").content(i18n::bind(label)),
        text()
            .class("server-fact-value")
            .content(ui.state.map(move |s| {
                s.config
                    .servers
                    .iter()
                    .find(|p| Some(&p.id) == s.selected.as_ref())
                    .map(value)
                    .unwrap_or_default()
            })),
    ))
}

fn notifications(ui: Ui) -> impl Widget {
    let state = ui.state;
    col().class("notifications-page page-scroll").fill((
        row().class("activity-heading").fill((
            text().class("page-title").content(i18n::bind("通知与活动")),
            preferences_ui::open_local_log_button(&ui),
        )),
        text().class("subtle").content(i18n::bind(
            "本次会话中的连接、传输与操作记录，最新记录显示在前。",
        )),
        preferences_ui::open_log_feedback(&ui),
        office_sync::listing(state),
        col().class("notification-feed").fill(
            each(state.map(|s| {
                s.logs
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .enumerate()
                    .map(|(index, line)| (index, line.to_owned()))
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .take(100)
                    .collect::<Vec<_>>()
            }))
            .key(|(index, line)| (*index, line.clone()))
            .children(|item| {
                row().class("notification-entry").fill((
                    icons::glyph(Icon::Bell),
                    text()
                        .class("notification-message")
                        .selectable(true)
                        .content(item.value.map(|(_, line)| line.clone())),
                ))
            }),
        ),
        text().class("subtle").content(i18n::bind(
            "显示最近 100 条记录。活动记录仅保留在本次会话。",
        )),
    ))
}

fn global_sidebar(ui: Ui) -> impl Widget {
    let state = ui.state;
    when(
        state.map(|s| matches!(s.navigation, Page::Scripts | Page::Tasks)),
        {
            let ui = ui.clone();
            move || scripts_ui::sidebar(ui.clone())
        },
    )
    .otherwise({
        let ui = ui.clone();
        move || {
            when(state.map(|s| s.navigation == Page::Backups), {
                let ui = ui.clone();
                move || backups_ui::sidebar(ui.clone())
            })
            .otherwise({
                let ui = ui.clone();
                move || context_sidebar(ui.clone())
            })
        }
    })
}

pub(crate) fn shell(ui: Ui) -> impl Widget {
    let state = ui.state;
    let workspace_semantics = state.map(|s| {
        Some(Box::new(Semantics {
            inert: matches!(s.dialog, Some(Dialog::TransferProgress(_))),
            ..Default::default()
        }))
    });
    let content = col()
        .class("workspace-content")
        .semantics(workspace_semantics);
    let workbench = state
        .map(|s| s.navigation == Page::Servers && s.selected.is_some() && !s.local_wsl_selected());
    let view_log = ui.clone();
    let dismiss = ui.clone();
    let transfer_progress = workspace::transfer_progress_dialog(ui.clone());
    row()
        .class(state.map(|s| {
            if server_desktop::fullscreen(s) {
                "navigation-shell desktop-fullscreen"
            } else if s.navigation == Page::Settings {
                "navigation-shell settings-surface"
            } else {
                "navigation-shell"
            }
            .to_owned()
        }))
        .fill((
            rail(ui.clone()),
            when(state.map(|s| s.navigation == Page::Servers), {
                let ui = ui.clone();
                move || {
                    fragment((
                        servers::sidebar(ui.clone()),
                        splitter::server_sidebar_divider(ui.clone()),
                    ))
                }
            })
            .otherwise({
                let ui = ui.clone();
                move || global_sidebar(ui.clone())
            }),
            col().class("main-panel").fill((
                row()
                    .semantics(workspace_semantics)
                    .class_fn(move || {
                        if workbench.get() {
                            "page-header workspace-header"
                        } else {
                            "page-header"
                        }
                        .to_owned()
                    })
                    .fill((
                        text().class("page-header-title").content(state.map(
                            |s| match s.navigation {
                                Page::Servers if s.selected.is_some() => {
                                    server_desktop::selected_name(s)
                                }
                                Page::Servers => i18n::translate("服务器"),
                                Page::Scripts => i18n::translate("Scripts"),
                                Page::Tasks => i18n::translate("Tasks"),
                                Page::Backups => i18n::translate("Backups"),
                                Page::Notifications => i18n::translate("所有活动"),
                                Page::Settings => i18n::translate(s.settings_section.label()),
                            },
                        )),
                        when(workbench, {
                            let ui = ui.clone();
                            move || server_desktop::tabs(ui.clone())
                        }),
                        when(
                            state.map(|s| server_desktop::visible(s) && s.local_desktop.is_none()),
                            {
                                let ui = ui.clone();
                                move || workspace::transfer_progress_buttons(ui.clone())
                            },
                        ),
                        when(workbench, {
                            let ui = ui.clone();
                            move || connection_controls(ui.clone())
                        }),
                        when(
                            state.map(|s| !matches!(s.navigation, Page::Servers | Page::Settings)),
                            || text().class("header-product").content("Arcnix"),
                        ),
                    )),
                content.fill((
                    when(
                        state.map(|s| {
                            s.config.settings.debug_mode && s.settings.config_diagnostic.is_some()
                        }),
                        move || {
                            row().class("notice config-diagnostic").fill((
                                text()
                                    .class("notice-text")
                                    .content(i18n::bind(state.map(|s| {
                                        s.settings.config_diagnostic.clone().unwrap_or_default()
                                    }))),
                                close_action("忽略提示").on_press(move || {
                                    state.revise(|s| s.settings.config_diagnostic = None)
                                }),
                            ))
                        },
                    ),
                    when(state.map(|s| s.settings.crash_report.is_some()), {
                        let ui = ui.clone();
                        move || crash_notice(ui.clone())
                    }),
                    row()
                        .class(state.map(|s| {
                            if s.notice.is_empty() {
                                "hidden"
                            } else {
                                "notice"
                            }
                            .to_owned()
                        }))
                        .fill((
                            text()
                                .class("notice-text")
                                .content(i18n::bind(state.map(|s| s.notice.clone()))),
                            when(
                                state.map(|s| s.navigation != Page::Notifications),
                                move || {
                                    let view_log = view_log.clone();
                                    btn("查看操作日志", move || {
                                        view_log.navigate(Page::Notifications)
                                    })
                                },
                            ),
                            close_action("忽略提示")
                                .on_press(move || dismiss.state.revise(|s| s.notice.clear())),
                        )),
                    when(state.map(|s| s.navigation == Page::Scripts), {
                        let ui = ui.clone();
                        move || scripts_ui::page(ui.clone())
                    }),
                    when(state.map(|s| s.navigation == Page::Tasks), {
                        let ui = ui.clone();
                        move || scripts_ui::tasks_page(ui.clone())
                    }),
                    when(state.map(|s| s.navigation == Page::Backups), {
                        let ui = ui.clone();
                        move || backups_ui::page(ui.clone())
                    }),
                    when(state.map(|s| s.navigation == Page::Settings), {
                        let ui = ui.clone();
                        move || settings::page(ui.clone())
                    }),
                    when(state.map(|s| s.navigation == Page::Notifications), {
                        let ui = ui.clone();
                        move || notifications(ui.clone())
                    }),
                    #[cfg(windows)]
                    when(
                        state.map(|s| s.navigation == Page::Servers && s.local_wsl_selected()),
                        {
                            let ui = ui.clone();
                            move || wsl_workspace::page(ui.clone())
                        },
                    ),
                    when(
                        state.map(|s| {
                            s.navigation == Page::Servers
                                && !s.local_wsl_selected()
                                && (s.selected.is_none()
                                    || s.workbench.active == server_desktop::Tab::Home)
                        }),
                        {
                            let ui = ui.clone();
                            move || server_landing(ui.clone())
                        },
                    ),
                    fragment((
                        files_transfer::bridge(ui.clone()),
                        when(
                            state.map(|s| {
                                s.navigation == Page::Servers
                                    && !s.local_wsl_selected()
                                    && s.workbench.active != server_desktop::Tab::Home
                                    && !s.connected
                            }),
                            {
                                let ui = ui.clone();
                                move || server_desktop::reconnect(ui.clone())
                            },
                        ),
                        when(
                            state.map(|s| {
                                workspace_visible(s)
                                    && s.workbench.active == server_desktop::Tab::TransferFiles
                            }),
                            {
                                let ui = ui.clone();
                                move || {
                                    col().class("files-module").fill((
                                        workspace::transfer_files(ui.clone()),
                                        workspace::activity(ui.clone()),
                                    ))
                                }
                            },
                        ),
                        when(
                            state.map(|s| {
                                workspace_visible(s)
                                    && s.workbench.active == server_desktop::Tab::PortForwarding
                            }),
                            {
                                let ui = ui.clone();
                                move || port_forwarding_ui::page(ui.clone())
                            },
                        ),
                        when(state.map(|s| !s.local_wsl_selected()), move || {
                            server_desktop::desktop(ui.clone())
                        }),
                    )),
                )),
                transfer_progress,
            )),
        ))
}

/// Offers the crash reports from earlier runs until the user opens the
/// report or dismisses the notice; either marks them as seen and hides it.
/// A report that fails to open stays offered, and one that is gone gives way
/// to the newest that remains.
fn crash_notice(ui: Ui) -> impl Widget {
    let state = ui.state;
    let acknowledge = {
        let ui = ui.clone();
        move || {
            let Some(pending) = state.with(|s| s.settings.crash_report.clone()) else {
                return;
            };
            let failure = crash_reports::acknowledge(ui.store.path(), &pending)
                .err()
                .map(|e| format!("无法记录已查看的错误报告，下次启动时会再次提示：{e:#}"));
            state.revise(|s| {
                s.settings.crash_report = None;
                s.settings.crash_report_error.clear();
                if let Some(failure) = &failure {
                    s.notice = failure.clone();
                }
            });
            if let Some(failure) = failure {
                ui.log(failure);
            }
        }
    };
    let dismiss = acknowledge.clone();
    let refresh = ui.clone();
    row().class("notice crash-report").fill((
        col().class("notice-text").fill((
            text().content(i18n::bind(
                "Arcnix 上次运行时发生内部错误，错误报告已保存在本机。报告可能包含服务器地址和文件路径，分享前请先查看。",
            )),
            when(state.map(|s| !s.settings.crash_report_error.is_empty()), move || {
                text()
                    .class("crash-report-error")
                    .content(i18n::bind(state.map(|s| s.settings.crash_report_error.clone())))
            }),
        )),
        btn("打开错误报告", move || {
            let Some(pending) = state.with(|s| s.settings.crash_report.clone()) else {
                return;
            };
            // Checked again: the folder could have been replaced by a link.
            let opened = crash_reports::openable(&pending)
                .map_err(anyhow::Error::from)
                .and_then(|openable| {
                    if openable {
                        client_logs::open_existing(&pending.path)
                    } else {
                        Ok(false)
                    }
                });
            match opened {
                Ok(true) => acknowledge(),
                Ok(false) => {
                    // Offer the newest report still there, if any; the
                    // missing one was neither opened nor dismissed.
                    let next = crash_reports::pending(refresh.store.path());
                    state.revise(|s| {
                        if next.is_some() {
                            s.settings.crash_report_error = "错误报告已不存在，已改为提示最新的其他报告。".into();
                        } else {
                            s.settings.crash_report_error.clear();
                            s.notice = "错误报告已不存在。".into();
                        }
                        s.settings.crash_report = next;
                    });
                }
                Err(e) => state.revise(|s| {
                    s.settings.crash_report_error = format!("无法打开错误报告：{e:#}");
                }),
            }
        }),
        close_action("忽略提示").on_press(dismiss),
    ))
}
