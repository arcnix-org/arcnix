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
use std::time::{Duration, Instant};

use anyhow::ensure;
use serde_json::{Value, json};

use super::edits::Change;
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
