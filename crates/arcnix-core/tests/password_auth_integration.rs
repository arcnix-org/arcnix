//! Requires the loopback-only tools/sftp_fixture.py server.
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::net::SocketAddr;

use anyhow::{Context, Result};
use arcnix_core::config::model::{AuthMethod, ServerProfile};
use arcnix_core::connection::remote::PendingConnection;

#[test]
#[ignore = "requires loopback SSH fixture and ARCNIX_TEST_FIXTURE"]
fn password_accounts_negotiate_authentication_and_reject_unsupported_challenges() -> Result<()> {
    let fixture: serde_json::Value = serde_json::from_slice(&fs::read(
        std::env::var_os("ARCNIX_TEST_FIXTURE").context("Set ARCNIX_TEST_FIXTURE")?,
    )?)?;
    let address: SocketAddr = fixture["address"].as_str().context("address")?.parse()?;
    anyhow::ensure!(address.ip().is_loopback(), "fixture must use loopback");
    // Other tests and previous runs can share the same append-only fixture log.
    let mut audit = fs::File::open(fixture["auth_audit"].as_str().context("audit")?)?;
    audit.seek(SeekFrom::End(0))?;
    let profile = |username: &str| ServerProfile {
        host: address.ip().to_string(),
        port: address.port(),
        username: username.into(),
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
    let mut events = String::new();
    audit.read_to_string(&mut events)?;
    let records: Vec<serde_json::Value> = events
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let methods = |username: &str| {
        records
            .iter()
            .filter(|record| record["username"] == username)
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
