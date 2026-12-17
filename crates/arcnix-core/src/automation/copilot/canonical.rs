//! Canonical JSON encodings and the digests built on them.
//!
//! Two encodings, because two parties compute digests:
//!
//! - [`args_digest`] repeats Octos's `args_digest`: SHA-256 over compact JSON with object keys
//!   sorted. A call whose digest does not match its arguments is refused.
//! - [`canonical`] is RFC 8785 (the JSON Canonicalization Scheme). A content snapshot is stored in
//!   this form, and its digest binds what the person saw to what is sent (design: How consent
//!   works, step 4).
use std::fmt::Write as _;

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Octos's `args_digest` of a call's arguments: `sha256:` and the lowercase hex digest.
pub fn args_digest(args: &Value) -> String {
    let mut out = String::new();
    encode(args, &mut out, Style::Octos);
    digest(&out)
}

/// The RFC 8785 encoding of `value`.
pub fn canonical(value: &Value) -> String {
    let mut out = String::new();
    encode(value, &mut out, Style::Rfc8785);
    out
}

/// `sha256:` and the lowercase hex SHA-256 of `text`.
pub fn digest(text: &str) -> String {
    let mut out = String::from("sha256:");
    for byte in Sha256::digest(text.as_bytes()) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[derive(Clone, Copy)]
enum Style {
    /// Keys in byte order; numbers as serde_json writes them.
    Octos,
    /// Keys in UTF-16 code unit order; numbers as ECMAScript writes them.
    Rfc8785,
}

fn encode(value: &Value, out: &mut String, style: Style) {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => out.push_str(&value.to_string()),
        Value::Number(number) => match (style, number.as_f64()) {
            (Style::Rfc8785, Some(float)) if !number.is_i64() && !number.is_u64() => {
                out.push_str(&ecmascript_number(float));
            }
            _ => out.push_str(&number.to_string()),
        },
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                encode(item, out, style);
            }
            out.push(']');
        }
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            match style {
                Style::Octos => keys.sort(),
                Style::Rfc8785 => keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16())),
            }
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                encode(&object[key], out, style);
            }
            out.push('}');
        }
    }
}

/// ECMAScript's `Number.prototype.toString` for a finite number (RFC 8785, section 3.2.2.3).
fn ecmascript_number(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    // Rust's `{:e}` writes the shortest digits that round-trip, as ECMAScript requires.
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("`{:e}` writes an exponent");
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent: i32 = exponent.parse().expect("`{:e}` writes an integer exponent");
    let (k, n) = (digits.len() as i32, exponent + 1);
    let sign = if value < 0.0 { "-" } else { "" };
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let exponent = n - 1;
        let exponent = if exponent < 0 {
            exponent.to_string()
        } else {
            format!("+{exponent}")
        };
        match digits.split_at(1) {
            (first, "") => format!("{first}e{exponent}"),
            (first, rest) => format!("{first}.{rest}e{exponent}"),
        }
    };
    format!("{sign}{body}")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn args_digest_sorts_keys_and_writes_compact_json() {
        let args =
            json!({"path": "/etc/nginx/nginx.conf", "end": 40, "start": 1, "note": "ü \"q\"\n"});
        let compact = r#"{"end":40,"note":"ü \"q\"\n","path":"/etc/nginx/nginx.conf","start":1}"#;
        assert_eq!(args_digest(&args), digest(compact));
        assert_eq!(
            digest(""),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn canonical_follows_rfc_8785() {
        // RFC 8785, section 3.2.3: keys sorted by UTF-16 code units.
        let value = json!({"\u{20ac}": "Euro", "\r": "CR", "\u{fb33}": "Hebrew", "1": "One", "\u{1f600}": "Smiley",
            "\u{80}": "Control", "\u{f6}": "Latin"});
        let expected = "{\"\\r\":\"CR\",\"1\":\"One\",\"\u{80}\":\"Control\",\"\u{f6}\":\"Latin\",\
            \"\u{20ac}\":\"Euro\",\"\u{1f600}\":\"Smiley\",\"\u{fb33}\":\"Hebrew\"}";
        assert_eq!(canonical(&value), expected);
        assert_eq!(
            canonical(&json!([1, true, null, "a\u{1}"])),
            r#"[1,true,null,"a\u0001"]"#
        );
    }

    #[test]
    fn numbers_are_written_as_ecmascript_writes_them() {
        let cases = [
            (0.5, "0.5"),
            (1.0, "1"),
            (-2.5, "-2.5"),
            (100.0, "100"),
            (1e21, "1e+21"),
            (1.5e21, "1.5e+21"),
            (1e20, "100000000000000000000"),
            (1e-7, "1e-7"),
            (0.000001, "0.000001"),
            (123.456, "123.456"),
            (0.1 + 0.2, "0.30000000000000004"),
        ];
        for (value, written) in cases {
            assert_eq!(ecmascript_number(value), written, "{value}");
            assert_eq!(canonical(&json!(value)), written, "{value}");
        }
        assert_eq!(canonical(&json!(u64::MAX)), u64::MAX.to_string());
    }
}
