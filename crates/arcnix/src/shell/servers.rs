use arcnix_core::connection::ssh_config;

use crate::*;

pub(crate) fn new_server(ui: &Ui) {
    ui.navigate(navigation::Page::Servers);
    ui.state.revise(|s| {
        s.editor = ServerProfile::default();
        s.server_editor_original = None;
        s.server_tags.clear();
        s.editor.group_id = s.group.clone().filter(|id| !id.is_empty());
        s.port = "22".into();
    });
    ui.open_dialog(Dialog::Server);
}

fn new_group(ui: &Ui) {
    ui.state.revise(|s| s.group_name.clear());
    ui.open_dialog(Dialog::Group { id: None });
}

pub(crate) fn edit_server(ui: &Ui, id: &str) {
    let profile = ui
        .state
        .with(|s| s.config.available_servers().find(|p| p.id == id).cloned());
    if let Some(profile) = profile {
        ui.state.revise(|s| {
            s.port = profile.port.to_string();
            s.server_editor_original = Some(profile.clone());
            s.server_tags = profile.tags.join(", ");
            s.editor = profile;
        });
        ui.open_dialog(Dialog::Server);
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TreeDrop {
    action: TreeAction,
    #[serde(rename = "sequence")]
    _sequence: u64,
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum TreeAction {
    Reorder {
        group: String,
        target: String,
        after: bool,
    },
    MoveServer {
        server: String,
        target: Option<String>,
    },
}

fn apply_tree_drop(ui: &Ui, value: &str) {
    if value.len() > 2048 {
        return;
    }
    let Ok(gesture) = serde_json::from_str::<TreeDrop>(value) else {
        return;
    };
    if ui.state.with(|s| tree_filtered(s) || shell_blocked(s)) {
        return;
    }
    let result = ui.state.with(|s| -> anyhow::Result<Option<AppConfig>> {
        let mut config = s.config.clone();
        let changed = match &gesture.action {
            TreeAction::Reorder {
                group,
                target,
                after,
            } => config.move_group(group, target, *after)?,
            TreeAction::MoveServer { server, target } => {
                if target
                    .as_ref()
                    .is_some_and(|id| !config.groups.iter().any(|g| &g.id == id))
                {
                    return Ok(None);
                }
                let Some(profile) = config
                    .servers
                    .iter_mut()
                    .find(|p| &p.id == server && p.available_on_this_platform())
                else {
                    return Ok(None);
                };
                if &profile.group_id == target {
                    return Ok(None);
                }
                profile.group_id = target.clone();
                true
            }
        };
        if !changed {
            return Ok(None);
        }
        ui.persist_config(&config)?;
        Ok(Some(config))
    });
    match result {
        Ok(Some(config)) => ui.state.revise(|s| {
            s.config = config;
            if let TreeAction::MoveServer { server, target } = gesture.action {
                if let Some(id) = &target {
                    s.collapsed_groups.remove(id);
                }
                if s.selected.as_ref() == Some(&server) {
                    s.group = target;
                }
            }
        }),
        Ok(None) => {}
        Err(error) => match gesture.action {
            TreeAction::Reorder { .. } => ui.error(format!("无法保存分组顺序：{error:#}")),
            TreeAction::MoveServer { .. } => ui.error(format!("无法移动服务器：{error:#}")),
        },
    }
}

fn tree_filtered(s: &State) -> bool {
    s.connected_servers_only || !s.search.trim().is_empty()
}

fn expanded(s: &State, id: &str) -> bool {
    tree_filtered(s) || !s.collapsed_groups.contains(id)
}

fn matching_servers<'a>(
    s: &'a State,
    group: Option<&'a str>,
) -> impl Iterator<Item = &'a ServerProfile> {
    let query = s.search.trim();
    let group_name = group
        .and_then(|id| s.config.groups.iter().find(|g| g.id == id))
        .map(|g| g.name.as_str())
        .unwrap_or_default();
    s.config.available_servers().filter(move |p| {
        p.group_id.as_deref() == group
            && (!s.connected_servers_only || s.server_connection(&p.id).0)
            && (query.is_empty()
                || arcnix_core::config::server_labels::matches(p, group_name, query))
    })
}

// Profile changes and deletion must pass the same guard as disconnect
// before committing a configuration that would invalidate a live session.
fn busy_servers(s: &State) -> impl Iterator<Item = &str> {
    s.selected
        .as_deref()
        .filter(|_| s.system_task_running)
        .into_iter()
        .chain(
            s.parked
                .values()
                .filter(|session| session.system_task_running)
                .filter_map(|session| session.selected.as_deref()),
        )
}

fn busy_group(s: &State, group: &str) -> bool {
    busy_servers(s).any(|id| {
        s.config
            .servers
            .iter()
            .any(|p| p.id == id && p.group_id.as_deref() == Some(group))
    })
}

fn group_menu(ui: Ui, id: String) -> impl Widget {
    let state = ui.state;
    let add = ui.clone();
    let rename = ui.clone();
    let remove = ui.clone();
    let destroy = ui.clone();
    let toggle = ui.clone();
    let add_id = id.clone();
    let rename_id = id.clone();
    let delete_id = id.clone();
    let destroy_id = id.clone();
    let toggle_id = id.clone();
    let guarded_id = id.clone();
    col().class("context-popover group-context-menu").fill((
        btn("新建服务器", move || {
            add.state.revise(|s| s.group = Some(add_id.clone()));
            new_server(&add);
        })
        .class("menu-item"),
        sapid::button()
            .class("menu-item")
            .label(i18n::bind(state.map(move |s| {
                if expanded(s, &id) {
                    "折叠分组"
                } else {
                    "展开分组"
                }
                .to_owned()
            })))
            .enabled(state.map(|s| !tree_filtered(s)))
            .on_press(move || {
                toggle.state.revise(|s| {
                    if !s.collapsed_groups.remove(&toggle_id) {
                        s.collapsed_groups.insert(toggle_id.clone());
                    }
                    s.group_menu = None;
                })
            }),
        btn("重命名分组", move || {
            if let Some(name) = state.with(|s| {
                s.config
                    .groups
                    .iter()
                    .find(|g| g.id == rename_id)
                    .map(|g| g.name.clone())
            }) {
                rename.state.revise(|s| s.group_name = name);
                rename.open_dialog(Dialog::Group {
                    id: Some(rename_id.clone()),
                });
            }
        })
        .class("menu-item"),
        btn("解散分组（保留服务器）", move || {
            remove.open_dialog(Dialog::DissolveGroup(delete_id.clone()))
        })
        .class("menu-item"),
        btn("删除分组及服务器", move || {
            destroy.open_dialog(Dialog::DeleteGroupAndServers(destroy_id.clone()))
        })
        .class("menu-item danger")
        .enabled(state.map({
            let id = guarded_id.clone();
            move |s| !busy_group(s, &id)
        })),
    ))
}

fn root_menu(ui: Ui) -> impl Widget {
    let add = ui.clone();
    let group = ui.clone();
    let import = ui.clone();
    let default_import = ui.clone();
    let terminal = ui.clone();
    let expand = ui.clone();
    let collapse = ui.clone();
    col().class("context-popover tree-root-menu").fill((
        btn("新建服务器", move || {
            add.state.revise(|s| s.group = None);
            new_server(&add);
        })
        .class("menu-item"),
        btn("新建分组", move || new_group(&group)).class("menu-item"),
        btn("导入 SSH 配置", move || {
            import.open_dialog(Dialog::Import)
        })
        .class("menu-item"),
        btn("导入默认 SSH 配置", move || {
            open_default_ssh_import(&default_import)
        })
        .class("menu-item")
        .enabled(ui.writable),
        btn("New local terminal", move || {
            terminal.state.revise(|s| s.group_menu = None);
            navigation::open_local_terminal_dialog(&terminal);
        })
        .class("menu-item")
        .enabled(ui.state.map(|s| !s.system_task_running)),
        btn("展开全部", move || {
            expand.state.revise(|s| {
                s.collapsed_groups.clear();
                s.group_menu = None;
            })
        })
        .class("menu-item"),
        btn("折叠全部", move || {
            collapse.state.revise(|s| {
                s.collapsed_groups = s.config.groups.iter().map(|g| g.id.clone()).collect();
                s.search.clear();
                s.connected_servers_only = false;
                s.group_menu = None;
            })
        })
        .class("menu-item"),
    ))
}

pub(crate) fn sidebar(ui: Ui) -> impl Widget {
    let state = ui.state;
    let add = ui.clone();
    let group = ui.clone();
    let menu = ui.clone();
    let groups = state
        .map(|s| {
            let query = s.search.trim().to_lowercase();
            s.config
                .groups
                .iter()
                .filter(|g| {
                    (!s.connected_servers_only && g.name.to_lowercase().contains(&query))
                        || matching_servers(s, Some(&g.id)).next().is_some()
                })
                .cloned()
                .collect::<Vec<_>>()
        })
        .with_partial_eq();
    let group_counts = state
        .map(|s| {
            let mut counts = HashMap::<String, (usize, usize)>::new();
            for server in s.config.available_servers() {
                if let Some(group) = &server.group_id {
                    let (total, connected) = counts.entry(group.clone()).or_default();
                    *total += 1;
                    *connected += usize::from(s.server_connection(&server.id).0);
                }
            }
            counts
        })
        .with_partial_eq();
    let width = state.map(|s| {
        let style = glory::style::Style::new();
        match s.config.settings.server_sidebar_width {
            Some(width) => style.width(glory::style::Length::Px(f64::from(width))),
            None => style,
        }
    });
    col().class("sidebar server-explorer").style(width).fill((
        row()
            .class(state.map(|s| {
                if s.group_menu.as_deref() == Some("") {
                    "sidebar-heading tree-root-row menu-open"
                } else {
                    "sidebar-heading tree-root-row"
                }
                .to_owned()
            }))
            .fill((
                text().class("sidebar-title").content(i18n::bind("服务器")),
                row().class("tree-actions").fill((
                    icon_action("新建服务器", Icon::Plus)
                        .class("icon-button tree-new-server")
                        .on_press(move || new_server(&add)),
                    icon_action("新建分组", Icon::Folder)
                        .class("icon-button tree-new-group")
                        .on_press(move || new_group(&group)),
                    icon_action("服务器列表操作", Icon::More)
                        .class("icon-button tree-more")
                        .on_press(move || {
                            menu.state.revise(|s| {
                                s.host_menu = None;
                                s.group_menu = if s.group_menu.as_deref() == Some("") {
                                    None
                                } else {
                                    Some(String::new())
                                };
                            })
                        }),
                )),
                when(state.map(|s| s.group_menu.as_deref() == Some("")), {
                    let ui = ui.clone();
                    move || root_menu(ui.clone())
                }),
            )),
        navigation::local_desktop_entry(ui.clone()),
        row().class("server-search").fill((
            input()
                .name(i18n::bind("搜索"))
                .value(state.map(|s| s.search.clone()))
                .on(value_changed, move |event| {
                    if let Event::ValueChanged { value, .. } = event {
                        state.revise(|s| s.search = value);
                    }
                }),
            text()
                .class("action-glyph glyph-search server-search-icon")
                .content(""),
        )),
        sapid::checkbox()
            .class("preference-check tree-connected-filter")
            .label(i18n::bind("只看已连接"))
            .checked(state.map(|s| s.connected_servers_only))
            .on_checked_change(move |checked| state.revise(|s| s.connected_servers_only = checked)),
        input()
            .class("server-tree-input hidden")
            .value("")
            .on(value_changed, {
                let ui = ui.clone();
                move |event| {
                    if let Event::ValueChanged { value, .. } = event {
                        apply_tree_drop(&ui, &value);
                    }
                }
            }),
        col()
            .class(state.map(|s| {
                if !tree_filtered(s) {
                    "server-tree server-list"
                } else {
                    "server-tree server-list reorder-disabled"
                }
                .to_owned()
            }))
            .name(i18n::bind("服务器树"))
            .fill((
                each(groups)
                .key(|g| (g.id.clone(), g.name.clone()))
                .children({
                    let ui = ui.clone();
                    move |item| {
                        let g = item.value;
                        let choose = ui.clone();
                        let menu = ui.clone();
                        col().class("tree-folder").fill((
                            row()
                                .class(state.map(move |s| {
                                    format!(
                                        "group-row tree-folder-row{}{}{}",
                                        if expanded(s, &g.get().id) {
                                            " expanded"
                                        } else {
                                            ""
                                        },
                                        if s.group.as_deref() == Some(&g.get().id) {
                                            " selected"
                                        } else {
                                            ""
                                        },
                                        if s.group_menu.as_deref() == Some(&g.get().id) {
                                            " menu-open"
                                        } else {
                                            ""
                                        }
                                    )
                                }))
                                .fill((
                                    text()
                                        .class("tree-group-id hidden")
                                        .content(g.map(|g| g.id.clone())),
                                    sapid::button()
                                        .class("group-button")
                                        .name(g.map(|g| g.name.clone()))
                                        .fill((
                                            text()
                                                .class(
                                                    "tree-chevron action-glyph glyph-chevron-right",
                                                )
                                                .content(""),
                                            icons::glyph(Icon::Folder),
                                            text()
                                                .class("tree-folder-name")
                                                .content(g.map(|g| g.name.clone())),
                                            text().class("tree-count").content(g.map(move |group| {
                                                group_counts.with(|counts| counts.get(&group.id).map_or(0, |c| c.0)).to_string()
                                            })),
                                        ))
                                        .on_press(move || {
                                            choose.state.revise(|s| {
                                                let id = g.get().id;
                                                s.group = Some(id.clone());
                                                s.host_menu = None;
                                                s.group_menu = None;
                                                if !tree_filtered(s)
                                                    && !s.collapsed_groups.remove(&id)
                                                {
                                                    s.collapsed_groups.insert(id);
                                                }
                                            })
                                        }),
                                    text().class("tree-connection group-connection").content(
                                        i18n::bind(g.map(move |group| group_counts.with(|counts| match counts.get(&group.id) {
                                            Some(&(_, n)) if n > 0 => format!("{n} 台已连接"),
                                            _ => String::new(),
                                        })))
                                    ),
                                    icon_action(format!("{}的分组操作", g.get().name), Icon::More)
                                        .class("icon-button group-more")
                                        .on_press(move || {
                                            menu.state.revise(|s| {
                                                let id = g.get().id;
                                                s.group = Some(id.clone());
                                                s.host_menu = None;
                                                s.group_menu = if s.group_menu.as_ref() == Some(&id)
                                                {
                                                    None
                                                } else {
                                                    Some(id)
                                                };
                                            })
                                        }),
                                    when(
                                        state.map(move |s| {
                                            s.group_menu.as_deref() == Some(&g.get().id)
                                        }),
                                        {
                                            let ui = ui.clone();
                                            move || group_menu(ui.clone(), g.get().id)
                                        },
                                    ),
                                )),
                            when(state.map(move |s| expanded(s, &g.get().id)), {
                                let ui = ui.clone();
                                move || {
                                    let id = g.get().id;
                                    col().class("tree-children").fill((
                                        server_rows(ui.clone(), Some(id.clone())),
                                        when(
                                            state.map(move |s| {
                                                matching_servers(s, Some(&id)).next().is_none()
                                            }),
                                            || {
                                                text()
                                                    .class("tree-empty-group")
                                                    .content(i18n::bind("空分组"))
                                            },
                                        ),
                                    ))
                                }
                            }),
                        ))
                    }
                }),
                server_rows(ui.clone(), None),
                when(
                    state.map(move |s| tree_filtered(s) && groups.with(Vec::is_empty) && matching_servers(s, None).next().is_none()),
                    move || {
                        text()
                            .class("tree-no-results")
                            .content(i18n::bind(state.map(|s| {
                                if s.connected_servers_only { "没有符合条件的已连接服务器" } else { "未找到匹配的服务器或分组" }.to_owned()
                            })))
                    },
                ),
                when(
                    state.map(|s| {
                        !tree_filtered(s) && s.config.available_servers().next().is_none() && s.config.groups.is_empty()
                    }),
                    || {
                        text()
                            .class("tree-empty-state")
                            .content(i18n::bind("新建分组来整理服务器，或添加第一台服务器。"))
                    },
                ),
            )),
        text()
            .class("tree-footer")
            .content(i18n::bind(state.map(|s| {
                format!(
                    "{} 个分组 · {} 台服务器",
                    s.config.groups.len(),
                    s.config.available_servers().count()
                )
            }))),
    ))
}

fn server_rows(ui: Ui, group: Option<String>) -> impl Widget {
    let state = ui.state;
    let rows = state.map(move |s| {
        matching_servers(s, group.as_deref())
            .cloned()
            .collect::<Vec<_>>()
    });
    each(rows)
        .key(|p| (p.id.clone(), p.name.clone(), p.host.clone(), p.port))
        .children({
            let ui = ui.clone();
            move |item| {
                let value = item.value;
                let select = ui.clone();
                let menu = ui.clone();
                let edit = ui.clone();
                let delete = ui.clone();
                let connect = ui.clone();
                let reset = ui.clone();
                row()
                    .class(state.map(move |s| {
                        format!(
                            "host-row{}{}",
                            if s.selected.as_deref() == Some(&value.get().id) {
                                " selected"
                            } else {
                                ""
                            },
                            if s.host_menu.as_deref() == Some(&value.get().id) {
                                " menu-open"
                            } else {
                                ""
                            }
                        )
                    }))
                    .fill((
                        text()
                            .class("tree-server-id hidden")
                            .content(value.map(|p| p.id.clone())),
                        icons::glyph(Icon::Server),
                        sapid::button()
                            .class("host-select")
                            .enabled(state.map(move |s| {
                                !s.system_task_running
                                    || s.selected.as_deref() == Some(&value.get().id)
                            }))
                            .name(value.map(|p| {
                                #[cfg(windows)]
                                if let Some(distro) = p.direct_wsl() {
                                    return format!("{}，WSL · {distro}", p.name);
                                }
                                format!("{}，{}@{}:{}", p.name, p.username, p.host, p.port)
                            }))
                            .fill((
                                text()
                                    .class("host-name")
                                    .content(value.map(|p| p.name.clone())),
                                text().class("host-address").content(value.map(|p| {
                                    #[cfg(windows)]
                                    if let Some(distro) = p.direct_wsl() {
                                        return format!("WSL · {distro}");
                                    }
                                    format!("{}@{}:{}", p.username, p.host, p.port)
                                })),
                                when(value.map(|p| !p.environment.is_empty()), move || {
                                    text()
                                        .class("server-environment")
                                        .content(value.map(|p| p.environment.clone()))
                                }),
                            ))
                            .on_press(move || {
                                let id = value.get().id;
                                select.select_server(id, false);
                                state.revise(|s| s.group = value.get().group_id);
                            }),
                        text()
                            .class(state.map(move |s| {
                                match s.server_connection(&value.get().id) {
                                    (false, true) => "tree-connection host-connection pending",
                                    _ => "tree-connection host-connection",
                                }
                                .to_owned()
                            }))
                            .content(i18n::bind(state.map(move |s| {
                                match s.server_connection(&value.get().id) {
                                    (true, _) => "已连接",
                                    (_, true) => "连接中",
                                    _ => "",
                                }
                                .to_owned()
                            }))),
                        icon_action(format!("{}的服务器操作", value.get().name), Icon::More)
                            .class("icon-button host-more")
                            .on_press(move || {
                                menu.state.revise(|s| {
                                    let id = value.get().id;
                                    s.group_menu = None;
                                    s.host_menu = if s.host_menu.as_ref() == Some(&id) {
                                        None
                                    } else {
                                        Some(id)
                                    };
                                })
                            }),
                        when(
                            state.map(move |s| s.host_menu.as_deref() == Some(&value.get().id)),
                            move || {
                                let edit = edit.clone();
                                let delete = delete.clone();
                                let connect = connect.clone();
                                let reset = reset.clone();
                                let forget = connect.clone();
                                let workspace = connect.clone();
                                col().class("context-popover").fill((
                                    sapid::button()
                                        .class("menu-item")
                                        .label(i18n::bind(state.map(move |s| {
                                            match s.server_connection(&value.get().id) {
                                                (true, _) => "断开连接",
                                                (_, true) => "取消连接",
                                                _ => "连接服务器",
                                            }
                                            .to_owned()
                                        })))
                                        .enabled(state.map(|s| !s.system_task_running))
                                        .on_press(move || {
                                            let id = value.get().id;
                                            if connect.state.with(|s| {
                                                let (connected, connecting) =
                                                    s.server_connection(&id);
                                                connected || connecting
                                            }) {
                                                connect.disconnect_server(id);
                                            } else {
                                                connect.select_server(id, true);
                                            }
                                            connect.state.revise(|s| s.host_menu = None);
                                        }),
                                    when(value.map(|p| p.direct_wsl().is_none()), move || {
                                        let entry = |label, tab| {
                                            let ui = workspace.clone();
                                            btn(label, move || {
                                                let profile = value.get();
                                                if ui.activate_server(profile.id) {
                                                    state.revise(|s| s.group = profile.group_id);
                                                    ui.open_workbench(tab);
                                                }
                                            })
                                            .class("menu-item")
                                            .enabled(
                                                state.map(move |s| {
                                                    !s.system_task_running
                                                        || s.selected.as_deref()
                                                            == Some(&value.get().id)
                                                }),
                                            )
                                        };
                                        fragment((
                                            entry("连接桌面", server_desktop::Tab::Desktop),
                                            entry("传输文件", server_desktop::Tab::TransferFiles),
                                            entry(
                                                "Port forwarding",
                                                server_desktop::Tab::PortForwarding,
                                            ),
                                        ))
                                    }),
                                    when(
                                        state.map(move |s| {
                                            ssh_credentials::SUPPORTED
                                                && ssh_credentials::Key::for_profile(
                                                    &s.config,
                                                    &value.get(),
                                                )
                                                .is_some()
                                        }),
                                        move || {
                                            let forget = forget.clone();
                                            btn("Forget saved SSH credential", move || {
                                                let key = state.with(|s| {
                                                    ssh_credentials::Key::for_profile(
                                                        &s.config,
                                                        &value.get(),
                                                    )
                                                });
                                                if let Some(key) = key {
                                                    forget.send(Action::ForgetCredentials(
                                                        vec![key],
                                                        true,
                                                    ));
                                                }
                                                state.revise(|s| {
                                                    s.server_login_drafts.remove(&value.get().id);
                                                    s.host_menu = None;
                                                });
                                            })
                                            .class("menu-item")
                                        },
                                    ),
                                    btn("编辑服务器", move || {
                                        edit_server(&edit, &value.get().id)
                                    })
                                    .class("menu-item"),
                                    btn("重置文件冲突选择", move || {
                                        reset.reset_conflict_rules(&value.get().id)
                                    })
                                    .class("menu-item"),
                                    btn("删除服务器", move || {
                                        delete.open_dialog(Dialog::DeleteServer(value.get().id))
                                    })
                                    .class("menu-item danger"),
                                ))
                            },
                        ),
                    ))
            }
        })
}

fn cancel(ui: Ui) -> sapid::Button {
    let state = ui.state;
    btn("取消", move || ui.close_dialog())
        .class("button quiet")
        .enabled(state.map(|s| s.file_pending.is_none() && s.import_pending.is_none()))
}

fn save_editor_credential(ui: &Ui, profile: &ServerProfile) {
    let forget = ui.state.with(|s| {
        (!s.server_editor_remember)
            .then(|| ssh_credentials::Key::for_profile(&s.config, profile))
            .flatten()
    });
    if let Some(key) = forget {
        ui.send(Action::ForgetCredentials(vec![key], false));
    }
    let draft = ui.state.revise(|s| {
        let secret = std::mem::take(&mut s.server_editor_secret);
        if profile.direct_wsl().is_some() {
            return None;
        }
        let remember = s.server_editor_remember && ssh_credentials::SUPPORTED;
        if let Some(draft) = s.server_login_drafts.get_mut(&profile.id)
            && draft.matches(profile)
        {
            draft.remember = remember;
        }
        if secret.is_empty() {
            return None;
        }
        let draft = ssh_credentials::Draft {
            profile: profile.clone(),
            secret,
            remember,
        };
        s.server_login_drafts
            .insert(profile.id.clone(), draft.clone());
        Some(draft)
    });
    if let Some(draft) = draft
        && draft.remember
        && let Some(key) = ui
            .state
            .with(|s| ssh_credentials::Key::for_profile(&s.config, profile))
    {
        ui.send(Action::SaveCredential(key, draft.secret));
    }
}

fn editor_credential(ui: Ui) -> impl Widget {
    let state = ui.state;
    col().class("form-stack server-auth-settings").fill((
        col().class("field").fill((
            text().class("field-label").content(i18n::bind(state.map(|s| {
                if s.editor.auth == AuthMethod::Password { "密码" } else { "私钥口令（未加密可留空）" }.to_owned()
            }))),
            input().name(i18n::bind(state.map(|s| {
                if s.editor.auth == AuthMethod::Password { "密码" } else { "私钥口令（未加密可留空）" }.to_owned()
            }))).purpose(Purpose::Password)
                .value(state.map(|s| s.server_editor_secret.to_string()))
                .on(value_changed, move |event| {
                    if let Event::ValueChanged { value, .. } = event {
                        state.revise(|s| s.server_editor_secret = zeroize::Zeroizing::new(value));
                    }
                }),
        )),
        when(state.map(|_| ssh_credentials::SUPPORTED), move || {
            sapid::checkbox().class("preference-check")
                .label(i18n::bind("Remember on this computer"))
                .checked(state.map(|s| s.server_editor_remember))
                .on_checked_change(move |checked| state.revise(|s| s.server_editor_remember = checked))
        }),
        text().class("subtle").content(i18n::bind("Leave blank to keep the existing credential. A new value is used on the next connection. Remembered credentials use the system credential store; new hosts require saving their SSH fingerprint first.")),
    ))
}

fn server_dialog(ui: Ui) -> impl Widget {
    let state = ui.state;
    let title = state.with(|s| {
        if s.config.available_servers().any(|p| p.id == s.editor.id) {
            "编辑服务器"
        } else {
            "新建服务器"
        }
    });
    let ungrouped = ui.clone();
    let save = ui.clone();
    let general = col()
        .class(state.map(|s| {
            if s.server_editor_tab == 0 {
                "form-stack"
            } else {
                "hidden"
            }
            .to_owned()
        }))
        .fill((
            field(
                "名称",
                &ui,
                |s| s.editor.name.clone(),
                |s, v| s.editor.name = v,
            ),
            row().class("form-row host-port").fill((
                when(state.map(|s| s.editor.wsl_distribution.is_none()), {
                    let ui = ui.clone();
                    move || {
                        field(
                            "主机地址",
                            &ui,
                            |s| s.editor.host.clone(),
                            |s, v| s.editor.host = v,
                        )
                    }
                }),
                #[cfg(windows)]
                when(
                    state.map(|s| s.editor.wsl_distribution.is_some()),
                    move || {
                        col().class("field").fill((
                            text()
                                .class("field-label")
                                .content(i18n::bind("本机 WSL 发行版")),
                            text()
                                .content(state.map(|s| {
                                    s.editor.wsl_distribution.clone().unwrap_or_default()
                                })),
                        ))
                    },
                ),
                when(state.map(|s| s.editor.direct_wsl().is_none()), {
                    let ui = ui.clone();
                    move || field("端口", &ui, |s| s.port.clone(), |s, v| s.port = v)
                }),
            )),
            #[cfg(windows)]
            when(state.map(|s| s.editor.wsl_distribution.is_some()), {
                let ui = ui.clone();
                move || {
                    settings::select(
                        &ui,
                        false,
                        "WSL connection method",
                        [(false, "本机直连"), (true, "SSH")],
                        |s| s.editor.wsl_use_ssh,
                        |_| true,
                        |ui, ssh| ui.state.revise(|s| s.editor.wsl_use_ssh = ssh),
                    )
                }
            }),
            col()
                .class(state.map(|s| {
                    if s.editor.direct_wsl().is_some() {
                        "hidden"
                    } else {
                        "form-stack"
                    }
                    .to_owned()
                }))
                .fill((
                    field(
                        "用户名",
                        &ui,
                        |s| s.editor.username.clone(),
                        |s, v| s.editor.username = v,
                    ),
                    col().class("field").fill((
                        text().class("field-label").content(i18n::bind("认证方式")),
                        settings::select(
                            &ui,
                            false,
                            "Authentication",
                            [
                                (AuthMethod::Password, "密码"),
                                (AuthMethod::PrivateKey, "私钥"),
                            ],
                            |s| s.editor.auth.clone(),
                            |_| true,
                            |ui, auth| {
                                ui.state.revise(|s| {
                                    if s.editor.auth != auth {
                                        s.server_editor_secret.clear();
                                        s.editor.auth = auth;
                                    }
                                })
                            },
                        ),
                    )),
                    when(state.map(|s| s.editor.auth == AuthMethod::PrivateKey), {
                        let ui = ui.clone();
                        move || file_picker::field(ui.clone())
                    }),
                    editor_credential(ui.clone()),
                )),
            col().class("field").fill((
                text().class("field-label").content(i18n::bind("分组")),
                row().class("choice-list").fill((
                    sapid::button()
                        .class(state.map(|s| {
                            if s.editor.group_id.is_none() {
                                "choice active"
                            } else {
                                "choice"
                            }
                            .to_owned()
                        }))
                        .label(i18n::bind("未分组"))
                        .on_press(move || ungrouped.state.revise(|s| s.editor.group_id = None)),
                    each(state.map(|s| s.config.groups.clone()))
                        .key(|g| g.id.clone())
                        .children({
                            let ui = ui.clone();
                            move |item| {
                                let value = item.value;
                                let ui = ui.clone();
                                sapid::button()
                                    .class(state.map(move |s| {
                                        if s.editor.group_id.as_deref() == Some(&value.get().id) {
                                            "choice active"
                                        } else {
                                            "choice"
                                        }
                                        .to_owned()
                                    }))
                                    .label(value.map(|g| g.name.clone()))
                                    .on_press(move || {
                                        ui.state
                                            .revise(|s| s.editor.group_id = Some(value.get().id))
                                    })
                            }
                        }),
                )),
            )),
            text()
                .class("subtle")
                .content(i18n::bind(state.map(|_state| {
                    #[cfg(windows)]
                    if _state.editor.direct_wsl().is_some() {
                        return "本机直连使用发行版的默认 Linux 账号。".to_owned();
                    }
                    String::new()
                }))),
        ));
    let body = fragment((
        preferences_ui::server_tabs(ui.clone()),
        general,
        preferences_ui::server_files(ui.clone()),
        preferences_ui::server_connection(ui.clone()),
        server_labels_ui::editor(ui.clone()),
        COPILOT_PREVIEW.then(|| copilot_servers_ui::editor_tab(ui.clone())),
    ));
    modal(
        ui.clone(),
        title,
        body,
        (
            cancel(ui),
            btn("保存服务器", move || {
                let result =
                    save.state
                        .with(|s| -> anyhow::Result<(AppConfig, ServerProfile, bool)> {
                            let mut profile = s.editor.clone();
                            profile.name = profile.name.trim().into();
                            profile.host = profile.host.trim().into();
                            profile.username = profile.username.trim().into();
                            profile.port = s
                                .port
                                .trim()
                                .parse()
                                .map_err(|_| anyhow::anyhow!("端口应为 1–65535 的数字"))?;
                            profile.environment = profile.environment.trim().into();
                            profile.tags =
                                arcnix_core::config::server_labels::parse_tags(&s.server_tags)?;
                            let labels_only =
                                s.server_editor_original.as_ref().is_some_and(|original| {
                                    arcnix_core::config::server_labels::same_except_labels(
                                        original, &profile,
                                    )
                                });
                            anyhow::ensure!(
                                labels_only || !busy_servers(s).any(|id| id == profile.id),
                                "系统软件任务正在执行，完成后才能修改当前服务器"
                            );
                            if labels_only {
                                let mut current = s
                                    .config
                                    .available_servers()
                                    .find(|p| p.id == profile.id)
                                    .cloned()
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("Original server no longer exists")
                                    })?;
                                arcnix_core::config::server_labels::apply_labels(
                                    &mut current,
                                    &profile,
                                );
                                profile = current;
                            }
                            let mut config = s.config.clone();
                            config.upsert_server(profile.clone())?;
                            save.persist_config(&config)?;
                            Ok((config, profile, labels_only))
                        });
                match result {
                    Ok((config, profile, labels_only)) => {
                        save.forget_changed_credentials(&config);
                        save_editor_credential(&save, &profile);
                        let same = save
                            .state
                            .with(|s| s.selected.as_ref() == Some(&profile.id));
                        let select = same || save.state.with(|s| !s.connected && !s.connecting);
                        if !labels_only {
                            if same {
                                save.disconnect();
                            } else {
                                save.discard_parked(&Some(profile.id.clone()));
                            }
                        }
                        save.state.revise(|s| {
                            s.config = config;
                            crate::copilot_tasks::sweep(s);
                            // Reveal the saved destination even if its folder was collapsed.
                            s.group = Some(profile.group_id.clone().unwrap_or_default());
                            if let Some(group) = &profile.group_id {
                                s.collapsed_groups.remove(group);
                            }
                            s.search.clear();
                            s.connected_servers_only = false;
                            if !labels_only {
                                s.retain_transfers(|j| {
                                    j.server_id != profile.id
                                        || j.status == TransferStatus::Completed
                                });
                            }
                            if same {
                                s.file_split =
                                    f64::from(profile.file_pane_ratio.unwrap_or(500)) / 1000.0;
                            }
                            s.dialog = None;
                            s.dialog_error.clear();
                            s.notice.clear();
                        });
                        if select && !same {
                            save.select_server(profile.id, false);
                        }
                    }
                    Err(error) => save.state.revise(|s| s.dialog_error = format!("{error:#}")),
                }
            })
            .class("button primary"),
        ),
    )
}

fn group_dialog(ui: Ui) -> impl Widget {
    let id = ui.state.with(|s| match &s.dialog {
        Some(Dialog::Group { id }) => id.clone(),
        _ => None,
    });
    let title = if id.is_some() {
        "重命名分组"
    } else {
        "新建分组"
    };
    let save = ui.clone();
    modal(
        ui.clone(),
        title,
        field(
            "分组名称",
            &ui,
            |s| s.group_name.clone(),
            |s, v| s.group_name = v,
        ),
        (
            cancel(ui),
            btn("保存分组", move || {
                let result = save.state.with(|s| -> anyhow::Result<(AppConfig, String)> {
                    let mut config = s.config.clone();
                    let group_id = if let Some(id) = &id {
                        config.rename_group(id, s.group_name.clone())?;
                        id.clone()
                    } else {
                        config.add_group(s.group_name.clone())?
                    };
                    save.persist_config(&config)?;
                    Ok((config, group_id))
                });
                match result {
                    Ok((config, group_id)) => save.state.revise(|s| {
                        s.config = config;
                        s.collapsed_groups.remove(&group_id);
                        s.group = Some(group_id);
                        s.search.clear();
                        s.connected_servers_only = false;
                        s.dialog = None;
                        s.notice.clear();
                    }),
                    Err(error) => save.state.revise(|s| s.dialog_error = format!("{error:#}")),
                }
            })
            .class("button primary"),
        ),
    )
}

#[derive(Clone)]
pub(crate) struct DefaultSshImport {
    path: PathBuf,
    startup: bool,
    rows: Vec<ssh_config::ImportRow>,
    ignored_options_warning: Option<String>,
    warnings: Vec<String>,
    exclude_same_address: bool,
    selected: HashMap<usize, String>,
}

impl DefaultSshImport {
    fn new(path: PathBuf, startup: bool) -> Self {
        Self {
            path,
            startup,
            rows: Vec::new(),
            ignored_options_warning: None,
            warnings: Vec::new(),
            exclude_same_address: true,
            selected: HashMap::new(),
        }
    }

    fn load(
        &mut self,
        config: &AppConfig,
        report: arcnix_core::connection::ssh_config::ImportReport,
    ) {
        self.ignored_options_warning = report.ignored_options_warning;
        self.warnings = report.warnings;
        self.rows = ssh_config::import_rows(config, report.servers);
        self.selected.clear();
    }

    fn is_selected(&self, row: &ssh_config::ImportRow) -> bool {
        self.selected.get(&row.first_alias) == Some(&row.profile.id)
    }

    fn select(&mut self, row: &ssh_config::ImportRow, checked: bool) {
        if checked && row.can_import(self.exclude_same_address) {
            self.selected
                .insert(row.first_alias, row.profile.id.clone());
        } else if self.is_selected(row) {
            self.selected.remove(&row.first_alias);
        }
    }

    fn set_exclude_same_address(&mut self, exclude: bool) {
        self.exclude_same_address = exclude;
        self.selected
            .retain(|&index, _| self.rows[index].can_import(exclude));
    }

    fn select_importable(&mut self) {
        self.selected.clear();
        for row in &self.rows {
            if row.can_import(self.exclude_same_address) {
                self.selected
                    .entry(row.first_alias)
                    .or_insert_with(|| row.profile.id.clone());
            }
        }
    }
}

fn should_offer_default_ssh_import(state: &State) -> bool {
    state.config.servers.is_empty() && !state.config.settings.default_ssh_import_prompt_seen
}

pub(crate) fn detect_default_ssh_import(ui: &Ui) {
    if !ui.writable.get() || !ui.state.with(should_offer_default_ssh_import) {
        return;
    }
    let Some(path) =
        arcnix_core::connection::ssh_config::default_user_config_path().filter(|p| p.is_file())
    else {
        return;
    };
    let serial = ui.send(Action::ImportSshConfig(path.clone()));
    ui.state
        .revise(|s| s.startup_ssh_import = Some((serial, path)));
}

fn open_default_ssh_import(ui: &Ui) {
    if ui.file_task_blocks_dialog() || ui.state.with(|s| s.import_pending.is_some()) {
        return;
    }
    let Some(path) = arcnix_core::connection::ssh_config::default_user_config_path() else {
        ui.error("无法确定用户主目录");
        return;
    };
    let serial = ui.send(Action::ImportSshConfig(path.clone()));
    ui.state.revise(|s| {
        s.startup_ssh_import = None;
        s.import_pending = Some(serial);
        s.default_ssh_import = Some(DefaultSshImport::new(path, false));
        show_dialog(s, Dialog::DefaultSshImport);
    });
}

pub(crate) fn dismiss_default_ssh_import(ui: &Ui) {
    let startup = ui.state.revise(|s| {
        if s.dialog != Some(Dialog::DefaultSshImport)
            || s.import_pending.is_some()
            || s.file_pending.is_some()
        {
            return false;
        }
        s.default_ssh_import
            .take()
            .is_some_and(|preview| preview.startup)
    });
    if startup {
        let mut config = ui.state.with(|s| s.config.clone());
        config.settings.default_ssh_import_prompt_seen = true;
        match ui.persist_config(&config) {
            Ok(()) => ui.state.revise(|s| s.config = config),
            Err(error) => ui.error(format!("保存配置失败：{error:#}")),
        }
    }
}

pub(crate) fn ssh_import_failed(ui: &Ui, serial: u64, message: &str) -> bool {
    let handled = ui.state.revise(|s| {
        if s.import_pending == Some(serial) {
            s.import_pending = None;
            s.dialog_error = message.to_owned();
        } else if s
            .startup_ssh_import
            .as_ref()
            .is_some_and(|(id, _)| *id == serial)
        {
            s.startup_ssh_import = None;
        } else {
            return false;
        }
        true
    });
    if handled {
        ui.log(format!("操作失败：{message}"));
    }
    handled
}

pub(crate) fn ssh_import_ready(
    ui: &Ui,
    serial: u64,
    report: arcnix_core::connection::ssh_config::ImportReport,
) {
    for warning in report.warnings() {
        ui.log(format!("SSH 配置导入：{warning}"));
    }
    let manual_file_import = ui
        .state
        .with(|s| s.import_pending == Some(serial) && s.dialog == Some(Dialog::Import));
    if manual_file_import {
        ui.state.revise(|s| s.import_pending = None);
        let warnings: Vec<_> = report.warnings().cloned().collect();
        commit_ssh_import(ui, report.servers, &warnings, ImportSource::File);
        return;
    }
    ui.state.revise(|s| {
        if s.import_pending == Some(serial) {
            s.import_pending = None;
            if let Some(preview) = &mut s.default_ssh_import {
                preview.load(&s.config, report);
            }
        } else if s
            .startup_ssh_import
            .as_ref()
            .is_some_and(|(id, _)| *id == serial)
        {
            let (_, path) = s.startup_ssh_import.take().unwrap();
            if s.dialog.is_none()
                && should_offer_default_ssh_import(s)
                && !report.servers.is_empty()
            {
                let mut preview = DefaultSshImport::new(path, true);
                preview.load(&s.config, report);
                s.default_ssh_import = Some(preview);
                show_dialog(s, Dialog::DefaultSshImport);
            }
        }
    });
}

enum ImportSource {
    File,
    Preview {
        startup: bool,
        exclude_same_address: bool,
    },
}

fn commit_ssh_import(
    ui: &Ui,
    profiles: Vec<ServerProfile>,
    warnings: &[String],
    source: ImportSource,
) {
    let result = ui.state.with(|s| {
        let exclude = matches!(
            source,
            ImportSource::Preview {
                exclude_same_address: true,
                ..
            }
        );
        let (mut config, imported, skipped) =
            ssh_config::import_profiles(&s.config, profiles, exclude)?;
        if let ImportSource::Preview { startup, .. } = source {
            anyhow::ensure!(skipped == 0, "服务器列表已更改，请重新打开导入预览。");
            config.settings.default_ssh_import_prompt_seen |= startup;
        }
        ui.persist_config(&config)?;
        Ok::<_, anyhow::Error>((config, imported, skipped))
    });
    match result {
        Ok((config, imported, skipped)) => {
            let warning_count = warnings.len();
            let summary = format!(
                "导入完成：新增 {imported} 台，跳过 {skipped} 台重复站点；{warning_count} 条提示"
            );
            ui.state.revise(|s| {
                s.config = config;
                crate::copilot_tasks::sweep(s);
                s.default_ssh_import = None;
                s.notice = warnings
                    .first()
                    .map_or_else(String::new, |first| format!("{summary}\n{first}"));
            });
            ui.close_dialog();
            ui.log(summary);
        }
        Err(error) => {
            let message = format!("导入失败：{error:#}");
            ui.state.revise(|s| s.dialog_error = message.clone());
            ui.log(message);
        }
    }
}

fn import_dialog(ui: Ui) -> impl Widget {
    let state = ui.state;
    let submit = ui.clone();
    modal(
        ui.clone(),
        "导入 SSH 配置",
        col().class("form-stack").fill((
            text().class("subtle").content(i18n::bind(
                "导入 Host 站点与密钥路径，不读取私钥内容或执行配置命令。",
            )),
            field(
                "SSH 配置文件路径",
                &ui,
                |s| s.import_path.clone(),
                |s, v| s.import_path = v,
            ),
            text()
                .class("subtle")
                .content(i18n::bind("不支持的代理、Include 和 Match 会报告并跳过。")),
        )),
        (
            cancel(ui),
            sapid::button()
                .class("button primary")
                .label(i18n::bind(state.map(|s| {
                    if s.import_pending.is_some() {
                        "正在导入…"
                    } else {
                        "导入站点"
                    }
                    .to_owned()
                })))
                .enabled(state.map(|s| s.import_pending.is_none()))
                .on_press(move || {
                    let path = submit.state.with(|s| s.import_path.trim().to_owned());
                    if path.is_empty() {
                        submit
                            .state
                            .revise(|s| s.dialog_error = "请输入 SSH 配置文件路径".into());
                        return;
                    }
                    let serial = submit.send(Action::ImportSshConfig(path.into()));
                    submit.state.revise(|s| {
                        s.import_pending = Some(serial);
                        s.dialog_error.clear();
                    });
                }),
        ),
    )
}

fn default_ssh_import_dialog(ui: Ui) -> impl Widget {
    let state = ui.state;
    let submit = ui.clone();
    let rows = state
        .map(|s| {
            s.default_ssh_import
                .as_ref()
                .map_or_else(Vec::new, |preview| preview.rows.clone())
        })
        .with_partial_eq();
    let has_selectable = state.map(|s| {
        s.default_ssh_import.as_ref().is_some_and(|p| {
            p.rows
                .iter()
                .any(|row| row.can_import(p.exclude_same_address))
        })
    });
    let visible_empty = ui.scope.bond(move || rows.with(Vec::is_empty));
    let has_selected = state.map(|s| {
        s.default_ssh_import
            .as_ref()
            .is_some_and(|p| !p.selected.is_empty())
    });
    modal(
        ui.clone(),
        "导入默认 SSH 配置",
        col().class("ssh-import").fill((
            text()
                .class("dialog-description ssh-import-intro")
                .content(state.map(|s| {
                    let language = s.config.settings.language;
                    let intro = if s
                        .default_ssh_import
                        .as_ref()
                        .is_some_and(|preview| preview.startup)
                    {
                        "发现本机 SSH 服务器配置。要导入哪些服务器？"
                    } else {
                        "选择要导入的服务器。"
                    };
                    let mut intro = i18n::translate_for(intro, language);
                    if let Some(warning) = s
                        .default_ssh_import
                        .as_ref()
                        .and_then(|preview| preview.ignored_options_warning.as_deref())
                    {
                        intro.push(' ');
                        intro.push_str(&i18n::translate_for(warning, language));
                    }
                    intro
                })),
            text()
                .class("ssh-import-path subtle")
                .content(state.map(|s| {
                    s.default_ssh_import
                        .as_ref()
                        .map_or_else(String::new, |p| p.path.display().to_string())
                })),
            when(state.map(|s| s.import_pending.is_some()), || {
                text()
                    .class("subtle")
                    .content(i18n::bind("正在读取 SSH 配置…"))
            }),
            when(
                state.map(|s| {
                    s.import_pending.is_none()
                        && (s.dialog_error.is_empty()
                            || s.default_ssh_import
                                .as_ref()
                                .is_some_and(|p| !p.rows.is_empty()))
                }),
                move || {
                    fragment((
                        row().class("ssh-import-toolbar").fill((
                            when(
                                state.map(|s| {
                                    s.default_ssh_import.as_ref().is_some_and(|p| {
                                        p.rows.iter().any(|row| row.existing && !row.identical)
                                    })
                                }),
                                move || {
                                    sapid::checkbox()
                                        .class("preference-check")
                                        .label(i18n::bind("排除同地址条目"))
                                        .checked(state.map(|s| {
                                            s.default_ssh_import
                                                .as_ref()
                                                .is_some_and(|p| p.exclude_same_address)
                                        }))
                                        .on_checked_change(move |checked| {
                                            state.revise(|s| {
                                                if let Some(preview) = &mut s.default_ssh_import {
                                                    preview.set_exclude_same_address(checked);
                                                }
                                            })
                                        })
                                },
                            ),
                            row().class("ssh-import-actions").fill((
                                btn("全选", move || {
                                    state.revise(|s| {
                                        if let Some(preview) = &mut s.default_ssh_import {
                                            preview.select_importable();
                                        }
                                    })
                                })
                                .class("button quiet")
                                .enabled(has_selectable),
                                btn("清空选择", move || {
                                    state.revise(|s| {
                                        if let Some(preview) = &mut s.default_ssh_import {
                                            preview.selected.clear();
                                        }
                                    })
                                })
                                .class("button quiet")
                                .enabled(has_selected),
                            )),
                        )),
                        when(visible_empty, move || {
                            text()
                                .class("subtle")
                                .content(i18n::bind("未找到可导入的服务器。"))
                        }),
                        col().class("ssh-import-list").fill(
                            each(rows)
                                .key(|row| row.profile.id.clone())
                                .children(move |item| {
                                    let value = item.value;
                                    row().class("ssh-import-row").fill((
                                        col().class("ssh-import-server").fill((
                                            sapid::checkbox()
                                                .class("preference-check")
                                                .label(value.map(|row| row.profile.name.clone()))
                                                .enabled(state.map(move |s| {
                                                    s.default_ssh_import.as_ref().is_some_and(|p| {
                                                        value
                                                            .get()
                                                            .can_import(p.exclude_same_address)
                                                    })
                                                }))
                                                .checked(state.map(move |s| {
                                                    s.default_ssh_import.as_ref().is_some_and(|p| {
                                                        p.is_selected(&value.get())
                                                    })
                                                }))
                                                .on_checked_change(move |checked| {
                                                    state.revise(|s| {
                                                        if let Some(preview) =
                                                            &mut s.default_ssh_import
                                                        {
                                                            preview.select(&value.get(), checked);
                                                        }
                                                    })
                                                }),
                                            text().class("subtle ssh-import-endpoint").content(
                                                value.map(|row| {
                                                    let p = &row.profile;
                                                    if p.host.contains(':')
                                                        && !p.host.starts_with('[')
                                                    {
                                                        format!(
                                                            "{}@[{}]:{}",
                                                            p.username, p.host, p.port
                                                        )
                                                    } else {
                                                        format!(
                                                            "{}@{}:{}",
                                                            p.username, p.host, p.port
                                                        )
                                                    }
                                                }),
                                            ),
                                        )),
                                        when(
                                            value.map(|row| row.existing || row.multiple_aliases),
                                            move || {
                                                text()
                                                    .class(value.map(|row| {
                                                        if row.identical {
                                                        "ssh-import-existing"
                                                    } else {
                                                        "ssh-import-existing ssh-import-alternate"
                                                    }
                                                    .to_owned()
                                                    }))
                                                    .content(i18n::bind(value.map(|row| {
                                                        if row.identical {
                                                            "完全重复"
                                                        } else if row.multiple_aliases
                                                            && row.existing
                                                        {
                                                            "同地址，别名择一"
                                                        } else if row.multiple_aliases {
                                                            "别名择一"
                                                        } else {
                                                            "同地址"
                                                        }
                                                        .to_owned()
                                                    })))
                                            },
                                        ),
                                    ))
                                }),
                        ),
                        col().class("ssh-import-warnings subtle").fill(
                            each(state.map(|s| {
                                s.default_ssh_import
                                    .as_ref()
                                    .map_or_else(Vec::new, |p| p.warnings.clone())
                            }))
                            .key(|warning| warning.clone())
                            .children(|item| text().content(i18n::bind(item.value))),
                        ),
                    ))
                },
            ),
        )),
        (
            cancel(ui),
            btn("导入所选服务器", move || {
                if let Some((profiles, warnings, source)) = submit.state.with(|s| {
                    let preview = s.default_ssh_import.as_ref()?;
                    let profiles: Vec<_> = preview
                        .rows
                        .iter()
                        .filter(|row| {
                            row.can_import(preview.exclude_same_address) && preview.is_selected(row)
                        })
                        .map(|row| row.profile.clone())
                        .collect();
                    (!profiles.is_empty()).then(|| {
                        let warnings = preview
                            .ignored_options_warning
                            .iter()
                            .chain(&preview.warnings)
                            .cloned()
                            .collect::<Vec<_>>();
                        (
                            profiles,
                            warnings,
                            ImportSource::Preview {
                                startup: preview.startup,
                                exclude_same_address: preview.exclude_same_address,
                            },
                        )
                    })
                }) {
                    commit_ssh_import(&submit, profiles, &warnings, source);
                }
            })
            .class("button primary")
            .enabled(has_selected),
        ),
    )
}

fn connect_dialog(ui: Ui) -> impl Widget {
    let state = ui.state;
    let connect = ui.clone();
    let enter = ui.clone();
    modal(
        ui.clone(),
        "连接服务器",
        col().class("form-stack").fill((
            text()
                .class("dialog-description")
                .content(i18n::bind(state.map(|s| {
                    s.config
                        .available_servers()
                        .find(|p| Some(&p.id) == s.selected.as_ref())
                        .map(|p| format!("{}\n{}@{}:{}", p.name, p.username, p.host, p.port))
                        .unwrap_or_else(|| "请选择服务器".into())
                }))),
            col().class("field").fill((
                text()
                    .class("field-label")
                    .content(i18n::bind(state.map(|s| {
                        if s.config
                            .available_servers()
                            .find(|p| Some(&p.id) == s.selected.as_ref())
                            .is_some_and(|p| p.auth == AuthMethod::PrivateKey)
                        {
                            "私钥口令（未加密可留空）"
                        } else {
                            "密码"
                        }
                        .to_owned()
                    }))),
                input()
                    .name(i18n::bind("密码或私钥口令"))
                    .purpose(Purpose::Password)
                    .value(state.map(|s| s.secret.clone()))
                    .on(value_changed, move |event| {
                        if let Event::ValueChanged { value, .. } = event {
                            state.revise(|s| s.secret = value);
                        }
                    })
                    .on(commit, move |event| {
                        if let Event::Commit { value, .. } = event {
                            enter.state.revise(|s| s.secret = value);
                            begin_connect(&enter);
                        }
                    }),
            )),
            when(state.map(|_| ssh_credentials::SUPPORTED), move || {
                sapid::checkbox()
                    .class("preference-check")
                    .label(i18n::bind("Remember on this computer"))
                    .checked(state.map(|s| s.remember_ssh_credential))
                    .on_checked_change(move |checked| state.revise(|s| s.remember_ssh_credential = checked))
            }),
            text().class("subtle").content(i18n::bind(if ssh_credentials::SUPPORTED {
                "Remembering uses the system credential store and requires a saved SSH host fingerprint."
            } else {
                "凭据仅用于本次连接，不会保存到配置。"
            })),
        )),
        (
            cancel(ui),
            btn("连接", move || {
                begin_connect(&connect);
            })
            .class("button primary"),
        ),
    )
}

fn begin_connect(ui: &Ui) {
    if !ui
        .state
        .with(|s| s.dialog == Some(Dialog::Connect) && !s.connecting && !s.connected)
    {
        return;
    }
    ui.state.revise(|s| {
        s.dialog = None;
        s.dialog_error.clear();
    });
    ui.connect(true, false);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeleteKind {
    Server,
    DissolveGroup,
    GroupAndServers,
}

fn delete_dialog(ui: Ui, kind: DeleteKind) -> impl Widget {
    let state = ui.state;
    let group = kind != DeleteKind::Server;
    let target = state.with(|s| match &s.dialog {
        Some(Dialog::DeleteServer(id))
        | Some(Dialog::DissolveGroup(id))
        | Some(Dialog::DeleteGroupAndServers(id)) => id.clone(),
        _ => String::new(),
    });
    let name = state
        .with(|s| {
            if group {
                s.config
                    .groups
                    .iter()
                    .find(|g| g.id == target)
                    .map(|g| g.name.clone())
            } else {
                s.config
                    .available_servers()
                    .find(|p| p.id == target)
                    .map(|p| p.name.clone())
            }
        })
        .unwrap_or_default();
    let members = state.with(|s| {
        s.config
            .available_servers()
            .filter(|p| p.group_id.as_deref() == Some(&target))
            .map(|p| p.name.clone())
            .collect::<Vec<_>>()
    });
    let title = match kind {
        DeleteKind::Server => "删除服务器",
        DeleteKind::DissolveGroup => "解散分组",
        DeleteKind::GroupAndServers => "删除分组及服务器",
    };
    let details = match kind {
        DeleteKind::Server => i18n::translate("将删除此服务器的本地配置和已保存的 SSH 凭据。"),
        DeleteKind::DissolveGroup => {
            i18n::translate("只移除分组，所有服务器配置保留并移到根目录。")
        }
        DeleteKind::GroupAndServers => i18n::translate(&format!(
            "将删除此分组及其 {} 台服务器的本地配置和已保存的 SSH 凭据。",
            members.len()
        )),
    };
    let targets = if kind == DeleteKind::GroupAndServers {
        members.join("\n")
    } else {
        String::new()
    };
    let confirm = ui.clone();
    modal(
        ui.clone(),
        title,
        col().class("form-stack").fill((
            text()
                .class("dialog-description")
                .content(format!("{} “{name}”？", i18n::translate(title))),
            text().class("subtle").content(details),
            text()
                .class(if targets.is_empty() {
                    "hidden"
                } else {
                    "delete-targets"
                })
                .content(targets),
        )),
        (
            cancel(ui),
            btn(title, move || {
                let result = state.with(|s| -> anyhow::Result<AppConfig> {
                    let busy = match kind {
                        DeleteKind::Server => busy_servers(s).any(|id| id == target),
                        DeleteKind::GroupAndServers => busy_group(s, &target),
                        DeleteKind::DissolveGroup => false,
                    };
                    anyhow::ensure!(!busy, "系统软件任务正在执行，完成后才能删除当前服务器");
                    let mut config = s.config.clone();
                    let removed = match kind {
                        DeleteKind::Server => config.delete_server(&target),
                        DeleteKind::DissolveGroup => config.delete_group(&target),
                        DeleteKind::GroupAndServers => config.delete_group_and_servers(&target),
                    };
                    anyhow::ensure!(removed, "目标已不存在，请关闭对话框后重试。");
                    confirm.persist_config(&config)?;
                    Ok(config)
                });
                match result {
                    Ok(config) => {
                        confirm.forget_changed_credentials(&config);
                        let removed = state.with(|s| {
                            s.config
                                .servers
                                .iter()
                                .filter(|p| !config.servers.iter().any(|q| q.id == p.id))
                                .map(|p| p.id.clone())
                                .collect::<HashSet<_>>()
                        });
                        let affected = state
                            .with(|s| s.selected.as_ref().is_some_and(|id| removed.contains(id)));
                        if affected {
                            confirm.switch_session(None);
                        }
                        for id in &removed {
                            confirm.discard_parked(&Some(id.clone()));
                        }
                        state.revise(|s| {
                            s.config = config;
                            crate::copilot_tasks::sweep(s);
                            if group {
                                s.collapsed_groups.remove(&target);
                                if s.group.as_ref() == Some(&target) {
                                    s.group = None;
                                }
                            }
                            s.retain_transfers(|j| !removed.contains(&j.server_id));
                            s.dialog = None;
                            s.notice.clear();
                        });
                    }
                    Err(error) => state.revise(|s| s.dialog_error = format!("{error:#}")),
                }
            })
            .class(if kind == DeleteKind::DissolveGroup {
                "button primary"
            } else {
                "button danger"
            }),
        ),
    )
}

/// The open replacement request: server id, saved and observed fingerprints,
/// observed key type and whether the search was complete.
type HostKeyReplacement = (String, String, String, Option<String>, bool);

fn host_key_replacement(s: &State) -> Option<HostKeyReplacement> {
    match &s.dialog {
        Some(Dialog::ReplaceHostKey {
            server,
            saved,
            observed,
            key_type,
            complete,
        }) => Some((
            server.clone(),
            saved.clone(),
            observed.clone(),
            key_type.clone(),
            *complete,
        )),
        _ => None,
    }
}

/// Everything is read from state, so a session switch to another pending
/// replacement shows that server's request.
fn replace_host_key_dialog(ui: Ui) -> impl Widget {
    let state = ui.state;
    let request = move |s: &State| host_key_replacement(s).unwrap_or_default();
    let description = state.map(move |s| {
        let (server, ..) = request(s);
        s.config
            .servers
            .iter()
            .find(|p| p.id == server)
            .map(|p| {
                let address = if p.host.contains(':') && !p.host.starts_with('[') {
                    format!("[{}]:{}", p.host, p.port)
                } else {
                    format!("{}:{}", p.host, p.port)
                };
                format!(
                    "“{}”（{address}）的 SSH 主机密钥与已信任的密钥不一致。",
                    p.name
                )
            })
            .unwrap_or_else(|| "此服务器的 SSH 主机密钥与已信任的密钥不一致。".to_owned())
    });
    // The console check needs the matching key file, e.g. ssh_host_ed25519_key.pub.
    let current = state.map(move |s| match request(s).3 {
        Some(key_type) => format!("当前（{key_type}）"),
        None => "当前".to_owned(),
    });
    let confirm = ui.clone();
    modal(
        ui.clone(),
        "替换已信任的主机密钥",
        col().class("dialog-stack").fill((
            text()
                .class("dialog-description")
                .content(i18n::bind(description.with_partial_eq())),
            text().class("subtle").content(i18n::bind(
                "可能是该地址已换成另一台机器，或服务器重装了系统；也可能有人正在冒充这台服务器。请先通过可信渠道（例如服务器控制台）核对当前指纹，确认无误后再替换。",
            )),
            text().class("field-label").content(i18n::bind("已信任")),
            text()
                .class("fingerprint")
                .selectable(true)
                .content(state.map(move |s| request(s).1)),
            text()
                .class("field-label")
                .content(i18n::bind(current.with_partial_eq())),
            text()
                .class("fingerprint")
                .selectable(true)
                .content(state.map(move |s| request(s).2)),
            text()
                .class(state.map(move |s| {
                    if request(s).4 { "hidden" } else { "form-error" }.to_owned()
                }))
                .content(i18n::bind(
                    "部分密钥类型未能检查（连接超时、中断，或服务器提供了阿牛桌面无法核对的类型），已保存的密钥可能仍然有效。若是连接问题，稍后重新连接可能会有帮助。",
                )),
            text().class("hint").content(i18n::bind(
                "替换后会清除此地址已保存的 SSH 凭据，连接时需要重新输入。",
            )),
        )),
        (
            cancel(ui),
            btn("替换并连接", move || {
                let result = state.with(|s| -> anyhow::Result<AppConfig> {
                    let (server, saved, observed, ..) = host_key_replacement(s)
                        .ok_or_else(|| anyhow::anyhow!("目标已不存在，请关闭对话框后重试。"))?;
                    anyhow::ensure!(
                        s.selected.as_deref() == Some(server.as_str())
                            && !s.connected
                            && !s.connecting,
                        "连接状态已变化，请关闭对话框后重新连接。"
                    );
                    // The reconnect would stop at a running file or system task
                    // after the key was replaced and the saved credentials removed.
                    anyhow::ensure!(
                        !file_task_busy(s),
                        "文件任务仍在处理当前请求，请等待完成后再替换。"
                    );
                    anyhow::ensure!(
                        !s.system_task_running,
                        "系统软件任务正在执行，请等待完成后再替换。"
                    );
                    let profile = s
                        .config
                        .available_servers()
                        .find(|p| p.id == server)
                        .ok_or_else(|| anyhow::anyhow!("目标已不存在，请关闭对话框后重试。"))?;
                    // Replace only the key the user saw, never a newer record.
                    anyhow::ensure!(
                        s.config.trusted_fingerprint(&profile.host, profile.port)
                            == Some(saved.as_str()),
                        "已信任的主机密钥已变化，请关闭对话框后重新连接。"
                    );
                    let mut config = s.config.clone();
                    config.trust_host(&profile.host, profile.port, &observed)?;
                    confirm.persist_config(&config)?;
                    Ok(config)
                });
                match result {
                    Ok(config) => {
                        // Saved credentials are bound to the old fingerprint.
                        confirm.forget_changed_credentials(&config);
                        state.revise(|s| {
                            s.config = config;
                            crate::copilot_tasks::sweep(s);
                            s.dialog = None;
                            s.notice.clear();
                        });
                        confirm.log("已替换 SSH 主机密钥");
                        confirm.request_connect();
                    }
                    Err(error) => state.revise(|s| s.dialog_error = format!("{error:#}")),
                }
            })
            .class("button danger"),
        ),
    )
}

pub(crate) fn dialogs(ui: Ui) -> impl Widget {
    let state = ui.state;
    fragment((
        when(
            state.map(|s| matches!(s.dialog, Some(Dialog::ReplaceHostKey { .. }))),
            {
                let ui = ui.clone();
                move || replace_host_key_dialog(ui.clone())
            },
        ),
        when(state.map(|s| s.dialog == Some(Dialog::Server)), {
            let ui = ui.clone();
            move || server_dialog(ui.clone())
        }),
        when(
            state.map(|s| matches!(s.dialog, Some(Dialog::Group { .. }))),
            {
                let ui = ui.clone();
                move || group_dialog(ui.clone())
            },
        ),
        when(
            state.map(|s| matches!(s.dialog, Some(Dialog::LocalDemo))),
            {
                let ui = ui.clone();
                move || local_demo::dialog(ui.clone())
            },
        ),
        when(state.map(|s| s.dialog == Some(Dialog::LocalTerminal)), {
            let ui = ui.clone();
            move || local_demo::terminal_dialog(ui.clone())
        }),
        when(state.map(|s| s.dialog == Some(Dialog::Import)), {
            let ui = ui.clone();
            move || import_dialog(ui.clone())
        }),
        when(state.map(|s| s.dialog == Some(Dialog::DefaultSshImport)), {
            let ui = ui.clone();
            move || default_ssh_import_dialog(ui.clone())
        }),
        when(state.map(|s| s.dialog == Some(Dialog::Connect)), {
            let ui = ui.clone();
            move || connect_dialog(ui.clone())
        }),
        when(
            state.map(|s| matches!(s.dialog, Some(Dialog::DeleteServer(_)))),
            {
                let ui = ui.clone();
                move || delete_dialog(ui.clone(), DeleteKind::Server)
            },
        ),
        when(
            state.map(|s| matches!(s.dialog, Some(Dialog::DissolveGroup(_)))),
            {
                let ui = ui.clone();
                move || delete_dialog(ui.clone(), DeleteKind::DissolveGroup)
            },
        ),
        when(
            state.map(|s| matches!(s.dialog, Some(Dialog::DeleteGroupAndServers(_)))),
            move || delete_dialog(ui.clone(), DeleteKind::GroupAndServers),
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_changes_guard_only_the_servers_that_would_be_disconnected() {
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        state.selected = Some("foreground".into());
        state.config.servers.push(ServerProfile {
            id: "parked".into(),
            group_id: Some("production".into()),
            ..Default::default()
        });
        let mut session = ServerSession::new(String::new());
        session.selected = Some("parked".into());
        session.system_task_running = true;
        state.parked.insert(session.selected.clone(), session);
        assert!(busy_group(&state, "production"));
        assert!(!busy_group(&state, "other"));
        assert!(!busy_servers(&state).any(|id| id == "foreground"));
        state.system_task_running = true;
        assert!(busy_servers(&state).any(|id| id == "foreground"));
    }

    #[test]
    fn preview_selects_one_alias_per_login_and_honors_the_address_filter() {
        let mut preview = DefaultSshImport::new(PathBuf::new(), false);
        let report = ssh_config::parse_config(
            "Host one two\n HostName example.org\n User alice\nHost third\n HostName other.org\n User alice\n",
        ).unwrap();
        let mut config = AppConfig::default();
        let mut saved = report.servers[0].clone();
        saved.id = new_id();
        saved.username = "bob".into();
        config.servers.push(saved);
        preview.load(&config, report);
        preview.select_importable();
        assert_eq!(preview.selected.len(), 1);
        assert!(preview.is_selected(&preview.rows[2]));
        preview.set_exclude_same_address(false);
        preview.select_importable();
        assert_eq!(preview.selected.len(), 2);
        assert!(preview.is_selected(&preview.rows[0]));
        let second = preview.rows[1].clone();
        preview.select(&second, true);
        assert!(!preview.is_selected(&preview.rows[0]));
        assert!(preview.is_selected(&second));
        preview.set_exclude_same_address(true);
        assert_eq!(preview.selected.len(), 1);
        assert!(preview.is_selected(&preview.rows[2]));
    }
}
