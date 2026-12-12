//! Reads the schedule of a real server, as on the Linux CI runner, which
//! installs cron, gives the runner account a crontab, gives `nobody` one
//! through sudo, and has systemd timers of its own. With
//! `ARCNIX_TEST_RHEL_IMAGE` set, it also reads a RHEL-family layout (cronie)
//! in a container of that image. The edit tests change the runner's crontab
//! and create real system and user timers, and put everything back.
use std::process::Command;

use anyhow::{Result, ensure};
use arcnix_core::automation::schedule_changes::{
    self, CrontabEdit, Definition, Scope, TimerAction,
};
use arcnix_core::automation::scheduled_jobs::{self, Implementation, Line, Schedule, Source};

fn sh(script: &str) -> Result<String> {
    let output = Command::new("sh").args(["-c", script]).output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
#[ignore = "requires the Linux CI runner's cron, crontabs and passwordless sudo"]
fn reads_timers_and_crontabs_on_ubuntu() -> Result<()> {
    let reading = scheduled_jobs::parse(&sh(&scheduled_jobs::read_command())?)?;
    ensure!(reading.clock.local.is_some(), "{:?}", reading.clock);
    ensure!(
        !reading.clock.zone_label().is_empty(),
        "{:?}",
        reading.clock
    );
    ensure!(
        reading.implementation == Implementation::Debian,
        "{:?}",
        reading.implementation
    );
    ensure!(reading.cron_state == "active", "{}", reading.cron_state);

    let own = reading
        .crontabs
        .iter()
        .find(|c| c.source == Source::Own)
        .ok_or_else(|| anyhow::anyhow!("no own crontab: {:?}", reading.crontabs))?;
    let job = own
        .lines
        .iter()
        .find_map(|l| match l {
            Line::Job(job) if job.command.contains("arcnix-ci") => Some(job),
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("own job missing: {own:?}"))?;
    let Schedule::Fields(fields) = &job.schedule else {
        anyhow::bail!("{job:?}");
    };
    let now = reading.now_for(job).unwrap();
    let runs = scheduled_jobs::next_runs(fields, now, 3);
    ensure!(runs.len() == 3 && runs[0] > now, "{runs:?}");

    let system = reading
        .crontabs
        .iter()
        .find(|c| c.source == Source::System)
        .ok_or_else(|| anyhow::anyhow!("no /etc/crontab"))?;
    ensure!(
        system.lines.iter().any(
            |l| matches!(l, Line::Job(j) if j.user == "root" && j.command.contains("cron.daily"))
        ),
        "{system:?}"
    );
    ensure!(
        reading
            .periodic
            .iter()
            .any(|p| p.period == "daily" && p.runs),
        "{:?}",
        reading.periodic
    );

    ensure!(
        reading
            .timers
            .iter()
            .any(|t| t.id == "arcnix-schedule-ci.timer"
                && !t.monotonic.is_empty()
                && t.next
                    .as_ref()
                    .and_then(|s| s.epoch)
                    .is_some_and(|e| e > reading.clock.epoch)),
        "missing next run of the monotonic CI timer"
    );
    let timer = reading
        .timers
        .iter()
        .find(|t| t.next.as_ref().is_some_and(|n| n.epoch.is_some()))
        .ok_or_else(|| anyhow::anyhow!("no timer with a next run: {:?}", reading.timers))?;
    ensure!(
        timer.unit.ends_with(".service") && !timer.calendar.is_empty()
            || !timer.monotonic.is_empty(),
        "{timer:?}"
    );

    // Other users' crontabs come only through sudo.
    let user = sh("id -un")?.trim().to_owned();
    let output = Command::new("sudo")
        .args(["-n", "sh", "-c", scheduled_jobs::spool_command()])
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let spool = scheduled_jobs::parse_spool(
        &String::from_utf8(output.stdout)?,
        reading.implementation,
        &user,
    )?;
    ensure!(
        spool.zones.contains_key("Etc/UTC"),
        "missing spool time zone"
    );
    let nobody = spool
        .crontabs
        .iter()
        .find(|c| c.owner == "nobody")
        .ok_or_else(|| anyhow::anyhow!("nobody's crontab missing: {spool:?}"))?;
    ensure!(
        nobody
            .lines
            .iter()
            .any(|l| matches!(l, Line::Job(j) if j.command.contains("arcnix-nobody"))),
        "{nobody:?}"
    );
    ensure!(
        spool.crontabs.iter().all(|c| c.owner != user),
        "own crontab listed twice"
    );
    Ok(())
}

#[test]
#[ignore = "requires Docker and ARCNIX_TEST_RHEL_IMAGE"]
fn reads_a_rhel_family_layout() -> Result<()> {
    let image = std::env::var("ARCNIX_TEST_RHEL_IMAGE")?;
    let script = format!(
        "dnf -q -y install cronie >/dev/null 2>&1\n{}",
        scheduled_jobs::read_command()
    );
    let output = Command::new("docker")
        .args(["run", "--rm", &image, "sh", "-c", &script])
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reading = scheduled_jobs::parse(&String::from_utf8(output.stdout)?)?;
    ensure!(
        reading.implementation == Implementation::Cronie,
        "{:?}",
        reading.implementation
    );
    let hourly = reading
        .crontabs
        .iter()
        .find(|c| c.path == "/etc/cron.d/0hourly")
        .ok_or_else(|| anyhow::anyhow!("0hourly missing: {:?}", reading.crontabs))?;
    ensure!(
        hourly.lines.iter().any(
            |l| matches!(l, Line::Job(j) if j.user == "root" && j.command.contains("cron.hourly"))
        ),
        "{hourly:?}"
    );
    ensure!(
        reading.anacron_folders().contains(&"daily".to_owned()),
        "{:?}",
        reading.anacrontab
    );
    Ok(())
}

/// Runs a schedule change script as root, as the Scheduled jobs app does
/// through sudo.
fn sudo_sh(script: &str) -> Result<String> {
    let output = Command::new("sudo")
        .args(["-n", "sh", "-c", script])
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn read() -> Result<scheduled_jobs::Reading> {
    scheduled_jobs::parse(&sh(&scheduled_jobs::read_command())?)
}

fn save(base: &scheduled_jobs::OwnCrontab, edit: CrontabEdit) -> Result<String> {
    let text = schedule_changes::apply(&base.text, &edit, Implementation::Debian)?;
    let output = sh(&schedule_changes::crontab_command(&base.digest, &text)?)?;
    schedule_changes::crontab_result(&output, &text)?;
    Ok(text)
}

fn own_job(reading: &scheduled_jobs::Reading, marker: &str) -> Option<scheduled_jobs::Job> {
    reading
        .crontabs
        .iter()
        .find(|c| c.source == Source::Own)?
        .lines
        .iter()
        .find_map(|l| match l {
            Line::Job(job) if job.command.contains(marker) => Some(job.clone()),
            _ => None,
        })
}

#[test]
#[ignore = "requires the Linux CI runner's cron and the account's crontab"]
fn edits_the_own_crontab_line_by_line() -> Result<()> {
    let reading = read()?;
    let original = reading
        .own
        .clone()
        .ok_or_else(|| anyhow::anyhow!("own crontab not editable: {:?}", reading.crontabs))?;
    ensure!(!original.text.is_empty(), "the CI crontab is missing");

    let added = save(
        &original,
        CrontabEdit::Add {
            schedule: "15 4 * * 1-5".into(),
            command: "/bin/true arcnix-edit".into(),
        },
    )?;
    ensure!(
        added.starts_with(&original.text)
            && added.ends_with("15 4 * * 1-5 /bin/true arcnix-edit\n"),
        "{added:?}"
    );
    let reading = read()?;
    let own = reading
        .own
        .clone()
        .ok_or_else(|| anyhow::anyhow!("not editable"))?;
    ensure!(own.text == added, "crontab -l shows {:?}", own.text);
    let job =
        own_job(&reading, "arcnix-edit").ok_or_else(|| anyhow::anyhow!("added job missing"))?;

    // A change made elsewhere after reading is refused, and nothing is saved.
    sh("crontab -l | { cat; printf '%s\\n' '# changed elsewhere'; } | crontab -")?;
    let stale = save(&own, CrontabEdit::Delete { line: job.line }).unwrap_err();
    ensure!(
        format!("{stale:#}").contains("changed on the server"),
        "{stale:#}"
    );
    let reading = read()?;
    let own = reading
        .own
        .clone()
        .ok_or_else(|| anyhow::anyhow!("not editable"))?;
    ensure!(
        own.text == format!("{added}# changed elsewhere\n"),
        "{:?}",
        own.text
    );
    let job = own_job(&reading, "arcnix-edit").ok_or_else(|| anyhow::anyhow!("job missing"))?;

    let paused = save(&own, CrontabEdit::Disable { line: job.line })?;
    let reading = read()?;
    let job =
        own_job(&reading, "arcnix-edit").ok_or_else(|| anyhow::anyhow!("paused job missing"))?;
    ensure!(job.disabled, "{job:?}");
    let own = reading
        .own
        .clone()
        .ok_or_else(|| anyhow::anyhow!("not editable"))?;
    ensure!(own.text == paused, "{:?}", own.text);
    save(&own, CrontabEdit::Enable { line: job.line })?;

    let reading = read()?;
    let own = reading
        .own
        .clone()
        .ok_or_else(|| anyhow::anyhow!("not editable"))?;
    let job = own_job(&reading, "arcnix-edit").ok_or_else(|| anyhow::anyhow!("job missing"))?;
    ensure!(!job.disabled && own.text == format!("{added}# changed elsewhere\n"));
    let without = save(&own, CrontabEdit::Delete { line: job.line })?;
    ensure!(
        without == format!("{}# changed elsewhere\n", original.text),
        "{without:?}"
    );
    // Put the CI crontab back as it was.
    let own = read()?.own.ok_or_else(|| anyhow::anyhow!("not editable"))?;
    let restored = schedule_changes::crontab_command(&own.digest, &original.text)?;
    schedule_changes::crontab_result(&sh(&restored)?, &original.text)?;
    Ok(())
}

fn arcnix_timer<'a>(
    reading: &'a scheduled_jobs::Reading,
    name: &str,
    user: bool,
) -> Option<&'a scheduled_jobs::Timer> {
    reading
        .timers
        .iter()
        .find(|t| t.user == user && t.arcnix_name() == Some(name))
}

fn wait_for(path: &str) -> Result<String> {
    for _ in 0..40 {
        if let Ok(text) = std::fs::read_to_string(path) {
            return Ok(text);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    anyhow::bail!("{path} never appeared")
}

#[test]
#[ignore = "requires systemd, runuser and passwordless sudo on the Linux CI runner"]
fn creates_runs_and_removes_arcnix_timers() -> Result<()> {
    let user = sh("id -un")?.trim().to_owned();
    let home = std::env::var("HOME")?;
    let marker = format!("{home}/.arcnix-ci-system-ran");
    let _ = std::fs::remove_file(&marker);
    let definition = Definition {
        name: "ci-edit".into(),
        description: "Arcnix CI 100%".into(),
        scope: Scope::System,
        user: user.clone(),
        calendar: "*-*-* 04:00".into(),
        persistent: true,
        delay_seconds: 60,
        script: format!("echo \"$(id -un)\" > {marker}"),
    };
    let script_dir = std::path::Path::new(&home).join(".arcnix/schedules/system/ci-edit");
    std::fs::create_dir_all(script_dir.parent().unwrap())?;
    std::fs::create_dir(&script_dir)?;
    let sentinel = script_dir.join("notes");
    std::fs::write(&sentinel, b"keep")?;
    ensure!(sudo_sh(&definition.command()?).is_err());
    ensure!(std::fs::read(&sentinel)? == b"keep");
    std::fs::remove_file(&sentinel)?;
    std::fs::remove_dir(&script_dir)?;
    schedule_changes::timer_result(&sudo_sh(&definition.command()?)?)?;
    // The same name again is refused.
    let again = schedule_changes::timer_result(&sudo_sh(&definition.command()?)?).unwrap_err();
    ensure!(format!("{again}").contains("already exists"), "{again}");

    sudo_sh(
        "systemd-analyze verify /etc/systemd/system/arcnix-schedule-ci-edit.timer /etc/systemd/system/arcnix-schedule-ci-edit.service",
    )?;
    let script = format!("{home}/.arcnix/schedules/system/ci-edit/run.sh");
    let mode = sh(&format!("stat -c '%a %U' {script}"))?;
    ensure!(mode.trim() == format!("700 {user}"), "{mode}");

    let reading = read()?;
    let timer = arcnix_timer(&reading, "ci-edit", false)
        .ok_or_else(|| anyhow::anyhow!("created timer not listed: {:?}", reading.timers))?;
    ensure!(timer.enabled == "enabled" && timer.persistent, "{timer:?}");
    ensure!(timer.description == "Arcnix CI 100%", "{timer:?}");
    ensure!(
        timer
            .next
            .as_ref()
            .and_then(|n| n.epoch)
            .is_some_and(|e| e > reading.clock.epoch),
        "{timer:?}"
    );
    ensure!(
        timer.run.as_ref().is_some_and(|r| r.user == user),
        "{timer:?}"
    );
    // The CI step's transient arcnix-schedule-ci is not Arcnix's to change.
    ensure!(
        reading
            .timers
            .iter()
            .any(|t| t.id == "arcnix-schedule-ci.timer" && t.arcnix_name().is_none()),
        "transient timer taken for Arcnix's"
    );
    let foreign = schedule_changes::timer_result(&sudo_sh(&schedule_changes::timer_command(
        Scope::System,
        "ci",
        TimerAction::Delete,
    )?)?)
    .unwrap_err();
    ensure!(
        format!("{foreign}").contains("not created by Arcnix"),
        "{foreign}"
    );

    let act = |action| -> Result<()> {
        schedule_changes::timer_result(&sudo_sh(&schedule_changes::timer_command(
            Scope::System,
            "ci-edit",
            action,
        )?)?)
    };
    act(TimerAction::Run)?;
    ensure!(wait_for(&marker)?.trim() == user, "ran as someone else");
    act(TimerAction::Disable)?;
    // Stopped and disabled, systemd unloads it; it must still be listed so
    // it can be enabled again.
    let reading = read()?;
    let timer = arcnix_timer(&reading, "ci-edit", false)
        .ok_or_else(|| anyhow::anyhow!("disabled timer not listed: {:?}", reading.timers))?;
    ensure!(
        timer.enabled == "disabled" && timer.active != "active",
        "{timer:?}"
    );
    act(TimerAction::Enable)?;
    ensure!(
        arcnix_timer(&read()?, "ci-edit", false).is_some_and(|t| t.enabled == "enabled"),
        "not enabled again"
    );
    std::fs::write(&sentinel, b"keep")?;
    act(TimerAction::Delete)?;
    ensure!(std::fs::read(&sentinel)? == b"keep");
    std::fs::remove_file(&sentinel)?;
    std::fs::remove_dir(&script_dir)?;
    ensure!(
        arcnix_timer(&read()?, "ci-edit", false).is_none(),
        "deleted timer still listed"
    );
    ensure!(
        !std::path::Path::new("/etc/systemd/system/arcnix-schedule-ci-edit.timer").exists()
            && !std::path::Path::new(&script).exists(),
        "files left behind"
    );
    let _ = std::fs::remove_file(&marker);

    // A schedule systemd can't read is refused before anything is written.
    let bad = Definition {
        calendar: "every other blue moon".into(),
        ..definition.clone()
    };
    let refused = schedule_changes::timer_result(&sudo_sh(&bad.command()?)?).unwrap_err();
    ensure!(format!("{refused}").contains("did not accept"), "{refused}");
    ensure!(
        !std::path::Path::new(&script).exists(),
        "script written for a refused timer"
    );

    // User timers, when the CI step started the account's user manager.
    if std::env::var("ARCNIX_TEST_USER_TIMERS").is_ok() {
        let marker = format!("{home}/.arcnix-ci-user-ran");
        let _ = std::fs::remove_file(&marker);
        let mine = Definition {
            scope: Scope::User,
            user: String::new(),
            name: "ci-user".into(),
            script: format!("echo user > {marker}"),
            ..definition
        };
        schedule_changes::timer_result(&sh(&mine.command()?)?)?;
        let reading = read()?;
        ensure!(
            arcnix_timer(&reading, "ci-user", true).is_some_and(|t| t.enabled == "enabled"),
            "user timer not listed: {:?}",
            reading.timers
        );
        let act = |action| -> Result<()> {
            schedule_changes::timer_result(&sh(&schedule_changes::timer_command(
                Scope::User,
                "ci-user",
                action,
            )?)?)
        };
        act(TimerAction::Run)?;
        ensure!(wait_for(&marker)?.trim() == "user");
        act(TimerAction::Delete)?;
        ensure!(
            arcnix_timer(&read()?, "ci-user", true).is_none(),
            "user timer left"
        );
        let _ = std::fs::remove_file(&marker);
        println!("arcnix-fixture-ok user-timers");
    }
    Ok(())
}
