//! Attachments (design: Context and attachments; Entry points): content the person adds to a
//! message with Ask Copilot, which is their consent for that exact, redacted item.
//!
//! - An attachment is redacted when it is made, with the secrets of the server's live connection
//!   and the pattern rules, and its chip previews exactly what is sent. The worker redacts it again
//!   when it is sent, and sends nothing without a live connection to redact with.
//! - One that cannot be sent whole is cut, and says so, to the person and to the model; one that
//!   cannot be sent at all is skipped, and says why. Nothing is shortened silently.
//! - It is made for one server identity and one recipient. Sent for another, it is refused; the
//!   panel drops it when the recipient changes.
//! - It goes in the turn's input after the person's text and before the context block, as its own
//!   text item, and is read back from the runtime as a chip under the message.
//! - Names and paths in an attachment are sent as previewed, whatever the names switch says
//!   (design: Names and paths).
use serde::{Deserialize, Serialize};

use super::redaction::Redactor;
use super::servers::Identity;

/// The most bytes of one attachment's content that are sent; more is cut.
pub const MAX_BYTES: usize = 64 * 1024;
/// The most attachments one message carries.
pub const MAX_PER_MESSAGE: usize = 8;
/// The first line of an attachment as sent, so the model knows the person added it, and so it is
/// found again in a transcript.
pub const HEADER: &str = "[Arcnix attachment, added by the person:";

/// The label of command output that may not be all there is: the command's outcome is unknown, or
/// not all of it arrived. The model gets it, and it stays on the chip of the sent message.
pub const MAY_BE_INCOMPLETE: &str = "may be incomplete";

/// Where an attachment came from: the design's Ask Copilot entry points.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A terminal selection.
    TerminalSelection,
    /// The file open in the editor (the toolkit cannot read a text field's selection).
    Editor,
    /// The log lines the Logs view shows.
    Logs,
    /// A row of the Services list.
    Service,
    /// A Files entry: the file's content.
    File,
    /// What a command the copilot asked for printed (M2b). It stays in Arcnix until the person
    /// attaches it.
    CommandOutput,
}

impl Source {
    /// How the chip and the model name it (an English source string).
    pub fn name(self) -> &'static str {
        match self {
            Self::TerminalSelection => "Terminal selection",
            Self::Editor => "Editor",
            Self::Logs => "Logs",
            Self::Service => "Service row",
            Self::File => "File",
            Self::CommandOutput => "Command output",
        }
    }
}

/// An attachment as its chip shows it and as it is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub source: Source,
    /// What it is: a file's path, a unit's name, the editor's file. Redacted like the content.
    pub label: String,
    /// What is sent: redacted, and cut if it had to be. Empty when skipped.
    pub content: String,
    pub redactions: usize,
    /// The bytes of the redacted content before it was cut, when it was.
    pub cut_from: Option<usize>,
    /// The lines of the redacted content before it was cut, as its chip counts them; none when
    /// skipped.
    pub lines: usize,
    /// Why nothing of it is sent, when nothing is.
    pub skipped: Option<String>,
    /// What it was made for: the server's identity and the recipient shown.
    pub identity: Identity,
    pub recipient: String,
}

/// What a sent attachment leaves in the transcript, for its chip under the message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sent {
    pub source: Source,
    pub label: String,
    pub cut: bool,
}

#[derive(Serialize, Deserialize)]
struct Meta {
    source: Source,
    label: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cut: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    redacted: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl Attachment {
    /// Redacts `raw` whole with `redactor`, then cuts it to [`MAX_BYTES`] at a line break where it
    /// can, at a character boundary otherwise.
    pub fn prepare(
        source: Source,
        label: &str,
        raw: &str,
        redactor: &Redactor,
        identity: Identity,
        recipient: &str,
    ) -> Self {
        let (label, label_redactions) = redactor.text(label);
        let (content, redactions) = redactor.text(raw);
        let lines = content.lines().count();
        let (content, cut_from) = if content.len() > MAX_BYTES {
            let mut end = MAX_BYTES;
            while !content.is_char_boundary(end) {
                end -= 1;
            }
            let end = content[..end].rfind('\n').map_or(end, |at| at + 1);
            (content[..end].to_owned(), Some(content.len()))
        } else {
            (content, None)
        };
        let skipped = content
            .trim()
            .is_empty()
            .then(|| "There is nothing to send.".to_owned());
        Self {
            source,
            label,
            content: if skipped.is_some() {
                String::new()
            } else {
                content
            },
            redactions: redactions + label_redactions,
            cut_from,
            lines: if skipped.is_some() { 0 } else { lines },
            skipped,
            identity,
            recipient: recipient.to_owned(),
        }
    }

    /// An attachment that sends nothing, and why.
    pub fn skipped(
        source: Source,
        label: &str,
        reason: &str,
        redactor: &Redactor,
        identity: Identity,
        recipient: &str,
    ) -> Self {
        Self {
            source,
            label: redactor.text(label).0,
            content: String::new(),
            redactions: 0,
            cut_from: None,
            lines: 0,
            skipped: Some(reason.to_owned()),
            identity,
            recipient: recipient.to_owned(),
        }
    }

    /// Redacted again with `redactor` (the live connection's secrets when it is sent): never
    /// more than the preview, possibly less.
    pub fn redacted_again(mut self, redactor: &Redactor) -> Self {
        let (content, found) = redactor.text(&self.content);
        let (label, found_in_label) = redactor.text(&self.label);
        self.content = content;
        self.label = label;
        self.redactions += found + found_in_label;
        self
    }

    /// The text item it is sent as: a header line with what it is, then its content. `None`
    /// when skipped.
    pub fn text(&self) -> Option<String> {
        if self.skipped.is_some() {
            return None;
        }
        let meta = Meta {
            source: self.source,
            label: self.label.clone(),
            cut: self.cut_from.is_some(),
            redacted: self.redactions,
        };
        let meta = serde_json::to_string(&meta).expect("plain fields");
        let note = match self.cut_from {
            Some(total) => format!(
                "\n[Cut: the first {} of {total} bytes; the rest was not sent.]",
                self.content.len()
            ),
            None => String::new(),
        };
        Some(format!("{HEADER} {meta}]\n{}{note}", self.content))
    }

    pub fn sent(&self) -> Sent {
        Sent {
            source: self.source,
            label: self.label.clone(),
            cut: self.cut_from.is_some(),
        }
    }
}

/// The person's text of a message read back from the runtime, without the attachments after it,
/// and those attachments. The runtime joins a turn's text items with line breaks.
pub fn split(message: &str) -> (&str, Vec<Sent>) {
    let Some(first) = message.find(HEADER) else {
        return (message, Vec::new());
    };
    let mut sent = Vec::new();
    let mut rest = &message[first..];
    loop {
        let line_end = rest.find('\n').unwrap_or(rest.len());
        let meta = rest[HEADER.len()..line_end]
            .trim()
            .strip_suffix(']')
            .and_then(|json| serde_json::from_str::<Meta>(json).ok());
        if let Some(meta) = meta {
            sent.push(Sent {
                source: meta.source,
                label: meta.label,
                cut: meta.cut,
            });
        }
        match rest[HEADER.len()..].find(HEADER) {
            Some(next) => rest = &rest[HEADER.len() + next..],
            None => break,
        }
    }
    (message[..first].trim_end(), sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> Identity {
        serde_json::from_value(serde_json::json!("sha256:a")).unwrap()
    }

    #[test]
    fn an_attachment_is_redacted_cut_and_said_so() {
        let redactor = Redactor::new(["hunter2".to_owned()]);
        let raw = "login hunter2\npassword=Sw0rdfish\nplain line\n";
        let attached = Attachment::prepare(
            Source::TerminalSelection,
            "Terminal selection",
            raw,
            &redactor,
            identity(),
            "r",
        );
        assert!(!attached.content.contains("hunter2") && !attached.content.contains("Sw0rdfish"));
        assert_eq!(attached.redactions, 2);
        assert_eq!(attached.cut_from, None);
        let text = attached.text().unwrap();
        assert!(
            text.starts_with(HEADER) && text.contains("plain line"),
            "{text}"
        );
        assert!(!text.contains("[Cut"));

        let long = "0123456789abcdef\n".repeat(MAX_BYTES / 17 + 100);
        let cut = Attachment::prepare(
            Source::File,
            "/srv/a.log",
            &long,
            &redactor,
            identity(),
            "r",
        );
        assert!(cut.content.len() <= MAX_BYTES && cut.content.ends_with('\n'));
        assert_eq!(cut.cut_from, Some(long.len()));
        let text = cut.text().unwrap();
        assert!(text.ends_with(&format!(
            "[Cut: the first {} of {} bytes; the rest was not sent.]",
            cut.content.len(),
            long.len()
        )));

        let label = Attachment::prepare(
            Source::File,
            "/home/hunter2/notes",
            "x",
            &redactor,
            identity(),
            "r",
        );
        assert_eq!(label.label, "/home/[redacted:known]/notes");

        let empty =
            Attachment::prepare(Source::Logs, "Log line", "  \n", &redactor, identity(), "r");
        assert!(empty.skipped.is_some() && empty.text().is_none());
        let skipped = Attachment::skipped(
            Source::File,
            "/etc/shadow",
            "Arcnix never sends this file.",
            &redactor,
            identity(),
            "r",
        );
        assert_eq!(skipped.text(), None);
    }

    #[test]
    fn attachments_come_apart_from_the_message_again() {
        let redactor = Redactor::new([]);
        let a = Attachment::prepare(
            Source::Logs,
            "Log line",
            "nginx: bind() failed",
            &redactor,
            identity(),
            "r",
        );
        let b = Attachment::prepare(
            Source::Service,
            "nginx.service",
            "nginx.service failed",
            &redactor,
            identity(),
            "r",
        );
        let joined = format!("Why?\n{}\n{}", a.text().unwrap(), b.text().unwrap());
        let (text, sent) = split(&joined);
        assert_eq!(text, "Why?");
        assert_eq!(sent, [a.sent(), b.sent()]);
        assert_eq!(split("Just text"), ("Just text", Vec::new()));
    }

    #[test]
    fn sending_redacts_again_and_never_adds() {
        let attached = Attachment::prepare(
            Source::Editor,
            "/srv/app.conf",
            "token for svc: n3w-s3cret",
            &Redactor::new([]),
            identity(),
            "r",
        );
        let again = attached
            .clone()
            .redacted_again(&Redactor::new(["n3w-s3cret".to_owned()]));
        assert!(!again.content.contains("n3w-s3cret"));
        assert_eq!(again.redactions, attached.redactions + 1);
    }
}
