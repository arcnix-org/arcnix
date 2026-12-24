//! Fault injection around the step that sends a command. The simulated server counts what it really
//! executed, and every test compares that count with what the journal and the model were told.
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::thread;

use super::super::super::journal::Fault;
use super::*;

const G: u64 = 1;
const COMMAND: &str = "systemctl restart marker-command";
const REASON: &str = "marker-reason";
const OUTPUT: &str = "marker-output";
const ADDRESS: &str = "web-01.example.net:22";
const SECRET: &str = "marker-password";

/// What the simulated server does with the command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
    /// Runs it and reports exit code 3.
    Finishes,
    /// The connection ends before the server was ready.
    LostBefore,
    /// The connection ends after the command was sent, and it did not run.
    LostSent,
    /// It ran, and the connection ends before its end was reported.
    LostRan,
    /// It ran, and the reader fails badly.
    Panics,
    /// It ran, and the host wrongly says it never sent it.
    Denies,
    /// The host claims an end for a command it never took.
    Invents,
    /// The host asks for the command a second time.
    AsksTwice,
}

type Hook = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Server {
    does: Mutex<Option<Does>>,
    password: Option<&'static str>,
    /// What it answers about its account, when that is not an ordinary one.
    account: Mutex<Option<Result<Value, String>>>,
    /// What each run said about the server, the privilege and the timeout.
    asked: Mutex<Vec<(Identity, bool, Duration)>>,
    executed: Mutex<Vec<String>>,
    /// Called when the server is ready, just before the command is taken.
    ready: Mutex<Option<Hook>>,
    /// Called just after the command was taken.
    sent: Mutex<Option<Hook>>,
}
impl Server {
    fn count(&self) -> usize {
        self.executed.lock().unwrap().len()
    }
}
fn call(hook: &Mutex<Option<Hook>>) {
    let hook = hook.lock().unwrap().take();
    if let Some(hook) = hook {
        hook();
    }
}
impl ToolHost for Server {
    /// Only the account is ever read, before the card.
    fn fetch(&self, read: &Fetch<'_>) -> Result<Value, String> {
        assert!(matches!(read.args, Args::Run { .. }));
        let account = self.account.lock().unwrap().clone();
        account.unwrap_or_else(|| Ok(json!({"euid": 1000})))
    }
    fn known_secrets(&self, _: &Identity, _: Option<u64>) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn current_secrets(&self, _: &Identity) -> Option<Vec<String>> {
        None
    }
    fn run(&self, run: &Run<'_>) -> (RunEnd, Output) {
        let does = self.does.lock().unwrap().unwrap_or(Does::Finishes);
        let asked = (run.identity().clone(), run.administrator(), run.timeout());
        self.asked.lock().unwrap().push(asked);
        let mut output = Output::default();
        if run.administrator() && self.password.is_some() && run.password() != self.password {
            let rejected = run.password().is_some();
            return (RunEnd::Password { rejected }, output);
        }
        call(&self.ready);
        let finish = Finish {
            exit_code: 3,
            duration_ms: 5,
            stdout_bytes: OUTPUT.len() as u64,
            stderr_bytes: 0,
            complete: true,
        };
        match does {
            Does::LostBefore => return (RunEnd::Refused(Kind::NotConnected), output),
            Does::Invents => return (RunEnd::Finished(finish), output),
            _ => {}
        }
        let command = match run.submit() {
            Ok(command) => command.into_line().unwrap(),
            Err(kind) => return (RunEnd::Refused(kind), output),
        };
        if does == Does::AsksTwice {
            assert_eq!(run.submit().unwrap_err(), Kind::NotApproved);
        }
        call(&self.sent);
        if does == Does::LostSent {
            return (RunEnd::Unknown(Doubt::NoReport), output);
        }
        self.executed.lock().unwrap().push(command);
        run.started();
        output.stdout(OUTPUT.as_bytes());
        match does {
            Does::LostRan => (RunEnd::Unknown(Doubt::NoReport), output),
            Does::Denies => (RunEnd::Refused(Kind::NotRun), output),
            Does::Panics => panic!("test: the reader failed"),
            _ => (RunEnd::Finished(finish), output),
        }
    }
}

#[derive(Default)]
struct Sent(Mutex<Vec<Value>>);
impl ResultSink for Sent {
    fn write_result(&self, _: u64, params: Value) -> Result<(), String> {
        self.0.lock().unwrap().push(params);
        Ok(())
    }
}
impl Sent {
    fn last(&self) -> Value {
        self.0.lock().unwrap().last().cloned().unwrap_or_default()
    }
    fn kind(&self) -> String {
        let last = self.last();
        last["error"]["kind"].as_str().unwrap_or("ok").to_owned()
    }
    fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

struct Rig {
    executor: Arc<Executor<Server, Sent>>,
    server: Arc<Server>,
    sent: Arc<Sent>,
    journal: Arc<Mutex<Journal>>,
    allowed: Arc<Mutex<Result<String, Kind>>>,
    dir: Arc<tempfile::TempDir>,
}

fn session() -> SessionState {
    let class = |name: &str, class| (name.to_owned(), class);
    SessionState {
        identity: Identity {
            server: "web-01".into(),
            account: "deploy".into(),
            ssh_generation: Some(1),
            authenticated: Some(super::super::super::servers::Identity::from_digest("id-1")),
        },
        registration: Some(Registration {
            generation: G,
            version: 3,
        }),
        tools: BTreeMap::from([class("arcnix.server.run", ToolClass::Change)]),
    }
}

fn open(dir: &Path) -> Arc<Mutex<Journal>> {
    Arc::new(Mutex::new(Journal::open(dir, seconds_now()).unwrap()))
}

fn rig_on(dir: Arc<tempfile::TempDir>, journal: Arc<Mutex<Journal>>, server: Server) -> Rig {
    let context = Context {
        generation: G,
        retired: false,
        revision: 1,
        recipient: "provider-a".into(),
        sessions: HashMap::from([("S".to_owned(), session())]),
    };
    let (server, sent) = (Arc::new(server), Arc::new(Sent::default()));
    let executor = Executor::new(context, Arc::clone(&server), Arc::clone(&sent));
    let allowed = Arc::new(Mutex::new(Ok(ADDRESS.to_owned())));
    let answer = Arc::clone(&allowed);
    executor.enable_commands(Commands {
        journal: Arc::clone(&journal),
        authority: Box::new(move |_| answer.lock().unwrap().clone()),
    });
    Rig {
        executor: Arc::new(executor),
        server,
        sent,
        journal,
        allowed,
        dir,
    }
}
fn rig_with(server: Server) -> Rig {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let journal = open(dir.path());
    rig_on(dir, journal, server)
}
fn rig() -> Rig {
    rig_with(Server::default())
}

fn frame_with(n: u32, args: Value) -> Value {
    json!({
        "call_id": format!("call-{n}"), "session_id": "S", "turn_id": format!("T-{n}"),
        "tool_call_id": format!("tc-{n}"), "name": "arcnix.server.run",
        "args_digest": args_digest(&args), "args": args,
        "tools_version": 3, "confirm_required": true, "timeout_ms": 180_000,
    })
}
fn frame(n: u32) -> Value {
    frame_with(n, json!({"command": COMMAND, "reason": REASON}))
}

impl Rig {
    fn deliver(&self, frame: &Value) -> Handled {
        self.executor.on_call(G, frame)
    }
    fn card(&self, n: u32) -> RunCard {
        shown(self.deliver(&frame(n)))
    }
    fn approve(&self, card: &RunCard) -> Approved {
        self.executor.approve_run(approval(card), Instant::now())
    }
    /// Approves the card and runs it to its end.
    fn run(&self, card: &RunCard) -> (Handled, RunEnd, Output) {
        self.executor.run(&ticket(self.approve(card)), &|| {})
    }
    fn state(&self, n: u32) -> Option<Journaled> {
        let call = Call::parse(&frame(n)).unwrap();
        self.journal
            .lock()
            .unwrap()
            .occurrence(&occurrence_digest(&call))
    }
    /// What a new process would find now, read from a copy of the file.
    fn state_after_a_crash(&self, n: u32) -> Option<Journaled> {
        crashed(self.dir.path(), n)
    }
    /// The next process on the same data.
    fn restart(self) -> Rig {
        let Self { dir, journal, .. } = self;
        drop(journal);
        let journal = open(dir.path());
        rig_on(dir, journal, Server::default())
    }
}
fn crashed(dir: &Path, n: u32) -> Option<Journaled> {
    let copy = tempfile::tempdir().unwrap();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), copy.path().join(entry.file_name())).unwrap();
    }
    let call = Call::parse(&frame(n)).unwrap();
    let journal = Journal::open(copy.path(), seconds_now()).unwrap();
    journal.occurrence(&occurrence_digest(&call))
}
fn shown(handled: Handled) -> RunCard {
    match handled {
        Handled::AskingRun(card) => *card,
        other => panic!("expected a command card, got {other:?}"),
    }
}
fn approval(card: &RunCard) -> Approval {
    Approval {
        call_id: card.call_id.clone(),
        digest: card.digest.clone(),

        password: None,
    }
}
fn ticket(approved: Approved) -> RunTicket {
    match approved {
        Approved::Run(ticket) => *ticket,
        other => panic!("expected an approval, got {other:?}"),
    }
}
fn finished(state: Option<Journaled>) -> bool {
    matches!(state, Some(Journaled::Finished(finish)) if finish.exit_code == 3)
}

// ---------------------------------------------------------------- one approval, one execution

#[test]
fn an_approved_command_runs_once_and_only_its_receipt_is_sent() {
    let rig = rig();
    let card = rig.card(1);
    assert_eq!(
        (&card.work, card.administrator),
        (&Work::Command(COMMAND.into()), false)
    );
    assert_eq!(
        (card.server.as_str(), card.account.as_str()),
        ("web-01", "deploy")
    );
    assert_eq!((rig.server.count(), rig.sent.count()), (0, 0), "asked only");
    assert_eq!(rig.state(1), Some(Journaled::Prepared));

    let (handled, end, output) = rig.run(&card);
    assert_eq!(handled, Handled::Answered(None));
    assert!(matches!(end, RunEnd::Finished(finish) if finish.exit_code == 3));
    assert_eq!(output.text().0, OUTPUT);
    assert_eq!(*rig.server.executed.lock().unwrap(), [COMMAND]);
    assert!(finished(rig.state(1)));
    let data = rig.sent.last()["data"].clone();
    assert_eq!(
        (data["status"].as_str(), data["exit_code"].as_i64()),
        (Some("finished"), Some(3))
    );
    assert!(!rig.sent.last().to_string().contains(OUTPUT));

    // The approval is used up, and a repeated delivery gets the same receipt.
    assert_eq!(
        rig.approve(&card),
        Approved::Done(Handled::Silent(Silent::NotPending))
    );
    assert_eq!(rig.deliver(&frame(1)), Handled::Replayed(None));
    assert_eq!(rig.sent.last()["data"], data);
    // Another call_id for the same call is refused.
    let mut again = frame(1);
    again["call_id"] = json!("call-other");
    assert_eq!(
        rig.deliver(&again),
        Handled::Answered(Some(Kind::NotApproved))
    );
    // After a restart the journal answers it.
    assert_eq!(rig.server.count(), 1);
    let rig = rig.restart();
    assert_eq!(rig.deliver(&frame(1)), Handled::Answered(None));
    assert_eq!(rig.sent.last()["data"], data);
    assert_eq!(rig.server.count(), 0);
}

#[test]
fn many_approvals_at_once_run_it_once() {
    let rig = rig();
    let card = rig.card(1);
    let runs = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                if let Approved::Run(ticket) = rig.approve(&card) {
                    rig.executor.run(&ticket, &|| {});
                    runs.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });
    assert_eq!((runs.into_inner(), rig.server.count()), (1, 1));
}

/// A ticket run twice, and a host that asks for the command twice, still execute it once.
#[test]
fn one_approval_hands_the_command_out_once() {
    let rig = rig();
    *rig.server.does.lock().unwrap() = Some(Does::AsksTwice);
    let ticket = ticket(rig.approve(&rig.card(1)));
    rig.executor.run(&ticket, &|| {});
    let (handled, ..) = rig.executor.run(&ticket, &|| {});
    assert_eq!(handled, Handled::Silent(Silent::Late));
    assert_eq!((rig.server.count(), rig.sent.count()), (1, 1));
}

// ---------------------------------------------------------------- without an approval, nothing

/// Every way a card can end without an approval runs nothing and says so in the journal.
#[test]
fn a_card_that_is_not_approved_launches_nothing() {
    type End = fn(&Rig, &RunCard);
    let ends: [(&str, End, &str); 6] = [
        (
            "declined",
            |rig, card| drop(rig.executor.decide(&card.call_id, Decision::Decline)),
            "declined",
        ),
        (
            "expired",
            |rig, card| {
                drop(
                    rig.executor
                        .expire_due(card.expires + Duration::from_secs(1)),
                )
            },
            "expired",
        ),
        (
            "cancelled",
            |rig, card| assert!(rig.executor.cancel(&card.call_id)),
            "ok",
        ),
        (
            "turn ended",
            |rig, card| {
                assert_eq!(
                    rig.executor.turn_ended("S", &card.turn_id),
                    std::slice::from_ref(&card.call_id)
                )
            },
            "ok",
        ),
        ("retired", |rig, _| drop(rig.executor.retire()), "ok"),
        (
            "disconnected",
            |rig, _| drop(rig.executor.identity_changed("web-01", "deploy", None)),
            "not_connected",
        ),
    ];
    for (name, end, told) in ends {
        let rig = rig();
        let card = rig.card(1);
        end(&rig, &card);
        assert_eq!(
            rig.approve(&card),
            Approved::Done(Handled::Silent(Silent::NotPending)),
            "{name}"
        );
        assert_eq!(rig.sent.kind(), told, "{name}");
        assert_eq!(rig.state(1), Some(Journaled::Cancelled), "{name}");
        assert_eq!(rig.server.count(), 0, "{name}");
    }
}

/// Allow on a consent card, a card approved too late, and one whose digest is not the card's.
#[test]
fn only_the_cards_own_approval_counts() {
    let rig = rig();
    let card = rig.card(1);
    let allowed = rig.executor.decide(&card.call_id, Decision::Allow);
    assert_eq!(allowed, Handled::Silent(Silent::NotPending));
    let mut wrong = approval(&card);
    wrong.digest = digest("another card");
    let again = rig.executor.approve_run(wrong, Instant::now());
    assert_eq!(
        again,
        Approved::Done(Handled::AskingRun(Box::new(card.clone())))
    );
    let late = card.expires + Duration::from_secs(1);
    let late = rig.executor.approve_run(approval(&card), late);
    assert_eq!(late, Approved::Done(Handled::Answered(Some(Kind::Expired))));
    assert_eq!(rig.server.count(), 0);
}

/// Whatever the runtime says it asked, a call without the person's approval here opens no card or
/// only a card.
#[test]
fn the_runtimes_word_is_no_approval() {
    let rig = rig();
    let mut skipped = frame(1);
    skipped["confirm_required"] = json!(false);
    assert_eq!(
        rig.deliver(&skipped),
        Handled::Answered(Some(Kind::NotApproved))
    );
    assert_eq!(rig.state(1), None);
    // The person allowed the runtime to repeat a call: it still asks here.
    let call = Call::parse(&frame(2)).unwrap();
    rig.executor.allow_rerun(Rerun {
        generation: G,
        session_id: call.session_id,
        turn_id: call.turn_id,
        tool_call_id: call.tool_call_id,
        tool: call.name,
        args_digest: call.args_digest,
    });
    let mut repeated = frame(2);
    repeated["confirm_required"] = json!(false);
    shown(rig.deliver(&repeated));
    assert_eq!(rig.server.count(), 0);
}

/// The card says whether the account is root by its effective user id, not its name, and that it is
/// not known when the server did not say. The account's name and the administrator flag are as they
/// were in every case.
#[test]
fn a_card_says_what_the_account_is() {
    for (account, privilege) in [
        (Ok(json!({"euid": 0})), Privilege::Root),
        (Ok(json!({"euid": 1000})), Privilege::Account),
        (Ok(json!({"euid": null})), Privilege::Unknown),
        (Ok(json!({})), Privilege::Unknown),
        (Ok(json!({"euid": "0"})), Privilege::Unknown),
        (
            Err("the server did not answer".to_owned()),
            Privilege::Unknown,
        ),
    ] {
        let rig = rig();
        *rig.server.account.lock().unwrap() = Some(account.clone());
        let card = rig.card(1);
        assert_eq!(card.privilege, privilege, "{account:?}");
        assert_eq!(
            (card.account.as_str(), card.administrator),
            ("deploy", false)
        );
        assert_eq!(card.address, ADDRESS);
        assert_eq!((rig.server.count(), rig.sent.count()), (0, 0), "asked only");
        rig.run(&card);
        assert_eq!(
            rig.server.count(),
            1,
            "{account:?}: a warning does not block"
        );
    }
    // Where no commands run there is no card at all, even if the tool was registered.
    use super::super::super::local_runs::{NO_ADMINISTRATOR, NO_COMMANDS};
    for (none, kind) in [
        (super::super::super::server_reads::NO_SHELL, Kind::NoShell),
        (NO_ADMINISTRATOR, Kind::NoAdministrator),
        (NO_COMMANDS, Kind::NotPermitted),
    ] {
        let rig = rig();
        *rig.server.account.lock().unwrap() = Some(Err(none.into()));
        let refused = Handled::Answered(Some(kind));
        assert_eq!(rig.deliver(&frame(1)), refused);
        assert_eq!(rig.state(1), None);
    }
}

/// While the account is read there is no card and nothing in the journal, and whatever ends the
/// call meanwhile ends it for good: an answer that comes later opens nothing.
#[test]
fn nothing_opens_when_the_call_ended_while_its_account_was_read() {
    type End = fn(&Rig);
    let ends: [(&str, End); 5] = [
        ("cancelled", |rig| assert!(rig.executor.cancel("call-1"))),
        ("reconnected", |rig| {
            let id = super::super::super::servers::Identity::from_digest("id-1");
            rig.executor
                .identity_changed("web-01", "deploy", Some((2, id)));
        }),
        ("changed, saved only", |rig| {
            *rig.allowed.lock().unwrap() = Err(Kind::IdentityChanged);
        }),
        ("retired", |rig| drop(rig.executor.retire())),
        ("out of time", |rig| {
            let late = Instant::now() + READ_METADATA;
            assert_eq!(rig.executor.expire_due(late), ["call-1"]);
        }),
    ];
    for (name, end) in ends {
        let rig = rig();
        let now = Instant::now();
        let Admitted::Read(ticket) = rig.executor.admit(G, &frame(1), now, now) else {
            panic!("the account is read first");
        };
        assert_eq!(rig.state(1), None, "{name}");
        end(&rig);
        let read = Ok(json!({"euid": 1000}));
        let handled = rig.executor.complete(&ticket, read, Instant::now());
        assert!(!matches!(handled, Handled::AskingRun(_)), "{name}");
        assert_eq!((rig.state(1), rig.server.count()), (None, 0), "{name}");
    }
}

/// The longest command leaves the least time. Reading its account may use some of what the person
/// has to decide, and never more than leaves [`RUN_DECISION`].
#[test]
fn reading_the_account_leaves_time_to_decide() {
    let args = json!({"command": COMMAND, "reason": REASON, "timeout_secs": 120});
    for (after, opens) in [(10, true), (14, false)] {
        let rig = rig();
        let now = Instant::now();
        let Admitted::Read(ticket) = rig
            .executor
            .admit(G, &frame_with(1, args.clone()), now, now)
        else {
            panic!("the account is read first");
        };
        let then = now + Duration::from_secs(after);
        let handled = rig
            .executor
            .complete(&ticket, Ok(json!({"euid": 1000})), then);
        if opens {
            assert!(shown(handled).expires >= then + RUN_DECISION);
        } else {
            assert_eq!(handled, Handled::Answered(Some(Kind::InsufficientTime)));
        }
    }
}

#[test]
fn every_part_of_the_command_is_in_the_digest() {
    let rig = rig();
    let mut digests = HashSet::from([rig.card(1).digest]);
    let base = json!({"command": COMMAND, "reason": REASON});
    for (n, field, value) in [
        (2, "command", json!("systemctl restart other")),
        (3, "administrator", json!(true)),
        (4, "timeout_secs", json!(31)),
    ] {
        let mut args = base.clone();
        args[field] = value;
        assert!(digests.insert(shown(rig.deliver(&frame_with(n, args))).digest));
    }
    // The same call bound to anything else.
    let change: [fn(&mut SessionState); 4] = [
        |s| s.identity.ssh_generation = Some(2),
        |s| s.identity.account = "root".into(),
        |s| {
            s.identity.authenticated =
                Some(super::super::super::servers::Identity::from_digest("id-2"))
        },
        |s| s.identity.server = "web-02".into(),
    ];
    for change in change {
        let rig = self::rig();
        let mut state = session();
        change(&mut state);
        rig.executor.session_changed("S", Some(state));
        assert!(digests.insert(rig.card(1).digest));
    }
}

// ---------------------------------------------------------------- the step that sends

/// Each change after the approval, up to the moment the server is ready, sends nothing.
#[test]
fn a_change_after_the_approval_sends_nothing() {
    type Change = fn(&Executor<Server, Sent>, &Mutex<Result<String, Kind>>, &Mutex<Journal>);
    fn session_with(executor: &Executor<Server, Sent>, change: impl FnOnce(&mut SessionState)) {
        let mut state = session();
        change(&mut state);
        executor.session_changed("S", Some(state));
    }
    let changes: [(&str, Change, &str); 14] = [
        (
            "disconnected",
            |e, _, _| drop(e.identity_changed("web-01", "deploy", None)),
            "not_connected",
        ),
        (
            "reconnected",
            |e, _, _| {
                let id = super::super::super::servers::Identity::from_digest("id-1");
                e.identity_changed("web-01", "deploy", Some((2, id)));
            },
            "not_connected",
        ),
        (
            "another host key",
            |e, _, _| {
                let id = super::super::super::servers::Identity::from_digest("id-2");
                e.identity_changed("web-01", "deploy", Some((1, id)));
            },
            "not_connected",
        ),
        (
            "another account",
            |e, _, _| session_with(e, |s| s.identity.account = "root".into()),
            "identity_changed",
        ),
        (
            "tool revoked",
            |e, _, _| session_with(e, |s| s.tools.clear()),
            "not_permitted",
        ),
        (
            "registered again",
            |e, _, _| {
                session_with(e, |s| {
                    s.registration = Some(Registration {
                        generation: G,
                        version: 4,
                    });
                })
            },
            "stale_registration",
        ),
        (
            "session gone",
            |e, _, _| drop(e.session_changed("S", None)),
            "stale_registration",
        ),
        (
            "settings",
            |e, _, _| drop(e.settings_changed(2, "provider-a")),
            "config_changed",
        ),
        (
            "provider",
            |e, _, _| drop(e.settings_changed(1, "provider-b")),
            "recipient_changed",
        ),
        (
            "another identity, saved only",
            |_, a, _| *a.lock().unwrap() = Err(Kind::IdentityChanged),
            "identity_changed",
        ),
        (
            "another address, saved only",
            |_, a, _| *a.lock().unwrap() = Ok("web-02.example.net:22".into()),
            "identity_changed",
        ),
        (
            "cancelled by the runtime",
            |e, _, _| assert!(e.cancel("call-1")),
            "ok",
        ),
        (
            "stopped by the person",
            |e, _, _| assert!(e.stop_run("call-1")),
            "cancelled",
        ),
        ("runtime retired", |e, _, _| drop(e.retire()), "ok"),
    ];
    for (name, change, told) in changes {
        let rig = rig();
        let card = rig.card(1);
        let (executor, allowed, journal) = (
            Arc::clone(&rig.executor),
            Arc::clone(&rig.allowed),
            Arc::clone(&rig.journal),
        );
        *rig.server.ready.lock().unwrap() =
            Some(Box::new(move || change(&executor, &allowed, &journal)));
        let (_, end, _) = rig.run(&card);
        assert!(matches!(end, RunEnd::Refused(_)), "{name}: {end:?}");
        assert_eq!(rig.server.count(), 0, "{name}");
        assert_eq!(rig.sent.kind(), told, "{name}");
        assert!(rig.sent.count() <= 1, "{name}: answered once");
        assert_eq!(rig.state(1), Some(Journaled::Cancelled), "{name}");
        // Nothing is left to approve or to warn about.
        assert_eq!(
            rig.approve(&card),
            Approved::Done(Handled::Silent(Silent::NotPending)),
            "{name}"
        );
    }
}

/// The step checks what the approval was bound to by itself, also when nothing ended the command as
/// the change arrived.
#[test]
fn the_step_that_sends_checks_the_binding_itself() {
    type Change = fn(&mut Context);
    fn state(context: &mut Context) -> &mut SessionState {
        context.sessions.get_mut("S").unwrap()
    }
    let changes: [(&str, Change, Kind); 7] = [
        ("settings", |c| c.revision += 1, Kind::ConfigChanged),
        (
            "provider",
            |c| c.recipient = "b".into(),
            Kind::RecipientChanged,
        ),
        ("retired", |c| c.retired = true, Kind::StaleRegistration),
        (
            "session gone",
            |c| c.sessions.clear(),
            Kind::StaleRegistration,
        ),
        (
            "tool revoked",
            |c| state(c).tools.clear(),
            Kind::NotPermitted,
        ),
        (
            "account",
            |c| state(c).identity.account = "root".into(),
            Kind::IdentityChanged,
        ),
        (
            "reconnected",
            |c| state(c).identity.ssh_generation = Some(2),
            Kind::NotConnected,
        ),
    ];
    for (name, change, kind) in changes {
        let rig = rig();
        let card = rig.card(1);
        let executor = Arc::clone(&rig.executor);
        *rig.server.ready.lock().unwrap() =
            Some(Box::new(move || change(&mut executor.lock().context)));
        let (_, end, _) = rig.run(&card);
        assert_eq!(end, RunEnd::Refused(kind), "{name}");
        assert_eq!(rig.server.count(), 0, "{name}");
        assert_eq!(rig.state(1), Some(Journaled::Cancelled), "{name}");
    }
}

/// The journal cannot record that a command may be sent: it is not sent.
#[test]
fn without_a_durable_record_nothing_is_sent() {
    for fault in [Fault::Write, Fault::Torn, Fault::Sync, Fault::Stuck] {
        let rig = rig();
        let card = rig.card(1);
        rig.journal
            .lock()
            .unwrap()
            .fail_when(move |state| (state == Journaled::Dispatching).then_some(fault));
        rig.run(&card);
        assert_eq!(
            (rig.server.count(), rig.sent.kind().as_str()),
            (0, "not_run"),
            "{fault:?}"
        );
    }
    for state in [Journaled::Prepared, Journaled::Approved] {
        let rig = rig();
        rig.journal
            .lock()
            .unwrap()
            .fail_when(move |to| (to == state).then_some(Fault::Sync));
        let handled = rig.deliver(&frame(1));
        if state == Journaled::Prepared {
            assert_eq!(
                handled,
                Handled::Answered(Some(Kind::NotRun)),
                "no card opens"
            );
        } else {
            let done = rig.approve(&shown(handled));
            assert_eq!(done, Approved::Done(Handled::Answered(Some(Kind::NotRun))));
        }
        assert_eq!(rig.server.count(), 0);
    }
}

/// The process ends at each side of the step: before it, the command was not sent; after it, it is
/// unknown, whether or not it ran.
#[test]
fn a_crash_around_the_step_is_told_apart() {
    let rig = rig();
    let card = rig.card(1);
    let found = Arc::new(Mutex::new(Vec::new()));
    let note = |found: &Arc<Mutex<Vec<_>>>| -> Hook {
        let (found, dir) = (Arc::clone(found), Arc::clone(&rig.dir));
        Box::new(move || found.lock().unwrap().push(crashed(dir.path(), 1)))
    };
    *rig.server.ready.lock().unwrap() = Some(note(&found));
    *rig.server.sent.lock().unwrap() = Some(note(&found));
    assert_eq!(rig.state_after_a_crash(1), Some(Journaled::Cancelled));
    rig.run(&card);
    assert_eq!(
        *found.lock().unwrap(),
        [Some(Journaled::Cancelled), Some(Journaled::Unknown)]
    );
    assert!(finished(rig.state_after_a_crash(1)));
}

// ---------------------------------------------------------------- after it was sent

/// Whatever goes wrong once the command was handed out, the model and the journal are told the
/// outcome is unknown, it is not sent again, and the next request for the same command warns and
/// needs a decision of its own.
#[test]
fn an_unconfirmed_end_is_unknown_and_never_repeated() {
    for (does, ran) in [
        (Does::LostSent, 0),
        (Does::LostRan, 1),
        (Does::Denies, 1),
        (Does::Panics, 1),
    ] {
        let rig = rig();
        *rig.server.does.lock().unwrap() = Some(does);
        let (_, end, _) = rig.run(&rig.card(1));
        assert_eq!(end, RunEnd::Unknown(Doubt::NoReport), "{does:?}");
        assert_eq!(
            (rig.sent.kind().as_str(), rig.server.count()),
            ("outcome_unknown", ran)
        );
        assert_eq!(rig.state(1), Some(Journaled::Unknown));
        assert_eq!(
            rig.deliver(&frame(1)),
            Handled::Replayed(Some(Kind::OutcomeUnknown))
        );
        assert_eq!(rig.server.count(), ran, "{does:?}: nothing was sent again");

        // After a restart, and in another turn: the same command warns.
        let rig = rig.restart();
        assert_eq!(
            rig.deliver(&frame(1)),
            Handled::Answered(Some(Kind::OutcomeUnknown))
        );
        let card = rig.card(2);
        assert_eq!(card.unresolved.len(), 1, "{does:?}");
        let unchecked = rig.approve(&card);
        assert_eq!(
            unchecked,
            Approved::Done(Handled::AskingRun(Box::new(card.clone())))
        );
        assert_eq!(rig.server.count(), 0, "not while it warns");

        // Checking the earlier one approves nothing: the card asks again, as another card.
        assert!(rig.executor.check_runs(&[card.unresolved[0].op.clone()]));
        assert_eq!(rig.state(1), Some(Journaled::Checked));
        let changed = rig.executor.refresh_runs();
        let [now] = changed.as_slice() else {
            panic!("the card changed")
        };
        assert!(now.unresolved.is_empty() && now.digest != card.digest);
        assert_eq!(
            rig.approve(&card),
            Approved::Done(Handled::AskingRun(Box::new(now.clone()))),
            "the card with the warning cannot be approved any more"
        );
        assert_eq!(
            (rig.server.count(), rig.state(2)),
            (0, Some(Journaled::Prepared))
        );
        rig.run(now);
        assert_eq!(rig.server.count(), 1);
        // It stays checked, also after a restart, and the first call still has no result.
        assert_eq!(rig.state_after_a_crash(1), Some(Journaled::Checked));
        assert!(rig.card(3).unresolved.is_empty());
        assert_eq!(
            rig.deliver(&frame(1)),
            Handled::Replayed(Some(Kind::OutcomeUnknown))
        );
        // Another command does not warn.
        let other = frame_with(4, json!({"command": "uptime", "reason": REASON}));
        assert!(shown(rig.deliver(&other)).unresolved.is_empty());
    }
}

/// Only an unknown outcome can be checked: not one that is waiting, running or ended, and none if
/// the journal cannot keep it.
#[test]
fn only_an_unknown_outcome_can_be_checked() {
    let rig = rig();
    let card = rig.card(1);
    let ops = [card.op.clone()];
    assert!(!rig.executor.check_runs(&ops));
    let (executor, running) = (Arc::clone(&rig.executor), ops.clone());
    *rig.server.sent.lock().unwrap() = Some(Box::new(move || {
        assert!(!executor.check_runs(&running));
    }));
    rig.run(&card);
    assert!(!rig.executor.check_runs(&ops) && finished(rig.state(1)));
    assert!(!rig.executor.check_runs(&["nothing".to_owned()]));

    *rig.server.does.lock().unwrap() = Some(Does::LostRan);
    let lost = rig.card(2);
    rig.run(&lost);
    rig.journal
        .lock()
        .unwrap()
        .fail_when(|state| (state == Journaled::Checked).then_some(Fault::Sync));
    assert!(!rig.executor.check_runs(&[lost.op]));
    assert_eq!(rig.card(3).unresolved.len(), 1, "it still warns");
}

/// What runs is what the record says was approved: the host gets the server, the privilege and the
/// timeout from there, and a record that is no longer what was approved runs nothing.
#[test]
fn an_approval_runs_with_its_own_parameters_only() {
    let rig = rig();
    let args =
        json!({"command": COMMAND, "reason": REASON, "administrator": true, "timeout_secs": 7});
    let card = shown(rig.deliver(&frame_with(1, args.clone())));
    rig.run(&card);
    let asked = rig.server.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0, session().identity);
    assert_eq!((asked[0].1, asked[0].2), (true, Duration::from_secs(7)));

    type Change = fn(&mut Record);
    let changes: [(&str, Change); 9] = [
        ("privilege", |r| {
            run_of(r).card.privilege = Privilege::Root;
        }),
        ("address", |r| {
            run_of(r).card.address = "web-01.example.net:2222".into();
        }),
        ("administrator", |r| run_of(r).card.administrator = false),
        ("timeout", |r| {
            run_of(r).card.timeout = Duration::from_secs(120)
        }),
        ("command", |r| {
            run_of(r).card.work = Work::Command("x".into())
        }),
        ("server", |r| r.binding.server = "web-02".into()),
        ("account", |r| r.binding.account = "root".into()),
        ("identity", |r| {
            r.binding.authenticated =
                Some(super::super::super::servers::Identity::from_digest("id-2"));
        }),
        ("connection", |r| r.binding.ssh_generation = Some(2)),
    ];
    for (name, change) in changes {
        // Before the host is asked, and once the server is ready.
        for late in [false, true] {
            let rig = self::rig();
            let card = shown(rig.deliver(&frame_with(1, args.clone())));
            let ticket = ticket(rig.approve(&card));
            let executor = Arc::clone(&rig.executor);
            let alter = move || {
                change(executor.lock().records.get_mut("call-1").unwrap());
            };
            if late {
                *rig.server.ready.lock().unwrap() = Some(Box::new(alter));
            } else {
                alter();
            }
            let sent = AtomicBool::new(false);
            let (_, end, _) = rig
                .executor
                .run(&ticket, &|| sent.store(true, Ordering::Release));
            assert!(!sent.load(Ordering::Acquire), "{name} {late}: it was sent");
            assert!(matches!(end, RunEnd::Refused(_)), "{name} {late}: {end:?}");
            assert_eq!(rig.server.count(), 0, "{name} {late}");
            assert_eq!(
                rig.server.asked.lock().unwrap().len(),
                usize::from(late),
                "{name}"
            );
        }
    }
}
fn run_of(record: &mut Record) -> &mut RunRecord {
    record.run.as_mut().unwrap()
}

/// A ticket is good for the approval it came from only: not for another command waiting for one,
/// another approved one, or the same card approved again.
#[test]
fn a_ticket_runs_no_other_approval() {
    let rig = rig();
    let first = ticket(rig.approve(&rig.card(1)));
    let (waiting, approved) = (rig.card(2), rig.card(3));
    let approved = ticket(rig.approve(&approved));
    for other in [&waiting.call_id, &approved.call_id] {
        let forged = RunTicket {
            call_id: other.clone(),
            ..first.clone()
        };
        let (handled, end, _) = rig.executor.run(&forged, &|| {});
        assert_eq!(handled, Handled::Silent(Silent::Late));
        assert!(matches!(end, RunEnd::Refused(_)));
    }
    assert_eq!((rig.server.count(), rig.sent.count()), (0, 0));
    rig.executor.run(&approved, &|| {});
    assert_eq!(rig.server.count(), 1, "its own approval still holds, once");
}

/// The step that sends checks the ticket itself: once another approval took the place of the one it
/// came from, nothing is sent under it, although the first check still held.
#[test]
fn a_replaced_ticket_sends_nothing() {
    let rig = rig();
    let ticket = ticket(rig.approve(&rig.card(1)));
    let executor = Arc::clone(&rig.executor);
    *rig.server.ready.lock().unwrap() = Some(Box::new(move || {
        let mut inner = executor.lock();
        run_of(inner.records.get_mut("call-1").unwrap()).cancel = Arc::default();
    }));
    let sent = AtomicBool::new(false);
    let (_, end, _) = rig
        .executor
        .run(&ticket, &|| sent.store(true, Ordering::Release));
    assert!(matches!(end, RunEnd::Refused(_)), "{end:?}");
    assert!(!sent.load(Ordering::Acquire) && rig.server.count() == 0);
}

/// The server is reached at another address now, and nothing applied that yet: what was asked for
/// at the first is not run, approved or not.
#[test]
fn another_address_runs_nothing_asked_for_before() {
    let rig = rig();
    let (waiting, approved) = (rig.card(1), rig.card(2));
    let approved = ticket(rig.approve(&approved));
    *rig.allowed.lock().unwrap() = Ok("web-02.example.net:22".into());
    let (_, end, _) = rig.executor.run(&approved, &|| {});
    assert_eq!(end, RunEnd::Refused(Kind::IdentityChanged));
    assert_eq!(
        rig.approve(&waiting),
        Approved::Done(Handled::Answered(Some(Kind::IdentityChanged)))
    );
    assert_eq!(
        rig.approve(&waiting),
        Approved::Done(Handled::Silent(Silent::NotPending))
    );
    assert_eq!(rig.server.count(), 0);
    rig.run(&rig.card(3));
    assert_eq!(rig.server.count(), 1, "a new card is asked for under it");
}

/// A host that never took the command cannot make it look as if it ran.
#[test]
fn an_end_without_the_command_is_not_run() {
    for does in [Does::Invents, Does::LostBefore] {
        let rig = rig();
        *rig.server.does.lock().unwrap() = Some(does);
        let (_, end, _) = rig.run(&rig.card(1));
        assert!(matches!(end, RunEnd::Refused(_)));
        assert_ne!(rig.sent.kind(), "ok");
        assert_eq!(
            (rig.server.count(), rig.state(1)),
            (0, Some(Journaled::Cancelled))
        );
        assert!(rig.card(2).unresolved.is_empty(), "nothing to warn about");
    }
}

/// Two cards for the same command were open when the first one's outcome became unknown: the
/// second, opened without a warning, is shown again with it before it can be approved. The same
/// holds for one already approved.
#[test]
fn an_attempt_that_became_unknown_meanwhile_warns_the_open_card() {
    let rig = rig();
    let (first, second) = (rig.card(1), rig.card(2));
    assert!(second.unresolved.is_empty());
    let approved = ticket(rig.approve(&rig.card(3)));
    *rig.server.does.lock().unwrap() = Some(Does::LostRan);
    rig.run(&first);
    *rig.server.does.lock().unwrap() = None;
    let Approved::Done(Handled::AskingRun(warned)) = rig.approve(&second) else {
        panic!("the second card must ask again");
    };
    assert_eq!(warned.unresolved.len(), 1);
    assert_ne!(warned.digest, second.digest);
    rig.executor.run(&approved, &|| {});
    assert_eq!(rig.sent.kind(), "not_approved");
    assert_eq!(rig.server.count(), 1);
}

/// The server reported the end, and the journal could not keep it: the model is told what happened,
/// and after a restart it counts as unknown.
#[test]
fn an_end_that_cannot_be_recorded_is_still_told() {
    let rig = rig();
    let card = rig.card(1);
    rig.journal
        .lock()
        .unwrap()
        .fail_when(|state| matches!(state, Journaled::Finished(_)).then_some(Fault::Sync));
    assert_eq!(rig.run(&card).0, Handled::Answered(None));
    assert_eq!(rig.state_after_a_crash(1), Some(Journaled::Unknown));
    // A repeated delivery does not run it.
    rig.deliver(&frame(1));
    assert_eq!(
        (rig.sent.kind().as_str(), rig.server.count()),
        ("outcome_unknown", 1)
    );
}

// ---------------------------------------------------------------- cancellation

/// Cancelled once it was sent: no answer, and the journal keeps the true end if there is one.
/// Everything else that can end a call waits for it too.
#[test]
fn once_sent_it_is_accounted_for_whatever_ends_the_call() {
    type End = fn(&Executor<Server, Sent>);
    let ends: [(&str, End, usize); 5] = [
        ("cancelled", |e| assert!(e.cancel("call-1")), 0),
        (
            "retired",
            |e| assert!(e.retire().is_empty(), "it is not void"),
            1,
        ),
        (
            "turn ended",
            |e| assert!(e.turn_ended("S", "T-1").is_empty()),
            1,
        ),
        (
            "disconnected",
            |e| drop(e.identity_changed("web-01", "deploy", None)),
            1,
        ),
        (
            "past its card's time",
            |e| drop(e.expire_due(Instant::now() + Duration::from_secs(600))),
            1,
        ),
    ];
    for (name, end, answers) in ends {
        for (does, known) in [(Does::Finishes, true), (Does::LostRan, false)] {
            let rig = rig();
            *rig.server.does.lock().unwrap() = Some(does);
            let card = rig.card(1);
            let executor = Arc::clone(&rig.executor);
            *rig.server.sent.lock().unwrap() = Some(Box::new(move || end(&executor)));
            rig.run(&card);
            assert_eq!(rig.server.count(), 1, "{name}");
            assert_eq!(rig.sent.count(), answers, "{name}");
            if known {
                assert!(finished(rig.state(1)), "{name}");
            } else {
                assert_eq!(rig.state(1), Some(Journaled::Unknown), "{name}");
            }
        }
    }
    // Cancelled after it ended: the result stands.
    let rig = rig();
    rig.run(&rig.card(1));
    assert!(!rig.executor.cancel("call-1"));
    assert!(finished(rig.state(1)));
}

/// Cancelling races the step that sends. Whichever wins, the journal agrees with what ran.
#[test]
fn a_cancellation_racing_the_step_is_ordered() {
    for round in 0..40 {
        let rig = rig();
        let ticket = ticket(rig.approve(&rig.card(1)));
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_micros(round * 200));
                rig.executor.cancel("call-1");
            });
            rig.executor.run(&ticket, &|| {});
        });
        match rig.server.count() {
            0 => assert_eq!(rig.state(1), Some(Journaled::Cancelled)),
            1 => assert!(finished(rig.state(1))),
            more => panic!("ran {more} times"),
        }
    }
}

// ---------------------------------------------------------------- time

#[test]
fn a_command_that_cannot_finish_in_its_window_is_refused() {
    // No time to decide, run and report.
    let rig = rig();
    let mut short = frame_with(
        1,
        json!({"command": COMMAND, "reason": REASON, "timeout_secs": 120}),
    );
    short["timeout_ms"] = json!(60_000);
    assert_eq!(
        rig.deliver(&short),
        Handled::Answered(Some(Kind::InsufficientTime))
    );
    // The longest one fits the registered window.
    let longest = frame_with(
        2,
        json!({"command": COMMAND, "reason": REASON, "timeout_secs": 120}),
    );
    shown(rig.deliver(&longest));

    // Ready too late, or the computer slept meanwhile: the step refuses.
    let now = (Instant::now(), SystemTime::now());
    let hour = Duration::from_secs(3600);
    for (name, at) in [
        ("late", (now.0 + hour, now.1 + hour)),
        ("slept", (now.0, now.1 + hour)),
    ] {
        let rig = self::rig();
        let ticket = ticket(rig.approve(&rig.card(1)));
        let refused = rig.executor.submit(&ticket, at).unwrap_err();
        assert_eq!(refused, Kind::InsufficientTime, "{name}");
        // The approval is used up.
        assert!(rig.executor.submit(&ticket, now).is_err(), "{name}");
        rig.executor
            .finish_run(&ticket, RunEnd::Refused(refused), now.0);
        assert_eq!(rig.state(1), Some(Journaled::Cancelled), "{name}");
    }
}

// ---------------------------------------------------------------- administrator, privacy

/// sudo asks, refuses a wrong password, then accepts: each attempt is a click on the same card, and
/// the command runs once. A password asked for after the card's time ends it.
#[test]
fn a_password_is_asked_before_anything_is_sent() {
    let server = || Server {
        password: Some(SECRET),
        ..Server::default()
    };
    let args = json!({"command": COMMAND, "reason": REASON, "administrator": true});
    let rig = rig_with(server());
    let card = shown(rig.deliver(&frame_with(1, args.clone())));
    let mut asked = Vec::new();
    for password in [None, Some("wrong"), Some(SECRET)] {
        let mut approval = approval(&card);
        approval.password = password.map(|text| Password::new(text.into()));
        assert!(!format!("{approval:?}").contains(SECRET));
        let ticket = ticket(rig.executor.approve_run(approval, Instant::now()));
        assert!(!format!("{ticket:?}").contains(SECRET));
        if let (Handled::AskingRun(again), ..) = rig.executor.run(&ticket, &|| {}) {
            assert_eq!(again.digest, card.digest);
            asked.push(again.password);
            assert_eq!((rig.server.count(), rig.sent.count()), (0, 0));
        }
    }
    assert_eq!(asked, [Asks::Needed, Asks::Rejected]);
    assert_eq!((rig.server.count(), rig.sent.kind().as_str()), (1, "ok"));

    let rig = rig_with(server());
    let card = shown(rig.deliver(&frame_with(1, args)));
    let ticket = ticket(rig.approve(&card));
    let late = card.expires + Duration::from_secs(1);
    let end = RunEnd::Password { rejected: false };
    let (handled, _) = rig.executor.finish_run(&ticket, end, late);
    assert_eq!(handled, Handled::Answered(Some(Kind::SudoUnavailable)));
    assert_eq!(rig.server.count(), 0);
}

/// Nothing the person or the server wrote is in the journal or sent to the runtime.
#[test]
fn the_journal_and_the_answers_hold_no_text() {
    let rig = rig_with(Server {
        password: Some(SECRET),
        ..Server::default()
    });
    let args = json!({"command": COMMAND, "reason": REASON, "administrator": true});
    for (n, does) in [(1, Does::Finishes), (2, Does::LostRan)] {
        *rig.server.does.lock().unwrap() = Some(does);
        let card = shown(rig.deliver(&frame_with(n, args.clone())));
        let mut approval = approval(&card);
        approval.password = Some(Password::new(SECRET.into()));
        rig.executor.run(
            &ticket(rig.executor.approve_run(approval, Instant::now())),
            &|| {},
        );
    }
    assert_eq!(rig.server.count(), 2);
    let journal = std::fs::read_dir(rig.dir.path())
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect::<String>();
    assert!(journal.contains("\"unknown\"") && journal.contains("\"finished\""));
    let sent = Value::Array(rig.sent.0.lock().unwrap().clone()).to_string();
    for text in [COMMAND, REASON, OUTPUT, SECRET, "web-01", "deploy"] {
        assert!(!journal.contains(text), "{text} is in the journal");
        assert!(!sent.contains(text), "{text} was sent");
    }
}

#[test]
fn a_password_in_the_output_is_redacted() {
    let mut output = Output::default();
    output.stdout(b"a marker-password b marker-password");
    output.stderr(b"\xffmarker-password");
    output.redact(SECRET);
    assert_eq!(output.text().0, "a [redacted] b [redacted]");
    assert_eq!(output.text().1, "\u{fffd}[redacted]");
    assert!(!format!("{output:?}").contains("redacted"));
    let mut long = Output::default();
    long.stdout(&vec![b'x'; OUTPUT_TAIL]);
    long.stdout(b"end");
    assert_eq!(long.sizes().0, OUTPUT_TAIL as u64 + 3);
    assert!(long.text().0.len() == OUTPUT_TAIL && long.text().0.ends_with("xend"));
}

/// Where commands are not enabled, a session that lists the tool all the same runs nothing.
#[test]
fn without_the_gate_nothing_runs() {
    let context = rig().executor.context();
    let (server, sent) = (Arc::new(Server::default()), Arc::new(Sent::default()));
    let executor = Executor::new(context, Arc::clone(&server), Arc::clone(&sent));
    let handled = executor.on_call(G, &frame(1));
    assert_eq!(handled, Handled::Answered(Some(Kind::NotPermitted)));
    assert_eq!(server.count(), 0);
}

/// A concealed service name in a command is the real one on the card, in what is approved and on
/// the server, and the answer holds neither. One that cannot be filled in opens no card.
#[test]
fn a_command_runs_with_the_real_name_the_person_saw() {
    let rig = rig();
    let name = rig.executor.conceal_name("S", "alice").unwrap();
    let command = |name: &str| {
        let command = format!("systemctl restart syncthing@{name}.service");
        json!({"command": command, "reason": REASON})
    };
    let card = shown(rig.deliver(&frame_with(1, command(&name))));
    let real = "systemctl restart syncthing@alice.service";
    assert_eq!(card.work, Work::Command(real.into()));
    let (handled, ..) = rig.run(&card);
    assert_eq!(handled, Handled::Answered(None));
    assert_eq!(*rig.server.executed.lock().unwrap(), [real]);
    assert!(!rig.sent.last().to_string().contains("alice"));

    let stale = rig.deliver(&frame_with(2, command("concealed-00000000")));
    assert_eq!(stale, Handled::Answered(Some(Kind::UnknownName)));
    assert_eq!(rig.server.count(), 1);
}
