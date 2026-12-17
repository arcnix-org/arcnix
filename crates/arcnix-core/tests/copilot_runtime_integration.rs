//! Contract tests against the pinned Octos runtime, with OpenAI-compatible stubs on loopback.
//!
//! `ARCNIX_TEST_OCTOS_BINARY` names the pinned build (octos 2.1.0, commit 2bf49c1d, built with
//! `--no-default-features --features api`). Every key is fake, and no request leaves loopback.
#![cfg(unix)]
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

use anyhow::{Context, Result, ensure};
use arcnix_core::automation::copilot::connection::Connection;
use arcnix_core::automation::copilot::handshake::{self, Capabilities};
use arcnix_core::automation::copilot::runtime::{
    self, LOCKED_MARKER, Layout, Owner, Route, StartError, child_env, command,
};
use serde_json::json;

const FAKE_KEY: &str = "fake-key-contract-a";
const TIMEOUT: Duration = Duration::from_secs(30);

/// One request as the stub saw it. The key is recorded only as a label.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Request {
    method: String,
    path: String,
    key: &'static str,
}

/// A provider endpoint on loopback that records every request.
struct Stub {
    base_url: String,
    requests: Arc<Mutex<Vec<Request>>>,
}
impl Stub {
    fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let base_url = format!("http://{}/v1", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let recorded = Arc::clone(&recorded);
                thread::spawn(move || {
                    let _ = serve(stream, &recorded);
                });
            }
        });
        Ok(Self { base_url, requests })
    }
    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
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

fn serve(stream: TcpStream, recorded: &Mutex<Vec<Request>>) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or("").to_owned(),
        parts.next().unwrap_or("").to_owned(),
    );
    let (mut length, mut key) = (0usize, "none");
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
            "content-length" => length = value.parse().unwrap_or(0),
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
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    recorded.lock().unwrap().push(Request {
        method: method.clone(),
        path: path.clone(),
        key,
    });
    let (status, body) = match (method.as_str(), path.trim_end_matches('/')) {
        ("GET", path) if path.ends_with("/models") => (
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

fn binary() -> Result<PathBuf> {
    let path = PathBuf::from(std::env::var("ARCNIX_TEST_OCTOS_BINARY")?);
    ensure!(path.is_file(), "{} is not a file", path.display());
    Ok(path)
}

fn route(stub: &Stub) -> Route {
    Route {
        family: "custom".into(),
        model: "mock-model".into(),
        base_url: Some(stub.base_url.clone()),
        api_type: Some("openai".into()),
        keyed: true,
    }
}

/// Every file under `root`, relative to it.
fn files(root: &Path) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(folder) = pending.pop() {
        for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(path);
            } else {
                found.insert(path.strip_prefix(root).unwrap().to_path_buf());
            }
        }
    }
    found
}

#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_BINARY, the pinned Octos runtime"]
fn the_pinned_runtime_starts_scoped_and_contacts_only_its_endpoint() -> Result<()> {
    let binary = binary()?;
    let (stub, decoy) = (Stub::start()?, Stub::start()?);
    let root = tempfile::tempdir()?;
    let layout = Layout::open(&root.path().join("apps").join("octos"))?;
    let owner = Owner::acquire(&layout)?.context("the copilot is free")?;
    let route = route(&stub);
    let snapshot = owner.configure(&route, 1, 1, "recipient-contract")?;
    let runtime_dir = runtime::runtime_dir()?;
    let runtime = owner.start(&binary, &route, Some(FAKE_KEY), Some(&runtime_dir))?;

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

    // Decision 10: exactly GET /props and GET /v1/models, with the key, and nothing else.
    let allowed = |request: &Request| {
        request.method == "GET"
            && (request.path.ends_with("/props") || request.path.ends_with("/v1/models"))
    };
    for request in &after_open {
        assert!(
            allowed(request) && request.key == "fake-a",
            "{request:?} in {after_open:?}"
        );
    }
    assert!(
        at_launch
            .iter()
            .any(|request| request.path.ends_with("/v1/models")),
        "{at_launch:?}"
    );
    assert!(decoy.requests().is_empty());
    println!(
        "launch requests: {at_launch:?}\nafter session/open: {:?}",
        &after_open[at_launch.len()..]
    );

    // Nothing lands in the private home or the working folder, and only Arcnix's files in state/
    // and config/.
    assert_eq!(
        files(&layout.home()),
        BTreeSet::new(),
        "the private home stays empty"
    );
    assert_eq!(files(&layout.workspace()), BTreeSet::new());
    // Octos also keeps a daily serve log in its state home, not recorded in M0: paths, endpoint
    // and model. It must not hold the key.
    let state = files(&layout.state());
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
        files(&layout.config()),
        BTreeSet::from([PathBuf::from("config.json")])
    );
    let instance = files(&layout.instance());
    assert!(
        instance.contains(Path::new("profiles/_main/data/AGENTS.md")),
        "{instance:?}"
    );

    // The key reaches the runtime only through its environment: no file under apps/octos holds it.
    for file in files(layout.base()) {
        let bytes = fs::read(layout.base().join(&file)).unwrap_or_default();
        let holds = bytes
            .windows(FAKE_KEY.len())
            .any(|window| window == FAKE_KEY.as_bytes());
        assert!(!holds, "{} holds the key", file.display());
    }

    // Delete all copilot data, including a relocated control socket.
    let pointer = fs::read_to_string(layout.socket_pointer())
        .ok()
        .map(|text| PathBuf::from(text.trim()));
    owner.delete_all(Some(&runtime_dir))?;
    let left: Vec<_> = fs::read_dir(layout.base())?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<_, _>>()?;
    assert_eq!(left, ["lifecycle.lock"]);
    if let Some(socket) = pointer {
        assert!(!socket.exists(), "{} was removed", socket.display());
    }
    Ok(())
}

#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_BINARY, the pinned Octos runtime"]
fn a_second_server_on_the_same_folders_reports_the_lock() -> Result<()> {
    let binary = binary()?;
    let stub = Stub::start()?;
    let root = tempfile::tempdir()?;
    let layout = Layout::open(&root.path().join("apps").join("octos"))?;
    let owner = Owner::acquire(&layout)?.context("the copilot is free")?;
    assert!(
        Owner::acquire(&layout)?.is_none(),
        "Arcnix's own lock comes first"
    );
    let route = route(&stub);
    owner.configure(&route, 1, 1, "recipient-contract")?;
    let runtime_dir = runtime::runtime_dir()?;
    let first = owner.start(&binary, &route, Some(FAKE_KEY), Some(&runtime_dir))?;
    handshake::handshake(&first.connection, "contract", &route, TIMEOUT)?;

    // A leftover child, started past Arcnix's lock: Octos's own lock refuses it.
    let env = child_env(&layout, Some(&runtime_dir), Some(FAKE_KEY));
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
    // With the first runtime gone, the folders start again.
    let again = owner.start(&binary, &route, Some(FAKE_KEY), Some(&runtime_dir))?;
    handshake::handshake(&again.connection, "contract", &route, TIMEOUT)?;
    again.stop(Duration::from_secs(10))?;
    owner.delete_all(Some(&runtime_dir))?;
    Ok(())
}

#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_BINARY, the pinned Octos runtime"]
fn a_profile_the_runtime_cannot_load_is_a_start_failure() -> Result<()> {
    let binary = binary()?;
    let stub = Stub::start()?;
    let root = tempfile::tempdir()?;
    let layout = Layout::open(&root.path().join("apps").join("octos"))?;
    let owner = Owner::acquire(&layout)?.context("the copilot is free")?;
    let route = route(&stub);
    owner.configure(&route, 1, 1, "recipient-contract")?;
    fs::write(layout.profile_path(), b"{\"id\": \"_main\"}")?;
    let runtime_dir = runtime::runtime_dir()?;
    // The pinned build still answers the capability check; the route check stops it.
    let launched = owner.launch(
        &binary,
        &route,
        Some(FAKE_KEY),
        Some(&runtime_dir),
        "contract",
    );
    let failure = launched
        .map(drop)
        .expect_err("a broken profile never completes the handshake");
    assert!(matches!(failure, StartError::Failed(_)), "{failure}");
    assert!(
        failure.to_string().contains("names another route"),
        "{failure}"
    );
    // The stopped runtime released the instance folder: a good profile starts again.
    owner.configure(&route, 2, 1, "recipient-contract")?;
    let (again, _) = owner.launch(
        &binary,
        &route,
        Some(FAKE_KEY),
        Some(&runtime_dir),
        "contract",
    )?;
    assert!(again.stop(Duration::from_secs(10))?.by_itself);
    owner.delete_all(Some(&runtime_dir))?;
    Ok(())
}

/// A random version-4 UUID, enough for a session id.
fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    getrandom(&mut bytes);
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

fn getrandom(bytes: &mut [u8]) {
    fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(bytes))
        .expect("random bytes");
}
