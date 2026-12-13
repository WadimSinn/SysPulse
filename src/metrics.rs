use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sysinfo::{Disks, Networks, ProcessRefreshKind, ProcessesToUpdate, System};

pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
pub const HISTORY_SECONDS: f64 = 86_400.0;
const MAX_NETWORK_INTERVAL: Duration = Duration::from_secs(5);
const LEGACY_HISTORY_HEADER: &str = "timestamp_unix_ms,cpu_percent,memory_percent,gpu_percent";
const HISTORY_HEADER: &str = "timestamp_unix_ms,cpu_percent,memory_percent,gpu_percent,temperature_max_c,cpu_package_w,gpu_power_w,fan_max_rpm";
const HISTORY_CLEANUP_INTERVAL: Duration = Duration::from_secs(3_600);

pub fn sum_rates(values: impl Iterator<Item = f64>) -> Option<f64> {
    let mut total = 0.0;
    let mut any = false;
    for value in values {
        total += value;
        any = true;
    }
    any.then_some(total)
}

#[derive(Clone)]
pub struct Volume {
    pub mount: String,
    pub free: u64,
    pub total: u64,
}

pub struct Network {
    pub name: String,
    pub received: Option<f64>,
    pub transmitted: Option<f64>,
}

#[derive(Clone)]
pub struct Process {
    pub name: String,
    pub pid: String,
    pub cpu: f32,
    pub memory: u64,
}

pub struct Snapshot {
    #[cfg(windows)]
    pub hardware: crate::hardware::Hardware,
    pub cpu: Option<f32>,
    pub logical_cpus: usize,
    pub cores: Vec<f32>,
    pub available_memory: u64,
    pub total_memory: u64,
    pub volumes: Vec<Volume>,
    pub networks: Vec<Network>,
    pub by_cpu: Vec<Process>,
    pub by_memory: Vec<Process>,
}

impl Snapshot {
    pub fn used_memory(&self) -> u64 {
        self.total_memory.saturating_sub(self.available_memory)
    }

    pub fn memory_percent(&self) -> Option<f32> {
        (self.total_memory != 0)
            .then(|| (self.used_memory() as f64 / self.total_memory as f64 * 100.0) as f32)
    }
}

#[derive(Clone)]
pub struct Sample {
    pub time: Instant,
    pub timestamp_ms: u64,
    pub cpu: Option<f32>,
    pub memory: Option<f32>,
    pub gpu: Option<f32>,
    pub thermal: ThermalSample,
}

#[derive(Clone, Default)]
pub struct ThermalSample {
    pub temperature: Option<f32>,
    pub cpu_power: Option<f32>,
    pub gpu_power: Option<f32>,
    pub fan: Option<f32>,
}

pub struct Monitor {
    system: System,
    disks: Disks,
    networks: Networks,
    #[cfg(windows)]
    previous_cpu: Option<(u64, u64)>,
    previous_network: Option<Instant>,
    previous_processes: Option<Instant>,
    pub snapshot: Snapshot,
    pub history: VecDeque<Sample>,
    pub history_error: Option<String>,
    history_path: Option<PathBuf>,
    history_needs_upgrade: bool,
    last_history_cleanup: Instant,
}

impl Monitor {
    pub fn new() -> Self {
        let (history, history_error, history_path, history_needs_upgrade) = load_history();
        let mut monitor = Self {
            system: System::new(),
            disks: Disks::new(),
            networks: Networks::new(),
            #[cfg(windows)]
            previous_cpu: None,
            previous_network: None,
            previous_processes: None,
            snapshot: Snapshot {
                #[cfg(windows)]
                hardware: crate::hardware::Hardware::default(),
                cpu: None,
                logical_cpus: 0,
                cores: Vec::new(),
                available_memory: 0,
                total_memory: 0,
                volumes: Vec::new(),
                networks: Vec::new(),
                by_cpu: Vec::new(),
                by_memory: Vec::new(),
            },
            history,
            history_error,
            history_path,
            history_needs_upgrade,
            last_history_cleanup: Instant::now()
                .checked_sub(HISTORY_CLEANUP_INTERVAL)
                .unwrap_or_else(Instant::now),
        };
        monitor.refresh();
        monitor
    }

    pub fn refresh(&mut self) {
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();
        self.disks.refresh(true);
        self.snapshot.total_memory = self.system.total_memory();
        self.snapshot.available_memory = self.system.available_memory();
        self.snapshot.volumes = self
            .disks
            .list()
            .iter()
            .map(|disk| Volume {
                mount: disk.mount_point().display().to_string(),
                free: disk.available_space(),
                total: disk.total_space(),
            })
            .collect();

        let prior_counters: std::collections::HashMap<_, _> = self
            .networks
            .iter()
            .map(|(name, data)| {
                (
                    name.clone(),
                    (data.total_received(), data.total_transmitted()),
                )
            })
            .collect();
        self.networks.refresh(true);
        let now = Instant::now();
        let elapsed = self
            .previous_network
            .replace(now)
            .map(|previous| now.duration_since(previous));
        self.refresh_cpu(elapsed.is_some());
        self.snapshot.networks = self
            .networks
            .iter()
            .map(|(name, data)| {
                let (received, transmitted) = prior_counters
                    .get(name)
                    .map(|&(old_received, old_transmitted)| {
                        (
                            network_rate(old_received, data.total_received(), elapsed),
                            network_rate(old_transmitted, data.total_transmitted(), elapsed),
                        )
                    })
                    .unwrap_or_default();
                Network {
                    name: name.clone(),
                    received,
                    transmitted,
                }
            })
            .collect();
        self.snapshot
            .networks
            .sort_by(|first, second| first.name.cmp(&second.name));

        if self
            .previous_processes
            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(3))
        {
            self.refresh_processes(now);
        }
        self.history.push_back(Sample {
            time: now,
            timestamp_ms: unix_time_ms(),
            cpu: self.snapshot.cpu,
            memory: self.snapshot.memory_percent(),
            gpu: None,
            thermal: ThermalSample::default(),
        });
        while self
            .history
            .front()
            .is_some_and(|sample| now.duration_since(sample.time).as_secs_f64() > HISTORY_SECONDS)
        {
            self.history.pop_front();
        }
    }

    pub fn persist_history(&mut self) {
        if self.history_needs_upgrade {
            if self.last_history_cleanup.elapsed() >= HISTORY_CLEANUP_INTERVAL {
                self.compact_history();
                self.history_needs_upgrade = self.history_error.is_some();
            }
            return;
        }
        self.append_history();
        if self.last_history_cleanup.elapsed() >= HISTORY_CLEANUP_INTERVAL {
            self.compact_history();
        }
    }

    #[cfg(windows)]
    pub fn set_hardware(&mut self, hardware: crate::hardware::Hardware) {
        self.snapshot.hardware = hardware;
        let Some(sample) = self.history.back_mut() else {
            return;
        };
        sample.gpu = self
            .snapshot
            .hardware
            .gpus
            .iter()
            .filter_map(|gpu| gpu.utilization)
            .reduce(f32::max);
        sample.thermal = crate::sensors::thermal_sample(&self.snapshot.hardware.sensors);
    }

    fn refresh_cpu(&mut self, has_baseline: bool) {
        let cpus = self.system.cpus();
        self.snapshot.logical_cpus = cpus.len();
        #[cfg(windows)]
        {
            let current = windows_cpu_times();
            let previous = std::mem::replace(&mut self.previous_cpu, current);
            self.snapshot.cpu =
                previous
                    .zip(current)
                    .and_then(|((old_idle, old_total), (idle, total))| {
                        let total_delta = total.checked_sub(old_total)?;
                        let busy_delta = total_delta.checked_sub(idle.checked_sub(old_idle)?)?;
                        (total_delta != 0)
                            .then(|| (busy_delta as f64 / total_delta as f64 * 100.0) as f32)
                    });
        }
        #[cfg(not(windows))]
        {
            self.snapshot.cpu =
                (has_baseline && !cpus.is_empty()).then(|| self.system.global_cpu_usage());
        }
        self.snapshot.cores.clear();
        // sysinfo can return all zeroes when Windows performance counters are unavailable.
        if has_baseline && cpus.iter().any(|cpu| cpu.cpu_usage() > 0.0) {
            self.snapshot
                .cores
                .extend(cpus.iter().map(|cpu| cpu.cpu_usage()));
        }
    }

    fn refresh_processes(&mut self, now: Instant) {
        let has_baseline = self.previous_processes.replace(now).is_some();
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_cpu().with_memory(),
        );
        let logical_cpus = self.system.cpus().len().max(1) as f32;
        let mut processes: Vec<Process> = self
            .system
            .processes()
            .values()
            .map(|process| Process {
                name: process.name().to_string_lossy().into_owned(),
                pid: process.pid().to_string(),
                cpu: process.cpu_usage() / logical_cpus,
                memory: process.memory(),
            })
            .collect();
        if has_baseline {
            processes.sort_by(|first, second| second.cpu.total_cmp(&first.cpu));
            self.snapshot.by_cpu = processes.clone();
        }
        processes.sort_by_key(|process| std::cmp::Reverse(process.memory));
        self.snapshot.by_memory = processes;
    }

    fn append_history(&mut self) {
        let Some(path) = &self.history_path else {
            return;
        };
        let Some(sample) = self.history.back() else {
            return;
        };
        if let Err(error) = append_sample(path, sample) {
            self.history_error = Some(error.to_string());
        }
    }

    fn compact_history(&mut self) {
        self.last_history_cleanup = Instant::now();
        let Some(path) = &self.history_path else {
            return;
        };
        self.history_error = compact_samples(path, &self.history)
            .err()
            .map(|error| error.to_string());
    }

    pub fn export_history(&self, minutes: f64, now: Instant) -> Result<PathBuf, String> {
        let directory = history_directory()
            .ok_or("Не удалось определить каталог данных SysPulse")?
            .join("exports");
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        let export_time = unix_time_ms();
        let path = directory.join(format!("history-{export_time}.csv"));
        let cutoff = Duration::from_secs_f64((minutes * 60.0).max(0.0));
        let mut file = std::fs::File::create(&path).map_err(|error| error.to_string())?;
        write_export(&mut file, &self.history, now, cutoff).map_err(|error| error.to_string())?;
        file.flush().map_err(|error| error.to_string())?;
        Ok(path)
    }
}

fn write_export(
    output: &mut impl Write,
    history: &VecDeque<Sample>,
    now: Instant,
    cutoff: Duration,
) -> std::io::Result<()> {
    writeln!(output, "{HISTORY_HEADER}")?;
    for sample in history.iter().filter(|sample| {
        now.checked_duration_since(sample.time)
            .is_some_and(|age| age <= cutoff)
    }) {
        write_sample(output, sample)?;
    }
    Ok(())
}

#[cfg(windows)]
fn history_directory() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|path| path.join("SysPulse"))
}

#[cfg(not(windows))]
fn history_directory() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|path| path.join(".local").join("share").join("SysPulse"))
}

fn load_history() -> (VecDeque<Sample>, Option<String>, Option<PathBuf>, bool) {
    let Some(directory) = history_directory() else {
        return (
            VecDeque::new(),
            Some("Не удалось определить каталог данных SysPulse; история не сохраняется".into()),
            None,
            false,
        );
    };
    let path = directory.join("history.csv");
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (VecDeque::new(), None, Some(path), false);
        }
        Err(error) => {
            return (
                VecDeque::new(),
                Some(format!("Не удалось прочитать историю: {error}")),
                None,
                false,
            );
        }
    };
    let (history, error) = parse_history(&contents, Instant::now(), unix_time_ms());
    let header = contents.lines().next();
    let legacy = header == Some(LEGACY_HISTORY_HEADER);
    let path = (legacy || header == Some(HISTORY_HEADER)).then_some(path);
    (history, error, path, legacy)
}

fn parse_history(contents: &str, now: Instant, now_ms: u64) -> (VecDeque<Sample>, Option<String>) {
    let retention_ms = (HISTORY_SECONDS * 1000.0) as u64;
    let mut history = VecDeque::new();
    let mut issue = None;
    let mut lines = contents.lines();
    let legacy = match lines.next() {
        Some(LEGACY_HISTORY_HEADER) => true,
        Some(HISTORY_HEADER) => false,
        _ => {
            return (
                history,
                Some("Файл истории имеет неизвестный формат и не был изменён".into()),
            );
        }
    };
    for (index, line) in lines.enumerate() {
        let Some((timestamp_ms, cpu, memory, gpu, thermal)) = parse_history_row(line, legacy)
        else {
            issue.get_or_insert_with(|| {
                format!("Пропущена повреждённая строка истории {}", index + 2)
            });
            continue;
        };
        if timestamp_ms > now_ms || now_ms - timestamp_ms > retention_ms {
            continue;
        }
        let age = Duration::from_millis(now_ms - timestamp_ms);
        let Some(time) = now.checked_sub(age) else {
            issue.get_or_insert_with(|| "Не удалось восстановить время истории".into());
            continue;
        };
        history.push_back(Sample {
            time,
            timestamp_ms,
            cpu,
            memory,
            gpu,
            thermal,
        });
    }
    history
        .make_contiguous()
        .sort_by_key(|sample| sample.timestamp_ms);
    (history, issue)
}

type ParsedHistoryRow = (u64, Option<f32>, Option<f32>, Option<f32>, ThermalSample);

fn parse_history_row(line: &str, legacy: bool) -> Option<ParsedHistoryRow> {
    let mut fields = line.split(',');
    let timestamp = fields.next()?.parse().ok()?;
    let cpu = parse_optional(fields.next()?)?;
    let memory = parse_optional(fields.next()?)?;
    let gpu = parse_optional(fields.next()?)?;
    let thermal = if legacy {
        ThermalSample::default()
    } else {
        ThermalSample {
            temperature: parse_optional(fields.next()?)?,
            cpu_power: parse_optional(fields.next()?)?,
            gpu_power: parse_optional(fields.next()?)?,
            fan: parse_optional(fields.next()?)?,
        }
    };
    fields
        .next()
        .is_none()
        .then_some((timestamp, cpu, memory, gpu, thermal))
}

fn parse_optional(value: &str) -> Option<Option<f32>> {
    if value.is_empty() {
        return Some(None);
    }
    let value = value.parse::<f32>().ok()?;
    value.is_finite().then_some(Some(value))
}

fn append_sample(path: &Path, sample: &Sample) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    if file.metadata()?.len() == 0 {
        writeln!(file, "{HISTORY_HEADER}")?;
    }
    write_sample(&mut file, sample)?;
    file.flush()
}

fn write_sample(file: &mut impl Write, sample: &Sample) -> std::io::Result<()> {
    let value = |value: Option<f32>| value.map_or_else(String::new, |value| value.to_string());
    writeln!(
        file,
        "{},{},{},{},{},{},{},{}",
        sample.timestamp_ms,
        value(sample.cpu),
        value(sample.memory),
        value(sample.gpu),
        value(sample.thermal.temperature),
        value(sample.thermal.cpu_power),
        value(sample.thermal.gpu_power),
        value(sample.thermal.fan)
    )
}

fn compact_samples(path: &Path, history: &VecDeque<Sample>) -> std::io::Result<()> {
    let temporary = path.with_extension("csv.tmp");
    let result = (|| {
        let mut file = std::fs::File::create(&temporary)?;
        writeln!(file, "{HISTORY_HEADER}")?;
        for sample in history {
            write_sample(&mut file, sample)?;
        }
        file.flush()?;
        file.sync_all()?;
        replace_file(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

#[cfg(windows)]
pub(crate) fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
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

#[cfg(not(windows))]
pub(crate) fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::rename(source, destination)
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_millis().min(u128::from(u64::MAX)) as u64)
}

#[cfg(windows)]
fn windows_cpu_times() -> Option<(u64, u64)> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;

    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // The three pointers address distinct, initialized FILETIME values.
    let success = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    let ticks =
        |value: FILETIME| (u64::from(value.dwHighDateTime) << 32) | u64::from(value.dwLowDateTime);
    // Windows includes idle time in kernel time.
    (success != 0).then(|| (ticks(idle), ticks(kernel) + ticks(user)))
}

fn network_rate(previous: u64, current: u64, elapsed: Option<Duration>) -> Option<f64> {
    let elapsed =
        elapsed.filter(|duration| !duration.is_zero() && *duration <= MAX_NETWORK_INTERVAL)?;
    Some(current.checked_sub(previous)? as f64 / elapsed.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_load_keeps_recent_rows_and_reports_malformed_data() {
        let now = Instant::now();
        let now_ms = 1_000_000_000;
        let contents = format!(
            "{LEGACY_HISTORY_HEADER}\n{},42.0,65.0,\n{},10,,\n{},NaN,4,\n",
            now_ms - 1_000,
            now_ms - (HISTORY_SECONDS as u64 * 1_000) - 1,
            now_ms + 1
        );
        let (history, error) = parse_history(&contents, now, now_ms);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].cpu, Some(42.0));
        assert_eq!(history[0].memory, Some(65.0));
        assert_eq!(history[0].gpu, None);
        assert!(error.is_some());
    }

    #[test]
    fn history_writer_keeps_missing_values_empty() {
        let mut output = Vec::new();
        write_sample(
            &mut output,
            &Sample {
                time: Instant::now(),
                timestamp_ms: 123,
                cpu: Some(12.5),
                memory: None,
                gpu: Some(8.0),
                thermal: ThermalSample {
                    temperature: Some(41.0),
                    ..Default::default()
                },
            },
        )
        .unwrap();
        assert_eq!(String::from_utf8(output).unwrap(), "123,12.5,,8,41,,,\n");
    }

    #[test]
    fn new_history_restores_thermal_values_without_filling_gaps() {
        let contents = format!("{HISTORY_HEADER}\n120,12.5,,8,41,20,,1450\n");
        let (history, error) = parse_history(&contents, Instant::now(), 123);
        assert!(error.is_none());
        assert_eq!(history[0].thermal.temperature, Some(41.0));
        assert_eq!(history[0].thermal.cpu_power, Some(20.0));
        assert_eq!(history[0].thermal.gpu_power, None);
        assert_eq!(history[0].thermal.fan, Some(1450.0));
    }

    #[test]
    fn csv_export_keeps_only_samples_in_the_selected_period() {
        let now = Instant::now();
        let history = [61_u64, 60, 2]
            .into_iter()
            .map(|age| Sample {
                time: now - Duration::from_secs(age),
                timestamp_ms: age,
                cpu: Some(12.5),
                memory: None,
                gpu: Some(8.0),
                thermal: ThermalSample::default(),
            })
            .collect();
        let mut output = Vec::new();
        write_export(&mut output, &history, now, Duration::from_secs(60)).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            format!("{HISTORY_HEADER}\n60,12.5,,8,,,,\n2,12.5,,8,,,,\n")
        );
    }

    #[test]
    fn calculates_rate_using_the_actual_interval() {
        assert_eq!(
            network_rate(100, 1600, Some(Duration::from_millis(1500))),
            Some(1000.0)
        );
    }

    #[test]
    fn skips_reset_counters_and_missing_or_long_intervals() {
        assert_eq!(network_rate(100, 20, Some(SAMPLE_INTERVAL)), None);
        assert_eq!(network_rate(100, 200, None), None);
        assert_eq!(network_rate(100, 200, Some(Duration::ZERO)), None);
        assert_eq!(network_rate(100, 200, Some(Duration::from_secs(30))), None);
    }

    #[cfg(windows)]
    #[test]
    fn records_hardware_metrics_in_the_current_sample() {
        let mut monitor = Monitor::new();
        monitor.refresh();
        monitor.set_hardware(crate::hardware::Hardware {
            gpus: vec![crate::hardware::Gpu {
                utilization: Some(42.0),
                ..Default::default()
            }],
            disks: vec![
                crate::hardware::DiskActivity {
                    read: Some(10.0),
                    write: Some(5.0),
                    ..Default::default()
                },
                crate::hardware::DiskActivity {
                    read: Some(7.0),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        let sample = monitor.history.back().unwrap();
        assert_eq!(sample.gpu, Some(42.0));
    }
}
