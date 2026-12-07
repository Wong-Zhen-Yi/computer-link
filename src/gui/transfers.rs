//! The File transfers card: opens the two-pane file browser and shows any
//! running transfer activity while on the device view.

use eframe::egui::{self, Margin, RichText, Ui};

use super::widgets::{self, Button, Icon, Kind};
use super::{Gui, theme, view};

impl Gui {
    pub(super) fn transfers_card(
        &mut self,
        ui: &mut Ui,
        me: &str,
        available: bool,
        host_transfers: &[crate::transfer::ActiveTransfer],
        height: Option<f32>,
    ) {
        let target = self.selection.device.clone();
        let reachable = available && !target.is_empty();
        let mut open_two_pane = false;
        let mut dismiss_session: Option<usize> = None;

        widgets::card(ui, height, |ui| {
            let active =
                self.sessions.iter().filter(|s| s.is_transfer()).count() + host_transfers.len();
            widgets::card_header(
                ui,
                Some(Icon::Upload),
                "File transfers",
                |ui| {
                    if ui
                        .add_enabled(
                            reachable,
                            Button::new("Browse and sync files")
                                .icon(Icon::Folder)
                                .kind(Kind::Outline)
                                .height(26.0),
                        )
                        .on_hover_text(
                            "Open the two-pane file browser to send, get, or sync folders",
                        )
                        .on_disabled_hover_text("Select an online hosting device first")
                        .clicked()
                    {
                        open_two_pane = true;
                    }
                    super::files::speed_limit_button(
                        ui,
                        &mut self.transfer_speed_limit_mbps,
                        &mut self.speed_limit_input,
                    );
                },
                |ui| {
                    if active > 0 {
                        ui.label(
                            RichText::new(format!("{active} active"))
                                .font(theme::mono(11.5))
                                .color(theme::MUTED),
                        );
                    }
                },
            );

            let mut body = |ui: &mut Ui, dismiss: &mut Option<usize>| {
                if active == 0 {
                    egui::Frame::new()
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            let hint = if reachable {
                                format!(
                                    "Browse {me} and {target} side by side to send, get, or sync \
                                     folders."
                                )
                            } else {
                                "Select an online hosting device to browse and sync files."
                                    .to_owned()
                            };
                            ui.add(
                                egui::Label::new(RichText::new(hint).small().color(theme::MUTED))
                                    .wrap(),
                            );
                        });
                } else {
                    let mut drawn = 0;
                    for (i, session) in self.sessions.iter_mut().enumerate() {
                        if !session.is_transfer() {
                            continue;
                        }
                        if drawn > 0 {
                            widgets::rule(ui);
                        }
                        drawn += 1;
                        if view::transfer_session_row(ui, session, me) {
                            *dismiss = Some(i);
                        }
                    }
                    for transfer in host_transfers {
                        if drawn > 0 {
                            widgets::rule(ui);
                        }
                        drawn += 1;
                        view::host_transfer_row(ui, transfer, me);
                    }
                }
            };

            if height.is_some() {
                egui::ScrollArea::vertical()
                    .id_salt("file_transfers")
                    .auto_shrink([false, false])
                    .show(ui, |ui| body(ui, &mut dismiss_session));
            } else {
                body(ui, &mut dismiss_session);
            }
        });

        if open_two_pane {
            self.open_two_pane(ui.ctx(), target);
        }
        if let Some(i) = dismiss_session {
            self.sessions.remove(i);
        }
    }
}
