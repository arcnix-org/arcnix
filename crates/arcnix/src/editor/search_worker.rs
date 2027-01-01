//! Devet's matcher over the host's existing document capabilities. The UI can
//! only request writes from a reviewed, immutable worker snapshot.
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, ensure};
use arcnix_core::connection::file_capabilities::{DirectoryReader, DocumentReader, DocumentWriter};
use arcnix_core::connection::local_desktop::join;
use arcnix_core::files::text_files::{Document, LIMIT};
use devet_pattern::{Options, Pattern};

const MAX_RESULTS: usize = 1000;
const MAX_FILES: usize = 100;
const MAX_ENTRIES: usize = 20_000;
const MAX_READ: usize = 256 * 1024 * 1024;
pub(super) const MAX_SNAPSHOTS: usize = 16 * 1024 * 1024;

#[derive(Default, Clone)]
pub(super) struct Query {
    pub text: String,
    pub replacement: String,
    pub options: Options,
}

pub(crate) struct Request {
    pub(super) task: Task,
    pub(super) cancel: Arc<AtomicBool>,
}

pub(super) enum Task {
    Find {
        root: String,
        query: Query,
        preview: bool,
        drafts: BTreeMap<String, String>,
    },
    Replace(Arc<Report>, BTreeSet<usize>),
}

pub(crate) enum Outcome {
    Results(Arc<Report>),
    Saved {
        documents: Vec<Document>,
        error: Option<String>,
    },
}

#[derive(Default)]
pub(crate) struct Report {
    pub(super) root: String,
    pub(super) files: Vec<Found>,
    pub(super) count: usize,
    pub(super) skipped: usize,
    pub(super) truncated: bool,
    pub(super) preview: bool,
}

pub(super) struct Found {
    pub original: Document,
    pub changed: Option<String>,
    pub hits: Vec<Hit>,
    pub draft: bool,
}

pub(super) struct Hit {
    pub bytes: Range<usize>,
    pub line: usize,
    pub left: String,
    pub matched: String,
    pub right: String,
    pub replacement: Option<String>,
}

fn short(s: &str) -> String {
    let mut text = s.chars().take(96).collect::<String>().replace('\n', "↵");
    if s.chars().nth(96).is_some() {
        text.push('…');
    }
    text
}

fn preview_hits(
    pattern: &Pattern,
    original: &Document,
    replacement: Option<&str>,
    capacity: usize,
) -> Result<(Vec<Hit>, Option<String>)> {
    let text = &original.content;
    let mut ranges = pattern
        .matches(text)
        .take(capacity + 1)
        .map(|bytes| (bytes, None))
        .collect::<Vec<_>>();
    let changed = if let Some(value) = replacement
        && !ranges.is_empty()
        && ranges.len() <= capacity
    {
        let mut i = 0;
        let (after, _) = pattern
            .replace_recording(text, value, LIMIT, |_, out| {
                ranges[i].1 = Some(out);
                i += 1;
            })
            .map_err(anyhow::Error::msg)?;
        original.encode(&after)?;
        Some(after)
    } else {
        None
    };
    let mut line = 1;
    let mut previous = 0;
    let hits = ranges
        .into_iter()
        .map(|(bytes, out)| {
            line += text[previous..bytes.start]
                .bytes()
                .filter(|b| *b == b'\n')
                .count();
            previous = bytes.start;
            let left = text[..bytes.start]
                .chars()
                .rev()
                .take(10)
                .take_while(|&c| c != '\n')
                .collect::<Vec<_>>();
            let right = text[bytes.end..]
                .chars()
                .take(96)
                .take_while(|&c| c != '\n')
                .collect();
            let replacement = out.map(|range| short(&changed.as_ref().unwrap()[range]));
            Hit {
                left: left.into_iter().rev().collect(),
                matched: short(&text[bytes.clone()]),
                right,
                bytes,
                line,
                replacement,
            }
        })
        .collect();
    Ok((hits, changed))
}

type Check<'a> = &'a dyn Fn() -> Result<()>;

fn scan(
    host: &(impl DirectoryReader + DocumentReader),
    root: String,
    query: Query,
    preview: bool,
    mut drafts: BTreeMap<String, String>,
    check: Check<'_>,
) -> Result<Report> {
    let pattern = Pattern::new(&query.text, query.options).map_err(anyhow::Error::msg)?;
    let mut report = Report {
        root: root.clone(),
        preview,
        ..Default::default()
    };
    let mut queue = vec![(root, 0usize)];
    let mut scanned = 0;
    let mut bytes = 0;
    let mut retained = 0;
    'walk: while let Some((directory, depth)) = queue.pop() {
        check()?;
        let mut listing = match host.list_entries(&directory) {
            Ok(listing) => listing,
            Err(error) if depth == 0 => return Err(error),
            Err(_) => {
                report.skipped += 1;
                continue;
            }
        };
        if depth == 0 {
            ensure!(
                !directory.starts_with('/') || directory == listing.path,
                "Workspace folder changed"
            );
            report.root.clone_from(&listing.path);
        } else if listing.path != directory {
            report.skipped += 1;
            continue;
        }
        report.skipped += listing.skipped_unsupported;
        listing.entries.sort_by(|a, b| a.name.cmp(&b.name));
        for entry in listing.entries {
            check()?;
            scanned += 1;
            if scanned > MAX_ENTRIES {
                report.truncated = true;
                break 'walk;
            }
            if entry.is_symlink
                || matches!(entry.name.as_str(), "" | "." | "..")
                || entry.name.contains(['/', '\\'])
                || entry.path != join(&listing.path, &entry.name)
            {
                report.skipped += 1;
                continue;
            }
            if entry.is_dir {
                if !devet_explorer::excluded(entry.name.as_ref()) {
                    if depth < 64 {
                        queue.push((entry.path, depth + 1));
                    } else {
                        report.truncated = true;
                    }
                }
                continue;
            }
            if entry.size > LIMIT as u64 {
                report.skipped += 1;
                continue;
            }
            bytes += entry.size as usize;
            if bytes > MAX_READ {
                report.truncated = true;
                break 'walk;
            }
            let Ok(mut original) = host.read_document(&entry.path, check) else {
                report.skipped += 1;
                continue;
            };
            if original.path != entry.path {
                report.skipped += 1;
                continue;
            }
            let draft = if let Some(text) = drafts.remove(&entry.path) {
                original.content = text;
                true
            } else {
                false
            };
            let remaining = MAX_RESULTS - report.count;
            let (mut hits, changed) = preview_hits(
                &pattern,
                &original,
                (preview && !draft).then_some(&query.replacement),
                remaining,
            )?;
            if hits.is_empty() {
                continue;
            }
            retained += original.content.len() + changed.as_ref().map_or(0, String::len);
            if report.files.len() == MAX_FILES || retained > MAX_SNAPSHOTS {
                report.truncated = true;
                break 'walk;
            }
            if hits.len() > remaining {
                hits.truncate(remaining);
                report.truncated = true;
                if hits.is_empty() {
                    break 'walk;
                }
            }
            report.count += hits.len();
            report.files.push(Found {
                original,
                changed,
                hits,
                draft,
            });
            if report.truncated {
                break 'walk;
            }
        }
    }
    check()?;
    report
        .files
        .sort_by(|a, b| a.original.path.cmp(&b.original.path));
    Ok(report)
}

// Validate the entire batch before the first write, then let save_document
// independently verify each version at publication. A later I/O error must
// still return the earlier successes so the corresponding tabs stay current.
fn replace(
    host: &(impl DirectoryReader + DocumentReader + DocumentWriter),
    report: &Report,
    selected: &BTreeSet<usize>,
    check: Check<'_>,
) -> Result<Outcome> {
    ensure!(
        report.preview && !report.truncated && !selected.is_empty(),
        "Refresh the replacement preview"
    );
    let mut plan = Vec::new();
    let mut directories: BTreeMap<String, BTreeMap<String, bool>> = BTreeMap::new();
    for &index in selected {
        check()?;
        let file = report
            .files
            .get(index)
            .ok_or_else(|| anyhow::anyhow!("Invalid search result"))?;
        let before = &file.original;
        let after = file
            .changed
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("Save your changes before replacing"))?;
        let relative = before
            .path
            .strip_prefix(report.root.trim_end_matches('/'))
            .and_then(|p| p.strip_prefix('/'))
            .ok_or_else(|| anyhow::anyhow!("Outside workspace"))?;
        let mut directory = report.root.clone();
        for component in relative.split('/') {
            ensure!(
                !matches!(component, "" | "." | "..") && !component.contains('\\'),
                "Invalid workspace path"
            );
            let path = join(&directory, component);
            directories
                .entry(directory)
                .or_default()
                .insert(path.clone(), path != before.path);
            directory = path;
        }
        ensure!(before.content != after, "No changes to save");
        before.encode(after)?;
        plan.push((before, after));
    }
    // Re-list parents first, so replacing a folder with a symlink between
    // preview and apply cannot redirect the plan outside the workspace.
    for (directory, mut needed) in directories {
        check()?;
        let listing = host.list_entries(&directory)?;
        ensure!(listing.path == directory, "Workspace folder changed");
        for entry in listing.entries {
            if let Some(dir) = needed.remove(&entry.path) {
                ensure!(
                    !entry.is_symlink && entry.is_dir == dir,
                    "Workspace entry changed"
                );
            }
        }
        ensure!(needed.is_empty(), "Workspace entry moved or deleted");
    }
    for &(before, _) in &plan {
        check()?;
        let current = host.read_document(&before.path, check)?;
        ensure!(
            current.path == before.path && current.version == before.version,
            "File changed. Refresh the preview: {}",
            before.path
        );
    }
    let mut documents = vec![];
    for (before, after) in plan {
        match check().and_then(|()| host.save_document(before, after, check)) {
            Ok(document) => documents.push(document),
            Err(e) => {
                return Ok(Outcome::Saved {
                    documents,
                    error: Some(format!("{} · {e}", before.path)),
                });
            }
        }
    }
    Ok(Outcome::Saved {
        documents,
        error: None,
    })
}

pub(crate) fn run(
    host: &(impl DirectoryReader + DocumentReader + DocumentWriter),
    job: Request,
    active: &dyn Fn() -> bool,
) -> Result<Outcome> {
    let Request { task, cancel } = job;
    let check = || {
        ensure!(
            active() && !cancel.load(Ordering::Acquire),
            "Search cancelled"
        );
        Ok(())
    };
    match task {
        Task::Find {
            root,
            query,
            preview,
            drafts,
        } => {
            scan(host, root, query, preview, drafts, &check).map(|r| Outcome::Results(Arc::new(r)))
        }
        Task::Replace(report, selected) => replace(host, &report, &selected, &check),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use arcnix_core::config::model::FileEntry;
    use arcnix_core::connection::remote::DirectoryListing;
    use arcnix_core::files::text_files::Version;

    use super::*;

    struct Host(RefCell<BTreeMap<String, Document>>);

    fn document(path: &str, text: &str) -> Document {
        Document {
            path: path.into(),
            content: text.into(),
            bom: true,
            crlf: true,
            version: Version {
                hash: [0; 32],
                size: text.len() as u64,
                modified: Some(1),
                mode: 0o644,
                uid: None,
                gid: None,
            },
        }
    }

    impl DirectoryReader for Host {
        fn list_entries(&self, directory: &str) -> Result<DirectoryListing> {
            let mut entries = BTreeMap::new();
            let prefix = format!("{directory}/");
            for (path, doc) in self.0.borrow().iter() {
                if let Some(suffix) = path.strip_prefix(&prefix) {
                    let name = suffix.split('/').next().unwrap();
                    entries.insert(
                        name.to_owned(),
                        FileEntry {
                            name: name.into(),
                            path: join(directory, name),
                            is_dir: suffix.contains('/'),
                            is_symlink: name == "link",
                            hidden_attribute: false,
                            size: doc.version.size,
                            modified: None,
                            permissions: None,
                        },
                    );
                }
            }
            Ok(DirectoryListing {
                path: directory.into(),
                entries: entries.into_values().collect(),
                skipped_unsupported: 0,
            })
        }
    }
    impl DocumentReader for Host {
        fn read_document(&self, path: &str, check: Check<'_>) -> Result<Document> {
            check()?;
            Ok(self.0.borrow()[path].clone())
        }
    }
    impl DocumentWriter for Host {
        fn save_document(
            &self,
            original: &Document,
            content: &str,
            check: Check<'_>,
        ) -> Result<Document> {
            check()?;
            let mut files = self.0.borrow_mut();
            let doc = files.get_mut(&original.path).unwrap();
            ensure!(doc.version == original.version, "stale");
            doc.content = content.into();
            doc.version.modified = Some(2);
            Ok(doc.clone())
        }
    }
    fn fixture() -> Host {
        Host(RefCell::new(
            [
                "/project/a.rs",
                "/project/src/b.rs",
                "/project/.git/c",
                "/project/link",
                "/project/target/out",
            ]
            .into_iter()
            .map(|path| (path.into(), document(path, "// sample\n🦀 foo42 foo7")))
            .collect(),
        ))
    }
    fn query() -> Query {
        Query {
            text: r"foo(\d+)".into(),
            replacement: "bar$1".into(),
            options: Options {
                regex: true,
                ..Default::default()
            },
        }
    }
    #[test]
    fn preview_reuses_devet_captures_and_writes_only_selected_files() {
        let host = fixture();
        let report = scan(
            &host,
            "/project".into(),
            query(),
            true,
            BTreeMap::new(),
            &|| Ok(()),
        )
        .unwrap();
        assert_eq!(report.count, 4);
        let hit = &report.files[0].hits[0];
        assert_eq!((hit.line, hit.replacement.as_deref()), (2, Some("bar42")));
        let Outcome::Saved { documents, error } =
            replace(&host, &report, &BTreeSet::from([1]), &|| Ok(())).unwrap()
        else {
            panic!()
        };
        assert!(error.is_none());
        assert_eq!(documents.len(), 1);
        let updated = &documents[0];
        assert_eq!(
            updated.encode(&updated.content).unwrap(),
            "\u{feff}// sample\r\n🦀 bar42 bar7".as_bytes()
        );
        assert!(host.0.borrow()["/project/a.rs"].content.contains("foo42"));
    }

    #[test]
    fn conflict_in_last_file_blocks_all_writes_and_drafts_never_become_replacements() {
        let host = fixture();
        let report = scan(
            &host,
            "/project".into(),
            query(),
            true,
            BTreeMap::new(),
            &|| Ok(()),
        )
        .unwrap();
        host.0
            .borrow_mut()
            .get_mut("/project/src/b.rs")
            .unwrap()
            .version
            .modified = Some(3);
        assert!(replace(&host, &report, &BTreeSet::from([0, 1]), &|| Ok(())).is_err());
        assert!(host.0.borrow()["/project/a.rs"].content.contains("foo42"));
        let drafts = BTreeMap::from([("/project/a.rs".into(), "foo3".into())]);
        let report = scan(&host, "/project".into(), query(), true, drafts, &|| Ok(())).unwrap();
        assert_eq!(report.count, 3);
        assert!(report.files[0].draft);
        assert!(replace(&host, &report, &BTreeSet::from([0]), &|| Ok(())).is_err());
    }

    #[test]
    fn stop_and_incomplete_search_cannot_write() {
        let host = fixture();
        assert!(
            scan(
                &host,
                "/project".into(),
                query(),
                true,
                BTreeMap::new(),
                &|| anyhow::bail!("cancelled")
            )
            .is_err()
        );
        host.0
            .borrow_mut()
            .get_mut("/project/a.rs")
            .unwrap()
            .content = "foo7 ".repeat(MAX_RESULTS + 1);
        let report = scan(
            &host,
            "/project".into(),
            query(),
            true,
            BTreeMap::new(),
            &|| Ok(()),
        )
        .unwrap();
        assert!(report.truncated);
        assert_eq!(report.count, MAX_RESULTS);
        assert!(replace(&host, &report, &BTreeSet::from([0]), &|| Ok(())).is_err());
    }
}
