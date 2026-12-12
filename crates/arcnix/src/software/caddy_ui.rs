//! The Caddy app: status, the Caddyfile and its sites, for Caddy on the server
//! and in Docker containers.
//!
//! The Caddyfile is edited as text. Sites written in one of the two simple
//! shapes (`reverse_proxy`, or `root` with `file_server`) also open in a
//! form, which rewrites only that block of the text being edited. Nothing
//! changes on the server until the text is published, as a reviewed task that
//! validates it, reloads Caddy and puts the old file back if the site stops
//! answering. `caddy fmt` suggests a formatted text that is used only when
//! the operator accepts it.
use std::rc::Rc;

use arcnix_core::maintenance::configurations;
use arcnix_core::software::caddy::{self, Control, Instance};
use arcnix_core::software::caddy_config::{self, Block, Simple, Site, Structure};
use arcnix_core::software::nginx::Certificates;

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::icon_action;
use crate::server_apps_worker::{Action as AppAction, Reply};
use crate::*;

#[derive(Clone, Default)]
pub(crate) struct Editor {
    /// The instance the text belongs to.
    instance: String,
    /// The live text when the editor opened or was last published.
    original: String,
    text: String,
    health: String,
    /// The health address was typed by the operator, so changes to the text
    /// no longer pick it.
    health_typed: bool,
    /// The text read as a Caddyfile, kept with the text it came from.
    parsed: Option<std::result::Result<Structure, String>>,
    error: String,
    /// Why the last publication failed, from the server.
    failure: String,
    /// What `caddy fmt` suggests, until it is used or dismissed.
    formatted: Option<String>,
    /// Whether this instance runs in a container, for the health address.
    container: bool,
}

impl Editor {
    /// Replaces the text, reading it again and following it with the health
    /// address unless the operator typed one.
    fn set_text(&mut self, text: String) {
        self.parsed = Some(caddy_config::structure(&text).map_err(|e| format!("{e:#}")));
        if !self.health_typed {
            self.health = if self.container {
                String::new()
            } else {
                self.structure()
                    .and_then(|s| {
                        s.sites()
                            .map(caddy_config::health_address)
                            .find(|a| !a.is_empty())
                    })
                    .unwrap_or_default()
            };
        }
        self.text = text;
    }

    fn structure(&self) -> Option<&Structure> {
        self.parsed.as_ref().and_then(|p| p.as_ref().ok())
    }
}

/// The form for one simple site.
#[derive(Clone, Default)]
struct SiteForm {
    /// The site's place among the sites; None adds one.
    index: Option<usize>,
    addresses: String,
    files: bool,
    upstreams: String,
    directory: String,
}

impl SiteForm {
    fn site(&self) -> anyhow::Result<Site> {
        let split = |text: &str| -> Vec<String> {
            text.split([',', ' ', '\n'])
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let site = Site {
            addresses: split(&self.addresses),
            simple: if self.files {
                Simple::Files(self.directory.trim().to_owned())
            } else {
                Simple::Proxy(split(&self.upstreams))
            },
        };
        site.validate()?;
        Ok(site)
    }
}

#[derive(Clone, Default)]
pub(crate) struct CaddyState {
    instances: Vec<Rc<Instance>>,
    instance: String,
    docker_error: String,
    pending: Option<u64>,
    error: String,
    /// Why the last service task failed.
    notice: String,
    editor: Option<Editor>,
    form: Option<SiteForm>,
    /// The `caddy fmt` request: its serial, and the instance and text sent,
    /// so a late answer can't land on other text.
    formatting: Option<(u64, String, String)>,
    /// Instances that can move onto a mounted Caddyfile.
    mountable: std::collections::HashSet<String>,
    certificates: Option<Certificates>,
    certificates_pending: Option<u64>,
    certificates_error: String,
}

pub(crate) fn reset(s: &mut State) {
    s.caddy = Default::default();
    if s.dialog == Some(Dialog::CaddySite) {
        s.dialog = None;
        s.dialog_error.clear();
    }
}

pub(crate) fn ready(s: &State) -> bool {
    s.connected && s.server_apps.applications.caddy
}

fn current(s: &State) -> Option<&Rc<Instance>> {
    s.caddy
        .instances
        .iter()
        .find(|i| i.key() == s.caddy.instance)
}

fn can_change(s: &State) -> bool {
    ready(s) && s.caddy.pending.is_none() && current(s).is_some()
}

fn editing(s: &State) -> Option<&Editor> {
    s.caddy
        .editor
        .as_ref()
        .filter(|e| Some(e.instance.as_str()) == current(s).map(|i| i.key()).as_deref())
}

fn writable(s: &State) -> bool {
    current(s).is_some_and(|i| i.editable()) && editing(s).is_some()
}

fn changed(editor: &Editor) -> bool {
    editor.text.replace("\r\n", "\n") != editor.original.replace("\r\n", "\n")
}

fn can_publish(s: &State) -> bool {
    can_change(s) && writable(s) && editing(s).is_some_and(changed)
}

fn status(s: &State) -> (&'static str, &'static str) {
    if s.caddy.pending.is_some() && s.caddy.instances.is_empty() {
        return ("Checking…", "nginx-status");
    }
    match current(s) {
        Some(i) if i.running() => ("Running", "nginx-status running"),
        Some(i) if i.service.as_ref().is_some_and(|s| s.active == "failed") => {
            ("Failed", "nginx-status failed")
        }
        Some(_) => ("Stopped", "nginx-status stopped"),
        None => ("Not found", "nginx-status"),
    }
}

fn details(s: &State) -> String {
    let Some(instance) = current(s) else {
        return String::new();
    };
    let mut parts = vec![if instance.version.is_empty() {
        "Caddy".to_owned()
    } else {
        format!("Caddy {}", instance.version)
    }];
    match (&instance.docker, &instance.service) {
        (Some(container), _) => {
            parts.push(container.image.clone());
            if !container.project.is_empty() {
                parts.push(i18n::translate(&format!(
                    "Compose project {}",
                    container.project
                )));
            }
            if !container.ports.is_empty() {
                parts.push(container.ports.join(", "));
            }
            parts.push(i18n::translate(if container.starts_at_boot() {
                "starts at boot"
            } else {
                "does not start at boot"
            }));
        }
        (None, Some(service)) => {
            parts.push(service.unit.clone());
            parts.push(i18n::translate(if service.starts_at_boot() {
                "starts at boot"
            } else {
                "does not start at boot"
            }));
        }
        (None, None) => parts.push(i18n::translate("no systemd service")),
    }
    parts.join(" · ")
}

fn origin(s: &State) -> String {
    let Some(instance) = current(s) else {
        return String::new();
    };
    let config = &instance.config;
    if config.target.is_empty() || config.target == config.path {
        config.path.clone()
    } else {
        i18n::translate(&format!(
            "{} (on the server: {})",
            config.path, config.target
        ))
    }
}

/// Why the Caddyfile can't be edited here, if it can't.
fn limitation(s: &State) -> String {
    let Some(instance) = current(s) else {
        return String::new();
    };
    let config = &instance.config;
    let reason = match config.error.as_str() {
        "missing" => "Caddy's Caddyfile does not exist yet.",
        "permission" => "This account can't read the Caddyfile.",
        "large" => "The Caddyfile is larger than 128 KiB.",
        "encoding" => "The Caddyfile isn't UTF-8 text.",
        "adapter" => {
            "Caddy reads a configuration that isn't a Caddyfile, such as JSON, so Arcnix shows it read-only."
        }
        "stopped" => "Start the container to read its Caddyfile.",
        "" if instance.docker.as_ref().is_some_and(|c| !c.mounted) => {
            "This Caddyfile is inside the container image, so it can only be read. Mount it from the server to edit it."
        }
        "" if instance.docker.is_none() && instance.service.is_none() => {
            "Caddy runs without a systemd service on this server, so Arcnix can't reload it."
        }
        "" => return String::new(),
        _ => "The Caddyfile could not be read.",
    };
    i18n::translate(reason)
}

fn docker_problem(s: &State) -> String {
    i18n::translate(match s.caddy.docker_error.as_str() {
        "permission" => {
            "This account can't use Docker, so Caddy containers aren't listed. Add it to the docker group to see them."
        }
        "unavailable" => "Docker didn't answer, so Caddy containers aren't listed.",
        _ => return String::new(),
    })
}

/// The sites of the text being edited, read once per change of the text.
fn sites(s: &State) -> Vec<Block> {
    editing(s)
        .and_then(Editor::structure)
        .map(|structure| structure.sites().cloned().collect())
        .unwrap_or_default()
}

/// The text cannot be read as a Caddyfile, or has a site without braces.
fn structure_problem(s: &State) -> String {
    let Some(editor) = editing(s) else {
        return String::new();
    };
    match &editor.parsed {
        None => String::new(),
        Some(Err(error)) => i18n::translate(&format!("Not a valid Caddyfile: {error}")),
        Some(Ok(structure)) if structure.loose => i18n::translate(
            "This Caddyfile has a site written without braces, so its sites can only be edited as text.",
        ),
        Some(Ok(_)) => String::new(),
    }
}

fn describe(block: &Block) -> String {
    match &block.simple {
        Some(Simple::Proxy(upstreams)) => {
            i18n::translate(&format!("Reverse proxy to {}", upstreams.join(", ")))
        }
        Some(Simple::Files(directory)) => i18n::translate(&format!("Files from {directory}")),
        None => i18n::translate(&format!("Line {} · edited as text", block.line)),
    }
}

fn duration_left(expires: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let days = (expires - now) / 86_400;
    if days < 0 {
        i18n::translate("expired")
    } else {
        i18n::translate(&format!("{days} days left"))
    }
}

impl Ui {
    pub(crate) fn caddy_enter(&self) {
        if self.state.with(|s| {
            navigation::workspace_visible(s)
                && s.workspace_page == WorkspacePage::Caddy
                && s.caddy.instances.is_empty()
                && s.caddy.pending.is_none()
                && s.caddy.error.is_empty()
                && ready(s)
        }) {
            self.caddy_refresh();
        }
    }

    fn caddy_refresh(&self) {
        if !self.state.with(|s| ready(s) && s.caddy.pending.is_none()) {
            return;
        }
        let serial = self.send(Action::ServerApps(AppAction::CaddyRead));
        self.state.revise(|s| {
            s.caddy.pending = Some(serial);
            s.caddy.error.clear();
        });
    }

    /// After a server task that may have changed Caddy: explain a failed
    /// publication in the editor, then read Caddy again.
    pub(crate) fn caddy_task_finished(&self, task: &str) {
        let finished = self.state.with(|s| {
            let record = s.scripts.tasks.iter().find(|t| t.id == task)?;
            let caddy = record.script_id.starts_with("builtin:caddy:")
                || record.script_id == "builtin:compose-application"
                || record
                    .configuration
                    .as_ref()
                    .is_some_and(|c| c.spec.kind == configurations::Kind::Caddy);
            if !caddy {
                return None;
            }
            let target = record
                .targets
                .iter()
                .find(|t| s.selected.as_ref() == Some(&t.id))?;
            let failed = target.status == arcnix_core::automation::tasks::Status::Failed;
            let private = s
                .scripts
                .private_failures
                .get(&(task.to_owned(), target.id.clone()))
                .cloned();
            Some((
                record.configuration.is_some(),
                record.name.clone(),
                failed,
                private,
                target.output.clone(),
            ))
        });
        let Some((publication, name, failed, private, output)) = finished else {
            return;
        };
        self.state.revise(|s| {
            let tail = |text: &str| {
                let lines: Vec<&str> = text.trim().lines().collect();
                lines[lines.len().saturating_sub(6)..].join("\n")
            };
            if publication {
                let message = match (failed, private) {
                    (false, _) => String::new(),
                    (true, Some(detail)) => format!(
                        "{}\n\n{detail}",
                        i18n::translate("The check failed, so nothing on the server changed.")
                    ),
                    (true, None) => configurations::outcome(&output)
                        .map(i18n::translate)
                        .unwrap_or_else(|| tail(&output)),
                };
                if let Some(editor) = &mut s.caddy.editor {
                    editor.failure = message;
                }
            } else if failed {
                s.caddy.notice = format!(
                    "{}\n{}",
                    i18n::translate(&format!("{name} failed")),
                    tail(&output)
                );
            } else {
                s.caddy.notice.clear();
            }
        });
        if self.state.with(|s| {
            s.server_apps.applications.caddy && s.workbench.apps.contains(&WorkspacePage::Caddy)
        }) {
            self.state.revise(|s| s.caddy.pending = None);
            self.caddy_refresh();
        }
    }

    fn caddy_task(&self, template: anyhow::Result<arcnix_core::automation::scripts::Template>) {
        self.state.revise(|s| s.caddy.notice.clear());
        match template {
            Ok(template) => self.choose_server_script(template),
            Err(error) => self
                .state
                .revise(|s| s.caddy.error = i18n::translate(&format!("{error:#}"))),
        }
    }

    fn caddy_control(&self, control: Control) {
        let template = self.state.with(|s| {
            current(s)
                .filter(|_| can_change(s))
                .map(|i| caddy::control(i, control))
        });
        if let Some(template) = template {
            self.caddy_task(template);
        }
    }

    fn caddy_mount(&self) {
        let template = self.state.with(|s| {
            current(s)
                .filter(|_| can_change(s))
                .and_then(|i| caddy::caddyfile_mount(i))
        });
        if let Some(template) = template {
            self.caddy_task(template);
        }
    }

    fn caddy_select(&self, key: String) {
        self.state.revise(|s| {
            s.caddy.instance = key;
            s.caddy.certificates = None;
            sync_editor(s);
        });
        self.caddy_certificates();
    }

    fn caddy_publish(&self) {
        if !self.state.with(can_publish) {
            return;
        }
        let template = self.state.with(|s| {
            let editor = editing(s).unwrap();
            caddy::publish(current(s).unwrap(), &editor.text, &editor.health)
        });
        match template {
            Ok(template) => {
                self.state.revise(|s| {
                    s.caddy.notice.clear();
                    if let Some(editor) = &mut s.caddy.editor {
                        editor.failure.clear();
                        editor.error.clear();
                    }
                });
                self.choose_server_script(template);
            }
            Err(error) => self.state.revise(|s| {
                if let Some(editor) = &mut s.caddy.editor {
                    editor.error = i18n::translate(&format!("{error:#}"));
                }
            }),
        }
    }

    fn caddy_format(&self) {
        let request = self.state.with(|s| {
            let instance = current(s).filter(|_| can_change(s) && s.caddy.formatting.is_none())?;
            Some((instance.as_ref().clone(), editing(s)?.text.clone()))
        });
        let Some((instance, text)) = request else {
            return;
        };
        let key = instance.key();
        let sent = text.clone();
        let serial = self.send(Action::ServerApps(AppAction::CaddyFormat {
            instance: Box::new(instance),
            text,
        }));
        self.state.revise(|s| {
            s.caddy.formatting = Some((serial, key, sent));
            if let Some(editor) = &mut s.caddy.editor {
                editor.formatted = None;
                editor.error.clear();
            }
        });
    }

    fn caddy_certificates(&self) {
        let request = self.state.with(|s| {
            let instance = current(s).filter(|_| ready(s))?;
            let probes = caddy::certificate_probes(instance);
            if probes.is_empty() {
                return None;
            }
            arcnix_core::software::nginx::certificates_command(&probes).ok()
        });
        let Some(command) = request else {
            return;
        };
        let serial = self.send(Action::ServerApps(AppAction::CaddyCertificates(command)));
        self.state.revise(|s| {
            s.caddy.certificates_pending = Some(serial);
            s.caddy.certificates_error.clear();
        });
    }

    fn caddy_open_site(&self, index: Option<usize>) {
        let opened = self.state.revise(|s| {
            if !writable(s) || s.dialog.is_some() {
                return false;
            }
            let form = match index {
                None => SiteForm::default(),
                Some(index) => {
                    let Some(block) = sites(s).into_iter().nth(index) else {
                        return false;
                    };
                    let mut form = SiteForm {
                        index: Some(index),
                        addresses: block.addresses.join(", "),
                        ..Default::default()
                    };
                    match block.simple {
                        Some(Simple::Proxy(upstreams)) => form.upstreams = upstreams.join(" "),
                        Some(Simple::Files(directory)) => {
                            form.files = true;
                            form.directory = directory;
                        }
                        None => return false,
                    }
                    form
                }
            };
            s.caddy.form = Some(form);
            s.dialog_error.clear();
            true
        });
        if opened {
            self.open_dialog(Dialog::CaddySite);
        }
    }

    fn caddy_apply_site(&self) {
        let applied = self.state.revise(|s| {
            let Some(form) = s.caddy.form.clone() else {
                return false;
            };
            let Some(editor) = s.caddy.editor.as_mut() else {
                return false;
            };
            let result = form.site().and_then(|site| match form.index {
                Some(index) => caddy_config::replace_site(&editor.text, index, &site),
                None => caddy_config::append_site(&editor.text, &site),
            });
            match result {
                Ok(text) => {
                    editor.set_text(text);
                    editor.error.clear();
                    s.caddy.form = None;
                    true
                }
                Err(error) => {
                    s.dialog_error = i18n::translate(&format!("{error:#}"));
                    false
                }
            }
        });
        if applied {
            self.close_dialog();
        }
    }

    fn caddy_remove_site(&self, index: usize) {
        self.state.revise(|s| {
            if !writable(s) {
                return;
            }
            if let Some(editor) = s.caddy.editor.as_mut() {
                match caddy_config::remove_site(&editor.text, index) {
                    Ok(text) => {
                        editor.set_text(text);
                        editor.error.clear();
                    }
                    Err(error) => editor.error = i18n::translate(&format!("{error:#}")),
                }
            }
        });
    }
}

/// Opens the selected instance's Caddyfile in the editor, and follows the
/// live file while the editor holds no unpublished change.
fn sync_editor(s: &mut State) {
    let Some(instance) = current(s).cloned() else {
        s.caddy.editor = None;
        return;
    };
    let Some(live) = instance.config.text.clone() else {
        s.caddy.editor = None;
        return;
    };
    match &mut s.caddy.editor {
        Some(editor) if editor.instance == instance.key() => {
            let lines = |t: &str| t.replace("\r\n", "\n");
            if !changed(editor) || lines(&editor.text) == lines(&live) {
                editor.set_text(live.clone());
                editor.original = live;
            } else {
                editor.original = live;
            }
        }
        _ => {
            let mut editor = Editor {
                instance: instance.key(),
                original: live.clone(),
                container: instance.docker.is_some(),
                ..Default::default()
            };
            editor.set_text(live);
            s.caddy.editor = Some(editor);
        }
    }
}

pub(crate) fn event(
    ui: &Ui,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> Option<std::result::Result<Reply, String>> {
    let (read, formatting, certificates) = ui.state.with(|s| {
        (
            s.caddy.pending == Some(serial),
            s.caddy
                .formatting
                .as_ref()
                .is_some_and(|(f, ..)| *f == serial),
            s.caddy.certificates_pending == Some(serial),
        )
    });
    if formatting {
        ui.state.revise(|s| {
            let Some((_, key, sent)) = s.caddy.formatting.take() else {
                return;
            };
            // The answer belongs to the text that was sent; if the editor
            // moved on, it is dropped.
            if let Some(editor) = s
                .caddy
                .editor
                .as_mut()
                .filter(|e| e.instance == key && e.text == sent)
            {
                match result {
                    Ok(Reply::CaddyFormatted(text)) if text == editor.text => {
                        editor.error = i18n::translate("caddy fmt suggests no changes.");
                    }
                    Ok(Reply::CaddyFormatted(text)) => editor.formatted = Some(text),
                    Err(error) => editor.error = i18n::translate(&error),
                    Ok(_) => editor.error = "Invalid Caddy response".into(),
                }
            }
        });
        return None;
    }
    if certificates {
        ui.state.revise(|s| {
            s.caddy.certificates_pending = None;
            match result {
                Ok(Reply::CaddyCertificates(found)) => s.caddy.certificates = Some(found),
                Err(error) => s.caddy.certificates_error = error,
                Ok(_) => s.caddy.certificates_error = "Invalid certificate response".into(),
            }
        });
        return None;
    }
    if !read {
        return Some(result);
    }
    let mut loaded = false;
    ui.state.revise(|s| {
        s.caddy.pending = None;
        match result {
            Ok(Reply::Caddy(reading)) => {
                s.caddy.mountable = reading
                    .instances
                    .iter()
                    .filter(|i| caddy::caddyfile_mount(i).is_some())
                    .map(Instance::key)
                    .collect();
                s.caddy.instances = reading.instances.into_iter().map(Rc::new).collect();
                s.caddy.docker_error = reading.docker_error;
                if current(s).is_none() {
                    s.caddy.instance = s
                        .caddy
                        .instances
                        .first()
                        .map(|i| i.key())
                        .unwrap_or_default();
                }
                sync_editor(s);
                loaded = true;
            }
            Err(error) => s.caddy.error = i18n::translate(&error),
            Ok(_) => s.caddy.error = "Invalid Caddy response".into(),
        }
    });
    if loaded {
        ui.caddy_certificates();
    }
    None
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

fn control_button(
    ui: &Ui,
    label: &'static str,
    class: &'static str,
    control: Control,
    shown: fn(&State) -> bool,
) -> impl Widget + use<> {
    let state = ui.state;
    let ui = ui.clone();
    sapid::button()
        .class(state.map(move |s| {
            if shown(s) {
                class.to_owned()
            } else {
                format!("{class} hidden")
            }
        }))
        .label(i18n::bind(label))
        .enabled(state.map(|s| {
            can_change(s) && current(s).is_some_and(|i| i.docker.is_some() || i.service.is_some())
        }))
        .on_press(move || ui.caddy_control(control))
}

fn header(ui: Ui) -> impl Widget {
    let state = ui.state;
    let refresh = ui.clone();
    let running: fn(&State) -> bool = |s| current(s).is_some_and(|i| i.running());
    let stopped: fn(&State) -> bool = |s| current(s).is_some_and(|i| !i.running());
    let instances = |s: &State| -> Vec<(String, String)> {
        s.caddy
            .instances
            .iter()
            .map(|i| (i.key(), i.title()))
            .collect()
    };
    col().class("nginx-header").fill((
        row().class("nginx-title-row").fill((
            text().class("nginx-title").content("Caddy"),
            text()
                .class(state.map(|s| status(s).1.to_owned()))
                .content(i18n::bind(state.map(|s| status(s).0.to_owned()))),
            icon_action("Refresh Caddy", Icon::Refresh)
                .class("icon-button")
                .enabled(state.map(|s| ready(s) && s.caddy.pending.is_none()))
                .on_press(move || refresh.caddy_refresh()),
        )),
        row()
            .class(state.map(move |s| {
                if instances(s).len() > 1 {
                    "nginx-segments caddy-instances"
                } else {
                    "hidden"
                }
                .to_owned()
            }))
            .fill(
                each(state.map(instances))
                    .key(|(key, _)| key.clone())
                    .children({
                        let ui = ui.clone();
                        move |item| {
                            let (key, title) = item.value.get();
                            let select = ui.clone();
                            let selected = key.clone();
                            sapid::button()
                                .class("nginx-segment")
                                .label(i18n::bind(title))
                                .pressed(state.map(move |s| s.caddy.instance == selected))
                                .on_press(move || select.caddy_select(key.clone()))
                        }
                    }),
            ),
        text()
            .class("nginx-details subtle")
            .content(state.map(details)),
        notice(state, "nginx-details subtle", origin),
        row().class("nginx-actions").fill((
            control_button(&ui, "Validate…", "button", Control::Validate, |s| {
                current(s).is_some_and(|i| i.running() || i.docker.is_none())
            }),
            control_button(&ui, "Reload…", "button primary", Control::Reload, running),
            control_button(&ui, "Restart…", "button", Control::Restart, running),
            control_button(&ui, "Start…", "button primary", Control::Start, stopped),
            control_button(&ui, "Stop…", "button danger", Control::Stop, running),
        )),
    ))
}

fn mount_offer(ui: Ui) -> impl Widget {
    let state = ui.state;
    let offered = |s: &State| s.caddy.mountable.contains(&s.caddy.instance);
    when(state.map(offered), move || {
        let mount = ui.clone();
        row().class("fail2ban-client").fill((
            text().class("fail2ban-client-text").content(i18n::bind(
                "This App Center project was made before Caddy projects mounted their Caddyfile. Arcnix can copy the Caddyfile out of the container into the project folder and mount it from there, so it can be edited here.",
            )),
            sapid::button()
                .class("button primary")
                .label(i18n::bind("Mount the Caddyfile…"))
                .enabled(state.map(can_change))
                .on_press(move || mount.caddy_mount()),
        ))
    })
}

fn site_list(ui: Ui) -> impl Widget {
    let state = ui.state;
    let add = ui.clone();
    col().class("nginx-section").fill((
        row().class("nginx-title-row").fill((
            text().class("section-title").content(i18n::bind("Sites")),
            sapid::button()
                .class("button")
                .label(i18n::bind("Add site…"))
                .enabled(state.map(|s| writable(s) && structure_problem(s).is_empty()))
                .on_press(move || add.caddy_open_site(None)),
        )),
        notice(state, "hint", structure_problem),
        when(
            state.map(|s| sites(s).is_empty() && structure_problem(s).is_empty()),
            || text().class("subtle").content(i18n::bind("No sites yet.")),
        ),
        col().class("nginx-sites").fill(
            each(state.map(|s| sites(s).into_iter().enumerate().collect::<Vec<_>>()))
                .key(|(index, block)| format!("{index}:{:?}", block))
                .children(move |item| {
                    let (index, block) = item.value.get();
                    let edit = ui.clone();
                    let remove = ui.clone();
                    let simple = block.simple.is_some();
                    row().class("nginx-site-row").fill((
                        col().class("nginx-site-name").fill((
                            text().selectable(true).content(block.addresses.join(", ")),
                            text().class("subtle").content(describe(&block)),
                        )),
                        sapid::button()
                            .class(if simple { "button" } else { "hidden" })
                            .label(i18n::bind("Edit…"))
                            .enabled(state.map(writable))
                            .on_press(move || edit.caddy_open_site(Some(index))),
                        sapid::button()
                            .class("button")
                            .label(i18n::bind("Remove"))
                            .enabled(state.map(writable))
                            .on_press(move || remove.caddy_remove_site(index)),
                    ))
                }),
        ),
    ))
}

fn editor(ui: Ui) -> impl Widget {
    let state = ui.state;
    let format = ui.clone();
    let accept = ui.clone();
    let dismiss = ui.clone();
    let discard = ui.clone();
    let publish = ui.clone();
    let shown = |s: &State| editing(s).is_some();
    when(state.map(shown), move || {
        let format = format.clone();
        let accept = accept.clone();
        let dismiss = dismiss.clone();
        let discard = discard.clone();
        let publish = publish.clone();
        col().class("nginx-section caddy-editor").fill((
            row().class("nginx-title-row").fill((
                text().class("section-title").content(i18n::bind("Caddyfile")),
                sapid::button()
                    .class("button")
                    .label(i18n::bind(state.map(|s| {
                        if s.caddy.formatting.is_some() {
                            "Formatting…"
                        } else {
                            "Format with caddy fmt"
                        }
                        .to_owned()
                    })))
                    .enabled(state.map(|s| {
                        writable(s)
                            && s.caddy.formatting.is_none()
                            && current(s).is_some_and(|i| i.docker.is_none() || i.running())
                    }))
                    .on_press(move || format.caddy_format()),
            )),
            notice(state, "nginx-error", |s| {
                editing(s).map(|e| e.failure.clone()).unwrap_or_default()
            }),
            when(
                state.map(|s| editing(s).is_some_and(|e| e.formatted.is_some())),
                move || {
                    let accept = accept.clone();
                    let dismiss = dismiss.clone();
                    row().class("fail2ban-client").fill((
                        text().class("fail2ban-client-text").content(i18n::bind(
                            "caddy fmt suggests a formatted Caddyfile. Use it in place of the text below?",
                        )),
                        sapid::button()
                            .class("button primary")
                            .label(i18n::bind("Use formatted"))
                            .on_press(move || {
                                accept.state.revise(|s| {
                                    if let Some(editor) = &mut s.caddy.editor
                                        && let Some(text) = editor.formatted.take()
                                    {
                                        editor.set_text(text);
                                    }
                                })
                            }),
                        sapid::button()
                            .class("button")
                            .label(i18n::bind("Dismiss"))
                            .on_press(move || {
                                dismiss.state.revise(|s| {
                                    if let Some(editor) = &mut s.caddy.editor {
                                        editor.formatted = None;
                                    }
                                })
                            }),
                    ))
                },
            ),
            input()
                .multiline(true)
                .class("nginx-file")
                .name(i18n::bind("Caddyfile"))
                .enabled(state.map(writable))
                .value(state.map(|s| editing(s).map(|e| e.text.clone()).unwrap_or_default()))
                .on(value_changed, move |event| {
                    if let Event::ValueChanged { value, .. } = event {
                        state.revise(|s| {
                            if let Some(editor) = &mut s.caddy.editor {
                                editor.set_text(value);
                                editor.error.clear();
                            }
                        });
                    }
                }),
            col()
                .class(state.map(|s| if writable(s) { "nginx-publish" } else { "hidden" }.to_owned()))
                .fill((
                    col().class("field").fill((
                        text()
                            .class("field-label")
                            .content(i18n::bind("After reloading, check this address")),
                        input()
                            .class("nginx-health")
                            .name(i18n::bind("After reloading, check this address"))
                            .value(state.map(|s| editing(s).map(|e| e.health.clone()).unwrap_or_default()))
                            .on(value_changed, move |event| {
                                if let Event::ValueChanged { value, .. } = event {
                                    state.revise(|s| {
                                        if let Some(editor) = &mut s.caddy.editor {
                                            editor.health = value;
                                            editor.health_typed = true;
                                        }
                                    });
                                }
                            }),
                    )),
                    text().class("hint").content(i18n::bind(
                        "Arcnix runs caddy validate on the new Caddyfile before replacing the file, then reloads Caddy. After the reload it asks this server for the address; if there is no answer, or only server errors (5xx), for 30 seconds, the previous file is put back. Leave it empty to check only that Caddy keeps running.",
                    )),
                    notice(state, "error", |s| editing(s).map(|e| e.error.clone()).unwrap_or_default()),
                    row().class("nginx-publish-row").fill((
                        text().class("nginx-change subtle").content(i18n::bind(state.map(|s| {
                            match editing(s) {
                                Some(e) if changed(e) => "Changed. The live file is unchanged until you publish.",
                                Some(_) => "No changes",
                                None => "",
                            }
                            .to_owned()
                        }))),
                        sapid::button()
                            .class("button")
                            .label(i18n::bind("Discard"))
                            .enabled(state.map(|s| editing(s).is_some_and(changed)))
                            .on_press(move || {
                                discard.state.revise(|s| {
                                    if let Some(editor) = &mut s.caddy.editor {
                                        editor.set_text(editor.original.clone());
                                        editor.error.clear();
                                        editor.failure.clear();
                                        editor.formatted = None;
                                    }
                                })
                            }),
                        sapid::button()
                            .class("button primary")
                            .label(i18n::bind("Check and publish…"))
                            .enabled(state.map(can_publish))
                            .on_press(move || publish.caddy_publish()),
                    )),
                )),
        ))
    })
}

fn certificates(ui: Ui) -> impl Widget {
    let state = ui.state;
    let served = |s: &State| {
        s.caddy
            .certificates
            .as_ref()
            .map(|c| c.served.clone())
            .unwrap_or_default()
    };
    when(
        state.map(move |s| !served(s).is_empty() || !s.caddy.certificates_error.is_empty()),
        move || {
            col().class("nginx-section").fill((
                text().class("section-title").content(i18n::bind("Certificates")),
                text().class("hint").content(i18n::bind(
                    "The certificates Caddy serves for its sites, read from the server over HTTPS. Caddy obtains and renews them itself.",
                )),
                notice(state, "nginx-error", |s| s.caddy.certificates_error.clone()),
                col().class("nginx-sites").fill(
                    each(state.map(served))
                        .key(|served| format!("{}:{}", served.name, served.port))
                        .children(move |item| {
                            let served = item.value.get();
                            let detail = if !served.error.is_empty() {
                                i18n::translate(&format!("Not readable: {}", served.error))
                            } else if served.expires > 0 {
                                format!("{} · {}", served.issuer, duration_left(served.expires))
                            } else {
                                served.issuer.clone()
                            };
                            row().class("nginx-site-row").fill((
                                text()
                                    .class("nginx-site-name")
                                    .selectable(true)
                                    .content(served.name.clone()),
                                text().class("subtle").content(detail),
                            ))
                        }),
                ),
            ))
        },
    )
}

pub(crate) fn page(ui: Ui) -> impl Widget {
    let state = ui.state;
    col().class("nginx-main caddy-page").fill((
        header(ui.clone()),
        notice(state, "nginx-error", |s| s.caddy.error.clone()),
        notice(state, "nginx-error", |s| s.caddy.notice.clone()),
        notice(state, "hint", docker_problem),
        when(
            state.map(|s| s.caddy.instances.is_empty() && s.caddy.pending.is_some()),
            || text().class("subtle").content(i18n::bind("Loading…")),
        ),
        when(
            state.map(|s| {
                s.caddy.instances.is_empty()
                    && s.caddy.pending.is_none()
                    && s.caddy.error.is_empty()
            }),
            || {
                text()
                    .class("subtle")
                    .content(i18n::bind("No Caddy was found on this server."))
            },
        ),
        notice(state, "hint nginx-read-only", limitation),
        mount_offer(ui.clone()),
        when(state.map(|s| current(s).is_some()), move || {
            let ui = ui.clone();
            col().class("caddy-body").fill((
                site_list(ui.clone()),
                editor(ui.clone()),
                certificates(ui),
            ))
        }),
    ))
}

fn form_field(
    state: Cage<State>,
    label: &'static str,
    read: fn(&SiteForm) -> String,
    write: fn(&mut SiteForm, String),
) -> impl Widget {
    col().class("field").fill((
        text().class("field-label").content(i18n::bind(label)),
        input()
            .name(i18n::bind(label))
            .value(state.map(move |s| s.caddy.form.as_ref().map(read).unwrap_or_default()))
            .on(value_changed, move |event| {
                if let Event::ValueChanged { value, .. } = event {
                    state.revise(|s| {
                        if let Some(form) = s.caddy.form.as_mut() {
                            write(form, value);
                        }
                        s.dialog_error.clear();
                    });
                }
            }),
    ))
}

pub(crate) fn dialogs(ui: Ui) -> impl Widget {
    let state = ui.state;
    when(
        state.map(|s| s.dialog == Some(Dialog::CaddySite)),
        move || {
            let ui = ui.clone();
            let apply = ui.clone();
            let files = |s: &State| s.caddy.form.as_ref().is_some_and(|f| f.files);
            let kind = move |label: &'static str, value: bool| {
                sapid::button()
                    .class("nginx-segment")
                    .label(i18n::bind(label))
                    .pressed(state.map(move |s| files(s) == value))
                    .on_press(move || {
                        state.revise(|s| {
                            if let Some(form) = s.caddy.form.as_mut() {
                                form.files = value;
                            }
                        })
                    })
            };
            modal(
                ui.clone(),
                state.with(|s| {
                    if s.caddy.form.as_ref().is_some_and(|f| f.index.is_none()) {
                        "Add site"
                    } else {
                        "Edit site"
                    }
                }),
                col().class("nginx-new-site").fill((
                    form_field(
                        state,
                        "Site addresses",
                        |f| f.addresses.clone(),
                        |f, v| f.addresses = v,
                    ),
                    text().class("hint").content(i18n::bind(
                        "Such as example.com, www.example.com or :8080. Caddy gets HTTPS certificates for names on its own.",
                    )),
                    row().class("nginx-segments").fill((
                        kind("Reverse proxy", false),
                        kind("Files", true),
                    )),
                    when(state.map(move |s| !files(s)), move || {
                        form_field(
                            state,
                            "Send requests to",
                            |f| f.upstreams.clone(),
                            |f, v| f.upstreams = v,
                        )
                    }),
                    when(state.map(files), move || {
                        form_field(
                            state,
                            "Serve files from folder",
                            |f| f.directory.clone(),
                            |f, v| f.directory = v,
                        )
                    }),
                    text().class("hint").content(i18n::bind(
                        "This changes only the text in the editor. Nothing on the server changes until you publish.",
                    )),
                    notice(state, "nginx-error", |s| s.dialog_error.clone()),
                )),
                sapid::button()
                    .class("button primary")
                    .label(i18n::bind("Apply"))
                    .on_press(move || apply.caddy_apply_site()),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_forms_build_simple_sites() {
        let form = SiteForm {
            addresses: "example.com, www.example.com".into(),
            upstreams: "localhost:8080 localhost:8081".into(),
            ..Default::default()
        };
        assert_eq!(
            form.site().unwrap(),
            Site {
                addresses: vec!["example.com".into(), "www.example.com".into()],
                simple: Simple::Proxy(vec!["localhost:8080".into(), "localhost:8081".into()]),
            }
        );
        let files = SiteForm {
            addresses: ":8080".into(),
            files: true,
            directory: " /srv/site ".into(),
            ..Default::default()
        };
        assert_eq!(
            files.site().unwrap().simple,
            Simple::Files("/srv/site".into())
        );
        assert!(SiteForm::default().site().is_err());
        let bad = SiteForm {
            addresses: "example.com".into(),
            upstreams: "{$UP}".into(),
            ..Default::default()
        };
        assert!(bad.site().is_err());
    }

    #[test]
    fn health_address_follows_the_text_until_typed() {
        let mut editor = Editor::default();
        editor.set_text("old.example.com {\n\treverse_proxy :8080\n}\n".into());
        assert_eq!(editor.health, "https://old.example.com/");
        editor.set_text(":8080 {\n\trespond hi\n}\n".into());
        assert_eq!(editor.health, "http://127.0.0.1:8080/");
        assert!(editor.structure().is_some());
        editor.set_text("broken {\n".into());
        assert!(editor.structure().is_none() && editor.health.is_empty());
        editor.health = "https://typed.example.com/".into();
        editor.health_typed = true;
        editor.set_text("new.example.com {\n\treverse_proxy :1\n}\n".into());
        assert_eq!(editor.health, "https://typed.example.com/");
        let mut container = Editor {
            container: true,
            ..Default::default()
        };
        container.set_text("a.example.com {\n\treverse_proxy :1\n}\n".into());
        assert!(container.health.is_empty());
    }

    #[test]
    fn describes_sites() {
        let structure = caddy_config::structure(
            "a.example.com {\n\treverse_proxy :8080\n}\nb.example.com {\n\troot * /srv\n\tfile_server\n}\nc.example.com {\n\trespond hi\n}\n",
        )
        .unwrap();
        let text: Vec<String> = structure.sites().map(describe).collect();
        assert_eq!(text[0], "Reverse proxy to :8080");
        assert_eq!(text[1], "Files from /srv");
        assert_eq!(text[2], "Line 8 · edited as text");
    }
}
