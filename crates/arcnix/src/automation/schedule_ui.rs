//! The Scheduled jobs app: what the server itself schedules.
//!
//! systemd timers with their next and last run, and cron: the account's
//! crontab, `/etc/crontab`, `/etc/cron.d`, the periodic folders and, when
//! asked for through sudo, other users' crontabs. Schedules are shown in
//! plain words with their next runs on the server's wall clock and zone.
//!
//! Two places can be changed, and nothing else: jobs in the account's own
//! crontab, one line at a time, and the timers Arcnix creates.
use std::rc::Rc;

use arcnix_core::automation::administrator::{self, Access};
use arcnix_core::automation::schedule_changes::{
    self, Calendar, Change, CrontabEdit, Definition, Scope, TimerAction,
};
use arcnix_core::automation::scheduled_jobs::{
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

/// What the change dialog shows.
#[derive(Clone)]
enum Form {
    /// A job in the account's crontab: a new one, or the one on `line`.
    Job {
        line: Option<usize>,
        schedule: String,
        command: String,
        /// The crontab the line number belongs to, as read when the form
        /// opened; the save goes through only if the server still has it.
        base: Option<(scheduled_jobs::OwnCrontab, scheduled_jobs::Implementation)>,
    },
    /// A new Arcnix timer; `delay` is the random delay as typed.
    Timer {
        definition: Definition,
        delay: String,
    },
    /// A change to confirm, or to send again with the sudo password.
    Confirm {
        change: Change,
        message: String,
        action: &'static str,
        done: String,
    },
}

/// A change on its way: what to say when it succeeds, and the form to show
/// again if sudo asks for a password.
#[derive(Clone)]
struct Sent {
    serial: u64,
    change: Change,
    done: String,
    form: Option<Form>,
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
    change: Option<Sent>,
    change_cancel: Arc<AtomicBool>,
    info: String,
    form: Option<Form>,
    /// sudo asked for a password for a timer change this session.
    needs_change_password: bool,
    change_password: Zeroizing<String>,
    /// The last check, and the expression it checked; shown only while the
    /// form still has that expression.
    calendar: Option<(String, std::result::Result<Calendar, String>)>,
    /// A check on its way, and the expression it checks.
    calendar_pending: Option<(u64, String)>,
}

impl ScheduleState {
    pub(crate) fn reset(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.change_cancel.store(true, Ordering::Release);
        *self = Self::default();
    }
}

/// Forgets the form and its password when its dialog closes.
pub(crate) fn dismiss(s: &mut State) {
    if s.dialog == Some(Dialog::ScheduleChange) {
        s.schedule.form = None;
        s.schedule.change_password = Zeroizing::default();
        s.schedule.calendar = None;
    }
}

/// Whether the script in the run dialog can become a timer on the connected
/// server: a plain script, not one of the reviewed task types.
pub(crate) fn schedulable(s: &State) -> bool {
    ready(s)
        && s.scripts.template.as_ref().is_some_and(|t| {
            t.drill.is_none()
                && t.installation.is_none()
                && t.recovery.is_none()
                && t.cleanup.is_none()
                && t.audit_cleanup.is_none()
                && t.service.is_none()
                && t.configuration.is_none()
                && t.backup.is_none()
                && t.package_action.is_none()
        })
}

/// Whether a change can be started now.
fn editable(s: &State) -> bool {
    ready(s) && s.schedule.change.is_none() && s.schedule.pending.is_none()
}

/// The account's crontab, when it can be edited, with the cron in use.
fn own(s: &State) -> Option<(scheduled_jobs::OwnCrontab, scheduled_jobs::Implementation)> {
    let reading = reading(s)?;
    Some((reading.own.clone()?, reading.implementation))
}

fn raw_schedule(job: &Job) -> String {
    match &job.schedule {
        Schedule::Reboot => "@reboot".to_owned(),
        Schedule::Fields(fields) => fields.text.clone(),
    }
}

/// The SSH account of the connected server.
fn account(s: &State) -> String {
    reading(s)
        .map(|r| r.user.clone())
        .filter(|u| !u.is_empty())
        .or_else(|| {
            s.config
                .servers
                .iter()
                .find(|p| Some(&p.id) == s.selected.as_ref())
                .map(|p| p.username.clone())
        })
        .unwrap_or_default()
}

/// The schedule as words and its next runs, or why cron wouldn't read it.
fn job_preview(s: &State, schedule: &str) -> (String, bool) {
    match scheduled_jobs::parse_schedule(schedule) {
        Err(error) => (i18n::translate(&format!("{error:#}")), true),
        Ok(schedule) => {
            let words = i18n::translate(&scheduled_jobs::describe(&schedule));
            let job = Job {
                line: 0,
                disabled: false,
                schedule,
                user: String::new(),
                command: String::new(),
                zone: String::new(),
            };
            let runs = reading(s).map(|r| job_runs(r, &job)).unwrap_or_default();
            (format!("{words}\n{runs}"), false)
        }
    }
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

    /// Sends a change. `form` comes back if sudo asks for a password.
    fn schedule_send(&self, change: Change, done: String, form: Option<Form>) {
        let request = self.state.revise(|s| {
            if !editable(s) {
                return None;
            }
            let password = std::mem::take(&mut s.schedule.change_password);
            if !administrator::password_valid(&password) {
                s.schedule.error = i18n::translate("Invalid administrator password");
                return None;
            }
            s.schedule.change_cancel.store(true, Ordering::Release);
            s.schedule.change_cancel = Arc::new(AtomicBool::new(false));
            s.schedule.error.clear();
            s.schedule.info.clear();
            Some((password, s.schedule.change_cancel.clone()))
        });
        let Some((sudo, cancel)) = request else {
            return;
        };
        let serial = self.send(Action::ServerApps(AppAction::ScheduleChange {
            change: change.clone(),
            sudo,
            cancel,
        }));
        self.state.revise(|s| {
            s.schedule.change = Some(Sent {
                serial,
                change,
                done,
                form,
            })
        });
    }

    fn schedule_show(&self, form: Form) {
        let opened = self.state.revise(|s| {
            // A reading may be on its way, as when a saved script opens the
            // window; the form can be filled in meanwhile.
            if !ready(s) || s.schedule.change.is_some() || s.dialog.is_some() {
                return false;
            }
            s.schedule.form = Some(form);
            s.schedule.calendar = None;
            s.dialog_error.clear();
            true
        });
        if opened {
            self.open_dialog(Dialog::ScheduleChange);
        }
    }

    fn schedule_open_job(&self, job: Option<Job>) {
        let base = self.state.with(own);
        self.schedule_show(Form::Job {
            base,
            line: job.as_ref().map(|j| j.line),
            schedule: job
                .as_ref()
                .map_or_else(|| "0 3 * * *".to_owned(), raw_schedule),
            command: job.map(|j| j.command).unwrap_or_default(),
        });
    }

    /// Pauses, resumes or deletes a job of the account's crontab.
    fn schedule_crontab(&self, job: &Job, edit: CrontabEdit) {
        let Some((base, implementation)) = self.state.with(own) else {
            return;
        };
        let command = job.command.clone();
        let (done, confirm) = match edit {
            CrontabEdit::Disable { .. } => (format!("Paused {command}"), false),
            CrontabEdit::Enable { .. } => (format!("Resumed {command}"), false),
            _ => (format!("Deleted {command}"), true),
        };
        let change = Change::Crontab {
            base,
            edit,
            implementation,
        };
        if confirm {
            self.schedule_show(Form::Confirm {
                change,
                message: format!(
                    "{}\n{} {command}",
                    i18n::translate("Delete this job from your crontab?"),
                    raw_schedule(job)
                ),
                action: "Delete",
                done: i18n::translate(&done),
            });
        } else {
            self.schedule_send(change, i18n::translate(&done), None);
        }
    }

    /// Opens the form for a new timer, filled in from a saved script when
    /// one is given: its rendered text, run as root if it needs
    /// administrator rights.
    pub(crate) fn schedule_open_timer(&self, script: Option<(String, String, bool)>) {
        let user = self.state.with(account);
        let mut definition = Definition {
            scope: Scope::System,
            user,
            calendar: "daily".into(),
            persistent: true,
            ..Default::default()
        };
        if let Some((name, text, administrator)) = script {
            definition.name = schedule_changes::suggest_name(&name);
            // At most 120 bytes, cut on a character boundary.
            let mut end = name.len().min(120);
            while !name.is_char_boundary(end) {
                end -= 1;
            }
            definition.description = name[..end].to_owned();
            definition.script = text;
            if administrator {
                definition.user = "root".into();
            }
        }
        self.schedule_show(Form::Timer {
            definition,
            delay: "0".into(),
        });
    }

    /// "Run on a schedule" for the script in the run dialog: its text with
    /// the parameters as filled in, fixed at creation, as a new timer on the
    /// connected server.
    pub(crate) fn schedule_saved_script(&self) {
        let script = self.state.with(|s| {
            if !schedulable(s) {
                return None;
            }
            let template = s.scripts.template.as_ref()?;
            Some(
                template
                    .render(&s.scripts.values)
                    .map(|snippet| (snippet.name, snippet.command, snippet.administrator)),
            )
        });
        match script {
            None => {}
            Some(Err(error)) => {
                self.state
                    .revise(|s| s.dialog_error = i18n::translate(&format!("{error:#}")));
            }
            Some(Ok(script)) => {
                self.close_dialog();
                self.state.revise(|s| {
                    navigation::change_page(s, navigation::Page::Servers, "schedule-script")
                });
                self.open_desktop_app(WorkspacePage::Schedule);
                self.schedule_open_timer(Some(script));
            }
        }
    }

    fn schedule_check_calendar(&self) {
        let calendar = self.state.revise(|s| {
            if !ready(s) || s.schedule.calendar_pending.is_some() {
                return None;
            }
            match &s.schedule.form {
                Some(Form::Timer { definition, .. }) => Some(definition.calendar.clone()),
                _ => None,
            }
        });
        if let Some(calendar) = calendar {
            let serial = self.send(Action::ServerApps(AppAction::ScheduleCalendar(
                calendar.clone(),
            )));
            self.state.revise(|s| {
                s.schedule.calendar_pending = Some((serial, calendar));
                s.schedule.calendar = None;
            });
        }
    }

    fn schedule_timer(&self, timer: &Timer, action: TimerAction) {
        let Some(name) = timer.arcnix_name() else {
            return;
        };
        let scope = if timer.user {
            Scope::User
        } else {
            Scope::System
        };
        let change = Change::Timer {
            scope,
            name: name.to_owned(),
            action,
        };
        let id = timer.id.clone();
        match action {
            TimerAction::Delete => self.schedule_show(Form::Confirm {
                change,
                message: i18n::translate(&format!(
                    "Delete {id}? Arcnix stops it and removes the timer, its service and its script."
                )),
                action: "Delete",
                done: i18n::translate(&format!("Deleted {id}")),
            }),
            TimerAction::Run => {
                self.schedule_send(change, i18n::translate(&format!("Started {id}")), None)
            }
            TimerAction::Enable => {
                self.schedule_send(change, i18n::translate(&format!("Enabled {id}")), None)
            }
            TimerAction::Disable => {
                self.schedule_send(change, i18n::translate(&format!("Disabled {id}")), None)
            }
        }
    }

    /// The dialog's main button.
    fn schedule_submit(&self) {
        let request = self.state.revise(|s| {
            if !editable(s) {
                return None;
            }
            let form = s.schedule.form.clone()?;
            let result: anyhow::Result<(Change, String)> = match &form {
                Form::Job {
                    line,
                    schedule,
                    command,
                    base,
                } => (|| {
                    let (base, implementation) = base
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("Arcnix can't edit this crontab"))?;
                    let edit = match line {
                        None => CrontabEdit::Add {
                            schedule: schedule.clone(),
                            command: command.clone(),
                        },
                        Some(line) => CrontabEdit::Replace {
                            line: *line,
                            schedule: schedule.clone(),
                            command: command.clone(),
                        },
                    };
                    // Show a mistake here instead of after the round trip.
                    schedule_changes::apply(&base.text, &edit, implementation)?;
                    let done = if line.is_some() {
                        "Saved the job"
                    } else {
                        "Added the job"
                    };
                    Ok((
                        Change::Crontab {
                            base,
                            edit,
                            implementation,
                        },
                        i18n::translate(done),
                    ))
                })(),
                Form::Timer { definition, delay } => (|| {
                    let mut definition = definition.clone();
                    definition.delay_seconds = delay
                        .trim()
                        .parse()
                        .map_err(|_| anyhow::anyhow!("Enter the random delay in seconds"))?;
                    definition.validate()?;
                    let id = schedule_changes::timer_id(&definition.name);
                    Ok((
                        Change::Create(definition),
                        i18n::translate(&format!("Created {id}")),
                    ))
                })(),
                Form::Confirm { change, done, .. } => Ok((change.clone(), done.clone())),
            };
            match result {
                Ok((change, done)) => {
                    if change.administrator()
                        && !administrator::password_valid(&s.schedule.change_password)
                    {
                        s.dialog_error = i18n::translate("Invalid administrator password");
                        return None;
                    }
                    // The password leaves with the change; closing the
                    // dialog would clear it.
                    let password = std::mem::take(&mut s.schedule.change_password);
                    Some((change, done, form, password))
                }
                Err(error) => {
                    s.dialog_error = i18n::translate(&format!("{error:#}"));
                    None
                }
            }
        });
        if let Some((change, done, form, password)) = request {
            self.close_dialog();
            self.state.revise(|s| s.schedule.change_password = password);
            self.schedule_send(change, done, Some(form));
        }
    }
}

pub(crate) fn refresh_keeping_error(ui: &Ui) {
    // Reading again clears the error; keep the reason on screen.
    let error = ui.state.with(|s| s.schedule.error.clone());
    ui.schedule_refresh();
    ui.state.revise(|s| s.schedule.error = error);
}

pub(crate) enum FollowUp {
    None,
    ReopenDialog,
    RefreshKeepingError,
}

pub(crate) fn apply(
    session: &mut SessionMut<'_>,
    target: &session_routing::Target,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> std::result::Result<FollowUp, Box<std::result::Result<Reply, String>>> {
    if session
        .schedule
        .change
        .as_ref()
        .is_some_and(|c| c.serial == serial)
    {
        let Some(sent) = session.schedule.change.take() else {
            return Ok(FollowUp::None);
        };
        let (reopen, refresh) = match result {
            Ok(Reply::ScheduleChanged(access, reading)) => {
                let read_error = match reading {
                    Ok(reading) => {
                        session.schedule.reading = Some(Rc::new(reading));
                        None
                    }
                    Err(error) => Some(error),
                };
                // No refresh here: the read just failed, and a refresh
                // would block the password dialog until it ends.
                match access {
                    Access::Granted => {
                        session.schedule.info = sent.done;
                        if let Some(error) = read_error {
                            session.schedule.error = i18n::translate(&format!(
                                "The change was made, but reading the schedule again failed: {error}"
                            ));
                        }
                        (false, false)
                    }
                    Access::PasswordRequired { error } => {
                        session.schedule.needs_change_password = true;
                        session.schedule.form = Some(sent.form.unwrap_or(Form::Confirm {
                            change: sent.change,
                            message: i18n::translate("This change needs administrator rights."),
                            action: "Continue",
                            done: sent.done,
                        }));
                        *session.dialog_error = i18n::translate(if error.is_empty() {
                            "Enter the administrator password to continue."
                        } else {
                            &error
                        });
                        (true, false)
                    }
                    // Nothing ran, so the old list still holds.
                    Access::Unavailable(message) => {
                        session.schedule.error = i18n::translate(&message);
                        (false, false)
                    }
                }
            }
            // The crontab may have changed meanwhile: read it again.
            Err(error) => {
                session.schedule.error = i18n::translate(&error);
                (false, true)
            }
            Ok(_) => {
                session.schedule.error = i18n::translate("Invalid schedule response");
                (false, true)
            }
        };
        if *target == session_routing::Target::Parked {
            if reopen && session.dialog.is_none() {
                *session.dialog = Some(Dialog::ScheduleChange);
            }
            if refresh {
                session.schedule.reading = None;
            }
            return Ok(FollowUp::None);
        }
        if reopen && session.dialog.is_none() {
            return Ok(FollowUp::ReopenDialog);
        }
        if refresh {
            return Ok(FollowUp::RefreshKeepingError);
        }
        return Ok(FollowUp::None);
    }
    if session
        .schedule
        .calendar_pending
        .as_ref()
        .is_some_and(|(pending, _)| *pending == serial)
    {
        if let Some((_, checked)) = session.schedule.calendar_pending.take() {
            session.schedule.calendar = Some((
                checked,
                match result {
                    Ok(Reply::ScheduleCalendar(calendar)) => Ok(calendar),
                    Err(error) => Err(i18n::translate(&error)),
                    Ok(_) => Err(i18n::translate("Invalid schedule response")),
                },
            ));
        }
        return Ok(FollowUp::None);
    }
    if session.schedule.pending == Some(serial) {
        session.schedule.pending = None;
        match result {
            Ok(Reply::Schedule(reading)) => session.schedule.reading = Some(Rc::new(reading)),
            Err(error) => session.schedule.error = i18n::translate(&error),
            Ok(_) => session.schedule.error = "Invalid schedule response".into(),
        }
        return Ok(FollowUp::None);
    }
    if session.schedule.spool_pending == Some(serial) {
        session.schedule.spool_pending = None;
        match result {
            Ok(Reply::ScheduleSpool(spool)) => {
                match &spool.access {
                    Access::Granted => {}
                    Access::PasswordRequired { error } => {
                        session.schedule.needs_password = true;
                        if !error.is_empty() {
                            session.schedule.spool_error = i18n::translate(error);
                        }
                    }
                    Access::Unavailable(message) => {
                        session.schedule.spool_error = i18n::translate(message)
                    }
                }
                // A refusal replaces an earlier reading, so the password
                // field shows again.
                session.schedule.spool = Some(Rc::new(spool));
            }
            Err(error) => session.schedule.spool_error = i18n::translate(&error),
            Ok(_) => session.schedule.spool_error = "Invalid crontab response".into(),
        }
        return Ok(FollowUp::None);
    }
    match result {
        Ok(
            Reply::Schedule(_)
            | Reply::ScheduleSpool(_)
            | Reply::ScheduleCalendar(_)
            | Reply::ScheduleChanged(..),
        ) => Ok(FollowUp::None),
        other => Err(Box::new(other)),
    }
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

/// Run now, enable or disable, and delete, for a timer Arcnix created.
fn timer_actions(ui: Ui, timer: Timer) -> impl Widget {
    let state = ui.state;
    let arcnix = timer.arcnix_name().is_some();
    let enabled = timer.enabled == "enabled";
    let (run, toggle, delete) = (ui.clone(), ui.clone(), ui);
    let (run_timer, toggle_timer, delete_timer) = (timer.clone(), timer.clone(), timer);
    let button = move |label: &'static str, class: &'static str| {
        sapid::button()
            .class(if arcnix { class } else { "hidden" })
            .label(i18n::bind(label))
            .enabled(state.map(editable))
    };
    row()
        .class(if arcnix { "schedule-actions" } else { "hidden" })
        .fill((
            button("Run now", "button")
                .on_press(move || run.schedule_timer(&run_timer, TimerAction::Run)),
            button(if enabled { "Disable" } else { "Enable" }, "button").on_press(move || {
                toggle.schedule_timer(
                    &toggle_timer,
                    if enabled {
                        TimerAction::Disable
                    } else {
                        TimerAction::Enable
                    },
                )
            }),
            button("Delete", "button danger")
                .on_press(move || delete.schedule_timer(&delete_timer, TimerAction::Delete)),
        ))
}

fn timer_list(ui: Ui) -> impl Widget {
    let state = ui.state;
    let create = ui.clone();
    col().class("nginx-section").fill((
        row().class("schedule-toolbar").fill((
            text().class("hint").content(i18n::bind(
                "Arcnix can create timers of its own (arcnix-schedule-*) and run, disable or delete them. Other timers stay read-only.",
            )),
            sapid::button()
                .class("button primary")
                .label(i18n::bind("New timer…"))
                .enabled(state.map(editable))
                .on_press(move || create.schedule_open_timer(None)),
        )),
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
                    let mut title = timer.id.clone();
                    if timer.user {
                        title = format!("{title} · {}", i18n::translate("user"));
                    }
                    if timer.arcnix_name().is_some() {
                        title = format!("{title} · Arcnix");
                    }
                    let run_as = timer
                        .run
                        .as_ref()
                        .map(|r| r.user.clone())
                        .filter(|u| !u.is_empty())
                        .map(|u| format!(" · {}", i18n::translate(&format!("as {u}"))))
                        .unwrap_or_default();
                    let actions = timer_actions(ui.clone(), timer.clone());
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
                                    "{} → {}{run_as}",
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
                            actions,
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

/// Edit, pause or resume, and delete, for a job in the account's crontab.
/// Hidden for every other line.
fn job_actions(ui: Ui, job: Option<Job>) -> impl Widget {
    let state = ui.state;
    let shown = job.is_some();
    let disabled = job.as_ref().is_some_and(|j| j.disabled);
    let (edit, toggle, delete) = (ui.clone(), ui.clone(), ui);
    let (edit_job, toggle_job, delete_job) = (job.clone(), job.clone(), job);
    let button = move |label: &'static str, class: &'static str| {
        sapid::button()
            .class(if shown { class } else { "hidden" })
            .label(i18n::bind(label))
            .enabled(state.map(|s| editable(s) && own(s).is_some()))
    };
    row()
        .class(if shown { "schedule-actions" } else { "hidden" })
        .fill((
            button("Edit…", "button").on_press(move || edit.schedule_open_job(edit_job.clone())),
            button(if disabled { "Resume" } else { "Pause" }, "button").on_press(move || {
                if let Some(job) = &toggle_job {
                    let line = job.line;
                    toggle.schedule_crontab(
                        job,
                        if job.disabled {
                            CrontabEdit::Enable { line }
                        } else {
                            CrontabEdit::Disable { line }
                        },
                    );
                }
            }),
            button("Delete", "button danger").on_press(move || {
                if let Some(job) = &delete_job {
                    delete.schedule_crontab(job, CrontabEdit::Delete { line: job.line });
                }
            }),
        ))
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
    let own_card = crontab.source == Source::Own;
    let editable_own = own_card && now_reading.as_ref().is_some_and(|r| r.own.is_some());
    let edit_note = if own_card
        && !editable_own
        && matches!(crontab.status.as_str(), "ok" | "missing")
    {
        i18n::translate(
            "Arcnix can't edit this crontab: it isn't plain UTF-8 text, or the server has no sha256sum to check it before saving.",
        )
    } else {
        String::new()
    };
    let add = ui.clone();
    col().class("nginx-section").fill((
        row().class("schedule-toolbar").fill((
            text()
                .class("section-title")
                .selectable(true)
                .content(source_title(&crontab, &user)),
            sapid::button()
                .class(if editable_own {
                    "button primary"
                } else {
                    "hidden"
                })
                .label(i18n::bind("Add job…"))
                .enabled(state.map(|s| editable(s) && own(s).is_some()))
                .on_press(move || add.schedule_open_job(None)),
        )),
        text()
            .class(if status.is_empty() { "hidden" } else { "hint" })
            .content(status),
        text()
            .class(if edit_note.is_empty() {
                "hidden"
            } else {
                "hint"
            })
            .content(edit_note),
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
                            let runs = if job.disabled {
                                i18n::translate("Paused: cron skips this line until you resume it")
                            } else {
                                reading.map(|r| job_runs(&r, &job)).unwrap_or_default()
                            };
                            let raw = raw_schedule(&job);
                            let title = if job.disabled {
                                i18n::translate(&format!("Paused · {}", job_words(&job)))
                            } else {
                                job_words(&job)
                            };
                            let actions =
                                job_actions(ui.clone(), editable_own.then(|| job.clone()));
                            col()
                                .class(if job.disabled {
                                    "nginx-site-row schedule-job schedule-paused"
                                } else {
                                    "nginx-site-row schedule-job"
                                })
                                .fill((
                                    text().class("schedule-title").content(title),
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
                                    actions,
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
                                job_actions(ui.clone(), None),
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
                            job_actions(ui.clone(), None),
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
                "The server runs its own schedule. Arcnix edits only your crontab and the timers it created; everything else is read-only.",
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
        notice(state, "nginx-info", |s| s.schedule.info.clone()),
        when(
            state.map(|s| s.schedule.change.is_some()),
            || text().class("subtle").content(i18n::bind("Saving…")),
        ),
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

fn field(label: &'static str, control: impl Widget) -> impl Widget {
    col().class("field").fill((
        text().class("field-label").content(i18n::bind(label)),
        control,
    ))
}

/// A text input bound to one string of the form.
fn form_input(
    state: Cage<State>,
    label: &'static str,
    get: fn(&Form) -> Option<String>,
    set: fn(&mut Form, String),
) -> impl Widget {
    input()
        .name(i18n::bind(label))
        .value(state.map(move |s| s.schedule.form.as_ref().and_then(get).unwrap_or_default()))
        .on(value_changed, move |event| {
            if let Event::ValueChanged { value, .. } = event {
                state.revise(|s| {
                    if let Some(form) = s.schedule.form.as_mut() {
                        set(form, value);
                    }
                    s.dialog_error.clear();
                });
            }
        })
}

fn timer_definition(s: &State) -> Option<&Definition> {
    match &s.schedule.form {
        Some(Form::Timer { definition, .. }) => Some(definition),
        _ => None,
    }
}

/// The last calendar check, if it was of the expression now in the form.
fn checked_calendar(s: &State) -> Option<&std::result::Result<Calendar, String>> {
    let (checked, result) = s.schedule.calendar.as_ref()?;
    (timer_definition(s).map(|d| &d.calendar) == Some(checked)).then_some(result)
}

fn revise_timer(state: Cage<State>, change: impl FnOnce(&mut Definition)) {
    state.revise(|s| {
        if let Some(Form::Timer { definition, .. }) = s.schedule.form.as_mut() {
            change(definition);
        }
        s.dialog_error.clear();
    });
}

/// Presets that fill in a schedule.
fn presets(
    state: Cage<State>,
    choices: &'static [(&'static str, &'static str)],
    set: fn(&mut Form, String),
) -> impl Widget {
    row().class("choice-list").fill(
        choices
            .iter()
            .map(|(label, value)| {
                sapid::button()
                    .class("choice")
                    .label(i18n::bind(*label))
                    .on_press(move || {
                        state.revise(|s| {
                            if let Some(form) = s.schedule.form.as_mut() {
                                set(form, (*value).to_owned());
                            }
                            s.schedule.calendar = None;
                            s.dialog_error.clear();
                        })
                    })
            })
            .collect::<Vec<_>>(),
    )
}

const CRON_PRESETS: &[(&str, &str)] = &[
    ("Every 15 minutes", "*/15 * * * *"),
    ("Every hour", "0 * * * *"),
    ("Every day at 03:00", "0 3 * * *"),
    ("Mondays at 03:00", "0 3 * * 1"),
    ("1st of the month", "0 3 1 * *"),
    ("At boot", "@reboot"),
];

const CALENDAR_PRESETS: &[(&str, &str)] = &[
    ("Hourly", "hourly"),
    ("Daily", "daily"),
    ("Weekdays at 03:00", "Mon..Fri 03:00"),
    ("Weekly", "weekly"),
    ("Monthly", "monthly"),
];

fn job_form(ui: Ui) -> impl Widget {
    let state = ui.state;
    col().class("form-stack").fill((
        text().class("hint").content(i18n::bind(
            "Arcnix changes only this line of your crontab; every other line stays exactly as it is. The crontab is saved only if nobody changed it since Arcnix read it.",
        )),
        presets(state, CRON_PRESETS, |form, value| {
            if let Form::Job { schedule, .. } = form {
                *schedule = value;
            }
        }),
        field(
            "Schedule (minute hour day month weekday, or @daily)",
            form_input(
                state,
                "Schedule (minute hour day month weekday, or @daily)",
                |f| match f {
                    Form::Job { schedule, .. } => Some(schedule.clone()),
                    _ => None,
                },
                |f, value| {
                    if let Form::Job { schedule, .. } = f {
                        *schedule = value;
                    }
                },
            ),
        ),
        text()
            .class(state.map(|s| match &s.schedule.form {
                Some(Form::Job { schedule, .. }) if job_preview(s, schedule).1 => {
                    "nginx-error".to_owned()
                }
                _ => "hint schedule-preview".to_owned(),
            }))
            .content(state.map(|s| match &s.schedule.form {
                Some(Form::Job { schedule, .. }) => job_preview(s, schedule).0,
                _ => String::new(),
            })),
        field(
            "Command",
            form_input(
                state,
                "Command",
                |f| match f {
                    Form::Job { command, .. } => Some(command.clone()),
                    _ => None,
                },
                |f, value| {
                    if let Form::Job { command, .. } = f {
                        *command = value;
                    }
                },
            ),
        ),
        notice(state, "hint", |s| match &s.schedule.form {
            Some(Form::Job { command, .. }) if schedule_changes::has_percent(command) => {
                i18n::translate(
                    "cron ends the command at a % sign and sends the rest to its input. Write \\% for a literal %.",
                )
            }
            _ => String::new(),
        }),
    ))
}

fn timer_form(ui: Ui) -> impl Widget {
    let state = ui.state;
    let check = ui.clone();
    let scope = move |label: String, value: Scope| {
        sapid::button()
            .class("nginx-segment")
            .label(label)
            .pressed(state.map(move |s| timer_definition(s).is_some_and(|d| d.scope == value)))
            .enabled(state.map(move |s| {
                value == Scope::System
                    || reading(s).is_some_and(|r| !r.user_timers_unavailable && r.user != "root")
            }))
            .on_press(move || revise_timer(state, |d| d.scope = value))
    };
    let user = state.with(account);
    col().class("form-stack").fill((
        text().class("hint").content(i18n::bind(
            "Creates arcnix-schedule-<name>.timer and .service. The script is saved in the run-as user's ~/.arcnix/schedules, readable only by that user, and its output goes to the journal.",
        )),
        row().class("form-row").fill((
            field(
                "Name",
                form_input(
                    state,
                    "Name",
                    |f| match f {
                        Form::Timer { definition, .. } => Some(definition.name.clone()),
                        _ => None,
                    },
                    |f, value| {
                        if let Form::Timer { definition, .. } = f {
                            definition.name = value.trim().to_owned();
                        }
                    },
                ),
            ),
            field(
                "Description",
                form_input(
                    state,
                    "Description",
                    |f| match f {
                        Form::Timer { definition, .. } => Some(definition.description.clone()),
                        _ => None,
                    },
                    |f, value| {
                        if let Form::Timer { definition, .. } = f {
                            definition.description = value;
                        }
                    },
                ),
            ),
        )),
        row().class("nginx-segments").fill((
            scope(i18n::translate("System timer (sudo)"), Scope::System),
            scope(i18n::translate(&format!("{user}'s user timer")), Scope::User),
        )),
        when(
            state.map(|s| timer_definition(s).is_some_and(|d| d.scope == Scope::System)),
            move || {
                field(
                    "Run as",
                    form_input(
                        state,
                        "Run as",
                        |f| match f {
                            Form::Timer { definition, .. } => Some(definition.user.clone()),
                            _ => None,
                        },
                        |f, value| {
                            if let Form::Timer { definition, .. } = f {
                                definition.user = value.trim().to_owned();
                            }
                        },
                    ),
                )
            },
        ),
        notice(state, "hint", |s| {
            if timer_definition(s).is_some_and(|d| d.scope == Scope::User)
                && reading(s).is_some_and(|r| r.linger == Some(false))
            {
                i18n::translate(
                    "User timers run only while this account is logged in, unless lingering is on (loginctl enable-linger).",
                )
            } else {
                String::new()
            }
        }),
        presets(state, CALENDAR_PRESETS, |form, value| {
            if let Form::Timer { definition, .. } = form {
                definition.calendar = value;
            }
        }),
        row().class("form-row").fill((
            field(
                "When (OnCalendar)",
                form_input(
                    state,
                    "When (OnCalendar)",
                    |f| match f {
                        Form::Timer { definition, .. } => Some(definition.calendar.clone()),
                        _ => None,
                    },
                    |f, value| {
                        if let Form::Timer { definition, .. } = f {
                            definition.calendar = value;
                        }
                    },
                ),
            ),
            sapid::button()
                .class("button schedule-check")
                .label(i18n::bind(state.map(|s| {
                    if s.schedule.calendar_pending.is_some() {
                        "Checking…"
                    } else {
                        "Check"
                    }
                    .to_owned()
                })))
                .enabled(state.map(|s| ready(s) && s.schedule.calendar_pending.is_none()))
                .on_press(move || check.schedule_check_calendar()),
        )),
        text()
            .class(state.map(|s| {
                match checked_calendar(s) {
                    None => "hidden",
                    Some(Ok(_)) => "hint schedule-preview",
                    Some(Err(_)) => "nginx-error",
                }
                .to_owned()
            }))
            .selectable(true)
            .content(state.map(|s| match checked_calendar(s) {
                Some(Ok(calendar)) => format!(
                    "{}\n{}",
                    i18n::translate(&format!("systemd reads it as {}", calendar.normalized)),
                    i18n::translate(&format!("Next: {}", calendar.next.join(", ")))
                ),
                Some(Err(error)) => error.clone(),
                None => String::new(),
            })),
        sapid::checkbox()
            .label(i18n::bind("Run a missed time when the server starts again (Persistent=)"))
            .checked(state.map(|s| timer_definition(s).is_some_and(|d| d.persistent)))
            .on_checked_change(move |checked| revise_timer(state, |d| d.persistent = checked)),
        field(
            "Random delay in seconds (RandomizedDelaySec=)",
            form_input(
                state,
                "Random delay in seconds (RandomizedDelaySec=)",
                |f| match f {
                    Form::Timer { delay, .. } => Some(delay.clone()),
                    _ => None,
                },
                |f, value| {
                    if let Form::Timer { delay, .. } = f {
                        *delay = value;
                    }
                },
            ),
        ),
        field(
            "Command or script",
            input()
                .multiline(true)
                .class("command-input")
                .name(i18n::bind("Command or script"))
                .value(state.map(|s| timer_definition(s).map(|d| d.script.clone()).unwrap_or_default()))
                .on(value_changed, move |event| {
                    if let Event::ValueChanged { value, .. } = event {
                        revise_timer(state, |d| d.script = value);
                    }
                }),
        ),
    ))
}

/// Whether the dialog's change runs through sudo.
fn form_administrator(s: &State) -> bool {
    match &s.schedule.form {
        Some(Form::Timer { definition, .. }) => definition.scope == Scope::System,
        Some(Form::Confirm { change, .. }) => change.administrator(),
        _ => false,
    }
}

pub(crate) fn dialogs(ui: Ui) -> impl Widget {
    let state = ui.state;
    when(
        state.map(|s| s.dialog == Some(Dialog::ScheduleChange)),
        move || {
            let ui = ui.clone();
            let submit = ui.clone();
            let submit_enter = ui.clone();
            let cancel = ui.clone();
            let title = state.with(|s| match &s.schedule.form {
                Some(Form::Job { line: None, .. }) => "Add a cron job",
                Some(Form::Job { .. }) => "Edit cron job",
                Some(Form::Timer { .. }) => "New timer",
                _ => "Scheduled jobs",
            });
            modal(
                ui.clone(),
                title,
                col().class("nginx-new-site schedule-form").fill((
                    when(
                        state.map(|s| matches!(s.schedule.form, Some(Form::Job { .. }))),
                        {
                            let ui = ui.clone();
                            move || job_form(ui.clone())
                        },
                    ),
                    when(
                        state.map(|s| matches!(s.schedule.form, Some(Form::Timer { .. }))),
                        {
                            let ui = ui.clone();
                            move || timer_form(ui.clone())
                        },
                    ),
                    text()
                        .class("schedule-confirm")
                        .selectable(true)
                        .content(state.map(|s| match &s.schedule.form {
                            Some(Form::Confirm { message, .. }) => message.clone(),
                            _ => String::new(),
                        })),
                    when(
                        state.map(|s| s.schedule.needs_change_password && form_administrator(s)),
                        move || {
                            let submit_enter = submit_enter.clone();
                            field(
                                "Administrator password",
                                input()
                                    .purpose(Purpose::Password)
                                    .name(i18n::bind("Administrator password"))
                                    .value(state.map(|s| s.schedule.change_password.to_string()))
                                    .on(value_changed, move |event| {
                                        if let Event::ValueChanged { value, .. } = event {
                                            state.revise(|s| {
                                                s.schedule.change_password = Zeroizing::new(value)
                                            });
                                        }
                                    })
                                    .on(commit, move |_| submit_enter.schedule_submit()),
                            )
                        },
                    ),
                    text()
                        .class(state.map(|s| {
                            if s.dialog_error.is_empty() {
                                "hidden"
                            } else {
                                "nginx-error"
                            }
                            .to_owned()
                        }))
                        .selectable(true)
                        .content(state.map(|s| s.dialog_error.clone())),
                )),
                (
                    sapid::button()
                        .class("button")
                        .label(i18n::bind("Cancel"))
                        .on_press(move || cancel.close_dialog()),
                    sapid::button()
                        .class(state.map(|s| {
                            match &s.schedule.form {
                                Some(Form::Confirm {
                                    action: "Delete", ..
                                }) => "button danger",
                                _ => "button primary",
                            }
                            .to_owned()
                        }))
                        .label(i18n::bind(state.map(|s| {
                            match &s.schedule.form {
                                Some(Form::Job { line: None, .. }) => "Add",
                                Some(Form::Job { .. }) => "Save",
                                Some(Form::Timer { .. }) => "Create",
                                Some(Form::Confirm { action, .. }) => action,
                                None => "",
                            }
                            .to_owned()
                        })))
                        .enabled(state.map(|s| {
                            editable(s)
                                && (!s.schedule.needs_change_password
                                    || !form_administrator(s)
                                    || !s.schedule.change_password.is_empty())
                        }))
                        .on_press(move || submit.schedule_submit()),
                ),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use arcnix_core::automation::scheduled_jobs::{Run, Stamp};

    use super::*;

    #[test]
    fn connection_reset_cancels_scheduler_reads_and_writes_before_replacement() {
        let mut session = ServerSession::new(String::new());
        let read = session.schedule.cancel.clone();
        let change = session.schedule.change_cancel.clone();
        session.schedule.reset();
        assert!(read.load(Ordering::Acquire));
        assert!(change.load(Ordering::Acquire));
        assert!(!session.schedule.cancel.load(Ordering::Acquire));
        assert!(!session.schedule.change_cancel.load(Ordering::Acquire));
    }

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
        use arcnix_core::config::model::Language::SimplifiedChinese;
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

    #[test]
    fn translates_change_messages() {
        use arcnix_core::config::model::Language::SimplifiedChinese;
        let zh = |text: &str| crate::i18n::translate_for(text, SimplifiedChinese);
        assert_eq!(
            zh("Deleted arcnix-schedule-nightly.timer"),
            "已删除 arcnix-schedule-nightly.timer"
        );
        assert_eq!(
            zh("Paused · At 03:00 every day"),
            "已暂停 · At 03:00 every day"
        );
        assert_eq!(
            zh("Enter the command on one line, 4096 bytes at most"),
            "请在一行内输入命令，最多 4096 字节"
        );
        assert_eq!(zh("deploy's user timer"), "deploy 的用户定时器");
    }
}
