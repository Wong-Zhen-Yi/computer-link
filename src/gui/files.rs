//! Variant C two-pane file browser: browse this computer and a linked remote
//! computer side by side, copy files in either direction with → / ←, and track
//! the transfer queue along the bottom.

use std::collections::BTreeSet;
use std::path::PathBuf;

use anyhow::Result;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Layout, Margin, Rect, RichText, Sense,
    Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};
use tokio::sync::oneshot;

use super::widgets::{self, Button, Icon, Kind};
use super::{Gui, TransferStatus, format_speed_limit_arg, open_in_file_manager, theme};
use crate::proto::{FolderFiles, FolderList, RemoteFile};

type DirResult = Result<(FolderList, FolderFiles)>;

/// Blue-tinted row fill matching the Variant C selection highlight (`#22324d`).
const SELECTED_FILL: Color32 = Color32::from_rgb(34, 50, 77);
const FILE_ROW_HEIGHT: f32 = 27.0;
const MID_COL_WIDTH: f32 = 44.0;
const SPEED_PRESETS_MBPS: &[f64] = &[5.0, 10.0, 25.0, 50.0, 100.0];

#[derive(Clone)]
struct PaneEntry {
    name: String,
    is_dir: bool,
    bytes: u64,
}

#[derive(Default)]
struct PaneState {
    list: Option<FolderList>,
    files: Vec<RemoteFile>,
    selected: BTreeSet<String>,
    last_clicked: Option<usize>,
    error: Option<String>,
    editing_path: bool,
    typed: String,
}

impl PaneState {
    fn entries(&self) -> Vec<PaneEntry> {
        let mut out = Vec::new();
        if let Some(list) = &self.list {
            for folder in &list.folders {
                out.push(PaneEntry {
                    name: folder.clone(),
                    is_dir: true,
                    bytes: 0,
                });
            }
        }
        for file in &self.files {
            out.push(PaneEntry {
                name: file.name.clone(),
                is_dir: false,
                bytes: file.bytes,
            });
        }
        out
    }

    fn selected_stats(&self) -> (usize, u64) {
        let count = self.selected.len();
        let bytes = self
            .files
            .iter()
            .filter(|f| self.selected.contains(&f.name))
            .map(|f| f.bytes)
            .sum();
        (count, bytes)
    }

    fn current_path(&self) -> Option<&str> {
        self.list.as_ref().map(|l| l.path.as_str())
    }
}

/// Live overlay state for an item inside the currently viewed remote folder.
#[derive(Clone, PartialEq, Eq)]
enum RemoteOverlay {
    Verified,
    Active(u8),
    Queued,
    Skipped,
}

/// How an item in one pane compares against the folder currently open in the
/// opposite pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CrossPaneMatch {
    /// Same-named file with identical byte length exists in the other folder.
    SameSize,
    /// Same-named file exists in the other folder, but its byte length differs.
    DifferentSize(u64),
    /// Same-named subfolder exists in both folders.
    BothDirs,
}

/// Folder-level match summary between the local and remote panes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FolderComparison {
    /// Entries present in both folders (same type, and same size for files).
    matched: usize,
    /// Files present in both folders with different sizes.
    diff_size: usize,
    /// Entries only in the local folder.
    only_local: usize,
    /// Entries only in the remote folder.
    only_remote: usize,
    /// Percentage of union entries that match (`0..=100`).
    percent: u8,
}

impl FolderComparison {
    fn total_union(&self) -> usize {
        self.matched + self.diff_size + self.only_local + self.only_remote
    }
}

/// Actions returned from a single pane.
#[derive(Default)]
struct PaneAction {
    nav: Option<Option<String>>,
    transfer_selected: bool,
}

/// State for the Variant C two-pane file browser.
pub(super) struct TwoPaneBrowser {
    pub(super) device: String,
    local: PaneState,
    remote: PaneState,
    remote_pending: Option<oneshot::Receiver<DirResult>>,
    /// Number of finished transfer sessions last observed, to auto-refresh panes.
    finished_transfers: usize,
}

impl TwoPaneBrowser {
    fn new(device: String) -> Self {
        Self {
            device,
            local: PaneState::default(),
            remote: PaneState::default(),
            remote_pending: None,
            finished_transfers: 0,
        }
    }

    fn load_local(&mut self, path: Option<&str>) {
        self.local.selected.clear();
        self.local.last_clicked = None;
        self.local.editing_path = false;
        match crate::transfer::list_dir(path) {
            Ok((list, files)) => {
                self.local.typed.clone_from(&list.path);
                self.local.list = Some(list);
                self.local.files = files.files;
                self.local.error = None;
            }
            Err(e) => {
                self.local.error = Some(format!("{e:#}"));
            }
        }
    }
}

impl Gui {
    /// Opens the Variant C two-pane file browser for `device`.
    pub(super) fn open_two_pane(&mut self, ctx: &egui::Context, device: String) {
        let mut browser = TwoPaneBrowser::new(device.clone());
        browser.load_local(None);
        browser.finished_transfers = self.finished_transfer_count();
        let remote_start = self.send_folders.get(&device).cloned();
        self.two_pane = Some(browser);
        self.load_two_pane_remote(ctx, remote_start);
    }

    fn finished_transfer_count(&mut self) -> usize {
        let mut count = 0;
        for s in &mut self.sessions {
            if s.is_transfer() && !s.proc.running() {
                count += 1;
            }
        }
        count
    }

    fn load_two_pane_remote(&mut self, ctx: &egui::Context, path: Option<String>) {
        let Some(browser) = &mut self.two_pane else {
            return;
        };
        browser.remote.selected.clear();
        browser.remote.last_clicked = None;
        browser.remote.editing_path = false;
        let (done, pending) = oneshot::channel();
        browser.remote_pending = Some(pending);
        let device = browser.device.clone();
        let port = self.remote_port;
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let _ = done.send(crate::transfer::remote_dir(&device, port, path).await);
            ctx.request_repaint();
        });
    }

    /// Renders the Variant C two-pane file browser inside the central panel.
    pub(super) fn show_two_pane(&mut self, ui: &mut Ui, me: &str) {
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            let editing = self
                .two_pane
                .as_ref()
                .is_some_and(|b| b.local.editing_path || b.remote.editing_path);
            if editing {
                if let Some(b) = &mut self.two_pane {
                    b.local.editing_path = false;
                    b.remote.editing_path = false;
                }
            } else {
                self.two_pane = None;
                return;
            }
        }

        // Poll async remote listing.
        if let Some(browser) = &mut self.two_pane
            && let Some(pending) = &mut browser.remote_pending
            && let Ok(result) = pending.try_recv()
        {
            browser.remote_pending = None;
            match result {
                Ok((list, files)) => {
                    browser.remote.typed.clone_from(&list.path);
                    browser.remote.list = Some(list);
                    browser.remote.files = files.files;
                    browser.remote.selected.clear();
                    browser.remote.last_clicked = None;
                    browser.remote.error = None;
                }
                Err(e) => {
                    browser.remote.error = Some(format!("{e:#}"));
                }
            }
        }

        // Auto-refresh both panes when a transfer finishes.
        let finished_now = self.finished_transfer_count();
        let mut auto_refresh_remote = None;
        if let Some(browser) = &mut self.two_pane
            && finished_now > browser.finished_transfers
        {
            browser.finished_transfers = finished_now;
            let local_cur = browser.local.current_path().map(str::to_owned);
            browser.load_local(local_cur.as_deref());
            auto_refresh_remote = browser.remote.current_path().map(str::to_owned);
        }
        if let Some(path) = auto_refresh_remote {
            self.load_two_pane_remote(ui.ctx(), Some(path));
        }

        let Some(device) = self.two_pane.as_ref().map(|b| b.device.clone()) else {
            return;
        };
        let route_label = match self.route_to(&device) {
            crate::lan::Route::Auto => "Auto",
            crate::lan::Route::Lan => "LAN",
            crate::lan::Route::Tailscale => "Tailscale",
        };

        // Collect live transfer overlays for the currently viewed remote folder.
        let remote_path_now = self
            .two_pane
            .as_ref()
            .and_then(|b| b.remote.current_path())
            .map(str::to_owned);
        let overlays =
            collect_remote_overlays(&mut self.sessions, &device, remote_path_now.as_deref());

        let mut close_browser = false;
        let mut local_nav: Option<Option<String>> = None;
        let mut remote_nav: Option<Option<String>> = None;
        let mut send_selected = false;
        let mut get_selected = false;
        let mut dismiss_session: Option<usize> = None;
        let mut open_local_folder: Option<PathBuf> = None;

        // Compute cross-pane presence & folder match % when both folders are loaded.
        let comparison = self.two_pane.as_ref().and_then(|b| {
            if b.local.list.is_some() && b.remote.list.is_some() {
                Some(compare_panes(&b.local, &b.remote))
            } else {
                None
            }
        });
        let (local_matches, remote_matches) = self
            .two_pane
            .as_ref()
            .filter(|b| b.local.list.is_some() && b.remote.list.is_some())
            .map(|b| {
                (
                    pane_match_map(&b.local, &b.remote),
                    pane_match_map(&b.remote, &b.local),
                )
            })
            .unwrap_or_default();

        // Top bar: Back + title + folder match pill on the left, connection summary on the right.
        let total_width = ui.available_width();
        ui.horizontal(|ui| {
            ui.set_width(total_width);
            ui.spacing_mut().item_spacing.x = 8.0;
            if ui
                .add(Button::new("← Back").kind(Kind::Ghost).height(28.0))
                .on_hover_text("Return to device view (Esc)")
                .clicked()
            {
                close_browser = true;
            }
            ui.label(
                RichText::new("Files")
                    .font(theme::semibold(15.0))
                    .color(theme::TEXT),
            );
            if let Some(cmp) = comparison {
                let total = cmp.total_union();
                let label = if total == 0 {
                    "Both empty · 100% match".to_owned()
                } else {
                    format!("{}% match · {}/{total} in both", cmp.percent, cmp.matched)
                };
                let (fg, bg) = if cmp.percent == 100 {
                    (theme::GREEN, theme::GREEN_SOFT)
                } else if cmp.matched > 0 || cmp.diff_size > 0 {
                    (theme::ACCENT, theme::ACCENT_SOFT)
                } else {
                    (theme::MUTED, theme::RAISED)
                };
                let tip = format!(
                    "Folder comparison between {me} and {device}:\n\
                     • {} already in both (same size)\n\
                     • {} in both with different size\n\
                     • {} only on {me}\n\
                     • {} only on {device}",
                    cmp.matched, cmp.diff_size, cmp.only_local, cmp.only_remote
                );
                widgets::pill(ui, &label, fg, bg).on_hover_text(tip);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if ui
                    .add(Button::icon_only(Icon::Close, "Close file browser").height(26.0))
                    .clicked()
                {
                    close_browser = true;
                }
                widgets::pill(ui, route_label, theme::GREEN, theme::GREEN_SOFT);
                ui.label(
                    RichText::new(format!("{me}  ←→  {device}"))
                        .font(theme::regular(12.5))
                        .color(theme::MUTED),
                );
            });
        });
        ui.add_space(10.0);

        // Reserve space at the bottom for the Queue card.
        let transfer_count = self.sessions.iter().filter(|s| s.is_transfer()).count();
        let queue_height = if transfer_count == 0 {
            82.0
        } else {
            (46.0 + (transfer_count.min(3) as f32) * 44.0).min(186.0)
        };
        let panes_height = (ui.available_height() - queue_height - 12.0).max(200.0);
        let pane_width = ((total_width - MID_COL_WIDTH) * 0.5).floor().max(180.0);

        // Two-pane row: Local | → ← | Remote.
        if let Some(browser) = &mut self.two_pane {
            let remote_loading = browser.remote_pending.is_some();
            let can_send =
                !browser.local.selected.is_empty() && browser.remote.current_path().is_some();
            let can_get =
                !browser.remote.selected.is_empty() && browser.local.current_path().is_some();
            let local_free = browser
                .local
                .current_path()
                .and_then(|p| crate::transfer::available_space(std::path::Path::new(p)));

            ui.allocate_ui_with_layout(
                vec2(total_width, panes_height),
                Layout::left_to_right(Align::TOP),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;

                    // Left pane: this computer (explicit top-down layout bounded to pane_width)
                    ui.allocate_ui_with_layout(
                        vec2(pane_width, panes_height),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.set_max_width(pane_width);
                            let act = show_pane(
                                ui,
                                "local_pane",
                                me,
                                "this computer",
                                &mut browser.local,
                                false,
                                &[],
                                &local_matches,
                                comparison.is_some(),
                                &device,
                                "Send",
                                "→",
                                can_send,
                                local_free,
                                panes_height,
                            );
                            local_nav = act.nav;
                            if act.transfer_selected {
                                send_selected = true;
                            }
                        },
                    );

                    // Middle transfer column: → / ←
                    ui.allocate_ui_with_layout(
                        vec2(MID_COL_WIDTH, panes_height),
                        Layout::top_down(Align::Center),
                        |ui| {
                            let top_pad = ((panes_height - 76.0) * 0.5).max(12.0);
                            ui.add_space(top_pad);
                            let send_tip = if can_send {
                                format!(
                                    "Send {} selected to {device}:{}",
                                    browser.local.selected.len(),
                                    browser.remote.current_path().unwrap_or("")
                                )
                            } else {
                                "Select files or folders on this computer to send →".into()
                            };
                            if arrow_action_button(ui, "→", can_send, &send_tip) {
                                send_selected = true;
                            }
                            ui.add_space(8.0);
                            let get_tip = if can_get {
                                format!(
                                    "Download {} selected from {device} into {}",
                                    browser.remote.selected.len(),
                                    browser.local.current_path().unwrap_or("")
                                )
                            } else {
                                format!("Select files or folders on {device} to download ←")
                            };
                            if arrow_action_button(ui, "←", can_get, &get_tip) {
                                get_selected = true;
                            }
                        },
                    );

                    // Right pane: remote computer (explicit top-down layout bounded to pane_width)
                    ui.allocate_ui_with_layout(
                        vec2(pane_width, panes_height),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.set_max_width(pane_width);
                            let act = show_pane(
                                ui,
                                "remote_pane",
                                &device,
                                "remote",
                                &mut browser.remote,
                                remote_loading,
                                &overlays,
                                &remote_matches,
                                comparison.is_some(),
                                me,
                                "Get",
                                "←",
                                can_get,
                                None,
                                panes_height,
                            );
                            remote_nav = act.nav;
                            if act.transfer_selected {
                                get_selected = true;
                            }
                        },
                    );
                },
            );
        }

        ui.add_space(12.0);

        // Bottom Queue card.
        widgets::card(ui, Some(queue_height), |ui| {
            let mut running_count = 0usize;
            let mut active_meta: Option<String> = None;
            for s in &mut self.sessions {
                if !s.is_transfer() || !s.proc.running() {
                    continue;
                }
                running_count += 1;
                if active_meta.is_none() {
                    let st = s.proc.status();
                    if let Some(t) = st.transfer.as_ref() {
                        let mut parts = Vec::new();
                        if !t.progress.is_empty() {
                            parts.push(t.progress.clone());
                        }
                        if !t.eta.is_empty() {
                            parts.push(t.eta.clone());
                        }
                        if !parts.is_empty() {
                            active_meta = Some(parts.join(" · "));
                        }
                    }
                }
            }

            // Queue header row
            egui::Frame::new()
                .inner_margin(Margin::symmetric(14, 8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.label(
                            RichText::new("Queue")
                                .font(theme::semibold(13.0))
                                .color(theme::TEXT),
                        );
                        if running_count > 0 {
                            widgets::pill(
                                ui,
                                &format!("{running_count} running"),
                                theme::ACCENT,
                                theme::ACCENT_SOFT,
                            );
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            speed_limit_button(
                                ui,
                                &mut self.transfer_speed_limit_mbps,
                                &mut self.speed_limit_input,
                            );
                            if let Some(meta) = active_meta {
                                ui.label(RichText::new(meta).small().color(theme::MUTED));
                            }
                        });
                    });
                });

            widgets::rule(ui);

            if transfer_count == 0 {
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(
                                "Select files or folders and click → to send or ← to download.",
                            )
                            .small()
                            .color(theme::FAINT),
                        );
                    });
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("two_pane_queue")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let mut shown = 0usize;
                        for (i, session) in self.sessions.iter_mut().enumerate().rev() {
                            if !session.is_transfer() {
                                continue;
                            }
                            if shown > 0 {
                                widgets::rule(ui);
                            }
                            shown += 1;
                            let (dismiss, show_dir) = queue_session_row(ui, session);
                            if dismiss {
                                dismiss_session = Some(i);
                            }
                            if let Some(dir) = show_dir {
                                open_local_folder = Some(dir);
                            }
                        }
                    });
            }
        });

        // Apply deferred actions.
        if let Some(path) = local_nav
            && let Some(browser) = &mut self.two_pane
        {
            browser.load_local(path.as_deref());
        }
        if let Some(path) = remote_nav {
            self.load_two_pane_remote(ui.ctx(), path);
        }
        if send_selected
            && let Some(browser) = &mut self.two_pane
            && let (Some(local_dir), Some(remote_dir)) = (
                browser.local.current_path().map(PathBuf::from),
                browser.remote.current_path().map(str::to_owned),
            )
        {
            let paths: Vec<PathBuf> = browser
                .local
                .selected
                .iter()
                .map(|name| local_dir.join(name))
                .collect();
            let target = browser.device.clone();
            if self.send_paths_to(ui.ctx(), target.clone(), target, paths, Some(remote_dir))
                && let Some(browser) = &mut self.two_pane
            {
                browser.local.selected.clear();
                browser.local.last_clicked = None;
            }
        }
        if get_selected
            && let Some(browser) = &mut self.two_pane
            && let (Some(local_dir), Some(remote_dir)) = (
                browser.local.current_path().map(str::to_owned),
                browser.remote.current_path().map(str::to_owned),
            )
        {
            let remote_paths: Vec<String> = browser
                .remote
                .selected
                .iter()
                .map(|name| join_remote(&remote_dir, name))
                .collect();
            let target = browser.device.clone();
            if self.get_files(ui.ctx(), target, remote_paths, Some(local_dir))
                && let Some(browser) = &mut self.two_pane
            {
                browser.remote.selected.clear();
                browser.remote.last_clicked = None;
            }
        }
        if let Some(i) = dismiss_session {
            self.sessions.remove(i);
        }
        if let Some(dir) = open_local_folder
            && let Err(e) = open_in_file_manager(&dir)
        {
            self.notice = Some(format!("{e:#}"));
        }
        if close_browser {
            self.two_pane = None;
        }
    }
}

/// Renders one side (local or remote) of the two-pane browser.
#[allow(clippy::too_many_arguments)]
fn show_pane(
    ui: &mut Ui,
    id: &str,
    title: &str,
    subtitle: &str,
    pane: &mut PaneState,
    loading: bool,
    overlays: &[(String, RemoteOverlay)],
    matches: &std::collections::HashMap<String, CrossPaneMatch>,
    has_comparison: bool,
    other_device: &str,
    action_verb: &str,
    action_arrow: &str,
    can_transfer: bool,
    free_space: Option<u64>,
    height: f32,
) -> PaneAction {
    let mut action = PaneAction::default();
    let mut nav: Option<Option<String>> = None;

    widgets::card(ui, Some(height), |ui| {
        // Pane header: device name + role + Up / Home / Refresh buttons.
        egui::Frame::new()
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(
                        RichText::new(title)
                            .font(theme::semibold(13.0))
                            .color(theme::TEXT),
                    );
                    ui.label(RichText::new(subtitle).small().color(theme::MUTED));

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        let refresh =
                            Button::icon_only(Icon::Refresh, "Refresh folder").height(24.0);
                        if ui.add_enabled(!loading, refresh).clicked() {
                            nav = Some(pane.current_path().map(str::to_owned));
                        }
                        // Places / Home shortcut menu.
                        let places = pane
                            .list
                            .as_ref()
                            .map(|l| l.places.clone())
                            .unwrap_or_default();
                        let home_btn = Button::icon_only(Icon::Home, "Home / Places").height(24.0);
                        if places.len() <= 1 {
                            if ui
                                .add_enabled(!loading, home_btn)
                                .on_hover_text("Home folder")
                                .clicked()
                            {
                                nav = Some(None);
                            }
                        } else {
                            let resp = ui
                                .add_enabled(!loading, home_btn)
                                .on_hover_text("Jump to folder");
                            egui::Popup::menu(&resp).show(|ui| {
                                for place in &places {
                                    if ui.button(place).clicked() {
                                        nav = Some(Some(place.clone()));
                                    }
                                }
                            });
                        }
                        let parent = pane.list.as_ref().and_then(|l| l.parent.clone());
                        let up = Button::icon_only(Icon::Up, "Parent folder").height(24.0);
                        if ui.add_enabled(!loading && parent.is_some(), up).clicked() {
                            nav = Some(parent);
                        }
                    });
                });
            });

        widgets::rule(ui);

        // Path breadcrumb bar (click to edit path directly, or click any segment).
        egui::Frame::new()
            .inner_margin(Margin::symmetric(12, 6))
            .show(ui, |ui| {
                if pane.editing_path {
                    ui.horizontal(|ui| {
                        ui.set_width(ui.available_width());
                        let go_btn = Button::new("Go").height(24.0);
                        let w = ui.available_width() - go_btn.width(ui) - 6.0;
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut pane.typed)
                                .font(theme::mono(12.0))
                                .desired_width(w.max(60.0))
                                .margin(Margin::symmetric(6, 3)),
                        );
                        let enter =
                            edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if ui.add_enabled(!loading, go_btn).clicked() || enter {
                            pane.editing_path = false;
                            let trimmed = pane.typed.trim().to_owned();
                            nav = Some((!trimmed.is_empty()).then_some(trimmed));
                        }
                    });
                } else if let Some(path) = pane.current_path().map(str::to_owned) {
                    ui.horizontal(|ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.x = 2.0;
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let edit = ui
                                .add(Button::new("Edit").kind(Kind::Ghost).height(20.0))
                                .on_hover_text("Type a folder path");
                            if edit.clicked() {
                                pane.typed = path.clone();
                                pane.editing_path = true;
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                let crumbs = split_breadcrumbs(&path);
                                let total = crumbs.len();
                                let start = total.saturating_sub(4);
                                if start > 0 {
                                    ui.label(
                                        RichText::new("… /")
                                            .font(theme::mono(12.0))
                                            .color(theme::FAINT),
                                    );
                                }
                                for (idx, (label, target_path)) in
                                    crumbs.into_iter().enumerate().skip(start)
                                {
                                    if idx > start {
                                        ui.label(
                                            RichText::new("/")
                                                .font(theme::mono(12.0))
                                                .color(theme::FAINT),
                                        );
                                    }
                                    let is_last = idx + 1 == total;
                                    let color = if is_last { theme::TEXT } else { theme::MUTED };
                                    let resp = ui
                                        .add(
                                            egui::Label::new(
                                                RichText::new(label)
                                                    .font(theme::mono(12.0))
                                                    .color(color),
                                            )
                                            .truncate()
                                            .sense(Sense::click()),
                                        )
                                        .on_hover_cursor(CursorIcon::PointingHand)
                                        .on_hover_text(&target_path);
                                    if resp.clicked() && !is_last {
                                        nav = Some(Some(target_path));
                                    }
                                }
                            });
                        });
                    });
                } else {
                    ui.label(
                        RichText::new("—")
                            .font(theme::mono(12.0))
                            .color(theme::FAINT),
                    );
                }
            });

        widgets::rule(ui);

        if let Some(error) = &pane.error {
            egui::Frame::new()
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(error).small().color(theme::RED)).wrap());
                });
        }

        // Scrollable file & folder list.
        let list_height = (ui.available_height() - 40.0).max(80.0);
        let entries = pane.entries();
        let entry_names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
        let mut clicked_row: Option<(usize, bool, bool)> = None;
        let mut open_dir: Option<String> = None;

        egui::ScrollArea::vertical()
            .id_salt(id)
            .min_scrolled_height(list_height)
            .max_height(list_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if loading {
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.add_space(12.0);
                        ui.spinner();
                        ui.label(RichText::new("Reading folder…").color(theme::MUTED));
                    });
                    return;
                }
                if entries.is_empty() && overlays.is_empty() {
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.add_space(12.0);
                        ui.label(RichText::new("This folder is empty.").color(theme::FAINT));
                    });
                    return;
                }

                for (idx, entry) in entries.iter().enumerate() {
                    let selected = pane.selected.contains(&entry.name);
                    let overlay = find_overlay(overlays, &entry.name, entry.is_dir);
                    let cross = matches.get(&entry.name).copied();
                    let (resp, checkbox_clicked) = paint_file_row(
                        ui,
                        entry,
                        selected,
                        overlay.as_ref(),
                        cross,
                        has_comparison,
                        other_device,
                    );
                    if resp.double_clicked() && entry.is_dir {
                        open_dir = Some(entry.name.clone());
                    } else if checkbox_clicked {
                        clicked_row = Some((idx, true, false));
                    } else if resp.clicked() {
                        let mods = ui.input(|i| i.modifiers);
                        clicked_row = Some((idx, mods.command || mods.ctrl, mods.shift));
                    }
                }

                // Show queued / active overlay items that aren't in the remote listing yet.
                for (name, overlay) in overlays {
                    let clean = name.trim_end_matches('/');
                    let already_listed = entries.iter().any(|e| e.name == clean);
                    if !already_listed {
                        let ghost = PaneEntry {
                            name: clean.to_owned(),
                            is_dir: name.ends_with('/'),
                            bytes: 0,
                        };
                        paint_file_row(ui, &ghost, false, Some(overlay), None, false, other_device);
                    }
                }
            });

        if let Some((idx, toggle, range)) = clicked_row {
            let name = &entry_names[idx];
            if range && let Some(anchor) = pane.last_clicked {
                let (lo, hi) = if anchor <= idx {
                    (anchor, idx)
                } else {
                    (idx, anchor)
                };
                for item in &entry_names[lo..=hi] {
                    pane.selected.insert(item.clone());
                }
            } else if toggle {
                if !pane.selected.remove(name) {
                    pane.selected.insert(name.clone());
                }
                pane.last_clicked = Some(idx);
            } else {
                // Single click toggles if it's the only selected item, otherwise selects it.
                if pane.selected.len() == 1 && pane.selected.contains(name) {
                    pane.selected.clear();
                    pane.last_clicked = None;
                } else {
                    pane.selected.clear();
                    pane.selected.insert(name.clone());
                    pane.last_clicked = Some(idx);
                }
            }
        }
        if let Some(dir_name) = open_dir
            && let Some(cur) = pane.current_path()
        {
            nav = Some(Some(join_remote(cur, &dir_name)));
        }

        // Footer bar: selection stats + Select new / Clear / primary Send or Get action.
        widgets::rule(ui);
        egui::Frame::new()
            .inner_margin(Margin::symmetric(12, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.set_width(ui.available_width());
                    let (sel_count, sel_bytes) = pane.selected_stats();
                    let already_in_sel = pane
                        .selected
                        .iter()
                        .filter(|n| {
                            matches!(
                                matches.get(*n),
                                Some(CrossPaneMatch::SameSize | CrossPaneMatch::BothDirs)
                            )
                        })
                        .count();
                    let new_in_folder = entries
                        .iter()
                        .filter(|e| {
                            !matches!(
                                matches.get(&e.name),
                                Some(CrossPaneMatch::SameSize | CrossPaneMatch::BothDirs)
                            )
                        })
                        .count();

                    let footer = if sel_count > 0 {
                        let base = if sel_bytes > 0 {
                            format!(
                                "{sel_count} selected · {}",
                                crate::transfer::size(sel_bytes)
                            )
                        } else {
                            format!("{sel_count} selected")
                        };
                        if already_in_sel > 0 {
                            format!("{base} ({already_in_sel} already there)")
                        } else {
                            base
                        }
                    } else {
                        let total = entries.len();
                        let count_text = if total == 1 {
                            "1 item".to_owned()
                        } else {
                            format!("{total} items")
                        };
                        if let Some(free) = free_space {
                            format!("{count_text} · {} free", crate::transfer::size(free))
                        } else {
                            count_text
                        }
                    };
                    ui.label(RichText::new(footer).small().color(theme::MUTED));

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if sel_count > 0 {
                            let label = if action_arrow == "→" {
                                format!("{action_verb} {sel_count} {action_arrow}")
                            } else {
                                format!("{action_arrow} {action_verb} {sel_count}")
                            };
                            if ui
                                .add_enabled(
                                    can_transfer,
                                    Button::new(&label).kind(Kind::Primary).height(24.0),
                                )
                                .clicked()
                            {
                                action.transfer_selected = true;
                            }
                            if ui
                                .add(Button::new("Clear").kind(Kind::Ghost).height(22.0))
                                .clicked()
                            {
                                pane.selected.clear();
                                pane.last_clicked = None;
                            }
                        } else if !entries.is_empty() && new_in_folder > 0 && !matches.is_empty() {
                            let label = format!("Select {new_in_folder} new");
                            if ui
                                .add(Button::new(&label).kind(Kind::Ghost).height(22.0))
                                .on_hover_text(format!(
                                    "Select items not already matched on {other_device}"
                                ))
                                .clicked()
                            {
                                for e in &entries {
                                    if !matches!(
                                        matches.get(&e.name),
                                        Some(CrossPaneMatch::SameSize | CrossPaneMatch::BothDirs)
                                    ) {
                                        pane.selected.insert(e.name.clone());
                                    }
                                }
                            }
                        }
                    });
                });
            });
    });

    action.nav = nav;
    action
}

fn paint_file_row(
    ui: &mut Ui,
    entry: &PaneEntry,
    selected: bool,
    overlay: Option<&RemoteOverlay>,
    cross: Option<CrossPaneMatch>,
    has_comparison: bool,
    other_device: &str,
) -> (egui::Response, bool) {
    let (rect, response) = widgets::row(ui, FILE_ROW_HEIGHT, Sense::click());
    let painter = ui.painter();

    let bg = if selected {
        Some(SELECTED_FILL)
    } else if matches!(overlay, Some(RemoteOverlay::Verified)) {
        Some(theme::GREEN_SOFT)
    } else if response.hovered() {
        Some(theme::HOVER)
    } else {
        None
    };
    if let Some(fill) = bg {
        painter.rect_filled(rect, CornerRadius::ZERO, fill);
    }

    // Subtle selection checkbox on the left so users can multi-select with single clicks.
    let cb_rect =
        Rect::from_center_size(pos2(rect.left() + 14.0, rect.center().y), Vec2::splat(13.0));
    let cb_stroke = if selected {
        Stroke::new(1.2, theme::ACCENT)
    } else if response.hovered() {
        Stroke::new(1.0, theme::FAINT)
    } else {
        Stroke::new(1.0, theme::LINE_STRONG)
    };
    let cb_fill = if selected {
        theme::ACCENT
    } else {
        Color32::TRANSPARENT
    };
    painter.rect(
        cb_rect,
        CornerRadius::same(3),
        cb_fill,
        cb_stroke,
        StrokeKind::Inside,
    );
    if selected {
        let tick = Rect::from_center_size(cb_rect.center(), Vec2::splat(9.0));
        widgets::paint_icon(painter, tick, Icon::Check, theme::ACCENT_INK);
    }
    let checkbox_clicked = response.clicked()
        && response
            .interact_pointer_pos()
            .is_some_and(|p| p.x <= rect.left() + 26.0);

    let dimmed = matches!(
        overlay,
        Some(RemoteOverlay::Queued | RemoteOverlay::Skipped)
    );
    let icon_color = if entry.is_dir {
        if dimmed { theme::FAINT } else { theme::ACCENT }
    } else if dimmed {
        theme::FAINT
    } else {
        theme::MUTED
    };
    let icon = if entry.is_dir {
        Icon::Folder
    } else {
        Icon::File
    };
    let icon_rect =
        Rect::from_center_size(pos2(rect.left() + 34.0, rect.center().y), Vec2::splat(14.0));
    widgets::paint_icon(painter, icon_rect, icon, icon_color);

    // Right column: size or queued status.
    let right_text = match overlay {
        Some(RemoteOverlay::Queued) => "queued".to_owned(),
        _ if entry.is_dir => "—".to_owned(),
        _ => crate::transfer::size(entry.bytes),
    };
    let right_rect = widgets::text(
        painter,
        pos2(rect.right() - 12.0, rect.center().y),
        Align2::RIGHT_CENTER,
        right_text,
        theme::regular(11.5),
        theme::FAINT,
        74.0,
    );

    // Name + optional inline status tag (live transfer overlay takes priority over cross-pane match).
    let name_left = rect.left() + 48.0;
    let display_name = if entry.is_dir {
        format!("{}/", entry.name)
    } else {
        entry.name.clone()
    };
    let (tag_text, tag_color, draw_check) = match overlay {
        Some(RemoteOverlay::Verified) => (None, theme::GREEN, true),
        Some(RemoteOverlay::Active(pct)) => (Some(format!("{pct}%")), theme::ACCENT, false),
        Some(RemoteOverlay::Skipped) => (Some("same, skip".to_owned()), theme::FAINT, false),
        Some(RemoteOverlay::Queued) => (None, theme::FAINT, false),
        None => match cross {
            Some(CrossPaneMatch::SameSize | CrossPaneMatch::BothDirs) => {
                (Some("in both".to_owned()), theme::GREEN, false)
            }
            Some(CrossPaneMatch::DifferentSize(_)) => {
                (Some("diff size".to_owned()), theme::AMBER, false)
            }
            None => (None, theme::FAINT, false),
        },
    };
    let tag_w = if draw_check {
        20.0
    } else {
        tag_text
            .as_deref()
            .map(|t| widgets::text_width(ui, t, theme::semibold(11.0)) + 10.0)
            .unwrap_or(0.0)
    };
    let max_name_w = (right_rect.left() - name_left - tag_w - 8.0).max(40.0);
    let name_color = if dimmed { theme::MUTED } else { theme::TEXT };
    let name_rect = widgets::text(
        painter,
        pos2(name_left, rect.center().y),
        Align2::LEFT_CENTER,
        display_name,
        theme::regular(12.5),
        name_color,
        max_name_w,
    );
    if draw_check {
        let check_rect = Rect::from_center_size(
            pos2(name_rect.right() + 10.0, rect.center().y),
            Vec2::splat(12.0),
        );
        widgets::paint_icon(painter, check_rect, Icon::Check, theme::GREEN);
    } else if let Some(tag) = tag_text {
        widgets::text(
            painter,
            pos2(name_rect.right() + 6.0, rect.center().y),
            Align2::LEFT_CENTER,
            tag,
            theme::semibold(11.0),
            tag_color,
            tag_w,
        );
    }

    let hover = match cross {
        Some(CrossPaneMatch::SameSize) => Some(format!(
            "Already in {other_device}'s folder with the same size ({})",
            crate::transfer::size(entry.bytes)
        )),
        Some(CrossPaneMatch::BothDirs) => Some(format!("Folder also exists on {other_device}")),
        Some(CrossPaneMatch::DifferentSize(other_bytes)) => Some(format!(
            "Exists on {other_device} with a different size (here: {}, on {other_device}: {})",
            crate::transfer::size(entry.bytes),
            crate::transfer::size(other_bytes)
        )),
        None if has_comparison && overlay.is_none() => {
            Some(format!("Not in {other_device}'s current folder"))
        }
        None => None,
    };
    let mut response = response.on_hover_cursor(CursorIcon::PointingHand);
    if let Some(tip) = hover {
        response = response.on_hover_text(tip);
    }
    (response, checkbox_clicked)
}

fn arrow_action_button(ui: &mut Ui, glyph: &str, enabled: bool, tooltip: &str) -> bool {
    let size = vec2(32.0, 32.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hot = enabled && (response.hovered() || response.has_focus());
    let (fill, border, ink) = if enabled {
        if hot {
            (theme::ACCENT_HOVER, theme::TEXT, theme::ACCENT_INK)
        } else {
            (theme::ACCENT, theme::ACCENT, theme::ACCENT_INK)
        }
    } else {
        (Color32::TRANSPARENT, theme::LINE_STRONG, theme::FAINT)
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(7),
        fill,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        glyph,
        theme::semibold(15.0),
        ink,
    );
    let response = if enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    };
    response.on_hover_text(tooltip).clicked() && enabled
}

/// Renders one row in the bottom Queue card of the two-pane browser.
/// Returns `(dismiss, open_folder)`.
fn queue_session_row(ui: &mut Ui, session: &mut super::Session) -> (bool, Option<PathBuf>) {
    let running = session.proc.running();
    let status = session.proc.status();
    let state = session.proc.display_state(running, &status);
    let failed = status.error.is_some()
        || (!running && !session.proc.stopped && state.starts_with("Stopped ("));
    let transfer = status.transfer.as_ref();
    let pull = transfer.is_some_and(|t| t.pull);
    let arrow = if pull { "←" } else { "→" };
    let arrow_color = if running {
        theme::ACCENT
    } else if failed {
        theme::RED
    } else {
        theme::FAINT
    };

    let mut dismiss = false;
    let mut show_folder = None;

    egui::Frame::new()
        .inner_margin(Margin::symmetric(14, 7))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.x = 10.0;
                ui.label(
                    RichText::new(arrow)
                        .font(theme::semibold(13.0))
                        .color(arrow_color),
                );

                // Right-side action button & progress text.
                let right_text = if running {
                    transfer
                        .map(|t| {
                            if !t.progress.is_empty() {
                                t.progress.clone()
                            } else if let Some(p) = t.percent {
                                format!("{p}%")
                            } else {
                                "Working…".into()
                            }
                        })
                        .unwrap_or_else(|| "Working…".into())
                } else if failed {
                    "Failed".into()
                } else if session.proc.stopped {
                    "Stopped".into()
                } else {
                    "Done".into()
                };

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if running {
                        if ui
                            .add(Button::new("Stop").kind(Kind::Ghost).height(24.0))
                            .clicked()
                        {
                            session.proc.stop();
                        }
                    } else {
                        if ui
                            .add(Button::icon_only(Icon::Close, "Dismiss").height(24.0))
                            .clicked()
                        {
                            dismiss = true;
                        }
                        if pull
                            && !failed
                            && let Some(dest) = transfer.map(|t| t.destination.as_str())
                            && !dest.is_empty()
                            && dest != "received-files folder"
                            && ui
                                .add(Button::new("Show").kind(Kind::Ghost).height(24.0))
                                .clicked()
                        {
                            show_folder = Some(PathBuf::from(dest));
                        }
                    }

                    let right_color = if failed {
                        theme::RED
                    } else if running {
                        theme::MUTED
                    } else {
                        theme::FAINT
                    };
                    ui.label(RichText::new(right_text).small().color(right_color));

                    // Main title + optional inline progress bar.
                    ui.with_layout(Layout::top_down(Align::LEFT), |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        let title = queue_row_title(transfer, &session.device, running, failed);
                        let title_color = if running { theme::TEXT } else { theme::MUTED };
                        ui.add(
                            egui::Label::new(
                                RichText::new(title)
                                    .font(theme::regular(12.5))
                                    .color(title_color),
                            )
                            .truncate(),
                        );
                        if running {
                            let pct = transfer.and_then(|t| t.percent).unwrap_or(0);
                            paint_progress_bar(ui, pct, theme::ACCENT);
                        }
                    });
                });
            });
        });

    (dismiss, show_folder)
}

fn queue_row_title(
    transfer: Option<&TransferStatus>,
    device: &str,
    running: bool,
    failed: bool,
) -> String {
    let Some(t) = transfer else {
        return format!("Transfer with {device}");
    };
    let count = t.item_total.unwrap_or(t.items.len().max(1));
    let what = if count > 1 {
        format!("{count} items")
    } else if !t.file.is_empty() {
        t.file.clone()
    } else {
        "1 item".into()
    };
    let base = if t.pull {
        format!("{what} from {device}")
    } else if t.destination.is_empty() || t.destination == "received-files folder" {
        format!("{what} to {device}")
    } else {
        format!("{what} to {device}:{}", t.destination)
    };
    if running || failed {
        base
    } else {
        format!("{base} · done")
    }
}

pub(super) fn paint_progress_bar(ui: &mut Ui, percent: u8, color: Color32) {
    let width = ui.available_width().max(40.0);
    let (rect, _) = ui.allocate_exact_size(vec2(width, 4.0), Sense::hover());
    let radius = CornerRadius::same(2);
    ui.painter().rect_filled(rect, radius, theme::LINE);
    let frac = (percent.min(100) as f32) / 100.0;
    if frac > 0.0 {
        let filled = Rect::from_min_size(rect.min, vec2(rect.width() * frac, rect.height()));
        ui.painter().rect_filled(filled, radius, color);
    }
}

/// Reusable speed-limit selector button for both the two-pane browser and the
/// File transfers card. Defaults to `Unlimited` (`None`).
pub(super) fn speed_limit_button(ui: &mut Ui, limit_mbps: &mut Option<f64>, draft: &mut String) {
    let (label, kind) = match *limit_mbps {
        None => ("Speed: Unlimited".to_owned(), Kind::Ghost),
        Some(mbps) => (
            format!("Limit: {} MB/s", format_speed_limit_arg(mbps)),
            Kind::Outline,
        ),
    };
    let response = ui
        .add(Button::new(&label).kind(kind).height(24.0))
        .on_hover_text(
            "Optional file-transfer speed limit. Unlimited runs at the fastest available speed.",
        );
    egui::Popup::menu(&response).show(|ui| {
        ui.set_min_width(170.0);
        if ui
            .selectable_label(limit_mbps.is_none(), "Unlimited (default)")
            .clicked()
        {
            *limit_mbps = None;
            draft.clear();
            ui.close();
        }
        ui.separator();
        for &preset in SPEED_PRESETS_MBPS {
            let active = limit_mbps.is_some_and(|v| (v - preset).abs() < 1e-6);
            let text = format!("{} MB/s", format_speed_limit_arg(preset));
            if ui.selectable_label(active, text).clicked() {
                *limit_mbps = Some(preset);
                draft.clear();
                ui.close();
            }
        }
        ui.separator();
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(draft)
                    .hint_text("MB/s")
                    .desired_width(72.0),
            );
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui.button("Set").clicked() || enter)
                && let Ok(val) = draft.trim().parse::<f64>()
                && val.is_finite()
            {
                if val <= 0.0 {
                    *limit_mbps = None;
                } else {
                    *limit_mbps = Some(val);
                }
                draft.clear();
                ui.close();
            }
        });
    });
}

fn collect_remote_overlays(
    sessions: &mut [super::Session],
    device: &str,
    remote_dir: Option<&str>,
) -> Vec<(String, RemoteOverlay)> {
    let Some(remote_dir) = remote_dir else {
        return Vec::new();
    };
    let norm_remote = normalize_path(remote_dir);
    let mut out: Vec<(String, RemoteOverlay)> = Vec::new();
    for session in sessions {
        if !session.is_transfer() || session.device != device {
            continue;
        }
        let running = session.proc.running();
        let st = session.proc.status();
        let state_str = session.proc.display_state(running, &st);
        let failed = st.error.is_some()
            || (!running && !session.proc.stopped && state_str.starts_with("Stopped ("));
        let succeeded = !running && !session.proc.stopped && !failed;
        let Some(t) = st.transfer.as_ref() else {
            continue;
        };
        if t.pull || normalize_path(&t.destination) != norm_remote {
            continue;
        }
        for item in &t.items {
            let state = if t.skipped_items.iter().any(|s| same_item(s, item)) {
                RemoteOverlay::Skipped
            } else if t.completed_items.iter().any(|s| same_item(s, item)) || succeeded {
                RemoteOverlay::Verified
            } else if running && same_item(&t.file, item) {
                RemoteOverlay::Active(t.percent.unwrap_or(0))
            } else if running {
                RemoteOverlay::Queued
            } else {
                continue;
            };
            if let Some(existing) = out.iter_mut().find(|(n, _)| same_item(n, item)) {
                existing.1 = state;
            } else {
                out.push((item.clone(), state));
            }
        }
    }
    out
}

fn find_overlay(
    overlays: &[(String, RemoteOverlay)],
    name: &str,
    is_dir: bool,
) -> Option<RemoteOverlay> {
    overlays
        .iter()
        .find(|(item, _)| {
            let clean = item.trim_end_matches('/');
            clean == name && (item.ends_with('/') == is_dir || !is_dir)
        })
        .map(|(_, o)| o.clone())
}

fn same_item(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

fn normalize_path(path: &str) -> String {
    path.trim().trim_end_matches(['/', '\\']).replace('\\', "/")
}

/// Joins a child `name` onto `dir` using the path separator of `dir`.
pub(super) fn join_remote(dir: &str, name: &str) -> String {
    let sep = if dir.contains('\\') { '\\' } else { '/' };
    let base = dir.trim_end_matches(['/', '\\']);
    if base.is_empty() {
        format!("{sep}{name}")
    } else {
        format!("{base}{sep}{name}")
    }
}

/// Splits a Unix or Windows path into clickable `(display_label, full_path)` segments.
pub(super) fn split_breadcrumbs(path: &str) -> Vec<(String, String)> {
    if path.is_empty() {
        return Vec::new();
    }
    let is_windows = path.contains('\\') || path.as_bytes().get(1) == Some(&b':');
    let sep = if is_windows { '\\' } else { '/' };
    let mut result = Vec::new();
    let mut acc = String::new();

    if !is_windows && path.starts_with('/') {
        acc.push('/');
        result.push(("/".to_owned(), "/".to_owned()));
    }

    for part in path.split(['/', '\\']).filter(|p| !p.is_empty()) {
        if is_windows && acc.is_empty() && part.ends_with(':') {
            acc = format!("{part}\\");
            result.push((part.to_owned(), acc.clone()));
            continue;
        }
        if !acc.is_empty() && !acc.ends_with(['/', '\\']) {
            acc.push(sep);
        }
        acc.push_str(part);
        result.push((part.to_owned(), acc.clone()));
    }
    result
}

/// Builds a map of item name → match status for `pane` compared against `other`.
fn pane_match_map(
    pane: &PaneState,
    other: &PaneState,
) -> std::collections::HashMap<String, CrossPaneMatch> {
    use std::collections::HashMap;
    let mut map = HashMap::new();
    let other_dirs: BTreeSet<&str> = other
        .list
        .as_ref()
        .map(|l| l.folders.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let other_files: HashMap<&str, u64> = other
        .files
        .iter()
        .map(|f| (f.name.as_str(), f.bytes))
        .collect();
    if let Some(list) = &pane.list {
        for dir in &list.folders {
            if other_dirs.contains(dir.as_str()) {
                map.insert(dir.clone(), CrossPaneMatch::BothDirs);
            }
        }
    }
    for file in &pane.files {
        if let Some(&other_bytes) = other_files.get(file.name.as_str()) {
            let status = if other_bytes == file.bytes {
                CrossPaneMatch::SameSize
            } else {
                CrossPaneMatch::DifferentSize(other_bytes)
            };
            map.insert(file.name.clone(), status);
        }
    }
    map
}

/// Compares the entries in `local` and `remote` folders to compute how many
/// items match, differ in size, or exist only on one side, plus an overall
/// match percentage (`0..=100`).
fn compare_panes(local: &PaneState, remote: &PaneState) -> FolderComparison {
    let local_map = pane_match_map(local, remote);
    let mut matched = 0usize;
    let mut diff_size = 0usize;
    let mut only_local = 0usize;
    for entry in local.entries() {
        match local_map.get(&entry.name) {
            Some(CrossPaneMatch::SameSize | CrossPaneMatch::BothDirs) => matched += 1,
            Some(CrossPaneMatch::DifferentSize(_)) => diff_size += 1,
            None => only_local += 1,
        }
    }
    let remote_map = pane_match_map(remote, local);
    let only_remote = remote
        .entries()
        .iter()
        .filter(|e| !remote_map.contains_key(&e.name))
        .count();
    let total = matched + diff_size + only_local + only_remote;
    let percent = (matched * 100)
        .checked_div(total)
        .map_or(100, |p| p.min(100) as u8);
    FolderComparison {
        matched,
        diff_size,
        only_local,
        only_remote,
        percent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breadcrumbs_split_unix_and_windows_paths() {
        assert_eq!(
            split_breadcrumbs("/home/wong/Videos/renders"),
            vec![
                ("/".into(), "/".into()),
                ("home".into(), "/home".into()),
                ("wong".into(), "/home/wong".into()),
                ("Videos".into(), "/home/wong/Videos".into()),
                ("renders".into(), "/home/wong/Videos/renders".into()),
            ]
        );
        assert_eq!(
            split_breadcrumbs(r"D:\Received\renders"),
            vec![
                ("D:".into(), r"D:\".into()),
                ("Received".into(), r"D:\Received".into()),
                ("renders".into(), r"D:\Received\renders".into()),
            ]
        );
    }

    #[test]
    fn join_remote_preserves_host_separator() {
        assert_eq!(
            join_remote("/home/me/Videos", "renders"),
            "/home/me/Videos/renders"
        );
        assert_eq!(
            join_remote(r"D:\Received", "renders"),
            r"D:\Received\renders"
        );
        assert_eq!(join_remote(r"D:\", "Received"), r"D:\Received");
    }

    #[test]
    fn pane_and_speed_limit_render_overlays_and_unlimited_default() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut pane = PaneState {
            list: Some(FolderList {
                path: r"D:\Received\renders".into(),
                parent: Some(r"D:\Received".into()),
                folders: vec!["thumbs".into()],
                places: vec![r"D:\Received".into()],
            }),
            files: vec![
                RemoteFile {
                    name: "intro.mp4".into(),
                    bytes: 1_200_000_000,
                },
                RemoteFile {
                    name: "scene-02.mov".into(),
                    bytes: 800_000_000,
                },
            ],
            ..Default::default()
        };
        let overlays = vec![
            ("intro.mp4".into(), RemoteOverlay::Verified),
            ("scene-02.mov".into(), RemoteOverlay::Active(44)),
            ("scene-03.mov".into(), RemoteOverlay::Queued),
        ];
        let mut limit = None;
        let mut draft = String::new();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(480.0, 420.0))),
                ..Default::default()
            },
            |ui| {
                speed_limit_button(ui, &mut limit, &mut draft);
                show_pane(
                    ui,
                    "test_remote",
                    "room-pc",
                    "remote",
                    &mut pane,
                    false,
                    &overlays,
                    &std::collections::HashMap::new(),
                    false,
                    "desk",
                    "Get",
                    "←",
                    false,
                    None,
                    340.0,
                );
            },
        );
        output.textures_delta.clear();
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|t| t == "Speed: Unlimited"),
            "texts: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "room-pc"), "texts: {texts:?}");
        assert!(texts.iter().any(|t| t == "intro.mp4"), "texts: {texts:?}");
        assert!(texts.iter().any(|t| t == "44%"), "texts: {texts:?}");
        assert!(
            texts.iter().any(|t| t == "scene-03.mov"),
            "texts: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "queued"), "texts: {texts:?}");
    }

    #[test]
    fn two_pane_row_stacks_pane_contents_vertically_without_overlap() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut left = PaneState {
            list: Some(FolderList {
                path: r"C:\Users\wong".into(),
                parent: Some(r"C:\Users".into()),
                folders: vec!["Documents".into()],
                places: vec![r"C:\Users\wong".into()],
            }),
            files: vec![RemoteFile {
                name: "notes.txt".into(),
                bytes: 4096,
            }],
            ..Default::default()
        };
        let mut right = PaneState {
            list: Some(FolderList {
                path: "/home/wong".into(),
                parent: Some("/home".into()),
                folders: vec!["Videos".into()],
                places: vec!["/home/wong".into()],
            }),
            files: vec![RemoteFile {
                name: "clip.mp4".into(),
                bytes: 1_048_576,
            }],
            ..Default::default()
        };
        let pane_w = 400.0;
        let pane_h = 360.0;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(900.0, 420.0))),
                ..Default::default()
            },
            |ui| {
                ui.allocate_ui_with_layout(
                    vec2(844.0, pane_h),
                    Layout::left_to_right(Align::TOP),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.allocate_ui_with_layout(
                            vec2(pane_w, pane_h),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                ui.set_max_width(pane_w);
                                show_pane(
                                    ui,
                                    "l",
                                    "room-pc",
                                    "this computer",
                                    &mut left,
                                    false,
                                    &[],
                                    &std::collections::HashMap::new(),
                                    false,
                                    "desk",
                                    "Send",
                                    "→",
                                    false,
                                    None,
                                    pane_h,
                                );
                            },
                        );
                        ui.allocate_ui_with_layout(
                            vec2(MID_COL_WIDTH, pane_h),
                            Layout::top_down(Align::Center),
                            |ui| {
                                arrow_action_button(ui, "→", false, "send");
                            },
                        );
                        ui.allocate_ui_with_layout(
                            vec2(pane_w, pane_h),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                ui.set_max_width(pane_w);
                                show_pane(
                                    ui,
                                    "r",
                                    "desk",
                                    "remote",
                                    &mut right,
                                    false,
                                    &[],
                                    &std::collections::HashMap::new(),
                                    false,
                                    "room-pc",
                                    "Get",
                                    "←",
                                    false,
                                    None,
                                    pane_h,
                                );
                            },
                        );
                    },
                );
            },
        );
        output.textures_delta.clear();
        let pos_of = |needle: &str| {
            output
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.job.text == needle => Some(t.pos),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing text {needle:?}"))
        };
        let header_l = pos_of("room-pc");
        let file_l = pos_of("notes.txt");
        let header_r = pos_of("desk");
        let file_r = pos_of("clip.mp4");
        // Files must be strictly below headers (vertical layout, not overlapping).
        assert!(
            file_l.y > header_l.y + 40.0,
            "left file overlapped header: header={header_l:?}, file={file_l:?}"
        );
        assert!(
            file_r.y > header_r.y + 40.0,
            "right file overlapped header: header={header_r:?}, file={file_r:?}"
        );
        // Right pane must sit to the right of left pane and stay inside the 900px viewport.
        assert!(
            header_r.x > pane_w && file_r.x < 900.0,
            "right pane misaligned: header_r={header_r:?}, file_r={file_r:?}"
        );
    }

    #[test]
    fn compare_panes_reports_match_percentage_and_file_differences() {
        let local = PaneState {
            list: Some(FolderList {
                path: "/home/wong/renders".into(),
                parent: Some("/home/wong".into()),
                folders: vec!["thumbs".into()],
                places: vec![],
            }),
            files: vec![
                RemoteFile {
                    name: "intro.mp4".into(),
                    bytes: 1000,
                },
                RemoteFile {
                    name: "scene.mov".into(),
                    bytes: 2000,
                },
                RemoteFile {
                    name: "draft.mov".into(),
                    bytes: 3000,
                },
            ],
            ..Default::default()
        };
        let remote = PaneState {
            list: Some(FolderList {
                path: r"D:\Received\renders".into(),
                parent: Some(r"D:\Received".into()),
                folders: vec!["thumbs".into()],
                places: vec![],
            }),
            files: vec![
                RemoteFile {
                    name: "intro.mp4".into(),
                    bytes: 1000,
                },
                RemoteFile {
                    name: "scene.mov".into(),
                    bytes: 1500,
                },
            ],
            ..Default::default()
        };
        let cmp = compare_panes(&local, &remote);
        // 4 union items: thumbs (match), intro.mp4 (match), scene.mov (diff size), draft.mov (only local)
        assert_eq!(cmp.matched, 2);
        assert_eq!(cmp.diff_size, 1);
        assert_eq!(cmp.only_local, 1);
        assert_eq!(cmp.only_remote, 0);
        assert_eq!(cmp.percent, 50);

        let map = pane_match_map(&local, &remote);
        assert_eq!(map.get("thumbs"), Some(&CrossPaneMatch::BothDirs));
        assert_eq!(map.get("intro.mp4"), Some(&CrossPaneMatch::SameSize));
        assert_eq!(
            map.get("scene.mov"),
            Some(&CrossPaneMatch::DifferentSize(1500))
        );
        assert_eq!(map.get("draft.mov"), None);
    }
}
