//! A read keeps its slot from UI submission through the router and the
//! destination worker. Moving work to the second queue cannot replenish slots.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

use super::worker::{Action, Request};

const MAX_LISTINGS_PER_SIDE: usize = 16;
const MAX_MONITOR_READS: usize = 8;
// One worker reads files serially. Keep only a small burst of pending PDF
// opens behind it, independently from directory navigation and monitoring.
// Office and image reads share a separate burst budget per worker.
const MAX_MEDIA_READS: usize = 4;
const MEDIA_FULL: &str = "Too many images or Office files are loading. Try again shortly.";
const MAX_PDF_OPENS: usize = 4;
const PDF_FULL: &str = "Too many PDFs are loading. Try again after a file opens.";
const DIRECTORY_FULL: &str = "Directory queue is full. Try again after a read finishes.";
const MONITOR_FULL: &str = "Monitoring queue is full. Try refreshing again shortly.";

#[derive(Clone)]
pub(crate) struct RequestSender {
    sender: mpsc::Sender<Queued>,
    local: Arc<AtomicUsize>,
    remote: Arc<AtomicUsize>,
    monitor: Arc<AtomicUsize>,
    media: Arc<AtomicUsize>,
    pdf: Arc<AtomicUsize>,
}

type Queued = (Request, Option<ReadSlot>);

pub(crate) struct ReadSlot(Arc<AtomicUsize>);

impl Drop for ReadSlot {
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
            monitor: Arc::default(),
            media: Arc::default(),
            pdf: Arc::default(),
        },
        rx,
    )
}

impl RequestSender {
    pub(crate) fn send(&self, request: Request) -> Result<(), mpsc::TrySendError<&'static str>> {
        use crate::server_apps_worker::Action as App;
        // Count reads across screens, including requests whose dialog has
        // already closed. Disconnect, signals and cancellation remain available.
        let budget = match request.action {
            Action::Local(_) | Action::RestoreLocal(_) | Action::Children { remote: false, .. } => {
                Some((&self.local, MAX_LISTINGS_PER_SIDE, DIRECTORY_FULL))
            }
            Action::Remote(_) | Action::Children { remote: true, .. } => {
                Some((&self.remote, MAX_LISTINGS_PER_SIDE, DIRECTORY_FULL))
            }
            Action::OpenOffice(.., Some(_)) => Some((&self.pdf, MAX_PDF_OPENS, PDF_FULL)),
            Action::OpenOffice(..) | Action::ServerApps(App::ReadImage(..)) => {
                Some((&self.media, MAX_MEDIA_READS, MEDIA_FULL))
            }
            Action::MetricsSample(_)
            | Action::LogsDiscover
            | Action::LogsRead(_)
            | Action::PortsRead { .. }
            | Action::ServerApps(
                App::Disks | App::NetworkSettings | App::Processes | App::ProcessDetails(_),
            ) => Some((&self.monitor, MAX_MONITOR_READS, MONITOR_FULL)),
            _ => None,
        };
        let slot = if let Some((counter, limit, message)) = budget {
            counter
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    (used < limit).then_some(used + 1)
                })
                .map_err(|_| mpsc::TrySendError::Full(message))?;
            Some(ReadSlot(counter.clone()))
        } else {
            None
        };
        self.sender
            .send((request, slot))
            .map_err(|_| mpsc::TrySendError::Disconnected("后台任务已停止"))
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
    fn office_and_image_bursts_share_slots_until_the_consumer_releases_them() {
        let (tx, router) = request_channel();
        let image = || {
            request(Action::ServerApps(
                crate::server_apps_worker::Action::ReadImage(
                    "/test.png".into(),
                    Default::default(),
                ),
            ))
        };
        let office = || {
            request(Action::OpenOffice(
                "/test.docx".into(),
                arcnix_core::config::store::ConfigStore::at("config.json".into()),
                None,
                Default::default(),
                None,
            ))
        };
        let mut paused = Vec::new();
        for i in 0..1000 {
            let result = tx.clone().send(if i % 2 == 0 { image() } else { office() });
            if i < MAX_MEDIA_READS {
                result.unwrap();
                paused.push(router.try_recv().unwrap());
            } else {
                assert_eq!(result, Err(Full(MEDIA_FULL)));
            }
        }
        tx.send(request(Action::Disconnect)).unwrap();
        assert!(matches!(
            router.try_recv().unwrap().0.action,
            Action::Disconnect
        ));
        paused.pop();
        tx.send(office()).unwrap();
        assert_eq!(tx.send(image()), Err(Full(MEDIA_FULL)));
        drop(paused);
        tx.send(image()).unwrap();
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
            assert_eq!(other.send(refresh()), Err(Full(DIRECTORY_FULL)));
        }
        assert_eq!(
            other.send(request(Action::Children {
                remote: true,
                path: "/".into()
            })),
            Err(Full(DIRECTORY_FULL))
        );
        assert!(router.try_recv().is_err());
        for _ in 0..MAX_LISTINGS_PER_SIDE {
            tx.send(request(Action::Local(".".into()))).unwrap();
        }
        assert_eq!(
            tx.send(request(Action::RestoreLocal(vec![]))),
            Err(Full(DIRECTORY_FULL))
        );
        tx.send(request(Action::Disconnect)).unwrap();
        let actions: Vec<_> = router.try_iter().collect();
        assert_eq!(actions.len(), MAX_LISTINGS_PER_SIDE + 1);
        assert!(matches!(
            actions.last().unwrap().0.action,
            Action::Disconnect
        ));

        let running = paused.try_recv().unwrap();
        assert_eq!(other.send(refresh()), Err(Full(DIRECTORY_FULL)));
        drop(running);
        other.send(refresh()).unwrap();
        assert_eq!(tx.send(refresh()), Err(Full(DIRECTORY_FULL)));
    }

    #[test]
    fn abandoned_monitor_reads_share_capacity_without_blocking_control_or_directory_reads() {
        use crate::server_apps_worker::Action as App;
        let (tx, router) = request_channel();
        let refresh = || request(Action::ServerApps(App::ProcessDetails(123)));
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        tx.send(request(Action::PortsRead {
            administrator: false,
            sudo: Default::default(),
            cancel: cancel.clone(),
        }))
        .unwrap();
        for _ in 1..MAX_MONITOR_READS {
            tx.send(refresh()).unwrap();
        }
        let mut paused: Vec<_> = router.try_iter().collect();
        let other = tx.clone();
        for _ in 0..1000 {
            assert_eq!(other.send(refresh()), Err(Full(MONITOR_FULL)));
        }
        for action in [
            Action::MetricsSample(false),
            Action::LogsDiscover,
            Action::LogsRead(Default::default()),
            Action::ServerApps(App::NetworkSettings),
            Action::ServerApps(App::Processes),
            Action::ServerApps(App::Disks),
            Action::PortsRead {
                administrator: false,
                sudo: Default::default(),
                cancel: Default::default(),
            },
        ] {
            assert_eq!(tx.send(request(action)), Err(Full(MONITOR_FULL)));
        }
        cancel.store(true, Ordering::Release);
        assert!(
            matches!(&paused[0].0.action, Action::PortsRead { cancel, .. } if cancel.load(Ordering::Acquire))
        );
        tx.send(request(Action::Remote("/".into()))).unwrap();
        tx.send(request(Action::Disconnect)).unwrap();
        assert_eq!(router.try_iter().count(), 2);
        paused.pop();
        other.send(refresh()).unwrap();
        assert_eq!(tx.send(refresh()), Err(Full(MONITOR_FULL)));
    }

    #[test]
    fn paused_pdf_opens_preserve_control_and_release_on_completion() {
        let (tx, router) = request_channel();
        let (commands, rx) = async_channel::bounded(1);
        let open = || {
            request(Action::OpenOffice(
                "/test.pdf".into(),
                arcnix_core::config::store::ConfigStore::at("config.json".into()),
                None,
                Default::default(),
                Some(rx.clone()),
            ))
        };
        let (forward, paused) = mpsc::channel();
        let mut rejected = 0;
        for _ in 0..1000 {
            match tx.send(open()) {
                Ok(()) => forward.send(router.try_recv().unwrap()).unwrap(),
                Err(Full(PDF_FULL)) => rejected += 1,
                Err(error) => panic!("{error}"),
            }
        }
        let mut pending: Vec<_> = paused.try_iter().collect();
        eprintln!("PDF opens: {} queued, {rejected} rejected", pending.len());
        assert_eq!(pending.len(), MAX_PDF_OPENS);
        assert_eq!(rejected, 1000 - MAX_PDF_OPENS);
        tx.send(request(Action::Disconnect)).unwrap();
        tx.send(request(Action::Remote("/".into()))).unwrap();
        assert_eq!(router.try_iter().count(), 2);
        drop(commands);
        assert!(
            pending.iter().all(
                |(r, _)| matches!(&r.action, Action::OpenOffice(.., Some(rx)) if rx.is_closed())
            )
        );
        pending.pop();
        tx.send(open()).unwrap();
        assert_eq!(tx.send(open()), Err(Full(PDF_FULL)));
    }

    #[test]
    fn stopped_router_releases_every_rejected_listing() {
        let (tx, router) = request_channel();
        drop(router);
        for _ in 0..=MAX_LISTINGS_PER_SIDE {
            assert_eq!(
                tx.send(request(Action::Local(".".into()))),
                Err(Disconnected("后台任务已停止"))
            );
        }
    }
}
