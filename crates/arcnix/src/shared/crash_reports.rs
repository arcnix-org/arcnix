//! Local crash reports. A panic writes the message, its location and a
//! backtrace to a file next to the configuration, so a crash that closes
//! Arcnix can still be explained: Windows release builds have no console, and
//! the default hook's message on standard error is otherwise lost.
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

const DIRECTORY: &str = "crashes";
const PREFIX: &str = "crash-";
const SUFFIX: &str = ".txt";
/// Names the newest report the notice has already offered.
const SHOWN: &str = "shown";
/// Reports kept; older ones are removed at the next start.
const RETAINED: usize = 10;

pub(crate) fn directory(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(DIRECTORY)
}

/// Record every panic, then run the previous hook, which prints to standard
/// error as before. Reports are written whatever the log settings: they stay
/// on this computer and are only shared by the user.
pub(crate) fn install(config_path: &Path) {
    let directory = directory(config_path);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = write(&directory, &report(info));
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

fn write(directory: &Path, report: &str) -> std::io::Result<PathBuf> {
    static SEQUENCE: AtomicU32 = AtomicU32::new(0);
    fs::create_dir_all(directory)?;
    let now = time::OffsetDateTime::now_utc();
    let path = directory.join(format!(
        "{PREFIX}{:04}{:02}{:02}-{:02}{:02}{:02}-{}-{}{SUFFIX}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed),
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    file.write_all(report.as_bytes())?;
    file.sync_all()?;
    Ok(path)
}

/// Report files, oldest first. The names start with the UTC time.
fn reports(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut reports: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(PREFIX) && name.ends_with(SUFFIX))
        })
        .collect();
    reports.sort();
    reports
}

/// The newest report not yet offered, if any; it is then marked as offered
/// so each report is announced once. Removes reports beyond the retained ones.
pub(crate) fn take_unseen(config_path: &Path) -> Option<PathBuf> {
    let directory = directory(config_path);
    let mut reports = reports(&directory);
    let excess = reports.len().saturating_sub(RETAINED);
    for old in reports.drain(..excess) {
        let _ = fs::remove_file(old);
    }
    let newest = reports.pop()?;
    let name = newest.file_name()?.to_str()?;
    let marker = directory.join(SHOWN);
    if fs::read_to_string(&marker).is_ok_and(|shown| shown.trim() == name) {
        return None;
    }
    let _ = fs::write(marker, name);
    Some(newest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_are_offered_once_and_bounded() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("arcnix-crashes-{}", arcnix_core::new_id()));
        fs::create_dir(&root)?;
        let config = root.join("config.json");
        let directory = directory(&config);
        assert_eq!(take_unseen(&config), None);

        for index in 0..RETAINED + 2 {
            fs::create_dir_all(&directory)?;
            fs::write(
                directory.join(format!("{PREFIX}20261207-0000{index:02}-1-0{SUFFIX}")),
                "report",
            )?;
        }
        fs::write(directory.join("notes.txt"), "kept")?;
        let newest = directory.join(format!(
            "{PREFIX}20261207-0000{:02}-1-0{SUFFIX}",
            RETAINED + 1
        ));
        assert_eq!(take_unseen(&config), Some(newest));
        assert_eq!(take_unseen(&config), None);
        assert_eq!(reports(&directory).len(), RETAINED);
        assert!(directory.join("notes.txt").is_file());

        let path = write(&directory, "another")?;
        assert_eq!(fs::read_to_string(&path)?, "another");
        assert_eq!(take_unseen(&config), Some(path));
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
