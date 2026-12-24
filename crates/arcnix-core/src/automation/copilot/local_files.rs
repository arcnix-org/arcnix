//! Which files of a local place the copilot never gets, and how it reads the others (Octos M3b).
//!
//! **Never read** ([`Guard`], [`never_read`]). A local place is where the person lives, and where
//! Arcnix keeps its own files, so the list is longer than a server's
//! ([`super::server_tools::excluded`], which it includes): Arcnix's own folders, whatever is in
//! them; keychains and password stores; browser profiles; mail and messages; and the usual files
//! of cloud, Git, package and database credentials. It is matched without regard to case and
//! wherever a home folder is, also a Windows one below `/mnt/c`. It is a list of known places, not
//! a promise that nothing else holds a secret: everything read is redacted, and shown to the
//! person before any of it is sent.
//!
//! **By the opened file's own name.** A path has many spellings: macOS ignores case in it, mounts
//! the same folder twice (`/System/Volumes/Data`), and links lead anywhere. `realpath` keeps some
//! of these. So the file is opened first, without following a link in its last part, and the
//! system is asked what the opened file is called (`mac::opened`). Only a file whose real name
//! is the path asked for, and is not on the list, is read, and it is read from that same open file.
//!
//! **One name only.** A hard link gives a file a second name that is as real as its first, and the
//! system does not tell the others. So a file with more than one is not read: another could be on
//! the list. It must still have one after the read.
use std::path::Path;

use super::server_tools;

/// Folders and files below any folder, as the last parts of their path, in lower case.
const PRIVATE: &[&str] = &[
    // Arcnix's own, wherever its home is: settings, conversations, the journal, the runtime.
    ".arcnix",
    ".octos",
    "application support/arcnix",
    "library/caches/arcnix",
    "library/logs/arcnix",
    ".config/arcnix",
    ".cache/arcnix",
    ".local/share/arcnix",
    ".local/state/arcnix",
    "appdata/local/arcnix",
    "appdata/roaming/arcnix",
    // Keychains, keyrings and password managers.
    "library/keychains",
    "library/group containers/2bua8c4s2c.com.1password",
    ".gnupg",
    ".password-store",
    ".local/share/keyrings",
    ".local/share/kwalletd",
    ".config/1password",
    "application support/1password",
    "application support/bitwarden",
    ".config/bitwarden",
    "appdata/roaming/bitwarden",
    "appdata/local/1password",
    "appdata/local/microsoft/credentials",
    "appdata/local/microsoft/vault",
    "appdata/roaming/microsoft/credentials",
    "appdata/roaming/microsoft/vault",
    "appdata/roaming/microsoft/protect",
    "appdata/roaming/microsoft/crypto",
    // Browsers.
    "library/safari",
    "library/cookies",
    "library/httpstorages",
    "library/webkit",
    "library/containers/com.apple.safari",
    "application support/google/chrome",
    "application support/chromium",
    "application support/bravesoftware",
    "application support/microsoft edge",
    "application support/firefox",
    "application support/arc",
    "application support/vivaldi",
    "application support/com.operasoftware.opera",
    ".mozilla",
    ".config/google-chrome",
    ".config/chromium",
    ".config/bravesoftware",
    ".config/microsoft-edge",
    ".config/vivaldi",
    ".config/opera",
    "snap/firefox",
    "snap/chromium",
    "appdata/local/google/chrome",
    "appdata/local/chromium",
    "appdata/local/bravesoftware",
    "appdata/local/microsoft/edge",
    "appdata/local/mozilla",
    "appdata/local/vivaldi",
    "appdata/roaming/mozilla",
    "appdata/roaming/opera software",
    // Mail and messages.
    "library/mail",
    "library/messages",
    ".thunderbird",
    "library/thunderbird",
    "appdata/roaming/thunderbird",
    // Cloud, Git, container, package and database credentials.
    ".aws",
    ".azure",
    ".oci",
    ".kube",
    ".config/gcloud",
    "appdata/roaming/gcloud",
    ".config/gh",
    "appdata/roaming/github cli",
    ".config/glab-cli",
    ".config/hub",
    ".config/doctl",
    ".config/rclone",
    ".config/op",
    ".config/git/credentials",
    ".docker/config.json",
    ".terraform.d/credentials.tfrc.json",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".claude/.credentials.json",
    ".codex/auth.json",
    ".git-credentials",
    ".netrc",
    "_netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    "appdata/roaming/postgresql/pgpass.conf",
    ".my.cnf",
    ".mylogin.cnf",
    ".vault-token",
    // Windows' own secrets, seen from WSL.
    "windows/system32/config",
];

/// The same from the root of the file system: devices, other programs' memory and environment, and
/// the system's own accounts.
const PRIVATE_ROOTS: &[&str] = &[
    "dev",
    "proc",
    ".vol",
    "private/etc/master.passwd",
    "private/var/db/dslocal",
    "etc/master.passwd",
    "var/db/dslocal",
    "private/etc/ssl/private",
];

/// `path` in the form paths are compared in: its parts in lower case, without the second place
/// macOS mounts its data volume at, and without the dots and spaces at a part's end, which Windows
/// ignores.
///
/// Every path of a Unix place starts with a slash, and a backslash in one is a character like any
/// other. What starts otherwise is a Windows path.
fn parts(path: &str) -> Vec<String> {
    let windows = (!path.starts_with('/')).then(|| from_windows(path));
    let path = windows.as_deref().unwrap_or(path);
    let parts: Vec<String> = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .map(|part| {
            let lower = part.to_lowercase();
            match lower.trim_end_matches(['.', ' ']) {
                "" => lower,
                trimmed => trimmed.to_owned(),
            }
        })
        .collect();
    match parts.as_slice() {
        [system, volumes, data, rest @ ..]
            if system == "system" && volumes == "volumes" && data == "data" =>
        {
            rest.to_vec()
        }
        _ => parts,
    }
}

/// A Windows path with slashes, without the prefix of one given in full: `\\?\C:\` or
/// `\\?\UNC\`.
fn from_windows(path: &str) -> String {
    let path = path.replace('\\', "/");
    match path.strip_prefix("//?/") {
        Some(full) => match full.strip_prefix("UNC/") {
            Some(share) => format!("//{share}"),
            None => full.to_owned(),
        },
        None => path,
    }
}

/// A part Windows may read as a longer name's short form (`APPDAT~1`): what it stands for cannot be
/// told from the path.
fn short_form(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or_default();
    stem.rsplit_once('~').is_some_and(|(name, number)| {
        !name.is_empty()
            && name.len() <= 6
            && !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
    })
}

/// Whether `path` is on the list every local place has. Arcnix's own folders that are not where
/// they usually are only [`Guard::never_read`] knows.
pub fn never_read(path: &str) -> bool {
    let parts = parts(path);
    let is = |list: &str, at: &[String]| {
        let mut wanted = list.split('/');
        let mut at = at.iter();
        wanted.all(|part| at.next().is_some_and(|found| found == part))
    };
    let last = parts.last().map(String::as_str).unwrap_or_default();
    server_tools::excluded(path)
        || server_tools::excluded(&format!("/{}", parts.join("/")))
        || PRIVATE_ROOTS.iter().any(|root| is(root, &parts))
        || (0..parts.len()).any(|at| PRIVATE.iter().any(|list| is(list, &parts[at..])))
        || parts.iter().any(|part| short_form(part))
        || [".keychain", ".keychain-db", ".kdbx", ".kdb"]
            .iter()
            .any(|extension| last.ends_with(extension))
}

/// Why a file with hard links is not read.
pub const OTHER_NAMES: &str = "This file has more than one name (hard links), and Arcnix cannot tell whether another is private, so it does not read or send it.";

/// The never-read list of one local place: the one every place has, and where this Arcnix keeps
/// its own files.
#[derive(Clone, Debug, Default)]
pub struct Guard {
    own: Vec<Vec<String>>,
    /// Folders on Windows drives, by the drive's letter and the folders on it. A distribution sees
    /// the drives in a folder of its own choice, `/mnt` unless told otherwise.
    drives: Vec<Vec<String>>,
}

impl Guard {
    /// `own` are folders and files, by their paths in that place.
    pub fn new<P: AsRef<Path>>(own: impl IntoIterator<Item = P>) -> Self {
        let mut guard = Self::default();
        for path in own {
            let path = path.as_ref();
            guard.add(&path.to_string_lossy());
            // Also by its real name, when a link leads to it.
            #[cfg(target_os = "macos")]
            if let Some(real) = mac::real(path) {
                guard.add(&real);
            }
        }
        guard
    }

    fn add(&mut self, path: &str) {
        let parts = parts(path);
        if !parts.is_empty() && !self.own.contains(&parts) {
            self.own.push(parts);
        }
    }

    /// This computer's, with the configuration at `config`, the folder of its data and its log.
    pub fn this_computer<P: AsRef<Path>>(own: impl IntoIterator<Item = P>) -> Self {
        let mut all: Vec<_> = own.into_iter().map(|p| p.as_ref().to_owned()).collect();
        all.extend(crate::config::paths::own_dirs());
        Self::new(all)
    }

    /// The WSL distribution `name`'s. `own` are Windows paths: on a drive, or in the distribution.
    pub fn distribution<P: AsRef<Path>>(name: &str, own: impl IntoIterator<Item = P>) -> Self {
        let mut guard = Self::default();
        let given = own.into_iter().map(|path| path.as_ref().to_owned());
        for path in given.chain(crate::config::paths::own_dirs()) {
            guard.add_windows(name, &path.to_string_lossy());
        }
        guard
    }

    fn add_windows(&mut self, name: &str, path: &str) {
        let path = path.replace('\\', "/");
        // A path given in full, as \\?\C:\ or \\?\UNC\.
        let path = match path.strip_prefix("//?/") {
            Some(full) => full
                .strip_prefix("UNC/")
                .map_or_else(|| full.to_owned(), |share| format!("//{share}")),
            None => path,
        };
        if let Some(share) = path.strip_prefix("//") {
            let mut share = share.splitn(3, '/');
            let host = share.next().unwrap_or_default().to_ascii_lowercase();
            let of_wsl = matches!(host.as_str(), "wsl.localhost" | "wsl$");
            let this = share
                .next()
                .is_some_and(|found| found.eq_ignore_ascii_case(name));
            if of_wsl && this {
                self.add(share.next().unwrap_or_default());
            }
            return;
        }
        if let Some((drive, rest)) = path.split_once(":/")
            && drive.len() == 1
        {
            let found = parts(&format!("{drive}/{rest}"));
            if found.len() > 1 && !self.drives.contains(&found) {
                self.drives.push(found);
            }
        }
    }

    pub fn never_read(&self, path: &str) -> bool {
        let parts = parts(path);
        never_read(path)
            || self.own.iter().any(|own| parts.starts_with(own))
            || (0..parts.len()).any(|at| self.drives.iter().any(|own| parts[at..].starts_with(own)))
    }
}

#[cfg(target_os = "macos")]
pub use mac::{attachment_file, attachment_path};
#[cfg(target_os = "macos")]
pub(super) use mac::{list, read};

#[cfg(target_os = "macos")]
mod mac {
    use std::fs::{File, Metadata, OpenOptions};
    use std::io::Read;
    use std::os::macos::fs::MetadataExt as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::path::Path;

    use anyhow::{Context, Result, bail, ensure};
    use sha2::{Digest, Sha256};

    use super::super::server_tools::Unsent;
    use super::Guard;
    use crate::config::model::FileEntry;
    use crate::connection::remote::DirectoryListing;
    use crate::files::text_files::Version;

    /// A file whose content is only in iCloud (`SF_DATALESS`): opening it for its content would
    /// download it.
    const DATALESS: u32 = 0x4000_0000;

    /// What the system calls the file or folder `path` leads to.
    pub fn real(path: &Path) -> Option<String> {
        name(&File::open(path).ok()?).ok()
    }

    fn name(file: &File) -> Result<String> {
        rustix::fs::getpath(file)?
            .into_string()
            .context("The path is not text")
    }

    /// Opens `path` and holds it to the policy: the path asked for before anything is opened, and
    /// the opened file's own name before anything is read.
    fn opened(guard: &Guard, path: &str, folder: bool) -> Result<Result<File, Unsent>> {
        if guard.never_read(path) {
            return Ok(Err(Unsent::NeverSent));
        }
        let kind = if folder { libc::O_DIRECTORY } else { 0 };
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | kind)
            .open(path);
        let file = match file {
            // For a folder, the system says that a link is not one.
            Err(error)
                if error.raw_os_error() == Some(libc::ELOOP)
                    || std::fs::symlink_metadata(path).is_ok_and(|found| found.is_symlink()) =>
            {
                return Ok(Err(Unsent::Link));
            }
            file => file?,
        };
        let real = name(&file)?;
        Ok(if guard.never_read(&real) {
            Err(Unsent::NeverSent)
        } else if real != path && real != path.trim_end_matches('/') {
            Err(Unsent::Link)
        } else if !folder && other_names(&file.metadata()?) {
            Err(Unsent::OtherNames)
        } else {
            Ok(file)
        })
    }

    /// Whether a file has hard links. A folder's count is that of its subfolders.
    fn other_names(metadata: &Metadata) -> bool {
        !metadata.is_dir() && metadata.nlink() > 1
    }

    /// Whether Ask Copilot may send the file at `path`, without reading it.
    pub fn attachment_path(guard: &Guard, path: &str) -> Result<Result<(), Unsent>> {
        Ok(opened(guard, path, false)?.map(|_| ()))
    }

    /// The bytes of the file at `path`, at most `limit`, for Ask Copilot.
    pub fn attachment_file(
        guard: &Guard,
        path: &str,
        limit: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<Result<Vec<u8>, Unsent>> {
        Ok(read(guard, path, limit, active)?.map(|(bytes, _)| bytes))
    }

    fn version(metadata: &Metadata, bytes: &[u8]) -> Version {
        Version {
            hash: Sha256::digest(bytes).into(),
            size: metadata.len(),
            modified: u64::try_from(metadata.mtime()).ok(),
            mode: metadata.mode() & 0o7777,
            uid: Some(metadata.uid()),
            gid: Some(metadata.gid()),
        }
    }

    /// The whole file at `path` and the version it was read at.
    pub fn read(
        guard: &Guard,
        path: &str,
        limit: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<Result<(Vec<u8>, Version), Unsent>> {
        let mut file = match opened(guard, path, false)? {
            Ok(file) => file,
            Err(unsent) => return Ok(Err(unsent)),
        };
        let before = file.metadata()?;
        ensure!(before.is_file(), "This is not a regular file.");
        ensure!(
            before.st_flags() & DATALESS == 0,
            "This file is only in iCloud. Download it in Finder first."
        );
        ensure!(before.len() <= limit as u64, "The file is too large.");
        let mut bytes = Vec::new();
        let mut chunk = vec![0; 256 * 1024];
        loop {
            ensure!(active(), "The read is no longer wanted.");
            let read = file.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..read]);
            ensure!(bytes.len() <= limit, "The file is too large.");
        }
        let after = file.metadata()?;
        let state = |m: &Metadata| {
            (
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        };
        // A link made meanwhile changes the time of the last status change too.
        if state(&before) != state(&after) || after.len() != bytes.len() as u64 {
            bail!("The file changed while it was read.");
        }
        if other_names(&after) {
            return Ok(Err(Unsent::OtherNames));
        }
        let version = version(&after, &bytes);
        Ok(Ok((bytes, version)))
    }

    /// The entries of the folder at `path`, and whether they are all of them: at most `limit` bytes
    /// of names.
    pub fn list(
        guard: &Guard,
        path: &str,
        limit: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<Result<(DirectoryListing, bool), Unsent>> {
        use rustix::fs::{AtFlags, Dir, FileType, statat};
        let folder = match opened(guard, path, true)? {
            Ok(folder) => folder,
            Err(unsent) => return Ok(Err(unsent)),
        };
        let mut listing = DirectoryListing {
            path: path.to_owned(),
            entries: Vec::new(),
            skipped_unsupported: 0,
        };
        let mut size = 0;
        for entry in Dir::read_from(&folder)? {
            ensure!(active(), "The read is no longer wanted.");
            let entry = entry?;
            let raw = entry.file_name();
            if matches!(raw.to_bytes(), b"." | b"..") {
                continue;
            }
            size += raw.to_bytes().len() + 64;
            if size > limit {
                return Ok(Ok((listing, false)));
            }
            let (Ok(name), Ok(stat)) = (
                raw.to_str(),
                statat(&folder, raw, AtFlags::SYMLINK_NOFOLLOW),
            ) else {
                listing.skipped_unsupported += 1;
                continue;
            };
            let kind = FileType::from_raw_mode(stat.st_mode);
            listing.entries.push(FileEntry {
                hidden_attribute: false,
                name: name.to_owned(),
                path: format!("{}/{name}", path.trim_end_matches('/')),
                is_dir: kind == FileType::Directory,
                is_symlink: kind == FileType::Symlink,
                size: u64::try_from(stat.st_size).unwrap_or(0),
                modified: u64::try_from(stat.st_mtime).ok(),
                permissions: Some(u32::from(stat.st_mode)),
            });
        }
        Ok(Ok((listing, true)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every private place is matched below any home, in any case, and on the data volume's second
    /// mount; ordinary neighbours are not.
    #[test]
    fn private_places_are_never_read() {
        for path in [
            "/Users/alice/Library/Application Support/Arcnix/config.json",
            "/Users/alice/Library/Application Support/Arcnix/apps/octos/journal.sqlite",
            "/Users/alice/Library/Caches/Arcnix/media/x",
            "/Users/alice/.arcnix/desktop.json",
            "/Users/alice/Library/Keychains/login.keychain-db",
            "/Users/alice/library/KEYCHAINS",
            "/System/Volumes/Data/Users/alice/Library/Keychains/login.keychain-db",
            "/Library/Keychains/System.keychain",
            "/Users/alice/Backup/old.keychain",
            "/Users/alice/Library/Application Support/Google/Chrome/Default/Cookies",
            "/Users/alice/Library/Safari/History.db",
            "/Users/alice/.aws/credentials",
            "/Users/alice/.config/gcloud/application_default_credentials.json",
            "/Users/alice/.config/gh/hosts.yml",
            "/Users/alice/.kube/config",
            "/Users/alice/.docker/config.json",
            "/Users/alice/.netrc",
            "/Users/alice/src/app/.npmrc",
            "/Users/alice/.git-credentials",
            "/Users/alice/.SSH/config",
            "/Users/alice/.ssh/id_ed25519",
            "/Users/alice/key/ID_RSA",
            "/private/var/db/dslocal/nodes/Default/users/alice.plist",
            "/dev/fd/3",
            "/.vol/16777231/320801",
            "/proc/self/environ",
            "/home/alice/.local/share/keyrings/login.keyring",
            "/home/alice/.config/google-chrome/Default/Login Data",
            "/mnt/c/Users/Alice/AppData/Roaming/Arcnix/config.json",
            "/mnt/c/Users/Alice/AppData/Local/Microsoft/Edge/User Data/Default/Cookies",
            "/mnt/c/users/alice/appdata/roaming/microsoft/protect/x",
            "/mnt/c/Users/Alice/AppData. /Local/Google/Chrome",
            "/mnt/c/Users/Alice/APPDAT~1/Roaming/x",
            "/mnt/c/Windows/System32/config/SAM",
        ] {
            assert!(never_read(path), "{path}");
        }
        for path in [
            "/",
            "/Users/alice",
            "/Users/alice/Library/Application Support/Arcnix Notes/a.txt",
            "/Users/alice/Library/Logs/DiagnosticReports/x.ips",
            "/Users/alice/Documents/aws/credentials-howto.md",
            "/Users/alice/src/arcnix/README.md",
            "/Users/alice/src/app/.docker/compose.yml",
            "/Users/alice/notes~",
            "/Users/alice/file~backup.txt",
            "/private/etc/hosts",
            "/home/alice/.config/nvim/init.lua",
            "/mnt/c/Users/Alice/Documents/a.txt",
            "/home/alice/dev/proc/notes.txt",
        ] {
            assert!(!never_read(path), "{path}");
        }
    }

    /// Arcnix's own files are found where this one keeps them, and neighbours are left alone.
    #[test]
    fn arcnixs_own_folders_follow_it() {
        let guard =
            Guard::this_computer(["/Volumes/Stick/Portable", "/Users/alice/logs/arcnix.log"]);
        for path in [
            "/Volumes/Stick/Portable",
            "/Volumes/Stick/portable/apps/octos/x",
            "/Users/alice/logs/arcnix.log",
        ] {
            assert!(guard.never_read(path), "{path}");
        }
        for path in ["/Volumes/Stick/Portable 2/x", "/Users/alice/logs/other.log"] {
            assert!(!guard.never_read(path), "{path}");
        }
        for own in crate::config::paths::own_dirs() {
            let inside = own.join("some/file");
            assert!(guard.never_read(&inside.to_string_lossy()), "{own:?}");
        }
    }

    /// In a distribution, Arcnix's own Windows folders are found wherever the drives are mounted.
    #[test]
    fn arcnixs_windows_folders_are_guarded_inside_a_distribution() {
        let own = [
            r"D:\Tools\Portable",
            r"\\?\E:\Logs\arcnix.log",
            r"\\wsl.localhost\Ubuntu\home\alice\portable",
            r"\\wsl$\Debian\srv\portable",
        ];
        let guard = Guard::distribution("Ubuntu", own);
        for path in [
            "/mnt/d/Tools/Portable/config.json",
            "/mnt/d/tools/PORTABLE",
            "/d/Tools/Portable/x",
            "/media/win/d/Tools/Portable/x",
            "/mnt/e/Logs/arcnix.log",
            "/home/alice/portable/config.json",
        ] {
            assert!(guard.never_read(path), "{path}");
        }
        for path in [
            "/mnt/d/Tools/Other",
            "/mnt/c/Tools/Portable",
            "/home/alice/tools/portable",
            "/srv/portable/x",
        ] {
            assert!(!guard.never_read(path), "{path}");
        }
    }

    /// A Windows path is matched as one, however it is written. A backslash in a Unix path is part
    /// of a name.
    #[test]
    fn windows_paths_are_matched_as_windows_reads_them() {
        let guard = Guard::new([r"D:\Tools\Portable", r"\\?\E:\Logs\arcnix.log"]);
        for path in [
            r"D:\Tools\Portable\config.json",
            r"d:\tools\PORTABLE",
            r"D:\Tools\Portable. \config.json",
            r"\\?\D:\Tools\Portable\config.json",
            r"D:/Tools\Portable/some/file",
            r"E:\logs\ARCNIX.log",
            r"C:\Users\Alice\AppData\Roaming\Arcnix\config.json",
            r"C:\Users\Alice\.ssh\id_ed25519",
            r"C:\Users\Alice\APPDAT~1\x",
            r"\\server\home\alice\.aws\credentials",
        ] {
            assert!(guard.never_read(path), "{path}");
        }
        for path in [
            r"D:\Tools\Portable 2\x",
            r"C:\Tools\Portable\x",
            r"C:\Users\Alice\Documents\a.txt",
            r"/home/alice/D:\Tools\Portable",
            r"/home/alice/a\.aws\b",
        ] {
            assert!(!guard.never_read(path), "{path}");
        }
    }

    #[cfg(target_os = "macos")]
    mod mac {
        use std::fs;
        use std::os::unix::fs::symlink;

        use super::super::*;
        use crate::automation::copilot::server_tools::Unsent;

        const ON: &dyn Fn() -> bool = &|| true;

        /// A folder by its real name, and a guard whose own folder is `own` in it.
        fn place() -> (tempfile::TempDir, String, Guard) {
            let root = tempfile::tempdir().unwrap();
            let real = super::super::mac::real(root.path()).unwrap();
            for folder in ["own", "docs", "Library/Keychains"] {
                fs::create_dir_all(format!("{real}/{folder}")).unwrap();
            }
            fs::write(format!("{real}/own/journal"), "private").unwrap();
            fs::write(format!("{real}/Library/Keychains/note"), "private").unwrap();
            fs::write(format!("{real}/docs/notes.txt"), "one\ntwo\n").unwrap();
            let guard = Guard::new([format!("{real}/own")]);
            (root, real, guard)
        }

        /// The file's bytes come with a version, and only by the file's own name.
        #[test]
        fn a_file_is_read_by_its_own_name() {
            let (root, real, guard) = place();
            let path = format!("{real}/docs/notes.txt");
            let (bytes, version) = read(&guard, &path, 100, ON).unwrap().unwrap();
            assert_eq!(bytes, b"one\ntwo\n");
            assert_eq!(version.size, 8);
            assert!(version.modified.is_some() && version.uid.is_some());
            assert_eq!(attachment_file(&guard, &path, 100, ON).unwrap(), Ok(bytes));
            assert_eq!(attachment_path(&guard, &path).unwrap(), Ok(()));

            symlink(&path, format!("{real}/docs/link")).unwrap();
            symlink(format!("{real}/docs"), format!("{real}/folder")).unwrap();
            let unreal = root.path().join("docs/notes.txt");
            for other in [
                format!("{real}/docs/link"),
                format!("{real}/folder/notes.txt"),
                format!("{real}/DOCS/notes.txt"),
                format!("{real}/docs/../docs/notes.txt"),
                // /var is a link to /private/var.
                unreal.to_string_lossy().into_owned(),
            ] {
                if other == path {
                    continue;
                }
                let refused = read(&guard, &other, 100, ON).unwrap();
                assert_eq!(refused.unwrap_err(), Unsent::Link, "{other}");
            }
        }

        /// However a private file is reached, by a link, another case or another name of its
        /// volume, it is refused as what it is, and so is listing its folder.
        #[test]
        fn a_private_file_is_refused_however_it_is_reached() {
            let (_root, real, guard) = place();
            symlink(format!("{real}/own"), format!("{real}/docs/a")).unwrap();
            symlink(format!("{real}/Library"), format!("{real}/docs/b")).unwrap();
            for path in [
                format!("{real}/own/journal"),
                format!("{real}/OWN/journal"),
                format!("{real}/docs/a/journal"),
                format!("{real}/docs/../own/journal"),
                format!("/System/Volumes/Data{real}/own/journal"),
                format!("{real}/docs/b/Keychains/note"),
                // The Kelvin sign is the letter K to the file system.
                format!("{real}/Library/\u{212a}eychains/note"),
            ] {
                let refused = read(&guard, &path, 100, ON).unwrap();
                assert_eq!(refused.unwrap_err(), Unsent::NeverSent, "{path}");
                assert_eq!(
                    attachment_path(&guard, &path).unwrap(),
                    Err(Unsent::NeverSent)
                );
                let folder = path.rsplit_once('/').unwrap().0;
                let refused = list(&guard, folder, 10_000, ON).unwrap();
                // A link itself is refused as one, wherever it leads.
                let link = folder.ends_with("/docs/a");
                let expected = if link {
                    Unsent::Link
                } else {
                    Unsent::NeverSent
                };
                assert_eq!(refused.unwrap_err(), expected, "{folder}");
            }
        }

        /// A hard link is as real a name as the first, so neither its own name nor the list gives
        /// it away: a file with two is refused by both, for reads and for Ask Copilot, and read
        /// again once it has one.
        #[test]
        fn a_private_file_is_not_read_by_another_of_its_names() {
            let (_root, real, guard) = place();
            for private in ["own/journal", "Library/Keychains/note"] {
                let other = format!("{real}/docs/other.txt");
                fs::hard_link(format!("{real}/{private}"), &other).unwrap();
                assert!(!guard.never_read(&other), "an ordinary name");
                let refused = read(&guard, &other, 100, ON).unwrap();
                assert_eq!(refused.unwrap_err(), Unsent::OtherNames, "{private}");
                assert_eq!(
                    attachment_file(&guard, &other, 100, ON).unwrap(),
                    Err(Unsent::OtherNames)
                );
                assert_eq!(
                    attachment_path(&guard, &other).unwrap(),
                    Err(Unsent::OtherNames)
                );
                fs::remove_file(&other).unwrap();
            }
            // Also between two ordinary names, as which others there are is not known.
            let notes = format!("{real}/docs/notes.txt");
            let second = format!("{real}/docs/second.txt");
            fs::hard_link(&notes, &second).unwrap();
            for path in [&notes, &second] {
                let refused = read(&guard, path, 100, ON).unwrap();
                assert_eq!(refused.unwrap_err(), Unsent::OtherNames, "{path}");
            }
            fs::remove_file(&second).unwrap();
            assert!(read(&guard, &notes, 100, ON).unwrap().is_ok());
        }

        /// A second name given to the file while it is read stops the read too.
        #[test]
        fn a_file_linked_while_it_is_read_is_refused() {
            let (_root, real, guard) = place();
            let path = format!("{real}/docs/notes.txt");
            let second = format!("{real}/docs/second.txt");
            let link = || {
                let _ = fs::hard_link(&path, &second);
                true
            };
            let refused = read(&guard, &path, 100, &link);
            assert!(!matches!(refused, Ok(Ok(_))));
            assert!(fs::exists(&second).unwrap(), "linked during the read");
        }

        /// What is not an ordinary file, is too large or no longer wanted is not read, and a pipe
        /// does not make the read wait.
        #[test]
        fn only_an_ordinary_file_within_the_limit_is_read() {
            let (_root, real, guard) = place();
            let path = format!("{real}/docs/notes.txt");
            assert!(read(&guard, &path, 7, ON).is_err(), "too large");
            assert!(read(&guard, &path, 100, &|| false).is_err(), "stopped");
            assert!(read(&guard, &format!("{real}/docs"), 100, ON).is_err());
            assert!(read(&guard, &format!("{real}/docs/none"), 100, ON).is_err());
            let pipe = format!("{real}/docs/pipe");
            let made = std::process::Command::new("/usr/bin/mkfifo")
                .arg(&pipe)
                .status();
            assert!(made.unwrap().success());
            assert!(read(&guard, &pipe, 100, ON).is_err(), "a pipe");
        }

        /// A folder's entries say what they are, links included, and say when some are missing.
        #[test]
        fn a_folder_lists_its_entries_within_the_limit() {
            let (_root, real, guard) = place();
            symlink("/private/etc/hosts", format!("{real}/link")).unwrap();
            let (listing, complete) = list(&guard, &real, 10_000, ON).unwrap().unwrap();
            assert!(complete);
            let mut found: Vec<_> = listing
                .entries
                .iter()
                .map(|e| (e.name.as_str(), e.is_dir, e.is_symlink))
                .collect();
            found.sort_unstable();
            assert_eq!(
                found,
                [
                    ("Library", true, false),
                    ("docs", true, false),
                    ("link", false, true),
                    ("own", true, false)
                ]
            );
            let (some, complete) = list(&guard, &real, 150, ON).unwrap().unwrap();
            assert!(!complete && some.entries.len() < 4);
            assert!(list(&guard, &real, 10_000, &|| false).is_err());
        }
    }
}
