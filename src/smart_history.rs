use crate::sensors::Reading;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Change {
    First,
    Same,
    Increased(u64),
    Decreased,
}

pub struct History {
    counts: BTreeMap<String, u64>,
    windows: BTreeMap<String, Change>,
    smart: BTreeMap<String, Change>,
    path: Option<PathBuf>,
    pub error: Option<String>,
}

impl Default for History {
    fn default() -> Self {
        let path = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .map(|path| path.join("SysPulse/smart-counters.json"));
        let (counts, error) = match path.as_deref().map(load) {
            Some(Ok(counts)) => (counts, None),
            Some(Err(error)) => (BTreeMap::new(), Some(error.to_string())),
            None => (
                BTreeMap::new(),
                Some("Недоступен каталог настроек SysPulse".into()),
            ),
        };
        Self {
            counts,
            windows: BTreeMap::new(),
            smart: BTreeMap::new(),
            path,
            error,
        }
    }
}

impl History {
    pub fn measure_windows(&mut self, disks: &[Value]) {
        let readings = disks.iter().flat_map(|disk| {
            ["ReadErrors", "WriteErrors"]
                .into_iter()
                .filter_map(move |counter| {
                    let key = windows_key(disk, counter)?;
                    Some((key, disk[counter].as_u64()?))
                })
        });
        self.windows = self.compare(readings);
    }

    pub fn measure_smart(&mut self, readings: &[Reading]) {
        self.smart = self.compare(readings.iter().filter_map(|reading| {
            Some((
                smart_key(reading)?,
                reading.value.trim().parse::<u64>().ok()?,
            ))
        }));
    }

    pub fn windows(&self, disk: &Value, counter: &str) -> Option<Change> {
        self.windows.get(&windows_key(disk, counter)?).copied()
    }

    pub fn smart(&self, reading: &Reading) -> Option<Change> {
        self.smart.get(&smart_key(reading)?).copied()
    }

    fn compare(
        &mut self,
        readings: impl Iterator<Item = (String, u64)>,
    ) -> BTreeMap<String, Change> {
        let mut current = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        for (key, value) in readings {
            if current.insert(key.clone(), value).is_some() {
                ambiguous.insert(key);
            }
        }
        let mut changes = BTreeMap::new();
        let mut dirty = false;
        for (key, value) in current {
            if ambiguous.contains(&key) {
                continue;
            }
            let previous = self.counts.insert(key.clone(), value);
            dirty |= previous != Some(value);
            changes.insert(
                key,
                match previous {
                    None => Change::First,
                    Some(previous) if value > previous => Change::Increased(value - previous),
                    Some(previous) if value < previous => Change::Decreased,
                    Some(_) => Change::Same,
                },
            );
        }
        if dirty && let Some(path) = &self.path {
            self.error = save(path, &self.counts)
                .err()
                .map(|error| error.to_string());
        }
        changes
    }
}

fn windows_key(disk: &Value, counter: &str) -> Option<String> {
    let id = disk["StableId"].as_str().filter(|id| !id.is_empty())?;
    Some(format!("windows:{id}:{counter}"))
}

fn smart_key(reading: &Reading) -> Option<String> {
    if !reading.storage
        || !matches!(
            reading.kind,
            "Неисправимые ошибки" | "Переназначенные секторы"
        )
    {
        return None;
    }
    let id = reading.storage_key.as_deref()?;
    let mut parts = reading.id.rsplit('/');
    let index = parts.next()?;
    let kind = parts.next()?;
    if index.is_empty() || kind != "smartcounter" {
        return None;
    }
    Some(format!("smart:{id}:{kind}:{index}:{}", reading.name))
}

fn load(path: &Path) -> std::io::Result<BTreeMap<String, u64>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}

fn save(path: &Path, counts: &BTreeMap<String, u64>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    let result = (|| {
        let mut file = std::fs::File::create(&temporary)?;
        serde_json::to_writer(&mut file, counts).map_err(std::io::Error::other)?;
        file.flush()?;
        file.sync_all()?;
        crate::metrics::replace_file(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn windows_errors_compare_by_stable_disk_and_keep_the_last_available_count() {
        let mut history = History {
            counts: BTreeMap::new(),
            windows: BTreeMap::new(),
            smart: BTreeMap::new(),
            path: None,
            error: None,
        };
        let disk = |id, slot, errors| json!({"StableId":id, "Id":slot, "ReadErrors":errors});
        let first = disk("disk-a", 1, Some(4));
        history.measure_windows(std::slice::from_ref(&first));
        assert_eq!(history.windows(&first, "ReadErrors"), Some(Change::First));
        let missing = disk("disk-a", 2, None);
        history.measure_windows(std::slice::from_ref(&missing));
        assert_eq!(history.windows(&missing, "ReadErrors"), None);
        let resumed = disk("disk-a", 2, Some(7));
        let replacement = disk("disk-b", 1, Some(30));
        history.measure_windows(&[resumed.clone(), replacement.clone()]);
        assert_eq!(
            history.windows(&resumed, "ReadErrors"),
            Some(Change::Increased(3))
        );
        assert_eq!(
            history.windows(&replacement, "ReadErrors"),
            Some(Change::First)
        );
        let reset = disk("disk-a", 2, Some(0));
        history.measure_windows(std::slice::from_ref(&reset));
        assert_eq!(
            history.windows(&reset, "ReadErrors"),
            Some(Change::Decreased)
        );
        let unknown = disk("", 2, Some(30));
        history.measure_windows(std::slice::from_ref(&unknown));
        assert_eq!(history.windows(&unknown, "ReadErrors"), None);
    }

    #[test]
    fn smart_counters_keep_identity_after_reordering_and_preserve_integer_precision() {
        let mut history = History {
            counts: BTreeMap::new(),
            windows: BTreeMap::new(),
            smart: BTreeMap::new(),
            path: None,
            error: None,
        };
        let reading = |slot, count| Reading {
            device: "NVMe".into(),
            id: format!("/nvme/{slot}/smartcounter/14"),
            kind: "Неисправимые ошибки",
            name: "Media and Data Integrity Errors".into(),
            value: count,
            storage: true,
            storage_key: Some("stable-id".into()),
        };
        let first = reading(1, "16777216".into());
        history.measure_smart(&[first]);
        let second = reading(2, "16777217".into());
        history.measure_smart(std::slice::from_ref(&second));
        assert_eq!(history.smart(&second), Some(Change::Increased(1)));
    }
}
