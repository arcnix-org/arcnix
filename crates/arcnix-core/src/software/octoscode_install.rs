//! Installing Octoscode, and the Octos server it needs, for one account on a Linux server.
//!
//! The person reads the whole script first. Arcnix then puts it in a private file in the account's
//! home folder and types the line that runs it into a terminal; only the person starts it. It needs
//! no sudo, and nothing in it comes from a server's answer but which of the fixed packages apply.
//!
//! - The packages are fixed: these versions, from their publisher's releases, with these SHA-256
//!   digests. Nothing is unpacked or run before its digest matches.
//! - Everything is downloaded, checked and tried in a folder of its own first. Files that are there
//!   already are never replaced.
use anyhow::{Context, Result, ensure};
use semver::Version;

use super::octoscode::{Found, PATH_MAX_BYTES, valid_path};
use crate::automation::remote_tasks::quote;
use crate::connection::remote::RemoteSession;

pub const OCTOSCODE_VERSION: Version = Version::new(0, 3, 1);
pub const OCTOS_VERSION: Version = Version::new(2, 0, 3);

/// The glibc each program was linked against, as its required symbol versions say.
const OCTOSCODE_GLIBC: (u32, u32) = (2, 35);
const OCTOS_GLIBC: (u32, u32) = (2, 38);
/// What downloading and unpacking takes, in KiB, with some to spare.
const OCTOSCODE_SPACE: u32 = 100_000;
const OCTOS_SPACE: u32 = 600_000;

struct Package {
    /// As `uname -m` says it.
    machine: &'static str,
    octoscode: &'static str,
    octos: &'static str,
}

const PACKAGES: [Package; 2] = [
    Package {
        machine: "x86_64",
        octoscode: "5c8cb1fd208e991ab7299fd348a53ab2471f621d2418c4d58b964dd19ef3848e",
        octos: "89a361b16a41cffeb060363b65244e1c12543c0525e7ae7d1f09af9987d212cf",
    },
    Package {
        machine: "aarch64",
        octoscode: "63a140b1a7e0ba441f34c348e684bfc6ba0c4ed93bf27796f712962fc78c7fc3",
        octos: "0c1891bdc8c5c09fc5eb3c1e8479f7837be6c50cb32d8cb9bddb3315f786d411",
    },
];

/// Why Arcnix offers no installation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Both are there.
    Nothing,
    /// No package for this system or processor.
    Platform,
    /// The system's glibc is older than the packages need, or is not glibc.
    Glibc,
}

/// The script that installs what is missing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installation {
    pub script: String,
    pub octoscode: bool,
    pub octos: bool,
}

const START: &str = r#"set -eu
umask 077
fail() { echo "Not installed: $*" >&2; exit 1; }
work=$(mktemp -d "$HOME/.octoscode-install.XXXXXX")
trap 'rm -rf "$work"' EXIT
trap 'exit 1' HUP INT TERM

# Downloads an address to a file and checks its SHA-256 digest.
fetch() {
    echo "Downloading $1"
    if command -v curl >/dev/null; then
        curl -fL --proto =https --max-time 1800 -o "$3" "$1" || fail "the download did not finish"
    elif command -v wget >/dev/null; then
        wget -O "$3" "$1" || fail "the download did not finish"
    else
        fail "curl or wget is needed"
    fi
    echo "$2  $3" | sha256sum -c - || fail "the download is not the expected file"
}
"#;

impl Found {
    /// The installation of what is missing here, or why there is none.
    pub fn installation(&self) -> Result<Installation, Refusal> {
        let (octoscode, octos) = (self.octoscode.is_none(), self.octos.is_none());
        if !octoscode && !octos {
            return Err(Refusal::Nothing);
        }
        let package = PACKAGES
            .iter()
            .find(|package| self.system == "Linux" && self.machine == package.machine)
            .ok_or(Refusal::Platform)?;
        let needed = if octos { OCTOS_GLIBC } else { OCTOSCODE_GLIBC };
        if self.glibc.is_none_or(|glibc| glibc < needed) {
            return Err(Refusal::Glibc);
        }
        Ok(Installation {
            script: script(package, octoscode, octos),
            octoscode,
            octos,
        })
    }
}

fn script(package: &Package, octoscode: bool, octos: bool) -> String {
    let machine = package.machine;
    let target = format!("{machine}-unknown-linux-gnu");
    let what = match (octoscode, octos) {
        (true, true) => format!("Octoscode {OCTOSCODE_VERSION} and Octos {OCTOS_VERSION}"),
        (true, false) => format!("Octoscode {OCTOSCODE_VERSION}"),
        _ => format!("Octos {OCTOS_VERSION}"),
    };
    let space = if octos { OCTOS_SPACE } else { OCTOSCODE_SPACE };
    let mut out = format!(
        "#!/bin/sh\n# Installs {what} for this account only. No sudo, no service, no change to a\n# shell profile, and nothing that is already there is replaced.\n{START}\n# Before anything is downloaded.\n"
    );
    if octoscode {
        out += "[ ! -e \"$HOME/.local/bin/octoscode\" ] || fail \"$HOME/.local/bin/octoscode is already there\"\ncommand -v xz >/dev/null || fail \"xz is needed\"\n";
    }
    if octos {
        out += "[ -z \"$(ls -A \"$HOME/.octos/bin\" 2>/dev/null)\" ] || fail \"$HOME/.octos/bin already has files\"\n";
    }
    out += &format!(
        "free=$(df -Pk \"$HOME\" | awk 'NR == 2 {{ print $4 }}')\n[ \"$free\" -ge {space} ] || fail \"{} MB of free space is needed\"\n",
        space / 1000
    );
    // Each is tried before either is put in place.
    if octos {
        out += &format!(
            r#"
# The Octos server and its tools.
fetch https://github.com/octos-org/octos/releases/download/v{OCTOS_VERSION}/octos-bundle-{target}.tar.gz \
    {} \
    "$work/octos.tar.gz"
mkdir "$work/bin"
tar -xzf "$work/octos.tar.gz" -C "$work/bin" --no-same-owner
rm "$work/octos.tar.gz"
"$work/bin/octos" --version | grep -F "octos {OCTOS_VERSION} " || fail "Octos does not run here"
"#,
            package.octos
        );
    }
    if octoscode {
        out += &format!(
            r#"
# Octoscode.
fetch https://github.com/octos-org/octoscode/releases/download/v{OCTOSCODE_VERSION}/octoscode-{target}.tar.xz \
    {} \
    "$work/octoscode.tar.xz"
tar -xJf "$work/octoscode.tar.xz" -C "$work" --no-same-owner octoscode-{target}/octoscode
"$work/octoscode-{target}/octoscode" --version | grep -F "octoscode {OCTOSCODE_VERSION} " || fail "Octoscode does not run here"
"#,
            package.octoscode
        );
    }
    out += "\n# Put in place.\n";
    if octos {
        out += "mkdir -p \"$HOME/.octos\"\n[ ! -d \"$HOME/.octos/bin\" ] || rmdir \"$HOME/.octos/bin\"\nmv \"$work/bin\" \"$HOME/.octos/bin\"\n";
    }
    if octoscode {
        out += &format!(
            "mkdir -p \"$HOME/.local/bin\"\nmv \"$work/octoscode-{target}/octoscode\" \"$HOME/.local/bin/octoscode\"\n"
        );
    }
    out += &format!("echo \"Installed {what}.\"\n");
    out
}

/// Puts the reviewed script in a new file only this account can read, and gives the line that runs
/// it and then removes it. Nothing is installed by this.
pub fn stage(remote: &RemoteSession, installation: &Installation) -> Result<String> {
    let command = format!(
        "# arcnix:octoscode:stage\nsh -c {}",
        quote(&format!(
            "set -eu; umask 077; file=$(mktemp \"$HOME/.arcnix-octoscode.XXXXXX\"); printf %s {} > \"$file\"; printf %s \"$file\"",
            quote(&installation.script)
        ))
    );
    let output = remote.exec_without_input(&command)?;
    ensure!(
        output.exit_code == 0,
        "Cannot write the installation script: {}",
        output.stderr.trim()
    );
    run_line(&output.stdout).context("Invalid installation script path")
}

fn run_line(path: &str) -> Option<String> {
    let named = path
        .rsplit_once('/')
        .is_some_and(|(_, name)| name.starts_with(".arcnix-octoscode."));
    (named && valid_path(path) && path.len() < PATH_MAX_BYTES / 2)
        .then(|| format!("sh {0}; rm -f {0}", quote(path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::software::octoscode::Program;

    fn found(machine: &str, glibc: Option<(u32, u32)>) -> Found {
        Found {
            root: Some(false),
            system: "Linux".into(),
            machine: machine.into(),
            glibc,
            octoscode: None,
            octos: None,
        }
    }

    fn program() -> Option<Program> {
        Some(Program {
            path: "/usr/bin/x".into(),
            version: None,
        })
    }

    #[test]
    fn only_what_is_missing_and_what_can_run_here() {
        let new = Some((2, 39));
        let all = found("x86_64", new).installation().unwrap();
        assert!(all.octoscode && all.octos);
        let only = |octoscode, octos, glibc| {
            Found {
                octoscode,
                octos,
                ..found("aarch64", glibc)
            }
            .installation()
        };
        let octoscode = only(None, program(), Some((2, 35))).unwrap();
        assert!(octoscode.octoscode && !octoscode.octos);
        assert!(!octoscode.script.contains("octos-bundle"));
        let octos = only(program(), None, new).unwrap();
        assert!(!octos.octoscode && octos.octos);
        assert!(!octos.script.contains("octoscode-aarch64"));

        assert_eq!(only(program(), program(), new), Err(Refusal::Nothing));
        // Ubuntu 22.04 runs Octoscode's package, but not Octos's.
        assert_eq!(only(None, None, Some((2, 35))), Err(Refusal::Glibc));
        assert_eq!(only(None, program(), Some((2, 34))), Err(Refusal::Glibc));
        assert_eq!(only(None, None, None), Err(Refusal::Glibc), "musl");
        for machine in ["armv7l", "riscv64", ""] {
            assert_eq!(found(machine, new).installation(), Err(Refusal::Platform));
        }
        let mac = Found {
            system: "Darwin".into(),
            ..found("aarch64", new)
        };
        assert_eq!(mac.installation(), Err(Refusal::Platform));
    }

    /// The script downloads the two fixed packages for the machine, over HTTPS and from their
    /// publisher, and holds nothing that asks for more rights, keeps running or needs a key.
    #[test]
    fn the_script_is_fixed_and_modest() {
        for package in &PACKAGES {
            let script = found(package.machine, Some((2, 39)))
                .installation()
                .unwrap()
                .script;
            let addresses: Vec<&str> = script
                .split_whitespace()
                .filter(|word| word.contains("://"))
                .collect();
            assert_eq!(addresses.len(), 2);
            for address in addresses {
                assert!(address.starts_with("https://github.com/octos-org/octos"));
                assert!(address.contains(package.machine));
            }
            for digest in [package.octoscode, package.octos] {
                assert!(digest.len() == 64 && script.contains(digest));
            }
            let code: String = script
                .lines()
                .filter(|line| !line.starts_with('#'))
                .collect();
            for word in [
                "sudo",
                "systemctl",
                "profile",
                "API",
                "KEY",
                "nohup",
                "eval",
            ] {
                assert!(!code.contains(word), "{word}");
            }
        }
    }

    #[test]
    fn the_line_runs_the_file_it_was_given_and_removes_it() {
        assert_eq!(
            run_line("/home/a b/.arcnix-octoscode.x1").unwrap(),
            "sh '/home/a b/.arcnix-octoscode.x1'; rm -f '/home/a b/.arcnix-octoscode.x1'"
        );
        for path in [
            "",
            "/etc/passwd",
            ".arcnix-octoscode.x1",
            "/a\n/.arcnix-octoscode.x1",
        ] {
            assert!(run_line(path).is_none(), "{path:?}");
        }
    }

    /// The script run by a real shell, with stand-ins for the download and the digest: what it
    /// refuses, that a failure leaves nothing, and that it replaces nothing.
    #[cfg(unix)]
    #[test]
    fn a_failure_leaves_nothing_and_nothing_is_replaced() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let script = found("x86_64", Some((2, 39)))
            .installation()
            .unwrap()
            .script;
        let root = tempfile::tempdir().unwrap();
        let tools = root.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        let tool = |name: &str, text: &str| {
            let path = tools.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        tool("xz", "exit 0");
        tool("df", "echo Filesystem; echo 'disk 9 9 900000 1% /'");
        tool(
            "curl",
            "while [ $# -gt 1 ]; do [ \"$1\" = -o ] && echo data > \"$2\"; shift; done",
        );
        tool("sha256sum", "cat > /dev/null; [ -e \"$HOME/../good\" ]");
        // Unpacks stand-ins that say the right versions.
        tool(
            "tar",
            "case \"$1\" in -xzf) to=\"$4/octos\"; say='octos 2.0.3 (x)';;\n\
             *) mkdir \"$4/$6\" 2>/dev/null || mkdir -p \"$4/$(dirname \"$6\")\"; rm -rf \"$4/$6\"; to=\"$4/$6\"; say='octoscode 0.3.1 (x)';; esac\n\
             printf '#!/bin/sh\\necho \"%s\"\\n' \"$say\" > \"$to\"; chmod 755 \"$to\"",
        );
        let home = root.path().join("home of a");
        std::fs::create_dir(&home).unwrap();
        let run = || {
            let output = Command::new("/bin/sh")
                .args(["-c", &script])
                .env_clear()
                .env("HOME", &home)
                .env("PATH", format!("{}:/usr/bin:/bin", tools.display()))
                .output()
                .unwrap();
            (
                output.status.success(),
                String::from_utf8_lossy(&output.stdout).into_owned()
                    + &String::from_utf8_lossy(&output.stderr),
            )
        };
        let entries = || std::fs::read_dir(&home).unwrap().count();

        let (done, said) = run();
        assert!(!done && said.contains("not the expected file"), "{said}");
        assert_eq!(entries(), 0, "a wrong digest leaves nothing");

        std::fs::write(root.path().join("good"), "").unwrap();
        tool("df", "echo Filesystem; echo 'disk 9 9 5000 1% /'");
        let (done, said) = run();
        assert!(!done && said.contains("free space"), "{said}");
        assert_eq!(entries(), 0);

        tool("df", "echo Filesystem; echo 'disk 9 9 900000 1% /'");
        let (done, said) = run();
        assert!(done, "{said}");
        assert!(said.contains("Installed Octoscode 0.3.1 and Octos 2.0.3."));
        assert_eq!(
            entries(),
            2,
            "only .local and .octos: the work folder is gone"
        );
        assert!(home.join(".octos/bin/octos").is_file());

        let mine = home.join(".local/bin/octoscode");
        std::fs::write(&mine, "mine").unwrap();
        let (done, said) = run();
        assert!(!done && said.contains("already there"), "{said}");
        assert_eq!(std::fs::read_to_string(&mine).unwrap(), "mine");
        std::fs::remove_file(&mine).unwrap();
        let (done, said) = run();
        assert!(!done && said.contains("already has files"), "{said}");
        assert!(!mine.exists(), "one that is refused installs neither");
    }
}
