//! Background 1-to-1 folder sync & deep verify state, tasks, and dialog UI.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use eframe::egui::{self, Align, Color32, Layout, Margin, RichText, Sense, Stroke, Ui, vec2};

use super::{TwoPaneBrowser, paint_progress_bar};
use crate::gui::theme;
use crate::gui::widgets::{self, Button, Kind};

pub(super) enum FolderAuditEvent {
    Progress(crate::sync::FolderSyncProgress),
    Done(Box<Result<crate::sync::FolderSyncAudit>>),
}

pub(super) struct FolderAuditTask {
    pub(super) device: String,
    pub(super) local: String,
    pub(super) remote: String,
    pub(super) progress: crate::sync::FolderSyncProgress,
    cancel: Arc<AtomicBool>,
    pub(super) cancelling: bool,
    rx: tokio::sync::mpsc::UnboundedReceiver<FolderAuditEvent>,
    handle: tokio::task::AbortHandle,
}

impl FolderAuditTask {
    pub(super) fn request_cancel(&mut self) {
        self.cancelling = true;
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for FolderAuditTask {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.handle.abort();
    }
}

pub(super) struct FolderAuditResult {
    pub(super) device: String,
    pub(super) local: String,
    pub(super) remote: String,
    pub(super) outcome: Result<crate::sync::FolderSyncAudit, String>,
}

/// Background 1-to-1 sync execution message.
pub(super) enum FolderSyncApplyEvent {
    Progress(crate::sync::FolderSyncProgress),
    Done(Box<Result<crate::sync::FolderSyncReport>>),
}

pub(super) struct FolderSyncApplyTask {
    pub(super) device: String,
    pub(super) local: String,
    pub(super) remote: String,
    pub(super) mode: crate::sync::FolderSyncMode,
    pub(super) compare_mode: crate::sync::FolderCompareMode,
    pub(super) progress: crate::sync::FolderSyncProgress,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) cancelling: bool,
    pub(super) rx: tokio::sync::mpsc::UnboundedReceiver<FolderSyncApplyEvent>,
    pub(super) handle: tokio::task::AbortHandle,
}

impl FolderSyncApplyTask {
    pub(super) fn request_cancel(&mut self) {
        self.cancelling = true;
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for FolderSyncApplyTask {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.handle.abort();
    }
}

pub(super) struct SyncPollOutcome {
    pub(super) refresh_pair: Option<(String, String, String)>,
    pub(super) log_line: Option<String>,
    pub(super) notice: Option<String>,
}

pub(super) struct CompletedApply {
    pub(super) device: String,
    pub(super) local: String,
    pub(super) remote: String,
    pub(super) mode: crate::sync::FolderSyncMode,
    pub(super) compare_mode: crate::sync::FolderCompareMode,
    outcome: Result<crate::sync::FolderSyncReport, String>,
}

pub(super) struct SyncLastSummary {
    pub(super) device: String,
    pub(super) local: String,
    pub(super) remote: String,
    pub(super) mode: crate::sync::FolderSyncMode,
    pub(super) compare_mode: crate::sync::FolderCompareMode,
    cancelled: bool,
    pub(super) text: String,
    failed: Vec<String>,
}

/// App-wide folder sync & Deep verify state so background syncs keep running
/// when the user hides the popup, changes folders, or switches devices/pages.
#[derive(Default)]
pub(in crate::gui) struct FolderSyncState {
    pub(in crate::gui) popup_open: bool,
    pub(super) apply_task: Option<FolderSyncApplyTask>,
    pub(super) audit_task: Option<FolderAuditTask>,
    pub(super) audit_result: Option<FolderAuditResult>,
    pub(super) last_summary: Option<SyncLastSummary>,
    pub(super) cache: Option<(String, String, String, crate::sync::FolderSyncCache)>,
    merge_conflict: crate::sync::MergeConflict,
}

impl FolderSyncState {
    pub(in crate::gui) fn is_running(&self) -> bool {
        self.apply_task.is_some() || self.audit_task.is_some()
    }

    pub(in crate::gui) fn running_pill(&self) -> Option<(String, String)> {
        if let Some(task) = &self.apply_task {
            let label = format_header_sync_pill(&task.progress, false, task.cancelling);
            let tip = format!(
                "{} {} ↔ {} ({})\nClick to view progress or cancel.",
                sync_mode_verb(task.mode),
                task.local,
                task.remote,
                task.device,
            );
            Some((label, tip))
        } else if let Some(task) = &self.audit_task {
            let label = format_header_sync_pill(&task.progress, true, task.cancelling);
            let tip = format!(
                "Deep verify (SHA-256) on {} ↔ {} ({})\nClick to view progress or cancel.",
                task.local, task.remote, task.device,
            );
            Some((label, tip))
        } else {
            None
        }
    }

    fn matches_pair(a: (&str, &str, &str), b: (&str, &str, &str)) -> bool {
        a.0 == b.0 && a.1 == b.1 && a.2 == b.2
    }

    pub(super) fn audit_for(
        &self,
        device: &str,
        local: &str,
        remote: &str,
    ) -> Option<&Result<crate::sync::FolderSyncAudit, String>> {
        let res = self.audit_result.as_ref()?;
        Self::matches_pair(
            (&res.device, &res.local, &res.remote),
            (device, local, remote),
        )
        .then_some(&res.outcome)
    }

    pub(super) fn summary_for(
        &self,
        device: &str,
        local: &str,
        remote: &str,
    ) -> Option<&SyncLastSummary> {
        let sum = self.last_summary.as_ref()?;
        Self::matches_pair(
            (&sum.device, &sum.local, &sum.remote),
            (device, local, remote),
        )
        .then_some(sum)
    }

    pub(super) fn cache_for(
        &self,
        device: &str,
        local: &str,
        remote: &str,
    ) -> Option<&crate::sync::FolderSyncCache> {
        let (d, l, r, cache) = self.cache.as_ref()?;
        Self::matches_pair((d, l, r), (device, local, remote)).then_some(cache)
    }

    pub(super) fn apply_compare_mode_for(
        &self,
        device: &str,
        local: &str,
        remote: &str,
    ) -> crate::sync::FolderCompareMode {
        match self.audit_for(device, local, remote) {
            Some(Ok(audit))
                if audit.compare_mode == crate::sync::FolderCompareMode::DeepHash
                    || !audit.content_mismatch.is_empty() =>
            {
                crate::sync::FolderCompareMode::Standard
            }
            _ => crate::sync::FolderCompareMode::NamesAndSizes,
        }
    }

    /// Polls active background sync/verify tasks.
    pub(super) fn poll(&mut self) -> SyncPollOutcome {
        let mut audit_done: Option<(
            String,
            String,
            String,
            Result<crate::sync::FolderSyncAudit, String>,
        )> = None;
        let mut audit_closed = false;
        if let Some(task) = &mut self.audit_task {
            loop {
                match task.rx.try_recv() {
                    Ok(FolderAuditEvent::Progress(progress)) => {
                        task.progress = progress;
                    }
                    Ok(FolderAuditEvent::Done(result)) => {
                        audit_done = Some((
                            task.device.clone(),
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

        let mut log_line = None;
        let mut notice = None;
        if let Some((device, local, remote, outcome)) = audit_done {
            self.audit_task = None;
            match &outcome {
                Ok(audit) => {
                    self.cache = Some((
                        device.clone(),
                        local.clone(),
                        remote.clone(),
                        audit.cache.clone(),
                    ));
                    log_line = Some(if audit.cancelled {
                        format!("deep verify with {device} cancelled")
                    } else if audit.is_synced() {
                        format!(
                            "deep verify with {device}: 100% synced ({} files identical)",
                            audit.verified_files
                        )
                    } else {
                        format!(
                            "deep verify with {device}: {}% synced ({} issues)",
                            audit.percent(),
                            audit.issue_count()
                        )
                    });
                }
                Err(err) => {
                    notice = Some(format!("Deep verify failed: {err}"));
                }
            }
            self.audit_result = Some(FolderAuditResult {
                device,
                local,
                remote,
                outcome,
            });
        } else if audit_closed {
            self.audit_task = None;
        }

        let mut apply_done: Option<CompletedApply> = None;
        let mut apply_closed = false;
        if let Some(task) = &mut self.apply_task {
            loop {
                match task.rx.try_recv() {
                    Ok(FolderSyncApplyEvent::Progress(progress)) => {
                        task.progress = progress;
                    }
                    Ok(FolderSyncApplyEvent::Done(result)) => {
                        apply_done = Some(CompletedApply {
                            device: task.device.clone(),
                            local: task.local.clone(),
                            remote: task.remote.clone(),
                            mode: task.mode,
                            compare_mode: task.compare_mode,
                            outcome: (*result).map_err(|e| format!("{e:#}")),
                        });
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

        let mut refresh_pair = None;
        if let Some(CompletedApply {
            device,
            local,
            remote,
            mode,
            compare_mode,
            outcome,
        }) = apply_done
        {
            self.apply_task = None;
            match outcome {
                Ok(report) => {
                    self.cache = Some((
                        device.clone(),
                        local.clone(),
                        remote.clone(),
                        report.audit.cache.clone(),
                    ));
                    let summary_text = format_sync_summary(&report);
                    log_line = Some(format!("folder sync with {device}: {summary_text}"));
                    self.last_summary = Some(SyncLastSummary {
                        device: device.clone(),
                        local: local.clone(),
                        remote: remote.clone(),
                        mode,
                        compare_mode,
                        cancelled: report.cancelled,
                        text: summary_text,
                        failed: report.failed,
                    });
                    self.audit_result = Some(FolderAuditResult {
                        device: device.clone(),
                        local: local.clone(),
                        remote: remote.clone(),
                        outcome: Ok(report.audit),
                    });
                    refresh_pair = Some((device, local, remote));
                }
                Err(err) => {
                    self.last_summary = Some(SyncLastSummary {
                        device: device.clone(),
                        local: local.clone(),
                        remote: remote.clone(),
                        mode,
                        compare_mode,
                        cancelled: false,
                        text: String::new(),
                        failed: vec![err.clone()],
                    });
                    notice = Some(format!("Sync failed: {err}"));
                }
            }
        } else if apply_closed {
            self.apply_task = None;
        }

        SyncPollOutcome {
            refresh_pair,
            log_line,
            notice,
        }
    }
}

impl FolderSyncState {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_audit(
        &mut self,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        device: String,
        port: u16,
        route: crate::lan::Route,
        local: String,
        remote: String,
        compare_mode: crate::sync::FolderCompareMode,
    ) {
        if self.is_running() {
            return;
        }
        let prior_cache = if compare_mode == crate::sync::FolderCompareMode::DeepHash {
            None
        } else {
            self.cache_for(&device, &local, &remote).cloned()
        };
        let local_path = PathBuf::from(&local);
        let remote_path = remote.clone();
        let device_task = device.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_task = cancel.clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = ctx.clone();
        let handle = rt
            .spawn(async move {
                let tx_progress = tx.clone();
                let ctx_progress = ctx.clone();
                let last_paint = std::sync::Mutex::new(
                    std::time::Instant::now() - std::time::Duration::from_secs(1),
                );
                let result = crate::sync::audit_folders(
                    &device_task,
                    port,
                    route,
                    &local_path,
                    &remote_path,
                    compare_mode,
                    prior_cache,
                    cancel_task,
                    move |progress| {
                        let _ = tx_progress.send(FolderAuditEvent::Progress(progress));
                        let mut last = last_paint.lock().unwrap();
                        if last.elapsed() >= std::time::Duration::from_millis(100) {
                            *last = std::time::Instant::now();
                            ctx_progress.request_repaint();
                        }
                    },
                )
                .await;
                if let Err(e) = &result {
                    log::warn!("folder sync audit failed for {device_task}: {e:#}");
                }
                let _ = tx.send(FolderAuditEvent::Done(Box::new(result)));
                ctx.request_repaint();
            })
            .abort_handle();
        self.audit_result = None;
        self.last_summary = None;
        self.popup_open = true;
        self.audit_task = Some(FolderAuditTask {
            device,
            local,
            remote,
            progress: crate::sync::FolderSyncProgress {
                stage: "Listing folders…".to_owned(),
                done: 0,
                total: 0,
            },
            cancel,
            cancelling: false,
            rx,
            handle,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_sync(
        &mut self,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        device: String,
        port: u16,
        route: crate::lan::Route,
        local: String,
        remote: String,
        mode: crate::sync::FolderSyncMode,
        compare_mode: crate::sync::FolderCompareMode,
    ) {
        if self.is_running() {
            return;
        }
        let force_copy: Vec<String> = match self.audit_for(&device, &local, &remote) {
            Some(Ok(audit)) if compare_mode != crate::sync::FolderCompareMode::NamesAndSizes => {
                audit.content_mismatch.clone()
            }
            _ => Vec::new(),
        };
        let prior_cache = self.cache_for(&device, &local, &remote).cloned();
        let local_path = PathBuf::from(&local);
        let remote_path = remote.clone();
        let device_task = device.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_task = cancel.clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = ctx.clone();
        let handle = rt
            .spawn(async move {
                let tx_progress = tx.clone();
                let ctx_progress = ctx.clone();
                let last_paint = std::sync::Mutex::new(
                    std::time::Instant::now() - std::time::Duration::from_secs(1),
                );
                let result = crate::sync::sync_folders_1to1(
                    &device_task,
                    port,
                    route,
                    &local_path,
                    &remote_path,
                    mode,
                    compare_mode,
                    &force_copy,
                    prior_cache,
                    cancel_task,
                    move |progress| {
                        let _ = tx_progress.send(FolderSyncApplyEvent::Progress(progress));
                        let mut last = last_paint.lock().unwrap();
                        if last.elapsed() >= std::time::Duration::from_millis(100) {
                            *last = std::time::Instant::now();
                            ctx_progress.request_repaint();
                        }
                    },
                )
                .await;
                if let Err(e) = &result {
                    log::warn!("folder 1-to-1 sync failed for {device_task}: {e:#}");
                }
                let _ = tx.send(FolderSyncApplyEvent::Done(Box::new(result)));
                ctx.request_repaint();
            })
            .abort_handle();
        self.audit_task = None;
        self.last_summary = None;
        self.popup_open = true;
        self.apply_task = Some(FolderSyncApplyTask {
            device,
            local,
            remote,
            mode,
            compare_mode,
            progress: crate::sync::FolderSyncProgress {
                stage: "Listing folders…".to_owned(),
                done: 0,
                total: 0,
            },
            cancel,
            cancelling: false,
            rx,
            handle,
        });
    }

    pub(super) fn show_dialog(
        &mut self,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        port: u16,
        route_for: impl Fn(&str) -> crate::lan::Route,
        two_pane: Option<&TwoPaneBrowser>,
        me: &str,
    ) {
        let mut hide_dialog = false;
        let mut request_cancel = false;
        let mut start_deep_verify = false;
        let mut apply_request: Option<(
            crate::sync::FolderSyncMode,
            crate::sync::FolderCompareMode,
        )> = None;

        // Resolve which `(device, local, remote)` pair this popup represents:
        // active task first, then latest result/summary, then open two-pane pair.
        let pair = if let Some(task) = &self.apply_task {
            Some((task.device.clone(), task.local.clone(), task.remote.clone()))
        } else if let Some(task) = &self.audit_task {
            Some((task.device.clone(), task.local.clone(), task.remote.clone()))
        } else if let Some(res) = &self.audit_result {
            Some((res.device.clone(), res.local.clone(), res.remote.clone()))
        } else if let Some(sum) = &self.last_summary {
            Some((sum.device.clone(), sum.local.clone(), sum.remote.clone()))
        } else {
            two_pane.as_ref().and_then(|b| {
                Some((
                    b.device.clone(),
                    b.local.current_path()?.to_owned(),
                    b.remote.current_path()?.to_owned(),
                ))
            })
        };
        let Some((device, local_path, remote_path)) = pair else {
            self.popup_open = false;
            return;
        };

        let title = if let Some(task) = &self.apply_task {
            sync_mode_title(task.mode)
        } else if self.audit_task.is_some() {
            "Deep verify (SHA-256)"
        } else {
            "Folder sync"
        };

        let (header_close, dismissed) = widgets::dialog(ctx, "two_pane_sync", 520.0, |ui| {
            let header_close = widgets::dialog_header(ui, title, true);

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

            let mut paint_running_task =
                |ui: &mut Ui,
                 p: &crate::sync::FolderSyncProgress,
                 cancelling: bool,
                 cancelling_heading: &str,
                 detail: &str,
                 hide_tip: &str,
                 cancel_text: &str,
                 cancel_tip: Option<&str>| {
                    let heading = if cancelling {
                        cancelling_heading.to_owned()
                    } else {
                        format_progress_pill(p)
                    };
                    let color = if cancelling {
                        theme::AMBER
                    } else {
                        theme::ACCENT
                    };
                    ui.label(
                        RichText::new(heading)
                            .font(theme::semibold(13.0))
                            .color(color),
                    );
                    if let Some(pct) = (p.done * 100).checked_div(p.total) {
                        paint_progress_bar(ui, pct.min(100) as u8, theme::ACCENT);
                    }
                    ui.label(RichText::new(detail).small().color(theme::MUTED));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(Button::new("Hide").kind(Kind::Outline).height(28.0))
                            .on_hover_text(hide_tip)
                            .clicked()
                        {
                            hide_dialog = true;
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let cancel_label = if cancelling {
                                "Cancelling…"
                            } else {
                                cancel_text
                            };
                            let mut resp = ui.add_enabled(
                                !cancelling,
                                Button::new(cancel_label).kind(Kind::Danger).height(28.0),
                            );
                            if let Some(tip) = cancel_tip {
                                resp = resp.on_hover_text(tip);
                            }
                            if resp.clicked() {
                                request_cancel = true;
                            }
                        });
                    });
                };

            if let Some(task) = &self.apply_task {
                let detail = if task.cancelling {
                    "Half-copied files will resume on the next sync."
                } else if task.compare_mode == crate::sync::FolderCompareMode::NamesAndSizes {
                    "Matching by name and size with no verify pass. Click Hide to keep using the app."
                } else {
                    "Updating files in the background. Click Hide to keep using the app."
                };
                paint_running_task(
                    ui,
                    &task.progress,
                    task.cancelling,
                    "Cancelling after current file finishes…",
                    detail,
                    "Hide this popup while sync keeps running in the background",
                    "Cancel sync",
                    Some("Stop after the file currently copying finishes"),
                );
                return header_close;
            }

            if let Some(task) = &self.audit_task {
                paint_running_task(
                    ui,
                    &task.progress,
                    task.cancelling,
                    "Cancelling verification…",
                    "Hashing every same-sized file on both sides by SHA-256. Click Hide to keep using the app.",
                    "Hide this popup while verification keeps running in the background",
                    "Cancel",
                    None,
                );
                return header_close;
            }

            // Show last sync summary if one just completed for these folders.
            let last_summary = self.summary_for(&device, &local_path, &remote_path);
            let resume_spec = last_summary.map(|s| (s.mode, s.compare_mode, s.cancelled));
            if let Some(summary) = last_summary {
                if !summary.text.is_empty() {
                    let (fill, stroke) = if summary.cancelled {
                        (theme::AMBER_SOFT, theme::AMBER)
                    } else {
                        (theme::ACCENT_SOFT, theme::ACCENT)
                    };
                    egui::Frame::new()
                        .fill(fill)
                        .stroke(Stroke::new(1.0, stroke))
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

            let audit_outcome = self.audit_for(&device, &local_path, &remote_path).cloned();
            let repair_compare_mode =
                self.apply_compare_mode_for(&device, &local_path, &remote_path);

            match audit_outcome {
                None => {
                    ui.label(
                        RichText::new(
                            "Click Sync to keep all files from both folders in one click.",
                        )
                        .color(theme::MUTED),
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(Button::new("Sync now").kind(Kind::Primary).height(28.0))
                            .clicked()
                        {
                            apply_request = Some((
                                crate::sync::FolderSyncMode::MergeBothWays {
                                    conflict: crate::sync::MergeConflict::Newer,
                                },
                                crate::sync::FolderCompareMode::NamesAndSizes,
                            ));
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(Button::new("Close").kind(Kind::Ghost).height(28.0))
                                .clicked()
                            {
                                hide_dialog = true;
                            }
                        });
                    });
                }
                Some(Err(err)) => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Could not verify folders: {err}"))
                                .color(theme::RED),
                        )
                        .wrap(),
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                Button::new("Retry Deep verify")
                                    .kind(Kind::Primary)
                                    .height(28.0),
                            )
                            .clicked()
                        {
                            start_deep_verify = true;
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(Button::new("Close").kind(Kind::Ghost).height(28.0))
                                .clicked()
                            {
                                hide_dialog = true;
                            }
                        });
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

                    if audit.cancelled {
                        let was_sync = resume_spec.is_some_and(|(_, _, c)| c);
                        egui::Frame::new()
                            .fill(theme::AMBER_SOFT)
                            .stroke(Stroke::new(1.0, theme::AMBER))
                            .corner_radius(8.0)
                            .inner_margin(Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new(if was_sync {
                                        "Sync cancelled"
                                    } else {
                                        "Verification cancelled"
                                    })
                                    .font(theme::semibold(14.0))
                                    .color(theme::AMBER),
                                );
                                let detail = if was_sync {
                                    format!(
                                        "{}% synced ({} remaining). Half-copied files will resume next time.",
                                        audit.percent(),
                                        audit.issue_count(),
                                    )
                                } else {
                                    "Stopped before all files were hashed.".to_owned()
                                };
                                ui.label(RichText::new(detail).small().color(theme::TEXT));
                            });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if let Some((mode, compare_mode, true)) = resume_spec {
                                if ui
                                    .add(
                                        Button::new("Resume sync").kind(Kind::Primary).height(28.0),
                                    )
                                    .clicked()
                                {
                                    apply_request = Some((mode, compare_mode));
                                }
                            } else if ui
                                .add(
                                    Button::new("Run Deep verify again")
                                        .kind(Kind::Primary)
                                        .height(28.0),
                                )
                                .clicked()
                            {
                                start_deep_verify = true;
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(Button::new("Done").kind(Kind::Ghost).height(28.0))
                                    .clicked()
                                {
                                    hide_dialog = true;
                                }
                            });
                        });
                    } else if audit.is_synced() {
                        egui::Frame::new()
                            .fill(theme::GREEN_SOFT)
                            .stroke(Stroke::new(1.0, theme::GREEN))
                            .corner_radius(8.0)
                            .inner_margin(Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new("✓ 100% synced")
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
                                start_deep_verify = true;
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(Button::new("Done").kind(Kind::Primary).height(28.0))
                                    .clicked()
                                {
                                    hide_dialog = true;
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
                                                &format!("{} could not be synced", audit.errors.len()),
                                                &format_path_sample(&audit.errors),
                                            );
                                        }
                                    });

                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new("Resolve to 100% sync")
                                        .font(theme::semibold(13.0))
                                        .color(theme::TEXT),
                                );

                                // Option 1 (first & primary): Keep all files (merge both ways)
                                let merge_desc = format!(
                                    "Keep all files from both sides: send {} to {device} \
                                     and download {} to {me}. Nothing is deleted.",
                                    audit.only_local.len(),
                                    audit.only_remote.len()
                                );
                                if sync_action_card(
                                    ui,
                                    "Keep all files (merge both ways)",
                                    &merge_desc,
                                    "Keep all",
                                    Kind::Primary,
                                    true,
                                ) {
                                    apply_request = Some((
                                        crate::sync::FolderSyncMode::MergeBothWays {
                                            conflict: self.merge_conflict,
                                        },
                                        repair_compare_mode,
                                    ));
                                }
                                if audit.diff_count() > 0 {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        ui.label(
                                            RichText::new("For differing files:")
                                                .small()
                                                .color(theme::MUTED),
                                        );
                                        widgets::segmented(
                                            ui,
                                            &mut self.merge_conflict,
                                            "For differing files",
                                            &[
                                                (
                                                    crate::sync::MergeConflict::Newer,
                                                    "Newer wins",
                                                    "Use saved history or the newer modification time",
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

                                // Option 2: Mirror local -> remote
                                let mirror_l2r_blocked = audit.local_empty && !audit.remote_empty;
                                let l2r_copy = audit.only_local.len() + audit.diff_count();
                                let l2r_del = audit.only_remote.len();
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
                                    Kind::Outline,
                                    !mirror_l2r_blocked,
                                ) {
                                    apply_request = Some((
                                        crate::sync::FolderSyncMode::MirrorLocalToRemote,
                                        repair_compare_mode,
                                    ));
                                }

                                // Option 3: Mirror remote -> local
                                let mirror_r2l_blocked = audit.remote_empty && !audit.local_empty;
                                let r2l_copy = audit.only_remote.len() + audit.diff_count();
                                let r2l_del = audit.only_local.len();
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
                                    apply_request = Some((
                                        crate::sync::FolderSyncMode::MirrorRemoteToLocal,
                                        repair_compare_mode,
                                    ));
                                }
                            });

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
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
                                start_deep_verify = true;
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(Button::new("Close").kind(Kind::Ghost).height(28.0))
                                    .clicked()
                                {
                                    hide_dialog = true;
                                }
                            });
                        });
                    }
                }
            }

            header_close
        });

        if request_cancel {
            if let Some(task) = &mut self.apply_task {
                task.request_cancel();
            } else if let Some(task) = &mut self.audit_task {
                task.request_cancel();
            }
            return;
        }
        if header_close || dismissed || hide_dialog {
            self.popup_open = false;
            return;
        }
        if start_deep_verify {
            let route = route_for(&device);
            self.start_audit(
                rt,
                ctx,
                device,
                port,
                route,
                local_path,
                remote_path,
                crate::sync::FolderCompareMode::DeepHash,
            );
        } else if let Some((mode, compare_mode)) = apply_request {
            let route = route_for(&device);
            self.start_sync(
                rt,
                ctx,
                device,
                port,
                route,
                local_path,
                remote_path,
                mode,
                compare_mode,
            );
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

fn sync_mode_title(mode: crate::sync::FolderSyncMode) -> &'static str {
    match mode {
        crate::sync::FolderSyncMode::MergeBothWays { .. } => "Syncing folders",
        crate::sync::FolderSyncMode::MirrorLocalToRemote
        | crate::sync::FolderSyncMode::MirrorRemoteToLocal => "Mirroring folders",
    }
}

fn sync_mode_verb(mode: crate::sync::FolderSyncMode) -> &'static str {
    match mode {
        crate::sync::FolderSyncMode::MergeBothWays { .. } => "Syncing",
        crate::sync::FolderSyncMode::MirrorLocalToRemote
        | crate::sync::FolderSyncMode::MirrorRemoteToLocal => "Mirroring",
    }
}

pub(super) fn format_header_sync_pill(
    progress: &crate::sync::FolderSyncProgress,
    is_audit: bool,
    cancelling: bool,
) -> String {
    if cancelling {
        return "Cancelling…".to_owned();
    }
    let prefix = if is_audit { "Verifying" } else { "Syncing" };
    if let Some(pct) = (progress.done * 100).checked_div(progress.total) {
        format!("{prefix} {}%", pct.min(100))
    } else {
        format!("{prefix}…")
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

pub(super) fn format_sync_summary(report: &crate::sync::FolderSyncReport) -> String {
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
    if report.cancelled {
        if parts.is_empty() {
            "Sync cancelled before any files were copied.".to_owned()
        } else {
            format!("Sync cancelled ({}).", parts.join(", "))
        }
    } else if parts.is_empty() {
        "No file changes needed.".to_owned()
    } else {
        format!("Synced: {}.", parts.join(", "))
    }
}

pub(super) fn format_audit_pill(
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
                format!("Could not check folders: {err}\nClick to open details."),
            );
        }
    };
    if audit.cancelled {
        let label = format!("Cancelled · {}% synced", audit.percent());
        let tip = format!(
            "Stopped early between {me} and {device} ({} remaining).\n\
             Click to resume or view details.",
            audit.issue_count()
        );
        return (label, theme::AMBER, theme::AMBER_SOFT, tip);
    }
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
                 • {} file{} matched by name and size\n\
                 • {} subfolder{} matched\n\
                 • 0 missing or different-size files\n\
                 Click to view summary.",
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
             • 0 differences or missing files\n\
             Click to view summary.",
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
        || !audit.errors.is_empty();
    let (fg, bg) = if has_critical {
        (theme::RED, theme::RED_SOFT)
    } else {
        (theme::AMBER, theme::AMBER_SOFT)
    };
    let match_word = if audit.compare_mode == crate::sync::FolderCompareMode::NamesAndSizes {
        "matched by name and size"
    } else {
        "verified identical"
    };
    let mut lines = vec![format!(
        "Folder sync check between {me} and {device}:\n\
         • {} file{} {match_word}",
        audit.verified_files,
        if audit.verified_files == 1 { "" } else { "s" },
    )];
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
            "• {} could not be synced: {}",
            audit.errors.len(),
            format_path_sample(&audit.errors)
        ));
    }
    lines.push("Click to view details or click Sync to resolve.".to_owned());
    (label, fg, bg, lines.join("\n"))
}
