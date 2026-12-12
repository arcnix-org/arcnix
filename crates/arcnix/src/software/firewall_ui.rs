//! The Firewall app for UFW: status, default policies and rules.
//!
//! Every change goes through `firewall::change`, which starts a restore timer
//! on the server before applying anything and stops it only through a new
//! SSH connection, so a rule that blocks SSH undoes itself. The
//! administrator password, when sudo wants one, is typed for each request and
//! cleared as soon as it is sent.
use std::rc::Rc;

use arcnix_core::automation::administrator::{self, Access};
use arcnix_core::software::firewall::{
    self, Change, Direction, NewRule, Outcome, Policy, Protocol, Reading, Rule, Verdict,
};
use zeroize::Zeroizing;

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::icon_action;
use crate::server_apps_worker::{Action as AppAction, Reply};
use crate::*;

#[derive(Clone, PartialEq, Eq)]
enum Pending {
    Read,
    Change,
}

#[derive(Clone, PartialEq, Eq)]
struct Form {
    verdict: Verdict,
    protocol: Protocol,
    port: String,
    source: String,
    comment: String,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            verdict: Verdict::Allow,
            protocol: Protocol::Tcp,
            port: String::new(),
            source: String::new(),
            comment: String::new(),
        }
    }
}

impl Form {
    fn rule(&self) -> NewRule {
        NewRule {
            verdict: self.verdict,
            protocol: self.protocol,
            port: self.port.trim().to_owned(),
            source: self.source.trim().to_owned(),
            comment: self.comment.trim().to_owned(),
        }
    }
}

#[derive(Clone, Default)]
struct Confirmation {
    /// A change chosen on the page; None while the rule form is open.
    change: Option<Change>,
    form: Form,
    password: Zeroizing<String>,
}

#[derive(Clone, Default)]
pub(crate) struct FirewallState {
    reading: Option<Rc<Reading>>,
    pending: Option<(u64, Pending)>,
    cancel: Arc<AtomicBool>,
    /// sudo asked for a password at least once this session.
    needs_password: bool,
    password: Zeroizing<String>,
    error: String,
    info: String,
    confirmation: Option<Confirmation>,
}

impl FirewallState {
    pub(crate) fn reset(&mut self) {
        self.cancel.store(true, Ordering::Release);
        *self = Self::default();
    }
}

pub(crate) fn reset(s: &mut State) {
    s.firewall.reset();
    if s.dialog == Some(Dialog::FirewallChange) {
        s.dialog = None;
        s.dialog_error.clear();
    }
}

pub(crate) fn dismiss(s: &mut State) {
    if s.dialog == Some(Dialog::FirewallChange) {
        s.firewall.confirmation = None;
    }
}

fn ready(s: &State) -> bool {
    s.connected && s.server_apps.applications.ufw && s.firewall.pending.is_none()
}

fn current(s: &State) -> Option<&firewall::Firewall> {
    s.firewall.reading.as_ref()?.firewall.as_ref()
}

/// Changes need a reading, systemd for the restore timer, and no other
/// change waiting.
fn changeable(s: &State) -> bool {
    ready(s)
        && s.firewall.reading.as_ref().is_some_and(|r| r.systemd)
        && current(s).is_some_and(|f| !f.waiting)
}

fn status(s: &State) -> (&'static str, &'static str) {
    let Some(reading) = &s.firewall.reading else {
        return ("Checking…", "nginx-status");
    };
    match &reading.firewall {
        Some(f) if f.active => ("Active", "nginx-status running"),
        Some(f) if !f.problem.is_empty() => ("Not answering", "nginx-status failed"),
        Some(_) => ("Inactive", "nginx-status stopped"),
        None if !reading.installed && reading.access == Access::Granted => {
            ("Not installed", "nginx-status stopped")
        }
        None => ("Locked", "nginx-status"),
    }
}

fn details(s: &State) -> String {
    let Some(f) = current(s) else {
        return String::new();
    };
    let mut parts = vec![if f.version.is_empty() {
        "UFW".to_owned()
    } else {
        format!("UFW {}", f.version)
    }];
    parts.push(i18n::translate(if f.ipv6 { "IPv6 on" } else { "IPv6 off" }));
    if !f.logging.is_empty() {
        parts.push(i18n::translate(&format!("logging {}", f.logging)));
    }
    parts.push(i18n::translate(&format!("{} rules", f.rules.len())));
    parts.join(" · ")
}

fn connection(s: &State) -> String {
    s.firewall
        .reading
        .as_ref()
        .and_then(|r| r.endpoint)
        .map(|e| {
            i18n::translate(&format!(
                "This connection comes from {} to SSH port {}.",
                e.client, e.port
            ))
        })
        .unwrap_or_default()
}

/// "5 min" or "3 h", for the rollback notice.
fn elapsed(seconds: u64) -> String {
    if seconds < 3600 {
        format!("{} min", (seconds / 60).max(1))
    } else {
        format!("{} h", seconds / 3600)
    }
}

fn policy_name(policy: Option<Policy>) -> String {
    i18n::translate(match policy {
        Some(Policy::Allow) => "allow",
        Some(Policy::Deny) => "deny",
        Some(Policy::Reject) => "reject",
        None => "unknown",
    })
}

/// A rule end as `ufw status` shows it: address, then port and protocol or
/// the application profile; "Anywhere" for everything.
fn place(address: &str, port: &str, protocol: &str, app: &str, v6: bool) -> String {
    let mut parts = Vec::new();
    if !matches!(address, "0.0.0.0/0" | "::/0" | "any") {
        parts.push(address.to_owned());
    }
    if !app.is_empty() {
        parts.push(app.to_owned());
    } else if port != "any" {
        parts.push(if protocol == "any" {
            port.to_owned()
        } else {
            format!("{port}/{protocol}")
        });
    }
    let mut text = if parts.is_empty() {
        i18n::translate("Anywhere")
    } else {
        parts.join(" ")
    };
    if v6 {
        text.push_str(" (v6)");
    }
    text
}

fn rule_action(rule: &Rule) -> String {
    let verdict = rule.verdict.map_or("?", Verdict::word).to_uppercase();
    let way = if rule.route {
        "FWD"
    } else if rule.direction == "out" {
        "OUT"
    } else {
        "IN"
    };
    let mut text = format!("{verdict} {way}");
    if !rule.interface.is_empty() {
        text.push_str(&format!(" on {}", rule.interface));
    }
    if !rule.log.is_empty() {
        text.push_str(&format!(" ({})", rule.log));
    }
    text
}

/// The rule in one line, for the list and the deletion question.
fn describe(rule: &Rule) -> String {
    if !rule.parsed {
        return rule.tuple.clone();
    }
    let to = place(
        &rule.to,
        &rule.to_port,
        &rule.protocol,
        &rule.to_app,
        rule.v6,
    );
    let from = place(
        &rule.from,
        &rule.from_port,
        &rule.protocol,
        &rule.from_app,
        rule.v6,
    );
    let mut text = format!("{to}  {}  {from}", rule_action(rule));
    if !rule.comment.is_empty() {
        text.push_str(&format!("  # {}", rule.comment));
    }
    text
}

/// What the confirmation dialog asks.
fn question(change: Option<&Change>, form: &Form) -> String {
    match change {
        // The page only adds rules through the form.
        None | Some(Change::Add(_)) => {
            let rule = form.rule();
            let port = if rule.port.is_empty() {
                i18n::translate("all ports")
            } else if rule.protocol == Protocol::Any {
                rule.port.clone()
            } else {
                format!("{}/{}", rule.port, rule.protocol.word())
            };
            let source = if rule.source.is_empty() {
                i18n::translate("anywhere")
            } else {
                rule.source.clone()
            };
            i18n::translate(&format!(
                "Add a rule: {} incoming {port} from {source}.",
                i18n::translate(rule.verdict.word())
            ))
        }
        Some(Change::Enable) => i18n::translate(
            "Turn on UFW? Incoming connections not allowed by a rule will be refused.",
        ),
        Some(Change::Disable) => {
            i18n::translate("Turn off UFW? The server will stop filtering connections.")
        }
        Some(Change::Policy { direction, policy }) => i18n::translate(&format!(
            "Set the default {} policy to {}?",
            i18n::translate(direction.word()),
            i18n::translate(policy.word())
        )),
        Some(Change::Delete { number, .. }) => i18n::translate(&format!("Delete rule {number}?")),
    }
}

fn title(change: Option<&Change>) -> &'static str {
    match change {
        None | Some(Change::Add(_)) => "Add rule",
        Some(Change::Enable) => "Turn on UFW",
        Some(Change::Disable) => "Turn off UFW",
        Some(Change::Policy { .. }) => "Default policy",
        Some(Change::Delete { .. }) => "Delete rule",
    }
}

impl Ui {
    pub(crate) fn firewall_enter(&self) {
        if self.state.with(|s| {
            navigation::workspace_visible(s)
                && s.workspace_page == WorkspacePage::Firewall
                && s.firewall.reading.is_none()
                && s.firewall.error.is_empty()
                && ready(s)
        }) {
            self.firewall_refresh();
        }
    }

    fn firewall_refresh(&self) {
        let sudo = self.state.revise(|s| {
            if !ready(s) {
                return None;
            }
            let password = std::mem::take(&mut s.firewall.password);
            if !administrator::password_valid(&password) {
                s.firewall.error = i18n::translate("Invalid administrator password");
                return None;
            }
            Some(password)
        });
        if let Some(sudo) = sudo {
            self.firewall_send(None, sudo);
        }
    }

    fn firewall_send(&self, change: Option<Change>, sudo: Zeroizing<String>) {
        let cancel = self.state.revise(|s| {
            s.firewall.cancel.store(true, Ordering::Release);
            s.firewall.cancel = Arc::new(AtomicBool::new(false));
            s.firewall.error.clear();
            s.firewall.info.clear();
            s.firewall.cancel.clone()
        });
        let pending = if change.is_some() {
            Pending::Change
        } else {
            Pending::Read
        };
        let serial = self.send(Action::ServerApps(AppAction::Firewall {
            change,
            sudo,
            cancel,
        }));
        self.state
            .revise(|s| s.firewall.pending = Some((serial, pending)));
    }

    /// Opens the confirmation for `change`, or the rule form for None.
    fn firewall_open(&self, change: Option<Change>) {
        let opened = self.state.revise(|s| {
            if !changeable(s) || s.dialog.is_some() {
                return false;
            }
            s.firewall.confirmation = Some(Confirmation {
                change,
                ..Default::default()
            });
            s.dialog_error.clear();
            true
        });
        if opened {
            self.open_dialog(Dialog::FirewallChange);
        }
    }

    fn firewall_confirm(&self) {
        let request = self.state.revise(|s| {
            if !changeable(s) {
                return None;
            }
            let confirmation = s.firewall.confirmation.as_ref()?;
            let change = confirmation
                .change
                .clone()
                .unwrap_or_else(|| Change::Add(confirmation.form.rule()));
            if let Err(error) = change.validate() {
                s.dialog_error = i18n::translate(&format!("{error:#}"));
                return None;
            }
            let reading = s.firewall.reading.as_ref()?;
            if let Err(error) = firewall::check_lockout(
                &change,
                reading.firewall.as_ref()?,
                reading.endpoint.as_ref(),
            ) {
                s.dialog_error = i18n::translate(&format!("{error:#}"));
                return None;
            }
            if !administrator::password_valid(&confirmation.password) {
                s.dialog_error = i18n::translate("Invalid administrator password");
                return None;
            }
            let password = s
                .firewall
                .confirmation
                .take()
                .map(|c| c.password)
                .unwrap_or_default();
            Some((change, password))
        });
        if let Some((change, password)) = request {
            self.close_dialog();
            self.firewall_send(Some(change), password);
        }
    }
}

pub(crate) fn event(
    ui: &Ui,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> Option<std::result::Result<Reply, String>> {
    let pending = ui.state.with(|s| {
        s.firewall
            .pending
            .as_ref()
            .filter(|(pending, _)| *pending == serial)
            .map(|(_, kind)| kind.clone())
    });
    let Some(pending) = pending else {
        return Some(result);
    };
    ui.state.revise(|s| {
        s.firewall.pending = None;
        match result {
            Ok(Reply::Firewall(mut reading)) => {
                let refused = match &reading.access {
                    Access::Granted => None,
                    Access::PasswordRequired { error } => {
                        s.firewall.needs_password = true;
                        Some(if error.is_empty() {
                            "Enter the administrator password to continue.".to_owned()
                        } else {
                            error.clone()
                        })
                    }
                    Access::Unavailable(message) => Some(message.clone()),
                };
                let previous = s.firewall.reading.as_ref().and_then(|r| r.firewall.clone());
                match (&pending, refused) {
                    (Pending::Change, Some(message)) => {
                        // Keep the rules on screen; the change didn't run.
                        if previous.is_some() {
                            reading.firewall = previous;
                            reading.access = Access::Granted;
                        }
                        s.firewall.error = i18n::translate(&message);
                    }
                    (Pending::Change, None) => {
                        if reading.firewall.is_none() {
                            reading.firewall = previous;
                            s.firewall.error =
                                i18n::translate("Refresh to see the rules as they are now.");
                        }
                        match reading.outcome.take() {
                            Some(Outcome::Confirmed) => {
                                s.firewall.info = i18n::translate(
                                    "Applied, and confirmed through a new SSH connection.",
                                );
                            }
                            Some(Outcome::RolledBack(reason) | Outcome::Failed(reason)) => {
                                s.firewall.error = i18n::translate(&reason);
                            }
                            None => {}
                        }
                    }
                    (Pending::Read, _) => {
                        if let Access::PasswordRequired { error } = &reading.access {
                            s.firewall.error = i18n::translate(error);
                        }
                    }
                }
                s.firewall.reading = Some(Rc::new(reading));
            }
            Err(error) => s.firewall.error = i18n::translate(&error),
            Ok(_) => s.firewall.error = i18n::translate("Invalid firewall response"),
        }
    });
    None
}

/// The page-level administrator password, sent with the next refresh.
fn password_field(state: Cage<State>, on_commit: impl Fn() + 'static) -> impl Widget {
    col().class("field").fill((
        text()
            .class("field-label")
            .content(i18n::bind("Administrator password")),
        input()
            .purpose(Purpose::Password)
            .name(i18n::bind("Administrator password"))
            .value(state.map(|s| s.firewall.password.to_string()))
            .on(value_changed, move |event| {
                if let Event::ValueChanged { value, .. } = event {
                    state.revise(|s| s.firewall.password = Zeroizing::new(value));
                }
            })
            .on(commit, move |_| on_commit()),
    ))
}

fn access_card(ui: Ui) -> impl Widget {
    let state = ui.state;
    let submit = ui.clone();
    let submit_enter = ui.clone();
    let locked = |s: &State| {
        s.firewall
            .reading
            .as_ref()
            .is_some_and(|r| r.access != Access::Granted)
    };
    when(state.map(locked), move || {
        let submit = submit.clone();
        let submit_enter = submit_enter.clone();
        col().class("redis-auth-card").fill((
            text()
                .class("section-title")
                .content(i18n::bind("Administrator access")),
            text().class("hint").content(state.map(|s| {
                match s.firewall.reading.as_ref().map(|r| &r.access) {
                    Some(Access::Unavailable(message)) => i18n::translate(message),
                    _ => i18n::translate(
                        "UFW answers only root. Arcnix runs its commands with sudo; the password is sent on standard input for this request only and never saved.",
                    ),
                }
            })),
            when(
                state.map(|s| {
                    matches!(
                        s.firewall.reading.as_ref().map(|r| &r.access),
                        Some(Access::PasswordRequired { .. })
                    )
                }),
                move || {
                    let submit = submit.clone();
                    let submit_enter = submit_enter.clone();
                    row().class("redis-auth-fields").fill((
                        password_field(state, move || submit_enter.firewall_refresh()),
                        sapid::button()
                            .class("button primary redis-auth-submit")
                            .label(i18n::bind("Unlock"))
                            .enabled(state.map(|s| ready(s) && !s.firewall.password.is_empty()))
                            .on_press(move || submit.firewall_refresh()),
                    ))
                },
            ),
        ))
    })
}

fn notice(state: Cage<State>, class: &'static str, message: fn(&State) -> String) -> impl Widget {
    text()
        .class(state.map(move |s| {
            if message(s).is_empty() {
                "hidden"
            } else {
                class
            }
            .to_owned()
        }))
        .content(state.map(message))
}

fn notices(ui: Ui) -> impl Widget {
    let state = ui.state;
    fragment((
        notice(state, "nginx-error", |s| {
            current(s)
                .filter(|f| !f.problem.is_empty())
                .map(|f| i18n::translate(&format!("UFW isn't answering: {}", f.problem)))
                .unwrap_or_default()
        }),
        notice(state, "nginx-error", |s| {
            s.firewall
                .reading
                .as_ref()
                .filter(|r| r.firewall.is_some() && !r.systemd)
                .map(|_| {
                    i18n::translate(
                        "Changes need systemd on the server, which runs the timer that undoes a change Arcnix can't confirm. The rules are shown read-only.",
                    )
                })
                .unwrap_or_default()
        }),
        notice(state, "nginx-info", |s| {
            current(s)
                .filter(|f| f.waiting)
                .map(|_| {
                    i18n::translate(
                        "An earlier change is still waiting for its confirmation and will be undone when its timer runs. Refresh in a minute.",
                    )
                })
                .unwrap_or_default()
        }),
        notice(state, "nginx-info", |s| {
            current(s)
                .and_then(|f| f.rolled_back)
                .map(|ago| {
                    i18n::translate(&format!(
                        "{} ago, a change was never confirmed by a new SSH connection, so its timer put the previous rules back.",
                        elapsed(ago)
                    ))
                })
                .unwrap_or_default()
        }),
        notice(state, "nginx-info", |s| {
            current(s)
                .filter(|f| !f.published.is_empty())
                .map(|f| {
                    let ports = f
                        .published
                        .iter()
                        .map(|p| format!("{} ({})", p.port, p.container))
                        .collect::<Vec<_>>()
                        .join(", ");
                    i18n::translate(&format!(
                        "Docker publishes {ports}. Docker's own rules let traffic to these ports through before UFW sees it, so UFW doesn't filter them."
                    ))
                })
                .unwrap_or_default()
        }),
    ))
}

fn policy_row(ui: &Ui, label: &'static str, direction: Direction) -> impl Widget + use<> {
    let state = ui.state;
    let read = move |s: &State| {
        current(s).and_then(|f| match direction {
            Direction::Incoming => f.incoming,
            Direction::Outgoing => f.outgoing,
        })
    };
    let segment = |policy: Policy, name: &'static str| {
        let ui = ui.clone();
        sapid::button()
            .class("nginx-segment")
            .label(i18n::bind(name))
            .pressed(state.map(move |s| read(s) == Some(policy)))
            .enabled(state.map(move |s| changeable(s) && read(s) != Some(policy)))
            .on_press(move || ui.firewall_open(Some(Change::Policy { direction, policy })))
    };
    row().class("firewall-policy").fill((
        text()
            .class("firewall-policy-label")
            .content(i18n::bind(label)),
        row().class("nginx-segments").fill((
            segment(Policy::Allow, "Allow"),
            segment(Policy::Deny, "Deny"),
            segment(Policy::Reject, "Reject"),
        )),
    ))
}

fn overview(ui: Ui) -> impl Widget {
    let state = ui.state;
    let toggle = ui.clone();
    col().class("nginx-section").fill((
        row().class("nginx-title-row").fill((
            text()
                .class("section-title")
                .content(i18n::bind("Default policies")),
            sapid::button()
                .class("button")
                .label(i18n::bind(state.map(|s| {
                    if current(s).is_some_and(|f| f.active) {
                        "Turn off…"
                    } else {
                        "Turn on…"
                    }
                    .to_owned()
                })))
                .enabled(state.map(changeable))
                .on_press(move || {
                    let active = toggle.state.with(|s| current(s).is_some_and(|f| f.active));
                    toggle.firewall_open(Some(if active {
                        Change::Disable
                    } else {
                        Change::Enable
                    }));
                }),
        )),
        policy_row(&ui, "Incoming", Direction::Incoming),
        policy_row(&ui, "Outgoing", Direction::Outgoing),
        text().class("nginx-details subtle").content(state.map(|s| {
            current(s)
                .map(|f| i18n::translate(&format!("Routed: {}", policy_name(f.routed))))
                .unwrap_or_default()
        })),
    ))
}

fn rules(s: &State) -> Vec<Rule> {
    current(s).map(|f| f.rules.clone()).unwrap_or_default()
}

fn rule_list(ui: Ui) -> impl Widget {
    let state = ui.state;
    let add = ui.clone();
    col().class("nginx-section").fill((
        row().class("nginx-title-row").fill((
            text().class("section-title").content(i18n::bind("Rules")),
            sapid::button()
                .class("button primary")
                .label(i18n::bind("Add rule…"))
                .enabled(state.map(changeable))
                .on_press(move || add.firewall_open(None)),
        )),
        when(
            state.map(|s| current(s).is_some_and(|f| !f.active && !f.rules.is_empty())),
            || {
                text().class("subtle").content(i18n::bind(
                    "UFW is off. These rules apply once it is turned on.",
                ))
            },
        ),
        when(state.map(|s| rules(s).is_empty()), || {
            text().class("subtle").content(i18n::bind("No rules yet."))
        }),
        col().class("nginx-sites").fill(
            each(state.map(rules))
                .key(|rule| format!("{}:{}", rule.number, rule.tuple))
                .children(move |item| {
                    let rule = item.value.get();
                    let remove = ui.clone();
                    let change = Change::Delete {
                        number: rule.number,
                        tuple: rule.tuple.clone(),
                    };
                    row().class("nginx-site-row firewall-rule").fill((
                        text()
                            .class("firewall-rule-number")
                            .content(format!("[{}]", rule.number)),
                        text()
                            .class("nginx-site-name firewall-rule-text")
                            .selectable(true)
                            .content(describe(&rule)),
                        sapid::button()
                            .class("button")
                            .label(i18n::bind("Delete…"))
                            .enabled(state.map(changeable))
                            .on_press(move || remove.firewall_open(Some(change.clone()))),
                    ))
                }),
        ),
    ))
}

pub(crate) fn page(ui: Ui) -> impl Widget {
    let state = ui.state;
    let refresh = ui.clone();
    let refresh_enter = ui.clone();
    let refresh_button = ui.clone();
    col().class("nginx-main firewall-page").fill((
        col().class("nginx-header").fill((
            row().class("nginx-title-row").fill((
                text().class("nginx-title").content(i18n::bind("Firewall")),
                text()
                    .class(state.map(|s| status(s).1.to_owned()))
                    .content(i18n::bind(state.map(|s| status(s).0.to_owned()))),
                icon_action("Refresh the firewall", Icon::Refresh)
                    .class("icon-button")
                    .enabled(state.map(|s| {
                        ready(s) && (!s.firewall.needs_password || !s.firewall.password.is_empty())
                    }))
                    .on_press(move || refresh.firewall_refresh()),
            )),
            text()
                .class("nginx-details subtle")
                .content(state.map(details)),
            text()
                .class("nginx-details subtle")
                .content(state.map(connection)),
            when(
                state.map(|s| s.firewall.needs_password && current(s).is_some()),
                move || {
                    let refresh_enter = refresh_enter.clone();
                    let refresh_button = refresh_button.clone();
                    row().class("redis-auth-fields").fill((
                        password_field(state, move || refresh_enter.firewall_refresh()),
                        sapid::button()
                            .class("button redis-auth-submit")
                            .label(i18n::bind("Refresh"))
                            .enabled(state.map(|s| ready(s) && !s.firewall.password.is_empty()))
                            .on_press(move || refresh_button.firewall_refresh()),
                    ))
                },
            ),
        )),
        notice(state, "nginx-error", |s| s.firewall.error.clone()),
        notice(state, "nginx-info", |s| s.firewall.info.clone()),
        when(
            state.map(|s| matches!(s.firewall.pending, Some((_, Pending::Change)))),
            || {
                text().class("nginx-info").content(i18n::bind(
                    "Applying the change, then confirming it through a new SSH connection…",
                ))
            },
        ),
        when(
            state.map(|s| s.firewall.reading.is_none() && s.firewall.pending.is_some()),
            || text().class("subtle").content(i18n::bind("Loading…")),
        ),
        when(
            state.map(|s| {
                s.firewall
                    .reading
                    .as_ref()
                    .is_some_and(|r| r.access == Access::Granted && !r.installed)
            }),
            || {
                text()
                    .class("subtle")
                    .content(i18n::bind("UFW is not installed on this server."))
            },
        ),
        access_card(ui.clone()),
        notices(ui.clone()),
        when(state.map(|s| current(s).is_some()), move || {
            let ui = ui.clone();
            col()
                .class("firewall-body")
                .fill((overview(ui.clone()), rule_list(ui)))
        }),
    ))
}

fn segment<T: PartialEq + Copy + 'static>(
    state: Cage<State>,
    label: &'static str,
    value: T,
    read: fn(&Form) -> T,
    write: fn(&mut Form, T),
) -> impl Widget + use<T> {
    sapid::button()
        .class("nginx-segment")
        .label(i18n::bind(label))
        .pressed(state.map(move |s| {
            s.firewall
                .confirmation
                .as_ref()
                .is_some_and(|c| read(&c.form) == value)
        }))
        .on_press(move || {
            state.revise(|s| {
                if let Some(c) = s.firewall.confirmation.as_mut() {
                    write(&mut c.form, value);
                }
                s.dialog_error.clear();
            })
        })
}

fn form_field(
    state: Cage<State>,
    label: &'static str,
    read: fn(&Form) -> String,
    write: fn(&mut Form, String),
) -> impl Widget {
    col().class("field").fill((
        text().class("field-label").content(i18n::bind(label)),
        input()
            .name(i18n::bind(label))
            .value(state.map(move |s| {
                s.firewall
                    .confirmation
                    .as_ref()
                    .map(|c| read(&c.form))
                    .unwrap_or_default()
            }))
            .on(value_changed, move |event| {
                if let Event::ValueChanged { value, .. } = event {
                    state.revise(|s| {
                        if let Some(c) = s.firewall.confirmation.as_mut() {
                            write(&mut c.form, value);
                        }
                        s.dialog_error.clear();
                    });
                }
            }),
    ))
}

fn rule_form(state: Cage<State>) -> impl Widget {
    col().class("firewall-form").fill((
        row().class("nginx-segments").fill((
            segment(state, "Allow", Verdict::Allow, |f| f.verdict, |f, v| f.verdict = v),
            segment(state, "Limit", Verdict::Limit, |f| f.verdict, |f, v| f.verdict = v),
            segment(state, "Deny", Verdict::Deny, |f| f.verdict, |f, v| f.verdict = v),
            segment(state, "Reject", Verdict::Reject, |f| f.verdict, |f, v| f.verdict = v),
        )),
        row().class("nginx-segments").fill((
            segment(state, "TCP", Protocol::Tcp, |f| f.protocol, |f, v| f.protocol = v),
            segment(state, "UDP", Protocol::Udp, |f| f.protocol, |f, v| f.protocol = v),
            segment(state, "TCP and UDP", Protocol::Any, |f| f.protocol, |f, v| {
                f.protocol = v
            }),
        )),
        form_field(
            state,
            "Port, range or list (empty for all ports)",
            |f| f.port.clone(),
            |f, v| f.port = v,
        ),
        form_field(
            state,
            "From address or network (empty for anywhere)",
            |f| f.source.clone(),
            |f, v| f.source = v,
        ),
        form_field(
            state,
            "Comment (optional)",
            |f| f.comment.clone(),
            |f, v| f.comment = v,
        ),
        text().class("hint").content(i18n::bind(
            "Limit allows the port but refuses an address that opens six or more connections within 30 seconds.",
        )),
    ))
}

pub(crate) fn dialogs(ui: Ui) -> impl Widget {
    let state = ui.state;
    when(
        state.map(|s| s.dialog == Some(Dialog::FirewallChange)),
        move || {
            let ui = ui.clone();
            let confirm = ui.clone();
            let confirm_enter = ui.clone();
            let adding = |s: &State| {
                s.firewall
                    .confirmation
                    .as_ref()
                    .is_some_and(|c| c.change.is_none())
            };
            modal(
                ui.clone(),
                state.with(|s| title(s.firewall.confirmation.as_ref().and_then(|c| c.change.as_ref()))),
                col().class("nginx-new-site").fill((
                    when(state.map(adding), move || rule_form(state)),
                    text().content(state.map(|s| {
                        s.firewall
                            .confirmation
                            .as_ref()
                            .map(|c| question(c.change.as_ref(), &c.form))
                            .unwrap_or_default()
                    })),
                    text().class("selectable subtle").content(state.map(|s| {
                        let Some(Change::Delete { number, .. }) = s
                            .firewall
                            .confirmation
                            .as_ref()
                            .and_then(|c| c.change.as_ref())
                        else {
                            return String::new();
                        };
                        rules(s)
                            .iter()
                            .find(|r| r.number == *number)
                            .map(describe)
                            .unwrap_or_default()
                    })),
                    text().class("hint").content(state.map(|s| {
                        let window = s.firewall.reading.as_ref().map_or(60, |r| r.window);
                        i18n::translate(&format!(
                            "Before changing anything, Arcnix starts a {window}-second timer on the server that puts the current rules back. It then opens a new SSH connection and stops the timer only if that works, so a change that locks out SSH undoes itself, even if Arcnix is closed."
                        ))
                    })),
                    when(state.map(|s| s.firewall.needs_password), move || {
                        let confirm_enter = confirm_enter.clone();
                        col().class("field").fill((
                            text()
                                .class("field-label")
                                .content(i18n::bind("Administrator password")),
                            input()
                                .purpose(Purpose::Password)
                                .name(i18n::bind("Administrator password"))
                                .value(state.map(|s| {
                                    s.firewall
                                        .confirmation
                                        .as_ref()
                                        .map(|c| c.password.to_string())
                                        .unwrap_or_default()
                                }))
                                .on(value_changed, move |event| {
                                    if let Event::ValueChanged { value, .. } = event {
                                        state.revise(|s| {
                                            if let Some(c) = s.firewall.confirmation.as_mut() {
                                                c.password = Zeroizing::new(value);
                                            }
                                        });
                                    }
                                })
                                .on(commit, move |_| confirm_enter.firewall_confirm()),
                        ))
                    }),
                    notice(state, "nginx-error", |s| s.dialog_error.clone()),
                )),
                sapid::button()
                    .class(state.map(|s| {
                        match s.firewall.confirmation.as_ref().and_then(|c| c.change.as_ref()) {
                            Some(Change::Delete { .. } | Change::Disable) => "button danger",
                            _ => "button primary",
                        }
                        .to_owned()
                    }))
                    .label(i18n::bind("Apply"))
                    .enabled(state.map(|s| {
                        changeable(s)
                            && s.firewall.confirmation.as_ref().is_some_and(|c| {
                                !s.firewall.needs_password || !c.password.is_empty()
                            })
                    }))
                    .on_press(move || confirm.firewall_confirm()),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str) -> Rule {
        let output = format!(
            "ARCNIX_FIREWALL_V1\nARCNIX_SETTING\tIPV6=yes\nARCNIX_RULES\t4\n{line}\nARCNIX_DOCKER\nARCNIX_END\n"
        );
        firewall::parse(&output).unwrap().firewall.rules.remove(0)
    }

    #[test]
    fn describes_rules_like_ufw_status() {
        assert_eq!(
            describe(&parsed(
                "### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in"
            )),
            "22/tcp  ALLOW IN  Anywhere"
        );
        assert_eq!(
            describe(&parsed(
                "### tuple ### limit tcp 2222 0.0.0.0/0 any 203.0.113.0/24 in comment=6f6666696365"
            )),
            "2222/tcp  LIMIT IN  203.0.113.0/24  # office"
        );
        assert_eq!(
            describe(&parsed(
                "### tuple ### allow any 80,443 0.0.0.0/0 any 0.0.0.0/0 Nginx%20Full - in"
            )),
            "Nginx Full  ALLOW IN  Anywhere"
        );
        assert_eq!(
            describe(&parsed(
                "### tuple ### deny_log udp 53 10.0.0.5 any 0.0.0.0/0 in_eth1"
            )),
            "10.0.0.5 53/udp  DENY IN on eth1 (log)  Anywhere"
        );
        assert_eq!(
            describe(&parsed("### tuple ### something new")),
            "### tuple ### something new"
        );
    }

    #[test]
    fn asks_about_the_rule_being_added() {
        let form = Form {
            port: " 8000:8100 ".into(),
            source: String::new(),
            ..Default::default()
        };
        let text = question(None, &form);
        assert!(
            text.contains("allow incoming 8000:8100/tcp from anywhere"),
            "{text}"
        );
        assert_eq!(form.rule().port, "8000:8100");
        assert_eq!(title(None), "Add rule");
    }

    #[test]
    fn translates_the_lockout_and_rollback_messages() {
        use arcnix_core::config::model::Language::SimplifiedChinese;
        let text = crate::i18n::translate_for(
            "This change would block new SSH connections to port 2222 from 192.0.2.5, which Arcnix needs. Add a rule that allows them first.",
            SimplifiedChinese,
        );
        assert_eq!(
            text,
            "此更改会阻止从 192.0.2.5 到端口 2222 的新 SSH 连接，而 Arcnix 需要它们。请先添加允许这些连接的规则。"
        );
        let text = crate::i18n::translate_for(
            "UFW didn't list the new rule. The previous rules were restored.",
            SimplifiedChinese,
        );
        assert_eq!(text, "UFW 未列出新规则。已恢复之前的规则。");
    }
}
