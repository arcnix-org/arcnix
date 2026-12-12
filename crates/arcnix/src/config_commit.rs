//! The UI writes only detached candidates. Keep restore separate: it also
//! recovers unreadable documents and backs up their exact bytes.
use crate::{AppConfig, ConfigStore, PathBuf, State, Ui};

fn persist(store: &ConfigStore, writable: bool, candidate: &AppConfig) -> anyhow::Result<()> {
    anyhow::ensure!(writable, "Configuration is read-only");
    store.save(candidate)
}

impl State {
    fn try_edit_config(
        &mut self,
        edit: impl FnOnce(&State, &mut AppConfig) -> anyhow::Result<()>,
        write: impl FnOnce(&AppConfig) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let mut candidate = self.config.clone();
        edit(self, &mut candidate)?;
        write(&candidate)?;
        self.config = candidate;
        Ok(())
    }
}

impl Ui {
    // Forms that already own a candidate publish it with their other UI
    // changes only after this returns Ok.
    pub(crate) fn persist_config(&self, candidate: &AppConfig) -> anyhow::Result<()> {
        persist(&self.store, self.writable.get(), candidate)
    }

    pub(crate) fn edit_config(
        &self,
        edit: impl FnOnce(&State, &mut AppConfig) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.state
            .revise(|s| s.try_edit_config(edit, |config| self.persist_config(config)))
    }
}

pub(crate) enum Directory {
    Local(PathBuf),
    Remote(String),
}

impl State {
    pub(crate) fn remember_directory(
        &mut self,
        server: Option<&str>,
        foreground: bool,
        directory: Directory,
        write: impl FnOnce(&AppConfig) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let remember = self
            .config
            .servers
            .iter()
            .position(|p| Some(p.id.as_str()) == server && p.locations.remember_paths);
        let update_global = foreground && matches!(directory, Directory::Local(_));
        if remember.is_none() && !update_global {
            return Ok(());
        }
        self.try_edit_config(
            |_, config| {
                match directory {
                    Directory::Local(path) => {
                        if foreground {
                            config.local_directory = Some(path.clone());
                        }
                        if let Some(index) = remember {
                            config.servers[index].locations.last_local = Some(path);
                        }
                    }
                    Directory::Remote(path) => {
                        if let Some(index) = remember {
                            config.servers[index].locations.last_remote = Some(path);
                        }
                    }
                }
                Ok(())
            },
            write,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_edits_do_not_leak_into_the_next_save() {
        let root = std::env::temp_dir().join(format!(
            "arcnix-edits-{}",
            arcnix_core::config::model::new_id()
        ));
        let store = ConfigStore::at(root.join("config.json"));
        let mut state = State::new(store.load().unwrap(), String::new(), String::new());
        let concurrency = state.config.settings.transfer_concurrency;
        let edit = |_: &State, config: &mut AppConfig| {
            config.local_directory = Some(PathBuf::from("unsaved"));
            Ok(())
        };
        assert!(
            state
                .try_edit_config(edit, |c| persist(&store, false, c))
                .is_err()
        );
        assert!(!store.path().exists());
        assert!(
            state
                .try_edit_config(
                    |_, config| {
                        config.settings.transfer_concurrency = 0;
                        Ok(())
                    },
                    |c| persist(&store, true, c)
                )
                .is_err()
        );
        assert_eq!(state.config.settings.transfer_concurrency, concurrency);
        for problem in ["write failed", "revision conflict"] {
            assert!(
                state
                    .try_edit_config(edit, |_| anyhow::bail!("{problem}"))
                    .is_err()
            );
            assert!(state.config.local_directory.is_none());
        }
        state
            .try_edit_config(
                |_, config| {
                    config.settings.debug_mode = true;
                    Ok(())
                },
                |c| persist(&store, true, c),
            )
            .unwrap();
        let saved = store.load().unwrap();
        assert!(saved.settings.debug_mode);
        assert!(saved.local_directory.is_none());
        assert_eq!(saved.settings.transfer_concurrency, concurrency);
        std::fs::remove_dir_all(root).unwrap();
    }
}
