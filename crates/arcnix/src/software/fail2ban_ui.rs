//! The Fail2ban app: jails, banned addresses, and confirmed ban changes.
//!
//! Every reading and change needs root. The administrator password, when sudo
//! wants one, is typed for each request and cleared as soon as it is sent.
use std::rc::Rc;

use arcnix_core::software::fail2ban::{self, Access, Change, Jail, Reading};
use zeroize::Zeroizing;

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::{btn, icon_action};
use crate::server_apps_worker::{Action as AppAction, Reply};
use crate::*;

/// Banned addresses shown per jail before the filter has to narrow them.
const SHOWN: usize = 200;

#[derive(Clone, PartialEq, Eq)]
enum Pending {
    Read,
    Change(Change),
}

#[derive(Clone, Default)]
struct Confirmation {
    /// Unban: the address to show, and each (jail, entry as listed) to lift.
    /// Ban: one jail, address typed.
    unban: Option<(String, Vec<(String, String)>)>,
    other_jails: Vec<(String, String)>,
    include_other_jails: bool,
    ban_jail: String,
    address: String,
    password: Zeroizing<String>,
}

impl Confirmation {
    fn bans(&self) -> impl Iterator<Item = &(String, String)> {
        self.unban
            .iter()
            .flat_map(|(_, bans)| bans)
            .chain(self.other_jails.iter().filter(|_| self.include_other_jails))
    }
}

#[derive(Clone, Default)]
pub(crate) struct Fail2banState {
    reading: Option<Rc<Reading>>,
    pending: Option<(u64, Pending)>,
    cancel: Arc<AtomicBool>,
    /// sudo asked for a password at least once this session.
    needs_password: bool,
    password: Zeroizing<String>,
    filter: String,
    error: String,
    info: String,
    confirmation: Option<Confirmation>,
}

impl Fail2banState {
    pub(crate) fn reset(&mut self) {
        self.cancel.store(true, Ordering::Release);
        *self = Self::default();
    }
}

pub(crate) fn reset(s: &mut State) {
    s.fail2ban.reset();
    if s.dialog == Some(Dialog::Fail2banChange) {
        s.dialog = None;
        s.dialog_error.clear();
    }
}

pub(crate) fn dismiss(s: &mut State) {
    if s.dialog == Some(Dialog::Fail2banChange) {
        s.fail2ban.confirmation = None;
    }
}

fn ready(s: &State) -> bool {
    s.connected && s.server_apps.applications.fail2ban && s.fail2ban.pending.is_none()
}

fn server(s: &State) -> Option<&fail2ban::Server> {
    s.fail2ban.reading.as_ref()?.server.as_ref()
}

/// The jails without their banned lists, which can be long; each card reads
/// its own list from the reading.
fn jails(s: &State) -> Vec<Jail> {
    server(s)
        .map(|server| {
            server
                .jails
                .iter()
                .map(|jail| Jail {
                    name: jail.name.clone(),
                    currently_failed: jail.currently_failed,
                    total_failed: jail.total_failed,
                    sources: jail.sources.clone(),
                    journal: jail.journal,
                    currently_banned: jail.currently_banned,
                    total_banned: jail.total_banned,
                    banned: Vec::new(),
                    ban_time: jail.ban_time,
                    find_time: jail.find_time,
                    max_retry: jail.max_retry,
                    error: jail.error,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn status(s: &State) -> (&'static str, &'static str) {
    let Some(reading) = &s.fail2ban.reading else {
        return ("Checking…", "nginx-status");
    };
    match (&reading.server, &reading.service) {
        (Some(server), _) if server.running => ("Running", "nginx-status running"),
        (Some(_), _) => ("Not answering", "nginx-status failed"),
        (None, Some(service)) if service.active == "failed" => ("Failed", "nginx-status failed"),
        (None, Some(service)) if service.running() => ("Running", "nginx-status running"),
        (None, Some(_)) => ("Stopped", "nginx-status stopped"),
        (None, None) => ("Locked", "nginx-status"),
    }
}

fn details(s: &State) -> String {
    let Some(reading) = &s.fail2ban.reading else {
        return String::new();
    };
    let mut parts = Vec::new();
    match server(s).filter(|server| !server.version.is_empty()) {
        Some(server) => parts.push(format!("Fail2ban {}", server.version)),
        None => parts.push("Fail2ban".into()),
    }
    if let Some(service) = &reading.service {
        parts.push(i18n::translate(if service.starts_at_boot() {
            "starts at boot"
        } else {
            "does not start at boot"
        }));
    }
    if let Some(server) = server(s).filter(|server| server.running) {
        parts.push(i18n::translate(&format!("{} jails", server.jails.len())));
    }
    parts.join(" · ")
}

fn duration(seconds: i64) -> String {
    match seconds {
        ..0 => i18n::translate("permanent"),
        0..60 => format!("{seconds} s"),
        60..3600 if seconds % 60 == 0 => format!("{} min", seconds / 60),
        3600..86400 if seconds % 3600 == 0 => format!("{} h", seconds / 3600),
        86400.. if seconds % 86400 == 0 => i18n::translate(&format!("{} days", seconds / 86400)),
        _ => format!("{seconds} s"),
    }
}

fn jail_details(jail: &Jail) -> String {
    let mut parts = vec![i18n::translate(&format!(
        "{} failing now · {} failures in total · {} bans in total",
        jail.currently_failed, jail.total_failed, jail.total_banned
    ))];
    if let Some(ban) = jail.ban_time {
        parts.push(i18n::translate(&format!("ban {}", duration(ban))));
    }
    match (jail.max_retry, jail.find_time) {
        (Some(retries), Some(window)) => parts.push(i18n::translate(&format!(
            "after {} failures within {}",
            retries,
            duration(window.min(i64::MAX as u64) as i64)
        ))),
        (Some(retries), None) => parts.push(i18n::translate(&format!("after {retries} failures"))),
        _ => {}
    }
    parts.join(" · ")
}

fn sources(jail: &Jail) -> String {
    if jail.sources.is_empty() {
        return String::new();
    }
    let label = if jail.journal { "Journal" } else { "Logs" };
    format!(
        "{}: {}",
        i18n::translate(label),
        jail.sources.join(if jail.journal { " + " } else { ", " })
    )
}

fn shown(jail: &Jail, filter: &str) -> (Vec<String>, usize) {
    let filter = filter.trim();
    let matching: Vec<&String> = jail
        .banned
        .iter()
        .filter(|address| filter.is_empty() || address.contains(filter))
        .collect();
    let hidden = matching.len().saturating_sub(SHOWN);
    (matching.into_iter().take(SHOWN).cloned().collect(), hidden)
}

impl Ui {
    pub(crate) fn fail2ban_enter(&self) {
        if self.state.with(|s| {
            navigation::workspace_visible(s)
                && s.workspace_page == WorkspacePage::Fail2ban
                && s.fail2ban.reading.is_none()
                && s.fail2ban.error.is_empty()
                && ready(s)
        }) {
            self.fail2ban_refresh();
        }
    }

    fn fail2ban_refresh(&self) {
        let sudo = self.state.revise(|s| {
            if !ready(s) {
                return None;
            }
            let password = std::mem::take(&mut s.fail2ban.password);
            if !fail2ban::password_valid(&password) {
                s.fail2ban.error = i18n::translate("Invalid administrator password");
                return None;
            }
            Some(password)
        });
        if let Some(sudo) = sudo {
            self.fail2ban_send(None, sudo);
        }
    }

    fn fail2ban_send(&self, change: Option<Change>, sudo: Zeroizing<String>) {
        let cancel = self.state.revise(|s| {
            s.fail2ban.cancel.store(true, Ordering::Release);
            s.fail2ban.cancel = Arc::new(AtomicBool::new(false));
            s.fail2ban.error.clear();
            s.fail2ban.info.clear();
            s.fail2ban.cancel.clone()
        });
        let pending = change.clone().map_or(Pending::Read, Pending::Change);
        let serial = self.send(Action::ServerApps(AppAction::Fail2ban {
            change,
            sudo,
            cancel,
        }));
        self.state
            .revise(|s| s.fail2ban.pending = Some((serial, pending)));
    }

    fn fail2ban_open_unban(&self, address: String, bans: Vec<(String, String)>) {
        let opened = self.state.revise(|s| {
            if !ready(s) || s.dialog.is_some() || bans.is_empty() {
                return false;
            }
            let other_jails = address
                .parse()
                .ok()
                .and_then(|address| server(s).map(|server| server.bans_for(address)))
                .unwrap_or_default()
                .into_iter()
                .filter(|ban| !bans.contains(ban) && fail2ban::validate_jail(&ban.0).is_ok())
                .collect();
            s.fail2ban.confirmation = Some(Confirmation {
                unban: Some((address, bans)),
                other_jails,
                ..Default::default()
            });
            s.dialog_error.clear();
            true
        });
        if opened {
            self.open_dialog(Dialog::Fail2banChange);
        }
    }

    fn fail2ban_open_ban(&self, jail: String) {
        let opened = self.state.revise(|s| {
            if !ready(s) || s.dialog.is_some() {
                return false;
            }
            s.fail2ban.confirmation = Some(Confirmation {
                ban_jail: jail,
                ..Default::default()
            });
            s.dialog_error.clear();
            true
        });
        if opened {
            self.open_dialog(Dialog::Fail2banChange);
        }
    }

    fn fail2ban_confirm(&self) {
        let request = self.state.revise(|s| {
            if !ready(s) {
                return None;
            }
            let confirmation = s.fail2ban.confirmation.as_ref()?;
            let change = match &confirmation.unban {
                Some(_) => Change::Unban { bans: confirmation.bans().cloned().collect() },
                None => match fail2ban::parse_address(&confirmation.address) {
                    Ok(address) => Change::Ban {
                        jail: confirmation.ban_jail.clone(),
                        address,
                    },
                    Err(error) => {
                        s.dialog_error = i18n::translate(&format!("{error:#}"));
                        return None;
                    }
                },
            };
            if let Change::Ban { address, .. } = &change
                && s.fail2ban.reading.as_ref().and_then(|r| r.client) == Some(*address)
            {
                s.dialog_error = i18n::translate(
                    "That is the address this connection comes from. Banning it would cut off Arcnix.",
                );
                return None;
            }
            if !fail2ban::password_valid(&confirmation.password) {
                s.dialog_error = i18n::translate("Invalid administrator password");
                return None;
            }
            let password = s
                .fail2ban
                .confirmation
                .take()
                .map(|c| c.password)
                .unwrap_or_default();
            Some((change, password))
        });
        if let Some((change, password)) = request {
            self.close_dialog();
            self.fail2ban_send(Some(change), password);
        }
    }
}

pub(crate) fn event(
    ui: &Ui,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> Option<std::result::Result<Reply, String>> {
    let pending = ui.state.with(|s| {
        s.fail2ban
            .pending
            .as_ref()
            .filter(|(pending, _)| *pending == serial)
            .map(|(_, kind)| kind.clone())
    });
    let Some(pending) = pending else {
        return Some(result);
    };
    ui.state.revise(|s| {
        s.fail2ban.pending = None;
        match result {
            Ok(Reply::Fail2ban(mut reading)) => {
                let refused = match &reading.access {
                    Access::Granted => None,
                    Access::PasswordRequired { error } => {
                        s.fail2ban.needs_password = true;
                        Some(if error.is_empty() {
                            "Enter the administrator password to continue.".to_owned()
                        } else {
                            error.clone()
                        })
                    }
                    Access::Unavailable(message) => Some(message.clone()),
                };
                match (&pending, refused) {
                    (Pending::Change(_), Some(message)) => {
                        // Keep the jails on screen; the change didn't run.
                        if let Some(previous) = &s.fail2ban.reading
                            && previous.server.is_some()
                        {
                            reading.server = previous.server.clone();
                            reading.access = Access::Granted;
                        }
                        s.fail2ban.error = i18n::translate(&message);
                    }
                    (Pending::Change(change), None) => {
                        let failures = reading
                            .server
                            .as_ref()
                            .map(|server| server.failures.clone())
                            .unwrap_or_default();
                        if !failures.is_empty() {
                            s.fail2ban.error = format!(
                                "{}\n{}",
                                i18n::translate("Some of the change didn't take effect:"),
                                failures.join("\n")
                            );
                        } else {
                            s.fail2ban.info = match change {
                                Change::Unban { bans } => {
                                    let address = bans
                                        .first()
                                        .map(|(_, entry)| entry.clone())
                                        .unwrap_or_default();
                                    i18n::translate(&format!("Unbanned {address}"))
                                }
                                Change::Ban { address, jail } => {
                                    i18n::translate(&format!("Banned {address} in {jail}"))
                                }
                            };
                        }
                    }
                    (Pending::Read, _) => {
                        if let Access::PasswordRequired { error } = &reading.access {
                            s.fail2ban.error = i18n::translate(error);
                        }
                    }
                }
                s.fail2ban.reading = Some(Rc::new(reading));
            }
            Err(error) => s.fail2ban.error = i18n::translate(&error),
            Ok(_) => s.fail2ban.error = i18n::translate("Invalid Fail2ban response"),
        }
    });
    None
}

fn access_card(ui: Ui) -> impl Widget {
    let state = ui.state;
    let submit = ui.clone();
    let submit_enter = ui.clone();
    let locked = |s: &State| {
        s.fail2ban
            .reading
            .as_ref()
            .is_some_and(|r| r.server.is_none())
    };
    when(state.map(locked), move || {
        let submit = submit.clone();
        let submit_enter = submit_enter.clone();
        col().class("redis-auth-card").fill((
            text()
                .class("section-title")
                .content(i18n::bind("Administrator access")),
            text().class("hint").content(state.map(|s| {
                match s.fail2ban.reading.as_ref().map(|r| &r.access) {
                    Some(Access::Unavailable(message)) => i18n::translate(message),
                    _ => i18n::translate(
                        "Fail2ban answers only root. Arcnix runs its commands with sudo; the password is sent on standard input for this request only and never saved.",
                    ),
                }
            })),
            when(
                state.map(|s| {
                    matches!(
                        s.fail2ban.reading.as_ref().map(|r| &r.access),
                        Some(Access::PasswordRequired { .. })
                    )
                }),
                move || {
                    let submit = submit.clone();
                    let submit_enter = submit_enter.clone();
                    row().class("redis-auth-fields").fill((
                        password_field(state, move || {
                            submit_enter.fail2ban_refresh()
                        }),
                        sapid::button()
                            .class("button primary redis-auth-submit")
                            .label(i18n::bind("Unlock"))
                            .enabled(state.map(|s| ready(s) && !s.fail2ban.password.is_empty()))
                            .on_press(move || submit.fail2ban_refresh()),
                    ))
                },
            ),
        ))
    })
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
            .value(state.map(|s| s.fail2ban.password.to_string()))
            .on(value_changed, move |event| {
                if let Event::ValueChanged { value, .. } = event {
                    state.revise(|s| s.fail2ban.password = Zeroizing::new(value));
                }
            })
            .on(commit, move |_| on_commit()),
    ))
}

fn client_card(ui: Ui) -> impl Widget {
    let state = ui.state;
    let client = |s: &State| {
        let reading = s.fail2ban.reading.as_ref()?;
        reading.server.as_ref()?;
        Some((reading.client?, reading.client_bans()))
    };
    fragment((
        when(
            state.map(move |s| client(s).is_some_and(|(_, jails)| !jails.is_empty())),
            move || {
                let unban = ui.clone();
                row().class("fail2ban-client banned").fill((
                    text().class("fail2ban-client-text").content(state.map(move |s| {
                        client(s)
                            .map(|(address, bans)| {
                                let jails: Vec<&str> =
                                    bans.iter().map(|(jail, _)| jail.as_str()).collect();
                                i18n::translate(&format!(
                                    "Your address {address} is banned in {}. Unban it to keep new connections from this network working.",
                                    jails.join(", ")
                                ))
                            })
                            .unwrap_or_default()
                    })),
                    sapid::button()
                        .class("button primary")
                        .label(i18n::bind("Unban my address…"))
                        .enabled(state.map(move |s| {
                            ready(s)
                                && client(s).is_some_and(|(_, bans)| {
                                    bans.iter().all(|(jail, _)| fail2ban::validate_jail(jail).is_ok())
                                })
                        }))
                        .on_press(move || {
                            if let Some((address, bans)) = unban.state.with(client) {
                                unban.fail2ban_open_unban(address.to_string(), bans);
                            }
                        }),
                ))
            },
        ),
        when(
            state.map(move |s| client(s).is_some_and(|(_, jails)| jails.is_empty())),
            move || {
                text()
                    .class("fail2ban-client subtle")
                    .content(state.map(move |s| {
                        client(s)
                            .map(|(address, _)| {
                                if server(s).is_some_and(|server| {
                                    server.running && server.jails.iter().all(|jail| !jail.error)
                                }) {
                                    i18n::translate(&format!(
                                        "Your address {address} is not banned in any jail."
                                    ))
                                } else {
                                    i18n::translate(&format!(
                                        "Could not verify the ban status of your address {address}."
                                    ))
                                }
                            })
                            .unwrap_or_default()
                    }))
            },
        ),
    ))
}

fn server_notices(ui: Ui) -> impl Widget {
    let state = ui.state;
    fragment((
        when(
            state.map(|s| server(s).is_some_and(|server| !server.running)),
            move || {
                let manage = ui.clone();
                row().class("fail2ban-client banned").fill((
                    text().class("fail2ban-client-text").content(state.map(|s| {
                        let message = server(s)
                            .map(|server| server.message.clone())
                            .unwrap_or_default();
                        i18n::translate(&format!("The Fail2ban server isn't answering. {message}"))
                    })),
                    btn("Manage service", move || {
                        manage.open_system_service("fail2ban.service")
                    })
                    .class("button"),
                ))
            },
        ),
        when(
            state.map(|s| server(s).is_some_and(|server| !server.published.is_empty())),
            move || {
                text().class("nginx-info").content(state.map(|s| {
                    let ports = server(s)
                        .map(|server| {
                            server
                                .published
                                .iter()
                                .map(|p| format!("{} ({})", p.port, p.container))
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    i18n::translate(&format!(
                        "Docker publishes {ports}. Traffic to these ports passes Docker's own firewall rules, which Fail2ban's default actions don't cover; a ban doesn't block it unless the jail uses the DOCKER-USER chain."
                    ))
                }))
            },
        ),
    ))
}

fn jail_card(ui: Ui, jail: Jail) -> impl Widget {
    let state = ui.state;
    let name = jail.name.clone();
    let ban = ui.clone();
    let title = jail.name.clone();
    let badge = if jail.error {
        i18n::translate("No answer")
    } else {
        i18n::translate(&format!("{} banned", jail.currently_banned))
    };
    let detail = jail_details(&jail);
    let source = sources(&jail);
    let rows = move |s: &State| {
        server(s)
            .and_then(|server| server.jails.iter().find(|j| j.name == name))
            .map(|jail| shown(jail, &s.fail2ban.filter))
            .unwrap_or_default()
    };
    let manageable = jail.manageable();
    let hidden_rows = rows.clone();
    let hidden_count = rows.clone();
    col().class("nginx-section fail2ban-jail").fill((
        row().class("nginx-title-row").fill((
            text().class("section-title").content(title.clone()),
            text()
                .class(if jail.error || jail.currently_banned == 0 {
                    "nginx-badge"
                } else {
                    "nginx-badge fail2ban-banned"
                })
                .content(badge),
            sapid::button()
                .class("button fail2ban-ban")
                .label(i18n::bind("Ban address…"))
                .enabled(state.map(move |s| ready(s) && manageable))
                .on_press(move || ban.fail2ban_open_ban(title.clone())),
        )),
        text().class("nginx-details subtle").content(detail),
        text()
            .class(if source.is_empty() {
                "hidden"
            } else {
                "nginx-details subtle"
            })
            .selectable(true)
            .content(source),
        col().class("nginx-sites").fill(
            each(state.map(move |s| rows(s).0))
                .key(|address| address.clone())
                .children({
                    let ui = ui.clone();
                    let jail = jail.name.clone();
                    move |item| {
                        let address = item.value.get();
                        let unban = ui.clone();
                        let jail = jail.clone();
                        let valid = manageable && address.parse::<std::net::IpAddr>().is_ok();
                        let entry = address.clone();
                        row().class("nginx-site-row").fill((
                            text()
                                .class("nginx-site-name")
                                .selectable(true)
                                .content(address.clone()),
                            sapid::button()
                                .class("button")
                                .label(i18n::bind("Unban…"))
                                .enabled(state.map(move |s| ready(s) && valid))
                                .on_press(move || {
                                    unban.fail2ban_open_unban(
                                        entry.clone(),
                                        vec![(jail.clone(), entry.clone())],
                                    );
                                }),
                        ))
                    }
                }),
        ),
        text()
            .class(state.map(move |s| {
                if hidden_rows(s).1 == 0 {
                    "hidden"
                } else {
                    "subtle"
                }
                .to_owned()
            }))
            .content(state.map(move |s| {
                i18n::translate(&format!(
                    "{} more banned addresses. Filter to find one.",
                    hidden_count(s).1
                ))
            })),
    ))
}

pub(crate) fn page(ui: Ui) -> impl Widget {
    let state = ui.state;
    let refresh = ui.clone();
    let refresh_enter = ui.clone();
    let refresh_button = ui.clone();
    col().class("nginx-main fail2ban-page").fill((
        col().class("nginx-header").fill((
            row().class("nginx-title-row").fill((
                text().class("nginx-title").content("Fail2ban"),
                text()
                    .class(state.map(|s| status(s).1.to_owned()))
                    .content(i18n::bind(state.map(|s| status(s).0.to_owned()))),
                icon_action("Refresh Fail2ban", Icon::Refresh)
                    .class("icon-button")
                    .enabled(state.map(|s| {
                        ready(s) && (!s.fail2ban.needs_password || !s.fail2ban.password.is_empty())
                    }))
                    .on_press(move || refresh.fail2ban_refresh()),
            )),
            text()
                .class("nginx-details subtle")
                .content(state.map(details)),
            when(
                state.map(|s| {
                    s.fail2ban.needs_password
                        && s.fail2ban
                            .reading
                            .as_ref()
                            .is_some_and(|r| r.server.is_some())
                }),
                move || {
                    let refresh_enter = refresh_enter.clone();
                    let refresh_button = refresh_button.clone();
                    row().class("redis-auth-fields").fill((
                        password_field(state, move || refresh_enter.fail2ban_refresh()),
                        sapid::button()
                            .class("button redis-auth-submit")
                            .label(i18n::bind("Refresh"))
                            .enabled(state.map(|s| ready(s) && !s.fail2ban.password.is_empty()))
                            .on_press(move || refresh_button.fail2ban_refresh()),
                    ))
                },
            ),
        )),
        text()
            .class(state.map(|s| {
                if s.fail2ban.error.is_empty() {
                    "hidden"
                } else {
                    "nginx-error"
                }
                .to_owned()
            }))
            .selectable(true)
            .content(state.map(|s| s.fail2ban.error.clone())),
        text()
            .class(state.map(|s| {
                if s.fail2ban.info.is_empty() {
                    "hidden"
                } else {
                    "nginx-info"
                }
                .to_owned()
            }))
            .content(state.map(|s| s.fail2ban.info.clone())),
        when(
            state.map(|s| s.fail2ban.reading.is_none() && s.fail2ban.pending.is_some()),
            || text().class("subtle").content(i18n::bind("Loading…")),
        ),
        access_card(ui.clone()),
        client_card(ui.clone()),
        server_notices(ui.clone()),
        when(
            state.map(|s| server(s).is_some_and(|server| server.running)),
            move || {
                let ui = ui.clone();
                col().class("fail2ban-jails").fill((
                    input()
                        .class("fail2ban-filter")
                        .name(i18n::bind("Filter banned addresses"))
                        .value(state.map(|s| s.fail2ban.filter.clone()))
                        .on(value_changed, move |event| {
                            if let Event::ValueChanged { value, .. } = event {
                                state.revise(|s| s.fail2ban.filter = value);
                            }
                        }),
                    when(state.map(|s| jails(s).is_empty()), || {
                        text()
                            .class("subtle")
                            .content(i18n::bind("Fail2ban is running without any jails."))
                    }),
                    each(state.map(jails))
                        // Any reported change rebuilds the card.
                        .key(|jail| format!("{jail:?}"))
                        .children(move |item| jail_card(ui.clone(), item.value.get())),
                ))
            },
        ),
    ))
}

pub(crate) fn dialogs(ui: Ui) -> impl Widget {
    let state = ui.state;
    when(
        state.map(|s| s.dialog == Some(Dialog::Fail2banChange)),
        move || {
            let ui = ui.clone();
            let confirm = ui.clone();
            let confirm_enter = ui.clone();
            let unban = |s: &State| {
                s.fail2ban
                    .confirmation
                    .as_ref()
                    .is_some_and(|c| c.unban.is_some())
            };
            modal(
                ui.clone(),
                state.with(|s| {
                    if unban(s) {
                        "Unban address"
                    } else {
                        "Ban address"
                    }
                }),
                col().class("nginx-new-site").fill((
                    text().content(state.map(move |s| match s.fail2ban.confirmation.as_ref() {
                        Some(
                            c @ Confirmation {
                                unban: Some((address, _)),
                                ..
                            },
                        ) => i18n::translate(&format!(
                                "Lift the ban on {address} in {}?",
                                c.bans()
                                    .map(|(jail, _)| jail.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )),
                        Some(c) => i18n::translate(&format!(
                            "Block an address in {} for the jail's ban time.",
                            c.ban_jail
                        )),
                        None => String::new(),
                    })),
                    when(
                        state.map(|s| {
                            s.fail2ban
                                .confirmation
                                .as_ref()
                                .is_some_and(|c| !c.other_jails.is_empty())
                        }),
                        move || {
                            sapid::checkbox()
                                .label(i18n::bind("Include other jails that list this address"))
                                .checked(state.map(|s| {
                                    s.fail2ban
                                        .confirmation
                                        .as_ref()
                                        .is_some_and(|c| c.include_other_jails)
                                }))
                                .on_checked_change(move |checked| {
                                    state.revise(|s| {
                                        if let Some(c) = &mut s.fail2ban.confirmation {
                                            c.include_other_jails = checked;
                                        }
                                    })
                                })
                        },
                    ),
                    when(state.map(move |s| !unban(s)), move || {
                        col().class("field").fill((
                            text()
                                .class("field-label")
                                .content(i18n::bind("IPv4 or IPv6 address")),
                            input()
                                .name(i18n::bind("IPv4 or IPv6 address"))
                                .value(state.map(|s| {
                                    s.fail2ban
                                        .confirmation
                                        .as_ref()
                                        .map(|c| c.address.clone())
                                        .unwrap_or_default()
                                }))
                                .on(value_changed, move |event| {
                                    if let Event::ValueChanged { value, .. } = event {
                                        state.revise(|s| {
                                            if let Some(c) = s.fail2ban.confirmation.as_mut() {
                                                c.address = value;
                                            }
                                            s.dialog_error.clear();
                                        });
                                    }
                                }),
                        ))
                    }),
                    when(state.map(|s| s.fail2ban.needs_password), move || {
                        let confirm_enter = confirm_enter.clone();
                        col().class("field").fill((
                            text()
                                .class("field-label")
                                .content(i18n::bind("Administrator password")),
                            input()
                                .purpose(Purpose::Password)
                                .name(i18n::bind("Administrator password"))
                                .value(state.map(|s| {
                                    s.fail2ban
                                        .confirmation
                                        .as_ref()
                                        .map(|c| c.password.to_string())
                                        .unwrap_or_default()
                                }))
                                .on(value_changed, move |event| {
                                    if let Event::ValueChanged { value, .. } = event {
                                        state.revise(|s| {
                                            if let Some(c) = s.fail2ban.confirmation.as_mut() {
                                                c.password = Zeroizing::new(value);
                                            }
                                        });
                                    }
                                })
                                .on(commit, move |_| confirm_enter.fail2ban_confirm()),
                        ))
                    }),
                    text()
                        .class(state.map(|s| {
                            if s.dialog_error.is_empty() {
                                "hidden"
                            } else {
                                "nginx-error"
                            }
                            .to_owned()
                        }))
                        .content(state.map(|s| s.dialog_error.clone())),
                )),
                sapid::button()
                    .class(state.map(move |s| {
                        if unban(s) {
                            "button primary"
                        } else {
                            "button danger"
                        }
                        .to_owned()
                    }))
                    .label(i18n::bind(state.map(move |s| {
                        if unban(s) { "Unban" } else { "Ban" }.to_owned()
                    })))
                    .enabled(state.map(|s| {
                        ready(s)
                            && s.fail2ban.confirmation.as_ref().is_some_and(|c| {
                                (c.unban.is_some() || !c.address.trim().is_empty())
                                    && (!s.fail2ban.needs_password || !c.password.is_empty())
                            })
                    }))
                    .on_press(move || confirm.fail2ban_confirm()),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn includes_other_jails_only_when_selected() {
        let entry = ("sshd".into(), "192.0.2.7".into());
        let other = ("recidive".into(), "::ffff:192.0.2.7".into());
        let mut confirmation = Confirmation {
            unban: Some(("192.0.2.7".into(), vec![entry.clone()])),
            other_jails: vec![other.clone()],
            ..Default::default()
        };
        assert_eq!(confirmation.bans().collect::<Vec<_>>(), [&entry]);
        confirmation.include_other_jails = true;
        assert_eq!(confirmation.bans().collect::<Vec<_>>(), [&entry, &other]);
    }

    #[test]
    fn formats_durations_and_jail_details() {
        assert_eq!(duration(600), "10 min");
        assert_eq!(duration(3600), "1 h");
        assert_eq!(duration(90), "90 s");
        let jail = Jail {
            name: "sshd".into(),
            currently_failed: 1,
            total_failed: 9,
            total_banned: 2,
            ban_time: Some(600),
            find_time: Some(600),
            max_retry: Some(5),
            ..Default::default()
        };
        let text = jail_details(&jail);
        assert!(text.contains("1 failing now"), "{text}");
        assert!(text.contains("after 5 failures within 10 min"), "{text}");
    }

    #[test]
    fn limits_and_filters_banned_addresses() {
        let jail = Jail {
            banned: (0..250)
                .map(|i| format!("10.0.{}.{}", i / 200, i % 200))
                .collect(),
            ..Default::default()
        };
        let (rows, hidden) = shown(&jail, "");
        assert_eq!((rows.len(), hidden), (SHOWN, 50));
        let (rows, hidden) = shown(&jail, "10.0.1.");
        assert_eq!((rows.len(), hidden), (50, 0));
    }
}
