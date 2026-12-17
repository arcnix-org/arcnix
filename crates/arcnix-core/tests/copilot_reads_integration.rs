//! The copilot's server reader against the loopback-only tools/sftp_fixture.py server (owner
//! decision D5): the fixture's test account and temporary files only, no other host.
//! Run with ARCNIX_TEST_SSH_ADDR=127.0.0.1:<port> cargo test -p arcnix-core --test
//! copilot_reads_integration -- --ignored.
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use arcnix_core::automation::copilot::args::{self, Args};
use arcnix_core::automation::copilot::executor::{Fetch, Identity, Link, ToolHost};
use arcnix_core::automation::copilot::server_reads::{Connect, ServerReads, SshOpener};
use arcnix_core::config::model::{AuthMethod, ServerProfile};
use arcnix_core::connection::remote::PendingConnection;
use serde_json::Value;

const SECRET: &str = "arcnix-test";
const LIMIT: usize = 4 * 1024 * 1024;

fn profile() -> Result<ServerProfile> {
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
        username: "arcnix".into(),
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
        limit: LIMIT,
    })
}

/// Every server tool reads the fixture through one session per link, and its result is what the
/// executor accepts. The tools that read the desktop are refused without reading.
#[test]
#[ignore = "requires loopback SSH fixture"]
fn server_tools_read_the_server_through_their_link() -> Result<()> {
    let reads = ServerReads::default();
    let (opener, identity) = opener(1)?;
    reads.connected(opener);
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
    };
    let one = fetch(&reads, 1, &identity, &one).unwrap();
    assert_eq!(one["lines"].as_array().map(Vec::len), Some(1));
    assert!(one["lines"][0].as_str().unwrap().contains("ssh.service"));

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
    assert_eq!(reads.known_secrets(&identity), [SECRET]);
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
