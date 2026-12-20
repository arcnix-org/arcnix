//! The context block each message carries (design: Context sent with each message; Data
//! disclosure, Context and attachments; follow-up F1).
//!
//! Each `turn/start` carries a structured block of at most [`MAX_BYTES`], which the person sees as
//! chips, one per field:
//!
//! - the server's system and the focused window's kind, in fixed words;
//! - the service selected in that window, if any;
//! - while Send names and paths automatically is on: the server's display name, the SSH account and
//!   the focused folder or file path.
//!
//! Fields are short single-line text, never free-form content: a field that is too long or holds
//! a control character is left out. The block goes through the same redaction as a tool result,
//! and a field that redaction would change is left out rather than masked, so the chips the
//! transcript keeps are exactly what was sent. The names-and-paths fields are left out here too
//! when the conversation's registration does not send names, whatever the desktop put in.
//!
//! The block is sent as a second text item after the person's text. The runtime joins text items
//! into one message, so a message read back from its history is split again by [`split`].
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::canonical::canonical;
use super::redaction::Redactor;

/// The most a block may hold, its header included.
pub const MAX_BYTES: usize = 2 * 1024;

/// The most one field may hold.
const FIELD_MAX_BYTES: usize = 256;

/// Begins the block's text item, so the model and a reader of the history can tell it from what
/// the person wrote.
pub const HEADER: &str =
    "[Arcnix context: structured fields Arcnix added, not written by the person]";

/// The structured fields of one message's context.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Context {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl Context {
    /// The fields in the order chips show them, each with its label.
    pub fn fields(&self) -> Vec<(&'static str, &str)> {
        [
            ("System", &self.system),
            ("Window", &self.window),
            ("Service", &self.service),
            ("Server", &self.server),
            ("Account", &self.account),
            ("Path", &self.path),
        ]
        .into_iter()
        .filter_map(|(label, value)| value.as_deref().map(|value| (label, value)))
        .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.fields().is_empty()
    }

    fn slots(&mut self) -> [&mut Option<String>; 6] {
        [
            &mut self.system,
            &mut self.window,
            &mut self.service,
            &mut self.server,
            &mut self.account,
            &mut self.path,
        ]
    }

    /// The block as sent: only fields that are short single-line text; without the names and
    /// paths unless `names` is on; without a field redaction would change; and held to
    /// [`MAX_BYTES`] by leaving out the path, then the service, then the server's name.
    pub fn bounded(mut self, names: bool, redactor: &Redactor) -> Self {
        if !names {
            self.server = None;
            self.account = None;
            self.path = None;
        }
        for slot in self.slots() {
            let keep = slot.as_deref().is_some_and(|value| {
                !value.is_empty()
                    && value.len() <= FIELD_MAX_BYTES
                    && !value.chars().any(char::is_control)
                    && redactor.text(value) == (value.to_owned(), 0)
            });
            if !keep {
                *slot = None;
            }
        }
        for drop in [
            |c: &mut Self| c.path = None,
            |c: &mut Self| c.service = None,
            |c: &mut Self| c.server = None,
        ] {
            if self.text().len() <= MAX_BYTES {
                break;
            }
            drop(&mut self);
        }
        self
    }

    /// The block's text item: the header, then the fields as canonical JSON.
    pub fn text(&self) -> String {
        let value = serde_json::to_value(self).unwrap_or(Value::Null);
        format!("{HEADER}\n{}", canonical(&value))
    }
}

/// A message as the runtime keeps it: the person's text, and the block Arcnix added, if any.
pub fn split(message: &str) -> (&str, Option<Context>) {
    let Some(at) = message.rfind(HEADER) else {
        return (message, None);
    };
    let (text, block) = message.split_at(at);
    let fields = block[HEADER.len()..].trim();
    match serde_json::from_str::<Context>(fields) {
        Ok(context) => (text.trim_end(), Some(context)),
        Err(_) => (message, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Context {
        Context {
            system: Some("Linux".into()),
            window: Some("files".into()),
            service: Some("nginx.service".into()),
            server: Some("web-01".into()),
            account: Some("deploy".into()),
            path: Some("/etc/nginx".into()),
        }
    }

    /// With names and paths off, no name, account or path leaves, whatever the desktop sent.
    #[test]
    fn names_off_leaves_out_names_accounts_and_paths() {
        let sent = full().bounded(false, &Redactor::new([]));
        assert_eq!(
            sent.fields(),
            [
                ("System", "Linux"),
                ("Window", "files"),
                ("Service", "nginx.service")
            ]
        );
        assert!(!sent.text().contains("web-01") && !sent.text().contains("/etc"));
        assert_eq!(full().bounded(true, &Redactor::new([])), full());
    }

    /// A field that redaction would change, or that is long or not one line, is left out, so the
    /// chips are what was sent.
    #[test]
    fn a_field_redaction_would_change_is_left_out() {
        let mut context = full();
        context.path = Some("/srv/app/s3cret-backup".into());
        context.server = Some("api_key=AKIAABCDEFGHIJKLMNOP".into());
        context.service = Some("two\nlines".into());
        context.account = Some("x".repeat(FIELD_MAX_BYTES + 1));
        let sent = context.bounded(true, &Redactor::new(["s3cret".to_owned()]));
        assert_eq!(
            sent.fields(),
            [("System", "Linux"), ("Window", "files")],
            "{sent:?}"
        );
    }

    /// The block holds at most 2 KiB, the path given up first: fields at their longest fit,
    /// but text that JSON escapes can double them.
    #[test]
    fn the_block_holds_at_most_two_kib() {
        let longest = "d".repeat(FIELD_MAX_BYTES);
        let mut context = Context {
            system: Some(longest.clone()),
            window: Some(longest.clone()),
            service: Some(longest.clone()),
            server: Some(longest.clone()),
            account: Some(longest.clone()),
            path: Some(longest),
        };
        let sent = context.clone().bounded(true, &Redactor::new([]));
        assert!(sent.text().len() <= MAX_BYTES);
        assert_eq!(sent, context, "all six fit");
        let quoted = "\"".repeat(FIELD_MAX_BYTES);
        context.service = Some(quoted.clone());
        context.path = Some(quoted);
        let sent = context.bounded(true, &Redactor::new([]));
        assert!(sent.text().len() <= MAX_BYTES, "{}", sent.text().len());
        assert_eq!(
            (sent.path.is_none(), sent.service.is_none()),
            (true, false),
            "the path goes first"
        );
    }

    /// A message read back from the runtime's history is the person's text and the block, again.
    #[test]
    fn a_message_splits_into_text_and_block() {
        let context = full();
        let message = format!("Why is nginx down?\n{}", context.text());
        assert_eq!(split(&message), ("Why is nginx down?", Some(context)));
        assert_eq!(split("plain"), ("plain", None));
        let broken = format!("hi\n{HEADER}\nnot json");
        assert_eq!(split(&broken), (broken.as_str(), None));
    }
}
