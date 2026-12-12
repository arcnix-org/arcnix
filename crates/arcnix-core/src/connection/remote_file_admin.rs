//! Retry a specific file operation through the authenticated account's sudo policy.
use base64::engine::general_purpose::STANDARD;
use serde::Serialize;
use serde::de::DeserializeOwned;
use zeroize::Zeroizing;

use super::*;
use crate::connection::file_capabilities::{FileErrorKind, VersionConflict};
use crate::files::text_files::{Document, Version};

#[derive(Debug)]
pub(super) struct SavePublished;

impl std::fmt::Display for SavePublished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("File was saved, but the new version could not be read")
    }
}

pub fn file_permission_denied(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SavePublished>().is_none()
        && error.chain().any(|cause| {
            cause
                .downcast_ref::<ssh2::Error>()
                .is_some_and(|e| e.code() == ErrorCode::SFTP(3))
                || cause
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
        })
}

#[derive(Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
enum Request<'a> {
    Read {
        path: &'a str,
    },
    Manage {
        action: &'a FileAction,
        targets: &'a [crate::files::deletion::Target],
        /// Archive support for the helper, kept out of the command so it stays
        /// within the SSH request size limit; covered by the request digest.
        #[serde(skip_serializing_if = "Option::is_none")]
        extension: Option<&'static str>,
    },
    Permissions {
        targets: &'a [crate::files::deletion::Target],
        change: &'a crate::files::permissions::Change,
        preview: bool,
        extension: &'static str,
    },
    Delete {
        targets: &'a [crate::files::deletion::Target],
    },
    Save {
        path: &'a str,
        version: &'a Version,
        data: &'a str,
    },
}

#[derive(Debug)]
pub struct SudoPasswordRequired;
impl std::fmt::Display for SudoPasswordRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This operation requires a sudo password")
    }
}
impl std::error::Error for SudoPasswordRequired {}

/// The file helper could not start on the server: no Python 3, an old Python,
/// no command execution (SFTP-only accounts) or an incompatible login shell.
#[derive(Debug)]
pub struct HelperUnavailable(String);
impl std::fmt::Display for HelperUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This operation requires Python 3 on the server")?;
        if !self.0.is_empty() {
            write!(f, " ({})", self.0)?;
        }
        Ok(())
    }
}
impl std::error::Error for HelperUnavailable {}

/// Written by the helper to stderr in user mode when it starts and while it
/// runs; see `check_client` in `remote_file_admin.py`.
const HEARTBEAT: char = '\u{6}';

/// A permission change to retry through sudo after the SSH user was denied.
#[derive(Clone)]
pub struct PermissionsRetry {
    pub preview: bool,
    pub targets: Vec<crate::files::deletion::Target>,
    pub change: crate::files::permissions::Change,
    stage: String,
    pub needs_password: bool,
}

#[derive(Clone)]
pub struct ManagedFileRetry {
    pub action: FileAction,
    pub targets: Vec<crate::files::deletion::Target>,
    stage: String,
    pub needs_password: bool,
}

#[derive(Clone)]
pub struct AdminTextRetry {
    pub path: String,
    stage: String,
    pub needs_password: bool,
}

const PERMISSIONS_EXTENSION: &str = include_str!("remote_permissions.py");

/// The helper prints its JSON result on one line, last; a login shell may
/// print a banner before it.
fn last_line(output: &str) -> &str {
    output
        .trim_end()
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .trim()
}

pub(super) const PROMPT: &str = "ARCNIX_SUDO_PASSWORD:";

#[derive(serde::Deserialize)]
struct Failure {
    #[serde(rename = "fileError")]
    kind: FileErrorKind,
    message: String,
}

/// Only surface a helper record. Raw sudo diagnostics can contain the command.
pub(super) fn admin_failure(stderr: &str, password: &str) -> anyhow::Error {
    let Ok(Failure { kind, mut message }) = serde_json::from_str(last_line(stderr)) else {
        if password.is_empty() && stderr.contains(PROMPT) {
            return SudoPasswordRequired.into();
        }
        return anyhow::anyhow!("The server could not authorize the administrator file operation");
    };
    if !password.is_empty() {
        message = message.replace(password, "[redacted]");
    }
    match kind {
        FileErrorKind::NotFound => io::Error::new(io::ErrorKind::NotFound, message).into(),
        FileErrorKind::PermissionDenied => {
            io::Error::new(io::ErrorKind::PermissionDenied, message).into()
        }
        FileErrorKind::Conflict => {
            anyhow::Error::new(VersionConflict("File version conflict")).context(message)
        }
        _ => anyhow::Error::msg(message),
    }
}

fn archive_source(action: &FileAction) -> Option<&'static str> {
    matches!(
        action,
        FileAction::Compress(_) | FileAction::CompressTarGz(_) | FileAction::Extract(_)
    )
    .then_some(include_str!("remote_archive.py"))
}

fn admin_command(stage: &str, digest: &str) -> String {
    let program = shell_path(include_str!("remote_file_admin.py"));
    format!(
        "/usr/bin/python3 -I -c {program} {} {}",
        shell_path(stage),
        shell_path(digest)
    )
}

impl RemoteSession {
    pub fn prepare_admin_page(&self, path: &str) -> Result<AdminTextRetry> {
        validate_path(path)?;
        self.check_sudo_command(&super::file_pager::command(path))?;
        Ok(AdminTextRetry {
            path: path.into(),
            stage: String::new(),
            needs_password: false,
        })
    }

    fn admin_stage(&self) -> Result<String> {
        let home = path_string(&self.sftp()?.realpath(Path::new("."))?)?;
        remote_partial(&format!("{}/request", home.trim_end_matches('/')))
    }

    pub fn prepare_managed_retry(
        &self,
        action: FileAction,
        paths: Vec<String>,
    ) -> Result<ManagedFileRetry> {
        let sftp = self.sftp()?;
        let targets = paths
            .into_iter()
            .map(|path| {
                let info = sftp.lstat(Path::new(&path))?;
                ensure!(
                    info.is_file() || info.is_dir(),
                    "Source changed; refresh and select it again"
                );
                Ok(crate::files::deletion::Target {
                    path,
                    directory: info.is_dir(),
                    symlink: false,
                    size: info.size.unwrap_or_default(),
                    modified: info.mtime,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let stage = self.admin_stage()?;
        self.check_admin_policy(
            &stage,
            Request::Manage {
                action: &action,
                targets: &targets,
                extension: archive_source(&action),
            },
        )?;
        Ok(ManagedFileRetry {
            action,
            targets,
            stage,
            needs_password: false,
        })
    }

    pub fn prepare_admin_read(&self, path: &str) -> Result<AdminTextRetry> {
        self.prepare_admin_text(path, Request::Read { path })
    }

    pub fn prepare_admin_save(&self, document: &Document, content: &str) -> Result<AdminTextRetry> {
        let data = Zeroizing::new(STANDARD.encode(document.encode(content)?));
        self.prepare_admin_text(
            &document.path,
            Request::Save {
                path: &document.path,
                version: &document.version,
                data: &data,
            },
        )
    }

    fn prepare_admin_text(&self, path: &str, request: Request<'_>) -> Result<AdminTextRetry> {
        validate_path(path)?;
        let stage = self.admin_stage()?;
        self.check_admin_policy(&stage, request)?;
        Ok(AdminTextRetry {
            path: path.to_owned(),
            stage,
            needs_password: false,
        })
    }

    pub fn read_text_as_admin(
        &self,
        retry: &AdminTextRetry,
        password: &str,
        cancel: &AtomicBool,
        check: impl Fn() -> Result<()>,
    ) -> Result<Document> {
        #[derive(serde::Deserialize)]
        struct Response {
            data: String,
            version: Version,
        }
        let response: Response = self.run_file_admin_at(
            Request::Read { path: &retry.path },
            &retry.stage,
            password,
            cancel,
            &check,
        )?;
        let bytes = STANDARD.decode(&response.data)?;
        let version = response.version;
        let mut document =
            Document::decode(retry.path.clone(), bytes, version.modified, version.mode)?;
        ensure!(
            version.hash == document.version.hash && version.size == document.version.size,
            "Invalid administrator read response"
        );
        document.version = version;
        Ok(document)
    }

    fn check_admin_policy(&self, stage: &str, request: Request<'_>) -> Result<()> {
        let data = Zeroizing::new(serde_json::to_vec(&request)?);
        ensure!(data.len() <= 8 * 1024 * 1024, "File selection is too large");
        let command = admin_command(stage, &format!("{:x}", Sha256::digest(&data)));
        self.check_sudo_command(&command)
    }

    pub(super) fn check_sudo_command(&self, command: &str) -> Result<()> {
        // Query precisely the command we would execute. Listing privileges can
        // itself require authentication. An unanswered prompt is inconclusive.
        let probe = format!(
            "export LC_ALL=C
test \"$(id -u)\" != 0 || exit 80
test -x /usr/bin/sudo || exit 81
test -x /usr/bin/python3 || exit 82
exec /usr/bin/sudo -k -S -p '{PROMPT}' -l -- {command} </dev/null"
        );
        let result = self.exec(&probe)?;
        match result.exit_code {
            0 => (),
            80 => bail!("The SSH account is already root"),
            81 => bail!("sudo is unavailable on this server"),
            82 => bail!("Administrator file operations require Python 3 on this server"),
            _ if result.stderr.contains(PROMPT) => (),
            _ => bail!("The server declined the sudo policy check for this file operation"),
        }
        Ok(())
    }

    pub fn manage_files_as_admin(
        &self,
        retry: &ManagedFileRetry,
        password: &str,
        check: impl Fn() -> Result<()>,
    ) -> Result<()> {
        self.run_file_admin_at(
            Request::Manage {
                action: &retry.action,
                targets: &retry.targets,
                extension: archive_source(&retry.action),
            },
            &retry.stage,
            password,
            &AtomicBool::new(false),
            &check,
        )
    }

    pub fn delete_as_admin(
        &self,
        targets: &[crate::files::deletion::Target],
        password: &str,
        cancel: &AtomicBool,
        check: impl Fn() -> Result<()>,
    ) -> Result<usize> {
        self.run_file_admin(Request::Delete { targets }, password, cancel, &check)
    }

    pub fn save_text_as_admin(
        &self,
        retry: &AdminTextRetry,
        document: &Document,
        content: &str,
        password: &str,
        cancel: &AtomicBool,
        check: impl Fn() -> Result<()>,
    ) -> Result<Document> {
        let bytes = document.encode(content)?;
        let data = Zeroizing::new(STANDARD.encode(&bytes));
        ensure!(retry.path == document.path, "Save target changed");
        let version = self.run_file_admin_at(
            Request::Save {
                path: &document.path,
                version: &document.version,
                data: &data,
            },
            &retry.stage,
            password,
            cancel,
            &check,
        )?;
        Ok(Document {
            version,
            content: content.to_owned(),
            ..document.clone()
        })
    }

    fn stage_request(
        &self,
        stage: &str,
        request: &[u8],
        check: &impl Fn() -> Result<()>,
    ) -> Result<()> {
        let mut file = self.sftp()?.open_mode(
            Path::new(stage),
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUSIVE,
            0o600,
            OpenType::File,
        )?;
        for chunk in request.chunks(32768) {
            check()?;
            file.write_all(chunk)?;
        }
        file.close()?;
        check()
    }

    /// Runs an archive action through the file helper as the SSH user, without
    /// sudo. A permission error is reported like an SFTP denial, so the caller
    /// can offer the administrator retry. When the helper cannot start at all
    /// the error is `HelperUnavailable`, so ZIPs can fall back to SFTP. The
    /// helper's heartbeat lets `check` stop a long operation.
    pub(super) fn run_file_helper_as_user(
        &self,
        action: &FileAction,
        targets: &[crate::files::deletion::Target],
        check: &impl Fn() -> Result<()>,
    ) -> Result<()> {
        self.run_file_helper(
            Request::Manage {
                action,
                targets,
                extension: archive_source(action),
            },
            check,
        )
    }

    /// Changes permissions and ownership through the file helper as the SSH
    /// user. With `preview`, only counts the entries the change would visit.
    pub fn change_permissions(
        &self,
        targets: &[crate::files::deletion::Target],
        change: &crate::files::permissions::Change,
        preview: bool,
        check: &impl Fn() -> Result<()>,
    ) -> Result<crate::files::permissions::Counts> {
        change.validate()?;
        self.run_file_helper(
            Request::Permissions {
                targets,
                change,
                preview,
                extension: PERMISSIONS_EXTENSION,
            },
            check,
        )
    }

    pub fn prepare_permissions_retry(
        &self,
        targets: Vec<crate::files::deletion::Target>,
        change: crate::files::permissions::Change,
        preview: bool,
    ) -> Result<PermissionsRetry> {
        change.validate()?;
        let stage = self.admin_stage()?;
        self.check_admin_policy(
            &stage,
            Request::Permissions {
                targets: &targets,
                change: &change,
                preview,
                extension: PERMISSIONS_EXTENSION,
            },
        )?;
        Ok(PermissionsRetry {
            preview,
            targets,
            change,
            stage,
            needs_password: false,
        })
    }

    pub fn change_permissions_as_admin(
        &self,
        retry: &PermissionsRetry,
        password: &str,
        cancel: &AtomicBool,
        check: impl Fn() -> Result<()>,
    ) -> Result<crate::files::permissions::Counts> {
        self.run_file_admin_at(
            Request::Permissions {
                targets: &retry.targets,
                change: &retry.change,
                preview: retry.preview,
                extension: PERMISSIONS_EXTENSION,
            },
            &retry.stage,
            password,
            cancel,
            &check,
        )
    }

    fn run_file_helper<T: DeserializeOwned>(
        &self,
        request: Request<'_>,
        check: &impl Fn() -> Result<()>,
    ) -> Result<T> {
        let request = serde_json::to_vec(&request)?;
        ensure!(
            request.len() <= 8 * 1024 * 1024,
            "File selection is too large"
        );
        let stage = self.admin_stage()?;
        let result = self.stage_request(&stage, &request, check).and_then(|()| {
            let program = shell_path(include_str!("remote_file_admin.py"));
            let digest = format!("{:x}", Sha256::digest(&request));
            let command = format!(
                "# arcnix:files:helper\nexport LC_ALL=C; command -v python3 >/dev/null 2>&1 || exit 82; exec python3 -I -c {program} --user {} {}",
                shell_path(&stage),
                shell_path(&digest)
            );
            let mut started = false;
            let output = match self.exec_stream_checked(
                &command,
                None,
                Duration::from_secs(3600),
                None,
                true,
                |stream, bytes| {
                    if matches!(stream, CommandStream::Stderr) && bytes.contains(&(HEARTBEAT as u8)) {
                        started = true;
                    }
                    check()
                },
            ) {
                Ok(output) => output,
                // The account may not allow commands at all (SFTP only).
                Err(error)
                    if !started && check().is_ok() && !crate::connection::transport_error::is_connection_error(&error) =>
                {
                    return Err(HelperUnavailable(format!("{error:#}")).into());
                }
                Err(error) => return Err(error),
            };
            let message = output.stderr.replace(HEARTBEAT, "");
            let message = message.trim();
            match output.exit_code {
                0 => serde_json::from_str(last_line(&output.stdout))
                    .context("Invalid file helper response"),
                82 => Err(HelperUnavailable(String::new()).into()),
                // Failing before its first heartbeat: an old Python or a shell
                // that cannot run the command, not a failed file operation.
                _ if !started => Err(HelperUnavailable(message.to_owned()).into()),
                13 => Err(anyhow::Error::new(io::Error::from(io::ErrorKind::PermissionDenied))
                    .context(message.to_owned())),
                _ => bail!("{}", if message.is_empty() { "File operation failed" } else { message }),
            }
        });
        let _ = self.sftp()?.unlink(Path::new(&stage));
        result
    }

    fn run_file_admin<T: DeserializeOwned>(
        &self,
        request: Request<'_>,
        password: &str,
        cancel: &AtomicBool,
        check: &impl Fn() -> Result<()>,
    ) -> Result<T> {
        self.run_file_admin_at(request, &self.admin_stage()?, password, cancel, check)
    }

    fn run_file_admin_at<T: DeserializeOwned>(
        &self,
        request: Request<'_>,
        stage: &str,
        password: &str,
        cancel: &AtomicBool,
        check: &impl Fn() -> Result<()>,
    ) -> Result<T> {
        ensure!(
            password.len() <= 4095 && !password.contains(['\r', '\n', '\0']),
            "Invalid administrator password"
        );
        check()?;
        // A 1 MiB document expands to ~1.34 MiB of base64 plus its version.
        let response_limit = if matches!(request, Request::Read { .. }) {
            2 * crate::files::text_files::LIMIT
        } else {
            65536
        };
        // Archive work scales with the data; other requests are small.
        let timeout = if matches!(
            request,
            Request::Manage {
                extension: Some(_),
                ..
            } | Request::Permissions { .. }
        ) {
            Duration::from_secs(3600)
        } else {
            Duration::from_secs(90)
        };
        let request = Zeroizing::new(serde_json::to_vec(&request)?);
        ensure!(
            request.len() <= 8 * 1024 * 1024,
            "Administrator file request exceeds 8 MiB"
        );

        // Sudo stdin carries only the password. A private SFTP file carries the request.
        // Its digest binds the SSH shell to the same file namespace and request bytes.
        let sftp = self.sftp()?;
        let staged = self.stage_request(stage, &request, check);
        let result = staged.and_then(|()| {
            let helper = admin_command(stage, &format!("{:x}", Sha256::digest(&request)));
            // exec_stream_checked closes stdin after the optional password.
            let command = format!("# arcnix:files:administrator\nexport LC_ALL=C; exec /usr/bin/sudo -k -S -p '{PROMPT}' -- {helper}");
            let input = Zeroizing::new(format!("{password}\n"));
            let mut response = Zeroizing::new(Vec::new());
            let output = self.exec_stream_checked(
                &command,
                (!password.is_empty()).then_some(input.as_bytes()),
                timeout,
                Some(cancel),
                false,
                |stream, bytes| {
                    check()?;
                    if matches!(stream, CommandStream::Stdout) {
                        ensure!(response.len() + bytes.len() <= response_limit, "Administrator response is too large");
                        response.extend_from_slice(bytes);
                    }
                    Ok(())
                },
            )?;
            if output.exit_code != 0 {
                return Err(admin_failure(&output.stderr, password));
            }
            serde_json::from_str(last_line(&String::from_utf8_lossy(&response))).context("Invalid administrator file operation response")
        });
        // Preserve the operation result even if SFTP becomes unavailable during cleanup.
        let _ = sftp.unlink(Path::new(&stage));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_command_fits_the_ssh_request_limit() {
        // Some SSH servers refuse exec requests over 32 KiB. Archive support is
        // sent in the request file instead of growing the command.
        let command = admin_command("/home/user/.arcnix-0-0-0.part", &"0".repeat(64));
        assert!(command.len() < 30 * 1024, "{} bytes", command.len());
        assert!(archive_source(&FileAction::Extract("/srv".into())).is_some());
        assert!(archive_source(&FileAction::Copy(None)).is_none());
    }

    #[test]
    fn helper_failures_use_codes_and_redact_secrets() {
        for (code, expected) in [
            ("notFound", FileErrorKind::NotFound),
            ("permissionDenied", FileErrorKind::PermissionDenied),
            ("conflict", FileErrorKind::Conflict),
            ("unknown", FileErrorKind::Unknown),
        ] {
            let record =
                serde_json::json!({"fileError":code, "message":"无法读取\nsecret not found"});
            let error = admin_failure(&format!("banner\n{PROMPT}\n{record}\n"), "secret");
            assert_eq!(FileErrorKind::classify(&error), expected);
            assert_eq!(error.to_string(), "无法读取\n[redacted] not found");
        }
        assert!(admin_failure(PROMPT, "").is::<SudoPasswordRequired>());
        assert!(!admin_failure(PROMPT, "secret").is::<SudoPasswordRequired>());
        let denied = admin_failure("sudo: a password is required -I -c sensitive", "");
        assert!(!denied.is::<SudoPasswordRequired>());
        assert!(!denied.to_string().contains("sensitive"));
    }

    #[test]
    fn helper_results_are_read_from_the_last_line() {
        assert_eq!(last_line("null\n"), "null");
        assert_eq!(
            last_line("Welcome to the server\n{\"files\": 1}\n\n"),
            "{\"files\": 1}"
        );
        assert_eq!(last_line(""), "");
    }
}
