//! Process-wide PDF limits. A blocked page render never holds an accounting lock.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

const MIB: usize = 1024 * 1024;
// Bound the independent 8 MiB reader stacks as well as retained document data.
// Four maximum-size documents fit, or up to eight smaller ones.
const READERS: usize = 8;
const SOURCES: usize = 256 * MIB;
const PAGES: usize = 64 * MIB;

#[derive(Default)]
pub(super) struct Budget {
    readers: Arc<AtomicUsize>,
    sources: Arc<AtomicUsize>,
    pages: Arc<AtomicUsize>,
    renderer: Mutex<()>,
}

pub(crate) struct Lease {
    used: Arc<AtomicUsize>,
    bytes: usize,
}

impl Lease {
    fn take(used: &Arc<AtomicUsize>, limit: usize, bytes: usize) -> Option<Self> {
        used.try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            current.checked_add(bytes).filter(|&total| total <= limit)
        })
        .ok()?;
        Some(Self {
            used: used.clone(),
            bytes,
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl Budget {
    #[cfg(test)]
    pub(super) fn usage(&self) -> (usize, usize, usize) {
        (
            self.readers.load(Ordering::Relaxed),
            self.sources.load(Ordering::Relaxed),
            self.pages.load(Ordering::Relaxed),
        )
    }
    pub(super) fn open(&self, bytes: usize) -> Option<(Lease, Lease)> {
        let reader = Lease::take(&self.readers, READERS, 1)?;
        let source = Lease::take(&self.sources, SOURCES, bytes)?;
        Some((reader, source))
    }

    pub(super) fn revision(&self, bytes: usize) -> Option<Lease> {
        Lease::take(&self.sources, SOURCES, bytes)
    }
    pub(super) fn page(&self, bytes: usize) -> Option<Lease> {
        Lease::take(&self.pages, PAGES, bytes)
    }

    pub(super) fn render(&self) -> MutexGuard<'_, ()> {
        // A malformed document can panic in the renderer. A unit mutex has
        // no protected state that needs repair after unwinding.
        self.renderer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_budget_releases_rejected_and_closed_readers() {
        let budget = Budget::default();
        let mut held: Vec<_> = (0..4).map(|_| budget.open(64 * MIB).unwrap()).collect();
        for _ in 0..1000 {
            assert!(budget.open(1).is_none());
        }
        assert_eq!(budget.usage(), (4, SOURCES, 0));
        held.pop();
        held.extend((0..5).map(|_| budget.open(MIB).unwrap()));
        assert!(budget.open(1).is_none());
        drop(held);
        assert_eq!(budget.readers.load(Ordering::Relaxed), 0);
        assert_eq!(budget.sources.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn pdf_page_releases_only_after_last_reference_and_one_render_runs() {
        let budget = Budget::default();
        let cached = Arc::new(budget.page(PAGES).unwrap());
        let visible = cached.clone();
        drop(cached);
        assert!(budget.page(1).is_none());
        drop(visible);
        assert!(budget.page(PAGES).is_some());
        let rendering = budget.render();
        assert!(budget.renderer.try_lock().is_err());
        drop(rendering);
        assert!(budget.renderer.try_lock().is_ok());
    }
}
