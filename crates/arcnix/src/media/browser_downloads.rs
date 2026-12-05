//! Staging, filename sanitization, and persistence for built-in browser downloads.
use std::cell::{Cell, RefCell};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

const MAX_STEM_BYTES: usize = 180;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FinishedDownload {
    pub name: String,
    pub path: PathBuf,
    pub success: bool,
}

impl FinishedDownload {
    pub fn message(&self) -> String {
        if !self.success {
            return format!("Could not save {}", self.name);
        }
        let folder = self
            .path
            .parent()
            .map(|parent| match file_name(parent) {
                name if name.is_empty() => parent.display().to_string(),
                name => name,
            })
            .unwrap_or_default();
        format!("Saved “{}” to “{folder}”", file_name(&self.path))
    }
}

pub(crate) const REVEAL_LABEL: &str = if cfg!(windows) {
    "Show in File Explorer"
} else {
    "Open download folder"
};

pub(crate) fn reveal(download: &FinishedDownload) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut command = std::process::Command::new("explorer.exe");
        if download.success && download.path.exists() {
            command.raw_arg(format!("/select,\"{}\"", download.path.display()));
        } else if let Some(folder) = download.path.parent() {
            command.arg(folder);
        } else {
            return;
        }
        let _ = command.spawn();
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(folder) = download.path.parent() {
            let _ = std::process::Command::new("xdg-open").arg(folder).spawn();
        }
    }
}

pub(crate) fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub(crate) fn downloads_folder() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(override_dir) = std::env::var_os("ARCNIX_TEST_DOWNLOAD_DIR")
        && !override_dir.is_empty()
    {
        return Some(PathBuf::from(override_dir));
    }
    #[cfg(windows)]
    if let Some(folder) =
        directories::UserDirs::new().and_then(|dirs| dirs.download_dir().map(Path::to_path_buf))
    {
        return Some(folder);
    }
    #[cfg(target_os = "linux")]
    if let Some(folder) = gtk::glib::user_special_dir(gtk::glib::UserDirectory::Downloads)
        .filter(|dir| std::env::home_dir().as_deref() != Some(dir.as_path()))
    {
        return Some(folder);
    }
    std::env::home_dir().map(|home| home.join("Downloads"))
}

fn split_archive_extension(name: &str) -> (&str, &str) {
    let lower = name.to_ascii_lowercase();
    for compound in [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst"] {
        if lower.ends_with(compound) && name.len() > compound.len() {
            return name.split_at(name.len() - compound.len());
        }
    }
    match name.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty()
                && !ext.is_empty()
                && ext.len() <= 32
                && ext.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') =>
        {
            name.split_at(stem.len())
        }
        _ => (name, ""),
    }
}

fn is_windows_device_name(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or(stem).trim_end_matches(' ');
    let upper = base.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || matches!(
            upper
                .strip_prefix("COM")
                .or_else(|| upper.strip_prefix("LPT")),
            Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        )
}

pub(crate) fn sanitize_filename(suggested: &Path) -> String {
    let raw = suggested
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let mapped: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = mapped.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        return "download".to_owned();
    }
    let (raw_stem, ext) = split_archive_extension(trimmed);
    let raw_stem = raw_stem.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    let mut stem = if raw_stem.is_empty() {
        "download".to_owned()
    } else if is_windows_device_name(raw_stem) {
        format!("_{raw_stem}")
    } else {
        raw_stem.to_owned()
    };
    if stem.len() > MAX_STEM_BYTES {
        stem.truncate(stem.floor_char_boundary(MAX_STEM_BYTES));
        let clean = stem.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
        stem = if clean.is_empty() {
            "download".to_owned()
        } else {
            clean.to_owned()
        };
    }
    format!("{stem}{ext}")
}

fn candidate_name(name: &str, counter: u32) -> String {
    if counter == 0 {
        return name.to_owned();
    }
    let (stem, ext) = split_archive_extension(name);
    format!("{stem} ({counter}){ext}")
}

fn copy_into(from: &Path, folder: &Path) -> io::Result<tempfile::NamedTempFile> {
    let mut tmp = tempfile::NamedTempFile::new_in(folder)?;
    io::copy(&mut std::fs::File::open(from)?, tmp.as_file_mut())?;
    Ok(tmp)
}

pub(crate) fn keep_in_folder(staged: &Path, name: &str, folder: &Path) -> io::Result<PathBuf> {
    std::fs::create_dir_all(folder)?;
    let mut try_link = true;
    let mut copied: Option<tempfile::NamedTempFile> = None;
    for counter in 0..10_000 {
        let target = folder.join(candidate_name(name, counter));
        if target.symlink_metadata().is_ok() {
            continue;
        }
        if try_link {
            match std::fs::hard_link(staged, &target) {
                Ok(()) => {
                    let _ = std::fs::remove_file(staged);
                    return Ok(target);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => try_link = false,
            }
        }
        let tmp = match copied.take() {
            Some(file) => file,
            None => copy_into(staged, folder)?,
        };
        match tmp.persist_noclobber(&target) {
            Ok(_) => return Ok(target),
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
                copied = Some(err.file);
            }
            Err(err) => return Err(err.error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "Too many duplicate files in Downloads",
    ))
}

struct Staged {
    folder: tempfile::TempDir,
    path: PathBuf,
    name: String,
    target_dir: Option<PathBuf>,
}

impl Staged {
    fn new(suggested: &Path, target_dir: Option<PathBuf>) -> Option<Self> {
        let name = sanitize_filename(suggested);
        let mut builder = tempfile::Builder::new();
        builder.prefix(".arcnix-download-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let folder = target_dir
            .as_deref()
            .and_then(|dir| std::fs::create_dir_all(dir).ok().map(|()| dir))
            .and_then(|dir| builder.tempdir_in(dir).ok())
            .or_else(|| builder.tempdir().ok())?;
        let path = folder.path().join(&name);
        Some(Self {
            folder,
            path,
            name,
            target_dir,
        })
    }

    fn save(self) -> FinishedDownload {
        let saved = self
            .target_dir
            .as_deref()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
            .and_then(|folder| keep_in_folder(&self.path, &self.name, folder));
        match saved {
            Ok(path) => FinishedDownload {
                name: file_name(&path),
                path,
                success: true,
            },
            Err(_) => {
                let _ = self.folder.keep();
                FinishedDownload {
                    name: self.name,
                    path: self.path,
                    success: false,
                }
            }
        }
    }
}

struct PendingEntry {
    id: u64,
    url: String,
    staged: Staged,
}

#[derive(Clone, Default)]
pub(crate) struct PendingDownloads {
    next_id: Rc<Cell<u64>>,
    entries: Rc<RefCell<Vec<PendingEntry>>>,
}

impl PendingDownloads {
    pub fn begin(&self, url: String, destination: &mut PathBuf) -> Result<(u64, String), String> {
        self.begin_in(url, destination, downloads_folder())
    }

    fn begin_in(
        &self,
        url: String,
        destination: &mut PathBuf,
        target_dir: Option<PathBuf>,
    ) -> Result<(u64, String), String> {
        let fallback_name = sanitize_filename(destination);
        let Some(staged) = Staged::new(destination, target_dir) else {
            return Err(fallback_name);
        };
        let id = self.next_id.get().wrapping_add(1);
        self.next_id.set(id);
        let name = staged.name.clone();
        *destination = staged.path.clone();
        self.entries
            .borrow_mut()
            .push(PendingEntry { id, url, staged });
        Ok((id, name))
    }

    pub fn complete(
        &self,
        url: &str,
        reported: Option<&Path>,
        success: bool,
        on_finished: impl FnOnce(u64, FinishedDownload) + Send + 'static,
    ) {
        let entry = {
            let mut entries = self.entries.borrow_mut();
            let index = match reported {
                Some(path) => entries.iter().position(|item| item.staged.path == path),
                None => entries.iter().position(|item| item.url == url),
            };
            index.map(|index| entries.remove(index))
        };
        let Some(entry) = entry else {
            return;
        };
        if !success {
            let name = entry.staged.name.clone();
            drop(entry.staged);
            on_finished(
                entry.id,
                FinishedDownload {
                    name,
                    path: PathBuf::new(),
                    success: false,
                },
            );
            return;
        }
        std::thread::spawn(move || {
            let result = entry.staged.save();
            on_finished(entry.id, result);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_untrusted_download_names_and_preserves_archive_extensions() {
        assert_eq!(
            sanitize_filename(Path::new("/tmp/OpenJDK21U-jdk_21.0.13.tar.gz")),
            "OpenJDK21U-jdk_21.0.13.tar.gz"
        );
        assert_eq!(sanitize_filename(Path::new("..")), "download");
        assert_eq!(sanitize_filename(Path::new("...")), "download");
        assert_eq!(sanitize_filename(Path::new(".env.example")), "env.example");
        assert_eq!(sanitize_filename(Path::new("CON.txt")), "_CON.txt");
        assert_eq!(sanitize_filename(Path::new("nul.tar.gz")), "_nul.tar.gz");
        assert_eq!(sanitize_filename(Path::new("com1")), "_com1");
        assert_eq!(
            sanitize_filename(Path::new("report:2026*12?.csv.")),
            "report_2026_12_.csv"
        );
        let long = format!("{}.tar.gz", "汉".repeat(100));
        let sanitized = sanitize_filename(Path::new(&long));
        assert!(sanitized.ends_with(".tar.gz"));
        assert!(sanitized.len() <= MAX_STEM_BYTES + ".tar.gz".len());
    }

    #[test]
    fn saves_duplicates_without_overwriting_and_cleans_failed_staging() {
        let root = tempfile::tempdir().unwrap();
        let downloads = root.path().join("Downloads");

        let pending = PendingDownloads::default();
        let mut first_path = PathBuf::from("OpenJDK21U.tar.gz");
        let (first_id, first_name) = pending
            .begin_in(
                "https://example.com/jdk.tar.gz".into(),
                &mut first_path,
                Some(downloads.clone()),
            )
            .unwrap();
        assert_eq!(first_name, "OpenJDK21U.tar.gz");
        std::fs::write(&first_path, b"first-archive").unwrap();

        let mut second_path = PathBuf::from("OpenJDK21U.tar.gz");
        let (second_id, _) = pending
            .begin_in(
                "https://example.com/jdk.tar.gz".into(),
                &mut second_path,
                Some(downloads.clone()),
            )
            .unwrap();
        std::fs::write(&second_path, b"second-archive").unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let tx2 = tx.clone();
        pending.complete(
            "https://example.com/jdk.tar.gz",
            Some(&second_path),
            true,
            move |id, result| tx.send((id, result)).unwrap(),
        );
        pending.complete(
            "https://example.com/jdk.tar.gz",
            Some(&first_path),
            true,
            move |id, result| tx2.send((id, result)).unwrap(),
        );

        let mut results = [rx.recv().unwrap(), rx.recv().unwrap()];
        results.sort_by_key(|(id, _)| *id);
        assert_eq!(results[0].0, first_id);
        assert_eq!(results[1].0, second_id);
        assert!(results[0].1.success && results[1].1.success);
        assert_ne!(results[0].1.path, results[1].1.path);
        assert!(downloads.join("OpenJDK21U.tar.gz").is_file());
        assert!(downloads.join("OpenJDK21U (1).tar.gz").is_file());

        let mut failed_path = PathBuf::from("broken.zip");
        let (failed_id, _) = pending
            .begin_in(
                "https://example.com/broken.zip".into(),
                &mut failed_path,
                Some(downloads),
            )
            .unwrap();
        std::fs::write(&failed_path, b"partial").unwrap();
        let staged_dir = failed_path.parent().unwrap().to_path_buf();
        let (ftx, frx) = std::sync::mpsc::channel();
        pending.complete(
            "https://example.com/broken.zip",
            None,
            false,
            move |id, r| ftx.send((id, r)).unwrap(),
        );
        let (id, failed) = frx.recv().unwrap();
        assert_eq!(id, failed_id);
        assert!(!failed.success);
        assert!(!staged_dir.exists());
    }
}
