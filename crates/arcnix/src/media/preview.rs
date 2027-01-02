//! Expiring, exact-path raster assets shared by the image and PDF viewers.
//! The registry never owns bytes. An in-flight shell read can outlive the
//! view, so keep its storage lease with the bytes until the last reader exits.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use arcnix_core::config::model::new_id;
use glory::wry::shell::AssetSource;

pub(super) const MAX_BYTES: usize = 8 * 1024 * 1024;
static FILES: LazyLock<Mutex<HashMap<String, Weak<dyn AssetSource>>>> =
    LazyLock::new(Default::default);

pub(super) fn asset(path: &str) -> Option<Arc<dyn AssetSource>> {
    FILES.lock().ok()?.get(path)?.upgrade()
}

#[cfg(all(windows, feature = "native-desktop"))]
pub(crate) fn bytes(path: &str) -> Option<Vec<u8>> {
    let source = asset(path)?;
    let length = usize::try_from(source.len()).ok()?;
    source.read_range(0, length).ok()
}

struct File<L> {
    bytes: Box<[u8]>,
    mime: &'static str,
    _lease: L,
    open: AtomicBool,
}

impl<L: Send + Sync> AssetSource for File<L> {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }
    fn mime(&self) -> &str {
        self.mime
    }
    fn current(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }
    fn read_range(&self, offset: u64, length: usize) -> Result<Vec<u8>, String> {
        if !self.current() {
            return Err("Preview closed".into());
        }
        let start = usize::try_from(offset).map_err(|_| "Invalid preview range")?;
        let end = start.checked_add(length).ok_or("Invalid preview range")?;
        self.bytes
            .get(start..end)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| "Invalid preview range".into())
    }
}

pub(crate) struct Preview<L> {
    path: String,
    file: Arc<File<L>>,
}

impl Preview<()> {
    pub(crate) fn image(bytes: Vec<u8>, mime: &'static str) -> anyhow::Result<Self> {
        Self::new("image", bytes, mime, ())
    }
}

impl<L: Send + Sync + 'static> Preview<L> {
    pub(super) fn register(bytes: Vec<u8>, mime: &'static str, lease: L) -> anyhow::Result<Self> {
        Self::new("pdf", bytes, mime, lease)
    }

    fn new(root: &str, bytes: Vec<u8>, mime: &'static str, lease: L) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_BYTES,
            "Preview must be nonempty and at most 8 MiB."
        );
        // Never expose a remote SVG as a navigable same-origin document.
        let ext = match mime {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            "image/bmp" => "bmp",
            "image/avif" => "avif",
            _ => anyhow::bail!("Unsupported raster image type."),
        };
        let path = format!("/{root}/{}.{ext}", new_id());
        let file = Arc::new(File {
            bytes: bytes.into_boxed_slice(),
            mime,
            _lease: lease,
            open: true.into(),
        });
        let source = Arc::downgrade(&file);
        FILES.lock().unwrap().insert(path.clone(), source);
        Ok(Self { path, file })
    }

    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    pub(super) fn len(&self) -> u64 {
        self.file.len()
    }
}

impl<L> Drop for Preview<L> {
    fn drop(&mut self) {
        self.file.open.store(false, Ordering::Release);
        FILES.lock().unwrap().remove(&self.path);
    }
}
