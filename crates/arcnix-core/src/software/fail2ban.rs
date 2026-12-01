//! Fail2ban jails and bans, read and changed through `fail2ban-client`.
//!
//! The Fail2ban socket belongs to root, so everything except a small probe
//! runs as administrator: as root directly, otherwise through sudo, first
//! without a password and then with one the user types. The password travels
//! on standard input only and is removed from any error text. A change runs
//! in the same administrator command as the reading that follows it, so a
//! password is asked for at most once per action.
use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use zeroize::Zeroizing;

use crate::remote::{CommandStream, RemoteSession};
use crate::remote_tasks::quote;

const RESPONSE_LIMIT: usize = 8 * 1024 * 1024;
const JAIL_LIMIT: usize = 256;
const NAME_LIMIT: usize = 128;
const BAN_LIMIT: usize = 256;
const TIMEOUT: Duration = Duration::from_secs(120);

const PROBE: &str = "# arcnix:fail2ban:probe\nexport LC_ALL=C\nprintf 'ARCNIX_UID\\t%s\\n' \"$(id -u)\"\nprintf 'ARCNIX_CLIENT\\t%s\\n' \"${SSH_CLIENT%% *}\"\nif command -v sudo >/dev/null 2>&1; then printf 'ARCNIX_SUDO\\t1\\n'; else printf 'ARCNIX_SUDO\\t0\\n'; fi\nif command -v systemctl >/dev/null 2>&1; then LC_ALL=C SYSTEMD_COLORS=0 systemctl --no-pager --no-ask-password show --property=LoadState,ActiveState,SubState,UnitFileState -- fail2ban.service </dev/null 2>/dev/null; fi\nexit 0";

/// How the account reaches the Fail2ban socket.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Access {
    /// The jails were read.
    #[default]
    Granted,
    /// sudo wants a password; `error` explains a rejected one.
    PasswordRequired { error: String },
    /// The account can't become root.
    Unavailable(String),
}

/// The systemd unit `fail2ban.service`, when systemd knows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Service {
    pub active: String,
    pub sub: String,
    pub enabled: String,
}

impl Service {
    pub fn running(&self) -> bool {
        self.active == "active"
    }
    pub fn starts_at_boot(&self) -> bool {
        matches!(
            self.enabled.as_str(),
            "enabled" | "enabled-runtime" | "alias"
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Jail {
    pub name: String,
    pub currently_failed: u64,
    pub total_failed: u64,
    /// Log files the filter reads, or the journal matches for the systemd backend.
    pub sources: Vec<String>,
    pub journal: bool,
    pub currently_banned: u64,
    pub total_banned: u64,
    /// Banned addresses as Fail2ban reports them.
    pub banned: Vec<String>,
    /// Seconds; negative means a permanent ban.
    pub ban_time: Option<i64>,
    pub find_time: Option<u64>,
    pub max_retry: Option<u64>,
    /// Fail2ban didn't answer for this jail.
    pub error: bool,
}

impl Jail {
    /// The entry banning `address`, spelled as Fail2ban lists it, which is
    /// the form `unbanip` needs (`::ffff:192.0.2.1` and `192.0.2.1` differ).
    pub fn ban_entry(&self, address: IpAddr) -> Option<&str> {
        self.banned
            .iter()
            .find(|entry| entry.parse::<IpAddr>().is_ok_and(|a| same(a, address)))
            .map(String::as_str)
    }
    pub fn bans(&self, address: IpAddr) -> bool {
        self.ban_entry(address).is_some()
    }
    /// Arcnix only sends commands for jail names it can pass safely.
    pub fn manageable(&self) -> bool {
        validate_jail(&self.name).is_ok()
    }
}

/// A container port Docker publishes on a non-loopback address. Traffic to it
/// goes through Docker's own chains, which Fail2ban's default actions don't
/// cover.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Published {
    pub container: String,
    /// `port/protocol` on the server.
    pub port: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Server {
    pub version: String,
    /// The Fail2ban server answered.
    pub running: bool,
    /// What `fail2ban-client status` said when the server didn't answer.
    pub message: String,
    pub jails: Vec<Jail>,
    pub published: Vec<Published>,
    /// Parts of the requested change that didn't take effect.
    pub failures: Vec<String>,
}

impl Server {
    /// Each jail's spelling of an address, for a confirmed multi-jail unban.
    pub fn bans_for(&self, address: IpAddr) -> Vec<(String, String)> {
        self.jails
            .iter()
            .filter_map(|jail| Some((jail.name.clone(), jail.ban_entry(address)?.to_owned())))
            .collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reading {
    /// The address this SSH connection comes from, as the server sees it.
    pub client: Option<IpAddr>,
    pub service: Option<Service>,
    pub access: Access,
    /// Present when `access` is granted.
    pub server: Option<Server>,
}

impl Reading {
    /// Bans of the client's own address, as (jail, entry) pairs.
    pub fn client_bans(&self) -> Vec<(String, String)> {
        match (self.client, &self.server) {
            (Some(client), Some(server)) => server.bans_for(client),
            _ => Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// Lift each ban, given as a jail and the address exactly as that jail
    /// lists it.
    Unban {
        bans: Vec<(String, String)>,
    },
    Ban {
        jail: String,
        address: IpAddr,
    },
}

impl Change {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Unban { bans } => {
                ensure!(
                    !bans.is_empty() && bans.len() <= BAN_LIMIT,
                    "Choose at least one jail"
                );
                bans.iter().try_for_each(|(jail, entry)| {
                    validate_jail(jail)?;
                    ensure!(
                        entry.parse::<IpAddr>().is_ok(),
                        "Enter an IPv4 or IPv6 address"
                    );
                    Ok(())
                })
            }
            Self::Ban { jail, .. } => validate_jail(jail),
        }
    }

    /// Every step runs even when an earlier one fails; failures are printed
    /// after the header so the reading still arrives.
    fn script(&self) -> String {
        let step = |jail: &str, verb: &str, address: &str| {
            format!(
                "if ! out=$(f2b set {jail} {verb} {address} 2>&1); then failed=\"$failed$(printf 'ARCNIX_FAILED\\t%s\\t%s' {jail} \"$(printf '%s\\n' \"$out\" | grep -v '^[[:space:]]*$' | tail -n 1 | cut -c 1-300)\")\n\"; fi\n",
                jail = quote(jail),
                address = quote(address),
            )
        };
        let steps: String = match self {
            Self::Unban { bans } => bans
                .iter()
                .map(|(jail, entry)| step(jail, "unbanip", entry))
                .collect(),
            Self::Ban { jail, address } => step(jail, "banip", &address.to_string()),
        };
        format!("failed=\n{steps}")
    }

    /// Checks the reading taken after the change and reports what didn't
    /// take effect, which also catches Fail2ban versions that accept an
    /// unban of an address they don't hold.
    fn verify(&self, server: &mut Server) {
        let mut check = |name: &str, address: IpAddr, banned: bool| {
            if server
                .failures
                .iter()
                .any(|f| f.starts_with(&format!("{name}: ")))
            {
                return;
            }
            let jail = server.jails.iter().find(|jail| jail.name == name);
            let message = match jail {
                Some(jail) if server.running && !jail.error => {
                    if jail.bans(address) == banned {
                        return;
                    }
                    if banned {
                        format!("{address} is not listed as banned")
                    } else {
                        format!("{address} is still banned")
                    }
                }
                _ => format!("could not verify the ban status of {address}"),
            };
            server.failures.push(format!("{name}: {message}"));
        };
        match self {
            Self::Unban { bans } => {
                for (name, entry) in bans {
                    if let Ok(address) = entry.parse() {
                        check(name, address, false);
                    }
                }
            }
            Self::Ban { jail, address } => check(jail, *address, true),
        }
    }
}

pub fn validate_jail(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= NAME_LIMIT
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-@+:".contains(&c)),
        "Invalid jail name"
    );
    Ok(())
}

/// Parses an address typed by the user. Brackets around IPv6 are accepted.
pub fn parse_address(input: &str) -> Result<IpAddr> {
    let input = input.trim();
    let bare = input
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(input);
    match bare.parse::<IpAddr>() {
        Ok(address) => Ok(canonical(address)),
        Err(_) => bail!("Enter an IPv4 or IPv6 address"),
    }
}

fn canonical(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(address, IpAddr::V4),
        v4 => v4,
    }
}

fn same(a: IpAddr, b: IpAddr) -> bool {
    canonical(a) == canonical(b)
}

/// The administrator script: an optional change, then the full reading.
pub fn script(change: Option<&Change>) -> Result<String> {
    if let Some(change) = change {
        change.validate()?;
    }
    let change = change.map(Change::script).unwrap_or_default();
    Ok(format!(
        r#"# arcnix:fail2ban:{kind}
cd /
export LC_ALL=C
set -f
PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/snap/bin:$PATH"
if ! command -v fail2ban-client >/dev/null 2>&1; then
  printf '%s\n' 'Fail2ban is not installed on this server.' >&2
  exit 127
fi
if command -v timeout >/dev/null 2>&1; then
  f2b() {{ timeout -k 2 15 fail2ban-client "$@"; }}
else
  f2b() {{ fail2ban-client "$@"; }}
fi
{change}printf 'ARCNIX_FAIL2BAN_V1\n'
printf '%s' "${{failed:-}}"
version=$(f2b --version 2>/dev/null) || version=
printf 'ARCNIX_VERSION\t%s\n' "$(printf '%s\n' "$version" | head -n 1)"
if ! status=$(f2b status 2>&1); then
  printf 'ARCNIX_DOWN\t%s\n' "$(printf '%s\n' "$status" | grep -v '^[[:space:]]*$' | tail -n 1 | cut -c 1-300)"
  jails=
else
  jails=$(printf '%s\n' "$status" | sed -n 's/^.*Jail list:[[:space:]]*//p' | tr ',' ' ')
fi
for jail in $jails; do
  printf 'ARCNIX_JAIL\t%s\n' "$jail"
  f2b status "$jail" 2>/dev/null || printf 'ARCNIX_JAIL_ERROR\n'
  for key in bantime findtime maxretry; do
    value=$(f2b get "$jail" "$key" 2>/dev/null) || value=
    printf 'ARCNIX_GET\t%s\t%s\n' "$key" "$(printf '%s\n' "$value" | head -n 1)"
  done
done
printf 'ARCNIX_DOCKER\n'
if command -v docker >/dev/null 2>&1; then
  if command -v timeout >/dev/null 2>&1; then
    timeout -k 2 10 docker ps --format '{{{{.Names}}}}	{{{{.Ports}}}}' 2>/dev/null || :
  else
    docker ps --format '{{{{.Names}}}}	{{{{.Ports}}}}' 2>/dev/null || :
  fi
fi
printf 'ARCNIX_END\n'
"#,
        kind = if change.is_empty() { "read" } else { "change" },
    ))
}

#[derive(Debug, Default)]
struct Probe {
    root: bool,
    sudo: bool,
    client: Option<IpAddr>,
    service: Option<Service>,
}

fn parse_probe(output: &str) -> Result<Probe> {
    let mut probe = Probe::default();
    let mut uid = None;
    let mut service = Service::default();
    let mut load = String::new();
    for line in output.lines() {
        if let Some(value) = line.strip_prefix("ARCNIX_UID\t") {
            uid = Some(value.trim().parse::<u32>()?);
        } else if let Some(value) = line.strip_prefix("ARCNIX_CLIENT\t") {
            probe.client = value.trim().parse::<IpAddr>().ok().map(canonical);
        } else if let Some(value) = line.strip_prefix("ARCNIX_SUDO\t") {
            probe.sudo = value.trim() == "1";
        } else if let Some((key, value)) = line.split_once('=') {
            let value = value.trim().to_owned();
            match key {
                "LoadState" => load = value,
                "ActiveState" => service.active = value,
                "SubState" => service.sub = value,
                "UnitFileState" => service.enabled = value,
                _ => {}
            }
        }
    }
    let uid = uid.ok_or_else(|| anyhow::anyhow!("Missing remote user ID"))?;
    probe.root = uid == 0;
    probe.service = (load == "loaded").then_some(service);
    Ok(probe)
}

/// Parses `fail2ban-client status <jail>`.
fn parse_jail_status(jail: &mut Jail, line: &str) {
    let trimmed = line.trim_start_matches(|c: char| c.is_whitespace() || "|`-".contains(c));
    let Some((key, value)) = trimmed.split_once(':') else {
        return;
    };
    let value = value.trim();
    let number = || value.parse::<u64>().unwrap_or_default();
    match key.trim() {
        "Currently failed" => jail.currently_failed = number(),
        "Total failed" => jail.total_failed = number(),
        "File list" => {
            jail.sources = value.split_whitespace().map(str::to_owned).collect();
        }
        "Journal matches" => {
            jail.journal = true;
            jail.sources = value
                .split(" + ")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
        }
        "Currently banned" => jail.currently_banned = number(),
        "Total banned" => jail.total_banned = number(),
        "Banned IP list" => {
            jail.banned = value.split_whitespace().map(str::to_owned).collect();
        }
        _ => {}
    }
}

/// `get <jail> bantime` prints seconds; older versions may print a list or
/// an error, which leaves the value unknown.
fn parse_get(jail: &mut Jail, key: &str, value: &str) {
    let value = value.trim();
    match key {
        "bantime" => jail.ban_time = value.parse().ok(),
        "findtime" => jail.find_time = value.parse().ok(),
        "maxretry" => jail.max_retry = value.parse().ok(),
        _ => {}
    }
}

fn parse_version(line: &str) -> String {
    line.split_whitespace()
        .last()
        .map(|v| v.trim_start_matches(['v', 'V']).to_owned())
        .unwrap_or_default()
}

/// `docker ps --format '{{.Names}}\t{{.Ports}}'`, keeping ports published on
/// addresses other than loopback.
fn parse_published(line: &str, published: &mut BTreeSet<Published>) {
    let Some((container, ports)) = line.split_once('\t') else {
        return;
    };
    for entry in ports.split(", ") {
        let Some((host, target)) = entry.trim().split_once("->") else {
            continue;
        };
        let Some((address, port)) = host.rsplit_once(':') else {
            continue;
        };
        let address = address.trim_start_matches('[').trim_end_matches(']');
        if address
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
        {
            continue;
        }
        let protocol = target.rsplit_once('/').map_or("tcp", |(_, p)| p);
        published.insert(Published {
            container: container.trim().to_owned(),
            port: format!("{port}/{protocol}"),
        });
    }
}

pub fn parse(output: &str) -> Result<Server> {
    let mut lines = output.lines();
    ensure!(
        lines.next() == Some("ARCNIX_FAIL2BAN_V1"),
        "Invalid Fail2ban response"
    );
    let mut server = Server {
        running: true,
        ..Default::default()
    };
    let mut published = BTreeSet::new();
    let mut docker = false;
    let mut ended = false;
    for line in lines {
        ensure!(!ended, "Invalid Fail2ban response");
        if line == "ARCNIX_END" {
            ended = true;
        } else if docker {
            parse_published(line, &mut published);
        } else if line == "ARCNIX_DOCKER" {
            docker = true;
        } else if let Some(value) = line.strip_prefix("ARCNIX_VERSION\t") {
            server.version = parse_version(value);
        } else if let Some(rest) = line.strip_prefix("ARCNIX_FAILED\t") {
            let (jail, message) = rest.split_once('\t').unwrap_or((rest, ""));
            server.failures.push(format!("{jail}: {}", message.trim()));
        } else if let Some(message) = line.strip_prefix("ARCNIX_DOWN\t") {
            server.running = false;
            server.message = message.trim().to_owned();
        } else if let Some(name) = line.strip_prefix("ARCNIX_JAIL\t") {
            ensure!(
                server.jails.len() < JAIL_LIMIT,
                "Fail2ban reported too many jails"
            );
            // A name Arcnix won't pass to a command is still shown, read-only.
            ensure!(
                !name.trim().is_empty() && name.len() <= 1024,
                "Invalid Fail2ban response"
            );
            server.jails.push(Jail {
                name: name.trim().to_owned(),
                ..Default::default()
            });
        } else if let Some(jail) = server.jails.last_mut() {
            if line == "ARCNIX_JAIL_ERROR" {
                jail.error = true;
            } else if let Some(rest) = line.strip_prefix("ARCNIX_GET\t") {
                let (key, value) = rest.split_once('\t').unwrap_or((rest, ""));
                parse_get(jail, key, value);
            } else {
                parse_jail_status(jail, line);
            }
        }
    }
    ensure!(ended, "Incomplete Fail2ban response");
    server.published = published.into_iter().collect();
    Ok(server)
}

/// Whether a typed sudo password can be sent on one line of standard input.
pub fn password_valid(password: &str) -> bool {
    password.len() <= 1024 && !password.contains(['\0', '\r', '\n'])
}

/// Reads the jails, after applying `change` when given.
pub fn read(
    session: &RemoteSession,
    change: Option<&Change>,
    sudo: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Reading> {
    let probe = session.exec(PROBE)?;
    ensure!(
        probe.exit_code == 0,
        "Cannot inspect the server account: {}",
        probe.stderr.trim()
    );
    let probe = parse_probe(&probe.stdout)?;
    if let (Some(Change::Ban { address, .. }), Some(client)) = (change, probe.client) {
        ensure!(
            !same(*address, client),
            "That is the address this connection comes from. Banning it would cut off Arcnix."
        );
    }
    let mut reading = Reading {
        client: probe.client,
        service: probe.service,
        ..Default::default()
    };
    if !probe.root && !probe.sudo {
        reading.access = Access::Unavailable(
            "Fail2ban needs root. This account isn't root and the server has no sudo.".into(),
        );
        return Ok(reading);
    }
    let password = sudo.filter(|p| !p.is_empty());
    if let Some(password) = password {
        ensure!(password_valid(password), "Invalid administrator password");
    }
    let execution = crate::operations::shell_execution(
        &crate::operations::Plan {
            label: "Fail2ban".into(),
            script: script(change)?,
            administrator: true,
            is_root: probe.root,
            sudo_available: probe.sudo,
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
        TIMEOUT,
        Some(cancel),
        false,
        |stream, bytes| {
            ensure!(
                !cancel.load(Ordering::Acquire),
                "Fail2ban request cancelled"
            );
            if matches!(stream, CommandStream::Stdout) {
                ensure!(
                    stdout.len() + bytes.len() <= RESPONSE_LIMIT,
                    "Fail2ban response exceeded its limit"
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
        if let Some(access) = sudo_refusal(&errors, password.is_some()) {
            reading.access = access;
            return Ok(reading);
        }
        bail!(
            "Fail2ban command failed (exit {}): {}",
            output.exit_code,
            last_lines(&redact_text(&errors, password))
        );
    }
    let mut server = parse(&String::from_utf8(stdout)?)?;
    if let Some(change) = change {
        change.verify(&mut server);
    }
    reading.server = Some(server);
    Ok(reading)
}

/// Recognizes sudo's own refusals so the window can ask for a password
/// instead of showing an error.
fn sudo_refusal(errors: &str, password: bool) -> Option<Access> {
    let errors = errors.trim();
    if errors.contains("is not in the sudoers file")
        || errors.contains("is not allowed to execute")
        || errors.contains("is not allowed to authenticate as")
        || errors.contains("I'm afraid I can't do that")
        || errors.contains("may not run sudo")
    {
        return Some(Access::Unavailable(
            "This account isn't allowed to run Fail2ban commands with sudo.".into(),
        ));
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

fn redact_text(text: &str, password: Option<&str>) -> String {
    crate::configuration_compare::redact_text(text, &[password.unwrap_or_default()], 4096).0
}

fn redact<T>(result: Result<T>, password: Option<&str>) -> Result<T> {
    result.map_err(|error| {
        let connection_lost = crate::transport_error::is_connection_error(&error);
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

    // Debian 12, Fail2ban 1.0.2, a file backend and a systemd backend jail.
    const READING: &str = "ARCNIX_FAIL2BAN_V1
ARCNIX_VERSION\tFail2Ban v1.0.2
ARCNIX_JAIL\tsshd
Status for the jail: sshd
|- Filter
|  |- Currently failed:\t2
|  |- Total failed:\t57
|  `- Journal matches:\t_SYSTEMD_UNIT=sshd.service + _COMM=sshd
`- Actions
   |- Currently banned:\t3
   |- Total banned:\t12
   `- Banned IP list:\t203.0.113.7 198.51.100.23 2001:db8::5
ARCNIX_GET\tbantime\t600
ARCNIX_GET\tfindtime\t600
ARCNIX_GET\tmaxretry\t5
ARCNIX_JAIL\tnginx-http-auth
Status for the jail: nginx-http-auth
|- Filter
|  |- Currently failed:\t0
|  |- Total failed:\t0
|  `- File list:\t/var/log/nginx/error.log /var/log/nginx/other.log
`- Actions
   |- Currently banned:\t0
   |- Total banned:\t0
   `- Banned IP list:\t
ARCNIX_GET\tbantime\t-1
ARCNIX_GET\tfindtime\t
ARCNIX_GET\tmaxretry\t3
ARCNIX_DOCKER
web\t0.0.0.0:80->80/tcp, :::80->80/tcp, 0.0.0.0:443->443/tcp
db\t127.0.0.1:5432->5432/tcp
cache\t6379/tcp
dns\t[::]:53->53/udp
ARCNIX_END
";

    #[test]
    fn parses_jails_bans_and_published_ports() -> Result<()> {
        let server = parse(READING)?;
        assert_eq!(server.version, "1.0.2");
        assert!(server.running);
        assert_eq!(server.jails.len(), 2);
        let sshd = &server.jails[0];
        assert_eq!((sshd.currently_failed, sshd.total_failed), (2, 57));
        assert!(sshd.journal);
        assert_eq!(sshd.sources, ["_SYSTEMD_UNIT=sshd.service", "_COMM=sshd"]);
        assert_eq!((sshd.currently_banned, sshd.total_banned), (3, 12));
        assert_eq!(sshd.banned, ["203.0.113.7", "198.51.100.23", "2001:db8::5"]);
        assert_eq!(
            (sshd.ban_time, sshd.find_time, sshd.max_retry),
            (Some(600), Some(600), Some(5))
        );
        let nginx = &server.jails[1];
        assert!(!nginx.journal);
        assert_eq!(
            nginx.sources,
            ["/var/log/nginx/error.log", "/var/log/nginx/other.log"]
        );
        assert!(nginx.banned.is_empty());
        assert_eq!((nginx.ban_time, nginx.find_time), (Some(-1), None));
        assert_eq!(
            server.published,
            [
                Published {
                    container: "dns".into(),
                    port: "53/udp".into()
                },
                Published {
                    container: "web".into(),
                    port: "443/tcp".into()
                },
                Published {
                    container: "web".into(),
                    port: "80/tcp".into()
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn parses_an_older_version_and_a_stopped_server() -> Result<()> {
        let server = parse(
            "ARCNIX_FAIL2BAN_V1\nARCNIX_VERSION\tFail2Ban v0.11.2\nARCNIX_DOWN\tERROR   Failed to access socket path: /var/run/fail2ban/fail2ban.sock. Is fail2ban running?\nARCNIX_DOCKER\nARCNIX_END\n",
        )?;
        assert_eq!(server.version, "0.11.2");
        assert!(!server.running);
        assert!(server.message.contains("Is fail2ban running?"));
        assert!(server.jails.is_empty());
        Ok(())
    }

    #[test]
    fn rejects_truncated_or_foreign_output() {
        assert!(parse("").is_err());
        assert!(parse("ARCNIX_FAIL2BAN_V1\nARCNIX_JAIL\tsshd\n").is_err());
        assert!(
            !parse("ARCNIX_FAIL2BAN_V1\nARCNIX_JAIL\t-rf\nARCNIX_DOCKER\nARCNIX_END\n")
                .unwrap()
                .jails[0]
                .manageable()
        );
        assert!(parse("ARCNIX_FAIL2BAN_V1\nARCNIX_END\nextra\n").is_err());
    }

    /// Writes a change script for a manual shell check: `ARCNIX_DUMP_FAIL2BAN=dir`.
    #[test]
    fn dump_scripts_for_shell_check() -> Result<()> {
        let Ok(dir) = std::env::var("ARCNIX_DUMP_FAIL2BAN") else {
            return Ok(());
        };
        let change = Change::Unban {
            bans: vec![
                ("sshd".into(), "203.0.113.7".into()),
                ("recidive".into(), "203.0.113.7".into()),
            ],
        };
        std::fs::write(format!("{dir}/change.sh"), script(Some(&change))?)?;
        Ok(())
    }

    #[test]
    fn finds_the_clients_own_bans_as_listed() -> Result<()> {
        let mut server = parse(READING)?;
        server.jails[0].banned.push("::ffff:192.0.2.44".into());
        let mut reading = Reading {
            client: Some("::ffff:203.0.113.7".parse()?),
            server: Some(server),
            ..Default::default()
        };
        assert_eq!(
            reading.client_bans(),
            [("sshd".to_owned(), "203.0.113.7".to_owned())]
        );
        reading.client = Some("2001:db8:0:0::5".parse()?);
        assert_eq!(
            reading.client_bans(),
            [("sshd".to_owned(), "2001:db8::5".to_owned())]
        );
        // The unban must name the entry Fail2ban holds, not the probe's form.
        reading.client = Some("192.0.2.44".parse()?);
        assert_eq!(
            reading.client_bans(),
            [("sshd".to_owned(), "::ffff:192.0.2.44".to_owned())]
        );
        reading.client = Some("192.0.2.1".parse()?);
        assert!(reading.client_bans().is_empty());
        Ok(())
    }

    #[test]
    fn keeps_unusual_jail_names_read_only() -> Result<()> {
        let server = parse(
            "ARCNIX_FAIL2BAN_V1\nARCNIX_JAIL\tweb;prod\nARCNIX_JAIL\tsshd:ddos\nARCNIX_DOCKER\nARCNIX_END\n",
        )?;
        assert!(!server.jails[0].manageable());
        assert!(server.jails[1].manageable());
        Ok(())
    }

    #[test]
    fn reports_failed_and_ineffective_changes() -> Result<()> {
        let mut server = parse(&READING.replace(
            "ARCNIX_VERSION",
            "ARCNIX_FAILED\trecidive\tERROR  NOK: ('recidive',)\nARCNIX_VERSION",
        ))?;
        assert_eq!(server.failures, ["recidive: ERROR  NOK: ('recidive',)"]);
        Change::Unban {
            bans: vec![
                ("sshd".into(), "203.0.113.7".into()),
                ("recidive".into(), "203.0.113.7".into()),
                ("nginx-http-auth".into(), "203.0.113.7".into()),
            ],
        }
        .verify(&mut server);
        // sshd still lists it; recidive already failed; nginx-http-auth is clear.
        assert_eq!(
            server.failures,
            [
                "recidive: ERROR  NOK: ('recidive',)",
                "sshd: 203.0.113.7 is still banned"
            ]
        );
        let mut server = parse(READING)?;
        Change::Ban {
            jail: "nginx-http-auth".into(),
            address: parse_address("192.0.2.9")?,
        }
        .verify(&mut server);
        assert_eq!(
            server.failures,
            ["nginx-http-auth: 192.0.2.9 is not listed as banned"]
        );
        Ok(())
    }

    #[test]
    fn does_not_confirm_changes_without_a_jail_reading() -> Result<()> {
        let address = parse_address("192.0.2.7")?;
        for status in [
            "ARCNIX_DOWN\toffline",
            "ARCNIX_JAIL\tsshd\nARCNIX_JAIL_ERROR",
            "",
        ] {
            for change in [
                Change::Ban {
                    jail: "sshd".into(),
                    address,
                },
                Change::Unban {
                    bans: vec![("sshd".into(), address.to_string())],
                },
            ] {
                let mut server = parse(&format!("ARCNIX_FAIL2BAN_V1\n{status}\nARCNIX_END\n"))?;
                change.verify(&mut server);
                assert_eq!(
                    server.failures,
                    ["sshd: could not verify the ban status of 192.0.2.7"]
                );
            }
        }
        Ok(())
    }

    #[test]
    fn parses_the_probe() -> Result<()> {
        let probe = parse_probe(
            "ARCNIX_UID\t1000\nARCNIX_CLIENT\t::ffff:192.0.2.10\nARCNIX_SUDO\t1\nLoadState=loaded\nActiveState=active\nSubState=running\nUnitFileState=enabled\n",
        )?;
        assert!(!probe.root && probe.sudo);
        assert_eq!(probe.client, Some("192.0.2.10".parse()?));
        let service = probe.service.expect("service");
        assert!(service.running() && service.starts_at_boot());

        let probe =
            parse_probe("ARCNIX_UID\t0\nARCNIX_CLIENT\t\nARCNIX_SUDO\t0\nLoadState=not-found\n")?;
        assert!(probe.root && !probe.sudo);
        assert_eq!(probe.client, None);
        assert_eq!(probe.service, None);
        assert!(parse_probe("ARCNIX_SUDO\t1\n").is_err());
        Ok(())
    }

    #[test]
    fn validates_input() {
        assert!(parse_address(" 203.0.113.7 ").is_ok());
        assert_eq!(
            parse_address("[2001:db8::1]").ok(),
            "2001:db8::1".parse().ok()
        );
        assert!(parse_address("203.0.113.0/24").is_err());
        assert!(parse_address("example.com").is_err());
        assert!(parse_address("1.2.3.4; reboot").is_err());
        for name in [
            "sshd",
            "nginx-http-auth",
            "postfix.sasl",
            "a@b+c",
            "sshd:ddos",
        ] {
            assert!(validate_jail(name).is_ok(), "{name}");
        }
        for name in ["", "-x", "a b", "a;b", "a'b", "$(x)", &"j".repeat(129)] {
            assert!(validate_jail(name).is_err(), "{name}");
        }
    }

    #[test]
    fn builds_change_scripts_with_quoted_arguments() -> Result<()> {
        let unban = Change::Unban {
            bans: vec![
                ("sshd".into(), "::ffff:203.0.113.7".into()),
                ("recidive".into(), "203.0.113.7".into()),
            ],
        };
        let text = script(Some(&unban))?;
        assert!(text.starts_with("# arcnix:fail2ban:change\n"));
        assert!(
            text.contains("if ! out=$(f2b set 'sshd' unbanip '::ffff:203.0.113.7' 2>&1); then")
        );
        assert!(text.contains("if ! out=$(f2b set 'recidive' unbanip '203.0.113.7' 2>&1); then"));
        // The change comes before the reading, and its failures after the header.
        let header = text.find("printf 'ARCNIX_FAIL2BAN_V1").unwrap();
        assert!(text.find("unbanip").unwrap() < header);
        assert!(
            text[header..]
                .starts_with("printf 'ARCNIX_FAIL2BAN_V1\\n'\nprintf '%s' \"${failed:-}\"")
        );
        let ban = Change::Ban {
            jail: "sshd".into(),
            address: parse_address("203.0.113.7")?,
        };
        assert!(script(Some(&ban))?.contains("f2b set 'sshd' banip '203.0.113.7' 2>&1"));
        assert!(script(None)?.starts_with("# arcnix:fail2ban:read\n"));
        assert!(script(None)?.contains("docker ps --format '{{.Names}}\t{{.Ports}}'"));
        for bad in [
            Change::Ban {
                jail: "x;y".into(),
                address: parse_address("203.0.113.7")?,
            },
            Change::Unban { bans: Vec::new() },
            Change::Unban {
                bans: vec![("sshd".into(), "1.2.3.4; reboot".into())],
            },
        ] {
            assert!(script(Some(&bad)).is_err(), "{bad:?}");
        }
        Ok(())
    }

    #[test]
    fn maps_sudo_refusals() {
        assert_eq!(
            sudo_refusal("sudo: interactive authentication is required", false),
            Some(Access::PasswordRequired {
                error: String::new()
            })
        );
        assert!(matches!(
            sudo_refusal("sudo: Authentication failed, try again.\nsudo: Incorrect authentication attempt", true),
            Some(Access::PasswordRequired { error }) if !error.is_empty()
        ));
        assert_eq!(
            sudo_refusal("sudo: a password is required\n", false),
            Some(Access::PasswordRequired {
                error: String::new()
            })
        );
        assert!(matches!(
            sudo_refusal("Sorry, try again.\nsudo: 1 incorrect password attempt\n", true),
            Some(Access::PasswordRequired { error }) if !error.is_empty()
        ));
        assert!(matches!(
            sudo_refusal(
                "alice is not in the sudoers file.  This incident will be reported.",
                false
            ),
            Some(Access::Unavailable(_))
        ));
        assert_eq!(sudo_refusal("ERROR  NOK: ('sshd',)", true), None);
    }
}
