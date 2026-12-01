//! The Scheduled jobs app: what the server itself schedules, read-only.
//!
//! systemd timers with their next and last run, and cron: the account's
//! crontab, `/etc/crontab`, `/etc/cron.d`, the periodic folders and, when
//! asked for through sudo, other users' crontabs. Schedules are shown in
//! plain words with their next runs on the server's wall clock and zone.
use std::rc::Rc;

use arcnix_core::administrator::{self, Access};
use arcnix_core::scheduled_jobs::{
    self, Crontab, Job, Line, Periodic, Reading, Schedule, Source, Spool, Timer,
};
use zeroize::Zeroizing;

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::icon_action;
use crate::server_apps_worker::{Action as AppAction, Reply};
use crate::*;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum View {
    #[default]
    Timers,
    Cron,
}

#[derive(Clone, Default)]
pub(crate) struct ScheduleState {
    reading: Option<Rc<Reading>>,
    pending: Option<u64>,
    error: String,
    view: View,
    filter: String,
    spool: Option<Rc<Spool>>,
    spool_pending: Option<u64>,
    spool_error: String,
    cancel: Arc<AtomicBool>,
    needs_password: bool,
    password: Zeroizing<String>,
}

pub(crate) fn reset(s: &mut State) {
    s.schedule.cancel.store(true, Ordering::Release);
    s.schedule = Default::default();
}

fn ready(s: &State) -> bool {
    s.connected && s.server_apps.applications.schedule
}

fn reading(s: &State) -> Option<&Rc<Reading>> {
    s.schedule.reading.as_ref()
}

fn matches(s: &State, text: &[&str]) -> bool {
    let filter = s.schedule.filter.trim().to_lowercase();
    filter.is_empty() || text.iter().any(|t| t.to_lowercase().contains(&filter))
}

fn summary(s: &State) -> String {
    let Some(reading) = reading(s) else {
        return String::new();
    };
    let mut parts = Vec::new();
    if let Some(now) = reading.clock.local {
        parts.push(i18n::translate(&format!(
            "Server time {} {}",
            wall(now),
            reading.clock.zone_label()
        )));
    }
    let cron = match (reading.implementation, reading.cron_state.as_str()) {
        (scheduled_jobs::Implementation::None, _) => i18n::translate("no cron daemon"),
        (implementation, "") => implementation.label().to_owned(),
        (implementation, state) => {
            format!("{} ({})", implementation.label(), i18n::translate(state))
        }
    };
    parts.push(cron);
    let folders = reading.anacron_folders();
    if reading.anacron && !folders.is_empty() {
        parts.push(i18n::translate(&format!(
            "anacron runs {}",
            folders.join(", ")
        )));
    }
    parts.join(" · ")
}

/// A wall-clock time as `Wed 2026-12-02 03:00`.
fn wall(at: time::PrimitiveDateTime) -> String {
    let day = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
        [at.weekday().number_days_from_monday() as usize];
    format!(
        "{} {}-{:02}-{:02} {:02}:{:02}",
        i18n::translate(day),
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute()
    )
}

/// How far a moment is from the server's "now" when it was read.
fn relative(epoch: i64, now: i64) -> String {
    let seconds = epoch - now;
    let span = seconds.unsigned_abs();
    let amount = if span < 60 {
        i18n::translate("less than a minute")
    } else if span < 3600 {
        i18n::translate(&format!("{} min", span / 60))
    } else if span < 86_400 * 2 {
        i18n::translate(&format!("{} h", span / 3600))
    } else {
        i18n::translate(&format!("{} days", span / 86_400))
    };
    if seconds >= 0 {
        i18n::translate(&format!("in {amount}"))
    } else {
        i18n::translate(&format!("{amount} ago"))
    }
}

fn timer_schedule(timer: &Timer) -> String {
    let mut parts: Vec<String> = timer.calendar.clone();
    parts.extend(timer.monotonic.iter().cloned());
    if parts.is_empty() {
        i18n::translate("no schedule")
    } else {
        parts.join(" · ")
    }
}

fn timer_next(timer: &Timer, now: i64) -> String {
    match &timer.next {
        Some(next) => match next.epoch {
            Some(epoch) => format!("{} · {}", relative(epoch, now), next.text),
            None => next.text.clone(),
        },
        None if timer.active != "active" => i18n::translate("not running"),
        None => i18n::translate("not scheduled"),
    }
}

/// The last run, and whether it failed.
fn timer_last(timer: &Timer, now: i64) -> (String, bool) {
    let Some(last) = &timer.last else {
        return (i18n::translate("never ran"), false);
    };
    let when = match last.epoch {
        Some(epoch) => relative(epoch, now),
        None => last.text.clone(),
    };
    let Some(run) = &timer.run else {
        return (when, false);
    };
    if run.active == "activating" || run.active == "active" && run.sub == "running" {
        return (i18n::translate(&format!("{when} · running")), false);
    }
    let failed = !run.result.is_empty() && run.result != "success";
    let result = match (failed, run.status) {
        (false, _) => i18n::translate("succeeded"),
        (true, Some(status)) if status != 0 => {
            i18n::translate(&format!("failed ({}, exit {status})", run.result))
        }
        (true, _) => i18n::translate(&format!("failed ({})", run.result)),
    };
    (format!("{when} · {result}"), failed)
}

fn source_title(crontab: &Crontab, user: &str) -> String {
    match crontab.source {
        Source::Own => i18n::translate(&format!("Your crontab ({user})")),
        Source::System => "/etc/crontab".into(),
        Source::CronD => crontab.path.clone(),
        Source::Spool => i18n::translate(&format!("{}'s crontab", crontab.owner)),
    }
}

fn status_text(crontab: &Crontab) -> String {
    i18n::translate(match (crontab.source, crontab.status.as_str()) {
        (Source::Own, "missing") => "You have no crontab.",
        (_, "missing") => "This file does not exist.",
        (_, "permission") => "This account can't read this file.",
        (_, "large") => "This file is larger than 64 KiB.",
        (_, "unavailable") => "crontab -l didn't answer.",
        _ if crontab.ignored => {
            "Debian cron skips this file: its name has characters other than letters, digits, _ and -."
        }
        _ => return String::new(),
    })
}

/// A job's next runs on its wall clock, and the zone they are in.
fn job_runs(reading: &Reading, job: &Job) -> String {
    let Schedule::Fields(fields) = &job.schedule else {
        return i18n::translate("Runs when the server starts");
    };
    let Some(now) = reading.now_for(job) else {
        return i18n::translate(&format!("The server's clock in {} is unknown", job.zone));
    };
    let runs = scheduled_jobs::next_runs(fields, now, 3);
    if runs.is_empty() {
        return i18n::translate("Never runs: no such date comes");
    }
    let zone = if job.zone.is_empty() {
        reading.clock.zone_label()
    } else {
        job.zone.clone()
    };
    let times: Vec<String> = runs.into_iter().map(wall).collect();
    i18n::translate(&format!("Next: {} ({zone})", times.join(", ")))
}

/// The plain-words schedule, translated piece by piece where it can be.
fn job_words(job: &Job) -> String {
    i18n::translate(&scheduled_jobs::describe(&job.schedule))
}

fn periodic_note(periodic: &Periodic) -> String {
    i18n::translate(match (periodic.executable, periodic.runs) {
        (_, true) => "",
        (false, _) => "not run: not executable",
        (true, false) => {
            "not run: run-parts skips names with other characters than letters, digits, _ and -"
        }
    })
}

impl Ui {
    pub(crate) fn schedule_enter(&self) {
        if self.state.with(|s| {
            navigation::workspace_visible(s)
                && s.workspace_page == WorkspacePage::Schedule
                && s.schedule.reading.is_none()
                && s.schedule.pending.is_none()
                && s.schedule.error.is_empty()
                && ready(s)
        }) {
            self.schedule_refresh();
        }
    }

    fn schedule_refresh(&self) {
        if !self
            .state
            .with(|s| ready(s) && s.schedule.pending.is_none())
        {
            return;
        }
        let serial = self.send(Action::ServerApps(AppAction::ScheduleRead));
        self.state.revise(|s| {
            s.schedule.pending = Some(serial);
            s.schedule.error.clear();
        });
    }

    fn schedule_spool(&self) {
        let request = self.state.revise(|s| {
            if !ready(s) || s.schedule.spool_pending.is_some() {
                return None;
            }
            let implementation = reading(s)?.implementation;
            let password = std::mem::take(&mut s.schedule.password);
            if !administrator::password_valid(&password) {
                s.schedule.spool_error = i18n::translate("Invalid administrator password");
                return None;
            }
            s.schedule.cancel.store(true, Ordering::Release);
            s.schedule.cancel = Arc::new(AtomicBool::new(false));
            s.schedule.spool_error.clear();
            Some((password, implementation, s.schedule.cancel.clone()))
        });
        let Some((sudo, implementation, cancel)) = request else {
            return;
        };
        let serial = self.send(Action::ServerApps(AppAction::ScheduleSpool {
            sudo,
            implementation,
            cancel,
        }));
        self.state
            .revise(|s| s.schedule.spool_pending = Some(serial));
    }
}

pub(crate) fn event(
    ui: &Ui,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> Option<std::result::Result<Reply, String>> {
    let (read, spool) = ui.state.with(|s| {
        (
            s.schedule.pending == Some(serial),
            s.schedule.spool_pending == Some(serial),
        )
    });
    if read {
        ui.state.revise(|s| {
            s.schedule.pending = None;
            match result {
                Ok(Reply::Schedule(reading)) => s.schedule.reading = Some(Rc::new(reading)),
                Err(error) => s.schedule.error = i18n::translate(&error),
                Ok(_) => s.schedule.error = "Invalid schedule response".into(),
            }
        });
        return None;
    }
    if spool {
        ui.state.revise(|s| {
            s.schedule.spool_pending = None;
            match result {
                Ok(Reply::ScheduleSpool(spool)) => {
                    match &spool.access {
                        Access::Granted => {}
                        Access::PasswordRequired { error } => {
                            s.schedule.needs_password = true;
                            if !error.is_empty() {
                                s.schedule.spool_error = i18n::translate(error);
                            }
                        }
                        Access::Unavailable(message) => {
                            s.schedule.spool_error = i18n::translate(message)
                        }
                    }
                    // A refusal replaces an earlier reading, so the password
                    // field shows again.
                    s.schedule.spool = Some(Rc::new(spool));
                }
                Err(error) => s.schedule.spool_error = i18n::translate(&error),
                Ok(_) => s.schedule.spool_error = "Invalid crontab response".into(),
            }
        });
        return None;
    }
    Some(result)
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
        .selectable(true)
        .content(state.map(message))
}

/// The timers shown, with the server's "now" of the reading, which their
/// relative times depend on.
fn timers(s: &State) -> Vec<(Timer, i64)> {
    reading(s)
        .map(|r| {
            r.timers
                .iter()
                .filter(|t| matches(s, &[&t.id, &t.description, &t.unit]))
                .map(|t| (t.clone(), r.clock.epoch))
                .collect()
        })
        .unwrap_or_default()
}

fn timer_list(ui: Ui) -> impl Widget {
    let state = ui.state;
    col().class("nginx-section").fill((
        notice(state, "hint", |s| {
            if reading(s).is_some_and(|r| r.user_timers_unavailable) {
                i18n::translate(
                    "This account's systemd user manager didn't answer, so only system timers are listed.",
                )
            } else {
                String::new()
            }
        }),
        when(
            state.map(|s| reading(s).is_some() && timers(s).is_empty()),
            || text().class("subtle").content(i18n::bind("No timers.")),
        ),
        col().class("nginx-sites").fill(
            each(state.map(timers))
                // Every field shown is in the key, so a new reading rebuilds
                // the row instead of leaving old times and results.
                .key(|(t, now)| format!("{now}:{t:?}"))
                .children(move |item| {
                    let (timer, now) = item.value.get();
                    let (last, failed) = timer_last(&timer, now);
                    let logs = ui.clone();
                    let unit = timer.unit.clone();
                    let title = if timer.user {
                        format!("{} · {}", timer.id, i18n::translate("user"))
                    } else {
                        timer.id.clone()
                    };
                    row().class("nginx-site-row schedule-row").fill((
                        col().class("schedule-main").fill((
                            text().class("schedule-title").selectable(true).content(title),
                            text()
                                .class(if timer.description.is_empty() {
                                    "hidden"
                                } else {
                                    "subtle"
                                })
                                .content(timer.description.clone()),
                            text()
                                .class("schedule-detail")
                                .selectable(true)
                                .content(format!(
                                    "{} → {}",
                                    timer_schedule(&timer),
                                    timer.unit
                                )),
                            text().class("schedule-detail").content(i18n::translate(&format!(
                                "Next: {}",
                                timer_next(&timer, now)
                            ))),
                            text()
                                .class(if failed {
                                    "schedule-detail schedule-failed"
                                } else {
                                    "schedule-detail"
                                })
                                .content(i18n::translate(&format!("Last: {last}"))),
                        )),
                        sapid::button()
                            .class(if timer.user || unit.is_empty() {
                                "hidden"
                            } else {
                                "button"
                            })
                            .label(i18n::bind("Logs"))
                            .on_press(move || logs.open_unit_logs(&unit)),
                    ))
                }),
        ),
    ))
}

/// The crontabs shown, with the filter and the reading's "now", which the
/// cards depend on.
fn crontabs(s: &State) -> Vec<(Crontab, String, i64)> {
    let mut out: Vec<Crontab> = reading(s).map(|r| r.crontabs.clone()).unwrap_or_default();
    if let Some(spool) = &s.schedule.spool {
        out.extend(spool.crontabs.iter().cloned());
    }
    let epoch = reading(s).map_or(0, |r| r.clock.epoch);
    out.into_iter()
        .map(|c| (c, s.schedule.filter.clone(), epoch))
        .collect()
}

fn crontab_card(ui: Ui, crontab: Crontab) -> impl Widget {
    let state = ui.state;
    let (user, now_reading) = state.with(|s| {
        // Other users' crontabs bring the zones of their own CRON_TZ lines.
        let reading = reading(s).map(|r| {
            let mut merged = r.as_ref().clone();
            if crontab.source == Source::Spool
                && let Some(spool) = &s.schedule.spool
            {
                merged.zones.extend(spool.zones.clone());
            }
            Rc::new(merged)
        });
        (
            reading.as_ref().map(|r| r.user.clone()).unwrap_or_default(),
            reading,
        )
    });
    let filtered: Vec<Line> = crontab
        .lines
        .iter()
        .filter(|line| {
            state.with(|s| match line {
                Line::Job(job) => matches(s, &[&job.command, &job.user]),
                Line::Variable { name, value, .. } => matches(s, &[name, value]),
                Line::Unparsed { text, .. } => matches(s, &[text]),
            })
        })
        .cloned()
        .collect();
    let status = status_text(&crontab);
    let empty = crontab.status == "ok" && crontab.lines.is_empty();
    col().class("nginx-section").fill((
        text()
            .class("section-title")
            .selectable(true)
            .content(source_title(&crontab, &user)),
        text()
            .class(if status.is_empty() { "hidden" } else { "hint" })
            .content(status),
        text()
            .class(if empty { "subtle" } else { "hidden" })
            .content(i18n::translate("No jobs.")),
        col().class("nginx-sites").fill(
            filtered
                .into_iter()
                .map(|line| {
                    let reading = now_reading.clone();
                    match line {
                        Line::Job(job) => {
                            let who = if job.user.is_empty() {
                                String::new()
                            } else {
                                i18n::translate(&format!("as {}", job.user))
                            };
                            let runs = reading.map(|r| job_runs(&r, &job)).unwrap_or_default();
                            let raw = match &job.schedule {
                                Schedule::Reboot => "@reboot".to_owned(),
                                Schedule::Fields(fields) => fields.text.clone(),
                            };
                            col().class("nginx-site-row schedule-job").fill((
                                text().class("schedule-title").content(job_words(&job)),
                                text()
                                    .class("schedule-command")
                                    .selectable(true)
                                    .content(job.command.clone()),
                                text().class("schedule-detail").selectable(true).content(
                                    [raw, who]
                                        .into_iter()
                                        .filter(|p| !p.is_empty())
                                        .collect::<Vec<_>>()
                                        .join(" · "),
                                ),
                                text().class("schedule-detail").content(runs),
                            ))
                        }
                        Line::Variable { name, value, .. } => {
                            col().class("schedule-variable").fill((
                                text()
                                    .class("schedule-detail")
                                    .selectable(true)
                                    .content(format!("{name}={value}")),
                                text().class("hidden").content(String::new()),
                                text().class("hidden").content(String::new()),
                                text().class("hidden").content(String::new()),
                            ))
                        }
                        Line::Unparsed {
                            line,
                            text: raw,
                            reason,
                        } => col().class("nginx-site-row schedule-job").fill((
                            text()
                                .class("schedule-title schedule-failed")
                                .content(i18n::translate(&format!("Line {line}: not read"))),
                            text()
                                .class("schedule-command")
                                .selectable(true)
                                .content(raw),
                            text().class("schedule-detail").content(reason),
                            text().class("hidden").content(String::new()),
                        )),
                    }
                })
                .collect::<Vec<_>>(),
        ),
    ))
}

fn periodic_list(ui: Ui) -> impl Widget {
    let state = ui.state;
    let entries = |s: &State| -> Vec<Periodic> {
        reading(s)
            .map(|r| {
                r.periodic
                    .iter()
                    .filter(|p| matches(s, &[&p.name, &p.period]))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    when(state.map(move |s| !entries(s).is_empty()), move || {
        col().class("nginx-section").fill((
            text()
                .class("section-title")
                .content(i18n::bind("Periodic folders")),
            text().class("hint").content(state.map(|s| {
                let Some(reading) = reading(s) else {
                    return String::new();
                };
                let folders = reading.anacron_folders();
                if reading.anacron && !folders.is_empty() {
                    i18n::translate(&format!(
                        "/etc/cron.hourly, daily, weekly and monthly run their scripts in name order. anacron runs {}, so those still run after the server was off at the usual time.",
                        folders.join(", ")
                    ))
                } else {
                    i18n::translate(
                        "/etc/cron.hourly, daily, weekly and monthly run their scripts in name order, from /etc/crontab.",
                    )
                }
            })),
            col().class("nginx-sites").fill(
                each(state.map(entries))
                    .key(|p| format!("{}/{}/{}", p.period, p.name, p.runs))
                    .children(|item| {
                        let periodic = item.value.get();
                        let note = periodic_note(&periodic);
                        row().class("nginx-site-row").fill((
                            text()
                                .class("nginx-site-name")
                                .selectable(true)
                                .content(format!("/etc/cron.{}/{}", periodic.period, periodic.name)),
                            text()
                                .class(if note.is_empty() {
                                    "hidden"
                                } else {
                                    "subtle schedule-failed"
                                })
                                .content(note),
                        ))
                    }),
            ),
        ))
    })
}

fn spool_card(ui: Ui) -> impl Widget {
    let state = ui.state;
    let unlock = ui.clone();
    let unlock_enter = ui.clone();
    let read = ui.clone();
    col().class("nginx-section").fill((
        text()
            .class("section-title")
            .content(i18n::bind("Other users' crontabs")),
        text().class("hint").content(i18n::bind(
            "Other users' crontabs are readable only by root. Arcnix reads them with sudo when you ask; the password is sent on standard input for this request only and never saved.",
        )),
        notice(state, "nginx-error", |s| s.schedule.spool_error.clone()),
        when(
            state.map(|s| s.schedule.needs_password && s.schedule.spool.as_ref().is_none_or(|p| p.access != Access::Granted)),
            move || {
                let unlock = unlock.clone();
                let unlock_enter = unlock_enter.clone();
                row().class("redis-auth-fields").fill((
                    col().class("field").fill((
                        text()
                            .class("field-label")
                            .content(i18n::bind("Administrator password")),
                        input()
                            .purpose(Purpose::Password)
                            .name(i18n::bind("Administrator password"))
                            .value(state.map(|s| s.schedule.password.to_string()))
                            .on(value_changed, move |event| {
                                if let Event::ValueChanged { value, .. } = event {
                                    state.revise(|s| s.schedule.password = Zeroizing::new(value));
                                }
                            })
                            .on(commit, move |_| unlock_enter.schedule_spool()),
                    )),
                    sapid::button()
                        .class("button primary redis-auth-submit")
                        .label(i18n::bind("Unlock"))
                        .enabled(state.map(|s| {
                            ready(s)
                                && s.schedule.spool_pending.is_none()
                                && !s.schedule.password.is_empty()
                        }))
                        .on_press(move || unlock.schedule_spool()),
                ))
            },
        ),
        sapid::button()
            .class(state.map(|s| {
                if s.schedule.needs_password
                    && s.schedule.spool.as_ref().is_none_or(|p| p.access != Access::Granted)
                {
                    "hidden"
                } else {
                    "button"
                }
                .to_owned()
            }))
            .label(i18n::bind(state.map(|s| {
                match (&s.schedule.spool_pending, &s.schedule.spool) {
                    (Some(_), _) => "Reading…",
                    (None, Some(spool)) if spool.access == Access::Granted => "Read again",
                    _ => "Read other users' crontabs…",
                }
                .to_owned()
            })))
            .enabled(state.map(|s| ready(s) && s.schedule.spool_pending.is_none() && reading(s).is_some()))
            .on_press(move || read.schedule_spool()),
        when(
            state.map(|s| {
                s.schedule
                    .spool
                    .as_ref()
                    .is_some_and(|p| p.access == Access::Granted && p.crontabs.is_empty())
            }),
            || {
                text()
                    .class("subtle")
                    .content(i18n::bind("No other user has a crontab."))
            },
        ),
    ))
}

fn cron_view(ui: Ui) -> impl Widget {
    let state = ui.state;
    let cards = ui.clone();
    col().class("schedule-cron").fill((
        col().class("schedule-cards").fill(
            each(state.map(crontabs))
                .key(|(c, filter, now)| format!("{now}:{filter}:{c:?}"))
                .children(move |item| crontab_card(cards.clone(), item.value.get().0)),
        ),
        periodic_list(ui.clone()),
        spool_card(ui),
    ))
}

pub(crate) fn page(ui: Ui) -> impl Widget {
    let state = ui.state;
    let refresh = ui.clone();
    let segment = |label: &'static str, view: View| {
        sapid::button()
            .class("nginx-segment")
            .label(i18n::bind(label))
            .pressed(state.map(move |s| s.schedule.view == view))
            .on_press(move || state.revise(|s| s.schedule.view = view))
    };
    col().class("nginx-main schedule-page").fill((
        col().class("nginx-header").fill((
            row().class("nginx-title-row").fill((
                text()
                    .class("nginx-title")
                    .content(i18n::bind("Scheduled jobs")),
                icon_action("Refresh scheduled jobs", Icon::Refresh)
                    .class("icon-button")
                    .enabled(state.map(|s| ready(s) && s.schedule.pending.is_none()))
                    .on_press(move || refresh.schedule_refresh()),
            )),
            text()
                .class("nginx-details subtle")
                .content(state.map(summary)),
            text().class("hint").content(i18n::bind(
                "Arcnix only reads what the server schedules; the server keeps running it.",
            )),
            row().class("nginx-actions").fill((
                row()
                    .class("nginx-segments")
                    .fill((segment("Timers", View::Timers), segment("Cron", View::Cron))),
                input()
                    .class("schedule-filter")
                    .name(i18n::bind("Filter"))
                    .value(state.map(|s| s.schedule.filter.clone()))
                    .on(value_changed, move |event| {
                        if let Event::ValueChanged { value, .. } = event {
                            state.revise(|s| s.schedule.filter = value);
                        }
                    }),
            )),
        )),
        notice(state, "nginx-error", |s| s.schedule.error.clone()),
        when(
            state.map(|s| s.schedule.reading.is_none() && s.schedule.pending.is_some()),
            || text().class("subtle").content(i18n::bind("Loading…")),
        ),
        when(
            state.map(|s| reading(s).is_some() && s.schedule.view == View::Timers),
            {
                let ui = ui.clone();
                move || timer_list(ui.clone())
            },
        ),
        when(
            state.map(|s| reading(s).is_some() && s.schedule.view == View::Cron),
            move || cron_view(ui.clone()),
        ),
    ))
}

#[cfg(test)]
mod tests {
    use arcnix_core::scheduled_jobs::{Run, Stamp};

    use super::*;

    #[test]
    fn describes_timer_runs() {
        let mut timer = Timer {
            id: "backup.timer".into(),
            unit: "backup.service".into(),
            calendar: vec!["*-*-* 03:00:00".into()],
            active: "active".into(),
            next: Some(Stamp {
                text: "Wed 2026-12-02 03:00:00 UTC".into(),
                epoch: Some(1_000 + 7_200),
            }),
            last: Some(Stamp {
                text: "Tue 2026-12-01 03:00:00 UTC".into(),
                epoch: Some(1_000 - 600),
            }),
            run: Some(Run {
                result: "exit-code".into(),
                status: Some(2),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            timer_next(&timer, 1_000),
            "in 2 h · Wed 2026-12-02 03:00:00 UTC"
        );
        assert_eq!(
            timer_last(&timer, 1_000),
            ("10 min ago · failed (exit-code, exit 2)".into(), true)
        );
        timer.run.as_mut().unwrap().result = "success".into();
        assert_eq!(
            timer_last(&timer, 1_000),
            ("10 min ago · succeeded".into(), false)
        );
        timer.last = None;
        assert_eq!(timer_last(&timer, 1_000).0, "never ran");
        assert_eq!(timer_schedule(&timer), "*-*-* 03:00:00");
    }

    #[test]
    fn shows_next_runs_in_the_job_zone() {
        let text = "0 3 * * * a\nCRON_TZ=Asia/Tokyo\n0 9 * * * b\n";
        let lines = scheduled_jobs::parse_crontab(
            text,
            Source::Own,
            scheduled_jobs::Implementation::Cronie,
        );
        let date = time::Date::from_calendar_date(2026, time::Month::December, 1).unwrap();
        let mut reading = Reading::default();
        reading.clock.zone = "Europe/Berlin".into();
        reading.clock.local = Some(time::PrimitiveDateTime::new(date, time::Time::MIDNIGHT));
        reading.zones.insert(
            "Asia/Tokyo".into(),
            time::PrimitiveDateTime::new(date, time::Time::from_hms(8, 0, 0).unwrap()),
        );
        let jobs: Vec<&Job> = lines
            .iter()
            .filter_map(|l| match l {
                Line::Job(j) => Some(j),
                _ => None,
            })
            .collect();
        assert_eq!(
            job_runs(&reading, jobs[0]),
            "Next: Tue 2026-12-01 03:00, Wed 2026-12-02 03:00, Thu 2026-12-03 03:00 (Europe/Berlin)"
        );
        assert!(job_runs(&reading, jobs[1]).starts_with("Next: Tue 2026-12-01 09:00"));
        assert!(job_runs(&reading, jobs[1]).ends_with("(Asia/Tokyo)"));
    }

    #[test]
    fn translates_schedule_words() {
        use arcnix_core::Language::SimplifiedChinese;
        let zh = |text: &str| crate::i18n::translate_for(text, SimplifiedChinese);
        assert_eq!(zh("At 03:00 every day"), "每天 03:00");
        assert_eq!(zh("Every 5 minutes every day"), "每天每 5 分钟");
        assert_eq!(zh("At 00:00 on day 1 of the month"), "每月 1 日 00:00");
        assert_eq!(
            zh("Next: Wed 2026-12-02 03:00 (Europe/Berlin)"),
            "下次：Wed 2026-12-02 03:00（Europe/Berlin）"
        );
        assert_eq!(zh(&format!("in {}", zh("2 h"))), "2 小时后");
    }
}
