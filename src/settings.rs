use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Panel {
    Volumes,
    DiskSpeeds,
    Gpu,
    Network,
    Storage,
    GameMode,
    Processes,
    Cores,
    History,
}

impl Panel {
    pub const ALL: [Self; 9] = [
        Self::History,
        Self::Gpu,
        Self::Processes,
        Self::Network,
        Self::DiskSpeeds,
        Self::Volumes,
        Self::Storage,
        Self::Cores,
        Self::GameMode,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Volumes => "volumes",
            Self::DiskSpeeds => "disk_speeds",
            Self::Gpu => "gpu",
            Self::Network => "network",
            Self::Storage => "storage",
            Self::GameMode => "game_mode",
            Self::Processes => "processes",
            Self::Cores => "cores",
            Self::History => "history",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Volumes => "Свободное место",
            Self::DiskSpeeds => "Скорость физических дисков",
            Self::Gpu => "Графические процессоры",
            Self::Network => "Сетевые адаптеры",
            Self::Storage => "Состояние и SMART",
            Self::GameMode => "Игровой режим",
            Self::Processes => "Топ процессов",
            Self::Cores => "Логические процессоры",
            Self::History => "График истории",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|panel| panel.key() == key)
    }
}

#[derive(Clone)]
pub struct Settings {
    pub notifications_enabled: bool,
    pub panel_order: Vec<Panel>,
    pub hidden_panels: Vec<Panel>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            notifications_enabled: true,
            panel_order: Panel::ALL.to_vec(),
            hidden_panels: Vec::new(),
        }
    }
}

impl Settings {
    fn path() -> Option<PathBuf> {
        Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("SysPulse/settings.json"))
    }

    pub fn load() -> (Self, Option<String>) {
        let Some(path) = Self::path() else {
            return (Self::default(), Some("LOCALAPPDATA не задан".into()));
        };
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) => (Self::from_value(&value), None),
                Err(error) => (
                    Self::default(),
                    Some(format!("Настройки не прочитаны: {error}")),
                ),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (Self::default(), None),
            Err(error) => (
                Self::default(),
                Some(format!("Настройки не прочитаны: {error}")),
            ),
        }
    }

    fn from_value(value: &Value) -> Self {
        let mut settings = Self::default();
        settings.notifications_enabled = value["notifications_enabled"]
            .as_bool()
            .unwrap_or(settings.notifications_enabled);
        if let Some(order) = value["panel_order"].as_array() {
            let mut parsed = Vec::new();
            for key in order.iter().filter_map(Value::as_str) {
                if let Some(panel) = Panel::from_key(key)
                    && !parsed.contains(&panel)
                {
                    parsed.push(panel);
                }
            }
            for panel in Panel::ALL {
                if !parsed.contains(&panel) {
                    parsed.push(panel);
                }
            }
            settings.panel_order = parsed;
        }
        if let Some(hidden) = value["hidden_panels"].as_array() {
            settings.hidden_panels = hidden
                .iter()
                .filter_map(Value::as_str)
                .filter_map(Panel::from_key)
                .collect();
            settings.hidden_panels.sort_by_key(|panel| panel.key());
            settings.hidden_panels.dedup();
        }
        settings
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = Self::path() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "LOCALAPPDATA не задан",
            ));
        };
        let value = json!({
            "notifications_enabled": self.notifications_enabled,
            "panel_order": self.panel_order.iter().map(|panel| panel.key()).collect::<Vec<_>>(),
            "hidden_panels": self.hidden_panels.iter().map(|panel| panel.key()).collect::<Vec<_>>(),
        });
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, value.to_string())
    }

    pub fn is_visible(&self, panel: Panel) -> bool {
        !self.hidden_panels.contains(&panel)
    }

    pub fn set_visible(&mut self, panel: Panel, visible: bool) {
        if visible {
            self.hidden_panels.retain(|hidden| *hidden != panel);
        } else if !self.hidden_panels.contains(&panel) {
            self.hidden_panels.push(panel);
        }
    }

    pub fn move_panel(&mut self, index: usize, delta: isize) {
        let Some(target) = index.checked_add_signed(delta) else {
            return;
        };
        if target >= self.panel_order.len() {
            return;
        }
        self.panel_order.swap(index, target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_restore_order_and_visibility() {
        let settings = Settings::from_value(&json!({
            "notifications_enabled": false,
            "panel_order": ["network", "network", "unknown"],
            "hidden_panels": ["gpu", "gpu"]
        }));
        assert!(!settings.notifications_enabled);
        assert_eq!(settings.panel_order[0], Panel::Network);
        assert_eq!(settings.panel_order.len(), Panel::ALL.len());
        assert!(!settings.is_visible(Panel::Gpu));
        assert!(settings.is_visible(Panel::Processes));
    }

    #[test]
    fn panel_moves_stay_inside_the_order() {
        let mut settings = Settings::default();
        settings.move_panel(0, -1);
        assert_eq!(settings.panel_order[0], Panel::History);
        settings.move_panel(0, 1);
        assert_eq!(settings.panel_order[0], Panel::Gpu);
        settings.move_panel(1_000, 1);
        assert_eq!(settings.panel_order.len(), Panel::ALL.len());
    }
}
