//! The AI assistant's settings and the requests it sends. Providers and
//! prompts are in `arcnix_core::automation::ai`. The API key is kept in the system
//! keychain, one item per provider, and read only on the request's thread.
use std::sync::atomic::{AtomicU64, Ordering};

use arcnix_core::automation::ai::{self, AiSettings, PRESETS};
#[cfg(windows)]
use keyring_core as keyring;
use zeroize::Zeroizing;

use crate::*;

const KEYCHAIN: &str = "org.arcnix.ai";

static SERIAL: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_serial() -> u64 {
    SERIAL.fetch_add(1, Ordering::Relaxed)
}

/// Unsaved changes and results in Settings → AI assistant.
#[derive(Clone, Default)]
pub(crate) struct Form {
    model: Option<String>,
    endpoint: Option<String>,
    key: Zeroizing<String>,
    /// Whether a key is saved for the provider, once known.
    key_saved: Option<bool>,
    key_check: u64,
    busy: Option<u64>,
    status: String,
    error: String,
    models: Vec<String>,
}

impl Form {
    fn dirty(&self) -> bool {
        self.model.is_some() || self.endpoint.is_some() || !self.key.is_empty()
    }
}

fn form(s: &State) -> &Form {
    &s.settings.assistant
}

fn form_mut(s: &mut State) -> &mut Form {
    &mut s.settings.assistant
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn entry(provider: &str) -> anyhow::Result<keyring::Entry> {
    ssh_credentials::keychain_entry(KEYCHAIN, provider)
        .map_err(|error| anyhow::anyhow!("The system keychain isn't available: {error}"))
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn entry(_: &str) -> anyhow::Result<keyring::Entry> {
    anyhow::bail!("The system keychain isn't available")
}

/// The saved API key for `provider`; empty when there is none.
fn read_key(provider: &str) -> anyhow::Result<Zeroizing<String>> {
    match entry(provider)?.get_password() {
        Ok(key) => Ok(Zeroizing::new(key)),
        Err(keyring::Error::NoEntry) => Ok(Zeroizing::default()),
        Err(error) => anyhow::bail!("Cannot read the API key from the system keychain: {error}"),
    }
}

fn write_key(provider: &str, key: &str) -> anyhow::Result<()> {
    entry(provider)?
        .set_password(key)
        .map_err(|error| anyhow::anyhow!("Cannot save the API key in the system keychain: {error}"))
}

fn delete_key(provider: &str) -> anyhow::Result<()> {
    match entry(provider)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => {
            anyhow::bail!("Cannot remove the API key from the system keychain: {error}")
        }
    }
}

/// Whether the provider is a local server that needs no key, so a keychain
/// that can't be read doesn't matter. Other providers that may go without a
/// key (Custom) usually have one, and need to hear the keychain failed.
fn keyless(settings: &AiSettings) -> bool {
    key_optional(settings) && settings.local()
}

/// Whether requests may go out without a key.
fn key_optional(settings: &AiSettings) -> bool {
    settings.preset().is_some_and(|preset| preset.key_optional)
}

/// Run `work` with a connection made from `settings` and the saved key.
pub(crate) fn with_connection<T>(
    settings: &AiSettings,
    work: impl FnOnce(&ai::Connection) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    with_key(settings, |key| work(&settings.connection(key)?))
}

fn with_key<T>(
    settings: &AiSettings,
    work: impl FnOnce(&str) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    // A provider that works without a key still works when the keychain
    // can't be read; Settings shows the keychain error unless it's local.
    let optional = key_optional(settings);
    let mut keychain = None;
    let key = match read_key(&settings.provider) {
        _ if settings.is_off() => Zeroizing::default(),
        Ok(key) => key,
        Err(error) if optional => {
            keychain = Some(error);
            Zeroizing::default()
        }
        Err(error) => return Err(error),
    };
    work(&key).map_err(|error| {
        // Without the key the provider refused: the keychain is the problem.
        let refused = error
            .downcast_ref::<ai::Refused>()
            .is_some_and(|refused| matches!(refused.status, 401 | 403));
        match keychain {
            Some(keychain) if refused => keychain,
            _ => error,
        }
    })
}

/// The language replies are written in.
pub(crate) fn reply_language(s: &State) -> &'static str {
    match s.config.settings.language {
        Language::SimplifiedChinese => "Simplified Chinese",
        _ => "English",
    }
}

/// Whether a provider is chosen.
pub(crate) fn configured(s: &State) -> bool {
    !s.config.settings.ai.is_off()
}

impl Ui {
    /// Run `work` on its own thread and hand the result to `done`.
    pub(crate) fn assistant_request<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
        done: impl FnOnce(&mut State, std::result::Result<T, String>) + 'static,
    ) {
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(work().map_err(|e| format!("{e:#}")));
        });
        let ui = self.clone();
        let _ = self.scope.spawn(async move {
            if let Ok(result) = rx.recv().await {
                ui.state.revise(|s| done(s, result));
            }
        });
    }

    fn choose_ai_provider(&self, provider: String) {
        if provider == self.state.with(|s| s.config.settings.ai.provider.clone()) {
            return;
        }
        self.update_preferences(|settings| {
            settings.ai = AiSettings {
                provider,
                ..Default::default()
            }
        });
        self.state.revise(|s| *form_mut(s) = Form::default());
        self.check_ai_key();
    }

    /// Learn whether a key is saved for the chosen provider.
    pub(crate) fn check_ai_key(&self) {
        let (provider, optional) = self.state.with(|s| {
            let ai = &s.config.settings.ai;
            (ai.provider.clone(), keyless(ai))
        });
        if provider.is_empty() {
            return;
        }
        let serial = next_serial();
        self.state.revise(|s| form_mut(s).key_check = serial);
        self.assistant_request(
            move || read_key(&provider).map(|key| !key.is_empty()),
            move |s, result| {
                let form = form_mut(s);
                if form.key_check != serial {
                    return;
                }
                match result {
                    Ok(saved) => form.key_saved = Some(saved),
                    // A provider without a key doesn't need the keychain.
                    Err(_) if optional => form.key_saved = Some(false),
                    Err(error) => form.error = error,
                }
            },
        );
    }

    fn save_ai_settings(&self) {
        let (mut settings, model, endpoint, key) = self.state.with(|s| {
            let form = form(s);
            (
                s.config.settings.ai.clone(),
                form.model.clone(),
                form.endpoint.clone(),
                form.key.clone(),
            )
        });
        if let Some(model) = model {
            settings.model = model.trim().to_owned();
        }
        if let Some(endpoint) = endpoint {
            settings.endpoint = endpoint.trim().to_owned();
        }
        if let Err(error) = settings.validate() {
            self.state.revise(|s| form_mut(s).error = error.to_string());
            return;
        }
        let provider = settings.provider.clone();
        self.update_preferences(move |all| all.ai = settings);
        if !self.state.with(|s| s.settings.error.is_empty()) {
            return;
        }
        self.state.revise(|s| {
            let form = form_mut(s);
            form.model = None;
            form.endpoint = None;
            form.error.clear();
            form.status = "Saved".into();
        });
        let key = Zeroizing::new(key.trim().to_owned());
        if key.is_empty() {
            self.state
                .revise(|s| form_mut(s).key = Zeroizing::default());
            return;
        }
        let serial = next_serial();
        self.state.revise(|s| {
            let form = form_mut(s);
            form.busy = Some(serial);
            form.key = Zeroizing::default();
        });
        self.assistant_request(
            move || write_key(&provider, &key),
            move |s, result| {
                let form = form_mut(s);
                if form.busy != Some(serial) {
                    return;
                }
                form.busy = None;
                match result {
                    Ok(()) => {
                        form.key_saved = Some(true);
                        // A key check that started earlier would overwrite this.
                        form.key_check = serial;
                        form.status = "Saved. The API key is in the system keychain.".into();
                    }
                    Err(error) => form.error = error,
                }
            },
        );
    }

    fn remove_ai_key(&self) {
        let provider = self.state.with(|s| s.config.settings.ai.provider.clone());
        let serial = next_serial();
        self.state.revise(|s| {
            let form = form_mut(s);
            form.busy = Some(serial);
            form.status.clear();
            form.error.clear();
        });
        self.assistant_request(
            move || delete_key(&provider),
            move |s, result| {
                let form = form_mut(s);
                if form.busy != Some(serial) {
                    return;
                }
                form.busy = None;
                match result {
                    Ok(()) => {
                        form.key_saved = Some(false);
                        // A key check that started earlier would overwrite this.
                        form.key_check = serial;
                        form.status = "The API key was removed.".into();
                    }
                    Err(error) => form.error = error,
                }
            },
        );
    }

    fn test_ai_connection(&self) {
        let settings = self.state.with(|s| s.config.settings.ai.clone());
        let serial = next_serial();
        self.state.revise(|s| {
            let form = form_mut(s);
            form.busy = Some(serial);
            form.status = "Testing…".into();
            form.error.clear();
        });
        self.assistant_request(
            move || {
                with_connection(&settings, |connection| {
                    // A small budget checks the key, endpoint and model. A
                    // model that spends it all thinking still answered.
                    match ai::complete(
                        connection,
                        "Reply with the single word OK.",
                        &[ai::Message::user("Are you there?")],
                        512,
                    ) {
                        Err(error)
                            if error
                                .downcast_ref::<ai::NoText>()
                                .is_some_and(ai::NoText::at_token_limit) =>
                        {
                            Ok(String::new())
                        }
                        result => result,
                    }
                })
            },
            move |s, result| {
                let form = form_mut(s);
                if form.busy != Some(serial) {
                    return;
                }
                form.busy = None;
                form.status.clear();
                match result {
                    Ok(_) => form.status = "The provider answered. The assistant is ready.".into(),
                    Err(error) => form.error = error,
                }
            },
        );
    }

    fn list_ai_models(&self) {
        let settings = self.state.with(|s| s.config.settings.ai.clone());
        let serial = next_serial();
        self.state.revise(|s| {
            let form = form_mut(s);
            form.busy = Some(serial);
            form.status = "Reading models…".into();
            form.error.clear();
        });
        self.assistant_request(
            move || {
                with_key(&settings, |key| {
                    ai::list_models(&settings.model_list_connection(key)?)
                })
            },
            move |s, result| {
                let form = form_mut(s);
                if form.busy != Some(serial) {
                    return;
                }
                form.busy = None;
                form.status.clear();
                match result {
                    Ok(models) if models.is_empty() => {
                        form.error = "The provider didn't list any models.".into()
                    }
                    Ok(models) => form.models = models,
                    Err(error) => form.error = error,
                }
            },
        );
    }
}

fn field(label: &'static str, control: impl Widget + 'static) -> impl Widget {
    col().class("field assistant-field").fill((
        text().class("field-label").content(i18n::bind(label)),
        control,
    ))
}

fn provider_select(ui: &Ui) -> impl Widget + use<> {
    let options = std::iter::once((String::new(), "Off".to_owned()))
        .chain(
            PRESETS
                .iter()
                .map(|preset| (preset.id.to_owned(), preset.label.to_owned())),
        )
        .collect::<Vec<_>>();
    settings::select_control(
        ui,
        false,
        ("Provider", settings::ControlStyle::Dropdown),
        options,
        |s| s.config.settings.ai.provider.clone(),
        |_| true,
        Ui::choose_ai_provider,
    )
}

fn model_list(ui: Ui) -> impl Widget {
    let state = ui.state;
    when(state.map(|s| !form(s).models.is_empty()), move || {
        let ui = ui.clone();
        row().class("assistant-models").fill(
            each(
                state
                    .map(|s| {
                        let form = form(s);
                        let typed = form.model.as_deref().unwrap_or_default().to_lowercase();
                        form.models
                            .iter()
                            .filter(|model| model.to_lowercase().contains(&typed))
                            .take(40)
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                    .with_partial_eq(),
            )
            .key(|model| model.clone())
            .children(move |item| {
                let ui = ui.clone();
                let model = item.value;
                sapid::button()
                    .class("button assistant-model")
                    .label(model.map(|model| model.clone()))
                    .on_press(move || {
                        let model = model.get();
                        ui.state.revise(|s| form_mut(s).model = Some(model));
                    })
            }),
        )
    })
}

pub(crate) fn panel(ui: Ui) -> impl Widget {
    let state = ui.state;
    let writable = ui.writable;
    let (model, endpoint, key) = (ui.clone(), ui.clone(), ui.clone());
    let (save, test, list, remove) = (ui.clone(), ui.clone(), ui.clone(), ui.clone());
    let busy = move |s: &State| form(s).busy.is_some();
    settings::panel_with_action(
        &ui,
        navigation::SettingsSection::Assistant,
        "AI assistant",
        Some(
            "Choose one AI provider for the whole application, shared by all servers. Command generation sends your request, operating system and shell names; Explain sends the text you select. Investigate also sends the displayed server results, including processes, services, disk usage and recent logs. Requests go to your selected provider only when you ask.",
        ),
        (),
        col().class("preferences-stack assistant-settings").fill((
            row()
                .class("preference-select-row preference-item")
                .fill((text().content(i18n::bind("Provider")), provider_select(&ui))),
            when(state.map(configured), move || {
                let (model, endpoint, key) = (model.clone(), endpoint.clone(), key.clone());
                let (save, test, list, remove) =
                    (save.clone(), test.clone(), list.clone(), remove.clone());
                col().class("preferences-stack").fill((
                    field(
                        "Model",
                        sapid::text_field()
                            .name(i18n::bind("Model"))
                            .placeholder(state.map(|s| {
                                s.config
                                    .settings
                                    .ai
                                    .preset()
                                    .map_or("", |p| p.model)
                                    .to_owned()
                            }))
                            .value(state.map(|s| {
                                form(s)
                                    .model
                                    .clone()
                                    .unwrap_or_else(|| s.config.settings.ai.model.clone())
                            }))
                            .on_value_change(move |value| {
                                model.state.revise(|s| form_mut(s).model = Some(value));
                            }),
                    ),
                    model_list(list.clone()),
                    when(
                        state.map(|s| {
                            s.config
                                .settings
                                .ai
                                .preset()
                                .is_some_and(|preset| preset.endpoint_editable)
                        }),
                        move || {
                            let endpoint = endpoint.clone();
                            field(
                                "Endpoint",
                                sapid::text_field()
                                    .name(i18n::bind("Endpoint"))
                                    .placeholder(state.map(|s| {
                                        s.config
                                            .settings
                                            .ai
                                            .preset()
                                            .map_or("", |p| p.endpoint)
                                            .to_owned()
                                    }))
                                    .value(state.map(|s| {
                                        form(s).endpoint.clone().unwrap_or_else(|| {
                                            s.config.settings.ai.endpoint.clone()
                                        })
                                    }))
                                    .on_value_change(move |value| {
                                        endpoint
                                            .state
                                            .revise(|s| form_mut(s).endpoint = Some(value));
                                    }),
                            )
                        },
                    ),
                    field(
                        "API key",
                        sapid::text_field()
                            .purpose(Purpose::Password)
                            .name(i18n::bind("API key"))
                            .placeholder(state.map(|s| {
                                let optional = s
                                    .config
                                    .settings
                                    .ai
                                    .preset()
                                    .is_some_and(|preset| preset.key_optional);
                                i18n::translate(match form(s).key_saved {
                                    Some(true) => {
                                        "Saved in the system keychain; type to replace it"
                                    }
                                    _ if optional => "Optional for this provider",
                                    _ => "Stored in the system keychain",
                                })
                            }))
                            .value(state.map(|s| form(s).key.to_string()))
                            .on_value_change(move |value| {
                                key.state
                                    .revise(|s| form_mut(s).key = Zeroizing::new(value));
                            }),
                    ),
                    row().class("choice-list").fill((
                        sapid::button()
                            .class("button primary")
                            .label(i18n::bind("Save"))
                            .enabled(
                                state.map(move |s| writable.get() && form(s).dirty() && !busy(s)),
                            )
                            .on_press(move || save.save_ai_settings()),
                        sapid::button()
                            .class("button")
                            .label(i18n::bind("Test connection"))
                            .enabled(state.map(move |s| !form(s).dirty() && !busy(s)))
                            .on_press(move || test.test_ai_connection()),
                        sapid::button()
                            .class("button")
                            .label(i18n::bind("List models"))
                            .enabled(state.map(move |s| !form(s).dirty() && !busy(s)))
                            .on_press(move || list.list_ai_models()),
                        when(state.map(|s| form(s).key_saved == Some(true)), move || {
                            let remove = remove.clone();
                            sapid::button()
                                .class("button")
                                .label(i18n::bind("Remove API key"))
                                .enabled(state.map(move |s| writable.get() && !busy(s)))
                                .on_press(move || remove.remove_ai_key())
                        }),
                    )),
                    when(state.map(|s| form(s).dirty()), || {
                        text()
                            .class("subtle")
                            .content(i18n::bind("Save your changes to test them."))
                    }),
                ))
            }),
            settings::feedback(&ui, |s| form(s).status.clone(), "subtle assistant-status"),
            settings::feedback(&ui, |s| form(s).error.clone(), "software-error"),
        )),
    )
}
