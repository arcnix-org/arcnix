use crate::*;

pub(crate) fn dialog(ui: Ui) -> impl Widget {
    let read = ui.clone();
    let write = ui.clone();
    #[cfg(windows)]
    let warning = terminals::check_local_terminal(&local_desktop::Target::Native)
        .err()
        .map(|error| error.to_string());
    #[cfg(not(windows))]
    let warning: Option<String> = None;

    let modes = (
        btn("Read-only mode", move || {
            read.close_dialog();
            read.enter_local_desktop(local_desktop::Target::ReadOnlyHost);
        })
        .class("button primary"),
        btn("Read-write mode", move || {
            write.close_dialog();
            write.enter_local_desktop(local_desktop::Target::Native);
        }),
    );
    let intro = col().class("local-demo-intro").fill((
        row().class("local-demo-heading").fill((
            icons::glyph(Icon::Monitor),
            text().content(i18n::bind("Your computer, in Arcnix")),
        )),
        text().content(i18n::bind("Explore a limited desktop on this computer using your current account. No SSH connection is needed.")),
        col().class("local-demo-advice").fill((
            text().class("local-demo-heading").content(i18n::bind("Read-only is recommended")),
            text().content(i18n::bind("Browse files without changing them. Read-write mode also lets you edit real files and run terminal commands.")),
        )),
        warning.map(|message| text().class("subtle").content(i18n::bind(message))),
    ));
    modal(ui, "Try the local desktop", intro, modes)
}

/// Choose an installed shell to open in the read-write local desktop.
pub(crate) fn terminal_dialog(ui: Ui) -> impl Widget {
    let state = ui.state;
    let warning = terminals::check_local_terminal(&local_desktop::Target::Native)
        .err()
        .map(|error| error.to_string());
    let supported = warning.is_none();
    let cancel = ui.clone();
    let list = ui.clone();
    let body = col().class("local-terminal-intro").fill((
        text().content(i18n::bind(
            "Choose a shell to run on this computer. It opens in the read-write local desktop, where Files can also change your files.",
        )),
        warning.map(|message| text().class("subtle").content(i18n::bind(message))),
        when(
            state.map(move |s| supported && s.local_shells.is_empty()),
            || text().class("subtle").content(i18n::bind("No shells were found on this computer.")),
        ),
        col()
            .class("local-terminal-shells")
            .name(i18n::bind("Shells"))
            .fill(
                each(state.map(|s| s.local_shells.clone()).with_partial_eq())
                    .key(|shell| shell.id.clone())
                    .children(move |item| {
                        let shell = item.value;
                        let open = list.clone();
                        sapid::button()
                            .class("local-terminal-shell")
                            .name(i18n::bind(shell.map(|shell| shell.name.clone())))
                            .label("")
                            .enabled(state.map(move |s| supported && !s.system_task_running))
                            .fill((
                                row().class("local-terminal-shell-title").fill((
                                    text()
                                        .class("local-terminal-shell-name")
                                        .content(i18n::bind(shell.map(|shell| shell.name.clone()))),
                                    when(shell.map(|shell| shell.default), || {
                                        text()
                                            .class("local-terminal-shell-default")
                                            .content(i18n::bind("Default"))
                                    }),
                                )),
                                text()
                                    .class("local-terminal-shell-path subtle")
                                    .content(shell.map(|shell| shell.program.display().to_string())),
                            ))
                            .on_press(move || {
                                let id = shell.get().id;
                                open.close_dialog();
                                open.open_local_terminal(id);
                            })
                    }),
            ),
    ));
    modal(
        ui,
        "Local terminal",
        body,
        btn("Cancel", move || cancel.close_dialog()),
    )
}
