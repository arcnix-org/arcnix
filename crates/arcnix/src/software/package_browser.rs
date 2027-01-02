use arcnix_core::software::packages::{
    InventoryChanged, Package, PackageAction, PackageManager, PackagePage, PageCursor,
    SystemEnvironment,
};
use arcnix_core::software::software_install::{Source, supported};

use crate::*;

#[derive(Clone, Default)]
pub(crate) struct SoftwareState {
    pub app_center: app_center_ui::AppCenterState,
    pub source: u8,
    pub environment: Option<SystemEnvironment>,
    pub packages: Vec<Package>,
    pub query: String,
    pub installed_view: bool,
    cursor: Option<PageCursor>,
    has_next: bool,
    pub pending: Option<u64>,
    pub status: String,
    pub error: String,
}

pub(crate) enum Event {
    Environment(std::result::Result<SystemEnvironment, String>),
    Packages(anyhow::Result<PackagePage>),
}

#[derive(Clone, Copy)]
enum PackageRead {
    Detect,
    Search,
    Installed,
}

impl PackageRead {
    fn action(self, source: Source, query: &str) -> std::result::Result<Action, &'static str> {
        let query = match self {
            Self::Detect => return Ok(Action::PackageDetect),
            Self::Search if query.trim().is_empty() => {
                return Err("请输入软件包名称，例如 nginx、git 或 curl");
            }
            Self::Search => Some(query.trim().to_owned()),
            Self::Installed => None,
        };
        Ok(match (source, query) {
            (Source::Native(PackageManager::Apt), query) => apt_read(query),
            (source, query) => {
                Action::ServerApps(server_apps_worker::Action::SoftwareQuery { source, query })
            }
        })
    }

    fn submitted(self, state: &mut SoftwareState, result: std::result::Result<u64, &'static str>) {
        state.pending = result.ok();
        if let Err(message) = result {
            // The existing rows still belong to the previous view. Only an
            // accepted request can change which view a refresh should repeat.
            state.error = message.into();
            if state.cursor.is_none() {
                state.status.clear();
            }
            return;
        }
        state.error.clear();
        state.cursor = None;
        state.status = match self {
            Self::Detect => "正在识别系统和包管理器…",
            Self::Search => {
                state.installed_view = false;
                "正在搜索软件包…"
            }
            Self::Installed => {
                state.installed_view = true;
                "正在读取已安装软件…"
            }
        }
        .into();
    }
}

impl Ui {
    fn submit_package_read(&self, read: PackageRead) {
        let available = match read {
            PackageRead::Detect => self.state.with(can_detect),
            PackageRead::Search | PackageRead::Installed => self.state.with(ready),
        };
        if !available {
            return;
        }
        let result = self
            .state
            .with(|s| read.action(software_source(s), &s.software.query))
            .and_then(|action| self.submit_worker(action).map_err(|(_, message)| message));
        self.state
            .revise(|s| read.submitted(&mut s.software, result));
    }
    pub(crate) fn software_detect(&self) {
        self.submit_package_read(PackageRead::Detect);
    }
    pub(crate) fn software_search(&self) {
        self.submit_package_read(PackageRead::Search);
    }
    pub(crate) fn software_installed(&self) {
        self.submit_package_read(PackageRead::Installed);
    }
    fn software_turn_page(&self, request: PageRequest) {
        let Some(action) = self.state.with(|s| page_action(s, request)) else {
            return;
        };
        let result = self.submit_worker(action);
        self.state.revise(|s| match result {
            Ok(serial) => {
                s.software.pending = Some(serial);
                s.software.error.clear();
            }
            Err((_, message)) => s.software.error = message.into(),
        });
    }
    pub(crate) fn software_preview(&self, action: PackageAction) {
        if !self.state.with(ready) {
            return;
        }
        self.native_package_preview(action);
    }
}

pub(crate) fn event(ui: &Ui, serial: u64, event: Event) {
    match event {
        Event::Environment(result) => {
            if !ui.state.with(|s| s.software.pending == Some(serial)) {
                return;
            }
            let supported = result
                .as_ref()
                .is_ok_and(|e| arcnix_core::software::software_install::supported(e.manager));
            ui.state.revise(|s| {
                s.software.pending = None;
                match result {
                    Ok(env) => {
                        s.software.error.clear();
                        s.software.packages.clear();
                        s.software.status =
                            if arcnix_core::software::software_install::supported(env.manager) {
                                "系统识别完成".into()
                            } else {
                                format!("No supported package manager: {}", env.manager.label())
                            };
                        s.software.environment = Some(env);
                    }
                    Err(e) => {
                        s.software.error = e;
                        s.software.status = "系统识别失败".into();
                    }
                }
            });
            if supported {
                ui.app_center_enter();
            }
        }
        Event::Packages(result) => {
            if !ui.state.with(|s| s.software.pending == Some(serial)) {
                return;
            }
            ui.state.revise(|s| apply_packages(&mut s.software, result));
        }
    }
}

fn apply_packages(software: &mut SoftwareState, result: anyhow::Result<PackagePage>) {
    software.pending = None;
    match result {
        Ok(page) => {
            software.cursor = page.cursor;
            software.has_next = page.truncated;
            software.status = if let Some(cursor) = &software.cursor {
                format!("第 {} 页 · {} 项", cursor.number(), page.rows.len())
            } else {
                match (software.installed_view, page.truncated) {
                    (true, true) => {
                        format!("已安装软件 · 仅显示前 {} 项", page.rows.len())
                    }
                    (false, true) => {
                        format!("搜索结果 · 仅显示前 {} 项，请缩小搜索范围", page.rows.len())
                    }
                    (installed, false) => format!(
                        "{} · {} 项",
                        if installed {
                            "已安装软件"
                        } else {
                            "搜索结果"
                        },
                        page.rows.len()
                    ),
                }
            };
            software.packages = page.rows;
            software.error.clear();
        }
        Err(error) => {
            if error.is::<InventoryChanged>()
                && let Some(cursor) = &mut software.cursor
            {
                cursor.invalidate();
                software.error = "软件包清单已变化，请重新加载列表。".into();
            } else {
                software.error = format!("{error:#}");
            }
            if software.cursor.is_none() {
                software.status = "软件包查询失败".into();
            }
        }
    }
}

pub(crate) fn on_connection_lost(software: &mut SoftwareState) {
    software.pending = None;
    software.cursor = None;
}

fn can_detect(s: &State) -> bool {
    s.connected && !s.system_task_running && s.software.pending.is_none()
}

fn ready(s: &State) -> bool {
    can_detect(s)
        && match software_source(s) {
            Source::Snap => s.server_apps.applications.snap,
            Source::Native(manager) => supported(manager),
        }
}

#[derive(Clone, Copy)]
enum PageRequest {
    Previous,
    Next,
    Reload,
}

fn page_action(s: &State, request: PageRequest) -> Option<Action> {
    let cursor = s.software.cursor.as_ref()?;
    if !ready(s)
        || software_source(s) != Source::Native(PackageManager::Apt)
        || cursor.query().is_some_and(|q| q != s.software.query.trim())
    {
        return None;
    }
    match request {
        PageRequest::Reload => Some(apt_read(cursor.query().map(str::to_owned))),
        PageRequest::Next if !s.software.has_next => None,
        _ => cursor
            .adjacent(matches!(request, PageRequest::Next))
            .map(Action::PackageContinue),
    }
}

// Read the first page again without scheduling an update of the APT index.
fn apt_read(query: Option<String>) -> Action {
    match query {
        Some(query) => Action::PackageSearch(query),
        None => Action::PackageInstalled,
    }
}

fn has_pager(s: &State) -> bool {
    s.software.cursor.is_some() && software_source(s) == Source::Native(PackageManager::Apt)
}

fn pager(ui: Ui) -> impl Widget {
    let state = ui.state;
    let back = ui.clone();
    let next = ui.clone();
    row()
        .class(state.map(|s| {
            if has_pager(s) {
                "software-toolbar".to_string()
            } else {
                "hidden".to_string()
            }
        }))
        .fill((
            sapid::button()
                .class("button")
                .label(i18n::bind("上一页"))
                .enabled(state.map(|s| page_action(s, PageRequest::Previous).is_some()))
                .on_press(move || back.software_turn_page(PageRequest::Previous)),
            sapid::button()
                .class("button")
                .label(i18n::bind("下一页"))
                .enabled(state.map(|s| page_action(s, PageRequest::Next).is_some()))
                .on_press(move || next.software_turn_page(PageRequest::Next)),
            sapid::button()
                .class("button")
                .label(i18n::bind("重新加载列表"))
                .enabled(state.map(|s| page_action(s, PageRequest::Reload).is_some()))
                .on_press(move || ui.software_turn_page(PageRequest::Reload)),
        ))
}

fn query_controls(ui: Ui) -> impl Widget {
    let state = ui.state;
    let search = ui.clone();
    let enter = ui.clone();
    let installed = ui.clone();
    fragment((
        input()
            .name(i18n::bind("搜索软件包"))
            .semantics(Some(Box::new(Semantics {
                placeholder: Some(i18n::translate("软件包名称，如 nginx、git、curl")),
                ..Default::default()
            })))
            .class("software-search")
            .value(state.map(|s| s.software.query.clone()))
            .enabled(state.map(ready))
            .on(value_changed, move |e| {
                if let glory::ui::Event::ValueChanged { value, .. } = e {
                    state.revise(|s| s.software.query = value);
                }
            })
            .on(commit, move |e| {
                if let glory::ui::Event::Commit { value, .. } = e {
                    enter.state.revise(|s| s.software.query = value);
                    enter.software_search();
                }
            }),
        sapid::button()
            .class("button primary")
            .label(i18n::bind("搜索"))
            .enabled(state.map(ready))
            .on_press(move || search.software_search()),
        sapid::button()
            .class("button")
            .label(i18n::bind("已安装"))
            .enabled(state.map(ready))
            .on_press(move || installed.software_installed()),
    ))
}

fn package_status(state: Cage<State>) -> impl Widget {
    fragment((
        text()
            .class("software-status")
            .content(i18n::bind(state.map(|s| {
                if s.software.pending.is_some() && s.software.cursor.is_some() {
                    "正在加载…".into()
                } else {
                    s.software.status.clone()
                }
            }))),
        text()
            .class(state.map(|s| {
                if s.software.error.is_empty() {
                    "hidden"
                } else {
                    "software-error"
                }
                .to_string()
            }))
            .content(i18n::bind(state.map(|s| s.software.error.clone()))),
    ))
}

fn environment_label(state: Cage<State>) -> impl Widget {
    text().content(i18n::bind(state.map(|s| {
        s.software
            .environment
            .as_ref()
            .map(|e| format!("{}  ·  {}", e.distribution, e.manager.label()))
            .unwrap_or_else(|| "尚未识别系统".into())
    })))
}

#[cfg(all(windows, feature = "native-desktop"))]
fn native_writable(s: &State) -> bool {
    let center = &s.software.app_center;
    center.pending.is_none()
        && center.error.is_empty()
        && center.inventory.as_ref().is_some_and(|inv| {
            inv.hosted_tasks
                && !inv.manager.uses_native_terminal()
                && software_source(s) == Source::Native(inv.manager)
                && (inv.is_root || inv.sudo_available)
        })
}

#[cfg(all(windows, feature = "native-desktop"))]
pub(crate) fn native_packages(ui: Ui) -> impl Widget {
    let state = ui.state;
    let detect = ui.clone();
    let refresh = ui.clone();
    let rows = ui.clone();
    col().class("packages").fill((
        row().class("software-toolbar").fill((
            environment_label(state),
            when(state.map(|s| !native_writable(s)), || {
                text().class("count").content(i18n::bind("只读"))
            }),
            button()
                .label(i18n::bind("重新识别系统"))
                .enabled(state.map(can_detect))
                .on(activate, move |_| {
                    detect.software_detect();
                    detect.app_center_refresh();
                }),
            when(state.map(native_writable), move || {
                let refresh = refresh.clone();
                button()
                    .label(i18n::bind("更新软件源索引"))
                    .enabled(state.map(|s| ready(s) && !scripts_ui::busy(s)))
                    .on(activate, move |_| {
                        refresh.software_preview(PackageAction::RefreshIndex)
                    })
            }),
        )),
        row()
            .class("software-toolbar")
            .fill(query_controls(ui.clone())),
        text().class("software-error").content(i18n::bind(
            state.map(|s| s.software.app_center.error.clone()),
        )),
        package_status(state),
        when(state.map(has_pager), move || pager(ui.clone())),
        col().class("listing").fill(
            each(state.map(|s| s.software.packages.clone()).with_partial_eq())
                .key(|pkg| pkg.name.clone())
                .children(move |item| {
                    let pkg = item.value;
                    let actions = rows.clone();
                    col().class("package").fill((
                        text()
                            .class("caption")
                            .content(pkg.map(|p| format!("{}   {}", p.name, p.version))),
                        text()
                            .class("count")
                            .content(pkg.map(|p| p.summary.clone())),
                        when(state.map(native_writable), move || {
                            row()
                                .class("software-toolbar")
                                .fill(package_actions(actions.clone(), pkg))
                        }),
                    ))
                }),
        ),
    ))
}

fn package_page(ui: Ui) -> impl Widget {
    let state = ui.state;
    let detect = ui.clone();
    let refresh = ui.clone();
    col().class("package-source-page").fill((
        row().class("software-heading").fill((
            col().fill((
                text().class("page-title").content(i18n::bind("系统软件")),
                text()
                    .class("subtle")
                    .content(i18n::bind("查询服务器软件，预览并执行软件安装。")),
            )),
            icon_action("重新识别系统", Icon::Refresh)
                .enabled(state.map(can_detect))
                .on_press(move || detect.software_detect()),
        )),
        when(state.map(|s| !s.connected), move || {
            col().class("software-empty").fill((
                text()
                    .class("pane-title")
                    .content(i18n::bind("连接服务器后管理系统软件")),
                text().class("subtle").content(i18n::bind(
                    "选择左侧服务器并连接。软件管理目前支持 Debian / Ubuntu 的 APT。",
                )),
            ))
        }),
        when(state.map(|s| s.connected), move || {
            let refresh = refresh.clone();
            let table_ui = ui.clone();
            col().class("software-connected").fill((
                row().class("software-environment").fill((
                    environment_label(state),
                    text().class("subtle").content(i18n::bind(state.map(|s| {
                        s.software
                            .environment
                            .as_ref()
                            .map(|e| {
                                if e.manager.uses_native_terminal() {
                                    "使用 SSH 账号的软件包权限"
                                } else if e.is_root {
                                    "root 会话"
                                } else if e.sudo_available {
                                    "通过 sudo 执行管理员操作"
                                } else {
                                    "无可用管理员权限"
                                }
                                .to_string()
                            })
                            .unwrap_or_default()
                    }))),
                )),
                row().class("software-toolbar").fill((
                    query_controls(table_ui.clone()),
                    sapid::button()
                        .class("button")
                        .label(i18n::bind("更新软件源索引"))
                        .enabled(state.map(|s| ready(s) && !scripts_ui::busy(s)))
                        .on_press(move || refresh.software_preview(PackageAction::RefreshIndex)),
                )),
                package_status(state),
                pager(table_ui.clone()),
                package_table(table_ui),
            ))
        }),
    ))
}

fn package_actions(ui: Ui, package: Cage<Package>) -> impl Widget {
    let state = ui.state;
    let install = ui.clone();
    let upgrade = ui.clone();
    let remove = ui.clone();
    fragment((
        sapid::button()
            .class("button compact package-action")
            .name(i18n::bind(package.map(|p| {
                format!(
                    "{} {}",
                    if p.installed {
                        "已安装"
                    } else {
                        "预览安装"
                    },
                    p.name
                )
            })))
            .label(i18n::bind(package.map(|p| {
                if p.installed {
                    "已安装"
                } else {
                    "安装…"
                }
                .to_string()
            })))
            .enabled(
                state.map(move |s| ready(s) && !scripts_ui::busy(s) && !package.get().installed),
            )
            .on_press(move || {
                install.software_preview(PackageAction::Install(vec![package.get().name]))
            }),
        when(package.map(|p| p.installed), move || {
            let upgrade = upgrade.clone();
            let remove = remove.clone();
            row().class("source-package-actions").fill((
                btn("Upgrade…", move || {
                    upgrade.software_source_action(
                        vec![package.get().name],
                        arcnix_core::software::software_install::Action::Upgrade,
                    )
                })
                .enabled(state.map(|s| ready(s) && !scripts_ui::busy(s))),
                btn("Remove…", move || {
                    remove.software_source_action(
                        vec![package.get().name],
                        arcnix_core::software::software_install::Action::Remove,
                    )
                })
                .enabled(state.map(|s| ready(s) && !scripts_ui::busy(s))),
            ))
        }),
    ))
}

fn package_table(ui: Ui) -> impl Widget {
    let state = ui.state;
    col().class("software-packages").fill((
        row().class("software-table-header").fill((
            text().class("package-name").content(i18n::bind("软件包")),
            text()
                .class("package-version")
                .content(i18n::bind("Version")),
            text()
                .class("package-description")
                .content(i18n::bind("说明")),
            text().class("package-action").content(i18n::bind("操作")),
        )),
        col().class("software-package-list").fill(
            each(state.map(|s| s.software.packages.clone()))
                .key(|p| p.name.clone())
                .children(move |item| {
                    let package = item.value;
                    row().class("software-package-row").fill((
                        text()
                            .class("package-name")
                            .content(package.map(|p| p.name.clone())),
                        text().class("package-version").content(package.map(|p| {
                            if p.version.is_empty() {
                                "—".into()
                            } else {
                                p.version.clone()
                            }
                        })),
                        text()
                            .class("package-description")
                            .content(package.map(|p| p.summary.clone())),
                        package_actions(ui.clone(), package),
                    ))
                }),
        ),
        text()
            .class(state.map(|s| {
                if s.software.packages.is_empty() {
                    "software-list-empty"
                } else {
                    "hidden"
                }
                .to_string()
            }))
            .content(i18n::bind(state.map(|s| {
                if s.software.pending.is_some() {
                    "正在读取…"
                } else {
                    "暂无软件包结果。输入名称搜索，或查看已安装软件。"
                }
                .to_string()
            }))),
    ))
}

pub(super) fn software_source(s: &State) -> Source {
    if s.software.source == 1 {
        Source::Snap
    } else {
        Source::Native(
            s.software
                .environment
                .as_ref()
                .map(|e| e.manager)
                .unwrap_or(PackageManager::Unknown),
        )
    }
}
pub(crate) fn apply_server_reply(
    session: &mut SessionMut<'_>,
    serial: u64,
    result: std::result::Result<server_apps_worker::Reply, String>,
) -> Option<std::result::Result<server_apps_worker::Reply, String>> {
    if session.software.pending != Some(serial) {
        if matches!(result, Ok(server_apps_worker::Reply::SoftwarePackages(_))) {
            return None;
        }
        return app_center_ui::apply(session, serial, result);
    }
    let result = match result {
        Ok(server_apps_worker::Reply::SoftwarePackages(rows)) => Ok(PackagePage {
            rows,
            truncated: false,
            cursor: None,
        }),
        Err(e) => Err(anyhow::Error::msg(e)),
        _ => Err(anyhow::anyhow!("Invalid software query response")),
    };
    apply_packages(session.software, result);
    None
}
pub(crate) fn packages(ui: Ui) -> impl Widget {
    package_page(ui)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reloading_the_list_only_submits_reads() {
        assert!(matches!(apt_read(None), Action::PackageInstalled));
        assert!(matches!(apt_read(Some("curl".into())), Action::PackageSearch(q) if q=="curl"));
    }

    #[test]
    fn closed_worker_leaves_package_reads_retryable_and_preserves_the_view() {
        let (sender, receiver) = worker::request_channel();
        drop(receiver);
        for (read, previous, next) in [
            (PackageRead::Detect, true, true),
            (PackageRead::Search, true, false),
            (PackageRead::Installed, false, true),
        ] {
            let mut state = State::new(AppConfig::default(), String::new(), String::new());
            state.connected = true;
            state.software.source = 1;
            state.server_apps.applications.snap = true;
            state.software.installed_view = previous;
            let action = read.action(software_source(&state), "curl").unwrap();
            let Err(TrySendError::Disconnected(message)) = sender.send(Request {
                epoch: 1,
                serial: 7,
                action,
            }) else {
                panic!("Expected a rejected worker request");
            };
            read.submitted(&mut state.software, Err(message));
            assert!(ready(&state));
            assert_eq!(state.software.error, message);
            assert!(state.software.status.is_empty());
            assert_eq!(state.software.installed_view, previous);
            assert_eq!(software_source(&state), Source::Snap);

            read.submitted(&mut state.software, Ok(8));
            assert_eq!(state.software.pending, Some(8));
            assert!(!ready(&state));
            assert!(state.software.error.is_empty());
            assert_eq!(state.software.installed_view, next);
        }
    }

    #[test]
    fn queries_match_the_source_and_only_search_uses_the_trimmed_input() {
        let apt = Source::Native(PackageManager::Apt);
        assert!(matches!(
            PackageRead::Detect.action(apt, ""),
            Ok(Action::PackageDetect)
        ));
        assert!(PackageRead::Search.action(apt, "  ").is_err());
        assert!(
            matches!(PackageRead::Search.action(apt, " curl "), Ok(Action::PackageSearch(query)) if query == "curl")
        );
        assert!(matches!(
            PackageRead::Installed.action(apt, "curl"),
            Ok(Action::PackageInstalled)
        ));
        for origin in [Source::Snap, Source::Native(PackageManager::Dnf)] {
            for (read, expected) in [
                (PackageRead::Search, Some("curl")),
                (PackageRead::Installed, None),
            ] {
                assert!(matches!(read.action(origin, " curl "),
                    Ok(Action::ServerApps(server_apps_worker::Action::SoftwareQuery { source, query }))
                    if source == origin && query.as_deref() == expected));
            }
        }
    }
}
