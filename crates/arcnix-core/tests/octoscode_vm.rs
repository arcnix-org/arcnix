//! Octoscode (Octos M3a) on a real OpenSSH server: the disposable VM of
//! tools/copilot_command_vm.py, and no other. The first test's programs are stand-ins that only say
//! a version. The second test installs the published packages (110 MB), and does so only with
//! ARCNIX_TEST_OCTOSCODE_DOWNLOAD=1.
//!
//! Run with ARCNIX_TEST_COMMAND_VM=<its ready file>
//! cargo test -p arcnix-core --test octoscode_vm -- --ignored
use anyhow::{Context as _, Result, ensure};
use arcnix_core::automation::remote_tasks::quote;
use arcnix_core::config::model::{AuthMethod, ServerProfile};
use arcnix_core::connection::remote::{PendingConnection, RemoteSession};
use arcnix_core::software::octoscode::{self, Backend};
use arcnix_core::software::octoscode_install::{OCTOS_VERSION, OCTOSCODE_VERSION, Refusal, stage};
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

/// The reviewed installation, as an account that may not use sudo: saved and run by the line the
/// terminal gets, then found, and refused where it is already there.
#[test]
#[ignore = "requires tools/copilot_command_vm.py, and downloads the published packages"]
fn it_is_installed_by_the_reviewed_script() -> Result<()> {
    if std::env::var("ARCNIX_TEST_OCTOSCODE_DOWNLOAD").as_deref() != Ok("1") {
        eprintln!("skipped: ARCNIX_TEST_OCTOSCODE_DOWNLOAD is not 1");
        return Ok(());
    }
    let remote = connect("denied")?;
    let left = "find \"$HOME\" -mindepth 1 -maxdepth 1 | sort";
    let before = remote.exec(left)?.stdout;
    ensure!(!before.contains("/.octos") && !before.contains("/.local"));
    let installation = octoscode::find(&remote)?
        .installation()
        .ok()
        .context("installed already, or not offered here")?;
    ensure!(installation.octoscode && installation.octos);

    let line = stage(&remote, &installation)?;
    let saved = line.split("octoscode-install '").nth(1);
    let saved = saved.and_then(|rest| rest.split('\'').next());
    let saved = saved.context("the script's path")?;
    let saved = remote.exec(&format!("stat -c %a '{saved}'; cat '{saved}'"))?;
    assert_eq!(saved.stdout, format!("600\n{}", installation.script));
    let run = |line: &str| -> Result<String> {
        let log = "/var/tmp/arcnix-octoscode-install.log";
        remote.exec(&format!(
            "rm -f {log}; nohup sh -c {} > {log} 2>&1 < /dev/null &",
            quote(&format!("{line}; echo \"status $?\"; echo ENDED"))
        ))?;
        for _ in 0..300 {
            let said = remote.exec(&format!("cat {log}"))?.stdout;
            if said.ends_with("ENDED\n") {
                remote.exec(&format!("rm -f {log}"))?;
                return Ok(said);
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        anyhow::bail!("the installation did not end")
    };
    // Octos is taken back when Octoscode has nowhere to go.
    remote.exec("echo mine > \"$HOME/.local\"")?;
    let undone = run(&stage(&remote, &installation)?)?;
    let kept = remote
        .exec("cat \"$HOME/.local\" && rm \"$HOME/.local\"")?
        .stdout;
    let after_undone = remote.exec(left)?.stdout;
    // A script that was changed after it was read is not run.
    let changed = stage(&remote, &installation)?;
    let file = changed.split("octoscode-install '").nth(1);
    let file = file.and_then(|rest| rest.split('\'').next());
    let file = file.context("the script's path")?;
    let refused = remote.exec(&format!("echo 'exit 0' >> '{file}'; {changed}"))?;
    remote.exec(&format!("rm -f '{file}'"))?;
    let said = run(&line)?;
    let found = octoscode::check(&remote, &octoscode::find(&remote)?)?;
    // A second run of the same script refuses, and changes nothing.
    let again = run(&stage(&remote, &installation)?)?;
    let running = remote.exec("pgrep -u \"$(id -u)\" -x octos || :")?.stdout;
    // Only what the installation made: neither folder was there before.
    remote.exec(
        "rm -rf \"$HOME/.octos\" \"$HOME/.local/bin/octoscode\"; rmdir \"$HOME/.local/bin\" \"$HOME/.local\"",
    )?;

    assert!(undone.contains("/.local cannot be made"), "{undone}");
    assert!(undone.contains("status 1\n") && kept == "mine\n");
    let without_line = |text: &str| -> Vec<String> {
        let own = |line: &&str| !line.contains("/.arcnix-octoscode.");
        text.lines().filter(own).map(str::to_owned).collect()
    };
    assert_eq!(without_line(&after_undone), without_line(&before));
    assert_eq!(refused.exit_code, 1);
    assert!(refused.stderr.contains("is not the script you read"));
    assert!(said.contains("Installed Octoscode"), "{said}");
    assert!(said.contains("status 0\n") && again.contains("status 1\n"));
    let version = |program: &Option<octoscode::Program>| program.as_ref()?.version.clone();
    assert_eq!(version(&found.octoscode), Some(OCTOSCODE_VERSION), "{said}");
    assert_eq!(version(&found.octos), Some(OCTOS_VERSION));
    assert_eq!(found.backend(), Backend::Ready);
    assert_eq!(found.installation(), Err(Refusal::Nothing));
    assert!(again.contains("is already there"), "{again}");
    assert_eq!(running, "", "nothing was started");
    assert_eq!(remote.exec(left)?.stdout, before, "nothing else is left");
    Ok(())
}
