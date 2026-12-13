use crate::{
    gib,
    hardware::Hardware,
    metrics::Process,
    percent, rate,
    sensors::{Reading, Sensors},
    theme,
};
use eframe::egui;
use std::process::Command;
use std::time::{Duration, Instant};

pub fn show_gpu(ui: &mut egui::Ui, data: &Hardware, processes: &[Process], reveal: bool) {
    theme::card_row(ui, 2, theme::card(14), |index, ui| {
        if index == 0 {
            gpu_card(ui, data, reveal);
        } else {
            show_gpu_processes(ui, data, processes);
        }
    });
}

pub fn show_sensor_source(
    ui: &mut egui::Ui,
    data: &Hardware,
    start_error: &mut Option<String>,
    start_pending: &mut Option<Instant>,
) {
    if matches!(&data.sensors, Sensors::Online(_)) {
        *start_error = None;
        *start_pending = None;
    } else if start_pending.is_some_and(|started| started.elapsed() >= Duration::from_secs(15)) {
        *start_pending = None;
        if matches!(&data.sensors, Sensors::Offline) {
            *start_error = Some("LocalSensors не ответил на 127.0.0.1:8085.".into());
        }
    }

    ui.horizontal_wrapped(|ui| match &data.sensors {
        Sensors::Offline if start_pending.is_some() => {
            ui.colored_label(theme::MUTED, "Подключение…");
        }
        Sensors::Offline => {
            ui.colored_label(theme::MUTED, "Источник не подключён");
            if ui.button("Запустить LocalSensors").clicked() {
                match start_local_sensors() {
                    Ok(()) => {
                        *start_pending = Some(Instant::now());
                        *start_error = None;
                    }
                    Err(error) => *start_error = Some(error),
                }
            }
        }
        Sensors::InvalidResponse => {
            ui.colored_label(theme::GPU, "Некорректный ответ источника");
        }
        Sensors::Online(_) => {
            ui.colored_label(theme::RAM, "Источник подключён");
        }
    });
    if let Some(error) = start_error {
        ui.colored_label(theme::DISK, error.as_str());
    }
}

pub(crate) type MetricReading<'a> = Option<(&'a Reading, f32)>;

pub(crate) fn readings(sensors: &Sensors) -> &[Reading] {
    match sensors {
        Sensors::Online(readings) => readings,
        _ => &[],
    }
}

pub(crate) fn effective_cpu_clock(readings: &[Reading]) -> MetricReading<'_> {
    let mut matches = readings.iter().filter(|reading| {
        reading.kind == "Частота"
            && matches!(reading.id.split('/').nth(1), Some("amdcpu" | "intelcpu"))
            && reading.name == "Cores (Average Effective)"
    });
    let reading = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let value = sensor_number(&reading.value, "MHz")?;
    (value > 0.0).then_some((reading, value))
}

pub(crate) fn sensor_number(value: &str, unit: &str) -> Option<f32> {
    let value = value.trim().strip_suffix(unit)?.trim().replace(',', ".");
    let number: f32 = value.parse().ok()?;
    (number.is_finite() && number >= 0.0).then_some(number)
}

pub(crate) fn gpu_extra_readings<'a>(data: &'a Hardware, gpu_name: &str) -> [MetricReading<'a>; 3] {
    if data
        .gpus
        .iter()
        .filter(|gpu| gpu.name.eq_ignore_ascii_case(gpu_name))
        .count()
        != 1
    {
        return [None; 3];
    }
    let selected = || {
        readings(&data.sensors).iter().filter(|reading| {
            reading.id.starts_with("/gpu-") && reading.device.eq_ignore_ascii_case(gpu_name)
        })
    };
    let Some(first) = selected().next() else {
        return [None; 3];
    };
    if selected().any(|reading| {
        !reading
            .id
            .split('/')
            .take(3)
            .eq(first.id.split('/').take(3))
    }) {
        return [None; 3];
    }
    let pick = |kind, names: &[&str]| {
        names.iter().find_map(|name| {
            selected().find_map(|reading| {
                if reading.kind != kind || reading.name != *name {
                    return None;
                }
                let value = if kind == "Температура" {
                    crate::sensors::temperature_celsius(&reading.value)?
                } else {
                    sensor_number(&reading.value, "MHz")?
                };
                Some((reading, value))
            })
        })
    };
    [
        pick("Частота", &["GPU Core"]),
        pick("Температура", &["GPU Memory Junction", "GPU Memory"]),
        pick("Температура", &["GPU Hot Spot"]),
    ]
}

pub(crate) fn show_sensor_value(
    ui: &mut egui::Ui,
    label: &str,
    unit: &str,
    reading: MetricReading<'_>,
) {
    if let Some((sensor, value)) = reading {
        ui.colored_label(theme::MUTED, format!("{label} {value:.0} {unit}"))
            .on_hover_text(format!("{} · {}", sensor.device, sensor.name));
    }
}

pub(crate) fn sensor_summary(readings: &[Reading]) -> [MetricReading<'_>; 4] {
    [
        best_reading(
            readings,
            |reading| {
                let category = reading.id.split('/').nth(1)?;
                if !matches!(category, "amdcpu" | "intelcpu") {
                    return None;
                }
                if reading.name.contains("Tctl/Tdie")
                    || reading.name.eq_ignore_ascii_case("CPU Package")
                {
                    Some(2)
                } else if !reading.name.contains("Distance to") {
                    Some(1)
                } else {
                    None
                }
            },
            true,
        ),
        best_reading(
            readings,
            |reading| {
                let category = reading.id.split('/').nth(1)?;
                if !category.starts_with("gpu-") {
                    return None;
                }
                match reading.name.as_str() {
                    "GPU Core" => Some(2),
                    "GPU Temperature" | "GPU" => Some(1),
                    _ => None,
                }
            },
            true,
        ),
        best_reading(
            readings,
            |reading| {
                if !reading.storage {
                    return None;
                }
                match reading.name.as_str() {
                    "Composite Temperature" | "Temperature" => Some(1),
                    _ => None,
                }
            },
            true,
        ),
        best_reading(
            readings,
            |reading| Some(u8::from(reading.name.to_ascii_lowercase().contains("cpu"))),
            false,
        ),
    ]
}

fn best_reading(
    readings: &[Reading],
    priority: impl Fn(&Reading) -> Option<u8>,
    temperature: bool,
) -> MetricReading<'_> {
    readings
        .iter()
        .filter_map(|reading| {
            let value = if temperature && reading.kind == "Температура" {
                crate::sensors::temperature_celsius(&reading.value)?
            } else if !temperature && reading.kind == "Вентилятор" {
                reading
                    .value
                    .split_whitespace()
                    .next()?
                    .replace(',', ".")
                    .parse::<f32>()
                    .ok()?
            } else {
                return None;
            };
            if !value.is_finite() || (!temperature && value < 0.0) {
                return None;
            }
            Some((priority(reading)?, reading, value))
        })
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.total_cmp(&b.2)))
        .map(|(_, reading, value)| (reading, value))
}

fn start_local_sensors() -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let parent = executable
        .parent()
        .ok_or("Не удалось определить каталог SysPulse")?;
    let mut candidates = vec![
        parent.join("LocalSensors.exe"),
        parent
            .join("SysPulse-LocalSensors")
            .join("LocalSensors.exe"),
        parent
            .join("target")
            .join("SysPulse-LocalSensors")
            .join("LocalSensors.exe"),
    ];
    if let Some(parent) = parent.parent() {
        candidates.push(
            parent
                .join("SysPulse-LocalSensors")
                .join("LocalSensors.exe"),
        );
        candidates.push(
            parent
                .join("tools")
                .join("LocalSensors")
                .join("bin")
                .join("Release")
                .join("net10.0")
                .join("win-x64")
                .join("LocalSensors.exe"),
        );
    }
    let path = candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .ok_or("LocalSensors.exe не найден рядом с SysPulse")?;
    Command::new(path)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Не удалось запустить LocalSensors: {error}"))
}

fn gpu_card(ui: &mut egui::Ui, data: &Hardware, reveal: bool) {
    egui::CollapsingHeader::new(egui::RichText::new("Графические процессоры").heading())
        .default_open(true)
        .open(reveal.then_some(true))
        .show(ui, |ui| {
            if data.gpus.is_empty() {
                ui.colored_label(theme::MUTED, "Нет данных");
            }
            for gpu in &data.gpus {
                ui.strong(&gpu.name);
                ui.label(format!(
                    "Самый загруженный движок  {}",
                    percent(gpu.utilization)
                ));
                theme::meter(ui, gpu.utilization, theme::CPU);
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(theme::MUTED, format!("Выделено  {}", memory(gpu.dedicated)));
                    ui.colored_label(
                        theme::MUTED,
                        format!("Общая память  {}", memory(gpu.shared)),
                    );
                });
                let [_, _, hot_spot] = gpu_extra_readings(data, &gpu.name);
                show_sensor_value(ui, "GPU Hot Spot", "°C", hot_spot);
            }
        });
}

fn show_gpu_processes(ui: &mut egui::Ui, data: &Hardware, processes: &[Process]) {
    ui.heading("Топ процессов GPU");
    let sort_id = ui.make_persistent_id("gpu-sort-by-memory");
    let mut by_memory = ui.data_mut(|data| data.get_temp::<bool>(sort_id).unwrap_or(false));
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(&mut by_memory, false, "По GPU");
        ui.selectable_value(&mut by_memory, true, "По видеопамяти");
    });
    ui.data_mut(|data| data.insert_temp(sort_id, by_memory));

    let mut rows: Vec<_> = data
        .gpu_processes
        .iter()
        .filter(|(_, usage)| {
            if by_memory {
                usage.dedicated.is_some_and(|size| size > 0)
            } else {
                usage.utilization.is_some_and(|load| load > 0.0)
            }
        })
        .collect();
    if rows.is_empty() {
        let has_data = data.gpu_processes.values().any(|usage| {
            if by_memory {
                usage.dedicated.is_some()
            } else {
                usage.utilization.is_some()
            }
        });
        ui.colored_label(
            theme::MUTED,
            if has_data {
                "Нет активных процессов"
            } else {
                "Нет данных счётчика Windows"
            },
        );
        return;
    }
    if by_memory {
        rows.sort_by_key(|(_, usage)| std::cmp::Reverse(usage.dedicated));
    } else {
        rows.sort_by(|(_, a), (_, b)| {
            b.utilization
                .unwrap_or_default()
                .total_cmp(&a.utilization.unwrap_or_default())
        });
    }
    let name_width = (ui.available_width() - 150.0).max(70.0);
    egui::Grid::new("gpu-processes")
        .striped(true)
        .show(ui, |ui| {
            for title in ["Процесс", "GPU", "Видеопамять"] {
                ui.colored_label(theme::MUTED, title);
            }
            ui.end_row();
            for (&pid, usage) in rows.into_iter().take(6) {
                let name = gpu_process_name(processes, pid);
                ui.add_sized([name_width, 0.0], egui::Label::new(&name).truncate())
                    .on_hover_text(format!("{name} · PID {pid}"));
                ui.monospace(percent(usage.utilization));
                ui.monospace(memory(usage.dedicated));
                ui.end_row();
            }
        });
}

pub(crate) fn gpu_process_name(processes: &[Process], pid: u32) -> String {
    processes
        .iter()
        .find(|process| process.pid.parse() == Ok(pid))
        .map_or_else(|| format!("PID {pid}"), |process| process.name.clone())
}

fn memory(bytes: Option<u64>) -> String {
    bytes.map_or_else(
        || "—".into(),
        |size| {
            if size < 1_073_741_824 {
                format!("{:.0} МиБ", size as f64 / 1_048_576.0)
            } else {
                gib(size)
            }
        },
    )
}

pub fn print_sample(data: &Hardware) {
    for gpu in &data.gpus {
        println!(
            "GPU {}: {}, dedicated {}, shared {}",
            gpu.name,
            percent(gpu.utilization),
            memory(gpu.dedicated),
            memory(gpu.shared)
        );
    }
    let active = data
        .gpu_processes
        .values()
        .filter(|usage| usage.utilization.is_some_and(|load| load > 0.0))
        .count();
    let memory_users = data
        .gpu_processes
        .values()
        .filter(|usage| usage.dedicated.is_some_and(|bytes| bytes > 0))
        .count();
    println!("GPU processes: {active} active, {memory_users} using dedicated memory");
    for disk in &data.disks {
        println!(
            "Disk {}: read {}, write {}",
            disk.name,
            rate(disk.read),
            rate(disk.write)
        );
    }
    match &data.sensors {
        Sensors::Offline => println!("Sensors: LibreHardwareMonitor unavailable"),
        Sensors::InvalidResponse => println!("Sensors: invalid LibreHardwareMonitor response"),
        Sensors::Online(readings) => {
            println!("Sensors: {} readings", readings.len());
            for reading in readings {
                println!("{} / {}: {}", reading.device, reading.name, reading.value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_details_keep_memory_temperature_separate_and_reject_ambiguous_names() {
        let sensor = |id: &str, name: &str, kind: &'static str, value: &str| Reading {
            id: id.into(),
            device: "GPU A".into(),
            name: name.into(),
            kind,
            value: value.into(),
            storage: false,
            storage_key: None,
        };
        let mut data = Hardware {
            gpus: vec![crate::hardware::Gpu {
                name: "GPU A".into(),
                ..Default::default()
            }],
            sensors: Sensors::Online(vec![
                sensor("/gpu-nvidia/0/clock/0", "GPU Core", "Частота", "2450 MHz"),
                sensor(
                    "/gpu-nvidia/0/temperature/0",
                    "GPU Core",
                    "Температура",
                    "43 °C",
                ),
                sensor(
                    "/gpu-nvidia/0/temperature/1",
                    "GPU Memory Junction",
                    "Температура",
                    "58 °C",
                ),
            ]),
            ..Default::default()
        };
        assert_eq!(
            gpu_extra_readings(&data, "GPU A").map(|reading| reading.map(|(_, value)| value)),
            [Some(2450.0), Some(58.0), None]
        );
        data.gpus.push(crate::hardware::Gpu {
            name: "GPU A".into(),
            ..Default::default()
        });
        assert!(
            gpu_extra_readings(&data, "GPU A")
                .iter()
                .all(Option::is_none)
        );
    }

    #[test]
    fn summary_keeps_live_device_metrics_and_prefers_cpu_fan() {
        let readings = [
            (
                "/amdcpu/0/temperature/0",
                "Температура",
                "Core (Tctl/Tdie)",
                "0 °C",
                false,
            ),
            (
                "/gpu-nvidia/0/temperature/0",
                "Температура",
                "GPU Core",
                "49,75 °C",
                false,
            ),
            (
                "/gpu-nvidia/0/temperature/2",
                "Температура",
                "GPU Memory Junction",
                "56 °C",
                false,
            ),
            (
                "/nvme/1/temperature/0",
                "Температура",
                "Composite Temperature",
                "41 °C",
                true,
            ),
            (
                "/nvme/1/temperature/11",
                "Критический температурный порог",
                "Critical Temperature",
                "94 °C",
                true,
            ),
            ("/lpc/0/fan/0", "Вентилятор", "CPU Fan", "870 RPM", false),
            (
                "/gpu-nvidia/0/fan/0",
                "Вентилятор",
                "GPU Fan",
                "1200 RPM",
                false,
            ),
        ]
        .map(|(id, kind, name, value, storage)| Reading {
            id: id.into(),
            kind,
            name: name.into(),
            value: value.into(),
            storage,
            storage_key: None,
            device: String::new(),
        });
        assert_eq!(
            sensor_summary(&readings).map(|reading| reading.map(|(_, value)| value)),
            [None, Some(49.75), Some(41.0), Some(870.0)]
        );
    }
}
