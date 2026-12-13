//! Canned package operations through a real loopback SSH transport; never runs apt.
use std::net::SocketAddr;

use anyhow::{Context, Result};
use arcnix_core::config::model::ServerProfile;
use arcnix_core::connection::remote::PendingConnection;
use arcnix_core::software::packages::{self, PackageAction, PackageManager};
use arcnix_core::software::software_capabilities::{PackageChangePlanner, PackageInventoryReader};

#[test]
#[ignore = "requires tools/sftp_fixture.py and ARCNIX_TEST_SSH_ADDR"]
fn package_detection_search_installed_and_confirmable_preview() -> Result<()> {
    let address: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")
        .context("start loopback fixture")?
        .parse()?;
    anyhow::ensure!(address.ip().is_loopback(), "fixture must be loopback");
    let profile = ServerProfile {
        host: address.ip().to_string(),
        port: address.port(),
        username: "arcnix".into(),
        ..Default::default()
    };
    let pending = PendingConnection::open(&profile)?;
    let fingerprint = pending.fingerprint().to_owned();
    let session = pending.authenticate("arcnix-test", &fingerprint)?;
    let environment = session.read_package_environment()?;
    assert_eq!(environment.manager, PackageManager::Apt);
    assert!(!environment.is_root);
    assert!(environment.sudo_available);
    let installed = session.read_installed_packages(&environment)?;
    assert_eq!(installed.len(), 1);
    assert_eq!(installed[0].name, "curl");
    assert!(installed[0].installed);
    let search = session.search_packages(&environment, "nginx")?;
    assert_eq!(search.len(), 2);
    assert!(!search[0].installed);
    assert!(search[1].installed);
    assert_eq!(search[1].version, "8.5");
    let large = session.search_packages(&environment, "arcnix-large-list-fixture")?;
    assert_eq!(large.len(), packages::SEARCH_LIMIT);
    assert_eq!(large[0].name, "pkg00000");
    assert_eq!(large.last().unwrap().name, "pkg00199");
    let plan = session
        .preview_package_change(&environment, PackageAction::Install(vec!["nginx".into()]))?;
    assert!(plan.preview.contains("Inst nginx"));
    assert!(plan.command.contains("sudo -n"));
    assert!(
        session
            .preview_package_change(
                &environment,
                PackageAction::Install(vec!["does.not.exist".into()])
            )
            .is_err()
    );
    let command = packages::build_execution(&environment, &plan, true)?;
    assert!(command.use_stdin_password);
    assert!(command.command.contains("sudo -S"));
    let refresh = session.preview_package_change(&environment, PackageAction::RefreshIndex)?;
    assert!(refresh.preview.contains("不会升级"));
    assert!(refresh.command.contains("update"));
    assert!(!refresh.command.contains("upgrade"));
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn ssh_system_management_does_not_require_sftp() -> Result<()> {
    let address: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")?.parse()?;
    anyhow::ensure!(address.ip().is_loopback(), "fixture must be loopback");
    let profile = ServerProfile {
        host: address.ip().to_string(),
        port: address.port(),
        username: "arcnix-nosftp".into(),
        ..Default::default()
    };
    let pending = PendingConnection::open(&profile)?;
    let fingerprint = pending.fingerprint().to_string();
    let session = pending.authenticate("arcnix-test", &fingerprint)?;
    assert!(!session.sftp_available());
    assert!(session.list_dir("/").is_err());
    let environment = session.read_package_environment()?;
    assert_eq!(environment.manager, PackageManager::Apt);
    assert!(!session.read_installed_packages(&environment)?.is_empty());
    let output = session.exec("fixture-output")?;
    assert_eq!(output.exit_code, 7);
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn stale_package_request_stops_even_without_stdout() -> Result<()> {
    let address: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")?.parse()?;
    anyhow::ensure!(address.ip().is_loopback(), "fixture must be loopback");
    let pending = PendingConnection::open(&ServerProfile {
        host: address.ip().to_string(),
        port: address.port(),
        username: "arcnix".into(),
        ..Default::default()
    })?;
    let fingerprint = pending.fingerprint().to_string();
    let session = pending.authenticate("arcnix-test", &fingerprint)?;
    let env = session.read_package_environment()?;
    let start = std::time::Instant::now();
    let error = session
        .package_inventory_while(&env, Some("arcnix-silent-list-fixture"), None, &|| {
            start.elapsed() < std::time::Duration::from_millis(100)
        })
        .unwrap_err();
    eprintln!("Silent package read canceled after {:?}", start.elapsed());
    assert!(format!("{error:#}").contains("Session changed during command"));
    Ok(())
}
