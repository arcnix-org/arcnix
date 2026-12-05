//! Recent commands from shell history files, for the terminal's History list.
//!
//! The files are read on demand (the tail only) and never stored. bash writes
//! its file when a shell exits, so commands from shells still open may be
//! missing; zsh and fish usually append as they go.
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Result, ensure};

use crate::remote::{CommandStream, RemoteSession};

/// Bytes read from the end of each history file.
pub const TAIL_BYTES: usize = 256 * 1024;
/// Commands returned, newest first.
pub const LIMIT: usize = 1000;
const COMMAND_LIMIT: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// One command per line; `#<seconds>` lines are timestamps.
    Bash,
    /// `: <seconds>:<duration>;command`, or plain lines; a trailing backslash
    /// continues a command on the next line.
    Zsh,
    /// YAML-like `- cmd: …` entries, with `\n` and `\\` escapes.
    Fish,
    /// PSReadLine: one command per line; a trailing backtick continues it.
    PowerShell,
}

/// Commands in `text`, oldest first. A tail cut mid-file may start with part
/// of a command; that first line is dropped unless the text is the whole file.
pub fn parse(text: &str, format: Format, whole: bool) -> Vec<String> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if !whole && !lines.is_empty() {
        lines.remove(0);
    }
    let mut commands = Vec::new();
    match format {
        Format::Bash => {
            for line in lines {
                let line = line.trim_end_matches('\r');
                let timestamp = line.strip_prefix('#').is_some_and(|rest| {
                    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                });
                if !timestamp {
                    commands.push(line.to_owned());
                }
            }
        }
        Format::Zsh | Format::PowerShell => {
            let continuation = if format == Format::Zsh { '\\' } else { '`' };
            let mut current: Option<String> = None;
            for line in lines {
                let line = line.trim_end_matches('\r');
                let line = match (format, &current) {
                    (Format::Zsh, None) => zsh_command(line),
                    _ => line,
                };
                let (part, more) = match line.strip_suffix(continuation) {
                    Some(part) => (part, true),
                    None => (line, false),
                };
                let command = current.get_or_insert_with(String::new);
                if !command.is_empty() {
                    command.push('\n');
                }
                command.push_str(part);
                if !more && let Some(command) = current.take() {
                    commands.push(command);
                }
            }
            commands.extend(current);
        }
        Format::Fish => {
            for line in lines {
                if let Some(command) = line.trim_end_matches('\r').strip_prefix("- cmd: ") {
                    commands.push(fish_unescape(command));
                }
            }
        }
    }
    commands
}

fn zsh_command(line: &str) -> &str {
    // Extended history: ": 1700000000:0;command".
    if let Some(rest) = line.strip_prefix(": ")
        && let Some((stamp, command)) = rest.split_once(';')
        && stamp
            .split(':')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        command
    } else {
        line
    }
}

fn fish_unescape(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => result.push('\n'),
                Some('\\') => result.push('\\'),
                Some(other) => {
                    result.push('\\');
                    result.push(other);
                }
                None => result.push('\\'),
            }
        } else {
            result.push(c);
        }
    }
    result
}

/// Newest first, each command once, without blank or oversized entries.
pub fn recent(sources: impl IntoIterator<Item = Vec<String>>) -> Vec<String> {
    let mut all: Vec<String> = sources.into_iter().flatten().collect();
    all.reverse();
    let mut seen = HashSet::new();
    all.into_iter()
        .filter(|command| {
            !command.trim().is_empty()
                && command.len() <= COMMAND_LIMIT
                && !command.contains('\0')
                && seen.insert(command.clone())
        })
        .take(LIMIT)
        .collect()
}

const MARKER: &str = "ARCNIX_SHELL_HISTORY_V1 ";

/// The history of the account a remote session logs in as.
pub fn read_remote(remote: &RemoteSession, cancel: &AtomicBool) -> Result<Vec<String>> {
    // Each file: a marker line with its name and whether it was read whole,
    // then its tail. `${HISTFILE}` is the login shell's, when exported.
    let script = format!(
        "export LC_ALL=C\n\
         for f in \"$HOME/.bash_history\" \"$HOME/.zsh_history\" \"$HOME/.histfile\" \
         \"$HOME/.local/share/fish/fish_history\"; do\n\
         [ -f \"$f\" ] && [ -r \"$f\" ] || continue\n\
         size=$(wc -c < \"$f\" 2>/dev/null || echo 0)\n\
         whole=1; [ \"$size\" -gt {TAIL_BYTES} ] && whole=0\n\
         printf '\\n{MARKER}%s %s\\n' \"$whole\" \"$f\"\n\
         tail -c {TAIL_BYTES} \"$f\"\n\
         done\n"
    );
    let mut stdout = Vec::new();
    remote.exec_stream_checked(
        &script,
        None,
        Duration::from_secs(20),
        Some(cancel),
        false,
        |stream, bytes| {
            if matches!(stream, CommandStream::Stdout) {
                ensure!(
                    stdout.len() + bytes.len() <= 5 * TAIL_BYTES,
                    "Shell history exceeded its limit"
                );
                stdout.extend_from_slice(bytes);
            }
            Ok(())
        },
    )?;
    Ok(recent(split_remote(&stdout)))
}

fn format_for(path: &str) -> Format {
    if path.ends_with("fish_history") {
        Format::Fish
    } else if path.ends_with(".bash_history") {
        Format::Bash
    } else {
        Format::Zsh
    }
}

fn split_remote(output: &[u8]) -> Vec<Vec<String>> {
    let marker = format!("\n{MARKER}");
    let marker = marker.as_bytes();
    let mut starts: Vec<usize> = output
        .windows(marker.len())
        .enumerate()
        .filter(|(_, window)| *window == marker)
        .map(|(at, _)| at)
        .collect();
    starts.push(output.len());
    starts
        .windows(2)
        .filter_map(|range| {
            let section = &output[range[0] + marker.len()..range[1]];
            let newline = section.iter().position(|b| *b == b'\n')?;
            let header = std::str::from_utf8(&section[..newline]).ok()?;
            let (whole, path) = header.split_once(' ')?;
            let format = format_for(path);
            Some(parse(
                &decode(&section[newline + 1..], format),
                format,
                whole == "1",
            ))
        })
        .collect()
}

/// History file bytes as text. zsh "metafies" bytes 0x83–0x9f and NUL as
/// 0x83 followed by the byte XOR 0x20.
fn decode(bytes: &[u8], format: Format) -> String {
    if format != Format::Zsh || !bytes.contains(&0x83) {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut plain = Vec::with_capacity(bytes.len());
    let mut iter = bytes.iter();
    while let Some(&byte) = iter.next() {
        if byte == 0x83 {
            if let Some(&next) = iter.next() {
                plain.push(next ^ 0x20);
            }
        } else {
            plain.push(byte);
        }
    }
    String::from_utf8_lossy(&plain).into_owned()
}

/// The history of this computer's account: the shell files in `home`, and on
/// Windows PSReadLine's PowerShell history.
pub fn read_local(home: &std::path::Path) -> Result<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut files = vec![
        (home.join(".bash_history"), Format::Bash),
        (home.join(".zsh_history"), Format::Zsh),
        (home.join(".histfile"), Format::Zsh),
        (home.join(".local/share/fish/fish_history"), Format::Fish),
    ];
    if let Some(data) = std::env::var_os("APPDATA") {
        files.push((
            std::path::PathBuf::from(data)
                .join(r"Microsoft\Windows\PowerShell\PSReadLine\ConsoleHost_history.txt"),
            Format::PowerShell,
        ));
    }
    let mut sources = Vec::new();
    for (path, format) in files {
        let Ok(mut file) = std::fs::File::open(&path) else {
            continue;
        };
        let size = file.metadata()?.len();
        let whole = size <= TAIL_BYTES as u64;
        if !whole {
            file.seek(SeekFrom::End(-(TAIL_BYTES as i64)))?;
        }
        let mut bytes = Vec::with_capacity(TAIL_BYTES);
        file.take(TAIL_BYTES as u64).read_to_end(&mut bytes)?;
        sources.push(parse(&decode(&bytes, format), format, whole));
    }
    Ok(recent(sources))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_skips_timestamps_and_a_cut_first_line() {
        let text = "partial cmd\n#1700000000\nls -la\ngit status\n#170x\n";
        assert_eq!(
            parse(text, Format::Bash, false),
            ["ls -la", "git status", "#170x", ""]
        );
        assert_eq!(parse("ls\n", Format::Bash, true), ["ls", ""]);
    }

    #[test]
    fn zsh_strips_extended_prefixes_and_joins_continued_lines() {
        let text =
            ": 1700000000:0;cd /srv\n: 1700000001:3;for i in 1 2; do\\\necho $i\\\ndone\nplain\n";
        assert_eq!(
            parse(text, Format::Zsh, true),
            ["cd /srv", "for i in 1 2; do\necho $i\ndone", "plain", ""]
        );
        assert_eq!(parse(": not;a stamp", Format::Zsh, true), [": not;a stamp"]);
    }

    #[test]
    fn fish_reads_cmd_entries_and_unescapes_them() {
        let text =
            "- cmd: ls\n  when: 1700000000\n- cmd: echo a\\nb \\\\ c\n  paths:\n    - /tmp\n";
        assert_eq!(parse(text, Format::Fish, true), ["ls", "echo a\nb \\ c"]);
    }

    #[test]
    fn powershell_joins_backtick_continuations() {
        let text = "Get-Process |`\r\n  Sort-Object CPU\r\ndir\r\n";
        assert_eq!(
            parse(text, Format::PowerShell, true),
            ["Get-Process |\n  Sort-Object CPU", "dir", ""]
        );
    }

    #[test]
    fn recent_is_newest_first_without_duplicates_or_blanks() {
        let bash = vec!["ls".into(), "git status".into(), "".into(), "ls".into()];
        let zsh = vec!["top".into(), "git status".into()];
        assert_eq!(recent([bash, zsh]), ["git status", "top", "ls"]);
        let many = (0..LIMIT + 10).map(|n| n.to_string()).collect();
        assert_eq!(recent([many]).len(), LIMIT);
    }

    #[test]
    fn remote_output_splits_by_file_and_format() {
        let output = format!(
            "\n{MARKER}1 /home/u/.bash_history\nls\npwd\n\n{MARKER}0 /home/u/.zsh_history\ncut\n: 1:0;make\n"
        );
        let sources = split_remote(output.as_bytes());
        assert_eq!(sources, [vec!["ls", "pwd", ""], vec!["make", ""]]);
        assert_eq!(recent(sources), ["make", "pwd", "ls"]);
    }

    #[test]
    fn zsh_metafied_bytes_are_restored() {
        // "ă" is C4 83; zsh writes the 0x83 byte as 83 A3.
        let bytes = [b'e', b'c', b'h', b'o', b' ', 0xc4, 0x83, 0xa3, b'\n'];
        assert_eq!(decode(&bytes, Format::Zsh), "echo ă\n");
        assert_eq!(decode("plain".as_bytes(), Format::Bash), "plain");
    }

    #[test]
    fn local_history_reads_only_the_tail_of_large_files() -> Result<()> {
        let home = std::env::temp_dir().join(format!("arcnix-history-{}", crate::new_id()));
        std::fs::create_dir_all(&home)?;
        let result = (|| -> Result<()> {
            let mut big = "x".repeat(TAIL_BYTES);
            big.push_str("\nlast command\n");
            std::fs::write(home.join(".bash_history"), big)?;
            std::fs::write(home.join(".zsh_history"), ": 1:0;zsh one\n")?;
            let commands = read_local(&home)?;
            assert_eq!(commands.first().map(String::as_str), Some("zsh one"));
            assert!(commands.iter().any(|c| c == "last command"));
            assert!(commands.iter().all(|c| !c.starts_with('x')));
            Ok(())
        })();
        std::fs::remove_dir_all(&home)?;
        result
    }
}
