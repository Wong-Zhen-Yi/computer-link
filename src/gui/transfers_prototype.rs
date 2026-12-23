//! PROTOTYPE, throwaway. Lives on the `prototype/transfers-card` branch only.
//!
//! Question: what should the File transfers card look like?
//! Three structurally different variants of the card, rendered in the real
//! launcher with real state, switchable from a floating bar at the bottom of
//! the window or with ← / →. Off unless the launcher starts with
//! `COMPUTER_LINK_PROTOTYPE=transfers` (or `transfers:B` to start on B).
//!
//! - A "Two lanes": Send and Get side by side, each with its own folder.
//! - B "Drop zone": one big drop target; everything else becomes tiles.
//! - C "Activity feed": a download-manager list with a command bar on top
//!   and both folders in a one-line footer.
//!
//! Sending is stubbed (it only shows a notice). Pickers and dialogs are real.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use eframe::egui::{
    self, Align, Align2, CornerRadius, CursorIcon, Layout, Margin, Rect, RichText, Sense, Shape,
    Stroke, Ui, pos2, vec2,
};

use super::super::{Gui, Pick, RecentReceived, syncing::SyncDialog, theme};
use super::widgets::{self, Button, Icon, Kind};

const VARIANTS: [(&str, &str); 3] = [
    ("A", "Two lanes"),
    ("B", "Drop zone"),
    ("C", "Activity feed"),
];
static VARIANT: AtomicUsize = AtomicUsize::new(0);

pub(super) fn active() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let Ok(value) = std::env::var("COMPUTER_LINK_PROTOTYPE") else {
            return false;
        };
        if !value.starts_with("transfers") {
            return false;
        }
        if let Some(key) = value.split(':').nth(1)
            && let Some(i) = VARIANTS.iter().position(|(k, _)| k.eq_ignore_ascii_case(key))
        {
            VARIANT.store(i, Ordering::Relaxed);
        }
        true
    })
}

/// What the variant asked for this frame. Applied after drawing.
#[derive(Default)]
struct Actions {
    pick: Option<Pick>,
    send: bool,
    get: bool,
    two_pane: bool,
    sync: bool,
    choose_dest: bool,
    default_dest: bool,
    reset_received: bool,
    clear: bool,
    remove: Option<usize>,
    dismiss: Option<usize>,
    open: Option<PathBuf>,
}

/// Read-only facts every variant shows.
struct Facts<'a> {
    me: &'a str,
    target: String,
    available: bool,
    /// Folder on the target that sent files land in.
    dest: String,
    dest_custom: bool,
    /// Folder on this computer that received files land in.
    received: String,
    received_custom: bool,
    recent: Vec<RecentReceived>,
    host: &'a [crate::transfer::ActiveTransfer],
    fixed: bool,
}

impl Facts<'_> {
    fn can_send(&self, queued: usize) -> bool {
        self.available && queued > 0 && !self.target.is_empty()
    }
    fn can_reach(&self) -> bool {
        self.available && !self.target.is_empty()
    }
}

impl Gui {
    pub(super) fn transfers_prototype(
        &mut self,
        ui: &mut Ui,
        me: &str,
        available: bool,
        host: &[crate::transfer::ActiveTransfer],
        height: Option<f32>,
    ) {
        // Seed the queue once, for screenshots: paths separated by ':'.
        static SEEDED: OnceLock<()> = OnceLock::new();
        SEEDED.get_or_init(|| {
            if let Ok(list) = std::env::var("COMPUTER_LINK_PROTOTYPE_QUEUE") {
                let paths = list.split(':').filter(|p| !p.is_empty());
                self.outgoing.extend(paths.map(PathBuf::from));
            }
        });
        let target = self.selection.device.clone();
        let chosen = self.send_folders.get(&target).cloned();
        let (received, received_custom) = match self.settings.received.as_deref() {
            Some(dir) => (dir.display().to_string(), true),
            None => (
                crate::transfer::downloads()
                    .map(|d| d.display().to_string())
                    .unwrap_or_else(|_| "Downloads".into()),
                false,
            ),
        };
        let facts = Facts {
            me,
            dest: chosen.clone().unwrap_or_else(|| "received-files folder".into()),
            dest_custom: chosen.is_some(),
            received,
            received_custom,
            recent: self
                .recent_received
                .iter()
                .filter(|r| target.is_empty() || r.peer.eq_ignore_ascii_case(&target))
                .take(6)
                .cloned()
                .collect(),
            host,
            fixed: height.is_some(),
            available,
            target,
        };
        let mut actions = Actions::default();
        widgets::card(ui, height, |ui| match VARIANT.load(Ordering::Relaxed) {
            0 => self.variant_lanes(ui, &facts, &mut actions),
            1 => self.variant_drop(ui, &facts, &mut actions),
            _ => self.variant_feed(ui, &facts, &mut actions),
        });
        switcher(ui.ctx());
        self.apply(ui.ctx(), &facts, actions);
    }

    fn apply(&mut self, ctx: &egui::Context, facts: &Facts, a: Actions) {
        let target = facts.target.clone();
        if let Some(what) = a.pick {
            self.pick(ctx, what);
        }
        if a.send {
            self.notice = Some(format!(
                "PROTOTYPE: would send {} item(s) to {target}",
                self.outgoing.len()
            ));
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
        if a.choose_dest {
            self.choose_folder(ctx, target.clone());
        }
        if a.default_dest {
            self.send_folders.remove(&target);
        }
        if a.reset_received {
            self.set_received(None);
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
        if let Some(path) = a.open
            && let Err(e) = super::super::open_in_file_manager(&path)
        {
            self.notice = Some(format!("{e:#}"));
        }
    }

    // ---------------------------------------------------------------- shared

    fn active_count(&self, facts: &Facts) -> usize {
        self.sessions.iter().filter(|s| s.is_transfer()).count() + facts.host.len()
    }

    /// Running and finished transfers, both directions. Returns rows drawn.
    fn transfer_rows(&mut self, ui: &mut Ui, facts: &Facts, a: &mut Actions) -> usize {
        let mut drawn = 0;
        for (i, session) in self.sessions.iter_mut().enumerate() {
            if !session.is_transfer() {
                continue;
            }
            if drawn > 0 {
                widgets::rule(ui);
            }
            drawn += 1;
            if super::transfer_session_row(ui, session, facts.me) {
                a.dismiss = Some(i);
            }
        }
        for transfer in facts.host {
            if drawn > 0 {
                widgets::rule(ui);
            }
            drawn += 1;
            super::host_transfer_row(ui, transfer, facts.me);
        }
        drawn
    }

    fn queue_rows(&self, ui: &mut Ui, facts: &Facts, a: &mut Actions) {
        for (i, path) in self.outgoing.iter().enumerate() {
            if i > 0 {
                widgets::rule(ui);
            }
            if super::queued_file_row(
                ui,
                path,
                self.send_preview.items.get(path),
                facts.me,
                &facts.target,
                &facts.dest,
            ) {
                a.remove = Some(i);
            }
        }
    }

    fn send_label(&self) -> String {
        let n = self.outgoing.len();
        let dirs = self.outgoing.iter().filter(|p| p.is_dir()).count();
        match (n, dirs) {
            (0, _) => "Send".into(),
            (1, 1) => "Send 1 folder".into(),
            (1, _) => "Send 1 file".into(),
            (n, 0) => format!("Send {n} files"),
            (n, d) if n == d => format!("Send {n} folders"),
            (n, _) => format!("Send {n} items"),
        }
    }

    // ------------------------------------------------------------ A: lanes

    fn variant_lanes(&mut self, ui: &mut Ui, facts: &Facts, a: &mut Actions) {
        let active = self.active_count(facts);
        widgets::card_header(
            ui,
            Some(Icon::Upload),
            "File transfers",
            |ui| {
                super::super::files::speed_limit_button(
                    ui,
                    &mut self.transfer_speed_limit_mbps,
                    &mut self.speed_limit_input,
                );
            },
            |ui| active_badge(ui, active),
        );
        let footer = 40.0;
        let body = if facts.fixed {
            (ui.available_height() - footer).max(160.0)
        } else {
            280.0
        };
        let width = ui.available_width();
        let stacked = width < 480.0;
        let pad = 12.0;
        let gap = 10.0;
        let lane_w = if stacked {
            width - 2.0 * pad
        } else {
            (width - 2.0 * pad - gap) / 2.0
        };
        let lane_h = if stacked {
            (body - pad * 2.0 - gap) / 2.0
        } else {
            body - pad * 2.0
        };
        let origin = ui.cursor().min + vec2(pad, pad);
        let send_rect = Rect::from_min_size(origin, vec2(lane_w, lane_h));
        let get_rect = if stacked {
            send_rect.translate(vec2(0.0, lane_h + gap))
        } else {
            send_rect.translate(vec2(lane_w + gap, 0.0))
        };
        ui.allocate_exact_size(vec2(width, body), Sense::hover());

        // Send lane.
        let title = if facts.target.is_empty() {
            "Send".to_owned()
        } else {
            format!("Send to {}", facts.target)
        };
        lane(ui, send_rect, "lane_send", |ui| {
            lane_title(ui, Icon::Up, theme::ACCENT, &title);
            folder_line(
                ui,
                "into",
                &facts.dest,
                facts.dest_custom,
                facts.can_reach(),
                &mut a.choose_dest,
                &mut a.default_dest,
            );
            ui.add_space(6.0);
            let button_h = 32.0;
            let list_h = (ui.available_height() - button_h - 8.0).max(40.0);
            if self.outgoing.is_empty() {
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), list_h), Sense::hover());
                drop_well(ui, rect, "Drop files here", None, a);
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("lane_queue")
                    .max_height(list_h)
                    .min_scrolled_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        self.queue_rows(ui, facts, a);
                        ui.add_space(4.0);
                        add_menu(ui, "+ Add more", Kind::Ghost, a);
                    });
            }
            ui.add_space(8.0);
            let label = self.send_label();
            let enabled = facts.can_send(self.outgoing.len());
            let clicked = wide(ui, &label, button_h, enabled, true);
            if clicked {
                a.send = true;
            }
        });

        // Get lane.
        let title = if facts.target.is_empty() {
            "Get".to_owned()
        } else {
            format!("Get from {}", facts.target)
        };
        lane(ui, get_rect, "lane_get", |ui| {
            lane_title(ui, Icon::Down, theme::GREEN, &title);
            let mut pick_received = false;
            folder_line(
                ui,
                "saves to",
                &facts.received,
                facts.received_custom,
                self.picking.is_none(),
                &mut pick_received,
                &mut a.reset_received,
            );
            if pick_received {
                a.pick = Some(Pick::ReceivedFolder);
            }
            ui.add_space(6.0);
            let button_h = 32.0;
            let list_h = (ui.available_height() - button_h - 8.0).max(40.0);
            egui::ScrollArea::vertical()
                .id_salt("lane_recent")
                .max_height(list_h)
                .min_scrolled_height(list_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if facts.recent.is_empty() {
                        ui.add_space(list_h * 0.35);
                        ui.vertical_centered(|ui| {
                            ui.label(RichText::new("Nothing received yet").color(theme::FAINT));
                            ui.label(
                                RichText::new("Files it sends you show up here")
                                    .small()
                                    .color(theme::FAINT),
                            );
                        });
                    } else {
                        for r in &facts.recent {
                            recent_row(ui, r, a);
                        }
                    }
                });
            ui.add_space(8.0);
            let label = if facts.target.is_empty() {
                "Browse files…".to_owned()
            } else {
                format!("Browse {}…", facts.target)
            };
            if ui
                .add_enabled(
                    facts.can_reach(),
                    egui::Button::new(RichText::new(label).color(theme::TEXT))
                        .min_size(vec2(ui.available_width(), button_h))
                        .stroke(Stroke::new(1.0, theme::GREEN))
                        .fill(theme::GREEN_SOFT)
                        .corner_radius(CornerRadius::same(7)),
                )
                .clicked()
            {
                a.get = true;
            }
        });

        if active > 0 {
            widgets::rule(ui);
            self.transfer_rows(ui, facts, a);
        }
        widgets::rule(ui);
        egui::Frame::new()
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if ui
                        .add_enabled(
                            facts.can_reach(),
                            Button::new("Two-pane browser").kind(Kind::Ghost).height(26.0),
                        )
                        .clicked()
                    {
                        a.two_pane = true;
                    }
                    if ui
                        .add_enabled(
                            facts.can_reach(),
                            Button::new("Sync a folder…").kind(Kind::Ghost).height(26.0),
                        )
                        .clicked()
                    {
                        a.sync = true;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new("Existing files are kept · SHA-256 checked")
                                .small()
                                .color(theme::FAINT),
                        );
                    });
                });
            });
    }

    // -------------------------------------------------------- B: drop zone

    fn variant_drop(&mut self, ui: &mut Ui, facts: &Facts, a: &mut Actions) {
        let active = self.active_count(facts);
        let picking = self.picking.is_none();
        widgets::card_header(
            ui,
            Some(Icon::Upload),
            "File transfers",
            |ui| {
                let folders = Button::new("Folders").icon(Icon::Folder).kind(Kind::Ghost).height(26.0);
                let response = ui.add(folders).on_hover_text("Where files land on each computer");
                egui::Popup::menu(&response)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        ui.set_min_width(320.0);
                        ui.label(RichText::new(format!("Sent files land on {}", or_device(&facts.target))).small().color(theme::MUTED));
                        folder_line(ui, "", &facts.dest, facts.dest_custom, facts.can_reach(), &mut a.choose_dest, &mut a.default_dest);
                        ui.separator();
                        ui.label(RichText::new(format!("Received files land on {}", facts.me)).small().color(theme::MUTED));
                        let mut pick_received = false;
                        folder_line(ui, "", &facts.received, facts.received_custom, picking, &mut pick_received, &mut a.reset_received);
                        if pick_received {
                            a.pick = Some(Pick::ReceivedFolder);
                        }
                        ui.separator();
                        ui.label(RichText::new("Existing files are kept · checked with SHA-256").small().color(theme::FAINT));
                    });
                super::super::files::speed_limit_button(
                    ui,
                    &mut self.transfer_speed_limit_mbps,
                    &mut self.speed_limit_input,
                );
            },
            |ui| active_badge(ui, active),
        );

        let tiles_h = 74.0;
        let body = if facts.fixed {
            (ui.available_height() - tiles_h).max(150.0)
        } else {
            260.0
        };
        egui::Frame::new()
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_height(body - 24.0);
                ui.spacing_mut().item_spacing.y = 0.0;
                if self.outgoing.is_empty() {
                    let (rect, _) = ui.allocate_exact_size(
                        vec2(ui.available_width(), ui.available_height()),
                        Sense::hover(),
                    );
                    let sub = if facts.target.is_empty() {
                        "Select a device first".to_owned()
                    } else {
                        format!("to {} › {}", facts.target, facts.dest)
                    };
                    drop_well(ui, rect, "Drop files or folders to send", Some(&sub), a);
                } else {
                    let send_h = 38.0;
                    let strip_h = 34.0;
                    let list_h = (ui.available_height() - send_h - strip_h - 16.0).max(40.0);
                    egui::ScrollArea::vertical()
                        .id_salt("drop_queue")
                        .max_height(list_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| self.queue_rows(ui, facts, a));
                    ui.add_space(8.0);
                    let (rect, _) =
                        ui.allocate_exact_size(vec2(ui.available_width(), strip_h), Sense::hover());
                    dashed(ui, rect, hovering_files(ui));
                    let inner = rect.shrink2(vec2(10.0, 4.0));
                    overlay(ui, inner, |ui: &mut Ui| {
                        ui.horizontal_centered(|ui| {
                            ui.label(RichText::new("Drop more, or").small().color(theme::MUTED));
                            add_menu(ui, "Add…", Kind::Ghost, a);
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.add(Button::new("Clear").kind(Kind::Ghost).height(24.0)).clicked() {
                                    a.clear = true;
                                }
                            });
                        })
                        .response
                    });
                    ui.add_space(8.0);
                    let label = if facts.target.is_empty() {
                        self.send_label()
                    } else {
                        format!("{} to {}", self.send_label(), facts.target)
                    };
                    let enabled = facts.can_send(self.outgoing.len());
                    if wide(ui, &label, send_h, enabled, true) {
                        a.send = true;
                    }
                }
            });
        if active > 0 {
            widgets::rule(ui);
            self.transfer_rows(ui, facts, a);
        }
        widgets::rule(ui);
        egui::Frame::new()
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                let w = ui.available_width();
                let gap = 8.0;
                let tile_w = (w - 2.0 * gap) / 3.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    let device = or_device(&facts.target);
                    let tiles = [
                        (Icon::Down, "Get files", format!("from {device}")),
                        (Icon::Folder, "Browse both", "two-pane view".to_owned()),
                        (Icon::Refresh, "Sync folder", "mirror changes".to_owned()),
                    ];
                    for (i, (icon, title, sub)) in tiles.iter().enumerate() {
                        if tile(ui, vec2(tile_w, 52.0), *icon, title, sub, facts.can_reach()) {
                            match i {
                                0 => a.get = true,
                                1 => a.two_pane = true,
                                _ => a.sync = true,
                            }
                        }
                    }
                });
            });
    }

    // ----------------------------------------------------- C: activity feed

    fn variant_feed(&mut self, ui: &mut Ui, facts: &Facts, a: &mut Actions) {
        let picking = self.picking.is_none();
        widgets::card_header(
            ui,
            Some(Icon::Upload),
            "File transfers",
            |ui| {
                let more = Button::new("More…").kind(Kind::Ghost).height(26.0);
                let response = ui.add_enabled(facts.can_reach(), more);
                egui::Popup::menu(&response).show(|ui| {
                    if ui.button("Sync a folder…").clicked() {
                        a.sync = true;
                    }
                    if ui.button("Back up queued folders…").clicked() {}
                });
            },
            |_| {},
        );
        // Command bar.
        egui::Frame::new()
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    add_menu(ui, "Send…", Kind::Primary, a);
                    if ui
                        .add_enabled(facts.can_reach(), Button::new("Get…").icon(Icon::Down).kind(Kind::Outline))
                        .clicked()
                    {
                        a.get = true;
                    }
                    if ui
                        .add_enabled(facts.can_reach(), Button::new("Browse both").kind(Kind::Normal))
                        .clicked()
                    {
                        a.two_pane = true;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        super::super::files::speed_limit_button(
                            ui,
                            &mut self.transfer_speed_limit_mbps,
                            &mut self.speed_limit_input,
                        );
                    });
                });
            });
        widgets::rule(ui);

        let footer = 56.0;
        let list_h = if facts.fixed {
            (ui.available_height() - footer).max(80.0)
        } else {
            240.0
        };
        let active = self.active_count(facts);
        egui::ScrollArea::vertical()
            .id_salt("feed")
            .max_height(list_h)
            .min_scrolled_height(list_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let empty = self.outgoing.is_empty() && active == 0 && facts.recent.is_empty();
                if empty {
                    ui.add_space(list_h * 0.28);
                    ui.vertical_centered(|ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        widgets::tile(ui, Icon::Upload, 34.0, theme::RAISED, theme::MUTED);
                        let title = if facts.target.is_empty() {
                            "No device selected".to_owned()
                        } else {
                            format!("No transfers with {} yet", facts.target)
                        };
                        ui.label(RichText::new(title).font(theme::semibold(13.5)));
                        ui.label(
                            RichText::new("Drop files anywhere on this window to queue them")
                                .small()
                                .color(theme::FAINT),
                        );
                    });
                    if hovering_files(ui) {
                        let r = ui.min_rect().shrink(8.0);
                        dashed(ui, r, true);
                    }
                    return;
                }
                if !self.outgoing.is_empty() {
                    let n = self.outgoing.len();
                    let enabled = facts.can_send(n);
                    let label = self.send_label();
                    section(ui, &format!("Ready to send · {n}"), |ui| {
                        if ui
                            .add_enabled(enabled, Button::new(&label).kind(Kind::Primary).height(24.0))
                            .clicked()
                        {
                            a.send = true;
                        }
                        if ui.add(Button::new("Clear").kind(Kind::Ghost).height(24.0)).clicked() {
                            a.clear = true;
                        }
                    });
                    self.queue_rows(ui, facts, a);
                }
                if active > 0 {
                    section(ui, &format!("In progress · {active}"), |_| {});
                    self.transfer_rows(ui, facts, a);
                }
                if !facts.recent.is_empty() {
                    section(ui, &format!("Received from {}", or_device(&facts.target)), |_| {});
                    egui::Frame::new()
                        .inner_margin(Margin::symmetric(12, 4))
                        .show(ui, |ui| {
                            for r in &facts.recent {
                                recent_row(ui, r, a);
                            }
                        });
                }
            });

        // Route footer: both folders, one line each.
        widgets::rule(ui);
        egui::Frame::new()
            .inner_margin(Margin::symmetric(14, 4))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let mut pick_received = false;
                route_line(
                    ui,
                    Icon::Up,
                    theme::ACCENT,
                    &format!("{} saves to", or_device(&facts.target)),
                    &facts.dest,
                    facts.can_reach(),
                    &mut a.choose_dest,
                );
                route_line(
                    ui,
                    Icon::Down,
                    theme::GREEN,
                    &format!("{} saves to", facts.me),
                    &facts.received,
                    picking,
                    &mut pick_received,
                );
                if pick_received {
                    a.pick = Some(Pick::ReceivedFolder);
                }
            });
    }
}

// ------------------------------------------------------------------ helpers

fn or_device(target: &str) -> &str {
    if target.is_empty() { "the device" } else { target }
}

fn active_badge(ui: &mut Ui, active: usize) {
    if active > 0 {
        ui.label(RichText::new(format!("{active} active")).small().color(theme::ACCENT));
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
        if hot { theme::ACCENT_SOFT } else { theme::BG },
    );
    let pts = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
        rect.left_top(),
    ];
    let color = if hot { theme::ACCENT } else { theme::LINE_STRONG };
    painter.extend(Shape::dashed_line(&pts, Stroke::new(1.0, color), 5.0, 4.0));
}

/// A dashed drop target with Files… / Folder… buttons centred inside.
fn drop_well(ui: &mut Ui, rect: Rect, title: &str, sub: Option<&str>, a: &mut Actions) {
    let hot = hovering_files(ui);
    dashed(ui, rect, hot);
    let big = rect.height() > 150.0;
    let content_h = if big { 120.0 } else { 70.0 };
    let inner = Rect::from_center_size(rect.center(), vec2(rect.width() - 20.0, content_h));
    overlay(ui, inner, |ui: &mut Ui| {
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            if big {
                widgets::tile(ui, Icon::Upload, 36.0, theme::RAISED, theme::ACCENT);
            }
            let size = if big { 15.0 } else { 13.0 };
            ui.label(RichText::new(title).font(theme::semibold(size)).color(theme::TEXT));
            if let Some(sub) = sub {
                ui.add(egui::Label::new(RichText::new(sub).small().color(theme::MUTED)).truncate());
            }
            let w = 2.0 * 88.0 + 6.0;
            ui.allocate_ui_with_layout(vec2(w, 28.0), Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui.add(Button::new("Files…").icon(Icon::File).kind(Kind::Outline)).clicked() {
                    a.pick = Some(Pick::Files);
                }
                if ui.add(Button::new("Folder…").icon(Icon::Folder).kind(Kind::Outline)).clicked() {
                    a.pick = Some(Pick::Folder);
                }
            });
        })
        .response
    });
}

fn add_menu(ui: &mut Ui, label: &str, kind: Kind, a: &mut Actions) {
    let mut button = Button::new(label).kind(kind);
    if kind == Kind::Primary {
        button = button.icon(Icon::Up);
    }
    let response = ui.add(button);
    egui::Popup::menu(&response).show(|ui| {
        if ui.button("Files…").clicked() {
            a.pick = Some(Pick::Files);
        }
        if ui.button("Folder…").clicked() {
            a.pick = Some(Pick::Folder);
        }
    });
}

/// A bordered, rounded panel in `rect` whose contents are laid out top-down.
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
            .max_rect(rect.shrink(12.0))
            .layout(Layout::top_down(Align::Min)),
    );
    child.spacing_mut().item_spacing.y = 4.0;
    add(&mut child);
}

fn lane_title(ui: &mut Ui, icon: Icon, color: egui::Color32, title: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        widgets::icon(ui, icon, 15.0, color);
        ui.add(egui::Label::new(RichText::new(title).font(theme::semibold(13.5))).truncate());
    });
}

/// `prefix` path [Change…] [Default], with the path truncated in the middle.
fn folder_line(
    ui: &mut Ui,
    prefix: &str,
    path: &str,
    custom: bool,
    enabled: bool,
    change: &mut bool,
    reset: &mut bool,
) {
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), 24.0),
        Layout::right_to_left(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if ui
                .add_enabled(enabled, Button::new("Change…").kind(Kind::Ghost).height(22.0))
                .clicked()
            {
                *change = true;
            }
            if custom && ui.add(Button::new("Default").kind(Kind::Ghost).height(22.0)).clicked() {
                *reset = true;
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if !prefix.is_empty() {
                    ui.label(RichText::new(prefix).small().color(theme::MUTED));
                }
                widgets::icon(ui, Icon::Folder, 13.0, theme::FAINT);
                ui.add(
                    egui::Label::new(RichText::new(path).font(theme::mono(11.5)).color(theme::TEXT))
                        .truncate(),
                )
                .on_hover_text(path);
            });
        },
    );
}

fn route_line(
    ui: &mut Ui,
    icon: Icon,
    color: egui::Color32,
    who: &str,
    path: &str,
    enabled: bool,
    change: &mut bool,
) {
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), 24.0),
        Layout::right_to_left(Align::Center),
        |ui| {
            if ui
                .add_enabled(enabled, Button::new("Change…").kind(Kind::Ghost).height(22.0))
                .clicked()
            {
                *change = true;
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                widgets::icon(ui, icon, 12.0, color);
                ui.label(RichText::new(who).small().color(theme::MUTED));
                ui.add(
                    egui::Label::new(RichText::new(path).font(theme::mono(11.5)).color(theme::TEXT))
                        .truncate(),
                )
                .on_hover_text(path);
            });
        },
    );
}

fn recent_row(ui: &mut Ui, r: &RecentReceived, a: &mut Actions) {
    let (rect, response) = widgets::row(ui, 26.0, Sense::click());
    if response.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::same(5), theme::HOVER);
    }
    let painter = ui.painter();
    widgets::paint_icon(
        painter,
        Rect::from_center_size(pos2(rect.left() + 12.0, rect.center().y), vec2(14.0, 14.0)),
        Icon::File,
        theme::MUTED,
    );
    let size = crate::transfer::size(r.bytes);
    painter.text(
        pos2(rect.right() - 6.0, rect.center().y),
        Align2::RIGHT_CENTER,
        &size,
        theme::regular(11.5),
        theme::FAINT,
    );
    widgets::text(
        painter,
        pos2(rect.left() + 26.0, rect.center().y),
        Align2::LEFT_CENTER,
        &r.file,
        theme::regular(12.5),
        theme::TEXT,
        (rect.width() - 100.0).max(40.0),
    );
    if response
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(format!("Open {}", r.folder))
        .clicked()
    {
        a.open = Some(PathBuf::from(&r.folder));
    }
}

fn section(ui: &mut Ui, title: &str, trailing: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .fill(theme::RAIL)
        .inner_margin(Margin::symmetric(14, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.set_height(26.0);
                ui.set_width(ui.available_width());
                ui.label(RichText::new(title).small().strong().color(theme::MUTED));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    trailing(ui);
                });
            });
        });
    widgets::rule(ui);
}

fn tile(ui: &mut Ui, size: egui::Vec2, icon: Icon, title: &str, sub: &str, enabled: bool) -> bool {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hot = enabled && response.hovered();
    ui.painter().rect(
        rect,
        CornerRadius::same(8),
        if hot { theme::HOVER } else { theme::RAISED },
        Stroke::new(1.0, if hot { theme::LINE_STRONG } else { theme::LINE }),
        egui::StrokeKind::Inside,
    );
    let ink = if enabled { theme::TEXT } else { theme::FAINT };
    let painter = ui.painter();
    widgets::paint_icon(
        painter,
        Rect::from_center_size(pos2(rect.left() + 20.0, rect.center().y), vec2(18.0, 18.0)),
        icon,
        if enabled { theme::ACCENT } else { theme::FAINT },
    );
    let max = (rect.width() - 44.0).max(20.0);
    widgets::text(
        painter,
        pos2(rect.left() + 38.0, rect.center().y - 8.0),
        Align2::LEFT_CENTER,
        title,
        theme::semibold(12.5),
        ink,
        max,
    );
    widgets::text(
        painter,
        pos2(rect.left() + 38.0, rect.center().y + 9.0),
        Align2::LEFT_CENTER,
        sub,
        theme::regular(11.0),
        theme::FAINT,
        max,
    );
    enabled && response.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

/// PROTOTYPE switcher: a high-contrast pill pinned to the bottom centre.
fn switcher(ctx: &egui::Context) {
    let n = VARIANTS.len();
    let step = |delta: isize| {
        let i = VARIANT.load(Ordering::Relaxed) as isize;
        VARIANT.store(((i + delta).rem_euclid(n as isize)) as usize, Ordering::Relaxed);
    };
    if !ctx.egui_wants_keyboard_input() {
        let (left, right) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
            )
        });
        if left {
            step(-1);
        }
        if right {
            step(1);
        }
    }
    egui::Area::new(egui::Id::unique("transfers_prototype_switcher"))
        .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -44.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(egui::Color32::from_rgb(255, 214, 10))
                .corner_radius(CornerRadius::same(18))
                .inner_margin(Margin::symmetric(10, 4))
                .shadow(egui::epaint::Shadow {
                    offset: [0, 4],
                    blur: 16,
                    spread: 0,
                    color: egui::Color32::from_black_alpha(140),
                })
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let ink = egui::Color32::BLACK;
                        let arrow = |ui: &mut Ui, s: &str| {
                            ui.add(
                                egui::Button::new(RichText::new(s).color(ink).strong())
                                    .fill(egui::Color32::TRANSPARENT)
                                    .stroke(Stroke::NONE),
                            )
                            .clicked()
                        };
                        if arrow(ui, "◀") {
                            step(-1);
                        }
                        let (key, name) = VARIANTS[VARIANT.load(Ordering::Relaxed)];
                        ui.label(
                            RichText::new(format!("PROTOTYPE  {key} · {name}"))
                                .color(ink)
                                .font(theme::semibold(12.5)),
                        );
                        if arrow(ui, "▶") {
                            step(1);
                        }
                    });
                });
        });
}

/// Lays `add` out inside `rect` without moving `ui`'s cursor (unlike `Ui::put`).
fn overlay(ui: &mut Ui, rect: Rect, add: impl FnOnce(&mut Ui) -> egui::Response) {
    let builder = egui::UiBuilder::new()
        .max_rect(rect)
        .layout(Layout::top_down(Align::Center));
    add(&mut ui.new_child(builder));
}

/// A full-width button with a centred label; `primary` uses the accent fill.
fn wide(ui: &mut Ui, label: &str, height: f32, enabled: bool, primary: bool) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    let hot = enabled && response.hovered();
    let (fill, line, ink) = match (enabled, primary) {
        (false, _) => (theme::RAISED, theme::LINE, theme::FAINT),
        (true, true) if hot => (theme::ACCENT_HOVER, theme::ACCENT_HOVER, theme::ACCENT_INK),
        (true, true) => (theme::ACCENT, theme::ACCENT, theme::ACCENT_INK),
        (true, false) if hot => (theme::HOVER, theme::FAINT, theme::TEXT),
        (true, false) => (theme::RAISED, theme::LINE_STRONG, theme::TEXT),
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(7),
        fill,
        Stroke::new(1.0, line),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        theme::semibold(13.0),
        ink,
    );
    enabled && response.on_hover_cursor(CursorIcon::PointingHand).clicked()
}
