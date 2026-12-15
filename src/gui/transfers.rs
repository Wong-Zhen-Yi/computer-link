//! The Transfers tab inside the Screen card: drop zone, quick send actions,
//! destination/received folder cards, and running transfer activity without
//! shrinking the screen area.

use std::path::PathBuf;

use eframe::egui::{
    self, Align, CornerRadius, Layout, Margin, Rect, RichText, Shape, Stroke, Ui, pos2, vec2,
};

use super::widgets::{self, Button, Icon, Kind};
use super::{Gui, Pick, open_in_file_manager, theme, view};
use crate::lan::Route;

enum TransferAction {
    OpenTwoPane,
    SendFiles,
    SendFolder,
    OpenReceived(PathBuf),
    PickReceived,
    StartLocalHosting,
}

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
        let local = self.is_local_topology_target(&target) && !target.is_empty();
        let reachable = available && !target.is_empty() && !local;
        let picking = self.picking.is_some();
        let os_hovering = ui.input(|i| !i.raw.hovered_files.is_empty());
        let mut action: Option<TransferAction> = None;
        let mut dismiss_session: Option<usize> = None;

        let painter = ui.painter_at(rect);
        let well = rect.shrink(12.0);
        painter.rect_filled(well, CornerRadius::same(6), theme::BG);

        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(well)
                .layout(Layout::top_down(Align::Min)),
        );
        child.set_clip_rect(well.intersect(child.clip_rect()));
        let ui = &mut child;

        let active =
            self.sessions.iter().filter(|s| s.is_transfer()).count() + host_transfers.len();

        let disabled_reason = if local {
            "Select another computer to send files".to_owned()
        } else if !target.is_empty() {
            format!("Start hosting on {target} to send or browse files")
        } else {
            "Select an online hosting device first".to_owned()
        };
        let hosting_local = self.host.active();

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
                        .on_disabled_hover_text(&disabled_reason)
                        .clicked()
                    {
                        action = Some(TransferAction::OpenTwoPane);
                    }
                    if ui
                        .add_enabled(
                            reachable && !picking,
                            Button::new("Send files…")
                                .icon(Icon::Upload)
                                .kind(Kind::Normal)
                                .height(26.0),
                        )
                        .on_hover_text(format!("Choose files to send to {target}"))
                        .on_disabled_hover_text(&disabled_reason)
                        .clicked()
                    {
                        action = Some(TransferAction::SendFiles);
                    }
                    if ui
                        .add_enabled(
                            reachable && !picking,
                            Button::new("Send folder…")
                                .icon(Icon::Folder)
                                .kind(Kind::Normal)
                                .height(26.0),
                        )
                        .on_hover_text(format!("Choose a folder to send to {target}"))
                        .on_disabled_hover_text(&disabled_reason)
                        .clicked()
                    {
                        action = Some(TransferAction::SendFolder);
                    }
                    super::files::speed_limit_button(
                        ui,
                        &mut self.transfer_speed_limit_mbps,
                        &mut self.speed_limit_input,
                    );
                    if active > 0 {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            widgets::icon(ui, Icon::Upload, 14.0, theme::MUTED);
                            ui.label(
                                RichText::new(format!("{active} active"))
                                    .font(theme::mono(11.5))
                                    .color(theme::MUTED),
                            );
                        });
                    }
                });
            });
        widgets::rule(ui);

        let send_dest = self.send_folders.get(&target).cloned();
        let route_name = route_label(self.route_to(&target));
        let speed_name = speed_label(self.transfer_speed_limit_mbps);
        let received_dir = self
            .settings
            .received
            .clone()
            .or_else(|| crate::transfer::downloads().ok());

        let body_height = ui.available_height();
        egui::ScrollArea::vertical()
            .id_salt("file_transfers")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if active == 0 {
                    egui::Frame::new()
                        .inner_margin(Margin::same(14))
                        .show(ui, |ui| {
                            // Size the drop zone so it fills the well cleanly without leaving
                            // dead space below the destination cards on tall windows.
                            let cards_reserve = if ui.available_width() >= 500.0 {
                                134.0
                            } else {
                                256.0
                            };
                            let drop_min_h =
                                (body_height - cards_reserve - 40.0).clamp(168.0, 280.0);

                            if let Some(a) = drop_zone_card(
                                ui,
                                drop_min_h,
                                me,
                                &target,
                                reachable,
                                local,
                                picking,
                                os_hovering,
                            ) {
                                action = Some(a);
                            }

                            ui.add_space(12.0);

                            if let Some(a) = destination_cards(
                                ui,
                                me,
                                &target,
                                reachable,
                                hosting_local,
                                picking,
                                send_dest.as_deref(),
                                route_name,
                                &speed_name,
                                received_dir.as_ref(),
                            ) {
                                action = Some(a);
                            }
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
                    widgets::rule(ui);
                    egui::Frame::new()
                        .inner_margin(Margin::same(14))
                        .show(ui, |ui| {
                            if let Some(a) = destination_cards(
                                ui,
                                me,
                                &target,
                                reachable,
                                hosting_local,
                                picking,
                                send_dest.as_deref(),
                                route_name,
                                &speed_name,
                                received_dir.as_ref(),
                            ) {
                                action = Some(a);
                            }
                        });
                }
            });

        match action {
            Some(TransferAction::OpenTwoPane) => self.open_two_pane(ui.ctx(), target),
            Some(TransferAction::SendFiles) => self.pick(ui.ctx(), Pick::SendFiles(target)),
            Some(TransferAction::SendFolder) => self.pick(ui.ctx(), Pick::SendFolder(target)),
            Some(TransferAction::OpenReceived(path)) => {
                if let Err(e) = open_in_file_manager(&path) {
                    self.notice = Some(format!("{e:#}"));
                }
            }
            Some(TransferAction::PickReceived) => self.pick(ui.ctx(), Pick::ReceivedFolder),
            Some(TransferAction::StartLocalHosting) => {
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                self.host_action(ui.ctx(), crate::hosting::start());
            }
            None => {}
        }
        if let Some(i) = dismiss_session {
            self.sessions.remove(i);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn drop_zone_card(
    ui: &mut Ui,
    min_height: f32,
    me: &str,
    target: &str,
    reachable: bool,
    local: bool,
    picking: bool,
    os_hovering: bool,
) -> Option<TransferAction> {
    let mut action = None;
    let width = ui.available_width();
    let highlight = os_hovering && reachable;
    let border_color = if highlight {
        theme::ACCENT
    } else if reachable {
        theme::CONTROL_BORDER
    } else {
        theme::LINE_STRONG
    };
    let fill = if highlight {
        theme::ACCENT_SOFT
    } else {
        theme::PANEL
    };

    let response = egui::Frame::new()
        .fill(fill)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(20, 20))
        .show(ui, |ui| {
            ui.set_min_width((width - 40.0).max(0.0));
            ui.set_min_height((min_height - 40.0).max(120.0));

            ui.with_layout(Layout::top_down(Align::Center), |ui| {
                // Vertically center the content block when the well is tall.
                let content_h = 136.0;
                let extra = (ui.available_height() - content_h).max(0.0);
                if extra > 4.0 {
                    ui.add_space((extra * 0.45).floor());
                }

                // Circular icon badge.
                let (badge_rect, _) =
                    ui.allocate_exact_size(vec2(44.0, 44.0), egui::Sense::hover());
                let badge_bg = if reachable {
                    theme::ACCENT_SOFT
                } else {
                    theme::RAISED
                };
                let badge_fg = if reachable {
                    theme::ACCENT
                } else {
                    theme::MUTED
                };
                ui.painter()
                    .circle_filled(badge_rect.center(), 22.0, badge_bg);
                let icon_rect = Rect::from_center_size(badge_rect.center(), vec2(20.0, 20.0));
                widgets::paint_icon(ui.painter(), icon_rect, Icon::Upload, badge_fg);

                ui.add_space(10.0);

                let title = if reachable {
                    format!("Drop files or folders here to send to {target}")
                } else if local {
                    "Select another computer to send files".to_owned()
                } else if !target.is_empty() {
                    format!("{target} isn't hosting")
                } else {
                    "Select an online hosting device to transfer files".to_owned()
                };
                ui.label(
                    RichText::new(title)
                        .font(theme::semibold(14.5))
                        .color(theme::TEXT),
                );

                ui.add_space(4.0);

                let subtitle = if reachable {
                    if me.is_empty() {
                        "Transfers run directly over your fastest connection and resume if \
                         interrupted, or open the two-pane browser to drag, get, or sync folders."
                            .to_owned()
                    } else {
                        format!(
                            "Transfers run directly over your fastest connection and resume if \
                             interrupted. Browse {me} and {target} side by side to drag, get, or \
                             sync folders."
                        )
                    }
                } else if local {
                    "Other devices can still send files to this computer while hosting is on."
                        .to_owned()
                } else if !target.is_empty() {
                    format!(
                        "Start hosting on {target} first, then drop files here or open the \
                         two-pane file browser."
                    )
                } else {
                    "Once a hosting device is online and selected, drop files here or open the \
                     two-pane file browser."
                        .to_owned()
                };
                let max_text_w = ui.available_width().min(480.0);
                ui.allocate_ui_with_layout(
                    vec2(max_text_w, 0.0),
                    Layout::top_down(Align::Center),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(subtitle)
                                    .font(theme::regular(12.5))
                                    .color(theme::MUTED),
                            )
                            .wrap(),
                        );
                    },
                );

                if reachable {
                    ui.add_space(14.0);

                    // Centered row of quick-start buttons when a hosting device is ready.
                    let send_files = Button::new("Send files…")
                        .icon(Icon::Upload)
                        .kind(Kind::Primary)
                        .height(28.0);
                    let send_folder = Button::new("Send folder…")
                        .icon(Icon::Folder)
                        .kind(Kind::Normal)
                        .height(28.0);
                    let browse = Button::new("Browse side by side")
                        .icon(Icon::Folder)
                        .kind(Kind::Outline)
                        .height(28.0);
                    let row_w =
                        (send_files.width(ui) + send_folder.width(ui) + browse.width(ui) + 16.0)
                            .min(ui.available_width());
                    ui.allocate_ui_with_layout(
                        vec2(row_w, 28.0),
                        Layout::left_to_right(Align::Center).with_main_wrap(true),
                        |ui| {
                            ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                            if ui
                                .add_enabled(!picking, send_files)
                                .on_hover_text(format!("Choose files to send to {target}"))
                                .clicked()
                            {
                                action = Some(TransferAction::SendFiles);
                            }
                            if ui
                                .add_enabled(!picking, send_folder)
                                .on_hover_text(format!("Choose a folder to send to {target}"))
                                .clicked()
                            {
                                action = Some(TransferAction::SendFolder);
                            }
                            if ui
                                .add(browse)
                                .on_hover_text(
                                    "Open the two-pane file browser to send, get, or sync folders",
                                )
                                .clicked()
                            {
                                action = Some(TransferAction::OpenTwoPane);
                            }
                        },
                    );
                }
            });
        })
        .response;

    paint_dashed_rect(
        ui.painter(),
        response.rect.shrink(0.5),
        10.0,
        Stroke::new(if highlight { 1.8 } else { 1.1 }, border_color),
    );

    action
}

#[allow(clippy::too_many_arguments)]
fn destination_cards(
    ui: &mut Ui,
    me: &str,
    target: &str,
    reachable: bool,
    hosting_local: bool,
    picking: bool,
    send_dest: Option<&str>,
    route_name: &str,
    speed_name: &str,
    received_dir: Option<&PathBuf>,
) -> Option<TransferAction> {
    let mut action = None;
    let avail = ui.available_width();
    let gap = 12.0;

    if avail >= 500.0 {
        let col_w = ((avail - gap) * 0.5).floor();
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.allocate_ui_with_layout(vec2(col_w, 0.0), Layout::top_down(Align::Min), |ui| {
                if let Some(a) = send_destination_card(
                    ui, col_w, target, reachable, send_dest, route_name, speed_name,
                ) {
                    action = Some(a);
                }
            });
            ui.allocate_ui_with_layout(vec2(col_w, 0.0), Layout::top_down(Align::Min), |ui| {
                if let Some(a) =
                    received_folder_card(ui, col_w, me, hosting_local, picking, received_dir)
                {
                    action = Some(a);
                }
            });
        });
    } else {
        if let Some(a) = send_destination_card(
            ui, avail, target, reachable, send_dest, route_name, speed_name,
        ) {
            action = Some(a);
        }
        ui.add_space(10.0);
        if let Some(a) = received_folder_card(ui, avail, me, hosting_local, picking, received_dir) {
            action = Some(a);
        }
    }

    action
}

fn send_destination_card(
    ui: &mut Ui,
    width: f32,
    target: &str,
    reachable: bool,
    send_dest: Option<&str>,
    route_name: &str,
    speed_name: &str,
) -> Option<TransferAction> {
    let mut action = None;
    let title = if reachable {
        format!("Sending to {target}")
    } else {
        "Send destination".to_owned()
    };
    let path_text = if !reachable {
        "No online hosting device selected"
    } else {
        send_dest.unwrap_or("Host's received-files folder")
    };

    info_card_frame(ui, width, |ui| {
        ui.horizontal(|ui| {
            widgets::icon(
                ui,
                Icon::Upload,
                14.0,
                if reachable {
                    theme::ACCENT
                } else {
                    theme::MUTED
                },
            );
            ui.add(
                egui::Label::new(
                    RichText::new(&title)
                        .font(theme::semibold(12.5))
                        .color(theme::TEXT),
                )
                .truncate(),
            )
            .on_hover_text(&title);
        });
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                RichText::new(path_text)
                    .font(theme::mono(11.5))
                    .color(if reachable { theme::TEXT } else { theme::MUTED }),
            )
            .truncate(),
        )
        .on_hover_text(path_text);
        ui.add_space(2.0);
        ui.add(
            egui::Label::new(
                RichText::new(format!("Route: {route_name} · Speed: {speed_name}"))
                    .small()
                    .color(theme::MUTED),
            )
            .truncate(),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    reachable,
                    Button::new("Open in Files")
                        .icon(Icon::Folder)
                        .kind(Kind::Outline)
                        .height(26.0),
                )
                .on_hover_text("Open this destination in the two-pane file browser")
                .on_disabled_hover_text("Select an online hosting device first")
                .clicked()
            {
                action = Some(TransferAction::OpenTwoPane);
            }
        });
    });

    action
}

fn received_folder_card(
    ui: &mut Ui,
    width: f32,
    me: &str,
    hosting_local: bool,
    picking: bool,
    received_dir: Option<&PathBuf>,
) -> Option<TransferAction> {
    let mut action = None;
    let title = if me.is_empty() {
        "Received on this computer".to_owned()
    } else {
        format!("Received on {me}")
    };
    let full_path = received_dir
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "Downloads folder".to_owned());
    let path_display = received_dir
        .map(|p| compact_path(p))
        .unwrap_or_else(|| full_path.clone());

    info_card_frame(ui, width, |ui| {
        ui.horizontal(|ui| {
            widgets::icon(
                ui,
                Icon::Folder,
                14.0,
                if hosting_local {
                    theme::GREEN
                } else {
                    theme::MUTED
                },
            );
            ui.add(
                egui::Label::new(
                    RichText::new(&title)
                        .font(theme::semibold(12.5))
                        .color(theme::TEXT),
                )
                .truncate(),
            )
            .on_hover_text(&title);
        });
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                RichText::new(&path_display)
                    .font(theme::mono(11.5))
                    .color(theme::TEXT),
            )
            .truncate(),
        )
        .on_hover_text(&full_path);
        ui.add_space(2.0);
        let subtitle = if hosting_local {
            "Incoming files sent to this computer are saved here"
        } else {
            "Start hosting on this computer to receive files"
        };
        ui.add(egui::Label::new(RichText::new(subtitle).small().color(theme::MUTED)).truncate());
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            if !hosting_local
                && ui
                    .add(
                        Button::new("Start hosting")
                            .kind(Kind::Primary)
                            .height(26.0),
                    )
                    .on_hover_text("Start Computer Link hosting on this computer to receive files")
                    .clicked()
            {
                action = Some(TransferAction::StartLocalHosting);
            }
            if ui
                .add_enabled(
                    received_dir.is_some(),
                    Button::new("Open folder")
                        .icon(Icon::Folder)
                        .kind(Kind::Outline)
                        .height(26.0),
                )
                .on_hover_text("Open the received-files folder in your file manager")
                .clicked()
                && let Some(dir) = received_dir
            {
                action = Some(TransferAction::OpenReceived(dir.clone()));
            }
            if ui
                .add_enabled(
                    !picking,
                    Button::new("Change…").kind(Kind::Normal).height(26.0),
                )
                .on_hover_text("Choose where incoming files are saved on this computer")
                .clicked()
            {
                action = Some(TransferAction::PickReceived);
            }
        });
    });

    action
}

/// Shortens a filesystem path with `~` and a middle ellipsis so the folder
/// name stays visible in narrow cards.
fn compact_path(path: &std::path::Path) -> String {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let raw = if let Some(home) = home
        && let Ok(rel) = path.strip_prefix(&home)
    {
        if rel.as_os_str().is_empty() {
            "~".to_owned()
        } else {
            format!("~/{}", rel.display())
        }
    } else {
        path.display().to_string()
    };
    const MAX_CHARS: usize = 34;
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() <= MAX_CHARS {
        return raw;
    }
    let head: String = chars[..12].iter().collect();
    let tail: String = chars[chars.len() - 20..].iter().collect();
    format!("{head}…{tail}")
}

fn info_card_frame(ui: &mut Ui, width: f32, content: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .fill(theme::PANEL)
        .stroke(Stroke::new(1.0, theme::LINE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_min_width((width - 24.0).max(0.0));
            ui.set_max_width((width - 24.0).max(0.0));
            content(ui);
        });
}

fn paint_dashed_rect(painter: &egui::Painter, rect: Rect, radius: f32, stroke: Stroke) {
    let r = radius.min(rect.width() * 0.5).min(rect.height() * 0.5);
    let dash = 6.0;
    let gap = 5.0;
    // Draw dashed straight edges inset by the corner radius, and short arcs/lines at corners.
    let segments = [
        [
            pos2(rect.left() + r, rect.top()),
            pos2(rect.right() - r, rect.top()),
        ],
        [
            pos2(rect.right(), rect.top() + r),
            pos2(rect.right(), rect.bottom() - r),
        ],
        [
            pos2(rect.right() - r, rect.bottom()),
            pos2(rect.left() + r, rect.bottom()),
        ],
        [
            pos2(rect.left(), rect.bottom() - r),
            pos2(rect.left(), rect.top() + r),
        ],
    ];
    for seg in segments {
        painter.add(Shape::dashed_line(&seg, stroke, dash, gap));
    }
    // Subtle corner ticks connecting the dashed edges cleanly.
    let corners = [
        (
            pos2(rect.left() + r, rect.top() + r),
            std::f32::consts::PI,
            1.5 * std::f32::consts::PI,
        ),
        (
            pos2(rect.right() - r, rect.top() + r),
            1.5 * std::f32::consts::PI,
            2.0 * std::f32::consts::PI,
        ),
        (
            pos2(rect.right() - r, rect.bottom() - r),
            0.0,
            0.5 * std::f32::consts::PI,
        ),
        (
            pos2(rect.left() + r, rect.bottom() - r),
            0.5 * std::f32::consts::PI,
            std::f32::consts::PI,
        ),
    ];
    for (center, start, end) in corners {
        let steps = 5;
        let pts: Vec<_> = (0..=steps)
            .map(|i| {
                let a = start + (end - start) * (i as f32 / steps as f32);
                pos2(center.x + r * a.cos(), center.y + r * a.sin())
            })
            .collect();
        painter.add(Shape::line(pts, stroke));
    }
}

fn route_label(route: Route) -> &'static str {
    match route {
        Route::Auto => "Auto",
        Route::Lan => "LAN only",
        Route::LocalWifi => "Local Wi-Fi",
        Route::Tailscale => "Tailscale only",
    }
}

fn speed_label(limit_mbps: Option<f64>) -> String {
    match limit_mbps {
        Some(mbps) if mbps > 0.0 => format!("{} MB/s", super::format_speed_limit_arg(mbps)),
        _ => "Unlimited".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::screen::ScreenMode;

    fn render_transfers_texts(
        target: &str,
        available: bool,
        host_transfers: &[crate::transfer::ActiveTransfer],
    ) -> Vec<String> {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.selection.device = target.into();
        app.set_screen_mode_for(target, ScreenMode::Transfers);
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(980.0, 560.0))),
                ..Default::default()
            },
            |ui| {
                app.screen_card(
                    ui,
                    "room-pc",
                    available,
                    available,
                    false,
                    host_transfers,
                    460.0,
                    "offline",
                );
            },
        );
        output.textures_delta.clear();
        output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn idle_transfers_tab_shows_drop_zone_actions_and_destination_cards() {
        let texts = render_transfers_texts("wong2014-ms-7d14", true, &[]);
        for expected in [
            "Browse and sync files",
            "Send files…",
            "Send folder…",
            "Drop files or folders here to send to wong2014-ms-7d14",
            "Browse side by side",
            "Sending to wong2014-ms-7d14",
            "Received on room-pc",
            "Open folder",
            "Change…",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "idle Transfers tab should show {expected:?}; got {texts:?}"
            );
        }
    }

    #[test]
    fn offline_transfers_tab_still_shows_guidance_and_received_folder() {
        let texts = render_transfers_texts("rbn", false, &[]);
        for expected in [
            "rbn isn't hosting",
            "Send destination",
            "Received on room-pc",
            "Start hosting",
            "Open folder",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "offline Transfers tab should show {expected:?}; got {texts:?}"
            );
        }
    }
}
