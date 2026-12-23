//! Octoscode on a server (Octos M3a): finding an installed one, and the command that opens it in a
//! terminal there.
//!
//! Octoscode is a coding agent with a terminal interface. It runs on the server, with its account's
//! rights, its own permission settings and its own provider key. It is not Arcnix's copilot: none
//! of the copilot's approvals, redaction or records apply to it, and it gets nothing from Arcnix
//! but the command line made here.
//!
//! - Looking for it reads, and runs only `--version` of what was found. The account's login shell
//!   is asked first, because that is what the terminal will be.
//! - The command never lets Octoscode download the Octos server it needs on its own
//!   ([`NO_DOWNLOAD`]), and holds no key, no address and nothing else of this computer's.
use anyhow::{Context, Result, ensure};
use semver::Version;

use crate::automation::remote_tasks::quote;
use crate::connection::host::HostOs;
use crate::connection::remote::RemoteSession;

/// The oldest Octos server Octoscode 0.3 works with (its `MIN_OCTOS_VERSION`).
pub const OLDEST_OCTOS: Version = Version::new(1, 1, 0);
/// Keeps Octoscode from downloading and running an Octos server when it finds none.
const NO_DOWNLOAD: &str = "OCTOSCODE_NO_AUTO_INSTALL=1";

const HEADER: &str = "ARCNIX_OCTOSCODE_V1";
const FOOTER: &str = "ARCNIX_OCTOSCODE_END";
pub(super) const PATH_MAX_BYTES: usize = 4096;

/// Each command it runs is given a few seconds where the server has `timeout`; the read as a whole
/// ends with the SSH command's own limit. Octoscode itself looks for Octos on the `PATH` and then
/// in `~/.octos/bin`, so the same places are looked at here.
const FIND: &str = r#"
LC_ALL=C; export LC_ALL
limit() {
    if command -v timeout >/dev/null 2>&1; then timeout 4 "$@"; else "$@"; fi
}
in_shell=$(limit "${SHELL:-/bin/sh}" -lc 'command -v octoscode; command -v octos' </dev/null 2>/dev/null)
report() {
    name=$1; shift
    found=$(printf '%s\n' "$in_shell" | grep "^/.*/$name\$" | tail -n 1)
    for path in "$found" "$@"; do
        if [ -n "$path" ] && [ -f "$path" ] && [ -x "$path" ]; then
            version=$(PATH="${path%/*}:$PATH" limit "$path" --version </dev/null 2>/dev/null | head -n 1 | cut -c 1-200)
            printf '%s\t%s\t%s\n' "$name" "$path" "$version"
            return
        fi
    done
}
printf 'ARCNIX_OCTOSCODE_V1\n'
printf 'user\t%s\n' "$(id -u)"
printf 'system\t%s\nmachine\t%s\n' "$(uname -s)" "$(uname -m)"
printf 'libc\t%s\n' "$(getconf GNU_LIBC_VERSION 2>/dev/null)"
report octoscode "$HOME/.local/bin/octoscode" "$HOME/.cargo/bin/octoscode" /usr/local/bin/octoscode \
    /opt/homebrew/bin/octoscode /home/linuxbrew/.linuxbrew/bin/octoscode "$HOME"/.nvm/versions/node/*/bin/octoscode
report octos "$HOME/.octos/bin/octos"
printf 'ARCNIX_OCTOSCODE_END\n'
"#;

/// A program on the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub path: String,
    /// `None` when it did not say.
    pub version: Option<Version>,
}

/// The Octos server Octoscode needs, as far as it can be told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Ready,
    /// Older than [`OLDEST_OCTOS`].
    Old,
    /// It may still work: its version is not known.
    Unknown,
    /// Not found. Octoscode then opens only if its settings name a server.
    Missing,
}

/// What a server has of Octoscode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// Whether the account is root, by its user id; `None` when the server did not say.
    pub root: Option<bool>,
    /// As `uname -s` and `uname -m` say them, such as `Linux` and `x86_64`.
    pub system: String,
    pub machine: String,
    /// `None` when the system does not use glibc, or did not say.
    pub glibc: Option<(u32, u32)>,
    pub octoscode: Option<Program>,
    pub octos: Option<Program>,
}

impl Found {
    pub fn backend(&self) -> Backend {
        match &self.octos {
            None => Backend::Missing,
            Some(octos) => match &octos.version {
                None => Backend::Unknown,
                Some(version) if *version < OLDEST_OCTOS => Backend::Old,
                Some(_) => Backend::Ready,
            },
        }
    }

    /// The command that opens Octoscode, for the account's shell. `env` sets the variable the same
    /// way in every shell.
    pub fn command(&self) -> Result<String> {
        let octoscode = self
            .octoscode
            .as_ref()
            .context("Octoscode was not found on this server")?;
        ensure!(valid_path(&octoscode.path), "Invalid Octoscode path");
        Ok(format!("env {NO_DOWNLOAD} {}", quote(&octoscode.path)))
    }
}

pub(super) fn valid_path(path: &str) -> bool {
    path.starts_with('/') && path.len() <= PATH_MAX_BYTES && !path.chars().any(char::is_control)
}

/// The version in a `--version` line, such as `octoscode 0.3.1 (abc1234 2026-10-12)`.
fn version(line: &str) -> Option<Version> {
    line.split_whitespace()
        .find_map(|word| Version::parse(word.trim_start_matches('v')).ok())
}

/// The version in `getconf GNU_LIBC_VERSION`, such as `glibc 2.39`.
fn glibc(text: &str) -> Option<(u32, u32)> {
    let (major, minor) = text.strip_prefix("glibc ")?.split_once('.')?;
    let minor = minor.split('.').next()?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

fn parse(output: &str) -> Result<Found> {
    // A login shell's profile may print anything before the command's own output.
    let (_, body) = output
        .split_once(&format!("{HEADER}\n"))
        .context("Incomplete Octoscode response")?;
    let (body, _) = body
        .split_once(&format!("{FOOTER}\n"))
        .context("Incomplete Octoscode response")?;
    let mut found = Found {
        root: None,
        system: String::new(),
        machine: String::new(),
        glibc: None,
        octoscode: None,
        octos: None,
    };
    for line in body.lines() {
        let mut fields = line.splitn(3, '\t');
        let (name, value) = (
            fields.next().unwrap_or_default(),
            fields.next().unwrap_or_default(),
        );
        let mut program = || {
            valid_path(value).then(|| Program {
                path: value.to_owned(),
                version: version(fields.next().unwrap_or_default()),
            })
        };
        match name {
            "user" => found.root = value.parse::<u32>().ok().map(|id| id == 0),
            "system" => found.system = value.to_owned(),
            "machine" => found.machine = value.to_owned(),
            "libc" => found.glibc = glibc(value),
            "octoscode" => found.octoscode = program(),
            "octos" => found.octos = program(),
            _ => {}
        }
    }
    Ok(found)
}

/// Looks for Octoscode and Octos on the server. Changes nothing.
pub fn find(remote: &RemoteSession) -> Result<Found> {
    ensure!(
        matches!(remote.host_os()?, HostOs::Linux | HostOs::MacOs),
        "Arcnix opens Octoscode on Linux and macOS servers"
    );
    let command = format!("# arcnix:octoscode:find\nsh -c {}", quote(FIND));
    let output = remote.exec_without_input(&command)?;
    parse(&output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(path: &str, version: Option<Version>) -> Option<Program> {
        Some(Program {
            path: path.into(),
            version,
        })
    }

    #[test]
    fn reads_what_was_found() {
        let found = parse(
            "Welcome!\nARCNIX_OCTOSCODE_V1\nuser\t1000\nsystem\tLinux\nmachine\tx86_64\nlibc\tglibc 2.39\n\
             octoscode\t/home/a b/.cargo/bin/octoscode\toctoscode 0.3.1 (91e4006 2026-10-12)\n\
             octos\t/home/a b/.octos/bin/octos\toctos v2.0.3\nARCNIX_OCTOSCODE_END\n",
        )
        .unwrap();
        assert_eq!(found.root, Some(false));
        assert_eq!((&*found.system, &*found.machine), ("Linux", "x86_64"));
        assert_eq!(found.glibc, Some((2, 39)));
        assert_eq!(glibc("glibc 2.35.1"), Some((2, 35)));
        assert_eq!((glibc(""), glibc("musl 1.2")), (None, None));
        let version = Some(Version::new(0, 3, 1));
        assert_eq!(
            found.octoscode,
            program("/home/a b/.cargo/bin/octoscode", version)
        );
        assert_eq!(found.backend(), Backend::Ready);

        let nothing = parse("ARCNIX_OCTOSCODE_V1\nuser\t0\nARCNIX_OCTOSCODE_END\n").unwrap();
        assert_eq!((nothing.root, &nothing.octoscode), (Some(true), &None));
        assert_eq!(nothing.backend(), Backend::Missing);
        assert!(nothing.command().is_err());

        for cut in ["", "ARCNIX_OCTOSCODE_V1\nuser\t0\n", "user\t0\n"] {
            assert!(parse(cut).is_err(), "{cut:?}");
        }
        let odd = "ARCNIX_OCTOSCODE_V1\nuser\t\noctoscode\trelative\t0.3.1\noctos\t/o\t\nARCNIX_OCTOSCODE_END\n";
        let odd = parse(odd).unwrap();
        assert_eq!((odd.root, &odd.octoscode), (None, &None));
        assert_eq!(odd.backend(), Backend::Unknown);
        let old = Found {
            octos: program("/o", Some(Version::new(1, 0, 9))),
            ..odd
        };
        assert_eq!(old.backend(), Backend::Old);
    }

    /// One line for any shell, quoted, that keeps Octoscode from downloading its server and holds
    /// nothing else.
    #[test]
    fn the_command_is_the_program_and_nothing_downloaded() {
        let command = |path: &str| {
            Found {
                octoscode: program(path, None),
                ..parse("ARCNIX_OCTOSCODE_V1\nARCNIX_OCTOSCODE_END\n").unwrap()
            }
            .command()
        };
        assert_eq!(
            command("/home/a b/it's/octoscode").unwrap(),
            r"env OCTOSCODE_NO_AUTO_INSTALL=1 '/home/a b/it'\''s/octoscode'"
        );
        assert!(command("octoscode").is_err());
        assert!(command("/a\n/octoscode").is_err());
        assert!(command(&format!("/{}", "a".repeat(PATH_MAX_BYTES))).is_err());
    }

    /// The search itself, against a home folder made for it: the login shell's `PATH` first, then
    /// the usual places, in order.
    #[cfg(unix)]
    #[test]
    fn the_search_asks_the_login_shell_and_then_the_usual_places() {
        use std::os::unix::fs::PermissionsExt;
        use std::path::Path;
        let home = tempfile::tempdir().unwrap();
        let put = |path: &str, text: &str| {
            let path = home.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let search = || {
            let output = std::process::Command::new("/bin/sh")
                .args(["-c", FIND])
                .env_clear()
                .env("HOME", home.path())
                .env("SHELL", "/bin/sh")
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            parse(&String::from_utf8(output.stdout).unwrap()).unwrap()
        };
        let at = |path: &str| -> String {
            let path: &Path = &home.path().join(path);
            path.to_str().unwrap().into()
        };
        assert_eq!(search().octoscode, None);
        put(
            ".cargo/bin/octoscode",
            "#!/bin/sh\n[ \"$*\" = --version ] && echo 'octoscode 0.3.1 (x y)'\n",
        );
        put(".octos/bin/octos", "#!/bin/sh\necho 'octos 2.0.3'\n");
        let found = search();
        assert!(found.root.is_some());
        let version = Some(Version::new(0, 3, 1));
        assert_eq!(
            found.octoscode,
            program(&at(".cargo/bin/octoscode"), version)
        );
        assert_eq!(found.backend(), Backend::Ready);
        // The shell's own comes first. One that says nothing is still found.
        put("tools/octoscode", "#!/bin/sh\nexit 1\n");
        put(
            ".profile",
            "echo Hello\nPATH=\"$HOME/tools:$PATH\"\nexport PATH\n",
        );
        assert_eq!(search().octoscode, program(&at("tools/octoscode"), None));
    }
}
