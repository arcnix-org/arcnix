use std::collections::VecDeque;

use arcnix_core::local_shells::WindowsProfile;
use arcnix_core::server_apps::{NewTabPosition, TerminalPalette};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::{close_action, icon_action};
use crate::terminal_worker::{Action as TerminalAction, Event as TerminalEvent};
use crate::*;

pub(crate) fn windows_profiles(s: &State) -> Option<Vec<WindowsProfile>> {
    #[cfg(windows)]
    if s.local_desktop == Some(local_desktop::Target::Native) {
        return Some(
            s.local_shells
                .iter()
                .filter_map(|shell| WindowsProfile::from_id(&shell.id))
                .collect(),
        );
    }
    s.server_apps.applications.windows_profiles.clone()
}

pub(crate) fn windows_terminal(s: &State) -> bool {
    (cfg!(windows) && s.local_desktop == Some(local_desktop::Target::Native))
        || s.server_apps.applications.windows_profiles.is_some()
}

fn new_tab_shell(s: &State, source: Option<&SessionState>) -> Option<String> {
    if windows_terminal(s) {
        return server_apps_ui::current(s)
            .app_settings
            .terminal
            .default_profile
            .map(|profile| profile.id().to_owned());
    }
    source.and_then(|session| session.shell.clone())
}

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
    /// Press Enter after the paste: a quick command run from the panel.
    submit: bool,
    selected: bool,
    input_ack: u64,
    copied: bool,
    directory: Option<String>,
    /// The explicit shell this tab runs; `None` uses the target's default shell.
    shell: Option<String>,
    /// The saved shell couldn't start, so the default shell runs instead.
    fell_back: bool,
    persistent_id: String,
    name: Option<String>,
    command: Option<UiCommand>,
    command_revision: u64,
}
#[derive(Clone, Default)]
pub struct TerminalState {
    pub(crate) groups: window_tabs::Groups,
    active: SessionState,
    background: Vec<SessionState>,
    next_id: u64,
    pub(crate) menu: Option<terminal_menu::Context>,
    pub(crate) commands: terminal_commands::Panel,
    pub(crate) rename_draft: String,
    pub(crate) assistant: terminal_assistant::Bar,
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
fn quote_dropped_path(_s: &State, path: &str) -> Option<String> {
    if !directory_supported(path) {
        return None;
    }
    #[cfg(windows)]
    if _s.local_desktop == Some(local_desktop::Target::Native) {
        let physical = local_desktop::windows_host::physical(path).ok()?;
        // PowerShell also treats typographic single quotes as string delimiters.
        let mut quoted = String::from("'");
        for ch in physical.to_str()?.chars() {
            if matches!(ch, '\'' | '\u{2018}'..='\u{201b}') {
                quoted.push('\'');
            }
            quoted.push(ch);
        }
        quoted.push('\'');
        return Some(quoted);
    }
    Some(arcnix_core::remote_tasks::quote(path))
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
                shell: v.shell.clone(),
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
            shell: v.shell.clone(),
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
    submit: bool,
    input_ack: u64,
    sessions: Vec<u64>,
    command: &'a Option<UiCommand>,
}
impl Ui {
    pub(crate) fn terminal_enter(&self) {
        if self.state.with(|s| {
            s.terminal_available()
                && navigation::workspace_visible(s)
                && s.workspace_page.base() == WorkspacePage::Terminal
                && s.terminal.status == Status::Idle
                // A shell chosen from Local terminal opens its own tab.
                && s.pending_local_shell.is_none()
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
        let (directory, shell) = self.state.with(|s| {
            let shell = if s.terminal.id == 0 {
                new_tab_shell(s, None)
            } else {
                s.terminal.shell.clone()
            };
            (s.terminal.directory.clone(), shell)
        });
        self.terminal_open(columns, rows, directory, shell, false);
    }
    pub(crate) fn terminal_here(&self, directory: String) {
        self.terminal_here_in(directory, false);
    }
    pub(crate) fn terminal_here_in(&self, directory: String, new_window: bool) {
        if !directory_supported(&directory) {
            return;
        }
        let shell = self
            .state
            .with(|s| new_tab_shell(s, Some(&s.terminal.active)));
        self.terminal_open_in(Some(directory), new_window, shell);
    }
    pub(crate) fn terminal_new_window(&self) {
        let (directory, shell) = self.state.with(|s| {
            (
                s.terminal.directory.clone(),
                new_tab_shell(s, Some(&s.terminal.active)),
            )
        });
        self.terminal_open_in(directory, true, shell);
    }
    /// Open a tab running an installed local shell, after any saved tabs.
    pub(crate) fn terminal_open_shell(&self, shell: String) {
        if self.state.with(|s| s.terminal.id == 0) {
            self.state.revise(|s| {
                let saved = server_apps_ui::desired(s).terminal;
                restore(s, &saved);
            });
        }
        self.terminal_open_in(None, false, Some(shell));
    }
    fn terminal_open_in(&self, directory: Option<String>, new_window: bool, shell: Option<String>) {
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
        self.terminal_open(100, 30, directory, shell, true);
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
        // The command is written for the default shell, whatever the current tab runs.
        self.terminal_open(100, 30, None, None, true);
        self.state.revise(|s| s.terminal.paste = command);
    }

    pub(crate) fn terminal_open(
        &self,
        columns: u32,
        rows: u32,
        directory: Option<String>,
        shell: Option<String>,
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
            let shell = shell.filter(|id| {
                s.local_desktop == Some(local_desktop::Target::Native)
                    || (windows_terminal(s) && WindowsProfile::from_id(id).is_some())
            });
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
            let groups = &mut terminal.groups;
            let window = groups.current;
            // Reconnecting replaces a tab in place. Only new tabs use the insertion preference.
            let before = previous.or_else(|| {
                if position != NewTabPosition::AfterCurrent {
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
                shell,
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
        let (id, directory, shell, persistent) = self.state.with(|s| {
            (
                s.terminal.id,
                s.terminal.directory.clone(),
                s.terminal.shell.clone(),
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
                shell,
            }
        } else {
            TerminalAction::Open {
                id,
                columns,
                rows,
                shell,
            }
        }));
    }
    fn terminal_switch(&self, id: u64) {
        self.state.revise(|s| {
            s.terminal.menu = None;
            s.terminal.select(id);
        });
        self.remember_desktop_layout();
        self.terminal_enter();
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
        let closing_window = self.state.with(|s| {
            let groups = &s.terminal.groups;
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
        let (directory, shell) = self.state.with(|s| {
            let session = s.terminal.session(source).filter(|session| session.id > 0);
            (
                session.and_then(|session| session.directory.clone()),
                new_tab_shell(s, session),
            )
        });
        self.terminal_open(100, 30, directory, shell, true);
    }
    fn terminal_cycle(&self, delta: isize) {
        let target = self.state.with(|s| {
            let tabs = s.terminal.tabs(s.terminal.groups.current);
            let index = tabs.iter().position(|tab| tab.id == s.terminal.id)?;
            Some(tabs[(index as isize + delta).rem_euclid(tabs.len() as isize) as usize].id)
        });
        if let Some(id) = target {
            self.terminal_switch(id);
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
    pub(crate) fn terminal_drop_paths(&self, id: u64, paths: &[String]) {
        let target = self.state.with(|s| {
            let window = s.terminal.groups.owner(id)?;
            let page = window_tabs::page(arcnix_core::server_apps::DesktopApp::Terminal, window);
            if paths.is_empty()
                || s.terminal.groups.selected(window) != Some(id)
                || session_status(s, id) != Some(Status::Running)
                || !s.workbench.window_visible(page)
            {
                return None;
            }
            let words: Option<Vec<_>> = paths
                .iter()
                .map(|path| quote_dropped_path(s, path))
                .collect();
            Some((page, words?.join(" ")))
        });
        if let Some((page, text)) = target {
            self.focus_desktop_app(page);
            self.stage_terminal_paste(text);
            self.terminal_ui_command(id, "focus");
        }
    }
            row().class("terminal-body").fill((
                view()
                    .class("terminal-surface")
                    .name(i18n::bind(state.map(|_state| {
                        #[cfg(windows)]
                        if _state.local_wsl_selected() {
                            return "WSL 终端".to_owned();
                        }
                        "交互式 SSH 终端".to_owned()
                    }))),
                when(state.map(|s| s.terminal.commands.open), move || {
                    terminal_commands::panel_widget(panel_ui.clone())
                }),
            )),
