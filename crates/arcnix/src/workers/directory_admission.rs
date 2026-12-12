//! A listing keeps its slot from UI submission through the router and the
//! filesystem worker. Moving work to the second queue cannot replenish slots.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

use super::worker::{Action, Request};

const MAX_LISTINGS_PER_SIDE: usize = 16;

#[derive(Clone)]
pub(crate) struct RequestSender {
    sender: mpsc::Sender<Queued>,
    local: Arc<AtomicUsize>,
    remote: Arc<AtomicUsize>,
}

type Queued = (Request, Option<DirectorySlot>);

pub(crate) struct DirectorySlot(Arc<AtomicUsize>);

impl Drop for DirectorySlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn request_channel() -> (RequestSender, mpsc::Receiver<Queued>) {
    let (sender, rx) = mpsc::channel();
    (
        RequestSender {
            sender,
            local: Arc::default(),
            remote: Arc::default(),
        },
        rx,
    )
}

impl RequestSender {
    pub(crate) fn send(&self, request: Request) -> Result<(), mpsc::TrySendError<()>> {
        // Reserve only for directory reads. Disconnect and cancellation do
        // not compete for capacity, and the router keeps its existing order.
        let counter = match request.action {
            Action::Local(_) | Action::RestoreLocal(_) | Action::Children { remote: false, .. } => {
                Some(&self.local)
            }
            Action::Remote(_) | Action::Children { remote: true, .. } => Some(&self.remote),
            _ => None,
        };
        let slot = if let Some(counter) = counter {
            counter
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    (used < MAX_LISTINGS_PER_SIDE).then_some(used + 1)
                })
                .map_err(|_| mpsc::TrySendError::Full(()))?;
            Some(DirectorySlot(counter.clone()))
        } else {
            None
        };
        self.sender
            .send((request, slot))
            .map_err(|_| mpsc::TrySendError::Disconnected(()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::TrySendError::{Disconnected, Full};

    use super::*;

    fn request(action: Action) -> Request {
        Request {
            epoch: 1,
            serial: 1,
            action,
        }
    }

    #[test]
    fn paused_directory_worker_bounds_both_queues_and_leaves_control_available() {
        let (tx, router) = request_channel();
        let (forward, paused) = mpsc::channel();
        let refresh = || request(Action::Remote("/".into()));
        for _ in 0..MAX_LISTINGS_PER_SIDE {
            tx.send(refresh()).unwrap();
            forward.send(router.try_recv().unwrap()).unwrap();
        }
        let other = tx.clone();
        for _ in 0..1000 {
            assert_eq!(other.send(refresh()), Err(Full(())));
        }
        assert_eq!(
            other.send(request(Action::Children {
                remote: true,
                path: "/".into()
            })),
            Err(Full(()))
        );
        assert!(router.try_recv().is_err());
        for _ in 0..MAX_LISTINGS_PER_SIDE {
            tx.send(request(Action::Local(".".into()))).unwrap();
        }
        assert_eq!(
            tx.send(request(Action::RestoreLocal(vec![]))),
            Err(Full(()))
        );
        tx.send(request(Action::Disconnect)).unwrap();
        let actions: Vec<_> = router.try_iter().collect();
        assert_eq!(actions.len(), MAX_LISTINGS_PER_SIDE + 1);
        assert!(matches!(
            actions.last().unwrap().0.action,
            Action::Disconnect
        ));

        let running = paused.try_recv().unwrap();
        assert_eq!(other.send(refresh()), Err(Full(())));
        drop(running);
        other.send(refresh()).unwrap();
        assert_eq!(tx.send(refresh()), Err(Full(())));
    }

    #[test]
    fn stopped_router_releases_every_rejected_listing() {
        let (tx, router) = request_channel();
        drop(router);
        for _ in 0..=MAX_LISTINGS_PER_SIDE {
            assert_eq!(
                tx.send(request(Action::Local(".".into()))),
                Err(Disconnected(()))
            );
        }
    }
}
