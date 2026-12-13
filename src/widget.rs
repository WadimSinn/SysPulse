use crate::{
    HistoryMetric,
    game_mode::Frames,
    metrics::{Monitor, Process, SAMPLE_INTERVAL, Snapshot},
    sensors::{Reading, Sensors},
    settings::{Panel, WidgetSection},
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

const MIN_SIZE: [f32; 2] = [270.0, 520.0];
const COMPACT_MIN_SIZE: [f32; 2] = [270.0, 240.0];
const COMPACT_HEIGHT: f32 = 280.0;
const DEFAULT_SIZE: [f32; 2] = [340.0, 740.0];
const LAYOUT_VERSION: u64 = 1;
const UNINITIALIZED_LAYOUT: u8 = u8::MAX;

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
const CHOICES: [Metric; 5] = [
    Metric::Cpu,
    Metric::Ram,
    Metric::Gpu,
    Metric::Temperature,
    Metric::Fps,
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum Metric {
    Cpu,
    Ram,
    Gpu,
    Temperature,
    Fps,
    Sensor(String),
}

impl Metric {
    fn key(&self) -> String {
        match self {
            Self::Cpu => "CPU".into(),
            Self::Ram => "RAM".into(),
            Self::Gpu => "GPU".into(),
            Self::Temperature => "temperature".into(),
            Self::Fps => "FPS".into(),
            Self::Sensor(id) => format!("sensor:{id}"),
        }
    }

    fn label(&self, readings: &[Reading]) -> String {
        match self {
            Self::Temperature => "Макс. температура".into(),
            Self::Sensor(id) => readings
                .iter()
                .find(|reading| reading.id == *id)
                .map(|reading| reading.name.clone())
                .unwrap_or_else(|| format!("Нет датчика · {id}")),
            _ => self.key(),
        }
    }
}

#[derive(Clone, PartialEq)]
struct Preferences {
    metrics: [Metric; 2],
    process_name: Option<String>,
    size: [f32; 2],
    position: Option<[i32; 2]>,
    pinned: bool,
    compact_mode: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            metrics: [Metric::Cpu, Metric::Ram],
            process_name: None,
            size: DEFAULT_SIZE,
            position: None,
            pinned: false,
            compact_mode: false,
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
        for (index, selected) in prefs.metrics.iter_mut().enumerate() {
            let Some(key) = value["metrics"][index].as_str() else {
                continue;
            };
            if let Some(id) = key.strip_prefix("sensor:") {
                if !id.is_empty() {
                    *selected = Metric::Sensor(id.into());
                }
            } else if let Some(metric) = CHOICES.iter().find(|metric| key == metric.key()) {
                *selected = metric.clone();
            }
        }
        for (index, size) in prefs.size.iter_mut().enumerate() {
            if let Some(value) = value["size"][index].as_f64() {
                *size = (value as f32).clamp(MIN_SIZE[index], 4_000.0);
            }
        }
        if value["layout_version"].as_u64() != Some(LAYOUT_VERSION) {
            prefs.size[1] = prefs.size[1].max(DEFAULT_SIZE[1]);
        }
        let coordinate = |index: usize| i32::try_from(value["position"][index].as_i64()?).ok();
        prefs.position = coordinate(0).zip(coordinate(1)).map(|(x, y)| [x, y]);
        prefs.pinned = value["pinned"].as_bool().unwrap_or_default();
        prefs.compact_mode = value["compact_mode"].as_bool().unwrap_or_default();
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
            "metrics": self.metrics.iter().map(Metric::key).collect::<Vec<_>>(),
            "process_name": self.process_name,
            "size": self.size,
            "position": self.position,
            "pinned": self.pinned,
            "compact_mode": self.compact_mode,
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
    layout_mode: Arc<AtomicU8>,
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
            layout_mode: Arc::new(AtomicU8::new(UNINITIALIZED_LAYOUT)),
            pinned_mode: Arc::new(AtomicU8::new(UNINITIALIZED_LAYOUT)),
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
        self.state.lock().unwrap().save(true);
    }
}

impl Widget {
    pub fn pinned_process(&self) -> Option<String> {
        self.state.lock().unwrap().prefs.process_name.clone()
    }

    pub fn set_pinned_process(&self, ctx: &egui::Context, name: Option<String>) {
        let mut state = self.state.lock().unwrap();
        let mut prefs = state.prefs.clone();
        prefs.process_name = name;
        state.update(prefs);
        state.save(true);
        ctx.request_repaint_of(egui::ViewportId::from_hash_of((
            "syspulse-widget",
            self.generation,
        )));
    }

    pub fn show_settings(&mut self, ui: &mut egui::Ui, sensors: &Sensors) {
        let mut state = self.state.lock().unwrap();
        let mut prefs = state.prefs.clone();
        let readings = match sensors {
            Sensors::Online(readings) => readings.as_slice(),
            Sensors::Offline | Sensors::InvalidResponse => &[],
        };
        ui.heading("Виджет");
        let mut changed = ui
            .checkbox(&mut prefs.compact_mode, "Компактный режим")
            .changed();
        ui.label("Показывает две выбранные карточки без сводки активности.");
        for (index, selected) in prefs.metrics.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                ui.label(format!("Показатель {}", index + 1));
                egui::ComboBox::from_id_salt(("settings-widget-metric", index))
                    .selected_text(selected.label(readings))
                    .show_ui(ui, |ui| {
                        for metric in CHOICES {
                            changed |= ui
                                .selectable_value(selected, metric.clone(), metric.label(readings))
                                .changed();
                        }
                        let summary = crate::hardware_ui::sensor_summary(readings);
                        for (reading, _) in summary.into_iter().flatten() {
                            let metric = Metric::Sensor(reading.id.clone());
                            let label = format!("{} · {}", reading.device, reading.name);
                            changed |= ui
                                .selectable_value(selected, metric, label)
                                .on_hover_text(format!("{} · {}", reading.kind, reading.id))
                                .changed();
                        }
                    });
            });
        }
        changed |= ui.checkbox(&mut prefs.pinned, "Поверх окон").changed();
        if changed {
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
        frames: Option<Arc<Mutex<Frames>>>,
        summary_order: Vec<WidgetSection>,
        hidden_summary_sections: Vec<WidgetSection>,
    ) {
        let closed = Arc::clone(&self.closed);
        let return_to_screen = Arc::clone(&self.return_to_screen);
        let layout_mode = Arc::clone(&self.layout_mode);
        let pinned_mode = Arc::clone(&self.pinned_mode);
        let state = Arc::clone(&self.state);
        let monitor = Arc::clone(monitor);
        let prefs = state.lock().unwrap().prefs.clone();
        let compact_mode = prefs.compact_mode;
        let window_size = widget_window_size(prefs.size, compact_mode);
        let min_size = if compact_mode {
            COMPACT_MIN_SIZE
        } else {
            MIN_SIZE
        };
        let (size, placed) = self
            .placement
            .get_or_insert_with(|| (window_size, Arc::default()));
        let placed = Arc::clone(placed);
        let viewport = egui::ViewportId::from_hash_of(("syspulse-widget", self.generation));
        let restoring = return_to_screen.load(Ordering::Relaxed);
        ctx.show_viewport_deferred(
            viewport,
            egui::ViewportBuilder::default()
                .with_title("SysPulse — виджет")
                .with_icon(theme::pulse_icon())
                .with_inner_size(*size)
                .with_min_inner_size(min_size)
                .with_maximize_button(false)
                .with_visible(true)
                .with_window_level(window_level(prefs.pinned)),
            move |ctx, _| {
                if ctx.input(|input| input.viewport().close_requested()) {
                    let mut state = state.lock().unwrap();
                    let mut prefs = state.prefs.clone();
                    read_geometry(ctx, &mut prefs, compact_mode);
                    state.update(prefs);
                    state.save(true);
                    closed.store(true, Ordering::Relaxed);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    ctx.request_repaint_of(egui::ViewportId::ROOT);
                    return;
                }
                ctx.request_repaint_after(SAMPLE_INTERVAL);
                let mut prefs = state.lock().unwrap().prefs.clone();
                let previous_layout = layout_mode.swap(compact_mode as u8, Ordering::Relaxed);
                let layout_changed = previous_layout != UNINITIALIZED_LAYOUT
                    && previous_layout != compact_mode as u8;
                if layout_changed {
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                        widget_window_size(prefs.size, compact_mode).into(),
                    ));
                }
                let previous_pinned = pinned_mode.swap(prefs.pinned as u8, Ordering::Relaxed);
                if previous_pinned != UNINITIALIZED_LAYOUT && previous_pinned != prefs.pinned as u8
                {
                    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(window_level(
                        prefs.pinned,
                    )));
                }
                if return_to_screen.swap(false, Ordering::Relaxed) {
                    let scale = ctx.pixels_per_point();
                    let position =
                        centered_position(widget_window_size(prefs.size, compact_mode), scale);
                    prefs.position = Some(position);
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                        position[0] as f32 / scale,
                        position[1] as f32 / scale,
                    )));
                    placed.store(false, Ordering::Relaxed);
                } else if layout_changed {
                    placed.store(true, Ordering::Relaxed);
                } else if placed.swap(true, Ordering::Relaxed) {
                    read_geometry(ctx, &mut prefs, compact_mode);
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
                            let monitor = monitor.lock().unwrap();
                            let frame_info = frames.as_ref().and_then(|frames| {
                                let frames = frames.lock().unwrap();
                                frames
                                    .is_active()
                                    .then(|| (frames.fps(), frames.last_frame_age()))
                            });
                            let dense_metrics = compact_mode && prefs.process_name.is_some();
                            for metric in &prefs.metrics {
                                metric_card(
                                    ui,
                                    metric,
                                    &monitor.snapshot,
                                    frame_info,
                                    dense_metrics,
                                );
                            }
                            if let Some(name) = &prefs.process_name {
                                pinned_process_card(ui, &monitor.snapshot, name);
                            }
                            if !compact_mode {
                                show_activity(
                                    ui,
                                    &monitor,
                                    &summary_order,
                                    &hidden_summary_sections,
                                );
                            }
                            if state.lock().unwrap().save_failed {
                                ui.colored_label(theme::MUTED, "Настройки виджета не сохранены");
                            }
                        });
                    });
                let mut state = state.lock().unwrap();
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

fn widget_window_size(saved_size: [f32; 2], compact_mode: bool) -> [f32; 2] {
    if compact_mode {
        [saved_size[0], COMPACT_HEIGHT]
    } else {
        saved_size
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

fn read_geometry(ctx: &egui::Context, prefs: &mut Preferences, compact_mode: bool) {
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
            if !compact_mode {
                prefs.size[1] = rect.height().round();
            }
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

fn accent(metric: &Metric) -> egui::Color32 {
    match metric {
        Metric::Cpu => theme::CPU,
        Metric::Ram => theme::RAM,
        Metric::Gpu => theme::GPU,
        Metric::Temperature => theme::TEMP,
        Metric::Fps => theme::NETWORK,
        Metric::Sensor(_) => theme::TEMP,
    }
}

fn metric_card(
    ui: &mut egui::Ui,
    metric: &Metric,
    data: &Snapshot,
    frame_info: Option<(Option<f64>, Option<Duration>)>,
    dense: bool,
) {
    let accent = accent(metric);
    let sensors = &data.hardware.sensors;
    let sensors_checked_at = data.hardware.sensors_checked_at;
    let (fps, last_frame_age) = frame_info.unwrap_or_default();
    let frames_active = frame_info.is_some();
    theme::card(9).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.set_min_height(if dense { 78.0 } else { 87.0 });
        let readings = match sensors {
            Sensors::Online(readings) => readings.as_slice(),
            Sensors::Offline | Sensors::InvalidResponse => &[],
        };
        let sensor_reading = match metric {
            Metric::Sensor(id) => readings.iter().find(|reading| reading.id == *id),
            _ => None,
        };
        let percent = match metric {
            Metric::Cpu => data.cpu,
            Metric::Ram => data.memory_percent(),
            Metric::Gpu => data
                .hardware
                .gpus
                .iter()
                .filter_map(|gpu| gpu.utilization)
                .reduce(f32::max),
            _ => None,
        };
        let hottest = matches!(metric, Metric::Temperature)
            .then(|| hottest_sensor(sensors))
            .flatten();
        let text = match metric {
            Metric::Temperature => hottest.map(|(_, value)| format!("{value:.0} °C")),
            Metric::Fps => fps.map(|value| format!("{value:.1} FPS")),
            Metric::Sensor(_) => sensor_reading.map(|reading| reading.value.clone()),
            _ => percent.map(|value| format!("{value:.1}%")),
        };
        let details = match metric {
            Metric::Cpu => format!("{} логических процессоров", data.logical_cpus),
            Metric::Ram => format!(
                "{} из {} · доступно {}",
                bytes(data.used_memory()),
                bytes(data.total_memory),
                bytes(data.available_memory)
            ),
            Metric::Gpu => "Максимальная загрузка движка среди адаптеров".into(),
            Metric::Temperature => hottest.map_or_else(
                || {
                    format!(
                        "{} · {}",
                        sensor_state_message(sensors, None),
                        elapsed_label(sensors_checked_at)
                    )
                },
                |(reading, _)| {
                    format!(
                        "{} · {} · {}",
                        reading.device,
                        reading.name,
                        elapsed_label(sensors_checked_at)
                    )
                },
            ),
            Metric::Fps => match (fps, frames_active, last_frame_age) {
                (Some(_), true, Some(age)) => {
                    format!("Захват активен · кадр {}", duration_label(age))
                }
                (Some(_), true, None) => "Захват активен".into(),
                (_, false, _) => "Захват FPS не активен".into(),
                (None, true, Some(age)) => {
                    format!("Кадры не обновлялись · {}", duration_label(age))
                }
                (None, true, None) => "Захват активен · ожидание первого кадра".into(),
            },
            Metric::Sensor(id) => sensor_reading.map_or_else(
                || {
                    format!(
                        "{} · {}",
                        sensor_state_message(sensors, Some(id)),
                        elapsed_label(sensors_checked_at)
                    )
                },
                |reading| {
                    format!(
                        "{} · {} · {}",
                        reading.device,
                        reading.kind,
                        elapsed_label(sensors_checked_at)
                    )
                },
            ),
        };
        let label = metric.label(readings);
        let title = egui::RichText::new(&label)
            .color(accent)
            .strong()
            .size(13.0);
        let destination = match metric {
            Metric::Cpu => Some(Destination::History(HistoryMetric::Cpu)),
            Metric::Ram => Some(Destination::History(HistoryMetric::Ram)),
            Metric::Gpu => Some(Destination::Panel(Panel::Gpu)),
            Metric::Temperature | Metric::Sensor(_) => Some(Destination::Overview),
            Metric::Fps => None,
        };
        if let Some(destination) = destination {
            ui.scope(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                destination.link(ui, title);
            });
        } else {
            ui.add(egui::Label::new(title).truncate())
                .on_hover_text(label);
        }
        ui.label(
            egui::RichText::new(text.unwrap_or_else(|| "—".into()))
                .color(accent)
                .monospace()
                .strong()
                .size(25.0),
        );
        detail_line(ui, details);
        theme::meter(ui, percent, accent);
    });
}

fn hottest_sensor(sensors: &Sensors) -> Option<(&crate::sensors::Reading, f32)> {
    let [cpu, gpu, disk, _] =
        crate::hardware_ui::sensor_summary(crate::hardware_ui::readings(sensors));
    [cpu, gpu, disk]
        .into_iter()
        .flatten()
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
}

fn detail_line(ui: &mut egui::Ui, details: String) {
    ui.add(egui::Label::new(egui::RichText::new(&details).color(theme::MUTED)).truncate())
        .on_hover_text(details);
}

fn sensor_state_message(sensors: &Sensors, selected_id: Option<&str>) -> &'static str {
    match sensors {
        Sensors::Offline => "LocalSensors не подключён",
        Sensors::InvalidResponse => "Ошибка ответа LocalSensors",
        Sensors::Online(readings) => match selected_id {
            Some(id) if readings.iter().any(|reading| reading.id == id) => "Датчик доступен",
            Some(_) => "Выбранный датчик отсутствует в ответе",
            None if crate::sensors::highest_temperature(sensors).is_some() => {
                "Датчики температуры доступны"
            }
            None => "Температура не поступает",
        },
    }
}

fn elapsed_label(checked_at: Option<Instant>) -> String {
    checked_at.map_or_else(
        || "проверка ещё не выполнялась".into(),
        |checked_at| format!("проверено {}", duration_label(checked_at.elapsed())),
    )
}

fn duration_label(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds == 0 {
        "только что".into()
    } else if seconds < 60 {
        format!("{seconds} с назад")
    } else if seconds < 3_600 {
        format!("{} мин назад", seconds / 60)
    } else {
        format!("{} ч назад", seconds / 3_600)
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

fn pinned_process_card(ui: &mut egui::Ui, snapshot: &Snapshot, name: &str) {
    let (count, cpu, memory) = pinned_process_summary(snapshot, name);
    let details = if count == 0 {
        if snapshot.by_memory.is_empty() {
            "Подготовка измерений…".into()
        } else {
            "Процесс сейчас не запущен".into()
        }
    } else {
        format!(
            "CPU {} · RAM {} · экз. {}",
            crate::percent(cpu),
            bytes(memory),
            count
        )
    };
    theme::card(8).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
        Destination::Panel(Panel::Processes).link(ui, egui::RichText::new(name).strong());
        detail_line(ui, details);
    });
}

fn show_activity(
    ui: &mut egui::Ui,
    monitor: &Monitor,
    order: &[WidgetSection],
    hidden: &[WidgetSection],
) {
    let snapshot = &monitor.snapshot;
    if order.iter().all(|section| hidden.contains(section)) {
        return;
    }
    theme::card(8).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            egui::RichText::new("Активность")
                .color(theme::MUTED)
                .strong()
                .size(14.0),
        );
        for section in order.iter().filter(|section| !hidden.contains(section)) {
            match section {
                WidgetSection::Gpu => {
                    let adapter = snapshot.hardware.gpus.iter().max_by(|a, b| {
                        a.utilization
                            .unwrap_or(-1.0)
                            .total_cmp(&b.utilization.unwrap_or(-1.0))
                            .then_with(|| a.dedicated.cmp(&b.dedicated))
                    });
                    status_row(
                        ui,
                        Destination::Panel(Panel::Gpu),
                        "Видеокарта",
                        adapter
                            .and_then(|gpu| gpu.utilization)
                            .map_or_else(|| "—".into(), |load| format!("{load:.1}%")),
                        adapter.map_or_else(
                            || "Нет данных об адаптерах".into(),
                            |gpu| {
                                let memory = gpu.dedicated.map_or_else(|| "—".into(), bytes);
                                format!("Видеопамять {memory} · {}", gpu.name)
                            },
                        ),
                        theme::GPU,
                    );
                }
                WidgetSection::GpuLeader => {
                    if let Some((pid, size)) = snapshot
                        .hardware
                        .gpu_processes
                        .iter()
                        .filter_map(|(&pid, usage)| {
                            usage
                                .dedicated
                                .filter(|&size| size > 0)
                                .map(|size| (pid, size))
                        })
                        .max_by_key(|&(_, size)| size)
                    {
                        let process =
                            crate::hardware_ui::gpu_process_name(&snapshot.by_memory, pid);
                        status_row(
                            ui,
                            Destination::Panel(Panel::Gpu),
                            "Лидер VRAM",
                            bytes(size),
                            process,
                            theme::GPU,
                        );
                    }
                }
                WidgetSection::Network => status_row(
                    ui,
                    Destination::Panel(Panel::Network),
                    "Сеть",
                    format!(
                        "↓ {}  ↑ {}",
                        rate(sum_rates(
                            snapshot
                                .networks
                                .iter()
                                .filter_map(|network| network.received)
                        )),
                        rate(sum_rates(
                            snapshot
                                .networks
                                .iter()
                                .filter_map(|network| network.transmitted)
                        ))
                    ),
                    String::new(),
                    theme::NETWORK,
                ),
                WidgetSection::Disks => {
                    let disk_read =
                        sum_rates(snapshot.hardware.disks.iter().filter_map(|disk| disk.read));
                    let disk_write =
                        sum_rates(snapshot.hardware.disks.iter().filter_map(|disk| disk.write));
                    status_row(
                        ui,
                        Destination::Panel(Panel::DiskSpeeds),
                        "Диски",
                        format!("Чт {}  Зап {}", rate(disk_read), rate(disk_write)),
                        String::new(),
                        theme::DISK,
                    );
                }
                WidgetSection::Temperature => {
                    let sensors = &snapshot.hardware.sensors;
                    let hottest = hottest_sensor(sensors);
                    status_row(
                        ui,
                        Destination::Overview,
                        "Температура",
                        hottest.map_or_else(|| "—".into(), |(_, value)| format!("{value:.0} °C")),
                        hottest.map_or_else(
                            || sensor_state_message(sensors, None).into(),
                            |(reading, _)| format!("{} · {}", reading.device, reading.name),
                        ),
                        theme::TEMP,
                    );
                }
                WidgetSection::Processes => {
                    Destination::Panel(Panel::Processes).link(
                        ui,
                        egui::RichText::new("Топ процессов")
                            .color(theme::MUTED)
                            .strong()
                            .size(14.0),
                    );
                    let cpu_process = snapshot.by_cpu.first();
                    process_summary_card(
                        ui,
                        "CPU",
                        cpu_process.map(|process| format!("{:.1}%", process.cpu)),
                        cpu_process,
                        theme::CPU,
                    );
                    let memory_process = snapshot.by_memory.first();
                    process_summary_card(
                        ui,
                        "ПАМЯТЬ",
                        memory_process.map(|process| bytes(process.memory)),
                        memory_process,
                        theme::RAM,
                    );
                }
                WidgetSection::FreeSpace => volume_summary_card(ui, snapshot),
            }
        }
    });
}

fn process_summary_card(
    ui: &mut egui::Ui,
    title: &str,
    value: Option<String>,
    process: Option<&Process>,
    accent: egui::Color32,
) {
    theme::card(8).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.colored_label(accent, egui::RichText::new(title).strong().size(11.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(value.unwrap_or_else(|| "Нет данных".into()))
                        .color(accent)
                        .monospace()
                        .strong()
                        .size(12.0),
                );
            });
        });
        if let Some(process) = process {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!("{} · PID {}", process.name, process.pid))
                        .color(theme::MUTED),
                )
                .truncate(),
            )
            .on_hover_text(&process.name);
        }
    });
}

fn volume_summary_card(ui: &mut egui::Ui, snapshot: &Snapshot) {
    theme::card(8).show(ui, |ui| {
        ui.set_width(ui.available_width());
        Destination::Panel(Panel::Volumes).link(
            ui,
            egui::RichText::new("Свободное место")
                .color(theme::MUTED)
                .strong()
                .size(11.0),
        );
        if snapshot.volumes.is_empty() {
            ui.colored_label(theme::MUTED, "Нет данных о томах");
            return;
        }
        for volume in &snapshot.volumes {
            ui.horizontal(|ui| {
                ui.strong(&volume.mount);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.colored_label(
                        theme::MUTED,
                        format!("{} / {}", bytes(volume.free), bytes(volume.total)),
                    );
                });
            });
            let used = (volume.total != 0).then(|| {
                100.0 * volume.total.saturating_sub(volume.free) as f32 / volume.total as f32
            });
            theme::meter(ui, used, theme::DISK);
        }
    });
}

fn sum_rates(values: impl Iterator<Item = f64>) -> Option<f64> {
    let mut total = 0.0;
    let mut any = false;
    for value in values {
        total += value;
        any = true;
    }
    any.then_some(total)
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

fn status_row(
    ui: &mut egui::Ui,
    destination: Destination,
    title: &str,
    value: String,
    details: String,
    accent: egui::Color32,
) {
    ui.horizontal(|ui| {
        destination.link(
            ui,
            egui::RichText::new(title).color(accent).strong().size(12.0),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(egui::RichText::new(&value).monospace().strong()).truncate())
                .on_hover_text(&value);
        });
    });
    if !details.is_empty() {
        detail_line(ui, details);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn settings_preserve_selection_and_negative_monitor_coordinates() {
        let prefs = Preferences::from_value(&json!({
            "layout_version": 1,
            "metrics": ["GPU", "FPS"], "size": [415, 540], "position": [-1400, 80],
            "pinned": true, "compact_mode": true
        }));
        assert!(prefs.metrics == [Metric::Gpu, Metric::Fps]);
        assert_eq!(prefs.position, Some([-1400, 80]));
        assert_eq!(prefs.size, [415.0, 540.0]);
        assert!(prefs.pinned);
        assert!(prefs.compact_mode);
    }

    #[test]
    fn selected_sensor_id_survives_when_the_sensor_is_unavailable() {
        let prefs = Preferences::from_value(&json!({
            "metrics": ["sensor:/gpu/temperature/1", "FPS"]
        }));
        assert_eq!(
            prefs.metrics[0],
            Metric::Sensor("/gpu/temperature/1".into())
        );
        assert_eq!(
            prefs.metrics[0].label(&[]),
            "Нет датчика · /gpu/temperature/1"
        );
    }

    #[test]
    fn sensor_status_distinguishes_offline_provider_from_missing_sensor() {
        assert_eq!(
            sensor_state_message(&Sensors::Offline, Some("/gpu/temp/1")),
            "LocalSensors не подключён"
        );
        assert_eq!(
            sensor_state_message(&Sensors::Online(Vec::new()), Some("/gpu/temp/1")),
            "Выбранный датчик отсутствует в ответе"
        );
        assert_eq!(
            sensor_state_message(&Sensors::InvalidResponse, None),
            "Ошибка ответа LocalSensors"
        );
    }

    #[test]
    fn elapsed_status_uses_readable_units() {
        assert_eq!(duration_label(Duration::ZERO), "только что");
        assert_eq!(duration_label(Duration::from_secs(125)), "2 мин назад");
    }

    #[test]
    fn old_widget_settings_migrate_to_a_tall_layout() {
        let prefs = Preferences::from_value(&json!({
            "metrics": ["CPU", "RAM"], "size": [360, 240]
        }));
        assert_eq!(prefs.size, [360.0, DEFAULT_SIZE[1]]);
        assert!(!prefs.compact_mode);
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

    #[test]
    fn compact_mode_uses_a_short_window_without_changing_saved_height() {
        let saved_size = [360.0, 740.0];
        assert_eq!(
            widget_window_size(saved_size, true),
            [360.0, COMPACT_HEIGHT]
        );
        assert_eq!(widget_window_size(saved_size, false), saved_size);
    }
}
