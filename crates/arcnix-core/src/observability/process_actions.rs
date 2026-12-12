//! One Linux process on demand: its details for Monitor, and SIGTERM or
//! SIGKILL through a `pidfd` after re-checking the identity the details showed.
//!
//! Both run a Python 3 standard-library helper. Signals need Python 3.9 or
//! newer for `os.pidfd_open`; reading details works with any Python 3.
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::automation::administrator::{self, Access, Ran};
use crate::automation::remote_tasks::quote;
use crate::connection::host::HostOs;
use crate::connection::remote::{CommandStream, RemoteSession};

const HELPER: &str = include_str!("process_actions.py");
const RESPONSE_LIMIT: usize = 64 * 1024;
const LINUX_ONLY: &str = "Process details and ending processes are available on Linux servers.";

/// What Monitor shows about a process, and the identity a signal re-checks.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Details {
    pub version: u8,
    pub boot_id: String,
    pub pid: u32,
    pub start_ticks: u64,
    /// Unix time the process started.
    pub started: u64,
    pub ppid: u32,
    pub uid: u32,
    pub user: Option<String>,
    pub state: String,
    pub threads: u32,
    pub nice: i32,
    pub command: String,
    pub executable: Option<String>,
    /// The working folder, when the connected account may read it.
    pub directory: Option<String>,
    pub command_line: String,
    pub command_line_truncated: bool,
    /// PID 1 or a process running this SSH session.
    pub protected: bool,
    /// The server's Python can send signals through a pidfd.
    pub signals: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Signal {
    /// Ask the process to exit (SIGTERM).
    Term,
    /// End it immediately (SIGKILL).
    Kill,
}

impl Signal {
    fn number(self) -> u8 {
        match self {
            Self::Term => 15,
            Self::Kill => 9,
        }
    }
}

/// The process a signal is for, as its details showed it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Target {
    pub boot_id: String,
    pub pid: u32,
    pub start_ticks: u64,
    pub uid: u32,
    pub command: String,
    pub executable: Option<String>,
    pub signal: Signal,
}

impl Details {
    pub fn target(&self, signal: Signal) -> Target {
        Target {
            boot_id: self.boot_id.clone(),
            pid: self.pid,
            start_ticks: self.start_ticks,
            uid: self.uid,
            command: self.command.clone(),
            executable: self.executable.clone(),
            signal,
        }
    }

    fn validate(&self, pid: u32) -> Result<()> {
        let short = |value: &str, limit: usize| value.len() <= limit;
        ensure!(
            self.version == 1
                && self.pid == pid
                && self.boot_id.len() == 36
                && short(&self.command, 64)
                && short(&self.command_line, 4096)
                && short(&self.state, 8)
                && self.user.as_deref().is_none_or(|user| short(user, 64))
                && self
                    .executable
                    .as_deref()
                    .is_none_or(|path| short(path, 1024) && path.starts_with('/'))
                && self
                    .directory
                    .as_deref()
                    .is_none_or(|path| short(path, 4096) && path.starts_with('/')),
            "Invalid process details"
        );
        Ok(())
    }
}

/// How a signal ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub signal: Signal,
    /// The process was gone before the helper stopped waiting.
    pub exited: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Signalled(Receipt),
    /// sudo needs a password, or the account can't become root.
    Refused(Access),
}

fn command(request: &serde_json::Value) -> Result<String> {
    Ok(format!(
        "# arcnix:process-actions\ncd /\nexport LC_ALL=C\n\
         command -v python3 >/dev/null 2>&1 || {{ printf '%s\\n' 'Process details require Python 3 on the server.' >&2; exit 127; }}\n\
         helper={}\nrequest={}\n\
         # BusyBox timeout takes only short options, and some builds lack -k.\n\
         if timeout -k 2 15 true 2>/dev/null; then exec timeout -k 2 15 python3 -I -c \"$helper\" \"$request\"; fi\n\
         exec python3 -I -c \"$helper\" \"$request\"",
        quote(&HELPER.replace("\r\n", "\n")),
        quote(&serde_json::to_string(request)?)
    ))
}

fn ensure_linux(remote: &RemoteSession) -> Result<()> {
    ensure!(remote.host_os()? == HostOs::Linux, LINUX_ONLY);
    Ok(())
}

/// Keep the login shell from interpreting the script, including backslashes
/// inside Python strings. The carrier itself has no shell-specific escapes.
fn shell_command(script: &str) -> String {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(script);
    format!("exec /bin/sh -c 's=$(printf %s {encoded} | base64 -d) && exec /bin/sh -c \"$s\"'")
}

/// Run the helper as the connected account.
fn run(remote: &RemoteSession, script: &str, cancel: &AtomicBool) -> Result<String> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let output = remote.exec_stream_checked(
        "exec /bin/sh -s",
        Some(script.as_bytes()),
        Duration::from_secs(25),
        Some(cancel),
        false,
        |stream, bytes| {
            let buffer = match stream {
                CommandStream::Stdout => &mut stdout,
                CommandStream::Stderr => &mut stderr,
            };
            ensure!(
                buffer.len() + bytes.len() <= RESPONSE_LIMIT,
                "Process action response exceeded its limit"
            );
            buffer.extend_from_slice(bytes);
            Ok(())
        },
    )?;
    if output.exit_code != 0 {
        let message = String::from_utf8_lossy(&stderr);
        let message = message.trim();
        if message.is_empty() {
            bail!("Process action failed (exit {})", output.exit_code);
        }
        bail!("{message}");
    }
    Ok(String::from_utf8(stdout)?)
}

pub fn describe(remote: &RemoteSession, pid: u32, cancel: &AtomicBool) -> Result<Details> {
    ensure!(pid > 0, "Invalid process ID");
    ensure_linux(remote)?;
    let script = command(&serde_json::json!({"action": "describe", "pid": pid}))?;
    let details: Details = serde_json::from_str(run(remote, &script, cancel)?.trim())?;
    details.validate(pid)?;
    Ok(details)
}

fn receipt(output: &str, target: &Target) -> Result<Receipt> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        version: u8,
        pid: u32,
        start_ticks: u64,
        signal: u8,
        exited: bool,
    }
    let raw: Raw = serde_json::from_str(output.trim())?;
    ensure!(
        raw.version == 1
            && raw.pid == target.pid
            && raw.start_ticks == target.start_ticks
            && raw.signal == target.signal.number(),
        "Invalid process signal receipt"
    );
    Ok(Receipt {
        signal: target.signal,
        exited: raw.exited,
    })
}

/// Send `target.signal` to the process, as administrator when asked.
pub fn send(
    remote: &RemoteSession,
    target: &Target,
    administrator: bool,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Outcome> {
    ensure!(target.pid > 1, "The system init process cannot be ended");
    ensure_linux(remote)?;
    let script = command(&serde_json::json!({"action": "signal", "target": target}))?;
    if !administrator {
        return receipt(&run(remote, &script, cancel)?, target).map(Outcome::Signalled);
    }
    let identity = run(
        remote,
        crate::automation::operations::IDENTITY_COMMAND,
        cancel,
    )?;
    let (root, sudo) = crate::automation::operations::parse_identity(&identity)?;
    ensure!(!cancel.load(Ordering::Acquire), "Process action cancelled");
    let ran = administrator::run(
        remote,
        administrator::Request {
            label: "End process",
            script: shell_command(&script),
            root,
            sudo,
            password,
            limit: RESPONSE_LIMIT,
            timeout: Duration::from_secs(25),
        },
        cancel,
    );
    match administrator::redact(ran, password).map_err(helper_message)? {
        Ran::Output(output) => receipt(&output, target).map(Outcome::Signalled),
        Ran::Refused(access) => Ok(Outcome::Refused(access)),
    }
}

/// The helper's own one-line message from a failed sudo run, such as
/// "The process has exited; refresh the list", so it reads (and translates)
/// as it does without sudo.
fn helper_message(error: anyhow::Error) -> anyhow::Error {
    let text = format!("{error:#}");
    match text
        .strip_prefix("End process command failed (exit ")
        .and_then(|rest| rest.split_once("): "))
    {
        Some((code, message))
            if code.bytes().all(|b| b.is_ascii_digit())
                && !message.is_empty()
                && !message.contains('\n') =>
        {
            anyhow::anyhow!("{message}")
        }
        _ => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn details() -> serde_json::Value {
        serde_json::json!({
            "version": 1, "boot_id": "11111111-1111-4111-8111-111111111111", "pid": 4321,
            "start_ticks": 987, "started": 1_700_000_000u64, "ppid": 1, "uid": 1000,
            "user": "deploy", "state": "S", "threads": 4, "nice": 0, "command": "worker",
            "executable": "/usr/bin/worker", "directory": "/srv/app",
            "command_line": "/usr/bin/worker --queue jobs", "command_line_truncated": false,
            "protected": false, "signals": true
        })
    }

    #[test]
    fn details_parse_and_build_the_signal_target() -> Result<()> {
        let parsed: Details = serde_json::from_value(details())?;
        parsed.validate(4321)?;
        let target = parsed.target(Signal::Term);
        assert_eq!(
            serde_json::to_value(&target)?,
            serde_json::json!({
                "boot_id": "11111111-1111-4111-8111-111111111111", "pid": 4321,
                "start_ticks": 987, "uid": 1000, "command": "worker",
                "executable": "/usr/bin/worker", "signal": "term"
            })
        );
        Ok(())
    }

    #[test]
    fn details_for_another_process_or_with_relative_paths_are_rejected() -> Result<()> {
        let parsed: Details = serde_json::from_value(details())?;
        assert!(parsed.validate(1234).is_err());
        let mut value = details();
        value["directory"] = "srv".into();
        let parsed: Details = serde_json::from_value(value)?;
        assert!(parsed.validate(4321).is_err());
        let mut value = details();
        value["unexpected"] = true.into();
        assert!(serde_json::from_value::<Details>(value).is_err());
        Ok(())
    }

    #[test]
    fn receipts_must_match_the_target() -> Result<()> {
        let parsed: Details = serde_json::from_value(details())?;
        let target = parsed.target(Signal::Kill);
        let good = r#"{"version":1,"pid":4321,"start_ticks":987,"signal":9,"exited":true}"#;
        assert_eq!(
            receipt(good, &target)?,
            Receipt {
                signal: Signal::Kill,
                exited: true
            }
        );
        for bad in [
            r#"{"version":1,"pid":4321,"start_ticks":988,"signal":9,"exited":true}"#,
            r#"{"version":1,"pid":4321,"start_ticks":987,"signal":15,"exited":true}"#,
            r#"{"version":1,"pid":99,"start_ticks":987,"signal":9,"exited":true}"#,
        ] {
            assert!(receipt(bad, &target).is_err(), "{bad}");
        }
        Ok(())
    }

    /// Run the helper as the server would, without SSH.
    #[cfg(target_os = "linux")]
    fn helper(request: serde_json::Value) -> Result<std::result::Result<String, String>> {
        let output = std::process::Command::new("python3")
            .args(["-I", "-c", HELPER, &request.to_string()])
            .output()?;
        Ok(if output.status.success() {
            Ok(String::from_utf8(output.stdout)?)
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        })
    }

    #[cfg(target_os = "linux")]
    fn describe_local(pid: u32) -> Result<Details> {
        let output = helper(serde_json::json!({"action": "describe", "pid": pid}))?
            .map_err(anyhow::Error::msg)?;
        let details: Details = serde_json::from_str(output.trim())?;
        details.validate(pid)?;
        Ok(details)
    }

    #[cfg(target_os = "linux")]
    fn signal_local(target: &Target) -> Result<std::result::Result<Receipt, String>> {
        Ok(
            match helper(serde_json::json!({"action": "signal", "target": target}))? {
                Ok(output) => Ok(receipt(&output, target)?),
                Err(message) => Err(message),
            },
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn helper_preserves_trailing_empty_arguments() -> Result<()> {
        let mut child = std::process::Command::new("python3")
            .args(["-c", "import time; time.sleep(60)", "", ""])
            .spawn()?;
        let result = (|| -> Result<()> {
            let details = describe_local(child.id())?;
            assert!(details.command_line.ends_with(" '' ''"), "{details:?}");
            assert!(!details.command_line_truncated);
            Ok(())
        })();
        let _ = child.kill();
        child.wait()?;
        result
    }

    #[cfg(unix)]
    #[test]
    fn administrator_carrier_preserves_script_bytes() -> Result<()> {
        let shell =
            std::env::var("ARCNIX_TEST_PROCESS_LOGIN_SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let script = r#"printf '%s' "backslash: \\ and quote: ' !""#;
        let output = std::process::Command::new(shell)
            .args(["-c", &shell_command(script)])
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout)?,
            r"backslash: \ and quote: ' !"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn helper_reads_and_ends_real_processes() -> Result<()> {
        let mut child = std::process::Command::new("sleep").arg("60").spawn()?;
        let details = describe_local(child.id())?;
        assert_eq!(details.command, "sleep");
        assert_eq!(details.command_line, "sleep 60");
        assert_eq!(details.ppid, std::process::id());
        assert!(!details.protected);
        if !details.signals {
            child.kill()?;
            return Ok(());
        }
        // A changed identity is refused and the process keeps running.
        let mut stale = details.target(Signal::Term);
        stale.start_ticks += 1;
        let refused = signal_local(&stale)?.unwrap_err();
        assert!(refused.contains("changed"), "{refused}");
        assert!(child.try_wait()?.is_none());
        let ended = signal_local(&details.target(Signal::Term))?.map_err(anyhow::Error::msg)?;
        assert!(ended.exited);
        child.wait()?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn helper_reports_a_process_that_ignores_sigterm_until_force_ended() -> Result<()> {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "trap '' TERM; while :; do sleep 1; done"])
            .spawn()?;
        std::thread::sleep(Duration::from_millis(200));
        let details = describe_local(child.id())?;
        if !details.signals {
            child.kill()?;
            return Ok(());
        }
        let asked = signal_local(&details.target(Signal::Term))?.map_err(anyhow::Error::msg)?;
        assert!(!asked.exited);
        let forced = signal_local(&details.target(Signal::Kill))?.map_err(anyhow::Error::msg)?;
        assert!(forced.exited);
        child.wait()?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn helper_protects_init_and_the_connection_chain() -> Result<()> {
        let own = describe_local(std::process::id())?;
        assert!(own.protected);
        if own.signals {
            let refused = signal_local(&own.target(Signal::Term))?.unwrap_err();
            assert!(refused.contains("active connection"), "{refused}");
        }
        assert!(describe_local(1)?.protected);
        let gone = helper(serde_json::json!({"action": "describe", "pid": 0x3fff_fff0}))?;
        assert_eq!(
            gone.unwrap_err(),
            "The process has exited; refresh the list"
        );
        Ok(())
    }

    /// A root process read as this account (which can't see its executable)
    /// and ended as root, as End as administrator does. Runs where `sudo -n`
    /// works, such as the Linux CI runner.
    #[cfg(target_os = "linux")]
    #[test]
    fn helper_ends_another_accounts_process_as_root() -> Result<()> {
        use std::io::BufRead;
        let sudo = std::process::Command::new("sudo")
            .args(["-n", "true"])
            .status()
            .is_ok_and(|status| status.success());
        if !sudo || running_as_root() {
            eprintln!("passwordless sudo as a regular account is unavailable; skipping");
            return Ok(());
        }
        let mut child = std::process::Command::new("sudo")
            .args(["-n", "sh", "-c", "echo $$; exec sleep 60"])
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().expect("piped stdout")).read_line(&mut line)?;
        let pid: u32 = line.trim().parse()?;
        let details = describe_local(pid)?;
        assert_eq!(details.uid, 0);
        assert_eq!(details.command, "sleep");
        if !details.signals {
            let _ = std::process::Command::new("sudo")
                .args(["-n", "kill", &pid.to_string()])
                .status();
            child.wait()?;
            return Ok(());
        }
        let target = details.target(Signal::Term);
        let refused = signal_local(&target)?.unwrap_err();
        assert!(refused.contains("End as administrator"), "{refused}");
        let output = std::process::Command::new("sudo")
            .args(["-n", "python3", "-I", "-c", HELPER])
            .arg(serde_json::json!({"action": "signal", "target": target}).to_string())
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(receipt(&String::from_utf8(output.stdout)?, &target)?.exited);
        child.wait()?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn running_as_root() -> bool {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status
                    .lines()
                    .find(|line| line.starts_with("Uid:"))
                    .and_then(|line| line.split_whitespace().nth(2).map(|uid| uid == "0"))
            })
            .unwrap_or(false)
    }

    #[test]
    fn sudo_failures_keep_only_the_helper_message() {
        let error = helper_message(anyhow::anyhow!(
            "End process command failed (exit 3): The process has exited; refresh the list"
        ));
        assert_eq!(
            error.to_string(),
            "The process has exited; refresh the list"
        );
        let traceback = "End process command failed (exit 1): Traceback\nValueError: x";
        assert_eq!(
            helper_message(anyhow::anyhow!(traceback)).to_string(),
            traceback
        );
    }

    #[test]
    fn the_helper_command_quotes_its_request() -> Result<()> {
        let script = command(&serde_json::json!({"action": "describe", "pid": 7}))?;
        assert!(script.starts_with("# arcnix:process-actions\n"));
        assert!(script.contains("\nrequest='{\"action\":\"describe\",\"pid\":7}'\n"));
        Ok(())
    }
}
