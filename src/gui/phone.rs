//! Enroll a phone in the Tailscale power panel.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Rect, RichText, Role, Sense, WidgetInfo, vec2};

use super::widgets::{self, Button, Kind};
use super::{Gui, theme};
use crate::{phone, tailnet};

#[derive(Default)]
pub(super) struct Pairing {
    link: Option<Link>,
    confirm_unpair: bool,
    /// What the last action did: a message, or an error.
    notice: Option<Result<String, String>>,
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
        let max_side = ui.available_width().min(240.0).max(total as f32);
        let module = (max_side / total as f32).floor().max(1.0);
        let (rect, response) =
            ui.allocate_exact_size(vec2(module, module) * total as f32, Sense::hover());
        response.widget_info(|| {
            WidgetInfo::labeled(
                Role::Image,
                true,
                "Phone pairing QR code. Scan with your phone camera while connected to Tailscale.",
            )
        });
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::same(8), Color32::WHITE);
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

/// Muted help text that wraps.
fn help(ui: &mut egui::Ui, text: impl Into<String>) {
    let text = RichText::new(text.into()).small().color(theme::MUTED);
    ui.add(egui::Label::new(text).wrap());
}

impl Gui {
    pub(super) fn phone_window(&mut self, ctx: &egui::Context, me: Option<&tailnet::Node>) {
        let Some(mut pairing) = self.phone_pairing.take() else {
            return;
        };
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let ready = crate::hosting::power_agent_running().unwrap_or(false);
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        let ready = true;
        let status = phone::read_status().filter(|status| {
            ready
                && me.is_some_and(|me| {
                    me.ipv4() == Some(status.address.ip()) && me.user_id == status.owner
                })
        });
        let mut close = false;
        let (_, dismissed) = widgets::dialog(ctx, "phone_power_pairing", 400.0, |ui| {
            close = widgets::dialog_header(ui, "Pair phone", true);
            help(
                ui,
                "Control sleep, wake, restart and shutdown from your phone. For wake, pair with a \
                 computer running Computer Link that stays awake on the target's network.",
            );
            ui.add_space(4.0);

            if pairing.confirm_unpair {
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                    pairing.confirm_unpair = false;
                    return;
                }
                ui.label(
                    RichText::new("Remove access for every phone paired with this computer?")
                        .font(theme::semibold(13.0)),
                );
                help(ui, "Each phone has to pair again to use the power panel.");
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(Button::new("Unpair all").kind(Kind::Danger))
                        .clicked()
                    {
                        match phone::unpair_all() {
                            Ok(()) => {
                                pairing.link = None;
                                pairing.notice = Some(Ok("All phones unpaired.".into()));
                            }
                            Err(e) => pairing.notice = Some(Err(format!("{e:#}"))),
                        }
                        pairing.confirm_unpair = false;
                    }
                    if ui.add(Button::new("Cancel").kind(Kind::Ghost)).clicked() {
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
                        help(
                            ui,
                            "Connect Tailscale on your phone, then scan this code or open the \
                             link. Each code works once and expires in five minutes.",
                        );
                        ui.add_space(4.0);
                        ui.vertical_centered(|ui| link.draw(ui));
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let copy = Button::new("Copy link");
                            let width = (ui.available_width()
                                - copy.width(ui)
                                - ui.spacing().item_spacing.x)
                                .max(120.0);
                            let mut url = link.url.as_str();
                            ui.add(
                                egui::TextEdit::singleline(&mut url)
                                    .font(theme::mono(11.5))
                                    .margin(egui::Margin::symmetric(8, 6))
                                    .desired_width(width),
                            )
                            .accessible_name("Pairing link");
                            if ui.add(copy).clicked() {
                                ctx.copy_text(link.url.clone());
                                pairing.notice = Some(Ok("Link copied.".into()));
                            }
                        });
                        let left = link.expires.saturating_duration_since(Instant::now());
                        ui.label(
                            RichText::new(format!(
                                "Expires in {}:{:02}",
                                left.as_secs() / 60,
                                left.as_secs() % 60
                            ))
                            .font(theme::mono(11.5))
                            .color(theme::MUTED),
                        );
                    }
                    let (label, kind) = if link.is_some() {
                        ("Generate new code", Kind::Normal)
                    } else {
                        ("Generate pairing code", Kind::Primary)
                    };
                    if ui.add(Button::new(label).kind(kind)).clicked() {
                        match Link::new(status) {
                            Ok(link) => {
                                pairing.link = Some(link);
                                pairing.notice = None;
                            }
                            Err(e) => pairing.notice = Some(Err(format!("{e:#}"))),
                        }
                    }
                }
                Some(status) => {
                    let problem = status.problem.as_deref().unwrap_or_default();
                    let text = RichText::new(problem).color(theme::RED);
                    ui.add(egui::Label::new(text).wrap());
                }
                None if !ready => {
                    ui.label("Start the phone power service to pair a phone.");
                    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                    if ui
                        .add(Button::new("Start phone power").kind(Kind::Primary))
                        .clicked()
                    {
                        match std::env::current_exe()
                            .map_err(anyhow::Error::from)
                            .and_then(|exe| phone::start(&exe))
                        {
                            Ok(()) => pairing.notice = None,
                            Err(e) => pairing.notice = Some(Err(format!("{e:#}"))),
                        }
                    }
                }
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        let text = "Waiting for the phone power service and Tailscale…";
                        ui.label(RichText::new(text).color(theme::MUTED));
                    });
                }
            }
            if let Some(notice) = &pairing.notice {
                let (text, color) = match notice {
                    Ok(text) => (text, theme::GREEN),
                    Err(text) => (text, theme::RED),
                };
                ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
            }
            ui.add_space(6.0);
            widgets::rule(ui);
            ui.add_space(6.0);
            let unpair = Button::new("Unpair all phones…").kind(Kind::Ghost);
            if ui
                .add(unpair)
                .on_hover_text("Remove access for every phone paired with this computer")
                .clicked()
            {
                pairing.confirm_unpair = true;
            }
        });
        if !close && !dismissed {
            ctx.request_repaint_after(Duration::from_secs(1));
            self.phone_pairing = Some(pairing);
        }
    }
}
