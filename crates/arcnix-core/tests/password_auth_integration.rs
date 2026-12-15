//! Requires the loopback-only tools/sftp_fixture.py server.
use std::fs;
use std::net::SocketAddr;

use anyhow::{Context, Result};
use arcnix_core::config::model::{AuthMethod, ServerProfile, new_id};
use arcnix_core::connection::remote::PendingConnection;

#[test]
#[ignore = "requires loopback SSH fixture and ARCNIX_TEST_FIXTURE"]
fn password_accounts_negotiate_authentication_and_reject_unsupported_challenges() -> Result<()> {
    let fixture: serde_json::Value = serde_json::from_slice(&fs::read(
        std::env::var_os("ARCNIX_TEST_FIXTURE").context("Set ARCNIX_TEST_FIXTURE")?,
    )?)?;
    let address: SocketAddr = fixture["address"].as_str().context("address")?.parse()?;
    anyhow::ensure!(address.ip().is_loopback(), "fixture must use loopback");
    // Other tests, including overlapping ones, sign in to the same fixture
    // and append to the same audit log. The fixture accepts
    // "<account>+<run>" for an account, so this run's records carry a
    // tag no other run uses.
    let run = new_id();
    let tagged = |username: &str| format!("{username}+{run}");
    let profile = |username: &str| ServerProfile {
        host: address.ip().to_string(),
        port: address.port(),
        username: tagged(username),
        auth: AuthMethod::Password,
        ..Default::default()
    };
    for username in [
        "arcnix",
        "arcnix-interactive",
        "arcnix-interactive-fallback",
    ] {
        let pending = PendingConnection::open(&profile(username))?;
        let fingerprint = pending.fingerprint().to_owned();
        let session = pending.authenticate("arcnix-test", &fingerprint)?;
        assert!(session.sftp_available(), "{username}");
        assert!(!session.list_dir("/")?.1.is_empty());

        let pending = PendingConnection::open(&profile(username))?;
        let fingerprint = pending.fingerprint().to_owned();
        let error = pending
            .authenticate("wrong-test-secret", &fingerprint)
            .err()
            .context("wrong password accepted")?;
        let message = format!("{error:#}");
        assert!(message.contains("authentication failed"), "{message}");
        assert!(!message.contains("wrong-test-secret"));
    }
    for username in [
        "arcnix-interactive-echo",
        "arcnix-interactive-multi",
        "arcnix-interactive-repeat",
    ] {
        let pending = PendingConnection::open(&profile(username))?;
        let fingerprint = pending.fingerprint().to_owned();
        let error = pending
            .authenticate("arcnix-test", &fingerprint)
            .err()
            .context("unsupported challenge accepted")?;
        assert!(format!("{error:#}").contains("additional interactive authentication"));
    }
    let pending = PendingConnection::open(&profile("arcnix-interactive-untrusted"))?;
    assert!(pending.authenticate("arcnix-test", "SHA256:wrong").is_err());
    let audit = fs::read_to_string(fixture["auth_audit"].as_str().context("audit")?)?;
    let records: Vec<serde_json::Value> = audit
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let methods = |username: &str| {
        records
            .iter()
            .filter(|record| record["username"] == tagged(username))
            .map(|record| record["method"].as_str().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(methods("arcnix"), ["password", "password"]);
    assert_eq!(
        methods("arcnix-interactive"),
        ["keyboard-interactive", "keyboard-interactive"]
    );
    assert_eq!(
        methods("arcnix-interactive-fallback"),
        [
            "password",
            "keyboard-interactive",
            "password",
            "keyboard-interactive"
        ]
    );
    for username in [
        "arcnix-interactive-echo",
        "arcnix-interactive-multi",
        "arcnix-interactive-repeat",
    ] {
        assert_eq!(methods(username), ["keyboard-interactive", "withheld"]);
    }
    assert!(methods("arcnix-interactive-untrusted").is_empty());
    Ok(())
}
