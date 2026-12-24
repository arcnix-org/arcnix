//! Resolve current product paths without touching previous installations.
use std::path::PathBuf;

use anyhow::{Context, Result};
#[cfg(windows)]
use directories::BaseDirs;
use directories::ProjectDirs;

fn project() -> Result<ProjectDirs> {
    ProjectDirs::from("", "", "Arcnix").context("Cannot find the application directory")
}

pub(crate) fn config_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        Ok(BaseDirs::new()
            .context("Cannot find the configuration directory")?
            .config_dir()
            .join("Arcnix"))
    }
    #[cfg(not(windows))]
    {
        Ok(project()?.config_dir().to_owned())
    }
}

pub(crate) fn local_data_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        Ok(BaseDirs::new()
            .context("Cannot find the local application data directory")?
            .data_local_dir()
            .join("Arcnix"))
    }
    #[cfg(not(windows))]
    {
        Ok(project()?.data_local_dir().to_owned())
    }
}

pub fn media_cache_dir() -> Result<PathBuf> {
    Ok(project()?.cache_dir().join("media"))
}

/// Every folder Arcnix keeps files of its own in, by the paths it uses unless told otherwise.
pub(crate) fn own_dirs() -> Vec<PathBuf> {
    let cache = project().map(|project| project.cache_dir().to_owned());
    [config_dir(), local_data_dir(), cache]
        .into_iter()
        .flatten()
        .chain(std::env::home_dir().map(|home| home.join(".arcnix")))
        .collect()
}
