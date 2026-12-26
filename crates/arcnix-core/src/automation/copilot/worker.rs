//! The worker: one runtime connection's conversations, turns and cards (design: Panel, Turns,
//! Notifications and what the panel does, Host tools).
//!
//! The worker owns everything that must agree with the connection:
//!
//! - each session's registration ([`Registrations`]), the only one the send path accepts;
//! - the executor that answers `peer/tool/call` and holds the consent cards;
//! - the steers and drafts ledger;
//! - the running turn of each session, and each session's transcript as the panel shows it.
//!
//! Every write that reaches the model goes through [`session::start_turn`] or the same checkpoint:
//! sends, steers and question answers. A message from another connection is ignored. When the
//! connection ends, every registration, card and question goes with it.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::canonical::args_digest;
use super::connection::{CallError, CloseReason, Connection, Event, Inbound};
use super::conversations::{Cursor, Index, OpenRefused};
use super::drafts::{ConnectionView, Destination, Draft, Ledger, SteerAnswer};
use super::edits::Found;
use super::executor::{
    self, Admitted, Approval, Approved, Card, Commands, Confirmation, Context, Decision, Doubt,
    Executor, Handled, Kind, Output, ResultSink, RunCard, RunEnd, SessionState, ToolClass,
    ToolHost,
};
use super::locals::Place;
use super::protocol::{SteerDropped, TurnTerminal, user_rows};
use super::reader::{Pool, ReadDone, RunDone, RunNews};
use super::runtime::{Layout, Snapshot};
use super::servers::Identity;
use super::session::{
    self, Blocked, Gate, OpenError, Registrations, SendError, Ticket, checkpoint,
};
use super::text_policy::{SlashPolicy, guard_text};

/// Only replay positions of streaming text may wait for another frame.
const CURSOR_INTERVAL: Duration = Duration::from_millis(250);

/// How long the worker waits for an answer to a request it makes during a turn.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a turn may run, waiting for the person included (design: Limits enforced by Arcnix).
/// At the limit Arcnix interrupts it.
pub const TURN_MAX_DURATION: Duration = Duration::from_secs(20 * 60);
/// Shown when a read found the server's SSH connection runs no commands.
pub const NO_SHELL_NOTICE: &str = "This server's SSH connection runs no commands, as on a Git-only host such as GitHub. The copilot cannot read its processes, services, disks or logs.";
/// Shown when a read found the server's SSH connection offers no file access.
pub const NO_FILES_NOTICE: &str = "This server's SSH connection offers no file access (SFTP), so the copilot cannot list or read its files.";
/// The notices of what a server's connection does not offer: at most one of them a turn.
const CAPABILITY_NOTICES: [&str; 2] = [NO_SHELL_NOTICE, NO_FILES_NOTICE];

/// The notice a refused call's kind leaves in its turn, once.
fn turn_notice(kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::LimitReached => Some(CALL_LIMIT_NOTICE),
        Kind::NoShell => Some(NO_SHELL_NOTICE),
        Kind::NoFiles => Some(NO_FILES_NOTICE),
        _ => None,
    }
}

/// The notices of a reached limit.
pub const CALL_LIMIT_NOTICE: &str = "This turn reached the limit of 24 tool calls or 512 KiB of results, so Arcnix refused later calls.";
pub const TIME_LIMIT_NOTICE: &str = "This turn reached the 20-minute limit, so Arcnix stopped it.";
/// How long a re-run card waits for the person: the runtime's own approval time.
pub const RERUN_TTL: Duration = Duration::from_secs(session::APPROVAL_TTL_SECS);
/// How long an allowed repeat waits for its call.
pub const RERUN_DISPATCH: Duration = executor::DEFAULT_CALL_TIMEOUT;
const UNMATCHED_RERUN: &str = "The copilot asked to repeat a server read that Arcnix could not match to this conversation. It was declined.";
const OTHER_APPROVAL: &str =
    "The copilot asked for an approval Arcnix does not use. It was declined.";
const EXPIRED_RERUN: &str = "The request to repeat a server read expired.";

/// One entry of a conversation as the panel shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// What the person sent. `confirmed` once the runtime's `user_message` for its turn arrived.
    User {
        turn_id: String,
        text: String,
        confirmed: bool,
    },
    /// The attachments the person added to the message of `turn_id`, as they were sent.
    Attached {
        turn_id: String,
        attachments: Vec<super::attachments::Sent>,
    },
    /// The reply: streamed into its segment, then replaced by the persisted text.
    Reply {
        segment: String,
        text: String,
        done: bool,
    },
    /// The model's reasoning, shown collapsed.
    Thinking { turn_id: String, text: String },
    Tool {
        tool_call_id: String,
        name: String,
        /// `None` while it runs; then `complete`, `error`, `skipped` or `aborted`.
        ended: Option<String>,
        duration_ms: Option<u64>,
    },
    /// The end of a turn: `completed`, `errored`, `interrupted` or `rate_limited`.
    Ended {
        turn_id: String,
        outcome: String,
        error: Option<String>,
        tokens: Option<(u64, u64)>,
    },
    /// The context block sent with the person's message of `turn_id` (F1), as sent: the panel
    /// shows its fields as chips under the message.
    Context {
        turn_id: String,
        context: super::context_block::Context,
    },
    /// A command the model suggested; nothing ran.
    Command { command: String, reason: String },
    /// A task the model proposed for review (M2a); nothing ran. Kept only in the live
    /// transcript: a conversation restored from history never offers it again. Once `withdrawn`
    /// (a restart, a revoked session, or its server no longer allowing proposals), it stays so:
    /// the desktop shows what became of it, and never offers it for review again.
    Task {
        proposal: Box<super::executor::TaskProposal>,
        withdrawn: bool,
    },
    /// A command the copilot asked to run (M2b), or a file edit it asked to save (M2c), and what
    /// became of it. Kept only in the live
    /// transcript: a conversation restored from history never offers it. It approves nothing by
    /// itself: only a card among [`Worker::runs`] can be approved.
    Run { card: Box<RunCard>, shown: RunShown },
    /// Something the worker tells the person.
    Notice(String),
}

/// What the panel shows of a command. The output stays in Arcnix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunShown {
    /// Its card waits for the person.
    Asking,
    /// Approved: Arcnix connects and signs in. Nothing was sent yet.
    Preparing,
    /// It was sent.
    Running,
    /// It was never sent, for this reason.
    NotRun(Kind),
    Finished {
        finish: super::journal::Finish,
        output: Output,
    },
    /// The file has the approved change (M2c).
    Saved,
    /// It was sent, and its result is not known. The output is what arrived.
    Unknown {
        why: Doubt,
        output: Output,
        /// For an edit, what the person saw when they looked at the file again.
        look: Look,
        /// The person checked what became of it.
        checked: bool,
    },
}

/// What is known of a file beside an edit whose outcome is unknown. It never settles the outcome:
/// someone else may have written the file since, and a late save may still land.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Look {
    #[default]
    NotYet,
    Looking,
    Found(Found),
}

/// The row `session/hydrate` puts in place of the rows it left out of a long transcript.
const OMITTED: &str = "__octos_preview_omitted__";
/// Said where a restored transcript lacks rows.
pub const HYDRATE_OMITTED: &str =
    "Some earlier messages of this conversation are too long to show again.";
/// Said when a saved conversation's transcript could not be read.
pub const HYDRATE_FAILED: &str = "The earlier messages of this conversation could not be loaded. Reopen the conversation to try again.";
/// A restored tool call whose outcome the runtime did not keep.
pub const RESTORED: &str = "restored";

/// What applying an envelope did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Applied {
    /// Applied; the cursor to remember when the envelope carried one.
    Applied(Option<Cursor>),
    /// At or below the highest `seq` already applied on its thread.
    Duplicate,
    /// A payload the panel does not show, or one it cannot read.
    Ignored,
}

/// A conversation's entries, deduplicated by thread and sequence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Transcript {
    items: Vec<Item>,
    // Reply segments and tool call ids are only unique within their turn.
    owners: HashMap<usize, String>,
    applied: HashMap<String, u64>,
    hydration: Hydration,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Hydration {
    #[default]
    Unrequested,
    Failed(Box<Recovery>),
    Loaded,
}

/// A cursor can resume in the middle of a tool call. Keep its outcome
/// during a failed read without retaining the raw RPC or tool result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Recovery {
    threads: HashMap<String, String>,
    // An assistant segment names the stream. Only meta.message_id names its saved row.
    messages: HashMap<usize, String>,
    tool_ends: HashMap<(String, String), ReplayedEnd>,
    // A tool end without a visible start still separates reasoning blocks.
    last_boundary: HashMap<String, usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReplayedEnd {
    status: String,
    duration: Option<u64>,
    // The end itself adds no row. This is the first possible row after it.
    next: usize,
}

/// An exact identity can be replayed out of display order. Such a row
/// still settles the saved item, but must not move neighboring entries.
struct ReplayLinks {
    anchors: Vec<Option<usize>>,
    durable: HashMap<usize, usize>,
    earliest: Vec<usize>,
    // Position of a missing call even if replay stops before a tail match.
    insert_at: HashMap<usize, usize>,
}

/// The first pass compares whole exact subsequences to choose tool
/// anchors. The second retains those anchors and maximizes coverage.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Alignment {
    // Derived ordering follows declaration order.
    exact_sequence: usize,
    tool_anchors: usize,
    count: usize,
    exact: usize,
    position: std::cmp::Reverse<u128>,
    edges: usize,
    after_tool: u128,
}

impl Alignment {
    fn plus(self, other: Self) -> Self {
        Self {
            exact_sequence: self.exact_sequence + other.exact_sequence,
            tool_anchors: self.tool_anchors + other.tool_anchors,
            after_tool: self.after_tool + other.after_tool,
            count: self.count + other.count,
            exact: self.exact + other.exact,
            position: std::cmp::Reverse(self.position.0 + other.position.0),
            edges: self.edges + other.edges,
        }
    }

    /// Best ordered alignment for every prefix of the live rows.
    fn scores(
        live: impl Iterator<Item = usize> + ExactSizeIterator + Clone,
        saved: impl Iterator<Item = usize>,
        score: &impl Fn(usize, usize) -> Option<Self>,
    ) -> Vec<Self> {
        let mut row = vec![Self::default(); live.len() + 1];
        for j in saved {
            let mut diagonal = row[0];
            for (k, i) in live.clone().enumerate() {
                let above = row[k + 1];
                let mut best = above.max(row[k]);
                if let Some(pair) = score(i, j) {
                    best = best.max(diagonal.plus(pair));
                }
                row[k + 1] = best;
                diagonal = above;
            }
        }
        row
    }

    /// Hirschberg's split keeps scratch space linear in the replay length
    /// even if a large history has no usable message ids.
    fn link(
        live: &[usize],
        saved: &[usize],
        score: &impl Fn(usize, usize) -> Option<Self>,
        links: &mut [Option<usize>],
    ) {
        if live.is_empty() || saved.is_empty() {
            return;
        }
        if let [j] = saved {
            if let Some((_, i)) = live
                .iter()
                .rev()
                .filter_map(|&i| score(i, *j).map(|quality| (quality, i)))
                .max_by_key(|&(quality, _)| quality)
            {
                links[i] = Some(*j);
            }
            return;
        }
        let (left, right) = saved.split_at(saved.len() / 2);
        let split = {
            let forward = Self::scores(live.iter().copied(), left.iter().copied(), score);
            let backward = Self::scores(
                live.iter().rev().copied(),
                right.iter().rev().copied(),
                score,
            );
            (0..=live.len())
                .rev()
                .max_by_key(|&k| forward[k].plus(backward[live.len() - k]))
                .unwrap()
        };
        Self::link(&live[..split], left, score, links);
        Self::link(&live[split..], right, score, links);
    }
}

/// Why a task proposal can no longer be reviewed.
pub const PROPOSAL_WITHDRAWN: &str =
    "This proposal is no longer valid here. Ask the copilot again to propose it.";

impl Transcript {
    /// The runtime these commands were asked on is going: the cards still waiting are closed.
    fn close_runs(&mut self) {
        for item in &mut self.items {
            if let Item::Run { shown, .. } = item
                && *shown == RunShown::Asking
            {
                *shown = RunShown::NotRun(Kind::StaleRegistration);
            }
        }
    }

    /// Withdraws each task proposal for good: after a restart, once its session may not continue,
    /// or once its server no longer allows task proposals. Nothing can open it again, even if
    /// what withdrew it is undone.
    pub fn withdraw_proposals(&mut self) {
        for item in &mut self.items {
            if let Item::Task { withdrawn, .. } = item {
                *withdrawn = true;
            }
        }
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    /// The entry of the command `call_id` asked for.
    fn run_mut(&mut self, call_id: &str) -> Option<(&mut Box<RunCard>, &mut RunShown)> {
        self.items.iter_mut().rev().find_map(|item| match item {
            Item::Run { card, shown } if card.call_id == call_id => Some((card, shown)),
            _ => None,
        })
    }

    /// Shows news of an approved command. `asks` is whether its card may still be approved: sudo
    /// wants a password then, nothing was sent, and the card returned asks again.
    pub fn on_run(&mut self, news: RunNews, asks: bool) -> Option<RunCard> {
        let (_, call_id) = news.of();
        let (card, shown) = self.run_mut(&call_id)?;
        if let RunNews::Found { found, .. } = news {
            if let RunShown::Unknown { look, .. } = shown {
                *look = Look::Found(found);
            }
            return None;
        }
        let RunNews::Ended(RunDone {
            handled,
            end,
            output,
            ..
        }) = news
        else {
            if *shown == RunShown::Preparing {
                *shown = RunShown::Running;
            }
            return None;
        };
        if let Handled::AskingRun(again) = handled
            && asks
        {
            *shown = RunShown::Asking;
            card.clone_from(&again);
            return Some(*again);
        }
        *shown = match end {
            RunEnd::Finished(finish) => RunShown::Finished { finish, output },
            RunEnd::Applied { .. } => RunShown::Saved,
            RunEnd::Unchanged(kind) => RunShown::NotRun(kind),
            RunEnd::Unknown(why) => RunShown::Unknown {
                why,
                output,
                look: Look::NotYet,
                checked: false,
            },
            RunEnd::Refused(kind) => RunShown::NotRun(kind),
            RunEnd::Password { .. } => RunShown::NotRun(Kind::SudoUnavailable),
        };
        None
    }

    fn sent(
        &mut self,
        turn_id: &str,
        text: &str,
        attachments: &[super::attachments::Attachment],
        context: Option<&super::context_block::Context>,
    ) {
        let start = self.items.len();
        self.items.push(Item::User {
            turn_id: turn_id.to_owned(),
            text: text.to_owned(),
            confirmed: false,
        });
        if !attachments.is_empty() {
            self.items.push(Item::Attached {
                turn_id: turn_id.to_owned(),
                attachments: attachments.iter().map(|a| a.sent()).collect(),
            });
        }
        if let Some(context) = context {
            self.items.push(Item::Context {
                turn_id: turn_id.to_owned(),
                context: context.clone(),
            });
        }
        self.record_turn(start, turn_id);
    }

    fn record_turn(&mut self, start: usize, turn: &str) {
        for i in start..self.items.len() {
            self.owners.insert(i, turn.to_owned());
        }
    }

    /// A message read back from the runtime: the person's text, the attachments they added and
    /// Arcnix's context block, which the runtime joined into one text.
    fn read_back(&mut self, turn_id: &str, message: &str) {
        let (rest, context) = super::context_block::split(message);
        let (text, attachments) = super::attachments::split(rest);
        self.items.push(Item::User {
            turn_id: turn_id.to_owned(),
            text: super::text_policy::unescape(text).to_owned(),
            confirmed: true,
        });
        if !attachments.is_empty() {
            self.items.push(Item::Attached {
                turn_id: turn_id.to_owned(),
                attachments,
            });
        }
        if let Some(context) = context {
            self.items.push(Item::Context {
                turn_id: turn_id.to_owned(),
                context,
            });
        }
    }

    fn notice(&mut self, text: &str) {
        self.items.push(Item::Notice(text.to_owned()));
    }

    /// Rebuilds a saved conversation from a `session/hydrate` answer (design: Restarts and
    /// errors), for a conversation this process has not shown yet: what the person sent, with the
    /// context block it carried, the model's reasoning and replies, and the tools each reply
    /// called, with their outcome where the runtime kept it. Tool results are not shown, as they
    /// are not while a turn runs. Rows the runtime left out of a long transcript are said, not
    /// shown. The threads' sequences in the answer count as applied, so the same events replayed
    /// live are not shown twice.
    pub fn hydrated(answer: &Value) -> Result<Self, String> {
        Self::default().recover(answer, None)
    }

    fn recover(&mut self, answer: &Value, active: Option<&str>) -> Result<Self, String> {
        let messages = match answer.get("messages") {
            Some(Value::Array(messages)) => messages,
            Some(_) => return Err("its messages are not a list".into()),
            None => return Err("it has no messages".into()),
        };
        let mut transcript = Self::default();
        let field =
            |row: &Value, key: &str| row.get(key).and_then(Value::as_str).map(str::to_owned);
        let recovery = match &self.hydration {
            Hydration::Failed(recovery) => Some(recovery),
            _ => None,
        };
        let mut turns = HashMap::<String, Vec<usize>>::new();
        let mut call_replies = HashMap::new();
        // A row can identify its turn by thread alone. The mapping may be in
        // another row or an envelope already received since the failed read.
        let mut threads = recovery.map(|r| r.threads.clone()).unwrap_or_default();
        for row in messages {
            if let (Some(thread), Some(turn)) = (field(row, "thread_id"), field(row, "turn_id")) {
                threads.insert(thread, turn);
            }
        }
        for row in messages {
            if row.get(OMITTED).is_some() {
                transcript.notice(HYDRATE_OMITTED);
                continue;
            }
            let role = row
                .get("role")
                .and_then(Value::as_str)
                .ok_or("a message has no role")?;
            let turn_id = field(row, "turn_id")
                .or_else(|| {
                    field(row, "thread_id").map(|id| threads.get(&id).cloned().unwrap_or(id))
                })
                .unwrap_or_default();
            // Only the worker's currently running turn still expects the full
            // projection stream. An interrupted send can have a saved final reply.
            if active == Some(turn_id.as_str()) {
                continue;
            }
            let start = transcript.items.len();
            let content = field(row, "content").unwrap_or_default();
            match role {
                "user" => transcript.read_back(&turn_id, &content),
                "assistant" => {
                    if let Some(reasoning) = field(row, "reasoning_content")
                        .filter(|reasoning| !reasoning.trim().is_empty())
                    {
                        transcript.items.push(Item::Thinking {
                            turn_id: turn_id.clone(),
                            text: reasoning,
                        });
                    }
                    let reply = (!content.trim().is_empty()).then_some(transcript.items.len());
                    if reply.is_some() {
                        let segment = field(row, "message_id").unwrap_or_else(|| {
                            format!("hydrated-{}", row.get("seq").unwrap_or(&Value::Null))
                        });
                        transcript.items.push(Item::Reply {
                            segment,
                            text: content,
                            done: true,
                        });
                    }
                    for call in row
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        if let (Some(tool_call_id), Some(name)) =
                            (field(call, "tool_call_id"), field(call, "tool_name"))
                        {
                            if let Some(index) = reply {
                                call_replies.insert(transcript.items.len(), index);
                            }
                            transcript.items.push(Item::Tool {
                                tool_call_id,
                                name,
                                ended: Some(RESTORED.into()),
                                duration_ms: None,
                            });
                        }
                    }
                }
                "tool" => {
                    let id = field(row, "tool_call_id");
                    let outcome = match row.get("is_error").and_then(Value::as_bool) {
                        Some(true) => "error",
                        Some(false) => "complete",
                        None => RESTORED,
                    };
                    if let Some(Item::Tool { ended, .. }) =
                        transcript.items.iter_mut().enumerate().rev().find_map(|(i,item)| {
                            ((turn_id.is_empty() || transcript.owners.get(&i) == Some(&turn_id)) &&
                            matches!(item, Item::Tool { tool_call_id, .. } if Some(&*tool_call_id) == id.as_ref())).then_some(item)
                        })
                    {
                        *ended = Some(outcome.into());
                    }
                }
                _ => {}
            }
            transcript.record_turn(start, &turn_id);
            if recovery.is_some() && transcript.items.len() > start {
                turns
                    .entry(turn_id)
                    .or_default()
                    .extend(start..transcript.items.len());
            }
        }
        if let Some(Value::Object(sequences)) = answer.get("projection_thread_sequences") {
            for (thread, seq) in sequences {
                if active != Some(threads.get(thread).unwrap_or(thread).as_str())
                    && let Some(seq) = seq.as_u64()
                {
                    transcript.applied.insert(thread.clone(), seq);
                }
            }
        }
        // No mutation before validation succeeds: a malformed retry leaves
        // every live item and its origin available for another attempt.
        if let Some(recovery) = recovery {
            for (i, item) in transcript.items.iter_mut().enumerate() {
                if let Item::Tool {
                    tool_call_id,
                    ended,
                    duration_ms,
                    ..
                } = item
                    && let Some(turn) = transcript.owners.get(&i)
                    && let Some(end) = recovery
                        .tool_ends
                        .get(&(turn.clone(), tool_call_id.clone()))
                {
                    *ended = Some(end.status.clone());
                    *duration_ms = end.duration;
                }
            }
            transcript.merge_replay(self, &turns, &call_replies, active);
            for (thread, seq) in self.applied.drain() {
                let last = transcript.applied.entry(thread).or_default();
                *last = (*last).max(seq);
            }
        }
        Ok(transcript)
    }

    /// A prompt and its chips form a single user message. The same turn can
    /// also hold steers, including several with identical text.
    fn chips(&self, user: usize) -> &[Item] {
        let after = &self.items[user + 1..];
        let n = after
            .iter()
            .take_while(|item| matches!(item, Item::Attached { .. } | Item::Context { .. }))
            .count();
        &after[..n]
    }

    /// Match only between existing anchors, consuming each saved row at
    /// most once. Earlier passes establish the boundaries for later ones.
    fn align(
        live: &[usize],
        saved: &[usize],
        links: &mut [Option<usize>],
        same: impl Fn(usize, usize) -> bool,
    ) {
        let mut start = 0;
        let mut cursor = 0;
        for boundary in 0..=live.len() {
            let end = match live.get(boundary) {
                Some(&i) => {
                    let Some(j) = links[i] else { continue };
                    saved.partition_point(|&index| index < j)
                }
                None => saved.len(),
            };
            for &i in &live[start..boundary] {
                if let Some(hit) = (cursor..end).find(|&j| same(i, saved[j])) {
                    links[i] = Some(saved[hit]);
                    cursor = hit + 1;
                }
            }
            start = boundary + 1;
            cursor = end + 1;
        }
    }

    /// Identify saved rows independently of display order. In particular a
    /// tool start can precede the persisted notification for the same reply,
    /// while history displays the reply before the tool.
    fn replay_links(
        &self,
        current: &Self,
        turns: &HashMap<String, Vec<usize>>,
        call_replies: &HashMap<usize, usize>,
    ) -> ReplayLinks {
        let mut links = ReplayLinks {
            anchors: vec![None; current.items.len()],
            durable: HashMap::new(),
            earliest: vec![0; current.items.len()],
            insert_at: HashMap::new(),
        };
        let Hydration::Failed(recovery) = &current.hydration else {
            return links;
        };
        let mut replay = HashMap::<&str, Vec<usize>>::new();
        for i in 0..current.items.len() {
            if let Some(turn) = current.owners.get(&i) {
                replay.entry(turn).or_default().push(i);
            }
        }
        // A history can retain both a head and a tail. A missing tool
        // cannot move a matched tail fragment into the retained head.
        let omissions: Vec<_> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                matches!(item, Item::Notice(text) if text == HYDRATE_OMITTED).then_some(i)
            })
            .collect();
        for (turn, live) in replay {
            let Some(saved) = turns.get(turn) else {
                continue;
            };
            let mut messages = HashMap::new();
            let mut calls = HashMap::new();
            let mut boundaries = Vec::new();
            for &j in saved {
                match &self.items[j] {
                    Item::Reply { segment, .. } => {
                        messages.insert(segment, j);
                    }
                    Item::Tool { tool_call_id, .. } => {
                        calls.insert(tool_call_id, j);
                        if let Some(end) = recovery
                            .tool_ends
                            .get(&(turn.to_owned(), tool_call_id.clone()))
                        {
                            boundaries.push((end.next, j + 1));
                        }
                    }
                    _ => {}
                }
            }
            // A replay can start at tool_end. Later fragments cannot belong
            // to an answer preceding that call, even if the text is identical.
            boundaries.sort_unstable();
            let mut ends = boundaries.iter().copied().peekable();
            let mut earliest = 0;
            for &i in &live {
                while let Some((_, after)) = ends.next_if(|&(next, _)| next <= i) {
                    earliest = earliest.max(after);
                }
                links.earliest[i] = earliest;
            }
            let mut reserved = HashSet::new();
            let mut cursor = 0;
            for &i in &live {
                links.earliest[i] = links.earliest[i].max(cursor);
                let hit = match &current.items[i] {
                    Item::Reply { .. } => recovery.messages.get(&i).and_then(|id| messages.get(id)),
                    Item::Tool { tool_call_id, .. } => calls.get(tool_call_id),
                    _ => None,
                };
                if let Some(&j) = hit {
                    links.durable.insert(i, j);
                    reserved.insert(j);
                    // Only the ordered subset bounds later alignment.
                    if j >= cursor.max(links.earliest[i]) {
                        links.anchors[i] = Some(j);
                        cursor = j + 1;
                    }
                }
            }
            // Bound earlier fragments independently of late receipts.
            // A receipt for an earlier reply is not an ordered anchor, but
            // the reply and its call still precede the post-end suffix.
            let mut upper = HashMap::new();
            let mut receipts = HashSet::new();
            for &i in &live {
                if let Some(&j) = links.durable.get(&i)
                    && j < links.earliest[i]
                    && matches!(current.items[i], Item::Reply { .. })
                {
                    receipts.insert(j);
                }
            }
            let mut ends = boundaries.into_iter().rev().peekable();
            let mut stops = BTreeSet::new();
            for &i in live.iter().rev() {
                while let Some((_, after)) = ends.next_if(|&(next, _)| next > i) {
                    stops.insert(after - 1);
                }
                if stops.is_empty() {
                    continue;
                }
                let floor = links.earliest[i];
                let stop = stops.range(floor..).next().copied();
                if let Some(j) = stop {
                    upper.insert(i, j);
                }
                if links.durable.contains_key(&i)
                    || matches!(current.items[i], Item::Ended { .. } | Item::Notice(_))
                {
                    continue;
                }
                // If all future ends precede the cursor, unmatched rows
                // still belong before the post-end answer. The cursor is
                // then the only valid insertion point, including for steers.
                let before = match stop {
                    None => floor,
                    Some(j)
                        if matches!(
                            current.items[i],
                            Item::Tool { .. }
                                | Item::Command { .. }
                                | Item::Run { .. }
                                | Item::Task { .. }
                        ) =>
                    {
                        j + 1
                    }
                    Some(j) => call_replies
                        .get(&j)
                        .copied()
                        .filter(|&reply| reply >= floor && receipts.contains(&reply))
                        .unwrap_or(j),
                };
                links.insert_at.insert(i, before);
            }
            Self::align(&live, saved, &mut links.anchors, |i, j| {
                matches!((&current.items[i], &self.items[j]),
                    (Item::User {text:a,..}, Item::User {text:b,..})
                        if j >= links.earliest[i] && upper.get(&i).is_none_or(|&stop| j < stop) && a.trim() == b.trim() && current.chips(i) == self.chips(j))
            });
            for &i in &live {
                if matches!(current.items[i], Item::User { .. })
                    && let Some(j) = links.anchors[i]
                {
                    for chip in 1..=current.chips(i).len() {
                        links.anchors[i + chip] = Some(j + chip);
                    }
                }
            }
            // Text matches cannot cross a durable id or a tool boundary.
            let text = |i: usize, j: usize| {
                if j < links.earliest[i]
                    || upper.get(&i).is_some_and(|&stop| j >= stop)
                    || reserved.contains(&j)
                    || recovery.messages.contains_key(&i)
                {
                    return None;
                }
                match (&current.items[i], &self.items[j]) {
                    (Item::Thinking { text: a, .. }, Item::Thinking { text: b, .. }) => {
                        Some((a, b, false))
                    }
                    (Item::Reply { text: a, done, .. }, Item::Reply { text: b, .. }) => {
                        Some((a, b, *done))
                    }
                    _ => None,
                }
            };
            let quality = |i, j| {
                let (part, full, complete) = text(i, j)?;
                let exact = part == full;
                if !exact && (complete || part.trim().is_empty() || !full.contains(part)) {
                    return None;
                }
                Some(Alignment {
                    count: 1,
                    exact: usize::from(exact),
                    position: std::cmp::Reverse(j as u128),
                    edges: usize::from(full.starts_with(part) || full.ends_with(part)),
                    ..Alignment::default()
                })
            };
            let (mut start, mut cursor) = (0, 0);
            for boundary in 0..=live.len() {
                let end = match live.get(boundary) {
                    Some(&i) => {
                        let Some(j) = links.anchors[i] else { continue };
                        saved.partition_point(|&index| index < j)
                    }
                    None => saved.len(),
                };
                if start < boundary && cursor <= end {
                    let is_text =
                        |item: &Item| matches!(item, Item::Thinking { .. } | Item::Reply { .. });
                    let fragments: Vec<_> = live[start..boundary]
                        .iter()
                        .copied()
                        .filter(|&i| {
                            is_text(&current.items[i]) && !recovery.messages.contains_key(&i)
                        })
                        .collect();
                    let answers: Vec<_> = saved[cursor..end]
                        .iter()
                        .copied()
                        .filter(|j| is_text(&self.items[*j]) && !reserved.contains(j))
                        .collect();
                    // A retained head and tail are separate ranges. Between
                    // two known rows, missing calls span the omitted interval.
                    // Text before the first can only match the head, text
                    // after the last only the tail. Keep intervening replay
                    // rows, which have no retained counterpart.
                    let left = if cursor == 0 {
                        saved[0].saturating_sub(1)
                    } else {
                        saved[cursor - 1] + 1
                    };
                    let right = saved
                        .get(end)
                        .copied()
                        .unwrap_or_else(|| saved.last().unwrap() + 1);
                    let marker = omissions
                        .iter()
                        .copied()
                        .find(|&j| (left..=right).contains(&j));
                    let omitted = marker.and_then(|at| {
                        let mut missing = live[start..boundary].iter().copied().filter(|&i| {
                            links.earliest[i] <= at
                                && upper.get(&i).is_none_or(|&stop| at < stop)
                                && matches!(current.items[i], Item::Tool { .. })
                                && !links.durable.contains_key(&i)
                        });
                        let first = missing.next()?;
                        Some((at, first, missing.next_back().unwrap_or(first)))
                    });
                    let candidate = |i, j| {
                        if let Some((at, first, last)) = omitted
                            && ((j < at && i >= first) || (j > at && i <= last))
                        {
                            return None;
                        }
                        quality(i, j)
                    };
                    // A replayed tool_end can cross the omission without
                    // creating a visible row. Resolve ties after that point
                    // exactly as in an untruncated history.
                    let calls_in_gap: Vec<_> = saved[cursor..(end + 1).min(saved.len())]
                        .iter()
                        .copied()
                        .filter(|&j| matches!(self.items[j], Item::Tool { .. }))
                        .collect();
                    let mut after_tool = HashMap::new();
                    let mut pending = None;
                    let mut tool_limits = HashMap::new();
                    for &i in &live[start..boundary] {
                        if omitted.is_some_and(|(at, ..)| links.earliest[i] <= at)
                            || links.durable.contains_key(&i)
                        {
                            continue;
                        }
                        if matches!(current.items[i], Item::Tool { .. }) {
                            pending = Some(i);
                        } else if let Some(tool) = pending
                            && answers.iter().any(|&j| candidate(i, j).is_some())
                        {
                            after_tool.insert(i, tool);
                            pending = None;
                            let next =
                                calls_in_gap.partition_point(|&call| call < links.earliest[i]);
                            if let Some(&call) = calls_in_gap.get(next)
                                && answers
                                    .iter()
                                    .take_while(|&&j| j < call)
                                    .any(|&j| candidate(i, j).is_some_and(|pair| pair.exact == 1))
                            {
                                tool_limits.insert(i, call);
                            }
                        }
                    }
                    let score = |i, j| {
                        let mut value = candidate(i, j)?;
                        if let Some(&tool) = after_tool.get(&i) {
                            value.after_tool = tool as u128 + 1;
                        }
                        Some(value)
                    };
                    // Choose only tool boundaries compatible with a longest
                    // exact sequence. Unused duplicate occurrences and other
                    // exact pairs have no priority in the coverage pass.
                    let mut chosen = HashSet::new();
                    if !tool_limits.is_empty() {
                        let exact = |i, j| {
                            let mut value = score(i, j)?;
                            value.exact_sequence = value.exact;
                            value.tool_anchors = usize::from(
                                value.exact == 1
                                    && tool_limits.get(&i).is_some_and(|&call| j < call),
                            );
                            Some(value)
                        };
                        Alignment::link(&fragments, &answers, &exact, &mut links.anchors);
                        // A tool's position is the interval between the
                        // nearest selected rows if its fragment is skipped.
                        // Preserve that interval, or the selected fragment
                        // itself (including a partial match).
                        let mut prior = None;
                        let mut need_next = false;
                        let mut interval = None;
                        for &i in &fragments {
                            // End-only events leave no row. Their bounds still
                            // separate independent intervals on both sides.
                            let bounds = (links.earliest[i], upper.get(&i).copied());
                            if interval != Some(bounds) {
                                prior = None;
                                need_next = false;
                                interval = Some(bounds);
                            }
                            let boundary = tool_limits.contains_key(&i);
                            if let Some(j) = links.anchors[i].take() {
                                if boundary || need_next {
                                    chosen.insert((i, j));
                                }
                                prior = Some((i, j));
                                need_next = false;
                            } else if boundary {
                                chosen.extend(prior);
                                need_next = true;
                            }
                        }
                    }
                    let coverage = |i, j| {
                        let mut value = score(i, j)?;
                        value.tool_anchors = usize::from(chosen.contains(&(i, j)));
                        Some(value)
                    };
                    Alignment::link(&fragments, &answers, &coverage, &mut links.anchors);
                    if let Some((at, _, last)) = omitted {
                        // Keep the entire unmatched group together, including
                        // cards and unretained persisted replies. A retained
                        // row or a replayed tool end starts the next group.
                        let mut through = last;
                        for &i in live[start..boundary].iter().skip_while(|&&i| i <= last) {
                            if links.anchors[i].is_some()
                                || links.earliest[i] > at
                                || matches!(current.items[i], Item::Ended { .. } | Item::Notice(_))
                            {
                                break;
                            }
                            through = i;
                        }
                        links
                            .insert_at
                            .insert(through, (at + 1).min(saved.last().unwrap() + 1));
                    }
                }
                start = boundary + 1;
                cursor = end + 1;
            }
        }
        links
    }

    /// Keep saved rows in order. Live-only rows go before the next matched
    /// row of their turn, or before the next retained turn when history
    /// omitted theirs. Trailing notices and terminals stay at the turn end.
    fn merge_replay(
        &mut self,
        current: &mut Self,
        turns: &HashMap<String, Vec<usize>>,
        call_replies: &HashMap<usize, usize>,
        active: Option<&str>,
    ) {
        let links = self.replay_links(current, turns, call_replies);
        let mut next_turn = self.items.len();
        let mut next_row = HashMap::new();
        let mut anchors = vec![next_turn; current.items.len()];
        for (i, anchor) in anchors.iter_mut().enumerate().rev() {
            let Some(turn) = current.owners.get(&i) else {
                *anchor = next_turn;
                continue;
            };
            let Some(saved) = turns.get(turn) else {
                *anchor = next_turn;
                continue;
            };
            next_turn = saved[0];
            if let Some(j) = links.anchors[i] {
                next_row.insert(turn.clone(), j);
            } else if let Some(&limit) = links.insert_at.get(&i) {
                let next = next_row.entry(turn.clone()).or_insert(limit);
                *next = (*next).min(limit);
            }
            let end = saved.last().unwrap() + 1;
            *anchor = if matches!(current.items[i], Item::Ended { .. }) {
                end
            } else {
                next_row.get(turn).copied().unwrap_or(end)
            };
        }
        let mut insertions = BTreeMap::<usize, Vec<(Option<String>, Item)>>::new();
        let mut prior = HashMap::new();
        let mut last_position = HashMap::new();
        let mut live_call = HashMap::new();
        for (position, mut item) in current.items.drain(..).enumerate() {
            if matches!(&item, Item::Notice(text) if text == HYDRATE_FAILED) {
                continue;
            }
            let owner = current.owners.remove(&position);
            if let Some(index) = links.anchors[position]
                && let Some(turn) = &owner
            {
                prior.insert(turn.clone(), index);
                live_call.remove(turn);
            }
            if let Some(index) =
                links.anchors[position].or_else(|| links.durable.get(&position).copied())
            {
                // A start alone is no proof the tool is still running.
                if let Item::Tool { ended: Some(_), .. } = &item {
                    self.items[index] = item;
                }
                continue;
            }
            let mut before = anchors[position];
            if let Some(turn) = &owner {
                // A card follows its tool even if the next saved reply never
                // reached the projection stream.
                if matches!(
                    item,
                    Item::Command { .. } | Item::Run { .. } | Item::Task { .. }
                ) {
                    if let Some(&at) = live_call.get(turn) {
                        before = at;
                    } else if let Some(&index) = prior.get(turn)
                        && matches!(self.items[index], Item::Tool { .. })
                    {
                        before = before.min(index + 1);
                    }
                }
                // The original prompt may have been omitted while a subsequent
                // steer is retained. Keep the prompt and its chips together.
                if matches!(
                    item,
                    Item::User { .. } | Item::Attached { .. } | Item::Context { .. }
                ) && !prior.contains_key(turn)
                    && let Some(saved) = turns.get(turn)
                    && matches!(self.items[..saved[0]].last(), Some(Item::Notice(text)) if text == HYDRATE_OMITTED)
                {
                    before = saved[0];
                }
                // A turn can be missing from truncated history altogether.
                // Its replayed start is historical unless that turn still runs.
                if Some(turn.as_str()) != active
                    && let Item::Tool { ended, .. } = &mut item
                {
                    ended.get_or_insert_with(|| RESTORED.to_owned());
                }
                // A card or prompt must never jump ahead of an earlier
                // live-only row belonging to the same turn.
                let last = last_position.entry(turn.clone()).or_insert(0);
                if let Some(&index) = prior.get(turn) {
                    before = before.max(index + 1);
                }
                before = before.max(*last).max(links.earliest[position]);
                if matches!(item, Item::Tool { .. }) {
                    live_call.insert(turn.clone(), before);
                }
                *last = before;
            }
            insertions.entry(before).or_default().push((owner, item));
        }
        // Rebuild ownership as positions change, including for future deltas.
        let mut owners = std::mem::take(&mut self.owners);
        let mut history = std::mem::take(&mut self.items)
            .into_iter()
            .enumerate()
            .map(|(i, item)| (owners.remove(&i), item));
        let mut offset = 0;
        for (at, extra) in insertions {
            for (owner, item) in history.by_ref().take(at - offset).chain(extra) {
                self.push_row(owner, item);
            }
            offset = at;
        }
        for (owner, item) in history {
            self.push_row(owner, item);
        }
    }

    fn push_row(&mut self, owner: Option<String>, item: Item) {
        if let Some(turn) = owner {
            self.owners.insert(self.items.len(), turn);
        }
        self.items.push(item);
    }

    /// Applies one `projection/envelope` notification.
    pub fn apply(&mut self, params: &Value) -> Applied {
        let (Some(thread), Some(seq), Some(turn_id), Some(payload)) = (
            params.get("thread_id").and_then(Value::as_str),
            params.get("seq").and_then(Value::as_u64),
            params.get("turn_id").and_then(Value::as_str),
            params.get("payload"),
        ) else {
            return Applied::Ignored;
        };
        if self.applied.get(thread).is_some_and(|&last| seq <= last) {
            return Applied::Duplicate;
        }
        let data = payload.get("data").unwrap_or(&Value::Null);
        let text = |key: &str| data.get(key).and_then(Value::as_str).map(str::to_owned);
        let start = self.items.len();
        let in_turn = |index: usize| self.owners.get(&index).is_some_and(|id| id == turn_id);
        let shown = match payload.get("type").and_then(Value::as_str) {
            Some("user_message") => {
                let text = text("text").unwrap_or_default();
                let optimistic = self.items.iter_mut().find(|item| {
                    matches!(item, Item::User { turn_id: t, confirmed: false, .. } if t == turn_id)
                });
                match optimistic {
                    Some(Item::User { confirmed, .. }) => *confirmed = true,
                    _ => self.read_back(turn_id, &text),
                }
                true
            }
            Some(kind @ ("assistant_delta" | "assistant_persisted")) => {
                let (Some(segment), Some(part)) = (text("assistant_segment_id"), text("text"))
                else {
                    return Applied::Ignored;
                };
                let persisted = kind == "assistant_persisted";
                let message = data.pointer("/meta/message_id").and_then(Value::as_str);
                let existing = self.items.iter().enumerate().position(|(i, item)| {
                    matches!(item, Item::Reply {segment:s, ..} if *s == segment || Some(s.as_str()) == message)
                        && in_turn(i)
                });
                if persisted
                    && let Some(message) = message
                    && let Hydration::Failed(recovery) = &mut self.hydration
                {
                    recovery
                        .messages
                        .insert(existing.unwrap_or(start), message.to_owned());
                }
                match existing.and_then(|i| self.items.get_mut(i)) {
                    Some(Item::Reply { done: true, .. }) => {}
                    Some(Item::Reply { text, done, .. }) => {
                        if persisted {
                            *text = part;
                            *done = true;
                        } else {
                            text.push_str(&part);
                        }
                    }
                    _ => self.items.push(Item::Reply {
                        segment,
                        text: part,
                        done: persisted,
                    }),
                }
                true
            }
            Some("reasoning_delta") => {
                let part = text("text").unwrap_or_default();
                let split = matches!(&self.hydration, Hydration::Failed(r) if r.last_boundary.get(turn_id) == Some(&start));
                match self.items.last_mut() {
                    Some(Item::Thinking { turn_id: t, text }) if t == turn_id && !split => {
                        text.push_str(&part);
                    }
                    _ => self.items.push(Item::Thinking {
                        turn_id: turn_id.to_owned(),
                        text: part,
                    }),
                }
                true
            }
            Some("tool_start") => match (text("tool_call_id"), text("name")) {
                (Some(tool_call_id), Some(name)) => {
                    self.items.push(Item::Tool {
                        tool_call_id,
                        name,
                        ended: None,
                        duration_ms: None,
                    });
                    true
                }
                _ => false,
            },
            Some("tool_end") => {
                let Some(id) = text("tool_call_id") else {
                    return Applied::Ignored;
                };
                let status = text("status").unwrap_or_else(|| "complete".into());
                let duration = data.get("duration_ms").and_then(Value::as_u64);
                let tool = self.items.iter_mut().enumerate().rev().find_map(|(i, item)| {
                    let open = matches!(item, Item::Tool {tool_call_id, ended, ..}
                        if *tool_call_id == id && (ended.is_none() || ended.as_deref() == Some(RESTORED)));
                    (open && in_turn(i)).then_some(item)
                });
                if let Some(Item::Tool {
                    ended, duration_ms, ..
                }) = tool
                {
                    *ended = Some(status);
                    *duration_ms = duration;
                } else if let Hydration::Failed(recovery) = &mut self.hydration {
                    recovery.last_boundary.insert(turn_id.to_owned(), start);
                    recovery
                        .tool_ends
                        .entry((turn_id.to_owned(), id))
                        .or_insert(ReplayedEnd {
                            status,
                            duration,
                            next: start,
                        });
                }
                true
            }
            Some("turn_terminal") => {
                let usage = data.get("token_usage");
                let count = |key: &str| {
                    usage
                        .and_then(|usage| usage.get(key))
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                };
                self.items.push(Item::Ended {
                    turn_id: turn_id.to_owned(),
                    outcome: text("outcome").unwrap_or_else(|| "completed".into()),
                    error: data
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    tokens: usage.map(|_| (count("input_tokens"), count("output_tokens"))),
                });
                true
            }
            _ => false,
        };
        if !shown {
            return Applied::Ignored;
        }
        if let Hydration::Failed(recovery) = &mut self.hydration {
            recovery
                .threads
                .entry(thread.to_owned())
                .or_insert_with(|| turn_id.to_owned());
        }
        self.record_turn(start, turn_id);
        self.applied.insert(thread.to_owned(), seq);
        Applied::Applied(
            params
                .get("cursor")
                .and_then(|cursor| serde_json::from_value(cursor.clone()).ok()),
        )
    }
}

/// A question the model asked with `ask_user_question`.
#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub question_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub title: String,
    pub body: String,
    /// The structured questions, as the runtime sent them.
    pub questions: Value,
}

/// The runtime asks to repeat a content read whose outcome is unknown (design: Re-run path, stage
/// 1): the intent, frozen from its `approval/requested`, and the card the panel shows for it.
#[derive(Clone, Debug, PartialEq)]
pub struct RerunCard {
    pub approval_id: String,
    /// The call it lets through once allowed.
    pub rerun: executor::Rerun,
    pub args: Value,
    /// Allowed: the card is gone and the call is awaited.
    pub allowed: bool,
    /// Until when it can be answered, or once allowed, until when its call may come.
    pub until: Instant,
}

/// Writes `peer/tool/result` on the connection the call came from, and nowhere else.
pub struct Sink(Arc<Connection>);

impl ResultSink for Sink {
    fn write_result(&self, generation: u64, params: Value) -> Result<(), String> {
        if generation != self.0.generation() {
            return Err("the runtime connection was replaced".into());
        }
        // The answer is read by the connection; nothing waits for it here.
        self.0
            .begin("peer/tool/result", params)
            .map(drop)
            .map_err(|error| error.to_string())
    }
}

/// What the send path checks, apart from what the worker holds.
pub struct Checks<'a> {
    pub snapshot: &'a Snapshot,
    pub layout: &'a Layout,
    pub settings: &'a Path,
    pub index: &'a Index,
    pub identity: &'a Identity,
    pub permitted: &'a BTreeMap<String, ToolClass>,
}

/// Where a conversation's messages go, for its drafts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bound {
    pub conversation: String,
    pub server: String,
    pub account: String,
    /// What kind of place it is about: how its tools are described.
    pub place: Place,
}

/// Why a conversation could not be opened.
#[derive(Debug)]
pub enum OpenFailed {
    Refused(OpenRefused),
    Open(OpenError),
    /// The index could not record the open.
    Index(String),
    /// The connection was retired, or replaced while the session was opening.
    Retired,
}

/// A conversation as a restart hands it to the next worker.
#[derive(Clone, Debug)]
pub struct Carried {
    pub session: String,
    pub bound: Bound,
    pub transcript: Transcript,
    /// The text of the turn the restart interrupted, offered back to the person.
    pub interrupted: Option<String>,
    interrupted_turn: Option<String>,
}

/// What a send did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sent {
    /// A new turn.
    Turn(String),
    /// The running turn took the text as a steer.
    Steered,
    /// The running turn refused the steer; the text is a draft in the composer's list.
    SteerRefused,
}

pub struct Worker<H: ToolHost> {
    connection: Arc<Connection>,
    registrations: Registrations,
    /// Shared with the threads approved commands run on.
    executor: Arc<Executor<H, Sink>>,
    pub(super) ledger: Ledger,
    /// The running turn of each session.
    running: HashMap<String, String>,
    /// When each session's running turn started.
    since: HashMap<String, Instant>,
    /// Each turn's reached limits, by notice, so each is noted once.
    limited: HashSet<(String, &'static str)>,
    transcripts: HashMap<String, Transcript>,
    bound: HashMap<String, Bound>,
    cards: BTreeMap<String, Card>,
    /// The command cards waiting for the person (M2b).
    runs: BTreeMap<String, RunCard>,
    questions: BTreeMap<String, Question>,
    /// Re-run intents, by approval id.
    reruns: BTreeMap<String, RerunCard>,
    // First deferred frame and furthest cursor, by known session.
    pending_cursors: HashMap<String, (Instant, Cursor)>,
    closed: Option<CloseReason>,
    /// Where admitted reads run. Shared with later runtimes, so its thread bound holds across
    /// restarts.
    pool: Arc<Pool<H>>,
}

impl<H: ToolHost> Worker<H> {
    /// A worker for a runtime that was started and handshaken for `snapshot`, with a reader pool
    /// of its own.
    pub fn new(connection: Arc<Connection>, snapshot: &Snapshot, host: Arc<H>) -> Self {
        Self::with_pool(connection, snapshot, Arc::new(Pool::new(host)))
    }

    /// A worker whose reads run in `pool`; the pool's owner takes its results and brings them back
    /// through [`Self::on_read_done`].
    pub fn with_pool(connection: Arc<Connection>, snapshot: &Snapshot, pool: Arc<Pool<H>>) -> Self {
        let host = Arc::clone(pool.host());
        let generation = connection.generation();
        let context = Context {
            generation,
            retired: false,
            revision: snapshot.settings_revision(),
            recipient: snapshot.recipient().to_owned(),
            sessions: HashMap::new(),
        };
        let sink = Arc::new(Sink(Arc::clone(&connection)));
        Self {
            registrations: Registrations::new(generation),
            executor: Arc::new(Executor::new(context, host, sink)),
            connection,
            ledger: Ledger::default(),
            running: HashMap::new(),
            since: HashMap::new(),
            limited: HashSet::new(),
            transcripts: HashMap::new(),
            bound: HashMap::new(),
            cards: BTreeMap::new(),
            runs: BTreeMap::new(),
            questions: BTreeMap::new(),
            reruns: BTreeMap::new(),
            pending_cursors: HashMap::new(),
            closed: None,
            pool,
        }
    }

    /// Lets approved commands run (M2b).
    pub fn enable_commands(&self, commands: Commands) {
        self.executor.enable_commands(commands);
    }

    /// Applies every read result as it arrives, until no read is left. For tests, whose fake reads
    /// return at once; the copilot's thread never waits for a read.
    #[cfg(test)]
    pub(crate) fn finish_reads(&mut self, now: Instant) {
        while let Some(done) = self.next_read() {
            self.on_read_done(done, now);
        }
    }

    /// The next read result, waiting while reads are pending. For tests.
    #[cfg(test)]
    pub(crate) fn next_read(&self) -> Option<ReadDone> {
        self.pool.next_done()
    }

    /// The reader pool.
    pub fn pool(&self) -> &Arc<Pool<H>> {
        &self.pool
    }

    pub fn generation(&self) -> u64 {
        self.connection.generation()
    }

    /// Why the connection ended, once it has.
    pub fn closed(&self) -> Option<CloseReason> {
        self.closed
    }

    /// Opens a conversation's session and registers `tools` for it. Any earlier registration of
    /// the session is invalidated first, and stays so when this fails.
    pub fn open(
        &mut self,
        index: &mut Index,
        session_id: &str,
        bound: Bound,
        identity: executor::Identity,
        tools: BTreeMap<String, ToolClass>,
    ) -> Result<(), OpenFailed> {
        self.unregister(session_id, &identity, &tools);
        if self.closed.is_some() || self.connection.is_retired() {
            return Err(OpenFailed::Retired);
        }
        self.flush_cursor(index, session_id);
        let opening = index.opening(session_id).map_err(OpenFailed::Refused)?;
        let opened = session::open(
            &self.connection,
            session_id,
            &opening,
            &tools,
            bound.place,
            CALL_TIMEOUT,
        )
        .map_err(OpenFailed::Open)?;
        index
            .opened(session_id, opened.tool_list_version, opened.cursor)
            .map_err(|error| OpenFailed::Index(error.to_string()))?;
        self.registrations
            .record(session_id, opened.registration, tools.clone())
            .map_err(|_| OpenFailed::Retired)?;
        self.voided(self.executor.session_changed(
            session_id,
            Some(SessionState {
                identity,
                registration: Some(opened.registration),
                tools,
            }),
        ));
        self.bound.insert(session_id.to_owned(), bound);
        self.transcripts.entry(session_id.to_owned()).or_default();
        Ok(())
    }

    /// The server's permission or identity changed: the session's registration no longer holds,
    /// and its open cards are answered. Open the session again to register what is allowed now.
    pub fn unregister(
        &mut self,
        session_id: &str,
        identity: &executor::Identity,
        tools: &BTreeMap<String, ToolClass>,
    ) {
        self.registrations.invalidate(session_id);
        let state = SessionState {
            identity: identity.clone(),
            registration: None,
            tools: tools.clone(),
        };
        self.voided(self.executor.session_changed(session_id, Some(state)));
    }

    /// The session may not use its tools any more (its server identity or account changed, or the
    /// server became unavailable): its registration is gone and its open cards are answered
    /// without sending anything. Its transcript stays readable.
    pub fn revoke(&mut self, session_id: &str) {
        if let Some(transcript) = self.transcripts.get_mut(session_id) {
            transcript.withdraw_proposals();
        }
        self.registrations.invalidate(session_id);
        self.voided(self.executor.session_changed(session_id, None));
        self.end_reruns(|card| card.rerun.session_id == session_id);
    }

    /// What a restart carries over for a session: its server, its transcript, and the text of a
    /// turn the restart interrupts.
    pub fn carry(&self) -> Vec<Carried> {
        self.bound
            .iter()
            .map(|(session, bound)| {
                let mut transcript = self.transcripts.get(session).cloned().unwrap_or_default();
                // A proposal is reviewed only on the connection that made it.
                transcript.withdraw_proposals();
                transcript.close_runs();
                let interrupted = self.running.get(session).and_then(|turn| {
                    transcript.items().iter().find_map(|item| match item {
                        Item::User { turn_id, text, .. } if turn_id == turn => Some(text.clone()),
                        _ => None,
                    })
                });
                Carried {
                    session: session.clone(),
                    bound: bound.clone(),
                    transcript,
                    interrupted,
                    interrupted_turn: self.running.get(session).cloned(),
                }
            })
            .collect()
    }

    /// Shows a carried conversation again, before or without opening its session.
    pub fn adopt(&mut self, carried: Carried) {
        let mut transcript = carried.transcript;
        if carried.interrupted.is_some() {
            transcript.push_row(
                carried.interrupted_turn,
                Item::Notice(
                    "The copilot restarted with the new settings, and the reply was interrupted."
                        .into(),
                ),
            );
        }
        self.transcripts.insert(carried.session.clone(), transcript);
        self.bound.insert(carried.session, carried.bound);
    }

    /// A successful empty history is cached too. A failure notice is retryable.
    pub fn shows(&self, session_id: &str) -> bool {
        self.transcripts
            .get(session_id)
            .is_some_and(|transcript| match transcript.hydration {
                Hydration::Loaded => true,
                Hydration::Failed(_) => false,
                Hydration::Unrequested => !transcript.items().is_empty(),
            })
    }

    /// Shows a saved conversation only to read it: one of an earlier identity, bound to another
    /// provider, or whose first open did not finish. [`Worker::restore`] rebuilds it from the
    /// runtime's local transcript. Its session is not opened and no tool is registered, so nothing
    /// can run in it, and it is not registered for sending.
    pub fn show_to_read(&mut self, session_id: &str, bound: Bound) -> Result<(), OpenFailed> {
        if self.closed.is_some() || self.connection.is_retired() {
            return Err(OpenFailed::Retired);
        }
        self.bound.insert(session_id.to_owned(), bound);
        self.transcripts.entry(session_id.to_owned()).or_default();
        Ok(())
    }

    /// Shows a saved conversation again, rebuilt from the runtime's local transcript
    /// (`session/hydrate`), unless this worker already shows it. The session need not be open.
    /// When the transcript cannot be read, the conversation says so and stays usable.
    pub fn restore(&mut self, session_id: &str) {
        if self.shows(session_id) {
            return;
        }
        let current = self.transcripts.entry(session_id.to_owned()).or_default();
        let rebuilt = self
            .connection
            .call(
                "session/hydrate",
                json!({"session_id": session_id}),
                CALL_TIMEOUT,
            )
            .map_err(|error| error.to_string())
            .and_then(|answer| {
                current.recover(&answer, self.running.get(session_id).map(String::as_str))
            });
        match rebuilt {
            Ok(mut history) => {
                history.hydration = Hydration::Loaded;
                *current = history;
            }
            Err(_) if !matches!(current.hydration, Hydration::Failed(_)) => {
                current.hydration = Hydration::Failed(Box::default());
                current.notice(HYDRATE_FAILED);
            }
            Err(_) => {}
        }
    }

    /// What a send captures when the person presses Send.
    pub fn ticket(&self, session_id: &str) -> Option<Ticket> {
        self.registrations.ticket(session_id)
    }

    fn gate<'a>(&'a self, checks: &'a Checks) -> Gate<'a> {
        Gate {
            snapshot: checks.snapshot,
            layout: checks.layout,
            settings: checks.settings,
            index: checks.index,
            identity: checks.identity,
            permitted: checks.permitted,
            registrations: &self.registrations,
        }
    }

    /// Sends `text`: a new turn, or a steer when the session's turn is still running.
    pub fn send(
        &mut self,
        checks: &Checks,
        ticket: &Ticket,
        text: &str,
    ) -> Result<Sent, SendError> {
        self.send_with(checks, ticket, text, Vec::new(), None)
    }

    /// [`Worker::send`], with the context block the desktop built for this message (F1). A new
    /// turn carries it, bounded and redacted here (see [`super::context_block`]): with the
    /// secrets of the server's live connection, and without names and paths unless the session's
    /// tools send them. Without a live connection the block is not sent. A steer carries none.
    pub fn send_with(
        &mut self,
        checks: &Checks,
        ticket: &Ticket,
        text: &str,
        attachments: Vec<super::attachments::Attachment>,
        context: Option<super::context_block::Context>,
    ) -> Result<Sent, SendError> {
        let session_id = ticket.session_id.as_str();
        if let Some(turn_id) = self.running.get(session_id).cloned() {
            // A steer carries the person's text only.
            if !attachments.is_empty() {
                return Err(SendError::Blocked(Blocked::AttachmentsWhileRunning));
            }
            return self.steer(checks, ticket, &turn_id, text);
        }
        // Redacted with the secrets of the session's server connection as it is now. Without a
        // live connection there is nothing to redact with, so the block is left out; the person's
        // own text still goes, through the same checks as always. Attachments are not left out
        // silently: without one, nothing is sent.
        let secrets = (context.is_some() || !attachments.is_empty())
            .then(|| {
                self.executor
                    .session_identity(session_id)
                    .and_then(|identity| self.pool.host().current_secrets(&identity))
            })
            .flatten();
        if !attachments.is_empty() && secrets.is_none() {
            return Err(SendError::Blocked(Blocked::AttachmentsUnredactable));
        }
        let redactor = super::redaction::Redactor::new(secrets.clone().unwrap_or_default());
        // Redacted again, as previewed or less; skipped ones send nothing.
        let attachments: Vec<super::attachments::Attachment> = attachments
            .into_iter()
            .filter(|attachment| attachment.skipped.is_none())
            .map(|attachment| attachment.redacted_again(&redactor))
            .collect();
        let attached: Vec<String> = attachments
            .iter()
            .filter_map(super::attachments::Attachment::text)
            .collect();
        let context = context
            .zip(secrets)
            .map(|(context, secrets)| {
                context.bounded(&super::redaction::Redactor::new(secrets), |text| {
                    self.executor.conceal_name(session_id, text)
                })
            })
            .filter(|context| !context.is_empty());
        let block = context.as_ref().map(super::context_block::Context::text);
        let mut extra = attached.clone();
        extra.extend(block.clone());
        let turn_id = session::start_turn_with(
            &self.connection,
            &self.gate(checks),
            ticket,
            text,
            &extra,
            CALL_TIMEOUT,
        )?;
        // The runtime holds the text as sent: escaped when it begins with `/` (decision 9).
        let mut prompt = vec![
            guard_text(text, SlashPolicy::Escape)
                .map_err(SendError::Command)?
                .into_owned(),
        ];
        prompt.extend(extra);
        self.ledger.record_prompt(session_id, &turn_id, prompt);
        self.running.insert(session_id.to_owned(), turn_id.clone());
        self.since.insert(session_id.to_owned(), Instant::now());
        self.transcripts
            .entry(session_id.to_owned())
            .or_default()
            .sent(&turn_id, text, &attachments, context.as_ref());
        Ok(Sent::Turn(turn_id))
    }

    fn steer(
        &mut self,
        checks: &Checks,
        ticket: &Ticket,
        turn_id: &str,
        text: &str,
    ) -> Result<Sent, SendError> {
        let text = guard_text(text, SlashPolicy::Escape).map_err(SendError::Command)?;
        checkpoint(&self.gate(checks), self.generation(), ticket).map_err(SendError::Blocked)?;
        let session_id = ticket.session_id.as_str();
        let destination = self.destination(session_id, checks.snapshot.recipient());
        let id = self
            .ledger
            .record_steer(destination, self.generation(), turn_id, &text);
        let answer = self.connection.call(
            "turn/steer",
            json!({
                "session_id": session_id,
                "expected_turn_id": turn_id,
                "require_active": true,
                "input": [{"kind": "text", "text": text}],
            }),
            CALL_TIMEOUT,
        );
        let accepted = answer
            .as_ref()
            .is_ok_and(|answer| answer.get("steered") == Some(&Value::Bool(true)));
        match self.ledger.on_steer_answer(id, accepted) {
            SteerAnswer::Refused(_) => Ok(Sent::SteerRefused),
            SteerAnswer::ConsumedLate => {
                self.settle(session_id, &[id]);
                Ok(Sent::Steered)
            }
            SteerAnswer::Waiting => Ok(Sent::Steered),
        }
    }

    fn destination(&self, session_id: &str, recipient: &str) -> Destination {
        let bound = self.bound.get(session_id);
        Destination {
            conversation: bound.map(|b| b.conversation.clone()).unwrap_or_default(),
            session_id: session_id.to_owned(),
            recipient: recipient.to_owned(),
            server: bound.map(|b| b.server.clone()).unwrap_or_default(),
            account: bound.map(|b| b.account.clone()).unwrap_or_default(),
        }
    }

    /// Asks the runtime to stop the session's running turn.
    pub fn interrupt(&self, session_id: &str) -> Result<(), CallError> {
        let Some(turn_id) = self.running.get(session_id) else {
            return Ok(());
        };
        self.connection
            .call(
                "turn/interrupt",
                json!({"session_id": session_id, "turn_id": turn_id}),
                CALL_TIMEOUT,
            )
            .map(drop)
    }

    /// Answers a question card, after the same checkpoint as a send.
    pub fn answer(
        &mut self,
        checks: &Checks,
        ticket: &Ticket,
        question_id: &str,
        answers: Value,
    ) -> Result<(), SendError> {
        match self.questions.get(question_id) {
            Some(question)
                if question.session_id == ticket.session_id
                    && self.running.get(&ticket.session_id) == Some(&question.turn_id) => {}
            _ => return Err(SendError::Blocked(Blocked::Obsolete)),
        }
        checkpoint(&self.gate(checks), self.generation(), ticket).map_err(SendError::Blocked)?;
        self.questions.remove(question_id);
        self.connection
            .call(
                "user_question/respond",
                json!({
                    "session_id": ticket.session_id,
                    "question_id": question_id,
                    "answers": answers,
                }),
                CALL_TIMEOUT,
            )
            .map(drop)
            .map_err(SendError::Call)
    }

    /// The person's answer to a consent card.
    pub fn decide(&mut self, call_id: &str, decision: Decision) -> Handled {
        let card = self.cards.remove(call_id);
        let mut handled = self.executor.decide(call_id, decision);
        if let Handled::Confirming(confirmation) = handled {
            handled = self.confirm(call_id, *confirmation);
        }
        if decision == Decision::Decline {
            self.end_run_card(call_id);
        }
        if let (Some(card), Handled::Answered(Some(kind))) = (card, &handled)
            && let Some(notice) = turn_notice(*kind)
        {
            self.limit_reached(&card.session_id, &card.turn_id, notice);
        }
        handled
    }

    /// Has the place an allowed card was read from asked for again, on a thread of its own, which
    /// then sends the card's content or refuses it. Without a thread nothing is sent.
    fn confirm(&self, call_id: &str, confirmation: Confirmation) -> Handled {
        let (executor, pool) = (Arc::clone(&self.executor), Arc::clone(&self.pool));
        let call = call_id.to_owned();
        let spawned = std::thread::Builder::new()
            .name("copilot-confirm".into())
            .spawn(move || {
                let handled = executor.confirm(&confirmation);
                pool.run_news(RunNews::Decided {
                    session_id: confirmation.session_id,
                    turn_id: confirmation.turn_id,
                    call_id: call,
                    handled,
                });
            });
        match spawned {
            Ok(_) => Handled::Reading,
            Err(_) => self.executor.decide(call_id, Decision::Decline),
        }
    }

    /// The person approved a command's card, as they saw it (M2b). It runs on a thread of its own,
    /// which answers the call and journals the end whatever happens to this worker meanwhile.
    /// Returns whether it was approved; if not, its card may have changed and is shown again.
    pub fn approve_run(&mut self, approval: Approval, now: Instant) -> bool {
        let call_id = approval.call_id.clone();
        let card = self.runs.remove(&call_id);
        let ticket = match self.executor.approve_run(approval, now) {
            Approved::Run(ticket) => ticket,
            Approved::Done(handled) => {
                if let Some(card) = card {
                    let (session, turn) = (card.session_id.clone(), card.turn_id.clone());
                    // Kept until it is known whether it is shown again.
                    self.runs.insert(call_id.clone(), card);
                    if !matches!(handled, Handled::AskingRun(_)) {
                        self.end_run_card(&call_id);
                    }
                    self.on_handled(&session, &turn, handled);
                }
                return false;
            }
        };
        self.show_run(ticket.session_id(), &call_id, RunShown::Preparing);
        let (executor, pool) = (Arc::clone(&self.executor), Arc::clone(&self.pool));
        let running = ticket.clone();
        let spawned = std::thread::Builder::new()
            .name("copilot-command".into())
            .spawn(move || {
                let (session_id, call_id) = (running.session_id(), running.call_id());
                let (handled, end, output) = executor.run(&running, &|| {
                    pool.run_news(RunNews::Sent {
                        session_id: session_id.to_owned(),
                        call_id: call_id.to_owned(),
                    });
                });
                pool.run_news(RunNews::Ended(RunDone {
                    session_id: session_id.to_owned(),
                    call_id: call_id.to_owned(),
                    handled,
                    end,
                    output,
                }));
            });
        if spawned.is_err() {
            let end = RunEnd::Refused(Kind::NotRun);
            let (handled, end) = self.executor.finish_run(&ticket, end, now);
            self.on_run(RunNews::Ended(RunDone {
                session_id: ticket.session_id().to_owned(),
                call_id,
                handled,
                end,
                output: Output::default(),
            }));
            return false;
        }
        true
    }

    /// Asks an approved command to stop. One that was sent may go on on the server.
    pub fn stop_run(&self, call_id: &str) -> bool {
        self.executor.stop_run(call_id)
    }

    /// The person wants to see what the file of an edit whose outcome is unknown is now. It is read
    /// on a thread of its own, changes nothing and settles nothing. Returns whether it is read.
    pub fn inspect_run(&mut self, call_id: &str) -> bool {
        let found = self
            .transcripts
            .iter_mut()
            .find_map(|(session, transcript)| Some((session, transcript.run_mut(call_id)?)));
        let Some((session_id, (card, RunShown::Unknown { look, .. }))) = found else {
            return false;
        };
        let Some(change) = card.work.change().cloned() else {
            return false;
        };
        if *look == Look::Looking {
            return false;
        }
        let (session_id, call_id) = (session_id.clone(), call_id.to_owned());
        let (card, pool) = (card.clone(), Arc::clone(&self.pool));
        let spawned = std::thread::Builder::new()
            .name("copilot-inspect".into())
            .spawn(move || {
                let now = pool.host().inspect(&card);
                pool.run_news(RunNews::Found {
                    session_id,
                    call_id,
                    found: now.map_or(Found::Unread, |now| change.found(&now)),
                });
            });
        *look = match spawned {
            Ok(_) => Look::Looking,
            Err(_) => Look::Found(Found::Unread),
        };
        true
    }

    /// Shows what became of an approved command, also one an earlier worker started. Returns its
    /// session.
    pub fn on_run(&mut self, news: RunNews) -> String {
        let (session_id, call_id) = news.of();
        if let RunNews::Decided {
            turn_id, handled, ..
        } = news
        {
            self.on_handled(&session_id, &turn_id, handled);
            return session_id;
        }
        let asks = self.executor.asks_run(&call_id);
        let transcript = self.transcripts.entry(session_id.clone()).or_default();
        if let Some(card) = transcript.on_run(news, asks) {
            self.runs.insert(call_id, card);
        }
        // Another card may warn about this one, or no longer need to.
        self.refresh_run_cards();
        session_id
    }

    /// The person checked what became of commands whose outcome is unknown. It approves nothing:
    /// the cards that warned about them are shown again without the warning, each with an approval
    /// still to give. Returns whether it was recorded.
    pub fn check_runs(&mut self, ops: &[String]) -> bool {
        let recorded = self.executor.check_runs(ops);
        if recorded {
            let items = self.transcripts.values_mut().flat_map(|t| &mut t.items);
            for item in items {
                if let Item::Run {
                    card,
                    shown: RunShown::Unknown { checked, .. },
                } = item
                    && ops.contains(&card.op)
                {
                    *checked = true;
                }
            }
        }
        self.refresh_run_cards();
        recorded
    }

    /// Shows the cards whose earlier attempts changed as they are now.
    fn refresh_run_cards(&mut self) {
        for card in self.executor.refresh_runs() {
            if let Some(shown) = self.runs.get_mut(&card.call_id) {
                *shown = card;
            }
        }
    }

    fn show_run(&mut self, session_id: &str, call_id: &str, now: RunShown) {
        let transcript = self.transcripts.entry(session_id.to_owned()).or_default();
        if let Some((_, shown)) = transcript.run_mut(call_id) {
            *shown = now;
        }
    }

    /// A command's card closed without an approval: the conversation says why.
    fn end_run_card(&mut self, call_id: &str) {
        if let Some(card) = self.runs.remove(call_id) {
            let why = self.executor.run_refusal(call_id);
            self.show_run(&card.session_id, call_id, RunShown::NotRun(why));
        }
    }

    /// The command cards waiting for the person.
    pub fn runs(&self) -> impl Iterator<Item = &RunCard> {
        self.runs.values()
    }

    /// Notes once per turn that it reached a limit. Of what the server's connection does not
    /// offer, only the first is noted: one actionable notice a turn.
    fn limit_reached(&mut self, session_id: &str, turn_id: &str, notice: &'static str) {
        let key = if CAPABILITY_NOTICES.contains(&notice) {
            CAPABILITY_NOTICES[0]
        } else {
            notice
        };
        if self.limited.insert((turn_id.to_owned(), key)) {
            self.note(session_id, Some(turn_id), notice);
        }
    }

    /// Answers the cards whose time ran out.
    pub fn expire_due(&mut self, now: Instant) {
        let expired = self.executor.expire_due(now);
        self.voided(expired);
        self.pool.cut_abandoned(now);
        self.expire_reruns(now);
        let over: Vec<(String, String)> = self
            .running
            .iter()
            .filter(|(session, turn)| {
                !self.limited.contains(&((*turn).clone(), TIME_LIMIT_NOTICE))
                    && self.since.get(*session).is_some_and(|since| {
                        now.saturating_duration_since(*since) >= TURN_MAX_DURATION
                    })
            })
            .map(|(session, turn)| (session.clone(), turn.clone()))
            .collect();
        for (session_id, turn_id) in over {
            // Written without waiting: the answer and the terminal frame arrive as events.
            let params = json!({"session_id": session_id, "turn_id": turn_id});
            let _ = self.connection.begin("turn/interrupt", params);
            self.limit_reached(&session_id, &turn_id, TIME_LIMIT_NOTICE);
        }
    }

    /// Ends the re-run intents whose time ran out at `now`: an open card is declined and noted, an
    /// allowed repeat is forgotten. Run before any decision or call that a deadline governs, not
    /// only on the periodic sweep, so a late answer or call never finds an intent still open.
    fn expire_reruns(&mut self, now: Instant) {
        let due: Vec<_> = self
            .reruns
            .values()
            .filter(|card| card.until <= now)
            .map(|card| {
                (
                    card.approval_id.clone(),
                    card.rerun.session_id.clone(),
                    card.rerun.turn_id.clone(),
                    card.allowed,
                )
            })
            .collect();
        for (approval_id, session_id, turn_id, allowed) in due {
            self.end_rerun(&approval_id);
            if !allowed {
                self.note(&session_id, Some(&turn_id), EXPIRED_RERUN);
            }
        }
    }

    /// The SSH connection of a server identity was lost or made again.
    pub fn identity_changed(
        &mut self,
        server: &str,
        account: &str,
        connection: Option<(u64, super::servers::Identity)>,
    ) {
        let voided = self.executor.identity_changed(server, account, connection);
        self.voided(voided);
        let sessions: HashSet<String> = self
            .bound
            .iter()
            .filter(|(_, bound)| bound.server == server && bound.account == account)
            .map(|(session, _)| session.clone())
            .collect();
        self.end_reruns(|card| sessions.contains(&card.rerun.session_id));
    }

    /// The connection is being replaced: nothing more is written on it, and nothing it held
    /// carries over.
    pub fn retire(&mut self) {
        self.connection.retire();
        self.registrations.retire();
        let voided = self.executor.retire();
        self.voided(voided);
        self.pool.close_all();
        self.cards.clear();
        for call_id in self.runs.keys().cloned().collect::<Vec<_>>() {
            self.end_run_card(&call_id);
        }
        self.questions.clear();
        // Nothing more is written on the connection: the runtime's approvals end with it.
        self.reruns.clear();
        self.running.clear();
        self.since.clear();
    }

    fn voided(&mut self, call_ids: Vec<String>) {
        for call_id in call_ids {
            self.cards.remove(&call_id);
            self.end_run_card(&call_id);
        }
    }

    fn settle(&mut self, session_id: &str, consumed: &[super::drafts::SteerId]) {
        let rows = self
            .connection
            .call(
                "session/hydrate",
                json!({"session_id": session_id}),
                CALL_TIMEOUT,
            )
            .map_err(|error| error.to_string())
            .and_then(|hydrate| user_rows(&hydrate));
        self.ledger
            .settle(session_id, consumed, rows.as_deref().map_err(Clone::clone));
    }

    /// Applies what the runtime sent. Messages from another connection are ignored. Returns the
    /// session it concerned, if any.
    pub fn on_event(&mut self, index: &mut Index, event: Event) -> Option<String> {
        self.on_event_at(index, event, Instant::now())
    }

    /// [`Worker::on_event`], with the deadlines it checks taken at `now`.
    pub fn on_event_at(&mut self, index: &mut Index, event: Event, now: Instant) -> Option<String> {
        let inbound = match event {
            Event::Closed { generation, reason } => {
                if generation == self.generation() {
                    self.flush_cursors(index, None);
                    self.closed = Some(reason);
                    self.retire();
                }
                return None;
            }
            Event::Inbound(inbound) if inbound.generation == self.generation() => inbound,
            Event::Inbound(_) => return None,
        };
        if self.closed.is_some() || self.connection.is_retired() {
            return None;
        }
        let Inbound {
            method,
            params,
            received,
            ..
        } = inbound;
        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned)?;
        match method.as_str() {
            "projection/envelope" => self.on_envelope(index, &session_id, &params, now),
            "turn/steer_dropped" => {
                if let Some(dropped) = SteerDropped::parse(&params) {
                    let view = ConnectionView {
                        generation: self.generation(),
                        retired: self.connection.is_retired(),
                    };
                    self.ledger
                        .on_steer_dropped(self.generation(), view, &dropped);
                }
            }
            "peer/tool/call" => {
                let handled = self.on_call(&params, received, now);
                let turn_id = params.get("turn_id").and_then(Value::as_str);
                self.on_handled(&session_id, turn_id.unwrap_or_default(), handled);
            }
            "peer/tool/cancel" => {
                if let Some(call_id) = params.get("call_id").and_then(Value::as_str) {
                    self.executor.cancel(call_id);
                    self.cards.remove(call_id);
                    self.end_run_card(call_id);
                    self.pool.cut_abandoned(now);
                }
            }
            "user_question/requested" => {
                let text = |key: &str| {
                    params
                        .get(key)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned()
                };
                let question = Question {
                    question_id: text("question_id"),
                    session_id: session_id.clone(),
                    turn_id: text("turn_id"),
                    title: text("title"),
                    body: text("body"),
                    questions: params.get("questions").cloned().unwrap_or(Value::Null),
                };
                if !question.question_id.is_empty()
                    && self.running.get(&session_id) == Some(&question.turn_id)
                {
                    self.questions
                        .insert(question.question_id.clone(), question);
                }
            }
            "approval/requested" => self.on_approval(&session_id, &params, now),
            _ => return None,
        }
        Some(session_id)
    }

    fn flush_cursor(&mut self, index: &mut Index, session: &str) {
        if let Some((_, cursor)) = self.pending_cursors.remove(session) {
            // Failure only increases the amount replayed on the next open.
            let _ = index.advance(session, cursor);
        }
    }

    /// Checkpoint streaming progress on ticks. Retirement flushes even the newest frames.
    pub(super) fn flush_cursors(&mut self, index: &mut Index, now: Option<Instant>) {
        self.pending_cursors.retain(|session, (first, cursor)| {
            if now.is_some_and(|at| at.saturating_duration_since(*first) < CURSOR_INTERVAL) {
                return true;
            }
            let _ = index.advance(session, cursor.clone());
            false
        });
    }

    fn on_envelope(&mut self, index: &mut Index, session_id: &str, params: &Value, now: Instant) {
        let transcript = self.transcripts.entry(session_id.to_owned()).or_default();
        let applied = transcript.apply(params);
        if let Applied::Applied(Some(cursor)) = applied
            && index.conversation(session_id).is_some()
        {
            match self.pending_cursors.get_mut(session_id) {
                Some((_, last)) => {
                    if last.stream != cursor.stream || last.seq < cursor.seq {
                        *last = cursor;
                    }
                }
                None => {
                    self.pending_cursors
                        .insert(session_id.to_owned(), (now, cursor));
                }
            }
        }
        // A persisted reply or turn boundary can arrive without its own cursor.
        if !matches!(
            params.pointer("/payload/type").and_then(Value::as_str),
            Some("assistant_delta" | "reasoning_delta")
        ) {
            self.flush_cursor(index, session_id);
        }
        let Some(terminal) = TurnTerminal::from_envelope(params) else {
            return;
        };
        if self.running.get(session_id) == Some(&terminal.turn_id) {
            self.running.remove(session_id);
            self.since.remove(session_id);
        }
        self.questions
            .retain(|_, q| q.session_id != session_id || q.turn_id != terminal.turn_id);
        let ended = self.executor.turn_ended(session_id, &terminal.turn_id);
        self.voided(ended);
        let turn = terminal.turn_id.clone();
        self.end_reruns(|card| card.rerun.session_id == session_id && card.rerun.turn_id == turn);
        let consumed =
            self.ledger
                .on_turn_terminal(self.generation(), session_id, &terminal.turn_id);
        if !consumed.is_empty() {
            self.settle(session_id, &consumed);
        }
    }

    /// A call, and the allowed repeat it used, if any: that intent is done. An allowed repeat
    /// whose dispatch time ran out is forgotten first, so a late call cannot use it.
    /// Admits a call, and hands a read to the pool: nothing here waits for a server.
    fn on_call(&mut self, params: &Value, received: Instant, now: Instant) -> Handled {
        self.expire_reruns(now);
        let handled = match self
            .executor
            .admit(self.generation(), params, received, now)
        {
            Admitted::Done(handled) => handled,
            Admitted::Read(ticket) => match self.pool.submit((*ticket).clone()) {
                Ok(()) => Handled::Reading,
                // Refused before it started: the lane or the pool is full.
                Err(kind) => self.executor.complete(&ticket, Err(kind), now),
            },
        };
        let executor = &self.executor;
        self.reruns
            .retain(|_, card| !card.allowed || executor.awaits_rerun(&card.rerun));
        handled
    }

    /// A read finished. What it read leaves only through [`Executor::complete`], which checks the
    /// call is still being read within its deadline and its binding still holds. Returns the
    /// session it concerned, if any.
    pub fn on_read_done(&mut self, done: ReadDone, now: Instant) -> Option<String> {
        if done.ticket.generation != self.generation()
            || self.closed.is_some()
            || self.connection.is_retired()
        {
            return None;
        }
        let ReadDone { ticket, result } = done;
        let handled = self.executor.complete(&ticket, result, now);
        self.on_handled(&ticket.session_id, &ticket.turn_id, handled);
        Some(ticket.session_id)
    }

    /// Shows what answering a call produced: its card, its draft, or the turn's limit.
    fn on_handled(&mut self, session_id: &str, turn_id: &str, handled: Handled) {
        match handled {
            Handled::Asking(card) => {
                self.cards.insert(card.call_id.clone(), *card);
            }
            Handled::AskingRun(card) => {
                let transcript = self.transcripts.entry(card.session_id.clone()).or_default();
                match transcript.run_mut(&card.call_id) {
                    Some((_, shown)) => *shown = RunShown::Asking,
                    None => transcript.push_row(
                        Some(turn_id.to_owned()),
                        Item::Run {
                            card: card.clone(),
                            shown: RunShown::Asking,
                        },
                    ),
                }
                self.runs.insert(card.call_id.clone(), *card);
            }
            Handled::Drafted(draft) => {
                let transcript = self.transcripts.entry(draft.session_id).or_default();
                transcript.push_row(
                    Some(turn_id.to_owned()),
                    Item::Command {
                        command: draft.command,
                        reason: draft.reason,
                    },
                );
            }
            Handled::Proposed(proposal) => {
                let transcript = self
                    .transcripts
                    .entry(proposal.session_id.clone())
                    .or_default();
                transcript.push_row(
                    Some(turn_id.to_owned()),
                    Item::Task {
                        proposal,
                        withdrawn: false,
                    },
                );
            }
            Handled::Answered(Some(kind)) => {
                if let Some(notice) = turn_notice(kind) {
                    self.limit_reached(session_id, turn_id, notice);
                }
            }
            _ => {}
        }
    }

    /// The runtime asks for an approval. For an `arcnix.*` content read whose outcome is unknown,
    /// the re-run card: its intent is frozen from the request after checking it belongs to this
    /// connection, the session's registered tools and its running turn. Anything else is declined,
    /// and the person is told.
    fn on_approval(&mut self, session_id: &str, params: &Value, now: Instant) {
        let Some(approval_id) = params
            .get("approval_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        match self.rerun_of(session_id, params) {
            Ok((rerun, args)) => {
                let card = RerunCard {
                    approval_id: approval_id.to_owned(),
                    rerun,
                    args,
                    allowed: false,
                    until: now + RERUN_TTL,
                };
                self.reruns.insert(approval_id.to_owned(), card);
            }
            Err(message) => {
                self.respond(session_id, approval_id, false);
                self.note(
                    session_id,
                    params.get("turn_id").and_then(Value::as_str),
                    message,
                );
            }
        }
    }

    fn rerun_of(
        &self,
        session_id: &str,
        params: &Value,
    ) -> Result<(executor::Rerun, Value), &'static str> {
        let host_tool = params
            .pointer("/typed_details/host_tool")
            .ok_or(OTHER_APPROVAL)?;
        let text = |value: &Value, key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .ok_or(UNMATCHED_RERUN)
        };
        let turn_id = text(params, "turn_id")?;
        let tool = text(host_tool, "tool")?;
        let tool_call_id = text(host_tool, "tool_call_id")?;
        let args = host_tool
            .get("args")
            .filter(|args| args.is_object())
            .ok_or(UNMATCHED_RERUN)?;
        let content = self.ticket(session_id).is_some_and(|ticket| {
            let class = ticket.tools.get(&tool);
            // A command allowed to repeat still opens its own card, which warns.
            matches!(class, Some(ToolClass::Content | ToolClass::Change))
        });
        let ambiguous = self.reruns.values().any(|card| {
            card.rerun.session_id == session_id && card.rerun.tool_call_id == tool_call_id
        });
        if text(host_tool, "calling_session_id")? != session_id
            || !content
            || self.running.get(session_id) != Some(&turn_id)
            || ambiguous
            || super::args::parse(&tool, args).is_err()
        {
            return Err(UNMATCHED_RERUN);
        }
        let rerun = executor::Rerun {
            generation: self.generation(),
            session_id: session_id.to_owned(),
            turn_id,
            tool_call_id,
            tool,
            args_digest: args_digest(args),
        };
        Ok((rerun, args.clone()))
    }

    /// The person's answer to a re-run card. Allowing lets one matching call through, which still
    /// asks before anything it reads is sent. Returns whether the card was open. A card whose time
    /// ran out at `now` is declined as expired, whatever the answer, even if no sweep ran since.
    pub fn rerun(&mut self, approval_id: &str, allow: bool, now: Instant) -> bool {
        self.expire_reruns(now);
        let Some(card) = self.reruns.get(approval_id).filter(|card| !card.allowed) else {
            return false;
        };
        let session_id = card.rerun.session_id.clone();
        // The host checked the session's binding first; the call that follows is bound again.
        if allow {
            let rerun = card.rerun.clone();
            self.executor.allow_rerun(rerun);
            if let Some(card) = self.reruns.get_mut(approval_id) {
                card.allowed = true;
                card.until = now + RERUN_DISPATCH;
            }
        } else {
            self.reruns.remove(approval_id);
        }
        self.respond(&session_id, approval_id, allow);
        true
    }

    /// Ends the re-run intents `matching` selects: an open card is declined, an allowed repeat is
    /// forgotten. The worker alone ends them: on expiry, at the end of their turn, and when their
    /// session, SSH connection or runtime connection goes.
    fn end_reruns(&mut self, matching: impl Fn(&RerunCard) -> bool) {
        let ended: Vec<String> = self
            .reruns
            .values()
            .filter(|card| matching(card))
            .map(|card| card.approval_id.clone())
            .collect();
        for approval_id in ended {
            self.end_rerun(&approval_id);
        }
    }

    fn end_rerun(&mut self, approval_id: &str) {
        let Some(card) = self.reruns.remove(approval_id) else {
            return;
        };
        if card.allowed {
            self.executor.forget_rerun(&card.rerun);
        } else {
            self.respond(&card.rerun.session_id, approval_id, false);
        }
    }

    fn respond(&self, session_id: &str, approval_id: &str, approve: bool) {
        let decision = if approve { "approve" } else { "deny" };
        // Written without waiting: the runtime's answer arrives as an event.
        let _ = self.connection.begin(
            "approval/respond",
            json!({"session_id": session_id, "approval_id": approval_id, "decision": decision}),
        );
    }

    fn note(&mut self, session_id: &str, turn_id: Option<&str>, message: &str) {
        let turn = turn_id
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .or_else(|| self.running.get(session_id).cloned());
        self.transcripts
            .entry(session_id.to_owned())
            .or_default()
            .push_row(turn, Item::Notice(message.to_owned()));
    }

    /// The re-run cards waiting for the person.
    pub fn reruns(&self) -> impl Iterator<Item = &RerunCard> {
        self.reruns.values().filter(|card| !card.allowed)
    }

    pub fn transcript(&self, session_id: &str) -> Option<&Transcript> {
        self.transcripts.get(session_id)
    }

    /// Every opened session, with its server.
    pub fn sessions(&self) -> Vec<(String, String)> {
        self.bound
            .iter()
            .map(|(session, bound)| (session.clone(), bound.server.clone()))
            .collect()
    }

    /// The server a session was opened or shown for.
    pub fn server_of(&self, session_id: &str) -> Option<String> {
        self.bound.get(session_id).map(|bound| bound.server.clone())
    }

    /// The sessions opened for a server.
    pub fn sessions_of(&self, server: &str) -> Vec<String> {
        self.bound
            .iter()
            .filter(|(_, bound)| bound.server == server)
            .map(|(session, _)| session.clone())
            .collect()
    }

    pub fn running(&self, session_id: &str) -> Option<&str> {
        self.running.get(session_id).map(String::as_str)
    }

    pub fn cards(&self) -> impl Iterator<Item = &Card> {
        self.cards.values()
    }

    pub fn questions(&self) -> impl Iterator<Item = &Question> {
        self.questions.values()
    }

    /// The drafts offered for a conversation.
    pub fn drafts<'a>(&'a self, conversation: &'a str) -> impl Iterator<Item = &'a Draft> {
        self.ledger.offered(conversation)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::super::canonical::args_digest;
    use super::super::conversations::Opening;
    use super::super::reader::tests::{Gate, until};
    use super::super::session::tests::{
        Answer, Asked, World, all_tools, faithful, methods, runtime,
    };
    use super::*;

    struct Host;
    impl ToolHost for Host {
        fn fetch(&self, _: &executor::Fetch<'_>) -> Result<Value, String> {
            Ok(json!({"lines": ["listen 80;"], "version": "v1"}))
        }
        fn known_secrets(&self, _: &executor::Identity, _: Option<u64>) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn current_secrets(&self, _: &executor::Identity) -> Option<Vec<String>> {
            Some(Vec::new())
        }
    }

    /// F1: a new turn carries the context block as a second text item after the person's text,
    /// without names and paths; the transcript keeps
    /// what was sent, for the chips. A steer carries no block, and the person's text read back
    /// from the runtime is split from the block again.
    #[test]
    fn a_turn_carries_its_context_block() {
        use super::super::context_block::{Context, HEADER};
        let mut world = World::new();
        let (mut worker, asked) = opened(&mut world, Box::new(faithful));
        let a = world.a.clone();
        let permitted = all_tools();
        let ticket = worker.ticket(&a).unwrap();
        let context = Context {
            place: None,
            system: Some("Linux".into()),
            window: Some("monitor".into()),
            service: Some("syncthing@alice.service".into()),
            server: Some("web-01".into()),
            account: Some("deploy".into()),
            path: Some("/etc/nginx".into()),
            accounts: Some(Vec::new()),
        };
        let Sent::Turn(turn) = worker
            .send_with(
                &checks(&world, &permitted),
                &ticket,
                "Why is nginx down?",
                Vec::new(),
                Some(context.clone()),
            )
            .unwrap()
        else {
            panic!("a new turn")
        };
        // The part of the service's name that may name a person is the placeholder the copilot can
        // use in its calls.
        let name = worker.executor.conceal_name(&a, "alice").unwrap();
        let expected = Context {
            system: context.system.clone(),
            window: context.window.clone(),
            service: Some(format!("syncthing@{name}.service")),
            ..Context::default()
        };
        let started = written(&asked, "turn/start");
        let input = started[0]["input"].as_array().unwrap();
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["text"], "Why is nginx down?");
        let block = input[1]["text"].as_str().unwrap();
        assert!(block.starts_with(HEADER));
        assert_eq!(block, expected.text());
        for name in ["web-01", "/etc", "deploy", "alice"] {
            assert!(!block.contains(name), "{block}");
        }
        let transcript = worker.transcript(&a).unwrap();
        assert!(transcript.items().contains(&Item::Context {
            turn_id: turn.clone(),
            context: expected.clone(),
        }));

        // A steer carries none.
        worker
            .send_with(
                &checks(&world, &permitted),
                &ticket,
                "and now?",
                Vec::new(),
                Some(context),
            )
            .unwrap();
        let steered = written(&asked, "turn/steer");
        assert!(
            !steered
                .iter()
                .any(|params| params.to_string().contains(HEADER))
        );

        // Read back from the runtime, the person's text and the block come apart again.
        let mut fresh = Transcript::default();
        fresh.apply(&envelope(
            &a,
            &turn,
            1,
            "user_message",
            json!({"text": format!("Why is nginx down?\n{}", expected.text())}),
        ));
        assert_eq!(
            fresh.items(),
            [
                Item::User {
                    turn_id: turn.clone(),
                    text: "Why is nginx down?".into(),
                    confirmed: true,
                },
                Item::Context {
                    turn_id: turn,
                    context: expected,
                },
            ]
        );
    }

    /// A host whose connection holds the secret `s3cret`.
    struct SecretHost;
    impl ToolHost for SecretHost {
        fn fetch(&self, _: &executor::Fetch<'_>) -> Result<Value, String> {
            Ok(json!({}))
        }
        fn known_secrets(&self, _: &executor::Identity, _: Option<u64>) -> Option<Vec<String>> {
            Some(vec!["s3cret".into()])
        }
        fn current_secrets(&self, _: &executor::Identity) -> Option<Vec<String>> {
            Some(vec!["s3cret".into()])
        }
    }

    /// F1, enforced by the worker itself: the block carries no name, account or path even when the
    /// desktop put them in; and a field holding a secret of the server's connection is left out,
    /// not masked.
    #[test]
    fn the_worker_bounds_the_block_it_is_given() {
        use super::super::context_block::Context;
        let mut world = World::new();
        let (connection, asked) = runtime(Box::new(faithful));
        let mut worker = Worker::new(Arc::new(connection), &world.snapshot, Arc::new(SecretHost));
        let a = world.a.clone();
        let tools = all_tools();
        let bound = bound(&world);
        worker
            .open(&mut world.index, &a, bound, host_identity(), tools.clone())
            .unwrap();
        let ticket = worker.ticket(&a).unwrap();
        let given = Context {
            place: None,
            system: Some("Linux".into()),
            window: Some("files".into()),
            service: Some("s3cret.service".into()),
            server: Some("web-01".into()),
            account: Some("deploy".into()),
            path: Some("/etc/nginx".into()),
            accounts: Some(Vec::new()),
        };
        worker
            .send_with(
                &checks(&world, &tools),
                &ticket,
                "Hi",
                Vec::new(),
                Some(given),
            )
            .unwrap();
        let started = written(&asked, "turn/start");
        let block = started[0]["input"][1]["text"].as_str().unwrap();
        let sent = Context {
            system: Some("Linux".into()),
            window: Some("files".into()),
            ..Context::default()
        };
        assert_eq!(block, sent.text());
        for name in ["web-01", "deploy", "/etc", "s3cret"] {
            assert!(!block.contains(name), "{block}");
        }
    }

    /// History: a saved conversation is rebuilt from `session/hydrate` in the pinned runtime's
    /// shape. The person's text comes apart from its context block, replies and reasoning are
    /// shown, a reply's tool calls show with the outcome the runtime kept, tool results are not
    /// shown, rows the runtime left out are said, and the threads' sequences in the answer are
    /// not applied again when replayed live.
    /// A message read back from the runtime, as `turn/start` joined its text items: the person's
    /// text, then each attachment, then the context block. Each comes apart again.
    #[test]
    fn a_message_with_attachments_reads_back_apart() {
        use super::super::attachments::{Attachment, Source};
        use super::super::context_block::Context;
        let identity: Identity = serde_json::from_value(json!("sha256:a")).unwrap();
        let attached = Attachment::prepare(
            Source::Logs,
            "journal",
            "nginx: bind() failed",
            &super::super::redaction::Redactor::new([]),
            identity,
            "r",
        );
        let block = Context {
            window: Some("monitor".into()),
            ..Context::default()
        };
        let content = format!(
            "What failed?\n{}\n{}",
            attached.text().unwrap(),
            block.text()
        );
        let answer = json!({"messages": [
            {"seq": 1, "role": "user", "turn_id": "T1", "content": content}
        ]});
        let transcript = Transcript::hydrated(&answer).unwrap();
        assert_eq!(
            transcript.items(),
            [
                Item::User {
                    turn_id: "T1".into(),
                    text: "What failed?".into(),
                    confirmed: true,
                },
                Item::Attached {
                    turn_id: "T1".into(),
                    attachments: vec![attached.sent()],
                },
                Item::Context {
                    turn_id: "T1".into(),
                    context: block,
                },
            ]
        );
    }

    #[test]
    fn a_saved_conversation_is_rebuilt_from_the_runtime() {
        use super::super::context_block::Context;
        let block = Context {
            system: Some("Linux".into()),
            window: Some("terminal".into()),
            ..Context::default()
        };
        let answer = json!({
            "session_id": "S",
            "cursor": {"stream": "S", "seq": 40},
            "messages": [
                {"__octos_preview_omitted__": {"count": 3, "head_kept": 0, "tail_kept": 5}},
                {"seq": 3, "role": "user", "turn_id": "T1", "thread_id": "T1",
                 "content": format!("Why is nginx down?\n{}", block.text()),
                 "persisted_at": "2026-12-18T00:00:00Z"},
                {"seq": 4, "role": "assistant", "thread_id": "T1", "content": "",
                 "reasoning_content": "Check the service.", "message_id": "m4",
                 "tool_calls": [
                     {"tool_call_id": "c1", "tool_name": "arcnix.server.processes"},
                     {"tool_call_id": "c2", "tool_name": "arcnix.files.read"},
                     {"tool_call_id": "c3", "tool_name": "arcnix.logs.read"}],
                 "persisted_at": "2026-12-18T00:00:01Z"},
                {"seq": 5, "role": "tool", "thread_id": "T1", "tool_call_id": "c1",
                 "content": "TOOL-RESULT-MARK", "is_error": false,
                 "persisted_at": "2026-12-18T00:00:02Z"},
                {"seq": 6, "role": "tool", "thread_id": "T1", "tool_call_id": "c2",
                 "content": "host:declined", "is_error": true,
                 "persisted_at": "2026-12-18T00:00:02Z"},
                {"seq": 7, "role": "assistant", "thread_id": "T1", "message_id": "m7",
                 "content": "nginx is stopped.", "persisted_at": "2026-12-18T00:00:03Z"},
                {"seq": 8, "role": "system", "content": "ignored",
                 "persisted_at": "2026-12-18T00:00:03Z"},
            ],
            "projection_thread_sequences": {"T1": 12},
        });
        let mut transcript = Transcript::hydrated(&answer).unwrap();
        let tool = |id: &str, name: &str, ended: &str| Item::Tool {
            tool_call_id: id.into(),
            name: name.into(),
            ended: Some(ended.into()),
            duration_ms: None,
        };
        assert_eq!(
            transcript.items(),
            [
                Item::Notice(HYDRATE_OMITTED.into()),
                Item::User {
                    turn_id: "T1".into(),
                    text: "Why is nginx down?".into(),
                    confirmed: true,
                },
                Item::Context {
                    turn_id: "T1".into(),
                    context: block,
                },
                Item::Thinking {
                    turn_id: "T1".into(),
                    text: "Check the service.".into(),
                },
                tool("c1", "arcnix.server.processes", "complete"),
                tool("c2", "arcnix.files.read", "error"),
                tool("c3", "arcnix.logs.read", RESTORED),
                Item::Reply {
                    segment: "m7".into(),
                    text: "nginx is stopped.".into(),
                    done: true,
                },
            ]
        );
        assert!(!format!("{:?}", transcript.items()).contains("TOOL-RESULT-MARK"));
        let replayed = envelope(
            "S",
            "T1",
            12,
            "assistant_persisted",
            json!({
                "assistant_segment_id": "m7", "text": "nginx is stopped."
            }),
        );
        assert_eq!(transcript.apply(&replayed), Applied::Duplicate);
        let next = envelope(
            "S",
            "T1",
            13,
            "turn_terminal",
            json!({"outcome": "completed"}),
        );
        assert!(matches!(transcript.apply(&next), Applied::Applied(_)));

        assert!(Transcript::hydrated(&json!({"session_id": "S"})).is_err());
        assert!(Transcript::hydrated(&json!({"messages": [{"content": "x"}]})).is_err());
        assert_eq!(
            Transcript::hydrated(&json!({"messages": []})).unwrap(),
            Transcript::default()
        );
    }

    /// A host whose server connection the test drops or replaces: `None` while there is no live
    /// connection, otherwise the secrets of the one there is.
    struct Live(std::sync::Mutex<Option<Vec<String>>>);
    impl Live {
        fn set(&self, secrets: Option<&[&str]>) {
            *self.0.lock().unwrap() =
                secrets.map(|secrets| secrets.iter().map(|s| (*s).to_owned()).collect());
        }
    }
    impl ToolHost for Live {
        fn fetch(&self, _: &executor::Fetch<'_>) -> Result<Value, String> {
            Ok(json!({}))
        }
        fn known_secrets(&self, _: &executor::Identity, _: Option<u64>) -> Option<Vec<String>> {
            self.0.lock().unwrap().clone()
        }
        fn current_secrets(&self, _: &executor::Identity) -> Option<Vec<String>> {
            self.0.lock().unwrap().clone()
        }
    }

    fn sent_context() -> super::super::context_block::Context {
        super::super::context_block::Context {
            system: Some("Linux".into()),
            window: Some("files".into()),
            service: Some("demo-pa55word.service".into()),
            ..Default::default()
        }
    }

    /// F1 (R-2 review 3): when the server's connection went away before the message is sent, there
    /// are no secrets to redact the block with, so the turn goes without it: the person's text
    /// only, still through the usual checks, and no chips. A live connection that holds no secret
    /// (`Some` of none) still sends it: see [`a_turn_carries_its_context_block`].
    #[test]
    fn without_a_live_connection_the_block_is_left_out() {
        let mut world = World::new();
        let live = Arc::new(Live(std::sync::Mutex::new(Some(vec!["pa55word".into()]))));
        let (mut worker, asked) = opened_with(&mut world, Box::new(faithful), Arc::clone(&live));
        let a = world.a.clone();
        let permitted = all_tools();
        let ticket = worker.ticket(&a).unwrap();
        live.set(None);
        let Sent::Turn(turn) = worker
            .send_with(
                &checks(&world, &permitted),
                &ticket,
                "Why is nginx down?",
                Vec::new(),
                Some(sent_context()),
            )
            .unwrap()
        else {
            panic!("a new turn")
        };
        let started = written(&asked, "turn/start");
        let input = started[0]["input"].as_array().unwrap();
        assert_eq!(input.len(), 1, "{input:?}");
        assert_eq!(input[0]["text"], "Why is nginx down?");
        let items = worker.transcript(&a).unwrap().items();
        assert!(
            !items
                .iter()
                .any(|item| matches!(item, Item::Context { .. })),
            "{items:?}"
        );
        assert!(
            items
                .iter()
                .any(|item| matches!(item, Item::User { turn_id, .. } if *turn_id == turn))
        );
    }

    /// F1 (R-2 review 3): the block is redacted with the secrets of the connection there is when it
    /// is sent, not when the panel built it: a connection replaced in between (a reconnect with
    /// another password) is the one whose secrets are left out, and a field left out is not among
    /// the chips the transcript keeps.
    #[test]
    fn the_block_is_redacted_for_the_connection_it_is_sent_on() {
        let mut world = World::new();
        let live = Arc::new(Live(std::sync::Mutex::new(Some(vec!["old-login".into()]))));
        let (mut worker, asked) = opened_with(&mut world, Box::new(faithful), Arc::clone(&live));
        let a = world.a.clone();
        let permitted = all_tools();
        let ticket = worker.ticket(&a).unwrap();
        live.set(Some(&["pa55word"]));
        let Sent::Turn(turn) = worker
            .send_with(
                &checks(&world, &permitted),
                &ticket,
                "Why is nginx down?",
                Vec::new(),
                Some(sent_context()),
            )
            .unwrap()
        else {
            panic!("a new turn")
        };
        let started = written(&asked, "turn/start");
        let block = started[0]["input"][1]["text"].as_str().unwrap();
        assert!(!block.contains("pa55word"), "{block}");
        let expected = super::super::context_block::Context {
            service: None,
            ..sent_context()
        };
        assert_eq!(block, expected.text());
        assert!(
            worker
                .transcript(&a)
                .unwrap()
                .items()
                .contains(&Item::Context {
                    turn_id: turn,
                    context: expected,
                })
        );
    }

    /// A server whose SSH connection runs no commands and offers no files (a Git-only host).
    struct GitOnlyHost;
    impl ToolHost for GitOnlyHost {
        fn fetch(&self, read: &executor::Fetch<'_>) -> Result<Value, String> {
            use super::super::args::Needs;
            match read.args.needs() {
                Needs::Files => Err(super::super::server_reads::NO_FILES.into()),
                _ => Err(super::super::server_reads::NO_SHELL.into()),
            }
        }
        fn known_secrets(&self, _: &executor::Identity, _: Option<u64>) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn current_secrets(&self, _: &executor::Identity) -> Option<Vec<String>> {
            Some(Vec::new())
        }
    }

    /// Reads of a server whose connection offers neither commands nor files are answered
    /// `shell_unavailable` and `sftp_unavailable`, whose messages tell the model not to try
    /// again, and the person gets one notice a turn, for the first.
    #[test]
    fn a_server_without_a_shell_is_said_once_a_turn() {
        let mut world = World::new();
        let (mut worker, asked) =
            opened_with(&mut world, Box::new(faithful), Arc::new(GitOnlyHost));
        let a = world.a.clone();
        let permitted = all_tools();
        let ticket = worker.ticket(&a).unwrap();
        let Sent::Turn(turn) = worker
            .send(&checks(&world, &permitted), &ticket, "Check the disks")
            .unwrap()
        else {
            panic!("a new turn")
        };
        let g = worker.generation();
        let tools = [
            ("arcnix.server.disks", json!({})),
            ("arcnix.files.list", json!({"path": "/"})),
            ("arcnix.server.disks", json!({})),
        ];
        for (n, (name, args)) in tools.into_iter().enumerate() {
            let call = json!({
                "call_id": format!("call-{n}"), "session_id": a, "turn_id": turn,
                "tool_call_id": format!("tc-{n}"), "name": name,
                "args_digest": args_digest(&args), "args": args, "tools_version": 1,
                "confirm_required": name == "arcnix.files.list", "timeout_ms": 180_000,
            });
            worker.on_event(&mut world.index, inbound(g, "peer/tool/call", call));
            for _ in 0..200 {
                worker.finish_reads(Instant::now());
                if written(&asked, "peer/tool/result").len() > n {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let results = arrived(&asked, "peer/tool/result", 3);
        assert_eq!(results.len(), 3);
        let kinds: Vec<_> = results.iter().map(|r| r["error"]["kind"].clone()).collect();
        assert_eq!(
            kinds,
            ["shell_unavailable", "sftp_unavailable", "shell_unavailable"]
        );
        for result in &results {
            assert!(
                result["error"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("Do not call")),
                "{result}"
            );
        }
        let transcript = worker.transcript(&a).unwrap();
        let notices = transcript
            .items()
            .iter()
            .filter(|item| matches!(item, Item::Notice(_)))
            .collect::<Vec<_>>();
        assert_eq!(notices, [&Item::Notice(NO_SHELL_NOTICE.into())]);
    }

    fn host_identity() -> executor::Identity {
        executor::Identity {
            server: "server-1".into(),
            account: "deploy".into(),
            ssh_generation: Some(1),
            authenticated: Some(super::super::servers::Identity::from_digest(
                "authenticated",
            )),
        }
    }

    fn bound(world: &World) -> Bound {
        Bound {
            conversation: world.a.clone(),
            server: "server-1".into(),
            account: "deploy".into(),
            place: Place::Server,
        }
    }

    /// A worker on a scripted runtime, with conversation A opened with every M1 tool.
    fn opened(world: &mut World, answer: Answer) -> (Worker<Host>, Asked) {
        opened_with(world, answer, Arc::new(Host))
    }

    fn opened_with<T: ToolHost>(
        world: &mut World,
        answer: Answer,
        host: Arc<T>,
    ) -> (Worker<T>, Asked) {
        let (connection, asked) = runtime(answer);
        let mut worker = Worker::new(Arc::new(connection), &world.snapshot, host);
        let a = world.a.clone();
        let bound = bound(world);
        worker
            .open(&mut world.index, &a, bound, host_identity(), all_tools())
            .unwrap();
        (worker, asked)
    }

    fn checks<'a>(world: &'a World, permitted: &'a BTreeMap<String, ToolClass>) -> Checks<'a> {
        Checks {
            snapshot: &world.snapshot,
            layout: &world.layout,
            settings: &world.settings,
            index: &world.index,
            identity: &world.identity,
            permitted,
        }
    }

    fn inbound(generation: u64, method: &str, params: Value) -> Event {
        Event::Inbound(Inbound {
            generation,
            seq: 0,
            method: method.into(),
            params,
            id: None,
            received: std::time::Instant::now(),
        })
    }

    fn envelope(session: &str, turn: &str, seq: u64, kind: &str, data: Value) -> Value {
        json!({
            "session_id": session, "thread_id": turn, "turn_id": turn, "seq": seq,
            "cursor": {"stream": session, "seq": 100 + seq},
            "payload": {"type": kind, "data": data},
        })
    }

    fn written(asked: &Asked, method: &str) -> Vec<Value> {
        asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, params)| params.clone())
            .collect()
    }

    /// What was written without waiting for its answer, once `count` requests arrived.
    fn arrived(asked: &Asked, method: &str, count: usize) -> Vec<Value> {
        for _ in 0..200 {
            if written(asked, method).len() >= count {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        written(asked, method)
    }

    #[test]
    fn persisted_message_identity_and_live_cards_survive_recovery_in_order() {
        let mut transcript = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        let frame = |seq, kind: &str, data| {
            let mut event = envelope("S", "turn", seq, kind, data);
            event["thread_id"] = json!("parent");
            event
        };
        transcript.apply(&frame(1, "user_message", json!({"text":"Inspect"})));
        transcript.apply(&frame(
            2,
            "tool_start",
            json!({"tool_call_id":"c1", "name":"inspect"}),
        ));
        transcript.push_row(
            Some("turn".into()),
            Item::Command {
                command: "pwd".into(),
                reason: "Inspect".into(),
            },
        );
        transcript.apply(&frame(
            3,
            "assistant_delta",
            json!({
                "text":"An", "assistant_segment_id":"parent:assistant:iteration:2"
            }),
        ));
        transcript.apply(&frame(
            4,
            "assistant_persisted",
            json!({
                "text":"Answer", "assistant_segment_id":"parent:assistant:iteration:2",
                "meta":{"message_id":"m-77","persisted_at":"2026-12-18T00:00:02Z"}
            }),
        ));
        let history = json!({
            "messages":[
                {"seq":5, "thread_id":"parent", "turn_id":"turn", "role":"user", "content":"Inspect"},
                {"seq":6, "thread_id":"parent", "role":"assistant", "message_id":"m-76",
                 "tool_calls":[{"tool_call_id":"c1","tool_name":"inspect"}]},
                {"seq":7, "thread_id":"parent", "role":"assistant", "message_id":"m-77","content":"Answer"}
            ],
            "projection_thread_sequences":{"parent":4}
        });
        let restored = transcript.recover(&history, None).unwrap();
        assert!(matches!(restored.items(), [
            Item::User {..}, Item::Tool {ended:Some(status),..}, Item::Command {..},
            Item::Reply {segment,text,done:true}
        ] if status == RESTORED && segment == "m-77" && text == "Answer"));
    }

    #[test]
    fn omitted_prompt_keeps_its_chips_and_repeated_steers_keep_their_occurrences() {
        let mut transcript = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        let context = super::super::context_block::Context::default();
        transcript.sent("T", "Prompt", &[], Some(&context));
        for seq in 1..=3 {
            let text = if seq == 1 { "Prompt" } else { "Steer" };
            transcript.apply(&envelope(
                "S",
                "T",
                seq,
                "user_message",
                json!({"text":text}),
            ));
        }
        let history = json!({"messages":[
            {"__octos_preview_omitted__":{"head_kept":0, "tail_kept":3,"count":1}},
            {"seq":1, "role":"user", "thread_id":"T", "content":"Steer"},
            {"seq":2, "role":"user", "thread_id":"T", "content":"Steer"},
            {"seq":3, "role":"assistant", "thread_id":"T", "content":"Answer", "message_id":"m"}
        ]});
        let restored = transcript.recover(&history, None).unwrap();
        assert!(matches!(restored.items(), [
            Item::Notice(_), Item::User {text:prompt,..}, Item::Context {..},
            Item::User {text:first,..}, Item::User {text:second,..}, Item::Reply {..}
        ] if prompt == "Prompt" && first == "Steer" && second == "Steer"));
    }

    #[test]
    fn the_replayed_tail_cannot_match_a_head_row_in_the_same_turn() {
        for next_turn in [false, true] {
            let mut live = Transcript {
                hydration: Hydration::Failed(Box::default()),
                ..Transcript::default()
            };
            if next_turn {
                live.apply(&envelope(
                    "S",
                    "T",
                    1,
                    "tool_start",
                    json!({"tool_call_id":"c0","name":"known"}),
                ));
                live.apply(&envelope(
                    "S",
                    "T",
                    2,
                    "reasoning_delta",
                    json!({"text":"Checking"}),
                ));
            }
            live.apply(&envelope(
                "S",
                "T",
                3,
                "tool_start",
                json!({"tool_call_id":"c1","name":"first"}),
            ));
            live.apply(&envelope(
                "S",
                "T",
                4,
                "reasoning_delta",
                json!({"text":if next_turn {"Checking"} else {"Checking logs"}}),
            ));
            let tail = if next_turn {
                json!({"role":"user","thread_id":"U","content":"Later"})
            } else {
                json!({"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Done"})
            };
            let history = json!({"messages":[
                {"role":"assistant","thread_id":"T","tool_calls":[{"tool_call_id":"c0","tool_name":"known"}]},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","tool_calls":[{"tool_call_id":"cx","tool_name":"next"}]},
                {"__octos_preview_omitted__":{"count":1,"head_kept":2,"tail_kept":1}},tail
            ]});
            let restored = live.recover(&history, None).unwrap();
            let calls: Vec<_> = restored
                .items()
                .iter()
                .filter_map(|row| match row {
                    Item::Tool { tool_call_id, .. } => Some(tool_call_id.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(calls, ["c0", "cx", "c1"]);
            assert_eq!(
                restored
                    .items()
                    .iter()
                    .filter(|r| matches!(r, Item::Thinking { .. }))
                    .count(),
                2
            );
        }
    }

    #[test]
    fn the_last_of_several_missing_calls_starts_the_retained_tail() {
        for (closing, interrupted) in [(false, true), (false, false), (true, false)] {
            let mut live = Transcript {
                hydration: Hydration::Failed(Box::default()),
                ..Transcript::default()
            };
            live.apply(&envelope(
                "S",
                "T",
                1,
                "tool_start",
                json!({"tool_call_id":"c0","name":"first"}),
            ));
            if closing {
                live.apply(&envelope(
                    "S",
                    "T",
                    2,
                    "assistant_delta",
                    json!({"assistant_segment_id":"s1","text":"Inspecting"}),
                ));
            } else {
                live.apply(&envelope(
                    "S",
                    "T",
                    2,
                    "reasoning_delta",
                    json!({"text":"Checking"}),
                ));
            }
            live.apply(&envelope(
                "S",
                "T",
                3,
                "tool_start",
                json!({"tool_call_id":"c1","name":"second"}),
            ));
            if !interrupted {
                live.apply(&envelope(
                    "S",
                    "T",
                    4,
                    "reasoning_delta",
                    json!({"text":"Checking"}),
                ));
            }
            let mut answer = json!({"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Done"});
            if closing {
                live.apply(&envelope(
                    "S",
                    "T",
                    5,
                    "assistant_delta",
                    json!({"assistant_segment_id":"s2","text":"Inspecting"}),
                ));
                live.apply(&envelope(
                    "S",
                    "T",
                    6,
                    "tool_start",
                    json!({"tool_call_id":"c2","name":"third"}),
                ));
                answer["content"] = json!("Inspecting");
                answer["tool_calls"] = json!([{"tool_call_id":"c2","tool_name":"third"}]);
            }
            let restored = live
                .recover(
                    &json!({"messages":[
                        {"__octos_preview_omitted__":{"count":2,"head_kept":0,"tail_kept":1}},answer
                    ]}),
                    None,
                )
                .unwrap();
            assert!(matches!(restored.items(),[
                Item::Notice(_), Item::Tool {tool_call_id:first,..}, _, Item::Tool {tool_call_id:second,..},
                Item::Thinking {text,..}, Item::Reply {..}, ..
            ] if first=="c0" && second=="c1" && text=="Checking logs"));
            assert_eq!(restored.items().len(), if closing { 7 } else { 6 });
        }
    }

    #[test]
    fn a_missing_call_in_the_tail_cannot_claim_an_identical_head_match() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        for (seq, (kind, data)) in [
            ("tool_start", json!({"tool_call_id":"c0","name":"known"})),
            ("reasoning_delta", json!({"text":"Checking logs"})),
            ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
            ("reasoning_delta", json!({"text":"Checking logs"})),
        ]
        .into_iter()
        .enumerate()
        {
            live.apply(&envelope("S", "T", seq as u64 + 1, kind, data));
        }
        let history = json!({"messages":[
            {"role":"assistant","thread_id":"T","tool_calls":[{"tool_call_id":"c0","tool_name":"known"}]},
            {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","tool_calls":[{"tool_call_id":"cx","tool_name":"next"}]},
            {"__octos_preview_omitted__":{"count":1,"head_kept":2,"tail_kept":1}},
            {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Done"}
        ]});
        let restored = live.recover(&history, None).unwrap();
        assert!(matches!(restored.items(),[
            Item::Tool {..}, Item::Thinking {..}, Item::Tool {tool_call_id:earlier,..}, Item::Notice(_),
            Item::Tool {tool_call_id:later,..}, Item::Thinking {..}, Item::Reply {..}
        ] if earlier == "cx" && later == "c1"));
    }

    #[test]
    fn a_matching_closing_tool_bounds_the_gap() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        for (seq, (kind, data)) in [
            ("reasoning_delta", json!({"text":"Checking"})),
            (
                "assistant_delta",
                json!({"assistant_segment_id":"s","text":"Inspect"}),
            ),
            ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
            ("reasoning_delta", json!({"text":"Checking logs"})),
            ("tool_start", json!({"tool_call_id":"c2","name":"second"})),
        ]
        .into_iter()
        .enumerate()
        {
            live.apply(&envelope("S", "T", seq as u64 + 1, kind, data));
        }
        let history = json!({"messages":[
            {"__octos_preview_omitted__":{"count":2,"head_kept":0,"tail_kept":1}},
            {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Inspecting","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]}
        ]});
        let restored = live.recover(&history, None).unwrap();
        assert!(matches!(restored.items(),[
            Item::Notice(_),Item::Thinking {text:a,..},Item::Reply {text:b,..},Item::Tool {tool_call_id:first,..},
            Item::Thinking {text:c,..},Item::Reply {text:d,..}, Item::Tool {tool_call_id:second,..}
        ] if a == "Checking" && b == "Inspect" && c == "Checking logs" && d == "Inspecting" && first == "c1" && second == "c2"));
    }

    #[test]
    fn a_matched_call_before_an_omission_does_not_bound_the_next_gap() {
        for known in ["tool_start", "tool_end"] {
            let mut live = Transcript {
                hydration: Hydration::Failed(Box::default()),
                ..Transcript::default()
            };
            for (seq, (kind, data)) in [
                (known, json!({"tool_call_id":"c0","name":"known"})),
                ("reasoning_delta", json!({"text":"Checking"})),
                ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                ("reasoning_delta", json!({"text":"Checking logs"})),
            ]
            .into_iter()
            .enumerate()
            {
                live.apply(&envelope("S", "T", seq as u64 + 1, kind, data));
            }
            let history = json!({"messages":[
                {"role":"assistant","thread_id":"T","tool_calls":[{"tool_call_id":"c0","tool_name":"known"}]},
                {"__octos_preview_omitted__":{"count":2,"head_kept":1,"tail_kept":2}},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs again"}
            ]});
            let restored = live.recover(&history, None).unwrap();
            assert!(matches!(restored.items(),[
            Item::Tool {..},Item::Notice(_), Item::Thinking {text:a,..}, Item::Tool {tool_call_id:first,..},
            Item::Thinking {text:b,..}, Item::Tool {tool_call_id:second,..}, Item::Thinking {..}
        ] if a == "Checking" && b == "Checking logs" && first == "c1" && second == "c2"));
        }
    }

    #[test]
    fn the_first_eligible_text_consumes_the_missing_call_even_after_a_retained_tool() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        for (seq, (kind, data)) in [
            ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
            ("reasoning_delta", json!({"text":"Checking logs"})),
            (
                "assistant_delta",
                json!({"text":"nginx","assistant_segment_id":"s"}),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            live.apply(&envelope("S", "T", seq as u64 + 1, kind, data));
        }
        let history = json!({"messages":[
            {"role":"assistant","thread_id":"T","message_id":"a","content":"nginx","tool_calls":[{"tool_call_id":"c0","tool_name":"known"}]},
            {"__octos_preview_omitted__":{"count":2,"head_kept":1,"tail_kept":1}},
            {"role":"assistant","thread_id":"T","message_id":"b","reasoning_content":"Checking logs","content":"nginx"}
        ]});
        let restored = live.recover(&history, None).unwrap();
        assert!(matches!(restored.items(),[
            Item::Reply {..}, Item::Tool {tool_call_id:first,..}, Item::Notice(_),
            Item::Tool {tool_call_id:second,..}, Item::Thinking {..}, Item::Reply {..}
        ] if first == "c0" && second == "c1"));
    }

    #[test]
    fn the_final_answer_stays_last_when_identical_reasoning_surrounds_an_omitted_call() {
        for marker in [true, false] {
            for fragment in ["Checking logs", "Checking"] {
                let mut live = Transcript {
                    hydration: Hydration::Failed(Box::default()),
                    ..Transcript::default()
                };
                for (seq, (kind, data)) in [
                    ("reasoning_delta", json!({"text":fragment})),
                    ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                    ("reasoning_delta", json!({"text":fragment})),
                ]
                .into_iter()
                .enumerate()
                {
                    live.apply(&envelope("S", "T", seq as u64 + 1, kind, data));
                }
                let mut history = json!({"messages":[
                    {"__octos_preview_omitted__":{"count":2,"head_kept":0,"tail_kept":1}},
                    {"role":"assistant","thread_id":"T","message_id":"a","reasoning_content":"Checking logs","content":"Done"}
                ]});
                if !marker {
                    history["messages"].as_array_mut().unwrap().remove(0);
                }
                let restored = live.recover(&history, None).unwrap();
                assert!(
                    matches!(&restored.items()[usize::from(marker)..],[ Item::Thinking {..}, Item::Tool {..}, Item::Thinking {..}, Item::Reply {text,..}
        ] if text == "Done")
                );
            }
        }
    }

    #[test]
    fn a_missing_persisted_id_is_not_a_position_for_an_omitted_tool() {
        for count in [3, 4] {
            let mut live = Transcript {
                hydration: Hydration::Failed(Box::default()),
                ..Transcript::default()
            };
            for (seq, (kind, data)) in [
            ("reasoning_delta",json!({"text":"Checking"})),
            ("tool_start",json!({"tool_call_id":"c1","name":"first"})),
            ("assistant_persisted",json!({"assistant_segment_id":"s1","text":"Earlier","meta":{"message_id":"omitted"}})),
            ("reasoning_delta",json!({"text":"Checking logs"})),
        ].into_iter().take(count).enumerate() {
            live.apply(&envelope("S","T",seq as u64+1,kind,data));
        }
            let history = json!({"messages":[
                {"__octos_preview_omitted__":{"count":2,"head_kept":0,"tail_kept":2}},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs again"}
            ]});
            let restored = live.recover(&history, None).unwrap();
            assert!(matches!(restored.items(),[
            Item::Notice(_), Item::Thinking {text:a,..}, Item::Tool {tool_call_id:first,..},
            Item::Reply {text:earlier,..}, Item::Thinking {text:b,..}, Item::Tool {tool_call_id:second,..},
            Item::Thinking {text:c,..}
        ] if a == "Checking" && earlier == "Earlier" && b == "Checking logs" && c == "Checking logs again" && first == "c1" && second == "c2"));
        }
    }

    #[test]
    fn a_later_exact_match_cannot_pull_an_omitted_tool_past_a_retained_call() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        for (seq, (kind, data)) in [
            ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
            ("reasoning_delta", json!({"text":"Checking logs"})),
            (
                "assistant_delta",
                json!({"assistant_segment_id":"s","text":"nginx"}),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            live.apply(&envelope("S", "T", seq as u64 + 1, kind, data));
        }
        let saved = json!({"messages":[
            {"role":"assistant","thread_id":"T","message_id":"m1","reasoning_content":"Checking logs now","content":"nginx",
                "tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
            {"role":"assistant","thread_id":"T","message_id":"m2","reasoning_content":"Checking logs","content":"Done"}
        ]});
        let restored = live.recover(&saved, None).unwrap();
        assert!(matches!(restored.items(),[
            Item::Tool {tool_call_id:first,..}, Item::Thinking {text:a,..}, Item::Reply {text:answer,..},
            Item::Tool {tool_call_id:second,..}, Item::Thinking {text:b,..}, Item::Reply {text:last,..}
        ] if first == "c1" && a == "Checking logs now" && answer == "nginx" && second == "c2" && b == "Checking logs" && last == "Done"));
    }

    #[test]
    fn interrupted_replay_keeps_exact_reasoning_instead_of_two_partial_matches() {
        for marker in [true, false] {
            let mut live = Transcript {
                hydration: Hydration::Failed(Box::default()),
                ..Transcript::default()
            };
            live.apply(&envelope(
                "S",
                "T",
                1,
                "reasoning_delta",
                json!({"text":"Checking"}),
            ));
            live.apply(&envelope(
                "S",
                "T",
                2,
                "tool_start",
                json!({"tool_call_id":"c1","name":"first"}),
            ));
            live.apply(&envelope(
                "S",
                "T",
                3,
                "reasoning_delta",
                json!({"text":"Checking logs"}),
            ));
            let mut history = json!({"messages":[
                {"__octos_preview_omitted__":{"count":2,"head_kept":0,"tail_kept":2}},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs again"}
            ]});
            if !marker {
                history["messages"].as_array_mut().unwrap().remove(0);
            }
            let restored = live.recover(&history, None).unwrap();
            assert!(
                matches!(&restored.items()[usize::from(marker)..],[ Item::Thinking {text:a,..}, Item::Tool {tool_call_id:first,..},
            Item::Thinking {text:b,..}, Item::Tool {tool_call_id:second,..},
            Item::Thinking {text:c,..}
        ] if a == "Checking" && b == "Checking logs" && c == "Checking logs again" && first == "c1" && second == "c2")
            );
        }
    }

    #[test]
    fn omitted_reasoning_cannot_move_a_tool_past_a_later_call() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        for (seq, (kind, data)) in [
            ("reasoning_delta", json!({"text":"Checking"})),
            ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
            ("reasoning_delta", json!({"text":"Checking logs"})),
            ("tool_start", json!({"tool_call_id":"c2","name":"second"})),
            ("reasoning_delta", json!({"text":"Inspecting usage"})),
            ("assistant_persisted", json!({"text":"Answer","assistant_segment_id":"s","meta":{"message_id":"m","persisted_at":"2026-12-18T00:00:02Z"}})),
        ].into_iter().enumerate() {
            live.apply(&envelope("S","T",seq as u64 + 1,kind,data));
        }
        let history = json!({"messages":[
            {"__octos_preview_omitted__":{"count":2,"head_kept":0,"tail_kept":2}},
            {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
            {"role":"assistant","thread_id":"T","reasoning_content":"Inspecting usage","content":"Answer","message_id":"m"}
        ]});
        let restored = live.recover(&history, None).unwrap();
        assert!(matches!(restored.items(),[
            Item::Notice(_), Item::Thinking {text:a,..}, Item::Tool {tool_call_id:first,ended:Some(status),..},
            Item::Thinking {text:b,..}, Item::Tool {tool_call_id:second,..},
            Item::Thinking {text:c,..}, Item::Reply {..}
        ] if a == "Checking" && b == "Checking logs" && c == "Inspecting usage" && first == "c1" && second == "c2" && status == RESTORED));
    }

    #[test]
    fn a_later_fragment_cannot_hide_an_earlier_compatible_match() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        live.apply(&envelope(
            "S",
            "T",
            4,
            "reasoning_delta",
            json!({"text":"logs"}),
        ));
        live.apply(&envelope(
            "S",
            "T",
            5,
            "assistant_delta",
            json!({"assistant_segment_id":"s","text":"nginx"}),
        ));
        // The earlier reply can even be an exact text match. No tool
        // occurs in replay, so both ordered fragments should win.
        for earlier in ["nginx needs inspection", "nginx"] {
            let saved = json!({"messages":[
                {"role":"assistant","thread_id":"T","message_id":"m1","content":earlier,
                    "tool_calls":[{"tool_call_id":"c1","tool_name":"inspect"}]},
                {"role":"assistant","thread_id":"T","message_id":"m2","reasoning_content":"Checking logs","content":"nginx is running"}
            ]});
            let restored = live.clone().recover(&saved, None).unwrap();
            assert!(matches!(restored.items(), [
            Item::Reply {segment:a,..}, Item::Tool {..},
            Item::Thinking {text,..}, Item::Reply {segment:b,..}
        ] if a == "m1" && text == "Checking logs" && b == "m2"));
        }
    }

    #[test]
    fn a_later_suffix_cannot_move_an_earlier_tool_past_a_saved_call() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        live.apply(&envelope(
            "S",
            "T",
            1,
            "tool_start",
            json!({"tool_call_id":"c1","name":"first"}),
        ));
        live.apply(&envelope(
            "S",
            "T",
            2,
            "assistant_delta",
            json!({"assistant_segment_id":"s","text":"is running"}),
        ));
        let saved = json!({"messages":[
            {"__octos_preview_omitted__":{"count":1,"head_kept":0,"tail_kept":2}},
            {"role":"assistant","thread_id":"T","message_id":"m1","content":"nginx is running normally",
                "tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
            {"role":"assistant","thread_id":"T","message_id":"m2","content":"nginx is running"}
        ]});
        let restored = live.recover(&saved, None).unwrap();
        assert!(matches!(restored.items(), [
            Item::Notice(_), Item::Tool {tool_call_id:first,..}, Item::Reply {segment:a,..},
            Item::Tool {tool_call_id:second,..}, Item::Reply {segment:b,..}
        ] if first == "c1" && second == "c2" && a == "m1" && b == "m2"));
    }

    #[test]
    fn a_tool_end_in_another_turn_cannot_split_reasoning() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        live.apply(&envelope(
            "S",
            "T",
            1,
            "reasoning_delta",
            json!({"text":"Check"}),
        ));
        live.apply(&envelope(
            "S",
            "U",
            2,
            "tool_end",
            json!({"tool_call_id":"c1","status":"complete"}),
        ));
        live.apply(&envelope(
            "S",
            "T",
            3,
            "reasoning_delta",
            json!({"text":"ing"}),
        ));
        assert!(matches!(live.items(),[Item::Thinking {text,..}] if text == "Checking"));
        let saved = json!({"messages":[{"role":"assistant","thread_id":"T","reasoning_content":"Checking"}]});
        let restored = live.recover(&saved, None).unwrap();
        assert!(matches!(restored.items(),[Item::Thinking {text,..}] if text == "Checking"));
    }

    #[test]
    fn a_reasoning_prefix_precedes_an_ambiguous_interior_match() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        for event in [
            envelope("S", "T", 1, "reasoning_delta", json!({"text":"logs"})),
            envelope(
                "S",
                "T",
                2,
                "tool_start",
                json!({"tool_call_id":"c1","name":"first"}),
            ),
            envelope("S", "T", 3, "reasoning_delta", json!({"text":"Checking"})),
        ] {
            live.apply(&event);
        }
        let saved = json!({"messages":[
            {"__octos_preview_omitted__":{"count":2,"head_kept":0,"tail_kept":1}},
            {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs now",
                "tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]}
        ]});
        let restored = live.recover(&saved, None).unwrap();
        assert!(matches!(restored.items(),[
            Item::Notice(_), Item::Thinking {text:a,..}, Item::Tool {tool_call_id:first,..},
            Item::Thinking {text:b,..}, Item::Tool {tool_call_id:second,..}
        ] if a == "logs" && b == "Checking logs now" && first == "c1" && second == "c2"));
    }

    fn interrupted(live: Vec<(&str, Value)>, rows: Value) -> Transcript {
        let mut transcript = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        for (seq, (kind, data)) in live.into_iter().enumerate() {
            transcript.apply(&envelope("S", "T", seq as u64 + 1, kind, data));
        }
        transcript.recover(&json!({"messages":rows}), None).unwrap()
    }

    #[test]
    fn an_intervening_end_does_not_cancel_the_live_tie() {
        let t = interrupted(
            vec![
                ("reasoning_delta", json!({"text":"Checking"})),
                ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                ("tool_end", json!({"tool_call_id":"c0","status":"ok"})),
                ("reasoning_delta", json!({"text":"Checking"})),
            ],
            json!([
                {"role":"assistant","thread_id":"T","tool_calls":[{"tool_call_id":"c0","tool_name":"known"}]},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Done"}
            ]),
        );
        assert!(
            matches!(t.items(),[..,Item::Tool{tool_call_id,..},Item::Thinking{text,..},Item::Reply{..}] if tool_call_id=="c1" && text=="Checking logs")
        );
    }

    #[test]
    fn three_partial_matches_cannot_displace_an_exact_tool_boundary() {
        let t = interrupted(
            vec![
                ("reasoning_delta", json!({"text":"Checking"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s1","text":"Inspect"}),
                ),
                ("reasoning_delta", json!({"text":"Reviewing"})),
                ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                ("reasoning_delta", json!({"text":"Checking logs"})),
            ],
            json!([
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Inspecting","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                {"role":"assistant","thread_id":"T","reasoning_content":"Reviewing output","content":"Done"}
            ]),
        );
        assert!(
            matches!(t.items(),[..,Item::Tool{tool_call_id,..},Item::Thinking{..},Item::Reply{..},Item::Tool{..},Item::Thinking{..},Item::Reply{..}] if tool_call_id=="c1")
        );
    }

    #[test]
    fn two_tool_anchors_cannot_displace_three_exact_matches() {
        let t = interrupted(
            vec![
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s1","text":"Starting"}),
                ),
                ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                ("reasoning_delta", json!({"text":"Checking logs"})),
                ("tool_start", json!({"tool_call_id":"c3","name":"third"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s2","text":"Inspecting"}),
                ),
            ],
            json!([
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Inspecting","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                {"role":"assistant","thread_id":"T","content":"Starting"},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Inspecting"}
            ]),
        );
        assert_eq!(t.items().len(), 8);
        assert_eq!(
            t.items()
                .iter()
                .filter(|item| matches!(item,Item::Reply{text,..} if text=="Starting"))
                .count(),
            1
        );
    }

    #[test]
    fn a_late_persisted_identity_does_not_end_the_omitted_group() {
        for event in [
            ("tool_start", json!({"tool_call_id":"c0","name":"known"})),
            ("tool_end", json!({"tool_call_id":"c0","status":"ok"})),
        ] {
            let t = interrupted(
                vec![
                    event,
                    ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                    (
                        "assistant_persisted",
                        json!({"assistant_segment_id":"s0","text":"Known","meta":{"message_id":"m0"}}),
                    ),
                    (
                        "assistant_persisted",
                        json!({"assistant_segment_id":"s1","text":"Earlier","meta":{"message_id":"missing"}}),
                    ),
                ],
                json!([
                    {"role":"assistant","thread_id":"T","content":"Known","message_id":"m0","tool_calls":[{"tool_call_id":"c0","tool_name":"known"}]},
                    {"__octos_preview_omitted__":{"count":2,"head_kept":1,"tail_kept":2}},
                    {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                    {"role":"assistant","thread_id":"T","content":"Done"}
                ]),
            );
            assert!(
                matches!(t.items(),[Item::Reply{..},Item::Tool{..},Item::Notice(_),Item::Tool{..},Item::Reply{text,..},Item::Thinking{..},Item::Tool{..},Item::Reply{..}] if text=="Earlier")
            );
        }
    }

    #[test]
    fn an_exact_anchor_does_not_change_subsequent_partial_alignment() {
        let t = interrupted(
            vec![
                ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s1","text":"Starting"}),
                ),
                ("tool_end", json!({"tool_call_id":"c2","status":"ok"})),
                ("reasoning_delta", json!({"text":"logs"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s2","text":"nginx"}),
                ),
            ],
            json!([
                {"role":"assistant","thread_id":"T","content":"Starting","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                {"role":"assistant","thread_id":"T","content":"nginx","tool_calls":[{"tool_call_id":"c3","tool_name":"third"}]},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"nginx is running"}
            ]),
        );
        assert_eq!(t.items().len(), 7);
        assert!(matches!(t.items(),[Item::Tool{tool_call_id,..},..] if tool_call_id=="c1"));
    }

    #[test]
    fn tied_exact_coverage_preserves_the_tool_boundary() {
        let t = interrupted(
            vec![
                ("reasoning_delta", json!({"text":"Checking logs"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s1","text":"Inspect"}),
                ),
                ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                ("reasoning_delta", json!({"text":"Checking logs"})),
            ],
            json!([
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Inspecting","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                {"role":"assistant","thread_id":"T","content":"Done"}
            ]),
        );
        assert!(
            matches!(t.items(),[..,Item::Tool{tool_call_id,..},Item::Thinking{..},Item::Reply{..},Item::Tool{..},Item::Reply{..}] if tool_call_id=="c1")
        );
    }

    #[test]
    fn complete_exact_sequences_choose_the_actual_tool_anchor() {
        for last in [false, true] {
            let mut live = vec![
                ("reasoning_delta", json!({"text":"Checking logs"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s1","text":"Inspecting"}),
                ),
                ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s2","text":"Starting"}),
                ),
                ("reasoning_delta", json!({"text":"Checking logs"})),
            ];
            if last {
                live.push((
                    "assistant_delta",
                    json!({"assistant_segment_id":"s3","text":"Inspecting"}),
                ));
            }
            let t = interrupted(
                live,
                json!([
                    {"role":"assistant","thread_id":"T","content":"Starting","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                    {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Inspecting"},
                    {"role":"assistant","thread_id":"T","content":"Done"}
                ]),
            );
            assert!(
                matches!(t.items(),[Item::Thinking{..},Item::Reply{..},Item::Tool{tool_call_id,..},Item::Reply{..},Item::Tool{..},Item::Thinking{..},Item::Reply{..},Item::Reply{..}] if tool_call_id=="c1")
            );
        }
    }

    #[test]
    fn an_unused_duplicate_anchor_cannot_change_the_chosen_suffix() {
        let t = interrupted(
            vec![
                ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s1","text":"Starting"}),
                ),
                ("reasoning_delta", json!({"text":"logs"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s2","text":"nginx"}),
                ),
            ],
            json!([
                {"role":"assistant","thread_id":"T","content":"Starting"},
                {"role":"assistant","thread_id":"T","content":"nginx"},
                {"role":"assistant","thread_id":"T","content":"Starting","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"nginx is running"}
            ]),
        );
        assert_eq!(t.items().len(), 7);
        assert!(matches!(t.items(),[Item::Tool{tool_call_id,..},..] if tool_call_id=="c1"));
    }

    #[test]
    fn pre_end_text_cannot_consume_a_post_end_answer() {
        let t = interrupted(
            vec![
                ("reasoning_delta", json!({"text":"Checking logs"})),
                ("tool_end", json!({"tool_call_id":"c0","status":"ok"})),
                (
                    "assistant_persisted",
                    json!({"assistant_segment_id":"s0","text":"Known","meta":{"message_id":"m0"}}),
                ),
                ("reasoning_delta", json!({"text":"Checking"})),
            ],
            json!([
                {"__octos_preview_omitted__":{"count":2,"head_kept":0,"tail_kept":2}},
                {"role":"assistant","thread_id":"T","content":"Known","message_id":"m0","tool_calls":[{"tool_call_id":"c0","tool_name":"known"}]},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Done"}
            ]),
        );
        assert!(
            matches!(t.items(),[Item::Notice(_), Item::Thinking{..},Item::Reply{..},Item::Tool{..},Item::Thinking{..},Item::Reply{text,..}] if text=="Done")
        );
    }

    #[test]
    fn a_rejected_boundary_cannot_return_via_partial_coverage() {
        for partial in [false, true] {
            let mut rows = json!([
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Inspecting","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                {"role":"assistant","thread_id":"T","content":"Starting"},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Done"}]);
            if partial {
                rows.as_array_mut().unwrap().insert(0,json!({"role":"assistant","thread_id":"T","reasoning_content":"Checking logs now"}));
            }
            let t = interrupted(
                vec![
                    (
                        "assistant_delta",
                        json!({"assistant_segment_id":"s1","text":"Starting"}),
                    ),
                    ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                    ("reasoning_delta", json!({"text":"Checking logs"})),
                    (
                        "assistant_delta",
                        json!({"assistant_segment_id":"s2","text":"Inspect"}),
                    ),
                    ("reasoning_delta", json!({"text":"Checking"})),
                    (
                        "assistant_delta",
                        json!({"assistant_segment_id":"s3","text":"Done"}),
                    ),
                ],
                rows,
            );
            assert_eq!(
                t.items()
                    .iter()
                    .filter(|row| matches!(row,Item::Reply{text,..} if text=="Starting"))
                    .count(),
                1
            );
            assert!(
                matches!(&t.items()[usize::from(partial)..],[_,_,Item::Tool{tool_call_id,..},Item::Reply{text,..},Item::Tool{..},..] if tool_call_id=="c2" && text=="Starting")
            );
        }
    }

    #[test]
    fn unmatched_concurrent_calls_and_cards_precede_the_final_reply() {
        let mut t = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        t.apply(&envelope(
            "S",
            "T",
            1,
            "tool_start",
            json!({"tool_call_id":"c1","name":"later"}),
        ));
        t.push_row(
            Some("T".into()),
            Item::Command {
                command: "pwd".into(),
                reason: "Inspect".into(),
            },
        );
        t.apply(&envelope(
            "S",
            "T",
            2,
            "tool_end",
            json!({"tool_call_id":"c0","status":"ok"}),
        ));
        let t=t.recover(&json!({"messages":[
            {"role":"assistant","thread_id":"T","tool_calls":[{"tool_call_id":"c0","tool_name":"known"}]},
            {"role":"assistant","thread_id":"T","content":"Done"}
        ]}),None).unwrap();
        assert!(
            matches!(t.items(),[Item::Tool{..},Item::Tool{tool_call_id,..},Item::Command{..},Item::Reply{..}] if tool_call_id=="c1")
        );
    }

    #[test]
    fn out_of_order_ends_preserve_the_next_compatible_boundary() {
        let t = interrupted(
            vec![
                ("tool_end", json!({"tool_call_id":"c1","status":"ok"})),
                ("user_message", json!({"text":"Steer"})),
                ("reasoning_delta", json!({"text":"Before"})),
                ("tool_end", json!({"tool_call_id":"c0","status":"ok"})),
                ("tool_end", json!({"tool_call_id":"c2","status":"ok"})),
                ("user_message", json!({"text":"Steer"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s0","text":"Done"}),
                ),
            ],
            json!([
                {"__octos_preview_omitted__":{"count":2,"head_kept":0,"tail_kept":3}},
                {"role":"assistant","thread_id":"T","tool_calls":[{"tool_call_id":"c0","tool_name":"known"},{"tool_call_id":"c1","tool_name":"later"},{"tool_call_id":"c2","tool_name":"next"}]},
                {"role":"user","thread_id":"T","content":"Steer"},
                {"role":"assistant","thread_id":"T","content":"Done"}
            ]),
        );
        assert!(matches!(
            t.items(),
            [
                Item::Notice(_),
                Item::Tool { .. },
                Item::Tool { .. },
                Item::User { .. },
                Item::Thinking { .. },
                Item::Tool { .. },
                Item::User { .. },
                Item::Reply { .. }
            ]
        ));
    }

    #[test]
    fn several_calls_share_the_same_late_receipt() {
        let t = interrupted(
            vec![
                ("reasoning_delta", json!({"text":"Checking logs"})),
                ("tool_end", json!({"tool_call_id":"c0","status":"ok"})),
                ("tool_end", json!({"tool_call_id":"c1","status":"ok"})),
                (
                    "assistant_persisted",
                    json!({"assistant_segment_id":"s0","text":"Known","meta":{"message_id":"m0"}}),
                ),
                ("reasoning_delta", json!({"text":"Checking"})),
            ],
            json!([
                {"__octos_preview_omitted__":{"count":2,"head_kept":0,"tail_kept":2}},
                {"role":"assistant","thread_id":"T","content":"Known","message_id":"m0","tool_calls":[{"tool_call_id":"c0","tool_name":"known"},{"tool_call_id":"c1","tool_name":"other"}]},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Done"}
            ]),
        );
        assert!(
            matches!(t.items(),[Item::Notice(_), Item::Thinking{..},Item::Reply{..},Item::Tool{..},Item::Tool{..},Item::Thinking{..},Item::Reply{text,..}] if text=="Done")
        );
    }

    #[test]
    fn a_parallel_end_cannot_move_a_command_before_its_call() {
        let mut t = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        t.apply(&envelope(
            "S",
            "T",
            1,
            "tool_start",
            json!({"tool_call_id":"c1","name":"later"}),
        ));
        t.push_row(
            Some("T".into()),
            Item::Command {
                command: "pwd".into(),
                reason: "Inspect".into(),
            },
        );
        t.apply(&envelope(
            "S",
            "T",
            2,
            "tool_end",
            json!({"tool_call_id":"c0","status":"ok"}),
        ));
        let t=t.recover(&json!({"messages":[
            {"role":"assistant","thread_id":"T","tool_calls":[{"tool_call_id":"c0","tool_name":"known"},{"tool_call_id":"c1","tool_name":"later"}]},
            {"role":"assistant","thread_id":"T","content":"Done"}
        ]}),None).unwrap();
        assert!(matches!(
            t.items(),
            [
                Item::Tool { .. },
                Item::Tool { .. },
                Item::Command { .. },
                Item::Reply { .. }
            ]
        ));
    }

    #[test]
    fn a_replayed_end_separates_identical_steers() {
        let t = interrupted(
            vec![
                ("user_message", json!({"text":"Steer"})),
                ("reasoning_delta", json!({"text":"Before"})),
                ("tool_end", json!({"tool_call_id":"c0","status":"ok"})),
                ("user_message", json!({"text":"Steer"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s0","text":"Done"}),
                ),
            ],
            json!([
                {"__octos_preview_omitted__":{"count":2,"head_kept":0,"tail_kept":3}},
                {"role":"assistant","thread_id":"T","tool_calls":[{"tool_call_id":"c0","tool_name":"known"}]},
                {"role":"user","thread_id":"T","content":"Steer"},
                {"role":"assistant","thread_id":"T","content":"Done"}
            ]),
        );
        assert!(matches!(
            t.items(),
            [
                Item::Notice(_),
                Item::User { .. },
                Item::Thinking { .. },
                Item::Tool { .. },
                Item::User { .. },
                Item::Reply { .. }
            ]
        ));
    }

    #[test]
    fn a_compatible_partial_boundary_survives_an_earlier_exact_occurrence() {
        let t = interrupted(
            vec![
                ("reasoning_delta", json!({"text":"Checking logs"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s1","text":"Starting"}),
                ),
                ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                ("reasoning_delta", json!({"text":"Checking logs"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s2","text":"Done"}),
                ),
            ],
            json!([
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Starting"},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs now","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                {"role":"assistant","thread_id":"T","content":"Done"}
            ]),
        );
        assert!(
            matches!(t.items(),[_,_,Item::Tool{tool_call_id,..},Item::Thinking{..},Item::Tool{..},Item::Reply{..}] if tool_call_id=="c1")
        );
    }

    #[test]
    fn later_fragments_respect_a_skipped_tool_boundary() {
        let t = interrupted(
            vec![
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s1","text":"Starting"}),
                ),
                ("reasoning_delta", json!({"text":"Ready"})),
                ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                ("reasoning_delta", json!({"text":"Checking logs"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s2","text":"Inspect"}),
                ),
                ("reasoning_delta", json!({"text":"Review"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s3","text":"Read"}),
                ),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s4","text":"Done"}),
                ),
            ],
            json!([
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Inspecting"},
                {"role":"assistant","thread_id":"T","reasoning_content":"Reviewing output","content":"Reading files","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                {"role":"assistant","thread_id":"T","content":"Starting"},
                {"role":"assistant","thread_id":"T","reasoning_content":"Ready","content":"Done"}
            ]),
        );
        assert!(
            matches!(t.items(),[_,_,_,_,Item::Tool{tool_call_id,..},Item::Reply{..},Item::Thinking{..},Item::Tool{..},..] if tool_call_id=="c2")
        );
    }

    #[test]
    fn a_retained_start_also_bounds_the_search_for_a_future_end() {
        let t = interrupted(
            vec![
                ("tool_end", json!({"tool_call_id":"c1","status":"ok"})),
                ("tool_start", json!({"tool_call_id":"c3","name":"later"})),
                ("user_message", json!({"text":"Steer"})),
                ("tool_end", json!({"tool_call_id":"c0","status":"ok"})),
                ("tool_end", json!({"tool_call_id":"c2","status":"ok"})),
                ("tool_end", json!({"tool_call_id":"c4","status":"ok"})),
                ("user_message", json!({"text":"Steer"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s0","text":"Done"}),
                ),
            ],
            json!([
                {"role":"assistant","thread_id":"T","tool_calls":[{"tool_call_id":"c0","tool_name":"known"},{"tool_call_id":"c1","tool_name":"later"},{"tool_call_id":"c2","tool_name":"next"},{"tool_call_id":"c3","tool_name":"later"}]},
                {"role":"user","thread_id":"T","content":"Steer"},
                {"role":"assistant","thread_id":"T","tool_calls":[{"tool_call_id":"c4","tool_name":"last"}]},
                {"role":"user","thread_id":"T","content":"Steer"},
                {"role":"assistant","thread_id":"T","content":"Done"}
            ]),
        );
        assert!(matches!(
            t.items(),
            [
                _,
                _,
                _,
                _,
                Item::User { .. },
                Item::Tool { .. },
                Item::User { .. },
                Item::Reply { .. }
            ]
        ));
    }

    #[test]
    fn a_call_keeps_its_card_across_parallel_completions() {
        for reverse in [false, true] {
            let mut t = Transcript {
                hydration: Hydration::Failed(Box::default()),
                ..Transcript::default()
            };
            if reverse {
                t.apply(&envelope(
                    "S",
                    "T",
                    1,
                    "tool_end",
                    json!({"tool_call_id":"c1","status":"ok"}),
                ));
            }
            t.apply(&envelope(
                "S",
                "T",
                2,
                "tool_start",
                json!({"tool_call_id":"c2","name":"later"}),
            ));
            let end = envelope(
                "S",
                "T",
                3,
                "tool_end",
                json!({"tool_call_id":"c0","status":"ok"}),
            );
            if !reverse {
                t.apply(&end);
            }
            t.push_row(
                Some("T".into()),
                Item::Command {
                    command: "pwd".into(),
                    reason: "Inspect".into(),
                },
            );
            if reverse {
                t.apply(&end);
            }
            let mut calls = vec![json!({"tool_call_id":"c0","tool_name":"known"})];
            if reverse {
                calls.push(json!({"tool_call_id":"c1","tool_name":"other"}));
            }
            let t = t
                .recover(
                    &json!({"messages":[
                        {"role":"assistant","thread_id":"T","tool_calls":calls},
                        {"role":"assistant","thread_id":"T","content":"Done"}
                    ]}),
                    None,
                )
                .unwrap();
            assert!(
                matches!(t.items(),[..,Item::Tool{tool_call_id,..},Item::Command{..},Item::Reply{..}] if tool_call_id=="c2")
            );
        }
    }

    #[test]
    fn an_unsaved_steer_precedes_the_answer_after_reverse_completions() {
        let t = interrupted(
            vec![
                ("tool_start", json!({"tool_call_id":"c1","name":"later"})),
                ("user_message", json!({"text":"Steer"})),
                ("tool_end", json!({"tool_call_id":"c0","status":"ok"})),
            ],
            json!([
                {"role":"assistant","thread_id":"T","tool_calls":[{"tool_call_id":"c0","tool_name":"known"},{"tool_call_id":"c1","tool_name":"later"}]},
                {"role":"assistant","thread_id":"T","content":"Done"}
            ]),
        );
        assert!(
            matches!(t.items(),[Item::Tool{..},Item::Tool{..},Item::User{text,..},Item::Reply{..}] if text=="Steer")
        );
    }

    #[test]
    fn a_skipped_boundary_cannot_pin_text_beyond_an_independent_end() {
        let t = interrupted(
            vec![
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s1","text":"Starting"}),
                ),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s2","text":"Ready"}),
                ),
                ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
                ("reasoning_delta", json!({"text":"Checking logs"})),
                ("tool_end", json!({"tool_call_id":"c2","status":"ok"})),
                ("reasoning_delta", json!({"text":"logs"})),
                (
                    "assistant_delta",
                    json!({"assistant_segment_id":"s3","text":"nginx"}),
                ),
            ],
            json!([
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Starting"},
                {"role":"assistant","thread_id":"T","content":"Ready","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
                {"role":"assistant","thread_id":"T","content":"nginx","tool_calls":[{"tool_call_id":"c3","tool_name":"third"}]},
                {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"nginx is running"}
            ]),
        );
        assert_eq!(t.items().len(), 10);
        assert!(
            !t.items()
                .iter()
                .any(|row| matches!(row,Item::Thinking{text,..} if text=="logs"))
        );
    }

    #[test]
    fn a_tie_after_two_missing_calls_prefers_the_last_even_across_a_tool_end() {
        for crossed in [false, true] {
            let mut live = Transcript {
                hydration: Hydration::Failed(Box::default()),
                ..Transcript::default()
            };
            live.apply(&envelope(
                "S",
                "T",
                1,
                "tool_start",
                json!({"tool_call_id":"cx","name":"first"}),
            ));
            let mut rows = vec![];
            if crossed {
                live.apply(&envelope(
                    "S",
                    "T",
                    2,
                    "tool_end",
                    json!({"tool_call_id":"c0","status":"ok"}),
                ));
                rows.push(
                    json!({"__octos_preview_omitted__":{"count":1,"head_kept":0,"tail_kept":2}}),
                );
                rows.push(json!({"role":"assistant","thread_id":"T","tool_calls":[{"tool_call_id":"c0","tool_name":"known"}]}));
            }
            live.apply(&envelope(
                "S",
                "T",
                3,
                "reasoning_delta",
                json!({"text":"Checking"}),
            ));
            live.apply(&envelope(
                "S",
                "T",
                4,
                "tool_start",
                json!({"tool_call_id":"c1","name":"later"}),
            ));
            live.apply(&envelope(
                "S",
                "T",
                5,
                "reasoning_delta",
                json!({"text":"Checking"}),
            ));
            rows.push(json!({"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Done"}));
            let restored = live.recover(&json!({"messages":rows}), None).unwrap();
            assert!(
                matches!(restored.items(),[..,Item::Thinking{text:a,..},Item::Tool{tool_call_id,..},Item::Thinking{text:b,..},Item::Reply{text:c,..}] if a=="Checking" && tool_call_id=="c1" && b=="Checking logs" && c=="Done")
            );
        }
    }

    #[test]
    fn repeated_exact_text_does_not_displace_a_sequence_of_exact_matches() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        for (seq, (kind, data)) in [
            ("reasoning_delta", json!({"text":"Checking logs"})),
            (
                "assistant_delta",
                json!({"assistant_segment_id":"s1","text":"Inspecting"}),
            ),
            ("tool_start", json!({"tool_call_id":"c1","name":"first"})),
            ("reasoning_delta", json!({"text":"Checking logs"})),
            (
                "assistant_delta",
                json!({"assistant_segment_id":"s2","text":"Done"}),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            live.apply(&envelope("S", "T", seq as u64 + 1, kind, data));
        }
        let history = json!({"messages":[
            {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Inspecting","tool_calls":[{"tool_call_id":"c2","tool_name":"second"}]},
            {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Done"}
        ]});
        let restored = live.recover(&history, None).unwrap();
        assert!(matches!(
            restored.items(),
            [
                Item::Thinking { .. },
                Item::Reply { .. },
                Item::Tool { .. },
                Item::Tool { .. },
                Item::Thinking { .. },
                Item::Reply { .. }
            ]
        ));
    }

    #[test]
    fn a_tool_end_in_the_retained_tail_excludes_the_earlier_omission() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        for (seq, (kind, data)) in [
            ("tool_end", json!({"tool_call_id":"c0","status":"ok"})),
            ("reasoning_delta", json!({"text":"Checking logs"})),
            (
                "assistant_delta",
                json!({"assistant_segment_id":"s","text":"Inspecting"}),
            ),
            ("tool_start", json!({"tool_call_id":"c1","name":"later"})),
        ]
        .into_iter()
        .enumerate()
        {
            live.apply(&envelope("S", "T", seq as u64 + 1, kind, data));
        }
        let history = json!({"messages":[
            {"__octos_preview_omitted__":{"count":2,"head_kept":0,"tail_kept":2}},
            {"role":"assistant","thread_id":"T","tool_calls":[{"tool_call_id":"c0","tool_name":"first"}]},
            {"role":"assistant","thread_id":"T","reasoning_content":"Checking logs","content":"Inspecting"}
        ]});
        let restored = live.recover(&history, None).unwrap();
        assert!(
            matches!(restored.items(),[Item::Notice(_),Item::Tool{..},Item::Thinking{..},Item::Reply{..},Item::Tool{tool_call_id,..}] if tool_call_id=="c1")
        );
    }

    #[test]
    fn a_replayed_end_separates_identical_text_before_and_after_the_call() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        live.apply(&envelope(
            "S",
            "T",
            3,
            "tool_end",
            json!({"tool_call_id":"c1","status":"error"}),
        ));
        live.apply(&envelope(
            "S",
            "T",
            4,
            "assistant_delta",
            json!({"assistant_segment_id":"s2","text":"nginx is running"}),
        ));
        let saved = json!({"messages":[
            {"role":"assistant","thread_id":"T","message_id":"m1","content":"I think nginx is running normally",
                "tool_calls":[{"tool_call_id":"c1","tool_name":"first"}]}
        ]});
        let restored = live.recover(&saved, None).unwrap();
        assert!(matches!(restored.items(), [
            Item::Reply {segment:earlier,..}, Item::Tool {ended:Some(status),..},
            Item::Reply {segment:later,text,..}
        ] if earlier == "m1" && status == "error" && later == "s2" && text == "nginx is running"));
    }

    #[test]
    fn an_interrupted_interior_fragment_is_reconciled_between_the_correct_tools() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        for event in [
            envelope(
                "S",
                "T",
                4,
                "tool_start",
                json!({"tool_call_id":"a", "name":"first"}),
            ),
            envelope(
                "S",
                "T",
                5,
                "assistant_delta",
                json!({"assistant_segment_id":"s1", "text":"is running"}),
            ),
            envelope(
                "S",
                "T",
                6,
                "tool_start",
                json!({"tool_call_id":"b", "name":"second"}),
            ),
        ] {
            live.apply(&event);
        }
        let history = json!({
            "messages":[
                {"role":"assistant","thread_id":"T","message_id":"m0","content":"is running",
                    "tool_calls":[{"tool_call_id":"a","tool_name":"first"}]},
                {"role":"assistant","thread_id":"T","message_id":"m1","content":"nginx is running normally",
                    "tool_calls":[{"tool_call_id":"b","tool_name":"second"}]}
            ],
            "projection_thread_sequences":{"T":7}
        });
        let restored = live.recover(&history, None).unwrap();
        assert!(matches!(restored.items(),[
            Item::Reply {segment:first,..}, Item::Tool {..},
            Item::Reply {segment:second,text,done:true}, Item::Tool {..}
        ] if first == "m0" && second == "m1" && text == "nginx is running normally"));
    }

    #[test]
    fn a_tool_replayed_before_its_persisted_reply_does_not_duplicate_the_reply() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        for event in [
            envelope(
                "S",
                "T",
                5,
                "tool_start",
                json!({"tool_call_id":"tc","name":"inspect"}),
            ),
            envelope(
                "S",
                "T",
                6,
                "assistant_persisted",
                json!({"assistant_segment_id":"s1","text":"Inspecting", "meta":{"message_id":"m1","persisted_at":"2026-12-18T00:00:02Z"}}),
            ),
            envelope(
                "S",
                "T",
                7,
                "tool_end",
                json!({"tool_call_id":"tc","status":"error","duration_ms":17}),
            ),
        ] {
            live.apply(&event);
        }
        let history = json!({"messages":[
            {"role":"assistant","thread_id":"T","message_id":"m1","content":"Inspecting",
                "tool_calls":[{"tool_call_id":"tc","tool_name":"inspect"}]}
        ]});
        let restored = live.recover(&history, None).unwrap();
        assert!(matches!(restored.items(),[
            Item::Reply {segment,done:true,..},
            Item::Tool {ended:Some(status),duration_ms:Some(17),..}
        ] if segment == "m1" && status == "error"));
    }

    #[test]
    fn only_a_running_turn_uses_live_projections_instead_of_saved_text() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        live.sent("new", "  Current\n", &[], None);
        live.apply(&envelope(
            "S",
            "new",
            1,
            "assistant_delta",
            json!({"assistant_segment_id":"shared", "text":"Part"}),
        ));
        let history = json!({
            "messages":[
                {"thread_id":"old", "role":"user", "content":"Earlier"},
                {"thread_id":"old", "role":"assistant", "message_id":"shared", "content":"Old"},
                {"thread_id":"new", "role":"user", "content":"Current"},
                {"thread_id":"new", "role":"assistant", "message_id":"persisted-new", "content":"Part and rest"}
            ],
            "projection_thread_sequences":{"old":4, "new":3}
        });
        // Across a restart the carried transcript survives but the turn no longer runs.
        let interrupted = live.clone().recover(&history, None).unwrap();
        assert!(matches!(interrupted.items(), [
            Item::User {..}, Item::Reply {..}, Item::User {confirmed:true, ..},
            Item::Reply {text, done:true, ..}
        ] if text == "Part and rest"));
        assert_eq!(interrupted.applied["new"], 3);

        // On the same connection the queued projections still belong to the live reply.
        let mut running = live.recover(&history, Some("new")).unwrap();
        running.hydration = Hydration::Loaded;
        running.apply(&envelope(
            "S",
            "new",
            2,
            "assistant_delta",
            json!({"assistant_segment_id":"shared", "text":" and rest"}),
        ));
        assert!(
            matches!(running.items().last(), Some(Item::Reply {text, done:false, ..}) if text == "Part and rest")
        );
        running.apply(&envelope(
            "S",
            "new",
            3,
            "assistant_persisted",
            json!({"assistant_segment_id":"shared", "text":"Complete"}),
        ));
        assert!(matches!(running.items(), [
            Item::User {..}, Item::Reply {text:old, ..}, Item::User {..},
            Item::Reply {text, done:true, ..}
        ] if old == "Old" && text == "Complete"));
    }

    #[test]
    fn a_replayed_tool_end_without_a_start_belongs_to_the_right_saved_call() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        live.apply(&envelope(
            "S",
            "second",
            7,
            "tool_end",
            json!({"tool_call_id":"c", "status":"aborted", "duration_ms":50}),
        ));
        let restored = live.recover(&json!({"messages":[
            {"thread_id":"first", "role":"assistant", "tool_calls":[{"tool_call_id":"c","tool_name":"read"}]},
            {"thread_id":"second", "role":"assistant", "tool_calls":[{"tool_call_id":"c","tool_name":"read"}]}
        ]}),None).unwrap();
        assert!(matches!(restored.items(), [
            Item::Tool {ended:Some(first),duration_ms:None,..},
            Item::Tool {ended:Some(second),duration_ms:Some(50),..}
        ] if first == RESTORED && second == "aborted"));
    }

    #[test]
    fn an_omitted_turn_ends_before_the_next_retained_user() {
        let mut live = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        live.apply(&envelope(
            "S",
            "old",
            7,
            "turn_terminal",
            json!({"outcome":"errored", "error":{"message":"Previous failure"}}),
        ));
        live.apply(&envelope(
            "S",
            "new",
            1,
            "user_message",
            json!({"text":"Later"}),
        ));
        let restored = live
            .recover(
                &json!({"messages":[
                    { (OMITTED): true },
                    {"thread_id":"new","role":"user","content":"Later"},
                    {"thread_id":"new","role":"assistant","content":"Answer","message_id":"m"}
                ]}),
                None,
            )
            .unwrap();
        assert!(matches!(restored.items(), [
            Item::Notice(_), Item::Ended {turn_id,error:Some(error),..}, Item::User {..}, Item::Reply {..}
        ] if turn_id == "old" && error == "Previous failure"));
    }

    #[test]
    fn a_replayed_user_does_not_hide_the_reply_and_the_terminal_stays_with_its_turn() {
        let mut transcript = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        for event in [
            envelope("S", "one", 1, "user_message", json!({"text":"First"})),
            envelope(
                "S",
                "one",
                2,
                "assistant_delta",
                json!({"text":"Part", "assistant_segment_id":"m"}),
            ),
            envelope(
                "S",
                "one",
                3,
                "turn_terminal",
                json!({"outcome":"errored", "error":{"message":"failed"}, "token_usage":{"input_tokens":4, "output_tokens":7}}),
            ),
        ] {
            transcript.apply(&event);
        }
        let restored = transcript.recover(&json!({"messages":[
            {"thread_id":"one", "role":"user", "content":"First"},
            {"thread_id":"one", "role":"assistant", "content":"Part and rest", "reasoning_content":"Thought", "message_id":"m",
                "tool_calls":[{"tool_call_id":"call_0", "tool_name":"inspect"}]},
            {"thread_id":"two", "role":"user", "content":"Second"},
            {"thread_id":"two", "role":"assistant", "content":"Later reply", "message_id":"n"}
        ]}),None).unwrap();
        assert!(matches!(restored.items(), [
            Item::User { .. }, Item::Thinking { .. }, Item::Reply { text, done:true, .. }, Item::Tool { .. },
            Item::Ended {turn_id, error: Some(error), tokens:Some((4,7)), ..},
            Item::User {text:second, ..}, Item::Reply {..}
        ] if text == "Part and rest" && turn_id == "one" && error == "failed" && second == "Second"));
    }

    #[test]
    fn a_local_call_reusing_a_saved_id_survives_an_invalid_then_valid_retry() {
        let mut transcript = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        transcript.notice(HYDRATE_FAILED);
        transcript.sent("new", "Current", &[], None);
        transcript.apply(&envelope(
            "S",
            "new",
            1,
            "tool_start",
            json!({"tool_call_id":"call_0", "name":"inspect"}),
        ));
        transcript.apply(&envelope(
            "S",
            "new",
            2,
            "tool_end",
            json!({"tool_call_id":"call_0", "status":"error", "duration_ms":42}),
        ));
        let before = transcript.clone();
        assert!(
            transcript
                .recover(&json!({"messages":[{"thread_id":"new"}]}), Some("new"))
                .is_err()
        );
        assert_eq!(transcript, before);
        let restored = transcript.recover(&json!({"messages":[
            {"thread_id":"old", "role":"user", "content":"Earlier"},
            {"thread_id":"old", "role":"assistant", "tool_calls":[{"tool_call_id":"call_0", "tool_name":"inspect"}]},
            {"thread_id":"old", "role":"tool", "tool_call_id":"call_0", "is_error":false},
            {"thread_id":"new", "role":"user", "content":"Current"},
            {"thread_id":"new", "role":"assistant", "tool_calls":[{"tool_call_id":"call_0", "tool_name":"inspect"}]}
        ]}),Some("new")).unwrap();
        assert!(matches!(restored.items(), [
            Item::User { .. }, Item::Tool { ended:Some(old), duration_ms:None, .. },
            Item::User { confirmed:false, .. }, Item::Tool { ended:Some(new), duration_ms:Some(42), .. }
        ] if old == "complete" && new == "error"));
    }

    #[test]
    fn a_limit_notice_precedes_its_terminal_after_recovery() {
        let mut world = World::new();
        let first = std::cell::Cell::new(true);
        let (mut worker, _) = opened(
            &mut world,
            Box::new(move |method, params| {
                if method != "session/hydrate" {
                    return faithful(method, params);
                }
                if first.replace(false) {
                    return json!({});
                }
                json!({"messages":[{"role":"user","thread_id":"T","content":"Inspect"}]})
            }),
        );
        let session = &world.a;
        worker.restore(session);
        worker.limit_reached(session, "T", TIME_LIMIT_NOTICE);
        let ended = envelope(
            session,
            "T",
            5,
            "turn_terminal",
            json!({"outcome":"interrupted"}),
        );
        worker.on_event(
            &mut world.index,
            inbound(worker.generation(), "projection/envelope", ended),
        );
        worker.restore(session);
        assert!(matches!(worker.transcript(session).unwrap().items(), [
            Item::User {..}, Item::Notice(text), Item::Ended {..}
        ] if text == TIME_LIMIT_NOTICE));
    }

    #[test]
    fn an_optimistic_prompt_matches_the_trimmed_runtime_text_with_chips() {
        let mut transcript = Transcript {
            hydration: Hydration::Failed(Box::default()),
            ..Transcript::default()
        };
        let context = sent_context();
        let original = "  Inspect\n";
        transcript.sent("T", original, &[], Some(&context));
        let content = super::super::drafts::processed(&[original, &context.text()]).unwrap();
        transcript.apply(&envelope(
            "S",
            "T",
            1,
            "user_message",
            json!({"text":content}),
        ));
        let history = json!({"messages":[{"role":"user","thread_id":"T","content":content}]});
        let restored = transcript.recover(&history, None).unwrap();
        assert!(matches!(restored.items(),[
            Item::User {text,confirmed:true,..}, Item::Context {context:saved,..}
        ] if text == "Inspect" && *saved == context));
    }

    #[test]
    fn rejected_and_expired_approvals_stay_with_their_turn_before_its_terminal() {
        let mut world = World::new();
        let (mut worker, _, repeat) = repeating(&mut world);
        let session = &repeat.session;
        let turn = &repeat.turn;
        let transcript = worker.transcripts.get_mut(session).unwrap();
        transcript.hydration = Hydration::Failed(Box::default());
        transcript.notice(HYDRATE_FAILED);

        let g = worker.generation();
        let now = Instant::now();
        let unknown = json!({"session_id":session, "turn_id":turn, "approval_id":"unknown"});
        worker.on_event_at(
            &mut world.index,
            inbound(g, "approval/requested", unknown),
            now,
        );
        let request = repeat.approval("ap", "tc", &json!({"path":"/etc/nginx/nginx.conf"}));
        worker.on_event_at(
            &mut world.index,
            inbound(g, "approval/requested", request),
            now,
        );
        assert_eq!(worker.reruns().count(), 1);
        worker.expire_due(now + RERUN_TTL);
        let ended = envelope(
            session,
            turn,
            7,
            "turn_terminal",
            json!({"outcome":"interrupted"}),
        );
        worker.on_event(&mut world.index, inbound(g, "projection/envelope", ended));
        let history = json!({"messages":[
            {"role":"user","thread_id":turn,"content":"Read nginx.conf"},
            {"role":"user","thread_id":"next","content":"Another question"}
        ]});
        let restored = worker
            .transcripts
            .get_mut(session)
            .unwrap()
            .recover(&history, None)
            .unwrap();
        assert!(matches!(restored.items(),[
            Item::User {..},Item::Notice(rejected),Item::Notice(expired),Item::Ended {..},Item::User {..}
        ] if rejected == OTHER_APPROVAL && expired == EXPIRED_RERUN));
    }

    #[test]
    fn retrying_after_a_partial_replay_merges_rows_and_keeps_the_highest_sequences() {
        let mut world = World::new();
        let first = std::cell::Cell::new(true);
        let (mut worker, _) = opened(
            &mut world,
            Box::new(move |method, params| {
                if method != "session/hydrate" {
                    return faithful(method, params);
                }
                if first.replace(false) {
                    return json!({});
                }
                json!({
                    "messages": [
                        {"role":"user", "thread_id":"T", "content":"Earlier"},
                        {"role":"assistant", "thread_id":"T", "message_id":"m", "content":"Full reply",
                         "reasoning_content":"Full reasoning", "tool_calls":[{"tool_call_id":"call", "tool_name":"inspect"}]},
                        {"role":"tool", "thread_id":"T", "tool_call_id":"call", "is_error":false}
                    ],
                    "projection_thread_sequences":{"T":9, "U":1}
                })
            }),
        );
        let session = &world.a;
        worker.restore(session);
        let g = worker.generation();
        let replay = [
            envelope(
                session,
                "T",
                3,
                "reasoning_delta",
                json!({"text":"reasoning"}),
            ),
            envelope(
                session,
                "T",
                4,
                "assistant_delta",
                json!({"text":"reply", "assistant_segment_id":"m"}),
            ),
            envelope(
                session,
                "T",
                5,
                "tool_start",
                json!({"tool_call_id":"call", "name":"inspect"}),
            ),
            envelope(
                session,
                "T",
                6,
                "tool_end",
                json!({"tool_call_id":"call", "status":"complete", "duration_ms":25}),
            ),
            envelope(
                session,
                "U",
                2,
                "assistant_delta",
                json!({"text":"Unpersisted", "assistant_segment_id":"u"}),
            ),
        ];
        for event in replay {
            worker.on_event(&mut world.index, inbound(g, "projection/envelope", event));
        }
        worker.restore(session);
        let transcript = worker.transcript(session).unwrap();
        assert!(matches!(transcript.items(), [
            Item::User {..}, Item::Thinking {text: thought, ..}, Item::Reply {text, done:true, ..},
            Item::Tool {duration_ms:Some(25), ..}, Item::Reply {text: latest, done:false, ..}
        ] if thought == "Full reasoning" && text == "Full reply" && latest == "Unpersisted"));
        assert_eq!(transcript.applied["T"], 9);
        assert_eq!(transcript.applied["U"], 2);
    }

    /// A turn: the optimistic message, the streamed reply replaced by its persisted text, a tool
    /// card, and the terminal with its usage. Replays and other connections change nothing; the
    /// cursor is kept for the next reopen.
    #[test]
    fn a_turn_streams_into_its_transcript_once() {
        let mut world = World::new();
        let (mut worker, asked) = opened(&mut world, Box::new(faithful));
        let a = world.a.clone();
        let permitted = all_tools();
        let ticket = worker.ticket(&a).unwrap();
        let Sent::Turn(turn) = worker
            .send(&checks(&world, &permitted), &ticket, "Why is nginx down?")
            .unwrap()
        else {
            panic!("a new turn")
        };
        assert_eq!(written(&asked, "turn/start").len(), 1);
        assert_eq!(worker.running(&a), Some(turn.as_str()));

        let g = worker.generation();
        let frames = [
            envelope(
                &a,
                &turn,
                1,
                "user_message",
                json!({"text": "Why is nginx down?"}),
            ),
            envelope(
                &a,
                &turn,
                2,
                "assistant_delta",
                json!({"text": "Let me ", "assistant_segment_id": "s1"}),
            ),
            envelope(
                &a,
                &turn,
                3,
                "assistant_delta",
                json!({"text": "check.", "assistant_segment_id": "s1"}),
            ),
            envelope(
                &a,
                &turn,
                3,
                "assistant_delta",
                json!({"text": "check.", "assistant_segment_id": "s1"}),
            ),
            envelope(
                &a,
                &turn,
                4,
                "tool_start",
                json!({"tool_call_id": "tc-1", "name": "arcnix_server_services"}),
            ),
            envelope(
                &a,
                &turn,
                5,
                "tool_end",
                json!({"tool_call_id": "tc-1", "status": "complete", "duration_ms": 40}),
            ),
            envelope(
                &a,
                &turn,
                6,
                "assistant_persisted",
                json!({"text": "Let me check. It stopped.", "assistant_segment_id": "s1", "meta": {}}),
            ),
            envelope(
                &a,
                &turn,
                7,
                "turn_terminal",
                json!({"outcome": "completed", "token_usage": {"input_tokens": 10, "output_tokens": 2}}),
            ),
            // Replays after the terminal.
            envelope(
                &a,
                &turn,
                1,
                "user_message",
                json!({"text": "Why is nginx down?"}),
            ),
            envelope(
                &a,
                &turn,
                4,
                "tool_start",
                json!({"tool_call_id": "tc-1", "name": "arcnix_server_services"}),
            ),
        ];
        for frame in frames {
            worker.on_event(&mut world.index, inbound(g, "projection/envelope", frame));
        }
        worker.on_event(
            &mut world.index,
            inbound(
                g + 1,
                "projection/envelope",
                envelope(&a, &turn, 8, "user_message", json!({"text": "forged"})),
            ),
        );
        assert_eq!(
            worker.transcript(&a).unwrap().items(),
            [
                Item::User {
                    turn_id: turn.clone(),
                    text: "Why is nginx down?".into(),
                    confirmed: true
                },
                Item::Reply {
                    segment: "s1".into(),
                    text: "Let me check. It stopped.".into(),
                    done: true
                },
                Item::Tool {
                    tool_call_id: "tc-1".into(),
                    name: "arcnix_server_services".into(),
                    ended: Some("complete".into()),
                    duration_ms: Some(40)
                },
                Item::Ended {
                    turn_id: turn.clone(),
                    outcome: "completed".into(),
                    error: None,
                    tokens: Some((10, 2))
                },
            ]
        );
        assert_eq!(worker.running(&a), None);
        assert_eq!(
            world.index.opening(&a),
            Ok(Opening::Existing {
                tool_list_version: 3,
                after: Some(Cursor {
                    stream: a.clone(),
                    seq: 107
                }),
            })
        );
    }

    #[test]
    fn streaming_checkpoints_coalesce_until_a_tick_or_turn_boundary() {
        let mut world = World::new();
        let (mut worker, _asked) = opened(&mut world, Box::new(faithful));
        let session = world.a.clone();
        let before = world.index.conversation(&session).unwrap().cursor.clone();
        let now = Instant::now();
        let frame = |seq| envelope(&session, "t", seq, "reasoning_delta", json!({"text": "a"}));
        for seq in 1..=100 {
            worker.on_envelope(&mut world.index, &session, &frame(seq), now);
        }
        worker.flush_cursors(&mut world.index, Some(now + CURSOR_INTERVAL / 2));
        assert_eq!(world.index.conversation(&session).unwrap().cursor, before);
        // A later event with an earlier resume position must not regress it.
        let mut late = frame(101);
        late["cursor"]["seq"] = json!(150);
        worker.on_envelope(&mut world.index, &session, &late, now);
        worker.flush_cursors(&mut world.index, Some(now + CURSOR_INTERVAL));
        let saved = || {
            Index::load(world.layout.base())
                .unwrap()
                .conversation(&session)
                .unwrap()
                .cursor
                .clone()
                .unwrap()
                .seq
        };
        assert_eq!(saved(), 200);
        worker.on_envelope(&mut world.index, &session, &frame(102), now);
        let mut end = envelope(
            &session,
            "t",
            103,
            "turn_terminal",
            json!({"outcome": "completed"}),
        );
        end["cursor"] = Value::Null;
        worker.on_envelope(&mut world.index, &session, &end, now);
        assert_eq!(saved(), 202);
        worker.on_envelope(&mut world.index, &session, &frame(104), now);
        worker.flush_cursors(&mut world.index, None);
        assert_eq!(saved(), 204);
    }

    /// Text sent while a turn runs steers it, after the same checks as a send. A refused steer is a
    /// draft for its conversation, and text that would run a command is never written.
    #[test]
    fn a_send_during_a_turn_steers_it() {
        let mut world = World::new();
        let (mut worker, asked) = opened(
            &mut world,
            Box::new(|method, params| match method {
                "turn/steer" => json!({"steered": false}),
                _ => faithful(method, params),
            }),
        );
        let a = world.a.clone();
        let permitted = all_tools();
        let ticket = worker.ticket(&a).unwrap();
        let checks = super::tests::checks(&world, &permitted);
        let Sent::Turn(turn) = worker.send(&checks, &ticket, "Check nginx").unwrap() else {
            panic!("a new turn")
        };
        // A steer that begins with `/` is escaped like a new turn (decision 9), and the draft it
        // leaves behind is the text as typed.
        assert_eq!(
            worker.send(&checks, &ticket, "/model other"),
            Ok(Sent::SteerRefused)
        );
        let other: Identity = serde_json::from_value(json!("sha256:db")).unwrap();
        let elsewhere = Checks {
            identity: &other,
            ..super::tests::checks(&world, &permitted)
        };
        assert!(matches!(
            worker.send(&elsewhere, &ticket, "and the disk"),
            Err(SendError::Blocked(Blocked::Conversation(_)))
        ));
        assert_eq!(
            worker.send(&checks, &ticket, "and the disk"),
            Ok(Sent::SteerRefused)
        );
        let steers = written(&asked, "turn/steer");
        assert_eq!(steers.len(), 2);
        assert_eq!(
            steers[0]["input"],
            json!([{"kind": "text", "text": "\u{2060}/model other"}])
        );
        assert_eq!(
            steers[1],
            json!({"session_id": a, "expected_turn_id": turn, "require_active": true,
                   "input": [{"kind": "text", "text": "and the disk"}]})
        );
        let drafts: Vec<_> = worker.drafts(&a).map(|d| d.text.clone()).collect();
        assert_eq!(drafts, ["/model other", "and the disk"]);
        assert_eq!(written(&asked, "turn/start").len(), 1);
    }

    /// Cards and questions belong to the connection: content calls open a card, cancels and
    /// decisions close it, an approval request is declined with a notice, a question is answered
    /// after the checkpoint, and the connection's end takes everything with it.
    #[test]
    fn cards_and_questions_end_with_their_connection() {
        let mut world = World::new();
        let (mut worker, asked) = opened(&mut world, Box::new(faithful));
        let a = world.a.clone();
        let g = worker.generation();
        let permitted = all_tools();
        let call = |n: u32| {
            let args = json!({"path": "/etc/nginx/nginx.conf"});
            json!({
                "call_id": format!("call-{n}"), "session_id": a, "turn_id": "T",
                "tool_call_id": format!("tc-{n}"), "name": "arcnix.files.read",
                "args_digest": args_digest(&args), "args": args, "tools_version": 1,
                "confirm_required": true, "timeout_ms": 180_000,
            })
        };
        for n in [1, 2] {
            worker.on_event(&mut world.index, inbound(g, "peer/tool/call", call(n)));
            worker.finish_reads(Instant::now());
        }
        let cards: Vec<_> = worker.cards().map(|c| c.call_id.clone()).collect();
        assert_eq!(cards, ["call-1", "call-2"]);
        let card = worker.cards().next().unwrap();
        assert_eq!(card.server, "server-1");
        assert_eq!(card.recipient, world.snapshot.recipient());
        worker.on_event(
            &mut world.index,
            inbound(
                g,
                "peer/tool/cancel",
                json!({"session_id": a, "call_id": "call-2"}),
            ),
        );
        assert!(matches!(
            worker.decide("call-1", Decision::Decline),
            Handled::Answered(Some(_))
        ));
        assert_eq!(worker.cards().count(), 0);
        let results = arrived(&asked, "peer/tool/result", 1);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["call_id"], "call-1");

        worker.on_event(
            &mut world.index,
            inbound(g, "approval/requested", json!({
                "session_id": a, "approval_id": "ap-1", "turn_id": "T", "tool_name": "arcnix_files_read",
                "title": "Run again?", "body": "", "typed_details": {"host_tool": {}},
            })),
        );
        assert_eq!(
            arrived(&asked, "approval/respond", 1),
            [json!({"session_id": a, "approval_id": "ap-1", "decision": "deny"})]
        );
        assert!(matches!(
            worker.transcript(&a).unwrap().items().last(),
            Some(Item::Notice(_))
        ));

        worker.running.insert(a.clone(), "T".into());
        let question = |id: &str| {
            json!({"session_id": a, "question_id": id, "turn_id": "T", "title": "Which?",
                   "body": "Pick one", "questions": []})
        };
        worker.on_event(
            &mut world.index,
            inbound(g, "user_question/requested", question("q-1")),
        );
        let ticket = worker.ticket(&a).unwrap();
        let other: Identity = serde_json::from_value(json!("sha256:db")).unwrap();
        let elsewhere = Checks {
            identity: &other,
            ..checks(&world, &permitted)
        };
        assert!(matches!(
            worker.answer(&elsewhere, &ticket, "q-1", json!([])),
            Err(SendError::Blocked(Blocked::Conversation(_)))
        ));
        assert_eq!(worker.questions().count(), 1, "still waiting for an answer");
        worker
            .answer(
                &checks(&world, &permitted),
                &ticket,
                "q-1",
                json!([{"free_text": "web"}]),
            )
            .unwrap();
        assert_eq!(written(&asked, "user_question/respond").len(), 1);
        assert_eq!(
            worker.answer(&checks(&world, &permitted), &ticket, "q-1", json!([])),
            Err(SendError::Blocked(Blocked::Obsolete)),
            "answered once"
        );

        worker.on_event(
            &mut world.index,
            inbound(g, "user_question/requested", question("old")),
        );
        assert_eq!(worker.questions().count(), 1);
        worker.running.insert(a.clone(), "next".into());
        assert_eq!(
            worker.answer(&checks(&world, &permitted), &ticket, "old", json!([])),
            Err(SendError::Blocked(Blocked::Obsolete))
        );
        let terminal = envelope(
            &a,
            "T",
            1,
            "turn_terminal",
            json!({"outcome":"interrupted"}),
        );
        worker.on_event(
            &mut world.index,
            inbound(g, "projection/envelope", terminal),
        );
        worker.on_event(
            &mut world.index,
            inbound(g, "user_question/requested", question("late")),
        );
        assert_eq!(worker.questions().count(), 0);
        assert_eq!(written(&asked, "user_question/respond").len(), 1);
        worker.running.insert(a.clone(), "T".into());
        worker.on_event(&mut world.index, inbound(g, "peer/tool/call", call(3)));
        worker.finish_reads(Instant::now());
        worker.on_event(
            &mut world.index,
            inbound(g, "user_question/requested", question("q-2")),
        );
        worker.on_event(
            &mut world.index,
            Event::Closed {
                generation: g,
                reason: CloseReason::EndOfStream,
            },
        );
        assert_eq!(worker.cards().count(), 0);
        assert_eq!(worker.questions().count(), 0);
        assert_eq!(worker.ticket(&a), None);
        assert_eq!(
            worker.send(&checks(&world, &permitted), &ticket, "hello"),
            Err(SendError::Blocked(Blocked::NotRegistered))
        );
        let bound = bound(&world);
        assert!(matches!(
            worker.open(&mut world.index, &a, bound, host_identity(), all_tools()),
            Err(OpenFailed::Retired)
        ));
        assert_eq!(written(&asked, "turn/start").len(), 0);
    }

    /// A permission change unregisters the session at once: a send queued before it stays
    /// refused, and a new send waits until the session is registered with the new tools.
    #[test]
    fn a_permission_change_holds_sends_until_registered_again() {
        let mut world = World::new();
        let versions = Arc::new(Mutex::new(0));
        let counter = Arc::clone(&versions);
        let (mut worker, asked) = opened(
            &mut world,
            Box::new(move |method, params| match method {
                "peer/tools/register" => {
                    let mut version = counter.lock().unwrap();
                    *version += 1;
                    super::super::session::tests::registered(params, *version)
                }
                _ => faithful(method, params),
            }),
        );
        let a = world.a.clone();
        let queued = worker.ticket(&a).unwrap();
        // The SSH identity behind the session changed; its tools did not.
        worker.unregister(&a, &host_identity(), &all_tools());
        assert_eq!(
            worker.send(&checks(&world, &all_tools()), &queued, "hello"),
            Err(SendError::Blocked(Blocked::NotRegistered))
        );
        let fewer = super::super::session::tests::fewer_tools();
        worker.unregister(&a, &host_identity(), &fewer);
        assert_eq!(
            worker.send(&checks(&world, &fewer), &queued, "hello"),
            Err(SendError::Blocked(Blocked::NotRegistered))
        );
        let bound = bound(&world);
        worker
            .open(&mut world.index, &a, bound, host_identity(), fewer.clone())
            .unwrap();
        assert_eq!(
            worker.send(&checks(&world, &fewer), &queued, "hello"),
            Err(SendError::Blocked(Blocked::Obsolete))
        );
        let current = worker.ticket(&a).unwrap();
        assert_eq!(current.registration.version, 2);
        assert!(matches!(
            worker.send(&checks(&world, &fewer), &current, "hello"),
            Ok(Sent::Turn(_))
        ));
        assert_eq!(written(&asked, "turn/start").len(), 1);
        assert_eq!(
            methods(&asked)
                .iter()
                .filter(|m| *m == "session/tool_list/set")
                .count(),
            0,
            "an opened conversation's list is never set again"
        );
    }

    /// A turn runs at most 20 minutes, waiting for the person included: then Arcnix interrupts it
    /// once and says so. A call refused for the turn's limits is noted once.
    #[test]
    fn a_turn_is_stopped_at_its_time_limit() {
        let mut world = World::new();
        let (mut worker, asked) = opened(&mut world, Box::new(faithful));
        let a = world.a.clone();
        let permitted = all_tools();
        let ticket = worker.ticket(&a).unwrap();
        let start = Instant::now();
        let Sent::Turn(turn) = worker
            .send(&checks(&world, &permitted), &ticket, "Why is nginx down?")
            .unwrap()
        else {
            panic!("a new turn")
        };
        let notices = |worker: &Worker<Host>, text: &str| {
            let transcript = worker.transcript(&a).unwrap();
            transcript
                .items()
                .iter()
                .filter(|item| **item == Item::Notice(text.into()))
                .count()
        };
        // The interrupt is written without waiting; the notice says whether it was.
        worker.expire_due(start + TURN_MAX_DURATION - Duration::from_secs(1));
        assert_eq!(
            notices(&worker, TIME_LIMIT_NOTICE),
            0,
            "still within the limit"
        );
        let late = Instant::now() + TURN_MAX_DURATION;
        worker.expire_due(late);
        worker.expire_due(late + Duration::from_secs(5));
        assert_eq!(
            arrived(&asked, "turn/interrupt", 1),
            [json!({"session_id": a, "turn_id": turn})]
        );
        assert_eq!(notices(&worker, TIME_LIMIT_NOTICE), 1);

        let g = worker.generation();
        let call = |n: u32| {
            let args = json!({});
            json!({
                "call_id": format!("call-{n}"), "session_id": a, "turn_id": turn,
                "tool_call_id": format!("tc-{n}"), "name": "arcnix.server.disks",
                "args_digest": args_digest(&args), "args": args, "tools_version": 1,
                "confirm_required": false, "timeout_ms": 180_000,
            })
        };
        for n in 0..executor::TURN_MAX_CALLS + 3 {
            worker.on_event(&mut world.index, inbound(g, "peer/tool/call", call(n)));
            worker.finish_reads(Instant::now());
        }
        assert_eq!(notices(&worker, CALL_LIMIT_NOTICE), 1);
        let ended = envelope(
            &a,
            &turn,
            1,
            "turn_terminal",
            json!({"outcome": "interrupted"}),
        );
        worker.on_event(&mut world.index, inbound(g, "projection/envelope", ended));
        assert_eq!(worker.running(&a), None);
        worker.expire_due(late + TURN_MAX_DURATION);
        assert_eq!(
            written(&asked, "turn/interrupt").len(),
            1,
            "an ended turn is left alone"
        );
    }

    /// A command draft appears once in its conversation, and nothing runs.
    #[test]
    fn a_command_draft_appears_in_its_conversation() {
        let mut world = World::new();
        let (mut worker, asked) = opened(&mut world, Box::new(faithful));
        let a = world.a.clone();
        let g = worker.generation();
        let args = json!({"command": "journalctl -u nginx -n 50", "reason": "The last errors."});
        let call = json!({
            "call_id": "call-1", "session_id": a, "turn_id": "T", "tool_call_id": "tc-1",
            "name": "arcnix.command.draft", "args_digest": args_digest(&args), "args": args,
            "tools_version": 1, "confirm_required": false, "timeout_ms": 180_000,
        });
        worker.on_event(&mut world.index, inbound(g, "peer/tool/call", call.clone()));
        worker.on_event(&mut world.index, inbound(g, "peer/tool/call", call));
        let commands: Vec<_> = worker
            .transcript(&a)
            .unwrap()
            .items()
            .iter()
            .filter(|item| matches!(item, Item::Command { .. }))
            .cloned()
            .collect();
        assert_eq!(
            commands,
            [Item::Command {
                command: "journalctl -u nginx -n 50".into(),
                reason: "The last errors.".into()
            }]
        );
        let results = arrived(&asked, "peer/tool/result", 2);
        assert_eq!(results[0]["data"], executor::draft_receipt(false));
        assert_eq!(worker.cards().count(), 0);
    }

    /// A task proposal appears once in its conversation, bound to its server, and nothing runs.
    /// It is reviewable only on the connection that made it: a restart carries a notice in its
    /// place, and so does revoking its session.
    #[test]
    fn a_task_proposal_appears_once_and_is_withdrawn_when_its_session_ends() {
        let mut world = World::new();
        let (connection, asked) = runtime(Box::new(faithful));
        let mut worker = Worker::new(Arc::new(connection), &world.snapshot, Arc::new(Host));
        let a = world.a.clone();
        let tools = super::super::servers::tools(super::super::servers::Gates {
            tasks: true,
            ..Default::default()
        });
        let binding = bound(&world);
        worker
            .open(&mut world.index, &a, binding, host_identity(), tools)
            .unwrap();
        let g = worker.generation();
        let args = json!({
            "name": "Archive old logs",
            "purpose": "Compress logs older than 30 days.",
            "script": "set -eu\nfind /var/log/app -mtime +30 -exec gzip {} +",
        });
        let call = json!({
            "call_id": "call-1", "session_id": a, "turn_id": "T", "tool_call_id": "tc-1",
            "name": "arcnix.task.propose", "args_digest": args_digest(&args), "args": args,
            "tools_version": 1, "confirm_required": false, "timeout_ms": 180_000,
        });
        let call_again = call.clone();
        worker.on_event(&mut world.index, inbound(g, "peer/tool/call", call.clone()));
        worker.on_event(&mut world.index, inbound(g, "peer/tool/call", call));
        let tasks = |worker: &Worker<Host>| -> Vec<executor::TaskProposal> {
            worker
                .transcript(&a)
                .unwrap()
                .items()
                .iter()
                .filter_map(|item| match item {
                    Item::Task {
                        proposal,
                        withdrawn: false,
                    } => Some((**proposal).clone()),
                    _ => None,
                })
                .collect()
        };
        let withdrawn = |items: &[Item]| {
            items
                .iter()
                .filter(|item| {
                    matches!(
                        item,
                        Item::Task {
                            withdrawn: true,
                            ..
                        }
                    )
                })
                .count()
        };
        let shown = tasks(&worker);
        assert_eq!(shown.len(), 1, "a repeated delivery shows nothing more");
        assert_eq!(shown[0].identity, host_identity());
        assert!(!shown[0].administrator);
        let results = arrived(&asked, "peer/tool/result", 2);
        assert_eq!(results[0]["data"], executor::proposal_receipt());
        assert_eq!(worker.cards().count(), 0);

        let carried = worker.carry();
        let items = carried[0].transcript.items();
        assert_eq!(withdrawn(items), 1, "carried, it is withdrawn, still shown");
        assert_eq!(
            tasks(&worker).len(),
            1,
            "carrying leaves the live one alone"
        );

        worker.revoke(&a);
        assert!(tasks(&worker).is_empty());
        assert_eq!(withdrawn(worker.transcript(&a).unwrap().items()), 1);
        // Withdrawn for good: delivering the same call again revives nothing.
        worker.on_event(&mut world.index, inbound(g, "peer/tool/call", call_again));
        assert!(tasks(&worker).is_empty());
    }

    /// An `approval/requested` for a content read whose outcome is unknown, and the calls that
    /// may follow it.
    struct Repeat {
        session: String,
        turn: String,
    }
    impl Repeat {
        fn approval(&self, id: &str, tool_call_id: &str, args: &Value) -> Value {
            json!({
                "session_id": self.session, "approval_id": id, "turn_id": self.turn,
                "tool_name": "arcnix_files_read", "title": "Run again?", "body": "",
                "typed_details": {"kind": "host_tool", "host_tool": {
                    "app": "arcnix", "tool": "arcnix.files.read", "args": args, "risk": "read",
                    "outward": true, "calling_kind": "system", "calling_session_id": self.session,
                    "tool_call_id": tool_call_id, "outcome_unknown_before": true,
                }},
            })
        }
        fn call(&self, call_id: &str, tool_call_id: &str, args: &Value, confirm: bool) -> Value {
            json!({
                "call_id": call_id, "session_id": self.session, "turn_id": self.turn,
                "tool_call_id": tool_call_id, "name": "arcnix.files.read",
                "args_digest": args_digest(args), "args": args, "tools_version": 1,
                "confirm_required": confirm, "timeout_ms": 180_000,
            })
        }
    }

    fn repeating(world: &mut World) -> (Worker<Host>, Asked, Repeat) {
        let (mut worker, asked) = opened(world, Box::new(faithful));
        let a = world.a.clone();
        let permitted = all_tools();
        let ticket = worker.ticket(&a).unwrap();
        let Sent::Turn(turn) = worker
            .send(&checks(world, &permitted), &ticket, "Read nginx.conf")
            .unwrap()
        else {
            panic!("a new turn")
        };
        (worker, asked, Repeat { session: a, turn })
    }

    fn errors(asked: &Asked, count: usize) -> Vec<Value> {
        arrived(asked, "peer/tool/result", count)
            .into_iter()
            .map(|params| params["error"]["kind"].clone())
            .collect()
    }

    /// Slice 6: a server read runs on a reader thread, so a read stuck on the server blocks
    /// nothing here. While one is held, its cancel, its deadline and the runtime's retirement each
    /// take effect at once; the read is told to stop, its connection is closed on retirement, and
    /// nothing it read is sent. A read that finishes in time opens its card as before.
    #[test]
    fn a_held_read_blocks_nothing_on_the_copilots_thread() {
        let mut world = World::new();
        let gate = Arc::new(Gate::default());
        let (mut worker, asked) = opened_with(&mut world, Box::new(faithful), Arc::clone(&gate));
        let a = world.a.clone();
        let permitted = all_tools();
        let ticket = worker.ticket(&a).unwrap();
        let Sent::Turn(turn) = worker
            .send(&checks(&world, &permitted), &ticket, "Why is nginx down?")
            .unwrap()
        else {
            panic!("a new turn")
        };
        let g = worker.generation();
        let call = |n: u32, tool: &str, args: Value| {
            json!({
                "call_id": format!("call-{n}"), "session_id": a, "turn_id": turn,
                "tool_call_id": format!("tc-{n}"), "name": tool,
                "args_digest": args_digest(&args), "args": args, "tools_version": 1,
                "confirm_required": tool == "arcnix.files.read", "timeout_ms": 180_000,
            })
        };
        let disks = |n| call(n, "arcnix.server.disks", json!({}));
        let read = |n| {
            call(
                n,
                "arcnix.files.read",
                json!({"path": "/etc/nginx/nginx.conf"}),
            )
        };
        let results = |asked: &Asked| written(asked, "peer/tool/result");
        gate.hold("server-1");

        // Cancelled while held: told to stop, its connection cut, answered by nobody. Stubborn
        // reads ignore the stop, so each is still running when it is cut; a read that stopped
        // first leaves nothing to cut, and the cut would go unseen.
        worker.on_event(&mut world.index, inbound(g, "peer/tool/call", disks(1)));
        until("the read starts", || gate.entered() == 1);
        gate.set_stubborn(true);
        let cancel = json!({"session_id": a, "call_id": "call-1"});
        worker.on_event(&mut world.index, inbound(g, "peer/tool/cancel", cancel));
        assert_eq!(gate.closed().len(), 1, "cut at the cancel");
        gate.set_stubborn(false);
        until("the read stops", || gate.stopped() == 1);

        // Past its deadline while held: answered at once, then told to stop.
        let t0 = Instant::now();
        worker.on_event_at(&mut world.index, inbound(g, "peer/tool/call", disks(2)), t0);
        until("the read starts", || gate.entered() == 2);
        gate.set_stubborn(true);
        worker.expire_due(t0 + executor::READ_METADATA - Duration::from_millis(1));
        assert!(results(&asked).is_empty(), "still within its deadline");
        worker.expire_due(t0 + executor::READ_METADATA);
        assert_eq!(errors(&asked, 1), [json!("timeout")]);
        assert_eq!(gate.closed().len(), 2, "cut at its deadline");
        gate.set_stubborn(false);
        until("the read stops", || gate.stopped() == 2);

        // A content read held past the time the person needs: insufficient_time, no card.
        worker.on_event_at(&mut world.index, inbound(g, "peer/tool/call", read(3)), t0);
        until("the read starts", || gate.entered() == 3);
        gate.set_stubborn(true);
        worker.expire_due(t0 + executor::READ_CONTENT);
        assert_eq!(errors(&asked, 2)[1], json!("timeout"));
        assert_eq!(gate.closed().len(), 3);
        gate.set_stubborn(false);
        until("the read stops", || gate.stopped() == 3);
        assert_eq!(worker.cards().count(), 0);

        // Released in time: its card opens as before.
        gate.release("server-1");
        worker.on_event(&mut world.index, inbound(g, "peer/tool/call", read(4)));
        worker.finish_reads(Instant::now());
        let card = worker.cards().next().expect("its consent card");
        assert_eq!(card.call_id, "call-4");

        // Retired while held: the read is told to stop and its connection closed.
        gate.hold("server-1");
        worker.on_event(&mut world.index, inbound(g, "peer/tool/call", disks(5)));
        until("the read starts", || gate.entered() == 5);
        worker.retire();
        until("the read stops", || gate.stopped() == 4);
        assert_eq!(gate.closed(), vec![host_identity(); 4]);
        until("the reader ends", || worker.pool().threads() == 0);
        worker.finish_reads(Instant::now());
        let sent = results(&asked);
        assert_eq!(
            sent.len(),
            2,
            "only the two late reads were answered: {sent:?}"
        );
        assert!(sent.iter().all(|result| result["error"].is_object()));
    }

    /// M3b review: an allowed card whose place is asked for again is answered from a thread of its
    /// own, once, with the content only if the place is still there.
    #[test]
    fn an_allowed_card_waits_for_its_place_to_be_found() {
        for there in [true, false] {
            let mut world = World::new();
            let gate = Arc::new(Gate::default());
            *gate.there.lock().unwrap() = Some(there);
            let (mut worker, asked) =
                opened_with(&mut world, Box::new(faithful), Arc::clone(&gate));
            let a = world.a.clone();
            let ticket = worker.ticket(&a).unwrap();
            let Sent::Turn(turn) = worker
                .send(&checks(&world, &all_tools()), &ticket, "Why is nginx down?")
                .unwrap()
            else {
                panic!("a new turn")
            };
            let args = json!({"path": "/etc/nginx/nginx.conf"});
            let call = json!({
                "call_id": "call-1", "session_id": a, "turn_id": turn, "tool_call_id": "tc-1",
                "name": "arcnix.files.read", "args_digest": args_digest(&args), "args": args,
                "tools_version": 1, "confirm_required": true, "timeout_ms": 180_000,
            });
            let g = worker.generation();
            worker.on_event(&mut world.index, inbound(g, "peer/tool/call", call));
            worker.finish_reads(Instant::now());
            assert_eq!(worker.cards().count(), 1);

            assert_eq!(worker.decide("call-1", Decision::Allow), Handled::Reading);
            assert_eq!(worker.cards().count(), 0, "no second Allow");
            let mut news = Vec::new();
            until("the place answers", || {
                news.extend(worker.pool().take_runs());
                !news.is_empty()
            });
            for news in news {
                assert_eq!(worker.on_run(news), a);
            }
            let results = arrived(&asked, "peer/tool/result", 1);
            assert_eq!(results.len(), 1);
            assert_eq!(results[0]["data"].is_object(), there, "{results:?}");
            assert_eq!(results[0]["error"].is_object(), !there);
        }
    }

    /// The re-run path (design: Re-run path). The runtime's request to repeat a content read opens
    /// a card frozen from it. Allowing approves it once and lets exactly one matching call through,
    /// which still opens its own consent card. A call without the app's confirmation that matches
    /// no allowed repeat is refused, and so is a second call for the same repeat.
    #[test]
    fn a_repeated_read_is_asked_again_and_bound_once() {
        let mut world = World::new();
        let (mut worker, asked, repeat) = repeating(&mut world);
        let g = worker.generation();
        let args = json!({"path": "/etc/nginx/nginx.conf"});
        let event = |worker: &mut Worker<Host>, world: &mut World, method: &str, params: Value| {
            worker.on_event(&mut world.index, inbound(g, method, params));
            worker.finish_reads(Instant::now());
        };

        // Nothing allowed: a call without the app's confirmation is refused.
        event(
            &mut worker,
            &mut world,
            "peer/tool/call",
            repeat.call("c-0", "tc-0", &args, false),
        );
        assert_eq!(errors(&asked, 1), [json!("not_approved")]);
        assert_eq!(worker.cards().count(), 0);

        event(
            &mut worker,
            &mut world,
            "approval/requested",
            repeat.approval("ap-1", "tc-1", &args),
        );
        let cards: Vec<_> = worker.reruns().collect();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].rerun.tool, "arcnix.files.read");
        assert_eq!(cards[0].args, args);
        assert!(
            arrived(&asked, "approval/respond", 0).is_empty(),
            "waits for the person"
        );

        assert!(worker.rerun("ap-1", true, Instant::now()));
        assert_eq!(
            arrived(&asked, "approval/respond", 1),
            [json!({"session_id": repeat.session, "approval_id": "ap-1", "decision": "approve"})]
        );
        assert_eq!(worker.reruns().count(), 0, "answered");
        assert!(!worker.rerun("ap-1", true, Instant::now()), "answered once");

        // Other arguments, or another tool call, do not match the allowed repeat.
        let other = json!({"path": "/etc/passwd"});
        event(
            &mut worker,
            &mut world,
            "peer/tool/call",
            repeat.call("c-1", "tc-1", &other, false),
        );
        event(
            &mut worker,
            &mut world,
            "peer/tool/call",
            repeat.call("c-2", "tc-9", &args, false),
        );
        assert_eq!(
            errors(&asked, 3)[1..],
            [json!("not_approved"), json!("not_approved")]
        );

        // The matching call is read, and asks before anything is sent.
        event(
            &mut worker,
            &mut world,
            "peer/tool/call",
            repeat.call("c-3", "tc-1", &args, false),
        );
        let card = worker.cards().next().expect("its own consent card");
        assert_eq!(card.call_id, "c-3");
        assert_eq!(errors(&asked, 3).len(), 3, "nothing sent yet");

        // A second call for the same repeat is refused.
        event(
            &mut worker,
            &mut world,
            "peer/tool/call",
            repeat.call("c-4", "tc-1", &args, false),
        );
        assert_eq!(errors(&asked, 4)[3], json!("not_approved"));
    }

    /// A re-run card is declined, without asking the person, when it cannot be matched: another
    /// session, a tool the session does not hold as content, another turn, invalid arguments, or a
    /// second request for the same tool call. Declining a card answers deny and lets nothing
    /// through.
    #[test]
    fn a_repeat_that_does_not_match_is_declined() {
        let mut world = World::new();
        let (mut worker, asked, repeat) = repeating(&mut world);
        let g = worker.generation();
        let args = json!({"path": "/etc/nginx/nginx.conf"});
        let mut requests = Vec::new();
        let mut other_session = repeat.approval("ap-s", "tc-s", &args);
        other_session["typed_details"]["host_tool"]["calling_session_id"] = json!("elsewhere");
        requests.push(other_session);
        let mut metadata = repeat.approval("ap-m", "tc-m", &json!({}));
        metadata["typed_details"]["host_tool"]["tool"] = json!("arcnix.server.disks");
        requests.push(metadata);
        let mut other_turn = repeat.approval("ap-t", "tc-t", &args);
        other_turn["turn_id"] = json!("T-old");
        requests.push(other_turn);
        requests.push(repeat.approval("ap-a", "tc-a", &json!({"path": "relative"})));
        requests.push(repeat.approval("ap-1", "tc-1", &args));
        requests.push(repeat.approval("ap-2", "tc-1", &args));
        for request in requests {
            worker.on_event(&mut world.index, inbound(g, "approval/requested", request));
        }
        let denied: Vec<_> = arrived(&asked, "approval/respond", 5)
            .into_iter()
            .map(|params| (params["approval_id"].clone(), params["decision"].clone()))
            .collect();
        let deny = json!("deny");
        assert_eq!(
            denied,
            ["ap-s", "ap-m", "ap-t", "ap-a", "ap-2"].map(|id| (json!(id), deny.clone()))
        );
        assert_eq!(worker.reruns().count(), 1);

        assert!(worker.rerun("ap-1", false, Instant::now()));
        let answered = arrived(&asked, "approval/respond", 6);
        assert_eq!(answered[5]["decision"], "deny");
        worker.on_event(
            &mut world.index,
            inbound(
                g,
                "peer/tool/call",
                repeat.call("c-1", "tc-1", &args, false),
            ),
        );
        worker.finish_reads(Instant::now());
        assert_eq!(errors(&asked, 1), [json!("not_approved")]);
    }

    /// Review 6: the deadlines hold at the moment of the decision and of the call, with no sweep
    /// in between. An answer at or after the card's time declines it as expired, whatever was
    /// chosen, and lets nothing through; an answer just in time is taken. An allowed repeat whose
    /// call comes at or after its dispatch time is forgotten before the call can use it; a call
    /// just in time is let through to its own consent card.
    #[test]
    fn repeat_deadlines_hold_without_a_sweep() {
        let args = json!({"path": "/etc/nginx/nginx.conf"});
        let ms = Duration::from_millis(1);
        let mut world = World::new();
        let (mut worker, asked, repeat) = repeating(&mut world);
        let g = worker.generation();
        let t0 = Instant::now();
        let at = |worker: &mut Worker<Host>, world: &mut World, method: &str, params, now| {
            // Received when it is handled: the test's clock, not the wall clock.
            let mut event = inbound(g, method, params);
            if let Event::Inbound(inbound) = &mut event {
                inbound.received = now;
            }
            worker.on_event_at(&mut world.index, event, now);
            worker.finish_reads(now);
        };
        let decisions = |asked: &Asked, count: usize| -> Vec<(Value, Value)> {
            arrived(asked, "approval/respond", count)
                .into_iter()
                .map(|params| (params["approval_id"].clone(), params["decision"].clone()))
                .collect()
        };

        // Decision time: one millisecond late, exactly at the deadline, and a late Decline. Each
        // card is asked a second apart, so each answer is the only one due: no case is closed by
        // another's expiry.
        let second = Duration::from_secs(1);
        let cases = [
            ("ap-late", "tc-1", t0, true, RERUN_TTL + ms),
            ("ap-edge", "tc-2", t0 + second, true, RERUN_TTL),
            ("ap-deny", "tc-3", t0 + 2 * second, false, RERUN_TTL + ms),
        ];
        for (id, tc, asked_at, ..) in cases {
            let request = repeat.approval(id, tc, &args);
            at(
                &mut worker,
                &mut world,
                "approval/requested",
                request,
                asked_at,
            );
        }
        for (n, (id, _, asked_at, allow, after)) in cases.into_iter().enumerate() {
            assert_eq!(
                worker.reruns().count(),
                3 - n,
                "{id}: still open before its answer"
            );
            assert!(!worker.rerun(id, allow, asked_at + after), "{id}: refused");
            assert_eq!(worker.reruns().count(), 2 - n, "{id}: only this card ended");
            let last = decisions(&asked, n + 1)[n].clone();
            assert_eq!(last, (json!(id), json!("deny")), "{id}: declined");
        }
        let notes = worker.transcript(&repeat.session).unwrap().items();
        assert_eq!(notes.last(), Some(&Item::Notice(EXPIRED_RERUN.into())));
        // Nothing was let through by the late allow.
        let late_call = repeat.call("c-late", "tc-1", &args, false);
        at(
            &mut worker,
            &mut world,
            "peer/tool/call",
            late_call,
            t0 + RERUN_TTL + ms,
        );
        assert_eq!(errors(&asked, 1), [json!("not_approved")]);
        assert_eq!(worker.cards().count(), 0);

        // On-time control: allowed one millisecond before the deadline.
        let t1 = t0 + RERUN_TTL;
        at(
            &mut worker,
            &mut world,
            "approval/requested",
            repeat.approval("ap-on", "tc-4", &args),
            t1,
        );
        let allowed_at = t1 + RERUN_TTL - ms;
        assert!(worker.rerun("ap-on", true, allowed_at));
        assert_eq!(decisions(&asked, 4)[3], (json!("ap-on"), json!("approve")));

        // Dispatch time: the call comes exactly at its deadline, with no sweep since the answer.
        let call = repeat.call("c-edge", "tc-4", &args, false);
        at(
            &mut worker,
            &mut world,
            "peer/tool/call",
            call,
            allowed_at + RERUN_DISPATCH,
        );
        assert_eq!(errors(&asked, 2)[1], json!("not_approved"));
        assert_eq!(worker.cards().count(), 0, "no consent card for a late call");
        // The permission was not left behind for a later call either.
        let call = repeat.call("c-again", "tc-4", &args, false);
        at(
            &mut worker,
            &mut world,
            "peer/tool/call",
            call,
            allowed_at + RERUN_DISPATCH,
        );
        assert_eq!(errors(&asked, 3)[2], json!("not_approved"));

        // On-time control: the call comes one millisecond before its deadline.
        let t2 = allowed_at + RERUN_DISPATCH;
        at(
            &mut worker,
            &mut world,
            "approval/requested",
            repeat.approval("ap-in", "tc-5", &args),
            t2,
        );
        assert!(worker.rerun("ap-in", true, t2));
        let call = repeat.call("c-in", "tc-5", &args, false);
        at(
            &mut worker,
            &mut world,
            "peer/tool/call",
            call,
            t2 + RERUN_DISPATCH - ms,
        );
        let card = worker.cards().next().expect("its own consent card");
        assert_eq!(card.call_id, "c-in");
        assert_eq!(errors(&asked, 3).len(), 3, "nothing sent before consent");
    }

    /// A re-run card ends with what it was asked under: its time, its turn, the session's
    /// registration, the server's SSH connection and the runtime connection. An allowed repeat
    /// whose call did not come is forgotten.
    #[test]
    fn a_repeat_ends_with_its_time_turn_and_connection() {
        let args = json!({"path": "/etc/nginx/nginx.conf"});
        let start = Instant::now();

        // Unanswered past its time: declined and noted.
        let mut world = World::new();
        let (mut worker, asked, repeat) = repeating(&mut world);
        let g = worker.generation();
        let request = repeat.approval("ap-1", "tc-1", &args);
        worker.on_event(&mut world.index, inbound(g, "approval/requested", request));
        worker.expire_due(start + RERUN_TTL - Duration::from_secs(5));
        assert_eq!(worker.reruns().count(), 1);
        worker.expire_due(Instant::now() + RERUN_TTL);
        assert_eq!(worker.reruns().count(), 0);
        assert_eq!(
            arrived(&asked, "approval/respond", 1)[0]["decision"],
            "deny"
        );
        let notes = worker.transcript(&repeat.session).unwrap().items();
        assert_eq!(notes.last(), Some(&Item::Notice(EXPIRED_RERUN.into())));

        // Allowed, but its call did not come in time: forgotten.
        let request = repeat.approval("ap-2", "tc-2", &args);
        worker.on_event(&mut world.index, inbound(g, "approval/requested", request));
        assert!(worker.rerun("ap-2", true, start));
        worker.expire_due(Instant::now() + RERUN_DISPATCH);
        let call = repeat.call("c-2", "tc-2", &args, false);
        worker.on_event(&mut world.index, inbound(g, "peer/tool/call", call));
        worker.finish_reads(Instant::now());
        assert_eq!(errors(&asked, 1), [json!("not_approved")]);

        // Allowed, then the session's registration was revoked: forgotten. An open card of the
        // session is declined.
        let request = repeat.approval("ap-3", "tc-3", &args);
        worker.on_event(&mut world.index, inbound(g, "approval/requested", request));
        assert!(worker.rerun("ap-3", true, Instant::now()));
        let request = repeat.approval("ap-7", "tc-7", &args);
        worker.on_event(&mut world.index, inbound(g, "approval/requested", request));
        worker.revoke(&repeat.session);
        assert_eq!(worker.reruns().count(), 0);
        let answered = arrived(&asked, "approval/respond", 4);
        assert_eq!(
            (&answered[3]["approval_id"], &answered[3]["decision"]),
            (&json!("ap-7"), &json!("deny"))
        );
        let call = repeat.call("c-3", "tc-3", &args, false);
        worker.on_event(&mut world.index, inbound(g, "peer/tool/call", call));
        worker.finish_reads(Instant::now());
        assert_eq!(worker.cards().count(), 0);

        // An open card goes with the SSH connection of its server, declined.
        let mut world = World::new();
        let (mut worker, asked, repeat) = repeating(&mut world);
        let g = worker.generation();
        let request = repeat.approval("ap-4", "tc-4", &args);
        worker.on_event(&mut world.index, inbound(g, "approval/requested", request));
        worker.identity_changed("server-1", "deploy", None);
        assert_eq!(worker.reruns().count(), 0);
        assert_eq!(
            arrived(&asked, "approval/respond", 1)[0]["decision"],
            "deny"
        );

        // And with its turn.
        let request = repeat.approval("ap-5", "tc-5", &args);
        worker.on_event(&mut world.index, inbound(g, "approval/requested", request));
        assert_eq!(worker.reruns().count(), 1);
        let outcome = json!({"outcome": "completed"});
        let terminal = envelope(&repeat.session, &repeat.turn, 1, "turn_terminal", outcome);
        worker.on_event(
            &mut world.index,
            inbound(g, "projection/envelope", terminal),
        );
        assert_eq!(worker.reruns().count(), 0, "its turn ended");

        // A retired connection writes nothing more, and keeps no card.
        let mut world = World::new();
        let (mut worker, _asked, repeat) = repeating(&mut world);
        let g = worker.generation();
        let request = repeat.approval("ap-6", "tc-6", &args);
        worker.on_event(&mut world.index, inbound(g, "approval/requested", request));
        worker.retire();
        assert_eq!(worker.reruns().count(), 0);
    }
}
