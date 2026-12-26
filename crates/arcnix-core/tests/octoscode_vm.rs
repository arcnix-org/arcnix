//! Octoscode (Octos M3a) on a real OpenSSH server: the disposable VM of
//! tools/copilot_command_vm.py, and no other. The programs found here are stand-ins that only say a
//! version.
//!
//! Run with ARCNIX_TEST_COMMAND_VM=<its ready file>
//! cargo test -p arcnix-core --test octoscode_vm -- --ignored
use anyhow::{Context as _, Result, ensure};
use arcnix_core::config::model::{AuthMethod, ServerProfile};
use arcnix_core::connection::remote::{PendingConnection, RemoteSession};
use arcnix_core::software::octoscode::{self, Backend};
use semver::Version;
use serde_json::Value;

fn connect(account: &str) -> Result<RemoteSession> {
    let ready = std::env::var("ARCNIX_TEST_COMMAND_VM")
        .context("Run tools/copilot_command_vm.py up and set ARCNIX_TEST_COMMAND_VM")?;
    let ready: Value = serde_json::from_slice(&std::fs::read(ready)?)?;
    let text = |value: &Value| value.as_str().map(str::to_owned).context("ready file");
    let addr: std::net::SocketAddrV4 = text(&ready["address"])?.parse()?;
    ensure!(addr.ip().is_private(), "Only a local VM");
    let profile = ServerProfile {
        id: "octoscode-vm".into(),
        host: addr.ip().to_string(),
        port: addr.port(),
        username: account.into(),
        auth: AuthMethod::Password,
        ..Default::default()
    };
    let pending = PendingConnection::open(&profile)?;
    let fingerprint = pending.fingerprint().to_owned();
    pending.authenticate(&text(&ready["accounts"][account])?, &fingerprint)
}

/// Found where the account's own shell finds it, said to be root by user id and not by name, and
/// opened by a command that keeps it from downloading anything.
#[test]
#[ignore = "requires tools/copilot_command_vm.py"]
fn it_is_found_and_opened_as_the_account_that_signed_in() -> Result<()> {
    let ops = octoscode::find(&connect("ops")?)?;
    assert_eq!(ops.root, Some(true), "a user id of 0 under another name");

    let remote = connect("free")?;
    let none = octoscode::find(&remote)?;
    ensure!(none.octoscode.is_none(), "left from an earlier run");
    assert_eq!((none.root, none.backend()), (Some(false), Backend::Missing));

    let put = r#"set -e; umask 077; mkdir -p "$HOME/.local/bin" "$HOME/.octos/bin"
printf '#!/bin/sh\n[ "$1" = --version ] && { echo "octoscode 0.3.1 (test)"; exit; }\necho "$OCTOSCODE_NO_AUTO_INSTALL in $PWD"\n' > "$HOME/.local/bin/octoscode"
printf '#!/bin/sh\necho "octos 2.0.3"\n' > "$HOME/.octos/bin/octos"
chmod 700 "$HOME/.local/bin/octoscode" "$HOME/.octos/bin/octos""#;
    remote.exec(put)?;
    let shown = octoscode::find(&remote);
    let found = shown
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error:#}"))
        .and_then(|shown| octoscode::check(&remote, shown));
    let opened = found
        .as_ref()
        .ok()
        .and_then(|found| found.command().ok())
        .map(|command| remote.exec(&format!("cd /var/tmp && {command}")));
    // Only what this test put there; the folders go if nothing else is in them.
    remote.exec(
        r#"rm -f "$HOME/.local/bin/octoscode" "$HOME/.octos/bin/octos"; rmdir "$HOME/.local/bin" "$HOME/.local" "$HOME/.octos/bin" "$HOME/.octos" 2>/dev/null || :"#,
    )?;
    let (shown, found) = (shown?, found?);
    assert_eq!((shown.checked, shown.backend()), (false, Backend::Unknown));
    let octoscode = found.octoscode.as_ref().context("not found")?;
    assert_eq!(octoscode.path, "/home/free/.local/bin/octoscode");
    assert_eq!(octoscode.version, Some(Version::new(0, 3, 1)));
    assert_eq!(found.backend(), Backend::Ready);
    let opened = opened.context("no command")??;
    assert_eq!(opened.stdout.trim(), "1 in /var/tmp");
    Ok(())
}
