//! Native projections of the same Glitty frame consumed by terminal.js.
#[cfg(any(test, all(windows, feature = "native-desktop")))]
use glory::render::KeyboardInput;
use glory::render::{EventKind, FocusMode};
use glory::style::{Color, Length, Style};

use super::*;

#[cfg(all(windows, feature = "native-desktop"))]
pub(crate) fn key(
    ui: &Ui,
    from: glory::render::NodeId,
    key: KeyboardInput<'_>,
    text: Option<&str>,
) -> bool {
    let accepted = ui.state.with(|s| {
        let (focus, window) = s.terminal.native_focus?;
        let session = &s.terminal.active;
        if focus != from
            || !s.terminal_available()
            || s.background
            || (server_desktop::visible(s)
                && (s.workbench.overview.is_some()
                    || s.workbench.stacking_order().last().is_none_or(|page| {
                        let terminal = window_tabs::page(
                            arcnix_core::desktop::server_apps::DesktopApp::Terminal,
                            window,
                        );
                        *page != terminal && !(page.base() == WorkspacePage::Editor && docked(s))
                    })))
            || s.dialog.is_some()
            || s.terminal.menu.is_some()
            || s.terminal.groups.selected(window) != Some(session.id)
            || session.status != Status::Running
            || !surface_visible(s, window)
        {
            return None;
        }
        let grid = session.grid.as_ref()?;
        let port = session.input_port.as_ref()?;
        if key.meta || key.composing || key.alt && !key.control {
            return None;
        }
        if key.key == "Enter" && !key.control && !key.alt {
            return Some(grid.submit(port));
        }
        let data = encode(key, text, grid.application_cursor())?;
        Some(port.write(data.as_bytes()))
    });
    if accepted == Some(false) {
        ui.error("Terminal input buffer is full");
    }
    accepted.is_some()
}

fn surface_visible(s: &State, window: u32) -> bool {
    if server_desktop::visible(s) {
        let page = window_tabs::page(
            arcnix_core::desktop::server_apps::DesktopApp::Terminal,
            window,
        );
        s.workbench.window_visible(page) || docked(s) && s.terminal.groups.current == window
    } else {
        visible(s) && s.terminal.groups.current == window
    }
}

#[cfg(any(test, all(windows, feature = "native-desktop")))]
fn encode(k: KeyboardInput<'_>, text: Option<&str>, app: bool) -> Option<String> {
    if k.meta || k.composing {
        return None;
    }
    if k.control && !k.alt && k.key.len() == 1 {
        let c = k.key.as_bytes()[0].to_ascii_uppercase();
        return match c {
            b'@'..=b'_' | b' ' => Some(char::from(c & 31).to_string()),
            b'?' => Some("\x7f".into()),
            _ => None,
        };
    }
    let arrow = match k.key {
        "ArrowUp" => "A",
        "ArrowDown" => "B",
        "ArrowRight" => "C",
        "ArrowLeft" => "D",
        "Home" => "H",
        "End" => "F",
        _ => "",
    };
    if !arrow.is_empty() {
        let modifier = 1 + u8::from(k.shift) + 2 * u8::from(k.alt) + 4 * u8::from(k.control);
        return Some(if modifier > 1 {
            format!("\x1b[1;{modifier}{arrow}")
        } else if app {
            format!("\x1bO{arrow}")
        } else {
            format!("\x1b[{arrow}")
        });
    }
    Some(
        match k.key {
            "Tab" if k.shift => return None,
            "Tab" => "\t",
            "Escape" => "\x1b",
            "Backspace" => "\x7f",
            "Delete" => "\x1b[3~",
            "Insert" => "\x1b[2~",
            "PageUp" => "\x1b[5~",
            "PageDown" => "\x1b[6~",
            "F1" => "\x1bOP",
            "F2" => "\x1bOQ",
            "F3" => "\x1bOR",
            "F4" => "\x1bOS",
            "F5" => "\x1b[15~",
            "F6" => "\x1b[17~",
            "F7" => "\x1b[18~",
            "F8" => "\x1b[19~",
            "F9" => "\x1b[20~",
            "F10" => "\x1b[21~",
            "F11" => "\x1b[23~",
            "F12" => "\x1b[24~",
            _ => text.filter(|s| !s.is_empty() && !s.chars().any(char::is_control))?,
        }
        .into(),
    )
}

#[derive(Clone, PartialEq)]
struct Run {
    row: usize,
    col: usize,
    text: String,
    class: String,
    fg: Option<Color>,
    bg: Option<Color>,
}
fn color(value: &str) -> Option<Color> {
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
    Some(Color(r, g, b, 255))
}

fn runs(s: &State, window: u32) -> Vec<Run> {
    let Some(grid) = s
        .terminal
        .groups
        .selected(window)
        .and_then(|id| s.terminal.session(id))
        .and_then(|v| v.grid.as_ref())
    else {
        return vec![];
    };
    let mut runs = Vec::new();
    grid.with_frame(|lines, cursor| {
        for (row, line) in lines.iter().enumerate() {
            for span in line {
                let r = span.rendition();
                let mut class = "terminal-native-run".to_owned();
                if span.bold {
                    class.push_str(" term-bold");
                }
                if r.italic {
                    class.push_str(" term-italic");
                }
                if r.underline.is_some() {
                    class.push_str(" term-underline");
                }
                if r.strikeout {
                    class.push_str(" term-strike");
                }
                if span.ink.is_some_and(|ink| ink.is_dim()) {
                    class.push_str(" term-dim");
                }
                runs.push(Run {
                    row,
                    col: span.col,
                    text: span.text.clone(),
                    class,
                    fg: color(&span.color),
                    bg: color(&span.background),
                });
            }
        }
        if let Some((row, col)) = cursor {
            use arcnix_core::desktop::server_apps::CursorStyle;
            let appearance = &server_apps_ui::current(s).app_settings.terminal;
            let kind = match appearance.cursor_style {
                CursorStyle::Block => "block",
                CursorStyle::Bar => "bar",
                CursorStyle::Underline => "underline",
            };
            runs.push(Run {
                row,
                col,
                text: String::new(),
                class: format!("terminal-native-cursor cursor-{kind}"),
                fg: None,
                bg: None,
            });
        }
    });
    runs
}

pub(super) fn surface(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    widget(move |scope| {
        let node = scope.cage(None);
        let cell = scope.cage((0., 0.));
        let size = scope.cage((0., 0.));
        let last = std::cell::Cell::new(None);
        let resize_ui = ui.clone();
        scope.effect(move || {
            let (w, h): (f64, f64) = size.get();
            let (cw, ch): (f64, f64) = cell.get();
            if w <= 0. || h <= 0. || cw <= 0. || ch <= 0. {
                return;
            }
            let Some((epoch, id)) = state.with(|s| {
                let id = s.terminal.groups.selected(window)?;
                (surface_visible(s, window) && session_status(s, id) == Some(Status::Running))
                    .then_some((s.epoch, id))
            }) else {
                last.set(None);
                return;
            };
            let columns = ((w / cw).floor() as u32).clamp(2, 500);
            let rows = ((h / ch).floor() as u32).clamp(1, 300);
            let current = Some((epoch, id, columns, rows));
            if last.replace(current) != current {
                resize_ui.send(Action::Terminal(TerminalAction::Resize {
                    id,
                    columns,
                    rows,
                }));
            }
        });
        let revision = state
            .map(move |s| {
                s.terminal
                    .groups
                    .selected(window)
                    .and_then(|id| s.terminal.session(id))
                    .map(|session| {
                        (
                            s.epoch,
                            session.id,
                            session.sequence,
                            server_apps_ui::current(s)
                                .app_settings
                                .terminal
                                .cursor_style,
                        )
                    })
            })
            .with_partial_eq();
        let frame = scope.bond(move || {
            let _ = revision.get();
            state.with_untracked(|s| runs(s, window))
        });
        view()
            .class("terminal-owned-surface terminal-native")
            .focus(FocusMode::TabStop)
            .node_ref(node)
            .name(i18n::bind("Terminal"))
            .on(EventKind::FocusChanged, move |event| {
                if let Event::FocusChanged(focused) = event
                    && let Some(id) = node.get()
                {
                    state.revise(|s| {
                        if focused {
                            s.terminal.native_focus = Some((id, window))
                        } else if s.terminal.native_focus == Some((id, window)) {
                            s.terminal.native_focus = None;
                        }
                    })
                }
            })
            .on(EventKind::Resize, move |event| {
                if let Event::Resize { size: rect, .. } = event {
                    size.revise(|v| *v = (rect.width, rect.height));
                }
            })
            .fill((
                view()
                    .class("terminal-native-measure")
                    .on(EventKind::Resize, move |event| {
                        if let Event::Resize { size: rect, .. } = event {
                            cell.revise(|v| *v = (rect.width / 10., rect.height));
                        }
                    })
                    .fill(text().content("0000000000")),
                each(frame)
                    .key(|run| (run.row, run.col, run.text.is_empty()))
                    .children(move |item| {
                        let run = item.value;
                        text()
                            .class(run.map(|r| r.class.clone()))
                            .content(run.map(|r| r.text.clone()))
                            .style(run.map(move |r| {
                                let (w, h) = cell.get();
                                let mut style = Style::new()
                                    .left(Length::Px(r.col as f64 * w))
                                    .top(Length::Px(r.row as f64 * h))
                                    .height(Length::Px(h));
                                if r.text.is_empty() {
                                    style = style.width(Length::Px(w));
                                }
                                if let Some(c) = r.fg {
                                    style = style.color(c);
                                }
                                if let Some(c) = r.bg {
                                    style = style.background(c);
                                }
                                style
                            }))
                    }),
            ))
            .show_in(scope)
    })
}

#[test]
fn keys_respect_terminal_modes_and_leave_reverse_tab_for_focus() {
    let key = |key| KeyboardInput {
        key,
        ..Default::default()
    };
    assert_eq!(
        encode(key("ArrowUp"), None, true).as_deref(),
        Some("\x1bOA")
    );
    assert_eq!(
        encode(key("ArrowUp"), None, false).as_deref(),
        Some("\x1b[A")
    );
    assert_eq!(
        encode(
            KeyboardInput {
                control: true,
                ..key("c")
            },
            None,
            false
        )
        .as_deref(),
        Some("\x03")
    );
    assert_eq!(encode(key("中"), Some("中"), false).as_deref(), Some("中"));
    assert_eq!(
        encode(
            KeyboardInput {
                shift: true,
                ..key("Tab")
            },
            None,
            false
        ),
        None
    );
}
