//! Steers and drafts: text the person wrote that the runtime may not have kept.
//!
//! While a turn runs, the person can steer it. The runtime either uses a steer, or returns it in
//! `turn/steer_dropped` before the turn's terminal frame. A steer it used is not necessarily saved.
//! Every text the copilot holds back becomes a draft:
//!
//! - a returned steer;
//! - a used steer that the transcript does not hold;
//! - a refused steer.
//!
//! The rules (design: Turns, Drafts, Revisions 4.4 and 4.5):
//!
//! - A draft is bound to the destination its input was written for: conversation, session,
//!   recipient, server and account. A later change of the conversation's binding does not move it.
//! - A returned steer comes back once. A repeated or retired drop restores nothing.
//! - Whether a used steer was saved is decided from `session/hydrate`, by the steer's turn and
//!   exact text, and repeated texts are counted one by one. When the transcript cannot say, the
//!   draft is unresolved: it stays visible and nothing resends it on its own.
//! - Resend is the person's action on one draft. It checks the destination, reads the transcript
//!   again, and sends nothing if the text is there now. One saved row retires at most one draft.
//!   The destination and the runtime connection are checked again in the same step that starts the
//!   turn, and any change keeps the draft. A send whose outcome is unknown is not repeated.
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::{Mutex, PoisonError};

use super::protocol::{SteerDropped, UserRow};

/// Where an input was written.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Destination {
    pub conversation: String,
    pub session_id: String,
    pub recipient: String,
    pub server: String,
    pub account: String,
}

/// The runtime connection, as far as drafts need it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionView {
    pub generation: u64,
    pub retired: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SteerId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DraftId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SteerState {
    /// Written; its answer has not been read.
    Sending,
    Accepted,
    Refused,
    /// Returned by the runtime.
    Dropped,
    /// Used by the runtime; whether it was saved is not decided yet.
    Consumed,
    Persisted,
    /// Used and not saved.
    Recoverable,
    /// Used, and the transcript cannot say whether it was saved.
    Unresolved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftOrigin {
    Dropped,
    Refused,
    NotSaved,
    Unresolved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftState {
    Open,
    Unresolved,
    /// A Resend is in progress.
    Sending,
    Sent,
    /// The transcript already held the text.
    AlreadySaved,
    /// A Resend's outcome is unknown. It is never repeated.
    Uncertain,
}

/// Why the transcript cannot say whether a text was saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unresolved {
    TranscriptUnavailable(String),
    NonTextUserContent,
    MatchWithoutTurn,
    PromptUnknown,
    EqualsPrompt,
}
impl fmt::Display for Unresolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TranscriptUnavailable(why) => write!(f, "the transcript cannot be read: {why}"),
            Self::NonTextUserContent => f.write_str("the turn holds content that is not text"),
            Self::MatchWithoutTurn => f.write_str("a matching message has no turn"),
            Self::PromptUnknown => f.write_str("the turn's own text is unknown"),
            Self::EqualsPrompt => f.write_str("the text equals the turn's own text"),
        }
    }
}

/// The text the runtime makes of a turn's or a steer's input items, as Octos's `prompt_text` does
/// ([turn_helpers.rs](https://github.com/octos-org/octos/blob/2bf49c1df1b751bf3816768f5e5d46540c7b7241/crates/octos-server/src/api/oup/turn_helpers.rs#L823-L833)):
/// each non-empty item trimmed, joined with newlines. `None` when no item has text, which the
/// runtime refuses. Drops and transcripts hold this text, not what the person typed.
pub fn processed<S: AsRef<str>>(items: &[S]) -> Option<String> {
    let parts: Vec<&str> = items
        .iter()
        .map(|item| item.as_ref().trim())
        .filter(|item| !item.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

#[derive(Clone, Debug)]
pub struct Steer {
    pub id: SteerId,
    pub destination: Destination,
    /// The runtime connection the steer was written on.
    pub generation: u64,
    pub turn_id: String,
    /// What the person typed, restored as typed.
    pub text: String,
    /// The text the runtime holds for it: drops and transcript rows are matched against this.
    matched: String,
    pub state: SteerState,
    pub unresolved: Option<Unresolved>,
    restored: bool,
}

#[derive(Clone, Debug)]
pub struct Draft {
    pub id: DraftId,
    pub destination: Destination,
    pub turn_id: String,
    pub text: String,
    matched: String,
    pub origin: DraftOrigin,
    pub state: DraftState,
    pub steer: SteerId,
    /// The turn a Resend started.
    pub sent_turn: Option<String>,
}

/// What a `turn/steer_dropped` notification did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropClass {
    /// Every input matched a pending steer and was restored.
    Matched(usize),
    Partial {
        restored: usize,
        unmatched: usize,
    },
    /// No input matched a pending steer of that connection, session and turn.
    Uncorrelated,
    /// The turn's drop was already applied.
    Duplicate,
    /// The notification came from a connection that is no longer current.
    RetiredGeneration,
}

/// What reading a steer's answer did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SteerAnswer {
    /// Accepted; the turn decides what happens next.
    Waiting,
    /// Refused; its text is a draft, unless it already was one.
    Refused(Option<DraftId>),
    /// Accepted after the turn had already ended without returning it: the runtime used it. Check
    /// the transcript with [`Ledger::settle`].
    ConsumedLate,
}

/// Steers and drafts of every conversation. Keep it behind one lock.
#[derive(Debug, Default)]
pub struct Ledger {
    steers: Vec<Steer>,
    drafts: Vec<Draft>,
    prompts: HashMap<(String, String), Vec<String>>,
    terminals: HashSet<(u64, String, String)>,
    drops: HashSet<(u64, String, String)>,
    next: u64,
}
impl Ledger {
    /// Records a turn's own text items, so a steer equal to them is never taken as saved.
    pub fn record_prompt(&mut self, session_id: &str, turn_id: &str, items: Vec<String>) {
        self.prompts
            .insert((session_id.to_owned(), turn_id.to_owned()), items);
    }

    /// Records a steer before its request is written.
    pub fn record_steer(
        &mut self,
        destination: Destination,
        generation: u64,
        turn_id: &str,
        text: &str,
    ) -> SteerId {
        self.next += 1;
        let id = SteerId(self.next);
        self.steers.push(Steer {
            id,
            destination,
            generation,
            turn_id: turn_id.to_owned(),
            // The person's text comes back as typed; the runtime holds it as sent.
            text: super::text_policy::unescape(text).to_owned(),
            matched: processed(&[text]).unwrap_or_default(),
            state: SteerState::Sending,
            unresolved: None,
            restored: false,
        });
        id
    }

    /// Applies a steer's answer: whether the runtime accepted it.
    pub fn on_steer_answer(&mut self, id: SteerId, accepted: bool) -> SteerAnswer {
        let Some(index) = self.steers.iter().position(|steer| steer.id == id) else {
            return SteerAnswer::Waiting;
        };
        let steer = &mut self.steers[index];
        if steer.state == SteerState::Sending {
            steer.state = if accepted {
                SteerState::Accepted
            } else {
                SteerState::Refused
            };
        }
        if !accepted {
            return SteerAnswer::Refused(self.restore(index, DraftOrigin::Refused));
        }
        let steer = &mut self.steers[index];
        let ended = (
            steer.generation,
            steer.destination.session_id.clone(),
            steer.turn_id.clone(),
        );
        if steer.state == SteerState::Accepted && self.terminals.contains(&ended) {
            steer.state = SteerState::Consumed;
            return SteerAnswer::ConsumedLate;
        }
        SteerAnswer::Waiting
    }

    /// Applies a `turn/steer_dropped` notification read on connection `generation`.
    pub fn on_steer_dropped(
        &mut self,
        generation: u64,
        current: ConnectionView,
        dropped: &SteerDropped,
    ) -> DropClass {
        if generation != current.generation || current.retired {
            return DropClass::RetiredGeneration;
        }
        let key = (
            generation,
            dropped.session_id.clone(),
            dropped.turn_id.clone(),
        );
        if self.drops.contains(&key) {
            return DropClass::Duplicate;
        }
        let (mut restored, mut unmatched) = (0, 0);
        for text in &dropped.inputs {
            let pending = self.steers.iter().position(|steer| {
                steer.generation == generation
                    && steer.destination.session_id == dropped.session_id
                    && steer.turn_id == dropped.turn_id
                    && steer.matched == *text
                    && matches!(steer.state, SteerState::Sending | SteerState::Accepted)
            });
            let Some(index) = pending else {
                unmatched += 1;
                continue;
            };
            self.steers[index].state = SteerState::Dropped;
            if self.restore(index, DraftOrigin::Dropped).is_some() {
                restored += 1;
            }
        }
        if restored == 0 {
            return DropClass::Uncorrelated;
        }
        // Only a drop that matched claims the turn's one drop.
        self.drops.insert(key);
        if unmatched == 0 {
            DropClass::Matched(restored)
        } else {
            DropClass::Partial {
                restored,
                unmatched,
            }
        }
    }

    /// Applies a turn's terminal frame. Drops are read in stream order before it, so an accepted
    /// steer still pending here was used. Returns those steers: check the transcript with
    /// [`Ledger::settle`].
    pub fn on_turn_terminal(
        &mut self,
        generation: u64,
        session_id: &str,
        turn_id: &str,
    ) -> Vec<SteerId> {
        self.terminals
            .insert((generation, session_id.to_owned(), turn_id.to_owned()));
        let mut consumed = Vec::new();
        for steer in &mut self.steers {
            if steer.generation == generation
                && steer.destination.session_id == session_id
                && steer.turn_id == turn_id
                && steer.state == SteerState::Accepted
            {
                steer.state = SteerState::Consumed;
                consumed.push(steer.id);
            }
        }
        consumed
    }

    /// Decides whether used steers were saved, from the session's transcript or the reason it could
    /// not be read. Each saved row accounts for one steer; the rest become drafts.
    pub fn settle(
        &mut self,
        session_id: &str,
        consumed: &[SteerId],
        transcript: Result<&[UserRow], String>,
    ) {
        let groups: BTreeSet<(String, String)> = self
            .steers
            .iter()
            .filter(|steer| {
                consumed.contains(&steer.id) && steer.destination.session_id == session_id
            })
            .map(|steer| (steer.turn_id.clone(), steer.matched.clone()))
            .collect();
        for (turn_id, text) in groups {
            let saved = match &transcript {
                Ok(rows) => self.saved_count(rows, session_id, &turn_id, &text),
                Err(why) => Err(Unresolved::TranscriptUnavailable(why.clone())),
            };
            let waiting: Vec<usize> = (0..self.steers.len())
                .filter(|index| {
                    let steer = &self.steers[*index];
                    consumed.contains(&steer.id)
                        && steer.state == SteerState::Consumed
                        && steer.destination.session_id == session_id
                        && steer.turn_id == turn_id
                        && steer.matched == text
                })
                .collect();
            match saved {
                Err(why) => {
                    for index in waiting {
                        self.steers[index].state = SteerState::Unresolved;
                        self.steers[index].unresolved = Some(why.clone());
                        self.restore(index, DraftOrigin::Unresolved);
                    }
                }
                Ok(count) => {
                    let mut left = count.saturating_sub(self.claimed(session_id, &turn_id, &text));
                    for index in waiting {
                        if left > 0 {
                            self.steers[index].state = SteerState::Persisted;
                            left -= 1;
                        } else {
                            self.steers[index].state = SteerState::Recoverable;
                            self.restore(index, DraftOrigin::NotSaved);
                        }
                    }
                }
            }
        }
    }

    /// How many user rows of turn `turn_id` hold exactly `text`, or why the transcript cannot say.
    pub fn saved_count(
        &self,
        rows: &[UserRow],
        session_id: &str,
        turn_id: &str,
        text: &str,
    ) -> Result<usize, Unresolved> {
        let in_turn: Vec<&UserRow> = rows
            .iter()
            .filter(|row| {
                row.thread_id
                    .as_deref()
                    .is_none_or(|thread| thread == turn_id)
            })
            .collect();
        if in_turn.iter().any(|row| row.content.is_none()) {
            return Err(Unresolved::NonTextUserContent);
        }
        let hits: Vec<&&UserRow> = in_turn
            .iter()
            .filter(|row| row.content.as_deref() == Some(text))
            .collect();
        if hits.iter().any(|row| row.thread_id.is_none()) {
            return Err(Unresolved::MatchWithoutTurn);
        }
        if hits.is_empty() {
            return Ok(0);
        }
        let Some(items) = self
            .prompts
            .get(&(session_id.to_owned(), turn_id.to_owned()))
        else {
            return Err(Unresolved::PromptUnknown);
        };
        let joined = [
            items.join("\n"),
            items.join("\n\n"),
            items.concat(),
            processed(items).unwrap_or_default(),
        ];
        if items.iter().chain(&joined).any(|prompt| prompt == text) {
            return Err(Unresolved::EqualsPrompt);
        }
        Ok(hits.len())
    }

    /// Saved rows of (session, turn, text) already accounted for: persisted steers, and drafts
    /// retired as already saved.
    fn claimed(&self, session_id: &str, turn_id: &str, text: &str) -> usize {
        let steers = self.steers.iter().filter(|steer| {
            steer.state == SteerState::Persisted
                && steer.destination.session_id == session_id
                && steer.turn_id == turn_id
                && steer.matched == text
        });
        let drafts = self.drafts.iter().filter(|draft| {
            draft.state == DraftState::AlreadySaved
                && draft.destination.session_id == session_id
                && draft.turn_id == turn_id
                && draft.matched == text
        });
        steers.count() + drafts.count()
    }

    /// Turns a steer into a draft, once.
    fn restore(&mut self, index: usize, origin: DraftOrigin) -> Option<DraftId> {
        let steer = &mut self.steers[index];
        if steer.restored {
            return None;
        }
        steer.restored = true;
        self.next += 1;
        let id = DraftId(self.next);
        self.drafts.push(Draft {
            id,
            destination: steer.destination.clone(),
            turn_id: steer.turn_id.clone(),
            text: steer.text.clone(),
            matched: steer.matched.clone(),
            origin,
            state: if origin == DraftOrigin::Unresolved {
                DraftState::Unresolved
            } else {
                DraftState::Open
            },
            steer: steer.id,
            sent_turn: None,
        });
        Some(id)
    }

    pub fn steer(&self, id: SteerId) -> Option<&Steer> {
        self.steers.iter().find(|steer| steer.id == id)
    }

    pub fn draft(&self, id: DraftId) -> Option<&Draft> {
        self.drafts.iter().find(|draft| draft.id == id)
    }

    /// The drafts the composer offers for a conversation.
    pub fn offered<'a>(&'a self, conversation: &'a str) -> impl Iterator<Item = &'a Draft> {
        self.drafts.iter().filter(move |draft| {
            draft.destination.conversation == conversation
                && matches!(draft.state, DraftState::Open | DraftState::Unresolved)
        })
    }

    fn draft_mut(&mut self, id: DraftId) -> Option<&mut Draft> {
        self.drafts.iter_mut().find(|draft| draft.id == id)
    }
}

/// Why a Resend sent nothing. The draft stays, except when the text was already saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResendRefusal {
    NoSuchDraft,
    OtherConversation,
    NotResendable(DraftState),
    DestinationChanged(Vec<DestinationProblem>),
    Restarting,
    Unresolved(Unresolved),
    AlreadySaved,
    Blocked(String),
    /// The turn may have started; the draft is marked uncertain and never resent.
    OutcomeUnknown(String),
}
impl fmt::Display for ResendRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSuchDraft => f.write_str("the draft no longer exists"),
            Self::OtherConversation => f.write_str("the draft belongs to another conversation"),
            Self::NotResendable(DraftState::Sending) => f.write_str("the draft is being sent"),
            Self::NotResendable(state) => write!(f, "the draft cannot be sent again ({state:?})"),
            Self::DestinationChanged(problems) => {
                f.write_str("the draft's destination changed: ")?;
                let reasons: Vec<String> = problems.iter().map(ToString::to_string).collect();
                f.write_str(&reasons.join(", "))
            }
            Self::Restarting => f.write_str("the copilot is restarting"),
            Self::Unresolved(why) => write!(f, "cannot tell whether the text was saved: {why}"),
            Self::AlreadySaved => f.write_str("the text is already in the conversation"),
            Self::Blocked(why) => write!(f, "sending is blocked: {why}"),
            Self::OutcomeUnknown(why) => write!(f, "the outcome is unknown: {why}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DestinationProblem {
    ConnectionChanged,
    ConversationChanged,
    OtherRecipient,
    OtherIdentity,
}
impl fmt::Display for DestinationProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ConnectionChanged => {
                "the copilot runtime restarted after the transcript was checked"
            }
            Self::ConversationChanged => "the conversation changed",
            Self::OtherRecipient => "the conversation now goes to another recipient",
            Self::OtherIdentity => "the conversation's server identity changed",
        })
    }
}

/// Compares a draft's destination, checked on connection `checked_on`, with the conversation's
/// binding and the connection as they are now.
pub fn destination_problems(
    expected: &Destination,
    checked_on: Option<u64>,
    binding: Option<&Destination>,
    connection: Option<ConnectionView>,
) -> Vec<DestinationProblem> {
    let mut problems = Vec::new();
    if let Some(checked_on) = checked_on
        && connection
            .is_none_or(|connection| connection.generation != checked_on || connection.retired)
    {
        problems.push(DestinationProblem::ConnectionChanged);
    }
    match binding {
        Some(binding)
            if binding.conversation == expected.conversation
                && binding.session_id == expected.session_id =>
        {
            if binding.recipient != expected.recipient {
                problems.push(DestinationProblem::OtherRecipient);
            } else if (&binding.server, &binding.account) != (&expected.server, &expected.account) {
                problems.push(DestinationProblem::OtherIdentity);
            }
        }
        _ => problems.push(DestinationProblem::ConversationChanged),
    }
    problems
}

/// Why starting a turn failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnqueueError {
    /// The check found the destination or the connection changed; nothing was sent.
    Destination(Vec<DestinationProblem>),
    /// Nothing was sent.
    Refused(String),
    /// The request may have reached the runtime.
    Unknown(String),
}

/// The check a Resend hands to [`ResendPort::enqueue`]: the binding and connection as they are when
/// the turn would start.
pub type EnqueueCheck<'a> =
    dyn Fn(Option<&Destination>, Option<ConnectionView>) -> Vec<DestinationProblem> + 'a;

/// The part of the copilot a Resend needs.
pub trait ResendPort {
    /// The conversation's binding now, or `None` if it is gone.
    fn binding(&self, conversation: &str) -> Option<Destination>;
    /// The runtime connection now, or `None` while it restarts.
    fn connection(&self) -> Option<ConnectionView>;
    /// The session's user rows, read on connection `generation`.
    fn hydrate(&self, generation: u64, session_id: &str) -> Result<Vec<UserRow>, String>;
    /// Starts a turn with `text`. Under the lock that orders turns, it first calls `check` with the
    /// conversation's binding and the connection as they are then, and sends nothing if it reports
    /// a problem. Returns the started turn's id.
    fn enqueue(
        &self,
        conversation: &str,
        text: &str,
        check: &EnqueueCheck<'_>,
    ) -> Result<String, EnqueueError>;
}

/// The person's Resend of one draft, into `conversation` if they chose one. Returns the started
/// turn's id.
pub fn resend(
    ledger: &Mutex<Ledger>,
    port: &impl ResendPort,
    draft: DraftId,
    conversation: Option<&str>,
) -> Result<String, ResendRefusal> {
    let lock = || ledger.lock().unwrap_or_else(PoisonError::into_inner);
    let (destination, turn_id, text, before) = {
        let mut ledger = lock();
        let found = ledger.draft_mut(draft).ok_or(ResendRefusal::NoSuchDraft)?;
        if conversation.is_some_and(|conversation| conversation != found.destination.conversation) {
            return Err(ResendRefusal::OtherConversation);
        }
        if !matches!(found.state, DraftState::Open | DraftState::Unresolved) {
            return Err(ResendRefusal::NotResendable(found.state));
        }
        let before = found.state;
        found.state = DraftState::Sending;
        (
            found.destination.clone(),
            found.turn_id.clone(),
            found.text.clone(),
            before,
        )
    };
    let attempt = || -> Result<String, ResendRefusal> {
        let problems = destination_problems(
            &destination,
            None,
            port.binding(&destination.conversation).as_ref(),
            None,
        );
        if !problems.is_empty() {
            return Err(ResendRefusal::DestinationChanged(problems));
        }
        let connection = port
            .connection()
            .filter(|connection| !connection.retired)
            .ok_or(ResendRefusal::Restarting)?;
        let rows = port
            .hydrate(connection.generation, &destination.session_id)
            .map_err(|why| ResendRefusal::Unresolved(Unresolved::TranscriptUnavailable(why)))?;
        {
            let mut ledger = lock();
            let saved = ledger
                .saved_count(&rows, &destination.session_id, &turn_id, &text)
                .map_err(ResendRefusal::Unresolved)?;
            // One saved row retires at most one draft: the count and the claim happen under one
            // lock.
            if saved > ledger.claimed(&destination.session_id, &turn_id, &text) {
                if let Some(found) = ledger.draft_mut(draft) {
                    found.state = DraftState::AlreadySaved;
                }
                return Err(ResendRefusal::AlreadySaved);
            }
        }
        let check = |binding: Option<&Destination>, now: Option<ConnectionView>| {
            destination_problems(&destination, Some(connection.generation), binding, now)
        };
        port.enqueue(&destination.conversation, &text, &check)
            .map_err(|error| match error {
                EnqueueError::Destination(problems) => ResendRefusal::DestinationChanged(problems),
                EnqueueError::Refused(why) => ResendRefusal::Blocked(why),
                EnqueueError::Unknown(why) => ResendRefusal::OutcomeUnknown(why),
            })
    };
    let outcome = attempt();
    let mut ledger = lock();
    if let Some(found) = ledger.draft_mut(draft) {
        match &outcome {
            Ok(turn) => {
                found.state = DraftState::Sent;
                found.sent_turn = Some(turn.clone());
            }
            Err(ResendRefusal::OutcomeUnknown(_)) => found.state = DraftState::Uncertain,
            Err(_) if found.state == DraftState::Sending => found.state = before,
            Err(_) => {}
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier, mpsc};
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::automation::copilot::text_policy::{SlashPolicy, guard_text};

    const GEN: u64 = 7;

    fn destination(conversation: &str) -> Destination {
        Destination {
            conversation: conversation.to_owned(),
            session_id: format!("_main:api:{conversation}"),
            recipient: "provider-a".to_owned(),
            server: "web-01".to_owned(),
            account: "deploy".to_owned(),
        }
    }
    fn current() -> ConnectionView {
        ConnectionView {
            generation: GEN,
            retired: false,
        }
    }
    fn drop_of(destination: &Destination, turn: &str, inputs: &[&str]) -> SteerDropped {
        SteerDropped {
            session_id: destination.session_id.clone(),
            turn_id: turn.to_owned(),
            inputs: inputs.iter().map(|input| (*input).to_owned()).collect(),
            reason: Some("turn_ended".to_owned()),
        }
    }
    fn row(text: &str, turn: Option<&str>) -> UserRow {
        UserRow {
            content: Some(text.to_owned()),
            thread_id: turn.map(str::to_owned),
        }
    }
    /// Accepted steers that the turn used: its terminal came without a drop.
    fn used(ledger: &mut Ledger, at: &Destination, turn: &str, texts: &[&str]) -> Vec<SteerId> {
        ledger.record_prompt(&at.session_id, turn, vec![format!("prompt of {turn}")]);
        for text in texts {
            let steer = ledger.record_steer(at.clone(), GEN, turn, text);
            assert_eq!(ledger.on_steer_answer(steer, true), SteerAnswer::Waiting);
        }
        ledger.on_turn_terminal(GEN, &at.session_id, turn)
    }
    fn states(ledger: &Ledger, steers: &[SteerId]) -> Vec<SteerState> {
        steers
            .iter()
            .map(|steer| ledger.steer(*steer).unwrap().state)
            .collect()
    }

    // ------------------------------------------------------------ restoration (M0 C12.5, C12.5r)

    #[test]
    fn a_returned_steer_comes_back_once() {
        let (mut ledger, at) = (Ledger::default(), destination("a"));
        let steer = ledger.record_steer(at.clone(), GEN, "T1", "hello");
        assert_eq!(ledger.on_steer_answer(steer, true), SteerAnswer::Waiting);
        assert_eq!(
            ledger.on_steer_dropped(GEN, current(), &drop_of(&at, "T1", &["hello"])),
            DropClass::Matched(1)
        );
        assert_eq!(
            ledger.on_steer_dropped(GEN, current(), &drop_of(&at, "T1", &["hello"])),
            DropClass::Duplicate
        );
        assert_eq!(ledger.on_turn_terminal(GEN, &at.session_id, "T1"), vec![]);
        let offered: Vec<_> = ledger.offered("a").collect();
        assert_eq!(offered.len(), 1);
        assert_eq!(
            (offered[0].text.as_str(), offered[0].origin),
            ("hello", DraftOrigin::Dropped)
        );
    }

    /// Slice 1 review, finding 3: the runtime trims what it is sent. A steer typed with spaces or
    /// a trailing newline is matched by the text the runtime holds, and comes back as typed.
    #[test]
    fn steers_are_matched_by_the_text_the_runtime_holds() {
        assert_eq!(
            processed(&["  a ", "", " \n", "b\n"]).as_deref(),
            Some("a\nb")
        );
        assert_eq!(processed(&[" ", ""]), None);

        let (mut ledger, at) = (Ledger::default(), destination("a"));
        let typed = "  stop that \n";
        let steer = ledger.record_steer(at.clone(), GEN, "T1", typed);
        ledger.on_steer_answer(steer, true);
        assert_eq!(
            ledger.on_steer_dropped(GEN, current(), &drop_of(&at, "T1", &["stop that"])),
            DropClass::Matched(1)
        );
        let offered: Vec<_> = ledger.offered("a").collect();
        assert_eq!(offered[0].text, typed, "restored as typed");

        // A used steer is found in the transcript by the same text, and not offered again.
        let consumed = used(&mut ledger, &at, "T2", &["\tcheck the logs  "]);
        ledger.settle(
            &at.session_id,
            &consumed,
            Ok(&[row("check the logs", Some("T2"))]),
        );
        assert_eq!(states(&ledger, &consumed), [SteerState::Persisted]);
        assert_eq!(ledger.offered("a").count(), 1);
    }

    /// Slice 1 review, finding 4: a transcript without a readable `messages` list leaves the used
    /// steers unresolved; a valid empty one makes them drafts to resend.
    #[test]
    fn a_malformed_transcript_leaves_steers_unresolved() {
        use crate::automation::copilot::protocol::user_rows;
        let (mut ledger, at) = (Ledger::default(), destination("a"));
        let consumed = used(&mut ledger, &at, "T1", &["one"]);
        let malformed = user_rows(&serde_json::json!({"messages": {"oops": true}}));
        ledger.settle(
            &at.session_id,
            &consumed,
            malformed.as_deref().map_err(Clone::clone),
        );
        assert_eq!(states(&ledger, &consumed), [SteerState::Unresolved]);

        let consumed = used(&mut ledger, &at, "T2", &["two"]);
        let empty = user_rows(&serde_json::json!({"messages": []}));
        ledger.settle(
            &at.session_id,
            &consumed,
            empty.as_deref().map_err(Clone::clone),
        );
        assert_ne!(states(&ledger, &consumed), [SteerState::Unresolved]);
        assert_ne!(states(&ledger, &consumed), [SteerState::Persisted]);
    }

    #[test]
    fn several_and_repeated_inputs_match_one_by_one() {
        let (mut ledger, at) = (Ledger::default(), destination("a"));
        for text in ["a", "b", "a"] {
            ledger.record_steer(at.clone(), GEN, "T2", text);
        }
        assert_eq!(
            ledger.on_steer_dropped(GEN, current(), &drop_of(&at, "T2", &["a", "b", "a"])),
            DropClass::Matched(3)
        );
        let x1 = ledger.record_steer(at.clone(), GEN, "T3", "x");
        let x2 = ledger.record_steer(at.clone(), GEN, "T3", "x");
        ledger.on_steer_answer(x1, true);
        ledger.on_steer_answer(x2, true);
        assert_eq!(
            ledger.on_steer_dropped(GEN, current(), &drop_of(&at, "T3", &["x"])),
            DropClass::Matched(1)
        );
        assert_eq!(ledger.on_turn_terminal(GEN, &at.session_id, "T3"), vec![x2]);
        ledger.record_steer(at.clone(), GEN, "T4", "p");
        assert_eq!(
            ledger.on_steer_dropped(GEN, current(), &drop_of(&at, "T4", &["p", "never sent"])),
            DropClass::Partial {
                restored: 1,
                unmatched: 1
            }
        );
        assert_eq!(ledger.offered("a").count(), 5);
    }

    #[test]
    fn drops_for_another_session_turn_or_connection_restore_nothing() {
        let (mut ledger, at, other) = (Ledger::default(), destination("a"), destination("b"));
        let steer = ledger.record_steer(at.clone(), GEN, "T5", "m");
        ledger.on_steer_answer(steer, true);
        let cases = [
            (
                GEN,
                current(),
                drop_of(&other, "T5", &["m"]),
                DropClass::Uncorrelated,
            ),
            (
                GEN,
                current(),
                drop_of(&at, "T6", &["m"]),
                DropClass::Uncorrelated,
            ),
            (
                GEN - 1,
                current(),
                drop_of(&at, "T5", &["m"]),
                DropClass::RetiredGeneration,
            ),
            (
                GEN,
                ConnectionView {
                    generation: GEN,
                    retired: true,
                },
                drop_of(&at, "T5", &["m"]),
                DropClass::RetiredGeneration,
            ),
        ];
        for (generation, connection, dropped, class) in cases {
            assert_eq!(
                ledger.on_steer_dropped(generation, connection, &dropped),
                class
            );
        }
        assert_eq!(ledger.offered("a").count(), 0);
        // A wrong correlation does not claim the turn's drop.
        assert_eq!(
            ledger.on_steer_dropped(GEN, current(), &drop_of(&at, "T5", &["m"])),
            DropClass::Matched(1)
        );
    }

    #[test]
    fn every_order_of_answer_drop_and_terminal() {
        let (mut ledger, at) = (Ledger::default(), destination("a"));
        // Drop before the answer.
        let early = ledger.record_steer(at.clone(), GEN, "T1", "early");
        assert_eq!(
            ledger.on_steer_dropped(GEN, current(), &drop_of(&at, "T1", &["early"])),
            DropClass::Matched(1)
        );
        assert_eq!(ledger.on_steer_answer(early, true), SteerAnswer::Waiting);
        assert_eq!(ledger.on_turn_terminal(GEN, &at.session_id, "T1"), vec![]);
        assert_eq!(ledger.steer(early).unwrap().state, SteerState::Dropped);
        // Answer, then terminal without a drop: used.
        let plain = ledger.record_steer(at.clone(), GEN, "T2", "plain");
        ledger.on_steer_answer(plain, true);
        assert_eq!(
            ledger.on_turn_terminal(GEN, &at.session_id, "T2"),
            vec![plain]
        );
        // Terminal before the answer is read: used, found when the answer arrives.
        let late = ledger.record_steer(at.clone(), GEN, "T3", "late");
        assert_eq!(ledger.on_turn_terminal(GEN, &at.session_id, "T3"), vec![]);
        assert_eq!(
            ledger.on_steer_answer(late, true),
            SteerAnswer::ConsumedLate
        );
        assert_eq!(ledger.steer(late).unwrap().state, SteerState::Consumed);
        // Refused: a draft once, and a later drop restores nothing more.
        let refused = ledger.record_steer(at.clone(), GEN, "T4", "refused");
        let SteerAnswer::Refused(Some(draft)) = ledger.on_steer_answer(refused, false) else {
            panic!("a refused steer becomes a draft");
        };
        assert_eq!(ledger.draft(draft).unwrap().origin, DraftOrigin::Refused);
        assert_eq!(
            ledger.on_steer_dropped(GEN, current(), &drop_of(&at, "T4", &["refused"])),
            DropClass::Uncorrelated
        );
        assert_eq!(ledger.offered("a").count(), 2);
    }

    #[test]
    fn a_used_steer_is_not_restored_twice() {
        let (mut ledger, at) = (Ledger::default(), destination("a"));
        let saved = used(&mut ledger, &at, "T1", &["kept"]);
        ledger.settle(&at.session_id, &saved, Ok(&[row("kept", Some("T1"))]));
        assert_eq!(states(&ledger, &saved), vec![SteerState::Persisted]);
        assert_eq!(
            ledger.on_steer_dropped(GEN, current(), &drop_of(&at, "T1", &["kept"])),
            DropClass::Uncorrelated
        );
        let lost = used(&mut ledger, &at, "T2", &["lost"]);
        ledger.settle(&at.session_id, &lost, Ok(&[]));
        ledger.settle(&at.session_id, &lost, Ok(&[]));
        assert_eq!(
            ledger
                .offered("a")
                .map(|draft| draft.text.as_str())
                .collect::<Vec<_>>(),
            vec!["lost"]
        );
    }

    // ------------------------------------------------------------ persistence (M0 C12.8)

    #[test]
    fn persistence_is_decided_by_turn_and_exact_text() {
        let (mut ledger, at) = (Ledger::default(), destination("a"));
        let cat = used(&mut ledger, &at, "T-cat", &["cat"]);
        let rows = [
            row("previous catalog", Some("T-prev")),
            row("prompt of T-cat", Some("T-cat")),
        ];
        ledger.settle(&at.session_id, &cat, Ok(&rows));
        assert_eq!(states(&ledger, &cat), vec![SteerState::Recoverable]);
        let text = "say \"hi\"\nthen stop";
        let quoted = used(&mut ledger, &at, "T-q", &[text]);
        ledger.settle(&at.session_id, &quoted, Ok(&[row(text, Some("T-q"))]));
        assert_eq!(states(&ledger, &quoted), vec![SteerState::Persisted]);
        let twins = used(&mut ledger, &at, "T-dup", &["dup", "dup"]);
        ledger.settle(&at.session_id, &twins, Ok(&[row("dup", Some("T-dup"))]));
        assert_eq!(
            states(&ledger, &twins),
            vec![SteerState::Persisted, SteerState::Recoverable]
        );
        let offered: Vec<_> = ledger
            .offered("a")
            .map(|draft| (draft.text.as_str(), draft.origin))
            .collect();
        assert_eq!(
            offered,
            vec![
                ("cat", DraftOrigin::NotSaved),
                ("dup", DraftOrigin::NotSaved)
            ]
        );
    }

    /// A steer's text, the turn's own text if known, the transcript, and why it cannot decide.
    type Ambiguity = (
        &'static str,
        Option<Vec<String>>,
        Result<Vec<UserRow>, String>,
        Unresolved,
    );

    #[test]
    fn ambiguity_leaves_the_draft_unresolved() {
        let at = destination("a");
        let cases: [Ambiguity; 6] = [
            (
                "nothread",
                Some(vec![]),
                Ok(vec![row("nothread", None)]),
                Unresolved::MatchWithoutTurn,
            ),
            (
                "same as prompt",
                Some(vec!["same as prompt".into()]),
                Ok(vec![row("same as prompt", Some("T"))]),
                Unresolved::EqualsPrompt,
            ),
            (
                "a\nb",
                Some(vec!["a".into(), "b".into()]),
                Ok(vec![row("a\nb", Some("T"))]),
                Unresolved::EqualsPrompt,
            ),
            (
                "unknown prompt",
                None,
                Ok(vec![row("unknown prompt", Some("T"))]),
                Unresolved::PromptUnknown,
            ),
            (
                "image",
                Some(vec![]),
                Ok(vec![UserRow {
                    content: None,
                    thread_id: Some("T".into()),
                }]),
                Unresolved::NonTextUserContent,
            ),
            (
                "hydrate fails",
                Some(vec![]),
                Err("unavailable".into()),
                Unresolved::TranscriptUnavailable("unavailable".into()),
            ),
        ];
        for (text, prompt, transcript, why) in cases {
            let mut ledger = Ledger::default();
            let steer = ledger.record_steer(at.clone(), GEN, "T", text);
            if let Some(prompt) = prompt {
                ledger.record_prompt(&at.session_id, "T", prompt);
            }
            ledger.on_steer_answer(steer, true);
            let consumed = ledger.on_turn_terminal(GEN, &at.session_id, "T");
            ledger.settle(
                &at.session_id,
                &consumed,
                transcript.as_deref().map_err(Clone::clone),
            );
            let found = ledger.steer(steer).unwrap();
            assert_eq!(
                (found.state, found.unresolved.clone()),
                (SteerState::Unresolved, Some(why)),
                "{text:?}"
            );
            let offered: Vec<_> = ledger.offered("a").map(|draft| draft.state).collect();
            assert_eq!(offered, vec![DraftState::Unresolved], "{text:?}");
        }
    }

    // ------------------------------------------------------------ Resend (M0 C12.8 and the round-4
    // review)

    type Hook = Arc<dyn Fn() + Send + Sync>;

    struct Runtime {
        bindings: HashMap<String, Destination>,
        connection: Option<ConnectionView>,
        rows: HashMap<String, Vec<UserRow>>,
        hydrate_fails: bool,
        read_only: HashSet<String>,
        outcome_unknown: bool,
        /// (conversation, text) of every turn/start written.
        starts: Vec<(String, String)>,
    }

    /// A fake copilot: conversation bindings, a connection, transcripts, and the lock that orders
    /// turns.
    struct Port {
        runtime: Mutex<Runtime>,
        /// Runs after `session/hydrate` answered and before its rows are used.
        after_hydrate: Mutex<Option<Hook>>,
    }
    impl Port {
        fn new(conversations: &[&str]) -> Self {
            let bindings = conversations
                .iter()
                .map(|name| ((*name).to_owned(), destination(name)))
                .collect();
            Self {
                runtime: Mutex::new(Runtime {
                    bindings,
                    connection: Some(current()),
                    rows: HashMap::new(),
                    hydrate_fails: false,
                    read_only: HashSet::new(),
                    outcome_unknown: false,
                    starts: Vec::new(),
                }),
                after_hydrate: Mutex::new(None),
            }
        }
        fn with<R>(&self, change: impl FnOnce(&mut Runtime) -> R) -> R {
            change(&mut self.runtime.lock().unwrap())
        }
        fn starts(&self) -> usize {
            self.with(|runtime| runtime.starts.len())
        }
        fn saved(&self, at: &Destination, turn: &str, text: &str) {
            self.with(|runtime| {
                runtime
                    .rows
                    .entry(at.session_id.clone())
                    .or_default()
                    .push(row(text, Some(turn)))
            });
        }
        fn copies(&self, at: &Destination, text: &str) -> usize {
            self.with(|runtime| {
                runtime
                    .rows
                    .get(&at.session_id)
                    .into_iter()
                    .flatten()
                    .filter(|row| row.content.as_deref() == Some(text))
                    .count()
            })
        }
        fn pause_after_hydrate(&self, hook: impl Fn() + Send + Sync + 'static) {
            *self.after_hydrate.lock().unwrap() = Some(Arc::new(hook));
        }
        /// The endpoint changes: the runtime restarts, and the person continues the conversation
        /// with the new provider.
        fn rebind(&self, conversation: &str) {
            self.with(|runtime| {
                runtime.connection = Some(ConnectionView {
                    generation: GEN + 1,
                    retired: false,
                });
                runtime.bindings.get_mut(conversation).unwrap().recipient = "provider-b".into();
            });
        }
        /// The endpoint changes, and the conversation stays read-only history of the old provider.
        fn read_only(&self, conversation: &str) {
            self.with(|runtime| {
                runtime.connection = Some(ConnectionView {
                    generation: GEN + 1,
                    retired: false,
                });
                runtime.read_only.insert(conversation.to_owned());
            });
        }
    }
    impl ResendPort for Port {
        fn binding(&self, conversation: &str) -> Option<Destination> {
            self.with(|runtime| runtime.bindings.get(conversation).cloned())
        }
        fn connection(&self) -> Option<ConnectionView> {
            self.with(|runtime| runtime.connection)
        }
        fn hydrate(&self, _generation: u64, session_id: &str) -> Result<Vec<UserRow>, String> {
            let rows = self.with(|runtime| {
                if runtime.hydrate_fails {
                    return Err("unavailable".to_owned());
                }
                Ok(runtime.rows.get(session_id).cloned().unwrap_or_default())
            })?;
            // Taken out first: the hook may block, and another Resend may need it meanwhile.
            let hook = self.after_hydrate.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook();
            }
            Ok(rows)
        }
        fn enqueue(
            &self,
            conversation: &str,
            text: &str,
            check: &EnqueueCheck<'_>,
        ) -> Result<String, EnqueueError> {
            let mut runtime = self.runtime.lock().unwrap();
            let problems = check(runtime.bindings.get(conversation), runtime.connection);
            if !problems.is_empty() {
                return Err(EnqueueError::Destination(problems));
            }
            if runtime.read_only.contains(conversation) {
                return Err(EnqueueError::Refused(
                    "the conversation is read-only".into(),
                ));
            }
            let text = guard_text(text, SlashPolicy::Escape)
                .map_err(|error| EnqueueError::Refused(error.to_string()))?;
            runtime
                .starts
                .push((conversation.to_owned(), text.to_string()));
            if runtime.outcome_unknown {
                return Err(EnqueueError::Unknown(
                    "the runtime stopped after reading turn/start".into(),
                ));
            }
            let turn = format!("T-sent-{}", runtime.starts.len());
            let session = runtime.bindings[conversation].session_id.clone();
            runtime
                .rows
                .entry(session)
                .or_default()
                .push(row(&text, Some(&turn)));
            Ok(turn)
        }
    }

    /// A steer of conversation `at`, returned by the runtime: an open draft.
    fn dropped_draft(ledger: &Mutex<Ledger>, at: &Destination, turn: &str, text: &str) -> DraftId {
        let mut ledger = ledger.lock().unwrap();
        ledger.record_prompt(&at.session_id, turn, vec![format!("prompt of {turn}")]);
        let steer = ledger.record_steer(at.clone(), GEN, turn, text);
        ledger.on_steer_answer(steer, true);
        assert_eq!(
            ledger.on_steer_dropped(GEN, current(), &drop_of(at, turn, &[text])),
            DropClass::Matched(1)
        );
        ledger
            .offered(&at.conversation)
            .find(|draft| draft.steer == steer)
            .unwrap()
            .id
    }
    fn state(ledger: &Mutex<Ledger>, draft: DraftId) -> DraftState {
        ledger.lock().unwrap().draft(draft).unwrap().state
    }
    fn offered(ledger: &Mutex<Ledger>, conversation: &str, text: &str) -> usize {
        ledger
            .lock()
            .unwrap()
            .offered(conversation)
            .filter(|draft| draft.text == text)
            .count()
    }

    #[test]
    fn a_resend_goes_once_to_its_own_conversation() {
        let (ledger, port, at) = (
            Mutex::new(Ledger::default()),
            Port::new(&["a"]),
            destination("a"),
        );
        let draft = dropped_draft(&ledger, &at, "T-ok", "DRAFT-OK");
        let turn = resend(&ledger, &port, draft, Some("a")).unwrap();
        assert_eq!((port.starts(), port.copies(&at, "DRAFT-OK")), (1, 1));
        assert_eq!(
            ledger
                .lock()
                .unwrap()
                .draft(draft)
                .unwrap()
                .sent_turn
                .as_deref(),
            Some(turn.as_str())
        );
        assert_eq!(offered(&ledger, "a", "DRAFT-OK"), 0);
        assert_eq!(
            resend(&ledger, &port, draft, None),
            Err(ResendRefusal::NotResendable(DraftState::Sent))
        );
    }

    #[test]
    fn a_draft_never_goes_to_another_conversation_or_recipient() {
        let (ledger, port, at) = (
            Mutex::new(Ledger::default()),
            Port::new(&["a", "b", "fresh"]),
            destination("a"),
        );
        let draft = dropped_draft(&ledger, &at, "T-a", "DRAFT-A");
        assert_eq!(
            resend(&ledger, &port, draft, Some("b")),
            Err(ResendRefusal::OtherConversation)
        );
        port.with(|runtime| {
            runtime.bindings.get_mut("a").unwrap().recipient = "new-recipient".into()
        });
        assert_eq!(
            resend(&ledger, &port, draft, None),
            Err(ResendRefusal::DestinationChanged(vec![
                DestinationProblem::OtherRecipient
            ]))
        );
        assert_eq!(
            resend(&ledger, &port, draft, Some("fresh")),
            Err(ResendRefusal::OtherConversation)
        );
        port.with(|runtime| runtime.bindings.get_mut("a").unwrap().account = "root".into());
        port.with(|runtime| runtime.bindings.get_mut("a").unwrap().recipient = "provider-a".into());
        assert_eq!(
            resend(&ledger, &port, draft, None),
            Err(ResendRefusal::DestinationChanged(vec![
                DestinationProblem::OtherIdentity
            ]))
        );
        assert_eq!(
            (
                port.starts(),
                state(&ledger, draft),
                offered(&ledger, "a", "DRAFT-A")
            ),
            (0, DraftState::Open, 1)
        );
    }

    #[test]
    fn a_refused_send_keeps_the_draft() {
        let (ledger, port, at) = (
            Mutex::new(Ledger::default()),
            Port::new(&["a"]),
            destination("a"),
        );
        let blocked = dropped_draft(&ledger, &at, "T-b", "DRAFT-B");
        port.with(|runtime| runtime.read_only.insert("a".into()));
        assert!(matches!(
            resend(&ledger, &port, blocked, None),
            Err(ResendRefusal::Blocked(_))
        ));
        port.with(|runtime| runtime.read_only.clear());
        assert_eq!(port.starts(), 0);
        assert_eq!(state(&ledger, blocked), DraftState::Open);
        assert_eq!(offered(&ledger, "a", "DRAFT-B"), 1);
    }

    /// Decision 9: a draft that begins with `/` is resent escaped, so `/clear` reaches the model
    /// as text and never runs; the draft showed the text as typed.
    #[test]
    fn a_slash_draft_is_resent_escaped() {
        let (ledger, port, at) = (
            Mutex::new(Ledger::default()),
            Port::new(&["a"]),
            destination("a"),
        );
        let slash = dropped_draft(&ledger, &at, "T-sl", "/clear");
        assert_eq!(offered(&ledger, "a", "/clear"), 1);
        assert!(resend(&ledger, &port, slash, None).is_ok());
        assert_eq!(
            port.with(|runtime| runtime.starts.clone()),
            [("a".to_owned(), "\u{2060}/clear".to_owned())]
        );
    }

    #[test]
    fn late_persistence_is_not_duplicated() {
        let (ledger, port, at) = (
            Mutex::new(Ledger::default()),
            Port::new(&["a"]),
            destination("a"),
        );
        let draft = dropped_draft(&ledger, &at, "T-late", "DRAFT-LATE");
        port.saved(&at, "T-late", "DRAFT-LATE");
        assert_eq!(
            resend(&ledger, &port, draft, None),
            Err(ResendRefusal::AlreadySaved)
        );
        assert_eq!((port.starts(), port.copies(&at, "DRAFT-LATE")), (0, 1));
        assert_eq!(
            (state(&ledger, draft), offered(&ledger, "a", "DRAFT-LATE")),
            (DraftState::AlreadySaved, 0)
        );
    }

    #[test]
    fn an_unresolved_draft_needs_the_transcript_first() {
        let (ledger, port, at) = (
            Mutex::new(Ledger::default()),
            Port::new(&["a"]),
            destination("a"),
        );
        let draft = {
            let mut ledger = ledger.lock().unwrap();
            let consumed = used(&mut ledger, &at, "T-hf", &["hydrate-fails"]);
            ledger.settle(&at.session_id, &consumed, Err("unavailable".into()));
            ledger.offered("a").next().unwrap().id
        };
        assert_eq!(state(&ledger, draft), DraftState::Unresolved);
        port.with(|runtime| runtime.hydrate_fails = true);
        assert!(matches!(
            resend(&ledger, &port, draft, None),
            Err(ResendRefusal::Unresolved(_))
        ));
        assert_eq!(
            (port.starts(), state(&ledger, draft)),
            (0, DraftState::Unresolved)
        );
        port.with(|runtime| runtime.hydrate_fails = false);
        assert!(resend(&ledger, &port, draft, None).is_ok());
        assert_eq!(port.starts(), 1);
    }

    #[test]
    fn an_uncertain_send_is_never_repeated() {
        let (ledger, port, at) = (
            Mutex::new(Ledger::default()),
            Port::new(&["a"]),
            destination("a"),
        );
        let draft = dropped_draft(&ledger, &at, "T-un", "DRAFT-UNCERTAIN");
        port.with(|runtime| runtime.outcome_unknown = true);
        assert!(matches!(
            resend(&ledger, &port, draft, None),
            Err(ResendRefusal::OutcomeUnknown(_))
        ));
        assert_eq!(state(&ledger, draft), DraftState::Uncertain);
        port.with(|runtime| runtime.outcome_unknown = false);
        assert_eq!(
            resend(&ledger, &port, draft, None),
            Err(ResendRefusal::NotResendable(DraftState::Uncertain))
        );
        assert_eq!(port.starts(), 1);
    }

    #[test]
    fn concurrent_clicks_send_once() {
        let (ledger, port, at) = (
            Arc::new(Mutex::new(Ledger::default())),
            Arc::new(Port::new(&["a"])),
            destination("a"),
        );
        let draft = dropped_draft(&ledger, &at, "T-cc", "DRAFT-CC");
        let (reached, release) = pause(&port);
        let first = {
            let (ledger, port) = (Arc::clone(&ledger), Arc::clone(&port));
            thread::spawn(move || resend(&ledger, &*port, draft, None))
        };
        reached.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            resend(&ledger, &*port, draft, None),
            Err(ResendRefusal::NotResendable(DraftState::Sending))
        );
        release.send(()).unwrap();
        assert!(first.join().unwrap().is_ok());
        assert_eq!(
            (port.starts(), state(&ledger, draft)),
            (1, DraftState::Sent)
        );
    }

    /// Pauses the next Resend after `session/hydrate` answered. Returns (paused, resume).
    fn pause(port: &Port) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (paused, reached) = mpsc::channel();
        let (release, resume) = mpsc::channel::<()>();
        let resume = Mutex::new(resume);
        port.pause_after_hydrate(move || {
            let _ = paused.send(());
            let _ = resume.lock().unwrap().recv_timeout(Duration::from_secs(10));
        });
        (reached, release)
    }

    /// The round-4 review's schedule: Resend reads the transcript on the old connection, then the
    /// endpoint changes and the conversation continues with the new provider before the turn
    /// starts.
    fn paused_resend(
        during: Option<fn(&Port, &str)>,
        before: Option<fn(&Port, &str)>,
    ) -> (Result<String, ResendRefusal>, usize, DraftState, usize) {
        let (ledger, port, at) = (
            Arc::new(Mutex::new(Ledger::default())),
            Arc::new(Port::new(&["a"])),
            destination("a"),
        );
        let draft = dropped_draft(&ledger, &at, "T-p", "DRAFT-PAUSE");
        if let Some(before) = before {
            before(&port, "a");
        }
        let (reached, release) = pause(&port);
        let sending = {
            let (ledger, port) = (Arc::clone(&ledger), Arc::clone(&port));
            thread::spawn(move || resend(&ledger, &*port, draft, None))
        };
        if reached.recv_timeout(Duration::from_secs(2)).is_ok()
            && let Some(during) = during
        {
            during(&port, "a");
        }
        let _ = release.send(());
        let outcome = sending.join().unwrap();
        let starts = port.with(|runtime| {
            runtime
                .starts
                .iter()
                .filter(|(_, text)| text == "DRAFT-PAUSE")
                .count()
        });
        (
            outcome,
            starts,
            state(&ledger, draft),
            offered(&ledger, "a", "DRAFT-PAUSE"),
        )
    }

    #[test]
    fn a_rebind_while_resend_is_paused_sends_nothing() {
        let (outcome, starts, state, kept) = paused_resend(Some(Port::rebind), None);
        assert_eq!(
            outcome,
            Err(ResendRefusal::DestinationChanged(vec![
                DestinationProblem::ConnectionChanged,
                DestinationProblem::OtherRecipient
            ]))
        );
        assert_eq!((starts, state, kept), (0, DraftState::Open, 1));
    }

    #[test]
    fn the_paused_schedule_controls() {
        let (outcome, starts, state, kept) = paused_resend(None, Some(Port::rebind));
        assert_eq!(
            outcome,
            Err(ResendRefusal::DestinationChanged(vec![
                DestinationProblem::OtherRecipient
            ]))
        );
        assert_eq!((starts, state, kept), (0, DraftState::Open, 1));
        let (outcome, starts, state, kept) = paused_resend(Some(Port::read_only), None);
        assert_eq!(
            outcome,
            Err(ResendRefusal::DestinationChanged(vec![
                DestinationProblem::ConnectionChanged
            ]))
        );
        assert_eq!((starts, state, kept), (0, DraftState::Open, 1));
        let (outcome, starts, state, kept) = paused_resend(None, None);
        assert!(outcome.is_ok());
        assert_eq!((starts, state, kept), (1, DraftState::Sent, 0));
    }

    /// Two identical steers in one turn, neither saved; then one late saved row.
    fn twins() -> (Arc<Mutex<Ledger>>, Arc<Port>, Destination, [DraftId; 2]) {
        let (ledger, port, at) = (
            Arc::new(Mutex::new(Ledger::default())),
            Arc::new(Port::new(&["a"])),
            destination("a"),
        );
        let drafts = {
            let mut ledger = ledger.lock().unwrap();
            let consumed = used(&mut ledger, &at, "T-two", &["TWIN", "TWIN"]);
            ledger.settle(&at.session_id, &consumed, Ok(&[]));
            let ids: Vec<DraftId> = ledger.offered("a").map(|draft| draft.id).collect();
            [ids[0], ids[1]]
        };
        port.saved(&at, "T-two", "TWIN");
        (ledger, port, at, drafts)
    }
    fn twin_outcome(
        ledger: &Mutex<Ledger>,
        port: &Port,
        drafts: [DraftId; 2],
    ) -> (Vec<DraftState>, usize, usize) {
        let mut states = drafts.map(|draft| state(ledger, draft)).to_vec();
        states.sort_by_key(|state| format!("{state:?}"));
        (states, port.starts(), offered(ledger, "a", "TWIN"))
    }

    #[test]
    fn one_saved_row_retires_one_draft_in_either_order() {
        for order in [[0, 1], [1, 0]] {
            let (ledger, port, _, drafts) = twins();
            for index in order {
                let _ = resend(&ledger, &*port, drafts[index], None);
            }
            assert_eq!(
                twin_outcome(&ledger, &port, drafts),
                (vec![DraftState::AlreadySaved, DraftState::Sent], 1, 0),
                "{order:?}"
            );
        }
    }

    #[test]
    fn one_saved_row_retires_one_draft_when_both_are_clicked_at_once() {
        let (ledger, port, _, drafts) = twins();
        let both_read = Arc::new(Barrier::new(2));
        port.pause_after_hydrate(move || {
            both_read.wait();
        });
        let clicks: Vec<_> = drafts
            .into_iter()
            .map(|draft| {
                let (ledger, port) = (Arc::clone(&ledger), Arc::clone(&port));
                thread::spawn(move || resend(&ledger, &*port, draft, None))
            })
            .collect();
        let mut outcomes: Vec<_> = clicks
            .into_iter()
            .map(|click| click.join().unwrap().is_ok())
            .collect();
        outcomes.sort();
        assert_eq!(outcomes, vec![false, true]);
        assert_eq!(
            twin_outcome(&ledger, &port, drafts),
            (vec![DraftState::AlreadySaved, DraftState::Sent], 1, 0)
        );
    }
}
