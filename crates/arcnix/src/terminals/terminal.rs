use std::collections::{BTreeMap, VecDeque};

use arcnix_core::server_apps::{NewTabPosition, TerminalPalette};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::{close_action, icon_action};
use crate::terminal_worker::{Action as TerminalAction, Event as TerminalEvent};
use crate::*;

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    Idle,
    Starting,
    Running,
    Exited,
    Failed,
}
#[derive(Clone, Serialize)]
pub struct Packet {
    id: u64,
    data: String,
    #[serde(skip)]
    bytes: usize,
}
#[derive(Clone, Default)]
pub struct SessionState {
    pub id: u64,
    pub status: Status,
    pub error: String,
    pub exit_code: Option<i32>,
    packets: VecDeque<Packet>,
    sequence: u64,
    clear: u64,
    paste: String,
    paste_revision: u64,
    selected: bool,
    input_ack: u64,
    copied: bool,
    directory: Option<String>,
    persistent_id: String,
    name: Option<String>,
    command: Option<UiCommand>,
    command_revision: u64,
}
#[derive(Clone, Default)]
pub struct TerminalState {
    pub(crate) groups: window_tabs::Groups,
    // An entry exists while the window's Settings tab is open. Its value tracks selection.
    pub(crate) settings_tabs: BTreeMap<u32, bool>,
    active: SessionState,
    background: Vec<SessionState>,
    next_id: u64,
    pub(crate) menu: Option<terminal_menu::Context>,
    pub(crate) rename_draft: String,
}
impl std::ops::Deref for TerminalState {
    type Target = SessionState;
    fn deref(&self) -> &SessionState {
        &self.active
    }
}
impl std::ops::DerefMut for TerminalState {
    fn deref_mut(&mut self) -> &mut SessionState {
        &mut self.active
    }
}
impl TerminalState {
    pub(crate) fn settings_selected(&self, window: u32) -> bool {
        self.settings_tabs.get(&window) == Some(&true)
    }

    pub(crate) fn show_session_tab(&mut self, window: u32) {
        if let Some(selected) = self.settings_tabs.get_mut(&window) {
            *selected = false;
        }
    }

    fn session_mut(&mut self, id: u64) -> Option<&mut SessionState> {
        if self.active.id == id {
            Some(&mut self.active)
        } else {
            self.background.iter_mut().find(|session| session.id == id)
        }
    }
    fn ids(&self) -> Vec<u64> {
        self.background
            .iter()
            .map(|session| session.id)
            .chain((self.active.id > 0).then_some(self.active.id))
            .collect()
    }
    pub(crate) fn session_count(&self) -> usize {
        self.background.len() + usize::from(self.active.id > 0)
    }
    pub(crate) fn select(&mut self, id: u64) {
        if let Some(index) = self.background.iter().position(|session| session.id == id) {
            std::mem::swap(&mut self.active, &mut self.background[index]);
        }
        self.groups.select(id);
    }

    fn session(&self, id: u64) -> Option<&SessionState> {
        self.background
            .iter()
            .chain([&self.active])
            .find(|session| session.id == id)
    }

    pub(crate) fn window_title(&self, window: u32) -> Option<String> {
        if self.settings_selected(window) {
            return Some(i18n::translate("Settings"));
        }
        let selected = self.groups.selected(window)?;
        self.tabs(window)
            .iter()
            .find(|tab| tab.id == selected)
            .map(tab_label)
    }

    fn tabs(&self, window: u32) -> Vec<Tab> {
        self.groups
            .tabs(window)
            .iter()
            .filter_map(|id| self.session(*id))
            .map(|session| Tab {
                id: session.id,
                directory: session.directory.clone(),
                name: session.name.clone(),
            })
            .collect()
    }
}
#[derive(Clone)]
struct Tab {
    id: u64,
    directory: Option<String>,
    name: Option<String>,
}
fn tab_label(tab: &Tab) -> String {
    tab.name
        .clone()
        .or_else(|| tab.directory.clone())
        .unwrap_or_else(|| i18n::translate(&format!("终端 {}", tab.id)))
}
pub(crate) fn visible(s: &State) -> bool {
    #[cfg(windows)]
    if s.local_wsl_selected() {
        return !s.background
            && s.navigation == navigation::Page::Servers
            && s.wsl.terminal_visible();
    }
    navigation::workspace_visible(s) && s.workspace_page.base() == WorkspacePage::Terminal
}

pub(crate) fn session_status(s: &State, id: u64) -> Option<Status> {
    s.terminal
        .session(id)
        .filter(|session| session.id > 0)
        .map(|session| session.status)
}
#[derive(Clone, Serialize)]
struct UiCommand {
    revision: u64,
    id: u64,
    kind: String,
}
pub(crate) fn directory_supported(directory: &str) -> bool {
    arcnix_core::terminal::validate_directory(directory).is_ok()
}
pub(crate) fn layout(s: &State) -> arcnix_core::server_apps::TerminalLayout {
    let groups = &s.terminal.groups;
    arcnix_core::server_apps::TerminalLayout {
        tabs: groups
            .window_ids()
            .flat_map(|window| groups.tabs(window))
            .filter_map(|id| s.terminal.session(*id))
            .filter(|v| !v.persistent_id.is_empty())
            .map(|v| arcnix_core::server_apps::TerminalTab {
                id: v.persistent_id.clone(),
                name: v.name.clone(),
                directory: v.directory.clone(),
            })
            .collect(),
        active: s.terminal.persistent_id.clone(),
        maximized: s.workbench.window(WorkspacePage::Terminal).maximized,
    }
}
pub(crate) fn restore(s: &mut State, layout: &arcnix_core::server_apps::TerminalLayout) {
    if s.terminal.session_count() > 0 {
        return;
    }
    let mut sessions = layout
        .tabs
        .iter()
        .enumerate()
        .map(|(i, v)| SessionState {
            id: i as u64 + 1,
            persistent_id: v.id.clone(),
            name: v.name.clone(),
            directory: v.directory.clone(),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    if sessions.is_empty() {
        return;
    }
    let index = sessions
        .iter()
        .position(|v| v.persistent_id == layout.active)
        .unwrap_or(0);
    let mut groups = window_tabs::Groups::default();
    for session in &sessions {
        groups.add(session.id);
    }
    let active = sessions.remove(index);
    groups.select(active.id);
    s.terminal = TerminalState {
        active,
        background: sessions,
        next_id: layout.tabs.len() as u64,
        groups,
        ..Default::default()
    };
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Input {
    Ready {
        columns: u32,
        rows: u32,
    },
    Data {
        id: u64,
        data: String,
    },
    Binary {
        id: u64,
        data: String,
    },
    Resize {
        id: u64,
        columns: u32,
        rows: u32,
    },
    Consumed {
        id: u64,
        packet: u64,
    },
    Selection {
        id: u64,
        selected: bool,
    },
    Copy {
        id: u64,
        text: String,
    },
    Paste {
        id: u64,
    },
    Pasted {
        id: u64,
        revision: u64,
    },
    Context {
        id: u64,
        selection: String,
        tab: bool,
        #[serde(default)]
        too_large: bool,
    },
    Shortcut {
        id: u64,
        action: String,
    },
    CommandDone {
        id: u64,
        revision: u64,
    },
}
#[derive(Serialize)]
struct Metadata<'a> {
    dark: bool,
    palette: TerminalPalette,
    font_family: &'static str,
    font_size: u8,
    cursor_style: arcnix_core::server_apps::CursorStyle,
    cursor_blink: bool,
    epoch: u64,
    id: u64,
    status: Status,
    clear: u64,
    paste: &'a str,
    paste_revision: u64,
    input_ack: u64,
    sessions: Vec<u64>,
    command: &'a Option<UiCommand>,
}
impl Ui {
    pub(crate) fn terminal_enter(&self) {
        if self.state.with(|s| {
            navigation::workspace_visible(s)
                && s.workspace_page.base() == WorkspacePage::Terminal
                && !s.terminal.settings_selected(s.terminal.groups.current)
                && s.terminal.status == Status::Idle
                && s.server_apps.discover_pending.is_none()
                && s.server_apps.preferences_pending.is_none()
        }) {
            self.terminal_start(100, 30);
        }
    }
    pub(crate) fn terminal_start(&self, columns: u32, rows: u32) {
        if self.state.with(|s| s.terminal.id == 0) {
            self.state.revise(|s| {
                let saved = server_apps_ui::desired(s).terminal;
                restore(s, &saved);
            });
        }
        if self
            .state
            .with(|s| s.terminal.id > 0 && s.terminal.status == Status::Idle)
        {
            self.state.revise(|s| s.terminal.status = Status::Starting);
            self.terminal_launch(columns, rows);
            return;
        }
        let directory = self.state.with(|s| s.terminal.directory.clone());
        self.terminal_open(columns, rows, directory, false);
    }
    pub(crate) fn terminal_here(&self, directory: String) {
        self.terminal_here_in(directory, false);
    }
    pub(crate) fn terminal_here_in(&self, directory: String, new_window: bool) {
        if !directory_supported(&directory) {
            return;
        }
        self.terminal_open_in(Some(directory), new_window);
    }
    pub(crate) fn terminal_new_window(&self) {
        let directory = self.state.with(|s| s.terminal.directory.clone());
        self.terminal_open_in(directory, true);
    }
    fn terminal_open_in(&self, directory: Option<String>, new_window: bool) {
        if !self.state.with(State::terminal_available) {
            return;
        }
        if self
            .state
            .with(|s| s.terminal.session_count() >= terminal_worker::SESSION_LIMIT)
        {
            self.error(tab_limit_message());
            return;
        }
        self.state.revise(|s| {
            s.file_menu = None;
            s.file_context = None;
            let page = if new_window
                && s.workbench
                    .apps
                    .iter()
                    .any(|page| page.base() == WorkspacePage::Terminal)
            {
                window_tabs::page(
                    arcnix_core::server_apps::DesktopApp::Terminal,
                    s.terminal.groups.new_window(),
                )
            } else {
                window_tabs::current(s, WorkspacePage::Terminal)
            };
            server_desktop::select_app(s, page);
        });
        self.terminal_open(100, 30, directory, true);
    }
    /// Stage one reviewed line in a fresh shell. Only the user submits it.
    pub(crate) fn terminal_with_command(&self, command: String) {
        if command.is_empty()
            || command.chars().any(char::is_control)
            || !self.state.with(State::terminal_available)
        {
            return;
        }
        if self.state.with(|s| s.terminal.id == 0) {
            self.state.revise(|s| {
                let saved = server_apps_ui::desired(s).terminal;
                restore(s, &saved);
            });
        }
        if self
            .state
            .with(|s| s.terminal.session_count() >= terminal_worker::SESSION_LIMIT)
        {
            self.state.revise(|s| s.dialog_error = tab_limit_message());
            return;
        }
        self.close_dialog();
        self.state.revise(|s| {
            let page = window_tabs::current(s, WorkspacePage::Terminal);
            server_desktop::select_app(s, page);
        });
        self.terminal_open(100, 30, None, true);
        self.state.revise(|s| s.terminal.paste = command);
    }

    pub(crate) fn terminal_open(
        &self,
        columns: u32,
        rows: u32,
        directory: Option<String>,
        keep_active: bool,
    ) {
        if !self.state.with(State::terminal_available) {
            return;
        }
        if keep_active
            && self
                .state
                .with(|s| s.terminal.session_count() >= terminal_worker::SESSION_LIMIT)
        {
            self.error(tab_limit_message());
            return;
        }
        let (id, previous) = self.state.revise(|s| {
            let position = server_apps_ui::current(s)
                .app_settings
                .terminal
                .new_tab_position;
            let terminal = &mut s.terminal;
            terminal.menu = None;
            let name = if keep_active {
                None
            } else {
                terminal.name.clone()
            };
            let persistent_id = if !keep_active && !terminal.persistent_id.is_empty() {
                terminal.persistent_id.clone()
            } else {
                new_id()
            };
            let previous = (!keep_active && terminal.id > 0).then_some(terminal.id);
            if keep_active && terminal.id > 0 {
                terminal
                    .background
                    .push(std::mem::take(&mut terminal.active));
            }
            terminal.next_id += 1;
            let id = terminal.next_id;
            let from_settings = terminal.settings_selected(terminal.groups.current);
            terminal.show_session_tab(terminal.groups.current);
            let groups = &mut terminal.groups;
            let window = groups.current;
            // Reconnecting replaces a tab in place. Only new tabs use the insertion preference.
            let before = previous.or_else(|| {
                if from_settings || position != NewTabPosition::AfterCurrent {
                    return None;
                }
                let selected = groups.selected(window)?;
                groups
                    .tabs(window)
                    .windows(2)
                    .find(|pair| pair[0] == selected)
                    .map(|pair| pair[1])
            });
            groups.insert_before(window, id, before);
            if let Some(old) = previous {
                groups.remove(old);
            }
            terminal.active = SessionState {
                id,
                persistent_id,
                status: Status::Starting,
                directory: directory.clone(),
                name,
                ..Default::default()
            };
            (id, previous)
        });
        if let Some(id) = previous {
            self.send(Action::Terminal(TerminalAction::Close { id }));
        }
        let _ = id;
        self.remember_desktop_layout();
        self.terminal_launch(columns, rows);
    }
    fn terminal_launch(&self, columns: u32, rows: u32) {
        let (id, directory, persistent) = self.state.with(|s| {
            (
                s.terminal.id,
                s.terminal.directory.clone(),
                s.server_apps
                    .applications
                    .tmux
                    .then(|| s.terminal.persistent_id.clone()),
            )
        });
        let columns = columns.clamp(2, 500);
        let rows = rows.clamp(1, 300);
        self.send(Action::Terminal(if let Some(session) = persistent {
            TerminalAction::Resume {
                id,
                columns,
                rows,
                session,
                directory,
            }
        } else if let Some(directory) = directory {
            TerminalAction::OpenHere {
                id,
                columns,
                rows,
                directory,
            }
        } else {
            TerminalAction::Open { id, columns, rows }
        }));
    }
    fn terminal_switch(&self, id: u64) {
        self.state.revise(|s| {
            s.terminal.menu = None;
            s.terminal.select(id);
            s.terminal.show_session_tab(s.terminal.groups.current);
        });
        self.remember_desktop_layout();
        self.terminal_enter();
    }
    pub(crate) fn terminal_show_settings(&self, window: u32) {
        self.state.revise(|s| {
            s.terminal.menu = None;
            s.terminal.settings_tabs.insert(window, true);
        });
    }

    pub(crate) fn terminal_close_settings(&self, window: u32) {
        let closed_window = self.state.revise(|s| {
            s.terminal.settings_tabs.remove(&window);
            let empty = s.terminal.groups.tabs(window).is_empty();
            if empty {
                server_desktop::remove_window(
                    s,
                    window_tabs::page(arcnix_core::server_apps::DesktopApp::Terminal, window),
                );
            }
            empty
        });
        if closed_window {
            self.desktop_enter();
        } else {
            self.terminal_enter();
        }
    }
    pub(crate) fn terminal_close_selected(&self, window: u32) {
        if self.state.with(|s| s.terminal.settings_selected(window)) {
            self.terminal_close_settings(window);
        } else if let Some(id) = self.state.with(|s| s.terminal.groups.selected(window)) {
            self.terminal_close_tab(id);
        }
    }
    pub(crate) fn terminal_remove_tab(&self, id: u64) {
        self.state.revise(|s| {
            s.terminal.menu = None;
            let terminal = &mut s.terminal;
            terminal.groups.remove(id);
            if terminal.id == id {
                terminal.active = terminal.background.pop().unwrap_or_default();
                if let Some(selected) = terminal.groups.selected(terminal.groups.current) {
                    terminal.select(selected);
                }
            } else {
                terminal.background.retain(|session| session.id != id);
            }
        });
        self.send(Action::Terminal(TerminalAction::Close { id }));
    }
    pub(crate) fn terminal_close_tab(&self, id: u64) {
        let closing_window = self.state.revise(|s| {
            let groups = &s.terminal.groups;
            if let Some(window) = groups.owner(id)
                && groups.tabs(window) == [id]
                && let Some(selected) = s.terminal.settings_tabs.get_mut(&window)
            {
                *selected = true;
                return None;
            }
            s.workbench.apps.iter().copied().find(|page| {
                page.base() == WorkspacePage::Terminal
                    && groups.tabs(page.tab_window().unwrap()) == [id]
            })
        });
        self.terminal_remove_tab(id);
        let page_changed = closing_window.is_some_and(|page| {
            self.state.revise(|s| {
                let previous = s.workspace_page;
                server_desktop::remove_window(s, page);
                previous != s.workspace_page
            })
        });
        self.remember_desktop_layout();
        if page_changed {
            self.desktop_enter();
        } else if self.state.with(|s| s.terminal.session_count() > 0) {
            self.terminal_enter();
        }
    }
    pub(crate) fn terminal_close_all(&self) {
        self.remember_desktop_layout();
        for id in self.state.with(|s| s.terminal.ids()) {
            self.send(Action::Terminal(TerminalAction::Close { id }));
        }
        self.state.revise(|s| s.terminal = Default::default());
    }
    pub(crate) fn terminal_new_tab(&self, source: u64) {
        let directory = self.state.with(|s| {
            if s.terminal.id == source {
                s.terminal.directory.clone()
            } else {
                s.terminal
                    .background
                    .iter()
                    .find(|session| session.id == source)
                    .and_then(|session| session.directory.clone())
            }
        });
        self.terminal_open(100, 30, directory, true);
    }
    fn terminal_cycle(&self, delta: isize) {
        let window = self.state.with(|s| s.terminal.groups.current);
        let target = self.state.with(|s| {
            let tabs = s.terminal.groups.tabs(window);
            let index = if s.terminal.settings_selected(window) {
                tabs.len()
            } else {
                tabs.iter().position(|&id| id == s.terminal.id)?
            };
            let count = tabs.len() + usize::from(s.terminal.settings_tabs.contains_key(&window));
            let next = (index as isize + delta).rem_euclid(count as isize) as usize;
            Some(tabs.get(next).copied())
        });
        if let Some(Some(id)) = target {
            self.terminal_switch(id);
        } else if target == Some(None) {
            self.terminal_show_settings(window);
        }
    }
    pub(crate) fn terminal_ui_command(&self, id: u64, kind: &str) {
        self.state.revise(|s| {
            if s.terminal.id == id && id > 0 {
                s.terminal.command_revision += 1;
                s.terminal.command = Some(UiCommand {
                    revision: s.terminal.command_revision,
                    id,
                    kind: kind.to_owned(),
                });
            }
        });
    }
    fn terminal_paste(&self, id: u64) {
        if !self
            .state
            .with(|s| s.terminal.id == id && s.terminal.status == Status::Running)
        {
            return;
        }
        match clipboard::read(256 * 1024) {
            Ok(text) => self.state.revise(|s| {
                s.terminal.paste_revision += 1;
                s.terminal.paste = text;
            }),
            Err(error) => self.error(format!("Cannot paste into terminal: {error:#}")),
        }
    }
    fn terminal_clear(&self, id: u64) {
        self.state.revise(|s| {
            if let Some(session) = s.terminal.session_mut(id) {
                session.clear += 1;
            }
        });
    }
    fn terminal_begin_name(&self, id: u64) {
        let draft = self.state.with(|s| {
            s.terminal
                .tabs(s.terminal.groups.current)
                .iter()
                .find(|tab| tab.id == id)
                .map(tab_label)
        });
        if let Some(draft) = draft {
            self.state.revise(|s| s.terminal.rename_draft = draft);
            self.open_dialog(Dialog::TerminalRename { id });
        }
    }
    pub(crate) fn terminal_save_name(&self, id: u64) {
        if !self.state.with(|s| {
            s.dialog == Some(Dialog::TerminalRename { id }) && session_status(s, id).is_some()
        }) {
            return;
        }
        let name = self
            .state
            .with(|s| s.terminal.rename_draft.trim().to_owned());
        if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
            self.state.revise(|s| {
                s.dialog_error = "Enter a tab name (1–80 characters, no control characters)".into()
            });
            return;
        }
        self.state.revise(|s| {
            if let Some(session) = s.terminal.session_mut(id) {
                session.name = Some(name);
            }
        });
        self.close_dialog();
        self.remember_desktop_layout();
    }
    pub(crate) fn terminal_dismiss_menu(&self) {
        self.state.revise(|s| s.terminal.menu = None);
    }
    pub(crate) fn terminal_menu_action(&self, identity: &str, action: &str) {
        let context = self.state.revise(|s| {
            let menu = s.terminal.menu.as_ref()?;
            if menu.identity != identity
                || menu.epoch != s.epoch
                || !navigation::workspace_visible(s)
                || s.workspace_page.base() != WorkspacePage::Terminal
                || s.dialog.is_some()
            {
                return None;
            }
            if menu.id != 0 && session_status(s, menu.id).is_none() {
                return None;
            }
            s.terminal.menu.take()
        });
        let Some(context) = context else {
            return;
        };
        match action {
            "copy" if !context.selection.is_empty() || context.too_large => {
                if context.too_large || context.selection.len() > 65_536 {
                    self.error("Terminal selection is too large to copy (64 KiB maximum)");
                } else if let Err(error) = clipboard::copy(&context.selection) {
                    self.error(format!("Cannot copy terminal selection: {error:#}"));
                } else {
                    self.state.revise(|s| {
                        if let Some(session) = s.terminal.session_mut(context.id) {
                            session.copied = true;
                        }
                    });
                }
            }
            "paste" => self.terminal_paste(context.id),
            "select_all" => self.terminal_ui_command(context.id, "select_all"),
            "clear" => self.terminal_clear(context.id),
            "new_tab" => self.terminal_new_tab(context.id),
            "rename" => self.terminal_begin_name(context.id),
            "close" if context.id > 0 => self.terminal_close_tab(context.id),
            _ => {}
        }
    }
}
pub(crate) fn disconnected(ui: &Ui) {
    ui.state.revise(|s| {
        s.terminal = TerminalState::default();
        if matches!(s.dialog, Some(Dialog::TerminalRename { .. })) {
            s.dialog = None;
        }
    });
    ui.send(Action::Terminal(TerminalAction::Detach));
}
pub(crate) fn update(ui: &Ui, event: TerminalEvent) {
    ui.state.revise(|s| {
        let id = match &event {
            TerminalEvent::Started { id }
            | TerminalEvent::Output { id, .. }
            | TerminalEvent::Exited { id, .. }
            | TerminalEvent::Failed { id, .. } => *id,
        };
        let Some(session) = s.terminal.session_mut(id) else {
            s.code.terminals.receive(id, event);
            return;
        };
        match event {
            TerminalEvent::Started { .. } if session.status == Status::Starting => {
                session.status = Status::Running;
                if !session.paste.is_empty() {
                    session.paste_revision += 1;
                }
            }
            TerminalEvent::Output { bytes, .. } => {
                session.sequence += 1;
                session.packets.push_back(Packet {
                    id: session.sequence,
                    data: STANDARD.encode(&bytes),
                    bytes: bytes.len(),
                });
            }
            TerminalEvent::Exited { code, .. } => {
                session.status = Status::Exited;
                session.exit_code = code;
            }
            TerminalEvent::Failed { message, .. } => {
                session.status = Status::Failed;
                session.error = message;
            }
            _ => {}
        }
    });
}

fn consume(ui: &Ui, id: u64, packet: u64) {
    let bytes = ui.state.revise(|s| {
        let Some(session) = s.terminal.session_mut(id) else {
            return 0;
        };
        let mut bytes = 0;
        while session.packets.front().is_some_and(|p| p.id <= packet) {
            bytes += session.packets.pop_front().unwrap().bytes;
        }
        bytes
    });
    if bytes != 0 {
        ui.send(Action::Terminal(TerminalAction::Consumed { id, bytes }));
    }
}

fn handle_input(ui: &Ui, json: String) {
    if json.len() > 400_000 || !ui.state.with(State::terminal_available) {
        return;
    }
    let Ok(envelope) = serde_json::from_str::<serde_json::Value>(&json) else {
        return;
    };
    let token = envelope["token"].as_u64().unwrap_or(0);
    if !ui.state.with(|s| {
        envelope["epoch"].as_u64() == Some(s.epoch)
            && envelope["session"].as_u64() == Some(s.terminal.id)
            && token > s.terminal.input_ack
    }) {
        return;
    }
    let Ok(event) = serde_json::from_value::<Input>(envelope) else {
        return;
    };
    let (current, running) = ui
        .state
        .with(|s| (s.terminal.id, s.terminal.status == Status::Running));
    // A control action may switch or close the active tab. Acknowledge the
    // originating session before that change so it cannot replay on return.
    ui.state.revise(|s| {
        if let Some(session) = s.terminal.session_mut(current) {
            session.input_ack = token;
        }
    });
    match event {
        Input::Context {
            id,
            selection,
            tab,
            too_large,
        } => ui.state.revise(|s| {
            if visible(s) && s.dialog.is_none() && (id == 0 || session_status(s, id).is_some()) {
                s.terminal.menu = Some(terminal_menu::Context {
                    epoch: s.epoch,
                    id,
                    selection,
                    tab,
                    too_large,
                    identity: new_id(),
                });
            }
        }),
        Input::Shortcut { id, action }
            if id == current && ui.state.with(|s| visible(s) && s.dialog.is_none()) =>
        {
            match action.as_str() {
                "new_tab" => {
                    let selected = ui
                        .state
                        .with(|s| s.terminal.groups.selected(s.terminal.groups.current));
                    ui.terminal_new_tab(selected.unwrap_or_default());
                }
                "close_tab" => {
                    ui.terminal_close_selected(ui.state.with(|s| s.terminal.groups.current))
                }
                "next_tab" => ui.terminal_cycle(1),
                "previous_tab" => ui.terminal_cycle(-1),
                "select_all" => ui.terminal_ui_command(id, "select_all"),
                "clear" => ui.terminal_clear(id),
                _ => {}
            }
        }
        Input::CommandDone { id, revision } if id == current => ui.state.revise(|s| {
            if s.terminal
                .command
                .as_ref()
                .is_some_and(|command| command.revision == revision)
            {
                s.terminal.command = None;
            }
        }),
        Input::Ready { columns, rows } => {
            if ui.state.with(|s| s.terminal.status == Status::Idle) {
                ui.terminal_start(columns, rows);
            } else if running {
                ui.send(Action::Terminal(TerminalAction::Resize {
                    id: current,
                    columns: columns.clamp(2, 500),
                    rows: rows.clamp(1, 300),
                }));
            }
        }
        Input::Data { id, data } if id == current && running && data.len() <= 16_384 => {
            ui.send(Action::Terminal(TerminalAction::Input {
                id,
                bytes: data.into_bytes(),
            }));
        }
        Input::Binary { id, data } if id == current && running && data.len() <= 16_384 => {
            if let Ok(bytes) = STANDARD.decode(data) {
                ui.send(Action::Terminal(TerminalAction::Input { id, bytes }));
            }
        }
        Input::Resize { id, columns, rows } if id == current && running => {
            ui.send(Action::Terminal(TerminalAction::Resize {
                id,
                columns: columns.clamp(2, 500),
                rows: rows.clamp(1, 300),
            }));
        }
        Input::Consumed { id, packet } if id == current => {
            consume(ui, id, packet);
        }
        Input::Selection { id, selected } if id == current => ui.state.revise(|s| {
            s.terminal.selected = selected;
            s.terminal.copied = false;
        }),
        Input::Copy { id, text } if id == current && text.len() <= 65_536 => {
            match clipboard::copy(&text) {
                Ok(()) => ui.state.revise(|s| s.terminal.copied = true),
                Err(error) => ui.error(format!("Cannot copy terminal selection: {error:#}")),
            }
        }
        Input::Copy { id, .. } if id == current => {
            ui.error("Terminal selection is too large to copy (64 KiB maximum)")
        }
        Input::Paste { id } if id == current && running => ui.terminal_paste(id),
        Input::Pasted { id, revision } if id == current => ui.state.revise(|s| {
            if s.terminal.paste_revision == revision {
                s.terminal.paste.clear();
            }
        }),
        _ => {}
    }
}
pub(crate) fn tab_limit_message() -> String {
    i18n::translate("Terminal tab limit reached ({limit}). Close a tab to open another.")
        .replace("{limit}", &terminal_worker::SESSION_LIMIT.to_string())
}

fn tabs(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    let new_tab = ui.clone();
    let settings = ui.clone();
    row()
        .class(state.map(|s| {
            if s.terminal_available() {
                "terminal-tabs"
            } else {
                "hidden"
            }
            .to_owned()
        }))
        .fill((
            row()
                .class("terminal-tab-list window-tab-strip")
                .fill(
                    each(state.map(move |s| s.terminal.tabs(window)))
                        .key(|tab| tab.id)
                        .children(move |item| {
                            let tab = item.value;
                            let select = ui.clone();
                            let close = ui.clone();
                            row().class("terminal-tab-item window-tab-item").fill((
                                text()
                                    .class("terminal-tab-id window-tab-id")
                                    .content(tab.map(|tab| tab.id.to_string())),
                                sapid::button()
                                    .pressed(state.map(move |s| {
                                        !s.terminal.settings_selected(window)
                                            && s.terminal.groups.selected(window)
                                                == Some(tab.get().id)
                                    }))
                                    .class(state.map(move |s| {
                                        if !s.terminal.settings_selected(window)
                                            && s.terminal.groups.selected(window)
                                                == Some(tab.get().id)
                                        {
                                            "terminal-tab window-tab-select active"
                                        } else {
                                            "terminal-tab window-tab-select"
                                        }
                                        .to_owned()
                                    }))
                                    .name(tab.map(tab_label))
                                    .label(tab.map(tab_label))
                                    .on_press(move || select.terminal_switch(tab.get().id)),
                                close_action("关闭终端标签")
                                    .class("icon-button terminal-tab-close")
                                    .on_press(move || close.terminal_close_tab(tab.get().id)),
                            ))
                        }),
                )
                .fill(when(
                    state.map(move |s| s.terminal.settings_tabs.contains_key(&window)),
                    move || {
                        let open = settings.clone();
                        let close = settings.clone();
                        row()
                            .class("terminal-tab-item window-tab-item terminal-settings-tab")
                            .fill((
                                sapid::button()
                                    .class(state.map(move |s| {
                                        if s.terminal.settings_selected(window) {
                                            "terminal-tab window-tab-select active"
                                        } else {
                                            "terminal-tab window-tab-select"
                                        }
                                        .to_owned()
                                    }))
                                    .pressed(
                                        state.map(move |s| s.terminal.settings_selected(window)),
                                    )
                                    .label(i18n::bind("Settings"))
                                    .on_press(move || open.terminal_show_settings(window)),
                                close_action("Close settings tab")
                                    .class("icon-button terminal-tab-close")
                                    .on_press(move || close.terminal_close_settings(window)),
                            ))
                    },
                )),
            server_desktop::tab_overflow(),
            icon_action("新建终端标签", Icon::Plus)
                .class("icon-button terminal-new-tab")
                .enabled(state.map(State::terminal_available))
                .on_press(move || {
                    let id = new_tab
                        .state
                        .with(|s| s.terminal.groups.selected(window).unwrap_or_default());
                    new_tab.terminal_new_tab(id);
                }),
        ))
}
pub(crate) fn header(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    let status = move |s: &State| {
        s.terminal
            .groups
            .selected(window)
            .and_then(|id| session_status(s, id))
            .unwrap_or(Status::Idle)
    };
    let reconnect = ui.clone();
    row().class("terminal-controls").fill((
        tabs(ui, window),
        text()
            .class(state.map(move |s| {
                if status(s) == Status::Running {
                    "terminal-status running"
                } else {
                    "terminal-status"
                }
                .to_owned()
            }))
            .content(i18n::bind(state.map(move |s| {
                match status(s) {
                    #[cfg(windows)]
                    Status::Running if s.local_wsl_selected() => "WSL",
                    Status::Running => "交互式 SSH",
                    Status::Starting => "正在启动终端…",
                    Status::Exited => "终端已关闭",
                    Status::Failed => "终端连接失败",
                    Status::Idle => "尚未启动",
                }
                .to_owned()
            }))),
        when(
            state.map(move |s| status(s) != Status::Running),
            move || {
                let reconnect = reconnect.clone();
                icon_action("Reconnect terminal", Icon::Refresh)
                    .class("icon-button terminal-restart")
                    .enabled(
                        state.map(move |s| s.terminal_available() && status(s) != Status::Starting),
                    )
                    .on_press(move || reconnect.terminal_start(100, 30))
            },
        ),
        sapid::button()
            .class("icon-button terminal-overflow")
            .name(i18n::bind("Terminal actions"))
            .fill(icons::glyph(Icon::More)),
    ))
}
fn packets(state: Cage<State>, window: u32) -> impl Widget {
    col().class("terminal-packets").fill(
        each(state.map(move |s| {
            s.terminal
                .groups
                .selected(window)
                .and_then(|id| s.terminal.session(id))
                .map(|session| session.packets.iter().cloned().collect::<Vec<_>>())
                .unwrap_or_default()
        }))
        .key(|p| p.id)
        .children(|item| {
            text().class("terminal-packet").content(
                item.value
                    .map(|packet| serde_json::to_string(packet).unwrap_or_default()),
            )
        }),
    )
}

pub(crate) fn window_page(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    let settings = ui.clone();
    let live = ui.clone();
    fragment((
        when(
            state.map(move |s| s.terminal.groups.current == window),
            move || page(live.clone(), window),
        )
        .otherwise(move || {
            let ui = ui.clone();
            col().class("terminal-module terminal-parked").fill((
                text()
                    .class("hidden terminal-parked-key")
                    .content(state.map(move |s| {
                        format!(
                            "{}:{}",
                            s.epoch,
                            s.terminal.groups.selected(window).unwrap_or_default()
                        )
                    })),
                packets(state, window),
                input()
                    .class("terminal-output-ack hidden")
                    .on(value_changed, move |event| {
                        if let Event::ValueChanged { value, .. } = event
                            && value.len() <= 128
                            && let Ok((epoch, id, packet)) =
                                serde_json::from_str::<(u64, u64, u64)>(&value)
                            && state.with(|s| {
                                s.epoch == epoch && s.terminal.groups.selected(window) == Some(id)
                            })
                        {
                            consume(&ui, id, packet);
                        }
                    }),
                view().class("terminal-parked-surface"),
            ))
        }),
        when(
            state.map(move |s| s.terminal.settings_selected(window)),
            move || app_settings::terminal_page(&settings),
        ),
    ))
}
fn page(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    let bridge = ui.clone();
    let menu_ui = ui.clone();
    col()
        .class(state.map(|s| {
            if s.local_wsl_selected()
                || server_desktop::visible(s)
                    && s.workbench
                        .window_visible(window_tabs::current(s, WorkspacePage::Terminal))
            {
                "terminal-module"
            } else {
                "terminal-module hidden"
            }
            .to_owned()
        }))
        .fill((
            terminal_menu::menu(menu_ui),
            text()
                .class(state.map(|s| {
                    if s.terminal.error.is_empty() {
                        "hidden"
                    } else {
                        "terminal-error"
                    }
                    .to_owned()
                }))
                .content(state.map(|s| s.terminal.error.clone())),
            input()
                .class("terminal-input-bridge")
                .value("")
                .on(value_changed, move |event| {
                    if let Event::ValueChanged { value, .. } = event {
                        handle_input(&bridge, value);
                    }
                }),
            text().class("terminal-state").content(state.map(|s| {
                let prefs = &server_apps_ui::current(s).app_settings;
                serde_json::to_string(&Metadata {
                    dark: prefs.terminal.theme.is_dark(s.system_dark),
                    palette: prefs.terminal.palette,
                    font_family: prefs.terminal.font_family.css(),
                    font_size: prefs.terminal.font_size,
                    cursor_style: prefs.terminal.cursor_style,
                    cursor_blink: prefs.terminal.cursor_blink,
                    epoch: s.epoch,
                    id: s.terminal.id,
                    status: s.terminal.status,
                    clear: s.terminal.clear,
                    paste: &s.terminal.paste,
                    paste_revision: s.terminal.paste_revision,
                    input_ack: s.terminal.input_ack,
                    sessions: s.terminal.ids(),
                    command: &s.terminal.command,
                })
                .unwrap_or_default()
            })),
            packets(state, window),
            view()
                .class("terminal-surface")
                .name(i18n::bind(state.map(|_state| {
                    #[cfg(windows)]
                    if _state.local_wsl_selected() {
                        return "WSL 终端".to_owned();
                    }
                    "交互式 SSH 终端".to_owned()
                }))),
        ))
}
