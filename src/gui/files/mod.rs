//! Browse both computers, copy selected items, and follow transfer activity.

mod sync_panel;
mod view;

use std::collections::BTreeSet;
use std::time::Instant;

use anyhow::Result;
use eframe::egui::{
    self, CornerRadius, CursorIcon, Rect, Role, Sense, Stroke, StrokeKind, Ui, Vec2, WidgetInfo,
    pos2, vec2,
};

use crate::gui::task::{BgTask, PollState};
use crate::gui::widgets::{self, Icon};
use crate::gui::{Gui, push_log, theme};
use crate::proto::{FolderDates, FolderList, RemoteFile};

pub(in crate::gui) use sync_panel::FolderSyncState;
pub(in crate::gui) use view::{
    Breadcrumb, breadcrumbs, paint_progress_bar, set_text_cursor_end, speed_limit_button,
};

type DirResult = Result<crate::transfer::DirectoryListing>;

pub(super) const FILE_ROW_HEIGHT: f32 = 27.0;
pub(super) const PANE_GAP: f32 = 10.0;
pub(super) const STACK_BELOW: f32 = 740.0;
pub(super) const ACTIVITY_ROW_HEIGHT: f32 = 111.0;
pub(super) const SPEED_PRESETS_MBPS: &[f64] = &[5.0, 10.0, 25.0, 50.0, 100.0];
pub(super) const DRAG_THRESHOLD_PX: f32 = 4.0;

#[derive(Clone)]
pub(super) struct PaneEntry {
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
pub(super) enum Column {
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
pub(super) struct Navigation {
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ActivePane {
    #[default]
    Local,
    Remote,
}

#[derive(Default)]
pub(super) struct PaneState {
    list: Option<FolderList>,
    files: Vec<RemoteFile>,
    dates: FolderDates,
    selected: BTreeSet<String>,
    last_clicked: Option<usize>,
    error: Option<String>,
    editing_path: bool,
    focus_path_edit: bool,
    typed: String,
    filter: String,
    focus_filter: bool,
    history: Vec<String>,
    history_position: usize,
    sort: Column,
    descending: bool,
    /// Monotonic revision bumped whenever listing or sort order changes.
    rev: u64,
    cached_sorted: Option<(u64, std::sync::Arc<Vec<PaneEntry>>)>,
    cached_filtered: Option<(u64, String, std::sync::Arc<Vec<PaneEntry>>)>,
}

fn cmp_ignore_case(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        for (&ab, &bb) in a.as_bytes().iter().zip(b.as_bytes()) {
            let ord = ab.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        a.len().cmp(&b.len())
    } else {
        a.to_lowercase().cmp(&b.to_lowercase())
    }
}

pub(in crate::gui) fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
    } else {
        haystack.to_lowercase().contains(&needle.to_lowercase())
    }
}

pub(super) fn looks_like_path(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return false;
    }
    let bytes = trimmed.as_bytes();
    trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.starts_with('~')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

impl PaneState {
    fn entries(&self) -> Vec<PaneEntry> {
        let cap = self.list.as_ref().map_or(0, |l| l.folders.len()) + self.files.len();
        let mut out = Vec::with_capacity(cap);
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
                    Column::Name => cmp_ignore_case(&a.name, &b.name),
                    Column::Type => cmp_ignore_case(a.file_type(), b.file_type()),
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

    fn entry_count(&self) -> usize {
        self.list.as_ref().map_or(0, |l| l.folders.len()) + self.files.len()
    }

    #[cfg(test)]
    fn filtered_entries(&self) -> Vec<PaneEntry> {
        let query = self.filter.trim();
        let mut out = self.entries();
        if !query.is_empty() {
            out.retain(|entry| contains_ignore_case(&entry.name, query));
        }
        out
    }

    /// Returns cached sorted & filtered entries, rebuilding only when the
    /// directory listing, sort order, or filter text changes.
    fn filtered_entries_cached(&mut self) -> std::sync::Arc<Vec<PaneEntry>> {
        let rev = self.rev;
        let query = self.filter.trim();
        if let Some((cached_rev, cached_query, entries)) = &self.cached_filtered
            && *cached_rev == rev
            && cached_query == query
        {
            return std::sync::Arc::clone(entries);
        }
        let sorted = if let Some((cached_rev, entries)) = &self.cached_sorted
            && *cached_rev == rev
        {
            std::sync::Arc::clone(entries)
        } else {
            let built = std::sync::Arc::new(self.entries());
            self.cached_sorted = Some((rev, std::sync::Arc::clone(&built)));
            built
        };
        let filtered = if query.is_empty() {
            sorted
        } else {
            let out: Vec<PaneEntry> = sorted
                .iter()
                .filter(|entry| contains_ignore_case(&entry.name, query))
                .cloned()
                .collect();
            std::sync::Arc::new(out)
        };
        self.cached_filtered = Some((rev, query.to_owned(), std::sync::Arc::clone(&filtered)));
        filtered
    }

    fn sort_by(&mut self, column: Column) {
        self.descending = self.sort == column && !self.descending;
        self.sort = column;
        self.last_clicked = None;
        self.rev = self.rev.wrapping_add(1);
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
        self.focus_path_edit = false;
        match result {
            Ok((list, files, dates)) => {
                if self.current_path() != Some(&list.path) {
                    self.selected.clear();
                    self.filter.clear();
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
                self.rev = self.rev.wrapping_add(1);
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
pub(super) enum RemoteOverlay {
    Verified,
    Active(u8),
    Queued,
    Skipped,
}

/// How an item in one pane compares against the folder currently open in the
/// opposite pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CrossPaneMatch {
    /// Same-named file with identical byte length exists in the other folder.
    SameSize,
    /// Same-named file exists in the other folder, but its byte length differs.
    DifferentSize(u64),
    /// Same-named subfolder exists in both folders.
    BothDirs,
}

/// Folder-level match summary between the local and remote panes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FolderComparison {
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

/// An in-flight drag of one or more items from one pane toward the other.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PaneDrag {
    pub(super) source: ActivePane,
    pub(super) source_dir: String,
    pub(super) items: Vec<String>,
    /// True when `items` came from the pane's current multi-selection so we
    /// clear that selection after a successful drop.
    pub(super) from_selection: bool,
    pub(super) origin: egui::Pos2,
    /// Becomes true once the pointer moves past `DRAG_THRESHOLD_PX` from `origin`.
    pub(super) active: bool,
}

/// Describes whether a pane can currently accept a drag-and-drop operation.
#[derive(Clone, Copy)]
pub(super) struct DropTargetState<'a> {
    pub(super) pointer_pos: Option<egui::Pos2>,
    pub(super) banner: &'a str,
    /// Highlight the pane even when `pointer_pos` is outside it (used when OS
    /// files are hovered anywhere over the window).
    pub(super) highlight_anywhere: bool,
}

/// Actions returned from a single pane.
#[derive(Default)]
pub(super) struct PaneAction {
    pub(super) nav: Option<Navigation>,
    pub(super) transfer_selected: bool,
    pub(super) interacted: bool,
    pub(super) hovered: bool,
    pub(super) drag_started: Option<(Vec<String>, bool, egui::Pos2)>,
    pub(super) drop_hovered: bool,
    pub(super) drop_subfolder: Option<String>,
}

type MatchMap = std::sync::Arc<std::collections::HashMap<String, CrossPaneMatch>>;

struct ComparisonCache {
    local_rev: u64,
    remote_rev: u64,
    comparison: FolderComparison,
    local_matches: MatchMap,
    remote_matches: MatchMap,
}

/// State for the split two-pane file browser.
pub(in crate::gui) struct TwoPaneBrowser {
    pub(in crate::gui) device: String,
    local: PaneState,
    remote: PaneState,
    active_pane: ActivePane,
    last_hovered_pane: Option<ActivePane>,
    drag: Option<PaneDrag>,
    /// Last remote subfolder hovered while external OS files were dragged over
    /// the window, preserved in case the final drop event has no pointer pos.
    last_os_drop_subfolder: Option<String>,
    remote_pending: Option<(Navigation, BgTask<DirResult>)>,
    /// Saved custom send folder we tried to open initially; if it fails, fall back to home.
    initial_remote_fallback: Option<String>,
    /// Silent background refresh of the remote folder (updates newly mounted
    /// drives and files without showing the loading spinner).
    remote_bg_refresh: Option<(String, BgTask<DirResult>)>,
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
    /// Cached cross-pane comparison maps, keyed by `(local.rev, remote.rev)`.
    comparison_cache: Option<ComparisonCache>,
    /// Cached free space for the local folder, refreshed on navigation/polls.
    local_free_cache: Option<(String, Option<u64>, Instant)>,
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
            active_pane: ActivePane::Local,
            last_hovered_pane: None,
            drag: None,
            last_os_drop_subfolder: None,
            remote_pending: None,
            initial_remote_fallback: None,
            remote_bg_refresh: None,
            last_local_drive_poll: Some(now),
            last_remote_drive_poll: Some(now),
            known_local_drives,
            was_focused: true,
            seen_finished_transfers: BTreeSet::new(),
            comparison_cache: None,
            local_free_cache: None,
        }
    }

    fn cached_comparison(&mut self) -> (Option<FolderComparison>, MatchMap, MatchMap) {
        if self.local.list.is_none() || self.remote.list.is_none() {
            return (None, std::sync::Arc::default(), std::sync::Arc::default());
        }
        let key = (self.local.rev, self.remote.rev);
        if let Some(cached) = &self.comparison_cache
            && (cached.local_rev, cached.remote_rev) == key
        {
            return (
                Some(cached.comparison),
                std::sync::Arc::clone(&cached.local_matches),
                std::sync::Arc::clone(&cached.remote_matches),
            );
        }
        let (comparison, lm, rm) = compare_panes_with_maps(&self.local, &self.remote);
        let local_matches = std::sync::Arc::new(lm);
        let remote_matches = std::sync::Arc::new(rm);
        self.comparison_cache = Some(ComparisonCache {
            local_rev: key.0,
            remote_rev: key.1,
            comparison,
            local_matches: std::sync::Arc::clone(&local_matches),
            remote_matches: std::sync::Arc::clone(&remote_matches),
        });
        (Some(comparison), local_matches, remote_matches)
    }

    fn cached_local_free(&mut self) -> Option<u64> {
        let path = self.local.current_path()?;
        if let Some((cached_path, free, at)) = &self.local_free_cache
            && cached_path == path
            && at.elapsed() < std::time::Duration::from_secs(5)
        {
            return *free;
        }
        let free = crate::transfer::available_space(std::path::Path::new(path));
        self.local_free_cache = Some((path.to_owned(), free, Instant::now()));
        free
    }

    fn load_local(&mut self, nav: Navigation) {
        self.local
            .apply_listing(crate::transfer::list_dir(nav.path.as_deref()), nav);
        self.local_free_cache = None;
    }

    fn load_remote(
        &mut self,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        port: u16,
        nav: Navigation,
    ) {
        self.remote.editing_path = false;
        self.remote.focus_path_edit = false;
        self.remote_bg_refresh = None;
        self.last_remote_drive_poll = Some(Instant::now());
        let path = nav.path.clone();
        let device = self.device.clone();
        let pending = BgTask::spawn(rt, ctx, async move {
            crate::transfer::remote_dir_with_dates(&device, port, path).await
        });
        self.remote_pending = Some((nav, pending));
    }

    fn start_remote_bg_refresh(
        &mut self,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        port: u16,
        path: String,
    ) {
        let device = self.device.clone();
        let path_req = path.clone();
        let pending = BgTask::spawn(rt, ctx, async move {
            crate::transfer::remote_dir_with_dates(&device, port, Some(path_req)).await
        });
        self.remote_bg_refresh = Some((path, pending));
    }

    fn poll_remote(
        &mut self,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        port: u16,
    ) -> Option<String> {
        let mut fallback_notice = None;
        if let Some((_, pending)) = &mut self.remote_pending {
            let result = match pending.poll_state() {
                PollState::Ready(result) => Some(result),
                PollState::Closed => Some(Err(anyhow::anyhow!("Could not read the remote folder"))),
                PollState::Pending => None,
            };
            if let Some(result) = result
                && let Some((nav, _)) = self.remote_pending.take()
            {
                if result.is_err()
                    && self.remote.list.is_none()
                    && let Some(stale) = self.initial_remote_fallback.take()
                {
                    fallback_notice = Some(format!(
                        "Saved folder {stale} wasn't found on {} — opened its home folder instead.",
                        self.device
                    ));
                    self.load_remote(rt, ctx, port, Navigation::default());
                } else {
                    if result.is_ok() {
                        self.initial_remote_fallback = None;
                    }
                    self.remote.apply_listing(result, nav);
                }
            }
        }

        if let Some((_, pending)) = &mut self.remote_bg_refresh {
            match pending.poll_state() {
                PollState::Ready(result) => {
                    if let Some((expected, _)) = self.remote_bg_refresh.take()
                        && let Ok(listing) = result
                        && !self.remote.editing_path
                        && self.remote.current_path() == Some(expected.as_str())
                    {
                        self.remote
                            .apply_listing(Ok(listing), Navigation::to(Some(expected)));
                    }
                }
                PollState::Closed => {
                    self.remote_bg_refresh = None;
                }
                PollState::Pending => {}
            }
        }
        fallback_notice
    }

    fn refresh_after_sync(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context, port: u16) {
        let local_cur = self.local.current_path().map(str::to_owned);
        let remote_path = self.remote.current_path().map(str::to_owned);
        self.load_local(Navigation::to(local_cur));
        if let Some(path) = remote_path {
            self.load_remote(rt, ctx, port, Navigation::to(Some(path)));
        }
    }
}

impl Gui {
    /// Polls any background folder sync or Deep verify task (even when the user
    /// hid the popup or left the file browser).
    pub(super) fn poll_folder_sync(&mut self, ctx: &egui::Context) {
        let sync_panel::SyncPollOutcome {
            refresh_pair,
            log_line,
            notice: sync_notice,
        } = self.folder_sync.poll();
        if let Some(line) = log_line {
            push_log(&self.log, line);
        }
        if let Some(msg) = sync_notice {
            self.notice = Some(msg);
        }
        if let Some((device, local, remote)) = refresh_pair
            && let Some(browser) = &mut self.two_pane
            && browser.device == device
            && browser.local.current_path() == Some(local.as_str())
            && browser.remote.current_path() == Some(remote.as_str())
        {
            browser.refresh_after_sync(self.rt.handle(), ctx, self.remote_port);
        }
    }

    /// Opens the split file browser for `device`.
    pub(super) fn open_two_pane(&mut self, ctx: &egui::Context, device: String) {
        let mut browser = TwoPaneBrowser::new(device.clone());
        browser.load_local(Navigation::default());
        browser.seen_finished_transfers = self.finished_transfer_ids();
        let remote_start = self.send_folder_for(&device).map(str::to_owned);
        browser.initial_remote_fallback = remote_start.clone();
        browser.load_remote(
            self.rt.handle(),
            ctx,
            self.remote_port,
            Navigation::to(remote_start),
        );
        self.two_pane = Some(browser);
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

    pub(super) fn show_sync_dialog(&mut self, ctx: &egui::Context, me: &str) {
        let rt = self.rt.handle().clone();
        let port = self.remote_port;
        let selected = self.selection.device.clone();
        let default_route = self.route;
        let route_for = |device: &str| {
            if device == selected {
                default_route
            } else {
                crate::routes::get(device).map_or(default_route, |choice| choice.route)
            }
        };
        let two_pane = self.two_pane.as_ref();
        self.folder_sync
            .show_dialog(&rt, ctx, port, route_for, two_pane, me);
    }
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
pub(in crate::gui) fn join_remote(dir: &str, name: &str) -> String {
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

pub(in crate::gui) fn is_drive_place(path: &str, home: Option<&str>) -> bool {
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

pub(in crate::gui) fn place_name(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(path)
}

pub(in crate::gui) fn drive_label(path: &str) -> String {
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

pub(in crate::gui) fn active_drive_path<'a>(current: &str, drives: &[&'a str]) -> Option<&'a str> {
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

pub(in crate::gui) fn drive_chip(
    ui: &mut Ui,
    label: &str,
    full_path: &str,
    active: bool,
    enabled: bool,
) -> bool {
    let font = if active {
        theme::semibold(12.0)
    } else {
        theme::regular(12.0)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, theme::TEXT);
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
    response.widget_info(|| WidgetInfo::selected(Role::RadioButton, enabled, active, full_path));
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
                Stroke::new(1.0, theme::CONTROL_BORDER),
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
        if enabled && response.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(1.5),
                CornerRadius::same(7),
                Stroke::new(2.0, theme::ACCENT),
                StrokeKind::Outside,
            );
        }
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
pub(in crate::gui) fn split_breadcrumbs(path: &str) -> Vec<(String, String)> {
    if path.is_empty() {
        return Vec::new();
    }
    let is_windows =
        !path.starts_with('/') && (path.contains('\\') || path.as_bytes().get(1) == Some(&b':'));
    let sep = if is_windows { '\\' } else { '/' };
    let mut result = Vec::new();
    let mut acc = String::new();

    if !is_windows && path.starts_with('/') {
        acc.push('/');
        result.push(("/".to_owned(), "/".to_owned()));
    }

    let mut parts = path
        .split(|c| c == '/' || is_windows && c == '\\')
        .filter(|p| !p.is_empty());
    // A UNC share is the first navigable folder. Its leading separators are significant.
    if path.starts_with(r"\\") {
        let (Some(server), Some(share)) = (parts.next(), parts.next()) else {
            return vec![(path.to_owned(), path.to_owned())];
        };
        acc = format!(r"\\{server}\{share}");
        result.push((acc.clone(), acc.clone()));
    }
    for part in parts {
        if is_windows && acc.is_empty() && part.ends_with(':') {
            acc = format!("{part}\\");
            result.push((part.to_owned(), acc.clone()));
            continue;
        }
        if !acc.is_empty() && !acc.ends_with(sep) {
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
    use std::collections::{HashMap, HashSet};
    let cap = pane.list.as_ref().map_or(0, |l| l.folders.len()) + pane.files.len();
    let mut map = HashMap::with_capacity(cap);
    let other_dirs: HashSet<&str> = other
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

/// Computes both per-pane match maps and the overall folder comparison in one pass,
/// without sorting or cloning `PaneEntry` lists.
pub(super) fn compare_panes_with_maps(
    local: &PaneState,
    remote: &PaneState,
) -> (
    FolderComparison,
    std::collections::HashMap<String, CrossPaneMatch>,
    std::collections::HashMap<String, CrossPaneMatch>,
) {
    let local_map = pane_match_map(local, remote);
    let remote_map = pane_match_map(remote, local);
    let mut matched = 0usize;
    let mut diff_size = 0usize;
    let mut only_local = 0usize;
    let local_dirs = local
        .list
        .as_ref()
        .map_or(&[][..], |l| l.folders.as_slice());
    for name in local_dirs
        .iter()
        .map(String::as_str)
        .chain(local.files.iter().map(|f| f.name.as_str()))
    {
        match local_map.get(name) {
            Some(CrossPaneMatch::SameSize | CrossPaneMatch::BothDirs) => matched += 1,
            Some(CrossPaneMatch::DifferentSize(_)) => diff_size += 1,
            None => only_local += 1,
        }
    }
    let remote_dirs = remote
        .list
        .as_ref()
        .map_or(&[][..], |l| l.folders.as_slice());
    let only_remote = remote_dirs
        .iter()
        .map(String::as_str)
        .chain(remote.files.iter().map(|f| f.name.as_str()))
        .filter(|name| !remote_map.contains_key(*name))
        .count();
    let total = matched + diff_size + only_local + only_remote;
    let percent = (matched * 100)
        .checked_div(total)
        .map_or(100, |p| p.min(100) as u8);
    (
        FolderComparison {
            matched,
            diff_size,
            only_local,
            only_remote,
            percent,
        },
        local_map,
        remote_map,
    )
}

/// Compares the entries in `local` and `remote` folders to compute how many
/// items match, differ in size, or exist only on one side, plus an overall
/// match percentage (`0..=100`).
#[cfg(test)]
fn compare_panes(local: &PaneState, remote: &PaneState) -> FolderComparison {
    compare_panes_with_maps(local, remote).0
}

#[cfg(test)]
mod tests {
    use super::sync_panel::*;
    use super::view::*;
    use super::*;
    use eframe::egui::{Align, Layout, Margin};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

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
    fn breadcrumbs_preserve_share_roots_and_unix_backslashes() {
        let share = split_breadcrumbs(r"\\server\share\photos\2026");
        assert_eq!(share[0].1, r"\\server\share");
        assert_eq!(share[1].1, r"\\server\share\photos");
        let unix = split_breadcrumbs(r"/home/a\b/photos");
        assert_eq!(unix[2].0, r"a\b");
        assert_eq!(unix[3].1, r"/home/a\b/photos");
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
                        None,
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
                    None,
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
        assert!(texts.iter().any(|t| t == "Queued"), "texts: {texts:?}");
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
                                    None,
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
                                    None,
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
    fn format_audit_pill_reports_synced_mismatch_and_cancelled_states() {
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
            only_remote: vec!["leftover.tmp".into()],
            hash_supported: true,
            ..Default::default()
        };
        let (label, fg, _, tip) = format_audit_pill(&Ok(mismatch), "laptop", "studio");
        assert_eq!(label, "60% synced · 2 issues");
        assert_eq!(fg, theme::RED);
        assert!(tip.contains("nested/clip.mp4"));
        assert!(tip.contains("leftover.tmp"));

        let cancelled = crate::sync::FolderSyncAudit {
            verified_files: 3,
            only_local: vec!["remaining.bin".into()],
            cancelled: true,
            compare_mode: crate::sync::FolderCompareMode::NamesAndSizes,
            ..Default::default()
        };
        let (label, fg, _, tip) = format_audit_pill(&Ok(cancelled), "laptop", "studio");
        assert_eq!(label, "Cancelled · 75% synced");
        assert_eq!(fg, theme::AMBER);
        assert!(tip.contains("1 remaining"));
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
                    None,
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
    fn folder_sync_state_defaults_to_names_and_sizes_and_repairs_deep_verify_mismatches() {
        let mut sync_state = FolderSyncState::default();
        assert!(!sync_state.is_running());
        assert_eq!(
            sync_state.apply_compare_mode_for("studio", "/local/dir", "/remote/dir"),
            crate::sync::FolderCompareMode::NamesAndSizes
        );

        sync_state.cache = Some((
            "studio".into(),
            "/local/dir".into(),
            "/remote/dir".into(),
            crate::sync::FolderSyncCache::default(),
        ));
        assert!(
            sync_state
                .cache_for("studio", "/local/dir", "/remote/dir")
                .is_some()
        );
        assert!(
            sync_state
                .cache_for("studio", "/other/dir", "/remote/dir")
                .is_none()
        );

        // An explicit Deep verify audit finding a content mismatch must apply
        // with Standard mode so Keep all / Mirror repairs the mismatch.
        sync_state.audit_result = Some(FolderAuditResult {
            device: "studio".into(),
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
            sync_state.apply_compare_mode_for("studio", "/local/dir", "/remote/dir"),
            crate::sync::FolderCompareMode::Standard
        );
        assert_eq!(
            sync_state.apply_compare_mode_for("studio", "/other/dir", "/remote/dir"),
            crate::sync::FolderCompareMode::NamesAndSizes
        );

        // Header progress pill shows concise percentage and cancelling state.
        let p = crate::sync::FolderSyncProgress {
            stage: "Sending files…".into(),
            done: 21,
            total: 50,
        };
        assert_eq!(format_header_sync_pill(&p, false, false), "Syncing 42%");
        assert_eq!(format_header_sync_pill(&p, true, false), "Verifying 42%");
        assert_eq!(format_header_sync_pill(&p, false, true), "Cancelling…");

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

    #[test]
    fn hidden_background_sync_survives_switching_devices_and_supports_cancel() {
        let ctx = egui::Context::default();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.open_two_pane(&ctx, "room-pc".into());

        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = app
            .rt
            .spawn(async {
                std::future::pending::<()>().await;
            })
            .abort_handle();
        app.folder_sync.popup_open = true;
        app.folder_sync.apply_task = Some(FolderSyncApplyTask {
            device: "room-pc".into(),
            local: "/local/photos".into(),
            remote: r"D:\Photos".into(),
            mode: crate::sync::FolderSyncMode::MergeBothWays {
                conflict: crate::sync::MergeConflict::Newer,
            },
            compare_mode: crate::sync::FolderCompareMode::NamesAndSizes,
            progress: crate::sync::FolderSyncProgress {
                stage: "Sending files…".into(),
                done: 21,
                total: 50,
            },
            cancel: cancel.clone(),
            cancelling: false,
            rx,
            handle,
        });

        // Hiding the popup and switching to another device keeps the sync alive.
        app.folder_sync.popup_open = false;
        app.select_device("macbook", false);
        assert!(app.two_pane.is_none());
        assert!(app.folder_sync.is_running());
        assert!(!app.idle_for_restart());
        let (pill, _) = app.folder_sync.running_pill().unwrap();
        assert_eq!(pill, "Syncing 42%");

        // Requesting cancel signals the cooperative flag and updates the pill.
        app.folder_sync
            .apply_task
            .as_mut()
            .unwrap()
            .request_cancel();
        assert!(cancel.load(Ordering::Relaxed));
        let (pill, _) = app.folder_sync.running_pill().unwrap();
        assert_eq!(pill, "Cancelling…");
    }

    #[test]
    fn file_search_helpers_match_case_insensitively_and_detect_paths() {
        assert!(contains_ignore_case("Intro_Final.MP4", "intro"));
        assert!(contains_ignore_case("Intro_Final.MP4", "MP4"));
        assert!(contains_ignore_case("Intro_Final.MP4", ""));
        assert!(!contains_ignore_case("hi", "longer"));
        assert!(contains_ignore_case("Café.txt", "café"));

        assert!(looks_like_path("/home/wong/Downloads"));
        assert!(looks_like_path("~/Documents"));
        assert!(looks_like_path(r"D:\Photos"));
        assert!(looks_like_path("C:"));
        assert!(looks_like_path("sub/folder"));
        assert!(!looks_like_path("report.pdf"));
        assert!(!looks_like_path("   "));
    }

    #[test]
    fn pane_filter_clears_on_folder_change_and_survives_same_folder_refresh() {
        let mut pane = PaneState::default();
        let make = |path: &str| {
            Ok((
                FolderList {
                    path: path.into(),
                    parent: Some("/home/wong".into()),
                    folders: vec!["renders".into()],
                    places: vec!["/home/wong".into()],
                },
                crate::proto::FolderFiles {
                    files: vec![
                        RemoteFile {
                            name: "intro.mp4".into(),
                            bytes: 100,
                        },
                        RemoteFile {
                            name: "notes.txt".into(),
                            bytes: 50,
                        },
                    ],
                },
                FolderDates::default(),
            ))
        };
        pane.apply_listing(make("/home/wong/Videos"), Navigation::default());
        pane.filter = "intro".into();
        let filtered = pane.filtered_entries();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "intro.mp4");

        // Same-folder refresh keeps the active filter.
        pane.apply_listing(
            make("/home/wong/Videos"),
            Navigation::to(Some("/home/wong/Videos".into())),
        );
        assert_eq!(pane.filter, "intro");

        // Navigating to a different folder clears the filter.
        pane.apply_listing(
            make("/home/wong/Documents"),
            Navigation::to(Some("/home/wong/Documents".into())),
        );
        assert!(pane.filter.is_empty());
    }

    #[test]
    fn typing_directly_filters_files_without_clicking_edit_and_escape_clears_first() {
        let ctx = egui::Context::default();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        theme::apply(&ctx);

        let mut browser = TwoPaneBrowser::new("room-pc".into());
        browser.local.list = Some(FolderList {
            path: "/home/wong/Videos".into(),
            parent: Some("/home/wong".into()),
            folders: vec!["thumbs".into()],
            places: vec!["/home/wong".into()],
        });
        browser.local.files = vec![
            RemoteFile {
                name: "intro.mp4".into(),
                bytes: 1_000,
            },
            RemoteFile {
                name: "notes.txt".into(),
                bytes: 200,
            },
        ];
        browser.remote.list = Some(FolderList {
            path: r"D:\Photos".into(),
            parent: Some(r"D:\".into()),
            folders: vec![],
            places: vec![r"D:\".into()],
        });
        browser.remote.files = vec![RemoteFile {
            name: "sunset.jpg".into(),
            bytes: 500,
        }];
        app.two_pane = Some(browser);

        let viewport = Rect::from_min_size(egui::Pos2::ZERO, vec2(960.0, 520.0));
        let run_frame = |app: &mut Gui, events: Vec<egui::Event>| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(viewport),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        app.show_two_pane(ui, "This computer");
                    });
                },
            );
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some(t.galley.job.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        // Initial render has an inline Search files input.
        let texts = run_frame(&mut app, vec![]);
        assert!(
            texts.iter().any(|t| t == "Search files"),
            "missing inline search field: {texts:?}"
        );

        // Typing 'i' without focusing anything feeds the local pane's search box immediately.
        let _ = run_frame(&mut app, vec![egui::Event::Text("i".into())]);
        assert_eq!(app.two_pane.as_ref().unwrap().local.filter, "i");

        // Next character appends in order because the search box now has focus with cursor at end.
        let texts = run_frame(&mut app, vec![egui::Event::Text("n".into())]);
        assert_eq!(app.two_pane.as_ref().unwrap().local.filter, "in");
        assert!(texts.iter().any(|t| t == "intro.mp4"), "texts: {texts:?}");
        assert!(
            !texts.iter().any(|t| t == "notes.txt"),
            "non-matching file should be hidden: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("1 of 3 items")),
            "footer should report filtered count: {texts:?}"
        );

        // First Escape clears the search without closing the file browser.
        let _ = run_frame(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(app.two_pane.is_some());
        assert!(app.two_pane.as_ref().unwrap().local.filter.is_empty());

        // Second Escape closes the file browser once no filter is active.
        let _ = run_frame(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(app.two_pane.is_none());
    }

    #[test]
    fn search_enter_navigates_into_matching_folder_or_path_and_selects_unique_file() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut pane = PaneState {
            list: Some(FolderList {
                path: "/home/wong/Videos".into(),
                parent: Some("/home/wong".into()),
                folders: vec!["thumbs".into()],
                places: vec!["/home/wong".into()],
            }),
            files: vec![
                RemoteFile {
                    name: "intro.mp4".into(),
                    bytes: 1_000,
                },
                RemoteFile {
                    name: "notes.txt".into(),
                    bytes: 200,
                },
            ],
            filter: "thumbs".into(),
            focus_filter: true,
            ..Default::default()
        };

        let run = |pane: &mut PaneState, events: Vec<egui::Event>| {
            let mut action = PaneAction::default();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(460.0, 420.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    action = show_pane(
                        ui,
                        "local_pane",
                        "This computer",
                        "local",
                        pane,
                        false,
                        &[],
                        &std::collections::HashMap::new(),
                        false,
                        "room-pc",
                        "Send",
                        None,
                        false,
                        None,
                        380.0,
                        None,
                    );
                },
            );
            output.textures_delta.clear();
            action
        };

        // Frame 1 gives focus to the search box.
        let _ = run(&mut pane, vec![]);
        // Frame 2 presses Enter to open the matching folder.
        let enter_event = vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        let action = run(&mut pane, enter_event.clone());
        assert_eq!(
            action.nav.and_then(|n| n.path),
            Some("/home/wong/Videos/thumbs".into())
        );

        // Typing a path and pressing Enter navigates to that path.
        pane.filter = "/tmp/exports".into();
        pane.focus_filter = true;
        let _ = run(&mut pane, vec![]);
        let action = run(&mut pane, enter_event.clone());
        assert_eq!(action.nav.and_then(|n| n.path), Some("/tmp/exports".into()));

        // Typing a unique file name and pressing Enter selects that file.
        pane.filter = "intro".into();
        pane.focus_filter = true;
        let _ = run(&mut pane, vec![]);
        let action = run(&mut pane, enter_event);
        assert!(action.nav.is_none());
        assert!(pane.selected.contains("intro.mp4"));
    }

    fn make_drag_test_app() -> (egui::Context, Gui) {
        let ctx = egui::Context::default();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        theme::apply(&ctx);
        let mut browser = TwoPaneBrowser::new("room-pc".into());
        browser.local.list = Some(FolderList {
            path: "/home/wong/Videos".into(),
            parent: Some("/home/wong".into()),
            folders: vec!["thumbs".into()],
            places: vec!["/home/wong".into()],
        });
        browser.local.files = vec![
            RemoteFile {
                name: "intro.mp4".into(),
                bytes: 1_000,
            },
            RemoteFile {
                name: "notes.txt".into(),
                bytes: 200,
            },
        ];
        browser.remote.list = Some(FolderList {
            path: r"D:\Photos".into(),
            parent: Some(r"D:\".into()),
            folders: vec!["2026".into()],
            places: vec![r"D:\".into()],
        });
        browser.remote.files = vec![
            RemoteFile {
                name: "sunset.jpg".into(),
                bytes: 500,
            },
            RemoteFile {
                name: "beach.jpg".into(),
                bytes: 800,
            },
        ];
        app.two_pane = Some(browser);
        (ctx, app)
    }

    fn run_two_pane_frame(
        ctx: &egui::Context,
        app: &mut Gui,
        mut input: egui::RawInput,
    ) -> Vec<egui::epaint::ClippedShape> {
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, vec2(960.0, 520.0));
        input.screen_rect = Some(viewport);
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                app.show_two_pane(ui, "This computer");
            });
        });
        output.textures_delta.clear();
        output.shapes
    }

    fn find_text_center(shapes: &[egui::epaint::ClippedShape], needle: &str) -> egui::Pos2 {
        shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.job.text == needle => {
                    Some(t.pos + t.galley.size() * 0.5)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("could not find text {needle:?}"))
    }

    #[test]
    fn drag_local_file_to_remote_subfolder_starts_send_transfer() {
        let (ctx, mut app) = make_drag_test_app();
        let shapes = run_two_pane_frame(&ctx, &mut app, egui::RawInput::default());
        let src = find_text_center(&shapes, "intro.mp4");
        let dst_folder = find_text_center(&shapes, "2026/");

        // Press primary button on intro.mp4.
        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(src),
                    egui::Event::PointerButton {
                        pos: src,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
        );
        // Drag past threshold over the remote subfolder 2026/.
        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(dst_folder)],
                ..Default::default()
            },
        );
        // Hovering over 2026/ on the active drag frame shows the destination badge.
        let shapes = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(dst_folder)],
                ..Default::default()
            },
        );
        let drag = app
            .two_pane
            .as_ref()
            .and_then(|b| b.drag.as_ref())
            .expect("drag should be active");
        assert!(drag.active);
        assert_eq!(drag.items, vec!["intro.mp4"]);
        let texts: Vec<String> = shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|t| t == "Send to room-pc · 2026"),
            "drag badge should show destination subfolder: {texts:?}"
        );

        // Release over 2026/ to trigger send.
        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(dst_folder),
                    egui::Event::PointerButton {
                        pos: dst_folder,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
        );
        assert!(app.two_pane.as_ref().unwrap().drag.is_none());
        assert_eq!(app.sessions.len(), 1);
        let status = app.sessions[0].proc.status();
        let transfer = status.transfer.as_ref().expect("transfer status");
        assert!(!transfer.pull);
        assert_eq!(transfer.items, vec!["intro.mp4"]);
        assert_eq!(transfer.destination, r"D:\Photos\2026");
        for s in &mut app.sessions {
            s.proc.stop();
        }
    }

    #[test]
    fn drag_selected_remote_files_to_local_pane_starts_get_and_clears_selection() {
        let (ctx, mut app) = make_drag_test_app();
        {
            let remote = &mut app.two_pane.as_mut().unwrap().remote;
            remote.selected.insert("sunset.jpg".into());
            remote.selected.insert("beach.jpg".into());
        }
        let shapes = run_two_pane_frame(&ctx, &mut app, egui::RawInput::default());
        let src = find_text_center(&shapes, "sunset.jpg");
        let dst = find_text_center(&shapes, "notes.txt");

        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(src),
                    egui::Event::PointerButton {
                        pos: src,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
        );
        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(dst)],
                ..Default::default()
            },
        );
        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(dst),
                    egui::Event::PointerButton {
                        pos: dst,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
        );
        assert!(app.two_pane.as_ref().unwrap().remote.selected.is_empty());
        assert_eq!(app.sessions.len(), 1);
        let status = app.sessions[0].proc.status();
        let transfer = status.transfer.as_ref().expect("transfer status");
        assert!(transfer.pull);
        assert_eq!(transfer.items, vec!["beach.jpg", "sunset.jpg"]);
        assert_eq!(transfer.destination, "/home/wong/Videos");
        for s in &mut app.sessions {
            s.proc.stop();
        }
    }

    #[test]
    fn escape_cancels_active_file_drag_without_closing_browser() {
        let (ctx, mut app) = make_drag_test_app();
        let shapes = run_two_pane_frame(&ctx, &mut app, egui::RawInput::default());
        let src = find_text_center(&shapes, "intro.mp4");
        let mid = src + vec2(40.0, 0.0);

        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(src),
                    egui::Event::PointerButton {
                        pos: src,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
        );
        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(mid)],
                ..Default::default()
            },
        );
        assert!(app.two_pane.as_ref().unwrap().drag.is_some());

        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
        );
        assert!(app.two_pane.is_some());
        assert!(app.two_pane.as_ref().unwrap().drag.is_none());
        assert!(app.sessions.is_empty());
    }

    #[test]
    fn os_file_hover_and_drop_on_remote_subfolder_targets_subfolder() {
        let (ctx, mut app) = make_drag_test_app();
        let shapes = run_two_pane_frame(&ctx, &mut app, egui::RawInput::default());
        let dst_folder = find_text_center(&shapes, "2026/");

        // Hover an external OS file over the remote subfolder 2026/.
        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(dst_folder)],
                hovered_files: vec![egui::HoveredFile {
                    path: Some(std::path::PathBuf::from("/tmp/sample.txt")),
                    mime: String::new(),
                }],
                ..Default::default()
            },
        );
        assert_eq!(
            app.two_pane
                .as_ref()
                .unwrap()
                .last_os_drop_subfolder
                .as_deref(),
            Some("2026")
        );

        #[derive(Debug)]
        struct TestDroppedFile(std::path::PathBuf);
        impl egui::DroppedFile for TestDroppedFile {
            fn path(&self) -> &std::path::Path {
                &self.0
            }

            fn bytes(&self) -> Result<Vec<u8>, String> {
                Ok(Vec::new())
            }
        }

        // Drop the file (even without a pointer move event on the drop frame).
        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                dropped_files: vec![std::sync::Arc::new(TestDroppedFile(
                    std::path::PathBuf::from("/tmp/sample.txt"),
                ))],
                ..Default::default()
            },
        );
        assert_eq!(app.sessions.len(), 1);
        let status = app.sessions[0].proc.status();
        let transfer = status.transfer.as_ref().expect("transfer status");
        assert!(!transfer.pull);
        assert_eq!(transfer.items, vec!["sample.txt"]);
        assert_eq!(transfer.destination, r"D:\Photos\2026");
        for s in &mut app.sessions {
            s.proc.stop();
        }
    }

    #[test]
    fn drag_released_on_same_pane_does_not_start_transfer() {
        let (ctx, mut app) = make_drag_test_app();
        let shapes = run_two_pane_frame(&ctx, &mut app, egui::RawInput::default());
        let src = find_text_center(&shapes, "intro.mp4");
        let same_pane = find_text_center(&shapes, "notes.txt");

        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(src),
                    egui::Event::PointerButton {
                        pos: src,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
        );
        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(same_pane)],
                ..Default::default()
            },
        );
        let _ = run_two_pane_frame(
            &ctx,
            &mut app,
            egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(same_pane),
                    egui::Event::PointerButton {
                        pos: same_pane,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
        );
        assert!(app.two_pane.as_ref().unwrap().drag.is_none());
        assert!(app.sessions.is_empty());
    }
}
