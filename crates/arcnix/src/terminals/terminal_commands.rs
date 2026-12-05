//! The Commands panel beside the terminal: saved commands and shell history,
//! inserted into or run in the active terminal.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arcnix_core::operations::Snippet;
use arcnix_core::scripts::Template;

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::{icon_action, text_action};
use crate::server_apps_worker::{Action as AppAction, Reply};
use crate::terminal::Status;
use crate::*;

/// Rows shown at once; search narrows a longer list.
const SHOWN: usize = 200;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Tab {
    #[default]
    Quick,
    History,
}

#[derive(Clone, Default)]
pub(crate) struct Panel {
    pub(crate) open: bool,
    tab: Tab,
    filter: String,
    /// Newest first; `None` until read.
    history: Option<Arc<[String]>>,
    reading: Option<u64>,
    error: String,
    cancel: Arc<AtomicBool>,
    /// The rows shown and how many matched, kept here so terminal output
    /// doesn't rebuild them: see `refresh`.
    rows: Arc<[Item]>,
    matched: usize,
}

/// One row of either list.
#[derive(Clone, PartialEq)]
pub(crate) struct Item {
    key: String,
    /// A saved command's name; empty for history.
    name: String,
    /// What is typed into the terminal, or `None` when a saved command needs
    /// parameter values first.
    command: Option<String>,
    /// The text shown for the command.
    preview: String,
    administrator: bool,
    /// Spans lines: typing it could run the first lines, so it can only be run.
    multiline: bool,
}

fn panel(s: &State) -> &Panel {
    &s.terminal.commands
}

fn panel_mut(s: &mut State) -> &mut Panel {
    &mut s.terminal.commands
}

/// Whether text can be typed into the active terminal now.
fn writable(s: &State) -> bool {
    s.terminal_available() && s.terminal.status == Status::Running
}

/// The command a saved command types, with its parameters' default values.
/// Saved commands are scripts for `sh -c`, so anything but a plain one-liner
/// runs in its own `sh` (with sudo when it needs administrator rights): an
/// `exit` or `set -e` in it can't close or change the interactive shell.
fn insertable(snippet: &Snippet) -> Option<String> {
    let template = Template::custom(snippet.clone());
    let values = if snippet.parameters.is_empty() && template.parameters().ok()?.is_empty() {
        BTreeMap::new()
    } else {
        arcnix_core::script_parameters::defaults(snippet).ok()?
    };
    let command = template.render(&values).ok()?.command;
    let command = command.trim();
    if !snippet.administrator && plain(command) {
        return Some(command.to_owned());
    }
    let wrapped = format!("sh -c {}", arcnix_core::remote_tasks::quote(command));
    Some(if snippet.administrator {
        format!("sudo {wrapped}")
    } else {
        wrapped
    })
}

/// One line without words that change or leave the shell running it.
fn plain(command: &str) -> bool {
    const SHELL_STATE: &[&str] = &["exit", "exec", "set", "return", "shift", "trap", "logout"];
    !command.contains('\n')
        && !command
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|word| SHELL_STATE.contains(&word))
}

/// Text that can't be typed: control characters other than newlines and
/// tabs could end a bracketed paste early or act as keys.
fn typeable(command: &str) -> bool {
    !command
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
}

fn preview(command: &str) -> String {
    let line: String = command.trim().replace('\n', " ⏎ ");
    if line.chars().count() > 300 {
        line.chars().take(299).chain(['…']).collect()
    } else {
        line
    }
}

fn matches(filter: &str, texts: &[&str]) -> bool {
    let filter = filter.trim().to_lowercase();
    filter.is_empty()
        || texts
            .iter()
            .any(|text| text.to_lowercase().contains(&filter))
}

/// Rebuild the shown rows after the tab, search, history or saved commands
/// change.
pub(crate) fn refresh(s: &mut State) {
    let (rows, matched) = items(s);
    let view = panel_mut(s);
    view.rows = rows.into();
    view.matched = matched;
}

/// The rows of the current tab that match the search, and how many matched.
fn items(s: &State) -> (Vec<Item>, usize) {
    let view = panel(s);
    let all: Vec<Item> = match view.tab {
        Tab::Quick => s
            .config
            .snippets
            .iter()
            .filter(|snippet| {
                matches(
                    &view.filter,
                    &[&snippet.name, &snippet.description, &snippet.command],
                )
            })
            .map(|snippet| Item {
                key: snippet.id.clone(),
                name: snippet.name.clone(),
                command: insertable(snippet).filter(|command| typeable(command)),
                preview: preview(&snippet.command),
                administrator: snippet.administrator,
                multiline: false,
            })
            .collect(),
        Tab::History => view
            .history
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|command| matches(&view.filter, &[command]))
            .map(|command| Item {
                key: command.clone(),
                name: String::new(),
                command: Some(command.clone()).filter(|command| typeable(command)),
                preview: preview(command),
                administrator: false,
                multiline: command.trim().contains('\n'),
            })
            .collect(),
    };
    let count = all.len();
    (all.into_iter().take(SHOWN).collect(), count)
}

impl Ui {
    pub(crate) fn toggle_terminal_commands(&self) {
        let open = self.state.revise(|s| {
            let view = panel_mut(s);
            view.open = !view.open;
            let open = view.open;
            refresh(s);
            open
        });
        if open {
            self.read_history_if_needed();
        }
    }

    fn select_commands_tab(&self, tab: Tab) {
        self.state.revise(|s| {
            panel_mut(s).tab = tab;
            refresh(s);
        });
        self.read_history_if_needed();
    }

    fn read_history_if_needed(&self) {
        if self.state.with(|s| {
            let view = panel(s);
            view.open && view.tab == Tab::History && view.history.is_none() && view.error.is_empty()
        }) {
            self.read_shell_history();
        }
    }

    fn read_shell_history(&self) {
        if !self
            .state
            .with(|s| s.terminal_available() && panel(s).reading.is_none())
        {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let serial = self.send(Action::ServerApps(AppAction::ShellHistory(cancel.clone())));
        self.state.revise(|s| {
            let view = panel_mut(s);
            view.reading = Some(serial);
            view.error.clear();
            view.cancel = cancel;
        });
    }

    /// Type `command` into the active terminal; `run` presses Enter too.
    fn type_command(&self, command: &str, run: bool) {
        let command = command.trim_end_matches(['\n', '\r']);
        if !self.state.with(writable) || !typeable(command) {
            return;
        }
        let id = self.state.with(|s| s.terminal.id);
        self.stage_terminal_input(command.to_owned(), run);
        self.terminal_ui_command(id, "focus");
    }

    fn save_history_command(&self, command: &str) {
        let command = command.replace('\r', "");
        // Scripts reads {{name}} as a parameter.
        if command.contains("{{") {
            self.error(i18n::translate(
                "This command contains double braces, which Scripts reads as a parameter, so it can't be saved as a quick command.",
            ));
            return;
        }
        let first = command.lines().next().unwrap_or_default().trim();
        let name: String = first.chars().take(60).collect();
        self.edit_snippet(Some(Snippet {
            parameters: vec![],
            id: new_id(),
            name,
            description: String::new(),
            command,
            administrator: false,
        }));
    }
}

/// A reply for the panel, or the reply back when it isn't one.
pub(crate) fn event(
    ui: &Ui,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> Option<std::result::Result<Reply, String>> {
    if !ui.state.with(|s| panel(s).reading == Some(serial)) {
        return Some(result);
    }
    ui.state.revise(|s| {
        let view = panel_mut(s);
        view.reading = None;
        match result {
            Ok(Reply::ShellHistory(commands)) => view.history = Some(commands.into()),
            Ok(_) => view.error = "Invalid shell history response".into(),
            Err(error) => view.error = error,
        }
        refresh(s);
    });
    None
}

/// The connection changed: forget its history and stop reading it.
pub(crate) fn reset(s: &mut State) {
    let view = panel_mut(s);
    view.cancel.store(true, Ordering::Release);
    view.history = None;
    view.reading = None;
    view.error.clear();
}

fn tab_button(ui: Ui, label: &'static str, tab: Tab) -> impl Widget {
    let state = ui.state;
    sapid::button()
        .label(i18n::bind(label))
        .class(state.map(move |s| {
            if panel(s).tab == tab {
                "terminal-commands-tab selected"
            } else {
                "terminal-commands-tab"
            }
            .to_owned()
        }))
        .on_press(move || ui.select_commands_tab(tab))
}

fn row_widget(ui: Ui, item: Cage<Item>) -> impl Widget {
    let state = ui.state;
    let insert = ui.clone();
    let run = ui.clone();
    let save = ui.clone();
    let history = state.map(|s| panel(s).tab == Tab::History);
    row().class("terminal-command").fill((
        sapid::button()
            .class("terminal-command-insert")
            .label("")
            .name(i18n::bind(item.map(|item| {
                if item.name.is_empty() {
                    item.preview.clone()
                } else {
                    item.name.clone()
                }
            })))
            .enabled(state.map(move |s| {
                let item = item.get();
                writable(s) && item.command.is_some() && !item.multiline
            }))
            .fill(
                col().class("terminal-command-text").fill((
                    when(item.map(|item| !item.name.is_empty()), move || {
                        row().class("terminal-command-title").fill((
                            text()
                                .class("terminal-command-name")
                                .content(item.map(|item| item.name.clone())),
                            when(item.map(|item| item.administrator), || {
                                text()
                                    .class("terminal-command-badge")
                                    .content(i18n::bind("Administrator"))
                            }),
                        ))
                    }),
                    text()
                        .class("terminal-command-line")
                        .content(item.map(|item| item.preview.clone())),
                    when(item.map(|item| item.command.is_none()), || {
                        text().class("subtle").content(i18n::bind(
                            "Set its parameter values in Scripts to use it here.",
                        ))
                    }),
                    when(item.map(|item| item.multiline), || {
                        text()
                            .class("subtle")
                            .content(i18n::bind("Spans several lines, so it can only be run."))
                    }),
                )),
            )
            .on_press(move || {
                if let Some(command) = item.get().command {
                    insert.type_command(&command, false);
                }
            }),
        icon_action("Run in terminal", Icon::Play)
            .class("icon-button terminal-command-run")
            .enabled(state.map(move |s| writable(s) && item.get().command.is_some()))
            .on_press(move || {
                if let Some(command) = item.get().command {
                    run.type_command(&command, true);
                }
            }),
        when(history, move || {
            let save = save.clone();
            icon_action("Save as quick command", Icon::Star)
                .class("icon-button terminal-command-save")
                .on_press(move || {
                    if let Some(command) = item.get().command {
                        save.save_history_command(&command);
                    }
                })
        }),
    ))
}

pub(crate) fn panel_widget(ui: Ui) -> impl Widget {
    let state = ui.state;
    let reread = ui.clone();
    let list = ui.clone();
    col()
        .class("terminal-commands")
        .name(i18n::bind("Commands"))
        .fill((
            row().class("terminal-commands-tabs").fill((
                tab_button(ui.clone(), "Quick commands", Tab::Quick),
                tab_button(ui.clone(), "History", Tab::History),
                when(state.map(|s| panel(s).tab == Tab::History), move || {
                    let reread = reread.clone();
                    text_action("Refresh history", Icon::Refresh)
                        .class("icon-button terminal-commands-refresh")
                        .enabled(state.map(|s| {
                            s.terminal_available() && panel(s).reading.is_none()
                        }))
                        .on_press(move || reread.read_shell_history())
                }),
            )),
            input()
                .class("terminal-commands-filter")
                .name(i18n::bind("Search commands"))
                .value(state.map(|s| panel(s).filter.clone()))
                .on(value_changed, move |event| {
                    if let Event::ValueChanged { value, .. } = event {
                        state.revise(|s| {
                            panel_mut(s).filter = value;
                            refresh(s);
                        });
                    }
                }),
            text()
                .class("terminal-commands-status subtle")
                .content(i18n::bind(state.map(|s| {
                    let view = panel(s);
                    match view.tab {
                        Tab::History if view.reading.is_some() => "Reading shell history…".into(),
                        Tab::History if !view.error.is_empty() => view.error.clone(),
                        Tab::History if view.history.as_ref().is_some_and(|h| h.is_empty()) => {
                            "No shell history was found for this account.".into()
                        }
                        Tab::Quick if s.config.snippets.is_empty() => {
                            "Save commands in Scripts to list them here.".into()
                        }
                        _ => String::new(),
                    }
                }))),
            col().class("terminal-commands-list").fill(
                each(state.map(|s| panel(s).rows.to_vec()).with_partial_eq())
                    .key(|item| item.key.clone())
                    .children(move |item| row_widget(list.clone(), item.value)),
            ),
            text()
                .class("terminal-commands-more subtle")
                .content(i18n::bind(state.map(|s| {
                    let view = panel(s);
                    if view.matched > view.rows.len() {
                        format!(
                            "Showing {} of {}. Search to find others.",
                            view.rows.len(),
                            view.matched
                        )
                    } else {
                        String::new()
                    }
                }))),
            when(state.map(|s| panel(s).tab == Tab::History), || {
                text().class("terminal-commands-note subtle").content(i18n::bind(
                    "bash saves history when a shell exits, so commands from open shells may be missing.",
                ))
            }),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snippet(command: &str) -> Snippet {
        Snippet {
            parameters: vec![],
            id: "id".into(),
            name: "Name".into(),
            description: String::new(),
            command: command.into(),
            administrator: false,
        }
    }

    #[test]
    fn saved_commands_use_default_parameter_values() {
        assert_eq!(insertable(&snippet("uptime")).as_deref(), Some("uptime"));
        // Scripts that change the shell, span lines or need sudo get their own sh.
        assert_eq!(
            insertable(&snippet("set -e\nsystemctl restart app\nexit 0")).as_deref(),
            Some("sh -c 'set -e\nsystemctl restart app\nexit 0'")
        );
        assert_eq!(
            insertable(&snippet("test -f x || exit 1")).as_deref(),
            Some("sh -c 'test -f x || exit 1'")
        );
        let mut admin = snippet("apt-get update");
        admin.administrator = true;
        assert_eq!(
            insertable(&admin).as_deref(),
            Some("sudo sh -c 'apt-get update'")
        );
        assert!(plain("systemctl status nginx"));
        assert!(typeable("a\tb\nc"));
        assert!(!typeable("a\u{1b}[201~b"));
        let mut with_default = snippet("journalctl -u {{unit}}");
        let mut unit = arcnix_core::script_parameters::Parameter::text("unit".into());
        unit.default_value = "nginx.service".into();
        with_default.parameters = vec![unit];
        assert_eq!(
            insertable(&with_default).as_deref(),
            Some("journalctl -u 'nginx.service'")
        );
        // A placeholder without a value can't be typed.
        assert_eq!(insertable(&snippet("ping {{host}}")), None);
    }

    #[test]
    fn previews_fold_lines_and_search_ignores_case() {
        assert_eq!(
            preview("for i in 1 2\ndo echo $i\ndone\n"),
            "for i in 1 2 ⏎ do echo $i ⏎ done"
        );
        assert!(preview(&"x".repeat(400)).ends_with('…'));
        assert!(matches(" NGINX ", &["systemctl reload nginx"]));
        assert!(matches("", &["anything"]));
        assert!(!matches("docker", &["ls"]));
    }
}
