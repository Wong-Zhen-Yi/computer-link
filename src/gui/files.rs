//! Browse both computers, copy selected items, and follow transfer activity.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Layout, Margin, Rect, RichText, Sense,
    Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};
use tokio::sync::oneshot;

use super::widgets::{self, Button, Icon, Kind};
use super::{Gui, TransferStatus, format_speed_limit_arg, open_in_file_manager, theme};
use crate::proto::{FolderDates, FolderList, RemoteFile};

type DirResult = Result<crate::transfer::DirectoryListing>;

/// Blue-tinted row fill matching the Variant C selection highlight (`#22324d`).
const SELECTED_FILL: Color32 = Color32::from_rgb(34, 50, 77);
const FILE_ROW_HEIGHT: f32 = 27.0;
const PANE_GAP: f32 = 10.0;
const STACK_BELOW: f32 = 560.0;
const ACTIVITY_ROW_HEIGHT: f32 = 111.0;
const SPEED_PRESETS_MBPS: &[f64] = &[5.0, 10.0, 25.0, 50.0, 100.0];

#[derive(Clone)]
struct PaneEntry {
    name: String,
    is_dir: bool,
    bytes: u64,
    modified: i64,
}

impl PaneEntry {
    fn file_type(&self) -> &str {
        if self.is_dir {
            "Folder"
        } else {
            std::path::Path::new(&self.name)
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("File")
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Column {
    #[default]
    Name,
    Type,
    Size,
    Modified,
}

impl Column {
    const ALL: [Self; 4] = [Self::Name, Self::Type, Self::Size, Self::Modified];

    fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Type => "Type",
            Self::Size => "Size",
            Self::Modified => "Date modified",
        }
    }
}

#[derive(Default)]
struct Navigation {
    path: Option<String>,
    history_position: Option<usize>,
}

impl Navigation {
    fn to(path: Option<String>) -> Self {
        Self {
            path,
            history_position: None,
        }
    }
}

#[derive(Default)]
struct PaneState {
    list: Option<FolderList>,
    files: Vec<RemoteFile>,
    dates: FolderDates,
    selected: BTreeSet<String>,
    last_clicked: Option<usize>,
    error: Option<String>,
    editing_path: bool,
    typed: String,
    history: Vec<String>,
    history_position: usize,
    sort: Column,
    descending: bool,
}

impl PaneState {
    fn entries(&self) -> Vec<PaneEntry> {
        let mut out = Vec::new();
        if let Some(list) = &self.list {
            for (i, folder) in list.folders.iter().enumerate() {
                out.push(PaneEntry {
                    name: folder.clone(),
                    is_dir: true,
                    bytes: 0,
                    modified: self.dates.folders.get(i).copied().unwrap_or_default(),
                });
            }
        }
        for (i, file) in self.files.iter().enumerate() {
            out.push(PaneEntry {
                name: file.name.clone(),
                is_dir: false,
                bytes: file.bytes,
                modified: self.dates.files.get(i).copied().unwrap_or_default(),
            });
        }
        out.sort_by(|a, b| {
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                let order = match self.sort {
                    Column::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                    Column::Type => a
                        .file_type()
                        .to_lowercase()
                        .cmp(&b.file_type().to_lowercase()),
                    Column::Size => a.bytes.cmp(&b.bytes),
                    Column::Modified => a.modified.cmp(&b.modified),
                };
                if self.descending {
                    order.reverse()
                } else {
                    order
                }
            })
        });
        out
    }

    fn sort_by(&mut self, column: Column) {
        self.descending = self.sort == column && !self.descending;
        self.sort = column;
        self.last_clicked = None;
    }

    fn record_location(&mut self, path: &str, position: Option<usize>) {
        if let Some(position) = position {
            self.history_position = position;
            self.history[position] = path.to_owned();
        } else if self
            .history
            .get(self.history_position)
            .is_none_or(|current| current != path)
        {
            self.history.truncate(self.history_position + 1);
            self.history.push(path.to_owned());
            self.history_position = self.history.len() - 1;
        }
    }

    fn step(&self, offset: isize) -> Option<Navigation> {
        let position = self.history_position.checked_add_signed(offset)?;
        Some(Navigation {
            path: Some(self.history.get(position)?.clone()),
            history_position: Some(position),
        })
    }

    fn apply_listing(&mut self, result: DirResult, nav: Navigation) {
        self.editing_path = false;
        match result {
            Ok((list, files, dates)) => {
                if self.current_path() != Some(&list.path) {
                    self.selected.clear();
                } else {
                    self.selected.retain(|name| {
                        list.folders.contains(name)
                            || files.files.iter().any(|file| &file.name == name)
                    });
                }
                self.last_clicked = None;
                self.record_location(&list.path, nav.history_position);
                self.typed.clone_from(&list.path);
                self.list = Some(list);
                self.files = files.files;
                self.dates = dates;
                self.error = None;
            }
            Err(error) => self.error = Some(format!("{error:#}")),
        }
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
    nav: Option<Navigation>,
    transfer_selected: bool,
}

/// Background folder audit message for the two open folders.
enum FolderAuditEvent {
    Progress(crate::sync::FolderSyncProgress),
    Done(Box<Result<crate::sync::FolderSyncAudit>>),
}

struct FolderAuditTask {
    local: String,
    remote: String,
    compare_mode: crate::sync::FolderCompareMode,
    progress: crate::sync::FolderSyncProgress,
    rx: tokio::sync::mpsc::UnboundedReceiver<FolderAuditEvent>,
    handle: tokio::task::AbortHandle,
}

impl Drop for FolderAuditTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

struct FolderAuditResult {
    local: String,
    remote: String,
    outcome: Result<crate::sync::FolderSyncAudit, String>,
}

/// Background 1-to-1 sync execution message for the two open folders.
enum FolderSyncApplyEvent {
    Progress(crate::sync::FolderSyncProgress),
    Done(Box<Result<crate::sync::FolderSyncReport>>),
}

struct FolderSyncApplyTask {
    local: String,
    remote: String,
    compare_mode: crate::sync::FolderCompareMode,
    progress: crate::sync::FolderSyncProgress,
    rx: tokio::sync::mpsc::UnboundedReceiver<FolderSyncApplyEvent>,
    handle: tokio::task::AbortHandle,
}

impl Drop for FolderSyncApplyTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

struct SyncLastSummary {
    local: String,
    remote: String,
    text: String,
    failed: Vec<String>,
}

/// State for the split two-pane file browser.
pub(super) struct TwoPaneBrowser {
    pub(super) device: String,
    local: PaneState,
    remote: PaneState,
    remote_pending: Option<(Navigation, oneshot::Receiver<DirResult>)>,
    /// Silent background refresh of the remote folder (updates newly mounted
    /// drives and files without showing the loading spinner).
    remote_bg_refresh: Option<(String, oneshot::Receiver<DirResult>)>,
    /// Last time local mounted drives were checked for hot-plugged volumes.
    last_local_drive_poll: Option<Instant>,
    /// Last time a silent remote refresh was started.
    last_remote_drive_poll: Option<Instant>,
    /// Last observed local mounted drive paths.
    known_local_drives: Vec<String>,
    /// Whether the window was focused on the previous frame.
    was_focused: bool,
    /// IDs of finished transfer sessions already observed, so dismissing
    /// completed rows never breaks auto-refresh for later transfers.
    seen_finished_transfers: BTreeSet<u64>,
    /// Whether the 1-to-1 Sync dialog is currently open.
    sync_dialog_open: bool,
    /// Whether to remove numbered double sends (`name (1).ext`) when syncing.
    sync_clean_double_sends: bool,
    /// Whether two-pane folder sync compares only relative paths and byte sizes
    /// (skipping timestamps and content hashes). Enabled by default.
    sync_fast_names_and_sizes: bool,
    /// Conflict resolution rule for two-way merge.
    sync_merge_conflict: crate::sync::MergeConflict,
    /// In-flight recursive folder audit.
    sync_audit_task: Option<FolderAuditTask>,
    /// Most recent recursive folder audit for the currently open folders.
    sync_audit_result: Option<FolderAuditResult>,
    /// Reusable SHA-256 comparison cache for the currently open folder pair.
    sync_cache: Option<(String, String, crate::sync::FolderSyncCache)>,
    /// In-flight 1-to-1 sync execution.
    sync_apply_task: Option<FolderSyncApplyTask>,
    /// Summary of the most recent completed sync action in these folders.
    sync_last_summary: Option<SyncLastSummary>,
}

impl TwoPaneBrowser {
    fn new(device: String) -> Self {
        let now = Instant::now();
        let known_local_drives = crate::transfer::mounted_drives()
            .into_iter()
            .map(|p| p.display().to_string())
            .collect();
        Self {
            device,
            local: PaneState::default(),
            remote: PaneState::default(),
            remote_pending: None,
            remote_bg_refresh: None,
            last_local_drive_poll: Some(now),
            last_remote_drive_poll: Some(now),
            known_local_drives,
            was_focused: true,
            seen_finished_transfers: BTreeSet::new(),
            sync_dialog_open: false,
            sync_clean_double_sends: true,
            sync_fast_names_and_sizes: true,
            sync_merge_conflict: crate::sync::MergeConflict::Newer,
            sync_audit_task: None,
            sync_audit_result: None,
            sync_cache: None,
            sync_apply_task: None,
            sync_last_summary: None,
        }
    }

    fn clear_sync(&mut self) {
        self.sync_dialog_open = false;
        self.sync_audit_task = None;
        self.sync_audit_result = None;
        self.sync_cache = None;
        self.sync_apply_task = None;
        self.sync_last_summary = None;
    }

    fn load_local(&mut self, nav: Navigation) {
        self.clear_sync();
        self.local
            .apply_listing(crate::transfer::list_dir(nav.path.as_deref()), nav);
    }

    pub(super) fn remote_path(&self) -> Option<&str> {
        self.remote.current_path()
    }

    fn current_audit(&self) -> Option<&Result<crate::sync::FolderSyncAudit, String>> {
        let res = self.sync_audit_result.as_ref()?;
        (self.local.current_path() == Some(res.local.as_str())
            && self.remote.current_path() == Some(res.remote.as_str()))
        .then_some(&res.outcome)
    }

    fn current_sync_cache(&self) -> Option<&crate::sync::FolderSyncCache> {
        let (local, remote, cache) = self.sync_cache.as_ref()?;
        (self.local.current_path() == Some(local.as_str())
            && self.remote.current_path() == Some(remote.as_str()))
        .then_some(cache)
    }

    fn sync_compare_mode(&self) -> crate::sync::FolderCompareMode {
        if self.sync_fast_names_and_sizes {
            crate::sync::FolderCompareMode::NamesAndSizes
        } else {
            crate::sync::FolderCompareMode::Standard
        }
    }

    fn apply_compare_mode(&self) -> crate::sync::FolderCompareMode {
        match self.current_audit() {
            Some(Ok(audit))
                if audit.compare_mode == crate::sync::FolderCompareMode::DeepHash
                    || !audit.content_mismatch.is_empty() =>
            {
                crate::sync::FolderCompareMode::Standard
            }
            _ => self.sync_compare_mode(),
        }
    }

    fn current_sync_summary(&self) -> Option<&SyncLastSummary> {
        let sum = self.sync_last_summary.as_ref()?;
        (self.local.current_path() == Some(sum.local.as_str())
            && self.remote.current_path() == Some(sum.remote.as_str()))
        .then_some(sum)
    }

    /// Polls background audit and sync tasks. Returns `true` when a sync
    /// execution finished and both panes should refresh their listings.
    fn poll_sync(&mut self) -> (bool, Option<String>) {
        let mut audit_done: Option<(String, String, Result<crate::sync::FolderSyncAudit, String>)> =
            None;
        let mut audit_closed = false;
        if let Some(task) = &mut self.sync_audit_task {
            loop {
                match task.rx.try_recv() {
                    Ok(FolderAuditEvent::Progress(progress)) => {
                        task.progress = progress;
                    }
                    Ok(FolderAuditEvent::Done(result)) => {
                        audit_done = Some((
                            task.local.clone(),
                            task.remote.clone(),
                            (*result).map_err(|e| format!("{e:#}")),
                        ));
                        break;
                    }
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        audit_closed = true;
                        break;
                    }
                }
            }
        }
        if let Some((local, remote, outcome)) = audit_done {
            self.sync_audit_task = None;
            if self.local.current_path() == Some(local.as_str())
                && self.remote.current_path() == Some(remote.as_str())
            {
                if let Ok(audit) = &outcome {
                    self.sync_cache = Some((local.clone(), remote.clone(), audit.cache.clone()));
                }
                self.sync_audit_result = Some(FolderAuditResult {
                    local,
                    remote,
                    outcome,
                });
            }
        } else if audit_closed {
            self.sync_audit_task = None;
        }

        let mut apply_done: Option<(
            String,
            String,
            Result<crate::sync::FolderSyncReport, String>,
        )> = None;
        let mut apply_closed = false;
        if let Some(task) = &mut self.sync_apply_task {
            loop {
                match task.rx.try_recv() {
                    Ok(FolderSyncApplyEvent::Progress(progress)) => {
                        task.progress = progress;
                    }
                    Ok(FolderSyncApplyEvent::Done(result)) => {
                        apply_done = Some((
                            task.local.clone(),
                            task.remote.clone(),
                            (*result).map_err(|e| format!("{e:#}")),
                        ));
                        break;
                    }
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        apply_closed = true;
                        break;
                    }
                }
            }
        }
        let mut refresh_panes = false;
        let mut notice = None;
        if let Some((local, remote, outcome)) = apply_done {
            self.sync_apply_task = None;
            let same_folders = self.local.current_path() == Some(local.as_str())
                && self.remote.current_path() == Some(remote.as_str());
            match outcome {
                Ok(report) => {
                    if same_folders {
                        self.sync_cache =
                            Some((local.clone(), remote.clone(), report.audit.cache.clone()));
                        let summary_text = format_sync_summary(&report);
                        self.sync_last_summary = Some(SyncLastSummary {
                            local: local.clone(),
                            remote: remote.clone(),
                            text: summary_text,
                            failed: report.failed,
                        });
                        self.sync_audit_result = Some(FolderAuditResult {
                            local,
                            remote,
                            outcome: Ok(report.audit),
                        });
                        refresh_panes = true;
                    }
                }
                Err(err) => {
                    if same_folders {
                        self.sync_last_summary = Some(SyncLastSummary {
                            local,
                            remote,
                            text: String::new(),
                            failed: vec![err.clone()],
                        });
                    }
                    notice = Some(format!("Sync failed: {err}"));
                }
            }
        } else if apply_closed {
            self.sync_apply_task = None;
        }

        (refresh_panes, notice)
    }
}

impl Gui {
    /// Opens the split file browser for `device`.
    pub(super) fn open_two_pane(&mut self, ctx: &egui::Context, device: String) {
        let mut browser = TwoPaneBrowser::new(device.clone());
        browser.load_local(Navigation::default());
        browser.seen_finished_transfers = self.finished_transfer_ids();
        let remote_start = self.send_folders.get(&device).cloned();
        self.two_pane = Some(browser);
        self.load_two_pane_remote(ctx, Navigation::to(remote_start));
    }

    fn finished_transfer_ids(&mut self) -> BTreeSet<u64> {
        let mut ids = BTreeSet::new();
        for s in &mut self.sessions {
            if s.is_transfer() && !s.proc.running() {
                ids.insert(s.id);
            }
        }
        ids
    }

    fn load_two_pane_remote(&mut self, ctx: &egui::Context, nav: Navigation) {
        self.load_two_pane_remote_inner(ctx, nav, true);
    }

    fn load_two_pane_remote_inner(
        &mut self,
        ctx: &egui::Context,
        nav: Navigation,
        clear_sync: bool,
    ) {
        let Some(browser) = &mut self.two_pane else {
            return;
        };
        if clear_sync {
            browser.clear_sync();
        }
        browser.remote.editing_path = false;
        browser.remote_bg_refresh = None;
        browser.last_remote_drive_poll = Some(Instant::now());
        let (done, pending) = oneshot::channel();
        let path = nav.path.clone();
        browser.remote_pending = Some((nav, pending));
        let device = browser.device.clone();
        let port = self.remote_port;
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let _ = done.send(crate::transfer::remote_dir_with_dates(&device, port, path).await);
            ctx.request_repaint();
        });
    }

    fn start_remote_bg_refresh(&mut self, ctx: &egui::Context, path: String) {
        let Some(browser) = &mut self.two_pane else {
            return;
        };
        let (done, pending) = oneshot::channel();
        browser.remote_bg_refresh = Some((path.clone(), pending));
        let device = browser.device.clone();
        let port = self.remote_port;
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let _ =
                done.send(crate::transfer::remote_dir_with_dates(&device, port, Some(path)).await);
            ctx.request_repaint();
        });
    }

    fn refresh_panes_after_sync(&mut self, ctx: &egui::Context) {
        let mut remote_path = None;
        if let Some(browser) = &mut self.two_pane {
            let local_cur = browser.local.current_path().map(str::to_owned);
            remote_path = browser.remote.current_path().map(str::to_owned);
            let nav = Navigation::to(local_cur);
            browser
                .local
                .apply_listing(crate::transfer::list_dir(nav.path.as_deref()), nav);
        }
        if let Some(path) = remote_path {
            self.load_two_pane_remote_inner(ctx, Navigation::to(Some(path)), false);
        }
    }

    fn start_folder_audit(
        &mut self,
        ctx: &egui::Context,
        compare_mode: crate::sync::FolderCompareMode,
    ) {
        let Some(browser) = &self.two_pane else {
            return;
        };
        let (Some(local), Some(remote)) = (
            browser.local.current_path().map(str::to_owned),
            browser.remote.current_path().map(str::to_owned),
        ) else {
            return;
        };
        let prior_cache = if compare_mode == crate::sync::FolderCompareMode::DeepHash {
            None
        } else {
            browser.current_sync_cache().cloned()
        };
        let device = browser.device.clone();
        let route = self.route_to(&device);
        let port = self.remote_port;
        let local_path = PathBuf::from(&local);
        let remote_path = remote.clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = ctx.clone();
        let handle = self
            .rt
            .spawn(async move {
                let tx_progress = tx.clone();
                let ctx_progress = ctx.clone();
                let result = crate::sync::audit_folders(
                    &device,
                    port,
                    route,
                    &local_path,
                    &remote_path,
                    compare_mode,
                    prior_cache,
                    move |progress| {
                        let _ = tx_progress.send(FolderAuditEvent::Progress(progress));
                        ctx_progress.request_repaint();
                    },
                )
                .await;
                if let Err(e) = &result {
                    log::warn!("folder sync audit failed for {device}: {e:#}");
                }
                let _ = tx.send(FolderAuditEvent::Done(Box::new(result)));
                ctx.request_repaint();
            })
            .abort_handle();
        if let Some(browser) = &mut self.two_pane {
            browser.sync_audit_result = None;
            browser.sync_last_summary = None;
            browser.sync_audit_task = Some(FolderAuditTask {
                local,
                remote,
                compare_mode,
                progress: crate::sync::FolderSyncProgress {
                    stage: "Listing folders…".to_owned(),
                    done: 0,
                    total: 0,
                },
                rx,
                handle,
            });
        }
    }

    fn start_folder_sync_apply(&mut self, ctx: &egui::Context, mode: crate::sync::FolderSyncMode) {
        let Some(browser) = &self.two_pane else {
            return;
        };
        let (Some(local), Some(remote)) = (
            browser.local.current_path().map(str::to_owned),
            browser.remote.current_path().map(str::to_owned),
        ) else {
            return;
        };
        let compare_mode = browser.apply_compare_mode();
        let force_copy: Vec<String> = match browser.current_audit() {
            Some(Ok(audit)) if compare_mode != crate::sync::FolderCompareMode::NamesAndSizes => {
                audit.content_mismatch.clone()
            }
            _ => Vec::new(),
        };
        let prior_cache = browser.current_sync_cache().cloned();
        let device = browser.device.clone();
        let route = self.route_to(&device);
        let port = self.remote_port;
        let local_path = PathBuf::from(&local);
        let remote_path = remote.clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = ctx.clone();
        let handle = self
            .rt
            .spawn(async move {
                let tx_progress = tx.clone();
                let ctx_progress = ctx.clone();
                let result = crate::sync::sync_folders_1to1(
                    &device,
                    port,
                    route,
                    &local_path,
                    &remote_path,
                    mode,
                    compare_mode,
                    &force_copy,
                    prior_cache,
                    move |progress| {
                        let _ = tx_progress.send(FolderSyncApplyEvent::Progress(progress));
                        ctx_progress.request_repaint();
                    },
                )
                .await;
                if let Err(e) = &result {
                    log::warn!("folder 1-to-1 sync failed for {device}: {e:#}");
                }
                let _ = tx.send(FolderSyncApplyEvent::Done(Box::new(result)));
                ctx.request_repaint();
            })
            .abort_handle();
        if let Some(browser) = &mut self.two_pane {
            browser.sync_audit_task = None;
            browser.sync_last_summary = None;
            browser.sync_apply_task = Some(FolderSyncApplyTask {
                local,
                remote,
                compare_mode,
                progress: crate::sync::FolderSyncProgress {
                    stage: "Starting sync…".to_owned(),
                    done: 0,
                    total: 0,
                },
                rx,
                handle,
            });
        }
    }

    /// Renders the split file browser inside the central panel.
    pub(super) fn show_two_pane(&mut self, ui: &mut Ui, me: &str) {
        let sync_dialog_open = self.two_pane.as_ref().is_some_and(|b| b.sync_dialog_open);
        if !sync_dialog_open && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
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

        if let Some(browser) = &mut self.two_pane
            && let Some((_, pending)) = &mut browser.remote_pending
        {
            let result = match pending.try_recv() {
                Ok(result) => Some(result),
                Err(oneshot::error::TryRecvError::Closed) => {
                    Some(Err(anyhow::anyhow!("Could not read the remote folder")))
                }
                Err(oneshot::error::TryRecvError::Empty) => None,
            };
            if let Some(result) = result
                && let Some((nav, _)) = browser.remote_pending.take()
            {
                browser.remote.apply_listing(result, nav);
            }
        }

        // Apply any finished silent background refresh of the remote folder.
        if let Some(browser) = &mut self.two_pane
            && let Some((_, pending)) = &mut browser.remote_bg_refresh
        {
            match pending.try_recv() {
                Ok(result) => {
                    if let Some((expected, _)) = browser.remote_bg_refresh.take()
                        && let Ok(listing) = result
                        && !browser.remote.editing_path
                        && browser.remote.current_path() == Some(expected.as_str())
                    {
                        browser
                            .remote
                            .apply_listing(Ok(listing), Navigation::to(Some(expected)));
                    }
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    browser.remote_bg_refresh = None;
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }

        // Auto-detect newly mounted or removed volumes on both computers
        // (e.g., unlocking a BitLocker drive or plugging in external storage).
        let focused = ui.input(|i| i.viewport().focused).unwrap_or(true);
        let mut bg_remote_path = None;
        if let Some(browser) = &mut self.two_pane {
            let regained_focus = focused && !browser.was_focused;
            browser.was_focused = focused;
            let now = Instant::now();

            let poll_local = regained_focus
                || browser
                    .last_local_drive_poll
                    .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(2));
            if poll_local && !browser.local.editing_path {
                browser.last_local_drive_poll = Some(now);
                let current_drives: Vec<String> = crate::transfer::mounted_drives()
                    .into_iter()
                    .map(|p| p.display().to_string())
                    .collect();
                if current_drives != browser.known_local_drives {
                    browser.known_local_drives = current_drives;
                    if let Some(cur) = browser.local.current_path().map(str::to_owned) {
                        let nav = Navigation::to(Some(cur));
                        browser
                            .local
                            .apply_listing(crate::transfer::list_dir(nav.path.as_deref()), nav);
                    }
                }
            }

            let poll_remote = regained_focus
                || browser
                    .last_remote_drive_poll
                    .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(5));
            if poll_remote
                && browser.remote_pending.is_none()
                && browser.remote_bg_refresh.is_none()
                && !browser.remote.editing_path
                && !browser.sync_dialog_open
                && let Some(cur) = browser.remote.current_path().map(str::to_owned)
            {
                browser.last_remote_drive_poll = Some(now);
                bg_remote_path = Some(cur);
            }
        }
        if let Some(path) = bg_remote_path {
            self.start_remote_bg_refresh(ui.ctx(), path);
        }
        ui.ctx().request_repaint_after(Duration::from_secs(2));

        let (refresh_after_sync, sync_notice) = self
            .two_pane
            .as_mut()
            .map_or((false, None), TwoPaneBrowser::poll_sync);
        if let Some(msg) = sync_notice {
            self.notice = Some(msg);
        }
        if refresh_after_sync {
            self.refresh_panes_after_sync(ui.ctx());
        }

        // Auto-refresh both panes whenever any transfer session finishes.
        let finished_ids = self.finished_transfer_ids();
        let mut auto_refresh_remote = None;
        if let Some(browser) = &mut self.two_pane
            && browser.remote_pending.is_none()
            && finished_ids
                .iter()
                .any(|id| !browser.seen_finished_transfers.contains(id))
        {
            browser.seen_finished_transfers.extend(finished_ids);
            let local_cur = browser.local.current_path().map(str::to_owned);
            browser.load_local(Navigation::to(local_cur));
            auto_refresh_remote = browser.remote.current_path().map(str::to_owned);
        }
        if let Some(path) = auto_refresh_remote {
            self.load_two_pane_remote(ui.ctx(), Navigation::to(Some(path)));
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
        let mut local_nav = None;
        let mut remote_nav = None;
        let mut send_selected = false;
        let mut get_selected = false;
        let mut open_sync_dialog = false;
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
                RichText::new("File transfers")
                    .font(theme::semibold(15.0))
                    .color(theme::TEXT),
            );
            if let Some(cmp) = comparison {
                let audit_progress = self
                    .two_pane
                    .as_ref()
                    .and_then(|b| b.sync_audit_task.as_ref().map(|t| t.progress.clone()));
                let apply_progress = self
                    .two_pane
                    .as_ref()
                    .and_then(|b| b.sync_apply_task.as_ref().map(|t| t.progress.clone()));
                let audit_outcome = self
                    .two_pane
                    .as_ref()
                    .and_then(TwoPaneBrowser::current_audit);
                let remote_loading = self
                    .two_pane
                    .as_ref()
                    .is_some_and(|b| b.remote_pending.is_some());

                if let Some(progress) = apply_progress {
                    let label = format_progress_pill(&progress);
                    widgets::pill(ui, &label, theme::ACCENT, theme::ACCENT_SOFT)
                        .on_hover_text("Syncing both folders 1-to-1");
                } else if let Some(progress) = audit_progress {
                    let label = format_progress_pill(&progress);
                    widgets::pill(ui, &label, theme::ACCENT, theme::ACCENT_SOFT).on_hover_text(
                        "Checking every file by SHA-256 and scanning for extras or double sends",
                    );
                } else if let Some(outcome) = audit_outcome {
                    let (label, fg, bg, tip) = format_audit_pill(outcome, me, &device);
                    widgets::pill(ui, &label, fg, bg).on_hover_text(tip);
                } else {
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
                        "Quick folder comparison between {me} and {device} (names and sizes):\n\
                         • {} already in both (same size)\n\
                         • {} in both with different size\n\
                         • {} only on {me}\n\
                         • {} only on {device}\n\
                         Click Sync to check all files by SHA-256, find extras or double sends, \
                         and sync folders 1-to-1.",
                        cmp.matched, cmp.diff_size, cmp.only_local, cmp.only_remote
                    );
                    widgets::pill(ui, &label, fg, bg).on_hover_text(tip);
                }

                let synced_now = matches!(audit_outcome, Some(Ok(a)) if a.is_synced());
                let sync_kind = if synced_now {
                    Kind::Outline
                } else {
                    Kind::Primary
                };
                if ui
                    .add_enabled(
                        !remote_loading,
                        Button::new("Sync")
                            .icon(Icon::Refresh)
                            .kind(sync_kind)
                            .height(26.0),
                    )
                    .on_hover_text(
                        "Check every file by SHA-256, find extras and double sends, and resolve \
                         all differences so both folders are synced 1-to-1",
                    )
                    .clicked()
                {
                    open_sync_dialog = true;
                }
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
            46.0 + transfer_count.min(2) as f32 * ACTIVITY_ROW_HEIGHT
        };
        let queue_height = queue_height.min((ui.available_height() * 0.45).max(82.0));
        let panes_view_height = (ui.available_height() - queue_height - 12.0).max(80.0);
        let panes_height = panes_view_height.max(285.0);
        if let Some(browser) = &mut self.two_pane {
            let remote_loading = browser.remote_pending.is_some();
            let local_dest = browser.local.current_path().map(str::to_owned);
            let remote_dest = browser.remote.current_path().map(str::to_owned);
            let local_free = local_dest
                .as_deref()
                .and_then(|p| crate::transfer::available_space(std::path::Path::new(p)));
            let stacked = total_width < STACK_BELOW;
            let pane_height = if stacked { 300.0 } else { panes_height };
            let mut panes = |ui: &mut Ui| {
                let width = ui.available_width();
                let pane_width = if stacked {
                    width
                } else {
                    (width - PANE_GAP) / 2.0
                };
                let local_action = ui
                    .allocate_ui_with_layout(
                        vec2(pane_width, pane_height),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.set_max_width(pane_width);
                            show_pane(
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
                                remote_dest.as_deref(),
                                !remote_loading,
                                local_free,
                                pane_height,
                            )
                        },
                    )
                    .inner;
                if stacked {
                    ui.add_space(PANE_GAP);
                }
                let remote_action = ui
                    .allocate_ui_with_layout(
                        vec2(pane_width, pane_height),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.set_max_width(pane_width);
                            show_pane(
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
                                local_dest.as_deref(),
                                !remote_loading,
                                None,
                                pane_height,
                            )
                        },
                    )
                    .inner;
                local_nav = local_action.nav;
                send_selected = local_action.transfer_selected;
                remote_nav = remote_action.nav;
                get_selected = remote_action.transfer_selected;
            };
            let mut render = |ui: &mut Ui| {
                if stacked {
                    panes(ui);
                } else {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = PANE_GAP;
                        panes(ui);
                    });
                }
            };
            if stacked || panes_view_height < panes_height {
                egui::ScrollArea::vertical()
                    .id_salt("split_file_panes")
                    .max_height(panes_view_height)
                    .show(ui, render);
            } else {
                render(ui);
            }
        }

        ui.add_space(12.0);

        widgets::card(ui, Some(queue_height), |ui| {
            let running_count = self
                .sessions
                .iter_mut()
                .filter_map(|s| s.is_transfer().then(|| s.proc.running()))
                .filter(|running| *running)
                .count();
            widgets::card_header(
                ui,
                None,
                "Transfer activity",
                |ui| {
                    speed_limit_button(
                        ui,
                        &mut self.transfer_speed_limit_mbps,
                        &mut self.speed_limit_input,
                    )
                },
                |ui| {
                    if running_count > 0 {
                        ui.label(
                            RichText::new(format!("{running_count} active"))
                                .small()
                                .color(theme::MUTED),
                        );
                    }
                },
            );

            if transfer_count == 0 {
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(
                                "Select items on either computer, then click Send or Get.",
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
                            let (dismiss, show_dir) = queue_session_row(ui, session, me);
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
            browser.load_local(path);
        }
        if let Some(path) = remote_nav {
            self.load_two_pane_remote(ui.ctx(), path);
        }
        if open_sync_dialog {
            let need_audit = self.two_pane.as_ref().is_some_and(|b| {
                b.sync_audit_task.is_none()
                    && b.sync_apply_task.is_none()
                    && b.current_audit().is_none()
            });
            if let Some(browser) = &mut self.two_pane {
                browser.sync_dialog_open = true;
            }
            if need_audit {
                let mode = self
                    .two_pane
                    .as_ref()
                    .map_or(crate::sync::FolderCompareMode::NamesAndSizes, |b| {
                        b.sync_compare_mode()
                    });
                self.start_folder_audit(ui.ctx(), mode);
            }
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
            if self.send_paths_to_replace(ui.ctx(), target.clone(), target, paths, Some(remote_dir))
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
            if self.get_files_replace(ui.ctx(), target, remote_paths, Some(local_dir))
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
            return;
        }
        if self.two_pane.as_ref().is_some_and(|b| b.sync_dialog_open) {
            self.show_sync_dialog(ui.ctx(), me);
        }
    }

    fn show_sync_dialog(&mut self, ctx: &egui::Context, me: &str) {
        let mut close_dialog = false;
        let mut start_audit: Option<crate::sync::FolderCompareMode> = None;
        let mut apply_mode: Option<crate::sync::FolderSyncMode> = None;

        let Some(browser) = &mut self.two_pane else {
            return;
        };
        let device = browser.device.clone();
        let local_path = browser.local.current_path().unwrap_or("").to_owned();
        let remote_path = browser.remote.current_path().unwrap_or("").to_owned();
        let busy_apply = browser.sync_apply_task.is_some();
        let busy_audit = browser.sync_audit_task.is_some();
        let closable = !busy_apply;

        let (header_close, dismissed) = widgets::dialog(ctx, "two_pane_sync", 520.0, |ui| {
            let header_close = widgets::dialog_header(ui, "Sync folders 1-to-1", closable);

            // Folder pair paths
            egui::Frame::new()
                .fill(theme::RAISED)
                .stroke(Stroke::new(1.0, theme::LINE))
                .corner_radius(8.0)
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 3.0;
                    for (who, path) in [
                        (me, local_path.as_str()),
                        (device.as_str(), remote_path.as_str()),
                    ] {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("{who}:"))
                                    .font(theme::semibold(12.0))
                                    .color(theme::MUTED),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(path)
                                        .font(theme::mono(11.5))
                                        .color(theme::TEXT),
                                )
                                .truncate(),
                            )
                            .on_hover_text(path);
                        });
                    }
                });

            ui.add_space(4.0);

            if let Some(task) = &browser.sync_apply_task {
                let p = &task.progress;
                ui.label(
                    RichText::new(format_progress_pill(p))
                        .font(theme::semibold(13.0))
                        .color(theme::ACCENT),
                );
                if let Some(pct) = (p.done * 100).checked_div(p.total) {
                    paint_progress_bar(ui, pct.min(100) as u8, theme::ACCENT);
                }
                let detail = if task.compare_mode == crate::sync::FolderCompareMode::NamesAndSizes {
                    "Updating files and checking both folders by name and size…"
                } else {
                    "Updating files and verifying both folders…"
                };
                ui.label(RichText::new(detail).small().color(theme::MUTED));
                return header_close;
            }

            let mut fast_sync = browser.sync_fast_names_and_sizes;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.checkbox(&mut fast_sync, "Fast sync (names and sizes)")
                    .on_hover_text(
                        "Compare only relative paths and byte sizes; ignores modification \
                         timestamps and content hashes. Same-size edits are skipped.",
                    );
                ui.label(
                    RichText::new("Ignores timestamps & hashes — same-size edits are skipped")
                        .small()
                        .color(theme::MUTED),
                );
            });
            if fast_sync != browser.sync_fast_names_and_sizes {
                browser.sync_fast_names_and_sizes = fast_sync;
                start_audit = Some(browser.sync_compare_mode());
            }
            ui.add_space(2.0);

            if let Some(task) = &browser.sync_audit_task {
                let p = &task.progress;
                ui.label(
                    RichText::new(format_progress_pill(p))
                        .font(theme::semibold(13.0))
                        .color(theme::ACCENT),
                );
                if let Some(pct) = (p.done * 100).checked_div(p.total) {
                    paint_progress_bar(ui, pct.min(100) as u8, theme::ACCENT);
                }
                let scan_detail = match task.compare_mode {
                    crate::sync::FolderCompareMode::NamesAndSizes => {
                        "Scanning both folders by name and size…"
                    }
                    crate::sync::FolderCompareMode::DeepHash => {
                        "Hashing every same-sized file on both sides by SHA-256…"
                    }
                    crate::sync::FolderCompareMode::Standard => {
                        "Scanning both folders for differences, extras, and double sends…"
                    }
                };
                ui.label(RichText::new(scan_detail).small().color(theme::MUTED));
                return header_close;
            }

            // Show last sync summary if one just completed for these folders.
            if let Some(summary) = browser.current_sync_summary() {
                if !summary.text.is_empty() {
                    egui::Frame::new()
                        .fill(theme::ACCENT_SOFT)
                        .stroke(Stroke::new(1.0, theme::ACCENT))
                        .corner_radius(8.0)
                        .inner_margin(Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&summary.text).small().color(theme::TEXT),
                                )
                                .wrap(),
                            );
                        });
                }
                if !summary.failed.is_empty() {
                    egui::Frame::new()
                        .fill(theme::RED_SOFT)
                        .stroke(Stroke::new(1.0, theme::RED))
                        .corner_radius(8.0)
                        .inner_margin(Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "{} item{} failed: {}",
                                        summary.failed.len(),
                                        if summary.failed.len() == 1 { "" } else { "s" },
                                        format_path_sample(&summary.failed)
                                    ))
                                    .small()
                                    .color(theme::RED),
                                )
                                .wrap(),
                            );
                        });
                }
            }

            let audit_outcome = browser.current_audit().cloned();
            let selected_compare_mode = browser.sync_compare_mode();
            match audit_outcome {
                None => {
                    ui.label(
                        RichText::new("Scan both folders to check for differences.")
                            .color(theme::MUTED),
                    );
                    ui.horizontal(|ui| {
                        if ui
                            .add(Button::new("Scan now").kind(Kind::Primary).height(30.0))
                            .clicked()
                        {
                            start_audit = Some(selected_compare_mode);
                        }
                    });
                }
                Some(Err(err)) => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Could not scan folders: {err}"))
                                .color(theme::RED),
                        )
                        .wrap(),
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(Button::new("Retry scan").kind(Kind::Primary).height(28.0))
                            .clicked()
                        {
                            start_audit = Some(selected_compare_mode);
                        }
                        if ui
                            .add(Button::new("Close").kind(Kind::Ghost).height(28.0))
                            .clicked()
                        {
                            close_dialog = true;
                        }
                    });
                }
                Some(Ok(audit)) => {
                    if audit.compare_mode != crate::sync::FolderCompareMode::NamesAndSizes
                        && !audit.hash_supported
                    {
                        egui::Frame::new()
                            .fill(theme::AMBER_SOFT)
                            .stroke(Stroke::new(1.0, theme::AMBER))
                            .corner_radius(8.0)
                            .inner_margin(Margin::symmetric(10, 7))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "{device} does not support SHA-256 verification yet. \
                                             Update Computer Link on {device} for full content checks."
                                        ))
                                        .small()
                                        .color(theme::AMBER),
                                    )
                                    .wrap(),
                                );
                            });
                    }

                    if audit.is_synced() {
                        egui::Frame::new()
                            .fill(theme::GREEN_SOFT)
                            .stroke(Stroke::new(1.0, theme::GREEN))
                            .corner_radius(8.0)
                            .inner_margin(Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new("✓ Folders are synced 1-to-1")
                                        .font(theme::semibold(14.0))
                                        .color(theme::GREEN),
                                );
                                let files = audit.verified_files;
                                let dirs = audit.matched_dirs;
                                let detail = if files == 0 && dirs == 0 {
                                    "Both folders are empty.".to_owned()
                                } else if audit.deep_verified {
                                    format!(
                                        "{files} file{} verified byte-for-byte identical (SHA-256) · \
                                         {dirs} subfolder{} matched · 0 issues",
                                        if files == 1 { "" } else { "s" },
                                        if dirs == 1 { "" } else { "s" },
                                    )
                                } else if audit.compare_mode
                                    == crate::sync::FolderCompareMode::NamesAndSizes
                                {
                                    format!(
                                        "{files} file{} matched by name and size · \
                                         {dirs} subfolder{} matched · 0 issues",
                                        if files == 1 { "" } else { "s" },
                                        if dirs == 1 { "" } else { "s" },
                                    )
                                } else {
                                    format!(
                                        "{files} file{} matched · {dirs} subfolder{} matched · 0 issues",
                                        if files == 1 { "" } else { "s" },
                                        if dirs == 1 { "" } else { "s" },
                                    )
                                };
                                ui.label(RichText::new(detail).small().color(theme::TEXT));
                            });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(Button::new("Re-scan").kind(Kind::Outline).height(28.0))
                                .clicked()
                            {
                                start_audit = Some(selected_compare_mode);
                            }
                            if !audit.deep_verified
                                && ui
                                    .add(
                                        Button::new("Deep verify (SHA-256)")
                                            .kind(Kind::Ghost)
                                            .height(28.0),
                                    )
                                    .on_hover_text(
                                        "Hash every file on both sides by SHA-256 (reads all file data)",
                                    )
                                    .clicked()
                            {
                                start_audit = Some(crate::sync::FolderCompareMode::DeepHash);
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(Button::new("Done").kind(Kind::Primary).height(28.0))
                                    .clicked()
                                {
                                    close_dialog = true;
                                }
                            });
                        });
                    } else {
                        let max_h = (ctx.content_rect().height() - 250.0).max(160.0);
                        egui::ScrollArea::vertical()
                            .id_salt("sync_dialog_scroll")
                            .max_height(max_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                // Issue breakdown
                                let match_word = if audit.compare_mode
                                    == crate::sync::FolderCompareMode::NamesAndSizes
                                {
                                    "matched"
                                } else {
                                    "identical"
                                };
                                ui.label(
                                    RichText::new(format!(
                                        "{} issue{} found ({}% synced · {} {match_word})",
                                        audit.issue_count(),
                                        if audit.issue_count() == 1 { "" } else { "s" },
                                        audit.percent(),
                                        audit.verified_files
                                    ))
                                    .font(theme::semibold(13.0))
                                    .color(theme::TEXT),
                                );

                                egui::Frame::new()
                                    .fill(theme::RAISED)
                                    .stroke(Stroke::new(1.0, theme::LINE))
                                    .corner_radius(8.0)
                                    .inner_margin(Margin::symmetric(10, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing.y = 4.0;
                                        if !audit.double_sends_local.is_empty() {
                                            sync_issue_row(
                                                ui,
                                                theme::RED,
                                                &format!(
                                                    "{} double send{} on {me}",
                                                    audit.double_sends_local.len(),
                                                    if audit.double_sends_local.len() == 1 { "" } else { "s" }
                                                ),
                                                &format_duplicate_sample(&audit.double_sends_local),
                                            );
                                        }
                                        if !audit.double_sends_remote.is_empty() {
                                            sync_issue_row(
                                                ui,
                                                theme::RED,
                                                &format!(
                                                    "{} double send{} on {device}",
                                                    audit.double_sends_remote.len(),
                                                    if audit.double_sends_remote.len() == 1 { "" } else { "s" }
                                                ),
                                                &format_duplicate_sample(&audit.double_sends_remote),
                                            );
                                        }
                                        if !audit.content_mismatch.is_empty() {
                                            sync_issue_row(
                                                ui,
                                                theme::RED,
                                                &format!(
                                                    "{} different content (SHA-256 mismatch)",
                                                    audit.content_mismatch.len()
                                                ),
                                                &format_path_sample(&audit.content_mismatch),
                                            );
                                        }
                                        if !audit.size_mismatch.is_empty() {
                                            sync_issue_row(
                                                ui,
                                                theme::RED,
                                                &format!("{} different size", audit.size_mismatch.len()),
                                                &format_path_sample(&audit.size_mismatch),
                                            );
                                        }
                                        if !audit.type_mismatch.is_empty() {
                                            sync_issue_row(
                                                ui,
                                                theme::RED,
                                                &format!(
                                                    "{} file/folder type mismatch",
                                                    audit.type_mismatch.len()
                                                ),
                                                &format_path_sample(&audit.type_mismatch),
                                            );
                                        }
                                        if !audit.only_local.is_empty() {
                                            sync_issue_row(
                                                ui,
                                                theme::AMBER,
                                                &format!("{} only on {me}", audit.only_local.len()),
                                                &format_path_sample(&audit.only_local),
                                            );
                                        }
                                        if !audit.only_remote.is_empty() {
                                            sync_issue_row(
                                                ui,
                                                theme::AMBER,
                                                &format!("{} only on {device}", audit.only_remote.len()),
                                                &format_path_sample(&audit.only_remote),
                                            );
                                        }
                                        if audit.unverified_files > 0 {
                                            sync_issue_row(
                                                ui,
                                                theme::AMBER,
                                                &format!(
                                                    "{} unverified (SHA-256 unavailable on {device})",
                                                    audit.unverified_files
                                                ),
                                                "",
                                            );
                                        }
                                        if !audit.errors.is_empty() {
                                            sync_issue_row(
                                                ui,
                                                theme::RED,
                                                &format!("{} could not be read", audit.errors.len()),
                                                &format_path_sample(&audit.errors),
                                            );
                                        }
                                    });

                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new("Resolve to 1-to-1 sync")
                                        .font(theme::semibold(13.0))
                                        .color(theme::TEXT),
                                );

                                let dups = audit.double_send_count();
                                if dups > 0 {
                                    ui.checkbox(
                                        &mut browser.sync_clean_double_sends,
                                        format!(
                                            "Remove numbered double sends ({dups}) before syncing"
                                        ),
                                    );
                                }

                                let clean_dups = browser.sync_clean_double_sends && dups > 0;

                                // Option 1: Mirror local -> remote
                                let mirror_l2r_blocked = audit.local_empty && !audit.remote_empty;
                                let l2r_copy = audit.only_local.len() + audit.diff_count();
                                let l2r_del =
                                    audit.only_remote.len() + audit.double_sends_remote.len();
                                let l2r_desc = if mirror_l2r_blocked {
                                    format!(
                                        "{me}'s folder is empty — refusing to wipe all files on {device}."
                                    )
                                } else {
                                    format!(
                                        "Make {device} match {me} 1-to-1 (copy {l2r_copy}, remove {l2r_del} on {device})."
                                    )
                                };
                                if sync_action_card(
                                    ui,
                                    &format!("Mirror {me} → {device}"),
                                    &l2r_desc,
                                    "Mirror →",
                                    Kind::Primary,
                                    !mirror_l2r_blocked,
                                ) {
                                    apply_mode =
                                        Some(crate::sync::FolderSyncMode::MirrorLocalToRemote {
                                            clean_source_double_sends: clean_dups,
                                        });
                                }

                                // Option 2: Mirror remote -> local
                                let mirror_r2l_blocked = audit.remote_empty && !audit.local_empty;
                                let r2l_copy = audit.only_remote.len() + audit.diff_count();
                                let r2l_del =
                                    audit.only_local.len() + audit.double_sends_local.len();
                                let r2l_desc = if mirror_r2l_blocked {
                                    format!(
                                        "{device}'s folder is empty — refusing to wipe all files on {me}."
                                    )
                                } else {
                                    format!(
                                        "Make {me} match {device} 1-to-1 (download {r2l_copy}, remove {r2l_del} on {me})."
                                    )
                                };
                                if sync_action_card(
                                    ui,
                                    &format!("Mirror {device} → {me}"),
                                    &r2l_desc,
                                    "← Mirror",
                                    Kind::Outline,
                                    !mirror_r2l_blocked,
                                ) {
                                    apply_mode =
                                        Some(crate::sync::FolderSyncMode::MirrorRemoteToLocal {
                                            clean_source_double_sends: clean_dups,
                                        });
                                }

                                // Option 3: Two-way merge (keep all unique files)
                                let merge_desc = format!(
                                    "Keep all unique files from both sides: send {} to {device} \
                                     and download {} to {me}.",
                                    audit.only_local.len(),
                                    audit.only_remote.len()
                                );
                                if sync_action_card(
                                    ui,
                                    "Merge both ways (keep all files)",
                                    &merge_desc,
                                    "Merge 1-to-1",
                                    Kind::Outline,
                                    true,
                                ) {
                                    apply_mode = Some(crate::sync::FolderSyncMode::MergeBothWays {
                                        clean_double_sends: clean_dups,
                                        conflict: browser.sync_merge_conflict,
                                    });
                                }
                                if audit.diff_count() > 0 {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        ui.label(
                                            RichText::new("For differing files in merge:")
                                                .small()
                                                .color(theme::MUTED),
                                        );
                                        widgets::segmented(
                                            ui,
                                            &mut browser.sync_merge_conflict,
                                            &[
                                                (
                                                    crate::sync::MergeConflict::Newer,
                                                    "Newer wins",
                                                    "Keep the file with the newer modification time",
                                                ),
                                                (
                                                    crate::sync::MergeConflict::Local,
                                                    me,
                                                    "Overwrite remote copy with this computer's copy",
                                                ),
                                                (
                                                    crate::sync::MergeConflict::Remote,
                                                    &device,
                                                    "Overwrite local copy with the remote copy",
                                                ),
                                            ],
                                        );
                                    });
                                }

                                if dups > 0
                                    && sync_action_card(
                                        ui,
                                        &format!("Remove double sends only ({dups})"),
                                        "Delete numbered duplicate copies like file (1).ext while keeping originals.",
                                        "Clean",
                                        Kind::Danger,
                                        true,
                                    )
                                {
                                    apply_mode =
                                        Some(crate::sync::FolderSyncMode::CleanDoubleSendsOnly);
                                }
                            });

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(Button::new("Re-scan").kind(Kind::Ghost).height(28.0))
                                .clicked()
                            {
                                start_audit = Some(selected_compare_mode);
                            }
                            if !audit.deep_verified
                                && ui
                                    .add(
                                        Button::new("Deep verify (SHA-256)")
                                            .kind(Kind::Ghost)
                                            .height(28.0),
                                    )
                                    .on_hover_text(
                                        "Also hash every matching file on both sides by SHA-256 to catch silent corruption",
                                    )
                                    .clicked()
                            {
                                start_audit = Some(crate::sync::FolderCompareMode::DeepHash);
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(Button::new("Close").kind(Kind::Ghost).height(28.0))
                                    .clicked()
                                {
                                    close_dialog = true;
                                }
                            });
                        });
                    }
                }
            }

            header_close
        });

        if (header_close || (dismissed && closable) || close_dialog) && closable {
            if let Some(browser) = &mut self.two_pane {
                browser.sync_dialog_open = false;
                if busy_audit {
                    browser.sync_audit_task = None;
                }
            }
            return;
        }
        if let Some(compare_mode) = start_audit {
            self.start_folder_audit(ctx, compare_mode);
        } else if let Some(mode) = apply_mode {
            self.start_folder_sync_apply(ctx, mode);
        }
    }
}

fn sync_issue_row(ui: &mut Ui, dot: Color32, title: &str, sample: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (rect, _) = ui.allocate_exact_size(vec2(7.0, 14.0), Sense::hover());
        ui.painter().circle_filled(rect.center(), 3.0, dot);
        ui.label(
            RichText::new(title)
                .font(theme::semibold(12.0))
                .color(theme::TEXT),
        );
        if !sample.is_empty() {
            ui.label(
                RichText::new(format!("· {sample}"))
                    .small()
                    .color(theme::MUTED),
            );
        }
    });
}

fn sync_action_card(
    ui: &mut Ui,
    title: &str,
    description: &str,
    button_label: &str,
    kind: Kind,
    enabled: bool,
) -> bool {
    let mut clicked = false;
    egui::Frame::new()
        .fill(theme::RAISED)
        .stroke(Stroke::new(1.0, theme::LINE))
        .corner_radius(8.0)
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.set_width(ui.available_width());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add_enabled(enabled, Button::new(button_label).kind(kind).height(28.0))
                        .clicked()
                    {
                        clicked = true;
                    }
                    ui.with_layout(Layout::top_down(Align::LEFT), |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(
                            RichText::new(title)
                                .font(theme::semibold(12.5))
                                .color(if enabled { theme::TEXT } else { theme::FAINT }),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(description).small().color(theme::MUTED),
                            )
                            .wrap(),
                        );
                    });
                });
            });
        });
    clicked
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
    destination: Option<&str>,
    can_transfer: bool,
    free_space: Option<u64>,
    height: f32,
) -> PaneAction {
    let mut action = PaneAction::default();
    let mut nav = None;

    widgets::card(ui, Some(height), |ui| {
        let active_drive_label = pane.list.as_ref().and_then(|list| {
            let home = list.places.first().map(String::as_str);
            let drives: Vec<&str> = list
                .places
                .iter()
                .enumerate()
                .filter_map(|(i, p)| (i > 0 && is_drive_place(p, home)).then_some(p.as_str()))
                .collect();
            let active = active_drive_path(&list.path, &drives)?;
            Some((drive_label(active), active.to_owned()))
        });

        // Pane header: device name + role + active drive badge + Up / Back / Forward / Refresh buttons.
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
                    if let Some((ref label, ref full_path)) = active_drive_label {
                        widgets::pill(ui, label, theme::ACCENT, theme::ACCENT_SOFT)
                            .on_hover_text(format!("Current drive: {full_path}"));
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        let refresh =
                            Button::icon_only(Icon::Refresh, "Refresh folder").height(24.0);
                        if ui
                            .add_enabled(!loading && pane.list.is_some(), refresh)
                            .clicked()
                        {
                            nav = Some(Navigation::to(pane.current_path().map(str::to_owned)));
                        }
                        for (glyph, title, offset) in [("→", "Forward", 1), ("←", "Back", -1)] {
                            let step = pane.step(offset);
                            if ui
                                .add_enabled(
                                    !loading && step.is_some(),
                                    Button::new(glyph).kind(Kind::Ghost).height(24.0),
                                )
                                .on_hover_text(title)
                                .clicked()
                            {
                                nav = step;
                            }
                        }
                        let parent = pane.list.as_ref().and_then(|l| l.parent.clone());
                        let up = Button::icon_only(Icon::Up, "Parent folder").height(24.0);
                        if ui.add_enabled(!loading && parent.is_some(), up).clicked() {
                            nav = Some(Navigation::to(parent));
                        }
                    });
                });
            });

        widgets::rule(ui);

        // Path breadcrumb bar (click to edit path directly, or click any segment).
        egui::Frame::new()
            .inner_margin(Margin::symmetric(12, 6))
            .show(ui, |ui| {
                if pane.editing_path || pane.list.is_none() {
                    ui.horizontal(|ui| {
                        ui.set_width(ui.available_width());
                        if pane.list.is_none()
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
                            nav = Some(Navigation::default());
                        }
                        let go_btn = Button::new("Go").height(24.0);
                        let w = ui.available_width() - go_btn.width(ui) - 6.0;
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut pane.typed)
                                .hint_text("Folder path")
                                .font(theme::mono(12.0))
                                .desired_width(w.max(60.0))
                                .margin(Margin::symmetric(6, 3)),
                        );
                        let enter =
                            edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if ui.add_enabled(!loading, go_btn).clicked() || !loading && enter {
                            pane.editing_path = false;
                            let trimmed = pane.typed.trim().to_owned();
                            nav = Some(Navigation::to((!trimmed.is_empty()).then_some(trimmed)));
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
                                        nav = Some(Navigation::to(Some(target_path)));
                                    }
                                }
                            });
                        });
                    });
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

        if let Some(list) = &pane.list {
            let home = list.places.first().map(String::as_str);
            let mut shortcuts: Vec<(usize, &str)> = Vec::new();
            let mut drives: Vec<&str> = Vec::new();
            for (index, path) in list.places.iter().enumerate() {
                if index > 0 && is_drive_place(path, home) {
                    drives.push(path.as_str());
                } else {
                    shortcuts.push((index, path.as_str()));
                }
            }
            let active_drive = active_drive_path(&list.path, &drives);

            egui::Frame::new()
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 5.0;
                    if !shortcuts.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(5.0, 4.0);
                            for &(index, path) in &shortcuts {
                                let label = if index == 0 { "Home" } else { place_name(path) };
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
                                    nav = Some(Navigation::to(Some(path.to_owned())));
                                }
                            }
                        });
                    }
                    if !drives.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                            ui.label(
                                RichText::new("Drives")
                                    .font(theme::semibold(11.0))
                                    .color(theme::MUTED),
                            );
                            for &path in &drives {
                                let active = active_drive == Some(path);
                                let label = drive_label(path);
                                if drive_chip(ui, &label, path, active, !loading) {
                                    nav = Some(Navigation::to(Some(path.to_owned())));
                                }
                            }
                        });
                    }
                });
            widgets::rule(ui);
        }

        let show_type = ui.available_width() >= 340.0;
        let show_date = ui.available_width() >= 455.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            if show_date {
                ui.add_space(43.0);
            } else {
                let sort = ui.add_sized([43.0, 24.0], egui::Button::new("Sort").frame(false));
                egui::Popup::menu(&sort).show(|ui| {
                    for column in Column::ALL {
                        let selected = pane.sort == column;
                        let label = if selected {
                            let arrow = if pane.descending { '↓' } else { '↑' };
                            format!("{} {arrow}", column.label())
                        } else {
                            column.label().to_owned()
                        };
                        if ui.selectable_label(selected, label).clicked() {
                            pane.sort_by(column);
                            ui.close();
                        }
                    }
                });
            }
            let available = ui.available_width();
            let type_width = if show_type { 65.0 } else { 0.0 };
            let date_width = if show_date { 96.0 } else { 0.0 };
            for (column, width) in [
                (
                    Column::Name,
                    (available - type_width - date_width - 75.0).max(56.0),
                ),
                (Column::Type, type_width),
                (Column::Size, 65.0),
                (Column::Modified, date_width),
            ] {
                if width == 0.0 {
                    continue;
                }
                let mark = if pane.sort != column {
                    ""
                } else if pane.descending {
                    " ↓"
                } else {
                    " ↑"
                };
                if ui
                    .add_sized(
                        [width, 24.0],
                        egui::Button::new(format!("{}{mark}", column.label())).frame(false),
                    )
                    .clicked()
                {
                    pane.sort_by(column);
                }
            }
        });
        widgets::rule(ui);

        // Scrollable file & folder list.
        let list_height = (ui.available_height() - 61.0).max(66.0);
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
                        (show_type, show_date),
                    );
                    if checkbox_clicked {
                        clicked_row = Some((idx, true, false));
                    } else if entry.is_dir
                        && (resp.double_clicked()
                            || resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                    {
                        open_dir = Some(entry.name.clone());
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
                            modified: 0,
                        };
                        paint_file_row(
                            ui,
                            &ghost,
                            false,
                            Some(overlay),
                            None,
                            false,
                            other_device,
                            (show_type, show_date),
                        );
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
            nav = Some(Navigation::to(Some(join_remote(cur, &dir_name))));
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
                        if ui
                            .add_enabled(
                                can_transfer && sel_count > 0 && destination.is_some(),
                                Button::new(action_verb).kind(Kind::Primary).height(26.0),
                            )
                            .on_hover_text(format!("{action_verb} selected items"))
                            .clicked()
                        {
                            action.transfer_selected = true;
                        }
                        if sel_count > 0
                            && ui
                                .add(Button::new("Clear").kind(Kind::Ghost).height(24.0))
                                .clicked()
                        {
                            pane.selected.clear();
                            pane.last_clicked = None;
                        } else if sel_count == 0
                            && new_in_folder > 0
                            && !matches.is_empty()
                            && ui
                                .add(Button::new("Select new").kind(Kind::Ghost).height(24.0))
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
                    });
                });
            });
        if let Some(path) = destination {
            let target = format!("To {other_device} · {path}");
            egui::Frame::new()
                .inner_margin(Margin {
                    left: 12,
                    right: 12,
                    top: 0,
                    bottom: 5,
                })
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(&target).small().color(theme::MUTED))
                            .truncate(),
                    )
                    .on_hover_text(target);
                });
        }
    });

    action.nav = nav;
    action
}

#[allow(clippy::too_many_arguments)]
fn paint_file_row(
    ui: &mut Ui,
    entry: &PaneEntry,
    selected: bool,
    overlay: Option<&RemoteOverlay>,
    cross: Option<CrossPaneMatch>,
    has_comparison: bool,
    other_device: &str,
    columns: (bool, bool),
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

    let (show_type, show_date) = columns;
    let date_width = if show_date { 96.0 } else { 0.0 };
    let size_right = rect.right() - 12.0 - date_width;
    // Size or queued status.
    let right_text = match overlay {
        Some(RemoteOverlay::Queued) => "queued".to_owned(),
        _ if entry.is_dir => "—".to_owned(),
        _ => crate::transfer::size(entry.bytes),
    };
    widgets::text(
        painter,
        pos2(size_right, rect.center().y),
        Align2::RIGHT_CENTER,
        right_text,
        theme::regular(11.5),
        theme::FAINT,
        74.0,
    );

    let name_limit = if show_type {
        widgets::text(
            painter,
            pos2(rect.right() - date_width - 145.0, rect.center().y),
            Align2::LEFT_CENTER,
            entry.file_type().to_owned(),
            theme::regular(11.5),
            theme::MUTED,
            59.0,
        );
        rect.right() - date_width - 145.0
    } else {
        rect.right() - date_width - 76.0
    };

    if show_date {
        let date = time::OffsetDateTime::from_unix_timestamp(entry.modified)
            .ok()
            .filter(|_| entry.modified != 0)
            .map_or_else(|| "—".to_owned(), |date| date.date().to_string());
        widgets::text(
            painter,
            pos2(rect.right() - 12.0, rect.center().y),
            Align2::RIGHT_CENTER,
            date,
            theme::regular(11.5),
            theme::MUTED,
            date_width,
        );
    }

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
    let max_name_w = (name_limit - name_left - tag_w - 8.0).max(24.0);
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
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::ListItem, true, selected, &entry.name)
    });
    let tip = hover.map_or_else(
        || entry.name.clone(),
        |tip| format!("{}\n{tip}", entry.name),
    );
    (
        response
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(tip),
        checkbox_clicked,
    )
}

fn queue_session_row(
    ui: &mut Ui,
    session: &mut super::Session,
    me: &str,
) -> (bool, Option<PathBuf>) {
    let running = session.proc.running();
    let status = session.proc.status();
    let state = session.proc.display_state(running, &status);
    let failed = status.error.is_some()
        || (!running && !session.proc.stopped && state.starts_with("Stopped ("));
    let transfer = status.transfer.as_ref();
    let pull = transfer.is_some_and(|t| t.pull);
    let (from, to) = if pull {
        (session.device.as_str(), me)
    } else {
        (me, session.device.as_str())
    };
    let mut dismiss = false;
    let mut show_folder = None;

    egui::Frame::new()
        .inner_margin(Margin::symmetric(14, 7))
        .show(ui, |ui| {
            let detail = if failed {
                "Failed"
            } else if session.proc.stopped {
                "Stopped"
            } else if !running {
                "Complete"
            } else {
                transfer
                    .filter(|t| !t.eta.is_empty())
                    .map_or(state.as_str(), |t| &t.eta)
            };
            let detail_color = if failed {
                theme::RED
            } else if running {
                theme::ACCENT
            } else {
                theme::MUTED
            };
            let title = queue_row_title(transfer);
            ui.horizontal(|ui| {
                ui.set_width(ui.available_width());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if running {
                        if ui
                            .add(Button::new("Stop").kind(Kind::Ghost).height(24.0))
                            .clicked()
                        {
                            session.proc.stop();
                        }
                    } else {
                        dismiss = ui
                            .add(Button::icon_only(Icon::Close, "Dismiss").height(24.0))
                            .clicked();
                        if pull
                            && !failed
                            && !session.proc.stopped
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
                    ui.add(
                        egui::Label::new(RichText::new(detail).small().color(detail_color))
                            .truncate(),
                    )
                    .on_hover_text(detail);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(&title).font(theme::semibold(13.0)))
                                .truncate(),
                        )
                        .on_hover_text(&title);
                    });
                });
            });
            let destination = transfer
                .map(|t| t.destination.as_str())
                .filter(|path| !path.is_empty());
            let route = destination.map_or_else(
                || format!("{from} → {to}"),
                |path| format!("{from} → {to} · {path}"),
            );
            ui.add(egui::Label::new(RichText::new(&route).small().color(theme::MUTED)).truncate())
                .on_hover_text(&route);

            if running && let Some(t) = transfer {
                if let Some(percent) = t.percent {
                    paint_progress_bar(ui, percent, theme::ACCENT);
                    let mut metrics = format!("{percent}%");
                    if !t.progress.is_empty() {
                        metrics.push_str(&format!(" · {}", t.progress));
                    }
                    if let Some(folder) = &t.folder_activity {
                        metrics.push_str(&format!(
                            " · {} of {} files confirmed",
                            folder.done_files, folder.total_files
                        ));
                    }
                    ui.add(
                        egui::Label::new(RichText::new(&metrics).small().color(theme::MUTED))
                            .truncate(),
                    )
                    .on_hover_text(metrics);
                }
                if let Some(path) = t.active_path() {
                    let copying = t
                        .folder_activity
                        .as_ref()
                        .map_or(!t.file.ends_with('/'), |activity| activity.file.is_some());
                    let label = if !copying
                        || matches!(state.as_str(), "Verifying…" | "Reconnecting…")
                    {
                        "Source"
                    } else if pull {
                        "Receiving"
                    } else {
                        "Sending"
                    };
                    let current = format!("{label} {path}");
                    ui.add(egui::Label::new(RichText::new(&current).small()).truncate())
                        .on_hover_text(current);
                }
            } else if failed {
                let why = status.error.as_deref().unwrap_or(&state);
                ui.add(egui::Label::new(RichText::new(why).small().color(theme::RED)).truncate())
                    .on_hover_text(why);
            }
        });

    (dismiss, show_folder)
}

fn queue_row_title(transfer: Option<&TransferStatus>) -> String {
    let Some(t) = transfer else {
        return "File transfer".to_owned();
    };
    let count = t.item_total.unwrap_or(t.items.len().max(1));
    if t.file.is_empty() {
        if count == 1 {
            "1 item".to_owned()
        } else {
            format!("{count} items")
        }
    } else if count > 1 {
        format!("{} · {count} items", t.file)
    } else {
        t.file.clone()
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
            "Optional file-transfer speed limit. Unlimited runs at the fastest available speed, using both LAN and Wi-Fi simultaneously when both can reach the host.",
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
    let sep =
        if dir.starts_with(r"\\") || dir.as_bytes().get(1) == Some(&b':') && dir.contains('\\') {
            '\\'
        } else {
            '/'
        };
    let base = if sep == '/' {
        dir.trim_end_matches('/')
    } else {
        dir.trim_end_matches(['/', '\\'])
    };
    if base.is_empty() {
        format!("{sep}{name}")
    } else {
        format!("{base}{sep}{name}")
    }
}

fn is_drive_place(path: &str, home: Option<&str>) -> bool {
    let trimmed = path.trim();
    if trimmed == "/" {
        return true;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && trimmed[2..].chars().all(|c| c == '\\' || c == '/')
    {
        return true;
    }
    if trimmed.starts_with("/Volumes/")
        || trimmed.starts_with("/mnt/")
        || trimmed.starts_with("/media/")
        || trimmed.starts_with("/run/media/")
    {
        return true;
    }
    // Any other Unix mount point outside the user's home folder (e.g. `/data`).
    if trimmed.starts_with('/')
        && let Some(home) = home
    {
        let norm_home = normalize_drive_cmp(home);
        let norm_path = normalize_drive_cmp(trimmed);
        let in_home = norm_path == norm_home
            || norm_path
                .strip_prefix(&norm_home)
                .is_some_and(|rest| rest.starts_with('/'));
        return !in_home;
    }
    false
}

fn place_name(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(path)
}

fn drive_label(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed == "/" {
        return "Root /".to_owned();
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && trimmed[2..].chars().all(|c| c == '\\' || c == '/')
    {
        return format!("{}:", (bytes[0] as char).to_ascii_uppercase());
    }
    place_name(trimmed).to_owned()
}

fn normalize_drive_cmp(path: &str) -> String {
    let is_windows = path.as_bytes().get(1) == Some(&b':');
    let mut norm = path.trim().replace('\\', "/");
    while norm.len() > 1 && norm.ends_with('/') {
        norm.pop();
    }
    if is_windows {
        norm.make_ascii_lowercase();
    }
    norm
}

fn active_drive_path<'a>(current: &str, drives: &[&'a str]) -> Option<&'a str> {
    let cur = normalize_drive_cmp(current);
    let mut best: Option<(usize, &'a str)> = None;
    for &drive in drives {
        let drv = normalize_drive_cmp(drive);
        let matches = if drv == "/" {
            cur.starts_with('/')
        } else {
            cur == drv
                || cur
                    .strip_prefix(&drv)
                    .is_some_and(|rest| rest.starts_with('/'))
        };
        if matches && best.is_none_or(|(len, _)| drv.len() > len) {
            best = Some((drv.len(), drive));
        }
    }
    best.map(|(_, d)| d)
}

fn drive_chip(ui: &mut Ui, label: &str, full_path: &str, active: bool, enabled: bool) -> bool {
    let font = if active {
        theme::semibold(12.0)
    } else {
        theme::regular(12.0)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, Color32::WHITE);
    let icon_size = 13.0;
    let pad_x = 8.0;
    let gap = 5.0;
    let width = pad_x + icon_size + gap + galley.size().x + pad_x;
    let height = 24.0;
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), sense);
    if ui.is_rect_visible(rect) {
        let hovered = enabled && response.hovered();
        let (fill, stroke, icon_color, text_color) = if active {
            (
                theme::ACCENT_SOFT,
                Stroke::new(1.5, theme::ACCENT),
                theme::ACCENT,
                theme::TEXT,
            )
        } else if hovered {
            (
                theme::HOVER,
                Stroke::new(1.0, theme::ACCENT),
                theme::ACCENT,
                theme::TEXT,
            )
        } else {
            (
                theme::RAISED,
                Stroke::new(1.0, theme::LINE_STRONG),
                theme::MUTED,
                theme::TEXT,
            )
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(6),
            fill,
            stroke,
            StrokeKind::Inside,
        );
        let icon_rect = Rect::from_min_size(
            pos2(rect.left() + pad_x, rect.center().y - icon_size * 0.5),
            Vec2::splat(icon_size),
        );
        widgets::paint_icon(ui.painter(), icon_rect, Icon::Drive, icon_color);
        let text_pos = pos2(
            icon_rect.right() + gap,
            rect.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(text_pos, galley, text_color);
    }
    let tip = if active {
        format!("{full_path} (current drive)")
    } else {
        format!("Switch to drive {full_path}")
    };
    let response = if enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    };
    response.on_hover_text(tip).clicked()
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

fn format_path_sample(paths: &[String]) -> String {
    const LIMIT: usize = 5;
    if paths.len() <= LIMIT {
        paths.join(", ")
    } else {
        format!(
            "{}, and {} more",
            paths[..LIMIT].join(", "),
            paths.len() - LIMIT
        )
    }
}

fn format_progress_pill(progress: &crate::sync::FolderSyncProgress) -> String {
    if progress.total == 0 {
        progress.stage.clone()
    } else {
        let base = progress.stage.trim_end_matches('…');
        format!("{base} {}/{}…", progress.done, progress.total)
    }
}

fn format_sync_summary(report: &crate::sync::FolderSyncReport) -> String {
    let mut parts = Vec::new();
    if report.copied_to_remote > 0 {
        parts.push(format!("sent {}", report.copied_to_remote));
    }
    if report.copied_to_local > 0 {
        parts.push(format!("downloaded {}", report.copied_to_local));
    }
    if report.dirs_created > 0 {
        parts.push(format!(
            "created {} folder{}",
            report.dirs_created,
            if report.dirs_created == 1 { "" } else { "s" }
        ));
    }
    let deleted = report.deleted_local + report.deleted_remote;
    if deleted > 0 {
        parts.push(format!("removed {deleted}"));
    }
    if parts.is_empty() {
        "No file changes needed.".to_owned()
    } else {
        format!("Synced: {}.", parts.join(", "))
    }
}

fn format_duplicate_sample(dups: &[crate::sync::DuplicateFile]) -> String {
    let formatted: Vec<String> = dups
        .iter()
        .map(|d| match d.identical_content {
            Some(true) => format!("{} (identical to {})", d.path, d.original),
            Some(false) => format!("{} (differs from {})", d.path, d.original),
            None => format!("{} (copy of {})", d.path, d.original),
        })
        .collect();
    format_path_sample(&formatted)
}

fn format_audit_pill(
    outcome: &Result<crate::sync::FolderSyncAudit, String>,
    me: &str,
    device: &str,
) -> (String, Color32, Color32, String) {
    let audit = match outcome {
        Ok(audit) => audit,
        Err(err) => {
            return (
                "Sync check failed".to_owned(),
                theme::RED,
                theme::RED_SOFT,
                format!("Could not check folders: {err}"),
            );
        }
    };
    if audit.compare_mode != crate::sync::FolderCompareMode::NamesAndSizes
        && (!audit.hash_supported || audit.unverified_files > 0)
    {
        return (
            "Update host to verify".to_owned(),
            theme::AMBER,
            theme::AMBER_SOFT,
            format!(
                "{device} does not support SHA-256 folder verification yet. \
                 Update Computer Link on {device} to verify file contents."
            ),
        );
    }
    if audit.is_synced() {
        let files = audit.verified_files;
        if audit.compare_mode == crate::sync::FolderCompareMode::NamesAndSizes {
            let label = if files == 0 && audit.matched_dirs == 0 {
                "✓ 100% synced · both empty".to_owned()
            } else {
                let noun = if files == 1 { "file" } else { "files" };
                format!("✓ 100% synced · {files} {noun} matched")
            };
            let tip = format!(
                "Folders between {me} and {device} match by name and size:\n\
                 • {} file{} matched by name and size (same-size edits skipped)\n\
                 • {} subfolder{} matched\n\
                 • 0 missing, extra, or different-size files",
                audit.verified_files,
                if audit.verified_files == 1 { "" } else { "s" },
                audit.matched_dirs,
                if audit.matched_dirs == 1 { "" } else { "s" },
            );
            return (label, theme::GREEN, theme::GREEN_SOFT, tip);
        }
        let label = if files == 0 && audit.matched_dirs == 0 {
            "✓ 100% synced · both empty".to_owned()
        } else {
            let noun = if files == 1 { "file" } else { "files" };
            format!("✓ 100% synced · {files} {noun} identical")
        };
        let tip = format!(
            "Folders between {me} and {device} are synced 1-to-1:\n\
             • {} file{} verified byte-for-byte identical\n\
             • {} subfolder{} matched\n\
             • 0 differences, extras, or double sends",
            audit.verified_files,
            if audit.verified_files == 1 { "" } else { "s" },
            audit.matched_dirs,
            if audit.matched_dirs == 1 { "" } else { "s" },
        );
        return (label, theme::GREEN, theme::GREEN_SOFT, tip);
    }

    let issues = audit.issue_count();
    let noun = if issues == 1 { "issue" } else { "issues" };
    let label = format!("{}% synced · {issues} {noun}", audit.percent());
    let has_critical = !audit.content_mismatch.is_empty()
        || !audit.size_mismatch.is_empty()
        || !audit.type_mismatch.is_empty()
        || audit.double_send_count() > 0
        || !audit.errors.is_empty();
    let (fg, bg) = if has_critical {
        (theme::RED, theme::RED_SOFT)
    } else {
        (theme::AMBER, theme::AMBER_SOFT)
    };
    let mut lines = vec![format!(
        "1-to-1 folder check between {me} and {device}:\n\
         • {} file{} verified identical",
        audit.verified_files,
        if audit.verified_files == 1 { "" } else { "s" },
    )];
    if !audit.double_sends_local.is_empty() {
        lines.push(format!(
            "• {} double send{} on {me}: {}",
            audit.double_sends_local.len(),
            if audit.double_sends_local.len() == 1 {
                ""
            } else {
                "s"
            },
            format_duplicate_sample(&audit.double_sends_local)
        ));
    }
    if !audit.double_sends_remote.is_empty() {
        lines.push(format!(
            "• {} double send{} on {device}: {}",
            audit.double_sends_remote.len(),
            if audit.double_sends_remote.len() == 1 {
                ""
            } else {
                "s"
            },
            format_duplicate_sample(&audit.double_sends_remote)
        ));
    }
    if !audit.content_mismatch.is_empty() {
        lines.push(format!(
            "• {} different content (SHA-256 mismatch): {}",
            audit.content_mismatch.len(),
            format_path_sample(&audit.content_mismatch)
        ));
    }
    if !audit.size_mismatch.is_empty() {
        lines.push(format!(
            "• {} different size: {}",
            audit.size_mismatch.len(),
            format_path_sample(&audit.size_mismatch)
        ));
    }
    if !audit.type_mismatch.is_empty() {
        lines.push(format!(
            "• {} file/folder type mismatch: {}",
            audit.type_mismatch.len(),
            format_path_sample(&audit.type_mismatch)
        ));
    }
    if !audit.only_local.is_empty() {
        lines.push(format!(
            "• {} only on {me}: {}",
            audit.only_local.len(),
            format_path_sample(&audit.only_local)
        ));
    }
    if !audit.only_remote.is_empty() {
        lines.push(format!(
            "• {} only on {device}: {}",
            audit.only_remote.len(),
            format_path_sample(&audit.only_remote)
        ));
    }
    if !audit.errors.is_empty() {
        lines.push(format!(
            "• {} could not be read: {}",
            audit.errors.len(),
            format_path_sample(&audit.errors)
        ));
    }
    lines.push("Click Sync to resolve all issues and sync 1-to-1.".to_owned());
    (label, fg, bg, lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_history_uses_successful_paths_and_discards_forward_entries() {
        let mut pane = PaneState::default();
        pane.record_location("/home/me", None);
        pane.record_location("/home/me/Pictures", None);
        pane.record_location("/home/me", Some(0));
        pane.record_location("/home/me", None);
        assert_eq!(pane.history_position, 0);
        assert_eq!(pane.history.len(), 2, "refresh preserves forward history");
        pane.record_location("/home/me/Documents", None);
        assert_eq!(pane.history, ["/home/me", "/home/me/Documents"]);
        assert_eq!(pane.history_position, 1);
    }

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
    fn narrow_pane_offers_all_sorts_and_recovery_without_a_listing() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut pane = PaneState {
            error: Some("Cannot list this folder".into()),
            ..Default::default()
        };
        let render = |pane: &mut PaneState, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(310.0, 500.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    show_pane(
                        ui,
                        "remote",
                        "Room PC",
                        "remote",
                        pane,
                        false,
                        &[],
                        &Default::default(),
                        false,
                        "This computer",
                        "Get",
                        None,
                        false,
                        None,
                        420.0,
                    );
                },
            );
            output.textures_delta.clear();
            output.shapes
        };
        let shapes = render(&mut pane, vec![]);
        let find = |label: &str| {
            shapes
                .iter()
                .find_map(|shape| {
                    let egui::Shape::Text(text) = &shape.shape else {
                        return None;
                    };
                    (text.galley.job.text == label).then(|| text.pos + text.galley.size() * 0.5)
                })
                .unwrap_or_else(|| panic!("missing {label}"))
        };
        find("Home");
        find("Folder path");
        find("Go");

        let sort = find("Sort");
        for pressed in [true, false] {
            render(
                &mut pane,
                vec![
                    egui::Event::PointerMoved(sort),
                    egui::Event::PointerButton {
                        pos: sort,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ],
            );
        }
        let menu = render(&mut pane, vec![]);
        for column in Column::ALL {
            assert!(
                menu.iter().any(|shape| {
                    matches!(&shape.shape, egui::Shape::Text(text)
                    if text.galley.job.text.starts_with(column.label()))
                }),
                "missing sort {}",
                column.label()
            );
        }
    }

    #[test]
    fn split_browser_keeps_activity_visible_at_minimum_window_size() {
        let ctx = egui::Context::default();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        theme::apply(&ctx);
        app.two_pane = Some(TwoPaneBrowser::new("room-pc".into()));
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, vec2(560.0, 420.0));
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(viewport),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().inner_margin(Margin::symmetric(20, 16)))
                    .show(ui, |ui| app.show_two_pane(ui, "This computer"));
            },
        );
        output.textures_delta.clear();
        let activity = output
            .shapes
            .iter()
            .find_map(|clipped| {
                let egui::Shape::Text(text) = &clipped.shape else {
                    return None;
                };
                (text.galley.job.text == "Transfer activity").then_some(text.pos)
            })
            .expect("missing activity header");
        assert!(
            viewport.contains(activity),
            "activity header outside viewport: {activity:?}"
        );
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
                    None,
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
                                    None,
                                    false,
                                    None,
                                    pane_h,
                                );
                            },
                        );
                        ui.allocate_ui_with_layout(
                            vec2(PANE_GAP, pane_h),
                            Layout::top_down(Align::Center),
                            |_| {},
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
                                    None,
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

    #[test]
    fn format_audit_pill_reports_synced_mismatch_and_double_send_states() {
        let synced = crate::sync::FolderSyncAudit {
            verified_files: 4,
            matched_dirs: 1,
            hash_supported: true,
            ..Default::default()
        };
        let (label, fg, _, tip) = format_audit_pill(&Ok(synced), "laptop", "studio");
        assert_eq!(label, "✓ 100% synced · 4 files identical");
        assert_eq!(fg, theme::GREEN);
        assert!(tip.contains("4 files verified byte-for-byte identical"));

        let mismatch = crate::sync::FolderSyncAudit {
            verified_files: 3,
            content_mismatch: vec!["nested/clip.mp4".into()],
            double_sends_remote: vec![crate::sync::DuplicateFile {
                path: "clip (1).mp4".into(),
                original: "clip.mp4".into(),
                identical_content: Some(true),
            }],
            only_remote: vec!["leftover.tmp".into()],
            hash_supported: true,
            ..Default::default()
        };
        let (label, fg, _, tip) = format_audit_pill(&Ok(mismatch), "laptop", "studio");
        assert_eq!(label, "50% synced · 3 issues");
        assert_eq!(fg, theme::RED);
        assert!(tip.contains("nested/clip.mp4"));
        assert!(tip.contains("clip (1).mp4 (identical to clip.mp4)"));
        assert!(tip.contains("leftover.tmp"));
    }

    #[test]
    fn drives_are_detected_labeled_and_matched_by_longest_prefix() {
        let unix_home = Some("/home/wong");
        let win_home = Some(r"C:\Users\wong");
        assert!(is_drive_place(r"C:\", win_home));
        assert!(is_drive_place(r"D:\", win_home));
        assert!(is_drive_place("/", unix_home));
        assert!(is_drive_place("/Volumes/SSD", unix_home));
        assert!(is_drive_place("/mnt/games", unix_home));
        assert!(is_drive_place("/media/wong/USB", unix_home));
        assert!(is_drive_place("/run/media/wong/New Volume", unix_home));
        assert!(is_drive_place("/data", unix_home));
        assert!(!is_drive_place("/home/wong/Downloads", unix_home));
        assert!(!is_drive_place(r"C:\Users\wong\Downloads", win_home));

        assert_eq!(drive_label(r"d:\"), "D:");
        assert_eq!(drive_label("/"), "Root /");
        assert_eq!(drive_label("/Volumes/SSD"), "SSD");
        assert_eq!(drive_label("/mnt/games"), "games");
        assert_eq!(drive_label("/run/media/wong/New Volume"), "New Volume");

        assert_eq!(
            active_drive_path(r"D:\Received\renders", &[r"C:\", r"D:\", r"E:\"]),
            Some(r"D:\")
        );
        assert_eq!(
            active_drive_path("/mnt/games/Steam", &["/", "/mnt/games", "/media/usb"]),
            Some("/mnt/games")
        );
        assert_eq!(
            active_drive_path(
                "/run/media/wong/New Volume/garena games",
                &["/", "/run/media/wong/New Volume"]
            ),
            Some("/run/media/wong/New Volume")
        );
        assert_eq!(
            active_drive_path("/home/wong/Videos", &["/", "/mnt/games"]),
            Some("/")
        );
    }

    #[test]
    fn pane_renders_mounted_volume_chips_without_clipping() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut pane = PaneState {
            list: Some(FolderList {
                path: "/home/wong".into(),
                parent: Some("/home".into()),
                folders: vec!["Documents".into()],
                places: vec![
                    "/home/wong".into(),
                    "/home/wong/Downloads".into(),
                    "/".into(),
                    "/run/media/wong/New Volume".into(),
                ],
            }),
            ..Default::default()
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(420.0, 400.0))),
                ..Default::default()
            },
            |ui| {
                show_pane(
                    ui,
                    "linux_pane",
                    "wong-linux",
                    "remote",
                    &mut pane,
                    false,
                    &[],
                    &std::collections::HashMap::new(),
                    false,
                    "room-pc",
                    "Get",
                    None,
                    true,
                    None,
                    380.0,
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
        assert!(texts.iter().any(|t| t == "Drives"), "texts: {texts:?}");
        assert!(texts.iter().any(|t| t == "Root /"), "texts: {texts:?}");
        assert!(texts.iter().any(|t| t == "New Volume"), "texts: {texts:?}");
    }

    #[test]
    fn fast_sync_is_default_and_deep_verify_apply_uses_standard_mode() {
        let mut browser = TwoPaneBrowser::new("studio".into());
        assert!(browser.sync_fast_names_and_sizes);
        assert_eq!(
            browser.sync_compare_mode(),
            crate::sync::FolderCompareMode::NamesAndSizes
        );
        assert_eq!(
            browser.apply_compare_mode(),
            crate::sync::FolderCompareMode::NamesAndSizes
        );

        browser.local.list = Some(FolderList {
            path: "/local/dir".into(),
            parent: None,
            folders: vec![],
            places: vec![],
        });
        browser.remote.list = Some(FolderList {
            path: "/remote/dir".into(),
            parent: None,
            folders: vec![],
            places: vec![],
        });
        browser.sync_cache = Some((
            "/local/dir".into(),
            "/remote/dir".into(),
            crate::sync::FolderSyncCache::default(),
        ));
        assert!(browser.current_sync_cache().is_some());

        // An explicit Deep verify audit finding a content mismatch must apply
        // with Standard mode so Mirror/Merge repairs the mismatch.
        browser.sync_audit_result = Some(FolderAuditResult {
            local: "/local/dir".into(),
            remote: "/remote/dir".into(),
            outcome: Ok(crate::sync::FolderSyncAudit {
                content_mismatch: vec!["clip.mp4".into()],
                hash_supported: true,
                deep_verified: true,
                compare_mode: crate::sync::FolderCompareMode::DeepHash,
                ..Default::default()
            }),
        });
        assert_eq!(
            browser.apply_compare_mode(),
            crate::sync::FolderCompareMode::Standard
        );

        // Navigating clears cached audit/hash state for the previous pair while
        // preserving the user's Fast sync preference.
        browser.clear_sync();
        assert!(browser.current_sync_cache().is_none());
        assert!(browser.sync_fast_names_and_sizes);

        // Unchecking Fast sync switches both scan and apply to Standard mode.
        browser.sync_fast_names_and_sizes = false;
        assert_eq!(
            browser.sync_compare_mode(),
            crate::sync::FolderCompareMode::Standard
        );
        assert_eq!(
            browser.apply_compare_mode(),
            crate::sync::FolderCompareMode::Standard
        );

        // Fast sync pill wording reflects name-and-size matching rather than SHA-256.
        let fast_audit = crate::sync::FolderSyncAudit {
            verified_files: 5,
            matched_dirs: 2,
            hash_supported: false,
            compare_mode: crate::sync::FolderCompareMode::NamesAndSizes,
            ..Default::default()
        };
        let (label, fg, _, tip) = format_audit_pill(&Ok(fast_audit), "laptop", "studio");
        assert_eq!(label, "✓ 100% synced · 5 files matched");
        assert_eq!(fg, theme::GREEN);
        assert!(tip.contains("name and size"));

        // Standard audit with unverified files never claims 100% synced.
        let unverified_audit = crate::sync::FolderSyncAudit {
            verified_files: 1,
            unverified_files: 2,
            hash_supported: false,
            compare_mode: crate::sync::FolderCompareMode::Standard,
            ..Default::default()
        };
        let (label, fg, _, _) = format_audit_pill(&Ok(unverified_audit), "laptop", "studio");
        assert_eq!(label, "Update host to verify");
        assert_eq!(fg, theme::AMBER);
    }
}
