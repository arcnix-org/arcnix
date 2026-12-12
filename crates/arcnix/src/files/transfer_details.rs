//! Session-only file manifests and progress beneath a transfer queue item.
use arcnix_core::files::transfer::{FileProgress, FileStatus, TransferPlan};

use crate::*;

#[derive(Clone, Default)]
pub(crate) struct Details {
    pub batch: Option<String>,
    pub summary: Option<arcnix_core::files::transfer::TransferSummary>,
    pub retries: u32,
    pub expanded: bool,
    pub is_directory: bool,
    pub merged_directory: bool,
    planned: bool,
    files: Vec<DetailFile>,
}

#[derive(Clone)]
struct DetailFile {
    path: String,
    total_bytes: u64,
    transferred_bytes: u64,
    status: FileStatus,
}

fn terminal(status: &FileStatus) -> bool {
    matches!(
        status,
        FileStatus::Completed | FileStatus::Skipped | FileStatus::Cancelled | FileStatus::Failed(_)
    )
}

pub(crate) fn plan(s: &mut State, id: &str, plan: &TransferPlan) {
    let details = s.transfer_details.entry(id.to_owned()).or_default();
    details.is_directory = plan.is_directory;
    details.merged_directory = plan.merged_directory;
    details.planned = true;
    details.files = plan
        .files
        .iter()
        .map(|file| DetailFile {
            path: file.relative_path.clone(),
            total_bytes: file.size,
            transferred_bytes: 0,
            status: FileStatus::Queued,
        })
        .collect();
}

pub(crate) fn file_progress(s: &mut State, id: &str, progress: FileProgress) {
    update(s, id, progress);
    s.transfer_now = std::time::Instant::now();
    let paused =
        waiting(s, id) || reconnecting(s, id).is_some() || workspace::transfer_paused(s, id);
    if let Some(meter) = s.transfer_meters.get_mut(id) {
        if paused {
            meter.pause(s.transfer_now);
        } else {
            meter.resume(s.transfer_now);
        }
    }
}

pub(crate) fn update(s: &mut State, id: &str, progress: FileProgress) {
    let Some(file) = s
        .transfer_details
        .get_mut(id)
        .and_then(|details| details.files.get_mut(progress.index))
    else {
        return;
    };
    if terminal(&file.status) {
        return;
    }
    file.total_bytes = file.total_bytes.max(progress.total_bytes);
    // Events arrive in order; a restarted file or a resume that drops the
    // partial's unverified end legitimately moves backwards.
    file.transferred_bytes = progress.transferred_bytes.min(file.total_bytes);
    file.status = progress.status;
}

pub(crate) fn waiting(s: &State, id: &str) -> bool {
    let Some(details) = s.transfer_details.get(id) else {
        return false;
    };
    details
        .files
        .iter()
        .any(|file| file.status == FileStatus::Waiting)
        && !details
            .files
            .iter()
            .any(|file| file.status == FileStatus::Running)
}

/// The latest reconnect attempt while no file of the job is transferring.
pub(crate) fn reconnecting(s: &State, id: &str) -> Option<u32> {
    let details = s.transfer_details.get(id)?;
    if details
        .files
        .iter()
        .any(|file| file.status == FileStatus::Running)
    {
        return None;
    }
    details
        .files
        .iter()
        .filter_map(|file| match file.status {
            FileStatus::Reconnecting(attempt) => Some(attempt),
            _ => None,
        })
        .max()
}

pub(crate) fn finish(s: &mut State, id: &str, status: &TransferStatus) {
    let Some(details) = s.transfer_details.get_mut(id) else {
        return;
    };
    for file in &mut details.files {
        if terminal(&file.status) {
            continue;
        }
        file.status = match status {
            TransferStatus::Completed => {
                file.transferred_bytes = file.total_bytes;
                FileStatus::Completed
            }
            TransferStatus::Cancelled => FileStatus::Cancelled,
            TransferStatus::Failed(error) if file.status != FileStatus::Queued => {
                FileStatus::Failed(error.clone())
            }
            TransferStatus::Failed(_) => FileStatus::Cancelled,
            _ => continue,
        };
    }
}

impl Details {
    pub(crate) fn retry(&mut self) {
        self.retries = self.retries.saturating_add(1);
        self.summary = None;
        self.files = Vec::new();
        self.planned = false;
        self.merged_directory = false;
    }
}

impl State {
    pub(crate) fn batch(&self, id: &str) -> Option<&String> {
        self.transfer_details.get(id)?.batch.as_ref()
    }

    pub(crate) fn retain_transfers(&mut self, keep: impl Fn(&TransferJob) -> bool) {
        self.jobs.retain(|j| {
            if keep(j) {
                return true;
            }
            self.transfer_details.remove(&j.id);
            self.transfer_meters.remove(&j.id);
            self.desktop_uploads.remove(&j.id);
            self.direct_relayed.remove(&j.id);
            self.direct_copies.remove(&j.id);
            self.queued_pauses.remove(&j.id);
            false
        });
    }
}

#[test]
fn retry_keeps_batch_and_view_but_drops_attempt_results() {
    let mut details = Details {
        expanded: true,
        is_directory: true,
        planned: true,
        merged_directory: true,
        batch: Some("batch".into()),
        summary: Some(Default::default()),
        ..Default::default()
    };
    details.retry();
    details.retry();
    assert_eq!(details.batch.as_deref(), Some("batch"));
    assert!(details.expanded && details.is_directory);
    assert!(!details.planned && !details.merged_directory);
    assert!(details.summary.is_none());
    assert_eq!(details.retries, 2);
}

fn percent(file: &DetailFile) -> f64 {
    if matches!(file.status, FileStatus::Completed | FileStatus::Skipped) {
        100.
    } else if file.total_bytes == 0 {
        0.
    } else {
        (file.transferred_bytes as f64 / file.total_bytes as f64 * 100.).clamp(0., 99.9)
    }
}

fn status_label(status: &FileStatus) -> String {
    match status {
        FileStatus::Queued => "等待中".into(),
        FileStatus::Running => "正在传输".into(),
        FileStatus::Waiting => "等待文件冲突处理".into(),
        FileStatus::Reconnecting(attempt) => reconnecting_label(*attempt),
        FileStatus::Completed => "已完成".into(),
        FileStatus::Skipped => "已跳过".into(),
        FileStatus::Cancelled => "已取消".into(),
        FileStatus::Failed(error) => format!("失败：{error}"),
    }
}

pub(crate) fn reconnecting_label(attempt: u32) -> String {
    format!("连接中断，正在重新连接（第 {attempt} 次）")
}

pub(crate) fn toggle(ui: Ui, job: Cage<TransferJob>) -> impl Widget {
    let state = ui.state;
    glory::ui::button()
        .class("transfer-details-toggle")
        .name(i18n::bind(state.map(move |s| {
            if s.transfer_details
                .get(&job.get().id)
                .is_some_and(|details| details.expanded)
            {
                "收起文件进度"
            } else {
                "展开文件进度"
            }
            .to_owned()
        })))
        .label("")
        .fill(icons::disclosure_icon(state.map(move |s| {
            s.transfer_details
                .get(&job.get().id)
                .is_some_and(|details| details.expanded)
        })))
        .semantics(state.map(move |s| {
            Some(Box::new(glory::render::Semantics {
                expanded: Some(
                    s.transfer_details
                        .get(&job.get().id)
                        .is_some_and(|details| details.expanded),
                ),
                ..Default::default()
            }))
        }))
        .on(activate, move |_| {
            state.revise(|s| {
                let details = s.transfer_details.entry(job.get().id).or_default();
                details.expanded = !details.expanded;
            })
        })
}

pub(crate) fn listing(ui: Ui, job: Cage<TransferJob>) -> impl Widget {
    let state = ui.state;
    col()
        .class(state.map(move |s| {
            if s.transfer_details
                .get(&job.get().id)
                .is_some_and(|details| details.expanded)
            {
                "transfer-details"
            } else {
                "hidden"
            }
            .to_owned()
        }))
        .fill((
            text()
                .class("transfer-files-summary")
                .content(state.map(move |s| {
                    let Some(details) = s.transfer_details.get(&job.get().id) else {
                        return String::new();
                    };
                    if !details.planned {
                        return String::new();
                    }
                    let completed = details
                        .files
                        .iter()
                        .filter(|file| {
                            matches!(file.status, FileStatus::Completed | FileStatus::Skipped)
                        })
                        .count();
                    i18n::translate(&format!(
                        "{} 个文件 · 已处理 {}",
                        details.files.len(),
                        completed
                    ))
                })),
            text()
                .class(state.map(move |s| {
                    if s.transfer_details
                        .get(&job.get().id)
                        .is_none_or(|details| details.files.is_empty())
                    {
                        "transfer-files-empty"
                    } else {
                        "hidden"
                    }
                    .to_owned()
                }))
                .content(i18n::bind(state.map(move |s| {
                    let current = job.get();
                    let details = s.transfer_details.get(&current.id);
                    if details.is_some_and(|details| details.planned) {
                        "没有需要传输的文件".to_owned()
                    } else {
                        match &current.status {
                            TransferStatus::Queued => "等待扫描文件…".into(),
                            TransferStatus::Running => "正在扫描文件…".into(),
                            TransferStatus::Completed => "没有需要传输的文件".into(),
                            TransferStatus::Cancelled => "已取消".into(),
                            TransferStatus::Failed(error) => format!("失败：{error}"),
                        }
                    }
                }))),
            each(state.map(move |s| {
                s.transfer_details
                    .get(&job.get().id)
                    .filter(|details| details.expanded)
                    .map(|details| details.files.clone())
                    .unwrap_or_default()
            }))
            .key(|file| file.path.clone())
            .children(move |item| {
                let file = item.value;
                row().class("transfer-file-row").fill((
                    text()
                        .class("transfer-file-path")
                        .selectable(true)
                        .content(file.map(|file| file.path.clone())),
                    text()
                        .class("transfer-file-status")
                        .content(i18n::bind(file.map(|file| status_label(&file.status)))),
                    col().class("transfer-file-progress-content").fill(
                        col()
                            .class(file.map(|file| {
                                match file.status {
                                    FileStatus::Failed(_) => {
                                        "job-progress transfer-file-progress failed"
                                    }
                                    FileStatus::Cancelled => {
                                        "job-progress transfer-file-progress cancelled"
                                    }
                                    _ => "job-progress transfer-file-progress",
                                }
                                .to_owned()
                            }))
                            .name(i18n::bind("文件传输进度"))
                            .role(glory::render::Role::ProgressBar)
                            .semantics(file.map(|file| {
                                Some(Box::new(glory::render::Semantics {
                                    progress: Some(glory::render::ProgressValue {
                                        min: 0.,
                                        max: 100.,
                                        current: Some(percent(file)),
                                        value_text: None,
                                    }),
                                    ..Default::default()
                                }))
                            }))
                            .fill(col().style(file.map(|file| {
                                glory::style::Style::new()
                                    .width(glory::style::Length::Percent(percent(file)))
                            }))),
                    ),
                    text()
                        .class("transfer-file-bytes")
                        .content(file.map(|file| {
                            format!(
                                "{} / {}",
                                transfer_progress::bytes(file.transferred_bytes),
                                transfer_progress::bytes(file.total_bytes),
                            )
                        })),
                    text()
                        .class("transfer-file-percent")
                        .content(file.map(|file| format!("{:.1}%", percent(file)))),
                ))
            }),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfinished_and_failed_files_never_claim_full_progress() {
        let mut file = DetailFile {
            path: "nested/file.txt".into(),
            total_bytes: 10,
            transferred_bytes: 10,
            status: FileStatus::Running,
        };
        assert_eq!(percent(&file), 99.9);
        file.status = FileStatus::Failed("publish failed".into());
        assert_eq!(percent(&file), 99.9);
        file.status = FileStatus::Completed;
        assert_eq!(percent(&file), 100.);
        file.total_bytes = 0;
        file.transferred_bytes = 0;
        assert_eq!(percent(&file), 100.);
        file.status = FileStatus::Cancelled;
        assert_eq!(percent(&file), 0.);
    }
}
