//! The copilot's reads of a real WSL 2 distribution, on Windows (Octos M3b).
//!
//! `python tools/copilot_wsl_acceptance.py` makes a disposable distribution, runs these one by one
//! and removes it. [`Disposable`] refuses any distribution that the script did not make.
#![cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use arcnix_core::automation::copilot::args::Args;
use arcnix_core::automation::copilot::executor::{Fetch, Link, ToolHost};
use arcnix_core::automation::copilot::local_files::Guard;
use arcnix_core::automation::copilot::local_reads::LocalOpener;
use arcnix_core::automation::copilot::locals::{Local, Site};
use arcnix_core::automation::copilot::server_reads::{Connect, ServerReads};
use arcnix_core::automation::copilot::wsl_phases::{Phase, original, record_original};
use arcnix_core::automation::copilot::wsl_testing::{Disposable, until};
use arcnix_core::connection::wsl;
use serde_json::Value;

const TARGET: &str = "wsl-acceptance";

/// Reads through the host the copilot reads with.
struct Reader {
    reads: ServerReads<LocalOpener>,
    local: Local,
}

impl Reader {
    fn new(local: Local, guard: Guard) -> Self {
        let reads = ServerReads::default();
        reads.connected(LocalOpener::new(TARGET, local.clone(), 1, Arc::new(guard)));
        Self { reads, local }
    }

    fn while_wanted(&self, args: &Args, cancel: &AtomicBool) -> Result<Value, String> {
        let identity = LocalOpener::new(TARGET, self.local.clone(), 1, Arc::default()).identity();
        self.reads.fetch(&Fetch {
            link: Link(1),
            args,
            identity: &identity,
            cancel,
            registration: &OnceLock::new(),
            limit: 1024 * 1024,
        })
    }

    fn get(&self, args: &Args) -> Result<Value, String> {
        self.while_wanted(args, &AtomicBool::new(false))
    }

    fn there(&self) -> bool {
        let identity = LocalOpener::new(TARGET, self.local.clone(), 1, Arc::default()).identity();
        assert!(self.reads.asks_again(&identity));
        self.reads.still_there(&identity)
    }
}

fn read(path: &str) -> Args {
    Args::Read {
        path: path.into(),
        start: 1,
        end: 50,
    }
}

fn list(path: &str) -> Args {
    Args::List { path: path.into() }
}

/// One that opens as root has no copilot.
#[test]
#[ignore = "run tools/copilot_wsl_acceptance.py"]
fn a_distribution_that_opens_as_root_is_refused() {
    let wsl = Disposable::named();
    assert_eq!(wsl::account(&wsl.name).unwrap().0, 0, "opens as root");
    assert_eq!(Local::distribution(&wsl.name), None);
}

/// Files by their own name only, and nothing private, of Arcnix's or on a Windows drive.
#[test]
#[ignore = "run tools/copilot_wsl_acceptance.py"]
fn reads_give_the_content_and_nothing_protected() {
    let wsl = Disposable::named();
    let home = wsl.sh(None, "cd && pwd -P", &[]);
    wsl.sh(
        None,
        r#"set -e; rm -rf -- "$1/reads"; mkdir -p "$1/reads/own" "$1/.aws" "$1/.ssh"; cd "$1/reads"
printf 'one\ntwo\n' > plain.txt; printf 'spaces\n' > "a \$(b) 'c' \"d.txt"
printf 'PRIVATE\n' > "$1/.aws/credentials"; printf 'PRIVATE\n' > "$1/.ssh/id_ed25519"
printf 'PRIVATE\n' > own/note; ln "$1/.aws/credentials" hard; ln -s "$1/.aws/credentials" soft
ln -s plain.txt link; mkfifo pipe; head -c 2097152 /dev/zero | tr '\0' x > large"#,
        &[&home],
    );
    // A folder of this Windows account, as Arcnix's own and any other would be.
    let windows = tempfile::tempdir().unwrap();
    std::fs::write(windows.path().join("note.txt"), "PRIVATE\n").unwrap();
    std::fs::create_dir(windows.path().join("arcnix")).unwrap();
    std::fs::write(windows.path().join("arcnix").join("note.txt"), "PRIVATE\n").unwrap();
    let mounted = wsl.sh(
        None,
        r#"wslpath -a "$1""#,
        &[&windows.path().to_string_lossy()],
    );
    assert!(mounted.starts_with('/'), "{mounted}");
    // The drive is there: a refusal below is Arcnix's.
    let seen = wsl.sh(None, r#"cat "$1/note.txt""#, &[&mounted]);
    assert_eq!(seen, "PRIVATE");

    let own = format!(r"\\wsl.localhost\{}{home}/reads/own", wsl.name).replace('/', "\\");
    let guard = Guard::distribution(&wsl.name, [own.into(), windows.path().join("arcnix")]);
    let reader = Reader::new(wsl.local(), guard);

    let found = reader.get(&read(&format!("{home}/reads/plain.txt")));
    assert_eq!(found.unwrap()["lines"], serde_json::json!(["one", "two"]));
    let odd = reader.get(&read(&format!("{home}/reads/a $(b) 'c' \"d.txt")));
    assert_eq!(odd.unwrap()["lines"], serde_json::json!(["spaces"]));
    let listing = reader.get(&list(&format!("{home}/reads"))).unwrap();
    assert!(listing.to_string().contains("plain.txt"), "{listing}");
    let disks = reader.get(&Args::Disks).unwrap();
    assert!(disks["partitions"].is_array() || disks.to_string().contains("partitions"));
    let processes = reader.get(&Args::Processes).unwrap();
    assert!(!processes["processes"].as_array().unwrap().is_empty());

    for path in [
        format!("{home}/.aws/credentials"),
        format!("{home}/.ssh/id_ed25519"),
        format!("{home}/reads/../.aws/credentials"),
        format!("{home}/reads/hard"),
        format!("{home}/reads/soft"),
        format!("{home}/reads/link"),
        format!("{home}/reads/pipe"),
        format!("{home}/reads/large"),
        format!("{home}/reads/own/note"),
        "/etc/shadow".into(),
        "/proc/self/environ".into(),
        format!("{mounted}/note.txt"),
        format!("{mounted}/arcnix/note.txt"),
    ] {
        let refused = reader.get(&read(&path)).expect_err(&path);
        assert!(!refused.contains("PRIVATE"), "{path}: {refused}");
    }
    for path in [
        format!("{home}/.aws"),
        format!("{home}/reads/own"),
        format!("{mounted}/arcnix"),
        format!("{}/ARCNIX", mounted),
    ] {
        assert!(reader.get(&list(&path)).is_err(), "{path}");
    }
}

/// A read that is no longer wanted ends in the distribution too, and not only on Windows.
#[test]
#[ignore = "run tools/copilot_wsl_acceptance.py"]
fn a_stopped_read_leaves_nothing_running() {
    let wsl = Disposable::named();
    let reader = Reader::new(wsl.local(), Guard::default());
    // `ps`, which the process list runs, never ends by itself for now.
    wsl.root(
        r#"set -e; [ -e /usr/bin/ps.real ] || mv /usr/bin/ps /usr/bin/ps.real
printf '#!/bin/sh\nexec sleep 86399\n' > /usr/bin/ps; chmod 755 /usr/bin/ps"#,
        &[],
    );
    // By what it is called, without the `ps` that was replaced.
    let left = || {
        let found = wsl.root(
            r#"for p in /proc/[0-9]*; do tr '\0' ' ' < "$p/cmdline" 2>/dev/null | grep -q '^sleep 86399 $' && echo "$p"; done; true"#,
            &[],
        );
        found.lines().count()
    };
    let cancel = AtomicBool::new(false);
    let (result, still) = std::thread::scope(|scope| {
        let reading = scope.spawn(|| reader.while_wanted(&Args::Processes, &cancel));
        until("the read runs", || left() == 1);
        cancel.store(true, Ordering::Release);
        // Read before anything is asserted: a thread left behind would hang the test.
        let deadline = Instant::now() + Duration::from_secs(15);
        while (left() > 0 || !reading.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        let still = (left(), reading.is_finished());
        wsl.root(
            "mv -f /usr/bin/ps.real /usr/bin/ps; pkill -f '^sleep 86399$' || true",
            &[],
        );
        (reading.join().unwrap(), still)
    });
    assert!(result.is_err());
    assert_eq!(
        still,
        (0, true),
        "programs left, and whether the read ended"
    );
}

/// Nothing the copilot does starts a stopped distribution.
#[test]
#[ignore = "run tools/copilot_wsl_acceptance.py"]
fn a_stopped_distribution_stays_stopped() {
    let mut wsl = Disposable::named();
    let reader = Reader::new(wsl.local(), Guard::default());
    assert!(reader.there() && reader.get(&Args::Disks).is_ok());
    wsl.stop();
    assert!(!reader.there(), "an allowed card is not sent");
    for args in [
        Args::Disks,
        Args::Processes,
        list("/etc"),
        read("/etc/os-release"),
        Args::Logs {
            unit: None,
            lines: 5,
            errors_only: false,
        },
    ] {
        assert!(reader.get(&args).is_err(), "{args:?}");
    }
    std::thread::sleep(Duration::from_secs(3));
    assert!(!wsl::running(&wsl.name).unwrap(), "it was started");
    // Started again by the person, it is the same installation.
    wsl.keep();
    until("it runs", || wsl::running(&wsl.name).unwrap());
    assert!(reader.there());
}

/// Two runs of one test, with the distribution removed and installed again under its name between
/// them. The script says which run it is: the first records the id Windows gave the distribution,
/// and the second fails without that record.
#[test]
#[ignore = "run tools/copilot_wsl_acceptance.py"]
fn an_installation_is_told_from_a_later_one() {
    let wsl = Disposable::named();
    let file = std::env::var_os("ARCNIX_TEST_WSL_INSTALLATION").expect("run the script");
    let phase = std::env::var("ARCNIX_TEST_WSL_PHASE").expect("run the script");
    let now = wsl.local();
    let id = wsl::unique_id(&wsl.name).unwrap();
    let before = match Phase::named(&phase).unwrap() {
        Phase::Original => return record_original(file.as_ref(), &id).unwrap(),
        Phase::Reinstalled => original(file.as_ref(), &id).unwrap(),
    };
    let (uid, account) = wsl::account(&wsl.name).unwrap();
    let earlier = Local::new(Site::Wsl(wsl.name.clone()), &before, uid, &account).unwrap();
    assert!(now.runs() && !earlier.runs());
    // Conversations are bound to the identity.
    assert_ne!(earlier.identity(TARGET), now.identity(TARGET));
    let reader = Reader::new(earlier, Guard::default());
    assert!(!reader.there());
    assert!(reader.get(&Args::Disks).is_err(), "the earlier one's reads");
}
