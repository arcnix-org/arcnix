//! Persistent local working copies for documents opened over SFTP.
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use arcnix_core::config::store::ConfigStore;
use arcnix_core::connection::file_capabilities::read_bounded_while;
use arcnix_core::files::text_files::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::office_reader::{self, Document};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Record {
    pub server: String,
    pub path: String,
    baseline: Version,
    pending: Option<[u8; 32]>,
    previous: Option<[u8; 32]>,
    kept: Option<[u8; 32]>,
}

#[derive(Clone)]
pub(crate) struct Copy {
    pub record: Record,
    pub recovery_path: Option<PathBuf>,
    pub notice: String,
}

impl Copy {
    pub fn pending(&self) -> bool {
        self.record.pending.is_some()
    }
}

pub(crate) struct Cache {
    server: String,
    directory: PathBuf,
    path: String,
    _lock: File,
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn server_files(store: &ConfigStore, server: &str) -> Result<PathBuf> {
    ensure!(
        server.len() == 64 && server.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid server cache identifier."
    );
    Ok(store
        .local_data_root()?
        .join("servers")
        .join(server)
        .join("files"))
}

pub(crate) struct PendingScan {
    pub records: Vec<Record>,
    pub warning: Option<String>,
}

fn read_record(directory: &Path) -> Result<Option<Record>> {
    let file = match File::open(directory.join("sync.json")) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 65536, "Office cache record is too large.");
    Ok(Some(serde_json::from_slice(&bytes)?))
}

fn pending_record(entry: fs::DirEntry, server: &str) -> Result<Option<Record>> {
    if !entry.file_type()?.is_dir() {
        return Ok(None);
    }
    let Some(record) = read_record(&entry.path())? else {
        return Ok(None);
    };
    ensure!(
        record.server == server
            && record.path.starts_with('/')
            && office_reader::supports(&record.path)
            && entry.file_name().to_str() == Some(cache_key(&record.path).as_str()),
        "Cache record belongs to another file."
    );
    Ok(record.pending.is_some().then_some(record))
}

fn cache_key(path: &str) -> String {
    format!("{:x}", Sha256::digest(path.as_bytes()))
}

pub fn pending_records(store: &ConfigStore, server: &str) -> Result<PendingScan> {
    let root = server_files(store, server)?;
    let mut records = Vec::new();
    let mut skipped = 0;
    let mut first_error = None;
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PendingScan {
                records,
                warning: None,
            });
        }
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let result = entry.map_err(anyhow::Error::from).and_then(|entry| {
            let path = entry.path();
            pending_record(entry, server)
                .with_context(|| path.join("sync.json").display().to_string())
        });
        match result {
            Ok(Some(record)) => records.push(record),
            Ok(None) => {}
            Err(error) => {
                skipped += 1;
                // Bound the diagnostic even if many files are unreadable.
                first_error.get_or_insert(error);
            }
        }
    }
    records.sort_by(|a, b| a.path.cmp(&b.path));
    let warning = first_error.map(|error| {
        format!("Skipped {skipped} unreadable Office cache record(s). First error: {error:#}")
    });
    Ok(PendingScan { records, warning })
}

impl Cache {
    pub fn lock(store: &ConfigStore, server: &str, path: &str) -> Result<Self> {
        ensure!(
            office_reader::supports(path) && path.starts_with('/'),
            "Invalid remote Office path."
        );
        let directory = server_files(store, server)?.join(cache_key(path));
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&directory)?;
        // Win32 moves also need the extended-length path for deep portable configurations.
        let directory = directory.canonicalize()?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.join("lock"))?;
        file.try_lock()
            .context("This cached file is busy. Try again.")?;
        Ok(Self {
            server: server.to_owned(),
            directory,
            path: path.into(),
            _lock: file,
        })
    }

    fn record(&self) -> Result<Option<Record>> {
        let record = read_record(&self.directory)?;
        if let Some(record) = &record {
            ensure!(
                record.path == self.path && record.server == self.server,
                "Cache record belongs to another file."
            );
        }
        Ok(record)
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.directory)?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    fn track(&self, record: &Record) -> Result<()> {
        self.write(
            &self.directory.join("sync.json"),
            &serde_json::to_vec(record)?,
        )
    }

    fn file(&self, hash: &[u8; 32]) -> PathBuf {
        let hash = hash.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let ext = arcnix_core::files::file_associations::extension(&self.path)
            .expect("validated Office path");
        let name = arcnix_core::files::file_associations::filename(&self.path);
        if name.len() <= 120 && crate::safe_local_name(name) {
            self.directory.join(format!("{hash}-{name}"))
        } else {
            self.directory.join(format!("{hash}.{ext}"))
        }
    }

    fn working_bytes(&self, hash: &[u8; 32], active: &dyn Fn() -> bool) -> Result<Vec<u8>> {
        let file = File::open(self.file(hash))?;
        let size = file.metadata()?.len();
        let bytes = read_bounded_while(file, size, office_reader::limit(&self.path), active)?;
        ensure!(active(), "File read canceled");
        ensure!(
            digest(&bytes) == *hash,
            "Cached document changed or is incomplete."
        );
        Ok(bytes)
    }

    fn render(&self, bytes: &[u8], record: Record, notice: String) -> Result<Document> {
        let mut doc = if office_reader::is_pdf(&self.path) {
            office_reader::pdf_document(record.pending.unwrap_or(record.baseline.hash))
        } else {
            office_reader::render(&self.path, bytes).map_err(anyhow::Error::msg)?
        };
        doc.remote = Some(self.copy(record, notice));
        Ok(doc)
    }

    fn copy(&self, record: Record, notice: String) -> Copy {
        let recovery_path = record.pending.or(record.kept).map(|hash| self.file(&hash));
        Copy {
            record,
            recovery_path,
            notice,
        }
    }

    pub fn open(
        &self,
        replace: Option<&Record>,
        active: &dyn Fn() -> bool,
        read_server: impl FnOnce(&str) -> Result<(Vec<u8>, Version)>,
    ) -> Result<(Document, Vec<u8>)> {
        ensure!(active(), "File read canceled");
        let previous = self.record()?;
        if let Some(expected) = replace {
            ensure!(
                previous.as_ref() == Some(expected),
                "The cached document changed. Reopen it."
            );
        }
        if replace.is_none()
            && let Some(record) = &previous
            && let Some(hash) = &record.pending
        {
            let bytes = self.working_bytes(hash, active)?;
            ensure!(active(), "File read canceled");
            return self
                .render(
                    &bytes,
                    record.clone(),
                    "Local changes are waiting to sync.".into(),
                )
                .map(|doc| (doc, bytes));
        }
        ensure!(active(), "File read canceled");
        let (bytes, baseline) = read_server(&self.path)?;
        ensure!(active(), "File read canceled");
        let file = self.file(&baseline.hash);
        let record = Record {
            server: self.server.clone(),
            path: self.path.clone(),
            baseline,
            previous: previous.as_ref().and_then(|r| r.previous),
            kept: previous.as_ref().and_then(|r| r.pending.or(r.kept)),
            pending: None,
        };
        let doc = self.render(&bytes, record.clone(), String::new())?;
        // A canceled replacement must keep the pending upload. Once committed
        // to writing, finish the file and recovery record as a single operation.
        ensure!(active(), "File read canceled");
        // The PDF worker owns its source. Only persist PDF bytes for an actual save.
        if !office_reader::is_pdf(&self.path) {
            self.write(&file, &bytes)?;
        }
        self.track(&record)?;
        // Keep conflicting edits as recoverable local files.
        if let Some(old) = previous
            && old.baseline.hash != record.baseline.hash
            && old.pending != Some(old.baseline.hash)
            && record.previous != Some(old.baseline.hash)
            && record.kept != Some(old.baseline.hash)
        {
            let _ = fs::remove_file(self.file(&old.baseline.hash));
        }
        Ok((doc, bytes))
    }

    pub fn publish_copy(
        &self,
        payload: &office_reader::Payload,
        publish: impl FnOnce(&[u8]) -> Result<Version>,
    ) -> Result<Document> {
        ensure!(
            office_reader::is_pdf(&self.path),
            "Expected a PDF destination."
        );
        ensure!(
            self.record()?
                .is_none_or(|r| r.pending.is_none() && r.kept.is_none()),
            "Choose a new PDF file name."
        );
        let office_reader::Payload::Pdf(snapshot) = payload else {
            anyhow::bail!("Expected a PDF document.")
        };
        let bytes = snapshot.bytes();
        let baseline = publish(bytes)?;
        let record = Record {
            server: self.server.clone(),
            path: self.path.clone(),
            baseline,
            previous: None,
            pending: None,
            kept: None,
        };
        self.track(&record)?;
        self.render(bytes, record, "Saved PDF copy.".into())
    }

    pub fn save(
        &self,
        expected: &Record,
        model: Option<&office_reader::Payload>,
        upload: impl FnOnce(&[u8], &Version) -> Result<Version>,
    ) -> Result<Document> {
        let bytes = match model {
            Some(model) => model.encode(&self.path)?,
            // Recovery and save are independent of the tab that opened the file.
            None => std::borrow::Cow::Owned(
                self.working_bytes(&expected.pending.context("No pending upload.")?, &|| true)?,
            ),
        };
        let hash = digest(&bytes);
        let file = self.file(&hash);
        let mut record = self.record()?.context("Missing sync record.")?;
        if &record != expected {
            self.write(&file, &bytes)?;
            anyhow::bail!(
                "Another window changed this working copy. Your copy is at {}",
                file.display()
            );
        }
        // Validate the exported file before recording it as the recoverable working copy.
        let mut doc = if office_reader::is_pdf(&self.path) {
            office_reader::pdf_document(hash)
        } else {
            office_reader::render(&self.path, &bytes).map_err(anyhow::Error::msg)?
        };
        self.write(&file, &bytes)?;
        record.pending = Some(hash);
        self.track(&record)?;
        let notice = match upload(&bytes, &record.baseline) {
            Ok(version) => {
                if record.baseline.hash != hash {
                    record.previous = Some(record.baseline.hash);
                }
                record.baseline = version;
                record.pending = None;
                self.track(&record)?;
                if let Some(old) = expected.previous
                    && Some(old) != record.previous
                    && record.kept != Some(old)
                    && old != hash
                {
                    let _ = fs::remove_file(self.file(&old));
                }
                "Saved to server.".into()
            }
            Err(error) => format!("{error:#}"),
        };
        doc.remote = Some(self.copy(record, notice));
        Ok(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(server: &str, path: &str) -> Record {
        Record {
            server: server.to_owned(),
            path: path.to_owned(),
            baseline: Version {
                hash: [0; 32],
                size: 0,
                modified: None,
                mode: 0o600,
                uid: None,
                gid: None,
            },
            pending: Some([1; 32]),
            previous: None,
            kept: None,
        }
    }

    #[test]
    fn canceled_office_replacement_preserves_the_pending_upload() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = ConfigStore::at(root.path().join("config.json"));
        let mut record = pending(&"a".repeat(64), "/draft.docx");
        let cache = Cache::lock(&store, &record.server, &record.path)?;
        let bytes =
            syntra_export::docx::writer_to_docx(&Default::default()).map_err(anyhow::Error::msg)?;
        let hash = digest(&bytes);
        cache.write(&cache.file(&hash), &bytes)?;
        record.pending = Some(hash);
        cache.track(&record)?;

        let (tab, interest) = super::super::test_read(1);
        let result = cache.open(Some(&record), &|| interest.active(), |_| {
            drop(tab);
            Ok((vec![], record.baseline.clone()))
        });
        assert_eq!(result.err().unwrap().to_string(), "File read canceled");
        assert_eq!(cache.record()?.as_ref(), Some(&record));
        let restored = cache.open(None, &|| true, |_| panic!("must use the pending copy"))?;
        assert!(restored.0.remote.unwrap().pending());
        let uploaded = cache.save(&record, None, |payload, baseline| {
            assert_eq!(payload, bytes);
            Ok(Version {
                hash,
                size: payload.len() as u64,
                ..baseline.clone()
            })
        })?;
        assert!(!uploaded.remote.unwrap().pending());
        Ok(())
    }

    #[test]
    fn broken_office_record_does_not_hide_other_pending_uploads() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = ConfigStore::at(root.path().join("config.json"));
        let server = "a".repeat(64);
        assert!(pending_records(&store, &server)?.records.is_empty());

        let damaged = Cache::lock(&store, &server, "/broken.docx")?;
        let path = damaged.directory.join("sync.json");
        let first = pending(&server, "/alpha.docx");
        let last = pending(&server, "/zeta.docx");
        for record in [&last, &first] {
            Cache::lock(&store, &server, &record.path)?.track(record)?;
        }
        let mut saved = pending(&server, "/saved.docx");
        saved.pending = None;
        Cache::lock(&store, &server, &saved.path)?.track(&saved)?;

        for bytes in [
            b"{".to_vec(),
            serde_json::to_vec(&first)?,
            vec![b' '; 65537],
        ] {
            fs::write(&path, &bytes)?;
            let scan = pending_records(&store, &server)?;
            assert_eq!(scan.records, [first.clone(), last.clone()]);
            assert!(scan.warning.unwrap().contains(&cache_key("/broken.docx")));
            assert_eq!(fs::read(&path)?, bytes);
        }

        fs::remove_file(&path)?;
        let scan = pending_records(&store, &server)?;
        assert_eq!(scan.records, [first, last]);
        assert!(scan.warning.is_none());
        Ok(())
    }

    #[test]
    fn inaccessible_office_cache_root_is_a_scan_error() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = ConfigStore::at(root.path().join("config.json"));
        let server = "b".repeat(64);
        let files = server_files(&store, &server)?;
        fs::create_dir_all(files.parent().unwrap())?;
        fs::write(files, b"not a directory")?;
        assert!(pending_records(&store, &server).is_err());
        Ok(())
    }
}
