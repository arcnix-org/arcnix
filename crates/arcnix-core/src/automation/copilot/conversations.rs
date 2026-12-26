//! The conversation index, `conversations.json` (design: Conversations, Server identity, Recipient
//! binding).
//!
//! - A conversation belongs to one server identity for life, and to one recipient until the person
//!   rebinds it with Continue with this provider. Both are checked for every send and tool call.
//! - Opening the panel resumes the most recent conversation with the same identity and recipient.
//!   History lists the server's conversations; those of an earlier identity or another recipient
//!   are read-only.
//! - Delete conversation is not offered (decision 7): entries stay until Delete all copilot data,
//!   which removes the whole copilot folder. Probe sessions are kept for the same reason, hidden
//!   from History.
//!
//! One process owns the copilot (`lifecycle.lock`), and it alone writes the index.
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::servers::Identity;
use crate::config::store::{Publication, PublicationLost, commit_document, sync_document_parent};

pub const FILE: &str = "conversations.json";
const VERSION: u32 = 1;
const MAX_BYTES: u64 = 8 * 1024 * 1024;
/// Titles are one line of at most this many characters.
pub const MAX_TITLE_CHARS: usize = 60;

/// A conversation as the index records it. Titles are the only conversation text kept here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conversation {
    pub session_id: String,
    /// The server profile, so History also finds the conversations of its earlier identities.
    pub server: String,
    pub identity: Identity,
    pub recipient: String,
    /// The provider's name, shown on a conversation bound to another recipient.
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// Unix seconds.
    pub created: i64,
    pub last_used: i64,
    /// The durable kernel list's version, checked when the session was first opened. Every reopen
    /// checks the list against it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_list_version: Option<i64>,
    /// The last event the panel applied, passed as `after` when the session is reopened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Cursor>,
}

/// A position in a session's event stream, as the runtime gives it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    pub stream: String,
    pub seq: u64,
}

/// How a conversation's session is opened (slice 5 review 3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opening {
    /// Created by this index and never opened: open it, then set its kernel list.
    New,
    /// Opened before: check the kernel list against its version, and replay after its cursor.
    Existing {
        tool_list_version: i64,
        after: Option<Cursor>,
    },
}

/// What a conversation allows now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Standing {
    /// Same identity and recipient: it can be resumed with tools.
    Current,
    /// Made under another identity of the server (an edit or a replaced host key), or the server
    /// has no verified identity now. Read-only while that lasts: only the identity it was made
    /// under, the very same digest, resumes it (see `servers`).
    PreviousIdentity,
    /// Bound to another recipient. Read-only until the person continues it with this provider.
    OtherRecipient,
}

/// Why a conversation's session is not opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenRefused {
    ReloadRequired,
    Unknown,
    /// Its first open did not finish, so its kernel list cannot be checked.
    Interrupted,
}

impl OpenRefused {
    pub fn message(&self) -> &'static str {
        match self {
            Self::ReloadRequired => Refused::ReloadRequired.message(),
            Self::Unknown => Refused::Unknown.message(),
            Self::Interrupted => {
                "This conversation's first opening did not finish, so it cannot be resumed. Start a new conversation."
            }
        }
    }
}

/// Why a send or tool call on a session is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    ReloadRequired,
    Unknown,
    Probe,
    UnconfirmedBinding,
    PreviousIdentity,
    OtherRecipient,
}

impl Refused {
    pub fn message(&self) -> &'static str {
        match self {
            Self::ReloadRequired => {
                "The conversation index changed on disk. Restart the copilot to reload it."
            }
            Self::Unknown => "This conversation is not in the copilot's index.",
            Self::Probe => "A connection test is not a conversation.",
            Self::UnconfirmedBinding => {
                "The conversation provider could not be saved reliably. Try again before sending."
            }
            Self::PreviousIdentity => {
                "This conversation belongs to the server's previous identity. It is kept as read-only history."
            }
            Self::OtherRecipient => {
                "This conversation is bound to another provider. Continue with this provider first."
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Probe {
    session_id: String,
    created: i64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    #[serde(default)]
    conversations: Vec<Conversation>,
    #[serde(default)]
    probes: Vec<Probe>,
}

/// The index, loaded from and saved to one file.
#[derive(Debug)]
pub struct Index {
    path: PathBuf,
    conversations: Vec<Conversation>,
    probes: Vec<Probe>,
    /// Conversations this index started and that were not opened yet. Only these may be opened as
    /// new: a saved conversation without a version had an interrupted first open, and setting its
    /// kernel list again could overwrite a list the runtime already holds.
    fresh: HashSet<String>,
    // One writer owns the entire index. A directory flush covers all published bindings.
    binding_sync_pending: AtomicBool,
    // A failed Continue may already have published its new recipient, but the
    // host has no registration. Keep the previous label and explicit retry action.
    retry_continue: HashMap<String, String>,
    reload_required: AtomicBool,
}

impl Index {
    /// Loads the index in `folder`; a missing file is an empty index. A file that cannot be read is
    /// an error and is left as it is.
    pub fn load(folder: &Path) -> Result<Self> {
        let path = folder.join(FILE);
        let document = Self::read_document(&path)?;
        let index = Self {
            // A previous process could have exited after a rename but before the flush.
            binding_sync_pending: AtomicBool::new(
                !document.conversations.is_empty() || !document.probes.is_empty(),
            ),
            path,
            conversations: document.conversations,
            probes: document.probes,
            fresh: HashSet::new(),
            retry_continue: HashMap::new(),
            reload_required: AtomicBool::new(false),
        };
        index.validate()?;
        if index.confirm_bindings() == Err(Refused::ReloadRequired) {
            bail!(Refused::ReloadRequired.message());
        }
        Ok(index)
    }

    pub(super) fn reload_required(&self) -> bool {
        self.reload_required.load(Ordering::Relaxed)
    }

    // A previously unconfirmed index must still be the one on disk. A missing,
    // unreadable or different document is never a safe base for the next write.
    fn verify_current(&self) -> Result<(), Refused> {
        if self.reload_required() {
            return Err(Refused::ReloadRequired);
        }
        if (self.binding_sync_pending.load(Ordering::Relaxed) || !self.retry_continue.is_empty())
            && !Self::read_document(&self.path).is_ok_and(|disk| {
                disk.conversations == self.conversations && disk.probes == self.probes
            })
        {
            self.reload_required.store(true, Ordering::Relaxed);
            return Err(Refused::ReloadRequired);
        }
        Ok(())
    }

    /// Snapshot and history rendering must not flush or reread the index.
    pub(super) fn pending_refusal(&self) -> Option<Refused> {
        if self.reload_required() {
            Some(Refused::ReloadRequired)
        } else if self.binding_sync_pending.load(Ordering::Relaxed) {
            Some(Refused::UnconfirmedBinding)
        } else {
            None
        }
    }

    fn confirm_bindings(&self) -> Result<(), Refused> {
        if self.reload_required() {
            return Err(Refused::ReloadRequired);
        }
        if self.binding_sync_pending.load(Ordering::Relaxed) {
            let flushed = sync_document_parent(&self.path);
            self.verify_current()?;
            flushed.map_err(|_| Refused::UnconfirmedBinding)?;
            self.binding_sync_pending.store(false, Ordering::Relaxed);
        } else if !self.retry_continue.is_empty() {
            // An unrelated session still depends on that same published snapshot.
            self.verify_current()?;
        }
        Ok(())
    }

    fn before_change(&self) -> Result<()> {
        self.verify_current()
            .map_err(|refusal| anyhow::anyhow!(refusal.message()))
    }

    fn read_document(path: &Path) -> Result<Document> {
        Ok(match fs::metadata(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => Document {
                version: VERSION,
                conversations: Vec::new(),
                probes: Vec::new(),
            },
            Err(error) => return Err(error).context("Cannot read the conversation index"),
            Ok(meta) => {
                ensure!(
                    meta.len() <= MAX_BYTES,
                    "The conversation index is too large"
                );
                let bytes = fs::read(path).context("Cannot read the conversation index")?;
                let document: Document = serde_json::from_slice(&bytes)
                    .context("The conversation index is damaged; it was left unchanged")?;
                ensure!(
                    document.version == VERSION,
                    "The conversation index has version {}, not {VERSION}; it was left unchanged",
                    document.version
                );
                document
            }
        })
    }

    fn validate(&self) -> Result<()> {
        let mut ids: Vec<&str> = self
            .conversations
            .iter()
            .map(|c| c.session_id.as_str())
            .chain(self.probes.iter().map(|p| p.session_id.as_str()))
            .collect();
        ensure!(
            ids.iter().all(|id| valid_session_id(id)),
            "The conversation index holds an invalid session id"
        );
        ids.sort_unstable();
        let count = ids.len();
        ids.dedup();
        ensure!(
            ids.len() == count,
            "The conversation index lists a session twice"
        );
        Ok(())
    }

    /// The file's bytes without the newline `commit_document` adds.
    fn encoded(&self) -> Result<Vec<u8>> {
        #[derive(Serialize)]
        struct Saved<'a> {
            version: u32,
            conversations: &'a [Conversation],
            probes: &'a [Probe],
        }
        Ok(serde_json::to_vec_pretty(&Saved {
            version: VERSION,
            conversations: &self.conversations,
            probes: &self.probes,
        })?)
    }

    /// Writes the index, unless the file would be larger than `load` accepts: an index that saves
    /// must load again (slice 5 review 2, finding 3).
    fn save(&mut self) -> Result<Publication> {
        ensure!(!self.reload_required(), Refused::ReloadRequired.message());
        let bytes = self.encoded()?;
        // `commit_document` ends the file with a newline.
        let file_size = bytes.len() as u64 + 1;
        ensure!(
            file_size <= MAX_BYTES,
            "The conversation index is full. Delete all copilot data to start again."
        );
        commit_document(&self.path, &bytes)
            .inspect_err(|error| {
                if error.is::<PublicationLost>() {
                    // The active path no longer contains our index. Only a new load
                    // can authorize further sends or overwriting that document.
                    self.reload_required.store(true, Ordering::Relaxed);
                }
            })
            .context("Cannot save the conversation index")
    }

    /// Records a new conversation and returns it.
    pub fn start(
        &mut self,
        server: &str,
        identity: &Identity,
        recipient: &str,
        provider: &str,
        now: i64,
    ) -> Result<Conversation> {
        self.before_change()?;
        let conversation = Conversation {
            session_id: new_session_id()?,
            server: server.to_owned(),
            identity: identity.clone(),
            recipient: recipient.to_owned(),
            provider: provider.to_owned(),
            title: String::new(),
            created: now,
            last_used: now,
            tool_list_version: None,
            cursor: None,
        };
        self.conversations.push(conversation.clone());
        let publication = self.save_or_undo(|index| {
            index.conversations.pop();
        })?;
        self.binding_sync_pending
            .store(publication.require_sync().is_err(), Ordering::Relaxed);
        self.fresh.insert(conversation.session_id.clone());
        Ok(conversation)
    }

    /// Records a probe session, hidden from History, and returns its id.
    pub fn start_probe(&mut self, now: i64) -> Result<String> {
        self.before_change()?;
        let session_id = new_session_id()?;
        self.probes.push(Probe {
            session_id: session_id.clone(),
            created: now,
        });
        self.save_or_undo(|index| {
            index.probes.pop();
        })?;
        Ok(session_id)
    }

    /// Saves, or puts the change back with `undo` when the file cannot be written, so memory never
    /// holds what the disk does not.
    fn save_or_undo(&mut self, undo: impl FnOnce(&mut Self)) -> Result<Publication> {
        let result = self.save();
        if result.is_err() {
            undo(self);
        }
        result
    }

    fn update(&mut self, session_id: &str, change: impl FnOnce(&mut Conversation)) -> Result<()> {
        self.publish_update(session_id, change).map(drop)
    }

    fn publish_update(
        &mut self,
        session_id: &str,
        change: impl FnOnce(&mut Conversation),
    ) -> Result<Publication> {
        self.before_change()?;
        let Some(position) = self
            .conversations
            .iter()
            .position(|c| c.session_id == session_id)
        else {
            bail!(Refused::Unknown.message());
        };
        let before = self.conversations[position].clone();
        change(&mut self.conversations[position]);
        self.save_or_undo(|index| index.conversations[position] = before)
    }

    /// How to open `session_id`'s session. A saved conversation without a checked kernel list
    /// version is refused rather than opened as new.
    pub fn opening(&self, session_id: &str) -> Result<Opening, OpenRefused> {
        if self.reload_required() {
            return Err(OpenRefused::ReloadRequired);
        }
        let conversation = self
            .conversations
            .iter()
            .find(|c| c.session_id == session_id)
            .ok_or(OpenRefused::Unknown)?;
        match conversation.tool_list_version {
            Some(tool_list_version) => Ok(Opening::Existing {
                tool_list_version,
                after: conversation.cursor.clone(),
            }),
            None if self.fresh.contains(session_id) => Ok(Opening::New),
            None => Err(OpenRefused::Interrupted),
        }
    }

    /// Records a successful open: the checked version, kept for good, and the runtime's cursor.
    pub fn opened(
        &mut self,
        session_id: &str,
        tool_list_version: i64,
        cursor: Option<Cursor>,
    ) -> Result<()> {
        let known = self
            .conversations
            .iter()
            .find(|c| c.session_id == session_id)
            .and_then(|c| c.tool_list_version);
        ensure!(
            known.is_none_or(|known| known == tool_list_version),
            "The session's kernel tool list changed version"
        );
        let publication = self.publish_update(session_id, |c| {
            c.tool_list_version = Some(tool_list_version);
            if cursor.is_some() {
                c.cursor = cursor;
            }
        })?;
        if known.is_none() {
            // The first checked kernel list must survive a crash before any turn starts.
            self.binding_sync_pending
                .store(publication.require_sync().is_err(), Ordering::Relaxed);
        }
        self.fresh.remove(session_id);
        Ok(())
    }

    /// Records the last event the panel applied. A cursor never moves back within its stream.
    pub fn advance(&mut self, session_id: &str, cursor: Cursor) -> Result<()> {
        self.update(session_id, |c| {
            let behind = c
                .cursor
                .as_ref()
                .is_some_and(|now| now.stream == cursor.stream && now.seq >= cursor.seq);
            if !behind {
                c.cursor = Some(cursor);
            }
        })
    }

    /// A conversation of the index, whatever it allows now.
    pub fn conversation(&self, session_id: &str) -> Option<&Conversation> {
        self.conversations
            .iter()
            .find(|c| c.session_id == session_id)
    }

    /// Marks a conversation as used now.
    pub fn touch(&mut self, session_id: &str, now: i64) -> Result<()> {
        self.update(session_id, |c| c.last_used = c.last_used.max(now))
    }

    /// Sets a conversation's title, as one line of at most [`MAX_TITLE_CHARS`] characters.
    pub fn set_title(&mut self, session_id: &str, title: &str) -> Result<()> {
        let title = one_line(title);
        self.update(session_id, |c| c.title = title)
    }

    /// Continue with this provider: binds a conversation of this identity to `recipient`. The
    /// caller has shown what will be sent and the person has confirmed it. A conversation of an
    /// earlier identity is never rebound.
    pub fn rebind(
        &mut self,
        session_id: &str,
        identity: &Identity,
        recipient: &str,
        provider: &str,
    ) -> Result<()> {
        match self.check(session_id, identity, recipient) {
            Err(Refused::OtherRecipient) => {}
            Ok(_) => return Ok(()),
            Err(refused) => bail!(refused.message()),
        }
        let previous = self.conversation(session_id).unwrap().provider.clone();
        let publication = self.publish_update(session_id, |c| {
            c.recipient = recipient.to_owned();
            c.provider = provider.to_owned();
        })?;
        // Never undo a visible rename. The send gate must confirm persistence first,
        // or a crash could expose the next provider's messages to the previous one.
        if let Err(error) = publication.require_sync() {
            self.retry_continue
                .entry(session_id.to_owned())
                .or_insert(previous);
            return Err(error);
        }
        self.retry_continue.remove(session_id);
        self.binding_sync_pending.store(false, Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn previous_provider(&self, session_id: &str) -> Option<&str> {
        self.retry_continue.get(session_id).map(String::as_str)
    }

    /// The binding check for every send and tool call: the session is a conversation of this
    /// identity, bound to this recipient.
    pub fn check(
        &self,
        session_id: &str,
        identity: &Identity,
        recipient: &str,
    ) -> Result<&Conversation, Refused> {
        let conversation = self.binding(session_id, identity, recipient)?;
        self.confirm_bindings()?;
        Ok(conversation)
    }

    /// The in-memory binding for display. Only `check` authorizes a send or tool.
    pub(super) fn binding(
        &self,
        session_id: &str,
        identity: &Identity,
        recipient: &str,
    ) -> Result<&Conversation, Refused> {
        if self.reload_required() {
            return Err(Refused::ReloadRequired);
        }
        let Some(conversation) = self
            .conversations
            .iter()
            .find(|c| c.session_id == session_id)
        else {
            return Err(if self.probes.iter().any(|p| p.session_id == session_id) {
                Refused::Probe
            } else {
                Refused::Unknown
            });
        };
        match standing(conversation, Some(identity), recipient) {
            Standing::Current if self.retry_continue.contains_key(session_id) => {
                Err(Refused::OtherRecipient)
            }
            Standing::Current => Ok(conversation),
            Standing::PreviousIdentity => Err(Refused::PreviousIdentity),
            Standing::OtherRecipient => Err(Refused::OtherRecipient),
        }
    }

    /// The conversation opening the panel resumes: the most recently used one of this identity and
    /// recipient. `None` starts a new conversation.
    pub fn resume(&self, identity: &Identity, recipient: &str) -> Option<&Conversation> {
        if self.reload_required() {
            return None;
        }
        self.conversations
            .iter()
            .filter(|c| !self.retry_continue.contains_key(&c.session_id))
            .filter(|c| standing(c, Some(identity), recipient) == Standing::Current)
            .max_by_key(|c| (c.last_used, c.created))
    }

    /// The server's conversations, most recently used first, with what each allows now.
    /// `identity` is `None` while the server has no verified identity.
    pub fn history(
        &self,
        server: &str,
        identity: Option<&Identity>,
        recipient: &str,
    ) -> Vec<(Conversation, Standing)> {
        let mut listed: Vec<(Conversation, Standing)> = self
            .conversations
            .iter()
            // The stable sort keeps the last insertion first on same-second ties,
            // just as resume's max_by_key chooses the last maximum.
            .rev()
            .filter(|c| c.server == server || identity == Some(&c.identity))
            .map(|c| {
                let mut status = standing(c, identity, recipient);
                let mut shown = c.clone();
                if let Some(previous) = self.previous_provider(&c.session_id) {
                    if status == Standing::Current {
                        status = Standing::OtherRecipient;
                    }
                    shown.provider = previous.to_owned();
                }
                (shown, status)
            })
            .collect();
        listed.sort_by_key(|(c, _)| std::cmp::Reverse((c.last_used, c.created)));
        listed
    }

    pub fn probe_ids(&self) -> impl Iterator<Item = &str> {
        self.probes.iter().map(|p| p.session_id.as_str())
    }
}

fn standing(conversation: &Conversation, identity: Option<&Identity>, recipient: &str) -> Standing {
    if identity != Some(&conversation.identity) {
        Standing::PreviousIdentity
    } else if conversation.recipient != recipient {
        Standing::OtherRecipient
    } else {
        Standing::Current
    }
}

fn one_line(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let cleaned: String = joined.chars().filter(|c| !c.is_control()).collect();
    cleaned.chars().take(MAX_TITLE_CHARS).collect()
}

/// `_main:api:` and a random UUID: the form the `_main` profile's sessions take.
fn new_session_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("Cannot create a session id: {e}"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "_main:api:{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

fn valid_session_id(id: &str) -> bool {
    id.strip_prefix("_main:api:").is_some_and(|uuid| {
        uuid.len() == 36
            && uuid.char_indices().all(|(i, c)| match i {
                8 | 13 | 18 | 23 => c == '-',
                _ => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(name: &str) -> Identity {
        serde_json::from_value(serde_json::json!(format!("sha256:{name}"))).unwrap()
    }

    #[test]
    fn a_missing_index_is_empty_and_a_damaged_one_is_left_alone() {
        let folder = tempfile::tempdir().unwrap();
        let index = Index::load(folder.path()).unwrap();
        assert_eq!(index.history("s", None, "r"), vec![]);
        assert!(!folder.path().join(FILE).exists(), "loading writes nothing");

        for damaged in [
            "{".to_owned(),
            r#"{"version":2,"conversations":[]}"#.to_owned(),
            r#"{"version":1,"conversations":[],"extra":1}"#.to_owned(),
            r#"{"version":1,"probes":[{"session_id":"not-a-session","created":1}]}"#.to_owned(),
            format!(
                r#"{{"version":1,"probes":[{{"session_id":"{id}","created":1}},{{"session_id":"{id}","created":2}}]}}"#,
                id = new_session_id().unwrap()
            ),
        ] {
            fs::write(folder.path().join(FILE), &damaged).unwrap();
            assert!(Index::load(folder.path()).is_err(), "{damaged}");
            assert_eq!(
                fs::read_to_string(folder.path().join(FILE)).unwrap(),
                damaged
            );
        }
    }

    #[test]
    fn conversations_are_saved_and_resumed_by_identity_and_recipient() {
        let folder = tempfile::tempdir().unwrap();
        let (web, db) = (identity("web"), identity("db"));
        let mut index = Index::load(folder.path()).unwrap();
        let first = index.start("server-1", &web, "r1", "OpenAI", 100).unwrap();
        assert!(valid_session_id(&first.session_id));
        let second = index.start("server-1", &web, "r1", "OpenAI", 200).unwrap();
        index.start("server-2", &db, "r1", "OpenAI", 300).unwrap();
        index
            .set_title(&first.session_id, "  Why is\nnginx\tdown?\u{7}  ")
            .unwrap();
        index.touch(&first.session_id, 400).unwrap();
        index.touch(&first.session_id, 50).unwrap();

        let index = Index::load(folder.path()).unwrap();
        let resumed = index.resume(&web, "r1").unwrap();
        assert_eq!(
            (
                resumed.session_id.as_str(),
                resumed.title.as_str(),
                resumed.last_used
            ),
            (first.session_id.as_str(), "Why is nginx down?", 400),
            "the most recently used, never moved back in time"
        );
        assert!(
            index.resume(&web, "r2").is_none(),
            "another recipient starts anew"
        );
        let listed: Vec<String> = index
            .history("server-1", Some(&web), "r1")
            .into_iter()
            .map(|(c, _)| c.session_id)
            .collect();
        assert_eq!(listed, [first.session_id.clone(), second.session_id]);
        assert_eq!(one_line(&"x".repeat(200)).chars().count(), MAX_TITLE_CHARS);
    }

    #[test]
    fn earlier_identities_and_other_recipients_are_read_only() {
        let folder = tempfile::tempdir().unwrap();
        let (old, new) = (identity("old"), identity("new"));
        let mut index = Index::load(folder.path()).unwrap();
        let before_edit = index.start("server-1", &old, "r1", "OpenAI", 1).unwrap();
        let other_provider = index.start("server-1", &new, "r0", "DeepSeek", 2).unwrap();
        let current = index.start("server-1", &new, "r1", "OpenAI", 3).unwrap();

        let standings: Vec<(String, Standing)> = index
            .history("server-1", Some(&new), "r1")
            .into_iter()
            .map(|(c, s)| (c.session_id, s))
            .collect();
        assert_eq!(
            standings,
            [
                (current.session_id.clone(), Standing::Current),
                (other_provider.session_id.clone(), Standing::OtherRecipient),
                (before_edit.session_id.clone(), Standing::PreviousIdentity),
            ]
        );
        // Without a verified identity nothing can be resumed.
        assert!(
            index
                .history("server-1", None, "r1")
                .iter()
                .all(|(_, s)| *s == Standing::PreviousIdentity)
        );

        assert_eq!(
            index
                .check(&before_edit.session_id, &new, "r1")
                .unwrap_err(),
            Refused::PreviousIdentity
        );
        assert_eq!(
            index
                .check(&other_provider.session_id, &new, "r1")
                .unwrap_err(),
            Refused::OtherRecipient
        );
        assert!(index.check(&current.session_id, &new, "r1").is_ok());
        assert_eq!(
            index.check(&current.session_id, &new, "r2").unwrap_err(),
            Refused::OtherRecipient,
            "a recipient change blocks sending on the current conversation too"
        );

        // Continue with this provider rebinds within the identity, never across identities.
        assert!(
            index
                .rebind(&before_edit.session_id, &new, "r1", "OpenAI")
                .is_err()
        );
        index
            .rebind(&other_provider.session_id, &new, "r1", "OpenAI")
            .unwrap();
        let index = Index::load(folder.path()).unwrap();
        let rebound = index.check(&other_provider.session_id, &new, "r1").unwrap();
        assert_eq!(rebound.provider, "OpenAI");
        assert_eq!(
            index
                .check(&before_edit.session_id, &old, "r1")
                .map(|c| &c.session_id),
            Ok(&before_edit.session_id),
            "it still belongs to its own identity"
        );
    }

    /// Slice 5 review 2: A → B → A. At B the conversation made at A is refused and a new one
    /// starts; back at A, the identity it was made under, it resumes.
    #[test]
    fn a_conversation_returns_with_its_identity() {
        let folder = tempfile::tempdir().unwrap();
        let (a, b) = (identity("a"), identity("b"));
        let mut index = Index::load(folder.path()).unwrap();
        let at_a = index.start("server-1", &a, "r1", "OpenAI", 1).unwrap();

        assert_eq!(
            index.check(&at_a.session_id, &b, "r1").unwrap_err(),
            Refused::PreviousIdentity
        );
        assert!(index.resume(&b, "r1").is_none());
        assert!(index.rebind(&at_a.session_id, &b, "r1", "OpenAI").is_err());
        let at_b = index.start("server-1", &b, "r1", "OpenAI", 2).unwrap();
        assert_eq!(
            index.history("server-1", Some(&b), "r1")[1],
            (at_a.clone(), Standing::PreviousIdentity)
        );

        let index = Index::load(folder.path()).unwrap();
        assert_eq!(index.check(&at_a.session_id, &a, "r1"), Ok(&at_a));
        assert_eq!(index.resume(&a, "r1"), Some(&at_a));
        assert_eq!(
            index.check(&at_b.session_id, &a, "r1").unwrap_err(),
            Refused::PreviousIdentity
        );
    }

    /// Slice 5 review 3: only a conversation this index started and never opened is opened as
    /// new. Once opened, its version and cursor are kept; a saved conversation without a version is
    /// refused rather than reset.
    #[test]
    fn a_conversation_is_opened_as_new_only_once() {
        let folder = tempfile::tempdir().unwrap();
        let web = identity("web");
        let mut index = Index::load(folder.path()).unwrap();
        let opened = index.start("server-1", &web, "r1", "OpenAI", 1).unwrap();
        let interrupted = index.start("server-1", &web, "r1", "OpenAI", 2).unwrap();
        assert_eq!(index.opening(&opened.session_id), Ok(Opening::New));
        let cursor = |seq| Cursor {
            stream: "s1".into(),
            seq,
        };
        index
            .opened(&opened.session_id, 3, Some(cursor(10)))
            .unwrap();
        index.advance(&opened.session_id, cursor(12)).unwrap();
        index.advance(&opened.session_id, cursor(11)).unwrap();
        assert!(
            index.opened(&opened.session_id, 4, None).is_err(),
            "the version is kept for good"
        );

        let index = Index::load(folder.path()).unwrap();
        assert_eq!(
            index.opening(&opened.session_id),
            Ok(Opening::Existing {
                tool_list_version: 3,
                after: Some(cursor(12)),
            })
        );
        assert_eq!(
            index.opening(&interrupted.session_id),
            Err(OpenRefused::Interrupted),
            "never silently new again"
        );
        assert_eq!(
            index.opening("_main:api:00000000-0000-4000-8000-000000000000"),
            Err(OpenRefused::Unknown)
        );
    }

    #[test]
    fn probes_are_kept_hidden_and_never_take_tools() {
        let folder = tempfile::tempdir().unwrap();
        let web = identity("web");
        let mut index = Index::load(folder.path()).unwrap();
        let probe = index.start_probe(1).unwrap();
        let index = Index::load(folder.path()).unwrap();
        assert_eq!(index.probe_ids().collect::<Vec<_>>(), [probe.as_str()]);
        assert!(index.history("server-1", Some(&web), "r1").is_empty());
        assert!(index.resume(&web, "r1").is_none());
        assert_eq!(index.check(&probe, &web, "r1").unwrap_err(), Refused::Probe);
        assert_eq!(
            index
                .check("_main:api:00000000-0000-4000-8000-000000000000", &web, "r1")
                .unwrap_err(),
            Refused::Unknown
        );
    }

    /// Slice 5 review 2, finding 3: a change that would make the file larger than `load` accepts
    /// is refused, and disk, memory and the next load stay as they were. A change that ends
    /// exactly at the limit is saved and loads.
    #[test]
    fn the_index_never_grows_past_what_loads() {
        let folder = tempfile::tempdir().unwrap();
        let web = identity("web");
        let file = folder.path().join(FILE);
        let entry = |provider: String| Conversation {
            session_id: new_session_id().unwrap(),
            server: "server-1".into(),
            identity: web.clone(),
            recipient: "r1".into(),
            provider,
            title: String::new(),
            created: 1,
            last_used: 1,
            tool_list_version: None,
            cursor: None,
        };
        let mut index = Index::load(folder.path()).unwrap();
        // Fill to within one entry of 50 bytes below the limit, then pad one provider name to
        // exactly 50 bytes below it. Every entry has the same length.
        let size = |index: &Index| index.encoded().unwrap().len() as u64 + 1;
        index.conversations.push(entry(String::new()));
        let one = size(&index);
        index.conversations.push(entry(String::new()));
        let per_entry = size(&index) - one;
        let count = (MAX_BYTES - 50 - (one - per_entry)) / per_entry;
        while (index.conversations.len() as u64) < count {
            index.conversations.push(entry(String::new()));
        }
        let gap = MAX_BYTES - 50 - size(&index);
        assert!(gap < per_entry);
        index.conversations[0].provider = "p".repeat(gap as usize);
        assert_eq!(size(&index), MAX_BYTES - 50);
        index.save().unwrap();
        let target = index.conversations[1].session_id.clone();

        // A title that brings the file to exactly the limit is saved, and loads.
        index.set_title(&target, "a").unwrap();
        let fitting = 1 + (MAX_BYTES - size(&index)) as usize;
        assert!(fitting <= MAX_TITLE_CHARS, "{fitting}");
        index.set_title(&target, &"a".repeat(fitting)).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().len(), MAX_BYTES);
        let reloaded = Index::load(folder.path()).unwrap();
        assert_eq!(
            reloaded.history("server-1", Some(&web), "r1").len(),
            index.conversations.len()
        );

        // One byte more, a new conversation or a probe: refused, with nothing changed.
        let bytes = fs::read(&file).unwrap();
        let conversations = index.conversations.clone();
        assert!(index.set_title(&target, &"a".repeat(fitting + 1)).is_err());
        assert!(index.start("server-1", &web, "r1", "OpenAI", 2).is_err());
        assert!(index.start_probe(3).is_err());
        assert_eq!(index.conversations, conversations);
        assert_eq!(index.probe_ids().count(), 0);
        assert_eq!(fs::read(&file).unwrap(), bytes);
        let reloaded = Index::load(folder.path()).unwrap();
        assert_eq!(reloaded.conversations, conversations);
    }

    #[cfg(unix)]
    #[test]
    fn a_replacement_during_load_or_a_sync_retry_never_authorizes_the_old_index() {
        use crate::config::store::{BEFORE_DIRECTORY_SYNC, FAIL_NEXT_DIRECTORY_SYNC};
        for during_load in [true, false] {
            let folder = tempfile::tempdir().unwrap();
            let mut index = Index::load(folder.path()).unwrap();
            let web = identity("web");
            let session = index
                .start("server", &web, "a", "First", 1)
                .unwrap()
                .session_id;
            if !during_load {
                FAIL_NEXT_DIRECTORY_SYNC.set(true);
                index = Index::load(folder.path()).unwrap();
            }
            BEFORE_DIRECTORY_SYNC.set(Some(|parent| fs::remove_file(parent.join(FILE)).unwrap()));
            if during_load {
                assert!(Index::load(folder.path()).is_err());
            } else {
                assert_eq!(
                    index.check(&session, &web, "a"),
                    Err(Refused::ReloadRequired)
                );
                assert!(index.set_title(&session, "stale").is_err());
                assert!(index.start_probe(2).is_err());
            }
            assert!(!folder.path().join(FILE).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_lost_publication_disables_the_old_index_until_reload() {
        let folder = tempfile::tempdir().unwrap();
        let mut index = Index::load(folder.path()).unwrap();
        let web = identity("web");
        let session = index
            .start("server", &web, "a", "First", 1)
            .unwrap()
            .session_id;
        index.opened(&session, 1, None).unwrap();
        crate::config::store::BEFORE_DIRECTORY_SYNC.set(Some(|parent| {
            let path = parent.join(FILE);
            fs::remove_file(&path).unwrap();
            fs::write(path, r#"{"version":1,"conversations":[]}"#).unwrap();
        }));
        assert!(
            index
                .set_title(&session, "changed")
                .unwrap_err()
                .is::<PublicationLost>()
        );
        let replacement = fs::read(folder.path().join(FILE)).unwrap();
        assert_eq!(
            index.check(&session, &web, "a"),
            Err(Refused::ReloadRequired)
        );
        assert_eq!(index.opening(&session), Err(OpenRefused::ReloadRequired));
        assert!(index.resume(&web, "a").is_none());
        assert!(index.touch(&session, 2).is_err());
        assert!(index.start_probe(2).is_err());
        assert!(index.start("server", &web, "a", "First", 2).is_err());
        assert_eq!(fs::read(folder.path().join(FILE)).unwrap(), replacement);
        let mut reloaded = Index::load(folder.path()).unwrap();
        assert!(reloaded.conversation(&session).is_none());
        reloaded.start("server", &web, "a", "First", 3).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_unrelated_session_cannot_send_after_a_pending_continue_snapshot_disappears() {
        let folder = tempfile::tempdir().unwrap();
        let mut index = Index::load(folder.path()).unwrap();
        let web = identity("web");
        let first = index
            .start("server", &web, "a", "First", 1)
            .unwrap()
            .session_id;
        let other = index
            .start("server", &web, "b", "Second", 2)
            .unwrap()
            .session_id;
        index.opened(&other, 1, None).unwrap();
        crate::config::store::FAIL_NEXT_DIRECTORY_SYNC.set(true);
        assert!(index.rebind(&first, &web, "b", "Second").is_err());
        fs::remove_file(folder.path().join(FILE)).unwrap();
        assert_eq!(index.check(&other, &web, "b"), Err(Refused::ReloadRequired));
        assert!(index.touch(&other, 3).is_err());
        assert!(!folder.path().join(FILE).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_published_rebind_blocks_sends_until_the_index_is_synced_even_after_reload() {
        use crate::config::store::FAIL_NEXT_DIRECTORY_SYNC;
        let folder = tempfile::tempdir().unwrap();
        let mut index = Index::load(folder.path()).unwrap();
        let web = identity("web");
        let session = index
            .start("server", &web, "a", "First", 1)
            .unwrap()
            .session_id;
        index.opened(&session, 1, None).unwrap();
        FAIL_NEXT_DIRECTORY_SYNC.set(true);
        assert!(index.rebind(&session, &web, "b", "Second").is_err());
        assert_eq!(index.conversation(&session).unwrap().recipient, "b");
        assert_eq!(
            index.check(&session, &web, "a"),
            Err(Refused::OtherRecipient)
        );
        FAIL_NEXT_DIRECTORY_SYNC.set(true);
        let reloaded = Index::load(folder.path()).unwrap();
        assert_eq!(index.conversations, reloaded.conversations);
        FAIL_NEXT_DIRECTORY_SYNC.set(true);
        assert_eq!(
            reloaded.check(&session, &web, "b"),
            Err(Refused::UnconfirmedBinding)
        );
        assert!(reloaded.check(&session, &web, "b").is_ok());
        // Neither a view refresh nor a successful unrelated save completes Continue.
        index.set_title(&session, "updated").unwrap();
        assert_eq!(
            index.check(&session, &web, "b"),
            Err(Refused::OtherRecipient)
        );
        assert_eq!(index.previous_provider(&session), Some("First"));
        assert_eq!(
            index.history("server", Some(&web), "b")[0].0.provider,
            "First"
        );
        assert!(index.resume(&web, "b").is_none());
        index.rebind(&session, &web, "b", "Second").unwrap();
        assert!(index.check(&session, &web, "b").is_ok());
        assert_eq!(index.previous_provider(&session), None);
        assert_eq!(
            index.history("server", Some(&web), "b")[0].0.provider,
            "Second"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_conversation_and_first_tool_list_require_a_flush_before_sending() {
        use crate::config::store::FAIL_NEXT_DIRECTORY_SYNC;
        let folder = tempfile::tempdir().unwrap();
        let mut index = Index::load(folder.path()).unwrap();
        let web = identity("web");
        FAIL_NEXT_DIRECTORY_SYNC.set(true);
        let session = index
            .start("server", &web, "a", "First", 1)
            .unwrap()
            .session_id;
        for opened in [false, true] {
            if opened {
                FAIL_NEXT_DIRECTORY_SYNC.set(true);
                index.opened(&session, 1, None).unwrap();
                assert!(matches!(
                    index.opening(&session),
                    Ok(Opening::Existing { .. })
                ));
            }
            FAIL_NEXT_DIRECTORY_SYNC.set(true);
            assert_eq!(
                index.check(&session, &web, "a"),
                Err(Refused::UnconfirmedBinding)
            );
            assert!(index.check(&session, &web, "a").is_ok());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_sync_warning_does_not_undo_a_published_title() {
        let folder = tempfile::tempdir().unwrap();
        let mut index = Index::load(folder.path()).unwrap();
        let conversation = index
            .start("server", &identity("web"), "r1", "OpenAI", 1)
            .unwrap();
        crate::config::store::FAIL_NEXT_DIRECTORY_SYNC.set(true);
        index.set_title(&conversation.session_id, "new").unwrap();
        assert_eq!(index.conversations[0].title, "new");
        let reloaded = Index::load(folder.path()).unwrap();
        assert_eq!(index.conversations, reloaded.conversations);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_save_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().unwrap();
        let web = identity("web");
        let mut index = Index::load(folder.path()).unwrap();
        let kept = index.start("server-1", &web, "r1", "OpenAI", 1).unwrap();
        fs::set_permissions(folder.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let failed = (
            index.start("server-1", &web, "r1", "OpenAI", 2).is_err(),
            index.set_title(&kept.session_id, "new").is_err(),
            index.start_probe(3).is_err(),
        );
        fs::set_permissions(folder.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(failed, (true, true, true));
        assert_eq!(index.history("server-1", Some(&web), "r1").len(), 1);
        assert_eq!(index.resume(&web, "r1").unwrap(), &kept);
        assert_eq!(index.probe_ids().count(), 0);
        let mode = fs::metadata(folder.path().join(FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "the index is private");
    }
}
