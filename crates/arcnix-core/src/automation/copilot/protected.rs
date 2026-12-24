//! Whether something other than Arcnix changed Arcnix's own data while an approved command ran on
//! this computer (Octos M3b, step 4).
//!
//! Such a command runs with the person's own account and no sandbox, so nothing here prevents a
//! change: it is noticed, and the copilot then stops until the person starts it again. Compared,
//! from just before the command was sent until everything it started was ended:
//!
//! - The settings file (servers, trusted host keys, options), the list of conversations and the
//!   files that configure the runtime. Arcnix writes all of them in one way, which notes what it
//!   put there (`Own`), so its own writes meanwhile are expected and nothing else is.
//! - The execution journal, with what this process wrote to it.
//! - The installed runtime and Arcnix's own program, by their files' size, times and permissions.
//!
//! **What it cannot tell.** Another Arcnix process that saves settings meanwhile counts as
//! something else. The conversations' texts are the runtime's own files, which it writes all the
//! time, and the system's key store answers no such question: a change to either is not noticed.
//! Neither is one made later, by something the command left behind that detached itself.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use super::conversations;
use super::journal::Journal;
use super::runtime::Layout;
use crate::config::store::Own;

/// What of Arcnix changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Data {
    Settings,
    Conversations,
    Activity,
    Runtime,
    Program,
    /// The record of what changed cannot be read.
    Unrecorded,
}

impl Data {
    /// What Arcnix calls it (an English source string).
    pub fn name(self) -> &'static str {
        match self {
            Self::Settings => "the settings, servers and trusted host keys",
            Self::Conversations => "the list of conversations",
            Self::Activity => "the activity log",
            Self::Runtime => "the copilot runtime",
            Self::Program => "the Arcnix program",
            Self::Unrecorded => "some of Arcnix's data",
        }
    }
}

/// Why the copilot stopped, for the person (an English template: each name is translated).
pub fn stopped(changed: &[Data]) -> String {
    let names: Vec<_> = changed.iter().map(|data| data.name()).collect();
    format!(
        "The copilot stopped: while a command ran on this computer, something other than this Arcnix window changed {}. Check that before you restart the copilot.",
        names.join(" and also ")
    )
}

/// Where Arcnix's own data is.
pub struct Watch {
    settings: PathBuf,
    layout: Layout,
    journal: Arc<Mutex<Journal>>,
    program: Option<PathBuf>,
}

/// The data as it was before a command.
pub struct Before {
    files: Vec<(Data, Own)>,
    programs: Vec<(Data, Files)>,
}

impl Watch {
    pub fn new(settings: PathBuf, layout: Layout, journal: Arc<Mutex<Journal>>) -> Self {
        Self {
            settings,
            layout,
            journal,
            program: std::env::current_exe().ok(),
        }
    }

    fn programs(&self) -> Vec<(Data, Files)> {
        let program = self.program.iter();
        let mut found = vec![(Data::Runtime, files(&self.layout.runtime()))];
        found.extend(program.map(|program| (Data::Program, files(program))));
        found
    }

    pub fn before(&self) -> Before {
        let layout = &self.layout;
        let files = [
            (Data::Settings, self.settings.clone()),
            (Data::Conversations, layout.base().join(conversations::FILE)),
            (Data::Runtime, layout.profile_path()),
            (Data::Runtime, layout.config_path()),
            (Data::Runtime, layout.agents_path()),
        ];
        Before {
            files: files.map(|(data, path)| (data, Own::of(path))).into(),
            programs: self.programs(),
        }
    }

    /// What something else changed since `before`, each once.
    pub fn changed(&self, before: &Before) -> Vec<Data> {
        let mut changed: Vec<Data> = before
            .files
            .iter()
            .filter(|(_, own)| own.changed_by_others())
            .map(|(data, _)| *data)
            .collect();
        let journal = self.journal.lock().unwrap_or_else(PoisonError::into_inner);
        if !journal.as_left() {
            changed.push(Data::Activity);
        }
        drop(journal);
        let now = self.programs();
        let programs = before.programs.iter().zip(&now);
        changed.extend(programs.filter(|(a, b)| a != b).map(|((data, _), _)| *data));
        let mut once = Vec::new();
        for data in changed {
            if !once.contains(&data) {
                once.push(data);
            }
        }
        once
    }
}

/// Every file and folder under a path, itself included, by what changes when it is written.
type Files = BTreeMap<PathBuf, Option<Stamp>>;
type Stamp = (u64, u64, u32, i64, i64, i64, i64);

#[cfg(unix)]
fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((
        meta.ino(),
        meta.size(),
        meta.mode(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    ))
}

/// Commands run on macOS only.
#[cfg(not(unix))]
fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((0, meta.len(), 0, 0, 0, 0, 0))
}

fn files(root: &Path) -> Files {
    let mut found = Files::new();
    let mut left = vec![root.to_owned()];
    while let Some(path) = left.pop() {
        let folder = std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
        if folder && let Ok(entries) = std::fs::read_dir(&path) {
            left.extend(entries.flatten().map(|entry| entry.path()));
        }
        found.insert(path.clone(), stamp(&path));
    }
    found
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;

    use super::super::executor::Privilege;
    use super::super::journal::Operation;
    use super::*;
    use crate::config::model::AppConfig;
    use crate::config::store::{ConfigStore, replace_document};

    struct World {
        _root: tempfile::TempDir,
        store: ConfigStore,
        watch: Watch,
        installed: PathBuf,
    }

    fn world() -> World {
        let root = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(root.path().join("config.json"));
        store.save(&AppConfig::default()).unwrap();
        let layout = Layout::open(&root.path().join("octos")).unwrap();
        let installed = layout.runtime().join("2.1.0").join("octos");
        for path in [
            installed.clone(),
            layout.profile_path(),
            layout.base().join(conversations::FILE),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "{}").unwrap();
        }
        let program = root.path().join("arcnix");
        fs::write(&program, "program").unwrap();
        let journal = Journal::open(&layout.journal(), 1).unwrap();
        let mut watch = Watch::new(
            store.path().to_owned(),
            layout,
            Arc::new(Mutex::new(journal)),
        );
        watch.program = Some(program);
        World {
            _root: root,
            store,
            watch,
            installed,
        }
    }

    fn prepare(watch: &Watch, op: &str) {
        let operation = Operation {
            occurrence: op.into(),
            effect: op.into(),
            server: "server".into(),
            administrator: false,
            timeout_secs: 30,
            work: None,
            privilege: Some(Privilege::Account),
        };
        watch
            .journal
            .lock()
            .unwrap()
            .prepared(operation, 2)
            .unwrap();
    }

    /// Whatever Arcnix itself writes meanwhile is expected: settings, conversations, the runtime's
    /// configuration and the journal, once or more, also back to what was there before.
    #[test]
    fn arcnixs_own_writes_are_no_change() {
        let world = world();
        let watch = &world.watch;
        let before = watch.before();
        assert_eq!(watch.changed(&before), []);
        let first = world.store.load().unwrap();
        let mut second = first.clone();
        second.settings.ai.model = "another".into();
        for config in [&second, &first, &second] {
            world.store.save(config).unwrap();
            assert_eq!(watch.changed(&before), []);
        }
        let conversations = watch.layout.base().join(conversations::FILE);
        for path in [
            conversations,
            watch.layout.profile_path(),
            watch.layout.agents_path(),
        ] {
            replace_document(&path, b"{\"own\": true}").unwrap();
        }
        prepare(watch, "op");
        assert_eq!(watch.changed(&before), []);
        assert_eq!(watch.changed(&watch.before()), []);
    }

    /// Anything else is told as what it is, whether or not Arcnix wrote the same file meanwhile:
    /// other content, other permissions, a link in its place, or nothing left of it.
    #[test]
    fn anything_else_is_told() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        type Change = fn(&World);
        let cases: [(Data, Change); 10] = [
            (Data::Settings, |w| {
                let text = fs::read_to_string(w.store.path()).unwrap();
                fs::write(w.store.path(), text.replace('}', " }")).unwrap();
            }),
            (Data::Settings, |w| fs::remove_file(w.store.path()).unwrap()),
            (Data::Settings, |w| {
                fs::set_permissions(w.store.path(), fs::Permissions::from_mode(0o666)).unwrap();
            }),
            (Data::Settings, |w| {
                let other = w.store.path().with_extension("other");
                fs::rename(w.store.path(), &other).unwrap();
                symlink(&other, w.store.path()).unwrap();
            }),
            (Data::Conversations, |w| {
                fs::write(w.watch.layout.base().join(conversations::FILE), "[]").unwrap();
            }),
            (Data::Activity, |w| {
                // As long as it was: the length alone would not tell.
                let path = w.watch.layout.journal().join("commands.jsonl");
                let text = fs::read_to_string(&path).unwrap();
                fs::write(&path, text.replace("\"early\"", "\"later\"")).unwrap();
            }),
            (Data::Activity, |w| {
                fs::remove_dir_all(w.watch.layout.journal()).unwrap();
            }),
            (Data::Runtime, |w| {
                fs::write(w.watch.layout.profile_path(), "{\"base_url\": 1}").unwrap();
            }),
            (Data::Runtime, |w| fs::write(&w.installed, "{ }").unwrap()),
            (Data::Program, |w| {
                fs::write(w.watch.program.as_ref().unwrap(), "changed").unwrap();
            }),
        ];
        for (index, (data, change)) in cases.into_iter().enumerate() {
            for own_write in [false, true] {
                let world = world();
                prepare(&world.watch, "early");
                let before = world.watch.before();
                if own_write {
                    let mut config = world.store.load().unwrap();
                    config.settings.ai.model = "another".into();
                    world.store.save(&config).unwrap();
                    prepare(&world.watch, "op");
                }
                change(&world);
                assert_eq!(world.watch.changed(&before), [data], "{index} {own_write}");
            }
        }
    }

    /// Putting back what was there before Arcnix's own write is a change too.
    #[test]
    fn undoing_arcnixs_write_is_told() {
        let world = world();
        let old = fs::read(world.store.path()).unwrap();
        let before = world.watch.before();
        let mut config = world.store.load().unwrap();
        config.settings.ai.model = "another".into();
        world.store.save(&config).unwrap();
        fs::write(world.store.path(), old).unwrap();
        assert_eq!(world.watch.changed(&before), [Data::Settings]);
        assert!(stopped(&[Data::Settings, Data::Activity]).contains(
            "changed the settings, servers and trusted host keys and also the activity log."
        ));
    }
}
