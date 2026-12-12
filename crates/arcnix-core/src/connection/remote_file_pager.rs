//! An editor session owns its search cursor and the channels for authorized
//! large-file panes. Each request borrows the worker’s current transport.
use std::io::{Seek, SeekFrom};

use super::file_admin::{PROMPT, admin_failure};
use super::*;
use crate::files::text_files::{PAGE_BYTES, TextRange, TextSnapshot, decode_page, sample_tail};

pub(super) fn command(path: &str) -> String {
    let program = shell_path(include_str!("remote_file_admin.py"));
    format!(
        "/usr/bin/python3 -I -c {program} --page {}",
        shell_path(path)
    )
}

pub(super) struct Reader {
    path: String,
    channel: ssh2::Channel,
    position: u64,
}

impl Reader {
    fn segment(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<(TextSnapshot, usize)> {
        writeln!(self.channel, "{offset} {}", bytes.len())?;
        let mut header = [0; 20];
        self.channel.read_exact(&mut header)?;
        let size = u64::from_be_bytes(header[..8].try_into().unwrap());
        let modified = u64::from_be_bytes(header[8..16].try_into().unwrap());
        let count = u32::from_be_bytes(header[16..].try_into().unwrap()) as usize;
        let output = bytes.get_mut(..count).ok_or(io::ErrorKind::InvalidData)?;
        self.channel.read_exact(output)?;
        Ok((
            TextSnapshot {
                size,
                modified: Some(modified),
            },
            count,
        ))
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let (_, count) = self.segment(self.position, buf)?;
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for Reader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let SeekFrom::Start(offset) = pos else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        self.position = offset;
        Ok(offset)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let _ = self.channel.send_eof();
        let _ = self.channel.close();
    }
}

fn verify(current: TextSnapshot, expected: TextSnapshot) -> Result<()> {
    ensure!(
        current.size > expected.size || current == expected,
        crate::connection::file_capabilities::VersionConflict(
            "Remote file changed. Reopen the file."
        )
    );
    Ok(())
}

/// Owned by the workbench, independent of the SSH transport.
#[derive(Default)]
pub struct EditorSession {
    connection: Option<String>,
    search_reader: Option<SearchReader>,
    admin_pages: std::collections::HashMap<u64, Reader>,
}

impl EditorSession {
    /// A worker can reconnect to the same host. Never reuse a descriptor
    /// across authenticated connections, even when path and cursor match.
    pub fn bind<'a>(&'a mut self, remote: &'a RemoteSession) -> RemoteEditor<'a> {
        let connection = remote.connection_id();
        if self.connection.as_deref() != Some(connection) {
            *self = Self {
                connection: Some(connection.to_owned()),
                ..Self::default()
            };
        }
        RemoteEditor {
            remote,
            editor: self,
        }
    }
}

pub struct RemoteEditor<'a> {
    remote: &'a RemoteSession,
    editor: &'a mut EditorSession,
}

struct SearchReader {
    cursor: u64,
    path: String,
    snapshot: crate::files::text_files::TextSnapshot,
    next: u64,
    overlap: Vec<u8>,
    file: ssh2::File,
}

impl RemoteEditor<'_> {
    pub fn remote(&self) -> &RemoteSession {
        self.remote
    }

    /// Number of open search descriptors and authorized page channels.
    pub fn open_reader_count(&self) -> usize {
        self.editor.admin_pages.len() + usize::from(self.editor.search_reader.is_some())
    }

    pub(crate) fn close_editor_readers(&mut self) {
        *self.editor = EditorSession::default();
    }

    pub(crate) fn read_text_range(
        &mut self,
        path: &str,
        offset: u64,
        snapshot: crate::files::text_files::TextSnapshot,
        cursor: Option<u64>,
        check: impl Fn() -> Result<()>,
    ) -> Result<crate::files::text_files::TextRange> {
        use crate::files::deletion::FileSystem;
        use crate::files::text_files::PAGE_BYTES;
        ensure!(
            offset <= snapshot.size && offset.is_multiple_of(PAGE_BYTES),
            "Invalid page offset"
        );
        let next = offset.saturating_add(PAGE_BYTES).min(snapshot.size);
        let start = offset.saturating_sub(3);
        let end = next.saturating_add(1).min(snapshot.size);
        let verify = |stat: ssh2::FileStat| -> Result<()> {
            // Search the original extent of a growing log. A shorter file or an
            // in-place change with a new timestamp invalidates that snapshot.
            ensure!(
                stat.is_file()
                    && stat.size.is_some_and(|len| len > snapshot.size
                        || (len == snapshot.size && stat.mtime == snapshot.modified)),
                "Remote file changed. Run the search again."
            );
            Ok(())
        };
        let cached = cursor.and_then(|id| {
            self.editor.search_reader.take_if(|r| {
                r.cursor == id && r.path == path && r.snapshot == snapshot && r.next == offset
            })
        });
        let (mut file, mut bytes) = if let Some(reader) = cached {
            (reader.file, reader.overlap)
        } else {
            let sftp = self.remote.sftp()?;
            let normalized = DeleteFiles(sftp).normalize(path)?;
            ensure!(
                sftp.realpath(&normalized)? == normalized,
                "Linked paths cannot be searched"
            );
            verify(sftp.lstat(&normalized)?)?;
            let mut file = sftp.open(&normalized)?;
            verify(file.stat()?)?;
            file.seek(SeekFrom::Start(start))?;
            (file, Vec::new())
        };
        let buffered = bytes.len();
        bytes.resize((end - start) as usize, 0);
        for part in bytes[buffered..].chunks_mut(32768) {
            check()?;
            file.read_exact(part)?;
        }
        verify(file.stat()?)?;
        let range = crate::files::text_files::decode_page(&bytes, start, offset, next)?;
        if let Some(cursor) = cursor
            && range.next < snapshot.size
        {
            self.editor.search_reader = Some(SearchReader {
                cursor,
                path: path.to_owned(),
                snapshot,
                next,
                overlap: bytes[(next - 3 - start) as usize..].to_vec(),
                file,
            });
        }
        Ok(range)
    }

    pub(crate) fn close_search_reader(&mut self, cursor: Option<u64>) {
        self.editor
            .search_reader
            .take_if(|reader| cursor.is_none_or(|id| reader.cursor == id));
    }

    pub(crate) fn open_admin_page(
        &mut self,
        handle: u64,
        retry: &AdminTextRetry,
        password: &str,
        snapshot: TextSnapshot,
    ) -> Result<(TextSnapshot, [u8; 32])> {
        ensure!(
            password.len() <= 4095 && !password.contains(['\0', '\r', '\n']),
            "Invalid administrator password"
        );
        ensure!(
            !self.editor.admin_pages.contains_key(&handle),
            "Page is already open"
        );
        let mut channel = self.start_page_reader(&retry.path, password)?;
        channel.write_all(b"\xffarcnix-pages-v1\n")?;
        let mut reader = Reader {
            path: retry.path.clone(),
            channel,
            position: 0,
        };
        let (current, _) = reader.segment(0, &mut [])?;
        verify(current, snapshot)?;
        let initial = sample_tail(&mut reader, current, snapshot, None)?;
        self.editor.admin_pages.insert(handle, reader);
        Ok(initial)
    }

    fn start_page_reader(&self, path: &str, password: &str) -> Result<ssh2::Channel> {
        let mut channel = self.remote.session.channel_session()?;
        channel.exec(&format!(
            "export LC_ALL=C; exec /usr/bin/sudo -k -S -p '{PROMPT}' -- {}",
            command(path)
        ))?;
        let input = zeroize::Zeroizing::new(format!("{password}\n"));
        let mut written = 0;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut buffer = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(45);
        let _restore = BlockingRestore {
            session: &self.remote.session,
            blocking: self.remote.session.is_blocking(),
        };
        self.remote.session.set_blocking(false);
        loop {
            stream_deadline(deadline)?;
            for (stream, output) in [(0, &mut stdout), (1, &mut stderr)] {
                match channel.stream(stream).read(&mut buffer) {
                    Ok(n) => {
                        ensure!(output.len() + n <= 65536, "Unexpected sudo response");
                        output.extend_from_slice(&buffer[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e.into()),
                }
            }
            if stdout == b"ready\n" {
                return Ok(channel);
            }
            ensure!(
                b"ready\n".starts_with(&stdout),
                "Unexpected SSH file reader response"
            );
            let message = String::from_utf8_lossy(&stderr);
            if channel.eof() {
                return Err(admin_failure(&message, password));
            }
            // Only sudo receives the password. A second challenge means the
            // first attempt failed; end the channel instead of waiting again.
            let challenges = message.matches(PROMPT).count();
            if challenges > 0 && password.is_empty() {
                return Err(SudoPasswordRequired.into());
            }
            ensure!(
                challenges < 2,
                "The server could not authorize opening this file"
            );
            if challenges == 1 && written < input.len() {
                match channel.write(&input.as_bytes()[written..]) {
                    Ok(0) => bail!("The SSH password prompt closed"),
                    Ok(n) => written += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e.into()),
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn admin_page(&mut self, handle: u64, path: &str) -> Result<&mut Reader> {
        self.editor
            .admin_pages
            .get_mut(&handle)
            .filter(|r| r.path == path)
            .context("File viewer closed")
    }

    pub(crate) fn admin_text_range(
        &mut self,
        handle: u64,
        path: &str,
        offset: u64,
        snapshot: TextSnapshot,
    ) -> Result<TextRange> {
        ensure!(
            offset <= snapshot.size && offset.is_multiple_of(PAGE_BYTES),
            "Invalid page offset"
        );
        let next = offset.saturating_add(PAGE_BYTES).min(snapshot.size);
        let start = offset.saturating_sub(3);
        let mut bytes = vec![0; (next.saturating_add(1).min(snapshot.size) - start) as usize];
        let (current, count) = self.admin_page(handle, path)?.segment(start, &mut bytes)?;
        verify(current, snapshot)?;
        ensure!(count == bytes.len(), "Remote file was truncated");
        decode_page(&bytes, start, offset, next)
    }

    pub(crate) fn poll_admin_page(
        &mut self,
        handle: u64,
        path: &str,
        previous: TextSnapshot,
        stamp: Option<[u8; 32]>,
    ) -> Result<(TextSnapshot, [u8; 32])> {
        let reader = self.admin_page(handle, path)?;
        let (current, _) = reader.segment(0, &mut [])?;
        verify(current, previous)?;
        if current.size == previous.size
            && let Some(stamp) = stamp
        {
            return Ok((previous, stamp));
        }
        sample_tail(reader, current, previous, stamp)
    }

    pub(crate) fn close_admin_pages(&mut self, handle: Option<u64>) {
        if let Some(id) = handle {
            self.editor.admin_pages.remove(&id);
        } else {
            self.editor.admin_pages.clear();
        }
    }
}
