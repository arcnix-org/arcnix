//! Runs the Fail2ban administrator scripts against a real Fail2ban through
//! passwordless sudo, as on the Linux CI runner, which installs Fail2ban with a
//! polling jail named `arcnix-ci` before running this test.
use std::process::Command;

use anyhow::{Result, ensure};
use arcnix_core::fail2ban::{self, Change};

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
    run(Some(&Change::Unban {
        bans: vec![("arcnix-ci".into(), entry)],
    }))?;
    Ok(())
}
