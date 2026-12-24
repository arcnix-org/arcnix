//! The copilot's client side of the Octos UI Protocol (OUP).
//!
//! Arcnix runs the Octos runtime as a child process and speaks OUP to it over stdio. This module
//! holds the parts that do not depend on the UI:
//!
//! - [`protocol`]: frames and the few typed messages Arcnix reads;
//! - [`connection`]: one connection to the runtime, with line framing, request ids and routing;
//! - [`tool_list`]: the checks on a session's tool list before any turn;
//! - [`text_policy`]: what happens to text that the runtime would run as a command;
//! - [`drafts`]: steers and drafts, so text the runtime did not keep is offered back exactly once
//!   and never sent twice;
//! - [`args`]: the tools' typed arguments, and the limits each result is held to.
//! - [`executor`]: the answers to the runtime's tool calls, with consent on a frozen, redacted
//!   snapshot and revalidation in the step that sends;
//! - [`reader`]: the server reads, on threads of their own, by lane, with deadlines and bounds;
//! - [`server_reads`]: the reader's SSH sessions, one per link, opened through an opener bound to
//!   one authenticated server connection (not yet used: real reads stay off);
//! - [`server_tools`]: what each server tool reads through such a session, as structured JSON;
//! - `server_runs`: one approved command on such a session, and [`journal`]: what became of each
//!   (M2b);
//! - [`redaction`] and [`canonical`]: what every result passes through before it is sent, and the
//!   encodings its digests use;
//! - [`runtime`]: the runtime's private folders, the `_main` profile, the cleared environment, the
//!   lifecycle lock and the run command;
//! - [`handshake`]: `client_hello` and the checks before any session.
//! - [`settings`]: the provider route, the recipient, and the counters that keep the runtime
//!   current, with one writer for keys.
//! - [`servers`]: the server identity digest and the tools every session registers.
//! - [`locals`]: the same for this computer and WSL distributions opened without SSH (M3b).
//! - [`local_reads`]: the reads of those, bound to one opening of their workspace.
//! - [`conversations`]: the conversation index, with each conversation's identity and recipient.
//! - [`session`]: opening a conversation's session with its tools, and the checkpoint before every
//!   send.
//! - [`worker`]: one runtime connection's registrations, turns, steers, cards and transcripts.
//! - [`host`]: the panel's commands, checked against the saved configuration when handled.
//! - [`supervisor`]: the runtime across settings changes: the check, termination and restart.
//!
//! The rules come from the Octos integration design (Revision 4.6). Each module's tests port the M0
//! safety schedules that cover it.
/// Whether this build has the test doubles, which can send what goes to a provider elsewhere. No
/// release may.
pub const TEST_SUPPORT: bool = cfg!(feature = "test-support");

pub mod args;
pub mod attachments;
pub mod canonical;
pub mod connection;
pub mod context_block;
pub mod conversations;
#[cfg(any(windows, test))]
mod distribution;
pub mod drafts;
pub mod edits;
pub mod executor;
pub mod handshake;
pub mod host;
pub mod journal;
pub mod local_files;
pub mod local_reads;
pub mod local_runs;
pub mod locals;
pub mod names;
pub mod protected;
pub mod protocol;
pub mod reader;
pub mod redaction;
pub mod relay;
pub mod runtime;
mod server_edits;
pub mod server_reads;
mod server_runs;
pub mod server_tools;
pub mod servers;
pub mod session;
pub mod settings;
pub mod supervisor;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;
pub mod text_policy;
pub mod tool_list;
pub mod worker;
#[cfg(any(test, feature = "test-support"))]
pub mod wsl_phases;
#[cfg(all(windows, any(test, feature = "test-support")))]
pub mod wsl_testing;
