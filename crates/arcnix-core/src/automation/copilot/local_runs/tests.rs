use super::*;

/// The names a command line asks for an administrator by. What only mentions a word like them is
/// let through.
#[test]
fn a_command_that_asks_for_an_administrator_is_recognized() {
    for command in [
        "sudo ls",
        "/usr/bin/sudo -n true",
        "cd /tmp && sudo -k",
        "echo x | sudo tee /etc/hosts",
        "echo $(sudo id)",
        "echo `sudo id`",
        "FOO=1 sudo id",
        "nohup sudo id &",
        "'su'do id",
        "s\\udo id",
        "\"sudo\" id",
        "SUDO id",
        "xargs sudo rm",
        "doas id",
        "su root -c id",
        "true; su -",
        "env A=b su",
        "if true; then su; fi",
        "osascript -e 'do shell script \"id\" with administrator privileges'",
    ] {
        assert!(asks_administrator(command), "{command}");
    }
    for command in [
        "ls -l /etc/sudoers",
        "grep su notes.txt",
        "echo summary; ls sub",
        "git log --author=su",
        "brew install pseudo",
        "issue --list",
        "",
    ] {
        assert!(!asks_administrator(command), "{command}");
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::path::{Path, PathBuf};
    use std::sync::Weak;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use super::super::super::args::Args;
    use super::super::super::executor::{
        Doubt, Fetch, Identity, Link, RunGate, Submission, ToolHost,
    };
    use super::super::super::journal::{Finish, Journal};
    use super::super::super::local_reads::LocalOpener;
    use super::super::super::locals::{Local, Site};
    use super::super::super::runtime::Layout;
    use super::super::super::server_reads::{Connect, ServerReads};
    use super::*;
    use crate::config::model::AppConfig;
    use crate::config::store::ConfigStore;

    const MINUTE: Duration = Duration::from_secs(60);

    struct World {
        root: tempfile::TempDir,
        store: ConfigStore,
        commands: Arc<LocalCommands>,
    }

    fn world() -> World {
        let root = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(root.path().join("config.json"));
        store.save(&AppConfig::default()).unwrap();
        let layout = Layout::open(&root.path().join("octos")).unwrap();
        let journal = Journal::open(&layout.journal(), 1).unwrap();
        let commands = Arc::new(LocalCommands::default());
        commands.watch(Watch::new(
            store.path().to_owned(),
            layout,
            Arc::new(Mutex::new(journal)),
        ));
        World {
            root,
            store,
            commands,
        }
    }

    impl World {
        fn path(&self, name: &str) -> PathBuf {
            self.root.path().join(name)
        }
        fn lines(&self, name: &str) -> usize {
            std::fs::read_to_string(self.path(name)).map_or(0, |text| text.lines().count())
        }
        fn run(&self, command: &str) -> (RunEnd, String, String) {
            let (end, output) = attempt(&self.commands, &Asked::of(command));
            let (stdout, stderr) = output.text();
            (end, stdout, stderr)
        }
    }

    type Hook = Box<dyn Fn() + Sync>;

    /// One approval, and what happens around it.
    struct Asked {
        command: String,
        as_root: (bool, Option<bool>),
        timeout: Duration,
        refusal: Option<Kind>,
        cancel: AtomicBool,
        /// Called just before the command is handed out, and once it was sent.
        ready: Hook,
        sent: Hook,
        taken: AtomicUsize,
    }
    impl Asked {
        fn of(command: &str) -> Self {
            Self {
                command: command.to_owned(),
                as_root: (false, Some(false)),
                timeout: MINUTE,
                refusal: None,
                cancel: AtomicBool::new(false),
                ready: Box::new(|| {}),
                sent: Box::new(|| {}),
                taken: AtomicUsize::new(0),
            }
        }
    }
    impl RunGate for Asked {
        fn submit(&self) -> Result<Submission, Kind> {
            (self.ready)();
            if let Some(kind) = self.refusal {
                return Err(kind);
            }
            assert_eq!(self.taken.fetch_add(1, Ordering::SeqCst), 0, "taken once");
            Ok(Submission::of_test(&self.command))
        }
        fn started(&self) {
            (self.sent)();
        }
    }

    fn local() -> Local {
        Local::this_computer().expect("an ordinary account on this Mac")
    }
    fn opener(local: Local, commands: &Arc<LocalCommands>) -> LocalOpener {
        LocalOpener::new("@local-macos", local, 1, Arc::default())
            .with_commands(Some(Arc::clone(commands)))
    }
    /// Through the host the copilot runs with.
    fn through(reads: &ServerReads<LocalOpener>, id: &Identity, asked: &Asked) -> (RunEnd, Output) {
        let run = Run::of_test(id, asked.as_root, asked.timeout, &asked.cancel, asked);
        reads.run(&run)
    }
    fn attempt(commands: &Arc<LocalCommands>, asked: &Asked) -> (RunEnd, Output) {
        let reads = ServerReads::<LocalOpener>::default();
        reads.connected(opener(local(), commands));
        let identity = opener(local(), commands).identity();
        through(&reads, &identity, asked)
    }

    fn finish(end: &RunEnd) -> Finish {
        match end {
            RunEnd::Finished(finish) => *finish,
            other => panic!("{other:?}"),
        }
    }
    fn alive(pid: &Path) -> bool {
        let pid: i32 = std::fs::read_to_string(pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let pid = rustix::process::Pid::from_raw(pid).unwrap();
        rustix::process::test_kill_process(pid).is_ok()
    }
    fn gone(pid: &Path) {
        let began = Instant::now();
        while alive(pid) {
            assert!(began.elapsed() < Duration::from_secs(20), "still running");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// It runs exactly the line, once, as the person in their home folder, with an environment of
    /// its own, no input and no terminal, and its end is the system's word.
    #[test]
    fn a_command_runs_once_in_a_clean_place() {
        let world = world();
        let count = world.path("count");
        let command = format!(
            "echo ran >> '{}'; pwd; cat; ps -o tty= -p $$; (: </dev/tty) 2>/dev/null || echo no-tty; echo \"a  'b' \\\\ $((1+1))\"; echo bad >&2; exit 7",
            count.display()
        );
        let (end, stdout, stderr) = world.run(&command);
        let ended = finish(&end);
        assert_eq!((ended.exit_code, ended.complete), (7, true));
        assert_eq!(ended.stdout_bytes, stdout.len() as u64);
        assert_eq!((stderr.as_str(), world.lines("count")), ("bad\n", 1));
        let home = std::fs::canonicalize(std::env::home_dir().unwrap()).unwrap();
        let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
        assert_eq!(
            lines,
            [home.to_str().unwrap(), "??", "no-tty", "a  'b' \\ 2"]
        );

        let (_, names, _) = world.run("env | cut -d= -f1 | LC_ALL=C sort | tr '\\n' ' '");
        assert_eq!(
            names.trim(),
            "HOME LANG LOGNAME OLDPWD PATH PWD SHELL SHLVL TERM TMPDIR USER _"
        );
        let (end, ..) = world.run("kill -9 $$");
        assert_eq!(finish(&end).exit_code, 137);
        assert_eq!(world.commands.alarm(), None);
    }

    /// The shell waits: what was not handed out did not run, whatever the reason.
    #[test]
    fn nothing_runs_without_the_step_that_sends_it() {
        let world = world();
        let touch = format!("touch '{}'", world.path("made").display());
        let mut asked = Asked::of(&touch);
        asked.refusal = Some(Kind::Expired);
        let (end, _) = attempt(&world.commands, &asked);
        assert_eq!(end, RunEnd::Refused(Kind::Expired));
        for as_root in [(true, Some(true)), (false, Some(true)), (false, None)] {
            let mut asked = Asked::of(&touch);
            asked.as_root = as_root;
            let (end, _) = attempt(&world.commands, &asked);
            assert_eq!(end, RunEnd::Refused(Kind::NoAdministrator), "{as_root:?}");
            assert_eq!(asked.taken.load(Ordering::SeqCst), 0);
        }
        // Nobody said yet what to watch.
        let fresh = Arc::new(LocalCommands::default());
        let (end, _) = attempt(&fresh, &Asked::of(&touch));
        assert_eq!(end, RunEnd::Refused(Kind::NotRun));
        assert!(!world.path("made").exists());
    }

    /// Before a card: the account, or that nothing runs as administrator. In a distribution, or
    /// without the build feature, there is no answer and no run.
    #[test]
    fn only_this_computer_with_the_feature_answers() {
        let world = world();
        let ask = |opener: LocalOpener, command: &str, administrator| {
            let identity = opener.identity();
            let reads = ServerReads::<LocalOpener>::default();
            reads.connected(opener);
            let args = Args::Run {
                command: command.into(),
                reason: "why".into(),
                administrator,
                timeout_secs: 30,
            };
            let read = reads.fetch(&Fetch {
                link: Link(1),
                args: &args,
                identity: &identity,
                cancel: &AtomicBool::new(false),
                registration: &std::sync::OnceLock::new(),
                limit: 1024,
            });
            let (end, _) = through(&reads, &identity, &Asked::of("true"));
            (read, matches!(end, RunEnd::Finished(_)))
        };
        let here = || opener(local(), &world.commands);
        let uid = rustix::process::getuid().as_raw();
        assert_eq!(
            ask(here(), "ls", false),
            (Ok(serde_json::json!({"euid": uid})), true)
        );
        for (command, administrator) in [("ls", true), ("sudo ls", false)] {
            let (read, _) = ask(here(), command, administrator);
            assert_eq!(Kind::of_read(&read.unwrap_err()), Kind::NoAdministrator);
        }
        let wsl = Local::new(Site::Wsl("Ubuntu".into()), "id-1", 1000, "alice").unwrap();
        let without = LocalOpener::new("@local-macos", local(), 1, Arc::default());
        for opener in [opener(wsl, &world.commands), without] {
            let (read, ran) = ask(opener, "ls", false);
            assert!(read.is_err() && !ran);
        }
    }

    /// While one runs, another approval runs nothing. After it, the next one does.
    #[test]
    fn one_command_runs_at_a_time() {
        let world = world();
        let other = Arc::new(Mutex::new(None));
        let mut asked = Asked::of("true");
        let commands: Weak<_> = Arc::downgrade(&world.commands);
        let seen = Arc::clone(&other);
        asked.sent = Box::new(move || {
            let second = Asked::of("true");
            let (end, _) = attempt(&commands.upgrade().unwrap(), &second);
            assert_eq!(second.taken.load(Ordering::SeqCst), 0);
            *seen.lock().unwrap() = Some(end);
        });
        let (end, _) = attempt(&world.commands, &asked);
        finish(&end);
        assert_eq!(
            other.lock().unwrap().take(),
            Some(RunEnd::Refused(Kind::Busy))
        );
        finish(&world.run("true").0);
    }

    /// Stopped or out of time, it is ended with everything in its group, also what ignores being
    /// asked, and its outcome is unknown. What it had printed is kept. It ran in a session of its
    /// own, so it could not reach a terminal Arcnix was started from.
    #[test]
    fn a_stopped_command_ends_with_its_group_and_is_unknown() {
        std::thread::scope(|scope| {
            for (stops, stubborn) in [(true, false), (false, false), (true, true)] {
                scope.spawn(move || {
                    let world = world();
                    let (child, up) = (world.path("child"), world.path("up"));
                    let ignore = if stubborn { "trap '' TERM; " } else { "" };
                    let mut asked = Asked::of(&format!(
                        "{ignore}echo half; sleep 60 & echo $! > '{}'; touch '{}'; sleep 60; sleep 60",
                        child.display(),
                        up.display()
                    ));
                    if !stops {
                        asked.timeout = Duration::from_secs(3);
                    }
                    let began = Instant::now();
                    let session = |pid| unsafe { libc::getsid(pid) };
                    let mut apart = true;
                    let (end, output) = std::thread::scope(|scope| {
                        scope.spawn(|| {
                            while stops && !up.exists() && began.elapsed() < MINUTE {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            if stops {
                                let child = std::fs::read_to_string(&child).unwrap_or_default();
                                let theirs = child.trim().parse().map_or(-1, session);
                                apart = theirs != -1 && theirs != session(0);
                            }
                            asked.cancel.store(stops, Ordering::Release);
                        });
                        attempt(&world.commands, &asked)
                    });
                    let why = if stops { Doubt::Stopped } else { Doubt::TimedOut };
                    assert_eq!(end, RunEnd::Unknown(why));
                    assert!(apart, "in Arcnix's own session");
                    assert_eq!(output.text().0, "half\n");
                    assert!(began.elapsed() < Duration::from_secs(40));
                    gone(&child);
                });
            }
        });
    }

    /// What a command leaves in the background ends with it. What detached itself goes on, and the
    /// output then says that some may be missing.
    #[test]
    fn what_is_left_behind_is_ended_unless_it_detached_itself() {
        let world = world();
        let child = world.path("child");
        let (end, stdout, _) = world.run(&format!(
            "nohup sleep 60 & echo $! > '{}'; echo done",
            child.display()
        ));
        assert_eq!(stdout, "done\n");
        assert!(finish(&end).complete);
        gone(&child);

        let (end, stdout, _) = world.run(&format!(
            "perl -MPOSIX -e 'if (!fork) {{ setsid; open F, \">\", $ARGV[0]; print F $$; close F; sleep 60 }}' '{}'; while [ ! -s '{0}' ]; do sleep 0.05; done; echo done",
            world.path("detached").display()
        ));
        assert_eq!(stdout, "done\n");
        assert!(!finish(&end).complete);
        let detached = world.path("detached");
        assert!(alive(&detached));
        let pid = std::fs::read_to_string(&detached).unwrap();
        let pid = rustix::process::Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
        rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
        gone(&detached);
    }

    /// No provider key the copilot was started with is in the output, whole or cut by the limit on
    /// what is kept.
    #[test]
    fn provider_keys_are_taken_out_of_the_output() {
        let world = world();
        let (first, second) = ("sk-first-0123456789", "sk-second-9876543210");
        for key in [first, second, first, ""] {
            world.commands.keep_out(key);
        }
        let (_, stdout, stderr) = world.run(&format!("echo a{first}b{second}; echo {first} >&2"));
        assert_eq!(stdout, "a[redacted]b[redacted]\n");
        assert_eq!(stderr, "[redacted]\n");
        // The kept part begins ten characters into the key.
        let kept = super::super::super::executor::OUTPUT_TAIL;
        let filler = kept - (first.len() - 10);
        let (_, stdout, _) = world.run(&format!(
            "printf %s {first}; head -c {filler} /dev/zero | tr '\\0' x"
        ));
        assert!(stdout.starts_with("[redacted]xxx") && !stdout.contains("0123456789"));
        assert!(!stdout.contains("456789"));
    }

    /// A command that changes Arcnix's own data ends as it ended, and raises the alarm: nothing
    /// more runs until the person acknowledges it. Arcnix's own writes meanwhile raise none.
    #[test]
    fn a_command_that_changes_arcnixs_data_raises_the_alarm() {
        let world = world();
        let store = world.store.clone();
        let mut asked = Asked::of("sleep 0.2");
        asked.sent = Box::new(move || {
            let mut config = store.load().unwrap();
            config.settings.ai.model = "another".into();
            store.save(&config).unwrap();
        });
        finish(&attempt(&world.commands, &asked).0);
        assert_eq!(world.commands.alarm(), None);

        let config = world.store.path().display().to_string();
        let (end, ..) = world.run(&format!("echo >> '{config}'"));
        assert_eq!(finish(&end).exit_code, 0);
        let alarm = world.commands.alarm().unwrap();
        assert!(alarm.contains("trusted host keys"), "{alarm}");
        assert_eq!(world.run("true").0, RunEnd::Refused(Kind::NotRun));
        world.commands.acknowledge();
        finish(&world.run("true").0);

        // Also when it did not end by itself.
        let mut asked = Asked::of(&format!("echo >> '{config}'; sleep 60"));
        asked.timeout = Duration::from_secs(2);
        let (end, _) = attempt(&world.commands, &asked);
        assert_eq!(end, RunEnd::Unknown(Doubt::TimedOut));
        assert!(world.commands.alarm().is_some());
    }
}
