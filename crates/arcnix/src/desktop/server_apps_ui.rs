use std::time::{Duration, Instant};

use arcnix_core::desktop::server_apps::{
    Applications, ClockSample, DesktopApp, DesktopPreferences, DesktopWindow,
};
use arcnix_core::desktop::sync::{self, DesktopResult, Pending};

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::text_action;
use crate::server_apps_worker::{Action as AppAction, Reply};
use crate::session_routing::Target;
use crate::*;

#[derive(Clone, Default)]
pub(crate) struct DesktopState {
    pub applications: Applications,
    #[cfg(windows)]
    pub cookies: browser_cookies::Runtime,
    pub clock: Option<(u64, ClockSample)>,
    clock_pending: Option<u64>,
    clock_checked_at: Option<Instant>,
    pub time_zone: desktop_system_settings::TimeZoneState,
    pub device: device_info_ui::Runtime,
    pub system_update: system_update_ui::Runtime,
    pub power_pending: Option<(u64, arcnix_core::connection::host::PowerAction)>,
    pub connected_address: String,
    pub discover_pending: Option<u64>,
    pub discover_error: String,
    pub preferences: DesktopPreferences,
    pub preferences_loaded: bool,
    pub preferences_pending: Option<u64>,
    pub save_pending: Option<u64>,
    save_started: Option<Instant>,
    show_saving: bool,
    pub preferences_error: String,
    writing: Option<DesktopPreferences>,
    pending: Option<Pending<DesktopPreferences>>,
    conflict: Option<(DesktopPreferences, Vec<String>)>,
    sync_after: Option<Instant>,
    journal_error: bool,
    pub files_locations: Option<Vec<arcnix_core::connection::remote::FileLocation>>,
    pub files_locations_pending: Option<u64>,
    pub files_tag: Option<files_ui::TagFilter>,
    pub files_open_pending: Option<files_ui::ItemRequest>,
    pub files_search: files_search::Search,
    pub files_cleanup: files_ui::Cleanup,
    pub customization: desktop_customization_ui::Runtime,
    pub wallpapers: wallpaper_ui::Runtime,
    pub network: network_ui::Runtime,
    pub processes: processes_ui::Runtime,
    pub shortcut_error: String,
    pub recording_shortcut: bool,
}

pub(crate) fn desktop_dark(s: &State) -> bool {
    desktop_appearance_ui::dark(s)
}

pub(crate) fn themed(s: &State, base: &str) -> String {
    if s.connected
        && s.navigation == navigation::Page::Servers
        && s.workbench.active == server_desktop::Tab::Desktop
    {
        format!(
            "{base} {}",
            if desktop_dark(s) {
                "theme-dark desktop-dark"
            } else {
                "theme-light desktop-light"
            }
        )
    } else {
        base.to_owned()
    }
}

impl Ui {
    pub(crate) fn server_apps_connected(&self) {
        self.discover_server_apps();
        self.read_desktop_time_zone();
        #[cfg(windows)]
        browser_cookies::tick(self);
        if let Some(path) = self
            .state
            .with(|s| desktop_sync_path(&self.store, s.sync_scope.as_deref()))
        {
            match sync::load_desktop_pending(&path) {
                Ok(pending) => self.state.revise(|s| s.server_apps.pending = pending),
                Err(error) => self.state.revise(|s| {
                    s.server_apps.journal_error = true;
                    s.server_apps.preferences_error = error.to_string();
                }),
            }
        }
        self.read_desktop_preferences();
        if self.state.with(server_desktop::visible) {
            self.refresh_desktop_items(false);
        }
    }
    pub(crate) fn tick_desktop_clock(&self) {
        let due = self.state.with(|s| {
            server_desktop::visible(s)
                && (desktop_customization_ui::panel_mode(s)
                    || desktop_customization_ui::floating_dock_status(s)
                    || (settings_visible(s)
                        && desktop_customization_ui::settings_page(s)
                            == desktop_customization_ui::SettingsPage::DateTime))
                && s.server_apps.clock_pending.is_none()
                && s.server_apps
                    .clock_checked_at
                    .is_none_or(|checked| checked.elapsed() >= Duration::from_secs(60))
        });
        if due {
            let serial = self.send(Action::ServerApps(AppAction::Clock));
            self.state
                .revise(|s| s.server_apps.clock_pending = Some(serial));
        }
    }
    pub(crate) fn refresh_desktop_clock(&self) {
        self.state.revise(|s| {
            s.server_apps.clock_checked_at = None;
            s.server_apps.clock_pending = None;
        });
        self.tick_desktop_clock();
    }
    pub(crate) fn discover_server_apps(&self) {
        if !self
            .state
            .with(|s| s.connected && s.server_apps.discover_pending.is_none())
        {
            return;
        }
        let serial = self.send(Action::ServerApps(AppAction::Discover));
        self.state.revise(|s| {
            s.server_apps.discover_pending = Some(serial);
            s.server_apps.discover_error.clear();
        });
    }
    fn read_desktop_preferences(&self) {
        if !self.state.with(|s| {
            s.connected
                && s.server_apps.preferences_pending.is_none()
                && s.server_apps.save_pending.is_none()
                && s.server_apps.conflict.is_none()
        }) {
            return;
        }
        let serial = self.send(Action::ServerApps(AppAction::ReadPreferences));
        self.state.revise(|s| {
            s.server_apps.preferences_pending = Some(serial);
            if !s.server_apps.journal_error {
                s.server_apps.preferences_error.clear();
            }
            s.server_apps.sync_after = Some(Instant::now() + Duration::from_secs(15));
        });
    }
    fn save_desktop_interval(&self, seconds: Option<u64>) {
        if self.state.with(preferences_ready) {
            let mut prefs = self.state.with(desired);
            prefs.resource_interval_seconds = seconds;
            self.queue_desktop_preferences(prefs);
        }
    }
    fn persist_desktop_sync(
        &self,
        pending: Option<&Pending<DesktopPreferences>>,
    ) -> anyhow::Result<()> {
        self.state
            .with(|s| persist_desktop_sync(&self.store, s.sync_scope.as_deref(), pending))
    }
    pub(crate) fn tick_desktop_sync(&self) {
        let update = self.state.with(|s| {
            let show = slow_settings_save(s);
            (show != s.server_apps.show_saving).then_some(show)
        });
        if let Some(show) = update {
            self.state.revise(|s| s.server_apps.show_saving = show);
        }
        if !self.state.with(|s| {
            let desktop = &s.server_apps;
            s.connected
                && desktop.preferences_pending.is_none()
                && desktop.save_pending.is_none()
                && desktop.conflict.is_none()
                && desktop.sync_after.is_none_or(|due| Instant::now() >= due)
        }) {
            return;
        }
        if self
            .state
            .with(|s| s.server_apps.preferences_loaded && s.server_apps.pending.is_some())
        {
            self.send_desktop_sync();
        } else {
            self.read_desktop_preferences();
        }
    }
    fn send_desktop_sync(&self) {
        let request = self
            .state
            .revise(|s| s.session_mut().prepare_desktop_sync(&self.store));
        if let Some(action) = request {
            let result = self.submit_worker(action).map_err(|(_, error)| error);
            self.state
                .revise(|s| s.server_apps.desktop_submitted(result));
            if let Err(message) = result {
                self.log(message);
            }
        }
    }

    pub(crate) fn queue_desktop_preferences(&self, prefs: DesktopPreferences) {
        if self
            .state
            .revise(|s| s.session_mut().stage_preferences(&self.store, prefs))
        {
            self.send_desktop_sync();
        }
    }
    fn resolve_desktop_sync(&self, keep_local: bool) {
        let input = self.state.with(|s| {
            Some((
                s.server_apps.pending.clone()?,
                s.server_apps.conflict.clone()?.0,
            ))
        });
        if let Some((pending, remote)) = input {
            match sync::resolve_desktop(&pending, &remote, keep_local) {
                Ok((desired, _)) => {
                    let pending = Pending {
                        base: remote,
                        desired,
                        attempted: None,
                    };
                    match self.persist_desktop_sync(Some(&pending)) {
                        Ok(()) => {
                            self.state.revise(|s| {
                                s.server_apps.conflict = None;
                                s.server_apps.pending = Some(pending);
                                s.server_apps.preferences_error.clear();
                            });
                            self.send_desktop_sync();
                        }
                        Err(error) => self
                            .state
                            .revise(|s| s.server_apps.preferences_error = error.to_string()),
                    }
                }
                Err(error) => self
                    .state
                    .revise(|s| s.server_apps.preferences_error = error.to_string()),
            }
        }
    }
    pub(crate) fn remember_desktop_layout(&self) {
        if self
            .state
            .revise(|s| s.session_mut().stage_layout(&self.store))
        {
            self.send_desktop_sync();
        }
    }
}

fn desktop_sync_path(store: &ConfigStore, scope: Option<&str>) -> Option<PathBuf> {
    Some(
        store
            .path()
            .with_file_name("sync-outbox")
            .join(scope?)
            .join("desktop.json"),
    )
}

fn persist_desktop_sync(
    store: &ConfigStore,
    scope: Option<&str>,
    pending: Option<&Pending<DesktopPreferences>>,
) -> anyhow::Result<()> {
    let path = desktop_sync_path(store, scope)
        .ok_or_else(|| anyhow::anyhow!("Missing SSH sync identity"))?;
    if let Some(pending) = pending {
        sync::save_desktop_pending(&path, pending)
    } else {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

impl DesktopState {
    pub(crate) fn reset_clock(&mut self) {
        self.clock_checked_at = None;
        self.clock_pending = None;
    }

    fn ready(&self, connected: bool) -> bool {
        connected && self.preferences_loaded && !self.journal_error
    }

    pub(crate) fn current(&self) -> &DesktopPreferences {
        self.pending
            .as_ref()
            .map_or(&self.preferences, |pending| &pending.desired)
    }

    fn desktop_submitted(&mut self, result: std::result::Result<u64, &'static str>) {
        match result {
            Ok(serial) => {
                self.save_pending = Some(serial);
                self.save_started = Some(Instant::now());
                self.writing = self.pending.as_ref().map(|pending| pending.desired.clone());
            }
            Err(error) => {
                // No acknowledgement will arrive. Keep the journal available
                // for the next sync tick or reconnect instead of wedging the slot.
                self.preferences_error = error.into();
                self.sync_after = Some(Instant::now() + Duration::from_secs(5));
            }
        }
    }
}

impl SessionMut<'_> {
    pub(crate) fn submit_existing(
        &self,
        serial: u64,
        action: Action,
    ) -> std::result::Result<u64, &'static str> {
        self.worker
            .as_ref()
            .ok_or("后台任务已停止")
            .and_then(|(_, tx)| {
                tx.send(Request {
                    epoch: *self.epoch,
                    serial,
                    action,
                })
                .map(|()| serial)
                .map_err(|error| match error {
                    TrySendError::Full(message) | TrySendError::Disconnected(message) => message,
                })
            })
    }

    fn stage_layout(&mut self, store: &ConfigStore) -> bool {
        let mut prefs = self.server_apps.current().clone();
        if *self.local_desktop != Some(local_desktop::Target::ReadOnlyHost) {
            prefs.terminal = terminal::layout(self);
        }
        prefs.windows = self.workbench.windows.clone();
        self.server_apps.current() != &prefs && self.stage_preferences(store, prefs)
    }

    pub(crate) fn stage_preferences(
        &mut self,
        store: &ConfigStore,
        desired: DesktopPreferences,
    ) -> bool {
        let desktop = &mut *self.server_apps;
        if !desktop.ready(*self.connected) {
            return false;
        }
        let base = desktop.pending.as_ref().map_or_else(
            || desktop.preferences.clone(),
            |pending| pending.base.clone(),
        );
        let attempted = desktop.writing.clone().or_else(|| {
            desktop
                .pending
                .as_ref()
                .and_then(|pending| pending.attempted.clone())
        });
        let pending = Pending {
            base,
            desired,
            attempted,
        };
        if let Err(error) = persist_desktop_sync(store, self.sync_scope.as_deref(), Some(&pending))
        {
            desktop.preferences_error = error.to_string();
            return false;
        }
        desktop.pending = Some(pending);
        desktop.preferences_error.clear();
        desktop.sync_after = None;
        true
    }

    fn prepare_desktop_sync(&mut self, store: &ConfigStore) -> Option<Action> {
        let desktop = &mut *self.server_apps;
        if !desktop.ready(*self.connected)
            || desktop.preferences_pending.is_some()
            || desktop.save_pending.is_some()
            || desktop.conflict.is_some()
        {
            return None;
        }
        let pending = desktop.pending.as_mut()?;
        let request = pending.clone();
        if pending.attempted.is_none() {
            pending.attempted = Some(pending.desired.clone());
            if let Err(error) =
                persist_desktop_sync(store, self.sync_scope.as_deref(), Some(pending))
            {
                pending.attempted = None;
                desktop.preferences_error = error.to_string();
                return None;
            }
        }
        Some(Action::ServerApps(AppAction::WritePreferences(Box::new(
            request,
        ))))
    }
}

impl State {
    pub(crate) fn remember_parked_layout(
        &mut self,
        server: &Option<String>,
        store: &ConfigStore,
    ) -> Option<String> {
        let session = self.parked.get_mut(server)?;
        let mut fields = session.session_mut();
        if !fields.stage_layout(store) {
            return None;
        }
        self.send_parked_desktop_sync(server, store)
    }

    fn send_parked_desktop_sync(
        &mut self,
        server: &Option<String>,
        store: &ConfigStore,
    ) -> Option<String> {
        let action = self
            .parked
            .get_mut(server)?
            .session_mut()
            .prepare_desktop_sync(store)?;
        let serial = self.reserve_request();
        let session = self.parked.get_mut(server)?;
        let result = session.session_mut().submit_existing(serial, action);
        session.server_apps.desktop_submitted(result);
        result
            .err()
            .map(|error| prepare_log(error, &session.secret))
    }
}

pub(crate) fn desired(s: &State) -> DesktopPreferences {
    current(s).clone()
}

fn slow_settings_save(s: &State) -> bool {
    let desktop = &s.server_apps;
    [desktop.save_started, desktop.time_zone.write_started]
        .into_iter()
        .flatten()
        .any(|started| started.elapsed() >= Duration::from_secs(5))
}

pub(crate) fn settings_save_status(s: &State) -> String {
    if s.server_apps.show_saving && slow_settings_save(s) {
        "Saving…".into()
    } else {
        String::new()
    }
}
pub(crate) fn current(s: &State) -> &DesktopPreferences {
    s.server_apps.current()
}
pub(crate) fn preferences_ready(s: &State) -> bool {
    s.server_apps.ready(s.connected)
}
pub(crate) fn resource_interval(s: &State) -> u64 {
    s.server_apps
        .preferences
        .resource_interval_seconds
        .unwrap_or(s.config.settings.resource_interval_seconds)
}

pub(crate) fn settings_visible(s: &State) -> bool {
    server_desktop::visible(s) && s.workspace_page == WorkspacePage::Settings
}

pub(crate) enum SessionFollowUp {
    None,
    Log(String),
    SendDesktopSync,
    RefreshClock,
    RefreshProcesses,
    RefreshAfterProcessSignal,
    AgentThink,
    RememberImageOpen(String),
    PickerReadDirectory(String),
    #[cfg(windows)]
    BrowserCookiesTick,
    RefreshDesktopItems,
    NavigateFiles(String),
    OpenRemoteFile(String),
    NginxCertificates,
    CaddyCertificates,
    ScheduleReopenDialog,
    ScheduleRefreshKeepingError,
    Redis(redis_ui::FollowUp),
    Docker(docker_ui::FollowUp),
}

impl Ui {
    pub(crate) fn session_server_app_reply(
        &self,
        target: &Target,
        server: &Option<String>,
        serial: u64,
        result: std::result::Result<Reply, String>,
    ) {
        match self.state.revise(|s| {
            s.apply_session_server_app_reply(target, server, serial, result, &self.store)
        }) {
            // Stale and duplicate replies need no further delivery.
            Ok(SessionFollowUp::None) | Err(_) => {}
            Ok(SessionFollowUp::Log(log)) => {
                self.record_log(log);
            }
            Ok(SessionFollowUp::SendDesktopSync) => {
                self.send_desktop_sync();
            }
            Ok(SessionFollowUp::RefreshClock) => {
                self.refresh_desktop_clock();
            }
            Ok(SessionFollowUp::RefreshProcesses) => {
                processes_ui::finish_stale_refresh(self);
            }
            Ok(SessionFollowUp::RefreshAfterProcessSignal) => {
                processes_ui::refresh_after_signal(self);
            }
            Ok(SessionFollowUp::AgentThink) => {
                self.agent_think();
            }
            Ok(SessionFollowUp::RememberImageOpen(path)) => {
                file_open::remember(
                    self,
                    &path,
                    arcnix_core::files::file_associations::FileApp::ImageViewer,
                );
            }
            Ok(SessionFollowUp::PickerReadDirectory(path)) => {
                desktop_file_picker::read_directory(self, path);
            }
            #[cfg(windows)]
            Ok(SessionFollowUp::BrowserCookiesTick) => {
                browser_cookies::tick(self);
            }
            Ok(SessionFollowUp::RefreshDesktopItems) => {
                self.refresh_desktop_items(true);
            }
            Ok(SessionFollowUp::NavigateFiles(path)) => {
                file_browser::navigate(self, true, path);
            }
            Ok(SessionFollowUp::OpenRemoteFile(path)) => {
                file_browser::open_remote_file(self, &path);
            }
            Ok(SessionFollowUp::NginxCertificates) => {
                self.nginx_certificates();
            }
            Ok(SessionFollowUp::CaddyCertificates) => {
                self.caddy_certificates();
            }
            Ok(SessionFollowUp::ScheduleReopenDialog) => {
                let error = self.state.with(|s| s.dialog_error.clone());
                self.open_dialog(Dialog::ScheduleChange);
                self.state.revise(|s| s.dialog_error = error);
            }
            Ok(SessionFollowUp::ScheduleRefreshKeepingError) => {
                schedule_ui::refresh_keeping_error(self);
            }
            Ok(SessionFollowUp::Redis(follow)) => {
                redis_ui::run_follow_up(self, follow);
            }
            Ok(SessionFollowUp::Docker(follow)) => {
                docker_ui::run_follow_up(self, follow);
            }
        }
    }
}

impl State {
    pub(crate) fn apply_session_server_app_reply(
        &mut self,
        target: &Target,
        server: &Option<String>,
        serial: u64,
        result: std::result::Result<Reply, String>,
        store: &ConfigStore,
    ) -> std::result::Result<SessionFollowUp, Box<std::result::Result<Reply, String>>> {
        let navigation = self.navigation;
        let sync_desktop = |state: &mut State| {
            if *target == Target::Parked {
                state
                    .send_parked_desktop_sync(server, store)
                    .map_or(SessionFollowUp::None, SessionFollowUp::Log)
            } else {
                SessionFollowUp::SendDesktopSync
            }
        };
        let Some(mut session) = self.reply_session(target, server) else {
            return Ok(SessionFollowUp::None);
        };
        if let Some((_, action)) = session
            .server_apps
            .power_pending
            .filter(|(id, _)| *id == serial)
        {
            session.server_apps.power_pending = None;
            let log = match result {
                Ok(Reply::Operated) => prepare_log(
                    &i18n::translate(match action {
                        arcnix_core::connection::host::PowerAction::Restart => {
                            "System restart requested"
                        }
                        arcnix_core::connection::host::PowerAction::ShutDown => {
                            "System shutdown requested"
                        }
                    }),
                    session.secret,
                ),
                Err(error) => session.notify(error),
                _ => session.notify(i18n::translate("Unexpected power response")),
            };
            return Ok(SessionFollowUp::Log(log));
        }
        let Some(result) = system_update_ui::apply(&mut session, serial, result) else {
            return Ok(SessionFollowUp::None);
        };
        let result = match wallpaper_ui::apply(&mut session, serial, result, store) {
            Ok(wallpaper_ui::FollowUp::None) => return Ok(SessionFollowUp::None),
            Ok(wallpaper_ui::FollowUp::Log(log)) => return Ok(SessionFollowUp::Log(log)),
            Ok(wallpaper_ui::FollowUp::SyncDesktop) => {
                return Ok(sync_desktop(self));
            }
            Err(remaining) => *remaining,
        };
        let result = match image_viewer::apply(&mut session, serial, result) {
            Ok(Some(path)) => return Ok(SessionFollowUp::RememberImageOpen(path)),
            Ok(None) => return Ok(SessionFollowUp::None),
            Err(remaining) => *remaining,
        };
        let result = match desktop_file_picker::apply(&mut session, target, serial, result) {
            Ok(Some(path)) => return Ok(SessionFollowUp::PickerReadDirectory(path)),
            Ok(None) => return Ok(SessionFollowUp::None),
            Err(remaining) => *remaining,
        };
        let Some(result) = device_info_ui::apply(&mut session, serial, result) else {
            return Ok(SessionFollowUp::None);
        };
        #[cfg(windows)]
        let result = match browser_cookies::apply(&mut session, target, serial, result) {
            Ok(true) => return Ok(SessionFollowUp::BrowserCookiesTick),
            Ok(false) => return Ok(SessionFollowUp::None),
            Err(remaining) => *remaining,
        };
        let result = match desktop_customization_ui::apply(&mut session, target, serial, result) {
            Ok(true) => return Ok(SessionFollowUp::RefreshDesktopItems),
            Ok(false) => return Ok(SessionFollowUp::None),
            Err(remaining) => *remaining,
        };
        let result = match files_ui::apply_cleanup(&mut session, serial, result, store) {
            Ok(true) => {
                return Ok(sync_desktop(self));
            }
            Ok(false) => return Ok(SessionFollowUp::None),
            Err(remaining) => *remaining,
        };
        let result =
            match files_ui::apply_item_opened(&mut session, target, serial, result, navigation) {
                Ok(files_ui::OpenFollowUp::None) => return Ok(SessionFollowUp::None),
                Ok(files_ui::OpenFollowUp::Navigate(path)) => {
                    return Ok(SessionFollowUp::NavigateFiles(path));
                }
                Ok(files_ui::OpenFollowUp::OpenFile(path)) => {
                    return Ok(SessionFollowUp::OpenRemoteFile(path));
                }
                Ok(files_ui::OpenFollowUp::Log(log)) => return Ok(SessionFollowUp::Log(log)),
                Err(remaining) => *remaining,
            };
        let result =
            match desktop_system_settings::apply_time_zone(&mut session, target, serial, result) {
                Ok(true) => return Ok(SessionFollowUp::RefreshClock),
                Ok(false) => return Ok(SessionFollowUp::None),
                Err(remaining) => *remaining,
            };
        let Some(result) = disks_ui::apply(&mut session, serial, result) else {
            return Ok(SessionFollowUp::None);
        };
        let Some(result) = network_ui::apply(&mut session, serial, result) else {
            return Ok(SessionFollowUp::None);
        };
        let Some(result) = terminal_commands::apply(&mut session, serial, result) else {
            return Ok(SessionFollowUp::None);
        };
        let result = match processes_ui::apply(&mut session, target, serial, result) {
            Ok(true) => return Ok(SessionFollowUp::RefreshProcesses),
            Ok(false) => return Ok(SessionFollowUp::None),
            Err(remaining) => *remaining,
        };
        let result = match process_details_ui::apply(&mut session, target, serial, result) {
            Ok(true) => return Ok(SessionFollowUp::RefreshAfterProcessSignal),
            Ok(false) => return Ok(SessionFollowUp::None),
            Err(remaining) => *remaining,
        };
        let result = match terminal_agent::apply(&mut session, target, serial, result) {
            Ok(true) => return Ok(SessionFollowUp::AgentThink),
            Ok(false) => return Ok(SessionFollowUp::None),
            Err(remaining) => *remaining,
        };
        let Some(result) = compose_ui::apply(&mut session, serial, result) else {
            return Ok(SessionFollowUp::None);
        };
        let result = match nginx_ui::apply(&mut session, target, serial, result) {
            Ok(true) => return Ok(SessionFollowUp::NginxCertificates),
            Ok(false) => return Ok(SessionFollowUp::None),
            Err(remaining) => *remaining,
        };
        let Some(result) = fail2ban_ui::apply(&mut session, serial, result) else {
            return Ok(SessionFollowUp::None);
        };
        let result = match caddy_ui::apply(&mut session, target, serial, result) {
            Ok(true) => return Ok(SessionFollowUp::CaddyCertificates),
            Ok(false) => return Ok(SessionFollowUp::None),
            Err(remaining) => *remaining,
        };
        let Some(result) = firewall_ui::apply(&mut session, serial, result) else {
            return Ok(SessionFollowUp::None);
        };
        let result = match schedule_ui::apply(&mut session, target, serial, result) {
            Ok(schedule_ui::FollowUp::None) => return Ok(SessionFollowUp::None),
            Ok(schedule_ui::FollowUp::ReopenDialog) => {
                return Ok(SessionFollowUp::ScheduleReopenDialog);
            }
            Ok(schedule_ui::FollowUp::RefreshKeepingError) => {
                return Ok(SessionFollowUp::ScheduleRefreshKeepingError);
            }
            Err(remaining) => *remaining,
        };
        let Some(result) = software::apply_server_reply(&mut session, serial, result) else {
            return Ok(SessionFollowUp::None);
        };
        let result = match redis_ui::apply(&mut session, target, serial, result) {
            Ok(follow) => return Ok(SessionFollowUp::Redis(follow)),
            Err(remaining) => *remaining,
        };
        match docker_ui::apply(&mut session, target, serial, result) {
            Ok(follow) => Ok(SessionFollowUp::Docker(follow)),
            Err(remaining) => Err(remaining),
        }
    }
}

impl SessionMut<'_> {
    fn apply_discovery(&mut self, result: std::result::Result<Reply, String>) {
        self.server_apps.discover_pending = None;
        let apps = match result {
            Ok(Reply::Applications(apps)) => apps,
            Err(error) => {
                self.server_apps.discover_error = error;
                return;
            }
            _ => {
                self.server_apps.discover_error = "Invalid application detection response".into();
                return;
            }
        };
        for (available, page) in [
            (apps.docker, WorkspacePage::Docker),
            (apps.nginx, WorkspacePage::Nginx),
            (apps.redis, WorkspacePage::Redis),
            (apps.fail2ban, WorkspacePage::Fail2ban),
            (apps.caddy, WorkspacePage::Caddy),
            (apps.ufw, WorkspacePage::Firewall),
            (apps.schedule, WorkspacePage::Schedule),
        ] {
            if !available {
                server_desktop::remove_session_window(self, page);
            }
        }
        if !apps.docker {
            *self.docker = Default::default();
        }
        if !apps.nginx {
            *self.nginx = Default::default();
        }
        if !apps.redis {
            *self.redis = Default::default();
        }
        self.server_apps.applications = apps;
    }

    fn apply_preferences(&mut self, result: std::result::Result<Reply, String>) -> bool {
        let mut save_local_geometry = false;
        self.server_apps.preferences_pending = None;
        match result {
            Ok(Reply::Preferences(prefs)) => {
                let prefs_for_layout = self
                    .server_apps
                    .pending
                    .as_ref()
                    .map_or(&prefs, |pending| &pending.desired);
                if !self.server_apps.preferences_loaded
                    && *self.local_desktop != Some(local_desktop::Target::ReadOnlyHost)
                {
                    terminal::restore(self.terminal, &prefs_for_layout.terminal);
                }
                let mut windows = prefs_for_layout.windows.clone();
                for app in [DesktopApp::Disks, DesktopApp::Services, DesktopApp::Logs] {
                    if let Some(window) = windows.remove(&app) {
                        windows.entry(DesktopApp::Monitor).or_insert(window);
                    }
                }
                if prefs_for_layout.terminal.maximized {
                    windows
                        .entry(DesktopApp::Terminal)
                        .or_insert(DesktopWindow {
                            maximized: true,
                            ..Default::default()
                        });
                }
                if !self.server_apps.preferences_loaded && !self.workbench.windows.is_empty() {
                    windows.append(&mut self.workbench.windows);
                    save_local_geometry = true;
                }
                if self.server_apps.preferences_loaded {
                    for app in self
                        .workbench
                        .apps
                        .iter()
                        .filter_map(|page| server_desktop::app_id(*page))
                    {
                        if let Some(window) = self.workbench.windows.get(&app) {
                            windows.insert(app, *window);
                        }
                    }
                }
                self.workbench.windows = windows;
                self.server_apps.preferences = prefs;
                self.server_apps.preferences_loaded = true;
            }
            Err(error) => {
                if error.starts_with("Invalid desktop preferences") {
                    self.server_apps.preferences_loaded = false;
                }
                self.server_apps.preferences_error = error;
            }
            _ => self.server_apps.preferences_error = "Invalid desktop preferences response".into(),
        }
        save_local_geometry
    }
}

enum FollowUp {
    Discovered,
    Loaded {
        shell: Option<String>,
        save_local_geometry: bool,
    },
    SendActive,
    Log(String),
}

impl Ui {
    pub(crate) fn desktop_reply(
        &self,
        target: &Target,
        server: &Option<String>,
        serial: u64,
        result: std::result::Result<Reply, String>,
    ) {
        match self
            .state
            .revise(|s| s.finish_desktop_reply(target, server, serial, result, &self.store))
        {
            Some(FollowUp::Loaded {
                shell,
                save_local_geometry,
            }) => {
                if *target == Target::Parked {
                    for log in self.state.revise(|s| {
                        s.resume_parked_sync(server, &self.store, save_local_geometry, shell)
                    }) {
                        self.record_log(log);
                    }
                } else {
                    if let Some(shell) = shell {
                        self.terminal_open_shell(shell);
                    }
                    self.terminal_enter();
                    if save_local_geometry {
                        self.remember_desktop_layout();
                    }
                    self.send_desktop_sync();
                }
            }
            Some(FollowUp::Discovered) => {
                self.enter_discovered_apps();
                self.open_pending_local_shell();
                self.terminal_enter();
            }
            Some(FollowUp::SendActive) => self.send_desktop_sync(),
            Some(FollowUp::Log(log)) => self.record_log(log),
            None => {}
        }
    }
}

impl State {
    pub(crate) fn is_desktop_reply(
        &self,
        target: &Target,
        server: &Option<String>,
        serial: u64,
        result: &std::result::Result<Reply, String>,
    ) -> bool {
        // Consume duplicate typed replies even after the next read/write
        // starts. Generic errors must match a live request serial.
        if matches!(
            result,
            Ok(Reply::Preferences(_)
                | Reply::SavedPreferences(_)
                | Reply::Applications(_)
                | Reply::Clock(_)
                | Reply::FileLocations(_))
        ) {
            return true;
        }
        let desktop = match target {
            Target::Active => Some(&self.server_apps),
            Target::Parked => self.parked.get(server).map(|s| &s.server_apps),
            Target::Handled => None,
        };
        desktop.is_some_and(|d| {
            [
                d.preferences_pending,
                d.save_pending,
                d.clock_pending,
                d.discover_pending,
                d.files_locations_pending,
            ]
            .contains(&Some(serial))
        })
    }

    fn resume_parked_sync(
        &mut self,
        server: &Option<String>,
        store: &ConfigStore,
        mut save_local_geometry: bool,
        shell: Option<String>,
    ) -> Vec<String> {
        let mut logs = Vec::new();
        if let Some(shell) = shell {
            let serial = self.reserve_request();
            if let Some(session) = self.parked.get_mut(server) {
                match session.session_mut().open_parked_shell(serial, shell) {
                    Ok(opened) => save_local_geometry |= opened,
                    Err(log) => logs.push(log),
                }
            }
        }
        if save_local_geometry && let Some(session) = self.parked.get_mut(server) {
            session.session_mut().stage_layout(store);
        }
        logs.extend(self.send_parked_desktop_sync(server, store));
        logs
    }

    fn finish_desktop_reply(
        &mut self,
        target: &Target,
        server: &Option<String>,
        serial: u64,
        result: std::result::Result<Reply, String>,
        store: &ConfigStore,
    ) -> Option<FollowUp> {
        let visible = *target == Target::Active && settings_visible(self);
        let mut session = self.reply_session(target, server)?;
        if session.server_apps.discover_pending == Some(serial) {
            session.apply_discovery(result);
            // Background desktops run their visible app hooks on activation.
            // Only an explicitly requested local shell should start now.
            if *target == Target::Active {
                return Some(FollowUp::Discovered);
            }
            return session
                .take_pending_local_shell()
                .map(|shell| FollowUp::Loaded {
                    shell: Some(shell),
                    save_local_geometry: false,
                });
        }
        if session.server_apps.preferences_pending == Some(serial) {
            let save_local_geometry = session.apply_preferences(result);
            return Some(FollowUp::Loaded {
                shell: session.take_pending_local_shell(),
                save_local_geometry,
            });
        }
        let desktop = &mut *session.server_apps;
        if desktop.clock_pending == Some(serial) {
            desktop.clock_pending = None;
            desktop.clock_checked_at = Some(Instant::now());
            if let Ok(Reply::Clock(sample)) = result {
                desktop.clock = Some((serial, sample));
            }
            return None;
        }
        if desktop.files_locations_pending == Some(serial) {
            desktop.files_locations_pending = None;
            desktop.files_locations = Some(match result {
                Ok(Reply::FileLocations(locations)) => locations,
                _ => Vec::new(),
            });
            return None;
        }
        if desktop.save_pending != Some(serial) {
            return None;
        }
        desktop.save_pending = None;
        desktop.save_started = None;
        desktop.sync_after = Some(Instant::now() + Duration::from_secs(5));
        let sent = desktop.writing.take()?;
        let pending = desktop.pending.as_ref()?;
        match result {
            Ok(Reply::SavedPreferences(DesktopResult::Saved(saved))) => {
                let outcome = (|| -> anyhow::Result<_> {
                    let newer = if pending.desired != sent {
                        let (desired, _) =
                            sync::merge_desktop(&sent, &pending.desired, &saved, true)?;
                        (desired != saved).then(|| Pending {
                            base: saved.clone(),
                            desired,
                            attempted: None,
                        })
                    } else {
                        None
                    };
                    // Publish only after the owner's durable outbox reflects this ACK.
                    persist_desktop_sync(store, session.sync_scope.as_deref(), newer.as_ref())?;
                    Ok(newer)
                })();
                let newer = match outcome {
                    Ok(newer) => newer,
                    Err(error) => {
                        desktop.preferences_error = error.to_string();
                        return None;
                    }
                };
                desktop.preferences = saved;
                desktop.pending = newer;
                desktop.preferences_error.clear();
                desktop.pending.as_ref()?;
                if *target == Target::Parked {
                    self.send_parked_desktop_sync(server, store)
                        .map(FollowUp::Log)
                } else {
                    Some(FollowUp::SendActive)
                }
            }
            Ok(Reply::SavedPreferences(DesktopResult::Conflict { remote, paths })) => {
                desktop.conflict = Some((remote, paths));
                (!visible).then(|| {
                    FollowUp::Log(session.notify(i18n::translate(
                        "Desktop sync conflict. Open Settings to resolve.",
                    )))
                })
            }
            Err(error) => {
                desktop.preferences_error = error;
                None
            }
            _ => {
                desktop.preferences_error = "Invalid desktop sync response".into();
                None
            }
        }
    }
}

pub(crate) fn settings(ui: Ui) -> impl Widget {
    use desktop_customization_ui::{SettingsPage, settings_page};

    let state = ui.state;
    row().class("desktop-settings-page settings-surface").fill((
        desktop_customization_ui::settings_tabs(ui.clone()),
        each(state.map(|s| vec![settings_page(s)]))
            .key(|page| *page as u8)
            .children(move |item| {
                let page = item.value.get();
                let content = match page {
                    SettingsPage::General => fragment((
                        device_info_ui::details(ui.clone()),
                        general_settings(ui.clone()),
                    )),
                    SettingsPage::SoftwareUpdate => fragment(system_update_ui::page(ui.clone())),
                    SettingsPage::Network => fragment(network_ui::page(ui.clone())),
                    SettingsPage::DefaultApps => fragment(
                        col().class("desktop-settings-pane").fill(
                            col().class("desktop-settings-group").fill(settings::section_heading("Default apps", true, file_open::restore_file_associations(&ui, true)))
                            .fill(text().class("subtle").content(i18n::bind(
                                "Manage default and alternative apps for remote file extensions.",
                            )))
                            .fill(settings::card((
                                file_open::settings(ui.clone(), true),
                                text()
                                    .class("error")
                                    .content(state.map(|s| s.settings.error.clone())),
                            ))),
                        ),
                    ),
                    SettingsPage::Desktop => fragment(desktop_settings(ui.clone())),
                    SettingsPage::Dock => fragment(desktop_customization_ui::dock_settings(ui.clone())),
                    SettingsPage::Appearance => fragment(desktop_appearance_ui::controls(ui.clone())),
                    SettingsPage::Region => fragment(desktop_system_settings::region(ui.clone())),
                    SettingsPage::DateTime => fragment(desktop_system_settings::date_time(ui.clone())),
                    SettingsPage::Shortcuts => fragment(desktop_shortcuts_ui::controls(ui.clone())),
                    SettingsPage::About => fragment(settings::about(ui.clone(), true)),
                };
                let keep_local = ui.clone();
                let keep_remote = ui.clone();
                col().class("desktop-preferences").fill((
                    content,
                    when(
                        !matches!(
                            page,
                            SettingsPage::Network | SettingsPage::DefaultApps | SettingsPage::About | SettingsPage::SoftwareUpdate
                        ),
                        move || {
                            let keep_local = keep_local.clone();
                            let keep_remote = keep_remote.clone();
                            fragment((
                                when(state.map(|s| s.server_apps.conflict.is_some()), move || {
                                    let local = keep_local.clone();
                                    let remote = keep_remote.clone();
                                    col()
                                        .class("desktop-settings-pane desktop-settings-group")
                                        .fill(text()
                                                .class("section-title")
                                                .content(i18n::bind("Desktop sync conflict")))
                                        .fill(settings::card((
                                            text().class("subtle settings-copyable").content(state.map(|s| {
                                                s.server_apps
                                                    .conflict
                                                    .as_ref()
                                                    .map(|(_, paths)| paths.join(", "))
                                                    .unwrap_or_default()
                                            })),
                                            row().fill((
                                                sapid::button()
                                                    .class("button")
                                                    .label(i18n::bind("Keep local changes"))
                                                    .on_press(move || {
                                                        local.resolve_desktop_sync(true)
                                                    }),
                                                sapid::button()
                                                    .class("button")
                                                    .label(i18n::bind("Keep server changes"))
                                                    .on_press(move || {
                                                        remote.resolve_desktop_sync(false)
                                                    }),
                                            )),
                                        )))
                                }),
                                text()
                                    .class("subtle desktop-settings-status")
                                    .content(i18n::bind(state.map(|s| {
                                        if s.server_apps.save_pending.is_none()
                                            && s.server_apps.pending.is_some()
                                            && s.server_apps.conflict.is_none()
                                        {
                                            "Pending sync"
                                        } else if s.server_apps.preferences_pending.is_some()
                                            && !s.server_apps.preferences_loaded
                                        {
                                            "Loading…"
                                        } else {
                                            ""
                                        }
                                        .to_owned()
                                    }))),
                                text().class("error").content(
                                    state.map(|s| s.server_apps.preferences_error.clone()),
                                ),
                            ))
                        },
                    ),
                ))
            }),
    ))
}

fn general_settings(ui: Ui) -> impl Widget {
    let state = ui.state;
    let reload = ui.clone();
    let detect = ui.clone();
    col().class("desktop-settings-pane").fill((
      col().class("desktop-settings-group").fill(settings::section_heading("Resource refresh interval", true, (
            help_ui::tip("Resource refresh interval", "This server uses the application default until you select an interval here. Sampling runs while the resource views in Monitor are open."),
            settings::restore_desktop_defaults(&ui, "Use application refresh interval", |prefs| prefs.resource_interval_seconds = None),
        )))
      .fill(settings::card(settings::select(&ui, true, "Resource refresh interval",
            std::iter::once((None, "Follow application".to_string())).chain(
                AppSettings::RESOURCE_INTERVALS.into_iter().map(|n| (Some(n), format!("Every {n} s")))),
            |s| current(s).resource_interval_seconds, preferences_ready,
            |ui, seconds| ui.save_desktop_interval(seconds)))),
      col().class("desktop-settings-group").fill(row().class("section-heading").fill((
            text().class("section-title").content(i18n::bind("Server desktop")),
            help_ui::tip("Server desktop settings", "Saved under ~/.arcnix/desktop/ for this SSH user. The Auto color scheme follows the client app. Other servers and users keep their own settings."),
        )))
      .fill(settings::card((
        row().class("choice-list").fill((
            text_action("Reload settings", Icon::Refresh)
                .enabled(state.map(|s| s.connected && s.server_apps.preferences_pending.is_none() && s.server_apps.save_pending.is_none()))
                .on_press(move || reload.read_desktop_preferences()),
            text_action("Detect applications", Icon::Search)
                .enabled(state.map(|s| s.connected && s.server_apps.discover_pending.is_none()))
                .on_press(move || detect.discover_server_apps()),
        )),
        text().class("subtle").content(i18n::bind(state.map(|s| {
            if s.server_apps.applications.docker { "Docker detected" } else { "Docker not detected" }.to_owned()
        }))),
        text().class("error").content(i18n::bind(state.map(|s| s.server_apps.discover_error.clone()))),
        #[cfg(windows)]
        text().class("error").content(i18n::bind(state.map(|s| s.server_apps.cookies.error.clone()))),
      ))),
    ))
}

fn desktop_settings(ui: Ui) -> impl Widget {
    col().class("desktop-settings-pane").fill((
        desktop_customization_ui::layout_controls(ui.clone()),
        desktop_customization_ui::icon_settings(ui.clone()),
        files_ui::cleanup_settings(ui),
    ))
}

#[cfg(test)]
mod layout_tests {
    use arcnix_core::desktop::server_apps::{TerminalLayout, TerminalTab};

    use super::*;

    fn parked_write(store: &ConfigStore, tx: worker::RequestSender) -> (State, Option<String>) {
        let key = Some("A".to_owned());
        let mut state = State::new(AppConfig::default(), String::new(), "foreground".into());
        state.selected = Some("B".into());
        state.sync_scope = Some("scope-b".into());
        state.worker = Some((2, worker::request_channel().0));
        state.request_serial = 2;
        let mut session = ServerSession::new(String::new());
        session.selected = key.clone();
        session.epoch = 7;
        session.worker = Some((1, tx));
        session.sync_scope = Some("scope-a".into());
        session.connected = true;
        session.server_apps.preferences_loaded = true;
        assert!(session.session_mut().stage_preferences(
            store,
            DesktopPreferences {
                theme: Theme::Dark,
                ..Default::default()
            }
        ));
        state.parked.insert(key.clone(), session);
        assert!(state.send_parked_desktop_sync(&key, store).is_none());
        (state, key)
    }

    fn replay(
        state: &mut State,
        key: &Option<String>,
        store: &ConfigStore,
        epoch: u64,
        serial: u64,
        result: std::result::Result<Reply, String>,
    ) -> Option<FollowUp> {
        let response = worker::Response {
            epoch,
            serial,
            update: Update::ServerApps(Box::new(result)),
        };
        let (target, _) = state.route_reply(key, 1, &response);
        if target == Target::Handled {
            return None;
        }
        let Update::ServerApps(result) = response.update else {
            unreachable!()
        };
        assert!(state.is_desktop_reply(&target, key, serial, &result));
        state.finish_desktop_reply(&target, key, serial, *result, store)
    }

    #[test]
    fn parked_discovery_reconciles_only_owner_windows_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let key = Some("A".into());
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        state.selected = Some("B".into());
        state.workbench.apps = vec![WorkspacePage::Caddy];
        state.dialog = Some(Dialog::CaddySite);
        state.dialog_error = "foreground".into();
        let mut session = ServerSession::new(String::new());
        session.worker = Some((1, worker::request_channel().0));
        session.epoch = 7;
        session.server_apps.discover_pending = Some(3);
        session.workbench.apps = vec![WorkspacePage::Caddy, WorkspacePage::Docker];
        session.dialog = Some(Dialog::CaddySite);
        session.dialog_error = "background".into();
        state.parked.insert(key.clone(), session);

        let empty = || Ok(Reply::Applications(Applications::default()));
        assert!(replay(&mut state, &key, &store, 6, 3, empty()).is_none());
        assert!(replay(&mut state, &key, &store, 7, 2, empty()).is_none());
        assert_eq!(state.parked[&key].workbench.apps.len(), 2);
        let apps = Applications {
            docker: true,
            ..Default::default()
        };
        assert!(
            replay(
                &mut state,
                &key,
                &store,
                7,
                3,
                Ok(Reply::Applications(apps))
            )
            .is_none()
        );
        assert!(replay(&mut state, &key, &store, 7, 3, empty()).is_none());
        let parked = &state.parked[&key];
        assert!(parked.server_apps.discover_pending.is_none());
        assert!(parked.server_apps.applications.docker);
        assert_eq!(parked.workbench.apps, [WorkspacePage::Docker]);
        assert!(parked.dialog.is_none() && parked.dialog_error.is_empty());
        assert_eq!(state.selected.as_deref(), Some("B"));
        assert_eq!(state.workbench.apps, [WorkspacePage::Caddy]);
        assert!(state.dialog == Some(Dialog::CaddySite));
        assert_eq!(state.dialog_error, "foreground");
        assert!(!state.server_apps.applications.docker);
        state.parked.remove(&key);
        assert!(replay(&mut state, &key, &store, 7, 3, empty()).is_none());
    }

    #[test]
    fn discovery_finishing_after_preferences_releases_the_chosen_shell_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("local".to_owned());
        let mut session = ServerSession::new(String::new());
        session.local_desktop = Some(local_desktop::Target::Native);
        session.pending_local_shell = Some("chosen".into());
        session.connected = true;
        session.epoch = 7;
        session.worker = Some((1, worker::request_channel().0));
        session.server_apps.preferences_loaded = true;
        session.server_apps.discover_pending = Some(3);
        session.server_apps.applications.docker = true;
        state.parked.insert(key.clone(), session);
        let Some(FollowUp::Loaded {
            shell: Some(shell), ..
        }) = replay(&mut state, &key, &store, 7, 3, Err("unavailable".into()))
        else {
            panic!("expected a shell follow-up")
        };
        assert_eq!(shell, "chosen");
        let parked = &state.parked[&key];
        assert_eq!(parked.server_apps.discover_error, "unavailable");
        assert!(parked.server_apps.applications.docker);
        assert!(parked.pending_local_shell.is_none());
        assert!(state.server_apps.discover_error.is_empty());
        assert!(
            replay(
                &mut state,
                &key,
                &store,
                7,
                3,
                Ok(Reply::Applications(Default::default()))
            )
            .is_none()
        );

        state.epoch = 7;
        state.worker = Some((1, worker::request_channel().0));
        state.server_apps.discover_pending = Some(4);
        assert!(matches!(
            replay(
                &mut state,
                &key,
                &store,
                7,
                4,
                Ok(Reply::Applications(Default::default()))
            ),
            Some(FollowUp::Discovered)
        ));
    }

    #[test]
    fn parked_clock_and_locations_only_settle_matching_requests() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("A".into());
        let mut session = ServerSession::new(String::new());
        session.epoch = 7;
        session.worker = Some((1, worker::request_channel().0));
        session.server_apps.clock_pending = Some(3);
        session.server_apps.files_locations_pending = Some(4);
        state.parked.insert(key.clone(), session);
        state.selected = Some("B".into());
        let clock = |unix_seconds| {
            Ok(Reply::Clock(ClockSample {
                unix_seconds,
                offset_minutes: 0,
                zone: None,
            }))
        };
        for (epoch, serial, time) in [(6, 3, 10), (7, 2, 20), (7, 3, 30), (7, 3, 40)] {
            assert!(replay(&mut state, &key, &store, epoch, serial, clock(time)).is_none());
        }
        assert!(replay(&mut state, &key, &store, 7, 4, Err("unavailable".into())).is_none());
        let desktop = &state.parked[&key].server_apps;
        assert_eq!(desktop.clock.as_ref().unwrap().1.unix_seconds, 30);
        assert!(desktop.clock_pending.is_none() && desktop.clock_checked_at.is_some());
        assert!(desktop.files_locations_pending.is_none());
        assert!(desktop.files_locations.as_ref().unwrap().is_empty());
        assert!(state.server_apps.clock.is_none() && state.server_apps.files_locations.is_none());
        assert_eq!(state.selected.as_deref(), Some("B"));
    }

    #[test]
    fn parked_read_restores_its_pending_layout_and_saves_only_its_own_geometry() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let key = Some("A".to_owned());
        let mut state = State::new(AppConfig::default(), String::new(), "foreground".into());
        state.selected = Some("B".into());
        state.sync_scope = Some("scope-b".into());
        state.worker = Some((2, worker::request_channel().0));
        state.request_serial = 3;
        let (tx, rx) = worker::request_channel();
        let mut session = ServerSession::new(String::new());
        session.selected = key.clone();
        session.epoch = 7;
        session.worker = Some((1, tx));
        session.sync_scope = Some("scope-a".into());
        session.connected = true;
        session.server_apps.preferences_pending = Some(3);
        let mut desired = DesktopPreferences {
            terminal: TerminalLayout {
                tabs: vec![TerminalTab {
                    id: "pending-tab".into(),
                    name: None,
                    directory: None,
                    shell: None,
                }],
                active: "pending-tab".into(),
                maximized: true,
            },
            ..Default::default()
        };
        desired
            .windows
            .insert(DesktopApp::Logs, DesktopWindow::default());
        session.server_apps.pending = Some(Pending {
            base: Default::default(),
            desired,
            attempted: None,
        });
        let local = DesktopWindow {
            maximized: true,
            ..Default::default()
        };
        session.workbench.windows.insert(DesktopApp::Editor, local);
        state.parked.insert(key.clone(), session);
        let reply = || {
            Ok(Reply::Preferences(DesktopPreferences {
                theme: Theme::Dark,
                ..Default::default()
            }))
        };
        assert!(replay(&mut state, &key, &store, 7, 2, reply()).is_none());
        assert_eq!(state.parked[&key].server_apps.preferences_pending, Some(3));
        let Some(FollowUp::Loaded {
            shell: None,
            save_local_geometry,
        }) = replay(&mut state, &key, &store, 7, 3, reply())
        else {
            panic!("expected restored desktop")
        };
        assert!(save_local_geometry);
        let session = &state.parked[&key];
        assert!(session.server_apps.preferences_loaded);
        assert_eq!(session.server_apps.preferences.theme, Theme::Dark);
        assert_eq!(session.terminal.session_count(), 1);
        assert!(session.workbench.windows.contains_key(&DesktopApp::Monitor));
        assert!(session.workbench.windows[&DesktopApp::Terminal].maximized);
        state.resume_parked_sync(&key, &store, save_local_geometry, None);
        let request = rx.try_recv().unwrap().0;
        assert_eq!((request.epoch, request.serial), (7, 4));
        let Action::ServerApps(AppAction::WritePreferences(sent)) = request.action else {
            panic!("expected layout replay")
        };
        assert_eq!(sent.desired.terminal.active, "pending-tab");
        assert_eq!(sent.desired.windows[&DesktopApp::Editor], local);
        assert!(replay(&mut state, &key, &store, 7, 3, reply()).is_none());
        assert_eq!(state.parked[&key].server_apps.save_pending, Some(4));
        assert_eq!(state.selected.as_deref(), Some("B"));
        assert!(state.workbench.windows.is_empty() && !state.server_apps.preferences_loaded);
        assert_eq!(state.terminal.session_count(), 0);
        assert!(!desktop_sync_path(&store, Some("scope-b")).unwrap().exists());
    }

    #[test]
    fn parked_read_error_releases_only_the_requested_local_shell_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("local".to_owned());
        let mut session = ServerSession::new(String::new());
        session.selected = key.clone();
        session.local_desktop = Some(local_desktop::Target::Native);
        session.pending_local_shell = Some("chosen".into());
        session.connected = true;
        session.epoch = 7;
        state.selected = Some("B".into());
        state.request_serial = 3;
        session.local_terminal_supported = true;
        let (tx, rx) = worker::request_channel();
        session.worker = Some((1, tx));
        session.server_apps.preferences_loaded = true;
        session.server_apps.preferences_pending = Some(3);
        state.parked.insert(key.clone(), session);
        let error = "Invalid desktop preferences: bad data";
        assert!(replay(&mut state, &key, &store, 6, 3, Err(error.into())).is_none());
        assert!(rx.try_recv().is_err());
        let Some(FollowUp::Loaded {
            shell,
            save_local_geometry,
        }) = replay(&mut state, &key, &store, 7, 3, Err(error.into()))
        else {
            panic!("expected local shell")
        };
        assert!(!save_local_geometry);
        assert!(
            state
                .resume_parked_sync(&key, &store, save_local_geometry, shell)
                .is_empty()
        );
        let request = rx.try_recv().unwrap().0;
        assert_eq!((request.epoch, request.serial), (7, 4));
        assert!(
            matches!(request.action,Action::Terminal(terminal_worker::Action::Open{shell:Some(shell),..}) if shell=="chosen")
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(state.selected.as_deref(), Some("B"));
        assert_eq!(state.terminal.session_count(), 0);
        let parked = &state.parked[&key];
        assert!(!parked.server_apps.preferences_loaded);
        assert_eq!(parked.server_apps.preferences_error, error);
        assert!(
            parked.pending_local_shell.is_none()
                && parked.server_apps.preferences_pending.is_none()
        );
        assert!(state.server_apps.preferences_error.is_empty());
    }

    #[test]
    fn parked_shell_send_failure_is_confined_to_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("local".to_owned());
        let mut session = ServerSession::new(String::new());
        session.local_desktop = Some(local_desktop::Target::Native);
        session.connected = true;
        session.local_terminal_supported = true;
        session.worker = Some((1, worker::request_channel().0));
        state.parked.insert(key.clone(), session);
        let logs = state.resume_parked_sync(&key, &store, false, Some("chosen".into()));
        assert_eq!(logs.len(), 1);
        let parked = &state.parked[&key];
        assert!(matches!(parked.terminal.status, terminal::Status::Failed));
        assert!(!parked.notice.is_empty());
        assert!(state.notice.is_empty());
        assert_eq!(state.terminal.session_count(), 0);
    }

    #[test]
    fn parked_ack_rebases_newer_edits_and_duplicate_ack_cannot_clear_the_new_journal() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let (tx, rx) = worker::request_channel();
        let (mut state, key) = parked_write(&store, tx);
        assert_eq!(rx.try_recv().unwrap().0.serial, 3);
        let parked = state.parked.get_mut(&key).unwrap();
        let mut desired = parked.server_apps.current().clone();
        desired.language = Some(Language::SimplifiedChinese);
        assert!(parked.session_mut().stage_preferences(&store, desired));
        let saved = DesktopPreferences {
            theme: Theme::Dark,
            resource_interval_seconds: Some(5),
            ..Default::default()
        };
        let ack = || Ok(Reply::SavedPreferences(DesktopResult::Saved(saved.clone())));
        replay(&mut state, &key, &store, 6, 3, ack());
        assert!(rx.try_recv().is_err());
        replay(&mut state, &key, &store, 7, 3, ack());
        let request = rx.try_recv().unwrap().0;
        assert_eq!((request.epoch, request.serial), (7, 4));
        let Action::ServerApps(AppAction::WritePreferences(next)) = request.action else {
            panic!("expected the newer edit")
        };
        assert_eq!(next.base, saved);
        assert_eq!(next.desired.language, Some(Language::SimplifiedChinese));
        assert_eq!(next.desired.resource_interval_seconds, Some(5));
        let path = desktop_sync_path(&store, Some("scope-a")).unwrap();
        let pending = sync::load_desktop_pending(&path).unwrap().unwrap();
        assert_eq!(pending.attempted.as_ref(), Some(&next.desired));
        replay(&mut state, &key, &store, 7, 3, ack());
        assert_eq!(state.parked[&key].server_apps.save_pending, Some(4));
        assert_eq!(sync::load_desktop_pending(&path).unwrap(), Some(pending));
        replay(
            &mut state,
            &key,
            &store,
            7,
            4,
            Ok(Reply::SavedPreferences(DesktopResult::Saved(next.desired))),
        );
        assert!(!path.exists());
        assert!(state.parked[&key].server_apps.pending.is_none());
        assert!(state.server_apps.pending.is_none());
        assert_eq!(state.server_apps.preferences, DesktopPreferences::default());
        assert_eq!(state.notice, "foreground");
        assert!(!desktop_sync_path(&store, Some("scope-b")).unwrap().exists());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn parked_failure_retries_and_conflict_notifies_only_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let (tx, rx) = worker::request_channel();
        let (mut state, key) = parked_write(&store, tx);
        assert_eq!(rx.try_recv().unwrap().0.serial, 3);
        replay(
            &mut state,
            &key,
            &store,
            7,
            3,
            Err("temporary failure".into()),
        );
        let desktop = &state.parked[&key].server_apps;
        assert_eq!(desktop.preferences_error, "temporary failure");
        assert!(desktop.pending.is_some() && desktop.save_pending.is_none());
        assert!(desktop.sync_after.is_some());
        state.send_parked_desktop_sync(&key, &store);
        assert_eq!(rx.try_recv().unwrap().0.serial, 4);
        let conflict = || {
            Ok(Reply::SavedPreferences(DesktopResult::Conflict {
                remote: DesktopPreferences::default(),
                paths: vec!["theme".into()],
            }))
        };
        assert!(replay(&mut state, &key, &store, 7, 3, conflict()).is_none());
        assert!(matches!(
            replay(&mut state, &key, &store, 7, 4, conflict()),
            Some(FollowUp::Log(_))
        ));
        let parked = &state.parked[&key];
        assert!(!parked.notice.is_empty());
        assert!(parked.server_apps.conflict.is_some());
        assert!(parked.server_apps.save_pending.is_none());
        assert!(desktop_sync_path(&store, Some("scope-a")).unwrap().exists());
        state.send_parked_desktop_sync(&key, &store);
        assert!(rx.try_recv().is_err());
        assert!(
            state.server_apps.conflict.is_none() && state.server_apps.preferences_error.is_empty()
        );
        assert_eq!(state.selected.as_deref(), Some("B"));
        assert_eq!(state.notice, "foreground");
        assert!(!state.background);
    }

    #[test]
    fn missing_shell_journals_and_dispatches_only_the_owning_layout() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let key = Some("A".to_owned());
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        state.selected = key.clone();
        state.connected = true;
        state.epoch = 7;
        state.sync_scope = Some("scope-a".into());
        state.server_apps.preferences_loaded = true;
        let layout = TerminalLayout {
            tabs: vec![TerminalTab {
                id: "tab-a".into(),
                name: None,
                directory: None,
                shell: Some("missing".into()),
            }],
            active: "tab-a".into(),
            maximized: false,
        };
        terminal::restore(&mut state.terminal, &layout);
        state.server_apps.preferences.terminal = layout;
        let (a, a_rx) = worker::request_channel();
        let (b, b_rx) = worker::request_channel();
        state.worker = Some((1, a));
        let mut other = ServerSession::new(String::new());
        other.selected = Some("B".into());
        other.sync_scope = Some("scope-b".into());
        other.worker = Some((2, b));
        state.swap_session(&mut other);
        state.parked.insert(key.clone(), other);
        state.request_serial = 2;
        let (_, forget) = terminal::update(
            &mut state.parked.get_mut(&key).unwrap().session_mut(),
            terminal_worker::Event::Notice {
                id: 1,
                message: "missing".into(),
                forget: true,
            },
        )
        .unwrap();
        assert!(forget);
        assert!(state.remember_parked_layout(&key, &store).is_none());
        let (request, _) = a_rx.try_recv().unwrap();
        assert_eq!((request.epoch, request.serial), (7, 3));
        let Action::ServerApps(AppAction::WritePreferences(sent)) = request.action else {
            panic!("expected a layout write")
        };
        assert_eq!(sent.base.terminal.tabs[0].shell.as_deref(), Some("missing"));
        assert!(sent.desired.terminal.tabs[0].shell.is_none());
        assert!(sent.attempted.is_none());
        let path = desktop_sync_path(&store, Some("scope-a")).unwrap();
        let journal = sync::load_desktop_pending(&path).unwrap().unwrap();
        assert_eq!(journal.attempted.as_ref(), Some(&sent.desired));
        assert_eq!(state.parked[&key].server_apps.save_pending, Some(3));
        assert!(!desktop_sync_path(&store, Some("scope-b")).unwrap().exists());
        assert_eq!(state.selected.as_deref(), Some("B"));
        assert!(state.server_apps.pending.is_none() && b_rx.try_recv().is_err());
    }

    #[test]
    fn parked_journal_failure_stays_local_and_rejected_writes_can_retry() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("A".to_owned());
        let mut session = ServerSession::new(String::new());
        session.selected = key.clone();
        session.connected = true;
        session.server_apps.preferences_loaded = true;
        session.server_apps.preferences.terminal.maximized = true;
        session.worker = Some((1, worker::request_channel().0));
        state.parked.insert(key.clone(), session);
        state.remember_parked_layout(&key, &store);
        let desktop = &state.parked[&key].server_apps;
        assert!(!desktop.preferences_error.is_empty() && desktop.pending.is_none());
        assert_eq!(state.request_serial, 0);
        state.parked.get_mut(&key).unwrap().sync_scope = Some("scope-a".into());
        assert!(state.remember_parked_layout(&key, &store).is_some());
        assert!(state.server_apps.preferences_error.is_empty());
        let mut session = state.parked.remove(&key).unwrap();
        assert!(session.server_apps.save_pending.is_none());
        assert!(session.server_apps.sync_after.is_some());
        assert!(!session.server_apps.preferences_error.is_empty());
        let journal =
            sync::load_desktop_pending(&desktop_sync_path(&store, Some("scope-a")).unwrap())
                .unwrap()
                .unwrap();
        assert_eq!(session.server_apps.pending.as_ref(), Some(&journal));
        state.swap_session(&mut session);
        let Some(Action::ServerApps(AppAction::WritePreferences(retry))) =
            state.session_mut().prepare_desktop_sync(&store)
        else {
            panic!("expected a retry")
        };
        assert_eq!(*retry, journal);
        state.server_apps.desktop_submitted(Ok(6));
        assert!(state.session_mut().prepare_desktop_sync(&store).is_none());
    }

    #[test]
    fn parked_pure_data_replies_stay_local_and_ignore_stale_errors() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("A".to_owned());
        state.selected = Some("B".into());
        state.server_apps.device.pending = Some(50);
        state.disks.pending = Some(51);
        state.server_apps.network.pending = Some(52);
        state.server_apps.system_update.pending = Some(53);
        state.server_apps.time_zone.pending = Some(54);
        state.server_apps.power_pending =
            Some((55, arcnix_core::connection::host::PowerAction::Restart));

        let mut parked = ServerSession::new(String::new());
        parked.selected = key.clone();
        parked.server_apps.device.pending = Some(10);
        parked.disks.pending = Some(11);
        parked.server_apps.network.pending = Some(12);
        parked.server_apps.system_update.pending = Some(13);
        parked.server_apps.time_zone.pending = Some(14);
        parked.server_apps.power_pending =
            Some((15, arcnix_core::connection::host::PowerAction::ShutDown));
        state.parked.insert(key.clone(), parked);

        // Matching errors update only the parked owner.
        assert!(matches!(
            state.apply_session_server_app_reply(
                &Target::Parked,
                &key,
                10,
                Err("dev err".into()),
                &store,
            ),
            Ok(SessionFollowUp::None)
        ));
        assert!(matches!(
            state.apply_session_server_app_reply(
                &Target::Parked,
                &key,
                11,
                Err("disk err".into()),
                &store,
            ),
            Ok(SessionFollowUp::None)
        ));
        assert!(matches!(
            state.apply_session_server_app_reply(
                &Target::Parked,
                &key,
                12,
                Err("net err".into()),
                &store,
            ),
            Ok(SessionFollowUp::None)
        ));
        assert!(matches!(
            state.apply_session_server_app_reply(
                &Target::Parked,
                &key,
                13,
                Err("upd err".into()),
                &store,
            ),
            Ok(SessionFollowUp::None)
        ));
        assert!(matches!(
            state.apply_session_server_app_reply(
                &Target::Parked,
                &key,
                14,
                Err("tz err".into()),
                &store,
            ),
            Ok(SessionFollowUp::None)
        ));
        assert!(matches!(
            state.apply_session_server_app_reply(
                &Target::Parked,
                &key,
                15,
                Err("power err".into()),
                &store,
            ),
            Ok(SessionFollowUp::Log(_))
        ));

        let owner = &state.parked[&key];
        assert_eq!(owner.server_apps.device.error, "dev err");
        assert_eq!(owner.disks.error, "disk err");
        assert_eq!(owner.server_apps.network.error, "net err");
        assert_eq!(owner.server_apps.system_update.error, "upd err");
        assert_eq!(owner.server_apps.time_zone.error, "tz err");
        assert_eq!(owner.notice, "power err");

        // Foreground session is completely untouched.
        assert_eq!(state.server_apps.device.pending, Some(50));
        assert!(state.server_apps.device.error.is_empty());
        assert_eq!(state.disks.pending, Some(51));
        assert!(state.disks.error.is_empty());
        assert_eq!(state.server_apps.network.pending, Some(52));
        assert!(state.server_apps.network.error.is_empty());
        assert_eq!(state.server_apps.system_update.pending, Some(53));
        assert!(state.server_apps.system_update.error.is_empty());
        assert_eq!(state.server_apps.time_zone.pending, Some(54));
        assert!(state.server_apps.time_zone.error.is_empty());
        assert!(state.server_apps.power_pending.is_some());
        assert!(state.notice.is_empty());

        // Duplicate errors after a retry starts never clobber the new pending request.
        state
            .parked
            .get_mut(&key)
            .unwrap()
            .server_apps
            .device
            .pending = Some(20);
        state
            .parked
            .get_mut(&key)
            .unwrap()
            .server_apps
            .device
            .error
            .clear();
        assert!(
            state
                .apply_session_server_app_reply(
                    &Target::Parked,
                    &key,
                    10,
                    Err("dup".into()),
                    &store,
                )
                .is_err()
        );
        assert_eq!(state.parked[&key].server_apps.device.pending, Some(20));
        assert!(state.parked[&key].server_apps.device.error.is_empty());
    }

    #[test]
    fn parked_software_redis_and_docker_replies_stay_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("A".to_owned());
        state.selected = Some("B".into());
        state.software.pending = Some(50);
        state.redis.pending = Some(51);
        state.docker.pending = Some(52);
        state.dialog = Some(Dialog::DockerAction);

        let mut parked = ServerSession::new(String::new());
        parked.selected = key.clone();
        parked.software.pending = Some(10);
        parked.redis.pending = Some(11);
        parked.docker.pending = Some(12);
        parked.dialog = Some(Dialog::DockerAction);
        state.parked.insert(key.clone(), parked);

        assert!(matches!(
            state.apply_session_server_app_reply(
                &Target::Parked,
                &key,
                10,
                Err("pkg err".into()),
                &store
            ),
            Ok(SessionFollowUp::None)
        ));
        assert!(matches!(
            state.apply_session_server_app_reply(
                &Target::Parked,
                &key,
                11,
                Err("redis err".into()),
                &store,
            ),
            Ok(SessionFollowUp::Redis(_))
        ));
        assert!(matches!(
            state.apply_session_server_app_reply(
                &Target::Parked,
                &key,
                12,
                Ok(Reply::Operated),
                &store
            ),
            Ok(SessionFollowUp::Docker(docker_ui::FollowUp::Log(_)))
        ));

        let owner = &state.parked[&key];
        assert!(owner.software.pending.is_none());
        assert_eq!(owner.software.error, "pkg err");
        assert!(owner.redis.pending.is_none());
        assert!(owner.docker.pending.is_none());
        assert!(owner.dialog.is_none());

        assert_eq!(state.software.pending, Some(50));
        assert!(state.software.error.is_empty());
        assert_eq!(state.redis.pending, Some(51));
        assert_eq!(state.docker.pending, Some(52));
        assert!(state.dialog == Some(Dialog::DockerAction));
    }

    #[test]
    fn parked_desktop_media_and_file_replies_stay_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("A".to_owned());
        state.selected = Some("B".into());
        state.server_apps.files_open_pending = Some(files_ui::ItemRequest {
            serial: 80,
            path: "/fg".into(),
        });

        let (tx, _rx) = worker::request_channel();
        let mut parked = ServerSession::new(String::new());
        parked.selected = key.clone();
        parked.connected = true;
        parked.worker = Some((1, tx));
        parked.sync_scope = Some("scope-a".into());
        parked.server_apps.preferences_loaded = true;
        parked.server_apps.preferences.files.favorites = vec!["/gone".into(), "/stay".into()];
        parked
            .server_apps
            .files_cleanup
            .pending
            .insert(30, (parked.server_apps.preferences.files.clone(), true));
        parked.server_apps.files_open_pending = Some(files_ui::ItemRequest {
            serial: 31,
            path: "/bg".into(),
        });
        parked.dialog = Some(Dialog::OpenDesktopFile(desktop_file_picker::Purpose::Image));
        let mut picker_dir = desktop_file_picker::Directory::default();
        picker_dir.request = Some(32);
        parked.desktop_file_picker = Some(picker_dir);
        state.parked.insert(key.clone(), parked);

        // Cleanup stages parked preferences without touching foreground preferences.
        assert!(matches!(
            state.apply_session_server_app_reply(
                &Target::Parked,
                &key,
                30,
                Ok(Reply::MissingDesktopPaths {
                    paths: vec!["/gone".into()],
                    unchecked: 0,
                }),
                &store,
            ),
            Ok(SessionFollowUp::None)
        ));
        assert_eq!(
            state.parked[&key].server_apps.current().files.favorites,
            vec!["/stay"]
        );
        assert!(state.server_apps.pending.is_none());

        // Parked file-open error notifies only the parked session.
        assert!(matches!(
            state.apply_session_server_app_reply(
                &Target::Parked,
                &key,
                31,
                Err("open failed".into()),
                &store,
            ),
            Ok(SessionFollowUp::Log(_))
        ));
        assert_eq!(state.parked[&key].notice, "open failed");
        assert!(state.notice.is_empty());
        assert_eq!(
            state
                .server_apps
                .files_open_pending
                .as_ref()
                .map(|r| r.serial),
            Some(80)
        );

        // Parked file picker error settles only the parked picker.
        assert!(matches!(
            state.apply_session_server_app_reply(
                &Target::Parked,
                &key,
                32,
                Err("picker failed".into()),
                &store,
            ),
            Ok(SessionFollowUp::None)
        ));
        assert_eq!(
            state.parked[&key]
                .desktop_file_picker
                .as_ref()
                .unwrap()
                .error,
            "picker failed"
        );
        assert!(state.desktop_file_picker.is_none());
    }
}
