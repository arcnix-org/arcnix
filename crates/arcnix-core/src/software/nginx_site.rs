//! The site form: what a site file says, in the terms people edit, and each
//! change as one targeted edit of the text. Everything the form does not show
//! stays exactly as written, and every edit is parsed again before it is used.
use anyhow::{Context, Result, bail, ensure};

use crate::software::nginx_config::{self as config, Directive, Edits, parse};

/// A directive by its position in the parsed file: child indices from the top
/// level down. A path is only valid for the text it was read from.
pub type Path = Vec<usize>;

/// A directive the form has no field for, shown as its name and arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub path: Path,
    pub name: String,
    /// The arguments as written, quotes included.
    pub args: String,
    /// A block such as `if` or `limit_except`, which is edited in the file.
    pub block: bool,
}

/// What a location does with its requests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Proxy {
        target: String,
        /// `proxy_read_timeout`; empty for the Nginx default.
        timeout: String,
        websocket: bool,
        forwarded: bool,
    },
    Static {
        folder: String,
        /// The folder comes from the server block and is shared with other
        /// locations.
        inherited: bool,
        /// `alias` rather than `root`.
        alias: bool,
        /// Unknown paths fall back to `/index.html`, for single-page apps.
        spa: bool,
        /// How long browsers may keep the files (`expires`); empty for none.
        expires: String,
    },
    Redirect {
        code: String,
        target: String,
    },
    Respond {
        code: String,
        text: String,
    },
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub path: Path,
    /// The match as written, for example `/`, `/api/` or `~* \.(png|jpg)$`.
    pub matching: String,
    pub kind: Kind,
    pub rows: Vec<Row>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Https {
    pub certificate: String,
    pub key: String,
    pub http2: bool,
    pub hsts: bool,
    /// Another server block sends plain HTTP requests to HTTPS.
    pub force: bool,
}

/// An `allow` or `deny` rule for the whole site.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub path: Path,
    pub allow: bool,
    pub address: String,
}

/// One name of a www pair sent to the other.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Www {
    pub from: String,
    pub to: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Auth {
    pub realm: String,
    pub file: String,
}

/// A site file as the form shows it. Fields are `None` when the file does not
/// say one thing in one place, so they must be edited in the file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Site {
    /// `server_name`, when every server block has the same one.
    pub names: Option<String>,
    /// `client_max_body_size`, empty for the default.
    pub upload: Option<String>,
    /// The one server block that serves the site, with the parts below. With
    /// several, only domains and the upload limit are shown.
    pub server: Option<Path>,
    pub ports: Vec<u16>,
    /// HTTPS settings, when the server listens with TLS.
    pub https: Option<Https>,
    /// Basic authentication, when it is on for the whole site.
    pub auth: Option<Auth>,
    /// `allow` and `deny` rules in order, without a final `deny all`.
    pub rules: Vec<Rule>,
    /// The rules end with `deny all`: everyone not allowed is refused.
    pub deny_others: bool,
    /// Security headers the server block sends.
    pub headers: Vec<Header>,
    /// Locations with their own `add_header`, which do not get the server
    /// block's headers (Nginx does not merge them).
    pub own_headers: Vec<String>,
    /// `access_log` and `error_log` arguments as written; empty when the
    /// site uses the global logs.
    pub access_log: String,
    pub error_log: String,
    /// The domain without `www.`, when the site has a real domain that a
    /// www pair can be made of.
    pub www_base: Option<String>,
    /// The www redirect, when one name of the pair is sent to the other.
    pub www: Option<Www>,
    /// The site's request rate limit, when it has one.
    pub limit: Option<Limit>,
    /// Some server block answers plain HTTP on port 80, which Let's
    /// Encrypt needs to check the domains.
    pub plain_http: bool,
    /// The folder challenge files are served from, when every server
    /// block that answers plain HTTP serves them.
    pub acme: Option<String>,
    /// The names a certificate for the site covers: its domains, and the
    /// other www name when that one is sent here.
    pub certificate_names: Vec<String>,
    pub locations: Vec<Location>,
    /// The server block's other directives.
    pub rows: Vec<Row>,
}

impl Site {
    pub fn location(&self, path: &[usize]) -> Option<&Location> {
        self.locations.iter().find(|l| l.path == path)
    }
}

/// A new location's purpose and its main value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NewKind {
    #[default]
    Proxy,
    Static,
    Redirect,
    Respond,
}

/// One change from the form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Names(String),
    Upload(String),
    Matching(Path, String),
    Proxy(Path, String),
    Timeout(Path, String),
    Websocket(Path, bool),
    Forwarded(Path, bool),
    Folder(Path, String),
    Spa(Path, bool),
    Redirect(Path, String, String),
    Respond(Path, String, String),
    AddLocation(String, NewKind, String),
    RemoveLocation(Path),
    RowArgs(Path, String),
    RemoveRow(Path),
    /// A directive added at the end of a block: the server (empty path) or a
    /// location.
    AddRow(Path, String, String),
    Certificate(String),
    Key(String),
    /// Turns HTTPS on with a certificate and key.
    EnableHttps(String, String),
    /// HTTP/2; `true` in the second place writes `http2 on;` (Nginx 1.25.1
    /// and later) instead of the `listen` parameter.
    Http2(bool, bool),
    Hsts(bool),
    ForceHttps(bool),
    /// Basic authentication: the realm and the password file, or off.
    Auth(Option<(String, String)>),
    /// Makes a location do something else, with the new main value.
    LocationKind(Path, NewKind, String),
    /// `expires` in a location that serves files; empty removes it.
    Expires(Path, String),
    /// An `allow` (true) or `deny` rule for an address or network.
    AddRule(bool, String),
    /// Ends the rules with `deny all`, or removes it.
    DenyOthers(bool),
    /// A setting of the main configuration.
    Main(MainField, String),
    /// Show the Nginx version in headers and error pages.
    ServerTokens(bool),
    /// Compress text responses.
    Gzip(bool),
    /// A security header for the whole site, on or off.
    Header(Header, bool),
    /// The site's access log (`access_log`), as arguments; empty uses the
    /// global log.
    AccessLog(String),
    /// The site's error log (`error_log`).
    ErrorLog(String),
    /// A request rate limit for every visitor address, in nginx.conf: name
    /// and rate.
    AddZone(String, String),
    /// The site's rate limit: the limit's name and the burst, or off.
    Limit(Option<(String, String)>),
    /// Serves Let's Encrypt challenge files from the folder in every server
    /// block that answers plain HTTP, or stops (`None`).
    Acme(Option<String>),
    /// The www pair: `None` answers both names, `Some(true)` sends
    /// `www.example.com` to `example.com`, `Some(false)` the other way.
    Www(Option<bool>),
}

/// Response headers that protect visitors, each with the value written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Header {
    /// Pages may only be framed by the same site.
    Frames,
    /// Browsers must not guess content types.
    Sniffing,
    /// Other sites only see the origin in `Referer`.
    Referrer,
}

impl Header {
    pub const ALL: [Header; 3] = [Header::Frames, Header::Sniffing, Header::Referrer];
    pub fn name(self) -> &'static str {
        match self {
            Header::Frames => "X-Frame-Options",
            Header::Sniffing => "X-Content-Type-Options",
            Header::Referrer => "Referrer-Policy",
        }
    }
    fn value(self) -> &'static str {
        match self {
            Header::Frames => "SAMEORIGIN",
            Header::Sniffing => "nosniff",
            Header::Referrer => "strict-origin-when-cross-origin",
        }
    }
}

fn header<'a>(block: &'a Directive, name: &str) -> Option<&'a Directive> {
    block
        .find("add_header")
        .find(|d| d.args.first().is_some_and(|n| n.eq_ignore_ascii_case(name)))
}

/// Settings of the main configuration, in nginx.conf.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MainField {
    /// `worker_processes`, at the top level.
    WorkerProcesses,
    /// `worker_connections`, in `events`.
    WorkerConnections,
    /// `keepalive_timeout`, in `http`.
    Keepalive,
    /// `client_max_body_size`, in `http`.
    Upload,
}

/// The main configuration as the form shows it: the file has an `http` block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Main {
    pub worker_processes: String,
    pub worker_connections: String,
    pub keepalive: String,
    pub upload: String,
    /// Nginx shows its version unless `server_tokens off`.
    pub server_tokens: bool,
    pub gzip: bool,
    /// The path of the `http` block, for adding directives.
    pub http: Path,
    /// Request rate limits sites can use, per visitor address.
    pub zones: Vec<Zone>,
    /// The `http` block's other directives.
    pub rows: Vec<Row>,
}

/// A request rate limit: `limit_req_zone $binary_remote_addr zone=NAME:SIZE
/// rate=RATE;` in nginx.conf.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zone {
    pub path: Path,
    pub name: String,
    pub rate: String,
}

/// A site's use of a rate limit: `limit_req zone=NAME burst=N nodelay;`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Limit {
    pub zone: String,
    /// Requests over the rate that are still served; empty for none.
    pub burst: String,
}

/// A limit per visitor address in the form the main settings write, or
/// `None` for any other `limit_req_zone`, which stays a row.
fn zone(d: &Directive) -> Option<(String, String)> {
    let [key, zone, rate] = d.args.as_slice() else {
        return None;
    };
    let (name, _size) = zone.strip_prefix("zone=")?.split_once(':')?;
    let rate = rate.strip_prefix("rate=")?;
    (key == "$binary_remote_addr").then(|| (name.to_owned(), rate.to_owned()))
}

/// A site's `limit_req`, when it is one this form wrote (or could have).
fn limit(d: &Directive) -> Option<Limit> {
    let mut out = Limit::default();
    for arg in &d.args {
        if let Some(name) = arg.strip_prefix("zone=") {
            out.zone = name.to_owned();
        } else if let Some(burst) = arg.strip_prefix("burst=") {
            out.burst = burst.to_owned();
        } else if arg != "nodelay" {
            return None;
        }
    }
    (!out.zone.is_empty()).then_some(out)
}

fn check_zone_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "A limit name has letters, digits, - and _"
    );
    Ok(())
}

fn check_rate(rate: &str) -> Result<()> {
    let number = rate
        .strip_suffix("r/s")
        .or_else(|| rate.strip_suffix("r/m"));
    ensure!(
        number.is_some_and(|n| !n.is_empty()
            && n.len() <= 6
            && n.bytes().all(|b| b.is_ascii_digit())
            && n != "0"),
        "Enter a rate such as 10r/s or 60r/m"
    );
    Ok(())
}

const GZIP_TYPES: &str = "text/plain text/css text/xml application/json application/javascript application/xml image/svg+xml";

/// The main configuration's settings, or `None` when the file has no `http`
/// block (a site file).
pub fn read_main(text: &str) -> Result<Option<Main>> {
    let directives = parse(text)?;
    let Some(index) = directives
        .iter()
        .position(|d| d.name == "http" && d.block.is_some())
    else {
        return Ok(None);
    };
    let http = &directives[index];
    let top = |name: &str| joined(directives.iter().find(|d| d.name == name));
    let events = directives
        .iter()
        .find(|d| d.name == "events" && d.block.is_some());
    let managed = [
        "keepalive_timeout",
        "client_max_body_size",
        "server_tokens",
        "gzip",
    ];
    Ok(Some(Main {
        worker_processes: top("worker_processes"),
        worker_connections: joined(events.and_then(|e| e.first("worker_connections"))),
        keepalive: joined(http.first("keepalive_timeout")),
        upload: joined(http.first("client_max_body_size")),
        server_tokens: http
            .first("server_tokens")
            .is_none_or(|d| d.args.first().is_none_or(|a| a != "off")),
        gzip: http
            .first("gzip")
            .is_some_and(|d| d.args.first().is_some_and(|a| a == "on")),
        http: vec![index],
        zones: http
            .children()
            .iter()
            .enumerate()
            .filter(|(_, d)| d.name == "limit_req_zone")
            .filter_map(|(i, d)| {
                zone(d).map(|(name, rate)| Zone {
                    path: vec![index, i],
                    name,
                    rate,
                })
            })
            .collect(),
        rows: rows(text, http, &[index], |d| {
            (d.name == "server" && d.block.is_some())
                || managed.contains(&d.name.as_str())
                || (d.name == "limit_req_zone" && zone(d).is_some())
        }),
    }))
}

fn check_address(address: &str) -> Result<()> {
    let (ip, prefix) = address.split_once('/').unwrap_or((address, ""));
    let parsed: Option<std::net::IpAddr> = ip.parse().ok();
    let bits = if parsed.is_some_and(|ip| ip.is_ipv4()) {
        32
    } else {
        128
    };
    ensure!(
        address == "all"
            || (parsed.is_some()
                && (prefix.is_empty() || prefix.parse::<u8>().is_ok_and(|p| p <= bits))),
        "Enter an address such as 203.0.113.5, a network such as 10.0.0.0/8, or all"
    );
    Ok(())
}

fn check_expires(value: &str) -> Result<()> {
    if matches!(value, "" | "off" | "max" | "epoch") {
        return Ok(());
    }
    config::check_timeout(value.strip_prefix('-').unwrap_or(value))
        .map_err(|_| anyhow::anyhow!("Enter a time such as 7d or 12h, or max"))?;
    ensure!(!value.is_empty(), "Enter a time such as 7d or 12h, or max");
    Ok(())
}

const HSTS: &str = "Strict-Transport-Security";
const SPA: &str = "$uri $uri/ /index.html";
const PROXY_HEADERS: [&str; 4] = [
    "proxy_set_header Host $host;",
    "proxy_set_header X-Real-IP $remote_addr;",
    "proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;",
    "proxy_set_header X-Forwarded-Proto $scheme;",
];

fn at<'a>(directives: &'a [Directive], path: &[usize]) -> Option<&'a Directive> {
    let (first, rest) = path.split_first()?;
    let mut d = directives.get(*first)?;
    for i in rest {
        d = d.children().get(*i)?;
    }
    Some(d)
}

/// Server blocks with their paths: at the top level, or in an `http` block
/// (nginx.conf itself, or a file that wraps its own).
fn server_paths(directives: &[Directive]) -> Vec<Path> {
    let mut out = Vec::new();
    for (i, d) in directives.iter().enumerate() {
        match d.name.as_str() {
            "server" if d.block.is_some() => out.push(vec![i]),
            "http" => {
                for (j, c) in d.children().iter().enumerate() {
                    if c.name == "server" && c.block.is_some() {
                        out.push(vec![i, j]);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The site a server block belongs to, in a file that holds several: the
/// first name it answers to, or for a www redirect the name it sends
/// visitors to. Empty for a block without `server_name`.
fn site_key(server: &Directive) -> String {
    if let Some(www) = www_redirect(server) {
        return www.to;
    }
    server
        .first("server_name")
        .and_then(|d| d.args.first())
        .cloned()
        .unwrap_or_default()
}

/// The sites in a file, in the order they first appear. A file such as
/// nginx.conf can hold several; each is edited on its own.
pub fn site_keys(directives: &[Directive]) -> Vec<String> {
    let mut keys = Vec::new();
    for p in server_paths(directives) {
        let key = site_key(at(directives, &p).expect("server path"));
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// Only the server blocks of one site, for its summary.
pub fn site_servers(directives: &[Directive], key: &str) -> Vec<Directive> {
    scoped_paths(directives, Some(key))
        .iter()
        .filter_map(|p| at(directives, p).cloned())
        .collect()
}

/// The server blocks of one site, or of the whole file when no site is named.
fn scoped_paths(directives: &[Directive], scope: Option<&str>) -> Vec<Path> {
    server_paths(directives)
        .into_iter()
        .filter(|p| scope.is_none_or(|key| at(directives, p).is_some_and(|s| site_key(s) == key)))
        .collect()
}

/// The server blocks that serve content, rather than only redirect.
fn content_paths(directives: &[Directive], scope: Option<&str>) -> Vec<Path> {
    let all = scoped_paths(directives, scope);
    let content: Vec<_> = all
        .iter()
        .filter(|p| !at(directives, p).is_some_and(config::redirect_only))
        .cloned()
        .collect();
    if content.is_empty() { all } else { content }
}

fn agreed<T: PartialEq>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let first = values.next()?;
    values.all(|v| v == first).then_some(first)
}

/// The arguments as written, on one line: a list such as `gzip_types` can
/// span several, but form fields hold one line.
fn args_text(text: &str, d: &Directive) -> String {
    let written = &text[d.args_span.clone()];
    if !written.contains(['\n', '\r']) {
        return written.to_owned();
    }
    let mut out = String::with_capacity(written.len());
    let mut space = false;
    for c in written.chars() {
        if c.is_whitespace() {
            space = true;
        } else {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    out
}

fn joined(d: Option<&Directive>) -> String {
    d.map(|d| d.args.join(" ")).unwrap_or_default()
}

fn hsts(block: &Directive) -> Option<&Directive> {
    block.find("add_header").find(|d| {
        d.args
            .first()
            .is_some_and(|name| name.eq_ignore_ascii_case(HSTS))
    })
}

fn auth_on(server: &Directive) -> Option<&Directive> {
    server
        .first("auth_basic")
        .filter(|d| d.args.first().is_some_and(|realm| realm != "off"))
}

fn ssl_listen(listen: &Directive) -> bool {
    config::port(listen).is_some_and(|(_, ssl)| ssl)
}

/// A server block that only sends plain HTTP to HTTPS.
/// A server block that only sends plain HTTP to HTTPS on the same host.
fn https_redirect(server: &Directive) -> bool {
    config::redirect_return(server).is_some_and(|r| {
        r.args.len() == 2
            && r.args[0].starts_with('3')
            && (r.args[1].starts_with("https://$host")
                || r.args[1].starts_with("https://$server_name"))
    })
}

/// An `if ($scheme = http) { return 301 https://…; }` in the server block
/// itself, which sends plain HTTP to HTTPS without a server block of its own.
fn scheme_redirect(server: &Directive) -> Option<&Directive> {
    server.find("if").find(|d| {
        let condition: String = d
            .args
            .concat()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let body = d.children();
        matches!(
            condition.as_str(),
            "($scheme=http)" | "($scheme=\"http\")" | "($scheme='http')"
        ) && body.len() == 1
            && body[0].name == "return"
            && body[0].args.len() == 2
            && body[0].args[0].starts_with('3')
            && body[0].args[1].starts_with("https://")
    })
}

/// The folder Let's Encrypt challenge files are served from, as Nginx sees it.
pub const ACME_ROOT: &str = "/var/www/letsencrypt";

/// A challenge location, for a server block that answers plain HTTP.
fn acme_lines(unit: &str, root: &str) -> Vec<String> {
    vec![
        format!("location ^~ {} {{", config::ACME_PATH),
        format!("{unit}root {root};"),
        format!("{unit}default_type text/plain;"),
        "}".to_owned(),
    ]
}

/// The body of a redirect: a plain `return`, or with a challenge location
/// in front when Let's Encrypt must still reach the challenge files.
fn redirect_body(unit: &str, target: &str, acme: Option<&str>) -> Vec<String> {
    match acme {
        None => vec![format!("return 301 {target};")],
        Some(root) => {
            let mut lines = acme_lines(unit, root);
            lines.push("location / {".to_owned());
            lines.push(format!("{unit}return 301 {target};"));
            lines.push("}".to_owned());
            lines
        }
    }
}

/// Whether a server block answers plain HTTP.
fn plain_http(server: &Directive) -> bool {
    server.find("listen").any(|l| !ssl_listen(l))
}

/// The other half of a www pair: `www.example.com` for `example.com`, and
/// the other way round.
fn www_twin(name: &str) -> String {
    match name.strip_prefix("www.") {
        Some(bare) => bare.to_owned(),
        None => format!("www.{name}"),
    }
}

/// A server block that sends one name of a www pair to the other:
/// `server_name www.example.com; return 301 $scheme://example.com$request_uri;`
fn www_redirect(server: &Directive) -> Option<Www> {
    let ret = config::redirect_return(server)?;
    let names = &server.first("server_name")?.args;
    let [from] = names.as_slice() else {
        return None;
    };
    let [code, target] = ret.args.as_slice() else {
        return None;
    };
    let rest = ["$scheme://", "https://", "http://"]
        .iter()
        .find_map(|p| target.strip_prefix(p))?;
    let to = rest.strip_suffix("$request_uri")?;
    (code.starts_with('3') && www_twin(from) == to).then(|| Www {
        from: from.clone(),
        to: to.to_owned(),
    })
}

fn kind(server: &Directive, location: &Directive) -> Kind {
    if let Some(target) = location.first("proxy_pass") {
        return Kind::Proxy {
            target: joined(Some(target)),
            timeout: joined(location.first("proxy_read_timeout")),
            websocket: location.header("Upgrade").is_some()
                && location.header("Connection").is_some(),
            forwarded: location.header("X-Forwarded-For").is_some(),
        };
    }
    if let Some(ret) = location.first("return") {
        let code = ret.args.first().cloned().unwrap_or_default();
        let value = ret.args.get(1).cloned().unwrap_or_default();
        if ret.args.len() <= 2 && code.bytes().all(|b| b.is_ascii_digit()) && !code.is_empty() {
            return if code.starts_with('3') && !value.is_empty() {
                Kind::Redirect {
                    code,
                    target: value,
                }
            } else {
                Kind::Respond { code, text: value }
            };
        }
        return Kind::Other;
    }
    let own = location.first("root").or_else(|| location.first("alias"));
    let folder = own.or_else(|| server.first("root"));
    match folder {
        Some(d) if d.args.len() == 1 => Kind::Static {
            folder: d.args[0].clone(),
            inherited: own.is_none(),
            alias: d.name == "alias",
            spa: location
                .first("try_files")
                .is_some_and(|t| t.args.join(" ") == SPA),
            expires: joined(location.first("expires")),
        },
        _ => Kind::Other,
    }
}

/// The directives a location's fields stand for.
fn managed_in_location(kind: &Kind, d: &Directive) -> bool {
    match kind {
        Kind::Proxy { .. } => {
            matches!(d.name.as_str(), "proxy_pass" | "proxy_read_timeout")
                || (d.name == "proxy_set_header"
                    && d.args.first().is_some_and(|h| {
                        ["Upgrade", "Connection", "X-Forwarded-For"]
                            .iter()
                            .any(|n| h.eq_ignore_ascii_case(n))
                    }))
        }
        Kind::Static { inherited, spa, .. } => {
            (!inherited && matches!(d.name.as_str(), "root" | "alias"))
                || (*spa && d.name == "try_files")
                || d.name == "expires"
        }
        Kind::Redirect { .. } | Kind::Respond { .. } => d.name == "return",
        Kind::Other => false,
    }
}

fn rows(
    text: &str,
    block: &Directive,
    base: &[usize],
    managed: impl Fn(&Directive) -> bool,
) -> Vec<Row> {
    block
        .children()
        .iter()
        .enumerate()
        .filter(|(_, d)| !managed(d))
        .map(|(i, d)| Row {
            path: [base, &[i]].concat(),
            name: d.name.clone(),
            args: args_text(text, d),
            block: d.block.is_some(),
        })
        .collect()
}

pub fn read(text: &str) -> Result<Site> {
    read_in(text, None)
}

/// Reads one site of a file that holds several, by its key from
/// [`site_keys`]; `None` reads every server block in the file.
pub fn read_in(text: &str, scope: Option<&str>) -> Result<Site> {
    let directives = parse(text)?;
    let all = scoped_paths(&directives, scope);
    let content = content_paths(&directives, scope);
    let mut site = Site::default();
    if all.is_empty() {
        return Ok(site);
    }
    let server_at = |p: &Path| at(&directives, p).expect("server path");
    // A www redirect has the other name of the pair on purpose.
    site.names = agreed(
        all.iter()
            .filter(|p| www_redirect(server_at(p)).is_none())
            .map(|p| server_at(p).first("server_name").map(|d| d.args.join(" "))),
    )
    .flatten();
    site.upload = agreed(
        content
            .iter()
            .map(|p| joined(server_at(p).first("client_max_body_size"))),
    );
    for p in &all {
        for (port, _) in server_at(p).find("listen").filter_map(config::port) {
            if !site.ports.contains(&port) {
                site.ports.push(port);
            }
        }
    }
    site.ports.sort_unstable();
    let [path] = content.as_slice() else {
        return Ok(site);
    };
    let server = server_at(path);
    site.server = Some(path.clone());
    if server.find("listen").any(ssl_listen) {
        site.https = Some(Https {
            certificate: joined(server.first("ssl_certificate")),
            key: joined(server.first("ssl_certificate_key")),
            http2: server
                .first("http2")
                .is_some_and(|d| d.args.first().is_some_and(|a| a == "on"))
                || server
                    .find("listen")
                    .any(|l| l.args.iter().any(|a| a == "http2")),
            hsts: hsts(server).is_some(),
            force: scheme_redirect(server).is_some()
                || all
                    .iter()
                    .any(|p| p != path && https_redirect(server_at(p))),
        });
    }
    if let Some(realm) = auth_on(server) {
        site.auth = Some(Auth {
            realm: joined(Some(realm)),
            file: joined(server.first("auth_basic_user_file")),
        });
    }
    let access: Vec<(usize, &Directive)> = server
        .children()
        .iter()
        .enumerate()
        .filter(|(_, d)| matches!(d.name.as_str(), "allow" | "deny") && d.args.len() == 1)
        .collect();
    site.headers = Header::ALL
        .into_iter()
        .filter(|h| header(server, h.name()).is_some())
        .collect();
    site.own_headers = server
        .find("location")
        .filter(|l| l.block.is_some() && l.first("add_header").is_some())
        .map(|l| args_text(text, l))
        .collect();
    site.access_log = server
        .first("access_log")
        .map(|d| args_text(text, d))
        .unwrap_or_default();
    site.error_log = server
        .first("error_log")
        .map(|d| args_text(text, d))
        .unwrap_or_default();
    let main_names: Vec<&String> = server
        .first("server_name")
        .map(|d| d.args.iter().collect())
        .unwrap_or_default();
    site.www = all
        .iter()
        .filter(|p| *p != path)
        .find_map(|p| www_redirect(server_at(p)));
    site.www_base = main_names
        .iter()
        .find(|n| n.contains('.') && !n.contains(['*', '~', '$']) && !n.starts_with('.'))
        .map(|n| n.strip_prefix("www.").unwrap_or(n).to_owned());
    site.limit = server.first("limit_req").and_then(limit);
    let plain: Vec<&Directive> = all
        .iter()
        .map(server_at)
        .filter(|s| plain_http(s))
        .collect();
    site.plain_http = plain.iter().any(|s| {
        s.find("listen")
            .filter_map(config::port)
            .any(|(port, ssl)| port == 80 && !ssl)
    });
    let acme_root = |s: &Directive| {
        config::acme_location(s)
            .and_then(|l| l.first("root").or_else(|| l.first("alias")))
            .map(|d| joined(Some(d)))
    };
    // Let's Encrypt follows a redirect to HTTPS, so a block that sends
    // plain HTTP there counts when the HTTPS block serves the files.
    let secure_root = server
        .find("listen")
        .any(ssl_listen)
        .then(|| acme_root(server))
        .flatten();
    let roots: Vec<Option<String>> = plain
        .iter()
        .map(|s| acme_root(s).or_else(|| https_redirect(s).then(|| secure_root.clone()).flatten()))
        .collect();
    site.acme = match roots.split_first() {
        Some((Some(first), rest)) if rest.iter().all(|r| r.as_ref() == Some(first)) => {
            Some(first.clone())
        }
        _ => None,
    };
    let mut names: Vec<String> = main_names
        .iter()
        .filter(|n| n.contains('.') && !n.contains(['*', '~', '$']) && !n.starts_with('.'))
        .map(|n| n.to_string())
        .collect();
    if let Some(www) = &site.www
        && !names.contains(&www.from)
    {
        names.push(www.from.clone());
    }
    site.certificate_names = names;
    site.deny_others = access
        .last()
        .is_some_and(|(_, d)| d.name == "deny" && d.args[0] == "all");
    let listed = access.len() - usize::from(site.deny_others);
    site.rules = access[..listed]
        .iter()
        .map(|(i, d)| Rule {
            path: [path.as_slice(), &[*i]].concat(),
            allow: d.name == "allow",
            address: d.args[0].clone(),
        })
        .collect();
    let mut inherited_root = false;
    for (i, d) in server.children().iter().enumerate() {
        if d.name != "location" || d.block.is_none() {
            continue;
        }
        // The Let's Encrypt section manages the challenge location.
        if config::acme_location(server).is_some_and(|a| a.span == d.span) {
            continue;
        }
        let kind = kind(server, d);
        inherited_root |= matches!(
            kind,
            Kind::Static {
                inherited: true,
                ..
            }
        );
        let base = [path.as_slice(), &[i]].concat();
        let location_rows = rows(text, d, &base, |c| managed_in_location(&kind, c));
        site.locations.push(Location {
            path: base,
            matching: args_text(text, d),
            kind,
            rows: location_rows,
        });
    }
    let https = site.https.is_some();
    let auth = site.auth.is_some();
    site.rows = rows(text, server, path, |d| {
        let block_location = d.name == "location" && d.block.is_some();
        block_location
            || (https && scheme_redirect(server).is_some_and(|r| r.span == d.span))
            || matches!(
                d.name.as_str(),
                "listen" | "server_name" | "client_max_body_size"
            )
            || (https
                && matches!(
                    d.name.as_str(),
                    "ssl_certificate" | "ssl_certificate_key" | "http2"
                ))
            || (https
                && d.name == "add_header"
                && d.args.first().is_some_and(|h| h.eq_ignore_ascii_case(HSTS)))
            || (auth && matches!(d.name.as_str(), "auth_basic" | "auth_basic_user_file"))
            || (inherited_root && d.name == "root")
            || (matches!(d.name.as_str(), "allow" | "deny") && d.args.len() == 1)
            || (d.name == "add_header"
                && Header::ALL.iter().any(|h| {
                    d.args
                        .first()
                        .is_some_and(|n| n.eq_ignore_ascii_case(h.name()))
                }))
            || (matches!(d.name.as_str(), "access_log" | "error_log")
                && server.find(&d.name).count() == 1)
            || (d.name == "limit_req"
                && server.find("limit_req").count() == 1
                && limit(d).is_some())
            || (d.name == "limit_req_status"
                && server
                    .first("limit_req")
                    .is_some_and(|l| limit(l).is_some()))
    });
    Ok(site)
}

/// One more indentation level than `indent`, in the file's own style.
fn deeper(edits: &Edits, block: &Directive) -> (String, String) {
    let outer = edits.indent(block).to_owned();
    let inner = edits.inner_indent(block);
    let unit = inner
        .strip_prefix(outer.as_str())
        .filter(|u| !u.is_empty())
        .unwrap_or("    ")
        .to_owned();
    (inner, unit)
}

fn check_args(name: &str, args: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            && !name.as_bytes()[0].is_ascii_digit(),
        "A directive name has lowercase letters, digits and underscores"
    );
    ensure!(
        args.len() <= 2048 && !args.contains(['\n', '\r']),
        "Arguments must fit on one line"
    );
    let parsed = parse(&format!("{name} {args};"))
        .ok()
        .filter(|d| d.len() == 1 && d[0].block.is_none());
    ensure!(
        parsed.is_some(),
        "These arguments cannot be read; check quotes, semicolons and braces"
    );
    Ok(())
}

fn check_matching(value: &str) -> Result<()> {
    ensure!(
        !value.trim().is_empty(),
        "Enter the path this location matches, such as /api/"
    );
    ensure!(
        !value.contains(['\n', '\r']),
        "The match must fit on one line"
    );
    let parsed = parse(&format!("location {value} {{}}"))
        .ok()
        .filter(|d| d.len() == 1 && d[0].block.is_some() && (1..=2).contains(&d[0].args.len()));
    ensure!(
        parsed.is_some(),
        "Enter a path such as /api/, or a modifier and a path such as = /health"
    );
    Ok(())
}

fn check_code(code: &str, redirect: bool) -> Result<()> {
    let number: u16 = code.parse().unwrap_or(0);
    if redirect {
        ensure!(
            matches!(number, 301 | 302 | 303 | 307 | 308),
            "Choose a redirect status: 301, 302, 303, 307 or 308"
        );
    } else {
        ensure!(
            (100..=599).contains(&number) && code.len() == 3,
            "Enter an HTTP status between 100 and 599"
        );
    }
    Ok(())
}

fn check_target(target: &str) -> Result<()> {
    config::plain_value(target, "The address")?;
    ensure!(
        target.starts_with('/')
            || target.starts_with("http://")
            || target.starts_with("https://")
            || target.starts_with('$'),
        "Redirect to a path such as /new/ or an address starting with http:// or https://"
    );
    Ok(())
}

/// Text for `return`: quoted, with quotes and backslashes escaped.
fn quoted(text: &str) -> Result<String> {
    ensure!(
        text.len() <= 1024 && !text.contains(['\n', '\r']),
        "The response text must fit on one line"
    );
    Ok(format!(
        "\"{}\"",
        text.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn check_path(value: &str, what: &str) -> Result<()> {
    config::plain_value(value, what)?;
    ensure!(
        value.starts_with('/'),
        "Enter the full path, starting with /"
    );
    Ok(())
}

/// The lines of a new location's body.
fn location_body(kind: NewKind, matching: &str, value: &str) -> Result<Vec<String>> {
    let value = value.trim();
    Ok(match kind {
        NewKind::Proxy => {
            config::check_proxy(value)?;
            let mut lines = vec![
                format!("proxy_pass {value};"),
                "proxy_http_version 1.1;".into(),
            ];
            lines.extend(PROXY_HEADERS.iter().map(|l| l.to_string()));
            lines
        }
        NewKind::Static => {
            config::check_folder(value)?;
            let path = parse(&format!("location {matching} {{}}"))?[0]
                .args
                .last()
                .cloned()
                .unwrap_or_default();
            if path == "/" {
                vec![format!("root {value};")]
            } else {
                // A folder for one path is an alias; both end with / so the
                // rest of the request path is kept.
                let folder = if path.ends_with('/') && !value.ends_with('/') {
                    format!("{value}/")
                } else {
                    value.to_owned()
                };
                vec![format!("alias {folder};")]
            }
        }
        NewKind::Redirect => {
            check_target(value)?;
            vec![format!("return 301 {value};")]
        }
        NewKind::Respond => vec![format!("return 200 {};", quoted(value)?)],
    })
}

/// Applies one change, leaving the rest of the file as written.
pub fn apply(text: &str, change: &Change) -> Result<String> {
    apply_in(text, None, change)
}

/// Applies one change to one site of a file that holds several; see
/// [`read_in`].
pub fn apply_in(text: &str, scope: Option<&str>, change: &Change) -> Result<String> {
    let directives = parse(text)?;
    let all = scoped_paths(&directives, scope);
    let content = content_paths(&directives, scope);
    let get =
        |path: &[usize]| at(&directives, path).context("This part of the file changed; reopen it");
    let single = || -> Result<&Directive> {
        match content.as_slice() {
            [path] => get(path),
            _ => bail!("This file has several server blocks; edit it in File"),
        }
    };
    let location = |path: &[usize]| -> Result<&Directive> {
        let d = get(path)?;
        ensure!(
            d.name == "location" && d.block.is_some(),
            "This part of the file changed; reopen it"
        );
        Ok(d)
    };
    let mut edits = Edits::new(text);
    match change {
        Change::Names(names) => {
            config::check_names(names)?;
            let names = names.split_whitespace().collect::<Vec<_>>().join(" ");
            if let Some(scope) = scope {
                // The first name tells the sites in the file apart.
                let first = names.split(' ').next().unwrap_or_default();
                ensure!(
                    first == scope || !site_keys(&directives).iter().any(|k| k == first),
                    "Another site in this file already answers to {first}"
                );
            }
            for p in &all {
                let server = get(p)?;
                if www_redirect(server).is_some() {
                    continue;
                }
                if let Some(d) = server.first("server_name") {
                    edits.replace_args(d, &names);
                }
            }
        }
        Change::Upload(value) => {
            let value = value.trim();
            config::check_size(value)?;
            for p in &content {
                let server = get(p)?;
                match (server.first("client_max_body_size"), value.is_empty()) {
                    (Some(d), true) => edits.remove(d),
                    (Some(d), false) => edits.replace_args(d, value),
                    (None, false) => {
                        let line = format!("client_max_body_size {value};");
                        match server.first("server_name") {
                            Some(anchor) => edits.insert_after(anchor, &[line]),
                            None => edits.insert_first(server, &[line]),
                        }
                    }
                    (None, true) => {}
                }
            }
        }
        Change::Matching(path, value) => {
            check_matching(value)?;
            edits.replace_args(location(path)?, value.trim());
        }
        Change::Proxy(path, target) => {
            let target = target.trim();
            config::check_proxy(target)?;
            let d = location(path)?
                .first("proxy_pass")
                .context("This location does not forward requests")?;
            edits.replace_args(d, target);
        }
        Change::Timeout(path, value) => {
            let value = value.trim();
            config::check_timeout(value)?;
            let l = location(path)?;
            let pass = l
                .first("proxy_pass")
                .context("This location does not forward requests")?;
            match (l.first("proxy_read_timeout"), value.is_empty()) {
                (Some(d), true) => edits.remove(d),
                (Some(d), false) => edits.replace_args(d, value),
                (None, false) => {
                    edits.insert_after(pass, &[format!("proxy_read_timeout {value};")])
                }
                (None, true) => {}
            }
        }
        Change::Websocket(path, on) => {
            let l = location(path)?;
            let pass = l
                .first("proxy_pass")
                .context("This location does not forward requests")?;
            if *on {
                let mut lines = Vec::new();
                if l.first("proxy_http_version").is_none() {
                    lines.push("proxy_http_version 1.1;".to_owned());
                }
                if l.header("Upgrade").is_none() {
                    lines.push("proxy_set_header Upgrade $http_upgrade;".to_owned());
                }
                if l.header("Connection").is_none() {
                    lines.push("proxy_set_header Connection \"upgrade\";".to_owned());
                }
                if !lines.is_empty() {
                    edits.insert_after(pass, &lines);
                }
            } else {
                for name in ["Upgrade", "Connection"] {
                    if let Some(d) = l.header(name) {
                        edits.remove(d);
                    }
                }
            }
        }
        Change::Forwarded(path, on) => {
            let l = location(path)?;
            let pass = l
                .first("proxy_pass")
                .context("This location does not forward requests")?;
            match (l.header("X-Forwarded-For"), on) {
                (None, true) => {
                    let anchor = l.find("proxy_set_header").last().unwrap_or(pass);
                    edits.insert_after(
                        anchor,
                        &[
                            "proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;"
                                .to_owned(),
                        ],
                    );
                }
                (Some(d), false) => edits.remove(d),
                _ => {}
            }
        }
        Change::Folder(path, folder) => {
            let folder = folder.trim();
            config::check_folder(folder)?;
            let l = location(path)?;
            let server = get(&path[..path.len() - 1])?;
            let d = l
                .first("root")
                .or_else(|| l.first("alias"))
                .or_else(|| server.first("root"))
                .context("This location does not serve a folder")?;
            edits.replace_args(d, folder);
        }
        Change::Spa(path, on) => {
            let l = location(path)?;
            match (l.first("try_files"), on) {
                (Some(d), true) => edits.replace_args(d, SPA),
                (Some(d), false) if d.args.join(" ") == SPA => {
                    edits.replace_args(d, "$uri $uri/ =404")
                }
                (None, true) => {
                    let line = format!("try_files {SPA};");
                    match l.first("root").or_else(|| l.first("alias")) {
                        Some(anchor) => edits.insert_after(anchor, &[line]),
                        None => edits.insert_first(l, &[line]),
                    }
                }
                _ => {}
            }
        }
        Change::Redirect(path, code, target) => {
            let target = target.trim();
            check_code(code, true)?;
            check_target(target)?;
            let d = location(path)?
                .first("return")
                .context("This location does not redirect")?;
            edits.replace_args(d, &format!("{code} {target}"));
        }
        Change::Respond(path, code, response) => {
            check_code(code, false)?;
            let d = location(path)?
                .first("return")
                .context("This location does not return a response")?;
            let value = if response.is_empty() {
                code.clone()
            } else {
                format!("{code} {}", quoted(response)?)
            };
            edits.replace_args(d, &value);
        }
        Change::AddLocation(matching, kind, value) => {
            let matching = matching.trim();
            check_matching(matching)?;
            let server = single()?;
            let wanted = parse(&format!("location {matching} {{}}"))?[0].args.clone();
            ensure!(
                !server.find("location").any(|l| l.args == wanted),
                "This site already has a location for {matching}"
            );
            let (_, unit) = deeper(&edits, server);
            let mut lines = vec![format!("location {matching} {{")];
            lines.extend(
                location_body(*kind, matching, value)?
                    .into_iter()
                    .map(|l| format!("{unit}{l}")),
            );
            lines.push("}".into());
            match server.find("location").last() {
                Some(last) => {
                    let mut spaced = vec![String::new()];
                    spaced.extend(lines);
                    edits.insert_after(last, &spaced);
                }
                None => edits.insert_last(server, &lines),
            }
        }
        Change::RemoveLocation(path) => edits.remove(location(path)?),
        Change::RowArgs(path, value) => {
            let d = get(path)?;
            ensure!(d.block.is_none(), "Edit blocks in File");
            check_args(&d.name, value.trim())?;
            edits.replace_args(d, value.trim());
        }
        Change::RemoveRow(path) => edits.remove(get(path)?),
        Change::AddRow(path, name, value) => {
            let name = name.trim();
            check_args(name, value.trim())?;
            let block = if path.is_empty() {
                single()?
            } else {
                let d = get(path)?;
                ensure!(
                    d.block.is_some(),
                    "This part of the file changed; reopen it"
                );
                d
            };
            let line = if value.trim().is_empty() {
                format!("{name};")
            } else {
                format!("{name} {};", value.trim())
            };
            // Before the first block (locations, servers), where block-wide
            // directives usually are.
            let anchor = block
                .children()
                .iter()
                .take_while(|d| d.block.is_none())
                .last();
            match anchor {
                Some(anchor) => edits.insert_after(anchor, &[line]),
                None if path.is_empty() => edits.insert_first(block, &[line]),
                None => edits.insert_last(block, &[line]),
            }
        }
        Change::Certificate(value) | Change::Key(value) => {
            let value = value.trim();
            check_path(value, "The file")?;
            let server = single()?;
            let name = if matches!(change, Change::Certificate(_)) {
                "ssl_certificate"
            } else {
                "ssl_certificate_key"
            };
            match server.first(name) {
                Some(d) => edits.replace_args(d, value),
                None => {
                    let anchor = server
                        .first("ssl_certificate")
                        .or_else(|| server.first("server_name"))
                        .or_else(|| server.find("listen").last());
                    let line = format!("{name} {value};");
                    match anchor {
                        Some(anchor) => edits.insert_after(anchor, &[line]),
                        None => edits.insert_first(server, &[line]),
                    }
                }
            }
        }
        Change::EnableHttps(certificate, key) => {
            let (certificate, key) = (certificate.trim(), key.trim());
            check_path(certificate, "The certificate")?;
            check_path(key, "The key")?;
            let server = single()?;
            ensure!(
                !server.find("listen").any(ssl_listen),
                "HTTPS is already on"
            );
            let ipv6 = server
                .find("listen")
                .any(|l| l.args.first().is_some_and(|a| a.starts_with('[')));
            let mut listens = vec!["listen 443 ssl;".to_owned()];
            if ipv6 {
                listens.push("listen [::]:443 ssl;".to_owned());
            }
            let files = vec![
                format!("ssl_certificate {certificate};"),
                format!("ssl_certificate_key {key};"),
            ];
            match (server.find("listen").last(), server.first("server_name")) {
                (Some(listen), Some(name)) => {
                    edits.insert_after(listen, &listens);
                    edits.insert_after(name, &files);
                }
                (Some(listen), None) => edits.insert_after(listen, &[listens, files].concat()),
                (None, Some(name)) => edits.insert_after(name, &[listens, files].concat()),
                (None, None) => edits.insert_first(server, &[listens, files].concat()),
            }
        }
        Change::Http2(on, directive) => {
            let server = single()?;
            ensure!(server.find("listen").any(ssl_listen), "Turn on HTTPS first");
            if *on {
                if *directive {
                    let anchor = server.find("listen").last().expect("an HTTPS listen");
                    if server.first("http2").is_none() {
                        edits.insert_after(anchor, &["http2 on;".to_owned()]);
                    } else if let Some(d) = server.first("http2") {
                        edits.replace_args(d, "on");
                    }
                } else {
                    for l in server
                        .find("listen")
                        .filter(|l| ssl_listen(l) && !l.args.iter().any(|a| a == "http2"))
                    {
                        edits.replace_args(l, &format!("{} http2", args_text(text, l)));
                    }
                }
            } else {
                if let Some(d) = server.first("http2") {
                    edits.remove(d);
                }
                for l in server
                    .find("listen")
                    .filter(|l| l.args.iter().any(|a| a == "http2"))
                {
                    let kept: Vec<_> = l.args.iter().filter(|a| *a != "http2").cloned().collect();
                    edits.replace_args(l, &kept.join(" "));
                }
            }
        }
        Change::Hsts(on) => {
            let server = single()?;
            ensure!(server.find("listen").any(ssl_listen), "Turn on HTTPS first");
            match (hsts(server), on) {
                (None, true) => {
                    let anchor = server
                        .first("ssl_certificate_key")
                        .or_else(|| server.first("ssl_certificate"))
                        .or_else(|| server.first("server_name"))
                        .or_else(|| server.find("listen").last())
                        .expect("an HTTPS listen");
                    edits.insert_after(
                        anchor,
                        &[format!("add_header {HSTS} \"max-age=31536000\" always;")],
                    );
                }
                (Some(d), false) => edits.remove(d),
                _ => {}
            }
        }
        Change::ForceHttps(on) => {
            let path = match content.as_slice() {
                [path] => path.clone(),
                _ => bail!("This file has several server blocks; edit it in File"),
            };
            let server = get(&path)?;
            ensure!(server.find("listen").any(ssl_listen), "Turn on HTTPS first");
            let redirects: Vec<_> = all
                .iter()
                .filter(|p| **p != path)
                .map(|p| get(p))
                .collect::<Result<_>>()?;
            let redirects: Vec<_> = redirects
                .into_iter()
                .filter(|s| https_redirect(s))
                .collect();
            let plain: Vec<_> = server.find("listen").filter(|l| !ssl_listen(l)).collect();
            let ipv6 = server
                .find("listen")
                .any(|l| l.args.first().is_some_and(|a| a.starts_with('[')));
            let inline = scheme_redirect(server);
            if *on {
                ensure!(
                    redirects.is_empty() && inline.is_none(),
                    "Plain HTTP already goes to HTTPS"
                );
                let names = server.first("server_name").map(|d| args_text(text, d));
                let (_, unit) = deeper(&edits, server);
                let mut lines = vec!["server {".to_owned(), format!("{unit}listen 80;")];
                if ipv6 {
                    lines.push(format!("{unit}listen [::]:80;"));
                }
                if let Some(names) = names {
                    lines.push(format!("{unit}server_name {names};"));
                }
                // Keep serving challenge files on plain HTTP, or renewal breaks.
                let acme = config::acme_location(server)
                    .and_then(|l| l.first("root"))
                    .map(|d| joined(Some(d)));
                for line in redirect_body(&unit, "https://$host$request_uri", acme.as_deref()) {
                    lines.push(format!("{unit}{line}"));
                }
                lines.push("}".to_owned());
                edits.insert_before(server, &lines);
                for l in plain {
                    edits.remove(l);
                }
            } else if let Some(inline) = inline.filter(|_| redirects.is_empty()) {
                // The server already answers plain HTTP; only the redirect goes.
                edits.remove(inline);
            } else {
                ensure!(!redirects.is_empty(), "Plain HTTP does not go to HTTPS");
                for r in redirects {
                    edits.remove(r);
                }
                if plain.is_empty() {
                    let mut lines = vec!["listen 80;".to_owned()];
                    if ipv6 {
                        lines.push("listen [::]:80;".to_owned());
                    }
                    let anchor = server.find("listen").last().expect("an HTTPS listen");
                    edits.insert_after(anchor, &lines);
                }
            }
        }
        Change::Auth(setting) => {
            let server = single()?;
            match setting {
                Some((realm, file)) => {
                    let realm = realm.trim();
                    ensure!(
                        !realm.is_empty() && realm != "off",
                        "Enter the name shown in the login prompt"
                    );
                    check_path(file.trim(), "The password file")?;
                    let realm = quoted(realm)?;
                    match (
                        auth_on(server).or(server.first("auth_basic")),
                        server.first("auth_basic_user_file"),
                    ) {
                        (Some(a), Some(f)) => {
                            edits.replace_args(a, &realm);
                            edits.replace_args(f, file.trim());
                        }
                        (Some(a), None) => {
                            edits.replace_args(a, &realm);
                            edits.insert_after(
                                a,
                                &[format!("auth_basic_user_file {};", file.trim())],
                            );
                        }
                        (None, Some(f)) => {
                            edits.replace_args(f, file.trim());
                            edits.insert_after(f, &[format!("auth_basic {realm};")]);
                        }
                        (None, None) => {
                            let lines = [
                                format!("auth_basic {realm};"),
                                format!("auth_basic_user_file {};", file.trim()),
                            ];
                            let anchor = server
                                .children()
                                .iter()
                                .take_while(|d| !(d.name == "location" && d.block.is_some()))
                                .last();
                            match anchor {
                                Some(anchor) => edits.insert_after(anchor, &lines),
                                None => edits.insert_first(server, &lines),
                            }
                        }
                    }
                }
                None => {
                    for name in ["auth_basic", "auth_basic_user_file"] {
                        if let Some(d) = server.first(name) {
                            edits.remove(d);
                        }
                    }
                }
            }
        }
        Change::Header(h, on) => {
            let server = single()?;
            match (header(server, h.name()), on) {
                (None, true) => {
                    let line = format!("add_header {} \"{}\" always;", h.name(), h.value());
                    let anchor = server
                        .find("add_header")
                        .last()
                        .or_else(|| server.first("ssl_certificate_key"))
                        .or_else(|| server.first("server_name"))
                        .or_else(|| server.find("listen").last());
                    match anchor {
                        Some(anchor) => edits.insert_after(anchor, &[line]),
                        None => edits.insert_first(server, &[line]),
                    }
                }
                (Some(d), false) => edits.remove(d),
                _ => {}
            }
        }
        Change::AccessLog(value) | Change::ErrorLog(value) => {
            let value = value.trim();
            let name = if matches!(change, Change::AccessLog(_)) {
                "access_log"
            } else {
                "error_log"
            };
            let server = single()?;
            ensure!(
                server.find(name).count() <= 1,
                "This site writes several {name} lines; edit them in File"
            );
            if !value.is_empty() {
                check_args(name, value)?;
                let first = value.split_whitespace().next().unwrap_or_default();
                ensure!(
                    first.starts_with('/')
                        || first == "off"
                        || first == "stderr"
                        || first.starts_with("syslog:"),
                    "Enter a full path such as /var/log/nginx/site.log, or off"
                );
            }
            match (server.first(name), value.is_empty()) {
                (Some(d), true) => edits.remove(d),
                (Some(d), false) => edits.replace_args(d, value),
                (None, false) => {
                    let line = format!("{name} {value};");
                    let anchor = server
                        .first("access_log")
                        .or_else(|| server.first("error_log"))
                        .or_else(|| {
                            server
                                .children()
                                .iter()
                                .take_while(|d| d.block.is_none())
                                .last()
                        });
                    match anchor {
                        Some(anchor) => edits.insert_after(anchor, &[line]),
                        None => edits.insert_first(server, &[line]),
                    }
                }
                (None, true) => {}
            }
        }
        Change::AddZone(name, rate) => {
            let (name, rate) = (name.trim(), rate.trim());
            check_zone_name(name)?;
            check_rate(rate)?;
            let http = directives
                .iter()
                .find(|d| d.name == "http" && d.block.is_some())
                .context("This is not the main configuration")?;
            ensure!(
                !http.find("limit_req_zone").any(|d| d
                    .args
                    .iter()
                    .any(
                        |a| a.strip_prefix("zone=").and_then(|z| z.split(':').next()) == Some(name)
                    )),
                "There is already a limit called {name}"
            );
            let line = format!("limit_req_zone $binary_remote_addr zone={name}:10m rate={rate};");
            let anchor = http.find("limit_req_zone").last().or_else(|| {
                http.children()
                    .iter()
                    .take_while(|d| d.block.is_none() && d.name != "include")
                    .last()
            });
            match anchor {
                Some(anchor) => edits.insert_after(anchor, &[line]),
                None => edits.insert_first(http, &[line]),
            }
        }
        Change::Limit(setting) => {
            let server = single()?;
            let existing = server.first("limit_req");
            ensure!(
                server.find("limit_req").count() <= 1
                    && existing.is_none_or(|d| limit(d).is_some()),
                "This site's rate limit is written in a way the form does not change; edit it in File"
            );
            let status = server.first("limit_req_status");
            match setting {
                Some((zone, burst)) => {
                    let (zone, burst) = (zone.trim(), burst.trim());
                    check_zone_name(zone)?;
                    ensure!(
                        burst.is_empty() || burst.parse::<u32>().is_ok_and(|n| n <= 100_000),
                        "Enter how many extra requests to allow, such as 20, or leave it empty"
                    );
                    let value = if burst.is_empty() {
                        format!("zone={zone}")
                    } else {
                        format!("zone={zone} burst={burst} nodelay")
                    };
                    match existing {
                        Some(d) => edits.replace_args(d, &value),
                        None => {
                            // Visitors over the limit get 429 Too Many Requests
                            // rather than the default 503.
                            let mut lines = vec![format!("limit_req {value};")];
                            if status.is_none() {
                                lines.push("limit_req_status 429;".to_owned());
                            }
                            let anchor = server
                                .children()
                                .iter()
                                .take_while(|d| d.block.is_none())
                                .last();
                            match anchor {
                                Some(anchor) => edits.insert_after(anchor, &lines),
                                None => edits.insert_first(server, &lines),
                            }
                        }
                    }
                }
                None => {
                    if let Some(d) = existing {
                        edits.remove(d);
                    }
                    if let Some(d) = status {
                        edits.remove(d);
                    }
                }
            }
        }
        Change::Acme(root) => {
            let plain: Vec<&Directive> = all
                .iter()
                .map(|p| get(p))
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .filter(|s| plain_http(s))
                .collect();
            ensure!(
                !plain.is_empty(),
                "Let's Encrypt checks domains over plain HTTP, which this site does not answer"
            );
            match root {
                Some(root) => {
                    let root = root.trim();
                    check_path(root, "The folder")?;
                    for server in plain {
                        let (_, unit) = deeper(&edits, server);
                        match (
                            config::acme_location(server),
                            server.find("location").next(),
                        ) {
                            (Some(l), _) => match l.first("root") {
                                Some(d) => edits.replace_args(d, root),
                                None => edits.insert_first(l, &[format!("root {root};")]),
                            },
                            // A redirect at the server level runs before any
                            // location; it moves into `location /`.
                            (None, None) if server.first("return").is_some() => {
                                let ret = server.first("return").expect("a return");
                                let target = ret.args.get(1).cloned().unwrap_or_default();
                                let code =
                                    ret.args.first().cloned().unwrap_or_else(|| "301".into());
                                let body: Vec<String> = redirect_body(&unit, &target, Some(root))
                                    .into_iter()
                                    .map(|l| l.replace("return 301 ", &format!("return {code} ")))
                                    .collect();
                                edits.replace_with(ret, &body);
                            }
                            (None, Some(first)) => {
                                let mut lines = acme_lines(&unit, root);
                                lines.push(String::new());
                                edits.insert_lines_before(first, &lines, false);
                            }
                            (None, None) => edits.insert_last(server, &acme_lines(&unit, root)),
                        }
                    }
                }
                None => {
                    for server in plain {
                        if let Some(l) = config::acme_location(server) {
                            edits.remove(l);
                        }
                    }
                }
            }
        }
        Change::Www(choice) => {
            let path = match content.as_slice() {
                [path] => path.clone(),
                _ => bail!("This file has several server blocks; edit it in File"),
            };
            let server = get(&path)?;
            let names_directive = server.first("server_name").context("Add a domain first")?;
            let existing: Vec<(&Directive, Www)> = all
                .iter()
                .filter(|p| **p != path)
                .filter_map(|p| get(p).ok())
                .filter_map(|s| www_redirect(s).map(|w| (s, w)))
                .collect();
            let mut names: Vec<String> = names_directive.args.clone();
            for (block, www) in &existing {
                edits.remove(block);
                if !names.contains(&www.from) {
                    names.push(www.from.clone());
                }
            }
            let base = names
                .iter()
                .find(|n| n.contains('.') && !n.contains(['*', '~', '$']) && !n.starts_with('.'))
                .map(|n| n.strip_prefix("www.").unwrap_or(n).to_owned())
                .context("The site needs a domain such as example.com")?;
            let www = format!("www.{base}");
            for name in [&base, &www] {
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
            if let Some(bare) = choice {
                let (from, to) = if *bare {
                    (www.clone(), base.clone())
                } else {
                    (base.clone(), www.clone())
                };
                names.retain(|n| *n != from);
                let (_, unit) = deeper(&edits, server);
                let mut lines = vec!["server {".to_owned()];
                for listen in server.find("listen") {
                    lines.push(format!("{unit}listen {};", args_text(text, listen)));
                }
                lines.push(format!("{unit}server_name {from};"));
                if server.find("listen").any(ssl_listen) {
                    for name in ["ssl_certificate", "ssl_certificate_key"] {
                        if let Some(d) = server.first(name) {
                            lines.push(format!("{unit}{name} {};", args_text(text, d)));
                        }
                    }
                }
                let acme = config::acme_location(server)
                    .and_then(|l| l.first("root"))
                    .map(|d| joined(Some(d)))
                    .filter(|_| plain_http(server));
                for line in redirect_body(
                    &unit,
                    &format!("$scheme://{to}$request_uri"),
                    acme.as_deref(),
                ) {
                    lines.push(format!("{unit}{line}"));
                }
                lines.push("}".to_owned());
                edits.insert_before(server, &lines);
            }
            edits.replace_args(names_directive, &names.join(" "));
        }
        Change::LocationKind(path, new, value) => {
            let l = location(path)?;
            let server = get(&path[..path.len() - 1])?;
            let current = kind(server, l);
            let matching = args_text(text, l);
            let body = location_body(*new, &matching, value)?;
            // What only made sense for the old purpose goes; other directives
            // stay as rows.
            let leaving = |d: &Directive| match current {
                Kind::Proxy { .. } => d.name.starts_with("proxy_"),
                Kind::Static { .. } => {
                    matches!(d.name.as_str(), "root" | "alias" | "try_files" | "expires")
                }
                Kind::Redirect { .. } | Kind::Respond { .. } => d.name == "return",
                Kind::Other => false,
            };
            for d in l.children().iter().filter(|d| leaving(d)) {
                edits.remove(d);
            }
            // Keep headers the location already sets for itself.
            let body: Vec<String> = body
                .into_iter()
                .filter(|line| {
                    !(line.starts_with("proxy_set_header")
                        && l.children().iter().any(|d| {
                            !leaving(d)
                                && d.name == "proxy_set_header"
                                && line.starts_with(&format!(
                                    "proxy_set_header {} ",
                                    d.args.first().map(String::as_str).unwrap_or_default()
                                ))
                        }))
                })
                .collect();
            edits.insert_first(l, &body);
        }
        Change::Expires(path, value) => {
            let value = value.trim();
            check_expires(value)?;
            let l = location(path)?;
            match (l.first("expires"), value.is_empty()) {
                (Some(d), true) => edits.remove(d),
                (Some(d), false) => edits.replace_args(d, value),
                (None, false) => {
                    let line = format!("expires {value};");
                    match l
                        .first("root")
                        .or_else(|| l.first("alias"))
                        .or_else(|| l.first("try_files"))
                    {
                        Some(anchor) => edits.insert_after(anchor, &[line]),
                        None => edits.insert_first(l, &[line]),
                    }
                }
                (None, true) => {}
            }
        }
        Change::AddRule(allow, address) => {
            let address = address.trim();
            check_address(address)?;
            let server = single()?;
            let line = format!("{} {address};", if *allow { "allow" } else { "deny" });
            let access: Vec<&Directive> = server
                .children()
                .iter()
                .filter(|d| matches!(d.name.as_str(), "allow" | "deny") && d.args.len() == 1)
                .collect();
            let final_deny = access
                .last()
                .filter(|d| d.name == "deny" && d.args[0] == "all");
            match (final_deny, access.last()) {
                // A new rule must come before `deny all`, or it never applies.
                (Some(deny), _) => edits.insert_lines_before(deny, &[line], false),
                (None, Some(last)) => edits.insert_after(last, &[line]),
                (None, None) => {
                    let anchor = server
                        .children()
                        .iter()
                        .take_while(|d| d.block.is_none())
                        .last();
                    match anchor {
                        Some(anchor) => edits.insert_after(anchor, &[line]),
                        None => edits.insert_first(server, &[line]),
                    }
                }
            }
        }
        Change::DenyOthers(on) => {
            let server = single()?;
            let access: Vec<&Directive> = server
                .children()
                .iter()
                .filter(|d| matches!(d.name.as_str(), "allow" | "deny") && d.args.len() == 1)
                .collect();
            let final_deny = access
                .last()
                .copied()
                .filter(|d| d.name == "deny" && d.args[0] == "all");
            match (on, final_deny) {
                (true, None) => {
                    ensure!(
                        access.iter().any(|d| d.name == "allow"),
                        "Allow an address first, or nobody can open the site"
                    );
                    edits.insert_after(
                        access.last().expect("an allow rule"),
                        &["deny all;".to_owned()],
                    );
                }
                (false, Some(deny)) => edits.remove(deny),
                _ => {}
            }
        }
        Change::Main(field, value) => {
            let value = value.trim();
            let http_index = directives
                .iter()
                .position(|d| d.name == "http" && d.block.is_some())
                .context("This is not the main configuration")?;
            let http = &directives[http_index];
            let (block, name): (Option<&Directive>, &str) = match field {
                MainField::WorkerProcesses => {
                    ensure!(
                        value.is_empty()
                            || value == "auto"
                            || value.parse::<u16>().is_ok_and(|n| (1..=1024).contains(&n)),
                        "Enter auto or a number of processes from 1 to 1024"
                    );
                    (None, "worker_processes")
                }
                MainField::WorkerConnections => {
                    ensure!(
                        value.is_empty()
                            || value
                                .parse::<u32>()
                                .is_ok_and(|n| (1..=1_048_576).contains(&n)),
                        "Enter a number of connections, such as 1024"
                    );
                    let events = directives
                        .iter()
                        .find(|d| d.name == "events" && d.block.is_some())
                        .context("The file has no events block; edit it in File")?;
                    (Some(events), "worker_connections")
                }
                MainField::Keepalive => {
                    config::check_timeout(value)?;
                    (Some(http), "keepalive_timeout")
                }
                MainField::Upload => {
                    config::check_size(value)?;
                    (Some(http), "client_max_body_size")
                }
            };
            let existing = match block {
                Some(b) => b.first(name),
                None => directives.iter().find(|d| d.name == name),
            };
            let line = format!("{name} {value};");
            match (existing, value.is_empty(), block) {
                (Some(d), true, _) => edits.remove(d),
                (Some(d), false, _) => edits.replace_args(d, value),
                (None, true, _) => {}
                (None, false, Some(b)) => {
                    let anchor = b.first("default_type").or_else(|| {
                        b.children()
                            .iter()
                            .take_while(|d| d.block.is_none() && d.name != "include")
                            .last()
                    });
                    match anchor {
                        Some(anchor) => edits.insert_after(anchor, &[line]),
                        None => edits.insert_first(b, &[line]),
                    }
                }
                (None, false, None) => match directives.iter().find(|d| d.name == "user") {
                    Some(user) => edits.insert_after(user, &[line]),
                    None => edits.insert_lines_before(&directives[0], &[line], false),
                },
            }
        }
        Change::ServerTokens(on) | Change::Gzip(on) => {
            let http = directives
                .iter()
                .find(|d| d.name == "http" && d.block.is_some())
                .context("This is not the main configuration")?;
            let name = if matches!(change, Change::Gzip(_)) {
                "gzip"
            } else {
                "server_tokens"
            };
            let value = if *on { "on" } else { "off" };
            let mut lines = Vec::new();
            match http.first(name) {
                Some(d) => edits.replace_args(d, value),
                None => lines.push(format!("{name} {value};")),
            }
            if name == "gzip" && *on && http.first("gzip_types").is_none() {
                lines.push(format!("gzip_types {GZIP_TYPES};"));
            }
            if !lines.is_empty() {
                let anchor = http
                    .first(name)
                    .or_else(|| http.first("default_type"))
                    .or_else(|| {
                        http.children()
                            .iter()
                            .take_while(|d| d.block.is_none() && d.name != "include")
                            .last()
                    });
                match anchor {
                    Some(anchor) => edits.insert_after(anchor, &lines),
                    None => edits.insert_first(http, &lines),
                }
            }
        }
    }
    let out = edits.finish()?;
    parse(&out).context("The change would make the file unreadable")?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHOP: &str = "# Shop
server {
    listen 80;
    listen [::]:80;
    server_name shop.example.com;
    return 301 https://$host$request_uri;
}

server {
    listen 443 ssl;
    listen [::]:443 ssl;
    http2 on;
    server_name shop.example.com;

    ssl_certificate     /etc/letsencrypt/live/shop.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/shop.example.com/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:8080;  # the app
        proxy_set_header Host $host;
        proxy_read_timeout 30s;
    }

    location ~* \\.(png|jpg)$ {
        expires 7d;
    }
}
";

    fn change(text: &str, change: Change) -> String {
        apply(text, &change).unwrap_or_else(|e| panic!("{change:?}: {e:#}"))
    }

    #[test]
    fn reads_a_site_in_the_terms_of_the_form() {
        let site = read(SHOP).unwrap();
        assert_eq!(site.names.as_deref(), Some("shop.example.com"));
        assert_eq!(site.upload.as_deref(), Some(""));
        assert_eq!(site.server, Some(vec![1]));
        assert_eq!(site.ports, [80, 443]);
        assert_eq!(
            site.https,
            Some(Https {
                certificate: "/etc/letsencrypt/live/shop.example.com/fullchain.pem".into(),
                key: "/etc/letsencrypt/live/shop.example.com/privkey.pem".into(),
                http2: true,
                hsts: false,
                force: true,
            })
        );
        assert_eq!(site.auth, None);
        assert_eq!(site.locations.len(), 2);
        let root = &site.locations[0];
        assert_eq!(root.matching, "/");
        assert_eq!(
            root.kind,
            Kind::Proxy {
                target: "http://127.0.0.1:8080".into(),
                timeout: "30s".into(),
                websocket: false,
                forwarded: false
            }
        );
        let names: Vec<_> = root
            .rows
            .iter()
            .map(|r| (r.name.as_str(), r.args.as_str()))
            .collect();
        assert_eq!(names, [("proxy_set_header", "Host $host")]);
        let images = &site.locations[1];
        assert_eq!(images.matching, "~* \\.(png|jpg)$");
        assert_eq!(images.kind, Kind::Other);
        assert_eq!(images.rows[0].name, "expires");
        assert!(site.rows.is_empty(), "{:?}", site.rows);

        let mixed = read("server { server_name a.com; location / { proxy_pass http://a; } }\nserver { server_name b.com; root /srv/b; }").unwrap();
        assert_eq!(mixed.names, None);
        assert_eq!(mixed.server, None);
        assert!(mixed.locations.is_empty());
        assert!(
            apply(
                "server { server_name a.com; }\nserver { server_name b.com; }",
                &Change::AddLocation("/x".into(), NewKind::Respond, "hi".into())
            )
            .is_err()
        );
    }

    #[test]
    fn changes_proxy_settings_in_place() {
        let path = read(SHOP).unwrap().locations[0].path.clone();
        let mut text = change(SHOP, Change::Timeout(path.clone(), "60s".into()));
        text = change(&text, Change::Websocket(path.clone(), true));
        text = change(&text, Change::Forwarded(path.clone(), true));
        text = change(
            &text,
            Change::Proxy(path.clone(), "http://127.0.0.1:9000".into()),
        );
        assert_eq!(
            text,
            SHOP.replace(
                "proxy_pass http://127.0.0.1:8080;  # the app",
                "proxy_pass http://127.0.0.1:9000;  # the app\n        proxy_http_version 1.1;\n        proxy_set_header Upgrade $http_upgrade;\n        proxy_set_header Connection \"upgrade\";"
            )
            .replace(
                "proxy_set_header Host $host;",
                "proxy_set_header Host $host;\n        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;"
            )
            .replace("proxy_read_timeout 30s;", "proxy_read_timeout 60s;")
        );
        let back = change(&text, Change::Websocket(path.clone(), false));
        let back = change(&back, Change::Forwarded(path.clone(), false));
        let back = change(&back, Change::Timeout(path.clone(), String::new()));
        assert!(
            !back.contains("Upgrade")
                && !back.contains("X-Forwarded-For")
                && !back.contains("proxy_read_timeout")
        );
        for bad in [
            Change::Proxy(path.clone(), "127.0.0.1:8080".into()),
            Change::Proxy(path.clone(), "http://a b".into()),
            Change::Timeout(path.clone(), "soon".into()),
            Change::Upload("50 MB".into()),
            Change::Names("a.com; b".into()),
            Change::Proxy(vec![9, 9], "http://a".into()),
        ] {
            assert!(apply(SHOP, &bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn adds_and_removes_locations() {
        let text = change(
            SHOP,
            Change::AddLocation(
                "/api/".into(),
                NewKind::Proxy,
                "http://127.0.0.1:3000".into(),
            ),
        );
        assert!(
            text.contains("        expires 7d;\n    }\n\n    location /api/ {\n        proxy_pass http://127.0.0.1:3000;\n        proxy_http_version 1.1;\n        proxy_set_header Host $host;"),
            "{text}"
        );
        let site = read(&text).unwrap();
        assert_eq!(site.locations.len(), 3);
        assert_eq!(site.locations[2].matching, "/api/");
        assert!(
            matches!(&site.locations[2].kind, Kind::Proxy { target, forwarded: true, .. } if target == "http://127.0.0.1:3000")
        );
        assert!(
            apply(
                &text,
                &Change::AddLocation("/api/".into(), NewKind::Respond, "x".into())
            )
            .is_err()
        );
        assert!(
            apply(
                &text,
                &Change::AddLocation("/x {".into(), NewKind::Respond, "x".into())
            )
            .is_err()
        );

        let docs = change(
            &text,
            Change::AddLocation("/docs/".into(), NewKind::Static, "/srv/docs".into()),
        );
        assert!(
            docs.contains("location /docs/ {\n        alias /srv/docs/;\n    }"),
            "{docs}"
        );
        let health = change(
            &docs,
            Change::AddLocation("= /health".into(), NewKind::Respond, "ok \"fine\"".into()),
        );
        assert!(
            health.contains("return 200 \"ok \\\"fine\\\"\";"),
            "{health}"
        );
        let site = read(&health).unwrap();
        let last = site.locations.last().unwrap();
        assert_eq!(last.matching, "= /health");
        assert_eq!(
            last.kind,
            Kind::Respond {
                code: "200".into(),
                text: "ok \"fine\"".into()
            }
        );

        let moved = change(
            &health,
            Change::Matching(last.path.clone(), "= /healthz".into()),
        );
        assert!(moved.contains("location = /healthz {"));
        let removed = change(
            &moved,
            Change::RemoveLocation(read(&moved).unwrap().locations[1].path.clone()),
        );
        assert!(!removed.contains("expires") && !removed.contains("png"));
        assert!(
            removed.contains("    }\n\n    location /api/ {"),
            "{removed}"
        );
    }

    #[test]
    fn edits_other_directives_as_rows() {
        let site = read(SHOP).unwrap();
        let host = site.locations[0].rows[0].path.clone();
        let text = change(
            SHOP,
            Change::RowArgs(host.clone(), "Host $http_host".into()),
        );
        assert!(text.contains("proxy_set_header Host $http_host;"));
        for bad in ["Host $host; rm", "Host {", "\"open", "a # b"] {
            assert!(
                apply(SHOP, &Change::RowArgs(host.clone(), bad.into())).is_err(),
                "{bad}"
            );
        }
        let added = change(
            SHOP,
            Change::AddRow(
                site.locations[1].path.clone(),
                "add_header".into(),
                "Cache-Control public".into(),
            ),
        );
        assert!(
            added.contains("        expires 7d;\n        add_header Cache-Control public;\n    }"),
            "{added}"
        );
        let server_wide = change(
            SHOP,
            Change::AddRow(vec![], "client_body_timeout".into(), "30s".into()),
        );
        assert!(
            server_wide.contains("ssl_certificate_key /etc/letsencrypt/live/shop.example.com/privkey.pem;\n    client_body_timeout 30s;"),
            "{server_wide}"
        );
        assert_eq!(
            read(&server_wide).unwrap().rows[0].name,
            "client_body_timeout"
        );
        assert!(apply(SHOP, &Change::AddRow(vec![], "Bad-Name".into(), "x".into())).is_err());
        let removed = change(SHOP, Change::RemoveRow(host));
        assert!(!removed.contains("proxy_set_header"));
    }

    #[test]
    fn turns_https_options_on_and_off() {
        let plain = "server {\n    listen 80;\n    listen [::]:80;\n    server_name a.example.com;\n    root /srv/a;\n}\n";
        let site = read(plain).unwrap();
        assert_eq!(site.https, None);
        assert!(matches!(site.locations.as_slice(), []));
        assert_eq!(
            site.rows
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            ["root"]
        );
        assert!(apply(plain, &Change::Hsts(true)).is_err());
        let https = change(
            plain,
            Change::EnableHttps("/etc/ssl/a.pem".into(), "/etc/ssl/a.key".into()),
        );
        assert_eq!(
            https,
            "server {\n    listen 80;\n    listen [::]:80;\n    listen 443 ssl;\n    listen [::]:443 ssl;\n    server_name a.example.com;\n    ssl_certificate /etc/ssl/a.pem;\n    ssl_certificate_key /etc/ssl/a.key;\n    root /srv/a;\n}\n"
        );
        let forced = change(&https, Change::ForceHttps(true));
        assert_eq!(
            forced,
            "server {\n    listen 80;\n    listen [::]:80;\n    server_name a.example.com;\n    return 301 https://$host$request_uri;\n}\n\nserver {\n    listen 443 ssl;\n    listen [::]:443 ssl;\n    server_name a.example.com;\n    ssl_certificate /etc/ssl/a.pem;\n    ssl_certificate_key /etc/ssl/a.key;\n    root /srv/a;\n}\n"
        );
        let site = read(&forced).unwrap();
        assert_eq!(site.server, Some(vec![1]));
        assert!(site.https.as_ref().unwrap().force);
        assert!(apply(&forced, &Change::ForceHttps(true)).is_err());
        let unforced = change(&forced, Change::ForceHttps(false));
        assert!(!read(&unforced).unwrap().https.unwrap().force);
        assert!(unforced.starts_with("server {\n    listen 443 ssl;\n    listen [::]:443 ssl;\n    listen 80;\n    listen [::]:80;"), "{unforced}");

        let modern = change(&https, Change::Http2(true, true));
        assert!(modern.contains("listen [::]:443 ssl;\n    http2 on;"));
        assert!(read(&modern).unwrap().https.unwrap().http2);
        let old = change(&https, Change::Http2(true, false));
        assert!(
            old.contains("listen 443 ssl http2;") && old.contains("listen [::]:443 ssl http2;")
        );
        assert!(!change(&old, Change::Http2(false, false)).contains("http2"));
        assert!(!change(&modern, Change::Http2(false, true)).contains("http2"));

        let strict = change(&https, Change::Hsts(true));
        assert!(strict.contains("ssl_certificate_key /etc/ssl/a.key;\n    add_header Strict-Transport-Security \"max-age=31536000\" always;"));
        assert!(read(&strict).unwrap().https.unwrap().hsts);
        assert_eq!(change(&strict, Change::Hsts(false)), https);
        let moved = change(&https, Change::Certificate("/etc/ssl/b.pem".into()));
        assert!(moved.contains("ssl_certificate /etc/ssl/b.pem;"));
        assert!(apply(&https, &Change::Key("relative.key".into())).is_err());
    }

    #[test]
    fn static_sites_redirects_and_logins() {
        let spa = "server {\n\tserver_name a.com;\n\tlocation / {\n\t\troot /srv/a;\n\t}\n}\n";
        let path = read(spa).unwrap().locations[0].path.clone();
        let on = change(spa, Change::Spa(path.clone(), true));
        assert_eq!(
            on,
            "server {\n\tserver_name a.com;\n\tlocation / {\n\t\troot /srv/a;\n\t\ttry_files $uri $uri/ /index.html;\n\t}\n}\n"
        );
        assert!(matches!(
            read(&on).unwrap().locations[0].kind,
            Kind::Static {
                spa: true,
                inherited: false,
                ..
            }
        ));
        assert!(read(&on).unwrap().locations[0].rows.is_empty());
        let off = change(&on, Change::Spa(path.clone(), false));
        assert!(off.contains("try_files $uri $uri/ =404;"));
        let moved = change(spa, Change::Folder(path.clone(), "/srv/b".into()));
        assert!(moved.contains("root /srv/b;"));

        let shared = "server {\n    server_name a.com;\n    root /srv/a;\n    location / {\n        try_files $uri $uri/ =404;\n    }\n}\n";
        let site = read(shared).unwrap();
        assert!(
            matches!(&site.locations[0].kind, Kind::Static { folder, inherited: true, .. } if folder == "/srv/a")
        );
        assert!(
            site.rows.is_empty(),
            "the shared root is the location's folder"
        );
        let moved = change(
            shared,
            Change::Folder(site.locations[0].path.clone(), "/srv/b".into()),
        );
        assert!(moved.contains("    root /srv/b;"));

        let old = "server { server_name old.com; location / { return 301 https://new.com$request_uri; } }";
        let path = read(old).unwrap().locations[0].path.clone();
        assert_eq!(
            read(old).unwrap().locations[0].kind,
            Kind::Redirect {
                code: "301".into(),
                target: "https://new.com$request_uri".into()
            }
        );
        assert!(
            change(
                old,
                Change::Redirect(
                    path.clone(),
                    "308".into(),
                    "https://new.com$request_uri".into()
                )
            )
            .contains("return 308 https://new.com$request_uri;")
        );
        assert!(
            apply(
                old,
                &Change::Redirect(path.clone(), "200".into(), "https://new.com".into())
            )
            .is_err()
        );
        assert!(apply(old, &Change::Redirect(path, "301".into(), "new.com".into())).is_err());

        let login = change(
            shared,
            Change::Auth(Some(("Staff only".into(), "/etc/nginx/.htpasswd".into()))),
        );
        assert!(login.contains("    root /srv/a;\n    auth_basic \"Staff only\";\n    auth_basic_user_file /etc/nginx/.htpasswd;\n    location / {"), "{login}");
        assert_eq!(
            read(&login).unwrap().auth,
            Some(Auth {
                realm: "Staff only".into(),
                file: "/etc/nginx/.htpasswd".into()
            })
        );
        assert_eq!(change(&login, Change::Auth(None)), shared);
        assert!(apply(shared, &Change::Auth(Some(("x".into(), "htpasswd".into())))).is_err());
    }

    #[test]
    fn changes_what_a_location_does() {
        let path = read(SHOP).unwrap().locations[0].path.clone();
        let folder = change(
            SHOP,
            Change::LocationKind(path.clone(), NewKind::Static, "/srv/shop".into()),
        );
        assert!(
            folder.contains("    location / {\n        root /srv/shop;\n    }"),
            "{folder}"
        );
        assert!(
            matches!(&read(&folder).unwrap().locations[0].kind, Kind::Static { folder, .. } if folder == "/srv/shop")
        );
        let back = change(
            &folder,
            Change::LocationKind(path.clone(), NewKind::Proxy, "http://127.0.0.1:9000".into()),
        );
        let site = read(&back).unwrap();
        assert!(
            matches!(&site.locations[0].kind, Kind::Proxy { target, forwarded: true, .. } if target == "http://127.0.0.1:9000")
        );
        assert!(!back.contains("root /srv/shop"));
        let text = change(
            SHOP,
            Change::LocationKind(path.clone(), NewKind::Respond, "maintenance".into()),
        );
        assert!(
            text.contains("location / {\n        return 200 \"maintenance\";\n    }"),
            "{text}"
        );
        // A header the location already sets is not added twice.
        let other = "server { server_name a.com; location / { add_header X-Kept yes; proxy_set_header Host $http_host; root /srv; } }";
        let p = read(other).unwrap().locations[0].path.clone();
        let proxied = change(
            other,
            Change::LocationKind(p, NewKind::Proxy, "http://a".into()),
        );
        assert_eq!(
            proxied.matches("proxy_set_header Host").count(),
            1,
            "{proxied}"
        );
        assert!(proxied.contains("add_header X-Kept yes;"));

        let images = read(SHOP).unwrap().locations[1].path.clone();
        let cached = change(
            SHOP,
            Change::LocationKind(images, NewKind::Static, "/srv/images".into()),
        );
        let site = read(&cached).unwrap();
        let p = site.locations[1].path.clone();
        assert!(matches!(&site.locations[1].kind, Kind::Static { expires, .. } if expires == "7d"));
        let longer = change(&cached, Change::Expires(p.clone(), "30d".into()));
        assert!(longer.contains("expires 30d;"));
        assert!(!change(&cached, Change::Expires(p.clone(), String::new())).contains("expires"));
        assert!(change(&cached, Change::Expires(p.clone(), "max".into())).contains("expires max;"));
        assert!(apply(&cached, &Change::Expires(p, "a week".into())).is_err());
    }

    #[test]
    fn keeps_ip_rules_in_order() {
        let plain = "server {\n    listen 80;\n    server_name a.com;\n    location / {\n        root /srv;\n    }\n}\n";
        assert!(
            apply(plain, &Change::DenyOthers(true)).is_err(),
            "nobody would get in"
        );
        let one = change(plain, Change::AddRule(true, "10.0.0.0/8".into()));
        assert!(
            one.contains("    server_name a.com;\n    allow 10.0.0.0/8;\n    location"),
            "{one}"
        );
        let closed = change(&one, Change::DenyOthers(true));
        assert!(closed.contains("    allow 10.0.0.0/8;\n    deny all;\n"));
        let more = change(&closed, Change::AddRule(false, "10.0.0.5".into()));
        assert!(
            more.contains("    allow 10.0.0.0/8;\n    deny 10.0.0.5;\n    deny all;\n"),
            "{more}"
        );
        let site = read(&more).unwrap();
        assert!(site.deny_others);
        let rules: Vec<_> = site
            .rules
            .iter()
            .map(|r| (r.allow, r.address.as_str()))
            .collect();
        assert_eq!(rules, [(true, "10.0.0.0/8"), (false, "10.0.0.5")]);
        assert!(site.rows.is_empty(), "{:?}", site.rows);
        let fewer = change(&more, Change::RemoveRow(site.rules[1].path.clone()));
        assert!(!fewer.contains("deny 10.0.0.5"));
        assert!(!change(&fewer, Change::DenyOthers(false)).contains("deny all"));
        for bad in [
            "10.0.0.0/33",
            "example.com",
            "10.0.0.1; deny all",
            "::1/129",
        ] {
            assert!(
                apply(plain, &Change::AddRule(true, bad.into())).is_err(),
                "{bad}"
            );
        }
        assert!(apply(plain, &Change::AddRule(true, "2001:db8::/32".into())).is_ok());
    }

    #[test]
    fn edits_the_main_configuration() {
        let main = "user www-data;\nworker_processes auto;\npid /run/nginx.pid;\n\nevents {\n\tworker_connections 768;\n}\n\nhttp {\n\tsendfile on;\n\tinclude /etc/nginx/mime.types;\n\tdefault_type application/octet-stream;\n\tkeepalive_timeout 65;\n\t# gzip on;\n\tinclude /etc/nginx/conf.d/*.conf;\n}\n";
        assert_eq!(read_main("server { listen 80; }").unwrap(), None);
        let m = read_main(main).unwrap().unwrap();
        assert_eq!(
            (
                m.worker_processes.as_str(),
                m.worker_connections.as_str(),
                m.keepalive.as_str(),
                m.upload.as_str()
            ),
            ("auto", "768", "65", "")
        );
        assert!(m.server_tokens && !m.gzip);
        let names: Vec<_> = m.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["sendfile", "include", "default_type", "include"]);
        let text = change(
            main,
            Change::Main(MainField::WorkerConnections, "4096".into()),
        );
        assert!(text.contains("\tworker_connections 4096;"));
        let text = change(&text, Change::Main(MainField::Upload, "100m".into()));
        assert!(
            text.contains(
                "\tdefault_type application/octet-stream;\n\tclient_max_body_size 100m;\n"
            ),
            "{text}"
        );
        let text = change(&text, Change::ServerTokens(false));
        let text = change(&text, Change::Gzip(true));
        assert!(
            text.contains("\tserver_tokens off;")
                && text.contains("\tgzip on;\n\tgzip_types text/plain"),
            "{text}"
        );
        let m = read_main(&text).unwrap().unwrap();
        assert!(!m.server_tokens && m.gzip && m.upload == "100m");
        let off = change(&text, Change::Gzip(false));
        assert!(off.contains("\tgzip off;"));
        let added = change(
            &text,
            Change::AddRow(m.http.clone(), "client_body_timeout".into(), "30s".into()),
        );
        assert!(
            added.contains("\tinclude /etc/nginx/conf.d/*.conf;\n\tclient_body_timeout 30s;\n}"),
            "{added}"
        );
        let workers = change(main, Change::Main(MainField::WorkerProcesses, "4".into()));
        assert!(workers.contains("worker_processes 4;"));
        let without = change(
            main,
            Change::Main(MainField::WorkerProcesses, String::new()),
        );
        let restored = change(
            &without,
            Change::Main(MainField::WorkerProcesses, "2".into()),
        );
        assert!(
            restored.starts_with("user www-data;\nworker_processes 2;\n"),
            "{restored}"
        );
        assert!(
            apply(
                main,
                &Change::Main(MainField::WorkerProcesses, "lots".into())
            )
            .is_err()
        );
        assert!(apply(main, &Change::Main(MainField::Keepalive, "1 minute".into())).is_err());
        assert!(apply("server { listen 80; }", &Change::Gzip(true)).is_err());
    }

    #[test]
    fn security_headers_and_logs() {
        let plain = "server {\n    listen 80;\n    server_name a.com;\n    location / {\n        root /srv;\n    }\n    location /api/ {\n        add_header Cache-Control no-store;\n        proxy_pass http://127.0.0.1:3000;\n    }\n}\n";
        let site = read(plain).unwrap();
        assert!(site.headers.is_empty());
        assert_eq!(site.own_headers, ["/api/"]);
        let mut text = plain.to_owned();
        for h in Header::ALL {
            text = change(&text, Change::Header(h, true));
        }
        assert!(text.contains("    server_name a.com;\n    add_header X-Frame-Options \"SAMEORIGIN\" always;\n    add_header X-Content-Type-Options \"nosniff\" always;\n    add_header Referrer-Policy \"strict-origin-when-cross-origin\" always;\n"), "{text}");
        let site = read(&text).unwrap();
        assert_eq!(site.headers, Header::ALL);
        assert!(site.rows.is_empty(), "{:?}", site.rows);
        assert!(!change(&text, Change::Header(Header::Frames, false)).contains("X-Frame-Options"));

        let logged = change(
            plain,
            Change::AccessLog("/var/log/nginx/a.log combined".into()),
        );
        assert!(
            logged.contains(
                "    server_name a.com;\n    access_log /var/log/nginx/a.log combined;\n"
            ),
            "{logged}"
        );
        let logged = change(
            &logged,
            Change::ErrorLog("/var/log/nginx/a.error.log warn".into()),
        );
        assert!(logged.contains("    access_log /var/log/nginx/a.log combined;\n    error_log /var/log/nginx/a.error.log warn;\n"));
        let site = read(&logged).unwrap();
        assert_eq!(
            (site.access_log.as_str(), site.error_log.as_str()),
            (
                "/var/log/nginx/a.log combined",
                "/var/log/nginx/a.error.log warn"
            )
        );
        assert!(change(&logged, Change::AccessLog("off".into())).contains("access_log off;"));
        assert!(!change(&logged, Change::AccessLog(String::new())).contains("access_log"));
        for bad in ["a.log", "/x; y", "/x {"] {
            assert!(
                apply(plain, &Change::AccessLog(bad.into())).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn sends_one_www_name_to_the_other() {
        let site = "server {\n    listen 80;\n    server_name example.com www.example.com;  # shop\n    root /srv;\n}\n";
        assert_eq!(read(site).unwrap().www_base.as_deref(), Some("example.com"));
        let bare = change(site, Change::Www(Some(true)));
        assert_eq!(
            bare,
            "server {\n    listen 80;\n    server_name www.example.com;\n    return 301 $scheme://example.com$request_uri;\n}\n\nserver {\n    listen 80;\n    server_name example.com;  # shop\n    root /srv;\n}\n"
        );
        let read_back = read(&bare).unwrap();
        assert_eq!(read_back.server, Some(vec![1]));
        assert_eq!(read_back.names.as_deref(), Some("example.com"));
        assert_eq!(
            config::summary(&parse(&bare).unwrap()).names,
            ["example.com", "www.example.com"]
        );
        let renamed = change(&bare, Change::Names("example.com shop.example.com".into()));
        assert!(
            renamed.contains("server_name www.example.com;\n    return 301"),
            "{renamed}"
        );
        assert!(
            renamed.contains("server_name example.com shop.example.com;  # shop"),
            "{renamed}"
        );
        assert_eq!(
            read_back.www,
            Some(Www {
                from: "www.example.com".into(),
                to: "example.com".into()
            })
        );
        assert!(read_back.https.is_none());
        let www = change(&bare, Change::Www(Some(false)));
        assert!(
            www.contains(
                "server_name example.com;\n    return 301 $scheme://www.example.com$request_uri;"
            ),
            "{www}"
        );
        assert!(
            www.contains("server_name www.example.com;  # shop"),
            "{www}"
        );
        let both = change(&www, Change::Www(None));
        assert_eq!(
            both,
            "server {\n    listen 80;\n    server_name www.example.com example.com;  # shop\n    root /srv;\n}\n"
        );

        // An HTTPS site: the redirect needs the certificate too, and is not
        // mistaken for sending HTTP to HTTPS.
        let secure = "server {\n    listen 443 ssl;\n    server_name example.com;\n    ssl_certificate /c.pem;\n    ssl_certificate_key /c.key;\n    root /srv;\n}\n";
        let paired = change(secure, Change::Www(Some(true)));
        assert!(paired.contains("server {\n    listen 443 ssl;\n    server_name www.example.com;\n    ssl_certificate /c.pem;\n    ssl_certificate_key /c.key;\n    return 301 $scheme://example.com$request_uri;\n}"), "{paired}");
        let site = read(&paired).unwrap();
        assert!(!site.https.unwrap().force);
        assert_eq!(site.www.unwrap().from, "www.example.com");
        assert!(
            apply(
                "server { server_name _; root /srv; }",
                &Change::Www(Some(true))
            )
            .is_err()
        );
    }

    #[test]
    fn limits_request_rates() {
        let main = "events {}\nhttp {\n    include mime.types;\n    limit_req_zone $binary_remote_addr$uri zone=custom:1m rate=1r/s;\n    include /etc/nginx/conf.d/*.conf;\n}\n";
        let m = read_main(main).unwrap().unwrap();
        assert!(
            m.zones.is_empty(),
            "a zone the form did not write stays a row"
        );
        assert!(m.rows.iter().any(|r| r.name == "limit_req_zone"));
        let text = change(main, Change::AddZone("visitors".into(), "10r/s".into()));
        assert!(
            text.contains(
                "rate=1r/s;\n    limit_req_zone $binary_remote_addr zone=visitors:10m rate=10r/s;\n"
            ),
            "{text}"
        );
        let m = read_main(&text).unwrap().unwrap();
        assert_eq!(
            m.zones
                .iter()
                .map(|z| (z.name.as_str(), z.rate.as_str()))
                .collect::<Vec<_>>(),
            [("visitors", "10r/s")]
        );
        assert!(apply(&text, &Change::AddZone("visitors".into(), "5r/s".into())).is_err());
        for (name, rate) in [
            ("bad name", "10r/s"),
            ("x", "10/s"),
            ("x", "0r/s"),
            ("x", "fast"),
        ] {
            assert!(
                apply(main, &Change::AddZone(name.into(), rate.into())).is_err(),
                "{name} {rate}"
            );
        }
        assert!(
            !change(&text, Change::RemoveRow(m.zones[0].path.clone())).contains("zone=visitors")
        );

        let site = "server {\n    listen 80;\n    server_name a.com;\n    location / {\n        root /srv;\n    }\n}\n";
        let limited = change(site, Change::Limit(Some(("visitors".into(), "20".into()))));
        assert!(limited.contains("    server_name a.com;\n    limit_req zone=visitors burst=20 nodelay;\n    limit_req_status 429;\n"), "{limited}");
        let s = read(&limited).unwrap();
        assert_eq!(
            s.limit,
            Some(Limit {
                zone: "visitors".into(),
                burst: "20".into()
            })
        );
        assert!(s.rows.is_empty(), "{:?}", s.rows);
        let plain = change(
            &limited,
            Change::Limit(Some(("visitors".into(), String::new()))),
        );
        assert!(plain.contains("limit_req zone=visitors;"));
        assert_eq!(change(&limited, Change::Limit(None)), site);
        assert!(
            apply(
                site,
                &Change::Limit(Some(("visitors".into(), "lots".into())))
            )
            .is_err()
        );
        let custom = "server { server_name a.com; limit_req zone=x delay=5; }";
        assert!(read(custom).unwrap().limit.is_none());
        assert!(apply(custom, &Change::Limit(None)).is_err());
    }

    #[test]
    fn serves_lets_encrypt_challenges() {
        // A plain site gets the location in its own block.
        let plain = "server {\n    listen 80;\n    server_name a.example.com www.a.example.com;\n    location / {\n        proxy_pass http://127.0.0.1:3000;\n    }\n}\n";
        let site = read(plain).unwrap();
        assert!(site.plain_http && site.acme.is_none());
        assert_eq!(
            site.certificate_names,
            ["a.example.com", "www.a.example.com"]
        );
        let ready = change(plain, Change::Acme(Some(ACME_ROOT.into())));
        assert!(
            ready.contains("    server_name a.example.com www.a.example.com;\n    location ^~ /.well-known/acme-challenge/ {\n        root /var/www/letsencrypt;\n        default_type text/plain;\n    }\n\n    location / {"),
            "{ready}"
        );
        let site = read(&ready).unwrap();
        assert_eq!(site.acme.as_deref(), Some(ACME_ROOT));
        assert_eq!(
            site.locations.len(),
            1,
            "the challenge location is not listed"
        );
        assert_eq!(
            change(&ready, Change::Acme(None)),
            plain
                .replace("    location / {", "\n    location / {")
                .replacen("\n\n    location", "\n    location", 1)
        );

        // A site that sends plain HTTP to HTTPS: the redirect moves into
        // `location /` next to the challenge, and is still a redirect.
        let forced = "server {\n    listen 80;\n    server_name a.example.com;\n    return 301 https://$host$request_uri;\n}\n\nserver {\n    listen 443 ssl;\n    server_name a.example.com;\n    ssl_certificate /c.pem;\n    ssl_certificate_key /c.key;\n    root /srv;\n}\n";
        let text = change(forced, Change::Acme(Some(ACME_ROOT.into())));
        assert!(
            text.starts_with("server {\n    listen 80;\n    server_name a.example.com;\n    location ^~ /.well-known/acme-challenge/ {\n        root /var/www/letsencrypt;\n        default_type text/plain;\n    }\n    location / {\n        return 301 https://$host$request_uri;\n    }\n}\n"),
            "{text}"
        );
        let site = read(&text).unwrap();
        assert_eq!(
            site.server,
            Some(vec![1]),
            "the redirect block still only redirects"
        );
        assert!(site.https.as_ref().unwrap().force);
        assert_eq!(site.acme.as_deref(), Some(ACME_ROOT));
        // Turning the redirect off and on again keeps the challenge.
        let off = change(&text, Change::ForceHttps(false));
        assert!(
            read(&off).unwrap().acme.is_none(),
            "the HTTPS block now answers plain HTTP without it"
        );
        let ready = change(&off, Change::Acme(Some(ACME_ROOT.into())));
        let again = change(&ready, Change::ForceHttps(true));
        assert!(
            again
                .contains("    location / {\n        return 301 https://$host$request_uri;\n    }"),
            "{again}"
        );
        assert_eq!(read(&again).unwrap().acme.as_deref(), Some(ACME_ROOT));

        // A www redirect keeps the challenge too, and its name is covered.
        let paired = change(&ready, Change::Www(Some(true)));
        let site = read(&paired).unwrap();
        assert_eq!(
            site.certificate_names,
            ["a.example.com", "www.a.example.com"]
        );
        assert_eq!(site.acme.as_deref(), Some(ACME_ROOT));

        let secure_only = "server { listen 443 ssl; server_name a.example.com; ssl_certificate /c; ssl_certificate_key /k; root /srv; }";
        assert!(!read(secure_only).unwrap().plain_http);
        assert!(apply(secure_only, &Change::Acme(Some(ACME_ROOT.into()))).is_err());
    }

    /// nginx.conf with every site in its own `http` block, the way many
    /// Compose setups keep it.
    const SHARED: &str = "events {}
http {
    client_max_body_size 100M;
    server {
        listen 80;
        listen 443 ssl;
        server_name a.example.com;
        ssl_certificate /c/a.pem;
        ssl_certificate_key /c/a.key;
        if ($scheme = http) {
            return 301 https://$host$request_uri;
        }
        location ^~ /.well-known/acme-challenge/ {
            root /c/acme;
        }
        location / {
            proxy_pass http://front:80;
        }
    }
    limit_req_zone $binary_remote_addr zone=b:10m rate=30r/s;
    server {
        listen 80;
        server_name b.example.com;
        return 301 https://$host$request_uri;
    }
    server {
        listen 443 ssl;
        server_name b.example.com;
        ssl_certificate /c/b.pem;
        ssl_certificate_key /c/b.key;
        client_max_body_size 64k;
        location ^~ /.well-known/acme-challenge/ {
            root /c/acme;
        }
        location / {
            limit_req zone=b burst=100 nodelay;
            set $up b-app:8080;
            proxy_pass http://$up;
        }
    }
    server {
        listen 80;
        server_name www.c.example.com;
        return 301 $scheme://c.example.com$request_uri;
    }
    server {
        listen 80;
        server_name c.example.com;
        root /srv/c;
    }
}
";

    #[test]
    fn a_file_with_several_sites_edits_each_on_its_own() {
        let directives = parse(SHARED).unwrap();
        assert_eq!(
            site_keys(&directives),
            ["a.example.com", "b.example.com", "c.example.com"]
        );
        // Without a scope the sites disagree, so the form has no site.
        assert!(read(SHARED).unwrap().server.is_none());

        let a = read_in(SHARED, Some("a.example.com")).unwrap();
        assert_eq!(a.names.as_deref(), Some("a.example.com"));
        let https = a.https.as_ref().unwrap();
        assert!(https.force, "the if block sends plain HTTP to HTTPS");
        assert_eq!(https.certificate, "/c/a.pem");
        assert_eq!(a.acme.as_deref(), Some("/c/acme"));
        assert!(!a.rows.iter().any(|r| r.name == "if"), "{:?}", a.rows);
        assert_eq!(a.locations.len(), 1);

        let b = read_in(SHARED, Some("b.example.com")).unwrap();
        assert!(b.https.as_ref().unwrap().force);
        assert_eq!(b.upload.as_deref(), Some("64k"));
        // Let's Encrypt follows the redirect to the HTTPS block's challenge.
        assert_eq!(b.acme.as_deref(), Some("/c/acme"));
        assert!(
            matches!(&b.locations[0].kind, Kind::Proxy { target, .. } if target == "http://$up")
        );
        let c = read_in(SHARED, Some("c.example.com")).unwrap();
        assert_eq!(
            c.www.as_ref().map(|w| w.from.as_str()),
            Some("www.c.example.com")
        );

        // A change reaches only its own site.
        let changed =
            apply_in(SHARED, Some("a.example.com"), &Change::Upload("8m".into())).unwrap();
        assert_eq!(
            read_in(&changed, Some("a.example.com"))
                .unwrap()
                .upload
                .as_deref(),
            Some("8m")
        );
        assert_eq!(
            read_in(&changed, Some("b.example.com"))
                .unwrap()
                .upload
                .as_deref(),
            Some("64k")
        );
        assert_eq!(
            read_in(&changed, Some("c.example.com"))
                .unwrap()
                .upload
                .as_deref(),
            Some("")
        );

        // Turning off the inline redirect removes only the if block.
        let plain = apply_in(SHARED, Some("a.example.com"), &Change::ForceHttps(false)).unwrap();
        assert!(!plain.contains("if ($scheme"), "{plain}");
        assert!(
            !read_in(&plain, Some("a.example.com"))
                .unwrap()
                .https
                .unwrap()
                .force
        );
        assert!(
            read_in(&plain, Some("b.example.com"))
                .unwrap()
                .https
                .unwrap()
                .force
        );
        assert!(apply_in(SHARED, Some("a.example.com"), &Change::ForceHttps(true)).is_err());

        // A list over several lines is shown on one.
        let lists = "server { server_name a.example.com;\n    gzip_types\n        text/plain\n        text/css;\n}";
        let rows = read(lists).unwrap().rows;
        assert_eq!(rows[0].args, "text/plain text/css");

        // A site cannot take the name another site in the file is known by.
        assert!(
            apply_in(
                SHARED,
                Some("a.example.com"),
                &Change::Names("b.example.com".into())
            )
            .is_err()
        );
        let renamed = apply_in(
            SHARED,
            Some("c.example.com"),
            &Change::Names("c.example.com d.example.com".into()),
        )
        .unwrap();
        assert_eq!(
            read_in(&renamed, Some("c.example.com"))
                .unwrap()
                .names
                .as_deref(),
            Some("c.example.com d.example.com")
        );
    }
}
