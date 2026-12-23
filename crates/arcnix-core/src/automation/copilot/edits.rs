//! File edits the copilot proposes (design: File edits; M2c): from the passages it names to the
//! exact change the person reviews.
//!
//! - **The real file decides.** The model saw at most a redacted excerpt. Arcnix reads the whole
//!   file again, checks it is the version the model read, and finds every passage in the real text.
//!   A passage that is not there exactly once is refused, so what a partial or redacted view
//!   suggests never turns into a change.
//! - **The diff is the change.** [`plan`] makes the new content and its diff together, from the
//!   real text, and the digest the person approves covers both. A change too large to show whole is
//!   refused, never cut. Characters a screen would hide or reorder are shown by their code.
//! - **What the model is told.** Which passage failed, or why, is not said: only that the edit does
//!   not fit. It learns nothing of text it was not given.
use std::fmt;
use std::ops::Range;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::canonical::{canonical, digest};
use super::executor::Kind;
use super::server_tools::version_token;
use crate::files::text_files::{Document, Version};

/// The most a diff shows, in bytes and in lines. A change with more is refused.
pub const DIFF_MAX_BYTES: usize = 256 * 1024;
pub const DIFF_MAX_LINES: usize = 4_000;
/// Unchanged lines around each change.
const CONTEXT: usize = 3;
/// How the redactor marks what it hid (see [`super::redaction`]).
const REDACTED: &str = "[redacted";

/// One edit of a call: a passage of the current text, and what takes its place.
#[derive(Clone, PartialEq, Eq)]
pub struct Edit {
    pub current: String,
    pub replacement: String,
}
impl fmt::Debug for Edit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (current, replacement) = (self.current.len(), self.replacement.len());
        write!(f, "Edit({current} -> {replacement} bytes)")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tag {
    Same,
    Removed,
    Added,
}

/// One line of the diff.
#[derive(Clone, PartialEq, Eq)]
pub struct Line {
    pub tag: Tag,
    /// Its number in the file as it is, unless added, and in the file as it would be, unless
    /// removed. From 1.
    pub old: Option<usize>,
    pub new: Option<usize>,
    /// Its text, without its line break and with hidden characters shown by their code.
    pub text: String,
    /// Whether it has no line break: the last line of a file that does not end with one.
    pub unended: bool,
}

/// An exact change to one file, for the person to review and Arcnix to save.
#[derive(Clone, PartialEq, Eq)]
pub struct Change {
    path: String,
    base: Version,
    result: [u8; 32],
    bytes: Vec<u8>,
    hunks: Vec<Vec<Line>>,
}
impl fmt::Debug for Change {
    /// Never the path or any text: a card may end up in a log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (added, removed) = self.counts();
        write!(f, "Change(+{added} -{removed})")
    }
}

/// What a file is now, beside a change whose outcome is unknown. It describes this moment only: it
/// never says what became of the change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Found {
    /// It matches the approved result.
    Result,
    /// It has the approved content, and not the mode, owner and group from before the edit.
    Content,
    /// It matches the version before the edit.
    Base,
    /// It is something else.
    Other,
    /// It could not be read.
    Unread,
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Change {
    pub fn path(&self) -> &str {
        &self.path
    }
    /// The version it is made for. Any other is left alone.
    pub fn base(&self) -> &Version {
        &self.base
    }
    /// The whole new content, as it is saved.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn hunks(&self) -> &[Vec<Line>] {
        &self.hunks
    }
    /// The lines added and removed.
    pub fn counts(&self) -> (usize, usize) {
        let count = |tag| {
            let lines = self.hunks.iter().flatten();
            lines.filter(|line| line.tag == tag).count()
        };
        (count(Tag::Added), count(Tag::Removed))
    }
    /// What it would do: the file, the version it starts from and the result.
    pub(super) fn effect(&self) -> Value {
        json!([
            self.path,
            hex(&version_digest(&self.base)),
            hex(&self.result)
        ])
    }
    /// All of it, with the diff as it is shown.
    pub(super) fn digest(&self) -> String {
        let shown: Vec<_> = self
            .hunks
            .iter()
            .flatten()
            .map(|line| {
                let tag = match line.tag {
                    Tag::Same => " ",
                    Tag::Removed => "-",
                    Tag::Added => "+",
                };
                json!([tag, line.old, line.new, line.text, line.unended])
            })
            .collect();
        digest(&canonical(&json!([self.effect(), shown])))
    }
    /// What `now` is, beside this change.
    pub fn found(&self, now: &Version) -> Found {
        if now.hash == self.result {
            if now.same_access(&self.base) {
                Found::Result
            } else {
                Found::Content
            }
        } else if *now == self.base {
            Found::Base
        } else {
            Found::Other
        }
    }
}

fn version_digest(version: &Version) -> [u8; 32] {
    let encoded = json!([
        hex(&version.hash),
        version.size,
        version.modified,
        version.mode,
        version.uid,
        version.gid
    ]);
    Sha256::digest(canonical(&encoded).as_bytes()).into()
}

/// The change `edits` make to the file `path`, whose whole content is `raw` at `version`; `token`
/// is the version the model read. Every passage is looked for in the text as it is, before any
/// edit, and two may not overlap.
pub fn plan(
    path: &str,
    token: &str,
    edits: &[Edit],
    raw: String,
    version: &Version,
) -> Result<Change, Kind> {
    let hash: [u8; 32] = Sha256::digest(raw.as_bytes()).into();
    if hash != version.hash || version_token(path, version).as_deref() != Ok(token) {
        return Err(Kind::Conflict);
    }
    let marked = |edit: &Edit| edit.replacement.to_ascii_lowercase().contains(REDACTED);
    if edits.iter().any(marked) {
        return Err(Kind::RedactedText);
    }
    // Passages are matched as the model read them: without the byte order mark, and with plain
    // line feeds. Both are put back.
    let bytes = raw.into_bytes();
    let file = Document::decode(path.to_owned(), bytes, version.modified, version.mode)
        .map_err(|_| Kind::NotText)?;
    let text = file.content.as_str();
    let mut places = Vec::with_capacity(edits.len());
    for edit in edits {
        let place = only(text, &edit.current).ok_or(Kind::NoMatch)?;
        places.push((place, edit.replacement.as_str()));
    }
    places.sort_by_key(|(place, _)| place.start);
    if places.windows(2).any(|two| two[0].0.end > two[1].0.start) {
        return Err(Kind::NoMatch);
    }
    let mut after = String::with_capacity(text.len());
    let mut done = 0;
    for (place, replacement) in places {
        after.push_str(&text[done..place.start]);
        after.push_str(replacement);
        done = place.end;
    }
    after.push_str(&text[done..]);
    if after == text {
        return Err(Kind::InvalidArgs);
    }
    let bytes = file.encode(&after).map_err(|_| Kind::ChangeTooLarge)?;
    Ok(Change {
        path: path.to_owned(),
        base: version.clone(),
        result: Sha256::digest(&bytes).into(),
        bytes,
        hunks: hunks(text, &after).ok_or(Kind::ChangeTooLarge)?,
    })
}

/// Where `passage` is in `text`, if it is there exactly once, overlapping places counted.
fn only(text: &str, passage: &str) -> Option<Range<usize>> {
    let start = text.find(passage)?;
    let next = start + passage.chars().next()?.len_utf8();
    let again = text[next..].contains(passage);
    (!again).then(|| start..start + passage.len())
}

/// The whole diff in groups, or `None` when it is too large to show.
fn hunks(before: &str, after: &str) -> Option<Vec<Vec<Line>>> {
    // Out of time, it finds a longer diff, which is as true.
    let diff = similar::TextDiff::configure()
        .timeout(std::time::Duration::from_millis(200))
        .diff_lines(before, after);
    let (mut bytes, mut count) = (0, 0);
    let mut hunks = Vec::new();
    for group in diff.grouped_ops(CONTEXT) {
        let mut lines = Vec::new();
        for change in group.iter().flat_map(|op| diff.iter_changes(op)) {
            let text = change.value();
            bytes += text.len();
            count += 1;
            if bytes > DIFF_MAX_BYTES || count > DIFF_MAX_LINES {
                return None;
            }
            lines.push(Line {
                tag: match change.tag() {
                    similar::ChangeTag::Equal => Tag::Same,
                    similar::ChangeTag::Delete => Tag::Removed,
                    similar::ChangeTag::Insert => Tag::Added,
                },
                old: change.old_index().map(|index| index + 1),
                new: change.new_index().map(|index| index + 1),
                text: visible(text.strip_suffix('\n').unwrap_or(text)),
                unended: !text.ends_with('\n'),
            });
        }
        hunks.push(lines);
    }
    Some(hunks)
}

/// How [`visible`] begins a code. It stands for nothing else there: where the text itself has it,
/// that shows as a code too, so no text can pass for a hidden character or the other way around.
const CODE: char = '⟨';

/// `text` with every character a screen hides, or that reorders what is around it, as its code.
/// Two texts that differ never show the same.
pub fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == CODE || c != '\t' && unseen(c) {
            out.push_str(&format!("⟨U+{:04X}⟩", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    out
}

/// What [`visible`] made, cut into plain text and codes (`true`), for a view that marks the codes.
pub fn codes(shown: &str) -> Vec<(bool, &str)> {
    let mut parts = Vec::new();
    let mut rest = shown;
    while let Some(start) = rest.find(CODE) {
        let (plain, codes) = rest.split_at(start);
        // Codes in a row are one part.
        let mut end = 0;
        while codes[end..].starts_with(CODE) {
            end += codes[end..]
                .find('⟩')
                .map_or(codes.len() - end, |at| at + '⟩'.len_utf8());
        }
        parts.extend([(false, plain), (true, &codes[..end])]);
        rest = &codes[end..];
    }
    parts.push((false, rest));
    parts.retain(|(_, part)| !part.is_empty());
    parts
}

/// Characters that show as nothing or as an ordinary space, or that reorder what is around them.
fn unseen(c: char) -> bool {
    super::args::hidden(c)
        || matches!(c,
            '\u{A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}'
            | '\u{2800}' | '\u{3000}'
            | '\u{13430}'..='\u{1345F}' | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}'
            | '\u{AD}' | '\u{34F}' | '\u{61C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{2028}' | '\u{2029}'
            | '\u{2065}'
            | '\u{206A}'..='\u{206F}'
            | '\u{3164}' | '\u{FFA0}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FFF0}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E0FFF}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::text_files::LIMIT;

    fn version(raw: &str) -> Version {
        Version {
            hash: Sha256::digest(raw.as_bytes()).into(),
            size: raw.len() as u64,
            modified: Some(1_798_000_000),
            mode: 0o640,
            uid: Some(1000),
            gid: Some(1000),
        }
    }
    fn edit(current: &str, replacement: &str) -> Edit {
        Edit {
            current: current.into(),
            replacement: replacement.into(),
        }
    }
    fn change(raw: &str, edits: &[Edit]) -> Result<Change, Kind> {
        let version = version(raw);
        let token = version_token("/f", &version).unwrap();
        plan("/f", &token, edits, raw.to_owned(), &version)
    }
    fn saved(raw: &str, edits: &[Edit]) -> String {
        String::from_utf8(change(raw, edits).unwrap().bytes).unwrap()
    }
    fn diff(change: &Change) -> Vec<String> {
        let lines = change.hunks.iter().flatten();
        lines
            .map(|line| {
                let tag = match line.tag {
                    Tag::Same => ' ',
                    Tag::Removed => '-',
                    Tag::Added => '+',
                };
                let end = if line.unended { "$" } else { "" };
                format!("{tag}{}{end}", line.text)
            })
            .collect()
    }

    #[test]
    fn a_passage_must_be_there_exactly_once() {
        let raw = "a = 1\nb = 1\naaa\n";
        assert_eq!(saved(raw, &[edit("a = 1", "a = 2")]), "a = 2\nb = 1\naaa\n");
        for passage in [
            "= 1",      // twice
            "aa",       // twice, overlapping
            "c = 1",    // not there
            "A = 1",    // another case
            "a = 1 \n", // other white space
        ] {
            let refused = change(raw, &[edit(passage, "x")]);
            assert_eq!(refused.unwrap_err(), Kind::NoMatch, "{passage:?}");
        }
    }

    /// Several edits all speak of the file as it was: none sees what another wrote, their order
    /// does not matter, and two never share text.
    #[test]
    fn edits_apply_to_the_text_as_it_was() {
        let raw = "one\ntwo\nthree\n";
        let swapped = "two\none\nthree\n";
        let mut edits = vec![edit("one\n", "two\n"), edit("two\n", "one\n")];
        assert_eq!(saved(raw, &edits), swapped);
        edits.reverse();
        assert_eq!(saved(raw, &edits), swapped);
        for overlapping in [
            [edit("one\ntwo", "x"), edit("two\nthree", "y")],
            [edit("one\ntwo", "x"), edit("two", "y")],
            [edit("one", "x"), edit("one", "y")],
        ] {
            assert_eq!(change(raw, &overlapping).unwrap_err(), Kind::NoMatch);
        }
        // One edit's result is no place for another.
        let chained = [edit("one", "four"), edit("four", "five")];
        assert_eq!(change(raw, &chained).unwrap_err(), Kind::NoMatch);
        // Changing nothing is no change to approve.
        let nothing = change(raw, &[edit("one", "one")]);
        assert_eq!(nothing.unwrap_err(), Kind::InvalidArgs);
    }

    /// Text the redactor hid is not in the file: it matches nothing, and is never written.
    #[test]
    fn redacted_and_partial_views_change_nothing() {
        let raw = "user = app\npassword = hunter2\nlong line that goes on\n";
        let seen = edit("password = [redacted:password]", "password = x");
        assert_eq!(change(raw, &[seen]).unwrap_err(), Kind::NoMatch);
        for marker in ["[redacted:password]", "[redacted]", "[REDACTED:known]"] {
            let written = edit("user = app", &format!("user = web\npassword = {marker}"));
            assert_eq!(change(raw, &[written]).unwrap_err(), Kind::RedactedText);
        }
        let cut = edit("long line that goes on…", "short");
        assert_eq!(change(raw, &[cut]).unwrap_err(), Kind::NoMatch);
    }

    #[test]
    fn another_version_is_a_conflict() {
        let raw = "a\n";
        let read = version(raw);
        let token = version_token("/f", &read).unwrap();
        let plan = |path: &str, token: &str, raw: &str, version: &Version| {
            plan(path, token, &[edit("a", "b")], raw.into(), version).map(drop)
        };
        assert_eq!(plan("/f", &token, raw, &read), Ok(()));
        // Its content, or only its time, mode or owner.
        let mut touched = read.clone();
        touched.modified = Some(1_798_000_001);
        let mut opened = read.clone();
        opened.mode = 0o644;
        let mut given = read.clone();
        given.uid = Some(0);
        for (raw, now) in [
            ("a\nmore\n", version("a\nmore\n")),
            (raw, touched),
            (raw, opened),
            (raw, given),
        ] {
            assert_eq!(plan("/f", &token, raw, &now), Err(Kind::Conflict));
        }
        assert_eq!(plan("/g", &token, raw, &read), Err(Kind::Conflict));
        // Only the whole token as it was given: not masked, cut, regrouped or in other letters.
        let mut last = token.clone();
        last.pop();
        for other in [
            "v2.00",
            "v2.[hex-redacted]",
            &token[..35],
            &last,
            &token[3..],
            &format!("v2.{}", token[3..].replace('.', "")),
            &token.replace("v2.", "v1."),
            &token.to_uppercase(),
            &format!("{token} "),
        ] {
            assert_eq!(
                plan("/f", other, raw, &read),
                Err(Kind::Conflict),
                "{other}"
            );
        }
        // A content that is not the version's is no file to plan on.
        assert_eq!(plan("/f", &token, "a \n", &read), Err(Kind::Conflict));
    }

    #[test]
    fn a_byte_order_mark_and_windows_line_ends_stay() {
        let raw = "\u{feff}a\r\nb\r\nc\r\n";
        assert_eq!(
            saved(raw, &[edit("a\nb\n", "a\nx\ny\n")]),
            "\u{feff}a\r\nx\r\ny\r\nc\r\n"
        );
        for raw in ["a\r\nb\n", "a\rb\n", "a\0b\n"] {
            let refused = change(raw, &[edit("a", "x")]);
            assert_eq!(refused.unwrap_err(), Kind::NotText, "{raw:?}");
        }
    }

    /// The diff is of the real text: lines the model never saw show as they are around the change,
    /// with both files' line numbers and a missing last line break.
    #[test]
    fn the_diff_is_exactly_the_change() {
        let raw = "1\n2\n3\n4\n5\n6\n7\n8\n9\nend";
        let made = change(raw, &[edit("5\n", "five\nhalf\n"), edit("end", "end\n")]).unwrap();
        assert_eq!(
            diff(&made),
            [
                " 2", " 3", " 4", "-5", "+five", "+half", " 6", " 7", " 8", " 9", "-end$", "+end"
            ]
        );
        assert_eq!(made.counts(), (3, 2));
        let lines: Vec<&Line> = made.hunks.iter().flatten().collect();
        assert_eq!((lines[3].old, lines[3].new), (Some(5), None));
        assert_eq!((lines[5].old, lines[5].new), (None, Some(6)));
        assert_eq!((lines[6].old, lines[6].new), (Some(6), Some(7)));
        // Put back together, the shown lines and the rest are the new file.
        let far = change(&"x\n".repeat(50).replacen("x", "y", 1), &[edit("y", "z")]).unwrap();
        assert_eq!(diff(&far), ["-y", "+z", " x", " x", " x"]);
    }

    /// What a screen would hide or reorder shows by its code, wherever it comes from.
    #[test]
    fn hidden_characters_show() {
        let raw = "ok = 1 \u{202E}# tfel\nkeep\n";
        let made = change(raw, &[edit("keep", "a\u{200B}b\tc\u{1b}[8m\u{AD}")]).unwrap();
        assert_eq!(
            diff(&made),
            [
                " ok = 1 ⟨U+202E⟩# tfel",
                "-keep",
                "+a⟨U+200B⟩b\tc⟨U+001B⟩[8m⟨U+00AD⟩"
            ]
        );
        // What is saved has the characters themselves.
        assert!(
            made.bytes()
                .ends_with("a\u{200B}b\tc\u{1b}[8m\u{AD}\n".as_bytes())
        );
    }

    /// Text that spells a code is not taken for the character, nor the character for the text: the
    /// two have different diffs and different digests.
    #[test]
    fn a_written_code_is_not_a_hidden_character() {
        let (written, hidden) = ("a⟨U+200B⟩b", "a\u{200B}b");
        assert_eq!(visible(hidden), "a⟨U+200B⟩b");
        assert_eq!(visible(written), "a⟨U+27E8⟩U+200B⟩b");
        assert_eq!(visible(&visible(written)), "a⟨U+27E8⟩U+27E8⟩U+200B⟩b");
        let made = |text| change("keep\n", &[edit("keep", text)]).unwrap();
        assert_ne!(diff(&made(written)), diff(&made(hidden)));
        assert_ne!(made(written).digest(), made(hidden).digest());
        // Turning one into the other is a change that shows.
        let turned = change(&format!("{written}\n"), &[edit(written, hidden)]).unwrap();
        assert_eq!(diff(&turned), ["-a⟨U+27E8⟩U+200B⟩b", "+a⟨U+200B⟩b"]);
        assert_eq!(turned.bytes(), format!("{hidden}\n").as_bytes());

        // No two short texts of these characters show the same.
        let parts = ["⟨", "⟩", "U+200B", "U+27E8", "\u{200B}", "\u{A0}", " ", "a"];
        let mut shown = std::collections::HashMap::new();
        for index in 0..parts.len().pow(4) {
            let picked = (0..4).map(|n| parts[index / parts.len().pow(n) % parts.len()]);
            let text: String = picked.collect();
            let before = shown.insert(visible(&text), text.clone());
            assert!(before.is_none_or(|before| before == text), "{text:?}");
        }
    }

    #[test]
    fn a_shown_text_is_cut_into_text_and_codes() {
        for (text, parts) in [
            ("", vec![]),
            ("ab", vec![(false, "ab")]),
            (
                "a\u{200B}\u{200C}b⟨U+200B⟩",
                vec![
                    (false, "a"),
                    (true, "⟨U+200B⟩⟨U+200C⟩"),
                    (false, "b"),
                    (true, "⟨U+27E8⟩"),
                    (false, "U+200B⟩"),
                ],
            ),
        ] {
            assert_eq!(codes(&visible(text)), parts);
        }
        // Not made by `visible`: nothing is lost.
        assert_eq!(codes("a⟨b"), [(false, "a"), (true, "⟨b")]);
    }

    /// Spaces that are not the ordinary one look like it.
    #[test]
    fn other_spaces_show_by_their_code() {
        let shown = visible("a\u{A0}b\u{3000}c\u{2009}d e\tf");
        assert_eq!(shown, "a⟨U+00A0⟩b⟨U+3000⟩c⟨U+2009⟩d e\tf");
    }

    #[test]
    fn what_cannot_be_shown_whole_is_refused() {
        let wide = format!("{}\nend\n", "x".repeat(DIFF_MAX_BYTES));
        let near = change(&wide, &[edit("end", "END")]);
        assert_eq!(near.unwrap_err(), Kind::ChangeTooLarge, "its context too");
        let tall = change("a\n", &[edit("a", &"b\n".repeat(DIFF_MAX_LINES + 1))]);
        assert_eq!(tall.unwrap_err(), Kind::ChangeTooLarge);
        let full = format!("a\n{}", "x\n".repeat(LIMIT / 2 - 1));
        assert_eq!(full.len(), LIMIT);
        assert!(change(&full, &[edit("a", "b")]).is_ok());
        let over = change(&full, &[edit("a", "ab")]);
        assert_eq!(over.unwrap_err(), Kind::ChangeTooLarge);
        assert!(change(&format!("{full}x"), &[edit("a", "b")]).is_err());
    }

    /// Every part of the change is in its digest, and neither it nor its text is in its debug form.
    #[test]
    fn the_digest_covers_the_change_and_debug_shows_none_of_it() {
        let made = change("secret-a\n", &[edit("secret-a", "secret-b")]).unwrap();
        let mut others = vec![made.clone(); 5];
        others[0].path.push('x');
        others[1].base.modified = None;
        others[2].result[0] ^= 1;
        others[3].hunks[0][0].text.push('x');
        others[4].hunks[0][0].unended = true;
        for other in others {
            assert_ne!(other.digest(), made.digest());
        }
        let debug = format!("{made:?} {:?}", edit("secret-a", "secret-b"));
        assert!(
            !debug.contains("secret") && !debug.contains("/f"),
            "{debug}"
        );
    }

    #[test]
    fn what_a_file_is_now_is_told_apart() {
        let made = change("a\n", &[edit("a", "b")]).unwrap();
        assert_eq!(made.found(&version("b\n")), Found::Result);
        assert_eq!(made.found(&version("a\n")), Found::Base);
        assert_eq!(made.found(&version("c\n")), Found::Other);
        // The new content under another mode, owner or group is not the approved result.
        for alter in [
            (|now: &mut Version| now.mode = 0o644) as fn(&mut Version),
            |now| now.uid = Some(0),
            |now| now.gid = Some(0),
            |now| now.gid = None,
        ] {
            let mut now = version("b\n");
            alter(&mut now);
            assert_eq!(made.found(&now), Found::Content);
        }
        // The old text written again is not the version before.
        let mut again = version("a\n");
        again.modified = Some(1_798_000_009);
        assert_eq!(made.found(&again), Found::Other);
    }
}
