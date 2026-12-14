use crate::{metrics::Volume, settings::Settings, storage_health::StorageWarning, theme};
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW,
    RegSetValueExW,
};
use winrt_toast::{Toast, ToastManager};

const APP_ID: &str = "SysPulse.Desktop";
const NOTIFICATION_DELAY: Duration = Duration::from_secs(30);
const RETRY_DELAY: Duration = Duration::from_secs(60);
const SNOOZE_DURATION: Duration = Duration::from_secs(15 * 60);
const HIGH_HYSTERESIS: f32 = 5.0;
const FREE_SPACE_HYSTERESIS: f64 = 2.0;
const MAX_HISTORY: usize = 100;
const MAX_VISIBLE_HISTORY: usize = 20;

#[derive(Default)]
pub struct ResourceMetrics {
    pub cpu: Option<f32>,
    pub ram: Option<f32>,
    pub gpu: Option<f32>,
    pub temperatures: Vec<(String, Temperature)>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Temperature {
    pub device: String,
    pub sensor: String,
    pub celsius: f32,
}

#[derive(Clone)]
struct Alert {
    key: String,
    title: String,
    message: String,
    acknowledged: bool,
    temperature: Option<Temperature>,
}

#[derive(Clone, Serialize, Deserialize)]
struct AlertEvent {
    key: String,
    title: String,
    message: String,
    started_ms: u64,
    resolved_ms: Option<u64>,
    acknowledged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    peak_temperature: Option<Temperature>,
}

pub struct AlertManager {
    active_since: HashMap<String, Instant>,
    notified: HashSet<String>,
    last_attempt: HashMap<String, Instant>,
    notification_error: Option<String>,
    history_error: Option<String>,
    active: Vec<Alert>,
    history: VecDeque<AlertEvent>,
    history_path: Option<PathBuf>,
    snoozed_until: Option<Instant>,
}

impl Default for AlertManager {
    fn default() -> Self {
        let (history, history_path, history_error) = load_history();
        Self {
            active_since: HashMap::new(),
            notified: HashSet::new(),
            last_attempt: HashMap::new(),
            notification_error: None,
            history_error,
            active: Vec::new(),
            history,
            history_path,
            snoozed_until: None,
        }
    }
}

impl AlertManager {
    pub(crate) fn has_active_prefix(&self, prefix: &str) -> bool {
        self.active
            .iter()
            .any(|alert| alert.key.starts_with(prefix))
    }

    pub fn has_active(&self) -> bool {
        !self.active.is_empty()
    }

    pub fn update(
        &mut self,
        metrics: ResourceMetrics,
        volumes: &[Volume],
        storage_warnings: &[StorageWarning],
        settings: &Settings,
        now: Instant,
    ) {
        let mut active = Vec::new();
        add_high_alert(
            self,
            &mut active,
            "cpu",
            "Высокая загрузка CPU",
            metrics.cpu,
            85.0,
            "%",
        );
        add_high_alert(
            self,
            &mut active,
            "ram",
            "Высокая загрузка RAM",
            metrics.ram,
            90.0,
            "%",
        );
        add_high_alert(
            self,
            &mut active,
            "gpu",
            "Высокая загрузка GPU",
            metrics.gpu,
            90.0,
            "%",
        );
        for (id, reading) in metrics.temperatures {
            let key = format!("temperature:{id}");
            let threshold = 85.0;
            if reading.celsius >= high_limit(self, &key, threshold) {
                active.push(Alert {
                    key,
                    title: "Высокая температура".into(),
                    message: format!(
                        "{} · {} · {:.1} °C · порог {threshold:.0} °C",
                        reading.device, reading.sensor, reading.celsius
                    ),
                    acknowledged: false,
                    temperature: Some(reading),
                });
            }
        }

        for volume in volumes {
            if volume.total == 0 {
                continue;
            }
            let free_percent = volume.free as f64 / volume.total as f64 * 100.0;
            let key = format!("volume:{}", volume.mount);
            let threshold = 10.0_f64;
            let clear_threshold = threshold + FREE_SPACE_HYSTERESIS;
            let limit = if self.active_since.contains_key(&key) {
                clear_threshold
            } else {
                threshold
            };
            if free_percent <= limit {
                active.push(Alert {
                    key,
                    title: "Мало свободного места".into(),
                    message: format!(
                        "{}: {:.1}% свободно ({} из {})",
                        volume.mount,
                        free_percent,
                        crate::gib(volume.free),
                        crate::gib(volume.total)
                    ),
                    acknowledged: false,
                    temperature: None,
                });
            }
        }
        active.extend(storage_warnings.iter().map(|warning| Alert {
            key: warning.key.clone(),
            title: warning.title.clone(),
            message: warning.message.clone(),
            acknowledged: false,
            temperature: None,
        }));

        self.reconcile(active, settings, now);
    }

    fn reconcile(&mut self, mut active: Vec<Alert>, settings: &Settings, now: Instant) {
        let active_keys: HashSet<_> = active.iter().map(|alert| alert.key.clone()).collect();
        let mut history_changed = false;
        for alert in &active {
            if self.active_since.contains_key(&alert.key) {
                if let Some(reading) = &alert.temperature
                    && let Some(event) = self
                        .history
                        .iter_mut()
                        .rev()
                        .find(|event| event.key == alert.key && event.resolved_ms.is_none())
                    && event
                        .peak_temperature
                        .as_ref()
                        .is_none_or(|peak| reading.celsius > peak.celsius)
                {
                    event.peak_temperature = Some(reading.clone());
                    history_changed = true;
                }
                continue;
            }
            self.active_since.insert(alert.key.clone(), now);
            self.history.push_back(AlertEvent {
                key: alert.key.clone(),
                title: alert.title.clone(),
                message: alert.message.clone(),
                started_ms: unix_time_ms(),
                resolved_ms: None,
                acknowledged: false,
                peak_temperature: alert.temperature.clone(),
            });
            history_changed = true;
        }

        let cleared: Vec<_> = self
            .active_since
            .keys()
            .filter(|key| !active_keys.contains(*key))
            .cloned()
            .collect();
        for key in cleared {
            self.active_since.remove(&key);
            self.notified.remove(&key);
            self.last_attempt.remove(&key);
            if let Some(event) = self
                .history
                .iter_mut()
                .rev()
                .find(|event| event.key == key && event.resolved_ms.is_none())
            {
                event.resolved_ms = Some(unix_time_ms());
                history_changed = true;
            }
        }
        while self.history.len() > MAX_HISTORY {
            self.history.pop_front();
        }
        if history_changed {
            self.persist_history();
        }

        for alert in &mut active {
            alert.acknowledged = self
                .history
                .iter()
                .rev()
                .find(|event| event.key == alert.key && event.resolved_ms.is_none())
                .is_some_and(|event| event.acknowledged);
        }

        if active.is_empty() || !settings.notifications_enabled {
            self.notification_error = None;
        }
        for alert in &active {
            let started = *self.active_since.get(&alert.key).unwrap_or(&now);
            let snoozed = self.snoozed_until.is_some_and(|until| now < until);
            if !settings.notifications_enabled
                || alert.acknowledged
                || snoozed
                || now.duration_since(started) < NOTIFICATION_DELAY
                || self.notified.contains(&alert.key)
                || self
                    .last_attempt
                    .get(&alert.key)
                    .is_some_and(|last| now.duration_since(*last) < RETRY_DELAY)
            {
                continue;
            }
            self.last_attempt.insert(alert.key.clone(), now);
            let message = alert_message(alert, now.saturating_duration_since(started));
            match show_notification(&alert.title, &message) {
                Ok(()) => {
                    self.notified.insert(alert.key.clone());
                    self.notification_error = None;
                }
                Err(error) => self.notification_error = Some(error),
            }
        }
        self.active = active;
    }

    pub fn acknowledge(&mut self, key: &str) {
        let changed = self
            .history
            .iter_mut()
            .rev()
            .find(|event| event.key == key && event.resolved_ms.is_none())
            .is_some_and(|event| {
                if event.acknowledged {
                    false
                } else {
                    event.acknowledged = true;
                    true
                }
            });
        if changed {
            if let Some(alert) = self.active.iter_mut().find(|alert| alert.key == key) {
                alert.acknowledged = true;
            }
            self.persist_history();
        }
    }

    pub fn snooze_notifications(&mut self, now: Instant) {
        self.snoozed_until = Some(now + SNOOZE_DURATION);
    }

    pub fn resume_notifications(&mut self) {
        self.snoozed_until = None;
    }

    #[cfg(test)]
    fn without_history() -> Self {
        Self {
            active_since: HashMap::new(),
            notified: HashSet::new(),
            last_attempt: HashMap::new(),
            notification_error: None,
            history_error: None,
            active: Vec::new(),
            history: VecDeque::new(),
            history_path: None,
            snoozed_until: None,
        }
    }

    fn persist_history(&mut self) {
        let Some(path) = self.history_path.as_deref() else {
            return;
        };
        let result = write_history(path, &self.history);
        self.history_error = result.err().map(|error| error.to_string());
    }
}

fn add_high_alert(
    manager: &AlertManager,
    active: &mut Vec<Alert>,
    key: &str,
    title: &str,
    value: Option<f32>,
    threshold: f32,
    unit: &str,
) {
    let Some(value) = value else {
        return;
    };
    if value >= high_limit(manager, key, threshold) {
        active.push(Alert {
            key: key.into(),
            title: title.into(),
            message: format!("{value:.1}{unit} · порог {threshold:.0}{unit}"),
            acknowledged: false,
            temperature: None,
        });
    }
}

fn high_limit(manager: &AlertManager, key: &str, threshold: f32) -> f32 {
    if manager.active_since.contains_key(key) {
        (threshold - HIGH_HYSTERESIS).max(0.0)
    } else {
        threshold
    }
}

fn alert_message(alert: &Alert, elapsed: Duration) -> String {
    if alert.temperature.is_some() {
        format!("{} · активно {} с", alert.message, elapsed.as_secs())
    } else {
        alert.message.clone()
    }
}

fn load_history() -> (VecDeque<AlertEvent>, Option<PathBuf>, Option<String>) {
    let Some(path) = history_path() else {
        return (
            VecDeque::new(),
            None,
            Some("LOCALAPPDATA не задан; история предупреждений не сохраняется".into()),
        );
    };
    match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<VecDeque<AlertEvent>>(&bytes) {
            Ok(mut history) => {
                while history.len() > MAX_HISTORY {
                    history.pop_front();
                }
                (history, Some(path), None)
            }
            Err(error) => (
                VecDeque::new(),
                Some(path),
                Some(format!("История предупреждений не прочитана: {error}")),
            ),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            (VecDeque::new(), Some(path), None)
        }
        Err(error) => (
            VecDeque::new(),
            Some(path),
            Some(format!("История предупреждений не прочитана: {error}")),
        ),
    }
}

fn history_path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("SysPulse/alerts.json"))
}

fn write_history(path: &Path, history: &VecDeque<AlertEvent>) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "Нет каталога истории")
    })?;
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_extension("json.tmp");
    let result = (|| {
        let mut file = std::fs::File::create(&temporary)?;
        serde_json::to_writer_pretty(&mut file, history).map_err(std::io::Error::other)?;
        use std::io::Write;
        file.flush()?;
        file.sync_all()?;
        replace_history_file(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

fn replace_history_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let source: Vec<u16> = source.as_os_str().encode_wide().chain([0]).collect();
    let destination: Vec<u16> = destination.as_os_str().encode_wide().chain([0]).collect();
    let success = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if success == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_millis().min(u128::from(u64::MAX)) as u64)
}

fn format_utc(timestamp_ms: u64) -> String {
    let seconds = (timestamp_ms / 1_000).min(i64::MAX as u64) as i64;
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    let shifted_days = days + 719_468;
    let era = if shifted_days >= 0 {
        shifted_days
    } else {
        shifted_days - 146_096
    } / 146_097;
    let day_of_era = shifted_days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        day_seconds / 3_600,
        day_seconds % 3_600 / 60
    )
}

fn show_notification(title: &str, message: &str) -> Result<(), String> {
    register_notification_app_id()?;
    let manager = ToastManager::new(APP_ID);
    let mut toast = Toast::new();
    toast.text1(title).text2(message);
    manager
        .show(&toast)
        .map_err(|error| format!("Уведомление Windows: {error}"))
}

fn register_notification_app_id() -> Result<(), String> {
    let key_path: Vec<u16> = format!(r"Software\Classes\AppUserModelId\{APP_ID}")
        .encode_utf16()
        .chain([0])
        .collect();
    let value_name: Vec<u16> = "DisplayName".encode_utf16().chain([0]).collect();
    let display_name: Vec<u16> = "SysPulse".encode_utf16().chain([0]).collect();
    let mut key = ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            key_path.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            ptr::null(),
            &mut key,
            ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "Регистрация уведомлений Windows: {}",
            std::io::Error::from_raw_os_error(status as i32)
        ));
    }

    let status = unsafe {
        RegSetValueExW(
            key,
            value_name.as_ptr(),
            0,
            REG_SZ,
            display_name.as_ptr().cast(),
            std::mem::size_of_val(display_name.as_slice()) as u32,
        )
    };
    unsafe {
        RegCloseKey(key);
    }
    if status != ERROR_SUCCESS {
        return Err(format!(
            "Регистрация уведомлений Windows: {}",
            std::io::Error::from_raw_os_error(status as i32)
        ));
    }
    Ok(())
}

pub fn send_test_notification() -> Result<(), String> {
    show_notification(
        "Тестовое уведомление SysPulse",
        "Windows приняла запрос на тестовое уведомление SysPulse.",
    )
}

pub(crate) fn summary(manager: &AlertManager) -> (String, egui::Color32) {
    if let Some(alert) = manager.active.first() {
        let elapsed = manager
            .active_since
            .get(&alert.key)
            .map_or(Duration::ZERO, |started| started.elapsed());
        let others = manager.active.len() - 1;
        let mut summary = format!("{} · {}", alert.title, alert_message(alert, elapsed));
        if others > 0 {
            summary.push_str(&format!(" · ещё {others}"));
        }
        (summary, theme::ALERT)
    } else if manager.notification_error.is_some() || manager.history_error.is_some() {
        ("Ошибка предупреждений · см. подробности".into(), theme::GPU)
    } else {
        ("Активных предупреждений нет".into(), theme::MUTED)
    }
}

pub fn show(ui: &mut egui::Ui, manager: &mut AlertManager) {
    let active = manager.has_active();
    let (summary, color) = summary(manager);
    let frame = theme::card(0).inner_margin(egui::Margin::symmetric(7, 2));
    let frame = if active {
        frame.stroke(egui::Stroke::new(1.0_f32, theme::ALERT))
    } else {
        frame
            .fill(egui::Color32::TRANSPARENT)
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::TRANSPARENT))
    };
    frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        let id = ui.make_persistent_id("warning-details");
        let mut expanded = ui.data_mut(|data| data.get_temp::<bool>(id).unwrap_or(false));
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 22.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.spacing_mut().interact_size.y = 19.0;
                if ui
                    .toggle_value(&mut expanded, egui::RichText::new("Подробнее").size(14.0))
                    .changed()
                {
                    ui.data_mut(|data| data.insert_temp(id, expanded));
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&summary).color(color).size(14.0))
                            .truncate(),
                    )
                    .on_hover_text(&summary);
                });
            },
        );
        if !expanded {
            return;
        }
        if active {
            ui.horizontal_wrapped(|ui| {
                let now = Instant::now();
                if manager.snoozed_until.is_some_and(|until| now < until) {
                    let remaining = manager
                        .snoozed_until
                        .unwrap()
                        .saturating_duration_since(now)
                        .as_secs()
                        .div_ceil(60);
                    ui.colored_label(
                        theme::MUTED,
                        format!("Windows-уведомления отложены на {remaining} мин"),
                    );
                    if ui.small_button("Возобновить").clicked() {
                        manager.resume_notifications();
                    }
                } else if ui.small_button("Отложить уведомления на 15 мин").clicked()
                {
                    manager.snooze_notifications(now);
                }
            });
            for alert in manager.active.clone() {
                let elapsed = manager
                    .active_since
                    .get(&alert.key)
                    .map_or(Duration::ZERO, |started| started.elapsed());
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(
                        if alert.acknowledged {
                            theme::MUTED
                        } else {
                            theme::ALERT
                        },
                        egui::RichText::new(format!(
                            "{} · {}",
                            alert.title,
                            alert_message(&alert, elapsed)
                        ))
                        .strong(),
                    );
                    if alert.acknowledged {
                        ui.colored_label(theme::MUTED, "Принято");
                    } else if ui.small_button("Понятно").clicked() {
                        manager.acknowledge(&alert.key);
                    }
                });
            }
        }
        if let Some(error) = &manager.notification_error {
            ui.colored_label(
                theme::DISK,
                format!("Не удалось показать уведомление Windows: {error}"),
            );
        }
        if let Some(error) = &manager.history_error {
            ui.colored_label(theme::DISK, error);
        }
        egui::CollapsingHeader::new(format!(
            "История предупреждений · {}",
            manager.history.len()
        ))
        .id_salt("warning-history")
        .default_open(true)
        .show(ui, |ui| {
            let events: Vec<_> = manager
                .history
                .iter()
                .rev()
                .take(MAX_VISIBLE_HISTORY)
                .cloned()
                .collect();
            if events.is_empty() {
                ui.colored_label(theme::MUTED, "История пока пуста");
            }
            for event in events {
                let status = if let Some(end) = event.resolved_ms {
                    format!(
                        "до {} · {} с",
                        format_utc(end),
                        end.saturating_sub(event.started_ms) / 1000
                    )
                } else if manager.active_since.contains_key(&event.key) {
                    "Активно".to_owned()
                } else {
                    "Окончание не записано".to_owned()
                };
                let details = event.peak_temperature.as_ref().map(|peak| {
                    format!(
                        "{} · {} · пик {:.1} °C",
                        peak.device, peak.sensor, peak.celsius
                    )
                });
                ui.colored_label(
                    theme::MUTED,
                    format!(
                        "{} · {} · {}{}",
                        format_utc(event.started_ms),
                        event.title,
                        status,
                        if event.acknowledged {
                            " · принято"
                        } else {
                            ""
                        }
                    ),
                )
                .on_hover_text(&event.message);
                if let Some(details) = details {
                    ui.colored_label(theme::MUTED, details)
                        .on_hover_text(event.message);
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warning_does_not_move_the_content_below_its_summary() {
        let ctx = egui::Context::default();
        let mut manager = AlertManager::without_history();
        let mut following_positions = Vec::new();
        for active in [false, true, false] {
            manager.active.clear();
            if active {
                manager.active.push(Alert {
                    key: "cpu".into(),
                    title: "Высокая загрузка CPU".into(),
                    message: "87.1% · порог 85%".into(),
                    acknowledged: false,
                    temperature: None,
                });
            }
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(440.0, 360.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            let top = ui.next_widget_position().y;
                            show(ui, &mut manager);
                            following_positions.push(ui.next_widget_position().y - top);
                        });
                    });
                },
            );
        }
        assert!(
            following_positions.iter().all(|height| *height <= 34.0),
            "warning row consumed {following_positions:?} points"
        );
        assert!(
            following_positions
                .windows(2)
                .all(|pair| pair[0] == pair[1])
        );
    }

    fn temperatures(celsius: f32) -> Vec<(String, Temperature)> {
        vec![(
            "/gpu/0/temperature/0".into(),
            Temperature {
                device: "RTX".into(),
                sensor: "GPU Core".into(),
                celsius,
            },
        )]
    }

    #[test]
    fn temperature_events_keep_their_source_and_peak_independently() {
        let now = Instant::now();
        let settings = Settings {
            notifications_enabled: false,
            ..Settings::default()
        };
        let mut manager = AlertManager::without_history();
        for (index, (gpu, disk)) in [(86.0, 87.0), (93.0, 79.0), (82.0, 79.0)]
            .into_iter()
            .enumerate()
        {
            let mut temperatures = temperatures(gpu);
            temperatures.push((
                "/nvme/0/temperature/0".into(),
                Temperature {
                    device: "SSD".into(),
                    sensor: "Composite Temperature".into(),
                    celsius: disk,
                },
            ));
            manager.update(
                ResourceMetrics {
                    temperatures,
                    ..Default::default()
                },
                &[],
                &[],
                &settings,
                now + Duration::from_secs(index as u64),
            );
        }
        assert_eq!(manager.active.len(), 1);
        assert!(manager.active[0].message.contains("RTX · GPU Core"));
        assert!(manager.history[1].resolved_ms.is_some());
        let json = serde_json::to_string(&manager.history).unwrap();
        let history: VecDeque<AlertEvent> = serde_json::from_str(&json).unwrap();
        assert_eq!(history[0].peak_temperature.as_ref().unwrap().celsius, 93.0);
        assert_eq!(history[1].peak_temperature.as_ref().unwrap().device, "SSD");
        let legacy = r#"{"key":"temperature","title":"Temperature","message":"94 C","started_ms":1,"resolved_ms":null,"acknowledged":false}"#;
        assert!(
            serde_json::from_str::<AlertEvent>(legacy)
                .unwrap()
                .peak_temperature
                .is_none()
        );
    }

    #[test]
    fn warns_for_cpu_ram_gpu_and_temperature_with_hysteresis() {
        let now = Instant::now();
        let settings = Settings {
            notifications_enabled: false,
            ..Settings::default()
        };
        let mut manager = AlertManager::without_history();
        manager.update(
            ResourceMetrics {
                cpu: Some(86.0),
                ram: Some(91.0),
                gpu: Some(91.0),
                temperatures: temperatures(86.0),
            },
            &[],
            &[],
            &settings,
            now,
        );
        assert_eq!(manager.active.len(), 4);

        manager.update(
            ResourceMetrics {
                cpu: Some(82.0),
                ram: Some(86.0),
                gpu: Some(86.0),
                temperatures: temperatures(81.0),
            },
            &[],
            &[],
            &settings,
            now + Duration::from_secs(1),
        );
        assert_eq!(manager.active.len(), 4);

        manager.update(
            ResourceMetrics {
                cpu: Some(79.0),
                ram: Some(84.0),
                gpu: Some(84.0),
                temperatures: temperatures(79.0),
            },
            &[],
            &[],
            &settings,
            now + Duration::from_secs(2),
        );
        assert!(manager.active.is_empty());
        assert!(
            manager
                .history
                .iter()
                .all(|event| event.resolved_ms.is_some())
        );
    }

    #[test]
    fn low_space_alert_uses_hysteresis_and_records_acknowledgement() {
        let now = Instant::now();
        let settings = Settings {
            notifications_enabled: false,
            ..Settings::default()
        };
        let volume = |free| Volume {
            mount: "C:\\".into(),
            free,
            total: 100,
        };
        let mut manager = AlertManager::without_history();
        manager.update(
            ResourceMetrics::default(),
            &[volume(9)],
            &[],
            &settings,
            now,
        );
        manager.acknowledge("volume:C:\\");
        assert!(manager.active[0].acknowledged);
        manager.update(
            ResourceMetrics::default(),
            &[volume(11)],
            &[],
            &settings,
            now + Duration::from_secs(1),
        );
        assert_eq!(manager.active.len(), 1);
        manager.update(
            ResourceMetrics::default(),
            &[volume(13)],
            &[],
            &settings,
            now + Duration::from_secs(2),
        );
        assert!(manager.active.is_empty());
    }

    #[test]
    fn history_timestamps_are_formatted_as_utc() {
        assert_eq!(format_utc(1_797_111_600_000), "2026-12-12 21:40 UTC");
    }
}
