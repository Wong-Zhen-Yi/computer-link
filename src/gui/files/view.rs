//! Two-pane file browser rendering, file rows, and transfer queue rows.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Layout, Margin, Rect, RichText, Role,
    Sense, Stroke, StrokeKind, Ui, Vec2, WidgetInfo, pos2, vec2,
};

use super::sync_panel::format_audit_pill;
use super::{
    ACTIVITY_ROW_HEIGHT, ActivePane, Column, CrossPaneMatch, DRAG_THRESHOLD_PX, DropTargetState,
    FILE_ROW_HEIGHT, Navigation, PANE_GAP, PaneAction, PaneDrag, PaneEntry, PaneState,
    RemoteOverlay, SPEED_PRESETS_MBPS, STACK_BELOW, active_drive_path, collect_remote_overlays,
    contains_ignore_case, drive_chip, drive_label, find_overlay, is_drive_place, join_remote,
    looks_like_path, place_name, split_breadcrumbs,
};
use crate::gui::widgets::{self, Button, Icon, Kind};
use crate::gui::{Gui, TransferStatus, format_speed_limit_arg, open_in_file_manager, theme};

impl Gui {
    /// Renders the split file browser inside the central panel.
    pub(in crate::gui) fn show_two_pane(&mut self, ui: &mut Ui, me: &str) {
        if !self.folder_sync.popup_open && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            let dragging = self.two_pane.as_ref().is_some_and(|b| b.drag.is_some());
            let editing = self
                .two_pane
                .as_ref()
                .is_some_and(|b| b.local.editing_path || b.remote.editing_path);
            let filtering = self
                .two_pane
                .as_ref()
                .is_some_and(|b| !b.local.filter.is_empty() || !b.remote.filter.is_empty());
            if dragging {
                if let Some(b) = &mut self.two_pane {
                    b.drag = None;
                }
            } else if editing {
                if let Some(b) = &mut self.two_pane {
                    b.local.editing_path = false;
                    b.local.focus_path_edit = false;
                    b.remote.editing_path = false;
                    b.remote.focus_path_edit = false;
                }
            } else if filtering {
                if let Some(b) = &mut self.two_pane {
                    b.local.filter.clear();
                    b.local.last_clicked = None;
                    b.remote.filter.clear();
                    b.remote.last_clicked = None;
                }
            } else {
                self.two_pane = None;
                return;
            }
        }

        // Ctrl/Cmd+F or typing a filename directly focuses and feeds the active pane's search box
        // so the user never has to click an Edit button before typing.
        if !self.folder_sync.popup_open
            && !ui.ctx().egui_wants_keyboard_input()
            && let Some(browser) = &mut self.two_pane
        {
            let target_side = browser.last_hovered_pane.unwrap_or(browser.active_pane);
            let focus_shortcut =
                ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F));
            if focus_shortcut {
                browser.active_pane = target_side;
                let pane = match target_side {
                    ActivePane::Local => &mut browser.local,
                    ActivePane::Remote => &mut browser.remote,
                };
                if pane.list.is_some() {
                    pane.focus_filter = true;
                }
            } else {
                let typed: String = ui.input(|i| {
                    if i.modifiers.ctrl || i.modifiers.command || i.modifiers.alt {
                        return String::new();
                    }
                    i.events
                        .iter()
                        .filter_map(|ev| match ev {
                            egui::Event::Text(text) => Some(text.as_str()),
                            _ => None,
                        })
                        .filter(|text| !text.chars().all(|c| c.is_control()))
                        .collect()
                });
                if !typed.trim().is_empty() {
                    browser.active_pane = target_side;
                    let pane = match target_side {
                        ActivePane::Local => &mut browser.local,
                        ActivePane::Remote => &mut browser.remote,
                    };
                    if pane.list.is_some() {
                        pane.filter.push_str(&typed);
                        pane.last_clicked = None;
                        pane.focus_filter = true;
                    }
                }
            }
        }

        if let Some(browser) = &mut self.two_pane
            && let Some(notice) = browser.poll_remote(self.rt.handle(), ui.ctx(), self.remote_port)
        {
            self.notice = Some(notice);
        }

        // Auto-detect newly mounted or removed volumes on both computers
        // (e.g., unlocking a BitLocker drive or plugging in external storage).
        // Skip periodic drive/remote polling while unfocused or minimized;
        // `regained_focus` refreshes immediately when the user returns.
        let focused = ui
            .input(|i| i.viewport().minimized != Some(true) && i.viewport().focused != Some(false));
        let mut bg_remote_path = None;
        if let Some(browser) = &mut self.two_pane {
            let regained_focus = focused && !browser.was_focused;
            browser.was_focused = focused;
            if focused {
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
                    && !self.folder_sync.popup_open
                    && !self.folder_sync.is_running()
                    && let Some(cur) = browser.remote.current_path().map(str::to_owned)
                {
                    browser.last_remote_drive_poll = Some(now);
                    bg_remote_path = Some(cur);
                }
            }
        }
        if let Some(path) = bg_remote_path
            && let Some(browser) = &mut self.two_pane
        {
            browser.start_remote_bg_refresh(self.rt.handle(), ui.ctx(), self.remote_port, path);
        }
        if focused {
            ui.ctx().request_repaint_after(Duration::from_secs(2));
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
        if let Some(path) = auto_refresh_remote
            && let Some(browser) = &mut self.two_pane
        {
            browser.load_remote(
                self.rt.handle(),
                ui.ctx(),
                self.remote_port,
                Navigation::to(Some(path)),
            );
        }

        let Some(device) = self.two_pane.as_ref().map(|b| b.device.clone()) else {
            return;
        };
        let route_label = match self.route_to(&device) {
            crate::lan::Route::Auto => "Auto",
            crate::lan::Route::Lan => "LAN",
            crate::lan::Route::LocalWifi => "Local Wi-Fi",
            crate::lan::Route::Tailscale => "Tailscale",
        };

        // Collect live transfer overlays for the currently viewed remote folder.
        let local_path_now = self
            .two_pane
            .as_ref()
            .and_then(|b| b.local.current_path())
            .map(str::to_owned);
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
        let mut drop_send: Option<(String, Vec<String>, String, bool)> = None;
        let mut drop_get: Option<(String, Vec<String>, String, bool)> = None;
        let mut os_drop_send: Option<(Vec<PathBuf>, Option<String>)> = None;
        let mut start_sync_mode: Option<crate::sync::FolderSyncMode> = None;
        let mut start_deep_verify = false;
        let mut open_sync_popup = false;
        let mut set_send_folder: Option<Option<String>> = None;
        let mut dismiss_session: Option<usize> = None;
        let mut open_local_folder: Option<PathBuf> = None;

        let pointer_pos = ui.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()));
        let primary_down = ui.input(|i| i.pointer.primary_down());
        let hovered_os_count = ui.input(|i| i.raw.hovered_files.len());
        let dropped_os_paths: Vec<PathBuf> = ui.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if let Some(browser) = &mut self.two_pane
            && let Some(drag) = &mut browser.drag
            && !drag.active
            && let Some(pos) = pointer_pos
            && (pos - drag.origin).length() >= DRAG_THRESHOLD_PX
        {
            drag.active = true;
        }

        // Compute cross-pane presence & folder match % from cached revision maps.
        let (comparison, local_matches, remote_matches) = self
            .two_pane
            .as_mut()
            .map(|b| b.cached_comparison())
            .unwrap_or_default();

        // Top bar: Back + title + status pill + one-click Sync + More… on the left, connection summary on the right.
        let total_width = ui.available_width();
        let wide_toolbar = total_width >= 960.0;
        ui.horizontal_wrapped(|ui| {
            ui.set_width(total_width);
            ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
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

            let sync_running_pill = self.folder_sync.running_pill();
            let sync_busy = sync_running_pill.is_some();
            let audit_outcome = match (&local_path_now, &remote_path_now) {
                (Some(l), Some(r)) => self.folder_sync.audit_for(&device, l, r),
                _ => None,
            };

            if let Some((label, tip)) = sync_running_pill {
                if widgets::pill_button(ui, &label, theme::ACCENT, theme::ACCENT_SOFT)
                    .on_hover_text(tip)
                    .clicked()
                {
                    open_sync_popup = true;
                }
            } else if let Some(outcome) = audit_outcome {
                let (label, fg, bg, tip) = format_audit_pill(outcome, me, &device);
                if widgets::pill_button(ui, &label, fg, bg)
                    .on_hover_text(tip)
                    .clicked()
                {
                    open_sync_popup = true;
                }
            } else if let Some(cmp) = comparison {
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
                     Click Sync to keep all files from both sides in one click.",
                    cmp.matched, cmp.diff_size, cmp.only_local, cmp.only_remote
                );
                widgets::pill(ui, &label, fg, bg).on_hover_text(tip);
            }

            if comparison.is_some() {
                let remote_loading = self
                    .two_pane
                    .as_ref()
                    .is_some_and(|b| b.remote_pending.is_some());
                let can_start = !remote_loading && !sync_busy;
                let synced_now = matches!(audit_outcome, Some(Ok(a)) if a.is_synced());
                let sync_kind = if synced_now {
                    Kind::Outline
                } else {
                    Kind::Primary
                };
                if ui
                    .add_enabled(
                        can_start,
                        Button::new("Sync")
                            .icon(Icon::Refresh)
                            .kind(sync_kind)
                            .height(26.0),
                    )
                    .on_hover_text(
                        "Keep all files: merge both folders by name and size right away. \
                         Nothing is deleted.",
                    )
                    .on_disabled_hover_text(if sync_busy {
                        "A folder sync is already running. Click the syncing pill to view or cancel it."
                    } else {
                        "Wait for the remote folder to finish loading."
                    })
                    .clicked()
                {
                    start_sync_mode = Some(crate::sync::FolderSyncMode::MergeBothWays {
                        conflict: crate::sync::MergeConflict::Newer,
                    });
                }

                let local_empty = self
                    .two_pane
                    .as_ref()
                    .is_some_and(|b| b.local.entry_count() == 0);
                let remote_empty = self
                    .two_pane
                    .as_ref()
                    .is_some_and(|b| b.remote.entry_count() == 0);
                let more_btn = ui
                    .add_enabled(
                        can_start,
                        Button::new("More…").kind(Kind::Ghost).height(26.0),
                    )
                    .on_hover_text("Keep all files, Mirror one way, or Deep verify (SHA-256)")
                    .on_disabled_hover_text(if sync_busy {
                        "A folder sync is already running."
                    } else {
                        "Wait for the remote folder to finish loading."
                    });
                egui::Popup::menu(&more_btn).show(|ui| {
                    ui.set_min_width(240.0);
                    if ui
                        .button("Keep all files (merge both ways)")
                        .on_hover_text(
                            "Copy missing and updated files both ways by name and size. \
                             Nothing is deleted.",
                        )
                        .clicked()
                    {
                        start_sync_mode = Some(crate::sync::FolderSyncMode::MergeBothWays {
                            conflict: crate::sync::MergeConflict::Newer,
                        });
                    }
                    let l2r_blocked = local_empty && !remote_empty;
                    if ui
                        .add_enabled(
                            !l2r_blocked,
                            egui::Button::new(format!("Mirror {me} → {device}")),
                        )
                        .on_hover_text(format!(
                            "Make {device} match {me} by name and size. Deletes extra files on {device}."
                        ))
                        .on_disabled_hover_text(format!(
                            "{me}'s folder is empty. Refusing to delete files on {device}."
                        ))
                        .clicked()
                    {
                        start_sync_mode = Some(crate::sync::FolderSyncMode::MirrorLocalToRemote);
                    }
                    let r2l_blocked = remote_empty && !local_empty;
                    if ui
                        .add_enabled(
                            !r2l_blocked,
                            egui::Button::new(format!("Mirror {device} → {me}")),
                        )
                        .on_hover_text(format!(
                            "Make {me} match {device} by name and size. Deletes extra files on {me}."
                        ))
                        .on_disabled_hover_text(format!(
                            "{device}'s folder is empty. Refusing to delete files on {me}."
                        ))
                        .clicked()
                    {
                        start_sync_mode = Some(crate::sync::FolderSyncMode::MirrorRemoteToLocal);
                    }
                    ui.separator();
                    if ui
                        .button("Deep verify (SHA-256)")
                        .on_hover_text(
                            "Hash every same-sized file on both sides by SHA-256 to catch silent corruption.",
                        )
                        .clicked()
                    {
                        start_deep_verify = true;
                    }
                    if let Some(remote_dir) = remote_path_now.as_deref() {
                        ui.separator();
                        let saved_send = self.send_folder_for(&device);
                        let is_current_send = saved_send.is_some_and(|s| s == remote_dir);
                        if is_current_send {
                            if ui
                                .button("Reset Send destination to host default")
                                .on_hover_text(format!(
                                    "Send files to {device}'s default received-files folder instead of {remote_dir}"
                                ))
                                .clicked()
                            {
                                set_send_folder = Some(None);
                            }
                        } else if ui
                            .button("Use remote folder as Send destination")
                            .on_hover_text(format!(
                                "Save files sent to {device} from Transfers into {remote_dir}"
                            ))
                            .clicked()
                        {
                            set_send_folder = Some(Some(remote_dir.to_owned()));
                        }
                    }
                });
            }
            let (route_fg, route_bg) = if route_label == "LAN" {
                (theme::GREEN, theme::GREEN_SOFT)
            } else {
                (theme::MUTED, theme::RAISED)
            };
            if wide_toolbar {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if ui
                        .add(Button::icon_only(Icon::Close, "Close file browser").height(26.0))
                        .clicked()
                    {
                        close_browser = true;
                    }
                    widgets::pill(ui, route_label, route_fg, route_bg);
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("{me}  ←→  {device}"))
                                .font(theme::regular(12.5))
                                .color(theme::MUTED),
                        )
                        .truncate(),
                    );
                });
            } else {
                widgets::pill(ui, route_label, route_fg, route_bg);
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{me}  ←→  {device}"))
                            .font(theme::regular(12.5))
                            .color(theme::MUTED),
                    )
                    .truncate(),
                );
                if ui
                    .add(Button::icon_only(Icon::Close, "Close file browser").height(26.0))
                    .clicked()
                {
                    close_browser = true;
                }
            }
        });
        ui.add_space(10.0);

        // Reserve space at the bottom for the Queue card.
        let transfer_count = self.sessions.iter().filter(|s| s.is_transfer()).count();
        let queue_height = if transfer_count == 0 {
            96.0
        } else {
            46.0 + transfer_count.min(2) as f32 * ACTIVITY_ROW_HEIGHT
        };
        let queue_height = queue_height.min((ui.available_height() * 0.45).max(96.0));
        let panes_view_height = (ui.available_height() - queue_height - 12.0).max(80.0);
        let panes_height = panes_view_height.max(285.0);
        if let Some(browser) = &mut self.two_pane {
            let remote_loading = browser.remote_pending.is_some();
            let local_dest = browser.local.current_path().map(str::to_owned);
            let remote_dest = browser.remote.current_path().map(str::to_owned);
            let local_free = browser.cached_local_free();
            let stacked = total_width < STACK_BELOW;
            let pane_height = if stacked { 300.0 } else { panes_height };
            let active_drag_source = browser.drag.as_ref().filter(|d| d.active).map(|d| d.source);
            let local_drop_banner = format!("Drop to get into {me}");
            let remote_drop_banner = if hovered_os_count > 0 {
                if hovered_os_count == 1 {
                    format!("Drop file to send to {device}")
                } else {
                    format!("Drop {hovered_os_count} files to send to {device}")
                }
            } else {
                format!("Drop to send to {device}")
            };
            let local_drop_target = (active_drag_source == Some(ActivePane::Remote)
                && local_dest.is_some())
            .then_some(DropTargetState {
                pointer_pos,
                banner: &local_drop_banner,
                highlight_anywhere: false,
            });
            let remote_drop_target = if active_drag_source == Some(ActivePane::Local)
                && !remote_loading
                && remote_dest.is_some()
            {
                Some(DropTargetState {
                    pointer_pos,
                    banner: &remote_drop_banner,
                    highlight_anywhere: false,
                })
            } else if active_drag_source.is_none()
                && (hovered_os_count > 0 || !dropped_os_paths.is_empty())
            {
                Some(DropTargetState {
                    pointer_pos,
                    banner: &remote_drop_banner,
                    highlight_anywhere: hovered_os_count > 0,
                })
            } else {
                None
            };
            let mut local_action = PaneAction::default();
            let mut remote_action = PaneAction::default();
            let mut panes = |ui: &mut Ui| {
                let width = ui.available_width();
                let pane_width = if stacked {
                    width
                } else {
                    (width - PANE_GAP) / 2.0
                };
                local_action = ui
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
                                local_drop_target,
                            )
                        },
                    )
                    .inner;
                if stacked {
                    ui.add_space(PANE_GAP);
                }
                remote_action = ui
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
                                remote_drop_target,
                            )
                        },
                    )
                    .inner;
                local_nav = local_action.nav.take();
                send_selected = local_action.transfer_selected;
                remote_nav = remote_action.nav.take();
                get_selected = remote_action.transfer_selected;
                if local_action.interacted {
                    browser.active_pane = ActivePane::Local;
                } else if remote_action.interacted {
                    browser.active_pane = ActivePane::Remote;
                }
                browser.last_hovered_pane = if local_action.hovered {
                    Some(ActivePane::Local)
                } else if remote_action.hovered {
                    Some(ActivePane::Remote)
                } else {
                    None
                };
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
                    .scroll_source(egui::scroll_area::ScrollSource {
                        scroll_bar: true,
                        drag: egui::scroll_area::DragScroll::Never,
                        mouse_wheel: true,
                    })
                    .show(ui, render);
            } else {
                render(ui);
            }

            // Start an internal pane drag if the user began dragging a row.
            if browser.drag.is_none() {
                if let Some((items, from_selection, origin)) = local_action.drag_started
                    && let Some(source_dir) = local_dest.clone()
                {
                    let active =
                        pointer_pos.is_some_and(|pos| (pos - origin).length() >= DRAG_THRESHOLD_PX);
                    browser.drag = Some(PaneDrag {
                        source: ActivePane::Local,
                        source_dir,
                        items,
                        from_selection,
                        origin,
                        active,
                    });
                } else if let Some((items, from_selection, origin)) = remote_action.drag_started
                    && let Some(source_dir) = remote_dest.clone()
                {
                    let active =
                        pointer_pos.is_some_and(|pos| (pos - origin).length() >= DRAG_THRESHOLD_PX);
                    browser.drag = Some(PaneDrag {
                        source: ActivePane::Remote,
                        source_dir,
                        items,
                        from_selection,
                        origin,
                        active,
                    });
                }
            }

            // Update, paint, or finish an in-flight cross-pane drag.
            if let Some(drag) = browser.drag.clone() {
                let (over_target, target_dest, target_label) = match drag.source {
                    ActivePane::Local => {
                        let hovered =
                            remote_action.drop_hovered && !remote_loading && remote_dest.is_some();
                        let dest = remote_dest.as_deref().map(|dir| {
                            if let Some(sub) = &remote_action.drop_subfolder {
                                join_remote(dir, sub)
                            } else {
                                dir.to_owned()
                            }
                        });
                        let label = dest
                            .as_deref()
                            .map(|d| format!("Send to {device} · {}", place_name(d)));
                        (hovered, dest, label)
                    }
                    ActivePane::Remote => {
                        let hovered = local_action.drop_hovered && local_dest.is_some();
                        let dest = local_dest.as_deref().map(|dir| {
                            if let Some(sub) = &local_action.drop_subfolder {
                                PathBuf::from(dir).join(sub).display().to_string()
                            } else {
                                dir.to_owned()
                            }
                        });
                        let label = dest
                            .as_deref()
                            .map(|d| format!("Get to {me} · {}", place_name(d)));
                        (hovered, dest, label)
                    }
                };

                if drag.active && primary_down {
                    ui.ctx().set_cursor_icon(if over_target {
                        CursorIcon::Copy
                    } else {
                        CursorIcon::Grabbing
                    });
                    if let Some(pos) = pointer_pos {
                        paint_drag_badge(
                            ui.ctx(),
                            pos,
                            &drag.items,
                            over_target.then_some(target_label).flatten().as_deref(),
                        );
                    }
                } else if !primary_down {
                    let finished = browser.drag.take().expect("drag was Some");
                    if finished.active
                        && over_target
                        && let Some(dest) = target_dest
                    {
                        match finished.source {
                            ActivePane::Local => {
                                drop_send = Some((
                                    finished.source_dir,
                                    finished.items,
                                    dest,
                                    finished.from_selection,
                                ));
                            }
                            ActivePane::Remote => {
                                drop_get = Some((
                                    finished.source_dir,
                                    finished.items,
                                    dest,
                                    finished.from_selection,
                                ));
                            }
                        }
                    }
                }
            }

            // Track OS drag-and-drop subfolder hover and handle OS dropped files.
            if hovered_os_count > 0 {
                browser.last_os_drop_subfolder = remote_action.drop_subfolder.clone();
            } else if dropped_os_paths.is_empty() {
                browser.last_os_drop_subfolder = None;
            }
            if !dropped_os_paths.is_empty() {
                let sub = remote_action
                    .drop_subfolder
                    .or_else(|| browser.last_os_drop_subfolder.take());
                let dest = match (remote_dest, sub) {
                    (Some(dir), Some(sub)) => Some(join_remote(&dir, &sub)),
                    (Some(dir), None) => Some(dir),
                    (None, _) => self.send_folder_for(&device).map(str::to_owned),
                };
                os_drop_send = Some((dropped_os_paths, dest));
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
                                "Drag items between panes, drop files from your computer, or select items and click Send or Get.",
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
        if let Some(path) = remote_nav
            && let Some(browser) = &mut self.two_pane
        {
            browser.load_remote(self.rt.handle(), ui.ctx(), self.remote_port, path);
        }
        if open_sync_popup {
            self.folder_sync.popup_open = true;
        }
        if let Some(folder) = set_send_folder {
            self.set_send_folder_for(&device, folder.clone());
            self.notice = Some(match folder {
                Some(path) => format!("Files sent to {device} will now save to {path}."),
                None => format!("Files sent to {device} will now save to its default folder."),
            });
        }
        if let Some(mode) = start_sync_mode
            && let (Some(local_dir), Some(remote_dir)) =
                (local_path_now.clone(), remote_path_now.clone())
        {
            let route = self.route_to(&device);
            self.folder_sync.start_sync(
                self.rt.handle(),
                ui.ctx(),
                device.clone(),
                self.remote_port,
                route,
                local_dir,
                remote_dir,
                mode,
                crate::sync::FolderCompareMode::NamesAndSizes,
            );
        } else if start_deep_verify
            && let (Some(local_dir), Some(remote_dir)) =
                (local_path_now.clone(), remote_path_now.clone())
        {
            let route = self.route_to(&device);
            self.folder_sync.start_audit(
                self.rt.handle(),
                ui.ctx(),
                device.clone(),
                self.remote_port,
                route,
                local_dir,
                remote_dir,
                crate::sync::FolderCompareMode::DeepHash,
            );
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
        if let Some((source_dir, items, dest_dir, from_selection)) = drop_send {
            let base = PathBuf::from(&source_dir);
            let paths: Vec<PathBuf> = items.iter().map(|name| base.join(name)).collect();
            let target = device.clone();
            if self.send_paths_to_replace(ui.ctx(), target.clone(), target, paths, Some(dest_dir))
                && from_selection
                && let Some(browser) = &mut self.two_pane
            {
                browser.local.selected.clear();
                browser.local.last_clicked = None;
            }
        }
        if let Some((source_dir, items, dest_dir, from_selection)) = drop_get {
            let remote_paths: Vec<String> = items
                .iter()
                .map(|name| join_remote(&source_dir, name))
                .collect();
            let target = device.clone();
            if self.get_files_replace(ui.ctx(), target, remote_paths, Some(dest_dir))
                && from_selection
                && let Some(browser) = &mut self.two_pane
            {
                browser.remote.selected.clear();
                browser.remote.last_clicked = None;
            }
        }
        if let Some((paths, dest)) = os_drop_send {
            let target = device.clone();
            self.send_paths_to_replace(ui.ctx(), target.clone(), target, paths, dest);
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

#[allow(clippy::too_many_arguments)]
pub(super) fn show_pane(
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
    drop_target: Option<DropTargetState<'_>>,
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
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        let refresh =
                            Button::icon_only(Icon::Refresh, "Refresh folder").height(24.0);
                        if ui
                            .add_enabled(!loading && pane.list.is_some(), refresh)
                            .on_disabled_hover_text("Folder is loading")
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
                                .on_disabled_hover_text(format!("No {title} history"))
                                .clicked()
                            {
                                nav = step;
                            }
                        }
                        let parent = pane.list.as_ref().and_then(|l| l.parent.clone());
                        let up = Button::icon_only(Icon::Up, "Parent folder").height(24.0);
                        if ui
                            .add_enabled(!loading && parent.is_some(), up)
                            .on_disabled_hover_text("Already at top level")
                            .clicked()
                        {
                            nav = Some(Navigation::to(parent));
                        }
                        ui.add_space(4.0);
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.add(
                                egui::Label::new(
                                    RichText::new(title)
                                        .font(theme::semibold(13.0))
                                        .color(theme::TEXT),
                                )
                                .truncate(),
                            );
                            if ui.available_width() > 60.0 {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(subtitle).small().color(theme::MUTED),
                                    )
                                    .truncate(),
                                );
                            }
                            if let Some((ref label, ref full_path)) = active_drive_label
                                && ui.available_width() > 54.0
                            {
                                widgets::pill(ui, label, theme::ACCENT, theme::ACCENT_SOFT)
                                    .on_hover_text(format!("Current drive: {full_path}"));
                            }
                        });
                    });
                });
            });

        widgets::rule(ui);

        // Path breadcrumb bar (click any parent segment to jump there, or click the
        // current folder / empty space to type a folder path directly).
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
                        let cancel_btn = pane
                            .list
                            .is_some()
                            .then(|| Button::icon_only(Icon::Close, "Cancel").height(24.0));
                        let cancel_w = cancel_btn
                            .as_ref()
                            .map_or(0.0, |b| b.width(ui) + ui.spacing().item_spacing.x);
                        let w = ui.available_width() - go_btn.width(ui) - cancel_w - 6.0;
                        let path_id = egui::Id::unique((id, "path_edit"));
                        let edit = ui
                            .add(
                                egui::TextEdit::singleline(&mut pane.typed)
                                    .id(path_id)
                                    .hint_text("Folder path")
                                    .font(theme::mono(12.0))
                                    .desired_width(w.max(60.0))
                                    .margin(Margin::symmetric(6, 3)),
                            )
                            .accessible_name("Folder path");
                        if pane.focus_path_edit {
                            edit.request_focus();
                            set_text_cursor_end(ui.ctx(), path_id, &pane.typed);
                            pane.focus_path_edit = false;
                        }
                        if edit.has_focus() || edit.clicked() {
                            action.interacted = true;
                        }
                        let enter =
                            edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if ui.add_enabled(!loading, go_btn).clicked() || !loading && enter {
                            pane.editing_path = false;
                            let trimmed = pane.typed.trim().to_owned();
                            nav = Some(Navigation::to((!trimmed.is_empty()).then_some(trimmed)));
                        }
                        if let Some(cancel) = cancel_btn
                            && ui.add(cancel).clicked()
                        {
                            pane.editing_path = false;
                        }
                    });
                } else if let Some(path) = pane.current_path().map(str::to_owned) {
                    ui.horizontal(|ui| {
                        ui.set_width(ui.available_width());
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
                            let tip = if is_last {
                                format!("{target_path}\nClick to type a folder path")
                            } else {
                                target_path.clone()
                            };
                            let resp = ui
                                .add(
                                    egui::Label::new(
                                        RichText::new(label).font(theme::mono(12.0)).color(color),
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
                                action.interacted = true;
                                if is_last {
                                    pane.typed = path.clone();
                                    pane.editing_path = true;
                                    pane.focus_path_edit = true;
                                } else {
                                    nav = Some(Navigation::to(Some(target_path)));
                                }
                            }
                        }
                        let rest_w = ui.available_width();
                        if rest_w > 4.0 {
                            let (_, rest) =
                                ui.allocate_exact_size(vec2(rest_w, 22.0), Sense::click());
                            if rest
                                .on_hover_cursor(CursorIcon::Text)
                                .on_hover_text("Click to type a folder path")
                                .clicked()
                            {
                                action.interacted = true;
                                pane.typed = path.clone();
                                pane.editing_path = true;
                                pane.focus_path_edit = true;
                            }
                        }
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

        // Inline file search bar (always ready for typing, no Edit button required).
        let mut search_enter = false;
        if pane.list.is_some() {
            egui::Frame::new()
                .inner_margin(Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    egui::Frame::new()
                        .fill(theme::BG)
                        .stroke(Stroke::new(1.0, theme::LINE_STRONG))
                        .corner_radius(6.0)
                        .inner_margin(Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().interact_size.y = 18.0;
                                ui.set_height(20.0);
                                widgets::icon(ui, Icon::Search, 14.0, theme::FAINT);
                                let clear =
                                    Button::icon_only(Icon::Close, "Clear search").height(20.0);
                                let trailing = if pane.filter.is_empty() {
                                    0.0
                                } else {
                                    clear.width(ui) + ui.spacing().item_spacing.x
                                };
                                let width = (ui.available_width() - trailing).max(40.0);
                                let search_id = egui::Id::unique((id, "file_search"));
                                let search = ui
                                    .add(
                                        egui::TextEdit::singleline(&mut pane.filter)
                                            .id(search_id)
                                            .hint_text("Search files")
                                            .frame(egui::Frame::NONE)
                                            .margin(Margin::ZERO)
                                            .min_size(vec2(0.0, 18.0))
                                            .align(Align2::LEFT_CENTER)
                                            .desired_width(width),
                                    )
                                    .accessible_name("Search files");
                                if pane.focus_filter {
                                    search.request_focus();
                                    set_text_cursor_end(ui.ctx(), search_id, &pane.filter);
                                    pane.focus_filter = false;
                                }
                                if search.changed() {
                                    pane.last_clicked = None;
                                    action.interacted = true;
                                }
                                if search.has_focus() || search.clicked() {
                                    action.interacted = true;
                                }
                                if !pane.filter.is_empty() && ui.add(clear).clicked() {
                                    pane.filter.clear();
                                    pane.last_clicked = None;
                                    search.request_focus();
                                    action.interacted = true;
                                }
                                if search.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Escape))
                                {
                                    pane.filter.clear();
                                    pane.last_clicked = None;
                                }
                                if search.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    search_enter = true;
                                }
                            });
                        });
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
        let filter_query = pane.filter.trim().to_owned();
        let total_entries = pane.entry_count();
        let entries = pane.filtered_entries_cached();
        let mut clicked_row: Option<(usize, bool, bool)> = None;
        let mut open_dir: Option<String> = None;

        if search_enter && !filter_query.is_empty() && !loading {
            if looks_like_path(&filter_query) {
                nav = Some(Navigation::to(Some(filter_query.clone())));
            } else if let Some(exact_dir) = entries
                .iter()
                .find(|e| e.is_dir && e.name.eq_ignore_ascii_case(&filter_query))
            {
                open_dir = Some(exact_dir.name.clone());
            } else if entries.len() == 1 {
                if entries[0].is_dir {
                    open_dir = Some(entries[0].name.clone());
                } else {
                    pane.selected.clear();
                    pane.selected.insert(entries[0].name.clone());
                    pane.last_clicked = Some(0);
                }
            }
        }

        let ghost_overlays: Vec<&(String, RemoteOverlay)> = overlays
            .iter()
            .filter(|(name, _)| {
                let clean = name.trim_end_matches('/');
                contains_ignore_case(clean, &filter_query)
                    && !entries.iter().any(|e| e.name == clean)
            })
            .collect();

        let scroll = egui::ScrollArea::vertical()
            .id_salt(id)
            .min_scrolled_height(list_height)
            .max_height(list_height)
            .auto_shrink([false, false])
            .scroll_source(egui::scroll_area::ScrollSource {
                scroll_bar: true,
                drag: egui::scroll_area::DragScroll::Never,
                mouse_wheel: true,
            });
        let drop_pointer = drop_target.and_then(|dt| dt.pointer_pos);
        let can_drag_rows = !loading && pane.current_path().is_some();
        let list_rect = if loading || (entries.is_empty() && ghost_overlays.is_empty()) {
            scroll
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    if loading {
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.add_space(12.0);
                            ui.add(widgets::Spinner::default());
                            ui.label(RichText::new("Reading folder…").color(theme::MUTED));
                        });
                    } else if !filter_query.is_empty() {
                        ui.add_space(10.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.add_space(12.0);
                            ui.label(
                                RichText::new(format!("No items match \"{filter_query}\"."))
                                    .color(theme::MUTED),
                            );
                            if ui
                                .add(Button::new("Clear search").kind(Kind::Ghost).height(24.0))
                                .clicked()
                            {
                                pane.filter.clear();
                                pane.last_clicked = None;
                                pane.focus_filter = true;
                            }
                        });
                    } else {
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.add_space(12.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "This folder is empty. Drop files here or send them from the other side.",
                                    )
                                    .color(theme::MUTED),
                                )
                                .wrap(),
                            );
                        });
                    }
                })
                .inner_rect
        } else {
            let total_rows = entries.len() + ghost_overlays.len();
            scroll
                .show_rows(ui, FILE_ROW_HEIGHT, total_rows, |ui, row_range| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for idx in row_range {
                        if let Some(entry) = entries.get(idx) {
                            let selected = pane.selected.contains(&entry.name);
                            let overlay = find_overlay(overlays, &entry.name, entry.is_dir);
                            let cross = matches.get(&entry.name).copied();
                            let (resp, checkbox_clicked, drop_hit) = paint_file_row(
                                ui,
                                entry,
                                selected,
                                overlay.as_ref(),
                                cross,
                                has_comparison,
                                other_device,
                                (show_type, show_date),
                                can_drag_rows,
                                drop_pointer,
                            );
                            if drop_hit {
                                action.drop_subfolder = Some(entry.name.clone());
                            }
                            if can_drag_rows && resp.drag_started_by(egui::PointerButton::Primary) {
                                let (items, from_selection) = if pane.selected.contains(&entry.name)
                                {
                                    (pane.selected.iter().cloned().collect(), true)
                                } else {
                                    (vec![entry.name.clone()], false)
                                };
                                let origin = ui
                                    .input(|i| {
                                        i.pointer
                                            .press_origin()
                                            .or_else(|| i.pointer.interact_pos())
                                    })
                                    .unwrap_or_else(|| resp.rect.center());
                                action.drag_started = Some((items, from_selection, origin));
                                action.interacted = true;
                            }
                            if checkbox_clicked {
                                clicked_row = Some((idx, true, false));
                            } else if entry.is_dir
                                && (resp.double_clicked()
                                    || resp.has_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                            {
                                open_dir = Some(entry.name.clone());
                            } else if resp.clicked() {
                                let mods = ui.input(|i| i.modifiers);
                                clicked_row = Some((idx, mods.command || mods.ctrl, mods.shift));
                            }
                        } else if let Some((name, overlay)) =
                            ghost_overlays.get(idx - entries.len())
                        {
                            let clean = name.trim_end_matches('/');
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
                                false,
                                None,
                            );
                        }
                    }
                })
                .inner_rect
        };

        if let Some((idx, toggle, range)) = clicked_row {
            let name = &entries[idx].name;
            if range && let Some(anchor) = pane.last_clicked {
                let (lo, hi) = if anchor <= idx {
                    (anchor, idx)
                } else {
                    (idx, anchor)
                };
                for item in &entries[lo..=hi] {
                    pane.selected.insert(item.name.clone());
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
                        let shown = entries.len();
                        let count_text = if !filter_query.is_empty() {
                            format!("{shown} of {total_entries} items")
                        } else if shown == 1 {
                            "1 item".to_owned()
                        } else {
                            format!("{shown} items")
                        };
                        if let Some(free) = free_space {
                            format!("{count_text} · {} free", crate::transfer::size(free))
                        } else {
                            count_text
                        }
                    };
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let transfer_ready = can_transfer && sel_count > 0 && destination.is_some();
                        let transfer_kind = if sel_count > 0 {
                            Kind::Primary
                        } else {
                            Kind::Outline
                        };
                        if ui
                            .add_enabled(
                                transfer_ready,
                                Button::new(action_verb).kind(transfer_kind).height(26.0),
                            )
                            .on_hover_text(format!("{action_verb} selected items"))
                            .on_disabled_hover_text(if sel_count == 0 {
                                "Select one or more items first"
                            } else {
                                "Wait for the destination folder to load"
                            })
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
                            for e in entries.iter() {
                                if !matches!(
                                    matches.get(&e.name),
                                    Some(CrossPaneMatch::SameSize | CrossPaneMatch::BothDirs)
                                ) {
                                    pane.selected.insert(e.name.clone());
                                }
                            }
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&footer).small().color(theme::MUTED),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&footer);
                        });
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
        let pane_rect = ui.max_rect();
        if let Some(dt) = drop_target {
            let over_pane = dt.pointer_pos.is_some_and(|p| pane_rect.contains(p));
            action.drop_hovered = over_pane;
            if over_pane || dt.highlight_anywhere {
                let banner = if let Some(sub) = &action.drop_subfolder {
                    format!("{} · {sub}/", dt.banner)
                } else {
                    dt.banner.to_owned()
                };
                paint_drop_zone(
                    ui,
                    pane_rect,
                    list_rect,
                    &banner,
                    action.drop_subfolder.is_some(),
                );
            }
        }
        if ui.rect_contains_pointer(pane_rect) {
            action.hovered = true;
            if ui.input(|i| i.pointer.any_pressed()) {
                action.interacted = true;
            }
        }
        if clicked_row.is_some() || nav.is_some() {
            action.interacted = true;
        }
    });

    action.nav = nav;
    action
}

fn paint_drop_zone(
    ui: &Ui,
    pane_rect: Rect,
    list_rect: Rect,
    banner: &str,
    subfolder_highlighted: bool,
) {
    let painter = ui.painter();
    if subfolder_highlighted {
        painter.rect_stroke(
            pane_rect,
            CornerRadius::same(8),
            Stroke::new(1.5, theme::ACCENT.gamma_multiply(0.7)),
            StrokeKind::Inside,
        );
        return;
    }
    painter.rect_filled(
        list_rect,
        CornerRadius::ZERO,
        theme::ACCENT.gamma_multiply(0.08),
    );
    painter.rect_stroke(
        pane_rect,
        CornerRadius::same(8),
        Stroke::new(2.0, theme::ACCENT),
        StrokeKind::Inside,
    );

    let font = theme::semibold(12.0);
    let galley = painter.layout_no_wrap(banner.to_owned(), font, theme::TEXT);
    let pad_x = 12.0;
    let pad_y = 6.0;
    let icon_size = 13.0;
    let gap = 6.0;
    let pill_w =
        (pad_x * 2.0 + icon_size + gap + galley.size().x).min((list_rect.width() - 16.0).max(80.0));
    let pill_h = (galley.size().y + pad_y * 2.0).max(26.0);
    let pill_rect = Rect::from_center_size(
        pos2(
            list_rect.center().x,
            (list_rect.bottom() - pill_h * 0.5 - 10.0).max(list_rect.center().y),
        ),
        vec2(pill_w, pill_h),
    );
    painter.rect(
        pill_rect,
        CornerRadius::same(13),
        theme::PANEL,
        Stroke::new(1.5, theme::ACCENT),
        StrokeKind::Inside,
    );
    let icon_rect = Rect::from_min_size(
        pos2(
            pill_rect.left() + pad_x,
            pill_rect.center().y - icon_size * 0.5,
        ),
        Vec2::splat(icon_size),
    );
    widgets::paint_icon(painter, icon_rect, Icon::Upload, theme::ACCENT);
    let text_x = icon_rect.right() + gap;
    let max_text_w = (pill_rect.right() - pad_x - text_x).max(24.0);
    widgets::text(
        painter,
        pos2(text_x, pill_rect.center().y),
        Align2::LEFT_CENTER,
        banner.to_owned(),
        theme::semibold(12.0),
        theme::TEXT,
        max_text_w,
    );
}

fn paint_drag_badge(
    ctx: &egui::Context,
    pointer_pos: egui::Pos2,
    items: &[String],
    target_label: Option<&str>,
) {
    let label = match items {
        [single] => single.clone(),
        many => format!("{} items", many.len()),
    };
    let layer_id = egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("file_drag_preview"));
    let painter = ctx.layer_painter(layer_id);

    let title_galley = painter.layout_no_wrap(label, theme::semibold(12.5), theme::TEXT);
    let sub_galley = target_label
        .map(|t| painter.layout_no_wrap(t.to_owned(), theme::regular(11.5), theme::ACCENT));

    let pad_x = 10.0;
    let pad_y = 7.0;
    let icon_size = 14.0;
    let gap = 7.0;
    let text_w = title_galley
        .size()
        .x
        .max(sub_galley.as_ref().map_or(0.0, |g| g.size().x))
        .min(260.0);
    let badge_w = pad_x * 2.0 + icon_size + gap + text_w;
    let badge_h = if let Some(sub) = &sub_galley {
        pad_y * 2.0 + title_galley.size().y + 2.0 + sub.size().y
    } else {
        pad_y * 2.0 + title_galley.size().y.max(icon_size)
    };

    let screen = ctx.content_rect();
    let mut origin = pointer_pos + vec2(14.0, 14.0);
    if origin.x + badge_w > screen.right() - 8.0 {
        origin.x = (pointer_pos.x - badge_w - 10.0).max(screen.left() + 8.0);
    }
    if origin.y + badge_h > screen.bottom() - 8.0 {
        origin.y = (pointer_pos.y - badge_h - 10.0).max(screen.top() + 8.0);
    }
    let rect = Rect::from_min_size(origin, vec2(badge_w, badge_h));
    let stroke = if target_label.is_some() {
        Stroke::new(1.5, theme::ACCENT)
    } else {
        Stroke::new(1.0, theme::CONTROL_BORDER)
    };
    painter.rect(
        rect,
        CornerRadius::same(8),
        theme::PANEL,
        stroke,
        StrokeKind::Inside,
    );

    let icon_rect = Rect::from_min_size(
        pos2(rect.left() + pad_x, rect.top() + pad_y + 1.0),
        Vec2::splat(icon_size),
    );
    widgets::paint_icon(
        &painter,
        icon_rect,
        if items.len() == 1 {
            Icon::File
        } else {
            Icon::Folder
        },
        if target_label.is_some() {
            theme::ACCENT
        } else {
            theme::MUTED
        },
    );
    let text_x = icon_rect.right() + gap;
    painter.galley(pos2(text_x, rect.top() + pad_y), title_galley, theme::TEXT);
    if let Some(sub) = sub_galley {
        painter.galley(
            pos2(text_x, rect.bottom() - pad_y - sub.size().y),
            sub,
            theme::ACCENT,
        );
    }
}

pub(in crate::gui) fn set_text_cursor_end(ctx: &egui::Context, id: egui::Id, text: &str) {
    let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
    let end = egui::text::CCursor::new(text.chars().count());
    state
        .cursor
        .set_char_range(Some(egui::text::CCursorRange::one(end)));
    state.store(ctx, id);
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
    can_drag: bool,
    drop_pointer: Option<egui::Pos2>,
) -> (egui::Response, bool, bool) {
    let sense = if can_drag {
        Sense::click_and_drag()
    } else {
        Sense::click()
    };
    let (rect, response) = widgets::row(ui, FILE_ROW_HEIGHT, sense);
    response.widget_info(|| {
        WidgetInfo::selected(Role::ListBoxOption, true, selected, entry.name.as_str())
    });
    let drop_highlighted = entry.is_dir && drop_pointer.is_some_and(|p| rect.contains(p));
    let painter = ui.painter();

    let bg = if drop_highlighted {
        Some(theme::ACCENT_SOFT)
    } else if selected {
        Some(theme::SELECTED_FILL)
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
    if drop_highlighted {
        painter.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(1.5, theme::ACCENT),
            StrokeKind::Inside,
        );
    } else if response.has_focus() {
        painter.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(2.0, theme::ACCENT),
            StrokeKind::Inside,
        );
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
    let space_toggle = response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Space));
    let checkbox_clicked = space_toggle
        || (response.clicked()
            && response
                .interact_pointer_pos()
                .is_some_and(|p| p.x <= rect.left() + 26.0));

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
        Some(RemoteOverlay::Queued) => "Queued".to_owned(),
        _ if entry.is_dir => "–".to_owned(),
        _ => crate::transfer::size(entry.bytes),
    };
    widgets::text(
        painter,
        pos2(size_right, rect.center().y),
        Align2::RIGHT_CENTER,
        right_text,
        theme::mono(11.5),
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
            .map_or_else(|| "–".to_owned(), |date| date.date().to_string());
        widgets::text(
            painter,
            pos2(rect.right() - 12.0, rect.center().y),
            Align2::RIGHT_CENTER,
            date,
            theme::mono(11.5),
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
        Some(RemoteOverlay::Skipped) => (Some("Same, skipped".to_owned()), theme::FAINT, false),
        Some(RemoteOverlay::Queued) => (None, theme::FAINT, false),
        None => match cross {
            Some(CrossPaneMatch::SameSize | CrossPaneMatch::BothDirs) => {
                (Some("In both".to_owned()), theme::GREEN, false)
            }
            Some(CrossPaneMatch::DifferentSize(_)) => {
                (Some("Diff size".to_owned()), theme::AMBER, false)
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
    let avail_name_area = (name_limit - name_left).max(0.0);
    let max_name_w = (avail_name_area - tag_w - 8.0).max(avail_name_area.min(24.0));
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
    let tag_avail = (name_limit - (name_rect.right() + 6.0)).max(0.0);
    if draw_check && tag_avail >= 14.0 {
        let check_rect = Rect::from_center_size(
            pos2(name_rect.right() + 10.0, rect.center().y),
            Vec2::splat(12.0),
        );
        widgets::paint_icon(painter, check_rect, Icon::Check, theme::GREEN);
    } else if let Some(tag) = tag_text
        && tag_avail >= 24.0
    {
        widgets::text(
            painter,
            pos2(name_rect.right() + 6.0, rect.center().y),
            Align2::LEFT_CENTER,
            tag,
            theme::semibold(11.0),
            tag_color,
            tag_w.min(tag_avail),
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
        drop_highlighted,
    )
}

fn queue_session_row(
    ui: &mut Ui,
    session: &mut crate::gui::Session,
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
                                .on_hover_text("Open the folder these files were saved in")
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

pub(in crate::gui) fn paint_progress_bar(ui: &mut Ui, percent: u8, color: Color32) {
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
pub(in crate::gui) fn speed_limit_button(
    ui: &mut Ui,
    limit_mbps: &mut Option<f64>,
    draft: &mut String,
) {
    let (label, kind) = match *limit_mbps {
        None => ("Speed: Unlimited".to_owned(), Kind::Ghost),
        Some(mbps) => (
            format!("Limit: {} MB/s", format_speed_limit_arg(mbps)),
            Kind::Outline,
        ),
    };
    let response = ui
        .add(Button::new(&label).kind(kind).height(26.0))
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
            let edit = ui
                .add(
                    egui::TextEdit::singleline(draft)
                        .hint_text("MB/s")
                        .desired_width(72.0),
                )
                .accessible_name("Speed limit in MB/s");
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
