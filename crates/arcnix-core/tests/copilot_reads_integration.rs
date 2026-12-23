//! The copilot's server reader against the loopback-only tools/sftp_fixture.py server (owner
//! decision D5): the fixture's test account and temporary files only, no other host.
//! Run with ARCNIX_TEST_SSH_ADDR=127.0.0.1:<port> and ARCNIX_TEST_FIXTURE=<its ready file>
//! cargo test -p arcnix-core --test copilot_reads_integration -- --ignored. Tests plant synthetic
//! files in the fixture's temporary root, under names of their own.
use std::net::SocketAddr;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use arcnix_core::automation::copilot::args::{self, Args};
use arcnix_core::automation::copilot::executor::{Fetch, Identity, Link, ToolHost};
use arcnix_core::automation::copilot::server_reads::{
    Connect, NO_FILES, NO_SHELL, ServerReads, SshOpener,
};
use arcnix_core::config::model::{AuthMethod, ServerProfile};
use arcnix_core::connection::remote::PendingConnection;
use serde_json::Value;

const SECRET: &str = "arcnix-test";
const LIMIT: usize = 4 * 1024 * 1024;

fn profile() -> Result<ServerProfile> {
    profile_for("arcnix")
}

fn profile_for(username: &str) -> Result<ServerProfile> {
    let addr: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")
        .context("Start loopback fixture and set ARCNIX_TEST_SSH_ADDR")?
        .parse()?;
    anyhow::ensure!(
        addr.ip().is_loopback(),
        "Integration fixture must use a loopback address"
    );
    Ok(ServerProfile {
        id: "loopback-fixture".into(),
        host: addr.ip().to_string(),
        port: addr.port(),
        username: username.into(),
        auth: AuthMethod::Password,
        ..Default::default()
    })
}

/// An opener as the desktop would make one after its own connection authenticated.
fn opener(generation: u64) -> Result<(SshOpener, Identity)> {
    let profile = profile()?;
    let fingerprint = PendingConnection::open(&profile)?.fingerprint().to_owned();
    let opener = SshOpener::new(&profile, &fingerprint, SECRET, generation);
    let identity = opener.identity();
    Ok((opener, identity))
}

fn fetch(
    reads: &ServerReads,
    link: u64,
    identity: &Identity,
    args: &Args,
) -> Result<Value, String> {
    let cancel = AtomicBool::new(false);
    reads.fetch(&Fetch {
        link: Link(link),
        args,
        identity,
        cancel: &cancel,
        registration: &OnceLock::new(),
        limit: LIMIT,
    })
}

/// An opener for one of the fixture's other accounts, and its identity.
fn account_opener(username: &str) -> Result<(SshOpener, Identity)> {
    let profile = profile_for(username)?;
    let fingerprint = PendingConnection::open(&profile)?.fingerprint().to_owned();
    let opener = SshOpener::new(&profile, &fingerprint, SECRET, 1);
    let identity = opener.identity();
    Ok((opener, identity))
}

/// The fixture's Git-only account authenticates, then refuses every command and SFTP, as GitHub
/// does. Command tools are refused as `NO_SHELL` and file tools as `NO_FILES`, again without
/// asking, and the fixture's ordinary account still reads.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_git_only_account_is_said_to_run_no_commands() -> Result<()> {
    let reads = ServerReads::default();
    let (git, identity) = account_opener("arcnix-git")?;
    reads.connected(git);
    let list = Args::List { path: "/".into() };
    for link in [1, 2, 1] {
        assert_eq!(
            fetch(&reads, link, &identity, &Args::Disks),
            Err(NO_SHELL.into())
        );
        assert_eq!(fetch(&reads, link, &identity, &list), Err(NO_FILES.into()));
    }

    let (ordinary, identity) = opener(1)?;
    reads.connected(ordinary);
    fetch(&reads, 3, &identity, &Args::Disks).map_err(anyhow::Error::msg)?;
    Ok(())
}

/// SFTP-only accounts, one refusing commands and one running the SFTP server for every command
/// (`ForceCommand internal-sftp`): a command tool tried first is refused as `NO_SHELL`, at once,
/// and the same registration then lists and reads a file (review: R-2 UI review 2).
#[test]
#[ignore = "requires loopback SSH fixture"]
fn an_sftp_only_account_still_lists_and_reads_files() -> Result<()> {
    for account in ["arcnix-sftp-only", "arcnix-forced-sftp"] {
        let reads = ServerReads::default();
        let (opener, identity) = account_opener(account)?;
        let registration = reads.connected(opener);
        let started = Instant::now();
        assert_eq!(
            fetch(&reads, 1, &identity, &Args::Disks),
            Err(NO_SHELL.into()),
            "{account}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{account}: asked without waiting for the command timeout"
        );
        let list = fetch(&reads, 1, &identity, &Args::List { path: "/".into() })
            .map_err(|error| anyhow::anyhow!("{account}: list: {error}"))?;
        assert!(
            list.to_string().contains("welcome.txt"),
            "{account}: {list}"
        );
        let file = Args::Read {
            path: "/welcome.txt".into(),
            start: 1,
            end: 10,
        };
        let read = fetch(&reads, 2, &identity, &file)
            .map_err(|error| anyhow::anyhow!("{account}: read: {error}"))?;
        args::fit(&file, read.clone())
            .map_err(|error| anyhow::anyhow!("{account}: {error:?}: {read}"))?;
        assert_eq!(
            fetch(&reads, 1, &identity, &Args::Services),
            Err(NO_SHELL.into()),
            "{account}"
        );
        assert_eq!(
            reads.known_secrets(&identity, Some(registration)),
            Some(vec![SECRET.to_owned()])
        );
    }
    Ok(())
}

/// The services come with the server's accounts, which tell what to hide in their names.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_services_read_knows_the_servers_accounts() -> Result<()> {
    let reads = ServerReads::default();
    let (opener, identity) = opener(1)?;
    reads.connected(opener);
    let list = fetch(&reads, 1, &identity, &Args::Services).map_err(anyhow::Error::msg)?;
    // People's accounts, and the one Arcnix signed in with.
    assert_eq!(
        list["accounts"],
        serde_json::json!(["arcnix", "alice", "arcnix"])
    );
    Ok(())
}

/// Every server tool reads the fixture through one session per link, and its result is what the
/// executor accepts. The tools that read the desktop are refused without reading.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn server_tools_read_the_server_through_their_link() -> Result<()> {
    let reads = ServerReads::default();
    let (opener, identity) = opener(1)?;
    let registration = reads.connected(opener);
    let tools = [
        Args::Processes,
        Args::Services,
        Args::ServiceStatus {
            unit: "nginx.service".into(),
        },
        Args::Disks,
        Args::List { path: "/".into() },
        Args::Logs {
            unit: None,
            lines: 10,
            errors_only: false,
        },
        Args::Read {
            path: "/welcome.txt".into(),
            start: 1,
            end: 10,
        },
    ];
    for tool in &tools {
        let result = fetch(&reads, 1, &identity, tool)
            .map_err(|error| anyhow::anyhow!("{}: {error}", tool.tool()))?;
        args::fit(tool, result.clone())
            .map_err(|error| anyhow::anyhow!("{}: {error:?}: {result}", tool.tool()))?;
        let text = result.to_string();
        assert!(!text.contains(SECRET), "{}: {text}", tool.tool());
    }
    let status = fetch(&reads, 1, &identity, &tools[2]).unwrap();
    assert_eq!(status["unit"], "nginx.service");
    assert_eq!(status["main_pid"], 123);

    let logs = fetch(&reads, 1, &identity, &tools[5]).unwrap();
    assert_eq!(logs["lines"].as_array().map(Vec::len), Some(2));
    let one = Args::Logs {
        unit: Some("ssh.service".into()),
        lines: 10,
        errors_only: false,
    };
    let one = fetch(&reads, 1, &identity, &one).unwrap();
    assert_eq!(one["lines"].as_array().map(Vec::len), Some(1));
    assert!(one["lines"][0].as_str().unwrap().contains("ssh.service"));
    let errors = Args::Logs {
        unit: None,
        lines: 10,
        errors_only: true,
    };
    let errors = fetch(&reads, 1, &identity, &errors).unwrap();
    assert_ne!(errors["lines"], logs["lines"], "asked with the severity");
    for lines in [300, 301, 500] {
        let most = Args::Logs {
            unit: None,
            lines,
            errors_only: false,
        };
        let most = fetch(&reads, 1, &identity, &most)
            .map_err(|error| anyhow::anyhow!("{lines} lines: {error}"))?;
        assert_eq!(most["lines"], logs["lines"], "{lines} lines");
    }

    let file = fetch(&reads, 1, &identity, &tools[6]).unwrap();
    assert!(!file["lines"].as_array().unwrap().is_empty());
    let again = fetch(&reads, 1, &identity, &tools[6]).unwrap();
    assert_eq!(file["version"], again["version"], "one state, one token");
    let missing = Args::Read {
        path: "/no-such-file.txt".into(),
        start: 1,
        end: 2,
    };
    assert!(fetch(&reads, 1, &identity, &missing).is_err());
    assert_eq!(reads.open_links(), 1, "one session served every read");

    for refused in [
        Args::Context,
        Args::Terminal {
            tab: "t".into(),
            lines: 10,
        },
    ] {
        assert!(fetch(&reads, 1, &identity, &refused).is_err());
    }
    assert_eq!(
        reads.known_secrets(&identity, Some(registration)),
        Some(vec![SECRET.to_owned()])
    );
    Ok(())
}

/// Closing a link shuts its session down at once: the next read on it opens a new session, and a
/// read of another generation or account never reaches the server.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_closed_link_or_another_identity_reads_nothing_through_it() -> Result<()> {
    let reads = ServerReads::default();
    let (opener, identity) = opener(2)?;
    reads.connected(opener);
    fetch(&reads, 1, &identity, &Args::Processes).unwrap();
    let closing = Instant::now();
    reads.close(Link(1), &identity);
    assert!(
        closing.elapsed() < Duration::from_millis(500),
        "closing does not wait"
    );
    assert_eq!(reads.open_links(), 0);

    let old = Identity {
        ssh_generation: Some(1),
        ..identity.clone()
    };
    let other = Identity {
        account: "root".into(),
        ..identity.clone()
    };
    assert!(fetch(&reads, 2, &old, &Args::Processes).is_err());
    assert!(fetch(&reads, 2, &other, &Args::Processes).is_err());
    assert_eq!(reads.open_links(), 0, "nothing opened for them");

    fetch(&reads, 3, &identity, &Args::Processes).unwrap();
    reads.disconnected("loopback-fixture", 2);
    assert!(fetch(&reads, 4, &identity, &Args::Processes).is_err());
    Ok(())
}

/// The interrupter ends a session's work from another thread: a session interrupted mid-life fails
/// its next read at once instead of waiting for its timeout.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn an_interrupted_session_fails_at_once() -> Result<()> {
    let (opener, _) = opener(3)?;
    let (session, interrupt) = opener.open()?;
    interrupt();
    let started = Instant::now();
    assert!(session.exec("uname -s").is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
    Ok(())
}

/// The fixture's temporary root, from its ready file.
#[cfg(unix)]
fn fixture_root() -> Result<std::path::PathBuf> {
    let ready = std::env::var("ARCNIX_TEST_FIXTURE").context("Set ARCNIX_TEST_FIXTURE")?;
    let ready: Value = serde_json::from_slice(&std::fs::read(ready)?)?;
    let root = ready["root"]
        .as_str()
        .context("ready file names its root")?;
    Ok(root.into())
}

/// Review 2, P1: paths on the never-sent list are refused before anything is read, whether asked
/// for directly or reached through a link, and so is any file read through a link. An ordinary
/// file still reads. Nothing the excluded files hold reaches a result.
#[cfg(unix)]
#[test]
#[ignore = "requires loopback SSH fixture"]
fn excluded_paths_and_links_are_never_read() -> Result<()> {
    use std::os::unix::fs::symlink;
    let root = fixture_root()?;
    let marker = "SYNTHETIC-EXCLUDED-MARKER";
    std::fs::create_dir_all(root.join(".ssh"))?;
    std::fs::write(root.join(".ssh/copilot-marker.txt"), format!("{marker}\n"))?;
    std::fs::create_dir_all(root.join("copilot-keys"))?;
    std::fs::write(root.join("copilot-keys/id_ed25519"), format!("{marker}\n"))?;
    for (link, target) in [
        ("copilot-to-ssh.txt", ".ssh/copilot-marker.txt"),
        ("copilot-to-welcome.txt", "welcome.txt"),
    ] {
        let _ = std::fs::remove_file(root.join(link));
        symlink(root.join(target), root.join(link))?;
    }

    let reads = ServerReads::default();
    let (opener, identity) = opener(1)?;
    reads.connected(opener);
    let read = |path: &str| Args::Read {
        path: path.into(),
        start: 1,
        end: 10,
    };
    let positive = fetch(&reads, 1, &identity, &read("/welcome.txt"));
    assert!(positive.is_ok(), "an ordinary file reads: {positive:?}");
    for path in [
        "/.ssh/copilot-marker.txt",
        "/copilot-to-ssh.txt",
        "/copilot-to-welcome.txt",
        "/copilot-keys/id_ed25519",
        "/copilot-no-such-folder/missing.txt",
    ] {
        let result = fetch(&reads, 1, &identity, &read(path));
        assert!(result.is_err(), "{path}: {result:?}");
        assert!(!format!("{result:?}").contains(marker), "{path}");
    }
    let list = |path: &str| fetch(&reads, 1, &identity, &Args::List { path: path.into() });
    assert!(list("/.ssh").is_err(), "an excluded folder is not listed");
    let keys = list("/copilot-keys").unwrap();
    assert!(!keys.to_string().contains(marker), "names only");
    Ok(())
}

/// Review 4: Ask Copilot on a file follows the copilot's own read policy. The path asked for and
/// the path it resolves to are both checked against the never-sent list, so a folder link into
/// `.ssh` sends nothing, and any other path through a link is not sent either; an ordinary file
/// still is, and its path checks alone (the editor's case) agree.
#[cfg(unix)]
#[test]
#[ignore = "requires loopback SSH fixture"]
fn ask_copilot_files_follow_the_read_policy() -> Result<()> {
    use std::os::unix::fs::symlink;

    use arcnix_core::automation::copilot::server_tools::{
        Unsent, attachment_file, attachment_path,
    };
    let root = fixture_root()?;
    let marker = "SYNTHETIC-ATTACH-MARKER";
    std::fs::create_dir_all(root.join(".ssh"))?;
    std::fs::write(root.join(".ssh/copilot-attach.txt"), format!("{marker}\n"))?;
    std::fs::create_dir_all(root.join("copilot-attach"))?;
    std::fs::write(root.join("copilot-attach/plain.txt"), "ordinary\n")?;
    for (link, target) in [
        ("copilot-attach-ssh", ".ssh"),
        ("copilot-attach-dir", "copilot-attach"),
        ("copilot-attach-file.txt", "copilot-attach/plain.txt"),
    ] {
        let _ = std::fs::remove_file(root.join(link));
        symlink(root.join(target), root.join(link))?;
    }

    let profile = profile()?;
    let pending = PendingConnection::open(&profile)?;
    let fingerprint = pending.fingerprint().to_owned();
    let session = pending.authenticate(SECRET, &fingerprint)?;
    let file = |path: &str| attachment_file(&session, path, LIMIT, &|| true);
    assert_eq!(
        file("/copilot-attach/plain.txt")?,
        Ok(b"ordinary\n".to_vec()),
        "an ordinary file is sent"
    );
    assert_eq!(
        attachment_path(&session, "/copilot-attach/plain.txt")?,
        Ok(())
    );
    for (path, unsent) in [
        ("/.ssh/copilot-attach.txt", Unsent::NeverSent),
        // A parent folder alias: asked for outside `.ssh`, resolved inside it.
        ("/copilot-attach-ssh/copilot-attach.txt", Unsent::NeverSent),
        ("/copilot-attach-dir/plain.txt", Unsent::Link),
        ("/copilot-attach-file.txt", Unsent::Link),
    ] {
        assert_eq!(file(path)?, Err(unsent), "{path}");
        assert_eq!(attachment_path(&session, path)?, Err(unsent), "{path}");
    }
    let missing = file("/copilot-attach/missing.txt");
    assert!(missing.is_err(), "a path that does not resolve fails");
    assert!(!format!("{missing:?}").contains(marker));
    Ok(())
}

/// Review 2, P2: a listing takes entries only up to the read's byte limit, then says there are
/// more and claims no total; within the limit it is complete and counted.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_listing_stops_at_its_read_limit() -> Result<()> {
    let reads = ServerReads::default();
    let (opener, identity) = opener(1)?;
    reads.connected(opener);
    let list = |limit: usize| {
        reads.fetch(&Fetch {
            link: Link(1),
            args: &Args::List { path: "/".into() },
            identity: &identity,
            cancel: &AtomicBool::new(false),
            registration: &OnceLock::new(),
            limit,
        })
    };
    let whole = list(LIMIT).unwrap();
    let total = whole["total"].as_u64().expect("complete within the limit");
    assert!(total >= 2, "{whole}");
    assert!(whole.get("more").is_none());

    for limit in [1, 100] {
        let cut = list(limit).unwrap();
        assert_eq!(cut["more"], true, "{cut}");
        assert!(cut.get("total").is_none(), "no total is claimed: {cut}");
        let kept = cut["entries"].as_array().unwrap().len() as u64;
        assert!(kept < total, "{limit}: {kept} of {total}");
    }
    let stopped = reads.fetch(&Fetch {
        link: Link(1),
        args: &Args::List { path: "/".into() },
        identity: &identity,
        cancel: &AtomicBool::new(true),
        registration: &OnceLock::new(),
        limit: LIMIT,
    });
    assert!(stopped.is_err(), "a stopped read lists nothing");

    // A read told to stop while listing stops at the next entry.
    let (session, _) = self::opener(2)?.0.open()?;
    let seen = std::cell::Cell::new(0);
    let active = || {
        seen.set(seen.get() + 1);
        seen.get() < 2
    };
    assert!(session.browse_dir_within("/", LIMIT, &active).is_err());
    assert_eq!(seen.get(), 2, "it stopped at the second entry");
    Ok(())
}

/// Review 2, P1: a key block in a server file shows nothing of itself once redacted the way the
/// executor redacts a content result, whether the range holds all of it or one line inside it;
/// ordinary lines around it stay.
#[cfg(unix)]
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_key_block_is_redacted_wherever_the_range_cuts_it() -> Result<()> {
    use arcnix_core::automation::copilot::redaction::Redactor;
    let marker = "SYNTHETICMULTILINEMARKERONLYXYZ";
    std::fs::write(
        fixture_root()?.join("copilot-multiline.txt"),
        format!(
            "ordinary before\n-----BEGIN PRIVATE KEY-----\n{marker}AAAA\n{marker}BBBB\n\
             -----END PRIVATE KEY-----\nordinary after\n"
        ),
    )?;
    let reads = ServerReads::default();
    let (opener, identity) = opener(1)?;
    reads.connected(opener);
    for (start, end) in [(1, 6), (2, 5), (3, 3), (4, 6)] {
        let args = Args::Read {
            path: "/copilot-multiline.txt".into(),
            start,
            end,
        };
        let raw = fetch(&reads, 1, &identity, &args).unwrap();
        let (redacted, _) = Redactor::new(Vec::new()).content(&raw).unwrap();
        let fitted = args::fit(&args, redacted).unwrap().to_string();
        assert!(!fitted.contains(marker), "{start}-{end}: {fitted}");
        assert!(!fitted.contains("context"), "{start}-{end}");
        if end == 6 {
            assert!(fitted.contains("ordinary after"), "{fitted}");
        }
    }
    Ok(())
}

/// Review 2, P2: a reader session whose connection the server dropped is replaced: the read that
/// met the drop fails, and is not tried again, and the link's next read connects anew.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn a_dropped_connection_is_replaced_on_the_next_read() -> Result<()> {
    let reads = ServerReads::default();
    let (opener, identity) = opener(1)?;
    reads.connected(opener);
    let list = |path: &str| fetch(&reads, 1, &identity, &Args::List { path: path.into() });
    assert!(list("/").is_ok());
    // The fixture closes this session's whole SSH transport when asked to resolve this path.
    assert!(list("/__fixture_disconnect__").is_err());
    assert_eq!(reads.open_links(), 0, "the dead session was dropped");
    assert!(list("/").is_ok(), "the next read connects anew");
    assert_eq!(reads.open_links(), 1);
    Ok(())
}
