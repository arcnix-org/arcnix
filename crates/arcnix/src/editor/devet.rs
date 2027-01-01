//! Arcnix owns file capabilities and encoding. Devet owns LF text, revisions and syntax.
use devet_editor::kernel::Editor;
use devet_editor::model::Tabs;

pub(super) struct Buffer {
    tabs: Tabs,
    kernel: Editor,
    selection: (u64, usize, usize),
    viewport: (usize, usize),
}

impl Clone for Buffer {
    fn clone(&self) -> Self {
        let doc = &self.tabs.docs[0];
        let mut copy = Self::open(
            doc.path
                .as_deref()
                .unwrap_or_else(|| std::path::Path::new(""))
                .to_string_lossy()
                .as_ref(),
            &doc.original(),
        );
        copy.replace(&doc.text).expect("current document is valid");
        copy.viewport = self.viewport;
        copy
    }
}

impl Buffer {
    pub fn open(path: &str, text: &str) -> Self {
        let mut tabs = Tabs::default();
        tabs.open(path.into(), text.to_owned());
        Self {
            tabs,
            kernel: Editor::default(),
            selection: (0, 0, 0),
            viewport: (0, 64),
        }
    }

    pub fn text(&self) -> &str {
        &self.tabs.docs[0].text
    }

    pub fn replace(&mut self, value: &str) -> Result<bool, String> {
        let doc = &self.tabs.docs[0];
        let old = &doc.text;
        if old == value {
            return Ok(doc.dirty());
        }
        // Compute a single replacement without splitting a surrogate pair.
        let prefix = old
            .chars()
            .zip(value.chars())
            .take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8())
            .sum::<usize>();
        let suffix = old[prefix..]
            .chars()
            .rev()
            .zip(value[prefix..].chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8())
            .sum::<usize>();
        let range = prefix..old.len() - suffix;
        let end = value.len() - suffix;
        let doc = &mut self.tabs.docs[0];
        self.kernel.set_head(prefix, false);
        self.kernel.set_head(range.end, true);
        self.kernel
            .replace_and_select(doc, range, value[prefix..end].to_owned(), end..end);
        if doc.text != value {
            return Err("Devet rejected the edit".into());
        }
        doc.take_line_edits();
        Ok(doc.dirty())
    }

    pub fn saved(&mut self, path: &str) {
        self.tabs.saved(self.tabs.docs[0].id, path.into());
    }

    pub fn command(&mut self, op: &str, query: &str, position: usize) -> bool {
        let doc = &mut self.tabs.docs[0];
        match op {
            "undo" => self.kernel.undo(doc),
            "redo" => self.kernel.redo(doc),
            "find" | "previous" => {
                let mut units = 0;
                let at = doc
                    .text
                    .char_indices()
                    .find_map(|(i, c)| {
                        units += c.len_utf16();
                        (units > position).then_some(i)
                    })
                    .unwrap_or(doc.text.len());
                self.kernel.set_head(at, false);
                if !self.kernel.find(doc, query, op == "previous") {
                    return doc.dirty();
                }
            }
            _ => return doc.dirty(),
        }
        let offset = |byte| doc.text[..byte].encode_utf16().count();
        self.selection = (
            self.selection.0 + 1,
            offset(self.kernel.anchor),
            offset(self.kernel.head),
        );
        doc.take_line_edits();
        doc.dirty()
    }

    pub fn reveal(&mut self, range: std::ops::Range<usize>) {
        let text = self.text();
        if text.get(range.clone()).is_some() {
            let start = text[..range.start].encode_utf16().count();
            let end = start + text[range.clone()].encode_utf16().count();
            self.kernel.set_head(range.start, false);
            self.kernel.set_head(range.end, true);
            self.selection = (self.selection.0 + 1, start, end);
        }
    }

    pub fn show(&mut self, first: usize, end: usize) {
        self.viewport = (first, end.min(first.saturating_add(512)));
    }

    pub fn syntax(&self) -> String {
        let doc = &self.tabs.docs[0];
        let (first, end) = self.viewport;
        let mut rows = vec![];
        let mut at = 0;
        let mut budget = 65536;
        for (index, line) in doc.text.split('\n').enumerate().take(end) {
            if index >= first {
                if line.len() > budget || line.len() > 16000 {
                    break;
                }
                budget -= line.len();
                let syntax = doc.line_syntax(at);
                let mut tokens = vec![];
                let mut start = 0;
                for (range, kind) in syntax.tokens.iter() {
                    if range.start > start {
                        tokens.push(("tok-plain", &line[start..range.start]));
                    }
                    tokens.push((*kind, &line[range.clone()]));
                    start = range.end;
                }
                if start < line.len() {
                    tokens.push(("tok-plain", &line[start..]));
                }
                rows.push(tokens);
            }
            at += line.len() + 1;
        }
        serde_json::to_string(&(&doc.language, first, rows, self.selection)).unwrap()
    }
}

#[test]
fn unicode_edits_keep_multiline_syntax_and_dirty_state() {
    let original = "/* 开始\n🦀 */\nfn main() {}";
    let mut b = Buffer::open("a.rs", original);
    assert!(b.replace("/* 开始\n😃 */\nfn main() {}").unwrap());
    b.show(1, 3);
    let syntax = b.syntax();
    assert!(
        syntax.contains("tok-comment") && syntax.contains("tok-keyword"),
        "{syntax}"
    );
    assert!(b.clone().replace(original).is_ok());
    assert!(!b.replace(original).unwrap());
}

#[test]
fn history_survives_save_and_find_maps_utf16() {
    let mut buffer = Buffer::open("example.rs", "🦀 test");
    assert!(buffer.replace("🦀 test!").unwrap());
    buffer.saved("example.rs");
    assert!(buffer.command("undo", "", 0));
    assert_eq!(buffer.text(), "🦀 test");
    assert!(!buffer.command("redo", "", 0));
    assert_eq!(buffer.text(), "🦀 test!");
    buffer.command("find", "test", 0);
    assert_eq!(buffer.selection, (3, 3, 7));
}
