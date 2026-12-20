//! Application-owned terminal menus; actions remain bound to their session.
use arcnix_core::desktop::desktop_shortcuts::Action as Shortcut;

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::btn;
use crate::*;

/// Menu actions that open a tab with an installed local shell end in its id.
pub(crate) const SHELL_ACTION: &str = "shell:";

#[derive(Clone)]
pub(crate) struct Context {
    pub epoch: u64,
    pub id: u64,
    pub tab: bool,
    pub selection: String,
    pub too_large: bool,
    pub identity: String,
}

fn current(s: &State, context: &Context) -> bool {
    context.epoch == s.epoch && terminal::visible(s) && s.dialog.is_none()
}

fn enabled(s: &State, context: &Context, action: &str) -> bool {
    if !current(s, context) {
        return false;
    }
    let status = terminal::session_status(s, context.id);
    match action {
        "copy" => {
            !context.tab && status.is_some() && (!context.selection.is_empty() || context.too_large)
        }
        "paste" => !context.tab && status == Some(terminal::Status::Running),
        "select_all" | "clear" => !context.tab && context.id > 0 && status.is_some(),
        "explain" => {
            !terminal_assistant::busy(s)
                && !context.tab
                && status.is_some()
                && !context.too_large
                && !context.selection.trim().is_empty()
        }
        // Too large to read is still offered: the chip then says it was skipped.
        "ask_copilot" => {
            !context.tab
                && status.is_some()
                && s.selected.is_some()
                && (context.too_large || !context.selection.trim().is_empty())
        }
        "new_tab" => {
            s.terminal_available() && s.terminal.session_count() < terminal_worker::SESSION_LIMIT
        }
        "rename" | "close" => context.id > 0 && status.is_some(),
        _ => false,
    }
}

fn action(
    ui: Ui,
    context: Cage<Context>,
    kind: &'static str,
    label: &'static str,
    shortcut: Option<Shortcut>,
) -> impl Widget {
    let state = ui.state;
    sapid::button()
        .class(match kind {
            "close" => {
                "menu-item terminal-menu-action terminal-menu-danger terminal-menu-close-tab"
            }
            "copy" => "menu-item terminal-menu-action terminal-menu-copy",
            "paste" => "menu-item terminal-menu-action terminal-menu-paste",
            "new_tab" => "menu-item terminal-menu-action terminal-menu-new-tab",
            _ => "menu-item terminal-menu-action",
        })
        .name(i18n::bind(label))
        .label("")
        .enabled(state.map(move |s| context.with(|context| enabled(s, context, kind))))
        .fill((
            text()
                .class("terminal-menu-label")
                .content(i18n::bind(label)),
            text()
                .class("terminal-menu-shortcut")
                .content(state.map(move |s| {
                    let keys = desktop_shortcuts_ui::keys(s);
                    shortcut
                        .and_then(|action| keys.chords(action).next())
                        .map(|chord| keys.preset.display(chord))
                        .unwrap_or_default()
                })),
        ))
        .on_press(move || {
            let identity = context.with(|context| context.identity.clone());
            ui.terminal_menu_action(&identity, kind);
        })
}

/// One entry per installed shell, on the read-write local desktop only.
fn shells(ui: Ui, context: Cage<Context>) -> impl Widget {
    let state = ui.state;
    when(
        state.map(|s| {
            s.local_desktop == Some(local_desktop::Target::Native) && s.local_shells.len() > 1
        }),
        move || {
            let ui = ui.clone();
            col()
                .class("terminal-menu-group terminal-menu-shells")
                .fill((
                    text().class("menu-divider").content(""),
                    text()
                        .class("terminal-menu-heading")
                        .content(i18n::bind("New tab with")),
                    each(state.map(|s| s.local_shells.clone()).with_partial_eq())
                        .key(|shell| shell.id.clone())
                        .children(move |item| {
                            let shell = item.value;
                            let open = ui.clone();
                            sapid::button()
                                .class("menu-item terminal-menu-action terminal-menu-shell")
                                .name(i18n::bind(shell.map(|shell| shell.name.clone())))
                                .label(i18n::bind(shell.map(|shell| shell.name.clone())))
                                .enabled(state.map(move |s| {
                                    context.with(|context| enabled(s, context, "new_tab"))
                                }))
                                .on_press(move || {
                                    let identity = context.with(|context| context.identity.clone());
                                    let action = format!("{SHELL_ACTION}{}", shell.get().id);
                                    open.terminal_menu_action(&identity, &action);
                                })
                        }),
                ))
        },
    )
}

pub(crate) fn menu(ui: Ui) -> impl Widget {
    let state = ui.state;
    each(state.map(|s| {
        s.terminal
            .menu
            .as_ref()
            .filter(|context| current(s, context))
            .cloned()
            .into_iter()
            .collect::<Vec<_>>()
    }))
    .key(|context| context.identity.clone())
    .children(move |item| {
        let context = item.value;
        let dismiss = ui.clone();
        let surface = ui.clone();
        fragment((
            sapid::button()
                .class("terminal-menu-dismiss")
                .name(i18n::bind("Dismiss terminal menu"))
                .label("")
                .focus(FocusMode::Programmatic)
                .on_press(move || dismiss.terminal_dismiss_menu()),
            col()
                .class("pane-menu terminal-context-menu")
                .name(i18n::bind("Terminal actions"))
                .focus(FocusMode::Programmatic)
                .fill((
                    when(context.map(|context| !context.tab), move || {
                        col().class("terminal-menu-group").fill((
                            action(
                                surface.clone(),
                                context,
                                "copy",
                                "Copy",
                                Some(Shortcut::TerminalCopy),
                            ),
                            action(
                                surface.clone(),
                                context,
                                "paste",
                                "Paste",
                                Some(Shortcut::TerminalPaste),
                            ),
                            action(
                                surface.clone(),
                                context,
                                "select_all",
                                "Select all",
                                Some(Shortcut::TerminalSelectAll),
                            ),
                            action(
                                surface.clone(),
                                context,
                                "clear",
                                "Clear display",
                                Some(Shortcut::TerminalClear),
                            ),
                            when(state.map(crate::assistant_ui::configured), {
                                let surface = surface.clone();
                                move || {
                                    action(
                                        surface.clone(),
                                        context,
                                        "explain",
                                        "Explain with AI",
                                        None,
                                    )
                                }
                            }),
                            crate::automation::COPILOT_PREVIEW.then(|| {
                                action(surface.clone(), context, "ask_copilot", "Ask Copilot", None)
                            }),
                            text().class("menu-divider").content(""),
                        ))
                    }),
                    action(
                        ui.clone(),
                        context,
                        "new_tab",
                        "New terminal tab",
                        Some(Shortcut::TerminalNewTab),
                    ),
                    shells(ui.clone(), context),
                    when(context.map(|context| context.id > 0), {
                        let ui = ui.clone();
                        move || {
                            col().class("terminal-menu-group").fill((
                                action(ui.clone(), context, "rename", "Rename tab", None),
                                action(
                                    ui.clone(),
                                    context,
                                    "close",
                                    "Close tab",
                                    Some(Shortcut::TerminalCloseTab),
                                ),
                            ))
                        }
                    }),
                    when(
                        state.map(|s| {
                            s.terminal.session_count() > 1
                                && desktop_shortcuts_ui::keys(s)
                                    .chords(Shortcut::TerminalNextTab)
                                    .next()
                                    .is_some()
                        }),
                        move || {
                            row().class("terminal-menu-hint").fill((
                                text().content(i18n::bind("Switch tabs")),
                                text()
                                    .class("terminal-menu-shortcut")
                                    .content(state.map(|s| {
                                        let keys = desktop_shortcuts_ui::keys(s);
                                        keys.chords(Shortcut::TerminalNextTab)
                                            .next()
                                            .map(|chord| keys.preset.display(chord))
                                            .unwrap_or_default()
                                    })),
                            ))
                        },
                    ),
                )),
        ))
    })
}

pub(crate) fn dialogs(ui: Ui) -> impl Widget {
    let state = ui.state;
    each(state.map(|s| match &s.dialog {
        Some(Dialog::TerminalRename { id }) => vec![*id],
        _ => Vec::new(),
    }))
    .key(|id| *id)
    .children(move |item| {
        let id = item.value.get();
        let submit = ui.clone();
        let enter = ui.clone();
        let cancel = ui.clone();
        modal(
            ui.clone(),
            "Rename terminal tab",
            col().class("field").fill((
                text().class("field-label").content(i18n::bind("Tab name")),
                input()
                    .class("terminal-tab-name")
                    .name(i18n::bind("Tab name"))
                    .value(state.map(|s| s.terminal.rename_draft.clone()))
                    .on(value_changed, move |event| {
                        if let Event::ValueChanged { value, .. } = event {
                            state.revise(|s| {
                                s.terminal.rename_draft = value;
                                s.dialog_error.clear();
                            });
                        }
                    })
                    .on(commit, move |_| enter.terminal_save_name(id)),
            )),
            (
                btn("Cancel", move || cancel.close_dialog()),
                btn("Rename", move || submit.terminal_save_name(id))
                    .class("button primary")
                    .enabled(state.map(|s| !s.terminal.rename_draft.trim().is_empty())),
            ),
        )
    })
}
