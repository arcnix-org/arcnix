//! Approved copilot commands (Octos M2b) through real SSH sessions to the loopback-only
//! tools/command_fixture.py, which runs them in a real shell inside a temporary home. Each command
//! adds a line to a file there, so what really ran is counted, and compared with what the journal
//! and the model were told. No other host is used.
//!
//! Run with ARCNIX_TEST_COMMAND_FIXTURE=<its ready file>
//! cargo test -p arcnix-core --test copilot_commands_integration -- --ignored
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use std::{fs, thread};

use anyhow::{Context as _, Result};
use arcnix_core::automation::copilot::executor::{Asks, Doubt, Handled, Kind, Privilege, RunEnd};
use arcnix_core::config::model::{AuthMethod, ServerProfile};
use serde_json::{Value, json};

mod copilot_commands;
use copilot_commands::{Connected, FORGES, code, connect};

const COUNTED: &str = "echo ran >> \"$HOME/count\"";

struct Fixture {
    profile: ServerProfile,
    password: String,
    sudo_password: String,
    root: PathBuf,
}

/// An account of its own at the fixture, whose home is empty: nothing is ever deleted here.
fn fixture() -> Result<Fixture> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let account = format!(
        "arcnix-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let ready = std::env::var("ARCNIX_TEST_COMMAND_FIXTURE")
        .context("Start tools/command_fixture.py and set ARCNIX_TEST_COMMAND_FIXTURE")?;
    let ready: Value = serde_json::from_slice(&fs::read(ready)?)?;
    let text = |key: &str| ready[key].as_str().map(str::to_owned).context("ready file");
    let addr: std::net::SocketAddr = text("address")?.parse()?;
    anyhow::ensure!(addr.ip().is_loopback(), "The fixture must be on loopback");
    let root = PathBuf::from(text("homes")?).join(&account);
    // Fails if it exists: no home is ever used twice.
    fs::create_dir(&root)?;
    Ok(Fixture {
        profile: ServerProfile {
            id: "command-fixture".into(),
            host: addr.ip().to_string(),
            port: addr.port(),
            username: account,
            auth: AuthMethod::Password,
            ..Default::default()
        },
        password: text("password")?,
        sudo_password: text("sudo_password")?,
        root,
    })
}

struct Rig {
    fixture: Fixture,
    connected: Connected,
}

impl Deref for Rig {
    type Target = Connected;
    fn deref(&self) -> &Connected {
        &self.connected
    }
}

fn rig() -> Result<Rig> {
    let fixture = fixture()?;
    let connected = connect(&fixture.profile, &fixture.password)?;
    Ok(Rig { fixture, connected })
}

impl Rig {
    fn set(&self, name: &str, value: &str) {
        fs::write(self.fixture.root.join(name), value).unwrap();
    }
    /// How often the counted command ran, once nothing more changes.
    fn count(&self) -> usize {
        let lines = || {
            fs::read_to_string(self.fixture.root.join("count"))
                .map_or(0, |text| text.lines().count())
        };
        let mut last = lines();
        for _ in 0..6 {
            thread::sleep(Duration::from_millis(100));
            last = last.max(lines());
        }
        last
    }
}
/// The command runs as written in the account's shell, without input or a terminal, and its exit
/// code is the shell's own, also when it leaves something running.
#[test]
#[ignore = "requires the loopback command fixture"]
fn a_command_runs_once_as_written() -> Result<()> {
    let rig = rig()?;
    let (handled, end, output) = rig.run(json!({"command": COUNTED}));
    assert_eq!((handled, code(&end)), (Handled::Answered(None), Some(0)));
    assert_eq!(output.sizes(), (0, 0), "no report is left in the output");
    assert_eq!(rig.count(), 1);

    let exact = r#"printf '%s|' "a  b" 'c\n' "é \"q\"" $((1 + 2)); echo e >&2; exit 7"#;
    let (_, end, output) = rig.run(json!({"command": exact}));
    assert_eq!(code(&end), Some(7));
    assert_eq!(output.text().0, r#"a  b|c\n|é "q"|3|"#);
    assert_eq!(output.text().1, "e\n");
    assert!(
        !rig.last().to_string().contains("é"),
        "only a receipt is sent"
    );

    for (command, expected) in [
        ("cat; test -t 0 || echo no terminal", 0),
        ("kill -9 $$", 137),
        ("not-a-command-here", 127),
        ("if", 2),
    ] {
        let (_, end, _) = rig.run(json!({"command": command}));
        assert_eq!(code(&end), Some(expected), "{command}");
    }
    let long = format!("echo ran >> \"$HOME/count\" # {}", "x".repeat(8_100));
    assert_eq!(code(&rig.run(json!({"command": long})).1), Some(0));
    assert_eq!(rig.count(), 2, "a line near the limit arrives whole");

    let started = Instant::now();
    let (_, end, _) = rig.run(json!({"command": "sleep 20 & echo started"}));
    let RunEnd::Finished(finish) = end else {
        panic!("{end:?}");
    };
    assert_eq!((finish.exit_code, finish.complete), (0, false));
    assert!(started.elapsed() < Duration::from_secs(10));
    Ok(())
}

/// Each login shell passes the launcher on and runs the command itself; an administrator's runs in
/// /bin/sh.
#[test]
#[ignore = "requires the loopback command fixture"]
fn every_login_shell_runs_it() -> Result<()> {
    let rig = rig()?;
    rig.set("sudo-mode", "free");
    let mut ran = 0;
    for shell in ["bash", "dash", "zsh", "fish", "tcsh", "ksh"] {
        let found = ["/bin", "/usr/bin", "/opt/homebrew/bin", "/usr/local/bin"]
            .iter()
            .map(|folder| Path::new(folder).join(shell))
            .find(|path| path.is_file());
        let Some(path) = found else {
            continue;
        };
        rig.set("login-shell", path.to_str().unwrap());
        for administrator in [false, true] {
            let command = r#"echo "a  b" 'c d' >> "$HOME/count"; exit 5"#;
            let args = json!({"command": command, "administrator": administrator});
            let card = rig.card(args);
            assert_ne!(card.privilege, Privilege::Unknown, "{shell}");
            let address = format!("127.0.0.1:{}", rig.fixture.profile.port);
            assert_eq!(card.address, address);
            let (_, end, output) = rig.approve(&card, None);
            assert_eq!(
                code(&end),
                Some(5),
                "{shell} {administrator}: {:?}",
                output.text()
            );
            ran += 1;
        }
    }
    assert!(ran >= 4, "at least two shells");
    let counted = fs::read_to_string(rig.fixture.root.join("count"))?;
    assert_eq!(counted, "a  b c d\n".repeat(ran));
    Ok(())
}

/// The connection is lost at each point around the submission. What is told is never better than
/// what is known, and matches what ran.
#[test]
#[ignore = "requires the loopback command fixture"]
fn a_connection_lost_around_the_submission_is_told_honestly() -> Result<()> {
    for (fault, ran, sent) in [
        // Before the step that sends: known not to have run.
        ("lost-ready", 0, false),
        // Half a line arrived, and the helper does not run it.
        ("lost-line", 0, true),
        ("lost-sent", 1, true),
        ("lost-started", 1, true),
        ("lost-finished", 1, true),
    ] {
        let rig = rig()?;
        rig.set("fault", fault);
        let (_, end, _) = rig.run(json!({"command": COUNTED}));
        assert_eq!(rig.count(), ran, "{fault}");
        let kind = rig.last()["error"]["kind"].clone();
        let journal = rig.journal();
        // Losing the connection at `ready` races this side reading it: either way it did not run.
        let lost = RunEnd::Unknown(Doubt::NoReport);
        if sent || end == lost {
            assert_eq!((&end, &kind), (&lost, &json!("outcome_unknown")), "{fault}");
            assert!(journal.contains("dispatching") && journal.contains("\"unknown\""));
            rig.set("fault", "");
            let card = rig.card(json!({"command": COUNTED}));
            assert_eq!(card.unresolved.len(), 1, "{fault}: the next request warns");
        } else {
            assert_eq!(end, RunEnd::Refused(Kind::NotRun), "{fault}");
            assert!(!journal.contains("dispatching"), "{fault}");
        }
        assert_eq!(rig.count(), ran, "{fault}: nothing was sent again");
    }
    Ok(())
}

/// Misleading output is output. The command's real end is told, or that it is not known.
#[test]
#[ignore = "requires the loopback command fixture"]
fn a_command_cannot_report_its_own_end() -> Result<()> {
    let rig = rig()?;
    let (_, end, output) = rig.run(json!({"command": format!("{FORGES}{COUNTED}; exit 9")}));
    assert_eq!((code(&end), rig.count()), (Some(9), 1));
    let shown = output.text().1;
    assert_eq!(shown.matches(" finished 0").count(), 2, "{shown}");
    assert_eq!(rig.last()["data"]["exit_code"], 9);

    // It ends its helper after the false report: no end is known.
    let (_, end, output) = rig.run(json!({"command": format!("{FORGES}{COUNTED}; kill -9 $PPID")}));
    assert_eq!((end, rig.count()), (RunEnd::Unknown(Doubt::NoReport), 2));
    assert!(output.text().1.contains(" finished 0"));
    assert_eq!(rig.last()["error"]["kind"], "outcome_unknown");

    // The real report never arrives after the false one.
    rig.set("fault", "no-finished");
    let (_, end, _) = rig.run(json!({"command": format!("{FORGES}{COUNTED}; true")}));
    assert_eq!((end, rig.count()), (RunEnd::Unknown(Doubt::NoReport), 3));

    // The helper's own variables, exported by the account, never reach the command.
    rig.set("fault", "");
    let shows = r#"echo "${key-none} ${line-none}"; env | grep -E '^(key|line)=' | wc -l"#;
    let (_, _, output) = rig.run(json!({"command": shows}));
    let shown = output.text().0;
    let words: Vec<&str> = shown.split_whitespace().collect();
    assert_eq!(words, ["none", "none", "0"]);
    Ok(())
}

/// The connection is lost around the report of the end, or the server contradicts it.
#[test]
#[ignore = "requires the loopback command fixture"]
fn an_end_is_known_only_when_it_is_proven() -> Result<()> {
    let lost = RunEnd::Unknown(Doubt::NoReport);
    for (fault, expected) in [
        ("cut-finished", Some(lost.clone())),
        // An exit status without the report proves nothing, nor does libssh2's 0 for a lost one.
        ("no-finished", Some(lost)),
        ("false-status", Some(RunEnd::Unknown(Doubt::Conflicting))),
        // The whole report arrived: the end is known, whatever the connection does after.
        ("lost-status", None),
    ] {
        for exit in [0, 5] {
            let rig = rig()?;
            rig.set("fault", fault);
            let (_, end, _) = rig.run(json!({"command": format!("{COUNTED}; exit {exit}")}));
            match &expected {
                Some(expected) => {
                    assert_eq!(&end, expected, "{fault} {exit}");
                    assert_eq!(rig.last()["error"]["kind"], "outcome_unknown");
                    assert!(rig.journal().contains("\"unknown\""));
                }
                None => assert_eq!(code(&end), Some(exit), "{fault}"),
            }
            assert_eq!(rig.count(), 1, "{fault} {exit}: once");
        }
    }
    Ok(())
}

/// Reports split into single bytes are still recognized, and a helper that never says it is ready
/// never gets the command.
#[test]
#[ignore = "requires the loopback command fixture"]
fn the_command_is_sent_only_to_a_ready_helper() -> Result<()> {
    let rig = rig()?;
    rig.set("fault", "split");
    let (_, end, output) =
        rig.run(json!({"command": format!("{COUNTED}; echo '<x>' >&2; exit 4")}));
    assert_eq!((code(&end), output.text().1.as_str()), (Some(4), "<x>\n"));
    rig.set("fault", "never-ready");
    let (_, end, _) = rig.run(json!({"command": COUNTED}));
    assert_eq!(end, RunEnd::Refused(Kind::InsufficientTime));
    assert_eq!(rig.count(), 1);
    assert_eq!(rig.journal().matches("dispatching").count(), 1);
    let launched = fs::read_to_string(rig.fixture.root.join("launched"))?;
    assert_eq!(launched.lines().count(), 2);
    assert!(
        !launched.contains("count"),
        "the launcher never holds the command"
    );
    Ok(())
}

/// Too slow, stopped, and the server's own connection ending: a command that was sent is unknown
/// when this side gives up on it, and goes on when only the main connection ended.
#[test]
#[ignore = "requires the loopback command fixture"]
fn giving_up_on_a_running_command_is_unknown() -> Result<()> {
    let rig = rig()?;
    let slow = format!("{COUNTED}; sleep 3");
    let (_, end, _) = rig.run(json!({"command": slow, "timeout_secs": 1}));
    assert_eq!(end, RunEnd::Unknown(Doubt::TimedOut));
    assert_eq!(rig.count(), 1);

    for stop in [true, false] {
        let card = rig.checked(rig.card(json!({"command": slow})));
        let before = rig.count();
        let (executor, reads) = (Arc::clone(&rig.executor), Arc::clone(&rig.reads));
        let account = rig.fixture.profile.username.clone();
        let (call_id, counted) = (card.call_id.clone(), rig.fixture.root.join("count"));
        let ending = thread::spawn(move || {
            wait_for(&counted, before + 1);
            if stop {
                assert!(executor.stop_run(&call_id));
            } else {
                reads.disconnected("command-fixture", 1);
                executor.identity_changed("command-fixture", &account, None);
            }
        });
        let (_, end, _) = rig.approve(&card, None);
        ending.join().unwrap();
        if stop {
            assert_eq!(end, RunEnd::Unknown(Doubt::Stopped));
        } else {
            assert_eq!(code(&end), Some(0));
        }
        assert_eq!(rig.count(), before + 1);
    }
    Ok(())
}
fn wait_for(path: &Path, lines: usize) {
    let until = Instant::now() + Duration::from_secs(10);
    while fs::read_to_string(path).map_or(0, |text| text.lines().count()) < lines {
        assert!(Instant::now() < until, "the command did not start");
        thread::sleep(Duration::from_millis(20));
    }
}

/// The server's connection was replaced after the approval: the session made for the old one never
/// gets the command.
#[test]
#[ignore = "requires the loopback command fixture"]
fn a_replaced_connection_never_gets_the_command() -> Result<()> {
    let rig = rig()?;
    let card = rig.card(json!({"command": COUNTED}));
    // The reader learns of it before the copilot does.
    rig.reads.disconnected("command-fixture", 1);
    let (_, end, _) = rig.approve(&card, None);
    assert_eq!(end, RunEnd::Refused(Kind::NotConnected));
    assert_eq!(rig.count(), 0);
    Ok(())
}

/// Through sudo: no password, a wrong one, then the right one, on the same card, runs it once. The
/// password reaches only sudo, and what the command prints is never taken for sudo's words.
#[test]
#[ignore = "requires the loopback command fixture"]
fn an_administrators_command_is_sent_only_after_signing_in() -> Result<()> {
    let rig = rig()?;
    // It prints a refusal and tries to read a password: neither starts it again.
    let command = format!(
        "{COUNTED}; echo 'Sorry, try again.' >&2; echo 'sudo: a password is required' >&2; \
         IFS= read -r x; echo \"read:$x\"; exit 1"
    );
    let secret = rig.fixture.sudo_password.clone();
    let args = json!({"command": command, "administrator": true});
    let card = rig.card(args.clone());
    let mut asked = Vec::new();
    for password in [None, Some("wrong")] {
        let (handled, ..) = rig.approve(&card, password);
        let Handled::AskingRun(again) = handled else {
            panic!("{handled:?}");
        };
        asked.push(again.password);
        assert_eq!(rig.count(), 0);
        assert!(!rig.journal().contains("dispatching"));
    }
    assert_eq!(asked, [Asks::Needed, Asks::Rejected]);
    let (_, end, output) = rig.approve(&card, Some(&secret));
    assert_eq!((code(&end), rig.count()), (Some(1), 1));
    assert_eq!(output.text().0, "read:\n");

    // A password the command prints is redacted, and nothing else kept it.
    let reveals = json!({"command": "cat \"$HOME/../../sudo-secret\"", "administrator": true});
    let (_, end, output) = rig.approve(&rig.card(reveals), Some(&secret));
    assert_eq!(
        (code(&end), output.text().0.as_str()),
        (Some(0), "[redacted]")
    );
    let sent = Value::Array(rig.sent.0.lock().unwrap().clone()).to_string();
    let launched = fs::read_to_string(rig.fixture.root.join("launched"))?;
    for text in [rig.journal(), sent, launched] {
        assert!(!text.contains(&secret));
    }

    // sudo that needs no password never gets the one entered.
    rig.set("sudo-mode", "free");
    let asked = fs::read_to_string(rig.fixture.root.join("sudo-asked"))?;
    let args = json!({"command": "IFS= read -r x; echo \"read:$x\"", "administrator": true});
    let (_, end, output) = rig.approve(&rig.card(args.clone()), Some(&secret));
    assert_eq!((code(&end), output.text().0.as_str()), (Some(0), "read:\n"));
    assert_eq!(
        fs::read_to_string(rig.fixture.root.join("sudo-asked"))?,
        asked
    );

    let counted = json!({"command": COUNTED, "administrator": true});
    for (mode, password) in [("denied", Some(secret.as_str())), ("missing", None)] {
        rig.set("sudo-mode", mode);
        let (_, end, _) = rig.approve(&rig.card(counted.clone()), password);
        assert_eq!(end, RunEnd::Refused(Kind::SudoUnavailable), "{mode}");
        assert_eq!(rig.count(), 1, "{mode}");
    }

    // Lost after signing in and sending: unknown, and it ran once.
    rig.set("sudo-mode", "password");
    rig.set("fault", "lost-finished");
    let (_, end, _) = rig.approve(&rig.card(counted), Some(&secret));
    assert_eq!((end, rig.count()), (RunEnd::Unknown(Doubt::NoReport), 2));
    Ok(())
}
