//! File operations shared by the desktop's file browser and editor.
use anyhow::{Context, Result, ensure};

use crate::connection::local_desktop::{Target, join};
use crate::connection::remote::{DirectoryListing, RemoteSession};
use crate::files::text_files::{Document, TextSnapshot};

mod bounded;
mod mutations;
mod streams;
pub use bounded::read as read_bounded_while;
pub use mutations::*;
pub use streams::*;

/// Stable failure categories for file clients, independent of display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FileErrorKind {
    NotFound,
    PermissionDenied,
    Conflict,
    Disconnected,
    Unknown,
}

#[derive(Debug)]
pub(crate) struct VersionConflict(pub &'static str);

impl std::fmt::Display for VersionConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for VersionConflict {}

impl FileErrorKind {
    pub fn classify(error: &anyhow::Error) -> Self {
        if crate::connection::transport_error::is_connection_error(error) {
            Self::Disconnected
        } else if error.is::<VersionConflict>() {
            Self::Conflict
        } else if crate::connection::remote::file_permission_denied(error) {
            Self::PermissionDenied
        } else if error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                || cause
                    .downcast_ref::<ssh2::Error>()
                    .is_some_and(|e| matches!(e.code(), ssh2::ErrorCode::SFTP(2 | 10)))
        }) {
            Self::NotFound
        } else {
            Self::Unknown
        }
    }
}

#[test]
fn file_errors_follow_causes_only() {
    use std::io::ErrorKind;
    for (code, kind) in [
        (2, FileErrorKind::NotFound),
        (10, FileErrorKind::NotFound),
        (3, FileErrorKind::PermissionDenied),
        (4, FileErrorKind::Unknown),
    ] {
        let error = ssh2::Error::new(ssh2::ErrorCode::SFTP(code), "not found").into();
        assert_eq!(FileErrorKind::classify(&error), kind);
    }
    for (cause, kind) in [
        (ErrorKind::NotFound, FileErrorKind::NotFound),
        (ErrorKind::PermissionDenied, FileErrorKind::PermissionDenied),
        (ErrorKind::ConnectionReset, FileErrorKind::Disconnected),
    ] {
        let error = anyhow::Error::from(std::io::Error::from(cause)).context("找不到文件");
        assert_eq!(FileErrorKind::classify(&error), kind);
    }
    assert_eq!(
        FileErrorKind::classify(&anyhow::anyhow!("helper not found: SFTP(2)")),
        FileErrorKind::Unknown
    );
    assert_eq!(
        FileErrorKind::classify(&VersionConflict("已更改").into()),
        FileErrorKind::Conflict
    );
}

pub trait DirectoryReader {
    /// Return the resolved directory and the entries the browser can display.
    fn list_entries(&self, directory: &str) -> Result<DirectoryListing>;
}

pub trait BoundedFileReader {
    /// Read a regular file up to the caller's byte limit.
    fn read_file_bytes(&self, path: &str, limit: usize) -> Result<Vec<u8>> {
        self.read_file_while(path, limit, &|| true)
    }

    fn read_file_while(
        &self,
        path: &str,
        limit: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Directory,
}

impl EntryKind {
    pub fn from_directory(directory: bool) -> Self {
        if directory {
            Self::Directory
        } else {
            Self::File
        }
    }
}

pub trait FileEntryCreator {
    /// Create a new entry without replacing an existing one.
    fn create_entry(&self, path: &str, kind: EntryKind) -> Result<()>;
    /// Return false for a name collision so the file browser can choose another name.
    fn try_create_named(&self, parent: &str, name: &str, kind: EntryKind) -> Result<bool>;
}

pub trait DocumentReader {
    fn read_document(&self, path: &str, check: &dyn Fn() -> Result<()>) -> Result<Document>;
}

pub trait DocumentWriter {
    /// Replace a document only if the version read by the caller is still current.
    fn save_document(
        &self,
        original: &Document,
        content: &str,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Document>;
}

pub trait DocumentDestinationWriter {
    /// Write a new document or replace the destination the user previously selected.
    fn write_document_destination(
        &self,
        path: &str,
        bytes: &[u8],
        replace: Option<TextSnapshot>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Document>;
}

impl DirectoryReader for Target {
    fn list_entries(&self, directory: &str) -> Result<DirectoryListing> {
        let (path, entries) = self.list(directory)?;
        Ok(DirectoryListing {
            path,
            entries,
            skipped_unsupported: 0,
        })
    }
}

impl DirectoryReader for RemoteSession {
    fn list_entries(&self, directory: &str) -> Result<DirectoryListing> {
        self.browse_dir(directory)
    }
}

impl BoundedFileReader for Target {
    fn read_file_while(
        &self,
        path: &str,
        limit: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>> {
        ensure!(active(), "File read canceled");
        let (file, snapshot) = self.open_binary(path)?;
        Ok(bounded::read(file, snapshot.size, limit, active)?)
    }
}

impl BoundedFileReader for RemoteSession {
    fn read_file_while(
        &self,
        path: &str,
        limit: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>> {
        ensure!(active(), "File read canceled");
        let (file, size) = self.open_bounded_file(path, limit)?;
        Ok(bounded::read(file, size, limit, active)?)
    }
}

impl FileEntryCreator for Target {
    fn create_entry(&self, path: &str, kind: EntryKind) -> Result<()> {
        let (parent, name) = path
            .rsplit_once('/')
            .context("Expected an absolute file path")?;
        ensure!(
            self.try_create_named(if parent.is_empty() { "/" } else { parent }, name, kind)?,
            "File already exists"
        );
        Ok(())
    }

    fn try_create_named(&self, parent: &str, name: &str, kind: EntryKind) -> Result<bool> {
        self.try_create(parent, name, kind == EntryKind::Directory)
    }
}

impl FileEntryCreator for RemoteSession {
    fn create_entry(&self, path: &str, kind: EntryKind) -> Result<()> {
        match kind {
            EntryKind::Directory => self.mkdir(path),
            EntryKind::File => self.create_file(path),
        }
    }

    fn try_create_named(&self, parent: &str, name: &str, kind: EntryKind) -> Result<bool> {
        ensure!(
            !name.is_empty() && !matches!(name, "." | "..") && !name.contains('/'),
            "Invalid file name"
        );
        self.try_create_entry(&join(parent, name), kind == EntryKind::Directory)
    }
}

impl DocumentReader for Target {
    fn read_document(&self, path: &str, check: &dyn Fn() -> Result<()>) -> Result<Document> {
        check()?;
        self.read(path)
    }
}

impl DocumentReader for RemoteSession {
    fn read_document(&self, path: &str, check: &dyn Fn() -> Result<()>) -> Result<Document> {
        self.read_text(path, check)
    }
}

impl DocumentWriter for Target {
    fn save_document(
        &self,
        original: &Document,
        content: &str,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Document> {
        let bytes = original.encode(content)?;
        check()?;
        self.write(&original.path, Some(&original.version), &bytes)
    }
}

impl DocumentWriter for RemoteSession {
    fn save_document(
        &self,
        original: &Document,
        content: &str,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Document> {
        self.save_text(original, content, check)
    }
}

impl DocumentDestinationWriter for Target {
    fn write_document_destination(
        &self,
        path: &str,
        bytes: &[u8],
        replace: Option<TextSnapshot>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Document> {
        let base = replace
            .map(|expected| -> Result<_> {
                let current = self.read(path)?.version;
                ensure!(
                    current.size == expected.size && current.modified == expected.modified,
                    "Destination changed since selection"
                );
                Ok(current)
            })
            .transpose()?;
        check()?;
        self.write(path, base.as_ref(), bytes)
    }
}

impl DocumentDestinationWriter for RemoteSession {
    fn write_document_destination(
        &self,
        path: &str,
        bytes: &[u8],
        replace: Option<TextSnapshot>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Document> {
        self.save_text_as(path, bytes, replace, check)
    }
}
