//! Synchronous crash and fatal-error report persistence with Windows error dialog notification.
//!
//! Release builds on Windows use `windows_subsystem = "windows"`, detaching `stderr`.
//! Persisting both panics and fatal startup/shell errors to `crashes/` (and surfacing a
//! native modal dialog on interactive GUI exits) ensures unexpected terminations are
//! never silent.

use std::backtrace::Backtrace;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU8};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::ThreadId;

use arcnix_core::config::model::Language;
use arcnix_core::config::store::ConfigStore;

const MAX_CRASH_REPORTS: usize = 10;
const REPORT_PREFIX: &str = "crash-";
const REPORT_SUFFIX: &str = ".txt";
#[cfg(any(windows, test))]
const SUMMARY_CHAR_LIMIT: usize = 400;

struct CrashReporter {
    main_thread: ThreadId,
    directory: Mutex<PathBuf>,
    #[cfg(windows)]
    dialog_enabled: bool,
    #[cfg(windows)]
    dialog_shown: AtomicBool,
    #[cfg(windows)]
    language: AtomicU8,
    sequence: AtomicU32,
}

static REPORTER: OnceLock<CrashReporter> = OnceLock::new();

#[derive(Clone, Copy)]
enum ReportKind {
    Panic,
    FatalError,
}

impl ReportKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Panic => "panic",
            Self::FatalError => "fatal error",
        }
    }
}

/// Install the process-wide crash reporter and panic hook before spawning threads.
pub(crate) fn install(arguments: &[String]) {
    let initial_dir = initial_crash_directory(arguments);
    #[cfg(windows)]
    let dialog_enabled = dialog_enabled_for(
        arguments,
        std::env::var("ARCNIX_FORCE_CRASH_DIALOG").ok().as_deref(),
        std::env::var("ARCNIX_NO_CRASH_DIALOG").ok().as_deref(),
        std::env::var("CI").ok().as_deref(),
        std::env::var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS")
            .ok()
            .as_deref(),
    );
    let _ = REPORTER.set(CrashReporter {
        main_thread: std::thread::current().id(),
        directory: Mutex::new(initial_dir),
        #[cfg(windows)]
        dialog_enabled,
        #[cfg(windows)]
        dialog_shown: AtomicBool::new(false),
        #[cfg(windows)]
        language: AtomicU8::new(encode_language(default_language())),
        sequence: AtomicU32::new(0),
    });

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        handle_panic(info);
        previous(info);
    }));
}

/// Redirect future crash reports next to the active `config.json`.
pub(crate) fn set_config_path(config_path: &Path) {
    if let Some(reporter) = REPORTER.get()
        && let Ok(mut directory) = reporter.directory.lock()
    {
        *directory = crash_dir_from_config(config_path);
    }
}

/// Align crash popup localization with the loaded user preference.
pub(crate) fn set_language(language: Language) {
    #[cfg(not(windows))]
    let _ = language;
    #[cfg(windows)]
    if let Some(reporter) = REPORTER.get() {
        reporter
            .language
            .store(encode_language(language), Ordering::Relaxed);
    }
}

/// Record a non-panic fatal GUI or startup error, print to `stderr`, and notify the user.
pub(crate) fn report_fatal_error(error: &dyn std::error::Error) {
    let message = format_error_chain(error);
    let backtrace = Backtrace::force_capture();
    let saved = write_current_report(ReportKind::FatalError, None, &message, &backtrace);
    match &saved {
        Some(path) => eprintln!(
            "Arcnix fatal error: {message}\nCrash report saved to: {}",
            path.display()
        ),
        None => eprintln!("Arcnix fatal error: {message}"),
    }
    maybe_show_dialog(&message, saved.as_deref(), true);
}

fn handle_panic(info: &PanicHookInfo<'_>) {
    // Background PDF rendering wraps third-party parsing in `catch_unwind` on the
    // dedicated `pdf-reader` worker thread and surfaces a recoverable UI error.
    if std::thread::current().name() == Some("pdf-reader") {
        return;
    }
    let message = panic_payload_message(info);
    let location = info
        .location()
        .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()));
    let summary = match &location {
        Some(loc) => format!("{message}\n({loc})"),
        None => message.clone(),
    };
    let backtrace = Backtrace::force_capture();
    let saved = write_current_report(ReportKind::Panic, location.as_deref(), &message, &backtrace);
    if let Some(path) = &saved {
        eprintln!("Crash report saved to: {}", path.display());
    }
    let is_main_thread = REPORTER
        .get()
        .is_some_and(|r| std::thread::current().id() == r.main_thread);
    maybe_show_dialog(&summary, saved.as_deref(), is_main_thread);
}

fn write_current_report(
    kind: ReportKind,
    location: Option<&str>,
    message: &str,
    backtrace: &Backtrace,
) -> Option<PathBuf> {
    let (primary_dir, is_main_thread, seq) = match REPORTER.get() {
        Some(reporter) => {
            let dir = reporter
                .directory
                .lock()
                .ok()
                .map(|d| d.clone())
                .unwrap_or_else(fallback_crash_directory);
            let is_main = std::thread::current().id() == reporter.main_thread;
            let seq = reporter.sequence.fetch_add(1, Ordering::Relaxed);
            (dir, is_main, seq)
        }
        None => (fallback_crash_directory(), true, 0),
    };
    let thread = std::thread::current();
    let thread_name = thread.name().unwrap_or("<unnamed>");
    let content = format_report_contents(
        kind,
        thread_name,
        is_main_thread,
        location,
        message,
        &backtrace.to_string(),
    );
    write_report_to_dir(&primary_dir, seq, &content).or_else(|| {
        let fallback = fallback_crash_directory();
        if fallback != primary_dir {
            write_report_to_dir(&fallback, seq, &content)
        } else {
            None
        }
    })
}

fn format_report_contents(
    kind: ReportKind,
    thread_name: &str,
    is_main_thread: bool,
    location: Option<&str>,
    message: &str,
    backtrace: &str,
) -> String {
    let now = time::OffsetDateTime::now_utc();
    let timestamp = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        now.millisecond(),
    );
    let mut out = String::with_capacity(1024 + message.len() + backtrace.len());
    out.push_str("Arcnix Crash Report\n");
    out.push_str(&format!("Version: {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!("Timestamp: {timestamp}\n"));
    out.push_str(&format!(
        "OS: {} ({})\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    out.push_str(&format!("Kind: {}\n", kind.as_str()));
    out.push_str(&format!(
        "Thread: {thread_name} (main_thread={is_main_thread})\n"
    ));
    if let Some(location) = location {
        out.push_str(&format!("Location: {location}\n"));
    }
    out.push_str("\nMessage:\n");
    out.push_str(message);
    if !message.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("\nBacktrace:\n");
    out.push_str(backtrace);
    if !backtrace.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn write_report_to_dir(directory: &Path, sequence: u32, content: &str) -> Option<PathBuf> {
    fs::create_dir_all(directory).ok()?;
    let metadata = fs::symlink_metadata(directory).ok()?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return None;
    }
    let now = time::OffsetDateTime::now_utc();
    let stamp = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}.{:03}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        now.millisecond(),
    );
    let pid = std::process::id();
    let mut written = None;
    for attempt in 0..16u32 {
        let candidate = directory.join(format!(
            "{REPORT_PREFIX}{stamp}-{pid}-{:04}{REPORT_SUFFIX}",
            sequence.saturating_add(attempt)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                if file.write_all(content.as_bytes()).is_ok() {
                    let _ = file.sync_all();
                    written = Some(candidate);
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    if written.is_some() {
        prune_old_reports(directory, MAX_CRASH_REPORTS);
    }
    written
}

fn prune_old_reports(directory: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut reports: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if !file_type.is_file() || file_type.is_symlink() {
                return None;
            }
            let name = entry.file_name().into_string().ok()?;
            if name.starts_with(REPORT_PREFIX) && name.ends_with(REPORT_SUFFIX) {
                Some((name, entry.path()))
            } else {
                None
            }
        })
        .collect();
    if reports.len() <= keep {
        return;
    }
    reports.sort_by(|a, b| a.0.cmp(&b.0));
    let remove_count = reports.len() - keep;
    for (_, path) in reports.into_iter().take(remove_count) {
        let _ = fs::remove_file(path);
    }
}

fn initial_crash_directory(arguments: &[String]) -> PathBuf {
    let mut iter = arguments.iter();
    while let Some(arg) = iter.next() {
        if arg == "--config"
            && let Some(path) = iter.next()
            && !path.is_empty()
        {
            return crash_dir_from_config(Path::new(path));
        }
    }
    ConfigStore::default_location()
        .ok()
        .map(|store| crash_dir_from_config(store.path()))
        .unwrap_or_else(fallback_crash_directory)
}

fn crash_dir_from_config(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("crashes")
}

fn fallback_crash_directory() -> PathBuf {
    std::env::temp_dir().join("arcnix-crashes")
}

#[cfg(any(windows, test))]
fn dialog_enabled_for(
    arguments: &[String],
    force_env: Option<&str>,
    disable_env: Option<&str>,
    ci_env: Option<&str>,
    webview_args_env: Option<&str>,
) -> bool {
    if disable_env == Some("1") {
        return false;
    }
    if arguments.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--apply-update" | "--update-health" | "--version" | "--help"
        )
    }) {
        return false;
    }
    if force_env == Some("1") {
        return true;
    }
    if ci_env.is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")) {
        return false;
    }
    if webview_args_env.is_some_and(|args| args.contains("--remote-debugging-port")) {
        return false;
    }
    true
}

fn panic_payload_message(info: &PanicHookInfo<'_>) -> String {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "Unexpected panic payload".to_owned()
    }
}

fn format_error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut current = error.source();
    while let Some(cause) = current {
        let cause_text = cause.to_string();
        if !cause_text.is_empty() && !text.contains(&cause_text) {
            text.push_str("\nCaused by: ");
            text.push_str(&cause_text);
        }
        current = cause.source();
    }
    text
}

#[cfg(windows)]
fn encode_language(language: Language) -> u8 {
    match language {
        Language::English => 0,
        Language::SimplifiedChinese => 1,
    }
}

#[cfg(windows)]
fn decode_language(code: u8) -> Language {
    match code {
        1 => Language::SimplifiedChinese,
        _ => Language::English,
    }
}

#[cfg(windows)]
fn default_language() -> Language {
    let mut name = [0u16; 85];
    let len = unsafe { windows::Win32::Globalization::GetUserDefaultLocaleName(&mut name) };
    if len > 1
        && let Ok(locale) = String::from_utf16(&name[..len as usize - 1])
        && locale.to_ascii_lowercase().starts_with("zh")
    {
        return Language::SimplifiedChinese;
    }
    Language::English
}

#[cfg(any(windows, test))]
fn format_dialog_text(
    language: Language,
    summary: &str,
    report_path: Option<&Path>,
) -> (String, String) {
    let clipped = truncate_chars(summary.trim(), SUMMARY_CHAR_LIMIT);
    match language {
        Language::SimplifiedChinese => {
            let title = "Arcnix 异常退出".to_owned();
            let body = match report_path {
                Some(path) => format!(
                    "Arcnix 遇到致命错误并即将退出。\n\n错误摘要：\n{clipped}\n\n崩溃日志已保存至：\n{}\n（按 Ctrl+C 可复制本提示信息）",
                    path.display()
                ),
                None => format!("Arcnix 遇到致命错误并即将退出。\n\n错误摘要：\n{clipped}"),
            };
            (title, body)
        }
        Language::English => {
            let title = "Arcnix Unexpected Error".to_owned();
            let body = match report_path {
                Some(path) => format!(
                    "Arcnix encountered a fatal error and needs to close.\n\nError:\n{clipped}\n\nCrash report saved to:\n{}\n(Press Ctrl+C to copy this message)",
                    path.display()
                ),
                None => {
                    format!(
                        "Arcnix encountered a fatal error and needs to close.\n\nError:\n{clipped}"
                    )
                }
            };
            (title, body)
        }
    }
}

#[cfg(any(windows, test))]
fn truncate_chars(input: &str, max_chars: usize) -> String {
    let mut chars = input.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else if prefix.is_empty() {
        "<unknown error>".to_owned()
    } else {
        prefix
    }
}

fn maybe_show_dialog(summary: &str, report_path: Option<&Path>, eligible_thread: bool) {
    #[cfg(not(windows))]
    {
        let _ = (summary, report_path, eligible_thread);
    }
    #[cfg(windows)]
    {
        if !eligible_thread {
            return;
        }
        let Some(reporter) = REPORTER.get() else {
            return;
        };
        if !reporter.dialog_enabled || reporter.dialog_shown.swap(true, Ordering::SeqCst) {
            return;
        }
        let language = decode_language(reporter.language.load(Ordering::Relaxed));
        let (title, body) = format_dialog_text(language, summary, report_path);
        show_windows_error_dialog(title, body);
    }
}

/// Display a native Win32 error box on a freshly spawned OS thread.
///
/// Running `MessageBoxW` on the UI thread pumps that thread's Win32 message queue,
/// which can re-enter `WndProc` or WebView2 COM callbacks while UI state is torn down.
/// Blocking the main thread on `JoinHandle::join()` waits for user acknowledgement
/// without pumping the main thread's message queue.
#[cfg(windows)]
fn show_windows_error_dialog(title: String, body: String) {
    use windows::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TASKMODAL, MessageBoxW,
    };
    use windows::core::PCWSTR;

    let to_wide = |text: &str| -> Vec<u16> {
        text.chars()
            .map(|ch| if ch == '\0' { '\u{FFFD}' } else { ch })
            .collect::<String>()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    };

    let show = move || {
        let title_wide = to_wide(&title);
        let body_wide = to_wide(&body);
        // SAFETY: Both buffers are NUL-terminated UTF-16 alive for the duration of the call,
        // and owner HWND is None on a dedicated non-UI thread.
        unsafe {
            let _ = MessageBoxW(
                None,
                PCWSTR(body_wide.as_ptr()),
                PCWSTR(title_wide.as_ptr()),
                MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TASKMODAL,
            );
        }
    };

    if let Ok(handle) = std::thread::Builder::new()
        .name("arcnix-crash-dialog".into())
        .spawn(show)
    {
        let _ = handle.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempCleanup(PathBuf);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn writes_crash_reports_and_prunes_only_owned_files_beyond_ten() {
        let root = std::env::temp_dir().join(format!(
            "arcnix-crash-test-{}",
            arcnix_core::config::model::new_id()
        ));
        fs::create_dir_all(&root).unwrap();
        let _cleanup = TempCleanup(root.clone());

        fs::write(root.join("keep.txt"), "unrelated").unwrap();

        let mut paths = Vec::new();
        for seq in 0..13u32 {
            let content = format_report_contents(
                ReportKind::FatalError,
                "main",
                true,
                Some("crates/arcnix/src/main.rs:2838:5"),
                &format!("renderer fault #{seq}"),
                "disabled backtrace",
            );
            let path = write_report_to_dir(&root, seq, &content).expect("report written");
            paths.push(path);
        }

        assert_eq!(
            fs::read_to_string(root.join("keep.txt")).unwrap(),
            "unrelated"
        );
        let remaining: Vec<String> = fs::read_dir(&root)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().into_string().unwrap())
            .filter(|name| name.starts_with(REPORT_PREFIX) && name.ends_with(REPORT_SUFFIX))
            .collect();
        assert_eq!(remaining.len(), MAX_CRASH_REPORTS);
        for old in &paths[..3] {
            assert!(!old.exists(), "expected old report {:?} to be pruned", old);
        }
        for recent in &paths[3..] {
            assert!(
                recent.is_file(),
                "expected recent report {:?} to remain",
                recent
            );
        }
        let latest = fs::read_to_string(paths.last().unwrap()).unwrap();
        assert!(latest.contains("Arcnix Crash Report"));
        assert!(latest.contains("Kind: fatal error"));
        assert!(latest.contains("renderer fault #12"));
    }

    #[test]
    fn suppresses_modal_dialog_in_updater_cli_and_automated_harnesses() {
        let args = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

        assert!(dialog_enabled_for(&args(&[]), None, None, None, None));
        assert!(dialog_enabled_for(
            &args(&["--config", "C:\\portable\\config.json"]),
            None,
            None,
            None,
            Some("--disable-features=EyeDropper")
        ));

        // Updater & CLI flags must never block on a modal dialog.
        assert!(!dialog_enabled_for(
            &args(&["--apply-update", "plan.json"]),
            Some("1"),
            None,
            None,
            None
        ));
        assert!(!dialog_enabled_for(
            &args(&["--update-health", "startup.ok"]),
            Some("1"),
            None,
            None,
            None
        ));
        assert!(!dialog_enabled_for(
            &args(&["--version"]),
            None,
            None,
            None,
            None
        ));
        assert!(!dialog_enabled_for(
            &args(&["--help"]),
            None,
            None,
            None,
            None
        ));

        // Explicit opt-out, CI, and Playwright CDP sessions suppress the dialog.
        assert!(!dialog_enabled_for(&args(&[]), None, Some("1"), None, None));
        assert!(!dialog_enabled_for(
            &args(&[]),
            None,
            None,
            Some("true"),
            None
        ));
        assert!(!dialog_enabled_for(
            &args(&[]),
            None,
            None,
            None,
            Some("--remote-debugging-port=9222")
        ));
        // Force env overrides CI/CDP suppression for manual verification.
        assert!(dialog_enabled_for(
            &args(&[]),
            Some("1"),
            None,
            Some("true"),
            Some("--remote-debugging-port=9222")
        ));
    }

    #[test]
    fn formats_localized_dialog_messages_with_path_and_truncation() {
        let long_error = "x".repeat(SUMMARY_CHAR_LIMIT + 50);
        let report = Path::new(r"C:\Users\alice\AppData\Roaming\Arcnix\crashes\crash-1.txt");

        let (zh_title, zh_body) =
            format_dialog_text(Language::SimplifiedChinese, &long_error, Some(report));
        assert_eq!(zh_title, "Arcnix 异常退出");
        assert!(zh_body.contains("崩溃日志已保存至："));
        assert!(zh_body.contains(&report.display().to_string()));
        assert!(zh_body.contains('…'));

        let (en_title, en_body) =
            format_dialog_text(Language::English, "WebView2 init failed", None);
        assert_eq!(en_title, "Arcnix Unexpected Error");
        assert!(en_body.contains("WebView2 init failed"));
        assert!(!en_body.contains("Crash report saved to:"));
    }
}
