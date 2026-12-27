//! The Transfers tab inside the Screen card.
//!
//! Defaults to the selection-first LocalSend-style send flow (file list,
//! drop-to-select with overlay, single target device row with inline progress),
//! while keeping the classic detailed drop-zone view available in Settings.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::time::Duration;
use std::time::Instant;

use anyhow::{Context, Result};
use eframe::egui::{
    self, Align, Align2, CornerRadius, CursorIcon, Layout, Margin, Rect, RichText, Sense, Shape,
    Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};

use super::task::{BgTask, PollState};
use super::view::TransferRowAction;
use super::widgets::{self, Button, Icon, Kind};
use super::{Gui, Pick, open_in_file_manager, theme, view};
use crate::lan::Route;
use crate::proto::FolderList;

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
        let dir = crate::settings::data_dir()
            .unwrap_or_else(|_| std::env::temp_dir().join("computer-link-send"))
            .join("pasted-text");
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .with_context(|| format!("create temp folder {}", dir.display()))?;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("create temp folder {}", dir.display()))?;
        let name = format!("pasted-text-{}.txt", self.next_text_id);
        let path = dir.join(format!("{}-{name}", std::process::id()));
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(&path)
                .with_context(|| format!("write pasted text to {}", path.display()))?;
            file.write_all(text.as_bytes())
                .with_context(|| format!("write pasted text to {}", path.display()))?;
        }
        #[cfg(not(unix))]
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
    }

    /// Clears the selection after handing paths off to a running `cl send`
    /// subprocess, leaving any temporary pasted-text files on disk for it to read.
    pub(super) fn clear_after_send(&mut self) {
        self.items.clear();
        self.size_jobs.clear();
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
            let focused = ctx.input(|i| i.viewport().focused != Some(false));
            let due = focused
                && self
                    .last_clipboard_probe
                    .is_none_or(|t| t.elapsed() >= CLIPBOARD_POLL_INTERVAL);
            if due && !self.clipboard_probe.is_running() {
                self.last_clipboard_probe = Some(Instant::now());
                let prev = self.clipboard.clone();
                self.clipboard_probe = BgTask::spawn_if(
                    rt,
                    ctx,
                    async move {
                        tokio::task::spawn_blocking(probe_clipboard_sync)
                            .await
                            .unwrap_or(ClipboardKind::None)
                    },
                    move |next| *next != prev,
                );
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
    ChooseSendFolder,
    ResetSendFolder,
    PickFiles,
    PickFolder,
    PasteClipboard,
    RemoveItem(usize),
    ClearSelection,
    ConfirmSend,
    WakeTarget,
    OpenReceived(PathBuf),
    PickReceived,
    StartLocalHosting,
}

/// Modal dialog for browsing and selecting a remote destination folder on a host PC.
pub(super) struct RemoteFolderPicker {
    pub(super) device: String,
    list: Option<FolderList>,
    /// Currently highlighted subfolder inside `list.path`.
    selected_subfolder: Option<String>,
    /// Initial custom path requested when opening; if it fails to load, we
    /// automatically fall back to the host's home folder with a notice.
    initial_custom_path: Option<String>,
    /// Non-fatal banner shown after recovering from a missing saved folder.
    fallback_notice: Option<String>,
    /// Error from the most recent browse attempt.
    error: Option<String>,
    /// In-flight remote folder listing.
    pending: Option<BgTask<Result<crate::transfer::DirectoryListing>>>,
    /// Inline path text-edit state.
    editing_path: bool,
    focus_path_edit: bool,
    typed: String,
    /// Subfolder name filter.
    filter: String,
}

impl RemoteFolderPicker {
    fn new(device: String, initial_custom_path: Option<String>) -> Self {
        let typed = initial_custom_path.clone().unwrap_or_default();
        Self {
            device,
            list: None,
            selected_subfolder: None,
            initial_custom_path,
            fallback_notice: None,
            error: None,
            pending: None,
            editing_path: false,
            focus_path_edit: false,
            typed,
            filter: String::new(),
        }
    }

    fn load(
        &mut self,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        port: u16,
        path: Option<String>,
    ) {
        self.editing_path = false;
        self.focus_path_edit = false;
        self.selected_subfolder = None;
        self.error = None;
        let device = self.device.clone();
        self.pending = Some(BgTask::spawn(rt, ctx, async move {
            crate::transfer::remote_dir_with_dates(&device, port, path).await
        }));
    }

    fn poll(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context, port: u16) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        let result = match pending.poll_state() {
            PollState::Pending => return,
            PollState::Ready(result) => result,
            PollState::Closed => Err(anyhow::anyhow!("Could not read the remote folder")),
        };
        self.pending = None;
        self.apply_result(result, rt, ctx, port);
    }

    fn apply_result(
        &mut self,
        result: Result<crate::transfer::DirectoryListing>,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        port: u16,
    ) {
        match result {
            Ok((list, _, _)) => {
                self.typed.clone_from(&list.path);
                self.list = Some(list);
                self.selected_subfolder = None;
                self.filter.clear();
                self.editing_path = false;
                self.focus_path_edit = false;
                self.error = None;
                self.initial_custom_path = None;
            }
            Err(err) => {
                if let Some(stale) = self.initial_custom_path.take()
                    && self.list.is_none()
                {
                    self.fallback_notice = Some(format!(
                        "Saved folder {stale} wasn't found on {} — showing its home folder instead.",
                        self.device
                    ));
                    self.load(rt, ctx, port, None);
                } else {
                    self.error = Some(format!("{err:#}"));
                }
            }
        }
    }

    fn effective_destination(&self) -> Option<String> {
        let list = self.list.as_ref()?;
        if let Some(sub) = &self.selected_subfolder {
            Some(super::files::join_remote(&list.path, sub))
        } else {
            Some(list.path.clone())
        }
    }
}

impl Gui {
    /// Opens the remote destination folder picker modal for `device`.
    pub(super) fn open_remote_folder_picker(&mut self, ctx: &egui::Context, device: String) {
        if device.is_empty() {
            return;
        }
        let start = self.send_folder_for(&device).map(str::to_owned);
        let mut picker = RemoteFolderPicker::new(device, start.clone());
        picker.load(self.rt.handle(), ctx, self.remote_port, start);
        self.remote_folder_picker = Some(picker);
    }

    #[cfg(test)]
    pub(super) fn open_remote_folder_picker_for_test(&mut self, device: String, list: FolderList) {
        let mut picker = RemoteFolderPicker::new(device, None);
        picker.typed = list.path.clone();
        picker.list = Some(list);
        self.remote_folder_picker = Some(picker);
    }

    /// Renders the remote destination folder picker dialog when open.
    pub(super) fn remote_folder_picker_window(&mut self, ctx: &egui::Context) {
        let Some(mut picker) = self.remote_folder_picker.take() else {
            return;
        };
        picker.poll(self.rt.handle(), ctx, self.remote_port);

        let loading = picker.pending.is_some();
        let has_custom_saved = self.send_folder_for(&picker.device).is_some();
        let title = format!("Choose folder on {}", picker.device);

        let mut close = false;
        let mut navigate: Option<Option<String>> = None;
        let mut chosen: Option<Option<String>> = None;

        let (_, dismissed) = widgets::dialog(ctx, "remote_folder_picker", 520.0, |ui| {
            // Let Escape cancel path edit or clear filter before dismissing the dialog.
            if picker.editing_path
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                picker.editing_path = false;
                picker.focus_path_edit = false;
            } else if !picker.filter.is_empty()
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                picker.filter.clear();
            }

            close = widgets::dialog_header(ui, &title, true);

            if let Some(notice) = &picker.fallback_notice {
                egui::Frame::new()
                    .fill(theme::AMBER_SOFT)
                    .stroke(Stroke::new(1.0, theme::AMBER))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(
                            egui::Label::new(RichText::new(notice).small().color(theme::AMBER))
                                .wrap(),
                        );
                    });
            }

            // Places & Drives shortcuts (Home, Downloads, Received, C:, D:, /Volumes/..., etc.).
            if let Some(list) = &picker.list {
                let home = list.places.first().map(String::as_str);
                let mut shortcuts: Vec<(usize, &str)> = Vec::new();
                let mut drives: Vec<&str> = Vec::new();
                for (index, path) in list.places.iter().enumerate() {
                    if index > 0 && super::files::is_drive_place(path, home) {
                        drives.push(path.as_str());
                    } else {
                        shortcuts.push((index, path.as_str()));
                    }
                }
                let active_drive = super::files::active_drive_path(&list.path, &drives);

                if !shortcuts.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(5.0, 4.0);
                        for &(index, path) in &shortcuts {
                            let label = if index == 0 {
                                "Home"
                            } else {
                                super::files::place_name(path)
                            };
                            let kind = if path == list.path {
                                Kind::Outline
                            } else {
                                Kind::Ghost
                            };
                            let mut button = Button::new(label).kind(kind).height(24.0);
                            if index == 0 {
                                button = button.icon(Icon::Home);
                            }
                            if ui
                                .add_enabled(!loading, button)
                                .on_hover_text(path)
                                .clicked()
                            {
                                navigate = Some(Some(path.to_owned()));
                            }
                        }
                    });
                }
                if !drives.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                        ui.label(
                            RichText::new("Drives")
                                .font(theme::semibold(11.5))
                                .color(theme::MUTED),
                        );
                        for &path in &drives {
                            let active = active_drive == Some(path);
                            let label = super::files::drive_label(path);
                            if super::files::drive_chip(ui, &label, path, active, !loading) {
                                navigate = Some(Some(path.to_owned()));
                            }
                        }
                    });
                }
            }

            // Navigation controls + breadcrumb / editable path bar.
            egui::Frame::new()
                .fill(theme::BG)
                .stroke(Stroke::new(1.0, theme::LINE_STRONG))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if picker.editing_path || picker.list.is_none() {
                        ui.horizontal(|ui| {
                            ui.set_width(ui.available_width());
                            if picker.list.is_none()
                                && ui
                                    .add_enabled(
                                        !loading,
                                        Button::new("Home")
                                            .icon(Icon::Home)
                                            .kind(Kind::Ghost)
                                            .height(24.0),
                                    )
                                    .clicked()
                            {
                                navigate = Some(None);
                            }
                            let go_btn = Button::new("Go").height(24.0);
                            let cancel_btn = picker
                                .list
                                .is_some()
                                .then(|| Button::icon_only(Icon::Close, "Cancel").height(24.0));
                            let cancel_w = cancel_btn
                                .as_ref()
                                .map_or(0.0, |b| b.width(ui) + ui.spacing().item_spacing.x);
                            let w = ui.available_width() - go_btn.width(ui) - cancel_w - 6.0;
                            let path_id = egui::Id::unique("remote_folder_picker_path_edit");
                            let edit = ui
                                .add(
                                    egui::TextEdit::singleline(&mut picker.typed)
                                        .id(path_id)
                                        .hint_text("Type a folder path on the host")
                                        .font(theme::mono(12.0))
                                        .desired_width(w.max(60.0))
                                        .margin(Margin::symmetric(6, 3)),
                                )
                                .accessible_name("Remote folder path");
                            if picker.focus_path_edit {
                                edit.request_focus();
                                super::files::set_text_cursor_end(ui.ctx(), path_id, &picker.typed);
                                picker.focus_path_edit = false;
                            }
                            let enter =
                                edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if ui.add_enabled(!loading, go_btn).clicked() || (!loading && enter) {
                                picker.editing_path = false;
                                let trimmed = picker.typed.trim().to_owned();
                                navigate = Some((!trimmed.is_empty()).then_some(trimmed));
                            }
                            if let Some(cancel) = cancel_btn
                                && ui.add(cancel).clicked()
                            {
                                picker.editing_path = false;
                            }
                        });
                    } else if let Some(list) = picker.list.clone() {
                        ui.horizontal(|ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if ui
                                .add_enabled(
                                    !loading && list.parent.is_some(),
                                    Button::icon_only(Icon::Up, "Parent folder").height(24.0),
                                )
                                .on_disabled_hover_text("Already at top level")
                                .clicked()
                            {
                                navigate = Some(list.parent.clone());
                            }
                            if ui
                                .add_enabled(
                                    !loading,
                                    Button::icon_only(Icon::Refresh, "Refresh folder").height(24.0),
                                )
                                .clicked()
                            {
                                navigate = Some(Some(list.path.clone()));
                            }
                            ui.add_space(2.0);
                            let crumbs = super::files::split_breadcrumbs(&list.path);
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
                                let tip = if is_last {
                                    format!("{target_path}\nClick to type a path directly")
                                } else {
                                    target_path.clone()
                                };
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
                                    .on_hover_cursor(if is_last {
                                        CursorIcon::Text
                                    } else {
                                        CursorIcon::PointingHand
                                    })
                                    .on_hover_text(tip);
                                if resp.clicked() {
                                    if is_last {
                                        picker.typed.clone_from(&list.path);
                                        picker.editing_path = true;
                                        picker.focus_path_edit = true;
                                    } else {
                                        navigate = Some(Some(target_path));
                                    }
                                }
                            }
                            let rest_w = ui.available_width();
                            if rest_w > 6.0 {
                                let (_, rest) =
                                    ui.allocate_exact_size(vec2(rest_w, 22.0), Sense::click());
                                if rest
                                    .on_hover_cursor(CursorIcon::Text)
                                    .on_hover_text("Click to type a folder path")
                                    .clicked()
                                {
                                    picker.typed.clone_from(&list.path);
                                    picker.editing_path = true;
                                    picker.focus_path_edit = true;
                                }
                            }
                        });
                    }
                });

            if let Some(error) = &picker.error {
                ui.add(egui::Label::new(RichText::new(error).small().color(theme::RED)).wrap());
            }

            // Subfolder filter input when a folder is loaded.
            if picker.list.is_some() {
                egui::Frame::new()
                    .fill(theme::BG)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(8, 3))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            widgets::icon(ui, Icon::Search, 14.0, theme::MUTED);
                            let clear_w = if picker.filter.is_empty() { 0.0 } else { 24.0 };
                            let w = (ui.available_width() - clear_w - 4.0).max(60.0);
                            ui.add(
                                egui::TextEdit::singleline(&mut picker.filter)
                                    .hint_text("Filter folders…")
                                    .frame(egui::Frame::NONE)
                                    .desired_width(w),
                            );
                            if !picker.filter.is_empty()
                                && ui
                                    .add(
                                        Button::icon_only(Icon::Close, "Clear filter").height(20.0),
                                    )
                                    .clicked()
                            {
                                picker.filter.clear();
                            }
                        });
                    });
            }

            // Pressing Enter while a subfolder is highlighted opens that subfolder.
            if !loading
                && !ui.ctx().egui_wants_keyboard_input()
                && let (Some(list), Some(sub)) = (&picker.list, &picker.selected_subfolder)
                && ui.input(|i| i.key_pressed(egui::Key::Enter))
            {
                navigate = Some(Some(super::files::join_remote(&list.path, sub)));
            }

            // Fixed-height folder list so the dialog never jumps while navigating.
            let list_height = (ctx.content_rect().height() - 370.0).clamp(150.0, 270.0);
            widgets::surface().show(ui, |ui| {
                ui.set_width(ui.available_width());
                let scroll = egui::ScrollArea::vertical()
                    .id_salt("remote_folder_picker_list")
                    .min_scrolled_height(list_height)
                    .max_height(list_height)
                    .auto_shrink([false, false]);
                if loading {
                    scroll.show(ui, |ui| {
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            ui.add_space(12.0);
                            ui.add(widgets::Spinner::default());
                            ui.label(
                                RichText::new(format!("Reading folders on {}…", picker.device))
                                    .color(theme::MUTED),
                            );
                        });
                    });
                    return;
                }
                let Some(list) = picker.list.as_ref() else {
                    scroll.show(ui, |ui| {
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            ui.add_space(12.0);
                            ui.label(
                                RichText::new("Enter a folder path above or click Home.")
                                    .color(theme::MUTED),
                            );
                        });
                    });
                    return;
                };
                let query = picker.filter.trim();
                let folders: Vec<&str> = list
                    .folders
                    .iter()
                    .map(String::as_str)
                    .filter(|name| super::files::contains_ignore_case(name, query))
                    .collect();
                if folders.is_empty() {
                    scroll.show(ui, |ui| {
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            ui.add_space(12.0);
                            let msg = if query.is_empty() {
                                "No subfolders here — you can save directly to this folder."
                                    .to_owned()
                            } else {
                                format!("No folders matching \"{query}\".")
                            };
                            ui.label(RichText::new(msg).color(theme::MUTED));
                        });
                    });
                    return;
                }
                let row_h = 32.0;
                let current_path = list.path.clone();
                let count = folders.len();
                scroll.show_rows(ui, row_h, count, |ui, range| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for idx in range {
                        let name = folders[idx];
                        let selected = picker.selected_subfolder.as_deref() == Some(name);
                        let (row, response) = widgets::row(ui, row_h, Sense::click());
                        if idx > 0 {
                            ui.painter().hline(
                                row.x_range(),
                                row.top(),
                                Stroke::new(1.0, theme::LINE),
                            );
                        }
                        if selected {
                            ui.painter()
                                .rect_filled(row, CornerRadius::ZERO, theme::ACCENT_SOFT);
                            ui.painter().vline(
                                row.left() + 1.5,
                                row.y_range(),
                                Stroke::new(3.0, theme::ACCENT),
                            );
                        } else if response.hovered() {
                            ui.painter()
                                .rect_filled(row, CornerRadius::ZERO, theme::HOVER);
                        }
                        let open_w = 54.0;
                        let show_open = selected || response.hovered();
                        let open_rect = Rect::from_center_size(
                            row.right_center() - vec2(open_w * 0.5 + 8.0, 0.0),
                            vec2(open_w, 22.0),
                        );
                        let icon_rect = Rect::from_center_size(
                            row.left_center() + vec2(18.0, 0.0),
                            Vec2::splat(16.0),
                        );
                        widgets::paint_icon(ui.painter(), icon_rect, Icon::Folder, theme::ACCENT);
                        let text_left = row.left() + 34.0;
                        let text_right = if show_open {
                            open_rect.left() - 8.0
                        } else {
                            row.right() - 12.0
                        };
                        widgets::text(
                            ui.painter(),
                            pos2(text_left, row.center().y),
                            Align2::LEFT_CENTER,
                            name,
                            if selected {
                                theme::semibold(13.0)
                            } else {
                                theme::regular(13.0)
                            },
                            theme::TEXT,
                            (text_right - text_left).max(40.0),
                        );
                        let open_clicked = show_open
                            && widgets::place(
                                ui,
                                open_rect,
                                Button::new("Open").kind(Kind::Ghost).height(22.0),
                            )
                            .on_hover_text(format!("Browse inside {name}"))
                            .clicked();
                        let resp = response
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text(format!(
                                "{}\nClick to select · Double-click to open",
                                super::files::join_remote(&current_path, name)
                            ));
                        if open_clicked || resp.double_clicked() {
                            navigate = Some(Some(super::files::join_remote(&current_path, name)));
                        } else if resp.clicked() {
                            if selected {
                                picker.selected_subfolder = None;
                            } else {
                                picker.selected_subfolder = Some(name.to_owned());
                            }
                        }
                    }
                });
            });

            // Effective destination preview bar.
            let effective = picker.effective_destination();
            ui.horizontal(|ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new("Destination:").small().color(theme::MUTED));
                let preview = effective.as_deref().unwrap_or("—");
                ui.add(
                    egui::Label::new(RichText::new(preview).font(theme::mono(12.0)).color(
                        if effective.is_some() {
                            theme::TEXT
                        } else {
                            theme::MUTED
                        },
                    ))
                    .truncate(),
                )
                .on_hover_text(preview);
            });

            ui.add_space(2.0);
            // Footer actions: Use host default on the left, Cancel + Save/Choose on the right.
            let primary_label = match &picker.selected_subfolder {
                Some(sub) => {
                    if sub.chars().count() > 22 {
                        let head: String = sub.chars().take(21).collect();
                        format!("Choose \"{head}…\"")
                    } else {
                        format!("Choose \"{sub}\"")
                    }
                }
                None => "Save here".to_owned(),
            };
            ui.horizontal(|ui| {
                ui.set_width(ui.available_width());
                let default_btn = Button::new("Use host default").kind(Kind::Ghost);
                if ui
                    .add(default_btn)
                    .on_hover_text(format!(
                        "Save to {}'s default received-files folder (Downloads unless changed on the host){}",
                        picker.device,
                        if has_custom_saved { "" } else { " (already active)" }
                    ))
                    .clicked()
                {
                    chosen = Some(None);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if ui
                        .add_enabled(
                            !loading && effective.is_some(),
                            Button::new(&primary_label).kind(Kind::Primary),
                        )
                        .on_hover_text(effective.clone().unwrap_or_default())
                        .clicked()
                    {
                        chosen = Some(effective);
                    }
                    if ui.add(Button::new("Cancel").kind(Kind::Ghost)).clicked() {
                        close = true;
                    }
                });
            });
        });

        if let Some(folder) = chosen {
            self.set_send_folder_for(&picker.device, folder);
            return;
        }
        if close || dismissed {
            return;
        }
        if let Some(path) = navigate {
            picker.fallback_notice = None;
            picker.load(self.rt.handle(), ctx, self.remote_port, path);
        }
        self.remote_folder_picker = Some(picker);
    }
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
                .find(|d| d.node.matches_name(&target))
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
        let mut retry_session: Option<usize> = None;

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

        if detailed {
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
        }

        let send_dest = self.send_folder_for(&target).map(str::to_owned);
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
                            match view::transfer_session_row(ui, session, me) {
                                TransferRowAction::Dismiss => dismiss_session = Some(i),
                                TransferRowAction::Retry => retry_session = Some(i),
                                TransferRowAction::None => {}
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
                            if let Some(a) = selection_card(ui, &self.transfer_selection, picking) {
                                action = Some(a);
                            }

                            ui.add_space(10.0);
                            ui.label(
                                RichText::new("Send to")
                                    .font(theme::semibold(12.5))
                                    .color(theme::MUTED),
                            );
                            ui.add_space(6.0);
                            let (target_action, target_dismiss, target_retry) = target_device_card(
                                ui,
                                me,
                                &target,
                                reachable,
                                local,
                                wakeable,
                                &disabled_reason,
                                send_dest.as_deref(),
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
                            if target_retry.is_some() {
                                retry_session = target_retry;
                            }

                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                let browse = Button::new("Browse and sync files").icon(Icon::Folder).kind(Kind::Ghost);
                                let gap = (ui.available_width() - browse.width(ui)
                                    - widgets::text_width(ui, &format!("Route: {route_name}"), theme::regular(12.5))
                                    - widgets::text_width(ui, &format!("Speed: {speed_name}"), theme::regular(12.5))
                                    - 76.0).max(0.0);
                                if ui.add_enabled(reachable, browse)
                                    .on_disabled_hover_text(&disabled_reason)
                                    .on_hover_text("Browse, get, or sync folders side by side")
                                    .clicked() {
                                    action = Some(TransferAction::OpenTwoPane);
                                }
                                ui.add_space(gap);
                                let route = ui.add(Button::new(&format!("Route: {route_name}")).kind(Kind::Ghost));
                                egui::Popup::menu(&route).show(|ui| {
                                    ui.set_max_width(250.0);
                                    ui.label("Set the route under Connect over. Auto tries LAN first, then Tailscale.");
                                    ui.separator();
                                    ui.label("Send keeps existing files and numbers copies. You can stop and resume transfers.");
                                });
                                super::files::speed_limit_button(ui, &mut self.transfer_speed_limit_mbps, &mut self.speed_limit_input);
                            });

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
                                            match view::transfer_session_row(
                                                ui,
                                                &mut self.sessions[idx],
                                                me,
                                            ) {
                                                TransferRowAction::Dismiss => {
                                                    dismiss_session = Some(idx);
                                                }
                                                TransferRowAction::Retry => {
                                                    retry_session = Some(idx);
                                                }
                                                TransferRowAction::None => {}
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

                            widgets::rule(ui);
                            if let Some(a) = received_row(ui, hosting_local, picking, received_dir.as_deref()) {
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
            Some(TransferAction::ChooseSendFolder) => {
                if reachable {
                    self.open_remote_folder_picker(&ctx, target);
                }
            }
            Some(TransferAction::ResetSendFolder) => {
                self.set_send_folder_for(&target, None);
            }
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
            Some(TransferAction::ConfirmSend) => {
                if reachable && !self.transfer_selection.is_empty() {
                    let paths: Vec<PathBuf> = self
                        .transfer_selection
                        .items
                        .iter()
                        .map(|item| item.path.clone())
                        .collect();
                    let dest = self.send_folder_for(&target).map(str::to_owned);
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
        if let Some(i) = retry_session {
            self.retry_transfer_session(&ctx, i);
        } else if let Some(i) = dismiss_session {
            self.sessions.remove(i);
        }
    }
}

fn item_count(n: usize) -> String {
    format!("{n} {}", if n == 1 { "item" } else { "items" })
}

fn selection_card(
    ui: &mut Ui,
    selection: &TransferSelection,
    picking: bool,
) -> Option<TransferAction> {
    let mut action = None;
    let empty = selection.is_empty();
    let paste = selection.clipboard != ClipboardKind::None;
    let pickers = |ui: &mut Ui, action: &mut Option<TransferAction>| {
        let mut pick = |label, icon, enabled, choice, hint| {
            if ui
                .add_enabled(
                    enabled,
                    Button::new(label).icon(icon).height(32.0).kind(if empty {
                        Kind::Normal
                    } else {
                        Kind::Ghost
                    }),
                )
                .on_hover_text(hint)
                .clicked()
            {
                *action = Some(choice);
                if !empty {
                    ui.close();
                }
            }
        };
        pick(
            "Files",
            Icon::File,
            !picking,
            TransferAction::PickFiles,
            "Add one or more files",
        );
        pick(
            "Folder",
            Icon::Folder,
            !picking,
            TransferAction::PickFolder,
            "Add a folder",
        );
        if paste {
            pick(
                "Paste",
                Icon::Clipboard,
                !selection.paste_job.is_running(),
                TransferAction::PasteClipboard,
                if selection.clipboard == ClipboardKind::Text {
                    "Add clipboard text as a text file"
                } else {
                    "Add copied files"
                },
            );
        }
    };
    let frame = egui::Frame::new()
        .fill(theme::PANEL)
        .corner_radius(CornerRadius::same(10));
    if empty {
        let response = frame
            .inner_margin(Margin::symmetric(10, 24))
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    widgets::icon(ui, Icon::File, 28.0, theme::ACCENT);
                    ui.label(
                        RichText::new("Drop files or folders here").font(theme::semibold(14.0)),
                    );
                    ui.add_space(6.0);
                    let width = ["Files", "Folder", "Paste"]
                        .iter()
                        .take(if paste { 3 } else { 2 })
                        .map(|name| Button::new(name).icon(Icon::File).width(ui))
                        .sum::<f32>()
                        + ui.spacing().item_spacing.x * if paste { 2.0 } else { 1.0 };
                    if width <= ui.available_width() {
                        ui.allocate_ui_with_layout(
                            vec2(width, 32.0),
                            Layout::left_to_right(Align::Center),
                            |ui| pickers(ui, &mut action),
                        );
                    } else {
                        pickers(ui, &mut action);
                    }
                });
            })
            .response;
        paint_dashed_rect(
            ui.painter(),
            response.rect.shrink(0.5),
            10.0,
            Stroke::new(1.0, theme::CONTROL_BORDER),
        );
        return action;
    }

    let count = selection.items.len();
    let summary = item_count(count);
    let size = selection.size_label();
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(&summary).font(theme::semibold(14.0)));
        ui.label(RichText::new(&size).color(theme::MUTED));
        let clear = Button::new("Clear").kind(Kind::Ghost);
        let add = Button::new("Add items").icon(Icon::Plus);
        let gap = ui.available_size_before_wrap().x
            - clear.width(ui)
            - add.width(ui)
            - ui.spacing().item_spacing.x;
        if gap > 0.0 {
            ui.add_space(gap);
        }
        if ui.add(clear).on_hover_text("Clear selection").clicked() {
            action = Some(TransferAction::ClearSelection);
        }
        let response = ui
            .add_enabled(!picking, add)
            .on_hover_text("Add more items or drop them anywhere in Transfers");
        egui::Popup::menu(&response).show(|ui| pickers(ui, &mut action));
    });

    frame
        .stroke(Stroke::new(1.0, theme::LINE))
        .inner_margin(Margin::symmetric(12, 2))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            egui::ScrollArea::vertical()
                .id_salt("transfer_selection_list")
                .max_height(4.0 * 40.0)
                .auto_shrink([false, true])
                .show_rows(ui, 40.0, count, |ui, range| {
                    for idx in range {
                        let item = &selection.items[idx];
                        let (row, response) = widgets::row(ui, 40.0, egui::Sense::hover());
                        if idx > 0 {
                            ui.painter().hline(
                                row.x_range(),
                                row.top(),
                                Stroke::new(1.0, theme::LINE),
                            );
                        }
                        let (icon, color) = if item.is_dir {
                            (Icon::Folder, theme::ACCENT)
                        } else {
                            (Icon::File, theme::MUTED)
                        };
                        widgets::paint_icon(
                            ui.painter(),
                            Rect::from_center_size(
                                row.left_center() + vec2(9.0, 0.0),
                                Vec2::splat(18.0),
                            ),
                            icon,
                            color,
                        );
                        let remove = Rect::from_center_size(
                            row.right_center() - vec2(14.0, 0.0),
                            Vec2::splat(28.0),
                        );
                        let size = item
                            .size
                            .map(crate::transfer::size)
                            .unwrap_or_else(|| "Calculating…".to_owned());
                        let size_rect = widgets::text(
                            ui.painter(),
                            remove.left_center() - vec2(10.0, 0.0),
                            Align2::RIGHT_CENTER,
                            size,
                            theme::regular(12.0),
                            theme::MUTED,
                            row.width() * 0.35,
                        );
                        let name = row.left_center() + vec2(28.0, 0.0);
                        widgets::text(
                            ui.painter(),
                            name,
                            Align2::LEFT_CENTER,
                            &item.name,
                            theme::regular(13.0),
                            theme::TEXT,
                            size_rect.left() - name.x - 8.0,
                        );
                        response.on_hover_text(item.path.display().to_string());
                        if widgets::place(
                            ui,
                            remove,
                            Button::icon_only(Icon::Close, &format!("Remove {}", item.name)),
                        )
                        .clicked()
                        {
                            action = Some(TransferAction::RemoveItem(idx));
                        }
                    }
                });
        });
    action
}

fn received_row(
    ui: &mut Ui,
    hosting: bool,
    picking: bool,
    dir: Option<&Path>,
) -> Option<TransferAction> {
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        widgets::icon(ui, Icon::Update, 15.0, theme::MUTED);
        ui.label(
            RichText::new("Received on this computer")
                .small()
                .color(theme::MUTED),
        );
        let name = dir
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            .unwrap_or("Open folder");
        let open = Button::new(name).icon(Icon::Folder).kind(Kind::Ghost);
        let open = if open.width(ui) > 180.0 {
            Button::new("Open folder")
                .icon(Icon::Folder)
                .kind(Kind::Ghost)
        } else {
            open
        };
        let change = Button::new("Change…").kind(Kind::Ghost);
        let gap = ui.available_size_before_wrap().x
            - open.width(ui)
            - change.width(ui)
            - ui.spacing().item_spacing.x;
        if gap > 0.0 {
            ui.add_space(gap);
        }
        if gap < 0.0 {
            ui.end_row();
        }
        if let Some(path) = dir
            && ui
                .add(open)
                .on_hover_text(path.display().to_string())
                .clicked()
        {
            action = Some(TransferAction::OpenReceived(path.to_owned()));
        }
        if ui
            .add_enabled(!picking, change)
            .on_hover_text("Choose where incoming files are saved")
            .clicked()
        {
            action = Some(TransferAction::PickReceived);
        }
    });
    if !hosting
        && ui
            .add(Button::new("Start hosting to receive files").kind(Kind::Normal))
            .clicked()
    {
        action = Some(TransferAction::StartLocalHosting);
    }
    action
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
        "Drop to add to selection",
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
    selected_count: usize,
    sessions: &mut [super::Session],
    target_session_indices: &[usize],
) -> (Option<TransferAction>, Option<usize>, Option<usize>) {
    let mut action = None;
    let mut dismiss = None;
    let mut retry = None;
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
            ui.set_width((width - 2.0).max(0.0));
            egui::Frame::new()
                .inner_margin(Margin::symmetric(14, 12))
                .show(ui, |ui| {
                    let send_label = if selected_count == 0 {
                        "Send".to_owned()
                    } else {
                        format!("Send {}", item_count(selected_count))
                    };
                    let send = Button::new(&send_label)
                        .icon(Icon::Upload)
                        .kind(Kind::Primary)
                        .height(34.0);
                    let wake_label = format!("Wake {target}");
                    let wake = Button::new(&wake_label).kind(Kind::Outline);
                    let wake = if wake.width(ui) > ui.available_width() {
                        Button::new("Wake").kind(Kind::Outline)
                    } else {
                        wake
                    };
                    let actions_w =
                        send.width(ui) + if wakeable { wake.width(ui) + 10.0 } else { 0.0 };
                    let stacked = ui.available_width() < 244.0 + actions_w;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        widgets::tile(
                            ui,
                            Icon::Monitor,
                            40.0,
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
                        let info_w = ui.available_size_before_wrap().x
                            - if stacked { 0.0 } else { actions_w + 10.0 };
                        ui.allocate_ui_with_layout(
                            vec2(info_w, 40.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.set_width(info_w);
                                ui.spacing_mut().item_spacing = vec2(6.0, 3.0);
                                ui.spacing_mut().interact_size.y = 18.0;
                                ui.horizontal_wrapped(|ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(device_name).font(theme::semibold(14.0)),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(device_name);
                                    widgets::dot(ui, state_color);
                                    ui.label(
                                        RichText::new(state_label).small().color(theme::MUTED),
                                    );
                                });
                                if reachable {
                                    let hint = if send_dest.is_some() {
                                        "Saving to custom folder below"
                                    } else {
                                        "Saving to host's default folder"
                                    };
                                    ui.label(RichText::new(hint).small().color(theme::MUTED));
                                } else {
                                    ui.label(
                                        RichText::new(disabled_reason).small().color(theme::MUTED),
                                    );
                                    if !local && !target.is_empty() && !wakeable {
                                        ui.label(
                                            RichText::new("If asleep, wake it from Power.")
                                                .small()
                                                .color(theme::FAINT),
                                        );
                                    }
                                }
                            },
                        );
                        if wakeable
                            && ui
                                .add(wake)
                                .on_hover_text("Send a Wake-on-LAN packet")
                                .clicked()
                        {
                            action = Some(TransferAction::WakeTarget);
                        }
                        if ui
                            .add_enabled(reachable && selected_count > 0, send)
                            .on_hover_text(format!(
                                "Send to {target}. Existing files are kept and copies are numbered."
                            ))
                            .on_disabled_hover_text(if reachable {
                                "Add files or a folder first"
                            } else {
                                disabled_reason
                            })
                            .clicked()
                        {
                            action = Some(TransferAction::ConfirmSend);
                        }
                    });
                });

            // Destination folder bar: shows exact destination on the host PC and lets the
            // user browse/choose a folder or reset to the host's default received-files folder.
            if reachable {
                widgets::rule(ui);
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(14, 9))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let dest_label = send_dest.unwrap_or("Received files");
                        let dest_tip = match send_dest {
                            Some(path) => format!(
                                "Files sent to {target} will be saved in:\n{path}\n\nClick to choose another folder on {target}"
                            ),
                            None => format!(
                                "Files sent to {target} will be saved in {target}'s default received-files folder.\n\nClick to choose a specific folder on {target}"
                            ),
                        };
                        ui.horizontal(|ui| {
                            ui.set_width(ui.available_width());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if ui
                                    .add(
                                        Button::new("Choose folder…")
                                            .icon(Icon::Folder)
                                            .kind(Kind::Normal)
                                            .height(26.0),
                                    )
                                    .on_hover_text(format!(
                                        "Browse and choose a destination folder on {target}"
                                    ))
                                    .clicked()
                                {
                                    action = Some(TransferAction::ChooseSendFolder);
                                }
                                if send_dest.is_some()
                                    && ui
                                        .add(Button::new("Default").kind(Kind::Ghost).height(26.0))
                                        .on_hover_text(format!(
                                            "Reset to {target}'s default received-files folder"
                                        ))
                                        .clicked()
                                {
                                    action = Some(TransferAction::ResetSendFolder);
                                }
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    ui.label(
                                        RichText::new("Save to")
                                            .small()
                                            .color(theme::MUTED),
                                    );
                                    widgets::icon(ui, Icon::Folder, 14.0, theme::ACCENT);
                                    let path_font = if send_dest.is_some() {
                                        theme::mono(12.0)
                                    } else {
                                        theme::regular(12.5)
                                    };
                                    if ui
                                        .add(
                                            egui::Label::new(
                                                RichText::new(dest_label)
                                                    .font(path_font)
                                                    .color(theme::ACCENT),
                                            )
                                            .truncate()
                                            .sense(Sense::click()),
                                        )
                                        .on_hover_cursor(CursorIcon::PointingHand)
                                        .on_hover_text(&dest_tip)
                                        .clicked()
                                    {
                                        action = Some(TransferAction::ChooseSendFolder);
                                    }
                                });
                            });
                        });
                    });
            }

            // Inline progress for any outgoing transfer to this selected device.
            for &idx in target_session_indices {
                widgets::rule(ui);
                match view::transfer_session_row(ui, &mut sessions[idx], me) {
                    TransferRowAction::Dismiss => dismiss = Some(idx),
                    TransferRowAction::Retry => retry = Some(idx),
                    TransferRowAction::None => {}
                }
            }
        });

    (action, dismiss, retry)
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
        let path_resp = ui
            .add(
                egui::Label::new(RichText::new(path_text).font(theme::mono(11.5)).color(
                    if reachable {
                        theme::ACCENT
                    } else {
                        theme::MUTED
                    },
                ))
                .truncate()
                .sense(if reachable {
                    Sense::click()
                } else {
                    Sense::hover()
                }),
            )
            .on_hover_text(if reachable {
                format!("{path_text}\nClick to choose a folder on {target}")
            } else {
                path_text.to_owned()
            });
        if reachable
            && path_resp
                .on_hover_cursor(CursorIcon::PointingHand)
                .clicked()
        {
            action = Some(TransferAction::ChooseSendFolder);
        }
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
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            if ui
                .add_enabled(
                    reachable,
                    Button::new("Choose folder…")
                        .icon(Icon::Folder)
                        .kind(Kind::Normal)
                        .height(26.0),
                )
                .on_hover_text(format!(
                    "Browse and choose a destination folder on {target}"
                ))
                .on_disabled_hover_text("Select an online hosting device first")
                .clicked()
            {
                action = Some(TransferAction::ChooseSendFolder);
            }
            if reachable
                && send_dest.is_some()
                && ui
                    .add(Button::new("Default").kind(Kind::Ghost).height(26.0))
                    .on_hover_text(format!("Reset to {target}'s default received-files folder"))
                    .clicked()
            {
                action = Some(TransferAction::ResetSendFolder);
            }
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
    fn empty_selection_combines_pickers_and_drop_zone_with_one_destination() {
        let (ctx, mut app) = new_transfers_app("wong2014-ms-7d14");
        let (texts, _) = run_transfers_frame(&ctx, &mut app, true, &[], Default::default());
        for expected in [
            "Drop files or folders here",
            "Browse and sync files",
            "Files",
            "Folder",
            "Send to",
            "wong2014-ms-7d14",
            "Hosting",
            "Send",
            "Received files",
            "Received on this computer",
            "Change…",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "empty Transfers tab should show {expected:?}; got {texts:?}"
            );
        }
        assert!(!texts.iter().any(|text| text.starts_with("Sending to ")));
        assert!(!texts.iter().any(|text| text == "Paste"));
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
            hover_texts.iter().any(|t| t == "Drop to add to selection"),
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
            "2 items",
            "2.0 KB",
            "11 B",
            "report.pdf",
            "notes.txt",
            "Add items",
            "Clear",
            "Send 2 items",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "non-empty selection should show {expected:?}; got {texts:?}"
            );
        }
    }

    #[test]
    fn another_drop_appends_a_folder_and_removing_one_row_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        let folder = dir.path().join("photos");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&file, b"hello").unwrap();
        let (ctx, mut app) = new_transfers_app("desktop");
        app.transfer_selection
            .add_paths(vec![file.clone()], app.rt.handle(), &ctx);
        let (texts, _) = run_transfers_frame(
            &ctx,
            &mut app,
            true,
            &[],
            egui::RawInput {
                dropped_files: vec![
                    std::sync::Arc::new(TestDroppedFile(file.clone())),
                    std::sync::Arc::new(TestDroppedFile(folder.clone())),
                ],
                ..Default::default()
            },
        );
        assert!(texts.iter().any(|t| t == "photos"));
        assert!(texts.iter().any(|t| t == "Send 2 items"));
        assert!(
            !texts
                .iter()
                .any(|t| t == "Edit" || t == "Drop files or folders here")
        );
        let (_, rects) = run_transfers_frame(&ctx, &mut app, true, &[], Default::default());
        let size = rects.iter().rfind(|(label, _)| label == "5 B").unwrap().1;
        let pos = size.right_center() + vec2(24.0, 0.0);
        for pressed in [true, false] {
            run_transfers_frame(
                &ctx,
                &mut app,
                true,
                &[],
                egui::RawInput {
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: Default::default(),
                        },
                    ],
                    ..Default::default()
                },
            );
        }
        assert_eq!(app.transfer_selection.items.len(), 1);
        assert_eq!(app.transfer_selection.items[0].path, folder);
        assert!(file.exists());
        assert!(app.sessions.is_empty());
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
            "Received on this computer",
            "Start hosting to receive files",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "offline Transfers tab should show {expected:?}; got {texts:?}"
            );
        }

        // Attempting to click the disabled Send button must not start a transfer.
        let send_rect = rects
            .iter()
            .find(|(label, _)| label == "Send 1 item")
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

    fn click_text(
        ctx: &egui::Context,
        app: &mut Gui,
        available: bool,
        rects: &[(String, Rect)],
        label: &str,
    ) {
        let pos = rects
            .iter()
            .find(|(text, _)| text == label)
            .map(|(_, rect)| rect.center())
            .unwrap_or_else(|| panic!("missing clickable text {label:?}"));
        for pressed in [true, false] {
            let _ = run_transfers_frame(
                ctx,
                app,
                available,
                &[],
                egui::RawInput {
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: Default::default(),
                        },
                    ],
                    ..Default::default()
                },
            );
        }
    }

    fn run_picker_frame(
        ctx: &egui::Context,
        app: &mut Gui,
        raw_input: egui::RawInput,
    ) -> (Vec<String>, Vec<(String, Rect)>) {
        let mut input = raw_input;
        if input.screen_rect.is_none() {
            input.screen_rect = Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(980.0, 680.0)));
        }
        let mut output = ctx.run_ui(input, |ui| {
            let _ = ui;
            app.remote_folder_picker_window(ctx);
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

    fn click_picker_text(
        ctx: &egui::Context,
        app: &mut Gui,
        rects: &[(String, Rect)],
        label: &str,
    ) {
        let pos = rects
            .iter()
            .find(|(text, _)| text == label)
            .map(|(_, rect)| rect.center())
            .unwrap_or_else(|| panic!("missing picker text {label:?}"));
        for pressed in [true, false] {
            let _ = run_picker_frame(
                ctx,
                app,
                egui::RawInput {
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: Default::default(),
                        },
                    ],
                    ..Default::default()
                },
            );
        }
    }

    #[test]
    fn choose_folder_and_default_buttons_manage_remote_send_destination() {
        let (ctx, mut app) = new_transfers_app("room-pc");
        let (texts, rects) = run_transfers_frame(&ctx, &mut app, true, &[], Default::default());
        assert!(texts.iter().any(|t| t == "Save to"));
        assert!(texts.iter().any(|t| t == "Choose folder…"));
        assert!(
            !texts.iter().any(|t| t == "Default"),
            "Default reset button should stay hidden when already on host default"
        );

        // Clicking Choose folder… opens the remote destination picker modal.
        click_text(&ctx, &mut app, true, &rects, "Choose folder…");
        assert!(
            app.remote_folder_picker
                .as_ref()
                .is_some_and(|p| p.device == "room-pc"),
            "clicking Choose folder… should open the remote folder picker for room-pc"
        );
        app.remote_folder_picker = None;

        // Setting a custom destination displays it alongside the Default reset button.
        app.set_send_folder_for("room-pc", Some(r"D:\Backups".into()));
        let (texts, rects) = run_transfers_frame(&ctx, &mut app, true, &[], Default::default());
        assert!(texts.iter().any(|t| t == r"D:\Backups"));
        assert!(texts.iter().any(|t| t == "Default"));

        // Clicking Default clears the saved custom folder back to the host default.
        click_text(&ctx, &mut app, true, &rects, "Default");
        assert_eq!(app.send_folder_for("room-pc"), None);
    }

    #[test]
    fn remote_folder_picker_renders_drives_selects_subfolder_and_saves_destination() {
        let (ctx, mut app) = new_transfers_app("room-pc");
        let mut picker = RemoteFolderPicker::new("room-pc".into(), None);
        picker.list = Some(FolderList {
            path: r"D:\".into(),
            parent: None,
            folders: vec!["Backups".into(), "Games".into(), "Videos".into()],
            places: vec![
                r"C:\Users\wong".into(),
                r"C:\Users\wong\Downloads".into(),
                r"C:\".into(),
                r"D:\".into(),
                r"F:\".into(),
            ],
        });
        picker.typed = r"D:\".into();
        app.remote_folder_picker = Some(picker);

        let _ = run_picker_frame(&ctx, &mut app, Default::default());
        let (texts, rects) = run_picker_frame(&ctx, &mut app, Default::default());
        for expected in [
            "Choose folder on room-pc",
            "Home",
            "Downloads",
            "Drives",
            "C:",
            "D:",
            "F:",
            "Backups",
            "Games",
            "Save here",
            "Use host default",
        ] {
            assert!(
                texts.iter().any(|t| t == expected),
                "picker should show {expected:?}; got {texts:?}"
            );
        }

        // Single-clicking a subfolder highlights it and updates the primary confirm button.
        click_picker_text(&ctx, &mut app, &rects, "Backups");
        assert_eq!(
            app.remote_folder_picker
                .as_ref()
                .and_then(|p| p.selected_subfolder.as_deref()),
            Some("Backups")
        );
        let (texts, rects) = run_picker_frame(&ctx, &mut app, Default::default());
        assert!(
            texts.iter().any(|t| t == r"D:\Backups"),
            "destination preview should show highlighted subfolder; got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "Choose \"Backups\""),
            "primary button should name the selected subfolder; got {texts:?}"
        );

        // Clicking Choose "Backups" saves D:\Backups for room-pc and closes the dialog.
        click_picker_text(&ctx, &mut app, &rects, "Choose \"Backups\"");
        assert_eq!(app.send_folder_for("room-pc"), Some(r"D:\Backups"));
        assert!(app.remote_folder_picker.is_none());
    }

    #[test]
    fn remote_folder_picker_use_host_default_clears_saved_folder() {
        let (ctx, mut app) = new_transfers_app("room-pc");
        app.set_send_folder_for("room-pc", Some(r"D:\backup\garena games".into()));
        let mut picker = RemoteFolderPicker::new("room-pc".into(), None);
        picker.list = Some(FolderList {
            path: r"C:\Users\wong".into(),
            parent: Some(r"C:\Users".into()),
            folders: vec!["Desktop".into()],
            places: vec![r"C:\Users\wong".into()],
        });
        app.remote_folder_picker = Some(picker);

        let _ = run_picker_frame(&ctx, &mut app, Default::default());
        let (_, rects) = run_picker_frame(&ctx, &mut app, Default::default());
        click_picker_text(&ctx, &mut app, &rects, "Use host default");
        assert_eq!(app.send_folder_for("room-pc"), None);
        assert!(app.remote_folder_picker.is_none());
    }

    #[test]
    fn remote_folder_picker_falls_back_to_home_when_saved_folder_is_missing() {
        let (ctx, app) = new_transfers_app("room-pc");
        let mut picker =
            RemoteFolderPicker::new("room-pc".into(), Some(r"D:\backup\garena games".into()));
        picker.apply_result(
            Err(anyhow::anyhow!(
                r"cannot list D:\backup\garena games: The system cannot find the path specified."
            )),
            app.rt.handle(),
            &ctx,
            app.remote_port,
        );
        assert!(
            picker
                .fallback_notice
                .as_deref()
                .is_some_and(|n| n.contains(r"D:\backup\garena games")),
            "missing saved folder should set a fallback notice; got {:?}",
            picker.fallback_notice
        );
        assert!(
            picker.pending.is_some(),
            "missing saved folder should automatically kick off loading the host's home folder"
        );
        assert!(
            picker.error.is_none(),
            "fallback load should clear fatal error state"
        );
    }

    #[test]
    fn failed_transfer_row_shows_failed_once_and_offers_retry() {
        let (ctx, mut app) = new_transfers_app("room-pc");
        let err_msg = r"the host refused: there is no folder D:\backup\garena games";
        let status = super::super::Status {
            text: err_msg.into(),
            error: Some(err_msg.into()),
            transfer: Some(super::super::TransferStatus {
                remote: "room-pc".into(),
                destination: r"D:\backup\garena games".into(),
                file: "backup.zip".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        app.sessions.push(super::super::Session {
            id: 1,
            device: "room-pc".into(),
            mode: "File transfer",
            proc: super::super::Proc {
                child: None,
                stdin: None,
                status: std::sync::Arc::new(std::sync::Mutex::new(status)),
                exited: Some(err_msg.into()),
                stopped: false,
                label: String::new(),
                hears_quit: false,
            },
            retry_send: Some(super::super::RetrySend {
                target: "room-pc".into(),
                label: "room-pc".into(),
                paths: vec![PathBuf::from("/tmp/backup.zip")],
                replace: false,
            }),
        });

        let (texts, _) = run_transfers_frame(&ctx, &mut app, true, &[], Default::default());
        assert!(
            texts.iter().any(|t| t == "Failed"),
            "failed row should show concise Failed status; got {texts:?}"
        );
        let error_occurrences = texts
            .iter()
            .filter(|t| t.contains("there is no folder"))
            .count();
        assert_eq!(
            error_occurrences, 1,
            "error message should appear once instead of duplicated; got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "Retry"),
            "failed outgoing transfer should offer Retry; got {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "Dismiss"));
    }

    #[test]
    fn detailed_layout_shows_choose_folder_and_default_buttons() {
        let (ctx, mut app) = new_transfers_app("room-pc");
        app.transfers_layout = TransfersLayout::Detailed;
        app.set_send_folder_for("room-pc", Some(r"D:\Backups".into()));

        let (texts, rects) = run_transfers_frame(&ctx, &mut app, true, &[], Default::default());
        assert!(texts.iter().any(|t| t == r"D:\Backups"));
        assert!(texts.iter().any(|t| t == "Choose folder…"));
        assert!(texts.iter().any(|t| t == "Default"));

        click_text(&ctx, &mut app, true, &rects, "Default");
        assert_eq!(app.send_folder_for("room-pc"), None);
    }

    #[test]
    fn send_folder_lookup_is_case_insensitive_and_deduplicates_keys() {
        let (_, mut app) = new_transfers_app("room-pc");
        app.set_send_folder_for("Room-PC", Some("/srv/uploads".into()));
        assert_eq!(app.send_folder_for("room-pc"), Some("/srv/uploads"));
        assert_eq!(app.send_folder_for("ROOM-PC"), Some("/srv/uploads"));

        app.set_send_folder_for("room-pc", Some("/srv/other".into()));
        assert_eq!(app.send_folders.len(), 1);
        assert_eq!(app.send_folder_for("Room-PC"), Some("/srv/other"));

        app.set_send_folder_for("ROOM-PC", None);
        assert!(app.send_folders.is_empty());
        assert_eq!(app.send_folder_for("room-pc"), None);
    }
}
