//! Help → Updates, and the menu-bar notice when an update is ready to install.

use eframe::egui;

use crate::update::{Status, UpdateChannel};

use super::SqlKraftApp;

impl SqlKraftApp {
    pub(super) fn update_menu(&mut self, ui: &mut egui::Ui) {
        let busy = matches!(self.updater.status(), Status::Checking | Status::Downloading(_));
        if ui.add_enabled(!busy, egui::Button::new("Check for Updates")).clicked() {
            self.check_for_updates(true);
        }
        ui.menu_button("Update Channel", |ui| {
            for c in [UpdateChannel::Stable, UpdateChannel::Beta, UpdateChannel::Off] {
                if ui.radio_value(&mut self.settings.update_channel, c, c.label()).changed() {
                    self.settings.save();
                    if c != UpdateChannel::Off {
                        self.check_for_updates(false);
                    }
                }
            }
        });
    }

    /// Right-aligned in the menu bar while an update downloads or waits for the app to close.
    pub(super) fn update_indicator(&mut self, ui: &mut egui::Ui) {
        let status = self.updater.status();
        if !matches!(status, Status::Downloading(_) | Status::Ready(_)) {
            return;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| match status {
            Status::Ready(v) => {
                if ui.small_button("Restart now").on_hover_text("Close SQLKraft, install the update and start it again").clicked() {
                    self.restart_after_update = true;
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                ui.label(format!("⬆ SQLKraft {v} installs when you close"));
            }
            Status::Downloading(v) => {
                ui.weak(format!("Downloading SQLKraft {v}…"));
            }
            _ => {}
        });
    }
}
