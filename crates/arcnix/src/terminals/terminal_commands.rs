//! The Commands panel beside the terminal: saved commands and shell history,
//! inserted into or run in the active terminal.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arcnix_core::automation::operations::Snippet;
use arcnix_core::automation::scripts::Template;

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::{icon_action, text_action};
use crate::server_apps_worker::{Action as AppAction, Reply};
use crate::terminal::Status;
use crate::*;

/// Rows shown at once; search narrows a longer list.
const SHOWN: usize = 200;

/// The longest text typed as one line. A shell without a line editor, such
/// as dash, reads lines through the terminal driver, which keeps at most
/// 4095 bytes of a line on Linux and drops the rest.
const TYPE_LIMIT: usize = 4000;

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
}

/// One row of either list.
#[derive(Clone, PartialEq)]
pub(crate) struct Item {
    key: String,
    /// A saved command's name; empty for history.
    name: String,
    /// What is typed into the terminal, or `None` when a saved command needs
    /// parameter values first or the text is too long to type.
    command: Option<String>,
    /// The text shown for the command.
    preview: String,
    administrator: bool,
    /// Spans lines: typing it could run the first lines, so it can only be run.
    multiline: bool,
    /// Too long to type as one line; it runs from Scripts instead.
    too_long: bool,
}

impl Item {
    fn new(key: String, name: String, command: Option<String>, preview: String) -> Self {
        let too_long = command.as_ref().is_some_and(|c| c.len() > TYPE_LIMIT);
        Self {
            key,
            name,
            multiline: command.as_ref().is_some_and(|c| c.trim().contains('\n')),
            command: command.filter(|_| !too_long),
            preview,
            administrator: false,
            too_long,
        }
    }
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
/// Saved commands are scripts for `sh -c`, as in Scripts, so each runs in its
/// own `sh` (through sudo when it needs administrator rights and the account
/// isn't root): nothing in it can close or change the interactive shell.
/// What is typed is one line that bash, zsh, fish, csh and tcsh all read the
/// same way. A script with several lines, `!` (which csh expands even in
/// quotes) or `\` (an escape in fish's single quotes) is passed in base64
/// and run with `eval`, so its commands still read from the terminal.
fn insertable(snippet: &Snippet, root: bool) -> Option<String> {
    let template = Template::custom(snippet.clone());
    let values = if snippet.parameters.is_empty() && template.parameters().ok()?.is_empty() {
        BTreeMap::new()
    } else {
        arcnix_core::automation::script_parameters::defaults(snippet).ok()?
    };
    let command = template.render(&values).ok()?.command.replace("\r\n", "\n");
    let command = command.trim();
    if command.is_empty() || !typeable(command) {
        return None;
    }
    let shell = if snippet.administrator && !root {
        "sudo sh"
    } else {
        "sh"
    };
    Some(if command.contains(['\n', '!', '\\']) {
        use base64::Engine as _;
        // The script starts by forgetting the two variables that carry it,
        // so it sees the same environment as in Scripts.
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!("unset s c\n{command}"));
        // macOS before 13 decodes with -D only. A failed decode stops with
        // an error instead of running nothing.
        format!(
            "{shell} -c 's={encoded}; c=$(printf %s \"$s\" | base64 -d 2>/dev/null || printf %s \"$s\" | base64 -D) && [ -n \"$c\" ] || exit 1; eval \"$c\"'"
        )
    } else {
        format!(
            "{shell} -c {}",
            arcnix_core::automation::remote_tasks::quote(command)
        )
    })
}

/// Whether the active tab's shell can type saved commands: they need a
/// Unix shell to start `sh`.
fn unix_shell(s: &State) -> bool {
    if terminal::windows_terminal(s) {
        return terminal::tab_shell(s) == Some("git-bash");
    }
    let name = terminal::tab_shell(s)
        .and_then(|shell| std::path::Path::new(shell).file_stem())
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    !["cmd", "powershell", "pwsh", "nu", "elvish", "xonsh"].contains(&name.as_str())
}

/// Whether sudo is left out: the account is root, or the tab is Git Bash on
/// Windows, which has no sudo.
fn root(s: &State) -> bool {
    terminal::windows_terminal(s)
        || s.local_desktop.is_none()
            && s.config
                .servers
                .iter()
                .find(|profile| Some(&profile.id) == s.selected.as_ref())
                .is_some_and(|profile| profile.username == "root")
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

/// The rows of the current tab that match the search, at most `SHOWN`.
fn items(s: &State) -> Vec<Item> {
    let view = panel(s);
    if !view.open {
        return Vec::new();
    }
    let root = root(s);
    match view.tab {
        Tab::Quick if !unix_shell(s) => Vec::new(),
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
            .take(SHOWN)
            .map(|snippet| Item {
                administrator: snippet.administrator,
                ..Item::new(
                    snippet.id.clone(),
                    snippet.name.clone(),
                    insertable(snippet, root),
                    preview(&snippet.command),
                )
            })
            .collect(),
        Tab::History => view
            .history
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|command| matches(&view.filter, &[command]))
            .take(SHOWN)
            .map(|command| {
                Item::new(
                    command.clone(),
                    String::new(),
                    Some(command.clone()).filter(|command| typeable(command)),
                    preview(command),
                )
            })
            .collect(),
    }
}

/// How many rows of the current tab match the search.
fn matched(s: &State) -> usize {
    let view = panel(s);
    match view.tab {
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
            .count(),
        Tab::History => view
            .history
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|command| matches(&view.filter, &[command]))
            .count(),
    }
}

impl Ui {
    pub(crate) fn toggle_terminal_commands(&self) {
        let open = self.state.revise(|s| {
            let view = panel_mut(s);
            view.open = !view.open;
            view.open
        });
        if open {
            self.read_history_if_needed();
        }
    }

    fn select_commands_tab(&self, tab: Tab) {
        self.state.revise(|s| panel_mut(s).tab = tab);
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
            description: i18n::translate("From shell history. Quick commands run in sh."),
            command,
            administrator: false,
        }));
    }
}

/// A reply for the panel, or the reply back when it isn't one.
pub(crate) fn apply(
    session: &mut SessionMut<'_>,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> Option<std::result::Result<Reply, String>> {
    if session.terminal.commands.reading != Some(serial) {
        return match result {
            Ok(Reply::ShellHistory(_)) => None,
            other => Some(other),
        };
    }
    let view = &mut session.terminal.commands;
    view.reading = None;
    match result {
        Ok(Reply::ShellHistory(commands)) => view.history = Some(commands.into()),
        Ok(_) => view.error = "Invalid shell history response".into(),
        Err(error) => view.error = error,
    }
    None
}

/// The connection changed: forget its history and stop reading it.
pub(crate) fn reset(view: &mut Panel) {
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
                    when(
                        item.map(|item| item.command.is_none() && !item.too_long),
                        || {
                            text().class("subtle").content(i18n::bind(
                                "Set its parameter values in Scripts to use it here.",
                            ))
                        },
                    ),
                    when(item.map(|item| item.too_long), move || {
                        text().class("subtle").content(i18n::bind(item.map(|item| {
                            if item.name.is_empty() {
                                "Too long to type into a terminal; save it as a quick command and run it from Scripts."
                            } else {
                                "Too long to type into a terminal; run it from Scripts."
                            }
                            .to_owned()
                        })))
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
                // A History row's key is its whole command, kept even when it
                // is too long to type, so it can still be saved to Scripts.
                .on_press(move || save.save_history_command(&item.get().key))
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
                        state.revise(|s| panel_mut(s).filter = value);
                    }
                }),
            text()
                .class("terminal-commands-status subtle")
                .content(i18n::bind(state.map(|s| {
                    let view = panel(s);
                    match view.tab {
                        Tab::History if view.reading.is_some() => "Reading shell history…".into(),
                        Tab::History if !view.error.is_empty() => view.error.clone(),
                        Tab::History if view.history.is_none() && !s.terminal_available() => {
                            "Shell history can be read once the terminal is available.".into()
                        }
                        Tab::History if view.history.is_none() => {
                            "Press Refresh to read the shell history.".into()
                        }
                        Tab::History if view.history.as_ref().is_some_and(|h| h.is_empty()) => {
                            "No shell history was found for this account.".into()
                        }
                        Tab::Quick if !unix_shell(s) && terminal::windows_terminal(s) => {
                            "Saved commands are sh scripts. Open a Git Bash tab to use them here.".into()
                        }
                        Tab::Quick if !unix_shell(s) => {
                            "Saved commands are sh scripts. Open a bash, zsh or fish tab to use them here.".into()
                        }
                        Tab::Quick if s.config.snippets.is_empty() => {
                            "Save commands in Scripts to list them here.".into()
                        }
                        _ => String::new(),
                    }
                }))),
            col().class("terminal-commands-list").fill(
                each(state.map(items).with_partial_eq())
                    .key(|item| item.key.clone())
                    .children(move |item| row_widget(list.clone(), item.value)),
            ),
            text()
                .class("terminal-commands-more subtle")
                .content(i18n::bind(state.map(|s| {
                    let view = panel(s);
                    let count = matched(s);
                    let listed = view.tab == Tab::History || unix_shell(s);
                    if view.open && listed && count > SHOWN {
                        format!("Showing {SHOWN} of {count}. Search to find others.")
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

    #[test]
    fn losing_a_parked_terminal_cancels_only_its_command_history_read() {
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("lost".to_owned());
        let mut parked = ServerSession::new(String::new());
        parked.selected = key.clone();
        parked.terminal.commands.reading = Some(1);
        let lost_cancel = parked.terminal.commands.cancel.clone();
        state.parked.insert(key.clone(), parked);
        state.terminal.commands.reading = Some(2);
        state.connection_lost(session_routing::Target::Parked, &key, "lost");
        assert!(lost_cancel.load(Ordering::Acquire));
        assert!(state.parked[&key].terminal.commands.reading.is_none());
        assert_eq!(state.terminal.commands.reading, Some(2));
        assert!(!state.terminal.commands.cancel.load(Ordering::Acquire));
    }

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
        // Each saved command gets its own sh, so `exit` or `ulimit` can't
        // change the interactive shell.
        assert_eq!(
            insertable(&snippet("ulimit -n 16; echo it's"), false).as_deref(),
            Some(r"sh -c 'ulimit -n 16; echo it'\''s'")
        );
        // Several lines, csh's `!` or fish's `\` go in base64 so they stay
        // one line that every shell reads alike.
        let script = "set -e\nread -r name\nprintf '%s\\n' \"$name\"\nexit 0";
        let typed = insertable(&snippet(script), false).unwrap();
        assert!(!typed.contains(['\n', '!', '\\']), "{typed}");

        assert!(
            insertable(&snippet("echo hi!"), false)
                .unwrap()
                .contains("eval")
        );
        #[cfg(unix)]
        {
            // The decoded script runs in sh with the caller's standard input.
            let output = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("printf 'Ada\\n' | {typed}"))
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&output.stdout), "Ada\n");
            assert!(output.status.success());
            // The variables that carry the script don't leak into it.
            let leak = insertable(&snippet("echo \"${s:-unset} ${c:-unset}\"\n"), false).unwrap();
            let output = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&leak)
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&output.stdout), "unset unset\n");
        }
        let mut admin = snippet("apt-get update");
        admin.administrator = true;
        assert_eq!(
            insertable(&admin, false).as_deref(),
            Some("sudo sh -c 'apt-get update'")
        );
        // Root needs no sudo, which a minimal server may not have.
        assert_eq!(
            insertable(&admin, true).as_deref(),
            Some("sh -c 'apt-get update'")
        );
        assert!(typeable("a\tb\nc"));
        assert!(!typeable("a\u{1b}[201~b"));
        let mut with_default = snippet("journalctl -u {{unit}}");
        let mut unit = arcnix_core::automation::script_parameters::Parameter::text("unit".into());
        unit.default_value = "nginx.service".into();
        with_default.parameters = vec![unit];
        assert_eq!(
            insertable(&with_default, false).as_deref(),
            Some(r"sh -c 'journalctl -u '\''nginx.service'\'''")
        );
        // A placeholder without a value can't be typed.
        assert_eq!(insertable(&snippet("ping {{host}}"), false), None);
    }

    #[test]
    fn long_commands_are_left_to_scripts() {
        let long = Item::new(
            "k".into(),
            String::new(),
            Some("x".repeat(5000)),
            String::new(),
        );
        assert!(long.too_long && long.command.is_none());
        let short = Item::new(
            "k".into(),
            String::new(),
            Some("a\nb".into()),
            String::new(),
        );
        assert!(!short.too_long && short.multiline && short.command.is_some());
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
