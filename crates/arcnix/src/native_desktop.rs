//! Opt-in Windows desktop. The same logical rectangles drive Apace and the
//! physical child-window region. Parked sessions keep their child views hidden.
use std::task::{Wake, Waker};

use WorkspacePage::{AppCenter, Files, Monitor, PgAdmin, Settings};
use glory::apace::shell::{Shell, WindowApp, WindowAttributes};
use glory::style::Length::Px;
use glory::style::Style;
use native_viewport::{BoxPx, Viewport};
use wingy::event::{ElementState, MouseButton, WindowEvent};
use wingy::window::Window;

use super::*;

thread_local! {
    static ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn active() -> bool {
    ACTIVE.get()
}

const APPS: [WorkspacePage; 5] = [Files(0), Monitor, PgAdmin, Settings, AppCenter];
type Frames = [Rect; APPS.len()];
const SIDEBAR: f64 = 208.;
const DOCK: f64 = 76.;
const TITLE: f64 = 44.;
const GRIP: f64 = 18.;
const MENU: Rect = Rect {
    x: SIDEBAR + 16.,
    y: 20.,
    w: 256.,
    h: 300.,
};

pub(super) fn window() -> std::result::Result<WindowApp, Box<dyn std::error::Error>> {
    use glory::apace::assets::{Bytes, LoadConfig, Loader, Url};
    let package = arcnix_core::desktop::desktop_theme::BUNDLED_WALLPAPERS
        .iter()
        .filter(|(name, _)| *name == "tide-dark")
        .map(|(name, bytes)| (format!("/{name}.webp"), Bytes::from_static(bytes)))
        .collect();
    let loader = Loader::new(LoadConfig {
        package,
        ..Default::default()
    })?;
    Ok(WindowApp::with_config(glory::apace::Config {
        base_url: Url::parse("asset://app/")?,
        provider: Some(Arc::new(loader)),
        // The sole packaged 3840 × 2160 RGBA wallpaper needs 31.64 MiB.
        resources: glory::apace::assets::ResourceLimits {
            image_decoded_bytes: 32 * 1024 * 1024,
            image_cache_bytes: 32 * 1024 * 1024,
            ..Default::default()
        },
        ..Default::default()
    }))
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}
impl Rect {
    fn fit(mut self, area: Self) -> Self {
        self.w = self.w.max(320.).min(area.w);
        self.h = self.h.max(200.).min(area.h);
        self.x = self.x.clamp(area.x, area.x + (area.w - self.w).max(0.));
        self.y = self.y.clamp(area.y, area.y + (area.h - self.h).max(0.));
        self
    }
    fn contains(self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
    fn pixels(self, scale: f64) -> BoxPx {
        let px = |v: f64| (v * scale).round() as i32;
        BoxPx {
            left: px(self.x),
            top: px(self.y),
            right: px(self.x + self.w),
            bottom: px(self.y + self.h),
        }
    }
    fn style(self) -> Style {
        Style::new()
            .left(Px(self.x))
            .top(Px(self.y))
            .width(Px(self.w))
            .height(Px(self.h))
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Layout {
    area: Rect,
    scale: f64,
    frames: Frames,
    menu: bool,
}
impl Layout {
    fn new() -> Self {
        Self {
            area: Rect {
                x: SIDEBAR,
                y: 0.,
                w: 1072.,
                h: 724.,
            },
            scale: 1.,
            menu: false,
            frames: [
                Rect {
                    x: 246.,
                    y: 58.,
                    w: 540.,
                    h: 418.,
                },
                Rect {
                    x: 556.,
                    y: 188.,
                    w: 680.,
                    h: 570.,
                },
                Rect {
                    x: 292.,
                    y: 90.,
                    w: 820.,
                    h: 550.,
                },
                Rect {
                    x: 400.,
                    y: 104.,
                    w: 748.,
                    h: 606.,
                },
                Rect {
                    x: 298.,
                    y: 78.,
                    w: 638.,
                    h: 496.,
                },
            ],
        }
    }
    fn rect(&self, index: usize) -> Rect {
        self.frames[index].fit(self.area)
    }
    fn viewport(&self, epoch: u64, stack: &[WorkspacePage]) -> Option<Viewport> {
        let at = stack.iter().position(|p| *p == PgAdmin)?;
        let mut body = self.rect(2);
        body.y += TITLE;
        body.h -= TITLE + GRIP;
        if body.h <= 0. || body.w <= 0. {
            return None;
        }
        Some(Viewport {
            epoch,
            area: Some(body.pixels(self.scale)),
            frame: Some(self.area.pixels(self.scale)),
            clip: stack[at + 1..]
                .iter()
                .filter_map(index)
                .map(|i| self.rect(i).pixels(self.scale))
                .chain(self.menu.then(|| MENU.pixels(self.scale)))
                .collect(),
            menu_slot: None,
            command_center: None,
            title_colors: None,
        })
    }
}
fn index(page: &WorkspacePage) -> Option<usize> {
    APPS.iter().position(|p| p == page)
}

struct Drag {
    index: usize,
    start: (f64, f64),
    original: Rect,
    resize: bool,
}
impl Drag {
    fn update(&self, x: f64, y: f64, area: Rect) -> Rect {
        let mut r = self.original;
        let (dx, dy) = (x - self.start.0, y - self.start.1);
        if self.resize {
            r.w = (r.w + dx).max(320.).min(area.x + area.w - r.x);
            r.h = (r.h + dy).max(200.).min(area.y + area.h - r.y);
        } else {
            r.x += dx;
            r.y += dy;
        }
        r.fit(area)
    }
}

struct Signal(async_channel::Sender<()>);
impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        let _ = self.0.try_send(());
    }
}

struct Desktop {
    ui: Ui,
    layout: Cage<Layout>,
    drag: Option<Drag>,
    epoch: Option<u64>,
    hosts: HashMap<u64, pgadmin_native::Host>,
    parked: HashMap<u64, Frames>,
    theme_initialized: bool,
    wake: Waker,
}

impl Desktop {
    fn sync(&mut self, window: &dyn Window) {
        let state = self.ui.state;
        let epoch = state.with(|s| s.connected.then_some(s.epoch));
        if self.epoch != epoch {
            self.drag = None;
            if let Some(old) = self.epoch {
                self.parked.insert(old, self.layout.get().frames);
                if let Some(host) = self.hosts.get_mut(&old) {
                    host.hide();
                }
            }
            self.epoch = epoch;
            let frames = epoch
                .and_then(|id| self.parked.remove(&id))
                .unwrap_or_else(|| Layout::new().frames);
            self.layout.revise(|l| {
                l.frames = frames;
                l.menu = false;
            });
        }
        if !self.hosts.is_empty() || !self.parked.is_empty() {
            state.with(|s| {
                let live = |id| {
                    epoch == Some(id)
                        || s.parked
                            .values()
                            .any(|session| session.connected && session.epoch == id)
                };
                self.hosts.retain(|&id, _| live(id));
                self.parked.retain(|&id, _| live(id));
            });
        }
        let Some(epoch) = epoch else { return };
        if state.with(|s| s.pgadmin.url().is_none()) {
            self.hosts.remove(&epoch);
            return;
        }
        let port = state.with(|s| {
            self.layout
                .get()
                .viewport(epoch, s.workbench.stacking_order())
        });
        if state.with(|s| s.pgadmin.viewport != port) {
            state.revise(|s| s.pgadmin.viewport = port);
        }
        self.hosts
            .entry(epoch)
            .or_insert_with(|| pgadmin_native::Host::new(self.ui.clone(), Some(self.wake.clone())))
            .poll(&window);
    }
    fn event(&mut self, window: &dyn Window, event: &WindowEvent) {
        let theme = match event {
            WindowEvent::ThemeChanged(theme) => Some(*theme),
            _ if !self.theme_initialized => window.theme(),
            _ => None,
        };
        self.theme_initialized = true;
        if let Some(theme) = theme {
            let dark = theme == wingy::window::Theme::Dark;
            if self.ui.state.with(|s| s.system_dark != dark) {
                self.ui.state.revise(|s| s.system_dark = dark);
            }
        }
        let scale = window.scale_factor();
        let size = window.surface_size().to_logical::<f64>(scale);
        let area = Rect {
            x: SIDEBAR,
            y: 0.,
            w: (size.width - SIDEBAR).max(0.),
            h: (size.height - DOCK).max(0.),
        };
        if self.layout.with(|l| l.area != area || l.scale != scale) {
            self.drag = None;
            self.layout.revise(|l| {
                l.area = area;
                l.scale = scale;
            });
        }
        let ui = &self.ui;
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                self.hosts.clear();
                return;
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.logical_key == wingy::keyboard::NamedKey::Escape
                    && self.layout.get().menu =>
            {
                self.layout.revise(|l| l.menu = false);
                window.request_redraw();
            }
            WindowEvent::Focused(false)
            | WindowEvent::PointerButton {
                state: ElementState::Released,
                ..
            } => self.drag = None,
            WindowEvent::PointerButton {
                position,
                button,
                primary: true,
                ..
            } if button.clone().mouse_button() == Some(MouseButton::Left) => {
                let (x, y) = (position.x / scale, position.y / scale);
                if let Some(host) = self.epoch.and_then(|id| self.hosts.get(&id)) {
                    host.focus_parent();
                }
                let layout = self.layout.get();
                if layout.menu {
                    if MENU.contains(x, y) {
                        return;
                    }
                    if y < area.h || x < SIDEBAR {
                        self.layout.revise(|l| l.menu = false);
                    }
                }
                let hit = ui.state.with(|s| {
                    if !server_desktop::visible(s) || s.dialog.is_some() || s.fingerprint.is_some()
                    {
                        return None;
                    }
                    s.workbench
                        .stacking_order()
                        .iter()
                        .rev()
                        .filter_map(index)
                        .find(|&i| layout.rect(i).contains(x, y))
                });
                if let Some(i) = hit {
                    let r = layout.rect(i);
                    if ui.state.with(|s| s.workspace_page != APPS[i]) {
                        ui.focus_desktop_app(APPS[i]);
                    }
                    let resizing = x >= r.x + r.w - GRIP && y >= r.y + r.h - GRIP;
                    if resizing || (y < r.y + TITLE && x < r.x + r.w - 100.) {
                        self.drag = Some(Drag {
                            index: i,
                            start: (x, y),
                            original: r,
                            resize: resizing,
                        });
                    }
                }
            }
            WindowEvent::PointerMoved {
                position,
                primary: true,
                ..
            } => {
                if let Some(d) = &self.drag {
                    let next = d.update(position.x / scale, position.y / scale, area);
                    self.layout.revise(|l| l.frames[d.index] = next);
                    window.request_redraw();
                }
            }
            _ => {}
        }
        if matches!(
            event,
            WindowEvent::RedrawRequested
                | WindowEvent::SurfaceResized(_)
                | WindowEvent::ScaleFactorChanged { .. }
        ) {
            self.sync(window);
        }
    }
}

pub(super) fn run(
    mut window: WindowApp,
    ui: Ui,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    ACTIVE.set(true);
    let layout = ui.scope.cage(Layout::new());
    let (tx, rx) = async_channel::bounded(1);
    let renderer = window.renderer().clone();
    renderer.set_css(include_str!("native_desktop.css"));
    ui.scope.spawn(async move {
        while rx.recv().await.is_ok() {
            renderer.invalidate();
        }
    })?;
    window.mount(screen(ui.clone(), layout))?;
    let mut desktop = Desktop {
        ui,
        layout,
        drag: None,
        epoch: None,
        hosts: HashMap::new(),
        parked: HashMap::new(),
        theme_initialized: false,
        wake: Waker::from(Arc::new(Signal(tx))),
    };
    window.on_window_event(move |window, event| desktop.event(window, event));
    let mut shell = Shell::new()?;
    shell.add_window(
        window,
        WindowAttributes::default()
            .with_title("Arcnix · Native Desktop")
            .with_surface_size(wingy::dpi::LogicalSize::new(1280., 800.))
            .with_min_surface_size(wingy::dpi::LogicalSize::new(820., 520.)),
    );
    shell.run()?;
    Ok(())
}

fn action(label: &'static str, mut f: impl FnMut() + 'static) -> impl Widget {
    button().label(i18n::bind(label)).on(activate, move |_| f())
}

fn visible_profiles<'a>(
    config: &'a AppConfig,
    query: &'a str,
) -> impl Iterator<Item = &'a ServerProfile> {
    let query = query.trim();
    config.available_servers().filter(move |profile| {
        if query.is_empty() {
            return true;
        }
        let group = profile
            .group_id
            .as_ref()
            .and_then(|id| config.groups.iter().find(|g| &g.id == id))
            .map_or("", |g| g.name.as_str());
        arcnix_core::config::server_labels::matches(profile, group, query)
    })
}

fn screen(ui: Ui, layout: Cage<Layout>) -> impl Widget {
    let state = ui.state;
    let local = ui.clone();
    let connect = ui.clone();
    let disconnect = ui.clone();
    let add = ui.clone();
    let manage = ui.clone();
    let settings = ui.clone();
    let manager = ui.clone();
    let prefs = ui.clone();
    let sessions = state.map(|s| {
        visible_profiles(&s.config, &s.search)
            .map(|p| (p.id.clone(), p.name.clone(), s.server_connection(&p.id).0))
            .collect::<Vec<_>>()
    });
    let dock = ui.clone();
    let windows = ui.clone();
    col()
        .class(state.map(|s| {
            if s.config.settings.theme.is_dark(s.system_dark) {
                "native dark"
            } else {
                "native"
            }
            .to_owned()
        }))
        .fill((
            glory::ui::image()
                .class("wallpaper")
                .source("asset://app/tide-dark.webp")
                .decorative(),
            col().class("rail").fill((
                text().class("brand").content("Arcnix"),
                action("This computer", move || {
                    local.enter_local_desktop(local_desktop::Target::Native)
                }),
                row().class("rail-row").fill((
                    text().class("title").content(i18n::bind("服务器")),
                    action("添加服务器", move || servers::new_server(&add)),
                )),
                row().class("rail-row").fill((
                    text().class("section").content(i18n::bind("搜索")),
                    servers::search_input(state),
                )),
                when(
                    state.map(|s| visible_profiles(&s.config, &s.search).next().is_none()),
                    || {
                        text()
                            .class("section")
                            .content(i18n::bind("未找到匹配的服务器或分组"))
                    },
                ),
                col()
                    .class("servers")
                    .fill(each(sessions).key(|p| p.0.clone()).children(move |item| {
                        let value = item.value;
                        let ui = connect.clone();
                        let edit = ui.clone();
                        row().class("rail-row").fill((
                            button()
                                .class(value.map(|p| {
                                    if p.2 { "profile online" } else { "profile" }.to_owned()
                                }))
                                .label(value.map(|p| p.1.clone()))
                                .on(activate, move |_| {
                                    if ui.activate_server(value.get().0) {
                                        ui.open_workbench(server_desktop::Tab::Desktop);
                                    }
                                }),
                            action("编辑", move || {
                                servers::edit_server(&edit, &value.get().0)
                            }),
                        ))
                    })),
                row().class("rail-row rail-tools").fill((
                    action("管理", move || manage.open_dialog(Dialog::NativeServers)),
                    action("设置", move || {
                        if settings.state.with(server_desktop::visible) {
                            settings.open_desktop_app(Settings);
                        } else {
                            settings.open_dialog(Dialog::NativePreferences);
                        }
                    }),
                )),
                text()
                    .class("notice")
                    .content(state.map(|s| s.notice.clone())),
                when(state.map(|s| s.connected || s.connecting), move || {
                    let ui = disconnect.clone();
                    action("断开连接", move || ui.disconnect())
                }),
            )),
            when(state.map(server_desktop::visible), move || {
                let ui = windows.clone();
                let launch = dock.clone();
                let menu = dock.clone();
                fragment((
                    frame(ui.clone(), layout, 0, files(ui.clone())),
                    frame(ui.clone(), layout, 1, monitor(ui.clone())),
                    frame(ui.clone(), layout, 2, pgadmin_ui::page(ui.clone())),
                    when(state.map(|s| s.workbench.window_visible(Settings)), {
                        let ui = ui.clone();
                        move || frame(ui.clone(), layout, 3, preferences(ui.clone()))
                    }),
                    when(
                        state.map(|s| {
                            s.local_desktop.is_none() && s.workbench.window_visible(AppCenter)
                        }),
                        move || frame(ui.clone(), layout, 4, software::native_packages(ui.clone())),
                    ),
                    when(layout.map(|l| l.menu), move || {
                        let ui = menu.clone();
                        col().class("app-menu").style(MENU.style()).fill((
                            text()
                                .class("title")
                                .content(state.map(server_desktop::selected_name)),
                            launchers(ui, layout, true),
                        ))
                    }),
                    row().class("dock").fill((
                        action("Menu", move || layout.revise(|l| l.menu = !l.menu)),
                        launchers(launch, layout, false),
                    )),
                ))
            })
            .otherwise(|| {
                col().class("welcome").fill((
                    text().class("heading").content("Arcnix Desktop"),
                    text().content(i18n::bind("选择服务器，或在本机体验 Arcnix 桌面。")),
                ))
            }),
            when(
                state.map(|s| s.dialog == Some(Dialog::NativeServers)),
                move || server_manager(manager.clone()),
            ),
            when(
                state.map(|s| s.dialog == Some(Dialog::NativePreferences)),
                move || {
                    let close = prefs.clone();
                    modal(
                        prefs.clone(),
                        "Settings",
                        preferences(prefs.clone()),
                        action("关闭", move || close.close_dialog()),
                    )
                },
            ),
            servers::dialogs(ui.clone()),
            configuration_backup_ui::dialogs(ui.clone()),
            updates_ui::dialog(ui.clone()),
            software_install_ui::dialogs(ui.clone()),
            scripts_ui::dialogs(ui.clone()),
            fragment((
                operations::dialogs(ui.clone()),
                resource_ports_ui::dialog(ui.clone()),
                process_details_ui::dialog(ui.clone()),
            )),
            fingerprint_dialog(ui),
        ))
}

fn server_manager(ui: Ui) -> impl Widget {
    let state = ui.state;
    let create = ui.clone();
    let import = ui.clone();
    let groups = ui.clone();
    let servers = ui.clone();
    let rows = state.map(|s| {
        s.config
            .available_servers()
            .map(|p| {
                let group = s
                    .config
                    .groups
                    .iter()
                    .find(|g| Some(&g.id) == p.group_id.as_ref());
                let name =
                    group.map_or_else(|| p.name.clone(), |g| format!("{} / {}", g.name, p.name));
                (p.id.clone(), name)
            })
            .collect::<Vec<_>>()
    });
    modal(
        ui.clone(),
        "服务器管理工作台",
        col().class("form-stack").fill((
            row().class("toolbar").fill((
                action("新建分组", move || servers::new_group(&create)),
                action("导入 SSH 配置", move || {
                    import.open_dialog(Dialog::Import)
                }),
            )),
            text().class("caption").content(i18n::bind("服务器分组")),
            each(state.map(|s| s.config.groups.clone()))
                .key(|g| g.id.clone())
                .children(move |item| {
                    let group = item.value;
                    let edit = groups.clone();
                    let dissolve = groups.clone();
                    row().class("manage-row").fill((
                        text().class("title").content(group.map(|g| g.name.clone())),
                        action("重命名", move || {
                            let g = group.get();
                            state.revise(|s| s.group_name = g.name);
                            edit.open_dialog(Dialog::Group { id: Some(g.id) });
                        }),
                        action("解散分组", move || {
                            dissolve.open_dialog(Dialog::DissolveGroup(group.get().id))
                        }),
                    ))
                }),
            text().class("caption").content(i18n::bind("服务器")),
            each(rows).key(|p| p.0.clone()).children(move |item| {
                let profile = item.value;
                let edit = servers.clone();
                let remove = servers.clone();
                row().class("manage-row").fill((
                    text().class("title").content(profile.map(|p| p.1.clone())),
                    action("编辑", move || {
                        servers::edit_server(&edit, &profile.get().0)
                    }),
                    action("删除", move || {
                        remove.open_dialog(Dialog::DeleteServer(profile.get().0))
                    }),
                ))
            }),
        )),
        action("关闭", move || ui.close_dialog()),
    )
}

fn available_launchers(s: &State) -> Vec<WorkspacePage> {
    let available = server_desktop::available_apps(s);
    APPS.into_iter()
        .filter(|page| available.contains(page))
        .collect()
}

fn launchers(ui: Ui, layout: Cage<Layout>, menu: bool) -> impl Widget {
    let apps = ui.state.map(available_launchers).with_partial_eq();
    each(apps).key(index).children(move |item| {
        let page = item.value.get();
        let ui = ui.clone();
        button()
            .class(ui.state.map(move |s| {
                if !menu && s.workbench.window_visible(page) {
                    "running"
                } else {
                    "launcher"
                }
                .to_owned()
            }))
            .label(i18n::bind(server_desktop::app_label(page)))
            .on(activate, move |_| {
                layout.revise(|l| l.menu = false);
                ui.open_desktop_app(page);
            })
    })
}

fn frame(ui: Ui, layout: Cage<Layout>, i: usize, content: impl Widget + 'static) -> impl Widget {
    let page = APPS[i];
    let state = ui.state;
    let minimize = ui.clone();
    col()
        .class(state.map(move |s| {
            let mut stack = s
                .workbench
                .stacking_order()
                .iter()
                .filter(|p| APPS.contains(p));
            match stack.position(|p| *p == page) {
                None => "hidden".into(),
                Some(z) => format!(
                    "frame layer-{z} {}",
                    if s.workspace_page == page {
                        "selected"
                    } else {
                        ""
                    }
                ),
            }
        }))
        .style(layout.map(move |l| l.rect(i).style()))
        .fill((
            row().class("bar").fill((
                text()
                    .class("title")
                    .content(i18n::bind(server_desktop::app_label(page))),
                action("−", move || {
                    minimize.focus_desktop_app(page);
                    minimize.minimize_desktop_window();
                }),
                action("×", move || ui.close_desktop_launcher(page)),
            )),
            col().class("body").fill(content),
            text().class("grip").content("◢"),
        ))
}

fn preference<T: Copy + PartialEq + 'static, L: Into<String>, const N: usize>(
    ui: &Ui,
    label: &'static str,
    choices: [(T, L); N],
    current: fn(&AppSettings) -> T,
    apply: fn(&Ui, T),
) -> impl Widget + use<T, L, N> {
    let buttons = choices
        .into_iter()
        .map(|(value, name)| {
            let ui = ui.clone();
            button()
                .class(ui.state.map(move |s| {
                    if current(&s.config.settings) == value {
                        "chosen"
                    } else {
                        "option"
                    }
                    .to_owned()
                }))
                .label(i18n::bind(name.into()))
                .on(activate, move |_| {
                    if ui.state.with(|s| current(&s.config.settings) != value) {
                        apply(&ui, value);
                    }
                })
        })
        .collect::<Vec<_>>();
    col().class("preference").fill((
        text().class("caption").content(i18n::bind(label)),
        row().class("options").fill(buttons),
    ))
}

fn preferences(ui: Ui) -> impl Widget {
    use navigation::SettingsSection as Tab;
    let state = ui.state;
    let tabs = Tab::ALL
        .into_iter()
        .map(|tab| {
            let choose = ui.clone();
            button()
                .class(state.map(move |s| {
                    if s.settings_section == tab {
                        "context-link active"
                    } else {
                        "context-link"
                    }
                    .to_owned()
                }))
                .label(i18n::bind(tab.label()))
                .on(activate, move |_| {
                    state.revise(|s| s.settings_section = tab);
                    if tab == Tab::Assistant {
                        choose.check_ai_key();
                    }
                })
        })
        .collect::<Vec<_>>();
    col().class("native-settings").fill((
        row().class("context-links").fill(tabs),
        text()
            .class("form-error")
            .content(state.map(|s| s.settings.error.clone())),
        each(state.map(|s| vec![s.settings_section]))
            .key(|tab| *tab as u8)
            .children(move |item| {
                let body = match item.value.get() {
                    Tab::General => fragment(general_preferences(ui.clone())),
                    Tab::Files => {
                        fragment((hidden_preference(&ui), preferences_ui::display(ui.clone())))
                    }
                    Tab::Transfers => fragment(preferences_ui::transfers(ui.clone())),
                    Tab::Monitoring => fragment(refresh_preference(&ui)),
                    Tab::Connection => fragment(preferences_ui::connection(ui.clone())),
                    Tab::Logging => fragment(preferences_ui::logging(ui.clone())),
                    Tab::Assistant => fragment(assistant_ui::panel(ui.clone())),
                    Tab::Updates => fragment(updates_ui::panel(ui.clone())),
                    Tab::About => fragment(settings::about(ui.clone(), false)),
                };
                col().class("settings-page").fill(body)
            }),
    ))
}

fn hidden_preference(ui: &Ui) -> impl Widget + use<> {
    preference(
        ui,
        "Show hidden files",
        [(false, "Off"), (true, "On")],
        |s| s.show_hidden_files,
        Ui::change_hidden_files,
    )
}

fn refresh_preference(ui: &Ui) -> impl Widget + use<> {
    col().class("preference").fill((
        preference(
            ui,
            "Resource refresh interval",
            AppSettings::RESOURCE_INTERVALS.map(|n| (n, format!("Every {n} seconds"))),
            |s| s.resource_interval_seconds,
            Ui::change_resource_interval,
        ),
        text().class("count").content(i18n::bind(
            "Default resource refresh interval for server desktops.",
        )),
    ))
}

fn general_preferences(ui: Ui) -> impl Widget {
    col().class("preferences").fill((
        text()
            .class("pref-heading")
            .content(i18n::bind("Application settings")),
        preference(
            &ui,
            "Language",
            [
                (None, "Follow system"),
                (Some(Language::English), "English"),
                (Some(Language::SimplifiedChinese), "简体中文"),
            ],
            |s| s.language,
            Ui::change_language,
        ),
        preference(
            &ui,
            "Theme",
            [
                (Theme::System, "Follow system"),
                (Theme::Light, "Light"),
                (Theme::Dark, "Dark"),
            ],
            |s| s.theme,
            Ui::change_theme,
        ),
        preference(
            &ui,
            "Debug mode",
            [(false, "Off"), (true, "On")],
            |s| s.debug_mode,
            Ui::change_debug_mode,
        ),
        configuration_backup_ui::panel(ui.clone()),
    ))
}

fn visible_files(entries: &[FileEntry], show_hidden: bool) -> impl Iterator<Item = &FileEntry> {
    entries
        .iter()
        .filter(move |entry| show_hidden || !entry.is_hidden())
}

fn files(ui: Ui) -> impl Widget {
    widget(move |scope| {
        let ui = ui.clone();
        let offset = scope.cage(0usize);
        const PAGE: usize = 100;
        let state = ui.state;
        let total = state
            .map(|s| {
                if s.config.settings.show_hidden_files {
                    s.remote.len()
                } else {
                    visible_files(&s.remote, false).count()
                }
            })
            .with_partial_eq();
        let start = scope.bond(move || {
            offset
                .get()
                .min(total.get().saturating_sub(1) / PAGE * PAGE)
        });
        let entries = scope.bond(move || {
            state.with(|s| {
                visible_files(&s.remote, s.config.settings.show_hidden_files)
                    .skip(start.get())
                    .take(PAGE)
                    .cloned()
                    .collect::<Vec<_>>()
            })
        });
        let count = scope.bond(move || {
            let first = start.get();
            let len = total.get();
            format!(
                "{}–{} / {}",
                (first + 1).min(len),
                (first + PAGE).min(len),
                len
            )
        });

        let up = ui.clone();
        let refresh = ui.clone();
        col()
            .class("files")
            .fill((
                row().class("toolbar").fill((
                    action("↑", move || {
                        let target = state.with(|s| {
                            if s.local_desktop.is_some() {
                                Path::new(&s.remote_path).parent().map(local_display)
                            } else {
                                desktop_file_picker::parent(&s.remote_path)
                            }
                        });
                        if let Some(path) = target {
                            offset.revise(|o| *o = 0);
                            file_browser::navigate(&up, true, path);
                        }
                    }),
                    action("刷新", move || refresh.refresh(true)),
                    text().content(state.map(|s| s.remote_path.clone())),
                )),
                col().class("listing").fill(
                    each(entries)
                        .key(|entry| entry.path.clone())
                        .children(move |item| {
                            let entry = item.value;
                            let ui = ui.clone();
                            button()
                                .class("file")
                                .enabled(entry.map(|f| f.is_dir))
                                .label(entry.map(|f| {
                                    if f.is_dir {
                                        format!("›  {}", f.name)
                                    } else {
                                        f.name.clone()
                                    }
                                }))
                                .on(activate, move |_| {
                                    let f = entry.get();
                                    if f.is_dir {
                                        offset.revise(|o| *o = 0);
                                        file_browser::navigate(&ui, true, f.path);
                                    }
                                })
                        }),
                ),
                row().class("toolbar count").fill((
                    action("‹", move || {
                        let previous = start.get().saturating_sub(PAGE);
                        offset.revise(|o| *o = previous)
                    }),
                    text().content(count),
                    action("›", move || {
                        let next = start.get() + PAGE;
                        if next < total.get() {
                            offset.revise(|o| *o = next);
                        }
                    }),
                )),
            ))
            .show_in(scope)
    })
}

fn monitor(ui: Ui) -> impl Widget {
    use monitor_ui::Section;
    let state = ui.state;
    let tabs = Section::ALL
        .into_iter()
        .map(|tab| {
            let choose = ui.clone();
            when(
                state.map(move |s| s.local_desktop.is_none() || tab.samples_metrics()),
                move || {
                    let choose = choose.clone();
                    button()
                        .class(state.map(move |s| {
                            if s.metrics.section == tab {
                                "context-link active"
                            } else {
                                "context-link"
                            }
                            .to_owned()
                        }))
                        .label(i18n::bind(tab.label()))
                        .on(activate, move |_| choose.monitor_select(tab))
                },
            )
        })
        .collect::<Vec<_>>();
    col().class("native-settings").fill((
        row().class("context-links").fill(tabs),
        each(state.map(|s| vec![s.metrics.section]))
            .key(|section| *section as u8)
            .children(move |item| {
                let section = item.value.get();
                if section == Section::Overview {
                    fragment(monitor_overview(ui.clone()))
                } else {
                    fragment(
                        col().class("native-detail").fill((
                            row()
                                .class("script-actions")
                                .fill(monitor_ui::window_tools(ui.clone())),
                            monitor_ui::section_content(ui.clone(), section),
                        )),
                    )
                }
            }),
    ))
}

fn monitor_overview(ui: Ui) -> impl Widget {
    let state = ui.state;
    col().class("monitor").fill((
        text().class("stat").content(state.map(|s| {
            s.metrics
                .usage
                .as_ref()
                .and_then(|u| u.cpu_percent)
                .map_or_else(|| "CPU   —".into(), |n| format!("CPU   {n:.1}%"))
        })),
        text().class("stat").content(state.map(|s| {
            s.metrics
                .usage
                .as_ref()
                .and_then(|u| u.snapshot.memory.as_ref())
                .map_or_else(
                    || "RAM   —".into(),
                    |m| {
                        format!(
                            "RAM   {:.1}%     {:.1} / {:.1} GiB",
                            m.used_percent,
                            m.used_bytes as f64 / 1073741824.,
                            m.total_bytes as f64 / 1073741824.
                        )
                    },
                )
        })),
        text().class("stat").content(state.map(|s| {
            let usage = s.metrics.usage.as_ref();
            let rx = usage.and_then(|u| u.receive_bytes_per_second);
            let tx = usage.and_then(|u| u.transmit_bytes_per_second);
            if rx.is_none() && tx.is_none() {
                return i18n::translate("等待下一次采样");
            }
            format!("↓ {}   ↑ {}", monitor_ui::rate(rx), monitor_ui::rate(tx))
        })),
        text().class("title").content(i18n::bind("磁盘")),
        col().class("volumes").fill(
            each(state.map(|s| {
                s.metrics
                    .usage
                    .iter()
                    .flat_map(|u| &u.snapshot.disks)
                    .enumerate()
                    .map(|(index, d)| {
                        (index, {
                            format!(
                                "{}    {} / {}",
                                d.mount,
                                size(d.used_bytes),
                                size(d.total_bytes)
                            )
                        })
                    })
                    .collect::<Vec<_>>()
            }))
            .key(|line| line.0)
            .children(|item| text().content(item.value.map(|line| line.1.clone()))),
        ),
        action("刷新资源数值", move || ui.metrics_refresh()),
        text().content(state.map(|s| s.metrics.updated.clone())),
        text()
            .class("form-error")
            .content(state.map(|s| s.metrics.error.clone())),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_search_combines_group_host_and_labels_without_changing_profiles() {
        let mut config = AppConfig::default();
        config.groups.push(arcnix_core::config::model::ServerGroup {
            id: "g".into(),
            name: "West".into(),
        });
        config.servers.push(ServerProfile {
            host: "db.example".into(),
            group_id: Some("g".into()),
            tags: vec!["primary".into()],
            ..Default::default()
        });
        config.servers.push(ServerProfile {
            host: "web.example".into(),
            ..Default::default()
        });
        let hosts = |query: &str| {
            visible_profiles(&config, query)
                .map(|p| p.host.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(hosts("  WEST db primary "), ["db.example"]);
        assert!(hosts("west web").is_empty());
        assert_eq!(hosts("  "), ["db.example", "web.example"]);
    }

    #[test]
    fn file_visibility_filters_before_paging_on_both_platforms() {
        let files = (0..103)
            .map(|n| FileEntry {
                name: if n == 0 {
                    ".config".into()
                } else {
                    format!("file{n}")
                },
                hidden_attribute: n == 95,
                path: n.to_string(),
                is_dir: true,
                is_symlink: false,
                size: 0,
                modified: None,
                permissions: None,
            })
            .collect::<Vec<_>>();
        assert_eq!(visible_files(&files, true).count(), 103);
        assert_eq!(visible_files(&files, false).count(), 101);
        assert_eq!(
            visible_files(&files, false).nth(100).unwrap().name,
            "file102"
        );
    }

    #[test]
    fn local_sessions_keep_settings_but_hide_server_package_management() {
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        assert_eq!(available_launchers(&state), APPS);
        state.local_desktop = Some(local_desktop::Target::Native);
        let apps = available_launchers(&state);
        assert!(apps.contains(&Settings));
        assert!(!apps.contains(&AppCenter));
    }

    #[test]
    fn settings_occlude_html_only_while_in_front() {
        let layout = Layout::new();
        let front = layout.viewport(1, &[PgAdmin, Settings]).unwrap();
        assert_eq!(
            front.clip,
            vec![layout.rect(index(&Settings).unwrap()).pixels(1.)]
        );
        assert!(
            layout
                .viewport(1, &[Settings, PgAdmin])
                .unwrap()
                .clip
                .is_empty()
        );
    }

    #[test]
    fn only_front_windows_cut_the_web_surface() {
        let mut layout = Layout::new();
        for scale in [1., 1.25, 1.5, 2.] {
            layout.scale = scale;
            let v = layout.viewport(17, &[Monitor, PgAdmin, Files(0)]).unwrap();
            assert_eq!(v.epoch, 17);
            assert_eq!(v.clip, vec![layout.rect(0).pixels(scale)]);
            let body = v.area.unwrap();
            assert_eq!(body.top, (134. * scale).round() as i32);
            assert_eq!(body.bottom, (622. * scale).round() as i32);
            assert!(
                v.visible_rects()
                    .iter()
                    .all(|rect| rect.intersect(v.clip[0]).is_none())
            );
            assert!(
                layout
                    .viewport(18, &[Monitor, Files(0), PgAdmin])
                    .unwrap()
                    .clip
                    .is_empty()
            );
        }
        assert!(layout.viewport(19, &[Monitor, Files(0)]).is_none());
    }

    #[test]
    fn resize_and_move_keep_controls_reachable() {
        let layout = Layout::new();
        let original = layout.rect(0);
        let mut gesture = Drag {
            index: 0,
            original,
            start: (250., 80.),
            resize: false,
        };
        let moved = gesture.update(-500., -200., layout.area);
        assert_eq!((moved.x, moved.y), (SIDEBAR, 0.));
        assert_eq!(moved.w, original.w);
        gesture.resize = true;
        let grown = gesture.update(3000., 3000., layout.area);
        assert_eq!(grown.x, original.x);
        assert_eq!(grown.x + grown.w, layout.area.x + layout.area.w);
        assert_eq!(grown.y + grown.h, layout.area.h);
        let small = gesture.update(-1000., -1000., layout.area);
        assert_eq!((small.w, small.h), (320., 200.));
    }

    #[test]
    fn menu_cuts_even_the_top_web_surface() {
        let mut layout = Layout::new();
        layout.menu = true;
        let port = layout.viewport(1, &[PgAdmin]).unwrap();
        assert_eq!(port.clip, vec![MENU.pixels(1.)]);
        assert!(port.area.unwrap().intersect(port.clip[0]).is_some());
    }

    #[test]
    fn zero_area_on_minimize_hides_the_child() {
        let mut layout = Layout::new();
        layout.area.w = 0.;
        layout.area.h = 0.;
        assert!(layout.viewport(1, &[PgAdmin]).is_none());
    }
}
