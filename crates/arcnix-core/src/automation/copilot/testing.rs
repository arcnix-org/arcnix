//! Test doubles for the copilot, shared by this crate's tests and, through the `test-support`
//! feature, the desktop's: a scripted runtime over pipes, a starter that launches it, and a gated
//! server reader. Nothing here touches a real server, provider or key.
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::connection::Connection;
use super::executor::{Fetch, Identity, Link, ToolHost};
use super::runtime::{Owner, PROFILE, Snapshot};
use super::session::{GENERIC_TOOLS, model_name};
use super::settings::Committed;
use super::supervisor::{Started, Starter};

/// What a faithful runtime answers to `peer/tools/register`.
pub fn registered(params: &Value, version: i64) -> Value {
    let tools: Vec<Value> = params["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            let name = tool["name"].as_str().unwrap();
            json!({
                "name": name,
                "app": "arcnix",
                "model_name": model_name(name),
                "risk": tool["risk"],
                "background": false,
                "outward": tool.get("outward").cloned().unwrap_or(json!(false)),
                "confirm": tool.get("confirm").cloned().unwrap_or(json!("host")),
            })
        })
        .collect();
    json!({
        "session_id": params["session_id"],
        "profile_id": PROFILE,
        "version": version,
        "previous_version": null,
        "tools": tools,
        "generic_tools": params["generic_tools"],
        "call_timeout_ms": params["call_timeout_ms"],
        "approval_ttl_secs": params["approval_ttl_secs"],
        "max_result_bytes": params["max_result_bytes"],
        "applies": "next_turn",
    })
}

pub type Answer = Box<dyn Fn(&str, &Value) -> Value + Send>;

/// Every request a scripted runtime received, with its parameters, in order.
pub type Asked = Arc<Mutex<Vec<(String, Value)>>>;

/// A runtime that answers each request with `answer`, and records what it was asked.
pub fn runtime(answer: Answer) -> (Connection, Asked) {
    let (client_reads, mut to_client) = io::pipe().unwrap();
    let (from_client, client_writes) = io::pipe().unwrap();
    let (connection, _events) =
        Connection::from_streams(BufReader::new(client_reads), client_writes);
    let asked = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&asked);
    thread::spawn(move || {
        let _events = _events;
        for line in BufReader::new(from_client).lines() {
            let Ok(line) = line else { return };
            let request: Value = serde_json::from_str(&line).unwrap();
            let method = request["method"].as_str().unwrap().to_owned();
            let result = answer(&method, &request["params"]);
            record
                .lock()
                .unwrap()
                .push((method, request["params"].clone()));
            let mut reply = serde_json::to_vec(
                &json!({"jsonrpc": "2.0", "id": request["id"], "result": result}),
            )
            .unwrap();
            reply.push(b'\n');
            if to_client.write_all(&reply).is_err() {
                return;
            }
        }
    });
    (connection, asked)
}

/// The answers of a runtime that does what it is asked.
pub fn faithful(method: &str, params: &Value) -> Value {
    let list = |version| {
        json!({
            "session_id": params["session_id"],
            "profile_id": PROFILE,
            "status": "set",
            "generic_tools": GENERIC_TOOLS,
            "version": version,
            "applies": "next_turn",
        })
    };
    match method {
        "session/tool_list/set" | "session/tool_list/get" => list(3),
        "peer/tools/register" => registered(params, 1),
        "session/open" => {
            json!({"session_id": params["session_id"], "cursor": {"stream": "s1", "seq": 4}})
        }
        _ => json!({}),
    }
}

type Launched = (Arc<Connection>, Asked);

/// Scripted runtimes: each start records its connection and what was written to it.
#[derive(Clone, Default)]
pub struct Scripted {
    started: Arc<Mutex<Vec<Launched>>>,
    pub stops: Arc<AtomicUsize>,
    pub attempts: Arc<AtomicUsize>,
    pub failing: Arc<AtomicBool>,
}

impl Starter for Scripted {
    fn start(&mut self, _: &Owner, _: &Snapshot, _: &Committed) -> Result<Started, String> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.failing.load(Ordering::SeqCst) {
            return Err("the runtime did not start".into());
        }
        let (connection, asked) = runtime(Box::new(faithful));
        let connection = Arc::new(connection);
        self.started
            .lock()
            .unwrap()
            .push((Arc::clone(&connection), asked));
        let (stops, stopped) = (Arc::clone(&self.stops), Arc::clone(&connection));
        Ok(Started {
            connection,
            events: mpsc::channel().1,
            stop: Box::new(move || {
                stopped.retire();
                stops.fetch_add(1, Ordering::SeqCst);
            }),
        })
    }
}

impl Scripted {
    pub fn starts(&self) -> usize {
        self.started.lock().unwrap().len()
    }
    pub fn runtime(&self, n: usize) -> (Arc<Connection>, Asked) {
        self.started.lock().unwrap()[n].clone()
    }
    pub fn writes(&self, n: usize, method: &str) -> Vec<Value> {
        self.runtime(n)
            .1
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, params)| params.clone())
            .collect()
    }
    pub fn written(&self, n: usize) -> usize {
        self.runtime(n).1.lock().unwrap().len()
    }
}

/// A server reader whose reads of held servers wait until released, or until told to stop,
/// unless it is stubborn: then they ignore the stop, as a read stuck in the network would. It opens
/// a link on its first read, never for a read already told to stop, and records what it closes.
#[derive(Default)]
pub struct Gate {
    held: Mutex<HashSet<String>>,
    stubborn: AtomicBool,
    /// Each read's result is this many bytes of text.
    pub size: AtomicUsize,
    /// Reads that started, and those that saw their stop.
    entered: AtomicUsize,
    stopped: AtomicUsize,
    open: Mutex<HashMap<Link, Identity>>,
    closed: Mutex<Vec<(Link, Identity)>>,
    /// Whether the place a card was read from is still there; if set, it is asked for again.
    pub there: Mutex<Option<bool>>,
}

impl Gate {
    pub fn hold(&self, server: &str) {
        self.held.lock().unwrap().insert(server.into());
    }
    pub fn release(&self, server: &str) {
        self.held.lock().unwrap().remove(server);
    }
    pub fn set_stubborn(&self, stubborn: bool) {
        self.stubborn.store(stubborn, Ordering::SeqCst);
    }
    pub fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }
    pub fn stopped(&self) -> usize {
        self.stopped.load(Ordering::SeqCst)
    }
    /// The identities of the links closed, in order.
    pub fn closed(&self) -> Vec<Identity> {
        let closed = self.closed.lock().unwrap();
        closed
            .iter()
            .map(|(_, identity)| identity.clone())
            .collect()
    }
    pub fn closed_links(&self) -> Vec<Link> {
        self.closed
            .lock()
            .unwrap()
            .iter()
            .map(|(link, _)| *link)
            .collect()
    }
    /// The links open now.
    pub fn open_links(&self) -> Vec<Link> {
        let mut links: Vec<Link> = self.open.lock().unwrap().keys().copied().collect();
        links.sort();
        links
    }
}

impl ToolHost for Gate {
    fn fetch(&self, read: &Fetch<'_>) -> Result<Value, String> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        {
            let mut open = self.open.lock().unwrap();
            if read.cancel.load(Ordering::Acquire) {
                return Err("not wanted".into());
            }
            open.entry(read.link)
                .or_insert_with(|| read.identity.clone());
        }
        let server = &read.identity.server;
        let until = Instant::now() + Duration::from_secs(10);
        while self.held.lock().unwrap().contains(server) {
            if read.cancel.load(Ordering::Acquire) && !self.stubborn.load(Ordering::SeqCst) {
                self.stopped.fetch_add(1, Ordering::SeqCst);
                return Err("stopped".into());
            }
            assert!(Instant::now() < until, "a held read was never released");
            thread::sleep(Duration::from_millis(1));
        }
        let size = self.size.load(Ordering::SeqCst);
        if size > read.limit {
            return Err("over the read limit".into());
        }
        Ok(json!({"lines": [server.clone(), "x".repeat(size)], "version": "v1"}))
    }
    fn known_secrets(&self, _: &Identity, _: Option<u64>) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn current_secrets(&self, _: &Identity) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn asks_again(&self, _: &Identity) -> bool {
        self.there.lock().unwrap().is_some()
    }
    fn still_there(&self, _: &Identity) -> bool {
        self.there.lock().unwrap().unwrap_or(false)
    }
    fn close(&self, link: Link, identity: &Identity) {
        self.open.lock().unwrap().remove(&link);
        self.closed.lock().unwrap().push((link, identity.clone()));
    }
}

/// Waits until `done`, at most ten seconds.
pub fn until(what: &str, mut done: impl FnMut() -> bool) {
    let limit = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < limit, "timed out waiting: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}
