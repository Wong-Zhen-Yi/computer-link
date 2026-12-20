//! Share the Tailscale power panel URL with a phone.

use std::net::SocketAddr;
use std::time::Duration;

use eframe::egui::{self, Color32, CornerRadius, Rect, RichText, Role, Sense, WidgetInfo, vec2};

use super::widgets::{self, Button, Kind};
use super::{Gui, theme};
use crate::{phone, tailnet};

#[derive(Default)]
pub(super) struct Panel {
    link: Option<Link>,
    /// What the last action did: a message, or an error.
    notice: Option<Result<String, String>>,
}

struct Link {
    url: String,
    address: SocketAddr,
    modules: usize,
    texture: egui::TextureHandle,
}

impl Link {
    fn new(ctx: &egui::Context, status: &phone::Status) -> anyhow::Result<Self> {
        const QUIET_ZONE: usize = 4;
        let url = phone::panel_url(status.address);
        let code = qrcode::QrCode::new(url.as_bytes())
            .map_err(|e| anyhow::anyhow!("could not generate phone panel QR code: {e}"))?;
        let width = code.width();
        let total = width + 2 * QUIET_ZONE;
        let mut pixels = vec![Color32::WHITE; total * total];
        for (index, color) in code.to_colors().into_iter().enumerate() {
            if color == qrcode::Color::Dark {
                let x = index % width + QUIET_ZONE;
                let y = index / width + QUIET_ZONE;
                pixels[y * total + x] = Color32::BLACK;
            }
        }
        let image = egui::ColorImage::new([total, total], pixels);
        let texture = ctx.load_texture(
            format!("phone_qr_{}", status.address),
            image,
            egui::TextureOptions::NEAREST,
        );
        Ok(Self {
            url,
            address: status.address,
            modules: total,
            texture,
        })
    }

    fn draw(&self, ui: &mut egui::Ui) {
        let total = self.modules;
        let max_side = ui.available_width().min(240.0).max(total as f32);
        let module = (max_side / total as f32).floor().max(1.0);
        let (rect, response) =
            ui.allocate_exact_size(vec2(module, module) * total as f32, Sense::hover());
        response.widget_info(|| {
            WidgetInfo::labeled(
                Role::Image,
                true,
                "Phone power panel QR code. Scan with your phone camera while connected to Tailscale.",
            )
        });
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::same(8), Color32::WHITE);
        let uv = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        painter.image(self.texture.id(), rect, uv, Color32::WHITE);
    }
}

/// Muted help text that wraps.
fn help(ui: &mut egui::Ui, text: impl Into<String>) {
    let text = RichText::new(text.into()).small().color(theme::MUTED);
    ui.add(egui::Label::new(text).wrap());
}

impl Gui {
    pub(super) fn phone_window(&mut self, ctx: &egui::Context, me: Option<&tailnet::Node>) {
        let Some(mut panel) = self.phone_panel.take() else {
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
        let (_, dismissed) = widgets::dialog(ctx, "phone_power_panel", 400.0, |ui| {
            close = widgets::dialog_header(ui, "Phone panel", true);
            help(
                ui,
                "Control sleep, wake, restart and shutdown from your phone. Tailscale is the \
                 login: use the same account on the phone. For wake, open the panel on a computer \
                 running Computer Link that stays awake on the target's network.",
            );
            ui.add_space(4.0);

            match &status {
                Some(status) if status.problem.is_none() => {
                    if panel
                        .link
                        .as_ref()
                        .is_none_or(|link| link.address != status.address)
                    {
                        match Link::new(ctx, status) {
                            Ok(link) => panel.link = Some(link),
                            Err(e) => {
                                panel.link = None;
                                panel.notice = Some(Err(format!("{e:#}")));
                            }
                        }
                    }
                    if let Some(link) = panel.link.as_ref() {
                        help(
                            ui,
                            "Connect Tailscale on your phone, then scan this code or open the \
                             link. Any phone on your Tailscale account can use the panel.",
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
                            .accessible_name("Phone panel link");
                            if ui.add(copy).clicked() {
                                ctx.copy_text(link.url.clone());
                                panel.notice = Some(Ok("Link copied.".into()));
                            }
                        });
                    }
                }
                Some(status) => {
                    let problem = status.problem.as_deref().unwrap_or_default();
                    let text = RichText::new(problem).color(theme::RED);
                    ui.add(egui::Label::new(text).wrap());
                }
                None if !ready => {
                    ui.label("Start the phone power service to open the panel.");
                    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                    if ui
                        .add(Button::new("Start phone power").kind(Kind::Primary))
                        .clicked()
                    {
                        match std::env::current_exe()
                            .map_err(anyhow::Error::from)
                            .and_then(|exe| {
                                let _ = crate::settings::Settings::update(|settings| {
                                    settings.power_agent = true;
                                    Ok(())
                                });
                                phone::start(&exe)
                            }) {
                            Ok(()) => {
                                self.settings.power_agent = true;
                                panel.notice = None;
                            }
                            Err(e) => panel.notice = Some(Err(format!("{e:#}"))),
                        }
                    }
                }
                None => {
                    ui.horizontal_wrapped(|ui| {
                        ui.add(widgets::Spinner::default());
                        let text = "Waiting for the phone power service and Tailscale…";
                        ui.add(egui::Label::new(RichText::new(text).color(theme::MUTED)).wrap());
                    });
                }
            }
            if let Some(notice) = &panel.notice {
                let (text, color) = match notice {
                    Ok(text) => (text, theme::GREEN),
                    Err(text) => (text, theme::RED),
                };
                ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
            }
        });
        if !close && !dismissed {
            // Poll at 1 Hz only while waiting for the service/address; once the
            // static QR is shown, recheck gently so an open dialog stays idle.
            let wait = if status.as_ref().is_some_and(|s| s.problem.is_none()) {
                Duration::from_secs(10)
            } else {
                Duration::from_secs(1)
            };
            ctx.request_repaint_after(wait);
            self.phone_panel = Some(panel);
        }
    }
}
