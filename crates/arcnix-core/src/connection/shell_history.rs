//! Recent commands from shell history files, for the terminal's History list.
//!
//! The files are read on demand (the tail only) and never stored. bash writes
//! its file when a shell exits, so commands from shells still open may be
//! missing; zsh and fish usually append as they go.
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Result, ensure};

use crate::connection::host::HostOs;
use crate::connection::remote::{CommandStream, RemoteSession};

/// Size of the history window at the end of each file.
pub const TAIL_BYTES: usize = 256 * 1024;
// Include enough context for a continuation marker and CRLF just before
// the window, so a complete command at the boundary survives.
const READ_BYTES: usize = TAIL_BYTES + 3;
/// Commands returned, newest first.
pub const LIMIT: usize = 1000;
const COMMAND_LIMIT: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Timestamp-delimited entries, which may span lines, or legacy plain lines.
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
/// of a command. Drop the incomplete entry, including any continued lines.
pub fn parse(text: &str, format: Format, whole: bool) -> Vec<String> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if !whole && matches!(format, Format::Bash | Format::Fish) {
        lines.remove(0);
    }
    let mut commands = Vec::new();
    match format {
        Format::Bash => {
            let timestamp = |line: &str| {
                line.trim_end_matches('\r')
                    .strip_prefix('#')
                    .is_some_and(|rest| {
                        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                    })
            };
            if lines.iter().any(|line| timestamp(line)) {
                // Timestamps delimit entries, not just metadata to discard:
                // lithist stores conditions, loops and their bodies on separate
                // physical lines. A tail may start in the middle of one; skip
                // everything before the first complete timestamp in that case.
                let mut current: Option<Vec<&str>> = None;
                if lines.last() == Some(&"") {
                    lines.pop();
                }
                for line in lines {
                    let line = line.trim_end_matches('\r');
                    if timestamp(line) {
                        if let Some(entry) = current.replace(Vec::new()) {
                            commands.push(entry.join("\n"));
                        }
                    } else if let Some(entry) = current.as_mut() {
                        entry.push(line);
                    }
                }
                commands.extend(current.map(|entry| entry.join("\n")));
            } else {
                commands.extend(
                    lines
                        .into_iter()
                        .map(|line| line.trim_end_matches('\r').to_owned()),
                );
            }
        }
        Format::Zsh | Format::PowerShell => {
            let continuation = if format == Format::Zsh { '\\' } else { '`' };
            let mut current: Option<String> = None;
            let mut skipping = !whole;
            for (index, line) in lines.into_iter().enumerate() {
                let line = line.trim_end_matches('\r');
                if skipping {
                    // At a leading line break the continuation marker itself
                    // may be just outside the tail. Treat that case as cut too.
                    skipping = line.ends_with(continuation) || (index == 0 && line.is_empty());
                    continue;
                }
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

/// Newest first, each command once, without blank, oversized or
/// control-character entries. `sources` come most recently written first;
/// each lists its commands oldest first.
pub fn recent(sources: impl IntoIterator<Item = Vec<String>>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut commands = Vec::new();
    for source in sources {
        for command in source.into_iter().rev() {
            if command.trim().is_empty()
                || command.len() > COMMAND_LIMIT
                || command
                    .chars()
                    .any(|c| c.is_control() && c != '\n' && c != '\t')
                || !seen.insert(command.clone())
            {
                continue;
            }
            commands.push(command);
            if commands.len() == LIMIT {
                return commands;
            }
        }
    }
    commands
}

/// History files, as paths under the home directory, with their formats.
const FILES: &[(&str, Format)] = &[
    (".bash_history", Format::Bash),
    (".zsh_history", Format::Zsh),
    (".zhistory", Format::Zsh),
    (".histfile", Format::Zsh),
    (".local/share/fish/fish_history", Format::Fish),
];

/// The history of the account a remote session logs in as.
pub fn read_remote(remote: &RemoteSession, cancel: &AtomicBool) -> Result<Vec<String>> {
    ensure!(
        matches!(remote.host_os()?, HostOs::Linux | HostOs::MacOs),
        "Shell history is read from Linux and macOS servers"
    );
    // The login shell may be fish or csh, so it only starts sh, which reads
    // the script from standard input. Files go most recently written first;
    // each is a marker line with its name and whether it was read whole,
    // then its tail. The marker carries a random part, so a history line
    // can't fake one.
    let marker = marker(&crate::config::model::new_id());
    let mut stdout = Vec::new();
    let limit = FILES.len() * (READ_BYTES + 4096);
    let output = remote.exec_stream_checked(
        "exec /bin/sh -s",
        Some(script(&marker).as_bytes()),
        Duration::from_secs(20),
        Some(cancel),
        false,
        |stream, bytes| {
            if matches!(stream, CommandStream::Stdout) {
                ensure!(
                    stdout.len() + bytes.len() <= limit,
                    "Shell history exceeded its limit"
                );
                stdout.extend_from_slice(bytes);
            }
            Ok(())
        },
    )?;
    ensure!(
        output.exit_code == 0,
        "Cannot read shell history: {}",
        reason(&output.stderr, output.exit_code)
    );
    Ok(recent(split_remote(&stdout, &marker)))
}

/// The sh script that prints the history files.
fn script(marker: &str) -> String {
    let files = FILES
        .iter()
        .map(|(path, _)| format!("\"$HOME/{path}\""))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "export LC_ALL=C\n\
         ls -tL -- {files} 2>/dev/null | while IFS= read -r f; do\n\
         [ -f \"$f\" ] && [ -r \"$f\" ] || continue\n\
         size=$(wc -c < \"$f\" 2>/dev/null | tr -d ' ')\n\
         whole=1; [ \"${{size:-0}}\" -gt {READ_BYTES} ] && whole=0\n\
         printf '\\n{marker}%s %s\\n' \"$whole\" \"$f\"\n\
         tail -c {READ_BYTES} \"$f\"\n\
         done\n\
         exit 0\n"
    )
}

/// The last line sh wrote to standard error, or the exit status.
fn reason(stderr: &str, exit_code: i32) -> String {
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().filter(|c| !c.is_control()).take(300).collect())
        .unwrap_or_else(|| format!("exit status {exit_code}"))
}

fn marker(nonce: &str) -> String {
    format!("ARCNIX_SHELL_HISTORY_{nonce} ")
}

fn format_for(path: &str) -> Format {
    FILES
        .iter()
        .find(|(name, _)| path.ends_with(&format!("/{name}")))
        .map_or(Format::Zsh, |(_, format)| *format)
}

fn split_remote(output: &[u8], marker: &str) -> Vec<Vec<String>> {
    let marker = format!("\n{marker}");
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
    let data = std::env::var_os("APPDATA").map(std::path::PathBuf::from);
    read_local_files(home, data.as_deref())
}

fn read_local_files(home: &std::path::Path, data: Option<&std::path::Path>) -> Result<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut files: Vec<_> = FILES
        .iter()
        .map(|(path, format)| (home.join(path), *format))
        .collect();
    if let Some(data) = data {
        files.push((
            data.join(r"Microsoft\Windows\PowerShell\PSReadLine\ConsoleHost_history.txt"),
            Format::PowerShell,
        ));
    }
    // Most recently written first.
    let mut opened: Vec<_> = files
        .into_iter()
        .filter_map(|(path, format)| {
            let file = std::fs::File::open(path).ok()?;
            let modified = file.metadata().and_then(|m| m.modified()).ok();
            Some((modified, file, format))
        })
        .collect();
    opened.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let mut sources = Vec::new();
    for (_, mut file, format) in opened {
        let size = file.metadata()?.len();
        let whole = size <= READ_BYTES as u64;
        if !whole {
            file.seek(SeekFrom::End(-(READ_BYTES as i64)))?;
        }
        let mut bytes = Vec::with_capacity(READ_BYTES);
        file.take(READ_BYTES as u64).read_to_end(&mut bytes)?;
        sources.push(parse(&decode(&bytes, format), format, whole));
    }
    Ok(recent(sources))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_preserves_timestamp_delimited_entries_and_skips_a_cut_record() {
        let text = "partial cmd\nunsafe body\nfi\n#1700000000\nls -la\n#1700000001\ngit status\n#1700000002\n#170x\n";
        assert_eq!(
            parse(text, Format::Bash, false),
            ["ls -la", "git status", "#170x"]
        );
        assert_eq!(parse("ls\n", Format::Bash, true), ["ls", ""]);
    }

    #[test]
    fn bash_multiline_conditions_stay_in_one_entry() {
        let command = "if false; then\n  printf unexpected\nfi";
        let text = format!("#1700000000\n{command}\n#1700000001\necho next\n");
        assert_eq!(parse(&text, Format::Bash, true), [command, "echo next"]);
    }

    #[cfg(unix)]
    #[test]
    fn bash_written_multiline_history_keeps_its_condition() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("history");
        let command = "if false; then\n  printf unexpected\nfi";
        // Initialize the timestamp prefix explicitly for non-interactive Bash 3.2.
        let output = std::process::Command::new("bash")
            .args([
                "--noprofile",
                "--norc",
                "-c",
                "HISTFILE=$1; HISTTIMEFORMAT='%s '; histchars='!^#'; history -s \"$2\"; history -w",
                "arcnix-history",
            ])
            .arg(&path)
            .arg(command)
            .output()?;
        assert!(output.status.success(), "{output:?}");
        let entries = recent([parse(&std::fs::read_to_string(path)?, Format::Bash, true)]);
        assert_eq!(entries, [command]);
        let replay = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &entries[0]])
            .output()?;
        assert!(replay.status.success(), "{replay:?}");
        assert!(replay.stdout.is_empty());
        Ok(())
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
    fn partial_history_drops_all_continuations_of_the_cut_command() {
        let zsh = ": 1700000000:0;false &&\\\necho one &&\\\necho two\n: 1700000001:0;next";
        for start in 1..zsh.find("echo two").unwrap() + 1 {
            assert_eq!(parse(&zsh[start..], Format::Zsh, false), ["next"]);
        }
        let powershell = "partial |`\r\n  Sort-Object CPU`\r\n  -Descending\r\ndir";
        assert_eq!(parse(powershell, Format::PowerShell, false), ["dir"]);
        assert_eq!(parse("cut\nnext", Format::Zsh, false), ["next"]);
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
        // bash was written last, so its commands come first.
        let bash = vec!["ls".into(), "git status".into(), "".into(), "ls".into()];
        let zsh = vec!["top".into(), "git status".into(), "a\u{1b}[201~b".into()];
        assert_eq!(recent([bash, zsh]), ["ls", "git status", "top"]);
        let many = (0..LIMIT + 10).map(|n| n.to_string()).collect();
        assert_eq!(recent([many]).len(), LIMIT);
    }

    #[test]
    fn remote_output_splits_by_file_and_format() {
        let marker = marker("n1");
        let output = format!(
            "\n{marker}1 /home/u/.bash_history\nls\nARCNIX_SHELL_HISTORY_x 1 /fake\n\n{marker}0 /home/u/.zsh_history\ncut\\\necho fragment\n: 1:0;make\n"
        );
        let sources = split_remote(output.as_bytes(), &marker);
        assert_eq!(
            sources,
            [
                vec!["ls", "ARCNIX_SHELL_HISTORY_x 1 /fake", ""],
                vec!["make", ""]
            ]
        );
        assert_eq!(format_for("/home/u/.zhistory"), Format::Zsh);
        assert_eq!(
            format_for("/home/u/.local/share/fish/fish_history"),
            Format::Fish
        );
    }

    #[test]
    fn zsh_metafied_bytes_are_restored() {
        // "ă" is C4 83; zsh writes the 0x83 byte as 83 A3.
        let bytes = [b'e', b'c', b'h', b'o', b' ', 0xc4, 0x83, 0xa3, b'\n'];
        assert_eq!(decode(&bytes, Format::Zsh), "echo ă\n");
        assert_eq!(decode("plain".as_bytes(), Format::Bash), "plain");
    }

    #[cfg(unix)]
    #[test]
    fn the_remote_script_prints_files_newest_first_under_sh() -> Result<()> {
        let home = std::env::temp_dir().join(format!(
            "arcnix-history-sh-{}",
            crate::config::model::new_id()
        ));
        std::fs::create_dir_all(home.join(".local/share/fish"))?;
        let result = (|| -> Result<()> {
            std::fs::write(home.join(".bash_history"), "old bash\n")?;
            std::fs::write(
                home.join(".local/share/fish/fish_history"),
                "- cmd: newer fish\n  when: 1\n",
            )?;
            let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
            std::fs::File::options()
                .write(true)
                .open(home.join(".bash_history"))?
                .set_modified(old)?;
            let marker = marker("t");
            let mut child = std::process::Command::new("/bin/sh")
                .arg("-s")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .env("HOME", &home)
                .spawn()?;
            std::io::Write::write_all(
                &mut child.stdin.take().expect("stdin"),
                script(&marker).as_bytes(),
            )?;
            let output = child.wait_with_output()?;
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                recent(split_remote(&output.stdout, &marker)),
                ["newer fish", "old bash"]
            );
            Ok(())
        })();
        std::fs::remove_dir_all(&home)?;
        result
    }

    #[test]
    fn local_zsh_tail_never_offers_the_body_of_a_cut_command() -> Result<()> {
        let home = tempfile::tempdir()?;
        let text = format!(
            ": 1:0;{}false &&\\\necho fragment\n: 2:0;next\n",
            " ".repeat(TAIL_BYTES)
        );
        std::fs::write(home.path().join(".zsh_history"), text)?;
        assert_eq!(read_local_files(home.path(), None)?, ["next"]);
        Ok(())
    }

    #[test]
    fn local_zsh_tail_distinguishes_a_boundary_from_a_continuation() -> Result<()> {
        let home = tempfile::tempdir()?;
        let entry = "echo first\n";
        let tail = format!("{entry}{}", " ".repeat(TAIL_BYTES - entry.len()));
        let path = home.path().join(".zsh_history");
        std::fs::write(&path, format!("previous\n{tail}"))?;
        assert_eq!(read_local_files(home.path(), None)?, ["echo first"]);
        std::fs::write(&path, format!("false &&\\\r\n{tail}"))?;
        assert!(read_local_files(home.path(), None)?.is_empty());
        Ok(())
    }

    #[test]
    fn local_history_reads_only_the_tail_of_large_files() -> Result<()> {
        let home =
            std::env::temp_dir().join(format!("arcnix-history-{}", crate::config::model::new_id()));
        std::fs::create_dir_all(&home)?;
        let result = (|| -> Result<()> {
            let mut big = "x".repeat(TAIL_BYTES);
            big.push_str("\nlast command\n");
            std::fs::write(home.join(".bash_history"), big)?;
            std::fs::write(home.join(".zsh_history"), ": 1:0;zsh one\n")?;
            // zsh's file is the more recent one.
            let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
            std::fs::File::options()
                .write(true)
                .open(home.join(".bash_history"))?
                .set_modified(old)?;
            let commands = read_local_files(&home, None)?;
            assert_eq!(commands.first().map(String::as_str), Some("zsh one"));
            assert!(commands.iter().any(|c| c == "last command"));
            assert!(commands.iter().all(|c| !c.starts_with('x')));
            Ok(())
        })();
        std::fs::remove_dir_all(&home)?;
        result
    }
}
