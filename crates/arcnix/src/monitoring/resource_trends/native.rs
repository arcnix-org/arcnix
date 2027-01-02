//! Apace paths use monotonic session time and preserve gaps between samples.
use arcnix_core::observability::metric_history::Point;
use glory::render::{
    GraphicFit, GraphicPoint, GraphicProps, GraphicStroke, MAX_GRAPHIC_COMMANDS, PathCommand,
    StrokeCap,
};
use glory::style::Color;
use monitor_ui::Section;

use super::*;

#[derive(Clone, PartialEq)]
struct Trace {
    name: String,
    value: String,
    paths: Vec<GraphicProps>,
}

fn paths(values: &[(f64, Option<f64>, bool)], maximum: f64) -> Vec<GraphicProps> {
    let end = values.last().map_or(0., |v| v.0);
    let span = (end - values.first().map_or(0., |v| v.0)).max(1.);
    let mut paths = Vec::new();
    let mut commands = Vec::new();
    let mut previous = None;
    for &(at, value, gap) in values {
        let Some(value) = value.filter(|n| n.is_finite()) else {
            previous = None;
            continue;
        };
        let x = 2. + 596. * (1. - (end - at) / span);
        let y = 97. - 94. * (value / maximum).clamp(0., 1.);
        let point = GraphicPoint::new(x, y);
        if gap {
            previous = None;
        }
        if commands.len() + 2 > MAX_GRAPHIC_COMMANDS {
            paths.push(stroke(std::mem::take(&mut commands)));
            if let Some(last) = previous {
                commands.push(PathCommand::Move(last));
            }
        }
        if previous.is_none() {
            // Keep an isolated sample visible without joining across a pause.
            commands.push(PathCommand::Move(GraphicPoint::new(x - 1., y)));
        }
        commands.push(PathCommand::Line(point));
        previous = Some(point);
    }
    if !commands.is_empty() {
        paths.push(stroke(commands));
    }
    paths
}

fn stroke(commands: Vec<PathCommand>) -> GraphicProps {
    GraphicProps {
        width: 600.,
        height: 100.,
        fit: GraphicFit::Stretch,
        commands,
        stroke: Some(GraphicStroke {
            color: Color(22, 162, 160, 255),
            width: 2.5,
            cap: StrokeCap::Round,
        }),
        ..Default::default()
    }
}

fn traces(s: &State, section: Section) -> Vec<Trace> {
    let m = &s.metrics;
    let range = match m.window {
        60 | 900 => m.window,
        _ => 300,
    };
    let samples = m.history.window(range);
    let mut traces = Vec::new();
    let mut add = |name: String, percentage: bool, read: &dyn Fn(&Point) -> Option<f64>| {
        let values = samples
            .iter()
            .map(|p| (p.at, read(p), p.break_before))
            .collect::<Vec<_>>();
        let maximum = if percentage {
            100.
        } else {
            values.iter().filter_map(|p| p.1).fold(1., f64::max)
        };
        let value = values.last().and_then(|p| p.1).map_or_else(
            || "—".to_owned(),
            |v| {
                if percentage {
                    format!("{v:.1}%")
                } else if section == Section::Network {
                    monitor_ui::rate(Some(v))
                } else {
                    size(v as u64)
                }
            },
        );
        traces.push(Trace {
            name,
            value,
            paths: paths(&values, maximum),
        });
    };
    match section {
        Section::Cpu
            if m.logical_view && m.usage.as_ref().is_some_and(|u| !u.processors.is_empty()) =>
        {
            for &id in m.usage.iter().flat_map(|u| u.processors.keys()) {
                add(format!("CPU {id}"), true, &|p| {
                    p.processors.get(&id).copied().flatten()
                });
            }
        }
        Section::Cpu => add("CPU".into(), true, &|p| p.cpu),
        Section::Memory => add("Memory usage".into(), true, &|p| p.memory),
        Section::Network => {
            add("Receive".into(), false, &|p| p.receive);
            add("Transmit".into(), false, &|p| p.transmit);
        }
        Section::Gpu => {
            if let Some(gpu) = monitor_ui::selected_gpu(s) {
                for (key, title) in GPU_CHARTS {
                    if gpu.value(key).is_some() && !(key == "utilization" && gpu.graphics.is_some())
                    {
                        add(title.into(), !matches!(key, "shared" | "dedicated"), &|p| {
                            p.gpus.iter().find(|g| g.id == gpu.id)?.value(key)
                        });
                    }
                }
            }
        }
        _ => {}
    }
    traces
}

pub(super) fn charts(state: Cage<State>, section: Section) -> impl Widget {
    let data = state.map(move |s| traces(s, section)).with_partial_eq();
    col().class("traces").fill(
        each(data)
            .key(|series| series.name.clone())
            .children(|item| {
                let trace = item.value;
                col().class("trace").fill((
                    row().class("toolbar").fill((
                        text().class("title").content(i18n::bind(trace.get().name)),
                        text().content(trace.map(|t| t.value.clone())),
                    )),
                    view().class("trace-plot").fill(
                        each(
                            trace.map(|t| t.paths.iter().cloned().enumerate().collect::<Vec<_>>()),
                        )
                        .key(|path| path.0)
                        .children(|path| {
                            glory::ui::graphic()
                                .class("trace-path")
                                .drawing(path.value.map(|p| p.1.clone()))
                        }),
                    ),
                ))
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sample_gaps_and_path_limits_survive_long_sessions() {
        let mut values = (0..1024)
            .map(|n| (n as f64, Some(50.), false))
            .collect::<Vec<_>>();
        values[1].1 = None;
        values[4].2 = true;
        let plots = paths(&values, 100.);
        assert!(plots.len() > 1);
        assert!(plots.iter().all(|plot| plot.validate().is_ok()));
        assert!(matches!(plots[0].commands[2], PathCommand::Move(_)));
        assert!(matches!(plots[0].commands[5], PathCommand::Move(_)));
        assert!(paths(&[], 100.).is_empty());
    }
}
