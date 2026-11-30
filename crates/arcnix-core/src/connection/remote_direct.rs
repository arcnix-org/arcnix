//! Direct server-to-server copies with rsync. The destination pulls the
//! source over SSH, so the bytes never pass through Arcnix:
//!
//! 1. The destination generates a temporary key pair in a private folder and trusts only the source
//!    host key Arcnix already verified.
//! 2. The source installs the public key in `authorized_keys` with a forced command
//!    (`remote_direct_serve.sh`), no forwarding, no PTY and no user rc, and an expiry after which
//!    the key cannot start a connection.
//! 3. A probe connection reports the destination's address as the source sees it; the key is then
//!    bound to that address (`from=`) and only serves the planned source read-only, with rsync's
//!    sender.
//! 4. rsync runs on the destination. Its wrapper writes a heartbeat so a closed channel (a cancel,
//!    or Arcnix going away) stops it.
//! 5. The key and both private folders are removed afterwards, whatever the outcome. Expired keys
//!    and old folders left by an interrupted run are removed by the next run.
//!
//! Any failure before rsync reports progress makes the copy unavailable, and
//! the caller falls back to relaying through Arcnix.
use base64::engine::general_purpose::STANDARD;

use super::*;
use crate::transfer::RelaySource;

/// Seconds during which the temporary key can start a connection.
const KEY_WINDOW: u32 = 900;
/// Without output for this long (the wrapper writes a heartbeat every second),
/// the copy's connection is considered lost.
const IDLE: Duration = Duration::from_secs(120);
const SERVE: &str = include_str!("remote_direct_serve.sh");
/// The heartbeat byte the copy wrapper writes to stderr.
const HEARTBEAT: u8 = 0x06;
/// The alias the source host key is stored under on the destination.
const ALIAS: &str = "arcnix-source";

/// The result of a direct copy that did not fail.
#[derive(Debug, PartialEq, Eq)]
pub enum DirectCopy {
    Copied,
    /// A check failed before anything was copied; relay instead.
    Unavailable(String),
}

/// Where and as whom the destination reaches the source's SSH server.
struct Address {
    host: String,
    port: u16,
    user: String,
}

impl Address {
    fn of(profile: &ServerProfile) -> Result<Self> {
        let safe = |value: &str, extra: &str| {
            !value.is_empty()
                && !value.starts_with('-')
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
        };
        ensure!(
            safe(&profile.host, ".-:"),
            "The source address cannot be used for a direct copy"
        );
        ensure!(
            safe(&profile.username, "._-"),
            "The source account name cannot be used for a direct copy"
        );
        Ok(Self {
            host: profile.host.clone(),
            port: profile.port,
            user: profile.username.clone(),
        })
    }
}

/// Private folders of the source (forced command) and the destination (key
/// pair). Distinct prefixes keep each side's sweep away from the other's
/// folders when one account is both.
const SOURCE_FOLDER: &str = "/tmp/arcnix-direct-source.";
const KEY_FOLDER: &str = "/tmp/arcnix-direct-key.";

/// A private folder made by a prepare step: `<prefix><10 chars>`.
fn private_folder(output: &str, prefix: &str) -> Result<String> {
    let folder = output.trim();
    let suffix = folder
        .strip_prefix(prefix)
        .context("Unexpected temporary folder")?;
    ensure!(
        suffix.len() == 10 && suffix.chars().all(|c| c.is_ascii_alphanumeric()),
        "Unexpected temporary folder"
    );
    Ok(folder.to_owned())
}

/// An `ssh-ed25519 <base64>` public key line, without its comment.
fn public_key(line: &str) -> Result<String> {
    let mut parts = line.split_whitespace();
    let (Some("ssh-ed25519"), Some(key)) = (parts.next(), parts.next()) else {
        bail!("Unexpected temporary public key");
    };
    ensure!(
        key.len() <= 128
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c)),
        "Unexpected temporary public key"
    );
    Ok(format!("ssh-ed25519 {key}"))
}

/// The destination's address as the source saw it, from the probe output.
fn probed_address(output: &str) -> Result<String> {
    let address = output
        .lines()
        .find_map(|line| line.strip_prefix("arcnix-direct "))
        .map(str::trim)
        .context("The source server did not answer the probe")?;
    ensure!(
        !address.is_empty()
            && address.len() <= 45
            && address
                .chars()
                .all(|c| c.is_ascii_hexdigit() || c == '.' || c == ':'),
        "The source server reported an unexpected address"
    );
    Ok(address.to_owned())
}

/// The byte count and percentage of the last complete `--info=progress2` line
/// in `text`, such as `  1,234,567  45%  10.00MB/s  0:00:01 (xfr#1, …)`.
fn parse_progress(text: &str) -> Option<(u64, u64)> {
    text.split(['\r', '\n']).rev().find_map(|line| {
        let mut fields = line.split_whitespace();
        let bytes = fields.next()?.replace(',', "").parse().ok()?;
        let percent = fields.next()?.strip_suffix('%')?.parse().ok()?;
        Some((bytes, percent))
    })
}

/// The SSH options both the probe and rsync use to reach the source: only
/// the temporary key, only the verified host key, no user configuration.
fn ssh_command(folder: &str, address: &Address, algorithms: &str) -> String {
    format!(
        "ssh -F /dev/null -T -i {folder}/key -o IdentitiesOnly=yes -o BatchMode=yes \
         -o StrictHostKeyChecking=yes -o UserKnownHostsFile={folder}/known_hosts \
         -o GlobalKnownHostsFile=/dev/null -o HostKeyAlias={ALIAS} \
         -o HostKeyAlgorithms={algorithms} -o HostName={} -o Port={} -o User={} \
         -o ConnectTimeout=15 -o ServerAliveInterval=15 -o ServerAliveCountMax=4",
        address.host, address.port, address.user
    )
}

/// Turns a failed check into an unavailable direct copy, except a cancel.
fn unavailable(error: anyhow::Error) -> Result<DirectCopy> {
    if error.is::<TransferCancelled>() {
        return Err(error);
    }
    Ok(DirectCopy::Unavailable(format!("{error:#}")))
}

/// The tail of a script's stderr, without heartbeats, for error messages.
fn reason(output: &CommandOutput, fallback: &str) -> String {
    let text = output.stderr.replace(HEARTBEAT as char, "");
    let text = text.trim();
    if text.is_empty() {
        format!("{fallback} (exit {})", output.exit_code)
    } else {
        text.lines()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Checks the destination's tools and folder, removes folders of interrupted
/// runs, and makes a private folder with a new key pair and the source's
/// verified host key. Prints the folder and the public key.
fn destination_prepare(folder: &str, known_host: &str) -> String {
    format!(
        "# arcnix:direct:destination-prepare\nset -eu\numask 077\n\
         for tool in rsync ssh ssh-keygen; do command -v \"$tool\" >/dev/null 2>&1 || {{ echo \"$tool is not installed on the destination server\" >&2; exit 81; }}; done\n\
         [ -d {folder} ] || {{ echo 'The destination folder does not exist' >&2; exit 82; }}\n\
         find /tmp/ -maxdepth 1 -name 'arcnix-direct-key.*' -type d -user \"$(id -u)\" -mmin +1440 -exec rm -rf {{}} + 2>/dev/null || true\n\
         dir=$(mktemp -d /tmp/arcnix-direct-key.XXXXXXXXXX)\n\
         ssh-keygen -q -t ed25519 -N '' -C arcnix-direct -f \"$dir/key\" >/dev/null\n\
         printf '%s\\n' {known} > \"$dir/known_hosts\"\n\
         printf '%s\\n' \"$dir\"\ncat \"$dir/key.pub\"",
        folder = shell_path(folder),
        known = shell_path(known_host),
    )
}

/// Runs rsync on the destination, pulling `name` from the source into
/// `folder`. A heartbeat on stderr stops rsync once the channel is closed, and
/// the private key folder is removed when the copy ends.
fn destination_copy(
    key_folder: &str,
    ssh: &str,
    name: &str,
    folder: &str,
    replace: bool,
) -> String {
    let destination = format!("{}/", folder.trim_end_matches('/'));
    format!(
        "# arcnix:direct:copy\nd={key}\ntrap 'rm -rf \"$d\"' EXIT\ntrap '' PIPE\n\
         unset RSYNC_PROTECT_ARGS RSYNC_OLD_ARGS RSYNC_RSH\n\
         rsync -rlpt --no-inc-recursive --info=progress2{keep} -e {ssh} {source} {destination} </dev/null &\n\
         pid=$!\n\
         while kill -0 \"$pid\" 2>/dev/null; do\n\
           printf '\\006' >&2 || {{ kill \"$pid\" 2>/dev/null; wait \"$pid\"; exit 130; }}\n\
           sleep 1\n\
         done\n\
         wait \"$pid\"",
        key = shell_path(key_folder),
        keep = if replace { "" } else { " --ignore-existing" },
        ssh = shell_path(ssh),
        source = shell_path(&format!("{ALIAS}:{name}")),
        destination = shell_path(&destination),
    )
}

/// Rewrites the source's authorized_keys with `awk {arguments}` through a
/// private file in the same folder and an atomic rename, so an interruption
/// never truncates it.
fn rewrite_keys(arguments: &str) -> String {
    format!(
        "tmp=$(mktemp \"$HOME/.ssh/.arcnix-keys.XXXXXX\")\n\
         if awk {arguments} \"$keys\" > \"$tmp\"; then mv -f \"$tmp\" \"$keys\"; else rm -f \"$tmp\"; exit 83; fi"
    )
}

/// Installs the temporary key on the source, unbound to an address, after
/// removing expired keys and folders of interrupted runs. Prints the private
/// folder holding the forced command.
fn source_prepare(parent: &str, name: &str, key: &str, marker: &str) -> String {
    let serve = SERVE
        .replace("@PARENT@", &shell_path(parent))
        .replace("@NAME@", &shell_path(name));
    let sweep = rewrite_keys(&format!(
        "-v now=\"$now\" {}",
        shell_path(
            "{ n = split($NF, p, \":\"); if (n == 3 && p[1] == \"arcnix-direct\" && p[3] ~ /^[0-9]+$/ && p[3] + 0 < now) next; print }"
        )
    ));
    format!(
        "# arcnix:direct:source-prepare\nset -eu\numask 077\n\
         command -v rsync >/dev/null 2>&1 || {{ echo 'rsync is not installed on the source server' >&2; exit 81; }}\n\
         [ -e {source} ] || {{ echo 'The source no longer exists' >&2; exit 82; }}\n\
         now=$(date +%s)\nkeys=\"$HOME/.ssh/authorized_keys\"\n\
         [ -d \"$HOME/.ssh\" ] || mkdir -m 700 \"$HOME/.ssh\"\n\
         [ -e \"$keys\" ] || {{ : > \"$keys\"; chmod 600 \"$keys\"; }}\n\
         [ -f \"$keys\" ] && [ ! -L \"$keys\" ] || {{ echo 'authorized_keys is not a regular file' >&2; exit 82; }}\n\
         {sweep}\n\
         find /tmp/ -maxdepth 1 -name 'arcnix-direct-source.*' -type d -user \"$(id -u)\" | while read -r old; do\n\
           expires=$(cat \"$old/expires\" 2>/dev/null) || expires=0\n\
           case $expires in ''|*[!0-9]*) expires=0;; esac\n\
           if [ \"$expires\" -lt \"$now\" ]; then rm -rf \"$old\"; fi\n\
         done\n\
         dir=$(mktemp -d /tmp/arcnix-direct-source.XXXXXXXXXX)\n\
         expires=$((now + {KEY_WINDOW}))\n\
         printf '%s\\n' \"$expires\" > \"$dir/expires\"\n\
         printf '%s' {serve} > \"$dir/serve\"\n\
         if [ -s \"$keys\" ] && [ -n \"$(tail -c 1 \"$keys\")\" ]; then printf '\\n' >> \"$keys\"; fi\n\
         printf '%s\\n' \"no-agent-forwarding,no-port-forwarding,no-pty,no-user-rc,no-X11-forwarding,command=\\\"/bin/sh $dir/serve\\\" \"{key}\" {marker}$expires\" >> \"$keys\"\n\
         printf '%s\\n' \"$dir\"",
        source = shell_path(&format!("{}/{name}", parent.trim_end_matches('/'))),
        serve = shell_path(&serve),
        key = shell_path(key),
    )
}

/// Binds the key to the address the probe reported and lets it serve rsync.
fn source_bind(marker: &str, address: &str, folder: &str) -> String {
    let bind = shell_path(&format!(
        "{{ if (index($NF, \"{marker}\") == 1) print \"from=\\\"{address}\\\",\" $0; else print }}"
    ));
    format!(
        "# arcnix:direct:source-bind\nset -eu\numask 077\nkeys=\"$HOME/.ssh/authorized_keys\"\n{}\n: > {}/ready",
        rewrite_keys(&bind),
        shell_path(folder)
    )
}

/// Removes the key and its folder from the source.
fn source_cleanup(marker: &str, folder: &str) -> String {
    let remove = rewrite_keys(&shell_path(&format!("index($NF, \"{marker}\") != 1")));
    format!(
        "# arcnix:direct:source-cleanup\numask 077\nkeys=\"$HOME/.ssh/authorized_keys\"\n\
         if [ -f \"$keys\" ] && [ ! -L \"$keys\" ]; then\n{remove}\nfi\nrm -rf {}",
        shell_path(folder)
    )
}

impl RemoteSession {
    /// The host key this session verified, as `(HostKeyAlgorithms, known_hosts
    /// key)`, for another server to trust exactly this key.
    fn verified_host_key(&self) -> Result<(String, String)> {
        let (blob, _) = self
            .session
            .host_key()
            .context("Server supplied no host key")?;
        let length = u32::from_be_bytes(
            blob.get(..4)
                .context("Malformed host key")?
                .try_into()
                .unwrap(),
        ) as usize;
        let kind = std::str::from_utf8(blob.get(4..4 + length).context("Malformed host key")?)?;
        ensure!(
            !kind.is_empty()
                && kind
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-@.".contains(c)),
            "Malformed host key"
        );
        let algorithms = if kind == "ssh-rsa" {
            "rsa-sha2-512,rsa-sha2-256,ssh-rsa".to_owned()
        } else {
            kind.to_owned()
        };
        Ok((
            algorithms,
            format!("{ALIAS} {kind} {}", STANDARD.encode(blob)),
        ))
    }

    /// Copies `source` on the `from` session into `folder` on this server with
    /// rsync running here, as described in the module documentation. This
    /// server reaches the source at `from_profile`'s address. With `replace`,
    /// files that differ from the source are replaced; otherwise existing
    /// files are kept.
    #[allow(clippy::too_many_arguments)]
    pub fn direct_copy(
        &self,
        from: &RemoteSession,
        from_profile: &ServerProfile,
        source: &RelaySource,
        folder: &str,
        replace: bool,
        cancel: &AtomicBool,
        progress: impl FnMut(u64, u64),
    ) -> Result<DirectCopy> {
        check_cancel(cancel)?;
        let checked = (|| {
            validate_path(&source.path)?;
            validate_path(folder)?;
            ensure!(
                folder.starts_with('/') && !folder.contains(['\n', '\r']),
                "The destination folder must be an absolute path"
            );
            let (parent, name) = source
                .path
                .rsplit_once('/')
                .filter(|(_, name)| !name.is_empty() && *name != "." && *name != "..")
                .context("Cannot copy a server's root folder directly")?;
            ensure!(
                source.path.starts_with('/') && !source.path.contains(['\n', '\r']),
                "The source must be an absolute path"
            );
            let parent = if parent.is_empty() { "/" } else { parent };
            Ok((
                parent.to_owned(),
                name.to_owned(),
                Address::of(from_profile)?,
                from.verified_host_key()?,
            ))
        })();
        let (parent, name, address, (algorithms, known_host)) = match checked {
            Ok(checked) => checked,
            Err(error) => return unavailable(error),
        };
        let prepared = self
            .exec(&destination_prepare(folder, &known_host))
            .and_then(|output| {
                ensure!(
                    output.exit_code == 0,
                    "{}",
                    reason(&output, "The destination server cannot run a direct copy")
                );
                let mut lines = output.stdout.lines();
                Ok((
                    private_folder(lines.next().unwrap_or_default(), KEY_FOLDER)?,
                    public_key(lines.next().unwrap_or_default())?,
                ))
            });
        let (key_folder, key) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return unavailable(error),
        };
        let ssh = ssh_command(&key_folder, &address, &algorithms);
        let result = self.direct_from_source(
            from,
            &ssh,
            &key_folder,
            &key,
            (&parent, &name),
            folder,
            replace,
            cancel,
            progress,
        );
        let _ = self.exec(&format!(
            "# arcnix:direct:destination-cleanup\nrm -rf {}",
            shell_path(&key_folder)
        ));
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn direct_from_source(
        &self,
        from: &RemoteSession,
        ssh: &str,
        key_folder: &str,
        key: &str,
        (parent, name): (&str, &str),
        folder: &str,
        replace: bool,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<DirectCopy> {
        let marker = format!("arcnix-direct:{}:", new_id());
        let prepared = from
            .exec(&source_prepare(parent, name, key, &marker))
            .and_then(|output| {
                ensure!(
                    output.exit_code == 0,
                    "{}",
                    reason(&output, "The source server cannot serve a direct copy")
                );
                private_folder(&output.stdout, SOURCE_FOLDER)
            });
        let source_folder = match prepared {
            Ok(folder) => folder,
            Err(error) => return unavailable(error),
        };
        let result = self.direct_copy_bound(
            from,
            ssh,
            key_folder,
            &source_folder,
            &marker,
            name,
            folder,
            replace,
            cancel,
            &mut progress,
        );
        let _ = from.exec(&source_cleanup(&marker, &source_folder));
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn direct_copy_bound(
        &self,
        from: &RemoteSession,
        ssh: &str,
        key_folder: &str,
        source_folder: &str,
        marker: &str,
        name: &str,
        folder: &str,
        replace: bool,
        cancel: &AtomicBool,
        progress: &mut impl FnMut(u64, u64),
    ) -> Result<DirectCopy> {
        // The probe checks the route, the host key and the key, and learns
        // the address to bind the key to.
        let probed = self
            .exec_stream_checked(
                &format!("# arcnix:direct:probe\n{ssh} {ALIAS} </dev/null"),
                None,
                Duration::from_secs(60),
                Some(cancel),
                true,
                |_, _| Ok(()),
            )
            .and_then(|output| {
                ensure!(
                    output.exit_code == 0,
                    "{}",
                    reason(
                        &output,
                        "The destination server cannot reach the source server"
                    )
                );
                probed_address(&output.stdout)
            });
        let address = match probed {
            Ok(address) => address,
            Err(error) => return unavailable(error),
        };
        let bound = from
            .exec(&source_bind(marker, &address, source_folder))
            .and_then(|output| {
                ensure!(
                    output.exit_code == 0,
                    "{}",
                    reason(&output, "Cannot restrict the temporary key")
                );
                Ok(())
            });
        if let Err(error) = bound {
            return unavailable(error);
        }
        let command = destination_copy(key_folder, ssh, name, folder, replace);
        let mut started = false;
        let mut pending = String::new();
        let output = self.exec_stream_idle(&command, IDLE, cancel, |stream, bytes| {
            if matches!(stream, CommandStream::Stdout) {
                pending.push_str(&String::from_utf8_lossy(bytes));
                if let Some(end) = pending.rfind(['\r', '\n']) {
                    if let Some((done, percent)) = parse_progress(&pending[..end]) {
                        started = true;
                        let total = if percent > 0 {
                            done.saturating_mul(100) / percent
                        } else {
                            0
                        };
                        progress(done, total.max(done));
                    }
                    pending.drain(..=end);
                }
            }
            Ok(())
        });
        let output = match output {
            Ok(output) => output,
            Err(error) if !started => return unavailable(error),
            Err(error) => return Err(error),
        };
        if output.exit_code == 0 {
            return Ok(DirectCopy::Copied);
        }
        let message = format!("rsync failed: {}", reason(&output, "rsync failed"));
        // Nothing was transferred: rsync could not start, so relaying may work.
        if !started {
            return Ok(DirectCopy::Unavailable(message));
        }
        bail!(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_last_progress_line() {
        let text = "          0   0%    0.00kB/s    0:00:00 (xfr#0, to-chk=0/2)\r\
                    \x20 1,048,576  50%    1.00MB/s    0:00:01 (xfr#1, to-chk=1/2)\r";
        assert_eq!(parse_progress(text), Some((1_048_576, 50)));
        assert_eq!(parse_progress("sending incremental file list\n"), None);
    }

    #[test]
    fn only_expected_helper_output_is_accepted() {
        assert!(private_folder("/tmp/arcnix-direct-key.AbC123xyz0\n", KEY_FOLDER).is_ok());
        for folder in [
            "/tmp/arcnix-direct-source.AbC123xyz0",
            "/tmp/arcnix-direct-key.short",
            "/tmp/arcnix-direct-key.AbC123xy;0",
            "/home/x",
        ] {
            assert!(private_folder(folder, KEY_FOLDER).is_err(), "{folder}");
        }
        assert_eq!(
            public_key("ssh-ed25519 AAAAC3Nza+/= arcnix-direct").unwrap(),
            "ssh-ed25519 AAAAC3Nza+/="
        );
        assert!(public_key("ssh-rsa AAAA").is_err());
        assert!(public_key("ssh-ed25519 AAAA\" x").is_err());
        assert_eq!(
            probed_address("arcnix-direct 10.0.0.2\n").unwrap(),
            "10.0.0.2"
        );
        assert_eq!(
            probed_address("arcnix-direct fe80::1\n").unwrap(),
            "fe80::1"
        );
        assert!(probed_address("arcnix-direct 10.0.0.2\" x\n").is_err());
        assert!(probed_address("hello\n").is_err());
    }

    #[test]
    fn source_addresses_are_safe_ssh_options() {
        let profile = |host: &str, user: &str| ServerProfile {
            host: host.into(),
            username: user.into(),
            port: 22,
            ..Default::default()
        };
        assert!(Address::of(&profile("db-1.example.com", "deploy")).is_ok());
        assert!(Address::of(&profile("fe80::1", "deploy")).is_ok());
        for (host, user) in [
            ("-oProxyCommand=x", "deploy"),
            ("host name", "deploy"),
            ("host", "a b"),
            ("host", "-l"),
            ("", "deploy"),
        ] {
            assert!(Address::of(&profile(host, user)).is_err(), "{host} {user}");
        }
    }

    /// Runs the forced command with a stand-in rsync that prints its
    /// arguments, as sshd would for `command`.
    #[cfg(unix)]
    fn serve(original: Option<&str>, ready: bool, expires: i64) -> (i32, String, String) {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("arcnix-serve-{}", new_id()));
        let folder = root.join("key");
        let bin = root.join("bin");
        fs::create_dir_all(&folder).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(root.join("src dir")).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        fs::write(folder.join("expires"), format!("{}\n", now + expires)).unwrap();
        if ready {
            fs::write(folder.join("ready"), "").unwrap();
        }
        let parent = root.join("src dir");
        let script = SERVE
            .replace("@PARENT@", &shell_path(parent.to_str().unwrap()))
            .replace("@NAME@", &shell_path("it's"));
        fs::write(folder.join("serve"), script).unwrap();
        let fake = bin.join("rsync");
        fs::write(&fake, "#!/bin/sh\nprintf '%s|' \"$PWD\" \"$@\"\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let mut command = std::process::Command::new("/bin/sh");
        command
            .arg(folder.join("serve"))
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("SSH_CLIENT", "192.0.2.7 50000 22");
        match original {
            Some(original) => command.env("SSH_ORIGINAL_COMMAND", original),
            None => command.env_remove("SSH_ORIGINAL_COMMAND"),
        };
        let output = command.output().unwrap();
        let _ = fs::remove_dir_all(&root);
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).replace(parent.to_str().unwrap(), "<parent>"),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn the_forced_command_serves_only_the_planned_source_read_only() {
        // Before binding, the key only reports the client's address.
        let (code, stdout, _) = serve(None, false, 60);
        assert_eq!((code, stdout.as_str()), (0, "arcnix-direct 192.0.2.7\n"));
        let rsync = "rsync --server --sender -lrtpe.LsfxCIvu . anything/else";
        assert_eq!(serve(Some(rsync), false, 60).0, 1);
        assert_eq!(serve(None, true, 60).0, 1);

        // After binding, rsync's sender runs on the fixed source; the
        // client's path is ignored.
        let (code, stdout, _) = serve(Some(rsync), true, 60);
        assert_eq!(code, 0);
        assert_eq!(stdout, "<parent>|--server|--sender|-lrtpe.LsfxCIvu|.|it's|");
        let (code, stdout, _) = serve(Some("rsync --server --sender -lr . x"), true, 60);
        assert_eq!(
            (code, stdout.as_str()),
            (0, "<parent>|--server|--sender|-lr|.|it's|")
        );
        // Anything after the path is never run.
        let (code, stdout, _) = serve(Some("rsync --server --sender -lr . x; id"), true, 60);
        assert_eq!(
            (code, stdout.as_str()),
            (0, "<parent>|--server|--sender|-lr|.|it's|")
        );

        for refused in [
            // Writing (rsync's receiver), other programs and shell syntax.
            "rsync --server -lrte.LsfxCIvu . /etc",
            "sh -c id",
            // Letters outside -rlpt, such as following links (-L, -k) or
            // reading the client's arguments (-s).
            "rsync --server --sender -Llrte.Ls . x",
            "rsync --server --sender -klrt . x",
            "rsync --server --sender -slrte.Ls . x",
            // Long options, such as --remove-source-files or --log-file.
            "rsync --server --sender -lrte.Ls --remove-source-files . x",
            "rsync --server --sender --log-file=/tmp/x -lrt . x",
            "rsync --server --sender -lrt$(id) . x",
            "rsync --server --sender -e.Ls . x",
        ] {
            let (code, stdout, stderr) = serve(Some(refused), true, 60);
            assert_eq!(code, 1, "{refused}: {stdout}");
            assert!(stdout.is_empty() && stderr.contains("refused"), "{refused}");
        }
        // An expired key starts nothing.
        let (code, stdout, stderr) = serve(Some(rsync), true, -1);
        assert_eq!(code, 1);
        assert!(stdout.is_empty() && stderr.contains("expired"));
    }

    /// Runs a source script with `sh` as the SSH user would, in a private home.
    #[cfg(unix)]
    fn run_source(script: &str, home: &Path) -> (i32, String, String) {
        use std::os::unix::fs::PermissionsExt;
        let bin = home.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("rsync");
        fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .env("HOME", home)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn source_scripts_install_bind_and_remove_only_their_key() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("arcnix-direct-home-{}", new_id()));
        let source = home.join("data");
        fs::create_dir_all(source.join("file x")).unwrap();
        fs::create_dir_all(home.join(".ssh")).unwrap();
        let keys = home.join(".ssh/authorized_keys");
        let future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 600;
        let mine = "ssh-ed25519 AAAAkey0 me@laptop";
        let other = format!("command=\"x\" ssh-ed25519 AAAAkey2 arcnix-direct:other:{future}");
        // An interrupted run's expired key, and no newline at the end.
        fs::write(
            &keys,
            format!("{mine}\ncommand=\"x\" ssh-ed25519 AAAAkey1 arcnix-direct:old:1\n{other}"),
        )
        .unwrap();
        let marker = "arcnix-direct:me:";
        let parent = source.to_str().unwrap();

        let (code, stdout, stderr) = run_source(
            &source_prepare(parent, "file x", "ssh-ed25519 AAAAkey3", marker),
            &home,
        );
        assert_eq!(code, 0, "{stderr}");
        let folder = private_folder(&stdout, SOURCE_FOLDER).unwrap();
        let text = fs::read_to_string(&keys).unwrap();
        let lines = text.lines().collect::<Vec<_>>();
        assert_eq!(lines[..2], [mine, other.as_str()]);
        let expires = fs::read_to_string(format!("{folder}/expires")).unwrap();
        assert_eq!(
            lines[2],
            format!(
                "no-agent-forwarding,no-port-forwarding,no-pty,no-user-rc,no-X11-forwarding,\
                 command=\"/bin/sh {folder}/serve\" ssh-ed25519 AAAAkey3 {marker}{}",
                expires.trim()
            )
        );
        assert_eq!(lines.len(), 3);
        assert!(text.ends_with('\n'));
        let serve = fs::read_to_string(format!("{folder}/serve")).unwrap();
        assert!(serve.contains(&format!("cd {}", shell_path(parent))));
        assert!(serve.contains("exec rsync --server --sender \"-$flags\" . 'file x'"));
        assert_eq!(
            fs::metadata(&keys).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let (code, _, stderr) = run_source(&source_bind(marker, "192.0.2.7", &folder), &home);
        assert_eq!(code, 0, "{stderr}");
        let text = fs::read_to_string(&keys).unwrap();
        let lines = text.lines().collect::<Vec<_>>();
        assert_eq!(lines[..2], [mine, other.as_str()]);
        assert!(lines[2].starts_with("from=\"192.0.2.7\",no-agent-forwarding,"));
        assert!(Path::new(&folder).join("ready").exists());

        let (code, _, stderr) = run_source(&source_cleanup(marker, &folder), &home);
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(
            fs::read_to_string(&keys).unwrap(),
            format!("{mine}\n{other}\n")
        );
        assert!(!Path::new(&folder).exists());

        // A missing source is refused before anything is written.
        let (code, _, stderr) = run_source(
            &source_prepare(parent, "missing", "ssh-ed25519 AAAAkey3", marker),
            &home,
        );
        assert_eq!(code, 82, "{stderr}");
        assert_eq!(
            fs::read_to_string(&keys).unwrap(),
            format!("{mine}\n{other}\n")
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn destination_scripts_make_a_private_key_and_clean_up_after_rsync() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("arcnix-direct-dest-{}", new_id()));
        let target = home.join("target dir");
        fs::create_dir_all(&target).unwrap();
        let known = "arcnix-source ssh-ed25519 AAAAkey4";
        let (code, stdout, stderr) =
            run_source(&destination_prepare(target.to_str().unwrap(), known), &home);
        assert_eq!(code, 0, "{stderr}");
        let mut lines = stdout.lines();
        let folder = private_folder(lines.next().unwrap(), KEY_FOLDER).unwrap();
        assert!(public_key(lines.next().unwrap()).is_ok());
        assert_eq!(
            fs::read_to_string(format!("{folder}/known_hosts")).unwrap(),
            format!("{known}\n")
        );
        assert_eq!(
            fs::metadata(&folder).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(format!("{folder}/key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );

        // A stand-in rsync reports progress and its arguments, then fails.
        let fake = home.join("bin/rsync");
        fs::write(
            &fake,
            "#!/bin/sh\nprintf '  1,024  50%%  1kB/s  0:00:01\\r'\nprintf '%s|' \"$@\" >&2\nexit 23\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let script = destination_copy(&folder, "ssh -T", "it's", target.to_str().unwrap(), false);
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", home.join("bin").display()),
            )
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(23));
        assert_eq!(
            parse_progress(&String::from_utf8_lossy(&output.stdout)),
            Some((1024, 50))
        );
        let stderr = String::from_utf8_lossy(&output.stderr).replace(HEARTBEAT as char, "");
        assert_eq!(
            stderr,
            format!(
                "-rlpt|--no-inc-recursive|--info=progress2|--ignore-existing|-e|ssh -T|\
                 arcnix-source:it's|{}/|",
                target.display()
            )
        );
        assert!(
            !Path::new(&folder).exists(),
            "the private key must be removed"
        );
        let _ = fs::remove_dir_all(&home);
    }
}
