use std::fmt::Write;

use serde_json::Value;

use super::*;

#[derive(Clone, PartialEq)]
pub(super) struct Chart {
    pub key: String,
    pub title: String,
    pub value: String,
    pub url: String,
    pub ticks: Vec<String>,
    pub age: String,
    pub latest: String,
    pub message: String,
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
        let format_value = |value: f64| match key.as_str() {
            "network" => format!("{}/s", formatting::bytes(value.round() as u64)),
            "dedicated" | "shared" => formatting::bytes(value.round() as u64),
            _ => format!("{}%", (value * 10.).round() / 10.),
        };
        let amount = |k: &str| {
            last.and_then(|p| p[k].as_f64())
                .map(format_value)
                .unwrap_or_else(|| data["labels"]["missing"].as_str().unwrap_or("—").into())
        };
        let value = if key == "network" {
            format!(
                "{} {}   {} {}",
                data["labels"]["receive"].as_str().unwrap_or_default(),
                amount("receive"),
                data["labels"]["transmit"].as_str().unwrap_or_default(),
                amount("transmit")
            )
        } else {
            amount(key)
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
            value,
            ticks,
            age,
            latest,
            message,
            url: publish(svg.into_bytes()),
        });
    }
    charts
}

pub(super) fn view(chart: Cage<Chart>) -> impl Widget {
    col()
        .class(chart.map(|v| format!("resource-trend-chart resource-trend-{}", v.key)))
        .fill((
            text()
                .class("resource-trend-title")
                .content(chart.map(|v| v.title.clone())),
            text()
                .class("resource-trend-legend")
                .content(chart.map(|v| v.value.clone())),
            row().class("resource-trend-plot").fill((
                col().class("resource-trend-ticks").fill(
                    each(
                        chart.map(|v| v.ticks.clone().into_iter().enumerate().collect::<Vec<_>>()),
                    )
                    .key(|(index, _)| *index)
                    .children(|tick| text().content(tick.value.map(|v| v.1.clone()))),
                ),
                col().class("resource-trend-series").fill((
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
                )),
            )),
        ))
}
