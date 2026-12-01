//! Enroll a phone in the Tailscale power panel.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Rect, Sense, vec2};

use super::Gui;
use crate::{phone, tailnet};

#[derive(Default)]
pub(super) struct Pairing {
    link: Option<Link>,
    confirm_unpair: bool,
    notice: Option<String>,
}

struct Link {
    url: String,
    address: SocketAddr,
    expires: Instant,
    code: qrcode::QrCode,
}

impl Link {
    fn new(status: &phone::Status) -> anyhow::Result<Self> {
        let expires = Instant::now() + phone::CODE_LIFETIME;
        let url = phone::new_link(status.address, status.owner)?;
        let code = qrcode::QrCode::new(url.as_bytes())
            .map_err(|e| anyhow::anyhow!("could not generate pairing QR code: {e}"))?;
        Ok(Self {
            url,
            address: status.address,
            expires,
            code,
        })
    }

    fn draw(&self, ui: &mut egui::Ui) {
        const QUIET_ZONE: usize = 4;
        let width = self.code.width();
        let total = width + 2 * QUIET_ZONE;
        let module = (240.0 / total as f32).floor();
        let (rect, _) = ui.allocate_exact_size(vec2(module, module) * total as f32, Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, Color32::WHITE);
        for (index, color) in self.code.to_colors().into_iter().enumerate() {
            if color == qrcode::Color::Dark {
                let x = (index % width + QUIET_ZONE) as f32 * module;
                let y = (index / width + QUIET_ZONE) as f32 * module;
                painter.rect_filled(
                    Rect::from_min_size(rect.min + vec2(x, y), vec2(module, module)),
                    0.0,
                    Color32::BLACK,
                );
            }
        }
    }
}

impl Gui {
    pub(super) fn phone_window(&mut self, ctx: &egui::Context, me: Option<&tailnet::Node>) {
        let Some(mut pairing) = self.phone_pairing.take() else {
            return;
        };
        #[cfg(any(target_os = "linux", windows))]
        let ready = crate::hosting::power_agent_running().unwrap_or(false);
        #[cfg(not(any(target_os = "linux", windows)))]
        let ready = true;
        let status = phone::read_status().filter(|status| {
            ready
                && me.is_some_and(|me| {
                    me.ipv4() == Some(status.address.ip()) && me.user_id == status.owner
                })
        });
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::unique("phone_power_pairing")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("Pair phone");
            ui.label("Control sleep, wake and shutdown from your phone.");
            ui.label("For Wake, pair with a computer running Computer Link that stays awake on the target’s LAN.");
            ui.separator();

            if pairing.confirm_unpair {
                ui.label("Remove access for every phone paired with this computer?");
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        pairing.confirm_unpair = false;
                    }
                    if ui.button("Unpair all").clicked() {
                        match phone::unpair_all() {
                            Ok(()) => {
                                pairing.link = None;
                                pairing.notice = Some("All phones unpaired.".into());
                            }
                            Err(e) => pairing.notice = Some(format!("{e:#}")),
                        }
                        pairing.confirm_unpair = false;
                    }
                });
                return;
            }

            match &status {
                Some(status) if status.problem.is_none() => {
                    let link = pairing.link.as_ref().filter(|link| {
                        link.address == status.address && link.expires > Instant::now()
                    });
                    if let Some(link) = link {
                        ui.label("Connect Tailscale on your phone, then scan or open this link. Each code works once and expires in five minutes.");
                        ui.vertical_centered(|ui| link.draw(ui));
                        let mut url = link.url.as_str();
                        ui.add(egui::TextEdit::singleline(&mut url).desired_width(f32::INFINITY));
                        if ui.button("Copy link").clicked() {
                            ctx.copy_text(link.url.clone());
                            pairing.notice = Some("Link copied.".into());
                        }

                    }
                    let button = if pairing.link.is_some() { "Generate new code" } else { "Generate pairing code" };
                    if ui.button(button).clicked() {
                        match Link::new(status) {
                            Ok(link) => {
                                pairing.link = Some(link);
                                pairing.notice = None;
                            }
                            Err(e) => pairing.notice = Some(format!("{e:#}")),
                        }
                    }
                }
                Some(status) => {
                    ui.colored_label(ui.visuals().error_fg_color, status.problem.as_deref().unwrap_or_default());
                }
                None if !ready => {
                    ui.label("Start the phone power service to pair a phone.");
                    #[cfg(any(target_os = "linux", windows))]
                    if ui.button("Start phone power").clicked() {
                        match std::env::current_exe().map_err(anyhow::Error::from).and_then(|exe| phone::start(&exe)) {
                            Ok(()) => pairing.notice = None,
                            Err(e) => pairing.notice = Some(format!("{e:#}")),
                        }
                    }
                }
                None => {
                    ui.label("Waiting for the phone power service and Tailscale.");
                }
            }
            if let Some(notice) = &pairing.notice {
                ui.label(notice);
            }
            ui.separator();
            ui.horizontal(|ui| {
                close = ui.button("Close").clicked();
                if ui.button("Unpair all phones…").clicked() {
                    pairing.confirm_unpair = true;
                }
            });
        });
        if !close && !modal.should_close() {
            ctx.request_repaint_after(Duration::from_secs(1));
            self.phone_pairing = Some(pairing);
        }
    }
}
