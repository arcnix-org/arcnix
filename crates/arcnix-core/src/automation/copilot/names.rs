//! Names and paths in automatic tool responses (design: Data disclosure, Names and paths).
//!
//! A metadata response, which Arcnix gives without asking the person, has aliases in its
//! account and path fields. Names of processes and services may still hold an account that is not
//! recognized:
//!
//! - accounts other than `root` become `user-1`, `user-2` and so on: process owners (by uid; uid 0
//!   is `root` and stays 0) and the context's SSH account;
//! - paths other than `/` become `path-1`, `path-2` and so on: devices, partitions, mount points,
//!   pools and filesystem sources that are paths or remote shares, and a listing's folder and
//!   entries;
//! - the context says "this server" and has no folder.
//!
//! Aliases are stable within one response: the same account or path gets the same alias wherever
//! it appears, so a partition's pool still matches its pool. Program names stay; one named by its
//! path (as macOS reports them) keeps only its last part.
//!
//! Service names stay too, except what may name a person ([`Services`]): the instance of a
//! template unit (`alice` in `syncthing@alice.service`), and any account of the server that is a
//! word of the name (`backup-alice.service`). Each becomes a placeholder such as
//! `concealed-1f2e3d4c`, the same wherever the text appears in the conversation. When the copilot
//! uses it in a call, Arcnix puts the real text back, here, before anything is read, shown or run.
//!
//! Content (logs, file ranges, terminal text) is not touched here: it
//! asks each time and is sent as the person previewed it, names included, and so is
//! `arcnix.files.list`.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use super::args::Args;

/// The context's server name.
pub const THIS_SERVER: &str = "this server";

#[derive(Default)]
struct Aliases {
    accounts: HashMap<String, String>,
    paths: HashMap<String, String>,
}

impl Aliases {
    /// `root` stays; any other account gets its alias.
    fn account(&mut self, name: &str) -> String {
        if name == "root" {
            return name.to_owned();
        }
        let next = self.accounts.len() + 1;
        self.accounts
            .entry(name.to_owned())
            .or_insert_with(|| format!("user-{next}"))
            .clone()
    }

    /// `/` stays; any other path gets its alias.
    fn path(&mut self, path: &str) -> String {
        if path == "/" {
            return path.to_owned();
        }
        let next = self.paths.len() + 1;
        self.paths
            .entry(path.to_owned())
            .or_insert_with(|| format!("path-{next}"))
            .clone()
    }

    /// A filesystem source that names a place (a device, a file or a remote share) gets a path
    /// alias; a bare kind such as `tmpfs` or `overlay` stays.
    fn source(&mut self, source: &str) -> String {
        if source.contains(['/', '\\', ':', '@']) {
            self.path(source)
        } else {
            source.to_owned()
        }
    }

    fn field(
        &mut self,
        object: &mut Map<String, Value>,
        key: &str,
        alias: fn(&mut Self, &str) -> String,
    ) {
        if let Some(Value::String(text)) = object.get(key) {
            let replaced = alias(self, text);
            object.insert(key.to_owned(), Value::String(replaced));
        }
    }

    fn list(&mut self, object: &mut Map<String, Value>, key: &str) {
        if let Some(Value::Array(items)) = object.get_mut(key) {
            for item in items {
                if let Value::String(text) = item {
                    *text = self.path(text);
                }
            }
        }
    }

    fn filesystems(&mut self, object: &mut Map<String, Value>, key: &str) {
        for filesystem in objects(object, key) {
            self.field(filesystem, "source", Self::source);
            self.field(filesystem, "target", Self::path);
        }
    }
}

/// The objects in `object[key]`, an array.
fn objects<'a>(
    object: &'a mut Map<String, Value>,
    key: &str,
) -> impl Iterator<Item = &'a mut Map<String, Value>> {
    object
        .get_mut(key)
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
}

/// Begins every placeholder; [`PLACEHOLDER_DIGITS`] hexadecimal digits follow.
const PLACEHOLDER: &str = "concealed-";
const PLACEHOLDER_DIGITS: usize = 8;

/// A services response's accounts, for [`conceal`] only: they never leave.
pub const ACCOUNTS: &str = "accounts";

/// A placeholder that cannot be filled in: not one of this conversation's (the app restarted since
/// it was made), or its text would not survive in a shell command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unresolved;

/// The parts of service names one conversation's copilot was not told, by placeholder. Placeholders
/// are random, so one that outlived its run (in the conversation's history) names nothing, rather
/// than another service. Kept in memory only.
#[derive(Default)]
pub struct Services {
    placeholders: HashMap<String, String>,
    texts: HashMap<String, String>,
}

impl Services {
    /// The placeholder for `text`; `None` when the system has no randomness to make one.
    pub fn placeholder(&mut self, text: &str) -> Option<String> {
        if let Some(known) = self.placeholders.get(text) {
            return Some(known.clone());
        }
        loop {
            let mut bytes = [0u8; PLACEHOLDER_DIGITS / 2];
            getrandom::fill(&mut bytes).ok()?;
            let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            let made = format!("{PLACEHOLDER}{digits}");
            if !self.texts.contains_key(&made) {
                self.texts.insert(made.clone(), text.to_owned());
                self.placeholders.insert(text.to_owned(), made.clone());
                return Some(made);
            }
        }
    }

    /// `args` of a call with the real text in place of every placeholder. A shell would read a
    /// backslash (systemd's escapes) in a command, so there it is refused instead.
    pub fn resolve(&self, args: &Value) -> Result<Value, Unresolved> {
        let Some(object) = args.as_object() else {
            return Ok(args.clone());
        };
        let mut resolved = object.clone();
        for (key, value) in &mut resolved {
            // In a file too, a backslash may be read as something else.
            let shell = matches!(key.as_str(), "command" | "script" | "edits");
            self.within(value, shell)?;
        }
        Ok(Value::Object(resolved))
    }

    fn within(&self, value: &mut Value, shell: bool) -> Result<(), Unresolved> {
        match value {
            Value::String(text) => *text = self.text(text, shell)?,
            Value::Array(items) => {
                for item in items {
                    self.within(item, shell)?;
                }
            }
            Value::Object(fields) => {
                for item in fields.values_mut() {
                    self.within(item, shell)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn text(&self, text: &str, shell: bool) -> Result<String, Unresolved> {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find(PLACEHOLDER) {
            let (before, found) = rest.split_at(at);
            out.push_str(before);
            let digits = found[PLACEHOLDER.len()..]
                .bytes()
                .take_while(u8::is_ascii_alphanumeric)
                .count();
            let (name, after) = found.split_at(PLACEHOLDER.len() + digits);
            match self.texts.get(name) {
                Some(real) if shell && real.contains('\\') => return Err(Unresolved),
                Some(real) => out.push_str(real),
                // Not made here, and not made to look like it: ordinary text.
                None if digits != PLACEHOLDER_DIGITS => out.push_str(name),
                None => return Err(Unresolved),
            }
            rest = after;
        }
        out.push_str(rest);
        Ok(out)
    }
}

/// The accounts a service name is searched for, whatever their case. `root` names no person. An
/// account with a domain counts with and without it.
pub fn accounts<'a>(names: impl IntoIterator<Item = &'a str>) -> HashSet<String> {
    let mut accounts = HashSet::new();
    for name in names {
        for part in std::iter::once(name).chain(name.split(['\\', '@'])) {
            let part = part.to_lowercase();
            if !part.is_empty() && part != "root" {
                // systemd writes a dash within an escaped name as `\x2d`.
                accounts.insert(part.replace('-', "\\x2d"));
                accounts.insert(part);
            }
        }
    }
    accounts
}

/// Whether a template unit's instance says nothing about a person: a terminal, root's id, or
/// Debian's default PostgreSQL cluster.
fn plain_instance(instance: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    matches!(instance, "" | "0" | "console")
        || ["ttyAMA", "ttyUSB", "ttyS", "tty", "hvc"]
            .iter()
            .any(|kind| instance.strip_prefix(kind).is_some_and(digits))
        || instance.strip_suffix("-main").is_some_and(digits)
}

/// The service name `unit` as the copilot may see it: `placeholder` replaces its instance and the
/// words in it that are among `accounts` (from [`accounts`]). `None` when `placeholder` fails.
pub fn service(
    unit: &str,
    accounts: &HashSet<String>,
    placeholder: &mut dyn FnMut(&str) -> Option<String>,
) -> Option<String> {
    let (stem, suffix) = match unit.strip_suffix(".service") {
        Some(stem) => (stem, ".service"),
        None => (unit, ""),
    };
    if let Some((template, instance)) = stem.split_once('@')
        && !plain_instance(instance)
    {
        let template = words(template, accounts, placeholder)?;
        return Some(format!("{template}@{}{suffix}", placeholder(instance)?));
    }
    Some(words(stem, accounts, placeholder)? + suffix)
}

/// `text` with each account in it that is a word, or several, replaced: the longest first.
fn words(
    text: &str,
    accounts: &HashSet<String>,
    placeholder: &mut dyn FnMut(&str) -> Option<String>,
) -> Option<String> {
    // Where a word may begin or end: beside anything that is neither letter nor digit, and after
    // an escape such as `\x2d`.
    let edge = |at: usize| {
        let (before, after) = text.split_at(at);
        let joins = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
        let escape = before
            .rfind('\\')
            .is_some_and(|slash| before.len() - slash == 4 && before[slash..].starts_with("\\x"));
        !joins(before.chars().next_back()) || !joins(after.chars().next()) || escape
    };
    let edges: Vec<usize> = (0..=text.len())
        .filter(|&at| text.is_char_boundary(at) && edge(at))
        .collect();
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (index, &start) in edges.iter().enumerate() {
        if start < done {
            continue;
        }
        let found = edges[index + 1..]
            .iter()
            .rev()
            .find(|&&end| accounts.contains(&text[start..end].to_lowercase()));
        if let Some(&end) = found {
            out.push_str(&text[done..start]);
            out.push_str(&placeholder(&text[start..end])?);
            done = end;
        }
    }
    out.push_str(&text[done..]);
    Some(out)
}

/// `result`, the response of the metadata tool `args` names, with its accounts and paths replaced
/// by aliases, and what may name a person in its services by `services`' placeholders (see the
/// module's documentation). `asked` is the call's arguments as the copilot wrote them. `None` when
/// it cannot be told what to hide: nothing may be sent then.
pub fn conceal(
    args: &Args,
    asked: &Value,
    mut result: Value,
    services: &mut Services,
) -> Option<Value> {
    let Some(object) = result.as_object_mut() else {
        return Some(result);
    };
    let mut aliases = Aliases::default();
    match args {
        Args::Context => {
            if object.contains_key("server") {
                object.insert("server".into(), THIS_SERVER.into());
            }
            aliases.field(object, "account", Aliases::account);
            object.remove("folder");
        }
        Args::Processes => {
            for process in objects(object, "processes") {
                match process.get("uid").and_then(Value::as_u64) {
                    Some(0) | None => {}
                    Some(uid) => {
                        let alias = aliases.account(&format!("uid {uid}"));
                        process.insert("uid".into(), alias.into());
                    }
                }
                if let Some(Value::String(program)) = process.get_mut("program")
                    && let Some((_, name)) = program.rsplit_once('/')
                {
                    *program = name.to_owned();
                }
            }
        }
        Args::Disks => {
            for disk in objects(object, "disks") {
                aliases.field(disk, "path", Aliases::path);
                for partition in objects(disk, "partitions") {
                    aliases.field(partition, "path", Aliases::path);
                    aliases.field(partition, "pool", Aliases::path);
                    aliases.list(partition, "mounts");
                }
            }
            for pool in objects(object, "pools") {
                aliases.field(pool, "path", Aliases::path);
                aliases.list(pool, "stores");
                aliases.filesystems(pool, "volumes");
            }
            aliases.filesystems(object, "filesystems");
        }
        Args::List { .. } => {
            aliases.field(object, "path", Aliases::path);
            for entry in objects(object, "entries") {
                aliases.field(entry, "name", Aliases::path);
            }
        }
        Args::Services => {
            let Some(Value::Array(names)) = object.remove(ACCOUNTS) else {
                return None;
            };
            let accounts = accounts(names.iter().filter_map(Value::as_str));
            for row in objects(object, "services") {
                let unit = row.get("unit")?.as_str()?;
                let shown = service(unit, &accounts, &mut |text| services.placeholder(text))?;
                row.insert("unit".into(), shown.into());
            }
            super::server_tools::refit(object, "services");
        }
        // The name the copilot asked with, never another the server answers with.
        Args::ServiceStatus { .. } if object.contains_key("unit") => {
            object.insert("unit".into(), asked["unit"].clone());
        }
        // Drafts and content are not metadata.
        _ => {}
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// [`super::conceal`] in a conversation of its own.
    fn conceal(args: &Args, result: Value) -> Value {
        super::conceal(args, &json!({}), result, &mut Services::default()).unwrap()
    }

    #[test]
    fn process_owners_become_stable_aliases_and_root_stays() {
        let result = json!({"total": 4, "processes": [
            {"pid": 1, "uid": 0, "program": "systemd"},
            {"pid": 7, "uid": 1000, "program": "/Users/alice/bin/worker"},
            {"pid": 8, "uid": 33, "program": "nginx"},
            {"pid": 9, "uid": 1000, "program": "worker"},
            {"pid": 10, "uid": null, "program": "kthreadd"},
        ]});
        assert_eq!(
            conceal(&Args::Processes, result),
            json!({"total": 4, "processes": [
                {"pid": 1, "uid": 0, "program": "systemd"},
                {"pid": 7, "uid": "user-1", "program": "worker"},
                {"pid": 8, "uid": "user-2", "program": "nginx"},
                {"pid": 9, "uid": "user-1", "program": "worker"},
                {"pid": 10, "uid": null, "program": "kthreadd"},
            ]})
        );
    }

    #[test]
    fn disk_paths_become_stable_aliases_and_slash_stays() {
        let result = json!({
            "disks": [{"path": "/dev/sda", "model": "QEMU", "size": 10, "partitions": [
                {"path": "/dev/sda1", "kind": "ext4", "mounts": ["/", "/home/alice"], "pool": null},
                {"path": "/dev/sda2", "kind": "LVM2_member", "mounts": [], "pool": "/dev/vg0"},
            ]}],
            "pools": [{"path": "/dev/vg0", "stores": ["/dev/sda2"], "volumes": [
                {"source": "/dev/mapper/vg0-data", "target": "/srv/data", "kind": "xfs"},
            ]}],
            "filesystems": [
                {"source": "/dev/sda1", "target": "/", "kind": "ext4"},
                {"source": "tmpfs", "target": "/run/user/1000", "kind": "tmpfs"},
                {"source": "backup.example.net:/export", "target": "/mnt/backup", "kind": "nfs"},
            ],
        });
        assert_eq!(
            conceal(&Args::Disks, result),
            json!({
                "disks": [{"path": "path-1", "model": "QEMU", "size": 10, "partitions": [
                    {"path": "path-2", "kind": "ext4", "mounts": ["/", "path-3"], "pool": null},
                    {"path": "path-4", "kind": "LVM2_member", "mounts": [], "pool": "path-5"},
                ]}],
                "pools": [{"path": "path-5", "stores": ["path-4"], "volumes": [
                    {"source": "path-6", "target": "path-7", "kind": "xfs"},
                ]}],
                "filesystems": [
                    {"source": "path-2", "target": "/", "kind": "ext4"},
                    {"source": "tmpfs", "target": "path-8", "kind": "tmpfs"},
                    {"source": "path-9", "target": "path-10", "kind": "nfs"},
                ],
            })
        );
    }

    #[test]
    fn the_context_names_no_server_account_or_folder() {
        let context = |account: &str| {
            json!({"server": "Web", "account": account, "system": "Linux", "window": "files",
                "folder": "/srv/app", "terminal_tabs": ["1"]})
        };
        let expected = |account: &str| {
            json!({"server": THIS_SERVER, "account": account, "system": "Linux",
                "window": "files", "terminal_tabs": ["1"]})
        };
        assert_eq!(
            conceal(&Args::Context, context("deploy")),
            expected("user-1")
        );
        assert_eq!(conceal(&Args::Context, context("root")), expected("root"));
        let once = conceal(&Args::Context, context("deploy"));
        assert_eq!(conceal(&Args::Context, once.clone()), once, "idempotent");
    }

    /// `unit` with every placeholder written as `<the text it stands for>`.
    fn marked(unit: &str, names: &[&str]) -> String {
        service(unit, &accounts(names.iter().copied()), &mut |text| {
            Some(format!("<{text}>"))
        })
        .unwrap()
    }

    /// An instance is hidden whoever it names, known account or not, and so is an account that is
    /// a word of the name. The rest of the name stays.
    #[test]
    fn a_service_name_keeps_all_but_what_may_name_a_person() {
        let names = ["alice", "mary-ann", "ann", "CORP\\bob", "root"];
        for (unit, shown) in [
            ("nginx.service", "nginx.service"),
            ("syncthing@alice.service", "syncthing@<alice>.service"),
            // An account of a directory the server does not list.
            ("syncthing@carol.service", "syncthing@<carol>.service"),
            ("syncthing@alice", "syncthing@<alice>"),
            ("user@1000.service", "user@<1000>.service"),
            ("user@0.service", "user@0.service"),
            ("getty@tty1.service", "getty@tty1.service"),
            ("serial-getty@ttyS0.service", "serial-getty@ttyS0.service"),
            ("postgresql@16-main.service", "postgresql@16-main.service"),
            (
                "postgresql@16-alice.service",
                "postgresql@<16-alice>.service",
            ),
            ("app@a@b.service", "app@<a@b>.service"),
            ("app@.service", "app@.service"),
            ("alice.service", "<alice>.service"),
            ("backup-Alice.service", "backup-<Alice>.service"),
            ("alice_web-alice.service", "<alice>_web-<alice>.service"),
            ("alice-sync@x.service", "<alice>-sync@<x>.service"),
            ("job-mary-ann.service", "job-<mary-ann>.service"),
            ("home-mary\\x2dann.service", "home-<mary\\x2dann>.service"),
            ("home-my\\x2dalice.service", "home-my\\x2d<alice>.service"),
            ("com.bob.agent", "com.<bob>.agent"),
            // Only whole words: these name something else.
            ("annotate.service", "annotate.service"),
            ("malice.service", "malice.service"),
            ("root-fs.service", "root-fs.service"),
        ] {
            assert_eq!(marked(unit, &names), shown, "{unit}");
        }
    }

    /// The list keeps every service and its state; the accounts read with it do not leave, and
    /// without them nothing does.
    #[test]
    fn a_services_response_names_no_account_and_can_be_used_again() {
        let mut kept = Services::default();
        let mut list = |rows: Value| {
            let result = json!({"total": 3, "accounts": ["alice"], "services": rows});
            super::conceal(&Args::Services, &json!({}), result, &mut kept).unwrap()
        };
        let rows = json!([
            {"unit": "syncthing@alice.service", "active": "failed"},
            {"unit": "backup-alice.service", "active": "active"},
            {"unit": "nginx.service", "active": "active"},
        ]);
        let shown = list(rows.clone());
        assert_eq!(list(rows), shown, "the same names in a later list");
        assert!(!shown.to_string().contains("alice") && shown.get("accounts").is_none());
        assert_eq!(shown["services"][2]["unit"], "nginx.service");
        assert_eq!(shown["services"][0]["active"], "failed");
        let units: Vec<&str> = (0..2)
            .map(|at| shown["services"][at]["unit"].as_str().unwrap())
            .collect();
        let name = units[0].strip_prefix("syncthing@").unwrap();
        assert_eq!(units[1], format!("backup-{name}"), "one text, one name");

        // What the copilot asks with it is asked of the real service, commands included.
        for (args, real) in [
            (
                json!({"unit": units[0]}),
                json!({"unit": "syncthing@alice.service"}),
            ),
            (
                json!({"command": format!("systemctl restart {}", units[0]), "timeout_secs": 5}),
                json!({"command": "systemctl restart syncthing@alice.service", "timeout_secs": 5}),
            ),
            (
                json!({"script": format!("a {}\nb {}\n", units[0], units[1])}),
                json!({"script": "a syncthing@alice.service\nb backup-alice.service\n"}),
            ),
        ] {
            assert_eq!(kept.resolve(&args), Ok(real));
        }

        let bare = json!({"total": 0, "services": []});
        let sent = super::conceal(&Args::Services, &json!({}), bare, &mut kept);
        assert_eq!(sent, None, "the accounts are not known");
    }

    /// A placeholder of an earlier run names nothing, and a text a shell would change is not put
    /// into a command.
    #[test]
    fn a_name_that_cannot_be_filled_in_is_refused() {
        let mut kept = Services::default();
        let escaped = kept.placeholder("mary\\x2dann").unwrap();
        let unit = json!({"unit": format!("sync@{escaped}.service")});
        assert_eq!(
            kept.resolve(&unit),
            Ok(json!({"unit": "sync@mary\\x2dann.service"}))
        );
        let command = json!({"command": format!("systemctl status sync@{escaped}")});
        assert_eq!(kept.resolve(&command), Err(Unresolved));
        assert_eq!(Services::default().resolve(&unit), Err(Unresolved));
        let ordinary = json!({"command": "cat concealed-carry.txt", "unit": "concealed-"});
        assert_eq!(kept.resolve(&ordinary), Ok(ordinary));
    }

    /// A status is given under the name that was asked for, not one the server knows it by.
    #[test]
    fn a_status_answers_with_the_name_asked_for() {
        let args = Args::ServiceStatus {
            unit: "sync@alice.service".into(),
        };
        let asked = json!({"unit": "sync@concealed-1f2e3d4c.service"});
        let status = |unit: &str| json!({"unit": unit, "main_pid": 7});
        for answered in ["sync@alice.service", "alice-sync.service"] {
            let sent = super::conceal(&args, &asked, status(answered), &mut Services::default());
            assert_eq!(sent, Some(status("sync@concealed-1f2e3d4c.service")));
        }
    }

    /// A listing asks like content while names are off, so it never comes here then; if it did,
    /// its folder and entries would not leave.
    #[test]
    fn a_listing_names_no_folder_or_entry() {
        let listing = json!({"path": "/home/alice", "total": 2, "entries": [
            {"name": "notes.txt", "type": "file", "size": 3},
            {"name": ".ssh", "type": "folder", "size": 0},
        ]});
        assert_eq!(
            conceal(
                &Args::List {
                    path: "/home/alice".into()
                },
                listing
            ),
            json!({"path": "path-1", "total": 2, "entries": [
                {"name": "path-2", "type": "file", "size": 3},
                {"name": "path-3", "type": "folder", "size": 0},
            ]})
        );
    }
}
