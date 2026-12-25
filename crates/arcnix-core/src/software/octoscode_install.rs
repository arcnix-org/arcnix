//! Installing Octoscode, and the Octos server it needs, for one account on a Linux server.
//!
//! The person reads the whole script first. Arcnix then puts it in a private file in the account's
//! home folder and types the line that runs it into a terminal; only the person starts it. It needs
//! no sudo, and nothing in it comes from a server's answer but which of the fixed packages apply.
//!
//! - The packages are fixed: these versions, from their publisher's releases, with these SHA-256
//!   digests. Nothing is unpacked or run before its digest matches.
//! - Everything is downloaded, checked and tried in a folder of its own first.
//! - Files are put in place as hard links, which the system refuses to make over anything that is
//!   there, whenever it appeared. If one can't be made, those that were are taken back, and only
//!   those: a file is removed only while it is still the very file this script made.
//! - The line that is typed runs the script only if it is still the one that was read, and ends
//!   with the script's own exit status.
use anyhow::{Context, Result, ensure};
use semver::Version;

use super::octoscode::{Found, PATH_MAX_BYTES, valid_path};
use crate::automation::remote_tasks::quote;
use crate::automation::script_bundles::hash;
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
work='' made='' complete=''
fail() { echo "Not installed: $*" >&2; exit 1; }

# Runs however the script ends, and keeps its exit status.
finish() {
    status=$?
    set +e
    trap '' HUP INT TERM
    if [ -n "$work" ]; then
        if [ -z "$complete" ]; then take_back; fi
        rm -rf "${work:?}"
    fi
    exit "$status"
}
# Removes what this script put in place: files that are still its own, and the folders it made if
# they are empty.
take_back() {
    for file in "$work/octos"/*; do
        name=${file##*/}
        if [ "$HOME/.octos/bin/$name" -ef "$file" ]; then rm -f "$HOME/.octos/bin/$name"; fi
    done
    if [ "$HOME/.local/bin/octoscode" -ef "$work/octoscode/octoscode" ]; then
        rm -f "$HOME/.local/bin/octoscode"
    fi
    case $made in *" .octos/bin "*) rmdir "$HOME/.octos/bin" ;; esac
    case $made in *" .octos "*) rmdir "$HOME/.octos" ;; esac
    case $made in *" .local/bin "*) rmdir "$HOME/.local/bin" ;; esac
    case $made in *" .local "*) rmdir "$HOME/.local" ;; esac
}
trap finish EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
work=$(mktemp -d "$HOME/.octoscode-install.XXXXXX")
mkdir "$work/octos" "$work/octoscode"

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
# Makes a folder in the home folder, unless it is there.
folder() {
    if [ ! -d "$HOME/$1" ]; then
        mkdir "$HOME/$1" || fail "$HOME/$1 cannot be made"
        made="$made $1 "
    fi
}
# Links each file of a folder into another. A link is never made over something that is there.
put() {
    for file in "$1"/*; do
        ln -T "$file" "$2/${file##*/}" || fail "$2/${file##*/} cannot be put in place. What was there is unchanged"
    done
}
# Whether nothing is where the programs go. Asked before downloading, and again after.
check_free() {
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
    let space = match (octoscode, octos) {
        (true, true) => OCTOSCODE_SPACE + OCTOS_SPACE,
        (true, false) => OCTOSCODE_SPACE,
        _ => OCTOS_SPACE,
    };
    let mut out = format!(
        "#!/bin/sh\n# Installs {what} for this account only. No sudo, no service, no change to a\n# shell profile, and nothing that is already there is replaced.\n{START}"
    );
    if octoscode {
        out += r#"    if [ -e "$HOME/.local/bin/octoscode" ] || [ -L "$HOME/.local/bin/octoscode" ]; then
        fail "$HOME/.local/bin/octoscode is already there"
    fi
"#;
    }
    if octos {
        out += r#"    if [ -n "$(ls -A "$HOME/.octos/bin" 2>/dev/null)" ]; then
        fail "$HOME/.octos/bin already has files"
    fi
"#;
    }
    out += "}\n\n# Before anything is downloaded.\ncheck_free\n";
    if octoscode {
        out += "command -v xz >/dev/null || fail \"xz is needed\"\n";
    }
    out += &format!(
        "free=$(df -Pk \"$HOME\" | awk 'NR == 2 {{ print $4 }}')\n[ \"$free\" -ge {space} ] || fail \"{space} KiB of free space is needed\"\n",
    );
    // Each is tried before either is put in place.
    if octos {
        out += &format!(
            r#"
# The Octos server and its tools.
fetch https://github.com/octos-org/octos/releases/download/v{OCTOS_VERSION}/octos-bundle-{target}.tar.gz \
    {} \
    "$work/octos.tar.gz"
tar -xzf "$work/octos.tar.gz" -C "$work/octos" --no-same-owner
"$work/octos/octos" --version | grep -F "octos {OCTOS_VERSION} " || fail "Octos does not run here"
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
tar -xJf "$work/octoscode.tar.xz" -C "$work/octoscode" --no-same-owner --strip-components=1 octoscode-{target}/octoscode
"$work/octoscode/octoscode" --version | grep -F "octoscode {OCTOSCODE_VERSION} " || fail "Octoscode does not run here"
"#,
            package.octoscode
        );
    }
    out += "\n# Put in place: all of it, or none. This takes a moment, and is not interrupted.\ntrap '' HUP INT TERM\ncheck_free\n";
    if octos {
        out += "folder .octos\nfolder .octos/bin\nput \"$work/octos\" \"$HOME/.octos/bin\"\n";
    }
    if octoscode {
        out += "folder .local\nfolder .local/bin\nput \"$work/octoscode\" \"$HOME/.local/bin\"\n";
    }
    out += &format!("complete=yes\necho \"Installed {what}.\"\n");
    out
}

/// Runs the script in the file `$1` if its SHA-256 digest is `$2`. The file is read once: what was
/// checked is what runs, whatever becomes of the file. It ends with the script's exit status.
const RUN: &str = r#"script=$(cat "$1"); if [ "$(printf "%s\n" "$script" | sha256sum)" != "$2  -" ]; then echo "Not installed: $1 is not the script you read, and was not run." >&2; exit 1; fi; rm -f "$1"; exec sh -c "$script""#;

/// Puts the reviewed script in a new file only this account can read, and gives the line that
/// checks the file, removes it and runs what was checked. Nothing is installed by this.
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
    run_line(&output.stdout, &installation.script).context("Invalid installation script path")
}

fn run_line(path: &str, script: &str) -> Option<String> {
    let named = path
        .rsplit_once('/')
        .is_some_and(|(_, name)| name.starts_with(".arcnix-octoscode."));
    (named && valid_path(path) && path.len() < PATH_MAX_BYTES / 2).then(|| {
        format!(
            "sh -c {} octoscode-install {} {}",
            quote(RUN),
            quote(path),
            hash(script.as_bytes())
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::software::octoscode::Program;

    fn found(machine: &str, glibc: Option<(u32, u32)>) -> Found {
        Found {
            root: Some(false),
            checked: false,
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
        assert!(all.script.contains(" -ge 700000 ]"));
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
        assert!(octoscode.script.contains(" -ge 100000 ]"));
        assert!(octoscode.octoscode && !octoscode.octos);
        assert!(!octoscode.script.contains("octos-bundle"));
        let octos = only(program(), None, new).unwrap();
        assert!(octos.script.contains(" -ge 600000 ]"));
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
    fn the_line_is_for_a_file_arcnix_named() {
        let line = run_line("/home/a b/.arcnix-octoscode.x1", "exit 0\n").unwrap();
        assert!(line.contains(" octoscode-install '/home/a b/.arcnix-octoscode.x1' "));
        assert!(!line.contains(char::is_control) && line.len() < 1000);
        for path in [
            "",
            "/etc/passwd",
            ".arcnix-octoscode.x1",
            "/a\n/.arcnix-octoscode.x1",
        ] {
            assert!(run_line(path, "exit 0\n").is_none(), "{path:?}");
        }
    }

    /// A home folder of its own, and stand-ins for what the script calls.
    #[cfg(unix)]
    struct Bench {
        root: tempfile::TempDir,
        home: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl Bench {
        /// Downloads and digests are good, and the packages say the right versions.
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let home = root.path().join("home of a");
            std::fs::create_dir(&home).unwrap();
            std::fs::create_dir(root.path().join("tools")).unwrap();
            let bench = Self { root, home };
            bench.tool("xz", "exit 0");
            bench.space(900_000);
            bench.download("");
            bench.tool("sha256sum", "cat > /dev/null");
            bench.link("");
            bench.tool(
                "tar",
                "case \"$1\" in\n\
                 -xzf) say='octos 2.0.3 (x)'; to=\"$4/octos\"; echo data > \"$4/clock\";;\n\
                 *) say='octoscode 0.3.1 (x)'; to=\"$4/octoscode\";;\n\
                 esac\n\
                 printf '#!/bin/sh\\necho \"%s\"\\n' \"$say\" > \"$to\"; chmod 755 \"$to\"",
            );
            bench
        }
        fn tool(&self, name: &str, text: &str) {
            use std::os::unix::fs::PermissionsExt;
            let path = self.root.path().join("tools").join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        fn space(&self, free: u32) {
            self.tool(
                "df",
                &format!("echo Filesystem; echo 'disk 9 9 {free} 1% /'"),
            );
        }
        /// `then` happens during each download.
        fn download(&self, then: &str) {
            self.tool(
                "curl",
                &format!("while [ $# -gt 1 ]; do [ \"$1\" = -o ] && echo data > \"$2\"; shift; done\n{then}"),
            );
        }
        /// `first` happens right before each link is made, by the real `ln`. macOS has no `-T`.
        fn link(&self, first: &str) {
            let real = if cfg!(target_os = "linux") {
                "PATH=/usr/bin:/bin exec ln \"$@\""
            } else {
                "[ ! -d \"$3\" ] && exec /bin/ln \"$2\" \"$3\""
            };
            self.tool("ln", &format!("{first}\n{real}"));
        }
        fn shell(&self, command: &str) -> (Option<i32>, String) {
            let tools = self.root.path().join("tools");
            // The `sh` of Debian and Ubuntu servers, where this computer has it.
            let dash = std::path::Path::new("/bin/dash");
            let sh = if dash.exists() {
                "/bin/dash"
            } else {
                "/bin/sh"
            };
            let output = std::process::Command::new(sh)
                .args(["-c", command])
                .env_clear()
                .env("HOME", &self.home)
                .env("PATH", format!("{}:/usr/bin:/bin", tools.display()))
                .output()
                .unwrap();
            let said = [output.stdout, output.stderr].concat();
            (output.status.code(), String::from_utf8(said).unwrap())
        }
        fn install(&self) -> (Option<i32>, String) {
            self.shell(
                &found("x86_64", Some((2, 39)))
                    .installation()
                    .unwrap()
                    .script,
            )
        }
        fn put(&self, path: &str, text: &str) {
            let path = self.home.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        fn read(&self, path: &str) -> String {
            std::fs::read_to_string(self.home.join(path)).unwrap()
        }
        /// Every file and folder in the home folder.
        fn all(&self) -> Vec<String> {
            let (_, said) = self.shell("cd \"$HOME\" && find . -mindepth 1 | LC_ALL=C sort");
            said.lines().map(str::to_owned).collect()
        }
    }

    #[cfg(unix)]
    #[test]
    fn it_installs_all_or_leaves_nothing() {
        let bench = Bench::new();
        bench.tool("sha256sum", "cat > /dev/null; exit 1");
        let (code, said) = bench.install();
        assert_eq!(code, Some(1));
        assert!(said.contains("not the expected file"), "{said}");
        assert!(bench.all().is_empty(), "a wrong digest");
        bench.tool("sha256sum", "cat > /dev/null");

        bench.download("kill -TERM $PPID");
        assert_eq!(bench.install().0, Some(143), "its own status when ended");
        assert!(bench.all().is_empty(), "ended while downloading");
        bench.download("");

        bench.space(5000);
        let (code, said) = bench.install();
        assert!(code == Some(1) && said.contains("free space"), "{said}");
        assert!(bench.all().is_empty());
        bench.space(900_000);

        let (code, said) = bench.install();
        assert_eq!(code, Some(0), "{said}");
        assert!(said.contains("Installed Octoscode 0.3.1 and Octos 2.0.3."));
        let installed = [
            "./.local",
            "./.local/bin",
            "./.local/bin/octoscode",
            "./.octos",
            "./.octos/bin",
            "./.octos/bin/clock",
            "./.octos/bin/octos",
        ];
        assert_eq!(bench.all(), installed);
        let (code, said) = bench.install();
        assert!(code == Some(1) && said.contains("already there"), "{said}");
        assert_eq!(bench.all(), installed, "a second run changes nothing");
    }

    /// A file that appears while downloading, or in the last moment before it would be written
    /// over, stays as it is, and nothing is installed.
    #[cfg(unix)]
    #[test]
    fn a_file_that_appears_meanwhile_is_never_replaced() {
        for (path, folder) in [
            (".local/bin/octoscode", ".local/bin"),
            (".octos/bin/octos", ".octos/bin"),
        ] {
            let appears =
                format!("{{ mkdir -p \"$HOME/{folder}\"; echo mine > \"$HOME/{path}\"; }}");
            for last_moment in [false, true] {
                let bench = Bench::new();
                if last_moment {
                    // As its own link is about to be made, after every check.
                    bench.link(&format!("[ \"$3\" != \"$HOME/{path}\" ] || {appears}"));
                } else {
                    bench.download(&appears);
                }
                let (code, said) = bench.install();
                assert_eq!(code, Some(1), "{said}");
                assert_eq!(bench.read(path), "mine\n", "last moment: {last_moment}");
                let top = folder.split('/').next().unwrap();
                let left = [top, folder, path].map(|left| format!("./{left}"));
                assert_eq!(bench.all(), left, "last moment: {last_moment}");
            }
        }
        // A link that points nowhere is not written through.
        let bench = Bench::new();
        std::fs::create_dir_all(bench.home.join(".local/bin")).unwrap();
        std::os::unix::fs::symlink("../../away", bench.home.join(".local/bin/octoscode")).unwrap();
        assert_eq!(bench.install().0, Some(1));
        assert!(!bench.home.join("away").exists());
    }

    /// Octos is taken back when Octoscode can't be put in place. What was there, and what someone
    /// else added or replaced meanwhile, is not.
    #[cfg(unix)]
    #[test]
    fn a_partial_installation_is_taken_back_and_nothing_else() {
        let bench = Bench::new();
        bench.put(".local", "a file, not a folder");
        let (code, said) = bench.install();
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains("/.local cannot be made"), "{said}");
        assert_eq!(bench.all(), ["./.local"]);

        let bench = Bench::new();
        bench.put(".octos/profiles/mine.json", "mine");
        std::fs::create_dir(bench.home.join(".octos/bin")).unwrap();
        bench.link(
            "case \"$3\" in */octoscode)\n\
             echo theirs > \"$HOME/.octos/bin/theirs\"\n\
             echo theirs > \"$HOME/new\"; mv -f \"$HOME/new\" \"$HOME/.octos/bin/clock\"\n\
             echo mine > \"$3\";;\n\
             esac",
        );
        let (code, said) = bench.install();
        assert_eq!(code, Some(1), "{said}");
        let left = [
            "./.local",
            "./.local/bin",
            "./.local/bin/octoscode",
            "./.octos",
            "./.octos/bin",
            "./.octos/bin/clock",
            "./.octos/bin/theirs",
            "./.octos/profiles",
            "./.octos/profiles/mine.json",
        ];
        assert_eq!(bench.all(), left);
        assert_eq!(bench.read(".octos/bin/clock"), "theirs\n");
        assert_eq!(bench.read(".local/bin/octoscode"), "mine\n");
    }

    /// The staged line runs only the script that was read, once, and ends as it ends.
    #[cfg(unix)]
    #[test]
    fn the_line_runs_only_the_script_that_was_read() {
        let bench = Bench::new();
        // The real digest here.
        bench.tool(
            "sha256sum",
            if cfg!(target_os = "macos") {
                "exec /usr/bin/shasum -a 256 \"$@\""
            } else {
                "PATH=/usr/bin:/bin exec sha256sum \"$@\""
            },
        );
        let name = ".arcnix-octoscode.x1";
        let script = "echo \"it's 100% run\" >> \"$HOME/ran\"\nexit 17\n";
        let path = bench.home.join(name);
        let line = run_line(path.to_str().unwrap(), script).unwrap();

        for changed in [
            "",
            "exit 17\n",
            &script.replace("17", "18"),
            &format!("{script}echo\n"),
        ] {
            bench.put(name, changed);
            let (code, said) = bench.shell(&line);
            assert_eq!(code, Some(1), "{said}");
            assert!(said.contains("is not the script you read"), "{said}");
            assert_eq!(
                bench.all(),
                [format!("./{name}")],
                "not run, and left to look at"
            );
        }
        bench.put(name, script);
        assert_eq!(bench.shell(&line).0, Some(17), "the script's own status");
        assert_eq!(bench.all(), ["./ran"], "the script file is gone");
        assert_eq!(bench.read("ran"), "it's 100% run\n", "run once");
        assert_eq!(bench.shell(&line).0, Some(1), "and not again");
    }
}
