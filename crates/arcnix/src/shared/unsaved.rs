use crate::*;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CloseTarget {
    Tab(u64),
    Window(u32),
}

impl CloseTarget {
    pub(crate) fn tabs<'a>(&'a self, groups: &'a window_tabs::Groups) -> &'a [u64] {
        match self {
            Self::Tab(id) => std::slice::from_ref(id),
            Self::Window(window) => groups.tabs(*window),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Target {
    Office(CloseTarget),
    Code(CloseTarget),
    Transfer,
}

impl Target {
    fn files(self, s: &State) -> Vec<(u64, String)> {
        match self {
            Self::Office(target) => office_reader::dirty_files(s, target),
            Self::Code(target) => code_editor::dirty_files(s, target),
            Self::Transfer => code_editor::transfer_files(s),
        }
    }

    pub(crate) fn needs_confirmation(self, ui: &Ui, approved: &[u64]) -> bool {
        // A different tab may have become dirty while the prompt was open.
        if ui
            .state
            .with(|s| self.files(s).iter().any(|(id, _)| !approved.contains(id)))
        {
            ui.open_dialog(Dialog::ConfirmDiscard(self));
            return true;
        }
        false
    }

    fn discard(self, ui: &Ui, approved: &[u64]) {
        if !ui
            .state
            .with(|s| s.dialog == Some(Dialog::ConfirmDiscard(self)))
        {
            return;
        }
        // Dismissing a transfer prompt restores its editor, so discard it directly.
        if self != Self::Transfer {
            ui.close_dialog();
            if ui.state.with(|s| s.dialog.is_some()) {
                return;
            }
        }
        match self {
            Self::Office(target) => office_reader::close_unless_blocked(ui, target, approved),
            Self::Code(target) => code_editor::close_unless_blocked(ui, target, approved),
            Self::Transfer => code_editor::discard_transfer(ui),
        }
    }
}

pub(crate) fn confirm_close_dialog(ui: Ui) -> impl Widget {
    let state = ui.state;
    each(state.map(|s| match s.dialog {
        Some(Dialog::ConfirmDiscard(target)) => vec![target],
        _ => Vec::new(),
    }))
    .key(|target| *target)
    .children(move |item| {
        let target = item.value.get();
        let ui = ui.clone();
        widget(move |scope| {
            let files = state.with(|s| target.files(s));
            let (dirty, paths): (Vec<_>, Vec<_>) = files.into_iter().unzip();
            let desktop = target != Target::Transfer;
            let title = if dirty.len() > 1 {
                "Discard unsaved changes in these files?"
            } else {
                "Discard unsaved changes?"
            };
            let keep = ui.clone();
            let discard = ui.clone();
            let focus = scope.cage(None);
            modal(
                ui.clone(),
                title,
                text()
                    .class("unsaved-paths settings-copyable")
                    .selectable(true)
                    .content(paths.join("\n")),
                (
                    sapid::button()
                        .class("button")
                        .label(i18n::bind_in(desktop, "Keep editing"))
                        .on_press(move || keep.close_dialog())
                        .node_ref(focus),
                    sapid::button()
                        .class("button danger")
                        .label(i18n::bind_in(desktop, "Discard changes"))
                        .on_press(move || target.discard(&discard, &dirty)),
                ),
            )
            .show_in(scope)?;
            if let Some(button) = focus.get() {
                scope.action(glory::render::Action::Focus(button))?;
            }
            Ok(())
        })
    })
}
