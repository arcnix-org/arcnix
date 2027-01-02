//! Native counterpart of desktop-geometry.js. Only a completed gesture changes preferences.
use arcnix_core::desktop::server_apps::{WindowBounds as Bounds, WindowWorkArea as Area};
use wingy::event::{ElementState, MouseButton};

use super::*;

#[derive(Clone, Copy)]
struct Axis {
    center: f64,
    size: i32,
    extent: i32,
    hidden: i32,
}
impl Axis {
    fn capture(pos: i32, size: i32, extent: i32) -> Self {
        Self {
            center: (pos as f64 + size as f64 / 2.) / extent as f64,
            size,
            extent,
            hidden: if pos < 0 {
                pos
            } else {
                (pos + size - extent).max(0)
            },
        }
    }
    fn project(&mut self, extent: i32) -> (i32, u32) {
        let growth = (extent - self.extent).max(0);
        self.hidden = self.hidden.signum() * (self.hidden.abs() - growth).max(0);
        self.extent = extent;
        let size = self.size.min(extent + self.hidden.abs());
        let pos = if self.hidden < 0 {
            self.hidden
        } else if self.hidden > 0 {
            extent + self.hidden - size
        } else {
            ((self.center * extent as f64 - size as f64 / 2.).round() as i32)
                .clamp(0, extent - size)
        };
        (pos, size as u32)
    }
    fn open(pos: i32, size: i32, reference: i32, extent: i32) -> Self {
        let (p, s) = Self::capture(pos, size, reference).project(extent);
        Self::capture(p, s as i32, extent)
    }
}
struct Placement {
    saved: Option<Bounds>,
    x: Axis,
    y: Axis,
    current: Bounds,
}
impl Placement {
    fn new(saved: Option<Bounds>, slot: i32, area: Area, title: i32) -> Self {
        let (w, h) = (area.width as i32, area.height as i32);
        let width = w.min(480.max(w - 150.max((w as f64 * 0.13).round() as i32)));
        let height = h.min(260.max(h - 136.max((h as f64 * 0.16).round() as i32)));
        let b = saved.unwrap_or(Bounds {
            x: (22 + slot * 26).min(w - width),
            y: (19 + slot * 26).min(h - height),
            width: width as _,
            height: height as _,
            reference: None,
        });
        let a = b.reference.unwrap_or(area);
        let (rw, rh) = (a.width as i32, a.height as i32);
        let keep = 64.min(rw).min(b.width as i32);
        let bar = 18.min(rh).min(title);
        Self {
            saved,
            x: Axis::open(
                b.x.clamp(keep - b.width as i32, rw - keep),
                b.width as i32,
                rw,
                w,
            ),
            y: Axis::open(b.y.clamp(bar - title, rh - bar), b.height as i32, rh, h),
            current: b,
        }
    }
    fn update(&mut self, area: Area) {
        (self.current.x, self.current.width) = self.x.project(area.width as i32);
        (self.current.y, self.current.height) = self.y.project(area.height as i32);
        self.current.reference = Some(area);
    }
}

struct Gesture {
    epoch: u64,
    page: WorkspacePage,
    origin: (f64, f64),
    start: Bounds,
    current: Option<Bounds>,
    area: Area,
    title: i32,
    edge: &'static str,
    dock: &'static str,
}
impl Gesture {
    fn update(&mut self, x: f64, y: f64) {
        let dx = (x - self.origin.0).round() as i32;
        let dy = (y - self.origin.1).round() as i32;
        if self.current.is_none() && dx.abs().max(dy.abs()) < 4 {
            return;
        }
        let b = self.start;
        let (w, h) = (self.area.width as i32, self.area.height as i32);
        let keep = 64.min(w);
        let bar = 18.min(h).min(self.title);
        let shift = |v: i32, d: i32, min: i32, max: i32| (v + d).clamp(min.min(v), max.max(v));
        let (bw, bh) = (b.width as i32, b.height as i32);
        let mut next = b;
        if self.edge.is_empty() {
            let grip = keep.min(bw);
            next.x = shift(b.x, dx, grip - bw, w - grip);
            next.y = shift(b.y, dy, bar - self.title, h - bar);
        } else {
            let (mut right, mut bottom) = (b.x + bw, b.y + bh);
            let (mw, mh) = (480.min(w).min(bw), 260.min(h).min(bh));
            if self.edge.contains('w') {
                next.x = shift(
                    b.x,
                    dx,
                    (right - w).max(if self.dock == "left" { 0 } else { i32::MIN }),
                    (right - mw).min(w - keep),
                );
            }
            if self.edge.contains('n') {
                next.y = shift(
                    b.y,
                    dy,
                    (bottom - h).max(bar - self.title),
                    (bottom - mh).min(h - bar),
                );
            }
            if self.edge.contains('e') {
                right = shift(
                    right,
                    dx,
                    (next.x + mw).max(keep),
                    (next.x + w).min(if self.dock == "right" { w } else { i32::MAX }),
                );
            }
            if self.edge.contains('s') {
                bottom = shift(
                    bottom,
                    dy,
                    next.y + mh,
                    (next.y + h).min(if self.dock == "bottom" { h } else { i32::MAX }),
                );
            }
            next.width = (right - next.x) as u32;
            next.height = (bottom - next.y) as u32;
        }
        self.current = Some(next);
    }
    fn valid(&self, s: &State) -> bool {
        s.epoch == self.epoch
            && server_desktop::visible(s)
            && s.dialog.is_none()
            && s.fingerprint.is_none()
            && s.workbench.overview.is_none()
            && s.workbench.window_visible(self.page)
            && !s.workbench.window(self.page).maximized
    }
}

#[derive(Default)]
pub(super) struct Layout {
    epoch: Option<u64>,
    placements: BTreeMap<WorkspacePage, Placement>,
    drag: Option<Gesture>,
}
impl Layout {
    pub(super) fn bounds(&self, page: WorkspacePage) -> Option<Bounds> {
        self.drag
            .as_ref()
            .filter(|d| d.page == page)
            .and_then(|d| d.current)
            .or_else(|| self.placements.get(&page).map(|p| p.current))
    }
    pub(super) fn sync(&mut self, s: &State, r: &glory_apace::Renderer) {
        if self.epoch != Some(s.epoch) {
            self.placements.clear();
            self.epoch = Some(s.epoch);
        }
        self.placements
            .retain(|page, _| s.workbench.stacking_order().contains(page));
        r.inspect(|doc| {
            let rect = |q: &str| doc.get_client_bounding_rect(doc.query_selector(q).ok()??);
            let Some(layer) = rect(".desktop-window-layer:not(.window-overview)") else {
                return;
            };
            if layer.width < 1. || layer.height < 1. {
                return;
            }
            let area = Area {
                width: layer.width as _,
                height: layer.height as _,
            };
            if self
                .drag
                .as_ref()
                .is_some_and(|d| !d.valid(s) || d.area != area)
            {
                self.drag = None;
            }
            for &page in s.workbench.stacking_order() {
                let layout = s.workbench.window(page);
                if layout.maximized {
                    continue;
                }
                if self
                    .placements
                    .get(&page)
                    .is_none_or(|p| p.saved != layout.bounds)
                {
                    let Some(bar) = rect(&format!(
                        ".desktop-window.{} .desktop-window-titlebar",
                        server_desktop::window_class(page)
                    )) else {
                        continue;
                    };
                    if bar.height <= 0. {
                        continue;
                    }
                    self.placements.insert(
                        page,
                        Placement::new(
                            layout.bounds,
                            s.workbench.slot(page) as i32,
                            area,
                            bar.height.round() as i32,
                        ),
                    );
                }
                self.placements.get_mut(&page).unwrap().update(area);
            }
        });
    }
    fn press(&mut self, ui: &Ui, r: &glory_apace::Renderer, x: f64, y: f64, left: bool) {
        let result = ui.state.with(|s| {
            if !server_desktop::visible(s)
                || s.dialog.is_some()
                || s.fingerprint.is_some()
                || s.workbench.overview.is_some()
            {
                return None;
            }
            r.inspect(|doc| {
                let target = doc.element_from_point(x as f32, y as f32)?;
                let closest = |q: &str| doc.closest(target, q).ok().flatten();
                let id = closest(".desktop-window:not(.hidden)")?;
                if closest("[inert],.files-inactive-draggable").is_some() {
                    return None;
                }
                let &page = s.workbench.stacking_order().iter().find(|&&p| {
                    let selector = format!(".{}", server_desktop::window_class(p));
                    doc.matches_selector(id, &selector).unwrap_or(false)
                })?;
                let start_drag = || {
                    const CONTROLS: &str = concat!(
                        "button,a,input,textarea,select,[contenteditable],[role=button],",
                        "[role=tab],.path-location,.files-search-options,.files-tab"
                    );
                    if !left || s.workbench.window(page).maximized || closest(CONTROLS).is_some() {
                        return None;
                    }
                    let edge = if closest(".desktop-window-titlebar").is_some() {
                        ""
                    } else {
                        ["n", "s", "e", "w", "ne", "nw", "se", "sw"]
                            .into_iter()
                            .find(|e| {
                                closest(&format!(".desktop-resize-handle.edge-{e}")).is_some()
                            })?
                    };
                    let layer = doc.get_client_bounding_rect(closest(".desktop-window-layer")?)?;
                    let rect = doc.get_client_bounding_rect(id)?;
                    let area = Area {
                        width: layer.width as _,
                        height: layer.height as _,
                    };
                    let bar = doc
                        .query_selector_in(id, ".desktop-window-titlebar")
                        .ok()??;
                    let title = doc.get_client_bounding_rect(bar)?.height.round() as i32;
                    let start = Bounds {
                        x: (rect.x - layer.x).round() as _,
                        y: (rect.y - layer.y).round() as _,
                        width: rect.width.round() as _,
                        height: rect.height.round() as _,
                        reference: Some(area),
                    };
                    let dock = ["left", "right"]
                        .into_iter()
                        .find(|d| {
                            let selector = format!(".desktop-dock-zone.dock-{d}");
                            doc.query_selector(&selector).ok().flatten().is_some()
                        })
                        .unwrap_or("bottom");
                    Some(Gesture {
                        epoch: s.epoch,
                        page,
                        origin: (x, y),
                        start,
                        current: None,
                        area,
                        title,
                        edge,
                        dock,
                    })
                };
                Some((page, s.workspace_page != page, start_drag()))
            })
        });
        if let Some((page, raise, gesture)) = result {
            if raise {
                ui.focus_desktop_app(page);
            }
            self.drag = gesture;
        }
    }
    pub(super) fn event(
        &mut self,
        ui: &Ui,
        r: &glory_apace::Renderer,
        window: &dyn Window,
        event: &WindowEvent,
    ) {
        let scale = window.scale_factor();
        match event {
            WindowEvent::PointerButton {
                position,
                primary: true,
                button,
                state,
                ..
            } => {
                let button = button.clone().mouse_button();
                let left = button == Some(MouseButton::Left);
                if *state == ElementState::Pressed && (left || button == Some(MouseButton::Right)) {
                    self.press(ui, r, position.x / scale, position.y / scale, left);
                } else if left && let Some(d) = self.drag.take() {
                    if let Some(bounds) = d.current
                        && bounds != d.start
                        && ui.state.with(|s| d.valid(s))
                        && let Some(app) = server_desktop::app_id(d.page)
                    {
                        server_desktop::commit_bounds(ui, d.page, d.epoch, app, bounds);
                    }
                    window.request_redraw();
                }
            }
            WindowEvent::PointerMoved {
                position,
                primary: true,
                ..
            } => {
                if let Some(d) = &mut self.drag {
                    d.update(position.x / scale, position.y / scale);
                    window.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.logical_key
                    == wingy::keyboard::Key::Named(wingy::keyboard::NamedKey::Escape) =>
            {
                self.drag = None
            }
            WindowEvent::Focused(false)
            | WindowEvent::SurfaceResized(_)
            | WindowEvent::ScaleFactorChanged { .. } => self.drag = None,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn workspace_projection_preserves_center_and_reveals_overhang() {
        let mut axis = Axis::capture(-120, 800, 1000);
        assert_eq!(axis.project(1060), (-60, 800));
        assert_eq!(axis.project(1120), (0, 800));
        assert_eq!(axis.project(500), (0, 500));
        let mut axis = Axis::capture(250, 500, 1000);
        assert_eq!(axis.project(1200), (350, 500));
    }
    #[test]
    fn drag_and_resize_keep_titlebar_reachable() {
        let area = Area {
            width: 1000,
            height: 800,
        };
        let start = Bounds {
            x: 100,
            y: 100,
            width: 700,
            height: 500,
            reference: Some(area),
        };
        let mut g = Gesture {
            epoch: 1,
            page: WorkspacePage::Settings,
            origin: (0., 0.),
            start,
            current: None,
            area,
            title: 36,
            edge: "",
            dock: "bottom",
        };
        g.update(3., 2.);
        assert!(g.current.is_none());
        g.update(-1000., -1000.);
        let b = g.current.unwrap();
        assert_eq!((b.x, b.y), (-636, -18));
        g.edge = "nw";
        g.update(800., 800.);
        let b = g.current.unwrap();
        assert_eq!((b.x, b.y, b.width, b.height), (320, 340, 480, 260));
        g.edge = "se";
        g.update(800., 800.);
        let b = g.current.unwrap();
        assert_eq!((b.width, b.height), (1000, 700));
    }
}
