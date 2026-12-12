//! Each remote program runs in a single Python namespace. Keep its prerequisites
//! ordered here, including the exact separators used for reviewed script hashes.
const CONFIG: &str = include_str!("configuration_records.py");
const MAINTENANCE: &str = include_str!("record_maintenance.py");
const CLEANUP: &str = include_str!("record_cleanup.py");
const REPORTS: &str = include_str!("cleanup_records.py");
const AUDIT: &str = include_str!("audit_storage.py");

pub(crate) enum Program {
    Configuration,
    Maintenance,
    Cleanup,
    Reports,
    Audit,
    AuditDetails,
    AuditCleanup,
    Recovery,
    Export,
    TaskStops,
}

impl Program {
    pub(crate) fn source(self) -> String {
        let parts: &[&str] = match self {
            Self::Configuration => &[CONFIG],
            Self::Maintenance => &[CONFIG, MAINTENANCE],
            Self::Cleanup => &[CONFIG, MAINTENANCE, CLEANUP],
            Self::Reports => &[CONFIG, MAINTENANCE, REPORTS],
            Self::Audit => &[CONFIG, MAINTENANCE, REPORTS, AUDIT],
            Self::AuditDetails => &[
                CONFIG,
                MAINTENANCE,
                REPORTS,
                AUDIT,
                include_str!("audit_details.py"),
            ],
            Self::AuditCleanup => &[
                CONFIG,
                MAINTENANCE,
                CLEANUP,
                REPORTS,
                AUDIT,
                include_str!("audit_cleanup.py"),
            ],
            Self::Recovery => &[
                CONFIG,
                MAINTENANCE,
                CLEANUP,
                REPORTS,
                include_str!("record_recovery.py"),
            ],
            Self::Export => &[CONFIG, MAINTENANCE, include_str!("export_download.py")],
            Self::TaskStops => &[
                CONFIG,
                MAINTENANCE,
                CLEANUP,
                include_str!("../automation/task_stops.py"),
            ],
        };
        parts.join("\n").replace("\r\n", "\n")
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn bundled_programs_load_in_isolation() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    for (program, entry) in [
        (Program::Configuration, "main"),
        (Program::Maintenance, "maintenance_main"),
        (Program::Cleanup, "cleanup_prepare"),
        (Program::Reports, "cleanup_records_main"),
        (Program::Audit, "audit_storage_main"),
        (Program::AuditDetails, "audit_details_main"),
        (Program::AuditCleanup, "audit_cleanup_prepare"),
        (Program::Recovery, "recovery_prepare"),
        (Program::Export, "export_download_main"),
        (Program::TaskStops, "task_stop_preview_main"),
    ] {
        let mut child = Command::new("python3")
            .args([
                "-I",
                "-c",
                r#"
import sys
ns = {"__name__": "fixture"}
exec(compile(sys.stdin.read(), sys.argv[1], "exec"), ns)
assert callable(ns[sys.argv[1]])
assert ns["digest"](b"") == ns["hashlib"].sha256(b"").hexdigest()
"#,
                entry,
            ])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(program.source().as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success(), "{entry}");
    }
}
