//! Resolve worker instances before borrowing a workspace. Request serials are
//! process-wide and the first one sent to each worker identifies its lifetime.
use crate::worker::Response;
use crate::{SessionMut, State, Update, accepts_response, prepare_log};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Active,
    Parked,
    Handled,
}

impl SessionMut<'_> {
    // A parked notice stays with its owner. Only the redacted log text is shared.
    pub(crate) fn notify(&mut self, message: String) -> String {
        *self.notice = message;
        prepare_log(self.notice, self.secret)
    }
}

impl State {
    pub(crate) fn reply_session(
        &mut self,
        target: &Target,
        server: &Option<String>,
    ) -> Option<SessionMut<'_>> {
        match target {
            Target::Active => Some(self.session_mut()),
            Target::Parked => Some(self.parked.get_mut(server)?.session_mut()),
            Target::Handled => None,
        }
    }

    pub(crate) fn reserve_request(&mut self) -> u64 {
        self.request_serial += 1;
        self.request_serial
    }

    pub(crate) fn route_reply(
        &mut self,
        server: &Option<String>,
        worker_id: u64,
        response: &Response,
    ) -> (Target, bool) {
        // A disconnected job still owns a slot until its final reply. A
        // duplicate completion must never release the next retry of that job.
        let mut released = false;
        match &response.update {
            Update::Finished(id, _)
            | Update::Progress(id, ..)
            | Update::TransferPlan(id, _)
            | Update::TransferFile(id, _)
            | Update::TransferConflict(id, ..)
            | Update::TransferNotice(id, _)
            | Update::TransferReport(id, _) => {
                if self.inflight_transfers.get(id) != Some(&response.serial) {
                    return (Target::Handled, false);
                }
                if matches!(&response.update, Update::Finished(..)) {
                    self.inflight_transfers.remove(id);
                    released = true;
                }
            }
            _ => {}
        }

        let (target, epoch, pending, keepalive) =
            if self.worker.as_ref().is_some_and(|(id, _)| *id == worker_id) {
                (
                    Target::Active,
                    self.epoch,
                    self.file_pending,
                    &mut self.keepalive_pending,
                )
            } else if let Some(session) = self.parked.get_mut(server)
                && session
                    .worker
                    .as_ref()
                    .is_some_and(|(id, _)| *id == worker_id)
            {
                (
                    Target::Parked,
                    session.epoch,
                    session.file_pending,
                    &mut session.keepalive_pending,
                )
            } else {
                return (Target::Handled, released);
            };

        if !accepts_response(epoch, response.epoch) {
            match &response.update {
                // Local browsing continues when the first SSH connection starts.
                Update::Local(..)
                | Update::BrowseError { remote: false, .. }
                | Update::Children { remote: false, .. }
                | Update::Trash { remote: false, .. }
                | Update::Deleted { remote: false, .. }
                | Update::CredentialNotice(_) => {}
                // Let a canceled operation settle its own pending request.
                Update::Trash { .. } | Update::Deleted { .. } | Update::Permissions(_)
                    if pending == Some(response.serial) => {}
                _ => return (Target::Handled, released),
            }
        }

        // Neither heartbeat acknowledgements nor shared transfer counters
        // need a temporary foreground workspace.
        match &response.update {
            Update::Alive => *keepalive = false,
            Update::Progress(id, done, total, actual) => {
                self.transfer_now = std::time::Instant::now();
                if let Some(meter) = self.transfer_meters.get_mut(id) {
                    meter.observe(*actual, self.transfer_now);
                }
                if let Some(job) = self.jobs.iter_mut().find(|job| job.id == *id) {
                    job.transferred_bytes = *done;
                    job.total_bytes = *total;
                }
            }
            _ => return (target, released),
        }
        (Target::Handled, released)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppConfig, Dialog, ServerSession};

    #[test]
    fn parked_replies_never_borrow_the_foreground_and_reconnect_rejects_late_events() {
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("A".to_owned());
        state.selected = key.clone();
        state.epoch = 1;
        state.keepalive_pending = true;
        state.worker = Some((1, crate::worker::request_channel().0));
        let mut other = ServerSession::new(String::new());
        other.selected = Some("B".to_owned());
        other.epoch = 2;
        other.worker = Some((2, crate::worker::request_channel().0));
        other.keepalive_pending = true;
        other.dialog = Some(Dialog::TextEditor);
        state.swap_session(&mut other);
        state.parked.insert(key.clone(), other);
        let heartbeat = Response {
            epoch: 1,
            serial: 3,
            update: Update::Alive,
        };
        assert_eq!(
            state.route_reply(&key, 1, &heartbeat),
            (Target::Handled, false)
        );
        assert!(!state.parked[&key].keepalive_pending);
        assert!(state.keepalive_pending);
        assert_eq!(state.selected.as_deref(), Some("B"));
        assert!(matches!(state.dialog, Some(Dialog::TextEditor)));

        let parked = state.parked.get_mut(&key).unwrap();
        parked.epoch = 3;
        parked.keepalive_pending = true;
        state.route_reply(&key, 1, &heartbeat);
        assert!(state.parked[&key].keepalive_pending);
        state.parked.get_mut(&key).unwrap().worker = Some((4, crate::worker::request_channel().0));
        state.route_reply(
            &key,
            1,
            &Response {
                epoch: 3,
                ..heartbeat
            },
        );
        assert!(state.parked[&key].keepalive_pending);
    }

    #[test]
    fn only_the_pending_remote_operation_can_settle_after_disconnect() {
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        state.worker = Some((1, crate::worker::request_channel().0));
        state.epoch = 2;
        state.file_pending = Some(7);
        let mut reply = Response {
            epoch: 1,
            serial: 6,
            update: Update::Permissions(Ok(1)),
        };
        assert_eq!(
            state.route_reply(&None, 1, &reply),
            (Target::Handled, false)
        );
        reply.serial = 7;
        assert_eq!(state.route_reply(&None, 1, &reply), (Target::Active, false));
        reply.update = Update::Disconnected;
        assert_eq!(
            state.route_reply(&None, 1, &reply),
            (Target::Handled, false)
        );
    }

    #[test]
    fn late_transfer_completion_settles_once_and_cannot_release_a_retry() {
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let done = Response {
            epoch: 1,
            serial: 2,
            update: Update::Finished("job".into(), Ok(())),
        };
        state.inflight_transfers.insert("job".into(), 2);
        assert_eq!(state.route_reply(&None, 1, &done), (Target::Handled, true));
        assert_eq!(state.route_reply(&None, 1, &done), (Target::Handled, false));
        state.inflight_transfers.insert("job".into(), 3);
        assert_eq!(state.route_reply(&None, 1, &done), (Target::Handled, false));
        assert_eq!(state.inflight_transfers["job"], 3);
    }
}
