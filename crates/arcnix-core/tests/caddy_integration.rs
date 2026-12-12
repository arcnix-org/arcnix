//! Runs the Caddy reader and publisher against a real Caddy, as on the Linux
//! CI runner, which installs the `caddy` package with a site on port 8091 and
//! starts a `caddy:2-alpine` container named `arcnix-caddy-ci` that reads the
//! Caddyfile in `$ARCNIX_TEST_CADDY_DIR` and publishes port 80 on 8092.
//!
//! The publisher runs through passwordless sudo, as a server task does.
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use arcnix_core::maintenance::configurations::{self, Job, Preview};
use arcnix_core::software::caddy::{self, Instance};

fn sh(script: &str) -> Result<std::process::Output> {
    Ok(Command::new("sh").args(["-c", script]).output()?)
}

fn sudo(script: &str) -> Result<std::process::Output> {
    Ok(Command::new("sudo")
        .args(["-n", "sh", "-c", script])
        .output()?)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn read() -> Result<(Instance, Instance)> {
    let output = sh(&caddy::read_command())?;
    ensure!(output.status.success(), "{}", text(&output.stderr));
    let reading = caddy::parse(&text(&output.stdout))?;
    let host = reading
        .instances
        .iter()
        .find(|i| i.docker.is_none())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no host Caddy: {reading:?}"))?;
    let container = reading
        .instances
        .iter()
        .find(|i| {
            i.docker
                .as_ref()
                .is_some_and(|c| c.name == "arcnix-caddy-ci")
        })
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no Caddy container: {reading:?}"))?;
    Ok((host, container))
}

fn body(port: u16) -> String {
    sh(&format!("curl -s --max-time 3 http://127.0.0.1:{port}/"))
        .map(|o| text(&o.stdout))
        .unwrap_or_default()
}

/// The job `caddy::publish` builds, expecting `expected` in the answer.
fn job(instance: &Instance, content: &str, health: &str, expected: &str) -> Result<Job> {
    let template = caddy::publish(instance, content, health)?;
    let mut spec = template
        .configuration
        .ok_or_else(|| anyhow::anyhow!("not a configuration task"))?
        .record
        .spec;
    spec.expected_body = expected.into();
    spec.health_seconds = 10;
    Job::publish(spec, content)
}

/// Stages a job and runs its preview; Err carries the preview's failure.
fn preview(job: &Job) -> Result<std::result::Result<(String, Preview), String>> {
    let id = arcnix_core::config::model::new_id();
    let staging = sh("mktemp -d")?;
    let staging = text(&staging.stdout).trim().to_owned();
    std::fs::write(format!("{staging}/runner.py"), configurations::runner())?;
    std::fs::write(format!("{staging}/request.json"), job.request()?)?;
    std::fs::write(
        format!("{staging}/candidate"),
        job.content.clone().unwrap_or_default(),
    )?;
    let output = sudo(&job.preview_command(&staging, &id)?)?;
    let stdout = text(&output.stdout);
    if !output.status.success() {
        return Ok(Err(configurations::preview_failure(&stdout)
            .unwrap_or_else(|| format!("{stdout}{}", text(&output.stderr)))));
    }
    Ok(Ok((id.clone(), Preview::parse(&stdout, job, &id)?)))
}

fn execute(job: &Job, id: &str) -> Result<(bool, Option<&'static str>, String)> {
    let output = sudo(&job.execute_command(id)?)?;
    let log = format!("{}{}", text(&output.stdout), text(&output.stderr));
    Ok((
        output.status.success(),
        configurations::phase(&log, id),
        log,
    ))
}

fn publish(job: &Job) -> Result<(bool, Option<&'static str>, String)> {
    match preview(job)? {
        Ok((id, preview)) => {
            ensure!(!preview.diff.is_empty(), "empty diff");
            execute(job, &id)
        }
        Err(error) => bail!("preview failed: {error}"),
    }
}

fn wait_for(port: u16, wanted: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !body(port).contains(wanted) {
        ensure!(
            Instant::now() < deadline,
            "port {port} doesn't answer {wanted:?}: {:?}",
            body(port)
        );
        std::thread::sleep(Duration::from_millis(300));
    }
    Ok(())
}

#[test]
#[ignore = "requires the Caddy package, the arcnix-caddy-ci container and passwordless sudo from Linux CI"]
fn reads_validates_publishes_and_rolls_back_caddy() -> Result<()> {
    let folder = std::env::var("ARCNIX_TEST_CADDY_DIR")?;
    let (host, container) = read()?;
    let service = host.service.clone().unwrap();
    ensure!(
        service.unit == "caddy.service" && service.running(),
        "{host:?}"
    );
    ensure!(!host.version.is_empty() && host.editable(), "{host:?}");
    ensure!(host.config.target == "/etc/caddy/Caddyfile", "{host:?}");
    let docker = container.docker.clone().unwrap();
    ensure!(
        docker.mounted && docker.whole && docker.running(),
        "{container:?}"
    );
    ensure!(
        container.config.target == format!("{folder}/Caddyfile")
            && container.config.path == "/etc/caddy/Caddyfile",
        "{container:?}"
    );
    ensure!(
        container
            .config
            .text
            .as_deref()
            .is_some_and(|t| t.contains("container before")),
        "{container:?}"
    );

    // The host: publish, check the answer.
    wait_for(8091, "before")?;
    let after = ":8091 {\n\trespond \"after\"\n}\n";
    let (ok, phase, log) = publish(&job(&host, after, "http://127.0.0.1:8091/", "after")?)?;
    ensure!(
        ok && phase == Some("Configuration published and health confirmed"),
        "{log}"
    );
    wait_for(8091, "after")?;

    // An invalid Caddyfile is refused before the live file changes.
    let invalid = ":8091 {\n\tarcnix_no_such_directive\n}\n";
    let refused = preview(&job(&host, invalid, "", "")?)?;
    let Err(error) = refused else {
        bail!("an invalid Caddyfile passed validation");
    };
    ensure!(error.contains("arcnix_no_such_directive"), "{error}");
    ensure!(
        std::fs::read_to_string("/etc/caddy/Caddyfile")? == after,
        "the live file changed"
    );

    // {$VAR} placeholders validate with the service's environment, which
    // CI sets in a drop-in EnvironmentFile; without it ":" isn't an address.
    let placeholder =
        format!("{after}\n:{{$ARCNIX_CI_PORT}} {{\n\trespond \"from the environment\"\n}}\n");
    let (ok, phase, log) = publish(&job(
        &host,
        &placeholder,
        "http://127.0.0.1:8093/",
        "from the environment",
    )?)?;
    ensure!(
        ok && phase == Some("Configuration published and health confirmed"),
        "{log}"
    );
    wait_for(8093, "from the environment")?;
    let validate = caddy::control(&host, caddy::Control::Validate)?;
    let checked = sudo(&validate.snippet.command)?;
    ensure!(checked.status.success(), "{}", text(&checked.stderr));
    let (ok, _, log) = publish(&job(&host, after, "http://127.0.0.1:8091/", "after")?)?;
    ensure!(ok, "{log}");

    // A Caddyfile that validates but can't be loaded (its port is taken)
    // makes the reload fail, and the previous file is put back.
    let holder = std::net::TcpListener::bind("0.0.0.0:0")?;
    let taken = holder.local_addr()?.port();
    let clash = format!("{after}\n:{taken} {{\n\trespond \"clash\"\n}}\n");
    let (ok, phase, log) = publish(&job(&host, &clash, "", "")?)?;
    ensure!(
        !ok && phase == Some("Publication failed; previous configuration and service recovered"),
        "{log}"
    );
    ensure!(
        std::fs::read_to_string("/etc/caddy/Caddyfile")? == after,
        "the old file wasn't restored"
    );
    wait_for(8091, "after")?;
    drop(holder);

    // The container: a single-file mount keeps its inode, so the container
    // sees the new text.
    let target = format!("{folder}/Caddyfile");
    let inode = |path: &str| -> Result<String> {
        Ok(text(&sh(&format!("stat -c %i {path}"))?.stdout)
            .trim()
            .to_owned())
    };
    let before = inode(&target)?;
    wait_for(8092, "container before")?;
    let container_after = ":80 {\n\trespond \"container after\"\n}\n";
    let (ok, phase, log) = publish(&job(
        &container,
        container_after,
        "http://127.0.0.1:8092/",
        "container after",
    )?)?;
    ensure!(
        ok && phase == Some("Configuration published and health confirmed"),
        "{log}"
    );
    wait_for(8092, "container after")?;
    ensure!(inode(&target)? == before, "the mounted file was replaced");

    // The throwaway container gets the container's environment, which sets
    // ARCNIX_CI_PORT=80.
    let from_env = ":{$ARCNIX_CI_PORT} {\n\trespond \"container env\"\n}\n";
    let (ok, phase, log) = publish(&job(
        &container,
        from_env,
        "http://127.0.0.1:8092/",
        "container env",
    )?)?;
    ensure!(
        ok && phase == Some("Configuration published and health confirmed"),
        "{log}"
    );
    wait_for(8092, "container env")?;
    let (ok, _, log) = publish(&job(
        &container,
        container_after,
        "http://127.0.0.1:8092/",
        "container after",
    )?)?;
    ensure!(ok, "{log}");

    // The container's candidate is checked in a throwaway container.
    let refused = preview(&job(
        &container,
        ":80 {\n\tarcnix_no_such_directive\n}\n",
        "",
        "",
    )?)?;
    let Err(error) = refused else {
        bail!("an invalid container Caddyfile passed validation");
    };
    ensure!(error.contains("arcnix_no_such_directive"), "{error}");
    ensure!(
        std::fs::read_to_string(&target)? == container_after,
        "the container's file changed"
    );

    // `caddy fmt` on the server and in the container.
    for instance in [&host, &container] {
        let folder = text(&sh("mktemp -d")?.stdout).trim().to_owned();
        let upload = format!("{folder}/candidate");
        std::fs::write(&upload, "a.example.com {\nrespond   hi\n}")?;
        let output = sh(&caddy::format_command(instance, &upload)?)?;
        ensure!(output.status.success(), "{}", text(&output.stderr));
        let formatted = text(&output.stdout);
        ensure!(formatted.contains("\trespond hi"), "{formatted:?}");
        ensure!(
            !std::path::Path::new(&folder).exists(),
            "the upload was left behind"
        );
    }
    Ok(())
}
