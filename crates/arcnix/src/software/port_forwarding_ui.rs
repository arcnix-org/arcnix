//! The Port forwarding server workspace: local (`-L`), remote (`-R`), and SOCKS5 (`-D`) SSH
//! tunnels.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, ensure};
use arcnix_core::connection::browser_proxy::Diagnosis;
use arcnix_core::connection::port_forwarding::{
    BindScope, ForwardKind, MAX_RULES_PER_SERVER, PortForwardRule, TunnelEvent, validate_rules,
};

use crate::*;

struct TunnelGuard {
    stop: Arc<AtomicBool>,
}

impl Drop for TunnelGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TunnelPhase {
    Starting,
    Running {
        bound_port: u16,
        active_connections: usize,
        total_connections: u64,
    },
    Failed(String),
}

#[derive(Clone)]
pub(crate) struct RuntimeTunnel {
    serial: u64,
    pub phase: TunnelPhase,
    pub warning: Option<Diagnosis>,
    guard: Option<Arc<TunnelGuard>>,
}

impl RuntimeTunnel {
    // A cloned UI snapshot can keep the guard alive after explicit cleanup.
    fn stop(&self) {
        if let Some(guard) = &self.guard {
            guard.stop.store(true, Ordering::Release);
        }
    }

    fn is_active(&self) -> bool {
        matches!(
            self.phase,
            TunnelPhase::Starting | TunnelPhase::Running { .. }
        )
    }

    fn bound_port(&self) -> Option<u16> {
        match self.phase {
            TunnelPhase::Running { bound_port, .. } => Some(bound_port),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub(crate) enum TunnelUpdate {
    Event(TunnelEvent),
    Ended(std::result::Result<(), String>),
}

#[derive(Clone)]
struct RuleForm {
    editing_id: Option<String>,
    name: String,
    kind: ForwardKind,
    bind_scope: BindScope,
    listen_port: String,
    target_host: String,
    target_port: String,
    auto_start: bool,
    start_now: bool,
}

impl RuleForm {
    fn new_rule() -> Self {
        Self {
            editing_id: None,
            name: String::new(),
            kind: ForwardKind::Local,
            bind_scope: BindScope::Loopback,
            listen_port: String::new(),
            target_host: "127.0.0.1".into(),
            target_port: String::new(),
            auto_start: false,
            start_now: true,
        }
    }

    fn from_rule(rule: &PortForwardRule, running: bool) -> Self {
        Self {
            editing_id: Some(rule.id.clone()),
            name: rule.name.clone(),
            kind: rule.kind,
            bind_scope: rule.bind_scope,
            listen_port: rule.listen_port.to_string(),
            target_host: if rule.kind == ForwardKind::Dynamic {
                "127.0.0.1".into()
            } else {
                rule.target_host.clone()
            },
            target_port: if rule.target_port == 0 {
                String::new()
            } else {
                rule.target_port.to_string()
            },
            auto_start: rule.auto_start,
            start_now: running,
        }
    }

    fn build(&self) -> Result<PortForwardRule> {
        let listen_port = self
            .listen_port
            .trim()
            .parse::<u16>()
            .map_err(|_| anyhow::anyhow!("Listen port must be between 0 and 65535"))?;
        let (target_host, target_port) = if self.kind == ForwardKind::Dynamic {
            (String::new(), 0)
        } else {
            let host = self.target_host.trim().to_owned();
            ensure!(!host.is_empty(), "Enter a target host");
            let port = self
                .target_port
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|&p| p != 0)
                .ok_or_else(|| anyhow::anyhow!("Target port must be between 1 and 65535"))?;
            (host, port)
        };
        let rule = PortForwardRule {
            id: self
                .editing_id
                .clone()
                .unwrap_or_else(arcnix_core::config::model::new_id),
            name: self.name.trim().to_owned(),
            kind: self.kind,
            bind_scope: self.bind_scope,
            listen_port,
            target_host,
            target_port,
            auto_start: self.auto_start,
        };
        rule.validate()?;
        Ok(rule)
    }
}

#[derive(Clone, Default)]
pub(crate) struct PortForwardState {
    tunnels: BTreeMap<String, RuntimeTunnel>,
    form: Option<RuleForm>,
    deleting: Option<String>,
    pub notice: String,
    pub error: String,
}

impl PortForwardState {
    fn stop(&mut self, id: &str) {
        if let Some(tunnel) = self.tunnels.remove(id) {
            tunnel.stop();
        }
    }

    fn stop_all(&mut self) {
        for tunnel in self.tunnels.values() {
            tunnel.stop();
        }
        self.tunnels.clear();
    }

    pub(crate) fn reset(&mut self) {
        self.stop_all();
        *self = Self::default();
    }
}

pub(crate) fn dismiss(s: &mut State) {
    if s.dialog == Some(Dialog::PortForwardRule) {
        s.port_forwards.form = None;
    }
    if s.dialog == Some(Dialog::PortForwardDelete) {
        s.port_forwards.deleting = None;
    }
}

pub(crate) fn active_count(s: &State) -> usize {
    s.port_forwards
        .tunnels
        .values()
        .filter(|t| t.is_active())
        .count()
}

pub(crate) fn has_active_tunnels(s: &State) -> bool {
    active_count(s) > 0
}

fn rules(s: &State) -> Vec<PortForwardRule> {
    s.config
        .servers
        .iter()
        .find(|p| Some(&p.id) == s.selected.as_ref())
        .map(|p| p.port_forwards.clone())
        .unwrap_or_default()
}

pub(crate) fn event(ui: &Ui, serial: u64, rule_id: String, update: TunnelUpdate) {
    ui.state.revise(|s| {
        let Some(tunnel) = s.port_forwards.tunnels.get_mut(&rule_id) else {
            return;
        };
        if tunnel.serial != serial {
            return;
        }
        match update {
            TunnelUpdate::Event(TunnelEvent::Ready { bound_port }) => {
                tunnel.warning = None;
                tunnel.phase = TunnelPhase::Running {
                    bound_port,
                    active_connections: 0,
                    total_connections: 0,
                };
            }
            TunnelUpdate::Event(TunnelEvent::Stats {
                active_connections,
                total_connections,
            }) => {
                if let TunnelPhase::Running { bound_port, .. } = tunnel.phase {
                    tunnel.phase = TunnelPhase::Running {
                        bound_port,
                        active_connections,
                        total_connections,
                    };
                }
            }
            TunnelUpdate::Event(TunnelEvent::ChannelWarning(diagnosis)) => {
                tunnel.warning = Some(diagnosis);
            }
            TunnelUpdate::Ended(Ok(())) => {
                s.port_forwards.tunnels.remove(&rule_id);
            }
            TunnelUpdate::Ended(Err(error)) => {
                tunnel.guard = None;
                tunnel.phase = TunnelPhase::Failed(error);
            }
        }
    });
}

impl Ui {
    pub(crate) fn auto_start_port_forwards(&self) {
        let auto_ids: Vec<String> = self.state.with(|s| {
            if !s.connected || s.local_desktop.is_some() {
                return Vec::new();
            }
            rules(s)
                .into_iter()
                .filter(|rule| rule.auto_start)
                .map(|rule| rule.id)
                .collect()
        });
        for id in auto_ids {
            self.start_port_forward(&id);
        }
    }

    pub(crate) fn start_port_forward(&self, rule_id: &str) {
        let rule = self.state.with(|s| {
            if !s.connected || s.local_desktop.is_some() {
                return None;
            }
            if s.port_forwards
                .tunnels
                .get(rule_id)
                .is_some_and(RuntimeTunnel::is_active)
            {
                return None;
            }
            rules(s).into_iter().find(|r| r.id == rule_id)
        });
        let Some(rule) = rule else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let guard = Arc::new(TunnelGuard { stop: stop.clone() });
        let serial = self.send(Action::StartPortForward {
            rule: rule.clone(),
            stop,
        });
        self.state.revise(|s| {
            s.port_forwards.error.clear();
            s.port_forwards.tunnels.insert(
                rule.id,
                RuntimeTunnel {
                    serial,
                    phase: TunnelPhase::Starting,
                    warning: None,
                    guard: Some(guard),
                },
            );
        });
    }

    pub(crate) fn stop_port_forward(&self, rule_id: &str) {
        self.state.revise(|s| {
            s.port_forwards.stop(rule_id);
        });
    }

    fn start_all_port_forwards(&self) {
        let ids: Vec<String> = self
            .state
            .with(|s| rules(s).into_iter().map(|r| r.id).collect());
        for id in ids {
            self.start_port_forward(&id);
        }
    }

    fn stop_all_port_forwards(&self) {
        self.state.revise(|s| {
            s.port_forwards.stop_all();
        });
    }

    fn open_new_port_forward(&self) {
        let allowed = self.state.revise(|s| {
            if rules(s).len() >= MAX_RULES_PER_SERVER {
                s.port_forwards.error =
                    "At most 64 port forwarding rules are supported per server".into();
                return false;
            }
            s.port_forwards.error.clear();
            s.port_forwards.notice.clear();
            s.port_forwards.form = Some(RuleForm::new_rule());
            true
        });
        if allowed {
            self.open_dialog(Dialog::PortForwardRule);
        }
    }

    fn open_edit_port_forward(&self, rule_id: &str) {
        let opened = self.state.revise(|s| {
            let Some(rule) = rules(s).into_iter().find(|r| r.id == rule_id) else {
                return false;
            };
            let running = s
                .port_forwards
                .tunnels
                .get(rule_id)
                .is_some_and(RuntimeTunnel::is_active);
            s.port_forwards.error.clear();
            s.port_forwards.notice.clear();
            s.port_forwards.form = Some(RuleForm::from_rule(&rule, running));
            true
        });
        if opened {
            self.open_dialog(Dialog::PortForwardRule);
        }
    }

    fn save_port_forward_form(&self) {
        if !self.writable.get() {
            self.state.revise(|s| {
                s.dialog_error =
                    "Configuration could not be read earlier; saving is disabled.".into();
            });
            return;
        }
        let outcome = self
            .state
            .with(|s| -> Result<(AppConfig, PortForwardRule, bool)> {
                let form = s
                    .port_forwards
                    .form
                    .as_ref()
                    .context("No port forwarding rule is open")?;
                let rule = form.build()?;
                let mut config = s.config.clone();
                let server = config
                    .servers
                    .iter_mut()
                    .find(|p| Some(&p.id) == s.selected.as_ref())
                    .context("Select a server first")?;
                if let Some(existing) = server.port_forwards.iter_mut().find(|r| r.id == rule.id) {
                    *existing = rule.clone();
                } else {
                    server.port_forwards.push(rule.clone());
                }
                validate_rules(&server.port_forwards)?;
                config.validate()?;
                self.persist_config(&config)?;
                Ok((config, rule, form.start_now && s.connected))
            });
        match outcome {
            Ok((config, rule, start_now)) => {
                self.stop_port_forward(&rule.id);
                self.state.revise(|s| {
                    s.config = config;
                    s.port_forwards.form = None;
                    s.dialog = None;
                    s.dialog_error.clear();
                    s.port_forwards.error.clear();
                });
                if start_now {
                    self.start_port_forward(&rule.id);
                }
            }
            Err(error) => {
                self.state.revise(|s| s.dialog_error = format!("{error:#}"));
            }
        }
    }

    fn open_delete_port_forward(&self, rule_id: &str) {
        let opened = self.state.revise(|s| {
            if !rules(s).iter().any(|r| r.id == rule_id) {
                return false;
            }
            s.port_forwards.deleting = Some(rule_id.to_owned());
            true
        });
        if opened {
            self.open_dialog(Dialog::PortForwardDelete);
        }
    }

    fn confirm_delete_port_forward(&self) {
        if !self.writable.get() {
            self.state.revise(|s| {
                s.dialog_error =
                    "Configuration could not be read earlier; saving is disabled.".into();
            });
            return;
        }
        let outcome = self.state.with(|s| -> Result<(AppConfig, String)> {
            let id = s
                .port_forwards
                .deleting
                .clone()
                .context("No port forwarding rule selected")?;
            let mut config = s.config.clone();
            let server = config
                .servers
                .iter_mut()
                .find(|p| Some(&p.id) == s.selected.as_ref())
                .context("Select a server first")?;
            server.port_forwards.retain(|r| r.id != id);
            config.validate()?;
            self.persist_config(&config)?;
            Ok((config, id))
        });
        match outcome {
            Ok((config, id)) => {
                self.stop_port_forward(&id);
                self.state.revise(|s| {
                    s.config = config;
                    s.port_forwards.deleting = None;
                    s.dialog = None;
                    s.dialog_error.clear();
                });
            }
            Err(error) => {
                self.state.revise(|s| s.dialog_error = format!("{error:#}"));
            }
        }
    }
}

fn kind_badge(kind: ForwardKind) -> (&'static str, &'static str) {
    match kind {
        ForwardKind::Local => ("Local (-L)", "port-forward-badge kind-local"),
        ForwardKind::Remote => ("Remote (-R)", "port-forward-badge kind-remote"),
        ForwardKind::Dynamic => ("SOCKS5 (-D)", "port-forward-badge kind-dynamic"),
    }
}

fn header_status(s: &State) -> (String, &'static str) {
    let active = active_count(s);
    if active > 0 {
        (format!("{active} active"), "nginx-status running")
    } else if rules(s).is_empty() {
        (i18n::translate("No rules"), "nginx-status")
    } else {
        (i18n::translate("Stopped"), "nginx-status stopped")
    }
}

fn warning_message(diagnosis: Diagnosis) -> &'static str {
    match diagnosis {
        Diagnosis::ForwardingDenied => {
            "SSH denied TCP forwarding. Check AllowTcpForwarding and PermitOpen on the server."
        }
        Diagnosis::DestinationUnreachable => "Target host or port could not be reached.",
        Diagnosis::TimedOut => "Forwarding attempt timed out.",
        Diagnosis::TunnelUnavailable => "SSH tunnel disconnected.",
        Diagnosis::ForwardingFailed | Diagnosis::Reachable => {
            "A forwarded connection was rejected."
        }
    }
}

fn tunnel_status_line(rule: &PortForwardRule, tunnel: Option<&RuntimeTunnel>) -> String {
    let Some(tunnel) = tunnel else {
        return if rule.auto_start {
            i18n::translate("Stopped · Auto-start")
        } else {
            i18n::translate("Stopped")
        };
    };
    match &tunnel.phase {
        TunnelPhase::Starting => i18n::translate("Starting…"),
        TunnelPhase::Running {
            bound_port,
            active_connections,
            total_connections,
        } => {
            let endpoint = match rule.kind {
                ForwardKind::Dynamic => {
                    format!("socks5h://{}:{}", rule.bind_scope.address(), bound_port)
                }
                ForwardKind::Local | ForwardKind::Remote => {
                    format!("{}:{}", rule.bind_scope.address(), bound_port)
                }
            };
            match (rule.kind, *total_connections == 0) {
                (ForwardKind::Remote, true) => {
                    i18n::translate(&format!("Listening on SSH server at {endpoint}"))
                }
                (ForwardKind::Remote, false) => i18n::translate(&format!(
                    "Listening on SSH server at {endpoint} · {active_connections} active ({total_connections} total)"
                )),
                (_, true) => i18n::translate(&format!("Listening on this computer at {endpoint}")),
                (_, false) => i18n::translate(&format!(
                    "Listening on this computer at {endpoint} · {active_connections} active ({total_connections} total)"
                )),
            }
        }
        TunnelPhase::Failed(_) => i18n::translate("Failed"),
    }
}

fn tunnel_error_line(tunnel: Option<&RuntimeTunnel>) -> String {
    let Some(tunnel) = tunnel else {
        return String::new();
    };
    match &tunnel.phase {
        TunnelPhase::Failed(error) => error.clone(),
        _ => tunnel
            .warning
            .map(warning_message)
            .map(i18n::translate)
            .unwrap_or_default(),
    }
}

fn route_line(rule: &PortForwardRule, bound_port: Option<u16>) -> String {
    let listen = rule.listen_endpoint(bound_port);
    match rule.kind {
        ForwardKind::Local => i18n::translate(&format!(
            "This computer {listen} -> Server {}",
            rule.format_target()
        )),
        ForwardKind::Remote => i18n::translate(&format!(
            "Server {listen} -> This computer {}",
            rule.format_target()
        )),
        ForwardKind::Dynamic => {
            i18n::translate(&format!("This computer socks5h://{listen} -> Server"))
        }
    }
}

fn rule_row(ui: Ui, item: Cage<PortForwardRule>) -> impl Widget {
    let state = ui.state;
    let id = item.get().id;
    let start_ui = ui.clone();
    let stop_ui = ui.clone();
    let copy_ui = ui.clone();
    let edit_ui = ui.clone();
    let delete_ui = ui.clone();
    let toggle_id = id.clone();
    let stop_id = id.clone();
    let copy_id = id.clone();
    let edit_id = id.clone();
    let delete_id = id.clone();
    let status_id = id.clone();
    let error_id = id.clone();
    let route_id = id.clone();
    let active_id = id.clone();

    row().class("port-forward-row").fill((
        col().class("port-forward-main").fill((
            row().class("port-forward-heading").fill((
                text()
                    .class(item.map(|r| kind_badge(r.kind).1.to_owned()))
                    .content(i18n::bind(item.map(|r| kind_badge(r.kind).0.to_owned()))),
                when(item.map(|r| !r.name.trim().is_empty()), move || {
                    text()
                        .class("port-forward-name")
                        .content(item.map(|r| r.name.clone()))
                }),
                text()
                    .class("port-forward-route")
                    .content(state.map(move |s| {
                        let bound = s
                            .port_forwards
                            .tunnels
                            .get(&route_id)
                            .and_then(RuntimeTunnel::bound_port);
                        route_line(&item.get(), bound)
                    })),
            )),
            text()
                .class("port-forward-status subtle")
                .content(state.map(move |s| {
                    let rule = rules(s).into_iter().find(|r| r.id == status_id);
                    match rule {
                        Some(rule) => {
                            tunnel_status_line(&rule, s.port_forwards.tunnels.get(&status_id))
                        }
                        None => String::new(),
                    }
                })),
            text()
                .class("port-forward-error form-error")
                .content(i18n::bind(state.map(move |s| {
                    tunnel_error_line(s.port_forwards.tunnels.get(&error_id))
                }))),
        )),
        row().class("port-forward-actions").fill((
            when(
                state.map(move |s| {
                    s.port_forwards
                        .tunnels
                        .get(&active_id)
                        .is_some_and(RuntimeTunnel::is_active)
                }),
                move || {
                    let stop_ui = stop_ui.clone();
                    let stop_id = stop_id.clone();
                    text_action("Stop", Icon::Stop)
                        .class("button with-icon")
                        .on_press(move || stop_ui.stop_port_forward(&stop_id))
                },
            )
            .otherwise(move || {
                let start_ui = start_ui.clone();
                let toggle_id = toggle_id.clone();
                text_action("Start", Icon::Play)
                    .class("button with-icon primary")
                    .enabled(state.map(|s| s.connected && s.local_desktop.is_none()))
                    .on_press(move || start_ui.start_port_forward(&toggle_id))
            }),
            when(cfg!(windows), move || {
                let copy_ui = copy_ui.clone();
                let copy_id = copy_id.clone();
                let enabled_id = copy_id.clone();
                icon_action("Copy address", Icon::Copy)
                    .class("icon-button")
                    .enabled(state.map(move |s| {
                        let bound = s
                            .port_forwards
                            .tunnels
                            .get(&enabled_id)
                            .and_then(RuntimeTunnel::bound_port);
                        rules(s)
                            .into_iter()
                            .find(|r| r.id == enabled_id)
                            .and_then(|r| r.copyable_address(bound))
                            .is_some()
                    }))
                    .on_press(move || {
                        let address = copy_ui.state.with(|s| {
                            let bound = s
                                .port_forwards
                                .tunnels
                                .get(&copy_id)
                                .and_then(RuntimeTunnel::bound_port);
                            rules(s)
                                .into_iter()
                                .find(|r| r.id == copy_id)
                                .and_then(|r| r.copyable_address(bound))
                        });
                        if let Some(address) = address {
                            match crate::clipboard::copy(&address) {
                                Ok(()) => copy_ui.state.revise(|s| {
                                    s.port_forwards.notice = format!("Copied {address}");
                                    s.port_forwards.error.clear();
                                }),
                                Err(err) => copy_ui.state.revise(|s| {
                                    s.port_forwards.error = format!("{err:#}");
                                }),
                            }
                        }
                    })
            }),
            icon_action("Edit rule", Icon::Edit)
                .class("icon-button")
                .on_press(move || edit_ui.open_edit_port_forward(&edit_id)),
            icon_action("Delete rule", Icon::Clear)
                .class("icon-button")
                .on_press(move || delete_ui.open_delete_port_forward(&delete_id)),
        )),
    ))
}

pub(crate) fn page(ui: Ui) -> impl Widget {
    let state = ui.state;
    let create = ui.clone();
    let create_empty = ui.clone();
    let start_all = ui.clone();
    let stop_all = ui.clone();
    col().class("port-forwarding-page page-scroll").fill((
        col().class("port-forward-header").fill((
            row().class("nginx-title-row").fill((
                text()
                    .class("nginx-title")
                    .content(i18n::bind("Port forwarding")),
                text()
                    .class(state.map(|s| header_status(s).1.to_owned()))
                    .content(i18n::bind(state.map(|s| header_status(s).0))),
                row().class("port-forward-header-actions").fill((
                    when(state.map(|s| !rules(s).is_empty()), move || {
                        let start_all = start_all.clone();
                        let stop_all = stop_all.clone();
                        fragment((
                            btn("Start all", move || start_all.start_all_port_forwards()).enabled(
                                state.map(|s| {
                                    s.connected
                                        && s.local_desktop.is_none()
                                        && active_count(s) < rules(s).len()
                                }),
                            ),
                            btn("Stop all", move || stop_all.stop_all_port_forwards())
                                .enabled(state.map(has_active_tunnels)),
                        ))
                    }),
                    text_action("New rule…", Icon::Plus)
                        .class("button with-icon primary")
                        .on_press(move || create.open_new_port_forward()),
                )),
            )),
            text().class("nginx-details subtle").content(i18n::bind(
                "Forward ports between this computer and the SSH server, or run a SOCKS5 proxy through the server.",
            )),
        )),
        when(
            state.map(|s| !s.port_forwards.error.is_empty()),
            move || {
                text()
                    .class("nginx-error")
                    .content(i18n::bind(state.map(|s| s.port_forwards.error.clone())))
            },
        ),
        when(
            state.map(|s| !s.port_forwards.notice.is_empty()),
            move || {
                text()
                    .class("nginx-info")
                    .content(i18n::bind(state.map(|s| s.port_forwards.notice.clone())))
            },
        ),
        when(state.map(|s| rules(s).is_empty()), move || {
            let create_empty = create_empty.clone();
            col().class("port-forward-empty").fill((
                text()
                    .class("section-title")
                    .content(i18n::bind("No port forwarding rules yet")),
                text().class("subtle").content(i18n::bind(
                    "Map a server-side service to this computer (-L), expose a port on this computer to the server (-R), or open a SOCKS5 proxy (-D).",
                )),
                text_action("New rule…", Icon::Plus)
                    .class("button with-icon primary")
                    .on_press(move || create_empty.open_new_port_forward()),
            ))
        })
        .otherwise(move || {
            let row_ui = ui.clone();
            col().class("port-forward-list").fill(
                each(state.map(rules))
                    .key(|rule| rule.id.clone())
                    .children(move |entry| rule_row(row_ui.clone(), entry.value)),
            )
        }),
    ))
}

fn kind_segment(state: Cage<State>, label: &'static str, kind: ForwardKind) -> impl Widget {
    sapid::button()
        .class("nginx-segment")
        .label(i18n::bind(label))
        .pressed(state.map(move |s| {
            s.port_forwards
                .form
                .as_ref()
                .is_some_and(|form| form.kind == kind)
        }))
        .on_press(move || {
            state.revise(|s| {
                if let Some(form) = s.port_forwards.form.as_mut() {
                    form.kind = kind;
                }
                s.dialog_error.clear();
            })
        })
}

fn scope_segment(state: Cage<State>, label: &'static str, scope: BindScope) -> impl Widget {
    sapid::button()
        .class("nginx-segment")
        .label(i18n::bind(label))
        .pressed(state.map(move |s| {
            s.port_forwards
                .form
                .as_ref()
                .is_some_and(|form| form.bind_scope == scope)
        }))
        .on_press(move || {
            state.revise(|s| {
                if let Some(form) = s.port_forwards.form.as_mut() {
                    form.bind_scope = scope;
                }
                s.dialog_error.clear();
            })
        })
}

fn form_input(
    state: Cage<State>,
    label: fn(&State) -> &'static str,
    read: fn(&RuleForm) -> String,
    write: fn(&mut RuleForm, String),
) -> impl Widget {
    col().class("field").fill((
        text()
            .class("field-label")
            .content(i18n::bind(state.map(move |s| label(s).to_owned()))),
        input()
            .name(i18n::bind(state.map(move |s| label(s).to_owned())))
            .value(state.map(move |s| s.port_forwards.form.as_ref().map(read).unwrap_or_default()))
            .on(value_changed, move |event| {
                if let Event::ValueChanged { value, .. } = event {
                    state.revise(|s| {
                        if let Some(form) = s.port_forwards.form.as_mut() {
                            write(form, value);
                        }
                        s.dialog_error.clear();
                    });
                }
            }),
    ))
}

fn form_kind(s: &State) -> ForwardKind {
    s.port_forwards
        .form
        .as_ref()
        .map_or(ForwardKind::Local, |f| f.kind)
}

fn scope_label(s: &State) -> &'static str {
    match form_kind(s) {
        ForwardKind::Remote => "Listen address on SSH server",
        ForwardKind::Local | ForwardKind::Dynamic => "Listen address on this computer",
    }
}

fn scope_warning(s: &State) -> &'static str {
    match form_kind(s) {
        ForwardKind::Remote => {
            "Binding 0.0.0.0 on the SSH server requires GatewayPorts enabled in sshd_config."
        }
        ForwardKind::Local | ForwardKind::Dynamic => {
            "0.0.0.0 exposes this tunnel to other devices on your local network."
        }
    }
}

fn listen_port_label(s: &State) -> &'static str {
    match form_kind(s) {
        ForwardKind::Remote => "Listen port on SSH server (0 for automatic)",
        ForwardKind::Local | ForwardKind::Dynamic => {
            "Listen port on this computer (0 for automatic)"
        }
    }
}

fn target_host_label(s: &State) -> &'static str {
    match form_kind(s) {
        ForwardKind::Remote => "Target host (on this computer)",
        ForwardKind::Local | ForwardKind::Dynamic => "Target host (from SSH server)",
    }
}

fn mode_description(s: &State) -> &'static str {
    match form_kind(s) {
        ForwardKind::Local => {
            "Listen on this computer and forward connections through SSH to a host reachable from the server."
        }
        ForwardKind::Remote => {
            "Listen on the SSH server and forward incoming connections back to a target on this computer."
        }
        ForwardKind::Dynamic => {
            "Run a local SOCKS5 proxy on this computer that routes traffic and DNS through the SSH server."
        }
    }
}

pub(crate) fn dialogs(ui: Ui) -> impl Widget {
    let state = ui.state;
    let delete_ui = ui.clone();
    fragment((
        when(
            state.map(|s| s.dialog == Some(Dialog::PortForwardRule)),
            move || {
                let cancel = ui.clone();
                let save = ui.clone();
                let title = if state.with(|s| {
                    s.port_forwards
                        .form
                        .as_ref()
                        .is_some_and(|f| f.editing_id.is_some())
                }) {
                    "Edit port forwarding rule"
                } else {
                    "New port forwarding rule"
                };
                modal(
                    ui.clone(),
                    title,
                    col().class("dialog-stack firewall-form").fill((
                        row().class("nginx-segments").fill((
                            kind_segment(state, "Local (-L)", ForwardKind::Local),
                            kind_segment(state, "Remote (-R)", ForwardKind::Remote),
                            kind_segment(state, "SOCKS5 (-D)", ForwardKind::Dynamic),
                        )),
                        text()
                            .class("subtle")
                            .content(i18n::bind(state.map(|s| mode_description(s).to_owned()))),
                        form_input(
                            state,
                            |_| "Rule name (optional)",
                            |f| f.name.clone(),
                            |f, v| f.name = v,
                        ),
                        col().class("field").fill((
                            text()
                                .class("field-label")
                                .content(i18n::bind(state.map(|s| scope_label(s).to_owned()))),
                            row().class("nginx-segments").fill((
                                scope_segment(state, "Loopback (127.0.0.1)", BindScope::Loopback),
                                scope_segment(
                                    state,
                                    "All interfaces (0.0.0.0)",
                                    BindScope::AllInterfaces,
                                ),
                            )),
                            when(
                                state.map(|s| {
                                    s.port_forwards
                                        .form
                                        .as_ref()
                                        .is_some_and(|f| f.bind_scope == BindScope::AllInterfaces)
                                }),
                                move || {
                                    text().class("port-forward-scope-hint").content(i18n::bind(
                                        state.map(|s| scope_warning(s).to_owned()),
                                    ))
                                },
                            ),
                        )),
                        form_input(
                            state,
                            listen_port_label,
                            |f| f.listen_port.clone(),
                            |f, v| f.listen_port = v,
                        ),
                        when(
                            state.map(|s| {
                                s.port_forwards
                                    .form
                                    .as_ref()
                                    .is_some_and(|f| f.kind != ForwardKind::Dynamic)
                            }),
                            move || {
                                row().class("port-forward-target-fields").fill((
                                    form_input(
                                        state,
                                        target_host_label,
                                        |f| f.target_host.clone(),
                                        |f, v| f.target_host = v,
                                    ),
                                    form_input(
                                        state,
                                        |_| "Target port",
                                        |f| f.target_port.clone(),
                                        |f, v| f.target_port = v,
                                    ),
                                ))
                            },
                        ),
                        col().class("port-forward-checks").fill((
                            sapid::checkbox()
                                .class("preference-check port-forward-check")
                                .label(i18n::bind("Start automatically when connected"))
                                .checked(state.map(|s| {
                                    s.port_forwards.form.as_ref().is_some_and(|f| f.auto_start)
                                }))
                                .on_checked_change(move |checked| {
                                    state.revise(|s| {
                                        if let Some(form) = s.port_forwards.form.as_mut() {
                                            form.auto_start = checked;
                                        }
                                    })
                                }),
                            when(
                                state.map(|s| s.connected && s.local_desktop.is_none()),
                                move || {
                                    sapid::checkbox()
                                        .class("preference-check port-forward-check")
                                        .label(i18n::bind("Start rule after saving"))
                                        .checked(state.map(|s| {
                                            s.port_forwards
                                                .form
                                                .as_ref()
                                                .is_some_and(|f| f.start_now)
                                        }))
                                        .on_checked_change(move |checked| {
                                            state.revise(|s| {
                                                if let Some(form) = s.port_forwards.form.as_mut() {
                                                    form.start_now = checked;
                                                }
                                            })
                                        })
                                },
                            ),
                        )),
                    )),
                    (
                        btn("Cancel", move || cancel.close_dialog()),
                        btn("Save rule", move || save.save_port_forward_form())
                            .class("button primary"),
                    ),
                )
            },
        ),
        when(
            state.map(|s| s.dialog == Some(Dialog::PortForwardDelete)),
            move || {
                let cancel = delete_ui.clone();
                let confirm = delete_ui.clone();
                modal(
                    delete_ui.clone(),
                    "Delete port forwarding rule",
                    col().class("dialog-stack").fill(text().content(i18n::bind(state.map(|s| {
                        let label = s
                            .port_forwards
                            .deleting
                            .as_deref()
                            .and_then(|id| rules(s).into_iter().find(|r| r.id == id))
                            .map(|r| r.display_title())
                            .unwrap_or_default();
                        format!("Delete port forwarding rule “{label}”? Any active tunnel for this rule will stop immediately.")
                    })))),
                    (
                        btn("Cancel", move || cancel.close_dialog()),
                        btn("Delete rule", move || confirm.confirm_delete_port_forward())
                            .class("button danger"),
                    ),
                )
            },
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_reset_stops_tunnels_even_while_a_snapshot_keeps_the_guard_alive() {
        let stop = Arc::new(AtomicBool::new(false));
        let guard = Arc::new(TunnelGuard { stop: stop.clone() });
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        state.port_forwards.tunnels.insert(
            "r1".into(),
            RuntimeTunnel {
                serial: 5,
                phase: TunnelPhase::Starting,
                warning: None,
                guard: Some(guard),
            },
        );
        assert!(has_active_tunnels(&state));
        assert!(!stop.load(Ordering::Acquire));
        let snapshot = state.port_forwards.clone();
        state.dialog = Some(Dialog::TextEditor);
        state.reset_connection_apps();
        assert!(stop.load(Ordering::Acquire));
        assert!(!has_active_tunnels(&state));
        assert!(matches!(state.dialog, Some(Dialog::TextEditor)));
        assert!(snapshot.tunnels.contains_key("r1"));
    }
}
