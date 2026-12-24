//! The full-application smoke test of server reads (Slice 6 review 6), Copilot Preview only.
//!
//! The app's own pieces, run together:
//! - the pinned Octos runtime (`ARCNIX_TEST_OCTOS_PACKAGE`) under the copilot thread's loop;
//! - the SSH worker authenticating to the loopback fixture (`ARCNIX_TEST_SSH_ADDR`,
//!   `ARCNIX_TEST_FIXTURE`), which registers the copilot's reader as in the app;
//! - the desktop bridge, answered through the functions the UI answers it with;
//! - consent given with the command the card's buttons send.
//!
//! A scripted provider on loopback asks for one tool per turn and keeps every request: the checks
//! read what it received. Only the synthetic key and fixture account are used; the markers are new
//! each run and appear in no prompt or argument.
//!
//! Not covered: the WebView. The test gives `terminal.js`'s reply (the native WKWebView check of
//! review 4 covers that side), and the panel is not drawn.

use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::SocketAddr;

use arcnix_core::automation::copilot::attachments::{Attachment, Source};
use arcnix_core::automation::copilot::context_block::HEADER;
use arcnix_core::automation::copilot::servers;
use arcnix_core::automation::copilot::settings::{
    Account, Expected as SavedAs, current, save_key, save_settings,
};
use arcnix_core::automation::copilot::worker::Item;
use arcnix_core::config::model::{AuthMethod, ServerProfile};
use arcnix_core::config::store::ConfigStore;
use arcnix_core::connection::host::HostOs;
use serde_json::{Value, json};

use super::*;
use crate::automation::copilot_desktop::smoke as desktop;
use crate::workers::worker::{self, Action, Request, Response, Update};

const KEY: &str = "fake-key-smoke";
/// The fixture account's synthetic password: the login secret the reader's redaction is given.
const LOGIN: &str = "arcnix-test";
const SERVER: &str = "smoke-fixture";
const ASK: &str = "Please check the server.";
const WAIT: Duration = Duration::from_secs(60);

struct Keys;
impl KeyStore for Keys {
    fn read(&self, _: &str) -> anyhow::Result<zeroize::Zeroizing<String>> {
        Ok(zeroize::Zeroizing::new(KEY.into()))
    }
    fn write(&self, _: &str, key: &str) -> anyhow::Result<()> {
        anyhow::ensure!(key == KEY, "only the fake key");
        Ok(())
    }
    fn delete(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// An OpenAI-compatible provider on loopback. Each completion with tools whose last message is
/// not a tool result calls the next queued tool, named as the request's tools name it; after a
/// tool result it answers in text. It keeps every completion's body.
struct Provider {
    url: String,
    bodies: Arc<Mutex<Vec<Value>>>,
    calls: Arc<Mutex<VecDeque<(String, String, Value)>>>,
}

use std::sync::Mutex;

#[cfg(all(feature = "copilot-local", windows))]
#[path = "copilot_smoke_wsl.rs"]
mod wsl;

/// A tool's name without separators, as any spelling of it compares.
fn plain(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase()
}

impl Provider {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let calls: Arc<Mutex<VecDeque<(String, String, Value)>>> = Arc::default();
        let (kept, queued) = (Arc::clone(&bodies), Arc::clone(&calls));
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    let _ = reader.read_line(&mut header);
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                if !line.starts_with("POST") {
                    let list = json!({"object": "list",
                        "data": [{"id": "mock-model", "object": "model"}]})
                    .to_string();
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.0 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{list}",
                            list.len()
                        )
                        .as_bytes(),
                    );
                    continue;
                }
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                kept.lock().unwrap().push(body.clone());
                let tools: Vec<&str> = body["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|tool| tool["function"]["name"].as_str())
                    .collect();
                let last = body["messages"]
                    .as_array()
                    .and_then(|messages| messages.last())
                    .and_then(|message| message["role"].as_str())
                    .unwrap_or_default();
                let delta = if tools.is_empty() || last == "tool" {
                    None
                } else {
                    queued.lock().unwrap().pop_front()
                }
                .and_then(|(id, want, args)| {
                    // With a `!`, one it was offered earlier will do, as in a model's memory.
                    let earlier = kept.lock().unwrap();
                    let earlier = earlier.iter().filter(|_| want.starts_with('!'));
                    let earlier = earlier.flat_map(|body| body["tools"].as_array());
                    let name = tools
                        .iter()
                        .copied()
                        .chain(
                            earlier
                                .flatten()
                                .filter_map(|tool| tool["function"]["name"].as_str()),
                        )
                        .find(|name| plain(name).ends_with(&plain(&want)))?;
                    Some(
                        json!({"role": "assistant", "tool_calls": [{"index": 0, "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": args.to_string()}}]}),
                    )
                });
                let (delta, finish) = match delta {
                    Some(delta) => (delta, "tool_calls"),
                    None => (json!({"role": "assistant", "content": "Done."}), "stop"),
                };
                let chunk = |delta: Value, finish: Value| {
                    json!({"id": "smoke", "object": "chat.completion.chunk", "model": "mock-model",
                        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
                };
                let tail = json!({"id": "smoke", "object": "chat.completion.chunk",
                    "model": "mock-model", "choices": [],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}});
                let events = format!(
                    "data: {}\n\ndata: {}\n\ndata: {tail}\n\ndata: [DONE]\n\n",
                    chunk(delta, Value::Null),
                    chunk(json!({}), finish.into())
                );
                let _ = stream.write_all(
                    format!("HTTP/1.0 200 OK\r\ncontent-type: text/event-stream\r\n\r\n{events}")
                        .as_bytes(),
                );
            }
        });
        Self { url, bodies, calls }
    }

    fn queue(&self, id: &str, tool: &str, args: Value) {
        self.calls
            .lock()
            .unwrap()
            .push_back((id.into(), tool.into(), args));
    }

    /// Everything it received, as text.
    fn received(&self) -> String {
        self.bodies
            .lock()
            .unwrap()
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The tool result it received for call `id`, as the model reads it.
    fn result(&self, id: &str) -> Option<String> {
        self.bodies.lock().unwrap().iter().find_map(|body| {
            body["messages"].as_array()?.iter().find_map(|message| {
                (message["role"] == "tool" && message["tool_call_id"] == id).then(|| match &message
                    ["content"]
                {
                    Value::String(text) => text.clone(),
                    Value::Array(parts) => parts
                        .iter()
                        .filter_map(|part| part["text"].as_str())
                        .collect::<Vec<_>>()
                        .join(""),
                    other => other.to_string(),
                })
            })
        })
    }
}

/// The app's side: the thread's reports, the latest views, and the UI state the desktop bridge
/// is answered from.
struct App {
    inputs: Sender<Input>,
    reports: Receiver<Report>,
    views: HashMap<String, View>,
    destination: Option<Destination>,
    state: State,
    terminal: Vec<String>,
    /// What the next message carries, as the composer's chips would.
    attachments: Vec<Attachment>,
}

impl App {
    /// One step: answers a desktop read waiting, then takes one report.
    fn pump(&mut self) -> Option<Report> {
        let lines = self.terminal.clone();
        desktop::answer_next(&self.state, Duration::ZERO, &move |request, _| {
            json!({"request": request, "lines": lines, "before": ["$ history | tail -1"]})
                .to_string()
        });
        let report = self.reports.recv_timeout(Duration::from_millis(20)).ok()?;
        match &report {
            Report::Views(views) => {
                for (session, view) in views {
                    self.views.insert(session.clone(), view.clone());
                }
            }
            Report::Destination(destination) => self.destination.clone_from(destination),
            Report::Refused { message, .. } => panic!("refused: {message}"),
            _ => {}
        }
        Some(report)
    }

    fn until<T>(
        &mut self,
        what: &str,
        mut found: impl FnMut(&Self, Option<&Report>) -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            let report = self.pump();
            if let Some(value) = found(self, report.as_ref()) {
                return value;
            }
        }
        panic!("timed out waiting for {what}")
    }

    fn ended(&self, session: Option<&String>) -> usize {
        session
            .and_then(|session| self.views.get(session))
            .map_or(0, |view| {
                view.items
                    .iter()
                    .filter(|item| matches!(item, Item::Ended { .. }))
                    .count()
            })
    }
}

/// Every file under `root` of at most 16 MiB, the runtime's binary left out.
fn walk(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file()
                && entry
                    .metadata()
                    .is_ok_and(|meta| meta.len() <= 16 * 1024 * 1024)
            {
                files.push(entry.path());
            }
        }
    }
    files
}

/// The copilot's thread, as `run` starts it, with Preview's reader: its inputs, its reports, and
/// the thread to join after `Input::Quit`.
fn start_thread(
    base: &Path,
    settings: &Path,
    starter: Package,
) -> (Sender<Input>, Receiver<Report>, std::thread::JoinHandle<()>) {
    let (inputs, received) = mpsc::channel();
    let (reports, taken) = mpsc::channel();
    let loop_inputs = inputs.clone();
    let (base, settings) = (base.to_path_buf(), settings.to_path_buf());
    let thread = std::thread::spawn(move || {
        let layout = Layout::open(&base).unwrap();
        let owner = Owner::acquire(&layout).unwrap().unwrap();
        let tools = super::super::copilot_reads::tool_host();
        let supervisor = Supervisor::new(owner, settings, Keys, starter, tools)
            .with_any_provider()
            .with_changes(super::super::COPILOT_TASKS)
            .with_commands(super::super::COPILOT_COMMANDS)
            .with_edits(super::super::COPILOT_EDITS)
            .with_locals(super::super::copilot_local::LOCAL)
            .with_local_commands(super::super::copilot_local::commands());
        serve(&base, supervisor, &loop_inputs, &received, &|report| {
            let _ = reports.send(report);
        });
    });
    (inputs, taken, thread)
}

/// One turn: the provider calls `tool` with `args`; a consent card, if one opens, is answered
/// with `decide`. Returns the card and what the provider received as the tool's result.
fn turn(
    app: &mut App,
    provider: &Provider,
    session: &mut Option<String>,
    id: &str,
    tool: &str,
    args: Value,
    decide: Option<bool>,
) -> (Option<CardView>, String) {
    provider.queue(id, tool, args);
    let before = app.ended(session.as_ref());
    let expected = app
        .destination
        .as_ref()
        .expect("a destination")
        .expected(SERVER);
    // The context block the panel would send (F1), built from the UI state as the panel does.
    let context = expected.identity.as_ref().and_then(|identity| {
        crate::automation::copilot_desktop::message_context(&app.state, SERVER, identity)
    });
    app.inputs
        .send(Input::Command(
            Command::Send {
                server: SERVER.into(),
                session: session.clone(),
                text: ASK.into(),
                expected,
                context: context.map(Box::new),
                attachments: std::mem::take(&mut app.attachments),
            },
            0,
        ))
        .unwrap();
    if session.is_none() {
        *session = Some(app.until("the conversation", |_, report| match report {
            Some(Report::Shown { session, .. }) => Some(session.clone()),
            _ => None,
        }));
    }
    let shown = session.clone().unwrap();
    let card = decide.map(|allow| {
        let card = app.until("a consent card", |app, _| {
            app.views.get(&shown)?.cards.first().cloned()
        });
        assert!(
            provider.result(id).is_none(),
            "{tool}: nothing is sent before the person decides"
        );
        app.inputs
            .send(Input::Command(
                Command::Decide {
                    call_id: card.call_id.clone(),
                    allow,
                },
                0,
            ))
            .unwrap();
        card
    });
    if decide.is_none() {
        assert!(
            app.views
                .get(&shown)
                .is_none_or(|view| view.cards.is_empty()),
            "{tool}: no card"
        );
    }
    app.until("the turn's end", |app, _| {
        (app.ended(Some(&shown)) > before).then_some(())
    });
    let outcome = app.views[&shown]
        .items
        .iter()
        .rev()
        .find_map(|item| match item {
            Item::Ended { outcome, .. } => Some(outcome.clone()),
            _ => None,
        });
    assert_eq!(outcome.as_deref(), Some("completed"), "{tool}");
    let result = provider
        .result(id)
        .unwrap_or_else(|| panic!("{tool}: the provider received no result"));
    (card, result)
}

/// What the model receives of an allowed card: its content exactly, except that the pinned
/// runtime masks runs of 64 or more hexadecimal digits as `[hex-redacted]` before the provider sees
/// them. It may only take away: any other difference fails.
fn as_the_runtime_sends(card: &str) -> String {
    let mut out = String::new();
    let mut run = String::new();
    for c in card.chars().chain(std::iter::once('\0')) {
        if c.is_ascii_hexdigit() {
            run.push(c);
            continue;
        }
        if run.len() >= 64 {
            out.push_str("[hex-redacted]");
        } else {
            out.push_str(&run);
        }
        run.clear();
        if c != '\0' {
            out.push(c);
        }
    }
    out
}

/// An automatic response holds something, and none of the paths [`originals`] finds.
fn assert_no_paths(tool: &str, result: &str) {
    let mut paths = HashSet::new();
    originals(&serde_json::from_str(result).unwrap(), &mut paths);
    assert!(paths.is_empty(), "{tool} sent {paths:?}: {result}");
}

/// Path-like values an automatic response must not carry.
fn originals(value: &Value, into: &mut HashSet<String>) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                let named = matches!(
                    key.as_str(),
                    "path" | "mounts" | "source" | "target" | "program" | "pool" | "stores"
                );
                match value {
                    Value::String(text) if named && text.contains('/') && text != "/" => {
                        into.insert(text.clone());
                    }
                    Value::Array(items) if named => {
                        for item in items {
                            if let Some(text) = item.as_str()
                                && text.contains('/')
                                && text != "/"
                            {
                                into.insert(text.to_owned());
                            }
                        }
                    }
                    _ => originals(value, into),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| originals(item, into)),
        _ => {}
    }
}

fn fixture() -> (SocketAddr, PathBuf) {
    let addr: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")
        .expect("start the loopback fixture and set ARCNIX_TEST_SSH_ADDR")
        .parse()
        .unwrap();
    assert!(addr.ip().is_loopback(), "the fixture must be loopback-only");
    let ready = std::env::var("ARCNIX_TEST_FIXTURE").expect("set ARCNIX_TEST_FIXTURE");
    let ready: Value = serde_json::from_slice(&std::fs::read(ready).unwrap()).unwrap();
    (addr, PathBuf::from(ready["root"].as_str().unwrap()))
}

fn receive(responses: &async_channel::Receiver<Response>) -> Response {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match responses.try_recv() {
            Ok(response) => return response,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => panic!("worker: {error}"),
        }
    }
}

/// The context blocks in what the provider received, each from its header to the end of its
/// fields (F1).
fn blocks_in(received: &str) -> Vec<&str> {
    received
        .match_indices(HEADER)
        .map(|(at, _)| {
            let rest = &received[at..];
            &rest[..rest.find('}').map_or(rest.len(), |end| end + 1)]
        })
        .collect()
}

/// Saves the fixture server.
fn save_server(path: &Path, profile: &ServerProfile, fingerprint: &str) {
    let store = ConfigStore::at(path.to_path_buf());
    let mut config = store.load().unwrap();
    if config
        .trusted_fingerprint(&profile.host, profile.port)
        .is_none()
    {
        config
            .trust_host(&profile.host, profile.port, fingerprint)
            .unwrap();
    }
    config.servers.retain(|saved| saved.id != profile.id);
    config.servers.push(profile.clone());
    store.save(&config).unwrap();
}

/// This Mac through the pinned runtime (M3b): the tools the provider is offered, what goes without
/// asking, what asks first, what is never read, and that leaving the desktop ends a waiting card.
#[cfg(all(feature = "copilot-local", target_os = "macos"))]
#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_PACKAGE"]
fn this_mac_is_read_through_the_runtime_with_consent() {
    use arcnix_core::automation::copilot::locals::Local;

    use super::super::copilot_local;

    let package =
        std::env::var_os("ARCNIX_TEST_OCTOS_PACKAGE").expect("set ARCNIX_TEST_OCTOS_PACKAGE");
    let home = tempfile::tempdir().unwrap();
    // By its real name: /var is a link.
    let root = std::fs::canonicalize(home.path()).unwrap();
    let [allowed, declined, private, left] =
        ["ALLOWED", "DECLINED", "PRIVATE", "LEFT"].map(|m| format!("SMK{m}{}", std::process::id()));
    let file = |path: &str, text: &str| -> String {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("note {text}\n")).unwrap();
        path.to_string_lossy().into_owned()
    };
    let provider = Provider::start();
    let settings = root.join("arcnix").join("config.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let saved = save_settings(
        &settings,
        &SavedAs::of(&current(&settings).unwrap()),
        |ai| {
            ai.provider = "custom".into();
            ai.model = "mock-model".into();
            ai.endpoint = provider.url.clone();
        },
    )
    .unwrap();
    let route = SavedAs::of(&saved.settings.ai);
    save_key(&settings, &Keys, &route, KEY, Account::Same).unwrap();

    let local = Local::this_computer().expect("this Mac").in_mode(true);
    let account = local.account.clone();
    let mut state = State::new(
        ConfigStore::at(settings.clone()).load().unwrap(),
        String::new(),
        String::new(),
    );
    state.selected = Some(SERVER.into());
    state.local_desktop = Some(crate::local_desktop::Target::Native);
    state.epoch = 7;
    state.connected = true;
    copilot_local::opened(&mut state, Some(local.clone()));
    let store = ConfigStore::at(settings.clone());
    let current = Mutex::new(None);
    let register = |state: &State| {
        copilot_local::register(&current, state, |s| copilot_local::guard(&store, s));
    };
    register(&state);

    let base = root.join("arcnix").join("apps").join("octos");
    let component = octos::install_local(&base, Path::new(&package), || Ok(())).unwrap();
    let starter = Package::new(component.executable().to_path_buf(), "smoke")
        .with_key_relay(super::super::COPILOT_KEY_RELAY);
    let (inputs, reports, thread) = start_thread(&base, &settings, starter);
    let mut app = App {
        inputs,
        reports,
        views: HashMap::new(),
        destination: None,
        state,
        terminal: Vec::new(),
        attachments: Vec::new(),
    };
    let up = |generation| Command::Connected {
        server: SERVER.into(),
        generation,
        authenticated: generation.map(|_: u64| local.identity(SERVER)),
    };
    let place = Command::Local {
        server: SERVER.into(),
        local: local.clone(),
    };
    for command in [place, up(Some(7))] {
        app.inputs.send(Input::Command(command, 0)).unwrap();
    }
    app.until("the local place", |app, _| {
        let known = &app.destination.as_ref()?.identities;
        known.contains_key(SERVER).then_some(())
    });

    let mut session = None;
    let mut calls = 0;
    let mut ask = |app: &mut App, session: &mut Option<String>, tool: &str, args, decide| {
        calls += 1;
        let id = format!("call_mac_{calls}");
        turn(app, &provider, session, &id, tool, args, decide)
    };
    let (_, context) = ask(
        &mut app,
        &mut session,
        "arcnix.context.get",
        json!({}),
        None,
    );
    assert!(!context.contains(&account), "{context}");
    let offered: Vec<String> = {
        let bodies = provider.bodies.lock().unwrap();
        let tools = bodies.last().unwrap()["tools"].as_array().unwrap().clone();
        let names = tools.iter().filter_map(|t| t["function"]["name"].as_str());
        let mut names: Vec<String> = names
            .map(plain)
            .filter(|name| name.contains("arcnix"))
            .collect();
        names.sort();
        names
    };
    let mut expected = vec![
        "arcnixcommanddraft",
        "arcnixcontextget",
        "arcnixfileslist",
        "arcnixfilesread",
        "arcnixserverdisks",
        "arcnixserverlogs",
        "arcnixserverprocesses",
        "arcnixterminalread",
    ];
    if super::super::COPILOT_LOCAL_COMMANDS {
        expected.insert(7, "arcnixserverrun");
    }
    assert_eq!(
        offered
            .iter()
            .map(|name| &name[name.find("arcnix").unwrap()..])
            .collect::<Vec<_>>(),
        expected
    );
    let (_, disks) = ask(
        &mut app,
        &mut session,
        "arcnix.server.disks",
        json!({}),
        None,
    );
    assert!(
        disks.contains("partitions") && !disks.contains("/dev/disk"),
        "{disks}"
    );
    // Unlike a server's, the list of what runs here asks first.
    let (card, processes) = ask(
        &mut app,
        &mut session,
        "arcnix.server.processes",
        json!({}),
        Some(true),
    );
    assert_eq!(card.unwrap().account, account);
    // Not printed when it fails: it is this Mac's own list.
    let told = processes.contains("cpu_percent") && !processes.contains("/Users/");
    assert!(told, "the process list");

    let read = |path: &str| json!({"path": path});
    let path = file("docs/a.txt", &allowed);
    let (_, sent) = ask(
        &mut app,
        &mut session,
        "arcnix.files.read",
        read(&path),
        Some(true),
    );
    assert!(sent.contains(&allowed), "{sent}");
    let path = file("docs/b.txt", &declined);
    ask(
        &mut app,
        &mut session,
        "arcnix.files.read",
        read(&path),
        Some(false),
    );
    // Credentials and Arcnix's own files are not even shown to the person.
    std::os::unix::fs::symlink(root.join("arcnix"), root.join("docs/link")).unwrap();
    file("arcnix/note.txt", &private);
    for path in [
        file(".aws/credentials", &private),
        file("arcnix/note.txt", &private),
        root.join("ARCNIX/note.txt").to_string_lossy().into_owned(),
        root.join("docs/link/note.txt")
            .to_string_lossy()
            .into_owned(),
        settings.to_string_lossy().into_owned(),
    ] {
        ask(
            &mut app,
            &mut session,
            "arcnix.files.read",
            read(&path),
            None,
        );
    }

    // The desktop is left while a card waits: the card ends, and nothing of it is sent.
    let path = file("docs/c.txt", &left);
    provider.queue("call_mac_left", "arcnix.files.read", read(&path));
    let shown = session.clone().unwrap();
    let expected = app.destination.as_ref().unwrap().expected(SERVER);
    let message = Command::Send {
        server: SERVER.into(),
        session: session.clone(),
        text: ASK.into(),
        expected,
        context: None,
        attachments: Vec::new(),
    };
    app.inputs.send(Input::Command(message, 0)).unwrap();
    app.until("the card", |app, _| {
        app.views.get(&shown)?.cards.first().cloned()
    });
    app.state.connected = false;
    register(&app.state);
    app.inputs.send(Input::Command(up(None), 0)).unwrap();
    app.until("the card's end", |app, _| {
        app.views.get(&shown)?.cards.is_empty().then_some(())
    });
    app.until("the answer", |_, _| provider.result("call_mac_left"));

    let received = provider.received();
    for mark in [&declined, &private, &left] {
        assert!(!received.contains(mark.as_str()), "{mark} was sent");
    }

    // Delete all copilot data: with the runtime running it is refused, and afterwards nothing of
    // the conversation is left on disk.
    let kept = || {
        let found = std::process::Command::new("/usr/bin/grep")
            .args(["-rlF", &allowed])
            .arg(&base)
            .output()
            .unwrap();
        !found.stdout.is_empty()
    };
    assert!(kept(), "the conversation is on disk");
    assert!(super::super::copilot_data::delete(&base).is_err());
    assert!(kept());
    app.inputs.send(Input::DeleteAll).unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        let report = app
            .reports
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the deletion result");
        if let Report::Deleted(result) = report {
            result.expect("the copilot thread deletes the data");
            break;
        }
    }
    thread.join().unwrap();
    assert!(!kept());
    assert!(octos::installed(&base).is_some(), "the runtime stays");
}

/// M3b, step 4, from end to end but for the WebView: the scripted model asks to run commands on
/// this Mac through the pinned runtime, and the panel's own buttons answer. The commands really
/// run, and only touch the test's own folder.
#[cfg(all(
    feature = "copilot-local",
    feature = "copilot-local-commands",
    target_os = "macos"
))]
#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_PACKAGE"]
fn a_command_runs_on_this_mac_from_the_panel() {
    use arcnix_core::automation::copilot::locals::Local;

    use super::super::copilot_local;

    let package = std::env::var_os("ARCNIX_TEST_OCTOS_PACKAGE").expect("set it");
    let provider = &Provider::start();
    let home = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(home.path()).unwrap();
    let settings = root.join("arcnix").join("config.json");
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
    let base = root.join("arcnix").join("apps").join("octos");
    let component = octos::install_local(&base, Path::new(&package), || Ok(())).unwrap();
    let starter = Package::new(component.executable().to_path_buf(), "smoke")
        .with_key_relay(super::super::COPILOT_KEY_RELAY);
    let (inputs, reports, thread) = start_thread(&base, &settings, starter);
    let live = &Live {
        bench: crate::automation::copilot_panel::tests::Bench::new(),
        reports,
    };
    let state = live.bench.ui.state;
    let local = Local::this_computer().expect("this Mac").in_mode(true);
    let mut config = ConfigStore::at(settings.clone()).load().unwrap();
    state.revise(|s| {
        config.settings = s.config.settings.clone();
        s.config = config;
        s.selected = Some(SERVER.into());
        s.local_desktop = Some(crate::local_desktop::Target::Native);
        s.epoch = 7;
        s.connected = true;
        copilot_local::opened(s, Some(local.clone()));
        s.copilot_panel.conversation = None;
        s.copilot.commands = Some(inputs.clone());
        s.copilot.phase = Phase::Starting;
    });
    let store = ConfigStore::at(settings.clone());
    let registered = Mutex::new(None);
    // As the app does it when the desktop is shown or left.
    let show = |connected: bool| {
        state.revise(|s| s.connected = connected);
        state
            .with(|s| copilot_local::register(&registered, s, |s| copilot_local::guard(&store, s)));
        live.send(Command::Connected {
            server: SERVER.into(),
            generation: connected.then_some(7),
            authenticated: connected.then(|| local.identity(SERVER)),
        });
    };
    let deadline = Instant::now() + WAIT;
    while state.with(|s| s.copilot.destination.is_none()) {
        assert!(Instant::now() < deadline, "the runtime");
        if let Ok(report) = live.reports.recv_timeout(Duration::from_millis(50)) {
            state.revise(|s| apply(s, report));
        }
    }
    live.send(Command::Local {
        server: SERVER.into(),
        local: local.clone(),
    });
    show(true);
    let known = || {
        state.with(|s| {
            let destination = s.copilot.destination.as_ref();
            destination.is_some_and(|d| d.identities.contains_key(SERVER))
        })
    };
    while !known() {
        assert!(Instant::now() < deadline, "the local place");
        if let Ok(report) = live.reports.recv_timeout(Duration::from_millis(50)) {
            state.revise(|s| apply(s, report));
        }
    }

    let count = root.join("count");
    let ran = || std::fs::read_to_string(&count).map_or(0, |text| text.lines().count());
    let counted = format!("echo ran >> '{}'; ", count.display());
    let queue = |id: &str, command: String| {
        let args = json!({"command": command, "reason": format!("Reason {id}.")});
        provider.queue(id, "arcnix.server.run", args);
    };

    // Declined: nothing runs. The card says where it would, and what it could reach.
    queue("call_declined", format!("{counted}true"));
    live.ask();
    live.until("Reason call_declined.");
    live.until("Run this command?");
    live.until(&format!(
        "{} · This computer · Time limit 30 s",
        local.account
    ));
    live.until("Runs as your user account on this computer, without a sandbox. It can do whatever your account and Arcnix's macOS permissions allow: read, change, delete or send your files, Arcnix's own data and saved keys.");
    assert_eq!(ran(), 0, "the card runs nothing");
    live.bench.press("Decline");
    live.until("You declined it. Nothing ran.");
    settle(live);

    // Approved with several presses: it ran once, and its output is here only. Neither the
    // runtime's environment nor the output has the provider key, wherever the command found it.
    let marker = format!("OUTPUT{}", std::process::id());
    let kept = root.join("key");
    std::fs::write(&kept, format!("{KEY}\n")).unwrap();
    queue(
        "call_approved",
        format!(
            "{counted}echo {marker}; cat '{}'; own=$(ps eww -x -o command= | grep -v grep | grep -F '{1}' | grep -e 'serve --stdio'); echo \"runtimes=$(echo $own | grep -c octos) with-key=$(echo $own | grep -c -F -- $(cat '{0}'))\" >&2; exit 3",
            kept.display(),
            base.display()
        ),
    );
    live.ask();
    live.until("Reason call_approved.");
    live.until("Run this command?");
    for _ in 0..3 {
        live.bench.press("Run");
    }
    live.until("Failed");
    live.until(&format!("{marker}\n[redacted]"));
    settle(live);
    assert_eq!(ran(), 1);
    let receipt = provider.result("call_approved").expect("a receipt");
    assert!(receipt.contains("\"exit_code\":3"), "{receipt}");
    let received = provider.received();
    assert!(!received.contains("[redacted]"), "the output stays here");
    live.until("runtimes=1 with-key=0");

    // Asked for as administrator: no card, and the model is told to suggest it instead.
    queue("call_admin", format!("{counted}sudo -n true"));
    live.ask();
    let deadline = Instant::now() + WAIT;
    while provider.result("call_admin").is_none() {
        assert!(Instant::now() < deadline, "an answer");
        std::thread::sleep(Duration::from_millis(20));
    }
    settle(live);
    let answer = provider.result("call_admin").unwrap();
    assert!(answer.contains("administrator_unavailable"), "{answer}");
    assert!(!live.bench.offers("Run"));
    assert_eq!(ran(), 1);

    // Stopped: everything it started ends, and its outcome is unknown.
    queue("call_stopped", format!("{counted}echo half; sleep 60"));
    live.ask();
    live.until("Reason call_stopped.");
    live.until("Run this command?");
    live.bench.press("Run");
    live.until("Running on this computer.");
    while ran() < 2 {
        std::thread::sleep(Duration::from_millis(20));
    }
    live.bench.press("Stop");
    live.until("Outcome unknown");
    settle(live);
    let answer = provider.result("call_stopped").unwrap();
    assert!(answer.contains("outcome_unknown"), "{answer}");

    // The desktop is left while a card waits: it ends, and coming back revives nothing.
    queue("call_left", format!("{counted}true"));
    live.ask();
    live.until("Reason call_left.");
    live.until("Run this command?");
    show(false);
    live.until("You left this computer's desktop, or the settings or the copilot changed first. Nothing ran.");
    show(true);
    live.bench.press("Run");
    settle(live);
    assert_eq!(ran(), 2);

    // The desktop's Read-only mode, first while a card waits: the card ends, the conversation goes
    // on with reads and suggestions, and neither offers a command. Read-write brings back the tool
    // and not the card.
    let mode = |read_write: bool| {
        use crate::local_desktop::Target;
        let commands = state.revise(|s| {
            s.local_desktop = Some(if read_write {
                Target::Native
            } else {
                Target::ReadOnlyHost
            });
            s.parked.clear();
            super::connection_changes(s)
        });
        state
            .with(|s| copilot_local::register(&registered, s, |s| copilot_local::guard(&store, s)));
        assert!(matches!(commands.first(), Some(Command::Local { .. })));
        commands.into_iter().for_each(|command| live.send(command));
    };
    let offered = || {
        let bodies = provider.bodies.lock().unwrap();
        let with_tools = bodies
            .iter()
            .rev()
            .find_map(|body| body["tools"].as_array());
        let tools = with_tools.expect("a request with tools");
        let mut names = tools.iter().filter_map(|t| t["function"]["name"].as_str());
        names.any(|name| plain(name).contains("arcnixserverrun"))
    };
    let answered = |id: &str| {
        let deadline = Instant::now() + WAIT;
        while provider.result(id).is_none() {
            assert!(Instant::now() < deadline, "an answer to {id}");
            std::thread::sleep(Duration::from_millis(20));
        }
        settle(live);
        provider.result(id).unwrap()
    };
    mode(true);
    queue("call_mode", format!("{counted}true"));
    live.ask();
    live.until("Reason call_mode.");
    live.until("Run this command?");
    assert!(offered());
    let conversation = state.with(|s| s.copilot_panel.conversation.clone());
    mode(false);
    answered("call_mode");
    live.until("You left this computer's desktop, or the settings or the copilot changed first. Nothing ran.");
    assert!(!live.bench.offers("Run"));
    let args = json!({"command": format!("{counted}true"), "reason": "From memory."});
    provider.queue("call_read_only", "!arcnix.server.run", args);
    live.ask();
    let refused = answered("call_read_only");
    assert!(!refused.contains("exit_code"), "{refused}");
    assert!(!offered() && !live.bench.offers("Run"));
    provider.queue("call_ro_disks", "arcnix.server.disks", json!({}));
    live.ask();
    assert!(answered("call_ro_disks").contains("partitions"));
    let draft = json!({"command": "uptime", "reason": "To see the load."});
    provider.queue("call_ro_draft", "arcnix.command.draft", draft);
    live.ask();
    answered("call_ro_draft");
    live.until("Not run, and not waiting for approval.");
    let same = state.with(|s| s.copilot_panel.conversation == conversation);
    assert!(same, "the conversation goes on");
    mode(true);
    settle(live);
    assert!(!live.bench.offers("Run"));
    assert_eq!(ran(), 2, "nothing ran in Read-only mode");
    queue("call_read_write", format!("{counted}true"));
    live.ask();
    live.until("Reason call_read_write.");
    live.until("Run this command?");
    live.bench.press("Run");
    assert!(answered("call_read_write").contains("exit_code"));
    assert_eq!(ran(), 3);

    // The activity log: how each ended here, and nothing of what it was.
    live.bench.press("Activity log");
    for line in [
        "What the copilot asked to do on this computer in the last 7 days. Arcnix keeps when it asked, when you approved it and how it ended, never the command, file, content or output.",
        "Not approved. Nothing ran.",
        "Outcome unknown. It may have taken effect in full or in part. Check it on this computer.",
    ] {
        live.until(line);
    }
    live.bench.press("Close activity log");

    // A command that writes to Arcnix's own settings: the copilot stops, says what changed, and
    // starts again only when the person asks for it.
    live.bench.press("New conversation");
    queue(
        "call_meddles",
        format!("{counted}echo >> '{}'", settings.display()),
    );
    live.ask();
    live.until("Reason call_meddles.");
    live.until("Run this command?");
    live.bench.press("Run");
    let alarm = "The copilot stopped: while a command ran on this computer, something other than this Arcnix window changed the settings, servers and trusted host keys. Check that before you restart the copilot.";
    live.until(alarm);
    assert_eq!(ran(), 4);
    inputs
        .send(Input::Advance(Duration::from_secs(60)))
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    live.until(alarm);
    // Closing and opening the panel, or Ask Copilot, starts nothing and hides nothing.
    let runtimes = || {
        let listed = std::process::Command::new("/bin/ps")
            .args(["-x", "-o", "command="])
            .output()
            .unwrap();
        let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
        let ours =
            |line: &&str| line.contains(&*base.to_string_lossy()) && line.contains("serve --stdio");
        listed.lines().filter(ours).count()
    };
    assert_eq!(runtimes(), 0, "stopped");
    for _ in 0..2 {
        live.bench.ui.toggle_copilot();
        assert!(!state.with(|s| s.copilot_panel.open));
        live.bench.ui.toggle_copilot();
        std::thread::sleep(Duration::from_millis(700));
        live.until(alarm);
    }
    live.bench.ui.toggle_copilot();
    let logs = arcnix_core::automation::copilot::attachments::Source::Logs;
    live.bench.ui.ask_copilot(logs, "Log", Ok("a line".into()));
    std::thread::sleep(Duration::from_millis(700));
    live.until(alarm);
    assert_eq!(runtimes(), 0, "still stopped");
    live.bench.press("Restart");
    let deadline = Instant::now() + WAIT;
    while state.with(|s| s.copilot.phase != Phase::Running) {
        assert!(Instant::now() < deadline, "it starts again");
        if let Ok(report) = live.reports.recv_timeout(Duration::from_millis(50)) {
            state.revise(|s| apply(s, report));
        }
    }
    assert!(!live.bench.texts().iter().any(|line| line == alarm));

    inputs.send(Input::Quit).unwrap();
    thread.join().unwrap();
    // The journal has how each ended, and nothing of what it was.
    let journal = std::fs::read_to_string(base.join("journal").join("commands.jsonl")).unwrap();
    for never in [marker.as_str(), "echo", "Reason", KEY] {
        assert!(!journal.contains(never), "{never}");
    }
}

/// The UI as it is with the fixture server selected and connected at `epoch`, its terminal tab 1
/// shown, from the settings at `path`.
fn ui_state(path: &Path, epoch: u64, authenticated: &Identity) -> State {
    let config = ConfigStore::at(path.to_path_buf()).load().unwrap();
    let mut state = State::new(config, String::new(), String::new());
    state.selected = Some(SERVER.into());
    state.connected = true;
    state.epoch = epoch;
    state.authenticated = Some(authenticated.clone());
    state.remote_path = "/srv".into();
    state.remote_ready = true;
    state.workspace_page = WorkspacePage::Terminal;
    state.metrics.remote_platform = Some(HostOs::Linux);
    state.terminal.add_tab_for_test(1, false);
    state
}

/// The connected fixture server a proposal is checked on.
#[cfg(feature = "copilot-tasks")]
struct Fixture<'a> {
    settings: &'a Path,
    root: &'a Path,
    profile: &'a ServerProfile,
    fingerprint: &'a str,
    epoch: u64,
    authenticated: &'a Identity,
}

/// The conversation's task proposal, and whether the copilot's thread withdrew it.
#[cfg(feature = "copilot-tasks")]
fn proposed(
    app: &App,
    session: &str,
) -> Option<(
    arcnix_core::automation::copilot::executor::TaskProposal,
    bool,
)> {
    app.views[session].items.iter().find_map(|item| match item {
        Item::Task {
            proposal,
            withdrawn,
        } => Some(((**proposal).clone(), *withdrawn)),
        _ => None,
    })
}

/// The real proposal through the window's registry: offered, reviewed and
/// checked on its own server by the task worker, which submits only once told to start. The
/// fixture records each server task launched. Then a reconnect, or another account, expires it for
/// good, and the copilot's thread withdraws it.
#[cfg(feature = "copilot-tasks")]
fn proposal_checks(app: &mut App, session: &str, fixture: &Fixture<'_>) {
    use crate::copilot_tasks::{self as tasks, Key, Shown};
    use crate::workers::batch_worker::{self, Event, Target};

    let (proposal, withdrawn) = proposed(app, session).expect("the proposal is shown");
    assert!(!withdrawn && proposal.administrator);
    assert_eq!(
        (
            proposal.identity.server.as_str(),
            proposal.identity.account.as_str(),
            proposal.identity.ssh_generation,
            proposal.identity.authenticated.as_ref(),
        ),
        (
            SERVER,
            "arcnix",
            Some(fixture.epoch),
            Some(fixture.authenticated)
        )
    );
    let mut state = app.state.clone();
    state.copilot.views = Arc::new(app.views.clone());
    state.copilot.destination = app.destination.clone();
    tasks::observe(&mut state);
    let key = Key::of(&proposal);
    let live = state.clone();
    assert_eq!(tasks::shown(&state, &key), Shown::NotRun);
    let template = tasks::begin_review(&mut state, &key).unwrap();
    assert_eq!(template.only_target(), Some(SERVER));
    state.dialog = Some(crate::Dialog::ScriptRun);
    state.scripts.proposal = Some(key.clone());
    state.scripts.template = Some(template.clone());
    let only = HashSet::from([SERVER.to_owned()]);
    assert_eq!(
        tasks::check_targets(&state, &key, &only, &proposal.script).unwrap(),
        SERVER
    );
    assert!(tasks::dialog_privilege(&state).contains("administrator"));

    // Check targets, by the worker the task dialog uses: nothing is launched until its start, and
    // a check ended without one launches nothing.
    std::fs::write(fixture.root.join("trace-task-queries"), "").unwrap();
    let launched = || -> Vec<String> {
        std::fs::read_to_string(fixture.root.join("task-launches.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let launch: Value = serde_json::from_str(line).unwrap();
                launch["id"].as_str().unwrap().to_owned()
            })
            .collect()
    };
    let before = launched();
    for start in [false, true] {
        let task = arcnix_core::config::model::new_id();
        let (events, received) = async_channel::unbounded();
        let controller = batch_worker::start(
            task.clone(),
            template.clone(),
            vec![Target {
                profile: fixture.profile.clone(),
                fingerprint: fixture.fingerprint.to_owned(),
                secret: zeroize::Zeroizing::new(LOGIN.into()),
                sudo: zeroize::Zeroizing::new("fixture-admin-secret".into()),
            }],
            1,
            events,
        );
        let mut runs_as = None;
        let mut until = |what: &str, done: &dyn Fn(&Event) -> bool| {
            let deadline = Instant::now() + WAIT;
            loop {
                match received.try_recv() {
                    Ok(Event::Target {
                        status: arcnix_core::automation::tasks::Status::Failed,
                        output,
                        ..
                    }) => panic!("{what}: {output}"),
                    Ok(event) => {
                        if let Event::RunsAs { uid, .. } = &event {
                            runs_as = Some(*uid);
                        }
                        if done(&event) {
                            break;
                        }
                    }
                    Err(_) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("{what}: {error}"),
                }
            }
        };
        until("the check", &|event| matches!(event, Event::Prepared(_)));
        assert_eq!(launched(), before, "checked, nothing was launched");
        controller.decision.send(start).unwrap();
        until("the end", &|event| matches!(event, Event::Complete(_)));
        assert_eq!(runs_as, Some(0), "administrator work is known as root's");
        let mut expected = before.clone();
        expected.extend(start.then_some(task));
        assert_eq!(launched(), expected, "only a start launches it, once");
    }

    // A reconnect while its dialog is open expires it for good.
    state.epoch = fixture.epoch + 1;
    tasks::sweep(&mut state);
    state.epoch = fixture.epoch;
    assert!(tasks::check_targets(&state, &key, &only, &proposal.script).is_err());
    assert_eq!(tasks::shown(&state, &key), Shown::Expired(tasks::STALE));

    // So does another account, in the window and in the copilot's thread; changed back, neither
    // revives it.
    let mut state = live;
    for username in ["other", "arcnix"] {
        let mut profile = fixture.profile.clone();
        profile.username = username.into();
        save_server(fixture.settings, &profile, fixture.fingerprint);
        state.config = ConfigStore::at(fixture.settings.to_path_buf())
            .load()
            .unwrap();
        tasks::sweep(&mut state);
        assert_eq!(tasks::shown(&state, &key), Shown::Expired(tasks::STALE));
        app.inputs
            .send(Input::Command(
                Command::Refresh {
                    server: SERVER.into(),
                },
                0,
            ))
            .unwrap();
        app.until("the withdrawal", |app, _| {
            proposed(app, session)
                .is_some_and(|(_, withdrawn)| withdrawn)
                .then_some(())
        });
    }
    // Messages go to the server as it was saved first, again.
    app.until("the first account's destination", |app, _| {
        let identities = &app.destination.as_ref()?.identities;
        (identities.get(SERVER) == Some(fixture.authenticated)).then_some(())
    });
}

/// Slice 6 review 6: the whole read path, on a server an earlier version let send names, and then
/// in a new conversation once its settings were saved again: the same in both.
///
/// The context, processes and disks go automatically and carry no name or path. A listing, a file,
/// a log and a terminal read wait for consent: declined, nothing of them is sent; allowed, exactly
/// the card's redacted preview, the login secret masked. A command draft runs nothing.
#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_PACKAGE and the loopback SSH fixture"]
fn the_preview_reads_through_the_runtime_with_consent() {
    const { assert!(super::super::copilot_reads::SERVER_READS) };
    let package =
        std::env::var_os("ARCNIX_TEST_OCTOS_PACKAGE").expect("set ARCNIX_TEST_OCTOS_PACKAGE");
    let (addr, root) = fixture();
    let run = format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let (file_mark, dir_mark, terminal_mark) = (
        format!("SMKFILE{run}"),
        format!("SMKDIR{run}"),
        format!("SMKTERM{run}"),
    );
    // The fixture's journal line, which nothing sent names.
    let log_mark = "Fixture service warning";
    let srv = root.join("srv");
    std::fs::create_dir_all(srv.join("smoke")).unwrap();
    std::fs::create_dir_all(srv.join(&dir_mark)).unwrap();
    let config_file = srv.join("smoke").join("app.conf");
    std::fs::write(
        &config_file,
        format!("# smoke\ngreeting = {file_mark}\nlogin = {LOGIN}\n"),
    )
    .unwrap();

    let provider = Provider::start();
    let home = tempfile::tempdir().unwrap();
    let settings = home.path().join("config.json");
    let saved = save_settings(
        &settings,
        &SavedAs::of(&current(&settings).unwrap()),
        |ai| {
            ai.provider = "custom".into();
            ai.model = "mock-model".into();
            ai.endpoint = provider.url.clone();
        },
    )
    .unwrap();
    save_key(
        &settings,
        &Keys,
        &SavedAs::of(&saved.settings.ai),
        KEY,
        Account::Same,
    )
    .unwrap();

    // The SSH worker, as the app connects a server: probe, trust, authenticate.
    let profile = ServerProfile {
        id: SERVER.into(),
        name: "Smoke fixture".into(),
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "arcnix".into(),
        auth: AuthMethod::Password,
        ..Default::default()
    };
    let epoch = 91;
    let (requests, responses) = worker::start();
    let send = |action| {
        requests
            .send(Request {
                epoch,
                serial: epoch,
                action,
            })
            .unwrap()
    };
    send(Action::Probe(profile.clone().into(), None));
    let Update::Fingerprint(fingerprint) = receive(&responses).update else {
        panic!("a host key to trust")
    };
    save_server(&settings, &profile, &fingerprint);
    send(Action::Authenticate {
        login: crate::worker::Login::Manual {
            secret: zeroize::Zeroizing::new(LOGIN.into()),
            remember: false,
        },
        fingerprint: fingerprint.clone(),
    });
    assert!(matches!(
        receive(&responses).update,
        Update::Connected(true, ..)
    ));
    let authenticated = servers::authenticated(&profile, &fingerprint);
    // As an M2a preview saved it, when each server had copilot permissions of its own.
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    saved["config"]["servers"][0]["copilot"] =
        json!({"identity": authenticated, "level": "ask_before_changes", "send_names": true});
    std::fs::write(&settings, serde_json::to_vec(&saved).unwrap()).unwrap();

    // The copilot's thread, as `run` starts it, with Preview's reader.
    let base = home.path().join("apps").join("octos");
    let component = octos::install_local(&base, Path::new(&package), || Ok(())).unwrap();
    let starter = Package::new(component.executable().to_path_buf(), "smoke")
        .with_key_relay(super::super::COPILOT_KEY_RELAY);
    let (inputs, taken, thread) = start_thread(&base, &settings, starter);
    let mut app = App {
        inputs,
        reports: taken,
        views: HashMap::new(),
        destination: None,
        state: ui_state(&settings, epoch, &authenticated),
        terminal: vec![
            "$ echo ready".into(),
            terminal_mark.clone(),
            LOGIN.into(),
            "$".into(),
        ],
        attachments: Vec::new(),
    };
    desktop::set_tabs(&app.state);
    app.until("the runtime", |app, _| {
        app.destination.is_some().then_some(())
    });
    app.inputs
        .send(Input::Command(
            Command::Connected {
                server: SERVER.into(),
                generation: Some(epoch),
                authenticated: Some(authenticated.clone()),
            },
            0,
        ))
        .unwrap();

    let mut session = None;
    let calls = std::cell::Cell::new(0);
    let next = |tool: &str| {
        calls.set(calls.get() + 1);
        (format!("call_smoke_{}", calls.get()), tool.to_owned())
    };
    let automatic = |app: &mut App, session: &mut Option<String>, tool: &str, args: Value| {
        let (id, tool) = next(tool);
        turn(app, &provider, session, &id, &tool, args, None).1
    };
    let context = automatic(&mut app, &mut session, "arcnix.context.get", json!({}));
    assert!(
        !context.contains("Smoke fixture") && !context.contains("\"arcnix\""),
        "{context}"
    );
    // R-2 review 3, F1: through the desktop's own host, a context field holding the connection's
    // login (here, the Files folder in focus) is left out of the block, and so of its chips.
    app.state.workspace_page = crate::WorkspacePage::Files(Default::default());
    app.state.remote_path = format!("/srv/demo-{LOGIN}-dir");
    app.state.remote_ready = true;
    let _ = automatic(&mut app, &mut session, "arcnix.server.processes", json!({}));
    let received = provider.received();
    assert!(
        blocks_in(&received).iter().any(|b| b.contains("files")),
        "missing F1 test turn"
    );
    assert!(
        !received.contains(LOGIN),
        "F1: synthetic SSH login marker reached loopback provider via focused path"
    );
    let shown = session.clone().unwrap();
    let carried = app.views[&shown]
        .items
        .iter()
        .rev()
        .find_map(|item| match item {
            Item::Context { context, .. } => Some(context.clone()),
            _ => None,
        })
        .expect("the block the turn carried");
    assert_eq!(carried.window.as_deref(), Some("files"), "{carried:?}");
    assert!(
        carried.server.is_none() && carried.account.is_none() && carried.path.is_none(),
        "{carried:?}"
    );
    let chips = crate::automation::copilot_panel::rows(&app.views[&shown])
        .into_iter()
        .rev()
        .find_map(|(_, row)| match row {
            crate::automation::copilot_panel::Row::User { context, .. } => Some(context),
            _ => None,
        })
        .expect("the message's row");
    assert!(!chips.is_empty());
    assert!(
        chips
            .iter()
            .all(|(_, value)| !value.contains(LOGIN) && !value.starts_with("/srv")),
        "{chips:?}"
    );
    app.state.workspace_page = crate::WorkspacePage::Terminal;
    app.state.remote_path = "/srv".into();

    // Ask Copilot (design: Context and attachments; Entry points), through the desktop's own
    // host: an attachment is redacted with the live connection's secrets and goes, as previewed,
    // only with the message it was added to. One removed before sending, and a never-sent file,
    // send nothing.
    let attach = |app: &mut App, source: Source, label: &str, content: &str| -> Attachment {
        let expected = app
            .destination
            .as_ref()
            .expect("a destination")
            .expected(SERVER);
        app.inputs
            .send(Input::Command(
                Command::Attach {
                    server: SERVER.into(),
                    source,
                    label: label.into(),
                    content: Ok(content.into()),
                    expected,
                },
                0,
            ))
            .unwrap();
        app.until("the attachment", |_, report| match report {
            Some(Report::Attached { attachment, .. }) => Some(attachment.clone()),
            _ => None,
        })
    };
    let attached_mark = format!("SMKATTACH{}", std::process::id());
    let removed_mark = format!("SMKREMOVED{}", std::process::id());
    let never_mark = format!("SMKNEVER{}", std::process::id());
    let selection = attach(
        &mut app,
        Source::TerminalSelection,
        "Terminal selection",
        &format!("{attached_mark}\n$ ssh {LOGIN}@web\n"),
    );
    assert!(selection.skipped.is_none() && selection.redactions >= 1);
    assert!(selection.content.contains(&attached_mark) && !selection.content.contains(LOGIN));
    let removed = attach(&mut app, Source::Logs, "Logs", &removed_mark);
    assert!(removed.skipped.is_none());
    let key = attach(&mut app, Source::File, "/root/.ssh/id_ed25519", &never_mark);
    assert_eq!(
        key.skipped.as_deref(),
        Some(arcnix_core::automation::copilot::host::NEVER_SENT)
    );
    // The removed chip is simply not in the message.
    let editor_marker = format!("SMKEDITOR{}", std::process::id());
    let editor = attach(
        &mut app,
        Source::Editor,
        "/home/demo/.ssh/config",
        &editor_marker,
    );
    app.attachments = vec![selection.clone(), key, editor.clone()];
    let _ = automatic(&mut app, &mut session, "arcnix.server.processes", json!({}));
    let received = provider.received();
    assert!(received.contains(&attached_mark), "the attachment went");
    assert!(
        !received.contains(&editor_marker),
        "Excluded editor attachment reached the synthetic provider"
    );
    assert_eq!(
        editor.skipped.as_deref(),
        Some(arcnix_core::automation::copilot::host::NEVER_SENT)
    );
    assert!(!received.contains(LOGIN), "redacted before it went");
    assert!(!received.contains(&removed_mark) && !received.contains(&never_mark));
    let shown = session.clone().unwrap();
    assert!(app.views[&shown].items.iter().any(|item| matches!(
        item,
        Item::Attached { attachments, .. } if attachments == &[selection.sent()]
    )));
    let attached_rows = crate::automation::copilot_panel::rows(&app.views[&shown])
        .into_iter()
        .rev()
        .find_map(|(_, row)| match row {
            crate::automation::copilot_panel::Row::User { attached, .. } => Some(attached),
            _ => None,
        })
        .expect("the message's row");
    assert_eq!(
        attached_rows,
        [("Terminal selection".to_owned(), String::new())]
    );

    for tool in ["arcnix.server.processes", "arcnix.server.disks"] {
        let result = automatic(&mut app, &mut session, tool, json!({}));
        assert_no_paths(tool, &result);
    }
    let (id, tool) = next("arcnix.files.list");
    let (card, listing) = turn(
        &mut app,
        &provider,
        &mut session,
        &id,
        &tool,
        json!({"path": "/srv"}),
        Some(true),
    );
    assert!(listing.contains(&dir_mark), "{listing}");
    assert_eq!(as_the_runtime_sends(&card.unwrap().content), listing);

    let read = json!({"path": "/srv/smoke/app.conf", "start": 1, "end": 20});
    let (id, tool) = next("arcnix.files.read");
    let (card, declined) = turn(
        &mut app,
        &provider,
        &mut session,
        &id,
        &tool,
        read.clone(),
        Some(false),
    );
    assert!(
        card.unwrap().content.contains(&file_mark),
        "the preview shows it"
    );
    assert!(!declined.contains(&file_mark), "{declined}");
    assert!(
        !provider.received().contains(&file_mark),
        "declined content is never sent"
    );
    // Errors (design: Manual checks, Disclosure): what the model gets for a declined read is
    // Arcnix's fixed error text, which carries nothing of the server.
    assert!(declined.contains("host:"), "{declined}");
    assert!(
        !declined.contains(LOGIN) && !declined.contains("/srv"),
        "{declined}"
    );

    let (id, tool) = next("arcnix.files.read");
    let (card, allowed) = turn(
        &mut app,
        &provider,
        &mut session,
        &id,
        &tool,
        read,
        Some(true),
    );
    let card = card.unwrap();
    assert_eq!(
        allowed,
        as_the_runtime_sends(&card.content),
        "exactly the preview"
    );
    // An edit has to name the version it read, so the runtime must leave that whole.
    let version = |text: &str| serde_json::from_str::<Value>(text).unwrap()["version"].clone();
    assert!(version(&allowed).is_string() && version(&allowed) == version(&card.content));
    assert!(!allowed.contains("[hex-redacted]"), "{allowed}");
    assert!(card.content.contains(&file_mark) && card.redactions > 0);
    // F2: the report reaches the provider as previewed, counting the redactions the card shows.
    assert!(
        allowed.contains(&format!("\"redacted\":{}", card.redactions))
            && allowed.contains("\"truncated\":false"),
        "the report reaches the provider: {allowed}"
    );

    let (id, tool) = next("arcnix.server.logs");
    let (card, logs) = turn(
        &mut app,
        &provider,
        &mut session,
        &id,
        &tool,
        json!({"lines": 10}),
        Some(true),
    );
    assert_eq!(
        logs,
        as_the_runtime_sends(&card.unwrap().content),
        "exactly the preview"
    );
    assert!(logs.contains(log_mark), "{logs}");

    let (id, tool) = next("arcnix.terminal.read");
    let (card, terminal) = turn(
        &mut app,
        &provider,
        &mut session,
        &id,
        &tool,
        json!({"tab": "1", "lines": 20}),
        Some(true),
    );
    let card = card.unwrap();
    assert_eq!(
        terminal,
        as_the_runtime_sends(&card.content),
        "exactly the preview"
    );
    assert!(terminal.contains(&terminal_mark), "{terminal}");
    assert!(card.redactions > 0, "the login secret on screen is masked");

    let (id, tool) = next("arcnix.command.draft");
    turn(
        &mut app,
        &provider,
        &mut session,
        &id,
        &tool,
        json!({"command": "rm -rf /srv/smoke", "reason": "Clean up."}),
        None,
    );
    let drafted = &app.views[session.as_ref().unwrap()].items;
    assert!(drafted.iter().any(
        |item| matches!(item, Item::Command { command, .. } if command == "rm -rf /srv/smoke")
    ));
    assert!(config_file.exists(), "a draft runs nothing");

    // M2a: a task proposal needs nothing but a build with task proposals.
    let _ = automatic(&mut app, &mut session, "arcnix.context.get", json!({}));
    let offered = plain(&provider.received());
    assert!(offered.contains("arcnixcommanddraft"));
    assert_eq!(
        offered.contains("arcnixtaskpropose"),
        super::super::COPILOT_TASKS,
        "the runtime is offered the tool only in a build with task proposals"
    );
    for (tool, built) in [
        ("arcnixserverrun", super::super::COPILOT_COMMANDS),
        ("arcnixfilesedit", super::super::COPILOT_EDITS),
    ] {
        assert_eq!(offered.contains(tool), built, "{tool}");
    }
    #[cfg(feature = "copilot-tasks")]
    {
        let task_mark = format!("SMKTASK{run}");
        let (id, tool) = next("arcnix.task.propose");
        let (card, receipt) = turn(
            &mut app,
            &provider,
            &mut session,
            &id,
            &tool,
            json!({
                "name": "Clean up the smoke files",
                "purpose": "Remove the smoke folder after marking it.",
                "script": format!("set -eu\ntouch /srv/smoke/{task_mark}\nrm -rf /srv/smoke"),
                "administrator": true,
            }),
            None,
        );
        assert!(
            card.is_none(),
            "a proposal asks for no consent: nothing is read"
        );
        assert!(
            receipt.contains(r#""proposed":true"#) && receipt.contains(r#""ran":false"#),
            "{receipt}"
        );
        proposal_checks(
            &mut app,
            session.as_ref().unwrap(),
            &Fixture {
                settings: &settings,
                root: &root,
                profile: &profile,
                fingerprint: &fingerprint,
                epoch,
                authenticated: &authenticated,
            },
        );
        assert!(
            config_file.exists() && !srv.join("smoke").join(&task_mark).exists(),
            "a proposal runs nothing"
        );
    }
    save_server(&settings, &profile, &fingerprint);
    app.state = ui_state(&settings, epoch, &authenticated);
    assert!(
        !provider.received().contains(LOGIN),
        "the login secret is never sent"
    );
    let first = provider.received();
    assert!(first.contains(HEADER) && first.contains(r#"\"system\":\"Linux\""#));

    // The server saved again, without what the earlier version left, and a new conversation.
    let saved = std::fs::read_to_string(&settings).unwrap();
    assert!(!saved.contains("send_names") && !saved.contains("copilot_commands"));
    app.state = ui_state(&settings, epoch, &authenticated);
    app.inputs
        .send(Input::Command(
            Command::Refresh {
                server: SERVER.into(),
            },
            0,
        ))
        .unwrap();
    let mut session = None;
    let offset_for_off = provider.received().len();
    let context = automatic(&mut app, &mut session, "arcnix.context.get", json!({}));
    assert!(
        !context.contains("Smoke fixture") && !context.contains("\"arcnix\""),
        "{context}"
    );
    for tool in ["arcnix.server.processes", "arcnix.server.disks"] {
        let result = automatic(&mut app, &mut session, tool, json!({}));
        assert_no_paths(tool, &result);
    }
    let before = provider.received();
    let (id, tool) = next("arcnix.files.list");
    let (card, declined) = turn(
        &mut app,
        &provider,
        &mut session,
        &id,
        &tool,
        json!({"path": "/srv"}),
        Some(false),
    );
    assert!(
        card.unwrap().content.contains(&dir_mark),
        "the listing waited for consent"
    );
    assert!(!declined.contains(&dir_mark));
    assert!(
        !provider.received()[before.len()..].contains(&dir_mark),
        "declined, nothing of it is sent"
    );
    assert!(
        !provider.received().contains(LOGIN),
        "the login secret is never sent"
    );

    // Review 7's extended cases: the new conversation carries nothing of the
    // first; services and a service's status; file, terminal and log reads with new markers,
    // withheld when declined and sent as previewed when allowed; a listing allowed.
    let all_off = provider.received()[offset_for_off..].to_owned();
    assert!(
        !all_off.contains("Smoke fixture")
            && !all_off.contains(&file_mark)
            && !all_off.contains(&terminal_mark)
            && !all_off.contains(&dir_mark)
    );
    // F1: the block still goes, without the name, the account or a path.
    let blocks = blocks_in(&all_off);
    assert!(!blocks.is_empty(), "every message carries a block");
    for block in blocks {
        assert!(block.contains(r#"\"window\":\"terminal\""#), "{block}");
        for name in ["server", "account", "path"] {
            assert!(!block.contains(&format!(r#"\"{name}\""#)), "{block}");
        }
    }
    let svcs = automatic(&mut app, &mut session, "arcnix.server.services", json!({}));
    assert!(svcs.contains("nginx.service"), "{svcs}");
    let st = automatic(
        &mut app,
        &mut session,
        "arcnix.server.service_status",
        json!({"unit":"nginx.service"}),
    );
    let status: Value = serde_json::from_str(&st).unwrap();
    assert_eq!(status["main_pid"], 123, "{st}");
    // Different markers from the first conversation.
    let off_file = format!("OFFFILE{run}");
    let off_term = format!("OFFTERM{run}");
    std::fs::write(
        &config_file,
        format!("message: {off_file}\nlogin: {LOGIN}\n"),
    )
    .unwrap();
    app.terminal = vec![off_term.clone(), LOGIN.to_owned()];
    for (tool_name, arguments, marker) in [
        (
            "arcnix.files.read",
            json!({"path":"/srv/smoke/app.conf","start":1,"end":20}),
            off_file.as_str(),
        ),
        (
            "arcnix.terminal.read",
            json!({"tab":"1","lines":20}),
            off_term.as_str(),
        ),
        ("arcnix.server.logs", json!({"lines":10}), log_mark),
    ] {
        let (id, tool) = next(tool_name);
        let before = provider.received().len();
        let (card, declined) = turn(
            &mut app,
            &provider,
            &mut session,
            &id,
            &tool,
            arguments.clone(),
            Some(false),
        );
        assert!(card.unwrap().content.contains(marker));
        assert!(
            !declined.contains(marker) && !provider.received()[before..].contains(marker),
            "{tool}"
        );
        let (id, tool) = next(tool_name);
        let (card, allowed) = turn(
            &mut app,
            &provider,
            &mut session,
            &id,
            &tool,
            arguments,
            Some(true),
        );
        let card = card.unwrap();
        assert!(allowed.contains(marker));
        assert_eq!(as_the_runtime_sends(&card.content), allowed);
    }
    let (id, tool) = next("arcnix.files.list");
    let (card, listing) = turn(
        &mut app,
        &provider,
        &mut session,
        &id,
        &tool,
        json!({"path":"/srv"}),
        Some(true),
    );
    assert!(listing.contains(&dir_mark));
    assert_eq!(as_the_runtime_sends(&card.unwrap().content), listing);
    assert!(!provider.received().contains(LOGIN));

    // Text that begins with `/` (decision 9): escaped with U+2060, it reaches the model as text
    // through the pinned runtime. `/clear` and `/new` run no command, so the history before them
    // still reaches the provider, and the panel shows each as typed. The resume below then checks
    // that `session/hydrate` gives the same text back.
    let shown = session.clone().unwrap();
    for typed in [
        "/clear",
        "/new",
        "/var/log/nginx/error.log shows 502 errors",
    ] {
        let before = app.ended(Some(&shown));
        let sent_before = provider.bodies.lock().unwrap().len();
        let expected = app.destination.as_ref().unwrap().expected(SERVER);
        app.inputs
            .send(Input::Command(
                Command::Send {
                    server: SERVER.into(),
                    session: Some(shown.clone()),
                    text: typed.into(),
                    expected,
                    context: None,
                    attachments: Vec::new(),
                },
                0,
            ))
            .unwrap();
        app.until("the slash turn's end", |app, _| {
            (app.ended(Some(&shown)) > before).then_some(())
        });
        let bodies = provider.bodies.lock().unwrap();
        assert!(bodies.len() > sent_before, "{typed}: the model was asked");
        let messages = bodies.last().unwrap()["messages"]
            .as_array()
            .unwrap()
            .clone();
        drop(bodies);
        let user = messages
            .iter()
            .rev()
            .find(|message| message["role"] == "user")
            .unwrap();
        let content = match &user["content"] {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        assert!(
            content.contains(&format!("\u{2060}{typed}")),
            "{typed}: reached the model as text: {content}"
        );
        assert!(
            messages.iter().any(|message| message["content"]
                .as_str()
                .is_some_and(|text| text.contains(ASK))),
            "{typed}: the history before it is kept"
        );
        let last_user = app.views[&shown]
            .items
            .iter()
            .rev()
            .find_map(|item| match item {
                Item::User { text, .. } => Some(text.clone()),
                _ => None,
            });
        assert_eq!(last_user.as_deref(), Some(typed), "shown as typed");
    }

    // History (design: Conversations; M0 criterion 12): Arcnix starts again over the same
    // folder. Opening the panel resumes the latest conversation, rebuilt from the pinned runtime's
    // `session/hydrate` without duplicates, and it continues. A title stays in the index: renamed
    // with a marker and the login, the login is redacted, and the marker reaches neither the
    // provider nor any file but the index.
    let latest = session.clone().unwrap();
    let live = app.views[&latest].clone();
    assert_eq!(live.title, ASK, "the first message");
    let users = |view: &View| {
        view.items
            .iter()
            .filter_map(|item| match item {
                Item::User { turn_id, text, .. } => Some((turn_id.clone(), text.clone())),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    app.inputs.send(Input::Quit).unwrap();
    thread.join().unwrap();
    let starter = Package::new(component.executable().to_path_buf(), "smoke")
        .with_key_relay(super::super::COPILOT_KEY_RELAY);
    let (inputs, taken, thread) = start_thread(&base, &settings, starter);
    app.inputs = inputs;
    app.reports = taken;
    app.views.clear();
    app.destination = None;
    app.until("the runtime again", |app, _| {
        app.destination.is_some().then_some(())
    });
    for command in [
        Command::Connected {
            server: SERVER.into(),
            generation: Some(epoch),
            authenticated: Some(authenticated.clone()),
        },
        Command::Open {
            server: SERVER.into(),
            session: None,
        },
    ] {
        app.inputs.send(Input::Command(command, 0)).unwrap();
    }
    let resumed = app.until("the resumed conversation", |_, report| match report {
        Some(Report::Shown { session, .. }) => Some(session.clone()),
        _ => None,
    });
    assert_eq!(resumed, latest);
    app.until("the rebuilt conversation", |app, _| {
        app.views
            .get(&latest)
            .filter(|view| !view.items.is_empty())
            .map(drop)
    });
    // Anything the runtime replays comes after the rebuild.
    let settle = Instant::now() + Duration::from_secs(1);
    while Instant::now() < settle {
        app.pump();
    }
    let rebuilt = app.views[&latest].clone();
    assert_eq!(users(&rebuilt), users(&live), "{:?}", rebuilt.items);
    // Read back as typed: the escape the slash messages were sent with is not shown.
    let texts: Vec<String> = users(&rebuilt).into_iter().map(|(_, text)| text).collect();
    let (asked, slash) = texts.split_at(texts.len() - 3);
    assert!(asked.iter().all(|text| text == ASK), "{texts:?}");
    assert_eq!(
        slash,
        [
            "/clear",
            "/new",
            "/var/log/nginx/error.log shows 502 errors"
        ]
    );
    assert!(
        rebuilt
            .items
            .iter()
            .any(|item| matches!(item, Item::Reply { done: true, .. })),
        "{:?}",
        rebuilt.items
    );
    assert!(rebuilt.registered && rebuilt.read_only.is_none());
    assert_eq!(rebuilt.title, ASK);
    let mut session = Some(latest.clone());
    let disks = automatic(&mut app, &mut session, "arcnix.server.disks", json!({}));
    assert!(!disks.is_empty());
    let continued = users(&app.views[&latest]);
    assert_eq!(continued.len(), users(&live).len() + 1, "it continues");

    let title_mark = format!("SMKTITLE{run}");
    app.inputs
        .send(Input::Command(
            Command::Rename {
                server: SERVER.into(),
                session: latest.clone(),
                title: format!("{title_mark} {LOGIN}"),
            },
            0,
        ))
        .unwrap();
    let listed = app.until("History", |_, report| match report {
        Some(Report::History { listed, .. }) => Some(listed.clone()),
        _ => None,
    });
    let renamed = listed.iter().find(|l| l.session == latest).unwrap();
    assert_eq!(renamed.title, format!("{title_mark} [redacted:known]"));
    let _ = automatic(&mut app, &mut session, "arcnix.server.processes", json!({}));
    assert!(!provider.received().contains(&title_mark));
    let holding: Vec<PathBuf> = walk(home.path())
        .into_iter()
        .filter(|path| {
            std::fs::read(path).is_ok_and(|bytes| {
                bytes
                    .windows(title_mark.len())
                    .any(|window| window == title_mark.as_bytes())
            })
        })
        .collect();
    assert_eq!(holding.len(), 1, "{holding:?}");
    assert!(holding[0].ends_with("conversations.json"), "{holding:?}");
    assert!(
        !std::fs::read_to_string(&holding[0])
            .unwrap()
            .contains(LOGIN)
    );

    app.inputs.send(Input::Quit).unwrap();
    thread.join().unwrap();
    // Runtime stderr (design: Retention, Runtime stderr): the local log holds no content. Every
    // marker this test sent or withheld, and the person's text, is absent from everything under
    // `logs/`. Arcnix creates the log at the runtime's first stderr output, and the pinned
    // runtime may write none in a run like this one.
    let logs = Layout::open(&base).unwrap().logs();
    let stderr: Vec<PathBuf> = walk(&logs);
    let markers = [
        file_mark.as_str(),
        dir_mark.as_str(),
        terminal_mark.as_str(),
        off_file.as_str(),
        off_term.as_str(),
        title_mark.as_str(),
        attached_mark.as_str(),
        removed_mark.as_str(),
        never_mark.as_str(),
        LOGIN,
        ASK,
    ];
    for path in &stderr {
        let bytes = std::fs::read(path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        for marker in markers {
            assert!(!text.contains(marker), "{marker} in {}", path.display());
        }
    }
    drop(requests);
    std::fs::remove_dir_all(srv.join(&dir_mark)).unwrap();
    std::fs::remove_dir_all(srv.join("smoke")).unwrap();
}

/// The panel over the real thread: what a person sees and presses.
#[cfg(any(
    feature = "copilot-commands",
    feature = "copilot-edits",
    all(feature = "copilot-local-commands", target_os = "macos"),
    all(feature = "copilot-local", windows)
))]
struct Live {
    bench: crate::automation::copilot_panel::tests::Bench,
    reports: Receiver<Report>,
}
#[cfg(any(
    feature = "copilot-commands",
    feature = "copilot-edits",
    all(feature = "copilot-local-commands", target_os = "macos"),
    all(feature = "copilot-local", windows)
))]
impl Live {
    /// Applies the thread's reports until the panel shows `text` as a whole.
    fn until(&self, text: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            while let Ok(report) = self.reports.try_recv() {
                if let Report::Refused { message, .. } = &report {
                    panic!("refused: {message}");
                }
                self.bench.ui.state.revise(|s| apply(s, report));
            }
            let shown = self.bench.texts();
            if shown.iter().any(|line| line == text) {
                return;
            }
            assert!(Instant::now() < deadline, "no {text:?} in {shown:#?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn send(&self, command: Command) {
        let commands = self.bench.ui.state.with(|s| s.copilot.commands.clone());
        commands.unwrap().send(Input::Command(command, 0)).unwrap();
    }
    /// Sends a message as the composer does.
    fn ask(&self) {
        self.bench
            .ui
            .state
            .revise(|s| s.copilot_panel.composer = ASK.into());
        self.bench.press("Send");
    }
}

/// The panel over the real thread and runtime, signed in to one server the way the app does it.
#[cfg(any(feature = "copilot-commands", feature = "copilot-edits"))]
struct Desk {
    live: Live,
    provider: Provider,
    home: tempfile::TempDir,
    inputs: std::sync::mpsc::Sender<Input>,
    thread: std::thread::JoinHandle<()>,
    authenticated: servers::Identity,
    /// The connection lasts as long as both ends.
    _connection: Box<dyn std::any::Any>,
}
#[cfg(any(feature = "copilot-commands", feature = "copilot-edits"))]
impl Desk {
    fn connected(&self, generation: Option<u64>) {
        self.live.send(Command::Connected {
            server: SERVER.into(),
            generation,
            authenticated: generation.map(|_| self.authenticated.clone()),
        });
    }
    /// Has the model read the first line of `path`, which the person allows, and returns the
    /// version token out of the result the provider received: what a real model has to name in an
    /// edit. Nothing here makes one, because the runtime may change what it passes on.
    #[cfg(feature = "copilot-edits")]
    fn token_read(&self, id: &str, path: &str) -> String {
        let args = json!({"path": path, "start": 1, "end": 1});
        self.provider.queue(id, "arcnix.files.read", args);
        self.live.ask();
        self.live.until("Send this to the AI provider?");
        self.live.bench.press("Allow");
        settle(&self.live);
        let result = self.provider.result(id).expect("the file's first line");
        let result: Value = serde_json::from_str(&result).unwrap();
        result["version"].as_str().expect("a token").to_owned()
    }
    /// All that is in the journal of commands and edits.
    fn journal(&self) -> String {
        walk(self.home.path())
            .into_iter()
            .filter(|path| path.ends_with("commands.jsonl"))
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect()
    }
    fn quit(self) {
        self.inputs.send(Input::Quit).unwrap();
        self.thread.join().unwrap();
    }
}
/// Signs in to `profile` the way the app does, and saves it as trusted. The connection lasts as
/// long as what is returned with its identity.
#[cfg(any(
    feature = "copilot-commands",
    feature = "copilot-edits",
    all(feature = "copilot-local", windows)
))]
fn sign_in(
    settings: &Path,
    profile: &ServerProfile,
    password: &str,
    epoch: u64,
) -> (servers::Identity, Box<dyn std::any::Any>) {
    let (requests, responses) = worker::start();
    let send = |action| {
        let serial = epoch;
        let request = Request {
            epoch,
            serial,
            action,
        };
        requests.send(request).unwrap();
    };
    send(Action::Probe(profile.clone().into(), None));
    let Update::Fingerprint(fingerprint) = receive(&responses).update else {
        panic!("a host key to trust")
    };
    save_server(settings, profile, &fingerprint);
    send(Action::Authenticate {
        login: crate::worker::Login::Manual {
            secret: zeroize::Zeroizing::new(password.into()),
            remember: false,
        },
        fingerprint: fingerprint.clone(),
    });
    let connected = receive(&responses).update;
    assert!(matches!(connected, Update::Connected(..)));
    let authenticated = servers::authenticated(profile, &fingerprint);
    (authenticated, Box::new((requests, responses)))
}

#[cfg(any(feature = "copilot-commands", feature = "copilot-edits"))]
fn desk(profile: &ServerProfile, password: &str, epoch: u64) -> Desk {
    let package = std::env::var_os("ARCNIX_TEST_OCTOS_PACKAGE").expect("set it");
    let provider = Provider::start();
    let home = tempfile::tempdir().unwrap();
    let settings = home.path().join("config.json");
    let empty = SavedAs::of(&current(&settings).unwrap());
    let saved = save_settings(&settings, &empty, |ai| {
        ai.provider = "custom".into();
        ai.model = "mock-model".into();
        ai.endpoint = provider.url.clone();
    })
    .unwrap();
    let saved = SavedAs::of(&saved.settings.ai);
    save_key(&settings, &Keys, &saved, KEY, Account::Same).unwrap();
    let (authenticated, connection) = sign_in(&settings, profile, password, epoch);
    let base = home.path().join("apps").join("octos");
    let component = octos::install_local(&base, Path::new(&package), || Ok(())).unwrap();
    let starter = Package::new(component.executable().to_path_buf(), "smoke")
        .with_key_relay(super::super::COPILOT_KEY_RELAY);
    let (inputs, reports, thread) = start_thread(&base, &settings, starter);
    let live = Live {
        bench: crate::automation::copilot_panel::tests::Bench::new(),
        reports,
    };
    let mut config = ConfigStore::at(settings.clone()).load().unwrap();
    live.bench.ui.state.revise(|s| {
        // The panel offers no custom provider: only its own settings name another one.
        config.settings = s.config.settings.clone();
        s.config = config;
        s.selected = Some(SERVER.into());
        s.epoch = epoch;
        s.authenticated = Some(authenticated.clone());
        s.copilot_panel.conversation = None;
        s.copilot.commands = Some(inputs.clone());
        s.copilot.phase = Phase::Starting;
    });
    let deadline = Instant::now() + WAIT;
    while live
        .bench
        .ui
        .state
        .with(|s| s.copilot.destination.is_none())
    {
        assert!(Instant::now() < deadline, "the runtime");
        if let Ok(report) = live.reports.recv_timeout(Duration::from_millis(50)) {
            live.bench.ui.state.revise(|s| apply(s, report));
        }
    }
    let desk = Desk {
        live,
        provider,
        home,
        inputs,
        thread,
        authenticated,
        _connection: connection,
    };
    desk.connected(Some(epoch));
    desk
}

/// M2b from end to end, but for the WebView: the scripted model asks for a command, the panel's own
/// buttons answer, and an allowed one really runs, once, over SSH in a disposable home. The model
/// gets the receipt and never the output, until the person attaches it.
#[cfg(feature = "copilot-commands")]
#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_PACKAGE and the loopback command fixture"]
fn a_command_is_asked_for_approved_and_run_from_the_panel() {
    let ready = std::env::var("ARCNIX_TEST_COMMAND_FIXTURE").expect("set it");
    let ready: Value = serde_json::from_slice(&std::fs::read(ready).unwrap()).unwrap();
    let addr: SocketAddr = ready["address"].as_str().unwrap().parse().unwrap();
    assert!(addr.ip().is_loopback());
    let account = format!("arcnix-test-panel-{}", std::process::id());
    let root = PathBuf::from(ready["homes"].as_str().unwrap()).join(&account);
    std::fs::create_dir(&root).unwrap();
    let password = ready["password"].as_str().unwrap();
    let count =
        || std::fs::read_to_string(root.join("count")).map_or(0, |text| text.lines().count());

    let profile = ServerProfile {
        id: SERVER.into(),
        name: "Command fixture".into(),
        host: addr.ip().to_string(),
        port: addr.port(),
        username: account,
        auth: AuthMethod::Password,
        ..Default::default()
    };
    let epoch = 92;
    let desk = desk(&profile, password, epoch);
    let (live, provider) = (&desk.live, &desk.provider);
    let connected = |generation: Option<u64>| desk.connected(generation);
    let counted = "echo ran >> \"$HOME/count\"; ";
    let queue = |id: &str, command: String, administrator: bool| {
        let args = json!({
            "command": command, "reason": format!("Reason {id}."), "administrator": administrator,
        });
        provider.queue(id, "arcnix.server.run", args);
    };

    // The model is told which tool asks and which only suggests. A suggestion is shown as one,
    // whatever the reply says: no card, nothing run, and a receipt that says nothing waits.
    let args = json!({"command": format!("{counted}true"), "reason": "Reason call_suggested."});
    provider.queue("call_suggested", "arcnix.command.draft", args);
    live.ask();
    live.until("Suggested command: Reason call_suggested.");
    live.until("Not run, and not waiting for approval.");
    settle(live);
    assert!(
        !live
            .bench
            .texts()
            .iter()
            .any(|line| line == "Run this command?")
    );
    assert_eq!(count(), 0);
    let receipt = provider.result("call_suggested").expect("a receipt");
    assert!(
        receipt.contains("\"awaiting_approval\":false") && receipt.contains("arcnix_server_run"),
        "{receipt}"
    );
    let told = provider.received();
    assert!(told.contains("whenever the person asks you to run or execute a command"));
    assert!(told.contains("do not use this: call arcnix_server_run"));

    // Declined: nothing runs, and the model hears so.
    queue("call_declined", format!("{counted}true"), false);
    live.ask();
    live.until("Reason call_declined.");
    live.until("Run this command?");
    assert_eq!(count(), 0, "the card runs nothing");
    live.bench.press("Decline");
    live.until("You declined it. Nothing ran.");

    // Approved with several presses: it ran once, and its output is here only.
    let marker = format!("OUTPUT{}", std::process::id());
    settle(live);
    queue(
        "call_approved",
        format!("{counted}echo {marker}; echo oops >&2; exit 3"),
        false,
    );
    live.ask();
    live.until("Reason call_approved.");
    live.until("Run this command?");
    for _ in 0..3 {
        live.bench.press("Run");
    }
    live.until("Failed");
    live.until(&marker);
    live.until("oops");
    settle(live);
    assert_eq!(count(), 1);
    let receipt = provider.result("call_approved").expect("a receipt");
    assert!(receipt.contains("\"exit_code\":3"), "{receipt}");

    // As administrator: sudo wants a password, refuses a wrong one, and takes the right one.
    std::fs::write(root.join("sudo-mode"), "password").unwrap();
    queue("call_admin", format!("{counted}echo as-admin"), true);
    live.ask();
    live.until("Reason call_admin.");
    live.until("Runs as administrator (root) through sudo.");
    live.bench.press("Run as administrator");
    live.until(&format!("sudo needs the password of {}.", profile.username));
    assert!(live.bench.types("wrong-password"));
    live.bench.press("Run as administrator");
    live.until("sudo did not accept that password. Nothing ran.");
    assert_eq!(count(), 1, "neither attempt ran it");
    let secret = ready["sudo_password"].as_str().unwrap();
    assert!(live.bench.types(secret));
    live.bench.press("Run as administrator");
    live.until("as-admin");
    settle(live);
    assert_eq!(count(), 2);

    // No longer waited for: what arrived may not be all, here and in the message it is attached to,
    // which the person sends.
    let note = "[This output may be incomplete: the outcome of the command is unknown.]";
    queue(
        "call_stopped",
        format!("{counted}echo half; sleep 20"),
        false,
    );
    live.ask();
    live.until("Reason call_stopped.");
    live.until(&format!(
        "{} @ Command fixture ({addr}) · Time limit 30 s",
        profile.username
    ));
    live.bench.press("Run");
    live.until("Running on the server. If you stop waiting, it may go on there.");
    while count() < 3 {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(500));
    live.bench.press("Stop waiting");
    live.until("This output may be incomplete: Arcnix does not know how the command ended.");
    settle(live);
    live.bench.press_last("Attach to message");
    live.until("Command output (may be incomplete)");
    assert!(!provider.received().contains(note), "only shown so far");
    live.ask();
    let deadline = Instant::now() + WAIT;
    while !provider.received().contains(note) {
        assert!(Instant::now() < deadline, "sent with the message");
        std::thread::sleep(Duration::from_millis(20));
    }
    settle(live);
    assert_eq!(count(), 3);

    // The connection lost while a card waits: the card closes, and nothing revives it.
    queue("call_closed", format!("{counted}echo never"), false);
    live.ask();
    live.until("Reason call_closed.");
    live.until("Run this command?");
    connected(None);
    live.until("The connection, the settings or the copilot changed first. Nothing ran.");
    connected(Some(epoch));
    live.bench.press("Run");
    settle(live);
    assert_eq!(count(), 3);

    // The activity log: how each ended, and nothing of what it was.
    live.bench.press("Activity log");
    for line in [
        "Command · As administrator",
        "Not approved. Nothing ran.",
        "Outcome unknown. It may have taken effect in full or in part. Check it on the server.",
    ] {
        live.until(line);
    }
    let shown = live.bench.texts();
    let times = |start: &str| shown.iter().filter(|line| line.starts_with(start)).count();
    let command = shown.iter().filter(|line| *line == "Command").count();
    assert_eq!((command, times("Command · ")), (4, 1), "{shown:#?}");
    assert_eq!((times("Not approved."), times("Outcome unknown.")), (2, 1));
    assert_eq!(
        (times("Exit status 3 · "), times("Exit status 0 · ")),
        (1, 1)
    );
    for private in [
        marker.as_str(),
        "as-admin",
        "count",
        "Reason",
        "oops",
        secret,
    ] {
        assert!(
            !shown.iter().any(|line| line.contains(private)),
            "{private}"
        );
    }
    live.bench.press("Close activity log");

    let received = provider.received();
    for hidden in [
        marker.as_str(),
        "as-admin",
        "oops\"",
        secret,
        "wrong-password",
        password,
    ] {
        let asked = received.matches(hidden).count();
        // The model wrote the marker and `as-admin` in its own commands, and sees only those.
        let own = received.matches(&format!("echo {hidden}")).count();
        assert_eq!(asked, own, "{hidden} was sent");
    }
    let journal = desk.journal();
    assert!(!journal.is_empty());
    for hidden in [
        marker.as_str(),
        "as-admin",
        secret,
        "wrong-password",
        password,
    ] {
        assert!(!journal.contains(hidden), "{hidden} is in the journal");
    }
    desk.quit();
}

/// M2c from end to end, but for the WebView: the scripted model reads a file of the loopback SFTP
/// fixture through the pinned runtime and proposes changes to it with the version token it was
/// given, unchanged. Only the panel's own button saves one, once. The model gets a receipt and none
/// of the lines it had not read.
#[cfg(feature = "copilot-edits")]
#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_PACKAGE and the loopback SSH fixture"]
fn a_change_is_shown_approved_and_saved_from_the_panel() {
    let addr = std::env::var("ARCNIX_TEST_SSH_ADDR").expect("set it");
    let addr: SocketAddr = addr.parse().unwrap();
    assert!(addr.ip().is_loopback());
    let ready = std::env::var("ARCNIX_TEST_FIXTURE").expect("set it");
    let ready: Value = serde_json::from_slice(&std::fs::read(ready).unwrap()).unwrap();
    let file = PathBuf::from(ready["root"].as_str().unwrap()).join("panel-edit.conf");
    let hidden = format!("HIDDEN{}", std::process::id());
    let before = format!("port = 80\n# {hidden}\n");
    std::fs::write(&file, &before).unwrap();
    let profile = ServerProfile {
        id: SERVER.into(),
        name: "File fixture".into(),
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "arcnix".into(),
        auth: AuthMethod::Password,
        ..Default::default()
    };
    let desk = desk(&profile, "arcnix-test", 93);
    let (live, provider) = (&desk.live, &desk.provider);
    let queue = |id: &str| {
        let token = desk.token_read(&format!("{id}_read"), "/panel-edit.conf");
        let args = json!({
            "path": "/panel-edit.conf", "version": token, "reason": format!("Reason {id}."),
            "edits": [{"current": "port = 80\n", "replacement": "port = 8080\n"}],
        });
        provider.queue(id, servers::EDIT_TOOL, args);
    };
    let now = || std::fs::read_to_string(&file).unwrap();

    queue("call_declined");
    live.ask();
    live.until("Reason call_declined.");
    live.until("Save this change?");
    live.until("    1 - port = 80");
    live.until("    1 + port = 8080");
    live.until(&format!("    2   # {hidden}"));
    assert_eq!(now(), before, "the card changes nothing");
    live.bench.press("Decline");
    live.until("You declined it. Nothing was changed.");
    settle(live);
    assert_eq!(now(), before);

    // Someone else changes the file while the card is open: theirs stays.
    queue("call_conflict");
    live.ask();
    live.until("Reason call_conflict.");
    live.until("Save this change?");
    let theirs = format!("{before}# theirs\n");
    std::fs::write(&file, &theirs).unwrap();
    live.bench.press("Save change");
    live.until("The file is no longer the version shown here, or is gone. Arcnix changed nothing.");
    settle(live);
    assert_eq!(now(), theirs);
    let refusal = provider.result("call_conflict").expect("an answer");
    assert!(refusal.contains("not the version you read"), "{refusal}");

    queue("call_saved");
    live.ask();
    live.until("Reason call_saved.");
    live.until("Save this change?");
    for _ in 0..3 {
        live.bench.press("Save change");
    }
    live.until("The file was saved with exactly this change.");
    settle(live);
    assert_eq!(now(), theirs.replace("port = 80\n", "port = 8080\n"));
    let receipt = provider.result("call_saved").expect("a receipt");
    assert!(receipt.contains("saved"), "{receipt}");
    live.bench.press("Activity log");
    live.until("Saved.");
    let shown = live.bench.texts();
    // The file fixture cannot say who the account is, and the log does not hide that.
    let title = "File edit · Privileges unknown, possibly root";
    assert!(shown.iter().any(|line| line == title), "{shown:#?}");
    for private in [hidden.as_str(), "8080", "panel-edit", "Reason"] {
        assert!(
            !shown.iter().any(|line| line.contains(private)),
            "{private}"
        );
    }
    assert!(
        !provider.received().contains(&hidden),
        "the model never saw that line"
    );
    let journal = desk.journal();
    assert!(!journal.is_empty());
    // Not the bare number: the journal's digests can hold those digits by chance.
    for private in [hidden.as_str(), "port =", "panel-edit"] {
        assert!(!journal.contains(private), "{private} is in the journal");
    }
    desk.quit();
    std::fs::remove_file(file).unwrap();
}

/// M2c's saves on a real server, from the scripted model to the file: the disposable VM of
/// tools/copilot_command_vm.py, with its sshd and sudo. The account may read root's file and not
/// change it. Its own save fails and stays failed; the administrator's is another card, asks for
/// sudo's password there, and saves once. The files keep who can open them.
#[cfg(feature = "copilot-edits")]
#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_PACKAGE and the disposable command VM"]
fn an_administrators_save_goes_through_the_panel() {
    use arcnix_core::connection::remote::PendingConnection;

    let ready = std::env::var("ARCNIX_TEST_COMMAND_VM").expect("set it");
    let ready: Value = serde_json::from_slice(&std::fs::read(ready).unwrap()).unwrap();
    let addr: std::net::SocketAddrV4 = ready["address"].as_str().unwrap().parse().unwrap();
    assert!(addr.ip().is_private(), "only a local VM");
    let password = |name: &str| ready["accounts"][name].as_str().unwrap().to_owned();
    let profile = |name: &str| ServerProfile {
        id: SERVER.into(),
        name: "Command VM".into(),
        host: addr.ip().to_string(),
        port: addr.port(),
        username: name.into(),
        auth: AuthMethod::Password,
        ..Default::default()
    };
    let sign_in = |name: &str| {
        let pending = PendingConnection::open(&profile(name)).unwrap();
        let fingerprint = pending.fingerprint().to_owned();
        pending.authenticate(&password(name), &fingerprint).unwrap()
    };
    let (root, denied) = (sign_in("root"), sign_in("denied"));
    let run = |command: String| {
        let done = root.exec(&command).unwrap();
        assert_eq!(done.exit_code, 0, "{command}: {}", done.stderr);
        done.stdout
    };
    let dir = format!("/var/tmp/arcnix-panel-{}", std::process::id());
    let path = format!("{dir}/app.conf");
    // Open to all by its mode, but for the account "denied".
    let list = "import os,pwd,struct,sys; e=lambda t,p,i=0xffffffff: struct.pack(\"<HHI\",t,p,i); os.setxattr(sys.argv[1],\"system.posix_acl_access\",struct.pack(\"<I\",2)+e(1,6)+e(2,0,pwd.getpwnam(\"denied\").pw_uid)+e(4,4)+e(16,4)+e(32,4))";
    run(format!(
        "mkdir -m 755 {dir} && printf 'port = 80\\n' > {path} && chmod 644 {path} && python3 -c '{list}' {path}"
    ));
    let now = || run(format!("stat -c '%U %a' {path}; cat {path}"));
    let shut_out = || denied.exec(&format!("cat {path}")).unwrap().exit_code != 0;
    assert_eq!(now(), "root 644\nport = 80\n");
    assert!(shut_out());

    let desk = desk(&profile("deploy"), &password("deploy"), 94);
    let (live, provider) = (&desk.live, &desk.provider);
    let queue = |id: &str, administrator: bool| {
        let token = desk.token_read(&format!("{id}_read"), &path);
        let args = json!({
            "path": path, "version": token,
            "reason": format!("Reason {id}."), "administrator": administrator,
            "edits": [{"current": "port = 80\n", "replacement": "port = 8080\n"}],
        });
        provider.queue(id, servers::EDIT_TOOL, args);
    };

    queue("call_account", false);
    live.ask();
    live.until("Reason call_account.");
    live.until("Save this change?");
    live.bench.press("Save change");
    live.until("It could not be saved. Nothing was changed.");
    settle(live);
    let texts = live.bench.texts();
    assert!(!texts.iter().any(|text| text.contains("as administrator?")));
    assert_eq!(now(), "root 644\nport = 80\n");

    queue("call_root", true);
    live.ask();
    live.until("Reason call_root.");
    live.until("Save this change as administrator?");
    live.until("    1 + port = 8080");
    live.until(&path);
    live.bench.press("Save as administrator");
    live.until("sudo needs the password of deploy.");
    assert!(live.bench.types("not-the-password"));
    live.bench.press("Save as administrator");
    live.until("sudo did not accept that password. Nothing was changed.");
    assert_eq!(now(), "root 644\nport = 80\n");
    assert!(live.bench.types(&password("deploy")));
    for _ in 0..3 {
        live.bench.press("Save as administrator");
    }
    live.until("The file was saved with exactly this change.");
    settle(live);
    assert_eq!(now(), "root 644\nport = 8080\n");
    assert!(shut_out(), "the account the list keeps out is still out");
    let receipt = provider.result("call_root").expect("a receipt");
    assert!(receipt.contains("saved"), "{receipt}");
    let (journal, told) = (desk.journal(), provider.received());
    assert!(journal.contains("applied") && journal.contains("unchanged"));
    for private in [password("deploy").as_str(), "not-the-password"] {
        assert!(!journal.contains(private) && !told.contains(private));
    }
    desk.quit();
    run(format!("rm -r {dir}"));
}

/// Waits until no turn runs in the panel's conversation.
#[cfg(any(
    feature = "copilot-commands",
    feature = "copilot-edits",
    all(feature = "copilot-local-commands", target_os = "macos"),
    all(feature = "copilot-local", windows)
))]
fn settle(live: &Live) {
    let deadline = Instant::now() + WAIT;
    loop {
        while let Ok(report) = live.reports.try_recv() {
            live.bench.ui.state.revise(|s| apply(s, report));
        }
        let running = live.bench.ui.state.with(|s| {
            let session = s.copilot_panel.conversation.as_ref();
            session
                .and_then(|session| s.copilot.views.get(session))
                .is_none_or(|view| view.running)
        });
        if !running {
            return;
        }
        assert!(Instant::now() < deadline, "the turn did not end");
        std::thread::sleep(Duration::from_millis(20));
    }
}
