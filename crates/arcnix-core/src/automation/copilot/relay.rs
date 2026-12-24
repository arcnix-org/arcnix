//! The provider key relay: the runtime never holds the person's API key.
//!
//! The key used to be in the runtime's environment, which every program of the same user can read.
//! Here Arcnix keeps it. The runtime gets a loopback address as its base URL and a random token as
//! its key; the relay puts the real key in place of the token and sends the request to the one
//! provider address it was opened for. A token works for one runtime start.
//!
//! The token is in the runtime's environment, as the key was, so holding it proves nothing. The
//! relay therefore answers only connections that belong to the runtime's own process, and closes
//! any other without reading from it. Where Arcnix cannot tell whose a connection is
//! ([`SUPPORTED`]), the relay does not open.
//!
//! What it forwards is what the runtime asked for: it changes no message, retries nothing and
//! follows no redirect. It ends with the runtime, and so do the requests it has under way.
//!
//! The pinned Octos treats two providers differently by their URL. The relay keeps both as they
//! are without it: DeepSeek's host name stays in the base URL, and OpenAI's models are sent to the
//! Responses API, without the settings Octos adds only for other services (`NOT_FOR_OPENAI`).
use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::pin;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::Duration;
use std::{fmt, thread};

use anyhow::{Context, Result, bail, ensure};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, StatusCode, Url};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use zeroize::Zeroizing;

use super::runtime::Route;

/// Whether Arcnix can tell which process a local connection belongs to.
pub const SUPPORTED: bool = cfg!(target_os = "macos");

const HEAD_LIMIT: usize = 64 * 1024;
const BODY_LIMIT: usize = 32 * 1024 * 1024;
/// An error answer is read whole, so that the key can be taken out of it.
const ERROR_LIMIT: usize = 64 * 1024;
const REQUEST_TIME: Duration = Duration::from_secs(60);
const CONNECT_TIME: Duration = Duration::from_secs(30);
const CONNECTIONS: usize = 32;

/// The headers that can carry a credential.
const CREDENTIALS: [&str; 4] = ["authorization", "x-api-key", "api-key", "x-goog-api-key"];
/// What belongs to one connection, or what the relay sets itself.
const HOP: [&str; 13] = [
    "accept-encoding",
    "connection",
    "content-length",
    "cookie",
    "expect",
    "host",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// The models that the pinned Octos (2.1.0, `is_responses_capable`) calls through OpenAI's
/// Responses API when it talks to OpenAI directly. With another base URL it has to be told.
fn uses_responses(model: &str) -> bool {
    let model = model.to_lowercase();
    model == "gpt-4o"
        || [
            "o1",
            "o3",
            "o4",
            "gpt-4.1",
            "gpt-5",
            "gpt-6",
            "gpt-4o-mini",
            "gpt-4o-2",
            "codex",
        ]
        .iter()
        .any(|prefix| model.starts_with(prefix))
}

/// What the pinned Octos puts into a Responses request only when the base URL is not OpenAI's own.
/// OpenAI's reasoning models refuse a request with a temperature.
const NOT_FOR_OPENAI: [&str; 9] = [
    "chat_template_kwargs",
    "frequency_penalty",
    "min_p",
    "presence_penalty",
    "repetition_penalty",
    "stop",
    "temperature",
    "top_k",
    "top_p",
];

/// A Responses request as Octos sends it to OpenAI itself. The rest of it stays as written.
fn for_openai(body: &[u8]) -> Option<Vec<u8>> {
    let mut parts: BTreeMap<String, &serde_json::value::RawValue> =
        serde_json::from_slice(body).ok()?;
    parts.retain(|name, _| !NOT_FOR_OPENAI.contains(&name.as_str()));
    serde_json::to_vec(&parts).ok()
}

/// Where `route` sends its requests: its own base URL, or the one its family has in the pinned
/// Octos.
fn provider_url(route: &Route) -> Result<Url> {
    let base = match (&route.base_url, route.family.as_str()) {
        (Some(base), _) => base.as_str(),
        (None, "anthropic") => "https://api.anthropic.com",
        (None, "deepseek") => "https://api.deepseek.com/v1",
        (None, "gemini") => "https://generativelanguage.googleapis.com/v1beta",
        (None, "openai") => "https://api.openai.com/v1",
        (None, family) => bail!("The copilot's key relay does not know the provider {family}"),
    };
    let url = Url::parse(base).context("The provider's endpoint is not a URL")?;
    let local = url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && local),
        "The API key is sent only over HTTPS"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "The endpoint can't contain a user name, password, query or fragment"
    );
    Ok(url)
}

/// The header `family` puts its key in.
fn key_header(family: &str) -> &'static str {
    match family {
        "anthropic" => "x-api-key",
        "gemini" => "x-goog-api-key",
        _ => "authorization",
    }
}

type Peers = dyn Fn(SocketAddr, SocketAddr) -> bool + Send + Sync;

struct Shared {
    client: Client,
    /// The provider's origin, without a trailing slash.
    origin: String,
    /// The provider's base path, empty or starting with a slash.
    path: String,
    /// The provider's host as the first part of every path here. Octos treats DeepSeek's own
    /// service specially, and recognizes it by finding its name in the base URL.
    prefix: String,
    header: &'static str,
    /// Whether the runtime was told to use OpenAI's Responses API, which it chooses by itself
    /// without the relay.
    responses: bool,
    token: Zeroizing<String>,
    key: Zeroizing<String>,
    address: SocketAddr,
    open: AtomicUsize,
    /// Whether a connection from the first address to the second is the runtime's.
    peers: Box<Peers>,
}

/// An open relay. Dropping it closes it and cuts off every request it has under way.
pub struct Relay {
    shared: Arc<Shared>,
    route: Route,
    runtime: Arc<AtomicU32>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl fmt::Debug for Relay {
    /// Neither the key nor the token.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Relay")
            .field("address", &self.shared.address)
            .field("provider", &self.shared.origin)
            .finish_non_exhaustive()
    }
}

impl Relay {
    /// Opens a relay for `route` with `key`. It answers nobody until [`Relay::serve`] names the
    /// runtime's process.
    pub fn open(route: &Route, key: &str) -> Result<Self> {
        ensure!(
            SUPPORTED,
            "The copilot's key relay does not work on this system"
        );
        let runtime = Arc::new(AtomicU32::new(0));
        let named = Arc::clone(&runtime);
        Self::with_peers(route, key, runtime, move |from, to| {
            match named.load(Ordering::Acquire) {
                0 => false,
                process => holds_connection(process, from, to),
            }
        })
    }

    fn with_peers(
        route: &Route,
        key: &str,
        runtime: Arc<AtomicU32>,
        peers: impl Fn(SocketAddr, SocketAddr) -> bool + Send + Sync + 'static,
    ) -> Result<Self> {
        ensure!(!key.is_empty(), "The copilot's key relay needs a key");
        let url = provider_url(route)?;
        let responses =
            route.family == "openai" && route.api_type.is_none() && uses_responses(&route.model);
        let header = key_header(&route.family);
        // Fails here rather than at the first message.
        credential(header, key)?;
        let mut client = Client::builder()
            .connect_timeout(CONNECT_TIME)
            .redirect(reqwest::redirect::Policy::none());
        // The runtime used to get this variable for its own requests.
        if let Some(path) = std::env::var_os("SSL_CERT_FILE") {
            let bundle = std::fs::read(&path)
                .with_context(|| format!("Cannot read {}", path.to_string_lossy()))?;
            for certificate in reqwest::Certificate::from_pem_bundle(&bundle)? {
                client = client.add_root_certificate(certificate);
            }
        }
        let mut token = [0; 32];
        getrandom::fill(&mut token).map_err(|_| anyhow::anyhow!("No random numbers"))?;
        let token = Zeroizing::new(token.iter().map(|byte| format!("{byte:02x}")).collect());
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .context("Cannot open the copilot's key relay")?;
        listener.set_nonblocking(true)?;
        let shared = Arc::new(Shared {
            client: client.build()?,
            origin: url.origin().ascii_serialization(),
            path: url.path().trim_end_matches('/').to_owned(),
            prefix: format!("/{}", url.host_str().unwrap_or("provider")),
            header,
            responses,
            token,
            key: Zeroizing::new(key.to_owned()),
            address: listener.local_addr()?,
            open: AtomicUsize::new(0),
            peers: Box::new(peers),
        });
        let route = Route {
            base_url: Some(format!(
                "http://{}{}{}",
                shared.address, shared.prefix, shared.path
            )),
            api_type: if responses {
                Some("responses".into())
            } else {
                route.api_type.clone()
            },
            ..route.clone()
        };
        let (stop, stopped) = oneshot::channel();
        let (serving, weak) = (Arc::clone(&shared), Arc::downgrade(&shared));
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()?;
        let thread = thread::Builder::new()
            .name("copilot-relay".into())
            .spawn(move || {
                executor.spawn(accept(listener, serving));
                // Ends when the relay is dropped. Dropping the executor then drops every task.
                let _ = executor.block_on(stopped);
                drop(executor);
                debug_assert!(Weak::strong_count(&weak) <= 1);
            })?;
        Ok(Self {
            shared,
            route,
            runtime,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    /// The route the runtime gets: this relay in place of the provider.
    pub fn route(&self) -> &Route {
        &self.route
    }

    /// What the runtime gets as its key.
    pub fn token(&self) -> &str {
        &self.shared.token
    }

    /// Answers connections of the process `runtime` from now on, and of no other.
    pub fn serve(&self, runtime: u32) {
        self.runtime.store(runtime, Ordering::Release);
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.runtime.store(0, Ordering::Release);
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// `key` as `header` carries it.
fn credential(header: &str, key: &str) -> Result<HeaderValue> {
    let text = Zeroizing::new(if header == "authorization" {
        format!("Bearer {key}")
    } else {
        key.to_owned()
    });
    let mut value = HeaderValue::from_str(&text)
        .map_err(|_| anyhow::anyhow!("The API key has characters that can't be sent"))?;
    value.set_sensitive(true);
    Ok(value)
}

async fn accept(listener: std::net::TcpListener, shared: Arc<Shared>) {
    let Ok(listener) = TcpListener::from_std(listener) else {
        return;
    };
    loop {
        let Ok((stream, from)) = listener.accept().await else {
            // Out of file descriptors, for example: not a reason to spin.
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        // Before anything is read. A refused connection is closed without a word.
        if !(shared.peers)(from, shared.address) {
            continue;
        }
        if shared.open.fetch_add(1, Ordering::Relaxed) >= CONNECTIONS {
            shared.open.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let _ = answer(stream, &shared).await;
            shared.open.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

struct Request {
    method: Method,
    url: Url,
    headers: HeaderMap,
    body: Vec<u8>,
}

/// Why the relay answers a request itself.
struct Refused(StatusCode, &'static str);

/// Serves one request; every connection carries one.
async fn answer(stream: TcpStream, shared: &Shared) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    let (mut input, mut output) = stream.into_split();
    let request = match tokio::time::timeout(REQUEST_TIME, read(&mut input, shared)).await {
        Ok(Ok(request)) => request,
        Ok(Err(refused)) => return refuse(&mut output, refused).await,
        Err(_) => {
            let late = Refused(StatusCode::REQUEST_TIMEOUT, "The request did not arrive");
            return refuse(&mut output, late).await;
        }
    };
    // The runtime closes the connection when a turn is stopped. The provider is then cut off too,
    // even while it is silent.
    let gone = async {
        let mut byte = [0; 1];
        while input.read(&mut byte).await.is_ok_and(|read| read > 0) {}
    };
    either(forward(request, &mut output, shared), gone)
        .await
        .unwrap_or(Ok(()))
}

/// Waits for `work`, or for `end`, which leaves the work undone.
async fn either<T>(work: impl Future<Output = T>, end: impl Future<Output = ()>) -> Option<T> {
    let (mut work, mut end) = (pin!(work), pin!(end));
    poll_fn(|context| {
        if let Poll::Ready(done) = work.as_mut().poll(context) {
            return Poll::Ready(Some(done));
        }
        end.as_mut().poll(context).map(|()| None)
    })
    .await
}

async fn read(input: &mut OwnedReadHalf, shared: &Shared) -> Result<Request, Refused> {
    const BAD: Refused = Refused(StatusCode::BAD_REQUEST, "The request is not valid");
    let mut data = Vec::new();
    let end = loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        if data.len() > HEAD_LIMIT || input.read_buf(&mut data).await.unwrap_or(0) == 0 {
            return Err(BAD);
        }
    };
    let mut body = data.split_off(end + 4);
    let head = std::str::from_utf8(&data[..end]).map_err(|_| BAD)?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(target), Some("HTTP/1.1"), None) =
        (first.next(), first.next(), first.next(), first.next())
    else {
        return Err(BAD);
    };
    let method = match method {
        "GET" => Method::GET,
        "POST" => Method::POST,
        _ => return Err(Refused(StatusCode::METHOD_NOT_ALLOWED, "Not allowed")),
    };
    let mut headers = HeaderMap::new();
    for line in lines {
        let (name, value) = line.split_once(':').ok_or(BAD)?;
        // A name with a space, or a continued line, is not a valid name.
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| BAD)?;
        let value = HeaderValue::from_str(value.trim()).map_err(|_| BAD)?;
        headers.append(name, value);
    }
    authorize(&headers, shared)?;
    // A page in a browser cannot get here, but would name another host.
    if headers.get("host").map(HeaderValue::as_bytes) != Some(shared.address.to_string().as_bytes())
    {
        return Err(BAD);
    }
    let url = target_url(target, shared).ok_or(Refused(StatusCode::NOT_FOUND, "Not found"))?;
    if headers.contains_key("transfer-encoding") {
        return Err(Refused(StatusCode::LENGTH_REQUIRED, "A length is required"));
    }
    let mut lengths = headers.get_all("content-length").iter();
    let length = match (lengths.next(), lengths.next()) {
        (None, _) => 0,
        (Some(length), None) => length
            .to_str()
            .ok()
            .filter(|text| text.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|text| text.parse::<usize>().ok())
            .ok_or(BAD)?,
        _ => return Err(BAD),
    };
    if length > BODY_LIMIT {
        return Err(Refused(
            StatusCode::PAYLOAD_TOO_LARGE,
            "The request is too large",
        ));
    }
    if body.len() > length {
        return Err(BAD);
    }
    let missing = length - body.len();
    body.reserve_exact(missing);
    let mut rest = input.take(missing as u64);
    if rest.read_to_end(&mut body).await.is_err() || body.len() != length {
        return Err(BAD);
    }
    if shared.responses && url.path().ends_with("/responses") {
        body = for_openai(&body).ok_or(BAD)?;
    }
    for name in HOP.iter().chain(&CREDENTIALS) {
        headers.remove(*name);
    }
    let key = credential(shared.header, &shared.key).map_err(|_| BAD)?;
    headers.insert(HeaderName::from_static(shared.header), key);
    Ok(Request {
        method,
        url,
        headers,
        body,
    })
}

/// Exactly one credential: the token, where this provider's family puts its key.
fn authorize(headers: &HeaderMap, shared: &Shared) -> Result<(), Refused> {
    const DENIED: Refused = Refused(StatusCode::UNAUTHORIZED, "Not authorized");
    let mut given = CREDENTIALS.iter().flat_map(|name| {
        headers
            .get_all(*name)
            .iter()
            .map(move |value| (*name, value))
    });
    let (Some((name, value)), None) = (given.next(), given.next()) else {
        return Err(DENIED);
    };
    let value = value.as_bytes();
    let value = if name == "authorization" {
        value.strip_prefix(b"Bearer ").unwrap_or_default()
    } else {
        value
    };
    let token = shared.token.as_bytes();
    let differs = value.len() != token.len()
        || value.iter().zip(token).fold(0, |all, (a, b)| all | (a ^ b)) != 0;
    if name != shared.header || differs {
        return Err(DENIED);
    }
    Ok(())
}

/// The provider's address for `target`, which has to be under the base URL the runtime was given.
fn target_url(target: &str, shared: &Shared) -> Option<Url> {
    let path = target.strip_prefix(shared.prefix.as_str())?;
    let rest = path.strip_prefix(shared.path.as_str())?;
    // Nothing the runtime asks for needs these, and each could name another place.
    if !rest.starts_with('/') || rest.contains("..") || rest.contains(['%', '\\', '#']) {
        return None;
    }
    let url = Url::parse(&format!("{}{path}", shared.origin)).ok()?;
    let base = format!("{}/", shared.path);
    (url.origin().ascii_serialization() == shared.origin && url.path().starts_with(&base))
        .then_some(url)
}

async fn forward(
    request: Request,
    output: &mut OwnedWriteHalf,
    shared: &Shared,
) -> std::io::Result<()> {
    let sent = shared
        .client
        .request(request.method, request.url)
        .headers(request.headers)
        .body(request.body)
        .send()
        .await;
    let Ok(mut response) = sent else {
        let message = "Arcnix could not reach the AI provider";
        return refuse(output, Refused(StatusCode::BAD_GATEWAY, message)).await;
    };
    let status = response.status();
    if status.is_redirection() {
        let message = "The AI provider's endpoint redirects to another address";
        return refuse(output, Refused(StatusCode::BAD_GATEWAY, message)).await;
    }
    let mut head = format!("HTTP/1.1 {status}\r\nconnection: close\r\n").into_bytes();
    for (name, value) in response.headers() {
        if !HOP.contains(&name.as_str()) && !matches!(name.as_str(), "set-cookie" | "location") {
            head.extend_from_slice(name.as_str().as_bytes());
            head.extend_from_slice(b": ");
            head.extend_from_slice(value.as_bytes());
            head.extend_from_slice(b"\r\n");
        }
    }
    if !status.is_success() {
        let mut body = Vec::new();
        while let Ok(Some(part)) = response.chunk().await {
            body.extend_from_slice(&part);
            if body.len() > ERROR_LIMIT {
                break;
            }
        }
        // Some services quote the key they refuse. Cut only after it is out.
        let read = body.len();
        let mut body = without(body, shared.key.as_bytes());
        if read > ERROR_LIMIT {
            // The part that was not read may hold the rest of a key that starts in this one.
            body.truncate(body.len().saturating_sub(shared.key.len()));
        }
        head.extend_from_slice(format!("content-length: {}\r\n\r\n", body.len()).as_bytes());
        output.write_all(&head).await?;
        output.write_all(&body).await?;
        return output.shutdown().await;
    }
    head.extend_from_slice(b"transfer-encoding: chunked\r\n\r\n");
    output.write_all(&head).await?;
    loop {
        match response.chunk().await {
            Ok(Some(part)) if part.is_empty() => {}
            Ok(Some(part)) => {
                let mut chunk = format!("{:x}\r\n", part.len()).into_bytes();
                chunk.extend_from_slice(&part);
                chunk.extend_from_slice(b"\r\n");
                output.write_all(&chunk).await?;
            }
            Ok(None) => {
                output.write_all(b"0\r\n\r\n").await?;
                return output.shutdown().await;
            }
            // Without the last chunk, so that the runtime sees an answer that was cut off.
            Err(_) => return Ok(()),
        }
    }
}

/// `data` with every `secret` in it replaced.
fn without(data: Vec<u8>, secret: &[u8]) -> Vec<u8> {
    let mut kept = Vec::with_capacity(data.len());
    let mut rest = data.as_slice();
    while !rest.is_empty() {
        if rest.starts_with(secret) {
            kept.extend_from_slice(b"[removed]");
            rest = &rest[secret.len()..];
        } else {
            kept.push(rest[0]);
            rest = &rest[1..];
        }
    }
    kept
}

/// The relay's own answer, in the shape the providers use for errors.
async fn refuse(output: &mut OwnedWriteHalf, refused: Refused) -> std::io::Result<()> {
    let Refused(status, message) = refused;
    let body = serde_json::json!({"error": {"type": "arcnix_relay", "message": message}});
    let body = body.to_string();
    let answer = format!(
        "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    output.write_all(answer.as_bytes()).await?;
    output.shutdown().await
}

/// Whether `process` holds the end of a TCP connection that goes from `from` to `to`.
#[cfg(target_os = "macos")]
fn holds_connection(process: u32, from: SocketAddr, to: SocketAddr) -> bool {
    use std::mem::size_of;

    // `struct socket_fdinfo` in <sys/proc_info.h>, up to the addresses of an IPv4 socket. The
    // kernel fills a buffer of exactly this size, so another layout is refused.
    const SIZE: usize = 792;
    const KIND: usize = 256;
    const FOREIGN_PORT: usize = 264;
    const LOCAL_PORT: usize = 268;
    const VERSIONS: usize = 288;
    const FOREIGN: usize = 296 + 12;
    const LOCAL: usize = 312 + 12;
    const PROC_PIDFDSOCKETINFO: libc::c_int = 3;
    const SOCKET: u32 = 2;
    const TCP: i32 = 2;
    const IPV4: u8 = 1;

    let (SocketAddr::V4(from), SocketAddr::V4(to)) = (from, to) else {
        return false;
    };
    let Ok(process) = libc::c_int::try_from(process) else {
        return false;
    };
    let entry = size_of::<libc::proc_fdinfo>();
    // SAFETY: with no buffer the call only returns the size it would need.
    let needed =
        unsafe { libc::proc_pidinfo(process, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    let Ok(needed) = usize::try_from(needed) else {
        return false;
    };
    // Room for descriptors opened since. One that is missed is a refused connection.
    let count = needed / entry + 32;
    let mut list: Vec<libc::proc_fdinfo> = Vec::with_capacity(count);
    // SAFETY: the buffer has room for `count` entries, and the call says how much it wrote.
    let written = unsafe {
        libc::proc_pidinfo(
            process,
            libc::PROC_PIDLISTFDS,
            0,
            list.as_mut_ptr().cast(),
            (count * entry) as libc::c_int,
        )
    };
    let written = usize::try_from(written).unwrap_or(0) / entry;
    // SAFETY: the kernel initialized this many entries, never more than there is room for.
    unsafe { list.set_len(written.min(count)) };
    list.iter()
        .filter(|open| open.proc_fdtype == SOCKET)
        .any(|open| {
            let mut info = [0u8; SIZE];
            // SAFETY: the buffer is as large as the size passed.
            let size = unsafe {
                libc::proc_pidfdinfo(
                    process,
                    open.proc_fd,
                    PROC_PIDFDSOCKETINFO,
                    info.as_mut_ptr().cast(),
                    SIZE as libc::c_int,
                )
            };
            let int = |at: usize| i32::from_ne_bytes(info[at..at + 4].try_into().unwrap());
            // A port is in network order, in the low half of an int.
            let port = |at: usize| u16::from_be(int(at) as u16);
            let ip = |at: usize| -> [u8; 4] { info[at..at + 4].try_into().unwrap() };
            size == SIZE as libc::c_int
                && int(KIND) == TCP
                && info[VERSIONS] & IPV4 != 0
                && (ip(LOCAL), port(LOCAL_PORT)) == (from.ip().octets(), from.port())
                && (ip(FOREIGN), port(FOREIGN_PORT)) == (to.ip().octets(), to.port())
        })
}

#[cfg(not(target_os = "macos"))]
fn holds_connection(_: u32, _: SocketAddr, _: SocketAddr) -> bool {
    false
}

#[cfg(test)]
mod tests;
