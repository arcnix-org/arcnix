use std::fmt::Write;

use serde_json::Value;

use super::*;

#[derive(Clone, PartialEq)]
pub(super) struct Chart {
    pub key: String,
    pub title: String,
    legend: Vec<(String, String)>,
    pub url: String,
    pub ticks: Vec<String>,
    pub age: String,
    pub latest: String,
    pub message: String,
    history: std::rc::Rc<History>,
}

#[derive(PartialEq)]
struct History {
    start: f64,
    end: f64,
    seconds: String,
    missing: String,
    receive: String,
    transmit: String,
    points: Vec<(f64, Option<f64>, Option<f64>)>,
}

fn formatted(key: &str, value: f64) -> String {
    match key {
        "network" => format!("{}/s", formatting::bytes(value.round() as u64)),
        "dedicated" | "shared" => formatting::bytes(value.round() as u64),
        _ => format!("{}%", (value * 10.).round() / 10.),
    }
}

impl Chart {
    fn navigate(&self, position: Option<f64>, key: &str) -> Option<f64> {
        let h = &self.history;
        let span = h.end - h.start;
        if span <= 0. || h.points.is_empty() || key == "Escape" {
            return None;
        }
        let last = h.points.len() - 1;
        let current = position
            .and_then(|p| self.inspect(p))
            .and_then(|(x, _)| {
                h.points
                    .iter()
                    .position(|sample| (sample.0 - h.start) / span == x)
            })
            .unwrap_or(last);
        let index = match key {
            "Home" => 0,
            "End" => last,
            "ArrowLeft" => current.saturating_sub(1),
            "ArrowRight" => (current + 1).min(last),
            _ => return position,
        };
        Some((h.points[index].0 - h.start) / span)
    }

    fn inspect(&self, fraction: f64) -> Option<(f64, String)> {
        let h = &self.history;
        let span = h.end - h.start;
        if span <= 0. || !fraction.is_finite() {
            return None;
        }
        let time = h.start + fraction.clamp(0., 1.) * span;
        let &(at, first, second) = h
            .points
            .iter()
            .min_by(|a, b| (a.0 - time).abs().total_cmp(&(b.0 - time).abs()))?;
        let age = (h.end - at).max(0.);
        let time = if age < 0.01 {
            self.latest.clone()
        } else {
            format!("−{} {}", (age * 10.).round() / 10., h.seconds)
        };
        let value = |v: Option<f64>| {
            v.map(|n| formatted(&self.key, n))
                .unwrap_or_else(|| h.missing.clone())
        };
        let readout = if self.key == "network" {
            format!(
                "{time} · {}: {} · {}: {}",
                h.receive,
                value(first),
                h.transmit,
                value(second)
            )
        } else {
            format!("{time} · {}: {}", self.title, value(first))
        };
        Some((((at - h.start) / span).clamp(0., 1.), readout))
    }
}

// Use the same normalized Kartis paths as resource-trends.js. Only numbers,
// generated path commands and theme colors are included in the image.
pub(super) fn render(data: &Value, publish: &ChartSource, accent: &str, line: &str) -> Vec<Chart> {
    let mut charts = Vec::new();
    let Some(plots) = data["plots"].as_object() else {
        return charts;
    };
    let last = data["points"].as_array().and_then(|p| p.last());
    for (key, plot) in plots {
        let Some(marks) = plot["marks"].as_array() else {
            continue;
        };
        let title = data["labels"][key]
            .as_str()
            .or_else(|| data["gpuLabels"][key].as_str())
            .unwrap_or(key);
        let format_value = |value| formatted(key, value);
        let amount = |k: &str| {
            last.and_then(|p| p[k].as_f64())
                .map(format_value)
                .unwrap_or_else(|| data["labels"]["missing"].as_str().unwrap_or("—").into())
        };
        let legend = if key == "network" {
            ["receive", "transmit"]
                .map(|series| {
                    let label = data["labels"][series].as_str().unwrap_or_default();
                    (series.to_owned(), format!("{label} {}", amount(series)))
                })
                .to_vec()
        } else {
            vec![(key.clone(), amount(key))]
        };
        let span = data["domain"][1].as_f64().unwrap_or_default()
            - data["domain"][0].as_f64().unwrap_or_default();
        let (duration, unit) = if span >= 60. {
            (span / 60., "minutes")
        } else {
            (span, "seconds")
        };
        let age = format!(
            "−{} {}",
            (duration * 10.).round() / 10.,
            data["labels"][unit].as_str().unwrap_or_default()
        );
        let latest = data["labels"]["latest"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let message = if marks.is_empty() {
            data["labels"]["empty"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        } else {
            String::new()
        };
        let mut ticks = Vec::new();
        let maximum = plot["maximum"].as_f64().filter(|v| *v > 0.).unwrap_or(1.);
        let mut svg = String::from(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="196" height="196" viewBox="0 0 196 196" preserveAspectRatio="none">"#,
        );
        for tick in plot["ticks"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .filter_map(Value::as_f64)
        {
            ticks.push(format_value(tick));
            let y = 166. - 154. * tick / maximum;
            write!(
                svg,
                r#"<path d="M0 {y}H196" stroke="{line}" stroke-dasharray="2 4"/>"#
            )
            .unwrap();
        }
        for mark in marks {
            let color = if mark["series"] == "transmit" {
                "#dda44c"
            } else {
                accent
            };
            let path = mark["d"].as_str().unwrap_or("");
            match mark["kind"].as_str(){
                Some("dot") => {
                    let x=196.*mark["x"].as_f64().unwrap_or_default();
                    let y=12.+154.*mark["y"].as_f64().unwrap_or_default();
                    write!(svg,r#"<circle cx="{x}" cy="{y}" r="3" fill="{color}"/>"#).unwrap();
                }
                Some("area")=>write!(svg,r#"<path transform="translate(0 12) scale(196 154)" d="{path}" fill="{color}" fill-opacity=".12"/>"#).unwrap(),
                Some("line")=>write!(svg,r#"<path transform="translate(0 12) scale(196 154)" d="{path}" fill="none" stroke="{color}" stroke-width=".013"/>"#).unwrap(),
                _=>{}
            }
        }
        svg.push_str("</svg>");
        charts.push(Chart {
            key: key.clone(),
            title: title.into(),
            legend,
            ticks,
            age,
            latest,
            message,
            url: publish(svg.into_bytes()),
            history: std::rc::Rc::new(History {
                start: data["domain"][0].as_f64().unwrap_or_default(),
                end: data["domain"][1].as_f64().unwrap_or_default(),
                seconds: data["labels"]["seconds"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
                missing: data["labels"]["missing"].as_str().unwrap_or("—").into(),
                receive: data["labels"]["receive"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
                transmit: data["labels"]["transmit"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
                points: data["points"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| {
                        let at = p["at"].as_f64()?;
                        let (first, second) = if key == "network" {
                            (p["receive"].as_f64(), p["transmit"].as_f64())
                        } else {
                            (p[key].as_f64(), None)
                        };
                        Some((at, first, second))
                    })
                    .collect(),
            }),
        });
    }
    charts
}

pub(super) fn view(chart: Cage<Chart>, state: Cage<State>) -> impl Widget {
    col()
        .class(chart.map(|v| format!("resource-trend-chart resource-trend-{}", v.key)))
        .fill((
            text()
                .class("resource-trend-title")
                .content(chart.map(|v| v.title.clone())),
            row().class("resource-trend-legend").fill(
                each(chart.map(|v| v.legend.clone()))
                    .key(|(key, _)| key.clone())
                    .children(move |entry| {
                        let series = entry.value;
                        row()
                            .class(
                                series.map(|(key, _)| format!("resource-trend-legend-entry {key}")),
                            )
                            .fill((
                                when(chart.map(|v| v.legend.len() > 1), || {
                                    glory::ui::view().class("resource-trend-swatch")
                                }),
                                text().content(series.map(|(_, label)| label.clone())),
                            ))
                    }),
            ),
            row().class("resource-trend-plot").fill((
                col().class("resource-trend-ticks").fill(
                    each(
                        chart.map(|v| v.ticks.clone().into_iter().enumerate().collect::<Vec<_>>()),
                    )
                    .key(|(index, _)| *index)
                    .children(|tick| text().content(tick.value.map(|v| v.1.clone()))),
                ),
                widget(move |scope| {
                    use glory::render::{EventKind, PlotPointerPhase};
                    use glory::style::{Length, Style};
                    let position = scope.cage(None::<f64>);
                    let node = scope.cage(None);
                    let active = scope.cage(false);
                    let inspection = scope
                        .bond(move || position.get().and_then(|x| chart.with(|v| v.inspect(x))));
                    col()
                        .class("resource-trend-series")
                        .node_ref(node)
                        .focus(glory::render::FocusMode::TabStop)
                        .name(chart.map(|c| c.title.clone()))
                        .on(EventKind::FocusChanged, move |event| {
                            let Event::FocusChanged(value) = event else {
                                return;
                            };
                            let Some(id) = node.get() else {
                                return;
                            };
                            active.revise(|v| *v = value);
                            position.revise(|v| *v = value.then_some(1.));
                            state.revise(|s| {
                                if value {
                                    s.chart_key = Some((
                                        id,
                                        Rc::new(move |key| {
                                            let next =
                                                chart.with(|c| c.navigate(position.get(), key));
                                            position.revise(|v| *v = next);
                                        }),
                                    ));
                                } else if s.chart_key.as_ref().is_some_and(|(n, _)| *n == id) {
                                    s.chart_key = None;
                                }
                            });
                        })
                        .on(EventKind::PlotPointer, move |event| {
                            if let Event::PlotPointer { pointer, .. } = event {
                                let fraction = match pointer.phase {
                                    PlotPointerPhase::Leave if active.get() => return,
                                    PlotPointerPhase::Leave | PlotPointerPhase::Cancel => None,
                                    _ => Some(pointer.x / pointer.viewport.width),
                                };
                                position.revise(|v| *v = fraction);
                            }
                        })
                        .fill((
                            glory::ui::image()
                                .class("resource-trend-image")
                                .source(chart.map(|v| v.url.clone()))
                                .alt(""),
                            text()
                                .class("resource-trend-empty")
                                .content(chart.map(|v| v.message.clone())),
                            row().class("resource-trend-times").fill((
                                text().content(chart.map(|v| v.age.clone())),
                                text().content(chart.map(|v| v.latest.clone())),
                            )),
                            widget(move |scope| {
                                let visible = scope.bond(move || inspection.with(Option::is_some));
                                let x = move || inspection.with(|v| v.as_ref().map_or(0., |v| v.0));
                                let guide = scope
                                    .bond(move || Style::new().left(Length::Percent(x() * 100.)));
                                let side = scope.bond(move || {
                                    if x() < 0.5 {
                                        "resource-trend-tooltip inspect-right"
                                    } else {
                                        "resource-trend-tooltip inspect-left"
                                    }
                                    .to_owned()
                                });
                                let label = scope.bond(move || {
                                    inspection.with(|v| {
                                        v.as_ref().map(|v| v.1.clone()).unwrap_or_default()
                                    })
                                });
                                when(visible, move || {
                                    fragment((
                                        glory::ui::view()
                                            .class("resource-trend-guide")
                                            .style(guide),
                                        text().class(side).content(label),
                                    ))
                                })
                                .show_in(scope)
                            }),
                        ))
                        .show_in(scope)
                }),
            )),
        ))
}

#[test]
fn inspection_uses_sample_times_and_keeps_gaps_missing() {
    let data = serde_json::json!({
        "domain":[10,20],"plots":{"cpu":{"marks":[]}},
        "labels":{"cpu":"CPU","seconds":"s","latest":"Latest","missing":"Missing"},
        "points":[{"at":10,"cpu":9},{"at":11},{"at":20,"cpu":32.15}]
    });
    let source: ChartSource = std::rc::Rc::new(|_| String::new());
    let chart = render(&data, &source, "red", "gray").pop().unwrap();
    assert_eq!(
        chart.inspect(0.35),
        Some((0.1, "−9 s · CPU: Missing".into()))
    );
    assert_eq!(chart.inspect(0.7), Some((1., "Latest · CPU: 32.2%".into())));
    assert_eq!(chart.inspect(-1.).unwrap().0, 0.);
    assert!(chart.inspect(f64::NAN).is_none());
    assert_eq!(chart.navigate(None, "ArrowLeft"), Some(0.1));
    assert_eq!(chart.navigate(Some(0.1), "ArrowRight"), Some(1.));
    assert_eq!(chart.navigate(Some(0.1), "Home"), Some(0.));
    assert_eq!(chart.navigate(Some(0.1), "Escape"), None);
}
