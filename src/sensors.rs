use serde_json::Value;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use windows::core::w;
use windows_sys::Win32::Networking::WinHttp::*;

const PORT: u16 = 8085;
const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const KINDS: &[(&str, &str)] = &[
    ("Temperature", "Температура"),
    ("Fan", "Вентилятор"),
    ("Clock", "Частота"),
    ("Power", "Мощность"),
];

#[derive(Clone, Default)]
pub enum Sensors {
    #[default]
    Offline,
    InvalidResponse,
    Online(Vec<Reading>),
}

#[derive(Clone)]
pub struct Reading {
    pub device: String,
    pub id: String,
    pub kind: &'static str,
    pub name: String,
    pub value: String,
    pub storage: bool,
    pub storage_key: Option<String>,
}

pub fn read() -> Sensors {
    match http_data() {
        Ok(body) => parse(&body),
        Err(status) => status,
    }
}

pub fn highest_temperature(sensors: &Sensors) -> Option<f32> {
    temperatures(sensors)
        .map(|(_, value)| value)
        .reduce(f32::max)
}

pub fn thermal_sample(sensors: &Sensors) -> crate::metrics::ThermalSample {
    let Sensors::Online(readings) = sensors else {
        return crate::metrics::ThermalSample::default();
    };
    let maximum = |kind, unit, accept: fn(&Reading) -> bool| {
        readings
            .iter()
            .filter(|reading| reading.kind == kind && accept(reading))
            .filter_map(|reading| {
                let value = reading
                    .value
                    .trim()
                    .strip_suffix(unit)?
                    .trim()
                    .replace(',', ".")
                    .parse::<f32>()
                    .ok()?;
                (value.is_finite() && value >= 0.0).then_some(value)
            })
            .reduce(f32::max)
    };
    crate::metrics::ThermalSample {
        temperature: highest_temperature(sensors),
        cpu_power: maximum("Мощность", "W", |reading| {
            matches!(reading.id.split('/').nth(1), Some("amdcpu" | "intelcpu"))
                && matches!(reading.name.as_str(), "Package" | "CPU Package")
        }),
        gpu_power: maximum("Мощность", "W", |reading| {
            reading.id.starts_with("/gpu-")
                && matches!(reading.name.as_str(), "GPU Power" | "GPU Total Board Power")
        }),
        fan: maximum("Вентилятор", "RPM", |_| true),
    }
}

pub fn temperatures(sensors: &Sensors) -> impl Iterator<Item = (&Reading, f32)> {
    let Sensors::Online(readings) = sensors else {
        return [].iter().filter_map(measured_temperature);
    };
    readings.iter().filter_map(measured_temperature)
}

fn measured_temperature(reading: &Reading) -> Option<(&Reading, f32)> {
    if reading.kind != "Температура" {
        return None;
    }
    temperature_celsius(&reading.value).map(|value| (reading, value))
}

pub fn temperature_celsius(value: &str) -> Option<f32> {
    let (number, unit) = value.trim().rsplit_once('°')?;
    let number = number.trim().replace(',', ".").parse::<f32>().ok()?;
    let celsius = match unit.trim() {
        "C" => number,
        "F" => (number - 32.0) * (5.0 / 9.0),
        _ => return None,
    };
    (celsius.is_finite() && celsius != 0.0).then_some(celsius)
}

fn parse(body: &[u8]) -> Sensors {
    let Ok(root) = serde_json::from_slice::<Value>(body) else {
        return Sensors::InvalidResponse;
    };
    if !root.get("Children").is_some_and(Value::is_array) {
        return Sensors::InvalidResponse;
    }
    let mut readings = Vec::new();
    visit(&root, "", None, &mut readings);
    Sensors::Online(readings)
}

fn visit(node: &Value, parent: &str, storage_key: Option<&str>, readings: &mut Vec<Reading>) {
    let text = node["Text"].as_str().unwrap_or_default();
    let storage = node["SensorId"].as_str().is_some_and(|id| {
        ["/hdd/", "/ssd/", "/nvme/", "/storage/"]
            .iter()
            .any(|prefix| id.starts_with(prefix))
    });
    let non_measurement = (node["Type"].as_str() == Some("Temperature"))
        .then_some(match text {
            "Warning Temperature" => Some("Температурный порог предупреждения"),
            "Critical Temperature" => Some("Критический температурный порог"),
            name if name.ends_with(" Distance to TjMax") => Some("Запас до TjMax"),
            _ => None,
        })
        .flatten();
    let storage_kind = storage
        .then_some(match text {
            "Power On Hours" => Some("Наработка, ч"),
            "Life" | "Remaining Life" => Some("Оставшийся ресурс"),
            "Percentage Used" | "Wear Level" => Some("Износ"),
            "Reallocated Sectors Count" | "Reallocated Sector Count" => {
                Some("Переназначенные секторы")
            }
            "Uncorrectable Error Count" | "Media and Data Integrity Errors" | "Media Errors" => {
                Some("Неисправимые ошибки")
            }
            _ => None,
        })
        .flatten();
    if let Some(kind) = non_measurement.or(storage_kind).or_else(|| {
        KINDS
            .iter()
            .find(|(kind, _)| node["Type"].as_str() == Some(kind))
            .map(|&(_, kind)| kind)
    }) && let Some(value) = node["Value"].as_str()
    {
        let value = value.trim();
        if !matches!(value, "" | "-" | "—" | "N/A")
            && (kind != "Температура" || temperature_celsius(value).is_some())
        {
            readings.push(Reading {
                device: parent.into(),
                id: node["SensorId"].as_str().unwrap_or_default().into(),
                kind,
                name: text.into(),
                value: value.into(),
                storage,
                storage_key: storage_key.map(str::to_owned),
            });
        }
    }
    if let Some(children) = node["Children"].as_array() {
        // Hardware nodes contain sensor groups, whose names are not devices.
        let device = if node["HardwareType"].is_string()
            || children.iter().any(|child| {
                child["Children"]
                    .as_array()
                    .is_some_and(|group| group.iter().any(|sensor| sensor["SensorId"].is_string()))
            }) {
            text
        } else {
            parent
        };
        let storage_key = if node["HardwareType"].is_string() {
            node["StorageKey"]
                .as_str()
                .filter(|key| key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()))
        } else {
            storage_key
        };
        for child in children {
            visit(child, device, storage_key, readings);
        }
    }
}

struct Handle(*mut c_void);

impl Handle {
    fn new(raw: *mut c_void) -> Result<Self, Sensors> {
        if raw.is_null() {
            Err(Sensors::Offline)
        } else {
            Ok(Self(raw))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn http_data() -> Result<Vec<u8>, Sensors> {
    // The provider is optional and is only queried over IPv4 loopback.
    unsafe {
        let session = Handle::new(WinHttpOpen(
            w!("SysPulse").0,
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            null(),
            null(),
            0,
        ))?;
        if WinHttpSetTimeouts(session.0, 300, 300, 300, 300) == 0 {
            return Err(Sensors::Offline);
        }
        let connection = Handle::new(WinHttpConnect(session.0, w!("127.0.0.1").0, PORT, 0))?;
        let request = Handle::new(WinHttpOpenRequest(
            connection.0,
            w!("GET").0,
            w!("/data.json").0,
            null(),
            null(),
            null(),
            0,
        ))?;
        let redirect = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        if WinHttpSetOption(
            request.0,
            WINHTTP_OPTION_REDIRECT_POLICY,
            (&raw const redirect).cast(),
            4,
        ) == 0
        {
            return Err(Sensors::Offline);
        }
        if WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) == 0
            || WinHttpReceiveResponse(request.0, null_mut()) == 0
        {
            return Err(Sensors::Offline);
        }
        let mut status = 0_u32;
        let mut size = 4;
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&raw mut status).cast(),
            &mut size,
            null_mut(),
        ) == 0
            || status != 200
        {
            return Err(Sensors::InvalidResponse);
        }
        let started = std::time::Instant::now();
        let mut data = Vec::new();
        let mut buffer = [0_u8; 8192];
        loop {
            let mut received = 0;
            if WinHttpReadData(
                request.0,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                &mut received,
            ) == 0
                || data.len() + received as usize > MAX_RESPONSE
                || started.elapsed() > std::time::Duration::from_secs(2)
            {
                return Err(Sensors::InvalidResponse);
            }
            if received == 0 {
                return Ok(data);
            }
            data.extend_from_slice(&buffer[..received as usize]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temperatures_distinguish_intel_margin_fahrenheit_and_missing_amd_value() {
        let payload = r#"{"Children":[{"Text":"CPU Test","HardwareType":"Cpu","Children":[
            {"SensorId":"/intelcpu/0/temperature/0","Type":"Temperature","Text":"CPU Package","Value":"104 °F"},
            {"SensorId":"/intelcpu/0/temperature/1","Type":"Temperature","Text":"Core #1 Distance to TjMax","Value":"90 °C"},
            {"SensorId":"/amdcpu/0/temperature/2","Type":"Temperature","Text":"Core (Tctl/Tdie)","Value":"0 °C"},
            {"SensorId":"/intelcpu/0/load/0","Type":"Load","Text":"CPU Total","Value":"99"}
        ]}]}"#;
        let sensors = parse(payload.as_bytes());
        let live: Vec<_> = temperatures(&sensors)
            .map(|(reading, value)| (reading.device.as_str(), reading.name.as_str(), value))
            .collect();
        assert_eq!(live, [("CPU Test", "CPU Package", 40.0)]);
        let Sensors::Online(readings) = sensors else {
            panic!("Expected readings")
        };
        assert_eq!(readings.len(), 2);
        assert_eq!(readings[1].kind, "Запас до TjMax");
    }

    #[test]
    fn gets_device_and_supported_sensor_values() {
        let sample = r#"{"Children":[{"Text":"PC","Children":[{"Text":"GPU Example","Children":[
            {"Text":"Temperatures","Children":[{"SensorId":"/gpu/temperature/0","Type":"Temperature","Text":"GPU Core","Value":"46 °C","Children":[]}]},
            {"Text":"Load","Children":[{"SensorId":"/gpu/load/0","Type":"Load","Text":"GPU Core","Value":"2 %","Children":[]}]}
        ]}]}]}"#;
        let Sensors::Online(readings) = parse(sample.as_bytes()) else {
            panic!("Expected readings")
        };
        assert_eq!(readings.len(), 1);
        assert_eq!(readings[0].device, "GPU Example");
        assert_eq!(readings[0].value, "46 °C");
        assert_eq!(highest_temperature(&Sensors::Online(readings)), Some(46.0));
        assert!(matches!(parse(b"<html>"), Sensors::InvalidResponse));
    }

    #[test]
    fn nvme_temperature_limits_are_not_live_readings() {
        let sample = br#"{"Children":[{"Text":"XG7000","Children":[{"Text":"Temperatures","Children":[
            {"SensorId":"/nvme/0/temperature/0","Type":"Temperature","Text":"Composite Temperature","Value":"41 \u00b0C"},
            {"SensorId":"/nvme/0/temperature/10","Type":"Temperature","Text":"Warning Temperature","Value":"89 \u00b0C"},
            {"SensorId":"/nvme/0/temperature/11","Type":"Temperature","Text":"Critical Temperature","Value":"94 \u00b0C"}
        ]}]}]}"#;
        let sensors = parse(sample);
        assert_eq!(highest_temperature(&sensors), Some(41.0));
        let Sensors::Online(readings) = sensors else {
            panic!("Expected readings")
        };
        assert_eq!(readings.len(), 3);
        assert_eq!(readings[2].kind, "Критический температурный порог");
    }
}
