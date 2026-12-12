//! Serialize reservations on the UI thread. The queue, path exclusions and
//! request sequence are shared, but each attempt belongs to one worker.
use crate::*;

impl State {
    pub(crate) fn dispatch_transfers(&mut self, limit: usize) {
        self.dispatch_queue(&self.selected.clone(), limit);
        if self.background {
            return;
        }
        let parked = self
            .parked
            .iter()
            .filter(|(key, session)| {
                session.connected
                    && !session.queue_paused
                    && self.jobs.iter().any(|job| {
                        job.status == TransferStatus::Queued && Some(&job.server_id) == key.as_ref()
                    })
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in parked {
            self.dispatch_queue(&key, limit);
        }
    }

    fn dispatch_queue(&mut self, key: &Option<String>, limit: usize) {
        let active = key == &self.selected;
        let (epoch, worker, running) = if active {
            if !self.connected
                || self.queue_paused
                || self.system_task_running
                || self.deletion.is_some()
                || !self.code.pending.is_empty()
                || self.properties.as_ref().is_some_and(|p| p.is_running())
            {
                return;
            }
            (
                self.epoch,
                self.worker.clone(),
                self.transfer_attempts.len(),
            )
        } else {
            let Some(session) = self.parked.get(key) else {
                return;
            };
            if !session.connected
                || session.queue_paused
                || session.system_task_running
                || session.deletion.is_some()
                || !session.code.pending.is_empty()
                || session.properties.as_ref().is_some_and(|p| p.is_running())
            {
                return;
            }
            (
                session.epoch,
                session.worker.clone(),
                session.transfer_attempts.len(),
            )
        };

        for _ in running..limit {
            let Some(index) = self.jobs.iter().position(|job| {
                job.status == TransferStatus::Queued
                    && Some(&job.server_id) == key.as_ref()
                    && !self.inflight_transfers.contains_key(&job.id)
                    && !workspace::transfer_paused(self, &job.id)
                    && !self.jobs.iter().any(|other| {
                        self.inflight_transfers.contains_key(&other.id)
                            && transfer_worker::overlap(job, other)
                    })
            }) else {
                break;
            };
            let serial = self.reserve_request();
            let job = &self.jobs[index];
            let id = job.id.clone();
            let parked = self.parked.get(key);
            let options = transfer_worker::Options {
                policy: transfer_ui::policy(self, parked, &id, job.direction),
                desktop_upload: parked
                    .map_or(&self.desktop_uploads, |p| &p.desktop_uploads)
                    .contains(&id),
                direct: self.direct_copies.get(&id).copied(),
            };
            let attempt = TransferAttempt::default();
            let mut job = job.clone();
            job.status = TransferStatus::Running;
            let request = Request {
                epoch,
                serial,
                action: Action::TransferInteractive {
                    job,
                    cancel: attempt.cancel.clone(),
                    discard: attempt.discard.clone(),
                    paused: attempt.paused.clone(),
                    options,
                },
            };
            // Worker responses cannot run until this synchronous revision
            // returns. Publish an attempt only after the channel accepts it.
            if !worker
                .as_ref()
                .is_some_and(|(_, tx)| tx.send(request).is_ok())
            {
                self.jobs[index].status = TransferStatus::Failed("Worker stopped".into());
                self.transfer_meters.remove(&id);
                continue;
            }
            self.jobs[index].status = TransferStatus::Running;
            self.inflight_transfers.insert(id.clone(), serial);
            self.transfer_now = std::time::Instant::now();
            self.transfer_meters
                .insert(id.clone(), transfer_progress::Meter::new(self.transfer_now));
            let attempts = if active {
                &mut self.transfer_attempts
            } else {
                &mut self.parked.get_mut(key).unwrap().transfer_attempts
            };
            attempts.insert(id, attempt);
        }
    }
}

#[cfg(test)]
mod tests {
    use arcnix_core::files::transfer::ConflictAction;

    use super::*;

    fn job(server: &str, id: &str, local: &str) -> TransferJob {
        TransferJob {
            id: id.into(),
            server_id: server.into(),
            direction: TransferDirection::Upload,
            local_path: local.into(),
            remote_path: format!("/{id}"),
            total_bytes: 0,
            transferred_bytes: 0,
            status: TransferStatus::Queued,
            relay: None,
        }
    }

    #[test]
    fn parked_dispatch_uses_its_own_worker_rules_and_controls_without_touching_the_foreground() {
        let mut s = State::new(AppConfig::default(), String::new(), String::new());
        s.connected = true;
        s.selected = Some("foreground".into());
        s.dialog = Some(Dialog::TextEditor);
        s.epoch = 1;
        s.session_rules
            .insert(TransferDirection::Upload, ConflictAction::Skip);
        let (active, front) = worker::request_channel();
        s.worker = Some((1, active));
        let (parked, back) = worker::request_channel();
        let mut session = ServerSession::new(String::new());
        session.connected = true;
        session.selected = Some("parked".into());
        session.worker = Some((2, parked));
        session.epoch = 9;
        session
            .session_rules
            .insert(TransferDirection::Upload, ConflictAction::Overwrite);
        session.desktop_uploads.insert("second".into());
        let key = session.selected.clone();
        s.parked.insert(key.clone(), session);
        s.jobs = vec![
            job("foreground", "first", "shared"),
            job("parked", "overlap", "shared"),
            job("parked", "second", "other"),
        ];
        s.request_serial = 10;
        s.dispatch_transfers(1);
        let (a, _) = front.try_recv().unwrap();
        let (b, _) = back.try_recv().unwrap();
        assert_eq!((a.epoch, a.serial, b.epoch, b.serial), (1, 11, 9, 12));
        assert!(matches!(s.jobs[1].status, TransferStatus::Queued));
        let Action::TransferInteractive {
            job,
            options,
            cancel,
            ..
        } = b.action
        else {
            panic!()
        };
        assert_eq!(job.id, "second");
        assert_eq!(options.policy, Some(ConflictAction::Overwrite));
        assert!(options.desktop_upload);
        assert_eq!(s.inflight_transfers["second"], 12);
        s.parked[&key].transfer_attempts["second"].stop(false);
        assert!(cancel.load(Ordering::Acquire));
        assert!(!s.transfer_attempts["first"].cancel.load(Ordering::Acquire));
        assert_eq!(s.selected.as_deref(), Some("foreground"));
        assert!(matches!(s.dialog, Some(Dialog::TextEditor)));
        assert!(!s.background);
        s.dispatch_transfers(1);
        assert!(back.try_recv().is_err());
    }

    #[test]
    fn busy_or_stopped_parked_worker_does_not_consume_shared_capacity() {
        let mut s = State::new(AppConfig::default(), String::new(), String::new());
        let mut session = ServerSession::new(String::new());
        session.selected = Some("parked".into());
        session.connected = true;
        session.system_task_running = true;
        session.worker = Some((2, worker::request_channel().0));
        let key = session.selected.clone();
        s.parked.insert(key.clone(), session);
        s.jobs.push(job("parked", "item", "local"));
        s.dispatch_transfers(1);
        assert_eq!(s.jobs[0].status, TransferStatus::Queued);
        s.parked.get_mut(&key).unwrap().system_task_running = false;
        s.dispatch_transfers(1);
        assert!(matches!(s.jobs[0].status, TransferStatus::Failed(_)));
        assert!(s.inflight_transfers.is_empty());
        assert!(s.parked[&key].transfer_attempts.is_empty());
        assert!(s.transfer_meters.is_empty());
    }
}
