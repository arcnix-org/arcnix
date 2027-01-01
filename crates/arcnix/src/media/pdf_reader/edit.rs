//! PDF edits are validated off the UI thread before replacing the live page.
use std::collections::VecDeque;

use anyhow::{Context, ensure};
use hayro::hayro_interpret::TransformExt;
use hayro::kurbo::Point;
use syntra_pdf_core::Edit;

use super::*;

#[derive(Clone)]
pub(crate) struct Snapshot {
    id: u64,
    data: PdfData,
    // The original is covered by the reader's source reservation.
    _lease: Option<Arc<resources::Lease>>,
}
impl Snapshot {
    pub(super) fn id(&self) -> u64 {
        self.id
    }
    pub(crate) fn bytes(&self) -> &[u8] {
        self.data.as_ref()
    }
}

pub enum Change {
    Undo,
    Redo,
    Rotate(i64),
    Move(usize),
    Delete,
    Highlight([f64; 4]),
    Text([f64; 2], String),
}
pub struct Changed {
    pub(super) snapshot: Snapshot,
    pub(super) page: usize,
    pub(super) total: usize,
    pub(super) rendered: RenderedPage,
    pub(super) undo: bool,
    pub(super) redo: bool,
}

pub(super) struct History {
    pub(super) current: Snapshot,
    previous: VecDeque<(Snapshot, usize)>,
    next: Vec<(Snapshot, usize)>,
    serial: u64,
    protected: bool,
}

impl History {
    pub(super) fn new(data: PdfData, protected: bool) -> Self {
        Self {
            current: Snapshot {
                id: 0,
                data,
                _lease: None,
            },
            previous: VecDeque::new(),
            next: Vec::new(),
            serial: 0,
            protected,
        }
    }
    pub(super) fn apply(
        &mut self,
        pdf: &mut Pdf,
        number: usize,
        change: Change,
        budget: &resources::Budget,
    ) -> anyhow::Result<Changed> {
        ensure!(!self.protected, "Encrypted PDF is read-only");
        let index = number.checked_sub(1).context("Invalid page")?;
        let (snapshot, target) = match &change {
            Change::Undo => self.previous.back().cloned().context("Nothing to undo")?,
            Change::Redo => self.next.last().cloned().context("Nothing to redo")?,
            _ => {
                let page = pdf.pages().get(index).context("Invalid page")?;
                let (w, h) = page.render_dimensions();
                let inverse = page.initial_transform(true).to_kurbo().inverse();
                let point =
                    |x: f64, y: f64| inverse * Point::new(x * f64::from(w), y * f64::from(h));
                let mut target = number;
                let mut font: &[u8] = &[];
                let op = match &change {
                    Change::Rotate(degrees) => Edit::Rotate { degrees: *degrees },
                    Change::Move(to) => {
                        target = *to + 1;
                        Edit::Move { to: *to }
                    }
                    Change::Delete => {
                        target = number.min(pdf.pages().len() - 1);
                        Edit::Delete
                    }
                    Change::Highlight([x, y, u, v]) => {
                        let a = point(*x, *y);
                        let b = point(*u, *v);
                        Edit::Highlight {
                            x: a.x.min(b.x) as f32,
                            y: a.y.min(b.y) as f32,
                            width: (b.x - a.x).abs() as f32,
                            height: (b.y - a.y).abs() as f32,
                        }
                    }
                    Change::Text([x, y], text) => {
                        let p = point(*x, *y);
                        font = if text.is_ascii() {
                            include_bytes!("../../../assets/pdf-fonts/syntra-compact.ttf")
                        } else {
                            include_bytes!("../../../assets/pdf-fonts/syntra-cjk.ttf")
                        };
                        Edit::Text {
                            x: p.x as f32,
                            y: p.y as f32,
                            size: 14.,
                            color: [0.1, 0.15, 0.22],
                            text: text.clone(),
                        }
                    }
                    _ => unreachable!(),
                };
                let bytes = syntra_pdf_core::edit(self.current.bytes(), index, op, font)?;
                ensure!(bytes.len() <= LIMIT, "Edited PDF exceeds 64 MiB.");
                let lease = budget
                    .revision(bytes.capacity())
                    .context("PDF history limit reached. Save and reopen the document.")?;
                (
                    Snapshot {
                        id: self.serial + 1,
                        data: bytes.into(),
                        _lease: Some(Arc::new(lease)),
                    },
                    target,
                )
            }
        };
        let candidate = Pdf::new_with_password(snapshot.data.clone(), "")
            .map_err(|_| anyhow::anyhow!("Could not reopen edited PDF."))?;
        let total = candidate.pages().len();
        let rendered = render(
            candidate
                .pages()
                .get(target - 1)
                .context("Invalid edited page")?,
            budget,
        )?;
        let old = (
            std::mem::replace(&mut self.current, snapshot.clone()),
            number,
        );
        *pdf = candidate;
        match change {
            Change::Undo => {
                self.previous.pop_back();
                self.next.push(old);
            }
            Change::Redo => {
                self.next.pop();
                self.previous.push_back(old);
            }
            _ => {
                self.serial += 1;
                self.next.clear();
                self.previous.push_back(old);
            }
        }
        while self.previous.len() > 20
            || self
                .previous
                .iter()
                .map(|v| v.0.bytes().len())
                .sum::<usize>()
                > 64 * 1024 * 1024
        {
            self.previous.pop_front();
        }
        Ok(Changed {
            snapshot,
            page: target,
            total,
            rendered,
            undo: !self.previous.is_empty(),
            redo: !self.next.is_empty(),
        })
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
pub(super) enum Tool {
    #[default]
    Select,
    Highlight,
    Text,
}

fn editable(s: &State, window: u32) -> bool {
    let doc = s.office.selected(window);
    !doc.pdf.protected
        && (doc.remote().is_some() || s.local_desktop == Some(local_desktop::Target::Native))
}
fn change(ui: &Ui, window: u32, make: impl FnOnce(&Document) -> Option<Change>) {
    ui.state.revise(|s| {
        if !editable(s, window) || s.dialog.is_some() {
            return;
        }
        let doc = s.office.selected_mut(window);
        if doc.is_saving() || !doc.pdf.ready() || !doc.pdf.editing {
            return;
        }
        let r = &mut doc.pdf;
        if let Some(change) = make(r) {
            doc.error.clear();
            r.send(Command::Change(r.page, change));
            r.changing = r.busy;
        }
    })
}

pub(super) fn toggle(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    when(
        state.map(move |s| editable(s, window) && s.office.selected(window).pdf.total > 0),
        move || {
            sapid::button()
                .class("button pdf-edit")
                .label(i18n::bind("Edit PDF"))
                .pressed(state.map(move |s| s.office.selected(window).pdf.editing))
                .on_press(move || {
                    state.revise(|s| {
                        let r = &mut s.office.selected_mut(window).pdf;
                        r.editing = !r.editing;
                        r.tool = Tool::Select;
                    })
                })
        },
    )
}
pub(super) fn toolbar(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    let edit_ui = ui.clone();
    fragment((
        when(
            state.map(move |s| s.office.selected(window).pdf.editing),
            move || {
                let ui = edit_ui.clone();
                let action = |name: &'static str,
                              class: &'static str,
                              enabled: fn(&Document) -> bool,
                              op: fn(&Document) -> Change| {
                    let ui = ui.clone();
                    sapid::button()
                        .class(class)
                        .label(i18n::bind(name))
                        .enabled(state.map(move |s| {
                            let d = s.office.selected(window);
                            !d.is_saving() && d.pdf.ready() && enabled(&d.pdf)
                        }))
                        .on_press(move || change(&ui, window, |r| enabled(r).then(|| op(r))))
                };
                let tool = |name: &'static str, class: &'static str, mode: Tool| {
                    sapid::button()
                        .class(class)
                        .label(i18n::bind(name))
                        .pressed(state.map(move |s| s.office.selected(window).pdf.tool == mode))
                        .on_press(move || {
                            state.revise(|s| {
                                let r = &mut s.office.selected_mut(window).pdf;
                                r.tool = if r.tool == mode { Tool::Select } else { mode };
                            })
                        })
                };
                let save = ui.clone();
                let copy = ui.clone();
                let can_save = state.map(move |s| {
                    let d = s.office.selected(window);
                    d.pdf.ready() && !d.is_saving() && d.dirty
                });
                col().class("pdf-edit-bar").fill((
                    row().class("pdf-edit-actions").fill((
                        action("Undo", "button pdf-undo", |r| r.undo, |_| Change::Undo),
                        action("Redo", "button pdf-redo", |r| r.redo, |_| Change::Redo),
                        action(
                            "Rotate left",
                            "button pdf-left",
                            |_| true,
                            |_| Change::Rotate(-90),
                        ),
                        action(
                            "Rotate right",
                            "button pdf-right",
                            |_| true,
                            |_| Change::Rotate(90),
                        ),
                        action(
                            "Move earlier",
                            "button pdf-earlier",
                            |r| r.page > 1,
                            |r| Change::Move(r.page - 2),
                        ),
                        action(
                            "Move later",
                            "button pdf-later",
                            |r| r.page < r.total,
                            |r| Change::Move(r.page),
                        ),
                        action(
                            "Delete page",
                            "button pdf-delete",
                            |r| r.total > 1,
                            |_| Change::Delete,
                        ),
                        tool("Highlight", "button pdf-highlight", Tool::Highlight),
                        tool("Add text", "button pdf-text", Tool::Text),
                        sapid::button()
                            .class("button primary pdf-save")
                            .label(i18n::bind("Save"))
                            .enabled(can_save)
                            .on_press(move || office_reader::save_pdf(&save, window, false)),
                        sapid::button()
                            .class("button pdf-copy")
                            .label(i18n::bind("Save as…"))
                            .enabled(state.map(move |s| {
                                let d = s.office.selected(window);
                                d.pdf.ready() && !d.is_saving()
                            }))
                            .on_press(move || office_reader::save_pdf(&copy, window, true)),
                    )),
                    when(
                        state.map(move |s| s.office.selected(window).pdf.tool == Tool::Text),
                        move || {
                            row().class("pdf-note").fill((
                                input()
                                    .class("pdf-note-text")
                                    .name(i18n::bind("Annotation text"))
                                    .value(
                                        state.map(move |s| {
                                            s.office.selected(window).pdf.note.clone()
                                        }),
                                    )
                                    .on(value_changed, move |e| {
                                        if let Event::ValueChanged { value, .. } = e {
                                            state.revise(|s| {
                                                s.office.selected_mut(window).pdf.note = value
                                            })
                                        }
                                    }),
                                text().content(i18n::bind("Click the page to place text.")),
                            ))
                        },
                    ),
                    when(
                        state.map(move |s| s.office.selected(window).pdf.tool == Tool::Highlight),
                        || {
                            text()
                                .class("pdf-note")
                                .content(i18n::bind("Drag on the page to highlight."))
                        },
                    ),
                    input()
                        .class("hidden pdf-placement")
                        .on(value_changed, move |e| {
                            if let Event::ValueChanged { value, .. } = e
                                && let Ok((id, page, coords)) =
                                    serde_json::from_str::<(String, usize, [f64; 4])>(&value)
                                && coords.iter().all(|v| (0.0..=1.0).contains(v))
                            {
                                change(&ui, window, |r| {
                                    if r.serial != id.parse().ok() || page != r.page {
                                        return None;
                                    }
                                    match r.tool {
                                        Tool::Highlight => Some(Change::Highlight(coords)),
                                        Tool::Text if !r.note.trim().is_empty() => Some(
                                            Change::Text([coords[0], coords[1]], r.note.clone()),
                                        ),
                                        _ => None,
                                    }
                                });
                            }
                        }),
                ))
            },
        ),
        when(
            state.map(move |s| {
                let d = s.office.selected(window);
                !d.error.is_empty()
                    || d.pdf.changing
                    || (!d.pdf.error.is_empty() && d.pdf.rendered.is_some())
            }),
            move || {
                text()
                    .class("office-message")
                    .content(i18n::bind(state.map(move |s| {
                        let d = s.office.selected(window);
                        if d.pdf.changing {
                            "Editing PDF…".into()
                        } else if !d.pdf.error.is_empty() {
                            d.pdf.error.clone()
                        } else {
                            d.error.clone()
                        }
                    })))
            },
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_edits_are_transactional_and_history_branches_are_distinct() {
        let budget = resources::Budget::default();
        let data = PdfData::from(pdf_fixture(0));
        let mut pdf = Pdf::new_with_password(data.clone(), "").unwrap();
        let mut history = History::new(data.clone(), false);
        assert!(history.apply(&mut pdf, 1, Change::Delete, &budget).is_err());
        assert_eq!(history.current.bytes(), data.as_ref());
        assert!(history.previous.is_empty());
        let changed = history
            .apply(&mut pdf, 1, Change::Rotate(90), &budget)
            .unwrap();
        assert!(changed.undo && !changed.redo);
        assert_eq!(pdf.pages()[0].render_dimensions(), (480., 360.));
        let first = changed.snapshot.id();
        drop(changed);
        let restored = history.apply(&mut pdf, 1, Change::Undo, &budget).unwrap();
        assert_eq!(restored.snapshot.bytes(), data.as_ref());
        assert!(restored.redo && !restored.undo);
        drop(restored);
        let branch = history
            .apply(&mut pdf, 1, Change::Rotate(-90), &budget)
            .unwrap();
        assert_ne!(branch.snapshot.id(), first);
        assert!(!branch.redo);
        drop(branch);
        drop(history);
        assert_eq!(budget.usage(), (0, 0, 0));
    }

    #[test]
    fn protected_documents_reject_mutations_even_if_the_toolbar_is_bypassed() {
        let data = PdfData::from(pdf_fixture(0));
        let mut pdf = Pdf::new_with_password(data.clone(), "").unwrap();
        let mut history = History::new(data, true);
        assert!(
            history
                .apply(
                    &mut pdf,
                    1,
                    Change::Rotate(90),
                    &resources::Budget::default()
                )
                .is_err()
        );
        assert!(history.previous.is_empty());
    }
}
