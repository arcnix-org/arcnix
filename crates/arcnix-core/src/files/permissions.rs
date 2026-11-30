//! POSIX permission values; ownership and file type bits are never written.
use anyhow::{Result, ensure};

#[derive(Clone, Debug)]
pub struct Metadata {
    pub hidden_attribute: bool,
    pub size: u64,
    pub modified: Option<u64>,
    pub directory: bool,
    pub symlink: bool,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub owner_name: Option<String>,
    pub group_name: Option<String>,
}

impl Metadata {
    pub(crate) fn set_account_names(&mut self, owner: &str, group: &str) {
        fn name(value: &str, id: Option<u32>) -> Option<String> {
            let id = id?;
            (!value.is_empty()
                && value.len() <= 256
                && value != "UNKNOWN"
                && value.parse::<u32>().ok() != Some(id)
                && !value.chars().any(char::is_control))
            .then(|| value.to_owned())
        }
        self.owner_name = name(owner, self.uid);
        self.group_name = name(group, self.gid);
    }
}
#[derive(Clone, Debug)]
pub struct Target {
    pub path: String,
    pub mode: u32,
    pub directory: bool,
}
pub fn parse(value: &str) -> Result<u32> {
    ensure!(
        (3..=4).contains(&value.len()) && value.bytes().all(|c| (b'0'..=b'7').contains(&c)),
        "Enter 3 or 4 octal digits (000–7777)"
    );
    Ok(u32::from_str_radix(value, 8)?)
}
pub fn symbolic(mode: u32) -> String {
    let mut result: Vec<char> = (0..9)
        .map(|i| {
            if mode & (1 << (8 - i)) != 0 {
                ['r', 'w', 'x'][i % 3]
            } else {
                '-'
            }
        })
        .collect();
    for (index, bit, lower, upper) in [
        (2, 0o4000, 's', 'S'),
        (5, 0o2000, 's', 'S'),
        (8, 0o1000, 't', 'T'),
    ] {
        if mode & bit != 0 {
            result[index] = if result[index] == 'x' { lower } else { upper };
        }
    }
    result.into_iter().collect()
}
/// How a permission change sets modes.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModeChange {
    /// Leave modes alone (an ownership-only change).
    Keep,
    /// Set these modes; `None` leaves that kind of entry unchanged.
    Set {
        file: Option<u32>,
        folder: Option<u32>,
    },
    /// A chmod-style symbolic change such as `u+x,go-w`.
    Symbolic { expression: String },
}

/// A permission and ownership change run on the server by the file helper.
/// Owner and group are names or numeric ids resolved there; `None` keeps them.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Change {
    pub recursive: bool,
    pub modes: ModeChange,
    pub owner: Option<String>,
    pub group: Option<String>,
}

impl Change {
    pub fn validate(&self) -> Result<()> {
        match &self.modes {
            ModeChange::Keep => ensure!(
                self.owner.is_some() || self.group.is_some(),
                "Nothing to change"
            ),
            ModeChange::Set { file, folder } => {
                ensure!(
                    file.is_some() || folder.is_some(),
                    "Enter a file or folder mode"
                );
                ensure!(
                    file.iter().chain(folder).all(|mode| *mode <= 0o7777),
                    "Invalid mode"
                );
            }
            ModeChange::Symbolic { expression } => {
                parse_symbolic(expression)?;
            }
        }
        for name in [&self.owner, &self.group].into_iter().flatten() {
            ensure!(
                !name.is_empty()
                    && name.len() <= 64
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "._-$".contains(c)),
                "Enter a valid user or group name: {name}"
            );
        }
        Ok(())
    }
}

/// Entries a permission change visits; links and special files are skipped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub struct Counts {
    pub files: u64,
    pub folders: u64,
    pub skipped: u64,
}

/// One clause of a symbolic mode: who (bits of `ugo`) and its operations.
#[derive(Debug, PartialEq, Eq)]
pub struct Clause {
    pub who: String,
    pub actions: Vec<(char, String)>,
}

/// Parses `[ugoa]*([+-=][rwxXst]*)+` clauses separated by commas, as chmod
/// does, without octal or copied (`u=g`) forms. An empty `who` means `a`.
pub fn parse_symbolic(expression: &str) -> Result<Vec<Clause>> {
    ensure!(
        !expression.is_empty() && expression.len() <= 200,
        "Enter a symbolic mode such as u+x or go-w"
    );
    expression
        .split(',')
        .map(|clause| {
            let who: String = clause.chars().take_while(|c| "ugoa".contains(*c)).collect();
            let mut rest = clause[who.len()..].chars().peekable();
            let mut actions = Vec::new();
            while let Some(op) = rest.next() {
                ensure!("+-=".contains(op), "Invalid symbolic mode: {clause}");
                let mut perms = String::new();
                while let Some(c) = rest.next_if(|c| "rwxXst".contains(*c)) {
                    perms.push(c);
                }
                actions.push((op, perms));
            }
            ensure!(!actions.is_empty(), "Invalid symbolic mode: {clause}");
            Ok(Clause { who, actions })
        })
        .collect()
}

/// Applies parsed clauses to a mode the way the file helper does, so the
/// Properties dialog can show the result for the selected entries.
pub fn apply_symbolic(mut mode: u32, directory: bool, clauses: &[Clause]) -> u32 {
    for clause in clauses {
        let who = if clause.who.is_empty() {
            "a"
        } else {
            &clause.who
        };
        let mask = who.chars().fold(0, |mask, c| {
            mask | match c {
                'u' => 0o4700,
                'g' => 0o2070,
                'o' => 0o1007,
                _ => 0o7777,
            }
        });
        for (op, perms) in &clause.actions {
            let bits = perms.chars().fold(0, |bits, p| {
                bits | match p {
                    'r' => 0o444,
                    'w' => 0o222,
                    'x' => 0o111,
                    'X' if directory || mode & 0o111 != 0 => 0o111,
                    's' => 0o6000,
                    't' => 0o1000,
                    _ => 0,
                }
            }) & mask;
            mode = match op {
                '+' => mode | bits,
                '-' => mode & !bits,
                _ => {
                    let keep = if directory && !perms.contains('s') {
                        mode & 0o6000 & mask
                    } else {
                        0
                    };
                    (mode & !mask) | bits | keep
                }
            };
        }
    }
    mode & 0o7777
}

#[cfg(test)]
mod tests {
    #[test]
    fn applies_symbolic_modes_like_chmod() {
        let apply = |mode, directory, expression| {
            super::apply_symbolic(mode, directory, &super::parse_symbolic(expression).unwrap())
        };
        assert_eq!(apply(0o644, false, "u+x"), 0o744);
        assert_eq!(apply(0o777, false, "go-w"), 0o755);
        assert_eq!(apply(0o640, false, "a+X"), 0o640);
        assert_eq!(apply(0o640, true, "a+X"), 0o751);
        assert_eq!(apply(0o2775, true, "g=rx"), 0o2755);
        assert_eq!(apply(0o4755, false, "u=rw"), 0o655);
        assert_eq!(apply(0o755, false, "o="), 0o750);
        assert_eq!(apply(0o600, false, "+t"), 0o1600);
    }

    use super::*;

    #[test]
    fn parses_symbolic_modes_like_chmod() {
        let clauses = parse_symbolic("u+x,go-w").unwrap();
        assert_eq!(clauses.len(), 2);
        assert_eq!(clauses[0].who, "u");
        assert_eq!(clauses[0].actions, [('+', "x".to_owned())]);
        assert_eq!(parse_symbolic("+X").unwrap()[0].who, "");
        assert_eq!(
            parse_symbolic("a=rX-w").unwrap()[0].actions,
            [('=', "rX".to_owned()), ('-', "w".to_owned())]
        );
        assert!(parse_symbolic("o=").is_ok());
        for invalid in ["", "u", "755", "u+q", "u=g", "x+u", "u+x,", "u+x;rm"] {
            assert!(parse_symbolic(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn validates_changes() {
        let change = |modes, owner: Option<&str>| Change {
            recursive: true,
            modes,
            owner: owner.map(str::to_owned),
            group: None,
        };
        assert!(change(ModeChange::Keep, None).validate().is_err());
        assert!(
            change(ModeChange::Keep, Some("www-data"))
                .validate()
                .is_ok()
        );
        assert!(change(ModeChange::Keep, Some("1000")).validate().is_ok());
        assert!(change(ModeChange::Keep, Some("a b")).validate().is_err());
        assert!(change(ModeChange::Keep, Some("$(id)")).validate().is_err());
        let none = ModeChange::Set {
            file: None,
            folder: None,
        };
        assert!(change(none, None).validate().is_err());
        let symbolic = ModeChange::Symbolic {
            expression: "u+q".into(),
        };
        assert!(change(symbolic, None).validate().is_err());
    }
    #[test]
    fn validates_octal_and_preserves_special_bits() {
        for invalid in ["", "77", "888", " 755", "10000", "-644", "u+rwx"] {
            assert!(parse(invalid).is_err());
        }
        assert_eq!(parse("0755").unwrap(), 0o755);
        assert_eq!(parse("4755").unwrap(), 0o4755);
        assert_eq!(symbolic(0o4755), "rwsr-xr-x");
        assert_eq!(symbolic(0o2644), "rw-r-Sr--");
        assert_eq!(symbolic(0o1777), "rwxrwxrwt");
    }
}
