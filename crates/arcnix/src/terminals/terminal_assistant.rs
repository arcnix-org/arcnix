//! The terminal's AI assistant bar: describe a task to get a command, or
//! explain selected text. A suggested command is only ever typed, never run:
//! the person reads it and presses Enter themselves.
use arcnix_core::ai::{self, CommandRequest, GeneratedCommand};
use arcnix_core::host::HostOs;

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::icon_action;
use crate::terminal::Status;
use crate::{assistant_ui, *};

#[derive(Clone, Default, PartialEq)]
enum Answer {
    #[default]
    None,
    Command(GeneratedCommand),
    /// An explanation and a short form of the text it explains.
    Explanation {
        text: String,
        of: String,
    },
}

#[derive(Clone, Default)]
pub(crate) struct Bar {
    pub(crate) open: bool,
    request: String,
    busy: Option<u64>,
    answer: Answer,
    error: String,
}

fn bar(s: &State) -> &Bar {
    &s.terminal.assistant
}

fn bar_mut(s: &mut State) -> &mut Bar {
    &mut s.terminal.assistant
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
        return "PowerShell".into();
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
        let open = self.state.revise(|s| {
            let bar = bar_mut(s);
            bar.open = !bar.open;
            bar.open
        });
        if !open {
            self.focus_terminal();
        }
    }

    fn close_terminal_assistant(&self) {
        self.state.revise(|s| bar_mut(s).open = false);
        self.focus_terminal();
    }

    fn focus_terminal(&self) {
        let id = self.state.with(|s| s.terminal.id);
        self.terminal_ui_command(id, "focus");
    }

    fn ask_terminal_assistant(&self) {
        let job = self.state.with(|s| {
            let bar = bar(s);
            let request = bar.request.trim();
            (bar.busy.is_none() && !request.is_empty()).then(|| {
                (
                    s.config.settings.ai.clone(),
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
            let bar = bar_mut(s);
            bar.busy = Some(serial);
            bar.answer = Answer::None;
            bar.error.clear();
        });
        self.assistant_request(
            move || {
                assistant_ui::with_connection(&settings, |connection| {
                    ai::generate_command(connection, &request)
                })
            },
            move |s, result| {
                let bar = bar_mut(s);
                if bar.busy != Some(serial) {
                    return;
                }
                bar.busy = None;
                match result {
                    Ok(command) => bar.answer = Answer::Command(command),
                    Err(error) => bar.error = error,
                }
            },
        );
    }

    /// Explain `text`, chosen in the terminal.
    pub(crate) fn explain_terminal_text(&self, text: String) {
        let text = ai::clip(text.trim(), ai::EXPLAIN_LIMIT).to_owned();
        if text.is_empty() {
            return;
        }
        let (settings, system, language) = self.state.with(|s| {
            (
                s.config.settings.ai.clone(),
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
            bar.answer = Answer::None;
            bar.error.clear();
        });
        self.assistant_request(
            move || {
                assistant_ui::with_connection(&settings, |connection| {
                    ai::explain(connection, &text, system, language)
                })
            },
            move |s, result| {
                let bar = bar_mut(s);
                if bar.busy != Some(serial) {
                    return;
                }
                bar.busy = None;
                match result {
                    Ok(text) => bar.answer = Answer::Explanation { text, of },
                    Err(error) => bar.error = error,
                }
            },
        );
    }

    fn insert_assistant_command(&self) {
        let command = self.state.with(|s| match &bar(s).answer {
            Answer::Command(command) if writable(s) && typeable(&command.command) => {
                Some(command.command.clone())
            }
            _ => None,
        });
        if let Some(command) = command {
            self.stage_terminal_paste(command);
            self.close_terminal_assistant();
        }
    }

    fn copy_assistant_command(&self) {
        let command = self.state.with(|s| match &bar(s).answer {
            Answer::Command(command) => Some(command.command.clone()),
            _ => None,
        });
        if let Some(command) = command
            && let Err(error) = clipboard::copy(&command)
        {
            self.error(format!("Cannot copy the command: {error:#}"));
        }
    }

    fn open_assistant_settings(&self) {
        self.state
            .revise(|s| s.settings_section = navigation::SettingsSection::Assistant);
        self.navigate(navigation::Page::Settings);
        self.check_ai_key();
    }
}

fn answer_widget(ui: Ui) -> impl Widget {
    let state = ui.state;
    let (insert, copy, explain) = (ui.clone(), ui.clone(), ui.clone());
    fragment((
        when(
            state.map(|s| matches!(bar(s).answer, Answer::Command(_))),
            move || {
                let (insert, copy, explain) = (insert.clone(), copy.clone(), explain.clone());
                col().class("terminal-assistant-answer").fill((
                    text()
                        .class("terminal-assistant-command")
                        .selectable(true)
                        .content(state.map(|s| match &bar(s).answer {
                            Answer::Command(command) => command.command.clone(),
                            _ => String::new(),
                        })),
                    text()
                        .class("terminal-assistant-explanation subtle")
                        .selectable(true)
                        .content(state.map(|s| match &bar(s).answer {
                            Answer::Command(command) => command.explanation.clone(),
                            _ => String::new(),
                        })),
                    row().class("terminal-assistant-actions").fill((
                        sapid::button()
                            .class("button primary")
                            .label(i18n::bind("Insert"))
                            .enabled(state.map(|s| {
                                writable(s)
                                    && matches!(&bar(s).answer, Answer::Command(c) if typeable(&c.command))
                            }))
                            .on_press(move || insert.insert_assistant_command()),
                        sapid::button()
                            .class("button")
                            .label(i18n::bind("Copy"))
                            .on_press(move || copy.copy_assistant_command()),
                        sapid::button()
                            .class("button")
                            .label(i18n::bind("Explain"))
                            .on_press(move || {
                                let command = explain.state.with(|s| match &bar(s).answer {
                                    Answer::Command(command) => Some(command.command.clone()),
                                    _ => None,
                                });
                                if let Some(command) = command {
                                    explain.explain_terminal_text(command);
                                }
                            }),
                        text().class("subtle").content(i18n::bind(state.map(|s| {
                            match &bar(s).answer {
                                Answer::Command(c) if !typeable(&c.command) => {
                                    "This command spans several lines, so it can only be copied."
                                }
                                _ => "Check the command before you press Enter.",
                            }
                            .to_owned()
                        }))),
                    )),
                ))
            },
        ),
        when(
            state.map(|s| matches!(bar(s).answer, Answer::Explanation { .. })),
            move || {
                col().class("terminal-assistant-answer").fill((
                    text()
                        .class("terminal-assistant-subject subtle")
                        .content(state.map(|s| match &bar(s).answer {
                            Answer::Explanation { of, .. } => of.clone(),
                            _ => String::new(),
                        })),
                    text()
                        .class("terminal-assistant-explanation")
                        .selectable(true)
                        .content(state.map(|s| match &bar(s).answer {
                            Answer::Explanation { text, .. } => text.clone(),
                            _ => String::new(),
                        })),
                ))
            },
        ),
    ))
}

pub(crate) fn bar_widget(ui: Ui) -> impl Widget {
    let state = ui.state;
    let (ask, submit, close, settings) = (ui.clone(), ui.clone(), ui.clone(), ui.clone());
    let dismiss = ui.clone();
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
                    .on_press({
                        let ui = ui.clone();
                        move || ui.ask_terminal_assistant()
                    }),
                icon_action("Close AI assistant", Icon::Close)
                    .class("icon-button")
                    .on_press(move || close.close_terminal_assistant()),
            )),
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
            answer_widget(ui),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_single_lines_without_controls_can_be_typed() {
        assert!(typeable("du -sh /var/* | sort -h"));
        assert!(!typeable("cd /tmp\nrm -rf x"));
        assert!(!typeable("echo \u{1b}[201~"));
        assert_eq!(short("a\nb"), "a b");
        assert_eq!(short(&"x".repeat(200)).chars().count(), 120);
    }
}
