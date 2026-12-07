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
/// An empty `<report>.seen` file marks a report the user opened or dismissed.
const SEEN_SUFFIX: &str = ".seen";
/// `.<report>.tmp` holds a report until it is completely written.
const TEMPORARY_SUFFIX: &str = ".tmp";
/// Temporary files older than this are left by a write that never finished.
const TEMPORARY_AGE: std::time::Duration = std::time::Duration::from_secs(3600);
/// Acknowledged reports kept; older ones are removed at the next start.
const RETAINED: usize = 10;
/// Reports not yet acknowledged are kept up to this many.
const UNSEEN_LIMIT: usize = 50;
/// Reports from other threads written by one run, so a panic that repeats
/// can't fill the disk. A panic on the main thread is always recorded.
const PER_RUN: u32 = 5;
/// What Rust reports when a panic reaches code that can't unwind, such as a
/// native callback, just before aborting. The earlier report has the cause.
const FOLLOW_UPS: [&str; 2] = [
    "panic in a function that cannot unwind",
    "panic in a destructor during cleanup",
];

/// The reports to offer at this start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pending {
    /// The newest report not yet acknowledged, which the notice opens.
    pub path: PathBuf,
    /// Every report not yet acknowledged; the notice acknowledges them all.
    names: Vec<String>,
}

/// Shared by every configuration in the same folder, like `logs/`.
pub(crate) fn directory(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(DIRECTORY)
}

/// The folder itself, not a link or junction to somewhere else.
fn owned_directory(directory: &Path) -> bool {
    fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.is_dir())
}

/// Sets this run's report names apart from every other run's, including runs
/// on other computers that share a portable configuration.
fn run_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    // RandomState is seeded randomly for each process.
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    );
    format!("{:016x}", hasher.finish())
}

/// Record every panic, then run the previous hook, which prints to standard
/// error as before. Reports are written whatever the log settings: they stay
/// on this computer and are only shared by the user.
pub(crate) fn install(config_path: &Path) {
    static PANICS: AtomicU32 = AtomicU32::new(0);
    let directory = directory(config_path);
    let run = run_id();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        thread_local! {
            /// Whether this thread's last panic was recorded.
            static SAVED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        let sequence = PANICS.fetch_add(1, Ordering::Relaxed);
        let main = std::thread::current().name() == Some("main");
        let follow_up = info
            .payload_as_str()
            .is_some_and(|message| FOLLOW_UPS.contains(&message));
        // A follow-up precedes an abort: it is recorded when the panic that
        // caused it was not, so the run that closed Arcnix always has one.
        let save = if follow_up {
            !SAVED.get()
        } else {
            main || sequence < PER_RUN
        };
        let saved = save && {
            let now = time::OffsetDateTime::now_utc();
            write(&directory, &report(info), now, &run, sequence).is_ok()
        };
        SAVED.set(saved || (follow_up && SAVED.get()));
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
    builder.create(directory)?;
    if owned_directory(directory) {
        Ok(())
    } else {
        Err(std::io::Error::other("The crash report folder is a link"))
    }
}

/// A new file only this account can read on Unix. `create_new` also refuses
/// an existing path, including a link planted in its place. On Windows the
/// file inherits the folder's access list, like `config.json` beside it; the
/// default folder, `%APPDATA%\Arcnix`, belongs to the user.
fn create_private(path: &Path) -> std::io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn temporary_name(report: &str) -> String {
    format!(".{report}{TEMPORARY_SUFFIX}")
}

fn is_temporary_name(name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|name| name.strip_suffix(TEMPORARY_SUFFIX))
        .is_some_and(is_report_name)
}

/// Write the report to a temporary file, then rename it, so a report name
/// only ever holds a complete report.
fn publish(directory: &Path, name: &str, contents: &str) -> std::io::Result<PathBuf> {
    let path = directory.join(name);
    let temporary = directory.join(temporary_name(name));
    let written = create_private(&temporary).and_then(|mut file| {
        file.write_all(contents.as_bytes())?;
        file.sync_all()
    });
    let result = written.and_then(|()| fs::rename(&temporary, &path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map(|()| path)
}

fn write(
    directory: &Path,
    report: &str,
    now: time::OffsetDateTime,
    run: &str,
    sequence: u32,
) -> std::io::Result<PathBuf> {
    create_directory(directory)?;
    let name = format!(
        "{PREFIX}{:04}{:02}{:02}-{:02}{:02}{:02}{:03}-{run}-{sequence}{SUFFIX}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        now.millisecond(),
    );
    publish(directory, &name, report)
}

/// Only names this module writes: crash-YYYYMMDD-HHMMSSmmm-<run>-<n>.txt, where
/// <run> is 16 lowercase hexadecimal digits.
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
    let run = |part: &str| {
        part.len() == 16 && part.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    matches!(
        stem.split('-').collect::<Vec<_>>().as_slice(),
        [date, time, id, sequence]
            if digits(date, 8, 8) && digits(time, 9, 9) && run(id) && digits(sequence, 1, 10)
    )
}

/// The regular files in the folder, by name. A link is not followed or
/// counted: the entry's own type is used.
fn files(directory: &Path) -> Vec<(String, fs::DirEntry)> {
    if !owned_directory(directory) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry)))
        .collect()
}

/// Oldest first: by UTC time to the millisecond, then by the run's sequence
/// as a number, so `10` comes after `4`.
fn sort_key(name: &str) -> (&str, &str, u32, &str) {
    let mut parts = name
        .strip_prefix(PREFIX)
        .and_then(|name| name.strip_suffix(SUFFIX))
        .unwrap_or_default()
        .split('-');
    let (date, time, run) = (
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
    );
    let sequence = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    (date, time, sequence, run)
}

fn seen_name(report: &str) -> String {
    format!("{report}{SEEN_SUFFIX}")
}

/// Remove a file; a file already gone counts as removed.
fn remove(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// The reports not yet acknowledged, with the newest to open. Also removes
/// acknowledged reports beyond the retained ones, the oldest unacknowledged
/// reports beyond their limit, markers whose report is gone, and temporary
/// files an interrupted write left over an hour ago. Only names this module
/// writes are removed. Reading this marks nothing as seen: see [`acknowledge`].
pub(crate) fn pending(config_path: &Path) -> Option<Pending> {
    let directory = directory(config_path);
    let files = files(&directory);
    let names: BTreeSet<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    let mut seen = Vec::new();
    let mut unseen = Vec::new();
    for (name, entry) in &files {
        if is_report_name(name) {
            if names.contains(seen_name(name).as_str()) {
                seen.push(name.clone());
            } else {
                unseen.push(name.clone());
            }
        } else if let Some(report) = name.strip_suffix(SEEN_SUFFIX)
            && is_report_name(report)
            && !names.contains(report)
        {
            remove(&entry.path());
        } else if is_temporary_name(name)
            && entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age > TEMPORARY_AGE))
        {
            // A younger one may be a report another instance is writing.
            remove(&entry.path());
        }
    }
    // The names start with the UTC time; it only picks which report to
    // open, not whether one is offered.
    seen.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));
    unseen.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));
    let excess = seen.len().saturating_sub(RETAINED);
    let excess_unseen = unseen.len().saturating_sub(UNSEEN_LIMIT);
    for name in seen[..excess].iter().chain(&unseen[..excess_unseen]) {
        // A report that can't be removed keeps its marker, so it isn't
        // offered again as new.
        if remove(&directory.join(name)) {
            remove(&directory.join(seen_name(name)));
        }
    }
    unseen.drain(..excess_unseen);
    let newest = unseen.last()?;
    Some(Pending {
        path: directory.join(newest),
        names: unseen,
    })
}

/// The path to open the offered report by, if it can still be opened: a
/// regular file in the crashes folder, which is still not a link or
/// junction, whose contents can be read. On Unix the path is resolved by the
/// file system, where `link/..` leads through the link, so a viewer that
/// removes `..` by itself, as GIO does, opens this same file. Windows
/// resolves `..` by the text alone, for this check and for the shell alike,
/// and the path is kept as it is: a resolved `\\?\` path can be refused by
/// the shell or the viewer.
/// A report that is gone gives `None`; any other failure, such as a report
/// this account can't read, is an error, so the report stays offered.
pub(crate) fn openable(pending: &Pending) -> std::io::Result<Option<PathBuf>> {
    let regular = |path: &Path, directory: bool| match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(if directory {
            metadata.is_dir()
        } else {
            metadata.is_file()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    };
    let Some(directory) = pending.path.parent() else {
        return Ok(None);
    };
    if !(regular(directory, true)? && regular(&pending.path, false)?) {
        return Ok(None);
    }
    // Readable to the end, so a viewer that starts can show it before it
    // counts as seen. Reading, not only opening: a synced file may fetch its
    // contents as they are read, and that can fail.
    let read = fs::File::open(&pending.path)
        .and_then(|mut file| std::io::copy(&mut file, &mut std::io::sink()));
    #[cfg(unix)]
    let resolved = read.and_then(|_| fs::canonicalize(&pending.path));
    #[cfg(not(unix))]
    let resolved = read.map(|_| pending.path.clone());
    match resolved {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Record that the user opened or dismissed the notice for these reports:
/// each gets an empty `<report>.seen` marker of its own, so instances that
/// share the folder never overwrite each other's acknowledgements.
pub(crate) fn acknowledge(config_path: &Path, pending: &Pending) -> std::io::Result<()> {
    let directory = directory(config_path);
    if !owned_directory(&directory) {
        return Err(std::io::Error::other("The crash report folder is a link"));
    }
    let mut result = Ok(());
    for name in &pending.names {
        let marker = directory.join(seen_name(name));
        let created = create_private(&marker).map(drop).or_else(|error| {
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(error);
            }
            if fs::symlink_metadata(&marker)?.is_file() {
                return Ok(());
            }
            // Not a marker this module wrote, such as a link: replace the
            // entry itself, never what it points to. `remove_dir` takes a
            // Windows directory link or junction, or an empty directory,
            // and never removes contents.
            fs::remove_file(&marker).or_else(|_| fs::remove_dir(&marker))?;
            create_private(&marker).map(drop)
        });
        if let Err(error) = created {
            result = Err(error);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUN: &str = "0123456789abcdef";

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

    fn name(path: &Path) -> &str {
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
    }

    #[test]
    fn names_are_exact() {
        assert!(is_report_name(
            "crash-20261207-081342000-0123456789abcdef-0.txt"
        ));
        assert!(is_report_name(&format!(
            "crash-20261207-081342000-{}-0.txt",
            run_id()
        )));
        for name in [
            "crash-kernel.txt",
            "crash-20261207-081342000-0123456789abcdef.txt",
            "crash-2026127-081342000-0123456789abcdef-0.txt",
            "crash-20261207-081342000-70646-0.txt",
            "crash-20261207-081342-0123456789abcdef-0.txt",
            "crash-20261207-081342000-0123456789ABCDEF-0.txt",
            "crash-20261207-081342000-0123456789abcdef-x.txt",
            "crash-20261207-081342000-0123456789abcdef-0-1.txt",
        ] {
            assert!(!is_report_name(name), "{name}");
        }
        assert!(is_temporary_name(
            ".crash-20261207-081342000-0123456789abcdef-0.txt.tmp"
        ));
        for name in [
            ".notes.tmp",
            ".crash-kernel.txt.tmp",
            "crash-20261207-081342000-0123456789abcdef-0.txt.tmp",
        ] {
            assert!(!is_temporary_name(name), "{name}");
        }
    }

    #[test]
    fn newest_is_by_time_then_sequence() -> std::io::Result<()> {
        let (root, config, directory) = sandbox()?;
        for sequence in [4, 10, 9] {
            write(&directory, "same second", at(0), RUN, sequence)?;
        }
        let offered = pending(&config).expect("reports");
        assert!(name(&offered.path).ends_with("-10.txt"));
        let later = at(0) + time::Duration::milliseconds(1);
        let newest = write(
            &directory,
            "a millisecond later",
            later,
            "ffffffffffffffff",
            0,
        )?;
        assert_eq!(pending(&config).map(|p| p.path), Some(newest.clone()));
        #[cfg(unix)]
        let expected = fs::canonicalize(&newest)?;
        #[cfg(not(unix))]
        let expected = newest.clone();
        assert_eq!(
            openable(&pending(&config).expect("reports"))?,
            Some(expected)
        );
        let offered = pending(&config).expect("reports");
        fs::remove_file(&newest)?;
        assert_eq!(openable(&offered)?, None);
        let pending = pending(&config).expect("the rest");
        assert!(name(&pending.path).ends_with("-10.txt"));
        fs::remove_dir_all(root)
    }

    #[test]
    fn reports_wait_for_acknowledgement() -> std::io::Result<()> {
        let (root, config, directory) = sandbox()?;
        assert_eq!(pending(&config), None);

        let first = write(&directory, "first", at(1), RUN, 0)?;
        assert_eq!(fs::read_to_string(&first)?, "first");
        let offered = pending(&config).expect("a new report is offered");
        assert_eq!(offered.path, first);
        // Not seen until the user acts on the notice.
        assert_eq!(pending(&config), Some(offered.clone()));
        acknowledge(&config, &offered)?;
        assert_eq!(pending(&config), None);

        // A later report is offered even when its clock reads earlier.
        let earlier = write(&directory, "earlier", at(0), RUN, 1)?;
        assert_eq!(pending(&config).map(|p| p.path), Some(earlier));
        fs::remove_dir_all(root)
    }

    #[test]
    fn retention_keeps_unacknowledged_reports_and_other_files() -> std::io::Result<()> {
        let (root, config, directory) = sandbox()?;
        for minute in 0..RETAINED as u8 + 3 {
            write(&directory, "seen", at(minute), RUN, 0)?;
        }
        acknowledge(&config, &pending(&config).expect("reports"))?;
        let unseen = write(&directory, "unseen", at(0), RUN, 1)?;
        let report_count = || {
            files(&directory)
                .iter()
                .filter(|(name, _)| is_report_name(name))
                .count()
        };
        let stale = temporary_name("crash-20260101-000000000-1111111111111111-0.txt");
        let fresh = temporary_name("crash-20260101-000000000-2222222222222222-0.txt");
        for name in [&stale, &fresh] {
            fs::write(directory.join(name), "partial")?;
        }
        fs::File::options()
            .write(true)
            .open(directory.join(&stale))?
            .set_modified(std::time::SystemTime::now() - 2 * TEMPORARY_AGE)?;
        let others = [
            "crash-kernel.txt",
            "crash-kernel.txt.seen",
            ".notes.tmp",
            ".crash-kernel.txt.tmp",
        ];
        for name in others {
            fs::write(directory.join(name), "kept")?;
        }
        let orphan = seen_name("crash-20260101-000000000-9999999999999999-0.txt");
        fs::write(directory.join(&orphan), "")?;

        let offered = pending(&config).expect("the new report");
        assert_eq!(offered.path, unseen);
        assert_eq!(report_count(), RETAINED + 1);
        let markers = files(&directory)
            .iter()
            .filter(|(name, _)| name.ends_with(SEEN_SUFFIX) && name != "crash-kernel.txt.seen")
            .count();
        assert_eq!(markers, RETAINED, "markers of removed reports go too");
        for name in others {
            assert!(directory.join(name).is_file(), "{name}");
        }
        assert!(!directory.join(&orphan).exists());
        assert!(!directory.join(&stale).exists());
        assert!(
            directory.join(&fresh).is_file(),
            "may be another instance's write"
        );
        fs::remove_dir_all(root)
    }

    #[cfg(unix)]
    #[test]
    fn a_report_that_cannot_be_removed_keeps_its_marker() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (root, config, directory) = sandbox()?;
        for minute in 0..RETAINED as u8 + 1 {
            write(&directory, "seen", at(minute), RUN, 0)?;
        }
        acknowledge(&config, &pending(&config).expect("reports"))?;
        let oldest = format!("crash-20260101-000000000-{RUN}-0.txt");
        // A read-only folder: nothing in it can be removed, unless this
        // account can override permissions, as root can.
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o500))?;
        if fs::write(directory.join("probe"), "").is_ok() {
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
            return fs::remove_dir_all(root);
        }
        let offered = pending(&config);
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        assert_eq!(offered, None, "the old report is not offered as new");
        assert!(directory.join(&oldest).is_file());
        assert!(directory.join(seen_name(&oldest)).is_file());
        fs::remove_dir_all(root)
    }

    #[cfg(unix)]
    #[test]
    fn reports_are_private_and_links_are_not_followed() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (root, config, directory) = sandbox()?;
        let report = write(&directory, "private", at(0), RUN, 0)?;
        assert_eq!(fs::metadata(&report)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(&directory)?.permissions().mode() & 0o777,
            0o700
        );

        let marker = directory.join(seen_name(name(&report)));
        let target = root.join("elsewhere");
        fs::write(&target, "untouched")?;
        std::os::unix::fs::symlink(&target, &marker)?;
        let offered = pending(&config).expect("a linked marker is not a marker");
        acknowledge(&config, &offered)?;
        assert_eq!(fs::read_to_string(&target)?, "untouched");
        assert!(fs::symlink_metadata(&marker)?.is_file());
        assert_eq!(fs::metadata(&marker)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(pending(&config), None);

        // A report this account can't read stays offered (root can read it).
        let unreadable = write(&directory, "unreadable", at(1), RUN, 1)?;
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))?;
        let offered = pending(&config).expect("the unreadable report");
        if fs::File::open(&unreadable).is_err() {
            assert!(openable(&offered).is_err());
        }
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600))?;
        assert!(openable(&offered)?.is_some());
        // An empty directory in a marker's place is replaced too.
        fs::create_dir(directory.join(seen_name(name(&unreadable))))?;
        acknowledge(&config, &offered)?;
        assert!(fs::symlink_metadata(directory.join(seen_name(name(&unreadable))))?.is_file());
        assert_eq!(pending(&config), None);

        // A crashes folder that links elsewhere is neither read nor written.
        let outside = root.join("outside");
        fs::create_dir(&outside)?;
        for minute in 0..RETAINED as u8 + 2 {
            write(&outside, "outside", at(minute), RUN, 0)?;
        }
        let other = root.join("other");
        fs::create_dir(&other)?;
        let linked_config = other.join("config.json");
        std::os::unix::fs::symlink(&outside, directory_of(&linked_config))?;
        assert_eq!(pending(&linked_config), None);
        assert!(write(&directory_of(&linked_config), "x", at(0), RUN, 1).is_err());
        assert_eq!(fs::read_dir(&outside)?.count(), RETAINED + 2);
        fs::remove_dir_all(root)
    }

    fn directory_of(config: &Path) -> PathBuf {
        directory(config)
    }
}
