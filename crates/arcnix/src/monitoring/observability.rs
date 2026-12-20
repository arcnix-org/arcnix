use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arcnix_core::observability::metrics::{ResourceReading, ResourceSnapshot, ResourceUsage};
use arcnix_core::observability::system_logs::{
    JournalPeriod, LogCapabilities, LogQuery, LogSnapshot, LogSource,
};

use crate::log_text::{LogSpan, Spans};
use crate::*;

#[derive(Clone, Default)]
pub(crate) struct MetricState {
    pub section: monitor_ui::Section,
    pub gpu_id: String,
    pub logical_view: bool,
    pub remote_platform: Option<arcnix_core::connection::host::HostOs>,
    pub pending: Option<u64>,
    previous: Option<ResourceSnapshot>,
    entry_refresh: bool,
    pub usage: Option<ResourceUsage>,
    pub error: String,
    pub(super) completed: Option<Instant>,
    pub updated: String,
    pub history: arcnix_core::observability::metric_history::History,
    pub origin: Option<Instant>,
    pub paused: bool,
    pub window: u16,
}
impl MetricState {
    fn refresh_due(&self, interval: u64) -> bool {
        if self.pending.is_some() || self.paused {
            return false;
        }
        if self.entry_refresh {
            // A tick can coincide with the baseline reply. Give the host's
            // uptime and processor counters time to advance before reading again.
            return self.previous.is_none()
                || self
                    .completed
                    .is_none_or(|at| at.elapsed() >= Duration::from_millis(200));
        }
        due(self.completed, interval)
    }
}

#[derive(Clone, Default)]
pub(crate) struct LogsState {
    pub pending: Option<u64>,
    discovering: bool,
    pub capabilities: Option<LogCapabilities>,
    pub query: LogQuery,
    pub snapshot: Option<LogSnapshot>,
    /// The request that produced `snapshot`, which keys its rendered spans.
    reply: u64,
    pub filter: String,
    pub auto_refresh: bool,
    pub error: String,
    completed: Option<Instant>,
    updated: String,
}
impl LogsState {
    fn track(&mut self, result: Result<u64, (u64, &'static str)>, discover: bool) {
        super::track_read(result, &mut self.pending, &mut self.error);
        self.discovering = discover && result.is_ok();
        if result.is_err() {
            self.completed = Some(Instant::now());
        }
    }

    pub(crate) fn select_service(&mut self, unit: String) {
        *self = Self {
            capabilities: self.capabilities.take(),
            query: LogQuery {
                unit,
                ..Default::default()
            },
            ..Default::default()
        };
    }
}
fn clock_label() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        % 86400;
    format!(
        "{:02}:{:02}:{:02} UTC",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}
fn due(last: Option<Instant>, seconds: u64) -> bool {
    last.is_none_or(|at| at.elapsed() >= Duration::from_secs(seconds))
}
impl Ui {
    pub(crate) fn metrics_refresh(&self) {
        if !self
            .state
            .with(|s| s.connected && !s.system_task_running && s.metrics.pending.is_none())
        {
            return;
        }
        let result = self.submit_worker(Action::MetricsSample(
            self.state
                .with(|s| s.metrics.section == monitor_ui::Section::Gpu),
        ));
        self.state.revise(|s| {
            super::track_read(result, &mut s.metrics.pending, &mut s.metrics.error);
            if result.is_err() {
                s.metrics.completed = Some(Instant::now());
                metrics_leave(s);
            }
        });
    }
    pub(crate) fn logs_discover(&self) {
        if !self.state.with(log_ready) {
            return;
        }
        let result = self.submit_worker(Action::LogsDiscover);
        self.state.revise(|s| {
            s.system_logs.track(result, true);
        });
    }
    pub(crate) fn logs_refresh(&self) {
        if !self.state.with(log_can_read) {
            return;
        }
        let query = self.state.with(|s| s.system_logs.query.clone());
        let result = self.submit_worker(Action::LogsRead(query));
        self.state.revise(|s| {
            s.system_logs.track(result, false);
        });
    }
    pub(crate) fn observability_enter(&self) {
        let Some(section) = self.state.with(monitor_ui::active) else {
            return;
        };
        if section.samples_metrics() && !self.state.with(|s| s.metrics.paused) {
            // Keep the entry request due even if a system task blocks submission.
            self.state.revise(|s| s.metrics.entry_refresh = true);
            self.metrics_refresh();
        }
        self.monitor_detail_enter();
    }
    pub(crate) fn logs_enter(&self) {
        if self.state.with(|s| {
            s.system_logs.capabilities.as_ref().is_none_or(|cap| {
                cap.sources.is_empty() || !cap.sources.contains(&s.system_logs.query.source)
            })
        }) {
            self.logs_discover();
        } else {
            self.logs_refresh();
        }
    }
    pub(crate) fn observability_tick(&self) {
        let Some(section) = self
            .state
            .with(|s| monitor_ui::active(s).filter(|_| !s.system_task_running))
        else {
            return;
        };
        match section {
            section
                if section.samples_metrics()
                    && self
                        .state
                        .with(|s| s.metrics.refresh_due(server_apps_ui::resource_interval(s))) =>
            {
                self.metrics_refresh()
            }
            monitor_ui::Section::Logs
                if self.state.with(|s| {
                    s.system_logs.auto_refresh && log_can_read(s) && due(s.system_logs.completed, 5)
                }) =>
            {
                self.logs_refresh()
            }
            _ => {}
        }
    }
}
pub(crate) fn metrics_event(
    ui: &Ui,
    serial: u64,
    result: std::result::Result<ResourceReading, String>,
) {
    if !ui.state.with(|s| s.metrics.pending == Some(serial)) {
        return;
    }
    ui.state.revise(|s| {
        let sampling = monitor_ui::active(s).is_some_and(monitor_ui::Section::samples_metrics);
        let interval = server_apps_ui::resource_interval(s);
        let m = &mut s.metrics;
        m.pending = None;
        // The first counter read on entry only establishes a baseline. Let the
        // next polling tick finish this interval, then resume the configured
        // cadence. Check before clearing stale counters so slow reads cannot loop.
        m.entry_refresh = m.entry_refresh
            && sampling
            && !m.paused
            && m.previous.is_none()
            && result.as_ref().is_ok_and(|reading| {
                reading.snapshot.cpu.is_some() || !reading.snapshot.networks.is_empty()
            });
        if m.completed
            .is_some_and(|at| at.elapsed() > Duration::from_secs(interval.saturating_mul(2)))
        {
            m.history.interrupt();
            m.previous = None;
        }
        m.completed = Some(Instant::now());
        let at = m
            .origin
            .get_or_insert_with(Instant::now)
            .elapsed()
            .as_secs_f64();
        match result {
            Ok(reading) => {
                if m.section == monitor_ui::Section::Gpu
                    && matches!(
                        reading.snapshot.gpus,
                        arcnix_core::observability::metrics::GpuSample::NotRequested
                    )
                {
                    // A CPU-only request was already in flight when the GPU page opened.
                    m.completed = None;
                }
                m.remote_platform = reading.remote_platform;
                m.usage = Some(reading.usage(m.previous.as_ref()));
                m.history.push(at, m.usage.as_ref());
                m.previous = Some(reading.snapshot);
                m.updated = clock_label();
                m.error.clear();
            }
            Err(error) => {
                m.history.push(at, None);
                m.error = error;
                m.previous = None;
            }
        }
        if !sampling {
            m.history.interrupt();
            m.previous = None;
        }
    });
}
pub(crate) fn metrics_leave(s: &mut State) {
    interrupt_metrics(&mut s.metrics);
}

pub(crate) fn interrupt_metrics(metrics: &mut MetricState) {
    metrics.entry_refresh = false;
    metrics.history.interrupt();
    metrics.previous = None;
}
impl LogsState {
    pub(crate) fn capabilities_received(
        &mut self,
        serial: u64,
        result: std::result::Result<LogCapabilities, String>,
    ) -> bool {
        if self.pending != Some(serial) || !self.discovering {
            return false;
        }
        let success = result.as_ref().is_ok_and(|c| !c.sources.is_empty());
        self.pending = None;
        self.discovering = false;
        self.completed = Some(Instant::now());
        match result {
            Ok(capabilities) => {
                if !capabilities.sources.contains(&self.query.source) {
                    if self.query.source == LogSource::Journal && !self.query.unit.is_empty() {
                        self.error = "Service logs require a readable systemd journal.".into();
                    } else if let Some(source) = capabilities.sources.first() {
                        self.query.source = *source;
                        self.snapshot = None;
                        self.updated.clear();
                    }
                }
                if capabilities.sources.is_empty() && self.error.is_empty() {
                    self.error =
                        "没有可读取的日志源。请检查服务器日志服务和当前账号的读取权限。".into();
                }
                self.capabilities = Some(capabilities);
            }
            Err(error) => self.error = error,
        }
        success
    }

    pub(crate) fn snapshot_received(
        &mut self,
        serial: u64,
        result: std::result::Result<LogSnapshot, String>,
    ) {
        if self.pending != Some(serial) || self.discovering {
            return;
        }
        self.pending = None;
        self.completed = Some(Instant::now());
        match result {
            Ok(snapshot) => {
                self.snapshot = Some(snapshot);
                self.reply = serial;
                self.updated = clock_label();
                self.error.clear();
            }
            Err(error) => self.error = error,
        }
    }
}

pub(crate) fn logs_capabilities_event(
    ui: &Ui,
    serial: u64,
    result: std::result::Result<LogCapabilities, String>,
) {
    if ui.state.revise(|s| {
        s.system_logs.capabilities_received(serial, result)
            && monitor_ui::active(s) == Some(monitor_ui::Section::Logs)
    }) {
        ui.logs_refresh();
    }
}
fn log_ready(s: &State) -> bool {
    s.connected && !s.system_task_running && s.system_logs.pending.is_none()
}
fn log_can_read(s: &State) -> bool {
    log_ready(s)
        && s.system_logs
            .capabilities
            .as_ref()
            .is_some_and(|cap| cap.sources.contains(&s.system_logs.query.source))
}
fn update_query(ui: &Ui, change: impl FnOnce(&mut LogQuery)) {
    if !ui.state.with(log_ready) {
        return;
    }
    ui.state.revise(|s| {
        change(&mut s.system_logs.query);
        s.system_logs.snapshot = None;
        s.system_logs.updated.clear();
    });
    ui.logs_refresh();
}
fn priority_label(priority: Option<u8>) -> &'static str {
    match priority {
        Some(3) => "错误及以上",
        Some(4) => "警告及以上",
        _ => "全部级别",
    }
}
fn period_choice(ui: Ui, period: JournalPeriod, label: &'static str) -> impl Widget {
    let state = ui.state;
    sapid::button()
        .class(state.map(move |s| {
            if s.system_logs.query.period == period {
                "button compact choice active"
            } else {
                "button compact choice"
            }
            .to_string()
        }))
        .name(i18n::bind(format!("日志时间范围：{label}")))
        .label(i18n::bind(label))
        .enabled(state.map(log_ready))
        .on_press(move || update_query(&ui, |q| q.period = period))
}
fn priority_choice(ui: Ui, priority: Option<u8>) -> impl Widget {
    let state = ui.state;
    let label = priority_label(priority);
    sapid::button()
        .class(state.map(move |s| {
            if s.system_logs.query.priority == priority {
                "button compact choice active"
            } else {
                "button compact choice"
            }
            .to_string()
        }))
        .name(i18n::bind(format!("日志严重级别：{label}")))
        .label(i18n::bind(label))
        .enabled(state.map(log_ready))
        .on_press(move || update_query(&ui, |q| q.priority = priority))
}
/// The current snapshot's entries that match the filter, with their terminal
/// colors. Colors never carry from one entry into the next: entries can come
/// from different services, and the filter can hide any of them.
fn log_spans(snapshot: &LogSnapshot, filter: &str) -> Vec<LogSpan> {
    shown_spans(snapshot, filter).0
}

/// The spans of the entries the filter shows, and whether it shows any.
fn shown_spans(snapshot: &LogSnapshot, filter: &str) -> (Vec<LogSpan>, bool) {
    let needle = filter.to_lowercase();
    let mut spans = Spans::default();
    let mut shown = false;
    for e in &snapshot.entries {
        let start = spans.mark();
        if shown {
            spans.newline();
        }
        let mut prefix = Vec::new();
        if let Some(t) = &e.timestamp {
            prefix.push(t.clone());
        }
        if let Some(p) = e.priority {
            prefix.push(format!(
                "[{}]",
                i18n::translate(match p {
                    0 => "紧急",
                    1 => "警报",
                    2 => "严重",
                    3 => "错误",
                    4 => "警告",
                    5 => "通知",
                    6 => "信息",
                    _ => "调试",
                })
            ));
        }
        if let Some(u) = &e.unit {
            prefix.push(u.clone());
        }
        if !prefix.is_empty() {
            spans.plain(&format!("{}  ", prefix.join(" ")), "");
        }
        let message = spans.mark();
        spans.reset();
        spans.output_lines(&e.message);
        // The filter matches the text as shown, without escape sequences.
        if !needle.is_empty()
            && !format!(
                "{} {} {}",
                e.timestamp.as_deref().unwrap_or(""),
                e.unit.as_deref().unwrap_or(""),
                spans.text_since(message)
            )
            .to_lowercase()
            .contains(&needle)
        {
            spans.truncate(start);
            continue;
        }
        shown = true;
    }
    if !shown {
        spans.plain(
            &i18n::translate(if needle.is_empty() {
                "当前条件下没有日志记录。"
            } else {
                "没有匹配此筛选的记录。"
            }),
            "",
        );
    }
    (spans.finish(), shown)
}

/// Ask Copilot on the logs: the lines the filter shows, as shown. The view has no line selection,
/// so the filter narrows them; more than an attachment holds is cut, and the chip says so.
fn copilot_logs(s: &State) -> Option<(String, String)> {
    let l = &s.system_logs;
    let snapshot = l.snapshot.as_ref()?;
    let (spans, shown) = shown_spans(snapshot, &l.filter);
    shown.then(|| {
        (
            i18n::translate(snapshot.source.label()),
            spans.into_iter().map(|span| span.text).collect(),
        )
    })
}
pub(crate) fn logs_window_tools(ui: Ui) -> impl Widget {
    let state = ui.state;
    let discover = ui.clone();
    row().class("desktop-app-tools logs-window-tools").fill((
        crate::help_ui::tip("Logs", "读取最近 200 条记录；仅使用当前账号的读取权限。"),
        icon_action("重新检测日志源", Icon::Search)
            .class("icon-button logs-discover")
            .enabled(state.map(log_ready))
            .on_press(move || discover.logs_discover()),
        icon_action("刷新系统日志", Icon::Refresh)
            .class("icon-button logs-refresh")
            .enabled(state.map(log_can_read))
            .on_press({
                let ui = ui.clone();
                move || ui.logs_refresh()
            }),
        crate::automation::COPILOT_PREVIEW.then(|| {
            icon_action("Ask Copilot about all lines shown", Icon::Assistant)
                .class("icon-button logs-ask-copilot")
                .enabled(state.map(|s| s.selected.is_some() && copilot_logs(s).is_some()))
                .on_press(move || {
                    if let Some((label, text)) = ui.state.with(copilot_logs) {
                        ui.ask_copilot(
                            arcnix_core::automation::copilot::attachments::Source::Logs,
                            &label,
                            Ok(text),
                        );
                    }
                })
        }),
    ))
}

pub(crate) fn logs(ui: Ui) -> impl Widget {
    let state = ui.state;
    let source_ui = ui.clone();
    let query_ui = ui.clone();
    let period_ui = ui.clone();
    let priority_ui = ui.clone();
    let auto_ui = ui.clone();
    let commit_ui = ui.clone();
    col().class("observability-page system-logs-page").fill((
        when(state.map(|s| !s.connected), || {
            text()
                .class("software-empty")
                .content(i18n::bind("连接服务器后查看系统日志。"))
        }),
        when(state.map(|s| s.connected), move || {
            let source_ui = source_ui.clone();
            let query_ui = query_ui.clone();
            let period_ui = period_ui.clone();
            let priority_ui = priority_ui.clone();
            let auto_ui = auto_ui.clone();
            let commit_ui = commit_ui.clone();
            col().class("observability-content").fill((
                row().class("logs-sources").fill(
                    each(state.map(|s| {
                        s.system_logs
                            .capabilities
                            .as_ref()
                            .map(|c| c.sources.clone())
                            .unwrap_or_default()
                    }))
                    .key(|source| source.label().to_string())
                    .children(move |item| {
                        let switch = source_ui.clone();
                        let source = item.value;
                        sapid::button()
                            .class(state.map(move |s| {
                                if s.system_logs.query.source == source.get() {
                                    "button active"
                                } else {
                                    "button"
                                }
                                .to_string()
                            }))
                            .label(i18n::bind(source.map(|v| v.label().to_string())))
                            .enabled(state.map(log_ready))
                            .on_press(move || update_query(&switch, |q| q.source = source.get()))
                    }),
                ),
                when(
                    state.map(|s| s.system_logs.query.source.supports_time_filter()),
                    move || {
                        let query_ui = query_ui.clone();
                        let period_ui = period_ui.clone();
                        let priority_ui = priority_ui.clone();
                        let commit_ui = commit_ui.clone();
                        row().class("logs-query").fill((
                            when(
                                state.map(|s| s.system_logs.query.source == LogSource::Journal),
                                move || {
                                    col().class("field logs-unit").fill((
                                        text()
                                            .class("field-label")
                                            .content(i18n::bind("服务单元（留空查看全部）")),
                                        input()
                                            .name(i18n::bind("日志服务单元"))
                                            .value(state.map(|s| s.system_logs.query.unit.clone()))
                                            .enabled(state.map(log_ready))
                                            .on(value_changed, move |e| {
                                                if let glory::ui::Event::ValueChanged {
                                                    value,
                                                    ..
                                                } = e
                                                {
                                                    state.revise(|s| {
                                                        s.system_logs.query.unit = value;
                                                        s.system_logs.auto_refresh = false;
                                                        s.system_logs.snapshot = None;
                                                        s.system_logs.updated.clear();
                                                    });
                                                }
                                            })
                                            .on(commit, {
                                                let commit_ui = commit_ui.clone();
                                                move |_| commit_ui.logs_refresh()
                                            }),
                                    ))
                                },
                            ),
                            col().class("field").fill((
                                text().class("field-label").content(i18n::bind("时间范围")),
                                row().class("logs-options").fill((
                                    period_choice(
                                        period_ui.clone(),
                                        JournalPeriod::RecentHour,
                                        "最近一小时",
                                    ),
                                    period_choice(period_ui.clone(), JournalPeriod::Today, "今天"),
                                    period_choice(
                                        period_ui.clone(),
                                        JournalPeriod::Boot,
                                        "本次启动",
                                    ),
                                )),
                            )),
                            col().class("field").fill((
                                text().class("field-label").content(i18n::bind("严重级别")),
                                row().class("logs-options").fill((
                                    priority_choice(priority_ui.clone(), None),
                                    priority_choice(priority_ui.clone(), Some(4)),
                                    priority_choice(priority_ui.clone(), Some(3)),
                                )),
                            )),
                            sapid::button()
                                .class("button")
                                .label(i18n::bind("查询日志"))
                                .enabled(state.map(log_can_read))
                                .on_press(move || query_ui.logs_refresh()),
                        ))
                    },
                ),
                row().class("logs-toolbar").fill((
                    input()
                        .name(i18n::bind("筛选当前日志"))
                        .semantics(Some(Box::new(Semantics {
                            placeholder: Some(i18n::translate("筛选当前结果…")),
                            ..Default::default()
                        })))
                        .class("logs-filter")
                        .value(state.map(|s| s.system_logs.filter.clone()))
                        .on(value_changed, move |e| {
                            if let glory::ui::Event::ValueChanged { value, .. } = e {
                                state.revise(|s| s.system_logs.filter = value);
                            }
                        }),
                    sapid::button()
                        .class(state.map(|s| {
                            if s.system_logs.auto_refresh {
                                "button active"
                            } else {
                                "button"
                            }
                            .to_string()
                        }))
                        .name(i18n::bind("切换日志自动刷新"))
                        .label(i18n::bind(state.map(|s| {
                            if s.system_logs.auto_refresh {
                                "自动刷新：开 · 5 秒"
                            } else {
                                "自动刷新：关"
                            }
                            .to_string()
                        })))
                        .enabled(state.map(log_can_read))
                        .on_press(move || {
                            auto_ui.state.revise(|s| {
                                s.system_logs.auto_refresh = !s.system_logs.auto_refresh
                            })
                        }),
                )),
                text()
                    .class("observability-status")
                    .content(i18n::bind(state.map(|s| {
                        let l = &s.system_logs;
                        if s.system_task_running {
                            "系统任务执行中，日志刷新已暂停".into()
                        } else if l.discovering {
                            "正在检测可用日志源…".into()
                        } else if l.pending.is_some() {
                            "正在读取日志…".into()
                        } else if l.updated.is_empty() {
                            "等待查询".into()
                        } else {
                            format!(
                                "{} 条记录 · 最近读取 {}{}",
                                l.snapshot.as_ref().map(|r| r.entries.len()).unwrap_or(0),
                                l.updated,
                                if l.error.is_empty() {
                                    ""
                                } else {
                                    " · 显示上次成功结果"
                                }
                            )
                        }
                    }))),
                text()
                    .class(state.map(|s| {
                        if s.system_logs.error.is_empty() {
                            "hidden"
                        } else {
                            "software-error"
                        }
                        .to_string()
                    }))
                    .content(i18n::bind(state.map(|s| s.system_logs.error.clone()))),
                text()
                    .class("observability-warning")
                    .content(i18n::bind(state.map(|s| {
                        let mut w = s
                            .system_logs
                            .capabilities
                            .as_ref()
                            .map(|c| c.warnings.clone())
                            .unwrap_or_default();
                        if let Some(r) = &s.system_logs.snapshot {
                            w.extend(r.warnings.clone());
                        }
                        w.join("\n")
                    }))),
                // The scrolling block stays, so refreshes keep the scroll position.
                // Its spans are rebuilt for a new reply, filter or language;
                // other state changes leave them alone.
                view().class("system-log-output").fill(
                    each(state.map(|s| {
                        let l = &s.system_logs;
                        l.snapshot
                            .as_ref()
                            .map(|_| (l.reply, l.filter.clone(), s.config.settings.language as u8))
                            .into_iter()
                            .collect::<Vec<_>>()
                    }))
                    .key(Clone::clone)
                    .children(move |_| {
                        crate::log_text::view_spans(
                            "log-text",
                            &state.with_untracked(|s| {
                                let l = &s.system_logs;
                                l.snapshot
                                    .as_ref()
                                    .map(|r| log_spans(r, &l.filter))
                                    .unwrap_or_default()
                            }),
                        )
                    }),
                ),
            ))
        }),
    ))
}

#[cfg(test)]
mod tests {
    use arcnix_core::observability::system_logs::LogEntry;

    use super::*;

    #[test]
    fn entry_refresh_respects_pending_pause_and_interruption() {
        let mut metrics = MetricState {
            entry_refresh: true,
            completed: Some(Instant::now() - Duration::from_secs(1)),
            previous: Some(ResourceSnapshot::default()),
            ..Default::default()
        };
        assert!(metrics.refresh_due(30));
        metrics.pending = Some(1);
        assert!(!metrics.refresh_due(30));
        metrics.pending = None;
        metrics.paused = true;
        assert!(!metrics.refresh_due(30));
        metrics.paused = false;
        interrupt_metrics(&mut metrics);
        assert!(!metrics.refresh_due(30));
    }

    #[test]
    fn rejected_auto_refresh_waits_for_the_next_interval() {
        let mut logs = LogsState::default();
        logs.track(Err((1, "busy")), true);
        assert!(!logs.discovering);
        assert!(logs.pending.is_none());
        assert!(!due(logs.completed, 5));
        logs.track(Ok(2), true);
        assert!(logs.discovering);
        assert_eq!(logs.pending, Some(2));
    }

    fn snapshot(messages: &[(&str, &str)]) -> LogSnapshot {
        LogSnapshot {
            source: LogSource::Journal,
            entries: messages
                .iter()
                .map(|(unit, message)| LogEntry {
                    timestamp: None,
                    unit: Some((*unit).into()),
                    priority: None,
                    message: (*message).into(),
                })
                .collect(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn parked_log_results_only_settle_the_matching_request_kind_and_serial() {
        let mut logs = LogsState {
            pending: Some(5),
            discovering: true,
            ..Default::default()
        };
        logs.snapshot_received(5, Err("wrong kind".into()));
        assert!(!logs.capabilities_received(4, Err("stale".into())));
        assert_eq!(logs.pending, Some(5));
        assert!(logs.error.is_empty());
        assert!(logs.capabilities_received(
            5,
            Ok(LogCapabilities {
                sources: vec![LogSource::Journal],
                warnings: vec![],
            })
        ));
        assert!(logs.pending.is_none());
        logs.pending = Some(6);
        assert!(!logs.capabilities_received(6, Err("wrong kind".into())));
        logs.snapshot_received(5, Err("stale".into()));
        assert_eq!(logs.pending, Some(6));
        logs.snapshot_received(6, Ok(snapshot(&[("unit", "parked")])));
        assert!(logs.pending.is_none());
        assert_eq!(logs.reply, 6);
        assert_eq!(logs.snapshot.unwrap().entries[0].message, "parked");
    }

    #[test]
    fn journal_colors_stay_within_their_entry() {
        let logs = snapshot(&[
            ("a.service", "\x1b[31mred"),
            ("b.service", "plain\n\x1b[1mbold"),
        ]);
        let spans = log_spans(&logs, "");
        let parts: Vec<_> = spans
            .iter()
            .map(|s| (s.text.as_str(), s.class.as_str()))
            .collect();
        assert_eq!(
            parts,
            [
                ("a.service  ", ""),
                ("red\n", "ansi ansi-fg-1"),
                ("b.service  plain\n", ""),
                ("bold", "ansi ansi-bold"),
            ]
        );
    }

    #[test]
    fn the_filter_matches_the_text_as_shown() {
        let logs = snapshot(&[
            ("a.service", "\x1b[1mERR\x1b[0mOR disk"),
            ("b.service", "fine"),
        ]);
        let text = |filter| -> String {
            log_spans(&logs, filter)
                .into_iter()
                .map(|s| s.text)
                .collect()
        };
        assert_eq!(text("error"), "a.service  ERROR disk");
        assert_eq!(text("B.SERVICE"), "b.service  fine");
        assert_eq!(text("[1m"), i18n::translate("没有匹配此筛选的记录。"));
        assert_eq!(text(""), "a.service  ERROR disk\nb.service  fine");
    }
}
