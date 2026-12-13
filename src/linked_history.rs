use crate::{MAX_HISTORY_POINTS, metrics::Sample, push_extrema, theme};
use eframe::egui;
use egui_plot::{Line, Plot, Points};
use std::collections::VecDeque;
use std::time::Instant;

type Series = (&'static str, egui::Color32, fn(&Sample) -> Option<f32>);

pub fn show(ui: &mut egui::Ui, history: &VecDeque<Sample>, now: Instant, minutes: f64) {
    let rows: [(&str, &str, &[Series]); 4] = [
        (
            "Загрузка",
            "%",
            &[
                ("CPU", theme::CPU, |sample| sample.cpu),
                ("GPU · макс. по движкам", theme::GPU, |sample| sample.gpu),
            ],
        ),
        (
            "Температура",
            "°C",
            &[(
                "Максимум по датчикам",
                theme::TEMP,
                |sample| sample.thermal.temperature,
            )],
        ),
        (
            "Мощность",
            "Вт",
            &[
                ("CPU Package", theme::CPU, |sample| sample.thermal.cpu_power),
                ("GPU Power", theme::GPU, |sample| sample.thermal.gpu_power),
            ],
        ),
        (
            "Обороты",
            "об/мин",
            &[(
                "Максимум по вентиляторам",
                theme::RAM,
                |sample| sample.thermal.fan,
            )],
        ),
    ];
    let axis_range = if minutes == 1.0 { 60.0 } else { minutes };
    for (index, (heading, unit, series)) in rows.into_iter().enumerate() {
        let mut lines = Vec::new();
        ui.horizontal_wrapped(|ui| {
            ui.strong(heading);
            for &(label, color, value) in series {
                let runs = segments(history, now, minutes, value);
                if runs.is_empty() {
                    ui.colored_label(theme::MUTED, format!("{label} · нет данных"));
                } else {
                    ui.colored_label(color, label);
                    lines.push((label, color, runs));
                }
            }
        });
        let mut plot = Plot::new(("linked-hardware-history", index))
            .height(125.0)
            .include_y(0.0)
            .y_axis_label(unit)
            .y_axis_min_width(64.0)
            .show_axes([index == rows.len() - 1, true])
            .allow_drag(false)
            .allow_zoom(false)
            .allow_scroll(false)
            .allow_double_click_reset(false)
            .link_cursor(egui::Id::new("linked-hardware-cursor"), [true, false]);
        if index == 0 {
            plot = plot.include_y(100.0);
        }
        if index == rows.len() - 1 {
            plot = plot.x_axis_label(if minutes == 1.0 {
                "Секунды до текущего момента"
            } else {
                "Минуты до текущего момента"
            });
        }
        plot.show(ui, |plot_ui| {
            plot_ui.set_plot_bounds_x(-axis_range..=0.0);
            for (name, color, runs) in lines {
                for points in runs {
                    if points.len() == 1 {
                        plot_ui.points(Points::new(name, points).color(color).radius(2.5_f32));
                    } else {
                        plot_ui.line(Line::new(name, points).color(color).width(2.0_f32));
                    }
                }
            }
        });
    }
}

fn segments(
    history: &VecDeque<Sample>,
    now: Instant,
    minutes: f64,
    value: fn(&Sample) -> Option<f32>,
) -> Vec<Vec<[f64; 2]>> {
    let max_age = minutes * 60.0;
    let visible_count = history
        .iter()
        .rev()
        .take_while(|sample| now.saturating_duration_since(sample.time).as_secs_f64() <= max_age)
        .count();
    let bucket_size = visible_count.div_ceil(MAX_HISTORY_POINTS / 2).max(1);
    let mut runs = Vec::new();
    let mut run = Vec::new();
    let mut minimum = None;
    let mut maximum = None;
    let mut bucket_count = 0;
    let mut previous_age: Option<f64> = None;
    for sample in history.iter().skip(history.len() - visible_count) {
        let age = now.saturating_duration_since(sample.time).as_secs_f64();
        let reading = value(sample).filter(|number| number.is_finite());
        if reading.is_none() || previous_age.is_some_and(|previous| previous - age > 5.0) {
            push_extrema(&mut run, minimum.take(), maximum.take());
            if !run.is_empty() {
                runs.push(std::mem::take(&mut run));
            }
            bucket_count = 0;
        }
        let Some(reading) = reading else {
            previous_age = None;
            continue;
        };
        previous_age = Some(age);
        let point = [
            if minutes == 1.0 { -age } else { -age / 60.0 },
            f64::from(reading),
        ];
        if minimum.is_none_or(|current: [f64; 2]| point[1] < current[1]) {
            minimum = Some(point);
        }
        if maximum.is_none_or(|current: [f64; 2]| point[1] > current[1]) {
            maximum = Some(point);
        }
        bucket_count += 1;
        if bucket_count == bucket_size {
            push_extrema(&mut run, minimum.take(), maximum.take());
            bucket_count = 0;
        }
    }
    push_extrema(&mut run, minimum, maximum);
    if !run.is_empty() {
        runs.push(run);
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn never_connects_points_across_missing_samples_or_sleep() {
        let now = Instant::now();
        let history = [
            (30, Some(41.0)),
            (29, None),
            (28, Some(45.0)),
            (3, Some(48.0)),
            (2, Some(49.0)),
        ]
        .into_iter()
        .map(|(age, temperature)| Sample {
            time: now - Duration::from_secs(age),
            timestamp_ms: 0,
            cpu: None,
            memory: None,
            gpu: None,
            thermal: crate::metrics::ThermalSample {
                temperature,
                ..Default::default()
            },
        })
        .collect();
        let runs = segments(&history, now, 1.0, |sample| sample.thermal.temperature);
        assert_eq!(
            runs,
            [
                vec![[-30.0, 41.0]],
                vec![[-28.0, 45.0]],
                vec![[-3.0, 48.0], [-2.0, 49.0]],
            ]
        );
    }
}
