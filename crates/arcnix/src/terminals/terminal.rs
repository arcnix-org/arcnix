use std::collections::VecDeque;

use arcnix_core::automation::copilot::attachments::Source;
use arcnix_core::connection::local_shells::WindowsProfile;
use arcnix_core::desktop::server_apps::{NewTabPosition, TerminalPalette};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

pub(crate) mod native;
use super::glitty::Grid;
use super::terminal_colors;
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
    grid: Option<Grid>,
    packets: VecDeque<Packet>,
    sequence: u64,
    clear: u64,
    paste: String,
    paste_revision: u64,
    /// Press Enter after the paste: a quick command run from the panel.
    submit: bool,
    range: native::Range,
    preedit: String,
    selected: bool,
    input_ack: u64,
    input_port: Option<terminal_worker::InputPort>,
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
    native_focus: Option<(glory::render::NodeId, u32)>,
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
    /// Lets the running sessions answer programs that ask for the colours their viewport shows.
    fn show_in(&self, colors: terminal_colors::Colors) {
        let sessions = self.background.iter().chain([&self.active]);
        for port in sessions.filter_map(|session| session.input_port.as_ref()) {
            port.show_in(colors);
        }
    }
    fn ids(&self) -> Vec<u64> {
        self.background
            .iter()
            .map(|session| session.id)
            .chain((self.active.id > 0).then_some(self.active.id))
            .collect()
    }
    /// Adds a background tab with `id`, for tests outside this module.
    #[cfg(test)]
    pub(crate) fn add_tab_for_test(&mut self, id: u64, unshown_output: bool) {
        let mut packets = VecDeque::new();
        if unshown_output {
            packets.push_back(Packet {
                id: 1,
                data: STANDARD.encode("waiting"),
                bytes: 7,
            });
        }
        self.background.push(SessionState {
            id,
            packets,
            ..SessionState::default()
        });
    }

    /// Whether everything tab `id` printed has reached its viewport: none of its output waits here.
    pub(crate) fn tab_output_shown(&self, id: u64) -> bool {
        self.session(id)
            .is_some_and(|session| session.packets.is_empty())
    }

    pub(crate) fn transcript(&self, id: u64, lines: usize) -> Option<serde_json::Value> {
        self.session(id)?
            .grid
            .as_ref()
            .map(|g| g.transcript(id, lines))
    }

    /// The ids of this server's terminal tabs, for the copilot to address one.
    pub(crate) fn tab_ids(&self) -> Vec<u64> {
        self.ids()
    }
    /// The folder the shown tab is in, as far as its shell reported it.
    pub(crate) fn current_directory(&self) -> Option<String> {
        self.active.directory.clone()
    }
    /// What waits to be typed into the shown tab, its folder, and whether Enter would follow.
    #[cfg(test)]
    pub(crate) fn staged(&self) -> (&str, Option<&str>, bool) {
        let tab = &self.active;
        (&tab.paste, tab.directory.as_deref(), tab.submit)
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
    navigation::workspace_visible(s)
        && (s.workspace_page.base() == WorkspacePage::Terminal
            || (s.workspace_page.base() == WorkspacePage::Editor && docked(s)))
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
    arcnix_core::connection::terminal::validate_directory(directory).is_ok()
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
    Some(arcnix_core::automation::remote_tasks::quote(path))
}
pub(crate) fn layout(s: &SessionMut<'_>) -> arcnix_core::desktop::server_apps::TerminalLayout {
    let groups = &s.terminal.groups;
    arcnix_core::desktop::server_apps::TerminalLayout {
        tabs: groups
            .window_ids()
            .flat_map(|window| groups.tabs(window))
            .filter_map(|id| s.terminal.session(*id))
            .filter(|v| !v.persistent_id.is_empty())
            .map(|v| arcnix_core::desktop::server_apps::TerminalTab {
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
pub(crate) fn restore(
    terminal: &mut TerminalState,
    layout: &arcnix_core::desktop::server_apps::TerminalLayout,
) {
    if terminal.session_count() > 0 {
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
    *terminal = TerminalState {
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
    Submit {
        id: u64,
    },
    AcceptSuggestion {
        id: u64,
        revision: u64,
        suffix: String,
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
    Scroll {
        id: u64,
        delta: i32,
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
    cursor_style: arcnix_core::desktop::server_apps::CursorStyle,
    cursor_blink: bool,
    suggestions: bool,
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
impl TerminalState {
    fn begin_tab(
        &mut self,
        position: NewTabPosition,
        directory: Option<String>,
        shell: Option<String>,
        keep_active: bool,
    ) -> Option<u64> {
        self.menu = None;
        let name = if keep_active { None } else { self.name.clone() };
        let persistent_id = if !keep_active && !self.persistent_id.is_empty() {
            self.persistent_id.clone()
        } else {
            new_id()
        };
        let previous = (!keep_active && self.id > 0).then_some(self.id);
        if keep_active && self.id > 0 {
            self.background.push(std::mem::take(&mut self.active));
        }
        self.next_id += 1;
        let id = self.next_id;
        let groups = &mut self.groups;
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
        self.active = SessionState {
            id,
            persistent_id,
            status: Status::Starting,
            directory,
            shell,
            name,
            ..Default::default()
        };

        previous
    }

    fn launch(&mut self, tmux: bool, columns: u32, rows: u32) -> Action {
        let id = self.id;
        let directory = self.directory.clone();
        let shell = self.shell.clone();
        let columns = columns.clamp(2, 500);
        let rows = rows.clamp(1, 300);
        self.grid = Some(Grid::new(columns, rows));
        let grid = self.grid.clone();
        Action::Terminal(if tmux {
            TerminalAction::Resume {
                grid,
                id,
                columns,
                rows,
                session: self.persistent_id.clone(),
                directory,
            }
        } else if let Some(directory) = directory {
            TerminalAction::OpenHere {
                grid,
                id,
                columns,
                rows,
                directory,
                shell,
            }
        } else {
            TerminalAction::Open {
                grid,
                id,
                columns,
                rows,
                shell,
            }
        })
    }
}

impl SessionMut<'_> {
    pub(crate) fn open_parked_shell(
        &mut self,
        serial: u64,
        shell: String,
    ) -> std::result::Result<bool, String> {
        if !*self.local_terminal_supported {
            return Ok(false);
        }
        if self.terminal.id == 0 {
            restore(self.terminal, &self.server_apps.current().terminal);
        }
        if self.terminal.session_count() >= terminal_worker::SESSION_LIMIT {
            return Err(self.notify(tab_limit_message()));
        }
        let page = window_tabs::page(
            arcnix_core::desktop::server_apps::DesktopApp::Terminal,
            self.terminal.groups.current,
        );
        server_desktop::select_session_app(self, page);
        let position = self
            .server_apps
            .current()
            .app_settings
            .terminal
            .new_tab_position;
        self.terminal.begin_tab(position, None, Some(shell), true);
        let action = self
            .terminal
            .launch(self.server_apps.applications.tmux, 100, 30);
        if let Err(message) = self.submit_existing(serial, action) {
            self.terminal.status = Status::Failed;
            self.terminal.error = message.into();
            return Err(self.notify(message.into()));
        }
        Ok(true)
    }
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
                restore(&mut s.terminal, &saved);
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
        if !directory_supported(&directory) {
            return;
        }
        let shell = self
            .state
            .with(|s| new_tab_shell(s, Some(&s.terminal.active)));
        self.terminal_open_in(Some(directory), false, shell);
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
                restore(&mut s.terminal, &saved);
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
                    arcnix_core::desktop::server_apps::DesktopApp::Terminal,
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
        self.terminal_with_command_in(command, None);
    }
    /// The same, in `directory` instead of the home folder.
    pub(crate) fn terminal_with_command_in(&self, command: String, directory: Option<String>) {
        if command.is_empty()
            || directory
                .as_deref()
                .is_some_and(|directory| !directory_supported(directory))
            || command.chars().any(char::is_control)
            || !self.state.with(State::terminal_available)
        {
            return;
        }
        if self.state.with(|s| s.terminal.id == 0) {
            self.state.revise(|s| {
                let saved = server_apps_ui::desired(s).terminal;
                restore(&mut s.terminal, &saved);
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
        self.terminal_open(100, 30, directory, None, true);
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
        let previous = self.state.revise(|s| {
            let position = server_apps_ui::current(s)
                .app_settings
                .terminal
                .new_tab_position;
            let shell = shell.filter(|id| {
                s.local_desktop == Some(local_desktop::Target::Native)
                    || (windows_terminal(s) && WindowsProfile::from_id(id).is_some())
            });
            s.terminal
                .begin_tab(position, directory, shell, keep_active)
        });
        if let Some(id) = previous {
            self.send(Action::Terminal(TerminalAction::Close { id }));
        }
        self.remember_desktop_layout();
        self.terminal_launch(columns, rows);
    }
    fn terminal_launch(&self, columns: u32, rows: u32) {
        let action = self.state.revise(|s| {
            let tmux = s.server_apps.applications.tmux;
            s.terminal.launch(tmux, columns, rows)
        });
        self.send(action);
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
            if terminal.session_count() == 0 {
                s.desktop_editor.panel = false;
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
                if s.native_tick.is_some() && kind == "select_all" {
                    s.terminal.active.select_frame(native::Range::all());
                    return;
                }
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
            let page = window_tabs::page(
                arcnix_core::desktop::server_apps::DesktopApp::Terminal,
                window,
            );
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
    pub(crate) fn stage_terminal_paste(&self, text: String) {
        self.stage_terminal_input(text, false);
    }
    /// Type `text` into the active terminal, and press Enter when `submit`.
    pub(crate) fn stage_terminal_input(&self, text: String, submit: bool) {
        if !self.state.revise(|s| stage_input(s, text, submit)) {
            self.error("Terminal input buffer is full");
        }
    }
    fn terminal_paste(&self, id: u64) {
        if !self
            .state
            .with(|s| s.terminal.id == id && s.terminal.status == Status::Running)
        {
            return;
        }
        match clipboard::read(256 * 1024) {
            Ok(text) => self.stage_terminal_paste(text),
            Err(error) => self.error(format!("Cannot paste into terminal: {error:#}")),
        }
    }
    fn terminal_clear(&self, id: u64) {
        self.state.revise(|s| {
            if let Some(session) = s.terminal.session_mut(id) {
                session.clear += 1;
                if let Some(grid) = &session.grid {
                    grid.clear();
                    session.queue_frame();
                }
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
                || !visible(s)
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
            shell if shell.starts_with(terminal_menu::SHELL_ACTION) => {
                let id = &shell[terminal_menu::SHELL_ACTION.len()..];
                if self
                    .state
                    .with(|s| s.local_shells.iter().any(|shell| shell.id == id))
                {
                    // Like New terminal tab, start in the source tab's folder.
                    let directory = self.state.with(|s| {
                        s.terminal
                            .session(context.id)
                            .and_then(|session| session.directory.clone())
                    });
                    self.terminal_open_in(directory, false, Some(id.to_owned()));
                }
            }
            "explain" if !context.too_large && !context.selection.trim().is_empty() => {
                self.explain_terminal_text(context.selection, false)
            }
            "ask_copilot" => self.ask_copilot(
                Source::TerminalSelection,
                Source::TerminalSelection.name(),
                if context.too_large {
                    Err(TOO_LARGE.into())
                } else {
                    Ok(context.selection)
                },
            ),
            "rename" => self.terminal_begin_name(context.id),
            "close" if context.id > 0 => self.terminal_close_tab(context.id),
            _ => {}
        }
    }
}
/// Why a selection too large to read is not attached.
const TOO_LARGE: &str = "The selection is too large to read (64 KiB maximum).";

pub(crate) fn disconnected(s: &mut SessionMut<'_>) {
    terminal_commands::reset(&mut s.terminal.commands);
    *s.terminal = TerminalState::default();
    if matches!(s.dialog, Some(Dialog::TerminalRename { .. })) {
        *s.dialog = None;
    }
}
impl SessionState {
    // Keep just one unacknowledged frame. Changes accumulate in Glitty
    // until the WebView has applied all rows from the previous frame.
    fn queue_frame(&mut self) {
        if self.packets.is_empty()
            && let Some(data) = self.grid.as_ref().and_then(Grid::take)
        {
            if self.range != native::Range::default() {
                self.select_frame(native::Range::default());
            }
            self.sequence += 1;
            self.packets.push_back(Packet {
                id: self.sequence,
                data,
                bytes: 0,
            });
        }
    }
}

/// Apply packets in place. Only a shell fallback can require a notification
/// or a follow-up write of the saved desktop layout.
pub(crate) fn update(s: &mut SessionMut<'_>, event: TerminalEvent) -> Option<(String, bool)> {
    let id = match &event {
        TerminalEvent::Started { id, .. }
        | TerminalEvent::GridChanged { id }
        | TerminalEvent::Output { id, .. }
        | TerminalEvent::Exited { id, .. }
        | TerminalEvent::Failed { id, .. }
        | TerminalEvent::Notice { id, .. } => *id,
    };
    let session = s.terminal.session_mut(id)?;
    match event {
        TerminalEvent::Started { input, .. } if session.status == Status::Starting => {
            session.input_port = Some(input);
            session.status = Status::Running;
            if !session.paste.is_empty() {
                session.paste_revision += 1;
            }
        }
        TerminalEvent::GridChanged { .. } => session.queue_frame(),
        TerminalEvent::Output { bytes, .. } => {
            session.sequence += 1;
            session.packets.push_back(Packet {
                id: session.sequence,
                data: STANDARD.encode(&bytes),
                bytes: bytes.len(),
            });
        }
        TerminalEvent::Exited { code, .. } => {
            session.input_port = None;
            session.status = Status::Exited;
            session.exit_code = code;
        }
        TerminalEvent::Failed { message, .. } => {
            session.input_port = None;
            session.status = Status::Failed;
            session.error = message;
        }
        TerminalEvent::Notice {
            message, forget, ..
        } => {
            // Shown in the notice bar, not as terminal text: the shell's
            // first screen (ConPTY clears it on Windows) would erase it.
            let notice = format!(
                "{} {}",
                i18n::translate(&message),
                i18n::translate("Started the default shell instead.")
            );
            // A shell whose file is gone is forgotten, so new tabs and the
            // next restore start the default shell without this notice.
            if forget {
                session.shell = None;
            }
            session.fell_back = true;
            return Some((s.notify(notice), forget));
        }
        _ => {}
    }
    None
}

#[cfg(all(windows, feature = "native-desktop"))]
pub(crate) fn advance_native_frames(ui: &Ui) {
    native::flush_paste(ui);
    let frames = ui.state.with(|s| {
        s.terminal
            .background
            .iter()
            .chain([&s.terminal.active])
            .filter_map(|session| {
                let packet = session.packets.front()?;
                // Only Glitty snapshots mounted in a visible tab can advance here.
                if packet.bytes != 0 || session.grid.is_none() {
                    return None;
                }
                let window = s.terminal.groups.owner(session.id)?;
                let page = window_tabs::page(
                    arcnix_core::desktop::server_apps::DesktopApp::Terminal,
                    window,
                );
                (s.terminal.groups.selected(window) == Some(session.id)
                    && ((server_desktop::visible(s) && s.workbench.window_visible(page))
                        || (visible(s) && s.terminal.groups.current == window)))
                    .then_some((session.id, packet.id))
            })
            .collect::<Vec<_>>()
    });
    for (id, packet) in frames {
        consume(ui, id, packet);
    }
}

fn stage_input(s: &mut State, text: String, submit: bool) -> bool {
    // Native key and IME events write directly to the PTY queue. Waiting for
    // redraw here lets the next Enter overtake a paste or another paste replace it.
    #[cfg(all(windows, feature = "native-desktop"))]
    if s.native_tick.is_some() && native::ready_for_paste(s) {
        let session = &mut s.terminal.active;
        if !session.paste.is_empty() {
            let pending = std::mem::take(&mut session.paste);
            let run = std::mem::take(&mut session.submit);
            if !native::write_paste(session, &pending, run) {
                return false;
            }
        }
        return native::write_paste(session, &text, submit);
    }
    s.terminal.paste_revision += 1;
    s.terminal.paste = text;
    s.terminal.submit = submit;
    true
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
        session.queue_frame();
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
    let consumed = envelope["consumed"].as_u64();
    let Ok(event) = serde_json::from_value::<Input>(envelope) else {
        return;
    };
    let (current, running) = ui
        .state
        .with(|s| (s.terminal.id, s.terminal.status == Status::Running));
    if running {
        // Retries can carry the latest rendered output acknowledgement. Let
        // the PTY drain output even while this input is waiting for space.
        if let Some(packet) = consumed
            && ui
                .state
                .with(|s| s.terminal.packets.front().is_some_and(|p| p.id <= packet))
        {
            consume(ui, current, packet);
        }
        let accepted = ui.state.with(|s| {
            let write = |bytes: &[u8]| {
                s.terminal
                    .input_port
                    .as_ref()
                    .is_some_and(|port| port.write(bytes))
            };
            match &event {
                Input::Submit { id } if *id == current => {
                    match (&s.terminal.grid, &s.terminal.input_port) {
                        (Some(grid), Some(port)) => grid.submit(port),
                        _ => write(b"\r"),
                    }
                }
                Input::AcceptSuggestion {
                    id,
                    revision,
                    suffix,
                } if *id == current
                    && !s.terminal.selected
                    && s.dialog.is_none()
                    && visible(s)
                    && server_apps_ui::current(s).app_settings.terminal.suggestions =>
                {
                    match (&s.terminal.grid, &s.terminal.input_port) {
                        (Some(grid), Some(port)) => grid.accept(port, *revision, suffix),
                        _ => true,
                    }
                }
                Input::Data { id, data } if *id == current && data.len() <= 16_384 => {
                    write(data.as_bytes())
                }
                Input::Binary { id, data } if *id == current && data.len() <= 16_384 => {
                    STANDARD.decode(data).map_or(true, |bytes| write(&bytes))
                }
                _ => true,
            }
        });
        if !accepted {
            // The bridge retries the same token until its entire packet fits.
            return;
        }
    }
    // A control action may switch or close the active tab. Acknowledge the
    // originating session before that change so it cannot replay on return.
    ui.state.revise(|s| {
        if let Some(session) = s.terminal.session_mut(current) {
            session.input_ack = token;
        }
    });
    dispatch_input(ui, event, current, running);
}

fn dispatch_input(ui: &Ui, event: Input, current: u64, running: bool) {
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
                "new_tab" => ui.terminal_new_tab(id),
                "close_tab" if id > 0 => ui.terminal_close_tab(id),
                "next_tab" => ui.terminal_cycle(1),
                "previous_tab" => ui.terminal_cycle(-1),
                "select_all" => ui.terminal_ui_command(id, "select_all"),
                "clear" => ui.terminal_clear(id),
                "assistant" => ui.toggle_terminal_assistant(),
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
        Input::Resize { id, columns, rows } if id == current && running => {
            ui.send(Action::Terminal(TerminalAction::Resize {
                id,
                columns: columns.clamp(2, 500),
                rows: rows.clamp(1, 300),
            }));
        }
        Input::Scroll { id, delta } if id == current => ui.state.revise(|s| {
            if let Some(grid) = &s.terminal.grid {
                grid.scroll(delta);
                s.terminal.active.queue_frame();
            }
        }),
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
                s.terminal.submit = false;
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
            row().class("terminal-tab-list window-tab-strip").fill(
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
                                    s.terminal.groups.selected(window) == Some(tab.get().id)
                                }))
                                .class(state.map(move |s| {
                                    if s.terminal.groups.selected(window) == Some(tab.get().id) {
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
            ),
            server_desktop::tab_overflow(),
            icon_action("新建终端标签", Icon::Plus)
                .class("icon-button terminal-new-tab")
                .enabled(state.map(State::terminal_available))
                .on_press(move || {
                    let id = new_tab.state.with(|s| s.terminal.id);
                    new_tab.terminal_new_tab(id);
                }),
        ))
}
/// The active tab and the shell it runs: a suggestion is typed only into
/// the tab and shell it was written for, even across a reconnect.
pub(crate) fn tab_key(s: &State) -> String {
    format!(
        "{}\n{}",
        s.terminal.persistent_id,
        tab_shell(s).unwrap_or_default()
    )
}

/// The explicit shell of the active tab, if it has one.
pub(crate) fn tab_shell(s: &State) -> Option<&str> {
    s.terminal
        .shell
        .as_deref()
        .filter(|_| !s.terminal.fell_back)
}

/// The shell a local tab runs, by its display name.
fn shell_label(s: &State, window: u32) -> String {
    s.terminal
        .groups
        .selected(window)
        .and_then(|id| s.terminal.session(id))
        .filter(|session| !session.fell_back)
        .and_then(|session| session.shell.as_deref())
        .and_then(|id| {
            if windows_terminal(s) {
                return WindowsProfile::from_id(id).map(|profile| profile.name().to_owned());
            }
            if s.local_desktop != Some(local_desktop::Target::Native) {
                return None;
            }
            s.local_shells
                .iter()
                .find(|shell| shell.id == id)
                .map(|shell| shell.name.clone())
                // A path the list hides as a duplicate of another entry.
                .or_else(|| {
                    std::path::Path::new(id)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .filter(|_| id.starts_with('/'))
                        .map(str::to_owned)
                })
        })
        .unwrap_or_else(|| {
            if s.local_desktop.is_some() {
                "本机终端"
            } else {
                "交互式 SSH"
            }
            .to_owned()
        })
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
    let assistant = ui.clone();
    let ui_commands = ui.clone();
    let octoscode = ui.clone();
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
                    Status::Running => return shell_label(s, window),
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
        icon_action("AI assistant", Icon::Assistant)
            .class(state.map(|s| {
                if s.terminal.assistant.open {
                    "icon-button terminal-assistant-toggle active"
                } else {
                    "icon-button terminal-assistant-toggle"
                }
                .to_owned()
            }))
            .on_press(move || assistant.toggle_terminal_assistant()),
        {
            let commands = ui_commands.clone();
            icon_action("Commands", Icon::List)
                .class(state.map(|s| {
                    if s.terminal.commands.open {
                        "icon-button terminal-commands-toggle active"
                    } else {
                        "icon-button terminal-commands-toggle"
                    }
                    .to_owned()
                }))
                .on_press(move || commands.toggle_terminal_commands())
        },
        when(state.map(octoscode_ui::offered), move || {
            let octoscode = octoscode.clone();
            icon_action("Octoscode", Icon::Code)
                .class("icon-button terminal-octoscode")
                .on_press(move || octoscode.open_octoscode())
        }),
        sapid::button()
            .class("icon-button terminal-overflow")
            .name(i18n::bind("Terminal actions"))
            .fill(icons::glyph(Icon::More)),
    ))
}
// Move the existing Glitty surface between hosts. Only one bridge may write to
// a session, including during tab switches and desktop window transitions.
fn docked(s: &State) -> bool {
    s.desktop_editor.panel
        && (s.workspace_page.base() == WorkspacePage::Editor
            || (server_desktop::visible(s)
                && s.workbench
                    .window_visible(window_tabs::current(s, WorkspacePage::Editor))
                && !s
                    .workbench
                    .window_visible(window_tabs::current(s, WorkspacePage::Terminal))))
        && s.terminal_available()
        && s.terminal.id != 0
}

pub(crate) fn editor_panel(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    let groups = state.map(move |s| {
        (docked(s) && s.desktop_editor.groups.current == window)
            .then_some(s.terminal.groups.current)
            .into_iter()
            .collect::<Vec<_>>()
    });
    col()
        .class("editor-terminal-host")
        .fill(each(groups).key(|id| *id).children(move |item| {
            let group = item.value.get();
            col().class("editor-terminal").fill((
                row().class("terminal-controls").fill((
                    text()
                        .class("editor-panel-title")
                        .content(i18n::bind("Terminal")),
                    tabs(ui.clone(), group),
                    close_action("Hide panel")
                        .class("icon-button editor-panel-hide")
                        .on_press(move || state.revise(|s| s.desktop_editor.panel = false)),
                )),
                page(ui.clone(), group),
            ))
        }))
}

pub(crate) fn open_editor_shell(ui: &Ui, path: String) {
    if !directory_supported(&path) || !ui.state.with(State::terminal_available) {
        return;
    }
    let shell = ui.state.with(|s| new_tab_shell(s, None));
    ui.terminal_open(100, 15, Some(path), shell, true);
    ui.state.revise(|s| s.desktop_editor.panel = true);
    ui.terminal_ui_command(ui.state.with(|s| s.terminal.id), "focus");
}

/// What `terminal.js` gets of the shown terminal. The sessions' threads get the colours in it with
/// it, so both answer programs with the same ones.
fn page_state(s: &State) -> String {
    let prefs = &server_apps_ui::current(s).app_settings;
    let dark = prefs.terminal.theme.is_dark(s.system_dark);
    let palette = prefs.terminal.palette;
    s.terminal
        .show_in(terminal_colors::Colors::of(palette, dark));
    for session in s.terminal.background.iter().chain([&s.terminal.active]) {
        if let Some(grid) = &session.grid {
            grid.suggestions(prefs.terminal.suggestions);
        }
    }
    serde_json::to_string(&Metadata {
        dark,
        palette,
        font_family: prefs.terminal.font_family.css(),
        font_size: prefs.terminal.font_size,
        cursor_style: prefs.terminal.cursor_style,
        cursor_blink: prefs.terminal.cursor_blink,
        suggestions: prefs.terminal.suggestions,
        epoch: s.epoch,
        id: s.terminal.id,
        status: s.terminal.status,
        clear: s.terminal.clear,
        paste: &s.terminal.paste,
        paste_revision: s.terminal.paste_revision,
        submit: s.terminal.submit,
        input_ack: s.terminal.input_ack,
        sessions: s.terminal.ids(),
        command: &s.terminal.command,
    })
    .unwrap_or_default()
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
    let live = ui.clone();
    when(state.map(State::terminal_preview), move || preview(state)).otherwise(move || {
        let live = live.clone();
        let ui = ui.clone();
        when(
            state.map(move |s| s.terminal.groups.current == window && !docked(s)),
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
        })
    })
}

fn preview(state: Cage<State>) -> impl Widget {
    col()
        .class(state.map(|s| {
            let prefs = &server_apps_ui::current(s).app_settings.terminal;
            let scheme = if prefs.theme.is_dark(s.system_dark) {
                "theme-dark"
            } else {
                "theme-light"
            };
            let palette = if prefs.palette == TerminalPalette::Solarized {
                " terminal-preview-solarized"
            } else {
                ""
            };
            format!("terminal-module terminal-preview {scheme}{palette}")
        }))
        .style(state.map(|s| {
            let prefs = &server_apps_ui::current(s).app_settings.terminal;
            use glory::style::{Family, Style};
            let families = prefs.font_family.css().split(',').filter_map(|family| {
                let family = family.trim().trim_matches('"');
                match family {
                    "ui-monospace" | "monospace" => None,
                    named => Some(Family::Named(named.to_owned())),
                }
            });
            Style::new()
                .font_family(families.chain([Family::Mono]))
                .font_size(f64::from(prefs.font_size))
        }))
        .fill((
            text().class("terminal-preview-message").content(i18n::bind(
                "Read-only terminal preview. Open the read-write desktop to run commands.",
            )),
            text().content(if cfg!(windows) {
                r"PS C:\Demo>"
            } else {
                "demo@localhost:~$"
            }),
        ))
}

fn page(ui: Ui, window: u32) -> impl Widget {
    let state = ui.state;
    let bridge = ui.clone();
    let menu_ui = ui.clone();
    let assistant = ui.clone();
    let panel_ui = ui.clone();
    col()
        .class(state.map(|s| {
            if s.local_wsl_selected()
                || docked(s)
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
            text()
                .class("terminal-state")
                .content(state.map(page_state)),
            packets(state, window),
            row().class("terminal-body").fill((
                view()
                    .class("terminal-surface")
                    .fill(when(state.with(|s| s.native_tick.is_some()), move || {
                        native::surface(ui.clone(), window)
                    }))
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
            when(state.map(|s| s.terminal.assistant.open), move || {
                terminal_assistant::bar_widget(assistant.clone())
            }),
        ))
}

#[cfg(test)]
mod reply_tests {
    use super::*;

    /// Every tab answers with the colours the page was last given, also after a theme change.
    #[test]
    fn programs_get_the_colors_the_page_shows() {
        use arcnix_core::desktop::server_apps::TerminalPalette;
        use terminal_colors::Colors;

        let mut s = State::new(Default::default(), "/".into(), String::new());
        let port = terminal_worker::InputPort::for_test();
        s.terminal.active.id = 1;
        s.terminal.active.input_port = Some(port.clone());
        let behind = terminal_worker::InputPort::for_test();
        s.terminal.background.push(SessionState {
            id: 2,
            input_port: Some(behind.clone()),
            ..Default::default()
        });
        assert_eq!(port.shown_in(), None);
        let mut seen = Vec::new();
        for dark in [true, false] {
            s.system_dark = dark;
            let page: serde_json::Value = serde_json::from_str(&page_state(&s)).unwrap();
            let palette: TerminalPalette = serde_json::from_value(page["palette"].clone()).unwrap();
            let colors = Colors::of(palette, page["dark"].as_bool().unwrap());
            assert_eq!(port.shown_in(), Some(colors));
            assert_eq!(behind.shown_in(), Some(colors));
            seen.push(colors);
        }
        assert_ne!(seen[0], seen[1]);
    }

    #[test]
    fn terminal_packets_and_fallback_notices_belong_to_the_worker_session() {
        let key = Some("A".to_owned());
        let mut state = State::new(AppConfig::default(), String::new(), "foreground".into());
        state.selected = Some("B".into());
        state.worker = Some((2, worker::request_channel().0));
        state.terminal.id = 7;
        state.terminal.status = Status::Running;
        let mut parked = ServerSession::new(String::new());
        parked.selected = key.clone();
        parked.worker = Some((1, worker::request_channel().0));
        parked.epoch = 1;
        parked.secret = "private-shell".into();
        parked.terminal.id = 7;
        parked.terminal.status = Status::Running;
        parked.terminal.shell = Some("missing".into());
        state.parked.insert(key.clone(), parked);
        let mut replay = |epoch, event| {
            let response = worker::Response {
                epoch,
                serial: 3,
                update: Update::Terminal(event),
            };
            let (target, _) = state.route_reply(&key, 1, &response);
            let Update::Terminal(event) = response.update else {
                unreachable!()
            };
            update(&mut state.reply_session(&target, &key)?, event)
        };
        replay(
            0,
            TerminalEvent::Output {
                id: 7,
                bytes: vec![0],
            },
        );
        replay(
            1,
            TerminalEvent::Output {
                id: 7,
                bytes: b"bytes".to_vec(),
            },
        );
        let (log, forget) = replay(
            1,
            TerminalEvent::Notice {
                id: 7,
                message: "missing private-shell".into(),
                forget: true,
            },
        )
        .unwrap();
        assert!(forget && !log.contains("private-shell"));
        replay(
            1,
            TerminalEvent::Exited {
                id: 7,
                code: Some(1),
            },
        );
        let parked = &state.parked[&key];
        assert_eq!(parked.terminal.packets.len(), 1);
        assert_eq!(parked.terminal.packets[0].data, STANDARD.encode(b"bytes"));
        assert_eq!(parked.terminal.exit_code, Some(1));
        assert!(parked.terminal.shell.is_none() && parked.terminal.fell_back);
        assert!(parked.notice.contains("private-shell"));
        assert_eq!(state.notice, "foreground");
        assert_eq!(state.selected.as_deref(), Some("B"));
        assert!(state.terminal.packets.is_empty());
        assert!(state.terminal.status == Status::Running);
    }
}
