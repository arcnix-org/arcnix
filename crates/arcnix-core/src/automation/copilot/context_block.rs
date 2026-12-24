//! The context block each message carries (design: Context sent with each message; Data
//! disclosure, Context and attachments; follow-up F1).
//!
//! Each `turn/start` carries a structured block of at most [`MAX_BYTES`], which the person sees as
//! chips, one per field:
//!
//! - the server's system and the focused window's kind, in fixed words;
//! - for a local place (M3b), that it is this computer or a WSL distribution, in fixed words;
//! - the service selected in that window, if any, with a placeholder for what may name a person in
//!   it, as in the services list ([`super::names`]).
//!
//! It never names the server, the SSH account or a path: those leave only in something the person
//! allowed or attached. A message an earlier version sent may hold them, and its chips still show
//! them.
//!
//! Fields are short single-line text, never free-form content: a field that is too long or holds
//! a control character is left out. The block goes through the same redaction as a tool result,
//! and a field that redaction would change is left out rather than masked, so the chips the
//! transcript keeps are exactly what was sent. The server, account and path are left out here
//! too, whatever the desktop put in.
//!
//! The block is sent as a second text item after the person's text. The runtime joins text items
//! into one message, so a message read back from its history is split again by [`split`].
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::canonical::canonical;
use super::names;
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
    /// What the message is about, in fixed words, when it is not a server (M3b).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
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
    /// The server's accounts, so none leaves within the service's name. Never sent or kept; `None`
    /// when they are not known, and then no service is sent.
    #[serde(skip)]
    pub accounts: Option<Vec<String>>,
}

impl Context {
    /// The fields in the order chips show them, each with its label.
    pub fn fields(&self) -> Vec<(&'static str, &str)> {
        [
            ("Place", &self.place),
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

    fn slots(&mut self) -> [&mut Option<String>; 7] {
        [
            &mut self.place,
            &mut self.system,
            &mut self.window,
            &mut self.service,
            &mut self.server,
            &mut self.account,
            &mut self.path,
        ]
    }

    /// The block as sent: without the server, account and path; with `placeholder` in place of what
    /// may name a person in the service's name ([`super::names`]); only fields that are short
    /// single-line text; and without a field redaction would change. The four that are left are
    /// within [`MAX_BYTES`] however long they are.
    pub fn bounded(
        mut self,
        redactor: &Redactor,
        mut placeholder: impl FnMut(&str) -> Option<String>,
    ) -> Self {
        let accounts = self.accounts.take();
        self.server = None;
        self.account = None;
        self.path = None;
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
        self.service = self.service.zip(accounts).and_then(|(unit, accounts)| {
            let accounts = names::accounts(accounts.iter().map(String::as_str));
            names::service(&unit, &accounts, &mut placeholder)
                .filter(|name| name.len() <= FIELD_MAX_BYTES)
        });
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
            place: None,
            system: Some("Linux".into()),
            window: Some("files".into()),
            service: Some("nginx.service".into()),
            server: Some("web-01".into()),
            account: Some("deploy".into()),
            path: Some("/etc/nginx".into()),
            accounts: Some(vec!["alice".into()]),
        }
    }

    fn hidden(_: &str) -> Option<String> {
        Some("concealed".into())
    }

    /// A service's name leaves without what may name a person, and not at all while the server's
    /// accounts are not known. The accounts are never written.
    #[test]
    fn the_block_names_no_account_in_a_service() {
        for (service, shown) in [
            ("syncthing@alice.service", "syncthing@concealed.service"),
            ("backup-alice.service", "backup-concealed.service"),
            ("nginx.service", "nginx.service"),
        ] {
            let mut context = full();
            context.service = Some(service.into());
            assert!(!context.text().contains("accounts"));
            let sent = context.clone().bounded(&Redactor::new([]), hidden);
            assert_eq!(sent.service.as_deref(), Some(shown));
            assert!(!sent.text().contains("alice"));
            context.accounts = None;
            let sent = context.bounded(&Redactor::new([]), hidden);
            assert_eq!(sent.service, None);
        }
    }

    /// No name, account or path leaves, whatever the desktop sent.
    #[test]
    fn the_block_leaves_out_names_accounts_and_paths() {
        let sent = full().bounded(&Redactor::new([]), hidden);
        assert_eq!(
            sent.fields(),
            [
                ("System", "Linux"),
                ("Window", "files"),
                ("Service", "nginx.service")
            ]
        );
        assert!(!sent.text().contains("web-01") && !sent.text().contains("/etc"));
    }

    /// A field that redaction would change, or that is long or not one line, is left out, so the
    /// chips are what was sent.
    #[test]
    fn a_field_redaction_would_change_is_left_out() {
        for service in [
            "s3cret-backup.service".to_owned(),
            "api_key=AKIAABCDEFGHIJKLMNOP".into(),
            "two\nlines".into(),
            "x".repeat(FIELD_MAX_BYTES + 1),
        ] {
            let mut context = full();
            context.service = Some(service);
            let sent = context.bounded(&Redactor::new(["s3cret".to_owned()]), hidden);
            assert_eq!(sent.fields(), [("System", "Linux"), ("Window", "files")]);
        }
    }

    /// The block holds at most 2 KiB, with every field at its longest and also when JSON escapes
    /// double it.
    #[test]
    fn the_block_holds_at_most_two_kib() {
        for longest in ["d", "\""] {
            let longest = Some(longest.repeat(FIELD_MAX_BYTES));
            let context = Context {
                place: Some("this WSL distribution".into()),
                system: longest.clone(),
                window: longest.clone(),
                service: longest,
                accounts: Some(Vec::new()),
                ..Context::default()
            };
            let sent = context.clone().bounded(&Redactor::new([]), hidden);
            assert!(sent.text().len() <= MAX_BYTES);
            assert_eq!(sent.fields(), context.fields(), "all four fit");
        }
    }

    /// A message read back from the runtime's history is the person's text and the block, again.
    #[test]
    fn a_message_splits_into_text_and_block() {
        let context = Context {
            accounts: None,
            ..full()
        };
        let message = format!("Why is nginx down?\n{}", context.text());
        assert_eq!(split(&message), ("Why is nginx down?", Some(context)));
        assert_eq!(split("plain"), ("plain", None));
        let broken = format!("hi\n{HEADER}\nnot json");
        assert_eq!(split(&broken), (broken.as_str(), None));
    }
}
