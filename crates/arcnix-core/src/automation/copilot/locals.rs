//! The places the copilot works with that Arcnix does not reach over SSH (Octos M3b): this
//! computer, and a WSL distribution opened directly.
//!
//! They have no saved host key, so [`super::servers::identity`] has nothing for them. A [`Local`]
//! gives them an identity of their own: a digest of the target's id, the machine's or the
//! distribution's own unique id, and the account. It is made in another domain than a server's
//! (`arcnix.local-identity.v1`), and says which kind of place it is, so no local identity can ever
//! equal a server's, nor this computer's a distribution's: conversations, cards and reads, all
//! bound to an identity, never pass from one to another. A distribution installed again under the
//! same name has another unique id, and so another identity.
//!
//! Local places register their own, shorter list of tools ([`tools`]), whatever else a build lets
//! servers do: nothing here edits a file or proposes a task. A command runs only on this computer,
//! in a build for it, while its desktop is open in Read-write mode ([`Local::in_mode`]).
use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::executor::ToolClass;
use super::servers::Identity;

/// What a card gives as the address of this computer, where a server's has its host and port.
pub const HERE: &str = "this computer";

/// What kind of place a conversation is about, for words and for its tools.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Place {
    /// Reached over SSH, whatever it is: also a WSL distribution connected over SSH.
    #[default]
    Server,
    Computer,
    Wsl,
}

impl Place {
    /// What Arcnix calls it in a sentence.
    pub fn name(self) -> &'static str {
        match self {
            Self::Server => "this server",
            Self::Computer => "this computer",
            Self::Wsl => "this WSL distribution",
        }
    }

    /// `text`, written about a server, about this place. A server's is returned as it is.
    pub fn says(self, text: &str) -> String {
        if self == Self::Server {
            return text.to_owned();
        }
        let name = self.name();
        let first = format!("T{}", &name[1..]);
        text.replace("this server", name)
            .replace("This server", &first)
            .replace("the server", name)
            .replace("The server", &first)
    }

    /// [`Self::says`], for every text of a JSON value but its keys.
    pub(super) fn describes(self, value: &mut Value) {
        match value {
            Value::String(text) if self != Self::Server => *text = self.says(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.describes(item)),
            Value::Object(fields) => fields.values_mut().for_each(|field| self.describes(field)),
            _ => {}
        }
    }
}

/// Which local place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Site {
    Computer,
    /// The distribution by its name.
    Wsl(String),
}

/// A local place as Arcnix found it when its workspace opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Local {
    pub site: Site,
    /// The machine's or the distribution's own id. Never sent or shown: only its digest is kept.
    unique: String,
    uid: u32,
    pub account: String,
    /// See [`Self::in_mode`].
    read_write: bool,
}

impl Local {
    /// `None` without an id or an account to tell it from another, and for root: the copilot works
    /// in a local place only as an ordinary user. A distribution can open as root without anyone
    /// having been asked for a password.
    pub fn new(site: Site, unique: &str, uid: u32, account: &str) -> Option<Self> {
        let unique = unique.trim().to_ascii_lowercase();
        // An id of zeros is what a machine without one reports.
        let real = unique
            .chars()
            .any(|c| c.is_ascii_alphanumeric() && c != '0');
        (real && uid != 0 && !account.is_empty()).then(|| Self {
            site,
            unique,
            uid,
            account: account.to_owned(),
            read_write: false,
        })
    }

    /// This place, with its desktop open in Read-write mode or not. Until someone says so, it is
    /// not. The identity stays the same, but everything that compares places takes one in another
    /// mode for another place: its registration and its waiting cards end.
    #[must_use]
    pub fn in_mode(mut self, read_write: bool) -> Self {
        self.read_write = read_write;
        self
    }

    /// Whether a command may be offered or run here, in a build for it: on this computer, in
    /// Read-write mode. In a distribution nothing ever runs.
    pub fn takes_commands(&self) -> bool {
        self.site == Site::Computer && self.read_write
    }

    /// The WSL distribution `name` as it runs now, as the account its commands run as. Only for one
    /// that is open: asking starts it.
    #[cfg(windows)]
    pub fn distribution(name: &str) -> Option<Self> {
        use crate::connection::wsl;
        let unique = wsl::unique_id(name).ok()?;
        let (uid, account) = wsl::account(name).ok()?;
        Self::new(Site::Wsl(name.to_owned()), &unique, uid, &account)
    }

    /// Whether this distribution still runs, and is still the one Arcnix opened. Asking does not
    /// start it. What Windows does not answer counts as no, and so does every distribution
    /// elsewhere. This computer is always there.
    pub fn runs(&self) -> bool {
        let Site::Wsl(name) = &self.site else {
            return true;
        };
        #[cfg(windows)]
        let found = {
            use crate::connection::wsl;
            wsl::running(name)
                .unwrap_or(false)
                .then(|| wsl::unique_id(name).ok())
                .flatten()
        };
        #[cfg(not(windows))]
        let found: Option<String> = {
            let _ = name;
            None
        };
        found.is_some_and(|unique| self.is_installation(&unique))
    }

    /// Whether `unique` is the id this one was opened with.
    fn is_installation(&self, unique: &str) -> bool {
        unique.trim().eq_ignore_ascii_case(&self.unique)
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub(super) fn uid(&self) -> u32 {
        self.uid
    }

    pub fn place(&self) -> Place {
        match self.site {
            Site::Computer => Place::Computer,
            Site::Wsl(_) => Place::Wsl,
        }
    }

    /// Its identity as the target `id`: the desktop's session, or the saved WSL profile.
    pub fn identity(&self, id: &str) -> Identity {
        let kind = match self.site {
            Site::Computer => "computer",
            Site::Wsl(_) => "wsl",
        };
        Identity::of(&json!([
            "arcnix.local-identity.v1",
            kind,
            id,
            self.unique,
            self.uid,
            self.account,
        ]))
    }

    /// This computer, as the account Arcnix runs as. Only macOS is supported (owner decision,
    /// 2026-12-23): elsewhere there is none.
    #[cfg(target_os = "macos")]
    pub fn this_computer() -> Option<Self> {
        let uid = rustix::process::getuid().as_raw();
        Self::new(Site::Computer, &mac::host_uuid()?, uid, &mac::account(uid)?)
    }

    #[cfg(not(target_os = "macos"))]
    pub fn this_computer() -> Option<Self> {
        None
    }
}

/// The tools a session about a local place registers. `None` for a server, whose tools are
/// [`super::servers::tools`].
///
/// The build features for tasks, commands and edits on servers do not reach here. `commands` is
/// whether this build runs commands on this computer, and it takes them now
/// ([`Local::takes_commands`]).
pub fn tools(place: Place, commands: bool) -> Option<BTreeMap<String, ToolClass>> {
    use ToolClass::{Change, Content, Draft, Metadata};
    let mut tools = vec![
        ("arcnix.context.get", Metadata),
        ("arcnix.command.draft", Draft),
    ];
    match place {
        Place::Server => return None,
        Place::Computer | Place::Wsl => tools.extend([
            ("arcnix.server.disks", Metadata),
            // It shows which apps a person runs (owner decision, 2026-12-23).
            ("arcnix.server.processes", Content),
            ("arcnix.files.list", Content),
            ("arcnix.files.read", Content),
            ("arcnix.server.logs", Content),
            ("arcnix.terminal.read", Content),
        ]),
    }
    if commands && super::local_runs::SUPPORTED && place == Place::Computer {
        tools.push((super::servers::RUN_TOOL, Change));
    }
    Some(
        tools
            .into_iter()
            .map(|(name, class)| (name.to_owned(), class))
            .collect(),
    )
}

#[cfg(target_os = "macos")]
pub(super) use mac::user;

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::CStr;
    use std::os::raw::c_char;

    /// The hardware's id (`IOPlatformUUID`).
    pub fn host_uuid() -> Option<String> {
        let mut id = [0u8; 16];
        let wait = libc::timespec {
            tv_sec: 5,
            tv_nsec: 0,
        };
        // SAFETY: `id` holds the 16 bytes a `uuid_t` takes, and both pointers outlive the call.
        let result = unsafe { libc::gethostuuid(id.as_mut_ptr(), &raw const wait) };
        (result == 0).then(|| id.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    /// The login name of `uid`, from the system and not from the environment.
    pub fn account(uid: u32) -> Option<String> {
        user(uid).map(|(account, _)| account)
    }

    /// The login name and the home folder of `uid`.
    pub fn user(uid: u32) -> Option<(String, String)> {
        let mut buffer = vec![0 as c_char; 16 * 1024];
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut found = std::ptr::null_mut();
        // SAFETY: every pointer is to a local that outlives the call, and `buffer.len()` is the
        // buffer's own length.
        let result = unsafe {
            libc::getpwuid_r(
                uid,
                entry.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &raw mut found,
            )
        };
        if result != 0 || found.is_null() {
            return None;
        }
        // SAFETY: on success `found` is `entry`, filled in, and both are C strings in `buffer`.
        let (name, home) = unsafe {
            (
                CStr::from_ptr((*found).pw_name),
                CStr::from_ptr((*found).pw_dir),
            )
        };
        let text = |text: &CStr| text.to_str().ok().map(str::to_owned);
        Some((text(name)?, text(home)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::copilot::servers;
    use crate::config::model::ServerProfile;

    const MACHINE: &str = "0F1E2D3C-0000-4000-8000-1234567890AB";

    fn computer() -> Local {
        Local::new(Site::Computer, MACHINE, 501, "alice").unwrap()
    }

    /// Everything an identity stands for changes it, and only that: the machine or distribution,
    /// the account, the target and the kind of place.
    #[test]
    fn an_identity_is_one_place_and_account() {
        let base = computer().identity("@local-macos");
        assert_eq!(base, computer().identity("@local-macos"));
        assert_eq!(base.as_str().len(), "sha256:".len() + 64);
        assert!(!base.as_str().contains("alice"));
        let site = |site, unique, uid, account| {
            Local::new(site, unique, uid, account)
                .unwrap()
                .identity("@local-macos")
        };
        let ubuntu = || Site::Wsl("Ubuntu".into());
        let others = [
            computer().identity("@local-macos-readonly"),
            site(
                Site::Computer,
                "1f1e2d3c-0000-4000-8000-1234567890ab",
                501,
                "alice",
            ),
            site(Site::Computer, MACHINE, 502, "alice"),
            site(Site::Computer, MACHINE, 501, "bob"),
            // The same ids as another kind of place.
            site(ubuntu(), MACHINE, 501, "alice"),
        ];
        for (index, other) in others.iter().enumerate() {
            assert_ne!(*other, base, "{index}");
            assert!(!others[..index].contains(other), "{index}");
        }
        // Reinstalled under the same name; and only renamed.
        let old = site(ubuntu(), "{aaaa}", 1000, "alice");
        assert_ne!(site(ubuntu(), "{bbbb}", 1000, "alice"), old);
        assert_eq!(site(Site::Wsl("Work".into()), "{AAAA}", 1000, "alice"), old);
    }

    /// A command is taken on this computer in Read-write mode only, which someone has to say. The
    /// mode makes it another place to compare, with the same identity.
    #[test]
    fn only_read_write_mode_takes_commands() {
        let run = |local: &Local| {
            let tools = tools(local.place(), local.takes_commands()).unwrap();
            tools.contains_key(servers::RUN_TOOL)
        };
        let unsaid = computer();
        let read_write = computer().in_mode(true);
        assert!(!unsaid.takes_commands() && !run(&unsaid));
        assert!(read_write.takes_commands());
        assert_eq!(run(&read_write), super::super::local_runs::SUPPORTED);
        assert_eq!(read_write.clone().in_mode(false), unsaid);
        assert_ne!(read_write, unsaid);
        assert_eq!(read_write.identity("@local"), unsaid.identity("@local"));
        let ubuntu = Local::new(Site::Wsl("Ubuntu".into()), "id-1", 1000, "alice").unwrap();
        assert!(!ubuntu.in_mode(true).takes_commands());
    }

    /// No saved server can have a local identity, not even one whose fields repeat a local one's.
    #[test]
    fn a_server_never_has_a_local_identity() {
        let profile = ServerProfile {
            id: "@local-macos".into(),
            host: MACHINE.into(),
            port: 501,
            username: "alice".into(),
            ..ServerProfile::default()
        };
        assert_ne!(
            servers::authenticated(&profile, "computer"),
            computer().identity("@local-macos")
        );
    }

    #[test]
    fn a_place_without_an_id_or_account_has_no_identity() {
        for (unique, account) in [
            ("", "alice"),
            (" ", "alice"),
            ("00000000-0000-0000-0000-000000000000", "alice"),
            (MACHINE, ""),
        ] {
            assert!(Local::new(Site::Computer, unique, 501, account).is_none());
        }
    }

    /// The id Windows gives an installation tells it from a later one of the same name, however it
    /// is written. Where there are no distributions, none runs.
    #[test]
    fn a_distribution_installed_again_is_not_the_one_that_was_opened() {
        let opened = Local::new(Site::Wsl("Ubuntu".into()), "{AAAA-1}", 1000, "alice").unwrap();
        assert!(opened.is_installation(" {aaaa-1}\n"));
        assert!(!opened.is_installation("{aaaa-2}") && !opened.is_installation(""));
        assert!(computer().runs());
        #[cfg(not(windows))]
        assert!(!opened.runs());
    }

    /// Whatever root is called there. An ordinary account may have any name.
    #[test]
    fn root_has_no_identity_in_a_local_place() {
        for site in [Site::Wsl("Ubuntu".into()), Site::Computer] {
            for account in ["root", "alice"] {
                assert!(Local::new(site.clone(), MACHINE, 0, account).is_none());
            }
            assert!(Local::new(site, MACHINE, 1000, "root").is_some());
        }
    }

    #[test]
    fn words_about_a_server_become_words_about_the_place() {
        let text = "Ask about this server. The server's disks. This server is on the server list.";
        assert_eq!(Place::Server.says(text), text);
        assert_eq!(
            Place::Computer.says(text),
            "Ask about this computer. This computer's disks. This computer is on this computer list."
        );
        assert_eq!(
            Place::Wsl.says("one of this server's terminal tabs"),
            "one of this WSL distribution's terminal tabs"
        );
        let mut value = json!({"the server": ["the server", 1, {"a": "this server"}]});
        Place::Computer.describes(&mut value);
        assert_eq!(
            value,
            json!({"the server": ["this computer", 1, {"a": "this computer"}]})
        );
    }

    /// Nothing changes a local place but a command on this Mac, in a build that runs them. In a
    /// distribution nothing does, in any build.
    #[test]
    fn only_commands_on_this_mac_change_a_local_place() {
        assert_eq!(tools(Place::Server, true), None);
        // A distribution is read as this computer is: the process list asks there too.
        let reads = tools(Place::Computer, false).unwrap();
        assert!(reads.values().all(|class| *class != ToolClass::Change));
        for tool in [servers::RUN_TOOL, servers::EDIT_TOOL, servers::TASK_TOOL] {
            assert!(!reads.contains_key(tool), "{tool}");
        }
        for commands in [false, true] {
            assert_eq!(tools(Place::Wsl, commands).as_ref(), Some(&reads));
        }
        let mut with_commands = tools(Place::Computer, true).unwrap();
        let run = with_commands.remove(servers::RUN_TOOL);
        assert_eq!(run, cfg!(target_os = "macos").then_some(ToolClass::Change));
        assert_eq!(with_commands, reads);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn this_computer_is_found_and_stays_itself() {
        let found = Local::this_computer().unwrap();
        assert_eq!(found, Local::this_computer().unwrap());
        assert_eq!(found.place(), Place::Computer);
        assert!(!found.account.is_empty());
    }
}
