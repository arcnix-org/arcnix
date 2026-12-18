//! Target OS detection for authenticated SSH sessions.
use anyhow::{Context, Result, ensure};
use base64::Engine;
use serde::de::DeserializeOwned;

use super::remote::RemoteSession;
use crate::config::model::CommandOutput;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostOs {
    Linux,
    MacOs,
    Windows,
    Unknown,
}

#[derive(Debug, PartialEq, Eq)]
pub struct UnsupportedHostCapability {
    pub os: HostOs,
    pub capability: &'static str,
}

impl std::fmt::Display for UnsupportedHostCapability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let platform = match self.os {
            HostOs::Linux => "Linux",
            HostOs::MacOs => "macOS",
            HostOs::Windows => "Windows",
            HostOs::Unknown => "an unrecognized SSH environment",
        };
        write!(f, "{} is unavailable on {platform}", self.capability)
    }
}

impl std::error::Error for UnsupportedHostCapability {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction {
    Restart,
    ShutDown,
}

impl PowerAction {
    pub fn key(self) -> &'static str {
        match self {
            Self::Restart => "restart",
            Self::ShutDown => "shutdown",
        }
    }

    pub(crate) fn windows_flag(self) -> &'static str {
        match self {
            Self::Restart => "/r",
            Self::ShutDown => "/s",
        }
    }

    pub(crate) fn unix_command(self, os: HostOs) -> Result<String> {
        let (bsd_flag, linux_flag, verb) = match self {
            Self::Restart => ("-r", "-r", "reboot"),
            Self::ShutDown => ("-h", "-P", "poweroff"),
        };
        match os {
            HostOs::Linux => Ok(format!(
                r#"if [ "$(id -u)" != 0 ] && sudo -n -l /sbin/shutdown {linux_flag} now >/dev/null 2>&1; then
    exec sudo -n /sbin/shutdown {linux_flag} now
fi
if command -v systemctl >/dev/null 2>&1; then exec systemctl --no-ask-password {verb}; fi
exec /sbin/{verb}"#
            )),
            HostOs::MacOs => Ok(format!(
                "exec /usr/bin/sudo -n /sbin/shutdown {bsd_flag} now"
            )),
            os => Err(UnsupportedHostCapability {
                os,
                capability: "Power controls",
            }
            .into()),
        }
    }
}

impl RemoteSession {
    pub fn system_power(&self, action: PowerAction) -> Result<()> {
        let os = self.host_os()?;
        let command = if os == HostOs::Windows {
            powershell_command(&format!(
                r#"& "$env:SystemRoot\System32\shutdown.exe" {} /t 0
exit $LASTEXITCODE"#,
                action.windows_flag()
            ))
        } else {
            format!(
                "# arcnix:desktop:{}\n/bin/sh -c {}",
                action.key(),
                crate::automation::remote_tasks::quote(&action.unix_command(os)?)
            )
        };
        checked_host_command(self, &command, action.key())?;
        Ok(())
    }

    /// Probe on first use, then reuse the answer for the life of this connection.
    /// An unavailable command channel does not prevent use of SFTP.
    pub fn host_os(&self) -> Result<HostOs> {
        if let Some(&os) = self.host_os.get() {
            return Ok(os);
        }
        let os = match probe(self, "uname -s")?.as_deref() {
            Some("Linux") => HostOs::Linux,
            Some("Darwin") => HostOs::MacOs,
            _ => {
                let windows = powershell_command(
                    "if ([Environment]::OSVersion.Platform -eq 'Win32NT') { 'ARCNIX_WINDOWS_HOST_V1' }",
                );
                if probe(self, &windows)?.as_deref() == Some("ARCNIX_WINDOWS_HOST_V1") {
                    HostOs::Windows
                } else {
                    HostOs::Unknown
                }
            }
        };
        Ok(*self.host_os.get_or_init(|| os))
    }

    /// Whether this connection runs commands at all. Some SSH servers authenticate and then run
    /// none: a Git-only host such as GitHub, or an account bound to one forced command. Asked with
    /// [`Self::host_os`]'s probes; only a lost connection is an error, never a command that was
    /// refused or failed.
    pub fn command_shell(&self) -> Result<bool> {
        if self.host_os.get().is_some_and(|os| *os != HostOs::Unknown) {
            return Ok(true);
        }
        if probe(self, "uname -s")?.is_some_and(|name| system_name(&name)) {
            return Ok(true);
        }
        let windows = powershell_command(
            "if ([Environment]::OSVersion.Platform -eq 'Win32NT') { 'ARCNIX_WINDOWS_HOST_V1' }",
        );
        Ok(probe(self, &windows)?.as_deref() == Some("ARCNIX_WINDOWS_HOST_V1"))
    }

    pub(crate) fn require_linux_capability(&self, capability: &'static str) -> Result<()> {
        let os = self.host_os()?;
        if os != HostOs::Linux {
            return Err(UnsupportedHostCapability { os, capability }.into());
        }
        Ok(())
    }
}

/// What `uname -s` prints: one word such as `Linux`, `Darwin`, `FreeBSD` or `MINGW64_NT-10.0`.
/// A host that refuses commands answers with a sentence, if anything.
fn system_name(output: &str) -> bool {
    let mut chars = output.chars();
    output.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn probe(session: &RemoteSession, command: &str) -> Result<Option<String>> {
    // The probes read nothing; closing their input ends one a server runs as something else.
    match session.exec_without_input(command) {
        Ok(output) if output.exit_code == 0 => Ok(Some(output.stdout.trim().to_owned())),
        Err(error) if crate::connection::transport_error::is_connection_error(&error) => Err(error),
        _ => Ok(None),
    }
}

pub(crate) fn powershell_command(script: &str) -> String {
    encoded_powershell_command("powershell.exe", script)
}

fn encoded_powershell_command(executable: &str, script: &str) -> String {
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    // The command line has the same interpretation in cmd and PowerShell.
    format!("{executable} -NoLogo -NoProfile -NonInteractive -EncodedCommand {encoded}")
}

/// Encode an argument as data. PowerShell also treats Unicode quotation marks as syntax.
pub(crate) fn powershell_literal(value: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(value);
    format!("[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}'))")
}

pub(crate) fn checked_host_command(
    remote: &RemoteSession,
    command: &str,
    capability: &'static str,
) -> Result<CommandOutput> {
    let output = crate::desktop::server_apps::execute_lossy(remote, command, 4 * 1024 * 1024)?;
    ensure!(
        output.exit_code == 0,
        "{capability} failed (exit {}). {}",
        output.exit_code,
        output.stderr.trim().chars().take(1024).collect::<String>()
    );
    Ok(output)
}

pub(crate) fn powershell_json<T: DeserializeOwned>(
    remote: &RemoteSession,
    script: &str,
    capability: &'static str,
) -> Result<T> {
    powershell_json_with(remote, script, capability, "powershell.exe")
}

pub(crate) fn powershell7_json<T: DeserializeOwned>(
    remote: &RemoteSession,
    script: &str,
    capability: &'static str,
) -> Result<T> {
    powershell_json_with(remote, script, capability, "pwsh.exe")
}

pub(crate) fn powershell_json_script(script: &str) -> String {
    format!(
        "$ErrorActionPreference='Stop'\n$ProgressPreference='SilentlyContinue'\n$WarningPreference='SilentlyContinue'\n[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)\n{script}\n[Console]::WriteLine('ARCNIX_HOST_JSON_V1')\n[Console]::WriteLine((ConvertTo-Json -InputObject $result -Compress -Depth 6))"
    )
}

fn powershell_json_with<T: DeserializeOwned>(
    remote: &RemoteSession,
    script: &str,
    capability: &'static str,
    executable: &str,
) -> Result<T> {
    let command = encoded_powershell_command(executable, &powershell_json_script(script));
    // Windows OpenSSH can pass commands through cmd.exe.
    ensure!(
        command.len() < 8191,
        "Windows command exceeds the shell limit"
    );
    let output = checked_host_command(remote, &command, capability)?;
    parse_powershell_json(&output.stdout, capability)
}

pub(crate) fn parse_powershell_json<T: DeserializeOwned>(
    output: &str,
    capability: &'static str,
) -> Result<T> {
    let (header, payload) = output
        .trim()
        .split_once('\n')
        .context("Missing Windows command response")?;
    ensure!(
        header.trim_end() == "ARCNIX_HOST_JSON_V1",
        "Unrecognized Windows command response"
    );
    serde_json::from_str(payload).with_context(|| format!("Invalid Windows {capability} response"))
}
