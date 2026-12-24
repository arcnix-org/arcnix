//! The AI assistant's settings and the requests it sends. Providers and
//! prompts are in `arcnix_core::automation::ai`. The API key is kept in the system
//! keychain, one item per provider, and read only on the request's thread.
//!
//! Every change to provider, model, endpoint or key goes through the copilot's
//! settings module, which keeps the counters a running copilot checks and refuses
//! a change made against settings another window has changed since.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use arcnix_core::automation::ai::{self, AiSettings, PRESETS};
use arcnix_core::automation::copilot::settings::{
    self as copilot_settings, Account, Expected, KeyStore, StaleEdit,
};
use arcnix_core::config::store::ConfigStore;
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
    /// The typed key, with the same-account answer given for it.
    draft: KeyDraft,
    /// Whether a key is saved for the provider, once known.
    key_saved: Option<bool>,
    key_check: u64,
    busy: Option<u64>,
    status: String,
    error: String,
    models: Vec<String>,
    /// A provider chosen while the copilot is shown, waiting for the person to confirm that new
    /// copilot conversations start.
    provider: Option<String>,
    /// Delete all copilot data was pressed and waits for the person's answer.
    pub(super) deletes: bool,
}

impl Form {
    /// Shows how a request ended.
    pub(super) fn say(&mut self, result: std::result::Result<String, String>) {
        self.status.clear();
        self.error.clear();
        match result {
            Ok(status) => self.status = status,
            Err(error) => self.error = error,
        }
    }

    fn dirty(&self) -> bool {
        self.model.is_some() || self.endpoint.is_some() || !self.draft.key().is_empty()
    }
}

use key_draft::KeyDraft;

/// The typed key and the answer to "Does this key belong to the same account?", given for exactly
/// that draft (slice 5 review 2, finding 1). The fields are private to this module, so replacing,
/// clearing, reloading or taking the key for a save always drops the answer: a later key, or a
/// retry after a failed save, never inherits a Yes given for another draft.
mod key_draft {
    use zeroize::Zeroizing;

    #[derive(Clone, Default)]
    pub(crate) struct KeyDraft {
        key: Zeroizing<String>,
        same_account: Option<bool>,
    }

    impl KeyDraft {
        pub(crate) fn key(&self) -> &str {
            &self.key
        }

        /// The answer given for the key typed now; unanswered counts as another account.
        pub(crate) fn same_account(&self) -> Option<bool> {
            self.same_account
        }

        /// The field's new text. Any change, also back to an earlier text, drops the answer.
        pub(crate) fn edit(&mut self, key: String) {
            if *self.key != key {
                self.key = Zeroizing::new(key);
                self.same_account = None;
            }
        }

        /// The person's answer, for the key typed now. Without a typed key there is nothing to
        /// answer for.
        pub(crate) fn answer(&mut self, same: bool) {
            if !self.key.trim().is_empty() {
                self.same_account = Some(same);
            }
        }

        /// Takes the key and its answer out of the form together, for a save.
        pub(crate) fn take(&mut self) -> (Zeroizing<String>, Option<bool>) {
            (std::mem::take(&mut self.key), self.same_account.take())
        }
    }
}

/// The page's title: Settings → AI assistant becomes Settings → Copilot once the copilot is shown.
pub(crate) fn settings_title() -> &'static str {
    if COPILOT_PREVIEW {
        "Copilot"
    } else {
        "AI assistant"
    }
}

/// Whether Settings asks if the typed key belongs to the same account: only while the copilot is
/// shown (`asked`) and a key is saved for this provider.
fn asks_account(form: &Form, asked: bool) -> bool {
    asks_for(form.key_saved, form.draft.key(), asked)
}

fn asks_for(key_saved: Option<bool>, key: &str, asked: bool) -> bool {
    asked && key_saved == Some(true) && !key.trim().is_empty()
}

/// How a typed key relates to the saved one (design: Recipient binding). Only a confirmed answer
/// makes it a rotation; unanswered, not asked, or the first key, it is another account, so the
/// copilot never sends one account's conversations to another.
fn key_account(form: &Form, asked: bool) -> Account {
    account_for(
        form.key_saved,
        form.draft.key(),
        form.draft.same_account(),
        asked,
    )
}

fn account_for(key_saved: Option<bool>, key: &str, same: Option<bool>, asked: bool) -> Account {
    if asks_for(key_saved, key, asked) && same == Some(true) {
        Account::Same
    } else {
        Account::Other
    }
}

/// The settings the form would save: the shown ones with the typed model and endpoint.
fn edited_settings(s: &State) -> AiSettings {
    let form = form(s);
    let mut settings = s.config.settings.ai.clone();
    if let Some(model) = &form.model {
        settings.model = model.trim().to_owned();
    }
    if let Some(endpoint) = &form.endpoint {
        settings.endpoint = endpoint.trim().to_owned();
    }
    settings
}

/// What choosing `provider` in Settings does.
#[derive(Debug, PartialEq, Eq)]
enum ProviderChoice {
    /// It is the saved provider: nothing to do.
    Unchanged,
    /// Save it now: nothing the copilot binds to changes, or the copilot is not shown.
    Save,
    /// Ask first: the copilot would get another recipient, so its conversations start afresh
    /// (slice 5 review 2, finding 2). Choosing a provider saves at once, outside the Save button's
    /// notice.
    Confirm,
}

fn provider_choice(s: &State, provider: &str, asked: bool) -> ProviderChoice {
    let current = &s.config.settings.ai;
    if provider == current.provider {
        return ProviderChoice::Unchanged;
    }
    if !asked || provider.is_empty() {
        // Off sends nothing anywhere, and the same provider later finds its conversations again.
        return ProviderChoice::Save;
    }
    let mut switched = current.clone();
    copilot_settings::switch_provider(&mut switched, provider);
    let before = copilot_settings::recipient_of(current, form(s).key_saved == Some(true));
    match before {
        Some(before)
            if copilot_settings::recipient_of(&switched, true).as_deref() != Some(&before) =>
        {
            ProviderChoice::Confirm
        }
        _ => ProviderChoice::Save,
    }
}

/// A provider picked in the list: the provider to save now, if any. One that needs confirming
/// waits in the form; picking the saved one again cancels it.
fn pick_provider(s: &mut State, provider: String, asked: bool) -> Option<String> {
    match provider_choice(s, &provider, asked) {
        ProviderChoice::Unchanged => {
            form_mut(s).provider = None;
            None
        }
        ProviderChoice::Save => {
            form_mut(s).provider = None;
            Some(provider)
        }
        ProviderChoice::Confirm => {
            form_mut(s).provider = Some(provider);
            None
        }
    }
}

/// Whether the form changes the endpoint, which a running copilot contacts with the key before
/// any message is sent (slice 5 review 2, finding 2).
fn changes_endpoint(s: &State, asked: bool) -> bool {
    asked
        && form(s).endpoint.as_deref().is_some_and(|endpoint| {
            let endpoint = endpoint.trim();
            !endpoint.is_empty() && endpoint != s.config.settings.ai.endpoint
        })
}

/// Drafts made for settings that are gone, after a reload: the typed route, the key and its
/// answer, and what was known about the saved key.
fn forget_key_drafts(form: &mut Form) {
    form.model = None;
    form.endpoint = None;
    form.draft.take();
    form.key_saved = None;
    form.models.clear();
    form.provider = None;
}

/// What Save sends: the edited settings, the typed key, and how that key relates to the saved one.
/// The key and its answer leave the form here, so whatever happens to the save, the next key is
/// asked about again.
fn take_save(s: &mut State, asked: bool) -> (AiSettings, Zeroizing<String>, Account) {
    let settings = edited_settings(s);
    let form = form_mut(s);
    let (key, same) = form.draft.take();
    let account = account_for(form.key_saved, &key, same, asked);
    (settings, Zeroizing::new(key.trim().to_owned()), account)
}

/// Whether saving the form gives the copilot another recipient, so its conversations start afresh
/// (design: Settings, Recipient binding). Settings without a route have no conversations to keep.
fn changes_recipient(s: &State, asked: bool) -> bool {
    let form = form(s);
    let saved_key = form.key_saved == Some(true);
    let typed = !form.draft.key().trim().is_empty();
    let mut edited = edited_settings(s);
    if typed {
        edited.account = copilot_settings::account_after(&edited, key_account(form, asked));
    }
    match (
        copilot_settings::recipient_of(&s.config.settings.ai, saved_key),
        copilot_settings::recipient_of(&edited, saved_key || typed),
    ) {
        (Some(before), Some(after)) => before != after,
        _ => false,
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

/// The system keychain, for the copilot's settings module.
pub(crate) struct Keychain;

impl KeyStore for Keychain {
    fn read(&self, provider: &str) -> anyhow::Result<Zeroizing<String>> {
        read_key(provider)
    }
    fn write(&self, provider: &str, key: &str) -> anyhow::Result<()> {
        write_key(provider, key)
    }
    fn delete(&self, provider: &str) -> anyhow::Result<()> {
        delete_key(provider)
    }
}

/// How a change to the AI settings ended, with `settings.ai` as it is on disk afterwards.
struct Saved {
    ai: Option<AiSettings>,
    result: std::result::Result<(), Refusal>,
}

#[derive(Debug, PartialEq)]
enum Refusal {
    /// Another window changed the settings first. Nothing was written.
    Stale,
    Failed(String),
}

/// Runs `save` against the configuration at `path`, on the request's thread, and reads back
/// what the file holds afterwards, which a failed key update may also have changed.
fn saved(path: &Path, save: impl FnOnce(&Path) -> anyhow::Result<AppConfig>) -> Saved {
    match save(path) {
        Ok(config) => Saved {
            ai: Some(config.settings.ai),
            result: Ok(()),
        },
        Err(error) => Saved {
            ai: copilot_settings::current(path).ok(),
            result: Err(if error.is::<StaleEdit>() {
                Refusal::Stale
            } else {
                Refusal::Failed(format!("{error:#}"))
            }),
        },
    }
}

/// A provider change: the preset's model and endpoint, and the same counters.
fn choose_provider(path: &Path, expected: &Expected, provider: &str) -> anyhow::Result<AppConfig> {
    copilot_settings::save_settings(path, expected, |ai| {
        copilot_settings::switch_provider(ai, provider)
    })
}

/// Saves model and endpoint, with the key if one was typed. Route and key are one key update,
/// so no request or launch ever pairs the new route with the old key.
fn save_route_and_key(
    path: &Path,
    expected: &Expected,
    keys: &dyn KeyStore,
    route: &AiSettings,
    key: &str,
    account: Account,
) -> anyhow::Result<AppConfig> {
    let change = |ai: &mut AiSettings| {
        ai.model.clone_from(&route.model);
        ai.endpoint.clone_from(&route.endpoint);
    };
    if key.is_empty() {
        return copilot_settings::save_settings(path, expected, change);
    }
    copilot_settings::save_settings_and_key(path, keys, expected, change, key, account)
}

fn remove_key(path: &Path, expected: &Expected, keys: &dyn KeyStore) -> anyhow::Result<AppConfig> {
    copilot_settings::save_key(path, keys, expected, "", Account::Same)
}

impl State {
    /// Takes on AI settings the copilot's settings module saved through its own handle on the
    /// file. If anything else on disk changed too, `store` stays behind and refuses this window's
    /// next save, as for any other change made outside it.
    fn adopt_ai_settings(&mut self, store: &ConfigStore, ai: AiSettings) {
        if self.config.settings.ai == ai {
            return;
        }
        // A missing key can leave the runtime down, with the old transcript still in
        // its handover. Deselect it now, even if no new destination ever arrives.
        let previous = &self.config.settings.ai;
        if previous.provider != ai.provider
            || copilot_settings::recipient_of(previous, true)
                != copilot_settings::recipient_of(&ai, true)
        {
            for panel in std::iter::once(&mut self.copilot_panel).chain(
                self.parked
                    .values_mut()
                    .map(|session| &mut session.copilot_panel),
            ) {
                if panel.conversation.is_some()
                    || panel.selecting
                    || panel.history.is_some()
                    || panel.listing
                {
                    panel.new_conversation();
                }
            }
        }
        let mut config = self.config.clone();
        config.settings.ai = ai;
        let _ = store.adopt(&config);
        self.config = config;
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

/// The AI settings a request is made with: what its window shows. When the request reads its
/// key, they are checked against the file, so the key always belongs to them.
#[derive(Clone)]
pub(crate) struct Shown {
    path: PathBuf,
    settings: AiSettings,
}

impl Shown {
    pub(crate) fn of(store: &ConfigStore, s: &State) -> Self {
        Self {
            path: store.path().to_owned(),
            settings: s.config.settings.ai.clone(),
        }
    }
}

/// Run `work` with a connection made from the shown settings and their key.
pub(crate) fn with_connection<T>(
    shown: &Shown,
    work: impl FnOnce(&ai::Connection) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    with_key(shown, |settings, key| work(&settings.connection(key)?))
}

fn with_key<T>(
    shown: &Shown,
    work: impl FnOnce(&AiSettings, &str) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    with_key_from(shown, &Keychain, work)
}

/// Reads the shown settings and their key as one pair, under `credential-update.lock`, and runs
/// `work` with them after the lock is released. Settings another window changed since, and an
/// unfinished key update, are refused before `work` runs.
fn with_key_from<T>(
    shown: &Shown,
    keys: &dyn KeyStore,
    work: impl FnOnce(&AiSettings, &str) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let (settings, key) =
        copilot_settings::read_for_request(&shown.path, keys, &Expected::of(&shown.settings))?;
    // A provider that works without a key still works when the keychain
    // can't be read; Settings shows the keychain error unless it's local.
    let optional = key_optional(&settings);
    let mut keychain = None;
    let key = match key {
        Ok(key) => key,
        Err(error) if optional => {
            keychain = Some(error);
            Zeroizing::default()
        }
        Err(error) => return Err(error),
    };
    work(&settings, &key).map_err(|error| {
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

/// A request refused because another window changed the AI settings since its window read them.
pub(crate) fn refused_as_stale(error: &anyhow::Error) -> bool {
    error.is::<StaleEdit>()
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
            let result = work().map_err(|e| (refused_as_stale(&e), format!("{e:#}")));
            let _ = tx.send_blocking(result);
        });
        let ui = self.clone();
        let _ = self.scope.spawn(async move {
            if let Ok(result) = rx.recv().await {
                let result = result.map_err(|(stale, error)| {
                    if stale {
                        ui.reload_ai_settings();
                    }
                    error
                });
                ui.state.revise(|s| done(s, result));
            }
        });
    }

    /// After a request was refused because another window changed the AI settings: show them as
    /// they are now, so the next request is made with them knowingly. Drafts in Settings were
    /// made for the old ones.
    pub(crate) fn reload_ai_settings(&self) {
        let Ok(ai) = copilot_settings::current(self.store.path()) else {
            return;
        };
        if self.state.with(|s| s.config.settings.ai == ai) {
            return;
        }
        self.state.revise(|s| {
            s.adopt_ai_settings(&self.store, ai);
            forget_key_drafts(form_mut(s));
        });
        self.check_ai_key();
    }

    /// Saves a change to the AI settings through the copilot's settings module, on its own
    /// thread: the module holds `credential-update.lock` and may wait for a key update in another
    /// window. `save` gets the provider and revision this window shows. When the settings changed
    /// since, nothing is written, and the form shows them as they are now. Whatever happened,
    /// this window takes on what the module wrote, so its own later saves keep the counters.
    fn save_ai(
        &self,
        status: &'static str,
        save: impl FnOnce(&Path, &Expected, &dyn KeyStore) -> anyhow::Result<AppConfig> + Send + 'static,
        done: impl FnOnce(&Ui) + 'static,
    ) {
        if !self.writable.get() {
            self.state.revise(|s| {
                form_mut(s).error =
                    "Settings are read-only. Restore a configuration backup to save changes."
                        .into();
            });
            return;
        }
        let path = self.store.path().to_owned();
        let expected = self.state.with(|s| Expected::of(&s.config.settings.ai));
        let serial = next_serial();
        self.state.revise(|s| {
            let form = form_mut(s);
            form.busy = Some(serial);
            form.status = status.into();
            form.error.clear();
        });
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(saved(&path, |path| save(path, &expected, &Keychain)));
        });
        let ui = self.clone();
        let _ = self.scope.spawn(async move {
            let Ok(saved) = rx.recv().await else {
                return;
            };
            if let Some(ai) = saved.ai {
                ui.state.revise(|s| s.adopt_ai_settings(&ui.store, ai));
            }
            if ui.state.with(|s| form(s).busy != Some(serial)) {
                return;
            }
            match saved.result {
                Ok(()) => {
                    ui.state.revise(|s| {
                        let form = form_mut(s);
                        form.busy = None;
                        form.status.clear();
                    });
                    done(&ui);
                }
                Err(Refusal::Stale) => {
                    // The drafts were made for settings that are gone.
                    ui.state.revise(|s| {
                        *form_mut(s) = Form {
                            error: StaleEdit.to_string(),
                            ..Form::default()
                        }
                    });
                    ui.check_ai_key();
                }
                Err(Refusal::Failed(error)) => ui.state.revise(|s| {
                    let form = form_mut(s);
                    form.busy = None;
                    form.status.clear();
                    form.error = error;
                }),
            }
        });
    }

    fn choose_ai_provider(&self, provider: String) {
        if let Some(provider) = self
            .state
            .revise(|s| pick_provider(s, provider, COPILOT_PREVIEW))
        {
            self.save_provider(provider);
        }
    }

    /// Switch provider, after the notice that new copilot conversations start.
    fn confirm_ai_provider(&self) {
        if let Some(provider) = self.state.revise(|s| form_mut(s).provider.take()) {
            self.save_provider(provider);
        }
    }

    fn save_provider(&self, provider: String) {
        self.save_ai(
            "Saving…",
            move |path, expected, _| choose_provider(path, expected, &provider),
            |ui| {
                ui.state.revise(|s| *form_mut(s) = Form::default());
                ui.check_ai_key();
            },
        );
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
        if let Err(error) = self.state.with(|s| edited_settings(s).validate()) {
            self.state.revise(|s| form_mut(s).error = error.to_string());
            return;
        }
        let (settings, key, account) = self.state.revise(|s| take_save(s, COPILOT_PREVIEW));
        let keyed = !key.is_empty();
        self.save_ai(
            "Saving…",
            move |path, expected, keys| {
                save_route_and_key(path, expected, keys, &settings, &key, account)
            },
            move |ui| {
                ui.state.revise(|s| {
                    let form = form_mut(s);
                    form.model = None;
                    form.endpoint = None;
                    if keyed {
                        form.key_saved = Some(true);
                        // A key check that started earlier would overwrite this.
                        form.key_check = next_serial();
                        form.status = "Saved. The API key is in the system keychain.".into();
                    } else {
                        form.status = "Saved".into();
                    }
                });
            },
        );
    }

    fn remove_ai_key(&self) {
        self.save_ai("", remove_key, |ui| {
            ui.state.revise(|s| {
                let form = form_mut(s);
                form.key_saved = Some(false);
                // A key check that started earlier would overwrite this.
                form.key_check = next_serial();
                form.status = "The API key was removed.".into();
            });
        });
    }

    fn test_ai_connection(&self) {
        let shown = self.state.with(|s| Shown::of(&self.store, s));
        let serial = next_serial();
        self.state.revise(|s| {
            let form = form_mut(s);
            form.busy = Some(serial);
            form.status = "Testing…".into();
            form.error.clear();
        });
        self.assistant_request(
            move || {
                with_connection(&shown, |connection| {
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
        let shown = self.state.with(|s| Shown::of(&self.store, s));
        let serial = next_serial();
        self.state.revise(|s| {
            let form = form_mut(s);
            form.busy = Some(serial);
            form.status = "Reading models…".into();
            form.error.clear();
        });
        self.assistant_request(
            move || {
                with_key(&shown, |settings, key| {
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
        |s| {
            form(s)
                .provider
                .clone()
                .unwrap_or_else(|| s.config.settings.ai.provider.clone())
        },
        |s| form(s).busy.is_none(),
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
    let (question, confirm) = (ui.clone(), ui.clone());
    let busy = move |s: &State| form(s).busy.is_some() || form(s).provider.is_some();
    settings::panel_with_action(
        &ui,
        navigation::SettingsSection::Assistant,
        settings_title(),
        Some(if COPILOT_PREVIEW {
            "Choose one AI provider for the whole application, shared by all servers and by the copilot. Ask, Explain and Investigate send their requests only when you ask: command generation sends your request, operating system and shell names; Explain sends the text you select; Investigate also sends the displayed server results, including processes, services, disk usage and recent logs."
        } else {
            "Choose one AI provider for the whole application, shared by all servers. Command generation sends your request, operating system and shell names; Explain sends the text you select. Investigate also sends the displayed server results, including processes, services, disk usage and recent logs. Requests go to your selected provider only when you ask."
        }),
        (),
        col().class("preferences-stack assistant-settings").fill((
            row()
                .class("preference-select-row preference-item")
                .fill((text().content(i18n::bind("Provider")), provider_select(&ui))),
            when(state.map(|s| form(s).provider.is_some()), move || {
                provider_confirmation(&confirm)
            }),
            when(state.map(configured), move || {
                let (model, endpoint, key) = (model.clone(), endpoint.clone(), key.clone());
                let (save, test, list, remove) =
                    (save.clone(), test.clone(), list.clone(), remove.clone());
                let question = question.clone();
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
                            .value(state.map(|s| form(s).draft.key().to_owned()))
                            .on_value_change(move |value| {
                                key.state.revise(|s| form_mut(s).draft.edit(value));
                            }),
                    ),
                    when(
                        state.map(|s| asks_account(form(s), COPILOT_PREVIEW)),
                        move || same_account_question(&question),
                    ),
                    when(state.map(|s| changes_endpoint(s, COPILOT_PREVIEW)), || {
                        text().class("subtle").content(i18n::bind(
                            "When the copilot starts, it asks this endpoint for its model list and server details, with your API key, before any message is sent. These requests carry no conversation content.",
                        ))
                    }),
                    when(
                        state.map(|s| COPILOT_PREVIEW && changes_recipient(s, COPILOT_PREVIEW)),
                        || {
                            text().class("subtle").content(i18n::bind(
                                "Saving this starts new copilot conversations. Earlier ones stay as read-only history, marked with their provider.",
                            ))
                        },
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
                    COPILOT_PREVIEW.then(|| {
                        text().class("subtle").content(i18n::bind(
                            "Test connection sends one short request, which the provider may bill. List models reads the provider's model list with your API key.",
                        ))
                    }),
                    when(
                        state.map(|s| s.config.settings.ai.key_update_pending),
                        || {
                            text().class("software-error").content(i18n::bind(
                                "The last API key change didn't finish. Enter the key again and save.",
                            ))
                        },
                    ),
                ))
            }),
            settings::feedback(&ui, |s| form(s).status.clone(), "subtle assistant-status"),
            settings::feedback(&ui, |s| form(s).error.clone(), "software-error"),
            COPILOT_PREVIEW.then(|| copilot_disclosures(&ui)),
        )),
    )
}

/// The notice before a provider switch that starts new copilot conversations.
fn provider_confirmation(ui: &Ui) -> impl Widget + use<> {
    let (yes, no) = (ui.clone(), ui.clone());
    col().class("preferences-stack").fill((
        text().class("subtle").content(i18n::bind(
            "Switching the provider starts new copilot conversations. Earlier ones stay as read-only history, marked with their provider. When the copilot starts, it asks the new provider for its model list, with its API key, before any message is sent.",
        )),
        row().class("choice-list").fill((
            sapid::button()
                .class("button primary")
                .label(i18n::bind("Switch provider"))
                .enabled(ui.state.map(|s| form(s).busy.is_none()))
                .on_press(move || yes.confirm_ai_provider()),
            sapid::button()
                .class("button")
                .label(i18n::bind("Cancel"))
                .on_press(move || no.state.revise(|s| form_mut(s).provider = None)),
        )),
    ))
}

/// "Does this key belong to the same account?" Unanswered, the key counts as another account.
fn same_account_question(ui: &Ui) -> impl Widget + use<> {
    col().class("preferences-stack").fill((
        row().class("preference-select-row preference-item").fill((
            text().content(i18n::bind("Does this key belong to the same account?")),
            settings::select_control(
                ui,
                false,
                ("Same account", settings::ControlStyle::Automatic),
                [
                    (true, "Same account"),
                    (false, "Another account, or not sure"),
                ],
                |s| form(s).draft.same_account() == Some(true),
                |s| form(s).busy.is_none(),
                |ui, same| ui.state.revise(|s| form_mut(s).draft.answer(same)),
            ),
        )),
        text().class("subtle").content(i18n::bind(
            "Copilot conversations continue with the same account. Another account starts new ones, and earlier conversations stay as read-only history.",
        )),
    ))
}

/// What the copilot sends, what it keeps, and what it does not cover (design: Settings, Retention
/// and deletion, Conversations). Delete conversation is not offered (decision 7).
fn copilot_disclosures(ui: &Ui) -> impl Widget + use<> {
    col().class("preferences-stack assistant-disclosures").fill((
        text().class("field-label").content(i18n::bind("Providers")),
        text().class("subtle").content(i18n::bind(
            "The copilot works with DeepSeek, OpenAI, Anthropic and Gemini for now. Other providers keep working in Ask, Explain and Investigate.",
        )),
        text().class("field-label").content(i18n::bind("What the copilot sends")),
        text().class("subtle").content(i18n::bind(
            "The copilot contacts only the provider chosen here. When it starts, and when a conversation is first opened, it may ask the provider for its model list and server details. Those requests carry your API key and no conversation content.",
        )),
        text().class("subtle").content(i18n::bind(
            "Your messages are sent when you send them. The copilot looks up processes, services and disks by itself. Arcnix replaces the account names and paths it recognizes there, but the name of a process or service can still contain one. When it needs a folder, file, log or terminal output, Arcnix may read it first and hide the secrets it finds. You then see exactly what would be sent, and none of it goes to the provider unless you allow it. List models and Test connection also contact the provider.",
        )),
        text().class("field-label").content(i18n::bind("What the copilot keeps")),
        text().class("subtle").content(i18n::bind(
            "Conversations, their titles and summaries, and the results you allowed are stored on this computer until you use Delete all copilot data. Deleting a single conversation isn't available.",
        )),
        super::copilot_data::delete_control(ui),
        text().class("subtle").content(i18n::bind(
            "Ask, Explain and Investigate keep working as before. The copilot's rules for what is sent don't apply to them.",
        )),
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;

    /// Fake keys in memory, never the system keychain, with every change recorded.
    #[derive(Default)]
    struct FakeKeys {
        keys: Mutex<BTreeMap<String, String>>,
        changes: Mutex<Vec<String>>,
        fail_writes: bool,
        fail_reads: bool,
    }

    impl KeyStore for FakeKeys {
        fn read(&self, provider: &str) -> anyhow::Result<Zeroizing<String>> {
            anyhow::ensure!(!self.fail_reads, "The keychain is locked");
            let keys = self.keys.lock().unwrap();
            Ok(Zeroizing::new(
                keys.get(provider).cloned().unwrap_or_default(),
            ))
        }
        fn write(&self, provider: &str, key: &str) -> anyhow::Result<()> {
            self.changes
                .lock()
                .unwrap()
                .push(format!("write {provider}"));
            anyhow::ensure!(!self.fail_writes, "The keychain refused the key");
            self.keys
                .lock()
                .unwrap()
                .insert(provider.into(), key.into());
            Ok(())
        }
        fn delete(&self, provider: &str) -> anyhow::Result<()> {
            self.changes
                .lock()
                .unwrap()
                .push(format!("delete {provider}"));
            self.keys.lock().unwrap().remove(provider);
            Ok(())
        }
    }

    impl FakeKeys {
        fn changes(&self) -> Vec<String> {
            std::mem::take(&mut *self.changes.lock().unwrap())
        }
    }

    /// One Arcnix window: its own handle on the file and its configuration in memory.
    struct Window {
        store: ConfigStore,
        state: State,
    }

    impl Window {
        fn open(path: &Path) -> Self {
            let store = ConfigStore::at(path.to_owned());
            let state = State::new(store.load().unwrap(), String::new(), String::new());
            Self { store, state }
        }
        fn ai(&self) -> &AiSettings {
            &self.state.config.settings.ai
        }
        /// What Settings → AI assistant does: save through the module, then take on the result.
        fn save(
            &mut self,
            save: impl FnOnce(&Path, &Expected) -> anyhow::Result<AppConfig>,
        ) -> std::result::Result<(), Refusal> {
            let expected = Expected::of(self.ai());
            let saved = saved(self.store.path(), |path| save(path, &expected));
            if let Some(ai) = saved.ai {
                self.state.adopt_ai_settings(&self.store, ai);
            }
            saved.result
        }
        fn choose(&mut self, provider: &str) {
            self.save(|path, expected| choose_provider(path, expected, provider))
                .unwrap();
        }
        fn save_key(&mut self, keys: &FakeKeys, key: &str) -> std::result::Result<(), Refusal> {
            let route = self.ai().clone();
            self.save(|path, expected| {
                save_route_and_key(path, expected, keys, &route, key, Account::Other)
            })
        }
        /// Any other preference, saved the ordinary way with the whole configuration.
        fn toggle_debug_mode(&mut self) -> anyhow::Result<()> {
            let mut config = self.state.config.clone();
            config.settings.debug_mode = !config.settings.debug_mode;
            self.store.save(&config)?;
            self.state.config = config;
            Ok(())
        }
    }

    fn on_disk(path: &Path) -> AiSettings {
        copilot_settings::current(path).unwrap()
    }

    /// A request from `window`: the endpoint and key its network callback would get, if it runs.
    fn request(window: &Window, keys: &FakeKeys) -> anyhow::Result<(String, String)> {
        let shown = Shown::of(&window.store, &window.state);
        with_key_from(&shown, keys, |settings, key| {
            Ok((settings.endpoint.clone(), key.to_owned()))
        })
    }

    fn route(window: &Window, endpoint: &str) -> AiSettings {
        AiSettings {
            endpoint: endpoint.into(),
            ..window.ai().clone()
        }
    }

    fn save_route(
        window: &mut Window,
        keys: &FakeKeys,
        endpoint: &str,
        key: &str,
    ) -> std::result::Result<(), Refusal> {
        let route = route(window, endpoint);
        window.save(|path, expected| {
            save_route_and_key(path, expected, keys, &route, key, Account::Other)
        })
    }

    const A: &str = "https://a.example.net/v1";
    const B: &str = "https://b.example.net/v1";

    #[test]
    fn the_same_account_question_is_asked_only_for_a_replaced_key_with_the_copilot_shown() {
        let typed = typed_form;
        assert!(asks_account(&typed(Some(true), "fake-new", None), true));
        assert!(!asks_account(&typed(Some(true), "fake-new", None), false));
        assert!(
            !asks_account(&typed(Some(false), "fake-new", None), true),
            "a first key"
        );
        assert!(
            !asks_account(&typed(None, "fake-new", None), true),
            "not known yet"
        );
        assert!(!asks_account(&typed(Some(true), "  ", None), true));

        for (form, asked, account) in [
            (
                typed(Some(true), "fake-new", Some(true)),
                true,
                Account::Same,
            ),
            (
                typed(Some(true), "fake-new", Some(false)),
                true,
                Account::Other,
            ),
            (typed(Some(true), "fake-new", None), true, Account::Other),
            (
                typed(Some(true), "fake-new", Some(true)),
                false,
                Account::Other,
            ),
            (
                typed(Some(false), "fake-new", Some(true)),
                true,
                Account::Other,
            ),
        ] {
            assert_eq!(key_account(&form, asked), account);
        }
    }

    /// Settings say a change starts new copilot conversations exactly when the saved recipient
    /// changes: a confirmed rotation keeps it, another account or an endpoint edit does not.
    #[test]
    fn the_recipient_notice_matches_what_the_save_commits() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.json");
        let keys = FakeKeys::default();
        let mut window = window_with_a_key(&path, &keys);
        let committed = || committed_recipient(&path, &keys);

        let cases: [(&str, Option<&str>, Option<bool>, bool); 5] = [
            ("fake-key-two", None, Some(true), false),
            ("fake-key-three", None, Some(false), true),
            ("fake-key-four", None, None, true),
            ("", Some(B), None, true),
            ("", None, None, false),
        ];
        for (key, endpoint, same_account, changes) in cases {
            *form_mut(&mut window.state) = Form {
                endpoint: endpoint.map(Into::into),
                model: Some("another-model".into()),
                ..typed_form(Some(true), key, same_account)
            };
            assert_eq!(
                changes_recipient(&window.state, true),
                changes,
                "{key} {endpoint:?} {same_account:?}"
            );
            let before = committed();
            let (route, key, account) = take_save(&mut window.state, true);
            window
                .save(|path, expected| {
                    save_route_and_key(path, expected, &keys, &route, &key, account)
                })
                .unwrap();
            assert_eq!(committed() != before, changes, "{} {endpoint:?}", *key);
        }
        // Without the question every new key is another account.
        *form_mut(&mut window.state) = typed_form(Some(true), "fake-key-five", Some(true));
        assert!(changes_recipient(&window.state, false));
    }

    /// A form with `key` typed and, if given, the answer for it.
    fn typed_form(key_saved: Option<bool>, key: &str, answer: Option<bool>) -> Form {
        let mut form = Form {
            key_saved,
            ..Form::default()
        };
        form.draft.edit(key.into());
        if let Some(same) = answer {
            form.draft.answer(same);
        }
        form
    }

    /// A custom provider with a first key saved, and the form knowing it.
    fn window_with_a_key(path: &Path, keys: &FakeKeys) -> Window {
        let mut window = Window::open(path);
        window.choose("custom");
        let first = AiSettings {
            model: "first-model".into(),
            ..route(&window, A)
        };
        window
            .save(|path, expected| {
                save_route_and_key(path, expected, keys, &first, "fake-key-one", Account::Other)
            })
            .unwrap();
        form_mut(&mut window.state).key_saved = Some(true);
        window
    }

    fn committed_recipient(path: &Path, keys: &FakeKeys) -> String {
        copilot_settings::read_committed(path, keys)
            .unwrap()
            .recipient()
            .to_owned()
    }

    /// Saves what the form holds, as Save does.
    fn save_form(window: &mut Window, keys: &FakeKeys) -> std::result::Result<(), Refusal> {
        let (route, key, account) = take_save(&mut window.state, true);
        window
            .save(|path, expected| save_route_and_key(path, expected, keys, &route, &key, account))
    }

    /// Slice 5 review 2, finding 1: a Yes belongs to the key it was given for. Clearing and
    /// retyping, or replacing the text, asks again; so does a reload. Saving the later key without
    /// a new Yes starts new conversations.
    #[test]
    fn a_same_account_answer_belongs_to_the_key_it_was_given_for() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.json");
        let keys = FakeKeys::default();
        let mut window = window_with_a_key(&path, &keys);
        let account = |window: &Window| key_account(form(&window.state), true);
        fn draft(window: &mut Window) -> &mut KeyDraft {
            &mut form_mut(&mut window.state).draft
        }

        draft(&mut window).edit("fake-replacement-one".into());
        draft(&mut window).answer(true);
        assert_eq!(account(&window), Account::Same);
        // The field reporting the same text again changes nothing.
        draft(&mut window).edit("fake-replacement-one".into());
        assert_eq!(account(&window), Account::Same);

        // Clear, then type another key: asked again, and unanswered it is another account.
        draft(&mut window).edit(String::new());
        assert!(!asks_account(form(&window.state), true));
        draft(&mut window).edit("fake-replacement-two".into());
        assert!(asks_account(form(&window.state), true));
        assert_eq!(draft(&mut window).same_account(), None);
        assert_eq!(account(&window), Account::Other);

        // Retyping the very key that was confirmed is a new draft too.
        draft(&mut window).edit("fake-replacement-one".into());
        assert_eq!(account(&window), Account::Other);

        // A direct replacement, one keystroke or a paste, drops the answer.
        draft(&mut window).answer(true);
        draft(&mut window).edit("fake-replacement-onex".into());
        assert_eq!(account(&window), Account::Other);

        // A reload after a stale request forgets the draft and its answer.
        draft(&mut window).answer(true);
        forget_key_drafts(form_mut(&mut window.state));
        assert_eq!(
            (
                form(&window.state).draft.key(),
                form(&window.state).draft.same_account()
            ),
            ("", None)
        );
        draft(&mut window).edit("fake-replacement-three".into());
        assert_eq!(account(&window), Account::Other);

        // The review's replay: Yes for one key, clear, type another, save without a new Yes.
        draft(&mut window).edit("fake-replacement-four".into());
        draft(&mut window).answer(true);
        draft(&mut window).edit(String::new());
        draft(&mut window).edit("fake-replacement-five".into());
        let before = committed_recipient(&path, &keys);
        save_form(&mut window, &keys).unwrap();
        assert_ne!(
            committed_recipient(&path, &keys),
            before,
            "the old conversations are not resumable with an unconfirmed key"
        );
        assert_eq!(
            form(&window.state).draft.key(),
            "",
            "the save took the draft"
        );
    }

    /// Slice 5 review 2, finding 2: choosing a provider saves at once, so a switch that would
    /// start new copilot conversations waits for the person to confirm it.
    #[test]
    fn a_provider_switch_that_starts_new_conversations_is_confirmed_first() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.json");
        let keys = FakeKeys::default();
        let mut window = window_with_a_key(&path, &keys);
        let recipient = |path: &Path| copilot_settings::recipient_of(&on_disk(path), true);
        let before = recipient(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();

        assert_eq!(
            provider_choice(&window.state, "custom", true),
            ProviderChoice::Unchanged
        );
        assert_eq!(
            provider_choice(&window.state, "openai", true),
            ProviderChoice::Confirm
        );
        assert_eq!(
            provider_choice(&window.state, "openai", false),
            ProviderChoice::Save,
            "without the copilot it saves at once, as before"
        );
        assert_eq!(
            provider_choice(&window.state, "", true),
            ProviderChoice::Save,
            "Off sends nothing anywhere"
        );

        // Picked, it waits; picking the saved provider again cancels it.
        assert_eq!(
            pick_provider(&mut window.state, "openai".into(), true),
            None
        );
        assert_eq!(form(&window.state).provider.as_deref(), Some("openai"));
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "nothing saved yet");
        assert_eq!(
            pick_provider(&mut window.state, "custom".into(), true),
            None
        );
        assert_eq!(form(&window.state).provider, None);

        // Confirmed, the switch does start new conversations.
        pick_provider(&mut window.state, "openai".into(), true);
        let confirmed = form_mut(&mut window.state).provider.take().unwrap();
        window.choose(&confirmed);
        assert_ne!(recipient(&path), Some(before));

        // Settings without a route have no conversations to lose.
        let fresh = Window::open(&folder.path().join("fresh.json"));
        assert_eq!(
            provider_choice(&fresh.state, "custom", true),
            ProviderChoice::Save
        );
    }

    /// Slice 5 review 2, finding 2: a new endpoint is contacted with the key when the copilot
    /// starts, before any message, so Settings says so before it is saved.
    #[test]
    fn a_new_endpoint_is_explained_before_saving() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.json");
        let keys = FakeKeys::default();
        let mut window = window_with_a_key(&path, &keys);
        let mut edit = |endpoint: Option<&str>| {
            form_mut(&mut window.state).endpoint = endpoint.map(Into::into);
            (
                changes_endpoint(&window.state, true),
                changes_endpoint(&window.state, false),
            )
        };
        assert_eq!(edit(None), (false, false));
        assert_eq!(edit(Some(B)), (true, false));
        assert_eq!(edit(Some(&format!("  {B} "))), (true, false));
        assert_eq!(edit(Some(A)), (false, false), "the saved endpoint");
        assert_eq!(edit(Some("   ")), (false, false));
    }

    /// A save that fails takes the answer with the key, so the retry needs a fresh Yes. A
    /// confirmed rotation still keeps the recipient.
    #[test]
    fn a_retry_after_a_failed_save_asks_again() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.json");
        let keys = FakeKeys::default();
        let mut window = window_with_a_key(&path, &keys);
        let before = committed_recipient(&path, &keys);
        let failing = FakeKeys {
            fail_writes: true,
            ..FakeKeys::default()
        };

        *form_mut(&mut window.state) = typed_form(Some(true), "fake-rotated", Some(true));
        assert!(matches!(
            save_form(&mut window, &failing),
            Err(Refusal::Failed(_))
        ));
        assert_eq!(form(&window.state).draft.key(), "");
        assert_eq!(form(&window.state).draft.same_account(), None);

        // The person types the key again: unanswered, it would be another account.
        form_mut(&mut window.state)
            .draft
            .edit("fake-rotated".into());
        assert_eq!(key_account(form(&window.state), true), Account::Other);
        // A fresh Yes makes it a rotation that keeps the conversations.
        form_mut(&mut window.state).draft.answer(true);
        save_form(&mut window, &keys).unwrap();
        assert_eq!(committed_recipient(&path, &keys), before);
        assert_eq!(keys.read("custom").unwrap().as_str(), "fake-rotated");
    }

    /// Slice 4 follow-up review, finding 1: Save with a new endpoint and a new key is one key
    /// update, so the file never holds the new endpoint beside the old key without the flag.
    #[test]
    fn save_with_a_key_is_one_key_update() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.json");
        let keys = FakeKeys::default();
        let mut a = Window::open(&path);
        a.choose("custom");
        save_route(&mut a, &keys, A, "fake-key-a").unwrap();
        let before = on_disk(&path);
        save_route(&mut a, &keys, B, "fake-key-b").unwrap();
        let after = on_disk(&path);
        assert_eq!(
            (
                after.endpoint.as_str(),
                after.revision,
                after.key_generation,
                after.key_update_pending
            ),
            (B, before.revision + 1, before.key_generation + 1, false),
            "one update, not a route save and then a key update"
        );
        // A route-only save is still a settings save.
        save_route(&mut a, &keys, A, "").unwrap();
        let only_route = on_disk(&path);
        assert_eq!(
            (only_route.revision, only_route.key_generation),
            (after.revision + 1, after.key_generation)
        );
        assert_eq!(request(&a, &keys).unwrap(), (A.into(), "fake-key-b".into()));
    }

    /// Slice 4 follow-up review, finding 2: Test connection, List models, Ask, Explain and
    /// Investigate read the pair their window shows. A stale or pending request never reaches
    /// its network callback, and is not sent to the newer settings either.
    #[test]
    fn stale_and_pending_requests_never_reach_the_network() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.json");
        let keys = FakeKeys::default();
        let mut a = Window::open(&path);
        a.choose("custom");
        save_route(&mut a, &keys, A, "fake-key-a").unwrap();
        assert_eq!(request(&a, &keys).unwrap(), (A.into(), "fake-key-a".into()));

        let mut b = Window::open(&path);
        save_route(&mut b, &keys, B, "fake-key-b").unwrap();
        let error = request(&a, &keys).unwrap_err();
        assert!(refused_as_stale(&error), "{error:#}");
        assert_eq!(request(&b, &keys).unwrap(), (B.into(), "fake-key-b".into()));

        // B's next replacement fails half-way: no window gets a pair until the key is entered.
        let failing = FakeKeys {
            fail_writes: true,
            ..FakeKeys::default()
        };
        assert!(matches!(
            save_route(&mut b, &failing, A, "fake-key-c"),
            Err(Refusal::Failed(_))
        ));
        assert!(b.ai().key_update_pending, "the window shows the flag");
        let error = request(&b, &keys).unwrap_err();
        assert!(
            error.is::<copilot_settings::KeyUpdatePending>(),
            "{error:#}"
        );
        a.state.adopt_ai_settings(&a.store, on_disk(&path));
        let error = request(&a, &keys).unwrap_err();
        assert!(
            error.is::<copilot_settings::KeyUpdatePending>(),
            "{error:#}"
        );
        save_route(&mut b, &keys, A, "fake-key-c").unwrap();
        assert_eq!(request(&b, &keys).unwrap(), (A.into(), "fake-key-c".into()));
    }

    /// A key the keychain cannot give is no obstacle for a provider whose key is optional, and
    /// models are listed before a model is chosen.
    #[test]
    fn optional_keys_and_model_lists_still_work() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.json");
        let mut a = Window::open(&path);
        a.choose("ollama");
        let locked = FakeKeys {
            fail_reads: true,
            ..FakeKeys::default()
        };
        let shown = Shown::of(&a.store, &a.state);
        with_key_from(&shown, &locked, |settings, key| {
            assert!(key.is_empty());
            settings.model_list_connection(key).map(drop)
        })
        .unwrap();

        let keys = FakeKeys::default();
        a.choose("openai");
        a.save_key(&keys, "fake-key").unwrap();
        let shown = Shown::of(&a.store, &a.state);
        with_key_from(&shown, &keys, |settings, key| {
            assert!(settings.model.is_empty());
            settings.model_list_connection(key).map(drop)
        })
        .unwrap();
        let error = with_key_from(&shown, &locked, |_, _| Ok(())).unwrap_err();
        assert!(error.to_string().contains("locked"), "{error:#}");
    }

    /// Slice 4 review, through the app's own writers: window A shows OpenAI while window B
    /// switches to Anthropic and saves its key. A's key and removal are refused untouched, A then
    /// shows Anthropic, and its other preferences still save with the counters intact.
    #[test]
    fn a_stale_window_cannot_write_or_remove_another_providers_key() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.json");
        let keys = FakeKeys::default();
        let mut a = Window::open(&path);
        a.choose("openai");
        let mut b = Window::open(&path);
        b.choose("anthropic");
        b.save_key(&keys, "fake-key-b").unwrap();
        assert_eq!(keys.changes(), ["write anthropic"]);
        let committed = on_disk(&path);
        let bytes = std::fs::read(&path).unwrap();

        assert_eq!(a.ai().provider, "openai");
        let mut stale = Window::open(&path);
        stale.state.config.settings.ai = a.ai().clone();
        assert_eq!(stale.save_key(&keys, "fake-key-a"), Err(Refusal::Stale));
        let mut stale_removal = Window::open(&path);
        stale_removal.state.config.settings.ai = a.ai().clone();
        assert_eq!(
            stale_removal.save(|path, expected| remove_key(path, expected, &keys)),
            Err(Refusal::Stale)
        );
        assert_eq!(a.save_key(&keys, "fake-key-a"), Err(Refusal::Stale));
        assert!(keys.changes().is_empty(), "no keychain change");
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "nothing written");
        assert_eq!(keys.read("anthropic").unwrap().as_str(), "fake-key-b");

        // A was shown the settings as they are, and saves the rest of its preferences as before.
        assert_eq!(*a.ai(), committed);
        a.toggle_debug_mode().unwrap();
        assert_eq!(on_disk(&path), committed, "the counters are kept");
        a.save_key(&keys, "fake-key-a").unwrap();
        assert_eq!(keys.changes(), ["write anthropic"]);
        a.save(|path, expected| remove_key(path, expected, &keys))
            .unwrap();
        assert_eq!(keys.changes(), ["delete anthropic"]);
    }

    /// A same-provider endpoint change in another window makes this window's key edit stale.
    #[test]
    fn a_stale_window_cannot_key_another_endpoint() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.json");
        let keys = FakeKeys::default();
        let mut a = Window::open(&path);
        a.choose("custom");
        let mut b = Window::open(&path);
        let mut route = b.ai().clone();
        route.endpoint = "https://two.example.net/v1".into();
        b.save(|path, expected| {
            save_route_and_key(path, expected, &keys, &route, "", Account::Other)
        })
        .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let mut typed = a.ai().clone();
        typed.endpoint = "https://one.example.net/v1".into();
        let result = a.save(|path, expected| {
            save_route_and_key(
                path,
                expected,
                &keys,
                &typed,
                "fake-key-for-one",
                Account::Other,
            )
        });
        assert_eq!(result, Err(Refusal::Stale));
        assert!(keys.changes().is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(a.ai().endpoint, "https://two.example.net/v1");
    }

    #[test]
    fn switching_to_a_provider_without_a_key_deselects_old_conversations() {
        use super::super::copilot_thread::{Report, apply};
        use crate::automation::copilot_panel::tests::Bench;

        let bench = Bench::new();
        let ui = &bench.ui;
        ui.state.revise(|s| {
            s.copilot_panel.composer = "unsent".into();
            let mut parked = ServerSession::new(String::new());
            parked.copilot_panel.select();
            s.parked.insert(Some("other".into()), parked);
            let mut same = s.config.settings.ai.clone();
            same.model = "deepseek-flash".into();
            s.adopt_ai_settings(&ui.store, same);
            assert_eq!(s.copilot_panel.conversation.as_deref(), Some("S1"));
            let mut ai = s.config.settings.ai.clone();
            copilot_settings::switch_provider(&mut ai, "openai");
            let missing = ai.connection("").err().unwrap().to_string();
            s.adopt_ai_settings(&ui.store, ai);
            apply(s, Report::Destination(None));
            apply(s, Report::Phase(copilot_panel::Phase::Failed(missing)));
            // A late response must not put an old selection back, even on an inactive tab.
            for (server, revision) in [("server-1", 0), ("other", 1)] {
                apply(
                    s,
                    Report::Shown {
                        server: server.into(),
                        revision,
                        session: "S1".into(),
                    },
                );
            }
            let parked = &s.parked[&Some("other".into())].copilot_panel;
            for panel in [&s.copilot_panel, parked] {
                assert!(panel.conversation.is_none() && !panel.selecting && panel.resumed);
            }
            assert_eq!(s.copilot_panel.composer, "unsent");
            assert!(s.copilot.views.contains_key("S1"));
        });
        if arcnix_core::automation::copilot::runtime::validated_platform() {
            let texts = bench.texts();
            assert!(
                texts
                    .iter()
                    .any(|t| t == "Enter an API key in Settings → Copilot"),
                "{texts:?}"
            );
        }
    }

    /// Changing providers, and turning the assistant off and on, keeps the counters moving
    /// forward; a window that missed the change is refused rather than writing old counters.
    #[test]
    fn provider_changes_keep_the_counters_and_an_old_window_cannot_reset_them() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.json");
        let keys = FakeKeys::default();
        let mut a = Window::open(&path);
        a.choose("openai");
        a.save_key(&keys, "fake-key-a").unwrap();
        let keyed = on_disk(&path);
        assert_eq!(
            (keyed.revision, keyed.key_generation, keyed.account),
            (2, 1, 1)
        );
        let mut old = Window::open(&path);
        a.choose("anthropic");
        a.choose("");
        a.choose("deepseek");
        let now = on_disk(&path);
        assert_eq!(
            (
                now.provider.as_str(),
                now.revision,
                now.key_generation,
                now.account
            ),
            ("deepseek", 5, 1, 1)
        );
        assert!(old.toggle_debug_mode().is_err(), "the store refuses it");
        assert_eq!(on_disk(&path), now);
        a.toggle_debug_mode().unwrap();
        assert_eq!(on_disk(&path), now);
    }
}
