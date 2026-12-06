//! The selected device's screen, refreshed about once a second, with the
//! files dropped on the launcher that are waiting to be sent to it.

use std::time::Duration;

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Layout, Margin, Rect, RichText, Sense,
    Shape, Stroke, StrokeKind, TextureOptions, Ui, Vec2, pos2, vec2,
};

use super::syncing::SyncDialog;
use super::widgets::{self, Button, Icon, Kind};
use super::{Gui, LOCAL_NETWORK_LABEL, Pick, backups, theme};
use crate::lan::Route;
use crate::preview::{self, Status};

const FILE_ROW: f32 = 32.0;
/// The send controls under the picture.
const FOOTER: f32 = 47.0;
/// Without news from the host for this long, the picture is marked as old.
const STALE: Duration = Duration::from_secs(4);

/// The preview of one host's screen and the picture shown from it.
pub(super) struct Preview {
    device: String,
    port: u16,
    route: Route,
    viewer: preview::Viewer,
    texture: Option<egui::TextureHandle>,
    /// The size of the picture the host sends.
    screen: [u32; 2],
}

/// The Screen card's height when it only shows why there is no picture,
/// with `files` queued to send.
pub(super) fn compact_height(files: usize) -> f32 {
    let list = match files.min(3) {
        0 => 0.0,
        rows => rows as f32 * FILE_ROW + 1.0,
    };
    // Header, message, list and send controls.
    41.0 + 96.0 + list + 1.0 + FOOTER + 2.0
}

impl Gui {
    /// Points the preview at `device`, or closes it when `None`. A new route
    /// or port reconnects, keeping the last picture until a new one arrives.
    fn follow_preview(&mut self, ctx: &egui::Context, device: Option<&str>) {
        let Some(device) = device else {
            self.preview = None;
            return;
        };
        let (port, route) = (self.remote_port, self.route);
        if let Some(p) = &self.preview
            && (p.device.as_str(), p.port, p.route) == (device, port, route)
        {
            return;
        }
        let (texture, screen) = match self.preview.take() {
            Some(p) if p.device == device => (p.texture, p.screen),
            _ => (None, [0, 0]),
        };
        let ctx = ctx.clone();
        let viewer = preview::Viewer::start(
            self.rt.handle(),
            device.to_owned(),
            port,
            route,
            move || ctx.request_repaint(),
        );
        self.preview = Some(Preview {
            device: device.to_owned(),
            port,
            route,
            viewer,
            texture,
            screen,
        });
    }

    /// The selected device's screen, and the files waiting to be sent to it.
    /// `available` says whether the device is hosting where it can be reached.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn screen_card(
        &mut self,
        ui: &mut Ui,
        me: &str,
        available: bool,
        can_connect: bool,
        busy: bool,
        height: f32,
        unavailable: &str,
    ) {
        let target = self.selection.device.clone();
        let ctx = ui.ctx().clone();
        let shown = available && !target.is_empty();
        self.follow_preview(&ctx, shown.then_some(target.as_str()));
        if let Some(p) = &mut self.preview
            && let Some(picture) = p.viewer.take_picture()
        {
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [picture.width, picture.height],
                &picture.rgba,
            );
            p.screen = picture.screen;
            match &mut p.texture {
                Some(texture) => texture.set(image, TextureOptions::LINEAR),
                None => {
                    p.texture =
                        Some(ctx.load_texture("screen-preview", image, TextureOptions::LINEAR))
                }
            }
        }
        let status = self.preview.as_ref().map(|p| p.viewer.status());

        widgets::card(ui, Some(height), |ui| {
            widgets::card_header(
                ui,
                Some(Icon::Monitor),
                "Screen",
                |ui| {
                    if let (Some((status, _)), Some(p)) = (&status, &self.preview) {
                        status_label(ui, status, p.screen);
                    }
                },
                |ui| {
                    if !target.is_empty() {
                        let text = RichText::new(&target).small().color(theme::MUTED);
                        ui.add(egui::Label::new(text).truncate());
                    }
                },
            );

            let rows = self.outgoing.len().min(3);
            let list = if rows == 0 {
                0.0
            } else {
                rows as f32 * FILE_ROW + 1.0
            };
            let least = if available { 120.0 } else { 96.0 };
            let picture = (ui.available_height() - list - FOOTER - 1.0).max(least);
            let (rect, response) =
                ui.allocate_exact_size(vec2(ui.available_width(), picture), Sense::click());
            let chosen = self.send_folders.get(&target).cloned();
            let dest_label = chosen.as_deref().unwrap_or("received-files folder");
            self.paint_screen(
                ui,
                rect,
                me,
                &target,
                dest_label,
                available,
                unavailable,
                status.as_ref(),
            );
            if shown && can_connect {
                let hover = if busy {
                    "Double-click to take over"
                } else {
                    "Double-click to connect"
                };
                let response = response
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(hover);
                if response.double_clicked() {
                    self.connect(&ctx, target.clone(), target.clone());
                }
            }

            if rows > 0 {
                widgets::rule(ui);
                let mut remove = None;
                egui::ScrollArea::vertical()
                    .id_salt("outgoing")
                    .max_height(rows as f32 * FILE_ROW)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for (i, path) in self.outgoing.iter().enumerate() {
                            if file_row(ui, path, me, &target, dest_label) {
                                remove = Some(i);
                            }
                        }
                    });
                if let Some(i) = remove {
                    self.outgoing.remove(i);
                }
            }
            widgets::rule(ui);
            self.send_controls(ui, me, &target, available);
        });
    }

    /// The picture, fitted inside `rect` at its own pixel size, with what is
    /// happening laid over it.
    #[allow(clippy::too_many_arguments)]
    fn paint_screen(
        &mut self,
        ui: &Ui,
        rect: Rect,
        me: &str,
        target: &str,
        dest: &str,
        available: bool,
        unavailable: &str,
        status: Option<&(Status, Option<std::time::Instant>)>,
    ) {
        let painter = ui.painter_at(rect);
        let well = rect.shrink(12.0);
        painter.rect_filled(well, CornerRadius::same(8), theme::BG);
        let ppp = ui.ctx().pixels_per_point();

        let mut drawn = None;
        if let Some(p) = &self.preview {
            // Ask for a picture that fills the well exactly in physical pixels.
            let fit = fit_inside(p.screen, well.size());
            let pixels = [(fit.x * ppp).round() as u32, (fit.y * ppp).round() as u32];
            if !ui.ctx().input(|i| i.viewport().minimized.unwrap_or(false)) {
                p.viewer.show_at(if p.screen == [0, 0] {
                    [(well.width() * ppp) as u32, (well.height() * ppp) as u32]
                } else {
                    pixels
                });
            }
            if let Some(texture) = &p.texture {
                let [w, h] = texture.size();
                let mut size = vec2(w as f32, h as f32) / ppp;
                // A picture made for a larger window is shrunk until the next one.
                let shrink = (well.width() / size.x).min(well.height() / size.y).min(1.0);
                size *= shrink;
                // Whole physical pixels keep the picture sharp.
                let min = ((well.center() - size / 2.0) * ppp).round() / ppp;
                let at = Rect::from_min_size(min, size);
                egui::Image::new((texture.id(), size))
                    .corner_radius(4)
                    .paint_at(ui, at);
                painter.rect_stroke(
                    at,
                    CornerRadius::same(4),
                    Stroke::new(1.0, theme::LINE),
                    StrokeKind::Outside,
                );
                drawn = Some(at);
            }
        }

        let center = |text: &str, color: Color32| {
            widgets::text(
                &painter,
                well.center(),
                Align2::CENTER_CENTER,
                text,
                theme::regular(13.0),
                color,
                well.width() - 32.0,
            );
        };
        match (status, drawn) {
            _ if target.is_empty() || !available => center(unavailable, theme::FAINT),
            (Some((Status::Connecting, _)) | None, None) => {
                center("Connecting to the screen…", theme::MUTED)
            }
            (Some((Status::Failed(why), _)), None) => {
                center(&format!("{why}\nTrying again…"), theme::MUTED)
            }
            (Some((Status::Failed(why), _)), Some(at)) => {
                painter.rect_filled(at, CornerRadius::same(4), Color32::from_black_alpha(150));
                badge(&painter, at, &format!("Reconnecting: {why}"), theme::AMBER);
            }
            (Some((Status::Live(_), heard)), Some(at))
                if heard.is_some_and(|h| h.elapsed() >= STALE) =>
            {
                let age = heard.map_or(0, |h| h.elapsed().as_secs());
                badge(
                    &painter,
                    at,
                    &format!("No new picture for {age} s"),
                    theme::AMBER,
                );
            }
            _ => {}
        }

        if ui.input(|i| !i.raw.hovered_files.is_empty()) {
            painter.rect_filled(
                well,
                CornerRadius::same(8),
                theme::ACCENT_SOFT.gamma_multiply(0.92),
            );
            let outline = [
                well.left_top(),
                well.right_top(),
                well.right_bottom(),
                well.left_bottom(),
                well.left_top(),
            ];
            painter.extend(Shape::dashed_line(
                &outline,
                Stroke::new(1.0, theme::ACCENT),
                5.0,
                4.0,
            ));
            let text = if target.is_empty() {
                "Release to add the files".to_owned()
            } else {
                format!("Release to queue files\n{me} → {target} ({dest})")
            };
            center(&text, theme::TEXT);
        }
    }

    /// Where sent files go on the host, and the buttons that send them.
    fn send_controls(&mut self, ui: &mut Ui, me: &str, target: &str, available: bool) {
        egui::Frame::new()
            .inner_margin(Margin::symmetric(14, 6))
            .show(ui, |ui| {
                let width = ui.available_width();
                let chosen = self.send_folders.get(target).cloned();
                let dest_label = chosen.as_deref().unwrap_or("received-files folder");
                ui.allocate_ui_with_layout(
                    vec2(width, 34.0),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let count = self.outgoing.len();
                        let folders = self.outgoing.iter().filter(|p| p.is_dir()).count();
                        let label = match (count, folders) {
                            (0, _) => "Send files".to_owned(),
                            (1, 1) => "Send 1 folder".to_owned(),
                            (1, _) => "Send 1 file".to_owned(),
                            (n, 0) => format!("Send {n} files"),
                            (n, f) if n == f => format!("Send {n} folders"),
                            (n, _) => format!("Send {n} items"),
                        };
                        let route = match self.route {
                            Route::Auto => "Over your LAN when shared, else Tailscale.",
                            Route::Lan => "Over your LAN only.",
                            Route::Tailscale => "Over Tailscale.",
                        };
                        let send = Button::new(&label).kind(Kind::Outline);
                        let send_hover = if target.is_empty() {
                            format!(
                                "{route} Existing files are kept. Folders are copied into a \
                                 folder of the same name without deleting anything."
                            )
                        } else {
                            format!(
                                "{me} → {target} ({dest_label})\n{route} Existing files are kept. \
                                 Folders are copied into a folder of the same name without deleting anything."
                            )
                        };
                        if ui
                            .add_enabled(available && count > 0, send)
                            .on_hover_text(send_hover)
                            .on_disabled_hover_text(
                                "Drop files or folders on this window, or choose them with Add…",
                            )
                            .clicked()
                        {
                            self.send_files(ui.ctx(), target.to_owned(), target.to_owned());
                        }
                        let add = Button::new("Add…").kind(Kind::Ghost);
                        let response = ui
                            .add_enabled(self.picking.is_none(), add)
                            .on_hover_text("Choose files or a folder to send");
                        let mut pick = None;
                        egui::Popup::menu(&response).show(|ui| {
                            if ui.button("Files…").clicked() {
                                pick = Some(Pick::Files);
                            }
                            if ui.button("Folder…").clicked() {
                                pick = Some(Pick::Folder);
                            }
                        });
                        if let Some(what) = pick {
                            self.pick(ui.ctx(), what);
                        }
                        let get = Button::new("Get files…").kind(Kind::Ghost);
                        if ui
                            .add_enabled(available && !target.is_empty(), get)
                            .on_hover_text("Browse and download files or folders from this device")
                            .clicked()
                        {
                            self.get_files_browser(ui.ctx(), target.to_owned());
                        }
                        let more = Button::new("More…").kind(Kind::Ghost);
                        let response = ui
                            .add_enabled(!target.is_empty(), more)
                            .on_hover_text("Folder sync and scheduled backups");
                        let mut open_sync = false;
                        let mut backup_every = None;
                        egui::Popup::menu(&response).show(|ui| {
                            if ui
                                .add_enabled(available, egui::Button::new("Sync a folder…"))
                                .on_hover_text(
                                    "Mirror a folder either way, with deleting, watching for \
                                     changes, leaving names out and a preview",
                                )
                                .clicked()
                            {
                                open_sync = true;
                            }
                            // Only the launcher runs scheduled backups.
                            if self.launcher.is_some() {
                                ui.separator();
                                ui.add_enabled_ui(folders > 0, |ui| {
                                    ui.menu_button("Back up queued folders", |ui| {
                                        for every in backups::Every::ALL {
                                            if ui.button(every.label()).clicked() {
                                                backup_every = Some(every);
                                            }
                                        }
                                    })
                                    .response
                                    .on_disabled_hover_text(
                                        "Queue a folder first with Add… › Folder… or by dropping \
                                         one here",
                                    );
                                });
                            }
                        });
                        if open_sync {
                            let queued = self.outgoing.iter().find(|p| p.is_dir()).cloned();
                            self.sync_dialog = Some(SyncDialog::new(target.to_owned(), queued));
                        }
                        if let Some(every) = backup_every {
                            self.back_up_queued(target, every);
                        }
                        if count > 0 && ui.add(Button::new("Clear").kind(Kind::Ghost)).clicked() {
                            self.outgoing.clear();
                        }
                        if chosen.is_some()
                            && ui
                                .add(Button::new("Default").kind(Kind::Ghost))
                                .on_hover_text("Use the host's received-files folder")
                                .clicked()
                        {
                            self.send_folders.remove(target);
                        }
                        let choose = Button::new("Choose…").kind(Kind::Ghost);
                        if ui
                            .add_enabled(available && !target.is_empty(), choose)
                            .on_hover_text("Browse the host's folders")
                            .clicked()
                        {
                            self.choose_folder(ui.ctx(), target.to_owned());
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            widgets::icon(
                                ui,
                                Icon::Upload,
                                14.0,
                                if count > 0 {
                                    theme::ACCENT
                                } else {
                                    theme::FAINT
                                },
                            );
                            if target.is_empty() {
                                ui.label(
                                    RichText::new("Drop files to send · Select a device")
                                        .color(theme::MUTED),
                                );
                            } else {
                                let hover = format!(
                                    "Send from {me} to {target}\nDestination folder on {target}: {dest_label}"
                                );
                                let from_color = if count > 0 { theme::TEXT } else { theme::MUTED };
                                let arrow_color = if count > 0 {
                                    theme::ACCENT
                                } else {
                                    theme::FAINT
                                };
                                ui.label(RichText::new(me).small().color(from_color))
                                    .on_hover_text(&hover);
                                widgets::icon(ui, Icon::Arrow, 12.0, arrow_color);
                                ui.label(
                                    RichText::new(target)
                                        .font(theme::semibold(12.0))
                                        .color(theme::TEXT),
                                )
                                .on_hover_text(&hover);
                                ui.label(RichText::new("·").small().color(theme::FAINT));
                                let (text, color) = match &chosen {
                                    Some(folder) => (folder.clone(), theme::TEXT),
                                    None => ("received-files folder".to_owned(), theme::FAINT),
                                };
                                ui.add(
                                    egui::Label::new(RichText::new(text).small().color(color))
                                        .truncate(),
                                )
                                .on_hover_text(hover);
                            }
                        });
                    },
                );
            });
    }
}

/// How the preview is doing, at the right of the card's title.
fn status_label(ui: &mut Ui, status: &Status, screen: [u32; 2]) {
    let small = |text: String, color| RichText::new(text).small().color(color);
    match status {
        Status::Live(via) => {
            let route = if *via == "LAN" {
                LOCAL_NETWORK_LABEL
            } else {
                via
            };
            let size = if screen == [0, 0] {
                String::new()
            } else {
                format!(" · {}×{}", screen[0], screen[1])
            };
            ui.label(small(format!("{route}{size} · 1 fps"), theme::MUTED));
            widgets::dot(ui, theme::GREEN);
        }
        Status::Connecting => {
            ui.label(small("Connecting…".into(), theme::FAINT));
        }
        Status::Failed(why) => {
            ui.label(small("Reconnecting".into(), theme::AMBER))
                .on_hover_text(why);
        }
    }
}

/// A short note in the picture's bottom-left corner.
fn badge(painter: &egui::Painter, picture: Rect, text: &str, color: Color32) {
    let galley = painter.layout(
        text.to_owned(),
        theme::regular(12.0),
        color,
        (picture.width() - 40.0).max(60.0),
    );
    let pad = vec2(8.0, 4.0);
    let at = picture.left_bottom() + vec2(10.0, -10.0 - galley.size().y - pad.y * 2.0);
    let back = Rect::from_min_size(at, galley.size() + pad * 2.0);
    painter.rect_filled(
        back,
        CornerRadius::same(6),
        theme::PANEL.gamma_multiply(0.94),
    );
    painter.galley(at + pad, galley, color);
}

/// The largest size with the screen's shape that fits in `area`. A screen of
/// unknown size fills it.
fn fit_inside(screen: [u32; 2], area: Vec2) -> Vec2 {
    if screen.contains(&0) {
        return area;
    }
    let size = vec2(screen[0] as f32, screen[1] as f32);
    size * (area.x / size.x).min(area.y / size.y)
}

/// A queued file. Returns whether it should be removed.
fn file_row(ui: &mut Ui, path: &std::path::Path, me: &str, target: &str, dest: &str) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let size = match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => "folder".to_owned(),
        Ok(m) => crate::transfer::size(m.len()),
        Err(_) => String::new(),
    };
    let (rect, response) = widgets::row(ui, FILE_ROW, Sense::hover());
    let square =
        Rect::from_center_size(pos2(rect.left() + 22.0, rect.center().y), Vec2::splat(15.0));
    widgets::paint_icon(ui.painter(), square, Icon::File, theme::FAINT);
    let size = widgets::text(
        ui.painter(),
        pos2(rect.right() - 44.0, rect.center().y),
        Align2::RIGHT_CENTER,
        size,
        theme::regular(11.5),
        theme::FAINT,
        90.0,
    );
    let x = rect.left() + 40.0;
    widgets::text(
        ui.painter(),
        pos2(x, rect.center().y),
        Align2::LEFT_CENTER,
        name.clone(),
        theme::regular(13.0),
        theme::TEXT,
        size.left() - x - 10.0,
    );
    let hover = if target.is_empty() {
        path.display().to_string()
    } else {
        format!("{}\n{me} → {target} ({dest})", path.display())
    };
    response.on_hover_text(hover);
    let label = format!("Remove {name}");
    let area = Rect::from_center_size(
        pos2(rect.right() - 24.0, rect.center().y),
        Vec2::splat(24.0),
    );
    widgets::place(
        ui,
        area,
        Button::icon_only(Icon::Close, &label).height(24.0),
    )
    .clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_keep_the_screen_shape() {
        let near = |a: Vec2, b: Vec2| (a - b).length() < 0.01;
        assert!(near(
            fit_inside([1920, 1080], vec2(800.0, 300.0)),
            vec2(533.33, 300.0)
        ));
        assert!(near(
            fit_inside([1920, 1080], vec2(400.0, 900.0)),
            vec2(400.0, 225.0)
        ));
        assert_eq!(fit_inside([0, 0], vec2(400.0, 900.0)), vec2(400.0, 900.0));
    }
}
