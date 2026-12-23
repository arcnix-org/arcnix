//! Saving an approved file edit (design: File edits, Execution; M2c).
//!
//! A new file takes the place of the old one in one step, so a save that stops anywhere leaves the
//! old file whole. That makes it answer for everything the old one had: SFTP shows neither access
//! control lists nor hard links, and a file replaced without them can be open to more accounts than
//! before. So a program on the server does every save (`save_edit.py`). It carries over what it
//! can, compares it before the step and after it, and refuses the rest with the file as it was.
//! There is no other way to save: a server that cannot run it keeps its file.
//!
//! The program runs as the account that signed in, with no more rights than it has. Only a card
//! that said administrator has it started through sudo: nothing here turns to root by itself, and a
//! save that failed as the account stays failed. It is started, given the change and believed as an
//! approved command's helper is ([`super::server_runs`]).
//!
//! The file must still be the version the change was made for, by the path that was approved:
//! checked here before the approval is used up, and by the program first and right before the step.
//! Nothing locks the file: a change made between that last check and the step is not seen.
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::edits::{Change, hex};
use super::executor::{Doubt, Fetch, Kind, Run, RunEnd};
use super::server_reads::NO_SHELL;
use super::server_tools::{self, NOT_EDITABLE};
use crate::connection::file_capabilities::FileErrorKind;
use crate::connection::remote::{ChangedWhileRead, RemoteSession};
use crate::files::text_files::{LIMIT, Version};

/// The whole file an edit names, with its version, and the effective user id of the account that
/// would save it. Only Arcnix sees it: the card is made from it, and nothing of it is sent.
pub(super) fn content(
    session: &RemoteSession,
    path: &str,
    read: &Fetch<'_>,
) -> Result<Value, String> {
    // Only the program saves, so a connection that runs none is told before there is a card.
    if matches!(session.command_shell(), Ok(false)) {
        return Err(NO_SHELL.to_owned());
    }
    server_tools::plain_path(session, path)?;
    let active = || !read.cancel.load(std::sync::atomic::Ordering::Acquire);
    let told = |error: anyhow::Error| format!("{error:#}");
    if session.file_metadata(path).map_err(told)?.size > LIMIT as u64 {
        return Err(NOT_EDITABLE.to_owned());
    }
    let (bytes, version) = session
        .read_versioned_file(path, LIMIT, &active)
        .map_err(told)?;
    let text = String::from_utf8(bytes).map_err(|_| NOT_EDITABLE.to_owned())?;
    let account = super::server_runs::account(session, read).unwrap_or_default();
    Ok(json!({"text": text, "version": version, "euid": account["euid"]}))
}

/// The version of `change`'s file now.
pub(super) fn version(session: &RemoteSession, change: &Change) -> Result<Version, Kind> {
    server_tools::plain_path(session, change.path()).map_err(|_| Kind::Failed)?;
    let read = session.read_versioned_file(change.path(), 4 * LIMIT, &|| true);
    read.map(|(_, version)| version).map_err(|_| Kind::Failed)
}

/// Why a file that could not be compared is left alone.
fn left_alone(error: &anyhow::Error) -> Kind {
    if error.is::<ChangedWhileRead>() {
        return Kind::Conflict;
    }
    match FileErrorKind::classify(error) {
        FileErrorKind::Conflict | FileErrorKind::NotFound => Kind::Conflict,
        FileErrorKind::Disconnected => Kind::NotConnected,
        FileErrorKind::PermissionDenied | FileErrorKind::Unknown => Kind::NotSaved,
    }
}

/// Saves the change `run` was approved for, which starts from `base` of `path`.
pub(super) fn save(session: &RemoteSession, run: &Run<'_>, path: &str, base: &Version) -> RunEnd {
    // Most conflicts show here, while the approval is still unused.
    if server_tools::plain_path(session, path).is_err() {
        return RunEnd::Refused(Kind::Conflict);
    }
    let wanted = || !run.cancelled() && Instant::now() < run.ready_by();
    RunEnd::Refused(match session.read_versioned_file(path, LIMIT, &wanted) {
        Ok((_, version)) if version == *base => match session.command_shell() {
            Ok(true) => return replace(session, run, path, base),
            Ok(false) => Kind::NoShell,
            Err(_) => Kind::NotConnected,
        },
        Ok(_) => Kind::Conflict,
        Err(_) if run.cancelled() => Kind::Cancelled,
        Err(_) if !wanted() => Kind::InsufficientTime,
        Err(error) => left_alone(&error),
    })
}

/// The program that saves.
const SAVE_EDIT: &str = include_str!("save_edit.py");

/// What [`SAVE_EDIT`] reports, by its codes. One it does not know, or `None`, is no report.
fn reported(code: i32) -> Option<RunEnd> {
    Some(match code {
        10 => RunEnd::Unchanged(Kind::Conflict),
        11 => RunEnd::Unchanged(Kind::HardLinked),
        12 => RunEnd::Unchanged(Kind::Attributes),
        13 => RunEnd::Unchanged(Kind::NotSaved),
        14 => RunEnd::Unchanged(Kind::AccessNotKept),
        15 => RunEnd::Unchanged(Kind::FileSystem),
        20 => RunEnd::Unknown(Doubt::NoReport),
        21 => RunEnd::Unknown(Doubt::Conflicting),
        22 => RunEnd::Unknown(Doubt::AccessDiffers),
        _ => return None,
    })
}

/// What the program reads: the file, the version it must be, its new content, and whether the card
/// said that it runs as root. It saves nothing as somebody else.
fn request(change: &Change, root: Option<bool>, seconds: u64) -> String {
    use base64::Engine as _;
    let base = change.base();
    json!({
        "path": change.path(),
        "base": {
            "hash": hex(&base.hash), "size": base.size, "modified": base.modified,
            "mode": base.mode, "uid": base.uid, "gid": base.gid,
        },
        "hash": hex(&Sha256::digest(change.bytes())),
        "data": base64::engine::general_purpose::STANDARD.encode(change.bytes()),
        "root": root,
        "seconds": seconds,
    })
    .to_string()
}

fn replace(session: &RemoteSession, run: &Run<'_>, path: &str, base: &Version) -> RunEnd {
    let approved = std::cell::RefCell::new(None);
    let ended = super::server_runs::save(session, run, SAVE_EDIT, &|submission| {
        let change = submission.into_change()?;
        let same = change.path() == path && change.base() == base;
        let line = same.then(|| request(&change, run.root(), run.timeout().as_secs()));
        *approved.borrow_mut() = Some(change);
        line
    });
    let RunEnd::Finished(finish) = ended else {
        return ended;
    };
    if finish.exit_code != 0 {
        return reported(finish.exit_code).unwrap_or(RunEnd::Unknown(Doubt::NoReport));
    }
    // The program read the file back. That it is the file this side knows by its path, and not one
    // of another view of the server, only this side can tell. A look that fails denies nothing.
    let now = session.read_versioned_file(path, LIMIT, &|| true);
    if let (Ok((content, now)), Some(change)) = (now, approved.into_inner()) {
        if content != change.bytes() {
            return RunEnd::Unknown(Doubt::Conflicting);
        }
        if !now.same_access(base) {
            return RunEnd::Unknown(Doubt::AccessDiffers);
        }
    }
    RunEnd::Applied {
        duration: Duration::from_millis(finish.duration_ms.max(1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The codes are the program's own.
    #[test]
    fn every_code_of_the_program_is_known() {
        let mut known = 0;
        for line in SAVE_EDIT.lines() {
            let Some((name, code)) = line.split_once(" = ") else {
                continue;
            };
            let upper = name.chars().all(|c| c.is_ascii_uppercase() || c == '_');
            let Some(code) = code.parse::<i32>().ok().filter(|_| upper) else {
                continue;
            };
            let end = reported(code);
            let expected = match name {
                "SAVED" => {
                    assert_eq!((code, &end), (0, &None));
                    continue;
                }
                "CONFLICT" => RunEnd::Unchanged(Kind::Conflict),
                "HARD_LINKED" => RunEnd::Unchanged(Kind::HardLinked),
                "ATTRIBUTES" => RunEnd::Unchanged(Kind::Attributes),
                "NOT_SAVED" => RunEnd::Unchanged(Kind::NotSaved),
                "ACCESS_NOT_KEPT" => RunEnd::Unchanged(Kind::AccessNotKept),
                "FILE_SYSTEM" => RunEnd::Unchanged(Kind::FileSystem),
                "UNKNOWN" => RunEnd::Unknown(Doubt::NoReport),
                "DIFFERS" => RunEnd::Unknown(Doubt::Conflicting),
                "ACCESS_DIFFERS" => RunEnd::Unknown(Doubt::AccessDiffers),
                _ => panic!("{name}"),
            };
            assert_eq!(end, Some(expected), "{name}");
            known += 1;
        }
        assert_eq!(known, 9);
        // How it ends without a report, and how a shell says that a program was not run.
        for code in [1, 97, 125, 126, 127, 137] {
            assert_eq!(reported(code), None, "{code}");
        }
    }
}
