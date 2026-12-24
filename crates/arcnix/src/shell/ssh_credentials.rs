use arcnix_core::config::model::{AppConfig, AuthMethod, ServerProfile};
#[cfg(windows)]
use keyring_core as keyring;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

pub const SUPPORTED: bool = cfg!(any(
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
));

#[derive(PartialEq, Eq, Hash)]
pub struct Key(String);

#[derive(Clone)]
pub struct Draft {
    pub profile: ServerProfile,
    pub secret: Zeroizing<String>,
    pub remember: bool,
}

impl Draft {
    pub fn matches(&self, profile: &ServerProfile) -> bool {
        Key::new(&self.profile, "") == Key::new(profile, "")
    }
}

impl Key {
    pub fn new(profile: &ServerProfile, fingerprint: &str) -> Self {
        let mut hasher = Sha256::new();
        for field in [&profile.id, &profile.host, &profile.username] {
            hasher.update((field.len() as u64).to_le_bytes());
            hasher.update(field);
        }
        hasher.update(profile.port.to_le_bytes());
        match profile.auth {
            AuthMethod::Password => hasher.update([0]),
            AuthMethod::PrivateKey => {
                hasher.update([1]);
                if let Some(path) = &profile.private_key {
                    let bytes = path.as_os_str().as_encoded_bytes();
                    hasher.update((bytes.len() as u64).to_le_bytes());
                    hasher.update(bytes);
                } else {
                    hasher.update(u64::MAX.to_le_bytes());
                }
            }
        }
        hasher.update(fingerprint);
        Self(format!("{:x}", hasher.finalize()))
    }

    pub fn for_profile(config: &AppConfig, profile: &ServerProfile) -> Option<Self> {
        if !profile.available_on_this_platform() || profile.direct_wsl().is_some() {
            return None;
        }
        config
            .trusted_fingerprint(&profile.host, profile.port)
            .map(|fingerprint| Self::new(profile, fingerprint))
    }
}

/// The keychain's service name for `service`. Development builds can keep their entries apart from
/// the installed app's with `ARCNIX_KEYCHAIN_SCOPE`: entries are shared by every configuration
/// otherwise. A release ignores it.
fn scoped(service: &str) -> String {
    let scope = std::env::var("ARCNIX_KEYCHAIN_SCOPE").unwrap_or_default();
    scoped_by(service, &scope, cfg!(debug_assertions))
}
fn scoped_by(service: &str, scope: &str, development: bool) -> String {
    if development && !scope.is_empty() {
        format!("{service} ({scope})")
    } else {
        service.to_owned()
    }
}

/// A system keychain item: Keychain on macOS, Credential Manager on Windows.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn keychain_entry(service: &str, account: &str) -> keyring::Result<keyring::Entry> {
    keyring::Entry::new(&scoped(service), account)
}

#[cfg(windows)]
pub(crate) fn keychain_entry(service: &str, account: &str) -> keyring::Result<keyring::Entry> {
    use std::collections::HashMap;

    use keyring::api::CredentialStoreApi;

    // Keep the item available across logins on this computer only.
    let store = windows_native_keyring_store::Store::new()?;
    store.build(
        &scoped(service),
        account,
        Some(&HashMap::from([("persistence", "Local")])),
    )
}

/// The key for passwords pgAdmin saves, created on first use. `None` when
/// the keychain is unavailable; pgAdmin then does not offer to save them.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(crate) fn pgadmin_password_key() -> Option<Zeroizing<String>> {
    // The keychain entry is shared by all windows, processes and portable profiles.
    let store = arcnix_core::config::store::ConfigStore::default_location().ok()?;
    let folder = store.path().parent()?;
    std::fs::create_dir_all(folder).ok()?;
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(folder.join("pgadmin-password-key.lock"))
        .ok()?;
    lock.lock().ok()?;
    let entry = keychain_entry("org.arcnix.pgadmin", "password-key").ok()?;
    match entry.get_password() {
        Ok(key) if !key.is_empty() => Some(Zeroizing::new(key)),
        Ok(_) | Err(keyring::Error::NoEntry) => {
            let key = arcnix_core::software::pgadmin::new_password_key().ok()?;
            entry.set_password(&key).ok()?;
            Some(key)
        }
        Err(_) => None,
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub(crate) fn pgadmin_password_key() -> Option<Zeroizing<String>> {
    None
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
impl Key {
    fn entry(&self) -> keyring::Result<keyring::Entry> {
        keychain_entry("org.arcnix.ssh", &self.0)
    }

    pub fn load(&self) -> Result<Option<Zeroizing<String>>, ()> {
        match self.entry().and_then(|entry| entry.get_password()) {
            Ok(secret) => Ok(Some(Zeroizing::new(secret))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(()),
        }
    }

    pub fn save(&self, password: &str) -> Result<(), ()> {
        self.entry()
            .and_then(|entry| entry.set_password(password))
            .map_err(|_| ())
    }

    pub fn forget(&self) -> Result<(), ()> {
        match self.entry().and_then(|entry| entry.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(()),
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
impl Key {
    pub fn load(&self) -> Result<Option<Zeroizing<String>>, ()> {
        Err(())
    }

    pub fn save(&self, _: &str) -> Result<(), ()> {
        Err(())
    }

    pub fn forget(&self) -> Result<(), ()> {
        Err(())
    }
}

pub fn rejected(error: &anyhow::Error, method: &AuthMethod) -> bool {
    use ssh2::ErrorCode::Session;
    error
        .downcast_ref::<ssh2::Error>()
        .is_some_and(|error| match error.code() {
            Session(-18 | -19) => true,
            Session(-16 | -48) => *method == AuthMethod::PrivateKey,
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_development_build_keeps_keychain_entries_apart() {
        assert_eq!(super::scoped_by("Arcnix", "", true), "Arcnix");
        assert_eq!(super::scoped_by("Arcnix", "m2b", true), "Arcnix (m2b)");
        assert_eq!(super::scoped_by("Arcnix", "m2b", false), "Arcnix");
    }

    #[test]
    fn staged_credentials_follow_login_identity_and_ignore_metadata() {
        let profile = ServerProfile::default();
        let draft = Draft {
            profile: profile.clone(),
            secret: Zeroizing::new("test-secret".into()),
            remember: false,
        };
        let mut renamed = profile.clone();
        renamed.name = "renamed".into();
        renamed.tags = vec!["production".into()];
        assert!(draft.matches(&renamed));
        for changed in [
            ServerProfile {
                username: "another-user".into(),
                ..profile.clone()
            },
            ServerProfile {
                host: "another-host".into(),
                ..profile.clone()
            },
            ServerProfile {
                port: 2222,
                ..profile.clone()
            },
            ServerProfile {
                auth: AuthMethod::PrivateKey,
                private_key: Some("key".into()),
                ..profile
            },
        ] {
            assert!(!draft.matches(&changed));
        }
    }

    #[test]
    fn saved_credentials_are_bound_to_the_login_and_host_key() {
        let profile = ServerProfile {
            auth: AuthMethod::PrivateKey,
            private_key: Some("key-a".into()),
            ..Default::default()
        };
        let key = Key::new(&profile, "fingerprint");
        for changed in [
            ServerProfile {
                id: "different-id".into(),
                ..profile.clone()
            },
            ServerProfile {
                host: "different-host".into(),
                ..profile.clone()
            },
            ServerProfile {
                port: 2222,
                ..profile.clone()
            },
            ServerProfile {
                username: "different-user".into(),
                ..profile.clone()
            },
            ServerProfile {
                auth: AuthMethod::Password,
                ..profile.clone()
            },
            ServerProfile {
                private_key: Some("key-b".into()),
                ..profile.clone()
            },
        ] {
            assert!(Key::new(&changed, "fingerprint") != key);
        }
        assert!(Key::new(&profile, "different-fingerprint") != key);
        let renamed = ServerProfile {
            name: "new label".into(),
            ..profile
        };
        assert!(Key::new(&renamed, "fingerprint") == key);
    }

    /// The keychain entry's name for a server saved with 0.7.4. Another one would lose every saved
    /// password in an upgrade.
    #[test]
    fn credentials_saved_by_0_7_4_are_found() {
        let profile = ServerProfile {
            id: "server-1".into(),
            host: "server.example.net".into(),
            port: 2222,
            username: "deploy".into(),
            auth: AuthMethod::Password,
            ..Default::default()
        };
        assert_eq!(
            Key::new(&profile, "SHA256:example").0,
            "aa32e4cc5b1ebd36bce2283a4cc64d8277866a3ac8aaa7365987f897997f3d5d"
        );
    }

    #[test]
    fn only_authentication_rejections_invalidate_the_credential() {
        use ssh2::Error;
        use ssh2::ErrorCode::Session;
        let rejected_password =
            anyhow::Error::new(Error::new(Session(-18), "fixture")).context("password");
        let wrong_passphrase =
            anyhow::Error::new(Error::new(Session(-48), "fixture")).context("key");
        let disconnected =
            anyhow::Error::new(Error::new(Session(-13), "fixture")).context("transport");
        assert!(rejected(&rejected_password, &AuthMethod::Password));
        assert!(rejected(&wrong_passphrase, &AuthMethod::PrivateKey));
        assert!(!rejected(&disconnected, &AuthMethod::Password));
    }
}
