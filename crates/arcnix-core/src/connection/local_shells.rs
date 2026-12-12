//! Shells installed on this computer that a local terminal can start.
//!
//! The list is read on demand from fixed places: `$SHELL` and `/etc/shells` on
//! macOS and Linux, the inbox and standard install locations on Windows. A
//! terminal starts a shell by its id, and only when the id is found here, so a
//! saved preference never names a program directly.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WindowsProfile {
    Powershell,
    Pwsh,
    Cmd,
    GitBash,
}

impl WindowsProfile {
    pub fn id(self) -> &'static str {
        match self {
            Self::Powershell => "powershell",
            Self::Pwsh => "pwsh",
            Self::Cmd => "cmd",
            Self::GitBash => "git-bash",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "powershell" => Some(Self::Powershell),
            "pwsh" => Some(Self::Pwsh),
            "cmd" => Some(Self::Cmd),
            "git-bash" => Some(Self::GitBash),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Powershell => "Windows PowerShell",
            Self::Pwsh => "PowerShell 7",
            Self::Cmd => "Command Prompt",
            Self::GitBash => "Git Bash",
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Powershell | Self::Pwsh => &["-NoLogo"],
            Self::Cmd => &[],
            Self::GitBash => &["--login", "-i"],
        }
    }
}

// Run as the SSH account so per-user installs and PATH are scoped to the server.
const WINDOWS_PROFILE_LOCATIONS: &str = include_str!("windows_terminal_profiles.ps1");

pub fn remote_windows_profiles(
    remote: &crate::connection::remote::RemoteSession,
) -> Result<Vec<WindowsProfile>> {
    crate::connection::host::powershell_json(
        remote,
        &format!("{WINDOWS_PROFILE_LOCATIONS}\n$result = @($profiles.Keys)"),
        "terminal profile detection",
    )
}

pub(crate) fn remote_windows_profile_command(
    profile: WindowsProfile,
    directory: Option<&str>,
) -> Result<String> {
    let directory = if let Some(directory) = directory {
        crate::connection::terminal::validate_directory(directory)?;
        // SFTP exposes Windows drive paths with a leading slash.
        let path = if directory.as_bytes().get(2) == Some(&b':') {
            &directory[1..]
        } else {
            directory
        };
        format!(
            "Set-Location -LiteralPath ({}) -ErrorAction Stop\n",
            crate::connection::host::powershell_literal(path)
        )
    } else {
        String::new()
    };
    let environment = if profile == WindowsProfile::GitBash {
        "$env:CHERE_INVOKING = '1'"
    } else {
        ""
    };
    let id = profile.id();
    let args = profile.args().join(" ");
    let script = format!(
        "{WINDOWS_PROFILE_LOCATIONS}\n$program = $profiles['{id}']\n\
         if (!$program) {{ throw 'Terminal profile is unavailable' }}\n\
         {directory}{environment}\n& $program {args}\nexit $LASTEXITCODE"
    );
    let command = crate::connection::host::powershell_command(&script);
    ensure!(
        command.len() < 8191,
        "Windows terminal command exceeds the shell limit"
    );
    Ok(command)
}

/// The longest shell id a terminal tab may save. Unix ids are absolute paths.
pub const ID_LIMIT: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shell {
    /// Stable identifier saved with terminal tabs: a fixed name on Windows,
    /// the path listed in `/etc/shells` (or `$SHELL`) elsewhere.
    pub id: String,
    /// Display name, such as `PowerShell 7` or `zsh`.
    pub name: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Extra environment for this shell only.
    pub env: Vec<(String, String)>,
    /// The shell a local terminal starts when no shell was chosen.
    pub default: bool,
}

pub fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty() && id.len() <= ID_LIMIT && !id.chars().any(char::is_control),
        "Invalid shell"
    );
    Ok(())
}

/// The shells found on this computer, the default one first.
pub fn discover() -> Vec<Shell> {
    #[cfg(windows)]
    {
        windows_shells(&WindowsLocations::current(), |path| path.is_file())
    }
    #[cfg(unix)]
    {
        unique(installed(), |path| path.canonicalize().ok())
    }
}

/// Every usable `$SHELL` and `/etc/shells` entry, duplicates included.
#[cfg(unix)]
fn installed() -> Vec<Shell> {
    let login = std::env::var_os("SHELL")
        .filter(|shell| !shell.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            // Without $SHELL, a default tab starts the account's shell from
            // the password database, so mark that one as the default.
            let user = std::env::var("USER")
                .or_else(|_| std::env::var("LOGNAME"))
                .ok()?;
            passwd_shell(&std::fs::read_to_string("/etc/passwd").ok()?, &user)
        });
    let listed = std::fs::read_to_string("/etc/shells").unwrap_or_default();
    unix_candidates(login.as_deref(), &listed, executable)
}

/// The login shell `/etc/passwd` lists for `user`.
#[cfg_attr(not(unix), allow(dead_code))]
fn passwd_shell(passwd: &str, user: &str) -> Option<PathBuf> {
    passwd.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        (fields.len() == 7 && fields[0] == user && fields[6].starts_with('/'))
            .then(|| PathBuf::from(fields[6]))
    })
}

/// The installed shell with this id. On macOS and Linux this also finds an
/// entry the list hides as a duplicate, so a saved choice keeps working when
/// another entry for the same file moves ahead of it (for example after `chsh`).
pub fn find(id: &str) -> Result<Shell> {
    validate_id(id)?;
    #[cfg(windows)]
    let shells = discover();
    #[cfg(unix)]
    let shells = installed();
    shells
        .into_iter()
        .find(|shell| shell.id == id)
        .with_context(|| format!("The shell {id} is no longer available on this computer."))
}

#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Login-capable shells take `-l`, so macOS `path_helper` and the user's
/// profile run as they do in a terminal app.
#[cfg_attr(not(unix), allow(dead_code))]
fn unix_login_args(name: &str) -> Vec<String> {
    match name {
        "bash" | "zsh" | "fish" | "ksh" | "mksh" | "oksh" | "sh" | "dash" | "yash" | "tcsh"
        | "csh" | "nu" => vec!["-l".to_owned()],
        "pwsh" | "pwsh-preview" => vec!["-Login".to_owned()],
        _ => Vec::new(),
    }
}

/// Programs listed in `/etc/shells` that don't give an interactive prompt.
#[cfg_attr(not(unix), allow(dead_code))]
fn interactive(name: &str) -> bool {
    !name.contains("nologin")
        && !matches!(
            name,
            "false" | "true" | "git-shell" | "rbash" | "screen" | "tmux" | "byobu" | "sync"
        )
}

#[cfg_attr(not(unix), allow(dead_code))]
fn unix_candidates(
    login: Option<&Path>,
    listed: &str,
    usable: impl Fn(&Path) -> bool,
) -> Vec<Shell> {
    let listed = listed
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty())
        .map(Path::new);
    let mut shells = Vec::new();
    for (index, path) in login.into_iter().chain(listed).enumerate() {
        let Some(id) = path.to_str() else {
            continue;
        };
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !path.is_absolute() || validate_id(id).is_err() || !interactive(name) || !usable(path) {
            continue;
        }
        shells.push(Shell {
            id: id.to_owned(),
            name: name.to_owned(),
            program: path.to_path_buf(),
            args: unix_login_args(name),
            env: Vec::new(),
            default: index == 0 && login.is_some(),
        });
    }
    shells
}

/// One entry per file, in the place of the first (the login shell, if
/// usable). When several entries name one file, as `/bin/sh` and `/bin/bash`
/// do where `sh` links to bash, the entry named like the file itself is kept,
/// so the list says `bash` and starts it as bash.
#[cfg_attr(not(unix), allow(dead_code))]
fn unique(candidates: Vec<Shell>, identity: impl Fn(&Path) -> Option<PathBuf>) -> Vec<Shell> {
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut shells: Vec<Shell> = Vec::new();
    for shell in candidates {
        let same = identity(&shell.program).unwrap_or_else(|| shell.program.clone());
        let named_like = |entry: &Shell| same.file_name() == entry.program.file_name();
        match seen.iter().position(|path| *path == same) {
            None => {
                seen.push(same);
                shells.push(shell);
            }
            Some(index) if !named_like(&shells[index]) && named_like(&shell) => {
                let default = shells[index].default;
                shells[index] = Shell { default, ..shell };
            }
            Some(_) => {}
        }
    }
    if !shells.iter().any(|shell| shell.default)
        && let Some(first) = shells.first_mut()
    {
        first.default = true;
    }
    shells
}

/// Where Windows keeps the shells Arcnix looks for.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Default)]
struct WindowsLocations {
    system_root: Option<PathBuf>,
    /// `ProgramW6432` first, then `ProgramFiles` and `ProgramFiles(x86)`, so
    /// 64-bit installs win over 32-bit ones.
    program_files: Vec<PathBuf>,
    local_app_data: Option<PathBuf>,
    path: Vec<PathBuf>,
}

#[cfg(windows)]
impl WindowsLocations {
    fn current() -> Self {
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
        let mut program_files = Vec::new();
        for name in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(path) = var(name)
                && !program_files.contains(&path)
            {
                program_files.push(path);
            }
        }
        Self {
            system_root: var("SystemRoot"),
            program_files,
            local_app_data: var("LOCALAPPDATA"),
            path: std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect(),
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn windows_shells(locations: &WindowsLocations, exists: impl Fn(&Path) -> bool) -> Vec<Shell> {
    let first = |candidates: Vec<PathBuf>| {
        candidates
            .into_iter()
            .find(|path| path.is_absolute() && exists(path))
    };
    let system = |relative: &str| {
        locations
            .system_root
            .iter()
            .map(|root| root.join("System32").join(relative))
            .collect::<Vec<_>>()
    };
    let installed = |relative: &[&str]| {
        locations
            .program_files
            .iter()
            .map(|root| {
                relative
                    .iter()
                    .fold(root.clone(), |path, part| path.join(part))
            })
            .collect::<Vec<_>>()
    };
    let shell = |profile: WindowsProfile, program: PathBuf| Shell {
        id: profile.id().to_owned(),
        name: profile.name().to_owned(),
        program,
        args: profile.args().iter().map(|arg| (*arg).to_owned()).collect(),
        env: Vec::new(),
        default: false,
    };
    let mut shells = Vec::new();
    if let Some(program) = first(system(r"WindowsPowerShell\v1.0\powershell.exe")) {
        shells.push(shell(WindowsProfile::Powershell, program));
    }
    let mut pwsh = installed(&["PowerShell", "7", "pwsh.exe"]);
    pwsh.extend(
        locations
            .path
            .iter()
            .map(|directory| directory.join("pwsh.exe")),
    );
    if let Some(program) = first(pwsh) {
        shells.push(shell(WindowsProfile::Pwsh, program));
    }
    if let Some(program) = first(system("cmd.exe")) {
        shells.push(shell(WindowsProfile::Cmd, program));
    }
    let mut git = installed(&["Git", "bin", "bash.exe"]);
    git.extend(locations.local_app_data.iter().map(|root| {
        root.join("Programs")
            .join("Git")
            .join("bin")
            .join("bash.exe")
    }));
    if let Some(program) = first(git) {
        let mut bash = shell(WindowsProfile::GitBash, program);
        // Git's profile changes to the home folder unless this is set.
        bash.env.push(("CHERE_INVOKING".to_owned(), "1".to_owned()));
        shells.push(bash);
    }
    // The terminal's own fallback order: inbox PowerShell, then PowerShell 7.
    if let Some(default) = shells
        .iter_mut()
        .find(|shell| shell.id == "powershell" || shell.id == "pwsh")
    {
        default.default = true;
    }
    shells
}

#[cfg(test)]
mod passwd_tests {
    use super::*;

    #[test]
    fn passwd_shell_reads_the_named_account() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\n\
                      # comment\n\
                      deploy:x:1000:1000:Deploy,,,:/home/deploy:/usr/bin/zsh\n\
                      broken:x:1001\n";
        assert_eq!(
            passwd_shell(passwd, "deploy"),
            Some(PathBuf::from("/usr/bin/zsh"))
        );
        assert_eq!(
            passwd_shell(passwd, "root"),
            Some(PathBuf::from("/bin/bash"))
        );
        assert_eq!(passwd_shell(passwd, "broken"), None);
        assert_eq!(passwd_shell(passwd, "missing"), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(shells: &[Shell]) -> Vec<&str> {
        shells.iter().map(|shell| shell.id.as_str()).collect()
    }

    /// An absolute root on the platform running the tests.
    fn root() -> &'static Path {
        Path::new(if cfg!(windows) { r"C:\w" } else { "/w" })
    }

    #[cfg(unix)]
    #[test]
    fn unix_lists_login_shell_first_and_skips_duplicates_and_unusable_entries() {
        let listed = "# List of acceptable shells\n/bin/sh\n/bin/bash\n/usr/bin/bash\n\
                      /bin/zsh # comment\n/usr/sbin/nologin\n/bin/false\nrelative/fish\n\
                      /missing/fish\n/usr/bin/git-shell\n/bin/rbash\n/usr/bin/screen\n\n";
        let usable = |path: &Path| path.to_str() != Some("/missing/fish");
        let identity = |path: &Path| match path.to_str() {
            Some("/usr/bin/bash") => Some(PathBuf::from("/bin/bash")),
            Some("/usr/bin/zsh") => Some(PathBuf::from("/bin/zsh")),
            _ => Some(path.to_path_buf()),
        };
        let candidates = unix_candidates(Some(Path::new("/usr/bin/zsh")), listed, usable);
        assert_eq!(
            ids(&candidates),
            [
                "/usr/bin/zsh",
                "/bin/sh",
                "/bin/bash",
                "/usr/bin/bash",
                "/bin/zsh"
            ],
            "saved ids still resolve to entries the list hides as duplicates"
        );
        let shells = unique(candidates, identity);
        assert_eq!(ids(&shells), ["/usr/bin/zsh", "/bin/sh", "/bin/bash"]);
        assert!(shells[0].default);
        assert!(shells[1..].iter().all(|shell| !shell.default));
        assert_eq!(shells[0].name, "zsh");
        assert_eq!(shells[0].args, ["-l"]);
    }

    #[cfg(unix)]
    #[test]
    fn unix_lists_a_linked_shell_under_its_real_name() {
        // Fedora: /bin/sh links to bash and is listed first.
        let shells = unique(
            unix_candidates(None, "/bin/sh\n/bin/bash\n/bin/zsh\n", |_| true),
            |path| match path.to_str() {
                Some("/bin/sh" | "/bin/bash") => Some(PathBuf::from("/usr/bin/bash")),
                _ => Some(path.to_path_buf()),
            },
        );
        assert_eq!(ids(&shells), ["/bin/bash", "/bin/zsh"]);
        assert_eq!(shells[0].name, "bash");
        assert!(shells[0].default);
    }

    #[cfg(unix)]
    #[test]
    fn unix_without_a_usable_login_shell_defaults_to_the_first_listed() {
        let shells = unique(
            unix_candidates(
                Some(Path::new("/opt/gone/zsh")),
                "/bin/bash\n/usr/local/bin/elvish\n",
                |path| path.starts_with("/bin") || path.starts_with("/usr"),
            ),
            |path| Some(path.to_path_buf()),
        );
        assert_eq!(ids(&shells), ["/bin/bash", "/usr/local/bin/elvish"]);
        assert!(shells[0].default);
        assert!(
            shells[1].args.is_empty(),
            "unknown shells get no login flag"
        );
    }

    #[test]
    fn windows_finds_installed_shells_in_standard_locations() {
        let root = root();
        let locations = WindowsLocations {
            system_root: Some(root.join("Windows")),
            program_files: vec![root.join("Program Files")],
            local_app_data: Some(root.join("Users").join("me").join("AppData").join("Local")),
            path: vec![PathBuf::from("relative"), root.join("tools")],
        };
        let present = [
            root.join("Windows")
                .join("System32")
                .join(r"WindowsPowerShell\v1.0\powershell.exe"),
            root.join("Windows").join("System32").join("cmd.exe"),
            root.join("tools").join("pwsh.exe"),
            root.join("Users")
                .join("me")
                .join("AppData")
                .join("Local")
                .join("Programs")
                .join("Git")
                .join("bin")
                .join("bash.exe"),
        ];
        let shells = windows_shells(&locations, |path| present.iter().any(|p| p == path));
        assert_eq!(ids(&shells), ["powershell", "pwsh", "cmd", "git-bash"]);
        assert!(shells[0].default);
        assert_eq!(shells[1].program, root.join("tools").join("pwsh.exe"));
        assert_eq!(
            shells[3].env,
            [("CHERE_INVOKING".to_owned(), "1".to_owned())]
        );
        assert_eq!(shells[3].args, ["--login", "-i"]);
    }

    #[test]
    fn windows_prefers_the_standard_powershell_7_and_defaults_to_it_without_inbox_powershell() {
        let root = root();
        let standard = root
            .join("Program Files")
            .join("PowerShell")
            .join("7")
            .join("pwsh.exe");
        let locations = WindowsLocations {
            system_root: Some(root.join("Windows")),
            program_files: vec![root.join("Program Files")],
            path: vec![root.join("tools")],
            ..Default::default()
        };
        let present = [standard.clone(), root.join("tools").join("pwsh.exe")];
        let shells = windows_shells(&locations, |path| present.iter().any(|p| p == path));
        assert_eq!(ids(&shells), ["pwsh"]);
        assert_eq!(shells[0].program, standard);
        assert!(shells[0].default);
    }

    #[test]
    fn shell_ids_are_bounded_and_printable() {
        assert!(validate_id("pwsh").is_ok());
        assert!(validate_id("/bin/zsh").is_ok());
        assert!(validate_id("").is_err());
        assert!(validate_id("a\nb").is_err());
        assert!(validate_id(&"a".repeat(ID_LIMIT + 1)).is_err());
    }
}
