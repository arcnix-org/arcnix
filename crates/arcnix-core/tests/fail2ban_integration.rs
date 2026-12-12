//! Linux CI installs a real Fail2ban with an `arcnix-ci` polling jail. It
//! exercises passwordless sudo directly and password-protected sudo over SSH.
use std::process::Command;
use std::sync::atomic::AtomicBool;

use anyhow::{Result, ensure};
use arcnix_core::config::model::ServerProfile;
use arcnix_core::connection::remote::PendingConnection;
use arcnix_core::software::fail2ban::{self, Access, Change};

fn run(change: Option<&Change>) -> Result<fail2ban::Server> {
    let script = fail2ban::script(change)?;
    let output = Command::new("sudo")
        .args(["-n", "sh", "-c", &script])
        .output()?;
    ensure!(
        output.status.success(),
        "script failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    fail2ban::parse(&String::from_utf8(output.stdout)?)
}

fn jail_entry(server: &fail2ban::Server, address: std::net::IpAddr) -> Result<String> {
    server
        .jails
        .iter()
        .find(|j| j.name == "arcnix-ci")
        .and_then(|j| j.ban_entry(address))
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("{address} not banned"))
}

#[test]
#[ignore = "requires a running Fail2ban with the arcnix-ci jail and passwordless sudo"]
fn reads_bans_and_unbans_on_a_real_fail2ban() -> Result<()> {
    let address = fail2ban::parse_address("203.0.113.7")?;
    let other = fail2ban::parse_address("2001:db8::7")?;

    let server = run(None)?;
    ensure!(
        server.running,
        "Fail2ban isn't answering: {}",
        server.message
    );
    ensure!(!server.version.is_empty(), "no version");
    let jail = server
        .jails
        .iter()
        .find(|jail| jail.name == "arcnix-ci")
        .ok_or_else(|| anyhow::anyhow!("arcnix-ci jail missing: {server:?}"))?;
    ensure!(!jail.error && !jail.bans(address), "{jail:?}");
    ensure!(
        jail.sources.iter().any(|s| s == "/var/log/arcnix-ci.log"),
        "{jail:?}"
    );
    ensure!(
        jail.ban_time == Some(600) && jail.find_time == Some(300) && jail.max_retry == Some(4),
        "{jail:?}"
    );

    for target in [address, other] {
        let server = run(Some(&Change::Ban {
            jail: "arcnix-ci".into(),
            address: target,
        }))?;
        ensure!(server.failures.is_empty(), "{:?}", server.failures);
        let jail = server.jails.iter().find(|j| j.name == "arcnix-ci").unwrap();
        ensure!(jail.bans(target), "ban missing: {jail:?}");
    }
    let entry = jail_entry(&run(None)?, address)?;
    let server = run(Some(&Change::Unban {
        bans: vec![("arcnix-ci".into(), entry)],
    }))?;
    ensure!(server.failures.is_empty(), "{:?}", server.failures);
    let jail = server.jails.iter().find(|j| j.name == "arcnix-ci").unwrap();
    ensure!(!jail.bans(address) && jail.bans(other), "{jail:?}");
    ensure!(jail.currently_banned == 1, "{jail:?}");

    let entry = jail_entry(&run(None)?, other)?;
    let server = run(Some(&Change::Unban {
        bans: vec![("arcnix-ci".into(), entry)],
    }))?;
    ensure!(server.failures.is_empty(), "{:?}", server.failures);
    ensure!(jail_entry(&server, other).is_err(), "IPv6 ban remained");
    Ok(())
}

#[test]
#[ignore = "requires the loopback SSH and password-protected sudo account from Linux CI"]
fn reads_and_changes_over_ssh_with_a_sudo_password() -> Result<()> {
    let password = std::env::var("ARCNIX_TEST_F2B_PASSWORD")?;
    let profile = ServerProfile {
        host: "127.0.0.1".into(),
        port: 22222,
        username: "arcnix-f2b".into(),
        ..Default::default()
    };
    let pending = PendingConnection::open(&profile)?;
    let fingerprint = pending.fingerprint().to_owned();
    let session = pending.authenticate(&password, &fingerprint)?;
    let cancel = AtomicBool::new(false);
    let read = |change: Option<&Change>, sudo: Option<&str>| {
        fail2ban::read(&session, change, sudo, &cancel)
    };
    let locked = read(None, None)?;
    ensure!(matches!(locked.access, Access::PasswordRequired { error } if error.is_empty()));
    let rejected = read(None, Some("incorrect"))?;
    ensure!(matches!(rejected.access, Access::PasswordRequired { error } if !error.is_empty()));
    let address = "192.0.2.77".parse()?;
    let ban = Change::Ban {
        jail: "arcnix-ci".into(),
        address,
    };
    let reading = read(Some(&ban), Some(&password))?;
    ensure!(reading.client == Some("127.0.0.1".parse()?));
    let server = reading
        .server
        .ok_or_else(|| anyhow::anyhow!("sudo did not unlock Fail2ban"))?;
    ensure!(server.failures.is_empty(), "{:?}", server.failures);
    let entry = jail_entry(&server, address)?;
    let unban = Change::Unban {
        bans: vec![("arcnix-ci".into(), entry)],
    };
    let server = read(Some(&unban), Some(&password))?
        .server
        .ok_or_else(|| anyhow::anyhow!("sudo did not unlock Fail2ban"))?;
    ensure!(server.running && server.failures.is_empty(), "{server:?}");
    ensure!(jail_entry(&server, address).is_err(), "ban remained");
    Ok(())
}
