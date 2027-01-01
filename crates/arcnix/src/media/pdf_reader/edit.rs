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
    Text([f64; 2], String, f32, [f32; 3]),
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
                    Change::Text([x, y], text, size, color) => {
                        let p = point(*x, *y);
                        font = if text.is_ascii() {
                            include_bytes!("../../../assets/pdf-fonts/syntra-compact.ttf")
                        } else {
                            include_bytes!("../../../assets/pdf-fonts/syntra-cjk.ttf")
                        };
                        Edit::Text {
                            x: p.x as f32,
                            y: p.y as f32,
                            size: *size,
                            color: *color,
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
        if doc.is_saving() || !doc.pdf.ready() {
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

#[derive(serde::Deserialize)]
struct Request {
    id: String,
    page: usize,
    action: String,
    coords: Option<[f64; 4]>,
    text: Option<String>,
    size: Option<f32>,
    color: Option<[f32; 3]>,
}
impl Request {
    fn operation(self, r: &Document) -> Option<Change> {
        let coords = self
            .coords
            .filter(|a| a.iter().all(|n| (0.0..=1.0).contains(n)));
        Some(match self.action.as_str() {
            "undo" if r.undo => Change::Undo,
            "redo" if r.redo => Change::Redo,
            "left" => Change::Rotate(-90),
            "right" => Change::Rotate(90),
            "earlier" if r.page > 1 => Change::Move(r.page - 2),
            "later" if r.page < r.total => Change::Move(r.page),
            "delete" if r.total > 1 => Change::Delete,
            "highlight" => Change::Highlight(coords?),
            "text" => {
                let [x, y, ..] = coords?;
                let text = self.text?;
                let size = self.size?;
                let color = self.color?;
                if text.trim().is_empty()
                    || text.len() > 65536
                    || !(6.0..=96.).contains(&size)
                    || !color.iter().all(|v| (0.0..=1.0).contains(v))
                {
                    return None;
                }
                Change::Text([x, y], text, size, color)
            }
            _ => return None,
        })
    }
}

pub(super) fn commands(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    let dispatch = move |e: Event| {
        let Event::ValueChanged { value, .. } = e else {
            return;
        };
        if value.len() > 262144 {
            return;
        }
        let Ok(req) = serde_json::from_str::<Request>(&value) else {
            return;
        };
        if !state.with(|s| {
            let r = &s.office.selected(window).pdf;
            r.serial.is_some()
                && r.serial == req.id.parse().ok()
                && r.page == req.page
                && s.dialog.is_none()
        }) {
            return;
        }
        match req.action.as_str() {
            "open" => office_reader::browse(&ui),
            "save" | "save_as" if state.with(|s| editable(s, window)) => {
                office_reader::save_pdf(&ui, window, req.action == "save_as")
            }
            _ => change(&ui, window, |r| req.operation(r)),
        }
    };
    fragment((
        col().class("pdf-command-host").fill(crate::media::office_controls::command_bar(
            crate::media::office_controls::Mode::Pdf,
            state.with(|s| desktop_system_settings::language(s) == arcnix_core::config::model::Language::SimplifiedChinese),
        )),
        text().class("hidden pdf-state").content(state.map(move |s| {
            let doc = s.office.selected(window);
            let r = &doc.pdf;
            serde_json::json!({
                "id": r.serial.unwrap_or_default().to_string(),
                "page": r.page, "total": r.total,
                "zh": desktop_system_settings::language(s) == arcnix_core::config::model::Language::SimplifiedChinese,
                "editable": editable(s, window) && r.total > 0,
                "ready": r.ready() && !doc.is_saving(),
                "loaded": r.rendered.is_some() && !r.busy,
                "undo": r.undo, "redo": r.redo, "dirty": doc.dirty,
            }).to_string()
        })),
        input().class("hidden pdf-action").on(value_changed,dispatch)
    ))
}

pub(super) fn status(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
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
    )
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
