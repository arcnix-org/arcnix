//! Approved copilot commands (Octos M2b) through real SSH sessions to the loopback-only
//! tools/command_fixture.py, which runs them in a real shell inside a temporary home. Each command
//! adds a line to a file there, so what really ran is counted, and compared with what the journal
//! and the model were told. No other host is used.
//!
//! Run with ARCNIX_TEST_COMMAND_FIXTURE=<its ready file>
//! cargo test -p arcnix-core --test copilot_commands_integration -- --ignored --test-threads=1
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

use anyhow::{Context as _, Result};
use arcnix_core::automation::copilot::canonical::args_digest;
use arcnix_core::automation::copilot::executor::{
    Admitted, Approval, Approved, Asks, Commands, Context, Executor, Handled, Kind, Output,
    Password, Registration, ResultSink, RunCard, RunEnd, SessionState, ToolClass,
};
use arcnix_core::automation::copilot::journal::Journal;
use arcnix_core::automation::copilot::server_reads::{Connect, ServerReads, SshOpener};
use arcnix_core::config::model::{AuthMethod, ServerProfile};
use arcnix_core::connection::remote::PendingConnection;
use serde_json::{Value, json};

const COUNTED: &str = "echo ran >> \"$HOME/count\"";

struct Fixture {
    profile: ServerProfile,
    password: String,
    sudo_password: String,
    root: PathBuf,
}

fn fixture() -> Result<Fixture> {
    let ready = std::env::var("ARCNIX_TEST_COMMAND_FIXTURE")
        .context("Start tools/command_fixture.py and set ARCNIX_TEST_COMMAND_FIXTURE")?;
    let ready: Value = serde_json::from_slice(&fs::read(ready)?)?;
    let text = |key: &str| ready[key].as_str().map(str::to_owned).context("ready file");
    let addr: std::net::SocketAddr = text("address")?.parse()?;
    anyhow::ensure!(addr.ip().is_loopback(), "The fixture must be on loopback");
    let root = PathBuf::from(text("root")?);
    for entry in fs::read_dir(&root)? {
        fs::remove_file(entry?.path())?;
    }
    Ok(Fixture {
        profile: ServerProfile {
            id: "command-fixture".into(),
            host: addr.ip().to_string(),
            port: addr.port(),
            username: text("username")?,
            auth: AuthMethod::Password,
            ..Default::default()
        },
        password: text("password")?,
        sudo_password: text("sudo_password")?,
        root,
    })
}

#[derive(Default)]
struct Sent(Mutex<Vec<Value>>);
impl ResultSink for Sent {
    fn write_result(&self, _: u64, params: Value) -> Result<(), String> {
        self.0.lock().unwrap().push(params);
        Ok(())
    }
}

struct Rig {
    fixture: Fixture,
    reads: Arc<ServerReads>,
    executor: Arc<Executor<ServerReads, Sent>>,
    sent: Arc<Sent>,
    data: tempfile::TempDir,
    calls: std::cell::Cell<u32>,
}

fn rig() -> Result<Rig> {
    let fixture = fixture()?;
    let fingerprint = PendingConnection::open(&fixture.profile)?
        .fingerprint()
        .to_owned();
    let opener = SshOpener::new(&fixture.profile, &fingerprint, &fixture.password, 1);
    let identity = opener.identity();
    let reads = Arc::new(ServerReads::default());
    reads.connected(opener);
    let session = SessionState {
        identity,
        registration: Some(Registration {
            generation: 1,
            version: 1,
        }),
        tools: BTreeMap::from([("arcnix.server.run".to_owned(), ToolClass::Command)]),
    };
    let context = Context {
        generation: 1,
        retired: false,
        revision: 1,
        recipient: "stub".into(),
        sessions: HashMap::from([("S".to_owned(), session)]),
    };
    let sent = Arc::new(Sent::default());
    let executor = Arc::new(Executor::new(
        context,
        Arc::clone(&reads),
        Arc::clone(&sent),
    ));
    let data = tempfile::tempdir()?;
    executor.enable_commands(Commands {
        journal: Arc::new(Mutex::new(Journal::open(data.path(), 1)?)),
        authority: Box::new(|_| Ok(())),
    });
    Ok(Rig {
        fixture,
        reads,
        executor,
        sent,
        data,
        calls: std::cell::Cell::new(0),
    })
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
    fn card(&self, args: Value) -> RunCard {
        let n = self.calls.get() + 1;
        self.calls.set(n);
        let mut args = args;
        args["reason"] = json!("A test.");
        let frame = json!({
            "call_id": format!("call-{n}"), "session_id": "S", "turn_id": "T",
            "tool_call_id": format!("tc-{n}"), "name": "arcnix.server.run",
            "args_digest": args_digest(&args), "args": args,
            "tools_version": 1, "confirm_required": true, "timeout_ms": 180_000,
        });
        let now = Instant::now();
        match self.executor.admit(1, &frame, now, now) {
            Admitted::Done(Handled::AskingRun(card)) => *card,
            other => panic!("expected a card, got {other:?}"),
        }
    }
    fn approve(&self, card: &RunCard, password: Option<&str>) -> (Handled, RunEnd, Output) {
        let approval = Approval {
            call_id: card.call_id.clone(),
            digest: card.digest.clone(),
            checked_earlier: true,
            password: password.map(|text| Password::new(text.into())),
        };
        match self.executor.approve_run(approval, Instant::now()) {
            Approved::Run(ticket) => self.executor.run(&ticket),
            Approved::Done(handled) => panic!("not approved: {handled:?}"),
        }
    }
    fn run(&self, args: Value) -> (Handled, RunEnd, Output) {
        self.approve(&self.card(args), None)
    }
    fn journal(&self) -> String {
        fs::read_to_string(self.data.path().join("commands.jsonl")).unwrap()
    }
    fn last(&self) -> Value {
        self.sent.0.lock().unwrap().last().cloned().unwrap()
    }
}
fn code(end: &RunEnd) -> Option<i32> {
    match end {
        RunEnd::Finished(finish) => Some(finish.exit_code),
        _ => None,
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
            let (_, end, output) = rig.run(args);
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
        if sent || end == RunEnd::Unknown {
            assert_eq!(
                (&end, &kind),
                (&RunEnd::Unknown, &json!("outcome_unknown")),
                "{fault}"
            );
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
    assert_eq!(end, RunEnd::Unknown);
    assert_eq!(rig.count(), 1);

    for stop in [true, false] {
        let card = rig.card(json!({"command": slow}));
        let before = rig.count();
        let (executor, reads) = (Arc::clone(&rig.executor), Arc::clone(&rig.reads));
        let (call_id, counted) = (card.call_id.clone(), rig.fixture.root.join("count"));
        let ending = thread::spawn(move || {
            wait_for(&counted, before + 1);
            if stop {
                assert!(executor.stop_run(&call_id));
            } else {
                reads.disconnected("command-fixture", 1);
                executor.identity_changed("command-fixture", "arcnix", None);
            }
        });
        let (_, end, _) = rig.approve(&card, None);
        ending.join().unwrap();
        assert_eq!(code(&end), (!stop).then_some(0));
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
    let reveals = json!({"command": "cat \"$HOME/../sudo-secret\"", "administrator": true});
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
    assert_eq!((end, rig.count()), (RunEnd::Unknown, 2));
    Ok(())
}
