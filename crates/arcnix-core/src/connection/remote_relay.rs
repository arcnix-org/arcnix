//! Server-to-server copies relayed through Arcnix. A relay reads each file
//! over the source server's SFTP session and writes it to this server through
//! the same conflict-aware, resumable path as an upload. Nothing is written to
//! the local disk, and the two servers never connect to each other.
use std::io::{Seek, SeekFrom};

use super::*;
use crate::transfer::RelaySource;

/// Where an upload reads from.
pub(super) enum UploadSource<'a> {
    Local(&'a Path),
    /// A file read over another server's session.
    Remote {
        session: &'a RemoteSession,
        path: &'a str,
    },
}

impl<'a> UploadSource<'a> {
    /// The source path shown in conflict prompts.
    pub(super) fn display(&self) -> String {
        match self {
            Self::Local(path) => path.to_string_lossy().into_owned(),
            Self::Remote { path, .. } => (*path).to_owned(),
        }
    }

    /// The size and modification time of the source, which must be a regular
    /// file.
    pub(super) fn inspect(&self) -> Result<(u64, Option<u64>)> {
        match self {
            Self::Local(path) => {
                let metadata =
                    fs::symlink_metadata(path).context("Cannot inspect upload source")?;
                ensure!(
                    metadata.is_file() && !metadata.is_symlink(),
                    "Upload source must be a regular file, not a directory or symlink"
                );
                Ok((metadata.len(), local_modified(&metadata)))
            }
            Self::Remote { session, path } => {
                let metadata = session
                    .sftp()?
                    .lstat(Path::new(path))
                    .context("Cannot inspect relay source")?;
                ensure!(
                    metadata.is_file() && !metadata.file_type().is_symlink(),
                    "Relay source must be a regular file, not a directory or symlink"
                );
                Ok((
                    metadata.size.context("Remote file size unavailable")?,
                    metadata.mtime,
                ))
            }
        }
    }

    pub(super) fn open(&self) -> Result<SourceReader<'a>> {
        Ok(match self {
            Self::Local(path) => {
                SourceReader::Local(fs::File::open(path).context("Cannot open upload source")?)
            }
            // Reads report a lost source connection as a connection error, so
            // the destination partial is kept for the retry.
            Self::Remote { session, path } => SourceReader::Remote(resume::SessionIo {
                inner: session
                    .sftp()?
                    .open(Path::new(path))
                    .context("Cannot open relay source")?,
                session: &session.session,
            }),
        })
    }
}

pub(super) enum SourceReader<'a> {
    Local(fs::File),
    Remote(resume::SessionIo<'a, ssh2::File>),
}

impl Read for SourceReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Local(file) => file.read(buffer),
            Self::Remote(file) => file.read(buffer),
        }
    }
}

impl Seek for SourceReader<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Local(file) => file.seek(position),
            Self::Remote(file) => file.seek(position),
        }
    }
}

impl RemoteSession {
    /// Scans `source` on the `from` session and creates the destination
    /// folders under `destination` on this server, like an upload plan. The
    /// returned files can be copied on independent pairs of sessions.
    pub fn plan_relay(
        &self,
        from: &RemoteSession,
        source: &RelaySource,
        destination: &str,
        cancel: &AtomicBool,
    ) -> Result<TransferPlan> {
        let plan = self.prepare_relay(from, source, destination, cancel)?;
        // Once per transfer, before any worker opens a partial.
        self.sweep_stale_partials(TransferDirection::Upload, &plan, cancel);
        Ok(plan)
    }

    fn prepare_relay(
        &self,
        from: &RemoteSession,
        source: &RelaySource,
        destination: &str,
        cancel: &AtomicBool,
    ) -> Result<TransferPlan> {
        check_cancel(cancel)?;
        validate_path(&source.path)?;
        validate_path(destination)?;
        let metadata = from
            .sftp()?
            .lstat(Path::new(&source.path))
            .context("Cannot inspect relay source")?;
        ensure!(!metadata.file_type().is_symlink(), "不传输符号链接");
        ensure!(
            metadata.is_dir() || metadata.is_file(),
            "Relay source must be a regular file or directory"
        );
        let relayed = |path: String| {
            Some(RelaySource {
                server_id: source.server_id.clone(),
                path,
            })
        };
        if metadata.is_file() {
            let size = metadata.size.context("Remote file size unavailable")?;
            return Ok(TransferPlan {
                files: vec![PlannedFile {
                    relative_path: source
                        .path
                        .rsplit('/')
                        .next()
                        .unwrap_or(&source.path)
                        .to_owned(),
                    local_path: PathBuf::new(),
                    remote_path: destination.to_owned(),
                    size,
                    source_modified: metadata.mtime,
                    relay: relayed(source.path.clone()),
                }],
                total_bytes: size,
                is_directory: false,
                merged_directory: false,
            });
        }
        let mut scanned = TreePlan::default();
        from.scan_remote_tree(&source.path, "", 0, cancel, &mut scanned, false)?;
        let mut files = Vec::new();
        let mut directories = Vec::new();
        for item in &scanned.entries {
            check_cancel(cancel)?;
            let target = tree_remote(destination, &item.relative);
            validate_path(&target)?;
            if item.directory {
                directories.push(target);
            } else {
                files.push(PlannedFile {
                    relative_path: item.relative.clone(),
                    local_path: PathBuf::new(),
                    remote_path: target,
                    size: item.size,
                    source_modified: item.modified,
                    relay: relayed(tree_remote(&source.path, &item.relative)),
                });
            }
        }
        check_cancel(cancel)?;
        let merged_directory = self.ensure_remote_directory(destination)?;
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

    /// Copies one planned relay file from the `from` session after rechecking
    /// it against the scan. A large file resumes from the partial an
    /// interrupted attempt left on this server.
    pub fn relay_planned_file(
        &self,
        from: &RemoteSession,
        file: &PlannedFile,
        cancel: &AtomicBool,
        progress: impl FnMut(u64, u64, u64),
        on_conflict: impl FnMut(&TransferConflict) -> Result<ConflictAction>,
    ) -> Result<TransferSummary> {
        let source = file
            .relay
            .as_ref()
            .context("The planned file is not relayed")?;
        check_cancel(cancel)?;
        validate_path(&source.path)?;
        validate_path(&file.remote_path)?;
        let result = self.upload_file(
            UploadSource::Remote {
                session: from,
                path: &source.path,
            },
            &file.remote_path,
            cancel,
            progress,
            on_conflict,
            Some(file),
        );
        // Validation and conflict resolution can fail before the partial opens.
        if result.is_err() && !resume::keep_partial(&result) {
            let _ = self.discard_partial(TransferDirection::Upload, file);
        }
        result
    }
}
