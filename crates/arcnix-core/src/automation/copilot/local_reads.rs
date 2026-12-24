//! The copilot's reads of a local place (Octos M3b), through the same [`Connect`] seam and
//! [`super::server_reads::ServerReads`] host as a server's: bound to one identity and one opening
//! of its workspace, and answered by nothing once that ended.
//!
//! An opener is made by the desktop when the workspace opens. It holds no secret: Arcnix signs in
//! to nothing here. It runs no command and saves no edit, whatever is asked of it: those keep the
//! refusals [`Connect`] gives by default.
use anyhow::Result;
use serde_json::Value;

use super::executor::{Fetch, Identity};
use super::locals::Local;
use super::server_reads::{Connect, Interrupt};

/// The copilot's way to one local place, for one opening of its workspace.
pub struct LocalOpener {
    target: String,
    local: Local,
    generation: u64,
}

impl LocalOpener {
    /// For the workspace of `target`, which found `local` when it opened at `generation`.
    pub fn new(target: &str, local: Local, generation: u64) -> Self {
        Self {
            target: target.to_owned(),
            local,
            generation,
        }
    }
}

impl Connect for LocalOpener {
    type Session = ();

    fn identity(&self) -> Identity {
        Identity {
            server: self.target.clone(),
            account: self.local.account.clone(),
            ssh_generation: Some(self.generation),
            authenticated: Some(self.local.identity(&self.target)),
        }
    }

    fn open(&self) -> Result<((), Interrupt)> {
        Ok(((), Box::new(|| {})))
    }

    fn read(&self, (): &mut (), _: &Fetch<'_>) -> Result<Value, String> {
        Err("This tool does not read a local place.".into())
    }

    fn secrets(&self) -> Vec<String> {
        Vec::new()
    }

    fn alive(&self, (): &mut ()) -> bool {
        true
    }
}
