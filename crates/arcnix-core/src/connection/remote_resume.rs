//! Resumable transfer partials. A large file is staged in a hidden partial
//! beside its destination whose name binds the destination and the frozen
//! source identity (path, size, modification time). A failed attempt keeps the
//! partial; the next attempt for the same source and destination drops the
//! partial's last `DISCARD_BYTES` and continues after comparing the preceding
//! `TAIL_BYTES` with the source, so a partial written from a different source
//! version is never appended to.
use std::io::{Seek, SeekFrom};

use super::*;

/// Smaller files restart from zero: resuming them saves little, and skipping
/// the directory sweep keeps many-file transfers fast.
pub(crate) const RESUME_MIN_BYTES: u64 = 8 * 1024 * 1024;
/// Bytes compared with the source before the resume point.
const TAIL_BYTES: u64 = 1024 * 1024;
/// Bytes dropped from the end of a partial before resuming. Pipelined SFTP
/// writes can land out of order when a connection fails, leaving a hole just
/// before the partial's end; anything this far back was acknowledged in order.
const DISCARD_BYTES: u64 = 1024 * 1024;
/// Upper bound on directory entries inspected when removing stale partials.
const SWEEP_LIMIT: usize = 100_000;
/// A resume partial nothing has written to for this long was abandoned
/// (e.g. a cancelled transfer that was never started again).
const ABANDONED_SECONDS: u64 = 7 * 24 * 60 * 60;

/// The frozen source a partial was written from.
pub(crate) struct Identity {
    destination: String,
    source: String,
    size: u64,
    modified: Option<u64>,
}

impl Identity {
    /// Returns None when the file is too small to be worth resuming.
    pub(crate) fn new(
        destination: &str,
        source: &str,
        size: u64,
        modified: Option<u64>,
    ) -> Option<Self> {
        (size >= RESUME_MIN_BYTES).then(|| Self {
            destination: destination.to_owned(),
            source: source.to_owned(),
            size,
            modified,
        })
    }

    /// `.arcnix-<destination>-` names every partial for this destination.
    fn prefix(&self) -> String {
        format!(".arcnix-{}-", digest(&["destination", &self.destination]))
    }

    pub(crate) fn name(&self) -> String {
        let size = self.size.to_string();
        let modified = self.modified.map(|t| t.to_string()).unwrap_or_default();
        format!(
            "{}{}.part",
            self.prefix(),
            digest(&["source", &self.source, &size, &modified])
        )
    }

    /// A partial to remove before this transfer starts: another source
    /// version's partial for the same destination, or any abandoned resume
    /// partial in the folder. `modified` is the entry's modification time.
    fn stale(&self, name: &str, current: &str, modified: Option<u64>, now: u64) -> bool {
        name != current
            && resume_partial(name)
            && (name.starts_with(&self.prefix())
                || modified.is_some_and(|time| now.saturating_sub(time) >= ABANDONED_SECONDS))
    }
}

/// Whether `name` has the `.arcnix-<16 hex>-<16 hex>.part` form of a resume
/// partial. Other hidden Arcnix files are never swept.
fn resume_partial(name: &str) -> bool {
    let Some(core) = name
        .strip_prefix(".arcnix-")
        .and_then(|rest| rest.strip_suffix(".part"))
    else {
        return false;
    };
    let hex = |part: &str| part.len() == 16 && part.bytes().all(|b| b.is_ascii_hexdigit());
    core.split_once('-')
        .is_some_and(|(destination, source)| hex(destination) && hex(source))
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

fn digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    hash.finalize()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Whether the `TAIL_BYTES` before `length` in the partial equal the same
/// range of the source. Both streams are left at unspecified positions.
fn tails_match(
    source: &mut (impl Read + Seek),
    partial: &mut (impl Read + Seek),
    length: u64,
) -> Result<bool> {
    let count = length.min(TAIL_BYTES);
    if count == 0 {
        return Ok(true);
    }
    let mut expected = vec![0; count as usize];
    let mut actual = vec![0; count as usize];
    source.seek(SeekFrom::Start(length - count))?;
    source
        .read_exact(&mut expected)
        .context("Cannot read the source to verify the partial file")?;
    partial.seek(SeekFrom::Start(length - count))?;
    partial
        .read_exact(&mut actual)
        .context("Cannot read the partial file")?;
    Ok(expected == actual)
}

/// Reports SFTP stream failures with the libssh2 transport code, so a lost
/// connection is distinguishable from an ordinary I/O error.
pub(crate) struct SessionIo<'a, T> {
    pub(crate) inner: T,
    pub(crate) session: &'a Session,
}

impl<T: Read> Read for SessionIo<'_, T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.inner
            .read(buffer)
            .map_err(|error| crate::transport_error::stream_io_error(self.session, error))
    }
}

impl<T: Write> Write for SessionIo<'_, T> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.inner
            .write(buffer)
            .map_err(|error| crate::transport_error::stream_io_error(self.session, error))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner
            .flush()
            .map_err(|error| crate::transport_error::stream_io_error(self.session, error))
    }
}

impl<T: Seek> Seek for SessionIo<'_, T> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.inner.seek(position)
    }
}

fn remote_parent(path: &str) -> Result<&str> {
    let (parent, name) = path
        .rsplit_once('/')
        .context("Expected an absolute remote filename")?;
    ensure!(
        path.starts_with('/') && !name.is_empty() && name != "." && name != "..",
        "Remote destination must name a file"
    );
    Ok(if parent.is_empty() { "/" } else { parent })
}

fn remote_child(parent: &str, name: &str) -> String {
    format!("{}/{name}", parent.trim_end_matches('/'))
}

fn local_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn create_local_partial(path: &Path) -> Result<fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .context("Cannot create local partial file")
}

impl RemoteSession {
    /// Opens the remote partial for an upload: continues a matching partial
    /// or starts a new one. `input` is positioned at the returned offset.
    pub(crate) fn open_upload_partial(
        &self,
        remote: &str,
        identity: &Identity,
        input: &mut fs::File,
    ) -> Result<(String, u64, ssh2::File)> {
        let sftp = self.sftp()?;
        let parent = remote_parent(remote)?;
        let name = identity.name();
        let partial = remote_child(parent, &name);
        self.sweep_remote_partials(parent, identity, &name);
        match sftp.lstat(Path::new(&partial)) {
            Ok(stat) if stat.is_file() && stat.size.is_some_and(|size| size <= identity.size) => {
                let length = stat.size.unwrap_or(0);
                let mut file = sftp
                    .open_mode(
                        Path::new(&partial),
                        OpenFlags::READ | OpenFlags::WRITE,
                        0o600,
                        OpenType::File,
                    )
                    .context("Cannot open remote partial file")?;
                // The open follows links; refuse a partial replaced after lstat.
                let opened = file.stat()?;
                ensure!(
                    opened.is_file() && opened.size == stat.size && opened.uid == stat.uid,
                    "Remote partial file changed while opening it"
                );
                let resume_at = length.saturating_sub(DISCARD_BYTES);
                if resume_at > 0
                    && tails_match(
                        input,
                        &mut SessionIo {
                            inner: &mut file,
                            session: &self.session,
                        },
                        resume_at,
                    )?
                {
                    // Best effort: servers may refuse to truncate. The bytes
                    // after `resume_at` are rewritten in order, and a stale end
                    // left by a later failure stays inside the discarded range.
                    let _ = file.setstat(ssh2::FileStat {
                        size: Some(resume_at),
                        uid: None,
                        gid: None,
                        perm: None,
                        atime: None,
                        mtime: None,
                    });
                    file.seek(SeekFrom::Start(resume_at))?;
                    input.seek(SeekFrom::Start(resume_at))?;
                    return Ok((partial, resume_at, file));
                }
                drop(file);
                sftp.unlink(Path::new(&partial))
                    .context("Cannot remove mismatched remote partial file")?;
            }
            Ok(_) => sftp
                .unlink(Path::new(&partial))
                .context("Cannot remove unusable remote partial file")?,
            Err(error) if error.code() == ErrorCode::SFTP(2) => {}
            Err(error) => return Err(error).context("Cannot inspect remote partial file"),
        }
        let file = sftp
            .open_mode(
                Path::new(&partial),
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUSIVE,
                0o600,
                OpenType::File,
            )
            .context("Cannot create remote partial file")?;
        input.seek(SeekFrom::Start(0))?;
        Ok((partial, 0, file))
    }

    /// Opens the local partial for a download: continues a matching partial
    /// or starts a new one. `input` is positioned at the returned offset.
    pub(crate) fn open_download_partial(
        &self,
        local: &Path,
        identity: &Identity,
        input: &mut ssh2::File,
    ) -> Result<(PathBuf, u64, fs::File)> {
        let parent = local_parent(local);
        let name = identity.name();
        let partial = parent.join(&name);
        sweep_local_partials(parent, identity, &name);
        match fs::symlink_metadata(&partial) {
            Ok(stat) if stat.is_file() && stat.len() <= identity.size => {
                let length = stat.len();
                let mut options = OpenOptions::new();
                options.read(true).write(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NOFOLLOW);
                }
                let mut file = options
                    .open(&partial)
                    .context("Cannot open local partial file")?;
                ensure!(
                    file.metadata()?.len() == length,
                    "Local partial file changed while opening it"
                );
                let resume_at = length.saturating_sub(DISCARD_BYTES);
                if resume_at > 0
                    && tails_match(
                        &mut SessionIo {
                            inner: &mut *input,
                            session: &self.session,
                        },
                        &mut file,
                        resume_at,
                    )?
                {
                    file.set_len(resume_at)
                        .context("Cannot truncate local partial file")?;
                    file.seek(SeekFrom::Start(resume_at))?;
                    input.seek(SeekFrom::Start(resume_at))?;
                    return Ok((partial, resume_at, file));
                }
                drop(file);
                fs::remove_file(&partial).context("Cannot remove mismatched local partial file")?;
            }
            Ok(stat) if stat.is_dir() => {
                bail!(
                    "A folder occupies the partial file name {}",
                    partial.display()
                )
            }
            Ok(_) => {
                fs::remove_file(&partial).context("Cannot remove unusable local partial file")?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Cannot inspect local partial file"),
        }
        let file = create_local_partial(&partial)?;
        input.seek(SeekFrom::Start(0))?;
        Ok((partial, 0, file))
    }

    /// Removes partials another version of the source left for this
    /// destination. Best effort: a failure only leaves a hidden file behind.
    fn sweep_remote_partials(&self, parent: &str, identity: &Identity, current: &str) {
        let Ok(sftp) = self.sftp() else { return };
        let Ok(mut directory) = sftp.opendir(Path::new(parent)) else {
            return;
        };
        let now = now_seconds();
        let mut stale = Vec::new();
        for _ in 0..SWEEP_LIMIT {
            let Ok((name, stat)) = directory.readdir_bytes() else {
                break;
            };
            if let Ok(name) = String::from_utf8(name)
                && stat.is_file()
                && !stat.file_type().is_symlink()
                && identity.stale(&name, current, stat.mtime, now)
            {
                stale.push(name);
            }
        }
        drop(directory);
        for name in stale {
            let _ = sftp.unlink(Path::new(&remote_child(parent, &name)));
        }
    }
}

fn sweep_local_partials(parent: &Path, identity: &Identity, current: &str) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let now = now_seconds();
    for entry in entries.take(SWEEP_LIMIT).flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !resume_partial(&name) || name == current {
            continue;
        }
        let Ok(stat) = entry.metadata() else { continue };
        let modified = stat
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|time| time.as_secs());
        if stat.is_file() && identity.stale(&name, current, modified, now) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn identity(source: &str, size: u64, modified: Option<u64>) -> Identity {
        Identity::new("/srv/data/disk.img", source, size, modified).unwrap()
    }

    #[test]
    fn small_files_are_not_resumable() {
        assert!(Identity::new("/a", "/b", RESUME_MIN_BYTES - 1, Some(1)).is_none());
        assert!(Identity::new("/a", "/b", RESUME_MIN_BYTES, Some(1)).is_some());
    }

    #[test]
    fn partial_names_bind_destination_and_source_version() {
        let base = identity("/home/me/disk.img", RESUME_MIN_BYTES, Some(10));
        let name = base.name();
        assert!(name.starts_with(".arcnix-") && name.ends_with(".part"));
        assert_eq!(
            name,
            identity("/home/me/disk.img", RESUME_MIN_BYTES, Some(10)).name()
        );
        for other in [
            identity("/home/me/other.img", RESUME_MIN_BYTES, Some(10)),
            identity("/home/me/disk.img", RESUME_MIN_BYTES + 1, Some(10)),
            identity("/home/me/disk.img", RESUME_MIN_BYTES, Some(11)),
            identity("/home/me/disk.img", RESUME_MIN_BYTES, None),
        ] {
            let other = other.name();
            assert_ne!(name, other);
            // Same destination: an old version's partial is swept.
            assert!(base.stale(&other, &name, Some(NOW), NOW));
        }
        let elsewhere = Identity::new(
            "/srv/data/other.img",
            "/home/me/disk.img",
            RESUME_MIN_BYTES,
            Some(10),
        )
        .unwrap()
        .name();
        // Another destination's partial is kept while it is recent...
        assert!(!base.stale(&elsewhere, &name, Some(NOW - 60), NOW));
        assert!(!base.stale(&elsewhere, &name, None, NOW));
        // ...and swept once abandoned.
        assert!(base.stale(&elsewhere, &name, Some(NOW - ABANDONED_SECONDS), NOW));
        assert!(!base.stale(&name, &name, Some(0), NOW));
        // Non-resume Arcnix files (random-name partials) are never swept here.
        assert!(!base.stale(".arcnix-0123456789abcdef.part", &name, Some(0), NOW));
        assert!(!base.stale(".arcnix-new-ABCDEFGH", &name, Some(0), NOW));
    }

    const NOW: u64 = 2_000_000_000;

    #[test]
    fn recognizes_only_resume_partial_names() {
        let name = identity("/home/me/disk.img", RESUME_MIN_BYTES, Some(10)).name();
        assert!(resume_partial(&name));
        for other in [
            ".arcnix-0123456789abcdef.part",
            ".arcnix-0123456789abcdef-0123456789abcde.part",
            ".arcnix-0123456789abcdef-0123456789abcdeg.part",
            ".arcnix-0123456789abcdef-0123456789abcdef.part.txt",
            "arcnix-0123456789abcdef-0123456789abcdef.part",
        ] {
            assert!(!resume_partial(other), "{other}");
        }
    }

    #[test]
    fn tail_comparison_detects_changed_bytes() -> Result<()> {
        let source: Vec<u8> = (0..3 * TAIL_BYTES).map(|i| (i % 251) as u8).collect();
        let length = 2 * TAIL_BYTES + 17;
        let partial = source[..length as usize].to_vec();
        assert!(tails_match(
            &mut Cursor::new(&source),
            &mut Cursor::new(&partial),
            length
        )?);
        let mut changed = partial.clone();
        changed[length as usize - 1] ^= 1;
        assert!(!tails_match(
            &mut Cursor::new(&source),
            &mut Cursor::new(&changed),
            length
        )?);
        assert!(tails_match(
            &mut Cursor::new(&source),
            &mut Cursor::new(&[]),
            0
        )?);
        // A short partial compares all of its bytes.
        assert!(!tails_match(
            &mut Cursor::new(&source),
            &mut Cursor::new(&[1, 2, 3]),
            3
        )?);
        Ok(())
    }
}
