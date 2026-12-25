//! The disposable WSL distribution of the copilot's acceptance tests on Windows, which
//! `tools/copilot_wsl_acceptance.py` makes and removes.
//!
//! The tests stop it and change its files and programs, so [`Disposable::named`] accepts only one
//! that the script made for this very run.
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::locals::Local;
use crate::connection::wsl;

const NO_WINDOW: u32 = 0x0800_0000;

/// The distribution the script made for this run.
pub struct Disposable {
    pub name: String,
    /// What runs in it for the test.
    held: Vec<Child>,
}

impl Disposable {
    /// By its name first, before anything runs there, and then by the mark of this very run.
    pub fn named() -> Self {
        let name = std::env::var("ARCNIX_TEST_WSL_DISTRIBUTION").expect("run the script");
        let run = std::env::var("ARCNIX_TEST_WSL_RUN").expect("run the script");
        assert!(
            name.starts_with("arcnix-acceptance-"),
            "not a disposable one"
        );
        let mut found = Self {
            name,
            held: Vec::new(),
        };
        let mark = found.root("cat /etc/arcnix-acceptance/run", &[]);
        assert!(!run.is_empty() && mark == run, "not made by this run");
        found.keep();
        found
    }

    fn command(&self, user: Option<&str>) -> Command {
        let mut command = Command::new(wsl::launcher_path().unwrap());
        command
            .creation_flags(NO_WINDOW)
            .args(["--distribution", &self.name]);
        if let Some(user) = user {
            command.args(["--user", user]);
        }
        command.args(["--cd", "/", "--exec", "/bin/sh"]);
        command
    }

    /// Starts it, and keeps it running as the terminal of its workspace does.
    pub fn keep(&mut self) {
        let mut command = self.command(None);
        command.args(["-c", "read -r line"]).stdin(Stdio::piped());
        self.held
            .push(command.stdout(Stdio::null()).spawn().unwrap());
    }

    /// What `script` prints, as `user` or as the account the distribution opens with.
    pub fn sh(&self, user: Option<&str>, script: &str, args: &[&str]) -> String {
        let mut command = self.command(user);
        command.args(["-c", script, "test"]).args(args);
        let output = command.stdin(Stdio::null()).output().unwrap();
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{script}: {errors}");
        String::from_utf8(output.stdout)
            .unwrap()
            .trim_end()
            .to_owned()
    }

    pub fn root(&self, script: &str, args: &[&str]) -> String {
        self.sh(Some("root"), script, args)
    }

    /// Stops this distribution, and no other.
    pub fn stop(&mut self) {
        let mut command = Command::new(wsl::launcher_path().unwrap());
        command
            .creation_flags(NO_WINDOW)
            .args(["--terminate", &self.name]);
        assert!(command.output().unwrap().status.success());
        self.release();
        until("it stops", || !wsl::running(&self.name).unwrap());
    }

    /// The distribution's SSH server, with the configuration the script wrote, until the
    /// distribution stops or this is dropped.
    pub fn serve_ssh(&mut self) {
        let mut command = self.command(Some("root"));
        let script =
            "mkdir -p /run/sshd && exec /usr/sbin/sshd -D -f /etc/arcnix-acceptance/sshd_config";
        command.args(["-c", script]).stdin(Stdio::null());
        self.held
            .push(command.stdout(Stdio::null()).spawn().unwrap());
    }

    fn release(&mut self) {
        for mut child in self.held.drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// What the distribution calls the Windows path `path`.
    pub fn mounted(&self, path: &std::path::Path) -> String {
        self.sh(None, r#"wslpath -a "$1""#, &[&path.to_string_lossy()])
    }

    /// As its workspace finds it when it opens.
    pub fn local(&self) -> Local {
        Local::distribution(&self.name).expect("an ordinary account")
    }
}

impl Drop for Disposable {
    fn drop(&mut self) {
        self.release();
    }
}

/// Waits for `done`, half a minute at most.
pub fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}
