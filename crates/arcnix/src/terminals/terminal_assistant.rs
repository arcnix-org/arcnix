//! The terminal's AI assistant bar: describe a task to get a command, or
//! explain selected text. A suggested command is only ever typed, never run:
//! the person reads it and presses Enter themselves.
use arcnix_core::automation::ai::{self, CommandRequest, GeneratedCommand};
use arcnix_core::connection::host::HostOs;

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::icon_action;
use crate::terminal::Status;
use crate::{assistant_ui, *};

#[derive(Clone, Default)]
pub(crate) struct Bar {
    pub(crate) open: bool,
    pub(super) request: String,
    busy: Option<u64>,
    command: Option<GeneratedCommand>,
    /// The terminal tab the command was written for: its OS and shell went
    /// into the prompt, so it is only typed there.
    session: String,
    /// An explanation and a short form of the text it explains.
    explanation: Option<(String, String)>,
    error: String,
}

fn bar(s: &State) -> &Bar {
    &s.terminal.assistant
}

fn bar_mut(s: &mut State) -> &mut Bar {
    &mut s.terminal.assistant
}

/// Request serials are unique across sessions. The owner may have moved to
/// the background or cleared its request while the provider was responding.
fn finish_request(s: &mut State, serial: u64) -> Option<&mut Bar> {
    let owner = std::iter::once(&mut s.terminal.assistant)
        .chain(
            s.parked
                .values_mut()
                .map(|session| &mut session.terminal.assistant),
        )
        .find(|bar| bar.busy == Some(serial))?;
    owner.busy = None;
    Some(owner)
}

/// The operating system commands run on, for the prompt.
fn system(s: &State) -> &'static str {
    if s.local_wsl_selected() {
        return "Linux (WSL)";
    }
    let os = if s.local_desktop.is_some() {
        match std::env::consts::OS {
            "macos" => HostOs::MacOs,
            "windows" => HostOs::Windows,
            _ => HostOs::Linux,
        }
    } else if s.server_apps.applications.windows_profiles.is_some() {
        HostOs::Windows
    } else {
        s.metrics.remote_platform.unwrap_or(HostOs::Linux)
    };
    match os {
        HostOs::MacOs => "macOS",
        HostOs::Windows => "Windows",
        HostOs::Linux | HostOs::Unknown => "Linux",
    }
}

/// The shell commands are typed into, for the prompt.
fn shell(s: &State) -> String {
    if let Some(shell) = terminal::tab_shell(s) {
        let name = std::path::Path::new(shell)
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or(shell);
        return name.to_owned();
    }
    if s.local_wsl_selected() {
        return "the default WSL shell (usually bash)".into();
    }
    if system(s) == "Windows" {
        return if s.local_desktop.is_some() {
            "Windows PowerShell".into()
        } else {
            "the SSH login shell (cmd.exe unless OpenSSH's DefaultShell is set)".into()
        };
    }
    if s.local_desktop.is_some()
        && let Ok(shell) = std::env::var("SHELL")
        && let Some(name) = std::path::Path::new(&shell).file_name()
    {
        return name.to_string_lossy().into_owned();
    }
    "the account's login shell (usually bash)".into()
}

/// Whether text can be typed into the active terminal now.
fn writable(s: &State) -> bool {
    s.terminal_available() && s.terminal.status == Status::Running
}

/// A suggestion that can be typed: one line without control characters, so
/// it can't run before the person presses Enter.
fn typeable(command: &str) -> bool {
    !command.chars().any(char::is_control)
}

/// The suggested command, if it can be typed into the active tab now.
fn insertable(s: &State) -> Option<&str> {
    let bar = bar(s);
    bar.command
        .as_ref()
        .map(|command| command.command.as_str())
        .filter(|command| writable(s) && terminal::tab_key(s) == bar.session && typeable(command))
}

/// Forget the suggestion, explanation and error, and drop a reply on its way.
pub(crate) fn clear(s: &mut State) {
    let bar = bar_mut(s);
    bar.busy = None;
    bar.command = None;
    bar.explanation = None;
    bar.error.clear();
}

/// Whether a request is on its way.
pub(crate) fn busy(s: &State) -> bool {
    bar(s).busy.is_some()
}

fn short(text: &str) -> String {
    let line = text.trim().replace(['\r', '\n'], " ");
    if line.chars().count() > 120 {
        line.chars().take(119).chain(['…']).collect()
    } else {
        line
    }
}

impl Ui {
    pub(crate) fn toggle_terminal_assistant(&self) {
        if self.state.with(|s| bar(s).open) {
            self.close_terminal_assistant();
        } else {
            self.state.revise(|s| bar_mut(s).open = true);
        }
    }

    fn close_terminal_assistant(&self) {
        // A reply still on its way is dropped.
        self.state.revise(|s| {
            let bar = bar_mut(s);
            bar.open = false;
            bar.busy = None;
            terminal_agent::stop(s);
        });
        let id = self.state.with(|s| s.terminal.id);
        self.terminal_ui_command(id, "focus");
    }

    fn ask_terminal_assistant(&self) {
        let job = self.state.with(|s| {
            let bar = bar(s);
            let request = bar.request.trim();
            (bar.busy.is_none() && !request.is_empty()).then(|| {
                (
                    assistant_ui::Shown::of(&self.store, s),
                    CommandRequest {
                        request: request.to_owned(),
                        system: system(s).to_owned(),
                        shell: shell(s),
                        language: assistant_ui::reply_language(s).to_owned(),
                    },
                )
            })
        });
        let Some((settings, request)) = job else {
            return;
        };
        let serial = assistant_ui::next_serial();
        self.state.revise(|s| {
            let session = terminal::tab_key(s);
            let bar = bar_mut(s);
            bar.busy = Some(serial);
            bar.command = None;
            bar.session = session;
            bar.explanation = None;
            bar.error.clear();
            terminal_agent::reset(s);
        });
        self.assistant_request(
            move || {
                assistant_ui::with_connection(&settings, |connection| {
                    ai::generate_command(connection, &request)
                })
            },
            move |s, result| {
                let Some(bar) = finish_request(s, serial) else {
                    return;
                };
                match result {
                    Ok(command) => bar.command = Some(command),
                    Err(error) => bar.error = error,
                }
            },
        );
    }

    /// Explain `text`, chosen in the terminal, or the suggested command
    /// when `suggestion` is set; the suggestion then stays.
    pub(crate) fn explain_terminal_text(&self, text: String, suggestion: bool) {
        let text = ai::clip(text.trim(), ai::EXPLAIN_LIMIT).to_owned();
        if text.is_empty() {
            return;
        }
        let (settings, system, language) = self.state.with(|s| {
            (
                assistant_ui::Shown::of(&self.store, s),
                system(s),
                assistant_ui::reply_language(s),
            )
        });
        let serial = assistant_ui::next_serial();
        let of = short(&text);
        self.state.revise(|s| {
            let bar = bar_mut(s);
            bar.open = true;
            bar.busy = Some(serial);
            if !suggestion {
                bar.command = None;
            }
            bar.explanation = None;
            bar.error.clear();
            terminal_agent::reset(s);
        });
        self.assistant_request(
            move || {
                assistant_ui::with_connection(&settings, |connection| {
                    ai::explain(connection, &text, system, language)
                })
            },
            move |s, result| {
                let Some(bar) = finish_request(s, serial) else {
                    return;
                };
                match result {
                    Ok(text) => bar.explanation = Some((text, of)),
                    Err(error) => bar.error = error,
                }
            },
        );
    }

    fn insert_assistant_command(&self) {
        if let Some(command) = self.state.with(|s| insertable(s).map(str::to_owned)) {
            self.stage_terminal_paste(command);
            self.close_terminal_assistant();
        }
    }

    fn suggested_command(&self) -> Option<String> {
        self.state
            .with(|s| bar(s).command.as_ref().map(|c| c.command.clone()))
    }

    fn copy_assistant_command(&self) {
        if let Some(command) = self.suggested_command()
            && let Err(error) = clipboard::copy(&command)
        {
            self.error(format!("Cannot copy the command: {error:#}"));
        }
    }

    fn open_assistant_settings(&self) {
        self.state
            .revise(|s| s.settings_section = navigation::SettingsSection::Assistant);
        self.navigate(navigation::Page::Settings);
    }
}

fn command_widget(ui: Ui) -> impl Widget {
    let state = ui.state;
    let (insert, copy, explain) = (ui.clone(), ui.clone(), ui.clone());
    col().class("terminal-assistant-answer").fill((
        text()
            .class("terminal-assistant-command")
            .selectable(true)
            .content(state.map(|s| {
                bar(s)
                    .command
                    .as_ref()
                    .map(|c| c.command.clone())
                    .unwrap_or_default()
            })),
        text()
            .class("terminal-assistant-explanation subtle")
            .selectable(true)
            .content(state.map(|s| {
                bar(s)
                    .command
                    .as_ref()
                    .map(|c| c.explanation.clone())
                    .unwrap_or_default()
            })),
        row().class("terminal-assistant-actions").fill((
            sapid::button()
                .class("button primary")
                .label(i18n::bind("Insert"))
                .enabled(state.map(|s| insertable(s).is_some()))
                .on_press(move || insert.insert_assistant_command()),
            sapid::button()
                .class("button")
                .label(i18n::bind("Copy"))
                .on_press(move || copy.copy_assistant_command()),
            sapid::button()
                .class("button")
                .label(i18n::bind("Explain"))
                .enabled(state.map(|s| bar(s).busy.is_none()))
                .on_press(move || {
                    if let Some(command) = explain.suggested_command() {
                        explain.explain_terminal_text(command, true);
                    }
                }),
            text().class("subtle").content(i18n::bind(state.map(|s| {
                let bar = bar(s);
                match &bar.command {
                    Some(c) if !typeable(&c.command) => {
                        "This command spans several lines, so it can only be copied."
                    }
                    Some(_) if terminal::tab_key(s) != bar.session => {
                        "This command was written for another terminal tab."
                    }
                    _ => "Check the command before you press Enter.",
                }
                .to_owned()
            }))),
        )),
    ))
}

fn explanation_widget(state: Cage<State>) -> impl Widget {
    col().class("terminal-assistant-answer").fill((
        text()
            .class("terminal-assistant-subject subtle")
            .content(state.map(|s| {
                bar(s)
                    .explanation
                    .as_ref()
                    .map(|(_, of)| of.clone())
                    .unwrap_or_default()
            })),
        text()
            .class("terminal-assistant-explanation")
            .selectable(true)
            .content(state.map(|s| {
                bar(s)
                    .explanation
                    .as_ref()
                    .map(|(text, _)| text.clone())
                    .unwrap_or_default()
            })),
    ))
}

pub(crate) fn bar_widget(ui: Ui) -> impl Widget {
    let state = ui.state;
    let (ask, submit, close, settings) = (ui.clone(), ui.clone(), ui.clone(), ui.clone());
    let (dismiss, button, answer) = (ui.clone(), ui.clone(), ui.clone());
    let (investigate, conversation) = (ui.clone(), ui.clone());
    col()
        .class("terminal-assistant")
        .name(i18n::bind("AI assistant"))
        .fill((
            row().class("terminal-assistant-prompt").fill((
                icons::glyph(Icon::Assistant),
                sapid::text_field()
                    .class("terminal-assistant-input")
                    .name(i18n::bind("Describe what you want to do"))
                    .placeholder(i18n::bind(
                        "Describe what you want to do, such as “find files over 1 GB in /var”",
                    ))
                    .value(state.map(|s| bar(s).request.clone()))
                    .readonly(state.map(|s| !assistant_ui::configured(s)))
                    .on_value_change(move |value| {
                        ask.state.revise(|s| {
                            bar_mut(s).request = ai::clip(&value, ai::REQUEST_LIMIT).to_owned()
                        })
                    })
                    .on(
                        glory::render::EventKind::Keyboard,
                        move |event| match event {
                            Event::Keyboard {
                                command: glory::render::KeyboardCommand::Submit,
                                ..
                            } => submit.ask_terminal_assistant(),
                            Event::Keyboard {
                                command: glory::render::KeyboardCommand::Dismiss,
                                ..
                            } => dismiss.close_terminal_assistant(),
                            _ => {}
                        },
                    ),
                sapid::button()
                    .class("button")
                    .label(i18n::bind(state.map(|s| {
                        if bar(s).busy.is_some() {
                            "Thinking…"
                        } else {
                            "Ask"
                        }
                        .to_owned()
                    })))
                    .enabled(state.map(|s| {
                        assistant_ui::configured(s)
                            && bar(s).busy.is_none()
                            && !bar(s).request.trim().is_empty()
                    }))
                    .on_press(move || button.ask_terminal_assistant()),
                sapid::button()
                    .class("button")
                    .label(i18n::bind("Investigate"))
                    .name(i18n::bind("Investigate this server"))
                    .enabled(state.map(|s| {
                        assistant_ui::configured(s)
                            && terminal_agent::available(s)
                            && !terminal_agent::busy(s)
                            && bar(s).busy.is_none()
                            && !bar(s).request.trim().is_empty()
                    }))
                    .on_press(move || investigate.start_investigation()),
                icon_action("Close AI assistant", Icon::Close)
                    .class("icon-button")
                    .on_press(move || close.close_terminal_assistant()),
            )),
            when(state.map(|s| assistant_ui::configured(s) && terminal_agent::available(s)), || {
                text().class("subtle").content(i18n::bind(
                    "Investigate sends the displayed server results, including recent logs, to your selected AI provider.",
                ))
            }),
            when(state.map(|s| !assistant_ui::configured(s)), move || {
                let settings = settings.clone();
                row().class("terminal-assistant-setup").fill((
                    text().class("subtle").content(i18n::bind(
                        "Choose an AI provider and enter its API key to use the assistant.",
                    )),
                    sapid::button()
                        .class("button")
                        .label(i18n::bind("Open settings"))
                        .on_press(move || settings.open_assistant_settings()),
                ))
            }),
            when(state.map(|s| bar(s).busy.is_some()), || {
                text()
                    .class("subtle terminal-assistant-busy")
                    .content(i18n::bind("Waiting for the provider…"))
            }),
            when(state.map(|s| !bar(s).error.is_empty()), move || {
                text()
                    .class("software-error terminal-assistant-error")
                    .selectable(true)
                    .content(i18n::bind(state.map(|s| bar(s).error.clone())))
            }),
            when(state.map(|s| bar(s).command.is_some()), move || {
                command_widget(answer.clone())
            }),
            when(state.map(|s| bar(s).explanation.is_some()), move || {
                explanation_widget(state)
            }),
            when(state.map(terminal_agent::active), move || {
                terminal_agent::conversation(conversation.clone())
            }),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_follow_the_request_across_server_switches() {
        let mut s = State::new(AppConfig::default(), String::new(), String::new());
        s.selected = Some("first".into());
        let first = assistant_ui::next_serial();
        bar_mut(&mut s).busy = Some(first);

        let mut other = ServerSession::new(String::new());
        other.selected = Some("second".into());
        s.swap_session(&mut other);
        let parked = other.selected.clone();
        s.parked.insert(parked.clone(), other);
        let second = assistant_ui::next_serial();
        bar_mut(&mut s).busy = Some(second);

        finish_request(&mut s, first).unwrap().explanation = Some(("answer".into(), "text".into()));
        assert_eq!(bar(&s).busy, Some(second));
        assert!(bar(&s).explanation.is_none());
        assert!(finish_request(&mut s, first).is_none());
        finish_request(&mut s, second).unwrap().error = "failed".into();
        assert!(!busy(&s));

        let mut original = s.parked.remove(&parked).unwrap();
        s.swap_session(&mut original);
        assert!(!busy(&s));
        assert_eq!(bar(&s).explanation.as_ref().unwrap().0, "answer");
        assert!(bar(&s).error.is_empty());
    }

    #[test]
    fn cleared_or_superseded_requests_ignore_late_replies() {
        let mut s = State::new(AppConfig::default(), String::new(), String::new());
        bar_mut(&mut s).busy = Some(2);
        assert!(finish_request(&mut s, 1).is_none());
        assert!(busy(&s));
        clear(&mut s);
        assert!(finish_request(&mut s, 2).is_none());
    }

    #[test]
    fn only_single_lines_without_controls_can_be_typed() {
        assert!(typeable("du -sh /var/* | sort -h"));
        assert!(!typeable("cd /tmp\nrm -rf x"));
        assert!(!typeable("echo \u{1b}[201~"));
        assert_eq!(short("a\nb"), "a b");
        assert_eq!(short(&"x".repeat(200)).chars().count(), 120);
    }
}
