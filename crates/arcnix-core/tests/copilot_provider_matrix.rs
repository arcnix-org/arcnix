//! The synthetic provider matrix (R-2 preparation): every preset the copilot offers, through the
//! pinned Octos runtime, against one loopback endpoint, with synthetic keys.
//!
//! The real matrix (design: Provider mapping) checks authentication, the route and model used,
//! function calling and the delivery of a tool result against each provider's real endpoint. It
//! waits for R-1 and the owner's approval. This one runs Arcnix's own mapping for each preset
//! (`settings::route`, the profile, the key variable), with the route sent to a loopback endpoint
//! by the `test-support` redirect, so no synthetic key reaches a real host. The endpoint records
//! what each family's adapter sends and answers in the OpenAI-compatible format; a family that
//! speaks another format shows it here.
//!
//! `ARCNIX_TEST_OCTOS_PACKAGE` names the pinned package. `ARCNIX_TEST_MATRIX_OUT`, if set, names a
//! file for the per-preset record.
#![cfg(all(unix, feature = "test-support"))]
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use std::{fs, thread};

use anyhow::{Context, Result};
use arcnix_core::automation::copilot::connection::Event;
use arcnix_core::automation::copilot::executor::{Fetch, Identity as Reader, ToolHost};
use arcnix_core::automation::copilot::host::{Command, Done};
use arcnix_core::automation::copilot::runtime::{Layout, Owner};
use arcnix_core::automation::copilot::servers;
use arcnix_core::automation::copilot::settings::{
    self, Account, Expected, KeyStore, save_key, save_settings,
};
use arcnix_core::automation::copilot::supervisor::{Package, Supervisor};
use arcnix_core::automation::copilot::worker::Item;
use arcnix_core::config::model::ServerProfile;
use arcnix_core::config::store::ConfigStore;
use arcnix_core::software::octos;
use serde_json::{Value, json};
use zeroize::Zeroizing;

const FAKE_KEY: &str = "fake-key-matrix-0f1e2d";
/// What the fake process list carries, so a later completion shows the tool result arrived.
const MARK: &str = "MATRIXRESULTMARK";
const TURN: Duration = Duration::from_secs(45);

/// One request as the endpoint saw it. Credentials are recorded only as labels.
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    /// Header names, lower case, sorted; credential headers as `name=fake` or `name=other`.
    headers: Vec<String>,
    body: Value,
}

struct Endpoint {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

fn plain(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase()
}

impl Endpoint {
    fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&seen);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let kept = Arc::clone(&kept);
                thread::spawn(move || {
                    let _ = serve(stream, &kept);
                });
            }
        });
        Ok(Self { url, seen })
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn serve(stream: TcpStream, kept: &Mutex<Vec<Seen>>) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let (mut length, mut headers) = (0usize, Vec::new());
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        let (name, value) = header.split_once(':').unwrap_or((header, ""));
        let (name, value) = (name.to_ascii_lowercase(), value.trim());
        if name == "content-length" {
            length = value.parse().unwrap_or(0);
        }
        headers.push(match name.as_str() {
            "authorization" | "x-api-key" | "api-key" | "x-goog-api-key" => {
                let value = value.trim_start_matches("Bearer ");
                if value == FAKE_KEY {
                    format!("{name}=fake")
                } else {
                    // Never the value: its length and a hash prefix, to tell placeholders apart.
                    use sha2::Digest;
                    let digest = sha2::Sha256::digest(value.as_bytes());
                    format!(
                        "{name}=other:{}:{:02x}{:02x}{:02x}{:02x}",
                        value.len(),
                        digest[0],
                        digest[1],
                        digest[2],
                        digest[3]
                    )
                }
            }
            _ => name,
        });
    }
    headers.sort();
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let query_key = path.contains(FAKE_KEY);
    let path = if query_key {
        path.replace(FAKE_KEY, "FAKE")
    } else {
        path
    };
    kept.lock().unwrap().push(Seen {
        method: method.clone(),
        path,
        headers,
        body: body.clone(),
    });
    let mut stream = stream;
    if method != "POST" {
        let list = json!({"object": "list", "data": [{"id": "mock-model", "object": "model"}]})
            .to_string();
        write!(
            stream,
            "HTTP/1.0 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{list}",
            list.len()
        )?;
        return Ok(());
    }
    // The first completion calls the process list, the next answers, in the family's format.
    let mut tools: Vec<String> = Vec::new();
    for tool in body["tools"].as_array().into_iter().flatten() {
        for name in [&tool["function"]["name"], &tool["name"]] {
            if let Some(name) = name.as_str() {
                tools.push(name.into());
            }
        }
        let declared = tool["functionDeclarations"]
            .as_array()
            .or_else(|| tool["function_declarations"].as_array());
        for declared in declared.into_iter().flatten() {
            if let Some(name) = declared["name"].as_str() {
                tools.push(name.into());
            }
        }
    }
    let answered = body.to_string().contains(MARK);
    let call = (!answered)
        .then(|| {
            tools
                .iter()
                .find(|name| plain(name).ends_with("arcnixserverprocesses"))
                .cloned()
        })
        .flatten();
    let streamed =
        body["stream"] == json!(true) || path_of(&kept.lock().unwrap()).contains("alt=sse");
    let seen_path = path_of(&kept.lock().unwrap());
    if seen_path.ends_with("/messages") {
        return anthropic(stream, &body, call.as_deref(), streamed);
    }
    if seen_path.ends_with("/responses") {
        return responses(stream, call.as_deref());
    }
    if seen_path.contains(":generateContent") || seen_path.contains(":streamGenerateContent") {
        return gemini(
            stream,
            call.as_deref(),
            seen_path.contains("alt=sse") || seen_path.contains(":stream"),
        );
    }
    let id = format!("call_matrix_{}", kept.lock().unwrap().len());
    let (delta, finish) = match call {
        Some(name) => (
            json!({"role": "assistant", "tool_calls": [{"index": 0, "id": id,
                "type": "function", "function": {"name": name, "arguments": "{}"}}]}),
            "tool_calls",
        ),
        None => (json!({"role": "assistant", "content": "Done."}), "stop"),
    };
    let chunk = |delta: Value, finish: Value| {
        json!({"id": "matrix", "object": "chat.completion.chunk", "model": "mock-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    };
    if streamed {
        write!(
            stream,
            "HTTP/1.0 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            chunk(delta, Value::Null),
            chunk(json!({}), finish.into())
        )?;
    } else {
        let mut message = delta;
        message.as_object_mut().map(|m| m.remove("index"));
        let reply = json!({"id": "matrix", "object": "chat.completion", "model": "mock-model",
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}})
        .to_string();
        write!(
            stream,
            "HTTP/1.0 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{reply}",
            reply.len()
        )?;
    }
    Ok(())
}

fn path_of(seen: &[Seen]) -> String {
    seen.last().map(|s| s.path.clone()).unwrap_or_default()
}

/// Anthropic Messages: a `tool_use` block, then text once the result came back.
fn anthropic(
    mut stream: TcpStream,
    body: &Value,
    call: Option<&str>,
    streamed: bool,
) -> Result<()> {
    let model = body["model"].as_str().unwrap_or("mock-model");
    let id = format!(
        "toolu_matrix_{}",
        body["messages"].as_array().map_or(0, Vec::len)
    );
    let (block, stop) = match call {
        Some(name) => (
            json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
            "tool_use",
        ),
        None => (json!({"type": "text", "text": "Done."}), "end_turn"),
    };
    if !streamed {
        let reply =
            json!({"id": "msg_matrix", "type": "message", "role": "assistant", "model": model,
            "content": [block], "stop_reason": stop, "stop_sequence": null,
            "usage": {"input_tokens": 1, "output_tokens": 1}})
            .to_string();
        write!(
            stream,
            "HTTP/1.0 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{reply}",
            reply.len()
        )?;
        return Ok(());
    }
    let (start, delta) = match call {
        Some(name) => (
            json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
            json!({"type": "input_json_delta", "partial_json": "{}"}),
        ),
        None => (
            json!({"type": "text", "text": ""}),
            json!({"type": "text_delta", "text": "Done."}),
        ),
    };
    let events = [
        (
            "message_start",
            json!({"type": "message_start", "message": {"id": "msg_matrix", "type": "message",
            "role": "assistant", "model": model, "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 1, "output_tokens": 0}}}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": start}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": delta}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null},
            "usage": {"output_tokens": 1}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ];
    write!(
        stream,
        "HTTP/1.0 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
    )?;
    for (name, data) in events {
        write!(stream, "event: {name}\ndata: {data}\n\n")?;
    }
    Ok(())
}

/// OpenAI Responses: a `function_call` item, then text once the result came back.
fn responses(mut stream: TcpStream, call: Option<&str>) -> Result<()> {
    let mut events = match call {
        Some(name) => vec![
            json!({"type": "response.output_item.added", "output_index": 0, "item":
                {"type": "function_call", "id": "fc_matrix", "call_id": "call_matrix", "name": name, "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_matrix", "delta": "{}"}),
        ],
        None => vec![json!({"type": "response.output_text.delta", "delta": "Done."})],
    };
    events.push(
        json!({"type": "response.completed", "response": {"id": "resp_matrix", "status": "completed",
        "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}),
    );
    write!(
        stream,
        "HTTP/1.0 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
    )?;
    for data in events {
        write!(
            stream,
            "event: {}\ndata: {data}\n\n",
            data["type"].as_str().unwrap_or_default()
        )?;
    }
    Ok(())
}

/// Gemini generateContent: a `functionCall` part, then text once the result came back.
fn gemini(mut stream: TcpStream, call: Option<&str>, streamed: bool) -> Result<()> {
    let part = match call {
        Some(name) => json!({"functionCall": {"name": name, "args": {}}}),
        None => json!({"text": "Done."}),
    };
    let reply = json!({"candidates": [{"content": {"role": "model", "parts": [part]}, "finishReason": "STOP",
        "index": 0}], "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2},
        "modelVersion": "mock-model"})
    .to_string();
    if streamed {
        write!(
            stream,
            "HTTP/1.0 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {reply}\n\n"
        )?;
    } else {
        write!(
            stream,
            "HTTP/1.0 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{reply}",
            reply.len()
        )?;
    }
    Ok(())
}

/// The synthetic key, or no key for a keyless preset (an empty read, as for no saved key).
struct FakeKey(bool);
impl KeyStore for FakeKey {
    fn read(&self, _: &str) -> Result<Zeroizing<String>> {
        Ok(Zeroizing::new(if self.0 {
            FAKE_KEY.into()
        } else {
            String::new()
        }))
    }
    fn write(&self, _: &str, key: &str) -> Result<()> {
        anyhow::ensure!(key == FAKE_KEY, "only the fake key");
        Ok(())
    }
    fn delete(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

/// Answers the process list with a synthetic row; nothing else is read.
struct Processes;
impl ToolHost for Processes {
    fn fetch(&self, _: &Fetch<'_>) -> Result<Value, String> {
        Ok(json!({"total": 1, "processes": [{"pid": 1, "uid": 0, "program": MARK}]}))
    }
    fn known_secrets(&self, _: &Reader, _: Option<u64>) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn current_secrets(&self, _: &Reader) -> Option<Vec<String>> {
        Some(Vec::new())
    }
}

/// The credential header each preset's family sends (`fake`: the synthetic key; a keyless family's
/// fixed placeholder by its length and hash prefix: `ollama` and `no-key`), and where its
/// completions go.
fn expected(preset: &Preset) -> (&'static str, &'static str) {
    match (preset.id, preset.keyed) {
        ("anthropic", _) => ("x-api-key=fake", "/messages"),
        ("gemini", _) => ("x-goog-api-key=fake", ":streamGenerateContent"),
        ("ollama", _) => ("authorization=other:6:76e3c7bf", "/chat/completions"),
        ("custom", false) => ("authorization=other:6:95473684", "/chat/completions"),
        _ => ("authorization=fake", "/chat/completions"),
    }
}

/// A preset as the person would save it: provider, model, endpoint (for editable endpoints), and
/// whether a key is saved.
struct Preset {
    id: &'static str,
    model: &'static str,
    endpoint: Option<&'static str>,
    keyed: bool,
}

const PRESETS: &[Preset] = &[
    Preset {
        id: "anthropic",
        model: "claude-opus-5-5",
        endpoint: None,
        keyed: true,
    },
    Preset {
        id: "openai",
        model: "gpt-4.1-mini",
        endpoint: None,
        keyed: true,
    },
    Preset {
        id: "gemini",
        model: "gemini-2.5-flash",
        endpoint: None,
        keyed: true,
    },
    Preset {
        id: "deepseek",
        model: "deepseek-chat",
        endpoint: None,
        keyed: true,
    },
    Preset {
        id: "qwen",
        model: "qwen-plus",
        endpoint: None,
        keyed: true,
    },
    Preset {
        id: "moonshot",
        model: "moonshot-v1-32k",
        endpoint: None,
        keyed: true,
    },
    Preset {
        id: "zhipu",
        model: "glm-4-flash",
        endpoint: None,
        keyed: true,
    },
    Preset {
        id: "mistral",
        model: "mistral-large-latest",
        endpoint: None,
        keyed: true,
    },
    Preset {
        id: "xai",
        model: "grok-3-mini",
        endpoint: None,
        keyed: true,
    },
    Preset {
        id: "groq",
        model: "llama-3.3-70b-versatile",
        endpoint: None,
        keyed: true,
    },
    Preset {
        id: "openrouter",
        model: "openrouter/auto",
        endpoint: None,
        keyed: true,
    },
    Preset {
        id: "azure",
        model: "gpt-4.1-mini",
        endpoint: Some("https://synthetic-resource.openai.azure.com/openai/v1"),
        keyed: true,
    },
    Preset {
        id: "ollama",
        model: "llama3.2",
        endpoint: Some("http://localhost:11434/v1"),
        keyed: false,
    },
    Preset {
        id: "custom",
        model: "mock-model",
        endpoint: Some("http://127.0.0.1:9/v1"),
        keyed: true,
    },
    Preset {
        id: "custom",
        model: "mock-model",
        endpoint: Some("http://127.0.0.1:9/v1"),
        keyed: false,
    },
];

fn save(path: &Path, preset: &Preset) -> Result<()> {
    let shown = Expected::of(&settings::current(path)?);
    let saved = save_settings(path, &shown, |ai| {
        ai.provider = preset.id.into();
        ai.model = preset.model.into();
        if let Some(endpoint) = preset.endpoint {
            ai.endpoint = endpoint.into();
        }
    })?;
    if preset.keyed {
        save_key(
            path,
            &FakeKey(true),
            &Expected::of(&saved.settings.ai),
            FAKE_KEY,
            Account::Same,
        )?;
    }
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
        let key = base64::engine::general_purpose::STANDARD_NO_PAD.encode([42u8; 32]);
        format!("SHA256:{key}")
    };
    config.trust_host(&profile.host, 22, &fingerprint)?;
    config.servers.push(profile);
    store.save(&config)?;
    Ok(())
}

/// What one preset's turn did.
#[derive(Debug)]
struct Outcome {
    preset: String,
    route: String,
    started: Option<String>,
    requests: Vec<Value>,
    tool_called: bool,
    result_delivered: bool,
    turn: Option<String>,
}

fn run(preset: &Preset, package: &Path, endpoint: &Endpoint, relay: bool) -> Result<Outcome> {
    let root = tempfile::tempdir()?;
    let layout = Layout::open(&root.path().join("apps").join("octos"))?;
    let component = octos::install_local(layout.base(), package, || Ok(()))?;
    let owner = Owner::acquire(&layout)?.context("the copilot is free")?;
    let folder = root.path().join("settings");
    fs::create_dir_all(&folder)?;
    let path = folder.join("config.json");
    save(&path, preset)?;
    let committed = settings::read_committed(&path, &FakeKey(preset.keyed))?;
    let route = format!("{:?}", committed.route());
    let package =
        Package::new(component.executable().to_path_buf(), "matrix").with_key_relay(relay);
    let mut supervisor = Supervisor::new(
        owner,
        path.clone(),
        FakeKey(preset.keyed),
        package,
        Arc::new(Processes),
    )
    .with_any_provider();
    let before = endpoint.seen().len();
    let mut outcome = Outcome {
        preset: format!(
            "{}{}",
            preset.id,
            if preset.keyed { "" } else { " (no key)" }
        ),
        route,
        started: None,
        requests: Vec::new(),
        tool_called: false,
        result_delivered: false,
        turn: None,
    };
    if let Err(error) = supervisor.start() {
        outcome.started = Some(format!("start failed: {error}"));
        return Ok(outcome);
    }
    let mut events: Vec<mpsc::Receiver<Event>> = Vec::new();
    let mut pump = |supervisor: &mut Supervisor<Processes, Package, FakeKey>| {
        if let Some(started) = supervisor.take_events() {
            events.push(started);
        }
        let pending: Vec<Event> = events.iter().flat_map(|e| e.try_iter()).collect();
        for event in pending {
            supervisor.on_event(event);
        }
        supervisor.on_reads_ready();
        supervisor.tick(Instant::now());
    };
    pump(&mut supervisor);
    let config = ConfigStore::at(path.clone()).load()?;
    let identity = servers::identity(&config, &config.servers[0]).context("identity")?;
    let _ = supervisor.handle(Command::Connected {
        server: "server-1".into(),
        generation: Some(1),
        authenticated: Some(identity),
    });
    let Some(destination) = supervisor.destination().cloned() else {
        outcome.started = Some("no destination".into());
        return Ok(outcome);
    };
    outcome.started = Some(destination.label.clone());
    let sent = supervisor.handle(Command::Send {
        server: "server-1".into(),
        session: None,
        text: "Which processes run?".into(),
        expected: destination.expected("server-1"),
        context: None,
        attachments: Vec::new(),
    });
    let session = match sent {
        Ok(Done::Shown(session)) => session,
        other => {
            outcome.turn = Some(format!("send: {other:?}"));
            return Ok(outcome);
        }
    };
    let deadline = Instant::now() + TURN;
    while Instant::now() < deadline {
        pump(&mut supervisor);
        let ended = supervisor.views().into_iter().find_map(|(id, view)| {
            (id == session).then(|| {
                view.items.iter().rev().find_map(|item| match item {
                    Item::Ended { outcome, error, .. } => Some(format!(
                        "{outcome}{}",
                        error
                            .as_deref()
                            .map(|e| format!(": {e}"))
                            .unwrap_or_default()
                    )),
                    _ => None,
                })
            })?
        });
        if let Some(ended) = ended {
            outcome.turn = Some(ended);
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let views = supervisor.views();
    outcome.tool_called = views.iter().any(|(id, view)| {
        *id == session
            && view
                .items
                .iter()
                .any(|item| matches!(item, Item::Tool { .. }))
    });
    drop(supervisor);
    let seen = endpoint.seen()[before..].to_vec();
    outcome.result_delivered = seen
        .iter()
        .any(|s| s.method == "POST" && s.body.to_string().contains(MARK));
    outcome.requests = seen
        .iter()
        .map(|s| {
            let tools = s.body["tools"].as_array().map(Vec::len);
            let messages = s.body["messages"].as_array().map(Vec::len);
            let mut without_text = s.body.clone();
            for part in [
                "messages",
                "contents",
                "system",
                "systemInstruction",
                "input",
            ] {
                without_text.as_object_mut().map(|o| o.remove(part));
            }
            json!({"method": s.method, "path": s.path, "headers": s.headers,
                "model": s.body.get("model"), "stream": s.body.get("stream"),
                "tools": tools, "messages": messages, "settings": without_text,
                "body_keys": s.body.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>())})
        })
        .collect();
    Ok(outcome)
}

/// Every preset, one turn each. The checks every preset must meet are the isolation ones: each
/// request reached the loopback endpoint carrying only the synthetic key (or none, keyless). What
/// each family sends and whether the turn completed with the tool result is recorded for the
/// matrix; see the R-2 plan for which presets the OpenAI-compatible answer covers.
#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_PACKAGE, the pinned Octos package"]
fn every_preset_through_the_pinned_runtime_to_loopback() -> Result<()> {
    let _one = ONE_AT_A_TIME.lock().unwrap();
    let package = PathBuf::from(std::env::var("ARCNIX_TEST_OCTOS_PACKAGE")?);
    let mut record = Vec::new();
    for preset in PRESETS {
        let endpoint = Endpoint::start()?;
        // SAFETY of the test: one preset at a time, in this one test.
        unsafe {
            std::env::set_var(
                "ARCNIX_TEST_PROVIDER_BASE_URL",
                format!("{}/v1", endpoint.url),
            )
        };
        let outcome = run(preset, &package, &endpoint, false)?;
        for request in &outcome.requests {
            let headers: Vec<&str> = request["headers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if preset.keyed {
                assert!(
                    !headers.iter().any(|h| h.contains("=other")),
                    "{}: a credential other than the synthetic key: {request}",
                    outcome.preset
                );
            }
            if !preset.keyed {
                assert!(
                    !headers.iter().any(|h| h.ends_with("=fake")),
                    "{}: a key was sent for a keyless route: {request}",
                    outcome.preset
                );
            }
        }
        // What every offered preset must do, synthetically: start, call the tool, deliver its
        // result, complete; send completions where its family sends them, for its model, with
        // the synthetic key in its family's header, or a fixed placeholder when keyless.
        let (credential, completion) = expected(preset);
        assert!(
            outcome.tool_called && outcome.result_delivered,
            "{}: {outcome:?}",
            outcome.preset
        );
        assert_eq!(
            outcome.turn.as_deref(),
            Some("completed"),
            "{}",
            outcome.preset
        );
        let completions: Vec<&Value> = outcome
            .requests
            .iter()
            .filter(|r| r["method"] == "POST" && r["tools"].as_u64().is_some_and(|n| n > 0))
            .collect();
        assert!(!completions.is_empty(), "{}", outcome.preset);
        for request in &completions {
            let path = request["path"].as_str().unwrap_or_default();
            assert!(path.contains(completion), "{}: {path}", outcome.preset);
            let model = request["model"]
                .as_str()
                .map_or(path.contains(preset.model), |model| model == preset.model);
            assert!(model, "{}: the model used: {request}", outcome.preset);
            let headers = request["headers"].to_string();
            assert!(
                headers.contains(credential),
                "{}: {credential} in {headers}",
                outcome.preset
            );
        }
        println!(
            "{:<18} started={:?} tool_called={} result_delivered={} turn={:?} requests={}",
            outcome.preset,
            outcome.started,
            outcome.tool_called,
            outcome.result_delivered,
            outcome.turn,
            outcome.requests.len()
        );
        record.push(json!({"preset": outcome.preset, "route": outcome.route,
            "started": outcome.started, "tool_called": outcome.tool_called,
            "result_delivered": outcome.result_delivered, "turn": outcome.turn,
            "requests": outcome.requests}));
        if let Ok(out) = std::env::var("ARCNIX_TEST_MATRIX_OUT") {
            fs::write(out, serde_json::to_vec_pretty(&record)?)?;
        }
    }
    unsafe { std::env::remove_var("ARCNIX_TEST_PROVIDER_BASE_URL") };
    if let Ok(out) = std::env::var("ARCNIX_TEST_MATRIX_OUT") {
        fs::write(out, serde_json::to_vec_pretty(&record)?)?;
    }
    Ok(())
}

/// The two tests here share the variable that names the endpoint.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// The presets the copilot offers, through the key relay: each calls the tool, gets its result
/// and completes. The provider gets the synthetic key in its family's header, and the same request
/// settings as without the relay. OpenAI's own models go to its Responses API, as they do when
/// Octos talks to OpenAI directly.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires ARCNIX_TEST_OCTOS_PACKAGE, the pinned Octos package"]
fn every_offered_preset_through_the_key_relay() -> Result<()> {
    let _one = ONE_AT_A_TIME.lock().unwrap();
    let package = PathBuf::from(std::env::var("ARCNIX_TEST_OCTOS_PACKAGE")?);
    let mut offered: Vec<Preset> = settings::COPILOT_PRESETS
        .iter()
        .filter_map(|id| PRESETS.iter().find(|preset| preset.id == *id))
        .map(|preset| Preset { ..*preset })
        .collect();
    // Octos sets DeepSeek's reasoning by the model and by DeepSeek's name in the URL.
    offered.push(Preset {
        model: "deepseek-v4",
        ..*PRESETS
            .iter()
            .find(|preset| preset.id == "deepseek")
            .unwrap()
    });
    for preset in &offered {
        let mut sent = Vec::new();
        for relay in [false, true] {
            let endpoint = Endpoint::start()?;
            let place = if preset.id == "deepseek" {
                "/api.deepseek.com/v1"
            } else {
                "/v1"
            };
            // SAFETY of the test: the lock above keeps the other test out.
            unsafe {
                std::env::set_var(
                    "ARCNIX_TEST_PROVIDER_BASE_URL",
                    format!("{}{place}", endpoint.url),
                )
            };
            let outcome = run(preset, &package, &endpoint, relay)?;
            let name = format!("{} {} relay={relay}", preset.id, preset.model);
            assert!(
                outcome.tool_called && outcome.result_delivered,
                "{name}: {outcome:?}"
            );
            assert_eq!(outcome.turn.as_deref(), Some("completed"), "{name}");
            let (credential, mut completion) = expected(preset);
            if relay && preset.id == "openai" {
                completion = "/responses";
            }
            for request in &outcome.requests {
                let headers = request["headers"].to_string();
                assert!(headers.contains(credential), "{name}: {request}");
                assert!(!headers.contains("=other"), "{name}: {request}");
            }
            let completions: Vec<Value> = outcome
                .requests
                .iter()
                .filter(|r| r["method"] == "POST" && r["tools"].as_u64().is_some_and(|n| n > 0))
                .cloned()
                .collect();
            for request in &completions {
                let path = request["path"].as_str().unwrap_or_default();
                assert!(
                    path.starts_with(place) && path.contains(completion),
                    "{name}: {path}"
                );
            }
            println!("{name}: {} requests, {completion}", outcome.requests.len());
            sent.push(
                completions
                    .iter()
                    .map(|r| r["settings"].clone())
                    .collect::<Vec<_>>(),
            );
        }
        assert!(!sent[0].is_empty());
        if preset.id == "openai" {
            // A reasoning model refuses a temperature, which Octos leaves out for OpenAI itself.
            for settings in &sent[1] {
                assert!(settings.get("temperature").is_none(), "{settings}");
            }
        } else {
            assert_eq!(sent[0], sent[1], "{}", preset.id);
        }
    }
    unsafe { std::env::remove_var("ARCNIX_TEST_PROVIDER_BASE_URL") };
    Ok(())
}
