//! Names and paths in automatic tool responses (design: Data disclosure, Names and paths).
//!
//! While a server's Send names and paths automatically is off, a metadata response the copilot
//! answers on its own carries no account and no path:
//!
//! - accounts other than `root` become `user-1`, `user-2` and so on: process owners (by uid; uid 0
//!   is `root` and stays 0) and the context's SSH account;
//! - paths other than `/` become `path-1`, `path-2` and so on: devices, partitions, mount points,
//!   pools and filesystem sources that are paths or remote shares, and a listing's folder and
//!   entries;
//! - the context says "this server" and has no folder.
//!
//! Aliases are stable within one response: the same account or path gets the same alias wherever
//! it appears, so a partition's pool still matches its pool. Process and service names stay,
//! because the inspection tools need them; a program named by its path (as macOS reports them)
//! keeps only its last part. Content (logs, file ranges, terminal text) is not touched here: it
//! asks each time and is sent as the person previewed it, names included, and so is
//! `arcnix.files.list`, which asks like content while the switch is off.

use std::collections::HashMap;

use serde_json::{Map, Value};

use super::args::Args;

/// The context's server name while names are not sent.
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

/// `result`, the response of the metadata tool `args` names, with its accounts and paths replaced
/// by aliases (see the module's documentation).
pub fn conceal(args: &Args, mut result: Value) -> Value {
    let Some(object) = result.as_object_mut() else {
        return result;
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
        // Unit names and their states stay; drafts and content are not metadata.
        _ => {}
    }
    result
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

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

    #[test]
    fn service_responses_keep_their_unit_names() {
        let services =
            json!({"total": 1, "services": [{"unit": "nginx.service", "active": "failed"}]});
        assert_eq!(conceal(&Args::Services, services.clone()), services);
        let status = json!({"unit": "nginx.service", "main_pid": 7, "since": "x"});
        let args = Args::ServiceStatus {
            unit: "nginx.service".into(),
        };
        assert_eq!(conceal(&args, status.clone()), status);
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
