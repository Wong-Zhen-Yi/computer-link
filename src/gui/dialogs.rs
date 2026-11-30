//! The host settings window.

use std::path::PathBuf;

use eframe::egui::{self, RichText};

use super::Gui;
use super::view::{codec_setting, port_setting};
use crate::media;

impl Gui {
    pub(super) fn host_options(&mut self, ui: &mut egui::Ui) {
        let hosting = self.host.active();
        #[cfg(any(target_os = "linux", windows))]
        let changing = self.host_job.is_some();
        #[cfg(not(any(target_os = "linux", windows)))]
        let changing = false;
        ui.add_enabled_ui(!hosting && !changing, |ui| {
            let previous = self.settings.clone();
            ui.horizontal_wrapped(|ui| {
                port_setting(ui, "Host port", &mut self.settings.port);
                let encoders = self.capabilities.as_ref().map_or(&[][..], |c| &c.encoders);
                codec_setting(ui, "Encoder", &mut self.settings.encoder, encoders);
            });
            if self.settings.port != previous.port || self.settings.encoder != previous.encoder {
                self.save_host_settings(previous);
            }
        });
        ui.add_enabled_ui(!changing, |ui| {
            ui.collapsing("Received files", |ui| {
                ui.label(
                    RichText::new("Files your other devices send to this computer are saved here.")
                        .small()
                        .weak(),
                );
                let mut change = None;
                match &self.settings.received {
                    Some(folder) => {
                        ui.add(egui::Label::new(folder.display().to_string()).wrap());
                        ui.horizontal(|ui| {
                            if !folder.is_dir() {
                                ui.label(
                                    RichText::new("Unavailable").color(ui.visuals().error_fg_color),
                                );
                            }
                            if ui.small_button("Use Downloads").clicked() {
                                change = Some(None);
                            }
                        });
                    }
                    None => {
                        let downloads = crate::transfer::downloads()
                            .map(|d| d.display().to_string())
                            .unwrap_or_else(|e| e.to_string());
                        ui.add(egui::Label::new(format!("Downloads: {downloads}")).wrap());
                    }
                }
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.received_folder)
                            .hint_text("Absolute folder path")
                            .desired_width(240.0),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let path = self.received_folder.trim();
                    if (ui
                        .add_enabled(!path.is_empty(), egui::Button::new("Use folder"))
                        .clicked()
                        || enter)
                        && !path.is_empty()
                    {
                        change = Some(Some(PathBuf::from(path)));
                    }
                });
                if let Some(folder) = change {
                    self.set_received(folder);
                }
            });
        });
        ui.collapsing("Diagnostics", |ui| match &self.capabilities {
            Ok(c) => {
                ui.label(format!(
                    "H.264 encoders: {}",
                    media::format_candidates(&c.encoders)
                ));
                ui.label(format!(
                    "H.264 decoders: {}",
                    media::format_candidates(&c.decoders)
                ));
                ui.label(if c.desktop_audio {
                    "Desktop audio capture is supported on this OS"
                } else {
                    "Desktop audio capture is unavailable on this OS"
                });
            }
            Err(e) => {
                ui.colored_label(ui.visuals().error_fg_color, format!("{e:#}"));
            }
        });
    }
}
