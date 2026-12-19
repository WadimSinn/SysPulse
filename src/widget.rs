use crate::{
    HistoryMetric,
    metrics::{Monitor, SAMPLE_INTERVAL, Snapshot, sum_rates},
    sensors::Sensors,
    settings::Panel,
    theme,
};
use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{POINT, RECT},
    Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
        MonitorFromPoint,
    },
};

const MIN_SIZE: [f32; 2] = [245.0, 360.0];
const DEFAULT_SIZE: [f32; 2] = [285.0, 725.0];
const LAYOUT_VERSION: u64 = 3;
const CARD_CONTENT_HEIGHT: f32 = 52.0;
const UNINITIALIZED_LEVEL: u8 = u8::MAX;

#[derive(Clone, Copy)]
pub(crate) enum Destination {
    History(HistoryMetric),
    Panel(Panel),
    Overview,
}

impl Destination {
    pub(crate) fn register_panel(cc: &eframe::CreationContext<'_>) {
        if let Ok(handle) = cc.window_handle()
            && let RawWindowHandle::Win32(window) = handle.as_raw()
        {
            cc.egui_ctx.data_mut(|data| {
                data.insert_temp(egui::Id::new("widget-panel-window"), window.hwnd.get());
            });
        }
    }

    pub(crate) fn take(ctx: &egui::Context) -> Option<Self> {
        ctx.data_mut(|data| {
            data.remove_temp::<Option<Self>>(egui::Id::new("widget-destination"))
                .flatten()
        })
    }

    fn link(self, ui: &mut egui::Ui, label: egui::RichText) {
        let tooltip = format!("{} · Открыть в SysPulse", label.text());
        let response = ui.link(label.underline()).on_hover_text(tooltip);
        if response.clicked() {
            let panel = ui.ctx().data_mut(|data| {
                data.insert_temp(egui::Id::new("widget-destination"), Some(self));
                data.get_temp(egui::Id::new("widget-panel-window"))
            });
            if let Some(panel) = panel {
                crate::tray::restore_panel(panel);
            }
            ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
        }
    }
}
#[derive(Clone, PartialEq)]
struct Preferences {
    process_name: Option<String>,
    size: [f32; 2],
    position: Option<[i32; 2]>,
    pinned: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            process_name: None,
            size: DEFAULT_SIZE,
            position: None,
            pinned: false,
        }
    }
}

impl Preferences {
    fn path() -> Option<PathBuf> {
        Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("SysPulse/widget.json"))
    }

    fn load() -> Self {
        Self::path()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .map_or_else(Self::default, |value| Self::from_value(&value))
    }

    fn from_value(value: &Value) -> Self {
        let mut prefs = Self::default();
        let version = value["layout_version"].as_u64();
        if matches!(version, Some(2 | LAYOUT_VERSION)) {
            for (index, size) in prefs.size.iter_mut().enumerate() {
                if let Some(value) = value["size"][index].as_f64() {
                    *size = (value as f32).clamp(MIN_SIZE[index], 4_000.0);
                }
            }
        }
        if version == Some(2) {
            prefs.size[1] = prefs.size[1].max(DEFAULT_SIZE[1]);
        }
        let coordinate = |index: usize| i32::try_from(value["position"][index].as_i64()?).ok();
        prefs.position = coordinate(0).zip(coordinate(1)).map(|(x, y)| [x, y]);
        prefs.pinned = value["pinned"].as_bool().unwrap_or_default();
        prefs.process_name = value["process_name"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned);
        prefs
    }

    fn save(&self) -> std::io::Result<()> {
        let Some(path) = Self::path() else {
            return Ok(());
        };
        let value = json!({
            "layout_version": LAYOUT_VERSION,
            "process_name": self.process_name,
            "size": self.size,
            "position": self.position,
            "pinned": self.pinned,
        });
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, value.to_string())
    }
}

struct WidgetState {
    prefs: Preferences,
    dirty: Option<Instant>,
    save_failed: bool,
}

impl WidgetState {
    fn update(&mut self, prefs: Preferences) {
        if self.prefs != prefs {
            self.prefs = prefs;
            self.dirty = Some(Instant::now());
        }
    }

    fn save(&mut self, force: bool) {
        if self
            .dirty
            .is_some_and(|time| force || time.elapsed() >= Duration::from_millis(450))
        {
            self.save_failed = self.prefs.save().is_err();
            self.dirty = None;
        }
    }
}

pub struct Widget {
    pub open: bool,
    generation: u64,
    closed: Arc<AtomicBool>,
    return_to_screen: Arc<AtomicBool>,
    pinned_mode: Arc<AtomicU8>,
    state: Arc<Mutex<WidgetState>>,
    placement: Option<([f32; 2], Arc<AtomicBool>)>,
}

impl Default for Widget {
    fn default() -> Self {
        Self {
            open: false,
            generation: 0,
            closed: Arc::default(),
            return_to_screen: Arc::default(),
            pinned_mode: Arc::new(AtomicU8::new(UNINITIALIZED_LEVEL)),
            state: Arc::new(Mutex::new(WidgetState {
                prefs: Preferences::load(),
                dirty: None,
                save_failed: false,
            })),
            placement: None,
        }
    }
}

impl Drop for Widget {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .save(true);
    }
}

impl Widget {
    pub fn pinned_process(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prefs
            .process_name
            .clone()
    }

    pub fn set_pinned_process(&self, ctx: &egui::Context, name: Option<String>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut prefs = state.prefs.clone();
        prefs.process_name = name;
        state.update(prefs);
        state.save(true);
        ctx.request_repaint_of(egui::ViewportId::from_hash_of((
            "syspulse-widget",
            self.generation,
        )));
    }

    pub fn show_settings(&mut self, ui: &mut egui::Ui) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut prefs = state.prefs.clone();
        ui.heading("Виджет");
        if ui.checkbox(&mut prefs.pinned, "Поверх окон").changed() {
            state.update(prefs);
            state.save(true);
        }
        if state.save_failed {
            ui.colored_label(theme::MUTED, "Настройки виджета не сохранены");
        }
        ui.separator();
    }

    pub fn sync_closed(&mut self) {
        if self.closed.swap(false, Ordering::Relaxed) {
            self.open = false;
            self.generation += 1;
        }
        if !self.open {
            self.placement = None;
        }
    }

    pub fn return_to_screen(&mut self) {
        self.open = true;
        self.return_to_screen.store(true, Ordering::Relaxed);
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        monitor: &Arc<Mutex<Monitor>>,
        alerts: &Arc<Mutex<crate::alerts::AlertManager>>,
    ) {
        let alerts = Arc::clone(alerts);
        let closed = Arc::clone(&self.closed);
        let return_to_screen = Arc::clone(&self.return_to_screen);
        let pinned_mode = Arc::clone(&self.pinned_mode);
        let state = Arc::clone(&self.state);
        let monitor = Arc::clone(monitor);
        let prefs = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prefs
            .clone();
        let (size, placed) = self
            .placement
            .get_or_insert_with(|| (prefs.size, Arc::default()));
        let placed = Arc::clone(placed);
        let viewport = egui::ViewportId::from_hash_of(("syspulse-widget", self.generation));
        let restoring = return_to_screen.load(Ordering::Relaxed);
        ctx.show_viewport_deferred(
            viewport,
            egui::ViewportBuilder::default()
                .with_title("SysPulse — виджет")
                .with_icon(theme::pulse_icon())
                .with_inner_size(*size)
                .with_min_inner_size(MIN_SIZE)
                .with_maximize_button(false)
                .with_visible(true)
                .with_window_level(window_level(prefs.pinned)),
            move |ctx, _| {
                if ctx.input(|input| input.viewport().close_requested()) {
                    let mut state = state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut prefs = state.prefs.clone();
                    read_geometry(ctx, &mut prefs);
                    state.update(prefs);
                    state.save(true);
                    closed.store(true, Ordering::Relaxed);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    ctx.request_repaint_of(egui::ViewportId::ROOT);
                    return;
                }
                ctx.request_repaint_after(SAMPLE_INTERVAL);
                let mut prefs = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .prefs
                    .clone();
                let previous_pinned = pinned_mode.swap(prefs.pinned as u8, Ordering::Relaxed);
                if previous_pinned != UNINITIALIZED_LEVEL && previous_pinned != prefs.pinned as u8 {
                    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(window_level(
                        prefs.pinned,
                    )));
                }
                if return_to_screen.swap(false, Ordering::Relaxed) {
                    let scale = ctx.pixels_per_point();
                    let position = centered_position(prefs.size, scale);
                    prefs.position = Some(position);
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                        position[0] as f32 / scale,
                        position[1] as f32 / scale,
                    )));
                    placed.store(false, Ordering::Relaxed);
                } else if placed.swap(true, Ordering::Relaxed) {
                    read_geometry(ctx, &mut prefs);
                } else if let Some(position) = prefs
                    .position
                    .filter(|&position| visible_on_monitor(position))
                {
                    let scale = ctx.pixels_per_point();
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                        position[0] as f32 / scale,
                        position[1] as f32 / scale,
                    )));
                }
                egui::CentralPanel::default()
                    .frame(theme::canvas(10))
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            let monitor = monitor
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            show_cards(
                                ui,
                                &monitor.snapshot,
                                prefs.process_name.as_deref(),
                                &alerts,
                            );
                            if state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .save_failed
                            {
                                ui.colored_label(theme::MUTED, "Настройки виджета не сохранены");
                            }
                        });
                    });
                let mut state = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.update(prefs);
                state.save(false);
            },
        );
        if restoring {
            // A minimized widget can miss its render callback until the root restores it.
            ctx.send_viewport_cmd_to(viewport, egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd_to(viewport, egui::ViewportCommand::Focus);
        }
    }
}

fn visible_on_monitor(position: [i32; 2]) -> bool {
    // Test a point inside the title bar so a disconnected screen falls back to Windows placement.
    let point = POINT {
        x: position[0].saturating_add(32),
        y: position[1].saturating_add(12),
    };
    !unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) }.is_null()
}

fn centered_position(size: [f32; 2], scale: f32) -> [i32; 2] {
    let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    let mut info = unsafe { std::mem::zeroed::<MONITORINFO>() };
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let has_work_area = !monitor.is_null() && unsafe { GetMonitorInfoW(monitor, &mut info) } != 0;
    let window_size = [
        (size[0] * scale).round() as i32,
        (size[1] * scale).round() as i32,
    ];
    let work_area = if has_work_area {
        info.rcWork
    } else {
        RECT {
            left: 0,
            top: 0,
            right: window_size[0].saturating_add(80),
            bottom: window_size[1].saturating_add(80),
        }
    };
    let position = centered_position_in(work_area, window_size);
    if has_work_area {
        position
    } else {
        [
            position[0].saturating_add(40),
            position[1].saturating_add(40),
        ]
    }
}

fn centered_position_in(work_area: RECT, window_size: [i32; 2]) -> [i32; 2] {
    [
        work_area
            .left
            .saturating_add((work_area.right - work_area.left - window_size[0]).max(0) / 2),
        work_area
            .top
            .saturating_add((work_area.bottom - work_area.top - window_size[1]).max(0) / 2),
    ]
}

fn read_geometry(ctx: &egui::Context, prefs: &mut Preferences) {
    ctx.input(|input| {
        let viewport = input.viewport();
        if viewport.minimized == Some(true) {
            return;
        }
        if let Some(rect) = viewport.outer_rect {
            let pos = rect.min.to_vec2() * input.pixels_per_point;
            prefs.position = Some([pos.x.round() as i32, pos.y.round() as i32]);
        }
        if let Some(rect) = viewport.inner_rect {
            prefs.size[0] = rect.width().round();
            prefs.size[1] = rect.height().round();
        }
    });
}

fn window_level(pinned: bool) -> egui::WindowLevel {
    if pinned {
        egui::WindowLevel::AlwaysOnTop
    } else {
        egui::WindowLevel::Normal
    }
}

fn bytes(value: u64) -> String {
    if value < 1_073_741_824 {
        format!("{:.0} МиБ", value as f64 / 1_048_576.0)
    } else {
        format!("{:.1} ГиБ", value as f64 / 1_073_741_824.0)
    }
}

fn pinned_process_summary(snapshot: &Snapshot, name: &str) -> (usize, Option<f32>, u64) {
    let cpu_ready = !snapshot.by_cpu.is_empty();
    snapshot
        .by_memory
        .iter()
        .filter(|process| process.name.eq_ignore_ascii_case(name))
        .fold((0, None, 0), |(count, cpu, memory), process| {
            (
                count + 1,
                cpu_ready.then(|| cpu.unwrap_or(0.0) + process.cpu),
                memory + process.memory,
            )
        })
}

fn rate(value: Option<f64>) -> String {
    value.map_or_else(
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

fn show_cards(
    ui: &mut egui::Ui,
    data: &Snapshot,
    pinned: Option<&str>,
    alerts: &Mutex<crate::alerts::AlertManager>,
) {
    let adapter = data.hardware.gpus.iter().max_by(|a, b| {
        a.utilization
            .unwrap_or(-1.0)
            .total_cmp(&b.utilization.unwrap_or(-1.0))
            .then_with(|| a.dedicated.cmp(&b.dedicated))
    });
    let gpu_load = adapter.and_then(|gpu| gpu.utilization);
    let model = adapter.map_or_else(
        || "Адаптер не определён".into(),
        |gpu| {
            let [clock, _, _] = crate::hardware_ui::gpu_extra_readings(&data.hardware, &gpu.name);
            clock.map_or_else(
                || gpu.name.clone(),
                |(_, mhz)| format!("{mhz:.0} МГц · {}", gpu.name),
            )
        },
    );
    let video_memory = adapter
        .and_then(|gpu| gpu.dedicated)
        .map_or_else(|| "—".into(), bytes);
    let shared_memory = adapter.and_then(|gpu| gpu.shared).map_or_else(
        || "Занятая выделенная память".into(),
        |value| format!("Общая память · {}", bytes(value)),
    );
    let sensors = &data.hardware.sensors;
    let [cpu, gpu, disk, fan] =
        crate::hardware_ui::sensor_summary(crate::hardware_ui::readings(sensors));
    let hottest = [cpu, gpu, disk]
        .into_iter()
        .flatten()
        .max_by(|(_, a), (_, b)| a.total_cmp(b));
    let (temperature, temperature_source) = hottest.map_or_else(
        || {
            (
                "—".into(),
                match sensors {
                    Sensors::Offline => "LocalSensors не подключён",
                    Sensors::InvalidResponse => "Ошибка ответа LocalSensors",
                    Sensors::Online(_) => "Нет показаний температуры",
                }
                .into(),
            )
        },
        |(reading, value)| {
            (
                format!("{value:.0} °C"),
                format!("{} · {}", reading.device, reading.name),
            )
        },
    );
    let (fan_rpm, fan_name) = fan.map_or_else(
        || ("—".into(), "Нет показаний вентилятора".into()),
        |(reading, rpm)| {
            (
                format!("{rpm:.0} об/мин"),
                format!("{} · {}", reading.name, reading.device),
            )
        },
    );
    let (leader_vram, leader_name) = data
        .hardware
        .gpu_processes
        .iter()
        .filter_map(|(&pid, usage)| {
            usage
                .dedicated
                .filter(|&value| value > 0)
                .map(|value| (pid, value))
        })
        .max_by_key(|&(_, value)| value)
        .map_or_else(
            || ("—".into(), "Нет показаний по процессам".into()),
            |(pid, value)| {
                (
                    bytes(value),
                    crate::hardware_ui::gpu_process_name(&data.by_memory, pid),
                )
            },
        );
    let network = &data.networks;
    let rx = sum_rates(network.iter().filter_map(|adapter| adapter.received));
    let tx = sum_rates(network.iter().filter_map(|adapter| adapter.transmitted));
    let disks = &data.hardware.disks;
    let read = sum_rates(disks.iter().filter_map(|disk| disk.read));
    let write = sum_rates(disks.iter().filter_map(|disk| disk.write));
    let (process_cpu, process_details) = if let Some(name) = pinned {
        let (count, cpu, memory) = pinned_process_summary(data, name);
        let details = if count == 0 {
            format!("{name} · не запущен")
        } else {
            format!("RAM {} · {name}", bytes(memory))
        };
        (cpu, details)
    } else if let Some(process) = data.by_cpu.iter().find(|process| process.cpu > 0.0) {
        (
            Some(process.cpu),
            format!("RAM {} · {}", bytes(process.memory), process.name),
        )
    } else {
        (None, "Нет активных процессов".into())
    };
    let alerts = alerts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let warning = ["cpu", "ram", "gpu", "temperature:", "volume:", "storage:"]
        .map(|prefix| alerts.has_active_prefix(prefix));
    drop(alerts);
    let tiles = [
        (
            "Процессор",
            crate::percent(data.cpu),
            format!("{} логических процессоров", data.logical_cpus),
            data.cpu,
            theme::CPU,
            warning[0],
            Destination::History(HistoryMetric::Cpu),
        ),
        (
            "Оперативная память",
            crate::percent(data.memory_percent()),
            format!(
                "{} из {} занято",
                bytes(data.used_memory()),
                bytes(data.total_memory)
            ),
            data.memory_percent(),
            theme::RAM,
            warning[1],
            Destination::History(HistoryMetric::Ram),
        ),
        (
            "Видеокарта",
            crate::percent(gpu_load),
            model,
            gpu_load,
            theme::GPU,
            warning[2],
            Destination::Panel(Panel::Gpu),
        ),
        (
            "Видеопамять",
            video_memory,
            shared_memory,
            None,
            theme::GPU,
            false,
            Destination::Panel(Panel::Gpu),
        ),
        (
            "Температура",
            temperature,
            temperature_source,
            None,
            theme::TEMP,
            warning[3],
            Destination::Overview,
        ),
        (
            "Охлаждение",
            fan_rpm,
            fan_name,
            None,
            theme::TEMP,
            false,
            Destination::Overview,
        ),
        (
            "Сеть",
            rate(rx),
            rate(tx),
            None,
            theme::NETWORK,
            false,
            Destination::Panel(Panel::Network),
        ),
        (
            "Диски",
            rate(read),
            rate(write),
            None,
            theme::DISK,
            warning[4] || warning[5],
            Destination::Panel(Panel::DiskSpeeds),
        ),
        (
            "Лидер по VRAM",
            leader_vram,
            leader_name,
            None,
            theme::GPU,
            false,
            Destination::Panel(Panel::Processes),
        ),
        (
            if pinned.is_some() {
                "Мой процесс"
            } else {
                "Лидер по CPU"
            },
            crate::percent(process_cpu),
            process_details,
            process_cpu,
            theme::CPU,
            false,
            Destination::Panel(Panel::Processes),
        ),
    ];
    for (title, value, detail, load, accent, warning, destination) in tiles {
        let readout = match destination {
            Destination::Panel(Panel::Network) => {
                TileReadout::Pair([("Приём", &value), ("Отправка", &detail)])
            }
            Destination::Panel(Panel::DiskSpeeds) => {
                TileReadout::Pair([("Чтение", &value), ("Запись", &detail)])
            }
            _ => TileReadout::Single {
                value: &value,
                detail: &detail,
                load,
            },
        };
        widget_tile(
            ui,
            title,
            readout,
            if warning { theme::ALERT } else { accent },
            destination,
        );
    }
}

enum TileReadout<'a> {
    Single {
        value: &'a str,
        detail: &'a str,
        load: Option<f32>,
    },
    Pair([(&'a str, &'a str); 2]),
}

fn widget_tile(
    ui: &mut egui::Ui,
    title: &str,
    readout: TileReadout<'_>,
    color: egui::Color32,
    destination: Destination,
) {
    theme::card(0)
        .inner_margin(egui::Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(CARD_CONTENT_HEIGHT);
            ui.spacing_mut().item_spacing.y = 2.0;
            let heading = |ui: &mut egui::Ui| {
                destination.link(
                    ui,
                    egui::RichText::new(title).color(color).strong().size(13.0),
                )
            };
            match readout {
                TileReadout::Single {
                    value,
                    detail,
                    load,
                } => {
                    ui.horizontal(|ui| {
                        heading(ui);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            widget_number(ui, value, 20.0);
                        });
                    });
                    ui.add(
                        egui::Label::new(egui::RichText::new(detail).color(theme::MUTED))
                            .truncate(),
                    )
                    .on_hover_text(detail);
                    if load.is_some() {
                        theme::meter(ui, load, color);
                    }
                }
                TileReadout::Pair(rates) => {
                    heading(ui);
                    ui.columns(2, |columns| {
                        for (column, (label, value)) in columns.iter_mut().zip(rates) {
                            column.label(egui::RichText::new(label).color(theme::MUTED).size(11.0));
                            widget_number(column, value, 16.0);
                        }
                    });
                }
            }
        });
}

fn widget_number(ui: &mut egui::Ui, value: &str, size: f32) {
    let width_per_character = ui.available_width() / value.chars().count().max(1) as f32;
    let size = (width_per_character / 0.65).clamp(12.0, size);
    ui.add(egui::Label::new(egui::RichText::new(value).monospace().strong().size(size)).truncate())
        .on_hover_text(value);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::Process;

    #[test]
    fn card_height_is_equal_with_and_without_a_meter() {
        let ctx = egui::Context::default();
        let mut heights = Vec::new();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(245.0, 565.0),
                )),
                ..Default::default()
            },
            |ctx| {
                theme::apply(ctx);
                egui::CentralPanel::default().show(ctx, |ui| {
                    for load in [Some(60.0), None] {
                        let before = ui.next_widget_position().y;
                        widget_tile(
                            ui,
                            "Оперативная память",
                            TileReadout::Single {
                                value: "60.0%",
                                detail: &"Длинное имя процесса ".repeat(30),
                                load,
                            },
                            theme::RAM,
                            Destination::Overview,
                        );
                        heights.push(ui.next_widget_position().y - before);
                    }
                    let before = ui.next_widget_position().y;
                    widget_tile(
                        ui,
                        "Сеть",
                        TileReadout::Pair([("Приём", "125.0 МиБ/с"), ("Отправка", "3.2 КиБ/с")]),
                        theme::NETWORK,
                        Destination::Overview,
                    );
                    heights.push(ui.next_widget_position().y - before);
                });
            },
        );
        assert_eq!(heights[0], heights[1]);
        assert_eq!(heights[0], heights[2]);
        assert!((62.0..=73.0).contains(&heights[0]));
    }

    #[test]
    fn pinned_process_tracks_executable_name_across_instances() {
        let prefs = Preferences::from_value(&json!({"process_name": "Worker.exe"}));
        let name = prefs.process_name.as_deref().unwrap();
        let mut snapshot = Monitor::new().snapshot;
        snapshot.by_memory = vec![
            Process {
                name: "worker.EXE".into(),
                pid: "32".into(),
                cpu: 3.0,
                memory: 100,
            },
            Process {
                name: "Worker.exe".into(),
                pid: "64".into(),
                cpu: 5.0,
                memory: 200,
            },
            Process {
                name: "Other.exe".into(),
                pid: "16".into(),
                cpu: 20.0,
                memory: 900,
            },
        ];
        assert_eq!(pinned_process_summary(&snapshot, name), (2, None, 300));
        snapshot.by_cpu = snapshot.by_memory.clone();
        assert_eq!(pinned_process_summary(&snapshot, name), (2, Some(8.0), 300));
        snapshot.by_memory.retain(|process| process.pid == "16");
        assert_eq!(pinned_process_summary(&snapshot, name), (0, None, 0));
        snapshot.by_memory.push(Process {
            name: name.into(),
            pid: "128".into(),
            cpu: 2.0,
            memory: 80,
        });
        assert_eq!(pinned_process_summary(&snapshot, name), (1, Some(2.0), 80));
    }

    #[test]
    fn widget_link_sends_its_destination_once() {
        let ctx = egui::Context::default();
        let point = egui::pos2(16.0, 15.0);
        let button = |pressed| egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![egui::Event::PointerMoved(point)],
            vec![button(true)],
            vec![button(false)],
        ] {
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        Destination::Panel(Panel::DiskSpeeds).link(ui, "Диски".into());
                    });
                },
            );
        }
        assert!(matches!(
            Destination::take(&ctx),
            Some(Destination::Panel(Panel::DiskSpeeds))
        ));
        assert!(Destination::take(&ctx).is_none());
    }

    #[test]
    fn settings_preserve_pinned_process_and_negative_monitor_coordinates() {
        let prefs = Preferences::from_value(&json!({
            "layout_version": LAYOUT_VERSION,
            "process_name": "Worker.exe",
            "size": [310, 700],
            "position": [-1400, 80],
            "pinned": true
        }));
        assert_eq!(prefs.process_name.as_deref(), Some("Worker.exe"));
        assert_eq!(prefs.position, Some([-1400, 80]));
        assert_eq!(prefs.size, [310.0, 700.0]);
        assert!(prefs.pinned);
    }

    #[test]
    fn old_widget_migrates_to_vertical_cards_and_retains_position() {
        let prefs = Preferences::from_value(&json!({
            "layout_version":1, "size":[450,280], "compact_mode":true,
            "position":[20,30], "process_name":"Worker.exe", "pinned":true
        }));
        assert_eq!(prefs.size, DEFAULT_SIZE);
        assert_eq!(prefs.position, Some([20, 30]));
        assert_eq!(prefs.process_name.as_deref(), Some("Worker.exe"));
        assert!(prefs.pinned);
    }

    #[test]
    fn eight_card_widget_keeps_its_width_and_gains_room_for_new_cards() {
        let prefs = Preferences::from_value(&json!({
            "layout_version":2, "size":[260,590], "position":[20,30], "pinned":true
        }));
        assert_eq!(prefs.size, [260.0, DEFAULT_SIZE[1]]);
        assert_eq!(prefs.position, Some([20, 30]));
        assert!(prefs.pinned);
    }

    #[test]
    fn rate_sums_ignore_missing_adapters_but_keep_empty_as_missing() {
        assert_eq!(
            sum_rates([Some(8.0), None, Some(12.0)].into_iter().flatten()),
            Some(20.0)
        );
        assert_eq!(sum_rates([None, None].into_iter().flatten()), None);
    }

    #[test]
    fn reset_position_centers_the_widget_in_the_work_area() {
        let work_area = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        assert_eq!(centered_position_in(work_area, [320, 740]), [-1120, 170]);
    }

    #[test]
    fn reset_position_keeps_oversized_widget_at_work_area_origin() {
        let work_area = RECT {
            left: 0,
            top: 0,
            right: 800,
            bottom: 600,
        };
        assert_eq!(centered_position_in(work_area, [1000, 900]), [0, 0]);
    }
}
