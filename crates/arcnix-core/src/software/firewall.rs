//! UFW: whether it runs, its default policies and its rules, changed behind
//! a server-side restore timer.
//!
//! Firewalls keep allowing connections that are already open, so after a
//! rule that blocks SSH the session Arcnix is using usually stays up and the
//! client can't tell it locked itself out. Every change therefore:
//!
//! 1. saves the UFW files on the server and, before applying anything, starts a transient systemd
//!    timer that puts them back;
//! 2. applies the change;
//! 3. opens a new SSH connection, a fresh handshake, and stops the timer through that connection
//!    only.
//!
//! When the client disappears or the new connection fails, the timer restores
//! the previous rules on its own.
//!
//! Rules are read from the `### tuple ###` lines UFW keeps in
//! `/etc/ufw/user.rules` and `user6.rules`. They are listed whether or not UFW
//! is active, in the order `ufw delete NUMBER` counts them: IPv4 rules, then
//! IPv6 rules when IPv6 is on.
use std::net::IpAddr;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Result, bail, ensure};

use crate::automation::administrator::{self, Access, Ran};
use crate::automation::remote_tasks::quote;
use crate::connection::remote::RemoteSession;

const RESPONSE_LIMIT: usize = 4 * 1024 * 1024;
const RULE_LIMIT: usize = 4096;
const COMMENT_LIMIT: usize = 100;
const TIMEOUT: Duration = Duration::from_secs(120);

/// Where the saved files and restore scripts live, root-only.
pub const STATE_DIRECTORY: &str = "/var/lib/arcnix/firewall";
const UNIT_PREFIX: &str = "arcnix-firewall-restore-";

/// UFW files a change can touch, and their names in the saved copy.
const FILES: [(&str, &str); 8] = [
    ("/etc/ufw/user.rules", "user.rules"),
    ("/etc/ufw/user6.rules", "user6.rules"),
    ("/etc/ufw/before.rules", "before.rules"),
    ("/etc/ufw/before6.rules", "before6.rules"),
    ("/etc/ufw/after.rules", "after.rules"),
    ("/etc/ufw/after6.rules", "after6.rules"),
    ("/etc/ufw/ufw.conf", "ufw.conf"),
    ("/etc/default/ufw", "default-ufw"),
];

const PROBE: &str = "# arcnix:firewall:probe\nexport LC_ALL=C\nprintf 'ARCNIX_UID\\t%s\\n' \"$(id -u)\"\nprintf 'ARCNIX_SSH\\t%s\\n' \"${SSH_CONNECTION:-}\"\nif command -v sudo >/dev/null 2>&1; then printf 'ARCNIX_SUDO\\t1\\n'; else printf 'ARCNIX_SUDO\\t0\\n'; fi\nif command -v systemd-run >/dev/null 2>&1 && command -v systemctl >/dev/null 2>&1 && test -d /run/systemd/system; then printf 'ARCNIX_SYSTEMD\\t1\\n'; else printf 'ARCNIX_SYSTEMD\\t0\\n'; fi\nexit 0";

/// How long the restore timer waits: the timer starts before the change is
/// applied, so this covers applying it (a few seconds, `ufw` may take up to
/// 60), the reading after it, and a full connection attempt with the
/// server's timeout. At least two minutes.
pub fn window(timeout_seconds: u32) -> u32 {
    timeout_seconds
        .saturating_mul(2)
        .saturating_add(90)
        .max(120)
}

/// The SSH connection Arcnix uses, from `SSH_CONNECTION`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub client: IpAddr,
    pub server: IpAddr,
    pub port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    Allow,
    Deny,
    Reject,
}

impl Policy {
    pub fn word(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Reject => "reject",
        }
    }
    /// The values UFW writes to `/etc/default/ufw`.
    fn from_setting(value: &str) -> Option<Self> {
        match value.to_ascii_uppercase().as_str() {
            "ACCEPT" => Some(Self::Allow),
            "DROP" => Some(Self::Deny),
            "REJECT" => Some(Self::Reject),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Incoming,
    Outgoing,
}

impl Direction {
    pub fn word(self) -> &'static str {
        match self {
            Self::Incoming => "incoming",
            Self::Outgoing => "outgoing",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny,
    Reject,
    /// Allow, but deny an address that opens six connections in 30 seconds.
    Limit,
}

impl Verdict {
    pub fn word(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Reject => "reject",
            Self::Limit => "limit",
        }
    }
    fn parse(word: &str) -> Option<Self> {
        match word {
            "allow" => Some(Self::Allow),
            "deny" => Some(Self::Deny),
            "reject" => Some(Self::Reject),
            "limit" => Some(Self::Limit),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Any,
    Tcp,
    Udp,
}

impl Protocol {
    pub fn word(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

/// One `### tuple ###` line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rule {
    /// What `ufw delete NUMBER` calls it.
    pub number: usize,
    pub v6: bool,
    /// The line as UFW wrote it; a deletion checks it is still there.
    pub tuple: String,
    /// False when Arcnix doesn't understand the line; it is still listed.
    pub parsed: bool,
    pub verdict: Option<Verdict>,
    /// "", "log" or "log-all".
    pub log: String,
    /// A `ufw route` rule, for forwarded traffic.
    pub route: bool,
    pub protocol: String,
    pub to_port: String,
    pub to: String,
    pub from_port: String,
    pub from: String,
    /// Application profile names, such as "OpenSSH".
    pub to_app: String,
    pub from_app: String,
    /// "in" or "out".
    pub direction: String,
    pub interface: String,
    pub comment: String,
}

pub use crate::software::docker::Published;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Firewall {
    pub version: String,
    pub active: bool,
    /// The first line of `ufw status` when it isn't "Status: active/inactive".
    pub problem: String,
    pub ipv6: bool,
    pub incoming: Option<Policy>,
    pub outgoing: Option<Policy>,
    pub routed: Option<Policy>,
    pub logging: String,
    pub rules: Vec<Rule>,
    /// An earlier change is still waiting for its confirmation.
    pub waiting: bool,
    /// Seconds since a change nobody confirmed was undone by its timer, when
    /// that was within the last day.
    pub rolled_back: Option<u64>,
    pub published: Vec<Published>,
}

/// What happened to a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A new connection succeeded and the restore timer was stopped.
    Confirmed,
    /// The previous rules were put back; the text says why.
    RolledBack(String),
    /// The change wasn't made, or was undone at once.
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reading {
    pub endpoint: Option<Endpoint>,
    /// Changes need systemd for the restore timer.
    pub systemd: bool,
    pub access: Access,
    /// None when UFW isn't installed or access was refused.
    pub firewall: Option<Firewall>,
    pub installed: bool,
    /// Seconds the restore timer waits for the new connection.
    pub window: u32,
    pub outcome: Option<Outcome>,
}

/// A rule to append.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRule {
    pub verdict: Verdict,
    pub protocol: Protocol,
    /// "22", "8000:8100" or "80,443"; empty for every port.
    pub port: String,
    /// An address or network; empty for anywhere.
    pub source: String,
    pub comment: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Enable,
    Disable,
    Policy {
        direction: Direction,
        policy: Policy,
    },
    Add(NewRule),
    /// `tuple` must still be rule `number` when the change runs.
    Delete {
        number: usize,
        tuple: String,
    },
}

/// An address with a prefix length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Network {
    address: IpAddr,
    prefix: u8,
}

impl Network {
    fn parse(text: &str) -> Option<Self> {
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text, None),
        };
        let address: IpAddr = address.parse().ok()?;
        let max = if address.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
                p.parse::<u8>().ok().filter(|p| *p <= max)?
            }
            Some(_) => return None,
            None => max,
        };
        Some(Self { address, prefix })
    }

    fn bits(address: IpAddr) -> (u128, u32) {
        match address {
            IpAddr::V4(a) => (u32::from(a).into(), 32),
            IpAddr::V6(a) => (u128::from(a), 128),
        }
    }

    fn contains(self, address: IpAddr) -> bool {
        if self.address.is_ipv4() != address.is_ipv4() {
            return false;
        }
        let (network, width) = Self::bits(self.address);
        let (address, _) = Self::bits(address);
        let shift = width - u32::from(self.prefix);
        shift >= width || (network >> shift) == (address >> shift)
    }

    /// The network with host bits cleared, as UFW stores it.
    fn normalized(self) -> Self {
        let (bits, width) = Self::bits(self.address);
        let shift = width - u32::from(self.prefix);
        let masked = if shift >= width {
            0
        } else {
            (bits >> shift) << shift
        };
        let address = match self.address {
            IpAddr::V4(_) => IpAddr::V4((masked as u32).into()),
            IpAddr::V6(_) => IpAddr::V6(masked.into()),
        };
        Self {
            address,
            prefix: self.prefix,
        }
    }
}

fn canonical(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(address, IpAddr::V4),
        address => address,
    }
}

fn parse_address(text: &str) -> Option<IpAddr> {
    let text = text.split('%').next()?;
    text.parse::<IpAddr>().ok().map(canonical)
}

/// `SSH_CONNECTION`: "client port server port".
fn parse_endpoint(value: &str) -> Option<Endpoint> {
    let fields: Vec<&str> = value.split_whitespace().collect();
    let [client, _, server, port] = fields.as_slice() else {
        return None;
    };
    Some(Endpoint {
        client: parse_address(client)?,
        server: parse_address(server)?,
        port: port.parse().ok().filter(|p| *p != 0)?,
    })
}

/// Validates a port, range or list the way `ufw` accepts it.
pub fn validate_port(port: &str, protocol: Protocol) -> Result<()> {
    if port.is_empty() {
        return Ok(());
    }
    let pieces: Vec<&str> = port.split(',').collect();
    ensure!(
        pieces.len() <= 15,
        "UFW accepts at most 15 ports in one rule"
    );
    for piece in &pieces {
        let (low, high) = match piece.split_once(':') {
            Some((low, high)) => (low, Some(high)),
            None => (*piece, None),
        };
        let number = |text: &str| -> Result<u16> {
            ensure!(
                !text.is_empty() && text.len() <= 5 && text.bytes().all(|b| b.is_ascii_digit()),
                "Enter a port from 1 to 65535, a range such as 8000:8100, or a list such as 80,443"
            );
            let value: u32 = text.parse()?;
            ensure!(
                (1..=65535).contains(&value),
                "Enter a port from 1 to 65535, a range such as 8000:8100, or a list such as 80,443"
            );
            Ok(value as u16)
        };
        let low = number(low)?;
        if let Some(high) = high {
            ensure!(number(high)? > low, "A port range must go from low to high");
        }
    }
    ensure!(
        (pieces.len() == 1 && !port.contains(':')) || protocol != Protocol::Any,
        "Choose TCP or UDP for a port range or list"
    );
    Ok(())
}

pub fn validate_source(source: &str) -> Result<()> {
    ensure!(
        source.is_empty() || Network::parse(source).is_some(),
        "Enter an IP address or a network such as 203.0.113.0/24"
    );
    Ok(())
}

pub fn validate_comment(comment: &str) -> Result<()> {
    ensure!(
        comment.len() <= COMMENT_LIMIT,
        "A comment can be at most {COMMENT_LIMIT} bytes"
    );
    ensure!(
        comment
            .chars()
            .all(|c| c.is_alphanumeric() || " ._-:/@+()#,".contains(c)),
        "A comment can only use letters, digits, spaces and . _ - : / @ + ( ) # ,"
    );
    Ok(())
}

fn validate_id(id: &str) -> Result<()> {
    ensure!(
        id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "Invalid firewall change ID"
    );
    Ok(())
}

fn validate_tuple(tuple: &str) -> Result<()> {
    ensure!(
        tuple.starts_with("### tuple ### ")
            && tuple.len() <= 1024
            && !tuple.chars().any(char::is_control),
        "Invalid firewall rule"
    );
    Ok(())
}

impl NewRule {
    pub fn validate(&self) -> Result<()> {
        validate_port(&self.port, self.protocol)?;
        validate_source(&self.source)?;
        validate_comment(&self.comment)
    }

    /// Arguments after `ufw`.
    fn arguments(&self) -> Vec<String> {
        let mut arguments = vec![self.verdict.word().to_owned(), "in".to_owned()];
        if self.protocol != Protocol::Any {
            arguments.extend(["proto".to_owned(), self.protocol.word().to_owned()]);
        }
        arguments.push("from".into());
        arguments.push(if self.source.is_empty() {
            "any".into()
        } else {
            self.source.clone()
        });
        arguments.extend(["to".to_owned(), "any".to_owned()]);
        if !self.port.is_empty() {
            arguments.extend(["port".to_owned(), self.port.clone()]);
        }
        if !self.comment.is_empty() {
            arguments.extend(["comment".to_owned(), self.comment.clone()]);
        }
        arguments
    }

    fn source_network(&self) -> Option<Network> {
        (!self.source.is_empty())
            .then(|| Network::parse(&self.source))
            .flatten()
    }

    /// The rules UFW adds for this one: IPv4, and IPv6 when it is on, for
    /// anywhere; only the family of a given source otherwise.
    fn rules(&self, ipv6: bool) -> Vec<Rule> {
        let source = self.source_network();
        let mut rules = Vec::new();
        for v6 in [false, true] {
            if v6 && !ipv6 {
                continue;
            }
            let from = match source {
                Some(network) if network.address.is_ipv6() != v6 => continue,
                Some(network) => {
                    let network = network.normalized();
                    let full = if v6 { 128 } else { 32 };
                    if network.prefix == full {
                        network.address.to_string()
                    } else {
                        format!("{}/{}", network.address, network.prefix)
                    }
                }
                None if v6 => "::/0".into(),
                None => "0.0.0.0/0".into(),
            };
            rules.push(Rule {
                v6,
                parsed: true,
                verdict: Some(self.verdict),
                protocol: self.protocol.word().into(),
                to_port: if self.port.is_empty() {
                    "any".into()
                } else {
                    self.port.clone()
                },
                to: if v6 { "::/0" } else { "0.0.0.0/0" }.into(),
                from_port: "any".into(),
                from,
                direction: "in".into(),
                comment: self.comment.clone(),
                ..Default::default()
            });
        }
        rules
    }

    fn matches(&self, rule: &Rule) -> bool {
        let wanted = self.rules(true);
        wanted.iter().any(|want| {
            rule.parsed
                && !rule.route
                && rule.v6 == want.v6
                && rule.verdict == want.verdict
                && rule.direction == "in"
                && rule.interface.is_empty()
                && rule.to_app.is_empty()
                && rule.from_app.is_empty()
                && rule.protocol == want.protocol
                && rule.to_port == want.to_port
                && rule.from_port == "any"
                && same_network(&rule.from, &want.from)
                && same_network(&rule.to, &want.to)
                && rule.comment == want.comment
        })
    }
}

fn same_network(a: &str, b: &str) -> bool {
    match (Network::parse(a), Network::parse(b)) {
        (Some(a), Some(b)) => a.normalized() == b.normalized(),
        _ => a == b,
    }
}

impl Change {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Add(rule) => rule.validate(),
            Self::Delete { number, tuple } => {
                ensure!(
                    (1..=RULE_LIMIT).contains(number),
                    "Invalid firewall rule number"
                );
                validate_tuple(tuple)
            }
            Self::Enable | Self::Disable | Self::Policy { .. } => Ok(()),
        }
    }

    /// The shell lines that apply the change; each failure lands in `failed`.
    fn apply(&self) -> String {
        let run = |arguments: &[String]| {
            let quoted: Vec<String> = arguments.iter().map(|a| quote(a)).collect();
            format!(
                "if ! out=$(timeout -k 2 60 ufw {} 2>&1 </dev/null); then failed=${{out:-ufw failed}}; fi\noutput=\"$output$out\n\"\n",
                quoted.join(" ")
            )
        };
        match self {
            Self::Enable => run(&["--force".into(), "enable".into()]),
            Self::Disable => run(&["--force".into(), "disable".into()]),
            Self::Policy { direction, policy } => run(&[
                "default".into(),
                policy.word().into(),
                direction.word().into(),
            ]),
            Self::Add(rule) => run(&rule.arguments()),
            Self::Delete { number, .. } => format!(
                "before=$(rules | wc -l)\n{}if [ -z \"$failed\" ] && [ \"$(rules | wc -l)\" -ge \"$before\" ]; then failed=\"UFW kept the rule: $out\"; fi\n",
                run(&["--force".into(), "delete".into(), number.to_string()])
            ),
        }
    }

    /// Checks made before the restore timer starts.
    fn guard(&self) -> String {
        match self {
            Self::Delete { number, tuple } => format!(
                "if [ \"$(rules | sed -n '{number}p')\" != {} ]; then failed='The rules changed since they were read. Refresh and try again.'; fi\n",
                quote(tuple)
            ),
            _ => ":\n".into(),
        }
    }

    /// Whether the change shows in the reading taken right after it.
    fn verify(&self, firewall: &Firewall) -> Result<()> {
        ensure!(
            firewall.problem.is_empty(),
            "Cannot verify UFW state: {}",
            firewall.problem
        );
        match self {
            Self::Enable => ensure!(firewall.active, "UFW didn't become active"),
            Self::Disable => ensure!(!firewall.active, "UFW is still active"),
            Self::Policy { direction, policy } => {
                let current = match direction {
                    Direction::Incoming => firewall.incoming,
                    Direction::Outgoing => firewall.outgoing,
                };
                ensure!(
                    current == Some(*policy),
                    "The default {} policy didn't change",
                    direction.word()
                );
            }
            Self::Add(rule) => ensure!(
                firewall.rules.iter().any(|r| rule.matches(r)),
                "UFW didn't list the new rule"
            ),
            // The script checks the rule count itself.
            Self::Delete { .. } => {}
        }
        Ok(())
    }

    /// The firewall as it would be after the change, for the lockout check.
    fn simulate(&self, firewall: &Firewall) -> Firewall {
        let mut after = firewall.clone();
        match self {
            Self::Enable => after.active = true,
            Self::Disable => after.active = false,
            Self::Policy {
                direction: Direction::Incoming,
                policy,
            } => after.incoming = Some(*policy),
            Self::Policy { .. } => {}
            Self::Add(rule) => after.rules.extend(rule.rules(firewall.ipv6)),
            Self::Delete { number, .. } => after.rules.retain(|r| r.number != *number),
        }
        after
    }
}

/// Port lists such as "22", "80,443" or "8000:8100".
fn port_listed(ports: &str, port: u16) -> bool {
    ports == "any"
        || ports.split(',').any(|piece| match piece.split_once(':') {
            Some((low, high)) => matches!(
                (low.parse::<u16>(), high.parse::<u16>()),
                (Ok(low), Ok(high)) if (low..=high).contains(&port)
            ),
            None => piece.parse::<u16>() == Ok(port),
        })
}

/// Whether UFW lets a new SSH connection like the current one in, judged by
/// the first matching rule and then the incoming policy. Where a rule's
/// effect can't be told (an interface, a source port), it counts as not
/// allowing and as possibly denying, so the answer leans towards "blocked".
fn allows(firewall: &Firewall, endpoint: &Endpoint) -> bool {
    if !firewall.active {
        return true;
    }
    let v6 = endpoint.client.is_ipv6();
    if v6 && !firewall.ipv6 {
        return true;
    }
    for rule in firewall.rules.iter().filter(|r| r.v6 == v6) {
        let Some(verdict) = rule.verdict.filter(|_| rule.parsed) else {
            continue;
        };
        if rule.route || rule.direction != "in" || !matches!(rule.protocol.as_str(), "any" | "tcp")
        {
            continue;
        }
        let network = |text: &str, address: IpAddr| {
            Network::parse(text).is_some_and(|network| network.contains(address))
        };
        if !port_listed(&rule.to_port, endpoint.port)
            || !network(&rule.to, endpoint.server)
            || !network(&rule.from, endpoint.client)
        {
            continue;
        }
        let certain = rule.interface.is_empty() && rule.from_port == "any";
        match verdict {
            Verdict::Allow | Verdict::Limit if certain => return true,
            Verdict::Allow | Verdict::Limit => {}
            Verdict::Deny | Verdict::Reject => return false,
        }
    }
    firewall.incoming == Some(Policy::Allow)
}

/// Refuses a change that would stop new SSH connections like the one Arcnix
/// uses. A firewall that seems to block it already isn't judged.
pub fn check_lockout(
    change: &Change,
    firewall: &Firewall,
    endpoint: Option<&Endpoint>,
) -> Result<()> {
    let risky = match change {
        Change::Disable
        | Change::Policy {
            direction: Direction::Outgoing,
            ..
        } => false,
        Change::Add(rule) => matches!(rule.verdict, Verdict::Deny | Verdict::Reject),
        Change::Enable | Change::Policy { .. } | Change::Delete { .. } => true,
    };
    if !risky {
        return Ok(());
    }
    let Some(endpoint) = endpoint else {
        bail!(
            "The server didn't say which SSH port this connection uses, so Arcnix can't check that the change keeps it open."
        );
    };
    if allows(firewall, endpoint) && !allows(&change.simulate(firewall), endpoint) {
        bail!(
            "This change would block new SSH connections to port {} from {}, which Arcnix needs. Add a rule that allows them first.",
            endpoint.port,
            endpoint.client
        );
    }
    Ok(())
}

// Lock the stable state directory across SSH sessions and timer services.
const LOCK: &str = "exec 9<\"$base\" || exit 1\nflock -x 9 || exit 1";

/// The script the timer runs. It takes its change ID from its own name,
/// claims the saved files by renaming them so a confirmation can't race it,
/// and with the argument `quiet` leaves no notice for the window.
fn restore_script() -> String {
    let mut copies = String::new();
    for (path, name) in FILES {
        copies.push_str(&format!(
            "if [ -f \"$d/{name}\" ]; then cp -p \"$d/{name}\" {path}; else rm -f {path}; fi\n"
        ));
    }
    format!(
        r#"#!/bin/sh
set -eu
export LC_ALL=C
PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
base={STATE_DIRECTORY}
id=$(basename "$0" .restore)
case $id in ''|*[!0-9a-f]*) exit 1;; esac
if [ "${{2:-}}" != locked ]; then
  {LOCK}
fi
[ ! -e "$base/$id.done" ] && [ ! -e "$base/$id.undone" ] || exit 0
d=$base/$id.restoring
if [ ! -d "$d" ]; then mv "$base/$id" "$base/$id.restoring"; fi
state=$(cat "$d/state")
case $state in active|inactive) ;; *) exit 1;; esac
{copies}if [ "$state" = active ]; then
  ufw --force enable
  ufw reload
else
  ufw --force disable
fi
if [ "${{1:-}}" != quiet ]; then date +%s > "$base/rolled-back"; fi
: > "$base/$id.undone"
rm -rf "$d" "$base/$id.restore"
"#
    )
}

const PRELUDE: &str = "cd /\nexport LC_ALL=C\nset -f\nPATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\nexport PATH\numask 077\nfailed=\noutcome=\npending=\nrestored=\noutput=\n";

fn base_line() -> String {
    format!("base={STATE_DIRECTORY}\nprefix={UNIT_PREFIX}\n")
}

/// The rule lines in the order `ufw delete NUMBER` counts them.
const RULES_FUNCTION: &str = "rules() {\n  grep '^### tuple ### ' /etc/ufw/user.rules 2>/dev/null\n  if grep -Eiq '^IPV6=\"?yes\"?[[:space:]]*$' /etc/default/ufw 2>/dev/null; then grep '^### tuple ### ' /etc/ufw/user6.rules 2>/dev/null; fi\n  true\n}\n";

// A failed restore retains its snapshot for retry or manual recovery.
const PENDING_CHECK: &str = r#"find "$base" -maxdepth 1 -type f \( -name '*.done' -o -name '*.undone' \) -mmin +60 -delete
for d in $(find "$base" -mindepth 1 -maxdepth 1 -type d); do
  n=${d##*/}
  if systemctl is-active --quiet "$prefix$n.timer"; then
    failed='Another firewall change is still waiting for its confirmation. Try again in a minute.'
  else
    failed="Review the saved firewall files before changing UFW: $d"
  fi
  break
done
"#;

/// Prints the reading after the change result lines. Docker's published
/// ports are left out of changes, whose time counts against the restore window.
fn report(docker: bool) -> String {
    let mut report = String::from(
        "printf 'ARCNIX_FIREWALL_V1\\n'\nif [ -n \"$failed\" ]; then printf 'ARCNIX_FAILED\\t%s\\n' \"$(printf '%s' \"$failed\" | tr '\\t\\r\\n' '   ' | head -c 2000)\"; fi\nif [ -n \"$restored\" ]; then printf 'ARCNIX_RESTORED\\n'; fi\nif [ -n \"$output\" ]; then printf 'ARCNIX_UFW\\t%s\\n' \"$(printf '%s' \"$output\" | tr '\\t\\r\\n' '  |' | head -c 2000)\"; fi\nif [ -n \"$pending\" ]; then printf 'ARCNIX_PENDING\\t%s\\n' \"$pending\"; fi\nif [ -n \"$outcome\" ]; then printf '%s\\n' \"$outcome\"; fi\nif command -v ufw >/dev/null 2>&1; then\n  printf 'ARCNIX_VERSION\\t%s\\n' \"$(ufw version 2>/dev/null | head -n 1 | tr '\\t' ' ')\"\n  printf 'ARCNIX_STATUS\\t%s\\n' \"$(timeout -k 2 30 ufw status 2>&1 </dev/null | head -n 1 | tr '\\t' ' ')\"\n  for f in /etc/default/ufw /etc/ufw/ufw.conf; do\n    grep -E '^(IPV6|DEFAULT_INPUT_POLICY|DEFAULT_OUTPUT_POLICY|DEFAULT_FORWARD_POLICY|LOGLEVEL)=' \"$f\" 2>/dev/null | while IFS= read -r line; do printf 'ARCNIX_SETTING\\t%s\\n' \"$line\"; done\n  done\n  printf 'ARCNIX_RULES\\t4\\n'\n  grep '^### tuple ### ' /etc/ufw/user.rules 2>/dev/null\n  printf 'ARCNIX_RULES\\t6\\n'\n  grep '^### tuple ### ' /etc/ufw/user6.rules 2>/dev/null\nelse\n  printf 'ARCNIX_MISSING\\n'\nfi\nfor d in $(find \"$base\" -mindepth 1 -maxdepth 1 -type d -name '????????????????' 2>/dev/null); do\n  if systemctl is-active --quiet \"$prefix${d##*/}.timer\" 2>/dev/null; then printf 'ARCNIX_WAITING\\n'; break; fi\ndone\nif [ -f \"$base/rolled-back\" ]; then\n  t=$(head -c 32 \"$base/rolled-back\" | tr -cd 0-9)\n  if [ -n \"$t\" ]; then printf 'ARCNIX_ROLLED_BACK\\t%s\\n' \"$(( $(date +%s) - t ))\"; fi\nfi\nprintf 'ARCNIX_DOCKER\\n'\n",
    );
    if docker {
        report.push_str("if command -v docker >/dev/null 2>&1; then timeout -k 2 15 docker ps --format '{{.Names}}\\t{{.Ports}}' 2>/dev/null </dev/null; fi\n");
    }
    report.push_str("printf 'ARCNIX_END\\n'\n");
    report
}

/// The administrator script: an optional change under a restore timer of
/// `window` seconds, then the reading.
pub fn script(change: Option<&Change>, window: u32, id: &str) -> Result<String> {
    let mut script = format!("{PRELUDE}{}{RULES_FUNCTION}", base_line());
    if let Some(change) = change {
        change.validate()?;
        validate_id(id)?;
        ensure!((60..=3600).contains(&window), "Invalid restore window");
        let mut saves = String::new();
        for (path, name) in FILES {
            saves.push_str(&format!(
                "  if [ -f {path} ]; then cp -p {path} \"$base/$id/{name}\" || failed='Cannot save the UFW files'; fi\n"
            ));
        }
        script.push_str(&format!(
            r#"if ! command -v ufw >/dev/null 2>&1; then
  failed='UFW is not installed'
elif ! command -v systemd-run >/dev/null 2>&1 || ! test -d /run/systemd/system; then
  failed='Firewall changes need systemd on the server for the restore timer'
else
  mkdir -p "$base" && chmod 700 "$base" || failed='Cannot create the folder for saved firewall files'
fi
if [ -z "$failed" ]; then
  {LOCK}
{PENDING_CHECK}fi
if [ -z "$failed" ]; then
{guard}fi
id={id}
unit="$prefix$id"
if [ -z "$failed" ]; then
  mkdir "$base/$id" || failed='Cannot save the UFW files'
  if [ -z "$failed" ]; then
{saves}    status=$(timeout -k 2 30 ufw status </dev/null) || failed='Cannot read the current UFW state'
    case "$(printf '%s\n' "$status" | head -n 1)" in
      'Status: active') state=active;;
      'Status: inactive') state=inactive;;
      *) failed='Cannot read the current UFW state';;
    esac
    printf '%s\n' "$state" > "$base/$id/state" || failed='Cannot save the UFW files'
    cat > "$base/$id.restore" <<'ARCNIX_RESTORE_SCRIPT' || failed='Cannot write the restore script'
{restore}ARCNIX_RESTORE_SCRIPT
    if [ -z "$failed" ] && ! out=$(systemd-run --quiet --unit="$unit" --on-active={window}s --timer-property=AccuracySec=1s /bin/sh "$base/$id.restore" 2>&1 </dev/null); then
      failed="Cannot start the restore timer: $out"
    fi
    if [ -n "$failed" ]; then rm -rf "$base/$id" "$base/$id.restore"; fi
  fi
fi
if [ -z "$failed" ]; then
{apply}  if [ -n "$failed" ]; then
    if /bin/sh "$base/$id.restore" quiet locked >/dev/null 2>&1; then
      systemctl stop "$unit.timer" >/dev/null 2>&1
      restored=1
    else
      failed="$failed. Could not restore UFW. Saved files: $base/$id.restoring"
    fi
  else
    pending=$id
  fi
fi
exec 9<&-
"#,
            guard = change.guard(),
            restore = restore_script(),
            apply = change.apply(),
        ));
    }
    script.push_str(&report(change.is_none()));
    Ok(script)
}

/// Stops the timer of change `id` through a new connection, unless the timer
/// already claimed the saved files, then reads.
pub fn confirm_script(id: &str) -> Result<String> {
    validate_id(id)?;
    Ok(format!(
        r#"{PRELUDE}{}{RULES_FUNCTION}id={id}
unit="$prefix$id"
{LOCK}
if [ -e "$base/$id.done" ]; then
  outcome=ARCNIX_CONFIRMED
elif [ -d "$base/$id" ]; then
  : > "$base/$id.done" || exit 1
  systemctl stop "$unit.timer" >/dev/null 2>&1
  rm -rf "$base/$id" "$base/$id.restore" "$base/rolled-back"
  outcome=ARCNIX_CONFIRMED
elif [ -e "$base/$id.undone" ]; then
  outcome=ARCNIX_UNDONE
else
  failed="Could not confirm the firewall change. Check the saved files in $base"
fi
exec 9<&-
{}"#,
        base_line(),
        report(false)
    ))
}

/// Restores change `id` now, then reads. A change whose confirmation already
/// went through (its answer may have been lost) is reported as confirmed.
pub fn rollback_script(id: &str) -> Result<String> {
    validate_id(id)?;
    Ok(format!(
        r#"{PRELUDE}{}{RULES_FUNCTION}id={id}
unit="$prefix$id"
{LOCK}
if [ -e "$base/$id.done" ]; then
  outcome=ARCNIX_CONFIRMED
elif [ -e "$base/$id.undone" ]; then
  outcome=ARCNIX_UNDONE
elif /bin/sh "$base/$id.restore" quiet locked >/dev/null 2>&1; then
  systemctl stop "$unit.timer" >/dev/null 2>&1
  outcome=ARCNIX_UNDONE
else
  failed="Could not restore UFW. Check the saved files in $base"
fi
exec 9<&-
{}"#,
        base_line(),
        report(false)
    ))
}

/// Parses one `### tuple ###` line: action, protocol, destination port and
/// address, source port and address, optionally the destination and source
/// application, then the direction with an optional interface, and an
/// optional hex-encoded comment.
fn parse_tuple(line: &str, number: usize, v6: bool) -> Rule {
    let mut rule = Rule {
        number,
        v6,
        tuple: line.to_owned(),
        ..Default::default()
    };
    let Some(rest) = line.strip_prefix("### tuple ### ") else {
        return rule;
    };
    let mut fields: Vec<&str> = rest.split_whitespace().collect();
    if let Some(comment) = fields.last().and_then(|f| f.strip_prefix("comment=")) {
        match decode_hex(comment) {
            Some(comment) => rule.comment = comment,
            None => return rule,
        }
        fields.pop();
    }
    let (action, protocol, to_port, to, from_port, from, apps, direction) = match fields.as_slice()
    {
        [a, p, dp, d, sp, s, dir] => (*a, *p, *dp, *d, *sp, *s, None, *dir),
        [a, p, dp, d, sp, s, dapp, sapp, dir] => {
            (*a, *p, *dp, *d, *sp, *s, Some((*dapp, *sapp)), *dir)
        }
        _ => return rule,
    };
    let (route, action) = match action.strip_prefix("route:") {
        Some(action) => (true, action),
        None => (false, action),
    };
    let (verdict, log) = match action.split_once('_') {
        Some((verdict, log)) => (verdict, log),
        None => (action, ""),
    };
    let Some(verdict) = Verdict::parse(verdict) else {
        return rule;
    };
    // "in", "in_eth0", or for routes "in_eth0!out_eth1".
    let first = direction.split('!').next().unwrap_or(direction);
    let (way, interface) = first.split_once('_').unwrap_or((first, ""));
    if !matches!(way, "in" | "out") {
        return rule;
    }
    let app = |name: &str| {
        if name == "-" {
            String::new()
        } else {
            name.replace("%20", " ")
        }
    };
    rule.parsed = true;
    rule.route = route;
    rule.verdict = Some(verdict);
    rule.log = log.to_owned();
    rule.protocol = protocol.to_owned();
    rule.to_port = to_port.to_owned();
    rule.to = to.to_owned();
    rule.from_port = from_port.to_owned();
    rule.from = from.to_owned();
    if let Some((to_app, from_app)) = apps {
        rule.to_app = app(to_app);
        rule.from_app = app(from_app);
    }
    rule.direction = way.to_owned();
    rule.interface = if route {
        direction.replace('!', " ")
    } else {
        interface.to_owned()
    };
    rule
}

fn decode_hex(text: &str) -> Option<String> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes: Vec<u8> = (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16))
        .collect::<std::result::Result<_, _>>()
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// What a script printed: the result of a change, then the firewall.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The change failed, with UFW's message.
    pub failed: Option<String>,
    /// A failed change was undone at once.
    pub restored: bool,
    /// What UFW printed while applying the change, lines joined by `|`.
    pub output: String,
    /// The change was applied and its restore timer is waiting.
    pub pending: Option<String>,
    /// From a confirmation: whether it stopped the timer in time.
    pub confirmed: Option<bool>,
    pub installed: bool,
    pub firewall: Firewall,
}

pub fn parse(output: &str) -> Result<Report> {
    let mut lines = output.lines();
    ensure!(
        lines.next() == Some("ARCNIX_FIREWALL_V1"),
        "Invalid firewall response"
    );
    let mut report = Report {
        installed: true,
        ..Default::default()
    };
    let firewall = &mut report.firewall;
    let mut published = std::collections::BTreeSet::new();
    let mut family = None;
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    let mut docker = false;
    let mut ended = false;
    for line in lines {
        ensure!(!ended, "Invalid firewall response");
        if line == "ARCNIX_END" {
            ended = true;
        } else if docker {
            crate::software::docker::parse_published(line, &mut published);
        } else if line == "ARCNIX_DOCKER" {
            docker = true;
        } else if let Some(message) = line.strip_prefix("ARCNIX_FAILED\t") {
            report.failed = Some(message.trim().to_owned());
        } else if line == "ARCNIX_RESTORED" {
            report.restored = true;
        } else if let Some(output) = line.strip_prefix("ARCNIX_UFW\t") {
            report.output = output.trim_end_matches('|').trim().to_owned();
        } else if let Some(id) = line.strip_prefix("ARCNIX_PENDING\t") {
            validate_id(id)?;
            report.pending = Some(id.to_owned());
        } else if line == "ARCNIX_CONFIRMED" {
            report.confirmed = Some(true);
        } else if line == "ARCNIX_UNDONE" {
            report.confirmed = Some(false);
        } else if line == "ARCNIX_MISSING" {
            report.installed = false;
        } else if line == "ARCNIX_WAITING" {
            firewall.waiting = true;
        } else if let Some(time) = line.strip_prefix("ARCNIX_ROLLED_BACK\t") {
            firewall.rolled_back = time.parse::<u64>().ok().filter(|ago| *ago < 86_400);
        } else if let Some(version) = line.strip_prefix("ARCNIX_VERSION\t") {
            firewall.version = version
                .trim()
                .strip_prefix("ufw ")
                .unwrap_or(version.trim())
                .to_owned();
        } else if let Some(status) = line.strip_prefix("ARCNIX_STATUS\t") {
            match status.trim() {
                "Status: active" => firewall.active = true,
                "Status: inactive" => {}
                "" => firewall.problem = "UFW did not report its state".into(),
                other => firewall.problem = other.to_owned(),
            }
        } else if let Some(setting) = line.strip_prefix("ARCNIX_SETTING\t") {
            let Some((key, value)) = setting.split_once('=') else {
                continue;
            };
            let value = value.trim().trim_matches(['"', '\'']).trim();
            match key {
                "IPV6" => firewall.ipv6 = value.eq_ignore_ascii_case("yes"),
                "DEFAULT_INPUT_POLICY" => firewall.incoming = Policy::from_setting(value),
                "DEFAULT_OUTPUT_POLICY" => firewall.outgoing = Policy::from_setting(value),
                "DEFAULT_FORWARD_POLICY" => firewall.routed = Policy::from_setting(value),
                "LOGLEVEL" => firewall.logging = value.to_owned(),
                _ => {}
            }
        } else if let Some(which) = line.strip_prefix("ARCNIX_RULES\t") {
            family = Some(which == "6");
        } else if line.starts_with("### tuple ### ") {
            ensure!(
                v4.len() + v6.len() < RULE_LIMIT,
                "UFW reported too many rules"
            );
            match family {
                Some(false) => v4.push(line),
                Some(true) => v6.push(line),
                None => bail!("Invalid firewall response"),
            }
        }
    }
    ensure!(ended, "Incomplete firewall response");
    let mut rules: Vec<Rule> = v4
        .iter()
        .enumerate()
        .map(|(i, line)| parse_tuple(line, i + 1, false))
        .collect();
    if firewall.ipv6 {
        let offset = rules.len();
        rules.extend(
            v6.iter()
                .enumerate()
                .map(|(i, line)| parse_tuple(line, offset + i + 1, true)),
        );
    }
    firewall.rules = rules;
    firewall.published = published.into_iter().collect();
    Ok(report)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Probe {
    root: bool,
    sudo: bool,
    systemd: bool,
    endpoint: Option<Endpoint>,
}

fn parse_probe(output: &str) -> Result<Probe> {
    let mut probe = Probe::default();
    let mut uid = None;
    for line in output.lines() {
        if let Some(value) = line.strip_prefix("ARCNIX_UID\t") {
            uid = Some(value.trim().parse::<u32>()?);
        } else if let Some(value) = line.strip_prefix("ARCNIX_SSH\t") {
            probe.endpoint = parse_endpoint(value);
        } else if let Some(value) = line.strip_prefix("ARCNIX_SUDO\t") {
            probe.sudo = value.trim() == "1";
        } else if let Some(value) = line.strip_prefix("ARCNIX_SYSTEMD\t") {
            probe.systemd = value.trim() == "1";
        }
    }
    probe.root = uid.ok_or_else(|| anyhow::anyhow!("Missing remote user ID"))? == 0;
    Ok(probe)
}

fn probe(session: &RemoteSession) -> Result<Probe> {
    let output = session.exec(PROBE)?;
    ensure!(
        output.exit_code == 0,
        "Cannot inspect the server account: {}",
        output.stderr.trim()
    );
    parse_probe(&output.stdout)
}

fn execute(
    session: &RemoteSession,
    probe: &Probe,
    script: String,
    sudo: Option<&str>,
    cancel: &AtomicBool,
) -> Result<std::result::Result<Report, Access>> {
    let ran = administrator::run(
        session,
        administrator::Request {
            label: "Firewall",
            script,
            root: probe.root,
            sudo: probe.sudo,
            password: sudo,
            limit: RESPONSE_LIMIT,
            timeout: TIMEOUT,
        },
        cancel,
    )?;
    Ok(match ran {
        Ran::Output(output) => Ok(parse(&output)?),
        Ran::Refused(access) => Err(access),
    })
}

fn fill(reading: &mut Reading, report: Report) {
    reading.installed = report.installed;
    reading.firewall = report.installed.then_some(report.firewall);
}

/// Reads UFW. `timeout_seconds` is the server's connection timeout, which
/// sets the restore window shown before a change.
pub fn read(
    session: &RemoteSession,
    sudo: Option<&str>,
    timeout_seconds: u32,
    cancel: &AtomicBool,
) -> Result<Reading> {
    let probe = probe(session)?;
    read_as(session, &probe, sudo, window(timeout_seconds), cancel)
}

fn read_as(
    session: &RemoteSession,
    probe: &Probe,
    sudo: Option<&str>,
    window: u32,
    cancel: &AtomicBool,
) -> Result<Reading> {
    let mut reading = Reading {
        endpoint: probe.endpoint,
        systemd: probe.systemd,
        window,
        ..Default::default()
    };
    if !probe.root && !probe.sudo {
        reading.access = Access::Unavailable(
            "UFW needs root. This account isn't root and the server has no sudo.".into(),
        );
        return Ok(reading);
    }
    match execute(session, probe, script(None, 60, "")?, sudo, cancel)? {
        Ok(report) => fill(&mut reading, report),
        Err(access) => reading.access = access,
    }
    Ok(reading)
}

fn change_id() -> Result<String> {
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("Cannot create a change ID: {e}"))?;
    Ok(random.iter().map(|b| format!("{b:02x}")).collect())
}

fn refusal(access: Access) -> String {
    match access {
        Access::Granted => "sudo refused".into(),
        Access::PasswordRequired { error } if error.is_empty() => {
            "sudo asked for a password".into()
        }
        Access::PasswordRequired { error } | Access::Unavailable(error) => error,
    }
}

/// Applies `change` behind the restore timer and confirms it through a new
/// connection from `reconnect`. The reading that comes back carries the
/// outcome; a change refused before the timer started is an error.
pub fn change(
    session: &RemoteSession,
    change: &Change,
    sudo: Option<&str>,
    timeout_seconds: u32,
    cancel: &AtomicBool,
    reconnect: &dyn Fn() -> Result<RemoteSession>,
) -> Result<Reading> {
    change.validate()?;
    let probe = probe(session)?;
    let current = read_as(session, &probe, sudo, window(timeout_seconds), cancel)?;
    if current.access != Access::Granted {
        return Ok(current);
    }
    ensure!(
        probe.systemd,
        "Firewall changes need systemd on the server, which runs the timer that undoes a change Arcnix can't confirm."
    );
    let Some(firewall) = current.firewall.as_ref() else {
        bail!("UFW is not installed");
    };
    ensure!(
        !firewall.waiting,
        "Another firewall change is still waiting for its confirmation. Try again in a minute."
    );
    check_lockout(change, firewall, probe.endpoint.as_ref())?;

    let id = change_id()?;
    let mut applied = execute(
        session,
        &probe,
        script(Some(change), current.window, &id)?,
        sudo,
        cancel,
    )?
    .map_err(|access| anyhow::anyhow!(refusal(access)))?;
    // From here on the change is live on the server: cancelling would only
    // leave it to the timer, so the remaining steps always run.
    let settled = AtomicBool::new(false);
    let window = current.window;
    let finish = |report: Option<Report>, outcome: Outcome| {
        let mut result = current.clone();
        match report {
            Some(report) => fill(&mut result, report),
            // Unknown until the next reading.
            None => result.firewall = None,
        }
        // Changes don't read Docker; keep what the reading before found.
        if let (Some(after), Some(before)) = (result.firewall.as_mut(), current.firewall.as_ref()) {
            after.published = before.published.clone();
        }
        result.outcome = Some(outcome);
        result
    };
    if let Some(message) = applied.failed.take() {
        let message = if applied.restored {
            format!("{message} The previous rules were restored.")
        } else {
            message
        };
        return Ok(finish(Some(applied), Outcome::Failed(message)));
    }
    ensure!(
        applied.pending.as_deref() == Some(id.as_str()),
        "The firewall change didn't report its restore timer"
    );
    // Undo now through the existing session. `restored` says why and that
    // the rules are back; `waiting` is for when that fails too and the timer
    // is left to restore them.
    let undo = |restored: String, waiting: String| -> Result<Reading> {
        Ok(
            match execute(session, &probe, rollback_script(&id)?, sudo, &settled) {
                // The confirmation went through; only its answer was lost.
                Ok(Ok(report)) if report.confirmed == Some(true) => {
                    finish(Some(report), Outcome::Confirmed)
                }
                Ok(Ok(report)) if report.confirmed == Some(false) => {
                    finish(Some(report), Outcome::RolledBack(restored))
                }
                Ok(Ok(mut report)) => {
                    let reason = report
                        .failed
                        .take()
                        .unwrap_or_else(|| "Unknown firewall state".into());
                    finish(Some(report), Outcome::Failed(reason))
                }
                Ok(Err(_)) | Err(_) => finish(None, Outcome::RolledBack(waiting)),
            },
        )
    };
    let error_text = |error: anyhow::Error| administrator::redact_text(&format!("{error:#}"), sudo);
    if let Err(error) = change.verify(&applied.firewall) {
        return undo(
            format!("{error}. The previous rules were restored."),
            format!(
                "{error}. The server's timer restores the previous rules within {window} seconds."
            ),
        );
    }
    let fresh = match reconnect() {
        Ok(fresh) => fresh,
        Err(error) => {
            let error = error_text(error);
            return undo(
                format!(
                    "Arcnix couldn't open a new SSH connection after the change ({error}), so the previous rules were restored."
                ),
                format!(
                    "Arcnix couldn't open a new SSH connection after the change ({error}). The server's timer restores the previous rules within {window} seconds."
                ),
            );
        }
    };
    let confirmed = execute(&fresh, &probe, confirm_script(&id)?, sudo, &settled);
    drop(fresh);
    let reason = match confirmed {
        Ok(Ok(report)) if report.confirmed == Some(true) => {
            return Ok(finish(Some(report), Outcome::Confirmed));
        }
        Ok(Ok(report)) if report.confirmed == Some(false) => {
            return Ok(finish(
                Some(report),
                Outcome::RolledBack(
                    "The restore timer ran before the new connection could confirm the change, so the previous rules are back.".into(),
                ),
            ));
        }
        Ok(Ok(report)) => report
            .failed
            .unwrap_or_else(|| "Unknown firewall state".into()),
        Ok(Err(access)) => refusal(access),
        Err(error) => error_text(error),
    };
    undo(
        format!(
            "The new SSH connection couldn't confirm the change ({reason}), so the previous rules were restored."
        ),
        format!(
            "The new SSH connection couldn't confirm the change ({reason}). The server's timer restores the previous rules within {window} seconds."
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUT: &str = "ARCNIX_FIREWALL_V1
ARCNIX_VERSION\tufw 0.36.2
ARCNIX_STATUS\tStatus: active
ARCNIX_SETTING\tIPV6=yes
ARCNIX_SETTING\tDEFAULT_INPUT_POLICY=\"DROP\"
ARCNIX_SETTING\tDEFAULT_OUTPUT_POLICY=\"ACCEPT\"
ARCNIX_SETTING\tDEFAULT_FORWARD_POLICY=\"DROP\"
ARCNIX_SETTING\tLOGLEVEL=low
ARCNIX_RULES\t4
### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in
### tuple ### limit tcp 2222 0.0.0.0/0 any 203.0.113.0/24 in comment=7373682062617374696f6e
### tuple ### allow any 80,443 0.0.0.0/0 any 0.0.0.0/0 Nginx%20Full - in
### tuple ### deny_log udp 53 0.0.0.0/0 any 0.0.0.0/0 in_eth1
### tuple ### route:allow tcp 8080 10.0.0.0/8 any 0.0.0.0/0 in_eth0!out_docker0
### tuple ### something new
ARCNIX_RULES\t6
### tuple ### allow tcp 22 ::/0 any ::/0 in
ARCNIX_ROLLED_BACK\t3600
ARCNIX_DOCKER
web\t0.0.0.0:8080->80/tcp, [::]:8080->80/tcp
db\t127.0.0.1:5432->5432/tcp
ARCNIX_END
";

    fn firewall() -> Firewall {
        parse(OUTPUT).unwrap().firewall
    }

    fn endpoint(client: &str, port: u16) -> Endpoint {
        Endpoint {
            client: client.parse().unwrap(),
            server: "198.51.100.10".parse().unwrap(),
            port,
        }
    }

    fn rule(verdict: Verdict, port: &str, source: &str) -> NewRule {
        NewRule {
            verdict,
            protocol: Protocol::Tcp,
            port: port.into(),
            source: source.into(),
            comment: String::new(),
        }
    }

    #[test]
    fn parses_status_policies_and_rules() {
        let report = parse(OUTPUT).unwrap();
        assert!(report.installed && report.failed.is_none() && report.pending.is_none());
        let f = report.firewall;
        assert_eq!(f.version, "0.36.2");
        assert!(f.active && f.ipv6 && f.problem.is_empty());
        assert_eq!(f.incoming, Some(Policy::Deny));
        assert_eq!(f.outgoing, Some(Policy::Allow));
        assert_eq!(f.routed, Some(Policy::Deny));
        assert_eq!(f.logging, "low");
        assert_eq!(f.rolled_back, Some(3600));
        assert_eq!(f.rules.len(), 7);
        assert_eq!(
            f.rules.iter().map(|r| r.number).collect::<Vec<_>>(),
            [1, 2, 3, 4, 5, 6, 7]
        );

        let ssh = &f.rules[0];
        assert!(ssh.parsed && !ssh.v6 && !ssh.route);
        assert_eq!(ssh.verdict, Some(Verdict::Allow));
        assert_eq!((ssh.protocol.as_str(), ssh.to_port.as_str()), ("tcp", "22"));
        assert_eq!(ssh.from, "0.0.0.0/0");

        let limited = &f.rules[1];
        assert_eq!(limited.verdict, Some(Verdict::Limit));
        assert_eq!(limited.from, "203.0.113.0/24");
        assert_eq!(limited.comment, "ssh bastion");

        let app = &f.rules[2];
        assert_eq!(app.to_app, "Nginx Full");
        assert_eq!(app.from_app, "");
        assert_eq!(app.to_port, "80,443");

        let logged = &f.rules[3];
        assert_eq!(logged.verdict, Some(Verdict::Deny));
        assert_eq!(logged.log, "log");
        assert_eq!(logged.interface, "eth1");

        let route = &f.rules[4];
        assert!(route.route);
        assert_eq!(route.interface, "in_eth0 out_docker0");

        assert!(!f.rules[5].parsed);
        assert_eq!(f.rules[5].tuple, "### tuple ### something new");

        assert!(f.rules[6].v6 && f.rules[6].number == 7);
        assert_eq!(
            f.published,
            [Published {
                container: "web".into(),
                port: "8080/tcp".into()
            }]
        );
    }

    #[test]
    fn leaves_out_ipv6_rules_when_ipv6_is_off() {
        let output = OUTPUT.replace("IPV6=yes", "IPV6=no");
        let f = parse(&output).unwrap().firewall;
        assert!(!f.ipv6);
        assert_eq!(f.rules.len(), 6);
        assert!(f.rules.iter().all(|r| !r.v6));
    }

    #[test]
    fn reads_change_results_and_missing_ufw() {
        let report = parse(
            "ARCNIX_FIREWALL_V1\nARCNIX_FAILED\tERROR: Bad port\nARCNIX_RESTORED\nARCNIX_MISSING\nARCNIX_DOCKER\nARCNIX_END\n",
        )
        .unwrap();
        assert_eq!(report.failed.as_deref(), Some("ERROR: Bad port"));
        assert!(report.restored && !report.installed);

        let report = parse(
            "ARCNIX_FIREWALL_V1\nARCNIX_PENDING\t0123456789abcdef\nARCNIX_STATUS\tStatus: inactive\nARCNIX_DOCKER\nARCNIX_END\n",
        )
        .unwrap();
        assert_eq!(report.pending.as_deref(), Some("0123456789abcdef"));
        assert!(!report.firewall.active);

        let report = parse(
            "ARCNIX_FIREWALL_V1\nARCNIX_CONFIRMED\nARCNIX_STATUS\tERROR: problem running ufw-init\nARCNIX_DOCKER\nARCNIX_END\n",
        )
        .unwrap();
        assert_eq!(report.confirmed, Some(true));
        assert_eq!(report.firewall.problem, "ERROR: problem running ufw-init");

        assert!(parse("ARCNIX_FIREWALL_V1\nARCNIX_DOCKER\n").is_err());
        assert!(parse("ARCNIX_FIREWALL_V1\nARCNIX_PENDING\tx;rm\nARCNIX_END\n").is_err());
        assert!(parse("hello\nARCNIX_END\n").is_err());
    }

    #[test]
    fn parses_the_probe() {
        let probe = parse_probe(
            "ARCNIX_UID\t1000\nARCNIX_SSH\t::ffff:203.0.113.7 51022 198.51.100.10 2222\nARCNIX_SUDO\t1\nARCNIX_SYSTEMD\t1\n",
        )
        .unwrap();
        assert!(!probe.root && probe.sudo && probe.systemd);
        assert_eq!(probe.endpoint, Some(endpoint("203.0.113.7", 2222)));
        let probe = parse_probe("ARCNIX_UID\t0\nARCNIX_SSH\t\nARCNIX_SYSTEMD\t0\n").unwrap();
        assert!(probe.root && !probe.systemd && probe.endpoint.is_none());
        assert!(
            parse_endpoint("fe80::1%eth0 50000 fe80::2%eth0 22")
                .is_some_and(|e| e.client.is_ipv6())
        );
        assert!(parse_probe("ARCNIX_SUDO\t1\n").is_err());
    }

    #[test]
    fn validates_new_rules() {
        assert!(rule(Verdict::Allow, "22", "").validate().is_ok());
        assert!(
            rule(Verdict::Allow, "8000:8100", "203.0.113.0/24")
                .validate()
                .is_ok()
        );
        assert!(
            rule(Verdict::Allow, "80,443", "2001:db8::/32")
                .validate()
                .is_ok()
        );
        assert!(rule(Verdict::Allow, "", "").validate().is_ok());
        for port in ["0", "65536", "22;reboot", "100:90", "-1", "22,", "a"] {
            assert!(rule(Verdict::Allow, port, "").validate().is_err(), "{port}");
        }
        for source in ["any", "10.0.0.0/33", "host.example", "10.0.0.1/", "$(id)"] {
            assert!(
                rule(Verdict::Allow, "22", source).validate().is_err(),
                "{source}"
            );
        }
        let mut any = rule(Verdict::Allow, "80,443", "");
        any.protocol = Protocol::Any;
        assert!(any.validate().is_err());
        any.port = "80".into();
        assert!(any.validate().is_ok());
        let mut commented = rule(Verdict::Allow, "22", "");
        commented.comment = "管理 SSH (office)".into();
        assert!(commented.validate().is_ok());
        commented.comment = "it's".into();
        assert!(commented.validate().is_err());
        assert!(
            Change::Delete {
                number: 1,
                tuple: "rm -rf /".into()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn refuses_changes_that_would_lock_out_the_connection() {
        let f = firewall();
        let me = endpoint("192.0.2.50", 22);
        assert!(allows(&f, &me));

        // Deleting the only rule for port 22 from anywhere blocks it.
        let delete = Change::Delete {
            number: 1,
            tuple: f.rules[0].tuple.clone(),
        };
        assert!(check_lockout(&delete, &f, Some(&me)).is_err());
        // Deleting the IPv6 copy doesn't matter to an IPv4 client.
        let delete_v6 = Change::Delete {
            number: 7,
            tuple: f.rules[6].tuple.clone(),
        };
        assert!(check_lockout(&delete_v6, &f, Some(&me)).is_ok());
        let me6 = Endpoint {
            client: "2001:db8::5".parse().unwrap(),
            server: "2001:db8::10".parse().unwrap(),
            port: 22,
        };
        assert!(check_lockout(&delete_v6, &f, Some(&me6)).is_err());

        // A deny added after the allow never matches first.
        let deny = Change::Add(rule(Verdict::Deny, "22", "192.0.2.50"));
        assert!(check_lockout(&deny, &f, Some(&me)).is_ok());

        // On port 2222 only 203.0.113.0/24 is allowed (limited).
        let bastion = endpoint("203.0.113.9", 2222);
        assert!(allows(&f, &bastion));
        assert!(!allows(&f, &endpoint("192.0.2.50", 2222)));
        let delete_limit = Change::Delete {
            number: 2,
            tuple: f.rules[1].tuple.clone(),
        };
        assert!(check_lockout(&delete_limit, &f, Some(&bastion)).is_err());

        // Policies and enabling.
        let mut open = f.clone();
        open.rules.clear();
        open.incoming = Some(Policy::Allow);
        let deny_in = Change::Policy {
            direction: Direction::Incoming,
            policy: Policy::Deny,
        };
        assert!(check_lockout(&deny_in, &open, Some(&me)).is_err());
        let deny_out = Change::Policy {
            direction: Direction::Outgoing,
            policy: Policy::Deny,
        };
        assert!(check_lockout(&deny_out, &open, Some(&me)).is_ok());
        let mut inactive = open.clone();
        inactive.active = false;
        inactive.incoming = Some(Policy::Deny);
        assert!(check_lockout(&Change::Enable, &inactive, Some(&me)).is_err());
        inactive.rules = NewRule {
            protocol: Protocol::Any,
            ..rule(Verdict::Allow, "22", "")
        }
        .rules(true);
        assert!(check_lockout(&Change::Enable, &inactive, Some(&me)).is_ok());
        assert!(check_lockout(&Change::Enable, &inactive, None).is_err());
        assert!(check_lockout(&Change::Disable, &inactive, None).is_ok());

        // An interface rule can't be judged: it doesn't count as allowing.
        let mut interface = inactive.clone();
        interface.rules[0].interface = "eth0".into();
        assert!(check_lockout(&Change::Enable, &interface, Some(&me)).is_err());
        // A firewall that already seems to block the connection isn't judged.
        let mut blocked = f.clone();
        blocked.rules.remove(0);
        assert!(check_lockout(&deny_in, &blocked, Some(&me)).is_ok());
    }

    #[test]
    fn matches_new_rules_against_what_ufw_lists() {
        let f = firewall();
        assert!(
            Change::Add(rule(Verdict::Allow, "22", ""))
                .verify(&f)
                .is_ok()
        );
        let mut limited = rule(Verdict::Limit, "2222", "203.0.113.0/24");
        limited.comment = "ssh bastion".into();
        assert!(Change::Add(limited.clone()).verify(&f).is_ok());
        limited.comment.clear();
        assert!(Change::Add(limited).verify(&f).is_err());
        assert!(
            Change::Add(rule(Verdict::Allow, "23", ""))
                .verify(&f)
                .is_err()
        );
        // UFW stores a host address without its prefix.
        let mut host = f.clone();
        host.rules = rule(Verdict::Allow, "22", "192.0.2.5").rules(true);
        host.rules[0].from = "192.0.2.5".into();
        assert!(
            Change::Add(rule(Verdict::Allow, "22", "192.0.2.5/32"))
                .verify(&host)
                .is_ok()
        );
        assert!(
            Change::Policy {
                direction: Direction::Incoming,
                policy: Policy::Deny
            }
            .verify(&f)
            .is_ok()
        );
        assert!(Change::Disable.verify(&f).is_err());
    }

    #[test]
    fn builds_change_scripts() {
        let id = "0123456789abcdef";
        let mut new = rule(Verdict::Allow, "22", "203.0.113.0/24");
        new.comment = "office (main)".into();
        let script = script(Some(&Change::Add(new)), 90, id).unwrap();
        // The timer starts before UFW changes anything.
        let timer = script.find("systemd-run --quiet").unwrap();
        let apply = script.find("ufw 'allow' 'in'").unwrap();
        assert!(timer < apply, "{script}");
        assert!(script.contains("--on-active=90s"));
        assert!(script.contains(
            "ufw 'allow' 'in' 'proto' 'tcp' 'from' '203.0.113.0/24' 'to' 'any' 'port' '22' 'comment' 'office (main)'"
        ));
        assert!(script.contains("<<'ARCNIX_RESTORE_SCRIPT'"));
        assert!(script.contains("cp -p /etc/default/ufw \"$base/$id/default-ufw\""));
        assert!(script.find("ARCNIX_FIREWALL_V1").unwrap() > apply);

        let delete = Change::Delete {
            number: 3,
            tuple: "### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in".into(),
        };
        let script = super::script(Some(&delete), 60, id).unwrap();
        let guard = script.find("sed -n '3p'").unwrap();
        assert!(guard < script.find("systemd-run --quiet").unwrap());
        assert!(script.contains("ufw '--force' 'delete' '3'"));

        assert!(super::script(Some(&Change::Enable), 30, id).is_err());
        assert!(super::script(Some(&Change::Enable), 60, "../x").is_err());
        assert!(!super::script(None, 60, "").unwrap().contains("systemd-run"));
        assert!(
            confirm_script(id)
                .unwrap()
                .contains(": > \"$base/$id.done\" || exit 1")
        );
        assert!(rollback_script("nope").is_err());
        assert_eq!(window(15), 120);
        assert_eq!(window(60), 210);
    }

    #[test]
    fn reads_settings_the_way_ufw_does() {
        let output = OUTPUT
            .replace("IPV6=yes", "IPV6=\"YES\" ")
            .replace("DEFAULT_INPUT_POLICY=\"DROP\"", "DEFAULT_INPUT_POLICY=drop")
            .replace("ROLLED_BACK\t3600", "ROLLED_BACK\t90000");
        let f = parse(&output).unwrap().firewall;
        assert!(f.ipv6 && f.rules.iter().any(|r| r.v6));
        assert_eq!(f.incoming, Some(Policy::Deny));
        // A rollback more than a day ago is no longer news.
        assert_eq!(f.rolled_back, None);
        let f = parse(&OUTPUT.replace("ROLLED_BACK\t3600", "ROLLED_BACK\t-5"))
            .unwrap()
            .firewall;
        assert_eq!(f.rolled_back, None);
    }

    #[test]
    fn changes_skip_docker_and_remember_confirmations() {
        let id = "0123456789abcdef";
        assert!(script(None, 60, "").unwrap().contains("docker ps"));
        let change = script(Some(&Change::Enable), 120, id).unwrap();
        assert!(!change.contains("docker ps") && change.contains("ARCNIX_DOCKER"));
        let confirm = confirm_script(id).unwrap();
        assert!(!confirm.contains("docker ps"));
        assert!(confirm.contains(": > \"$base/$id.done\""));
        // A rollback after a lost confirmation answer reports the confirmation.
        let rollback = rollback_script(id).unwrap();
        let done = rollback.find("if [ -e \"$base/$id.done\" ]").unwrap();
        assert!(done < rollback.find("systemctl stop").unwrap());
        assert!(change.contains("-name '*.done'") && change.contains("-mmin +60"));
    }

    #[test]
    fn restore_script_claims_the_saved_files_first() {
        let restore = restore_script();
        let claim = restore
            .find("mv \"$base/$id\" \"$base/$id.restoring\"")
            .unwrap();
        assert!(claim < restore.find("cp -p").unwrap());
        for (path, name) in FILES {
            assert!(restore.contains(&format!("cp -p \"$d/{name}\" {path}")));
        }
        assert!(restore.contains("ufw --force enable"));
        assert!(restore.contains("ufw --force disable"));
        assert!(!restore.contains("ARCNIX_RESTORE_SCRIPT"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn keeps_the_snapshot_when_reload_fails_and_retries_the_restore() -> Result<()> {
        use std::fs;
        use std::process::Command;

        let root = tempfile::tempdir()?;
        let base = root.path();
        let id = "0123456789abcdef";
        let saved = base.join(id);
        fs::create_dir(&saved)?;
        fs::write(saved.join("state"), "active\n")?;
        fs::write(saved.join("user.rules"), "original rules")?;
        fs::write(base.join("user6.rules"), "created by change")?;
        let runner = base.join(format!("{id}.restore"));
        let mut script = restore_script()
            .replace(STATE_DIRECTORY, &quote(&base.to_string_lossy()))
            .replace("ufw --force enable", "true")
            .replace("ufw --force disable", "false")
            .replace("ufw reload", "test -f \"$base/reload-ok\"");
        for (path, name) in FILES {
            script = script.replace(path, &quote(&base.join(name).to_string_lossy()));
        }
        fs::write(&runner, script)?;
        let run = || Command::new("sh").arg(&runner).arg("quiet").status();
        assert!(!run()?.success());
        assert!(base.join(format!("{id}.restoring/user.rules")).is_file());
        assert!(!base.join(format!("{id}.undone")).exists());
        fs::write(base.join("reload-ok"), "")?;
        assert!(run()?.success());
        assert_eq!(
            fs::read_to_string(base.join("user.rules"))?,
            "original rules"
        );
        assert!(base.join(format!("{id}.undone")).is_file());
        assert!(!base.join("user6.rules").exists());
        assert!(!runner.exists());
        Ok(())
    }

    /// Writes the generated scripts for a shell check:
    /// `ARCNIX_DUMP_FIREWALL=<dir> cargo test -p arcnix-core dump_firewall_scripts`.
    #[test]
    fn dump_firewall_scripts() {
        let Ok(directory) = std::env::var("ARCNIX_DUMP_FIREWALL") else {
            return;
        };
        let id = "0123456789abcdef";
        let directory = std::path::Path::new(&directory);
        std::fs::write(directory.join("read.sh"), script(None, 60, "").unwrap()).unwrap();
        std::fs::write(
            directory.join("add.sh"),
            script(Some(&Change::Add(rule(Verdict::Allow, "22", ""))), 60, id).unwrap(),
        )
        .unwrap();
        std::fs::write(
            directory.join("delete.sh"),
            script(
                Some(&Change::Delete {
                    number: 1,
                    tuple: "### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in".into(),
                }),
                60,
                id,
            )
            .unwrap(),
        )
        .unwrap();
        std::fs::write(directory.join("confirm.sh"), confirm_script(id).unwrap()).unwrap();
        std::fs::write(directory.join("rollback.sh"), rollback_script(id).unwrap()).unwrap();
        std::fs::write(directory.join("restore.sh"), restore_script()).unwrap();
    }
}
