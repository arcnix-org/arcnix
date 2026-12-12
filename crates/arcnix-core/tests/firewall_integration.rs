//! Runs the firewall against a real UFW and systemd, as on the Linux CI
//! runner, which starts this test binary inside a network namespace so that
//! its SSH connections to the host pass through UFW (traffic to a local
//! address would use the loopback interface, which UFW always allows).
//!
//! The scripts run through passwordless sudo directly, in the host's network
//! namespace: inside the test's namespace, UFW would configure that
//! namespace's own netfilter tables and filter nothing on the host. With
//! `ARCNIX_TEST_FW_HOST` and `ARCNIX_TEST_FW_PASSWORD` set, SSH connections
//! go to `arcnix-fw@HOST:22222`, an account whose sudo needs that password:
//! one test checks that the restore timer undoes a change nobody confirms,
//! the other drives `firewall::change` end to end, including a real lockout.
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use arcnix_core::automation::administrator::Access;
use arcnix_core::config::model::ServerProfile;
use arcnix_core::config::preferences::ConnectionSettings;
use arcnix_core::connection::remote::{PendingConnection, RemoteSession};
use arcnix_core::software::firewall::{
    self, Change, Direction, NewRule, Outcome, Policy, Protocol, Report, Rule, Verdict,
};

const PORT: u16 = 22222;
const TIMEOUT: u32 = 5;

/// `sudo` running `program` in the host's network namespace.
fn host(program: &str) -> Command {
    let mut command = Command::new("sudo");
    command.args(["-n", "nsenter", "--net=/proc/1/ns/net", "--", program]);
    command
}

fn sudo_sh(script: &str) -> Result<Report> {
    let output = host("sh").args(["-c", script]).output()?;
    ensure!(
        output.status.success(),
        "script failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    firewall::parse(&String::from_utf8(output.stdout)?)
}

/// Puts UFW back to its installed state, off. `ufw reset` names its backups
/// to the second and refuses to overwrite one, so earlier backups go first.
fn reset() -> Result<()> {
    let output = host("sh")
        .args([
            "-c",
            "set -e\nufw --force disable >/dev/null\nrm -f /etc/ufw/*.rules.20* /etc/ufw/*.conf.20* /etc/default/ufw.20*\nufw --force reset >/dev/null\nufw --force disable >/dev/null\nufw status | head -n 1",
        ])
        .output()?;
    let status = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success() && status.trim() == "Status: inactive",
        "ufw reset failed: {status} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn read() -> Result<Report> {
    sudo_sh(&firewall::script(None, 60, "")?)
}

fn timer_active(id: &str) -> bool {
    Command::new("systemctl")
        .args([
            "is-active",
            "--quiet",
            &format!("arcnix-firewall-restore-{id}.timer"),
        ])
        .status()
        .is_ok_and(|status| status.success())
}

fn apply(change: &Change, id: &str) -> Result<Report> {
    eprintln!("apply {id}: {change:?}");
    let report = sudo_sh(&firewall::script(Some(change), 60, id)?)?;
    eprintln!("  ufw: {}", report.output);
    ensure!(report.failed.is_none(), "{change:?}: {:?}", report.failed);
    ensure!(report.pending.as_deref() == Some(id), "{report:?}");
    ensure!(timer_active(id), "no restore timer for {change:?}");
    Ok(report)
}

fn confirm(id: &str) -> Result<Report> {
    let report = sudo_sh(&firewall::confirm_script(id)?)?;
    ensure!(report.confirmed == Some(true), "{report:?}");
    ensure!(!timer_active(id), "timer {id} still active");
    Ok(report)
}

fn allow(port: &str) -> NewRule {
    NewRule {
        verdict: Verdict::Allow,
        protocol: Protocol::Tcp,
        port: port.into(),
        source: String::new(),
        comment: String::new(),
    }
}

fn find(rules: &[Rule], wanted: impl Fn(&Rule) -> bool) -> Option<&Rule> {
    rules.iter().find(|rule| wanted(rule))
}

fn allows_port(rule: &Rule, port: &str, v6: bool) -> bool {
    rule.parsed
        && rule.v6 == v6
        && rule.verdict == Some(Verdict::Allow)
        && rule.to_port == port
        && rule.protocol == "tcp"
}

fn delete(rule: &Rule) -> Change {
    Change::Delete {
        number: rule.number,
        tuple: rule.tuple.clone(),
    }
}

fn ssh() -> Option<(ServerProfile, String)> {
    let host = std::env::var("ARCNIX_TEST_FW_HOST").ok()?;
    let password = std::env::var("ARCNIX_TEST_FW_PASSWORD").ok()?;
    Some((
        ServerProfile {
            host,
            port: PORT,
            username: "arcnix-fw".into(),
            connection: Some(ConnectionSettings {
                timeout_seconds: TIMEOUT,
                ..Default::default()
            }),
            ..Default::default()
        },
        password,
    ))
}

/// A fresh SSH handshake, as the window's confirmation is.
fn connect(profile: &ServerProfile, password: &str) -> Result<RemoteSession> {
    let pending = PendingConnection::open(profile)?;
    let fingerprint = pending.fingerprint().to_owned();
    pending.authenticate(password, &fingerprint)
}

#[test]
#[ignore = "requires UFW, systemd and passwordless sudo; changes the host firewall"]
fn changes_ufw_behind_a_restore_timer() -> Result<()> {
    reset()?;
    let start = read()?;
    ensure!(start.installed, "UFW missing");
    let f = &start.firewall;
    ensure!(!f.active && f.rules.is_empty() && f.ipv6, "{f:?}");
    ensure!(f.incoming == Some(Policy::Deny), "{f:?}");
    ensure!(!f.version.is_empty(), "{f:?}");
    let port = PORT.to_string();

    // A rule for anywhere becomes an IPv4 and an IPv6 rule.
    let report = apply(&Change::Add(allow(&port)), "00000000000000a1")?;
    let rules = &report.firewall.rules;
    ensure!(
        find(rules, |r| allows_port(r, &port, false)).is_some(),
        "{rules:?}"
    );
    ensure!(
        find(rules, |r| allows_port(r, &port, true)).is_some(),
        "{rules:?}"
    );
    confirm("00000000000000a1")?;
    // A rollback after a confirmation whose answer was lost keeps the change.
    let late = sudo_sh(&firewall::rollback_script("00000000000000a1")?)?;
    ensure!(late.confirmed == Some(true), "{late:?}");
    ensure!(late.firewall.rules.len() == 2, "{late:?}");

    let report = apply(&Change::Enable, "00000000000000a2")?;
    ensure!(report.firewall.active, "{report:?}");
    ensure!(confirm("00000000000000a2")?.firewall.active, "not active");

    // An unconfirmed change undone at once keeps everything else.
    let limited = NewRule {
        verdict: Verdict::Limit,
        protocol: Protocol::Tcp,
        port: "2222".into(),
        source: "203.0.113.0/24".into(),
        comment: "arcnix ci".into(),
    };
    let report = apply(&Change::Add(limited.clone()), "00000000000000a3")?;
    let rule = find(&report.firewall.rules, |r| {
        r.verdict == Some(Verdict::Limit)
    })
    .ok_or_else(|| anyhow::anyhow!("limit rule missing: {report:?}"))?;
    ensure!(
        rule.from == "203.0.113.0/24" && rule.comment == "arcnix ci" && !rule.v6,
        "{rule:?}"
    );
    ensure!(report.firewall.rules.len() == 3, "{report:?}");
    let report = sudo_sh(&firewall::rollback_script("00000000000000a3")?)?;
    ensure!(report.confirmed == Some(false), "{report:?}");
    ensure!(!timer_active("00000000000000a3"), "timer left behind");
    ensure!(
        report.firewall.active && report.firewall.rules.len() == 2,
        "{report:?}"
    );
    ensure!(report.firewall.rolled_back.is_none(), "{report:?}");

    // A deletion whose rule moved is refused before any timer starts.
    let stale = Change::Delete {
        number: 1,
        tuple: "### tuple ### deny tcp 1 0.0.0.0/0 any 0.0.0.0/0 in".into(),
    };
    let report = sudo_sh(&firewall::script(Some(&stale), 60, "00000000000000a4")?)?;
    ensure!(
        report
            .failed
            .as_deref()
            .is_some_and(|m| m.contains("changed"))
            && report.pending.is_none(),
        "{report:?}"
    );
    ensure!(
        !timer_active("00000000000000a4"),
        "timer for a refused change"
    );

    // Deleting by number removes only the IPv6 copy.
    let v6 = find(&read()?.firewall.rules, |r| allows_port(r, &port, true))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("IPv6 rule missing"))?;
    apply(&delete(&v6), "00000000000000a5")?;
    let report = confirm("00000000000000a5")?;
    let rules = &report.firewall.rules;
    ensure!(
        find(rules, |r| allows_port(r, &port, true)).is_none()
            && find(rules, |r| allows_port(r, &port, false)).is_some(),
        "{rules:?}"
    );

    let reject = Change::Policy {
        direction: Direction::Incoming,
        policy: Policy::Reject,
    };
    apply(&reject, "00000000000000a6")?;
    let report = confirm("00000000000000a6")?;
    ensure!(
        report.firewall.incoming == Some(Policy::Reject),
        "{report:?}"
    );
    let deny = Change::Policy {
        direction: Direction::Incoming,
        policy: Policy::Deny,
    };
    apply(&deny, "00000000000000a7")?;
    confirm("00000000000000a7")?;

    // Blocking SSH with nobody confirming: the timer puts the rule back.
    if let Some((profile, password)) = ssh() {
        let existing = connect(&profile, &password)?;
        let v4 = find(&read()?.firewall.rules, |r| allows_port(r, &port, false))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("IPv4 rule missing"))?;
        let applied = Instant::now();
        apply(&delete(&v4), "00000000000000a8")?;
        ensure!(
            connect(&profile, &password).is_err(),
            "a new SSH connection still works after the rule was deleted"
        );
        // Open connections survive, which is why a disconnect never tells.
        ensure!(
            existing.exec("true")?.exit_code == 0,
            "existing session cut"
        );
        while timer_active("00000000000000a8") {
            if applied.elapsed() > Duration::from_secs(150) {
                bail!("restore timer never ran");
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        let mut report = read()?;
        for _ in 0..30 {
            if find(&report.firewall.rules, |r| allows_port(r, &port, false)).is_some() {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
            report = read()?;
        }
        ensure!(
            find(&report.firewall.rules, |r| allows_port(r, &port, false)).is_some(),
            "{report:?}"
        );
        ensure!(report.firewall.active, "{report:?}");
        ensure!(report.firewall.rolled_back.is_some(), "{report:?}");
        connect(&profile, &password)?;
        // Confirming too late reports the rollback.
        let late = sudo_sh(&firewall::confirm_script("00000000000000a8")?)?;
        ensure!(late.confirmed == Some(false), "{late:?}");
        println!("arcnix-fixture-ok firewall-ssh-restore");
    } else {
        eprintln!("ARCNIX_TEST_FW_HOST not set; skipping the SSH checks");
    }

    apply(&Change::Disable, "00000000000000a9")?;
    let report = confirm("00000000000000a9")?;
    ensure!(!report.firewall.active, "{report:?}");
    ensure!(report.firewall.rolled_back.is_none(), "{report:?}");
    reset()
}

#[test]
#[ignore = "requires the namespaced SSH account and UFW from Linux CI; changes the host firewall"]
fn changes_over_ssh_and_rolls_back_a_lockout() -> Result<()> {
    let Some((profile, password)) = ssh() else {
        eprintln!("ARCNIX_TEST_FW_HOST not set; skipping");
        return Ok(());
    };
    reset()?;
    let session = connect(&profile, &password)?;
    let cancel = AtomicBool::new(false);
    let reconnect = || connect(&profile, &password);
    let port = PORT.to_string();
    let change = |change: &Change| {
        firewall::change(
            &session,
            change,
            Some(&password),
            TIMEOUT,
            &cancel,
            &reconnect,
        )
    };
    let confirmed = |change: &Change| -> Result<firewall::Firewall> {
        let reading = firewall::change(
            &session,
            change,
            Some(&password),
            TIMEOUT,
            &cancel,
            &reconnect,
        )?;
        ensure!(
            reading.outcome == Some(Outcome::Confirmed),
            "{change:?}: {:?}",
            reading.outcome
        );
        reading
            .firewall
            .ok_or_else(|| anyhow::anyhow!("no firewall after {change:?}"))
    };

    let locked = firewall::read(&session, None, TIMEOUT, &cancel)?;
    ensure!(
        matches!(&locked.access, Access::PasswordRequired { error } if error.is_empty()),
        "{locked:?}"
    );
    let rejected = firewall::read(&session, Some("incorrect"), TIMEOUT, &cancel)?;
    ensure!(
        matches!(&rejected.access, Access::PasswordRequired { error } if !error.is_empty()),
        "{rejected:?}"
    );
    let reading = firewall::read(&session, Some(&password), TIMEOUT, &cancel)?;
    ensure!(
        reading.access == Access::Granted && reading.systemd,
        "{reading:?}"
    );
    ensure!(reading.window == 120, "{reading:?}");
    let endpoint = reading
        .endpoint
        .ok_or_else(|| anyhow::anyhow!("no SSH endpoint"))?;
    ensure!(endpoint.port == PORT, "{endpoint:?}");
    ensure!(endpoint.server.to_string() == profile.host, "{endpoint:?}");

    // Enabling without a rule for the SSH port is refused before anything runs.
    let refused = change(&Change::Enable).unwrap_err().to_string();
    ensure!(refused.contains("block new SSH connections"), "{refused}");

    confirmed(&Change::Add(allow(&port)))?;
    ensure!(confirmed(&Change::Enable)?.active, "UFW not active");

    let firewall = firewall::read(&session, Some(&password), TIMEOUT, &cancel)?
        .firewall
        .unwrap();
    let v4 = find(&firewall.rules, |r| allows_port(r, &port, false))
        .cloned()
        .unwrap();
    let refused = change(&delete(&v4)).unwrap_err().to_string();
    ensure!(refused.contains("block new SSH connections"), "{refused}");

    // A rule Arcnix can't judge (it names an interface) makes the check stand
    // aside; the deletion then really blocks SSH, the new connection fails,
    // and the change is undone through the session that stayed open.
    eprintln!("insert an interface rule the lockout check can't judge");
    let client = endpoint.client.to_string();
    let output = host("ufw")
        .args([
            "insert",
            "1",
            "deny",
            "in",
            "on",
            "arcnixnone",
            "from",
            &client,
            "to",
            "any",
            "port",
            &port,
            "proto",
            "tcp",
        ])
        .output()?;
    ensure!(
        output.status.success(),
        "ufw insert failed: {:?} {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let firewall = firewall::read(&session, Some(&password), TIMEOUT, &cancel)?
        .firewall
        .unwrap();
    let v4 = find(&firewall.rules, |r| allows_port(r, &port, false))
        .cloned()
        .unwrap();
    let reading = change(&delete(&v4))?;
    ensure!(
        matches!(&reading.outcome, Some(Outcome::RolledBack(reason)) if reason.contains("new SSH connection")),
        "{:?}",
        reading.outcome
    );
    let firewall = reading
        .firewall
        .ok_or_else(|| anyhow::anyhow!("no firewall after the rollback"))?;
    ensure!(
        find(&firewall.rules, |r| allows_port(r, &port, false)).is_some() && firewall.active,
        "{firewall:?}"
    );
    ensure!(
        firewall.rolled_back.is_none() && !firewall.waiting,
        "{firewall:?}"
    );
    connect(&profile, &password)?;

    ensure!(!confirmed(&Change::Disable)?.active, "UFW still active");
    println!("arcnix-fixture-ok firewall-ssh-lockout");
    reset()
}
