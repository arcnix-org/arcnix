//! Runs one approved command on a server (Octos M2b; design: Commands, Administrator path).
//!
//! The command is never part of what the SSH server is asked to start. That is a fixed helper,
//! which says it is ready, reads exactly one line, closes its input, says it started, runs the line
//! with the account's shell (`/bin/sh` for an administrator) and says how it ended. So:
//!
//! - **Signing in comes first.** For an administrator the helper runs through sudo: it is ready
//!   only once sudo accepted the account. A wrong password or a refusal ends before there is a
//!   command.
//! - **One step sends it.** The command line exists here only after [`RunGate::submit`] returned
//!   it, when the helper is ready. That step revalidates everything and writes the journal first.
//! - **A line cut short does not run.** The helper runs nothing unless it read a whole line.
//! - **An end must be reported.** Only the helper's own report counts as a result. libssh2 gives
//!   exit status 0 for a command whose connection was lost, so its status is never used.
//!
//! The helper's reports go to stderr between a random name made for each run, and are taken out of
//! the output. They are recognized however the connection splits them. Text the server prints
//! after the command was sent decides nothing: it is never read as a refusal or a prompt.
use std::cell::RefCell;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use zeroize::Zeroizing;

use super::executor::{Kind, Output, Run, RunEnd};
use super::journal::Finish;
use crate::automation::administrator::{Access, password_valid, sudo_refusal};
use crate::automation::remote_tasks::quote;
use crate::connection::remote::{CommandStream, RemoteSession, StagedInput};

/// How long output is still read after the command ended: something it left running in the
/// background may hold its output open.
const DRAIN: Duration = Duration::from_secs(2);
/// The most text kept from before the command was sent: sudo's own messages.
const PREAMBLE: usize = 16 * 1024;

/// `$1` is the run's name and `$2` the shell. Written on one line without single quotes or
/// backslashes, so every login shell passes it on as it is.
const HELPER: &str = r#"printf "<%s ready>" "$1" >&2; IFS= read -r line || exit 125; [ -n "$line" ] || exit 125; exec </dev/null; printf "<%s started>" "$1" >&2; "$2" -c "$line"; code=$?; printf "<%s finished %s>" "$1" "$code" >&2; exit "$code""#;
/// Starts [`HELPER`] (`$2`) as the account.
const AS_ACCOUNT: &str = r#"exec sh -c "$2" arcnix-copilot-run "$1" "${SHELL:-/bin/sh}""#;
/// Starts [`HELPER`] as root, through sudo unless the account is root. sudo speaks English, so its
/// refusals can be told apart; the command gets the server's own language.
const AS_ADMINISTRATOR: &str = r#"if [ "$(id -u)" = 0 ]; then exec sh -c "$2" arcnix-copilot-run "$1" /bin/sh; fi; command -v sudo >/dev/null 2>&1 || { printf "<%s nosudo>" "$1" >&2; exit 126; }; LC_ALL=C; export LC_ALL; exec sudo -S -p "<$1 password>" -- sh -c "unset LC_ALL; $2" arcnix-copilot-run "$1" /bin/sh"#;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Report {
    /// sudo asks for the password.
    Password,
    NoSudo,
    Ready,
    Started,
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
    held: Vec<u8>,
}

impl Reports {
    fn new(name: &str) -> Self {
        Self {
            open: format!("<{name} ").into_bytes(),
            held: Vec::new(),
        }
    }

    /// The longest report after its opening: `finished -2147483648`.
    const BODY: usize = 24;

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
                    let report = std::str::from_utf8(&body[..end]).ok().and_then(parse);
                    match report {
                        Some(report) => {
                            if !text.is_empty() {
                                pieces.push(Piece::Text(std::mem::take(&mut text)));
                            }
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

fn parse(body: &str) -> Option<Report> {
    Some(match body {
        "password" => Report::Password,
        "nosudo" => Report::NoSudo,
        "ready" => Report::Ready,
        "started" => Report::Started,
        _ => Report::Finished(body.strip_prefix("finished ")?.parse().ok()?),
    })
}

/// Where a run is, as this side knows it.
struct Progress {
    reports: Reports,
    /// sudo was sent the password once: another prompt means it was wrong.
    answered: bool,
    /// Why it ended before the command was sent.
    refused: Option<RunEnd>,
    preamble: Vec<u8>,
    /// When [`RunGate::submit`] returned the command. From here on it may have run.
    submitted: Option<Instant>,
    finished: Option<(i32, Instant)>,
    output: Output,
}

/// Runs `run` through `session`, which serves nothing else. Returns how it ended and what it
/// printed, which stays in Arcnix.
pub(super) fn run(session: &RemoteSession, run: &Run<'_>) -> (RunEnd, Output) {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        return (RunEnd::Refused(Kind::NotRun), Output::default());
    }
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let name = format!("arcnix-{hex}");
    let input = StagedInput::default();
    let progress = RefCell::new(Progress {
        reports: Reports::new(&name),
        answered: false,
        refused: None,
        preamble: Vec::new(),
        submitted: None,
        finished: None,
        output: Output::default(),
    });
    let check = || -> Result<()> {
        let progress = progress.borrow();
        let now = Instant::now();
        match (progress.finished, progress.submitted) {
            (Some((_, at)), _) if now >= at + DRAIN => bail!("The command ended"),
            (Some(_), _) => {}
            _ if run.cancel.load(Ordering::Acquire) => bail!("The command was cancelled"),
            (None, Some(at)) if now >= at + run.timeout => bail!("The command timed out"),
            (None, None) if now >= run.ready_by => bail!("The server was not ready in time"),
            _ => {}
        }
        Ok(())
    };
    let whole = run.ready_by.saturating_duration_since(Instant::now()) + run.timeout + DRAIN;
    let ended = session.exec_stream_staged(
        &launcher(&name, run.administrator),
        &input,
        whole + Duration::from_secs(1),
        &check,
        |stream, bytes| receive(&mut progress.borrow_mut(), run, &input, stream, bytes),
    );
    let mut progress = progress.into_inner();
    let end = match (progress.submitted, progress.finished) {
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
        (Some(_), None) => RunEnd::Unknown,
        (None, _) => progress
            .refused
            .take()
            .unwrap_or_else(|| not_sent(run, &progress, ended.is_err())),
    };
    if let Some(password) = run.password {
        progress.output.redact(password);
    }
    (end, progress.output)
}

/// Why a run that ended by itself before its command was sent did. Only sudo's own text, from
/// before there was a command, is read here.
fn not_sent(run: &Run<'_>, progress: &Progress, failed: bool) -> RunEnd {
    if run.cancel.load(Ordering::Acquire) {
        return RunEnd::Refused(Kind::Cancelled);
    }
    let text = String::from_utf8_lossy(&progress.preamble);
    if run.administrator {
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
    if Instant::now() >= run.ready_by {
        return RunEnd::Refused(Kind::InsufficientTime);
    }
    RunEnd::Refused(if run.administrator && !failed {
        Kind::SudoUnavailable
    } else {
        Kind::NotRun
    })
}

fn receive(
    progress: &mut Progress,
    run: &Run<'_>,
    input: &StagedInput,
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
            Piece::Report(report) => on_report(progress, run, input, report)?,
        }
    }
    Ok(())
}

fn on_report(
    progress: &mut Progress,
    run: &Run<'_>,
    input: &StagedInput,
    report: Report,
) -> Result<()> {
    match (report, progress.submitted) {
        (Report::Password, None) => {
            let password = run.password.filter(|password| password_valid(password));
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
        (Report::Ready, None) => {
            // Too late or no longer wanted: the command is never taken.
            if run.cancel.load(Ordering::Acquire) || Instant::now() >= run.ready_by {
                bail!("The command is no longer wanted");
            }
            match run.gate.submit() {
                Ok(command) => {
                    progress.submitted = Some(Instant::now());
                    let mut line = Zeroizing::new(command.into_line().into_bytes());
                    line.push(b'\n');
                    input.push(line);
                    input.close();
                }
                Err(kind) => {
                    progress.refused = Some(RunEnd::Refused(kind));
                    bail!("The command was refused");
                }
            }
        }
        (Report::Started, Some(_)) => run.gate.started(),
        (Report::Finished(code), Some(_)) if progress.finished.is_none() => {
            progress.finished = Some((code, Instant::now()));
        }
        // Out of order: the command printed it, or the helper did not. It decides nothing.
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(chunks: &[&[u8]]) -> Vec<Piece> {
        let mut reports = Reports::new("arcnix-0f");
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

    /// The reports are the same however the connection splits them, and what the command prints
    /// around them is kept byte for byte.
    #[test]
    fn reports_are_recognized_across_every_split() {
        let sent = b"note<arcnix-0f ready><arcnix-0f started>a<arcnix-0f b\xff<<arcnix-0f x<arcnix-0f finished 137>";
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
            "<arcnix-0f finished 1 2>",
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

    /// Every login shell gets the launcher as plain single-quoted words, and it never holds the
    /// command: it is made before there is one.
    #[test]
    fn the_launcher_is_plain_words() {
        for text in [HELPER, AS_ACCOUNT, AS_ADMINISTRATOR] {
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
