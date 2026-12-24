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
//! Content results are lines, which the executor then holds to the tool's line and byte limits
//! once the person allows them:
//!
//! - **Logs** are the journal of the current boot on a Linux server, newest kept, one unit's or
//!   every unit's. Other systems are refused for now.
//! - **A file's lines** come from a versioned read of the whole file (at most the read limit), so
//!   the range and its version token describe one state of the file. The token is keyed with a
//!   random key this process holds: Arcnix can recognise its own tokens, and nobody can learn or
//!   guess the file's content from one. A file that is not UTF-8 text is refused.
//!
//! **Never read** (design: How consent works, step 2; the never-sent list): before a file is
//! opened or a folder listed, its path is resolved on the server (`realpath`, following links),
//! and the path asked for and the path it resolves to are both checked by [`excluded`]. A path
//! that does not resolve is refused, and so is a file whose path resolves anywhere else, so a
//! link never leads a read out of the path the person sees on the card.
//!
//! The tools that read the desktop (context, terminals) are not read here: they are refused.
use std::cmp::Ordering;
use std::sync::OnceLock;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::args::{Args, RESULT_BUDGET, SERVICE_FIELD_MAX_BYTES};
use super::canonical::canonical;
use super::executor::Fetch;
use super::redaction::{CONTEXT_AFTER, CONTEXT_BEFORE};
use crate::automation::operations::Service;
use crate::config::model::FileEntry;
use crate::connection::host::HostOs;
use crate::connection::remote::{DirectoryListing, RemoteSession};
use crate::files::text_files::Version;
use crate::observability::disks::{Filesystem, Snapshot, Space};
use crate::observability::host_capabilities::{
    DiskInventoryReader, ProcessInventoryReader, ServiceReader, SystemLogReader,
};
use crate::observability::processes::Process;
use crate::observability::system_logs::{JournalPeriod, LogQuery, LogSnapshot, LogSource};

/// A metadata result's size before redaction, at most: the rest of the result budget is room for
/// redaction to lengthen it.
pub const METADATA_BUDGET: usize = RESULT_BUDGET - 8 * 1024;

/// One tool's read through `session`.
pub fn read(session: &RemoteSession, read: &Fetch<'_>) -> Result<Value, String> {
    let failed = |error: anyhow::Error| format!("{error:#}");
    match read.args {
        Args::Processes => Ok(processes(session.read_process_inventory().map_err(failed)?)),
        Args::Services => {
            let mut result = services(session.list_services().map_err(failed)?);
            // What to hide in the names (see `names`): these go no further than Arcnix.
            let mut accounts = session.list_accounts().map_err(failed)?;
            accounts.push(read.identity.account.clone());
            result[super::names::ACCOUNTS] = json!(accounts);
            Ok(result)
        }
        Args::ServiceStatus { unit } => {
            if session.host_os().map_err(failed)? != HostOs::Linux {
                return Err("Service status needs a Linux server with systemd.".into());
            }
            service_status(&session.inspect_service(unit).map_err(failed)?)
        }
        Args::Disks => Ok(disks(&session.read_disk_inventory().map_err(failed)?)),
        Args::List { path } => {
            let resolved = session.resolve_path(path).map_err(failed)?;
            if excluded(path) || excluded(&resolved) {
                return Err(NEVER_READ.into());
            }
            let active = || !read.cancel.load(std::sync::atomic::Ordering::Acquire);
            let (found, complete) = session
                .browse_dir_within(&resolved, read.limit, &active)
                .map_err(failed)?;
            Ok(listing(found, complete))
        }
        Args::Logs {
            unit,
            lines,
            errors_only,
        } => {
            let os = session.host_os().map_err(failed)?;
            let lines = usize::try_from(*lines).map_err(|_| "Too many lines.".to_owned())?;
            let query = log_query(os, unit.as_deref(), lines, *errors_only)?;
            Ok(with_log_context(
                log_lines(&session.read_system_logs(&query).map_err(failed)?),
                lines,
                os == HostOs::Linux && !errors_only,
            ))
        }
        Args::Read { path, start, end } => {
            plain_path(session, path)?;
            let active = || !read.cancel.load(std::sync::atomic::Ordering::Acquire);
            let (bytes, version) = session
                .read_versioned_file(path, read.limit, &active)
                .map_err(failed)?;
            file_range(path, &bytes, &version, *start, *end)
        }
        Args::Context | Args::Terminal { .. } | Args::Draft { .. } | Args::Task { .. } => {
            Err("This tool does not read the server.".into())
        }
        Args::Edit { path, .. } => super::server_edits::content(session, path, read),
        // Only who it would run as: the command itself never comes this way.
        Args::Run { .. } => super::server_runs::account(session, read),
    }
}

pub(super) const THROUGH_LINK: &str =
    "The path goes through a link: ask for the path it resolves to.";
pub(super) const NEVER_READ: &str = "This path is never read.";

/// An edit's error when its file cannot be edited: not UTF-8 text, or over 1 MiB. Answered as
/// [`super::executor::Kind::NotText`].
pub const NOT_EDITABLE: &str = "The file is not text that can be edited.";

/// Refuses a file's path that is never read, or that goes through a link: what is read or changed
/// is the file the path names.
pub(super) fn plain_path(session: &RemoteSession, path: &str) -> Result<(), String> {
    let resolved = session
        .resolve_path(path)
        .map_err(|error| format!("{error:#}"))?;
    if excluded(path) || excluded(&resolved) {
        return Err(NEVER_READ.into());
    }
    if resolved != path {
        return Err(THROUGH_LINK.into());
    }
    Ok(())
}

/// Why Ask Copilot sends nothing of a file (design: Entry points; the never-sent list).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsent {
    /// The path asked for, or the path it resolves to, is on the never-sent list.
    NeverSent,
    /// The path goes through a link.
    Link,
    /// The file has more than one name (hard links), and another may be on the never-sent list.
    /// Only a local place's files are held to this.
    OtherNames,
}

/// Ask Copilot on a file's path (design: Entry points): checked as every server read checks one
/// (see **Never read** above). The path asked for and the path it resolves to are both checked by
/// [`excluded`], and a path that goes through a link, in its last component or any folder above
/// it, is not sent. Fails when the server cannot resolve it.
pub fn attachment_path(session: &RemoteSession, path: &str) -> anyhow::Result<Result<(), Unsent>> {
    if excluded(path) {
        return Ok(Err(Unsent::NeverSent));
    }
    let resolved = session.resolve_path(path)?;
    Ok(if excluded(&resolved) {
        Err(Unsent::NeverSent)
    } else if resolved != path {
        Err(Unsent::Link)
    } else {
        Ok(())
    })
}

/// Ask Copilot on a Files entry: the file's bytes, at most `limit`, when its path passes
/// [`attachment_path`] before the read and again after it, so a path changed while it was read
/// is not sent either.
pub fn attachment_file(
    session: &RemoteSession,
    path: &str,
    limit: usize,
    active: &dyn Fn() -> bool,
) -> anyhow::Result<Result<Vec<u8>, Unsent>> {
    use crate::connection::file_capabilities::BoundedFileReader;
    if let Err(unsent) = attachment_path(session, path)? {
        return Ok(Err(unsent));
    }
    let bytes = session.read_file_while(path, limit, active)?;
    Ok(attachment_path(session, path)?.map(|()| bytes))
}

/// Whether `path` is on the never-sent list (design: Redaction inside Arcnix, step 3): anything
/// under a `.ssh` folder (every account's, wherever its home is), the shadow password files and
/// their backups, `/etc/ssl/private`, and files named like private keys. Checked on the path asked
/// for and the path it resolves to.
pub fn excluded(path: &str) -> bool {
    let path = path.trim_end_matches('/');
    let components: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    if components.contains(&".ssh") {
        return true;
    }
    if matches!(
        path,
        "/etc/shadow" | "/etc/gshadow" | "/etc/shadow-" | "/etc/gshadow-"
    ) || components.starts_with(&["etc", "ssl", "private"])
    {
        return true;
    }
    let name = components
        .last()
        .copied()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let key_names = [
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
        "id_ecdsa_sk",
        "id_ed25519_sk",
        "identity",
    ];
    key_names.contains(&name.as_str())
        || (name.starts_with("ssh_host_") && name.ends_with("_key"))
        || [".key", ".ppk", ".p12", ".pfx"]
            .iter()
            .any(|extension| name.ends_with(extension))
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

/// Cuts the rows of `result[key]` to the budget again, after they became longer.
pub fn refit(result: &mut Map<String, Value>, key: &str) {
    let Some(Value::Array(rows)) = result.remove(key) else {
        return;
    };
    let before = result.remove("omitted").and_then(|count| count.as_u64());
    let fitted = fit_rows(std::mem::take(result), key, rows);
    if let Value::Object(fitted) = fitted {
        *result = fitted;
    }
    let omitted = before.unwrap_or(0) + result.get("omitted").and_then(Value::as_u64).unwrap_or(0);
    if omitted > 0 {
        result.insert("omitted".into(), omitted.into());
    }
}

/// The log entries as lines, oldest first: time, unit and message.
pub fn log_lines(snapshot: &LogSnapshot) -> Value {
    let lines: Vec<Value> = snapshot
        .entries
        .iter()
        .map(|entry| {
            let source: Vec<&str> = [entry.timestamp.as_deref(), entry.unit.as_deref()]
                .into_iter()
                .flatten()
                .collect();
            let line = if source.is_empty() {
                entry.message.clone()
            } else {
                format!("{}: {}", source.join(" "), entry.message)
            };
            Value::from(line)
        })
        .collect();
    json!({"lines": lines})
}

/// The key of this process's version tokens.
fn token_key() -> Result<&'static [u8; 32], String> {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    if let Some(key) = KEY.get() {
        return Ok(key);
    }
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|error| format!("Cannot make a version key: {error}"))?;
    Ok(KEY.get_or_init(|| key))
}

/// The token of `path` at `version`: keyed, so it names the state without revealing it.
///
/// Its form is part of the contract with the runtime, which masks runs of 64 or more hexadecimal
/// digits in what the model gets. The whole digest is in two groups of 32, so the model can hand it
/// back. The dots are compared like the rest: only the exact token names the version.
pub fn version_token(path: &str, version: &Version) -> Result<String, String> {
    let encoded = serde_json::to_vec(version).map_err(|error| error.to_string())?;
    let mut hash = Sha256::new();
    hash.update(token_key()?);
    hash.update((path.len() as u64).to_be_bytes());
    hash.update(path.as_bytes());
    hash.update(&encoded);
    let digest = hash.finalize();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let (first, second) = hex.split_at(32);
    Ok(format!("v2.{first}.{second}"))
}

/// Lines of context on each side of a content range, at most (design: How consent works, step 3).
pub const CONTEXT_LINES: usize = 200;
/// Bytes of context on each side of a content range, at most.
pub const CONTEXT_BYTES: usize = 16 * 1024;

/// The whole lines of `side` nearest the range (its end, if `before`), within the context limits.
/// `None` if the nearest line alone is over them: unknown context, which the redactor treats as
/// text that continues.
fn context(side: &[&str], before: bool) -> Option<Vec<String>> {
    let mut taken: Vec<String> = Vec::new();
    let mut bytes = 0;
    let lines: Box<dyn Iterator<Item = &&str>> = if before {
        Box::new(side.iter().rev())
    } else {
        Box::new(side.iter())
    };
    for line in lines.take(CONTEXT_LINES) {
        bytes += line.len() + 1;
        if bytes > CONTEXT_BYTES {
            if taken.is_empty() {
                return None;
            }
            break;
        }
        taken.push((*line).to_owned());
    }
    if before {
        taken.reverse();
    }
    Some(taken)
}

/// The system's log, newest `lines` entries and up to [`CONTEXT_LINES`] older ones, which are the
/// context the lines are redacted with: the journal and Windows' System events since the last boot,
/// and macOS's unified log, which is large, for the last hour without its info and debug messages.
/// Only the journal can be read for one unit.
pub fn log_query(
    os: HostOs,
    unit: Option<&str>,
    lines: usize,
    errors_only: bool,
) -> Result<LogQuery, String> {
    let (source, period, all) = match os {
        HostOs::Linux => (LogSource::Journal, JournalPeriod::Boot, None),
        HostOs::Windows => (LogSource::WindowsSystem, JournalPeriod::Boot, None),
        HostOs::MacOs => (LogSource::Unified, JournalPeriod::RecentHour, Some(5)),
        HostOs::Unknown => {
            return Err("Logs need Linux with systemd, macOS or Windows.".into());
        }
    };
    if unit.is_some() && os != HostOs::Linux {
        return Err("Only a Linux server's logs can be read for one unit.".into());
    }
    Ok(LogQuery {
        source,
        unit: unit.unwrap_or_default().to_owned(),
        priority: if errors_only { Some(3) } else { all },
        period,
        limit: lines,
        context: CONTEXT_LINES,
    })
}

/// Splits the oldest entries beyond the `lines` asked for off into the context before them. The
/// newest entry is the journal's end for now, so nothing follows. `whole` says that no entries were
/// left out for their severity or time. When some may have been, what surrounds the lines is not
/// known, and the redactor treats them as text that continues.
pub fn with_log_context(mut result: Value, lines: usize, whole: bool) -> Value {
    let Some(Value::Array(all)) = result.get_mut("lines") else {
        return result;
    };
    let all: Vec<String> = std::mem::take(all)
        .into_iter()
        .filter_map(|line| line.as_str().map(str::to_owned))
        .collect();
    let split = all.len().saturating_sub(lines);
    let (older, asked) = all.split_at(split);
    let older: Vec<&str> = older.iter().map(String::as_str).collect();
    result["lines"] = json!(asked);
    // Fewer entries than asked for plus context: the journal (for this boot) starts here.
    let before = if whole && all.len() < lines + CONTEXT_LINES {
        context(&older, true)
    } else {
        context(&older, true).filter(|before| !before.is_empty())
    };
    if let Some(before) = before {
        result[CONTEXT_BEFORE] = json!(before);
    }
    if whole {
        result[CONTEXT_AFTER] = json!([]);
    }
    result
}

/// Lines `start` to `end` of a text file, counted from 1, with the file's line count and version
/// token, and the lines around them as context for redaction. A range past the end returns the
/// lines there are.
pub fn file_range(
    path: &str,
    bytes: &[u8],
    version: &Version,
    start: u64,
    end: u64,
) -> Result<Value, String> {
    let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let text = std::str::from_utf8(text).map_err(|_| "The file is not UTF-8 text.".to_owned())?;
    if text.contains('\0') {
        return Err("The file is not text.".into());
    }
    let all: Vec<&str> = text
        .split_inclusive('\n')
        .map(|line| line.trim_end_matches('\n').trim_end_matches('\r'))
        .collect();
    let first = usize::try_from(start.max(1) - 1).unwrap_or(usize::MAX);
    let last = usize::try_from(end).unwrap_or(usize::MAX).min(all.len());
    let lines: Vec<&str> = all.get(first..last).unwrap_or_default().to_vec();
    let mut result = json!({
        "path": path,
        "start": start,
        "total_lines": all.len(),
        "lines": lines,
        "version": version_token(path, version)?,
    });
    if !lines.is_empty() {
        result["end"] = (first + lines.len()).into();
        if let Some(before) = context(&all[..first], true) {
            result[CONTEXT_BEFORE] = json!(before);
        }
        if let Some(after) = context(&all[last..], false) {
            result[CONTEXT_AFTER] = json!(after);
        }
    }
    Ok(result)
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

/// A folder's entries: name, type, size and time, folders first, then by name. `complete` is
/// whether every entry was read: if not, `more` says so and no total is claimed.
pub fn listing(mut listing: DirectoryListing, complete: bool) -> Value {
    listing
        .entries
        .sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.name.cmp(&b.name)));
    let mut base = Map::new();
    base.insert("path".into(), listing.path.clone().into());
    if complete {
        base.insert("total".into(), listing.entries.len().into());
    } else {
        base.insert("more".into(), true.into());
    }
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

    /// Review 2, P1: the never-sent list, by path asked for or resolved, wherever the home is;
    /// ordinary neighbours are not on it.
    #[test]
    fn the_never_sent_paths_are_excluded() {
        for path in [
            "/.ssh/review-marker.txt",
            "/home/deploy/.ssh/authorized_keys",
            "/root/.ssh",
            "/root/.ssh/",
            "/srv/app/.ssh/config",
            "/etc/shadow",
            "/etc/gshadow-",
            "/etc/ssl/private",
            "/etc/ssl/private/site.key",
            "/etc/ssh/ssh_host_ed25519_key",
            "/home/deploy/backup/id_rsa",
            "/opt/certs/Client.P12",
            "/home/deploy/putty.ppk",
        ] {
            assert!(excluded(path), "{path}");
        }
        for path in [
            "/",
            "/etc/passwd",
            "/etc/shadowsocks.json",
            "/etc/ssh/ssh_host_ed25519_key.pub",
            "/home/deploy/.ssh_backup_notes.txt",
            "/home/deploy/id_rsa.pub",
            "/etc/ssl/certs/site.pem",
            "/srv/keys.txt",
        ] {
            assert!(!excluded(path), "{path}");
        }
    }

    /// Review 2, P2: a listing cut short by its read limit claims no total.
    #[test]
    fn an_incomplete_listing_claims_no_total() {
        let result = listing(
            DirectoryListing {
                path: "/srv".into(),
                entries: Vec::new(),
                skipped_unsupported: 0,
            },
            false,
        );
        assert_eq!(result, json!({"path": "/srv", "more": true, "entries": []}));
    }

    fn version(byte: u8) -> Version {
        Version {
            hash: [byte; 32],
            size: 3,
            modified: Some(1),
            mode: 0o644,
            uid: Some(0),
            gid: Some(0),
        }
    }

    /// A file range is the lines asked for, counted from 1, past the end cut to what there is,
    /// with a BOM and CRLF removed; the executor accepts it with its version token. Binary files
    /// are refused.
    #[test]
    fn a_file_range_is_its_lines_and_version() {
        let bytes = b"\xef\xbb\xbfone\r\ntwo\nthree\nfour";
        let range = file_range("/etc/a.conf", bytes, &version(1), 2, 3).unwrap();
        assert_eq!(range["lines"], json!(["two", "three"]));
        assert_eq!(
            (range["start"].clone(), range["end"].clone()),
            (json!(2), json!(3))
        );
        assert_eq!(range["total_lines"], 4);
        let first = file_range("/etc/a.conf", bytes, &version(1), 1, 1).unwrap();
        assert_eq!(first["lines"], json!(["one"]), "without its BOM and CR");
        let past = file_range("/etc/a.conf", bytes, &version(1), 3, 99).unwrap();
        assert_eq!(past["lines"], json!(["three", "four"]));
        assert_eq!(past["end"], 4);
        let beyond = file_range("/etc/a.conf", bytes, &version(1), 9, 12).unwrap();
        assert_eq!(beyond["lines"], json!([]));
        assert!(beyond.get("end").is_none());
        let read = Args::Read {
            path: "/etc/a.conf".into(),
            start: 2,
            end: 3,
        };
        assert!(args::fit(&read, range).is_ok());
        assert!(file_range("/a", b"\xff\xfe", &version(1), 1, 2).is_err());
        assert!(file_range("/a", b"a\0b", &version(1), 1, 2).is_err());
    }

    /// A version token names one path at one version, never the same for another, and is not the
    /// content's hash: nobody can check a guess of the content against it.
    #[test]
    fn a_version_token_names_its_state_without_revealing_it() {
        let token = version_token("/etc/a.conf", &version(1)).unwrap();
        assert_eq!(token, version_token("/etc/a.conf", &version(1)).unwrap());
        assert_ne!(token, version_token("/etc/b.conf", &version(1)).unwrap());
        assert_ne!(token, version_token("/etc/a.conf", &version(2)).unwrap());
        assert!(token.len() <= args::VERSION_MAX_BYTES);
        // Without the key, anyone could recompute it from a guess of the file.
        let path = "/etc/a.conf";
        let mut unkeyed = Sha256::new();
        unkeyed.update((path.len() as u64).to_be_bytes());
        unkeyed.update(path.as_bytes());
        unkeyed.update(serde_json::to_vec(&version(1)).unwrap());
        let unkeyed: String = unkeyed
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        // The whole digest, in groups the runtime does not mask.
        let groups: Vec<&str> = token.split('.').collect();
        assert_eq!(groups[0], "v2");
        assert_eq!(
            groups[1..].iter().map(|g| g.len()).collect::<Vec<_>>(),
            [32, 32]
        );
        let digest = groups[1..].concat();
        assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(digest, unkeyed);
        assert_ne!(digest, "01".repeat(32), "not the content's hash");
    }

    /// A file range carries the whole lines around it as context, up to 200 lines or 16 KiB a
    /// side, and an empty side at the file's start or end. A side whose nearest line alone is over
    /// the limit is left out (unknown).
    #[test]
    fn a_file_range_carries_its_context() {
        let text: String = (1..=500).map(|n| format!("line {n}\n")).collect();
        let range = file_range("/a", text.as_bytes(), &version(1), 250, 251).unwrap();
        let before = range[CONTEXT_BEFORE].as_array().unwrap();
        let after = range[CONTEXT_AFTER].as_array().unwrap();
        assert_eq!((before.len(), after.len()), (CONTEXT_LINES, CONTEXT_LINES));
        assert_eq!(
            (before[199].as_str(), after[0].as_str()),
            (Some("line 249"), Some("line 252"))
        );
        let edges = file_range("/a", text.as_bytes(), &version(1), 1, 500).unwrap();
        assert_eq!(
            (edges[CONTEXT_BEFORE].clone(), edges[CONTEXT_AFTER].clone()),
            (json!([]), json!([]))
        );

        let wide = "w".repeat(1000);
        let text = format!(
            "{}middle\n{}huge\n",
            format!("{wide}\n").repeat(40),
            "h".repeat(CONTEXT_BYTES)
        );
        let range = file_range("/a", text.as_bytes(), &version(1), 41, 41).unwrap();
        assert_eq!(range["lines"], json!(["middle"]));
        let before = range[CONTEXT_BEFORE].as_array().unwrap();
        assert!(!before.is_empty() && before.len() < 40, "held to 16 KiB");
        assert!(
            range.get(CONTEXT_AFTER).is_none(),
            "one line over the limit: unknown"
        );
        let past = file_range("/a", b"one\n", &version(1), 5, 9).unwrap();
        assert!(
            past.get(CONTEXT_BEFORE).is_none(),
            "nothing read, nothing to redact"
        );
    }

    /// Logs are read with up to 200 older entries, which become the context before the lines
    /// asked for; fewer than that means the journal starts there.
    #[test]
    fn log_lines_carry_older_entries_as_context() {
        let lines =
            |n: usize| json!({"lines": (1..=n).map(|i| format!("e{i}")).collect::<Vec<_>>()});
        let full = with_log_context(lines(CONTEXT_LINES + 3), 3, true);
        assert_eq!(full["lines"], json!(["e201", "e202", "e203"]));
        assert_eq!(
            full[CONTEXT_BEFORE].as_array().unwrap().len(),
            CONTEXT_LINES
        );
        assert_eq!(full[CONTEXT_AFTER], json!([]));
        let query = log_query(HostOs::Linux, Some("nginx.service"), 3, false).unwrap();
        assert_eq!(
            (query.limit, query.context, query.unit.as_str()),
            (3, CONTEXT_LINES, "nginx.service")
        );
        assert!(matches!(query.period, JournalPeriod::Boot));
        let short = with_log_context(lines(2), 3, true);
        assert_eq!(short["lines"], json!(["e1", "e2"]));
        assert_eq!(short[CONTEXT_BEFORE], json!([]), "the journal starts here");

        // Entries were left out: nothing is said to start or end here.
        let errors = with_log_context(lines(2), 3, false);
        assert_eq!(errors["lines"], json!(["e1", "e2"]));
        assert!(errors.get(CONTEXT_BEFORE).is_none() && errors.get(CONTEXT_AFTER).is_none());
        let errors = with_log_context(lines(5), 3, false);
        assert_eq!(errors[CONTEXT_BEFORE], json!(["e1", "e2"]));
    }

    /// A key that starts among the older entries is redacted in the lines asked for, at every count
    /// a call may ask for: its body alone would not look like one behind a time and a unit.
    #[test]
    fn a_key_that_starts_in_the_context_is_redacted_at_every_count() {
        use super::super::redaction::Redactor;
        for asked in [1, 300, 301, 500] {
            let mut all: Vec<_> = (0..asked + CONTEXT_LINES)
                .map(|i| format!("12:00:00 app.service: line {i}"))
                .collect();
            all[CONTEXT_LINES - 2] = "12:00:00 app.service: -----BEGIN PRIVATE KEY-----".into();
            all[CONTEXT_LINES - 1] = "12:00:00 app.service: MIIEvQIBADANBgkqhkiG9w0B".into();
            all[CONTEXT_LINES] = "12:00:00 app.service: AQEFAASCBKcwggSjAgEAAoIB".into();
            if asked > 2 {
                all[CONTEXT_LINES + 1] = "12:00:00 app.service: -----END PRIVATE KEY-----".into();
            }
            for whole in [true, false] {
                let read = with_log_context(json!({"lines": all}), asked, whole);
                assert_eq!(read["lines"].as_array().unwrap().len(), asked);
                let (sent, _) = Redactor::default().content(&read).unwrap();
                let lines = sent["lines"].as_array().unwrap();
                assert_eq!(lines.len(), asked);
                assert!(!sent.to_string().contains("AQEFAASCBKcw"), "{asked}");
                if asked > 2 {
                    let last = format!("12:00:00 app.service: line {}", asked + CONTEXT_LINES - 1);
                    assert_eq!(lines[asked - 1], json!(last));
                }
            }
        }
    }

    /// Each system's own log, bounded, and errors only on request. A unit is never dropped
    /// silently where it cannot be asked for.
    #[test]
    fn each_system_has_its_log_query() {
        let query = |os, errors_only| {
            let query = log_query(os, None, 10, errors_only).unwrap();
            assert_eq!((query.limit, query.context), (10, CONTEXT_LINES));
            (query.source, query.period, query.priority)
        };
        let (boot, hour) = (JournalPeriod::Boot, JournalPeriod::RecentHour);
        for (os, source, period, all) in [
            (HostOs::Linux, LogSource::Journal, boot, None),
            (HostOs::Windows, LogSource::WindowsSystem, boot, None),
            (HostOs::MacOs, LogSource::Unified, hour, Some(5)),
        ] {
            assert_eq!(query(os, false), (source, period, all));
            assert_eq!(query(os, true), (source, period, Some(3)));
            let one = log_query(os, Some("nginx.service"), 10, true);
            assert_eq!(one.is_ok(), os == HostOs::Linux, "{os:?}");
        }
        assert!(log_query(HostOs::Unknown, None, 10, false).is_err());
    }

    /// Log entries become lines of time, unit and message, oldest first.
    #[test]
    fn log_entries_become_lines() {
        use crate::observability::system_logs::LogEntry;
        let entry = |timestamp: Option<&str>, unit: Option<&str>, message: &str| LogEntry {
            timestamp: timestamp.map(Into::into),
            unit: unit.map(Into::into),
            priority: Some(3),
            message: message.into(),
        };
        let snapshot = LogSnapshot {
            source: LogSource::Journal,
            entries: vec![
                entry(Some("12:00:01"), Some("nginx.service"), "started"),
                entry(None, None, "bare"),
            ],
            warnings: vec!["SECRET-WARNING".into()],
        };
        let lines = log_lines(&snapshot);
        assert_eq!(
            lines,
            json!({"lines": ["12:00:01 nginx.service: started", "bare"]})
        );
        let logs = Args::Logs {
            unit: None,
            lines: 100,
            errors_only: false,
        };
        assert!(args::fit(&logs, lines).is_ok());
    }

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

    /// Rows that became longer are cut to the budget again, and every cut one is counted.
    #[test]
    fn rows_that_grew_are_cut_again() {
        let list = (0..2_000).map(|n| service(&format!("job@{n}.service"), "active"));
        let mut result = services(list.collect());
        let object = result.as_object_mut().unwrap();
        for row in object["services"].as_array_mut().unwrap() {
            row["unit"] = "x".repeat(60).into();
        }
        refit(object, "services");
        let kept = object["services"].as_array().unwrap().len();
        assert_eq!(object["omitted"], 2_000 - kept);
        assert_eq!(object["total"], 2_000);
        assert!(canonical(&result).len() <= METADATA_BUDGET && kept > 100);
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
        let result = listing(
            DirectoryListing {
                path: "/srv".into(),
                entries: vec![
                    file("b.txt", false, false),
                    file("z", true, false),
                    file("a", false, true),
                ],
                skipped_unsupported: 2,
            },
            true,
        );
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
