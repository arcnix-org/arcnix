//! Text that the runtime would run as a command.
//!
//! When a turn's text, trimmed, begins with `/`, the runtime runs it as a slash command and never
//! calls the model: `/clear` erases the conversation's history, and any other such text gets a
//! canned reply (design: Turns; decision 9; M0 C12.7). Arcnix never sends such text as it is. Until
//! decision 9 is made, it refuses it and the text stays in the composer as a draft. The proposed
//! alternative escapes it with an invisible U+2060 WORD JOINER, which the runtime's trim keeps.
use std::borrow::Cow;
use std::fmt;

/// The character that escapes a leading `/`.
pub const ESCAPE: char = '\u{2060}';

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SlashPolicy {
    /// Refuse the text, with an explanation (the default until decision 9 is made).
    #[default]
    Refuse,
    /// Send it after an invisible word joiner, so it reaches the model as text.
    Escape,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WouldRunCommand;
impl fmt::Display for WouldRunCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "text that begins with / would run a copilot runtime command, so it was not sent",
        )
    }
}
impl std::error::Error for WouldRunCommand {}

/// Whether the runtime would treat `text` as a command.
pub fn runs_as_command(text: &str) -> bool {
    text.trim_start().starts_with('/')
}

/// The text to send under `policy`.
pub fn guard_text(text: &str, policy: SlashPolicy) -> Result<Cow<'_, str>, WouldRunCommand> {
    if !runs_as_command(text) {
        return Ok(Cow::Borrowed(text));
    }
    match policy {
        SlashPolicy::Refuse => Err(WouldRunCommand),
        SlashPolicy::Escape => Ok(Cow::Owned(format!("{ESCAPE}{text}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_beginning_with_a_slash_is_refused_by_default() {
        for text in [
            "/clear",
            "/new",
            "  /var/log/nginx/error.log shows 502 errors",
            "\n\t/help",
        ] {
            assert_eq!(
                guard_text(text, SlashPolicy::default()),
                Err(WouldRunCommand),
                "{text:?}"
            );
        }
    }

    #[test]
    fn other_text_is_sent_unchanged() {
        for text in ["check /var/log", "a/b", "", "   ", "why does /clear exist?"] {
            assert_eq!(
                guard_text(text, SlashPolicy::Refuse),
                Ok(Cow::Borrowed(text))
            );
            assert_eq!(
                guard_text(text, SlashPolicy::Escape),
                Ok(Cow::Borrowed(text))
            );
        }
    }

    #[test]
    fn the_escape_survives_the_runtime_trim() {
        let sent = guard_text("/clear", SlashPolicy::Escape).unwrap();
        assert_eq!(sent, "\u{2060}/clear");
        assert!(!runs_as_command(&sent));
        assert_eq!(sent.trim(), sent, "the word joiner is not whitespace");
    }
}
