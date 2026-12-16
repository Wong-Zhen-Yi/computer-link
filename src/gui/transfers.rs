//! The Transfers tab inside the Screen card.
//!
//! Defaults to the selection-first LocalSend-style send flow (Selection card,
//! drop-to-select with overlay, single target device row with inline progress),
//! while keeping the classic detailed drop-zone view available in Settings.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::time::Duration;
use std::time::Instant;

use anyhow::{Context, Result};
use eframe::egui::{
    self, Align, Align2, CornerRadius, Layout, Margin, Rect, RichText, Shape, Stroke, StrokeKind,
    Ui, Vec2, pos2, vec2,
};

use super::task::{BgTask, PollState};
use super::widgets::{self, Button, Icon, Kind};
use super::{Gui, Pick, open_in_file_manager, theme, view};
use crate::lan::Route;

/// Which Transfers tab layout the user prefers (configurable in Settings).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum TransfersLayout {
    /// LocalSend-style: pick, drop, or paste items first, review them, then
    /// confirm Send on the selected target device row.
    #[default]
    SelectionFirst,
    /// Classic detailed view: quick-send toolbar, full drop-zone card, and
    /// activity/destination cards.
    Detailed,
}

impl TransfersLayout {
    pub(super) fn as_stored(self) -> &'static str {
        match self {
            Self::SelectionFirst => "selection-first",
            Self::Detailed => "detailed",
        }
    }

    pub(super) fn from_stored(value: &str) -> Self {
        match value.trim() {
            "detailed" => Self::Detailed,
            _ => Self::SelectionFirst,
        }
    }
}

/// How often the Transfers tab re-checks the OS clipboard in the background so
/// the Paste button appears when files or text are copied.
#[cfg(not(test))]
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(1500);

/// One file or folder staged in the Transfers tab selection.
#[derive(Clone, Debug)]
pub(super) struct SelectedItem {
    pub(super) path: PathBuf,
    pub(super) name: String,
    pub(super) is_dir: bool,
    pub(super) size: Option<u64>,
    pub(super) temp_file: bool,
}

/// Whether the OS clipboard currently holds something pasteable into the selection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum ClipboardKind {
    #[default]
    None,
    Files(usize),
    Text,
}

enum ClipboardPayload {
    Empty,
    Files(Vec<PathBuf>),
    Text(String),
}

/// Staged selection state for the Transfers tab.
#[derive(Default)]
pub(super) struct TransferSelection {
    pub(super) items: Vec<SelectedItem>,
    pub(super) editing: bool,
    pub(super) clipboard: ClipboardKind,
    clipboard_probe: BgTask<ClipboardKind>,
    last_clipboard_probe: Option<Instant>,
    paste_job: BgTask<Result<ClipboardPayload>>,
    size_jobs: HashMap<PathBuf, BgTask<u64>>,
    next_text_id: u64,
}

impl TransferSelection {
    pub(super) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(super) fn add_paths(
        &mut self,
        paths: Vec<PathBuf>,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
    ) {
        for path in paths {
            if self.items.iter().any(|item| item.path == path) {
                continue;
            }
            let (is_dir, size) = match std::fs::metadata(&path) {
                Ok(meta) if meta.is_dir() => (true, None),
                Ok(meta) => (false, Some(meta.len())),
                Err(_) => (false, Some(0)),
            };
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| path.display().to_string());
            if is_dir && !self.size_jobs.contains_key(&path) {
                let dir = path.clone();
                let job = BgTask::spawn(rt, ctx, async move {
                    tokio::task::spawn_blocking(move || dir_size(&dir))
                        .await
                        .unwrap_or(0)
                });
                self.size_jobs.insert(path.clone(), job);
            }
            self.items.push(SelectedItem {
                path,
                name,
                is_dir,
                size,
                temp_file: false,
            });
        }
    }

    /// Writes pasted plain text into a small temporary `.txt` file and stages
    /// it in the selection so it travels through the normal file-send path.
    pub(super) fn add_text(&mut self, text: &str) -> Result<PathBuf> {
        self.next_text_id += 1;
        let dir = std::env::temp_dir().join("computer-link-send");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("create temp folder {}", dir.display()))?;
        let name = format!("pasted-text-{}.txt", self.next_text_id);
        let path = dir.join(format!("{}-{name}", std::process::id()));
        std::fs::write(&path, text.as_bytes())
            .with_context(|| format!("write pasted text to {}", path.display()))?;
        self.items.push(SelectedItem {
            path: path.clone(),
            name,
            is_dir: false,
            size: Some(text.len() as u64),
            temp_file: true,
        });
        Ok(path)
    }

    pub(super) fn remove_at(&mut self, index: usize) {
        if index < self.items.len() {
            let removed = self.items.remove(index);
            self.size_jobs.remove(&removed.path);
            if removed.temp_file {
                let _ = std::fs::remove_file(&removed.path);
            }
            if self.items.is_empty() {
                self.editing = false;
            }
        }
    }

    /// Clears the selection and removes any unsent temporary pasted-text files.
    pub(super) fn clear(&mut self) {
        for item in self.items.drain(..) {
            if item.temp_file {
                let _ = std::fs::remove_file(&item.path);
            }
        }
        self.size_jobs.clear();
        self.editing = false;
    }

    /// Clears the selection after handing paths off to a running `cl send`
    /// subprocess, leaving any temporary pasted-text files on disk for it to read.
    pub(super) fn clear_after_send(&mut self) {
        self.items.clear();
        self.size_jobs.clear();
        self.editing = false;
    }

    fn total_size(&self) -> (u64, bool) {
        let mut total = 0u64;
        let mut pending = false;
        for item in &self.items {
            match item.size {
                Some(bytes) => total = total.saturating_add(bytes),
                None => pending = true,
            }
        }
        (total, pending)
    }

    fn size_label(&self) -> String {
        let (bytes, pending) = self.total_size();
        if pending && bytes == 0 {
            "Calculating…".to_owned()
        } else if pending {
            format!("{}…", crate::transfer::size(bytes))
        } else {
            crate::transfer::size(bytes)
        }
    }

    fn poll_background(
        &mut self,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        notice: &mut Option<String>,
    ) {
        // Poll folder size calculations.
        let mut finished_dirs = Vec::new();
        for (path, job) in &mut self.size_jobs {
            match job.poll_state() {
                PollState::Ready(bytes) => {
                    if let Some(item) = self.items.iter_mut().find(|i| &i.path == path) {
                        item.size = Some(bytes);
                    }
                    finished_dirs.push(path.clone());
                }
                PollState::Closed => finished_dirs.push(path.clone()),
                PollState::Pending => {}
            }
        }
        for path in finished_dirs {
            self.size_jobs.remove(&path);
        }

        // Poll any in-flight Paste read.
        match self.paste_job.poll_state() {
            PollState::Ready(Ok(ClipboardPayload::Files(paths))) => {
                self.add_paths(paths, rt, ctx);
            }
            PollState::Ready(Ok(ClipboardPayload::Text(text))) => {
                if let Err(e) = self.add_text(&text) {
                    *notice = Some(format!("Couldn't paste text: {e:#}"));
                }
            }
            PollState::Ready(Ok(ClipboardPayload::Empty)) => {
                self.clipboard = ClipboardKind::None;
            }
            PollState::Ready(Err(e)) => {
                *notice = Some(format!("Couldn't read clipboard: {e:#}"));
            }
            PollState::Pending | PollState::Closed => {}
        }

        // Poll clipboard availability probe so the Paste button stays accurate
        // without blocking UI frames. Skipped in unit tests so tests don't touch
        // the host desktop clipboard.
        if let PollState::Ready(kind) = self.clipboard_probe.poll_state() {
            self.clipboard = kind;
            self.last_clipboard_probe = Some(Instant::now());
        }
        #[cfg(not(test))]
        {
            let due = self
                .last_clipboard_probe
                .is_none_or(|t| t.elapsed() >= CLIPBOARD_POLL_INTERVAL);
            if due && !self.clipboard_probe.is_running() {
                self.last_clipboard_probe = Some(Instant::now());
                self.clipboard_probe = BgTask::spawn(rt, ctx, async move {
                    tokio::task::spawn_blocking(probe_clipboard_sync)
                        .await
                        .unwrap_or(ClipboardKind::None)
                });
            }
        }
    }

    fn request_paste(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context) {
        if self.paste_job.is_running() {
            return;
        }
        self.paste_job = BgTask::spawn(rt, ctx, async move {
            tokio::task::spawn_blocking(read_clipboard_sync)
                .await
                .unwrap_or(Ok(ClipboardPayload::Empty))
        });
    }
}

fn dir_size(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

#[cfg(not(test))]
fn probe_clipboard_sync() -> ClipboardKind {
    let Ok(mut cb) = arboard::Clipboard::new() else {
        return ClipboardKind::None;
    };
    if let Ok(files) = cb.get().file_list()
        && !files.is_empty()
    {
        return ClipboardKind::Files(files.len());
    }
    if let Ok(text) = cb.get_text()
        && !text.trim().is_empty()
    {
        return ClipboardKind::Text;
    }
    ClipboardKind::None
}

fn read_clipboard_sync() -> Result<ClipboardPayload> {
    let mut cb = arboard::Clipboard::new().context("open system clipboard")?;
    if let Ok(files) = cb.get().file_list()
        && !files.is_empty()
    {
        return Ok(ClipboardPayload::Files(files));
    }
    if let Ok(text) = cb.get_text()
        && !text.trim().is_empty()
    {
        return Ok(ClipboardPayload::Text(text));
    }
    Ok(ClipboardPayload::Empty)
}

enum TransferAction {
    OpenTwoPane,
    PickFiles,
    PickFolder,
    PasteClipboard,
    RemoveItem(usize),
    ClearSelection,
    ToggleEdit,
    ConfirmSend,
    WakeTarget,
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
        let ctx = ui.ctx().clone();
        let detailed = self.transfers_layout == TransfersLayout::Detailed;
        if !detailed {
            self.transfer_selection
                .poll_background(self.rt.handle(), &ctx, &mut self.notice);

            // OS file drops on the selection-first Transfers tab add paths to the
            // selection and stay here; they do not start a transfer until confirmed.
            let dropped: Vec<PathBuf> = ctx
                .input(|i| i.raw.dropped_files.clone())
                .into_iter()
                .map(|f| f.path().to_path_buf())
                .collect();
            if !dropped.is_empty() {
                self.transfer_selection
                    .add_paths(dropped, self.rt.handle(), &ctx);
            }
        }

        let target = self.selection.device.clone();
        let local = self.is_local_topology_target(&target) && !target.is_empty();
        let reachable = available && !target.is_empty() && !local;
        let target_device = if target.is_empty() {
            None
        } else {
            self.tailnet
                .lock()
                .unwrap()
                .devices
                .iter()
                .find(|d| d.node.host_name.eq_ignore_ascii_case(&target))
                .cloned()
        };
        let wakeable = !reachable
            && !local
            && !target.is_empty()
            && self.can_wake(&target, target_device.as_ref());
        let picking = self.picking.is_some();
        let os_hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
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

        // Compact top bar: two-pane browser, (quick-send in Detailed mode), speed limit, active badge.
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
                            "Open the two-pane file browser to browse, get, or sync folders",
                        )
                        .on_disabled_hover_text(&disabled_reason)
                        .clicked()
                    {
                        action = Some(TransferAction::OpenTwoPane);
                    }
                    if detailed {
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
                            action = Some(TransferAction::PickFiles);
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
                            action = Some(TransferAction::PickFolder);
                        }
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

        if detailed {
            let body_height = ui.available_height();
            egui::ScrollArea::vertical()
                .id_salt("file_transfers")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if active == 0 {
                        egui::Frame::new()
                            .inner_margin(Margin::same(14))
                            .show(ui, |ui| {
                                let cards_reserve = if ui.available_width() >= 500.0 {
                                    134.0
                                } else {
                                    256.0
                                };
                                let drop_min_h =
                                    (body_height - cards_reserve - 40.0).clamp(168.0, 280.0);

                                if let Some(a) = detailed_drop_zone_card(
                                    ui,
                                    drop_min_h,
                                    me,
                                    &target,
                                    reachable,
                                    local,
                                    wakeable,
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
        } else {
            // Partition transfer sessions: outgoing sends to the currently selected
            // target render inline on that target row; other transfers stay in the
            // activity list below it.
            let mut target_session_indices = Vec::new();
            let mut other_session_indices = Vec::new();
            for (i, session) in self.sessions.iter().enumerate() {
                if !session.is_transfer() {
                    continue;
                }
                let status = session.proc.status();
                let pull = status.transfer.as_ref().is_some_and(|t| t.pull);
                let remote = status
                    .transfer
                    .as_ref()
                    .map(|t| t.remote.as_str())
                    .filter(|r| !r.is_empty())
                    .unwrap_or(session.device.as_str());
                if !pull && !target.is_empty() && remote.eq_ignore_ascii_case(&target) {
                    target_session_indices.push(i);
                } else {
                    other_session_indices.push(i);
                }
            }

            egui::ScrollArea::vertical()
                .id_salt("file_transfers")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Frame::new()
                        .inner_margin(Margin::same(14))
                        .show(ui, |ui| {
                            // 1. Selection card (empty outline buttons or staged summary + strip).
                            if let Some(a) = selection_card(ui, &self.transfer_selection, picking) {
                                action = Some(a);
                            }

                            ui.add_space(10.0);

                            // 2. Drop zone (adds dropped paths to the selection).
                            drop_zone_strip(ui, os_hovering, !self.transfer_selection.is_empty());

                            ui.add_space(14.0);

                            // 3. Single target device row (sidebar's selected computer) + inline progress.
                            ui.label(
                                RichText::new("Send to")
                                    .font(theme::semibold(12.5))
                                    .color(theme::MUTED),
                            );
                            ui.add_space(6.0);
                            let (target_action, target_dismiss) = target_device_card(
                                ui,
                                me,
                                &target,
                                reachable,
                                local,
                                wakeable,
                                &disabled_reason,
                                send_dest.as_deref(),
                                route_name,
                                self.transfer_selection.items.len(),
                                &mut self.sessions,
                                &target_session_indices,
                            );
                            if let Some(a) = target_action {
                                action = Some(a);
                            }
                            if target_dismiss.is_some() {
                                dismiss_session = target_dismiss;
                            }

                            // Same-network, no-overwrite, and resume hint under the target row.
                            ui.add_space(6.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "Direct LAN first (Tailscale fallback) · Existing files \
                                         are never overwritten (numbered copies) · Stop and resume \
                                         supported.",
                                    )
                                    .font(theme::regular(11.5))
                                    .color(theme::MUTED),
                                )
                                .wrap(),
                            );

                            // 4. Other active transfers (other devices, pulls, incoming host transfers).
                            if !other_session_indices.is_empty() || !host_transfers.is_empty() {
                                ui.add_space(12.0);
                                ui.label(
                                    RichText::new("Activity")
                                        .font(theme::semibold(12.5))
                                        .color(theme::MUTED),
                                );
                                ui.add_space(6.0);
                                egui::Frame::new()
                                    .fill(theme::PANEL)
                                    .stroke(Stroke::new(1.0, theme::LINE))
                                    .corner_radius(CornerRadius::same(8))
                                    .show(ui, |ui| {
                                        let mut drawn = 0;
                                        for &idx in &other_session_indices {
                                            if drawn > 0 {
                                                widgets::rule(ui);
                                            }
                                            drawn += 1;
                                            if view::transfer_session_row(
                                                ui,
                                                &mut self.sessions[idx],
                                                me,
                                            ) {
                                                dismiss_session = Some(idx);
                                            }
                                        }
                                        for transfer in host_transfers {
                                            if drawn > 0 {
                                                widgets::rule(ui);
                                            }
                                            drawn += 1;
                                            view::host_transfer_row(ui, transfer, me);
                                        }
                                    });
                            }

                            ui.add_space(12.0);

                            // 5. Destination card and Received-folder card.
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
                });

            if os_hovering {
                paint_drop_to_select_overlay(&ctx);
            }
        }

        match action {
            Some(TransferAction::OpenTwoPane) => self.open_two_pane(&ctx, target),
            Some(TransferAction::PickFiles) => self.pick(&ctx, Pick::SendFiles),
            Some(TransferAction::PickFolder) => self.pick(&ctx, Pick::SendFolder),
            Some(TransferAction::PasteClipboard) => {
                self.transfer_selection
                    .request_paste(self.rt.handle(), &ctx);
            }
            Some(TransferAction::RemoveItem(index)) => {
                self.transfer_selection.remove_at(index);
            }
            Some(TransferAction::ClearSelection) => {
                self.transfer_selection.clear();
            }
            Some(TransferAction::ToggleEdit) => {
                self.transfer_selection.editing = !self.transfer_selection.editing;
            }
            Some(TransferAction::ConfirmSend) => {
                if reachable && !self.transfer_selection.is_empty() {
                    let paths: Vec<PathBuf> = self
                        .transfer_selection
                        .items
                        .iter()
                        .map(|item| item.path.clone())
                        .collect();
                    let dest = self.send_folders.get(&target).cloned();
                    if self.send_paths(&ctx, target.clone(), target, paths, dest) {
                        self.transfer_selection.clear_after_send();
                    }
                }
            }
            Some(TransferAction::WakeTarget) => {
                if !target.is_empty() {
                    self.wake_device(target, target_device.as_ref());
                }
            }
            Some(TransferAction::OpenReceived(path)) => {
                if let Err(e) = open_in_file_manager(&path) {
                    self.notice = Some(format!("{e:#}"));
                }
            }
            Some(TransferAction::PickReceived) => self.pick(&ctx, Pick::ReceivedFolder),
            Some(TransferAction::StartLocalHosting) => {
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                self.host_action(&ctx, crate::hosting::start());
            }
            None => {}
        }
        if let Some(i) = dismiss_session {
            self.sessions.remove(i);
        }
    }
}

fn selection_card(
    ui: &mut Ui,
    selection: &TransferSelection,
    picking: bool,
) -> Option<TransferAction> {
    let mut action = None;
    let width = ui.available_width();

    egui::Frame::new()
        .fill(theme::PANEL)
        .stroke(Stroke::new(1.0, theme::LINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_min_width((width - 28.0).max(0.0));

            if selection.is_empty() {
                ui.label(
                    RichText::new("Selection")
                        .font(theme::semibold(13.5))
                        .color(theme::TEXT),
                );
                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                    if ui
                        .add_enabled(
                            !picking,
                            Button::new("Send files…")
                                .icon(Icon::File)
                                .kind(Kind::Outline)
                                .height(30.0),
                        )
                        .on_hover_text("Choose one or more files to add to your selection")
                        .clicked()
                    {
                        action = Some(TransferAction::PickFiles);
                    }
                    if ui
                        .add_enabled(
                            !picking,
                            Button::new("Send folder…")
                                .icon(Icon::Folder)
                                .kind(Kind::Outline)
                                .height(30.0),
                        )
                        .on_hover_text("Choose a folder to add to your selection")
                        .clicked()
                    {
                        action = Some(TransferAction::PickFolder);
                    }
                    if selection.clipboard != ClipboardKind::None {
                        let paste_tip = match selection.clipboard {
                            ClipboardKind::Files(1) => "Add the copied file from your clipboard",
                            ClipboardKind::Files(_) => "Add copied files from your clipboard",
                            ClipboardKind::Text => {
                                "Add clipboard text as a small text file in your selection"
                            }
                            ClipboardKind::None => "",
                        };
                        if ui
                            .add_enabled(
                                !selection.paste_job.is_running(),
                                Button::new("Paste")
                                    .icon(Icon::File)
                                    .kind(Kind::Outline)
                                    .height(30.0),
                            )
                            .on_hover_text(paste_tip)
                            .clicked()
                        {
                            action = Some(TransferAction::PasteClipboard);
                        }
                    }
                });
            } else {
                let count = selection.items.len();
                let size_text = selection.size_label();

                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Selection")
                                .font(theme::semibold(13.5))
                                .color(theme::TEXT),
                        );
                        ui.add_space(2.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 12.0;
                            ui.label(
                                RichText::new(format!("Files: {count}"))
                                    .font(theme::mono(11.5))
                                    .color(theme::MUTED),
                            );
                            ui.label(
                                RichText::new(format!("Size: {size_text}"))
                                    .font(theme::mono(11.5))
                                    .color(theme::MUTED),
                            );
                        });
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if ui
                            .add(
                                Button::new("")
                                    .icon(Icon::Close)
                                    .kind(Kind::Ghost)
                                    .height(26.0),
                            )
                            .on_hover_text("Clear selection")
                            .clicked()
                        {
                            action = Some(TransferAction::ClearSelection);
                        }

                        let add_btn = ui
                            .add_enabled(
                                !picking,
                                Button::new("Add").kind(Kind::Outline).height(26.0),
                            )
                            .on_hover_text("Add more files, a folder, or clipboard contents");
                        egui::Popup::menu(&add_btn).show(|ui| {
                            ui.set_min_width(150.0);
                            if ui.button("Send files…").clicked() {
                                action = Some(TransferAction::PickFiles);
                                ui.close();
                            }
                            if ui.button("Send folder…").clicked() {
                                action = Some(TransferAction::PickFolder);
                                ui.close();
                            }
                            if selection.clipboard != ClipboardKind::None
                                && ui.button("Paste").clicked()
                            {
                                action = Some(TransferAction::PasteClipboard);
                                ui.close();
                            }
                        });

                        let edit_label = if selection.editing { "Done" } else { "Edit" };
                        let edit_kind = if selection.editing {
                            Kind::Normal
                        } else {
                            Kind::Ghost
                        };
                        if ui
                            .add(Button::new(edit_label).kind(edit_kind).height(26.0))
                            .on_hover_text("Remove individual items from the selection")
                            .clicked()
                        {
                            action = Some(TransferAction::ToggleEdit);
                        }
                    });
                });

                ui.add_space(10.0);

                // Horizontal strip of selected file/folder chips.
                egui::ScrollArea::horizontal()
                    .id_salt("transfer_selection_strip")
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            for (idx, item) in selection.items.iter().enumerate() {
                                if selection_item_chip(ui, item, selection.editing) {
                                    action = Some(TransferAction::RemoveItem(idx));
                                }
                            }
                        });
                    });
            }
        });

    action
}

fn selection_item_chip(ui: &mut Ui, item: &SelectedItem, editing: bool) -> bool {
    let mut remove = false;
    let icon = if item.is_dir {
        Icon::Folder
    } else {
        Icon::File
    };
    let icon_color = if item.is_dir {
        theme::ACCENT
    } else {
        theme::MUTED
    };
    let size_hint = item
        .size
        .map(crate::transfer::size)
        .unwrap_or_else(|| "Calculating…".to_owned());
    let hover = format!("{}\n{}", item.path.display(), size_hint);

    let frame = egui::Frame::new()
        .fill(theme::RAISED)
        .stroke(Stroke::new(1.0, theme::LINE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                widgets::icon(ui, icon, 14.0, icon_color);
                ui.add(
                    egui::Label::new(
                        RichText::new(&item.name)
                            .font(theme::regular(12.0))
                            .color(theme::TEXT),
                    )
                    .truncate(),
                );
                if editing
                    && ui
                        .add(
                            Button::new("")
                                .icon(Icon::Close)
                                .kind(Kind::Ghost)
                                .height(20.0),
                        )
                        .on_hover_text(format!("Remove {}", item.name))
                        .clicked()
                {
                    remove = true;
                }
            });
        });
    frame.response.on_hover_text(hover);
    remove
}

fn drop_zone_strip(ui: &mut Ui, os_hovering: bool, compact: bool) {
    let width = ui.available_width();
    let min_h: f32 = if compact { 48.0 } else { 68.0 };
    let border_color = if os_hovering {
        theme::ACCENT
    } else {
        theme::CONTROL_BORDER
    };
    let fill = if os_hovering {
        theme::ACCENT_SOFT
    } else {
        theme::PANEL
    };

    let response = egui::Frame::new()
        .fill(fill)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_min_width((width - 32.0).max(0.0));
            ui.set_min_height((min_h - 24.0).max(24.0));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                widgets::icon(
                    ui,
                    Icon::Update,
                    18.0,
                    if os_hovering {
                        theme::ACCENT
                    } else {
                        theme::MUTED
                    },
                );
                let text = if os_hovering {
                    "Place items to share."
                } else {
                    "Drop files or folders here to add to your selection"
                };
                ui.add(
                    egui::Label::new(RichText::new(text).font(theme::regular(12.5)).color(
                        if os_hovering {
                            theme::TEXT
                        } else {
                            theme::MUTED
                        },
                    ))
                    .wrap(),
                );
            });
        })
        .response;

    paint_dashed_rect(
        ui.painter(),
        response.rect.shrink(0.5),
        10.0,
        Stroke::new(if os_hovering { 1.8 } else { 1.1 }, border_color),
    );
}

fn paint_drop_to_select_overlay(ctx: &egui::Context) {
    let screen = ctx.content_rect();
    let layer_id = egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("transfers_drop_to_select_overlay"),
    );
    let painter = ctx.layer_painter(layer_id);
    painter.rect_filled(screen, CornerRadius::ZERO, theme::SCRIM);

    let card_w = 320.0_f32.min((screen.width() - 32.0).max(200.0));
    let card_h = 112.0;
    let card = Rect::from_center_size(screen.center(), vec2(card_w, card_h));
    painter.rect(
        card,
        CornerRadius::same(12),
        theme::PANEL,
        Stroke::new(2.0, theme::ACCENT),
        StrokeKind::Inside,
    );
    let icon_rect =
        Rect::from_center_size(pos2(card.center().x, card.top() + 34.0), Vec2::splat(28.0));
    widgets::paint_icon(&painter, icon_rect, Icon::Update, theme::ACCENT);
    widgets::text(
        &painter,
        pos2(card.center().x, card.top() + 76.0),
        Align2::CENTER_CENTER,
        "Place items to share.",
        theme::semibold(14.5),
        theme::TEXT,
        card_w - 28.0,
    );
}

#[allow(clippy::too_many_arguments)]
fn target_device_card(
    ui: &mut Ui,
    me: &str,
    target: &str,
    reachable: bool,
    local: bool,
    wakeable: bool,
    disabled_reason: &str,
    send_dest: Option<&str>,
    route_name: &str,
    selected_count: usize,
    sessions: &mut [super::Session],
    target_session_indices: &[usize],
) -> (Option<TransferAction>, Option<usize>) {
    let mut action = None;
    let mut dismiss = None;
    let width = ui.available_width();

    let device_name = if target.is_empty() {
        "No device selected"
    } else {
        target
    };
    let (state_label, state_color) = if reachable {
        ("Hosting", theme::GREEN)
    } else if local {
        ("This computer", theme::MUTED)
    } else if !target.is_empty() {
        ("Not hosting", theme::AMBER)
    } else {
        ("Offline", theme::MUTED)
    };

    egui::Frame::new()
        .fill(theme::PANEL)
        .stroke(Stroke::new(1.0, theme::LINE))
        .corner_radius(CornerRadius::same(10))
        .show(ui, |ui| {
            ui.set_min_width(width.max(0.0));

            egui::Frame::new()
                .inner_margin(Margin::symmetric(14, 12))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        widgets::tile(
                            ui,
                            Icon::Monitor,
                            34.0,
                            if reachable {
                                theme::ACCENT_SOFT
                            } else {
                                theme::RAISED
                            },
                            if reachable {
                                theme::ACCENT
                            } else {
                                theme::MUTED
                            },
                        );
                        ui.add_space(6.0);

                        let can_send = reachable && selected_count > 0;
                        let send_label = if selected_count > 1 {
                            format!("Send ({selected_count})")
                        } else {
                            "Send".to_owned()
                        };
                        let send_btn = Button::new(&send_label)
                            .icon(Icon::Upload)
                            .kind(Kind::Primary)
                            .height(28.0);
                        let send_w = send_btn.width(ui) + 12.0;
                        let info_w = (ui.available_width() - send_w).max(120.0);

                        ui.allocate_ui_with_layout(
                            vec2(info_w, 0.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = vec2(8.0, 4.0);
                                    ui.label(
                                        RichText::new(device_name)
                                            .font(theme::semibold(13.5))
                                            .color(theme::TEXT),
                                    );
                                    ui.label(
                                        RichText::new(state_label)
                                            .font(theme::mono(11.0))
                                            .color(state_color),
                                    );
                                    if reachable {
                                        ui.label(
                                            RichText::new(route_name)
                                                .font(theme::mono(11.0))
                                                .color(theme::MUTED),
                                        );
                                    }
                                });
                                ui.add_space(2.0);
                                if reachable {
                                    let default_dest = format!("{target}'s received-files folder");
                                    let dest_label = send_dest.unwrap_or(&default_dest);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("Saved to {dest_label}"))
                                                .font(theme::regular(11.5))
                                                .color(theme::MUTED),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(dest_label);
                                } else {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(disabled_reason)
                                                .font(theme::regular(11.5))
                                                .color(theme::MUTED),
                                        )
                                        .wrap(),
                                    );
                                    if !local && !target.is_empty() && !wakeable {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!(
                                                    "If {target} is asleep, wake it from Power."
                                                ))
                                                .font(theme::regular(11.0))
                                                .color(theme::FAINT),
                                            )
                                            .wrap(),
                                        );
                                    }
                                }
                            },
                        );

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let disabled_tip = if !reachable {
                                disabled_reason
                            } else {
                                "Select files or a folder first"
                            };
                            if ui
                                .add_enabled(can_send, send_btn)
                                .on_hover_text(format!("Send selected items to {target}"))
                                .on_disabled_hover_text(disabled_tip)
                                .clicked()
                            {
                                action = Some(TransferAction::ConfirmSend);
                            }
                            if wakeable {
                                let wake_label = format!("Wake {target}");
                                if ui
                                    .add(Button::new(&wake_label).kind(Kind::Outline).height(28.0))
                                    .on_hover_text("Send the Wake-on-LAN packet saved under Power…")
                                    .clicked()
                                {
                                    action = Some(TransferAction::WakeTarget);
                                }
                            }
                        });
                    });
                });

            // Inline progress for any outgoing transfer to this selected device.
            for &idx in target_session_indices {
                widgets::rule(ui);
                if view::transfer_session_row(ui, &mut sessions[idx], me) {
                    dismiss = Some(idx);
                }
            }
        });

    (action, dismiss)
}

#[allow(clippy::too_many_arguments)]
fn detailed_drop_zone_card(
    ui: &mut Ui,
    min_height: f32,
    me: &str,
    target: &str,
    reachable: bool,
    local: bool,
    wakeable: bool,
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
                let content_h = 136.0;
                let extra = (ui.available_height() - content_h).max(0.0);
                if extra > 4.0 {
                    ui.add_space((extra * 0.45).floor());
                }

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
                        "Transfers run direct over LAN first (Tailscale fallback), never \
                         overwrite existing files (numbered copies), and resume if interrupted."
                            .to_owned()
                    } else {
                        format!(
                            "Transfers run direct over LAN first (Tailscale fallback), never \
                             overwrite existing files (numbered copies), and resume if \
                             interrupted. Browse {me} and {target} side by side to get or sync \
                             folders."
                        )
                    }
                } else if local {
                    "Other devices can still send files to this computer while hosting is on."
                        .to_owned()
                } else if !target.is_empty() {
                    format!(
                        "Start hosting on {target} to send or browse files. If {target} is \
                         asleep, wake it from Power."
                    )
                } else {
                    "Select an online hosting device first, then drop files here or open the \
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
                                action = Some(TransferAction::PickFiles);
                            }
                            if ui
                                .add_enabled(!picking, send_folder)
                                .on_hover_text(format!("Choose a folder to send to {target}"))
                                .clicked()
                            {
                                action = Some(TransferAction::PickFolder);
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
                } else if wakeable {
                    ui.add_space(12.0);
                    let wake_label = format!("Wake {target}");
                    if ui
                        .add(Button::new(&wake_label).kind(Kind::Primary).height(28.0))
                        .on_hover_text("Send the Wake-on-LAN packet saved under Power…")
                        .clicked()
                    {
                        action = Some(TransferAction::WakeTarget);
                    }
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
    let default_dest = format!("{target}'s received-files folder");
    let path_text = if !reachable {
        "No online hosting device selected"
    } else {
        send_dest.unwrap_or(&default_dest)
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
                        Button::new("Start hosting on this computer")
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
fn compact_path(path: &Path) -> String {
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

    #[derive(Debug)]
    struct TestDroppedFile(PathBuf);

    impl egui::DroppedFile for TestDroppedFile {
        fn path(&self) -> &Path {
            &self.0
        }

        fn bytes(&self) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
    }

    fn new_transfers_app(target: &str) -> (egui::Context, Gui) {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.selection.device = target.into();
        app.set_screen_mode_for(target, ScreenMode::Transfers);
        (ctx, app)
    }

    fn run_transfers_frame(
        ctx: &egui::Context,
        app: &mut Gui,
        available: bool,
        host_transfers: &[crate::transfer::ActiveTransfer],
        raw_input: egui::RawInput,
    ) -> (Vec<String>, Vec<(String, Rect)>) {
        let mut input = raw_input;
        if input.screen_rect.is_none() {
            input.screen_rect = Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(980.0, 680.0)));
        }
        let mut output = ctx.run_ui(input, |ui| {
            app.screen_card(
                ui,
                "room-pc",
                available,
                available,
                false,
                host_transfers,
                620.0,
                "offline",
            );
        });
        output.textures_delta.clear();
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for shape in &output.shapes {
            if let egui::Shape::Text(text) = &shape.shape {
                let s = text.galley.job.text.clone();
                let r = Rect::from_min_size(text.pos, text.galley.size());
                texts.push(s.clone());
                rects.push((s, r));
            }
        }
        (texts, rects)
    }

    #[test]
    fn empty_selection_shows_picker_buttons_target_row_and_cards() {
        let (ctx, mut app) = new_transfers_app("wong2014-ms-7d14");
        let (texts, _) = run_transfers_frame(&ctx, &mut app, true, &[], Default::default());
        for expected in [
            "Selection",
            "Browse and sync files",
            "Send files…",
            "Send folder…",
            "Send to",
            "wong2014-ms-7d14",
            "Hosting",
            "Send",
            "Sending to wong2014-ms-7d14",
            "Received on room-pc",
            "Open folder",
            "Change…",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "empty Transfers tab should show {expected:?}; got {texts:?}"
            );
        }
        // Paste button appears when clipboard has text or files.
        app.transfer_selection.clipboard = ClipboardKind::Text;
        let (texts, _) = run_transfers_frame(&ctx, &mut app, true, &[], Default::default());
        assert!(
            texts.iter().any(|text| text == "Paste"),
            "Paste button should appear when clipboard has text; got {texts:?}"
        );
        app.transfer_selection.clipboard = ClipboardKind::Files(2);
        let (texts, _) = run_transfers_frame(&ctx, &mut app, true, &[], Default::default());
        assert!(
            texts.iter().any(|text| text == "Paste"),
            "Paste button should appear when clipboard has files; got {texts:?}"
        );
    }

    #[test]
    fn drop_adds_paths_to_selection_without_starting_transfer() {
        let dir = tempfile::tempdir().unwrap();
        let file_a = dir.path().join("report.pdf");
        let file_b = dir.path().join("notes.txt");
        std::fs::write(&file_a, vec![0u8; 2048]).unwrap();
        std::fs::write(&file_b, b"hello world").unwrap();

        let (ctx, mut app) = new_transfers_app("wong2014-ms-7d14");

        // Hovering shows the LocalSend overlay.
        let (hover_texts, _) = run_transfers_frame(
            &ctx,
            &mut app,
            true,
            &[],
            egui::RawInput {
                hovered_files: vec![egui::HoveredFile {
                    path: Some(file_a.clone()),
                    mime: String::new(),
                }],
                ..Default::default()
            },
        );
        assert!(
            hover_texts.iter().any(|t| t == "Place items to share."),
            "hovering OS files should show overlay; got {hover_texts:?}"
        );

        // Dropping adds paths to the selection and does NOT start a transfer.
        let (texts, _) = run_transfers_frame(
            &ctx,
            &mut app,
            true,
            &[],
            egui::RawInput {
                dropped_files: vec![
                    std::sync::Arc::new(TestDroppedFile(file_a.clone())),
                    std::sync::Arc::new(TestDroppedFile(file_b.clone())),
                ],
                ..Default::default()
            },
        );
        assert_eq!(app.transfer_selection.items.len(), 2);
        assert!(
            app.sessions.is_empty(),
            "dropping files on Transfers tab must not start a transfer"
        );
        for expected in [
            "Files: 2",
            "report.pdf",
            "notes.txt",
            "Add",
            "Edit",
            "Send (2)",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "non-empty selection should show {expected:?}; got {texts:?}"
            );
        }
    }

    #[test]
    fn pasted_text_becomes_small_text_file_in_selection() {
        let mut selection = TransferSelection::default();
        let path = selection.add_text("hello from clipboard").unwrap();
        assert_eq!(selection.items.len(), 1);
        assert_eq!(selection.items[0].name, "pasted-text-1.txt");
        assert_eq!(selection.items[0].size, Some(20));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "hello from clipboard"
        );
        selection.clear();
        assert!(
            !path.exists(),
            "clearing unsent selection removes temp file"
        );
    }

    #[test]
    fn non_hosting_target_shows_reason_and_cannot_send() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("archive.zip");
        std::fs::write(&file, b"zipdata").unwrap();

        let (ctx, mut app) = new_transfers_app("rbn");
        app.transfer_selection
            .add_paths(vec![file], app.rt.handle(), &ctx);

        let (texts, rects) = run_transfers_frame(&ctx, &mut app, false, &[], Default::default());
        for expected in [
            "rbn",
            "Not hosting",
            "Start hosting on rbn to send or browse files",
            "Send destination",
            "Received on room-pc",
            "Start hosting on this computer",
            "Open folder",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "offline Transfers tab should show {expected:?}; got {texts:?}"
            );
        }

        // Attempting to click the disabled Send button must not start a transfer.
        let send_rect = rects
            .iter()
            .find(|(label, _)| label == "Send")
            .map(|(_, r)| *r)
            .expect("Send button should be rendered");
        let click_pos = send_rect.center();
        let _ = run_transfers_frame(
            &ctx,
            &mut app,
            false,
            &[],
            egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(click_pos),
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: Default::default(),
                    },
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: Default::default(),
                    },
                ],
                ..Default::default()
            },
        );
        assert!(
            app.sessions.is_empty(),
            "clicking disabled Send on a non-hosting target must not start a transfer"
        );
        assert_eq!(
            app.transfer_selection.items.len(),
            1,
            "selection must stay intact when Send is disabled"
        );
    }

    #[test]
    fn local_and_empty_targets_show_expected_disabled_reasons() {
        let (ctx, mut app) = new_transfers_app("room-pc");
        let me: crate::tailnet::Node =
            serde_json::from_value(serde_json::json!({"HostName":"room-pc","OS":"linux"})).unwrap();
        app.tailnet.lock().unwrap().me = Some(me);
        let (texts, _) = run_transfers_frame(&ctx, &mut app, true, &[], Default::default());
        assert!(
            texts
                .iter()
                .any(|t| t == "Select another computer to send files"),
            "local target should explain why Send is disabled; got {texts:?}"
        );

        let (ctx, mut app) = new_transfers_app("");
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(980.0, 680.0))),
                ..Default::default()
            },
            |ui| {
                let rect = Rect::from_min_size(egui::Pos2::ZERO, vec2(960.0, 640.0));
                app.transfers_well(ui, rect, "room-pc", false, &[]);
            },
        );
        output.textures_delta.clear();
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            texts
                .iter()
                .any(|t| t == "Select an online hosting device first"),
            "empty target should explain why Send is disabled; got {texts:?}"
        );
    }

    #[test]
    fn detailed_transfers_layout_remains_available_as_settings_option() {
        let (ctx, mut app) = new_transfers_app("wong2014-ms-7d14");
        assert_eq!(app.transfers_layout, TransfersLayout::SelectionFirst);
        app.transfers_layout = TransfersLayout::Detailed;

        let (texts, _) = run_transfers_frame(&ctx, &mut app, true, &[], Default::default());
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
                "Detailed Transfers layout should show {expected:?}; got {texts:?}"
            );
        }
    }

    #[test]
    fn offline_target_with_saved_mac_shows_wake_button() {
        let (ctx, mut app) = new_transfers_app("rbn");
        let wake: super::super::power::WakeSettings = serde_json::from_value(
            serde_json::json!({"mac": "AA:BB:CC:DD:EE:FF", "relay": "", "port": 0}),
        )
        .unwrap();
        app.wake_settings.insert("rbn".to_owned(), wake);
        let (texts, _) = run_transfers_frame(&ctx, &mut app, false, &[], Default::default());
        assert!(
            texts.iter().any(|t| t == "Wake rbn"),
            "offline target with saved MAC should show Wake button; got {texts:?}"
        );
    }
}
