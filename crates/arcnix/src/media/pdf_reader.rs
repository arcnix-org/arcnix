//! Office PDF tab. A document's renderer lives until its command sender is dropped.
mod edit;
pub(crate) use edit::Snapshot;
use edit::{Change, History};
mod region;
mod resources;

use std::sync::LazyLock;

use arcnix_core::files::file_associations::{FileApp, filename};
use hayro::hayro_syntax::{DecryptionError, LoadPdfError, Pdf, PdfData};
use region::Region;
use syntra_pdf_core::hayro;
use syntra_pdf_ui::PageText;
use zeroize::Zeroizing;

use super::preview;
#[cfg(test)]
use super::preview::asset;
use crate::i18n::desktop as i18n;
use crate::*;

const ZOOM_PRESETS: [u16; 9] = [25, 50, 75, 100, 125, 150, 200, 300, 400];

pub const LIMIT: usize = 64 * 1024 * 1024;
static BUDGET: LazyLock<resources::Budget> = LazyLock::new(resources::Budget::default);

pub enum Command {
    Change(usize, Change),
    Page(usize),
    Detail(Option<Region>),
    Password(Zeroizing<String>),
}

pub enum Reply {
    Changed(std::result::Result<Box<edit::Changed>, String>),
    Password(bool),
    Opened(usize, Snapshot, bool),
    Page(std::result::Result<RenderedPage, String>),
    Failed(String),
    Detail(Region, preview::Preview<resources::Lease>),
}

pub struct RenderedPage {
    strips: Vec<preview::Preview<resources::Lease>>,
    width: f32,
    height: f32,
    raster_width: usize,
    text: PageText,
}

// Encode adjacent rows of one raster. Even noisy RGBA data leaves room for
// PNG framing below the shell's 8 MiB whole-asset limit. Each strip retains
// its own lease while an outstanding WebView request still owns its bytes.
fn encode_page(
    pixels: hayro::vello_cpu::Pixmap,
    width: f32,
    budget: &resources::Budget,
) -> anyhow::Result<RenderedPage> {
    use hayro::vello_cpu::Pixmap;
    const STRIP_PIXELS: usize = preview::MAX_BYTES * 7 / 8 / 4;
    let cols = usize::from(pixels.width());
    let rows = usize::from(pixels.height());
    anyhow::ensure!(cols > 0 && rows > 0, "Invalid PDF page dimensions.");
    let mut strips = Vec::new();
    let mut encode = |strip: Pixmap| -> anyhow::Result<()> {
        let png = strip.into_png()?;
        let storage = budget.page(png.len()).ok_or_else(|| {
            anyhow::anyhow!("PDF page cache is full. Close another PDF and try again.")
        })?;
        strips.push(preview::Preview::register(png, "image/png", storage)?);
        Ok(())
    };
    if rows * cols <= STRIP_PIXELS {
        encode(pixels)?;
    } else {
        let stride = (STRIP_PIXELS / cols) * cols;
        for chunk in pixels.data().chunks(stride) {
            let mut strip = Pixmap::new(pixels.width(), u16::try_from(chunk.len() / cols)?);
            strip.data_mut().copy_from_slice(chunk);
            encode(strip)?;
        }
    }
    Ok(RenderedPage {
        strips,
        width,
        height: width * rows as f32 / cols as f32,
        raster_width: cols,
        text: PageText::default(),
    })
}

fn rasterize_page<'a>(
    page: &'a hayro::hayro_syntax::page::Page<'a>,
) -> anyhow::Result<(hayro::vello_cpu::Pixmap, f32, PageText)> {
    let pixels = syntra_pdf_core::preview(page)?;
    Ok((
        pixels,
        page.render_dimensions().0 * (96.0 / 72.0),
        PageText::from_page(page),
    ))
}

fn finish_rendered_page(
    (pixels, width, text): (hayro::vello_cpu::Pixmap, f32, PageText),
    budget: &resources::Budget,
) -> anyhow::Result<RenderedPage> {
    let mut rendered = encode_page(pixels, width, budget)?;
    rendered.text = text;
    Ok(rendered)
}

fn render<'a>(
    page: &'a hayro::hayro_syntax::page::Page<'a>,
    budget: &resources::Budget,
) -> anyhow::Result<RenderedPage> {
    finish_rendered_page(rasterize_page(page)?, budget)
}

fn serve(
    bytes: Vec<u8>,
    commands: async_channel::Receiver<Command>,
    publish: &impl Fn(Reply),
    budget: &resources::Budget,
) {
    if commands.is_closed() {
        return;
    }
    let data = PdfData::from(bytes);
    let mut password = Zeroizing::new(String::new());
    let mut pdf = loop {
        match Pdf::new_with_password(data.clone(), &password) {
            Ok(pdf) => break pdf,
            Err(LoadPdfError::Decryption(DecryptionError::PasswordProtected)) => {
                publish(Reply::Password(!password.is_empty()));
                let Ok(Command::Password(next)) = commands.recv_blocking() else {
                    return;
                };
                password = next;
            }
            Err(_) => {
                publish(Reply::Failed("Could not read this PDF.".into()));
                return;
            }
        }
    };
    let protected = !password.is_empty();
    drop(password);
    let pages = pdf.pages();
    if pages.is_empty() {
        publish(Reply::Failed("This PDF has no pages.".into()));
        return;
    }
    let signed = memchr::memmem::find(data.as_ref(), b"/ByteRange").is_some();
    let mut history = History::new(data, protected || signed);
    publish(Reply::Opened(pages.len(), history.current.clone(), signed));
    loop {
        let (number, change) = {
            let pages = pdf.pages();
            let mut cache = hayro::RenderCache::new();
            loop {
                let Ok(command) = commands.recv_blocking() else {
                    return;
                };
                let number = match command {
                    Command::Change(number, change) => break (number, change),
                    Command::Page(number) => number,
                    Command::Detail(Some(region)) => {
                        let active = || !commands.is_closed() && commands.is_empty();
                        if !active() {
                            continue;
                        }
                        let rendering = budget.render();
                        let Some(page) = pages.get(region.page - 1).filter(|_| active()) else {
                            continue;
                        };
                        // Optional refinement must not take down the document worker.
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            region.rasterize(page, &cache, active)
                        }));
                        drop(rendering);
                        let pixels = match result {
                            Ok(Some(pixels)) => pixels,
                            Ok(None) => continue,
                            Err(_) => {
                                cache = hayro::RenderCache::new();
                                continue;
                            }
                        };
                        if let Some(strip) = Region::encode(pixels, budget, active)
                            && active()
                        {
                            publish(Reply::Detail(region, strip));
                        }
                        continue;
                    }
                    Command::Detail(None) => continue,
                    Command::Password(_) => return,
                };
                if commands.is_closed() {
                    return;
                }
                let rendering = budget.render();
                // The tab may have closed while another document was rendering.
                if commands.is_closed() {
                    return;
                }
                let raster = number
                    .checked_sub(1)
                    .and_then(|i| pages.get(i))
                    .ok_or_else(|| anyhow::anyhow!("Invalid PDF page number."))
                    .and_then(rasterize_page);
                drop(rendering);
                if commands.is_closed() {
                    return;
                }
                let result = raster.and_then(|raw| finish_rendered_page(raw, budget));
                if !commands.is_closed() {
                    publish(Reply::Page(result.map_err(|e| format!("{e:#}"))));
                }
            }
        };
        let guard = budget.render();
        if commands.is_closed() {
            break;
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            history.apply(&mut pdf, number, change, budget)
        }))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("Could not edit this PDF.")));
        drop(guard);
        publish(Reply::Changed(
            result.map(Box::new).map_err(|e| format!("{e:#}")),
        ));
    }
}

pub fn start(
    bytes: Vec<u8>,
    commands: async_channel::Receiver<Command>,
    events: async_channel::Sender<worker::Response>,
    epoch: u64,
    serial: u64,
) {
    let publish = move |reply| {
        let _ = events.send_blocking(worker::Response {
            epoch,
            serial,
            update: Update::Pdf(reply),
        });
    };
    if commands.is_closed() {
        return;
    }
    let Some(reservation) = BUDGET.open(bytes.capacity()) else {
        drop(bytes);
        publish(Reply::Failed(
            "PDF reader limit reached. Close another PDF and try again.".into(),
        ));
        return;
    };
    let errors = publish.clone();
    if std::thread::Builder::new()
        .name("pdf-reader".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _reservation = reservation;
                serve(bytes, commands, &publish, &BUDGET)
            }))
            .is_err()
            {
                publish(Reply::Failed("Could not render this PDF.".into()));
            }
        })
        .is_err()
    {
        errors(Reply::Failed("Could not start the PDF reader.".into()));
    }
}

#[derive(Clone, Default)]
pub(crate) struct Document {
    pub fullscreen: bool,
    zoom: String,
    serial: Option<u64>,
    commands: Option<async_channel::Sender<Command>>,
    protected: bool,
    changing: bool,
    snapshot: Option<Snapshot>,
    saved: u64,
    undo: bool,
    redo: bool,
    page: usize,
    total: usize,
    page_input: String,
    busy: bool,
    locked: bool,
    password: Zeroizing<String>,
    rendered: Option<Arc<RenderedPage>>,
    region: Option<Region>,
    detail: Option<Arc<preview::Preview<resources::Lease>>>,
    error: String,
}

impl Document {
    pub(super) fn opening(serial: u64, tx: async_channel::Sender<Command>) -> Self {
        Self {
            serial: Some(serial),
            commands: Some(tx),
            busy: true,
            ..Default::default()
        }
    }
    pub(super) fn active(&self) -> bool {
        self.serial.is_some()
    }
    pub(super) fn changing(&self) -> bool {
        self.changing
    }
    pub(super) fn ready(&self) -> bool {
        self.rendered.is_some() && !self.busy && !self.protected
    }
    pub(super) fn snapshot(&self) -> Option<Snapshot> {
        self.snapshot.clone()
    }
    pub(super) fn mark_saved(&mut self) {
        self.saved = self.snapshot.as_ref().map_or(0, Snapshot::id);
    }
    fn request_detail(&mut self, value: &str) {
        let Some(base) = self.rendered.as_ref() else {
            return;
        };
        if self.busy {
            return;
        }
        let Some(view) = Region::parse(value).filter(|r| r.page == self.page) else {
            return;
        };
        let region = view.improves(base.raster_width).then_some(view);
        if self.region == region {
            return;
        }
        self.region = region;
        self.detail = None;
        // The one-slot queue only holds optional work while a page is visible.
        if let Some(tx) = &self.commands {
            let _ = tx.force_send(Command::Detail(region));
        }
    }

    fn send(&mut self, command: Command) {
        self.busy = self
            .commands
            .as_ref()
            .is_some_and(|tx| tx.force_send(command).is_ok());
        self.error = if self.busy {
            String::new()
        } else {
            "Could not render this PDF.".into()
        };
    }

    fn show(&mut self, number: usize) {
        if (1..=self.total).contains(&number) && !self.busy {
            self.region = None;
            self.detail = None;
            self.page = number;
            self.rendered = None;
            self.send(Command::Page(number));
        }
        self.page_input = self.page.to_string();
    }

    fn unlock(&mut self) {
        if self.locked && !self.busy {
            let password = std::mem::take(&mut self.password);
            self.send(Command::Password(password));
        }
    }
}

pub(crate) fn received(ui: &Ui, serial: u64, reply: Reply) {
    let path = ui.state.revise(|s| {
        let reader = s
            .office
            .files
            .values_mut()
            .find(|d| d.pdf.serial == Some(serial))?;
        let r = &mut reader.pdf;
        if !matches!(reply, Reply::Detail(..)) {
            r.busy = false;
        }
        match reply {
            Reply::Changed(result) => {
                r.changing = false;
                match result {
                    Ok(change) => {
                        r.page = change.page;
                        r.total = change.total;
                        r.page_input = r.page.to_string();
                        r.undo = change.undo;
                        r.redo = change.redo;
                        reader.dirty = change.snapshot.id() != r.saved;
                        r.snapshot = Some(change.snapshot);
                        r.region = None;
                        r.detail = None;
                        r.rendered = Some(Arc::new(change.rendered));
                    }
                    Err(error) => r.error = error,
                }
            }
            Reply::Password(wrong) => {
                r.protected = true;
                r.locked = true;
                r.error = if wrong {
                    "Incorrect PDF password.".into()
                } else {
                    String::new()
                };
            }
            Reply::Opened(total, source, signed) => {
                r.snapshot = Some(source);
                if signed {
                    r.protected = true;
                    reader.error = "Signed PDF is read-only.".into();
                }
                r.total = total;
                r.locked = false;
                r.show(1);
                return Some(reader.path.clone());
            }
            Reply::Detail(region, strip) => {
                if r.region == Some(region) {
                    r.detail = Some(Arc::new(strip));
                }
            }
            Reply::Page(Ok(page)) => r.rendered = Some(Arc::new(page)),
            Reply::Page(Err(error)) => r.error = error,
            Reply::Failed(error) => {
                r.changing = false;
                r.commands = None;
                r.locked = false;
                r.rendered = None;
                r.total = 0;
                r.page_input.clear();
                r.error = error;
            }
        }
        None
    });
    if let Some(path) = path {
        file_open::remember(ui, &path, FileApp::Office);
    }
}

pub(crate) fn panel(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    let loaded = state.map(move |s| s.office.selected(window).pdf.rendered.is_some());
    syntra_pdf_ui::reader(
        "pdf-reader",
        col().class("pdf-header").fill((
            edit::commands(ui.clone(), window),
            row().class("pdf-navigation").fill((
                row().class("viewer-controls").fill((
                    reader_control("Previous page", "previous", Icon::ChevronRight)
                        .enabled(state.map(move |s| {
                            !s.office.selected(window).pdf.busy
                                && s.office.selected(window).pdf.total > 0
                                && s.office.selected(window).pdf.page > 1
                        }))
                        .on_press(move || {
                            state.revise(|s| {
                                let doc = &mut s.office.selected_mut(window).pdf;
                                doc.show(doc.page.saturating_sub(1))
                            })
                        }),
                    input()
                        .class("pdf-page-number")
                        .name(i18n::bind("Page number"))
                        .enabled(state.map(move |s| {
                            s.office.selected(window).pdf.total > 0
                                && !s.office.selected(window).pdf.busy
                        }))
                        .value(state.map(move |s| s.office.selected(window).pdf.page_input.clone()))
                        .on(value_changed, move |e| {
                            if let Event::ValueChanged { value, .. } = e {
                                state.revise(|s| {
                                    s.office.selected_mut(window).pdf.page_input = value
                                });
                            }
                        })
                        .on(commit, move |e| {
                            if let Event::Commit { value, .. } = e {
                                state.revise(|s| {
                                    s.office
                                        .selected_mut(window)
                                        .pdf
                                        .show(value.trim().parse().unwrap_or_default())
                                });
                            }
                        }),
                    text().class("pdf-total").content(state.map(move |s| {
                        if s.office.selected(window).pdf.total > 0 {
                            format!("/ {}", s.office.selected(window).pdf.total)
                        } else {
                            String::new()
                        }
                    })),
                    reader_control("Next page", "next", Icon::ChevronRight)
                        .enabled(state.map(move |s| {
                            !s.office.selected(window).pdf.busy
                                && s.office.selected(window).pdf.page
                                    < s.office.selected(window).pdf.total
                        }))
                        .on_press(move || {
                            state.revise(|s| {
                                let doc = &mut s.office.selected_mut(window).pdf;
                                doc.show(doc.page + 1)
                            })
                        }),
                )),
                row().class("viewer-controls").fill((
                    row().class("pdf-zoom-box").fill((
                        input()
                            .class("pdf-zoom-input")
                            .name(i18n::bind("Zoom percentage"))
                            .enabled(loaded),
                        sapid::dropdown_menu(format!("pdf-zoom-presets-{window}"))
                            .label(i18n::bind("Zoom presets"))
                            .trigger_content(icons::glyph(Icon::Collapse))
                            .position(glory::render::AnchorPlacement::new(
                                glory::render::AnchorSide::Bottom,
                                glory::render::AnchorAlign::End,
                            ))
                            .width(100.0)
                            .enabled(loaded)
                            .radio_group(
                                sapid::menu_radio_group("zoom")
                                    .value(state.map(move |s| {
                                        s.office
                                            .selected(window)
                                            .pdf
                                            .zoom
                                            .parse::<u16>()
                                            .ok()
                                            .filter(|p| ZOOM_PRESETS.contains(p))
                                            .map(|p| p.to_string())
                                            .unwrap_or_default()
                                    }))
                                    .items(ZOOM_PRESETS.map(|p| {
                                        sapid::menu_radio_item(p.to_string(), format!("{p}%"))
                                    }))
                                    .close_on_select(true)
                                    .on_value_change(move |zoom| {
                                        state.revise(|s| {
                                            s.office.selected_mut(window).pdf.zoom = zoom
                                        })
                                    }),
                            ),
                    )),
                    reader_control("Zoom out", "out", Icon::ZoomOut).enabled(loaded),
                    reader_control("Zoom in", "in", Icon::ZoomIn).enabled(loaded),
                )),
                row()
                    .class("viewer-controls")
                    .fill(viewer_fullscreen_button(
                        state,
                        window_tabs::page(
                            arcnix_core::desktop::server_apps::DesktopApp::Office,
                            window,
                        ),
                    )),
            )),
        )),
        (
            edit::status(ui, window),
            col().class("pdf-stage").fill((
                each(state.map(move |s| {
                    s.office
                        .selected(window)
                        .pdf
                        .rendered
                        .as_ref()
                        .map(|_| {
                            (
                                s.office.selected(window).pdf.serial,
                                s.office.selected(window).pdf.page,
                                s.office
                                    .selected(window)
                                    .pdf
                                    .snapshot
                                    .as_ref()
                                    .map(Snapshot::id),
                                s.office.selected(window).path.clone(),
                            )
                        })
                        .into_iter()
                        .collect::<Vec<_>>()
                }))
                .key(|key| key.clone())
                .children(move |_| {
                    widget(move |scope| {
                        let (strips, width, height, alt, lines) = state.with(|s| {
                            let r = &s.office.selected(window).pdf;
                            let p = r.rendered.as_ref().unwrap();
                            (
                                p.strips
                                    .iter()
                                    .map(|strip| strip.path().to_owned())
                                    .collect::<Vec<_>>(),
                                p.width.to_string(),
                                p.height.to_string(),
                                format!(
                                    "{} · {}",
                                    filename(&s.office.selected(window).path),
                                    r.page
                                ),
                                p.text.clone(),
                            )
                        });
                        syntra_pdf_ui::page(
                            "pdf-sheet",
                            (
                                text().class("hidden pdf-region-page").content(
                                    state.with(|s| s.office.selected(window).pdf.page.to_string()),
                                ),
                                text().class("hidden pdf-page-width").content(width),
                                text().class("hidden pdf-page-height").content(height),
                                col().class("pdf-strips").fill(
                                    strips
                                        .into_iter()
                                        .enumerate()
                                        .map(|(i, src)| {
                                            glory::ui::image().source(src).alt(if i == 0 {
                                                alt.clone()
                                            } else {
                                                String::new()
                                            })
                                        })
                                        .collect::<Vec<_>>(),
                                ),
                            ),
                            scope.cage(lines),
                            each(state.map(move |s| {
                                let doc = &s.office.selected(window).pdf;
                                doc.detail
                                    .as_ref()
                                    .zip(doc.region)
                                    .map(|(img, region)| (img.path().to_owned(), region))
                                    .into_iter()
                                    .collect::<Vec<_>>()
                            }))
                            .key(|(path, _)| path.clone())
                            .children(move |item| {
                                let (path, region) = item.value.get();
                                glory::ui::image()
                                    .class("pdf-detail")
                                    .style(region.style())
                                    .source(path)
                                    .alt("")
                            }),
                        )
                        .show_in(scope)
                    })
                }),
                when(
                    state.map(move |s| s.office.selected(window).pdf.rendered.is_none()),
                    move || {
                        col().class("viewer-placeholder").fill((
                            icons::glyph(Icon::File),
                            text().content(i18n::bind(state.map(move |s| {
                                if !s.office.selected(window).pdf.error.is_empty() {
                                    return s.office.selected(window).pdf.error.clone();
                                }
                                if s.office.selected(window).pdf.locked {
                                    "Enter the PDF password."
                                } else if s.office.selected(window).pdf.busy {
                                    "Loading PDF…"
                                } else {
                                    "Open a PDF to read it."
                                }
                                .into()
                            }))),
                            when(
                                state.map(move |s| s.office.selected(window).pdf.locked),
                                move || {
                                    row().class("pdf-unlock").fill((
                                        input()
                                            .purpose(Purpose::Password)
                                            .name(i18n::bind("PDF password"))
                                            .value(state.map(move |s| {
                                                s.office.selected(window).pdf.password.to_string()
                                            }))
                                            .on(value_changed, move |e| {
                                                if let Event::ValueChanged { value, .. } = e {
                                                    state.revise(|s| {
                                                        s.office.selected_mut(window).pdf.password =
                                                            Zeroizing::new(value)
                                                    });
                                                }
                                            })
                                            .on(commit, move |_| {
                                                state.revise(|s| {
                                                    s.office.selected_mut(window).pdf.unlock()
                                                })
                                            }),
                                        i18n::btn("Unlock PDF", move || {
                                            state.revise(|s| {
                                                s.office.selected_mut(window).pdf.unlock()
                                            })
                                        })
                                        .enabled(
                                            state.map(move |s| !s.office.selected(window).pdf.busy),
                                        ),
                                    ))
                                },
                            ),
                        ))
                    },
                ),
            )),
            row().class("hidden").fill((
                text()
                    .class("hidden pdf-document-id")
                    .content(state.map(move |s| {
                        s.office
                            .selected(window)
                            .pdf
                            .serial
                            .map(|n| n.to_string())
                            .unwrap_or_default()
                    })),
                text()
                    .class("hidden pdf-zoom-mode")
                    .content(state.map(move |s| s.office.selected(window).pdf.zoom.clone())),
                input()
                    .class("hidden pdf-region-command")
                    .on(value_changed, move |event| {
                        if let Event::ValueChanged { value, .. } = event
                            && let Some((serial, region)) = value.split_once(':')
                            && let Ok(serial) = serial.parse::<u64>()
                        {
                            state.revise(|s| {
                                if s.office.selected(window).pdf.serial == Some(serial) {
                                    s.office.selected_mut(window).pdf.request_detail(region);
                                }
                            });
                        }
                    }),
                input()
                    .class("hidden pdf-zoom-command")
                    .on(value_changed, move |event| {
                        if let Event::ValueChanged { value, .. } = event
                            && let Some((id, zoom)) = value.split_once(':')
                            && let Ok(id) = id.parse::<u64>()
                            && (matches!(zoom, "page" | "width")
                                || zoom
                                    .parse::<f64>()
                                    .is_ok_and(|z| (10.0..=400.0).contains(&z)))
                        {
                            state.revise(|s| {
                                if s.office.selected(window).pdf.serial == Some(id) {
                                    s.office.selected_mut(window).pdf.zoom = zoom.to_owned();
                                }
                            });
                        }
                    }),
            )),
        ),
    )
}

#[cfg(test)]
fn pdf_fixture(size: usize) -> Vec<u8> {
    use std::fmt::Write;

    // A small valid PDF with one solid rectangle, independent of desktop fonts.
    let content = "0.1 0.4 0.5 rg 0 380 360 100 re f\n";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 360 480] /Resources << >> /Contents 4 0 R >>"
            .to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{content}endstream",
            content.len()
        ),
    ];
    let mut pdf = String::from("%PDF-1.4\n");
    let mut xref = String::from("xref\n0 5\n0000000000 65535 f \n");
    for (index, object) in objects.iter().enumerate() {
        writeln!(xref, "{:010} 00000 n ", pdf.len()).unwrap();
        writeln!(pdf, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
    }
    let trailer =
        |offset| format!("{xref}trailer\n<< /Root 1 0 R /Size 5 >>\nstartxref\n{offset}\n%%EOF\n");
    // The large fixture inserts legal whitespace before the cross-reference
    // table. Object offsets are unchanged and all input bytes are touched.
    let mut bytes = Vec::with_capacity(size);
    bytes.extend_from_slice(pdf.as_bytes());
    if size > 0 {
        bytes.resize(size - trailer(size).len(), b' ');
    }
    bytes.extend_from_slice(trailer(bytes.len()).as_bytes());
    bytes
}

#[test]
fn dense_pdf_page_preserves_every_row_and_releases_all_strips() {
    use hayro::vello_cpu::Pixmap;
    let budget = resources::Budget::default();
    let mut pixels = Pixmap::new(2048, 1025);
    for (i, p) in pixels
        .data_as_u8_slice_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .enumerate()
    {
        let y = (i / 2048) as u16;
        p.copy_from_slice(&[y as u8, (y >> 8) as u8, 42, 255]);
    }
    let page = encode_page(pixels, 2048.0, &budget).unwrap();
    assert_eq!(page.strips.len(), 2);
    assert_eq!(page.height, 1025.0);
    let mut y = 0u16;
    for strip in &page.strips {
        let file = asset(strip.path()).unwrap();
        assert!(strip.path().len() < 128 && file.len() <= 8 * 1024 * 1024);
        let bytes = file.read_range(0, file.len() as usize).unwrap();
        let decoded = Pixmap::from_png(std::io::Cursor::new(bytes)).unwrap();
        assert_eq!(decoded.width(), 2048);
        for row in decoded.data_as_u8_slice().as_chunks::<{ 2048 * 4 }>().0 {
            assert_eq!(&row[..4], &[y as u8, (y >> 8) as u8, 42, 255]);
            y += 1;
        }
    }
    assert_eq!(y, 1025);
    drop(page);
    assert_eq!(budget.usage().2, 0);
}

#[test]
fn pdf_reports_rendered_page_bytes_and_skips_abandoned_documents() {
    let pdf = pdf_fixture(0);
    let (commands, rx) = async_channel::bounded(1);
    let budget = resources::Budget::default();
    let returned = std::cell::Cell::new(0);
    serve(
        pdf.clone(),
        rx,
        &|reply| match reply {
            Reply::Opened(1, ..) => commands.try_send(Command::Page(1)).unwrap(),
            Reply::Page(Ok(page)) => {
                let path = page.strips[0].path().to_owned();
                let file = asset(&path).unwrap();
                assert!(path.starts_with("/pdf/") && path.len() < 128);
                assert_eq!(file.mime(), "image/png");
                assert_eq!(file.read_range(0, 4).unwrap(), b"\x89PNG");
                assert!(file.read_range(u64::MAX, 2).is_err());
                returned.set(file.len() as usize);
                drop(page);
                assert!(asset(&path).is_none());
                assert!(!file.current());
                assert!(file.read_range(0, 4).is_err());
                assert_eq!(budget.usage().2, returned.get());
                commands.close();
            }
            _ => panic!("expected a single rendered page"),
        },
        &budget,
    );
    assert!(returned.get() > 0);
    eprintln!(
        "PDF input {} bytes, rendered PNG {} bytes",
        pdf.len(),
        returned.get()
    );

    let (tx, abandoned) = async_channel::bounded(1);
    drop(tx);
    serve(
        pdf,
        abandoned,
        &|_| panic!("closed tab received a reply"),
        &budget,
    );
}

#[test]
#[ignore = "holds four 64 MiB PDF inputs for a process working-set measurement"]
fn pdf_large_documents_release_sources_and_cached_pages() {
    let mut tabs = Vec::new();
    for serial in 1..=4 {
        let (commands, rx) = async_channel::bounded(1);
        let (events, replies) = async_channel::bounded(2);
        let bytes = pdf_fixture(LIMIT);
        assert_eq!(bytes.len(), LIMIT);
        start(bytes, rx, events, 1, serial);
        assert!(matches!(
            replies.recv_blocking().unwrap().update,
            Update::Pdf(Reply::Opened(1, ..))
        ));
        tabs.push((commands, replies));
    }
    let (commands, rx) = async_channel::bounded(1);
    let (events, replies) = async_channel::bounded(1);
    start(pdf_fixture(0), rx, events, 1, 5);
    assert!(matches!(
        replies.recv_blocking().unwrap().update,
        Update::Pdf(Reply::Failed(_))
    ));
    drop(commands);

    for (commands, _) in &tabs {
        commands.try_send(Command::Page(1)).unwrap();
    }
    let mut pages = Vec::new();
    for (_, replies) in &tabs {
        let Update::Pdf(Reply::Page(Ok(page))) = replies.recv_blocking().unwrap().update else {
            panic!("expected a rendered page");
        };
        pages.push(Arc::new(page));
    }
    let retained = pages
        .iter()
        .flat_map(|page| &page.strips)
        .map(|strip| strip.len() as usize)
        .sum::<usize>();
    eprintln!(
        "PDF readers, source capacity and encoded page bytes: {:?}",
        BUDGET.usage()
    );
    assert_eq!(BUDGET.usage(), (4, 4 * LIMIT, retained));
    for (commands, replies) in tabs {
        drop(commands);
        assert!(replies.recv_blocking().is_err());
    }
    assert_eq!(BUDGET.usage(), (0, 0, retained));
    drop(pages);
    assert_eq!(BUDGET.usage(), (0, 0, 0));
}

#[test]
fn detail_uses_page_coordinates_and_releases_its_lease() {
    use hayro::vello_cpu::Pixmap;
    let budget = resources::Budget::default();
    let cache = hayro::RenderCache::new();
    let pdf = Pdf::new_with_password(PdfData::from(pdf_fixture(0)), "").unwrap();
    let page = &pdf.pages()[0];
    for (y, white) in [(50, false), (910, true)] {
        let region = Region::parse(&format!("1:1440:1920:100:{y}:180:160")).unwrap();
        assert!(region.render(page, &cache, &budget, || false).is_none());
        let pixels = region.rasterize(page, &cache, || true).unwrap();
        assert!(Region::encode(pixels, &budget, || false).is_none());
        let preview = region.render(page, &cache, &budget, || true).unwrap();
        let file = asset(preview.path()).unwrap();
        let bytes = file.read_range(0, file.len() as usize).unwrap();
        let decoded = Pixmap::from_png(std::io::Cursor::new(bytes)).unwrap();
        assert_eq!(decoded.data_as_u8_slice()[0] == 255, white);
    }
    assert_eq!(budget.usage().2, 0);
}
#[test]
fn navigation_supersedes_pending_detail() {
    let (tx, rx) = async_channel::bounded(1);
    let budget = resources::Budget::default();
    let mut doc = Document {
        commands: Some(tx),
        page: 1,
        total: 2,
        rendered: Some(Arc::new(
            encode_page(hayro::vello_cpu::Pixmap::new(90, 120), 480., &budget).unwrap(),
        )),
        ..Default::default()
    };
    doc.request_detail("1:1440:1920:100:50:180:160");
    let last = "1:1440:1920:100:900:180:160";
    doc.request_detail(last);
    doc.request_detail("2:1440:1920:100:50:180:160");
    assert_eq!(doc.region, Region::parse(last));
    assert!(matches!(rx.try_recv(), Ok(Command::Detail(r)) if r==Region::parse(last)));
    doc.request_detail("1:1440:1920:100:50:180:160");
    doc.show(2);
    doc.request_detail(last);
    assert!(matches!(rx.try_recv(), Ok(Command::Page(2))));
    assert!(doc.region.is_none());
}
