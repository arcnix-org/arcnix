//! Contract tests against the pinned Octos runtime, with OpenAI-compatible stubs on loopback.
//!
//! `ARCNIX_TEST_OCTOS_PACKAGE` names a package of the pinned build from `arcnix-org/octos-build`,
//! which each test installs into its own folders. Without it, `ARCNIX_TEST_OCTOS_BINARY` names the
//! executable (octos 2.1.0, commit 2bf49c1d, built with `--no-default-features --features api`).
//! Every key is fake, and no request leaves loopback.
#![cfg(any(unix, all(windows, target_arch = "x86_64")))]
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use std::{fs, thread};

use anyhow::{Context, Result, ensure};
use arcnix_core::automation::copilot::connection::{Connection, Event};
use arcnix_core::automation::copilot::executor::{
    Approval, Doubt, Fetch, Identity as Reader, Output, Run, RunCard, RunEnd, ToolHost, Work,
};
use arcnix_core::automation::copilot::handshake::{self, Capabilities};
use arcnix_core::automation::copilot::host::{Command, ConversationView, Done, Refusal};
use arcnix_core::automation::copilot::journal::Finish;
use arcnix_core::automation::copilot::runtime::{LOCKED_MARKER, Layout, Owner, child_env, command};
use arcnix_core::automation::copilot::server_tools::version_token;
use arcnix_core::automation::copilot::servers;
use arcnix_core::automation::copilot::settings::{
    self, Account, Committed, Expected, KeyStore, read_committed, save_key, save_settings,
};
use arcnix_core::automation::copilot::supervisor::{Package, Supervisor};
use arcnix_core::automation::copilot::worker::{Item, RunShown};
use arcnix_core::config::model::ServerProfile;
use arcnix_core::config::store::ConfigStore;
use arcnix_core::files::text_files::Version;
use arcnix_core::software::octos;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const FAKE_KEY: &str = "fake-key-contract-a";
const TIMEOUT: Duration = Duration::from_secs(30);

/// One request as the stub saw it. The key is recorded only as a label.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Request {
    method: String,
    /// The request target, exactly as sent.
    path: String,
    key: &'static str,
    /// The body's length, or `None` for framing the stub does not read, such as chunked.
    body: Option<usize>,
    /// The body as text, for finding what a message carried.
    text: String,
}

/// A provider endpoint on loopback that records every request.
struct Stub {
    base_url: String,
    requests: Arc<Mutex<Vec<Request>>>,
    /// The tool call each message from the person is answered with: a model name and arguments.
    call: Arc<Mutex<Option<(String, Value)>>>,
    /// While a test holds this, a streamed reply stops after its first part.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    gate: Arc<Mutex<()>>,
}
impl Stub {
    fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let base_url = format!("http://{}/v1", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let call = Arc::new(Mutex::new(None));
        let calls = Arc::clone(&call);
        let gate = Arc::new(Mutex::new(()));
        let held = Arc::clone(&gate);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (recorded, calls) = (Arc::clone(&recorded), Arc::clone(&calls));
                let held = Arc::clone(&held);
                thread::spawn(move || {
                    let call = calls.lock().unwrap().clone();
                    let _ = serve(stream, &recorded, call, &held);
                });
            }
        });
        Ok(Self {
            base_url,
            requests,
            call,
            gate,
        })
    }
    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
    /// The completion requests so far: every request that carries a body.
    fn completions(&self) -> Vec<Request> {
        self.requests()
            .into_iter()
            .filter(|request| request.method == "POST")
            .collect()
    }
    /// Waits until no request has arrived for a second, then returns them all.
    fn settle(&self) -> Vec<Request> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let (mut seen, mut since) = (self.requests().len(), Instant::now());
        while Instant::now() < deadline && since.elapsed() < Duration::from_secs(1) {
            thread::sleep(Duration::from_millis(100));
            let now = self.requests().len();
            if now != seen {
                (seen, since) = (now, Instant::now());
            }
        }
        self.requests()
    }
}

fn serve(
    stream: TcpStream,
    recorded: &Mutex<Vec<Request>>,
    call: Option<(String, Value)>,
    gate: &Mutex<()>,
) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or("").to_owned(),
        parts.next().unwrap_or("").to_owned(),
    );
    let (mut length, mut key, mut framed) = (0usize, "none", true);
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        let (name, value) = header.split_once(':').unwrap_or((header, ""));
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => match value.parse() {
                Ok(value) => length = value,
                Err(_) => framed = false,
            },
            "transfer-encoding" => framed = false,
            "authorization" | "x-api-key" | "api-key" => {
                key = if value.trim_start_matches("Bearer ") == FAKE_KEY {
                    "fake-a"
                } else {
                    "unknown"
                };
            }
            _ => {}
        }
    }
    let mut body = Vec::new();
    if framed {
        body = vec![0; length];
        reader.read_exact(&mut body)?;
    }
    recorded.lock().unwrap().push(Request {
        method: method.clone(),
        path: path.clone(),
        key,
        body: framed.then_some(length),
        text: String::from_utf8_lossy(&body).into_owned(),
    });
    let request = serde_json::from_slice::<Value>(&body).unwrap_or_default();
    if method == "POST" && request["stream"] == json!(true) {
        let asked = request["messages"]
            .as_array()
            .and_then(|messages| messages.last())
            .is_some_and(|last| last["role"] == "user");
        return answer_streamed(stream, call.filter(|_| asked), gate);
    }
    let (status, body) = match (method.as_str(), path.as_str()) {
        _ if !framed => ("400 Bad Request", json!({"error": {"message": "framing"}})),
        ("GET", "/v1/models") => (
            "200 OK",
            json!({"object": "list", "data": [{"id": "mock-model", "object": "model"}]}),
        ),
        ("POST", _) => (
            "200 OK",
            json!({"id": "stub", "object": "chat.completion", "model": "mock-model",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}),
        ),
        _ => ("404 Not Found", json!({"error": {"message": "not found"}})),
    };
    let body = body.to_string();
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.0 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )?;
    Ok(())
}

/// One short streamed reply, as an OpenAI-compatible server sends it.
fn answer_streamed(
    mut stream: TcpStream,
    call: Option<(String, Value)>,
    gate: &Mutex<()>,
) -> Result<()> {
    let chunk = |delta: serde_json::Value, finish: serde_json::Value| {
        json!({"id": "stub", "object": "chat.completion.chunk", "model": "mock-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    };
    write!(
        stream,
        "HTTP/1.0 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
    )?;
    let (delta, finish) = match call {
        Some((name, args)) => (
            json!({"role": "assistant", "tool_calls": [{
                "index": 0, "id": format!("tc-{}", uuid_v4()), "type": "function",
                "function": {"name": name, "arguments": args.to_string()},
            }]}),
            json!("tool_calls"),
        ),
        None => (json!({"role": "assistant", "content": "ok"}), json!("stop")),
    };
    for event in [chunk(delta, json!(null)), chunk(json!({}), finish)] {
        write!(stream, "data: {event}\n\n")?;
        drop(gate.lock());
    }
    write!(stream, "data: [DONE]\n\n")?;
    Ok(())
}

fn socket_directory() -> Result<Option<PathBuf>> {
    #[cfg(unix)]
    {
        arcnix_core::automation::copilot::runtime::runtime_dir().map(Some)
    }
    #[cfg(windows)]
    Ok(None)
}

/// The pinned runtime: installed from the package under `layout`, as the app installs it, or the
/// executable named directly.
fn binary(layout: &Layout) -> Result<PathBuf> {
    if let Some(package) = std::env::var_os("ARCNIX_TEST_OCTOS_PACKAGE") {
        let component = octos::install_local(layout.base(), Path::new(&package), || Ok(()))?;
        return Ok(component.executable().to_path_buf());
    }
    let path = PathBuf::from(std::env::var("ARCNIX_TEST_OCTOS_BINARY")?);
    ensure!(path.is_file(), "{} is not a file", path.display());
    Ok(path)
}

/// The one fake key, as the keychain would hold it.
struct FakeKey;
impl KeyStore for FakeKey {
    fn read(&self, _provider: &str) -> Result<Zeroizing<String>> {
        Ok(Zeroizing::new(FAKE_KEY.into()))
    }
    fn write(&self, _provider: &str, key: &str) -> Result<()> {
        ensure!(key == FAKE_KEY, "only the fake key");
        Ok(())
    }
    fn delete(&self, _provider: &str) -> Result<()> {
        Ok(())
    }
}

/// Custom (OpenAI-compatible) at the stub with the fake key, saved and committed the way Settings
/// does it, in `root/settings/`.
fn settings_for(stub: &Stub, root: &Path) -> Result<Committed> {
    let folder = root.join("settings");
    fs::create_dir_all(&folder)?;
    let path = folder.join("config.json");
    let shown = Expected::of(&settings::current(&path)?);
    let saved = save_settings(&path, &shown, |ai| {
        ai.provider = "custom".into();
        ai.model = "mock-model".into();
        ai.endpoint = stub.base_url.clone();
    })?;
    let expected = Expected::of(&saved.settings.ai);
    save_key(&path, &FakeKey, &expected, FAKE_KEY, Account::Same)?;
    let committed = read_committed(&path, &FakeKey)?;
    let route = committed.route();
    ensure!(
        (
            route.family.as_str(),
            route.api_type.as_deref(),
            route.keyed
        ) == ("custom", Some("openai"), true),
        "{route:?}"
    );
    Ok(committed)
}

/// A second configuration of the same settings, after the first was spent on a broken profile.
fn reconfigured(committed: &Committed, root: &Path) -> Result<Committed> {
    let path = root.join("settings").join("config.json");
    ensure!(settings::freshness(&path)? == committed.freshness());
    read_committed(&path, &FakeKey)
}

/// Everything under `root` that is not a folder, relative to it. A folder that cannot be read
/// fails the test.
fn files(root: &Path) -> Result<BTreeSet<PathBuf>> {
    let mut found = BTreeSet::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(folder) = pending.pop() {
        for entry in fs::read_dir(&folder).with_context(|| format!("{}", folder.display()))? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                pending.push(path);
            } else {
                found.insert(path.strip_prefix(root)?.to_path_buf());
            }
        }
    }
    Ok(found)
}

/// Decision 10's allowance for one phase: bodyless GETs of exactly these targets, each at most
/// once. Sending none is allowed too.
fn within_allowance(phase: &str, requests: &[Request], allowed: &[&str]) {
    for request in requests {
        assert!(
            request.method == "GET"
                && allowed.contains(&request.path.as_str())
                && request.body == Some(0),
            "{phase}: {request:?} is outside the allowance, in {requests:?}"
        );
    }
    for target in allowed {
        let count = requests
            .iter()
            .filter(|request| request.path == *target)
            .count();
        assert!(
            count <= 1,
            "{phase}: {target} {count} times, in {requests:?}"
        );
    }
}

fn targets(requests: &[Request]) -> Vec<(&str, &str)> {
    let mut targets: Vec<_> = requests
        .iter()
        .map(|request| (request.path.as_str(), request.key))
        .collect();
    targets.sort_unstable();
    targets
}

#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_BINARY, the pinned Octos runtime"]
fn the_pinned_runtime_starts_scoped_and_contacts_only_its_endpoint() -> Result<()> {
    let (stub, decoy) = (Stub::start()?, Stub::start()?);
    let root = tempfile::tempdir()?;
    let layout = Layout::open(&root.path().join("apps").join("octos"))?;
    let binary = binary(&layout)?;
    let owner = Owner::acquire(&layout)?.context("the copilot is free")?;
    let committed = settings_for(&stub, root.path())?;
    let route = committed.route().clone();
    let snapshot = owner.configure(&committed)?;
    let runtime_dir = socket_directory()?;
    let runtime = owner.start(&binary, &snapshot, &committed, runtime_dir.as_deref())?;

    let capabilities = handshake::handshake(&runtime.connection, "contract", &route, TIMEOUT);
    let capabilities = match capabilities {
        Ok(capabilities) => capabilities,
        Err(error) => {
            let tail = runtime.stop(Duration::from_secs(5))?.tail;
            anyhow::bail!("{error}\n{tail}");
        }
    };
    // Every optional method is offered on scoped stdio, so the profile checks ran.
    let all = Capabilities {
        session_delete: true,
        title_set: true,
        llm_list: true,
        sub_providers_list: true,
        lifecycle_notice: true,
    };
    assert_eq!(capabilities, all);
    let at_launch = stub.settle();

    // The first session/open after a start may ask for the model list once more (decision 10).
    let session = format!("_main:api:{}", uuid_v4());
    runtime.connection.call(
        "session/open",
        json!({"session_id": session, "profile_id": "_main", "work_mode": "chat"}),
        TIMEOUT,
    )?;
    let set = runtime.connection.call(
        "session/tool_list/set",
        json!({"session_id": session, "generic_tools": ["ask_user_question"]}),
        TIMEOUT,
    )?;
    let got = runtime.connection.call(
        "session/tool_list/get",
        json!({"session_id": session}),
        TIMEOUT,
    )?;
    assert_eq!(
        (
            set["version"].is_u64(),
            &got["status"],
            &got["generic_tools"]
        ),
        (true, &json!("set"), &json!(["ask_user_question"]))
    );
    let after_open = stub.settle();
    assert!(
        snapshot.profile_unchanged(&layout),
        "the runtime does not rewrite _main.json"
    );

    let stopped = runtime.stop(Duration::from_secs(10))?;
    assert!(
        stopped.by_itself,
        "the runtime exits when its input closes: {}",
        stopped.tail
    );

    // Decision 10 allows, per phase, at most these bodyless GETs, and nothing reaches another
    // endpoint.
    let opened = &after_open[at_launch.len()..];
    within_allowance("launch", &at_launch, &["/props", "/v1/models"]);
    within_allowance("first open", opened, &["/v1/models"]);
    assert!(decoy.requests().is_empty(), "{:?}", decoy.requests());
    // What the pinned build (2bf49c1d) does within that allowance: all of it, with the key. A new
    // pin may send less.
    assert_eq!(
        (targets(&at_launch), targets(opened)),
        (
            vec![("/props", "fake-a"), ("/v1/models", "fake-a")],
            vec![("/v1/models", "fake-a")]
        ),
        "the pinned build's requests changed"
    );

    // Nothing lands in the private home or the working folder, and only Arcnix's files in state/
    // and config/.
    assert_eq!(
        files(&layout.home())?,
        BTreeSet::new(),
        "the private home stays empty"
    );
    assert_eq!(files(&layout.workspace())?, BTreeSet::new());
    // Octos also keeps a daily serve log in its state home, not recorded in M0: paths, endpoint
    // and model. It must not hold the key.
    let state = files(&layout.state())?;
    for log in state.iter().filter(|path| path.starts_with("logs")) {
        let name = log.file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with("serve.") && name.ends_with(".log"),
            "{state:?}"
        );
        let text = fs::read_to_string(layout.state().join(log))?;
        assert!(!text.contains(FAKE_KEY), "the serve log holds the key");
    }
    let others: BTreeSet<_> = state
        .iter()
        .filter(|path| !path.starts_with("logs"))
        .cloned()
        .collect();
    assert_eq!(
        others,
        BTreeSet::from([PathBuf::from("profiles/_main.json")])
    );
    assert_eq!(
        files(&layout.config())?,
        BTreeSet::from([PathBuf::from("config.json")])
    );
    let instance = files(&layout.instance())?;
    assert!(
        instance.contains(Path::new("profiles/_main/data/AGENTS.md")),
        "{instance:?}"
    );

    // The key reaches the runtime only through its environment: no file under apps/octos holds it.
    // The control socket is the one entry that cannot be read, and it is skipped by name, as is
    // the installed package, which was built before the key existed.
    #[cfg(unix)]
    let socket = layout.canonical_socket();
    for file in files(layout.base())? {
        let path = layout.base().join(&file);
        // Windows enforces the owner's byte-range lock even for a second read
        // in this process. Check that the lock contains no data without opening it.
        #[cfg(windows)]
        if file == Path::new("lifecycle.lock") {
            assert_eq!(fs::metadata(&path)?.len(), 0);
            continue;
        }
        if file.starts_with("runtime") {
            continue;
        }
        #[cfg(unix)]
        if path == socket && fs::symlink_metadata(&path)?.file_type().is_socket() {
            continue;
        }
        let bytes = fs::read(&path).with_context(|| format!("{}", path.display()))?;
        let holds = bytes
            .windows(FAKE_KEY.len())
            .any(|window| window == FAKE_KEY.as_bytes());
        assert!(!holds, "{} holds the key", file.display());
    }

    // Delete all copilot data, including a relocated control socket.
    let pointer = fs::read_to_string(layout.socket_pointer())
        .ok()
        .map(|text| PathBuf::from(text.trim()));
    owner.delete_all(runtime_dir.as_deref())?;
    let left: BTreeSet<_> = fs::read_dir(layout.base())?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    // The installed package and its lock stay, when the test installed one.
    let kept = BTreeSet::from(["install.lock", "lifecycle.lock", "runtime"].map(String::from));
    assert!(
        left.contains("lifecycle.lock") && left.is_subset(&kept),
        "{left:?}"
    );
    if let Some(socket) = pointer {
        assert!(!socket.exists(), "{} was removed", socket.display());
    }
    Ok(())
}

#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_BINARY, the pinned Octos runtime"]
fn a_second_server_on_the_same_folders_reports_the_lock() -> Result<()> {
    let stub = Stub::start()?;
    let root = tempfile::tempdir()?;
    let layout = Layout::open(&root.path().join("apps").join("octos"))?;
    let binary = binary(&layout)?;
    let owner = Owner::acquire(&layout)?.context("the copilot is free")?;
    assert!(
        Owner::acquire(&layout)?.is_none(),
        "Arcnix's own lock comes first"
    );
    let committed = settings_for(&stub, root.path())?;
    let route = committed.route().clone();
    let snapshot = owner.configure(&committed)?;
    let runtime_dir = socket_directory()?;
    let first = owner.start(&binary, &snapshot, &committed, runtime_dir.as_deref())?;
    handshake::handshake(&first.connection, "contract", &route, TIMEOUT)?;

    // A leftover child, started past Arcnix's lock: Octos's own lock refuses it.
    let env = child_env(&layout, runtime_dir.as_deref(), Some(FAKE_KEY));
    let (second, _events) = Connection::spawn(&mut command(&binary, &layout, &env))?;
    let mut stderr = second.take_stderr().context("stderr is piped")?;
    let hello = second.call(
        "client_hello",
        handshake::client_hello("contract"),
        Duration::from_secs(10),
    );
    let mut text = String::new();
    second.stop(Duration::from_secs(5))?;
    stderr.read_to_string(&mut text)?;
    assert!(
        hello.is_err(),
        "the second server does not answer: {hello:?}"
    );
    assert!(text.contains(LOCKED_MARKER), "{text}");

    let stopped = first.stop(Duration::from_secs(10))?;
    assert!(stopped.by_itself);
    // With the first runtime gone, the folders start again, and the runtime left the configured
    // files as they were.
    let again = owner.start(&binary, &snapshot, &committed, runtime_dir.as_deref())?;
    handshake::handshake(&again.connection, "contract", &route, TIMEOUT)?;
    again.stop(Duration::from_secs(10))?;
    owner.delete_all(runtime_dir.as_deref())?;
    Ok(())
}

#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_BINARY, the pinned Octos runtime"]
fn a_profile_the_runtime_cannot_load_is_a_start_failure() -> Result<()> {
    let stub = Stub::start()?;
    let root = tempfile::tempdir()?;
    let layout = Layout::open(&root.path().join("apps").join("octos"))?;
    let binary = binary(&layout)?;
    let owner = Owner::acquire(&layout)?.context("the copilot is free")?;
    let committed = settings_for(&stub, root.path())?;
    let route = committed.route().clone();
    let snapshot = owner.configure(&committed)?;
    fs::write(layout.profile_path(), b"{\"id\": \"_main\"}")?;
    let runtime_dir = socket_directory()?;
    // Launch refuses the changed profile before anything is spawned.
    let refused = owner
        .launch(
            &binary,
            &snapshot,
            &committed,
            runtime_dir.as_deref(),
            "contract",
            None,
        )
        .map(drop)
        .expect_err("a changed profile is refused");
    assert!(refused.to_string().contains("changed after"), "{refused}");
    assert!(stub.requests().is_empty(), "nothing was spawned");

    // Past that check, the pinned build still answers the capability check, and the handshake's
    // route check stops it.
    let env = child_env(&layout, runtime_dir.as_deref(), Some(FAKE_KEY));
    let (broken, _events) = Connection::spawn(&mut command(&binary, &layout, &env))?;
    let failure = handshake::handshake(&broken, "contract", &route, TIMEOUT)
        .map(drop)
        .expect_err("a broken profile never completes the handshake");
    broken.stop(Duration::from_secs(10))?;
    assert!(
        failure.to_string().contains("names another route"),
        "{failure}"
    );

    // The stopped runtime released the instance folder: a good profile starts again.
    let committed = reconfigured(&committed, root.path())?;
    let snapshot = owner.configure(&committed)?;
    let (again, _) = owner.launch(
        &binary,
        &snapshot,
        &committed,
        runtime_dir.as_deref(),
        "contract",
        None,
    )?;
    assert!(again.stop(Duration::from_secs(10))?.by_itself);
    owner.delete_all(runtime_dir.as_deref())?;
    Ok(())
}

/// A random version-4 UUID, enough for a session id.
fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("random bytes");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// Reads nothing: the conversation in these tests never reaches a server.
struct NoReads;
impl ToolHost for NoReads {
    fn fetch(&self, _: &Fetch<'_>) -> Result<Value, String> {
        Err("not in this test".into())
    }
    fn known_secrets(&self, _: &Reader, _: Option<u64>) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn current_secrets(&self, _: &Reader) -> Option<Vec<String>> {
        Some(Vec::new())
    }
}

/// A trusted server that allows metadata, saved in the settings at `path`.
fn save_server(path: &Path) -> Result<()> {
    let store = ConfigStore::at(path.to_path_buf());
    let mut config = store.load()?;
    let profile = ServerProfile {
        id: "server-1".into(),
        name: "Web".into(),
        host: "web-01.example.net".into(),
        port: 22,
        username: "deploy".into(),
        ..ServerProfile::default()
    };
    let fingerprint = {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD_NO_PAD.encode([42u8; 32]);
        format!("SHA256:{encoded}")
    };
    config.trust_host(&profile.host, 22, &fingerprint)?;
    config.servers.push(profile);
    store.save(&config)?;
    Ok(())
}

/// Delivers the runtime's messages, as the app's thread does between commands.
fn pump<H: ToolHost>(
    supervisor: &mut Supervisor<H, Package, FakeKey>,
    events: &mut Vec<mpsc::Receiver<Event>>,
) {
    if let Some(started) = supervisor.take_events() {
        events.push(started);
    }
    let pending: Vec<Event> = events.iter().flat_map(|events| events.try_iter()).collect();
    for event in pending {
        supervisor.on_event(event);
    }
}

/// Waits until `stub` has received a completion that carries `marker`.
fn wait_for_completion(stub: &Stub, marker: &str) -> Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if stub
            .completions()
            .iter()
            .any(|request| request.text.contains(marker))
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    anyhow::bail!(
        "no completion carried {marker}: {:?}",
        targets(&stub.requests())
    )
}

/// Requests other than completions are the runtime's own discovery: bodyless GETs of the model
/// list or the server's properties (decision 10).
fn only_discovery(phase: &str, requests: &[Request]) {
    for request in requests.iter().filter(|request| request.method != "POST") {
        assert!(
            request.method == "GET"
                && ["/v1/models", "/props"].contains(&request.path.as_str())
                && request.body == Some(0),
            "{phase}: {request:?}"
        );
    }
}

/// Slice 5 review 5, finding 1, with the pinned runtime and two loopback providers. A first
/// message sent while A was shown and handled after B was saved is refused before a conversation
/// starts: neither provider receives it. The same text sent again for the destination now shown
/// reaches B, and A never receives a completion.
#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_BINARY, the pinned Octos runtime"]
fn a_queued_first_message_reaches_only_the_recipient_it_was_sent_for() -> Result<()> {
    let (a, b) = (Stub::start()?, Stub::start()?);
    let root = tempfile::tempdir()?;
    let layout = Layout::open(&root.path().join("apps").join("octos"))?;
    let executable = binary(&layout)?;
    let owner = Owner::acquire(&layout)?.context("the copilot is free")?;
    settings_for(&a, root.path())?;
    let path = root.path().join("settings").join("config.json");
    save_server(&path)?;
    let package = Package::new(executable.clone(), "contract");
    let mut supervisor = Supervisor::new(owner, path.clone(), FakeKey, package, Arc::new(NoReads))
        .with_any_provider();
    supervisor.start().map_err(anyhow::Error::msg)?;
    let mut events = Vec::new();
    pump(&mut supervisor, &mut events);
    let shown = supervisor.destination().context("running")?.clone();
    let marker = format!("queued-{}", uuid_v4());
    let queued = Command::Send {
        server: "server-1".into(),
        session: None,
        text: format!("Is {marker} up?"),
        expected: shown.expected("server-1"),
        context: None,
        attachments: Vec::new(),
    };

    // Endpoint B is saved before the queued message is handled.
    let current = settings::current(&path)?;
    save_settings(&path, &Expected::of(&current), |ai| {
        ai.endpoint = b.base_url.clone();
    })?;
    assert_eq!(supervisor.handle(queued), Err(Refusal::Moved));
    pump(&mut supervisor, &mut events);
    let now = supervisor.destination().context("restarted")?.clone();
    assert_ne!(now.recipient, shown.recipient);
    assert!(now.label.contains(&b.base_url), "{}", now.label);
    let (after_a, after_b) = (a.settle(), b.settle());
    assert_eq!(a.completions(), [], "A: {:?}", targets(&after_a));
    assert_eq!(b.completions(), [], "B: {:?}", targets(&after_b));

    // Sent again for the destination shown now, it reaches B.
    let again = Command::Send {
        server: "server-1".into(),
        session: None,
        text: format!("Is {marker} up?"),
        expected: now.expected("server-1"),
        context: None,
        attachments: Vec::new(),
    };
    let Ok(Done::Shown(session)) = supervisor.handle(again) else {
        anyhow::bail!("the fresh message was not sent")
    };
    wait_for_completion(&b, &marker)?;
    let deadline = Instant::now() + TIMEOUT;
    let replied = |supervisor: &Supervisor<_, _, _>| {
        supervisor.views().into_iter().any(|(id, view)| {
            id == session
                && !view.running
                && view.items.iter().any(
                    |item| matches!(item, Item::Reply { text, done: true, .. } if text == "ok"),
                )
        })
    };
    while !replied(&supervisor) && Instant::now() < deadline {
        pump(&mut supervisor, &mut events);
        thread::sleep(Duration::from_millis(100));
    }
    assert!(replied(&supervisor), "{:?}", supervisor.views());
    let (after_a, after_b) = (a.settle(), b.settle());
    assert_eq!(a.completions(), [], "A: {:?}", targets(&after_a));
    only_discovery("A", &after_a);
    only_discovery("B", &after_b);
    let carrying = b
        .completions()
        .into_iter()
        .filter(|request| request.text.contains(&marker))
        .count();
    assert_eq!(carrying, 1, "B: {:?}", targets(&after_b));
    drop(supervisor);

    // A cold start has only the saved index and the runtime's local transcript.
    let owner = Owner::acquire(&layout)?.context("the copilot is free again")?;
    let package = Package::new(executable.clone(), "contract");
    let mut cold = Supervisor::new(owner, path.clone(), FakeKey, package, Arc::new(NoReads))
        .with_any_provider();
    cold.start().map_err(anyhow::Error::msg)?;
    assert_eq!(
        cold.handle(Command::Open {
            server: "server-1".into(),
            session: None
        }),
        Ok(Done::Shown(session.clone()))
    );
    assert!(replied(&cold), "restored transcript: {:?}", cold.views());
    assert_eq!(b.completions().len(), 1, "resuming must not resend");

    // Exercise UTF-8 through the Windows pipes and continue the recovered session.
    let follow_up = "请继续说明";
    let expected = cold
        .destination()
        .context("running after resume")?
        .expected("server-1");
    assert_eq!(
        cold.handle(Command::Send {
            server: "server-1".into(),
            session: Some(session.clone()),
            text: follow_up.into(),
            expected,
            context: None,
            attachments: Vec::new(),
        }),
        Ok(Done::Shown(session.clone()))
    );
    let deadline = Instant::now() + TIMEOUT;
    loop {
        pump(&mut cold, &mut events);
        if cold.views().iter().any(|(id, view)| {
            id == &session
                && !view.running
                && view
                    .items
                    .iter()
                    .filter(|item| matches!(item, Item::Reply { done: true, .. }))
                    .count()
                    == 2
        }) {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "follow-up did not finish: {:?}",
            cold.views()
        );
        thread::sleep(Duration::from_millis(100));
    }
    let requests = b.completions();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].text.contains(&marker));
    assert!(requests[1].text.contains(follow_up));
    drop(cold);

    // Bound to B, it is read-only with A: a fresh runtime rebuilds it from its local transcript
    // without opening the session.
    let current = settings::current(&path)?;
    save_settings(&path, &Expected::of(&current), |ai| {
        ai.endpoint = a.base_url.clone();
    })?;
    let owner = Owner::acquire(&layout)?.context("the copilot is free a third time")?;
    let package = Package::new(executable, "contract");
    let mut other =
        Supervisor::new(owner, path, FakeKey, package, Arc::new(NoReads)).with_any_provider();
    other.start().map_err(anyhow::Error::msg)?;
    assert_eq!(
        other.handle(Command::Open {
            server: "server-1".into(),
            session: Some(session.clone())
        }),
        Ok(Done::Shown(session.clone()))
    );
    let view = other
        .views()
        .into_iter()
        .find(|(id, _)| *id == session)
        .context("shown")?
        .1;
    assert!(view.read_only.is_some() && !view.registered, "{view:?}");
    assert!(replied(&other), "read-only transcript: {:?}", other.views());
    assert_eq!(a.completions(), [], "nothing sent to A");
    assert_eq!(b.completions().len(), 2, "nothing resent to B");
    Ok(())
}

/// Runs commands without a server, counting them. While `hold` is set, one that was sent goes on
/// until it is told to stop, and its end is not known.
#[derive(Default)]
struct Runs {
    executed: Mutex<Vec<String>>,
    hold: std::sync::atomic::AtomicBool,
}
impl ToolHost for Runs {
    fn fetch(&self, _: &Fetch<'_>) -> Result<Value, String> {
        Err("not in this test".into())
    }
    fn known_secrets(&self, _: &Reader, _: Option<u64>) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn current_secrets(&self, _: &Reader) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn run(&self, run: &Run<'_>) -> (RunEnd, Output) {
        use std::sync::atomic::Ordering;
        let mut output = Output::default();
        match run.submit() {
            Ok(command) => self
                .executed
                .lock()
                .unwrap()
                .push(command.into_line().unwrap()),
            Err(kind) => return (RunEnd::Refused(kind), output),
        }
        run.started();
        output.stdout(b"marker-output");
        if self.hold.load(Ordering::Acquire) {
            let until = Instant::now() + TIMEOUT;
            while !run.cancelled() && Instant::now() < until {
                thread::sleep(Duration::from_millis(10));
            }
            return (RunEnd::Unknown(Doubt::Stopped), output);
        }
        let finish = Finish {
            exit_code: 4,
            duration_ms: 1,
            stdout_bytes: 13,
            stderr_bytes: 0,
            complete: true,
        };
        (RunEnd::Finished(finish), output)
    }
}

type Copilot<H> = Supervisor<H, Package, FakeKey>;
type Events = Vec<mpsc::Receiver<Event>>;
fn say<H: ToolHost>(
    copilot: &mut Copilot<H>,
    session: Option<String>,
    text: &str,
) -> Result<String> {
    let expected = copilot
        .destination()
        .context("running")?
        .expected("server-1");
    let sent = copilot.handle(Command::Send {
        server: "server-1".into(),
        session,
        text: text.into(),
        expected,
        context: None,
        attachments: Vec::new(),
    });
    match sent {
        Ok(Done::Shown(session)) => Ok(session),
        other => anyhow::bail!("not sent: {other:?}"),
    }
}
fn until<H: ToolHost, T>(
    copilot: &mut Copilot<H>,
    events: &mut Events,
    what: &str,
    find: impl Fn(&ConversationView) -> Option<T>,
) -> Result<T> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        pump(copilot, events);
        copilot.on_reads_ready();
        if let Some(found) = copilot.views().iter().find_map(|(_, view)| find(view)) {
            return Ok(found);
        }
        ensure!(
            Instant::now() < deadline,
            "{what} did not happen: {:?}",
            copilot.views()
        );
        thread::sleep(Duration::from_millis(20));
    }
}
fn approve<H: ToolHost>(copilot: &mut Copilot<H>, card: &RunCard) -> Result<Done, Refusal> {
    copilot.handle(Command::ApproveRun(Approval {
        call_id: card.call_id.clone(),
        digest: card.digest.clone(),
        password: None,
    }))
}

/// M2b with the pinned runtime. It accepts the command's declaration and sends its calls to
/// Arcnix's own card; the model gets a receipt and never the output. A command stopped after it was
/// sent is unknown to the runtime too: it asks before the same call goes out again, and allowing
/// that runs nothing by itself. Arcnix's card follows, warns, and needs its own approval.
#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_BINARY, the pinned Octos runtime"]
fn a_command_runs_only_on_arcnixs_own_approval() -> Result<()> {
    use std::sync::atomic::Ordering;
    let stub = Stub::start()?;
    let args = json!({"command": "touch marker-command", "reason": "A test."});
    *stub.call.lock().unwrap() = Some(("arcnix_server_run".into(), args));
    let root = tempfile::tempdir()?;
    let layout = Layout::open(&root.path().join("apps").join("octos"))?;
    let executable = binary(&layout)?;
    let owner = Owner::acquire(&layout)?.context("the copilot is free")?;
    settings_for(&stub, root.path())?;
    let path = root.path().join("settings").join("config.json");
    save_server(&path)?;
    let store = ConfigStore::at(path.clone());
    let config = store.load()?;
    let identity = servers::identity(&config, &config.servers[0]).context("trusted")?;

    let runs = Arc::new(Runs::default());
    let package = Package::new(executable, "contract");
    let mut copilot = Supervisor::new(owner, path, FakeKey, package, Arc::clone(&runs))
        .with_any_provider()
        .with_commands(true);
    assert_eq!(copilot.commands_error(), None);
    copilot.start().map_err(anyhow::Error::msg)?;
    let connected = Command::Connected {
        server: "server-1".into(),
        generation: Some(1),
        authenticated: Some(identity),
    };
    ensure!(copilot.handle(connected).is_ok());
    let mut events = Vec::new();

    let card = |view: &ConversationView| view.runs.first().cloned();
    let ended = |view: &ConversationView| (!view.running).then_some(());
    let count = || runs.executed.lock().unwrap().len();

    // Asked, then approved: once, and the model gets the receipt.
    let session = say(&mut copilot, None, "Please run it.")?;
    let first = until(&mut copilot, &mut events, "the first card", card)?;
    assert_eq!(first.work, Work::Command("touch marker-command".into()));
    assert_eq!((count(), first.unresolved.len()), (0, 0));
    ensure!(approve(&mut copilot, &first).is_ok());
    until(&mut copilot, &mut events, "the first turn's end", ended)?;
    assert_eq!(count(), 1);
    let told = stub.completions().last().context("a receipt")?.text.clone();
    assert!(told.contains("exit_code") && !told.contains("marker-output"));

    // Declined: nothing runs, and the model is told so.
    say(&mut copilot, Some(session.clone()), "Again.")?;
    let second = until(&mut copilot, &mut events, "the second card", card)?;
    let decline = Command::Decide {
        call_id: second.call_id,
        allow: false,
    };
    ensure!(copilot.handle(decline).is_ok());
    until(&mut copilot, &mut events, "the second turn's end", ended)?;
    let told = stub.completions().last().context("a refusal")?.text.clone();
    assert!(told.contains("declined"));
    assert_eq!(count(), 1);

    // Sent, then the turn is stopped: unknown on both sides.
    runs.hold.store(true, Ordering::Release);
    say(&mut copilot, Some(session.clone()), "Once more.")?;
    let third = until(&mut copilot, &mut events, "the third card", card)?;
    ensure!(approve(&mut copilot, &third).is_ok());
    let deadline = Instant::now() + TIMEOUT;
    while count() < 2 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let stop = Command::Stop {
        session: session.clone(),
    };
    ensure!(copilot.handle(stop).is_ok());
    until(&mut copilot, &mut events, "an unknown outcome", |view| {
        view.items.iter().find_map(|item| match item {
            Item::Run {
                shown: RunShown::Unknown { .. },
                ..
            } => Some(()),
            _ => None,
        })
    })?;
    until(&mut copilot, &mut events, "the third turn's end", ended)?;
    assert_eq!(count(), 2);
    runs.hold.store(false, Ordering::Release);

    // The same call again: the runtime asks first. Allowing that opens Arcnix's card, which warns.
    say(&mut copilot, Some(session), "And again.")?;
    let rerun = until(
        &mut copilot,
        &mut events,
        "the runtime's question",
        |view| {
            assert!(view.runs.is_empty(), "Arcnix's card comes after it");
            view.reruns.first().cloned()
        },
    )?;
    assert_eq!(count(), 2);
    let allow = Command::Rerun {
        approval_id: rerun.approval_id,
        allow: true,
    };
    ensure!(copilot.handle(allow).is_ok());
    let fourth = until(&mut copilot, &mut events, "the fourth card", card)?;
    assert_eq!((count(), fourth.unresolved.len()), (2, 1));
    // Not while it warns. Marking the earlier outcome as checked is a step of its own, and runs
    // nothing either.
    ensure!(approve(&mut copilot, &fourth).is_ok());
    let fourth = until(&mut copilot, &mut events, "the same card again", card)?;
    assert_eq!((count(), fourth.unresolved.len()), (2, 1));
    let checked = Command::CheckRuns {
        server: "server-1".into(),
        ops: vec![fourth.unresolved[0].op.clone()],
    };
    ensure!(copilot.handle(checked).is_ok());
    let fourth = until(&mut copilot, &mut events, "the card without it", card)?;
    assert_eq!((count(), fourth.unresolved.len()), (2, 0));
    ensure!(approve(&mut copilot, &fourth).is_ok());
    until(&mut copilot, &mut events, "the fourth turn's end", ended)?;
    assert_eq!(count(), 3);
    let journal = fs::read_to_string(layout.journal().join("commands.jsonl"))?;
    assert!(!journal.contains("marker"), "{journal}");
    Ok(())
}

/// One file, counting its saves (M2c).
struct File(Mutex<(String, usize)>);
impl File {
    fn version(&self) -> Version {
        let text = &self.0.lock().unwrap().0;
        Version {
            hash: Sha256::digest(text.as_bytes()).into(),
            size: text.len() as u64,
            modified: Some(1),
            mode: 0o600,
            uid: Some(1000),
            gid: Some(1000),
        }
    }
}
impl ToolHost for File {
    fn fetch(&self, _: &Fetch<'_>) -> Result<Value, String> {
        let text = self.0.lock().unwrap().0.clone();
        Ok(json!({"text": text, "version": self.version(), "euid": 1000}))
    }
    fn known_secrets(&self, _: &Reader, _: Option<u64>) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn current_secrets(&self, _: &Reader) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn run(&self, run: &Run<'_>) -> (RunEnd, Output) {
        let end = match run.submit() {
            Ok(submission) => {
                let change = submission.into_change().unwrap();
                let mut file = self.0.lock().unwrap();
                file.0 = String::from_utf8(change.bytes().to_vec()).unwrap();
                file.1 += 1;
                RunEnd::Applied {
                    duration: Duration::from_millis(1),
                }
            }
            Err(kind) => RunEnd::Refused(kind),
        };
        (end, Output::default())
    }
}

/// M2c with the pinned runtime. It accepts the edit's declaration, with its list of passages, and
/// sends a call with arguments near its 64 KiB limit whole to Arcnix's own card. Nothing is saved
/// before that card is approved, and the model gets a receipt without a word of the file. The same
/// edit again is a conflict: the file is another version now.
#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_BINARY, the pinned Octos runtime"]
fn an_edit_is_saved_only_on_arcnixs_own_approval() -> Result<()> {
    let stub = Stub::start()?;
    let file = Arc::new(File(Mutex::new(("port = 80\nmarker-secret\n".into(), 0))));
    let path = "/etc/app.conf";
    let token = version_token(path, &file.version()).map_err(anyhow::Error::msg)?;
    let long = format!(
        "port = 8080\n{}",
        "# a line of the new text\n".repeat(2_400)
    );
    let args = json!({
        "path": path, "version": token, "reason": "A test.",
        "edits": [{"current": "port = 80\n", "replacement": long}],
    });
    let size = args.to_string().len();
    ensure!((60_000..65_536).contains(&size), "near the limit: {size}");
    *stub.call.lock().unwrap() = Some(("arcnix_files_edit".into(), args));
    let root = tempfile::tempdir()?;
    let layout = Layout::open(&root.path().join("apps").join("octos"))?;
    let executable = binary(&layout)?;
    let owner = Owner::acquire(&layout)?.context("the copilot is free")?;
    settings_for(&stub, root.path())?;
    let settings = root.path().join("settings").join("config.json");
    save_server(&settings)?;
    let config = ConfigStore::at(settings.clone()).load()?;
    let identity = servers::identity(&config, &config.servers[0]).context("trusted")?;
    let package = Package::new(executable, "contract");
    let mut copilot = Supervisor::new(owner, settings, FakeKey, package, Arc::clone(&file))
        .with_any_provider()
        .with_edits(true);
    assert_eq!(copilot.commands_error(), None);
    copilot.start().map_err(anyhow::Error::msg)?;
    let connected = Command::Connected {
        server: "server-1".into(),
        generation: Some(1),
        authenticated: Some(identity),
    };
    ensure!(copilot.handle(connected).is_ok());
    let mut events = Vec::new();
    let ended = |view: &ConversationView| (!view.running).then_some(());
    let saves = || file.0.lock().unwrap().1;

    let session = say(&mut copilot, None, "Please change it.")?;
    let card = until(&mut copilot, &mut events, "the card", |view| {
        view.runs.first().cloned()
    })?;
    let change = card.work.change().context("an edit")?;
    assert_eq!((change.path(), change.counts()), (path, (2_401, 1)));
    assert_eq!(saves(), 0);
    ensure!(approve(&mut copilot, &card).is_ok());
    until(&mut copilot, &mut events, "the first turn's end", ended)?;
    assert_eq!(saves(), 1);
    assert_eq!(file.0.lock().unwrap().0, format!("{long}marker-secret\n"));
    let told = stub.completions().last().context("a receipt")?.text.clone();
    assert!(told.contains("saved") && !told.contains("marker-secret"));

    say(&mut copilot, Some(session), "Again.")?;
    until(&mut copilot, &mut events, "the second turn's end", |view| {
        assert!(view.runs.is_empty(), "no card for an old version");
        ended(view)
    })?;
    let told = stub.completions().last().context("a refusal")?.text.clone();
    assert!(told.contains("conflict"));
    assert_eq!(saves(), 1);
    let journal = fs::read_to_string(layout.journal().join("commands.jsonl"))?;
    assert!(!journal.contains("marker") && !journal.contains("app.conf"));
    Ok(())
}

/// Why Arcnix offers no spending limit (M2d). Over stdio the pinned runtime neither offers its
/// limits nor lets anyone read or set them. A limit written into its profile is kept, but a turn
/// that reaches it only waits: no request is sent, and nothing says why or asks. When a new pin
/// fails here, look at spending limits again.
#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_BINARY, the pinned Octos runtime"]
fn a_spending_limit_stops_a_turn_without_a_word() -> Result<()> {
    let stub = Stub::start()?;
    let root = tempfile::tempdir()?;
    let layout = Layout::open(&root.path().join("apps").join("octos"))?;
    let binary = binary(&layout)?;
    let owner = Owner::acquire(&layout)?.context("the copilot is free")?;
    owner.configure(&settings_for(&stub, root.path())?)?;
    let mut profile: Value = serde_json::from_slice(&fs::read(layout.profile_path())?)?;
    profile["config"]["spend_limits"] = json!({
        "daily_microusd": 10,
        "per_session_microusd": null,
        "model_pricing": {"mock-model": {"input_per_million": 1.0, "output_per_million": 2.0}},
    });
    fs::write(layout.profile_path(), serde_json::to_vec(&profile)?)?;
    let runtime_dir = socket_directory()?;
    let env = child_env(&layout, runtime_dir.as_deref(), Some(FAKE_KEY));
    let (runtime, events) = Connection::spawn(&mut command(&binary, &layout, &env))?;
    let call = |method: &str, params: Value| runtime.call(method, params, TIMEOUT);

    // Not offered, also to a client that asks for it.
    let mut hello = handshake::client_hello("contract");
    let features = hello["supported_features"].as_array_mut().unwrap();
    features.push(json!("spend.limits.v1"));
    call("client_hello", hello)?;
    let offered = call("config/capabilities/list", json!({}))?.to_string();
    assert!(
        offered.contains("turn/start") && !offered.contains("spend"),
        "{offered}"
    );
    let target = json!({"kind": "profile"});
    let limits = json!({"daily_microusd": null, "per_session_microusd": null});
    let set = json!({"target": target, "expected_revision": 0, "limits": limits});
    for (method, params) in [
        ("spend/limits/get", json!({"target": target})),
        ("spend/limits/set", set),
    ] {
        let refused = call(method, params).expect_err(method).to_string();
        assert!(refused.contains("not supported"), "{method}: {refused}");
    }

    let session = format!("_main:api:{}", uuid_v4());
    call(
        "session/open",
        json!({"session_id": session, "profile_id": "_main", "work_mode": "chat"}),
    )?;
    call(
        "session/tool_list/set",
        json!({"session_id": session, "generic_tools": ["ask_user_question"]}),
    )?;
    let turn = uuid_v4();
    let input = json!([{"kind": "text", "text": "hello"}]);
    call(
        "turn/start",
        json!({"session_id": session, "turn_id": turn, "input": input}),
    )?;
    // A turn within its limit ends in well under a second here.
    let mut told = Vec::new();
    let mut listen = |time: Duration| {
        let until = Instant::now() + time;
        while let Ok(event) = events.recv_timeout(until.saturating_duration_since(Instant::now())) {
            // `session/open` lists what the runtime offers, checked above.
            if let Event::Inbound(inbound) = event
                && inbound.method != "session/open"
            {
                told.push(format!("{} {}", inbound.method, inbound.params));
            }
        }
        told.join("\n").to_lowercase()
    };
    let before = listen(Duration::from_secs(8));
    assert!(before.contains("turn/started"), "{before}");
    for word in [
        "turn_terminal",
        "approval/requested",
        "spend",
        "limit reached",
    ] {
        assert!(!before.contains(word), "{word}: {before}");
    }
    assert!(stub.completions().is_empty(), "held back before it is sent");
    let stopped = call(
        "turn/interrupt",
        json!({"session_id": session, "turn_id": turn}),
    )?;
    assert_eq!(stopped["interrupted"], json!(true), "{stopped}");
    let after = listen(Duration::from_secs(3));
    assert!(!after.contains("spend"), "still no reason: {after}");
    assert!(stub.completions().is_empty());
    runtime.stop(Duration::from_secs(10))?;
    owner.delete_all(runtime_dir.as_deref())?;
    Ok(())
}

/// The key relay with the pinned runtime: the key is in none of the runtime's files, nor in the
/// environment any program of this account can read. A program that takes the token from there
/// gets nothing, and a reply is shown while the provider is still sending it.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_BINARY, the pinned Octos runtime"]
fn the_provider_key_stays_in_arcnix() -> Result<()> {
    use std::process::Command as Program;
    let output = |program: &mut Program| -> Result<String> {
        Ok(String::from_utf8_lossy(&program.output()?.stdout).into_owned())
    };
    let stub = Stub::start()?;
    let root = tempfile::tempdir()?;
    let layout = Layout::open(&root.path().join("apps").join("octos"))?;
    let executable = binary(&layout)?;
    settings_for(&stub, root.path())?;
    let path = root.path().join("settings").join("config.json");
    save_server(&path)?;
    let config = ConfigStore::at(path.clone()).load()?;
    let identity = servers::identity(&config, &config.servers[0]).context("trusted")?;
    // Without the relay first: the checks below have to be able to find the key.
    for relay in [false, true] {
        let owner = Owner::acquire(&layout)?.context("the copilot is free")?;
        let package = Package::new(executable.clone(), "contract").with_key_relay(relay);
        let mut copilot = Supervisor::new(owner, path.clone(), FakeKey, package, Arc::new(NoReads))
            .with_any_provider();
        copilot.start().map_err(anyhow::Error::msg)?;
        let mut events: Events = Vec::new();
        pump(&mut copilot, &mut events);
        let _ = copilot.handle(Command::Connected {
            server: "server-1".into(),
            generation: Some(1),
            authenticated: Some(identity.clone()),
        });
        let before = stub.completions().len();
        let gate = stub.gate.lock().unwrap();
        say(&mut copilot, None, "Say ok.")?;
        until(&mut copilot, &mut events, "a part of the reply", |view| {
            view.items
                .iter()
                .any(|item| matches!(item, Item::Reply { text, done: false, .. } if text == "ok"))
                .then_some(())
        })?;
        drop(gate);
        until(&mut copilot, &mut events, "the end", |view| {
            view.items
                .iter()
                .any(|item| matches!(item, Item::Ended { outcome, .. } if outcome == "completed"))
                .then_some(())
        })?;
        let sent = stub.settle();
        assert!(stub.completions().len() > before);
        assert!(
            sent.iter().all(|request| request.key == "fake-a"),
            "{sent:?}"
        );

        // What any other program of this account sees.
        let home = root.path().to_string_lossy().into_owned();
        let running = output(Program::new("/bin/ps").args(["-axo", "pid=,command="]))?;
        let process = running
            .lines()
            .find(|line| line.contains(&home) && line.contains("serve"))
            .and_then(|line| line.split_whitespace().next())
            .context("the runtime's process")?
            .to_owned();
        let seen = output(Program::new("/bin/ps").args(["eww", "-o", "command=", "-p", &process]))?;
        let token = seen
            .split_whitespace()
            .find_map(|word| word.strip_prefix("ARCNIX_PROVIDER_KEY="))
            .context("the runtime's environment is readable")?
            .to_owned();
        assert_eq!(seen.contains(FAKE_KEY), !relay);
        assert_eq!(token == FAKE_KEY, !relay);
        for file in files(layout.base())? {
            if file.starts_with("runtime") {
                continue;
            }
            // The control socket cannot be read.
            if let Ok(bytes) = fs::read(layout.base().join(&file)) {
                for secret in [FAKE_KEY, token.as_str()] {
                    let holds = bytes.windows(secret.len()).any(|w| w == secret.as_bytes());
                    assert!(!holds, "{} holds a secret", file.display());
                }
            }
        }
        if !relay {
            continue;
        }
        let profile: Value = serde_json::from_slice(&fs::read(layout.profile_path())?)?;
        let base = profile["config"]["llm"]["primary"]["route"]["base_url"]
            .as_str()
            .context("the relay's address")?
            .to_owned();
        assert_ne!(base, stub.base_url);
        let ask = || {
            Program::new("/usr/bin/curl")
                .args(["--silent", "--max-time", "5", "--header"])
                .arg(format!("Authorization: Bearer {token}"))
                .arg(format!("{base}/models"))
                .output()
        };
        let requests = stub.requests().len();
        let stolen = ask()?;
        // 52: an empty reply. 56: the connection was reset.
        assert!(matches!(stolen.status.code(), Some(52 | 56)), "{stolen:?}");
        assert!(stolen.stdout.is_empty());
        assert_eq!(
            stub.requests().len(),
            requests,
            "nothing reached the provider"
        );
        drop(copilot);
        assert_eq!(
            ask()?.status.code(),
            Some(7),
            "the relay ended with the runtime"
        );
    }
    Ok(())
}
