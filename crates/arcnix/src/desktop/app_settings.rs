use arcnix_core::desktop::server_apps::{
    CursorStyle, DesktopAppSettings, EditorTheme, NewTabPosition, TabWidth, TerminalFont,
    TerminalPalette,
};

use crate::*;

fn choice<T: Copy + PartialEq + 'static, L: Into<String> + 'static>(
    ui: &Ui,
    label: &'static str,
    options: Vec<(T, L)>,
    read: fn(&DesktopAppSettings) -> T,
    write: fn(&mut DesktopAppSettings, T),
) -> impl Widget + use<T, L> {
    row().class("desktop-setting-row").fill((
        text()
            .class("desktop-setting-label")
            .content(i18n::desktop::bind(label)),
        settings::select(
            ui,
            true,
            label,
            options,
            move |s| read(&server_apps_ui::current(s).app_settings),
            server_apps_ui::preferences_ready,
            move |ui, value| {
                let mut prefs = ui.state.with(server_apps_ui::desired);
                write(&mut prefs.app_settings, value);
                ui.queue_desktop_preferences(prefs);
            },
        ),
    ))
}

fn default_terminal_profile(ui: &Ui) -> impl Widget {
    let ui = ui.clone();
    each(
        ui.state
            .map(|s| {
                terminal::windows_profiles(s)
                    .into_iter()
                    .collect::<Vec<_>>()
            })
            .with_partial_eq(),
    )
    .key(|profiles| profiles.clone())
    .children(move |item| {
        let profiles = item.value.get();
        let options = std::iter::once((None, "System default")).chain(
            profiles
                .iter()
                .map(|profile| (Some(*profile), profile.name())),
        );
        row().class("desktop-setting-row").fill((
            col().class("terminal-profile-label").fill((
                text()
                    .class("desktop-setting-label")
                    .content(i18n::desktop::bind("Default profile")),
                text().class("subtle").content(i18n::desktop::bind(
                    "Shell used when opening a new terminal tab.",
                )),
            )),
            settings::select_control(
                &ui,
                true,
                ("Default profile", settings::ControlStyle::Dropdown),
                options.collect::<Vec<_>>(),
                move |s| {
                    server_apps_ui::current(s)
                        .app_settings
                        .terminal
                        .default_profile
                        .filter(|profile| profiles.contains(profile))
                },
                server_apps_ui::preferences_ready,
                |ui, profile| {
                    let mut prefs = ui.state.with(server_apps_ui::desired);
                    prefs.app_settings.terminal.default_profile = profile;
                    ui.queue_desktop_preferences(prefs);
                },
            ),
        ))
    })
}

fn font_sizes() -> Vec<(u8, String)> {
    DesktopAppSettings::FONT_SIZES
        .map(|size| (size, format!("{size} px")))
        .to_vec()
}

fn on_off() -> Vec<(bool, &'static str)> {
    vec![(true, "On"), (false, "Off")]
}

pub(crate) fn toggle(ui: &Ui, page: WorkspacePage) {
    let focus = ui.state.revise(|s| {
        let closed = !s.workbench.settings_drawers.insert(page);
        if closed {
            s.workbench.settings_drawers.remove(&page);
        }
        if page.base() == WorkspacePage::Terminal {
            s.terminal.menu = None;
            if closed {
                return s
                    .terminal
                    .groups
                    .selected(page.tab_window().unwrap_or_default());
            }
        }
        None
    });
    if let Some(id) = focus {
        ui.terminal_ui_command(id, "focus");
    }
}

pub(crate) fn drawer(ui: &Ui, page: WorkspacePage) -> impl Widget + use<> {
    let (title, dismiss, rows) = match page.base() {
        WorkspacePage::Files(_) => (
            "Files settings",
            "Close Files settings",
            fragment(settings::files_rows(ui)),
        ),
        WorkspacePage::Editor => (
            "Code Editor settings",
            "Close Code Editor settings",
            fragment((
                choice(
                    ui,
                    "Editor theme",
                    vec![
                        (EditorTheme::Desktop, "Follow desktop"),
                        (EditorTheme::Paper, "Paper"),
                        (EditorTheme::Midnight, "Midnight"),
                        (EditorTheme::Forest, "Forest"),
                        (EditorTheme::Solarized, "Solarized"),
                        (EditorTheme::Contrast, "High contrast"),
                    ],
                    |p| p.editor.theme,
                    |p, v| p.editor.theme = v,
                ),
                choice(
                    ui,
                    "Font family",
                    vec![
                        (TerminalFont::Automatic, "Default"),
                        (TerminalFont::System, "System monospace"),
                        (TerminalFont::Consolas, "Consolas"),
                        (TerminalFont::Menlo, "Menlo"),
                    ],
                    |p| p.editor.font_family,
                    |p, v| p.editor.font_family = v,
                ),
                choice(
                    ui,
                    "Font size",
                    font_sizes(),
                    |p| p.editor.font_size,
                    |p, v| p.editor.font_size = v,
                ),
                choice(
                    ui,
                    "Line numbers",
                    on_off(),
                    |p| p.editor.line_numbers,
                    |p, v| p.editor.line_numbers = v,
                ),
                choice(
                    ui,
                    "Tab width",
                    vec![
                        (TabWidth::Two, "2"),
                        (TabWidth::Four, "4"),
                        (TabWidth::Eight, "8"),
                    ],
                    |p| p.editor.tab_width,
                    |p, v| p.editor.tab_width = v,
                ),
                choice(
                    ui,
                    "Automatic indentation",
                    on_off(),
                    |p| p.editor.auto_indent,
                    |p, v| p.editor.auto_indent = v,
                ),
                choice(
                    ui,
                    "Highlight current line",
                    on_off(),
                    |p| p.editor.active_line,
                    |p, v| p.editor.active_line = v,
                ),
                choice(
                    ui,
                    "Breadcrumbs",
                    on_off(),
                    |p| p.editor.breadcrumbs,
                    |p, v| p.editor.breadcrumbs = v,
                ),
            )),
        ),
        WorkspacePage::Player => (
            "Player settings",
            "Close Player settings",
            fragment((
                choice(
                    ui,
                    "Default volume",
                    (0..=10).map(|n| (n * 10, format!("{}%", n * 10))).collect(),
                    |p| p.player.volume,
                    |p, v| p.player.volume = v,
                ),
                choice(
                    ui,
                    "Playback speed",
                    DesktopAppSettings::SPEEDS
                        .map(|n| (n, format!("{}×", n as f32 / 100.0)))
                        .to_vec(),
                    |p| p.player.speed,
                    |p, v| p.player.speed = v,
                ),
            )),
        ),
        WorkspacePage::Terminal => (
            "Terminal settings",
            "Close terminal settings",
            fragment((
                default_terminal_profile(ui),
                choice(
                    ui,
                    "Command suggestions",
                    on_off(),
                    |p| p.terminal.suggestions,
                    |p, v| p.terminal.suggestions = v,
                ),
                text().class("subtle").content(i18n::desktop::bind(
                    "Press → to accept a suggestion. History stays in this tab until it closes.",
                )),
                choice(
                    ui,
                    "Color scheme",
                    vec![
                        (Theme::System, "Follow system"),
                        (Theme::Light, "Light"),
                        (Theme::Dark, "Dark"),
                    ],
                    |p| p.terminal.theme,
                    |p, v| p.terminal.theme = v,
                ),
                choice(
                    ui,
                    "Terminal palette",
                    vec![
                        (TerminalPalette::Arcnix, "Arcnix"),
                        (TerminalPalette::Solarized, "Solarized"),
                    ],
                    |p| p.terminal.palette,
                    |p, v| p.terminal.palette = v,
                ),
                choice(
                    ui,
                    "Font size",
                    font_sizes(),
                    |p| p.terminal.font_size,
                    |p, v| p.terminal.font_size = v,
                ),
                choice(
                    ui,
                    "Font family",
                    vec![
                        (TerminalFont::Automatic, "Default"),
                        (TerminalFont::System, "System monospace"),
                        (TerminalFont::Consolas, "Consolas"),
                        (TerminalFont::Menlo, "Menlo"),
                    ],
                    |p| p.terminal.font_family,
                    |p, v| p.terminal.font_family = v,
                ),
                choice(
                    ui,
                    "Cursor style",
                    vec![
                        (CursorStyle::Block, "Block"),
                        (CursorStyle::Bar, "Bar"),
                        (CursorStyle::Underline, "Underline"),
                    ],
                    |p| p.terminal.cursor_style,
                    |p, v| p.terminal.cursor_style = v,
                ),
                choice(
                    ui,
                    "Blink cursor",
                    on_off(),
                    |p| p.terminal.cursor_blink,
                    |p, v| p.terminal.cursor_blink = v,
                ),
                choice(
                    ui,
                    "New tab position",
                    vec![
                        (NewTabPosition::End, "At the end"),
                        (NewTabPosition::AfterCurrent, "After current tab"),
                    ],
                    |p| p.terminal.new_tab_position,
                    |p, v| p.terminal.new_tab_position = v,
                ),
            )),
        ),
        _ => return fragment(()),
    };
    let close = ui.clone();
    let restore = match page.base() {
        WorkspacePage::Files(_) => Some(settings::restore_files_defaults(ui)),
        WorkspacePage::Editor => Some(settings::restore_desktop_defaults(
            ui,
            "Restore editor defaults",
            |prefs| prefs.app_settings.editor = Default::default(),
        )),
        WorkspacePage::Terminal => Some(settings::restore_desktop_defaults(
            ui,
            "Restore terminal defaults",
            |prefs| prefs.app_settings.terminal = Default::default(),
        )),
        _ => None,
    };
    fragment(
        col()
            .role(Role::Group)
            .name(i18n::desktop::bind(title))
            .class(ui.state.map(move |s| {
                if s.workbench.settings_drawers.contains(&page) {
                    "app-settings-drawer settings-surface open"
                } else {
                    "app-settings-drawer settings-surface"
                }
                .to_owned()
            }))
            .fill((
                row().class("app-settings-heading").fill((
                    text()
                        .class("section-title")
                        .content(i18n::desktop::bind(title)),
                    restore,
                    i18n::desktop::close_action(dismiss)
                        .class("icon-button app-settings-dismiss")
                        .on_press(move || toggle(&close, page)),
                )),
                col().class("app-settings-rows").fill(rows),
            )),
    )
}
