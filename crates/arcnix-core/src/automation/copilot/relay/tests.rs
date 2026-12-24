use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};

use super::*;

const KEY: &str = "sk-fake-relay-key-0123456789";
const WAIT: Duration = Duration::from_secs(5);

/// A provider on loopback. It records each request whole and leaves the answer to the test.
struct Provider {
    base: String,
    requests: Mutex<Receiver<(String, TcpStream)>>,
    seen: Arc<Mutex<usize>>,
}
impl Provider {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (sender, requests): (Sender<_>, _) = mpsc::channel();
        let seen = Arc::new(Mutex::new(0));
        let count = Arc::clone(&seen);
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                *count.lock().unwrap() += 1;
                let text = read_request(&mut stream);
                if sender.send((text, stream)).is_err() {
                    return;
                }
            }
        });
        Self {
            base,
            requests: Mutex::new(requests),
            seen,
        }
    }

    fn next(&self) -> (String, TcpStream) {
        self.requests
            .lock()
            .unwrap()
            .recv_timeout(WAIT)
            .expect("a request")
    }

    fn seen(&self) -> usize {
        *self.seen.lock().unwrap()
    }
}

fn read_request(stream: &mut TcpStream) -> String {
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let (mut data, mut byte) = (Vec::new(), [0; 1]);
    while !data.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
        data.push(byte[0]);
    }
    let head = String::from_utf8(data).unwrap();
    let length = head
        .to_lowercase()
        .lines()
        .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    stream.read_exact(&mut body).unwrap();
    head + std::str::from_utf8(&body).unwrap()
}

fn route(family: &str, model: &str, base: Option<&str>) -> Route {
    Route {
        family: family.into(),
        model: model.into(),
        base_url: base.map(Into::into),
        api_type: None,
        keyed: true,
    }
}

fn relay(family: &str, base: &str) -> Relay {
    let route = route(family, "m", Some(base));
    Relay::with_peers(&route, KEY, Arc::default(), |_, _| true).unwrap()
}

fn connect(relay: &Relay) -> TcpStream {
    let stream = TcpStream::connect(relay.shared.address).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream
}

/// A request as the runtime would send it, with `extra` header lines.
fn request(relay: &Relay, method: &str, path: &str, extra: &str, body: &str) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\n{extra}Content-Length: {}\r\n\r\n{body}",
        relay.shared.address,
        body.len()
    )
}

fn bearer(relay: &Relay) -> String {
    format!("Authorization: Bearer {}\r\n", relay.token())
}

/// Sends `text` and returns everything that comes back.
fn exchange(relay: &Relay, text: &str) -> String {
    let mut stream = connect(relay);
    stream.write_all(text.as_bytes()).unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    answer
}

fn under(relay: &Relay, path: &str) -> String {
    format!("{}/v1{path}", relay.shared.prefix)
}

#[test]
fn the_provider_gets_the_key_and_the_runtime_a_token() {
    for (family, header, prefix) in [
        ("deepseek", "authorization", "Bearer "),
        ("anthropic", "x-api-key", ""),
        ("gemini", "x-goog-api-key", ""),
    ] {
        let provider = Provider::start();
        let relay = relay(family, &provider.base);
        assert_ne!(relay.token(), KEY);
        let extra = format!(
            "{header}: {prefix}{}\r\nX-Kept: yes\r\nAccept-Encoding: gzip\r\nCookie: a=b\r\n",
            relay.token()
        );
        let path = under(&relay, "/chat?alt=sse");
        let text = request(&relay, "POST", &path, &extra, "{\"a\":1}");
        let answered = thread::spawn(move || {
            let (request, mut stream) = provider.next();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nx-request-id: 7\r\nset-cookie: s\r\ncontent-length: 5\r\n\r\nhello")
                .unwrap();
            request
        });
        let answer = exchange(&relay, &text);
        let request = answered.join().unwrap();
        let lower = request.to_lowercase();
        assert!(
            request.starts_with("POST /v1/chat?alt=sse HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(
            request.contains(&format!("{header}: {prefix}{KEY}\r\n")),
            "{request}"
        );
        assert!(!request.contains(relay.token()), "{request}");
        assert!(
            lower.contains("x-kept: yes") && request.ends_with("{\"a\":1}"),
            "{request}"
        );
        assert!(
            !lower.contains("cookie") && !lower.contains("gzip"),
            "{request}"
        );
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert!(answer.contains("x-request-id: 7\r\n"), "{answer}");
        assert!(
            answer.ends_with("\r\n\r\n5\r\nhello\r\n0\r\n\r\n"),
            "{answer}"
        );
        assert!(
            !answer.contains("set-cookie") && !answer.contains(KEY),
            "{answer}"
        );
    }
}

#[test]
fn an_answer_arrives_as_the_provider_sends_it() {
    let provider = Provider::start();
    let relay = relay("deepseek", &provider.base);
    let mut stream = connect(&relay);
    let path = under(&relay, "/chat");
    let text = request(&relay, "POST", &path, &bearer(&relay), "{}");
    stream.write_all(text.as_bytes()).unwrap();
    let (_, mut answer) = provider.next();
    answer
        .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n")
        .unwrap();
    let mut read = String::new();
    for part in ["data: one\n\n", "data: two\n\n"] {
        // The provider sends the next part only after this one has come through.
        write!(answer, "{:x}\r\n{part}\r\n", part.len()).unwrap();
        while !read.contains(part) {
            let mut buffer = [0; 512];
            let size = stream.read(&mut buffer).expect("the part arrives");
            assert!(size > 0, "{read}");
            read.push_str(std::str::from_utf8(&buffer[..size]).unwrap());
        }
    }
    // Cut off before its end: the runtime must not take it for a whole answer.
    drop(answer);
    stream.read_to_string(&mut read).unwrap();
    assert!(!read.ends_with("0\r\n\r\n"), "{read}");
}

#[test]
fn only_the_token_in_its_place_is_accepted() {
    let provider = Provider::start();
    let relay = relay("anthropic", &provider.base);
    let token = relay.token().to_owned();
    let path = under(&relay, "/messages");
    for extra in [
        String::new(),
        "x-api-key: \r\n".into(),
        format!("x-api-key: {KEY}\r\n"),
        format!("x-api-key: {}\r\n", &token[1..]),
        format!("x-api-key: {token}0\r\n"),
        format!("authorization: Bearer {token}\r\n"),
        format!("x-api-key: {token}\r\nx-api-key: {token}\r\n"),
        format!("x-api-key: {token}\r\nauthorization: Bearer {token}\r\n"),
    ] {
        let answer = exchange(&relay, &request(&relay, "POST", &path, &extra, "{}"));
        assert!(answer.starts_with("HTTP/1.1 401 "), "{extra}: {answer}");
        assert!(!answer.contains(&token) && !answer.contains(KEY));
    }
    assert_eq!(provider.seen(), 0);
}

#[test]
fn nothing_outside_the_providers_address_is_reached() {
    let provider = Provider::start();
    let relay = relay("deepseek", &provider.base);
    let auth = bearer(&relay);
    let prefix = relay.shared.prefix.clone();
    for path in [
        "/".into(),
        "/v1/chat".into(),
        format!("{prefix}/props"),
        format!("{prefix}/v1"),
        format!("{prefix}/v10/chat"),
        format!("{prefix}/v1/../admin"),
        format!("{prefix}/v1/%2e%2e/admin"),
        format!("{prefix}/v1\\..\\admin"),
        format!("{prefix}@example.net/v1/chat"),
        format!("http://example.net{prefix}/v1/chat"),
    ] {
        let answer = exchange(&relay, &request(&relay, "GET", &path, &auth, ""));
        assert!(answer.starts_with("HTTP/1.1 404 "), "{path}: {answer}");
    }
    let path = format!("{prefix}/v1/chat");
    let whole = request(&relay, "POST", &path, &auth, "{}");
    for (text, status) in [
        (whole.replace("POST", "DELETE"), "405"),
        (whole.replace("HTTP/1.1", "HTTP/1.0"), "400"),
        (whole.replace("Host: 127.0.0.1", "Host: example.net"), "400"),
        (
            whole.replace("Content-Length: 2", "Content-Length: 1"),
            "400",
        ),
        (
            whole.replace("Content-Length: 2", "Content-Length: +2"),
            "400",
        ),
        (
            whole.replace(
                "Content-Length: 2",
                "Content-Length: 2\r\nContent-Length: 2",
            ),
            "400",
        ),
        (
            whole.replace("Content-Length: 2", "Transfer-Encoding: chunked"),
            "411",
        ),
        (
            whole.replace("Content-Length: 2", "Content-Length: 99999999"),
            "413",
        ),
    ] {
        let answer = exchange(&relay, &text);
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status} ")),
            "{text}: {answer}"
        );
    }
    assert_eq!(provider.seen(), 0);
}

#[test]
fn an_error_never_carries_the_key_and_a_redirect_is_not_followed() {
    let provider = Provider::start();
    let relay = relay("deepseek", &provider.base);
    let path = under(&relay, "/chat");
    let text = request(&relay, "POST", &path, &bearer(&relay), "{}");
    let body = format!("bad key {KEY}!");
    let long = format!("{}{KEY}", "x".repeat(ERROR_LIMIT - 5));
    for (sent, expected) in [
        (
            format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            ),
            "HTTP/1.1 401 Unauthorized",
        ),
        (
            format!(
                "HTTP/1.1 500 Oops\r\ncontent-length: {}\r\n\r\n{long}",
                long.len()
            ),
            "HTTP/1.1 500 ",
        ),
        (
            "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:9/\r\ncontent-length: 0\r\n\r\n"
                .into(),
            "HTTP/1.1 502 ",
        ),
    ] {
        let answer = thread::scope(|scope| {
            scope.spawn(|| provider.next().1.write_all(sent.as_bytes()).unwrap());
            exchange(&relay, &text)
        });
        assert!(
            answer.starts_with(expected),
            "{}",
            &answer[..200.min(answer.len())]
        );
        assert!(!answer.contains(&KEY[..8]) && !answer.contains("location"));
    }
    assert_eq!(provider.seen(), 3, "nothing is sent twice");
}

/// Whether the other side has ended the connection. Every stream here has its timeout already:
/// macOS refuses to set one after a reset.
fn cut_off(stream: &mut TcpStream) -> bool {
    match stream.read(&mut [0; 1]) {
        Ok(read) => read == 0,
        Err(error) => error.kind() == std::io::ErrorKind::ConnectionReset,
    }
}

#[test]
fn a_stopped_turn_or_runtime_cuts_the_provider_off() {
    let provider = Provider::start();
    let relay = relay("deepseek", &provider.base);
    let path = under(&relay, "/chat");
    let text = request(&relay, "POST", &path, &bearer(&relay), "{}");
    // The runtime hangs up while the provider is still silent.
    let mut stream = connect(&relay);
    stream.write_all(text.as_bytes()).unwrap();
    let (_, mut silent) = provider.next();
    stream.shutdown(Shutdown::Both).unwrap();
    assert!(cut_off(&mut silent));
    // The relay ends with a request under way.
    let mut stream = connect(&relay);
    stream.write_all(text.as_bytes()).unwrap();
    let (_, mut silent) = provider.next();
    let address = relay.shared.address;
    drop(relay);
    assert!(cut_off(&mut silent) && cut_off(&mut stream));
    assert!(TcpStream::connect(address).is_err(), "it no longer listens");
}

#[cfg(target_os = "macos")]
#[test]
fn only_the_runtimes_own_process_is_answered() {
    let provider = Provider::start();
    let relay = Relay::open(&route("deepseek", "m", Some(&provider.base)), KEY).unwrap();
    let path = under(&relay, "/chat");
    let text = request(&relay, "POST", &path, &bearer(&relay), "{}");
    let refused = |what: &str| {
        // Everything is right but the process, as for a program that read the token.
        let mut stream = connect(&relay);
        let _ = stream.write_all(text.as_bytes());
        assert!(cut_off(&mut stream), "{what}");
    };
    refused("before the runtime runs");
    let mut other = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    relay.serve(other.id());
    refused("another process");
    other.kill().unwrap();
    other.wait().unwrap();
    refused("a process that ended");
    assert_eq!(provider.seen(), 0);
    relay.serve(std::process::id());
    let answer = thread::scope(|scope| {
        scope.spawn(|| {
            let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
            provider.next().1.write_all(answer).unwrap();
        });
        exchange(&relay, &text)
    });
    assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
}

#[cfg(not(target_os = "macos"))]
#[test]
fn without_a_way_to_tell_processes_apart_there_is_no_relay() {
    assert!(Relay::open(&route("deepseek", "m", None), KEY).is_err());
}

/// The runtime must treat each provider as it does without a relay.
#[test]
fn the_runtimes_route_keeps_what_octos_decides_by_the_url() {
    let given = |family: &str, model: &str| {
        let route = route(family, model, None);
        let relay = Relay::with_peers(&route, KEY, Arc::default(), |_, _| false).unwrap();
        let given = relay.route().clone();
        assert_eq!(
            (&given.family, &given.model, given.keyed),
            (&route.family, &route.model, true)
        );
        let base = given.base_url.unwrap();
        let place = base
            .strip_prefix(&format!("http://{}", relay.shared.address))
            .unwrap();
        (
            place.to_owned(),
            relay.shared.origin.clone(),
            given.api_type,
        )
    };
    let responses = Some("responses".to_owned());
    for (family, model, place, origin, api) in [
        (
            "deepseek",
            "deepseek-v4",
            "/api.deepseek.com/v1",
            "https://api.deepseek.com",
            None,
        ),
        (
            "openai",
            "gpt-5.5",
            "/api.openai.com/v1",
            "https://api.openai.com",
            responses,
        ),
        (
            "openai",
            "chat-latest",
            "/api.openai.com/v1",
            "https://api.openai.com",
            None,
        ),
        (
            "anthropic",
            "m",
            "/api.anthropic.com",
            "https://api.anthropic.com",
            None,
        ),
        (
            "gemini",
            "m",
            "/generativelanguage.googleapis.com/v1beta",
            "https://generativelanguage.googleapis.com",
            None,
        ),
    ] {
        assert_eq!(
            given(family, model),
            (place.into(), origin.into(), api),
            "{family}"
        );
    }
}

#[test]
fn openai_gets_the_request_octos_sends_it_directly() {
    let body = r#"{"model":"gpt-5.5","temperature":0.0,"top_p":1,"stop":["a"],"input":[{"b":1, "a":{"temperature":2}}],"store":true}"#;
    let sent = r#"{"input":[{"b":1, "a":{"temperature":2}}],"model":"gpt-5.5","store":true}"#;
    for (family, model, path, expected) in [
        ("openai", "gpt-5.5", "/responses", sent),
        ("openai", "gpt-5.5", "/chat", body),
        ("openai", "chat-latest", "/responses", body),
        ("deepseek", "gpt-5.5", "/responses", body),
    ] {
        let provider = Provider::start();
        let route = route(family, model, Some(&provider.base));
        let relay = Relay::with_peers(&route, KEY, Arc::default(), |_, _| true).unwrap();
        let text = request(&relay, "POST", &under(&relay, path), &bearer(&relay), body);
        let mut stream = connect(&relay);
        stream.write_all(text.as_bytes()).unwrap();
        let (request, _) = provider.next();
        assert!(
            request.ends_with(&format!("\r\n\r\n{expected}")),
            "{family} {path}: {request}"
        );
    }
}

#[test]
fn a_key_is_never_sent_in_the_clear() {
    for (base, allowed) in [
        ("https://llm.example/v1", true),
        ("http://127.0.0.1:9/v1", true),
        ("http://[::1]:9/v1", true),
        ("http://localhost:9/v1", true),
        ("http://llm.example/v1", false),
        ("http://127.0.0.1.example/v1", false),
        ("https://user@llm.example/v1", false),
        ("https://llm.example/v1?key=1", false),
        ("ftp://llm.example/v1", false),
    ] {
        let opened = provider_url(&route("custom", "m", Some(base)));
        assert_eq!(opened.is_ok(), allowed, "{base}");
    }
    assert!(provider_url(&route("groq", "m", None)).is_err());
    let broken = Relay::with_peers(
        &route("deepseek", "m", None),
        "a\nb",
        Arc::default(),
        |_, _| true,
    );
    assert!(!format!("{:?}", broken.unwrap_err()).contains("a\nb"));
}
