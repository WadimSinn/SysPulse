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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WidgetSection {
    Gpu,
    GpuLeader,
    Network,
    Disks,
    Temperature,
    Processes,
    FreeSpace,
}

impl WidgetSection {
    pub const ALL: [Self; 7] = [
        Self::Temperature,
        Self::Gpu,
        Self::Network,
        Self::Disks,
        Self::Processes,
        Self::FreeSpace,
        Self::GpuLeader,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Gpu => "gpu",
            Self::GpuLeader => "gpu_leader",
            Self::Network => "network",
            Self::Disks => "disks",
            Self::Temperature => "temperature",
            Self::Processes => "processes",
            Self::FreeSpace => "free_space",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Gpu => "Видеокарта",
            Self::GpuLeader => "Лидер по видеопамяти",
            Self::Network => "Сеть",
            Self::Disks => "Диски",
            Self::Temperature => "Температура",
            Self::Processes => "Топ процессов",
            Self::FreeSpace => "Свободное место",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|section| section.key() == key)
    }
}

#[derive(Clone)]
pub struct Settings {
    pub notifications_enabled: bool,
    pub panel_order: Vec<Panel>,
    pub hidden_panels: Vec<Panel>,
    pub widget_summary_order: Vec<WidgetSection>,
    pub hidden_widget_sections: Vec<WidgetSection>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            notifications_enabled: true,
            panel_order: Panel::ALL.to_vec(),
            hidden_panels: Vec::new(),
            widget_summary_order: WidgetSection::ALL.to_vec(),
            hidden_widget_sections: vec![
                WidgetSection::Processes,
                WidgetSection::FreeSpace,
                WidgetSection::GpuLeader,
            ],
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
        if let Some(order) = value["widget_summary_order"].as_array() {
            let mut parsed = Vec::new();
            for key in order.iter().filter_map(Value::as_str) {
                if let Some(section) = WidgetSection::from_key(key)
                    && !parsed.contains(&section)
                {
                    parsed.push(section);
                }
            }
            for section in WidgetSection::ALL {
                if !parsed.contains(&section) {
                    let position = if section == WidgetSection::Gpu {
                        parsed
                            .iter()
                            .position(|section| *section == WidgetSection::Temperature)
                            .map_or(parsed.len(), |index| index + 1)
                    } else {
                        parsed.len()
                    };
                    parsed.insert(position, section);
                }
            }
            settings.widget_summary_order = parsed;
        }
        if let Some(hidden) = value["hidden_widget_sections"].as_array() {
            settings.hidden_widget_sections = hidden
                .iter()
                .filter_map(Value::as_str)
                .filter_map(WidgetSection::from_key)
                .collect();
            settings
                .hidden_widget_sections
                .sort_by_key(|section| section.key());
            settings.hidden_widget_sections.dedup();
        }
        if !value["widget_summary_order"]
            .as_array()
            .is_some_and(|sections| {
                sections
                    .iter()
                    .any(|key| key.as_str() == Some(WidgetSection::GpuLeader.key()))
            })
        {
            settings.set_widget_section_visible(WidgetSection::GpuLeader, false);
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
            "widget_summary_order": self.widget_summary_order.iter().map(|section| section.key()).collect::<Vec<_>>(),
            "hidden_widget_sections": self.hidden_widget_sections.iter().map(|section| section.key()).collect::<Vec<_>>(),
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

    pub fn is_widget_section_visible(&self, section: WidgetSection) -> bool {
        !self.hidden_widget_sections.contains(&section)
    }

    pub fn set_widget_section_visible(&mut self, section: WidgetSection, visible: bool) {
        if visible {
            self.hidden_widget_sections
                .retain(|hidden| *hidden != section);
        } else if !self.hidden_widget_sections.contains(&section) {
            self.hidden_widget_sections.push(section);
        }
    }

    pub fn move_widget_section(&mut self, index: usize, delta: isize) {
        let Some(target) = index.checked_add_signed(delta) else {
            return;
        };
        if target >= self.widget_summary_order.len() {
            return;
        }
        self.widget_summary_order.swap(index, target);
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

    #[test]
    fn widget_summary_restores_order_visibility_and_defaults() {
        let mut settings = Settings::from_value(&json!({
            "widget_summary_order": ["temperature", "network", "unknown", "network"],
            "hidden_widget_sections": ["disks", "disks", "unknown"]
        }));
        assert_eq!(settings.widget_summary_order[0], WidgetSection::Temperature);
        assert_eq!(settings.widget_summary_order[1], WidgetSection::Gpu);
        assert_eq!(settings.widget_summary_order[2], WidgetSection::Network);
        assert_eq!(
            settings.widget_summary_order.len(),
            WidgetSection::ALL.len()
        );
        assert!(!settings.is_widget_section_visible(WidgetSection::Disks));
        assert!(settings.is_widget_section_visible(WidgetSection::Processes));
        assert!(!Settings::default().is_widget_section_visible(WidgetSection::Processes));
        settings.set_widget_section_visible(WidgetSection::Disks, true);
        assert!(settings.is_widget_section_visible(WidgetSection::Disks));
        settings.move_widget_section(0, 1);
        assert_eq!(settings.widget_summary_order[0], WidgetSection::Gpu);
    }
}
