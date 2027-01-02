//! Blocking SSH/SFTP primitives, intended to run on the application worker.
//! A pending handshake never sends authentication credentials until trust is checked.
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use sha2::{Digest, Sha256};
use ssh2::{ErrorCode, MethodType, OpenFlags, OpenType, RenameFlags, Session, Sftp};
use zeroize::Zeroizing;

use crate::config::model::{
    AuthMethod, CommandOutput, FileEntry, ServerInfo, ServerProfile, TransferDirection, new_id,
};
use crate::files::transfer::{
    ConflictAction, PlannedFile, TransferConflict, TransferPlan, TransferSummary,
};

#[path = "remote_direct.rs"]
mod direct;
#[path = "remote_file_actions.rs"]
mod file_actions;
#[path = "remote_file_admin.rs"]
mod file_admin;
#[path = "remote_file_pager.rs"]
mod file_pager;
#[path = "remote_password_auth.rs"]
mod password_auth;
#[path = "remote_recycle.rs"]
mod recycle;
#[path = "remote_relay.rs"]
mod relay;
#[path = "remote_resume.rs"]
mod resume;
pub use direct::DirectCopy;
pub use file_actions::{DesktopDrop, FileAction, is_archive_name};
pub use file_admin::{
    AdminTextRetry, ManagedFileRetry, PermissionsRetry, SudoPasswordRequired,
    file_permission_denied,
};
pub use file_pager::{EditorSession, RemoteEditor};

const TIMEOUT: Duration = Duration::from_secs(15);
const OUTPUT_LIMIT: usize = 1024 * 1024;
const TREE_DEPTH_LIMIT: usize = 64;
const TREE_ENTRY_LIMIT: usize = 100_000;
const STREAM_TAIL_LIMIT: usize = 256 * 1024;

#[derive(Debug)]
pub struct DirectoryListing {
    pub path: String,
    pub entries: Vec<FileEntry>,
    pub skipped_unsupported: usize,
}

const TRANSFER_CHUNK_SIZE: usize = 512 * 1024;
const DOCUMENT_CHUNK_SIZE: usize = 256 * 1024;

// Read the wire name before any client-OS path conversion. Browsing may
// report skipped names, but recursive operations must fail on incomplete trees.
fn next_child(directory: &mut ssh2::File) -> Result<Option<(Vec<u8>, ssh2::FileStat)>> {
    while let Some((name, stat)) = directory.readdir_bytes()? {
        if name == b"." || name == b".." {
            continue;
        }
        ensure!(
            !name.is_empty() && !name.contains(&b'/') && !name.contains(&0),
            "Invalid remote filename"
        );
        return Ok(Some((name, stat)));
    }
    Ok(None)
}

fn addressable_name(bytes: Vec<u8>) -> Option<String> {
    // On Windows ssh2 translates a backslash into a directory separator.
    String::from_utf8(bytes)
        .ok()
        .filter(|name| !name.contains('\\'))
}

struct DeleteFiles<'a>(&'a Sftp);
fn deletion_stamp(stat: ssh2::FileStat) -> crate::files::deletion::Stamp {
    use crate::files::deletion::Kind;
    let kind = if stat.file_type().is_symlink() {
        Kind::Link
    } else if stat.is_dir() {
        Kind::Directory
    } else {
        Kind::File
    };
    crate::files::deletion::Stamp {
        kind,
        size: stat.size.unwrap_or(0),
        modified: stat.mtime,
    }
}
impl crate::files::deletion::FileSystem for DeleteFiles<'_> {
    fn normalize(&self, path: &str) -> Result<PathBuf> {
        validate_path(path)?;
        ensure!(
            path.starts_with('/')
                && path != "/"
                && !path.contains('\\')
                && path
                    .split('/')
                    .skip(1)
                    .all(|part| !part.is_empty() && part != "." && part != ".."),
            "Deletion requires an absolute non-root remote path without traversal"
        );
        Ok(PathBuf::from(path))
    }
    fn stat(&self, path: &Path) -> Result<crate::files::deletion::Stamp> {
        let stat = self.0.lstat(path)?;
        Ok(deletion_stamp(stat))
    }
    fn children(&self, path: &Path) -> Result<Vec<PathBuf>> {
        Ok(self
            .children_stamped(path, &|| Ok(()))?
            .into_iter()
            .map(|(path, _)| path)
            .collect())
    }
    fn children_stamped(
        &self,
        path: &Path,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<(PathBuf, crate::files::deletion::Stamp)>> {
        let mut entries = Vec::new();
        let mut directory = self.0.opendir(path)?;
        loop {
            check()?;
            let Some((child, stat)) =
                next_child(&mut directory).context("Cannot list directory for deletion")?
            else {
                break;
            };
            let name = addressable_name(child)
                .with_context(|| format!("Unsupported remote child name in {}", path.display()))?;
            entries.push((path.join(name), deletion_stamp(stat)));
            ensure!(
                entries.len() < TREE_ENTRY_LIMIT,
                "Directory exceeds deletion limits"
            );
        }
        Ok(entries)
    }
    fn remove(&self, path: &Path, kind: crate::files::deletion::Kind) -> Result<()> {
        if kind == crate::files::deletion::Kind::Directory {
            self.0.rmdir(path)?;
        } else {
            self.0.unlink(path)?;
        }
        Ok(())
    }
}

/// The input of [`RemoteSession::exec_stream_staged`]: parts staged while the command runs.
#[derive(Default)]
pub(crate) struct StagedInput {
    parts: std::cell::RefCell<std::collections::VecDeque<Zeroizing<Vec<u8>>>>,
    closed: std::cell::Cell<bool>,
}

impl StagedInput {
    /// Writes `part` after what was staged before.
    pub(crate) fn push(&self, part: Zeroizing<Vec<u8>>) {
        self.parts.borrow_mut().push_back(part);
    }
    /// Ends the input once everything staged was written.
    pub(crate) fn close(&self) {
        self.closed.set(true);
    }
    fn take(&self) -> Option<Zeroizing<Vec<u8>>> {
        self.parts.borrow_mut().pop_front()
    }
    fn is_done(&self) -> bool {
        self.closed.get() && self.parts.borrow().is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandStream {
    Stdout,
    Stderr,
}

struct BlockingRestore<'a> {
    session: &'a Session,
    blocking: bool,
}
impl Drop for BlockingRestore<'_> {
    fn drop(&mut self) {
        self.session.set_blocking(self.blocking);
    }
}

#[derive(Default)]
struct OutputTail {
    bytes: std::collections::VecDeque<u8>,
    truncated: bool,
}
impl OutputTail {
    fn push(&mut self, bytes: &[u8]) {
        self.bytes.extend(bytes);
        if self.bytes.len() > STREAM_TAIL_LIMIT {
            self.bytes.drain(..self.bytes.len() - STREAM_TAIL_LIMIT);
            self.truncated = true;
        }
    }
    fn text(self) -> String {
        let bytes: Vec<_> = self.bytes.into_iter().collect();
        let text = String::from_utf8_lossy(&bytes);
        if self.truncated {
            format!("[Earlier output omitted; showing last 256 KiB]\n{text}")
        } else {
            text.into_owned()
        }
    }
}

fn stream_deadline(deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(
            io::Error::new(io::ErrorKind::TimedOut, "Remote command deadline exceeded").into(),
        );
    }
    Ok(())
}
fn stream_retry_checked<T>(
    deadline: Instant,
    check: &dyn Fn() -> Result<()>,
    mut operation: impl FnMut() -> std::result::Result<T, ssh2::Error>,
) -> Result<T> {
    loop {
        stream_deadline(deadline)?;
        check()?;
        match operation() {
            Ok(value) => return Ok(value),
            Err(error) if error.code() == ErrorCode::Session(-37) => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(error) => return Err(error.into()),
        }
    }
}

struct TreeEntry {
    relative: String,
    directory: bool,
    size: u64,
    modified: Option<u64>,
}

/// A scanned remote transfer source.
enum RemoteSource {
    File { size: u64, modified: Option<u64> },
    Folder(TreePlan),
}

#[derive(Default)]
struct TreePlan {
    entries: Vec<TreeEntry>,
    total: u64,
}

impl TreePlan {
    fn push(
        &mut self,
        relative: String,
        directory: bool,
        size: u64,
        modified: Option<u64>,
    ) -> Result<()> {
        ensure!(
            self.entries.len() < TREE_ENTRY_LIMIT,
            "目录超过 {TREE_ENTRY_LIMIT} 个项目"
        );
        self.total = self.total.checked_add(size).context("目录文件总大小溢出")?;
        self.entries.push(TreeEntry {
            relative,
            directory,
            size,
            modified,
        });
        Ok(())
    }
}

#[derive(Debug)]
pub struct TransferCancelled;
impl std::fmt::Display for TransferCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Transfer cancelled")
    }
}
impl std::error::Error for TransferCancelled {}

pub struct PendingConnection {
    session: Session,
    profile: ServerProfile,
    fingerprint: String,
    /// The address this handshake reached, so a follow-up check of the
    /// server's key offer talks to the same machine.
    peer: Option<SocketAddr>,
    /// The connection's socket, kept only to shut it down from another thread.
    socket: Option<TcpStream>,
}

/// Shuts a session's connection down from any thread, at once and without waiting for the
/// session, which is unusable after. Every later socket call of the session fails at once. One
/// already waiting on the socket returns at once on Unix; on Windows, where a shutdown does not
/// wake a waiting call, it returns at the session's timeout (the profile's, 3 to 120 seconds).
pub struct Interrupter(TcpStream);

impl Interrupter {
    pub fn interrupt(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileLocation {
    pub name: &'static str,
    pub path: String,
}

pub struct RemoteSession {
    resume_scope: String,
    session: Session,
    /// The connection's socket, kept only to shut it down from another thread.
    socket: Option<TcpStream>,
    sftp: Option<Sftp>,
    overwrite_rename_unsupported: AtomicBool,
    pub(super) host_os: std::sync::OnceLock<crate::connection::host::HostOs>,
    connection_id: std::sync::OnceLock<String>,
}

/// The server presented a different key than the one trusted for its address.
/// Callers can downcast to offer an explicit, user-confirmed replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyChanged {
    pub expected: String,
    pub observed: String,
    /// The key type of `observed`, such as `ssh-ed25519`, when negotiated.
    pub key_type: Option<String>,
    /// False when a key type could not be checked (a timeout or dropped
    /// connection), so the saved key may still be valid.
    pub complete: bool,
}

impl std::fmt::Display for HostKeyChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SSH host key changed. Saved: {}; current: {}. Authentication was not attempted. Verify the server identity through a trusted channel.",
            self.expected, self.observed
        )
    }
}

impl std::error::Error for HostKeyChanged {}

/// RSA signature variants use the same host key blob. A certificate and a
/// plain key have distinct blobs, even when their public key material matches.
fn host_key_family(algorithm: &str) -> &str {
    match algorithm {
        "rsa-sha2-256" | "rsa-sha2-512" => "ssh-rsa",
        "rsa-sha2-256-cert-v01@openssh.com" | "rsa-sha2-512-cert-v01@openssh.com" => {
            "ssh-rsa-cert-v01@openssh.com"
        }
        family => family,
    }
}

/// Real KEXINIT packets are a few KiB; this bounds a hostile server's memory.
const MAX_KEXINIT_PACKET: usize = 35_000;
const KEY_OFFER_BUDGET: Duration = Duration::from_secs(3);

/// Bounds every read by one overall deadline, not a fresh timeout per read.
struct DeadlineReader<'a> {
    socket: &'a TcpStream,
    deadline: Instant,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or(io::ErrorKind::TimedOut)?;
        self.socket.set_read_timeout(Some(remaining))?;
        (&*self.socket).read(buf)
    }
}

/// The host key algorithms a server offers, from the cleartext KEXINIT it
/// sends before any key exchange. libssh2 reports a type the server lacks
/// and a timed-out or dropped exchange with the same error (-5), so only
/// the offer itself shows which keys a search left unchecked.
fn offered_host_key_algorithms(peer: SocketAddr, deadline: Instant) -> Result<Vec<String>> {
    // A server that waits for our KEXINIT, or sends slowly, only makes the
    // search incomplete; it must not hold the refusal much longer.
    let deadline = deadline.min(Instant::now() + KEY_OFFER_BUDGET);
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .context("SSH connection timed out")?;
    let socket = TcpStream::connect_timeout(&peer, remaining)?;
    socket.set_write_timeout(Some(remaining))?;
    (&socket).write_all(b"SSH-2.0-Arcnix\r\n")?;
    let reader = DeadlineReader {
        socket: &socket,
        deadline,
    };
    let mut reader = io::BufReader::new(reader).take((MAX_KEXINIT_PACKET + 8 * 1024) as u64);
    // RFC 4253 allows other lines before the identification string.
    loop {
        let mut line = Vec::new();
        reader.read_until(b'\n', &mut line)?;
        ensure!(line.ends_with(b"\n"), "SSH server sent no identification");
        if line.starts_with(b"SSH-") {
            ensure!(
                line.starts_with(b"SSH-2.0-") || line.starts_with(b"SSH-1.99-"),
                "SSH server does not support SSH 2"
            );
            break;
        }
    }
    let mut header = [0; 5];
    reader.read_exact(&mut header)?;
    let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let padding = usize::from(header[4]);
    ensure!(
        (2..=MAX_KEXINIT_PACKET).contains(&length) && padding < length,
        "Invalid SSH packet"
    );
    let mut packet = vec![0; length - 1];
    reader.read_exact(&mut packet)?;
    kexinit_host_key_algorithms(&packet[..length - 1 - padding])
}

fn kexinit_host_key_algorithms(payload: &[u8]) -> Result<Vec<String>> {
    const SSH_MSG_KEXINIT: u8 = 20;
    ensure!(
        payload.first() == Some(&SSH_MSG_KEXINIT),
        "SSH server sent no key exchange offer"
    );
    // Message byte and 16-byte cookie, then name-lists: key exchange first,
    // server host key algorithms second.
    let mut rest = payload
        .get(17..)
        .context("Truncated SSH key exchange offer")?;
    let mut list = &[][..];
    for _ in 0..2 {
        let length = rest
            .get(..4)
            .map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize)
            .context("Truncated SSH key exchange offer")?;
        let end = length
            .checked_add(4)
            .filter(|end| *end <= rest.len())
            .context("Truncated SSH key exchange offer")?;
        list = &rest[4..end];
        rest = &rest[end..];
    }
    Ok(std::str::from_utf8(list)
        .context("Invalid SSH host key algorithm list")?
        .split(',')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect())
}

impl PendingConnection {
    pub fn open(profile: &ServerProfile) -> Result<Self> {
        let settings = profile.connection.unwrap_or_default();
        settings.validate()?;
        Self::open_with_host_key_preference(
            profile,
            None,
            Instant::now() + Duration::from_secs(settings.timeout_seconds.into()),
            None,
        )
    }

    /// Re-negotiate the previously trusted host key when crypto backends have
    /// different defaults. Never trusts a different key or sends credentials.
    pub fn open_for_known_host(profile: &ServerProfile, expected: &str) -> Result<Self> {
        Self::search_known_host(profile, expected, false)
    }

    /// Like [`Self::open_for_known_host`], but on a mismatch also reads the
    /// server's key offer so [`HostKeyChanged::complete`] can be true. For the
    /// interactive connection that offers a replacement; background
    /// connections skip the extra connection.
    pub fn open_for_known_host_to_replace(profile: &ServerProfile, expected: &str) -> Result<Self> {
        Self::search_known_host(profile, expected, true)
    }

    fn search_known_host(
        profile: &ServerProfile,
        expected: &str,
        read_offer: bool,
    ) -> Result<Self> {
        let settings = profile.connection.unwrap_or_default();
        settings.validate()?;
        let deadline = Instant::now() + Duration::from_secs(settings.timeout_seconds.into());
        let initial = Self::open_with_host_key_preference(profile, None, deadline, None)?;
        if initial.fingerprint == expected {
            return Ok(initial);
        }
        let observed = initial.fingerprint.clone();
        let method = initial
            .session
            .methods(MethodType::HostKey)
            .map(str::to_owned);
        let supported = initial.session.supported_algs(MethodType::HostKey)?;
        let peer = initial.peer;
        drop(initial);
        let mut checked = std::collections::HashSet::new();
        checked.extend(method.as_deref().map(host_key_family).map(str::to_owned));
        // RSA SHA-2 signatures use the same RSA public key/fingerprint as the
        // old backend. Do not re-enable SHA-1/DSA to recover a historical pin.
        for preference in [
            "rsa-sha2-512,rsa-sha2-256",
            "ecdsa-sha2-nistp256",
            "ecdsa-sha2-nistp384",
            "ecdsa-sha2-nistp521",
            "ssh-ed25519",
        ] {
            if preference
                .split(',')
                .any(|item| Some(item) == method.as_deref())
                || !preference.split(',').any(|item| supported.contains(&item))
            {
                continue;
            }
            if Instant::now() >= deadline {
                break;
            }
            // A failure leaves this type unchecked; the offer below decides
            // whether the server actually has such a key.
            if let Ok(candidate) =
                Self::open_with_host_key_preference(profile, Some(preference), deadline, peer)
            {
                if candidate.fingerprint == expected {
                    return Ok(candidate);
                }
                checked.extend(
                    candidate
                        .session
                        .methods(MethodType::HostKey)
                        .map(host_key_family)
                        .map(str::to_owned),
                );
            }
        }
        // Read only now, when the connection is refused anyway. Complete
        // means every key the server offers was compared, including types
        // this client cannot negotiate.
        let complete = read_offer
            && peer
                .and_then(|peer| offered_host_key_algorithms(peer, deadline).ok())
                .is_some_and(|offered| {
                    !offered.is_empty()
                        && offered
                            .iter()
                            .all(|algorithm| checked.contains(host_key_family(algorithm)))
                });
        Err(HostKeyChanged {
            expected: expected.to_owned(),
            observed,
            key_type: method.as_deref().map(host_key_family).map(str::to_owned),
            complete,
        }
        .into())
    }

    /// `address` pins the connection to an already reached address instead
    /// of resolving the host again.
    fn open_with_host_key_preference(
        profile: &ServerProfile,
        preference: Option<&str>,
        deadline: Instant,
        address: Option<SocketAddr>,
    ) -> Result<Self> {
        ensure!(
            !profile.host.trim().is_empty() && profile.port != 0,
            "Host and nonzero port are required"
        );
        let host = profile
            .host
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']');
        #[cfg(not(windows))]
        ensure!(
            profile.available_on_this_platform(),
            "Local WSL connections require Windows"
        );
        #[cfg(windows)]
        let (host, wsl_keys) = match &profile.wsl_distribution {
            Some(distribution) => {
                ensure!(
                    profile.wsl_use_ssh,
                    "Open this local WSL profile in its direct workspace"
                );
                ensure!(
                    profile.host == crate::connection::wsl::profile_host(distribution)?,
                    "Invalid WSL profile address"
                );
                (
                    "127.0.0.1",
                    Some(crate::connection::wsl::host_keys(distribution, deadline)?),
                )
            }
            None => (host, None),
        };
        let port = profile.port;
        let addresses = match address {
            Some(address) => vec![address],
            None => {
                let (resolved, receiver) = std::sync::mpsc::sync_channel(1);
                let hostname = host.to_owned();
                std::thread::spawn(move || {
                    let result = (hostname.as_str(), port)
                        .to_socket_addrs()
                        .map(|addresses| addresses.collect::<Vec<_>>());
                    let _ = resolved.send(result);
                });
                receiver
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .context("SSH name resolution timed out")?
                    .context("Cannot resolve SSH host")?
            }
        };
        let mut last_error = None;
        let mut socket = None;
        for addr in addresses {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .context("SSH connection timed out")?;
            match TcpStream::connect_timeout(&addr, remaining) {
                Ok(stream) => {
                    socket = Some(stream);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let socket = socket.ok_or_else(|| {
            #[cfg(windows)]
            if wsl_keys.is_some() {
                return anyhow::anyhow!("Cannot reach WSL SSH on 127.0.0.1:{port}. Check the SSH service, port and Windows localhost forwarding.");
            }
            anyhow::anyhow!(
                "Cannot connect to SSH server: {}",
                last_error
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "no resolved addresses".into())
            )
        })?;
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .context("SSH connection timed out")?;
        socket.set_read_timeout(Some(remaining))?;
        socket.set_write_timeout(Some(remaining))?;
        let mut session = Session::new()?;
        session.set_timeout(remaining.as_millis().clamp(1, u32::MAX as u128) as u32);
        if let Some(preference) = preference {
            session.method_pref(MethodType::HostKey, preference)?;
        }
        #[cfg(windows)]
        if let Some(name) = &profile.wsl_distribution {
            session.set_tcp_stream(crate::connection::wsl::keep_running(
                name,
                socket.try_clone()?,
            )?);
        } else {
            session.set_tcp_stream(socket.try_clone()?);
        }
        #[cfg(not(windows))]
        session.set_tcp_stream(socket.try_clone()?);
        session.handshake().context("SSH handshake failed")?;
        // The shared deadline bounds key discovery, not later authentication or
        // file operations on the successfully matched connection.
        let settings = profile.connection.unwrap_or_default();
        let timeout = Duration::from_secs(settings.timeout_seconds.into());
        socket.set_read_timeout(Some(timeout))?;
        socket.set_write_timeout(Some(timeout))?;
        session.set_timeout(settings.timeout_seconds * 1000);
        let (key, _) = session.host_key().context("Server supplied no host key")?;
        #[cfg(windows)]
        if let Some(keys) = wsl_keys {
            ensure!(
                keys.iter().any(|candidate| candidate == key),
                "SSH host key does not belong to the selected WSL distribution. Check the localhost port."
            );
        }
        let fingerprint = format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(key)));
        Ok(Self {
            session,
            profile: profile.clone(),
            fingerprint,
            peer: socket.peer_addr().ok(),
            socket: Some(socket),
        })
    }
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
    pub fn authenticate(
        mut self,
        secret: &str,
        expected_fingerprint: &str,
    ) -> Result<RemoteSession> {
        let resume_scope = resume::endpoint_scope(&self.profile, expected_fingerprint);
        let socket = self.socket.take();
        let session = self.authenticate_transport(secret, expected_fingerprint)?;
        let sftp = match session.sftp() {
            Ok(sftp) => Some(sftp),
            Err(error) => {
                let error = anyhow::Error::new(error).context("Cannot start SFTP subsystem");
                if crate::connection::transport_error::is_connection_error(&error) {
                    return Err(error);
                }
                None
            }
        };
        Ok(RemoteSession {
            resume_scope,
            session,
            socket,
            sftp,
            overwrite_rename_unsupported: AtomicBool::new(false),
            host_os: Default::default(),
            connection_id: Default::default(),
        })
    }

    pub(crate) fn authenticate_transport(
        self,
        secret: &str,
        expected_fingerprint: &str,
    ) -> Result<Session> {
        ensure!(
            self.fingerprint == expected_fingerprint,
            "SSH host key mismatch; authentication was not attempted"
        );
        ensure!(
            !self.profile.username.trim().is_empty(),
            "SSH username is required"
        );
        match self.profile.auth {
            AuthMethod::Password => {
                password_auth::authenticate(&self.session, &self.profile.username, secret)?;
            }
            AuthMethod::PrivateKey => {
                let key = self
                    .profile
                    .private_key
                    .as_ref()
                    .context("Private key path is required")?;
                ensure!(
                    fs::metadata(key)
                        .context("Cannot access SSH private key file")?
                        .is_file(),
                    "SSH private key path must be a file"
                );
                self.session
                    .userauth_pubkey_file(
                        &self.profile.username,
                        None,
                        key,
                        if secret.is_empty() {
                            None
                        } else {
                            Some(secret)
                        },
                    )
                    .map_err(|error| {
                        let reason = match error.code() {
                            ErrorCode::Session(-18 | -19) => {
                                "Server rejected the SSH key; check the username and authorized_keys"
                            }
                            ErrorCode::Session(-16 | -48) => {
                                "Cannot load SSH private key; check the file format and passphrase"
                            }
                            _ => {
                                "SSH private key authentication failed; check the key file, passphrase and server authentication policy"
                            }
                        };
                        anyhow::Error::new(error).context(reason)
                    })?;
            }
        }
        ensure!(self.session.authenticated(), "SSH authentication failed");
        let settings = self.profile.connection.unwrap_or_default();
        self.session.set_keepalive(true, settings.keepalive_seconds);
        Ok(self.session)
    }
}

impl RemoteSession {
    /// A handle that shuts this session's connection down from another thread, without waiting
    /// for whatever the session is doing.
    pub fn interrupter(&self) -> Option<Interrupter> {
        let socket = self.socket.as_ref()?.try_clone().ok()?;
        Some(Interrupter(socket))
    }

    pub(crate) fn connection_id(&self) -> &str {
        self.connection_id.get_or_init(new_id)
    }

    /// Open a regular file once for seekable, binary SFTP reads. The reported
    /// length belongs to this handle even if its directory entry is renamed.
    pub fn open_media(&self, path: &str) -> Result<(impl Read + io::Seek + use<>, u64)> {
        validate_path(path)?;
        let mut file = self.sftp()?.open(Path::new(path))?;
        let stat = file.stat()?;
        ensure!(stat.is_file(), "Expected a regular video file");
        let size = stat.size.context("Missing video file length")?;
        ensure!(size > 0, "Video file is empty");
        Ok((file, size))
    }

    /// Poll size/mtime on the existing SFTP session. Only sample the tail on
    /// initial attachment or growth; an idle viewer never opens the file here.
    pub fn poll_text_tail(
        &self,
        path: &str,
        previous: crate::files::text_files::TextSnapshot,
        stamp: Option<[u8; 32]>,
    ) -> Result<(crate::files::text_files::TextSnapshot, [u8; 32])> {
        use crate::files::deletion::FileSystem;
        use crate::files::text_files::TextSnapshot;
        let sftp = self.sftp()?;
        let path = DeleteFiles(sftp).normalize(path)?;
        let stat = sftp.lstat(&path)?;
        let size = stat.size.context("Missing file size")?;
        ensure!(
            stat.is_file()
                && size >= previous.size
                && (size != previous.size || stat.mtime == previous.modified),
            "Remote file changed. Reopen the file."
        );
        if let Some(stamp) = stamp
            && size == previous.size
        {
            return Ok((previous, stamp));
        }
        ensure!(
            sftp.realpath(&path)? == path,
            "Linked paths cannot be followed"
        );
        let mut file = sftp.open(&path)?;
        let result = crate::files::text_files::sample_tail(
            &mut file,
            TextSnapshot {
                size,
                modified: stat.mtime,
            },
            previous,
            stamp,
        )?;
        let after = file.stat()?;
        ensure!(
            after
                .size
                .is_some_and(|len| len > size || (len == size && after.mtime == stat.mtime)),
            "Remote file changed. Reopen the file."
        );
        Ok(result)
    }

    fn text_path(&self, path: &str) -> Result<PathBuf> {
        use crate::files::deletion::FileSystem;
        let files = DeleteFiles(self.sftp()?);
        let path = files.normalize(path)?;
        for parent in path.ancestors().skip(1).filter(|p| p.file_name().is_some()) {
            ensure!(
                files.stat(parent)?.kind == crate::files::deletion::Kind::Directory,
                "Linked parent is not supported"
            );
        }
        Ok(path)
    }

    pub fn read_text(
        &self,
        path: &str,
        check: impl Fn() -> Result<()>,
    ) -> Result<crate::files::text_files::Document> {
        check()?;
        let path = self.text_path(path)?;
        let before = self.sftp()?.lstat(&path)?;
        ensure!(
            before.is_file()
                && !before.file_type().is_symlink()
                && before
                    .size
                    .is_some_and(|n| n <= crate::files::text_files::LIMIT as u64),
            "Only regular UTF-8 files up to 1 MiB can be edited"
        );
        let mut file = self.sftp()?.open(&path)?;
        let mut bytes = Vec::new();
        let mut buffer = vec![0u8; DOCUMENT_CHUNK_SIZE];
        loop {
            check()?;
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            ensure!(
                bytes.len() + count <= crate::files::text_files::LIMIT,
                "Text file exceeds 1 MiB"
            );
            bytes.extend_from_slice(&buffer[..count]);
        }
        let after = self.sftp()?.lstat(&path)?;
        ensure!(
            before.size == after.size
                && before.mtime == after.mtime
                && before.perm == after.perm
                && before.uid == after.uid
                && before.gid == after.gid
                && after.is_file()
                && !after.file_type().is_symlink()
                && bytes.len() as u64 == before.size.unwrap_or(0),
            "Remote file changed while reading; reload it"
        );
        let mut document = crate::files::text_files::Document::decode(
            path_string(&path)?.replace('\\', "/"),
            bytes,
            before.mtime,
            before.perm.context("Remote permissions unavailable")? & 0o7777,
        )?;
        document.version.uid = before.uid;
        document.version.gid = before.gid;
        Ok(document)
    }
    pub fn save_text(
        &self,
        document: &crate::files::text_files::Document,
        content: &str,
        check: impl Fn() -> Result<()>,
    ) -> Result<crate::files::text_files::Document> {
        let bytes = document.encode(content)?;
        let current = self.read_text(&document.path, &check)?;
        ensure!(
            current.version == document.version,
            crate::connection::file_capabilities::VersionConflict(
                "Remote file changed since it was opened. Reload before saving; the file was not overwritten."
            )
        );
        self.publish_text(&document.path, &bytes, Some(&document.version), check)
    }

    pub fn save_text_as(
        &self,
        path: &str,
        bytes: &[u8],
        replace: Option<crate::files::text_files::TextSnapshot>,
        check: impl Fn() -> Result<()>,
    ) -> Result<crate::files::text_files::Document> {
        check()?;
        ensure!(
            bytes.len() <= crate::files::text_files::LIMIT,
            "Edited file exceeds 1 MiB"
        );
        let existing = if let Some(expected) = replace {
            let current = self.read_text(path, &check)?;
            ensure!(
                current.version.size == expected.size
                    && current.version.modified == expected.modified,
                "Remote file changed since it was selected"
            );
            Some(current.version)
        } else {
            self.text_path(path)?;
            self.ensure_absent(path)?;
            None
        };
        self.publish_text(path, bytes, existing.as_ref(), check)
    }

    /// Read a bounded regular file together with the revision used for optimistic saves.
    pub fn read_versioned_file(
        &self,
        path: &str,
        limit: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<(Vec<u8>, crate::files::text_files::Version)> {
        let checked = self.text_path(path)?;
        let stat = || self.sftp()?.lstat(&checked).map_err(anyhow::Error::from);
        let before = stat()?;
        use crate::connection::file_capabilities::BoundedFileReader;
        let bytes = self.read_file_while(path, limit, active)?;
        let after = stat()?;
        ensure!(
            before.size == after.size
                && before.perm == after.perm
                && before.uid == after.uid
                && before.gid == after.gid
                && before.mtime == after.mtime,
            ChangedWhileRead
        );
        ensure!(
            after.is_file() && after.size == Some(bytes.len() as u64),
            ChangedWhileRead
        );
        let version = crate::files::text_files::Version {
            hash: Sha256::digest(&bytes).into(),
            size: bytes.len() as u64,
            modified: after.mtime,
            mode: after.perm.context("Remote permissions unavailable")? & 0o7777,
            uid: after.uid,
            gid: after.gid,
        };
        Ok((bytes, version))
    }

    pub fn create_versioned_file(
        &self,
        path: &str,
        bytes: &[u8],
        limit: usize,
        check: impl Fn() -> Result<()>,
    ) -> Result<crate::files::text_files::Version> {
        ensure!(bytes.len() <= limit, "Document exceeds the upload limit.");
        check()?;
        self.text_path(path)?;
        // None selects the no-replace rename path, even if a destination appears during upload.
        self.publish_bytes(path, bytes, None, &check, |_| {}, || Ok(()))?;
        check()?;
        let (actual, version) = self.read_versioned_file(path, limit, &|| true)?;
        ensure!(actual == bytes, "The server copy changed. Reopen it.");
        Ok(version)
    }

    pub fn sync_versioned_file(
        &self,
        path: &str,
        bytes: &[u8],
        baseline: &crate::files::text_files::Version,
        limit: usize,
        check: impl Fn() -> Result<()>,
        progress: impl Fn(u64),
    ) -> Result<crate::files::text_files::Version> {
        ensure!(bytes.len() <= limit, "Document exceeds the upload limit.");
        check()?;
        let checked = self.text_path(path)?;
        let preflight = self.sftp()?.lstat(&checked)?;
        ensure!(
            stat_can_match_versioned_sync(&preflight, baseline, bytes.len())?,
            "The server file changed. Your cached copy was kept."
        );
        let verify = || -> Result<_> {
            check()?;
            Ok(self.read_versioned_file(path, limit, &|| true)?.1)
        };
        let current = verify()?;
        let hash: [u8; 32] = Sha256::digest(bytes).into();
        if current.hash == hash {
            // Also acknowledges a completed upload whose reply was lost.
            return Ok(current);
        }
        let unchanged = |current: &crate::files::text_files::Version| {
            ensure!(
                current == baseline,
                "The server file changed. Your cached copy was kept."
            );
            Ok(())
        };
        unchanged(&current)?;
        self.publish_bytes(path, bytes, Some(baseline), &check, progress, || {
            unchanged(&verify()?)
        })?;
        let published = verify()?;
        ensure!(
            published.hash == hash,
            "The server file changed. Your cached copy was kept."
        );
        Ok(published)
    }

    fn publish_text(
        &self,
        path: &str,
        bytes: &[u8],
        existing: Option<&crate::files::text_files::Version>,
        check: impl Fn() -> Result<()>,
    ) -> Result<crate::files::text_files::Document> {
        self.publish_bytes(path, bytes, existing, &check, |_| {}, || {
            if let Some(version) = existing {
                let latest = self.read_text(path, &check)?;
                ensure!(&latest.version == version,
                    crate::connection::file_capabilities::VersionConflict("Remote file changed during upload. Reload before saving; the file was not overwritten."));
            }
            Ok(())
        })?;
        self.read_text(path, &check)
            .context(file_admin::SavePublished)
    }

    fn publish_bytes(
        &self,
        path: &str,
        bytes: &[u8],
        existing: Option<&crate::files::text_files::Version>,
        check: &impl Fn() -> Result<()>,
        progress: impl Fn(u64),
        verify: impl Fn() -> Result<()>,
    ) -> Result<()> {
        let partial = remote_partial(path)?;
        let mut output = self.sftp()?.open_mode(
            Path::new(&partial),
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUSIVE,
            0o600,
            OpenType::File,
        )?;
        let result = (|| {
            let mut written = 0;
            progress(0);
            for chunk in bytes.chunks(DOCUMENT_CHUNK_SIZE) {
                check()?;
                output.write_all(chunk).map_err(|error| {
                    crate::connection::transport_error::stream_error(&self.session, error)
                })?;
                written += chunk.len() as u64;
                progress(written);
            }
            output.flush()?;
            output.close()?;
            check()?;
            if let Some(version) = existing {
                self.sftp()?
                    .setstat(
                        Path::new(&partial),
                        ssh2::FileStat {
                            size: None,
                            uid: version.uid,
                            gid: version.gid,
                            perm: None,
                            atime: None,
                            mtime: None,
                        },
                    )
                    .context(
                        "Cannot preserve remote file ownership; original file was not replaced",
                    )?;
                check()?;
                self.replace_remote_checked(&partial, path, verify)?;
            } else {
                self.rename(&partial, path)?;
            }
            Ok(())
        })();
        drop(output);
        if result.is_err() {
            let _ = self.sftp()?.unlink(Path::new(&partial));
        }
        result
    }
    pub fn keepalive(&self) -> Result<()> {
        self.session
            .keepalive_send()
            .context("SSH keepalive failed")?;
        Ok(())
    }
    fn into_ssh_session(self) -> Session {
        drop(self.sftp);
        self.session
    }

    /// Use only a dedicated SSH transport: PTY polling changes its blocking mode.
    pub fn into_terminal(
        self,
        columns: u32,
        rows: u32,
    ) -> Result<crate::connection::terminal::Pty> {
        crate::connection::terminal::Pty::open(self.into_ssh_session(), columns, rows)
    }
    /// Opens a fresh interactive shell in an exact absolute remote directory.
    /// The fixed bootstrap never writes commands into an existing terminal.
    pub fn into_terminal_here(
        self,
        columns: u32,
        rows: u32,
        directory: &str,
    ) -> Result<crate::connection::terminal::Pty> {
        crate::connection::terminal::validate_directory(directory)?;
        crate::connection::terminal::Pty::open_here(
            self.into_ssh_session(),
            columns,
            rows,
            directory,
        )
    }
    pub(crate) fn into_windows_terminal(
        self,
        columns: u32,
        rows: u32,
        profile: crate::connection::local_shells::WindowsProfile,
        directory: Option<&str>,
    ) -> Result<crate::connection::terminal::Pty> {
        let command =
            crate::connection::local_shells::remote_windows_profile_command(profile, directory)?;
        crate::connection::terminal::Pty::open_command(
            self.into_ssh_session(),
            columns,
            rows,
            Some(&command),
        )
    }
    pub fn into_terminal_persistent(
        self,
        columns: u32,
        rows: u32,
        id: &str,
        directory: Option<&str>,
    ) -> Result<crate::connection::terminal::Pty> {
        crate::connection::terminal::Pty::resume(
            self.into_ssh_session(),
            columns,
            rows,
            id,
            directory,
        )
    }
    pub fn sftp_available(&self) -> bool {
        self.sftp.is_some()
    }
    /// Upload a new private task artifact without creating a local plaintext file.
    pub fn put_private_task_file(&self, directory: &str, name: &str, bytes: &[u8]) -> Result<()> {
        ensure!(
            directory.starts_with('/')
                && matches!(name, "runner.py" | "request.json" | "candidate")
                && bytes.len() <= crate::maintenance::configurations::LIMIT,
            "Invalid configuration task artifact"
        );
        let path = format!("{directory}/{name}");
        let mut file = self.sftp()?.open_mode(
            Path::new(&path),
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUSIVE,
            0o600,
            OpenType::File,
        )?;
        file.write_all(bytes)?;
        file.flush()?;
        drop(file);
        Ok(())
    }
    fn sftp(&self) -> Result<&Sftp> {
        self.sftp
            .as_ref()
            .context("服务器未启用 SFTP，文件管理不可用；SSH 系统操作仍可使用")
    }

    /// Scans an upload and creates its directory structure before file workers
    /// start. The returned files can be copied on independent SSH connections.
    pub fn prepare_upload(
        &self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
    ) -> Result<TransferPlan> {
        check_cancel(cancel)?;
        validate_path(remote)?;
        let metadata = fs::symlink_metadata(local).context("Cannot inspect upload source")?;
        ensure!(!metadata.is_symlink(), "不传输符号链接");
        ensure!(
            metadata.is_dir() || metadata.is_file(),
            "Upload source must be a regular file or directory"
        );
        if metadata.is_file() {
            return Ok(TransferPlan {
                files: vec![PlannedFile {
                    relative_path: local
                        .file_name()
                        .context("Upload source has no filename")?
                        .to_string_lossy()
                        .into_owned(),
                    local_path: local.to_owned(),
                    remote_path: remote.to_owned(),
                    size: metadata.len(),
                    source_modified: local_modified(&metadata),
                    relay: None,
                }],
                total_bytes: metadata.len(),
                is_directory: false,
                merged_directory: false,
            });
        }
        let mut scanned = TreePlan::default();
        scan_local(local, "", 0, cancel, &mut scanned)?;
        let mut files = Vec::new();
        let mut directories = Vec::new();
        for item in &scanned.entries {
            check_cancel(cancel)?;
            let source = tree_local(local, &item.relative);
            let destination = tree_remote(remote, &item.relative);
            validate_path(&destination)?;
            let metadata = fs::symlink_metadata(&source)?;
            if item.directory {
                ensure!(
                    metadata.is_dir() && !metadata.is_symlink(),
                    "Source directory changed during transfer"
                );
                directories.push(destination);
            } else {
                ensure!(
                    metadata.is_file() && !metadata.is_symlink() && metadata.len() == item.size,
                    "Source file changed after directory scan"
                );
                files.push(PlannedFile {
                    relative_path: item.relative.clone(),
                    local_path: source,
                    remote_path: destination,
                    size: item.size,
                    source_modified: local_modified(&metadata),
                    relay: None,
                });
            }
        }
        check_cancel(cancel)?;
        let merged_directory = self.ensure_remote_directory(remote)?;
        for directory in directories {
            check_cancel(cancel)?;
            self.ensure_remote_directory(&directory)?;
        }
        Ok(TransferPlan {
            files,
            total_bytes: scanned.total,
            is_directory: true,
            merged_directory,
        })
    }

    /// Inspects a remote transfer source: a regular file, or a folder whose
    /// tree is scanned with names validated for the destination (local for a
    /// download) and whose subfolders are rechecked after the scan.
    fn scan_remote_source(
        &self,
        root: &str,
        for_download: bool,
        cancel: &AtomicBool,
    ) -> Result<RemoteSource> {
        check_cancel(cancel)?;
        validate_path(root)?;
        let metadata = self
            .sftp()?
            .lstat(Path::new(root))
            .context("Cannot inspect transfer source")?;
        ensure!(!metadata.file_type().is_symlink(), "不传输符号链接");
        ensure!(
            metadata.is_dir() || metadata.is_file(),
            "Transfer source must be a regular file or directory"
        );
        if metadata.is_file() {
            return Ok(RemoteSource::File {
                size: metadata.size.context("Remote file size unavailable")?,
                modified: metadata.mtime,
            });
        }
        let mut scanned = TreePlan::default();
        self.scan_remote_tree(root, "", 0, cancel, &mut scanned, for_download)?;
        for item in scanned.entries.iter().filter(|item| item.directory) {
            check_cancel(cancel)?;
            let metadata = self
                .sftp()?
                .lstat(Path::new(&tree_remote(root, &item.relative)))?;
            ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "Source directory changed during transfer"
            );
        }
        Ok(RemoteSource::Folder(scanned))
    }

    /// Prevalidates download names and types, then prepares all destination
    /// directories, including empty ones, before returning the file manifest.
    pub fn prepare_download(
        &self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
    ) -> Result<TransferPlan> {
        let scanned = match self.scan_remote_source(remote, true, cancel)? {
            RemoteSource::File { size, modified } => {
                return Ok(TransferPlan {
                    files: vec![PlannedFile {
                        relative_path: remote.rsplit('/').next().unwrap_or(remote).to_owned(),
                        local_path: local.to_owned(),
                        remote_path: remote.to_owned(),
                        size,
                        source_modified: modified,
                        relay: None,
                    }],
                    total_bytes: size,
                    is_directory: false,
                    merged_directory: false,
                });
            }
            RemoteSource::Folder(scanned) => scanned,
        };
        let mut files = Vec::new();
        let mut directories = Vec::new();
        for item in &scanned.entries {
            check_cancel(cancel)?;
            let source = tree_remote(remote, &item.relative);
            let destination = tree_local(local, &item.relative);
            if item.directory {
                directories.push(destination);
            } else {
                files.push(PlannedFile {
                    relative_path: item.relative.clone(),
                    local_path: destination,
                    remote_path: source,
                    size: item.size,
                    source_modified: item.modified,
                    relay: None,
                });
            }
        }
        check_cancel(cancel)?;
        let merged_directory = ensure_local_directory(local)?;
        for directory in directories {
            check_cancel(cancel)?;
            ensure_local_directory(&directory)?;
        }
        Ok(TransferPlan {
            files,
            total_bytes: scanned.total,
            is_directory: true,
            merged_directory,
        })
    }

    /// Rechecks the scanned source before using the existing conflict-aware,
    /// atomic single-file copy. The caller may use a different SSH connection
    /// for each file, while retaining one manifest and progress index.
    /// Large files resume from the partial a failed attempt left behind.
    pub fn transfer_planned_file(
        &self,
        direction: TransferDirection,
        file: &PlannedFile,
        cancel: &AtomicBool,
        progress: impl FnMut(u64, u64, u64),
        on_conflict: impl FnMut(&TransferConflict) -> Result<ConflictAction>,
    ) -> Result<TransferSummary> {
        check_cancel(cancel)?;
        validate_path(&file.remote_path)?;
        ensure!(
            file.relay.is_none(),
            "A relayed file must be copied with relay_planned_file"
        );
        let result = match direction {
            TransferDirection::Upload => self.upload_file(
                relay::UploadSource::Local(&file.local_path),
                &file.remote_path,
                cancel,
                progress,
                on_conflict,
                Some(file),
            ),
            TransferDirection::Download => self.download_file(
                &file.remote_path,
                &file.local_path,
                cancel,
                progress,
                on_conflict,
                Some(file),
            ),
        };
        // Validation and conflict resolution can fail before the staging file opens.
        if result.is_err() && !resume::keep_partial(&result) {
            let _ = self.discard_partial(direction, file);
        }
        result
    }

    /// Transfers a regular file or an entire directory into an absent destination.
    /// Directory cancellation preserves completed files; retry with a new target.
    pub fn upload_path(
        &self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<()> {
        check_cancel(cancel)?;
        validate_path(remote)?;
        let metadata = fs::symlink_metadata(local).context("Cannot inspect upload source")?;
        ensure!(!metadata.is_symlink(), "不传输符号链接");
        if !metadata.is_dir() {
            return self.upload(local, remote, cancel, progress);
        }
        let mut plan = TreePlan::default();
        scan_local(local, "", 0, cancel, &mut plan)?;
        self.ensure_absent(remote)?;
        for item in &plan.entries {
            validate_path(&tree_remote(remote, &item.relative))?;
        }
        progress(0, plan.total);
        check_cancel(cancel)?;
        self.mkdir(remote)?;
        let result: Result<()> = (|| {
            let mut completed = 0;
            for item in &plan.entries {
                check_cancel(cancel)?;
                let source = tree_local(local, &item.relative);
                let destination = tree_remote(remote, &item.relative);
                if item.directory {
                    let metadata = fs::symlink_metadata(&source)?;
                    ensure!(
                        metadata.is_dir() && !metadata.is_symlink(),
                        "Source directory changed during transfer"
                    );
                    self.mkdir(&destination)?;
                } else {
                    let metadata = fs::symlink_metadata(&source)?;
                    ensure!(
                        metadata.is_file() && !metadata.is_symlink() && metadata.len() == item.size,
                        "Source file changed after directory scan"
                    );
                    self.upload(&source, &destination, cancel, |done, _| {
                        progress(completed + done.min(item.size), plan.total)
                    })?;
                    completed += item.size;
                }
            }
            check_cancel(cancel)?;
            progress(plan.total, plan.total);
            Ok(())
        })();
        result.with_context(|| {
            format!("目录传输未完成；已完成文件保留在 {remote}，重试前请更换目标目录或移走已有目录")
        })
    }

    /// Downloads a directory using a prevalidated manifest; never merges trees.
    pub fn download_path(
        &self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<()> {
        check_cancel(cancel)?;
        validate_path(remote)?;
        let metadata = self
            .sftp()?
            .lstat(Path::new(remote))
            .context("Cannot inspect download source")?;
        ensure!(!metadata.file_type().is_symlink(), "不传输符号链接");
        if !metadata.is_dir() {
            return self.download(remote, local, cancel, progress);
        }
        let mut plan = TreePlan::default();
        self.scan_remote(remote, "", 0, cancel, &mut plan)?;
        ensure!(
            fs::symlink_metadata(local).is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
            "目标目录已存在或无法读取；目录传输不会合并或覆盖"
        );
        progress(0, plan.total);
        check_cancel(cancel)?;
        fs::create_dir(local).context("Cannot create download directory")?;
        let result: Result<()> = (|| {
            let mut completed = 0;
            for item in &plan.entries {
                check_cancel(cancel)?;
                let source = tree_remote(remote, &item.relative);
                let destination = tree_local(local, &item.relative);
                if item.directory {
                    let metadata = self.sftp()?.lstat(Path::new(&source))?;
                    ensure!(
                        metadata.is_dir() && !metadata.file_type().is_symlink(),
                        "Source directory changed during transfer"
                    );
                    fs::create_dir(&destination).context("Cannot create download subdirectory")?;
                } else {
                    let metadata = self.sftp()?.lstat(Path::new(&source))?;
                    ensure!(
                        metadata.is_file()
                            && !metadata.file_type().is_symlink()
                            && metadata.size == Some(item.size),
                        "Source file changed after directory scan"
                    );
                    self.download(&source, &destination, cancel, |done, _| {
                        progress(completed + done.min(item.size), plan.total)
                    })?;
                    completed += item.size;
                }
            }
            check_cancel(cancel)?;
            progress(plan.total, plan.total);
            Ok(())
        })();
        result.with_context(|| {
            format!(
                "目录传输未完成；已完成文件保留在 {}，重试前请更换目标目录或移走已有目录",
                local.display()
            )
        })
    }

    pub fn upload_path_with_conflicts(
        &self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
        on_conflict: impl FnMut(&TransferConflict) -> Result<ConflictAction>,
    ) -> Result<TransferSummary> {
        self.upload_path_with_conflicts_stats(
            local,
            remote,
            cancel,
            |done, total, _| progress(done, total),
            on_conflict,
        )
    }

    pub fn upload_path_with_conflicts_stats(
        &self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64, u64),
        mut on_conflict: impl FnMut(&TransferConflict) -> Result<ConflictAction>,
    ) -> Result<TransferSummary> {
        check_cancel(cancel)?;
        validate_path(remote)?;
        let metadata = fs::symlink_metadata(local).context("Cannot inspect upload source")?;
        ensure!(!metadata.is_symlink(), "不传输符号链接");
        if !metadata.is_dir() {
            return self.upload_with_conflicts_stats(local, remote, cancel, progress, on_conflict);
        }
        let mut plan = TreePlan::default();
        scan_local(local, "", 0, cancel, &mut plan)?;
        for item in &plan.entries {
            validate_path(&tree_remote(remote, &item.relative))?;
        }
        check_cancel(cancel)?;
        self.ensure_remote_directory(remote)?;
        progress(0, plan.total, 0);
        check_cancel(cancel)?;

        let result: Result<TransferSummary> = (|| {
            let mut summary = TransferSummary::default();
            let mut completed = 0;
            let mut actual = 0;
            for item in &plan.entries {
                check_cancel(cancel)?;
                let source = tree_local(local, &item.relative);
                let destination = tree_remote(remote, &item.relative);
                if item.directory {
                    let metadata = fs::symlink_metadata(&source)?;
                    ensure!(
                        metadata.is_dir() && !metadata.is_symlink(),
                        "Source directory changed during transfer"
                    );
                    self.ensure_remote_directory(&destination)?;
                } else {
                    let metadata = fs::symlink_metadata(&source)?;
                    ensure!(
                        metadata.is_file() && !metadata.is_symlink() && metadata.len() == item.size,
                        "Source file changed after directory scan"
                    );
                    let mut file_actual = 0;
                    summary.add(self.upload_with_conflicts_stats(
                        &source,
                        &destination,
                        cancel,
                        |done, _, copied| {
                            file_actual = copied;
                            progress(completed + done.min(item.size), plan.total, actual + copied);
                        },
                        &mut on_conflict,
                    )?);
                    completed += item.size;
                    actual += file_actual;
                }
            }
            check_cancel(cancel)?;
            progress(plan.total, plan.total, actual);
            Ok(summary)
        })();
        result.with_context(|| {
            format!("目录传输未完成；已完成文件保留在 {remote}；重试时可选择覆盖或跳过已有文件")
        })
    }

    /// Merges regular directories and asks before replacing individual files.
    pub fn download_path_with_conflicts(
        &self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
        on_conflict: impl FnMut(&TransferConflict) -> Result<ConflictAction>,
    ) -> Result<TransferSummary> {
        self.download_path_with_conflicts_stats(
            remote,
            local,
            cancel,
            |done, total, _| progress(done, total),
            on_conflict,
        )
    }

    pub fn download_path_with_conflicts_stats(
        &self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64, u64),
        mut on_conflict: impl FnMut(&TransferConflict) -> Result<ConflictAction>,
    ) -> Result<TransferSummary> {
        check_cancel(cancel)?;
        validate_path(remote)?;
        let metadata = self
            .sftp()?
            .lstat(Path::new(remote))
            .context("Cannot inspect download source")?;
        ensure!(!metadata.file_type().is_symlink(), "不传输符号链接");
        if !metadata.is_dir() {
            return self.download_with_conflicts_stats(
                remote,
                local,
                cancel,
                progress,
                on_conflict,
            );
        }
        let mut plan = TreePlan::default();
        self.scan_remote(remote, "", 0, cancel, &mut plan)?;
        ensure_local_directory(local)?;
        progress(0, plan.total, 0);
        check_cancel(cancel)?;

        let result: Result<TransferSummary> = (|| {
            let mut summary = TransferSummary::default();
            let mut completed = 0;
            let mut actual = 0;
            for item in &plan.entries {
                check_cancel(cancel)?;
                let source = tree_remote(remote, &item.relative);
                let destination = tree_local(local, &item.relative);
                if item.directory {
                    let metadata = self.sftp()?.lstat(Path::new(&source))?;
                    ensure!(
                        metadata.is_dir() && !metadata.file_type().is_symlink(),
                        "Source directory changed during transfer"
                    );
                    ensure_local_directory(&destination)?;
                } else {
                    let metadata = self.sftp()?.lstat(Path::new(&source))?;
                    ensure!(
                        metadata.is_file()
                            && !metadata.file_type().is_symlink()
                            && metadata.size == Some(item.size),
                        "Source file changed after directory scan"
                    );
                    let mut file_actual = 0;
                    summary.add(self.download_with_conflicts_stats(
                        &source,
                        &destination,
                        cancel,
                        |done, _, copied| {
                            file_actual = copied;
                            progress(completed + done.min(item.size), plan.total, actual + copied);
                        },
                        &mut on_conflict,
                    )?);
                    completed += item.size;
                    actual += file_actual;
                }
            }
            check_cancel(cancel)?;
            progress(plan.total, plan.total, actual);
            Ok(summary)
        })();
        result.with_context(|| {
            format!(
                "目录传输未完成；已完成文件保留在 {}；重试时可选择覆盖或跳过已有文件",
                local.display()
            )
        })
    }

    fn scan_remote(
        &self,
        root: &str,
        relative: &str,
        depth: usize,
        cancel: &AtomicBool,
        plan: &mut TreePlan,
    ) -> Result<()> {
        self.scan_remote_tree(root, relative, depth, cancel, plan, true)
    }

    fn scan_remote_tree(
        &self,
        root: &str,
        relative: &str,
        depth: usize,
        cancel: &AtomicBool,
        plan: &mut TreePlan,
        for_download: bool,
    ) -> Result<()> {
        check_cancel(cancel)?;
        ensure!(
            depth <= TREE_DEPTH_LIMIT,
            "目录深度超过 {TREE_DEPTH_LIMIT} 层"
        );
        let entries = self.list_tree_dir(&tree_remote(root, relative), cancel)?;
        let mut names = std::collections::HashSet::new();
        for (name, path, stat) in entries {
            check_cancel(cancel)?;
            if for_download {
                validate_download_name(&name)?;
            } else {
                file_actions::validate_name(&name)?;
            }
            let name_key = if cfg!(windows) && for_download {
                name.to_lowercase()
            } else {
                name.clone()
            };
            ensure!(names.insert(name_key), "目标文件名发生大小写冲突");
            let metadata = if tree_stat_complete(&stat) {
                stat
            } else {
                self.sftp()?.lstat(Path::new(&path))?
            };
            ensure!(
                !metadata.file_type().is_symlink(),
                "目录包含符号链接：{path}"
            );
            let relative = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            ensure!(
                metadata.is_dir() || metadata.is_file(),
                "目录包含非普通文件：{path}"
            );
            plan.push(
                relative.clone(),
                metadata.is_dir(),
                if metadata.is_dir() {
                    0
                } else {
                    metadata.size.context("Remote file size unavailable")?
                },
                metadata.mtime,
            )?;
            if metadata.is_dir() {
                self.scan_remote_tree(root, &relative, depth + 1, cancel, plan, for_download)?;
            }
        }
        Ok(())
    }

    fn list_tree_dir(
        &self,
        path: &str,
        cancel: &AtomicBool,
    ) -> Result<Vec<(String, String, ssh2::FileStat)>> {
        validate_path(path)?;
        let canonical = self
            .sftp()?
            .realpath_bytes(Path::new(path))
            .context("Cannot resolve remote directory")?;
        let canonical = String::from_utf8(canonical)
            .context("远程目录的实际路径不是 UTF-8，请打开 / 或其他 UTF-8 路径")?;
        validate_path(&canonical)?;
        let mut entries = Vec::new();
        let mut directory = self
            .sftp()?
            .opendir(Path::new(&canonical))
            .context("Cannot open remote directory")?;
        while let Some((filename, stat)) =
            next_child(&mut directory).context("Cannot list remote directory")?
        {
            check_cancel(cancel)?;
            ensure!(
                entries.len() < TREE_ENTRY_LIMIT,
                "目录超过 {TREE_ENTRY_LIMIT} 个项目"
            );
            let Some(name) = addressable_name(filename) else {
                bail!("目录中有非 UTF-8 文件名或含反斜杠的名称，无法完整读取目录：{canonical}");
            };
            let entry_path = format!("{}/{name}", canonical.trim_end_matches('/'));
            validate_path(&entry_path)?;
            entries.push((name, entry_path, stat));
        }
        entries.sort_by(|(a_name, _, a_stat), (b_name, _, b_stat)| {
            b_stat
                .is_dir()
                .cmp(&a_stat.is_dir())
                .then_with(|| a_name.to_lowercase().cmp(&b_name.to_lowercase()))
                .then_with(|| a_name.cmp(b_name))
        });
        Ok(entries)
    }

    pub(crate) fn login_home(&self) -> Result<String> {
        let output = crate::desktop::server_apps::execute(
            self,
            "# arcnix:desktop:home\nprintf '%s' \"${HOME:-}\"",
            8192,
        )?;
        ensure!(output.exit_code == 0, "Cannot resolve remote login home");
        crate::connection::terminal::validate_directory(&output.stdout)?;
        Ok(output.stdout)
    }

    pub fn file_locations(&self) -> Result<Vec<FileLocation>> {
        let sftp = self.sftp()?;
        let home = match self.login_home() {
            Ok(home) if sftp.stat(Path::new(&home)).is_ok_and(|stat| stat.is_dir()) => home,
            // An SFTP-only account or chroot can expose a different path namespace.
            _ => path_string(&sftp.realpath(Path::new("."))?)?,
        };
        crate::connection::terminal::validate_directory(&home)?;
        let mut locations = Vec::new();
        if home != "/" {
            locations.push(FileLocation {
                name: "Home",
                path: home.clone(),
            });
        }
        for name in [
            "Desktop",
            "Documents",
            "Downloads",
            "Music",
            "Pictures",
            "Videos",
        ] {
            let path = format!("{}/{name}", home.trim_end_matches('/'));
            if sftp.stat(Path::new(&path)).is_ok_and(|stat| stat.is_dir()) {
                locations.push(FileLocation { name, path });
            }
        }
        Ok(locations)
    }

    pub fn list_dir(&self, path: &str) -> Result<(String, Vec<FileEntry>)> {
        let listing = self.browse_dir(path)?;
        ensure!(
            listing.skipped_unsupported == 0,
            "目录中有非 UTF-8 文件名或含反斜杠的名称，无法完整读取目录：{}",
            listing.path
        );
        Ok((listing.path, listing.entries))
    }

    /// A partial listing is suitable for display, but never for a tree operation.
    pub fn browse_dir(&self, path: &str) -> Result<DirectoryListing> {
        let (listing, _) = self.browse_dir_within(path, usize::MAX, &|| true)?;
        Ok(listing)
    }

    /// What `path` resolves to on the server, following links (`realpath`). A path that does not
    /// exist does not resolve.
    pub fn resolve_path(&self, path: &str) -> Result<String> {
        validate_path(path)?;
        let resolved = self
            .sftp()?
            .realpath_bytes(Path::new(path))
            .context("Cannot resolve remote path")?;
        let resolved = String::from_utf8(resolved).context("Remote path is not UTF-8")?;
        validate_path(&resolved)?;
        Ok(resolved)
    }

    /// Like [`Self::browse_dir`], but stops taking entries once their names and paths reach
    /// `limit` bytes, or as soon as `active` turns false (which fails the listing). Returns
    /// whether every entry was taken; entries are in the server's order.
    pub fn browse_dir_within(
        &self,
        path: &str,
        limit: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<(DirectoryListing, bool)> {
        validate_path(path)?;
        let canonical = self
            .sftp()?
            .realpath_bytes(Path::new(path))
            .context("Cannot resolve remote directory")?;
        let canonical = String::from_utf8(canonical)
            .context("远程目录的实际路径不是 UTF-8，请打开 / 或其他 UTF-8 路径")?;
        validate_path(&canonical)?;
        let mut entries = Vec::new();
        let mut skipped_unsupported = 0;
        let mut taken = 0usize;
        let mut complete = true;
        let mut directory = self
            .sftp()?
            .opendir(Path::new(&canonical))
            .context("Cannot open remote directory")?;
        while let Some((filename, stat)) =
            next_child(&mut directory).context("Cannot list remote directory")?
        {
            ensure!(active(), "Listing stopped");
            ensure!(
                entries.len() + skipped_unsupported < TREE_ENTRY_LIMIT,
                "目录超过 {TREE_ENTRY_LIMIT} 个项目"
            );
            let Some(name) = addressable_name(filename) else {
                skipped_unsupported += 1;
                continue;
            };
            let path = format!("{}/{name}", canonical.trim_end_matches('/'));
            // Each entry's name and path, and room for its other fields.
            let size = name.len() + path.len() + 64;
            if taken.saturating_add(size) > limit {
                complete = false;
                break;
            }
            taken += size;
            validate_path(&path)?;
            let is_symlink = stat.file_type().is_symlink();
            let is_dir = stat.is_dir()
                || (is_symlink
                    && self
                        .sftp()?
                        .stat(Path::new(&path))
                        .is_ok_and(|s| s.is_dir()));
            entries.push(FileEntry {
                hidden_attribute: false,
                name,
                path,
                is_dir,
                is_symlink,
                size: stat.size.unwrap_or(0),
                modified: stat.mtime,
                permissions: stat.perm,
            });
        }
        crate::files::local::sort_entries(&mut entries);
        Ok((
            DirectoryListing {
                path: canonical,
                entries,
                skipped_unsupported,
            },
            complete,
        ))
    }
    pub fn create_file(&self, path: &str) -> Result<()> {
        validate_path(path)?;
        self.open_new_file(path)?
            .close()
            .context("Cannot close the new remote file")
    }

    fn open_new_file(&self, path: &str) -> Result<ssh2::File> {
        self.sftp()?
            .open_mode(
                Path::new(path),
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUSIVE,
                0o644,
                OpenType::File,
            )
            .context("Cannot create remote file")
    }

    /// SFTP v3 servers can report a generic failure for name collisions.
    pub fn try_create_entry(&self, path: &str, directory: bool) -> Result<bool> {
        validate_path(path)?;
        let opened = if directory {
            self.mkdir(path).map(|()| None)
        } else {
            self.open_new_file(path).map(Some)
        };
        match opened {
            Ok(file) => {
                if let Some(mut file) = file {
                    file.close().context("Cannot close the new remote file")?;
                }
                Ok(true)
            }
            Err(_) if self.sftp()?.lstat(Path::new(path)).is_ok() => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn mkdir(&self, path: &str) -> Result<()> {
        validate_path(path)?;
        self.sftp()?
            .mkdir(Path::new(path), 0o755)
            .context("Cannot create remote directory")
    }
    pub(crate) fn directory_exists(&self, path: &str) -> Result<bool> {
        validate_path(path)?;
        match self.sftp()?.stat(Path::new(path)) {
            Ok(stat) => Ok(stat.is_dir()),
            Err(error) if error.code() == ErrorCode::SFTP(2) => Ok(false),
            Err(error) => Err(error).context("Cannot inspect remote directory"),
        }
    }
    pub fn read_bounded_file(&self, path: &str, limit: usize) -> Result<Vec<u8>> {
        crate::connection::file_capabilities::BoundedFileReader::read_file_bytes(self, path, limit)
    }
    pub(super) fn open_bounded_file(&self, path: &str, limit: usize) -> Result<(ssh2::File, u64)> {
        validate_path(path)?;
        let path = Path::new(path);
        let stat = self.sftp()?.lstat(path)?;
        ensure!(stat.is_file(), "Choose a regular file");
        let size = stat.size.context("Missing file size")?;
        ensure!(size <= limit as u64, "File exceeds {}", size_limit(limit));
        let mut file = self.sftp()?.open(path)?;
        ensure!(file.stat()?.is_file(), "Choose a regular file");
        Ok((file, size))
    }
    pub fn file_metadata(&self, path: &str) -> Result<crate::files::permissions::Metadata> {
        validate_path(path)?;
        let stat = self.sftp()?.lstat(Path::new(path))?;
        Ok(crate::files::permissions::Metadata {
            hidden_attribute: false,
            size: stat.size.unwrap_or(0),
            modified: stat.mtime,
            directory: stat.is_dir(),
            symlink: stat.file_type().is_symlink(),
            mode: stat.perm.map(|p| p & 0o7777),
            uid: stat.uid,
            gid: stat.gid,
            owner_name: None,
            group_name: None,
        })
    }

    pub fn file_properties(&self, path: &str) -> Result<crate::files::permissions::Metadata> {
        let mut info = self.file_metadata(path)?;
        // SFTP v3 supplies numeric IDs. Resolve those on the same host if SSH exec is available.
        let lookup = |database: &str, id: Option<u32>| {
            id.map(|id| format!("$(getent {database} {id} 2>/dev/null | cut -d: -f1)"))
                .unwrap_or_default()
        };
        if info.uid.is_some() || info.gid.is_some() {
            let command = format!(
                r#"printf '%s\n' "{}" "{}""#,
                lookup("passwd", info.uid),
                lookup("group", info.gid)
            );
            if let Ok(output) = self.exec(&command)
                && output.exit_code == 0
                && let Some((owner, group)) = output.stdout.split_once('\n')
            {
                info.set_account_names(owner, group.trim_end_matches(['\r', '\n']));
            }
        }
        Ok(info)
    }

    pub fn find_missing_desktop_paths(&self, paths: Vec<String>) -> Result<(Vec<String>, usize)> {
        use crate::desktop::server_apps::FilesPreferences;

        ensure!(
            paths.len()
                <= FilesPreferences::MAX_FAVORITES
                    + FilesPreferences::MAX_COLORS
                    + FilesPreferences::MAX_FOLDER_ICONS,
            "Too many desktop file references"
        );
        let sftp = self.sftp()?;
        let mut missing = Vec::new();
        let mut unchecked = 0;
        let mut is_missing = |path: &str| -> Result<bool> {
            match sftp.lstat(Path::new(path)) {
                Ok(_) => Ok(false),
                Err(error) if matches!(error.code(), ErrorCode::SFTP(2 | 10)) => Ok(true),
                Err(error) if matches!(error.code(), ErrorCode::SFTP(_)) => {
                    unchecked += 1;
                    Ok(false)
                }
                Err(error) => Err(error).context("Cannot check desktop file references"),
            }
        };
        for path in paths {
            FilesPreferences::validate_path(&path)?;
            if is_missing(&path)? {
                missing.push(path);
            }
        }
        if !missing.is_empty() {
            let trash = self.recycle(&crate::files::recycle::Operation::List, || Ok(()))?;
            missing.retain(|path| {
                !trash.iter().any(|item| {
                    item.payload.as_ref().is_some_and(|payload| {
                        path == &item.original
                            || payload.directory
                                && !payload.symlink
                                && path
                                    .strip_prefix(&item.original)
                                    .is_some_and(|rest| rest.starts_with('/'))
                    })
                })
            });
            let mut still_missing = Vec::with_capacity(missing.len());
            for path in missing {
                if is_missing(&path)? {
                    still_missing.push(path);
                }
            }
            missing = still_missing;
        }
        Ok((missing, unchecked))
    }
    pub fn set_permissions(
        &self,
        targets: &[crate::files::permissions::Target],
        mode: u32,
        check: impl Fn() -> Result<()>,
    ) -> Result<usize> {
        use crate::files::deletion::FileSystem;
        ensure!(
            !targets.is_empty() && targets.len() <= 1000 && mode <= 0o7777,
            "Invalid permission request"
        );
        let files = DeleteFiles(self.sftp()?);
        let validate = |target: &crate::files::permissions::Target| -> Result<PathBuf> {
            check()?;
            let path = files.normalize(&target.path)?;
            for parent in path.ancestors().skip(1).filter(|p| p.file_name().is_some()) {
                ensure!(
                    files.stat(parent)?.kind == crate::files::deletion::Kind::Directory,
                    "Linked parent is not supported"
                );
            }
            let stat = self.sftp()?.lstat(&path)?;
            ensure!(
                !stat.file_type().is_symlink()
                    && stat.is_dir() == target.directory
                    && stat.perm.map(|p| p & 0o7777) == Some(target.mode),
                "Permissions or target type changed; reopen Properties: {}",
                target.path
            );
            Ok(path)
        };
        for target in targets {
            validate(target)?;
        }
        let mut applied = 0;
        let result: Result<usize> = (|| {
            for target in targets {
                let path = validate(target)?;
                self.sftp()?
                    .setstat(
                        &path,
                        ssh2::FileStat {
                            size: None,
                            uid: None,
                            gid: None,
                            perm: Some(mode),
                            atime: None,
                            mtime: None,
                        },
                    )
                    .with_context(|| format!("Cannot change permissions: {}", target.path))?;
                applied += 1;
            }
            Ok(applied)
        })();
        result.with_context(|| format!("Permissions applied to {applied} entries"))
    }
    pub fn delete(
        &self,
        targets: &[crate::files::deletion::Target],
        check: impl Fn() -> Result<()>,
    ) -> Result<usize> {
        crate::files::deletion::remove(&DeleteFiles(self.sftp()?), targets, check)
    }
    pub fn delete_with_progress(
        &self,
        targets: &[crate::files::deletion::Target],
        check: impl Fn() -> Result<()>,
        progress: impl FnMut(crate::files::deletion::Progress),
    ) -> Result<usize> {
        crate::files::deletion::remove_with_progress(
            &DeleteFiles(self.sftp()?),
            targets,
            check,
            progress,
        )
    }
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        validate_path(from)?;
        validate_path(to)?;
        self.ensure_absent(to)?;
        self.sftp()?
            .rename(Path::new(from), Path::new(to), Some(RenameFlags::empty()))
            .context("Cannot rename remote entry without overwrite")
    }
    fn ensure_absent(&self, path: &str) -> Result<()> {
        match self.sftp()?.lstat(Path::new(path)) {
            Ok(_) => bail!("Destination already exists: {path}"),
            Err(e) if e.code() == ErrorCode::SFTP(2) => Ok(()),
            Err(e) => Err(e).context("Cannot inspect remote destination"),
        }
    }
    pub fn upload(
        &self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<()> {
        validate_path(remote)?;
        check_cancel(cancel)?;
        let metadata = fs::symlink_metadata(local).context("Cannot inspect upload source")?;
        ensure!(
            metadata.is_file() && !metadata.is_symlink(),
            "Upload source must be a regular file, not a directory or symlink"
        );
        self.ensure_absent(remote)?;
        let mut input = fs::File::open(local).context("Cannot open upload source")?;
        let partial = remote_partial(remote)?;
        let mut output = self
            .sftp()?
            .open_mode(
                Path::new(&partial),
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUSIVE,
                0o600,
                OpenType::File,
            )
            .context("Cannot create remote partial file")?;
        let result: Result<()> = (|| {
            copy_with_progress(
                &mut input,
                &mut output,
                metadata.len(),
                cancel,
                &mut progress,
            )?;
            output.flush()?;
            output.close()?;
            check_cancel(cancel)?;
            self.rename(&partial, remote)?;
            Ok(())
        })();
        if result.is_err() {
            drop(output);
            let _ = self.sftp()?.unlink(Path::new(&partial));
        }
        result
    }
    pub fn download(
        &self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<()> {
        validate_path(remote)?;
        check_cancel(cancel)?;
        let metadata = self
            .sftp()?
            .lstat(Path::new(remote))
            .context("Cannot inspect download source")?;
        ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "Download source must be a regular file, not a directory or symlink"
        );
        ensure!(
            fs::symlink_metadata(local).is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
            "Local destination exists or cannot be inspected"
        );
        let mut input = self
            .sftp()?
            .open(Path::new(remote))
            .context("Cannot open remote file")?;
        let parent = local
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let partial = parent.join(format!(".arcnix-{}.part", new_id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut output = options
            .open(&partial)
            .context("Cannot create local partial file")?;
        let result: Result<()> = (|| {
            copy_with_progress(
                &mut input,
                &mut output,
                metadata.size.unwrap_or(0),
                cancel,
                &mut progress,
            )?;
            output.flush()?;
            output.sync_all()?;
            check_cancel(cancel)?;
            // Hard-link publication fails atomically if another process created
            // the destination. Partial and final are on the same filesystem.
            fs::hard_link(&partial, local).context(
                "Cannot publish download without overwrite (filesystem must support hard links)",
            )?;
            Ok(())
        })();
        drop(output);
        let cleanup = fs::remove_file(&partial);
        result?;
        cleanup.context("Download succeeded but partial file cleanup failed")
    }
    fn replace_remote(&self, partial: &str, destination: &str) -> Result<()> {
        self.replace_remote_checked(partial, destination, || Ok(()))
    }

    fn replace_remote_checked(
        &self,
        partial: &str,
        destination: &str,
        verify: impl Fn() -> Result<()>,
    ) -> Result<()> {
        // Replacement publishes a new inode. Retain the destination's access
        // permissions rather than publishing the temporary file's private mode.
        // Fail before publishing if chmod is unavailable or denied.
        let target = self.sftp()?.lstat(Path::new(destination))?;
        ensure!(
            target.is_file() && !target.file_type().is_symlink(),
            "目标不是普通文件，不能覆盖：{destination}"
        );
        let permissions = target.perm.context("目标权限不可用，未覆盖原文件")? & 0o7777;
        self.sftp()?
            .setstat(
                Path::new(partial),
                ssh2::FileStat {
                    size: None,
                    uid: None,
                    gid: None,
                    perm: Some(permissions),
                    atime: None,
                    mtime: None,
                },
            )
            .context("无法保留目标权限，未覆盖原文件")?;
        // SFTP v3 ignores rename flags and OpenSSH's ordinary rename refuses
        // replacement. The Rust ssh2 wrapper lacks the posix-rename binding.
        // Try the protocol operation first until the server reports flags are
        // unsupported, then use one guarded same-directory Linux mv; never
        // unlink the existing file or copy directly into it.
        verify()?;
        if !self.overwrite_rename_unsupported.load(Ordering::Relaxed) {
            match self.sftp()?.rename(
                Path::new(partial),
                Path::new(destination),
                Some(RenameFlags::OVERWRITE | RenameFlags::ATOMIC),
            ) {
                Ok(()) => return Ok(()),
                Err(error) if error.code() == ErrorCode::SFTP(8) => {
                    self.overwrite_rename_unsupported
                        .store(true, Ordering::Relaxed);
                }
                Err(error) if matches!(error.code(), ErrorCode::SFTP(4 | 11)) => {
                    verify()?;
                }
                Err(error) => return Err(error).context("无法发布覆盖文件"),
            }
        }
        let from = shell_path(partial);
        let to = shell_path(destination);
        let command = format!(
            "# arcnix:transfer:replace\n[ \"$(uname -s)\" = Linux ] && [ -f {from} ] && [ ! -L {from} ] && [ -f {to} ] && [ ! -L {to} ] && mv -fT -- {from} {to}"
        );
        let output = self
            .exec(&command)
            .context("无法确认远程覆盖结果，请刷新目标目录")?;
        ensure!(
            output.exit_code == 0,
            "服务器未能安全覆盖目标（需支持 mv -fT）：{}",
            output.stderr.trim()
        );
        Ok(())
    }
    fn remote_target(&self, path: &str) -> Result<Option<(u64, Option<u64>)>> {
        match self.sftp()?.lstat(Path::new(path)) {
            Ok(stat) => {
                ensure!(
                    stat.is_file() && !stat.file_type().is_symlink(),
                    "目标不是普通文件，不能覆盖：{path}"
                );
                Ok(Some((stat.size.context("目标文件大小不可用")?, stat.mtime)))
            }
            Err(error) if error.code() == ErrorCode::SFTP(2) => Ok(None),
            Err(error) => Err(error).context("无法读取目标文件信息"),
        }
    }
    fn ensure_remote_directory(&self, path: &str) -> Result<bool> {
        match self.sftp()?.lstat(Path::new(path)) {
            Ok(stat) => {
                ensure!(
                    stat.is_dir() && !stat.file_type().is_symlink(),
                    "目标不是普通目录，不能合并：{path}"
                );
                Ok(true)
            }
            Err(error) if error.code() == ErrorCode::SFTP(2) => self.mkdir(path).map(|()| false),
            Err(error) => Err(error).context("无法读取目标目录信息"),
        }
    }
    pub fn upload_with_conflicts(
        &self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
        on_conflict: impl FnMut(&TransferConflict) -> Result<ConflictAction>,
    ) -> Result<TransferSummary> {
        self.upload_with_conflicts_stats(
            local,
            remote,
            cancel,
            |done, total, _| progress(done, total),
            on_conflict,
        )
    }

    pub fn upload_with_conflicts_stats(
        &self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        progress: impl FnMut(u64, u64, u64),
        on_conflict: impl FnMut(&TransferConflict) -> Result<ConflictAction>,
    ) -> Result<TransferSummary> {
        self.upload_file(
            relay::UploadSource::Local(local),
            remote,
            cancel,
            progress,
            on_conflict,
            None,
        )
    }

    /// A planned copy keeps a large file's partial after a connection loss and continues
    /// it on the next attempt; see `remote_resume.rs`.
    /// Copies `source` (a local file, or a file on another server for a
    /// relay) into `remote` on this server.
    fn upload_file(
        &self,
        source: relay::UploadSource<'_>,
        remote: &str,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64, u64),
        mut on_conflict: impl FnMut(&TransferConflict) -> Result<ConflictAction>,
        planned: Option<&PlannedFile>,
    ) -> Result<TransferSummary> {
        validate_path(remote)?;
        check_cancel(cancel)?;
        let (size, modified) = source.inspect()?;
        if let Some(file) = planned {
            ensure!(
                size == file.size && modified == file.source_modified,
                "Source file changed after directory scan"
            );
        }
        let conflict = |target: (u64, Option<u64>)| TransferConflict {
            direction: TransferDirection::Upload,
            source_path: source.display(),
            destination_path: remote.into(),
            source_size: size,
            destination_size: target.0,
            source_modified: modified,
            destination_modified: target.1,
        };
        let mut approved = self.remote_target(remote)?;
        if let Some(target) = approved
            && resolve_conflict(&mut on_conflict, conflict(target), cancel)?
        {
            progress(size, size, 0);
            return Ok(TransferSummary {
                transferred_files: 0,
                skipped_files: 1,
            });
        }
        let mut input = source.open()?;
        let identity = planned.and_then(|file| {
            resume::Identity::planned(&self.resume_scope, TransferDirection::Upload, file)
        });
        let (partial, offset, mut output) = match &identity {
            // Verifying a kept partial counts toward progress, not toward
            // the bytes sent.
            Some(identity) => {
                self.open_upload_partial(remote, identity, &mut input, cancel, &mut |verified| {
                    progress(verified, size, 0)
                })?
            }
            None => {
                let partial = remote_partial(remote)?;
                let output = self
                    .sftp()?
                    .open_mode(
                        Path::new(&partial),
                        OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUSIVE,
                        0o600,
                        OpenType::File,
                    )
                    .context("Cannot create remote partial file")?;
                (partial, 0, output)
            }
        };
        let result: Result<TransferSummary> = (|| {
            copy_with_progress(
                &mut input,
                &mut resume::SessionIo {
                    inner: &mut output,
                    session: &self.session,
                },
                size - offset,
                cancel,
                &mut |done, total| progress(offset + done, offset + total, done),
            )?;
            output.flush()?;
            output.close()?;
            check_cancel(cancel)?;
            let current = self.remote_target(remote)?;
            if let Some(target) = current
                && current != approved
            {
                if resolve_conflict(&mut on_conflict, conflict(target), cancel)? {
                    return Ok(TransferSummary {
                        transferred_files: 0,
                        skipped_files: 1,
                    });
                }
                approved = current;
            }
            check_cancel(cancel)?;
            if let Some(file) = planned {
                ensure!(
                    source.inspect()? == (file.size, file.source_modified),
                    "Source file changed during transfer"
                );
            }
            if approved.is_some() {
                self.replace_remote(&partial, remote)?;
            } else {
                self.rename(&partial, remote)?;
            }
            Ok(TransferSummary {
                transferred_files: 1,
                skipped_files: 0,
            })
        })();
        drop(output);
        // A late Skip also leaves a fully copied partial to clean up.
        if !(identity.is_some() && resume::keep_partial(&result)) {
            let _ = self.sftp()?.unlink(Path::new(&partial));
        }
        result
    }
    pub fn download_with_conflicts(
        &self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
        on_conflict: impl FnMut(&TransferConflict) -> Result<ConflictAction>,
    ) -> Result<TransferSummary> {
        self.download_with_conflicts_stats(
            remote,
            local,
            cancel,
            |done, total, _| progress(done, total),
            on_conflict,
        )
    }

    pub fn download_with_conflicts_stats(
        &self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        progress: impl FnMut(u64, u64, u64),
        on_conflict: impl FnMut(&TransferConflict) -> Result<ConflictAction>,
    ) -> Result<TransferSummary> {
        self.download_file(remote, local, cancel, progress, on_conflict, None)
    }

    /// A planned copy keeps a large file's partial after a connection loss and continues
    /// it on the next attempt; see `remote_resume.rs`.
    fn download_file(
        &self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64, u64),
        mut on_conflict: impl FnMut(&TransferConflict) -> Result<ConflictAction>,
        planned: Option<&PlannedFile>,
    ) -> Result<TransferSummary> {
        validate_path(remote)?;
        check_cancel(cancel)?;
        let metadata = self
            .sftp()?
            .lstat(Path::new(remote))
            .context("Cannot inspect download source")?;
        ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "Download source must be a regular file, not a directory or symlink"
        );
        if let Some(file) = planned {
            ensure!(
                metadata.size == Some(file.size) && metadata.mtime == file.source_modified,
                "Source file changed after directory scan"
            );
        }
        let mut approved = local_target(local)?;
        if let Some(target) = approved
            && resolve_conflict(
                &mut on_conflict,
                TransferConflict {
                    direction: TransferDirection::Download,
                    source_path: remote.into(),
                    destination_path: local.to_string_lossy().into_owned(),
                    source_size: metadata.size.unwrap_or(0),
                    destination_size: target.0,
                    source_modified: metadata.mtime,
                    destination_modified: target.1,
                },
                cancel,
            )?
        {
            progress(metadata.size.unwrap_or(0), metadata.size.unwrap_or(0), 0);
            return Ok(TransferSummary {
                transferred_files: 0,
                skipped_files: 1,
            });
        }
        let mut input = self
            .sftp()?
            .open(Path::new(remote))
            .context("Cannot open remote file")?;
        let size = metadata.size.unwrap_or(0);
        let identity = planned.and_then(|file| {
            resume::Identity::planned(&self.resume_scope, TransferDirection::Download, file)
        });
        let (partial, offset, mut output) = match &identity {
            // Verifying a kept partial counts toward progress, not toward
            // the bytes sent.
            Some(identity) => self.open_download_partial(
                remote,
                local,
                identity,
                &mut input,
                cancel,
                &mut |verified| progress(verified, size, 0),
            )?,
            None => {
                let partial =
                    resume::local_parent(local).join(format!(".arcnix-{}.part", new_id()));
                let output = resume::create_local_partial(&partial)?;
                (partial, 0, output)
            }
        };
        let result: Result<TransferSummary> = (|| {
            copy_with_progress(
                &mut resume::SessionIo {
                    inner: &mut input,
                    session: &self.session,
                },
                &mut output,
                size - offset,
                cancel,
                &mut |done, total| progress(offset + done, offset + total, done),
            )?;
            output.flush()?;
            output.sync_all()?;
            check_cancel(cancel)?;
            let current = local_target(local)?;
            if let Some(target) = current
                && current != approved
            {
                if resolve_conflict(
                    &mut on_conflict,
                    TransferConflict {
                        direction: TransferDirection::Download,
                        source_path: remote.into(),
                        destination_path: local.to_string_lossy().into_owned(),
                        source_size: metadata.size.unwrap_or(0),
                        destination_size: target.0,
                        source_modified: metadata.mtime,
                        destination_modified: target.1,
                    },
                    cancel,
                )? {
                    return Ok(TransferSummary {
                        transferred_files: 0,
                        skipped_files: 1,
                    });
                }
                approved = current;
            }
            check_cancel(cancel)?;
            if let Some(file) = planned {
                let current = self.sftp()?.lstat(Path::new(remote))?;
                ensure!(
                    current.is_file()
                        && current.size == Some(file.size)
                        && current.mtime == file.source_modified,
                    "Source file changed during transfer"
                );
            }
            if approved.is_some() {
                replace_local(&partial, local)?;
            } else {
                fs::hard_link(&partial, local)
                    .context("Cannot publish download without overwrite")?;
            }
            Ok(TransferSummary {
                transferred_files: 1,
                skipped_files: 0,
            })
        })();
        drop(output);
        if identity.is_some() && resume::keep_partial(&result) {
            return result;
        }
        let cleanup = fs::remove_file(&partial);
        let summary = result?;
        // A replace consumes the partial, while no-overwrite publication links it.
        if let Err(error) = cleanup {
            ensure!(
                error.kind() == io::ErrorKind::NotFound,
                "下载完成但临时文件清理失败：{error}"
            );
        }
        Ok(summary)
    }
    /// Streams a bounded-duration command while retaining only bounded output
    /// tails. Output beyond the retained tail is still drained and delivered to
    /// the callback; verbosity must never terminate a package installation.
    /// Input is sent on stdin and is never added to command/error text.
    pub fn exec_stream(
        &self,
        command: &str,
        stdin: Option<&[u8]>,
        timeout: Duration,
        on_output: impl FnMut(CommandStream, &[u8]),
    ) -> Result<CommandOutput> {
        let stdin = stdin.unwrap_or_default();
        ensure!(stdin.len() <= 4096, "Command stdin exceeds 4096-byte limit");
        self.exec_stream_input(command, stdin, timeout, false, on_output)
    }

    /// Uploads bounded task plans to their original SSH account, independently
    /// of sudo password input. Only the fixed staging programs use this path.
    /// A successful response requires the complete input to have been sent.
    pub fn exec_task_upload(
        &self,
        command: &str,
        input: &[u8],
        timeout: Duration,
        on_output: impl FnMut(CommandStream, &[u8]),
    ) -> Result<CommandOutput> {
        ensure!(
            matches!(
                command.lines().next(),
                Some(
                    "# arcnix:record-cleanup:stage"
                        | "# arcnix:record-recovery:stage"
                        | "# arcnix:audit-cleanup:stage"
                        | "# arcnix:task-stop:stage"
                )
            ) && command.len() <= 32 * 1024,
            "Task upload requires a fixed staging command"
        );
        ensure!(input.len() <= 4 * 1024 * 1024, "Task upload exceeds 4 MiB");
        self.exec_stream_input(command, input, timeout, true, on_output)
    }

    fn exec_stream_input(
        &self,
        command: &str,
        stdin: &[u8],
        timeout: Duration,
        require_complete_input: bool,
        mut on_output: impl FnMut(CommandStream, &[u8]),
    ) -> Result<CommandOutput> {
        self.exec_stream_controlled(
            command,
            stdin,
            timeout,
            require_complete_input,
            None,
            true,
            |kind, bytes| {
                on_output(kind, bytes);
                Ok(())
            },
        )
    }
    pub(crate) fn exec_stream_checked(
        &self,
        command: &str,
        stdin: Option<&[u8]>,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
        retain_stdout: bool,
        on_output: impl FnMut(CommandStream, &[u8]) -> Result<()>,
    ) -> Result<CommandOutput> {
        let stdin = stdin.unwrap_or_default();
        ensure!(stdin.len() <= 4096, "Command stdin exceeds 4096-byte limit");
        self.exec_stream_controlled(
            command,
            stdin,
            timeout,
            false,
            cancel,
            retain_stdout,
            on_output,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn exec_stream_controlled(
        &self,
        command: &str,
        stdin: &[u8],
        timeout: Duration,
        require_complete_input: bool,
        cancel: Option<&AtomicBool>,
        retain_stdout: bool,
        on_output: impl FnMut(CommandStream, &[u8]) -> Result<()>,
    ) -> Result<CommandOutput> {
        self.exec_stream_inner(
            command,
            stdin,
            None,
            timeout,
            false,
            require_complete_input,
            &|| cancel.map_or(Ok(()), check_cancel),
            retain_stdout,
            on_output,
        )
    }

    /// Streams a command that may run for longer than an hour. It fails only
    /// when no output arrives for `idle`, so the command must write
    /// regularly, for example a heartbeat.
    pub(crate) fn exec_stream_idle(
        &self,
        command: &str,
        idle: Duration,
        cancel: &AtomicBool,
        on_output: impl FnMut(CommandStream, &[u8]) -> Result<()>,
    ) -> Result<CommandOutput> {
        self.exec_stream_inner(
            command,
            &[],
            None,
            idle,
            true,
            false,
            &|| check_cancel(cancel),
            // Callers read progress from the callback; keep no stdout tail.
            false,
            on_output,
        )
    }

    /// Streams a command whose input is decided while it runs: what `on_output` stages is written
    /// after what was staged before, and the input stays open until it is closed. `check` runs
    /// between every step and ends the command locally when it fails.
    pub(crate) fn exec_stream_staged(
        &self,
        command: &str,
        input: &StagedInput,
        timeout: Duration,
        check: &dyn Fn() -> Result<()>,
        on_output: impl FnMut(CommandStream, &[u8]) -> Result<()>,
    ) -> Result<CommandOutput> {
        self.exec_stream_inner(
            command,
            &[],
            Some(input),
            timeout,
            false,
            false,
            check,
            // The caller keeps what it needs from the callback.
            false,
            on_output,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_stream_inner(
        &self,
        command: &str,
        stdin: &[u8],
        staged: Option<&StagedInput>,
        timeout: Duration,
        idle: bool,
        require_complete_input: bool,
        check: &dyn Fn() -> Result<()>,
        retain_stdout: bool,
        mut on_output: impl FnMut(CommandStream, &[u8]) -> Result<()>,
    ) -> Result<CommandOutput> {
        ensure!(!command.contains('\0'), "Command contains NUL");
        ensure!(
            (Duration::from_secs(1)..=Duration::from_secs(3600)).contains(&timeout),
            "Command timeout must be between 1 second and 1 hour"
        );
        let mut deadline = Instant::now() + timeout;
        let _restore = BlockingRestore {
            session: &self.session,
            blocking: self.session.is_blocking(),
        };
        self.session.set_blocking(false);
        let mut channel = stream_retry_checked(deadline, check, || self.session.channel_session())
            .context("Cannot open streaming command channel")?;
        let result = (|| {
            stream_retry_checked(deadline, check, || channel.exec(command))
                .context("Cannot start streaming command")?;
            let mut written = 0;
            // What is being written now: `stdin`, then each staged part in turn.
            let mut part: Option<Zeroizing<Vec<u8>>> = None;
            let mut eof_sent = false;
            let mut stdout = OutputTail::default();
            let mut stderr = OutputTail::default();
            let mut buffer = [0u8; 8192];
            loop {
                stream_deadline(deadline)?;
                check()?;
                let mut advanced = false;
                if written == part.as_ref().map_or(stdin.len(), |part| part.len())
                    && let Some(next) = staged.and_then(StagedInput::take)
                {
                    part = Some(next);
                    written = 0;
                }
                let stdin = part.as_ref().map_or(stdin, |part| part.as_slice());
                // Drain both output streams while uploading. A staging error
                // or a full SSH output window must not deadlock a large input.
                if written < stdin.len() && !channel.eof() {
                    match channel.write(&stdin[written..]) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "Cannot send command stdin",
                            )
                            .into());
                        }
                        Ok(count) => {
                            written += count;
                            advanced = true;
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(_) if channel.eof() => {}
                        Err(error) => {
                            return Err(crate::connection::transport_error::stream_error(
                                &self.session,
                                error,
                            ));
                        }
                    }
                }
                if written == stdin.len()
                    && staged.is_none_or(StagedInput::is_done)
                    && !eof_sent
                    && !channel.eof()
                {
                    match channel.send_eof() {
                        Ok(()) => {
                            eof_sent = true;
                            advanced = true;
                        }
                        Err(error) if error.code() == ErrorCode::Session(-37) => {}
                        Err(_) if channel.eof() => {}
                        Err(error) => {
                            return Err(error).context("Cannot finish command stdin");
                        }
                    }
                }
                for (id, kind, tail) in [
                    (0, CommandStream::Stdout, &mut stdout),
                    (1, CommandStream::Stderr, &mut stderr),
                ] {
                    match channel.stream(id).read(&mut buffer) {
                        Ok(0) => {}
                        Ok(count) => {
                            if id != 0 || retain_stdout {
                                tail.push(&buffer[..count]);
                            }
                            on_output(kind, &buffer[..count])?;
                            advanced = true;
                            if idle {
                                deadline = Instant::now() + timeout;
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(error) => {
                            return Err(crate::connection::transport_error::stream_error(
                                &self.session,
                                error,
                            ));
                        }
                    }
                }
                if channel.eof() && !advanced {
                    break;
                }
                if !advanced {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            ensure!(
                !require_complete_input || (part.is_none() && written == stdin.len()),
                "Task upload stopped before the complete input was sent"
            );
            stream_retry_checked(deadline, check, || channel.wait_close())
                .context("Cannot finish streaming command")?;
            Ok(CommandOutput {
                stdout: stdout.text(),
                stderr: stderr.text(),
                exit_code: channel.exit_status()?,
            })
        })();
        if result.is_err() {
            let _ = channel.close();
        }
        result
    }

    /// Drain stdout incrementally without retaining a second copy. Check the
    /// caller even while the remote process is silent or opening a channel.
    pub(crate) fn read_command_while(
        &self,
        command: &str,
        active: &dyn Fn() -> bool,
        mut consume: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let result = self.exec_stream_inner(
            command,
            &[],
            None,
            TIMEOUT,
            false,
            false,
            &|| {
                ensure!(active(), "Session changed during command");
                Ok(())
            },
            false,
            |kind, bytes| {
                if matches!(kind, CommandStream::Stdout) {
                    consume(bytes)?;
                }
                Ok(())
            },
        )?;
        ensure!(
            result.exit_code == 0,
            "Remote command failed ({}): {}",
            result.exit_code,
            result.stderr.trim()
        );
        Ok(())
    }

    pub fn exec(&self, command: &str) -> Result<CommandOutput> {
        self.exec_with(command, false)
    }

    /// [`Self::exec`] with the command's input closed at once, as `ssh -n` does: a server that
    /// runs something else for every command (`ForceCommand internal-sftp`) ends it at once
    /// instead of waiting for input until the timeout.
    pub fn exec_without_input(&self, command: &str) -> Result<CommandOutput> {
        self.exec_with(command, true)
    }

    fn exec_with(&self, command: &str, close_input: bool) -> Result<CommandOutput> {
        ensure!(!command.contains('\0'), "Command contains NUL");
        let mut channel = self
            .session
            .channel_session()
            .context("Cannot open SSH command channel")?;
        channel
            .exec(command)
            .context("Cannot execute remote command")?;
        if close_input {
            channel
                .send_eof()
                .context("Cannot close the remote command's input")?;
        }
        self.session.set_blocking(false);
        let result = (|| {
            let deadline = Instant::now() + TIMEOUT;
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut buffer = [0; 8192];
            loop {
                let mut advanced = false;
                for (stream, destination) in [(0, &mut stdout), (1, &mut stderr)] {
                    match channel.stream(stream).read(&mut buffer) {
                        Ok(0) => {}
                        Ok(n) => {
                            destination.extend_from_slice(&buffer[..n]);
                            advanced = true;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                ensure!(
                    stdout.len() + stderr.len() <= OUTPUT_LIMIT,
                    "Command output exceeded 1 MiB limit"
                );
                if channel.eof() && !advanced {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Remote command timed out after 15 seconds",
                    )
                    .into());
                }
                if !advanced {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            // Waiting for channel-close can itself EAGAIN; poll with deadline.
            loop {
                match channel.wait_close() {
                    Ok(()) => break,
                    Err(e) if e.code() == ErrorCode::Session(-37) && Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(CommandOutput {
                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
                exit_code: channel.exit_status()?,
            })
        })();
        if result.is_err() {
            let _ = channel.close();
        }
        drop(channel);
        self.session.set_blocking(true);
        result
    }
    pub fn server_info(&self) -> Result<ServerInfo> {
        // Fixed commands avoid interpolation and tolerate non-Linux hosts.
        fn field(session: &RemoteSession, command: &str) -> Result<String> {
            let result = session.exec(command)?;
            if result.exit_code == 0 {
                Ok(result.stdout.trim().to_owned())
            } else {
                Ok(format!("Unavailable: {}", result.stderr.trim()))
            }
        }
        Ok(ServerInfo {
            hostname: field(self, "hostname")?,
            os: field(self, "uname -sr")?,
            uptime: field(self, "uptime")?,
            memory: field(self, "free -h")?,
            disk: field(self, "df -h /")?,
        })
    }
}

fn tree_remote(root: &str, relative: &str) -> String {
    if relative.is_empty() {
        root.to_owned()
    } else {
        format!("{}/{relative}", root.trim_end_matches('/'))
    }
}

fn tree_local(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .filter(|part| !part.is_empty())
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

fn scan_local(
    root: &Path,
    relative: &str,
    depth: usize,
    cancel: &AtomicBool,
    plan: &mut TreePlan,
) -> Result<()> {
    check_cancel(cancel)?;
    ensure!(
        depth <= TREE_DEPTH_LIMIT,
        "目录深度超过 {TREE_DEPTH_LIMIT} 层"
    );
    let remaining = TREE_ENTRY_LIMIT - plan.entries.len();
    let mut entries = fs::read_dir(tree_local(root, relative))?
        .take(remaining + 1)
        .collect::<io::Result<Vec<_>>>()?;
    ensure!(
        entries.len() <= remaining,
        "目录超过 {TREE_ENTRY_LIMIT} 个项目"
    );
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        check_cancel(cancel)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("文件名不是有效 Unicode"))?;
        ensure!(
            !name.is_empty() && name != "." && name != ".." && !name.contains('/'),
            "无效文件名"
        );
        validate_path(&name)?;
        let relative = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        let metadata = fs::symlink_metadata(entry.path())?;
        ensure!(
            !metadata.is_symlink(),
            "目录包含符号链接：{}",
            entry.path().display()
        );
        ensure!(
            metadata.is_dir() || metadata.is_file(),
            "目录包含非普通文件：{}",
            entry.path().display()
        );
        plan.push(
            relative.clone(),
            metadata.is_dir(),
            if metadata.is_dir() { 0 } else { metadata.len() },
            local_modified(&metadata),
        )?;
        if metadata.is_dir() {
            scan_local(root, &relative, depth + 1, cancel, plan)?;
        }
    }
    Ok(())
}

fn validate_download_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':', '\0']),
        "不安全的下载文件名：{name}"
    );
    #[cfg(windows)]
    {
        ensure!(
            !name.ends_with(['.', ' ']) && !name.chars().any(|c| c < ' ' || "<>\"|?*".contains(c)),
            "Windows 不支持文件名：{name}"
        );
        let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.as_bytes()[3].is_ascii_digit());
        ensure!(!reserved, "Windows 设备名不能用作下载文件名：{name}");
    }
    Ok(())
}

/// A read limit as an error names it: whole MiB, otherwise KiB (a 256 KiB limit is not "0 MiB").
fn size_limit(limit: usize) -> String {
    const MIB: usize = 1024 * 1024;
    if limit >= MIB && limit.is_multiple_of(MIB) {
        format!("{} MiB", limit / MIB)
    } else {
        format!("{} KiB", limit.div_ceil(1024))
    }
}

fn validate_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty() && !path.contains('\0'),
        "Remote path is empty or contains NUL"
    );
    // ssh2 normalizes backslashes into separators on Windows; reject such Unix
    // filenames rather than accidentally operating on a different remote path.
    ensure!(
        !path.contains('\\'),
        "Remote paths containing backslash are unsupported"
    );
    Ok(())
}
fn path_string(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .context("Remote path is not valid Unicode")
}
/// A file was not the same before and after it was read.
#[derive(Debug)]
pub(crate) struct ChangedWhileRead;
impl std::fmt::Display for ChangedWhileRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Remote file changed while reading; reopen it.")
    }
}
impl std::error::Error for ChangedWhileRead {}

fn remote_partial(path: &str) -> Result<String> {
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    ensure!(
        !name.is_empty() && name != "." && name != "..",
        "Remote destination must name a file"
    );
    Ok(format!("{parent}/.arcnix-{}.part", new_id())
        .trim_start_matches(if parent.is_empty() && !path.starts_with('/') {
            '/'
        } else {
            '\0'
        })
        .to_owned())
}
fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(TransferCancelled.into());
    }
    Ok(())
}
fn stat_can_match_versioned_sync(
    stat: &ssh2::FileStat,
    baseline: &crate::files::text_files::Version,
    candidate_len: usize,
) -> Result<bool> {
    if !stat.is_file() || stat.file_type().is_symlink() {
        return Ok(false);
    }
    let mode = stat.perm.context("Remote permissions unavailable")? & 0o7777;
    let matches_baseline = stat.size == Some(baseline.size)
        && stat.mtime == baseline.modified
        && mode == baseline.mode
        && stat.uid == baseline.uid
        && stat.gid == baseline.gid;
    let can_match_retry = stat.size == Some(candidate_len as u64);
    Ok(matches_baseline || can_match_retry)
}

fn tree_stat_complete(stat: &ssh2::FileStat) -> bool {
    stat.perm.is_some() && (stat.is_dir() || stat.file_type().is_symlink() || stat.size.is_some())
}

fn copy_with_progress(
    input: &mut impl Read,
    output: &mut impl Write,
    total: u64,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(u64, u64),
) -> Result<()> {
    let mut transferred = 0u64;
    let mut buffer = vec![0u8; TRANSFER_CHUNK_SIZE];
    progress(0, total);
    loop {
        check_cancel(cancel)?;
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        check_cancel(cancel)?;
        output.write_all(&buffer[..count])?;
        transferred += count as u64;
        progress(transferred, total.max(transferred));
    }
    check_cancel(cancel)?;
    ensure!(
        transferred == total,
        "Source file size changed during transfer ({transferred} bytes read, expected {total})"
    );
    Ok(())
}

fn shell_path(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

fn local_modified(metadata: &fs::Metadata) -> Option<u64> {
    metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|t| t.as_secs())
}
fn local_target(path: &Path) -> Result<Option<(u64, Option<u64>)>> {
    match fs::symlink_metadata(path) {
        Ok(stat) => {
            ensure!(
                stat.is_file() && !stat.is_symlink(),
                "目标不是普通文件，不能覆盖：{}",
                path.display()
            );
            Ok(Some((stat.len(), local_modified(&stat))))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("无法读取目标文件信息"),
    }
}
fn ensure_local_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(stat) => {
            ensure!(
                stat.is_dir() && !stat.is_symlink(),
                "目标不是普通目录，不能合并：{}",
                path.display()
            );
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(path)
            .context("无法创建目标目录")
            .map(|()| false),
        Err(error) => Err(error).context("无法读取目标目录信息"),
    }
}
fn resolve_conflict(
    callback: &mut impl FnMut(&TransferConflict) -> Result<ConflictAction>,
    conflict: TransferConflict,
    cancel: &AtomicBool,
) -> Result<bool> {
    check_cancel(cancel)?;
    let decision = callback(&conflict)?;
    check_cancel(cancel)?;
    match decision {
        ConflictAction::Overwrite => Ok(false),
        ConflictAction::Skip => Ok(true),
        ConflictAction::Cancel => Err(TransferCancelled.into()),
    }
}
fn replace_local(from: &Path, to: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW};
        let mut from: Vec<u16> = from.as_os_str().encode_wide().collect();
        let mut to: Vec<u16> = to.as_os_str().encode_wide().collect();
        ensure!(!from.contains(&0) && !to.contains(&0), "Path contains NUL");
        from.push(0);
        to.push(0);
        // SAFETY: live NUL-terminated UTF-16 buffers. The same-directory move
        // replaces only after the complete temporary file has been flushed.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_REPLACE_EXISTING) } == 0 {
            return Err(io::Error::last_os_error()).context("无法原子替换本地文件，原文件已保留");
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to).context("无法原子替换本地文件，原文件已保留")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Review 4: Ask Copilot's 256 KiB read limit was named "0 MiB".
    #[test]
    fn read_limits_are_named_in_the_unit_that_fits() {
        assert_eq!(size_limit(256 * 1024), "256 KiB");
        assert_eq!(size_limit(1024 * 1024), "1 MiB");
        assert_eq!(size_limit(4 * 1024 * 1024), "4 MiB");
        assert_eq!(size_limit(1536 * 1024), "1536 KiB");
    }
    fn kexinit(lists: &[&[u8]]) -> Vec<u8> {
        let mut payload = vec![20];
        payload.extend([7; 16]);
        for list in lists {
            payload.extend((list.len() as u32).to_be_bytes());
            payload.extend(*list);
        }
        payload
    }
    #[test]
    fn kexinit_yields_the_server_host_key_algorithms() {
        let payload = kexinit(&[
            b"curve25519-sha256",
            b"rsa-sha2-512,rsa-sha2-256,ssh-ed25519",
            b"aes128-ctr",
        ]);
        assert_eq!(
            kexinit_host_key_algorithms(&payload).unwrap(),
            ["rsa-sha2-512", "rsa-sha2-256", "ssh-ed25519"]
        );
        assert!(
            kexinit_host_key_algorithms(&kexinit(&[b"kex", b""]))
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn malformed_kexinit_is_an_error_not_an_empty_offer() {
        let mut wrong_message = kexinit(&[b"kex", b"ssh-ed25519"]);
        wrong_message[0] = 21;
        assert!(kexinit_host_key_algorithms(&wrong_message).is_err());
        assert!(kexinit_host_key_algorithms(&[20; 10]).is_err());
        let mut truncated = kexinit(&[b"kex", b"ssh-ed25519"]);
        truncated.truncate(truncated.len() - 3);
        assert!(kexinit_host_key_algorithms(&truncated).is_err());
        let mut oversized = kexinit(&[b"kex"]);
        oversized.extend(u32::MAX.to_be_bytes());
        assert!(kexinit_host_key_algorithms(&oversized).is_err());
    }
    #[test]
    fn algorithms_signing_with_one_key_share_a_family() {
        for algorithm in ["ssh-rsa", "rsa-sha2-256", "rsa-sha2-512"] {
            assert_eq!(host_key_family(algorithm), "ssh-rsa", "{algorithm}");
        }
        for algorithm in [
            "rsa-sha2-256-cert-v01@openssh.com",
            "rsa-sha2-512-cert-v01@openssh.com",
        ] {
            assert_eq!(
                host_key_family(algorithm),
                host_key_family("ssh-rsa-cert-v01@openssh.com")
            );
            assert_ne!(host_key_family(algorithm), host_key_family("ssh-rsa"));
        }
        assert_ne!(
            host_key_family("ssh-ed25519-cert-v01@openssh.com"),
            host_key_family("ssh-ed25519")
        );
        assert_ne!(
            host_key_family("ecdsa-sha2-nistp256"),
            host_key_family("ecdsa-sha2-nistp384")
        );
        assert_eq!(host_key_family("ssh-dss"), "ssh-dss");
    }
    #[test]
    fn unaddressable_wire_names_do_not_alias_valid_entries() {
        assert!(addressable_name(b"bad-\xff".to_vec()).is_none());
        assert!(addressable_name(br"folder\file".to_vec()).is_none());
        assert_eq!(
            addressable_name("bad-�".as_bytes().to_vec()).as_deref(),
            Some("bad-�")
        );
    }

    #[test]
    fn tree_download_names_cannot_escape_or_alias_windows_files() {
        for name in ["..", ".", "a/b", "a\\b", "D:escape", "file:stream", ""] {
            assert!(validate_download_name(name).is_err(), "{name}");
        }
        #[cfg(windows)]
        for name in [
            "CON",
            "nul.txt",
            "com1.log",
            "LPT9",
            "trailing.",
            "trailing ",
            "x?y",
        ] {
            assert!(validate_download_name(name).is_err(), "{name}");
        }
        assert!(validate_download_name("中文 空格.bin").is_ok());
    }

    #[test]
    fn local_tree_preflight_enforces_depth_before_transfer() -> Result<()> {
        let root = std::env::temp_dir().join(format!("arcnix-tree-scan-{}", new_id()));
        fs::create_dir(&root)?;
        let result = (|| {
            let mut path = root.clone();
            for _ in 0..=TREE_DEPTH_LIMIT {
                path = path.join("d");
                fs::create_dir(&path)?;
            }
            let result = scan_local(
                &root,
                "",
                0,
                &AtomicBool::new(false),
                &mut TreePlan::default(),
            );
            assert!(result.unwrap_err().to_string().contains("目录深度"));
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }
    #[test]
    fn transfer_cancellation_is_typed_and_stops_copy() {
        let cancel = AtomicBool::new(false);
        let data = vec![42u8; TRANSFER_CHUNK_SIZE * 3];
        let mut output = Vec::new();
        let result = copy_with_progress(
            &mut data.as_slice(),
            &mut output,
            data.len() as u64,
            &cancel,
            &mut |done, _| {
                if done > 0 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
        );
        assert!(result.unwrap_err().is::<TransferCancelled>());
        assert_eq!(output.len(), TRANSFER_CHUNK_SIZE);
    }

    #[test]
    fn versioned_sync_preflight_fast_rejects_mismatched_stat_and_keeps_retry_window() {
        let baseline = crate::files::text_files::Version {
            hash: [7; 32],
            size: 1024,
            modified: Some(1_700_000_000),
            mode: 0o640,
            uid: Some(1000),
            gid: Some(1000),
        };
        let regular = |size, mtime, perm: u32| ssh2::FileStat {
            size: Some(size),
            uid: Some(1000),
            gid: Some(1000),
            perm: Some(0o100000 | perm),
            atime: None,
            mtime,
        };
        assert!(
            stat_can_match_versioned_sync(
                &regular(1024, Some(1_700_000_000), 0o640),
                &baseline,
                2048
            )
            .unwrap()
        );
        // A lost reply after publishing 2048 bytes has a new size/mtime, so content digest still
        // runs.
        assert!(
            stat_can_match_versioned_sync(
                &regular(2048, Some(1_700_000_010), 0o640),
                &baseline,
                2048
            )
            .unwrap()
        );
        // Neither baseline nor candidate size matches: reject immediately without downloading up to
        // 64 MiB.
        assert!(
            !stat_can_match_versioned_sync(
                &regular(4096, Some(1_700_000_010), 0o640),
                &baseline,
                2048
            )
            .unwrap()
        );
        // Symlink or directory never qualifies even if byte size matches.
        let symlink = ssh2::FileStat {
            perm: Some(0o120777),
            ..regular(1024, Some(1_700_000_000), 0o777)
        };
        assert!(!stat_can_match_versioned_sync(&symlink, &baseline, 1024).unwrap());
    }

    #[test]
    fn tree_scan_reuses_complete_readdir_stats_and_requests_lstat_when_incomplete() {
        let complete_file = ssh2::FileStat {
            size: Some(128),
            uid: None,
            gid: None,
            perm: Some(0o100644),
            atime: None,
            mtime: Some(1),
        };
        let complete_dir = ssh2::FileStat {
            size: None,
            perm: Some(0o040755),
            ..complete_file
        };
        let complete_link = ssh2::FileStat {
            size: None,
            perm: Some(0o120777),
            ..complete_file
        };
        let missing_size = ssh2::FileStat {
            size: None,
            ..complete_file
        };
        let missing_perm = ssh2::FileStat {
            perm: None,
            ..complete_file
        };
        assert!(tree_stat_complete(&complete_file));
        assert!(tree_stat_complete(&complete_dir));
        assert!(tree_stat_complete(&complete_link));
        assert!(!tree_stat_complete(&missing_size));
        assert!(!tree_stat_complete(&missing_perm));
    }
    #[test]
    fn detects_source_size_change() {
        assert!(
            copy_with_progress(
                &mut b"short".as_slice(),
                &mut Vec::new(),
                20,
                &AtomicBool::new(false),
                &mut |_, _| {}
            )
            .is_err()
        );
    }
    #[test]
    fn partial_paths_remain_in_destination_directory() -> Result<()> {
        assert!(remote_partial("/file")?.starts_with("/.arcnix-"));
        assert!(remote_partial("folder/file")?.starts_with("folder/.arcnix-"));
        assert!(remote_partial("file")?.starts_with(".arcnix-"));
        assert!(remote_partial("folder/").is_err());
        Ok(())
    }

    /// The interrupter shuts the socket down from another thread. Every later read on it fails at
    /// once on every system; on Unix a read already blocked on it returns at once too.
    #[test]
    fn an_interrupter_ends_reads_on_the_socket_at_once() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let connect = || {
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let server = listener.accept().unwrap().0;
            client
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            (client, server)
        };
        let ended = |read: io::Result<usize>| read.map_or(true, |n| n == 0);

        let (mut client, _server) = connect();
        Interrupter(client.try_clone().unwrap()).interrupt();
        let started = Instant::now();
        assert!(ended(client.read(&mut [0u8; 16])), "no data after it");
        assert!(started.elapsed() < Duration::from_secs(5));

        #[cfg(unix)]
        {
            let (mut client, _server) = connect();
            let interrupter = Interrupter(client.try_clone().unwrap());
            let blocked = std::thread::spawn(move || {
                let started = Instant::now();
                (ended(client.read(&mut [0u8; 16])), started.elapsed())
            });
            std::thread::sleep(Duration::from_millis(100));
            interrupter.interrupt();
            let (ended, waited) = blocked.join().unwrap();
            assert!(ended, "the blocked read ended without data");
            assert!(
                waited < Duration::from_secs(5),
                "it did not wait for its timeout"
            );
        }
    }
}
