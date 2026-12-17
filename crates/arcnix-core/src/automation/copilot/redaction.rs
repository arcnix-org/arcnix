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
//!
//! **Content** (logs, file ranges, terminal text) is redacted by [`Redactor::content`] as one text,
//! never line by line (design: How consent works, step 3). The reader sends the lines asked for
//! with up to 200 lines or 16 KiB of context on each side. The whole buffer is redacted, then
//! cut back to the range, keeping each line's place: a line a block swallowed becomes
//! `[redacted]`. A secret cut off by the range (a run of base64-like or hex-like lines, or an
//! unterminated quoted value, touching an end that the text continues past) becomes
//! `[redacted:partial]`. If that leaves nothing else, the read is refused as ambiguous.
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

/// A content read whose range, once cut-off secrets are masked, holds nothing but masks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ambiguous;

/// Context a content result may carry: raw lines before and after its `lines`. A side left out
/// is unknown, and is treated as text that continues; an empty side is the source's start or end.
pub const CONTEXT_BEFORE: &str = "context_before";
pub const CONTEXT_AFTER: &str = "context_after";

/// Starts a line's tag in the assembled text; the line's index follows in [`DIGITS`], then
/// [`TAG_END`]. All are private-use characters, which the source is cleared of first, so no
/// secret or pattern can match or split a tag.
const TAG: char = '\u{E000}';
const TAG_END: char = '\u{E001}';
const DIGITS: u32 = 0xE010;

fn tag(index: usize, out: &mut String) {
    out.push(TAG);
    for digit in format!("{index:x}").chars() {
        let value = digit.to_digit(16).expect("hex");
        out.push(char::from_u32(DIGITS + value).expect("private use"));
    }
    out.push(TAG_END);
}

fn private_use(c: char) -> bool {
    ('\u{E000}'..='\u{F8FF}').contains(&c)
}

/// Whether a line looks like part of an encoded secret: a long run of base64 or hex characters
/// and nothing else.
fn encoded(line: &str) -> bool {
    let line = line.trim();
    line.len() >= 16
        && (line
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
            || line.bytes().all(|b| b.is_ascii_hexdigit() || b == b':'))
}

/// The unescaped double quotes in a line.
fn quotes(line: &str) -> usize {
    let mut count = 0;
    let mut escaped = false;
    for c in line.chars() {
        match c {
            '\\' if !escaped => escaped = true,
            '"' if !escaped => count += 1,
            _ => escaped = false,
        }
    }
    count
}

impl Redactor {
    /// Redacts a content result: its `lines`, with their context, as one text (see the module's
    /// documentation), then every other field as [`Self::value`] does. The context is dropped.
    /// The result's lines stay in place, one for one.
    pub fn content(&self, result: &Value) -> Result<(Value, usize), Ambiguous> {
        let Some(object) = result.as_object() else {
            return Ok(self.value(result));
        };
        let strings = |key: &str| -> Option<Vec<String>> {
            object
                .get(key)?
                .as_array()?
                .iter()
                .map(|line| line.as_str().map(str::to_owned))
                .collect()
        };
        let Some(lines) = strings("lines") else {
            return Ok(self.value(result));
        };
        let before = strings(CONTEXT_BEFORE);
        let after = strings(CONTEXT_AFTER);
        let known_before = before.clone().unwrap_or_default();
        let known_after = after.clone().unwrap_or_default();
        let all: Vec<&String> = known_before
            .iter()
            .chain(&lines)
            .chain(&known_after)
            .collect();
        let first = known_before.len();
        let range = first..first + lines.len();

        let mut assembled = String::new();
        for (index, line) in all.iter().enumerate() {
            tag(index, &mut assembled);
            assembled.extend(
                line.chars()
                    .map(|c| if private_use(c) { '\u{FFFD}' } else { c }),
            );
            assembled.push('\n');
        }
        let (redacted, mut count) = self.text(&assembled);

        // Back to lines by their tags; a line whose tag a block swallowed has no text of its own.
        let mut by_index: Vec<Option<String>> = vec![None; all.len()];
        for piece in redacted.split(TAG).skip(1) {
            let Some((digits, text)) = piece.split_once(TAG_END) else {
                continue;
            };
            let index = digits.chars().try_fold(0usize, |index, c| {
                let digit = (c as u32).checked_sub(DIGITS).filter(|d| *d < 16)?;
                Some(index * 16 + digit as usize)
            });
            if let Some(slot) = index.and_then(|index| by_index.get_mut(index)) {
                *slot = Some(text.strip_suffix('\n').unwrap_or(text).to_owned());
            }
        }
        let text = |index: usize| by_index[index].clone();
        let mut out: Vec<String> = range
            .clone()
            .map(|index| text(index).unwrap_or_else(|| "[redacted]".to_owned()))
            .collect();

        // Secrets cut off by the range's ends.
        let mut masked = 0;
        // Whether the source goes on past each end of the range: unknown counts as yes.
        let continues_before = before.as_ref().is_none_or(|before| !before.is_empty());
        let continues_after = after.as_ref().is_none_or(|after| !after.is_empty());
        let encoded_at = |index: usize| text(index).is_some_and(|line| encoded(&line));
        if !out.is_empty() {
            let before_is_encoded = if first > 0 {
                encoded_at(first - 1)
            } else {
                before.is_none()
            };
            if continues_before && before_is_encoded {
                for line in out.iter_mut() {
                    if !encoded(line) {
                        break;
                    }
                    *line = "[redacted:partial]".into();
                    masked += 1;
                }
            }
            let next = range.end;
            let after_is_encoded = if next < all.len() {
                encoded_at(next)
            } else {
                after.is_none()
            };
            if continues_after && after_is_encoded {
                for line in out.iter_mut().rev() {
                    if !encoded(line) {
                        break;
                    }
                    *line = "[redacted:partial]".into();
                    masked += 1;
                }
            }
            // A quoted value left open at the range's end, or closed at its start.
            if continues_after
                && let Some(last) = out.last_mut()
                && quotes(last) % 2 == 1
                && let Some(open) = last.rfind('"')
            {
                last.replace_range(open + 1.., "[redacted:partial]");
                masked += 1;
            }
            if continues_before
                && let Some(first) = out.first_mut()
                && quotes(first) % 2 == 1
                && let Some(close) = first.find('"')
            {
                first.replace_range(..close, "[redacted:partial]");
                masked += 1;
            }
        }
        count += masked;
        let useful = out.iter().any(|line| {
            let mut rest = line.trim();
            while let Some(start) = rest.find("[redacted") {
                let Some(end) = rest[start..].find(']') else {
                    break;
                };
                if !rest[..start].trim().is_empty() {
                    return true;
                }
                rest = rest[start + end + 1..].trim();
            }
            !rest.is_empty()
        });
        if masked > 0 && !useful {
            return Err(Ambiguous);
        }

        let mut rest = object.clone();
        rest.remove("lines");
        rest.remove(CONTEXT_BEFORE);
        rest.remove(CONTEXT_AFTER);
        let (Value::Object(mut redacted), found) = self.value(&Value::Object(rest)) else {
            unreachable!("an object stays an object");
        };
        redacted.insert(
            "lines".into(),
            Value::Array(out.into_iter().map(Value::String).collect()),
        );
        Ok((Value::Object(redacted), count + found))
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

    const BODY: &str = "SYNTHETICMARKERONLYXABCDEFGH0345";
    const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
    const END: &str = "-----END PRIVATE KEY-----";

    /// A content result's lines after redaction, with its context.
    fn content(
        before: Option<&[&str]>,
        lines: &[&str],
        after: Option<&[&str]>,
    ) -> Result<(Vec<String>, usize), Ambiguous> {
        let mut result = json!({"lines": lines, "path": "/srv/a.conf"});
        if let Some(before) = before {
            result[CONTEXT_BEFORE] = json!(before);
        }
        if let Some(after) = after {
            result[CONTEXT_AFTER] = json!(after);
        }
        let (value, count) = Redactor::new(["12".to_owned()]).content(&result)?;
        assert!(value.get(CONTEXT_BEFORE).is_none() && value.get(CONTEXT_AFTER).is_none());
        assert_eq!(value["path"], "/srv/a.conf");
        let lines = value["lines"].as_array().unwrap();
        assert_eq!(
            lines.len(),
            result["lines"].as_array().unwrap().len(),
            "one for one"
        );
        let lines = lines
            .iter()
            .map(|l| l.as_str().unwrap().to_owned())
            .collect();
        Ok((lines, count))
    }

    /// Review 2, P1: a key block is redacted as a whole, whether the range holds all of it or one
    /// line of it with the rest in context; ordinary lines next to it stay.
    #[test]
    fn a_block_is_redacted_whole_wherever_the_range_cuts_it() {
        let (full, _) =
            content(Some(&[]), &[BEGIN, BODY, END, "ordinary text"], Some(&[])).unwrap();
        assert_eq!(
            full,
            [
                "[redacted:private_key]",
                "[redacted]",
                "[redacted]",
                "ordinary text"
            ]
        );
        let (middle, count) =
            content(Some(&["before", BEGIN]), &[BODY], Some(&[END, "after"])).unwrap();
        assert_eq!(middle, ["[redacted]"]);
        assert!(count >= 1);
        let (neighbour, _) =
            content(Some(&[BEGIN, BODY, END]), &["ordinary text"], Some(&[])).unwrap();
        assert_eq!(neighbour, ["ordinary text"]);
        // Begun in the range, never ended: the rest of the range is the key's.
        let (open, _) = content(Some(&[]), &["ordinary", BEGIN, BODY], None).unwrap();
        assert_eq!(open, ["ordinary", "[redacted:private_key]", "[redacted]"]);
    }

    /// A block whose start is beyond the context: its encoded lines touching the range's start are
    /// masked as partial. Encoded-looking lines inside the range, or at an end the source does not
    /// go past, stay.
    #[test]
    fn a_cut_off_block_is_masked_as_partial() {
        let (lines, count) = content(
            Some(&[BODY]),
            &[BODY, BODY, END, "ordinary text"],
            Some(&[]),
        )
        .unwrap();
        assert_eq!(
            lines,
            [
                "[redacted:partial]",
                "[redacted:partial]",
                END,
                "ordinary text"
            ]
        );
        assert_eq!(count, 2);
        let (end, _) = content(Some(&[]), &["ordinary text", BODY], Some(&[BODY])).unwrap();
        assert_eq!(end, ["ordinary text", "[redacted:partial]"]);
        let (unknown, _) = content(None, &[BODY, "ordinary text"], None).unwrap();
        assert_eq!(
            unknown,
            ["[redacted:partial]", "ordinary text"],
            "unknown context"
        );
        let (kept, _) =
            content(Some(&["prose"]), &["ordinary", BODY, "text"], Some(&["x"])).unwrap();
        assert_eq!(kept, ["ordinary", BODY, "text"], "not cut off");
        let (start, _) = content(Some(&[]), &[BODY, "text"], Some(&[])).unwrap();
        assert_eq!(start, [BODY, "text"], "the source's own start");
    }

    /// Nothing left but masks: the read is refused, never sent as masks alone.
    #[test]
    fn a_range_of_nothing_but_a_cut_off_block_is_ambiguous() {
        assert_eq!(
            content(Some(&[BODY]), &[BODY, BODY], Some(&[BODY])),
            Err(Ambiguous)
        );
        assert_eq!(content(None, &[BODY], None), Err(Ambiguous));
    }

    /// A quoted value left open at the range's end, or closed at its start, is masked from the
    /// quote on (or up to it).
    #[test]
    fn an_unterminated_quoted_value_at_an_end_is_masked() {
        let (lines, _) = content(
            Some(&["first: \"opens"]),
            &["closes here\" ok", "middle", "note = \"line one"],
            Some(&["line two\""]),
        )
        .unwrap();
        assert_eq!(
            lines,
            [
                "[redacted:partial]\" ok",
                "middle",
                "note = \"[redacted:partial]",
            ]
        );
    }

    /// The line tags survive any source: a known secret of digits, and private-use characters in
    /// the text itself, neither move nor merge lines.
    #[test]
    fn line_tags_cannot_be_forged_or_redacted() {
        let forged = "a\u{E000}\u{E011}\u{E001}b 12";
        let (lines, _) = content(Some(&[]), &["one 12", forged, "three"], Some(&[])).unwrap();
        assert_eq!(
            lines,
            [
                "one [redacted:known]",
                "a\u{FFFD}\u{FFFD}\u{FFFD}b [redacted:known]",
                "three"
            ]
        );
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
