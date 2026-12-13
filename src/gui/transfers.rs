//! The Transfers tab inside the Screen card: opens the two-pane file browser
//! and shows any running transfer activity without shrinking the screen area.

use eframe::egui::{self, Align, CornerRadius, Layout, Margin, Rect, RichText, Ui, vec2};

use super::widgets::{self, Button, Icon, Kind};
use super::{Gui, theme, view};

impl Gui {
    pub(super) fn transfers_well(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        me: &str,
        available: bool,
        host_transfers: &[crate::transfer::ActiveTransfer],
    ) {
        let target = self.selection.device.clone();
        let reachable = available && !target.is_empty();
        let mut open_two_pane = false;
        let mut dismiss_session: Option<usize> = None;

        let painter = ui.painter_at(rect);
        let well = rect.shrink(12.0);
        painter.rect_filled(well, CornerRadius::same(6), theme::BG);

        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(well)
                .layout(Layout::top_down(Align::Min)),
        );
        child.set_clip_rect(well);
        let ui = &mut child;

        let active =
            self.sessions.iter().filter(|s| s.is_transfer()).count() + host_transfers.len();

        egui::Frame::new()
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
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
                    if active > 0 {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{active} active"))
                                    .font(theme::mono(11.5))
                                    .color(theme::MUTED),
                            );
                            widgets::icon(ui, Icon::Upload, 14.0, theme::MUTED);
                        });
                    }
                });
            });
        widgets::rule(ui);

        egui::ScrollArea::vertical()
            .id_salt("file_transfers")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if active == 0 {
                    egui::Frame::new()
                        .inner_margin(Margin::symmetric(14, 12))
                        .show(ui, |ui| {
                            let hint = if reachable {
                                format!(
                                    "No active transfers. Drop files here to send to {target}, \
                                     or browse {me} and {target} side by side to drag, send, \
                                     get, or sync folders."
                                )
                            } else {
                                "No active transfers. Select an online hosting device to browse \
                                 and sync files."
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
                            dismiss_session = Some(i);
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
            });

        if open_two_pane {
            self.open_two_pane(ui.ctx(), target);
        }
        if let Some(i) = dismiss_session {
            self.sessions.remove(i);
        }
    }
}
