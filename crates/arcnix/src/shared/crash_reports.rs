//! Local crash reports. A panic writes the message, its location and a
//! backtrace to a file next to the configuration, so a crash that closes
//! Arcnix can still be explained: Windows release builds have no console, and
//! the default hook's message on standard error is otherwise lost.
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

const DIRECTORY: &str = "crashes";
const PREFIX: &str = "crash-";
const SUFFIX: &str = ".txt";
/// Names of the reports the user has opened or dismissed, one per line.
const SHOWN: &str = "shown";
const SHOWN_LIMIT: u64 = 64 * 1024;
/// Acknowledged reports kept; older ones are removed at the next start.
const RETAINED: usize = 10;
/// Reports not yet acknowledged are kept up to this many.
const UNSEEN_LIMIT: usize = 50;
/// Reports written by one run, so a panic that repeats can't fill the disk.
const PER_RUN: u32 = 5;

/// The reports to offer at this start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pending {
    /// The newest report not yet acknowledged, which the notice opens.
    pub path: PathBuf,
    /// Every report not yet acknowledged; the notice acknowledges them all.
    names: Vec<String>,
}

pub(crate) fn directory(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(DIRECTORY)
}

/// Record every panic, then run the previous hook, which prints to standard
/// error as before. Reports are written whatever the log settings: they stay
/// on this computer, readable only by this account, and are only shared by
/// the user.
pub(crate) fn install(config_path: &Path) {
    static WRITTEN: AtomicU32 = AtomicU32::new(0);
    let directory = directory(config_path);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let sequence = WRITTEN.fetch_add(1, Ordering::Relaxed);
        if sequence < PER_RUN {
            let _ = write(
                &directory,
                &report(info),
                time::OffsetDateTime::now_utc(),
                sequence,
            );
        }
        previous(info);
    }));
}

fn report(info: &std::panic::PanicHookInfo<'_>) -> String {
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("<unnamed>");
    let location = info
        .location()
        .map_or_else(|| "unknown".to_owned(), ToString::to_string);
    let message = info.payload_as_str().unwrap_or("(no message)");
    let time = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    format!(
        "Arcnix {version} crash report\n\
         Time: {time}\n\
         System: {os} {arch}\n\
         Thread: {name}{closed}\n\
         Location: {location}\n\
         Message: {message}\n\
         \n\
         Backtrace:\n{backtrace}\n",
        version = env!("CARGO_PKG_VERSION"),
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        // A panic on the main thread ends the process.
        closed = if name == "main" {
            " (Arcnix closed)"
        } else {
            ""
        },
        backtrace = std::backtrace::Backtrace::force_capture(),
    )
}

fn create_directory(directory: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(directory)
}

/// A new file only this account can read. `create_new` also refuses an
/// existing path, including a link planted in its place.
fn create_private(path: &Path) -> std::io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Write `contents` to a temporary file, then rename it to `path`, so the
/// name only ever holds a complete file and a link at `path` is replaced
/// rather than followed.
fn publish(directory: &Path, path: &Path, contents: &str) -> std::io::Result<()> {
    static TEMPORARY: AtomicU32 = AtomicU32::new(0);
    let temporary = directory.join(format!(
        ".{}-{}-{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file"),
        std::process::id(),
        TEMPORARY.fetch_add(1, Ordering::Relaxed),
    ));
    let written = create_private(&temporary).and_then(|mut file| {
        file.write_all(contents.as_bytes())?;
        file.sync_all()
    });
    let result = written.and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn write(
    directory: &Path,
    report: &str,
    now: time::OffsetDateTime,
    sequence: u32,
) -> std::io::Result<PathBuf> {
    create_directory(directory)?;
    let path = directory.join(format!(
        "{PREFIX}{:04}{:02}{:02}-{:02}{:02}{:02}-{}-{sequence}{SUFFIX}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        std::process::id(),
    ));
    publish(directory, &path, report)?;
    Ok(path)
}

/// Only names this module writes: crash-YYYYMMDD-HHMMSS-<process>-<n>.txt.
fn is_report_name(name: &str) -> bool {
    let Some(stem) = name
        .strip_prefix(PREFIX)
        .and_then(|name| name.strip_suffix(SUFFIX))
    else {
        return false;
    };
    let digits = |part: &str, min: usize, max: usize| {
        (min..=max).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())
    };
    matches!(
        stem.split('-').collect::<Vec<_>>().as_slice(),
        [date, time, process, sequence]
            if digits(date, 8, 8) && digits(time, 6, 6) && digits(process, 1, 10) && digits(sequence, 1, 10)
    )
}

/// Report names, oldest first. The names start with the UTC time; only the
/// choice of which report to open depends on it, not whether one is offered.
fn reports(directory: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut reports: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        // The entry's own type: a link to a file is not a report.
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_report_name(name))
        .collect();
    reports.sort();
    reports
}

fn shown(directory: &Path) -> BTreeSet<String> {
    let marker = directory.join(SHOWN);
    let regular = fs::symlink_metadata(&marker)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= SHOWN_LIMIT);
    if !regular {
        return BTreeSet::new();
    }
    fs::read_to_string(marker)
        .unwrap_or_default()
        .lines()
        .filter(|name| is_report_name(name))
        .map(str::to_owned)
        .collect()
}

/// The reports not yet acknowledged, with the newest to open. Also removes
/// acknowledged reports beyond the retained ones, the oldest unacknowledged
/// reports beyond their limit, and temporary files left by an interrupted
/// write. Reading this marks nothing as seen: see [`acknowledge`].
pub(crate) fn pending(config_path: &Path) -> Option<Pending> {
    let directory = directory(config_path);
    if let Ok(entries) = fs::read_dir(&directory) {
        for entry in entries.filter_map(|entry| entry.ok()) {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.')
                && name.ends_with(".tmp")
                && entry.file_type().is_ok_and(|kind| kind.is_file())
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let shown = shown(&directory);
    let (seen, mut unseen): (Vec<String>, Vec<String>) = reports(&directory)
        .into_iter()
        .partition(|name| shown.contains(name));
    let excess = seen.len().saturating_sub(RETAINED);
    let excess_unseen = unseen.len().saturating_sub(UNSEEN_LIMIT);
    for name in seen[..excess].iter().chain(&unseen[..excess_unseen]) {
        let _ = fs::remove_file(directory.join(name));
    }
    unseen.drain(..excess_unseen);
    let newest = unseen.last()?;
    Some(Pending {
        path: directory.join(newest),
        names: unseen,
    })
}

/// Record that the user opened or dismissed the notice for these reports.
/// Names of reports that no longer exist are dropped from the marker.
pub(crate) fn acknowledge(config_path: &Path, pending: &Pending) -> std::io::Result<()> {
    let directory = directory(config_path);
    let present: BTreeSet<String> = reports(&directory).into_iter().collect();
    let mut names = shown(&directory);
    names.extend(pending.names.iter().cloned());
    names.retain(|name| present.contains(name));
    let contents: String = names.iter().map(|name| format!("{name}\n")).collect();
    publish(&directory, &directory.join(SHOWN), &contents)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox() -> std::io::Result<(PathBuf, PathBuf, PathBuf)> {
        let root = std::env::temp_dir().join(format!("arcnix-crashes-{}", arcnix_core::new_id()));
        fs::create_dir(&root)?;
        let config = root.join("config.json");
        let directory = directory(&config);
        Ok((root, config, directory))
    }

    fn at(minute: u8) -> time::OffsetDateTime {
        // 2026-01-01 00:00 UTC.
        time::OffsetDateTime::from_unix_timestamp(1_767_225_600 + i64::from(minute) * 60)
            .expect("a valid time")
    }

    #[test]
    fn report_names_are_exact() {
        assert!(is_report_name("crash-20261207-081342-70646-0.txt"));
        for name in [
            "crash-kernel.txt",
            "crash-20261207-081342-70646.txt",
            "crash-2026127-081342-1-0.txt",
            "crash-20261207-081342-1-0.txt.tmp",
            "crash-20261207-081342-1-x.txt",
            "crash-20261207-081342-1-0-1.txt",
        ] {
            assert!(!is_report_name(name), "{name}");
        }
    }

    #[test]
    fn reports_wait_for_acknowledgement() -> std::io::Result<()> {
        let (root, config, directory) = sandbox()?;
        assert_eq!(pending(&config), None);

        let first = write(&directory, "first", at(1), 0)?;
        assert_eq!(fs::read_to_string(&first)?, "first");
        let offered = pending(&config).expect("a new report is offered");
        assert_eq!(offered.path, first);
        // Not seen until the user acts on the notice.
        assert_eq!(pending(&config), Some(offered.clone()));
        acknowledge(&config, &offered)?;
        assert_eq!(pending(&config), None);

        // A later report is offered even when its clock reads earlier.
        let earlier = write(&directory, "earlier", at(0), 0)?;
        assert_eq!(pending(&config).map(|p| p.path), Some(earlier));
        fs::remove_dir_all(root)
    }

    #[test]
    fn retention_keeps_unacknowledged_reports_and_other_files() -> std::io::Result<()> {
        let (root, config, directory) = sandbox()?;
        for minute in 0..RETAINED as u8 + 3 {
            write(&directory, "seen", at(minute), 0)?;
        }
        acknowledge(&config, &pending(&config).expect("reports"))?;
        let unseen = write(&directory, "unseen", at(0), 1)?;
        fs::write(directory.join("crash-kernel.txt"), "kept")?;
        fs::write(directory.join(".crash-left.txt-1-0.tmp"), "partial")?;

        let offered = pending(&config).expect("the new report");
        assert_eq!(offered.path, unseen);
        assert_eq!(reports(&directory).len(), RETAINED + 1);
        assert!(directory.join("crash-kernel.txt").is_file());
        assert!(!directory.join(".crash-left.txt-1-0.tmp").exists());
        fs::remove_dir_all(root)
    }

    #[cfg(unix)]
    #[test]
    fn reports_are_private_and_links_are_replaced() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (root, config, directory) = sandbox()?;
        let report = write(&directory, "private", at(0), 0)?;
        assert_eq!(fs::metadata(&report)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(&directory)?.permissions().mode() & 0o777,
            0o700
        );

        let target = root.join("elsewhere");
        fs::write(&target, "untouched")?;
        std::os::unix::fs::symlink(&target, directory.join(SHOWN))?;
        let offered = pending(&config).expect("a linked marker is ignored");
        acknowledge(&config, &offered)?;
        assert_eq!(fs::read_to_string(&target)?, "untouched");
        assert!(fs::symlink_metadata(directory.join(SHOWN))?.is_file());
        assert_eq!(pending(&config), None);
        fs::remove_dir_all(root)
    }
}
