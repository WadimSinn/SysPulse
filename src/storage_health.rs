use crate::{
    hardware::DiskActivity,
    metrics::Snapshot,
    sensors::Sensors,
    settings::Panel,
    smart_history::{Change, History},
    theme,
};
use eframe::egui;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const QUERY: &str = r#"
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$ErrorActionPreference = 'Stop'
$inventory = @(try { Get-Disk } catch {})
$partitions = @(try { Get-Partition } catch {})
$mapped = @{}
$result = @(@(try { Get-PhysicalDisk } catch {}) | ForEach-Object {
    $disk = $_
    $matches = @($inventory | Where-Object {
        ($disk.UniqueId -and $_.UniqueId -and $disk.UniqueId.Trim() -eq $_.UniqueId.Trim()) -or
        ($disk.SerialNumber -and $_.SerialNumber -and $disk.SerialNumber.Trim() -eq $_.SerialNumber.Trim())
    })
    $number = $null
    if ($matches.Count -eq 1) {
        $number = $matches[0].Number
        $mapped[$number] = $true
    }
    $stats = $null
    try { $stats = Get-StorageReliabilityCounter -PhysicalDisk $disk } catch {}
    $identity = ([string]$disk.UniqueId).Trim()
    if (!$identity -and ([string]$disk.SerialNumber).Trim()) {
        $identity = [string]$disk.FriendlyName + ':' + ([string]$disk.SerialNumber).Trim()
    }
    $stableId = $null
    if ($identity) {
        $sha = [System.Security.Cryptography.SHA256]::Create()
        try {
            $stableId = [BitConverter]::ToString($sha.ComputeHash([System.Text.Encoding]::UTF8.GetBytes($identity))).Replace('-', '')
        } finally { $sha.Dispose() }
    }
    [pscustomobject]@{
        Name = $disk.FriendlyName
        Id = $disk.DeviceId
        Number = $number
        Letters = @($partitions | Where-Object { $null -ne $number -and $_.DiskNumber -eq $number -and $_.DriveLetter } | ForEach-Object { [string]$_.DriveLetter })
        StableId = $stableId
        Health = [string]$disk.HealthStatus
        Temperature = $stats.Temperature
        Hours = $stats.PowerOnHours
        Wear = $stats.Wear
        ReadErrors = $stats.ReadErrorsUncorrected
        WriteErrors = $stats.WriteErrorsUncorrected
    }
})
$result += @($inventory | Where-Object { !$mapped.ContainsKey($_.Number) } | ForEach-Object {
    $number = $_.Number
    [pscustomobject]@{
        Name = $_.FriendlyName
        Number = $number
        Letters = @($partitions | Where-Object { $_.DiskNumber -eq $number -and $_.DriveLetter } | ForEach-Object { [string]$_.DriveLetter })
    }
})
ConvertTo-Json -InputObject $result -Compress
"#;

#[derive(Default)]
pub struct StorageHealth {
    pending: Option<Receiver<Result<Vec<Value>, String>>>,
    result: Option<Result<Vec<Value>, String>>,
    alert_warnings: Arc<Mutex<Vec<StorageWarning>>>,
    history: History,
    provider_measured: bool,
    provider_refresh_after: Option<Instant>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageWarning {
    pub key: String,
    pub title: String,
    pub message: String,
}

impl StorageHealth {
    pub fn alert_warnings(&self) -> Arc<Mutex<Vec<StorageWarning>>> {
        Arc::clone(&self.alert_warnings)
    }

    pub fn refresh(&mut self) {
        if self.pending.is_none() {
            self.start();
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot, visible: &[Panel]) {
        let sensors = &snapshot.hardware.sensors;
        let checked_at = snapshot.hardware.sensors_checked_at;
        if let Some(task) = &self.pending {
            match task.try_recv() {
                Ok(result) => {
                    self.pending = None;
                    if let Ok(disks) = &result {
                        self.history.measure_windows(disks);
                    }
                    self.result = Some(result);
                }
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.result = Some(Err("Запрос Windows прервался".into()));
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if !self.provider_measured
            && let Sensors::Online(readings) = sensors
            && self
                .provider_refresh_after
                .is_none_or(|requested| checked_at.is_some_and(|checked| checked >= requested))
        {
            self.history.measure_smart(readings);
            self.provider_measured = true;
        }
        self.sync_alert_warnings();
        let show_health = visible.contains(&Panel::Storage);
        ui.horizontal_wrapped(|ui| {
            ui.heading("Диски");
            if ui
                .add_enabled(self.pending.is_none(), egui::Button::new("Обновить"))
                .clicked()
            {
                self.start();
            }
            if self.pending.is_some() {
                ui.colored_label(theme::MUTED, "Чтение данных…");
            } else if let Some(Err(error)) = &self.result {
                ui.colored_label(theme::DISK, error);
            } else if show_health && let Some(Ok(disks)) = &self.result {
                let (summary, color) = health_summary(disks);
                ui.colored_label(color, summary);
            }
        });
        if show_health && let Some(error) = &self.history.error {
            ui.colored_label(theme::DISK, format!("История счётчиков: {error}"));
        }
        let inventory = self
            .result
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .map_or(&[][..], Vec::as_slice);
        let mut cards = BTreeMap::<u64, (Option<&Value>, Option<&DiskActivity>)>::new();
        let mut ambiguous = BTreeSet::new();
        for disk in inventory {
            if let Some(number) = disk["Number"].as_u64() {
                let entry = cards.entry(number).or_default();
                if entry.0.replace(disk).is_some() {
                    ambiguous.insert(number);
                }
            }
        }
        for number in &ambiguous {
            cards.get_mut(number).unwrap().0 = None;
        }
        for activity in &snapshot.hardware.disks {
            if let Some(number) = disk_number(&activity.name) {
                cards.entry(number).or_default().1 = Some(activity);
            }
        }
        let cards: Vec<_> = cards.into_iter().collect();
        let columns = if ui.available_width() >= 880.0 {
            3
        } else if ui.available_width() >= 580.0 {
            2
        } else {
            1
        };
        for row in cards.chunks(columns) {
            theme::card_row(ui, row.len(), theme::card(10), |index, ui| {
                let (number, (disk, activity)) = row[index];
                ui.push_id(number, |ui| {
                    let model = disk.and_then(|disk| disk["Name"].as_str());
                    let mounts: Vec<_> = snapshot
                        .volumes
                        .iter()
                        .filter(|volume| belongs_to_disk(&volume.mount, disk, activity))
                        .collect();
                    let title = if mounts.is_empty() || !visible.contains(&Panel::Volumes) {
                        format!("Диск {number}")
                    } else {
                        let letters = mounts
                            .iter()
                            .map(|volume| volume.mount.trim_end_matches(['\\', '/']))
                            .collect::<Vec<_>>()
                            .join(" · ");
                        format!("{letters} · Диск {number}")
                    };
                    ui.heading(title);
                    if let Some(model) = model {
                        ui.label(egui::RichText::new(model).color(theme::MUTED));
                    }
                    if visible.contains(&Panel::Volumes) {
                        if mounts.is_empty() {
                            ui.colored_label(theme::MUTED, "Тома не определены");
                        }
                        for volume in mounts {
                            show_volume(ui, volume);
                        }
                    }
                    if visible.contains(&Panel::DiskSpeeds) {
                        for (label, speed) in [
                            ("Чтение", activity.and_then(|item| item.read)),
                            ("Запись", activity.and_then(|item| item.write)),
                        ] {
                            theme::value_row(
                                ui,
                                |ui| {
                                    ui.colored_label(theme::MUTED, label);
                                },
                                &crate::rate(speed),
                            );
                        }
                    }
                    if show_health {
                        let unknown = Value::Null;
                        let temperature = disk_readings(sensors, number)
                            .filter(|reading| reading.kind == "Температура")
                            .filter_map(|reading| {
                                let priority = match reading.name.as_str() {
                                    "Composite Temperature" => 2,
                                    "Temperature" => 1,
                                    _ => return None,
                                };
                                let value = crate::sensors::temperature_celsius(&reading.value)?;
                                Some((priority, value))
                            })
                            .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)))
                            .map(|(_, value)| value);
                        show_health_details(
                            ui,
                            disk.unwrap_or(&unknown),
                            temperature,
                            &self.history,
                        );
                        let controller = disk_readings(sensors, number)
                            .filter(|reading| reading.kind == "Температура")
                            .filter(|reading| {
                                matches!(
                                    reading.name.as_str(),
                                    "Controller Temperature" | "NVMe Controller Temperature"
                                )
                            })
                            .find_map(|reading| {
                                Some((
                                    reading,
                                    crate::sensors::temperature_celsius(&reading.value)?,
                                ))
                            });
                        crate::hardware_ui::show_sensor_value(
                            ui,
                            "Контроллер NVMe",
                            "°C",
                            controller,
                        );
                        let life = disk_readings(sensors, number)
                            .filter(|reading| reading.kind == "Оставшийся ресурс")
                            .find_map(|reading| {
                                let value = crate::hardware_ui::sensor_number(&reading.value, "%")?;
                                (value <= 100.0).then_some((reading, value))
                            });
                        crate::hardware_ui::show_sensor_value(ui, "Оставшийся ресурс", "%", life);
                        smart_readings(ui, sensors, number, &self.history);
                    }
                });
            });
        }
        if cards.is_empty() {
            ui.colored_label(theme::MUTED, "Физические диски пока не определены");
        }
        if visible.contains(&Panel::Volumes) {
            let unmatched: Vec<_> = snapshot
                .volumes
                .iter()
                .filter(|volume| {
                    !cards.iter().any(|(_, (disk, activity))| {
                        belongs_to_disk(&volume.mount, *disk, *activity)
                    })
                })
                .collect();
            if !unmatched.is_empty() {
                ui.collapsing(
                    "Тома без привязки к физическому диску",
                    |ui| {
                        for volume in unmatched {
                            show_volume(ui, volume);
                        }
                    },
                );
            }
        }
        if show_health
            && inventory.iter().any(|disk| {
                disk["Number"]
                    .as_u64()
                    .is_none_or(|number| ambiguous.contains(&number))
            })
        {
            ui.collapsing(
                "Накопители без подтверждённой привязки",
                |ui| {
                    for (index, disk) in inventory.iter().enumerate().filter(|(_, disk)| {
                        disk["Number"]
                            .as_u64()
                            .is_none_or(|number| ambiguous.contains(&number))
                    }) {
                        ui.push_id(index, |ui| {
                            ui.strong(disk["Name"].as_str().unwrap_or("Накопитель"));
                            show_health_details(ui, disk, None, &self.history);
                        });
                    }
                },
            );
        }
    }

    fn start(&mut self) {
        self.provider_measured = false;
        self.provider_refresh_after = Some(Instant::now());
        let (sender, receiver) = mpsc::channel();
        self.pending = Some(receiver);
        let alert_warnings = Arc::clone(&self.alert_warnings);
        std::thread::spawn(move || {
            let result = query();
            if let Ok(disks) = &result {
                *alert_warnings
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = storage_warnings(disks);
            }
            let _ = sender.send(result);
        });
    }

    fn sync_alert_warnings(&self) {
        let Some(Ok(disks)) = &self.result else {
            return;
        };
        let warnings = storage_warnings(disks);
        let mut current = self
            .alert_warnings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *current != warnings {
            *current = warnings;
        }
    }
}

fn storage_warnings(disks: &[Value]) -> Vec<StorageWarning> {
    disks
        .iter()
        .filter_map(|disk| {
            let health = disk["Health"].as_str()?;
            if !matches!(health, "Warning" | "Unhealthy") {
                return None;
            }
            let name = disk["Name"].as_str().unwrap_or("Накопитель");
            let id = disk["Id"]
                .as_u64()
                .map_or_else(|| name.to_owned(), |id| id.to_string());
            Some(StorageWarning {
                key: format!("storage:{id}"),
                title: "Проблема с накопителем".into(),
                message: format!("{name}: Windows сообщает состояние «{health}»"),
            })
        })
        .collect()
}

fn query() -> Result<Vec<Value>, String> {
    let system = std::env::var_os("SystemRoot").ok_or("Windows не указала системный каталог")?;
    let powershell = PathBuf::from(system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let output = Command::new(powershell)
        .args(["-NoProfile", "-NonInteractive", "-Command", QUERY])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err("Windows не предоставила сведения о накопителях".into());
    }
    serde_json::from_slice(&output.stdout).map_err(|_| "Не удалось прочитать ответ Windows".into())
}

fn disk_number(instance: &str) -> Option<u64> {
    instance.split_whitespace().next()?.parse().ok()
}

fn drive_letter(mount: &str) -> Option<u8> {
    let path = mount.trim_end_matches(['\\', '/']).as_bytes();
    if let [letter, b':'] = path
        && letter.is_ascii_alphabetic()
    {
        Some(letter.to_ascii_uppercase())
    } else {
        None
    }
}

fn belongs_to_disk(mount: &str, disk: Option<&Value>, activity: Option<&DiskActivity>) -> bool {
    let Some(letter) = drive_letter(mount) else {
        return false;
    };
    if let Some(letters) = disk.and_then(|disk| disk["Letters"].as_array())
        && !letters.is_empty()
    {
        return letters.iter().any(|value| {
            value
                .as_str()
                .is_some_and(|text| text.as_bytes() == [letter])
        });
    }
    activity.is_some_and(|activity| {
        activity
            .name
            .split_whitespace()
            .skip(1)
            .any(|part| drive_letter(part) == Some(letter))
    })
}

fn show_volume(ui: &mut egui::Ui, volume: &crate::metrics::Volume) {
    ui.label(format!(
        "{} · {} из {} свободно",
        volume.mount,
        crate::gib(volume.free),
        crate::gib(volume.total)
    ));
    let used = (volume.total > 0)
        .then(|| (volume.total.saturating_sub(volume.free)) as f32 * 100.0 / volume.total as f32);
    theme::meter(ui, used, theme::DISK);
}

fn show_health_details(
    ui: &mut egui::Ui,
    disk: &Value,
    temperature: Option<f32>,
    history: &History,
) {
    let (health, color) = disk_health(disk);
    ui.colored_label(color, health);
    if let Some(value) = temperature {
        ui.label(format!("Температура {value:.0} °C"))
            .on_hover_text("LocalSensors");
    } else {
        ui.label(format!(
            "Температура {}",
            disk_value(disk, "Temperature", " °C")
        ))
        .on_hover_text("Windows");
    }
    ui.label(format!("Износ {}", disk_value(disk, "Wear", "%")));
    ui.label(format!("Наработка {}", disk_value(disk, "Hours", " ч")));
    if disk["ReadErrors"].is_u64() || disk["WriteErrors"].is_u64() {
        ui.collapsing("Ошибки накопителя", |ui| {
            error_cell(
                ui,
                "Неисправимые ошибки чтения",
                disk,
                "ReadErrors",
                history,
            );
            error_cell(
                ui,
                "Неисправимые ошибки записи",
                disk,
                "WriteErrors",
                history,
            );
        });
    }
}

fn error_cell(ui: &mut egui::Ui, label: &str, disk: &Value, field: &str, history: &History) {
    ui.vertical(|ui| {
        ui.label(egui::RichText::new(label).color(theme::MUTED).size(10.0));
        ui.strong(disk_value(disk, field, ""));
        show_change(ui, history.windows(disk, field));
    });
}

fn show_change(ui: &mut egui::Ui, change: Option<Change>) {
    match change {
        Some(Change::Increased(value)) => {
            ui.colored_label(theme::DISK, format!("+{value} с прошлого замера"));
        }
        Some(Change::Decreased) => {
            ui.colored_label(theme::MUTED, "Счётчик уменьшился, новая точка отсчёта");
        }
        Some(Change::First) => {
            ui.colored_label(theme::MUTED, "Первый замер");
        }
        Some(Change::Same) => {
            ui.colored_label(theme::MUTED, "Без изменений");
        }
        None => {}
    }
}

fn disk_health(disk: &Value) -> (&'static str, egui::Color32) {
    match disk["Health"].as_str() {
        Some("Healthy") => ("Исправен по данным Windows", theme::RAM),
        Some("Warning") => ("Предупреждение Windows", theme::GPU),
        Some("Unhealthy") => ("Windows сообщает о неисправности", theme::DISK),
        _ => ("Состояние не определено", theme::MUTED),
    }
}

fn disk_value(disk: &Value, key: &str, unit: &str) -> String {
    disk[key]
        .as_u64()
        .map_or_else(|| "—".into(), |value| format!("{value}{unit}"))
}

fn health_summary(disks: &[Value]) -> (String, egui::Color32) {
    if disks.is_empty() {
        return ("Диски не найдены".into(), theme::MUTED);
    }
    let healthy = disks
        .iter()
        .filter(|disk| disk["Health"].as_str() == Some("Healthy"))
        .count();
    let warnings = disks
        .iter()
        .filter(|disk| disk["Health"].as_str() == Some("Warning"))
        .count();
    let unhealthy = disks
        .iter()
        .filter(|disk| disk["Health"].as_str() == Some("Unhealthy"))
        .count();
    let unknown = disks.len() - healthy - warnings - unhealthy;
    if unhealthy > 0 {
        (format!("Неисправных накопителей: {unhealthy}"), theme::DISK)
    } else if warnings > 0 {
        (format!("Предупреждение Windows · {warnings}"), theme::GPU)
    } else if unknown > 0 {
        (
            format!("{healthy} исправны · {unknown} без статуса"),
            theme::MUTED,
        )
    } else {
        (format!("{healthy} исправны по данным Windows"), theme::RAM)
    }
}

fn disk_readings(sensors: &Sensors, number: u64) -> impl Iterator<Item = &crate::sensors::Reading> {
    crate::hardware_ui::readings(sensors)
        .iter()
        .filter(move |reading| {
            reading.storage
                && reading
                    .id
                    .split('/')
                    .nth(2)
                    .and_then(|index| index.parse().ok())
                    == Some(number)
        })
}

fn smart_readings(ui: &mut egui::Ui, sensors: &Sensors, number: u64, history: &History) {
    let mut readings = disk_readings(sensors, number).peekable();
    if readings.peek().is_none() {
        return;
    }
    ui.collapsing("SMART · LocalSensors", |ui| {
        for reading in readings {
            ui.label(format!("{} · {}", reading.name, reading.value))
                .on_hover_text(&reading.device);
            show_change(ui, history.smart(reading));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_volume_letters_by_windows_disk_before_using_counter_labels() {
        let windows = serde_json::json!({"Number": 2, "Letters": ["D", "F"]});
        let counter = DiskActivity {
            name: "2 D: E:".into(),
            ..Default::default()
        };
        assert_eq!(disk_number(&counter.name), Some(2));
        assert!(belongs_to_disk("d:\\", Some(&windows), Some(&counter)));
        assert!(belongs_to_disk("F:/", Some(&windows), Some(&counter)));
        assert!(!belongs_to_disk("E:\\", Some(&windows), Some(&counter)));
        assert!(belongs_to_disk("E:\\", None, Some(&counter)));
        assert!(!belongs_to_disk("E:\\folder", None, Some(&counter)));
    }

    #[test]
    fn health_summary_distinguishes_warnings_and_unknown_states() {
        let warning = vec![serde_json::json!({"Health": "Warning"})];
        assert_eq!(
            health_summary(&warning),
            ("Предупреждение Windows · 1".into(), theme::GPU)
        );

        let unknown = vec![
            serde_json::json!({"Health": "Healthy"}),
            serde_json::json!({"Health": "Unknown"}),
        ];
        assert_eq!(
            health_summary(&unknown),
            ("1 исправны · 1 без статуса".into(), theme::MUTED)
        );
    }

    #[test]
    fn empty_storage_list_does_not_report_success() {
        assert_eq!(
            health_summary(&[]),
            ("Диски не найдены".into(), theme::MUTED)
        );
    }

    #[test]
    fn storage_alerts_include_only_windows_warning_states() {
        let warnings = storage_warnings(&[
            serde_json::json!({"Id": 0, "Name": "SSD", "Health": "Healthy"}),
            serde_json::json!({"Id": 1, "Name": "HDD", "Health": "Warning"}),
            serde_json::json!({"Id": 2, "Name": "NVMe", "Health": "Unhealthy"}),
            serde_json::json!({"Id": 3, "Name": "Unknown", "Health": "Unknown"}),
        ]);
        assert_eq!(warnings.len(), 2);
        assert_eq!(warnings[0].key, "storage:1");
        assert!(warnings[1].message.contains("NVMe"));
    }
}
