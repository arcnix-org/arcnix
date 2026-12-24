//! The copilot's reads of a local place (Octos M3b), through the same [`Connect`] seam and
//! [`super::server_reads::ServerReads`] host as a server's: bound to one identity and one opening
//! of its workspace, and answered by nothing once that ended.
//!
//! An opener is made by the desktop when the workspace opens. It holds no secret: Arcnix signs in
//! to nothing here. It saves no edit, whatever is asked of it, and runs a command only on this Mac
//! and only once it was given [`LocalCommands`]: all else keeps the refusals [`Connect`] gives by
//! default.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use serde_json::Value;

use super::args::Args;
use super::executor::{Fetch, Identity};
#[cfg(target_os = "macos")]
use super::executor::{Kind, Output, Run, RunEnd};
use super::local_files::Guard;
use super::local_runs::LocalCommands;
use super::locals::{Local, Site};
use super::server_reads::{Connect, Interrupt};

/// The copilot's way to one local place, for one opening of its workspace.
pub struct LocalOpener {
    target: String,
    local: Local,
    generation: u64,
    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "reads files on macOS only")
    )]
    guard: Arc<Guard>,
    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "runs commands on macOS only")
    )]
    commands: Option<Arc<LocalCommands>>,
}

impl LocalOpener {
    /// For the workspace of `target`, which found `local` when it opened at `generation`. `guard`
    /// says which files are never read there.
    pub fn new(target: &str, local: Local, generation: u64, guard: Arc<Guard>) -> Self {
        Self {
            target: target.to_owned(),
            local,
            generation,
            guard,
            commands: None,
        }
    }

    /// Lets it run approved commands, if its place takes any: a distribution never does, and this
    /// computer only while its desktop is open in Read-write mode.
    #[must_use]
    pub fn with_commands(mut self, commands: Option<Arc<LocalCommands>>) -> Self {
        self.commands = commands.filter(|_| self.local.takes_commands());
        self
    }
}

/// One conversation's reads. Nothing stays open between them: only whether they are still wanted.
#[derive(Default)]
pub struct LocalSession {
    stopped: Arc<AtomicBool>,
}

impl Connect for LocalOpener {
    type Session = LocalSession;

    fn identity(&self) -> Identity {
        Identity {
            server: self.target.clone(),
            account: self.local.account.clone(),
            ssh_generation: Some(self.generation),
            authenticated: Some(self.local.identity(&self.target)),
        }
    }

    /// The interrupt ends the read that runs, and every later one of the session.
    fn open(&self) -> Result<(LocalSession, Interrupt)> {
        let session = LocalSession::default();
        let stopped = Arc::clone(&session.stopped);
        Ok((
            session,
            Box::new(move || stopped.store(true, Ordering::Release)),
        ))
    }

    fn read(&self, session: &mut LocalSession, read: &Fetch<'_>) -> Result<Value, String> {
        let active =
            || !session.stopped.load(Ordering::Acquire) && !read.cancel.load(Ordering::Acquire);
        if !active() {
            return Err("The read is no longer wanted.".into());
        }
        match self.local.site {
            // Asked before a command's card: whether it may have one at all.
            _ if self.commands.is_none() && matches!(read.args, Args::Run { .. }) => {
                Err(super::local_runs::NO_COMMANDS.into())
            }
            #[cfg(target_os = "macos")]
            Site::Computer if matches!(read.args, Args::Run { .. }) => {
                super::local_runs::account(read.args, self.local.uid())
            }
            #[cfg(target_os = "macos")]
            Site::Computer => computer::read(&self.guard, read, &active),
            #[cfg(not(target_os = "macos"))]
            Site::Computer => Err(NOT_HERE.into()),
            #[cfg(windows)]
            Site::Wsl(ref name) => {
                // Asked first: a command would start a stopped distribution.
                if !self.local.runs() {
                    return Err("This WSL distribution does not run any more.".into());
                }
                let target = crate::connection::local_desktop::Target::Wsl(name.clone());
                super::distribution::read(
                    &|script, args, input| target.read_script(script, args, input, &active),
                    self.local.uid(),
                    &self.guard,
                    read,
                )
            }
            #[cfg(not(windows))]
            Site::Wsl(_) => Err(NOT_HERE.into()),
        }
    }

    #[cfg(target_os = "macos")]
    fn run(&self, _: &mut LocalSession, run: &Run<'_>) -> (RunEnd, Output) {
        match &self.commands {
            Some(commands) => commands.run(run, self.local.uid()),
            None => (RunEnd::Refused(Kind::NotRun), Output::default()),
        }
    }

    fn secrets(&self) -> Vec<String> {
        Vec::new()
    }

    /// A distribution can stop, or be installed again, without anyone telling Arcnix.
    fn asks_again(&self) -> bool {
        matches!(self.local.site, Site::Wsl(_))
    }

    fn still_there(&self) -> bool {
        self.local.runs()
    }

    fn alive(&self, session: &mut LocalSession) -> bool {
        !session.stopped.load(Ordering::Acquire)
    }
}

const NOT_HERE: &str = "This tool does not read this place.";

#[cfg(target_os = "macos")]
mod computer {
    use super::super::args::Args;
    use super::super::server_tools::{self, Unsent};
    use super::super::{local_files, names};
    use super::*;
    use crate::connection::host::HostOs;
    use crate::connection::local_desktop::Target;
    use crate::observability::{darwin_host, native_logs, processes};

    /// One tool's read of this Mac, in the form a server's has.
    pub(super) fn read(
        guard: &Guard,
        read: &Fetch<'_>,
        active: &dyn Fn() -> bool,
    ) -> Result<Value, String> {
        let failed = |error: anyhow::Error| format!("{error:#}");
        let script = |script: &str, operation: &str| -> Result<String, String> {
            let output = Target::Native
                .read_script(script, &[operation], &[], active)
                .map_err(failed)?;
            Ok(String::from_utf8_lossy(&output).into_owned())
        };
        match read.args {
            Args::Disks => {
                let output = script(darwin_host::DISKS, "disks")?;
                let mut found = darwin_host::parse_disks(&output).map_err(failed)?;
                // A Mac's folders are on the volumes that share a partition: say which.
                for partition in found.disks.iter_mut().flat_map(|disk| &mut disk.partitions) {
                    let targets = partition.volumes.iter().map(|volume| &volume.target);
                    partition
                        .mounts
                        .extend(targets.filter(|target| !target.is_empty()).cloned());
                }
                Ok(server_tools::disks(&found))
            }
            // Which apps someone runs is their own affair, so this asks first, unlike a server's.
            // Accounts and folders are left out all the same, as nothing needs them.
            Args::Processes => {
                let output = script(darwin_host::PROCESSES, "processes")?;
                let list = processes::parse_ps(&output, true).map_err(failed)?;
                let mut services = names::Services::default();
                names::conceal(
                    read.args,
                    &Value::Null,
                    server_tools::processes(list),
                    &mut services,
                )
                .ok_or_else(|| NOT_HERE.to_owned())
            }
            Args::Logs {
                unit,
                lines,
                errors_only,
            } => {
                let lines = usize::try_from(*lines).map_err(|_| "Too many lines.".to_owned())?;
                let query =
                    server_tools::log_query(HostOs::MacOs, unit.as_deref(), lines, *errors_only)?;
                let command = native_logs::darwin_command(&query).map_err(failed)?;
                let output = script(&command, "logs")?;
                let snapshot = native_logs::parse_darwin(&output, &query).map_err(failed)?;
                Ok(server_tools::with_log_context(
                    server_tools::log_lines(&snapshot),
                    lines,
                    false,
                ))
            }
            Args::List { path } => {
                let (listing, complete) = local_files::list(guard, path, read.limit, active)
                    .map_err(failed)?
                    .map_err(refused)?;
                Ok(server_tools::listing(listing, complete))
            }
            Args::Read { path, start, end } => {
                let (bytes, version) = local_files::read(guard, path, read.limit, active)
                    .map_err(failed)?
                    .map_err(refused)?;
                server_tools::file_range(path, &bytes, &version, *start, *end)
            }
            _ => Err(NOT_HERE.into()),
        }
    }

    fn refused(unsent: Unsent) -> String {
        match unsent {
            Unsent::NeverSent => server_tools::NEVER_READ,
            Unsent::Link => "The path is not the file's own name: ask for the path it leads to.",
            Unsent::OtherNames => local_files::OTHER_NAMES,
        }
        .into()
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    use super::super::args::Args;
    use super::super::executor::{Link, ToolHost};
    use super::super::server_reads::ServerReads;
    use super::*;

    fn opener() -> LocalOpener {
        let local = Local::new(Site::Computer, "machine-1", 501, "alice").unwrap();
        LocalOpener::new("@local-macos", local, 1, Arc::default())
    }

    fn fetch(args: &Args) -> Result<Value, String> {
        let reads = ServerReads::<LocalOpener>::default();
        reads.connected(opener());
        reads.fetch(&Fetch {
            link: Link(1),
            args,
            identity: &opener().identity(),
            cancel: &AtomicBool::new(false),
            registration: &OnceLock::new(),
            limit: 8 * 1024 * 1024,
        })
    }

    /// This Mac's own disks and processes, through the host the copilot reads with. No process is
    /// told with an account or a folder, though this one runs from one.
    #[test]
    fn this_macs_disks_and_processes_are_read() {
        let disks = fetch(&Args::Disks).unwrap();
        let mounts = disks.to_string();
        assert!(mounts.contains(r#""/""#), "{mounts}");

        let result = fetch(&Args::Processes).unwrap();
        let list = result["processes"].as_array().unwrap();
        assert!(!list.is_empty());
        for process in list {
            let program = process["program"].as_str().unwrap();
            assert!(!program.contains('/'), "{program}");
            let uid = &process["uid"];
            assert!(*uid == 0 || uid.as_str().is_some_and(|u| u.starts_with("user-")));
        }
    }

    /// This Mac's own log. Only the shape is checked, and nothing of it is printed.
    #[test]
    #[ignore = "reads the last hour of this Mac's log, which takes some seconds"]
    fn this_macs_log_is_read() {
        for errors_only in [false, true] {
            let result = fetch(&Args::Logs {
                unit: None,
                lines: 5,
                errors_only,
            });
            let lines = result.map(|log| log["lines"].as_array().map(Vec::len));
            assert_eq!(lines, Ok(Some(5)), "errors only: {errors_only}");
        }
    }

    /// A read that is no longer wanted ends with everything it started, long before its time
    /// limit.
    #[test]
    fn a_stopped_read_ends_what_it_started() {
        use crate::connection::local_desktop::Target;
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("child");
        let script = format!("sleep 60 & echo $! > '{}'; wait", file.display());
        let began = Instant::now();
        let child = || {
            std::fs::read_to_string(&file)
                .ok()?
                .trim()
                .parse::<i32>()
                .ok()
        };
        let result = Target::Native.read_script(&script, &["test"], &[], &|| child().is_none());
        assert!(result.is_err());
        let child = rustix::process::Pid::from_raw(child().unwrap()).unwrap();
        while rustix::process::test_kill_process(child).is_ok() {
            assert!(began.elapsed() < Duration::from_secs(20), "still running");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Services, tasks, commands and edits are nothing a local place reads.
    #[test]
    fn other_tools_read_nothing() {
        for args in [Args::Services, Args::Context] {
            assert_eq!(fetch(&args).unwrap_err(), NOT_HERE);
        }
    }
}
