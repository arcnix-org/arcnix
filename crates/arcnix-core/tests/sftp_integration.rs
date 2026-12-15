//! Requires tools/sftp_fixture.py and ARCNIX_TEST_SSH_ADDR=127.0.0.1:<port>.
//! Run with cargo test -p arcnix-core --test sftp_integration -- --ignored.
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use arcnix_core::config::model::{AuthMethod, ServerProfile, new_id};
use arcnix_core::connection::file_capabilities::{
    DocumentDestinationWriter, DocumentReader, DocumentWriter, FileDeleter, FileRenamer,
    FileTransfers, FileTreeOperator, SeekableFileReader, TextPage, TextPageReader,
};
use arcnix_core::connection::remote::{
    EditorSession, FileAction, PendingConnection, RemoteSession, TransferCancelled,
};
use sha2::{Digest, Sha256};

fn profile() -> Result<ServerProfile> {
    let addr: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")
        .context("Start loopback fixture and set ARCNIX_TEST_SSH_ADDR")?
        .parse()?;
    anyhow::ensure!(
        addr.ip().is_loopback(),
        "Integration fixture must use a loopback address"
    );
    Ok(ServerProfile {
        id: "loopback-fixture".into(),
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "arcnix".into(),
        auth: AuthMethod::Password,
        ..Default::default()
    })
}
fn connect() -> Result<RemoteSession> {
    let pending = PendingConnection::open(&profile()?)?;
    let fingerprint = pending.fingerprint().to_owned();
    pending.authenticate("arcnix-test", &fingerprint)
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn text_editor_preserves_format_permissions_and_refuses_changed_remote_content() -> Result<()> {
    let session = connect()?;
    let temp = Temp::new()?;
    let source = temp.join("source");
    fs::write(&source, b"\xef\xbb\xbfsecret=fixture-only\r\nvalue=old\r\n")?;
    let path = format!("/editor-{}.txt", new_id());
    let cancel = AtomicBool::new(false);
    session.upload(&source, &path, &cancel, |_, _| {})?;
    let document = session.read_document(&path, &|| Ok(()))?;
    assert!(document.bom && document.crlf);
    let saved = session.save_document(&document, "secret=fixture-only\nvalue=new\n", &|| Ok(()))?;
    assert_eq!(saved.version.mode, document.version.mode);
    assert_eq!(saved.version.uid, document.version.uid);
    assert_eq!(saved.version.gid, document.version.gid);
    assert!(
        session
            .save_document(&document, "stale\n", &|| Ok(()))
            .is_err()
    );
    let download = temp.join("verified");
    session.download(&path, &download, &cancel, |_, _| {})?;
    assert_eq!(
        fs::read(download)?,
        b"\xef\xbb\xbfsecret=fixture-only\r\nvalue=new\r\n"
    );
    assert!(
        session
            .save_document(&saved, "canceled\n", &|| anyhow::bail!("Canceled"))
            .is_err()
    );
    assert_eq!(
        session.read_document(&path, &|| Ok(()))?.content,
        saved.content
    );
    let fixture: serde_json::Value =
        serde_json::from_slice(&fs::read(std::env::var("ARCNIX_TEST_FIXTURE")?)?)?;
    let root = fs::canonicalize(fixture["root"].as_str().context("Missing fixture root")?)?;
    let actual = root.join(path.trim_start_matches('/'));
    assert!(actual.starts_with(&root));
    let mut changed = fs::read(&actual)?;
    let last = changed.iter().rposition(|b| *b == b'w').unwrap();
    changed[last] = b'x';
    fs::write(&actual, &changed)?;
    let modified =
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(saved.version.modified.unwrap());
    fs::OpenOptions::new()
        .write(true)
        .open(&actual)?
        .set_times(fs::FileTimes::new().set_modified(modified))?;
    let current = session.read_document(&path, &|| Ok(()))?;
    assert_eq!(current.version.size, saved.version.size);
    assert_eq!(current.version.modified, saved.version.modified);
    assert_ne!(current.version.hash, saved.version.hash);
    assert!(
        session
            .save_document(&saved, "do not overwrite\n", &|| Ok(()))
            .is_err()
    );
    assert_eq!(fs::read(actual)?, changed);
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn text_editor_rejects_binary_and_connection_overrides_keep_ssh_operational() -> Result<()> {
    let mut profile = profile()?;
    profile.connection = Some(arcnix_core::config::preferences::ConnectionSettings {
        timeout_seconds: 5,
        keepalive_seconds: 5,
    });
    let pending = PendingConnection::open(&profile)?;
    let fingerprint = pending.fingerprint().to_owned();
    let session = pending.authenticate("arcnix-test", &fingerprint)?;
    session.keepalive()?;
    let temp = Temp::new()?;
    let source = temp.join("binary");
    fs::write(&source, [0, 1, 2])?;
    let path = format!("/binary-{}", new_id());
    session.upload(&source, &path, &AtomicBool::new(false), |_, _| {})?;
    assert!(session.read_text(&path, || Ok(())).is_err());
    assert!(
        session
            .read_text("/folder/../welcome.txt", || Ok(()))
            .is_err()
    );
    profile.connection.as_mut().unwrap().timeout_seconds = 0;
    assert!(PendingConnection::open(&profile).is_err());
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn permissions_update_selected_entries_without_recursing_or_changing_content() -> Result<()> {
    use arcnix_core::files::permissions::Target;
    let session = connect()?;
    let directory = format!("/permissions-{}", new_id());
    session.mkdir(&directory)?;
    let temp = Temp::new()?;
    let source = temp.join("source");
    fs::write(&source, b"permission test data")?;
    let file = format!("{directory}/child.txt");
    let cancel = AtomicBool::new(false);
    session.upload(&source, &file, &cancel, |_, _| {})?;
    let original = session.file_metadata(&file)?;
    let root = session.file_metadata(&directory)?;
    assert_eq!(
        session.set_permissions(
            &[Target {
                path: directory.clone(),
                mode: root.mode.unwrap(),
                directory: true
            }],
            0o750,
            || Ok(())
        )?,
        1
    );
    assert_eq!(session.file_metadata(&directory)?.mode, Some(0o750));
    assert_eq!(session.file_metadata(&file)?.mode, original.mode);
    let target = Target {
        path: file.clone(),
        mode: original.mode.unwrap(),
        directory: false,
    };
    assert!(
        session
            .set_permissions(std::slice::from_ref(&target), 0o10000, || Ok(()))
            .is_err()
    );
    assert!(
        session
            .set_permissions(std::slice::from_ref(&target), 0o644, || anyhow::bail!(
                "Canceled"
            ))
            .is_err()
    );
    session.set_permissions(std::slice::from_ref(&target), 0o4755, || Ok(()))?;
    let changed = session.file_metadata(&file)?;
    assert_eq!(changed.mode, Some(0o4755));
    assert_eq!(changed.size, original.size);
    assert_eq!(changed.modified, original.modified);
    assert!(
        session
            .set_permissions(&[target], 0o600, || Ok(()))
            .is_err()
    );
    let download = temp.join("verified");
    session.download(&file, &download, &cancel, |_, _| {})?;
    assert_eq!(fs::read(download)?, b"permission test data");
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn permissions_report_denial_and_reject_traversal_before_writing() -> Result<()> {
    use arcnix_core::files::permissions::Target;
    let session = connect()?;
    let directory = format!("/fixture-mode-denied-{}", new_id());
    session.mkdir(&directory)?;
    let mode = session.file_metadata(&directory)?.mode.unwrap();
    let target = Target {
        path: directory.clone(),
        mode,
        directory: true,
    };
    let error = session
        .set_permissions(&[target], 0o700, || Ok(()))
        .unwrap_err();
    assert!(format!("{error:#}").contains("applied to 0 entries"));
    assert_eq!(session.file_metadata(&directory)?.mode, Some(mode));
    for path in [
        "/",
        "/folder/../welcome.txt",
        ".",
        "relative",
        "/folder\\child",
    ] {
        assert!(
            session
                .set_permissions(
                    &[Target {
                        path: path.into(),
                        mode,
                        directory: true
                    }],
                    0o700,
                    || Ok(())
                )
                .is_err()
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn deletion_emits_scan_and_partial_progress_and_honors_cancel() -> Result<()> {
    use arcnix_core::files::deletion::{Phase, Target};
    let session = connect()?;
    let directory = format!("/delete-progress-{}", new_id());
    session.mkdir(&directory)?;
    session.mkdir(&format!("{directory}/nested"))?;
    let temp = Temp::new()?;
    let source = temp.join("source");
    fs::write(&source, b"data")?;
    for index in 0..8 {
        session.upload(
            &source,
            &format!("{directory}/nested/{index}"),
            &AtomicBool::new(false),
            |_, _| {},
        )?;
    }
    let target = Target::from(
        &session
            .list_dir("/")?
            .1
            .into_iter()
            .find(|e| e.path == directory)
            .unwrap(),
    );
    let cancel = AtomicBool::new(false);
    let mut last = 0;
    let result = session.delete_entries(
        &[target],
        &|| {
            anyhow::ensure!(!cancel.load(Ordering::Relaxed), "Canceled");
            Ok(())
        },
        &mut |progress| {
            assert!(progress.scanned >= last);
            last = progress.scanned;
            if progress.phase == Phase::Deleting && progress.removed == 2 {
                cancel.store(true, Ordering::Relaxed);
            }
        },
    );
    assert!(format!("{:#}", result.unwrap_err()).contains("after removing 2 entries"));
    assert_eq!(session.list_dir(&format!("{directory}/nested"))?.1.len(), 6);
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn deletion_skips_dot_entries_and_preserves_sibling_directory() -> Result<()> {
    use arcnix_core::files::deletion::Target;
    let session = connect()?;
    let directory = format!("/delete-dots-{}", new_id());
    let sibling = format!("{directory}-keep");
    session.mkdir(&directory)?;
    session.mkdir(&format!("{directory}/nested"))?;
    session.mkdir(&format!("{directory}/nested/empty"))?;
    session.mkdir(&sibling)?;
    let temp = Temp::new()?;
    let source = temp.join("source");
    fs::write(&source, b"keep sibling content")?;
    let cancel = AtomicBool::new(false);
    session.upload(
        &source,
        &format!("{directory}/nested/中文.txt"),
        &cancel,
        |_, _| {},
    )?;
    session.upload(&source, &format!("{sibling}/keep.txt"), &cancel, |_, _| {})?;
    let target = Target::from(
        &session
            .list_dir("/")?
            .1
            .into_iter()
            .find(|e| e.path == directory)
            .unwrap(),
    );
    assert_eq!(session.delete(&[target], || Ok(()))?, 4);
    assert!(session.list_dir(&directory).is_err());
    assert_eq!(session.list_dir(&sibling)?.1.len(), 1);
    let download = temp.join("verified");
    session.download(
        &format!("{sibling}/keep.txt"),
        &download,
        &cancel,
        |_, _| {},
    )?;
    assert_eq!(fs::read(download)?, b"keep sibling content");
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn deletion_recurses_deduplicates_and_rejects_stale_selection() -> Result<()> {
    use arcnix_core::files::deletion::Target;
    let session = connect()?;
    let directory = format!("/delete-{}", new_id());
    session.mkdir(&directory)?;
    session.mkdir(&format!("{directory}/nested"))?;
    let temp = Temp::new()?;
    let source = temp.join("source");
    fs::write(&source, b"delete test")?;
    session.upload(
        &source,
        &format!("{directory}/nested/中文.txt"),
        &AtomicBool::new(false),
        |_, _| {},
    )?;
    let selected = session
        .list_dir("/")?
        .1
        .into_iter()
        .find(|e| e.path == directory)
        .unwrap();
    let child = session.list_dir(&directory)?.1.remove(0);
    assert_eq!(
        session.delete(&[Target::from(&selected), Target::from(&child)], || Ok(()))?,
        3
    );
    assert!(session.list_dir(&directory).is_err());
    let file = format!("/delete-stale-{}", new_id());
    session.upload(&source, &file, &AtomicBool::new(false), |_, _| {})?;
    let mut target = Target::from(
        &session
            .list_dir("/")?
            .1
            .into_iter()
            .find(|e| e.path == file)
            .unwrap(),
    );
    target.size += 1;
    assert!(session.delete(&[target], || Ok(())).is_err());
    assert!(session.list_dir("/")?.1.iter().any(|e| e.path == file));
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn deletion_rejects_unsafe_paths_and_reports_permission_failure() -> Result<()> {
    use arcnix_core::files::deletion::Target;
    let session = connect()?;
    for path in [
        "/",
        ".",
        "relative",
        "/folder/../welcome.txt",
        "/folder\\welcome.txt",
        "/folder/",
    ] {
        let target = Target {
            path: path.into(),
            directory: true,
            symlink: false,
            size: 0,
            modified: None,
        };
        assert!(session.delete(&[target], || Ok(())).is_err());
    }
    let directory = format!("/fixture-delete-denied-{}", new_id());
    session.mkdir(&directory)?;
    let target = Target::from(
        &session
            .list_dir("/")?
            .1
            .into_iter()
            .find(|e| e.path == directory)
            .unwrap(),
    );
    assert!(
        session
            .delete(std::slice::from_ref(&target), || anyhow::bail!(
                "Connection changed"
            ))
            .is_err()
    );
    assert!(session.list_dir(&directory).is_ok());
    let error = session.delete(&[target], || Ok(())).unwrap_err();
    assert!(format!("{error:#}").contains("after removing 0 entries"));
    assert!(session.list_dir(&directory).is_ok());
    Ok(())
}
struct Temp(PathBuf);
impl Temp {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("arcnix-integration-{}", new_id()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn non_utf8_names_allow_partial_browsing_but_require_complete_tree_listings() -> Result<()> {
    let session = connect()?;
    let path = format!("/__fixture_non_utf8_names__-{}", new_id());
    session.mkdir(&path)?;
    // A lossy decoder would give both fixture entries this same real file's name.
    let valid = format!("{path}/bad-�");
    session.create_file(&valid)?;
    use arcnix_core::connection::file_capabilities::DirectoryReader;
    let listing = session.list_entries(&path)?;
    assert!(session.list_dir(&path).is_err());
    assert_eq!(listing.path, path);
    assert_eq!(listing.skipped_unsupported, 3);
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(listing.entries[0].path, valid);
    let temp = Temp::new()?;
    let download = temp.join("download");
    let error = session
        .prepare_download(&path, &download, &AtomicBool::new(false))
        .unwrap_err();
    assert!(error.to_string().contains("非 UTF-8 文件名"));
    assert!(!download.exists());
    let error = session
        .browse_dir("/__fixture_non_utf8_canonical__")
        .unwrap_err();
    assert!(error.to_string().contains("实际路径不是 UTF-8"));
    assert_eq!(session.browse_dir("/")?.skipped_unsupported, 0);
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn roundtrip_unicode_listing_rename_and_no_overwrite() -> Result<()> {
    let session = connect()?;
    let (path, entries) = session.list_dir(".")?;
    assert_eq!(path, "/");
    assert!(entries.iter().any(|e| e.name == "中文 空格.txt"));
    assert!(entries.iter().any(|e| e.name == "folder" && e.is_dir));
    let remote_dir = format!("/test-{}", new_id());
    session.mkdir(&remote_dir)?;
    assert!(session.mkdir(&remote_dir).is_err());
    let temp = Temp::new()?;
    let source = temp.join("本地 空格.bin");
    let content: Vec<u8> = (0..300_000).map(|n| (n % 251) as u8).collect();
    fs::write(&source, &content)?;
    let remote = format!("{remote_dir}/上传 文件.bin");
    let cancel = AtomicBool::new(false);
    let mut final_progress = (0, 0);
    session.upload(&source, &remote, &cancel, |done, total| {
        final_progress = (done, total)
    })?;
    assert_eq!(final_progress, (content.len() as u64, content.len() as u64));
    assert!(
        session
            .upload(&source, &remote, &cancel, |_, _| {})
            .is_err()
    );
    let download = temp.join("下载.bin");
    session.download(&remote, &download, &cancel, |_, _| {})?;
    assert_eq!(
        Sha256::digest(fs::read(&download)?),
        Sha256::digest(&content)
    );
    fs::write(&download, b"must survive")?;
    assert!(
        session
            .download(&remote, &download, &cancel, |_, _| {})
            .is_err()
    );
    assert_eq!(fs::read(&download)?, b"must survive");
    assert!(session.rename_entry(&remote, &remote).is_err());
    let renamed = format!("{remote_dir}/renamed.bin");
    session.rename_entry(&remote, &renamed)?;
    let (_, entries) = session.list_dir(&remote_dir)?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "renamed.bin");
    assert!(
        session
            .download(&remote_dir, &temp.join("directory"), &cancel, |_, _| {})
            .is_err()
    );
    let empty = temp.join("empty");
    fs::write(&empty, [])?;
    let empty_remote = format!("{remote_dir}/empty");
    let mut empty_progress = None;
    session.upload(&empty, &empty_remote, &cancel, |done, total| {
        empty_progress = Some((done, total))
    })?;
    assert_eq!(empty_progress, Some((0, 0)));
    let empty_download = temp.join("empty-download");
    session.download(&empty_remote, &empty_download, &cancel, |_, _| {})?;
    assert_eq!(fs::metadata(empty_download)?.len(), 0);
    let moved_dir = format!("{remote_dir}/moved");
    session.mkdir(&moved_dir)?;
    session.apply_file_action(FileAction::Move(moved_dir.clone()), &[renamed], &|| Ok(()))?;
    let (_, entries) = session.list_dir(&moved_dir)?;
    assert_eq!(entries[0].name, "renamed.bin");
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn image_and_versioned_reads_stop_on_session_change() -> Result<()> {
    use std::cell::Cell;
    let session = connect()?;
    let path = format!("/cancel-{}.png", new_id());
    let limit = 512 * 1024;
    session.write_document_destination(&path, &vec![b'a'; limit], None, &|| Ok(()))?;
    let calls = Cell::new(0);
    let active = || {
        calls.set(calls.get() + 1);
        calls.get() <= 2
    };
    let err = arcnix_core::desktop::desktop_customization::read_wallpaper(&session, &path, &active)
        .unwrap_err();
    assert_eq!(err.to_string(), "File read canceled");
    calls.set(0);
    let err = session
        .read_versioned_file(&path, limit, &active)
        .unwrap_err();
    assert_eq!(err.to_string(), "File read canceled");
    assert_eq!(
        session.read_versioned_file(&path, limit, &|| true)?.0.len(),
        limit
    );
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn file_capabilities_seek_page_and_cancel_without_replacing_the_destination() -> Result<()> {
    use arcnix_core::files::text_files::{PAGE_BYTES, TextSnapshot};

    let session = connect()?;
    let path = format!("/pages-{}.txt", new_id());
    let mut bytes = vec![b'a'; PAGE_BYTES as usize - 1];
    bytes.extend_from_slice("\r\n下一行\r\n".as_bytes());
    let document = session.write_document_destination(&path, &bytes, None, &|| Ok(()))?;
    let snapshot = TextSnapshot {
        size: document.version.size,
        modified: document.version.modified,
    };
    let page = TextPage {
        path: &path,
        snapshot,
        reviewed_handle: None,
    };
    let (mut file, size) = session.open_seekable_file(&path)?;
    assert_eq!(size, bytes.len() as u64);
    file.seek(SeekFrom::Start(PAGE_BYTES + 1))?;
    let mut suffix = String::new();
    file.read_to_string(&mut suffix)?;
    assert_eq!(suffix, "下一行\r\n");
    drop(file);

    let mut editor = EditorSession::default();
    let mut pages = editor.bind(&session);
    let (initial, stamp) = pages.sample_page_tail(page, None)?;
    assert_eq!(initial, snapshot);
    assert_eq!(
        pages.sample_page_tail(page, Some(stamp))?,
        (snapshot, stamp)
    );
    let first = pages.read_page(page, 0, Some(1), &|| Ok(()))?;
    // Check ownership directly. Some SFTP servers lock open files against rename.
    assert_eq!(pages.open_reader_count(), 1);
    pages.close_reviewed_page(Some(2));
    pages.close_page_cursor(Some(2));
    assert_eq!(pages.open_reader_count(), 1);
    let second = pages.read_page(page, first.next, Some(1), &|| Ok(()))?;
    assert_eq!(second.text, "\n下一行\n");
    assert_eq!(second.next, snapshot.size);
    assert_eq!(pages.open_reader_count(), 0);
    for close_workbench in [false, true] {
        let mut pages = editor.bind(&session);
        pages.read_page(page, 0, Some(1), &|| Ok(()))?;
        assert_eq!(pages.open_reader_count(), 1);
        if close_workbench {
            pages.close_editor();
        } else {
            pages.close_page_cursor(Some(1));
        }
        assert_eq!(pages.open_reader_count(), 0);
        session.keepalive()?;
        let reopened = pages.read_page(page, first.next, Some(1), &|| Ok(()))?;
        assert_eq!(reopened.text, second.text);
    }
    let mut pages = editor.bind(&session);
    pages.read_page(page, 0, Some(1), &|| Ok(()))?;
    assert_eq!(pages.open_reader_count(), 1);
    let reconnected = connect()?;
    let mut pages = editor.bind(&reconnected);
    assert_eq!(pages.open_reader_count(), 0);
    let fresh = pages.read_page(page, first.next, Some(1), &|| Ok(()))?;
    assert_eq!(fresh.text, second.text);

    assert!(
        editor
            .bind(&session)
            .read_page(page, 0, Some(1), &|| anyhow::bail!("Canceled"))
            .is_err()
    );
    assert!(
        session
            .write_document_destination(&path, b"canceled", Some(snapshot), &|| anyhow::bail!(
                "Canceled"
            ))
            .is_err()
    );
    assert_eq!(
        session.read_document(&path, &|| Ok(()))?.version.hash,
        document.version.hash
    );
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn host_key_mismatch_and_bad_password_are_rejected() -> Result<()> {
    let pending = PendingConnection::open(&profile()?)?;
    assert!(pending.fingerprint().starts_with("SHA256:"));
    let result = pending.authenticate("arcnix-test", "SHA256:wrong");
    assert!(
        result
            .err()
            .context("Mismatch must fail")?
            .to_string()
            .contains("authentication was not attempted")
    );
    let pending = PendingConnection::open(&profile()?)?;
    let fingerprint = pending.fingerprint().to_owned();
    assert!(
        pending
            .authenticate("incorrect-password", &fingerprint)
            .is_err()
    );
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn cancelled_transfers_remove_partials_and_never_publish() -> Result<()> {
    let session = connect()?;
    let temp = Temp::new()?;
    let source = temp.join("source");
    fs::write(&source, vec![91u8; 512 * 1024])?;
    let remote_dir = format!("/cancel-{}", new_id());
    session.mkdir(&remote_dir)?;
    let remote = format!("{remote_dir}/target");
    let cancel = AtomicBool::new(false);
    let result = session.upload(&source, &remote, &cancel, |done, _| {
        if done > 0 {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert!(result.unwrap_err().is::<TransferCancelled>());
    assert!(session.list_dir(&remote_dir)?.1.is_empty());
    cancel.store(false, Ordering::Relaxed);
    session.upload(&source, &remote, &cancel, |_, _| {})?;
    let destination = temp.join("target");
    let result = session.download(&remote, &destination, &cancel, |done, _| {
        if done > 0 {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert!(result.unwrap_err().is::<TransferCancelled>());
    assert!(!destination.exists());
    assert_eq!(fs::read_dir(&temp.0)?.count(), 1);
    assert!(
        session
            .upload(
                Path::new(&temp.0),
                &format!("{remote_dir}/dir"),
                &AtomicBool::new(false),
                |_, _| {}
            )
            .is_err()
    );
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn command_separates_output_and_exit_code() -> Result<()> {
    let session = connect()?;
    let result = session.exec("fixture-output")?;
    assert_eq!(result.stdout, "fixture stdout\n");
    assert_eq!(result.stderr, "fixture stderr\n");
    assert_eq!(result.exit_code, 7);
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture and ARCNIX_TEST_SSH_KEY"]
fn private_key_authentication() -> Result<()> {
    let mut profile = profile()?;
    profile.auth = AuthMethod::PrivateKey;
    profile.private_key = Some(
        std::env::var_os("ARCNIX_TEST_SSH_KEY")
            .context("Set ARCNIX_TEST_SSH_KEY to fixture client_key")?
            .into(),
    );
    let pending = PendingConnection::open(&profile)?;
    let fingerprint = pending.fingerprint().to_owned();
    let session = pending.authenticate("", &fingerprint)?;
    assert!(
        session
            .list_dir("/")?
            .1
            .iter()
            .any(|entry| entry.name == "welcome.txt")
    );
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn recursive_directory_roundtrip_and_no_merge() -> Result<()> {
    let session = connect()?;
    let temp = Temp::new()?;
    let source = temp.join("source");
    fs::create_dir_all(source.join("中文 空格/空目录"))?;
    let content: Vec<u8> = (0..180_000).map(|n| (n % 251) as u8).collect();
    fs::write(source.join("中文 空格/数据.bin"), &content)?;
    fs::write(source.join("empty"), [])?;
    let remote = format!("/recursive-{}", new_id());
    let cancel = AtomicBool::new(false);
    let mut previous = 0;
    session.upload_path(&source, &remote, &cancel, |done, total| {
        assert_eq!(total, content.len() as u64);
        assert!(done >= previous && done <= total);
        previous = done;
    })?;
    assert_eq!(previous, content.len() as u64);
    assert!(
        session
            .upload_path(&source, &remote, &cancel, |_, _| {})
            .is_err()
    );
    let destination = temp.join("destination");
    session.download_path(&remote, &destination, &cancel, |_, _| {})?;
    assert!(destination.join("中文 空格/空目录").is_dir());
    assert_eq!(
        Sha256::digest(fs::read(destination.join("中文 空格/数据.bin"))?),
        Sha256::digest(content)
    );
    assert_eq!(fs::metadata(destination.join("empty"))?.len(), 0);
    assert!(
        session
            .download_path(&remote, &destination, &cancel, |_, _| {})
            .is_err()
    );
    let empty_source = temp.join("empty-directory");
    fs::create_dir(&empty_source)?;
    let empty_remote = format!("/empty-directory-{}", new_id());
    session.upload_path(&empty_source, &empty_remote, &cancel, |done, total| {
        assert_eq!((done, total), (0, 0))
    })?;
    let empty_download = temp.join("empty-download");
    session.download_path(&empty_remote, &empty_download, &cancel, |_, _| {})?;
    assert!(empty_download.is_dir());
    assert_eq!(fs::read_dir(empty_download)?.count(), 0);
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn recursive_cancel_preserves_completed_files_without_partial_files() -> Result<()> {
    let session = connect()?;
    let temp = Temp::new()?;
    let source = temp.join("source");
    fs::create_dir(&source)?;
    fs::write(source.join("a-completed"), b"complete")?;
    fs::write(source.join("b-cancelled"), vec![13u8; 300_000])?;
    let remote = format!("/recursive-cancel-{}", new_id());
    let cancel = AtomicBool::new(false);
    let result = session.upload_path(&source, &remote, &cancel, |done, _| {
        if done > 8 {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    let error = result.unwrap_err();
    assert!(error.is::<TransferCancelled>());
    assert!(error.to_string().contains("已完成文件保留"));
    let entries = session.list_dir(&remote)?.1;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "a-completed");
    cancel.store(false, Ordering::Relaxed);
    let full_remote = format!("/recursive-full-{}", new_id());
    session.upload_path(&source, &full_remote, &cancel, |_, _| {})?;
    let destination = temp.join("destination");
    let result = session.download_path(&full_remote, &destination, &cancel, |done, _| {
        if done > 8 {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert!(result.unwrap_err().is::<TransferCancelled>());
    let entries = fs::read_dir(destination)?.collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].file_name(), "a-completed");
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn conflict_choices_overwrite_skip_and_cancel_both_directions() -> Result<()> {
    use arcnix_core::files::transfer::ConflictAction;
    let remote = connect()?;
    let root = Temp::new()?;
    let source = root.join("source.txt");
    let target = root.join("target.txt");
    let remote_path = format!("/conflict-{}.txt", new_id());
    let cancel = AtomicBool::new(false);
    fs::write(&source, b"original")?;
    remote.upload(&source, &remote_path, &cancel, |_, _| {})?;
    fs::write(&source, b"replacement data")?;
    let skipped = remote.upload_with_conflicts(
        &source,
        &remote_path,
        &cancel,
        |_, _| {},
        |conflict| {
            assert_eq!(conflict.source_size, 16);
            assert_eq!(conflict.destination_size, 8);
            Ok(ConflictAction::Skip)
        },
    )?;
    assert_eq!(skipped.skipped_files, 1);
    let error = remote
        .upload_with_conflicts(
            &source,
            &remote_path,
            &cancel,
            |_, _| {},
            |_| Ok(ConflictAction::Cancel),
        )
        .unwrap_err();
    assert!(error.is::<TransferCancelled>());
    remote.download(&remote_path, &target, &cancel, |_, _| {})?;
    assert_eq!(fs::read(&target)?, b"original");
    let done = remote.upload_with_conflicts(
        &source,
        &remote_path,
        &cancel,
        |_, _| {},
        |_| Ok(ConflictAction::Overwrite),
    )?;
    assert_eq!(done.transferred_files, 1);
    assert_eq!(
        remote
            .download_with_conflicts(
                &remote_path,
                &target,
                &cancel,
                |_, _| {},
                |_| Ok(ConflictAction::Skip)
            )?
            .skipped_files,
        1
    );
    assert_eq!(fs::read(&target)?, b"original");
    remote.download_with_conflicts(
        &remote_path,
        &target,
        &cancel,
        |_, _| {},
        |_| Ok(ConflictAction::Overwrite),
    )?;
    assert_eq!(fs::read(&target)?, b"replacement data");
    fs::write(&target, b"preserve me")?;
    assert!(
        remote
            .download_with_conflicts(
                &remote_path,
                &target,
                &cancel,
                |_, _| {},
                |_| Ok(ConflictAction::Cancel)
            )
            .is_err()
    );
    assert_eq!(fs::read(&target)?, b"preserve me");
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn cancelled_overwrite_preserves_original_and_late_collision_prompts() -> Result<()> {
    use arcnix_core::files::transfer::ConflictAction;
    let remote = connect()?;
    let root = Temp::new()?;
    let source = root.join("source");
    let target = root.join("target");
    let remote_path = format!("/cancel-overwrite-{}", new_id());
    let cancel = AtomicBool::new(false);
    fs::write(&source, b"keep-original")?;
    remote.upload(&source, &remote_path, &cancel, |_, _| {})?;
    fs::write(&source, vec![42; 256 * 1024])?;
    assert!(
        remote
            .upload_with_conflicts(
                &source,
                &remote_path,
                &cancel,
                |done, _| {
                    if done > 0 {
                        cancel.store(true, Ordering::Relaxed)
                    }
                },
                |_| Ok(ConflictAction::Overwrite)
            )
            .is_err()
    );
    cancel.store(false, Ordering::Relaxed);
    remote.download(&remote_path, &target, &cancel, |_, _| {})?;
    assert_eq!(fs::read(&target)?, b"keep-original");
    fs::remove_file(&target)?;
    let mut prompted = false;
    let result = remote.download_with_conflicts(
        &remote_path,
        &target,
        &cancel,
        |_, _| {
            if !target.exists() {
                fs::write(&target, b"racing-writer").unwrap();
            }
        },
        |_| {
            prompted = true;
            Ok(ConflictAction::Skip)
        },
    )?;
    assert!(prompted);
    assert_eq!(result.skipped_files, 1);
    assert_eq!(fs::read(&target)?, b"racing-writer");
    assert!(
        !fs::read_dir(&root.0)?.any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".part"))
    );
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn recursive_merges_prompt_per_file_and_reject_type_conflicts() -> Result<()> {
    use arcnix_core::files::transfer::ConflictAction;
    let remote = connect()?;
    let root = Temp::new()?;
    let source = root.join("tree");
    let target = root.join("download");
    fs::create_dir(&source)?;
    fs::create_dir(source.join("nested"))?;
    fs::write(source.join("keep"), b"old")?;
    fs::write(source.join("nested/change"), b"old")?;
    let remote_path = format!("/merge-{}", new_id());
    let cancel = AtomicBool::new(false);
    remote.upload_path(&source, &remote_path, &cancel, |_, _| {})?;
    fs::write(source.join("keep"), b"new")?;
    fs::write(source.join("nested/change"), b"changed")?;
    fs::write(source.join("added"), b"added")?;
    let summary = remote.upload_path_with_conflicts(
        &source,
        &remote_path,
        &cancel,
        |_, _| {},
        |c| {
            Ok(if c.source_path.ends_with("keep") {
                ConflictAction::Skip
            } else {
                ConflictAction::Overwrite
            })
        },
    )?;
    assert_eq!(summary.skipped_files, 1);
    assert_eq!(summary.transferred_files, 2);
    remote.download_path(&remote_path, &target, &cancel, |_, _| {})?;
    assert_eq!(fs::read(target.join("keep"))?, b"old");
    assert_eq!(fs::read(target.join("nested/change"))?, b"changed");
    fs::write(target.join("keep"), b"local")?;
    let summary = remote.download_path_with_conflicts(
        &remote_path,
        &target,
        &cancel,
        |_, _| {},
        |_| Ok(ConflictAction::Overwrite),
    )?;
    assert_eq!(summary.transferred_files, 3);
    assert_eq!(fs::read(target.join("keep"))?, b"old");
    fs::remove_file(target.join("keep"))?;
    fs::create_dir(target.join("keep"))?;
    assert!(
        remote
            .download_path_with_conflicts(
                &remote_path,
                &target,
                &cancel,
                |_, _| {},
                |_| Ok(ConflictAction::Overwrite)
            )
            .is_err()
    );
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn overwrite_fallback_quotes_paths_and_failure_preserves_destination() -> Result<()> {
    use arcnix_core::files::transfer::ConflictAction;
    let remote = connect()?;
    let root = Temp::new()?;
    let cancel = AtomicBool::new(false);
    let source = root.join("source");
    let target = root.join("result");
    let strange = format!("/quote' $(literal); space-{}.txt", new_id());
    fs::write(&source, b"old")?;
    remote.upload(&source, &strange, &cancel, |_, _| {})?;
    fs::write(&source, b"new contents")?;
    remote.upload_with_conflicts(
        &source,
        &strange,
        &cancel,
        |_, _| {},
        |_| Ok(ConflictAction::Overwrite),
    )?;
    remote.download(&strange, &target, &cancel, |_, _| {})?;
    assert_eq!(fs::read(&target)?, b"new contents");
    let denied = format!("/fixture-replace-denied-{}", new_id());
    fs::write(&source, b"retain original")?;
    remote.upload(&source, &denied, &cancel, |_, _| {})?;
    fs::write(&source, b"replacement")?;
    assert!(
        remote
            .upload_with_conflicts(
                &source,
                &denied,
                &cancel,
                |_, _| {},
                |_| Ok(ConflictAction::Overwrite)
            )
            .is_err()
    );
    let verify = root.join("verify");
    remote.download(&denied, &verify, &cancel, |_, _| {})?;
    assert_eq!(fs::read(&verify)?, b"retain original");
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture with permission metadata"]
fn overwrite_retains_remote_permissions_and_chmod_failure_preserves_original() -> Result<()> {
    use arcnix_core::files::transfer::ConflictAction;
    let remote = connect()?;
    let root = Temp::new()?;
    let cancel = AtomicBool::new(false);
    let source = root.join("source");
    let verify = root.join("verify");
    let profile = profile()?;
    let mut connection = ssh2::Session::new()?;
    connection.set_tcp_stream(std::net::TcpStream::connect((
        profile.host.as_str(),
        profile.port,
    ))?);
    connection.handshake()?;
    connection.userauth_password("arcnix", "arcnix-test")?;
    let sftp = connection.sftp()?;
    for permissions in [0o644, 0o755] {
        let destination = format!("/retain-mode-{}-{permissions:o}", new_id());
        fs::write(&source, b"old")?;
        remote.upload(&source, &destination, &cancel, |_, _| {})?;
        sftp.setstat(
            Path::new(&destination),
            ssh2::FileStat {
                perm: Some(permissions),
                size: None,
                uid: None,
                gid: None,
                mtime: None,
                atime: None,
            },
        )?;
        assert_eq!(
            sftp.stat(Path::new(&destination))?.perm.unwrap() & 0o7777,
            permissions
        );
        fs::write(&source, b"replacement")?;
        remote.upload_with_conflicts(
            &source,
            &destination,
            &cancel,
            |_, _| {},
            |_| Ok(ConflictAction::Overwrite),
        )?;
        assert_eq!(
            sftp.stat(Path::new(&destination))?.perm.unwrap() & 0o7777,
            permissions
        );
    }
    let denied_directory = format!("/fixture-mode-denied-{}", new_id());
    remote.mkdir(&denied_directory)?;
    let denied = format!("{denied_directory}/entry");
    fs::write(&source, b"unchanged")?;
    remote.upload(&source, &denied, &cancel, |_, _| {})?;
    fs::write(&source, b"replacement")?;
    let error = remote
        .upload_with_conflicts(
            &source,
            &denied,
            &cancel,
            |_, _| {},
            |_| Ok(ConflictAction::Overwrite),
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("无法保留目标权限"));
    remote.download(&denied, &verify, &cancel, |_, _| {})?;
    assert_eq!(fs::read(verify)?, b"unchanged");
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn telemetry_separates_skipped_progress_from_payload_bytes_in_both_directions() -> Result<()> {
    use arcnix_core::files::transfer::ConflictAction;
    let session = connect()?;
    let temp = Temp::new()?;
    let source = temp.join("source");
    fs::create_dir(&source)?;
    fs::write(source.join("skip.bin"), vec![1u8; 100_000])?;
    fs::write(source.join("send.bin"), vec![2u8; 200_000])?;
    fs::write(source.join("empty"), [])?;
    let dest = format!("/telemetry-{}", new_id());
    session.mkdir(&dest)?;
    session.upload(
        &source.join("skip.bin"),
        &format!("{dest}/skip.bin"),
        &AtomicBool::new(false),
        |_, _| {},
    )?;
    let mut last = (0, 0, 0);
    let report = session.upload_path_with_conflicts_stats(
        &source,
        &dest,
        &AtomicBool::new(false),
        |done, total, actual| {
            assert!(done >= last.0 && actual >= last.2 && done <= total && actual <= done);
            last = (done, total, actual);
        },
        |_| Ok(ConflictAction::Skip),
    )?;
    assert_eq!(last, (300_000, 300_000, 200_000));
    assert_eq!(report.skipped_files, 1);
    let target = temp.join("target");
    fs::create_dir(&target)?;
    fs::write(target.join("send.bin"), b"keep me")?;
    last = (0, 0, 0);
    session.download_path_with_conflicts_stats(
        &dest,
        &target,
        &AtomicBool::new(false),
        |done, total, actual| {
            assert!(done >= last.0 && actual >= last.2 && actual <= done);
            last = (done, total, actual);
        },
        |_| Ok(ConflictAction::Skip),
    )?;
    assert_eq!(last, (300_000, 300_000, 100_000));
    assert_eq!(fs::read(target.join("send.bin"))?, b"keep me");
    let mut actual = 1;
    session.upload_with_conflicts_stats(
        &source.join("skip.bin"),
        &format!("{dest}/skip.bin"),
        &AtomicBool::new(false),
        |_, _, bytes| actual = bytes,
        |_| Ok(ConflictAction::Skip),
    )?;
    assert_eq!(actual, 0);
    session.download_with_conflicts_stats(
        &format!("{dest}/skip.bin"),
        &target.join("skip.bin"),
        &AtomicBool::new(false),
        |_, _, bytes| actual = bytes,
        |_| Ok(ConflictAction::Skip),
    )?;
    assert_eq!(actual, 0);
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn planned_transfers_dispatch_files_on_independent_sessions_and_keep_empty_directories()
-> Result<()> {
    use arcnix_core::config::model::TransferDirection;
    use arcnix_core::files::transfer::ConflictAction;
    let session = connect()?;
    let temp = Temp::new()?;
    let source = temp.join("source");
    fs::create_dir_all(source.join("nested/empty"))?;
    fs::write(source.join("nested/中文.txt"), b"nested payload")?;
    fs::write(source.join("zero"), [])?;
    fs::write(source.join("large.bin"), vec![42; 300_000])?;
    let destination = format!("/planned-{}", new_id());
    let cancel = AtomicBool::new(false);
    let plan = session.plan_transfer(TransferDirection::Upload, &source, &destination, &cancel)?;
    assert!(plan.is_directory);
    assert_eq!(plan.files.len(), 3);
    assert_eq!(plan.total_bytes, 300_014);
    assert!(
        plan.files
            .iter()
            .any(|file| file.relative_path == "nested/中文.txt")
    );
    assert!(
        session
            .list_dir(&format!("{destination}/nested/empty"))?
            .1
            .is_empty()
    );
    std::thread::scope(|scope| -> Result<()> {
        let workers: Vec<_> = plan
            .files
            .iter()
            .map(|file| {
                scope.spawn(|| -> Result<()> {
                    let mut final_progress = (0, 0, 0);
                    let report = connect()?.copy_planned_file(
                        TransferDirection::Upload,
                        file,
                        &cancel,
                        &mut |done, total, actual| final_progress = (done, total, actual),
                        &mut |_| Ok(ConflictAction::Skip),
                    )?;
                    assert_eq!(report.transferred_files, 1);
                    assert_eq!(final_progress, (file.size, file.size, file.size));
                    Ok(())
                })
            })
            .collect();
        for worker in workers {
            worker.join().expect("file worker did not panic")?;
        }
        Ok(())
    })?;
    let target = temp.join("download");
    let download =
        session.plan_transfer(TransferDirection::Download, &target, &destination, &cancel)?;
    assert!(download.is_directory);
    assert_eq!(download.files.len(), 3);
    assert_eq!(download.total_bytes, plan.total_bytes);
    assert!(target.join("nested/empty").is_dir());
    for file in &download.files {
        connect()?.copy_planned_file(
            TransferDirection::Download,
            file,
            &cancel,
            &mut |_, _, _| {},
            &mut |_| Ok(ConflictAction::Skip),
        )?;
        assert_eq!(
            fs::read(&file.local_path)?,
            fs::read(source.join(&file.relative_path))?
        );
    }
    let skipped = &download.files[0];
    fs::write(&skipped.local_path, b"retain existing destination")?;
    let report = session.copy_planned_file(
        TransferDirection::Download,
        skipped,
        &cancel,
        &mut |_, _, actual| assert_eq!(actual, 0),
        &mut |_| Ok(ConflictAction::Skip),
    )?;
    assert_eq!(report.skipped_files, 1);
    assert_eq!(
        fs::read(&skipped.local_path)?,
        b"retain existing destination"
    );
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn planned_transfers_refuse_changed_sources_and_cancel_before_copy() -> Result<()> {
    use arcnix_core::config::model::TransferDirection;
    use arcnix_core::files::transfer::ConflictAction;
    let session = connect()?;
    let temp = Temp::new()?;
    let source = temp.join("source");
    fs::write(&source, b"original")?;
    let remote = format!("/planned-stamp-{}", new_id());
    let cancel = AtomicBool::new(false);
    let upload = session.plan_transfer(TransferDirection::Upload, &source, &remote, &cancel)?;
    assert!(!upload.is_directory);
    fs::write(&source, b"changed source bytes")?;
    assert!(
        session
            .copy_planned_file(
                TransferDirection::Upload,
                &upload.files[0],
                &cancel,
                &mut |_, _, _| panic!("A changed source must not begin copying"),
                &mut |_| Ok(ConflictAction::Overwrite),
            )
            .is_err()
    );
    session.upload(&source, &remote, &cancel, |_, _| {})?;
    let local = temp.join("download");
    let download = session.plan_transfer(TransferDirection::Download, &local, &remote, &cancel)?;
    fs::write(&source, b"new")?;
    session.upload_with_conflicts(
        &source,
        &remote,
        &cancel,
        |_, _| {},
        |_| Ok(ConflictAction::Overwrite),
    )?;
    assert!(
        session
            .copy_planned_file(
                TransferDirection::Download,
                &download.files[0],
                &cancel,
                &mut |_, _, _| panic!("A changed remote source must not begin copying"),
                &mut |_| Ok(ConflictAction::Overwrite),
            )
            .is_err()
    );
    assert!(!local.exists());
    cancel.store(true, Ordering::Relaxed);
    let error = session
        .plan_transfer(TransferDirection::Upload, &source, &remote, &cancel)
        .unwrap_err();
    assert!(error.is::<TransferCancelled>());
    let error = session
        .plan_transfer(TransferDirection::Download, &local, &remote, &cancel)
        .unwrap_err();
    assert!(error.is::<TransferCancelled>());
    Ok(())
}

fn fixture_root() -> Result<PathBuf> {
    let fixture: serde_json::Value =
        serde_json::from_slice(&fs::read(std::env::var("ARCNIX_TEST_FIXTURE")?)?)?;
    Ok(fs::canonicalize(
        fixture["root"].as_str().context("Missing fixture root")?,
    )?)
}

#[test]
#[ignore = "requires loopback SSH fixture and ARCNIX_TEST_FIXTURE"]
fn trash_mount_read_failures_only_degrade_listing() -> Result<()> {
    use arcnix_core::files::deletion::Target;
    use arcnix_core::files::recycle::Operation;
    let root = fixture_root()?;
    let session = connect()?;
    let table = root.join("proc/self/mountinfo");
    fs::create_dir_all(table.parent().unwrap())?;
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&table)?;
    let target = |name: &str| -> Result<Target> {
        let file = root.join(name);
        fs::write(&file, b"sample")?;
        Ok(Target {
            path: format!("/{name}"),
            directory: false,
            symlink: false,
            size: 6,
            modified: Some(
                fs::metadata(file)?
                    .modified()?
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_secs(),
            ),
        })
    };
    let saved = target(&format!("saved-{}", new_id()))?;
    session.recycle(&Operation::Move(vec![saved.clone()]), || Ok(()))?;
    let untouched = target(&format!("untouched-{}", new_id()))?;
    let marker = root.parent().unwrap().join("mount-read-failure");
    fs::write(&marker, "ordinary")?;
    let result = (|| -> Result<()> {
        let items = session.recycle(&Operation::List, || Ok(()))?;
        assert!(items.iter().any(|i| i.original == saved.path));
        let error = session
            .recycle(&Operation::Move(vec![untouched.clone()]), || Ok(()))
            .unwrap_err();
        assert!(format!("{error:#}").contains("Cannot read /proc/self/mountinfo"));
        assert!(root.join(untouched.path.trim_start_matches('/')).is_file());
        fs::write(&marker, "disconnect")?;
        let error = session.recycle(&Operation::List, || Ok(())).unwrap_err();
        assert!(
            arcnix_core::connection::transport_error::is_connection_error(&error),
            "{error:#}"
        );
        Ok(())
    })();
    fs::remove_file(marker)?;
    result
}

/// Resume partials (`.arcnix-<destination>-<source>.part`) in `directory`.
fn resume_partials(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let resume = name
            .strip_prefix(".arcnix-")
            .and_then(|rest| rest.strip_suffix(".part"))
            .and_then(|core| core.split_once('-'))
            .is_some_and(|(destination, source)| {
                [destination, source]
                    .iter()
                    .all(|part| part.len() == 16 && part.bytes().all(|b| b.is_ascii_hexdigit()))
            });
        if resume {
            found.push(entry.path());
        }
    }
    Ok(found)
}

/// A resumed attempt drops this much of the partial's end (`DISCARD_BYTES`).
const DISCARD: u64 = 1024 * 1024;

fn pattern(size: usize, seed: usize) -> Vec<u8> {
    (0..size).map(|i| ((i * 31 + seed) % 251) as u8).collect()
}

struct Attempt {
    result: Result<arcnix_core::files::transfer::TransferSummary>,
    /// Where the copy started: the progress before its first sent byte.
    resumed_at: Option<u64>,
    /// The progress reported before the first sent byte, such as while a
    /// kept partial was verified.
    before_sending: Vec<u64>,
    sent: u64,
}

/// What an attempt reported so far.
#[derive(Default)]
struct Progress {
    resumed_at: Option<u64>,
    before_sending: Vec<u64>,
    sent: u64,
}

impl Progress {
    fn report(&mut self, done: u64, total: u64, actual: u64) {
        assert!(done <= total);
        if actual > 0 {
            self.resumed_at.get_or_insert(done - actual);
        } else if self.resumed_at.is_none() {
            self.before_sending.push(done);
        }
        self.sent = actual;
    }

    fn finish(self, result: Result<arcnix_core::files::transfer::TransferSummary>) -> Attempt {
        Attempt {
            result,
            resumed_at: self.resumed_at,
            before_sending: self.before_sending,
            sent: self.sent,
        }
    }
}

/// Copies one planned file, cancelling once `stop_at` bytes have been sent.
fn attempt(
    session: &RemoteSession,
    direction: arcnix_core::config::model::TransferDirection,
    file: &arcnix_core::files::transfer::PlannedFile,
    stop_at: Option<u64>,
) -> Attempt {
    let cancel = AtomicBool::new(false);
    let mut progress = Progress::default();
    let result = session.copy_planned_file(
        direction,
        file,
        &cancel,
        &mut |done, total, actual| {
            progress.report(done, total, actual);
            if stop_at.is_some_and(|limit| actual >= limit) {
                cancel.store(true, Ordering::Relaxed);
            }
        },
        &mut |_| Ok(arcnix_core::files::transfer::ConflictAction::Overwrite),
    );
    progress.finish(result)
}

#[test]
#[ignore = "requires loopback SSH fixture and ARCNIX_TEST_FIXTURE"]
fn resume_rejects_early_edits_with_preserved_size_and_mtime() -> Result<()> {
    use arcnix_core::config::model::TransferDirection::{Download, Upload};

    let root = fixture_root()?;
    let session = connect()?;
    // Hashed by the server, and compared over SFTP where the server cannot
    // hash (the fixture's "fixture-no-digest" folders).
    for (direction, name) in [
        (Upload, "edited"),
        (Download, "edited"),
        (Upload, "fixture-no-digest-edited"),
        (Download, "fixture-no-digest-edited"),
    ] {
        let temp = Temp::new()?;
        let folder = format!("/{name}-{}", new_id());
        session.mkdir(&folder)?;
        let remote = format!("{folder}/disk.img");
        let local = temp.join("disk.img");
        let server = root.join(remote.trim_start_matches('/'));
        let (source, target) = match direction {
            Upload => (&local, &server),
            Download => (&server, &local),
        };
        let mut contents = vec![1; 8 * 1024 * 1024];
        fs::write(source, &contents)?;
        let modified = fs::metadata(source)?.modified()?;
        let plan = session.plan_transfer(direction, &local, &remote, &AtomicBool::new(false))?;
        let file = &plan.files[0];
        let first = attempt(&session, direction, file, Some(5 * 1024 * 1024));
        assert!(first.result.unwrap_err().is::<TransferCancelled>());
        let partials = resume_partials(target.parent().unwrap())?;
        assert_eq!(partials.len(), 1);
        assert!(fs::metadata(&partials[0])?.len() > 2 * DISCARD);

        // The old and new versions agree near the resume point.
        contents[0] = 2;
        *contents.last_mut().unwrap() = 3;
        fs::write(source, &contents)?;
        fs::File::options()
            .write(true)
            .open(source)?
            .set_modified(modified)?;
        let retry = attempt(&session, direction, file, None);
        retry.result?;
        assert_eq!(retry.resumed_at, Some(0), "{name}");
        assert_eq!(retry.sent, contents.len() as u64);
        assert!(fs::read(target)? == contents);
    }
    Ok(())
}

/// The fixture's JSON lines in `log` whose path is under `folder`.
fn audit(root: &Path, log: &str, folder: &str) -> Result<Vec<serde_json::Value>> {
    let text = match fs::read_to_string(root.join(log)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        text => text?,
    };
    let prefix = format!("{folder}/");
    let mut lines = Vec::new();
    for line in text.lines() {
        let value: serde_json::Value = serde_json::from_str(line)?;
        if value["path"]
            .as_str()
            .is_some_and(|path| path.starts_with(&prefix))
        {
            lines.push(value);
        }
    }
    Ok(lines)
}

#[test]
#[ignore = "requires loopback SSH fixture and ARCNIX_TEST_FIXTURE"]
fn resumes_hash_the_kept_bytes_where_they_are_stored() -> Result<()> {
    use arcnix_core::config::model::TransferDirection::{Download, Upload};
    const SIZE: usize = 12 * 1024 * 1024;
    let root = fixture_root()?;
    let session = connect()?;
    for direction in [Upload, Download] {
        // The fixture logs SFTP reads under "fixture-read-audit" folders, and
        // cannot hash files under "fixture-no-digest" ones.
        for hashed in [true, false] {
            let name = if hashed { "" } else { "fixture-no-digest-" };
            let temp = Temp::new()?;
            let folder = format!("/fixture-read-audit-{name}{}", new_id());
            session.mkdir(&folder)?;
            let remote = format!("{folder}/disk.img");
            let local = temp.join("disk.img");
            let server = root.join(remote.trim_start_matches('/'));
            let (source, target) = match direction {
                Upload => (&local, &server),
                Download => (&server, &local),
            };
            let content = pattern(SIZE, 6);
            fs::write(source, &content)?;
            let plan =
                session.plan_transfer(direction, &local, &remote, &AtomicBool::new(false))?;
            let file = &plan.files[0];
            let first = attempt(&session, direction, file, Some(5 * 1024 * 1024));
            assert!(first.result.unwrap_err().is::<TransferCancelled>());
            let partials = resume_partials(target.parent().unwrap())?;
            assert_eq!(partials.len(), 1);
            let resume_at = fs::metadata(&partials[0])?.len() - DISCARD;
            let partial = format!(
                "{folder}/{}",
                partials[0].file_name().unwrap().to_string_lossy()
            );

            let reads = audit(&root, "read-audit.jsonl", &folder)?.len();
            let resumed = attempt(&session, direction, file, None);
            resumed.result?;
            assert_eq!(resumed.resumed_at, Some(resume_at));
            // Verification is not counted as sent.
            assert_eq!(resumed.sent, SIZE as u64 - resume_at);
            assert_eq!(fs::read(target)?, content);

            // The server stores the partial of an upload and the source of
            // a download: it is asked to hash the kept bytes of that file.
            let hashed_path = match direction {
                Upload => &partial,
                Download => &remote,
            };
            let requests = audit(&root, "transfer-digest-requests.jsonl", &folder)?;
            assert_eq!(requests.len(), 1, "{requests:?}");
            assert_eq!(requests[0]["path"], hashed_path.as_str());
            assert_eq!(requests[0]["length"], resume_at);
            let reads = audit(&root, "read-audit.jsonl", &folder)?.split_off(reads);
            let starts: Vec<_> = reads
                .iter()
                .map(|read| {
                    (
                        read["path"].as_str().unwrap(),
                        read["start"].as_u64().unwrap(),
                    )
                })
                .collect();
            let bytes: u64 = reads
                .iter()
                .map(|read| read["bytes"].as_u64().unwrap())
                .sum();
            match (direction, hashed) {
                // Only digests cross the network: the kept bytes are not read
                // back, and progress reaches them in one segment.
                (Upload, true) => {
                    assert!(reads.is_empty(), "{reads:?}");
                    assert_eq!(resumed.before_sending, [resume_at, resume_at]);
                }
                (Download, true) => {
                    assert_eq!(starts, [(remote.as_str(), resume_at)]);
                    assert_eq!(bytes, SIZE as u64 - resume_at);
                    assert_eq!(resumed.before_sending, [resume_at, resume_at]);
                }
                // Without digests the kept bytes are read back over SFTP, with
                // progress along the way.
                (Upload, false) => {
                    assert_eq!(starts, [(partial.as_str(), 0)]);
                    assert!(bytes >= resume_at);
                }
                (Download, false) => {
                    assert_eq!(starts, [(remote.as_str(), 0)]);
                    assert!(bytes >= SIZE as u64);
                }
            }
            if !hashed {
                let verifying = &resumed.before_sending;
                assert!(verifying.len() > 2, "{verifying:?}");
                assert!(verifying.is_sorted());
                assert_eq!(verifying.last(), Some(&resume_at));
            }
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture and ARCNIX_TEST_FIXTURE"]
fn large_planned_uploads_resume_from_a_matching_partial_only() -> Result<()> {
    use arcnix_core::config::model::TransferDirection::Upload;
    const SIZE: usize = 12 * 1024 * 1024;
    const STOP: u64 = 5 * 1024 * 1024;
    let session = connect()?;
    let root = fixture_root()?;
    let temp = Temp::new()?;
    let folder = format!("/resume-upload-{}", new_id());
    session.mkdir(&folder)?;
    let server_folder = root.join(folder.trim_start_matches('/'));
    let source = temp.join("disk.img");
    fs::write(&source, pattern(SIZE, 1))?;
    let remote = format!("{folder}/disk.img");
    let cancel = AtomicBool::new(false);

    // An interrupted attempt keeps its partial.
    let plan = session.plan_transfer(Upload, &source, &remote, &cancel)?;
    let first = attempt(&session, Upload, &plan.files[0], Some(STOP));
    assert!(first.result.unwrap_err().is::<TransferCancelled>());
    let partials = resume_partials(&server_folder)?;
    assert_eq!(partials.len(), 1);
    let kept = fs::metadata(&partials[0])?.len();
    assert!((STOP..SIZE as u64).contains(&kept), "kept {kept} bytes");

    // The next attempt continues from it, minus the discarded end, and sends
    // only the remainder.
    let second = attempt(&session, Upload, &plan.files[0], None);
    second.result?;
    assert_eq!(second.resumed_at, Some(kept - DISCARD));
    assert_eq!(second.sent, SIZE as u64 - (kept - DISCARD));
    assert_eq!(
        fs::read(server_folder.join("disk.img"))?,
        fs::read(&source)?
    );
    assert!(resume_partials(&server_folder)?.is_empty());

    // A hole or garbage within the discarded end is harmless...
    let target = format!("{folder}/hole.img");
    let plan = session.plan_transfer(Upload, &source, &target, &cancel)?;
    assert!(
        attempt(&session, Upload, &plan.files[0], Some(STOP))
            .result
            .is_err()
    );
    let partial = resume_partials(&server_folder)?.remove(0);
    let mut bytes = fs::read(&partial)?;
    let length = bytes.len() as u64;
    *bytes.last_mut().unwrap() ^= 0xff;
    fs::write(&partial, bytes)?;
    let resumed = attempt(&session, Upload, &plan.files[0], None);
    resumed.result?;
    assert_eq!(resumed.resumed_at, Some(length - DISCARD));
    assert_eq!(
        fs::read(server_folder.join("hole.img"))?,
        fs::read(&source)?
    );

    // ...but a partial that differs from the source before it restarts from zero.
    let target = format!("{folder}/tail.img");
    let plan = session.plan_transfer(Upload, &source, &target, &cancel)?;
    assert!(
        attempt(&session, Upload, &plan.files[0], Some(STOP))
            .result
            .is_err()
    );
    let partial = resume_partials(&server_folder)?.remove(0);
    let mut bytes = fs::read(&partial)?;
    let compared = bytes.len() - DISCARD as usize - 1;
    bytes[compared] ^= 0xff;
    fs::write(&partial, bytes)?;
    let restarted = attempt(&session, Upload, &plan.files[0], None);
    restarted.result?;
    assert_eq!(restarted.resumed_at, Some(0));
    assert_eq!(restarted.sent, SIZE as u64);
    assert_eq!(
        fs::read(server_folder.join("tail.img"))?,
        fs::read(&source)?
    );

    // A changed source gets a new partial; the old version's partial is swept.
    let target = format!("{folder}/changed.img");
    let plan = session.plan_transfer(Upload, &source, &target, &cancel)?;
    assert!(
        attempt(&session, Upload, &plan.files[0], Some(STOP))
            .result
            .is_err()
    );
    let old = resume_partials(&server_folder)?.remove(0);
    // The old large partial also needs sweeping when the new source is small.
    let changed = pattern(1024, 2);
    fs::write(&source, &changed)?;
    let plan = session.plan_transfer(Upload, &source, &target, &cancel)?;
    let fresh = attempt(&session, Upload, &plan.files[0], None);
    fresh.result?;
    assert_eq!(fresh.resumed_at, Some(0));
    assert!(!old.exists());
    assert_eq!(fs::read(server_folder.join("changed.img"))?, changed);
    assert!(resume_partials(&server_folder)?.is_empty());

    // A failure other than a lost connection or a cancel removes the partial:
    // here the source shrinks while it is being read.
    let target = format!("{folder}/shrunk.img");
    let shrinking = temp.join("shrinking.img");
    fs::write(&shrinking, pattern(SIZE, 5))?;
    let plan = session.plan_transfer(Upload, &shrinking, &target, &cancel)?;
    let mut shrunk = false;
    let failed = session.copy_planned_file(
        Upload,
        &plan.files[0],
        &cancel,
        &mut |_, _, actual| {
            if actual >= STOP && !shrunk {
                shrunk = true;
                fs::OpenOptions::new()
                    .write(true)
                    .open(&shrinking)
                    .and_then(|file| file.set_len(STOP + 1024 * 1024))
                    .unwrap();
            }
        },
        &mut |_| Ok(arcnix_core::files::transfer::ConflictAction::Overwrite),
    );
    let error = failed.unwrap_err();
    assert!(!error.is::<TransferCancelled>(), "{error:#}");
    assert!(resume_partials(&server_folder)?.is_empty());

    // An explicit discard removes a partial a cancel kept.
    fs::write(&source, pattern(SIZE, 2))?;
    let target = format!("{folder}/discarded.img");
    let plan = session.plan_transfer(Upload, &source, &target, &cancel)?;
    assert!(
        attempt(&session, Upload, &plan.files[0], Some(STOP))
            .result
            .is_err()
    );
    assert_eq!(resume_partials(&server_folder)?.len(), 1);
    session.discard_planned_partial(Upload, &plan.files[0])?;
    assert!(resume_partials(&server_folder)?.is_empty());
    // Discarding again (nothing left) is not an error.
    session.discard_planned_partial(Upload, &plan.files[0])?;

    // Small files keep the old behaviour: no partial survives a cancel.
    let small = temp.join("small.bin");
    fs::write(&small, pattern(2 * 1024 * 1024, 3))?;
    let plan = session.plan_transfer(Upload, &small, &format!("{folder}/small.bin"), &cancel)?;
    assert!(
        attempt(&session, Upload, &plan.files[0], Some(1024 * 1024))
            .result
            .is_err()
    );
    let leftovers = fs::read_dir(&server_folder)?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".part"))
        .count();
    assert_eq!(leftovers, 0);
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture and ARCNIX_TEST_FIXTURE"]
fn large_planned_downloads_resume_after_a_dropped_connection() -> Result<()> {
    use arcnix_core::config::model::TransferDirection::Download;
    const SIZE: usize = 12 * 1024 * 1024;
    let root = fixture_root()?;
    let temp = Temp::new()?;
    let session = connect()?;
    let remote = format!("/resume-fixture-drop-once-{}.img", new_id());
    let content = pattern(SIZE, 4);
    fs::write(root.join(remote.trim_start_matches('/')), &content)?;
    let local = temp.join("download.img");
    let plan = session.plan_transfer(Download, &local, &remote, &AtomicBool::new(false))?;

    // The server drops the SSH connection part-way through the read.
    let marker = root
        .parent()
        .context("fixture root has no parent")?
        .join("drop-transfer-after");
    fs::write(&marker, (4 * 1024 * 1024).to_string())?;
    let dropped = attempt(&session, Download, &plan.files[0], None);
    let error = dropped.result.unwrap_err();
    assert!(
        arcnix_core::connection::transport_error::is_connection_error(&error),
        "{error:#}"
    );
    assert!(!marker.exists());
    let partials = resume_partials(&temp.0)?;
    assert_eq!(partials.len(), 1);
    let kept = fs::metadata(&partials[0])?.len();
    assert!(kept > DISCARD && kept < SIZE as u64);

    // A different saved server must not reuse the partial even if paths,
    // size and mtime match. Cancelling its download must leave ours intact.
    let mut other = profile()?;
    other.id = "other-fixture".into();
    let pending = PendingConnection::open(&other)?;
    let key = pending.fingerprint().to_owned();
    let other_session = pending.authenticate("arcnix-test", &key)?;
    let other_plan =
        other_session.plan_transfer(Download, &local, &remote, &AtomicBool::new(false))?;
    let separate = attempt(
        &other_session,
        Download,
        &other_plan.files[0],
        Some(DISCARD),
    );
    assert!(separate.result.unwrap_err().is::<TransferCancelled>());
    assert_eq!(separate.resumed_at, Some(0));
    RemoteSession::discard_disconnected_download(&other, &key, &other_plan.files[0])?;
    assert_eq!(resume_partials(&temp.0)?, partials);

    // A new session continues the same partial.
    let resumed = attempt(&connect()?, Download, &plan.files[0], None);
    resumed.result?;
    assert_eq!(resumed.resumed_at, Some(kept - DISCARD));
    assert_eq!(resumed.sent, SIZE as u64 - (kept - DISCARD));
    assert_eq!(fs::read(&local)?, content);
    assert!(resume_partials(&temp.0)?.is_empty());
    // A crash after no-overwrite publication can leave the partial linked
    // to the destination. A later interrupted overwrite must preserve it.
    fs::hard_link(&local, &partials[0])?;
    let interrupted = attempt(&connect()?, Download, &plan.files[0], Some(DISCARD));
    assert!(interrupted.result.unwrap_err().is::<TransferCancelled>());
    assert_eq!(interrupted.resumed_at, Some(0));
    assert_eq!(fs::read(&local)?, content);
    Ok(())
}

/// Removes a fixture marker (`no-python3`, `old-python3`) even when an
/// assertion fails.
struct NoPython(PathBuf);
impl NoPython {
    fn new(root: &Path) -> Result<Self> {
        Self::marker(root, "no-python3")
    }
    fn marker(root: &Path, name: &str) -> Result<Self> {
        let marker = root
            .parent()
            .context("fixture root has no parent")?
            .join(name);
        fs::write(&marker, b"")?;
        Ok(Self(marker))
    }
}
impl Drop for NoPython {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn names(folder: &Path) -> Result<Vec<String>> {
    let mut names: Vec<_> = fs::read_dir(folder)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_>>()?;
    names.sort();
    Ok(names)
}

#[test]
#[ignore = "requires loopback SSH fixture and ARCNIX_TEST_FIXTURE"]
fn archives_are_created_and_extracted_on_the_server() -> Result<()> {
    let session = connect()?;
    let fixture: serde_json::Value =
        serde_json::from_slice(&fs::read(std::env::var("ARCNIX_TEST_FIXTURE")?)?)?;
    let root = fs::canonicalize(fixture["root"].as_str().context("Missing fixture root")?)?;
    let check = || Ok(());
    let folder = format!("/archives-{}", new_id());
    session.mkdir(&folder)?;
    let local = root.join(folder.trim_start_matches('/'));
    fs::create_dir_all(local.join("site/assets"))?;
    fs::write(local.join("site/index.html"), b"<h1>fixture</h1>\n")?;
    fs::write(local.join("site/assets/app.js"), b"console.log(1)\n")?;
    let site = format!("{folder}/site");

    session.apply_file_action(
        FileAction::Compress(folder.clone()),
        std::slice::from_ref(&site),
        &check,
    )?;
    session.apply_file_action(
        FileAction::CompressTarGz(folder.clone()),
        std::slice::from_ref(&site),
        &check,
    )?;
    assert_eq!(names(&local)?, ["site", "site.tar.gz", "site.zip"]);

    // Each archive extracts to its single top-level folder, then to a free name.
    for archive in ["site.zip", "site.tar.gz"] {
        let out = format!("{folder}/out-{archive}");
        session.mkdir(&out)?;
        for _ in 0..2 {
            session.apply_file_action(
                FileAction::Extract(out.clone()),
                &[format!("{folder}/{archive}")],
                &check,
            )?;
        }
        let out = local.join(format!("out-{archive}"));
        assert_eq!(names(&out)?, ["site", "site (1)"]);
        assert_eq!(
            fs::read(out.join("site/assets/app.js"))?,
            b"console.log(1)\n"
        );
    }

    // An entry escaping the folder is refused and nothing is left behind.
    let unsafe_zip = local.join("unsafe.zip");
    let mut writer = zip::ZipWriter::new(fs::File::create(&unsafe_zip)?);
    writer.start_file("../escape.txt", zip::write::SimpleFileOptions::default())?;
    std::io::Write::write_all(&mut writer, b"x")?;
    writer.finish()?;
    let refused = format!("{folder}/refused");
    session.mkdir(&refused)?;
    let error = session
        .apply_file_action(
            FileAction::Extract(refused.clone()),
            &[format!("{folder}/unsafe.zip")],
            &check,
        )
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("Unsafe archive entry"),
        "{error:#}"
    );
    assert!(names(&local.join("refused"))?.is_empty());
    assert!(!local.join("escape.txt").exists());

    // A permission error is reported so the administrator retry is offered.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = local.join("locked");
        fs::create_dir(&locked)?;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555))?;
        let result = session.apply_file_action(
            FileAction::Extract(format!("{folder}/locked")),
            &[format!("{folder}/site.zip")],
            &check,
        );
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755))?;
        let error = result.unwrap_err();
        assert!(
            arcnix_core::connection::remote::file_permission_denied(&error),
            "{error:#}"
        );
        // Reported by the helper itself, not through the SFTP fallback.
        let message = format!("{error:#}");
        assert!(
            message.contains("Operation stopped") && !message.contains("Python 3"),
            "{message}"
        );
    }

    // Without Python 3: ZIPs fall back to Arcnix, tar.gz explains why it cannot.
    let fallback = format!("{folder}/fallback");
    session.mkdir(&fallback)?;
    {
        let _marker = NoPython::new(&root)?;
        let mut private = zip::ZipWriter::new(fs::File::create(local.join("private.zip"))?);
        let options = zip::write::SimpleFileOptions::default();
        private.start_file("private/notes.txt", options.unix_permissions(0o600))?;
        std::io::Write::write_all(&mut private, b"notes")?;
        private.add_directory("private/", options.unix_permissions(0o700))?;
        private.finish()?;
        session.apply_file_action(
            FileAction::Extract(fallback.clone()),
            &[format!("{folder}/private.zip")],
            &check,
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let extracted = local.join("fallback/private");
            assert_eq!(
                fs::metadata(&extracted)?.permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(extracted.join("notes.txt"))?
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        session.apply_file_action(
            FileAction::Compress(fallback.clone()),
            std::slice::from_ref(&site),
            &check,
        )?;
        session.apply_file_action(
            FileAction::Extract(fallback.clone()),
            &[format!("{fallback}/site.zip")],
            &check,
        )?;
        let error = session
            .apply_file_action(
                FileAction::CompressTarGz(fallback.clone()),
                std::slice::from_ref(&site),
                &check,
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("Python 3"), "{error:#}");
    }
    let fallback = local.join("fallback");
    assert_eq!(names(&fallback)?, ["private", "site", "site.zip"]);
    assert_eq!(
        fs::read(fallback.join("site/index.html"))?,
        b"<h1>fixture</h1>\n"
    );

    // A helper that fails before its first heartbeat (an old Python, a shell
    // that cannot run the command) also falls back for ZIPs.
    let old = format!("{folder}/old-python");
    session.mkdir(&old)?;
    {
        let _marker = NoPython::marker(&root, "old-python3")?;
        session.apply_file_action(
            FileAction::Compress(old.clone()),
            std::slice::from_ref(&site),
            &check,
        )?;
        let error = session
            .apply_file_action(
                FileAction::CompressTarGz(old.clone()),
                std::slice::from_ref(&site),
                &check,
            )
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("Python 3") && message.contains("Unknown option"),
            "{message}"
        );
    }
    assert_eq!(names(&local.join("old-python"))?, ["site.zip"]);
    Ok(())
}

#[cfg(unix)]
#[test]
#[ignore = "requires loopback SSH fixture and ARCNIX_TEST_FIXTURE"]
fn permissions_change_recursively_on_the_server() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    use arcnix_core::files::permissions::{Change, Counts, ModeChange};
    let session = connect()?;
    let fixture: serde_json::Value =
        serde_json::from_slice(&fs::read(std::env::var("ARCNIX_TEST_FIXTURE")?)?)?;
    let root = fs::canonicalize(fixture["root"].as_str().context("Missing fixture root")?)?;
    let check = || Ok(());
    let folder = format!("/permissions-{}", new_id());
    session.mkdir(&folder)?;
    let local = root.join(folder.trim_start_matches('/'));
    fs::create_dir_all(local.join("site/assets"))?;
    fs::write(local.join("site/index.html"), b"x")?;
    fs::write(local.join("site/assets/app.js"), b"x")?;
    let target = arcnix_core::files::deletion::Target {
        path: format!("{folder}/site"),
        directory: true,
        symlink: false,
        size: 0,
        modified: None,
    };
    let mode = |path: &str| -> Result<u32> {
        Ok(fs::symlink_metadata(local.join(path))?.permissions().mode() & 0o7777)
    };
    let change = Change {
        recursive: true,
        modes: ModeChange::Set {
            file: Some(0o640),
            folder: Some(0o750),
        },
        owner: None,
        group: None,
    };
    let counts =
        session.change_permissions(std::slice::from_ref(&target), &change, true, &check)?;
    assert_eq!(
        counts,
        Counts {
            files: 2,
            folders: 2,
            skipped: 0
        }
    );
    assert_ne!(mode("site/index.html")?, 0o640);
    session.change_permissions(std::slice::from_ref(&target), &change, false, &check)?;
    assert_eq!(mode("site")?, 0o750);
    assert_eq!(mode("site/assets/app.js")?, 0o640);

    let symbolic = Change {
        modes: ModeChange::Symbolic {
            expression: "o+r".into(),
        },
        ..change.clone()
    };
    session.change_permissions(std::slice::from_ref(&target), &symbolic, false, &check)?;
    assert_eq!(mode("site/assets/app.js")?, 0o644);

    // Giving the files to root needs administrator rights.
    if std::os::unix::fs::MetadataExt::uid(&fs::metadata(&local)?) != 0 {
        let chown = Change {
            modes: ModeChange::Keep,
            owner: Some("0".into()),
            ..change
        };
        let error = session
            .change_permissions(std::slice::from_ref(&target), &chown, false, &check)
            .unwrap_err();
        assert!(
            arcnix_core::connection::remote::file_permission_denied(&error),
            "{error:#}"
        );
    }
    Ok(())
}

/// Connects to the fixture as another saved server, standing in for a second
/// machine: resume partials are scoped to the saved server.
fn connect_as(id: &str) -> Result<RemoteSession> {
    let mut profile = profile()?;
    profile.id = id.into();
    let pending = PendingConnection::open(&profile)?;
    let fingerprint = pending.fingerprint().to_owned();
    pending.authenticate("arcnix-test", &fingerprint)
}

/// Relays one planned file from `source` to `destination`.
fn relay_attempt(
    destination: &RemoteSession,
    source: &RemoteSession,
    file: &arcnix_core::files::transfer::PlannedFile,
) -> Attempt {
    let mut progress = Progress::default();
    let result = destination.relay_planned_file(
        source,
        file,
        &AtomicBool::new(false),
        |done, total, actual| progress.report(done, total, actual),
        |_| Ok(arcnix_core::files::transfer::ConflictAction::Overwrite),
    );
    progress.finish(result)
}

#[test]
#[ignore = "requires loopback SSH fixture and ARCNIX_TEST_FIXTURE"]
fn relays_copy_folders_between_servers_and_resume_after_a_drop() -> Result<()> {
    use arcnix_core::files::transfer::RelaySource;
    const SIZE: usize = 12 * 1024 * 1024;
    let root = fixture_root()?;
    let source = connect()?;
    let destination = connect_as("relay-destination")?;
    let id = new_id();
    // Reads below this folder drop the source connection once (see the marker).
    let from = format!("/relay-fixture-drop-once-{id}");
    let source_folder = root.join(from.trim_start_matches('/'));
    fs::create_dir_all(source_folder.join("nested/empty"))?;
    fs::write(source_folder.join("small.txt"), b"hello")?;
    let content = pattern(SIZE, 7);
    fs::write(source_folder.join("nested/disk.img"), &content)?;
    let parent = format!("/relay-target-{id}");
    destination.mkdir(&parent)?;
    let target = format!("{parent}/copy");
    let target_folder = root.join(target.trim_start_matches('/'));
    let relay = RelaySource {
        server_id: "loopback-fixture".into(),
        path: from.clone(),
    };

    // Planning scans the source and creates every folder on the destination.
    let plan = destination.plan_relay(&source, &relay, &target, &AtomicBool::new(false))?;
    assert!(plan.is_directory && !plan.merged_directory);
    assert_eq!(plan.total_bytes, SIZE as u64 + 5);
    assert!(target_folder.join("nested/empty").is_dir());
    let file = |name: &str| plan.files.iter().find(|f| f.relative_path == name).unwrap();
    let (small, large) = (file("small.txt"), file("nested/disk.img"));
    assert_eq!(large.remote_path, format!("{target}/nested/disk.img"));
    assert_eq!(
        large.relay.as_ref().map(|relay| relay.path.as_str()),
        Some(format!("{from}/nested/disk.img").as_str())
    );
    assert!(large.local_path.as_os_str().is_empty());
    // A relayed file is never read from the local disk.
    assert!(
        destination
            .copy_planned_file(
                arcnix_core::config::model::TransferDirection::Upload,
                small,
                &AtomicBool::new(false),
                &mut |_, _, _| {},
                &mut |_| Ok(arcnix_core::files::transfer::ConflictAction::Overwrite),
            )
            .is_err()
    );

    relay_attempt(&destination, &source, small).result?;
    assert_eq!(fs::read(target_folder.join("small.txt"))?, b"hello");

    // A connection drops part-way through the large file; the destination
    // keeps its partial.
    let marker = root
        .parent()
        .context("fixture root has no parent")?
        .join("drop-transfer-after");
    fs::write(&marker, (4 * 1024 * 1024).to_string())?;
    let dropped = relay_attempt(&destination, &source, large);
    let error = dropped.result.unwrap_err();
    assert!(
        arcnix_core::connection::transport_error::is_connection_error(&error),
        "{error:#}"
    );
    assert!(!marker.exists());
    let partials = resume_partials(&target_folder.join("nested"))?;
    assert_eq!(partials.len(), 1);
    let kept = fs::metadata(&partials[0])?.len();
    assert!(kept > DISCARD && kept < SIZE as u64, "kept {kept} bytes");

    // New sessions on both servers continue the partial.
    let resumed = relay_attempt(&connect_as("relay-destination")?, &connect()?, large);
    resumed.result?;
    assert_eq!(resumed.resumed_at, Some(kept - DISCARD));
    assert_eq!(resumed.sent, SIZE as u64 - (kept - DISCARD));
    assert_eq!(fs::read(target_folder.join("nested/disk.img"))?, content);
    assert!(resume_partials(&target_folder.join("nested"))?.is_empty());

    // A source changed after planning is refused without touching the copy.
    fs::write(source_folder.join("small.txt"), b"changed")?;
    let changed = relay_attempt(&connect_as("relay-destination")?, &connect()?, small);
    assert!(
        format!("{:#}", changed.result.unwrap_err()).contains("changed"),
        "a changed source must be refused"
    );
    assert_eq!(fs::read(target_folder.join("small.txt"))?, b"hello");
    Ok(())
}
