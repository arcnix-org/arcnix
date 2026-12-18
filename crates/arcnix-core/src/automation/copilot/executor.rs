//! The disclosure executor: Arcnix's answers to `peer/tool/call` for the M1 tools.
//!
//! The rules (design: Data disclosure, Execution contract, Revalidation; Revisions 4.4 and 4.5):
//!
//! - **Validation before a claim.** A call whose identity fields are missing or of the wrong type
//!   is refused before anything is claimed, asked or read. A call from a connection that is no
//!   longer current is not answered at all.
//! - **One answer per occurrence.** A call is claimed by its `call_id` and by its occurrence:
//!   session, turn, tool call and argument digest. A repeated delivery gets a receipt, never the
//!   content again.
//! - **Targeting.** The call's own session decides the server identity, registration and
//!   permission; nothing else does.
//! - **One frozen result.** A content call is read once, redacted and frozen as a snapshot before
//!   the card opens. What Allow sends is that snapshot, checked against its digest, whatever
//!   happens to the source meanwhile. A read that fails asks nothing.
//! - **Revalidation in the step that sends.** Sending revalidates the whole binding: the runtime
//!   connection, the SSH connection generation of the call's server identity, the server and
//!   account, the settings revision, the recipient, the registration, the permission and the card's
//!   deadline. It happens under the lock every change takes, so a change either comes first and
//!   nothing is sent, or waits until the result is written.
//! - **A re-run is bound once (design: Re-run path, stage 2).** A content call that arrives without
//!   `confirm_required` follows the runtime's own approval to repeat it. It is read only when the
//!   person allowed that repeat on a re-run card, matched by connection, session, turn, tool call,
//!   tool and argument digest, and each allowed repeat binds one call. Any other is refused. What
//!   it reads still opens its own card.
//! - **Changes void their own work.** A lowered permission, a lost or replaced SSH connection, or
//!   new settings answer the affected open cards at once. Cards of other servers are untouched.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

pub use super::args::Args;
use super::args::{self, Unfit};
use super::canonical::{args_digest, canonical, digest};
use super::redaction::Redactor;

/// The window of a call that names none: the registration's `call_timeout_ms`.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_millis(180_000);
/// Kept free at the end of a call's window to report the result (design: Deadlines).
pub const REPORT_MARGIN: Duration = Duration::from_secs(10);
/// The least time assumed between Octos's dispatch and Arcnix's receipt of a call.
pub const TRANSPORT_ALLOWANCE: Duration = Duration::from_secs(2);

/// Host tool calls a turn may make (design: Limits enforced by Arcnix). Later ones are refused
/// with `limit_reached`, unread.
pub const TURN_MAX_CALLS: u32 = 24;
/// Result bytes a turn may receive, measured on the compact encoding sent. A result that would go
/// past it is refused with `limit_reached`, and no card asks for it.
pub const TURN_MAX_RESULT_BYTES: usize = 512 * 1024;

/// The tools M1 registers.
pub const M1_TOOLS: [&str; 10] = [
    "arcnix.context.get",
    "arcnix.server.processes",
    "arcnix.server.services",
    "arcnix.server.service_status",
    "arcnix.server.disks",
    "arcnix.files.list",
    "arcnix.server.logs",
    "arcnix.files.read",
    "arcnix.terminal.read",
    "arcnix.command.draft",
];

/// How a permitted tool is gated in a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolClass {
    /// Structured metadata, and names and paths while the server sends them automatically.
    Metadata,
    /// Content: asks each time, with the exact redacted snapshot.
    Content,
    /// A draft card in the panel; nothing runs.
    Draft,
}

/// A server identity and the SSH connection it is reached through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub server: String,
    pub account: String,
    /// The identity's SSH connection generation, or `None` while it is disconnected.
    pub ssh_generation: Option<u64>,
}

/// A session's tool registration, on the runtime connection that made it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Registration {
    pub generation: u64,
    pub version: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionState {
    pub identity: Identity,
    pub registration: Option<Registration>,
    /// The permitted tools and their gating.
    pub tools: BTreeMap<String, ToolClass>,
}

/// Everything a call is checked against. It changes only through the executor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Context {
    /// The current runtime connection.
    pub generation: u64,
    /// Set when the current connection is being replaced.
    pub retired: bool,
    pub revision: u64,
    pub recipient: String,
    pub sessions: HashMap<String, SessionState>,
}

/// The error kinds the model sees as `host:<kind>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    NotConnected,
    IdentityChanged,
    RecipientChanged,
    ConfigChanged,
    StaleRegistration,
    NotPermitted,
    Declined,
    Expired,
    NotApproved,
    /// The call frame or its arguments are malformed.
    InvalidArgs,
    /// The result does not fit the result limit.
    TooLarge,
    /// The turn used its calls or result bytes.
    LimitReached,
    Failed,
    Cancelled,
}
impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotConnected => "not_connected",
            Self::IdentityChanged => "identity_changed",
            Self::RecipientChanged => "recipient_changed",
            Self::ConfigChanged => "config_changed",
            Self::StaleRegistration => "stale_registration",
            Self::NotPermitted => "not_permitted",
            Self::Declined => "declined",
            Self::Expired => "expired",
            Self::NotApproved => "not_approved",
            Self::InvalidArgs => "invalid_args",
            Self::TooLarge => "too_large",
            Self::LimitReached => "limit_reached",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// The message sent with the kind. Arcnix writes every error message; server text never goes in
    /// one.
    pub fn message(self) -> &'static str {
        match self {
            Self::NotConnected => "The server is not connected in Arcnix.",
            Self::IdentityChanged => "The server or account of this conversation changed.",
            Self::RecipientChanged => "The provider of this conversation changed.",
            Self::ConfigChanged => "The copilot settings changed.",
            Self::StaleRegistration => "The tool registration changed; ask again.",
            Self::NotPermitted => "This tool is not permitted for this server.",
            Self::Declined => "The person declined.",
            Self::Expired => "The request expired before the person allowed it.",
            Self::NotApproved => "Arcnix did not approve this call.",
            Self::InvalidArgs => {
                "The arguments do not match the tool's declaration; check its limits and ask again."
            }
            Self::TooLarge => "The result is too large; ask for less.",
            Self::LimitReached => {
                "This turn reached Arcnix's limit of tool calls or result size; answer with what \
                 you have."
            }
            Self::Failed => "Arcnix could not read this; ask again.",
            Self::Cancelled => "The call was cancelled.",
        }
    }
}
impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A validated `peer/tool/call`.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    pub call_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub tool_call_id: String,
    pub name: String,
    pub args: Value,
    pub args_digest: String,
    pub tools_version: Option<i64>,
    pub confirm_required: bool,
    pub timeout: Duration,
}

/// The fields a malformed call frame lacks or carries with the wrong type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Malformed {
    pub fields: Vec<&'static str>,
    /// Both ids, when present: without them the refusal cannot be addressed.
    pub address: Option<(String, String)>,
}

impl Call {
    pub fn parse(params: &Value) -> Result<Self, Malformed> {
        const IDS: [&str; 6] = [
            "call_id",
            "session_id",
            "turn_id",
            "tool_call_id",
            "name",
            "args_digest",
        ];
        let text = |field: &str| {
            params
                .get(field)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        };
        let mut fields: Vec<&'static str> = IDS
            .into_iter()
            .filter(|field| text(field).is_none())
            .collect();
        if !params.get("args").is_some_and(Value::is_object) {
            fields.push("args");
        }
        let tools_version = match params.get("tools_version") {
            None | Some(Value::Null) => None,
            Some(version) => match version.as_i64() {
                Some(version) => Some(version),
                None => {
                    fields.push("tools_version");
                    None
                }
            },
        };
        let confirm_required = match params.get("confirm_required") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(confirm)) => *confirm,
            Some(_) => {
                fields.push("confirm_required");
                false
            }
        };
        if !params.is_object() {
            fields = vec!["params"];
        }
        if !fields.is_empty() {
            let address = text("call_id").zip(text("session_id"));
            let address = address.map(|(call, session)| (call.to_owned(), session.to_owned()));
            return Err(Malformed { fields, address });
        }
        let owned = |field: &str| text(field).unwrap_or_default().to_owned();
        Ok(Self {
            call_id: owned("call_id"),
            session_id: owned("session_id"),
            turn_id: owned("turn_id"),
            tool_call_id: owned("tool_call_id"),
            name: owned("name"),
            args: params["args"].clone(),
            args_digest: owned("args_digest"),
            tools_version,
            confirm_required,
            timeout: params
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .map_or(DEFAULT_CALL_TIMEOUT, Duration::from_millis),
        })
    }

    fn occurrence(&self) -> Occurrence {
        (
            self.session_id.clone(),
            self.turn_id.clone(),
            self.tool_call_id.clone(),
            self.args_digest.clone(),
        )
    }
}

type Occurrence = (String, String, String, String);

/// A consent card: what the person sees, and all that Allow can send.
#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    pub call_id: String,
    pub session_id: String,
    /// The turn that made the call.
    pub turn_id: String,
    pub tool: String,
    pub args: Value,
    pub server: String,
    pub account: String,
    pub recipient: String,
    /// The snapshot: the redacted result in its canonical encoding.
    pub content: Arc<str>,
    pub content_digest: String,
    pub redactions: usize,
    /// When the card stops accepting Allow. An estimate (design: Deadlines).
    pub expires: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Decline,
}

/// Why nothing was sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Silent {
    /// The call came on a connection that is no longer current, or it was replaced since.
    StaleConnection,
    /// A malformed call without both ids cannot be answered.
    Unaddressable,
    /// No open card has that id.
    NotPending,
    /// `peer/tool/cancel` arrived first; Octos expects no result.
    Cancelled,
    /// The same call delivered again while it is read or asked: it is answered once, when it ends.
    Coalesced,
    /// A different or malformed frame under the id of a call still being read or asked. Any reply
    /// under that id would complete the live call, so this frame gets none.
    Conflicting,
}

/// What the executor did.
#[derive(Clone, Debug, PartialEq)]
pub enum Handled {
    Silent(Silent),
    /// A card is open for the person.
    Asking(Box<Card>),
    /// The result was written: `None` with the data, or the error kind. A written result is not
    /// necessarily acknowledged by the runtime.
    Answered(Option<Kind>),
    /// The result could not be written. It may or may not have reached the runtime. It is not sent
    /// again, and a repeated delivery of the call is answered `failed`, never with a receipt.
    Undelivered(Option<Kind>),
    /// A repeated delivery was answered with a receipt or the earlier error kind.
    Replayed(Option<Kind>),
    /// A command draft was answered at once with its receipt; the panel shows it.
    Drafted(Box<CommandDraft>),
}

/// A command the model suggested, for the person to review. Nothing runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandDraft {
    pub call_id: String,
    pub session_id: String,
    pub turn_id: String,
    /// One checked line: see [`super::args`].
    pub command: String,
    pub reason: String,
}

/// What the model gets for a draft: it was shown, and nothing ran.
pub fn draft_receipt() -> Value {
    serde_json::json!({"shown": true, "ran": false})
}

/// Reads tool results from a server.
pub trait ToolHost: Send + Sync {
    /// Runs the checked `args` on the server `identity` names, through its SSH connection.
    fn fetch(&self, args: &Args, identity: &Identity) -> Result<Value, String>;
    /// The secrets Arcnix holds for this server and account, removed literally from every result.
    fn known_secrets(&self, identity: &Identity) -> Vec<String>;
    /// The ids of the terminal tabs open on this server and account: a read names one of them or
    /// is refused. None, unless the host says otherwise.
    fn terminal_tabs(&self, _identity: &Identity) -> Vec<String> {
        Vec::new()
    }
}

/// Writes `peer/tool/result` requests. It is called under the executor's lock, so it must only
/// write; the runtime's answer is awaited elsewhere.
pub trait ResultSink: Send + Sync {
    fn write_result(&self, generation: u64, params: Value) -> Result<(), String>;
}

#[derive(Clone, Debug)]
struct Binding {
    generation: u64,
    revision: u64,
    recipient: String,
    server: String,
    account: String,
    ssh_generation: Option<u64>,
    registration: Option<Registration>,
    class: ToolClass,
}

#[derive(Clone, Debug, PartialEq)]
enum State {
    Reading,
    Asking,
    /// Answered with the data (`None`) or an error kind; `delivered` is false when the write
    /// failed.
    Answered {
        kind: Option<Kind>,
        delivered: bool,
    },
    Cancelled,
    /// Its connection was replaced; nothing was or will be sent.
    Void,
}

struct Record {
    call: Call,
    binding: Binding,
    received: Instant,
    state: State,
    card: Option<Card>,
}

/// A repeat the person allowed: the call it lets through.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Rerun {
    pub generation: u64,
    pub session_id: String,
    pub turn_id: String,
    pub tool_call_id: String,
    pub tool: String,
    /// The digest of the arguments the person saw.
    pub args_digest: String,
}

struct Inner {
    context: Context,
    records: HashMap<String, Record>,
    occurrences: HashMap<Occurrence, String>,
    /// Allowed repeats, each binding one call.
    reruns: HashSet<Rerun>,
    /// Each turn's calls and result bytes so far, by session and turn.
    turns: HashMap<(String, String), Usage>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Usage {
    calls: u32,
    bytes: usize,
}

pub struct Executor<H, S> {
    inner: Mutex<Inner>,
    host: Arc<H>,
    sink: Arc<S>,
}

impl<H: ToolHost, S: ResultSink> Executor<H, S> {
    pub fn new(context: Context, host: Arc<H>, sink: Arc<S>) -> Self {
        Self {
            inner: Mutex::new(Inner {
                context,
                records: HashMap::new(),
                occurrences: HashMap::new(),
                reruns: HashSet::new(),
                turns: HashMap::new(),
            }),
            host,
            sink,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn context(&self) -> Context {
        self.lock().context.clone()
    }

    /// Handles a `peer/tool/call` read on connection `generation`. A metadata or draft call is read
    /// and answered at once; a content call returns its card.
    pub fn on_call(&self, generation: u64, params: &Value) -> Handled {
        let received = Instant::now();
        let (call, identity, args) = {
            let mut inner = self.lock();
            if generation != inner.context.generation || inner.context.retired {
                return Handled::Silent(Silent::StaleConnection);
            }
            let call = match Call::parse(params) {
                Ok(call) => call,
                Err(Malformed {
                    address: Some((call_id, session_id)),
                    ..
                }) => {
                    // A refusal under the id of a live call would complete that call.
                    if inner.is_live(&call_id) {
                        return Handled::Silent(Silent::Conflicting);
                    }
                    return self.write(generation, &session_id, &call_id, Err(Kind::InvalidArgs));
                }
                Err(Malformed { address: None, .. }) => {
                    return Handled::Silent(Silent::Unaddressable);
                }
            };
            let occurrence = call.occurrence();
            let known = inner
                .records
                .get(&call.call_id)
                .map(|record| record.call.occurrence());
            let live = inner.is_live(&call.call_id);
            match (known, inner.occurrences.get(&occurrence)) {
                (Some(_), _) if live => {
                    let identical = inner.records[&call.call_id].call == call;
                    return Handled::Silent(if identical {
                        Silent::Coalesced
                    } else {
                        Silent::Conflicting
                    });
                }
                // A call_id reused for another call does not own the record it names.
                (Some(known), _) if known != occurrence => {
                    return self.write(
                        generation,
                        &call.session_id,
                        &call.call_id,
                        Err(Kind::NotApproved),
                    );
                }
                (Some(_), _) => return self.replay(&inner, generation, &call),
                // A second call_id for one occurrence.
                (None, Some(_)) => {
                    return self.write(
                        generation,
                        &call.session_id,
                        &call.call_id,
                        Err(Kind::NotApproved),
                    );
                }
                (None, None) => {}
            }
            let turn = (call.session_id.clone(), call.turn_id.clone());
            let usage = inner.turns.entry(turn).or_default();
            usage.calls += 1;
            let over = usage.calls > TURN_MAX_CALLS || usage.bytes >= TURN_MAX_RESULT_BYTES;
            // Typed arguments are checked before anything is read.
            let checked = if over {
                Err(Kind::LimitReached)
            } else if args_digest(&call.args) == call.args_digest {
                let bound = inner.bind(&call, generation);
                let rerun = Rerun {
                    generation,
                    session_id: call.session_id.clone(),
                    turn_id: call.turn_id.clone(),
                    tool_call_id: call.tool_call_id.clone(),
                    tool: call.name.clone(),
                    args_digest: call.args_digest.clone(),
                };
                match bound {
                    // Without the app's confirmation only after an allowed repeat, once.
                    Ok(binding)
                        if binding.class == ToolClass::Content
                            && !call.confirm_required
                            && !inner.reruns.remove(&rerun) =>
                    {
                        Err(Kind::NotApproved)
                    }
                    Ok(binding) => args::parse(&call.name, &call.args)
                        .map(|args| (binding, args))
                        .map_err(|_| Kind::InvalidArgs),
                    Err(kind) => Err(kind),
                }
            } else {
                Err(Kind::NotApproved)
            };
            let problem = checked.as_ref().err().copied();
            inner.occurrences.insert(occurrence, call.call_id.clone());
            let (binding, args) = match checked {
                Ok((binding, args)) => (binding, Some(args)),
                Err(_) => (Binding::refused(generation), None),
            };
            let identity = Identity {
                server: binding.server.clone(),
                account: binding.account.clone(),
                ssh_generation: binding.ssh_generation,
            };
            inner.records.insert(
                call.call_id.clone(),
                Record {
                    call: call.clone(),
                    binding,
                    received,
                    state: State::Reading,
                    card: None,
                },
            );
            match (problem, args) {
                // A draft reads nothing: it is answered at once and shown.
                (None, Some(Args::Draft { command, reason })) => {
                    let draft = CommandDraft {
                        call_id: call.call_id.clone(),
                        session_id: call.session_id.clone(),
                        turn_id: call.turn_id.clone(),
                        command,
                        reason,
                    };
                    return match self.answer(&mut inner, &call.call_id, Ok(draft_receipt())) {
                        Handled::Answered(None) => Handled::Drafted(Box::new(draft)),
                        other => other,
                    };
                }
                (None, Some(args)) => (call, identity, args),
                (problem, _) => {
                    let kind = problem.unwrap_or(Kind::InvalidArgs);
                    return self.answer(&mut inner, &call.call_id, Err(kind));
                }
            }
        };
        // Read outside the lock: it goes over SSH. A terminal tab must be this server's.
        let result = match &args {
            Args::Terminal { tab, .. } if !self.host.terminal_tabs(&identity).contains(tab) => {
                Err(Kind::InvalidArgs)
            }
            _ => self.host.fetch(&args, &identity).map_err(|_| Kind::Failed),
        };
        let redactor = Redactor::new(self.host.known_secrets(&identity));

        let mut inner = self.lock();
        match inner.records.get(&call.call_id).map(|record| &record.state) {
            Some(State::Reading) => {}
            Some(State::Cancelled) => return Handled::Silent(Silent::Cancelled),
            _ => return Handled::Silent(Silent::StaleConnection),
        }
        let result = match result {
            Ok(result) => result,
            Err(kind) => return self.answer(&mut inner, &call.call_id, Err(kind)),
        };
        let (redacted, redactions) = redactor.value(&result);
        // Redacted whole, then held to the tool's limits.
        let redacted = match args::fit(&args, redacted) {
            Ok(fitted) => fitted,
            Err(Unfit::Shape) => return self.answer(&mut inner, &call.call_id, Err(Kind::Failed)),
            Err(Unfit::TooLarge) => {
                return self.answer(&mut inner, &call.call_id, Err(Kind::TooLarge));
            }
        };
        let snapshot: Arc<str> = canonical(&redacted).into();
        if let Err(kind) = inner.revalidate(&call.call_id, Instant::now()) {
            return self.settle(&mut inner, &call.call_id, kind);
        }
        let class = inner.records[&call.call_id].binding.class;
        let asks = class == ToolClass::Content || call.confirm_required;
        let turn = (call.session_id.clone(), call.turn_id.clone());
        let used = inner.turns.get(&turn).map_or(0, |usage| usage.bytes);
        if used + snapshot.len() > TURN_MAX_RESULT_BYTES {
            return self.answer(&mut inner, &call.call_id, Err(Kind::LimitReached));
        }
        let record = inner
            .records
            .get_mut(&call.call_id)
            .expect("the record was just read");
        if !asks {
            let data = serde_json::from_str(&snapshot).expect("a snapshot is JSON");
            return self.answer(&mut inner, &call.call_id, Ok(data));
        }
        let card = Card {
            call_id: call.call_id.clone(),
            session_id: call.session_id.clone(),
            turn_id: call.turn_id.clone(),
            tool: call.name.clone(),
            args: call.args.clone(),
            server: record.binding.server.clone(),
            account: record.binding.account.clone(),
            recipient: record.binding.recipient.clone(),
            content_digest: digest(&snapshot),
            content: snapshot,
            redactions,
            expires: deadline(record.received, call.timeout),
        };
        record.state = State::Asking;
        record.card = Some(card.clone());
        Handled::Asking(Box::new(card))
    }

    /// The person's decision on an open card.
    pub fn decide(&self, call_id: &str, decision: Decision) -> Handled {
        let mut inner = self.lock();
        let Some(record) = inner
            .records
            .get(call_id)
            .filter(|record| record.state == State::Asking)
        else {
            return Handled::Silent(Silent::NotPending);
        };
        let card = record.card.clone().expect("an asking record has a card");
        if decision == Decision::Decline {
            return self.answer(&mut inner, call_id, Err(Kind::Declined));
        }
        if let Err(kind) = inner.revalidate(call_id, Instant::now()) {
            return self.settle(&mut inner, call_id, kind);
        }
        if digest(&card.content) != card.content_digest {
            return self.answer(&mut inner, call_id, Err(Kind::NotApproved));
        }
        let data = serde_json::from_str(&card.content).expect("a snapshot is JSON");
        self.answer(&mut inner, call_id, Ok(data))
    }

    /// `peer/tool/cancel`: stops a call that has not been answered. Returns whether it did.
    pub fn cancel(&self, call_id: &str) -> bool {
        let mut inner = self.lock();
        match inner.records.get_mut(call_id) {
            Some(record) if matches!(record.state, State::Reading | State::Asking) => {
                record.state = State::Cancelled;
                true
            }
            _ => false,
        }
    }

    /// Answers every open card that no longer holds at `now`, such as one past its deadline.
    /// Returns their call ids.
    pub fn expire_due(&self, now: Instant) -> Vec<String> {
        self.sweep(now)
    }

    /// A new runtime connection replaces the current one. The old one's open calls are void:
    /// nothing is sent for them on any connection. Returns their call ids, so their cards close.
    pub fn connection_replaced(&self, generation: u64) -> Vec<String> {
        let mut inner = self.lock();
        inner.context.generation = generation;
        inner.context.retired = false;
        inner.void_where(|record| record.binding.generation != generation)
    }

    /// The current connection is being replaced: nothing more is sent on it. Returns the call ids
    /// voided.
    /// A turn ended: its usage is forgotten.
    pub fn turn_ended(&self, session_id: &str, turn_id: &str) {
        let turn = (session_id.to_owned(), turn_id.to_owned());
        self.lock().turns.remove(&turn);
    }

    /// The person allowed a repeat: one call matching it may be read without the app's
    /// confirmation, and still asks before anything is sent.
    pub fn allow_rerun(&self, rerun: Rerun) {
        self.lock().reruns.insert(rerun);
    }

    /// Whether an allowed repeat still waits for its call.
    pub fn awaits_rerun(&self, rerun: &Rerun) -> bool {
        self.lock().reruns.contains(rerun)
    }

    /// Forgets an allowed repeat whose call did not come. The worker forgets each when its card
    /// ends: on expiry, at the end of its turn, and when its session or SSH connection goes.
    pub fn forget_rerun(&self, rerun: &Rerun) {
        self.lock().reruns.remove(rerun);
    }

    pub fn retire(&self) -> Vec<String> {
        let mut inner = self.lock();
        inner.context.retired = true;
        inner.turns.clear();
        inner.reruns.clear();
        inner.void_where(|_| true)
    }

    /// New settings: their revision and recipient. Open cards bound to the old ones are answered.
    pub fn settings_changed(&self, revision: u64, recipient: &str) -> Vec<String> {
        {
            let mut inner = self.lock();
            inner.context.revision = revision;
            inner.context.recipient = recipient.to_owned();
        }
        self.sweep(Instant::now())
    }

    /// A session's identity, registration or permitted tools changed. Its open cards that no longer
    /// hold are answered.
    pub fn session_changed(&self, session_id: &str, state: Option<SessionState>) -> Vec<String> {
        {
            let mut inner = self.lock();
            match state {
                Some(state) => inner.context.sessions.insert(session_id.to_owned(), state),
                None => inner.context.sessions.remove(session_id),
            };
        }
        self.sweep(Instant::now())
    }

    /// The SSH connection of a server identity was lost (`None`) or made again with a new
    /// generation. Only that identity's open cards are answered.
    pub fn identity_changed(
        &self,
        server: &str,
        account: &str,
        ssh_generation: Option<u64>,
    ) -> Vec<String> {
        {
            let mut inner = self.lock();
            for session in inner.context.sessions.values_mut() {
                if session.identity.server == server && session.identity.account == account {
                    session.identity.ssh_generation = ssh_generation;
                }
            }
        }
        self.sweep(Instant::now())
    }

    /// Answers every open card that no longer holds.
    fn sweep(&self, now: Instant) -> Vec<String> {
        let mut inner = self.lock();
        let open: Vec<String> = inner
            .records
            .iter()
            .filter(|(_, record)| record.state == State::Asking)
            .map(|(call_id, _)| call_id.clone())
            .collect();
        let mut answered = Vec::new();
        for call_id in open {
            if let Err(kind) = inner.revalidate(&call_id, now) {
                self.settle(&mut inner, &call_id, kind);
                answered.push(call_id);
            }
        }
        answered
    }

    /// Ends a call that failed revalidation: void if its connection is gone, otherwise answered.
    fn settle(&self, inner: &mut Inner, call_id: &str, kind: Revalidation) -> Handled {
        match kind {
            Revalidation::Connection => {
                if let Some(record) = inner.records.get_mut(call_id) {
                    record.state = State::Void;
                }
                Handled::Silent(Silent::StaleConnection)
            }
            Revalidation::Kind(kind) => self.answer(inner, call_id, Err(kind)),
        }
    }

    /// Records a call's answer and writes it, under the lock.
    fn answer(&self, inner: &mut Inner, call_id: &str, outcome: Result<Value, Kind>) -> Handled {
        let call = &inner.records[call_id].call;
        let turn = (call.session_id.clone(), call.turn_id.clone());
        // Within the turn's bytes, counted as they are sent; cards open at once can both fit
        // alone, so this is checked again here.
        let outcome = match outcome {
            Ok(data) => {
                let size = canonical(&data).len();
                let usage = inner.turns.entry(turn).or_default();
                if usage.bytes + size > TURN_MAX_RESULT_BYTES {
                    Err(Kind::LimitReached)
                } else {
                    usage.bytes += size;
                    Ok(data)
                }
            }
            refused => refused,
        };
        let record = inner
            .records
            .get_mut(call_id)
            .expect("answers go to recorded calls");
        let kind = outcome.as_ref().err().copied();
        let (generation, session_id) = (record.binding.generation, record.call.session_id.clone());
        let handled = self.write(generation, &session_id, call_id, outcome);
        record.state = State::Answered {
            kind,
            delivered: !matches!(handled, Handled::Undelivered(_)),
        };
        record.card = None;
        handled
    }

    fn replay(&self, inner: &Inner, generation: u64, call: &Call) -> Handled {
        let outcome = match inner.records.get(&call.call_id).map(|record| &record.state) {
            Some(State::Answered {
                kind: None,
                delivered: true,
            }) => Ok(json!({"receipt": {"status": "finished"}})),
            // The data may not have reached the runtime: no receipt says it did, and it is not
            // sent again.
            Some(State::Answered {
                kind: None,
                delivered: false,
            }) => Err(Kind::Failed),
            Some(State::Answered {
                kind: Some(kind), ..
            }) => Err(*kind),
            Some(State::Cancelled) => Err(Kind::Cancelled),
            // Voided when its connection was replaced: it was never answered.
            _ => Err(Kind::NotApproved),
        };
        let kind = outcome.as_ref().err().copied();
        match self.write(generation, &call.session_id, &call.call_id, outcome) {
            Handled::Answered(_) => Handled::Replayed(kind),
            other => other,
        }
    }

    fn write(
        &self,
        generation: u64,
        session_id: &str,
        call_id: &str,
        outcome: Result<Value, Kind>,
    ) -> Handled {
        let kind = outcome.as_ref().err().copied();
        let mut params = Map::new();
        params.insert("session_id".into(), session_id.into());
        params.insert("call_id".into(), call_id.into());
        match outcome {
            Ok(data) => {
                params.insert("ok".into(), true.into());
                params.insert("data".into(), data);
            }
            Err(kind) => {
                params.insert("ok".into(), false.into());
                params.insert(
                    "error".into(),
                    json!({"kind": kind.as_str(), "message": kind.message()}),
                );
            }
        }
        match self.sink.write_result(generation, Value::Object(params)) {
            Ok(()) => Handled::Answered(kind),
            Err(_) => Handled::Undelivered(kind),
        }
    }
}

enum Revalidation {
    /// The call's runtime connection is gone: nothing can be sent for it.
    Connection,
    Kind(Kind),
}

impl Inner {
    /// Whether a call is still being read or asked.
    fn is_live(&self, call_id: &str) -> bool {
        self.records
            .get(call_id)
            .is_some_and(|record| matches!(record.state, State::Reading | State::Asking))
    }

    fn void_where(&mut self, affected: impl Fn(&Record) -> bool) -> Vec<String> {
        let mut voided = Vec::new();
        for (call_id, record) in &mut self.records {
            if matches!(record.state, State::Reading | State::Asking) && affected(record) {
                record.state = State::Void;
                record.card = None;
                voided.push(call_id.clone());
            }
        }
        voided
    }

    /// The binding of a new call, or why the call cannot be bound.
    fn bind(&self, call: &Call, generation: u64) -> Result<Binding, Kind> {
        if !M1_TOOLS.contains(&call.name.as_str()) {
            return Err(Kind::NotApproved);
        }
        let session = self
            .context
            .sessions
            .get(&call.session_id)
            .ok_or(Kind::StaleRegistration)?;
        let registration = session
            .registration
            .filter(|registration| registration.generation == generation)
            .ok_or(Kind::StaleRegistration)?;
        if call.tools_version != Some(registration.version) {
            return Err(Kind::StaleRegistration);
        }
        let class = *session.tools.get(&call.name).ok_or(Kind::NotPermitted)?;
        if session.identity.ssh_generation.is_none() {
            return Err(Kind::NotConnected);
        }
        Ok(Binding {
            generation,
            revision: self.context.revision,
            recipient: self.context.recipient.clone(),
            server: session.identity.server.clone(),
            account: session.identity.account.clone(),
            ssh_generation: session.identity.ssh_generation,
            registration: Some(registration),
            class,
        })
    }

    /// Compares a call's binding with the state now.
    fn revalidate(&self, call_id: &str, now: Instant) -> Result<(), Revalidation> {
        let record = &self.records[call_id];
        let (binding, call) = (&record.binding, &record.call);
        if binding.generation != self.context.generation || self.context.retired {
            return Err(Revalidation::Connection);
        }
        let fail = |kind| Err(Revalidation::Kind(kind));
        let Some(session) = self.context.sessions.get(&call.session_id) else {
            return fail(Kind::StaleRegistration);
        };
        if (&session.identity.server, &session.identity.account)
            != (&binding.server, &binding.account)
        {
            return fail(Kind::IdentityChanged);
        }
        if session.identity.ssh_generation.is_none()
            || session.identity.ssh_generation != binding.ssh_generation
        {
            return fail(Kind::NotConnected);
        }
        if session.registration != binding.registration {
            return fail(Kind::StaleRegistration);
        }
        if self.context.recipient != binding.recipient {
            return fail(Kind::RecipientChanged);
        }
        if self.context.revision != binding.revision {
            return fail(Kind::ConfigChanged);
        }
        if session.tools.get(&call.name) != Some(&binding.class) {
            return fail(Kind::NotPermitted);
        }
        if record.card.as_ref().is_some_and(|card| now > card.expires) {
            return fail(Kind::Expired);
        }
        Ok(())
    }
}

impl Binding {
    /// The binding of a call refused before it was bound. It is never revalidated.
    fn refused(generation: u64) -> Self {
        Self {
            generation,
            revision: 0,
            recipient: String::new(),
            server: String::new(),
            account: String::new(),
            ssh_generation: None,
            registration: None,
            class: ToolClass::Metadata,
        }
    }
}

/// The estimated end of a card's window: the call's timeout from receipt, less the transport
/// allowance and the time kept to report.
fn deadline(received: Instant, timeout: Duration) -> Instant {
    received + timeout.saturating_sub(TRANSPORT_ALLOWANCE + REPORT_MARGIN)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    const G: u64 = 1;
    const READ: &str = "arcnix.files.read";
    const DISKS: &str = "arcnix.server.disks";
    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn class_of(name: &str) -> ToolClass {
        match name {
            "arcnix.server.logs" | "arcnix.files.read" | "arcnix.terminal.read" => {
                ToolClass::Content
            }
            "arcnix.command.draft" => ToolClass::Draft,
            _ => ToolClass::Metadata,
        }
    }
    fn tools() -> BTreeMap<String, ToolClass> {
        M1_TOOLS
            .iter()
            .map(|name| ((*name).to_owned(), class_of(name)))
            .collect()
    }
    fn metadata_only() -> BTreeMap<String, ToolClass> {
        tools()
            .into_iter()
            .filter(|(_, class)| *class != ToolClass::Content)
            .collect()
    }
    fn session(server: &str) -> SessionState {
        SessionState {
            identity: Identity {
                server: server.into(),
                account: "deploy".into(),
                ssh_generation: Some(1),
            },
            registration: Some(Registration {
                generation: G,
                version: 3,
            }),
            tools: tools(),
        }
    }
    fn context() -> Context {
        let sessions = [("S", session("web-01")), ("S2", session("web-02"))];
        Context {
            generation: G,
            retired: false,
            revision: 1,
            recipient: "provider-a".into(),
            sessions: sessions
                .into_iter()
                .map(|(id, state)| (id.to_owned(), state))
                .collect(),
        }
    }

    /// Servers' data by server name; records every read.
    #[derive(Default)]
    struct Host {
        data: Mutex<HashMap<String, Value>>,
        fail: Mutex<bool>,
        fetched: Mutex<Vec<(String, String)>>,
        /// Holds the next read until released.
        hold: Mutex<Option<Pause>>,
        /// Each server's terminal tabs.
        tabs: Mutex<HashMap<String, Vec<String>>>,
    }
    impl ToolHost for Host {
        fn fetch(&self, args: &Args, identity: &Identity) -> Result<Value, String> {
            let tool = args.tool();
            let hold = self.hold.lock().unwrap().take();
            if let Some((entered, release)) = hold {
                let _ = entered.send(());
                let _ = release.recv_timeout(Duration::from_secs(5));
            }
            self.fetched
                .lock()
                .unwrap()
                .push((tool.to_owned(), identity.server.clone()));
            if *self.fail.lock().unwrap() {
                return Err("server unreachable".into());
            }
            Ok(self
                .data
                .lock()
                .unwrap()
                .get(&identity.server)
                .cloned()
                .unwrap_or(json!({"lines": []})))
        }
        fn known_secrets(&self, _identity: &Identity) -> Vec<String> {
            vec!["s3cr3t-value".to_owned(), "k3y".to_owned()]
        }
        fn terminal_tabs(&self, identity: &Identity) -> Vec<String> {
            let tabs = self.tabs.lock().unwrap();
            tabs.get(&identity.server).cloned().unwrap_or_default()
        }
    }
    impl Host {
        fn set(&self, server: &str, content: &str) {
            self.data
                .lock()
                .unwrap()
                .insert(server.into(), json!({"lines": [content], "version": "v1"}));
        }
        fn reads(&self) -> usize {
            self.fetched.lock().unwrap().len()
        }
    }

    type Pause = (mpsc::Sender<()>, mpsc::Receiver<()>);

    /// Every result written; the next write can be held to pause the step that sends.
    #[derive(Default)]
    /// Models Octos's side: a delivered call is pending until its first final reply. Later
    /// replies under its id are kept apart as `late`; Octos would discard them.
    struct Sink {
        sent: Mutex<Vec<(u64, Value)>>,
        pause: Mutex<Option<Pause>>,
        pending: Mutex<HashSet<String>>,
        late: Mutex<Vec<Value>>,
        fail_next: Mutex<bool>,
    }
    impl ResultSink for Sink {
        fn write_result(&self, generation: u64, params: Value) -> Result<(), String> {
            // Taken out first: the write blocks here, and must not hold the sink's own lock
            // meanwhile.
            let pause = self.pause.lock().unwrap().take();
            if let Some((entered, release)) = pause {
                let _ = entered.send(());
                let _ = release.recv_timeout(Duration::from_secs(5));
            }
            if std::mem::take(&mut *self.fail_next.lock().unwrap()) {
                return Err("the runtime's input is closed".into());
            }
            let call_id = params["call_id"].as_str().unwrap_or_default().to_owned();
            if self.pending.lock().unwrap().remove(&call_id) {
                self.sent.lock().unwrap().push((generation, params));
            } else {
                self.late.lock().unwrap().push(params);
            }
            Ok(())
        }
    }
    impl Sink {
        fn late(&self) -> Vec<Value> {
            self.late.lock().unwrap().clone()
        }
        fn results(&self) -> Vec<Value> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .map(|(_, params)| params.clone())
                .collect()
        }
        fn body(&self) -> String {
            serde_json::to_string(&self.results()).unwrap()
        }
        fn kinds(&self) -> Vec<Option<String>> {
            self.results()
                .iter()
                .map(|params| params["error"]["kind"].as_str().map(str::to_owned))
                .collect()
        }
        fn hold_next(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
            let (entered, reached) = mpsc::channel();
            let (release, resume) = mpsc::channel();
            *self.pause.lock().unwrap() = Some((entered, resume));
            (reached, release)
        }
    }

    type Exec = Executor<Host, Sink>;
    struct Rig {
        executor: Arc<Exec>,
        host: Arc<Host>,
        sink: Arc<Sink>,
    }
    fn rig_with(context: Context) -> Rig {
        let (host, sink) = (Arc::new(Host::default()), Arc::new(Sink::default()));
        host.set("web-01", "A-web01");
        host.set("web-02", "A-web02");
        let executor = Arc::new(Executor::new(context, Arc::clone(&host), Arc::clone(&sink)));
        Rig {
            executor,
            host,
            sink,
        }
    }
    fn rig() -> Rig {
        rig_with(context())
    }
    impl Rig {
        /// Delivers a frame as Octos does: its call is pending until its first final reply.
        fn deliver(&self, frame: &Value) -> Handled {
            if let Some(call_id) = frame.get("call_id").and_then(Value::as_str) {
                self.sink.pending.lock().unwrap().insert(call_id.to_owned());
            }
            self.executor.on_call(G, frame)
        }
    }

    fn frame(session: &str, tool: &str, args: Value) -> Value {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        json!({
            "call_id": format!("call-{n}"), "session_id": session, "turn_id": format!("T-{n}"),
            "tool_call_id": format!("tc-{n}"), "name": tool, "args_digest": args_digest(&args), "args": args,
            "tools_version": 3, "confirm_required": class_of(tool) == ToolClass::Content, "timeout_ms": 180_000,
        })
    }
    fn read_frame(session: &str) -> Value {
        frame(
            session,
            READ,
            json!({"path": "/etc/app.conf", "start": 1, "end": 40}),
        )
    }
    fn asking(handled: Handled) -> Card {
        match handled {
            Handled::Asking(card) => *card,
            other => panic!("expected a card, got {other:?}"),
        }
    }
    fn with_session(executor: &Exec, change: impl FnOnce(&mut SessionState)) -> Vec<String> {
        let mut state = executor.context().sessions["S"].clone();
        change(&mut state);
        executor.session_changed("S", Some(state))
    }

    // ------------------------------------------------------------ the frozen snapshot (M0 C6.6)

    #[test]
    fn allow_sends_the_snapshot_whatever_happens_to_the_source() {
        for change in ["none", "replaced", "unreadable"] {
            let rig = rig();
            let card = asking(rig.deliver(&read_frame("S")));
            match change {
                "replaced" => rig.host.set("web-01", "B-MARK"),
                "unreadable" => *rig.host.fail.lock().unwrap() = true,
                _ => {}
            }
            assert_eq!(
                rig.executor.decide(&card.call_id, Decision::Allow),
                Handled::Answered(None),
                "{change}"
            );
            let sent = rig.sink.results();
            assert_eq!(sent.len(), 1, "{change}");
            assert_eq!(
                sent[0]["data"],
                json!({"lines": ["A-web01"], "version": "v1"}),
                "{change}"
            );
            assert_eq!(
                digest(&canonical(&sent[0]["data"])),
                card.content_digest,
                "{change}"
            );
            assert_eq!(
                (rig.host.reads(), &*card.content),
                (1, r#"{"lines":["A-web01"],"version":"v1"}"#),
                "{change}"
            );
        }
    }

    #[test]
    fn decline_expiry_and_revocation_send_no_content() {
        let rig = rig();
        let declined = asking(rig.deliver(&read_frame("S")));
        assert_eq!(
            rig.executor.decide(&declined.call_id, Decision::Decline),
            Handled::Answered(Some(Kind::Declined))
        );
        let mut short = read_frame("S");
        short["timeout_ms"] = json!(50);
        let expired = asking(rig.deliver(&short));
        assert_eq!(
            rig.executor.decide(&expired.call_id, Decision::Allow),
            Handled::Answered(Some(Kind::Expired))
        );
        let swept = asking(rig.deliver(&read_frame("S")));
        assert_eq!(
            rig.executor
                .expire_due(Instant::now() + Duration::from_secs(3600)),
            vec![swept.call_id.clone()]
        );
        let revoked = asking(rig.deliver(&read_frame("S")));
        assert_eq!(
            with_session(&rig.executor, |state| state.tools = metadata_only()),
            vec![revoked.call_id.clone()]
        );
        assert_eq!(
            rig.executor.decide(&revoked.call_id, Decision::Allow),
            Handled::Silent(Silent::NotPending)
        );
        let kinds =
            ["declined", "expired", "expired", "not_permitted"].map(|kind| Some(kind.to_owned()));
        assert_eq!(rig.sink.kinds(), kinds);
        assert!(!rig.sink.body().contains("A-web01"));
    }

    #[test]
    fn secrets_are_redacted_before_the_snapshot() {
        let rig = rig();
        rig.host
            .set("web-01", "conf with s3cr3t-value and password=hunter2");
        let card = asking(rig.deliver(&read_frame("S")));
        assert_eq!(card.redactions, 2);
        assert!(!card.content.contains("s3cr3t-value") && !card.content.contains("hunter2"));
        rig.executor.decide(&card.call_id, Decision::Allow);
        let body = rig.sink.body();
        assert!(
            !body.contains("s3cr3t-value") && !body.contains("hunter2"),
            "{body}"
        );
        assert_eq!(
            digest(&canonical(&rig.sink.results()[0]["data"])),
            card.content_digest
        );
    }

    #[test]
    fn an_unreadable_source_asks_nothing() {
        let rig = rig();
        *rig.host.fail.lock().unwrap() = true;
        assert_eq!(
            rig.deliver(&read_frame("S")),
            Handled::Answered(Some(Kind::Failed))
        );
        assert_eq!(rig.sink.kinds(), vec![Some("failed".to_owned())]);
    }

    // ------------------------------------------------------------ routing by server identity (M0
    // C10.1, C6.6)

    #[test]
    fn every_call_reads_its_own_sessions_server() {
        let rig = rig();
        for session in ["S", "S2"] {
            assert_eq!(
                rig.deliver(&frame(session, DISKS, json!({}))),
                Handled::Answered(None)
            );
        }
        let fetched = rig.host.fetched.lock().unwrap().clone();
        assert_eq!(
            fetched,
            [
                (DISKS.to_owned(), "web-01".to_owned()),
                (DISKS.to_owned(), "web-02".to_owned())
            ]
        );
        let data: Vec<Value> = rig
            .sink
            .results()
            .iter()
            .map(|params| params["data"].clone())
            .collect();
        assert_eq!(
            data,
            [
                json!({"lines": ["A-web01"], "version": "v1"}),
                json!({"lines": ["A-web02"], "version": "v1"})
            ]
        );
    }

    #[test]
    fn cards_for_two_servers_send_their_own_snapshots_in_any_order() {
        let rig = rig();
        let first = asking(rig.deliver(&read_frame("S")));
        let second = asking(rig.deliver(&read_frame("S2")));
        rig.host.set("web-01", "LATE-1");
        rig.host.set("web-02", "LATE-2");
        rig.executor.decide(&second.call_id, Decision::Allow);
        rig.executor.decide(&first.call_id, Decision::Allow);
        let sent: Vec<(String, Value)> = rig
            .sink
            .results()
            .into_iter()
            .map(|params| {
                (
                    params["call_id"].as_str().unwrap().to_owned(),
                    params["data"]["lines"][0].clone(),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [
                (second.call_id, json!("A-web02")),
                (first.call_id, json!("A-web01"))
            ]
        );
        assert!(!rig.sink.body().contains("LATE"));
    }

    // ------------------------------------------------------------ validation and the binding (M0
    // C11.11)

    #[test]
    fn malformed_calls_are_refused_before_a_claim() {
        let rig = rig();
        let base = read_frame("S");
        let mut variants: Vec<(String, Value)> = Vec::new();
        for field in [
            "turn_id",
            "tool_call_id",
            "name",
            "call_id",
            "args_digest",
            "session_id",
            "args",
        ] {
            let mut missing = base.clone();
            missing.as_object_mut().unwrap().remove(field);
            variants.push((format!("missing {field}"), missing));
        }
        for field in ["turn_id", "tool_call_id", "name"] {
            let mut empty = base.clone();
            empty[field] = json!("");
            variants.push((format!("empty {field}"), empty));
        }
        for (field, value) in [
            ("args", json!(["systemctl"])),
            ("tools_version", json!("3")),
            ("tools_version", json!(true)),
            ("confirm_required", json!("yes")),
        ] {
            let mut wrong = base.clone();
            wrong[field] = value.clone();
            variants.push((format!("{field} = {value}"), wrong));
        }
        variants.push(("not an object".into(), json!(["call"])));
        let mut refused = 0;
        for (label, variant) in variants {
            let handled = rig.deliver(&variant);
            let addressable =
                variant.get("call_id").is_some() && variant.get("session_id").is_some();
            let expected = if addressable {
                refused += 1;
                Handled::Answered(Some(Kind::InvalidArgs))
            } else {
                Handled::Silent(Silent::Unaddressable)
            };
            assert_eq!(handled, expected, "{label}");
        }
        assert_eq!(
            rig.sink.kinds(),
            vec![Some("invalid_args".to_owned()); refused]
        );
        assert_eq!(rig.host.reads(), 0);
        // Nothing was claimed: the well-formed frame with the same ids is handled normally.
        asking(rig.deliver(&base));
    }

    #[test]
    fn a_second_frame_cannot_change_an_open_card() {
        let rig = rig();
        let base = read_frame("S");
        let card = asking(rig.deliver(&base));
        let mut changed_args = base.clone();
        changed_args["args"] = json!({"path": "/etc/shadow"});
        changed_args["args_digest"] = json!(args_digest(&changed_args["args"]));
        let mut variants = vec![changed_args];
        for (field, value) in [
            ("turn_id", json!("T-other")),
            ("tool_call_id", json!("tc-other")),
            ("name", json!("arcnix.server.logs")),
            ("session_id", json!("S2")),
            ("tools_version", json!(4)),
            ("args_digest", json!(format!("sha256:{}", "0".repeat(64)))),
            ("call_id", json!("call-other")),
        ] {
            let mut variant = base.clone();
            variant[field] = value;
            variants.push(variant);
        }
        // Slice 2 review, finding 2: under the live call's id nothing is answered; another id
        // claiming the same occurrence is refused under its own id.
        for variant in &variants {
            let expected = if variant["call_id"] == base["call_id"] {
                Handled::Silent(Silent::Conflicting)
            } else {
                Handled::Answered(Some(Kind::NotApproved))
            };
            assert_eq!(rig.deliver(variant), expected, "{variant}");
        }
        // The panel's copy of the card is not what is sent.
        let mut copy = card.clone();
        copy.content = r#"{"lines":["edited"],"version":"v1"}"#.into();
        assert_eq!(
            rig.executor.decide(&copy.call_id, Decision::Allow),
            Handled::Answered(None)
        );
        let data: Vec<Value> = rig
            .sink
            .results()
            .into_iter()
            .filter(|params| params["ok"] == json!(true))
            .collect();
        assert_eq!(data.len(), 1);
        assert_eq!(
            data[0]["data"],
            json!({"lines": ["A-web01"], "version": "v1"})
        );
        assert_eq!(rig.host.reads(), 1);
        assert!(rig.sink.late().is_empty(), "{:?}", rig.sink.late());
    }

    #[test]
    fn the_digest_and_the_tool_must_match() {
        let rig = rig();
        let mut forged = read_frame("S");
        forged["args"] = json!({"path": "/etc/shadow"});
        assert_eq!(
            rig.deliver(&forged),
            Handled::Answered(Some(Kind::NotApproved))
        );
        let unknown = frame("S", "arcnix.server.run", json!({"command": "id"}));
        assert_eq!(
            rig.deliver(&unknown),
            Handled::Answered(Some(Kind::NotApproved))
        );
        assert_eq!(rig.host.reads(), 0);
    }

    // ------------------------------------------------------------ registration and permission (M0
    // C11.8)

    #[test]
    fn registration_and_permission_belong_to_the_calls_session() {
        let mut context = context();
        context.sessions.get_mut("S").unwrap().tools = metadata_only();
        let mut other_generation = session("web-03");
        other_generation.registration = Some(Registration {
            generation: G - 1,
            version: 3,
        });
        context.sessions.insert("S4".into(), other_generation);
        let rig = rig_with(context);
        let mut newer = read_frame("S2");
        newer["tools_version"] = json!(4);
        let mut missing = read_frame("S2");
        missing.as_object_mut().unwrap().remove("tools_version");
        let cases = [
            (newer, Kind::StaleRegistration),
            (missing, Kind::StaleRegistration),
            (read_frame("S3"), Kind::StaleRegistration),
            (read_frame("S4"), Kind::StaleRegistration),
            (read_frame("S"), Kind::NotPermitted),
        ];
        for (call, kind) in cases {
            assert_eq!(rig.deliver(&call), Handled::Answered(Some(kind)), "{call}");
        }
        assert_eq!(rig.host.reads(), 0);
        asking(rig.deliver(&read_frame("S2")));
        assert_eq!(
            rig.deliver(&frame("S", DISKS, json!({}))),
            Handled::Answered(None)
        );
    }

    // ------------------------------------------------------------ changes against the send (M0
    // C11.12)

    type Change = fn(&Exec) -> Vec<String>;

    fn change(
        label: &'static str,
        change: Change,
        kind: Option<&'static str>,
    ) -> (&'static str, Change, Option<&'static str>) {
        (label, change, kind)
    }

    fn changes() -> Vec<(&'static str, Change, Option<&'static str>)> {
        vec![
            change("retired", |e| e.retire(), None),
            change(
                "connection replaced",
                |e| e.connection_replaced(G + 1),
                None,
            ),
            change(
                "settings revision",
                |e| e.settings_changed(2, "provider-a"),
                Some("config_changed"),
            ),
            change(
                "recipient",
                |e| e.settings_changed(1, "provider-b"),
                Some("recipient_changed"),
            ),
            change(
                "permission lowered",
                |e| with_session(e, |s| s.tools = metadata_only()),
                Some("not_permitted"),
            ),
            change(
                "registration",
                |e| {
                    with_session(e, |s| {
                        s.registration = Some(Registration {
                            generation: G,
                            version: 4,
                        })
                    })
                },
                Some("stale_registration"),
            ),
            change(
                "account",
                |e| with_session(e, |s| s.identity.account = "root".into()),
                Some("identity_changed"),
            ),
            change(
                "server",
                |e| with_session(e, |s| s.identity.server = "web-02".into()),
                Some("identity_changed"),
            ),
            change(
                "ssh lost",
                |e| e.identity_changed("web-01", "deploy", None),
                Some("not_connected"),
            ),
            change(
                "ssh reconnected",
                |e| e.identity_changed("web-01", "deploy", Some(2)),
                Some("not_connected"),
            ),
        ]
    }

    #[test]
    fn a_change_that_comes_first_sends_nothing() {
        for (label, change, kind) in changes() {
            let rig = rig();
            let card = asking(rig.deliver(&read_frame("S")));
            assert_eq!(change(&rig.executor), vec![card.call_id.clone()], "{label}");
            assert_eq!(
                rig.executor.decide(&card.call_id, Decision::Allow),
                Handled::Silent(Silent::NotPending)
            );
            assert_eq!(
                rig.sink.kinds(),
                kind.map(|kind| Some(kind.to_owned()))
                    .into_iter()
                    .collect::<Vec<_>>()
            );
            assert!(!rig.sink.body().contains("A-web01"), "{label}");
        }
    }

    #[test]
    fn a_change_during_the_send_waits_until_the_result_is_written() {
        for (label, change, _) in changes() {
            let rig = rig();
            let card = asking(rig.deliver(&read_frame("S")));
            let (reached, release) = rig.sink.hold_next();
            let sending = {
                let executor = Arc::clone(&rig.executor);
                thread::spawn(move || executor.decide(&card.call_id, Decision::Allow))
            };
            reached.recv_timeout(Duration::from_secs(5)).unwrap();
            let changing = {
                let executor = Arc::clone(&rig.executor);
                thread::spawn(move || change(&executor))
            };
            thread::sleep(Duration::from_millis(100));
            assert!(
                !changing.is_finished(),
                "{label}: the change ran during the send"
            );
            release.send(()).unwrap();
            assert_eq!(sending.join().unwrap(), Handled::Answered(None), "{label}");
            assert_eq!(changing.join().unwrap(), Vec::<String>::new(), "{label}");
            let sent = rig.sink.results();
            assert_eq!(
                (sent.len(), &sent[0]["data"]["lines"][0]),
                (1, &json!("A-web01")),
                "{label}"
            );
        }
    }

    #[test]
    fn a_reconnect_voids_only_its_own_servers_cards() {
        let rig = rig();
        let kept = asking(rig.deliver(&read_frame("S")));
        let stale = asking(rig.deliver(&read_frame("S2")));
        assert_eq!(
            rig.executor.identity_changed("web-02", "deploy", None),
            vec![stale.call_id.clone()]
        );
        assert_eq!(
            rig.executor.identity_changed("web-02", "deploy", Some(2)),
            Vec::<String>::new()
        );
        assert_eq!(
            rig.executor.decide(&stale.call_id, Decision::Allow),
            Handled::Silent(Silent::NotPending)
        );
        assert_eq!(
            rig.executor.decide(&kept.call_id, Decision::Allow),
            Handled::Answered(None)
        );
        rig.host.set("web-02", "NEW-web02");
        let fresh = asking(rig.deliver(&read_frame("S2")));
        assert_eq!(
            rig.executor.decide(&fresh.call_id, Decision::Allow),
            Handled::Answered(None)
        );
        let body = rig.sink.body();
        assert!(
            !body.contains("A-web02") && body.contains("A-web01") && body.contains("NEW-web02"),
            "{body}"
        );
        // Without the lost event, the new generation alone refuses the old card.
        let rig = self::rig();
        let old = asking(rig.deliver(&read_frame("S2")));
        assert_eq!(
            rig.executor.identity_changed("web-02", "deploy", Some(2)),
            vec![old.call_id]
        );
        assert_eq!(rig.sink.kinds(), vec![Some("not_connected".to_owned())]);
    }

    // ------------------------------------------------------------ slice 2 review

    /// Finding 1: a known secret never leaves, however short, in an automatic metadata result or
    /// a card's preview.
    #[test]
    fn short_known_secrets_never_leave() {
        let rig = rig();
        rig.host.data.lock().unwrap().insert(
            "web-01".into(),
            json!({"services": [{"name": "k3y-backup", "state": "active"}, {"name": "nginx"}],
                "k3y": "label", "note": "s3cr3t-value"}),
        );
        let services = frame("S", "arcnix.server.services", json!({}));
        assert_eq!(rig.deliver(&services), Handled::Answered(None));
        let body = rig.sink.body();
        assert!(
            !body.contains("k3y") && !body.contains("s3cr3t-value") && body.contains("nginx"),
            "{body}"
        );
        rig.host.set("web-01", "uses k3y and abc");
        let card = asking(rig.deliver(&read_frame("S")));
        assert_eq!(
            &*card.content,
            r#"{"lines":["uses [redacted:known] and abc"],"version":"v1"}"#
        );
        rig.executor.decide(&card.call_id, Decision::Allow);
        assert!(!rig.sink.body().contains("k3y"));
    }

    /// Finding 2: a repeated or conflicting frame never settles a call that is still live.
    #[test]
    fn a_repeated_frame_never_settles_a_live_call() {
        let rig = rig();
        let call = read_frame("S");
        let card = asking(rig.deliver(&call));
        assert_eq!(rig.deliver(&call), Handled::Silent(Silent::Coalesced));
        let mut malformed = call.clone();
        malformed.as_object_mut().unwrap().remove("turn_id");
        assert_eq!(
            rig.deliver(&malformed),
            Handled::Silent(Silent::Conflicting)
        );
        assert!(rig.sink.results().is_empty());
        assert_eq!(
            rig.executor.decide(&card.call_id, Decision::Allow),
            Handled::Answered(None)
        );
        let sent = rig.sink.results();
        assert_eq!(
            (sent.len(), &sent[0]["data"]["lines"][0]),
            (1, &json!("A-web01"))
        );
        // While the first delivery is still being read.
        let reading = frame("S", DISKS, json!({}));
        let (reached, release) = mpsc::channel();
        let (resume, held) = mpsc::channel();
        *rig.host.hold.lock().unwrap() = Some((reached, held));
        let first = {
            let (executor, sink, reading) = (
                Arc::clone(&rig.executor),
                Arc::clone(&rig.sink),
                reading.clone(),
            );
            sink.pending
                .lock()
                .unwrap()
                .insert(reading["call_id"].as_str().unwrap().to_owned());
            thread::spawn(move || executor.on_call(G, &reading))
        };
        release.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(rig.deliver(&reading), Handled::Silent(Silent::Coalesced));
        resume.send(()).unwrap();
        assert_eq!(first.join().unwrap(), Handled::Answered(None));
        assert_eq!(rig.sink.results().len(), 2);
        assert!(rig.sink.late().is_empty(), "{:?}", rig.sink.late());
    }

    /// Finding 3: a failed write is reported as such, and no later receipt claims success.
    #[test]
    fn a_failed_write_is_not_reported_as_delivered() {
        let rig = rig();
        let call = read_frame("S");
        let card = asking(rig.deliver(&call));
        *rig.sink.fail_next.lock().unwrap() = true;
        assert_eq!(
            rig.executor.decide(&card.call_id, Decision::Allow),
            Handled::Undelivered(None)
        );
        assert!(rig.sink.results().is_empty());
        // The runtime delivers the call again: it is answered `failed`, without the content.
        assert_eq!(rig.deliver(&call), Handled::Replayed(Some(Kind::Failed)));
        let body = rig.sink.body();
        assert!(
            !body.contains("A-web01") && !body.contains("finished"),
            "{body}"
        );
        assert_eq!(rig.sink.kinds(), vec![Some("failed".to_owned())]);
        *rig.sink.fail_next.lock().unwrap() = true;
        assert_eq!(
            rig.deliver(&frame("S", DISKS, json!({}))),
            Handled::Undelivered(None)
        );
        assert_eq!(rig.host.reads(), 2);
    }

    // ------------------------------------------------------------ connections, repeats and
    // cancellation

    #[test]
    fn stale_connections_get_no_answer() {
        let rig = rig();
        assert_eq!(
            rig.executor.on_call(G + 1, &read_frame("S")),
            Handled::Silent(Silent::StaleConnection)
        );
        let card = asking(rig.deliver(&read_frame("S")));
        assert_eq!(
            rig.executor.connection_replaced(G + 1),
            vec![card.call_id.clone()]
        );
        assert_eq!(
            rig.deliver(&read_frame("S")),
            Handled::Silent(Silent::StaleConnection)
        );
        assert!(rig.sink.results().is_empty());
    }

    #[test]
    fn a_repeated_delivery_gets_a_receipt_never_the_content_again() {
        let rig = rig();
        let allowed = read_frame("S");
        let card = asking(rig.deliver(&allowed));
        rig.executor.decide(&card.call_id, Decision::Allow);
        assert_eq!(rig.deliver(&allowed), Handled::Replayed(None));
        let sent = rig.sink.results();
        assert_eq!(sent[1]["data"], json!({"receipt": {"status": "finished"}}));
        assert_eq!(rig.sink.body().matches("A-web01").count(), 1);
        let declined = read_frame("S");
        let card = asking(rig.deliver(&declined));
        rig.executor.decide(&card.call_id, Decision::Decline);
        assert_eq!(
            rig.deliver(&declined),
            Handled::Replayed(Some(Kind::Declined))
        );
        assert_eq!(rig.host.reads(), 2);
    }

    #[test]
    fn a_cancelled_call_sends_nothing() {
        let rig = rig();
        let cancelled = read_frame("S");
        let card = asking(rig.deliver(&cancelled));
        assert!(rig.executor.cancel(&card.call_id));
        assert!(!rig.executor.cancel(&card.call_id));
        assert_eq!(
            rig.executor.decide(&card.call_id, Decision::Allow),
            Handled::Silent(Silent::NotPending)
        );
        assert!(rig.sink.results().is_empty());
        assert_eq!(
            rig.deliver(&cancelled),
            Handled::Replayed(Some(Kind::Cancelled))
        );
        // A cancel after the answer changes nothing.
        let answered = asking(rig.deliver(&read_frame("S")));
        rig.executor.decide(&answered.call_id, Decision::Allow);
        assert!(!rig.executor.cancel(&answered.call_id));
    }

    /// Slice 5 review 3: typed arguments are checked before anything is read. Every refusal is
    /// `invalid_args`, and the server is never asked.
    #[test]
    fn invalid_arguments_are_refused_before_any_read() {
        let rig = rig();
        let cases = [
            ("arcnix.server.processes", json!({"server": "web-02"})),
            ("arcnix.server.service_status", json!({"unit": ""})),
            ("arcnix.server.service_status", json!({"unit": "--all"})),
            ("arcnix.files.list", json!({"path": "relative/dir"})),
            (
                "arcnix.files.read",
                json!({"path": "/f", "start": 9, "end": 8}),
            ),
            (
                "arcnix.files.read",
                json!({"path": "/f", "start": 1, "end": 501}),
            ),
            ("arcnix.server.logs", json!({"lines": 501})),
            ("arcnix.server.logs", json!({"lines": "100"})),
            ("arcnix.terminal.read", json!({"tab": "t-1", "lines": 201})),
            (
                "arcnix.command.draft",
                json!({"command": "ls\nrm -rf ~", "reason": "x"}),
            ),
            (
                "arcnix.command.draft",
                json!({"command": "ls", "reason": "x", "run": true}),
            ),
        ];
        for (tool, args) in &cases {
            assert_eq!(
                rig.deliver(&frame("S", tool, args.clone())),
                Handled::Answered(Some(Kind::InvalidArgs)),
                "{tool} {args}"
            );
        }
        assert_eq!(rig.host.reads(), 0);
        assert_eq!(
            rig.sink.kinds(),
            vec![Some("invalid_args".to_owned()); cases.len()]
        );
    }

    /// A terminal read names one of its own server's tabs: another server's tab is refused before
    /// the read, and so is any tab while the host lists none.
    #[test]
    fn a_terminal_tab_must_belong_to_the_calls_server() {
        let rig = rig();
        let terminal =
            |session: &str, tab: &str| frame(session, "arcnix.terminal.read", json!({"tab": tab}));
        assert_eq!(
            rig.deliver(&terminal("S", "tab-1")),
            Handled::Answered(Some(Kind::InvalidArgs)),
            "no tabs listed"
        );
        rig.host.tabs.lock().unwrap().extend([
            ("web-01".to_owned(), vec!["tab-1".to_owned()]),
            ("web-02".to_owned(), vec!["tab-2".to_owned()]),
        ]);
        assert_eq!(
            rig.deliver(&terminal("S", "tab-2")),
            Handled::Answered(Some(Kind::InvalidArgs)),
            "web-02's tab from web-01's session"
        );
        assert_eq!(rig.host.reads(), 0);
        let card = asking(rig.deliver(&terminal("S", "tab-1")));
        assert_eq!(card.server, "web-01");
        assert_eq!(rig.host.reads(), 1);
    }

    /// Results are held to their limits after redaction: the lines asked for, newest kept for
    /// logs; a result of the wrong shape fails, and metadata over the result limit is refused.
    #[test]
    fn results_are_held_to_their_limits() {
        let rig = rig();
        let many: Vec<String> = (0..600).map(|n| format!("line {n} k3y")).collect();
        rig.host
            .data
            .lock()
            .unwrap()
            .insert("web-01".into(), json!({"lines": many}));
        let card = asking(rig.deliver(&frame("S", "arcnix.server.logs", json!({}))));
        let content: Value = serde_json::from_str(&card.content).unwrap();
        let lines = content["lines"].as_array().unwrap();
        assert_eq!(lines.len() as u64, args::LOG_LINES_DEFAULT);
        assert_eq!(lines[0], json!("line 500 [redacted:known]"));
        assert_eq!(content["omitted_lines"], json!(500));

        rig.host
            .data
            .lock()
            .unwrap()
            .insert("web-01".into(), json!({"text": "not lines"}));
        assert_eq!(
            rig.deliver(&frame("S", "arcnix.server.logs", json!({}))),
            Handled::Answered(Some(Kind::Failed))
        );
        rig.host.data.lock().unwrap().insert(
            "web-01".into(),
            json!({"processes": vec!["x".repeat(100); 1_000]}),
        );
        assert_eq!(
            rig.deliver(&frame("S", "arcnix.server.processes", json!({}))),
            Handled::Answered(Some(Kind::TooLarge))
        );
        let status = json!({"active_state": "failed", "description": "free text"});
        rig.host
            .data
            .lock()
            .unwrap()
            .insert("web-01".into(), status);
        assert_eq!(
            rig.deliver(&frame(
                "S",
                "arcnix.server.service_status",
                json!({"unit": "nginx.service"})
            )),
            Handled::Answered(Some(Kind::Failed))
        );
    }

    fn in_turn(turn: &str, mut frame: Value) -> Value {
        frame["turn_id"] = json!(turn);
        frame
    }

    /// A turn makes at most 24 host tool calls: later ones are refused unread. Another turn has
    /// its own count, and an ended turn's count is forgotten.
    #[test]
    fn a_turn_makes_at_most_its_calls() {
        let rig = rig();
        let call = |turn: &str| in_turn(turn, frame("S", DISKS, json!({})));
        for _ in 0..TURN_MAX_CALLS {
            assert_eq!(rig.deliver(&call("T")), Handled::Answered(None));
        }
        assert_eq!(
            rig.deliver(&call("T")),
            Handled::Answered(Some(Kind::LimitReached))
        );
        assert_eq!(rig.host.reads(), TURN_MAX_CALLS as usize);
        assert_eq!(rig.deliver(&call("T2")), Handled::Answered(None));
        rig.executor.turn_ended("S", "T");
        assert_eq!(rig.deliver(&call("T")), Handled::Answered(None));
    }

    /// A turn receives at most 512 KiB of results. A result that would go past it is refused, no
    /// card asks for one that cannot be sent, and of two cards that each fit alone only the first
    /// allowed is sent.
    #[test]
    fn a_turn_receives_at_most_its_result_bytes() {
        let rig = rig();
        let line = "x".repeat(60_000);
        rig.host
            .data
            .lock()
            .unwrap()
            .insert("web-01".into(), json!({"lines": [line], "version": "v1"}));
        let size = canonical(&json!({"lines": [line], "version": "v1"})).len();
        let fit = TURN_MAX_RESULT_BYTES / size;
        assert_eq!(fit, 8);
        for _ in 0..fit - 2 {
            assert_eq!(
                rig.deliver(&in_turn("T", frame("S", DISKS, json!({})))),
                Handled::Answered(None)
            );
        }
        let first = asking(rig.deliver(&in_turn("T", read_frame("S"))));
        let second = asking(rig.deliver(&in_turn("T", read_frame("S"))));
        assert_eq!(
            rig.executor.decide(&first.call_id, Decision::Allow),
            Handled::Answered(None)
        );
        assert_eq!(
            rig.deliver(&in_turn("T", frame("S", DISKS, json!({})))),
            Handled::Answered(None)
        );
        assert_eq!(
            rig.executor.decide(&second.call_id, Decision::Allow),
            Handled::Answered(Some(Kind::LimitReached)),
            "both would not fit"
        );
        assert_eq!(
            rig.deliver(&in_turn("T", read_frame("S"))),
            Handled::Answered(Some(Kind::LimitReached)),
            "no card for what cannot be sent"
        );
        assert_eq!(
            rig.deliver(&in_turn("T", frame("S", DISKS, json!({})))),
            Handled::Answered(Some(Kind::LimitReached))
        );
        let sent: usize = rig
            .sink
            .results()
            .iter()
            .filter_map(|result| result.get("data"))
            .map(|data| canonical(data).len())
            .sum();
        assert!(sent <= TURN_MAX_RESULT_BYTES);
        assert_eq!(sent, fit * size);
    }

    /// A command draft reads nothing and runs nothing: it is answered at once with a receipt and
    /// shown. A repeated delivery gets the receipt again, not a second draft.
    #[test]
    fn a_command_draft_is_shown_and_answered_at_once() {
        let rig = rig();
        let draft = frame(
            "S",
            "arcnix.command.draft",
            json!({"command": "systemctl status nginx", "reason": "To see why it stopped."}),
        );
        let Handled::Drafted(shown) = rig.deliver(&draft) else {
            panic!("a draft")
        };
        assert_eq!(
            (
                shown.session_id.as_str(),
                shown.command.as_str(),
                shown.reason.as_str()
            ),
            ("S", "systemctl status nginx", "To see why it stopped.")
        );
        assert_eq!(shown.turn_id, draft["turn_id"].as_str().unwrap());
        assert_eq!(rig.host.reads(), 0);
        assert_eq!(rig.sink.results().len(), 1);
        assert_eq!(rig.sink.results()[0]["data"], draft_receipt());
        assert_eq!(rig.deliver(&draft), Handled::Replayed(None));
        assert_eq!(rig.host.reads(), 0);
    }
}
