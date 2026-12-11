//! The host settings dialog.

use eframe::egui::{self, RichText};

use super::view::{codec_setting, port_setting};
use super::widgets;
use super::{Gui, theme};
use crate::media;

impl Gui {
    /// A dialog, so Escape or a click beside it closes it, and it stays
    /// inside the window however small that is.
    pub(super) fn host_settings_window(&mut self, ctx: &egui::Context) {
        let (close, dismissed) = widgets::dialog(ctx, "host_settings", 440.0, |ui| {
            let close = widgets::dialog_header(ui, "Host settings", true);
            let height = (ctx.content_rect().height() - 160.0).max(160.0);
            egui::ScrollArea::vertical()
                .max_height(height)
                .auto_shrink([false, true])
                .show(ui, |ui| self.host_options(ui));
            close
        });
        if close || dismissed {
            self.host_settings = false;
        }
    }

    fn host_options(&mut self, ui: &mut egui::Ui) {
        let hosting = self.is_hosting();
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let changing = self.host_job.is_running();
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        let changing = false;
        if hosting {
            let text =
                "Stop hosting to change the port or encoder. They apply when hosting starts.";
            ui.add(egui::Label::new(RichText::new(text).small().color(theme::MUTED)).wrap());
        }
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
            let previous = self.settings.clone();
            ui.add(widgets::switch(
                &mut self.settings.clipboard_sync,
                "Sync clipboard across devices",
            ))
            .on_hover_text(
                "Keep plain-text copies synced in the background with your other online hosting \
                 devices, even when Computer Link's window is closed",
            );
            if self.settings.clipboard_sync != previous.clipboard_sync {
                self.save_host_settings(previous);
            }
            ui.add_space(4.0);
            let received = egui::CollapsingHeader::new("Received files").default_open(true);
            received.show(ui, |ui| {
                let received_label = ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Files your other devices send to this computer are saved here.",
                        )
                        .small()
                        .weak(),
                    )
                    .wrap(),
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
                    let edit = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.received_folder)
                                .hint_text("Folder path, such as ~/Received")
                                .desired_width(210.0),
                        )
                        .labelled_by(received_label.id);
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let path = self.received_folder.trim();
                    if (ui
                        .add_enabled(!path.is_empty(), egui::Button::new("Use folder"))
                        .clicked()
                        || enter)
                        && !path.is_empty()
                    {
                        // `~` and relative paths start at the home folder,
                        // as when another device picks the folder.
                        match crate::transfer::chosen_folder(path) {
                            Ok(folder) => change = Some(Some(folder)),
                            Err(e) => self.notice = Some(format!("{e:#}")),
                        }
                    }
                    if ui
                        .add_enabled(self.picking.is_none(), egui::Button::new("Browse…"))
                        .clicked()
                    {
                        self.pick(ui.ctx(), super::Pick::ReceivedFolder);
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
