//! A WSL 2 distribution through the pinned runtime and the panel's own buttons, on Windows (Octos
//! M3b), opened directly and over SSH at once.
//!
//! `python tools/copilot_wsl_acceptance.py` makes a disposable distribution, runs this and removes
//! it. The provider is a script on loopback, and the key and every private file are synthetic. The
//! app's own functions open the workspace, change the session shown and ask Windows whether the
//! distribution runs.
//!
//! Not covered: the WebView, and with it reading the distribution's terminal.
use std::cell::Cell;

use arcnix_core::automation::copilot::wsl_testing::Disposable;
use arcnix_core::connection::wsl::profile_host;

use super::*;
use crate::automation::copilot_local;
use crate::wsl_workspace::{Operation, ResultView};

/// The same distribution, opened directly and over SSH.
const DIRECT: &str = "wsl-direct";
const SSH: &str = "wsl-ssh";
const CONSENT: &str = "Send this to the AI provider?";

struct Desktop<'a> {
    live: &'a Live,
    provider: &'a Provider,
    asked: Cell<usize>,
}

impl Desktop<'_> {
    fn ui(&self) -> &Ui {
        &self.live.bench.ui
    }

    /// Applies reports until `done`.
    fn wait(&self, what: &str, done: impl Fn(&State) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !self.ui().state.with(&done) {
            assert!(Instant::now() < deadline, "{what}");
            if let Ok(report) = self.live.reports.recv_timeout(Duration::from_millis(50)) {
                self.ui().state.revise(|s| apply(s, report));
            }
        }
    }

    /// Opens the distribution's workspace, which is shown, as the app does.
    fn open(&self, name: &str, epoch: u64) {
        let Ok(ResultView::Opened(folder, local)) = Operation::Open.run(name) else {
            panic!("the workspace opens")
        };
        assert!(local.is_some(), "as an ordinary account");
        self.ui().state.revise(|s| {
            s.epoch = epoch;
            s.wsl.directory = Some(Arc::new(folder));
            copilot_local::opened(s, local);
        });
        self.connected(DIRECT);
    }

    /// Tells the copilot what is connected now, and waits until it knows `server`.
    fn connected(&self, server: &str) {
        self.ui().sync_copilot_connections();
        self.wait("the place", |s| {
            let destination = s.copilot.destination.as_ref();
            destination.is_some_and(|d| d.identities.contains_key(server))
        });
    }

    /// Shows the other session, as choosing it in the sidebar does.
    fn show(&self, server: &str) {
        self.ui().state.revise(|s| {
            let mut session = s.parked.remove(&Some(server.to_owned())).unwrap();
            s.swap_session(&mut session);
            s.parked.insert(session.selected.clone(), session);
        });
        self.connected(server);
    }

    /// Has the model call `tool` for a message from the person.
    fn call(&self, tool: &str, args: Value) -> String {
        self.asked.set(self.asked.get() + 1);
        let id = format!("call_wsl_{}", self.asked.get());
        self.provider.queue(&id, tool, args);
        self.live.ask();
        id
    }

    fn read(&self, path: &str) -> String {
        self.call("arcnix.files.read", json!({"path": path}))
    }

    /// What the model got for the call, after its turn ended.
    fn answer(&self, id: &str) -> String {
        self.wait(id, |_| self.provider.result(id).is_some());
        settle(self.live);
        self.provider.result(id).unwrap()
    }

    /// Presses `button` on the call's card.
    fn decided(&self, id: &str, button: &str) -> String {
        self.live.until(CONSENT);
        self.live.bench.press(button);
        self.answer(id)
    }

    fn asks(&self) -> bool {
        self.live.bench.texts().iter().any(|text| text == CONSENT)
    }

    fn conversation(&self) -> Option<String> {
        let state = self.ui().state;
        state.with(|s| s.copilot_panel.conversation.clone())
    }

    /// The tools the model was offered last.
    fn offered(&self) -> Vec<String> {
        let bodies = self.provider.bodies.lock().unwrap();
        let mut tools = bodies
            .iter()
            .rev()
            .filter_map(|body| body["tools"].as_array());
        let names = tools.next().expect("tools").iter();
        let mut names: Vec<_> = names
            .filter_map(|tool| tool["function"]["name"].as_str())
            .filter_map(|name| Some(plain(name).split_once("arcnix")?.1.to_owned()))
            .collect();
        names.sort();
        names
    }

    /// Everything the provider received from the request `from` on.
    fn received(&self, from: usize) -> String {
        json!(self.provider.bodies.lock().unwrap()[from..]).to_string()
    }

    /// Sends a message about `server` in the conversation `session`, whatever the panel shows, and
    /// returns why it was refused.
    fn refused(&self, server: &str, session: Option<String>) -> String {
        let state = self.ui().state;
        let destination = state.with(|s| s.copilot.destination.clone().unwrap());
        self.live.send(Command::Send {
            server: server.into(),
            session,
            text: ASK.into(),
            expected: destination.expected(server),
            context: None,
            attachments: Vec::new(),
        });
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            match self.live.reports.recv_timeout(Duration::from_millis(50)) {
                Ok(Report::Refused { message, .. }) => return message,
                Ok(report) => state.revise(|s| apply(s, report)),
                Err(_) => {}
            }
        }
        panic!("sent, in another place's conversation")
    }
}

#[test]
#[ignore = "run tools/copilot_wsl_acceptance.py"]
fn a_distribution_is_read_with_consent_and_apart_from_ssh() {
    let given = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
    let mut wsl = Disposable::named();
    wsl.serve_ssh();
    let name = wsl.name.clone();
    let account = wsl.sh(None, "id -un", &[]);
    let home = wsl.sh(None, "cd && pwd -P", &[]);
    let [allowed, declined, private, left, stopped, over_ssh, logged] = [
        "ALLOWED", "DECLINED", "PRIVATE", "LEFT", "STOPPED", "OVERSSH", "LOGGED",
    ]
    .map(|mark| format!("SMK{mark}{}", std::process::id()));
    let file = |path: &str, mark: &str| {
        let script = r#"mkdir -p -- "$(dirname -- "$1")" && printf 'note %s\n' "$2" > "$1""#;
        let path = format!("{home}/{path}");
        wsl.sh(None, script, &[&path, mark]);
        path
    };

    let package = given("ARCNIX_TEST_OCTOS_PACKAGE");
    let provider = &Provider::start();
    let root = tempfile::tempdir().unwrap();
    let settings = root.path().join("arcnix").join("config.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let empty = SavedAs::of(&current(&settings).unwrap());
    let saved = save_settings(&settings, &empty, |ai| {
        ai.provider = "custom".into();
        ai.model = "mock-model".into();
        ai.endpoint = provider.url.clone();
    })
    .unwrap();
    let saved = SavedAs::of(&saved.settings.ai);
    save_key(&settings, &Keys, &saved, KEY, Account::Same).unwrap();

    // One distribution, saved twice: opened directly, and over SSH.
    let over = ServerProfile {
        id: SSH.into(),
        name: "Over SSH".into(),
        host: profile_host(&name).unwrap(),
        port: given("ARCNIX_TEST_WSL_PORT").parse().unwrap(),
        username: account.clone(),
        auth: AuthMethod::Password,
        wsl_distribution: Some(name.clone()),
        wsl_use_ssh: true,
        ..ServerProfile::default()
    };
    let store = ConfigStore::at(settings.clone());
    let mut config = store.load().unwrap();
    config.servers.push(ServerProfile {
        id: DIRECT.into(),
        name: "Direct".into(),
        port: 22,
        wsl_use_ssh: false,
        ..over.clone()
    });
    store.save(&config).unwrap();
    let port = over.port;
    arcnix_core::automation::copilot::wsl_testing::until("its SSH server answers", || {
        std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
    });
    let password = given("ARCNIX_TEST_WSL_PASSWORD");
    let (authenticated, _connection) = sign_in(&settings, &over, &password, 5);

    let base = root.path().join("arcnix").join("apps").join("octos");
    let component = octos::install_local(&base, Path::new(&package), || Ok(())).unwrap();
    let starter = Package::new(component.executable().to_path_buf(), "smoke")
        .with_key_relay(super::super::super::COPILOT_KEY_RELAY);
    let (inputs, reports, thread) = start_thread(&base, &settings, starter);
    let live = &Live {
        bench: crate::automation::copilot_panel::tests::Bench::new(),
        reports,
    };
    let desktop = Desktop {
        live,
        provider,
        asked: Cell::new(0),
    };
    let state = desktop.ui().state;
    // What this window's own folder is, as the panel's store has it.
    let own = {
        let folder = desktop.ui().store.path().parent().unwrap().to_owned();
        std::fs::write(folder.join("note.txt"), format!("note {private}\n")).unwrap();
        wsl.mounted(&folder.join("note.txt"))
    };
    let mut config = store.load().unwrap();
    state.revise(|s| {
        config.settings = s.config.settings.clone();
        s.config = config;
        s.selected = Some(DIRECT.into());
        s.connected = false;
        s.copilot_panel.conversation = None;
        s.copilot.commands = Some(inputs.clone());
        s.copilot.phase = Phase::Starting;
        let mut session = ServerSession::new(String::new());
        session.selected = Some(SSH.into());
        session.connected = true;
        session.epoch = 5;
        session.authenticated = Some(authenticated);
        session.copilot_panel.open = true;
        s.parked = [(Some(SSH.to_owned()), session)].into_iter().collect();
    });
    desktop.wait("the runtime", |s| s.copilot.destination.is_some());
    desktop.open(&name, 7);

    // 1. Ordinary reads: what goes by itself, and what asks first.
    let context = desktop.answer(&desktop.call("arcnix.context.get", json!({})));
    for told in [&account, &name] {
        assert!(!context.contains(told.as_str()), "{context}");
    }
    let reads = [
        "commanddraft",
        "contextget",
        "fileslist",
        "filesread",
        "serverdisks",
        "serverlogs",
        "serverprocesses",
        "terminalread",
    ];
    assert_eq!(desktop.offered(), reads);
    let disks = desktop.answer(&desktop.call("arcnix.server.disks", json!({})));
    assert!(disks.contains("partitions"), "{disks}");
    let id = desktop.call("arcnix.server.processes", json!({}));
    assert!(desktop.decided(&id, "Allow").contains("cpu_percent"));
    let path = file("docs/a.txt", &allowed);
    let id = desktop.call("arcnix.files.list", json!({"path": format!("{home}/docs")}));
    assert!(desktop.decided(&id, "Allow").contains("a.txt"));
    let id = desktop.read(&path);
    assert!(desktop.decided(&id, "Allow").contains(&allowed));
    let id = desktop.read(&file("docs/b.txt", &declined));
    desktop.decided(&id, "Decline");
    wsl.root(r#"logger -t arcnix-acceptance -- "$1""#, &[&logged]);
    let id = desktop.call("arcnix.server.logs", json!({"lines": 100}));
    assert!(
        desktop.decided(&id, "Allow").contains(&logged),
        "its journal"
    );

    // 2. A command is only suggested, also when the model asks for the tool by itself.
    let made = format!("{home}/made");
    let suggested = json!({"command": format!("touch '{made}'"), "reason": "To try."});
    desktop.answer(&desktop.call("arcnix.command.draft", suggested.clone()));
    live.until("Not run, and not waiting for approval.");
    let state_of = |path: &str| wsl.sh(None, r#"[ -e "$1" ] && echo there || echo none"#, &[path]);
    assert_eq!(state_of(&made), "none");
    assert!(!live.bench.offers("Run"));

    // 3. Protected files: no card, and nothing of them is sent.
    let credentials = file(".aws/credentials", &private);
    wsl.sh(
        None,
        r#"ln -f "$1" "$2/docs/hard"; ln -sf "$1" "$2/docs/soft""#,
        &[&credentials, &home],
    );
    let windows = tempfile::tempdir().unwrap();
    std::fs::write(windows.path().join("note.txt"), &private).unwrap();
    for path in [
        credentials,
        file(".ssh/id_ed25519", &private),
        "/etc/shadow".into(),
        own,
    ] {
        desktop.answer(&desktop.read(&path));
    }
    // Only the read itself finds out about these, before there is anything to show.
    for path in [
        format!("{home}/docs/hard"),
        format!("{home}/docs/soft"),
        wsl.mounted(&windows.path().join("note.txt")),
    ] {
        desktop.answer(&desktop.read(&path));
    }

    // 4. The same distribution over SSH is another place: its own identity, tools and
    // conversation, and neither place takes the other's.
    let direct = desktop.conversation();
    assert!(direct.is_some());
    let known = state.with(|s| s.copilot.destination.clone().unwrap().identities);
    let from = provider.bodies.lock().unwrap().len();
    // A card of the direct workspace ends when it is left.
    let waiting = desktop.read(&file("docs/c.txt", &left));
    live.until(CONSENT);
    desktop.show(SSH);
    assert!(!desktop.asks());
    assert_eq!(desktop.conversation(), None, "a conversation of its own");
    let here = state.with(|s| s.copilot.destination.clone().unwrap().identities);
    assert_ne!(here[SSH], known[DIRECT]);
    desktop.wait("the answer", |_| provider.result(&waiting).is_some());
    let since = provider.bodies.lock().unwrap().len();
    let path = file("docs/ssh.txt", &over_ssh);
    let id = desktop.read(&path);
    live.until(CONSENT);
    assert!(desktop.offered().contains(&"serverservices".to_owned()));
    // One over SSH stays while the other place is shown: that connection is still there.
    desktop.show(DIRECT);
    assert!(
        !desktop.asks(),
        "neither the SSH card nor the one that was left"
    );
    assert_eq!(desktop.conversation(), direct);
    desktop.show(SSH);
    assert!(desktop.decided(&id, "Allow").contains(&over_ssh));
    let remote = desktop.conversation();
    assert!(remote.is_some() && remote != direct);
    let sent = desktop.received(since);
    for mark in [&allowed, &logged, &left] {
        assert!(
            !sent.contains(mark.as_str()),
            "{mark} went to the other place"
        );
    }
    desktop.refused(SSH, direct.clone());
    desktop.show(DIRECT);
    desktop.refused(DIRECT, remote);
    assert!(!desktop.received(from).contains(&left));

    // 5. The distribution stops while a card waits. Allowing it sends nothing and starts nothing.
    let id = desktop.read(&file("docs/d.txt", &stopped));
    live.until(CONSENT);
    wsl.stop();
    live.bench.press("Allow");
    desktop.answer(&id);
    let runs = || arcnix_core::connection::wsl::running(&name).unwrap();
    assert!(!runs(), "allowing it started the distribution");

    // Opened again it is the same installation, and the conversation goes on. This time Arcnix
    // notices by itself that it stopped, which ends the card.
    wsl.keep();
    desktop.open(&name, 8);
    assert_eq!(desktop.conversation(), direct);
    let id = desktop.read(&format!("{home}/docs/d.txt"));
    live.until(CONSENT);
    wsl.stop();
    let deadline = Instant::now() + WAIT;
    while state.with(|s| s.copilot_local.is_some()) {
        assert!(Instant::now() < deadline, "Arcnix notices");
        copilot_local::tick(desktop.ui());
        std::thread::sleep(Duration::from_millis(200));
    }
    desktop.answer(&id);
    assert!(!desktop.asks() && !runs());

    let received = provider.received();
    for mark in [&declined, &private, &left, &stopped] {
        assert!(!received.contains(mark.as_str()), "{mark} was sent");
    }
    inputs.send(Input::Quit).unwrap();
    thread.join().unwrap();
    assert!(!runs(), "it stayed stopped");
}
