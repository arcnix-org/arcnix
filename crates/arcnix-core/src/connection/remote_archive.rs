//! Archive entry rules and the in-Arcnix ZIP extraction used when the server
//! has no Python 3. They follow `extract()` in `remote_file_admin.py`: every
//! entry is checked before anything is written, extraction happens in a
//! private staging folder, and the result is published under a free name.
use std::collections::{HashMap, HashSet};

use super::*;

const ENTRY_LIMIT: usize = 200_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Zip,
    Tar,
}

/// The archive kind and the name without its extension.
pub(super) fn format(name: &str) -> Result<(Kind, &str)> {
    let lower = name.to_ascii_lowercase();
    for (extension, kind) in [
        (".zip", Kind::Zip),
        (".tar.gz", Kind::Tar),
        (".tgz", Kind::Tar),
        (".tar", Kind::Tar),
    ] {
        if lower.ends_with(extension) && name.len() > extension.len() {
            return Ok((kind, &name[..name.len() - extension.len()]));
        }
    }
    bail!("Not a ZIP, tar or tar.gz archive: {name}")
}

/// Path components of an archive entry; `.` and empty components are dropped.
/// An empty result is the archive root itself (`./` from `tar -C dir .`).
fn member_parts(name: &str) -> Result<Vec<String>> {
    ensure!(
        !name.contains(['\0', '\\']) && !name.starts_with('/'),
        "Unsafe archive entry: {name:?}"
    );
    let parts: Vec<String> = name
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .map(str::to_owned)
        .collect();
    ensure!(parts.len() <= 128, "Archive paths are too deep");
    ensure!(
        !parts.iter().any(|part| part == ".."),
        "Unsafe archive entry: {name:?}"
    );
    Ok(parts)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryKind {
    Folder,
    File,
}

struct Entry {
    parts: Vec<String>,
    kind: EntryKind,
    index: usize,
    size: u64,
    mode: u32,
}

/// Rejects duplicates and entries used both as a file and a folder.
fn check_entries(entries: &[(Vec<String>, EntryKind)]) -> Result<()> {
    ensure!(!entries.is_empty(), "The archive is empty");
    ensure!(entries.len() <= ENTRY_LIMIT, "Archive has too many entries");
    let mut seen = HashMap::new();
    let mut parents = HashSet::new();
    for (parts, kind) in entries {
        ensure!(
            seen.insert(parts.clone(), *kind).is_none(),
            "Archive entry appears twice: {:?}",
            parts.join("/")
        );
        for end in 1..parts.len() {
            parents.insert(parts[..end].to_vec());
        }
    }
    for parent in parents {
        ensure!(
            seen.get(&parent)
                .is_none_or(|kind| *kind == EntryKind::Folder),
            "Archive entry is used as a folder: {:?}",
            parent.join("/")
        );
    }
    Ok(())
}

/// How the extracted entries are published: a single top-level folder or
/// file as itself, anything else wrapped in a folder named after the archive.
#[derive(Debug, PartialEq, Eq)]
enum Layout {
    Single { name: String, file: bool },
    Wrapped,
}

fn layout(entries: &[(Vec<String>, EntryKind)]) -> Layout {
    let top = &entries[0].0[0];
    if entries.iter().any(|(parts, ..)| &parts[0] != top) {
        return Layout::Wrapped;
    }
    let file = entries
        .iter()
        .any(|(parts, kind)| parts.len() == 1 && *kind == EntryKind::File);
    Layout::Single {
        name: top.clone(),
        file,
    }
}

impl RemoteSession {
    /// Extracts a ZIP through SFTP when the server cannot run the file helper.
    /// Symbolic links are refused here; the server-side helper checks and
    /// extracts them.
    pub(super) fn extract_zip(
        &self,
        dir: &str,
        source: &str,
        stat: &ssh2::FileStat,
        check: &impl Fn() -> Result<()>,
    ) -> Result<()> {
        let (_, stem) = format(source.rsplit('/').next().unwrap_or(source))?;
        let sftp = self.sftp()?;
        let mut reader = sftp.open(Path::new(source))?;
        let opened = reader.stat()?;
        ensure!(
            opened.is_file() && opened.size == stat.size && opened.mtime == stat.mtime,
            "Archive changed; refresh and try again"
        );
        let mut zip =
            zip::ZipArchive::new(reader).context("The archive is damaged or unsupported")?;
        ensure!(zip.len() <= ENTRY_LIMIT, "Archive has too many entries");
        let mut listed = Vec::new();
        let mut entries = Vec::new();
        for index in 0..zip.len() {
            check()?;
            let file = zip.by_index_raw(index)?;
            ensure!(!file.encrypted(), "Encrypted ZIP entries are not supported");
            let parts = member_parts(file.name())?;
            if parts.is_empty() {
                ensure!(file.is_dir(), "Unsafe archive entry: {:?}", file.name());
                continue;
            }
            let mode = file
                .unix_mode()
                .unwrap_or(if file.is_dir() { 0o755 } else { 0o644 });
            ensure!(
                mode & 0o170000 != 0o120000,
                "This archive contains symbolic links; extracting it requires Python 3 on the server"
            );
            let kind = if file.is_dir() {
                EntryKind::Folder
            } else {
                ensure!(
                    mode & 0o170000 == 0 || mode & 0o170000 == 0o100000,
                    "Unsupported archive entry: {:?}",
                    file.name()
                );
                EntryKind::File
            };
            listed.push((parts.clone(), kind));
            entries.push(Entry {
                parts,
                kind,
                index,
                size: file.size(),
                mode: mode & 0o777,
            });
        }
        check_entries(&listed)?;
        let layout = layout(&listed);
        let size = entries.iter().try_fold(0u64, |total, entry| {
            total
                .checked_add(entry.size)
                .context("Archive is too large")
        })?;
        if let Ok(space) = sftp
            .opendir(Path::new(dir))
            .and_then(|mut handle| handle.statvfs())
        {
            ensure!(
                size <= space.f_bavail.saturating_mul(space.f_frsize),
                "Not enough free space to extract the archive"
            );
        }
        let directory_modes: HashMap<_, _> = entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::Folder)
            .map(|entry| (entry.parts.as_slice(), entry.mode | 0o700))
            .collect();
        let stage = tree_remote(dir, &format!(".arcnix-{}", new_id()));
        sftp.mkdir(Path::new(&stage), 0o700)
            .context("Cannot create staging folder")?;
        let mut created = vec![(stage.clone(), true)];
        let mut folders = HashSet::new();
        let candidate = tree_remote(&stage, "candidate");
        let result = (|| {
            if !matches!(layout, Layout::Single { file: true, .. }) {
                let mode = if matches!(layout, Layout::Single { .. }) {
                    directory_modes
                        .get(&entries[0].parts[..1])
                        .copied()
                        .unwrap_or(0o755)
                } else {
                    0o755
                };
                sftp.mkdir(Path::new(&candidate), mode as i32)?;
                created.push((candidate.clone(), true));
            }
            for entry in &entries {
                check()?;
                let relative = match &layout {
                    Layout::Single { .. } => &entry.parts[1..],
                    Layout::Wrapped => &entry.parts[..],
                };
                // Create missing parent folders; a recorded folder entry
                // may come after its children.
                let mut path = candidate.clone();
                for (depth, part) in relative.iter().enumerate() {
                    path = tree_remote(&path, part);
                    let last = depth + 1 == relative.len();
                    if last && entry.kind == EntryKind::File {
                        break;
                    }
                    if folders.insert(path.clone()) {
                        let end = entry.parts.len() - relative.len() + depth + 1;
                        let mode = directory_modes
                            .get(&entry.parts[..end])
                            .copied()
                            .unwrap_or(0o755);
                        sftp.mkdir(Path::new(&path), mode as i32)?;
                        created.push((path.clone(), true));
                    }
                }
                if entry.kind == EntryKind::File {
                    let mut output = sftp
                        .open_mode(
                            Path::new(&path),
                            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUSIVE,
                            entry.mode as i32,
                            OpenType::File,
                        )
                        .context("Cannot create extracted file")?;
                    created.push((path.clone(), false));
                    let mut input = zip.by_index(entry.index)?;
                    let mut copied = 0u64;
                    let mut block = [0u8; 32768];
                    loop {
                        check()?;
                        let n = input.read(&mut block)?;
                        if n == 0 {
                            break;
                        }
                        copied = copied
                            .checked_add(n as u64)
                            .context("Archive is too large")?;
                        ensure!(
                            copied <= entry.size,
                            "Archive entry exceeds its declared size"
                        );
                        output.write_all(&block[..n])?;
                    }
                    ensure!(
                        copied == entry.size,
                        "Archive entry size does not match: {:?}",
                        entry.parts.join("/")
                    );
                    output.close()?;
                }
            }
            check()?;
            let (name, extension) = match &layout {
                Layout::Single { name, file: true } => copy_name(name, false),
                Layout::Single { name, .. } => (name.as_str(), ""),
                Layout::Wrapped => (stem, ""),
            };
            let target = self.free_name(dir, name, "", extension)?;
            self.rename(&candidate, &target)?;
            created.retain(|(path, _)| !path.starts_with(&candidate));
            Ok(())
        })();
        // Remove the staging folder and anything left in it, deepest first.
        for (path, folder) in created.iter().rev() {
            let _ = if *folder {
                sftp.rmdir(Path::new(path))
            } else {
                sftp.unlink(Path::new(path))
            };
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, kind: EntryKind) -> (Vec<String>, EntryKind) {
        (member_parts(path).unwrap(), kind)
    }

    #[test]
    fn recognizes_supported_archive_names() {
        assert_eq!(format("site.zip").unwrap(), (Kind::Zip, "site"));
        assert_eq!(format("site.TAR.GZ").unwrap(), (Kind::Tar, "site"));
        assert_eq!(format("site.tgz").unwrap(), (Kind::Tar, "site"));
        assert_eq!(format("a.b.tar").unwrap(), (Kind::Tar, "a.b"));
        for name in ["site.gz", ".zip", "site.rar", "zip"] {
            assert!(format(name).is_err(), "{name}");
        }
    }

    #[test]
    fn rejects_unsafe_entry_paths() {
        assert_eq!(member_parts("./a//b/").unwrap(), ["a", "b"]);
        // The archive root entry of `tar -C dir .` is skipped, not refused.
        assert!(member_parts("./").unwrap().is_empty());
        for name in ["../x", "a/../../x", "/etc/passwd", "a\\b", "a\0b"] {
            assert!(member_parts(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn rejects_duplicates_and_files_used_as_folders() {
        assert!(check_entries(&[]).is_err());
        assert!(
            check_entries(&[entry("a", EntryKind::File), entry("./a", EntryKind::File)]).is_err()
        );
        assert!(
            check_entries(&[entry("a", EntryKind::File), entry("a/b", EntryKind::File)]).is_err()
        );
        assert!(
            check_entries(&[entry("a", EntryKind::Folder), entry("a/b", EntryKind::File)]).is_ok()
        );
    }

    #[test]
    fn single_top_level_entries_are_published_as_themselves() {
        assert_eq!(
            layout(&[entry("site/index.html", EntryKind::File)]),
            Layout::Single {
                name: "site".into(),
                file: false
            }
        );
        assert_eq!(
            layout(&[entry("notes.txt", EntryKind::File)]),
            Layout::Single {
                name: "notes.txt".into(),
                file: true
            }
        );
        assert_eq!(
            layout(&[
                entry("a.txt", EntryKind::File),
                entry("b.txt", EntryKind::File)
            ]),
            Layout::Wrapped
        );
    }
}
