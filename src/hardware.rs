use crate::sensors::{self, Sensors};
use std::collections::BTreeMap;
use std::mem::size_of;
use std::ptr::null_mut;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
};
use windows_sys::Win32::System::Performance::*;

type AdapterId = (u32, u32);
type EngineId = (AdapterId, u32, u32);
// Defined in pdh.h but absent from windows-sys bindings.
const PDH_FMT_NOCAP100: u32 = 0x0000_8000;

#[derive(Default)]
pub struct Hardware {
    pub gpus: Vec<Gpu>,
    pub gpu_processes: BTreeMap<u32, GpuProcess>,
    pub disks: Vec<DiskActivity>,
    pub sensors: Sensors,
    pub sensors_checked_at: Option<Instant>,
}

#[derive(Default)]
pub struct GpuProcess {
    pub utilization: Option<f32>,
    pub dedicated: Option<u64>,
}

#[derive(Default)]
pub struct Gpu {
    pub name: String,
    pub utilization: Option<f32>,
    pub dedicated: Option<u64>,
    pub shared: Option<u64>,
}

#[derive(Default)]
pub struct DiskActivity {
    pub name: String,
    pub read: Option<f64>,
    pub write: Option<f64>,
}

pub struct Collector {
    counters: Option<Counters>,
    adapters: BTreeMap<AdapterId, String>,
    next_sensor_poll: Instant,
    sensors: Sensors,
    sensors_checked_at: Option<Instant>,
}

impl Collector {
    pub fn new() -> Self {
        Self {
            counters: Counters::new(),
            adapters: adapter_names(),
            next_sensor_poll: Instant::now(),
            sensors: Sensors::Offline,
            sensors_checked_at: None,
        }
    }

    pub fn collect(&mut self) -> Hardware {
        let counters = self
            .counters
            .as_ref()
            .filter(|c| unsafe { PdhCollectQueryData(c.query) } == 0);
        if Instant::now() >= self.next_sensor_poll {
            self.sensors = sensors::read();
            self.sensors_checked_at = Some(Instant::now());
            self.next_sensor_poll = Instant::now() + Duration::from_secs(5);
        }
        let engines = counters.map_or_else(Vec::new, |c| values(c.gpu_engines));
        Hardware {
            gpus: counters.map_or_else(
                || {
                    self.adapters
                        .values()
                        .map(|name| Gpu {
                            name: name.clone(),
                            ..Default::default()
                        })
                        .collect()
                },
                |c| c.gpus(&self.adapters, &engines),
            ),
            gpu_processes: counters.map_or_else(BTreeMap::new, |c| {
                gpu_processes(&self.adapters, &engines, values(c.gpu_process_memory))
            }),
            disks: counters.map_or_else(Vec::new, Counters::disks),
            sensors: self.sensors.clone(),
            sensors_checked_at: self.sensors_checked_at,
        }
    }
}

struct Counters {
    query: PDH_HQUERY,
    gpu_engines: PDH_HCOUNTER,
    gpu_dedicated: PDH_HCOUNTER,
    gpu_shared: PDH_HCOUNTER,
    gpu_process_memory: PDH_HCOUNTER,
    disk_read: PDH_HCOUNTER,
    disk_write: PDH_HCOUNTER,
}

impl Counters {
    fn new() -> Option<Self> {
        let mut query = null_mut();
        if unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut query) } != 0 {
            return None;
        }
        let add = |path: &str| {
            let path: Vec<u16> = path.encode_utf16().chain([0]).collect();
            let mut handle = null_mut();
            if unsafe { PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut handle) } == 0 {
                handle
            } else {
                null_mut()
            }
        };
        let counters = Self {
            query,
            gpu_engines: add(r"\GPU Engine(*)\Utilization Percentage"),
            gpu_dedicated: add(r"\GPU Adapter Memory(*)\Dedicated Usage"),
            gpu_shared: add(r"\GPU Adapter Memory(*)\Shared Usage"),
            gpu_process_memory: add(r"\GPU Process Memory(*)\Dedicated Usage"),
            disk_read: add(r"\PhysicalDisk(*)\Disk Read Bytes/sec"),
            disk_write: add(r"\PhysicalDisk(*)\Disk Write Bytes/sec"),
        };
        // Rate counters need two samples.
        unsafe { PdhCollectQueryData(query) };
        Some(counters)
    }

    fn gpus(&self, names: &BTreeMap<AdapterId, String>, engines: &[(String, f64)]) -> Vec<Gpu> {
        let mut adapters: BTreeMap<_, _> = names
            .iter()
            .map(|(&id, name)| {
                (
                    id,
                    Gpu {
                        name: name.clone(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        let memory = [values(self.gpu_dedicated), values(self.gpu_shared)];
        for (index, entries) in memory.into_iter().enumerate() {
            for (name, value) in entries {
                let Some(id) = adapter_id(&name) else {
                    continue;
                };
                if !names.is_empty() && !names.contains_key(&id) {
                    continue;
                }
                let gpu = adapters.entry(id).or_insert_with(|| unnamed_gpu(id));
                let bytes = if index == 0 {
                    &mut gpu.dedicated
                } else {
                    &mut gpu.shared
                };
                *bytes = Some(bytes.unwrap_or_default().saturating_add(value as u64));
            }
        }
        // Sum process activity on a single engine, then select the busiest
        // engine for each adapter. Parallel engines do not add to utilization.
        for (id, usage) in engine_loads(engines) {
            if !names.is_empty() && !names.contains_key(&id) {
                continue;
            }
            adapters
                .entry(id)
                .or_insert_with(|| unnamed_gpu(id))
                .utilization = Some(usage);
        }
        adapters.into_values().collect()
    }

    fn disks(&self) -> Vec<DiskActivity> {
        let mut disks = BTreeMap::new();
        for (direction, entries) in [values(self.disk_read), values(self.disk_write)]
            .into_iter()
            .enumerate()
        {
            for (name, rate) in entries {
                if name.eq_ignore_ascii_case("_Total") {
                    continue;
                }
                let disk = disks.entry(name.clone()).or_insert_with(|| DiskActivity {
                    name,
                    ..Default::default()
                });
                if direction == 0 {
                    disk.read = Some(rate);
                } else {
                    disk.write = Some(rate);
                }
            }
        }
        disks.into_values().collect()
    }
}

impl Drop for Counters {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.query) };
    }
}

fn values(counter: PDH_HCOUNTER) -> Vec<(String, f64)> {
    if counter.is_null() {
        return Vec::new();
    }
    let mut bytes = 0;
    let mut count = 0;
    let format = PDH_FMT_DOUBLE | PDH_FMT_NOCAP100;
    if unsafe { PdhGetFormattedCounterArrayW(counter, format, &mut bytes, &mut count, null_mut()) }
        != PDH_MORE_DATA
    {
        return Vec::new();
    }
    // PDH writes aligned descriptors followed by their UTF-16 instance names.
    let mut buffer = vec![0_u64; (bytes as usize).div_ceil(size_of::<u64>())];
    let entries = buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    if unsafe { PdhGetFormattedCounterArrayW(counter, format, &mut bytes, &mut count, entries) }
        != 0
        || count as usize
            > buffer.len() * size_of::<u64>() / size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>()
    {
        return Vec::new();
    }
    unsafe { std::slice::from_raw_parts(entries, count as usize) }
        .iter()
        .filter_map(|entry| {
            if entry.szName.is_null()
                || !matches!(
                    entry.FmtValue.CStatus,
                    PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA
                )
            {
                return None;
            }
            let value = unsafe { entry.FmtValue.Anonymous.doubleValue };
            if !value.is_finite() || value < 0.0 {
                return None;
            }
            let name = unsafe { windows::core::PCWSTR(entry.szName).to_string().ok()? };
            Some((name, value))
        })
        .collect()
}

fn adapter_id(name: &str) -> Option<AdapterId> {
    let (_, fields) = name.split_once("luid_0x")?;
    let (high, low) = fields.split_once("_0x")?;
    let low = low.split('_').next()?;
    Some((
        u32::from_str_radix(high, 16).ok()?,
        u32::from_str_radix(low, 16).ok()?,
    ))
}

fn engine_id(name: &str) -> Option<EngineId> {
    let (_, fields) = name.split_once("_phys_")?;
    let (physical, engine) = fields.split_once("_eng_")?;
    Some((
        adapter_id(name)?,
        physical.parse().ok()?,
        engine.split('_').next()?.parse().ok()?,
    ))
}

fn engine_loads(entries: &[(String, f64)]) -> BTreeMap<AdapterId, f32> {
    let mut engines = BTreeMap::new();
    for (name, load) in entries {
        if let Some(engine) = engine_id(name) {
            *engines.entry(engine).or_insert(0.0) += load;
        }
    }
    let mut adapters = BTreeMap::new();
    for ((id, _, _), load) in engines {
        let peak = adapters.entry(id).or_insert(0.0_f32);
        *peak = peak.max(load.min(100.0) as f32);
    }
    adapters
}

fn process_id(instance: &str) -> Option<u32> {
    let id = instance
        .strip_prefix("pid_")?
        .split_once('_')?
        .0
        .parse()
        .ok()?;
    (id != 0).then_some(id)
}

fn gpu_processes(
    adapters: &BTreeMap<AdapterId, String>,
    engines: &[(String, f64)],
    memory: Vec<(String, f64)>,
) -> BTreeMap<u32, GpuProcess> {
    let mut processes = BTreeMap::<u32, GpuProcess>::new();
    for (instance, load) in engines {
        if let (Some(pid), Some((adapter, _, _))) = (process_id(instance), engine_id(instance))
            && (adapters.is_empty() || adapters.contains_key(&adapter))
        {
            let peak = &mut processes.entry(pid).or_default().utilization;
            *peak = Some(peak.unwrap_or_default().max(load.min(100.0) as f32));
        }
    }
    for (instance, usage) in memory {
        if let (Some(pid), Some(adapter)) = (process_id(&instance), adapter_id(&instance))
            && (adapters.is_empty() || adapters.contains_key(&adapter))
        {
            let bytes = &mut processes.entry(pid).or_default().dedicated;
            *bytes = Some(bytes.unwrap_or_default().saturating_add(usage as u64));
        }
    }
    processes
}

fn unnamed_gpu((high, low): AdapterId) -> Gpu {
    Gpu {
        name: format!("GPU {high:08X}:{low:08X}"),
        ..Default::default()
    }
}

fn adapter_names() -> BTreeMap<AdapterId, String> {
    let mut names = BTreeMap::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return names;
    };
    for index in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        let Ok(info) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if info.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 {
            let size = info
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.Description.len());
            names.insert(
                (info.AdapterLuid.HighPart as u32, info.AdapterLuid.LowPart),
                String::from_utf16_lossy(&info.Description[..size]),
            );
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_processes_per_engine_and_uses_busiest_engine() {
        let entries = [
            ("pid_1_luid_0x0_0x1_phys_0_eng_0_engtype_3D", 25.0),
            ("pid_2_luid_0x0_0x1_phys_0_eng_0_engtype_3D", 35.0),
            ("pid_3_luid_0x0_0x1_phys_0_eng_1_engtype_Copy", 55.0),
            ("pid_4_luid_0x0_0x2_phys_0_eng_0_engtype_3D", 12.0),
        ]
        .map(|(name, load)| (name.into(), load));
        assert_eq!(
            engine_loads(&entries),
            BTreeMap::from([((0, 1), 60.0), ((0, 2), 12.0)])
        );
    }

    #[test]
    fn process_gpu_uses_peak_engine_and_ignores_unknown_adapters() {
        let engines = [
            ("pid_42_luid_0x0_0x1_phys_0_eng_0_engtype_3D".into(), 54.0),
            ("pid_42_luid_0x0_0x1_phys_0_eng_1_engtype_Copy".into(), 23.0),
            ("pid_77_luid_0x0_0x9_phys_0_eng_0_engtype_3D".into(), 88.0),
        ];
        let memory = vec![
            ("pid_42_luid_0x0_0x1_phys_0".into(), 1024.0),
            ("pid_42_luid_0x0_0x2_phys_0".into(), 2048.0),
            ("pid_1_luid_0x0_0x2_phys_0".into(), 512.0),
            ("_Total".into(), 4096.0),
        ];
        let adapters = BTreeMap::from([((0, 1), "GPU A".into()), ((0, 2), "GPU B".into())]);
        let processes = gpu_processes(&adapters, &engines, memory);
        assert_eq!(processes.len(), 2);
        assert_eq!(processes[&42].utilization, Some(54.0));
        assert_eq!(processes[&42].dedicated, Some(3072));
        assert_eq!(processes[&1].utilization, None);
    }
}
