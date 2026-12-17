//! What each server tool reads through a reader session, and the JSON the model gets from it
//! (design: Tools; Slice 6 plan, order of work, step 3).
//!
//! The reads reuse Arcnix's own: the process, service and disk inventories, a service's
//! `systemctl show` fields, and the file browser's listing. Each runs a fixed command or SFTP call
//! with its own bounds (a command's output is cut at 1 MiB and 15 seconds), well within the
//! reader's [`Fetch::limit`], and a cut connection ends it at once.
//!
//! The results are structured metadata only, built field by field:
//!
//! - Free text a server keeps about a thing (a service's description, a file's owner) is left out,
//!   and so is anything a later read would need the person's consent for.
//! - Rows that do not fit the result budget are left out, the least telling first, and `omitted`
//!   says how many. The budget keeps room for redaction to lengthen the result, which the executor
//!   then holds to the tool's limits.
//!
//! Content tools (logs, a file's lines) and the tools that read the desktop (context, terminals)
//! are not read here yet: they are refused.
use std::cmp::Ordering;

use serde_json::{Map, Value, json};

use super::args::{Args, RESULT_BUDGET, SERVICE_FIELD_MAX_BYTES};
use super::canonical::canonical;
use super::executor::Fetch;
use crate::automation::operations::Service;
use crate::config::model::FileEntry;
use crate::connection::host::HostOs;
use crate::connection::remote::{DirectoryListing, RemoteSession};
use crate::observability::disks::{Filesystem, Snapshot, Space};
use crate::observability::host_capabilities::{
    DiskInventoryReader, ProcessInventoryReader, ServiceReader,
};
use crate::observability::processes::Process;

/// A metadata result's size before redaction, at most: the rest of the result budget is room for
/// redaction to lengthen it.
pub const METADATA_BUDGET: usize = RESULT_BUDGET - 8 * 1024;

/// One tool's read through `session`. Only the metadata tools read the server yet.
pub fn read(session: &RemoteSession, read: &Fetch<'_>) -> Result<Value, String> {
    let failed = |error: anyhow::Error| format!("{error:#}");
    match read.args {
        Args::Processes => Ok(processes(session.read_process_inventory().map_err(failed)?)),
        Args::Services => Ok(services(session.list_services().map_err(failed)?)),
        Args::ServiceStatus { unit } => {
            if session.host_os().map_err(failed)? != HostOs::Linux {
                return Err("Service status needs a Linux server with systemd.".into());
            }
            service_status(&session.inspect_service(unit).map_err(failed)?)
        }
        Args::Disks => Ok(disks(&session.read_disk_inventory().map_err(failed)?)),
        Args::List { path } => Ok(listing(session.browse_dir(path).map_err(failed)?)),
        Args::Logs { .. } | Args::Read { .. } => {
            Err("Reading content is not available yet.".into())
        }
        Args::Context | Args::Terminal { .. } | Args::Draft { .. } => {
            Err("This tool does not read the server.".into())
        }
    }
}

/// `{key: rows, ...base}` with as many of `rows`, in order, as fit [`METADATA_BUDGET`], and
/// `omitted` when any did not.
fn fit_rows(base: Map<String, Value>, key: &str, rows: Vec<Value>) -> Value {
    let total = rows.len();
    let mut result = Value::Object(base);
    result[key] = Value::Array(Vec::new());
    // Room for the omitted count, written only if needed.
    let mut size = canonical(&result).len() + r#","omitted":"#.len() + 20;
    let mut kept = Vec::new();
    for row in rows {
        let row_size = canonical(&row).len() + 1;
        if size + row_size > METADATA_BUDGET {
            break;
        }
        size += row_size;
        kept.push(row);
    }
    let omitted = total - kept.len();
    result[key] = Value::Array(kept);
    if omitted > 0 {
        result["omitted"] = omitted.into();
    }
    result
}

fn cpu(process: &Process) -> f64 {
    process.cpu_percent.unwrap_or(-1.0)
}

/// The processes, busiest first: by CPU, then memory.
pub fn processes(mut list: Vec<Process>) -> Value {
    list.sort_by(|a, b| {
        cpu(b)
            .partial_cmp(&cpu(a))
            .unwrap_or(Ordering::Equal)
            .then(b.resident_bytes.cmp(&a.resident_bytes))
            .then(a.pid.cmp(&b.pid))
    });
    let rows = list
        .iter()
        .map(|process| {
            json!({
                "pid": process.pid,
                "uid": process.uid,
                "cpu_percent": process.cpu_percent.map(|cpu| (cpu * 10.0).round() / 10.0),
                "resident_bytes": process.resident_bytes,
                "program": process.program,
            })
        })
        .collect();
    let mut base = Map::new();
    base.insert("total".into(), list.len().into());
    fit_rows(base, "processes", rows)
}

/// How telling a service's state is: failed first, then changing, then the rest.
fn concern(service: &Service) -> u8 {
    match service.active.as_str() {
        "failed" => 0,
        "active" | "inactive" => 2,
        _ => 1,
    }
}

/// The services and their states, the failed and changing ones first. Their descriptions are
/// left out.
pub fn services(mut list: Vec<Service>) -> Value {
    list.sort_by(|a, b| concern(a).cmp(&concern(b)).then(a.unit.cmp(&b.unit)));
    let rows = list
        .iter()
        .map(|service| {
            json!({
                "unit": service.unit,
                "load": service.load,
                "active": service.active,
                "sub": service.sub,
                "startup": service.startup,
            })
        })
        .collect();
    let mut base = Map::new();
    base.insert("total".into(), list.len().into());
    fit_rows(base, "services", rows)
}

/// The structured fields of `systemctl show`'s output, under their tool names: never the unit's
/// description, file or log lines. A field the server left empty is null; one too long fails the
/// read rather than reach the model cut.
pub fn service_status(shown: &str) -> Result<Value, String> {
    const TEXT: [(&str, &str); 6] = [
        ("Id", "unit"),
        ("LoadState", "load_state"),
        ("ActiveState", "active_state"),
        ("SubState", "sub_state"),
        ("UnitFileState", "unit_file_state"),
        ("ActiveEnterTimestamp", "since"),
    ];
    const NUMBERS: [(&str, &str); 2] = [("MainPID", "main_pid"), ("ExecMainStatus", "exit_status")];
    let property = |name: &str| {
        shown
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let mut status = Map::new();
    for (name, field) in TEXT {
        let value = match property(name) {
            Some(text) if text.len() > SERVICE_FIELD_MAX_BYTES => {
                return Err(format!("The service's {field} is too long."));
            }
            Some(text) => Value::from(text),
            None => Value::Null,
        };
        status.insert(field.into(), value);
    }
    for (name, field) in NUMBERS {
        let value = match property(name) {
            Some(text) => text
                .parse::<i64>()
                .map(Value::from)
                .map_err(|_| format!("The service's {field} is not a number."))?,
            None => Value::Null,
        };
        status.insert(field.into(), value);
    }
    if status["unit"].is_null() {
        return Err("The server did not name the service.".into());
    }
    Ok(Value::Object(status))
}

fn space(space: &Space) -> Value {
    json!({"size": space.size, "used": space.used, "available": space.available})
}

fn filesystem(filesystem: &Filesystem) -> Value {
    json!({
        "source": filesystem.source,
        "target": filesystem.target,
        "kind": filesystem.kind,
        "space": space(&filesystem.space),
    })
}

/// The disks with their partitions, shared pools, and mounted filesystems; the fullest
/// filesystems first. Labels are left out.
pub fn disks(snapshot: &Snapshot) -> Value {
    let disks: Vec<Value> = snapshot
        .disks
        .iter()
        .map(|disk| {
            json!({
                "path": disk.path,
                "model": disk.model,
                "size": disk.size,
                "partitions": disk.partitions.iter().map(|partition| json!({
                    "path": partition.path,
                    "kind": partition.kind,
                    "size": partition.size,
                    "space": space(&partition.space),
                    "mounts": partition.mounts,
                    "pool": partition.pool,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let pools: Vec<Value> = snapshot
        .pools
        .iter()
        .map(|pool| {
            json!({
                "path": pool.path,
                "stores": pool.stores,
                "space": space(&pool.space),
                "volumes": pool.volumes.iter().map(filesystem).collect::<Vec<_>>(),
            })
        })
        .collect();
    let full = |filesystem: &&Filesystem| {
        let Space { size, used, .. } = filesystem.space;
        match (size, used) {
            (Some(size), Some(used)) if size > 0 => used as f64 / size as f64,
            _ => -1.0,
        }
    };
    let mut mounted: Vec<&Filesystem> = snapshot.filesystems.iter().collect();
    mounted.sort_by(|a, b| {
        full(b)
            .partial_cmp(&full(a))
            .unwrap_or(Ordering::Equal)
            .then(a.target.cmp(&b.target))
    });
    let mut base = Map::new();
    base.insert("disks".into(), disks.into());
    base.insert("pools".into(), pools.into());
    fit_rows(
        base,
        "filesystems",
        mounted.into_iter().map(filesystem).collect(),
    )
}

fn entry(entry: &FileEntry) -> Value {
    let kind = if entry.is_symlink {
        "link"
    } else if entry.is_dir {
        "folder"
    } else {
        "file"
    };
    json!({
        "name": entry.name,
        "type": kind,
        "size": entry.size,
        "modified": entry.modified,
    })
}

/// A folder's entries: name, type, size and time, folders first, then by name.
pub fn listing(mut listing: DirectoryListing) -> Value {
    listing
        .entries
        .sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.name.cmp(&b.name)));
    let mut base = Map::new();
    base.insert("path".into(), listing.path.clone().into());
    base.insert("total".into(), listing.entries.len().into());
    if listing.skipped_unsupported > 0 {
        base.insert("unreadable".into(), listing.skipped_unsupported.into());
    }
    fit_rows(base, "entries", listing.entries.iter().map(entry).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::copilot::args;
    use crate::observability::disks::{Disk, Partition};

    fn process(pid: u32, cpu: Option<f64>, resident: u64) -> Process {
        Process {
            pid,
            uid: Some(1000),
            cpu_percent: cpu,
            resident_bytes: resident,
            program: format!("prog-{pid}"),
        }
    }

    fn service(unit: &str, active: &str) -> Service {
        Service {
            unit: unit.into(),
            load: "loaded".into(),
            active: active.into(),
            sub: "running".into(),
            description: "SECRET-DESCRIPTION".into(),
            startup: "enabled".into(),
        }
    }

    /// Processes come busiest first, rounded, and a server with more than fit keeps the busiest
    /// and says how many it left out: within the budget, so the executor accepts the result.
    #[test]
    fn processes_keep_the_busiest_within_the_budget() {
        let result = processes(vec![
            process(3, None, 10),
            process(1, Some(0.04), 50),
            process(2, Some(12.345), 1),
            process(4, Some(0.04), 90),
        ]);
        let pids: Vec<u64> = result["processes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["pid"].as_u64().unwrap())
            .collect();
        assert_eq!(pids, [2, 4, 1, 3]);
        assert_eq!(result["processes"][0]["cpu_percent"], json!(12.3));
        assert_eq!(result["processes"][3]["cpu_percent"], Value::Null);
        assert_eq!(result["total"], 4);
        assert!(result.get("omitted").is_none());

        let many: Vec<Process> = (0..5_000).map(|pid| process(pid, Some(1.0), 1)).collect();
        let result = processes(many);
        let kept = result["processes"].as_array().unwrap().len();
        assert!(kept > 100, "{kept}");
        assert_eq!(result["omitted"], 5_000 - kept);
        assert!(canonical(&result).len() <= METADATA_BUDGET);
        assert!(args::fit(&Args::Processes, result).is_ok());
    }

    /// Services come failed, then changing, then the rest, and never with their descriptions.
    #[test]
    fn services_put_trouble_first_and_leave_descriptions_out() {
        let result = services(vec![
            service("b.service", "active"),
            service("c.service", "activating"),
            service("d.service", "failed"),
            service("a.service", "inactive"),
        ]);
        let units: Vec<&str> = result["services"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["unit"].as_str().unwrap())
            .collect();
        assert_eq!(units, ["d.service", "c.service", "a.service", "b.service"]);
        assert!(!canonical(&result).contains("SECRET-DESCRIPTION"));
    }

    /// `systemctl show` becomes exactly the status fields, which the executor accepts; the
    /// description is dropped, empty values are null, and malformed values fail.
    #[test]
    fn a_service_status_is_only_its_structured_fields() {
        let shown = "Id=nginx.service\nDescription=SECRET-DESCRIPTION\nLoadState=loaded\n\
                     ActiveState=failed\nSubState=failed\nMainPID=0\nUnitFileState=enabled\n\
                     Result=exit-code\nExecMainStatus=1\nActiveEnterTimestamp=\n";
        let status = service_status(shown).unwrap();
        assert_eq!(
            status,
            json!({
                "unit": "nginx.service", "load_state": "loaded", "active_state": "failed",
                "sub_state": "failed", "unit_file_state": "enabled", "since": null,
                "main_pid": 0, "exit_status": 1,
            })
        );
        let unit = Args::ServiceStatus {
            unit: "nginx.service".into(),
        };
        assert!(args::fit(&unit, status).is_ok());
        assert!(service_status("Id=a.service\nMainPID=x\n").is_err());
        assert!(service_status("LoadState=loaded\n").is_err(), "no unit");
        let long = format!("Id=a.service\nSubState={}\n", "x".repeat(300));
        assert!(service_status(&long).is_err());
    }

    /// Disks keep their structure without labels; the fullest filesystems come first, and many
    /// mounts are cut to the budget.
    #[test]
    fn disks_put_the_fullest_filesystems_first() {
        let mount = |target: &str, size: u64, used: u64| Filesystem {
            source: "/dev/sda1".into(),
            label: "SECRET-LABEL".into(),
            target: target.into(),
            kind: "ext4".into(),
            space: Space {
                size: Some(size),
                used: Some(used),
                available: Some(size - used),
            },
        };
        let snapshot = Snapshot {
            disks: vec![Disk {
                path: "/dev/sda".into(),
                model: "Disk".into(),
                size: Some(100),
                partitions: vec![Partition {
                    path: "/dev/sda1".into(),
                    label: "SECRET-LABEL".into(),
                    kind: "ext4".into(),
                    size: Some(100),
                    mounts: vec!["/".into()],
                    ..Partition::default()
                }],
            }],
            pools: Vec::new(),
            filesystems: vec![
                mount("/a", 100, 10),
                mount("/b", 100, 95),
                mount("/c", 100, 50),
            ],
        };
        let result = disks(&snapshot);
        let targets: Vec<&str> = result["filesystems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["target"].as_str().unwrap())
            .collect();
        assert_eq!(targets, ["/b", "/c", "/a"]);
        assert_eq!(result["disks"][0]["partitions"][0]["path"], "/dev/sda1");
        assert_eq!(result["disks"][0]["partitions"][0]["mounts"], json!(["/"]));
        assert!(!canonical(&result).contains("SECRET-LABEL"));

        let many = Snapshot {
            filesystems: (0..5_000)
                .map(|n| mount(&format!("/mnt/{n}"), 100, 1))
                .collect(),
            ..Snapshot::default()
        };
        let result = disks(&many);
        assert!(result["omitted"].as_u64().unwrap() > 0);
        assert!(args::fit(&Args::Disks, result).is_ok());
    }

    /// A listing gives name, type, size and time, folders first, and never the owner's
    /// permissions or full paths of entries.
    #[test]
    fn a_listing_is_names_types_sizes_and_times() {
        let file = |name: &str, dir: bool, link: bool| FileEntry {
            hidden_attribute: false,
            name: name.into(),
            path: format!("/srv/SECRET-PATH/{name}"),
            is_dir: dir,
            is_symlink: link,
            size: 7,
            modified: Some(1_700_000_000),
            permissions: Some(0o600),
        };
        let result = listing(DirectoryListing {
            path: "/srv".into(),
            entries: vec![
                file("b.txt", false, false),
                file("z", true, false),
                file("a", false, true),
            ],
            skipped_unsupported: 2,
        });
        assert_eq!(
            result,
            json!({
                "path": "/srv", "total": 3, "unreadable": 2,
                "entries": [
                    {"name": "z", "type": "folder", "size": 7, "modified": 1_700_000_000},
                    {"name": "a", "type": "link", "size": 7, "modified": 1_700_000_000},
                    {"name": "b.txt", "type": "file", "size": 7, "modified": 1_700_000_000},
                ],
            })
        );
        assert!(!canonical(&result).contains("SECRET-PATH"));
    }
}
