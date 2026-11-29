//! The host settings and phone pairing windows.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};

use super::view::{codec_setting, port_setting};
use super::{Gui, theme, widgets};
use crate::tailnet::Node;
use crate::{library, media, web};

impl Gui {
    pub(super) fn host_options(&mut self, ui: &mut egui::Ui) {
        let hosting = self.host.active();
        #[cfg(target_os = "linux")]
        let changing = self.host_job.is_some();
        #[cfg(not(target_os = "linux"))]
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
            ui.collapsing("Shared video folders", |ui| {
                let mut remove = None;
                for (index, folder) in self.settings.libraries.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(folder.display().to_string());
                        if ui.small_button("Remove").clicked() {
                            remove = Some(index);
                        }
                    });
                }
                if let Some(index) = remove {
                    let previous = self.settings.clone();
                    self.settings.libraries.remove(index);
                    self.save_host_settings(previous);
                }
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.library_folder)
                            .hint_text("Absolute folder path")
                            .desired_width(240.0),
                    );
                    if ui
                        .add_enabled(
                            !self.library_folder.trim().is_empty()
                                && self.settings.libraries.len() < library::MAX_ROOTS,
                            egui::Button::new("Share folder"),
                        )
                        .clicked()
                    {
                        self.add_library();
                    }
                });
            });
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

    /// A QR code a phone or tablet scans to open the phone web app in Chrome.
    pub(super) fn pairing_window(&mut self, ctx: &egui::Context, me: Option<&Node>) {
        if self
            .phone_read
            .is_none_or(|t| t.elapsed() > Duration::from_secs(2))
        {
            self.phone = web::read_status();
            self.phone_read = Some(Instant::now());
        }
        let status = self.phone.clone();
        let url = status
            .as_ref()
            .map(|s| s.url.clone())
            .filter(|url| !url.is_empty())
            .or_else(|| {
                me.map(Node::dns)
                    .filter(|dns| !dns.is_empty())
                    .map(|dns| web::url(dns, self.settings.port))
            });
        let hosting = !cfg!(target_os = "linux") || self.host.active();
        let mut open = true;
        egui::Window::new("Pair a phone or tablet")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(380.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                let (text, color) = match &status {
                    _ if !hosting => (
                        "Start hosting first. This computer serves the phone app.".to_string(),
                        theme::AMBER,
                    ),
                    Some(s) if s.ready => (
                        "Ready. Scan the code with your phone's camera.".to_string(),
                        theme::GREEN,
                    ),
                    Some(web::Status {
                        problem: Some(why), ..
                    }) => (
                        format!("Phone access is off: {why}"),
                        ui.visuals().error_fg_color,
                    ),
                    Some(_) => (
                        "Getting an HTTPS certificate from Tailscale…".to_string(),
                        theme::AMBER,
                    ),
                    None => (
                        "Waiting for the host. Restart hosting if this doesn't change.".to_string(),
                        theme::AMBER,
                    ),
                };
                ui.horizontal(|ui| {
                    widgets::dot(ui, color);
                    ui.add(egui::Label::new(RichText::new(text).strong()).wrap());
                });
                let Some(url) = url else {
                    ui.label("Turn on MagicDNS in the Tailscale admin console to get a link.");
                    return;
                };
                let link = format!("{url}?paired");
                ui.vertical_centered(|ui| qr_code(ui, &link, 232.0));
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&url).monospace());
                    if ui.small_button("Copy").clicked() {
                        ui.ctx().copy_text(url.clone());
                    }
                });
                ui.separator();
                for step in [
                    "1. Install Tailscale on the phone or tablet and sign in with this account.",
                    "2. Scan the code and open the link in Chrome.",
                    "3. Add ORD to the Home screen from Chrome's menu to open it like an app.",
                ] {
                    ui.add(egui::Label::new(step).wrap());
                }
                ui.label(
                    RichText::new(
                        "The page lists the computers you can connect to. Phones and tablets \
                         can't host, so they never appear under the device list.",
                    )
                    .small()
                    .weak(),
                );
            });
        if !open {
            self.pairing = false;
        }
    }
}

/// Draws `text` as a QR code, with the quiet zone scanners need around it.
fn qr_code(ui: &mut egui::Ui, text: &str, size: f32) {
    let Ok(code) = qrcode::QrCode::new(text.as_bytes()) else {
        ui.label("This address is too long for a QR code.");
        return;
    };
    let modules = code.width();
    const QUIET: usize = 4;
    let total = modules + 2 * QUIET;
    let cell = (size / total as f32).floor().max(1.0);
    let side = cell * total as f32;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, Color32::WHITE);
    for (i, color) in code.to_colors().into_iter().enumerate() {
        if color != qrcode::Color::Dark {
            continue;
        }
        let (x, y) = ((i % modules + QUIET) as f32, (i / modules + QUIET) as f32);
        let min = rect.min + egui::vec2(x * cell, y * cell);
        painter.rect_filled(
            egui::Rect::from_min_size(min, egui::vec2(cell, cell)),
            0.0,
            Color32::BLACK,
        );
    }
}
