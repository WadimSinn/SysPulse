#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
mod alerts;
#[cfg(windows)]
mod game_mode;
#[cfg(windows)]
mod hardware;
#[cfg(windows)]
mod hardware_ui;
#[cfg(windows)]
mod instance;
mod linked_history;
mod metrics;
#[cfg(windows)]
mod sensors;
#[cfg(windows)]
mod settings;
#[cfg(windows)]
mod smart_history;
#[cfg(windows)]
mod startup;
#[cfg(windows)]
mod storage_health;
mod theme;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod widget;

use eframe::egui;
use egui_plot::{Line, Plot};
use metrics::{HISTORY_SECONDS, Monitor, Process, SAMPLE_INTERVAL};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args_os().any(|arg| arg == "--sample") {
        let mut monitor = Monitor::new();
        #[cfg(windows)]
        let mut hardware = hardware::Collector::new();
        std::thread::sleep(SAMPLE_INTERVAL);
        monitor.refresh();
        #[cfg(windows)]
        monitor.set_hardware(hardware.collect());
        let data = &monitor.snapshot;
        println!(
            "CPU: {}; logical processors: {}; RAM: {} / {}; volumes: {}; adapters: {}",
            percent(data.cpu),
            data.logical_cpus,
            gib(data.used_memory()),
            gib(data.total_memory),
            data.volumes.len(),
            data.networks.len()
        );
        for volume in &data.volumes {
            println!(
                "{}: {} / {} free",
                volume.mount,
                gib(volume.free),
                gib(volume.total)
            );
        }
        for network in &data.networks {
            println!(
                "{}: RX {}, TX {}",
                network.name,
                rate(network.received),
                rate(network.transmitted)
            );
        }
        #[cfg(windows)]
        hardware_ui::print_sample(&data.hardware);
        return Ok(());
    }

    if std::env::args_os().any(|arg| arg == "--test-notification") {
        #[cfg(windows)]
        return match alerts::send_test_notification() {
            Ok(()) => {
                println!("Windows accepted the SysPulse test notification.");
                Ok(())
            }
            Err(error) => {
                let error = std::io::Error::other(error);
                instance::show_error(&error);
                Err(Box::new(error))
            }
        };
        #[cfg(not(windows))]
        return Err(std::io::Error::other("Windows notifications require Windows").into());
    }

    #[cfg(windows)]
    let _instance = match instance::SingleInstance::acquire() {
        Ok(Some(instance)) => instance,
        Ok(None) => return Ok(()),
        Err(error) => {
            instance::show_error(&error);
            return Err(Box::new(error));
        }
    };

    eframe::run_native(
        "SysPulse",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_icon(theme::pulse_icon())
                .with_inner_size([1100.0, 840.0])
                .with_min_inner_size([500.0, 390.0]),
            ..Default::default()
        },
        Box::new(|cc| {
            theme::apply(&cc.egui_ctx);
            let monitor = Arc::new(Mutex::new(Monitor::new()));
            #[cfg(windows)]
            let (settings, settings_error) = settings::Settings::load();
            #[cfg(windows)]
            let settings = Arc::new(Mutex::new(settings));
            #[cfg(windows)]
            let alerts = Arc::new(Mutex::new(alerts::AlertManager::default()));
            #[cfg(windows)]
            let mut storage_health = storage_health::StorageHealth::default();
            #[cfg(windows)]
            storage_health.refresh();
            let (stop, stopped) = mpsc::channel();
            let source = Arc::clone(&monitor);
            #[cfg(windows)]
            let worker_settings = Arc::clone(&settings);
            #[cfg(windows)]
            let worker_alerts = Arc::clone(&alerts);
            #[cfg(windows)]
            let worker_storage_warnings = storage_health.alert_warnings();
            std::thread::Builder::new()
                .name("metrics".into())
                .spawn(move || {
                    #[cfg(windows)]
                    let mut hardware = hardware::Collector::new();
                    while let Err(mpsc::RecvTimeoutError::Timeout) =
                        stopped.recv_timeout(SAMPLE_INTERVAL)
                    {
                        #[cfg(windows)]
                        let hardware_data = hardware.collect();
                        let mut monitor = source.lock().unwrap();
                        monitor.refresh();
                        #[cfg(windows)]
                        monitor.set_hardware(hardware_data);
                        monitor.persist_history();
                        #[cfg(windows)]
                        let (metrics, volumes) = (
                            alerts::ResourceMetrics {
                                cpu: monitor.snapshot.cpu,
                                ram: monitor.snapshot.memory_percent(),
                                gpu: monitor
                                    .snapshot
                                    .hardware
                                    .gpus
                                    .iter()
                                    .filter_map(|gpu| gpu.utilization)
                                    .reduce(f32::max),
                                temperatures: sensors::temperatures(
                                    &monitor.snapshot.hardware.sensors,
                                )
                                .map(|(reading, celsius)| {
                                    let id = if reading.id.is_empty() {
                                        format!("{} · {}", reading.device, reading.name)
                                    } else {
                                        reading.id.clone()
                                    };
                                    (
                                        id,
                                        alerts::Temperature {
                                            device: reading.device.clone(),
                                            sensor: reading.name.clone(),
                                            celsius,
                                        },
                                    )
                                })
                                .collect(),
                            },
                            monitor.snapshot.volumes.clone(),
                        );
                        drop(monitor);
                        #[cfg(windows)]
                        {
                            let settings = worker_settings.lock().unwrap().clone();
                            let storage_warnings = worker_storage_warnings.lock().unwrap().clone();
                            worker_alerts.lock().unwrap().update(
                                metrics,
                                &volumes,
                                &storage_warnings,
                                &settings,
                                Instant::now(),
                            );
                        }
                    }
                })?;
            #[cfg(windows)]
            let tray_result = {
                widget::Destination::register_panel(cc);
                tray::Tray::new(cc)
            };
            #[cfg(windows)]
            let tray_error = tray_result.as_ref().err().map(ToString::to_string);
            #[cfg(windows)]
            let tray = tray_result.ok();
            #[cfg(windows)]
            let start_in_tray = tray.is_some() && std::env::args_os().any(|arg| arg == "--tray");
            Ok(Box::new(Dashboard {
                monitor,
                _stop: stop,
                #[cfg(windows)]
                tray,
                #[cfg(windows)]
                panel_hidden: false,
                #[cfg(windows)]
                startup_frames: if start_in_tray { 2 } else { 0 },
                #[cfg(windows)]
                startup_enabled: startup::enabled().map_err(|error| error.to_string()),
                #[cfg(windows)]
                widget: widget::Widget::default(),
                #[cfg(windows)]
                storage_health,
                #[cfg(windows)]
                game_mode: game_mode::GameMode::default(),
                #[cfg(windows)]
                alerts: Arc::clone(&alerts),
                #[cfg(windows)]
                sensor_start_error: None,
                #[cfg(windows)]
                sensor_start_pending: None,
                #[cfg(windows)]
                widget_panel: None,
                #[cfg(windows)]
                dashboard_jump: None,
                #[cfg(windows)]
                settings: Arc::clone(&settings),
                #[cfg(windows)]
                settings_error,
                #[cfg(windows)]
                settings_open: false,
                #[cfg(windows)]
                tray_error,
                #[cfg(windows)]
                settings_dirty: None,
                process_sort: ProcessSort::Cpu,
                process_filter: String::new(),
                history_minutes: 1.0,
                history_metric: HistoryMetric::Cpu,
                history_export_status: None,
            }))
        }),
    )?;
    Ok(())
}

struct Dashboard {
    monitor: Arc<Mutex<Monitor>>,
    _stop: mpsc::Sender<()>,
    #[cfg(windows)]
    tray: Option<tray::Tray>,
    #[cfg(windows)]
    panel_hidden: bool,
    #[cfg(windows)]
    startup_frames: u8,
    #[cfg(windows)]
    startup_enabled: Result<bool, String>,
    #[cfg(windows)]
    widget: widget::Widget,
    #[cfg(windows)]
    storage_health: storage_health::StorageHealth,
    #[cfg(windows)]
    game_mode: game_mode::GameMode,
    #[cfg(windows)]
    alerts: Arc<Mutex<alerts::AlertManager>>,
    #[cfg(windows)]
    sensor_start_error: Option<String>,
    #[cfg(windows)]
    sensor_start_pending: Option<Instant>,
    #[cfg(windows)]
    widget_panel: Option<settings::Panel>,
    #[cfg(windows)]
    dashboard_jump: Option<settings::Panel>,
    #[cfg(windows)]
    settings: Arc<Mutex<settings::Settings>>,
    #[cfg(windows)]
    settings_error: Option<String>,
    #[cfg(windows)]
    settings_open: bool,
    #[cfg(windows)]
    tray_error: Option<String>,
    #[cfg(windows)]
    settings_dirty: Option<Instant>,
    process_sort: ProcessSort,
    process_filter: String,
    history_minutes: f64,
    history_metric: HistoryMetric,
    history_export_status: Option<String>,
}

impl eframe::App for Dashboard {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        #[cfg(windows)]
        self.widget.sync_closed();
        #[cfg(windows)]
        if let Some(tray) = &self.tray {
            if self.startup_frames > 0 {
                self.startup_frames -= 1;
                if self.startup_frames == 0 {
                    self.panel_hidden = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    tray.hide_panel();
                } else {
                    // eframe shows the root window after its first render.
                    ctx.request_repaint();
                    return;
                }
            }
            if ctx.input(|input| input.viewport().close_requested()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                if !self.panel_hidden {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    self.panel_hidden = true;
                }
            }
            while let Some(action) = tray.next_action() {
                match action {
                    tray::Action::Open => {
                        self.panel_hidden = false;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                    tray::Action::ToggleWidget => {
                        self.widget.open = !self.widget.open;
                        if self.panel_hidden {
                            tray.hide_panel();
                        }
                    }
                    tray::Action::ReturnWidgetToScreen => {
                        self.widget.return_to_screen();
                        if self.panel_hidden {
                            tray.hide_panel();
                        }
                    }
                    tray::Action::Quit => {
                        self.tray = None;
                        self.persist_settings_if_dirty();
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        return;
                    }
                }
            }
        }
        #[cfg(windows)]
        if self.widget.open {
            let (summary_order, hidden_summary_sections) = {
                let settings = self.settings.lock().unwrap();
                (
                    settings.widget_summary_order.clone(),
                    settings.hidden_widget_sections.clone(),
                )
            };
            self.widget.show(
                ctx,
                &self.monitor,
                self.game_mode.frames(),
                summary_order,
                hidden_summary_sections,
                &self.alerts,
            );
        }
        #[cfg(windows)]
        let destination = widget::Destination::take(ctx);
        #[cfg(windows)]
        let jump_panel = destination
            .and_then(|destination| {
                use widget::Destination;
                self.panel_hidden = false;
                self.settings_open = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                self.widget_panel = match destination {
                    Destination::History(metric) => {
                        self.history_metric = metric;
                        Some(settings::Panel::History)
                    }
                    Destination::Panel(panel) => Some(panel),
                    Destination::Overview => None,
                };
                self.widget_panel
            })
            .or(self.dashboard_jump.take());
        #[cfg(windows)]
        if self.panel_hidden {
            self.persist_settings_if_dirty();
            return;
        }
        ctx.request_repaint_after(SAMPLE_INTERVAL);
        let now = Instant::now();
        let monitor = self.monitor.lock().unwrap();
        #[cfg(windows)]
        let mut settings_changed = false;
        #[cfg(windows)]
        let mut settings = self.settings.lock().unwrap();
        #[cfg(windows)]
        if jump_panel == Some(settings::Panel::Gpu) && !settings.is_visible(settings::Panel::Gpu) {
            self.widget_panel = jump_panel;
        }
        #[cfg(windows)]
        let mut alert_manager = self.alerts.lock().unwrap();
        #[cfg(windows)]
        let panels: Vec<_> = settings
            .panel_order
            .iter()
            .copied()
            .filter(|panel| settings.is_visible(*panel) || Some(*panel) == self.widget_panel)
            .collect();

        egui::CentralPanel::default()
            .frame(theme::canvas(14))
            .show(ctx, |ui| {
                for (style, size) in [
                    (egui::TextStyle::Small, 13.0),
                    (egui::TextStyle::Body, 16.0),
                    (egui::TextStyle::Button, 16.0),
                    (egui::TextStyle::Monospace, 15.0),
                    (egui::TextStyle::Heading, 22.0),
                ] {
                    if let Some(font) = ui.style_mut().text_styles.get_mut(&style) {
                        font.size = size;
                    }
                }
                #[cfg(windows)]
                let mut scroll_to_overview = false;
                #[cfg(windows)]
                {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(egui::RichText::new("SysPulse").strong().size(22.0));
                        ui.separator();
                        scroll_to_overview = ui.button("Сводка").clicked();
                        dashboard_shortcuts(ui, &panels, &mut self.dashboard_jump);
                        ui.separator();
                        panel_actions(ui, &mut self.widget.open, &mut self.settings_open);
                    });
                    ui.separator();
                }
                let scroll = egui::ScrollArea::vertical().id_salt("dashboard");
                #[cfg(windows)]
                let scroll = if scroll_to_overview
                    || matches!(
                        destination,
                        Some(
                            widget::Destination::Overview
                                | widget::Destination::Panel(settings::Panel::Network)
                        )
                    ) {
                    scroll.vertical_scroll_offset(0.0)
                } else {
                    scroll
                };
                scroll.show(ui, |ui| {
                    #[cfg(not(windows))]
                    ui.heading("Мониторинг системы");
                    #[cfg(not(windows))]
                    show_history_panel(
                        ui,
                        &monitor,
                        now,
                        &mut self.history_metric,
                        &mut self.history_minutes,
                        &mut self.history_export_status,
                    );
                    #[cfg(windows)]
                    {
                        alerts::show(ui, &mut alert_manager);
                        show_load_overview(ui, &monitor.snapshot);
                        show_activity_overview(
                            ui,
                            &monitor,
                            now,
                            settings.is_visible(settings::Panel::Network)
                                || self.widget_panel == Some(settings::Panel::Network),
                            &mut self.sensor_start_error,
                            &mut self.sensor_start_pending,
                            &mut self.dashboard_jump,
                        );
                        if let Some(error) = &self.tray_error {
                            ui.colored_label(theme::DISK, format!("Трей недоступен: {error}"));
                        }
                    }

                    #[cfg(not(windows))]
                    let data = &monitor.snapshot;
                    #[cfg(windows)]
                    {
                        let mut panel_ui = DashboardUiState {
                            jump_panel,
                            visible_panels: &panels,
                            widget: &self.widget,
                            process_sort: &mut self.process_sort,
                            process_filter: &mut self.process_filter,
                            storage_health: &mut self.storage_health,
                            game_mode: &mut self.game_mode,
                            history_metric: &mut self.history_metric,
                            history_minutes: &mut self.history_minutes,
                            history_export_status: &mut self.history_export_status,
                        };
                        let disk_group = [
                            settings::Panel::Volumes,
                            settings::Panel::DiskSpeeds,
                            settings::Panel::Storage,
                        ];
                        let hardware_pair = [settings::Panel::Gpu, settings::Panel::Cores];
                        let mut shown = Vec::new();
                        for &panel in &panels {
                            if panel == settings::Panel::Network || shown.contains(&panel) {
                                continue;
                            }
                            if panel == settings::Panel::History {
                                show_dashboard_panel(panel, ui, &monitor, now, &mut panel_ui);
                            } else if disk_group.contains(&panel) {
                                let target = panel_ui
                                    .jump_panel
                                    .filter(|target| disk_group.contains(target))
                                    .unwrap_or(panel);
                                show_dashboard_panel(target, ui, &monitor, now, &mut panel_ui);
                                shown.extend(disk_group);
                            } else if panel == settings::Panel::Processes {
                                show_dashboard_panel(panel, ui, &monitor, now, &mut panel_ui);
                                show_dashboard_pair(
                                    ui,
                                    &panels,
                                    hardware_pair,
                                    &monitor,
                                    now,
                                    &mut panel_ui,
                                );
                                shown.extend(hardware_pair);
                            } else if hardware_pair.contains(&panel) {
                                if !panels.contains(&settings::Panel::Processes) {
                                    show_dashboard_pair(
                                        ui,
                                        &panels,
                                        hardware_pair,
                                        &monitor,
                                        now,
                                        &mut panel_ui,
                                    );
                                    shown.extend(hardware_pair);
                                }
                            } else {
                                show_dashboard_group(
                                    ui,
                                    &panels,
                                    &[panel],
                                    None,
                                    &monitor,
                                    now,
                                    &mut panel_ui,
                                );
                            }
                        }
                    }
                    #[cfg(not(windows))]
                    {
                        let disks = |ui: &mut egui::Ui| {
                            theme::card(14).show(ui, |ui| disk_card(ui, &data.volumes, false));
                        };
                        let network = |ui: &mut egui::Ui| {
                            theme::card(14).show(ui, |ui| network_card(ui, &data.networks, false));
                        };
                        if ui.available_width() >= 700.0 {
                            ui.columns(2, |columns| {
                                disks(&mut columns[0]);
                                network(&mut columns[1]);
                            });
                        } else {
                            disks(ui);
                            network(ui);
                        }
                        theme::card(14).show(ui, |ui| {
                            process_panel(
                                ui,
                                data,
                                &mut self.process_sort,
                                &mut self.process_filter,
                            );
                        });
                        theme::card(14).show(ui, |ui| cores_panel(ui, data));
                    }
                });
            });
        #[cfg(windows)]
        if self.settings_open {
            let settings_error = self.settings_error.as_deref();
            egui::Window::new("Настройки")
                .open(&mut self.settings_open)
                .default_size([440.0, 620.0])
                .resizable(true)
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        settings_changed |= show_settings_panel(
                            ui,
                            &mut settings,
                            &mut self.widget,
                            &monitor.snapshot.hardware.sensors,
                            settings_error,
                            &mut self.startup_enabled,
                        );
                    });
                });
        }
        #[cfg(windows)]
        {
            if settings_changed {
                self.settings_dirty = Some(now);
            }
            if self
                .settings_dirty
                .is_some_and(|changed| changed.elapsed() >= std::time::Duration::from_millis(500))
            {
                self.settings_error = settings
                    .save()
                    .err()
                    .map(|error| format!("Настройки не сохранены: {error}"));
                self.settings_dirty = None;
            }
        }
    }
}

#[cfg(windows)]
impl Dashboard {
    fn persist_settings_if_dirty(&mut self) {
        if self.settings_dirty.take().is_some() {
            self.settings_error = self
                .settings
                .lock()
                .unwrap()
                .save()
                .err()
                .map(|error| format!("Настройки не сохранены: {error}"));
        }
    }
}

impl Drop for Dashboard {
    fn drop(&mut self) {
        #[cfg(windows)]
        self.persist_settings_if_dirty();
    }
}

type ChartLine = (&'static str, egui::Color32, Vec<[f64; 2]>);
const MAX_HISTORY_POINTS: usize = 2_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryMetric {
    Cpu,
    Ram,
    Gpu,
    Linked,
}

struct HistoryChart {
    title: &'static str,
    value: String,
    details: String,
    accent: egui::Color32,
    lines: Vec<ChartLine>,
    percentage: bool,
    zero_baseline: bool,
    y_axis: &'static str,
}

fn history_points(
    history: &VecDeque<metrics::Sample>,
    now: Instant,
    history_minutes: f64,
    value: impl Fn(&metrics::Sample) -> Option<f64>,
) -> Vec<[f64; 2]> {
    let seconds_axis = history_minutes == 1.0;
    let max_age = history_minutes * 60.0;
    let selected_count = history
        .iter()
        .filter(|sample| {
            now.saturating_duration_since(sample.time).as_secs_f64() <= max_age
                && value(sample).is_some_and(f64::is_finite)
        })
        .count();
    let bucket_size = selected_count.div_ceil(MAX_HISTORY_POINTS / 2).max(1);
    let mut points = Vec::with_capacity(MAX_HISTORY_POINTS);
    let mut bucket_count = 0;
    let mut minimum = None;
    let mut maximum = None;
    for sample in history {
        let age = now.saturating_duration_since(sample.time).as_secs_f64();
        if age > max_age {
            continue;
        }
        let Some(value) = value(sample).filter(|value| value.is_finite()) else {
            continue;
        };
        let point = [if seconds_axis { -age } else { -age / 60.0 }, value];
        minimum = Some(minimum.map_or(point, |current: [f64; 2]| {
            if point[1] < current[1] {
                point
            } else {
                current
            }
        }));
        maximum = Some(maximum.map_or(point, |current: [f64; 2]| {
            if point[1] > current[1] {
                point
            } else {
                current
            }
        }));
        bucket_count += 1;
        if bucket_count >= bucket_size {
            push_extrema(&mut points, minimum.take(), maximum.take());
            bucket_count = 0;
        }
    }
    push_extrema(&mut points, minimum, maximum);
    points
}

fn push_extrema(points: &mut Vec<[f64; 2]>, minimum: Option<[f64; 2]>, maximum: Option<[f64; 2]>) {
    match (minimum, maximum) {
        (Some(minimum), Some(maximum)) if minimum != maximum => {
            if minimum[0] <= maximum[0] {
                points.extend([minimum, maximum]);
            } else {
                points.extend([maximum, minimum]);
            }
        }
        (Some(point), _) | (_, Some(point)) => points.push(point),
        (None, None) => {}
    }
}

fn show_history_panel(
    ui: &mut egui::Ui,
    monitor: &Monitor,
    now: Instant,
    selected: &mut HistoryMetric,
    history_minutes: &mut f64,
    export_status: &mut Option<String>,
) {
    theme::card(10).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.heading("История нагрузки");
            for (metric, label) in [
                (HistoryMetric::Cpu, "CPU"),
                (HistoryMetric::Ram, "RAM"),
                (HistoryMetric::Gpu, "GPU"),
                (HistoryMetric::Linked, "Сравнение"),
            ] {
                ui.selectable_value(selected, metric, label);
            }
            ui.separator();
            ui.colored_label(theme::MUTED, "Период");
            ui.selectable_value(history_minutes, 1.0, "1 мин");
            ui.selectable_value(history_minutes, 5.0, "5 мин");
            ui.selectable_value(history_minutes, 15.0, "15 мин");
            ui.selectable_value(history_minutes, 60.0, "1 ч");
            ui.selectable_value(history_minutes, 360.0, "6 ч");
            ui.selectable_value(history_minutes, HISTORY_SECONDS / 60.0, "24 ч");
            if ui.button("Экспорт CSV").clicked() {
                *export_status = Some(match monitor.export_history(*history_minutes, now) {
                    Ok(path) => format!("CSV сохранён: {}", path.display()),
                    Err(error) => format!("Не удалось сохранить CSV: {error}"),
                });
            }
        });
        if let Some(status) = export_status {
            ui.colored_label(theme::MUTED, status.as_str());
        }
        if let Some(error) = &monitor.history_error {
            ui.colored_label(theme::DISK, format!("История: {error}"));
        }

        if *selected == HistoryMetric::Linked {
            linked_history::show(ui, &monitor.history, now, *history_minutes);
            return;
        }
        let chart = history_chart(*selected, monitor, now, *history_minutes);
        ui.horizontal(|ui| {
            ui.colored_label(
                chart.accent,
                egui::RichText::new(chart.title).strong().size(12.0),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(&chart.value)
                        .color(chart.accent)
                        .monospace()
                        .strong()
                        .size(15.0),
                );
            });
        });
        ui.label(
            egui::RichText::new(&chart.details)
                .color(theme::MUTED)
                .size(13.0),
        );
        if chart.lines.len() > 1 {
            ui.horizontal_wrapped(|ui| {
                for (name, color, _) in &chart.lines {
                    ui.colored_label(*color, *name);
                }
            });
        }
        if chart.lines.iter().all(|(_, _, points)| points.is_empty()) {
            ui.add_space(12.0);
            ui.colored_label(theme::MUTED, "Пока нет данных для графика");
            return;
        }

        let seconds_axis = *history_minutes == 1.0;
        let range = if seconds_axis { 60.0 } else { *history_minutes };
        let mut plot = Plot::new("system_history")
            .height(148.0)
            .show_grid([false, true])
            .include_x(-range)
            .include_x(0.0)
            .x_axis_label(if seconds_axis {
                "Секунды до текущего момента"
            } else {
                "Минуты до текущего момента"
            })
            .y_axis_label(chart.y_axis)
            .allow_drag(false)
            .allow_zoom(false)
            .allow_scroll(false);
        if chart.percentage || chart.zero_baseline {
            plot = plot.include_y(0.0);
        }
        if chart.percentage {
            plot = plot.include_y(100.0);
        }
        plot.show(ui, |plot_ui| {
            for (name, color, points) in chart.lines {
                plot_ui.line(Line::new(name, points).color(color).width(2.0_f32));
            }
        });
    });
}

fn history_chart(
    metric: HistoryMetric,
    monitor: &Monitor,
    now: Instant,
    history_minutes: f64,
) -> HistoryChart {
    let points = |value: fn(&metrics::Sample) -> Option<f64>| {
        history_points(&monitor.history, now, history_minutes, value)
    };
    match metric {
        HistoryMetric::Linked => unreachable!("linked plots are rendered separately"),
        HistoryMetric::Cpu => HistoryChart {
            title: "CPU",
            value: percent(monitor.snapshot.cpu),
            details: format!("{} логических процессоров", monitor.snapshot.logical_cpus),
            accent: theme::CPU,
            lines: vec![(
                "CPU",
                theme::CPU,
                points(|sample| sample.cpu.map(f64::from)),
            )],
            percentage: true,
            zero_baseline: true,
            y_axis: "%",
        },
        HistoryMetric::Ram => HistoryChart {
            title: "ПАМЯТЬ",
            value: percent(monitor.snapshot.memory_percent()),
            details: format!(
                "{} / {} занято · доступно {}",
                gib(monitor.snapshot.used_memory()),
                gib(monitor.snapshot.total_memory),
                gib(monitor.snapshot.available_memory)
            ),
            accent: theme::RAM,
            lines: vec![(
                "RAM",
                theme::RAM,
                points(|sample| sample.memory.map(f64::from)),
            )],
            percentage: true,
            zero_baseline: true,
            y_axis: "%",
        },
        HistoryMetric::Gpu => {
            #[cfg(windows)]
            {
                let utilization = monitor
                    .snapshot
                    .hardware
                    .gpus
                    .iter()
                    .filter_map(|gpu| gpu.utilization)
                    .reduce(f32::max);
                let dedicated = sum_bytes(
                    monitor
                        .snapshot
                        .hardware
                        .gpus
                        .iter()
                        .filter_map(|gpu| gpu.dedicated),
                );
                let shared = sum_bytes(
                    monitor
                        .snapshot
                        .hardware
                        .gpus
                        .iter()
                        .filter_map(|gpu| gpu.shared),
                );
                HistoryChart {
                    title: "GPU",
                    value: percent(utilization),
                    details: format!(
                        "Максимум по движкам · {} адаптеров · VRAM {} · общая память {}",
                        monitor.snapshot.hardware.gpus.len(),
                        memory(dedicated),
                        memory(shared)
                    ),
                    accent: theme::GPU,
                    lines: vec![(
                        "GPU",
                        theme::GPU,
                        points(|sample| sample.gpu.map(f64::from)),
                    )],
                    percentage: true,
                    zero_baseline: true,
                    y_axis: "%",
                }
            }
            #[cfg(not(windows))]
            {
                HistoryChart {
                    title: "GPU",
                    value: "—".into(),
                    details: "Недоступно на этой платформе".into(),
                    accent: theme::GPU,
                    lines: Vec::new(),
                    percentage: true,
                    zero_baseline: true,
                    y_axis: "%",
                }
            }
        }
    }
}

fn sum_bytes(values: impl Iterator<Item = u64>) -> Option<u64> {
    let mut total = 0_u64;
    let mut any = false;
    for value in values {
        total = total.saturating_add(value);
        any = true;
    }
    any.then_some(total)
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

#[cfg(windows)]
fn panel_actions(ui: &mut egui::Ui, widget_open: &mut bool, settings_open: &mut bool) {
    ui.toggle_value(widget_open, "Виджет");
    if ui.button("Настройки").clicked() {
        *settings_open = true;
    }
}

#[cfg(windows)]
fn startup_setting(ui: &mut egui::Ui, status: &mut Result<bool, String>) {
    if let Ok(mut enabled) = *status
        && ui
            .checkbox(&mut enabled, "Запускать при входе в Windows")
            .changed()
    {
        *status = startup::set_enabled(enabled)
            .map(|()| enabled)
            .map_err(|error| error.to_string());
    }
    if let Err(error) = status {
        ui.label(format!("Автозапуск: {error}"));
        if ui.button("Обновить").clicked() {
            *status = startup::enabled().map_err(|error| error.to_string());
        }
    }
}

#[cfg(not(windows))]
fn disk_card(ui: &mut egui::Ui, volumes: &[metrics::Volume], reveal: bool) {
    egui::CollapsingHeader::new("Свободное место")
        .default_open(true)
        .open(reveal.then_some(true))
        .show(ui, |ui| {
            if volumes.is_empty() {
                ui.colored_label(theme::MUTED, "Нет данных");
            }
            for volume in volumes {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(&volume.mount);
                    ui.colored_label(
                        theme::MUTED,
                        format!("Свободно {} из {}", gib(volume.free), gib(volume.total)),
                    );
                });
                let used = (volume.total != 0).then(|| {
                    100.0 * volume.total.saturating_sub(volume.free) as f32 / volume.total as f32
                });
                theme::meter(ui, used, theme::CPU);
            }
        });
}

fn network_card(ui: &mut egui::Ui, networks: &[metrics::Network], reveal: bool) {
    egui::CollapsingHeader::new("Сетевые адаптеры")
        .default_open(cfg!(not(windows)))
        .open(reveal.then_some(true))
        .show(ui, |ui| {
            if networks.is_empty() {
                ui.colored_label(theme::MUTED, "Нет данных");
            }
            for adapter in networks {
                ui.strong(&adapter.name);
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(theme::CPU, format!("Приём  {}", rate(adapter.received)));
                    ui.colored_label(
                        theme::RAM,
                        format!("Отправка  {}", rate(adapter.transmitted)),
                    );
                });
            }
        });
}

fn process_table(
    ui: &mut egui::Ui,
    processes: &[Process],
    cpu_ready: bool,
    filter: &str,
    #[cfg(windows)] widget: &widget::Widget,
    #[cfg(windows)] pinned: Option<&str>,
) {
    if processes.is_empty() {
        ui.colored_label(theme::MUTED, "Подготовка измерений…");
        return;
    }
    let query = filter.trim().to_lowercase();
    let filtered: Vec<_> = processes
        .iter()
        .filter(|process| process_matches(process, &query))
        .take(if query.is_empty() { 8 } else { usize::MAX })
        .collect();
    if filtered.is_empty() {
        ui.colored_label(theme::MUTED, "Процессы не найдены");
        return;
    }
    let narrow = ui.available_width() < 325.0;
    let columns_width = if narrow { 136.0 } else { 230.0 };
    let name_width = (ui.available_width() - columns_width).max(52.0);
    egui::Grid::new("processes")
        .striped(true)
        .spacing([8.0, 4.0])
        .show(ui, |ui| {
            ui.add_sized(
                [name_width, 0.0],
                egui::Label::new(egui::RichText::new("Имя").color(theme::MUTED))
                    .halign(egui::Align::Min),
            );
            if !narrow {
                ui.colored_label(theme::MUTED, "PID");
            }
            for title in ["CPU", "RAM"] {
                ui.colored_label(theme::MUTED, title);
            }
            #[cfg(windows)]
            ui.label("★").on_hover_text("Закрепление в виджете");
            ui.end_row();
            for process in filtered {
                ui.add_sized(
                    [name_width, 0.0],
                    egui::Label::new(&process.name)
                        .halign(egui::Align::Min)
                        .truncate(),
                )
                .on_hover_text(format!("{} · PID {}", process.name, process.pid));
                if !narrow {
                    ui.monospace(&process.pid);
                }
                ui.monospace(percent(cpu_ready.then_some(process.cpu)));
                ui.monospace(format!("{:.0} МиБ", process.memory as f64 / 1_048_576.0));
                #[cfg(windows)]
                {
                    let is_pinned =
                        pinned.is_some_and(|name| process.name.eq_ignore_ascii_case(name));
                    let (symbol, tooltip) = if is_pinned {
                        ("★", "Открепить от виджета")
                    } else {
                        ("☆", "Закрепить в виджете")
                    };
                    if ui.small_button(symbol).on_hover_text(tooltip).clicked() {
                        widget.set_pinned_process(
                            ui.ctx(),
                            (!is_pinned).then(|| process.name.clone()),
                        );
                    }
                }
                ui.end_row();
            }
        });
}

fn process_matches(process: &Process, query: &str) -> bool {
    query.is_empty() || process.name.to_lowercase().contains(query) || process.pid.contains(query)
}

fn percent(value: Option<f32>) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{value:.1}%"))
}

#[cfg(windows)]
fn show_settings_panel(
    ui: &mut egui::Ui,
    settings: &mut settings::Settings,
    widget: &mut widget::Widget,
    sensors: &sensors::Sensors,
    settings_error: Option<&str>,
    startup: &mut Result<bool, String>,
) -> bool {
    let mut changed = false;
    ui.heading("Общие");
    startup_setting(ui, startup);
    ui.separator();
    widget.show_settings(ui, sensors);
    theme::card(12).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.heading("Сводка виджета");
        ui.label("Снимите отметку, чтобы скрыть блок; стрелками измените порядок.");
        let order = settings.widget_summary_order.clone();
        for (index, section) in order.into_iter().enumerate() {
            ui.horizontal(|ui| {
                let mut visible = settings.is_widget_section_visible(section);
                if ui.checkbox(&mut visible, section.label()).changed() {
                    settings.set_widget_section_visible(section, visible);
                    changed = true;
                }
                if ui.add_enabled(index > 0, egui::Button::new("↑")).clicked() {
                    settings.move_widget_section(index, -1);
                    changed = true;
                }
                if ui
                    .add_enabled(
                        index + 1 < settings.widget_summary_order.len(),
                        egui::Button::new("↓"),
                    )
                    .clicked()
                {
                    settings.move_widget_section(index, 1);
                    changed = true;
                }
            });
        }
    });
    theme::card(12).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.heading("Мониторинг");
        changed |= ui
            .checkbox(&mut settings.notifications_enabled, "Уведомления Windows")
            .changed();
        ui.label("Панель предупреждает сразу; уведомление Windows — после 30 секунд превышения.");
        ui.separator();
        ui.label("Панели · снимите отметку, чтобы скрыть; стрелками измените порядок");
        let order = settings.panel_order.clone();
        for (index, panel) in order.into_iter().enumerate() {
            ui.horizontal(|ui| {
                let mut visible = settings.is_visible(panel);
                if ui.checkbox(&mut visible, panel.label()).changed() {
                    settings.set_visible(panel, visible);
                    changed = true;
                }
                if ui.add_enabled(index > 0, egui::Button::new("↑")).clicked() {
                    settings.move_panel(index, -1);
                    changed = true;
                }
                if ui
                    .add_enabled(
                        index + 1 < settings.panel_order.len(),
                        egui::Button::new("↓"),
                    )
                    .clicked()
                {
                    settings.move_panel(index, 1);
                    changed = true;
                }
            });
        }
        if let Some(error) = settings_error {
            ui.colored_label(theme::DISK, error);
        }
    });
    changed
}

#[cfg(windows)]
fn show_load_overview(ui: &mut egui::Ui, data: &metrics::Snapshot) {
    let adapter = data.hardware.gpus.iter().max_by(|a, b| {
        a.utilization
            .unwrap_or(-1.0)
            .total_cmp(&b.utilization.unwrap_or(-1.0))
            .then_with(|| a.dedicated.cmp(&b.dedicated))
    });
    let gpu = adapter.and_then(|gpu| gpu.utilization);
    let readings = hardware_ui::readings(&data.hardware.sensors);
    let summary = hardware_ui::sensor_summary(readings);
    let tiles = [
        ("Процессор", data.cpu, theme::CPU),
        ("Оперативная память", data.memory_percent(), theme::RAM),
        ("Видеокарта", gpu, theme::GPU),
    ];
    overview_cards(ui, 4, |index, ui| {
        if index == tiles.len() {
            let minutes = sysinfo::System::uptime() / 60;
            let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
            ui.strong("Время работы Windows");
            let time = if days == 0 {
                format!("{hours} ч {minutes:02} мин")
            } else {
                format!("{days} д {hours:02} ч")
            };
            ui.label(egui::RichText::new(time).monospace().strong().size(24.0));
            ui.colored_label(theme::MUTED, "С запуска системы");
            return;
        }
        let (mut title, load, accent) = tiles[index];
        if index == 1 && ui.available_width() < 180.0 {
            title = "Память";
        }
        ui.add(
            egui::Label::new(egui::RichText::new(title).color(accent).strong())
                .halign(egui::Align::Min)
                .wrap(),
        );
        ui.label(
            egui::RichText::new(percent(load))
                .monospace()
                .strong()
                .size(30.0),
        );
        theme::meter(ui, load, accent);
        match index {
            1 => {
                ui.colored_label(
                    theme::MUTED,
                    format!("{} из {}", gib(data.used_memory()), gib(data.total_memory)),
                );
            }
            _ => {
                let reading = if index == 0 {
                    summary[0]
                } else if data.hardware.gpus.len() <= 1 {
                    summary[1]
                } else {
                    summary[1].filter(|(reading, _)| {
                        adapter.is_some_and(|gpu| reading.device.eq_ignore_ascii_case(&gpu.name))
                    })
                };
                let label = reading.map_or_else(
                    || "Температура —".into(),
                    |(_, value)| format!("{value:.0} °C"),
                );
                let response = ui.colored_label(theme::MUTED, label);
                if let Some((sensor, _)) = reading {
                    response.on_hover_text(format!("{} · {}", sensor.device, sensor.name));
                }
                if index == 2 {
                    let memory = adapter
                        .and_then(|gpu| gpu.dedicated)
                        .map_or_else(|| "—".into(), gib);
                    ui.colored_label(theme::MUTED, format!("Видеопамять {memory}"));
                    if let Some(gpu) = adapter {
                        let [clock, memory_temp, _] =
                            hardware_ui::gpu_extra_readings(&data.hardware, &gpu.name);
                        hardware_ui::show_sensor_value(ui, "Частота ядра", "МГц", clock);
                        hardware_ui::show_sensor_value(
                            ui,
                            "Температура видеопамяти",
                            "°C",
                            memory_temp,
                        );
                    }
                }
            }
        }
    });
}

#[cfg(windows)]
fn show_activity_overview(
    ui: &mut egui::Ui,
    monitor: &Monitor,
    now: Instant,
    show_network: bool,
    sensor_error: &mut Option<String>,
    sensor_pending: &mut Option<Instant>,
    jump: &mut Option<settings::Panel>,
) {
    use metrics::sum_rates;
    let data = &monitor.snapshot;
    let readings = hardware_ui::readings(&data.hardware.sensors);
    let [_, _, _, fan] = hardware_ui::sensor_summary(readings);
    let network = &data.networks;
    let tiles: &[usize] = if show_network {
        &[0, 1, 2, 3]
    } else {
        &[0, 1, 3]
    };
    overview_cards(ui, tiles.len(), |index, ui| match tiles[index] {
        0 => {
            ui.strong("Охлаждение");
            overview_metric(
                ui,
                "Вентилятор",
                fan.map_or_else(|| "—".into(), |(_, value)| format!("{value:.0} об/мин")),
            );
            if let Some((sensor, _)) = fan {
                ui.colored_label(theme::MUTED, &sensor.name)
                    .on_hover_text(&sensor.device);
            }
            hardware_ui::show_sensor_source(ui, &data.hardware, sensor_error, sensor_pending);
            let fans: Vec<_> = readings
                .iter()
                .filter_map(|reading| {
                    if reading.kind != "Вентилятор" {
                        return None;
                    }
                    Some((reading, hardware_ui::sensor_number(&reading.value, "RPM")?))
                })
                .collect();
            if fans.len() > 1 {
                ui.collapsing("Вентиляторы и помпы", |ui| {
                    for (sensor, value) in fans {
                        hardware_ui::show_sensor_value(
                            ui,
                            &sensor.name,
                            "об/мин",
                            Some((sensor, value)),
                        );
                    }
                });
            }
        }
        1 => {
            if ui
                .link(egui::RichText::new("Графические процессоры").strong())
                .on_hover_text("Открыть сведения о видеокарте")
                .clicked()
            {
                *jump = Some(settings::Panel::Gpu);
                ui.ctx().request_repaint();
            }
            show_gpu_leaders(ui, data);
        }
        2 => {
            ui.strong("Сеть");
            network_overview_rate(
                ui,
                "Приём",
                "Вх.",
                rate(sum_rates(
                    network.iter().filter_map(|adapter| adapter.received),
                )),
            );
            network_overview_rate(
                ui,
                "Отправка",
                "Исх.",
                rate(sum_rates(
                    network.iter().filter_map(|adapter| adapter.transmitted),
                )),
            );
            if let [adapter] = network.as_slice() {
                ui.colored_label(theme::MUTED, &adapter.name);
            } else if network.len() > 1 {
                network_card(ui, network, false);
            }
        }
        _ => {
            ui.strong("Пики за 15 минут");
            let samples = monitor.history.iter().rev().take_while(|sample| {
                now.saturating_duration_since(sample.time) <= std::time::Duration::from_secs(900)
            });
            let cpu = samples
                .clone()
                .filter_map(|sample| sample.cpu)
                .reduce(f32::max);
            let gpu = samples.filter_map(|sample| sample.gpu).reduce(f32::max);
            overview_metric(ui, "CPU", percent(cpu));
            overview_metric(ui, "GPU", percent(gpu));
        }
    });
}

#[cfg(windows)]
fn show_gpu_leaders(ui: &mut egui::Ui, data: &metrics::Snapshot) {
    let processes = &data.hardware.gpu_processes;
    let busiest = processes
        .iter()
        .filter_map(|(&pid, usage)| {
            usage
                .utilization
                .filter(|&value| value > 0.0)
                .map(|value| (pid, value))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1));
    let largest = processes
        .iter()
        .filter_map(|(&pid, usage)| {
            usage
                .dedicated
                .filter(|&bytes| bytes > 0)
                .map(|bytes| (pid, bytes))
        })
        .max_by_key(|&(_, bytes)| bytes);
    for (label, leader) in [
        (
            "Загрузка",
            busiest.map(|(pid, value)| (pid, percent(Some(value)))),
        ),
        (
            "Видеопамять",
            largest.map(|(pid, bytes)| (pid, memory(Some(bytes)))),
        ),
    ] {
        let value = leader
            .as_ref()
            .map_or_else(|| "—".into(), |(_, value)| value.clone());
        overview_metric(ui, label, value);
        if let Some((pid, _)) = leader {
            let name = hardware_ui::gpu_process_name(&data.by_memory, pid);
            ui.add(egui::Label::new(egui::RichText::new(&name).color(theme::MUTED)).truncate())
                .on_hover_text(format!("{name} · PID {pid}"));
        }
    }
}

#[cfg(windows)]
fn overview_cards(ui: &mut egui::Ui, count: usize, mut show: impl FnMut(usize, &mut egui::Ui)) {
    let columns = if ui.available_width() >= 820.0 { 4 } else { 2 };
    for start in (0..count).step_by(columns) {
        theme::card_row(
            ui,
            columns.min(count - start),
            theme::card(10),
            |index, ui| {
                show(start + index, ui);
            },
        );
    }
}

#[cfg(windows)]
fn overview_metric(ui: &mut egui::Ui, label: &str, value: String) {
    theme::value_row(
        ui,
        |ui| {
            ui.colored_label(theme::MUTED, label);
        },
        &value,
    );
}

#[cfg(windows)]
fn network_overview_rate(ui: &mut egui::Ui, label: &str, arrow: &str, value: String) {
    let narrow = ui.available_width() < 176.0;
    theme::value_row(
        ui,
        |ui| {
            ui.colored_label(theme::MUTED, if narrow { arrow } else { label })
                .on_hover_text(label);
        },
        &value,
    );
}

#[cfg(windows)]
fn dashboard_shortcuts(
    ui: &mut egui::Ui,
    panels: &[settings::Panel],
    jump: &mut Option<settings::Panel>,
) {
    use settings::Panel;
    for (group, title) in [
        (&[Panel::History][..], "График"),
        (&[Panel::Processes, Panel::Cores][..], "Процессы"),
        (&[Panel::Gpu][..], "GPU"),
        (
            &[Panel::Volumes, Panel::DiskSpeeds, Panel::Storage][..],
            "Диски",
        ),
    ] {
        if let Some(&panel) = group.iter().find(|panel| panels.contains(panel))
            && ui.button(title).clicked()
        {
            *jump = Some(panel);
            ui.ctx().request_repaint();
        }
    }
}

#[cfg(windows)]
struct DashboardUiState<'a> {
    jump_panel: Option<settings::Panel>,
    visible_panels: &'a [settings::Panel],
    widget: &'a widget::Widget,
    process_sort: &'a mut ProcessSort,
    process_filter: &'a mut String,
    storage_health: &'a mut storage_health::StorageHealth,
    game_mode: &'a mut game_mode::GameMode,
    history_metric: &'a mut HistoryMetric,
    history_minutes: &'a mut f64,
    history_export_status: &'a mut Option<String>,
}

#[cfg(windows)]
fn show_dashboard_panel(
    panel: settings::Panel,
    ui: &mut egui::Ui,
    monitor: &Monitor,
    now: Instant,
    state: &mut DashboardUiState<'_>,
) {
    use settings::Panel;

    let data = &monitor.snapshot;
    let reveal = state.jump_panel == Some(panel);
    if reveal {
        ui.scroll_to_rect(
            egui::Rect::from_min_size(ui.next_widget_position(), egui::Vec2::ZERO),
            Some(egui::Align::Min),
        );
    }
    match panel {
        Panel::Volumes | Panel::DiskSpeeds | Panel::Storage => {
            state.storage_health.show(ui, data, state.visible_panels)
        }
        Panel::Gpu => hardware_ui::show_gpu(ui, &data.hardware, reveal),
        Panel::Network => network_card(ui, &data.networks, reveal),
        Panel::GameMode => state.game_mode.show(ui),
        Panel::Processes => process_panel(
            ui,
            data,
            state.process_sort,
            state.process_filter,
            state.widget,
        ),
        Panel::Cores => cores_panel(ui, data),
        Panel::History => show_history_panel(
            ui,
            monitor,
            now,
            state.history_metric,
            state.history_minutes,
            state.history_export_status,
        ),
    }
}

#[cfg(windows)]
fn show_dashboard_pair(
    ui: &mut egui::Ui,
    visible: &[settings::Panel],
    pair: [settings::Panel; 2],
    monitor: &Monitor,
    now: Instant,
    state: &mut DashboardUiState<'_>,
) {
    let count = pair.iter().filter(|panel| visible.contains(panel)).count();
    match count {
        2 => theme::card_row(ui, 2, theme::card(14), |index, ui| {
            let panel = pair[index];
            ui.push_id(panel.key(), |ui| {
                show_dashboard_panel(panel, ui, monitor, now, state)
            });
        }),
        1 => show_dashboard_group(ui, visible, &pair, None, monitor, now, state),
        _ => {}
    }
}

#[cfg(windows)]
fn show_dashboard_group(
    ui: &mut egui::Ui,
    visible: &[settings::Panel],
    group: &[settings::Panel],
    title: Option<&str>,
    monitor: &Monitor,
    now: Instant,
    state: &mut DashboardUiState<'_>,
) {
    theme::card(14).show(ui, |ui| {
        ui.set_width(ui.available_width());
        if let Some(title) = title {
            ui.heading(title);
        }
        show_dashboard_sections(ui, visible, group, monitor, now, state);
    });
}

#[cfg(windows)]
fn show_dashboard_sections(
    ui: &mut egui::Ui,
    visible: &[settings::Panel],
    group: &[settings::Panel],
    monitor: &Monitor,
    now: Instant,
    state: &mut DashboardUiState<'_>,
) {
    for (index, &panel) in group
        .iter()
        .filter(|panel| visible.contains(panel))
        .enumerate()
    {
        if index > 0 {
            ui.separator();
        }
        ui.push_id(panel.key(), |ui| {
            show_dashboard_panel(panel, ui, monitor, now, state)
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProcessSort {
    Cpu,
    Ram,
    #[cfg(windows)]
    Gpu,
    #[cfg(windows)]
    Vram,
}

fn process_panel(
    ui: &mut egui::Ui,
    data: &metrics::Snapshot,
    process_sort: &mut ProcessSort,
    process_filter: &mut String,
    #[cfg(windows)] widget: &widget::Widget,
) {
    #[cfg(windows)]
    {
        let id = ui.make_persistent_id("process-ranking-details");
        let mut open = ui.data_mut(|data| data.get_temp::<bool>(id).unwrap_or_default());
        ui.horizontal_wrapped(|ui| {
            ui.heading("Топ процессов");
            ui.toggle_value(&mut open, "Подробный список");
        });
        overview_cards(ui, 4, |index, ui| {
            let (metric, label, accent) = [
                (ProcessSort::Cpu, "CPU", theme::CPU),
                (ProcessSort::Ram, "RAM", theme::RAM),
                (ProcessSort::Gpu, "GPU", theme::GPU),
                (ProcessSort::Vram, "Видеопамять", theme::GPU),
            ][index];
            if ui
                .link(egui::RichText::new(label).color(accent).strong())
                .clicked()
            {
                *process_sort = metric;
                open = true;
            }
            show_process_leaders(ui, data, metric);
        });
        ui.data_mut(|data| data.insert_temp(id, open));
        if !open {
            return;
        }
    }
    ui.horizontal_wrapped(|ui| {
        #[cfg(not(windows))]
        ui.heading("Топ процессов");
        ui.selectable_value(process_sort, ProcessSort::Cpu, "CPU");
        ui.selectable_value(process_sort, ProcessSort::Ram, "RAM");
        #[cfg(windows)]
        {
            ui.selectable_value(process_sort, ProcessSort::Gpu, "GPU");
            ui.selectable_value(process_sort, ProcessSort::Vram, "Видеопамять");
        }
    });
    #[cfg(windows)]
    let pinned = widget.pinned_process();
    #[cfg(windows)]
    if let Some(name) = &pinned {
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("В виджете: {name}"));
            if ui.small_button("Открепить").clicked() {
                widget.set_pinned_process(ui.ctx(), None);
            }
        });
    }
    #[cfg(windows)]
    if matches!(process_sort, ProcessSort::Gpu | ProcessSort::Vram) {
        hardware_ui::show_gpu_processes(
            ui,
            &data.hardware,
            &data.by_memory,
            *process_sort == ProcessSort::Vram,
        );
        return;
    }
    ui.add(egui::TextEdit::singleline(process_filter).hint_text("Поиск по имени или PID"));
    process_table(
        ui,
        if *process_sort == ProcessSort::Ram {
            &data.by_memory
        } else {
            &data.by_cpu
        },
        !data.by_cpu.is_empty(),
        process_filter,
        #[cfg(windows)]
        widget,
        #[cfg(windows)]
        pinned.as_deref(),
    );
}

#[cfg(windows)]
fn show_process_leaders(ui: &mut egui::Ui, data: &metrics::Snapshot, metric: ProcessSort) {
    let rows: Vec<_> = match metric {
        ProcessSort::Cpu => data
            .by_cpu
            .iter()
            .filter(|process| process.cpu > 0.0)
            .take(4)
            .map(|process| (process.name.clone(), percent(Some(process.cpu))))
            .collect(),
        ProcessSort::Ram => data
            .by_memory
            .iter()
            .filter(|process| process.memory > 0)
            .take(4)
            .map(|process| (process.name.clone(), memory(Some(process.memory))))
            .collect(),
        ProcessSort::Gpu | ProcessSort::Vram => {
            hardware_ui::rank_gpu_processes(&data.hardware, metric == ProcessSort::Vram)
                .into_iter()
                .take(4)
                .map(|(pid, usage)| {
                    let name = hardware_ui::gpu_process_name(&data.by_memory, pid);
                    let value = if metric == ProcessSort::Vram {
                        memory(usage.dedicated)
                    } else {
                        percent(usage.utilization)
                    };
                    (name, value)
                })
                .collect()
        }
    };
    if rows.is_empty() {
        ui.colored_label(theme::MUTED, "Нет данных");
    }
    for (name, value) in rows {
        theme::value_row(
            ui,
            |ui| {
                let name_width = (ui.available_width() - 88.0).max(38.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(name_width, 18.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_width(name_width);
                        ui.add(egui::Label::new(&name).truncate())
                            .on_hover_text(&name);
                    },
                );
            },
            &value,
        );
    }
}

fn cores_panel(ui: &mut egui::Ui, data: &metrics::Snapshot) {
    ui.heading("Логические процессоры");
    #[cfg(windows)]
    hardware_ui::show_sensor_value(
        ui,
        "Средняя эффективная частота",
        "МГц",
        hardware_ui::effective_cpu_clock(hardware_ui::readings(&data.hardware.sensors)),
    );
    if data.cores.is_empty() {
        ui.colored_label(theme::MUTED, "Нет данных");
        return;
    }
    let per_row = if ui.available_width() >= 190.0 { 2 } else { 1 };
    egui::ScrollArea::vertical()
        .id_salt("logical-cpu-meters")
        .max_height(190.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (row, loads) in data.cores.chunks(per_row).enumerate() {
                ui.columns(per_row, |columns| {
                    for (offset, (column, &load)) in columns.iter_mut().zip(loads).enumerate() {
                        let number = row * per_row + offset + 1;
                        column.add(
                            egui::ProgressBar::new(load / 100.0)
                                .fill(theme::CPU)
                                .desired_height(17.0)
                                .text(format!("CPU {number} · {load:.0}%")),
                        );
                    }
                });
            }
        });
}

fn gib(bytes: u64) -> String {
    format!("{:.1} ГиБ", bytes as f64 / 1_073_741_824.0)
}

fn rate(bytes_per_second: Option<f64>) -> String {
    bytes_per_second.map_or_else(
        || "—".into(),
        |value| {
            if value >= 1_048_576.0 {
                format!("{:.1} МиБ/с", value / 1_048_576.0)
            } else {
                format!("{:.1} КиБ/с", value / 1024.0)
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_filter_matches_names_case_insensitively_and_pids() {
        let process = Process {
            name: "ExampleApp.exe".into(),
            pid: "4217".into(),
            cpu: 0.0,
            memory: 0,
        };
        assert!(process_matches(&process, "exampleapp"));
        assert!(process_matches(&process, "421"));
        assert!(!process_matches(&process, "not-found"));
    }

    #[test]
    fn long_history_chart_is_downsampled_without_losing_peaks() {
        let now = Instant::now();
        let history: VecDeque<_> = (0..86_400)
            .map(|index| metrics::Sample {
                time: now - std::time::Duration::from_secs(86_400 - index),
                timestamp_ms: index,
                cpu: Some(if index == 43_200 { 100.0 } else { 10.0 }),
                memory: None,
                gpu: None,
                thermal: metrics::ThermalSample::default(),
            })
            .collect();
        let points = history_points(&history, now, 1_440.0, |sample| sample.cpu.map(f64::from));

        assert!(points.len() <= MAX_HISTORY_POINTS);
        assert!(points.iter().any(|point| point[1] == 100.0));
    }
}
