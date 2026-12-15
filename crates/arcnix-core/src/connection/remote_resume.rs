//! Resumable transfer partials. A large file is staged in a hidden partial
//! beside its destination whose name binds the destination and the frozen
//! source identity (path, size, modification time). An attempt that loses its
//! connection or is cancelled keeps the partial; other failures (a full disk,
//! a permission error) remove it, and so does a user's explicit cancel through
//! `discard_partial`. The next attempt for the same source and destination
//! drops the partial's last `DISCARD_BYTES` and checks every byte it keeps
//! against the source, because size and mtime can survive an edit anywhere in
//! the file. The server that stores the remote side hashes it in segments
//! while Arcnix hashes the same segments of the other side, so the kept bytes
//! do not cross the network again. Other servers, and servers that refuse
//! commands, have their side read back over SFTP. Planning a transfer removes
//! partials that older source versions left for the planned destinations.
use std::collections::HashMap;
use std::io::{Seek, SeekFrom};

use super::*;

/// Smaller files restart from zero: resuming them saves little.
pub(crate) const RESUME_MIN_BYTES: u64 = 8 * 1024 * 1024;
/// Verification compares SHA-256 digests of segments this long, reporting
/// progress and honouring Pause after each one.
const SEGMENT_BYTES: u64 = 64 * 1024 * 1024;
// The digest script seeks to each segment in whole MiB.
const _: () = assert!(SEGMENT_BYTES.is_multiple_of(1024 * 1024));
/// How long a server may take to hash one segment.
const DIGEST_IDLE: Duration = Duration::from_secs(120);
/// Bound memory and check for cancellation between verification reads.
const VERIFY_CHUNK: usize = 64 * 1024;
/// Bytes dropped from the end of a partial before resuming. Pipelined SFTP
/// writes can land out of order when a connection fails, leaving a hole just
/// before the partial's end; anything this far back was acknowledged in order.
const DISCARD_BYTES: u64 = 1024 * 1024;
/// Upper bound on directory entries inspected when removing stale partials.
const SWEEP_LIMIT: usize = 100_000;
/// Length of `.arcnix-<16 hex>-`, the part of a name naming its destination.
const PREFIX_LEN: usize = ".arcnix-".len() + 17;

/// The frozen source a partial was written from.
pub(crate) struct Identity {
    scope: String,
    destination: String,
    source: String,
    size: u64,
    modified: Option<u64>,
}

impl Identity {
    fn for_file(scope: &str, direction: TransferDirection, file: &PlannedFile) -> Self {
        let local = file.local_path.as_os_str().as_encoded_bytes();
        let local = digest(&[local]);
        // A relayed file writes to this server like an upload; its source is
        // bound to the server it is read from.
        let relayed = file
            .relay
            .as_ref()
            .map(|relay| digest(&["relay", &relay.server_id, &relay.path]));
        let (destination, source) = match (direction, &relayed) {
            (TransferDirection::Upload, Some(source)) => {
                (file.remote_path.as_str(), source.as_str())
            }
            (TransferDirection::Upload, None) => (file.remote_path.as_str(), local.as_str()),
            (TransferDirection::Download, _) => (local.as_str(), file.remote_path.as_str()),
        };
        Self {
            scope: scope.to_owned(),
            destination: destination.to_owned(),
            source: source.to_owned(),
            size: file.size,
            modified: file.source_modified,
        }
    }

    pub(super) fn planned(
        scope: &str,
        direction: TransferDirection,
        file: &PlannedFile,
    ) -> Option<Self> {
        (file.size >= RESUME_MIN_BYTES && file.source_modified.is_some())
            .then(|| Self::for_file(scope, direction, file))
    }

    /// `.arcnix-<destination>-` names every partial for this destination.
    fn prefix(&self) -> String {
        format!(
            ".arcnix-{}-",
            digest(&["destination", &self.scope, &self.destination])
        )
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
}

/// Planned partial names in one folder, keyed by their destination prefix.
type Planned = HashMap<String, String>;

/// A partial an older source version left for a planned destination.
fn stale(name: &str, planned: &Planned) -> bool {
    resume_partial(name)
        && planned
            .get(&name[..PREFIX_LEN])
            .is_some_and(|current| current != name)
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

pub(super) fn endpoint_scope(profile: &ServerProfile, fingerprint: &str) -> String {
    digest(&[
        &profile.id,
        &profile.host,
        &profile.port.to_string(),
        &profile.username,
        fingerprint,
    ])
}

fn digest(parts: &[impl AsRef<[u8]>]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.as_ref());
        hash.update([0]);
    }
    hash.finalize()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Prints the SHA-256 of each `$3`-byte segment of the first `$2` bytes of the
/// regular file `$1`, one line per segment as soon as it is computed. Linux
/// only, like the replacement adapter. A segment the tools cannot read hashes
/// to a different digest, which only restarts the file: the other side is
/// always hashed by Arcnix from the bytes it keeps.
const DIGEST_SCRIPT: &str = r#"[ "$(uname -s)" = Linux ] && [ -f "$1" ] && [ ! -L "$1" ] || exit 3
offset=0
while [ "$offset" -lt "$2" ]; do
  count=$(($2 - offset))
  [ "$count" -le "$3" ] || count=$3
  dd if="$1" bs=1048576 skip=$((offset / 1048576)) count=$(((count + 1048575) / 1048576)) 2>/dev/null |
    head -c "$count" | sha256sum || exit 4
  offset=$((offset + count))
done
"#;

fn digest_command(path: &str, length: u64) -> String {
    format!(
        "# arcnix:transfer:digest\nexec /bin/sh -c {} arcnix-digest {} {length} {SEGMENT_BYTES}",
        crate::automation::remote_tasks::quote(DIGEST_SCRIPT),
        shell_path(path),
    )
}

/// The digest at the start of a `sha256sum` output line.
fn parse_digest(line: &[u8]) -> Option<[u8; 32]> {
    let (hex, rest) = line.split_at_checked(64)?;
    if !rest.first().is_none_or(u8::is_ascii_whitespace) {
        return None;
    }
    let nibble = |digit: u8| char::from(digit).to_digit(16);
    let mut digest = [0; 32];
    for (byte, &[high, low]) in digest.iter_mut().zip(hex.as_chunks::<2>().0) {
        *byte = (nibble(high)? << 4 | nibble(low)?) as u8;
    }
    Some(digest)
}

/// Stops a digest stream at the first segment that differs.
#[derive(Debug)]
struct Mismatch;

impl std::fmt::Display for Mismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("The partial file differs from the source")
    }
}

impl std::error::Error for Mismatch {}

/// Hashes the segments of a reader in order, to compare each with the digest
/// a server computed for the same segment of the other side.
struct Segments<'a, R> {
    reader: &'a mut R,
    length: u64,
    segment: u64,
    verified: u64,
    buffer: Vec<u8>,
}

impl<'a, R: Read> Segments<'a, R> {
    fn new(reader: &'a mut R, length: u64, segment: u64) -> Self {
        Self {
            reader,
            length,
            segment,
            verified: 0,
            buffer: vec![0; VERIFY_CHUNK],
        }
    }

    /// Checks the next segment against `digest` and returns the bytes
    /// verified so far, or fails with `Mismatch`.
    fn check(&mut self, digest: [u8; 32], cancel: &AtomicBool) -> Result<u64> {
        let count = (self.length - self.verified).min(self.segment);
        ensure!(count > 0, "Unexpected digest after the last segment");
        let mut hash = Sha256::new();
        let mut remaining = count;
        while remaining > 0 {
            check_cancel(cancel)?;
            let chunk = remaining.min(VERIFY_CHUNK as u64) as usize;
            self.reader
                .read_exact(&mut self.buffer[..chunk])
                .context("Cannot read data to verify the partial file")?;
            hash.update(&self.buffer[..chunk]);
            remaining -= chunk as u64;
        }
        if <[u8; 32]>::from(hash.finalize()) != digest {
            return Err(Mismatch.into());
        }
        self.verified += count;
        Ok(self.verified)
    }
}

/// Compares the first `length` bytes of two readers, reporting the bytes
/// that matched so far. Used when no server can hash its side.
fn compare_bytes(
    there: &mut (impl Read + Seek),
    here: &mut (impl Read + Seek),
    length: u64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Result<bool> {
    there.rewind()?;
    here.rewind()?;
    let mut expected = vec![0; VERIFY_CHUNK];
    let mut actual = vec![0; VERIFY_CHUNK];
    let mut verified = 0;
    while verified < length {
        check_cancel(cancel)?;
        let count = (length - verified).min(VERIFY_CHUNK as u64) as usize;
        there
            .read_exact(&mut expected[..count])
            .context("Cannot read data to verify the partial file")?;
        check_cancel(cancel)?;
        here.read_exact(&mut actual[..count])
            .context("Cannot read data to verify the partial file")?;
        if expected[..count] != actual[..count] {
            return Ok(false);
        }
        verified += count as u64;
        progress(verified);
    }
    Ok(true)
}

/// Reports SFTP stream failures with the libssh2 transport code, so a lost
/// connection is distinguishable from an ordinary I/O error.
pub(crate) struct SessionIo<'a, T> {
    pub(crate) inner: T,
    pub(crate) session: &'a Session,
}

impl<T: Read> Read for SessionIo<'_, T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buffer).map_err(|error| {
            crate::connection::transport_error::stream_io_error(self.session, error)
        })
    }
}

impl<T: Write> Write for SessionIo<'_, T> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.inner.write(buffer).map_err(|error| {
            crate::connection::transport_error::stream_io_error(self.session, error)
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush().map_err(|error| {
            crate::connection::transport_error::stream_io_error(self.session, error)
        })
    }
}

impl<T: Seek> Seek for SessionIo<'_, T> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.inner.seek(position)
    }
}

/// Whether a failed attempt's partial stays for the next attempt: only after
/// a lost connection or a cancel. A full disk, a permission error or a changed
/// source would only leave a hidden file behind, so those remove it.
pub(crate) fn keep_partial<T>(result: &Result<T>) -> bool {
    result.as_ref().is_err_and(|error| {
        error.is::<TransferCancelled>()
            || crate::connection::transport_error::is_connection_error(error)
    })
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

pub(crate) fn local_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(crate) fn create_local_partial(path: &Path) -> Result<fs::File> {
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

// No-overwrite publication may leave two names for the completed file if
// the process exits before cleanup. Never truncate through that second name.
fn private_local_file(file: &fs::File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(file.metadata()?.nlink() == 1)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the handle and output buffer are valid throughout the call.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info.nNumberOfLinks == 1 && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0)
    }
}

impl RemoteSession {
    /// Whether the first `length` bytes of `path` on this server, which
    /// `there` reads, equal those of `here`. Reports the bytes verified so
    /// far; verification sends nothing. Both readers end at unspecified
    /// positions.
    fn prefix_matches(
        &self,
        path: &str,
        there: &mut (impl Read + Seek),
        here: &mut (impl Read + Seek),
        length: u64,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64),
    ) -> Result<bool> {
        here.rewind()?;
        let mut segments = Segments::new(here, length, SEGMENT_BYTES);
        let streamed = self.stream_digests(path, length, cancel, |digest| {
            progress(segments.check(digest, cancel)?);
            Ok(())
        });
        match streamed {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(error) if error.is::<Mismatch>() => return Ok(false),
            Err(error) => return Err(error),
        }
        // This server cannot hash its side: read it back instead.
        compare_bytes(there, here, length, cancel, progress)
    }

    /// Streams the SHA-256 digest of each `SEGMENT_BYTES` of the first
    /// `length` bytes of `path`, as this server computes them. Returns whether
    /// it delivered all of them: `false` when the server cannot run the
    /// command or prints something else. An error from `each` ends the stream.
    fn stream_digests(
        &self,
        path: &str,
        length: u64,
        cancel: &AtomicBool,
        mut each: impl FnMut([u8; 32]) -> Result<()>,
    ) -> Result<bool> {
        let expected = length.div_ceil(SEGMENT_BYTES);
        let mut received = 0;
        let mut line = Vec::new();
        let mut stopped = false;
        let result = self.exec_stream_idle(
            &digest_command(path, length),
            DIGEST_IDLE,
            cancel,
            |stream, bytes| {
                if !matches!(stream, CommandStream::Stdout) {
                    return Ok(());
                }
                for &byte in bytes {
                    if byte != b'\n' {
                        line.push(byte);
                        ensure!(line.len() <= 256, "Unexpected digest output");
                        continue;
                    }
                    let digest = parse_digest(&line)
                        .filter(|_| received < expected)
                        .context("Unexpected digest output")?;
                    line.clear();
                    received += 1;
                    each(digest).inspect_err(|_| stopped = true)?;
                }
                Ok(())
            },
        );
        match result {
            Ok(output) => Ok(output.exit_code == 0 && received == expected && line.is_empty()),
            Err(error)
                if stopped
                    || error.is::<TransferCancelled>()
                    || crate::connection::transport_error::is_connection_error(&error) =>
            {
                Err(error)
            }
            // The server refused the command or printed something else.
            Err(_) => Ok(false),
        }
    }

    /// Opens the remote partial for an upload: continues a matching partial
    /// or starts a new one. `input` is positioned at the returned offset, and
    /// `progress` receives the bytes verified before continuing.
    pub(crate) fn open_upload_partial(
        &self,
        remote: &str,
        identity: &Identity,
        input: &mut (impl Read + Seek),
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64),
    ) -> Result<(String, u64, ssh2::File)> {
        let sftp = self.sftp()?;
        let parent = remote_parent(remote)?;
        let name = identity.name();
        let partial = remote_child(parent, &name);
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
                    && self.prefix_matches(
                        &partial,
                        &mut SessionIo {
                            inner: &mut file,
                            session: &self.session,
                        },
                        input,
                        resume_at,
                        cancel,
                        progress,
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

    /// Opens the local partial for a download of `remote`, which `input`
    /// reads: continues a matching partial or starts a new one. `input` is
    /// positioned at the returned offset, and `progress` receives the bytes
    /// verified before continuing.
    pub(crate) fn open_download_partial(
        &self,
        remote: &str,
        local: &Path,
        identity: &Identity,
        input: &mut ssh2::File,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64),
    ) -> Result<(PathBuf, u64, fs::File)> {
        let parent = local_parent(local);
        let name = identity.name();
        let partial = parent.join(&name);
        match fs::symlink_metadata(&partial) {
            Ok(stat) if stat.is_file() && stat.len() <= identity.size => {
                let length = stat.len();
                let mut options = OpenOptions::new();
                options.read(true).write(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt;

                    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
                    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
                }
                let mut file = options
                    .open(&partial)
                    .context("Cannot open local partial file")?;
                let opened = file.metadata()?;
                ensure!(
                    opened.is_file() && opened.len() == length,
                    "Local partial file changed while opening it"
                );
                let resume_at = length.saturating_sub(DISCARD_BYTES);
                if resume_at > 0
                    && private_local_file(&file)?
                    && self.prefix_matches(
                        remote,
                        &mut SessionIo {
                            inner: &mut *input,
                            session: &self.session,
                        },
                        &mut file,
                        resume_at,
                        cancel,
                        progress,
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

    /// Removes partials older source versions left for the plan's
    /// destinations, listing each destination folder once. Best effort: a
    /// failure only leaves a hidden file behind.
    pub(crate) fn sweep_stale_partials(
        &self,
        direction: TransferDirection,
        plan: &TransferPlan,
        cancel: &AtomicBool,
    ) {
        let identities = plan
            .files
            .iter()
            .take_while(|_| !cancel.load(Ordering::Relaxed))
            .map(|file| {
                (
                    file,
                    Identity::for_file(&self.resume_scope, direction, file),
                )
            });
        match direction {
            TransferDirection::Upload => {
                let mut folders: HashMap<&str, Planned> = HashMap::new();
                for (file, identity) in identities {
                    if let Ok(parent) = remote_parent(&file.remote_path) {
                        folders
                            .entry(parent)
                            .or_default()
                            .insert(identity.prefix(), identity.name());
                    }
                }
                for (folder, planned) in folders {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    self.sweep_remote_folder(folder, &planned, cancel);
                }
            }
            TransferDirection::Download => {
                let mut folders: HashMap<&Path, Planned> = HashMap::new();
                for (file, identity) in identities {
                    folders
                        .entry(local_parent(&file.local_path))
                        .or_default()
                        .insert(identity.prefix(), identity.name());
                }
                for (folder, planned) in folders {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    sweep_local_folder(folder, &planned, cancel);
                }
            }
        }
    }

    fn sweep_remote_folder(&self, folder: &str, planned: &Planned, cancel: &AtomicBool) {
        let Ok(sftp) = self.sftp() else { return };
        let Ok(mut directory) = sftp.opendir(Path::new(folder)) else {
            return;
        };
        let mut found = Vec::new();
        for _ in 0..SWEEP_LIMIT {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let (name, stat) = match directory.readdir_bytes() {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                // Discard any candidates from a failed scan.
                Err(_) => return,
            };
            if let Ok(name) = String::from_utf8(name)
                && stat.is_file()
                && !stat.file_type().is_symlink()
                && stale(&name, planned)
            {
                found.push(name);
            }
        }
        drop(directory);
        for name in found {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let _ = sftp.unlink(Path::new(&remote_child(folder, &name)));
        }
    }

    /// Discards an interrupted download even while its SSH session is offline.
    pub fn discard_disconnected_download(
        profile: &ServerProfile,
        fingerprint: &str,
        file: &PlannedFile,
    ) -> Result<()> {
        if let Some(identity) = Identity::planned(
            &endpoint_scope(profile, fingerprint),
            TransferDirection::Download,
            file,
        ) {
            remove_local_partial(file, &identity)?;
        }
        Ok(())
    }

    /// Deletes the partial a planned file would resume from, after the user
    /// explicitly cancelled it. A missing partial is not an error.
    pub fn discard_partial(&self, direction: TransferDirection, file: &PlannedFile) -> Result<()> {
        let Some(identity) = Identity::planned(&self.resume_scope, direction, file) else {
            return Ok(());
        };
        match direction {
            TransferDirection::Upload => {
                let partial = remote_child(remote_parent(&file.remote_path)?, &identity.name());
                match self.sftp()?.unlink(Path::new(&partial)) {
                    Err(error) if error.code() != ErrorCode::SFTP(2) => {
                        Err(error).context("Cannot remove remote partial file")
                    }
                    _ => Ok(()),
                }
            }
            TransferDirection::Download => remove_local_partial(file, &identity),
        }
    }
}

fn remove_local_partial(file: &PlannedFile, identity: &Identity) -> Result<()> {
    match fs::remove_file(local_parent(&file.local_path).join(identity.name())) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(error).context("Cannot remove local partial file")
        }
        _ => Ok(()),
    }
}

fn sweep_local_folder(folder: &Path, planned: &Planned, cancel: &AtomicBool) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.take(SWEEP_LIMIT).flatten() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        if let Some(name) = entry.file_name().to_str()
            && stale(name, planned)
            && entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn identity(source: &str, size: u64, modified: Option<u64>) -> Identity {
        Identity {
            scope: "endpoint".into(),
            destination: "/srv/data/disk.img".into(),
            source: source.into(),
            size,
            modified,
        }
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
        let planned = Planned::from([(base.prefix(), name.clone())]);
        for other in [
            identity("/home/me/other.img", RESUME_MIN_BYTES, Some(10)),
            identity("/home/me/disk.img", RESUME_MIN_BYTES + 1, Some(10)),
            identity("/home/me/disk.img", RESUME_MIN_BYTES, Some(11)),
            identity("/home/me/disk.img", RESUME_MIN_BYTES, None),
        ] {
            let other = other.name();
            assert_ne!(name, other);
            // Same destination: an old version's partial is swept.
            assert!(stale(&other, &planned));
        }
        let elsewhere = Identity {
            destination: "/srv/data/other.img".into(),
            ..base
        }
        .name();
        // Another destination's partial, possibly in use by another transfer,
        // and the planned partial itself are kept.
        assert!(!stale(&elsewhere, &planned));
        assert!(!stale(&name, &planned));
        // Non-resume Arcnix files (random-name partials) are never swept.
        assert!(!stale(".arcnix-0123456789abcdef.part", &planned));
        assert!(!stale(".arcnix-new-ABCDEFGH", &planned));
    }

    #[test]
    fn planned_identities_match_the_copy_direction() {
        let file = PlannedFile {
            relative_path: "disk.img".into(),
            local_path: PathBuf::from("/home/me/disk.img"),
            remote_path: "/srv/data/disk.img".into(),
            size: RESUME_MIN_BYTES,
            source_modified: Some(10),
            relay: None,
        };
        let upload = Identity::planned("endpoint", TransferDirection::Upload, &file).unwrap();
        assert_eq!(
            upload.name(),
            identity(
                &digest(&[file.local_path.as_os_str().as_encoded_bytes()]),
                RESUME_MIN_BYTES,
                Some(10)
            )
            .name()
        );
        let download = Identity::planned("endpoint", TransferDirection::Download, &file).unwrap();
        assert_ne!(upload.name(), download.name());
        let other =
            Identity::planned("other endpoint", TransferDirection::Download, &file).unwrap();
        assert_ne!(other.name(), download.name());
        let small = PlannedFile {
            size: RESUME_MIN_BYTES - 1,
            ..file
        };
        assert!(Identity::planned("endpoint", TransferDirection::Upload, &small).is_none());
    }

    #[test]
    fn relayed_identities_bind_the_source_server() {
        let relayed = |server: &str| PlannedFile {
            relative_path: "disk.img".into(),
            local_path: PathBuf::new(),
            remote_path: "/srv/data/disk.img".into(),
            size: RESUME_MIN_BYTES,
            source_modified: Some(10),
            relay: Some(crate::files::transfer::RelaySource {
                server_id: server.into(),
                path: "/home/me/disk.img".into(),
            }),
        };
        let name = |file: &PlannedFile| {
            Identity::planned("endpoint", TransferDirection::Upload, file)
                .unwrap()
                .name()
        };
        let first = name(&relayed("first"));
        // Same destination prefix, so a relay sweeps an upload's stale partial.
        assert_eq!(first[..PREFIX_LEN], name(&relayed("second"))[..PREFIX_LEN]);
        assert_ne!(first, name(&relayed("second")));
        let upload = PlannedFile {
            local_path: PathBuf::from("/home/me/disk.img"),
            relay: None,
            ..relayed("first")
        };
        assert_ne!(first, name(&upload));
    }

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

    /// Compares the first `length` bytes byte by byte, with the progress reports.
    fn compare(
        source: &[u8],
        partial: &[u8],
        length: usize,
        cancel: &AtomicBool,
    ) -> (Result<bool>, Vec<u64>) {
        let mut reports = Vec::new();
        let result = compare_bytes(
            &mut Cursor::new(partial),
            &mut Cursor::new(source),
            length as u64,
            cancel,
            &mut |verified| reports.push(verified),
        );
        (result, reports)
    }

    #[test]
    fn byte_comparison_checks_every_kept_byte_and_reports_progress() -> Result<()> {
        let source = vec![42; 2 * 1024 * 1024 + 17];
        let length = source.len() - 1;
        let cancel = AtomicBool::new(false);
        let mut partial = source.clone();
        // Only the kept bytes count.
        partial[length] ^= 1;
        let (matched, reports) = compare(&source, &partial, length, &cancel);
        assert!(matched?);
        // Every chunk is reported, including the last short one.
        assert_eq!(reports.len(), length.div_ceil(VERIFY_CHUNK));
        assert_eq!(reports[0], VERIFY_CHUNK as u64);
        assert_eq!(reports.last(), Some(&(length as u64)));
        for offset in [0, VERIFY_CHUNK, length - 1] {
            partial[offset] ^= 1;
            let (matched, reports) = compare(&source, &partial, length, &cancel);
            assert!(!matched?);
            // Progress stops before the chunk that differs.
            let verified = reports.last().copied().unwrap_or(0);
            assert_eq!(verified, (offset - offset % VERIFY_CHUNK) as u64);
            partial[offset] ^= 1;
        }
        assert!(
            compare(&source, &partial[..length - 1], length, &cancel)
                .0
                .is_err()
        );
        cancel.store(true, Ordering::Relaxed);
        let (result, _) = compare(&source, &partial, length, &cancel);
        assert!(result.unwrap_err().is::<TransferCancelled>());
        Ok(())
    }

    #[test]
    fn segment_digests_are_checked_in_order_up_to_the_first_difference() -> Result<()> {
        const SEGMENT: usize = 4096;
        let data: Vec<u8> = (0..3 * SEGMENT + 100).map(|i| (i % 251) as u8).collect();
        // The kept bytes end inside the last segment.
        let length = data.len() - 50;
        let digest =
            |range: std::ops::Range<usize>| -> [u8; 32] { Sha256::digest(&data[range]).into() };
        let digests = [
            digest(0..SEGMENT),
            digest(SEGMENT..2 * SEGMENT),
            digest(2 * SEGMENT..3 * SEGMENT),
            digest(3 * SEGMENT..length),
        ];
        let cancel = AtomicBool::new(false);
        let check = |reader: &mut Cursor<&[u8]>, digests: &[[u8; 32]]| -> Result<Vec<u64>> {
            let mut segments = Segments::new(reader, length as u64, SEGMENT as u64);
            digests
                .iter()
                .map(|digest| segments.check(*digest, &cancel))
                .collect()
        };
        let reports = check(&mut Cursor::new(data.as_slice()), &digests)?;
        let ends = [SEGMENT, 2 * SEGMENT, 3 * SEGMENT, length].map(|end| end as u64);
        assert_eq!(reports, ends);
        // A server that sends more digests than segments is refused.
        let mut extra = digests.to_vec();
        extra.push(digests[0]);
        assert!(
            !check(&mut Cursor::new(data.as_slice()), &extra)
                .unwrap_err()
                .is::<Mismatch>()
        );

        // A segment that differs stops the comparison.
        let error =
            check(&mut Cursor::new(data.as_slice()), &[digests[0], digests[2]]).unwrap_err();
        assert!(error.is::<Mismatch>());
        // Missing bytes are an error, never a match.
        let error = check(&mut Cursor::new(&data[..100]), &digests).unwrap_err();
        assert!(!error.is::<Mismatch>());
        cancel.store(true, Ordering::Relaxed);
        let error = check(&mut Cursor::new(data.as_slice()), &digests).unwrap_err();
        assert!(error.is::<TransferCancelled>());
        Ok(())
    }

    #[test]
    fn digest_lines_are_parsed_strictly() {
        let hex = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let empty: [u8; 32] = Sha256::digest(b"").into();
        for line in [format!("{hex}  -"), hex.into(), hex.to_uppercase()] {
            assert_eq!(parse_digest(line.as_bytes()), Some(empty), "{line}");
        }
        for line in [
            &hex[..63],
            &format!("{hex}0"),
            &format!("+{}", &hex[1..]),
            "",
            "Arcnix isolated SSH fixture",
        ] {
            assert_eq!(parse_digest(line.as_bytes()), None, "{line}");
        }
    }

    #[test]
    fn digest_commands_pass_the_quoted_path_to_a_fixed_script() {
        let command = digest_command("/srv/it's here/disk.img", 5);
        let (header, invocation) = command.split_once('\n').unwrap();
        assert_eq!(header, "# arcnix:transfer:digest");
        let script = crate::automation::remote_tasks::quote(DIGEST_SCRIPT);
        assert_eq!(
            invocation,
            format!(
                "exec /bin/sh -c {script} arcnix-digest '/srv/it'\\''s here/disk.img' 5 {SEGMENT_BYTES}"
            )
        );
    }

    /// Runs the digest script with this system's shell and tools.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_digest_script_hashes_each_segment_of_the_kept_bytes() -> Result<()> {
        const MIB: usize = 1024 * 1024;
        let directory = std::env::temp_dir().join(format!("arcnix-digest-{}", new_id()));
        fs::create_dir(&directory)?;
        let file = directory.join("disk.img");
        let data: Vec<u8> = (0..3 * MIB + 100).map(|i| (i * 31 % 251) as u8).collect();
        fs::write(&file, &data)?;
        let run = |path: &Path, length: usize| {
            std::process::Command::new("/bin/sh")
                .args(["-c", DIGEST_SCRIPT, "arcnix-digest"])
                .arg(path)
                .args([length.to_string(), MIB.to_string()])
                .output()
        };
        // The kept bytes end inside a MiB.
        let length = 2 * MIB + 17;
        let output = run(&file, length)?;
        assert!(output.status.success(), "{output:?}");
        let digests: Vec<_> = output
            .stdout
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(parse_digest)
            .collect();
        let expected: Vec<_> = [0..MIB, MIB..2 * MIB, 2 * MIB..length]
            .into_iter()
            .map(|range| Some(Sha256::digest(&data[range]).into()))
            .collect();
        assert_eq!(digests, expected);

        std::os::unix::fs::symlink(&file, directory.join("link"))?;
        assert_eq!(run(&directory.join("link"), length)?.status.code(), Some(3));
        fs::remove_dir_all(&directory)?;
        Ok(())
    }
}
