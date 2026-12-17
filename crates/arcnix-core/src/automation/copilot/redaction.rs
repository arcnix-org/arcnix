//! Redaction inside Arcnix, before anything reaches the runtime (design: Redaction inside Arcnix).
//!
//! Every tool result passes through a [`Redactor`] before it becomes a snapshot:
//!
//! 1. every secret Arcnix holds for the server and session, removed literally;
//! 2. PEM private-key blocks, to their end marker or, without one, to the end of the text;
//! 3. passwords in URLs;
//! 4. JWT-shaped strings and AWS access key ids;
//! 5. `password`, `passwd`, `secret`, `token`, `api_key` and `authorization` assignments, in
//!    key=value, YAML, JSON and header form.
//!
//! Each is replaced with `[redacted:<kind>]` and counted. This is best-effort: unknown formats
//! pass, and the person's consent on the exact preview is the control.
use serde_json::{Map, Value};

const KEYWORDS: [(&str, &str); 8] = [
    ("authorization", "authorization"),
    ("password", "assignment"),
    ("passwd", "assignment"),
    ("secret", "assignment"),
    ("token", "assignment"),
    ("api_key", "assignment"),
    ("apikey", "assignment"),
    ("api-key", "assignment"),
];

#[derive(Clone, Debug, Default)]
pub struct Redactor {
    known: Vec<String>,
}
impl Redactor {
    /// A redactor that also removes `known`: the secrets Arcnix holds for this server and session.
    /// Every non-empty one is removed, however short: a short secret costs readability, never
    /// protection.
    pub fn new(known: impl IntoIterator<Item = String>) -> Self {
        let mut known: Vec<String> = known
            .into_iter()
            .filter(|secret| !secret.is_empty())
            .collect();
        // Longer secrets first, so one that contains another is removed whole.
        known.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        known.dedup();
        Self { known }
    }

    /// The redacted text and the number of redactions.
    pub fn text(&self, input: &str) -> (String, usize) {
        let mut count = 0;
        let mut text = input.to_owned();
        for secret in &self.known {
            let found = text.matches(secret.as_str()).count();
            if found > 0 {
                text = text.replace(secret.as_str(), "[redacted:known]");
                count += found;
            }
        }
        for pass in [
            private_keys,
            url_credentials,
            jwts,
            aws_access_keys,
            assignments,
        ] {
            let (next, found) = pass(&text);
            text = next;
            count += found;
        }
        (text, count)
    }

    /// Redacts every string in `value`, object keys included. A string under a key named like a
    /// secret is replaced whole.
    pub fn value(&self, value: &Value) -> (Value, usize) {
        match value {
            Value::String(text) => {
                let (text, count) = self.text(text);
                (Value::String(text), count)
            }
            Value::Array(items) => {
                let mut count = 0;
                let items = items
                    .iter()
                    .map(|item| {
                        let (item, found) = self.value(item);
                        count += found;
                        item
                    })
                    .collect();
                (Value::Array(items), count)
            }
            Value::Object(object) => {
                let mut count = 0;
                let mut redacted = Map::new();
                for (key, item) in object {
                    let item = match (keyword_kind(key), item) {
                        (Some(kind), Value::String(text))
                            if !text.is_empty() && !text.starts_with("[redacted") =>
                        {
                            count += 1;
                            Value::String(format!("[redacted:{kind}]"))
                        }
                        _ => {
                            let (item, found) = self.value(item);
                            count += found;
                            item
                        }
                    };
                    let (key, found) = self.text(key);
                    count += found;
                    redacted.insert(key, item);
                }
                (Value::Object(redacted), count)
            }
            other => (other.clone(), 0),
        }
    }
}

fn keyword_kind(name: &str) -> Option<&'static str> {
    let name = name.to_ascii_lowercase();
    KEYWORDS
        .iter()
        .find(|(keyword, _)| name.contains(keyword))
        .map(|(_, kind)| *kind)
}

fn private_keys(text: &str) -> (String, usize) {
    const BEGIN: &str = "-----BEGIN ";
    let (mut out, mut rest, mut count) = (String::new(), text, 0);
    while let Some(start) = rest.find(BEGIN) {
        let after = &rest[start + BEGIN.len()..];
        let label = after.find("-----").map(|end| &after[..end]);
        let Some(label) =
            label.filter(|label| label.ends_with("PRIVATE KEY") && !label.contains('\n'))
        else {
            out.push_str(&rest[..start + BEGIN.len()]);
            rest = after;
            continue;
        };
        out.push_str(&rest[..start]);
        out.push_str("[redacted:private_key]");
        count += 1;
        let end = format!("-----END {label}-----");
        rest = match rest[start..].find(&end) {
            Some(at) => &rest[start + at + end.len()..],
            // An unterminated block: everything after its start may be key material.
            None => "",
        };
    }
    out.push_str(rest);
    (out, count)
}

fn url_credentials(text: &str) -> (String, usize) {
    let (mut out, mut rest, mut count) = (String::new(), text, 0);
    while let Some(at) = rest.find("://") {
        let scheme_ok = rest[..at]
            .bytes()
            .next_back()
            .is_some_and(|byte| byte.is_ascii_alphanumeric());
        let authority_start = at + 3;
        let authority_len = rest[authority_start..]
            .find(|c: char| c.is_whitespace() || "/?#\"'<>".contains(c))
            .unwrap_or(rest.len() - authority_start);
        let authority = &rest[authority_start..authority_start + authority_len];
        let password = authority.rfind('@').and_then(|user_end| {
            let colon = authority[..user_end].find(':')?;
            Some((colon + 1, user_end))
        });
        match password {
            Some((from, to))
                if scheme_ok && from < to && !authority[from..].starts_with("[redacted") =>
            {
                out.push_str(&rest[..authority_start + from]);
                out.push_str("[redacted:url_credentials]");
                count += 1;
                rest = &rest[authority_start + to..];
            }
            _ => {
                out.push_str(&rest[..authority_start]);
                rest = &rest[authority_start..];
            }
        }
    }
    out.push_str(rest);
    (out, count)
}

fn is_base64url(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn jwts(text: &str) -> (String, usize) {
    let bytes = text.as_bytes();
    let (mut out, mut copied, mut count, mut index) = (String::new(), 0, 0, 0);
    while let Some(found) = text[index..].find("eyJ") {
        let start = index + found;
        index = start + 3;
        if start > 0 && is_base64url(bytes[start - 1]) {
            continue;
        }
        // Three dot-separated base64url segments.
        let mut end = start;
        let mut segments = 0;
        while segments < 3 {
            let length = bytes[end..]
                .iter()
                .take_while(|byte| is_base64url(**byte))
                .count();
            if length < 2 {
                break;
            }
            end += length;
            segments += 1;
            if segments < 3 && bytes.get(end) == Some(&b'.') {
                end += 1;
            } else {
                break;
            }
        }
        if segments == 3 {
            out.push_str(&text[copied..start]);
            out.push_str("[redacted:jwt]");
            count += 1;
            copied = end;
            index = end;
        }
    }
    out.push_str(&text[copied..]);
    (out, count)
}

fn aws_access_keys(text: &str) -> (String, usize) {
    let bytes = text.as_bytes();
    let key_char = |byte: &u8| byte.is_ascii_uppercase() || byte.is_ascii_digit();
    let (mut out, mut copied, mut count, mut index) = (String::new(), 0, 0, 0);
    while index + 20 <= bytes.len() {
        let candidate = &bytes[index..index + 20];
        let starts = candidate.starts_with(b"AKIA") || candidate.starts_with(b"ASIA");
        let bounded = (index == 0 || !key_char(&bytes[index - 1]))
            && bytes.get(index + 20).is_none_or(|b| !key_char(b));
        if starts && bounded && candidate.iter().all(key_char) {
            out.push_str(&text[copied..index]);
            out.push_str("[redacted:aws_access_key]");
            count += 1;
            index += 20;
            copied = index;
        } else {
            index += 1;
        }
    }
    out.push_str(&text[copied..]);
    (out, count)
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
}

/// `name = value`, `name: value` and `"name": "value"` where the name contains a keyword.
fn assignments(text: &str) -> (String, usize) {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let (mut out, mut copied, mut count, mut index) = (String::new(), 0, 0, 0);
    while index < bytes.len() {
        let Some((at, keyword, kind)) = KEYWORDS
            .iter()
            .filter_map(|(keyword, kind)| {
                lower[index..]
                    .find(keyword)
                    .map(|at| (index + at, *keyword, *kind))
            })
            .min_by_key(|(at, ..)| *at)
        else {
            break;
        };
        // The whole name around the keyword, then an optional closing quote, then `=` or `:`.
        let mut cursor = at + keyword.len();
        while cursor < bytes.len() && is_name_byte(bytes[cursor]) {
            cursor += 1;
        }
        index = cursor;
        if matches!(bytes.get(cursor), Some(b'"' | b'\'')) {
            cursor += 1;
        }
        while matches!(bytes.get(cursor), Some(b' ' | b'\t')) {
            cursor += 1;
        }
        let separator = match bytes.get(cursor) {
            Some(b'=') if bytes.get(cursor + 1) != Some(&b'=') => b'=',
            Some(b':') if !text[cursor..].starts_with("://") => b':',
            _ => continue,
        };
        cursor += 1;
        while matches!(bytes.get(cursor), Some(b' ' | b'\t')) {
            cursor += 1;
        }
        let line_end = text[cursor..]
            .find(['\n', '\r'])
            .map_or(text.len(), |end| cursor + end);
        let (from, to) = match bytes.get(cursor) {
            Some(quote @ (b'"' | b'\'')) => {
                let mut end = cursor + 1;
                while end < line_end && bytes[end] != *quote {
                    end += if bytes[end] == b'\\' { 2 } else { 1 };
                }
                // An unterminated quoted value runs to the end of the line.
                (cursor + 1, end.min(line_end))
            }
            _ => {
                let stops: &[char] = if separator == b'=' {
                    &[' ', '\t', '&', ';', ',', '"', '\'']
                } else {
                    &[',', '}', ']']
                };
                let end = text[cursor..line_end]
                    .find(stops)
                    .map_or(line_end, |end| cursor + end);
                (cursor, cursor + text[cursor..end].trim_end().len())
            }
        };
        if from >= to || text[from..to].starts_with("[redacted") {
            continue;
        }
        out.push_str(&text[copied..from]);
        out.push_str(&format!("[redacted:{kind}]"));
        count += 1;
        copied = to;
        index = to;
    }
    out.push_str(&text[copied..]);
    (out, count)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn redacted(text: &str) -> (String, usize) {
        Redactor::new(["s3cr3t-value".to_owned(), "k3y".to_owned(), String::new()]).text(text)
    }

    #[test]
    fn the_corpus_redacts_what_the_design_lists() {
        let cases = [
            (
                "db password=hunter2 ok",
                "db password=[redacted:assignment] ok",
            ),
            (
                "export DB_PASSWORD=hunter2",
                "export DB_PASSWORD=[redacted:assignment]",
            ),
            ("passwd: \"p w\"", "passwd: \"[redacted:assignment]\""),
            (
                "client_secret: abc def",
                "client_secret: [redacted:assignment]",
            ),
            (
                r#"{"api_key": "k-1", "user": "u"}"#,
                r#"{"api_key": "[redacted:assignment]", "user": "u"}"#,
            ),
            (
                r#"{"token":12345,"x":1}"#,
                r#"{"token":[redacted:assignment],"x":1}"#,
            ),
            (
                "GET /?access_token=t0k&page=2",
                "GET /?access_token=[redacted:assignment]&page=2",
            ),
            (
                "Authorization: Bearer abc.def",
                "Authorization: [redacted:authorization]",
            ),
            (
                "API-KEY='unterminated value\nnext",
                "API-KEY='[redacted:assignment]\nnext",
            ),
            (
                "https://user:pa55@example.com/x",
                "https://user:[redacted:url_credentials]@example.com/x",
            ),
            (
                "postgres://app:p%40ss@db:5432/app",
                "postgres://app:[redacted:url_credentials]@db:5432/app",
            ),
            (
                "key AKIAIOSFODNN7EXAMPLE here",
                "key [redacted:aws_access_key] here",
            ),
            (
                "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl end",
                "jwt [redacted:jwt] end",
            ),
            (
                "uses s3cr3t-value twice: s3cr3t-value",
                "uses [redacted:known] twice: [redacted:known]",
            ),
            (
                "a\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3Blbn\n-----END OPENSSH PRIVATE KEY-----\nz",
                "a\n[redacted:private_key]\nz",
            ),
            (
                "a\n-----BEGIN RSA PRIVATE KEY-----\nMIIE cut here",
                "a\n[redacted:private_key]",
            ),
        ];
        for (input, output) in cases {
            let (text, count) = redacted(input);
            assert_eq!(text, output, "{input:?}");
            assert!(count >= 1, "{input:?}");
        }
    }

    #[test]
    fn ordinary_text_passes_unchanged() {
        for input in [
            "Service nginx is active (running) since Mon",
            "the password is required",
            "path=/etc/nginx/nginx.conf abc",
            "ssh://git@github.com/org/repo.git",
            "-----BEGIN PUBLIC KEY-----\nMFkw\n-----END PUBLIC KEY-----",
            "AKIASHORT and eyJ alone",
            "if a == b: token_count",
            "日本語 password",
        ] {
            assert_eq!(redacted(input), (input.to_owned(), 0), "{input:?}");
        }
    }

    /// Slice 2 review, finding 1: a known secret is removed however short it is, in text, values
    /// and keys; an unrelated short string is kept.
    #[test]
    fn every_known_secret_is_removed_however_short() {
        assert_eq!(
            redacted("svc k3y-backup uses k3y; abc stays"),
            (
                "svc [redacted:known]-backup uses [redacted:known]; abc stays".to_owned(),
                2
            )
        );
        let redactor = Redactor::new(["k3y".to_owned()]);
        let (value, count) = redactor.value(&json!({"k3y": "x", "names": ["k3y-backup", "abc"]}));
        assert_eq!(count, 2);
        assert_eq!(
            value,
            json!({"[redacted:known]": "x", "names": ["[redacted:known]-backup", "abc"]})
        );
    }

    #[test]
    fn redacting_twice_changes_nothing_more() {
        let input = "password=x https://u:p@h AKIAIOSFODNN7EXAMPLE s3cr3t-value";
        let (once, count) = redacted(input);
        assert_eq!(count, 4);
        assert_eq!(redacted(&once), (once.clone(), 0));
    }

    #[test]
    fn values_are_redacted_by_key_and_content() {
        let value = json!({
            "env": {"DB_PASSWORD": "x", "HOME": "/root", "Token": ""},
            "lines": ["ok", "password=hunter2"],
            "count": 3,
        });
        let (value, count) = Redactor::default().value(&value);
        assert_eq!(count, 2);
        assert_eq!(
            value,
            json!({
                "env": {"DB_PASSWORD": "[redacted:assignment]", "HOME": "/root", "Token": ""},
                "lines": ["ok", "password=[redacted:assignment]"],
                "count": 3,
            })
        );
    }
}
