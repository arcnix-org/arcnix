//! Glitty palette and OSC color replies for raw transport tests.
use std::time::{Duration, Instant};

use arcnix_core::desktop::server_apps::TerminalPalette;

/// The colours a session shows, as red, green and blue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Colors {
    pub(crate) foreground: [u8; 3],
    pub(crate) background: [u8; 3],
}

impl Colors {
    /// The same as in `terminal.js`, which a test compares.
    pub(crate) fn of(palette: TerminalPalette, dark: bool) -> Self {
        let (foreground, background) = match (palette, dark) {
            (TerminalPalette::Arcnix, false) => ([0x25, 0x33, 0x41], [0xed, 0xf1, 0xf5]),
            (TerminalPalette::Arcnix, true) => ([0xdc, 0xe4, 0xec], [0x19, 0x21, 0x2b]),
            (TerminalPalette::Solarized, false) => ([0x65, 0x7b, 0x83], [0xfd, 0xf6, 0xe3]),
            (TerminalPalette::Solarized, true) => ([0x83, 0x94, 0x96], [0x00, 0x2b, 0x36]),
        };
        Self {
            foreground,
            background,
        }
    }

    /// Cursor, selection background and selection text in the Glitty theme.
    #[cfg(any(test, all(windows, feature = "native-desktop")))]
    pub(crate) fn interaction(palette: TerminalPalette, dark: bool) -> [&'static str; 3] {
        match (palette, dark) {
            (TerminalPalette::Arcnix, false) => ["#245e94", "#38628a", "#ffffff"],
            (TerminalPalette::Arcnix, true) => ["#8cc4ff", "#8cb8dd", "#102334"],
            (TerminalPalette::Solarized, false) => ["#586e75", "#526d73", "#fffdf6"],
            (TerminalPalette::Solarized, true) => ["#93a1a1", "#aabbbb", "#002b36"],
        }
    }

    pub(super) fn palette(self) -> glitty_core::theme::Palette {
        let slots: [u32; 16] = match self.background {
            [0x19, 0x21, 0x2b] => [
                0x323e4c, 0xee8080, 0x87c997, 0xdfbc76, 0x81ade3, 0xc799d4, 0x79c4ca, 0xc1ccd6,
                0x8796a6, 0xffa2a0, 0xa7deb1, 0xf3d49a, 0xa4caff, 0xdfb6e9, 0x9adee2, 0xedf3fa,
            ],
            [0xed, 0xf1, 0xf5] => [
                0x283340, 0xa23435, 0x286438, 0x805711, 0x275f9e, 0x823e88, 0x216771, 0xa8b1ba,
                0x526170, 0xb4323a, 0x237545, 0x916415, 0x256db3, 0x954b9b, 0x147484, 0xdce2e8,
            ],
            _ => [
                0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xeee8d5,
                0x002b36, 0xcb4b16, 0x586e75, 0x657b83, 0x839496, 0x6c71c4, 0x93a1a1, 0xfdf6e3,
            ],
        };
        glitty_core::theme::Palette {
            foreground: self.foreground,
            background: self.background,
            ansi: slots.map(|v| {
                let [_, r, g, b] = v.to_be_bytes();
                [r, g, b]
            }),
            ..Default::default()
        }
    }

    /// The answer, in xterm's words.
    pub(super) fn answer(self, question: Question) -> String {
        let (code, [r, g, b]) = match question {
            Question::Foreground => (10, self.foreground),
            Question::Background => (11, self.background),
        };
        format!("\x1b]{code};rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}\x1b\\")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Question {
    Foreground,
    Background,
}

/// What the output read so far, from an ESC on, can be.
enum Seen {
    /// The start of a question.
    Start,
    Question(Question),
    /// A colour being set, or several questions in one.
    Other,
    /// Nothing of this.
    Unrelated,
}

fn seen(bytes: &[u8]) -> Seen {
    const OPEN: &[u8] = b"\x1b]1";
    if bytes.len() <= OPEN.len() {
        return if OPEN.starts_with(bytes) {
            Seen::Start
        } else {
            Seen::Unrelated
        };
    }
    let Some(rest) = bytes.strip_prefix(OPEN) else {
        return Seen::Unrelated;
    };
    let question = match rest[0] {
        b'0' => Question::Foreground,
        b'1' => Question::Background,
        _ => return Seen::Unrelated,
    };
    match &rest[1..] {
        b"" | b";" | b";?" | b";?\x1b" => Seen::Start,
        b";?\x07" | b";?\x1b\\" => Seen::Question(question),
        // Ended by an ESC that starts something else.
        [b';', b'?', 0x1b, ..] => Seen::Unrelated,
        [b';', ..] => Seen::Other,
        _ => Seen::Unrelated,
    }
}

/// How long the start of a question at the end of the output waits for the rest.
const HOLD: Duration = Duration::from_millis(50);

/// Finds the questions in one session's output, however it is split.
#[derive(Default)]
pub(super) struct Questions {
    /// The output from the last ESC on, while it can still become a question.
    start: Vec<u8>,
    /// How much of it went on to xterm already.
    sent: usize,
    since: Option<Instant>,
    /// A program set a colour, which only xterm knows.
    set: bool,
}

impl Questions {
    /// The part of `output` for xterm. `answer` says whether it answered a question.
    pub(super) fn read(
        &mut self,
        output: &[u8],
        now: Instant,
        mut answer: impl FnMut(Question) -> bool,
    ) -> Vec<u8> {
        let mut shown = Vec::with_capacity(output.len() + self.start.len());
        for &byte in output {
            if self.start.is_empty() && byte != 0x1b {
                shown.push(byte);
                continue;
            }
            self.start.push(byte);
            match seen(&self.start) {
                Seen::Start => {}
                Seen::Question(question) => {
                    if self.sent == 0 && !self.set && answer(question) {
                        // The question also ended any sequence it interrupted, and so does this.
                        shown.extend_from_slice(b"\x1b\\");
                        self.start.clear();
                    } else {
                        self.give_up(self.start.len(), &mut shown);
                    }
                }
                Seen::Other => {
                    self.set = true;
                    self.restart(&mut shown);
                }
                Seen::Unrelated => self.restart(&mut shown),
            }
        }
        if self.start.is_empty() {
            self.since = None;
        } else if !output.is_empty() {
            self.since = Some(now);
        }
        shown
    }

    /// What was held back for too long, or all of it when the session ends.
    pub(super) fn release(&mut self, now: Instant, ended: bool) -> Vec<u8> {
        let due = |since: Instant| now.saturating_duration_since(since) >= HOLD;
        if !ended && !self.since.is_some_and(due) {
            return Vec::new();
        }
        let held = self.start[self.sent..].to_vec();
        self.sent = self.start.len();
        held
    }

    /// Not a question. A later ESC in it can still start one.
    fn restart(&mut self, shown: &mut Vec<u8>) {
        let from = self.start[1..].iter().rposition(|byte| *byte == 0x1b);
        let from = from
            .map(|at| at + 1)
            .filter(|at| matches!(seen(&self.start[*at..]), Seen::Start));
        self.give_up(from.unwrap_or(self.start.len()), shown);
    }

    fn give_up(&mut self, count: usize, shown: &mut Vec<u8>) {
        shown.extend_from_slice(&self.start[self.sent.min(count)..count]);
        self.start.drain(..count);
        self.sent = self.sent.saturating_sub(count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASKED: &[u8] = b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\";

    /// What xterm gets of `parts`, and what was answered.
    fn read(questions: &mut Questions, parts: &[&[u8]]) -> (Vec<u8>, Vec<Question>) {
        let (mut shown, mut answered) = (Vec::new(), Vec::new());
        for part in parts {
            shown.extend(questions.read(part, Instant::now(), |question| {
                answered.push(question);
                true
            }));
        }
        (shown, answered)
    }

    #[test]
    fn both_questions_are_answered_once_however_they_are_split() {
        use Question::{Background, Foreground};
        let whole = [b"a".as_slice(), ASKED, b"\x1b[0mb\x1b]10;?\x07"].concat();
        for size in 1..=whole.len() {
            let parts: Vec<&[u8]> = whole.chunks(size).collect();
            let (shown, answered) = read(&mut Questions::default(), &parts);
            assert_eq!(answered, [Foreground, Background, Foreground], "{size}");
            assert_eq!(shown, b"a\x1b\\\x1b\\\x1b[0mb\x1b\\", "{size}");
        }
    }

    /// Everything else reaches xterm byte for byte, split anywhere, also the text of an answer.
    #[test]
    fn other_output_is_not_changed() {
        for output in [
            b"10;rgb:2525/3333/4141 ]11;?\x07".as_slice(),
            b"\x1b]0;title\x07\x1b]104\x07\x1b]110\x07\x1b]12;?\x07\x1b]1;?\x07",
            b"\x1b]10;rgb:1/2/3\x1b\\\x1b]10;?;?\x07",
            b"\x1b\x1b\x1b[31m\x1b]1\x1b]\x1b]10\x1b[m",
            "中文\x1b]7;file:///tmp\x07🙂".as_bytes(),
            b"\x1b]10;?\x1b[31m",
        ] {
            for size in 1..=output.len() {
                let parts: Vec<&[u8]> = output.chunks(size).collect();
                let mut questions = Questions::default();
                let (mut shown, answered) = read(&mut questions, &parts);
                shown.extend(questions.release(Instant::now(), true));
                assert_eq!((shown.as_slice(), answered.len()), (output, 0), "{size}");
            }
        }
    }

    /// xterm answers what cannot be answered here, and everything after a program set a colour.
    #[test]
    fn a_question_not_answered_here_goes_on_to_xterm() {
        let shown = Questions::default().read(ASKED, Instant::now(), |_| false);
        assert_eq!(shown, ASKED);
        for set in [b"\x1b]11;#102030\x07".as_slice(), b"\x1b]10;?;#fff\x07"] {
            let output = [set, ASKED].concat();
            let (shown, answered) = read(&mut Questions::default(), &[&output]);
            assert_eq!((shown, answered.len()), (output, 0));
        }
    }

    /// Output never waits for long, and a question xterm got a part of is xterm's.
    #[test]
    fn a_started_question_is_not_held_back_for_long() {
        let (mut questions, now) = (Questions::default(), Instant::now());
        let mut answered = 0;
        let mut answer = |_| {
            answered += 1;
            true
        };
        assert_eq!(questions.read(b"a\x1b]10", now, &mut answer), b"a");
        assert!(questions.release(now, false).is_empty());
        assert_eq!(questions.release(now + HOLD, false), b"\x1b]10");
        assert!(questions.release(now + HOLD * 2, false).is_empty());
        assert_eq!(questions.read(b";?\x07b", now, &mut answer), b";?\x07b");
        assert_eq!(questions.read(ASKED, now, &mut answer), b"\x1b\\\x1b\\");
        assert_eq!(answered, 2);
    }

    /// The colours are the ones `terminal.js` gives xterm.
    #[test]
    fn the_colors_are_those_of_the_page() {
        let script = include_str!("../../assets/terminal.js");
        for (palette, from) in [
            (TerminalPalette::Arcnix, "const palettes = {"),
            (TerminalPalette::Solarized, "const solarized = {"),
        ] {
            let (_, themes) = script.split_once(from).unwrap();
            for (dark, theme) in [(false, "light: {"), (true, "dark: {")] {
                let (_, theme) = themes.split_once(theme).unwrap();
                let color = |name: &str| {
                    let (_, value) = theme.split_once(&format!("{name}:'#")).unwrap();
                    [0, 2, 4].map(|at| u8::from_str_radix(&value[at..at + 2], 16).unwrap())
                };
                for (name, expected) in ["cursor", "selectionBackground", "selectionForeground"]
                    .into_iter()
                    .zip(Colors::interaction(palette, dark))
                {
                    assert!(
                        theme
                            .split('}')
                            .next()
                            .unwrap()
                            .contains(&format!("{name}:'{expected}'"))
                    );
                }
                let shown = Colors {
                    foreground: color("foreground"),
                    background: color("background"),
                };
                assert_eq!(Colors::of(palette, dark), shown, "{palette:?} {dark}");
            }
        }
        let light = Colors::of(TerminalPalette::Arcnix, false);
        let answer = light.answer(Question::Foreground) + &light.answer(Question::Background);
        let xterm = "\x1b]10;rgb:2525/3333/4141\x1b\\\x1b]11;rgb:eded/f1f1/f5f5\x1b\\";
        assert_eq!(answer, xterm);
    }
}
