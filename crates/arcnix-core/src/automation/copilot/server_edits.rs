//! Saving an approved file edit (design: File edits, Execution; M2c).
//!
//! The file must still be the version the change was made for, by the path that was approved:
//! checked before the approval is used up, again before anything is uploaded and again right before
//! the new file takes the old one's place ([`RemoteSession::replace_versioned_file`]). The new
//! content is written beside the file and put in its place in one step, so a save that stops
//! anywhere leaves the old file whole. Its mode, owner and group are compared before that step and
//! after it: a server that does not keep them either changes nothing, or the save is not told as
//! one. Nothing locks the file: a change made between the last check
//! and that step is not seen.
//!
//! **As root** ([`as_root`]), whether through sudo or because the account is root, the file is
//! saved by a program on the server (`save_as_root.py`), signed in like an administrator's command
//! and given the change only once it is ready. Root can replace any file, so more is asked of these
//! saves: the program sees what SFTP does not (hard links, access control lists, extended
//! attributes, inode flags), carries over what it can, and refuses the rest. Nothing here turns to
//! root by itself: the card said so, and a save that failed as the account stays failed.
use std::time::{Duration, Instant};

use anyhow::ensure;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::edits::{Change, hex};
use super::executor::{Doubt, Fetch, Kind, Output, Run, RunEnd};
use super::server_tools::{self, NOT_EDITABLE};
use crate::connection::file_capabilities::FileErrorKind;
use crate::connection::remote::{AccessNotKept, ChangedWhileRead, RemoteSession, Replaced};
use crate::files::text_files::{LIMIT, Version};

/// The whole file an edit names, with its version, and the effective user id of the account that
/// would save it. Only Arcnix sees it: the card is made from it, and nothing of it is sent.
pub(super) fn content(
    session: &RemoteSession,
    path: &str,
    read: &Fetch<'_>,
) -> Result<Value, String> {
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
    // An account that runs no commands may still save files: its privilege is then not known.
    let account = match session.command_shell() {
        Ok(true) => super::server_runs::account(session, read).unwrap_or_default(),
        _ => Value::Null,
    };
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
    if error.is::<AccessNotKept>() {
        return Kind::AccessNotKept;
    }
    match FileErrorKind::classify(error) {
        FileErrorKind::Conflict | FileErrorKind::NotFound => Kind::Conflict,
        FileErrorKind::Disconnected => Kind::NotConnected,
        FileErrorKind::PermissionDenied | FileErrorKind::Unknown => Kind::NotSaved,
    }
}

/// Saves the change `run` was approved for, which starts from `base` of `path`.
pub(super) fn save(
    session: &RemoteSession,
    run: &Run<'_>,
    path: &str,
    base: &Version,
) -> (RunEnd, Output) {
    let ended = |end| (end, Output::default());
    let refused = |kind| ended(RunEnd::Refused(kind));
    // Most conflicts show here, while the approval is still unused.
    if server_tools::plain_path(session, path).is_err() {
        return refused(Kind::Conflict);
    }
    let wanted = || !run.cancelled() && Instant::now() < run.ready_by();
    match session.read_versioned_file(path, LIMIT, &wanted) {
        Ok((_, version)) if version == *base => {}
        Ok(_) => return refused(Kind::Conflict),
        Err(_) if run.cancelled() => return refused(Kind::Cancelled),
        Err(_) if !wanted() => return refused(Kind::InsufficientTime),
        Err(error) => return refused(left_alone(&error)),
    }
    if run.as_root() {
        return ended(as_root(session, run, path, base));
    }
    let change = match run.submit() {
        Ok(submission) => submission.into_change(),
        Err(kind) => return refused(kind),
    };
    let Some(change) = change.filter(|change| change.path() == path && change.base() == base)
    else {
        return refused(Kind::NotSaved);
    };
    let started = Instant::now();
    let late = || started.elapsed() >= run.timeout();
    let check = || {
        ensure!(!run.cancelled(), "The save was stopped.");
        ensure!(!late(), "The save took too long.");
        Ok(())
    };
    match session.replace_versioned_file(path, change.bytes(), base, LIMIT, check) {
        Replaced::Done => ended(RunEnd::Applied {
            duration: started.elapsed().max(Duration::from_millis(1)),
        }),
        Replaced::Unchanged(error) => ended(RunEnd::Unchanged(if run.cancelled() {
            Kind::Cancelled
        } else {
            left_alone(&error)
        })),
        Replaced::Unknown => ended(RunEnd::Unknown(if run.cancelled() {
            Doubt::Stopped
        } else if late() {
            Doubt::TimedOut
        } else {
            Doubt::NoReport
        })),
        Replaced::Differs => ended(RunEnd::Unknown(Doubt::Conflicting)),
        Replaced::AccessDiffers => ended(RunEnd::Unknown(Doubt::AccessDiffers)),
    }
}

/// The program that saves as root.
const SAVE_AS_ROOT: &str = include_str!("save_as_root.py");

/// What [`SAVE_AS_ROOT`] reports, by its codes. One it does not know, or `None`, is no report.
fn reported(code: i32) -> Option<RunEnd> {
    Some(match code {
        10 => RunEnd::Unchanged(Kind::Conflict),
        11 => RunEnd::Unchanged(Kind::HardLinked),
        12 => RunEnd::Unchanged(Kind::Attributes),
        13 => RunEnd::Unchanged(Kind::NotSaved),
        14 => RunEnd::Unchanged(Kind::AccessNotKept),
        20 => RunEnd::Unknown(Doubt::NoReport),
        21 => RunEnd::Unknown(Doubt::Conflicting),
        22 => RunEnd::Unknown(Doubt::AccessDiffers),
        _ => return None,
    })
}

/// What the program reads: the file, the version it must be, and its new content.
fn request(change: &Change, seconds: u64) -> String {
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
        "seconds": seconds,
    })
    .to_string()
}

fn as_root(session: &RemoteSession, run: &Run<'_>, path: &str, base: &Version) -> RunEnd {
    match session.command_shell() {
        Ok(true) => {}
        Ok(false) => return RunEnd::Refused(Kind::SudoUnavailable),
        Err(_) => return RunEnd::Refused(Kind::NotConnected),
    }
    let approved = std::cell::RefCell::new(None);
    let ended = super::server_runs::save(session, run, SAVE_AS_ROOT, &|submission| {
        let change = submission.into_change()?;
        let same = change.path() == path && change.base() == base;
        let line = same.then(|| request(&change, run.timeout().as_secs()));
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
        for line in SAVE_AS_ROOT.lines() {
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
                "UNKNOWN" => RunEnd::Unknown(Doubt::NoReport),
                "DIFFERS" => RunEnd::Unknown(Doubt::Conflicting),
                "ACCESS_DIFFERS" => RunEnd::Unknown(Doubt::AccessDiffers),
                _ => panic!("{name}"),
            };
            assert_eq!(end, Some(expected), "{name}");
            known += 1;
        }
        assert_eq!(known, 8);
        // How it ends without a report, and how a shell says that a program was not run.
        for code in [1, 97, 125, 126, 127, 137] {
            assert_eq!(reported(code), None, "{code}");
        }
    }
}
