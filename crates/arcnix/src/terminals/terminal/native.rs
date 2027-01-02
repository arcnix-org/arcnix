//! Native projections of the same Glitty frame consumed by terminal.js.
#[cfg(any(test, all(windows, feature = "native-desktop")))]
use glory::render::KeyboardInput;
use glory::render::{EventKind, FocusMode};
use glory::style::{Color, Length, Style};

use super::*;

#[cfg(all(windows, feature = "native-desktop"))]
fn focused(s: &State) -> Option<(glory::render::NodeId, u64, u64)> {
    let (focus, window) = s.terminal.native_focus?;
    let session = &s.terminal.active;
    if !s.terminal_available()
        || s.background
        || s.fingerprint.is_some()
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
    Some((focus, s.epoch, session.id))
}

#[cfg(all(windows, feature = "native-desktop"))]
pub(crate) fn key(
    ui: &Ui,
    from: glory::render::NodeId,
    key: KeyboardInput<'_>,
    text: Option<&str>,
) -> bool {
    use arcnix_core::desktop::desktop_shortcuts::{Action as Shortcut, Scope as KeyScope};
    let Some((focus, _, id)) = ui.state.with(focused) else {
        return false;
    };
    if focus != from || key.composing || ui.state.with(|s| !s.terminal.preedit.is_empty()) {
        return false;
    }
    let mut chord = String::new();
    for (enabled, prefix) in [
        (key.control, "Ctrl+"),
        (key.alt, "Alt+"),
        (key.shift, "Shift+"),
        (key.meta, "Meta+"),
    ] {
        if enabled {
            chord.push_str(prefix);
        }
    }
    if key.key.len() == 1 {
        chord.push_str(&key.key.to_ascii_uppercase());
    } else {
        chord.push_str(key.key);
    }
    let action = ui
        .state
        .with(|s| desktop_shortcuts_ui::keys(s).action(KeyScope::Terminal, &chord));
    let shortcut = match action {
        Some(Shortcut::TerminalPaste) => {
            ui.terminal_paste(id);
            return true;
        }
        Some(Shortcut::TerminalCopy | Shortcut::TerminalInterrupt)
            if action == Some(Shortcut::TerminalCopy) || ui.state.with(|s| s.terminal.selected) =>
        {
            let text = ui.state.with(|s| selected_text(&s.terminal.active));
            if !text.is_empty() {
                dispatch_input(ui, Input::Copy { id, text }, id, true);
            }
            return true;
        }
        Some(Shortcut::TerminalContext) => {
            let selection = ui.state.with(|s| selected_text(&s.terminal.active));
            dispatch_input(
                ui,
                Input::Context {
                    id,
                    too_large: selection.len() > 65536,
                    selection,
                    tab: false,
                },
                id,
                true,
            );
            return true;
        }
        Some(Shortcut::TerminalSelectAll) => {
            ui.state
                .revise(|s| s.terminal.active.select_frame(Range::all()));
            return true;
        }
        Some(Shortcut::TerminalNewTab) => Some("new_tab"),
        Some(Shortcut::TerminalCloseTab) => Some("close_tab"),
        Some(Shortcut::TerminalNextTab) => Some("next_tab"),
        Some(Shortcut::TerminalPreviousTab) => Some("previous_tab"),
        Some(Shortcut::TerminalClear) => Some("clear"),
        Some(Shortcut::TerminalAssistant) => Some("assistant"),
        _ => None,
    };
    if let Some(name) = shortcut {
        dispatch_input(
            ui,
            Input::Shortcut {
                id,
                action: name.into(),
            },
            id,
            true,
        );
        return true;
    }
    if key.meta || key.alt && !key.control {
        return false;
    }
    let accepted = ui.state.with(|s| {
        let grid = s.terminal.grid.as_ref()?;
        let port = s.terminal.input_port.as_ref()?;
        if action == Some(Shortcut::TerminalInterrupt) {
            return Some(port.write(b"\x03"));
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
    if accepted == Some(true)
        && ui
            .state
            .with(|s| s.terminal.grid.as_ref().is_some_and(|g| g.scroll_state().1))
    {
        dispatch_input(ui, Input::Scroll { id, delta: 0 }, id, true);
    }
    if accepted.is_some() && ui.state.with(|s| s.terminal.selected) {
        ui.state
            .revise(|s| s.terminal.active.select_frame(Range::default()));
    }
    accepted.is_some()
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Range {
    start: (usize, usize),
    end: (usize, usize),
}
impl Range {
    pub(super) fn all() -> Self {
        Self {
            start: (0, 0),
            end: (usize::MAX, usize::MAX),
        }
    }
    fn contains(self, row: usize, col: usize, width: usize) -> bool {
        let first = self.start.min(self.end);
        let last = self.start.max(self.end);
        first != last && (row, col) < last && (row, col + width) > first
    }
}
impl SessionState {
    pub(super) fn select_frame(&mut self, range: Range) {
        self.range = range;
        self.selected = range.start != range.end;
        self.copied = false;
    }
}
fn chunks(
    text: &str,
    row: usize,
    start: usize,
    range: Range,
    mut emit: impl FnMut(usize, &str, bool),
) {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    if range.start == range.end {
        emit(start, text, false);
        return;
    }
    let mut col = start;
    let mut piece = None;
    for (at, g) in text.grapheme_indices(true) {
        let width = g.width();
        let selected = range.contains(row, col, width);
        if let Some((index, left, active)) = piece
            && active != selected
        {
            emit(left, &text[index..at], active);
            piece = None;
        }
        piece.get_or_insert((at, col, selected));
        col += width;
    }
    if let Some((index, left, active)) = piece {
        emit(left, &text[index..], active);
    }
}

#[cfg(any(test, all(windows, feature = "native-desktop")))]
fn selected_text(session: &SessionState) -> String {
    use unicode_width::UnicodeWidthStr;
    let mut result = String::new();
    let range = session.range;
    if let Some(grid) = &session.grid {
        grid.with_frame(|lines, _| {
            for (row, line) in lines.iter().enumerate() {
                let first = range.start.min(range.end);
                if row < first.0 || row > range.start.max(range.end).0 {
                    continue;
                }
                if row > first.0 {
                    result.push('\n');
                }
                let mut next = if row == first.0 { first.1 } else { 0 };
                for span in line {
                    chunks(&span.text, row, span.col, range, |col, text, selected| {
                        if selected {
                            result.extend(std::iter::repeat_n(' ', col.saturating_sub(next)));
                            result.push_str(text);
                            next = col + text.width();
                        }
                    });
                }
                if result.len() > 65536 {
                    break;
                }
            }
        });
    }
    result.trim_end_matches('\n').to_owned()
}

#[cfg(any(test, all(windows, feature = "native-desktop")))]
fn paste_packet(text: &str, bracketed: bool, submit: bool) -> String {
    let mut value = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        value = format!("\x1b[200~{}\x1b[201~", value.replace('\x1b', ""));
    }
    if submit {
        value.push('\r');
    }
    value
}
#[cfg(all(windows, feature = "native-desktop"))]
pub(super) fn ready_for_paste(s: &State) -> bool {
    s.terminal.status == Status::Running
        && s.terminal_available()
        && !s.background
        && s.dialog.is_none()
        && s.fingerprint.is_none()
        && surface_visible(s, s.terminal.groups.current)
        && s.terminal.grid.is_some()
        && s.terminal.input_port.is_some()
}

#[cfg(all(windows, feature = "native-desktop"))]
pub(super) fn write_paste(session: &SessionState, text: &str, submit: bool) -> bool {
    let (Some(grid), Some(port)) = (&session.grid, &session.input_port) else {
        return false;
    };
    text.is_empty() || port.write(paste_packet(text, grid.bracketed_paste(), submit).as_bytes())
}

#[cfg(all(windows, feature = "native-desktop"))]
pub(super) fn flush_paste(ui: &Ui) {
    let packet = ui.state.with(|s| {
        let session = &s.terminal.active;
        if session.paste.is_empty() || !ready_for_paste(s) {
            return None;
        }
        Some((
            session.id,
            session.paste_revision,
            write_paste(session, &session.paste, session.submit),
        ))
    });
    if let Some((id, revision, ok)) = packet {
        dispatch_input(ui, Input::Pasted { id, revision }, id, true);
        if !ok {
            ui.error("Terminal input buffer is full");
        }
    }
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
            b'/' => Some(String::from("\x1f")),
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
    let Some(session) = s
        .terminal
        .groups
        .selected(window)
        .and_then(|id| s.terminal.session(id))
    else {
        return vec![];
    };
    let Some(grid) = &session.grid else {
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
                chunks(
                    &span.text,
                    row,
                    span.col,
                    session.range,
                    |col, value, selected| {
                        runs.push(Run {
                            row,
                            col,
                            text: value.to_owned(),
                            class: if selected {
                                format!("{class} term-selected")
                            } else {
                                class.clone()
                            },
                            fg: if selected { None } else { color(&span.color) },
                            bg: if selected {
                                None
                            } else {
                                color(&span.background)
                            },
                        });
                    },
                );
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
            if !session.preedit.is_empty() {
                runs.push(Run {
                    row,
                    col,
                    text: session.preedit.clone(),
                    class: "terminal-native-run term-preedit".into(),
                    fg: None,
                    bg: None,
                });
                return;
            }
            let blinking = if appearance.cursor_blink {
                " blinking"
            } else {
                ""
            };
            runs.push(Run {
                row,
                col,
                text: String::new(),
                class: format!("terminal-native-cursor cursor-{kind}{blinking}"),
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
        let anchor = scope.cage(None);
        let cell = scope.cage((0., 0.));
        let size = scope.cage((0., 0.));
        let last = std::cell::Cell::new(None);
        let focus_scope = scope.clone();
        let acquired = std::cell::Cell::new(None);
        scope.effect(move || {
            let Some(target) = node.get() else { return };
            let request = state.with(|s| {
                let session = &s.terminal.active;
                if s.dialog.is_some()
                    || s.fingerprint.is_some()
                    || s.terminal.menu.is_some()
                    || s.terminal.groups.selected(window) != Some(session.id)
                    || !surface_visible(s, window)
                    || s.background
                {
                    return None;
                }
                let command = session
                    .command
                    .as_ref()
                    .filter(|c| c.id == session.id && c.kind == "focus")
                    .map(|c| c.revision);
                let page = window_tabs::page(
                    arcnix_core::desktop::server_apps::DesktopApp::Terminal,
                    window,
                );
                if server_desktop::visible(s)
                    && (s.workbench.overview.is_some()
                        || s.workspace_page != page
                            && !(s.workspace_page.base() == WorkspacePage::Editor
                                && docked(s)
                                && command.is_some()))
                {
                    return None;
                }
                Some((s.epoch, session.id, command))
            });
            let Some((epoch, id, command)) = request else {
                return;
            };
            if acquired.replace(Some((epoch, id))) != Some((epoch, id)) || command.is_some() {
                let _ = focus_scope.action(glory::render::Action::Focus(target));
                if let Some(revision) = command {
                    state.revise(|s| {
                        if s.epoch == epoch
                            && s.terminal.id == id
                            && s.terminal
                                .command
                                .as_ref()
                                .is_some_and(|c| c.revision == revision)
                        {
                            s.terminal.command = None;
                        }
                    });
                }
            }
        });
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
                            session.range,
                            session.preedit.clone(),
                            server_apps_ui::current(s)
                                .app_settings
                                .terminal
                                .cursor_blink,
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
            .class(format!(
                "terminal-owned-surface terminal-native terminal-group-{window}"
            ))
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
            .on(EventKind::PlotPointer, move |event| {
                use glory::render::PlotPointerPhase as Phase;
                let Event::PlotPointer { pointer, .. } = event else {
                    return;
                };
                let (w, h): (f64, f64) = cell.get();
                if w <= 0. || h <= 0. {
                    return;
                }
                let point = (
                    (pointer.y / h).floor() as usize,
                    (pointer.x / w).round() as usize,
                );
                let Some((epoch, id)) =
                    state.with(|s| Some((s.epoch, s.terminal.groups.selected(window)?)))
                else {
                    return;
                };
                if pointer.phase == Phase::Down {
                    anchor.revise(|a| *a = Some((epoch, id, pointer.pointer_id, point)));
                }
                let Some((initial, tab, source, start)) = anchor.get() else {
                    return;
                };
                if source != pointer.pointer_id {
                    return;
                }
                if matches!(pointer.phase, Phase::Up | Phase::Cancel) {
                    anchor.revise(|a| *a = None);
                }
                if (epoch, id) != (initial, tab)
                    || matches!(pointer.phase, Phase::Cancel | Phase::Leave)
                {
                    return;
                }
                state.revise(|s| {
                    if let Some(session) = s.terminal.session_mut(id) {
                        session.select_frame(Range { start, end: point });
                    }
                });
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
                    .key(|run| {
                        (
                            run.row,
                            run.col,
                            run.text.is_empty(),
                            run.class.contains("term-preedit"),
                        )
                    })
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

#[cfg(all(windows, feature = "native-desktop"))]
#[derive(Default)]
pub(crate) struct Composition {
    owner: Option<(glory::render::NodeId, u64, u64)>,
    blurred: bool,
}
#[cfg(all(windows, feature = "native-desktop"))]
impl Composition {
    pub(crate) fn event(
        &mut self,
        ui: &Ui,
        renderer: &glory_apace::Renderer,
        event: &wingy::event::WindowEvent,
    ) {
        use wingy::event::{Ime, WindowEvent};
        match event {
            WindowEvent::Focused(value) => self.blurred = !*value,
            WindowEvent::Ime(_) | WindowEvent::RedrawRequested => {}
            _ => return,
        }
        let target = ui.state.with(focused).filter(|_| !self.blurred);
        let actual = renderer.inspect(|doc| {
            doc.get_focussed_node_id().filter(|&id| {
                doc.matches_selector(id, ".terminal-native")
                    .unwrap_or(false)
            })
        });
        let next = target.filter(|_| actual.is_some());
        if self.owner != next {
            if let Some((_, epoch, id)) = self.owner.take() {
                ui.state.revise(|s| {
                    if s.epoch == epoch
                        && let Some(session) = s.terminal.session_mut(id)
                    {
                        session.preedit.clear();
                    }
                });
                renderer.inspect(|doc| {
                    // A newly focused editor has already acquired the platform IME.
                    if doc.get_focussed_node_id().is_none_or(|id| {
                        !doc.matches_selector(id, "input,textarea,[contenteditable]")
                            .unwrap_or(false)
                    }) {
                        doc.shell_provider.set_ime_enabled(false);
                    }
                });
            }
            if matches!(event, WindowEvent::Ime(_)) {
                return;
            }
            if next.is_some() {
                renderer.inspect(|doc| {
                    doc.shell_provider.invalidate_ime_context();
                    doc.shell_provider.set_ime_purpose(Default::default());
                    doc.shell_provider.set_ime_enabled(true);
                });
            }
            self.owner = next;
        }
        let Some(id) = actual.filter(|_| self.owner.is_some()) else {
            return;
        };
        match event {
            WindowEvent::RedrawRequested => renderer.inspect(|doc| {
                let cursor = doc
                    .query_selector_in(id, ".term-preedit,.terminal-native-cursor")
                    .ok()
                    .flatten()
                    .unwrap_or(id);
                if let Some(area) = doc.get_client_bounding_rect(cursor) {
                    doc.shell_provider.set_ime_cursor_area(
                        area.x as _,
                        area.y as _,
                        area.width as _,
                        area.height as _,
                    );
                }
            }),
            WindowEvent::Ime(Ime::Preedit(value, _)) => {
                ui.state.revise(|s| s.terminal.preedit.clone_from(value))
            }
            WindowEvent::Ime(Ime::Disabled) => ui.state.revise(|s| s.terminal.preedit.clear()),
            WindowEvent::Ime(Ime::Commit(value)) => {
                let ok = ui.state.revise(|s| {
                    s.terminal.preedit.clear();
                    s.terminal.active.select_frame(Range::default());
                    value.is_empty()
                        || s.terminal
                            .input_port
                            .as_ref()
                            .is_some_and(|p| p.write(value.as_bytes()))
                });
                if !ok {
                    ui.error("Terminal input buffer is full");
                }
            }
            _ => {}
        }
    }
}

#[test]
fn selection_tracks_columns_across_wide_and_combining_characters() {
    let mut pieces = vec![];
    chunks(
        "a中e\u{301}b",
        2,
        3,
        Range {
            start: (2, 7),
            end: (2, 5),
        },
        |col, value, active| pieces.push((col, value.to_owned(), active)),
    );
    assert_eq!(
        pieces,
        [
            (3, "a".into(), false),
            (4, "中e\u{301}".into(), true),
            (7, "b".into(), false)
        ]
    );
}
#[cfg(all(windows, feature = "native-desktop"))]
#[test]
fn native_pastes_and_enter_keep_event_order_without_redraw() {
    let mut s = State::new(Default::default(), "/".into(), String::new());
    s.connected = true;
    s.native_tick = Some(std::time::Instant::now());
    server_desktop::select_app(&mut s, WorkspacePage::Terminal);
    let port = terminal_worker::InputPort::for_test();
    let grid = Grid::new(80, 4);
    s.terminal.active = SessionState {
        id: 1,
        status: Status::Starting,
        input_port: Some(port.clone()),
        grid: Some(grid.clone()),
        ..Default::default()
    };
    assert!(stage_input(&mut s, "first".into(), true));
    assert!(port.queued_input().is_empty());
    s.terminal.status = Status::Running;
    assert!(stage_input(&mut s, "part ".into(), false));
    assert!(stage_input(&mut s, "two".into(), false));
    assert!(grid.submit(&port));
    assert_eq!(port.queued_input(), b"first\rpart two\r");
    assert!(s.terminal.paste.is_empty());
    assert!(!s.terminal.submit);
}

#[test]
fn bracketed_paste_cannot_end_early_or_submit_by_accident() {
    assert_eq!(paste_packet("a\r\nb\nc", false, false), "a\rb\rc");
    assert_eq!(
        paste_packet("x\x1b[201~", true, true),
        "\x1b[200~x[201~\x1b[201~\r"
    );
}

#[cfg(all(windows, feature = "native-desktop"))]
pub(crate) fn wheel(ui: &Ui, renderer: &glory_apace::Renderer, at: (f32, f32), amount: f64) {
    if amount == 0. {
        return;
    }
    let target = ui.state.with(|s| {
        let tab = s.terminal.groups.current;
        if s.dialog.is_some()
            || s.fingerprint.is_some()
            || s.terminal.menu.is_some()
            || s.background
            || !surface_visible(s, tab)
            || s.terminal.groups.selected(tab) != Some(s.terminal.id)
        {
            return None;
        }
        let over = renderer.inspect(|doc| {
            doc.element_from_point(at.0, at.1).is_some_and(|id| {
                doc.closest(id, &format!(".terminal-native.terminal-group-{tab}"))
                    .ok()
                    .flatten()
                    .is_some()
            })
        });
        if !over {
            return None;
        }
        let grid = s.terminal.grid.as_ref()?;
        if grid.scroll_state().0 {
            let arrow = if amount > 0. { "A" } else { "B" };
            let prefix = if grid.application_cursor() {
                "\x1bO"
            } else {
                "\x1b["
            };
            if let Some(port) = s.terminal.input_port.as_ref() {
                port.write(format!("{prefix}{arrow}").as_bytes());
            }
            return None;
        }
        Some(s.terminal.id)
    });
    if let Some(id) = target {
        dispatch_input(
            ui,
            Input::Scroll {
                id,
                delta: if amount > 0. { 3 } else { -3 },
            },
            id,
            true,
        );
    }
}

#[test]
fn copy_uses_the_highlighted_frame_and_clears_on_new_output() -> anyhow::Result<()> {
    let grid = Grid::new(80, 4);
    let port = terminal_worker::InputPort::for_test();
    grid.advance(
        "a中\x1b[31mred\x1b[0m\r\nnext".as_bytes(),
        None,
        false,
        std::time::Instant::now(),
        &port,
    )?;
    let mut session = SessionState {
        grid: Some(grid.clone()),
        ..Default::default()
    };
    session.queue_frame();
    session.select_frame(Range {
        start: (1, 2),
        end: (0, 1),
    });
    assert_eq!(selected_text(&session), "中red\nne");
    session.select_frame(Range::all());
    assert_eq!(selected_text(&session), "a中red\nnext");
    session.packets.clear();
    grid.advance(b"!", None, false, std::time::Instant::now(), &port)?;
    session.queue_frame();
    assert!(!session.selected);
    assert!(selected_text(&session).is_empty());
    Ok(())
}
