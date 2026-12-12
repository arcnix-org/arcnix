//! Runs a server app's script as administrator: as root directly, otherwise
//! through sudo, first without a password and then with one the user types.
//! The password travels on standard input only and is removed from any error
//! text, and sudo's own refusals come back as [`Access`] so a window can ask
//! for the password instead of showing an error.
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use zeroize::Zeroizing;

use crate::connection::remote::{CommandStream, RemoteSession};

/// How the account reaches root.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Access {
    #[default]
    Granted,
    /// sudo wants a password; `error` explains a rejected one.
    PasswordRequired { error: String },
    /// The account can't become root.
    Unavailable(String),
}

/// What a script printed, or why sudo didn't run it.
#[derive(Debug, PartialEq, Eq)]
pub enum Ran {
    Output(String),
    Refused(Access),
}

pub struct Request<'a> {
    /// Names the app in messages, such as "Firewall".
    pub label: &'a str,
    pub script: String,
    pub root: bool,
    pub sudo: bool,
    pub password: Option<&'a str>,
    pub limit: usize,
    pub timeout: Duration,
}

/// Whether a typed sudo password can be sent on one line of standard input.
pub fn password_valid(password: &str) -> bool {
    password.len() <= 1024 && !password.contains(['\0', '\r', '\n'])
}

pub fn run(session: &RemoteSession, request: Request<'_>, cancel: &AtomicBool) -> Result<Ran> {
    let label = request.label;
    let password = request.password.filter(|p| !p.is_empty());
    if let Some(password) = password {
        ensure!(password_valid(password), "Invalid administrator password");
    }
    let execution = crate::automation::operations::shell_execution(
        &crate::automation::operations::Plan {
            label: label.into(),
            script: request.script,
            administrator: true,
            is_root: request.root,
            sudo_available: request.sudo,
        },
        password.is_some(),
    )?;
    // sudo prints its refusals in the session's language; read them in English.
    let command = execution
        .command
        .strip_prefix("# arcnix:operations:execute\n")
        .map(|rest| format!("# arcnix:operations:execute\nexport LC_ALL=C\n{rest}"))
        .ok_or_else(|| anyhow::anyhow!("Invalid administrator command"))?;
    let secret = Zeroizing::new(format!("{}\n", password.unwrap_or_default()));
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let output = session.exec_stream_checked(
        &command,
        execution.use_stdin_password.then_some(secret.as_bytes()),
        request.timeout,
        Some(cancel),
        false,
        |stream, bytes| {
            ensure!(!cancel.load(Ordering::Acquire), "{label} request cancelled");
            if matches!(stream, CommandStream::Stdout) {
                ensure!(
                    stdout.len() + bytes.len() <= request.limit,
                    "{label} response exceeded its limit"
                );
                stdout.extend_from_slice(bytes);
            } else {
                // Keep the tail; a long traceback must not hide the error.
                stderr.extend_from_slice(bytes);
                let excess = stderr.len().saturating_sub(16 * 1024);
                stderr.drain(..excess);
            }
            Ok(())
        },
    );
    let output = redact(output, password)?;
    if output.exit_code != 0 {
        let errors = String::from_utf8_lossy(&stderr);
        if let Some(access) = sudo_refusal(label, &errors, password.is_some()) {
            return Ok(Ran::Refused(access));
        }
        bail!(
            "{label} command failed (exit {}): {}",
            output.exit_code,
            last_lines(&redact_text(&errors, password))
        );
    }
    Ok(Ran::Output(String::from_utf8(stdout)?))
}

/// Recognizes the refusals of sudo and sudo-rs.
pub fn sudo_refusal(label: &str, errors: &str, password: bool) -> Option<Access> {
    let errors = errors.trim();
    if errors.contains("is not in the sudoers file")
        || errors.contains("is not allowed to execute")
        || errors.contains("is not allowed to authenticate as")
        || errors.contains("I'm afraid I can't do that")
        || errors.contains("may not run sudo")
    {
        return Some(Access::Unavailable(format!(
            "This account isn't allowed to run {label} commands with sudo."
        )));
    }
    if !password
        && (errors.contains("a password is required")
            || errors.contains("interactive authentication is required"))
    {
        return Some(Access::PasswordRequired {
            error: String::new(),
        });
    }
    if password
        && (errors.contains("incorrect password")
            || errors.contains("Sorry, try again")
            || errors.contains("Incorrect authentication attempt")
            || errors.contains("incorrect authentication attempts")
            || errors.contains("Authentication failed, try again")
            || errors.contains("Authentication required but not attempted")
            || errors.contains("no password was provided"))
    {
        return Some(Access::PasswordRequired {
            error: "The administrator password was not accepted.".into(),
        });
    }
    None
}

fn last_lines(text: &str) -> String {
    let lines: Vec<&str> = text.trim().lines().collect();
    lines[lines.len().saturating_sub(4)..].join("\n")
}

pub fn redact_text(text: &str, password: Option<&str>) -> String {
    crate::maintenance::configuration_compare::redact_text(
        text,
        &[password.unwrap_or_default()],
        4096,
    )
    .0
}

/// Removes the password from an error, keeping a lost connection
/// recognizable as one.
pub fn redact<T>(result: Result<T>, password: Option<&str>) -> Result<T> {
    result.map_err(|error| {
        let connection_lost = crate::connection::transport_error::is_connection_error(&error);
        let message = redact_text(&format!("{error:#}"), password);
        if connection_lost {
            anyhow::Error::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                message,
            ))
        } else {
            anyhow::anyhow!(message)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_sudo_refusals() {
        assert_eq!(
            sudo_refusal("Firewall", "sudo: a password is required\n", false),
            Some(Access::PasswordRequired {
                error: String::new()
            })
        );
        assert_eq!(
            sudo_refusal(
                "Firewall",
                "sudo: interactive authentication is required",
                false
            ),
            Some(Access::PasswordRequired {
                error: String::new()
            })
        );
        assert!(matches!(
            sudo_refusal("Firewall", "sudo: 1 incorrect password attempt", true),
            Some(Access::PasswordRequired { error }) if !error.is_empty()
        ));
        assert!(matches!(
            sudo_refusal(
                "Firewall",
                "sudo: Authentication failed, try again.\nsudo: Incorrect authentication attempt",
                true
            ),
            Some(Access::PasswordRequired { error }) if !error.is_empty()
        ));
        assert!(matches!(
            sudo_refusal("Firewall", "alice is not in the sudoers file.", false),
            Some(Access::Unavailable(message)) if message.contains("Firewall")
        ));
        assert!(matches!(
            sudo_refusal(
                "Fail2ban",
                "Sorry, try again.\nsudo: 1 incorrect password attempt\n",
                true
            ),
            Some(Access::PasswordRequired { error }) if !error.is_empty()
        ));
        assert_eq!(
            sudo_refusal("Fail2ban", "ERROR  NOK: ('sshd',)", true),
            None
        );
        assert_eq!(
            sudo_refusal("Firewall", "ERROR: problem running", false),
            None
        );
        assert_eq!(
            sudo_refusal("Firewall", "a password is required", true),
            None
        );
    }

    #[test]
    fn validates_passwords() {
        assert!(password_valid("correct horse"));
        assert!(!password_valid("two\nlines"));
        assert!(!password_valid(&"x".repeat(1025)));
    }
}
