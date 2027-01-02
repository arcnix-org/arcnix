//! Apace platform integration for the shared application tree.
use std::collections::BTreeMap;
use std::task::{Wake, Waker};

use glory::apace::shell::{Shell, WindowApp, WindowAttributes};
use glory_apace::assets::{Bytes, LoadConfig, LoadLimits, Loader, Url};
use wingy::event::WindowEvent;
use wingy::window::Window;

use super::*;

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

pub(super) struct HostWindow {
    pub(super) window: WindowApp,
    css: String,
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
    let window = WindowApp::with_config(glory::apace::Config {
        base_url: Url::parse("asset://app/")?,
        provider: Some(Arc::new(loader)),
        // A packaged 3840 × 2160 RGBA wallpaper needs 31.64 MiB.
        resources: glory::apace::assets::ResourceLimits {
            image_decoded_bytes: 32 * 1024 * 1024,
            image_cache_bytes: 32 * 1024 * 1024,
            ..Default::default()
        },
        ..Default::default()
    });
    window.renderer().set_css(&css);
    Ok(HostWindow { window, css })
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
fn window_rules(workbench: &server_desktop::Workbench, renderer: &glory_apace::Renderer) -> String {
    use std::fmt::Write;
    let mut rules = String::new();
    if workbench.overview.is_some() || workbench.stacking_order().is_empty() {
        return rules;
    }
    renderer.inspect(|doc| {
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
                write!(rules, ".desktop-canvas{{--desktop-work-{edge}:{inset}px}}").unwrap();
                break;
            }
        }
    });
    for (index, &page) in workbench.stacking_order().iter().enumerate() {
        let class = server_desktop::window_class(page);
        write!(rules, ".desktop-window.{class}{{z-index:{};", index + 1).unwrap();
        let layout = workbench.window(page);
        if layout.maximized {
            rules.push_str("inset:0;");
        } else if let Some(bounds) = layout.bounds {
            write!(rules, "inset:min({}px,100% - 18px) auto auto min({}px,100% - 64px);width:min(100%,{}px);height:min(100%,{}px);", bounds.y, bounds.x, bounds.width, bounds.height).unwrap();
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
        let rules = state.with(|s| window_rules(&s.workbench, &self.renderer));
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
    HostWindow { mut window, css }: HostWindow,
    ui: Ui,
    root: impl Widget,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let (tx, rx) = async_channel::bounded(1);
    let renderer = window.renderer().clone();
    ui.scope.spawn(async move {
        while rx.recv().await.is_ok() {
            renderer.invalidate();
        }
    })?;
    window.mount(root)?;
    servers::detect_default_ssh_import(&ui);
    let mut desktop = Desktop {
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
    fn native_package_accepts_the_full_application_stylesheet() {
        let mut package = BTreeMap::new();
        let css = package_css(&app_css(), &mut package).unwrap();
        assert!(css.contains(".desktop-window"));
        assert!(css.contains(".glyph-search"));
        assert!(!css.contains("data:image/svg+xml"));
        assert!(package.values().all(|v| v.windows(4).any(|s| s == b"<svg")));
        window().unwrap();
    }
}
