//! One Glitty model per transport. The worker feeds VT even while the tab is hidden.
use std::sync::{Arc, Mutex};
use std::time::Instant;

use arcnix_core::automation::copilot::redaction::{CONTEXT_AFTER, CONTEXT_BEFORE};
use glitty_core::{Geometry, SessionOptions, TerminalModel};
use serde_json::{Value, json};

use super::terminal_worker::InputPort;

#[derive(Clone)]
pub struct Grid(Arc<Mutex<Screen>>);
struct Screen {
    model: TerminalModel,
    suggestions: Option<glitty_core::suggestions::History>,
    colors: Option<super::terminal_colors::Colors>,
    dirty: bool,
    previous: Vec<Vec<glitty_core::Span>>,
    cursor: Option<(usize, usize)>,
    #[cfg(all(windows, feature = "native-desktop"))]
    scroll_state: (bool, bool),
}

fn geometry(cols: u32, rows: u32) -> Geometry {
    Geometry::new(cols as u16, rows as u16, 8., 16.)
}

impl Grid {
    pub fn new(cols: u32, rows: u32) -> Self {
        let mut model = TerminalModel::new(
            geometry(cols, rows),
            SessionOptions {
                history: 5000,
                ..Default::default()
            },
        );
        model.set_kitty_keyboard(false);
        Self(Arc::new(Mutex::new(Screen {
            model,
            colors: None,
            suggestions: None,
            dirty: false,
            previous: vec![],
            cursor: None,
            #[cfg(all(windows, feature = "native-desktop"))]
            scroll_state: (false, false),
        })))
    }

    pub fn suggestions(&self, enabled: bool) {
        let mut s = self.0.lock().unwrap();
        if enabled != s.suggestions.is_some() {
            s.suggestions = enabled.then(Default::default);
        }
    }

    // Only a physical Enter at a visibly echoed prompt may populate history.
    // Holding the model lock prevents a worker echo from changing the row.
    pub fn submit(&self, port: &InputPort) -> bool {
        let mut s = self.0.lock().unwrap();
        if !port.write(b"\r") {
            return false;
        }
        let Screen {
            model, suggestions, ..
        } = &mut *s;
        if let Some(history) = suggestions {
            model.remember_command(history);
        }
        true
    }

    pub fn accept(&self, port: &InputPort, revision: u64, suffix: &str) -> bool {
        let s = self.0.lock().unwrap();
        let Some(history) = s.suggestions.as_ref() else {
            return true;
        };
        let Some(proposal) = s.model.command_suggestion(history) else {
            return true;
        };
        // An obsolete proposal is acknowledged without writing any bytes.
        if proposal != suffix || s.model.snapshot_frame().revision != revision {
            return true;
        }
        port.write(proposal.as_bytes())
    }

    pub fn advance(
        &self,
        bytes: &[u8],
        resize: Option<(u32, u32)>,
        ended: bool,
        _now: Instant,
        input: &InputPort,
    ) -> anyhow::Result<bool> {
        let mut s = self.0.lock().unwrap();
        let colors = input.shown_in();
        let changed = s.colors != colors;
        if changed && let Some(c) = colors {
            s.model.set_palette(c.palette());
            s.colors = colors;
        }
        let syncing = s.model.synchronizing();
        if let Some((cols, rows)) = resize {
            s.model.resize(geometry(cols, rows));
            s.previous.clear();
        }
        let mut replies = s.model.feed(bytes);
        replies.extend(if ended {
            s.model.finish()
        } else {
            s.model.flush_expired_sync()
        });
        anyhow::ensure!(
            replies.is_empty() || input.write(&replies),
            "Terminal response queue is full"
        );
        if !changed
            && resize.is_none()
            && (s.model.synchronizing() || (bytes.is_empty() && !syncing))
        {
            return Ok(false);
        }
        Ok(!std::mem::replace(&mut s.dirty, true))
    }

    pub fn scroll(&self, delta: i32) {
        let mut s = self.0.lock().unwrap();
        s.model.scroll(if delta == 0 {
            -5000
        } else {
            delta.clamp(-5000, 5000)
        });
        s.dirty = true;
    }

    pub fn clear(&self) {
        let mut s = self.0.lock().unwrap();
        s.model.clear();
        s.dirty = true;
    }

    pub fn transcript(&self, tab: u64, count: usize) -> Value {
        let mut buffer = self.0.lock().unwrap().model.capture();
        let mut rows = Vec::new();
        buffer.for_each_line(|text, _| {
            rows.push(text.to_owned());
            true
        });
        while rows.last().is_some_and(|l| l.trim().is_empty()) {
            rows.pop();
        }
        let take = |lines: &[String], limit: usize, mut bytes: usize| {
            lines
                .iter()
                .rev()
                .take(limit)
                .take_while(|l| {
                    if l.len() >= bytes {
                        return false;
                    }
                    bytes -= l.len() + 1;
                    true
                })
                .count()
        };
        let start = rows.len() - take(&rows, count, 65536);
        let before = take(&rows[..start], 200, 16384);
        let mut result = json!({"tab":tab.to_string(),"lines":&rows[start..],CONTEXT_AFTER:[]});
        if before > 0 || (start == 0 && buffer.base() == 0) {
            result[CONTEXT_BEFORE] = json!(&rows[start - before..start]);
        }
        result
    }

    /// Project only the most recent frame, never scrollback or pending input.
    pub(super) fn with_frame(
        &self,
        f: impl FnOnce(&[Vec<glitty_core::Span>], Option<(usize, usize)>),
    ) {
        let screen = self.0.lock().unwrap();
        f(&screen.previous, screen.cursor);
    }

    #[cfg(all(windows, feature = "native-desktop"))]
    pub(super) fn scroll_state(&self) -> (bool, bool) {
        self.0.lock().unwrap().scroll_state
    }
    #[cfg(all(windows, feature = "native-desktop"))]
    pub(super) fn bracketed_paste(&self) -> bool {
        self.0.lock().unwrap().model.input_modes().bracketed_paste
    }
    #[cfg(all(windows, feature = "native-desktop"))]
    pub(super) fn application_cursor(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .model
            .input_modes()
            .application_cursor
    }

    #[cfg(test)]
    pub(super) fn frame_text(&self) -> String {
        let screen = self.0.lock().unwrap();
        let mut output = String::new();
        for row in &screen.previous {
            for span in row {
                output.push_str(&span.text);
            }
            output.push('\n');
        }
        output.truncate(output.trim_end().len());
        output
    }

    pub fn take(&self) -> Option<String> {
        let mut s = self.0.lock().unwrap();
        if !std::mem::take(&mut s.dirty) {
            return None;
        }
        let mut f = s.model.snapshot_frame();
        if let Some(c) = s.colors {
            glitty_core::colors::Settings {
                minimum_contrast_ratio: 5.,
                ..Default::default()
            }
            .paint_with(&mut f, c.palette());
        }
        let modes = s.model.input_modes();
        let mut lines = vec![];
        for (i, line) in f.lines.iter().enumerate() {
            if s.previous.get(i) == Some(line) {
                continue;
            }
            let runs: Vec<_> = line
                .iter()
                .map(|span| {
                    let r = span.rendition();
                    let style = u8::from(span.bold)
                        | u8::from(r.italic) << 1
                        | u8::from(r.underline.is_some()) << 2
                        | u8::from(r.strikeout) << 3
                        | u8::from(span.ink.is_some_and(|ink| ink.is_dim())) << 4;
                    (&span.text, span.col, &span.color, &span.background, style)
                })
                .collect();
            lines.push((i, runs));
        }
        let suggestion = s
            .suggestions
            .as_ref()
            .and_then(|h| s.model.command_suggestion(h));
        let packet = json!({"revision":f.revision, "suggestion":suggestion,"cols":f.cols,"rows":f.lines.len(),"history":f.top-f.base+f.scrollback,
            "offset":f.scrollback,"cursor":f.cursor.map(|(y,x)|(x,y)),"alternate":f.alternate,
            "app_cursor":modes.application_cursor,"bracketed":modes.bracketed_paste,
            "mouse":modes.mouse,"sgr_mouse":modes.sgr_mouse,"drag":modes.drag,"motion":modes.motion,
            "focus":modes.focus,"lines":lines});
        #[cfg(all(windows, feature = "native-desktop"))]
        {
            s.scroll_state = (f.alternate, f.scrollback != 0);
        }
        s.cursor = f.cursor;
        s.previous = f.lines;
        drop(s);
        Some(packet.to_string())
    }
}

#[test]
fn fragmented_utf8_and_retained_history() -> anyhow::Result<()> {
    let grid = Grid::new(80, 4);
    let port = InputPort::for_test();
    for byte in "中文\r\n2\r\n3\r\n4\r\n5".as_bytes() {
        grid.advance(&[*byte], None, false, Instant::now(), &port)?;
    }
    assert_eq!(grid.transcript(1, 5)["lines"][0], "中文");
    grid.scroll(1);
    assert_eq!(
        serde_json::from_str::<Value>(&grid.take().unwrap())?["offset"],
        1
    );
    assert!(grid.take().is_none());
    assert!(grid.frame_text().starts_with("中文"));
    assert!(!grid.frame_text().contains('5'));
    Ok(())
}

#[test]
fn native_frame_keeps_ansi_runs_and_cursor_together() -> anyhow::Result<()> {
    let grid = Grid::new(80, 4);
    let port = InputPort::for_test();
    grid.advance(
        b"abc\x1b[1;31mRED\x1b[0m",
        None,
        false,
        Instant::now(),
        &port,
    )?;
    grid.take().unwrap();
    grid.with_frame(|rows, cursor| {
        assert_eq!(cursor, Some((0, 6)));
        let red = rows[0].iter().find(|span| span.text == "RED").unwrap();
        assert_eq!(red.col, 3);
        assert!(red.bold);
        assert_ne!(red.color, rows[0][0].color);
    });
    grid.advance(b"\x1b[?25l", None, false, Instant::now(), &port)?;
    grid.take().unwrap();
    grid.with_frame(|_, cursor| assert_eq!(cursor, None));
    Ok(())
}
