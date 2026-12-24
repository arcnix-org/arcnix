//! The copilot's reads inside a WSL distribution opened directly (Octos M3b).
//!
//! Every read is one command in the distribution, as the account its workspace opened with: fixed
//! scripts, and never as another user. The results have the form a server's have.
//!
//! **A stopped distribution stays stopped.** Any command in a distribution starts it, so Arcnix
//! first asks Windows whether this one runs, and whether it is still the same one: one that was
//! removed and installed again under the same name has another id. Between that question and the
//! command is a moment in which it could stop; it would then be started by the command. Each script
//! begins by checking that it runs as the same user as when the workspace opened.
//!
//! **Files** follow the same never-read list as this computer's ([`super::local_files`]), also in
//! Windows folders below `/mnt`. The script opens the file, asks the system what the opened file
//! is called, and prints it only if that is the path asked for.
//!
//! **One name only**, as on this computer: a file with hard links is refused. The count is trusted
//! only on Linux file systems known to keep one, so files on Windows drives are not read at all,
//! until it is known what those report. Their folders are listed.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::args::Args;
use super::executor::Fetch;
use super::local_files::Guard;
use super::{names, server_tools};
use crate::connection::host::HostOs;
use crate::connection::local_desktop;
use crate::connection::remote::DirectoryListing;
use crate::files::text_files::Version;
use crate::observability::{disks, processes, system_logs};

/// Runs a script with its arguments and input in the distribution's `/bin/sh`.
pub(super) type Run<'a> = dyn Fn(&str, &[&str], &[u8]) -> Result<Vec<u8>> + 'a;

/// One tool's read through `shell`, as the user `uid`.
pub(super) fn read(
    shell: &Run<'_>,
    uid: u32,
    guard: &Guard,
    read: &Fetch<'_>,
) -> Result<Value, String> {
    let failed = |error: anyhow::Error| format!("{error:#}");
    // No workspace opens as root for the copilot (see `Local::new`); its reads refuse it too.
    if uid == 0 {
        return Err("Arcnix reads nothing here as root.".into());
    }
    let run = |script: &str, args: &[&str], input: &[u8]| -> Result<Vec<u8>> {
        // Only the system's own programs, not Windows' or the person's. Another account than the
        // one the workspace opened with reads nothing.
        let script = format!(
            "export PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C\n[ \"$(id -u)\" = {uid} ] || exit 44\n{script}"
        );
        shell(&script, args, input)
    };
    let text = |script: &str, operation: &str| -> Result<String, String> {
        let output = run(script, &[operation], &[]).map_err(failed)?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    };
    match read.args {
        Args::Disks => {
            let found = disks::parse(&text(disks::command(), "disks")?).map_err(failed)?;
            Ok(server_tools::disks(&found))
        }
        // Asks first, as on this computer.
        Args::Processes => {
            let output = text(processes::COMMAND, "processes")?;
            let list = processes::parse_ps(&output, false).map_err(failed)?;
            let list = server_tools::processes(list);
            names::conceal(
                read.args,
                &Value::Null,
                list,
                &mut names::Services::default(),
            )
            .ok_or_else(|| "The process list could not be read.".to_owned())
        }
        Args::Logs {
            unit,
            lines,
            errors_only,
        } => {
            let lines = usize::try_from(*lines).map_err(|_| "Too many lines.".to_owned())?;
            let query =
                server_tools::log_query(HostOs::Linux, unit.as_deref(), lines, *errors_only)?;
            let command = system_logs::read_command(&query).map_err(failed)?;
            let output = text(&command, "logs")?;
            let snapshot = system_logs::parse_snapshot(&query, &output).map_err(failed)?;
            Ok(server_tools::with_log_context(
                server_tools::log_lines(&snapshot),
                lines,
                !errors_only,
            ))
        }
        Args::List { path } => {
            if guard.never_read(path) {
                return Err(server_tools::NEVER_READ.into());
            }
            let output = run(local_desktop::SCRIPT, &["list", path], &[]).map_err(failed)?;
            let (real, entries) = local_desktop::parse_listing(&output).map_err(failed)?;
            if guard.never_read(&real) {
                return Err(server_tools::NEVER_READ.into());
            }
            if real != *path && real != path.trim_end_matches('/') {
                return Err(server_tools::THROUGH_LINK.into());
            }
            let listing = DirectoryListing {
                path: real,
                entries,
                skipped_unsupported: 0,
            };
            Ok(server_tools::listing(listing, true))
        }
        Args::Read { path, start, end } => {
            if guard.never_read(path) {
                return Err(server_tools::NEVER_READ.into());
            }
            let (bytes, version) = file(&run, path, read.limit).map_err(failed)?;
            server_tools::file_range(path, &bytes, &version, *start, *end)
        }
        _ => Err("This tool does not read this place.".into()),
    }
}

/// The whole file at `path`, at most `limit` bytes, and its version. The path goes in on standard
/// input, so no command line on the way can read it another way.
fn file(run: &Run<'_>, path: &str, limit: usize) -> Result<(Vec<u8>, Version)> {
    // A line is one path: the arguments' own check allows no control characters.
    ensure!(
        path.starts_with('/') && !path.contains(['\n', '\0']),
        "Expected an absolute path"
    );
    // One byte more than allowed tells that there is more.
    let most = (limit + 1).to_string();
    let input = format!("{path}\n");
    let output = run(
        include_str!("local_read.sh"),
        &["read", &most],
        input.as_bytes(),
    )?;
    let end = output.iter().position(|byte| *byte == 0);
    let (meta, rest) = output.split_at(end.context("Incomplete file")?);
    let bytes = &rest[1..];
    ensure!(bytes.len() <= limit, "The file is too large.");
    let mut fields = std::str::from_utf8(meta)?.split(' ');
    let mut next = || fields.next().context("Incomplete file information");
    let size: u64 = next()?.parse()?;
    ensure!(
        size == bytes.len() as u64,
        "The file changed while it was read."
    );
    let version = Version {
        hash: Sha256::digest(bytes).into(),
        size,
        modified: next()?.parse().ok(),
        mode: u32::from_str_radix(next()?, 8)? & 0o7777,
        uid: Some(next()?.parse()?),
        gid: Some(next()?.parse()?),
    };
    Ok((bytes.to_vec(), version))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicBool;

    use super::super::executor::{Identity, Link};
    use super::*;

    /// `/bin/sh`, or the one of a Linux elsewhere that `ARCNIX_TEST_LINUX_SHELL` starts, such as
    /// `multipass exec NAME -- /bin/sh`.
    fn shell(script: &str, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
        let line = std::env::var("ARCNIX_TEST_LINUX_SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let mut words = line.split(' ');
        let mut child = Command::new(words.next().context("no shell")?)
            .args(words)
            .args(["-c", script, "arcnix"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().context("no input")?.write_all(input)?;
        let output = child.wait_with_output()?;
        ensure!(
            output.status.success(),
            "exit {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output.stdout)
    }

    fn fetch(uid: u32, guard: &Guard, args: &Args, limit: usize) -> Result<Value, String> {
        let identity = Identity {
            server: "wsl-1".into(),
            account: "alice".into(),
            ssh_generation: Some(1),
            authenticated: None,
        };
        let fetch = Fetch {
            link: Link(1),
            args,
            identity: &identity,
            cancel: &AtomicBool::new(false),
            registration: &OnceLock::new(),
            limit,
        };
        read(&shell, uid, guard, &fetch)
    }

    fn text(script: &str, args: &[&str]) -> String {
        let output = shell(script, args, &[]).unwrap();
        String::from_utf8(output).unwrap().trim_end().to_owned()
    }

    /// What a distribution's reads do on a real Linux: files by their own name only, nothing on
    /// the never-read list, and nothing at all as another user than the workspace's.
    #[test]
    #[cfg_attr(not(target_os = "linux"), ignore = "requires ARCNIX_TEST_LINUX_SHELL")]
    fn a_distribution_is_read_as_the_person_who_opened_it() {
        let uid: u32 = text("id -u", &[]).parse().unwrap();
        let dir = text(
            r#"set -e; d=$(mktemp -d /tmp/arcnix-reads-XXXXXXXX); cd "$d"
mkdir docs own .aws; printf 'one\ntwo\nthree\n' > docs/a.txt; printf 'PRIVATE' > own/x
printf 'PRIVATE' > .aws/credentials; ln -s "$d/docs/a.txt" docs/link; ln -s "$d/own" docs/to-own
printf 'quoted\n' > "docs/a \$(b) 'c' \"d.txt"; mkfifo docs/pipe; printf %s "$d""#,
            &[],
        );
        let guard = Guard::new([format!("{dir}/own")]);
        let file = |name: &str| Args::Read {
            path: format!("{dir}/{name}"),
            start: 2,
            end: 3,
        };
        let get = |args: &Args| fetch(uid, &guard, args, 1000);

        let found = get(&file("docs/a.txt")).unwrap();
        assert_eq!(found["lines"], serde_json::json!(["two", "three"]));
        assert_eq!(found["total_lines"], 3);
        let again = get(&file("docs/a.txt")).unwrap();
        assert_eq!(found["version"], again["version"], "one state, one version");
        let quoted = get(&file("docs/a $(b) 'c' \"d.txt")).unwrap();
        assert_eq!(quoted["total_lines"], 1);
        for refused in [
            "docs/link",
            "docs/../docs/a.txt",
            "docs/pipe",
            "docs",
            "docs/none",
            "own/x",
            "docs/to-own/x",
            ".aws/credentials",
        ] {
            let error = get(&file(refused)).unwrap_err();
            assert!(!error.contains("PRIVATE"), "{refused}: {error}");
        }
        // By another of its names, a private file looks like any other.
        for private in ["own/x", ".aws/credentials"] {
            text(r#"ln "$1/$2" "$1/docs/other.txt""#, &[&dir, private]);
            let error = get(&file("docs/other.txt")).unwrap_err();
            assert!(error.contains("45"), "{private}: {error}");
            assert!(!error.contains("PRIVATE"));
            text(r#"rm -- "$1/docs/other.txt""#, &[&dir]);
        }
        // A file system not known to count names: its files are refused, whatever they are.
        let other = Args::Read {
            path: "/sys/kernel/mm/transparent_hugepage/enabled".into(),
            start: 1,
            end: 1,
        };
        if text(
            r#"[ -f "$1" ] && echo yes || echo no"#,
            &["/sys/kernel/mm/transparent_hugepage/enabled"],
        ) == "yes"
        {
            assert!(get(&other).unwrap_err().contains("46"));
        }
        assert!(
            fetch(uid, &guard, &file("docs/a.txt"), 13).is_err(),
            "too large"
        );

        let list = |name: &str| Args::List {
            path: format!("{dir}{name}"),
        };
        let listing = get(&list("/docs")).unwrap();
        assert_eq!(listing["total"], 5, "{listing}");
        for refused in ["/own", "/docs/to-own", "/.aws"] {
            assert!(get(&list(refused)).is_err(), "{refused}");
        }

        let processes = get(&Args::Processes).unwrap();
        let rows = processes["processes"].as_array().unwrap();
        assert!(!rows.is_empty());
        assert!(
            rows.iter()
                .all(|row| !row["program"].as_str().unwrap().contains('/')
                    || row["program"].as_str().unwrap().starts_with("kworker"))
        );
        assert!(get(&Args::Disks).unwrap().to_string().contains(r#""/""#));
        let logs = Args::Logs {
            unit: None,
            lines: 5,
            errors_only: false,
        };
        // Not every Linux keeps a journal this account may read.
        if let Ok(logs) = get(&logs) {
            assert!(logs["lines"].as_array().unwrap().len() <= 5);
        }

        // Another account's distribution: not the one the person opened.
        for args in [
            file("docs/a.txt"),
            list("/docs"),
            Args::Disks,
            Args::Processes,
        ] {
            assert!(fetch(uid + 1, &guard, &args, 1000).is_err(), "{args:?}");
        }
        // Root reads nothing, not even as root.
        for args in [file("docs/a.txt"), list("/docs"), Args::Disks] {
            assert!(fetch(0, &guard, &args, 1000).is_err(), "{args:?}");
        }
        text(
            r#"case $1 in /tmp/arcnix-reads-*) rm -rf -- "$1" ;; esac"#,
            &[&dir],
        );
    }
}
