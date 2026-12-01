//! Reads the schedule of a real server, as on the Linux CI runner, which
//! installs cron, gives the runner account a crontab, gives `nobody` one
//! through sudo, and has systemd timers of its own. With
//! `ARCNIX_TEST_RHEL_IMAGE` set, it also reads a RHEL-family layout (cronie)
//! in a container of that image.
use std::process::Command;

use anyhow::{Result, ensure};
use arcnix_core::scheduled_jobs::{self, Implementation, Line, Schedule, Source};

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
