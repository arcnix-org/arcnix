//! Runs one approved command on a server (Octos M2b; design: Commands, Administrator path).
//!
//! The command is never part of what the SSH server is asked to start. That is a fixed helper,
//! which says it is ready, reads exactly one line, closes its input, says it started, runs the line
//! with the account's shell (`/bin/sh` for an administrator) and says how it ended. So:
//!
//! - **Signing in comes first.** For an administrator the helper runs through sudo: it is ready
//!   only once sudo accepted the account. A wrong password or a refusal ends before there is a
//!   command.
//! - **One step sends it.** The command line exists here only after [`Run::submit`] returned it,
//!   when the helper is ready. That step revalidates everything and writes the journal first.
//! - **A line cut short does not run.** The helper runs nothing unless it read a whole line.
//! - **An end must be proven.** The command shares the helper's stderr, and can find the name its
//!   reports carry in the process list. So with the command line the helper reads a random key,
//!   which it keeps in a variable of its own: it is in no argument, no environment and no input the
//!   command gets. Only a report with that key is an end. Anything else is output, and stays in it.
//! - **The SSH server is a second witness.** The helper never exits with status 0, so status 0 is
//!   libssh2 saying it got none, as when the connection was lost. It proves nothing. Any other
//!   status must agree with the report.
//! - **What does not agree is not known.** Without a proven end, or with two that differ, the
//!   outcome is unknown.
//!
//! This separates the command from the helper. It cannot make a server honest whose account or
//! root is already hostile: such a server can lie about everything.
//!
//! The reports are recognized however the connection splits them. Text the server prints after the
//! command was sent decides nothing: it is never read as a refusal or a prompt.
use std::cell::RefCell;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::executor::{Doubt, Fetch, Kind, Output, Run, RunEnd, Submission};
use super::journal::Finish;
use crate::automation::administrator::{Access, password_valid, sudo_refusal};
use crate::automation::remote_tasks::quote;
use crate::connection::remote::{CommandStream, RemoteSession, StagedInput};

/// How long output is still read after the command ended: something it left running in the
/// background may hold its output open.
const DRAIN: Duration = Duration::from_secs(2);
/// The most text kept from before the command was sent: sudo's own messages.
const PREAMBLE: usize = 16 * 1024;

/// What the helper exits with for a command that ended with 0 (see the module).
const ENDED_ZERO: i32 = 97;

/// `$1` is the run's name and `$2` the shell. Written on one line without single quotes or
/// backslashes, so every login shell passes it on as it is. Its variables are unset first: one the
/// account exports would otherwise hand the command their new values.
const HELPER: &str = r#"set +a; unset key line code; printf "<%s ready>" "$1" >&2; IFS= read -r key || exit 125; IFS= read -r line || exit 125; [ -n "$line" ] || exit 125; exec </dev/null; printf "<%s started>" "$1" >&2; "$2" -c "$line"; code=$?; printf "<%s finished %s %s>" "$1" "$code" "$key" >&2; [ "$code" = 0 ] && exit 97; exit "$code""#;
/// Starts [`HELPER`] (`$2`) as the account.
const AS_ACCOUNT: &str = r#"exec sh -c "$2" arcnix-copilot-run "$1" "${SHELL:-/bin/sh}""#;
/// Starts [`HELPER`] as root, through sudo unless the account is root. sudo speaks English, so its
/// refusals can be told apart; the command gets the server's own language.
const AS_ADMINISTRATOR: &str = r#"if [ "$(id -u)" = 0 ]; then exec sh -c "$2" arcnix-copilot-run "$1" /bin/sh; fi; command -v sudo >/dev/null 2>&1 || { printf "<%s nosudo>" "$1" >&2; exit 126; }; LC_ALL=C; export LC_ALL; exec sudo -S -p "<$1 password>" -- sh -c "unset LC_ALL; $2" arcnix-copilot-run "$1" /bin/sh"#;

/// Starts the program that saves a file edit ([`super::server_edits`]) as the account: `$2` is its
/// loader and `$3` the program. Nothing of the edit is in it. The system's own Python runs it,
/// which reads nothing of the account's.
const SAVE_AS_ACCOUNT: &str = r#"[ "$(uname -s)" = Linux ] && [ -x /usr/bin/python3 ] || { printf "<%s nopython>" "$1" >&2; exit 126; }; exec /usr/bin/python3 -I -c "$2" "$1" "$3""#;
/// Starts it as root, asking sudo as for a command.
const SAVE_AS_ADMINISTRATOR: &str = r#"[ "$(uname -s)" = Linux ] && [ -x /usr/bin/python3 ] || { printf "<%s nopython>" "$1" >&2; exit 126; }; if [ "$(id -u)" = 0 ]; then exec /usr/bin/python3 -I -c "$2" "$1" "$3"; fi; command -v sudo >/dev/null 2>&1 || { printf "<%s nosudo>" "$1" >&2; exit 126; }; LC_ALL=C; export LC_ALL; exec sudo -S -p "<$1 password>" -- /usr/bin/python3 -I -c "$2" "$1" "$3""#;
const LOADER: &str = "import base64,sys;exec(base64.b64decode(sys.argv[2]))";

/// Prints the effective user id a command of this account runs with. The system's own `id` comes
/// first, whatever the account put in its PATH.
const EFFECTIVE_ID: &str = r#"sh -c 'PATH=/usr/bin:/bin:/usr/sbin:/sbin:$PATH; export PATH; printf "<arcnix-euid %s>" "$(id -u)"'"#;
/// How long the server has to say it. The person waits for the card meanwhile.
const EFFECTIVE_ID_TIMEOUT: Duration = Duration::from_secs(5);

/// The effective user id of the session's account, before its command's card opens: `null` when the
/// server did not clearly say one. It runs the same way as the command later does, so the login
/// shell and the server's own rules count for both.
pub(super) fn account(session: &RemoteSession, read: &Fetch<'_>) -> Result<Value, String> {
    let mut said = Vec::new();
    session
        .exec_stream_checked(
            EFFECTIVE_ID,
            None,
            EFFECTIVE_ID_TIMEOUT,
            Some(read.cancel),
            false,
            |stream, bytes| {
                if matches!(stream, CommandStream::Stdout) {
                    ensure!(said.len() + bytes.len() <= PREAMBLE, "Too much output");
                    said.extend_from_slice(bytes);
                }
                Ok(())
            },
        )
        .map_err(|error| format!("{error:#}"))?;
    Ok(json!({"euid": effective_id(&String::from_utf8_lossy(&said))}))
}

/// The one id in what the server printed: startup files may print around it. Two are none.
fn effective_id(said: &str) -> Option<u32> {
    let mut found = said.split("<arcnix-euid ").skip(1);
    let (id, _) = found.next()?.split_once('>')?;
    let digits = !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit());
    (found.next().is_none() && digits).then(|| id.parse().ok())?
}

fn launcher(name: &str, administrator: bool) -> String {
    let outer = if administrator {
        AS_ADMINISTRATOR
    } else {
        AS_ACCOUNT
    };
    format!(
        "sh -c {} arcnix-copilot-run {} {}",
        quote(outer),
        quote(name),
        quote(HELPER)
    )
}

fn save_launcher(name: &str, administrator: bool, program: &str) -> String {
    use base64::Engine as _;
    let outer = if administrator {
        SAVE_AS_ADMINISTRATOR
    } else {
        SAVE_AS_ACCOUNT
    };
    let program = base64::engine::general_purpose::STANDARD.encode(program);
    format!(
        "sh -c {} arcnix-copilot-run {} {} {}",
        quote(outer),
        quote(name),
        quote(LOADER),
        quote(&program)
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Report {
    /// sudo asks for the password.
    Password,
    NoSudo,
    NoPython,
    Ready,
    Started,
    /// The command ended, proven with the run's key.
    Finished(i32),
}

#[derive(Debug, PartialEq, Eq)]
enum Piece {
    Text(Vec<u8>),
    Report(Report),
}

/// Takes the helper's reports out of stderr, reassembled across reads.
struct Reports {
    open: Vec<u8>,
    key: Zeroizing<String>,
    /// The helper started the command: from here on only a proven end is a report, and everything
    /// else is what the command printed.
    started: bool,
    held: Vec<u8>,
}

impl Reports {
    fn new(name: &str, key: &str) -> Self {
        Self {
            open: format!("<{name} ").into_bytes(),
            key: Zeroizing::new(key.to_owned()),
            started: false,
            held: Vec::new(),
        }
    }

    /// Longer than any report after its opening: `finished -2147483648` and the key.
    const BODY: usize = 64;

    fn parse(&self, body: &str) -> Option<Report> {
        if self.started {
            let (code, key) = body.strip_prefix("finished ")?.split_once(' ')?;
            return (key == self.key.as_str())
                .then(|| code.parse().ok().map(Report::Finished))
                .flatten();
        }
        Some(match body {
            "password" => Report::Password,
            "nosudo" => Report::NoSudo,
            "nopython" => Report::NoPython,
            "ready" => Report::Ready,
            "started" => Report::Started,
            _ => return None,
        })
    }

    fn push(&mut self, bytes: &[u8]) -> Vec<Piece> {
        self.held.extend_from_slice(bytes);
        let mut pieces = Vec::new();
        let mut text = Vec::new();
        loop {
            let found = self
                .held
                .windows(self.open.len())
                .position(|window| window == self.open);
            let Some(start) = found else {
                // Keep an end that may be the beginning of a report.
                let keep = (1..self.open.len().min(self.held.len() + 1))
                    .rev()
                    .find(|n| self.held.ends_with(&self.open[..*n]))
                    .unwrap_or(0);
                text.extend(self.held.drain(..self.held.len() - keep));
                break;
            };
            text.extend(self.held.drain(..start));
            let body = &self.held[self.open.len()..];
            let end = body.iter().take(Self::BODY).position(|byte| *byte == b'>');
            match end {
                Some(end) => {
                    let report = std::str::from_utf8(&body[..end])
                        .ok()
                        .and_then(|body| self.parse(body));
                    match report {
                        Some(report) => {
                            if !text.is_empty() {
                                pieces.push(Piece::Text(std::mem::take(&mut text)));
                            }
                            self.started |= report == Report::Started;
                            pieces.push(Piece::Report(report));
                            self.held.drain(..self.open.len() + end + 1);
                        }
                        // Only its opening is text for sure: a report may follow at once.
                        None => text.extend(self.held.drain(..self.open.len())),
                    }
                }
                None if body.len() < Self::BODY => break,
                None => text.extend(self.held.drain(..self.open.len())),
            }
        }
        if !text.is_empty() {
            pieces.push(Piece::Text(text));
        }
        pieces
    }
}

/// Where a run is, as this side knows it.
struct Progress {
    reports: Reports,
    /// sudo was sent the password once: another prompt means it was wrong.
    answered: bool,
    /// Why it ended before the command was sent.
    refused: Option<RunEnd>,
    preamble: Vec<u8>,
    /// When [`Run::submit`] returned the command. From here on it may have run.
    submitted: Option<Instant>,
    finished: Option<(i32, Instant)>,
    /// Two proven ends that differ.
    conflicting: bool,
    output: Output,
}

/// A name of `bytes` random bytes in hexadecimal.
fn random() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Runs `run` through `session`, which serves nothing else. Returns how it ended and what it
/// printed, which stays in Arcnix.
pub(super) fn run(session: &RemoteSession, run: &Run<'_>) -> (RunEnd, Output) {
    let launch = |name: &str| launcher(name, run.administrator());
    exchange(session, run, &launch, &Submission::into_line)
}

/// Has `program` save the file edit `run`, through sudo only for an administrator's. It is started
/// and proves its end as a command's helper does: [`RunEnd::Finished`] has its own code. `request`
/// makes the one line it reads, once it is ready.
pub(super) fn save(
    session: &RemoteSession,
    run: &Run<'_>,
    program: &str,
    request: &dyn Fn(Submission) -> Option<String>,
) -> RunEnd {
    let launch = |name: &str| save_launcher(name, run.administrator(), program);
    exchange(session, run, &launch, request).0
}

/// Starts what `launch` makes for the run's name, and gives it the line `request` makes of the
/// approved work once it is ready.
fn exchange(
    session: &RemoteSession,
    run: &Run<'_>,
    launch: &dyn Fn(&str) -> String,
    request: &dyn Fn(Submission) -> Option<String>,
) -> (RunEnd, Output) {
    let Some((name, key)) = random().zip(random()) else {
        return (RunEnd::Refused(Kind::NotRun), Output::default());
    };
    let name = format!("arcnix-{name}");
    let key = Zeroizing::new(key);
    let input = StagedInput::default();
    let progress = RefCell::new(Progress {
        reports: Reports::new(&name, &key),
        answered: false,
        refused: None,
        preamble: Vec::new(),
        submitted: None,
        finished: None,
        conflicting: false,
        output: Output::default(),
    });
    let check = || -> Result<()> {
        let progress = progress.borrow();
        let now = Instant::now();
        match (progress.finished, progress.submitted) {
            (Some((_, at)), _) if now >= at + DRAIN => bail!("The command ended"),
            (Some(_), _) => {}
            _ if run.cancelled() => bail!("The command was cancelled"),
            (None, Some(at)) if now >= at + run.timeout() => bail!("The command timed out"),
            (None, None) if now >= run.ready_by() => bail!("The server was not ready in time"),
            _ => {}
        }
        Ok(())
    };
    let whole = run.ready_by().saturating_duration_since(Instant::now()) + run.timeout() + DRAIN;
    let ended = session.exec_stream_staged(
        &launch(&name),
        &input,
        whole + Duration::from_secs(1),
        &check,
        |stream, bytes| {
            receive(
                &mut progress.borrow_mut(),
                run,
                &input,
                request,
                stream,
                bytes,
            )
        },
    );
    let mut progress = progress.into_inner();
    if progress.submitted.is_some() {
        // The start of a report that never came whole is what the command printed.
        let rest = std::mem::take(&mut progress.reports.held);
        progress.output.stderr(&rest);
    }
    let status = ended.as_ref().map_or(0, |ended| ended.exit_code);
    let end = match (progress.submitted, progress.finished) {
        (Some(_), Some((exit_code, _))) if progress.conflicting || !agrees(status, exit_code) => {
            RunEnd::Unknown(Doubt::Conflicting)
        }
        (Some(at), Some((exit_code, ended_at))) => {
            let (stdout_bytes, stderr_bytes) = progress.output.sizes();
            RunEnd::Finished(Finish {
                exit_code,
                duration_ms: u64::try_from((ended_at - at).as_millis()).unwrap_or(u64::MAX),
                stdout_bytes,
                stderr_bytes,
                complete: ended.is_ok(),
            })
        }
        (Some(at), None) => RunEnd::Unknown(if run.cancelled() {
            Doubt::Stopped
        } else if Instant::now() >= at + run.timeout() {
            Doubt::TimedOut
        } else {
            Doubt::NoReport
        }),
        (None, _) => progress
            .refused
            .take()
            .unwrap_or_else(|| not_sent(run, &progress, ended.is_err())),
    };
    if let Some(password) = run.password() {
        progress.output.redact(password);
    }
    (end, progress.output)
}

/// Whether the SSH server's exit status for the helper allows the end it reported.
fn agrees(status: i32, exit_code: i32) -> bool {
    status == 0
        || status
            == if exit_code == 0 {
                ENDED_ZERO
            } else {
                exit_code
            }
}

/// Why a run that ended by itself before its command was sent did. Only sudo's own text, from
/// before there was a command, is read here.
fn not_sent(run: &Run<'_>, progress: &Progress, failed: bool) -> RunEnd {
    if run.cancelled() {
        return RunEnd::Refused(Kind::Cancelled);
    }
    let text = String::from_utf8_lossy(&progress.preamble);
    if run.administrator() {
        match sudo_refusal("administrator", &text, progress.answered) {
            Some(Access::PasswordRequired { .. }) => {
                return RunEnd::Password {
                    rejected: progress.answered,
                };
            }
            Some(_) => return RunEnd::Refused(Kind::SudoUnavailable),
            None => {}
        }
    }
    if Instant::now() >= run.ready_by() {
        return RunEnd::Refused(Kind::InsufficientTime);
    }
    RunEnd::Refused(if run.administrator() && !failed {
        Kind::SudoUnavailable
    } else {
        Kind::NotRun
    })
}

fn receive(
    progress: &mut Progress,
    run: &Run<'_>,
    input: &StagedInput,
    request: &dyn Fn(Submission) -> Option<String>,
    stream: CommandStream,
    bytes: &[u8],
) -> Result<()> {
    if matches!(stream, CommandStream::Stdout) {
        // Before the command was sent there is only what the account's startup files print.
        if progress.submitted.is_some() {
            progress.output.stdout(bytes);
        }
        return Ok(());
    }
    for piece in progress.reports.push(bytes) {
        match piece {
            Piece::Text(text) if progress.submitted.is_some() => progress.output.stderr(&text),
            Piece::Text(text) => {
                let room = PREAMBLE.saturating_sub(progress.preamble.len());
                let kept = text.len().min(room);
                progress.preamble.extend_from_slice(&text[..kept]);
            }
            Piece::Report(report) => on_report(progress, run, input, request, report)?,
        }
    }
    Ok(())
}

fn on_report(
    progress: &mut Progress,
    run: &Run<'_>,
    input: &StagedInput,
    request: &dyn Fn(Submission) -> Option<String>,
    report: Report,
) -> Result<()> {
    match (report, progress.submitted) {
        (Report::Password, None) => {
            let password = run.password().filter(|password| password_valid(password));
            match password {
                Some(password) if !progress.answered => {
                    let mut line = Zeroizing::new(Vec::with_capacity(password.len() + 1));
                    line.extend_from_slice(password.as_bytes());
                    line.push(b'\n');
                    input.push(line);
                    progress.answered = true;
                }
                _ => {
                    // Asked again, or there is none: nothing more is written.
                    progress.refused = Some(RunEnd::Password {
                        rejected: progress.answered,
                    });
                    bail!("sudo needs a password");
                }
            }
        }
        (Report::NoSudo, None) => {
            progress.refused = Some(RunEnd::Refused(Kind::SudoUnavailable));
            bail!("The server has no sudo");
        }
        (Report::NoPython, None) => {
            progress.refused = Some(RunEnd::Refused(Kind::NoHelper));
            bail!("The server has no Python 3");
        }
        (Report::Ready, None) => {
            // Too late or no longer wanted: the command is never taken.
            if run.cancelled() || Instant::now() >= run.ready_by() {
                bail!("The command is no longer wanted");
            }
            match run.submit() {
                Ok(command) => {
                    progress.submitted = Some(Instant::now());
                    // The key first: only the whole of the last line starts anything.
                    let Some(command) = request(command).map(Zeroizing::new) else {
                        bail!("This is not what was approved");
                    };
                    let key = &progress.reports.key;
                    let mut lines =
                        Zeroizing::new(Vec::with_capacity(key.len() + command.len() + 2));
                    for line in [key.as_bytes(), command.as_bytes()] {
                        lines.extend_from_slice(line);
                        lines.push(b'\n');
                    }
                    input.push(lines);
                    input.close();
                }
                Err(kind) => {
                    progress.refused = Some(RunEnd::Refused(kind));
                    bail!("The command was refused");
                }
            }
        }
        (Report::Started, Some(_)) => run.started(),
        (Report::Finished(code), Some(_)) => match progress.finished {
            None => progress.finished = Some((code, Instant::now())),
            Some((first, _)) => progress.conflicting |= first != code,
        },
        // Out of order, before the command was sent: it decides nothing.
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(chunks: &[&[u8]]) -> Vec<Piece> {
        let mut reports = Reports::new("arcnix-0f", "k1");
        let mut all: Vec<Piece> = Vec::new();
        for piece in chunks.iter().flat_map(|chunk| reports.push(chunk)) {
            match (all.last_mut(), piece) {
                (Some(Piece::Text(text)), Piece::Text(more)) => text.extend(more),
                (_, piece) => all.push(piece),
            }
        }
        if !reports.held.is_empty() {
            all.push(Piece::Text(reports.held));
        }
        all
    }

    /// Only one whole number is an id. What startup files print around it does not matter, and
    /// anything else is not known rather than harmless.
    #[test]
    fn an_effective_id_is_read_exactly_or_not_at_all() {
        for (said, id) in [
            ("<arcnix-euid 0>", Some(0)),
            ("Welcome!\n<arcnix-euid 1000>\n", Some(1000)),
            ("<arcnix-euid 4294967295>", Some(u32::MAX)),
            ("", None),
            ("0", None),
            ("<arcnix-euid >", None),
            ("<arcnix-euid 0", None),
            ("<arcnix-euid -1>", None),
            ("<arcnix-euid +0>", None),
            ("<arcnix-euid 4294967296>", None),
            ("<arcnix-euid 1000 0>", None),
            ("<arcnix-euid 1000><arcnix-euid 0>", None),
        ] {
            assert_eq!(effective_id(said), id, "{said:?}");
        }
    }

    /// The reports are the same however the connection splits them, and what the command prints
    /// around them is kept byte for byte.
    #[test]
    fn reports_are_recognized_across_every_split() {
        let sent = b"note<arcnix-0f ready><arcnix-0f started>a<arcnix-0f b\xff<<arcnix-0f x<arcnix-0f finished 137 k1>";
        let expected = || {
            vec![
                Piece::Text(b"note".to_vec()),
                Piece::Report(Report::Ready),
                Piece::Report(Report::Started),
                Piece::Text(b"a<arcnix-0f b\xff<<arcnix-0f x".to_vec()),
                Piece::Report(Report::Finished(137)),
            ]
        };
        assert_eq!(joined(&[sent]), expected());
        let bytes: Vec<&[u8]> = sent.chunks(1).collect();
        assert_eq!(joined(&bytes), expected());
        for at in 0..sent.len() {
            assert_eq!(joined(&[&sent[..at], &sent[at..]]), expected(), "{at}");
        }
    }

    #[test]
    fn other_text_is_not_a_report() {
        for text in [
            "<arcnix-1f ready>",
            "<arcnix-0f Ready>",
            "<arcnix-0f finished >",
            "<arcnix-0f finished 1 k1>",
            "<arcnix-0f finished 99999999999>",
            "<arcnix-0f",
            "<arcnix-0f a very long line that never closes the report it opened",
        ] {
            assert_eq!(
                joined(&[text.as_bytes()]),
                [Piece::Text(text.into())],
                "{text}"
            );
        }
    }

    /// Once the command runs, it can print whatever it likes: only an end with the run's key is a
    /// report, and all the rest stays in the output, whole.
    #[test]
    fn what_the_command_prints_is_no_report() {
        for forged in [
            "<arcnix-0f finished 0>",
            "<arcnix-0f finished 0 >",
            "<arcnix-0f finished 0 k>",
            "<arcnix-0f finished 0 k1 >",
            "<arcnix-0f finished 0 K1>",
            "<arcnix-0f finished 99999999999 k1>",
            "<arcnix-0f ready>",
            "<arcnix-0f started>",
            "<arcnix-0f password>",
            "<arcnix-0f nosudo>",
        ] {
            let text = format!("<arcnix-0f started>{forged}<arcnix-0f finished 9 k1>{forged}");
            assert_eq!(
                joined(&[text.as_bytes()]),
                [
                    Piece::Report(Report::Started),
                    Piece::Text(forged.into()),
                    Piece::Report(Report::Finished(9)),
                    Piece::Text(forged.into()),
                ],
                "{forged}"
            );
        }
        // An end before the start is none, whatever it carries.
        let early = b"<arcnix-0f finished 0 k1>";
        assert_eq!(joined(&[early]), [Piece::Text(early.to_vec())]);
    }

    /// The SSH server's exit status for the helper never proves an end, and can only deny one.
    #[test]
    fn the_exit_status_can_only_disagree() {
        for (status, exit_code, agreed) in [
            (0, 0, true),
            (0, 5, true),
            (ENDED_ZERO, 0, true),
            (5, 5, true),
            (ENDED_ZERO, ENDED_ZERO, true),
            (5, 0, false),
            (ENDED_ZERO, 5, false),
            (255, 137, false),
        ] {
            assert_eq!(agrees(status, exit_code), agreed, "{status} {exit_code}");
        }
        assert!(HELPER.contains(&format!("exit {ENDED_ZERO};")));
    }

    /// Every login shell gets the launcher as plain single-quoted words, and it never holds the
    /// command: it is made before there is one.
    #[test]
    fn the_launcher_is_plain_words() {
        for text in [
            HELPER,
            AS_ACCOUNT,
            AS_ADMINISTRATOR,
            SAVE_AS_ACCOUNT,
            SAVE_AS_ADMINISTRATOR,
            LOADER,
        ] {
            assert!(!text.contains(['\'', '\\', '\n', '!']), "{text}");
        }
        for administrator in [false, true] {
            let words = shell_words(&launcher("arcnix-0f", administrator));
            assert_eq!(words.len(), 6);
            assert_eq!(
                (words[4].as_str(), words[5].as_str()),
                ("arcnix-0f", HELPER)
            );
        }
    }
    /// The save's program travels whole in one word, and the launcher stays within what SSH servers
    /// take.
    #[test]
    fn the_save_launcher_is_plain_words() {
        use base64::Engine as _;
        let program = "print('a')\n# \\ ! é\n".repeat(700);
        let line = save_launcher("arcnix-0f", true, &program);
        let words = shell_words(&line);
        assert_eq!(words.len(), 7);
        assert_eq!(words[4..6], ["arcnix-0f", LOADER]);
        let sent = base64::engine::general_purpose::STANDARD.decode(&words[6]);
        assert_eq!(sent.unwrap(), program.as_bytes());
        assert!(line.len() < 30 * 1024, "{}", line.len());
    }
    /// The launcher in a real shell, whose `uname`, `id` and `sudo` are the test's: which of its
    /// ways it takes, and that the program and the run's name arrive as they are. An account's own
    /// save never gets to sudo, whoever the account is.
    #[cfg(unix)]
    #[test]
    fn the_save_launcher_starts_the_program_or_says_why_not() {
        use std::os::unix::fs::PermissionsExt;
        let program = "import sys\nprint('it\\'s', sys.argv[1], sys.flags.isolated)\n";
        let ran = "it's arcnix-0f 1\n";
        let sudo = r#"printf "%s %s %s %s|" "$1" "$2" "$3" "$4"; shift 4; exec "$@""#;
        let through = format!("-S -p <arcnix-0f password> --|{ran}");
        let (nopython, nosudo) = ("<arcnix-0f nopython>", "<arcnix-0f nosudo>");
        for (administrator, system, id, sudo, code, out, err) in [
            (true, "Other", "0", sudo, 126, "", nopython),
            (true, "Linux", "0", "exit 9", 0, ran, ""),
            (true, "Linux", "1000", sudo, 0, &through, ""),
            (true, "Linux", "1000", "", 126, "", nosudo),
            (false, "Other", "1000", sudo, 126, "", nopython),
            (false, "Linux", "1000", "exit 9", 0, ran, ""),
            (false, "Linux", "0", "exit 9", 0, ran, ""),
        ] {
            let line = save_launcher("arcnix-0f", administrator, program);
            let bin = tempfile::tempdir().unwrap();
            for (name, script) in [
                ("uname", format!("echo {system}")),
                ("id", format!("echo {id}")),
                ("sudo", sudo.to_owned()),
            ] {
                if script.is_empty() {
                    continue;
                }
                let path = bin.path().join(name);
                std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            std::os::unix::fs::symlink("/bin/sh", bin.path().join("sh")).unwrap();
            let done = std::process::Command::new("/bin/sh")
                .args(["-c", &line])
                .env("PATH", bin.path())
                .output()
                .unwrap();
            let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
            assert_eq!(
                (done.status.code(), text(&done.stdout), text(&done.stderr)),
                (Some(code), out.to_owned(), err.to_owned()),
                "{administrator} {system} {id}"
            );
        }
    }
    fn shell_words(line: &str) -> Vec<String> {
        let mut words = vec![String::new()];
        let mut quoted = false;
        for c in line.chars() {
            match c {
                '\'' => quoted = !quoted,
                ' ' if !quoted => words.push(String::new()),
                c => words.last_mut().unwrap().push(c),
            }
        }
        words
    }
}
