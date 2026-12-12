pub(crate) mod disks_ui;
pub(crate) mod monitor_ui;
pub(crate) mod network_ui;
pub(crate) mod observability;
pub(crate) mod process_details_ui;
pub(crate) mod processes_ui;
pub(crate) mod resource_ports_ui;
pub(crate) mod resource_trends;

// Only accepted requests can receive a reply. Leave the screen retryable
// and report submission failures where it already shows worker errors.
fn track_read(
    result: Result<u64, (u64, &'static str)>,
    pending: &mut Option<u64>,
    error: &mut String,
) {
    *pending = result.ok();
    error.clear();
    if let Err((_, message)) = result {
        error.push_str(message);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn rejected_reads_are_visible_and_retries_track_only_accepted_serials() {
        let mut pending = None;
        let mut error = String::new();
        super::track_read(Err((15, "busy")), &mut pending, &mut error);
        assert_eq!(pending, None);
        assert_eq!(error, "busy");
        super::track_read(Ok(16), &mut pending, &mut error);
        assert_eq!(pending, Some(16));
        assert!(error.is_empty());
    }
}
