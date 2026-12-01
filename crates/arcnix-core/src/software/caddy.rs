//! Caddy status and Caddyfile, and the server tasks that change them.
//!
//! A server can run Caddy itself (the `caddy` package's service), in Docker
//! containers, or both; each is an instance. Reading runs as the SSH
//! account. Every change runs as a reviewed administrator task: service
//! controls as short shell scripts, and Caddyfile edits through
//! [`crate::configurations`], which runs `caddy validate` on the candidate
//! before replacing the file, reloads, checks that the site still answers
//! and puts the old file back if it doesn't.
//!
//! In a container, only a Caddyfile mounted from the server can change.
use anyhow::{Result, bail, ensure};
use serde::Deserialize;

use crate::caddy_config::{self, Structure};
use crate::configurations;
use crate::operations::Snippet;
use crate::remote::RemoteSession;
use crate::remote_tasks::quote;
use crate::scripts::Template;

const RESPONSE_LIMIT: usize = 8 * 1024 * 1024;
const INSTANCE_LIMIT: usize = 21;

/// The systemd unit that runs Caddy on the server.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub unit: String,
    pub active: String,
    pub sub: String,
    pub enabled: String,
}

impl Service {
    pub fn running(&self) -> bool {
        self.active == "active"
    }
    pub fn starts_at_boot(&self) -> bool {
        matches!(
            self.enabled.as_str(),
            "enabled" | "enabled-runtime" | "alias"
        )
    }
}

/// A Docker container that runs Caddy, from `docker run` or Compose.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: String,
    pub uptime: Option<u64>,
    pub restart: String,
    pub project: String,
    pub service: String,
    /// The Compose project folder.
    pub directory: String,
    /// Published ports, as `host:container/protocol`.
    pub ports: Vec<String>,
    /// The Caddyfile comes from the server through a mount.
    pub mounted: bool,
    /// The mount is the Caddyfile itself rather than a folder.
    pub whole: bool,
    /// For an Arcnix Compose project without the mount: its `arcnix.json`
    /// and the SHA-256 of its Compose file.
    #[serde(default)]
    pub manifest: String,
    #[serde(default)]
    pub compose_sha256: String,
}

impl Container {
    pub fn running(&self) -> bool {
        self.state == "running"
    }
    pub fn starts_at_boot(&self) -> bool {
        matches!(self.restart.as_str(), "always" | "unless-stopped")
    }
}

/// The Caddyfile an instance reads.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The path Caddy reads.
    pub path: String,
    /// The file on the server that publishing writes; empty when it is
    /// inside a container image.
    pub target: String,
    pub text: Option<String>,
    /// Why the text is missing: "missing", "permission", "large",
    /// "encoding", "adapter" (not a Caddyfile), "stopped", "unreadable".
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Instance {
    pub version: String,
    pub service: Option<Service>,
    pub docker: Option<Container>,
    pub config: Config,
}

impl Instance {
    /// Tells instances apart across readings.
    pub fn key(&self) -> String {
        match &self.docker {
            Some(container) => format!("docker:{}", container.name),
            None => "server".into(),
        }
    }
    pub fn title(&self) -> String {
        match &self.docker {
            Some(container) => container.name.clone(),
            None => "Caddy on this server".into(),
        }
    }
    pub fn running(&self) -> bool {
        match (&self.docker, &self.service) {
            (Some(container), _) => container.running(),
            (None, Some(service)) => service.running(),
            (None, None) => false,
        }
    }
    /// The Caddyfile can be changed from here.
    pub fn editable(&self) -> bool {
        !self.config.target.is_empty()
            && self.config.text.is_some()
            && (self.docker.is_some() || self.service.is_some())
    }
    pub fn structure(&self) -> Option<Result<Structure>> {
        self.config.text.as_deref().map(caddy_config::structure)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reading {
    pub instances: Vec<Instance>,
    /// Why Docker containers could not be listed: "permission",
    /// "unavailable", or empty.
    pub docker_error: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    version: u8,
    instances: Vec<Instance>,
    docker_error: String,
}

fn checked_path(path: &str) -> Result<()> {
    ensure!(
        path.starts_with('/')
            && path.len() <= 1024
            && !path.chars().any(char::is_control)
            && !path.split('/').any(|s| matches!(s, "." | "..")),
        "Invalid Caddyfile path"
    );
    Ok(())
}

fn checked_container(container: &Container) -> Result<()> {
    ensure!(
        container.id.len() == 64
            && container
                .id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "Invalid Docker container ID"
    );
    ensure!(
        !container.name.is_empty()
            && container.name.len() <= 255
            && container
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
        "Invalid Docker container name"
    );
    Ok(())
}

fn checked(instance: &Instance) -> Result<()> {
    checked_path(&instance.config.path)?;
    if !instance.config.target.is_empty() {
        checked_path(&instance.config.target)?;
    }
    if let Some(container) = &instance.docker {
        checked_container(container)?;
    }
    if let Some(service) = &instance.service {
        crate::operations::validate_unit(&service.unit)?;
    }
    ensure!(
        instance
            .config
            .text
            .as_ref()
            .is_none_or(|t| t.len() <= configurations::LIMIT),
        "The Caddyfile is too large"
    );
    Ok(())
}

pub fn parse(output: &str) -> Result<Reading> {
    let raw: Raw = serde_json::from_str(output)?;
    ensure!(raw.version == 1, "Unsupported Caddy response");
    ensure!(
        raw.instances.len() <= INSTANCE_LIMIT,
        "Too many Caddy instances"
    );
    let mut instances = raw.instances;
    for instance in &instances {
        checked(instance)?;
    }
    // Docker lists containers in an order that changes when one restarts.
    instances.sort_by_cached_key(|i| (i.docker.is_some(), i.title().to_lowercase()));
    let mut keys = std::collections::HashSet::new();
    ensure!(
        instances.iter().all(|i| keys.insert(i.key())),
        "Duplicate Caddy instance"
    );
    Ok(Reading {
        instances,
        docker_error: raw.docker_error,
    })
}

pub fn read_command() -> String {
    let source = include_str!("caddy_read.py").replace("\r\n", "\n");
    format!(
        "# arcnix:caddy:read\ncd /\nexec timeout --kill-after=2 60 python3 -I -c {}",
        quote(&source)
    )
}

pub fn read(session: &RemoteSession) -> Result<Reading> {
    session.require_linux_capability("Caddy")?;
    let output = crate::server_apps::execute(session, &read_command(), RESPONSE_LIMIT)?;
    ensure!(
        output.exit_code != 127,
        "Reading Caddy needs Python 3 on the server"
    );
    ensure!(
        output.exit_code == 0,
        "Could not read Caddy (exit {}): {}",
        output.exit_code,
        output.stderr.trim()
    );
    parse(&output.stdout)
}

/// Finds docker and caddy for administrator tasks, whose PATH may leave out
/// the snap folder.
const PATHS: &str = "if ! command -v docker >/dev/null 2>&1 && test -x /snap/bin/docker; then PATH=\"$PATH:/snap/bin\"; fi\nif ! command -v caddy >/dev/null 2>&1 && test -x /snap/bin/caddy; then PATH=\"$PATH:/snap/bin\"; fi\nunset DOCKER_HOST DOCKER_CONTEXT DOCKER_TLS_VERIFY DOCKER_CERT_PATH";

/// How a task validates and reloads one instance.
struct Commands {
    validate: String,
    reload: String,
}

fn commands(instance: &Instance) -> Result<Commands> {
    checked(instance)?;
    let path = quote(&instance.config.path);
    Ok(match &instance.docker {
        Some(container) => {
            let id = quote(&container.id);
            Commands {
                validate: format!(
                    "docker exec {id} caddy validate --adapter caddyfile --config {path}"
                ),
                reload: format!(
                    "docker exec {id} caddy reload --adapter caddyfile --config {path}"
                ),
            }
        }
        None => {
            let Some(service) = &instance.service else {
                bail!(
                    "Caddy runs without a systemd service on this server, so Arcnix can't reload it"
                );
            };
            Commands {
                // A throwaway home keeps root's check from creating storage
                // that the caddy user can't write.
                validate: format!(
                    "arcnix_home=$(mktemp -d)\nif ! HOME=\"$arcnix_home\" XDG_DATA_HOME=\"$arcnix_home\" XDG_CONFIG_HOME=\"$arcnix_home\" caddy validate --adapter caddyfile --config {path}; then rm -rf \"$arcnix_home\"; exit 1; fi\nrm -rf \"$arcnix_home\""
                ),
                reload: format!("systemctl reload {}", quote(&service.unit)),
            }
        }
    })
}

/// Changes to the service, each a reviewed administrator task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Validate,
    Reload,
    Restart,
    Start,
    Stop,
}

fn task(id: &str, name: &str, description: &str, command: String) -> Template {
    Template::custom(Snippet {
        parameters: vec![],
        id: format!("builtin:caddy:{id}"),
        name: name.into(),
        description: description.into(),
        command,
        administrator: true,
    })
}

pub fn control(instance: &Instance, control: Control) -> Result<Template> {
    let c = commands(instance)?;
    let (id, name, description, command) = match (&instance.docker, &instance.service, control) {
        (_, _, Control::Validate) => (
            "validate",
            "Validate the Caddyfile",
            "Checks the Caddyfile Caddy reads without changing anything.",
            c.validate.clone(),
        ),
        (_, _, Control::Reload) => (
            "reload",
            "Reload Caddy",
            "Checks the Caddyfile, then loads it without dropping connections. Caddy keeps the old configuration if the new one fails.",
            format!("{}\n{}", c.validate, c.reload),
        ),
        (None, Some(service), control) => {
            let unit = quote(&service.unit);
            match control {
                Control::Restart => (
                    "restart",
                    "Restart Caddy",
                    "Checks the Caddyfile, then restarts Caddy. Open connections are dropped.",
                    format!("{}\nsystemctl restart {unit}", c.validate),
                ),
                Control::Start => (
                    "start",
                    "Start Caddy",
                    "Starts the Caddy service.",
                    format!("systemctl start {unit}"),
                ),
                _ => (
                    "stop",
                    "Stop Caddy",
                    "Stops the Caddy service. Every site stops answering until it is started again.",
                    format!("systemctl stop {unit}"),
                ),
            }
        }
        (Some(container), _, control) => {
            let id = quote(&container.id);
            match control {
                Control::Restart => (
                    "restart",
                    "Restart Caddy container",
                    "Checks the Caddyfile, then restarts the container. Open connections are dropped.",
                    format!(
                        "if [ -n \"$(docker ps -q --no-trunc --filter id={id} --filter status=running)\" ]; then {}; fi\ndocker restart {id}",
                        c.validate
                    ),
                ),
                Control::Start => (
                    "start",
                    "Start Caddy container",
                    "Starts the container.",
                    format!("docker start {id}"),
                ),
                _ => (
                    "stop",
                    "Stop Caddy container",
                    "Stops the container. Every site it serves stops answering until it is started again.",
                    format!("docker stop {id}"),
                ),
            }
        }
        (None, None, _) => bail!("Caddy runs without a systemd service on this server"),
    };
    let description = match &instance.docker {
        Some(container) => format!("{} · {description}", container.name),
        None => description.into(),
    };
    Ok(task(
        id,
        name,
        &description,
        format!("# arcnix:caddy:{id}\nset -eu\n{PATHS}\n{command}\n"),
    ))
}

/// Publishes the Caddyfile of an instance. An empty health address checks
/// only that Caddy is still running.
pub fn publish(instance: &Instance, content: &str, health_url: &str) -> Result<Template> {
    checked(instance)?;
    ensure!(
        instance.editable(),
        "This Caddyfile is inside the container image; mount it from the server to change it"
    );
    caddy_config::structure(content)
        .map_err(|e| anyhow::anyhow!("The text cannot be read as a Caddyfile: {e}"))?;
    let (container, service) = match (&instance.docker, &instance.service) {
        (Some(container), _) => (container.id.clone(), "caddy.service".to_owned()),
        (None, Some(service)) => (String::new(), service.unit.clone()),
        (None, None) => bail!("Caddy runs without a systemd service on this server"),
    };
    let original = instance.config.text.as_deref().unwrap_or_default();
    let spec = configurations::Spec {
        path: instance.config.target.clone(),
        kind: configurations::Kind::Caddy,
        service,
        health_url: health_url.trim().into(),
        container,
        local_probe: true,
        crlf: original.contains("\r\n"),
        ..Default::default()
    };
    configurations::Job::publish(spec, content)?.template()
}

/// For a Caddy container from an App Center Compose project made before
/// the template mounted the Caddyfile: the task that moves it onto the mount.
/// None when the project's Compose file was changed by hand.
pub fn caddyfile_mount(instance: &Instance) -> Option<Result<Template>> {
    let container = instance.docker.as_ref()?;
    if container.mounted || container.manifest.is_empty() {
        return None;
    }
    let definition: crate::compose_apps::Definition =
        serde_json::from_str(&container.manifest).ok()?;
    if definition.kind != crate::compose_apps::Kind::Caddy
        || container.project != format!("arcnix-{}", definition.name)
    {
        return None;
    }
    let task = definition.mount_caddyfile(&container.compose_sha256);
    task.is_ok().then_some(task)
}

/// The address the first site of `text` most likely answers on, for the
/// health check. Empty for a container, whose sites usually can't be reached
/// by name from the server; the check is then that the container keeps
/// running.
pub fn health_address(instance: &Instance, text: &str) -> String {
    if instance.docker.is_some() {
        return String::new();
    }
    match caddy_config::structure(text) {
        Ok(structure) => structure
            .sites()
            .map(caddy_config::health_address)
            .find(|a| !a.is_empty())
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// The command that formats an uploaded Caddyfile with `caddy fmt`, as the
/// SSH account, and removes the upload.
pub fn format_command(instance: &Instance, upload: &str) -> Result<String> {
    checked(instance)?;
    checked_path(upload)?;
    let file = quote(upload);
    let folder = quote(upload.rsplit_once('/').map_or("/", |(folder, _)| folder));
    let run = match &instance.docker {
        Some(container) => {
            ensure!(
                container.running(),
                "Start the container to format its Caddyfile"
            );
            format!(
                "docker exec -i {} caddy fmt - < {file}",
                quote(&container.id)
            )
        }
        None => format!("caddy fmt {file}"),
    };
    Ok(format!(
        "# arcnix:caddy:format\n{PATHS}\ntrap \"rm -rf -- {folder}\" EXIT\n{run}"
    ))
}

/// Formats `text` with the instance's own `caddy fmt`. The result is shown
/// for the operator to accept; nothing on the server changes.
pub fn format(session: &RemoteSession, instance: &Instance, text: &str) -> Result<String> {
    ensure!(
        text.len() <= configurations::LIMIT,
        "The Caddyfile is too large"
    );
    let made = session.exec("# arcnix:caddy:format-folder\nset -eu\numask 077\nmktemp -d")?;
    ensure!(
        made.exit_code == 0,
        "Cannot create a private folder for formatting"
    );
    let folder = made.stdout.trim().to_owned();
    checked_path(&folder)?;
    let upload = format!("{folder}/candidate");
    let result = (|| {
        session.put_private_task_file(&folder, "candidate", text.as_bytes())?;
        let output = crate::server_apps::execute(
            session,
            &format_command(instance, &upload)?,
            configurations::LIMIT * 2,
        )?;
        ensure!(
            output.exit_code == 0,
            "caddy fmt failed: {}",
            output.stderr.trim()
        );
        Ok(output.stdout)
    })();
    if result.is_err() {
        let _ = session.exec(&format!("rm -rf -- {}", quote(&folder)));
    }
    result
}

/// The HTTPS sites of an instance whose served certificate can be checked
/// from the server: names Caddy manages a certificate for, on port 443 or a
/// container's published 443.
pub fn certificate_probes(instance: &Instance) -> Vec<crate::nginx::Probe> {
    let port = match &instance.docker {
        None => Some(443),
        Some(container) => container.ports.iter().find_map(|p| {
            let (host, inside) = p.rsplit_once(':')?;
            (inside.split('/').next() == Some("443"))
                .then(|| host.rsplit(':').next()?.parse().ok())
                .flatten()
        }),
    };
    let (Some(port), Some(Ok(structure))) = (port, instance.structure()) else {
        return vec![];
    };
    let mut names = Vec::new();
    for site in structure.sites() {
        for address in &site.addresses {
            let host = address.strip_prefix("https://").unwrap_or(address);
            if address.starts_with("http://") || host.contains(['*', '{', '/']) {
                continue;
            }
            let (name, explicit) = match host.rsplit_once(':') {
                Some((name, port)) => (name, Some(port)),
                None => (host, None),
            };
            if name.contains('.')
                && name.parse::<std::net::IpAddr>().is_err()
                && explicit.is_none_or(|p| p == "443")
                && crate::nginx_config::check_names(name).is_ok()
                && !names.contains(&name.to_owned())
            {
                names.push(name.to_owned());
            }
        }
    }
    names
        .into_iter()
        .take(50)
        .map(|name| crate::nginx::Probe { name, port })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn output() -> String {
        serde_json::json!({
            "version": 1,
            "docker_error": "",
            "instances": [
                {
                    "version": "2.6.2",
                    "service": {"unit": "caddy.service", "active": "active", "sub": "running", "enabled": "enabled"},
                    "docker": null,
                    "config": {"path": "/etc/caddy/Caddyfile", "target": "/etc/caddy/Caddyfile", "text": "shop.example.com {\n\treverse_proxy localhost:8080\n}\n", "error": ""}
                },
                {
                    "version": "2.8.4",
                    "service": null,
                    "docker": {"id": ID, "name": "web-caddy-1", "image": "caddy:2-alpine", "state": "running", "uptime": 60,
                               "restart": "unless-stopped", "project": "web", "service": "caddy", "directory": "/home/a/web",
                               "ports": ["8443:443/tcp", "8080:80/tcp"], "mounted": true, "whole": true},
                    "config": {"path": "/etc/caddy/Caddyfile", "target": "/home/a/web/Caddyfile", "text": ":80 {\n\troot * /usr/share/caddy\n\tfile_server\n}\napp.example.com {\n\treverse_proxy app:3000\n}\n", "error": ""}
                },
                {
                    "version": "",
                    "service": null,
                    "docker": {"id": ID.replace('0', "f"), "name": "baked", "image": "caddy", "state": "exited", "uptime": null,
                               "restart": "no", "project": "", "service": "", "directory": "", "ports": [], "mounted": false, "whole": false},
                    "config": {"path": "/etc/caddy/Caddyfile", "target": "", "text": null, "error": "stopped"}
                }
            ]
        })
        .to_string()
    }

    #[test]
    fn parses_instances() {
        let reading = parse(&output()).unwrap();
        let keys: Vec<String> = reading.instances.iter().map(Instance::key).collect();
        assert_eq!(keys, ["server", "docker:baked", "docker:web-caddy-1"]);
        let host = &reading.instances[0];
        assert!(host.running() && host.editable());
        assert_eq!(
            health_address(host, host.config.text.as_deref().unwrap()),
            "https://shop.example.com/"
        );
        let baked = &reading.instances[1];
        assert!(!baked.running() && !baked.editable());
        let web = &reading.instances[2];
        assert!(web.running() && web.editable());
        assert_eq!(health_address(web, ":80 {\n}\n"), "");
        assert_eq!(
            certificate_probes(web),
            [crate::nginx::Probe {
                name: "app.example.com".into(),
                port: 8443
            }]
        );
        assert_eq!(certificate_probes(host)[0].port, 443);
    }

    #[test]
    fn rejects_unsafe_readings() {
        let changed = |edit: &dyn Fn(&mut serde_json::Value)| {
            let mut value: serde_json::Value = serde_json::from_str(&output()).unwrap();
            edit(&mut value);
            value.to_string()
        };
        assert!(
            parse(&changed(
                &|v| v["instances"][1]["config"]["target"] = "/srv/../etc/shadow".into()
            ))
            .is_err()
        );
        assert!(
            parse(&changed(
                &|v| v["instances"][0]["config"]["path"] = "relative".into()
            ))
            .is_err()
        );
        assert!(
            parse(&changed(
                &|v| v["instances"][1]["docker"]["name"] = "a b".into()
            ))
            .is_err()
        );
        assert!(parse(&output().replace(ID, "not-an-id")).is_err());
        assert!(parse(&output().replace("\"version\":1", "\"version\":9")).is_err());
        assert!(parse(&output().replace("caddy.service", "caddy;reboot")).is_err());
    }

    #[test]
    fn offers_the_caddyfile_mount_only_for_untouched_projects() {
        let definition = crate::compose_apps::Definition {
            name: "web".into(),
            kind: crate::compose_apps::Kind::Caddy,
            image: "caddy:2-alpine".into(),
            ..Default::default()
        };
        let legacy = definition.yaml_without_caddyfile().unwrap();
        let mut reading = parse(&output()).unwrap();
        let web = &mut reading.instances[2];
        let container = web.docker.as_mut().unwrap();
        container.mounted = false;
        container.project = "arcnix-web".into();
        container.manifest = serde_json::to_string(&definition).unwrap();
        container.compose_sha256 = configurations::hash(legacy.as_bytes());
        let task = caddyfile_mount(web).unwrap().unwrap();
        assert!(task.snippet.command.contains("arcnix:compose:caddyfile"));
        // A Compose file changed by hand, or another project, gets nothing.
        web.docker.as_mut().unwrap().compose_sha256 = "0".repeat(64);
        assert!(caddyfile_mount(web).is_none());
        web.docker.as_mut().unwrap().compose_sha256 = configurations::hash(legacy.as_bytes());
        web.docker.as_mut().unwrap().project = "other".into();
        assert!(caddyfile_mount(web).is_none());
        assert!(caddyfile_mount(&reading.instances[0]).is_none());
    }

    #[test]
    fn builds_control_tasks() {
        let reading = parse(&output()).unwrap();
        let host = &reading.instances[0];
        let reload = control(host, Control::Reload).unwrap();
        let command = &reload.snippet.command;
        assert!(
            command.contains("caddy validate --adapter caddyfile --config '/etc/caddy/Caddyfile'")
        );
        assert!(
            command.find("caddy validate").unwrap()
                < command.find("systemctl reload 'caddy.service'").unwrap()
        );
        assert!(command.contains("HOME=\"$arcnix_home\""));
        let web = &reading.instances[2];
        let restart = control(web, Control::Restart).unwrap();
        assert!(
            restart
                .snippet
                .command
                .contains(&format!("docker restart '{ID}'"))
        );
        assert!(restart.snippet.description.starts_with("web-caddy-1 · "));
        let mut bare = host.clone();
        bare.service = None;
        assert!(control(&bare, Control::Reload).is_err());
    }

    #[test]
    fn publishes_through_the_validated_publisher() {
        let reading = parse(&output()).unwrap();
        let web = &reading.instances[2];
        let template = publish(web, ":80 {\n\trespond hi\n}\n", "").unwrap();
        let job = template.configuration.as_ref().unwrap();
        assert_eq!(job.record.spec.kind, configurations::Kind::Caddy);
        assert_eq!(job.record.spec.path, "/home/a/web/Caddyfile");
        assert_eq!(job.record.spec.container, ID);
        let host = &reading.instances[0];
        let template = publish(
            host,
            "a.example.com {\n\trespond hi\n}\n",
            "https://a.example.com/",
        )
        .unwrap();
        let spec = &template.configuration.as_ref().unwrap().record.spec;
        assert!(spec.container.is_empty() && spec.local_probe);
        assert_eq!(spec.service, "caddy.service");
        // Broken structure and unmounted files are refused before review.
        assert!(publish(host, "a {\n", "").is_err());
        assert!(publish(&reading.instances[1], ":80 {\n}\n", "").is_err());
    }

    #[test]
    fn formats_uploads_without_leaving_them() {
        let reading = parse(&output()).unwrap();
        let command = format_command(&reading.instances[0], "/tmp/tmp.abc/candidate").unwrap();
        assert!(command.contains("trap \"rm -rf -- '/tmp/tmp.abc'\" EXIT"));
        assert!(command.contains("caddy fmt '/tmp/tmp.abc/candidate'"));
        let command = format_command(&reading.instances[2], "/tmp/tmp.abc/candidate").unwrap();
        assert!(command.contains(&format!(
            "docker exec -i '{ID}' caddy fmt - < '/tmp/tmp.abc/candidate'"
        )));
        assert!(format_command(&reading.instances[1], "/tmp/x/candidate").is_err());
    }
}
