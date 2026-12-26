//! The two phases of the acceptance test that tells a WSL distribution from a later one installed
//! under its name (`tests/copilot_wsl_integration.rs`), and the id one leaves for the other.
//!
//! The phase is always named, never guessed from whether the id is there: without the original id,
//! the second phase has compared nothing and must fail. Kept apart from the Windows code so that
//! this is tested on every platform.
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Before the distribution is removed: its id is recorded.
    Original,
    /// After it was installed again: the recorded id must be there, and another one.
    Reinstalled,
}

impl Phase {
    pub fn named(name: &str) -> Result<Self> {
        match name {
            "original" => Ok(Self::Original),
            "reinstalled" => Ok(Self::Reinstalled),
            _ => bail!("Unknown phase {name:?}"),
        }
    }
}

/// Whether `id` looks like the ids Windows gives distributions: `{8-4-4-4-12}` in hexadecimal.
fn valid(id: &str) -> bool {
    let Some(inner) = id.strip_prefix('{').and_then(|id| id.strip_suffix('}')) else {
        return false;
    };
    let groups: Vec<_> = inner.split('-').collect();
    groups.iter().map(|group| group.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|group| group.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// Records the first installation's id. A record that is there already is from something else.
pub fn record_original(file: &Path, id: &str) -> Result<()> {
    ensure!(valid(id), "Windows gave no usable id: {id:?}");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)
        .context("Cannot record the original installation's id")?;
    file.write_all(id.as_bytes())?;
    Ok(file.sync_all()?)
}

/// The first installation's id, for the second one, whose id is `now`.
pub fn original(file: &Path, now: &str) -> Result<String> {
    let id = fs::read_to_string(file).context("The original installation's id is missing")?;
    ensure!(valid(&id), "The original installation's id is damaged");
    ensure!(valid(now), "Windows gave no usable id: {now:?}");
    ensure!(!id.eq_ignore_ascii_case(now), "It was not installed again");
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "{0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0}";
    const SECOND: &str = "{1f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0}";

    #[test]
    fn the_second_phase_needs_the_first_ones_id() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("installation");
        // Missing: an error, and nothing is recorded in its place.
        assert!(original(&file, SECOND).is_err());
        assert!(!file.exists());
        // Unreadable, empty, cut short or not an id.
        fs::create_dir(&file).unwrap();
        assert!(original(&file, SECOND).is_err());
        fs::remove_dir(&file).unwrap();
        for damaged in [
            &b""[..],
            b"\xff\xfe",
            &FIRST.as_bytes()[..20],
            b"{not an id}",
        ] {
            fs::write(&file, damaged).unwrap();
            assert!(original(&file, SECOND).is_err(), "{damaged:?}");
        }
        fs::remove_file(&file).unwrap();

        record_original(&file, FIRST).unwrap();
        assert_eq!(original(&file, SECOND).unwrap(), FIRST);
        // The same installation, however its id is written.
        assert!(original(&file, &FIRST.to_uppercase()).is_err());
        // A first phase never takes over an earlier record.
        assert!(record_original(&file, SECOND).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), FIRST);
    }

    #[test]
    fn a_phase_is_named_and_never_guessed() {
        assert_eq!(Phase::named("original").unwrap(), Phase::Original);
        assert_eq!(Phase::named("reinstalled").unwrap(), Phase::Reinstalled);
        assert!(Phase::named("").is_err() && Phase::named("second").is_err());
    }
}
