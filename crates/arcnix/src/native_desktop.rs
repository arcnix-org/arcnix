//! Apace platform integration for the shared application tree.
use std::collections::BTreeMap;
use std::task::{Wake, Waker};

use glory::apace::shell::{Shell, WindowApp, WindowAttributes};
use glory_apace::assets::{Bytes, LoadConfig, LoadLimits, Loader, Url};
use wingy::event::WindowEvent;
use wingy::window::Window;

use super::*;
mod geometry;

// Only rewrite embedded SVG URLs from the compiled application stylesheet.
// Keep the loader closed to arbitrary data URLs from runtime content.
fn package_css(css: &str, package: &mut BTreeMap<String, Bytes>) -> std::io::Result<String> {
    let mut names = HashMap::new();
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("data:image/svg+xml") {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest
            .find(['"', '\'', ')'])
            .ok_or(std::io::ErrorKind::InvalidData)?;
        let uri = &rest[..end];
        if !names.contains_key(uri) {
            let data =
                data_url::DataUrl::process(uri).map_err(|_| std::io::ErrorKind::InvalidData)?;
            let (bytes, _) = data
                .decode_to_vec()
                .map_err(|_| std::io::ErrorKind::InvalidData)?;
            let path = format!("/icons/{}.svg", names.len());
            package.insert(path.clone(), Bytes::from(bytes));
            names.insert(uri, path);
        }
        out.push_str(&names[uri]);
        rest = &rest[end..];
    }
    out.push_str(rest);
    Ok(out)
}

mod charts;
use charts::{ChartImages, ChartProvider};

const SINGLE_IMAGE_DECODED_BYTES: u64 = 32 * 1024 * 1024;
const DECODED_IMAGE_CACHE_BYTES: usize = 96 * 1024 * 1024;

pub(super) struct HostWindow {
    pub(super) window: WindowApp,
    css: String,
    pub(super) charts: ChartSource,
    wallpapers: Arc<std::sync::OnceLock<PathBuf>>,
}

pub(super) fn window() -> std::result::Result<HostWindow, Box<dyn std::error::Error>> {
    let mut package = wallpaper_assets()
        .map(|(path, bytes)| (path, Bytes::from_static(bytes)))
        .collect();
    let css = package_css(&app_css(), &mut package)?;
    let loader = Loader::new(LoadConfig {
        limits: LoadLimits {
            package_entries: package.len(),
            ..Default::default()
        },
        package,
        ..Default::default()
    })?;
    let images = ChartImages::default();
    let charts = images.clone();
    let wallpapers = Arc::new(std::sync::OnceLock::new());
    let window = WindowApp::with_config(glory::apace::Config {
        base_url: Url::parse("asset://app/")?,
        provider: Some(Arc::new(ChartProvider {
            loader,
            images,
            wallpapers: wallpapers.clone(),
        })),
        // A packaged 3840 × 2160 RGBA wallpaper needs 31.64 MiB; keep enough
        // total cache headroom so chart SVGs, icons and previews do not evict it.
        resources: glory::apace::assets::ResourceLimits {
            image_decoded_bytes: SINGLE_IMAGE_DECODED_BYTES,
            image_cache_bytes: DECODED_IMAGE_CACHE_BYTES,
            ..Default::default()
        },
        ..Default::default()
    });
    window.renderer().set_css(&css);
    Ok(HostWindow {
        window,
        css,
        charts: Rc::new(move |svg| charts.publish(svg)),
        wallpapers,
    })
}

struct Signal(async_channel::Sender<()>);
impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        let _ = self.0.try_send(());
    }
}

fn viewport(
    renderer: &glory_apace::Renderer,
    epoch: u64,
    stack: &[WorkspacePage],
    scale: f64,
) -> Option<native_viewport::Viewport> {
    let index = stack
        .iter()
        .position(|page| *page == WorkspacePage::PgAdmin)?;
    renderer.inspect(|doc| {
        let bounds = |id| {
            let r = doc.get_client_bounding_rect(id)?;
            let px = |v: f64| (v * scale).round() as i32;
            let rect = native_viewport::BoxPx {
                left: px(r.x),
                top: px(r.y),
                right: px(r.x + r.width),
                bottom: px(r.y + r.height),
            };
            (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
        };
        let first = |selector| doc.query_selector(selector).ok().flatten().and_then(bounds);
        let area = first(concat!(
            ".desktop-window-layer:not(.window-overview) ",
            ".desktop-window.app-pgadmin:not(.hidden) .browser-surface"
        ))?;
        let frame = first(".desktop-canvas")?;
        area.intersect(frame)?;
        let mut selectors = String::from(concat!(
            ".desktop-dock-zone,.desktop-menubar,.window-tab-preview,.file-context-menu,",
            ".file-actions-menu,.terminal-context-menu[data-positioned],.desktop-context-menu,",
            ".desktop-icon-menu,.sapid-tooltip,.desktop-clock-tooltip,",
            ".window-tabs-menu:popover-open,.editor-menu-popup:popover-open"
        ));
        for &page in &stack[index + 1..] {
            selectors.push_str(",.desktop-window:not(.hidden).");
            selectors.push_str(&server_desktop::window_class(page));
        }
        let clip = doc
            .query_selector_all(&selectors)
            .ok()?
            .into_iter()
            .filter_map(bounds)
            .filter_map(|rect| rect.intersect(area))
            .collect();
        let port = native_viewport::Viewport {
            epoch,
            area: Some(area),
            frame: Some(frame),
            clip,
            menu_slot: None,
            command_center: None,
            title_colors: None,
        };
        port.valid().then_some(port)
    })
}

// The web host applies these stacking and placement values in desktop-geometry.js.
// Use the same window identities, saved bounds and cascade slots in Apace.
fn window_rules(
    state: &State,
    renderer: &glory_apace::Renderer,
    geometry: &mut geometry::Layout,
) -> String {
    use std::fmt::Write;
    let mut rules = String::new();
    if !server_desktop::visible(state) {
        return rules;
    }
    let workbench = &state.workbench;
    let theme = desktop_appearance_ui::theme(state);
    rules.push_str(".server-desktop,.desktop-modal-backdrop{");
    for (property, value) in desktop_appearance_ui::palette_variables(state, &theme) {
        write!(rules, "{property}:{value};").unwrap();
    }
    rules.push('}');
    let prefs = &server_apps_ui::current(state).app_settings.terminal;
    let colors = terminal_colors::Colors::of(prefs.palette, prefs.theme.is_dark(state.system_dark));
    let [cursor, selection, selected] =
        terminal_colors::Colors::interaction(prefs.palette, prefs.theme.is_dark(state.system_dark));
    write!(
        rules,
        ".terminal-native{{--cursor:{cursor};--selection:{selection};--selection-text:{selected}}}"
    )
    .unwrap();
    let [r, g, b] = colors.background;
    let [fr, fg, fb] = colors.foreground;
    write!(
        rules,
        concat!(
            ".terminal-surface{{--terminal-background:rgb({},{},{});",
            "--terminal-foreground:rgb({},{},{});color:var(--terminal-foreground);",
            "font-family:{};font-size:{}px;white-space:pre;}}"
        ),
        r,
        g,
        b,
        fr,
        fg,
        fb,
        prefs.font_family.css(),
        prefs.font_size
    )
    .unwrap();
    // Mirror desktop-frame.js even when the launcher is the only open surface.
    renderer.inspect(|doc| {
        if let Some(rect) = doc.query_selector(".desktop-canvas").ok().flatten()
            .and_then(|id| doc.get_client_bounding_rect(id))
        {
            let vp = doc.viewport();
            let right = (f64::from(vp.window_size.0) / vp.scale_f64() - rect.x - rect.width).max(0.);
            let bottom = (f64::from(vp.window_size.1) / vp.scale_f64() - rect.y - rect.height).max(0.);
            write!(
                rules,
                ":root{{--desktop-frame-inset:{}px {right}px {bottom}px {}px;--desktop-frame-width:{}px;--desktop-frame-height:{}px}}",
                rect.y, rect.x, rect.width, rect.height
            )
            .unwrap();
        }
        for (edge, selector) in [
            ("left", ".desktop-dock-zone.dock-left"),
            ("right", ".desktop-dock-zone.dock-right"),
            ("bottom", ".desktop-dock-zone"),
        ] {
            if let Some(rect) = doc
                .query_selector(selector)
                .ok()
                .flatten()
                .and_then(|id| doc.get_client_bounding_rect(id))
            {
                let inset = if edge == "bottom" {
                    rect.height
                } else {
                    rect.width
                };
                write!(
                    rules,
                    ":root{{--desktop-dock-{edge}:{0}px}}.desktop-canvas{{--desktop-work-{edge}:{0}px}}",
                    inset.round()
                )
                .unwrap();
                break;
            }
        }
    });
    if workbench.overview.is_some() {
        return rules;
    }
    geometry.sync(state, renderer);
    for (index, &page) in workbench.stacking_order().iter().enumerate() {
        let class = server_desktop::window_class(page);
        write!(rules, ".desktop-window.{class}{{z-index:{};", index + 1).unwrap();
        let layout = workbench.window(page);
        if layout.maximized {
            rules.push_str("inset:0;");
        } else if let Some(bounds) = geometry.bounds(page).or(layout.bounds) {
            write!(
                rules,
                "inset:{}px auto auto {}px;width:{}px;height:{}px;",
                bounds.y, bounds.x, bounds.width, bounds.height
            )
            .unwrap();
        } else {
            let offset = workbench.slot(page) * 26;
            write!(
                rules,
                concat!(
                    "--w:min(100%,max(480px,min(87%,100% - 150px)));",
                    "--h:min(100%,max(260px,min(84%,100% - 136px)));",
                    "inset:min({}px,100% - var(--h)) auto auto min({}px,100% - var(--w));",
                    "width:var(--w);height:var(--h);"
                ),
                19 + offset,
                22 + offset
            )
            .unwrap();
        }
        rules.push('}');
    }
    rules
}

struct Desktop {
    pointer: Option<(f32, f32)>,
    geometry: geometry::Layout,
    ime: terminal::native::Composition,
    css: String,
    base_len: usize,
    renderer: glory_apace::Renderer,
    initialized: bool,
    ui: Ui,
    epoch: Option<u64>,
    hosts: HashMap<u64, pgadmin_native::Host>,
    wake: Waker,
}

impl Desktop {
    fn event(&mut self, window: &dyn Window, event: &WindowEvent) {
        match event {
            WindowEvent::PointerMoved {
                position,
                primary: true,
                ..
            } => {
                let scale = window.scale_factor();
                self.pointer = Some(((position.x / scale) as f32, (position.y / scale) as f32));
            }
            WindowEvent::PointerLeft { .. } | WindowEvent::Focused(false) => self.pointer = None,
            WindowEvent::MouseWheel { delta, .. } => {
                if let Some(at) = self.pointer {
                    use wingy::event::MouseScrollDelta;
                    let amount = match delta {
                        MouseScrollDelta::LineDelta(_, y) => f64::from(*y),
                        MouseScrollDelta::PixelDelta(pos) => pos.y,
                        _ => 0.,
                    };
                    terminal::native::wheel(&self.ui, &self.renderer, at, amount);
                }
            }
            _ => {}
        }
        self.geometry.event(&self.ui, &self.renderer, window, event);
        self.ime.event(&self.ui, &self.renderer, event);
        let state = self.ui.state;
        let theme = match event {
            WindowEvent::ThemeChanged(theme) => Some(*theme),
            _ if !self.initialized => window.theme(),
            _ => None,
        };
        self.initialized = true;
        if let Some(theme) = theme {
            let dark = theme == wingy::window::Theme::Dark;
            if state.with(|s| s.system_dark != dark) {
                state.revise(|s| s.system_dark = dark);
            }
        }
        if matches!(
            event,
            WindowEvent::PointerButton {
                state: wingy::event::ElementState::Pressed,
                ..
            }
        ) && let Some(host) = self.epoch.and_then(|id| self.hosts.get(&id))
        {
            host.focus_parent();
        }
        if !matches!(
            event,
            WindowEvent::RedrawRequested
                | WindowEvent::SurfaceResized(_)
                | WindowEvent::ScaleFactorChanged { .. }
        ) {
            return;
        }
        if matches!(event, WindowEvent::RedrawRequested) {
            terminal::advance_native_frames(&self.ui);
        }
        let rules = state.with(|s| window_rules(s, &self.renderer, &mut self.geometry));
        if self.css[self.base_len..] != rules {
            self.css.truncate(self.base_len);
            self.css.push_str(&rules);
            self.renderer.set_css(&self.css);
            window.request_redraw();
        }
        let epoch = state.with(|s| s.connected.then_some(s.epoch));
        if self.epoch != epoch {
            if let Some(old) = self.epoch
                && let Some(host) = self.hosts.get_mut(&old)
            {
                host.hide();
            }
            self.epoch = epoch;
        }
        state.with(|s| {
            self.hosts.retain(|&id, _| {
                epoch == Some(id)
                    || s.parked
                        .values()
                        .any(|session| session.connected && session.epoch == id)
            })
        });
        let Some(epoch) = epoch else { return };
        if state.with(|s| s.pgadmin.url().is_none()) {
            self.hosts.remove(&epoch);
            return;
        }
        let port = state.with(|s| {
            viewport(
                &self.renderer,
                epoch,
                s.workbench.stacking_order(),
                window.scale_factor(),
            )
        });
        if state.with(|s| s.pgadmin.viewport != port) {
            state.revise(|s| s.pgadmin.viewport = port);
        }
        self.hosts
            .entry(epoch)
            .or_insert_with(|| pgadmin_native::Host::new(self.ui.clone(), Some(self.wake.clone())))
            .poll(&window);
    }
}

pub(super) fn run(
    HostWindow {
        mut window,
        css,
        wallpapers,
        ..
    }: HostWindow,
    ui: Ui,
    root: impl Widget,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let _ = wallpapers.set(wallpaper_ui::cache_root(&ui));
    let (tx, rx) = async_channel::bounded(1);
    let renderer = window.renderer().clone();
    ui.scope.spawn(async move {
        while rx.recv().await.is_ok() {
            renderer.invalidate();
        }
    })?;
    let keys = ui.clone();
    window.on_focused_view_key(move |from, key, text| {
        if matches!(
            key.key,
            "Home" | "End" | "ArrowLeft" | "ArrowRight" | "Escape"
        ) && let Some((id, handler)) = keys.state.with(|s| s.chart_key.clone())
            && from == id
        {
            handler(key.key);
            return true;
        }
        terminal::native::key(&keys, from, key, text)
    });
    window.mount(root)?;
    servers::detect_default_ssh_import(&ui);
    let mut desktop = Desktop {
        pointer: None,
        geometry: geometry::Layout::default(),
        ime: Default::default(),
        base_len: css.len(),
        css,
        ui,
        renderer: window.renderer().clone(),
        initialized: false,
        epoch: None,
        hosts: HashMap::new(),
        wake: Waker::from(Arc::new(Signal(tx))),
    };
    window.on_window_event(move |window, event| desktop.event(window, event));
    let mut shell = Shell::new()?;
    shell.add_window(
        window,
        WindowAttributes::default()
            .with_title("Arcnix · Native Desktop")
            .with_surface_size(wingy::dpi::LogicalSize::new(1440., 980.))
            .with_min_surface_size(wingy::dpi::LogicalSize::new(820., 520.)),
    );
    shell.run()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_assets_preserve_shared_styles_and_deduplicate_images() {
        let mut package = BTreeMap::new();
        let css = r#".a{mask-image:url("data:image/svg+xml,%3Csvg%2F%3E")}.b{background:url(data:image/svg+xml;base64,PHN2Zy8+)}.c{--icon:url('data:image/svg+xml,%3Csvg%2F%3E')}"#;
        let resolved = package_css(css, &mut package).unwrap();
        assert_eq!(
            resolved,
            r#".a{mask-image:url("/icons/0.svg")}.b{background:url(/icons/1.svg)}.c{--icon:url('/icons/0.svg')}"#
        );
        assert_eq!(package.len(), 2);
        assert!(package.values().all(|value| value.as_ref() == b"<svg/>"));
    }

    #[test]
    fn settings_use_the_window_content_box_and_reserve_both_scrollbar_edges() {
        let host = window().unwrap();
        let renderer = host.window.renderer().clone();
        renderer.set_viewport(1440, 980, 1.).unwrap();
        // Keep the viewport fixed. The inset must follow the window container.
        host.window
            .mount(
                col().class("app-settings").fill(
                    col().class("desktop-window-content").fill(
                        row().class("desktop-settings-page").fill((
                            col().class("desktop-settings-sidebar"),
                            col()
                                .class("desktop-preferences")
                                .fill(col().class("desktop-settings-pane")),
                        )),
                    ),
                ),
            )
            .unwrap();
        for width in [972., 840.] {
            renderer.set_css(&format!("{} .app-settings{{display:flex;flex-direction:column;width:{width}px;height:700px}}",host.css));
            renderer.paint(&mut anyrender::Scene::new());
            renderer.inspect(|doc| {
                let rect = |selector| {
                    doc.get_client_bounding_rect(doc.query_selector(selector).unwrap().unwrap())
                        .unwrap()
                };
                let window = rect(".desktop-window-content");
                let sidebar = rect(".desktop-settings-sidebar");
                let content = rect(".desktop-preferences");
                let pane = rect(".desktop-settings-pane");
                assert_eq!((window.x, window.y), (sidebar.x, sidebar.y));
                assert!((content.x - sidebar.x - sidebar.width).abs() < 1.);
                let inset = window.width * 0.019;
                assert!((pane.y - content.y - inset).abs() < 1.);
                assert!((pane.x - content.x - inset - 6.).abs() < 1.);
                assert!((content.width - pane.width - 2. * (inset + 6.)).abs() < 1.);
            });
        }
    }

    #[test]
    fn native_package_accepts_the_full_application_stylesheet() {
        let mut package = BTreeMap::new();
        let css = package_css(&app_css(), &mut package).unwrap();
        assert!(css.contains(".desktop-window"));
        assert!(css.contains(".glyph-search"));
        assert!(!css.contains("data:image/svg+xml"));
        assert!(package.values().all(|v| v.windows(4).any(|s| s == b"<svg")));
        window().unwrap();
    }

    #[test]
    fn native_provider_serves_expiring_previews_and_keeps_wallpaper_cache_headroom() {
        use std::sync::mpsc;
        use std::time::Duration;

        use glory_apace::assets::{NetHandler, NetProvider, Request};

        struct Capture(mpsc::SyncSender<std::result::Result<Vec<u8>, String>>);
        impl NetHandler for Capture {
            fn bytes(self: Box<Self>, _url: String, bytes: Bytes) {
                let _ = self.0.send(Ok(bytes.to_vec()));
            }
            fn error(self: Box<Self>, _url: String, error: String) {
                let _ = self.0.send(Err(error));
            }
        }

        // 3840 * 2160 * 4 bytes = 33,177,600 bytes (31.64 MiB).
        const {
            assert!(SINGLE_IMAGE_DECODED_BYTES >= 3840 * 2160 * 4);
            assert!(DECODED_IMAGE_CACHE_BYTES as u64 >= 3 * SINGLE_IMAGE_DECODED_BYTES);
        }

        let provider = ChartProvider {
            loader: Loader::new(LoadConfig::default()).unwrap(),
            images: ChartImages::default(),
            wallpapers: Arc::new(std::sync::OnceLock::new()),
        };
        let fetch = |url: &str| {
            let (tx, rx) = mpsc::sync_channel(1);
            provider.fetch(
                1,
                Request::get(Url::parse(url).unwrap()),
                Box::new(Capture(tx)),
            );
            rx.recv_timeout(Duration::from_secs(5)).unwrap()
        };

        let png = b"\x89PNG\r\n\x1a\npreview".to_vec();
        let preview = crate::media::preview::Preview::image(png.clone(), "image/png").unwrap();
        let url = format!("asset://app{}", preview.path());
        assert_eq!(fetch(&url).unwrap(), png);
        assert!(fetch(&format!("{url}?query=1")).is_err());
        drop(preview);
        assert!(fetch(&url).is_err());
        assert!(fetch("asset://app/wallpaper-cache/missing.webp").is_err());
    }
}
