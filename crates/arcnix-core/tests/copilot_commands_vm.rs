//! Approved copilot commands (Octos M2b) and file edits (M2c) on a real OpenSSH server with real
//! sudo: the disposable VM of tools/copilot_command_vm.py, and no other. Each command adds a line
//! to a file of its own there, so what really ran is counted.
//!
//! Run with ARCNIX_TEST_COMMAND_VM=<its ready file>
//! cargo test -p arcnix-core --test copilot_commands_vm -- --ignored
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use std::{fs, thread};

use anyhow::{Context as _, Result};
use arcnix_core::automation::copilot::args::Args;
use arcnix_core::automation::copilot::executor::{
    Asks, Doubt, Fetch, Handled, Kind, Link, Privilege, RunCard, RunEnd, ToolHost,
};
use arcnix_core::automation::copilot::servers;
use arcnix_core::config::model::{AuthMethod, ServerProfile};
use serde_json::{Value, json};

mod copilot_commands;
use copilot_commands::{Connected, FORGES, code, connect};

struct Account {
    connected: Connected,
    password: String,
    /// The file its counted commands add to.
    count: String,
}

fn account(name: &str) -> Result<Account> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let ready = std::env::var("ARCNIX_TEST_COMMAND_VM")
        .context("Run tools/copilot_command_vm.py up and set ARCNIX_TEST_COMMAND_VM")?;
    let ready: Value = serde_json::from_slice(&fs::read(ready)?)?;
    let text = |value: &Value| value.as_str().map(str::to_owned).context("ready file");
    let addr: std::net::SocketAddrV4 = text(&ready["address"])?.parse()?;
    anyhow::ensure!(addr.ip().is_private(), "Only a local VM");
    let password = text(&ready["accounts"][name])?;
    let profile = ServerProfile {
        id: "command-vm".into(),
        host: addr.ip().to_string(),
        port: addr.port(),
        username: name.into(),
        auth: AuthMethod::Password,
        ..Default::default()
    };
    let unique = format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    Ok(Account {
        connected: connect(&profile, &password)?,
        password,
        count: format!("/var/tmp/arcnix-count-{unique}"),
    })
}

impl Account {
    /// Adds who ran it to the file, then does `rest`.
    fn counted(&self, rest: &str) -> String {
        format!("id -u >> {}; {rest}", self.count)
    }
    /// The account ids that ran the counted command, once nothing more changes.
    fn ran(&self) -> Result<Vec<String>> {
        thread::sleep(Duration::from_millis(500));
        let read = format!("cat {} 2>/dev/null; true", self.count);
        let (_, end, output) = self.connected.run(json!({"command": read}));
        anyhow::ensure!(code(&end) == Some(0), "{end:?}");
        Ok(output.text().0.lines().map(str::to_owned).collect())
    }
    fn administrator(&self, rest: &str, password: Option<&str>) -> (Handled, RunEnd, String) {
        let args = json!({"command": self.counted(rest), "administrator": true});
        let card = self.connected.card(args);
        let (handled, end, output) = self.connected.approve(&card, password);
        (handled, end, output.text().0)
    }
}

/// sudo wants a password: none, then a wrong one, then the right one on the same card. It ran once,
/// as root, and the password stayed with sudo.
#[test]
#[ignore = "requires the disposable command VM"]
fn sudo_with_a_password() -> Result<()> {
    let on = account("deploy")?;
    let args = json!({
        "command": on.counted("echo 'Sorry, try again.' >&2; IFS= read -r x; echo \"read:$x\"; exit 1"),
        "administrator": true,
    });
    let card = on.connected.card(args);
    let mut asked = Vec::new();
    for password in [None, Some("not-the-password")] {
        let (handled, ..) = on.connected.approve(&card, password);
        let Handled::AskingRun(again) = handled else {
            panic!("{handled:?}");
        };
        asked.push(again.password);
        assert!(!on.connected.journal().contains("dispatching"));
    }
    assert_eq!(asked, [Asks::Needed, Asks::Rejected]);
    let (_, end, output) = on.connected.approve(&card, Some(&on.password));
    // A refusal the command prints is its output, not sudo's.
    assert_eq!((code(&end), output.text().0.as_str()), (Some(1), "read:\n"));
    assert_eq!(on.ran()?, ["0"]);
    let told = format!(
        "{:?}{}",
        on.connected.sent.0.lock().unwrap(),
        on.connected.journal()
    );
    assert!(!told.contains(&on.password) && !told.contains("not-the-password"));

    // The next one asks again or uses what sudo remembers, and runs once either way.
    let (handled, end, _) = on.administrator("true", None);
    match handled {
        Handled::AskingRun(card) => assert_eq!(card.password, Asks::Needed),
        _ => assert_eq!(code(&end), Some(0)),
    }
    Ok(())
}

#[test]
#[ignore = "requires the disposable command VM"]
fn sudo_without_a_password_and_root_itself() -> Result<()> {
    let on = account("free")?;
    let (_, end, output) = on.administrator("id -un; exit 7", None);
    assert_eq!((code(&end), output.as_str()), (Some(7), "root\n"));
    assert_eq!(on.ran()?, ["0"]);
    // The same account without administrator is not root.
    let (_, end, output) = on.connected.run(json!({"command": "id -un"}));
    assert_eq!((code(&end), output.text().0.as_str()), (Some(0), "free\n"));

    let root = account("root")?;
    for administrator in [false, true] {
        let command = root.counted("id -un; kill -9 $$");
        let args = json!({"command": command, "administrator": administrator});
        let (_, end, output) = root.connected.run(args);
        assert_eq!(
            (code(&end), output.text().0.as_str()),
            (Some(137), "root\n")
        );
    }
    assert_eq!(root.ran()?, ["0", "0"]);
    Ok(())
}

/// Real accounts: root under its own and under another name, ordinary ones whatever sudo gives
/// them, and one whose user id the server does not tell. What each card says is what the command
/// finds.
#[test]
#[ignore = "requires the disposable command VM"]
fn a_card_tells_root_by_the_effective_user_id() -> Result<()> {
    for (name, privilege, id) in [
        ("deploy", Privilege::Account, None),
        ("free", Privilege::Account, None),
        ("root", Privilege::Root, Some("0\n")),
        ("ops", Privilege::Root, Some("0\n")),
        ("opaque", Privilege::Unknown, None),
    ] {
        let on = account(name)?;
        let card = on.connected.card(json!({"command": "id -u"}));
        assert_eq!((card.privilege, card.account.as_str()), (privilege, name));
        assert!(card.address.ends_with(":22"), "{}", card.address);
        let (_, end, output) = on.connected.approve(&card, None);
        assert_eq!(code(&end), Some(0), "{name}");
        let said = output.text().0;
        assert_eq!(said == "0\n", id.is_some(), "{name}: {said}");
    }
    Ok(())
}

/// An account sudo refuses, and one it serves only from a terminal: never sent, and said so.
#[test]
#[ignore = "requires the disposable command VM"]
fn sudo_that_refuses() -> Result<()> {
    for name in ["denied", "noterm"] {
        let on = account(name)?;
        let password = on.password.clone();
        let (_, end, _) = on.administrator("true", Some(&password));
        assert_eq!(end, RunEnd::Refused(Kind::SudoUnavailable), "{name}");
        assert_eq!(on.ran()?, [""; 0], "{name}");
    }
    Ok(())
}

/// Against a real sshd: false reports, a helper or a connection the command ends, and a command
/// that is no longer waited for.
#[test]
#[ignore = "requires the disposable command VM"]
fn ends_on_a_real_server() -> Result<()> {
    let lost = RunEnd::Unknown(Doubt::NoReport);
    // The sshd process that serves this very session.
    let sshd = "p=$PPID; while [ \"$(ps -o comm= -p $p)\" != sshd ]; do p=$(ps -o ppid= -p $p | tr -d ' '); done; kill -9 $p; sleep 1";
    for name in ["free", "root"] {
        let on = account(name)?;
        let (_, end, _) = on.administrator(&format!("{FORGES}exit 9"), None);
        assert_eq!(code(&end), Some(9), "{name}");
        for ends in ["kill -9 $PPID; sleep 1", sshd] {
            let (_, end, _) = on.administrator(&format!("{FORGES}{ends}"), None);
            assert_eq!(end, lost, "{name}: {ends}");
        }
        assert_eq!(on.ran()?, ["0", "0", "0"], "{name}: once each");
    }

    // Something left running holds the output open: the end is known all the same.
    let on = account("free")?;
    let started = Instant::now();
    let (_, end, _) = on.connected.run(json!({"command": "sleep 30 & exit 3"}));
    assert_eq!(code(&end), Some(3));
    assert!(started.elapsed() < Duration::from_secs(10));

    // Stopping only stops waiting: this command goes on, and its file shows it.
    let slow = format!("sleep 3; {}", on.counted("true"));
    let card = on.connected.card(json!({"command": slow}));
    let (executor, call_id) = (Arc::clone(&on.connected.executor), card.call_id.clone());
    let stop = thread::spawn(move || {
        thread::sleep(Duration::from_millis(1500));
        assert!(executor.stop_run(&call_id));
    });
    let (_, end, _) = on.connected.approve(&card, None);
    stop.join().unwrap();
    assert_eq!(end, RunEnd::Unknown(Doubt::Stopped));
    assert_eq!(on.ran()?, [""; 0], "not yet");
    thread::sleep(Duration::from_secs(4));
    assert_eq!(on.ran()?.len(), 1, "it went on");
    Ok(())
}

/// A real systemd's services: the login's `user@<id>` and every other instance leave without what
/// may name a person, no name holds the account, and the name the copilot got asks for the real
/// one.
#[test]
#[ignore = "requires the disposable command VM"]
fn real_services_leave_without_account_names() -> Result<()> {
    use arcnix_core::automation::copilot::args::Args;
    use arcnix_core::automation::copilot::executor::{Fetch, Link};
    use arcnix_core::automation::copilot::names::{Services, conceal};

    let account = account("deploy")?;
    let identity = account
        .connected
        .executor
        .session_identity("S")
        .context("a session")?;
    let read = |args: &Args| {
        let fetch = Fetch {
            link: Link(77),
            args,
            identity: &identity,
            cancel: &std::sync::atomic::AtomicBool::new(false),
            registration: &std::sync::OnceLock::new(),
            limit: 1 << 20,
        };
        use arcnix_core::automation::copilot::executor::ToolHost;
        account
            .connected
            .reads
            .fetch(&fetch)
            .map_err(anyhow::Error::msg)
    };
    let raw = read(&Args::Services)?;
    let mut kept = Services::default();
    let list = conceal(&Args::Services, &json!({}), raw.clone(), &mut kept).context("a list")?;
    let units = |list: &Value| -> Vec<String> {
        let rows = list["services"].as_array().unwrap().iter();
        rows.map(|row| row["unit"].as_str().unwrap().to_owned())
            .collect()
    };
    let (real, shown) = (units(&raw), units(&list));
    assert_eq!(real.len(), shown.len());
    assert!(!list.to_string().contains("deploy") && list.get("accounts").is_none());
    let at = real
        .iter()
        .position(|unit| unit.starts_with("user@") && unit != "user@.service")
        .context("a login has its user@ service")?;
    assert!(shown[at].starts_with("user@concealed-"), "{}", shown[at]);
    let asked = json!({"unit": shown[at]});
    assert_eq!(kept.resolve(&asked), Ok(json!({"unit": real[at]})));
    let args = Args::ServiceStatus {
        unit: real[at].clone(),
    };
    let status = conceal(&args, &asked, read(&args)?, &mut kept).context("a status")?;
    assert_eq!(status["unit"], shown[at]);
    assert_eq!(status["active_state"], "active");
    // Ordinary services keep their names.
    assert!(shown.iter().any(|unit| unit == "ssh.service"));
    Ok(())
}

/// Approved file edits (Octos M2c) through the real sshd, whose SFTP does not replace files by
/// itself: the account's own `mv` does. Owner, group and mode stay, a file the account may read but
/// not replace stays as it was, and neither leaves anything beside it.
#[test]
#[ignore = "requires the disposable command VM"]
fn an_approved_edit_is_saved_on_a_real_server() -> Result<()> {
    let edit = |on: &Account, path: &str| -> Result<RunCard> {
        let identity = on.connected.executor.session_identity("S").context("S")?;
        let args = Args::Read {
            path: path.into(),
            start: 1,
            end: 1,
        };
        let read = on.connected.reads.fetch(&Fetch {
            link: Link(0),
            args: &args,
            identity: &identity,
            cancel: &Default::default(),
            registration: &Default::default(),
            limit: 64 * 1024,
        });
        let read = read.map_err(anyhow::Error::msg)?;
        let args = json!({
            "path": path, "version": read["version"],
            "edits": [{"current": "port = 80\n", "replacement": "port = 8080\n"}],
        });
        match on.connected.ask(servers::EDIT_TOOL, args) {
            Handled::AskingRun(card) => Ok(*card),
            other => anyhow::bail!("expected a card, got {other:?}"),
        }
    };
    let deploy = account("deploy")?;
    let root = account("root")?;
    let dir = format!("{}-edit", deploy.count);
    let (mine, theirs) = (
        format!("{dir}/mine.conf"),
        format!("{dir}/root/theirs.conf"),
    );
    // All in a directory of this test's own.
    let shell = |on: &Account, command: String| {
        let (_, end, output) = on.connected.run(json!({ "command": command }));
        assert_eq!(code(&end), Some(0), "{command}: {output:?}");
        output.text().0
    };
    let text = "# app\\nport = 80\\n";
    shell(
        &deploy,
        format!("mkdir {dir} && printf '{text}' > {mine} && chmod 640 {mine}"),
    );
    shell(
        &root,
        format!("mkdir {dir}/root && printf '{text}' > {theirs} && chmod 644 {theirs}"),
    );
    let state = |path: &str| shell(&root, format!("stat -c '%U %G %a' {path}; cat {path}"));

    let card = edit(&deploy, &mine)?;
    assert_eq!(card.privilege, Privilege::Account);
    let (_, end, _) = deploy.connected.approve(&card, None);
    assert!(matches!(end, RunEnd::Applied { .. }), "{end:?}");
    assert_eq!(state(&mine), "deploy deploy 640\n# app\nport = 8080\n");

    // Root saves a file of another account, which stays that account's.
    shell(&deploy, format!("printf '{text}' > {mine}"));
    let card = edit(&root, &mine)?;
    assert_eq!(card.privilege, Privilege::Root);
    let (_, end, _) = root.connected.approve(&card, None);
    assert!(matches!(end, RunEnd::Applied { .. }), "{end:?}");
    assert_eq!(state(&mine), "deploy deploy 640\n# app\nport = 8080\n");

    // Readable, and not this account's to replace.
    let card = edit(&deploy, &theirs)?;
    let (_, end, _) = deploy.connected.approve(&card, None);
    assert_eq!(end, RunEnd::Unchanged(Kind::NotSaved));
    assert_eq!(state(&theirs), "root root 644\n# app\nport = 80\n");

    // Changed by someone else since it was read.
    let card = edit(&root, &theirs)?;
    shell(&root, format!("echo '# more' >> {theirs}"));
    let (_, end, _) = root.connected.approve(&card, None);
    assert_eq!(end, RunEnd::Refused(Kind::Conflict));
    assert_eq!(state(&theirs), "root root 644\n# app\nport = 80\n# more\n");

    let left = shell(&root, format!("find {dir} -type f | sort"));
    assert_eq!(left, format!("{mine}\n{theirs}\n"));
    shell(&root, format!("rm -r {dir}"));
    Ok(())
}
