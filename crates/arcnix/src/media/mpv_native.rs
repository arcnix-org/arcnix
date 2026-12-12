//! Windows video surface inside the server desktop. Rendering and SFTP run
//! independently of the window thread; the shared desktop manager owns layout.
mod engine;
mod runtime;

use std::collections::HashMap;
use std::sync::mpsc;

use anyhow::{Context, Result};
use glory::wry::shell::{NativeWindow, NativeWindowExtWindows};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

use crate::native_viewport::Viewport;
use crate::*;

#[derive(Clone, Default)]
pub(crate) struct Playback {
    pub source: Option<Arc<video_player::Source>>,
    commands: Option<mpsc::Sender<Command>>,
    transport: Transport,
}
#[derive(Clone, Copy, Default, PartialEq, Serialize)]
struct Transport {
    loaded: bool,
    position: f64,
    duration: f64,
    paused: bool,
    muted: bool,
    volume: f64,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Command {
    Toggle,
    Mute(bool),
    Seek(f64),
    Volume(f64),
    Speed(f64),
}
enum Event {
    State(Transport),
    Focus,
    Maximize,
    Failed(String),
}

fn native(s: &State) -> Option<&Playback> {
    s.video.as_ref()?.native.as_ref()
}

pub(crate) fn bridge(ui: Ui) -> impl Widget {
    let state = ui.state;
    let port = ui.player.viewport;
    when(state.map(|s| native(s).is_some()), move || {
        fragment((
            text()
                .class("browser-epoch hidden")
                .content(state.map(|s| s.epoch.to_string())),
            input()
                .class("browser-viewport-input hidden")
                .on(value_changed, move |event| {
                    if let glory::prelude::Event::ValueChanged { value, .. } = event
                        && value.len() < 8192
                        && let Ok(v) = serde_json::from_str::<Viewport>(&value)
                        && v.valid()
                        && state.with(|s| s.epoch == v.epoch)
                    {
                        port.revise(|current| *current = Some(v));
                    }
                }),
        ))
    })
}

pub(crate) fn transport_bridge(ui: Ui) -> impl Widget {
    let state = ui.state;
    when(state.map(|s| native(s).is_some()), move || {
        fragment((
            input()
                .class("mpv-command hidden")
                .on(value_changed, move |event| {
                    if let glory::prelude::Event::ValueChanged { value, .. } = event
                        && value.len() < 256
                        && let Ok((serial, cmd)) = serde_json::from_str::<(u64, Command)>(&value)
                    {
                        state.with(|s| {
                            let video = s.video.as_ref().filter(|v| v.serial == serial)?;
                            let player = video.native.as_ref()?;
                            let valid = match cmd {
                                Command::Seek(t) => (0.0..=player.transport.duration).contains(&t),
                                Command::Volume(v) => (0.0..=100.0).contains(&v),
                                Command::Speed(v) => (0.5..=2.0).contains(&v),
                                Command::Toggle | Command::Mute(_) => true,
                            };
                            if valid {
                                let _ = player.commands.as_ref()?.send(cmd);
                            }
                            Some(())
                        });
                    }
                }),
            text().class("mpv-state hidden").content(state.map(|s| {
                let Some(video) = &s.video else {
                    return String::new();
                };
                let Some(player) = &video.native else {
                    return String::new();
                };
                serde_json::json!({"serial": video.serial, "media": player.transport}).to_string()
            })),
        ))
    })
}

struct Surface {
    hwnd: HWND,
    serial: u64,
    layout: Option<Viewport>,
    preferences: Option<(u8, u16)>,
    worker: std::thread::JoinHandle<()>,
}
impl Surface {
    fn position(&mut self, port: Option<Viewport>) -> Result<()> {
        if self.layout == port {
            return Ok(());
        }
        unsafe {
            if let Some(v) = &port
                && let Some(area) = v.area
            {
                SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOP),
                    area.left,
                    area.top,
                    area.width(),
                    area.height(),
                    SWP_NOACTIVATE,
                )?;
                let visible =
                    web_browser_native::install_region(self.hwnd, area, v.frame, &v.clip)?;
                let _ = ShowWindow(self.hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
            } else {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
        self.layout = port;
        Ok(())
    }
}
pub(crate) struct Host {
    ui: Ui,
    surface: Option<Surface>,
    parked: HashMap<u64, Surface>,
    retired: Vec<Surface>,
}
impl Host {
    pub fn new(ui: Ui) -> Self {
        Self {
            ui,
            surface: None,
            parked: HashMap::new(),
            retired: Vec::new(),
        }
    }
    pub fn poll(&mut self, window: &NativeWindow) {
        let (wanted, parked) = self.ui.state.with(|s| {
            let wanted = s
                .video
                .as_ref()
                .filter(|v| v.native.is_some() && s.connected)
                .map(|v| v.serial);
            let parked = s
                .parked
                .values()
                .filter(|session| session.connected)
                .filter_map(|session| session.video.as_ref().map(|v| v.serial))
                .collect::<Vec<_>>();
            (wanted, parked)
        });
        if self
            .surface
            .as_ref()
            .is_some_and(|view| Some(view.serial) != wanted)
            && let Some(mut surface) = self.surface.take()
        {
            let _ = surface.position(None);
            if parked.contains(&surface.serial) {
                self.parked.insert(surface.serial, surface);
            } else {
                self.retired.push(surface);
            }
        }
        if self.surface.is_none()
            && let Some(serial) = wanted
        {
            self.surface = self.parked.remove(&serial);
        }
        self.parked.retain(|serial, surface| {
            if parked.contains(serial) || !surface.worker.is_finished() {
                return true;
            }
            unsafe {
                let _ = DestroyWindow(surface.hwnd);
            }
            false
        });
        // HWNDs belong to the UI thread. Wait for mpv to detach without
        // joining a decoder or blocking an interaction on SSH teardown.
        self.retired.retain(|surface| {
            if !surface.worker.is_finished() {
                return true;
            }
            unsafe {
                let _ = DestroyWindow(surface.hwnd);
            }
            false
        });
        let Some(serial) = wanted else { return };
        if self.surface.is_none()
            && self
                .ui
                .state
                .with(|s| native(s).is_some_and(|p| p.source.is_some()))
        {
            let source = self
                .ui
                .state
                .revise(|s| s.video.as_mut()?.native.as_mut()?.source.take());
            if let Some(source) = source {
                match self.start(window, serial, source) {
                    Ok(surface) => self.surface = Some(surface),
                    Err(error) => receive(&self.ui, serial, Event::Failed(format!("{error:#}"))),
                }
            }
        }
        if let Some(surface) = &mut self.surface {
            self.ui.state.with(|s| {
                if let Some(commands) = native(s).and_then(|p| p.commands.as_ref()) {
                    let prefs = &server_apps_ui::current(s).app_settings;
                    let (volume, speed) = (prefs.player.volume, prefs.player.speed);
                    if surface.preferences.is_none_or(|p| p.0 != volume) {
                        let _ = commands.send(Command::Volume(f64::from(volume)));
                    }
                    if surface.preferences.is_none_or(|p| p.1 != speed) {
                        let _ = commands.send(Command::Speed(f64::from(speed) / 100.0));
                    }
                    surface.preferences = Some((volume, speed));
                }
            });
            let visible = self.ui.state.with(|s| {
                server_desktop::visible(s)
                    && s.workbench.window_visible(WorkspacePage::Player)
                    && s.dialog.is_none()
                    && native(s).is_some_and(|p| p.commands.is_some())
            });
            let epoch = self.ui.state.with(|s| s.epoch);
            let layout = visible
                .then(|| self.ui.player.viewport.get())
                .flatten()
                .filter(|v| v.epoch == epoch);
            if let Err(error) = surface.position(layout) {
                unsafe {
                    let _ = ShowWindow(surface.hwnd, SW_HIDE);
                }
                receive(&self.ui, serial, Event::Failed(error.to_string()));
            }
        }
    }
    fn start(
        &self,
        window: &NativeWindow,
        serial: u64,
        source: Arc<video_player::Source>,
    ) -> Result<Surface> {
        let (tx, rx) = mpsc::channel();
        let (events, reports) = async_channel::unbounded();
        let ui = self.ui.clone();
        self.ui
            .scope
            .spawn(async move {
                while let Ok(event) = reports.recv().await {
                    receive(&ui, serial, event);
                }
            })
            .context("Cannot attach playback events")?;
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("Arcnix video surface"),
                WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                0,
                0,
                1,
                1,
                Some(HWND(window.hwnd() as _)),
                None,
                None,
                None,
            )?
        };
        let raw = hwnd.0 as usize;
        let worker = std::thread::Builder::new()
            .name("arcnix-libmpv".into())
            .spawn(move || {
                let report = |event| {
                    let _ = events.try_send(event);
                };
                if let Err(error) = engine::run(raw, source, rx, report) {
                    report(Event::Failed(format!("{error:#}")));
                }
            });
        let worker = worker.inspect_err(|_| unsafe {
            let _ = DestroyWindow(hwnd);
        })?;
        self.ui.state.revise(|s| {
            if let Some(p) = s.video.as_mut().and_then(|v| v.native.as_mut()) {
                p.commands = Some(tx);
            }
        });
        Ok(Surface {
            hwnd,
            serial,
            layout: None,
            preferences: None,
            worker,
        })
    }
}
fn receive(ui: &Ui, serial: u64, event: Event) {
    if matches!(event, Event::Focus | Event::Maximize) {
        if ui.state.with(|s| {
            s.video.as_ref().is_some_and(|v| v.serial == serial)
                && server_desktop::visible(s)
                && s.workbench.window_visible(WorkspacePage::Player)
                && s.dialog.is_none()
        }) {
            ui.open_desktop_app(WorkspacePage::Player);
            if matches!(event, Event::Maximize) {
                ui.toggle_desktop_maximize();
            }
        }
        return;
    }
    if let Some(path) = ui.state.revise(|s| apply_event(s, serial, event)) {
        video_player::remember_opened(ui, &path);
    }
}

// Request serials are process-wide. A late report must never borrow another
// workspace or select the currently displayed file for the association.
fn apply_event(s: &mut State, serial: u64, event: Event) -> Option<String> {
    let video = s
        .video
        .iter_mut()
        .chain(
            s.parked
                .values_mut()
                .filter_map(|session| session.video.as_mut()),
        )
        .find(|video| video.serial == serial)?;
    let player = video.native.as_mut()?;
    match event {
        Event::State(transport) => {
            let opened = !player.transport.loaded && transport.loaded;
            player.transport = transport;
            video.status.clear();
            opened.then(|| video.path.clone())
        }
        Event::Failed(error) => {
            player.commands = None;
            player.transport = Default::default();
            video.status = error;
            None
        }
        Event::Focus | Event::Maximize => None,
    }
}

#[test]
fn parked_playback_reports_only_affect_the_matching_player() {
    let mut state = State::new(AppConfig::default(), String::new(), String::new());
    state.video = Some(video_player::test_playback(21, "visible.mkv"));
    state.dialog = Some(Dialog::TextEditor);
    let key = Some("background".to_owned());
    let mut session = ServerSession::new(String::new());
    session.video = Some(video_player::test_playback(11, "parked.mov"));
    state.parked.insert(key.clone(), session);
    let loaded = || {
        Event::State(Transport {
            loaded: true,
            ..Default::default()
        })
    };
    assert_eq!(
        apply_event(&mut state, 11, loaded()).as_deref(),
        Some("parked.mov")
    );
    assert_eq!(apply_event(&mut state, 11, loaded()), None);
    apply_event(&mut state, 11, Event::Failed("ended".into()));
    assert_eq!(state.parked[&key].video.as_ref().unwrap().status, "ended");
    state.parked.remove(&key);
    assert_eq!(apply_event(&mut state, 11, loaded()), None);
    assert_eq!(state.video.as_ref().unwrap().status, "opening");
    assert!(!native(&state).unwrap().transport.loaded);
    assert!(matches!(state.dialog, Some(Dialog::TextEditor)));
    assert_eq!(
        apply_event(&mut state, 21, loaded()).as_deref(),
        Some("visible.mkv")
    );
}
