//! Runs one approved command on this Mac (Octos M3b, step 4), as `server_runs` does on a
//! server, with the same approval and journal. WSL has none of this.
//!
//! **What holds.**
//! - The shell is started first and waits for one line. The command exists here only after
//!   [`Run::submit`] returned it, which revalidates everything and writes the journal. A shell that
//!   does not start is a command that did not run.
//! - It runs once, in a session of its own without a terminal, with no input, in the person's home
//!   folder. Its environment is made here (`environment`): nothing of Arcnix's own reaches it.
//! - Arcnix is its parent, so the system says how it ended; nothing it prints can.
//! - When it ended, was stopped or ran out of time, everything still in its process group is ended.
//!   Stopped or out of time, its outcome is unknown.
//! - One command runs at a time.
//! - None is offered or runs while the desktop is open in Read-only mode: it is not registered, and
//!   the opener has nothing to run it with ([`super::locals::Local::takes_commands`]).
//! - Nothing runs as administrator: [`asks_administrator`] refuses the ways a command line asks for
//!   it by name, before its card. That is no proof, so the card says what to refuse.
//! - Every provider key this Arcnix started the copilot with is taken out of the output before
//!   anyone sees it.
//! - Afterwards [`protected`] says whether something else changed Arcnix's own data. If so, no
//!   further command runs, and the supervisor stops the copilot until the person restarts it. That
//!   is kept in a file, so that closing Arcnix does not end it either.
//! - When Arcnix quits, nothing new runs, and the command that runs is stopped like one the person
//!   stops (`LocalCommands::end_with_this_process`). The journal then has no end for it, which the
//!   next start reads as unknown. Nothing runs it again.
//!
//! **What does not.** There is no sandbox (owner decision, 2026-12-23): a command can reach
//! whatever the person's account and Arcnix's own macOS permissions can, saved keys and Arcnix's
//! data included. The card says so. A program that detaches itself into a session of its own
//! outlives the command, and a key printed in another form is not recognized. If Arcnix crashes or
//! is ended by a signal, a command that runs goes on, and what it changes is not noticed.
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

#[cfg(target_os = "macos")]
use super::args::Args;
use super::executor::{Kind, Output, Run, RunEnd};
use super::protected::{self, Data, Watch};
use crate::config::store::replace_document;

/// Whether commands run on this computer at all.
pub const SUPPORTED: bool = cfg!(target_os = "macos");

/// A read's error when a command asks to become administrator, answered as
/// [`Kind::NoAdministrator`].
pub const NO_ADMINISTRATOR: &str = "Nothing runs as administrator on this computer.";

/// A read's error when a command asks to run where none does, answered as
/// [`Kind::NotPermitted`].
pub const NO_COMMANDS: &str = "No command runs here.";

/// What running commands on this computer needs. One for the whole app: it is shared by the opener
/// of the desktop shown and the supervisor, which outlives none of the commands.
#[derive(Default)]
pub struct LocalCommands {
    running: AtomicBool,
    /// Arcnix quits: nothing new runs, and what runs is stopped. It never goes back.
    closing: AtomicBool,
    /// Every provider key the copilot was started with since Arcnix started.
    keys: Mutex<Vec<Zeroizing<String>>>,
    watch: Mutex<Option<Arc<Watch>>>,
    changed: Mutex<Vec<Data>>,
    /// Where `changed` is kept until the person acknowledges it.
    kept: Mutex<Option<PathBuf>>,
}

/// How long quitting Arcnix waits for the command it stops: longer than one that ignores being
/// asked to stop takes to be killed, and its output to be read.
#[cfg(target_os = "macos")]
const QUIT: Duration = Duration::from_secs(5);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Ends the one run there is.
struct Running<'a>(&'a AtomicBool);
impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl LocalCommands {
    /// Runs nothing until it is known what to watch.
    pub fn watch(&self, watch: Watch) {
        *lock(&self.watch) = Some(Arc::new(watch));
    }

    /// Keeps [`Self::alarm`] at `path`, and raises again what an earlier process left there. What
    /// cannot be read counts as an alarm.
    pub fn keep_alarm(&self, path: PathBuf) {
        let left = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .ok()
                .filter(|left: &Vec<Data>| !left.is_empty())
                .unwrap_or_else(|| vec![Data::Unrecorded]),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(_) => vec![Data::Unrecorded],
        };
        *lock(&self.kept) = Some(path);
        let mut changed = lock(&self.changed);
        for data in left {
            if !changed.contains(&data) {
                changed.push(data);
            }
        }
    }

    /// The copilot starts with `key`: no output shows it from now on.
    pub fn keep_out(&self, key: &str) {
        let mut keys = lock(&self.keys);
        if !key.is_empty() && !keys.iter().any(|known| known.as_str() == key) {
            keys.push(Zeroizing::new(key.to_owned()));
        }
    }

    /// Why the copilot must not go on: something else changed Arcnix's data during a command.
    pub fn alarm(&self) -> Option<String> {
        let changed = lock(&self.changed);
        (!changed.is_empty()).then(|| protected::stopped(&changed))
    }

    /// Something else changed `data`. If that cannot be kept in the file, it still holds here.
    pub(super) fn raise(&self, data: Vec<Data>) {
        if data.is_empty() {
            return;
        }
        let mut changed = lock(&self.changed);
        changed.extend(data);
        if let (Some(path), Ok(bytes)) = (&*lock(&self.kept), serde_json::to_vec(&*changed)) {
            let _ = replace_document(path, &bytes);
        }
    }

    /// The person was shown `seen` and restarts the copilot. That ends [`Self::alarm`] only if it
    /// is what they saw: one that came up meanwhile is shown to them first.
    pub fn acknowledge(&self, seen: &str) {
        let mut changed = lock(&self.changed);
        if changed.is_empty() || protected::stopped(&changed) != seen {
            return;
        }
        changed.clear();
        if let Some(path) = &*lock(&self.kept) {
            // Left in place, it stops the copilot again after the next start of Arcnix.
            let _ = std::fs::remove_file(path);
        }
    }

    /// Runs nothing new from now on, stops the command that runs, and waits for at most `limit`
    /// until it and its group ended. Returns whether they did.
    pub fn shut_down(&self, limit: Duration) -> bool {
        // A run says that it runs before it looks at this, so none slips through between the two.
        self.closing.store(true, Ordering::SeqCst);
        let until = Instant::now() + limit;
        while self.running.load(Ordering::SeqCst) {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// Has this process call [`Self::shut_down`] whenever it exits by itself: quitting from the
    /// menu, the Dock or by logging out, closing the window, and the exit for an update all end in
    /// `exit`. The first commands given are the ones; there is one set for the whole app.
    #[cfg(target_os = "macos")]
    pub fn end_with_this_process(self: &Arc<Self>) {
        static COMMANDS: std::sync::OnceLock<Arc<LocalCommands>> = std::sync::OnceLock::new();
        extern "C" fn quit() {
            if let Some(commands) = COMMANDS.get() {
                commands.shut_down(QUIT);
            }
        }
        if COMMANDS.set(Arc::clone(self)).is_ok() {
            // SAFETY: `quit` does not unwind, and what it uses lives as long as the process.
            unsafe { libc::atexit(quit) };
        }
    }

    /// Runs `run` with `execute`, which gets a shell ready, submits and waits.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code, reason = "macOS only"))]
    fn guarded(
        &self,
        run: &Run<'_>,
        execute: impl FnOnce() -> (RunEnd, Output),
    ) -> (RunEnd, Output) {
        let refused = |kind| (RunEnd::Refused(kind), Output::default());
        if run.administrator() || run.root() != Some(false) {
            return refused(Kind::NoAdministrator);
        }
        if run.edits().is_some() || self.alarm().is_some() {
            return refused(Kind::NotRun);
        }
        if self.running.swap(true, Ordering::SeqCst) {
            return refused(Kind::Busy);
        }
        let _running = Running(&self.running);
        let Some(watch) = lock(&self.watch).clone() else {
            return refused(Kind::NotRun);
        };
        let before = watch.before();
        let (end, mut output) = execute();
        for key in lock(&self.keys).iter() {
            output.redact(key);
        }
        // What did not run changed nothing.
        if !matches!(end, RunEnd::Refused(_)) {
            self.raise(watch.changed(&before));
        }
        (end, output)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn run(&self, run: &Run<'_>, uid: u32) -> (RunEnd, Output) {
        self.guarded(run, || mac::run(run, uid, &self.closing))
    }
}

/// The account a command would run as, or that it asks for what none gets here.
#[cfg(target_os = "macos")]
pub(super) fn account(args: &Args, uid: u32) -> Result<serde_json::Value, String> {
    match args {
        Args::Run {
            command,
            administrator,
            ..
        } if *administrator || asks_administrator(command) => Err(NO_ADMINISTRATOR.into()),
        _ => Ok(serde_json::json!({ "euid": uid })),
    }
}

/// Programs that run something as another user.
const ELEVATING: [&str; 3] = ["sudo", "doas", "su"];

/// Whether `command` names one of the ways to run something as administrator: `sudo` and `doas`
/// anywhere as a word, `su` where a command begins, and AppleScript's own. It reads words, not
/// what the shell makes of them, so it misses what is put together or hidden in a script.
pub fn asks_administrator(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    if lower.contains("administrator privileges") {
        return true;
    }
    let name = |word: &str| -> String {
        let bare: String = word
            .chars()
            .filter(|c| !matches!(c, '"' | '\'' | '\\'))
            .collect();
        bare.rsplit('/').next().unwrap_or_default().to_owned()
    };
    let starts = |c: char| matches!(c, ';' | '|' | '&' | '(' | ')' | '{' | '}' | '`');
    lower.split(starts).any(|part| {
        let mut words = part.split_whitespace().map(name);
        // Whatever may come before the command itself.
        let first = words.clone().find(|word| {
            !word.contains('=')
                && ![
                    "env", "exec", "command", "nohup", "time", "then", "do", "else", "if", "!",
                ]
                .contains(&word.as_str())
        });
        first.is_some_and(|first| ELEVATING.contains(&first.as_str()))
            || words.any(|word| ELEVATING[..2].contains(&word.as_str()))
    })
}

/// The shell that takes the command: it reads one whole line, closes its input and becomes the
/// shell that runs it, so there is one process to wait for.
#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::OsString;
    use std::io::{ErrorKind, Read, Write};
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use super::super::executor::{Doubt, Kind, Output, Run, RunEnd};
    use super::super::journal::Finish;
    use super::super::locals::user;

    const TAKES_A_LINE: &str =
        r#"IFS= read -r line || exit 125; exec </dev/null; exec /bin/zsh -f -c "$line""#;
    /// How long a stopped command may tidy up before it is killed.
    const TIDY: Duration = Duration::from_secs(2);
    /// How long output is still read after the command and its group ended: something that detached
    /// itself may hold it open.
    const DRAIN: Duration = Duration::from_secs(1);
    const STEP: Duration = Duration::from_millis(50);

    /// What the command finds in its environment, all of it.
    fn environment(uid: u32) -> Option<Vec<(&'static str, OsString)>> {
        let (account, home) = user(uid)?;
        let temporary = std::env::var_os("TMPDIR").unwrap_or_else(|| "/tmp".into());
        Some(vec![
            ("HOME", home.into()),
            ("USER", account.clone().into()),
            ("LOGNAME", account.into()),
            ("SHELL", "/bin/zsh".into()),
            ("LANG", "en_US.UTF-8".into()),
            ("TERM", "dumb".into()),
            ("TMPDIR", temporary),
            (
                "PATH",
                "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin"
                    .into(),
            ),
        ])
    }

    fn shell(uid: u32) -> Option<Child> {
        let environment = environment(uid)?;
        let home = environment[0].1.clone();
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", TAKES_A_LINE, "arcnix-copilot-run"])
            .env_clear()
            .envs(environment)
            .current_dir(home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // A session of its own: no terminal to ask for a password on, also when Arcnix was started
        // from one, and a process group that is the command's alone.
        // SAFETY: `setsid` is async-signal-safe and touches no memory of this process.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.spawn().ok()
    }

    /// Whether the child ended, without reaping it: until then its id, and so its group's, stays
    /// its own.
    fn ended(child: &Child) -> bool {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: `info` outlives the call, which fills it in or leaves it zeroed.
        let (result, info) = unsafe {
            let result = libc::waitid(
                libc::P_PID,
                child.id(),
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            );
            (result, info.assume_init())
        };
        result == 0 && info.si_pid != 0
    }

    fn signal(child: &Child, signal: i32) {
        if let Ok(group) = i32::try_from(child.id()) {
            // SAFETY: no memory is involved. The child is not reaped yet, so the group is its own.
            unsafe { libc::killpg(group, signal) };
        }
    }

    /// A stream that never blocks, until its end.
    struct Stream<R>(Option<R>);
    impl<R: Read + AsRawFd> Stream<R> {
        fn new(pipe: Option<R>) -> Self {
            Self(pipe.filter(|pipe| {
                let fd = pipe.as_raw_fd();
                // SAFETY: `fd` is open for as long as `pipe` lives.
                unsafe {
                    let flags = libc::fcntl(fd, libc::F_GETFL);
                    flags != -1 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) != -1
                }
            }))
        }
        fn fd(&self) -> RawFd {
            self.0.as_ref().map_or(-1, AsRawFd::as_raw_fd)
        }
        /// Takes what is there now, at most a few pipes full.
        fn take(&mut self, mut keep: impl FnMut(&[u8])) {
            let mut buffer = [0; 16 * 1024];
            for _ in 0..16 {
                let Some(pipe) = &mut self.0 else { return };
                match pipe.read(&mut buffer) {
                    Ok(0) => self.0 = None,
                    Ok(read) => keep(&buffer[..read]),
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) if error.kind() == ErrorKind::WouldBlock => return,
                    Err(_) => self.0 = None,
                }
            }
        }
    }

    /// Waits until one of the streams has something, or for [`STEP`].
    fn wait(streams: [RawFd; 2]) {
        let mut asked = streams.map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        // SAFETY: `asked` holds the two entries named. Negative ones are left out, and with none
        // left the call just takes its time.
        unsafe { libc::poll(asked.as_mut_ptr(), 2, STEP.as_millis() as i32) };
    }

    /// `closing` is set when Arcnix quits.
    pub(super) fn run(run: &Run<'_>, uid: u32, closing: &AtomicBool) -> (RunEnd, Output) {
        let mut output = Output::default();
        let refused = |kind| (RunEnd::Refused(kind), Output::default());
        // SAFETY: neither call can fail or touches memory.
        if unsafe { libc::getuid() != uid || libc::geteuid() != uid } || uid == 0 {
            return refused(Kind::NoAdministrator);
        }
        let Some(mut child) = shell(uid) else {
            return refused(Kind::NotRun);
        };
        let closes = || closing.load(Ordering::SeqCst);
        let submitted = if closes() {
            Err(Kind::NotRun)
        } else {
            run.submit()
        };
        let line = match submitted {
            Ok(submission) => submission.into_line(),
            Err(kind) => {
                // It waits for a line, and has run nothing.
                signal(&child, libc::SIGKILL);
                let _ = child.wait();
                return refused(kind);
            }
        };
        let began = Instant::now();
        let mut input = child.stdin.take();
        let written = line.zip(input.as_mut()).is_some_and(|(line, input)| {
            let line = zeroize::Zeroizing::new(format!("{line}\n"));
            input.write_all(line.as_bytes()).is_ok()
        });
        drop(input);
        if written {
            run.started();
        }
        let mut stdout = Stream::new(child.stdout.take());
        let mut stderr = Stream::new(child.stderr.take());
        let mut doubt = (!written).then_some(Doubt::NoReport);
        // When a stopped command is killed.
        let mut kill = None;
        let over = loop {
            wait([stdout.fd(), stderr.fd()]);
            stdout.take(|bytes| output.stdout(bytes));
            stderr.take(|bytes| output.stderr(bytes));
            // An end seen is an end, whatever was asked for since.
            if ended(&child) {
                break Instant::now();
            }
            if doubt.is_none() {
                if run.cancelled() || closes() {
                    doubt = Some(Doubt::Stopped);
                } else if began.elapsed() >= run.timeout() {
                    doubt = Some(Doubt::TimedOut);
                }
            }
            match (doubt, kill) {
                (Some(_), None) => {
                    signal(&child, libc::SIGTERM);
                    kill = Some(Instant::now() + TIDY);
                }
                (_, Some(at)) if Instant::now() >= at => signal(&child, libc::SIGKILL),
                _ => {}
            }
        };
        // Whatever it left running in its group ends with it.
        signal(&child, libc::SIGKILL);
        let status = child.wait();
        while (stdout.fd() != -1 || stderr.fd() != -1) && over.elapsed() < DRAIN {
            wait([stdout.fd(), stderr.fd()]);
            stdout.take(|bytes| output.stdout(bytes));
            stderr.take(|bytes| output.stderr(bytes));
        }
        let code = status
            .ok()
            .and_then(|status| status.code().or_else(|| status.signal().map(|s| 128 + s)));
        let end = match (doubt, code) {
            (Some(doubt), _) => RunEnd::Unknown(doubt),
            (None, None) => RunEnd::Unknown(Doubt::NoReport),
            (None, Some(exit_code)) => {
                let (stdout_bytes, stderr_bytes) = output.sizes();
                RunEnd::Finished(Finish {
                    exit_code,
                    duration_ms: u64::try_from(over.duration_since(began).as_millis())
                        .unwrap_or(u64::MAX),
                    stdout_bytes,
                    stderr_bytes,
                    complete: stdout.fd() == -1 && stderr.fd() == -1,
                })
            }
        };
        (end, output)
    }
}

#[cfg(test)]
mod tests;
