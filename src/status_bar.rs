use egui::{RichText, Ui, Vec2};

use crate::theme;

/// Barre de statut du bas, façon "CHIP/FAST/TOTAL" original mais adaptée à Linux.
/// `running` signale les commandes en tâche de fond ; renvoie `true` quand
/// l'utilisateur clique dessus pour annuler.
pub fn show_status_bar(ui: &mut Ui, disk_free_label: &str, date_time_label: &str, running: Option<&str>) -> bool {
    let mut cancel = false;
    let size = Vec2::new(ui.available_width(), theme::STATUS_BAR_HEIGHT - 4.0);
    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.label(
            RichText::new(disk_free_label)
                .color(egui::Color32::BLACK)
                .size(theme::SMALL_TEXT_SIZE)
                .monospace(),
        );
        if let Some(running) = running {
            ui.add_space(16.0);
            let text = RichText::new(running).color(theme::HEADER_ACTIVE_BG).size(theme::SMALL_TEXT_SIZE).monospace().strong();
            cancel = ui.add(egui::Label::new(text).selectable(false).sense(egui::Sense::click())).clicked();
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(date_time_label)
                    .color(egui::Color32::BLACK)
                    .size(theme::SMALL_TEXT_SIZE)
                    .monospace(),
            );
        });
    });
    cancel
}
