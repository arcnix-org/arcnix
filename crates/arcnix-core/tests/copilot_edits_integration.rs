//! Approved file edits against the loopback-only tools/sftp_fixture.py server (Octos M2c): the
//! fixture's test accounts and temporary files only, no other host. Every test compares the file
//! on the server with what the journal and the model were told. The fixture stands in for the
//! program that saves (tools/copilot_edit_fixture.py), and its faults are for one save at a time.
//! Run with ARCNIX_TEST_SSH_ADDR=127.0.0.1:<port> and ARCNIX_TEST_FIXTURE=<its ready file>
//! cargo test -p arcnix-core --test copilot_edits_integration -- --ignored --test-threads=1.
use std::net::SocketAddr;
// This file must build on Windows too, where the fixture's tests are not run.
#[cfg(unix)]
use std::os::unix::fs::symlink;
#[cfg(windows)]
use std::os::windows::fs::symlink_file as symlink;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::{fs, thread};

use anyhow::{Context, Result, ensure};
use arcnix_core::automation::copilot::args::Args;
use arcnix_core::automation::copilot::edits::Found;
use arcnix_core::automation::copilot::executor::{
    Doubt, Fetch, Handled, Kind, Link, RunCard, RunEnd, ToolHost,
};
use arcnix_core::automation::copilot::servers::EDIT_TOOL;
use arcnix_core::config::model::{AuthMethod, ServerProfile};
use serde_json::{Value, json};

mod copilot_commands;
use copilot_commands::{Connected, connect};

const BEFORE: &str = "# app\nport = 80\nname = marker\n";
const AFTER: &str = "# app\nport = 8080\nname = marker\n";

struct Rig {
    connected: Connected,
    /// The fixture's temporary root: the server's `/`.
    root: PathBuf,
}

fn rig_as(username: &str) -> Result<Rig> {
    let addr: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")
        .context("Start the loopback fixture and set ARCNIX_TEST_SSH_ADDR")?
        .parse()?;
    ensure!(addr.ip().is_loopback(), "Only a loopback fixture");
    let ready = std::env::var("ARCNIX_TEST_FIXTURE").context("Set ARCNIX_TEST_FIXTURE")?;
    let ready: Value = serde_json::from_str(&fs::read_to_string(ready)?)?;
    let profile = ServerProfile {
        id: "loopback-fixture".into(),
        host: addr.ip().to_string(),
        port: addr.port(),
        username: username.into(),
        auth: AuthMethod::Password,
        ..Default::default()
    };
    Ok(Rig {
        connected: connect(&profile, "arcnix-test")?,
        root: ready["root"].as_str().context("the root")?.into(),
    })
}
fn rig() -> Result<Rig> {
    rig_as("arcnix")
}

impl Rig {
    /// A file with permissions of its own, whatever this process gives new ones.
    fn plant(&self, name: &str, content: impl AsRef<[u8]>) -> Result<()> {
        let path = self.root.join(name);
        fs::write(&path, content)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        }
        Ok(())
    }
    fn file(&self, name: &str) -> Vec<u8> {
        fs::read(self.root.join(name)).unwrap_or_default()
    }
    /// What a save would leave beside files.
    fn left_over(&self) -> Vec<PathBuf> {
        let entries = fs::read_dir(&self.root).unwrap().flatten();
        let paths = entries.map(|entry| entry.path());
        paths
            .filter(|path| path.to_string_lossy().contains("/.arcnix-"))
            .collect()
    }
    /// The version token the model gets with one line of the file.
    fn token(&self, path: &str) -> Result<String> {
        let identity = self.connected.executor.session_identity("S").unwrap();
        let args = Args::Read {
            path: path.into(),
            start: 1,
            end: 1,
        };
        let read = self.connected.reads.fetch(&Fetch {
            link: Link(0),
            args: &args,
            identity: &identity,
            cancel: &Default::default(),
            registration: &Default::default(),
            limit: 4 * 1024 * 1024,
        });
        let read = read.map_err(anyhow::Error::msg)?;
        Ok(read["version"].as_str().context("a token")?.to_owned())
    }
    fn ask(&self, path: &str, token: &str, edits: &[(&str, &str)]) -> Handled {
        let edits: Vec<Value> = edits
            .iter()
            .map(|(current, replacement)| json!({"current": current, "replacement": replacement}))
            .collect();
        let args = json!({"path": path, "version": token, "edits": edits});
        self.connected.ask(EDIT_TOOL, args)
    }
    fn card(&self, path: &str, edits: &[(&str, &str)]) -> Result<RunCard> {
        match self.ask(path, &self.token(path)?, edits) {
            Handled::AskingRun(card) => Ok(*card),
            other => anyhow::bail!("expected a card, got {other:?}"),
        }
    }
    /// A new file with [`BEFORE`], and the card that would make it [`AFTER`].
    fn planted(&self, name: &str) -> Result<RunCard> {
        self.plant(name, BEFORE)?;
        self.card(&format!("/{name}"), &[("port = 80", "port = 8080")])
    }
    fn save(&self, card: &RunCard) -> RunEnd {
        self.connected.approve(card, None).1
    }
    fn fault(&self, name: &str, fault: &str) -> Result<()> {
        self.plant(&format!("{name}.save-fault"), fault)
    }
    fn told(&self) -> String {
        let last = self.connected.last();
        let kind = last["error"]["kind"].as_str();
        kind.or(last["data"]["status"].as_str())
            .unwrap_or_default()
            .to_owned()
    }
    fn journaled(&self, state: &str) -> bool {
        let journal = self.connected.journal();
        journal.lines().last().is_some_and(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|line| line["state"] == state)
        })
    }
    /// While the server has the new content ready beside the file, does `meanwhile`.
    fn save_held(&self, name: &str, card: &RunCard, meanwhile: impl FnOnce()) -> RunEnd {
        self.fault(name, "hold").unwrap();
        let gate = self.root.join(format!("{name}.save-fault"));
        let started = gate.with_extension("held");
        thread::scope(|scope| {
            // Its files are not this thread's to share: only the approval runs beside it.
            let executor = std::sync::Arc::clone(&self.connected.executor);
            let approval = arcnix_core::automation::copilot::executor::Approval {
                call_id: card.call_id.clone(),
                digest: card.digest.clone(),
                password: None,
            };
            let saving =
                scope.spawn(
                    move || match executor.approve_run(approval, Instant::now()) {
                        arcnix_core::automation::copilot::executor::Approved::Run(ticket) => {
                            executor.run(&ticket, &|| {}).1
                        }
                        other => panic!("not approved: {other:?}"),
                    },
                );
            let until = Instant::now() + Duration::from_secs(10);
            while !started.exists() && Instant::now() < until {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(started.exists(), "the new file is ready");
            meanwhile();
            let _ = fs::remove_file(&gate);
            let end = saving.join().unwrap();
            let _ = fs::remove_file(&started);
            end
        })
    }
}

/// Saved to the byte, once: the rest of the file, its byte order mark, line ends and mode stay, no
/// temporary file is left, and neither the model nor the journal gets any of its text.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn an_approved_edit_changes_exactly_its_passages() -> Result<()> {
    let rig = rig()?;
    let card = rig.planted("edit-plain.conf")?;
    assert_eq!(rig.file("edit-plain.conf"), BEFORE.as_bytes(), "not yet");
    assert!(matches!(rig.save(&card), RunEnd::Applied { .. }));
    assert_eq!(rig.file("edit-plain.conf"), AFTER.as_bytes());
    assert_eq!(
        (rig.told().as_str(), rig.journaled("applied")),
        ("saved", true)
    );
    let journal = rig.connected.journal();
    let sent = rig.connected.last().to_string();
    for text in [journal, sent] {
        assert!(
            !text.contains("marker") && !text.contains("edit-plain"),
            "{text}"
        );
    }

    rig.plant("edit-dos.ini", "\u{feff}[a]\r\nx=1\r\ny=2\r\n")?;
    let edits = [("x=1\n", "x=2\nz=3\n"), ("y=2", "")];
    let card = rig.card("/edit-dos.ini", &edits)?;
    assert!(matches!(rig.save(&card), RunEnd::Applied { .. }));
    let now = rig.connected.reads.inspect(&card);
    let now = now.map_err(anyhow::Error::msg)?;
    let base = card.work.change().unwrap().base();
    assert_eq!(
        (now.mode, now.uid, now.gid),
        (base.mode, base.uid, base.gid)
    );
    let expected = "\u{feff}[a]\r\nx=2\r\nz=3\r\n\r\n";
    assert_eq!(rig.file("edit-dos.ini"), expected.as_bytes());
    assert_eq!(rig.left_over(), Vec::<PathBuf>::new());
    Ok(())
}

/// The model may edit a long file it saw one line of. The whole file is what is checked, compared
/// and saved. One that is longer than can be edited, or is not text, is refused.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_long_file_is_edited_whole_and_a_longer_one_is_not() -> Result<()> {
    let rig = rig()?;
    let mut text: String = (0..50_000)
        .map(|n| format!("line {n:06} of the file\n"))
        .collect();
    text.truncate(1024 * 1024 - 1);
    text.push('\n');
    rig.plant("edit-long.txt", &text)?;
    let card = rig.card("/edit-long.txt", &[("line 020000 of", "LINE 020000 of")])?;
    let shown: usize = card
        .work
        .change()
        .unwrap()
        .hunks()
        .iter()
        .map(Vec::len)
        .sum();
    assert_eq!(shown, 8, "the line, its change and three on each side");
    assert!(matches!(rig.save(&card), RunEnd::Applied { .. }));
    let expected = text.replace("line 020000 of", "LINE 020000 of");
    assert!(rig.file("edit-long.txt") == expected.as_bytes());

    rig.plant("edit-longer.txt", format!("{text}x"))?;
    rig.plant("edit-latin.txt", b"ol\xe9\n")?;
    let token = rig.token("/edit-longer.txt")?;
    for path in ["/edit-longer.txt", "/edit-latin.txt"] {
        rig.ask(path, &token, &[("line", "x")]);
        assert_eq!(rig.told(), "not_text", "{path}");
    }
    Ok(())
}

/// A path that goes through a link, or is never read, opens no card; one that became a link after
/// the card opened is not written through.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn an_edit_never_leaves_the_path_it_names() -> Result<()> {
    let rig = rig()?;
    let card = rig.planted("edit-target.conf")?;
    let token = rig.token("/edit-target.conf")?;
    let link = rig.root.join("edit-link.conf");
    let _ = fs::remove_file(&link);
    symlink(rig.root.join("edit-target.conf"), &link)?;
    fs::create_dir_all(rig.root.join(".ssh"))?;
    rig.plant(".ssh/config", BEFORE)?;
    for path in [
        "/edit-link.conf",
        "/.ssh/config",
        "/etc/shadow",
        "/edit-target.conf/../x",
    ] {
        rig.ask(path, &token, &[("port = 80", "port = 1")]);
        assert_eq!(rig.told(), "failed", "{path}");
    }
    // The file the approval is for is now a link to another one with the same text.
    rig.plant("edit-other.conf", BEFORE)?;
    let target = rig.root.join("edit-target.conf");
    fs::remove_file(&target)?;
    symlink(rig.root.join("edit-other.conf"), &target)?;
    assert_eq!(rig.save(&card), RunEnd::Refused(Kind::Conflict));
    assert_eq!(rig.file("edit-other.conf"), BEFORE.as_bytes());
    assert!(target.is_symlink() && rig.journaled("cancelled"));
    fs::remove_file(target)?;
    fs::remove_file(link)?;
    Ok(())
}

/// Someone else writes or removes the file after the card opened, or while the new content is ready
/// beside it: theirs stays, and nothing is left behind.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_file_changed_by_someone_else_is_not_overwritten() -> Result<()> {
    let rig = rig()?;
    let theirs = b"port = 443\n";
    for (index, change) in ["written", "removed"].into_iter().enumerate() {
        let name = format!("edit-conflict-{index}.conf");
        let path = rig.root.join(&name);
        let act = || match change {
            "written" => fs::write(&path, theirs).unwrap(),
            _ => fs::remove_file(&path).unwrap(),
        };
        let kept = || match change {
            "written" => fs::read(&path).unwrap() == theirs,
            _ => !path.exists(),
        };
        let card = rig.planted(&name)?;
        act();
        assert_eq!(rig.save(&card), RunEnd::Refused(Kind::Conflict), "{change}");
        assert!(kept() && rig.journaled("cancelled"));

        let card = rig.planted(&name)?;
        let end = rig.save_held(&name, &card, act);
        assert_eq!(end, RunEnd::Unchanged(Kind::Conflict), "{change}");
        assert!(kept() && rig.journaled("unchanged"));
        assert_eq!(rig.told(), "conflict");
        assert_eq!(rig.left_over(), Vec::<PathBuf>::new());
    }
    Ok(())
}

/// What the program on the server refuses is told as what it is: the file is as it was, that is
/// known, and nothing is tried another way. An account that cannot run the program gets no card,
/// and its file is not replaced without the checks only that program can make.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_refused_save_changes_nothing_and_says_why() -> Result<()> {
    let rig = rig()?;
    for (code, kind, told) in [
        (11, Kind::HardLinked, "hard_linked"),
        (12, Kind::Attributes, "special_attributes"),
        (13, Kind::NotSaved, "not_saved"),
        (14, Kind::AccessNotKept, "permissions_not_kept"),
        (15, Kind::FileSystem, "unsupported_file_system"),
    ] {
        let name = format!("edit-refused-{code}.conf");
        let card = rig.planted(&name)?;
        rig.fault(&name, &format!("code-{code}"))?;
        assert_eq!(rig.save(&card), RunEnd::Unchanged(kind));
        assert_eq!(rig.file(&name), BEFORE.as_bytes(), "{told}");
        assert_eq!(
            (rig.told().as_str(), rig.journaled("unchanged")),
            (told, true)
        );
    }
    let token = rig.token("/edit-refused-13.conf")?;
    for account in ["arcnix-sftp-only", "arcnix-forced-sftp"] {
        let rig = rig_as(account)?;
        let started = Instant::now();
        rig.ask("/edit-refused-13.conf", &token, &[("80", "8080")]);
        assert_eq!(rig.told(), "shell_unavailable", "{account}");
        assert!(started.elapsed() < Duration::from_secs(10), "{account}");
        assert_eq!(rig.file("edit-refused-13.conf"), BEFORE.as_bytes());
    }
    assert_eq!(rig.left_over(), Vec::<PathBuf>::new());
    Ok(())
}

/// The program says it saved, and the file has another mode, owner or group than before: that is
/// never told as saved. The person is told what is known, and nothing is tried again or repaired.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_save_that_does_not_keep_the_permissions_is_not_a_success() -> Result<()> {
    let rig = rig()?;
    for fault in ["mode-changed", "owner-changed", "group-changed"] {
        let name = format!("edit-{fault}.conf");
        rig.plant(&name, BEFORE)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(rig.root.join(&name), fs::Permissions::from_mode(0o600))?;
        }
        let card = rig.card(&format!("/{name}"), &[("port = 80", "port = 8080")])?;
        rig.fault(&name, fault)?;
        let end = rig.save(&card);
        assert_eq!(end, RunEnd::Unknown(Doubt::AccessDiffers), "{fault}");
        assert_eq!(rig.file(&name), AFTER.as_bytes(), "{fault}");
        assert_eq!(rig.told(), "saved_with_other_permissions", "{fault}");
        assert!(rig.journaled("unknown"), "{fault}");
        let now = rig.connected.reads.inspect(&card);
        let now = now.map_err(anyhow::Error::msg)?;
        assert_eq!(card.work.change().unwrap().found(&now), Found::Content);
        // The new state can be read and edited like any other.
        let card = rig.card(&format!("/{name}"), &[("port = 8080", "port = 80")])?;
        assert!(matches!(rig.save(&card), RunEnd::Applied { .. }), "{fault}");
    }
    assert_eq!(rig.left_over(), Vec::<PathBuf>::new());
    Ok(())
}

/// Stopped or cut off once the change was sent: the program sees that nobody waits and leaves the
/// file alone, but this side cannot know that, and does not claim it.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_save_nobody_waits_for_is_unknown_here_and_not_made_there() -> Result<()> {
    let rig = rig()?;
    let name = "edit-stopped.conf";
    let card = rig.planted(name)?;
    let end = rig.save_held(name, &card, || {
        assert!(rig.connected.executor.stop_run(&card.call_id));
        // Its connection is closed before the server goes on.
        thread::sleep(Duration::from_secs(1));
    });
    assert_eq!(end, RunEnd::Unknown(Doubt::Stopped));
    assert_eq!(
        (rig.told().as_str(), rig.journaled("unknown")),
        ("outcome_unknown", true)
    );
    thread::sleep(Duration::from_millis(500));
    assert_eq!(rig.file(name), BEFORE.as_bytes());
    assert_eq!(rig.left_over(), Vec::<PathBuf>::new());
    Ok(())
}

/// Once the change was sent, only the program's word and the file together settle it. Without both
/// the outcome is unknown, whether or not the file has the change, and the same edit warns. Looking
/// at the file says what it is now, and settles nothing.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn an_unconfirmed_replacement_is_unknown_whatever_the_file_is() -> Result<()> {
    let rig = rig()?;
    for (fault, why, content, found) in [
        ("lost-before", Doubt::NoReport, BEFORE, Found::Base),
        ("lost-after", Doubt::NoReport, AFTER, Found::Result),
        ("doubtful", Doubt::NoReport, AFTER, Found::Result),
        ("overwritten", Doubt::Conflicting, "third\n", Found::Other),
    ] {
        let name = format!("edit-{fault}.conf");
        let card = rig.planted(&name)?;
        rig.fault(&name, fault)?;
        assert_eq!(rig.save(&card), RunEnd::Unknown(why), "{fault}");
        assert_eq!(rig.file(&name), content.as_bytes(), "{fault}");
        assert_eq!(rig.told(), "outcome_unknown", "{fault}");
        let now = rig
            .connected
            .reads
            .inspect(&card)
            .map_err(anyhow::Error::msg);
        let change = card.work.change().unwrap();
        assert_eq!(change.found(&now?), found, "{fault}");
        assert!(rig.journaled("unknown"), "{fault}: looking settles nothing");
        if found == Found::Base {
            let again = rig.card(&format!("/{name}"), &[("port = 80", "port = 8080")])?;
            assert_eq!(again.unresolved.len(), 1, "the same edit warns");
            let again = rig.connected.checked(again);
            assert!(matches!(rig.save(&again), RunEnd::Applied { .. }));
            assert_eq!(rig.file(&name), AFTER.as_bytes());
        }
    }
    assert_eq!(rig.left_over(), Vec::<PathBuf>::new());
    // Another server or account under the same name is not looked at.
    let mut other = rig.planted("edit-inspect.conf")?;
    other.account = "root".into();
    assert_eq!(rig.connected.reads.inspect(&other), Err(Kind::NotConnected));
    other.account = "arcnix".into();
    other.authenticated = None;
    assert_eq!(rig.connected.reads.inspect(&other), Err(Kind::NotConnected));
    Ok(())
}
