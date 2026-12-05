//! Shells installed on this computer that a local terminal can start.
//!
//! The list is read on demand from fixed places: `$SHELL` and `/etc/shells` on
//! macOS and Linux, the inbox and standard install locations on Windows. A
//! terminal starts a shell by its id, and only when the id is found here, so a
//! saved preference never names a program directly.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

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
        let login = std::env::var_os("SHELL").map(PathBuf::from);
        let listed = std::fs::read_to_string("/etc/shells").unwrap_or_default();
        unix_shells(login.as_deref(), &listed, executable, |path| {
            path.canonicalize().ok()
        })
    }
}

/// The installed shell with this id.
pub fn find(id: &str) -> Result<Shell> {
    validate_id(id)?;
    discover()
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
fn unix_login_args(name: &str) -> Vec<String> {
    match name {
        "bash" | "zsh" | "fish" | "ksh" | "mksh" | "oksh" | "sh" | "dash" | "yash" | "tcsh"
        | "csh" | "nu" => vec!["-l".to_owned()],
        "pwsh" | "pwsh-preview" => vec!["-Login".to_owned()],
        _ => Vec::new(),
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
fn unix_shells(
    login: Option<&Path>,
    listed: &str,
    usable: impl Fn(&Path) -> bool,
    identity: impl Fn(&Path) -> Option<PathBuf>,
) -> Vec<Shell> {
    let listed = listed
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty())
        .map(Path::new);
    let mut seen = Vec::new();
    let mut shells = Vec::new();
    for (index, path) in login.into_iter().chain(listed).enumerate() {
        let Some(id) = path.to_str() else {
            continue;
        };
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !path.is_absolute()
            || validate_id(id).is_err()
            || name.contains("nologin")
            || matches!(name, "false" | "true")
            || !usable(path)
        {
            continue;
        }
        let same = identity(path).unwrap_or_else(|| path.to_path_buf());
        if seen.contains(&same) {
            continue;
        }
        seen.push(same);
        shells.push(Shell {
            id: id.to_owned(),
            name: name.to_owned(),
            program: path.to_path_buf(),
            args: unix_login_args(name),
            env: Vec::new(),
            default: index == 0 && login.is_some(),
        });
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
    /// `ProgramW6432` first, then `ProgramFiles`, so 64-bit installs win.
    program_files: Vec<PathBuf>,
    local_app_data: Option<PathBuf>,
    path: Vec<PathBuf>,
}

#[cfg(windows)]
impl WindowsLocations {
    fn current() -> Self {
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
        let mut program_files = Vec::new();
        for name in ["ProgramW6432", "ProgramFiles"] {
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
    let shell = |id: &str, name: &str, program: PathBuf, args: &[&str]| Shell {
        id: id.to_owned(),
        name: name.to_owned(),
        program,
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        env: Vec::new(),
        default: false,
    };
    let mut shells = Vec::new();
    if let Some(program) = first(system(r"WindowsPowerShell\v1.0\powershell.exe")) {
        shells.push(shell(
            "powershell",
            "Windows PowerShell",
            program,
            &["-NoLogo"],
        ));
    }
    let mut pwsh = installed(&["PowerShell", "7", "pwsh.exe"]);
    pwsh.extend(
        locations
            .path
            .iter()
            .map(|directory| directory.join("pwsh.exe")),
    );
    if let Some(program) = first(pwsh) {
        shells.push(shell("pwsh", "PowerShell 7", program, &["-NoLogo"]));
    }
    if let Some(program) = first(system("cmd.exe")) {
        shells.push(shell("cmd", "Command Prompt", program, &[]));
    }
    let mut git = installed(&["Git", "bin", "bash.exe"]);
    git.extend(locations.local_app_data.iter().map(|root| {
        root.join("Programs")
            .join("Git")
            .join("bin")
            .join("bash.exe")
    }));
    if let Some(program) = first(git) {
        let mut bash = shell("git-bash", "Git Bash", program, &["--login", "-i"]);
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
                      /missing/fish\n\n";
        let usable = |path: &Path| path.to_str() != Some("/missing/fish");
        let identity = |path: &Path| match path.to_str() {
            Some("/usr/bin/bash") => Some(PathBuf::from("/bin/bash")),
            Some("/usr/bin/zsh") => Some(PathBuf::from("/bin/zsh")),
            _ => Some(path.to_path_buf()),
        };
        let shells = unix_shells(Some(Path::new("/usr/bin/zsh")), listed, usable, identity);
        assert_eq!(ids(&shells), ["/usr/bin/zsh", "/bin/sh", "/bin/bash"]);
        assert!(shells[0].default);
        assert!(shells[1..].iter().all(|shell| !shell.default));
        assert_eq!(shells[0].name, "zsh");
        assert_eq!(shells[0].args, ["-l"]);
    }

    #[cfg(unix)]
    #[test]
    fn unix_without_a_usable_login_shell_defaults_to_the_first_listed() {
        let shells = unix_shells(
            Some(Path::new("/opt/gone/zsh")),
            "/bin/bash\n/usr/local/bin/elvish\n",
            |path| path.starts_with("/bin") || path.starts_with("/usr"),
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
