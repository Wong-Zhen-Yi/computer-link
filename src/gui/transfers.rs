//! The File transfers card: a Send lane and a Get lane side by side, each
//! showing the folder its files land in, then running transfers and a footer
//! with the two-pane browser, folder sync and backups.

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Layout, Margin, Rect, RichText, Sense,
    Shape, Stroke, Ui, vec2,
};

use super::receiver::{self, ReceiverActions};
use super::syncing::SyncDialog;
use super::widgets::{self, Button, Icon, Kind};
use super::{Gui, Pick, backups, theme, view};
use crate::lan::Route;
use crate::transfer::Direction;

/// Narrower cards stack the lanes.
const SIDE_BY_SIDE: f32 = 480.0;
/// A lane's height when the card isn't given one, or has little room.
const LANE_MIN: f32 = 236.0;
const PAD: f32 = 10.0;
const FOOTER: f32 = 41.0;
const BUTTON: f32 = 32.0;
/// Room kept below the lanes for each running transfer, up to two.
const TRANSFER_ROW: f32 = 58.0;

/// What the card asked for this frame. Applied after drawing.
#[derive(Default)]
struct Actions {
    pick: Option<Pick>,
    send: bool,
    get: bool,
    two_pane: bool,
    sync: bool,
    backup: Option<backups::Every>,
    choose_dest: bool,
    default_dest: bool,
    clear: bool,
    remove: Option<usize>,
    dismiss: Option<usize>,
    receiver: ReceiverActions,
}

/// Facts both lanes show, worked out once per frame.
struct Facts<'a> {
    me: &'a str,
    target: &'a str,
    available: bool,
    /// The folder on `target` that sent files land in.
    dest: String,
    dest_custom: bool,
    host_transfers: &'a [crate::transfer::ActiveTransfer],
}

impl Facts<'_> {
    fn reachable(&self) -> bool {
        self.available && !self.target.is_empty()
    }
}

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
        let chosen = self.send_folders.get(&target).cloned();
        let facts = Facts {
            me,
            target: &target,
            available,
            dest: chosen
                .clone()
                .unwrap_or_else(|| "received-files folder".into()),
            dest_custom: chosen.is_some(),
            host_transfers,
        };
        let mut a = Actions::default();

        widgets::card(ui, height, |ui| {
            let active =
                self.sessions.iter().filter(|s| s.is_transfer()).count() + host_transfers.len();
            widgets::card_header(
                ui,
                Some(Icon::Upload),
                "File transfers",
                |ui| {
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
                                .small()
                                .color(theme::ACCENT),
                        );
                    }
                },
            );
            let space = height.map(|_| ui.available_height());
            if height.is_some() {
                egui::ScrollArea::vertical()
                    .id_salt("file_transfers")
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.transfers_body(ui, &facts, space, &mut a));
            } else {
                self.transfers_body(ui, &facts, space, &mut a);
            }
            drop_highlight(ui, &facts);
        });

        self.apply_transfer_actions(ui.ctx(), &facts, a);
    }

    fn transfers_body(&mut self, ui: &mut Ui, facts: &Facts, space: Option<f32>, a: &mut Actions) {
        ui.spacing_mut().item_spacing.y = 0.0;
        let rows = self.sessions.iter().filter(|s| s.is_transfer()).count()
            + facts
                .host_transfers
                .iter()
                .filter(|t| t.direction == Direction::Outgoing)
                .count();
        let width = ui.available_width();
        let side = width >= SIDE_BY_SIDE;
        let lane_h = match space {
            Some(space) if side => {
                let reserve = FOOTER + 2.0 * PAD + rows.min(2) as f32 * TRANSFER_ROW;
                (space - reserve).max(LANE_MIN)
            }
            _ => LANE_MIN,
        };
        let lane_w = if side {
            (width - 3.0 * PAD) / 2.0
        } else {
            width - 2.0 * PAD
        };
        let total_h = if side {
            lane_h + 2.0 * PAD
        } else {
            2.0 * lane_h + 3.0 * PAD
        };
        let (area, _) = ui.allocate_exact_size(vec2(width, total_h), Sense::hover());
        let send = Rect::from_min_size(area.min + vec2(PAD, PAD), vec2(lane_w, lane_h));
        let get = if side {
            send.translate(vec2(lane_w + PAD, 0.0))
        } else {
            send.translate(vec2(0.0, lane_h + PAD))
        };
        lane(ui, send, "send_lane", |ui| self.send_lane(ui, facts, a));
        lane(ui, get, "get_lane", |ui| self.get_lane(ui, facts, a));

        if rows > 0 {
            widgets::rule(ui);
            self.transfer_rows(ui, facts, a);
        }
        widgets::rule(ui);
        self.transfers_footer(ui, facts, a);
    }

    fn send_lane(&mut self, ui: &mut Ui, facts: &Facts, a: &mut Actions) {
        let target = facts.target;
        let title = if target.is_empty() {
            "Send".to_owned()
        } else {
            format!("Send to {target}")
        };
        lane_title(ui, Icon::Up, theme::ACCENT, &title);
        let hover = if target.is_empty() {
            "Select a device to choose where sent files land".to_owned()
        } else {
            format!("Sent files land in {} on {target}", facts.dest)
        };
        folder_line(
            ui,
            FolderLine {
                prefix: "into",
                path: &facts.dest,
                hover: &hover,
                custom: facts.dest_custom,
                enabled: facts.reachable(),
                change_hover: "Choose a folder on the other computer",
                default_hover: "Use the other computer's received-files folder",
            },
            &mut a.choose_dest,
            &mut a.default_dest,
            None,
        );
        let route = match self.route {
            Route::Auto => "Over your LAN when shared, else Tailscale",
            Route::Lan => "Over your LAN only",
            Route::Tailscale => "Over Tailscale",
        };
        ui.add(egui::Label::new(RichText::new(route).small().color(theme::FAINT)).truncate());
        ui.add_space(4.0);

        let list_h = (ui.available_height() - BUTTON - 8.0).max(48.0);
        if target.is_empty() && self.outgoing.is_empty() {
            let (rect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), list_h), Sense::hover());
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                "Select a device to send files",
                theme::regular(12.5),
                theme::FAINT,
            );
        } else if self.outgoing.is_empty() {
            let (rect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), list_h), Sense::hover());
            drop_well(ui, rect, self.picking.is_none(), a);
        } else {
            egui::ScrollArea::vertical()
                .id_salt("send_queue")
                .max_height(list_h)
                .min_scrolled_height(list_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (i, path) in self.outgoing.iter().enumerate() {
                        if i > 0 {
                            widgets::rule(ui);
                        }
                        if view::queued_file_row(
                            ui,
                            path,
                            self.send_preview.items.get(path),
                            facts.me,
                            target,
                            &facts.dest,
                        ) {
                            a.remove = Some(i);
                        }
                    }
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.set_width(ui.available_width());
                        add_menu(ui, self.picking.is_none(), a);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(Button::new("Clear").kind(Kind::Ghost).height(24.0))
                                .on_hover_text("Empty the list")
                                .clicked()
                            {
                                a.clear = true;
                            }
                        });
                    });
                });
        }
        ui.add_space(8.0);

        let count = self.outgoing.len();
        let dirs = self.outgoing.iter().filter(|p| p.is_dir()).count();
        let label = match (count, dirs) {
            (0, _) => "Send".to_owned(),
            (1, 1) => "Send 1 folder".to_owned(),
            (1, _) => "Send 1 file".to_owned(),
            (n, 0) => format!("Send {n} files"),
            (n, f) if n == f => format!("Send {n} folders"),
            (n, _) => format!("Send {n} items"),
        };
        let enabled = facts.reachable() && count > 0;
        let summary = view::queued_summary(&self.outgoing, &self.send_preview.items, target);
        let hover = if enabled {
            format!(
                "{summary}\n{} → {target} ({}). Existing files are kept. Folders are copied \
                 into a folder of the same name without deleting anything.",
                facts.me, facts.dest
            )
        } else if count == 0 {
            "Drop files or folders on this window, or choose them with Files… or Folder…".to_owned()
        } else {
            "Select a hosting device to send files".to_owned()
        };
        if wide_button(ui, &label, true, enabled)
            .on_hover_text(hover)
            .clicked()
            && enabled
        {
            a.send = true;
        }
    }

    fn get_lane(&mut self, ui: &mut Ui, facts: &Facts, a: &mut Actions) {
        let target = facts.target;
        let title = if target.is_empty() {
            "Get".to_owned()
        } else {
            format!("Get from {target}")
        };
        lane_title(ui, Icon::Down, theme::GREEN, &title);
        let (folder, is_default) = receiver::received_folder(self.settings.received.as_deref());
        let path = folder.display().to_string();
        let hover = format!("Files sent to {} land in {path}. Click to open.", facts.me);
        let mut open = false;
        folder_line(
            ui,
            FolderLine {
                prefix: "saves to",
                path: &path,
                hover: &hover,
                custom: !is_default,
                enabled: self.picking.is_none(),
                change_hover: "Choose where received files are saved on this computer",
                default_hover: "Use this computer's Downloads folder",
            },
            &mut a.receiver.pick_received,
            &mut a.receiver.reset_received,
            Some(&mut open),
        );
        if open {
            a.receiver.open_path = Some(folder.clone());
        }
        receiver::status_line(ui, self.host.active(), &folder);
        ui.add_space(4.0);

        let list_h = (ui.available_height() - BUTTON - 8.0).max(48.0);
        let incoming: Vec<_> = facts
            .host_transfers
            .iter()
            .filter(|t| t.direction == Direction::Incoming)
            .collect();
        let recent = receiver::relevant(target, &self.recent_received);
        egui::ScrollArea::vertical()
            .id_salt("get_list")
            .max_height(list_h)
            .min_scrolled_height(list_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if !receiver::received_list(ui, &incoming, &recent, &mut a.receiver) {
                    ui.add_space((list_h * 0.5 - 18.0).max(0.0));
                    ui.vertical_centered(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.label(RichText::new("Nothing received yet").color(theme::FAINT));
                        let hint = if target.is_empty() {
                            "Files sent to this computer show up here".to_owned()
                        } else {
                            format!("Files {target} sends you show up here")
                        };
                        ui.label(RichText::new(hint).small().color(theme::FAINT));
                    });
                }
            });
        ui.add_space(8.0);

        let label = if target.is_empty() {
            "Browse files…".to_owned()
        } else {
            format!("Browse {target}…")
        };
        let enabled = facts.reachable();
        let hover = if enabled {
            format!("Browse and download files or folders from {target}")
        } else {
            "Select an online hosting device first".to_owned()
        };
        if wide_button(ui, &label, false, enabled)
            .on_hover_text(hover)
            .clicked()
            && enabled
        {
            a.get = true;
        }
    }

    /// Running and finished transfers started here, and sends from this host.
    /// Files arriving here are in the Get lane.
    fn transfer_rows(&mut self, ui: &mut Ui, facts: &Facts, a: &mut Actions) {
        let mut drawn = 0;
        for (i, session) in self.sessions.iter_mut().enumerate() {
            if !session.is_transfer() {
                continue;
            }
            if drawn > 0 {
                widgets::rule(ui);
            }
            drawn += 1;
            if view::transfer_session_row(ui, session, facts.me) {
                a.dismiss = Some(i);
            }
        }
        for transfer in facts.host_transfers {
            if transfer.direction == Direction::Incoming {
                continue;
            }
            if drawn > 0 {
                widgets::rule(ui);
            }
            drawn += 1;
            view::host_transfer_row(ui, transfer, facts.me);
        }
    }

    fn transfers_footer(&mut self, ui: &mut Ui, facts: &Facts, a: &mut Actions) {
        let folders = self.outgoing.iter().filter(|p| p.is_dir()).count();
        let launcher = self.launcher.is_some();
        egui::Frame::new()
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.set_height(28.0);
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let enabled = facts.reachable();
                    let disabled = "Select an online hosting device first";
                    if ui
                        .add_enabled(
                            enabled,
                            Button::new("Two-pane browser")
                                .kind(Kind::Ghost)
                                .height(26.0),
                        )
                        .on_hover_text("Browse this computer and the other one side by side")
                        .on_disabled_hover_text(disabled)
                        .clicked()
                    {
                        a.two_pane = true;
                    }
                    if ui
                        .add_enabled(
                            enabled,
                            Button::new("Sync a folder…").kind(Kind::Ghost).height(26.0),
                        )
                        .on_hover_text(
                            "Mirror a folder either way, with deleting, watching for changes, \
                             leaving names out and a preview",
                        )
                        .on_disabled_hover_text(disabled)
                        .clicked()
                    {
                        a.sync = true;
                    }
                    // Only the launcher runs scheduled backups.
                    if launcher {
                        let backup = Button::new("Back up…").kind(Kind::Ghost).height(26.0);
                        let response = ui
                            .add_enabled(!facts.target.is_empty() && folders > 0, backup)
                            .on_hover_text("Back up the queued folders on a schedule")
                            .on_disabled_hover_text(
                                "Queue a folder first with Folder… or by dropping one here",
                            );
                        egui::Popup::menu(&response).show(|ui| {
                            for every in backups::Every::ALL {
                                if ui.button(every.label()).clicked() {
                                    a.backup = Some(every);
                                }
                            }
                        });
                    }
                });
            });
    }

    fn apply_transfer_actions(&mut self, ctx: &egui::Context, facts: &Facts, a: Actions) {
        let target = facts.target.to_owned();
        if let Some(what) = a.pick {
            self.pick(ctx, what);
        }
        if a.send {
            self.send_files(ctx, target.clone(), target.clone());
        }
        if a.get {
            self.get_files_browser(ctx, target.clone());
        }
        if a.two_pane {
            self.open_two_pane(ctx, target.clone());
        }
        if a.sync {
            let queued = self.outgoing.iter().find(|p| p.is_dir()).cloned();
            self.sync_dialog = Some(SyncDialog::new(target.clone(), queued));
        }
        if let Some(every) = a.backup {
            self.back_up_queued(&target, every);
        }
        if a.choose_dest {
            self.choose_folder(ctx, target.clone());
        }
        if a.default_dest {
            self.send_folders.remove(&target);
        }
        if a.clear {
            self.outgoing.clear();
            self.send_preview.clear();
        }
        if let Some(i) = a.remove {
            self.outgoing.remove(i);
        }
        if let Some(i) = a.dismiss {
            self.sessions.remove(i);
        }
        let r = a.receiver;
        if let Some(path) = r.open_path
            && let Err(e) = super::open_in_file_manager(&path)
        {
            self.notice = Some(format!("{e:#}"));
        }
        if r.pick_received {
            self.pick(ctx, Pick::ReceivedFolder);
        }
        if r.reset_received {
            self.set_received(None);
        }
        if r.clear_recent {
            self.recent_received.clear();
        }
    }
}

/// A bordered panel in `rect`, laid out top-down.
fn lane(ui: &mut Ui, rect: Rect, salt: &str, add: impl FnOnce(&mut Ui)) {
    ui.painter().rect(
        rect,
        CornerRadius::same(8),
        theme::RAISED,
        Stroke::new(1.0, theme::LINE),
        egui::StrokeKind::Inside,
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(salt)
            .max_rect(rect.shrink(10.0))
            .layout(Layout::top_down(Align::Min)),
    );
    child.set_clip_rect(rect.intersect(ui.clip_rect()));
    child.spacing_mut().item_spacing.y = 4.0;
    add(&mut child);
}

fn lane_title(ui: &mut Ui, icon: Icon, color: Color32, title: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        widgets::icon(ui, icon, 15.0, color);
        ui.add(egui::Label::new(RichText::new(title).font(theme::semibold(13.5))).truncate());
    });
}

struct FolderLine<'a> {
    prefix: &'a str,
    path: &'a str,
    hover: &'a str,
    custom: bool,
    enabled: bool,
    change_hover: &'a str,
    default_hover: &'a str,
}

/// `prefix` 🗀 path [Default] [Change…]. Clicking the path sets `open` when provided.
fn folder_line(
    ui: &mut Ui,
    line: FolderLine,
    change: &mut bool,
    reset: &mut bool,
    open: Option<&mut bool>,
) {
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), 24.0),
        Layout::right_to_left(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            if ui
                .add_enabled(
                    line.enabled,
                    Button::new("Change…").kind(Kind::Ghost).height(22.0),
                )
                .on_hover_text(line.change_hover)
                .clicked()
            {
                *change = true;
            }
            if line.custom
                && ui
                    .add(Button::new("Default").kind(Kind::Ghost).height(22.0))
                    .on_hover_text(line.default_hover)
                    .clicked()
            {
                *reset = true;
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                ui.label(RichText::new(line.prefix).small().color(theme::MUTED));
                widgets::icon(ui, Icon::Folder, 13.0, theme::FAINT);
                let color = if line.custom {
                    theme::TEXT
                } else {
                    theme::MUTED
                };
                let label = egui::Label::new(
                    RichText::new(line.path)
                        .font(theme::mono(11.5))
                        .color(color),
                )
                .truncate();
                let response = if open.is_some() {
                    ui.add(label.sense(Sense::click()))
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(line.hover)
                } else {
                    ui.add(label).on_hover_text(line.hover)
                };
                if let Some(open) = open
                    && response.clicked()
                {
                    *open = true;
                }
            });
        },
    );
}

/// A dashed drop target with Files… and Folder… buttons in the middle.
fn drop_well(ui: &mut Ui, rect: Rect, can_pick: bool, a: &mut Actions) {
    dashed(ui, rect, hovering_files(ui));
    let tall = rect.height() > 140.0;
    let content = Rect::from_center_size(
        rect.center(),
        vec2(rect.width() - 16.0, if tall { 104.0 } else { 62.0 }),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(content)
            .layout(Layout::top_down(Align::Center)),
    );
    child.spacing_mut().item_spacing.y = 6.0;
    if tall {
        widgets::tile(&mut child, Icon::Upload, 32.0, theme::PANEL, theme::ACCENT);
    }
    child.label(
        RichText::new("Drop files here")
            .font(theme::semibold(13.5))
            .color(theme::TEXT),
    );
    let files = Button::new("Files…").icon(Icon::File).kind(Kind::Outline);
    let folder = Button::new("Folder…")
        .icon(Icon::Folder)
        .kind(Kind::Outline);
    let w = files.width(&child) + folder.width(&child) + 6.0;
    child.allocate_ui_with_layout(vec2(w, 28.0), Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        if ui.add_enabled(can_pick, files).clicked() {
            a.pick = Some(Pick::Files);
        }
        if ui.add_enabled(can_pick, folder).clicked() {
            a.pick = Some(Pick::Folder);
        }
    });
}

fn add_menu(ui: &mut Ui, can_pick: bool, a: &mut Actions) {
    let response = ui
        .add_enabled(
            can_pick,
            Button::new("+ Add more").kind(Kind::Ghost).height(24.0),
        )
        .on_hover_text("Choose more files or a folder to send");
    egui::Popup::menu(&response).show(|ui| {
        if ui.button("Files…").clicked() {
            a.pick = Some(Pick::Files);
        }
        if ui.button("Folder…").clicked() {
            a.pick = Some(Pick::Folder);
        }
    });
}

/// A full-width button with a centred label: accent fill when `primary`,
/// green outline otherwise.
fn wide_button(ui: &mut Ui, label: &str, primary: bool, enabled: bool) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), BUTTON), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    let hot = enabled && (response.hovered() || response.has_focus());
    let (fill, line, ink) = match (enabled, primary, hot) {
        (false, _, _) => (theme::RAISED, theme::LINE_STRONG, theme::FAINT),
        (true, true, false) => (theme::ACCENT, theme::ACCENT, theme::ACCENT_INK),
        (true, true, true) => (theme::ACCENT_HOVER, theme::ACCENT_HOVER, theme::ACCENT_INK),
        (true, false, false) => (theme::GREEN_SOFT, theme::GREEN, theme::TEXT),
        (true, false, true) => (theme::GREEN_SOFT, theme::GREEN, theme::GREEN),
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(7),
        fill,
        Stroke::new(1.0, line),
        egui::StrokeKind::Inside,
    );
    let font = if primary {
        theme::semibold(13.0)
    } else {
        theme::regular(13.0)
    };
    widgets::text(
        ui.painter(),
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font,
        ink,
        rect.width() - 16.0,
    );
    if enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

fn hovering_files(ui: &Ui) -> bool {
    ui.input(|i| !i.raw.hovered_files.is_empty())
}

fn dashed(ui: &Ui, rect: Rect, hot: bool) {
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        CornerRadius::same(8),
        if hot {
            theme::ACCENT_SOFT
        } else {
            theme::PANEL
        },
    );
    let outline = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
        rect.left_top(),
    ];
    let color = if hot {
        theme::ACCENT
    } else {
        theme::LINE_STRONG
    };
    painter.extend(Shape::dashed_line(
        &outline,
        Stroke::new(1.0, color),
        5.0,
        4.0,
    ));
}

/// Covers the card while files are dragged over the window.
fn drop_highlight(ui: &mut Ui, facts: &Facts) {
    if !hovering_files(ui) {
        return;
    }
    let well = ui.min_rect().shrink(6.0);
    dashed(ui, well, true);
    let text = if facts.target.is_empty() {
        "Release to add the files".to_owned()
    } else {
        format!(
            "Release to queue files\n{} → {} ({})",
            facts.me, facts.target, facts.dest
        )
    };
    widgets::text(
        ui.painter(),
        well.center(),
        Align2::CENTER_CENTER,
        &text,
        theme::regular(13.0),
        theme::TEXT,
        (well.width() - 32.0).max(60.0),
    );
}
