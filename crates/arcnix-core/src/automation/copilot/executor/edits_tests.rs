//! Fault injection around the step that lets a file edit be written (M2c). The simulated server has
//! one file and counts what it really wrote, and every test compares the file with what the journal
//! and the model were told. What commands and edits share is tested with commands
//! (`runs_tests.rs`).
use std::path::Path;
use std::sync::atomic::AtomicUsize;

use sha2::{Digest, Sha256};

use super::super::super::edits::{Found, Tag};
use super::super::super::journal::Fault;
use super::super::super::server_tools::version_token;
use super::*;

const G: u64 = 1;
const PATH: &str = "/etc/app/marker-path.conf";
const BEFORE: &str = "# app\nport = 80\nsecret = marker-secret\n";
const AFTER: &str = "# app\nport = 8080\nsecret = marker-secret\n";
const REASON: &str = "marker-reason";

/// What the simulated server does with the edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
    /// Checks the version, writes and confirms it.
    Saves,
    /// The connection ends before the server was ready.
    LostBefore,
    /// Refuses once the edit was handed out, before the file is replaced.
    RefusesLate(Kind),
    /// The connection ends right after the edit was handed out: nothing was written.
    LostSent,
    /// It was written, and the file's mode, owner or group is not what it was.
    SavesOpen,
    /// It was written, and the connection ends before that was confirmed.
    LostSaved,
    /// It was written, and the host fails badly.
    Panics,
    /// It was written, and the host wrongly says it never got the edit.
    Denies,
    /// It was written, and the host reports a command's end.
    Confuses,
    /// The host claims to have saved an edit it never took.
    Invents,
    /// The host asks for the edit a second time.
    AsksTwice,
}

type Hook = Box<dyn FnOnce() + Send>;

struct Server {
    does: Mutex<Does>,
    /// The file, and the time it was last written.
    file: Mutex<(String, u64)>,
    writes: AtomicUsize,
    euid: Mutex<Value>,
    /// What sudo wants, if it wants a password.
    password: Option<String>,
    /// Every save that was tried: whether through sudo, and whether as root in any way.
    tried: Mutex<Vec<(bool, Option<bool>)>>,
    /// Called when the server is ready, just before the edit is taken, and just after.
    ready: Mutex<Option<Hook>>,
    sent: Mutex<Option<Hook>>,
}
impl Default for Server {
    fn default() -> Self {
        Self {
            does: Mutex::new(Does::Saves),
            file: Mutex::new((BEFORE.into(), 100)),
            writes: AtomicUsize::new(0),
            euid: Mutex::new(json!(1000)),
            password: None,
            tried: Mutex::default(),
            ready: Mutex::default(),
            sent: Mutex::default(),
        }
    }
}
fn version(content: &str, modified: u64) -> Version {
    Version {
        hash: Sha256::digest(content.as_bytes()).into(),
        size: content.len() as u64,
        modified: Some(modified),
        mode: 0o600,
        uid: Some(1000),
        gid: Some(1000),
    }
}
fn call(hook: &Mutex<Option<Hook>>) {
    let hook = hook.lock().unwrap().take();
    if let Some(hook) = hook {
        hook();
    }
}
impl Server {
    fn now(&self) -> Version {
        let file = self.file.lock().unwrap();
        version(&file.0, file.1)
    }
    fn text(&self) -> String {
        self.file.lock().unwrap().0.clone()
    }
    /// Someone else writes the file.
    fn write(&self, content: &str) {
        let mut file = self.file.lock().unwrap();
        *file = (content.into(), file.1 + 1);
    }
    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}
impl ToolHost for Server {
    fn fetch(&self, read: &Fetch<'_>) -> Result<Value, String> {
        assert!(matches!(read.args, Args::Edit { .. }));
        let euid = self.euid.lock().unwrap().clone();
        Ok(json!({"text": self.text(), "version": self.now(), "euid": euid}))
    }
    fn known_secrets(&self, _: &Identity, _: Option<u64>) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn current_secrets(&self, _: &Identity) -> Option<Vec<String>> {
        None
    }
    fn run(&self, run: &Run<'_>) -> (RunEnd, Output) {
        let ended = |end| (end, Output::default());
        let does = *self.does.lock().unwrap();
        let (path, base) = run.edits().expect("an edit says what it is for");
        assert_eq!(path, PATH);
        let tried = (run.administrator(), run.root());
        self.tried.lock().unwrap().push(tried);
        assert!(run.administrator() || run.password().is_none());
        if run.administrator() && self.password.as_deref() != run.password() {
            let rejected = run.password().is_some();
            return ended(RunEnd::Password { rejected });
        }
        let applied = RunEnd::Applied {
            duration: Duration::from_millis(5),
        };
        call(&self.ready);
        match does {
            Does::LostBefore => return ended(RunEnd::Refused(Kind::NotConnected)),
            Does::Invents => return ended(applied),
            _ if self.now() != *base => return ended(RunEnd::Refused(Kind::Conflict)),
            _ => {}
        }
        let change = match run.submit() {
            Ok(submission) => submission.into_change().unwrap(),
            Err(kind) => return ended(RunEnd::Refused(kind)),
        };
        if does == Does::AsksTwice {
            assert_eq!(run.submit().unwrap_err(), Kind::NotApproved);
        }
        run.started();
        call(&self.sent);
        match does {
            Does::RefusesLate(kind) => return ended(RunEnd::Unchanged(kind)),
            Does::LostSent => return ended(RunEnd::Unknown(Doubt::NoReport)),
            _ if run.cancelled() => return ended(RunEnd::Unchanged(Kind::Cancelled)),
            _ if self.now() != *change.base() => {
                return ended(RunEnd::Unchanged(Kind::Conflict));
            }
            _ => {}
        }
        self.write(std::str::from_utf8(change.bytes()).unwrap());
        self.writes.fetch_add(1, Ordering::SeqCst);
        ended(match does {
            Does::LostSaved => RunEnd::Unknown(Doubt::NoReport),
            Does::SavesOpen => RunEnd::Unknown(Doubt::AccessDiffers),
            Does::Denies => RunEnd::Refused(Kind::NotRun),
            Does::Confuses => RunEnd::Finished(Finish {
                exit_code: 0,
                duration_ms: 1,
                stdout_bytes: 0,
                stderr_bytes: 0,
                complete: true,
            }),
            Does::Panics => panic!("test: the host failed"),
            _ => applied,
        })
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

struct Rig {
    executor: Arc<Executor<Server, Sent>>,
    server: Arc<Server>,
    sent: Arc<Sent>,
    journal: Arc<Mutex<Journal>>,
    dir: Arc<tempfile::TempDir>,
}

fn rig_on(dir: Arc<tempfile::TempDir>, server: Server) -> Rig {
    let session = SessionState {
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
        tools: BTreeMap::from([(
            super::super::super::servers::EDIT_TOOL.to_owned(),
            ToolClass::Change,
        )]),
    };
    let context = Context {
        generation: G,
        retired: false,
        revision: 1,
        recipient: "provider-a".into(),
        sessions: HashMap::from([("S".to_owned(), session)]),
    };
    let (server, sent) = (Arc::new(server), Arc::new(Sent::default()));
    let executor = Executor::new(context, Arc::clone(&server), Arc::clone(&sent));
    let journal = Arc::new(Mutex::new(
        Journal::open(dir.path(), seconds_now()).unwrap(),
    ));
    executor.enable_commands(Commands {
        journal: Arc::clone(&journal),
        authority: Box::new(|_| Ok("web-01.example.net:22".to_owned())),
    });
    Rig {
        executor: Arc::new(executor),
        server,
        sent,
        journal,
        dir,
    }
}
fn rig() -> Rig {
    rig_on(Arc::new(tempfile::tempdir().unwrap()), Server::default())
}
fn does(does: Does) -> Rig {
    let rig = rig();
    *rig.server.does.lock().unwrap() = does;
    rig
}

/// The call the model makes after it read the file as `read`.
fn args_for(read: &Version, current: &str, replacement: &str) -> Value {
    json!({
        "path": PATH, "version": version_token(PATH, read).unwrap(), "reason": REASON,
        "edits": [{"current": current, "replacement": replacement}],
    })
}
fn frame_with(n: u32, args: &Value) -> Value {
    json!({
        "call_id": format!("call-{n}"), "session_id": "S", "turn_id": format!("T-{n}"),
        "tool_call_id": format!("tc-{n}"), "name": "arcnix.files.edit",
        "args_digest": args_digest(args), "args": args,
        "tools_version": 3, "confirm_required": true, "timeout_ms": 180_000,
    })
}
fn frame(n: u32) -> Value {
    let read = version(BEFORE, 100);
    frame_with(n, &args_for(&read, "port = 80\n", "port = 8080\n"))
}

/// The same change, to be saved as administrator.
fn administrator(n: u32) -> Value {
    let read = version(BEFORE, 100);
    let mut args = args_for(&read, "port = 80\n", "port = 8080\n");
    args["administrator"] = json!(true);
    frame_with(n, &args)
}

impl Rig {
    fn deliver(&self, frame: &Value) -> Handled {
        self.executor.on_call(G, frame)
    }
    fn card(&self, n: u32) -> RunCard {
        shown(self.deliver(&frame(n)))
    }
    fn approve(&self, card: &RunCard) -> Approved {
        let approval = Approval {
            call_id: card.call_id.clone(),
            digest: card.digest.clone(),
            password: None,
        };
        self.executor.approve_run(approval, Instant::now())
    }
    fn save(&self, card: &RunCard) -> RunEnd {
        self.save_with(card, None).1
    }
    fn save_with(&self, card: &RunCard, password: Option<&str>) -> (Handled, RunEnd) {
        let approval = Approval {
            call_id: card.call_id.clone(),
            digest: card.digest.clone(),
            password: password.map(|text| Password::new(text.into())),
        };
        match self.executor.approve_run(approval, Instant::now()) {
            Approved::Run(ticket) => {
                let (handled, end, _) = self.executor.run(&ticket, &|| {});
                (handled, end)
            }
            other => panic!("not approved: {other:?}"),
        }
    }
    fn tried(&self) -> Vec<(bool, Option<bool>)> {
        self.server.tried.lock().unwrap().clone()
    }
    fn state(&self, n: u32) -> Option<Journaled> {
        state_in(&self.journal.lock().unwrap(), n)
    }
    /// The last answer: its error kind, or "saved".
    fn told(&self) -> String {
        let sent = self.sent.0.lock().unwrap();
        let last = sent.last().cloned().unwrap_or_default();
        let kind = last["error"]["kind"].as_str();
        kind.unwrap_or_else(|| last["data"]["status"].as_str().unwrap_or("nothing"))
            .to_owned()
    }
}
fn state_in(journal: &Journal, n: u32) -> Option<Journaled> {
    journal.occurrence(&occurrence_digest(&Call::parse(&frame(n)).unwrap()))
}
/// What another process would find now.
fn crashed(dir: &Path, n: u32) -> Option<Journaled> {
    let copy = tempfile::tempdir().unwrap();
    std::fs::copy(
        dir.join("commands.jsonl"),
        copy.path().join("commands.jsonl"),
    )
    .unwrap();
    state_in(&Journal::open(copy.path(), seconds_now()).unwrap(), n)
}
fn shown(handled: Handled) -> RunCard {
    match handled {
        Handled::AskingRun(card) => *card,
        other => panic!("expected a card, got {other:?}"),
    }
}

// ---------------------------------------------------------------- before it is approved

/// The whole way: the card has the exact change of the real file, nothing is written before the
/// approval, it is written once however often the call or the approval comes, and neither the
/// model nor the journal gets a word of the file.
#[test]
fn an_approved_edit_is_saved_once_and_only_a_receipt_is_sent() {
    let rig = rig();
    let card = rig.card(1);
    let change = card.work.change().unwrap();
    assert_eq!((change.path(), card.reason.as_str()), (PATH, REASON));
    let lines: Vec<_> = change
        .hunks()
        .iter()
        .flatten()
        .map(|line| (line.tag, line.text.as_str()))
        .collect();
    assert_eq!(
        lines,
        [
            (Tag::Same, "# app"),
            (Tag::Removed, "port = 80"),
            (Tag::Added, "port = 8080"),
            (Tag::Same, "secret = marker-secret"),
        ],
        "the person sees the lines the model never did"
    );
    assert_eq!(
        (card.privilege, card.administrator),
        (Privilege::Account, false)
    );
    assert_eq!(
        (rig.server.writes(), rig.server.text().as_str()),
        (0, BEFORE)
    );
    assert_eq!(rig.sent.0.lock().unwrap().len(), 0, "nothing sent yet");

    assert!(matches!(rig.save(&card), RunEnd::Applied { .. }));
    assert_eq!(
        (rig.server.writes(), rig.server.text().as_str()),
        (1, AFTER)
    );
    assert_eq!(
        (rig.told().as_str(), rig.state(1)),
        ("saved", Some(Journaled::Applied))
    );

    // Again: the same call, and the same approval.
    assert_eq!(rig.deliver(&frame(1)), Handled::Replayed(None));
    assert_eq!(
        rig.approve(&card),
        Approved::Done(Handled::Silent(Silent::NotPending))
    );
    assert_eq!((rig.server.writes(), rig.told().as_str()), (1, "saved"));
    // And the call after a restart.
    let dir = Arc::clone(&rig.dir);
    let journal = std::fs::read_to_string(dir.path().join("commands.jsonl")).unwrap();
    let sent = json!(*rig.sent.0.lock().unwrap()).to_string();
    drop(rig);
    let rig = rig_on(dir, Server::default());
    assert_eq!(rig.deliver(&frame(1)), Handled::Answered(None));
    assert_eq!((rig.server.writes(), rig.told().as_str()), (0, "saved"));
    let log = format!("{card:?}");
    for text in [journal, sent, log.replace(REASON, "")] {
        // The line, not just its number: the card's own digests and times can have any digits.
        assert!(
            !text.contains("marker") && !text.contains("port = 80"),
            "{text}"
        );
    }
}

/// What does not fit the real file opens no card.
#[test]
fn an_edit_that_does_not_fit_opens_no_card() {
    let read = version(BEFORE, 100);
    let older = version("port = 80\n", 90);
    for (args, kind) in [
        (args_for(&older, "port = 80", "port = 81"), "conflict"),
        (args_for(&read, "port = 81", "port = 82"), "no_match"),
        (args_for(&read, "=", ":"), "no_match"),
        (
            args_for(&read, "secret = [redacted:secret]", "secret = x"),
            "no_match",
        ),
        (
            args_for(&read, "port = 80", "secret = [redacted:secret]"),
            "redacted_text",
        ),
        (args_for(&read, "port = 80", "port = 80"), "invalid_args"),
    ] {
        let rig = rig();
        let handled = rig.deliver(&frame_with(1, &args));
        assert!(matches!(handled, Handled::Answered(Some(_))), "{handled:?}");
        assert_eq!(rig.told(), kind);
        assert!(crashed(rig.dir.path(), 1).is_none(), "nothing to journal");
        let sent = json!(*rig.sent.0.lock().unwrap()).to_string();
        assert!(!sent.contains("marker"), "{sent}");
    }
}

/// The privilege is told as for commands, and an account that runs no commands may still edit.
#[test]
fn a_card_says_what_the_account_is() {
    for (euid, privilege) in [
        (json!(0), Privilege::Root),
        (json!(1000), Privilege::Account),
        (Value::Null, Privilege::Unknown),
    ] {
        let rig = rig();
        *rig.server.euid.lock().unwrap() = euid;
        assert_eq!(rig.card(1).privilege, privilege);
    }
}

/// A name Arcnix concealed is put back in the passages too: the card shows, and the file gets, the
/// real one. One that is not known changes nothing.
#[test]
fn an_edit_is_made_with_the_real_name() {
    let rig = rig();
    let name = rig.executor.conceal_name("S", "alice").unwrap();
    let args = |name: &str| {
        let line = format!("port = 80\nuser = {name}");
        args_for(&version(BEFORE, 100), "port = 80", &line)
    };
    let card = shown(rig.deliver(&frame_with(1, &args(&name))));
    let change = card.work.change().unwrap();
    assert!(
        change.hunks()[0]
            .iter()
            .any(|line| line.text == "user = alice")
    );
    rig.save(&card);
    assert!(rig.server.text().contains("user = alice\n"));
    let sent = json!(*rig.sent.0.lock().unwrap()).to_string();
    assert!(!sent.contains("alice"));
    rig.deliver(&frame_with(2, &args("concealed-00000000")));
    assert_eq!(rig.told(), "unknown_name");
}

#[test]
fn declining_or_a_changed_card_writes_nothing() {
    let rig = rig();
    let card = rig.card(1);
    // An approval of anything but the card as it is shows it again.
    let mut other = card.clone();
    other.digest.push('0');
    assert!(matches!(
        rig.approve(&other),
        Approved::Done(Handled::AskingRun(_))
    ));
    // Allow on a read's card approves no edit.
    let allowed = rig.executor.decide(&card.call_id, Decision::Allow);
    assert_eq!(allowed, Handled::Silent(Silent::NotPending));
    rig.executor.decide(&card.call_id, Decision::Decline);
    assert_eq!(rig.told(), "declined");
    assert!(matches!(rig.approve(&card), Approved::Done(_)));
    assert_eq!(
        (rig.server.writes(), rig.state(1)),
        (0, Some(Journaled::Cancelled))
    );
}

/// Every part of the change is in the approval: a record altered after it writes nothing.
#[test]
fn an_approval_is_for_exactly_its_change() {
    let rig = rig();
    let card = rig.card(1);
    let args = args_for(&version(BEFORE, 100), "port = 80\n", "port = 9090\n");
    let other = shown(rig.deliver(&frame_with(2, &args)));
    assert_ne!(card.digest, other.digest);
    for late in [false, true] {
        let rig = self::rig();
        let card = rig.card(1);
        let Approved::Run(ticket) = rig.approve(&card) else {
            panic!("approved");
        };
        let (executor, work) = (Arc::clone(&rig.executor), other.work.clone());
        let alter = move || {
            let mut inner = executor.lock();
            let record = inner.records.get_mut("call-1").unwrap();
            record.run.as_mut().unwrap().card.work = work;
        };
        if late {
            *rig.server.ready.lock().unwrap() = Some(Box::new(alter));
        } else {
            alter();
        }
        let (_, end, _) = rig.executor.run(&ticket, &|| {});
        assert_eq!(end, RunEnd::Refused(Kind::NotApproved));
        assert_eq!(
            (rig.server.writes(), rig.server.text().as_str()),
            (0, BEFORE)
        );
    }
}

/// Without a tool registered for it, no edit is asked for.
#[test]
fn without_the_gate_nothing_is_asked() {
    let rig = rig();
    rig.executor
        .lock()
        .context
        .sessions
        .get_mut("S")
        .unwrap()
        .tools
        .clear();
    rig.deliver(&frame(1));
    assert_eq!(rig.told(), "not_permitted");
}

// ---------------------------------------------------------------- administrator

/// sudo wants a password: none, then a wrong one, then the right one, on the same card and each
/// time with a press. Until then nothing is handed out. It is saved once, and the password is in
/// nothing that is kept or sent.
#[test]
fn an_administrators_edit_waits_for_sudo() {
    let server = Server {
        password: Some("marker-password".into()),
        ..Server::default()
    };
    let rig = rig_on(Arc::new(tempfile::tempdir().unwrap()), server);
    let card = shown(rig.deliver(&administrator(1)));
    assert!(card.administrator && card.password == Asks::NotYet);
    for (given, asks) in [(None, Asks::Needed), (Some("wrong"), Asks::Rejected)] {
        let (handled, end) = rig.save_with(&card, given);
        assert_eq!(
            end,
            RunEnd::Password {
                rejected: given.is_some()
            }
        );
        let again = shown(handled);
        assert_eq!((again.password, &again.digest), (asks, &card.digest));
        assert_eq!(rig.sent.0.lock().unwrap().len(), 0, "the model waits");
        let journal = std::fs::read_to_string(rig.dir.path().join("commands.jsonl")).unwrap();
        assert!(!journal.contains("dispatching"), "nothing was handed out");
        assert_eq!(rig.server.writes(), 0);
    }
    let (_, end) = rig.save_with(&card, Some("marker-password"));
    assert!(matches!(end, RunEnd::Applied { .. }));
    assert_eq!(rig.tried(), [(true, Some(true)); 3]);
    assert_eq!(
        (rig.server.writes(), rig.server.text().as_str()),
        (1, AFTER)
    );
    let journal = std::fs::read_to_string(rig.dir.path().join("commands.jsonl")).unwrap();
    let sent = json!(*rig.sent.0.lock().unwrap()).to_string();
    for text in [journal, sent, format!("{card:?}")] {
        assert!(!text.contains("marker-password"), "{text}");
    }
}

/// The account may not replace the file: the save fails, and that is all. Saving as administrator
/// is another call, with a card and an approval of its own.
#[test]
fn a_failed_save_never_becomes_an_administrators() {
    let rig = does(Does::RefusesLate(Kind::NotSaved));
    let card = rig.card(1);
    assert!(!card.administrator);
    rig.save(&card);
    assert_eq!((rig.told().as_str(), rig.tried().len()), ("not_saved", 1));
    assert!(matches!(rig.approve(&card), Approved::Done(_)));
    rig.deliver(&frame(1));
    assert_eq!(
        rig.tried(),
        [(false, Some(false))],
        "nothing was tried again"
    );

    *rig.server.does.lock().unwrap() = Does::Saves;
    let asked = shown(rig.deliver(&administrator(2)));
    assert!(asked.administrator && asked.work == card.work);
    assert_ne!(asked.digest, card.digest);
    // The approval of the first card is none for this one.
    let borrowed = RunCard {
        digest: card.digest.clone(),
        ..asked.clone()
    };
    assert!(matches!(
        rig.approve(&borrowed),
        Approved::Done(Handled::AskingRun(_))
    ));
    assert_eq!(rig.tried().len(), 1);
    assert!(matches!(rig.save(&asked), RunEnd::Applied { .. }));
    assert_eq!(rig.tried(), [(false, Some(false)), (true, Some(true))]);
}

/// A record that became an administrator's after the approval saves nothing.
#[test]
fn an_approval_does_not_become_an_administrators() {
    let rig = rig();
    let Approved::Run(ticket) = rig.approve(&rig.card(1)) else {
        panic!("approved");
    };
    let mut inner = rig.executor.lock();
    let record = inner.records.get_mut("call-1").unwrap();
    record.run.as_mut().unwrap().card.administrator = true;
    drop(inner);
    let (_, end, _) = rig.executor.run(&ticket, &|| {});
    assert_eq!(end, RunEnd::Refused(Kind::NotApproved));
    assert_eq!((rig.tried().len(), rig.server.writes()), (0, 0));
}

/// An unknown outcome warns about the same change whoever would save it next: the file is the same.
#[test]
fn an_unknown_save_warns_across_privileges() {
    for (first, second) in [
        (frame(1), administrator(2)),
        (administrator(1), frame(2)),
        (administrator(1), administrator(2)),
    ] {
        let rig = does(Does::LostSent);
        rig.save(&shown(rig.deliver(&first)));
        assert_eq!(rig.told(), "outcome_unknown");
        *rig.server.does.lock().unwrap() = Does::Saves;
        let card = shown(rig.deliver(&second));
        assert_eq!(card.unresolved.len(), 1);
        assert!(matches!(
            rig.approve(&card),
            Approved::Done(Handled::AskingRun(_))
        ));
        assert_eq!(rig.server.writes(), 0);
    }
}

/// An account that is root saves as root without asking for an administrator. The host is told what
/// the card said, and that nobody could tell.
#[test]
fn root_itself_saves_as_root() {
    for (euid, root) in [
        (json!(0), Some(true)),
        (json!(1000), Some(false)),
        (Value::Null, None),
    ] {
        let rig = rig();
        *rig.server.euid.lock().unwrap() = euid;
        rig.save(&rig.card(1));
        assert_eq!(rig.tried(), [(false, root)]);
    }
}

// ---------------------------------------------------------------- other writers

/// Someone else writes the file at any moment before Arcnix does: theirs stays, the model is told
/// to read again, and nothing warns later, as nothing was written.
#[test]
fn a_file_someone_else_changed_is_left_alone() {
    let theirs = "# app\nport = 443\n";
    for when in ["shown", "approved", "ready", "sent"] {
        let rig = rig();
        let write = {
            let server = Arc::clone(&rig.server);
            move || server.write(theirs)
        };
        let card = rig.card(1);
        let end = match when {
            "shown" => {
                write();
                rig.save(&card)
            }
            "approved" => {
                let Approved::Run(ticket) = rig.approve(&card) else {
                    panic!("approved")
                };
                write();
                rig.executor.run(&ticket, &|| {}).1
            }
            _ => {
                let hook = if when == "ready" {
                    &rig.server.ready
                } else {
                    &rig.server.sent
                };
                *hook.lock().unwrap() = Some(Box::new(write));
                rig.save(&card)
            }
        };
        let (expected, state) = if when == "sent" {
            (RunEnd::Unchanged(Kind::Conflict), Journaled::Unchanged)
        } else {
            (RunEnd::Refused(Kind::Conflict), Journaled::Cancelled)
        };
        assert_eq!((end, rig.state(1)), (expected, Some(state)), "{when}");
        assert_eq!(rig.told(), "conflict", "{when}");
        assert_eq!(
            (rig.server.writes(), rig.server.text().as_str()),
            (0, theirs)
        );
        // The old version cannot be edited again, and a new read can.
        rig.deliver(&frame(2));
        assert_eq!(rig.told(), "conflict");
        let read = rig.server.now();
        let again = args_for(&read, "port = 443", "port = 8443");
        let card = shown(rig.deliver(&frame_with(3, &again)));
        assert!(card.unresolved.is_empty(), "{when}");
        assert!(matches!(rig.save(&card), RunEnd::Applied { .. }));
        assert_eq!(
            rig.deliver(&frame(1)),
            Handled::Replayed(Some(Kind::Conflict))
        );
    }
}

/// Two approved edits of the same version: the second does not overwrite the first.
#[test]
fn a_second_edit_of_the_same_version_conflicts() {
    let rig = rig();
    let (first, second) = (rig.card(1), rig.card(2));
    rig.save(&first);
    assert_eq!(rig.save(&second), RunEnd::Refused(Kind::Conflict));
    assert_eq!(
        (rig.server.writes(), rig.server.text().as_str()),
        (1, AFTER)
    );
}

// ---------------------------------------------------------------- faults

/// At each point the save can break, the journal, the model and the file agree as far as anyone can
/// know, and nothing is written twice.
#[test]
fn every_fault_is_told_as_it_is() {
    use Does::{
        AsksTwice, Confuses, Denies, Invents, LostBefore, LostSaved, LostSent, Panics, RefusesLate,
        SavesOpen,
    };
    let unknown = ("outcome_unknown", Journaled::Unknown);
    for (fault, writes, (kind, state)) in [
        // Before it was handed out: for certain not saved, whatever the host says.
        (LostBefore, 0, ("not_connected", Journaled::Cancelled)),
        (Invents, 0, ("not_saved", Journaled::Cancelled)),
        // After it, with the host's word that the file was not replaced.
        (
            RefusesLate(Kind::Conflict),
            0,
            ("conflict", Journaled::Unchanged),
        ),
        (
            RefusesLate(Kind::NotSaved),
            0,
            ("not_saved", Journaled::Unchanged),
        ),
        (
            RefusesLate(Kind::AccessNotKept),
            0,
            ("permissions_not_kept", Journaled::Unchanged),
        ),
        // Replaced, and not as approved: no success, and the journal keeps it to be checked.
        (
            SavesOpen,
            1,
            ("saved_with_other_permissions", Journaled::Unknown),
        ),
        // After it, without one.
        (LostSent, 0, unknown),
        (LostSaved, 1, unknown),
        (Denies, 1, unknown),
        (Confuses, 1, unknown),
        (Panics, 1, unknown),
        (AsksTwice, 1, ("saved", Journaled::Applied)),
    ] {
        let rig = does(fault);
        rig.save(&rig.card(1));
        assert_eq!(rig.server.writes(), writes, "{fault:?}");
        assert_eq!(
            (rig.told().as_str(), rig.state(1)),
            (kind, Some(state)),
            "{fault:?}"
        );
        rig.deliver(&frame(1));
        assert_eq!(
            (rig.told().as_str(), rig.server.writes()),
            (kind, writes),
            "{fault:?}"
        );
    }
}

/// An outcome nobody confirmed stays unknown whatever the file looks like, also after a restart.
/// The same edit warns and is blocked until the person says they checked it, which approves
/// nothing.
#[test]
fn an_unknown_outcome_is_never_cleared_by_the_file() {
    // It was not written, so the same edit fits again.
    let rig = does(Does::LostSent);
    rig.save(&rig.card(1));
    let dir = Arc::clone(&rig.dir);
    drop(rig);
    let rig = rig_on(dir, Server::default());
    assert_eq!(rig.state(1), Some(Journaled::Unknown));
    let card = rig.card(2);
    assert_eq!(
        card.work.change().unwrap().found(&rig.server.now()),
        Found::Base
    );
    assert_eq!(
        card.unresolved.len(),
        1,
        "the file as before settles nothing"
    );
    assert!(matches!(
        rig.approve(&card),
        Approved::Done(Handled::AskingRun(_))
    ));
    assert_eq!(rig.server.writes(), 0);
    assert!(rig.executor.check_runs(&[card.unresolved[0].op.clone()]));
    let changed = rig.executor.refresh_runs();
    assert_eq!(
        (changed.len(), rig.server.writes()),
        (1, 0),
        "it asks again"
    );
    assert!(matches!(rig.save(&changed[0]), RunEnd::Applied { .. }));
    assert_eq!(rig.server.writes(), 1);

    // It was written, then someone put the old text back: A, B, A. The version differs, so the
    // earlier read is a conflict and not a fit, and the outcome is still unknown.
    let rig = does(Does::LostSaved);
    let card = rig.card(1);
    rig.save(&card);
    let change = card.work.change().unwrap();
    assert_eq!(change.found(&rig.server.now()), Found::Result);
    assert_eq!(
        rig.state(1),
        Some(Journaled::Unknown),
        "a match settles nothing"
    );
    rig.server.write(BEFORE);
    assert_eq!(change.found(&rig.server.now()), Found::Other);
    rig.deliver(&frame(2));
    assert_eq!(rig.told(), "conflict");
    // A third text.
    rig.server.write("something else\n");
    assert_eq!(change.found(&rig.server.now()), Found::Other);
    assert_eq!(rig.state(1), Some(Journaled::Unknown));
}

/// Without its record on the disk, the step is not taken; an end that cannot be recorded is told
/// all the same, and is unknown to the next process.
#[test]
fn the_journal_comes_first() {
    for fault in [Fault::Write, Fault::Torn, Fault::Sync, Fault::Stuck] {
        for step in [
            Journaled::Prepared,
            Journaled::Approved,
            Journaled::Dispatching,
        ] {
            let rig = rig();
            let mut journal = rig.journal.lock().unwrap();
            journal.fail_when(move |state| (state == step).then_some(fault));
            drop(journal);
            if let Handled::AskingRun(card) = rig.deliver(&frame(1))
                && let Approved::Run(ticket) = rig.approve(&card)
            {
                assert_eq!(step, Journaled::Dispatching);
                rig.executor.run(&ticket, &|| {});
            }
            assert_eq!(
                (rig.told().as_str(), rig.server.writes()),
                ("not_saved", 0),
                "{fault:?} {step:?}"
            );
        }
        let rig = rig();
        let mut journal = rig.journal.lock().unwrap();
        journal.fail_when(move |state| (state == Journaled::Applied).then_some(fault));
        drop(journal);
        rig.save(&rig.card(1));
        assert_eq!((rig.told().as_str(), rig.server.writes()), ("saved", 1));
        if fault != Fault::Stuck {
            assert_eq!(crashed(rig.dir.path(), 1), Some(Journaled::Unknown));
        }
    }
}

/// The process ends at each side of the step.
#[test]
fn a_crash_around_the_step_is_told_apart() {
    let rig = rig();
    let card = rig.card(1);
    let found = Arc::new(Mutex::new(Vec::new()));
    for hook in [&rig.server.ready, &rig.server.sent] {
        let (found, dir) = (Arc::clone(&found), Arc::clone(&rig.dir));
        *hook.lock().unwrap() = Some(Box::new(move || {
            found.lock().unwrap().push(crashed(dir.path(), 1));
        }));
    }
    rig.save(&card);
    let found = found.lock().unwrap().clone();
    assert_eq!(
        found,
        [Some(Journaled::Cancelled), Some(Journaled::Unknown)]
    );
    assert_eq!(crashed(rig.dir.path(), 1), Some(Journaled::Applied));
}

// ---------------------------------------------------------------- races

/// Cancelled or stopped before the step, nothing is written. After it, the host may still stop in
/// time and says so; either way the file and the journal agree.
#[test]
fn cancelling_is_ordered_with_the_step() {
    type Stop = fn(&Executor<Server, Sent>);
    let stops: [Stop; 4] = [
        |executor| assert!(executor.cancel("call-1")),
        |executor| assert!(executor.stop_run("call-1")),
        |executor| drop(executor.turn_ended("S", "T-1")),
        |executor| drop(executor.retire()),
    ];
    for (index, stop) in stops.into_iter().enumerate() {
        for sent in [false, true] {
            let rig = rig();
            let card = rig.card(1);
            let executor = Arc::clone(&rig.executor);
            let hook = if sent {
                &rig.server.sent
            } else {
                &rig.server.ready
            };
            *hook.lock().unwrap() = Some(Box::new(move || stop(&executor)));
            let end = rig.save(&card);
            // Once handed out, a turn's end or a restart does not take it back.
            let goes_on = sent && index >= 2;
            let writes = usize::from(goes_on);
            assert_eq!(rig.server.writes(), writes, "{index} {sent}: {end:?}");
            let state = match (sent, goes_on) {
                (false, _) => Journaled::Cancelled,
                (true, true) => Journaled::Applied,
                (true, false) => Journaled::Unchanged,
            };
            assert_eq!(rig.state(1), Some(state), "{index} {sent}");
        }
    }
}

/// Approvals and deliveries from many threads at once write once.
#[test]
fn many_approvals_at_once_save_it_once() {
    let rig = rig();
    let card = rig.card(1);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                rig.deliver(&frame(1));
                if let Approved::Run(ticket) = rig.approve(&card) {
                    rig.executor.run(&ticket, &|| {});
                    rig.executor.run(&ticket, &|| {});
                }
            });
        }
    });
    assert_eq!(
        (rig.server.writes(), rig.server.text().as_str()),
        (1, AFTER)
    );
    assert_eq!(rig.state(1), Some(Journaled::Applied));
}
