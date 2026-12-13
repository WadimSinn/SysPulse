use eframe::egui;
use egui::{Color32, Stroke};

pub const BACKGROUND: Color32 = Color32::from_rgb(12, 17, 26);
pub const SURFACE: Color32 = Color32::from_rgb(21, 29, 42);
pub const BORDER: Color32 = Color32::from_rgb(43, 57, 75);
pub const TEXT: Color32 = Color32::from_rgb(235, 243, 253);
pub const MUTED: Color32 = Color32::from_rgb(163, 183, 205);
pub const CPU: Color32 = Color32::from_rgb(94, 210, 254);
pub const RAM: Color32 = Color32::from_rgb(113, 237, 181);
pub const GPU: Color32 = Color32::from_rgb(255, 190, 92);
pub const NETWORK: Color32 = Color32::from_rgb(184, 150, 255);
pub const DISK: Color32 = Color32::from_rgb(255, 128, 145);
pub const TEMP: Color32 = Color32::from_rgb(255, 154, 104);
#[cfg(windows)]
pub const ALERT: Color32 = Color32::from_rgb(255, 109, 117);

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BACKGROUND;
    visuals.window_fill = SURFACE;
    visuals.extreme_bg_color = BACKGROUND;
    visuals.faint_bg_color = Color32::from_rgb(24, 35, 51);
    visuals.override_text_color = Some(TEXT);
    visuals.widgets.inactive.bg_fill = SURFACE;
    visuals.widgets.inactive.weak_bg_fill = SURFACE;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(34, 52, 72);
    visuals.widgets.hovered.weak_bg_fill = visuals.widgets.hovered.bg_fill;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, MUTED);
    visuals.selection.bg_fill = Color32::from_rgb(26, 73, 100);
    visuals.selection.stroke = Stroke::new(1.0_f32, CPU);
    ctx.set_visuals_of(egui::Theme::Dark, visuals);
    ctx.style_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.interact_size.y = 25.0;
        style.spacing.button_padding = egui::vec2(8.0, 3.0);
    });
}

pub fn canvas(padding: i8) -> egui::Frame {
    egui::Frame::new().fill(BACKGROUND).inner_margin(padding)
}

pub fn card(padding: i8) -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(10)
        .inner_margin(padding)
}

#[cfg(windows)]
pub fn card_row(
    ui: &mut egui::Ui,
    count: usize,
    frame: egui::Frame,
    mut contents: impl FnMut(usize, &mut egui::Ui),
) {
    ui.columns(count, |columns| {
        let mut cards = Vec::with_capacity(count);
        for (index, column) in columns.iter_mut().enumerate() {
            let mut card = frame.begin(column);
            card.content_ui.set_width(card.content_ui.available_width());
            contents(index, &mut card.content_ui);
            cards.push(card);
        }
        let height = cards
            .iter()
            .map(|card| card.content_ui.min_rect().height())
            .fold(0.0, f32::max);
        for (mut card, column) in cards.into_iter().zip(columns) {
            let mut bounds = card.content_ui.min_rect();
            bounds.max.y = bounds.min.y + height;
            card.content_ui.expand_to_include_rect(bounds);
            card.end(column);
        }
    });
}

#[cfg(windows)]
pub fn value_row(ui: &mut egui::Ui, label: impl FnOnce(&mut egui::Ui), value: &str) {
    ui.horizontal(|ui| {
        label(ui);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(egui::RichText::new(value).monospace().strong()).truncate())
                .on_hover_text(value);
        });
    });
}

pub fn meter(ui: &mut egui::Ui, load: Option<f32>, accent: Color32) {
    if let Some(load) = load {
        ui.add(
            egui::ProgressBar::new((load / 100.0).clamp(0.0, 1.0))
                .fill(accent)
                .desired_height(5.0),
        );
    } else {
        ui.add_space(5.0);
    }
}

pub fn pulse_icon() -> egui::IconData {
    let rows = [
        "................",
        "................",
        ".......##.......",
        ".......##.......",
        "......####......",
        "......####......",
        ".....##.##......",
        "######...##.....",
        "#####....##.####",
        ".........#####..",
        "..........###...",
        "..........##....",
        "................",
        "................",
        "................",
        "................",
    ];
    let rgba = rows
        .iter()
        .flat_map(|row| row.bytes())
        .flat_map(|pixel| {
            if pixel == b'#' {
                [84, 204, 255, 255]
            } else {
                [0; 4]
            }
        })
        .collect();
    egui::IconData {
        rgba,
        width: 16,
        height: 16,
    }
}
