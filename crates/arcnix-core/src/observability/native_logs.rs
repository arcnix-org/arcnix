use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;

use super::system_logs::{
    JournalPeriod, LogCapabilities, LogEntry, LogQuery, LogSnapshot, LogSource, validate_query,
};
use crate::connection::host::{checked_host_command as checked_command, powershell_json as json};
use crate::connection::remote::RemoteSession;

pub(super) fn discover_darwin(remote: &RemoteSession) -> Result<LogCapabilities> {
    checked_command(remote, "test -x /usr/bin/log", "Unified log")?;
    Ok(LogCapabilities {
        sources: vec![LogSource::Unified],
        warnings: Vec::new(),
    })
}

/// Keeps the newest rows of its input that fit in 900,000 bytes, whole and in order.
const NEWEST_ROWS: &str = "{ row[NR] = $0; size += length($0) + 1; while (size > 900000) { oldest++; size -= length(row[oldest]) + 1; delete row[oldest] } } END { for (i = oldest + 1; i <= NR; i++) print row[i] }";

pub(super) fn darwin_command(query: &LogQuery) -> Result<String> {
    validate_query(query)?;
    ensure!(
        query.source == LogSource::Unified && query.unit.trim().is_empty(),
        "This filter is unavailable for the macOS unified log"
    );
    let interval = match query.period {
        JournalPeriod::RecentHour => "--last 1h".into(),
        JournalPeriod::Today => "--today".into(),
        JournalPeriod::Boot => "--last boot".into(),
        JournalPeriod::Window { start, end } => format!("--start '@{start}' --end '@{end}'"),
    };
    let priority = match query.priority {
        Some(0 | 1) => return Ok("printf '%s\\n' ARCNIX_UNIFIED_LOG_V1".into()),
        Some(2) => "--predicate 'logType == \"fault\"'",
        Some(3 | 4) => "--predicate 'logType == \"fault\" OR logType == \"error\"'",
        Some(5) => "",
        Some(6) => "--info",
        _ => "--info --debug",
    };
    // Preserve log's exit status, keep only the latest rows, and exclude oversized JSON records.
    // Rows are about 1.2 KB each: the oldest are left out where all would exceed what a command
    // may return.
    // The command is built from fixed options and validated integers.
    Ok(format!(
        r#"
printf 'ARCNIX_UNIFIED_LOG_V1\n'
/bin/bash -o pipefail -s <<'ARCNIX_UNIFIED_LOG'
export LC_ALL=C
/usr/bin/log show --style ndjson --timezone UTC --no-pager --color none --no-loss {interval} {priority} |
  /usr/bin/awk 'length($0) <= 4096' |
  /usr/bin/tail -n {} |
  /usr/bin/awk '{NEWEST_ROWS}'
ARCNIX_UNIFIED_LOG
"#,
        query.entries() + 1
    ))
}

pub(super) fn parse_darwin(output: &str, query: &LogQuery) -> Result<LogSnapshot> {
    let mut lines = output.lines();
    ensure!(
        lines.next() == Some("ARCNIX_UNIFIED_LOG_V1"),
        "Incomplete macOS unified log response"
    );
    let mut entries = Vec::new();
    for line in lines.filter(|line| !line.trim().is_empty()) {
        let row: Value = serde_json::from_str(line).context("Invalid macOS unified log record")?;
        let Some(message) = row["eventMessage"].as_str() else {
            continue;
        };
        let field = |key| {
            row[key]
                .as_str()
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let priority = match row["messageType"].as_str() {
            Some("Fault") => Some(2),
            Some("Error") => Some(3),
            Some("Default" | "Release") => Some(5),
            Some("Info") => Some(6),
            Some("Debug") => Some(7),
            _ => None,
        };
        if query
            .priority
            .is_some_and(|limit| priority.is_none_or(|actual| actual > limit))
        {
            continue;
        }
        entries.push(LogEntry {
            timestamp: field("timestamp"),
            unit: field("subsystem").or_else(|| {
                field("processImagePath")
                    .and_then(|path| path.rsplit('/').next().map(str::to_owned))
            }),
            priority,
            message: message.chars().take(4096).collect(),
        });
    }
    let entries = entries.split_off(entries.len().saturating_sub(query.entries()));
    Ok(LogSnapshot {
        source: LogSource::Unified,
        entries,
        warnings: Vec::new(),
    })
}

pub(super) fn read_darwin(remote: &RemoteSession, query: &LogQuery) -> Result<LogSnapshot> {
    let output = checked_command(remote, &darwin_command(query)?, "Unified log")?;
    let mut snapshot = parse_darwin(&output.stdout, query)?;
    if !output.stderr.trim().is_empty() {
        snapshot.warnings.push(output.stderr.trim().to_owned());
    }
    Ok(snapshot)
}

pub(super) const WINDOWS_DISCOVER: &str = r#"
$sources = @()
$warnings = @()
foreach ($channel in @('System','Application')) {
    try {
        if ((Get-WinEvent -ListLog $channel).IsEnabled) { $sources += $channel }
    } catch { $warnings += "$channel event log is unavailable: $($_.Exception.Message)" }
}
$result = @{ sources = $sources; warnings = $warnings }
"#;

pub(super) fn discover_windows(remote: &RemoteSession) -> Result<LogCapabilities> {
    #[derive(Deserialize)]
    struct Reply {
        sources: Vec<String>,
        warnings: Vec<String>,
    }
    let reply = json::<Reply>(remote, WINDOWS_DISCOVER, "Windows Event Log")?;
    let sources = reply
        .sources
        .into_iter()
        .filter_map(|channel| match channel.as_str() {
            "System" => Some(LogSource::WindowsSystem),
            "Application" => Some(LogSource::WindowsApplication),
            _ => None,
        })
        .collect();
    Ok(LogCapabilities {
        sources,
        warnings: reply.warnings,
    })
}

pub(super) fn windows_script(query: &LogQuery) -> Result<String> {
    validate_query(query)?;
    ensure!(
        query.unit.trim().is_empty(),
        "Service-unit filters are unavailable for Windows Event Log"
    );
    let channel = match query.source {
        LogSource::WindowsSystem => "System",
        LogSource::WindowsApplication => "Application",
        _ => anyhow::bail!("This log source is unavailable on Windows"),
    };
    let (start, end) = match query.period {
        JournalPeriod::RecentHour => ("(Get-Date).AddHours(-1)".into(), None),
        JournalPeriod::Today => ("(Get-Date).Date".into(), None),
        JournalPeriod::Boot => (
            "(Get-CimInstance Win32_OperatingSystem).LastBootUpTime".into(),
            None,
        ),
        JournalPeriod::Window { start, end } => (
            format!("[DateTimeOffset]::FromUnixTimeSeconds({start}).LocalDateTime"),
            Some(format!(
                "$filter.EndTime=[DateTimeOffset]::FromUnixTimeSeconds({end}).LocalDateTime"
            )),
        ),
    };
    let level = match query.priority {
        Some(0 | 1) => return Ok("$result=@()".into()),
        Some(2) => "$filter.Level=@(1)",
        Some(3) => "$filter.Level=@(1,2)",
        Some(4 | 5) => "$filter.Level=@(1,2,3)",
        Some(6) => "$filter.Level=@(1,2,3,4)",
        _ => "",
    };
    Ok(format!(
        r#"
$filter=@{{LogName='{channel}';StartTime={start}}}
{end}
{level}
try {{
    $result=@(Get-WinEvent -FilterHashtable $filter -MaxEvents {limit} | ForEach-Object {{
        try {{ $message = [string]$_.Message }} catch {{ $message = '' }}
        if (!$message) {{ $message = "Event $($_.Id)" }}
        if ($message.Length -gt 768) {{
            $length = if ([char]::IsHighSurrogate($message[767])) {{ 767 }} else {{ 768 }}
            $message = $message.Substring(0, $length) + '...'
        }}
        $time = if ($_.TimeCreated) {{ $_.TimeCreated.ToUniversalTime().ToString('o') }} else {{ $null }}
        @{{ timestamp = $time; provider = $_.ProviderName; level = $_.Level; message = $message }}
    }})
}} catch {{
    if ($_.FullyQualifiedErrorId -like 'NoMatchingEventsFound,*') {{ $result=@() }} else {{ throw }}
}}
"#,
        end = end.unwrap_or_default(),
        limit = query.entries()
    ))
}

pub(super) fn read_windows(remote: &RemoteSession, query: &LogQuery) -> Result<LogSnapshot> {
    #[derive(Deserialize)]
    struct Event {
        timestamp: Option<String>,
        provider: Option<String>,
        level: Option<u8>,
        message: String,
    }
    let events = json::<Vec<Event>>(remote, &windows_script(query)?, "Windows Event Log")?;
    let entries = events
        .into_iter()
        .take(query.entries())
        .rev()
        .map(|row| LogEntry {
            timestamp: row.timestamp,
            unit: row.provider,
            priority: match row.level {
                Some(1) => Some(2),
                Some(2) => Some(3),
                Some(3) => Some(4),
                Some(4) => Some(6),
                Some(5) => Some(7),
                _ => None,
            },
            message: row.message,
        })
        .collect();
    Ok(LogSnapshot {
        source: query.source,
        entries,
        warnings: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::super::system_logs::read_command;
    use super::*;
    use crate::automation::copilot::server_tools::{CONTEXT_LINES, log_query};
    use crate::connection::host::HostOs;

    /// Every count the copilot may ask for reaches every system's reader with its whole context.
    #[test]
    fn copilot_queries_are_accepted_up_to_their_most_lines() {
        for lines in [1, 300, 301, 500] {
            for errors_only in [false, true] {
                let query = |os| log_query(os, None, lines, errors_only).unwrap();
                let read = lines + CONTEXT_LINES;
                let linux = read_command(&query(HostOs::Linux)).unwrap();
                assert!(linux.contains(&format!(" -n {read} ")), "{linux}");
                let mac = darwin_command(&query(HostOs::MacOs)).unwrap();
                assert!(mac.contains(&format!("tail -n {} |", read + 1)), "{mac}");
                let windows = windows_script(&query(HostOs::Windows)).unwrap();
                assert!(
                    windows.contains(&format!("-MaxEvents {read} ")),
                    "{windows}"
                );
            }
        }
        for os in [HostOs::Linux, HostOs::MacOs, HostOs::Windows] {
            let query = log_query(os, None, 501, false).unwrap();
            assert!(read_command(&query).is_err(), "the limit itself stays");
            assert!(darwin_command(&query).is_err() && windows_script(&query).is_err());
        }
    }

    /// The parser keeps the context too, and the newest entries when there are more.
    #[test]
    fn unified_log_entries_keep_their_context() {
        let query = log_query(HostOs::MacOs, None, 500, false).unwrap();
        let rows: String = (0..705)
            .map(|i| format!("{{\"eventMessage\":\"m{i}\",\"messageType\":\"Default\"}}\n"))
            .collect();
        let entries = parse_darwin(&format!("ARCNIX_UNIFIED_LOG_V1\n{rows}"), &query)
            .unwrap()
            .entries;
        assert_eq!((entries.len(), entries[0].message.as_str()), (700, "m5"));
    }

    /// Too much output loses its oldest rows, never part of one and never the newest.
    #[cfg(unix)]
    #[test]
    fn the_newest_rows_fit_in_what_a_command_may_return() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        let kept = |rows: usize, width: usize| -> Vec<String> {
            let mut awk = Command::new("awk")
                .arg(NEWEST_ROWS)
                .env("LC_ALL", "C")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let input: String = (0..rows)
                .map(|i| format!("{i:04}{}\n", "x".repeat(width - 5)))
                .collect();
            // All input is read before the first row is written, so neither side waits.
            awk.stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            let output = awk.wait_with_output().unwrap();
            assert!(output.status.success() && output.stdout.len() <= 900_000);
            let text = String::from_utf8(output.stdout).unwrap();
            text.lines().map(str::to_owned).collect()
        };
        assert_eq!(kept(701, 1_200).len(), 701);
        assert!(kept(0, 10).is_empty());
        let cut = kept(701, 4_000);
        assert_eq!(cut.len(), 225);
        assert!(cut[0].starts_with("0476") && cut[224].starts_with("0700"));
        assert!(cut.iter().all(|row| row.len() == 3_999));
    }
}
