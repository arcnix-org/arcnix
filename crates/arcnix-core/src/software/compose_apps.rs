//! Reproducible Compose applications, installed by the existing server task runner.
use anyhow::{Result, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::automation::operations::Snippet;
use crate::automation::remote_tasks::quote as q;
use crate::automation::scripts::Template;
use crate::connection::remote::RemoteSession;
use crate::maintenance::configurations;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Nginx,
    Redis,
    Caddy,
}
impl Kind {
    pub const ALL: [Self; 3] = [Self::Nginx, Self::Redis, Self::Caddy];
    pub fn label(self) -> &'static str {
        match self {
            Self::Nginx => "Nginx",
            Self::Redis => "Redis",
            Self::Caddy => "Caddy",
        }
    }
    pub fn image(self) -> &'static str {
        match self {
            Self::Nginx => "nginx:stable-alpine",
            Self::Redis => "redis:alpine",
            Self::Caddy => "caddy:2-alpine",
        }
    }
    pub fn port(self) -> u16 {
        if self == Self::Redis { 6379 } else { 80 }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    pub version: u8,
    pub name: String,
    pub kind: Kind,
    pub image: String,
    pub address: String,
    pub port: u16,
}
impl Default for Definition {
    fn default() -> Self {
        Self {
            version: 1,
            name: "nginx".into(),
            kind: Kind::Nginx,
            image: Kind::Nginx.image().into(),
            address: "127.0.0.1".into(),
            port: 8080,
        }
    }
}
/// The Caddyfile a new Caddy project starts with: the image's own default
/// page, which the Caddy app's form can edit.
pub const STARTER_CADDYFILE: &str = "# Caddy reads this file from the Compose project folder.\n# Edit it in the Caddy app, which checks it before reloading Caddy.\n:80 {\n\troot * /usr/share/caddy\n\tfile_server\n}\n";

const CADDYFILE_MOUNT: &str = "      - type: bind\n        source: ./Caddyfile\n        target: /etc/caddy/Caddyfile\n        read_only: true\n";

pub const SHELL: &str = r#"set -eu
if ! command -v docker >/dev/null 2>&1 && test -x /snap/bin/docker; then export PATH="$PATH:/snap/bin"; fi
command -v docker >/dev/null
command -v timeout >/dev/null
unset DOCKER_HOST DOCKER_CONTEXT DOCKER_TLS_VERIFY DOCKER_CERT_PATH COMPOSE_FILE COMPOSE_PROJECT_NAME COMPOSE_PROFILES
arcnix_runtime="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
if [ -S "$arcnix_runtime/docker.sock" ]; then arcnix_socket="unix://$arcnix_runtime/docker.sock"; else arcnix_socket='unix:///var/run/docker.sock'; fi
case "$HOME" in /*) ;; *) exit 1;; esac
arcnix_base="$HOME/.arcnix/apps"
test ! -L "$HOME/.arcnix"
test ! -L "$arcnix_base"
"#;
impl Definition {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.version == 1, "Unsupported Compose application version");
        crate::automation::startup_services::validate_name(&self.name)?;
        ensure!(
            !self.image.is_empty()
                && self.image.len() <= 256
                && !self.image.starts_with('-')
                && self
                    .image
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._/:@-".contains(&b)),
            "Invalid container image reference"
        );
        let address: self::IpAddress = self.address.parse()?;
        ensure!(self.port > 0, "Enter a host port between 1 and 65535");
        ensure!(
            self.kind != Kind::Redis || address.is_loopback(),
            "Redis templates bind only to loopback; configure authentication before publishing externally"
        );
        Ok(())
    }
    pub fn yaml(&self) -> Result<String> {
        self.yaml_with(true)
    }
    /// The Compose file as Arcnix wrote it before Caddy projects mounted
    /// their Caddyfile; such a project can be moved to the mount.
    pub fn yaml_without_caddyfile(&self) -> Result<String> {
        self.yaml_with(false)
    }
    fn yaml_with(&self, caddyfile: bool) -> Result<String> {
        self.validate()?;
        let host = if self.address.contains(':') {
            format!("[{}]", self.address)
        } else {
            self.address.clone()
        };
        let mapping = serde_json::to_string(&format!("{host}:{}:{}", self.port, self.kind.port()))?;
        let image = serde_json::to_string(&self.image)?;
        let extra=match self.kind {
            Kind::Nginx=>"    volumes:\n      - type: bind\n        source: ./html\n        target: /usr/share/nginx/html\n        read_only: true\n".to_owned(),
            Kind::Redis=>"    command: [\"redis-server\", \"--appendonly\", \"yes\"]\n    volumes:\n      - app-data:/data\n".into(),
            Kind::Caddy if caddyfile=>format!("    volumes:\n{CADDYFILE_MOUNT}      - app-data:/data\n      - app-config:/config\n"),
            Kind::Caddy=>"    volumes:\n      - app-data:/data\n      - app-config:/config\n".into(),
        };
        let volumes = match self.kind {
            Kind::Nginx => "",
            Kind::Redis => "volumes:\n  app-data: {}\n",
            Kind::Caddy => "volumes:\n  app-data: {}\n  app-config: {}\n",
        };
        Ok(format!(
            "services:\n  application:\n    image: {image}\n    restart: unless-stopped\n    ports:\n      - {mapping}\n{extra}{volumes}"
        ))
    }
    pub fn install(&self) -> Result<Template> {
        let yaml = self.yaml()?;
        let manifest = serde_json::to_string(self)?;
        let caddyfile;
        let html = match self.kind {
            Kind::Nginx => {
                "mkdir -m 755 \"$arcnix_dir/html\"\nprintf '<!doctype html><title>Arcnix</title><h1>Nginx is ready</h1>\\n' > \"$arcnix_dir/html/index.html\"\nchmod 644 \"$arcnix_dir/html/index.html\""
            }
            Kind::Caddy => {
                caddyfile = format!(
                    "printf '%s' {} | base64 -d > \"$arcnix_dir/Caddyfile\"\nchmod 644 \"$arcnix_dir/Caddyfile\"",
                    q(&STANDARD.encode(STARTER_CADDYFILE))
                );
                &caddyfile
            }
            Kind::Redis => "",
        };
        install_task(
            &self.name,
            &yaml,
            "arcnix.json",
            &manifest,
            html,
            format!("Install {} with Compose", self.kind.label()),
        )
    }
}
/// The task that creates `~/.arcnix/apps/<name>` with its Compose file and
/// manifest, checks the file and starts the project. It refuses a name that
/// is already used.
pub(crate) fn install_task(
    name: &str,
    yaml: &str,
    manifest_file: &str,
    manifest: &str,
    extra: &str,
    title: String,
) -> Result<Template> {
    crate::automation::startup_services::validate_name(name)?;
    ensure!(
        matches!(manifest_file, "arcnix.json" | "arcnix-container.json"),
        "Invalid Compose manifest"
    );
    let script = format!(
        r#"# arcnix:compose:install
{SHELL}
umask 077
timeout -k 2s 15s docker --host "$arcnix_socket" compose version --short
mkdir -p "$arcnix_base"
arcnix_dir="$arcnix_base/{name}"
mkdir -m 700 "$arcnix_dir"
printf '%s' {yaml} | base64 -d > "$arcnix_dir/.compose.yaml.tmp"
mv -fT "$arcnix_dir/.compose.yaml.tmp" "$arcnix_dir/compose.yaml"
printf '%s' {manifest} | base64 -d > "$arcnix_dir/.{manifest_file}.tmp"
{extra}
mv -fT "$arcnix_dir/.{manifest_file}.tmp" "$arcnix_dir/{manifest_file}"
cd "$arcnix_dir"
if ! timeout -k 5s 900s docker --host "$arcnix_socket" compose --project-name 'arcnix-{name}' --file compose.yaml config --quiet; then
  # Nothing was started; leave no folder behind, so the name can be used again.
  cd "$arcnix_base"
  rm -rf -- "$arcnix_dir"
  printf 'Compose refused the file; the project folder was removed\n' >&2
  exit 1
fi
timeout -k 5s 900s docker --host "$arcnix_socket" compose --project-name 'arcnix-{name}' --file compose.yaml up --detach --no-build --wait --wait-timeout 120
printf 'ARCNIX_COMPOSE_INSTALLED_V1\n'
"#,
        yaml = q(&STANDARD.encode(yaml)),
        manifest = q(&STANDARD.encode(manifest))
    );
    template(title, script)
}
type IpAddress = std::net::IpAddr;
fn template(name: String, command: String) -> Result<Template> {
    crate::automation::operations::validate_command(&command)?;
    Ok(Template::custom(Snippet {parameters:vec![],id:"builtin:compose-application".into(),name,description:"Compose application in ~/.arcnix/apps; image pulls and deployment run on the server. Persistent volumes remain under Docker management.".into(),command,administrator:false}))
}
/// What a project was made from: an App Center template, or any image.
#[derive(Clone, Debug)]
pub enum Manifest {
    Template(Definition),
    Container(crate::software::container_app::ContainerApp),
}
impl Manifest {
    pub fn name(&self) -> &str {
        match self {
            Self::Template(d) => &d.name,
            Self::Container(c) => &c.name,
        }
    }
    pub fn image(&self) -> &str {
        match self {
            Self::Template(d) => &d.image,
            Self::Container(c) => &c.image,
        }
    }
    /// The App Center template, for projects made from one.
    pub fn kind(&self) -> Option<Kind> {
        match self {
            Self::Template(d) => Some(d.kind),
            Self::Container(_) => None,
        }
    }
    /// The first published address, such as `127.0.0.1:8080`.
    pub fn address(&self) -> String {
        match self {
            Self::Template(d) if d.address.contains(':') => format!("[{}]:{}", d.address, d.port),
            Self::Template(d) => format!("{}:{}", d.address, d.port),
            Self::Container(c) => c.address(),
        }
    }
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Template(d) => d.validate(),
            Self::Container(c) => c.validate(),
        }
    }
}
#[derive(Clone, Debug)]
pub struct Project {
    pub definition: Manifest,
    pub yaml: String,
    pub digest: String,
}
#[derive(Clone, Debug, Default)]
pub struct Projects {
    pub root: String,
    pub entries: Vec<Project>,
}
pub fn list_command() -> String {
    format!(
        r#"# arcnix:compose:list
{SHELL}
printf 'ARCNIX_COMPOSE_V1\n'
printf '%s' "$arcnix_base" | base64 -w 0
printf '\n'
if [ -d "$arcnix_base" ]; then
 for arcnix_dir in "$arcnix_base"/*; do
  [ -d "$arcnix_dir" ] && [ ! -L "$arcnix_dir" ] || continue
  [ -f "$arcnix_dir/compose.yaml" ] && [ ! -L "$arcnix_dir/compose.yaml" ] || continue
  if [ -f "$arcnix_dir/arcnix.json" ] && [ ! -L "$arcnix_dir/arcnix.json" ]; then
   printf 'ARCNIX_PROJECT\n'
   head -c 4097 "$arcnix_dir/arcnix.json" | base64 -w 0; printf '\n'
  elif [ -f "$arcnix_dir/arcnix-container.json" ] && [ ! -L "$arcnix_dir/arcnix-container.json" ]; then
   printf 'ARCNIX_CONTAINER\n'
   printf '%s' "${{arcnix_dir##*/}}" | base64 -w 0; printf '\n'
   head -c 8193 "$arcnix_dir/arcnix-container.json" | base64 -w 0; printf '\n'
  else
   continue
  fi
  head -c 16385 "$arcnix_dir/compose.yaml" | base64 -w 0; printf '\n'
 done
fi
printf 'ARCNIX_COMPOSE_END\n'
"#
    )
}
pub fn parse(text: &str) -> Result<Projects> {
    ensure!(
        text.len() <= 2 * 1024 * 1024,
        "Compose project list exceeds the size limit"
    );
    let mut lines = text.lines();
    ensure!(
        lines.next() == Some("ARCNIX_COMPOSE_V1"),
        "Invalid Compose project response"
    );
    let root = String::from_utf8(STANDARD.decode(lines.next().unwrap_or_default())?)?;
    ensure!(
        root.starts_with('/') && !root.chars().any(char::is_control),
        "Invalid Compose project root"
    );
    let mut result = Projects {
        root,
        entries: vec![],
    };
    let mut seen = std::collections::HashSet::new();
    loop {
        match lines.next() {
            Some("ARCNIX_COMPOSE_END") => {
                ensure!(
                    lines.next().is_none(),
                    "Unexpected Compose response trailer"
                );
                break;
            }
            Some(marker @ ("ARCNIX_PROJECT" | "ARCNIX_CONTAINER")) => {
                ensure!(result.entries.len() < 200, "Too many Compose projects");
                // Container projects also name their folder.
                let folder = if marker == "ARCNIX_CONTAINER" {
                    let folder = STANDARD.decode(
                        lines
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("Incomplete Compose project"))?,
                    )?;
                    String::from_utf8(folder).unwrap_or_default()
                } else {
                    String::new()
                };
                let manifest = STANDARD.decode(
                    lines
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("Incomplete Compose project"))?,
                )?;
                let yaml = STANDARD.decode(
                    lines
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("Incomplete Compose project"))?,
                )?;
                let fits = yaml.len() <= 16384;
                let definition = if marker == "ARCNIX_PROJECT" {
                    ensure!(
                        fits && manifest.len() <= 4096,
                        "Compose project is too large"
                    );
                    let definition: Definition = serde_json::from_slice(&manifest)?;
                    definition.validate()?;
                    Manifest::Template(definition)
                } else {
                    // A project from a later Arcnix, one edited by hand into
                    // something invalid, too large or a copy of another
                    // folder, is left out, not an error. Actions find a
                    // project by name, so it must match its folder.
                    if !fits || manifest.len() > 8192 {
                        continue;
                    }
                    match crate::software::container_app::parse_manifest(&manifest) {
                        Ok(Some(app)) if app.name == folder && !seen.contains(&app.name) => {
                            Manifest::Container(app)
                        }
                        _ => continue,
                    }
                };
                // A container project listed earlier under an App Center
                // project's name is left out, whichever folder came first.
                if matches!(definition, Manifest::Template(_))
                    && let Some(index) = result.entries.iter().position(|p| {
                        matches!(p.definition, Manifest::Container(_))
                            && p.definition.name() == definition.name()
                    })
                {
                    result.entries.remove(index);
                    seen.remove(definition.name());
                }
                ensure!(
                    seen.insert(definition.name().to_owned()),
                    "Duplicate Compose project name"
                );
                let digest = format!("{:x}", Sha256::digest(&yaml));
                result.entries.push(Project {
                    definition,
                    yaml: String::from_utf8(yaml)?,
                    digest,
                });
            }
            _ => anyhow::bail!("Incomplete Compose project response"),
        }
    }
    Ok(result)
}
pub fn list(remote: &RemoteSession) -> Result<Projects> {
    let out = crate::desktop::server_apps::execute(remote, &list_command(), 2 * 1024 * 1024)?;
    ensure!(
        out.exit_code == 0,
        "Compose projects cannot be read: {}",
        out.stderr.trim()
    );
    parse(&out.stdout)
}
#[derive(Clone, Copy)]
pub enum Action {
    Apply,
    /// Pull newer images, then recreate what changed.
    Update,
    Stop,
    Restart,
    Remove,
}
pub fn action(project: &Project, action: Action) -> Result<Template> {
    project.definition.validate()?;
    ensure!(
        project.digest.len() == 64 && project.digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid Compose file digest"
    );
    let name = project.definition.name();
    let verb = match action {
        Action::Apply | Action::Update => "up --detach --no-build --wait --wait-timeout 120",
        Action::Stop => "stop --timeout 10",
        Action::Restart => "restart --timeout 10",
        Action::Remove => "down --timeout 10",
    };
    let pull = match action {
        Action::Update => format!(
            "timeout -k 5s 1800s docker --host \"$arcnix_socket\" compose --project-name 'arcnix-{name}' --file compose.yaml pull\n"
        ),
        _ => String::new(),
    };
    let archive = match action {
        Action::Remove => format!(
            "cd \"$arcnix_base\"\narchive=$(mktemp -d \"$arcnix_base/.removed-{name}.XXXXXX\")\nmv -T -- \"$arcnix_dir\" \"$archive/project\"\nprintf 'Project files saved at %s\\n' \"$archive/project\""
        ),
        _ => String::new(),
    };
    let script = format!(
        r#"# arcnix:compose:manage
{SHELL}
arcnix_dir="$arcnix_base/{name}"
test -d "$arcnix_dir" && test ! -L "$arcnix_dir"
test -f "$arcnix_dir/compose.yaml" && test ! -L "$arcnix_dir/compose.yaml"
arcnix_digest=$(sha256sum "$arcnix_dir/compose.yaml" | cut -d' ' -f1)
test "$arcnix_digest" = '{digest}' || {{ printf 'Compose file changed; refresh and review again\n' >&2; exit 1; }}
cd "$arcnix_dir"
{pull}timeout -k 5s 900s docker --host "$arcnix_socket" compose --project-name 'arcnix-{name}' --file compose.yaml {verb}
{archive}
"#,
        digest = project.digest
    );
    template(
        format!(
            "Compose {name}: {}",
            match action {
                Action::Apply => "apply",
                Action::Update => "pull newer images and recreate",
                Action::Stop => "stop",
                Action::Restart => "restart",
                Action::Remove => "remove and keep volumes, images and project files",
            }
        ),
        script,
    )
}
impl Definition {
    /// Moves a Caddy project made before the Caddyfile mount onto it: copies
    /// the Caddyfile the container reads into the project folder (or writes
    /// the starter file if it can't), writes the new Compose file and
    /// recreates the container. Refused if the Compose file is no longer the
    /// one Arcnix wrote, which `digest` (its SHA-256) pins.
    pub fn mount_caddyfile(&self, digest: &str) -> Result<Template> {
        ensure!(
            self.kind == Kind::Caddy,
            "Only Caddy projects mount a Caddyfile"
        );
        ensure!(
            digest == configurations::hash(self.yaml_without_caddyfile()?.as_bytes()),
            "The Compose file was changed by hand; add the Caddyfile mount to it yourself"
        );
        let name = &self.name;
        let script = format!(
            r#"# arcnix:compose:caddyfile
{SHELL}
umask 022
arcnix_dir="$arcnix_base/{name}"
test -d "$arcnix_dir" && test ! -L "$arcnix_dir"
test -f "$arcnix_dir/compose.yaml" && test ! -L "$arcnix_dir/compose.yaml"
arcnix_digest=$(sha256sum "$arcnix_dir/compose.yaml" | cut -d' ' -f1)
test "$arcnix_digest" = '{digest}' || {{ printf 'Compose file changed; refresh and review again
' >&2; exit 1; }}
cd "$arcnix_dir"
if [ ! -e Caddyfile ]; then
  if ! timeout -k 5s 60s docker --host "$arcnix_socket" compose --project-name 'arcnix-{name}' --file compose.yaml cp application:/etc/caddy/Caddyfile ./Caddyfile; then
    rm -f Caddyfile
    printf '%s' {starter} | base64 -d > Caddyfile
    printf 'The container had no Caddyfile to copy; wrote the starter file
'
  fi
  chmod 644 Caddyfile
fi
test -f Caddyfile && test ! -L Caddyfile
cp -p compose.yaml .compose.yaml.before
printf '%s' {yaml} | base64 -d > .compose.yaml.tmp
mv -fT .compose.yaml.tmp compose.yaml
if ! timeout -k 5s 900s docker --host "$arcnix_socket" compose --project-name 'arcnix-{name}' --file compose.yaml config --quiet; then
  mv -fT .compose.yaml.before compose.yaml
  printf 'Compose refused the new file; the old one was put back
' >&2
  exit 1
fi
rm -f .compose.yaml.before
timeout -k 5s 900s docker --host "$arcnix_socket" compose --project-name 'arcnix-{name}' --file compose.yaml up --detach --no-build --wait --wait-timeout 120
printf 'Caddy now reads %s
' "$arcnix_dir/Caddyfile"
"#,
            starter = q(&STANDARD.encode(STARTER_CADDYFILE)),
            yaml = q(&STANDARD.encode(self.yaml()?)),
        );
        template(
            format!("Compose {name}: mount the Caddyfile from the project folder"),
            script,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn caddy_projects_mount_their_caddyfile() {
        let caddy = Definition {
            name: "web".into(),
            kind: Kind::Caddy,
            image: Kind::Caddy.image().into(),
            ..Default::default()
        };
        let yaml = caddy.yaml().unwrap();
        assert!(yaml.contains("        source: ./Caddyfile\n        target: /etc/caddy/Caddyfile\n        read_only: true\n"));
        assert!(yaml.contains("app-data:/data") && yaml.contains("app-config:/config"));
        let legacy = caddy.yaml_without_caddyfile().unwrap();
        assert!(!legacy.contains("Caddyfile"));
        let install = caddy.install().unwrap().snippet.command;
        assert!(install.contains(&STANDARD.encode(STARTER_CADDYFILE)));
        assert!(install.contains("chmod 644 \"$arcnix_dir/Caddyfile\""));
        // The starter file is a simple site the Caddy app's form can edit.
        let starter = crate::software::caddy_config::structure(STARTER_CADDYFILE).unwrap();
        assert!(starter.sites().next().unwrap().simple.is_some());

        let moved = caddy
            .mount_caddyfile(&configurations::hash(legacy.as_bytes()))
            .unwrap()
            .snippet
            .command;
        assert!(moved.contains(&configurations::hash(legacy.as_bytes())));
        assert!(moved.contains("cp application:/etc/caddy/Caddyfile ./Caddyfile"));
        assert!(moved.find("config --quiet").unwrap() < moved.find("up --detach").unwrap());
        assert!(
            caddy
                .mount_caddyfile(&configurations::hash(yaml.as_bytes()))
                .is_err()
        );
        let nginx = Definition::default();
        assert!(
            nginx
                .mount_caddyfile(&configurations::hash(nginx.yaml().unwrap().as_bytes()))
                .is_err()
        );
    }
    #[test]
    fn compose_definitions_are_closed_and_deployments_are_server_owned() {
        let d = Definition::default();
        assert!(d.yaml().unwrap().contains("restart: unless-stopped"));
        let task = d.install().unwrap();
        assert!(!task.snippet.administrator);
        assert!(task.snippet.command.contains("--no-build"));
        assert!(!task.snippet.command.contains(" down "));
        assert!(
            Definition {
                name: "../escape".into(),
                ..d.clone()
            }
            .install()
            .is_err()
        );
        assert!(
            Definition {
                kind: Kind::Redis,
                address: "0.0.0.0".into(),
                ..d
            }
            .install()
            .is_err()
        );
    }

    #[test]
    fn container_projects_are_listed_and_later_versions_skipped() {
        let b64 = |s: &str| STANDARD.encode(s);
        let template = serde_json::to_string(&Definition::default()).unwrap();
        let app = |name: &str| {
            serde_json::to_string(&crate::software::container_app::ContainerApp {
                name: name.into(),
                image: "redis:7".into(),
                ..Default::default()
            })
            .unwrap()
        };
        let container = |folder: &str, manifest: &str| {
            format!(
                "ARCNIX_CONTAINER\n{}\n{}\n{}\n",
                b64(folder),
                b64(manifest),
                b64("services: {}\n")
            )
        };
        let text = format!(
            "ARCNIX_COMPOSE_V1\n{}\nARCNIX_PROJECT\n{}\n{}\n{}{}{}{}{}ARCNIX_COMPOSE_END\n",
            b64("/home/u/.arcnix/apps"),
            b64(&template),
            b64("services: {}\n"),
            container("redis", &app("redis")),
            // A later version, a copied folder, a name taken by another
            // project and an oversized manifest are each left out.
            container("future", r#"{"version": 2, "name": "future"}"#),
            container("redis-copy", &app("redis")),
            container("nginx", &app("nginx")),
            container("big", &format!("{}{}", app("big"), " ".repeat(9000))),
        );
        let projects = parse(&text).unwrap();
        let names: Vec<_> = projects
            .entries
            .iter()
            .map(|p| p.definition.name())
            .collect();
        assert_eq!(names, ["nginx", "redis"]);
        assert_eq!(projects.entries[0].definition.kind(), Some(Kind::Nginx));
        assert_eq!(projects.entries[1].definition.kind(), None);
        assert_eq!(projects.entries[1].definition.image(), "redis:7");
        assert!(list_command().contains("arcnix-container.json"));
        // An App Center project listed after a container project of the same
        // name replaces it instead of failing the list.
        let text = format!(
            "ARCNIX_COMPOSE_V1\n{}\n{}ARCNIX_PROJECT\n{}\n{}\nARCNIX_COMPOSE_END\n",
            b64("/home/u/.arcnix/apps"),
            container("nginx", &app("nginx")),
            b64(&template),
            b64("services: {}\n"),
        );
        let projects = parse(&text).unwrap();
        assert_eq!(projects.entries.len(), 1);
        assert_eq!(projects.entries[0].definition.kind(), Some(Kind::Nginx));
    }

    #[test]
    fn updating_a_project_pulls_before_recreating_it() {
        let d = Definition::default();
        let project = Project {
            yaml: d.yaml().unwrap(),
            digest: "a".repeat(64),
            definition: Manifest::Template(d),
        };
        let command = action(&project, Action::Update).unwrap().snippet.command;
        let pull = command.find("compose.yaml pull").expect("pulls");
        let up = command.find("compose.yaml up --detach").expect("recreates");
        assert!(pull < up, "{command}");
        assert!(
            !action(&project, Action::Apply)
                .unwrap()
                .snippet
                .command
                .contains("compose.yaml pull")
        );
    }
}
