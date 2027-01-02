use arcnix_core::desktop::desktop_customization::{Appearance, Wallpaper};
use arcnix_core::desktop::desktop_theme::{
    ColorRole, CustomTheme, IconFamily, IconStyle, Overrides, Preset, Rgb, Theme as DesktopTheme,
};

use crate::desktop_customization_ui::{settings_row, update};
use crate::i18n::desktop as i18n;
use crate::*;

fn selected(s: &State) -> CustomTheme {
    let prefs = server_apps_ui::current(s);
    prefs.appearance.theme_settings(prefs.theme)
}

pub(crate) fn theme(s: &State) -> DesktopTheme {
    selected(s).resolve()
}

fn client_dark(s: &State) -> bool {
    s.config.settings.theme.is_dark(s.system_dark)
}

pub(crate) fn dark(s: &State) -> bool {
    theme(s).mode.is_dark(client_dark(s))
}

pub(crate) fn background(s: &State) -> Wallpaper {
    let theme = theme(s);
    theme.background(theme.mode.is_dark(client_dark(s))).clone()
}

pub(crate) fn palette_variables(s: &State, theme: &DesktopTheme) -> Vec<(&'static str, String)> {
    use ColorRole::{Background, Border, MutedText, Surface, Text};
    let dark = theme.mode.is_dark(client_dark(s));
    let mut vars = std::collections::BTreeMap::new();
    if theme.has_palette(dark) {
        let palette = theme.palette(dark);
        for (role, color) in &palette {
            vars.insert(role.variable(), *color);
        }
        let fill = theme.accent_fill(dark);
        vars.extend([
            ("--raised", palette[&Surface].mix(palette[&Text], 7)),
            ("--accent-fill", fill),
            (
                "--on-accent",
                fill.contrasting_label(palette[&Surface], palette[&Text]),
            ),
            ("--accent-bg", palette[&Background].mix(fill, 20)),
            ("--line-hover", palette[&Border].mix(palette[&Text], 22)),
            ("--faint", palette[&MutedText]),
            ("--desktop-ink", palette[&Text]),
            ("--desktop-active", fill),
        ]);
    }
    vars.into_iter()
        .map(|(key, value)| (key, value.to_string()))
        .collect()
}

pub(crate) fn variables(s: &State) -> String {
    let theme = theme(s);
    let colors = palette_variables(s, &theme);
    serde_json::json!({"epoch": s.epoch, "icons": theme.icons.slug(), "iconFamily": theme.icon_family.slug(), "colors": colors}).to_string()
}

pub(crate) fn choices_ready(s: &State) -> bool {
    server_apps_ui::preferences_ready(s)
}

fn edit(ui: &Ui, change: impl FnOnce(&mut Appearance)) {
    let legacy_mode = ui.state.with(|s| server_apps_ui::current(s).theme);
    update(ui, |prefs| {
        prefs.edit_theme_settings(legacy_mode);
        change(prefs);
    });
}

fn select_preset(ui: &Ui, preset: Preset) {
    ui.state
        .revise(|s| s.server_apps.wallpapers.selecting = None);
    update(ui, |prefs| prefs.apply_theme_preset(preset));
}

pub(crate) fn set_background(ui: &Ui, wallpaper: Option<Wallpaper>) {
    ui.state
        .revise(|s| s.server_apps.wallpapers.selecting = None);
    edit(ui, |prefs| {
        prefs.wallpaper = wallpaper;
        prefs.overrides.wallpaper = None;
        prefs.overrides.light.wallpaper = None;
        prefs.overrides.dark.wallpaper = None;
    });
}

fn set_accent(ui: &Ui, color: Rgb) {
    edit(ui, |prefs| {
        let overrides = &mut prefs.overrides;
        overrides.accent = Some(color);
        overrides.light.accent = None;
        overrides.dark.accent = None;
        overrides.colors.remove(&ColorRole::Accent);
        overrides.light.colors.remove(&ColorRole::Accent);
        overrides.dark.colors.remove(&ColorRole::Accent);
    });
}

fn accent_color(s: &State) -> Rgb {
    let theme = theme(s);
    let dark = theme.mode.is_dark(client_dark(s));
    theme.accent_fill(dark)
}

fn accent_swatch(Rgb([red, green, blue]): Rgb) -> glory::style::Style {
    glory::style::Style::new().background(glory::style::Color(red, green, blue, 255))
}

const PRESET_ACCENTS: [Rgb; 36] = [
    Rgb([0x3b, 0x7a, 0xd3]),
    Rgb([0x00, 0x73, 0xe5]),
    Rgb([0x00, 0x63, 0xb1]),
    Rgb([0x2d, 0x7d, 0x9a]),
    Rgb([0x00, 0x99, 0xbc]),
    Rgb([0x00, 0xb7, 0xc3]),
    Rgb([0x30, 0x82, 0x80]),
    Rgb([0x24, 0x96, 0x88]),
    Rgb([0x00, 0xb2, 0x94]),
    Rgb([0x42, 0x97, 0x50]),
    Rgb([0x60, 0xbc, 0x46]),
    Rgb([0x4b, 0x85, 0x01]),
    Rgb([0xc8, 0x88, 0x00]),
    Rgb([0xff, 0xb9, 0x00]),
    Rgb([0xfe, 0xc6, 0x00]),
    Rgb([0xf9, 0x81, 0x1f]),
    Rgb([0xe9, 0x54, 0x20]),
    Rgb([0xca, 0x50, 0x10]),
    Rgb([0xbf, 0x47, 0x49]),
    Rgb([0xda, 0x34, 0x50]),
    Rgb([0xff, 0x51, 0x53]),
    Rgb([0xef, 0x69, 0x50]),
    Rgb([0xf6, 0x4e, 0x9e]),
    Rgb([0xc3, 0x00, 0x52]),
    Rgb([0xb3, 0x4c, 0xb3]),
    Rgb([0x9a, 0x00, 0x89]),
    Rgb([0x74, 0x4d, 0xa9]),
    Rgb([0x8b, 0x66, 0xcb]),
    Rgb([0x77, 0x64, 0xd8]),
    Rgb([0x8e, 0x8c, 0xd8]),
    Rgb([0x68, 0x76, 0x8a]),
    Rgb([0x51, 0x5c, 0x6b]),
    Rgb([0x65, 0x7b, 0x69]),
    Rgb([0x56, 0x7c, 0x73]),
    Rgb([0xb3, 0x91, 0x69]),
    Rgb([0x7e, 0x73, 0x5f]),
];

fn accent_choices(ui: Ui) -> impl Widget {
    let state = ui.state;
    let ready = state.map(choices_ready);
    row()
        .class("theme-accent-options")
        .role(Role::Group)
        .name(i18n::bind("Accent color"))
        .fill(fragment(
            PRESET_ACCENTS
                .into_iter()
                .map(|color| {
                    let ui = ui.clone();
                    sapid::button()
                        .class("button theme-accent-choice")
                        .name(color.to_string())
                        .pressed(state.map(move |s| accent_color(s) == color))
                        .enabled(ready)
                        .fill(
                            text()
                                .class("theme-color-swatch")
                                .style(accent_swatch(color)),
                        )
                        .on_press(move || set_accent(&ui, color))
                })
                .collect::<Vec<_>>(),
        ))
}

fn accent_controls(ui: Ui) -> impl Widget {
    let state = ui.state;
    let ready = state.map(choices_ready);

    row()
        .class("theme-accent-controls")
        .fill(widget(move |scope| {
            let active = state.map(accent_color).with_partial_eq();
            let draft = scope.cage(active.get().to_string());
            scope.effect(move || {
                let color = active.get();
                draft.revise(|value| *value = color.to_string());
            });
            let ui = ui.clone();
            let apply_color = move |text: String| {
                let current = state.with(accent_color);
                let color = Rgb::parse(&text).unwrap_or(current);
                draft.revise(|value| *value = color.to_string());
                if state.with(choices_ready) && color != current {
                    set_accent(&ui, color);
                }
            };
            let on_blur = apply_color.clone();
            let on_pick = apply_color.clone();
            // Wry upgrades the left section to an HTML color input in settings-controls.js.
            // Without that script, let Sapid own the swatch and picker.
            let native = state.with(|s| s.native_tick.is_some());
            let editor = sapid::color_input("desktop-accent")
                .unstyled()
                .class("theme-custom-color")
                .name(i18n::bind("Accent color"))
                .value(draft)
                .enabled(ready)
                .show_picker(native)
                .with_preview(native)
                .fix_on_blur(false);
            let editor = if native {
                editor
            } else {
                editor.left_section(
                    input()
                        .class("theme-accent-picker")
                        .name(i18n::bind("Choose accent color"))
                        .value(state.map(|s| accent_color(s).to_string()).with_partial_eq())
                        .enabled(ready)
                        .on(value_changed, move |event| {
                            if let Event::ValueChanged { value, .. } = event {
                                on_pick(value);
                            }
                        }),
                )
            };
            editor
                .on_value_change(move |value| draft.revise(|text| *text = value))
                .on_commit(apply_color)
                .on(glory::render::EventKind::Keyboard, move |event| {
                    if let Event::Keyboard {
                        command: glory::render::KeyboardCommand::Dismiss,
                        ..
                    } = event
                    {
                        draft.revise(|value| *value = state.with(accent_color).to_string());
                    }
                })
                .on(glory::render::EventKind::FocusChanged, move |event| {
                    if matches!(event, Event::FocusChanged(false)) {
                        on_blur(draft.get());
                    }
                })
                .show_in(scope)
        }))
}

fn options<T: Copy + PartialEq + 'static>(
    ui: &Ui,
    title: &'static str,
    options: &[(T, &'static str)],
    read: fn(&DesktopTheme) -> T,
    write: fn(&mut Overrides, T),
) -> impl Widget + use<T> {
    settings::select(
        ui,
        true,
        title,
        options.to_vec(),
        move |s| read(&theme(s)),
        choices_ready,
        move |ui, value| edit(ui, |prefs| write(&mut prefs.overrides, value)),
    )
}

fn thumbnail(preset: Preset) -> impl Widget {
    let theme = preset.theme();
    let preview = |dark| {
        crate::desktop_customization_ui::wallpaper_preview_class(theme.background(dark), dark)
    };
    let (light, dark) = (preview(false), preview(true));
    let split = light != dark;
    let swatch =
        |class: &str| col().class(format!("theme-wallpaper-swatch wallpaper-preview {class}"));
    row().class("theme-thumbnail").fill((
        swatch(light),
        when(split, move || swatch(dark)),
        when(split, || {
            row().class("theme-thumbnail-labels").fill((
                text().content(i18n::bind("Light")),
                text().content(i18n::bind("Dark")),
            ))
        }),
    ))
}

pub(crate) fn controls(ui: Ui) -> impl Widget {
    let state = ui.state;
    let ready = state.map(choices_ready);
    let restore_theme = ui.clone();
    let restore_colors = ui.clone();
    col()
        .class("desktop-settings-pane desktop-appearance")
        .fill((
            col()
                .class("desktop-settings-group")
                .fill(settings::section_heading(
                    "Themes",
                    true,
                    settings::restore_button(true, "Restore default theme", move || {
                        select_preset(&restore_theme, Preset::default());
                    })
                    .enabled(ready),
                ))
                .fill(settings::card(
                    row()
                        .class("theme-preset-grid")
                        .role(Role::Group)
                        .name(i18n::bind("Themes"))
                        .fill(fragment(
                            Preset::ALL
                                .into_iter()
                                .map(|preset| {
                                    let choose = ui.clone();
                                    col().class("theme-preview-choice").fill((
                                        thumbnail(preset),
                                        sapid::button()
                                            .class("button theme-preset-select")
                                            .label(i18n::bind(preset.label()))
                                            .pressed(state.map(move |s| selected(s).base == preset))
                                            .enabled(ready)
                                            .on_press(move || select_preset(&choose, preset)),
                                    ))
                                })
                                .collect::<Vec<_>>(),
                        )),
                )),
            col()
                .class("desktop-settings-group desktop-settings-rows appearance-color-settings")
                .fill(settings::section_heading(
                    "Colors",
                    true,
                    settings::restore_button(true, "Restore theme colors", move || {
                        edit(&restore_colors, |prefs| {
                            let overrides = &mut prefs.overrides;
                            overrides.mode = None;
                            overrides.accent = None;
                            overrides.colors.clear();
                            for style in [&mut overrides.light, &mut overrides.dark] {
                                style.accent = None;
                                style.colors.clear();
                            }
                        });
                    })
                    .enabled(ready),
                ))
                .fill(settings::card((
                    settings_row(
                        "Color scheme",
                        options(
                            &ui,
                            "Color scheme",
                            &[
                                (Theme::System, "Follow app"),
                                (Theme::Light, "Light"),
                                (Theme::Dark, "Dark"),
                            ],
                            |o| o.mode,
                            |o, mode| o.mode = Some(mode),
                        ),
                    ),
                    settings_row("Accent color", accent_controls(ui.clone())),
                    accent_choices(ui.clone()),
                ))),
            icon_controls(ui.clone()),
            crate::desktop_customization_ui::wallpaper_controls(ui),
        ))
}

fn icon_controls(ui: Ui) -> impl Widget {
    let state = ui.state;
    let restore = ui.clone();
    col()
        .class("desktop-settings-group desktop-settings-rows appearance-icon-settings")
        .fill(settings::section_heading(
            "Icons",
            true,
            settings::restore_button(true, "Restore theme icons", move || {
                edit(&restore, |prefs| {
                    prefs.overrides.icon_family = None;
                    prefs.overrides.icons = None;
                });
            })
            .enabled(state.map(choices_ready)),
        ))
        .fill(settings::card((
            settings_row(
                "Icon family",
                options(
                    &ui,
                    "Icon family",
                    &IconFamily::ALL.map(|family| (family, family.label())),
                    |theme| theme.icon_family,
                    |overrides, family| overrides.icon_family = Some(family),
                ),
            ),
            when(
                state.map(|s| theme(s).icon_family.supports_tile_background()),
                move || {
                    settings_row(
                        "Tile background",
                        options(
                            &ui,
                            "Tile background",
                            &IconStyle::ALL.map(|style| (style, style.label())),
                            |theme| theme.icons,
                            |overrides, style| overrides.icons = Some(style),
                        ),
                    )
                },
            ),
        )))
}
