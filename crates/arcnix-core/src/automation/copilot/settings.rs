//! The copilot's provider settings: the route Octos runs, who receives the conversations, and the
//! counters that tell a running runtime it is stale (design: Provider credentials and
//! configuration, Configuration freshness, Recipient binding).
//!
//! `settings.ai` keeps provider, model and endpoint, and the keychain keeps one key per provider,
//! as for Ask and Explain. Every change goes through this module, which bumps the settings
//! revision. A key change spans two saves and a keychain write, so it holds
//! `credential-update.lock`, beside the configuration file, for the whole sequence. Configure reads
//! the settings and the key under the same lock, so it always gets one committed pair.
//!
//! Every read and write here uses its own handle on the configuration file. A window that keeps
//! its configuration in memory reloads it after a change made here; until then its own save is
//! refused as stale by the store.
use std::fmt;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;
use serde_json::json;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::runtime::Route;
use crate::automation::ai::AiSettings;
use crate::config::model::AppConfig;
use crate::config::store::{ConfigStore, Publication, PublicationLost};

/// The lock that serializes key updates, and their recovery, across Arcnix processes.
pub const CREDENTIAL_LOCK: &str = "credential-update.lock";

/// Where API keys are kept: the system keychain in the app, one item per provider. Tests use fake
/// keys only (R-1).
pub trait KeyStore {
    /// The key saved for `provider`, empty when there is none.
    fn read(&self, provider: &str) -> Result<Zeroizing<String>>;
    fn write(&self, provider: &str, key: &str) -> Result<()>;
    fn delete(&self, provider: &str) -> Result<()>;
}

/// The settings revision, key generation and pending flag as they are on disk now. Checkpoints
/// compare these with the launch snapshot without taking the lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Freshness {
    pub revision: u64,
    pub key_generation: u64,
    pub key_update_pending: bool,
}
impl Freshness {
    fn of(ai: &AiSettings) -> Self {
        Self {
            revision: ai.revision,
            key_generation: ai.key_generation,
            key_update_pending: ai.key_update_pending,
        }
    }
}

/// Reads the counters from the configuration file at `path`.
pub fn freshness(path: &Path) -> Result<Freshness> {
    Ok(Freshness::of(&current(path)?))
}

/// `settings.ai` as it is on disk now, for an editor to start from.
pub fn current(path: &Path) -> Result<AiSettings> {
    Ok(ConfigStore::at(path.to_path_buf()).load()?.settings.ai)
}

/// What an editor showed when the person made a change: the provider and the settings revision.
/// A change or key made against an older view is refused before anything is written, so a stale
/// editor never writes or removes another provider's key, or overwrites another window's choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expected {
    pub provider: String,
    pub revision: u64,
}
impl Expected {
    pub fn of(settings: &AiSettings) -> Self {
        Self {
            provider: settings.provider.clone(),
            revision: settings.revision,
        }
    }

    fn check(&self, settings: &AiSettings) -> Result<()> {
        if (settings.provider.as_str(), settings.revision)
            != (self.provider.as_str(), self.revision)
        {
            return Err(StaleEdit.into());
        }
        Ok(())
    }
}

/// The settings changed since the editor read them. Nothing was written: reload and try again.
#[derive(Debug)]
pub struct StaleEdit;
impl fmt::Display for StaleEdit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "The AI settings were changed in another window. They were reloaded: try again.",
        )
    }
}
impl std::error::Error for StaleEdit {}

/// A key update did not finish: the keychain may hold the old key or the new one, so neither is
/// paired with the settings until the key is entered again.
#[derive(Debug)]
pub struct KeyUpdatePending;
impl fmt::Display for KeyUpdatePending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "The API key was being changed when Arcnix stopped. Enter it again in Settings.",
        )
    }
}
impl std::error::Error for KeyUpdatePending {}

/// Configure's input (design: Profile lifecycle, step 1): the settings at one revision, the key for
/// that revision's key generation, the route they select and its recipient, read together under
/// the lock.
pub struct Committed {
    settings: AiSettings,
    key: Zeroizing<String>,
    route: Route,
    recipient: String,
    source: PathBuf,
}
impl Committed {
    pub fn settings(&self) -> &AiSettings {
        &self.settings
    }

    pub fn route(&self) -> &Route {
        &self.route
    }

    pub fn recipient(&self) -> &str {
        &self.recipient
    }

    /// The key, for the child's environment only, and only when the route is keyed.
    pub fn key(&self) -> Option<&str> {
        self.route.keyed.then_some(self.key.as_str())
    }

    /// The counters this input was read at.
    pub fn freshness(&self) -> Freshness {
        Freshness::of(&self.settings)
    }

    /// The counters as they are on disk now.
    pub fn current(&self) -> Result<Freshness> {
        freshness(&self.source)
    }
}
impl fmt::Debug for Committed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Committed")
            .field("route", &self.route)
            .field("freshness", &self.freshness())
            .field("recipient", &self.recipient)
            .finish_non_exhaustive()
    }
}

/// Holds `credential-update.lock`. The OS releases it if its holder dies.
struct CredentialLock {
    _file: File,
}
impl CredentialLock {
    fn take(config: &Path) -> Result<Self> {
        let folder = config
            .parent()
            .context("The configuration file has no folder")?;
        fs::create_dir_all(folder)?;
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(folder.join(CREDENTIAL_LOCK))
            .context("Cannot open the credential lock")?;
        file.lock().context("Cannot lock the credentials")?;
        Ok(Self { _file: file })
    }
}

/// Loads, changes and saves the configuration. Under the credential lock no other process changes
/// `settings.ai`, but other settings may change between load and save, so a refused save is tried
/// again on a fresh load.
fn update(
    store: &ConfigStore,
    change: impl Fn(&mut AppConfig) -> Result<()>,
) -> Result<(AppConfig, Publication)> {
    let mut attempts = 0;
    loop {
        let mut config = store.load()?;
        change(&mut config)?;
        match store.save_with_status(&config) {
            // A published change must never be retried as a competing edit.
            Ok(publication) => return Ok((config, publication)),
            Err(error) if attempts < 3 && !error.is::<PublicationLost>() => attempts += 1,
            Err(error) => return Err(error),
        }
    }
}

/// Saves a change to provider, model or endpoint, made in an editor that showed `expected`. A real
/// change gets the next revision; nothing is saved otherwise. Returns the saved configuration,
/// whose revision a key update that follows expects.
pub fn save_settings(
    config_path: &Path,
    expected: &Expected,
    change: impl Fn(&mut AiSettings),
) -> Result<AppConfig> {
    let _lock = CredentialLock::take(config_path)?;
    let store = ConfigStore::at(config_path.to_path_buf());
    update(&store, |config| {
        let ai = &mut config.settings.ai;
        expected.check(ai)?;
        let before = (ai.provider.clone(), ai.model.clone(), ai.endpoint.clone());
        let counters = (Freshness::of(ai), ai.account);
        change(ai);
        ensure!(
            (Freshness::of(ai), ai.account) == counters,
            "The copilot's counters change only through a settings or key update"
        );
        if (ai.provider.clone(), ai.model.clone(), ai.endpoint.clone()) != before {
            ai.revision += 1;
        }
        ai.validate()
    })
    .map(|(config, _)| config)
}

/// Switches to `provider`, or off when it is empty, starting from the preset's model and endpoint.
/// The counters stay, so a later choice never starts them from zero again.
pub fn switch_provider(ai: &mut AiSettings, provider: &str) {
    *ai = AiSettings {
        provider: provider.into(),
        revision: ai.revision,
        key_generation: ai.key_generation,
        key_update_pending: ai.key_update_pending,
        account: ai.account,
        ..AiSettings::default()
    };
}

/// The AI settings a configuration restore writes: the backup's provider, model and endpoint, with
/// the local key generation and account. An interrupted update on either side requires a new
/// key decision: a backup can contain a new endpoint whose key was never written.
pub fn restored(backup: &AiSettings, current: &AiSettings) -> AiSettings {
    let route = |ai: &AiSettings| (ai.provider.clone(), ai.model.clone(), ai.endpoint.clone());
    let pending = current.key_update_pending || backup.key_update_pending;
    let changed = route(backup) != route(current) || pending != current.key_update_pending;
    AiSettings {
        provider: backup.provider.clone(),
        model: backup.model.clone(),
        endpoint: backup.endpoint.clone(),
        revision: current.revision + u64::from(changed),
        key_generation: current.key_generation,
        key_update_pending: pending,
        account: current.account,
    }
}

/// How a new key relates to the one it replaces (design: Recipient binding).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Account {
    /// The same account: a rotation. The recipient stays.
    Same,
    /// Another account, or not sure: a new recipient.
    Other,
}

/// A key update, from any window (design: Configuration freshness, One writer for credentials):
/// under the lock, save the next revision with the pending flag, write the keychain item, then save
/// the next key generation with the flag cleared. A failure in between leaves the flag set, and
/// nothing launches until the key is entered again. `key` empty removes it.
///
/// `expected` is what the editor showed. The settings on disk must still be at that provider and
/// revision, or the update is refused as a [`StaleEdit`] before the counters, the flag or the
/// keychain are touched. A flag left by an update that died is no obstacle: the editor reloads,
/// sees it, and enters the key again at the current revision.
pub fn save_key(
    config_path: &Path,
    keys: &dyn KeyStore,
    expected: &Expected,
    key: &str,
    account: Account,
) -> Result<AppConfig> {
    update_key(config_path, keys, expected, &|_| {}, key, account)
}

/// A change to provider, model or endpoint saved together with a new key, as one key update:
/// the first save already holds the new route with the pending flag, so no reader ever pairs the
/// new route with the old key, or the old route with the new one. Under the lock a reader sees
/// the old pair, waits, or sees the new pair; without it, it sees the flag and refuses. A failure
/// before the last save leaves the flag set, and the pair is refused until the key is entered
/// again.
pub fn save_settings_and_key(
    config_path: &Path,
    keys: &dyn KeyStore,
    expected: &Expected,
    change: impl Fn(&mut AiSettings),
    key: &str,
    account: Account,
) -> Result<AppConfig> {
    update_key(config_path, keys, expected, &change, key, account)
}

fn update_key(
    config_path: &Path,
    keys: &dyn KeyStore,
    expected: &Expected,
    change: &dyn Fn(&mut AiSettings),
    key: &str,
    account: Account,
) -> Result<AppConfig> {
    let _lock = CredentialLock::take(config_path)?;
    let store = ConfigStore::at(config_path.to_path_buf());
    let (pending, publication) = update(&store, |config| {
        let ai = &mut config.settings.ai;
        expected.check(ai)?;
        let counters = (Freshness::of(ai), ai.account);
        change(ai);
        ensure!(
            (Freshness::of(ai), ai.account) == counters,
            "The copilot's counters change only through a settings or key update"
        );
        ensure!(!ai.is_off(), "Choose an AI provider in Settings");
        ai.revision += 1;
        ai.key_update_pending = true;
        ai.account = account_after(ai, account);
        ai.validate()
    })?;
    // Only this save gates a keychain mutation. A provider change may preserve a
    // pending flag from an earlier interruption without touching the keychain.
    publication.require_sync()?;
    let provider = &pending.settings.ai.provider;
    let revision = pending.settings.ai.revision;
    if key.is_empty() {
        keys.delete(provider)?;
    } else {
        keys.write(provider, key)?;
    }
    update(&store, |config| {
        let ai = &mut config.settings.ai;
        ensure!(
            ai.key_update_pending && ai.provider == *provider && ai.revision == revision,
            "The AI settings changed during a key update"
        );
        ai.key_generation += 1;
        ai.key_update_pending = false;
        Ok(())
    })
    .map(|(config, _)| config)
}

/// Settings and key for one request from a window that shows `expected`, read as a pair under
/// the lock, so a key update is wholly before or after them. Refuses settings another window
/// has changed since ([`StaleEdit`]): a request is never sent to a route its window did not show.
/// Refuses an unfinished key update ([`KeyUpdatePending`]). The key is read only when a provider
/// is chosen, and a keychain error comes back with the settings, since a provider whose key is
/// optional works without it. The lock is released before the request goes out.
pub fn read_for_request(
    config_path: &Path,
    keys: &dyn KeyStore,
    expected: &Expected,
) -> Result<(AiSettings, Result<Zeroizing<String>>)> {
    let _lock = CredentialLock::take(config_path)?;
    let settings = current(config_path)?;
    expected.check(&settings)?;
    if settings.key_update_pending {
        return Err(KeyUpdatePending.into());
    }
    let key = if settings.is_off() {
        Ok(Zeroizing::default())
    } else {
        keys.read(&settings.provider)
    };
    Ok((settings, key))
}

/// Configure step 1: the settings at one revision and the key for its key generation, read under
/// the lock. Refused while a key update is unfinished.
pub fn read_committed(config_path: &Path, keys: &dyn KeyStore) -> Result<Committed> {
    let _lock = CredentialLock::take(config_path)?;
    let settings = ConfigStore::at(config_path.to_path_buf())
        .load()?
        .settings
        .ai;
    if settings.key_update_pending {
        return Err(KeyUpdatePending.into());
    }
    ensure!(!settings.is_off(), "Choose an AI provider in Settings");
    let key = keys.read(&settings.provider)?;
    settings.connection(&key)?;
    let route = route(&settings, !key.is_empty())?;
    let recipient = recipient(&settings, &route)?;
    Ok(Committed {
        settings,
        key,
        route,
        recipient,
        source: config_path.to_path_buf(),
    })
}

/// The presets the copilot offers in its first release (owner decision 10, Dec 18): together they
/// cover every request shape a keyed provider uses. Another preset is added only after it passes
/// the owner's real-provider checklist. Ask and Explain keep every preset.
pub const COPILOT_PRESETS: [&str; 4] = ["deepseek", "openai", "anthropic", "gemini"];

/// Why the copilot cannot use `settings`' provider, if it cannot. Nothing switches to another
/// provider: the person chooses one in Settings.
pub fn available(settings: &AiSettings) -> Result<()> {
    let preset = settings
        .preset()
        .context("Choose an AI provider in Settings")?;
    if COPILOT_PRESETS.contains(&preset.id) {
        return Ok(());
    }
    bail!(
        "The copilot does not work with {label} yet. Choose DeepSeek, OpenAI, Anthropic or Gemini in Settings to use it. Ask and Explain still work with {label}.",
        label = preset.label
    )
}

/// The Octos route for a preset (design: Provider mapping). `keyed` says whether a key is saved,
/// which decides between Custom's two routes. It maps every preset; [`available`] decides which
/// ones the copilot uses.
pub fn route(settings: &AiSettings, keyed: bool) -> Result<Route> {
    let preset = settings
        .preset()
        .context("Choose an AI provider in Settings")?;
    let native = |family: &str| Route {
        family: family.into(),
        model: settings.model().into(),
        base_url: None,
        api_type: None,
        keyed: true,
    };
    let at = |family: &str, api_type: Option<&str>, keyed: bool| Route {
        family: family.into(),
        model: settings.model().into(),
        base_url: Some(settings.endpoint().into()),
        api_type: api_type.map(Into::into),
        keyed,
    };
    let route = match preset.id {
        "anthropic" | "openai" | "gemini" | "deepseek" | "groq" | "openrouter" | "zhipu" => {
            native(preset.id)
        }
        "qwen" => native("dashscope"),
        "moonshot" => at("moonshot", None, true),
        "mistral" | "xai" | "azure" => at("custom", Some("openai"), true),
        "ollama" => at("ollama", None, false),
        "custom" if keyed => at("custom", Some("openai"), true),
        "custom" => at("local", None, false),
        other => bail!("The copilot does not support the provider {other}"),
    };
    ensure!(!route.model.is_empty(), "Enter a model in Settings");
    #[cfg(feature = "test-support")]
    let route = redirected_for_test(route);
    Ok(route)
}

/// The synthetic provider matrix (R-2 preparation) only: with `ARCNIX_TEST_PROVIDER_BASE_URL` set,
/// every route goes to that loopback endpoint instead, keeping its family, model, API type and
/// key, so no preset's synthetic key ever reaches the provider's real host. Built only with the
/// `test-support` feature, which no release build enables.
#[cfg(feature = "test-support")]
fn redirected_for_test(mut route: Route) -> Route {
    if let Ok(base_url) = std::env::var("ARCNIX_TEST_PROVIDER_BASE_URL") {
        let loopback = Url::parse(&base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .and_then(|host| host.parse::<std::net::IpAddr>().ok())
            .is_some_and(|ip| ip.is_loopback());
        assert!(loopback, "the test endpoint must be a loopback address");
        route.base_url = Some(base_url);
    }
    route
}

/// The non-secret recipient ID (design: Recipient binding): the family, the normalized endpoint,
/// the model for routing services, and the account counter. It never includes the key.
pub fn recipient(settings: &AiSettings, route: &Route) -> Result<String> {
    let url = Url::parse(settings.endpoint()).context("Enter the provider's endpoint URL")?;
    let endpoint = format!(
        "{}://{}:{}{}",
        url.scheme(),
        url.host_str().unwrap_or_default().to_ascii_lowercase(),
        url.port_or_known_default().unwrap_or_default(),
        url.path().trim_end_matches('/'),
    );
    // A routing service picks the company that receives the data by the model.
    let model = if settings.provider == "openrouter" {
        route.model.as_str()
    } else {
        ""
    };
    let identity = json!([route.family, endpoint, model, settings.account]).to_string();
    Ok(format!("{:x}", Sha256::digest(identity)))
}

/// Who receives what the copilot sends, as the person reads it: the provider, its model and
/// endpoint (design: How consent works, the card).
pub fn label(settings: &AiSettings) -> String {
    match settings.preset() {
        Some(preset) => format!(
            "{} · {} · {}",
            preset.label,
            settings.model,
            settings.endpoint()
        ),
        None => String::new(),
    }
}

/// The account counter a key update leaves: the same for a rotation, the next for another
/// account.
pub fn account_after(settings: &AiSettings, account: Account) -> u64 {
    match account {
        Account::Same => settings.account,
        Account::Other => settings.account + 1,
    }
}

/// The recipient `settings` would have, saved as they are with a key (`keyed`) or without one;
/// `None` when they make no route. Settings use it to say, before saving, that a change starts
/// copilot conversations afresh.
pub fn recipient_of(settings: &AiSettings, keyed: bool) -> Option<String> {
    let route = route(settings, keyed).ok()?;
    recipient(settings, &route).ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::Duration;

    use super::*;

    /// Fake keys in memory. A write can be made to fail, as a keychain can.
    #[derive(Default)]
    pub(crate) struct FakeKeys {
        pub(crate) keys: RefCell<HashMap<String, String>>,
        /// Every write and delete, in order.
        pub(crate) changes: RefCell<Vec<String>>,
        pub(crate) fail_writes: bool,
    }
    impl KeyStore for FakeKeys {
        fn read(&self, provider: &str) -> Result<Zeroizing<String>> {
            Ok(Zeroizing::new(
                self.keys
                    .borrow()
                    .get(provider)
                    .cloned()
                    .unwrap_or_default(),
            ))
        }
        fn write(&self, provider: &str, key: &str) -> Result<()> {
            self.changes.borrow_mut().push(format!("write {provider}"));
            ensure!(!self.fail_writes, "The keychain refused the key");
            self.keys.borrow_mut().insert(provider.into(), key.into());
            Ok(())
        }
        fn delete(&self, provider: &str) -> Result<()> {
            self.changes.borrow_mut().push(format!("delete {provider}"));
            self.keys.borrow_mut().remove(provider);
            Ok(())
        }
    }

    /// What an editor opened now would show.
    pub(crate) fn fresh(path: &Path) -> Expected {
        Expected::of(&current(path).unwrap())
    }

    /// Saves a key the way an editor opened now would.
    pub(crate) fn save_key_now(
        path: &Path,
        keys: &dyn KeyStore,
        key: &str,
        account: Account,
    ) -> Result<AppConfig> {
        save_key(path, keys, &fresh(path), key, account)
    }

    /// Saves a settings change the way an editor opened now would.
    pub(crate) fn save_settings_now(
        path: &Path,
        change: impl Fn(&mut AiSettings),
    ) -> Result<AppConfig> {
        save_settings(path, &fresh(path), change)
    }

    /// A configuration file with `settings.ai` set to `provider`, saved as a person would.
    pub(crate) fn config_with(
        folder: &Path,
        provider: &str,
        model: &str,
        endpoint: &str,
    ) -> PathBuf {
        let path = folder.join("config.json");
        save_settings_now(&path, |ai| {
            ai.provider = provider.into();
            ai.model = model.into();
            ai.endpoint = endpoint.into();
        })
        .unwrap();
        path
    }

    /// Upgrading from 0.7.4, the last release without the copilot: `config-0.7.4.json` was written
    /// by that version, with a provider and a key saved in Settings. The copilot uses them as they
    /// are, and what it saves later keeps the counters going.
    #[test]
    fn settings_saved_by_0_7_4_are_used_as_they_are() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.json");
        let written = include_str!("testdata/config-0.7.4.json");
        fs::write(&path, written).unwrap();
        let keys = FakeKeys::default();
        keys.write("deepseek", "fake-key-saved-by-0.7.4").unwrap();

        let settings = current(&path).unwrap();
        available(&settings).unwrap();
        let committed = read_committed(&path, &keys).unwrap();
        assert_eq!(committed.key(), Some("fake-key-saved-by-0.7.4"));
        assert_eq!(committed.route().family, "deepseek");
        // No model was chosen there, so the preset's own is used.
        assert!(!committed.route().model.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), written, "only read");

        save_settings_now(&path, |ai| ai.model = "deepseek-chat".into()).unwrap();
        let config = ConfigStore::at(path).load().unwrap();
        assert_eq!(
            (
                config.settings.ai.revision,
                config.settings.ai.key_generation
            ),
            (2, 1)
        );
        assert_eq!(config.servers[0].host, "server.example.net");
    }

    /// Owner decision 10: the copilot offers DeepSeek, OpenAI, Anthropic and Gemini; every other
    /// preset is refused with its name and the four, and every preset still maps to a route.
    #[test]
    fn the_copilot_offers_the_first_releases_four_providers() {
        let mut offered = Vec::new();
        for preset in crate::automation::ai::PRESETS {
            let settings = ai(preset.id, "m", "https://llm.example.net/v1");
            assert!(route(&settings, true).is_ok(), "{} still maps", preset.id);
            match available(&settings) {
                Ok(()) => offered.push(preset.id),
                Err(error) => {
                    let error = error.to_string();
                    assert!(error.contains(preset.label), "{error}");
                    assert!(
                        error.contains("DeepSeek, OpenAI, Anthropic or Gemini"),
                        "{error}"
                    );
                    assert!(error.contains("Ask and Explain"), "{error}");
                }
            }
        }
        offered.sort_unstable();
        assert_eq!(offered, ["anthropic", "deepseek", "gemini", "openai"]);
        assert!(available(&ai("", "", "")).is_err());
    }

    fn ai(provider: &str, model: &str, endpoint: &str) -> AiSettings {
        AiSettings {
            provider: provider.into(),
            model: model.into(),
            endpoint: endpoint.into(),
            ..AiSettings::default()
        }
    }

    #[test]
    fn every_preset_maps_to_the_designed_route() {
        let cases = [
            ("anthropic", true, "anthropic", None, None, true),
            ("openai", true, "openai", None, None, true),
            ("gemini", true, "gemini", None, None, true),
            ("deepseek", true, "deepseek", None, None, true),
            ("groq", true, "groq", None, None, true),
            ("openrouter", true, "openrouter", None, None, true),
            ("zhipu", true, "zhipu", None, None, true),
            ("qwen", true, "dashscope", None, None, true),
            (
                "moonshot",
                true,
                "moonshot",
                Some("https://api.moonshot.cn/v1"),
                None,
                true,
            ),
            (
                "mistral",
                true,
                "custom",
                Some("https://api.mistral.ai/v1"),
                Some("openai"),
                true,
            ),
            (
                "xai",
                true,
                "custom",
                Some("https://api.x.ai/v1"),
                Some("openai"),
                true,
            ),
        ];
        for (preset, keyed, family, base_url, api_type, route_keyed) in cases {
            let route = route(&ai(preset, "", ""), keyed).unwrap();
            assert_eq!(
                (
                    route.family.as_str(),
                    route.base_url.as_deref(),
                    route.api_type.as_deref(),
                    route.keyed
                ),
                (family, base_url, api_type, route_keyed),
                "{preset}"
            );
            assert!(!route.model.is_empty(), "{preset} has a default model");
        }
        let endpoint = "https://llm.example.net/v1";
        let custom = ai("custom", "m", endpoint);
        let keyed = route(&custom, true).unwrap();
        assert_eq!(
            (
                keyed.family.as_str(),
                keyed.api_type.as_deref(),
                keyed.keyed
            ),
            ("custom", Some("openai"), true)
        );
        let keyless = route(&custom, false).unwrap();
        assert_eq!(
            (
                keyless.family.as_str(),
                keyless.base_url.as_deref(),
                keyless.keyed
            ),
            ("local", Some(endpoint), false)
        );
        let ollama = route(&ai("ollama", "", ""), false).unwrap();
        assert_eq!(
            (
                ollama.family.as_str(),
                ollama.base_url.as_deref(),
                ollama.keyed
            ),
            ("ollama", Some("http://localhost:11434/v1"), false)
        );
        let azure = route(
            &ai("azure", "gpt", "https://r.openai.azure.com/openai/v1"),
            true,
        );
        assert_eq!(azure.unwrap().family, "custom");
        assert!(
            route(&ai("custom", "", endpoint), true).is_err(),
            "no model"
        );
        assert!(route(&ai("someday", "m", endpoint), true).is_err());
    }

    #[test]
    fn the_recipient_follows_family_endpoint_routing_model_and_account() {
        let id =
            |settings: &AiSettings| recipient(settings, &route(settings, true).unwrap()).unwrap();
        let base = ai("custom", "m1", "https://LLM.example.net:443/v1/");
        assert_eq!(
            id(&base),
            id(&ai("custom", "m1", "https://llm.example.net/v1"))
        );
        assert_eq!(
            id(&base),
            id(&ai("custom", "m2", "https://llm.example.net/v1"))
        );
        assert_ne!(
            id(&base),
            id(&ai("custom", "m1", "https://llm.example.net/v2"))
        );
        assert_ne!(
            id(&base),
            id(&ai("custom", "m1", "https://llm.example.net:8443/v1"))
        );
        assert_ne!(id(&base), id(&ai("mistral", "m1", "")));
        let openrouter = ai("openrouter", "a/model", "");
        assert_ne!(id(&openrouter), id(&ai("openrouter", "b/model", "")));
        let other_account = AiSettings {
            account: 1,
            ..base.clone()
        };
        assert_ne!(id(&base), id(&other_account));
    }

    #[test]
    fn settings_changes_bump_the_revision_and_nothing_else() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://llm.example.net/v1");
        let first = freshness(&path).unwrap();
        assert_eq!(first.revision, 1);
        save_settings_now(&path, |ai| ai.model = "m1".into()).unwrap();
        assert_eq!(freshness(&path).unwrap(), first, "no change, no revision");
        save_settings_now(&path, |ai| ai.model = "m2".into()).unwrap();
        assert_eq!(freshness(&path).unwrap().revision, 2);
        let error = save_settings_now(&path, |ai| ai.key_generation = 7).unwrap_err();
        assert!(error.to_string().contains("counters"), "{error}");
        assert_eq!(freshness(&path).unwrap().key_generation, 0);
    }

    #[test]
    fn a_key_update_commits_a_new_generation_and_keeps_or_changes_the_recipient() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://llm.example.net/v1");
        let keys = FakeKeys::default();
        save_key_now(&path, &keys, "fake-key-one", Account::Same).unwrap();
        let first = read_committed(&path, &keys).unwrap();
        assert_eq!(
            first.freshness(),
            Freshness {
                revision: 2,
                key_generation: 1,
                key_update_pending: false
            }
        );
        assert_eq!(first.key(), Some("fake-key-one"));
        assert!(!format!("{first:?}").contains("fake-key-one"));

        save_key_now(&path, &keys, "fake-key-two", Account::Same).unwrap();
        let rotated = read_committed(&path, &keys).unwrap();
        assert_eq!(rotated.freshness().key_generation, 2);
        assert_eq!(rotated.recipient(), first.recipient(), "a rotation");
        assert_eq!(rotated.key(), Some("fake-key-two"));

        save_key_now(&path, &keys, "fake-key-three", Account::Other).unwrap();
        let other = read_committed(&path, &keys).unwrap();
        assert_ne!(other.recipient(), first.recipient(), "another account");

        // Removing the key turns Custom into the keyless route.
        save_key_now(&path, &keys, "", Account::Same).unwrap();
        let keyless = read_committed(&path, &keys).unwrap();
        assert_eq!(
            (keyless.route().family.as_str(), keyless.key()),
            ("local", None)
        );
    }

    #[test]
    fn the_predicted_recipient_is_the_one_each_save_commits() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://llm.example.net/v1");
        let keys = FakeKeys::default();
        let predict = |account: Option<Account>, keyed: bool| {
            let mut ai = current(&path).unwrap();
            if let Some(account) = account {
                ai.account = account_after(&ai, account);
            }
            recipient_of(&ai, keyed).unwrap()
        };
        let committed = || read_committed(&path, &keys).unwrap().recipient().to_owned();

        // The first key moves Custom from the keyless route to the keyed one.
        let expected = predict(Some(Account::Other), true);
        assert_ne!(expected, predict(None, false));
        save_key_now(&path, &keys, "fake-key-one", Account::Other).unwrap();
        assert_eq!(committed(), expected);

        let expected = predict(Some(Account::Same), true);
        save_key_now(&path, &keys, "fake-key-two", Account::Same).unwrap();
        assert_eq!(committed(), expected, "a rotation keeps it");

        let expected = predict(Some(Account::Other), true);
        assert_ne!(expected, committed());
        save_key_now(&path, &keys, "fake-key-three", Account::Other).unwrap();
        assert_eq!(committed(), expected, "another account changes it");

        // A model change on a direct provider keeps it; an endpoint path change does not.
        let mut ai = current(&path).unwrap();
        ai.model = "m2".into();
        assert_eq!(recipient_of(&ai, true).unwrap(), committed());
        ai.endpoint = "https://llm.example.net/v2".into();
        assert_ne!(recipient_of(&ai, true).unwrap(), committed());
        ai.model.clear();
        assert_eq!(recipient_of(&ai, true), None, "no route, no recipient");
    }

    #[cfg(unix)]
    #[test]
    fn changing_provider_after_an_interruption_adopts_the_published_settings() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://llm.example.net/v1");
        let keys = FakeKeys::default();
        crate::config::store::FAIL_NEXT_DIRECTORY_SYNC.set(true);
        assert!(save_key_now(&path, &keys, "fake-key", Account::Same).is_err());
        crate::config::store::FAIL_NEXT_DIRECTORY_SYNC.set(true);
        let saved = save_settings_now(&path, |ai| switch_provider(ai, "deepseek")).unwrap();
        assert_eq!(saved.settings.ai.provider, "deepseek");
        assert!(saved.settings.ai.key_update_pending);
        assert_eq!(saved.settings.ai, current(&path).unwrap());
        assert!(keys.changes.borrow().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn an_in_place_endpoint_change_during_publication_prevents_keychain_writes() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://llm.example.net/v1");
        let keys = FakeKeys::default();
        crate::config::store::BEFORE_DIRECTORY_SYNC.set(Some(|parent| {
            let path = parent.join("config.json");
            let text = fs::read_to_string(&path).unwrap();
            fs::write(path, text.replace("llm.example", "api.example")).unwrap();
        }));
        let error = save_key_now(&path, &keys, "fake-key", Account::Same).unwrap_err();
        assert!(error.is::<PublicationLost>());
        assert!(keys.changes.borrow().is_empty());
        assert_eq!(
            current(&path).unwrap().endpoint,
            "https://api.example.net/v1"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_marker_never_authorizes_a_keychain_write_even_if_the_folder_syncs() {
        use crate::config::store::{BEFORE_DIRECTORY_SYNC, FAIL_NEXT_DIRECTORY_SYNC};
        for fail_flush in [false, true] {
            let folder = tempfile::tempdir().unwrap();
            let path = config_with(folder.path(), "custom", "m1", "https://llm.example.net/v1");
            let keys = FakeKeys::default();
            FAIL_NEXT_DIRECTORY_SYNC.set(fail_flush);
            BEFORE_DIRECTORY_SYNC.set(Some(|parent| {
                let path = parent.join("config.json");
                let bytes = fs::read(&path).unwrap();
                // Even a byte-identical replacement belongs to another writer.
                fs::remove_file(&path).unwrap();
                fs::write(&path, bytes).unwrap();
            }));
            let error = save_key_now(&path, &keys, "fake-key", Account::Same).unwrap_err();
            assert!(error.is::<PublicationLost>());
            assert!(keys.changes.borrow().is_empty());
            assert!(freshness(&path).unwrap().key_update_pending);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_pending_marker_must_be_synced_before_changing_the_keychain() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://llm.example.net/v1");
        let keys = FakeKeys::default();
        crate::config::store::FAIL_NEXT_DIRECTORY_SYNC.set(true);
        let error = save_key_now(&path, &keys, "fake-key", Account::Same).unwrap_err();
        assert!(error.to_string().contains("could not be synced"));
        assert!(keys.changes.borrow().is_empty());
        assert!(freshness(&path).unwrap().key_update_pending);
        assert!(read_committed(&path, &keys).is_err());
        save_key_now(&path, &keys, "fake-key", Account::Same).unwrap();
        assert!(!freshness(&path).unwrap().key_update_pending);
        assert_eq!(keys.changes.borrow().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_flush_warning_after_clearing_the_marker_does_not_repeat_the_key_change() {
        use crate::config::store::{BEFORE_DIRECTORY_SYNC, FAIL_NEXT_DIRECTORY_SYNC};

        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://llm.example.net/v1");
        let keys = FakeKeys::default();
        let before = freshness(&path).unwrap();
        BEFORE_DIRECTORY_SYNC.set(Some(|_| {
            BEFORE_DIRECTORY_SYNC.set(Some(|_| FAIL_NEXT_DIRECTORY_SYNC.set(true)));
        }));
        let saved = save_key_now(&path, &keys, "fake-key", Account::Other).unwrap();
        assert!(BEFORE_DIRECTORY_SYNC.take().is_none());
        assert_eq!(&*keys.changes.borrow(), &["write custom"]);
        assert_eq!(saved.settings.ai, current(&path).unwrap());
        let committed = read_committed(&path, &keys).unwrap();
        assert_eq!(committed.key(), Some("fake-key"));
        assert_eq!(committed.freshness().revision, before.revision + 1);
        assert_eq!(
            committed.freshness().key_generation,
            before.key_generation + 1
        );
        assert!(!committed.freshness().key_update_pending);
    }

    #[test]
    fn an_unfinished_key_update_blocks_until_the_key_is_entered_again() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://llm.example.net/v1");
        let failing = FakeKeys {
            fail_writes: true,
            ..FakeKeys::default()
        };
        assert!(save_key_now(&path, &failing, "fake-key-one", Account::Same).is_err());
        let now = freshness(&path).unwrap();
        assert!(now.key_update_pending);
        let error = read_committed(&path, &failing).unwrap_err();
        assert!(error.to_string().contains("Enter it again"), "{error}");
        // Recovery is itself a full update under the lock.
        let keys = FakeKeys::default();
        save_key_now(&path, &keys, "fake-key-one", Account::Same).unwrap();
        let committed = read_committed(&path, &keys).unwrap();
        assert_eq!(committed.freshness().key_generation, 1);
        assert!(!committed.freshness().key_update_pending);
    }

    #[test]
    fn one_holder_of_the_credential_lock_at_a_time() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://llm.example.net/v1");
        // Another process paused in the middle of an update holds the lock.
        let held = CredentialLock::take(&path).unwrap();
        let (done, finished) = mpsc::channel();
        let waiting = path.clone();
        thread::spawn(move || {
            let keys = FakeKeys::default();
            let result = save_key_now(&waiting, &keys, "fake-key-two", Account::Same)
                .and_then(|_| read_committed(&waiting, &keys));
            let _ = done.send(result.map(|committed| committed.freshness()));
        });
        thread::sleep(Duration::from_millis(300));
        assert!(
            finished.try_recv().is_err(),
            "nobody updates over the holder"
        );
        drop(held);
        let freshness = finished
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(freshness.key_generation, 1);
    }

    /// Every file in `folder` with its bytes, to show a refused edit changed nothing.
    fn disk(folder: &Path) -> Vec<(String, Vec<u8>)> {
        let mut files = fs::read_dir(folder)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    fs::read(entry.path()).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        files.sort();
        files
    }

    /// `edit` from a stale editor is refused as stale, before the keychain or the disk changes.
    fn refused_untouched(folder: &Path, keys: &FakeKeys, edit: impl FnOnce() -> Result<AppConfig>) {
        let before = (disk(folder), keys.keys.borrow().clone());
        let changes = keys.changes.borrow().len();
        let error = edit().unwrap_err();
        assert!(error.downcast_ref::<StaleEdit>().is_some(), "{error:#}");
        assert_eq!(keys.changes.borrow().len(), changes, "no keychain change");
        assert_eq!((disk(folder), keys.keys.borrow().clone()), before);
    }

    /// Slice 4 review: editor A shows OpenAI, editor B switches to Anthropic and saves its key.
    /// A's key, and A's later removal, must not land on Anthropic's keychain item.
    #[test]
    fn a_stale_editor_neither_writes_nor_removes_another_providers_key() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "openai", "gpt-a", "");
        let keys = FakeKeys::default();
        let editor_a = fresh(&path);
        assert_eq!(
            (editor_a.provider.as_str(), editor_a.revision),
            ("openai", 1)
        );

        save_settings_now(&path, |ai| {
            ai.provider = "anthropic".into();
            ai.model = "claude-b".into();
        })
        .unwrap();
        save_key_now(&path, &keys, "fake-key-b", Account::Same).unwrap();
        keys.changes.borrow_mut().clear();

        refused_untouched(folder.path(), &keys, || {
            save_key(&path, &keys, &editor_a, "fake-key-a", Account::Same)
        });
        refused_untouched(folder.path(), &keys, || {
            save_key(&path, &keys, &editor_a, "", Account::Same)
        });
        refused_untouched(folder.path(), &keys, || {
            save_settings(&path, &editor_a, |ai| ai.model = "gpt-a2".into())
        });
        assert_eq!(
            read_committed(&path, &keys).unwrap().key(),
            Some("fake-key-b")
        );

        // Reloaded, A sees Anthropic and its change is the person's choice for Anthropic.
        let reloaded = fresh(&path);
        assert_eq!(reloaded.provider, "anthropic");
        save_key(&path, &keys, &reloaded, "fake-key-a", Account::Same).unwrap();
        assert_eq!(*keys.changes.borrow(), ["write anthropic"]);
        let committed = read_committed(&path, &keys).unwrap();
        assert_eq!(committed.key(), Some("fake-key-a"));
        assert!(!committed.freshness().key_update_pending);
    }

    /// The same provider at another endpoint is another server: a key or removal meant for the
    /// old one is refused too.
    #[test]
    fn a_stale_editor_is_refused_after_a_same_provider_endpoint_change() {
        for removal in [false, true] {
            let folder = tempfile::tempdir().unwrap();
            let path = config_with(folder.path(), "custom", "m1", "https://one.example.net/v1");
            let keys = FakeKeys::default();
            save_key_now(&path, &keys, "fake-key-one", Account::Same).unwrap();
            let editor_a = fresh(&path);
            save_settings_now(&path, |ai| {
                ai.endpoint = "https://two.example.net/v1".into()
            })
            .unwrap();
            keys.changes.borrow_mut().clear();
            let key = if removal { "" } else { "fake-key-for-one" };

            refused_untouched(folder.path(), &keys, || {
                save_key(&path, &keys, &editor_a, key, Account::Same)
            });

            save_key_now(&path, &keys, key, Account::Same).unwrap();
            let change = if removal {
                "delete custom"
            } else {
                "write custom"
            };
            assert_eq!(*keys.changes.borrow(), [change]);
            let committed = read_committed(&path, &keys).unwrap();
            assert_eq!(committed.settings().endpoint, "https://two.example.net/v1");
            assert_eq!(committed.key(), (!removal).then_some("fake-key-for-one"));
        }
    }

    /// An editor that saves a route and then a key expects the revision its own save returned,
    /// so the pair goes through; an editor that kept the earlier revision is refused.
    #[test]
    fn a_key_after_a_route_save_expects_the_revision_that_save_returned() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "openai", "gpt-a", "");
        let keys = FakeKeys::default();
        let shown = fresh(&path);
        let saved = save_settings(&path, &shown, |ai| {
            ai.provider = "deepseek".into();
            ai.model = "deepseek-chat".into();
        })
        .unwrap();
        refused_untouched(folder.path(), &keys, || {
            save_key(&path, &keys, &shown, "fake-key", Account::Same)
        });
        let expected = Expected::of(&saved.settings.ai);
        save_key(&path, &keys, &expected, "fake-key", Account::Same).unwrap();
        assert_eq!(*keys.changes.borrow(), ["write deepseek"]);
    }

    /// A stale editor cannot clear the flag an unfinished update left; one that reloads sees the
    /// flag and recovers it.
    #[test]
    fn recovery_from_an_unfinished_update_needs_a_fresh_read() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://llm.example.net/v1");
        let keys = FakeKeys::default();
        save_key_now(&path, &keys, "fake-key-one", Account::Same).unwrap();
        let stale = fresh(&path);
        let failing = FakeKeys {
            fail_writes: true,
            ..FakeKeys::default()
        };
        save_key_now(&path, &failing, "fake-key-two", Account::Same).unwrap_err();
        keys.changes.borrow_mut().clear();
        refused_untouched(folder.path(), &keys, || {
            save_key(&path, &keys, &stale, "fake-key-two", Account::Same)
        });
        assert!(freshness(&path).unwrap().key_update_pending);

        let reloaded = current(&path).unwrap();
        assert!(reloaded.key_update_pending, "the editor shows the flag");
        save_key(
            &path,
            &keys,
            &Expected::of(&reloaded),
            "fake-key-two",
            Account::Same,
        )
        .unwrap();
        assert_eq!(
            read_committed(&path, &keys).unwrap().key(),
            Some("fake-key-two")
        );
    }

    #[test]
    fn turning_the_assistant_off_keeps_the_counters() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://llm.example.net/v1");
        let keys = FakeKeys::default();
        save_key_now(&path, &keys, "fake-key-one", Account::Other).unwrap();
        let before = freshness(&path).unwrap();
        save_settings_now(&path, |ai| switch_provider(ai, "")).unwrap();
        let off = current(&path).unwrap();
        assert!(off.is_off());
        assert_eq!(
            (off.revision, off.key_generation, off.account),
            (before.revision + 1, before.key_generation, 1)
        );
        save_settings_now(&path, |ai| switch_provider(ai, "custom")).unwrap();
        let on = current(&path).unwrap();
        assert_eq!(
            (on.provider.as_str(), on.endpoint.as_str(), on.revision),
            ("custom", "", before.revision + 2)
        );
    }

    #[test]
    fn a_restore_keeps_the_counters_moving_forward() {
        let current = AiSettings {
            provider: "anthropic".into(),
            revision: 9,
            key_generation: 4,
            key_update_pending: true,
            account: 2,
            ..AiSettings::default()
        };
        let backup = AiSettings {
            provider: "openai".into(),
            model: "gpt-a".into(),
            revision: 3,
            key_generation: 1,
            ..AiSettings::default()
        };
        let after = restored(&backup, &current);
        assert_eq!(
            (after.provider.as_str(), after.model.as_str()),
            ("openai", "gpt-a")
        );
        assert_eq!(
            (
                after.revision,
                after.key_generation,
                after.key_update_pending,
                after.account
            ),
            (10, 4, true, 2)
        );
        let same_route = AiSettings {
            revision: 1,
            ..current.clone()
        };
        assert_eq!(restored(&same_route, &current), current);
        let ready = AiSettings {
            key_update_pending: false,
            ..current.clone()
        };
        let blocked = restored(&same_route, &ready);
        assert!(blocked.key_update_pending);
        assert_eq!(blocked.revision, ready.revision + 1);
    }

    /// Holds a key write: it says it has started, then waits to be released.
    struct Gate {
        entered: Mutex<mpsc::Sender<()>>,
        released: Mutex<mpsc::Receiver<()>>,
    }

    /// Keys shared between threads. A write can be held until the test releases it, to look at
    /// what others see in the middle of a key update.
    #[derive(Clone, Default)]
    struct SharedKeys {
        keys: Arc<Mutex<HashMap<String, String>>>,
        gate: Option<Arc<Gate>>,
    }
    impl KeyStore for SharedKeys {
        fn read(&self, provider: &str) -> Result<Zeroizing<String>> {
            let keys = self.keys.lock().unwrap();
            Ok(Zeroizing::new(
                keys.get(provider).cloned().unwrap_or_default(),
            ))
        }
        fn write(&self, provider: &str, key: &str) -> Result<()> {
            if let Some(gate) = &self.gate {
                gate.entered.lock().unwrap().send(()).unwrap();
                gate.released.lock().unwrap().recv().unwrap();
            }
            self.keys
                .lock()
                .unwrap()
                .insert(provider.into(), key.into());
            Ok(())
        }
        fn delete(&self, provider: &str) -> Result<()> {
            self.keys.lock().unwrap().remove(provider);
            Ok(())
        }
    }

    fn pair(committed: &Committed) -> (String, Option<String>) {
        (
            committed.settings().endpoint.clone(),
            committed.key().map(str::to_owned),
        )
    }

    /// Slice 4 follow-up review, finding 1: endpoint B with key B saved over endpoint A with key
    /// A. While the keychain is being written, a reader under the lock waits and then sees B/B,
    /// and a reader without it sees the flag; nobody ever sees B with A.
    #[test]
    fn a_route_and_key_saved_together_are_never_paired_crosswise() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://a.example.net/v1");
        let plain = SharedKeys::default();
        save_key(&path, &plain, &fresh(&path), "fake-key-a", Account::Same).unwrap();
        assert_eq!(
            pair(&read_committed(&path, &plain).unwrap()),
            ("https://a.example.net/v1".into(), Some("fake-key-a".into()))
        );
        let shown = fresh(&path);

        let (entered, writing) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let gated = SharedKeys {
            gate: Some(Arc::new(Gate {
                entered: Mutex::new(entered),
                released: Mutex::new(released),
            })),
            ..plain.clone()
        };
        let saving = {
            let (path, shown) = (path.clone(), shown.clone());
            thread::spawn(move || {
                save_settings_and_key(
                    &path,
                    &gated,
                    &shown,
                    |ai| ai.endpoint = "https://b.example.net/v1".into(),
                    "fake-key-b",
                    Account::Same,
                )
                .map(|config| config.settings.ai)
            })
        };
        writing.recv_timeout(Duration::from_secs(10)).unwrap();
        let disk = current(&path).unwrap();
        assert_eq!(disk.endpoint, "https://b.example.net/v1");
        assert!(disk.key_update_pending, "a reader without the lock refuses");
        let (done, read) = mpsc::channel();
        {
            let (path, plain) = (path.clone(), plain.clone());
            thread::spawn(move || {
                let _ = done.send(read_committed(&path, &plain).map(|committed| pair(&committed)));
            });
        }
        thread::sleep(Duration::from_millis(300));
        assert!(read.try_recv().is_err(), "a reader under the lock waits");
        release.send(()).unwrap();
        let saved = saving.join().unwrap().unwrap();
        assert_eq!(
            read.recv_timeout(Duration::from_secs(10)).unwrap().unwrap(),
            ("https://b.example.net/v1".into(), Some("fake-key-b".into()))
        );
        assert_eq!(
            (
                saved.revision,
                saved.key_generation,
                saved.key_update_pending
            ),
            (shown.revision + 1, 2, false),
            "one update"
        );
    }

    /// The same save, interrupted after its first durable write: a reopened process finds the new
    /// route with the flag set and refuses it with whatever key the keychain holds, until the key
    /// is entered again. Route-only saves still work afterwards.
    #[test]
    fn an_interrupted_route_and_key_save_is_refused_when_reopened() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://a.example.net/v1");
        let keys = FakeKeys::default();
        save_key_now(&path, &keys, "fake-key-a", Account::Same).unwrap();
        let failing = FakeKeys {
            fail_writes: true,
            ..FakeKeys::default()
        };
        save_settings_and_key(
            &path,
            &failing,
            &fresh(&path),
            |ai| ai.endpoint = "https://b.example.net/v1".into(),
            "fake-key-b",
            Account::Same,
        )
        .unwrap_err();

        let reopened = current(&path).unwrap();
        assert_eq!(
            (reopened.endpoint.as_str(), reopened.key_update_pending),
            ("https://b.example.net/v1", true)
        );
        let error = read_committed(&path, &keys).unwrap_err();
        assert!(error.is::<KeyUpdatePending>(), "{error:#}");
        let error = read_for_request(&path, &keys, &fresh(&path)).unwrap_err();
        assert!(error.is::<KeyUpdatePending>(), "{error:#}");

        save_key_now(&path, &keys, "fake-key-b", Account::Same).unwrap();
        assert_eq!(
            pair(&read_committed(&path, &keys).unwrap()),
            ("https://b.example.net/v1".into(), Some("fake-key-b".into()))
        );
        save_settings_now(&path, |ai| ai.endpoint = "https://c.example.net/v1".into()).unwrap();
        assert_eq!(
            pair(&read_committed(&path, &keys).unwrap()),
            ("https://c.example.net/v1".into(), Some("fake-key-b".into()))
        );
    }

    #[test]
    fn restoring_an_interrupted_save_cannot_pair_the_new_endpoint_with_the_local_key() {
        use crate::maintenance::configuration_backups as backups;

        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://a.example.net/v1");
        let mut keys = FakeKeys::default();
        save_key_now(&path, &keys, "fake-key-a", Account::Other).unwrap();
        keys.fail_writes = true;
        save_settings_and_key(
            &path,
            &keys,
            &fresh(&path),
            |ai| ai.endpoint = "https://b.example.net/v1".into(),
            "fake-key-b",
            Account::Other,
        )
        .unwrap_err();
        let store = ConfigStore::at(path.clone());
        let export =
            backups::prepare_export(&store.load().unwrap(), folder.path(), "pending.json").unwrap();
        export.write().unwrap();

        keys.fail_writes = false;
        save_settings_and_key(
            &path,
            &keys,
            &fresh(&path),
            |ai| ai.endpoint = "https://a.example.net/v1".into(),
            "fake-key-a",
            Account::Other,
        )
        .unwrap();
        let local = store.load().unwrap();
        assert!(!local.settings.ai.key_update_pending);
        let backup = backups::read(&export.destination).unwrap();
        backups::prepare_restore(&backup, &local, &path)
            .unwrap()
            .apply(&local, &store)
            .unwrap();
        assert!(
            read_for_request(&path, &keys, &fresh(&path))
                .unwrap_err()
                .is::<KeyUpdatePending>()
        );
        assert!(
            read_committed(&path, &keys)
                .unwrap_err()
                .is::<KeyUpdatePending>()
        );

        save_key_now(&path, &keys, "fake-key-b", Account::Other).unwrap();
        assert_eq!(
            pair(&read_committed(&path, &keys).unwrap()),
            ("https://b.example.net/v1".into(), Some("fake-key-b".into()))
        );
    }

    /// Slice 4 follow-up review, finding 2: a request reads the pair its window showed, or none.
    #[test]
    fn a_request_reads_the_pair_its_window_showed_or_nothing() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "custom", "m1", "https://a.example.net/v1");
        let keys = FakeKeys::default();
        save_key_now(&path, &keys, "fake-key-a", Account::Same).unwrap();
        let window_a = fresh(&path);
        let (settings, key) = read_for_request(&path, &keys, &window_a).unwrap();
        assert_eq!(
            (settings.endpoint.as_str(), key.unwrap().as_str()),
            ("https://a.example.net/v1", "fake-key-a")
        );

        // Window B saves endpoint B with key B; A's request is refused, not sent to B.
        save_settings_and_key(
            &path,
            &keys,
            &fresh(&path),
            |ai| ai.endpoint = "https://b.example.net/v1".into(),
            "fake-key-b",
            Account::Same,
        )
        .unwrap();
        let error = read_for_request(&path, &keys, &window_a).unwrap_err();
        assert!(error.is::<StaleEdit>(), "{error:#}");
        let (settings, key) = read_for_request(&path, &keys, &fresh(&path)).unwrap();
        assert_eq!(
            (settings.endpoint.as_str(), key.unwrap().as_str()),
            ("https://b.example.net/v1", "fake-key-b")
        );

        // An unfinished update is refused even to the window that shows it.
        let failing = FakeKeys {
            fail_writes: true,
            ..FakeKeys::default()
        };
        save_key_now(&path, &failing, "fake-key-c", Account::Same).unwrap_err();
        let error = read_for_request(&path, &keys, &fresh(&path)).unwrap_err();
        assert!(error.is::<KeyUpdatePending>(), "{error:#}");

        // Off reads no key.
        let other = tempfile::tempdir().unwrap();
        let off = config_with(other.path(), "", "", "");
        let (settings, key) = read_for_request(&off, &failing, &fresh(&off)).unwrap();
        assert!(settings.is_off() && key.unwrap().is_empty());
    }

    #[test]
    fn a_preset_without_a_required_key_is_not_committed() {
        let folder = tempfile::tempdir().unwrap();
        let path = config_with(folder.path(), "anthropic", "", "");
        let error = read_committed(&path, &FakeKeys::default()).unwrap_err();
        assert!(error.to_string().contains("API key"), "{error}");
    }
}
