//! Approved file edits against the loopback-only tools/sftp_fixture.py server (Octos M2c): the
//! fixture's test accounts and temporary files only, no other host. Every test compares the file
//! on the server with what the journal and the model were told. The fixture's faults are for one
//! save at a time.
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
    fn plant(&self, name: &str, content: impl AsRef<[u8]>) -> Result<()> {
        Ok(fs::write(self.root.join(name), content)?)
    }
    fn file(&self, name: &str) -> Vec<u8> {
        fs::read(self.root.join(name)).unwrap_or_default()
    }
    /// What the save leaves beside files: nothing, unless the connection was lost.
    fn left_over(&self) -> Vec<PathBuf> {
        let entries = fs::read_dir(&self.root).unwrap().flatten();
        let paths = entries.map(|entry| entry.path());
        paths
            .filter(|path| path.extension().is_some_and(|e| e == "part"))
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
        self.plant(&format!("{name}.replace-fault"), fault)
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
    /// While the fixture holds the upload of the new content, does `meanwhile`.
    fn save_held(&self, card: &RunCard, meanwhile: impl FnOnce()) -> RunEnd {
        let gate = self.root.parent().unwrap().join("pause-office-upload");
        let started = gate.with_extension("started");
        let _ = fs::remove_file(&started);
        fs::write(&gate, "").unwrap();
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
            assert!(started.exists(), "the upload began");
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

/// Someone else writes or removes the file after the card opened, or while the new content is
/// uploaded beside it: theirs stays, and nothing is left behind.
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
        let end = rig.save_held(&card, act);
        assert_eq!(end, RunEnd::Unchanged(Kind::Conflict), "{change}");
        assert!(kept() && rig.journaled("unchanged"));
        assert_eq!(rig.told(), "conflict");
        assert_eq!(rig.left_over(), Vec::<PathBuf>::new());
    }
    Ok(())
}

/// The server refuses to replace the file: it is as it was, and that is known.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_refused_replacement_is_not_saved() -> Result<()> {
    let rig = rig()?;
    let card = rig.planted("fixture-replace-denied-edit.conf")?;
    assert_eq!(rig.save(&card), RunEnd::Unchanged(Kind::NotSaved));
    assert_eq!(
        rig.file("fixture-replace-denied-edit.conf"),
        BEFORE.as_bytes()
    );
    assert!(rig.journaled("unchanged"));
    // An account that runs no commands: this server's SFTP does not replace files.
    for account in ["arcnix-sftp-only", "arcnix-forced-sftp"] {
        let rig = rig_as(account)?;
        let card = rig.planted("edit-sftp-only.conf")?;
        let started = Instant::now();
        assert_eq!(
            rig.save(&card),
            RunEnd::Unchanged(Kind::NotSaved),
            "{account}"
        );
        assert!(started.elapsed() < Duration::from_secs(10), "{account}");
        assert_eq!(rig.file("edit-sftp-only.conf"), BEFORE.as_bytes());
        assert_eq!(rig.left_over(), Vec::<PathBuf>::new(), "{account}");
    }
    Ok(())
}

/// The file's mode, owner and group are part of what is kept. A server that would not keep them
/// changes nothing, and one that did not is never told as saved: the person is told what is known,
/// and nothing is tried again or repaired.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_save_that_does_not_keep_the_permissions_is_not_a_success() -> Result<()> {
    let rig = rig()?;
    // Before the replacement. The server says it set the mode of the new file, and did not.
    fs::create_dir_all(rig.root.join("fixture-mode-ignored-edits"))?;
    let name = "fixture-mode-ignored-edits/app.conf";
    let card = rig.planted(name)?;
    assert_ne!(card.work.change().unwrap().base().mode, 0o600);
    assert_eq!(rig.save(&card), RunEnd::Unchanged(Kind::AccessNotKept));
    assert_eq!(rig.file(name), BEFORE.as_bytes());
    assert_eq!(
        (rig.told().as_str(), rig.journaled("unchanged")),
        ("permissions_not_kept", true)
    );
    assert_eq!(
        fs::read_dir(rig.root.join("fixture-mode-ignored-edits"))?.count(),
        1
    );
    // After it. The content is the approved one each time.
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

/// Stopped or cut off while the new content is uploaded: the file was not touched, for certain.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_save_that_stops_before_the_replacement_changes_nothing() -> Result<()> {
    let rig = rig()?;
    let card = rig.planted("edit-stopped.conf")?;
    let end = rig.save_held(&card, || {
        assert!(rig.connected.executor.stop_run(&card.call_id));
    });
    assert_eq!(end, RunEnd::Unchanged(Kind::Cancelled));
    assert_eq!(rig.file("edit-stopped.conf"), BEFORE.as_bytes());
    assert_eq!(
        (rig.told().as_str(), rig.journaled("unchanged")),
        ("cancelled", true)
    );
    assert_eq!(rig.left_over(), Vec::<PathBuf>::new());

    let card = rig.planted("edit-dropped.conf")?;
    let drop = rig.root.parent().unwrap().join("pause-office-upload.drop");
    let end = rig.save_held(&card, || fs::write(&drop, "").unwrap());
    fs::remove_file(&drop)?;
    assert_eq!(end, RunEnd::Unchanged(Kind::NotConnected));
    assert_eq!(rig.file("edit-dropped.conf"), BEFORE.as_bytes());
    // With the connection gone, the partial copy cannot be removed. It is nobody's file.
    for part in rig.left_over() {
        fs::remove_file(part)?;
    }
    Ok(())
}

/// From the request that replaces the file on, only the server's word and the file together settle
/// it. Without both the outcome is unknown, whether or not the file has the change, and the same
/// edit warns. Looking at the file says what it is now, and settles nothing.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn an_unconfirmed_replacement_is_unknown_whatever_the_file_is() -> Result<()> {
    let rig = rig()?;
    for (fault, why, content, found) in [
        ("lost-before", Doubt::NoReport, BEFORE, Found::Base),
        ("lost-after", Doubt::NoReport, AFTER, Found::Result),
        ("refused-after", Doubt::NoReport, AFTER, Found::Result),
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
    for part in rig.left_over() {
        fs::remove_file(part)?;
    }
    // Another server or account under the same name is not looked at.
    let mut other = rig.planted("edit-inspect.conf")?;
    other.account = "root".into();
    assert_eq!(rig.connected.reads.inspect(&other), Err(Kind::NotConnected));
    other.account = "arcnix".into();
    other.authenticated = None;
    assert_eq!(rig.connected.reads.inspect(&other), Err(Kind::NotConnected));
    Ok(())
}
