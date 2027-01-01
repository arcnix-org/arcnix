//! Explicit disconnect ends a session, including running transfers. A lost
//! connection has a different policy and only shares connection-app cleanup.
use std::result::Result;

use crate::session_routing::Target;
use crate::*;

pub(super) fn closes_dialog(dialog: &Option<Dialog>) -> bool {
    matches!(
        dialog,
        Some(
            Dialog::TransferConflict
                | Dialog::ConfirmOfficeSave(_)
                | Dialog::ConfirmOfficeClose(_)
                | Dialog::DesktopTimeZone
                | Dialog::DesktopIcons
                | Dialog::DockShortcuts
                | Dialog::RedisNewKey
                | Dialog::RedisDeleteKey
                | Dialog::Fail2banChange
                | Dialog::ScheduleChange
                | Dialog::CaddySite
                | Dialog::FirewallChange
                | Dialog::PortForwardRule
                | Dialog::PortForwardDelete
        )
    )
}

impl SessionMut<'_> {
    pub(super) fn begin_disconnect(&mut self) -> Result<(), &'static str> {
        if *self.system_task_running {
            return Err("系统软件任务正在执行，请等待完成后断开连接");
        }
        code_editor::cancel(self);
        file_context::cancel_deletion(self.deletion.as_ref());
        file_properties::cancel(self.properties.as_ref());
        Ok(())
    }

    pub(super) fn advance_epoch(&mut self, epoch: u64, language: Language) {
        *self.suspended_transfer_progress = None;
        if matches!(self.dialog, Some(Dialog::TransferProgress(_))) {
            *self.dialog = None;
        }
        file_elevation::reset_session(self, language);
        *self.pending_local_shell = None;
        *self.epoch = epoch;
    }

    pub(super) fn reset_connection_apps(&mut self) {
        self.server_apps.processes.details.cancel();
        *self.server_apps = Default::default();
        self.ports.reset();
        *self.docker = Default::default();
        *self.redis = Default::default();
        self.fail2ban.reset();
        *self.caddy = Default::default();
        self.firewall.reset();
        self.schedule.reset();
        self.port_forwards.reset();
        self.pgadmin.reset();
        *self.disks = Default::default();
        *self.compose = Default::default();
        *self.install = Default::default();
        *self.octoscode = Default::default();
        if matches!(
            self.dialog,
            Some(
                Dialog::ProcessDetails
                    | Dialog::Octoscode
                    | Dialog::TerminatePortProcess
                    | Dialog::PortForwardRule
                    | Dialog::PortForwardDelete
                    | Dialog::ScheduleChange
                    | Dialog::Fail2banChange
                    | Dialog::CaddySite
                    | Dialog::FirewallChange
            )
        ) {
            *self.dialog = None;
            self.dialog_error.clear();
        }
    }

    fn clear_documents(&mut self) {
        *self.images = Default::default();
        *self.pdf = Default::default();
        *self.office = Default::default();
        self.office_viewports.clear();
        if matches!(self.dialog, Some(Dialog::OpenDesktopFile(_))) {
            *self.desktop_file_picker = None;
            *self.dialog = None;
            self.dialog_error.clear();
        }
    }

    fn clear_connection(&mut self) {
        *self.connected = false;
        *self.sync_scope = None;
        *self.connecting = false;
        *self.fingerprint = None;
        *self.remote_ready = false;
        self.remote.clear();
        self.remote_selection.clear();
        *self.remote_request = 0;
        self.trash[1] = Default::default();
        self.reset_connection_apps();
        *self.metrics = Default::default();
        *self.system_logs = Default::default();
        self.session_rules.clear();
        self.queue_rules.clear();
        self.workbench.fullscreen = false;
    }

    fn connection_lost(&mut self, language: Language) {
        self.clear_documents();
        file_elevation::reset_session(self, language);
        // The conflict dialog belongs to a running transfer with its own
        // connection. It must remain answerable after the control channel dies.
        if (*self.dialog != Some(Dialog::TransferConflict) && closes_dialog(self.dialog))
            || matches!(
                self.dialog,
                Some(Dialog::Launcher | Dialog::SystemPower(..))
            )
        {
            *self.dialog = None;
        }
        video_player::stop_playback(self.video);
        server_desktop::remove_session_window(self, WorkspacePage::Player);
        #[cfg(any(windows, target_os = "linux"))]
        self.web_browser.close(self.dialog);
        operations::connection_lost(self);
        terminal::disconnected(self);
        software::on_connection_lost(self.software);
        self.file_browser.reset(true);
        self.clear_connection();
    }

    pub(super) fn finish_disconnect(&mut self) {
        self.clear_documents();
        video_player::stop_playback(self.video);
        #[cfg(any(windows, target_os = "linux"))]
        self.web_browser.close(self.dialog);
        #[cfg(windows)]
        {
            self.wsl.cancel();
            *self.wsl = Default::default();
        }
        terminal::disconnected(self);
        self.transfer_attempts.clear();
        *self.sftp_available = false;
        *self.keepalive_pending = false;
        self.secret.clear();
        *self.remember_ssh_credential = false;
        *self.connecting_with_saved_credential = false;
        self.file_browser.reset_session();
        *self.software = Default::default();
        code_editor::disconnect(self);
        *self.operations = Default::default();
        self.clear_connection();
        self.workbench.reset_open_windows();
        *self.workspace_page = match self.workbench.active {
            server_desktop::Tab::TransferFiles => WorkspacePage::TransferFiles,
            server_desktop::Tab::PortForwarding => WorkspacePage::PortForwarding,
            _ => WorkspacePage::Desktop,
        };
    }
}

impl State {
    /// Called after route_reply verifies the worker generation and epoch.
    /// Keep the epoch so independently running transfers can still reply.
    pub(super) fn connection_lost(
        &mut self,
        target: Target,
        server: &Option<String>,
        message: &str,
    ) -> Vec<String> {
        let serial = self.reserve_request();
        let mut language = self.config.settings.resolved_language();
        let mut session = match target {
            Target::Active => {
                language = i18n::workspace_language(self);
                self.session_mut()
            }
            Target::Parked => {
                let Some(session) = self.parked.get_mut(server) else {
                    return Vec::new();
                };
                session.session_mut()
            }
            Target::Handled => return Vec::new(),
        };
        session.connection_lost(language);
        let mut logs = Vec::new();
        if let Some((_, tx)) = session.worker.as_ref()
            && let Err(TrySendError::Full(error) | TrySendError::Disconnected(error)) =
                tx.send(Request {
                    epoch: *session.epoch,
                    serial,
                    action: Action::Terminal(terminal_worker::Action::Detach),
                })
        {
            logs.push(prepare_log(error, session.secret));
        }
        logs.push(prepare_log(
            &format!("SSH 连接已断开：{message}"),
            session.secret,
        ));
        let owner = session.selected.clone();
        for job in &mut self.jobs {
            if Some(&job.server_id) == owner.as_ref() && job.status == TransferStatus::Queued {
                job.status = TransferStatus::Cancelled;
            }
        }
        logs
    }

    /// On disconnect, retain partial files for retry. User cancellation may
    /// discard them. The worker's final reply still owns the in-flight slot.
    pub(super) fn cancel_transfers(&mut self, key: &Option<String>, discard: bool) {
        let (attempts, conflict, waiting) = if key == &self.selected {
            (
                &self.transfer_attempts,
                &mut self.transfer_conflict,
                &mut self.transfer_conflicts,
            )
        } else if let Some(session) = self.parked.get_mut(key) {
            (
                &session.transfer_attempts,
                &mut session.transfer_conflict,
                &mut session.transfer_conflicts,
            )
        } else {
            return;
        };
        self.transfer_now = std::time::Instant::now();
        for (id, attempt) in attempts {
            attempt.stop(discard);
            if let Some(meter) = self.transfer_meters.get_mut(id) {
                meter.finish(self.transfer_now);
            }
        }
        *conflict = None;
        waiting.clear();
        let mut cancelled = Vec::new();
        for job in &mut self.jobs {
            if Some(&job.server_id) != key.as_ref() {
                continue;
            }
            if matches!(job.status, TransferStatus::Queued | TransferStatus::Running) {
                job.status = TransferStatus::Cancelled;
            }
            if job.status == TransferStatus::Cancelled {
                cancelled.push(job.id.clone());
            }
        }
        for id in cancelled {
            self.queued_pauses.remove(&id);
            transfer_details::finish(self, &id, &TransferStatus::Cancelled);
        }
    }

    pub(super) fn disconnect_parked(
        &mut self,
        key: &Option<String>,
        discard: bool,
    ) -> Result<(), &'static str> {
        let Some(session) = self.parked.get_mut(key) else {
            return Ok(());
        };
        if let Err(message) = session.session_mut().begin_disconnect() {
            session.notice = message.to_owned();
            return Err(message);
        }
        self.cancel_transfers(key, false);
        self.next_epoch += 1;
        let epoch = self.next_epoch;
        let serial = self.reserve_request();
        let session = self
            .parked
            .get_mut(key)
            .expect("disconnect keeps the session until cleanup completes");
        let mut fields = session.session_mut();
        if closes_dialog(fields.dialog) && fields.file_pending.is_none() {
            *fields.dialog = None;
            fields.dialog_error.clear();
        }
        fields.advance_epoch(epoch, self.config.settings.resolved_language());
        fields.finish_disconnect();

        // Disconnect advances the worker generation and resets the terminal
        // router. ConnectionLost instead detaches its terminal explicitly.
        let result = if let Some((_, tx)) = &session.worker {
            tx.send(Request {
                epoch,
                serial,
                action: Action::Disconnect,
            })
            .map_err(|err| match err {
                TrySendError::Full(message) | TrySendError::Disconnected(message) => message,
            })
        } else {
            Ok(())
        };
        if discard {
            self.parked.remove(key);
        } else if let Err(message) = result {
            session.notice = message.to_owned();
            session.worker = None;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: &str, server: &str, status: TransferStatus) -> TransferJob {
        TransferJob {
            id: id.into(),
            server_id: server.into(),
            direction: TransferDirection::Upload,
            local_path: "local".into(),
            remote_path: "/remote".into(),
            total_bytes: 10,
            transferred_bytes: 0,
            status,
            relay: None,
        }
    }

    #[test]
    fn parked_loss_keeps_running_transfers_and_conflicts_until_explicit_disconnect() {
        use std::sync::mpsc::{TryRecvError, channel};

        use arcnix_core::files::transfer::{ConflictAction, TransferConflict};

        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let (lost, lost_rx) = worker::request_channel();
        let (active, active_rx) = worker::request_channel();
        let key = Some("A".to_owned());
        state.selected = key.clone();
        state.worker = Some((1, lost));
        state.connected = true;
        state.epoch = 1;
        state.secret = "private-value".into();
        state.software.pending = Some(5);
        server_desktop::select_app(&mut state, WorkspacePage::Files(7));
        server_desktop::select_app(&mut state, WorkspacePage::Player);
        state.workbench.fullscreen = true;
        let attempt = TransferAttempt::default();
        state
            .transfer_attempts
            .insert("upload".into(), attempt.clone());
        let (reply, decisions) = channel();
        let conflict = transfer_ui::PendingConflict {
            identity: "A".into(),
            job_id: "upload".into(),
            info: TransferConflict {
                direction: TransferDirection::Upload,
                source_path: "local".into(),
                destination_path: "/remote".into(),
                source_size: 10,
                destination_size: 1,
                source_modified: None,
                destination_modified: None,
            },
            reply,
            action: ConflictAction::Skip,
            scope: worker::ConflictScope::ThisFile,
        };
        state.dialog = Some(Dialog::TransferConflict);
        state.transfer_conflicts.push_back(conflict.clone());
        state.transfer_conflict = Some(conflict);

        let mut other = ServerSession::new(String::new());
        other.worker = Some((2, active));
        other.epoch = 2;
        other.selected = Some("B".into());
        other.secret = "other-value".into();
        other.connected = true;
        other.dialog = Some(Dialog::TextEditor);
        state.swap_session(&mut other);
        state.parked.insert(key.clone(), other);
        state.next_epoch = 2;
        state.request_serial = 5;
        state.jobs = vec![
            job("upload", "A", TransferStatus::Running),
            job("queued", "A", TransferStatus::Queued),
            job("other", "B", TransferStatus::Queued),
        ];
        state.inflight_transfers.insert("upload".into(), 3);
        let response = worker::Response {
            epoch: 1,
            serial: 4,
            update: Update::ConnectionLost("failure: private-value".into()),
        };
        let (target, _) = state.route_reply(&key, 1, &response);
        assert_eq!(target, Target::Parked);
        let Update::ConnectionLost(message) = response.update else {
            unreachable!()
        };
        let logs = state.connection_lost(target, &key, &message);
        assert_eq!(logs.len(), 1);
        assert!(logs[0].contains("[redacted]") && !logs[0].contains("private-value"));
        let (detach, _) = lost_rx.try_recv().unwrap();
        assert_eq!((detach.epoch, detach.serial), (1, 6));
        assert!(matches!(
            detach.action,
            Action::Terminal(terminal_worker::Action::Detach)
        ));
        let parked = &state.parked[&key];
        assert!(!parked.connected && !parked.workbench.fullscreen);
        assert_eq!(parked.workspace_page, WorkspacePage::Files(7));
        assert!(!parked.workbench.apps.contains(&WorkspacePage::Player));
        assert!(parked.software.pending.is_none());
        assert_eq!(parked.epoch, 1);
        assert!(matches!(parked.dialog, Some(Dialog::TransferConflict)));
        assert!(parked.transfer_conflict.is_some());
        assert_eq!(parked.transfer_conflicts.len(), 1);
        assert!(matches!(decisions.try_recv(), Err(TryRecvError::Empty)));
        assert!(!attempt.cancel.load(Ordering::Acquire));
        assert_eq!(state.jobs[0].status, TransferStatus::Running);
        assert_eq!(state.jobs[1].status, TransferStatus::Cancelled);
        assert_eq!(state.jobs[2].status, TransferStatus::Queued);
        assert_eq!(
            state.route_reply(
                &key,
                1,
                &worker::Response {
                    epoch: 1,
                    serial: 3,
                    update: Update::Progress("upload".into(), 7, 10, 7)
                }
            ),
            (Target::Handled, false)
        );
        assert_eq!(state.jobs[0].transferred_bytes, 7);

        state.disconnect_parked(&key, false).unwrap();
        assert!(matches!(
            lost_rx.try_recv().unwrap().0.action,
            Action::Disconnect
        ));
        assert!(attempt.cancel.load(Ordering::Acquire));
        assert_eq!(state.jobs[0].status, TransferStatus::Cancelled);
        assert!(matches!(
            decisions.try_recv(),
            Err(TryRecvError::Disconnected)
        ));
        assert!(state.parked[&key].dialog.is_none());
        assert_eq!(state.parked[&key].epoch, 3);
        assert!(state.connected && !state.background);
        assert!(matches!(state.dialog, Some(Dialog::TextEditor)));
        assert_eq!(state.secret, "other-value");
        assert!(active_rx.try_recv().is_err());
    }

    #[test]
    fn parked_disconnect_resets_only_its_worker_and_releases_the_slot_on_completion() {
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("A".to_owned());
        let (a, a_rx) = worker::request_channel();
        let (b, b_rx) = worker::request_channel();
        state.selected = key.clone();
        state.worker = Some((1, a));
        state.connected = true;
        state.epoch = 1;
        state.terminal.rename_draft = "terminal A".into();
        state.secret = "secret A".into();
        file_elevation::show(&mut state, file_elevation::Retry::Delete(Vec::new()));
        let running = TransferAttempt::default();
        state
            .transfer_attempts
            .insert("upload".into(), running.clone());
        let mut other = ServerSession::new(String::new());
        other.selected = Some("B".to_owned());
        other.worker = Some((2, b));
        other.epoch = 2;
        other.connected = true;
        other.dialog = Some(Dialog::TextEditor);
        other.terminal.rename_draft = "terminal B".into();
        other.secret = "secret B".into();
        let other_attempt = TransferAttempt::default();
        other
            .transfer_attempts
            .insert("other".into(), other_attempt.clone());
        state.swap_session(&mut other);
        state.parked.insert(key.clone(), other);
        state.next_epoch = 2;
        state.request_serial = 4;
        state.jobs = vec![
            job("upload", "A", TransferStatus::Running),
            job("waiting", "A", TransferStatus::Queued),
            job("other", "B", TransferStatus::Running),
        ];
        state.queued_pauses.insert("waiting".into());
        state.inflight_transfers.insert("upload".into(), 3);
        state.inflight_transfers.insert("other".into(), 4);

        state.disconnect_parked(&key, false).unwrap();
        let (request, _) = a_rx.try_recv().unwrap();
        assert!(matches!(request.action, Action::Disconnect));
        assert_eq!((request.epoch, request.serial), (3, 5));
        assert!(b_rx.try_recv().is_err());
        let closed = &state.parked[&key];
        assert!(!closed.connected);
        assert_eq!(closed.epoch, 3);
        assert!(closed.terminal.rename_draft.is_empty());
        assert!(closed.secret.is_empty());
        assert!(closed.file_elevation.is_none() && closed.dialog.is_none());
        assert!(closed.transfer_attempts.is_empty());
        assert!(running.cancel.load(Ordering::Acquire));
        assert!(!running.discard.load(Ordering::Relaxed));
        assert_eq!(state.jobs[0].status, TransferStatus::Cancelled);
        assert_eq!(state.jobs[1].status, TransferStatus::Cancelled);
        assert!(!state.queued_pauses.contains("waiting"));
        assert_eq!(state.inflight_transfers.get("upload"), Some(&3));
        let late = worker::Response {
            epoch: 1,
            serial: 3,
            update: Update::Finished("upload".into(), Ok(())),
        };
        assert_eq!(state.route_reply(&key, 1, &late), (Target::Handled, true));
        assert_eq!(state.route_reply(&key, 1, &late), (Target::Handled, false));
        assert_eq!(state.jobs[0].status, TransferStatus::Cancelled);
        assert_eq!(state.inflight_transfers.get("other"), Some(&4));
        assert_eq!(state.jobs[2].status, TransferStatus::Running);
        assert!(!other_attempt.cancel.load(Ordering::Acquire));
        assert!(state.connected && !state.background);
        assert_eq!(state.selected.as_deref(), Some("B"));
        assert_eq!(state.epoch, 2);
        assert_eq!(state.terminal.rename_draft, "terminal B");
        assert_eq!(state.secret, "secret B");
        assert!(matches!(state.dialog, Some(Dialog::TextEditor)));
    }

    #[test]
    fn busy_parked_session_is_retained_until_discard_can_disconnect_it() {
        let mut state = State::new(AppConfig::default(), String::new(), "foreground".into());
        let key = Some("A".to_owned());
        let (worker, rx) = worker::request_channel();
        let mut parked = ServerSession::new(String::new());
        parked.selected = key.clone();
        parked.worker = Some((1, worker));
        parked.connected = true;
        parked.system_task_running = true;
        state.parked.insert(key.clone(), parked);
        assert!(state.disconnect_parked(&key, true).is_err());
        assert!(state.parked[&key].connected);
        assert!(!state.parked[&key].notice.is_empty());
        assert_eq!(state.notice, "foreground");
        assert_eq!(state.next_epoch, 0);
        assert!(rx.try_recv().is_err());
        state.parked.get_mut(&key).unwrap().system_task_running = false;
        state.disconnect_parked(&key, true).unwrap();
        assert!(!state.parked.contains_key(&key));
        assert!(matches!(
            rx.try_recv().unwrap().0.action,
            Action::Disconnect
        ));
    }
}
