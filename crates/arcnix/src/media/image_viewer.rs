//! Read-only image navigation for the active desktop session.
use arcnix_core::desktop::desktop_customization::WallpaperImage;
pub(crate) use arcnix_core::desktop::desktop_customization::image_extensions as extensions;
use arcnix_core::files::file_associations::{extension, filename};
use base64::Engine;
use glory::render::{EventKind, ImageStatus};

use super::preview::Preview;
use crate::i18n::desktop as i18n;
use crate::server_apps_worker::{Action as AppAction, Reply};
use crate::*;

// Keep SVG in the isolated image data URL, well below Wry's shared 8 MiB
// command budget even after base64 expansion and repeated UI updates.
const MAX_INLINE_SVG: usize = 256 * 1024;

#[derive(Clone)]
pub(crate) enum Picture {
    Raster(Arc<Preview<()>>),
    Svg { source: Arc<str>, bytes: u64 },
}

impl TryFrom<WallpaperImage> for Picture {
    type Error = anyhow::Error;

    fn try_from(image: WallpaperImage) -> anyhow::Result<Self> {
        if image.mime == "image/svg+xml" {
            anyhow::ensure!(
                image.bytes.len() <= MAX_INLINE_SVG,
                "SVG previews are limited to 256 KiB."
            );
            return Ok(Self::Svg {
                source: format!(
                    "data:image/svg+xml;base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(&image.bytes)
                )
                .into(),
                bytes: image.bytes.len() as u64,
            });
        }
        arcnix_core::desktop::image_preview::check(&image)?;
        Ok(Self::Raster(Arc::new(Preview::image(
            image.bytes,
            image.mime,
        )?)))
    }
}

impl Picture {
    fn source(&self) -> &str {
        match self {
            Self::Raster(image) => image.path(),
            Self::Svg { source, .. } => source,
        }
    }

    fn bytes(&self) -> u64 {
        match self {
            Self::Raster(image) => image.len(),
            Self::Svg { bytes, .. } => *bytes,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Viewer {
    pub fullscreen: bool,
    pub request: Option<PendingRead>,
    pub directory_request: Option<u64>,
    pub(crate) path: String,
    siblings: Vec<String>,
    index: usize,
    picture: Option<(u64, Picture)>,
    error: String,
}

pub(crate) fn supports(path: &str) -> bool {
    extension(path).is_some_and(|ext| extensions().any(|known| known == ext))
}

pub(crate) fn browse(ui: &Ui) {
    let start = ui
        .state
        .with(|s| desktop_file_picker::parent(&s.images.path));
    desktop_file_picker::open(ui, desktop_file_picker::Purpose::Image, start);
}

pub(crate) fn open(ui: &Ui, path: &str) {
    if !ui.state.with(code_workbench::available) {
        return;
    }
    let Ok(request) = read(ui, path) else {
        return;
    };
    ui.open_desktop_app(WorkspacePage::ImageViewer);
    ui.state.revise(|s| {
        s.images = Viewer {
            siblings: vec![path.to_owned()],
            path: path.to_owned(),
            request: Some(request),
            ..Default::default()
        }
    });
    if let Some(parent) = desktop_file_picker::parent(path) {
        let Ok(request) = ui.submit_read(Action::Children {
            remote: true,
            path: parent,
        }) else {
            return;
        };
        ui.state
            .revise(|s| s.images.directory_request = Some(request));
    }
}

fn read(ui: &Ui, path: &str) -> std::result::Result<PendingRead, &'static str> {
    PendingRead::submit(|interest| {
        ui.submit_read(Action::ServerApps(AppAction::ReadImage(
            path.to_owned(),
            interest,
        )))
    })
}

pub(crate) fn listed(viewer: &mut Viewer, entries: Vec<FileEntry>, show_hidden: bool) {
    viewer.directory_request = None;
    let mut paths: Vec<_> = entries
        .into_iter()
        .filter(|e| {
            !e.is_dir && !e.is_symlink && supports(&e.path) && (show_hidden || !e.is_hidden())
        })
        .map(|e| e.path)
        .collect();
    if !paths.contains(&viewer.path) {
        paths.push(viewer.path.clone());
    }
    paths.sort();
    paths.sort_by_cached_key(|p| filename(p).to_lowercase());
    viewer.index = paths
        .iter()
        .position(|p| *p == viewer.path)
        .unwrap_or_default();
    viewer.siblings = paths;
}

pub(crate) fn apply(
    session: &mut SessionMut<'_>,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> std::result::Result<Option<String>, Box<std::result::Result<Reply, String>>> {
    if !session
        .images
        .request
        .as_ref()
        .is_some_and(|read| read.serial == serial)
    {
        return match result {
            Ok(Reply::Image(_)) => Ok(None),
            other => Err(Box::new(other)),
        };
    }
    let v = &mut *session.images;
    v.request = None;
    let path = match result {
        Ok(Reply::Image(image)) => {
            v.picture = Some((serial, image));
            Some(v.path.clone())
        }
        Err(message) => {
            v.error = message;
            None
        }
        _ => {
            v.error = "Could not load this image.".into();
            None
        }
    };
    Ok(path)
}

fn step(ui: &Ui, direction: isize) {
    let Some((index, path)) = ui.state.with(|s| {
        let v = &s.images;
        if v.request.is_some() {
            return None;
        }
        let index = v.index.checked_add_signed(direction)?;
        Some((index, v.siblings.get(index)?.clone()))
    }) else {
        return;
    };
    let Ok(request) = read(ui, &path) else {
        return;
    };
    ui.state.revise(|s| {
        let v = &mut s.images;
        v.index = index;
        v.request = Some(request);
        v.path = path;
        v.picture = None;
        v.error.clear();
    });
}

#[test]
fn image_preview_expires_after_the_last_view_and_bounds_whole_assets() {
    use super::preview::{MAX_BYTES, asset};
    let image = |size| {
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC")
            .unwrap();
        bytes.resize(size, 42);
        WallpaperImage {
            path: "/private/holiday.png".into(),
            mime: "image/png",
            bytes,
        }
    };
    let picture = Picture::try_from(image(MAX_BYTES)).unwrap();
    let path = picture.source().to_owned();
    assert!(path.starts_with("/image/") && path.len() < 128);
    assert!(!path.contains("holiday"));
    assert_eq!(picture.bytes(), MAX_BYTES as u64);
    let file = asset(&path).unwrap();
    assert_eq!(file.mime(), "image/png");
    assert_eq!(file.read_range(file.len() - 1, 1).unwrap(), [42]);
    assert!(file.read_range(file.len(), 1).is_err());
    assert!(file.read_range(u64::MAX, 2).is_err());
    assert!(asset(&format!("{path}/more")).is_none());
    let parked = picture.clone();
    drop(picture);
    assert!(asset(&path).is_some());
    let next = Picture::try_from(image(128)).unwrap();
    assert_ne!(path, next.source());
    drop(parked);
    assert!(asset(&path).is_none());
    assert!(!file.current());
    assert!(file.read_range(0, 1).is_err());
    assert!(asset(next.source()).is_some());
    assert!(Picture::try_from(image(0)).is_err());
    assert!(Picture::try_from(image(MAX_BYTES + 1)).is_err());
    eprintln!("Image bytes {MAX_BYTES}, preview path {} bytes", path.len());
}

#[test]
fn svg_preview_is_bounded_and_never_a_local_document() {
    let svg = |size| WallpaperImage {
        path: "/art.svg".into(),
        mime: "image/svg+xml",
        bytes: vec![b' '; size],
    };
    let picture = Picture::try_from(svg(MAX_INLINE_SVG)).unwrap();
    assert!(picture.source().starts_with("data:image/svg+xml;base64,"));
    assert!(super::preview::asset(picture.source()).is_none());
    assert!(Picture::try_from(svg(MAX_INLINE_SVG + 1)).is_err());
    assert!(Preview::image(b"<svg/>".to_vec(), "image/svg+xml").is_err());
    assert!(Preview::image(vec![0], "text/html").is_err());
}

#[test]
fn superseded_image_stops_after_one_in_flight_chunk() {
    use std::io::{self, Read};

    use arcnix_core::connection::file_capabilities::read_bounded_while;

    struct Switching<'a> {
        viewer: &'a mut Viewer,
        replacement: Option<PendingRead>,
        bytes: usize,
    }
    impl Read for Switching<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.viewer.request = Some(self.replacement.take().expect("unexpected second read"));
            self.bytes += buffer.len();
            Ok(buffer.len())
        }
    }
    let (first, stale) = super::test_read(1);
    let (next, current) = super::test_read(2);
    let mut viewer = Viewer {
        request: Some(first),
        ..Default::default()
    };
    let mut source = Switching {
        viewer: &mut viewer,
        replacement: Some(next),
        bytes: 0,
    };
    let limit = 8 * 1024 * 1024;
    let error =
        read_bounded_while(&mut source, limit as u64, limit, &|| stale.active()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(source.bytes, 64 * 1024);
    eprintln!(
        "image switched during first read, consumed {} bytes of {limit}",
        source.bytes
    );
    assert!(current.active());
    drop(viewer);
    assert!(!current.active());
}

pub(crate) fn panel(ui: Ui) -> impl Widget {
    let state = ui.state;
    let open = ui.clone();
    let prev = ui.clone();
    let next = ui.clone();
    let loaded = state.map(|s| s.images.picture.is_some());
    col().class("image-viewer").fill((
        row().class("viewer-toolbar").fill((
            i18n::text_action("Open image", Icon::Folder)
                .class("button with-icon viewer-open")
                .enabled(state.map(|s| s.connected && s.sftp_available))
                .on_press(move || browse(&open)),
            row().class("viewer-controls").fill((
                reader_control("Previous image", "previous", Icon::ChevronRight)
                    .enabled(state.map(|s| s.images.request.is_none() && s.images.index > 0))
                    .on_press(move || step(&prev, -1)),
                reader_control("Next image", "next", Icon::ChevronRight)
                    .enabled(state.map(|s| {
                        s.images.request.is_none() && s.images.index + 1 < s.images.siblings.len()
                    }))
                    .on_press(move || step(&next, 1)),
            )),
            row().class("viewer-controls").fill((
                reader_control("Zoom out", "out", Icon::Minus).enabled(loaded),
                reader_control("Zoom in", "in", Icon::Plus).enabled(loaded),
                sapid::button()
                    .class("button viewer-fit")
                    .label(i18n::bind("Fit to window"))
                    .enabled(loaded),
                sapid::button()
                    .class("icon-button viewer-actual")
                    .name(i18n::bind("Actual size"))
                    .label("1:1")
                    .enabled(loaded),
            )),
            row().class("viewer-controls").fill((
                reader_control("Rotate left", "left", Icon::Refresh).enabled(loaded),
                reader_control("Rotate right", "right", Icon::Refresh).enabled(loaded),
                viewer_fullscreen_button(state, WorkspacePage::ImageViewer),
            )),
        )),
        col().class("viewer-stage").fill((
            each(state.map(|s| {
                s.images
                    .picture
                    .as_ref()
                    .map(|(id, _)| *id)
                    .into_iter()
                    .collect::<Vec<_>>()
            }))
            .key(|id| *id)
            .children(move |item| {
                let id = item.value.get();
                let (source, name) = state.with(|s| {
                    (
                        s.images
                            .picture
                            .as_ref()
                            .map(|(_, p)| p.source().to_owned())
                            .unwrap_or_default(),
                        filename(&s.images.path).to_owned(),
                    )
                });
                glory::ui::image()
                    .class("viewer-picture")
                    .source(source)
                    .alt(name)
                    .on(EventKind::ImageStatus, move |event| {
                        if matches!(
                            event,
                            Event::ImageStatus {
                                status: ImageStatus::Failed,
                                ..
                            }
                        ) {
                            state.revise(|s| {
                                if s.images
                                    .picture
                                    .as_ref()
                                    .is_some_and(|(serial, _)| *serial == id)
                                {
                                    s.images.picture = None;
                                    s.images.error = "Could not decode this image.".into();
                                }
                            });
                        }
                    })
            }),
            when(state.map(|s| s.images.picture.is_none()), move || {
                col().class("viewer-placeholder").fill((
                    icons::glyph(Icon::Image),
                    text().content(i18n::bind(state.map(|s| {
                        if !s.images.error.is_empty() {
                            s.images.error.clone()
                        } else if s.images.request.is_some() {
                            "Loading image…".into()
                        } else {
                            "Open an image to view it.".into()
                        }
                    }))),
                ))
            }),
        )),
        row().class("viewer-status").fill((
            text()
                .class("viewer-filename")
                .content(state.map(|s| filename(&s.images.path).to_owned())),
            text().class("viewer-dimensions"),
            text().class("viewer-scale"),
            text().content(state.map(|s| {
                s.images
                    .picture
                    .as_ref()
                    .map(|(_, p)| size(p.bytes()))
                    .unwrap_or_default()
            })),
            text().content(state.map(|s| {
                if s.images.siblings.is_empty() {
                    String::new()
                } else {
                    format!("{} / {}", s.images.index + 1, s.images.siblings.len())
                }
            })),
        )),
    ))
}
