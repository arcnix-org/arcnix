//! User-configured SSH port forwarding: local (`-L`), remote (`-R`), and dynamic SOCKS5 (`-D`).
use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::net::{Ipv6Addr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use ssh2::{Channel, ErrorCode, Session};
use zeroize::Zeroizing;

use super::browser_proxy::{Diagnosis, Relay, Request, Target, request};
use crate::config::model::ServerProfile;
use crate::connection::remote::PendingConnection;
use crate::connection::transport_error;

pub const MAX_RULES_PER_SERVER: usize = 64;
pub const MAX_LABEL_LEN: usize = 96;
pub const MAX_HOST_LEN: usize = 255;

const MAX_CLIENTS: usize = 64;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const LOCAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const EAGAIN: ErrorCode = ErrorCode::Session(-37);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForwardKind {
    #[default]
    Local,
    Remote,
    Dynamic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindScope {
    #[default]
    Loopback,
    AllInterfaces,
}

impl BindScope {
    pub fn address(self) -> &'static str {
        match self {
            Self::Loopback => "127.0.0.1",
            Self::AllInterfaces => "0.0.0.0",
        }
    }
}

fn is_loopback(scope: &BindScope) -> bool {
    *scope == BindScope::Loopback
}

fn is_zero(port: &u16) -> bool {
    *port == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortForwardRule {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub kind: ForwardKind,
    #[serde(default, skip_serializing_if = "is_loopback")]
    pub bind_scope: BindScope,
    pub listen_port: u16,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_host: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub target_port: u16,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_start: bool,
}

impl PortForwardRule {
    pub fn validate(&self) -> Result<()> {
        let id = self.id.trim();
        ensure!(
            !id.is_empty() && id.len() <= 128 && !self.id.chars().any(char::is_control),
            "Invalid port forwarding rule identifier"
        );
        ensure!(
            self.name.len() <= MAX_LABEL_LEN && !self.name.chars().any(char::is_control),
            "Rule name must be at most 96 characters without control characters"
        );
        match self.kind {
            ForwardKind::Local | ForwardKind::Remote => {
                let normalized = normalize_target_host(&self.target_host)?;
                ensure!(!normalized.is_empty(), "Enter a target host");
                ensure!(
                    self.target_port != 0,
                    "Target port must be between 1 and 65535"
                );
            }
            ForwardKind::Dynamic => {
                ensure!(
                    self.target_host.trim().is_empty() && self.target_port == 0,
                    "SOCKS5 proxy rules do not take a fixed target host or port"
                );
            }
        }
        Ok(())
    }

    pub fn normalized_target_host(&self) -> Result<String> {
        normalize_target_host(&self.target_host)
    }

    pub fn format_target(&self) -> String {
        let host = self
            .target_host
            .trim()
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(self.target_host.trim());
        if host.contains(':') {
            format!("[{host}]:{}", self.target_port)
        } else {
            format!("{host}:{}", self.target_port)
        }
    }

    pub fn listen_endpoint(&self, bound_port: Option<u16>) -> String {
        let addr = self.bind_scope.address();
        match bound_port.or((self.listen_port != 0).then_some(self.listen_port)) {
            Some(port) => format!("{addr}:{port}"),
            None => format!("{addr}:0"),
        }
    }

    pub fn copyable_address(&self, bound_port: Option<u16>) -> Option<String> {
        let port = bound_port.or((self.listen_port != 0).then_some(self.listen_port))?;
        let host = match self.bind_scope {
            BindScope::Loopback => "127.0.0.1",
            BindScope::AllInterfaces => "127.0.0.1",
        };
        Some(match self.kind {
            ForwardKind::Dynamic => format!("socks5h://{host}:{port}"),
            ForwardKind::Local | ForwardKind::Remote => format!("{host}:{port}"),
        })
    }

    pub fn display_title(&self) -> String {
        let trimmed = self.name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
        self.route_summary(None)
    }

    pub fn route_summary(&self, bound_port: Option<u16>) -> String {
        let listen = self.listen_endpoint(bound_port);
        match self.kind {
            ForwardKind::Local => format!("{listen} -> {}", self.format_target()),
            ForwardKind::Remote => format!("{listen} -> {}", self.format_target()),
            ForwardKind::Dynamic => format!("socks5h://{listen}"),
        }
    }
}

pub fn normalize_target_host(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "Enter a target host");
    ensure!(
        trimmed.len() <= MAX_HOST_LEN && !trimmed.chars().any(char::is_control),
        "Target host is invalid"
    );
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(trimmed);
    if unbracketed.parse::<Ipv6Addr>().is_ok() {
        return Ok(unbracketed.to_owned());
    }
    ensure!(
        !trimmed.contains(':')
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
            && !trimmed.starts_with('.')
            && !trimmed.ends_with('.'),
        "Enter a valid hostname or IP address"
    );
    Ok(trimmed.to_owned())
}

pub fn validate_rules(rules: &[PortForwardRule]) -> Result<()> {
    ensure!(
        rules.len() <= MAX_RULES_PER_SERVER,
        "At most 64 port forwarding rules are supported per server"
    );
    let mut ids = HashSet::new();
    let mut local_ports = HashSet::new();
    let mut remote_ports = HashSet::new();
    for rule in rules {
        rule.validate()?;
        ensure!(
            ids.insert(rule.id.as_str()),
            "Duplicate port forwarding rule identifier"
        );
        if rule.listen_port != 0 {
            let used = match rule.kind {
                ForwardKind::Local | ForwardKind::Dynamic => &mut local_ports,
                ForwardKind::Remote => &mut remote_ports,
            };
            ensure!(
                used.insert(rule.listen_port),
                "Listen port {} is already used by another rule on this server",
                rule.listen_port
            );
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TunnelEvent {
    Ready {
        bound_port: u16,
    },
    Stats {
        active_connections: usize,
        total_connections: u64,
    },
    ChannelWarning(Diagnosis),
}

pub fn run_rule(
    profile: &ServerProfile,
    fingerprint: &str,
    secret: Zeroizing<String>,
    rule: &PortForwardRule,
    stopped: impl Fn() -> bool,
    mut on_event: impl FnMut(TunnelEvent),
) -> Result<()> {
    rule.validate()?;
    match rule.kind {
        ForwardKind::Local => {
            let target_host = rule.normalized_target_host()?;
            let listener = bind_local(rule.bind_scope, rule.listen_port)?;
            let bound_port = listener.local_addr()?.port();
            let session = open_transport(profile, fingerprint, secret)?;
            if stopped() {
                return Ok(());
            }
            session.set_blocking(false);
            on_event(TunnelEvent::Ready { bound_port });
            serve_local_listener(
                &listener,
                &session,
                Some((target_host.as_str(), rule.target_port)),
                stopped,
                on_event,
            )
        }
        ForwardKind::Dynamic => {
            let listener = bind_local(rule.bind_scope, rule.listen_port)?;
            let bound_port = listener.local_addr()?.port();
            let session = open_transport(profile, fingerprint, secret)?;
            if stopped() {
                return Ok(());
            }
            session.set_blocking(false);
            on_event(TunnelEvent::Ready { bound_port });
            serve_local_listener(&listener, &session, None, stopped, on_event)
        }
        ForwardKind::Remote => {
            let target_host = rule.normalized_target_host()?;
            let session = open_transport(profile, fingerprint, secret)?;
            if stopped() {
                return Ok(());
            }
            session.set_timeout(15_000);
            let (mut remote_listener, reported_port) = session
                .channel_forward_listen(rule.listen_port, Some(rule.bind_scope.address()), None)
                .map_err(|err| {
                    anyhow::anyhow!(
                        "The SSH server refused remote port {} ({})",
                        rule.listen_port,
                        err.message()
                    )
                })?;
            let bound_port = if reported_port == 0 {
                rule.listen_port
            } else {
                reported_port
            };
            ensure!(
                bound_port != 0,
                "The SSH server did not report the allocated remote port"
            );
            session.set_blocking(false);
            on_event(TunnelEvent::Ready { bound_port });
            let outcome = serve_remote_listener(
                &mut remote_listener,
                &session,
                &target_host,
                rule.target_port,
                &stopped,
                on_event,
            );
            // Switch back to a bounded blocking cancel so OpenSSH releases the remote port at once.
            session.set_blocking(true);
            session.set_timeout(2_000);
            drop(remote_listener);
            outcome
        }
    }
}

fn bind_local(scope: BindScope, port: u16) -> Result<TcpListener> {
    let addr = scope.address();
    let listener = TcpListener::bind((addr, port))
        .with_context(|| format!("Cannot bind local address {addr}:{port}"))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn open_transport(
    profile: &ServerProfile,
    fingerprint: &str,
    secret: Zeroizing<String>,
) -> Result<Session> {
    let settings = profile.connection.unwrap_or_default();
    let session = PendingConnection::open_for_known_host(profile, fingerprint)?
        .authenticate_transport(&secret, fingerprint)?;
    drop(secret);
    // Keep transport NAT state alive without requesting SSH_MSG_REQUEST_FAILURE
    // replies that libssh2 leaves queued ahead of global tcpip-forward requests.
    session.set_keepalive(false, settings.keepalive_seconds);
    Ok(session)
}

enum LocalPhase {
    Greeting,
    Request,
    Waiting(Target),
    Connecting { target: Target, since: Instant },
    Relay(Box<Relay>),
    Reject,
}

struct LocalClient {
    socket: TcpStream,
    phase: LocalPhase,
    created: Instant,
    input: Vec<u8>,
    reply: Vec<u8>,
    sent: usize,
    counted: bool,
}

impl LocalClient {
    fn new(socket: TcpStream, fixed: Option<(&str, u16)>) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        socket.set_nodelay(true)?;
        Ok(Self {
            socket,
            phase: fixed.map_or(LocalPhase::Greeting, |(host, port)| {
                LocalPhase::Waiting(Target {
                    host: host.to_owned(),
                    port,
                })
            }),
            created: Instant::now(),
            input: Vec::new(),
            reply: Vec::new(),
            sent: 0,
            counted: false,
        })
    }

    fn connect_reply(&mut self, status: u8) {
        self.reply = vec![5, status, 0, 1, 0, 0, 0, 0, 0, 0];
        self.sent = 0;
    }

    fn handshake(&mut self) -> io::Result<bool> {
        if self.sent < self.reply.len() {
            match self.socket.write(&self.reply[self.sent..]) {
                Ok(0) => return Ok(false),
                Ok(count) => self.sent += count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(true),
                Err(error) => return Err(error),
            }
            if self.sent < self.reply.len() {
                return Ok(true);
            }
        }
        if matches!(self.phase, LocalPhase::Reject) {
            return Ok(false);
        }
        if !matches!(self.phase, LocalPhase::Greeting | LocalPhase::Request) {
            return Ok(true);
        }
        let mut incoming = [0; 1024];
        match self.socket.read(&mut incoming) {
            Ok(0) => return Ok(false),
            Ok(count) => self.input.extend_from_slice(&incoming[..count]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        if matches!(self.phase, LocalPhase::Greeting) && self.input.len() >= 2 {
            let end = 2 + usize::from(self.input[1]);
            if self.input.len() >= end {
                let accepted = self.input[0] == 5 && self.input[2..end].contains(&0);
                self.reply = vec![5, if accepted { 0 } else { 255 }];
                self.sent = 0;
                self.input.drain(..end);
                self.phase = if accepted {
                    LocalPhase::Request
                } else {
                    LocalPhase::Reject
                };
            }
        } else if matches!(self.phase, LocalPhase::Request) {
            match request(&self.input) {
                Request::Connect(target, used) => {
                    self.input.drain(..used);
                    self.phase = LocalPhase::Waiting(target);
                }
                Request::Reject(code) => {
                    self.connect_reply(code);
                    self.phase = LocalPhase::Reject;
                }
                Request::Incomplete => {}
            }
        }
        Ok(true)
    }
}

fn serve_local_listener(
    listener: &TcpListener,
    session: &Session,
    fixed: Option<(&str, u16)>,
    stopped: impl Fn() -> bool,
    mut on_event: impl FnMut(TunnelEvent),
) -> Result<()> {
    let mut clients = Vec::<LocalClient>::new();
    let mut opening = false;
    let mut total_connections = 0u64;
    let mut reported_active = 0usize;
    let mut reported_total = 0u64;

    while !stopped() {
        let mut progress = false;
        if clients.len() < MAX_CLIENTS {
            match listener.accept() {
                Ok((socket, _)) => {
                    if let Ok(client) = LocalClient::new(socket, fixed) {
                        clients.push(client);
                        progress = true;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
        let mut index = 0;
        while index < clients.len() {
            let client = &mut clients[index];
            let mut keep = true;
            match &mut client.phase {
                LocalPhase::Connecting { target, since } => {
                    if since.elapsed() > CONNECT_TIMEOUT {
                        bail!("SSH port forwarding channel timed out");
                    }
                    match session.channel_direct_tcpip(&target.host, target.port, None) {
                        Ok(channel) => {
                            if fixed.is_none() {
                                client.connect_reply(0);
                            }
                            client.phase =
                                LocalPhase::Relay(Box::new(Relay::new(channel, &client.input)));
                            client.input.clear();
                            if !client.counted {
                                client.counted = true;
                                total_connections += 1;
                            }
                            opening = false;
                            progress = true;
                        }
                        Err(error) if error.code() == EAGAIN => {}
                        Err(error) => {
                            let diagnosis =
                                if error.message().ends_with("(administratively prohibited)") {
                                    Diagnosis::ForwardingDenied
                                } else if error.message().ends_with("(connect failed)") {
                                    Diagnosis::DestinationUnreachable
                                } else {
                                    Diagnosis::ForwardingFailed
                                };
                            let error = anyhow::Error::new(error);
                            if transport_error::is_connection_error(&error) {
                                return Err(error);
                            }
                            on_event(TunnelEvent::ChannelWarning(diagnosis));
                            if fixed.is_none() {
                                client.connect_reply(5);
                            }
                            client.phase = LocalPhase::Reject;
                            opening = false;
                        }
                    }
                }
                _ => {
                    keep = client.handshake().unwrap_or(false);
                    if let LocalPhase::Relay(relay) = &mut client.phase {
                        if !keep {
                            relay.closing = true;
                        }
                        if client.sent == client.reply.len() {
                            progress |= relay.tick(&mut client.socket, session)?;
                        }
                        keep = !relay.closed();
                    } else if client.created.elapsed() > HANDSHAKE_TIMEOUT {
                        keep = false;
                    } else if !opening && matches!(client.phase, LocalPhase::Waiting(_)) {
                        let LocalPhase::Waiting(target) =
                            std::mem::replace(&mut client.phase, LocalPhase::Reject)
                        else {
                            unreachable!()
                        };
                        client.phase = LocalPhase::Connecting {
                            target,
                            since: Instant::now(),
                        };
                        opening = true;
                        progress = true;
                    }
                }
            }
            if keep {
                index += 1;
            } else {
                clients.swap_remove(index);
            }
        }
        let active_connections = clients
            .iter()
            .filter(|c| matches!(c.phase, LocalPhase::Relay(_)))
            .count();
        if active_connections != reported_active || total_connections != reported_total {
            reported_active = active_connections;
            reported_total = total_connections;
            on_event(TunnelEvent::Stats {
                active_connections,
                total_connections,
            });
        }
        if !progress {
            session.keepalive_send().context("SSH keepalive failed")?;
            std::thread::sleep(Duration::from_millis(if clients.is_empty() {
                18
            } else {
                4
            }));
        }
    }
    Ok(())
}

struct PendingLocal {
    channel: Option<Channel>,
    rx: mpsc::Receiver<io::Result<TcpStream>>,
}

struct RemoteRelay {
    socket: TcpStream,
    relay: Relay,
}

fn connect_local_target(host: &str, port: u16) -> io::Result<TcpStream> {
    let mut last_err = io::Error::new(io::ErrorKind::NotFound, "No target address resolved");
    let addrs: Vec<_> = if let Ok(v6) = host.parse::<Ipv6Addr>() {
        vec![std::net::SocketAddr::new(v6.into(), port)]
    } else {
        (host, port).to_socket_addrs()?.collect()
    };
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, LOCAL_CONNECT_TIMEOUT) {
            Ok(stream) => {
                stream.set_nonblocking(true)?;
                stream.set_nodelay(true)?;
                return Ok(stream);
            }
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

fn serve_remote_listener(
    remote_listener: &mut ssh2::Listener,
    session: &Session,
    target_host: &str,
    target_port: u16,
    stopped: impl Fn() -> bool,
    mut on_event: impl FnMut(TunnelEvent),
) -> Result<()> {
    let mut pending = Vec::<PendingLocal>::new();
    let mut relays = Vec::<RemoteRelay>::new();
    let mut closing = Vec::<Channel>::new();
    let mut total_connections = 0u64;
    let mut reported_active = 0usize;
    let mut reported_total = 0u64;

    while !stopped() {
        let mut progress = false;
        if pending.len() + relays.len() < MAX_CLIENTS {
            match remote_listener.accept() {
                Ok(channel) => {
                    let (tx, rx) = mpsc::channel();
                    let host = target_host.to_owned();
                    std::thread::spawn(move || {
                        let _ = tx.send(connect_local_target(&host, target_port));
                    });
                    pending.push(PendingLocal {
                        channel: Some(channel),
                        rx,
                    });
                    progress = true;
                }
                Err(error) if error.code() == EAGAIN => {}
                Err(error) => {
                    let error = anyhow::Error::new(error);
                    if transport_error::is_connection_error(&error) {
                        return Err(error);
                    }
                }
            }
        }

        let mut p_idx = 0;
        while p_idx < pending.len() {
            match pending[p_idx].rx.try_recv() {
                Ok(Ok(socket)) => {
                    let item = pending.swap_remove(p_idx);
                    if let Some(channel) = item.channel {
                        relays.push(RemoteRelay {
                            socket,
                            relay: Relay::new(channel, &[]),
                        });
                        total_connections += 1;
                        progress = true;
                    }
                }
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                    let item = pending.swap_remove(p_idx);
                    on_event(TunnelEvent::ChannelWarning(
                        Diagnosis::DestinationUnreachable,
                    ));
                    if let Some(channel) = item.channel {
                        closing.push(channel);
                    }
                    progress = true;
                }
                Err(TryRecvError::Empty) => p_idx += 1,
            }
        }

        closing.retain_mut(|channel| matches!(channel.close(), Err(err) if err.code() == EAGAIN));

        let mut r_idx = 0;
        while r_idx < relays.len() {
            let entry = &mut relays[r_idx];
            progress |= entry.relay.tick(&mut entry.socket, session)?;
            if entry.relay.closed() {
                relays.swap_remove(r_idx);
            } else {
                r_idx += 1;
            }
        }

        let active_connections = relays.len();
        if active_connections != reported_active || total_connections != reported_total {
            reported_active = active_connections;
            reported_total = total_connections;
            on_event(TunnelEvent::Stats {
                active_connections,
                total_connections,
            });
        }

        if !progress {
            session.keepalive_send().context("SSH keepalive failed")?;
            std::thread::sleep(Duration::from_millis(
                if relays.is_empty() && pending.is_empty() {
                    18
                } else {
                    4
                },
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_local(
        id: &str,
        listen_port: u16,
        target_host: &str,
        target_port: u16,
    ) -> PortForwardRule {
        PortForwardRule {
            id: id.into(),
            name: String::new(),
            kind: ForwardKind::Local,
            bind_scope: BindScope::Loopback,
            listen_port,
            target_host: target_host.into(),
            target_port,
            auto_start: false,
        }
    }

    #[test]
    fn validates_local_remote_and_dynamic_rules() -> Result<()> {
        let local = sample_local("r1", 15432, "127.0.0.1", 5432);
        let remote = PortForwardRule {
            id: "r2".into(),
            name: "Webhook".into(),
            kind: ForwardKind::Remote,
            bind_scope: BindScope::Loopback,
            listen_port: 15432,
            target_host: "[::1]".into(),
            target_port: 3000,
            auto_start: true,
        };
        let socks = PortForwardRule {
            id: "r3".into(),
            name: "Proxy".into(),
            kind: ForwardKind::Dynamic,
            bind_scope: BindScope::Loopback,
            listen_port: 1080,
            target_host: String::new(),
            target_port: 0,
            auto_start: false,
        };
        // Same listen_port on Local vs Remote is valid because they bind on different hosts.
        validate_rules(&[local.clone(), remote.clone(), socks.clone()])?;

        assert_eq!(remote.normalized_target_host()?, "::1");
        assert_eq!(remote.format_target(), "[::1]:3000");
        assert_eq!(
            socks.copyable_address(None).as_deref(),
            Some("socks5h://127.0.0.1:1080")
        );
        assert_eq!(
            local.route_summary(Some(55000)),
            "127.0.0.1:55000 -> 127.0.0.1:5432"
        );

        // Duplicate local port (between Local and Dynamic) is rejected.
        let conflicting = PortForwardRule {
            id: "r4".into(),
            listen_port: 1080,
            ..local.clone()
        };
        assert!(validate_rules(&[socks.clone(), conflicting]).is_err());

        // Dynamic rule with target host/port is rejected.
        let bad_dynamic = PortForwardRule {
            target_host: "127.0.0.1".into(),
            target_port: 80,
            ..socks
        };
        assert!(bad_dynamic.validate().is_err());

        // Invalid target hosts and zero target ports are rejected.
        for bad_host in ["", "http://example.com", "host:80", ".bad", "bad\nname"] {
            assert!(sample_local("bad", 8080, bad_host, 80).validate().is_err());
        }
        assert!(
            sample_local("bad-port", 8080, "127.0.0.1", 0)
                .validate()
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn json_serialization_stays_compact_and_strict() -> Result<()> {
        let rule = sample_local("db", 5432, "db.internal", 5432);
        let encoded = serde_json::to_string(&rule)?;
        assert!(!encoded.contains("bind_scope"));
        assert!(!encoded.contains("auto_start"));
        let decoded: PortForwardRule = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, rule);
        assert!(serde_json::from_str::<PortForwardRule>(
            r#"{"id":"x","kind":"local","listen_port":80,"target_host":"127.0.0.1","target_port":80,"extra":1}"#
        )
        .is_err());
        Ok(())
    }
}
