//! The top-level structure of a Caddyfile, and the simple site blocks a form
//! can edit.
//!
//! Caddy's adapter only turns a Caddyfile into JSON, so Arcnix never rebuilds
//! a Caddyfile. It finds the blocks at the top level (global options,
//! snippets and sites) and recognizes two shapes of site exactly:
//!
//! ```text
//! example.com {            example.com {
//!     reverse_proxy :8080      root * /srv/site
//! }                            file_server
//!                          }
//! ```
//!
//! A form edits only such a block, by replacing its lines; everything else
//! in the file stays as written. Any other block is edited as text.
use anyhow::{Result, bail, ensure};

/// What a top-level block is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The global options block, `{ ... }` at the top of the file.
    Global,
    /// `(name) { ... }`, imported elsewhere.
    Snippet(String),
    /// `&(name) { ... }`, a named route (Caddy 2.7) invoked elsewhere.
    Route(String),
    Site,
}

/// The two site shapes a form can edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Simple {
    /// `reverse_proxy <upstream>...`
    Proxy(Vec<String>),
    /// `root * <dir>` and `file_server`.
    Files(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub kind: Kind,
    /// Site addresses, without the commas between them.
    pub addresses: Vec<String>,
    /// Byte range of the whole block, from its first header line to the end
    /// of its closing line (including the line break).
    pub start: usize,
    pub end: usize,
    /// 1-based line of the header.
    pub line: usize,
    /// For a site: the shape a form can edit, if it has exactly one.
    pub simple: Option<Simple>,
    /// The indentation of its first directive, for rewriting it.
    pub indent: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Structure {
    pub blocks: Vec<Block>,
    /// The file has lines outside any block other than `import`, such as a
    /// single site written without braces. Forms are then not offered.
    pub loose: bool,
}

impl Structure {
    pub fn sites(&self) -> impl Iterator<Item = &Block> {
        self.blocks.iter().filter(|b| b.kind == Kind::Site)
    }
}

/// One line split into tokens, with its byte range.
struct Line {
    tokens: Vec<String>,
    /// The line has a comment, which rewriting its block would drop.
    comment: bool,
    start: usize,
    end: usize,
    number: usize,
}

/// Splits a line into Caddyfile tokens: quoted strings keep their spaces,
/// and `#` at the start of a token begins a comment.
fn tokens(line: &str) -> Result<(Vec<String>, bool)> {
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if c == '#' {
            return Ok((out, true));
        }
        let mut token = String::new();
        if c == '"' || c == '`' {
            let quote = c;
            token.push(chars.next().unwrap_or(quote));
            let mut closed = false;
            while let Some(c) = chars.next() {
                token.push(c);
                if c == '\\' && quote == '"' {
                    if let Some(next) = chars.next() {
                        token.push(next);
                    }
                } else if c == quote {
                    closed = true;
                    break;
                }
            }
            ensure!(closed, "A quoted value is not closed");
        } else {
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                token.push(c);
                chars.next();
            }
        }
        out.push(token);
    }
    Ok((out, false))
}

/// The lines of a file as tokens, skipping heredoc bodies and joining lines
/// continued with a trailing backslash.
fn lines(text: &str) -> Result<Vec<Line>> {
    let mut out: Vec<Line> = Vec::new();
    let mut heredoc: Option<String> = None;
    let mut continued: Option<Line> = None;
    let mut offset = 0;
    for (index, raw) in text.split_inclusive('\n').enumerate() {
        let start = offset;
        offset += raw.len();
        let content = raw.trim_end_matches(['\n', '\r']);
        if let Some(marker) = &heredoc {
            // The closing marker can be followed by more of the directive.
            if content.split_whitespace().next() == Some(marker.as_str()) {
                heredoc = None;
            }
            if let Some(line) = out.last_mut() {
                line.end = offset;
            }
            continue;
        }
        let (content, continues) = match content.strip_suffix('\\') {
            Some(rest) if !rest.trim_start().starts_with('#') => (rest, true),
            _ => (content, false),
        };
        let (mut found, comment) = tokens(content)?;
        if let Some(last) = found.last()
            && let Some(marker) = last.strip_prefix("<<")
            && !marker.is_empty()
            && marker
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            heredoc = Some(marker.to_owned());
        }
        let line = match continued.take() {
            Some(mut line) => {
                line.tokens.append(&mut found);
                line.comment |= comment;
                line.end = offset;
                line
            }
            None => Line {
                tokens: found,
                comment,
                start,
                end: offset,
                number: index + 1,
            },
        };
        if continues {
            continued = Some(line);
        } else {
            out.push(line);
        }
    }
    ensure!(heredoc.is_none(), "A heredoc is not closed");
    if let Some(line) = continued {
        out.push(line);
    }
    Ok(out)
}

/// Reads the top-level blocks of a Caddyfile.
pub fn structure(text: &str) -> Result<Structure> {
    let lines = lines(text)?;
    let mut structure = Structure::default();
    let mut depth = 0usize;
    // The header of the block being read, and its body lines.
    let mut open: Option<(Kind, Vec<String>, usize, usize)> = None;
    let mut body: Vec<&Line> = Vec::new();
    // Address lines that end with a comma continue on the next line.
    let mut header: Vec<String> = Vec::new();
    let mut header_start: Option<(usize, usize)> = None;
    let mut first = true;
    // A comment in the block being read, or in the header being gathered.
    let mut commented = false;
    for line in &lines {
        if depth > 0 || !header.is_empty() {
            commented |= line.comment;
        }
        if line.tokens.is_empty() {
            continue;
        }
        if depth == 0 {
            let (start, number) = header_start.unwrap_or((line.start, line.number));
            let mut tokens = line.tokens.clone();
            if tokens.last().map(String::as_str) == Some("{") {
                tokens.pop();
                if header.is_empty() {
                    commented = false;
                }
                commented |= line.comment;
                header.extend(tokens);
                let kind = if header.is_empty() {
                    ensure!(
                        first,
                        "Line {number}: a block without an address can only be the global options at the top"
                    );
                    Kind::Global
                } else if header.len() == 1
                    && header[0].len() > 2
                    && header[0].starts_with('(')
                    && header[0].ends_with(')')
                {
                    Kind::Snippet(header[0][1..header[0].len() - 1].to_owned())
                } else if header.len() == 1
                    && header[0].len() > 3
                    && header[0].starts_with("&(")
                    && header[0].ends_with(')')
                {
                    Kind::Route(header[0][2..header[0].len() - 1].to_owned())
                } else {
                    Kind::Site
                };
                let addresses = header
                    .drain(..)
                    .flat_map(|t| {
                        t.split(',')
                            .map(str::trim)
                            .filter(|a| !a.is_empty())
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .collect();
                open = Some((kind, addresses, start, number));
                header_start = None;
                depth = 1;
                body.clear();
            } else if tokens.last().is_some_and(|t| t.ends_with(',')) {
                if header.is_empty() {
                    commented = line.comment;
                }
                header.extend(tokens);
                header_start.get_or_insert((line.start, line.number));
            } else {
                ensure!(
                    header.is_empty(),
                    "Line {}: a site address list ends with a comma",
                    line.number
                );
                ensure!(
                    tokens != ["}"],
                    "Line {}: a closing brace without a block",
                    line.number
                );
                if tokens[0] != "import" {
                    structure.loose = true;
                }
            }
            first = false;
            continue;
        }
        if line.tokens == ["}"] {
            depth -= 1;
            if depth == 0 {
                let (kind, addresses, start, number) =
                    open.take()
                        .unwrap_or((Kind::Site, Vec::new(), line.start, line.number));
                // Rewriting a block drops its comments, so a block with one
                // stays text-only.
                let simple = (kind == Kind::Site && !commented)
                    .then(|| simple(&body))
                    .flatten();
                let indent = body
                    .first()
                    .map(|l| {
                        text[l.start..l.end]
                            .chars()
                            .take_while(|c| *c == ' ' || *c == '\t')
                            .collect()
                    })
                    .unwrap_or_else(|| "\t".to_owned());
                structure.blocks.push(Block {
                    kind,
                    addresses,
                    start,
                    end: line.end,
                    line: number,
                    simple,
                    indent,
                });
                continue;
            }
        } else if line.tokens.last().map(String::as_str) == Some("{") {
            depth += 1;
        }
        body.push(line);
    }
    ensure!(depth == 0, "A block is not closed with }}");
    ensure!(
        header.is_empty(),
        "The file ends inside a site address list"
    );
    Ok(structure)
}

/// The shape of a site's body, if it is exactly one a form can edit.
fn simple(body: &[&Line]) -> Option<Simple> {
    let lines: Vec<&Vec<String>> = body.iter().map(|l| &l.tokens).collect();
    match lines.as_slice() {
        [proxy] if proxy.len() >= 2 && proxy[0] == "reverse_proxy" => {
            let upstreams = proxy[1..].to_vec();
            upstreams
                .iter()
                .all(|u| validate_upstream(u).is_ok())
                .then_some(Simple::Proxy(upstreams))
        }
        [a, b] => {
            let (root, files) = if a[0] == "root" { (a, b) } else { (b, a) };
            let directory = match root.as_slice() {
                [r, star, dir] if r == "root" && star == "*" => dir,
                [r, dir] if r == "root" => dir,
                _ => return None,
            };
            (files.as_slice() == ["file_server"] && validate_directory(directory).is_ok())
                .then(|| Simple::Files(directory.clone()))
        }
        _ => None,
    }
}

fn plain(value: &str, extra: &[u8]) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_:[]".contains(&b) || extra.contains(&b))
}

/// A site address: `example.com`, `:8080`, `http://example.com`,
/// `*.example.com`, `example.com:8443`, `[::1]:80`.
pub fn validate_address(address: &str) -> Result<()> {
    let rest = address
        .strip_prefix("http://")
        .or_else(|| address.strip_prefix("https://"))
        .unwrap_or(address);
    ensure!(
        plain(rest, b"*") && !rest.starts_with(['-', '(', '@']),
        "Enter a site address such as example.com, :8080 or http://example.com"
    );
    Ok(())
}

/// An upstream: `localhost:8080`, `:8080`, `10.0.0.5:3000`, `app:80`,
/// `http://backend:8080`, `unix//run/app.sock`.
pub fn validate_upstream(upstream: &str) -> Result<()> {
    let rest = upstream
        .strip_prefix("http://")
        .or_else(|| upstream.strip_prefix("https://"))
        .or_else(|| upstream.strip_prefix("h2c://"))
        .unwrap_or(upstream);
    let ok = match rest.strip_prefix("unix/") {
        Some(socket) => socket.starts_with('/') && plain(socket, b"/"),
        None => plain(rest, b"") && !rest.starts_with(['-', '@', '/']),
    };
    ensure!(
        ok,
        "Enter an upstream such as localhost:8080, app:3000 or http://10.0.0.5:8080"
    );
    Ok(())
}

pub fn validate_directory(directory: &str) -> Result<()> {
    ensure!(
        directory.starts_with('/')
            && directory.len() <= 1024
            && directory
                .chars()
                .all(|c| !c.is_whitespace() && !c.is_control() && !"\"'`{}#\\;".contains(c))
            && !directory.split('/').any(|s| s == ".."),
        "Enter an absolute folder path without spaces, quotes or braces"
    );
    Ok(())
}

/// A site as the form describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Site {
    pub addresses: Vec<String>,
    pub simple: Simple,
}

impl Site {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.addresses.is_empty() && self.addresses.len() <= 32,
            "Enter at least one site address"
        );
        for address in &self.addresses {
            validate_address(address)?;
        }
        match &self.simple {
            Simple::Proxy(upstreams) => {
                ensure!(
                    !upstreams.is_empty() && upstreams.len() <= 32,
                    "Enter at least one upstream"
                );
                for upstream in upstreams {
                    validate_upstream(upstream)?;
                }
            }
            Simple::Files(directory) => validate_directory(directory)?,
        }
        Ok(())
    }

    /// The block's text, ending with a line break.
    pub fn render(&self, indent: &str) -> String {
        let body = match &self.simple {
            Simple::Proxy(upstreams) => format!("{indent}reverse_proxy {}\n", upstreams.join(" ")),
            Simple::Files(directory) => {
                format!("{indent}root * {directory}\n{indent}file_server\n")
            }
        };
        format!("{} {{\n{body}}}\n", self.addresses.join(", "))
    }
}

/// Replaces site block `index` (counted among sites) with `site`, keeping
/// the rest of the file byte for byte.
pub fn replace_site(text: &str, index: usize, site: &Site) -> Result<String> {
    site.validate()?;
    let structure = structure(text)?;
    ensure!(
        !structure.loose,
        "This Caddyfile can only be edited as text"
    );
    let Some(block) = structure.sites().nth(index) else {
        bail!("The site is no longer in the Caddyfile");
    };
    ensure!(
        block.simple.is_some(),
        "This site can only be edited as text"
    );
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..block.start]);
    out.push_str(&site.render(&block.indent));
    out.push_str(&text[block.end..]);
    check_rewrite(&out, structure.blocks.len())?;
    Ok(out)
}

/// Adds `site` at the end of the file.
pub fn append_site(text: &str, site: &Site) -> Result<String> {
    site.validate()?;
    let structure = structure(text)?;
    ensure!(
        !structure.loose,
        "This Caddyfile has a site without braces; add the site as text"
    );
    let indent = structure
        .sites()
        .next()
        .map_or_else(|| "\t".to_owned(), |b| b.indent.clone());
    let mut out = text.to_owned();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.trim().is_empty() {
        out.push('\n');
    }
    out.push_str(&site.render(&indent));
    check_rewrite(&out, structure.blocks.len() + 1)?;
    Ok(out)
}

/// Removes site block `index` (counted among sites).
pub fn remove_site(text: &str, index: usize) -> Result<String> {
    let structure = structure(text)?;
    let Some(block) = structure.sites().nth(index) else {
        bail!("The site is no longer in the Caddyfile");
    };
    let mut end = block.end;
    // Take one blank line after it along, so blocks stay one line apart.
    if text[end..].starts_with('\n') {
        end += 1;
    } else if text[end..].starts_with("\r\n") {
        end += 2;
    }
    let out = format!("{}{}", &text[..block.start], &text[end..]);
    check_rewrite(&out, structure.blocks.len() - 1)?;
    Ok(out)
}

fn check_rewrite(text: &str, blocks: usize) -> Result<()> {
    let structure = structure(text)?;
    ensure!(
        structure.blocks.len() == blocks,
        "The change would alter other blocks"
    );
    Ok(())
}

/// The address a site most likely answers on, for the health check after a
/// reload, or empty when it can't be told (wildcards, placeholders).
pub fn health_address(site: &Block) -> String {
    let Some(address) = site.addresses.first() else {
        return String::new();
    };
    if address.contains(['*', '{', '}']) {
        return String::new();
    }
    let (scheme, rest) = match address.split_once("://") {
        Some((scheme @ ("http" | "https"), rest)) => (Some(scheme), rest),
        Some(_) => return String::new(),
        None => (None, address.as_str()),
    };
    let (authority, path) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };
    // `[::1]:8080`, `example.com:8443`, `:8080`, `example.com`.
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && (!host.contains(':') || host.ends_with(']')) =>
        {
            (host, Some(port))
        }
        _ => (authority, None),
    };
    // Without a scheme Caddy serves HTTPS, except on port 80 and for bare
    // ports, which it serves as HTTP unless the port is 443.
    let scheme = scheme.unwrap_or(match port {
        Some("443") => "https",
        Some(_) if host.is_empty() => "http",
        Some("80") => "http",
        _ => "https",
    });
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    match port {
        Some(port) => format!("{scheme}://{host}:{port}{path}"),
        None => format!("{scheme}://{host}{path}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "{\n\temail admin@example.com\n}\n\n(common) {\n\tencode gzip\n}\n\n# The shop\nshop.example.com, www.shop.example.com {\n\treverse_proxy localhost:8080 localhost:8081\n}\n\nfiles.example.com {\n    file_server\n    root * /srv/files\n}\n\napi.example.com {\n\timport common\n\treverse_proxy :9000\n}\n\n:8080 {\n\t@static path /static/*\n\thandle @static {\n\t\troot * /srv\n\t}\n\trespond \"{host} ok\"\n}\n";

    #[test]
    fn finds_top_level_blocks() {
        let structure = structure(FILE).unwrap();
        assert!(!structure.loose);
        let kinds: Vec<&Kind> = structure.blocks.iter().map(|b| &b.kind).collect();
        assert_eq!(
            kinds,
            [
                &Kind::Global,
                &Kind::Snippet("common".into()),
                &Kind::Site,
                &Kind::Site,
                &Kind::Site,
                &Kind::Site
            ]
        );
        let sites: Vec<&Block> = structure.sites().collect();
        assert_eq!(
            sites[0].addresses,
            ["shop.example.com", "www.shop.example.com"]
        );
        assert_eq!(sites[0].line, 10);
        assert_eq!(
            sites[0].simple,
            Some(Simple::Proxy(vec![
                "localhost:8080".into(),
                "localhost:8081".into()
            ]))
        );
        assert_eq!(sites[1].simple, Some(Simple::Files("/srv/files".into())));
        assert_eq!(sites[1].indent, "    ");
        assert_eq!(
            &FILE[sites[1].start..sites[1].end],
            "files.example.com {\n    file_server\n    root * /srv/files\n}\n"
        );
        // Anything more than the bare shape is text-only.
        assert_eq!(sites[2].simple, None);
        assert_eq!(sites[3].simple, None);
        assert_eq!(sites[3].addresses, [":8080"]);
    }

    #[test]
    fn leaves_blocks_that_are_not_exactly_simple_to_text() {
        for body in [
            "reverse_proxy /api/* localhost:8080",
            "reverse_proxy @api localhost:8080",
            "reverse_proxy localhost:8080 {\n\t\tlb_policy first\n\t}",
            "reverse_proxy {$UPSTREAM}",
            "root * /srv\n\tfile_server browse",
            "root /api/* /srv\n\tfile_server",
            "root * /srv\n\tfile_server\n\tencode gzip",
            "root * \"/srv/my site\"\n\tfile_server",
            "file_server",
        ] {
            let text = format!("example.com {{\n\t{body}\n}}\n");
            let structure = structure(&text).unwrap();
            let site = structure.sites().next().unwrap();
            assert_eq!(site.simple, None, "{body}");
        }
    }

    #[test]
    fn handles_comments_quotes_heredocs_and_continuations() {
        let text = "example.com { # comment {\n\trespond <<HTML\n\t\t<p>}</p>\n\t\t{\n\tHTML 200\n\theader X-A \"a } b\"\n}\nother.example.com,\n  more.example.com {\n\treverse_proxy \\\n\t  localhost:1\n}\n";
        let structure = structure(text).unwrap();
        let sites: Vec<&Block> = structure.sites().collect();
        assert_eq!(sites.len(), 2);
        assert_eq!(
            sites[1].addresses,
            ["other.example.com", "more.example.com"]
        );
        assert_eq!(sites[1].line, 8);
        assert_eq!(
            sites[1].simple,
            Some(Simple::Proxy(vec!["localhost:1".into()]))
        );
    }

    #[test]
    fn keeps_commented_blocks_and_named_routes_out_of_forms() {
        let text = "&(app) {\n\treverse_proxy :3000\n}\na.example.com {\n\t# keep port 8080\n\treverse_proxy :8080\n}\nb.example.com { # note\n\treverse_proxy :8081\n}\nc.example.com,\n  d.example.com { # note\n\treverse_proxy :8082\n}\ne.example.com {\n\treverse_proxy :8083 # inline\n}\nf.example.com {\n\treverse_proxy :8084\n}\n";
        let structure = structure(text).unwrap();
        assert_eq!(structure.blocks[0].kind, Kind::Route("app".into()));
        let sites: Vec<&Block> = structure.sites().collect();
        assert_eq!(sites.len(), 5);
        for site in &sites[..4] {
            assert_eq!(site.simple, None, "{:?}", site.addresses);
        }
        assert!(sites[4].simple.is_some());
    }

    #[test]
    fn rejects_broken_structure_and_marks_braceless_sites() {
        assert!(structure("example.com {\n\treverse_proxy :1\n").is_err());
        assert!(structure("}\n").is_err());
        assert!(structure("a.example.com,\n").is_err());
        assert!(structure("example.com {\n\trespond \"open\n}\n").is_err());
        assert!(structure("a {\n}\n{\n}\n").is_err());
        let braceless = structure("localhost\n\nreverse_proxy :8080\n").unwrap();
        assert!(braceless.loose && braceless.blocks.is_empty());
        assert!(!structure("import sites/*\n").unwrap().loose);
    }

    #[test]
    fn rewrites_only_the_chosen_block() {
        let site = Site {
            addresses: vec!["shop.example.com".into()],
            simple: Simple::Files("/srv/shop".into()),
        };
        let out = replace_site(FILE, 0, &site).unwrap();
        assert!(out.contains("shop.example.com {\n\troot * /srv/shop\n\tfile_server\n}\n"));
        assert!(!out.contains("www.shop.example.com"));
        let (before, _) = FILE.split_once("shop.example.com, www").unwrap();
        assert!(out.starts_with(before));
        assert!(out.ends_with(&FILE[FILE.find("\nfiles.example.com").unwrap()..]));
        // Keeps the block's own indentation.
        let files = Site {
            addresses: vec!["files.example.com".into()],
            simple: Simple::Proxy(vec!["localhost:3000".into()]),
        };
        let out = replace_site(FILE, 1, &files).unwrap();
        assert!(out.contains("files.example.com {\n    reverse_proxy localhost:3000\n}\n"));
        // A text-only site can't be replaced by the form.
        assert!(replace_site(FILE, 2, &files).is_err());
        assert!(replace_site(FILE, 9, &files).is_err());
    }

    #[test]
    fn adds_and_removes_sites() {
        let site = Site {
            addresses: vec!["new.example.com".into(), ":8443".into()],
            simple: Simple::Proxy(vec!["127.0.0.1:5000".into()]),
        };
        let out = append_site(FILE, &site).unwrap();
        assert!(out.ends_with("\n\nnew.example.com, :8443 {\n\treverse_proxy 127.0.0.1:5000\n}\n"));
        assert_eq!(append_site("", &site).unwrap(), site.render("\t"));
        assert!(append_site("localhost\nrespond hi\n", &site).is_err());
        let out = remove_site(FILE, 1).unwrap();
        assert!(!out.contains("files.example.com"));
        assert!(out.contains("www.shop.example.com {\n\treverse_proxy localhost:8080 localhost:8081\n}\n\napi.example.com"));
    }

    #[test]
    fn validates_form_values() {
        for good in [
            "example.com",
            ":8080",
            "http://example.com",
            "*.example.com",
            "[::1]:80",
            "example.com:8443",
        ] {
            assert!(validate_address(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "exa mple.com",
            "{$HOST}",
            "a,b",
            "(snippet)",
            "@m",
            "-x",
        ] {
            assert!(validate_address(bad).is_err(), "{bad}");
        }
        for good in [
            "localhost:8080",
            ":8080",
            "app:3000",
            "http://10.0.0.5:8080",
            "unix//run/app.sock",
            "[::1]:9000",
        ] {
            assert!(validate_upstream(good).is_ok(), "{good}");
        }
        for bad in ["", "/api/*", "@api", "{$UP}", "local host", "unix/relative"] {
            assert!(validate_upstream(bad).is_err(), "{bad}");
        }
        assert!(validate_directory("/srv/site").is_ok());
        for bad in [
            "srv",
            "/srv/my site",
            "/srv/{x}",
            "/srv/../etc",
            "/srv/\"x\"",
        ] {
            assert!(validate_directory(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn picks_a_health_address() {
        let block = |address: &str| Block {
            kind: Kind::Site,
            addresses: vec![address.into()],
            start: 0,
            end: 0,
            line: 1,
            simple: None,
            indent: String::new(),
        };
        assert_eq!(
            health_address(&block("example.com")),
            "https://example.com/"
        );
        assert_eq!(health_address(&block(":8080")), "http://127.0.0.1:8080/");
        assert_eq!(
            health_address(&block("http://example.com")),
            "http://example.com/"
        );
        assert_eq!(
            health_address(&block("https://a.example.com/x")),
            "https://a.example.com/x"
        );
        assert_eq!(health_address(&block("*.example.com")), "");
        assert_eq!(
            health_address(&block("example.com:80")),
            "http://example.com:80/"
        );
        assert_eq!(
            health_address(&block("example.com:8443")),
            "https://example.com:8443/"
        );
        assert_eq!(health_address(&block(":443")), "https://127.0.0.1:443/");
        assert_eq!(health_address(&block("http://")), "http://127.0.0.1/");
        assert_eq!(
            health_address(&block("http://:8080")),
            "http://127.0.0.1:8080/"
        );
        assert_eq!(health_address(&block("[::1]:8080")), "https://[::1]:8080/");
        assert_eq!(health_address(&block("localhost")), "https://localhost/");
    }
}
