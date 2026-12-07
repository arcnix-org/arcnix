use std::sync::atomic::AtomicU64;

use crate::*;

pub(crate) fn select<T, L, O, R, W>(
    ui: &Ui,
    desktop: bool,
    title: &'static str,
    options: O,
    read: R,
    enabled: fn(&State) -> bool,
    write: W,
) -> impl Widget + use<T, L, O, R, W>
where
    T: Clone + PartialEq + 'static,
    L: Into<String>,
    O: IntoIterator<Item = (T, L)>,
    R: Fn(&State) -> T + 'static,
    W: Fn(&Ui, T) + 'static,
{
    select_control(
        ui,
        desktop,
        (title, ControlStyle::Automatic),
        options,
        read,
        enabled,
        write,
    )
}

pub(crate) enum ControlStyle {
    Automatic,
    Dropdown,
}

pub(crate) fn select_control<T, L, O, R, W>(
    ui: &Ui,
    desktop: bool,
    (title, style): (&'static str, ControlStyle),
    options: O,
    read: R,
    enabled: fn(&State) -> bool,
    write: W,
) -> impl Widget + use<T, L, O, R, W>
where
    T: Clone + PartialEq + 'static,
    L: Into<String>,
    O: IntoIterator<Item = (T, L)>,
    R: Fn(&State) -> T + 'static,
    W: Fn(&Ui, T) + 'static,
{
    let ui = ui.clone();
    let state = ui.state;
    let options = Rc::new(
        options
            .into_iter()
            .map(|(value, label)| (value, label.into()))
            .collect::<Vec<_>>(),
    );
    let slug = title.to_ascii_lowercase().replace(' ', "-");
    // A settings window and an app dialog can mount identically titled controls together.
    static NEXT_CONTROL_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_CONTROL_ID.fetch_add(1, Ordering::Relaxed);
    let key = format!("setting-{id}");
    let values = options.clone();
    let position = move |s: &State| {
        let current = read(s);
        values.iter().position(|(value, _)| *value == current)
    };
    let values = options.clone();
    let apply = move |key: String| {
        if let Ok(index) = key.parse::<usize>()
            && let Some((value, _)) = values.get(index)
            && state.with(enabled)
        {
            write(&ui, value.clone());
        }
    };

    if matches!(style, ControlStyle::Automatic) && (1..=3).contains(&options.len()) {
        let label = i18n::bind_in(desktop, title);
        let selected = state
            .map(move |s| {
                position(s)
                    .map(|index| index.to_string())
                    .unwrap_or_default()
            })
            .with_partial_eq();
        return row().class("settings-segment-field").fill(
            sapid::segmented_control(key)
                .class(format!("settings-segmented setting-{slug}"))
                .with_item_borders(false)
                .label(label)
                .segments(options.iter().enumerate().map(|(index, (_, label))| {
                    sapid::segment(index.to_string()).label(i18n::bind_in(desktop, label.clone()))
                }))
                .value(selected)
                .enabled(state.map(enabled))
                .on_value_change(apply),
        );
    }

    let apply = Rc::new(apply);
    let selected = state
        .map(move |s| position(s).map(|index| index.to_string()))
        .with_partial_eq();
    let presentation = state
        .map(move |s| {
            vec![if desktop {
                (
                    desktop_system_settings::language(s),
                    desktop_appearance_ui::dark(s),
                )
            } else {
                (
                    s.config.settings.language,
                    s.config.settings.theme.is_dark(s.system_dark),
                )
            }]
        })
        .with_partial_eq();
    row().class("settings-select-field").fill(
        each(presentation)
            .key(|(language, dark)| *language as u8 * 2 + u8::from(*dark))
            .children(move |item| {
                let (language, dark) = item.value.get();
                let apply = apply.clone();
                sapid::select(key.clone())
                    .theme(if dark {
                        sapid::Theme::dark()
                    } else {
                        sapid::Theme::light()
                    })
                    .class(format!("settings-select setting-{slug}"))
                    .name(i18n::translate_for(title, language))
                    .placeholder(i18n::translate_for("Custom", language))
                    .options(options.iter().enumerate().map(|(i, (_, label))| {
                        sapid::select_option(i.to_string(), i18n::translate_for(label, language))
                    }))
                    .value(selected)
                    .enabled(state.map(enabled))
                    .on_value_change(move |key| {
                        if let Some(key) = key {
                            apply(key);
                        }
                    })
            }),
    )
}

pub(crate) fn restore_button(
    desktop: bool,
    label: impl Into<Vary<String>>,
    restore: impl FnMut() + 'static,
) -> sapid::Button {
    sapid::button()
        .class("icon-button settings-restore")
        .name(i18n::bind_in(desktop, label))
        .fill(icons::glyph(Icon::RestoreDefaults))
        .on_press(restore)
}

pub(crate) fn card(body: impl IntoChildren) -> impl Widget {
    col().class("desktop-settings-card").fill(body)
}

pub(crate) fn section_heading(
    title: &'static str,
    desktop: bool,
    actions: impl IntoChildren,
) -> impl Widget {
    row()
        .class("section-heading settings-card-heading")
        .fill(
            text()
                .class(if desktop {
                    "section-title"
                } else {
                    "settings-section-title"
                })
                .content(i18n::bind_in(desktop, title)),
        )
        .fill(actions)
}

pub(crate) fn restore_local_defaults(
    ui: &Ui,
    desktop: bool,
    label: &'static str,
    restore: fn(&mut AppSettings, AppSettings),
) -> sapid::Button {
    let ui = ui.clone();
    restore_button(desktop, label, move || {
        ui.update_preferences(|settings| restore(settings, AppSettings::default()))
    })
}

pub(crate) fn restore_desktop_defaults(
    ui: &Ui,
    label: &'static str,
    restore: impl Fn(&mut arcnix_core::server_apps::DesktopPreferences) + 'static,
) -> sapid::Button {
    let ui = ui.clone();
    let state = ui.state;
    restore_button(true, label, move || {
        let mut prefs = state.with(server_apps_ui::desired);
        restore(&mut prefs);
        if state.with(|s| server_apps_ui::current(s) != &prefs) {
            ui.queue_desktop_preferences(prefs);
        }
    })
    .enabled(state.map(server_apps_ui::preferences_ready))
}

#[derive(Clone, Default)]
pub(crate) struct SettingsState {
    pub config_diagnostic: Option<String>,
    /// Crash reports from earlier runs, offered until opened or dismissed.
    pub crash_report: Option<crate::crash_reports::Pending>,
    /// Why the offered report didn't open, shown in its notice.
    pub crash_report_error: String,
    pub configuration_backup: crate::configuration_backup_ui::BackupState,
    pub error: String,
    pub log_error: String,
    pub log_export_error: String,
    pub open_log_feedback: String,
    pub log_directory_draft: Option<String>,
    pub transfer_concurrency_draft: Option<String>,
    pub file_association_filter: String,
    pub assistant: crate::assistant_ui::Form,
}

impl Ui {
    fn change_debug_mode(&self, enabled: bool) {
        if self.writable.get() {
            self.update_preferences(|settings| settings.debug_mode = enabled);
        } else {
            // Diagnostics must remain accessible when the saved file cannot be read.
            self.state
                .revise(|s| s.config.settings.debug_mode = enabled);
        }
    }

    pub(crate) fn update_preferences(&self, change: impl FnOnce(&mut AppSettings)) {
        let mut config = self.state.with(|s| s.config.clone());
        let previous_language = config.settings.language;
        let previous_hidden = config.settings.show_hidden_files;
        change(&mut config.settings);
        let result = if self.writable.get() {
            self.store.save(&config)
        } else {
            Err(anyhow::anyhow!(
                "Configuration could not be loaded. Repair it before saving settings."
            ))
        };
        match result {
            Ok(()) => {
                let language = config.settings.language;
                formatting::configure(config.settings.display);
                if language != previous_language {
                    i18n::set_language(language);
                }
                self.state.revise(|s| {
                    let views_changed = s.config.settings.folder_views
                        != config.settings.folder_views
                        || s.config.settings.folder_defaults != config.settings.folder_defaults;
                    if s.config.settings.logging != config.settings.logging {
                        s.settings.open_log_feedback.clear();
                    }
                    s.config = config;
                    s.settings.error.clear();
                    if views_changed || previous_hidden != s.config.settings.show_hidden_files {
                        file_browser::prune_selection(s, false);
                        file_browser::prune_selection(s, true);
                    }
                });
            }
            Err(error) => self.state.revise(|s| {
                s.settings.error = format!("Could not save settings: {error:#}");
            }),
        }
    }

    pub(crate) fn change_language(&self, language: Language) {
        self.update_preferences(|settings| settings.language = language);
    }

    pub(crate) fn change_theme(&self, theme: Theme) {
        self.update_preferences(|settings| settings.theme = theme);
    }

    pub(crate) fn change_hidden_files(&self, show: bool) {
        self.update_preferences(|settings| settings.show_hidden_files = show);
    }

    pub(crate) fn change_resource_interval(&self, seconds: u64) {
        if AppSettings::RESOURCE_INTERVALS.contains(&seconds) {
            self.update_preferences(|settings| settings.resource_interval_seconds = seconds);
        }
    }
}

fn hidden_files_switch(ui: &Ui, desktop: bool) -> sapid::Switch {
    let ui = ui.clone();
    sapid::switch()
        .size(sapid::Size::Small)
        .class("hidden-files-switch")
        .label_position(sapid::SwitchLabelPosition::Before)
        .label(i18n::bind_in(desktop, "Show hidden files"))
        .checked(
            ui.state
                .map(|s| s.config.settings.show_hidden_files)
                .with_partial_eq(),
        )
        .on_checked_change(move |show| ui.change_hidden_files(show))
}
pub(crate) fn restore_files_defaults(ui: &Ui) -> sapid::Button {
    restore_local_defaults(ui, true, "Restore file view defaults", |s, defaults| {
        s.show_hidden_files = defaults.show_hidden_files;
        s.folder_defaults = defaults.folder_defaults;
    })
}

pub(crate) fn files_rows(ui: &Ui) -> impl Widget + use<> {
    let state = ui.state;
    fragment((
        files_view::defaults(ui, true),
        row()
            .class("settings-choices")
            .fill(hidden_files_switch(ui, true)),
        when(state.map(|s| !s.settings.error.is_empty()), move || {
            text()
                .class("dialog-error")
                .content(i18n::desktop::bind(state.map(|s| s.settings.error.clone())))
        }),
    ))
}

fn section(
    ui: &Ui,
    category: navigation::SettingsSection,
    title: &'static str,
    description: &'static str,
    restore: sapid::Button,
    controls: impl IntoChildren + 'static,
) -> impl Widget {
    panel_with_action(
        ui,
        category,
        title,
        None,
        (crate::help_ui::tip(title, description), restore),
        row().class("choice-list settings-choices").fill(controls),
    )
}

fn language_and_theme(ui: &Ui) -> impl Widget + use<> {
    let language = select_control(
        ui,
        false,
        ("Language", ControlStyle::Dropdown),
        [
            (Language::English, "English"),
            (Language::SimplifiedChinese, "简体中文"),
        ],
        |s| s.config.settings.language,
        |_| true,
        Ui::change_language,
    );
    let theme = select(
        ui,
        false,
        "Theme",
        [
            (Theme::System, "Follow system"),
            (Theme::Dark, "Dark"),
            (Theme::Light, "Light"),
        ],
        |s| s.config.settings.theme,
        |_| true,
        Ui::change_theme,
    );
    fn setting(
        title: &'static str,
        help: &'static str,
        control: impl Widget + 'static,
    ) -> impl Widget {
        row().class("preference-select-row preference-item").fill((
            row().class("preference-label-help").fill((
                text().content(i18n::bind(title)),
                crate::help_ui::tip(title, help),
            )),
            control,
        ))
    }
    panel_with_action(
        ui,
        navigation::SettingsSection::General,
        "Language & Theme",
        None,
        restore_local_defaults(
            ui,
            false,
            "Restore default language and theme",
            |s, defaults| {
                s.language = defaults.language;
                s.theme = defaults.theme;
            },
        ),
        col().class("preferences-stack").fill((
            setting(
                "Language",
                "Choose the language used throughout the application.",
                language,
            ),
            setting("Theme", "Choose a color theme.", theme),
        )),
    )
}

pub(crate) fn page(ui: Ui) -> impl Widget {
    let state = ui.state;
    let debug = ui.clone();
    let restore_diagnostics = ui.clone();
    let writable = ui.writable;
    col().class("settings-page").fill((
        feedback(
            &ui,
            |s| s.settings.error.clone(),
            "software-error settings-error",
        ),
        col().class("settings-sections").fill((
            language_and_theme(&ui),
            section(
                &ui,
                navigation::SettingsSection::General,
                "Diagnostics",
                "Show technical details when configuration settings are repaired or cannot be loaded.",
                restore_button(false, "Turn off diagnostics", move || restore_diagnostics.change_debug_mode(false)),
                sapid::switch()
                    .size(sapid::Size::Small)
                    .label_position(sapid::SwitchLabelPosition::Before)
                    .label(i18n::bind("Debug mode"))
                    .checked(state.map(|s| s.config.settings.debug_mode).with_partial_eq())
                    .on_checked_change(move |enabled| debug.change_debug_mode(enabled)),
            ),
        )).fill((
            preferences_ui::connection(ui.clone()),
            section(
                &ui,
                navigation::SettingsSection::Files,
                "Hidden files",
                "Show hidden items across all folders, including dotfiles and local Windows items with the Hidden attribute.",
                restore_local_defaults(&ui, false, "Restore hidden file defaults", |s, defaults| {
                    s.show_hidden_files = defaults.show_hidden_files
                }),
                hidden_files_switch(&ui, false),
            ),
            preferences_ui::display(ui.clone()),
            preferences_ui::transfers(ui.clone()),
            section(
                &ui,
                navigation::SettingsSection::Monitoring,
                "Resource refresh interval",
                "Default resource refresh interval for server desktops.",
                restore_local_defaults(&ui, false, "Restore default refresh interval", |s, defaults| {
                    s.resource_interval_seconds = defaults.resource_interval_seconds
                }),
                select(
                    &ui,
                    false,
                    "Resource refresh interval",
                    AppSettings::RESOURCE_INTERVALS.map(|n| (n, format!("Every {n} seconds"))),
                    |s| s.config.settings.resource_interval_seconds,
                    |_| true,
                    Ui::change_resource_interval,
                ),
            ),
            crate::assistant_ui::panel(ui.clone()),
            preferences_ui::logging(ui.clone()),
            panel(
                &ui,
                navigation::SettingsSection::About,
                "Application",
                about(ui.clone(), false),
            ),
            updates_ui::panel(ui.clone()),
            crate::configuration_backup_ui::panel(ui.clone()),
        )),
        when(
            state.map(move |s| {
                !writable.get() && !matches!(
                    s.settings_section,
                    navigation::SettingsSection::About | navigation::SettingsSection::Updates
                )
            }),
            move || {
                text()
                    .class("subtle settings-footer")
                    .content(i18n::bind("Settings are read-only. Restore a configuration backup to save changes."))
            },
        ),
    ))
}
pub(crate) fn about(ui: Ui, desktop: bool) -> impl Widget {
    let website_ui = ui.clone();
    let action = |name| {
        if desktop {
            i18n::desktop::text_action(name, Icon::Go)
        } else {
            text_action(name, Icon::Go)
        }
    };
    col().class("desktop-settings-pane about-details").fill((
        row().class("about-product").fill((
            text().class("brand-icon").content(""),
            col().class("about-identity").fill((
                text().class("about-name").content("Arcnix"),
                text()
                    .class("subtle settings-copyable")
                    .content(i18n::bind_in(
                        desktop,
                        concat!("Version ", env!("CARGO_PKG_VERSION")),
                    )),
            )),
        )),
        text().class("subtle").content(i18n::bind_in(
            desktop,
            concat!("License ", env!("CARGO_PKG_LICENSE")),
        )),
        row().class("about-links").fill((
            action("Official website · arcnix.org").on_press(move || {
                if let Err(error) = open_url(env!("CARGO_PKG_HOMEPAGE")) {
                    website_ui.error(error.to_string());
                }
            }),
            action("Project on GitHub").on_press(move || {
                if let Err(error) = open_url(env!("CARGO_PKG_REPOSITORY")) {
                    ui.error(error.to_string());
                }
            }),
        )),
    ))
}
pub(crate) fn feedback(
    ui: &Ui,
    read: fn(&State) -> String,
    class: &'static str,
) -> impl Widget + use<> {
    let state = ui.state;
    when(state.map(move |s| !read(s).trim().is_empty()), move || {
        text().class(class).content(i18n::bind(state.map(read)))
    })
}
pub(crate) fn panel<B: Widget + 'static>(
    ui: &Ui,
    category: navigation::SettingsSection,
    title: &'static str,
    body: B,
) -> impl Widget + use<B> {
    panel_with_action(ui, category, title, None, (), body)
}

pub(crate) fn panel_with_action<B: Widget + 'static, R: IntoChildren>(
    ui: &Ui,
    category: navigation::SettingsSection,
    title: &'static str,
    description: Option<&'static str>,
    action: R,
    body: B,
) -> impl Widget + use<B, R> {
    col()
        .class(ui.state.map(move |s| {
            if s.settings_section == category {
                "settings-section"
            } else {
                "hidden"
            }
            .to_owned()
        }))
        .fill((
            section_heading(title, false, action),
            description.map(|copy| text().class("subtle").content(i18n::bind(copy))),
            col().class("settings-card").fill(body),
        ))
}
