//! Choose Monitor well: host display layout and topology controls.

use eframe::egui::{
    self, Color32, ComboBox, CornerRadius, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
    pos2, vec2,
};

use super::screen::PlaybackContext;
use super::task::PollState;
use super::widgets::{self, Button, Icon, Kind};
use super::{Gui, theme};
use crate::display_topology::{
    self, DisplayCommand, DisplayModeInfo, DisplayPosition, DisplayState, TopologyMonitor,
};
use crate::preview::Status as PreviewStatus;
use crate::proto::HostDisplays;

struct DisplayRow<'a> {
    number: u32,
    editable: bool,
    mutable: bool,
    last_on: bool,
    can_solo: bool,
    capture_name: Option<&'a str>,
    captured: bool,
}

impl Gui {
    /// Paints Choose Monitor into the Screen card well, including 1 fps live
    /// playback for remote hosts.
    /// `topology_capable` is the device probe's `choose_monitor`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn choose_monitor_well(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        target: &str,
        displays: &HostDisplays,
        os: &str,
        topology_capable: bool,
        playback: PlaybackContext<'_>,
    ) {
        self.poll_display_topology(ui.ctx());
        if !target.is_empty() {
            self.poll_pending_countdown(ui.ctx(), target);
        }

        let painter = ui.painter_at(rect);
        let well = rect.shrink(12.0);
        painter.rect_filled(well, CornerRadius::same(6), theme::BG);

        if target.is_empty() {
            paint_centered(
                &painter,
                well,
                "Select a computer to view or arrange its monitors",
                None,
                theme::FAINT,
            );
            return;
        }

        // Sticky Keep/Undo strip stays visible while the rest scrolls.
        let sticky = self
            .display_topology
            .as_ref()
            .filter(|_| self.display_topology_for == target)
            .and_then(|state| state.pending.clone());
        let sticky_h = if let Some(pending) = &sticky {
            let mut h: f32 = if well.width() < 360.0 { 74.0 } else { 42.0 };
            if !pending.detail.is_empty() {
                h += 20.0;
            }
            h.min((well.height() * 0.45).max(42.0))
        } else {
            0.0
        };
        let (sticky_rect, scroll_rect) = if sticky_h > 0.0 {
            let (top, bottom) = well.split_top_bottom_at_y(well.top() + sticky_h);
            (top, bottom)
        } else {
            (Rect::NOTHING, well)
        };
        if let Some(pending) = sticky {
            let mut sticky_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(sticky_rect.shrink2(vec2(12.0, 0.0)))
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            sticky_ui.set_clip_rect(sticky_rect.intersect(sticky_ui.clip_rect()));
            sticky_ui.painter().rect_filled(sticky_rect, 0.0, theme::BG);
            sticky_ui.painter().hline(
                sticky_rect.x_range(),
                sticky_rect.bottom() - 0.5,
                Stroke::new(1.0, theme::LINE),
            );
            self.paint_pending_bar(&mut sticky_ui, target, &pending);
        }

        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(scroll_rect.shrink2(vec2(12.0, 0.0)))
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        child.set_clip_rect(scroll_rect.intersect(child.clip_rect()));
        child.spacing_mut().item_spacing = vec2(8.0, 8.0);
        let well_height = scroll_rect.height();

        // Wheel/scrollbar only — drag must rearrange monitors, not scroll the well.
        egui::ScrollArea::vertical()
            .id_salt(("choose-monitor-scroll", target))
            .auto_shrink([false, false])
            .scroll_source(egui::scroll_area::ScrollSource {
                scroll_bar: true,
                drag: egui::scroll_area::DragScroll::Never,
                mouse_wheel: true,
            })
            .show(&mut child, |ui| {
                ui.add_space(10.0);
                self.choose_monitor_body(
                    ui,
                    target,
                    displays,
                    os,
                    topology_capable,
                    &playback,
                    well_height,
                );
                ui.add_space(10.0);
            });
    }

    fn paint_pending_bar(
        &mut self,
        ui: &mut Ui,
        target: &str,
        pending: &crate::display_topology::PendingChange,
    ) {
        let busy = self.topology_command_running();
        let seconds = self.pending_seconds(pending);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 4.0);
            let title = if pending.delayed {
                format!("Switching preset in {seconds}s")
            } else {
                format!("Keep this change? {seconds}s")
            };
            ui.label(RichText::new(title).color(theme::AMBER));
            ui.add_enabled_ui(!busy, |ui| {
                let undo_label = if pending.delayed { "Cancel" } else { "Undo" };
                if ui
                    .add(Button::new(undo_label).kind(Kind::Outline).height(28.0))
                    .clicked()
                {
                    self.display_topology_command(
                        ui.ctx(),
                        target.to_owned(),
                        DisplayCommand::Revert,
                    );
                }
                if !pending.delayed
                    && ui
                        .add(Button::new("Keep changes").kind(Kind::Primary).height(28.0))
                        .clicked()
                {
                    self.display_topology_command(
                        ui.ctx(),
                        target.to_owned(),
                        DisplayCommand::Keep,
                    );
                }
            });
        });
        if !pending.detail.is_empty() {
            ui.add(
                egui::Label::new(RichText::new(&pending.detail).small().color(theme::MUTED))
                    .truncate(),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn choose_monitor_body(
        &mut self,
        ui: &mut Ui,
        target: &str,
        displays: &HostDisplays,
        os: &str,
        topology_capable: bool,
        playback: &PlaybackContext<'_>,
        well_height: f32,
    ) {
        let local = playback.local || self.is_local_topology_target(target);
        let can_topology = topology_capable || (local && display_topology::supported());
        if can_topology && self.display_topology_for != target {
            self.refresh_display_topology(ui.ctx(), target.to_owned());
        }

        // Never paint another device's topology onto this target.
        let topology = if can_topology
            && self.display_topology_for == target
            && let Some(state) = &self.display_topology
        {
            state.clone()
        } else {
            synthesize_topology(displays, os)
        };
        let monitors = compose_monitors(displays, &topology);
        let topology_ready =
            can_topology && self.display_topology_for == target && self.display_topology.is_some();
        let mutable = topology.mutable && topology_ready;
        let pending_change = topology_ready && topology.pending.is_some();
        let topology_busy = self.topology_busy(target, can_topology);
        let editable = mutable && !topology_busy && !pending_change;
        if !editable {
            self.layout_drag = None;
        }
        let identifying = self
            .identify_until
            .is_some_and(|until| until > std::time::Instant::now());
        if !identifying {
            self.identify_until = None;
        }

        let saved = self.monitor_for(target);
        let selected = monitors
            .iter()
            .find(|m| m.capture_name.is_some() && m.capture_name == saved);
        let all = displays.whole && saved.is_none();
        let capture = match selected {
            Some(m) => format!("Display {}", m.layout_number),
            None if all => "All displays".to_owned(),
            None => "Host default".to_owned(),
        };

        // 1 fps live playback for remote computers.
        if !local {
            self.choose_monitor_playback(ui, target, &capture, playback, well_height);
        }

        if let Some(note) = capability_note(
            os,
            topology.supported || can_topology,
            mutable,
            can_topology,
        ) {
            ui.label(RichText::new(note).small().color(theme::MUTED));
        }

        if let Some(err) = &self.display_topology_error {
            ui.label(RichText::new(err).small().color(theme::AMBER));
        }

        // Until the host's topology arrives, the panels stand in for it.
        let cards: Vec<TopologyMonitor> = if topology.monitors.is_empty() {
            monitors.iter().map(LayoutMonitor::as_topology).collect()
        } else {
            topology.monitors.clone()
        };
        let active_count = cards.iter().filter(|monitor| monitor.active).count();
        let has_standby = mutable && cards.iter().any(|monitor| !monitor.active);

        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Capture").font(theme::semibold(14.0)));
            if !all {
                ui.label(RichText::new(&capture).color(theme::ACCENT));
            }
            let identify = Button::new("Identify");
            let all_on = Button::new("All on").kind(Kind::Ghost);
            let tools_width = identify.width(ui)
                + 28.0
                + ui.spacing().item_spacing.x
                + if has_standby {
                    all_on.width(ui) + ui.spacing().item_spacing.x
                } else {
                    0.0
                }
                + if displays.whole {
                    widgets::text_width(ui, "All displays", theme::regular(13.0)) + 30.0
                } else {
                    0.0
                };
            ui.add_space((ui.available_size_before_wrap().x - tools_width).max(0.0));
            if displays.whole
                && ui
                    .selectable_label(all, "All displays")
                    .on_hover_text("Capture the whole desktop")
                    .clicked()
            {
                self.set_monitor_for(target, None);
            }
            if has_standby
                && ui
                    .add_enabled(editable, all_on)
                    .on_hover_text("Turn on every connected display")
                    .clicked()
            {
                let paths: Vec<String> = cards.iter().map(|m| m.path.clone()).collect();
                self.display_topology_command(
                    ui.ctx(),
                    target.to_owned(),
                    DisplayCommand::Selection { paths },
                );
            }
            if ui
                .add_enabled(!topology_busy && !monitors.is_empty(), identify)
                .on_hover_text("Highlight the display numbers")
                .clicked()
            {
                self.identify_until =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(3));
                self.display_topology_command(
                    ui.ctx(),
                    target.to_owned(),
                    DisplayCommand::Identify,
                );
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs(3));
            }
            if ui
                .add_enabled(
                    !topology_busy,
                    Button::icon_only(Icon::Refresh, "Refresh displays"),
                )
                .clicked()
            {
                self.display_topology_command(ui.ctx(), target.to_owned(), DisplayCommand::Refresh);
            }
            if topology_busy {
                ui.add(widgets::Spinner::default());
            }
        });
        if monitors.is_empty() {
            if playback.available || local {
                ui.label(
                    RichText::new(format!("{target} has not reported its monitors yet"))
                        .color(theme::MUTED),
                );
            }
        } else {
            let layout_h = if editable { 184.0 } else { 156.0 };
            let (layout_rect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), layout_h), Sense::hover());
            let mut paint_monitors = monitors.clone();
            if let Some(drag) = &self.layout_drag
                && let Some(monitor) = paint_monitors.iter_mut().find(|m| {
                    m.path
                        .as_deref()
                        .is_some_and(|p| p.eq_ignore_ascii_case(&drag.path))
                })
            {
                monitor.x = drag.live_x;
                monitor.y = drag.live_y;
            }
            match interactive_layout(
                ui,
                layout_rect,
                LayoutInteract {
                    monitors: &paint_monitors,
                    originals: &monitors,
                    selected: saved.as_deref(),
                    all,
                    identify: identifying,
                    arrange_enabled: editable,
                    drag: &mut self.layout_drag,
                },
            ) {
                LayoutAction::Capture(name) => self.set_monitor_for(target, Some(name)),
                LayoutAction::Arrange(positions) => {
                    self.layout_drag = None;
                    self.display_topology_command(
                        ui.ctx(),
                        target.to_owned(),
                        DisplayCommand::Arrange { positions },
                    );
                }
                LayoutAction::None => {}
            }
        }
        ui.horizontal_wrapped(|ui| {
            let hint = if self.layout_drag.is_some() {
                "Release to snap to a neighbor · Esc to cancel"
            } else if editable {
                "Click to capture · Drag to rearrange on host"
            } else if topology_ready && !mutable {
                "Click to capture · Read-only layout"
            } else {
                "Click a display to capture it"
            };
            if !monitors.is_empty() {
                ui.label(RichText::new(hint).small().color(theme::MUTED));
            }
            let settings = Button::new("Display settings")
                .kind(Kind::Ghost)
                .icon(Icon::Gear);
            ui.add_space((ui.available_size_before_wrap().x - settings.width(ui)).max(0.0));
            if ui
                .add_enabled(!topology_busy, settings)
                .on_hover_text("Open display settings on the host")
                .clicked()
            {
                self.display_topology_command(
                    ui.ctx(),
                    target.to_owned(),
                    DisplayCommand::OpenSettings,
                );
            }
        });

        if !topology.message.is_empty() {
            let color = if topology.preset_failed() {
                theme::AMBER
            } else {
                theme::MUTED
            };
            ui.label(RichText::new(&topology.message).small().color(color));
        }

        if !cards.is_empty() {
            egui::Frame::new()
                .fill(theme::PANEL)
                .stroke(Stroke::new(1.0, theme::LINE))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for (i, monitor) in cards.iter().enumerate() {
                        if i > 0 {
                            widgets::rule(ui);
                        }
                        let panel = monitors.iter().find(|m| {
                            m.path.as_deref() == Some(monitor.path.as_str())
                                || (m.path.is_none()
                                    && m.capture_name.as_deref() == Some(&monitor.capture_name))
                        });
                        let name = panel.and_then(|m| m.capture_name.as_deref());
                        let captured =
                            monitor.active && (all || (name.is_some() && name == saved.as_deref()));
                        let number = if monitor.number > 0 {
                            monitor.number
                        } else {
                            i as u32 + 1
                        };
                        ui.push_id((target, &monitor.path, number), |ui| {
                            self.display_row(
                                ui,
                                target,
                                monitor,
                                DisplayRow {
                                    number,
                                    editable,
                                    mutable,
                                    last_on: monitor.active && active_count <= 1,
                                    can_solo: mutable && (active_count > 1 || !monitor.active),
                                    capture_name: name,
                                    captured,
                                },
                            );
                        });
                    }
                });
        }

        if !mutable {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            if !topology.presets.is_empty() {
                let presets_label = if topology.active_preset.is_empty() {
                    format!("Presets · {}", topology.presets.len())
                } else {
                    format!("Presets · {}", topology.active_preset)
                };
                let presets = Button::new(&presets_label)
                    .kind(Kind::Ghost)
                    .icon(Icon::ChevronDown);
                let menu = ui.add_enabled(editable, presets);
                egui::Popup::menu(&menu).show(|ui| {
                    for preset in &topology.presets {
                        let active = topology.active_preset.eq_ignore_ascii_case(&preset.name);
                        let count = preset.paths.len();
                        let label = format!(
                            "{} · {count} {}",
                            preset.name,
                            if count == 1 { "screen" } else { "screens" }
                        );
                        if ui.selectable_label(active, label).clicked() {
                            self.display_topology_command(
                                ui.ctx(),
                                target.to_owned(),
                                DisplayCommand::Preset {
                                    name: preset.name.clone(),
                                },
                            );
                            ui.close();
                        }
                    }
                    if topology.presets.len() >= 2
                        && let Some(next) = topology.next_preset()
                    {
                        ui.separator();
                        if ui
                            .button("Next preset")
                            .on_hover_text("Ctrl+Shift+M on the host")
                            .clicked()
                        {
                            self.display_topology_command(
                                ui.ctx(),
                                target.to_owned(),
                                DisplayCommand::Preset {
                                    name: next.to_owned(),
                                },
                            );
                            ui.close();
                        }
                    }
                });
            }
            if self.show_save_preset {
                let input_w = 140.0_f32.min((ui.available_width() - 12.0).max(80.0));
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.save_preset_draft)
                        .desired_width(input_w)
                        .hint_text("Preset name"),
                );
                let draft = self.save_preset_draft.trim().to_owned();
                let replacing = !draft.is_empty()
                    && topology
                        .presets
                        .iter()
                        .any(|p| p.name.eq_ignore_ascii_case(&draft));
                let submit_enter = editable
                    && !draft.is_empty()
                    && edit.lost_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let cancel_esc = edit.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape));
                let mut save_clicked = false;
                ui.add_enabled_ui(editable && !draft.is_empty(), |ui| {
                    let save_label = if replacing { "Replace" } else { "Save" };
                    if ui
                        .add(Button::new(save_label).kind(Kind::Primary).height(28.0))
                        .on_hover_text(if replacing {
                            "Overwrite the preset that already uses this name"
                        } else {
                            "Save which screens are on as a new preset"
                        })
                        .clicked()
                    {
                        save_clicked = true;
                    }
                });
                if submit_enter || save_clicked {
                    self.show_save_preset = false;
                    self.display_topology_command(
                        ui.ctx(),
                        target.to_owned(),
                        DisplayCommand::SavePreset {
                            name: draft.clone(),
                            replace: replacing,
                        },
                    );
                } else if cancel_esc
                    || ui
                        .add(Button::new("Cancel").kind(Kind::Ghost).height(28.0))
                        .clicked()
                {
                    self.show_save_preset = false;
                }
            } else {
                let save = Button::new("Save current layout")
                    .kind(Kind::Ghost)
                    .icon(Icon::Plus);
                ui.add_space((ui.available_size_before_wrap().x - save.width(ui)).max(0.0));
                if ui
                    .add_enabled(editable, save)
                    .on_hover_text("Save which screens are on as a named preset")
                    .clicked()
                {
                    self.save_preset_draft.clear();
                    self.show_save_preset = true;
                }
            }
        });
    }

    /// 1 fps live playback header and viewport for a remote computer.
    fn choose_monitor_playback(
        &mut self,
        ui: &mut Ui,
        target: &str,
        capture: &str,
        playback: &PlaybackContext<'_>,
        well_height: f32,
    ) {
        if !playback.available {
            egui::Frame::new()
                .fill(theme::PANEL)
                .stroke(Stroke::new(1.0, theme::LINE))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(playback.unavailable).color(theme::MUTED));
                });
            return;
        }

        let live =
            !self.preview_paused && matches!(playback.status, Some((PreviewStatus::Live(_), _)));
        let screen = self.preview_screen_size();
        let meta = if self.preview_paused {
            format!("{capture} · Paused")
        } else if screen != [0, 0] {
            format!("{capture} · {}×{} · 1 fps", screen[0], screen[1])
        } else {
            format!("{capture} · 1 fps")
        };

        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Live playback").font(theme::semibold(14.0)));
            if live {
                widgets::dot(ui, theme::GREEN);
            }
            ui.label(
                RichText::new(&meta)
                    .font(theme::mono(11.5))
                    .color(theme::MUTED),
            );
            let toggle_label = if self.preview_paused {
                "Resume"
            } else {
                "Pause"
            };
            let toggle = Button::new(toggle_label).kind(Kind::Ghost).height(26.0);
            ui.add_space((ui.available_size_before_wrap().x - toggle.width(ui)).max(0.0));
            if ui
                .add(toggle)
                .on_hover_text(if self.preview_paused {
                    "Resume 1 fps live playback of the selected display"
                } else {
                    "Pause 1 fps live playback"
                })
                .clicked()
            {
                self.preview_paused = !self.preview_paused;
                ui.ctx().request_repaint();
            }
        });

        let avail_w = ui.available_width().max(120.0);
        let playback_h = if self.preview_paused {
            72.0
        } else {
            let max_h = (well_height * 0.48).clamp(160.0, 280.0);
            let aspect = if screen[0] > 0 && screen[1] > 0 {
                (screen[0] as f32 / screen[1] as f32).clamp(0.75, 3.6)
            } else {
                16.0 / 9.0
            };
            (avail_w / aspect).clamp(140.0, max_h)
        };
        let (rect, _) = ui.allocate_exact_size(vec2(avail_w, playback_h), Sense::hover());
        self.paint_live_playback(ui, rect, target, capture, playback);
    }

    fn display_row(
        &mut self,
        ui: &mut Ui,
        target: &str,
        monitor: &TopologyMonitor,
        row: DisplayRow<'_>,
    ) {
        let DisplayRow {
            number,
            editable,
            mutable,
            last_on,
            can_solo,
            capture_name,
            captured,
        } = row;
        let mode_id = ui.make_persistent_id("mode");
        let mut expanded = ui.data(|data| data.get_temp::<bool>(mode_id).unwrap_or(false));
        let mode = if !monitor.active {
            if monitor.native_width > 0 {
                format!(
                    "Native {} × {}",
                    monitor.native_width, monitor.native_height
                )
            } else {
                "Standby".to_owned()
            }
        } else if monitor.width == 0 {
            "Mode unavailable".to_owned()
        } else if monitor.hz == 0 {
            format!("{} × {}", monitor.width, monitor.height)
        } else {
            format!("{} × {} · {} Hz", monitor.width, monitor.height, monitor.hz)
        };
        let mode_w = Button::new(&mode).icon(Icon::ChevronDown).width(ui);
        let solo_btn = Button::new("Only").kind(Kind::Ghost).height(26.0);
        let solo_w = if can_solo {
            solo_btn.width(ui) + 8.0
        } else {
            0.0
        };
        let switch_w = if mutable { 64.0 } else { 0.0 };
        let stacked = ui.available_width() < 158.0 + switch_w + solo_w + mode_w;
        let mut mode_field = |ui: &mut Ui| {
            if mutable && monitor.active {
                if ui
                    .add(
                        Button::new(&mode)
                            .icon(if expanded {
                                Icon::ChevronUp
                            } else {
                                Icon::ChevronDown
                            })
                            .kind(Kind::Ghost),
                    )
                    .on_hover_text("Resolution and refresh rate")
                    .clicked()
                {
                    expanded = !expanded;
                    ui.data_mut(|data| data.insert_temp(mode_id, expanded));
                }
            } else {
                ui.label(RichText::new(&mode).color(theme::MUTED));
            }
        };
        ui.horizontal(|ui| {
            let info_w = (ui.available_width()
                - switch_w
                - solo_w
                - if stacked { 0.0 } else { mode_w + 8.0 })
            .max(48.0);
            let (rect, response) = ui.allocate_exact_size(
                vec2(info_w, 36.0),
                if capture_name.is_some() {
                    Sense::click()
                } else {
                    Sense::hover()
                },
            );
            let badge =
                Rect::from_center_size(rect.left_center() + vec2(13.0, 0.0), Vec2::splat(26.0));
            ui.painter().rect_filled(
                badge,
                6,
                if captured {
                    theme::SELECTED_FILL
                } else if monitor.active {
                    theme::RAISED
                } else {
                    theme::BG
                },
            );
            ui.painter().text(
                badge.center(),
                egui::Align2::CENTER_CENTER,
                number.to_string(),
                theme::semibold(13.0),
                if captured {
                    theme::ACCENT
                } else if monitor.active {
                    theme::TEXT
                } else {
                    theme::FAINT
                },
            );
            let meta = [
                monitor.connection.as_str(),
                if !monitor.active {
                    "Standby"
                } else if monitor.primary {
                    "Primary"
                } else {
                    ""
                },
                if captured { "Capturing" } else { "" },
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
            let start = rect.left_center() + vec2(34.0, 0.0);
            let width = rect.right() - start.x;
            widgets::text(
                ui.painter(),
                start - vec2(0.0, if meta.is_empty() { 0.0 } else { 8.0 }),
                egui::Align2::LEFT_CENTER,
                &monitor.label,
                theme::semibold(13.0),
                if monitor.active {
                    theme::TEXT
                } else {
                    theme::MUTED
                },
                width,
            );
            if !meta.is_empty() {
                widgets::text(
                    ui.painter(),
                    start + vec2(0.0, 9.0),
                    egui::Align2::LEFT_CENTER,
                    meta,
                    theme::regular(11.5),
                    if captured {
                        theme::ACCENT
                    } else {
                        theme::MUTED
                    },
                    width,
                );
            }
            if let Some(name) = capture_name {
                let pick = response
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("Capture {} when you connect", monitor.label));
                pick.widget_info(|| {
                    egui::WidgetInfo::selected(egui::Role::Button, true, captured, &monitor.label)
                });
                if pick.has_focus() || pick.hovered() {
                    ui.painter().rect_stroke(
                        pick.rect,
                        6,
                        Stroke::new(1.0, theme::ACCENT),
                        StrokeKind::Inside,
                    );
                }
                if pick.clicked() {
                    self.set_monitor_for(target, Some(name.to_owned()));
                }
            } else {
                response.on_hover_text(&monitor.label);
            }
            if !stacked {
                mode_field(ui);
            }
            if can_solo {
                ui.add_enabled_ui(editable, |ui| {
                    if ui
                        .add(solo_btn)
                        .on_hover_text(format!(
                            "Use only {} and put other displays in standby",
                            monitor.label
                        ))
                        .clicked()
                    {
                        self.display_topology_command(
                            ui.ctx(),
                            target.to_owned(),
                            DisplayCommand::Selection {
                                paths: vec![monitor.path.clone()],
                            },
                        );
                    }
                });
            }
            if mutable {
                let mut on = monitor.active;
                let switch_label = if on { "On" } else { "Off" };
                let locked_reason = if last_on {
                    "At least one display must stay on"
                } else {
                    "Wait for the current change to finish"
                };
                ui.add_enabled_ui(editable && !last_on, |ui| {
                    let response = ui
                        .add(widgets::switch(&mut on, switch_label))
                        .on_disabled_hover_text(locked_reason);
                    if response.changed() {
                        let mut paths: Vec<String> = self
                            .display_topology
                            .as_ref()
                            .map(|s| {
                                s.monitors
                                    .iter()
                                    .filter(|m| if m.path == monitor.path { on } else { m.active })
                                    .map(|m| m.path.clone())
                                    .collect()
                            })
                            .unwrap_or_default();
                        if paths.is_empty() && on {
                            paths.push(monitor.path.clone());
                        }
                        self.display_topology_command(
                            ui.ctx(),
                            target.to_owned(),
                            DisplayCommand::Selection { paths },
                        );
                    }
                });
            }
        });
        if stacked {
            mode_field(ui);
        }
        if expanded
            && mutable
            && monitor.active
            && let Some(mode) = paint_mode_combos(ui, monitor, editable)
        {
            self.request_display_mode(
                ui.ctx(),
                target,
                DisplayCommand::Mode {
                    path: monitor.path.clone(),
                    width: mode.width,
                    height: mode.height,
                    hz: mode.hz,
                    interlaced: mode.interlaced,
                },
            );
        }
    }

    fn poll_display_topology(&mut self, ctx: &egui::Context) {
        match self.display_topology_job.poll_state() {
            PollState::Ready(Ok(state)) => {
                let now = std::time::Instant::now();
                self.display_topology_polling = false;
                let before = self.display_topology.replace(state);
                self.display_mode_inflight = None;
                self.display_topology_error = None;
                self.display_topology_at = Some(now);
                self.display_topology_checked = Some(now);
                let after = self.display_topology.as_ref();
                let moved = before
                    .as_ref()
                    .zip(after)
                    .is_some_and(|(before, after)| layout_changed(before, after));
                if moved {
                    // Connect sends a screen's position in the probed list, so
                    // an old list would capture the wrong screen.
                    self.local_displays = None;
                    self.refresh(ctx.clone(), true);
                }
                ctx.request_repaint();
            }
            PollState::Ready(Err(e)) => self.display_topology_failed(ctx, format!("{e:#}")),
            PollState::Closed => self.display_topology_failed(
                ctx,
                "The display request stopped before it finished. Refresh to try again.".into(),
            ),
            PollState::Pending => {}
        }
    }

    fn display_topology_failed(&mut self, ctx: &egui::Context, error: String) {
        self.display_mode_inflight = None;
        self.display_topology_polling = false;
        self.display_topology_checked = Some(std::time::Instant::now());
        self.display_topology_error = Some(error);
        ctx.request_repaint();
    }

    /// A topology request the person made is running. A countdown poll is not
    /// one, and must never take Keep and Undo away.
    fn topology_command_running(&self) -> bool {
        self.display_topology_job.is_running() && !self.display_topology_polling
    }

    /// Whether the topology controls wait for an answer. A failed first read
    /// doesn't count: Refresh has to stay usable, or one timeout leaves the
    /// card spinning until another device is selected.
    fn topology_busy(&self, target: &str, can_topology: bool) -> bool {
        self.topology_command_running()
            || (can_topology
                && (self.display_topology_for != target
                    || (self.display_topology.is_none() && self.display_topology_error.is_none())))
    }

    /// Seconds left on the shown countdown, by this computer's clock.
    fn pending_seconds(&self, pending: &crate::display_topology::PendingChange) -> u32 {
        seconds_left(
            pending.seconds,
            self.display_topology_at
                .map_or(std::time::Duration::ZERO, |at| at.elapsed()),
        )
    }

    /// Keep the Keep/Undo countdown label live while the host timer runs.
    fn poll_pending_countdown(&mut self, ctx: &egui::Context, target: &str) {
        if self.display_topology_job.is_running() {
            // `BgTask` wakes egui on completion; no 4 Hz polling needed.
            return;
        }
        if self.display_topology_for != target {
            return;
        }
        let Some(pending) = self
            .display_topology
            .as_ref()
            .and_then(|state| state.pending.as_ref())
        else {
            return;
        };
        let wait = countdown_poll_after(self.pending_seconds(pending));
        if self
            .display_topology_checked
            .is_none_or(|at| at.elapsed() >= wait)
        {
            self.display_topology_command(ctx, target.to_owned(), DisplayCommand::Status);
            self.display_topology_polling = true;
        }
        // Only integer seconds are displayed; wake once per second instead of 4 Hz.
        ctx.request_repaint_after(COUNTDOWN_REPAINT);
    }

    fn request_display_mode(&mut self, ctx: &egui::Context, target: &str, mode: DisplayCommand) {
        let DisplayCommand::Mode {
            path,
            width,
            height,
            hz,
            interlaced,
        } = &mode
        else {
            self.display_topology_command(ctx, target.to_owned(), mode);
            return;
        };
        let key = (path.clone(), *width, *height, *hz, *interlaced);
        if self.display_mode_inflight.as_ref() == Some(&key) {
            return;
        }
        self.display_mode_inflight = Some(key);
        self.display_topology_command(ctx, target.to_owned(), mode);
    }

    pub(crate) fn is_local_topology_target(&self, target: &str) -> bool {
        let me = {
            let tailnet = self.tailnet.lock().unwrap();
            tailnet
                .me
                .as_ref()
                .map(|node| node.short_name().to_ascii_lowercase())
        };
        me.as_deref() == Some(target.to_ascii_lowercase().as_str())
            || target.eq_ignore_ascii_case(super::THIS_COMPUTER)
            || target.is_empty()
    }

    /// True when the Screen card is aimed at this machine (not an empty
    /// selection and not a typed remote address).
    pub(crate) fn this_computer_selected(&self) -> bool {
        !self.manual_target
            && !self.selection.device.is_empty()
            && self.is_local_topology_target(&self.selection.device)
    }

    fn refresh_display_topology(&mut self, ctx: &egui::Context, target: String) {
        self.display_topology_command(ctx, target, DisplayCommand::State);
    }

    fn display_topology_command(
        &mut self,
        ctx: &egui::Context,
        target: String,
        command: DisplayCommand,
    ) {
        if self.display_topology_for != target {
            self.display_topology = None;
            self.display_mode_inflight = None;
            self.display_topology_at = None;
            self.display_topology_checked = None;
            self.identify_until = None;
        }
        self.display_topology_for = target.clone();
        self.display_topology_error = None;
        self.display_topology_polling = false;
        let port = self.remote_port;
        let local = self.is_local_topology_target(&target);
        self.display_topology_job = super::task::BgTask::spawn(self.rt.handle(), ctx, async move {
            if local {
                return tokio::task::spawn_blocking(move || display_topology::execute(command))
                    .await?;
            }
            let (addr, _) = crate::client::resolve(&target, port).await?;
            match crate::peer::call_tailscale(
                addr,
                crate::proto::Request::Displays(command),
                std::time::Duration::from_secs(30),
                b"displays done",
            )
            .await?
            {
                Some(crate::proto::Reply::DisplayState(state)) => Ok(state),
                Some(crate::proto::Reply::Refused(reason)) => anyhow::bail!("{reason}"),
                _ => anyhow::bail!(
                    "No Choose Monitor reply. Update Computer Link on {target} if it is old."
                ),
            }
        });
    }
}

/// How often the countdown label is redrawn.
const COUNTDOWN_REPAINT: std::time::Duration = std::time::Duration::from_secs(1);

/// Seconds left on a countdown the host reported `age` ago.
fn seconds_left(reported: u32, age: std::time::Duration) -> u32 {
    reported.saturating_sub(u32::try_from(age.as_secs()).unwrap_or(u32::MAX))
}

/// How long after the last answer to ask the host about its countdown again.
/// The label runs on this computer's clock, so a poll only has to notice a
/// Keep or Undo made elsewhere, and then the end. Each one is a new connection.
fn countdown_poll_after(seconds_left: u32) -> std::time::Duration {
    std::time::Duration::from_secs(if seconds_left == 0 { 1 } else { 5 })
}

/// Whether screens were turned on or off, moved or resized between two reads.
fn layout_changed(before: &DisplayState, after: &DisplayState) -> bool {
    let layout = |state: &DisplayState| -> Vec<_> {
        let mut screens: Vec<_> = state
            .monitors
            .iter()
            .filter(|m| m.active)
            .map(|m| (m.path.clone(), m.x, m.y, m.width, m.height))
            .collect();
        screens.sort();
        screens
    };
    layout(before) != layout(after)
}

/// Short top-of-well note only when capability is missing or unknown.
/// Capture and Arrange sections carry their own guidance once state is known.
fn capability_note(
    os: &str,
    supported: bool,
    mutable: bool,
    capable: bool,
) -> Option<&'static str> {
    if mutable || (capable && supported) {
        None
    } else if !capable && (supported || os_is_windows(os)) {
        Some("Update Computer Link on that host to arrange displays.")
    } else if os.is_empty() {
        None
    } else {
        Some("Layout changes need a Windows or Linux Computer Link host.")
    }
}

fn os_is_windows(os: &str) -> bool {
    os.eq_ignore_ascii_case("windows") || os.to_ascii_lowercase().contains("windows")
}

fn synthesize_topology(displays: &HostDisplays, os: &str) -> DisplayState {
    let known = !os.is_empty();
    DisplayState {
        // Optimistic until a live DisplayState arrives: any modern host can list.
        supported: known || !displays.screens.is_empty(),
        mutable: false,
        monitors: displays
            .screens
            .iter()
            .enumerate()
            .map(|(i, screen)| TopologyMonitor {
                path: screen.name.clone(),
                capture_name: screen.name.clone(),
                label: crate::displays::friendly_name(screen),
                connection: String::new(),
                number: (i as u32).saturating_add(1),
                active: true,
                primary: screen.primary,
                x: screen.x,
                y: screen.y,
                width: screen.width,
                height: screen.height,
                hz: 0,
                native_width: screen.width,
                native_height: screen.height,
                modes: Vec::new(),
            })
            .collect(),
        presets: Vec::new(),
        active_preset: String::new(),
        pending: None,
        message: String::new(),
    }
}

fn unique_resolutions(
    modes: &[DisplayModeInfo],
    monitor: &TopologyMonitor,
) -> Vec<DisplayModeInfo> {
    let mut out = Vec::new();
    for mode in modes {
        if out
            .iter()
            .any(|m: &DisplayModeInfo| m.width == mode.width && m.height == mode.height)
        {
            continue;
        }
        out.push(DisplayModeInfo {
            width: mode.width,
            height: mode.height,
            hz: mode.hz,
            interlaced: mode.interlaced,
        });
    }
    if out.is_empty() && monitor.width > 0 {
        out.push(DisplayModeInfo {
            width: monitor.width,
            height: monitor.height,
            hz: monitor.hz.max(60),
            interlaced: false,
        });
    }
    out
}

fn rates_for(
    modes: &[DisplayModeInfo],
    width: u32,
    height: u32,
    monitor: &TopologyMonitor,
) -> Vec<DisplayModeInfo> {
    let mut rates: Vec<_> = modes
        .iter()
        .filter(|m| m.width == width && m.height == height)
        .cloned()
        .collect();
    if rates.is_empty() && monitor.width == width && monitor.height == height && monitor.hz > 0 {
        rates.push(DisplayModeInfo {
            width,
            height,
            hz: monitor.hz,
            interlaced: false,
        });
    }
    rates.sort_by_key(|m| std::cmp::Reverse(m.hz));
    rates
}

fn paint_mode_combos(
    ui: &mut Ui,
    monitor: &TopologyMonitor,
    editable: bool,
) -> Option<DisplayModeInfo> {
    let TopologyMonitor {
        width,
        height,
        hz,
        native_width,
        native_height,
        ..
    } = *monitor;
    let modes = &monitor.modes;
    let resolutions = unique_resolutions(modes, monitor);
    let rates = rates_for(modes, width, height, monitor);
    let mut picked = None;
    let stack = ui.available_width() < 300.0;
    let res_w = if stack {
        ui.available_width().min(180.0)
    } else {
        150.0_f32.min((ui.available_width() * 0.52).max(100.0))
    };
    let hz_w = if stack {
        ui.available_width().min(140.0)
    } else {
        110.0_f32.min((ui.available_width() * 0.4).max(80.0))
    };
    let show_res = |ui: &mut Ui| -> Option<DisplayModeInfo> {
        let mut res_picked = None;
        ui.vertical(|ui| {
            ui.label(RichText::new("Resolution").small().color(theme::MUTED));
            let mut picked_res: Option<(u32, u32)> = None;
            ui.add_enabled_ui(editable && !resolutions.is_empty(), |ui| {
                ComboBox::from_id_salt("choose-res")
                    .selected_text(format!(
                        "{} × {}{}",
                        width,
                        height,
                        if width == native_width && height == native_height && native_width > 0 {
                            " (native)"
                        } else {
                            ""
                        }
                    ))
                    .width(res_w)
                    .show_ui(ui, |ui| {
                        for mode in &resolutions {
                            let selected = mode.width == width && mode.height == height;
                            let label = format!(
                                "{} × {}{}",
                                mode.width,
                                mode.height,
                                if mode.width == native_width && mode.height == native_height {
                                    " (native)"
                                } else {
                                    ""
                                }
                            );
                            if ui.selectable_label(selected, label).clicked() && !selected {
                                picked_res = Some((mode.width, mode.height));
                            }
                        }
                    });
            });
            if let Some((picked_width, picked_height)) = picked_res {
                res_picked = Some(
                    rates_for(modes, picked_width, picked_height, monitor)
                        .into_iter()
                        .next()
                        .unwrap_or(DisplayModeInfo {
                            width: picked_width,
                            height: picked_height,
                            hz: hz.max(60),
                            interlaced: false,
                        }),
                );
            }
        });
        res_picked
    };
    let show_hz = |ui: &mut Ui| -> Option<DisplayModeInfo> {
        let mut hz_picked = None;
        ui.vertical(|ui| {
            ui.label(
                RichText::new("Refresh rate · FPS limit")
                    .small()
                    .color(theme::MUTED),
            );
            let mut picked_hz: Option<(u32, bool)> = None;
            ui.add_enabled_ui(editable && !rates.is_empty(), |ui| {
                ComboBox::from_id_salt("choose-hz")
                    .selected_text(if hz > 0 {
                        format!("{hz} Hz")
                    } else {
                        "—".into()
                    })
                    .width(hz_w)
                    .show_ui(ui, |ui| {
                        for mode in &rates {
                            let current = rates
                                .iter()
                                .find(|m| m.hz == hz)
                                .map(|m| (m.hz, m.interlaced))
                                .unwrap_or((hz, false));
                            let selected = mode.hz == current.0 && mode.interlaced == current.1;
                            let label = if mode.interlaced {
                                format!("{} Hz interlaced", mode.hz)
                            } else {
                                format!("{} Hz", mode.hz)
                            };
                            if ui.selectable_label(selected, label).clicked() && !selected {
                                picked_hz = Some((mode.hz, mode.interlaced));
                            }
                        }
                    });
            });
            if let Some((picked_hz, interlaced)) = picked_hz {
                hz_picked = Some(DisplayModeInfo {
                    width,
                    height,
                    hz: picked_hz,
                    interlaced,
                });
            }
        });
        hz_picked
    };
    if stack {
        if let Some(m) = show_res(ui) {
            picked = Some(m);
        }
        if let Some(m) = show_hz(ui) {
            picked = Some(m);
        }
    } else {
        ui.horizontal(|ui| {
            if let Some(m) = show_res(ui) {
                picked = Some(m);
            }
            if let Some(m) = show_hz(ui) {
                picked = Some(m);
            }
        });
    }
    picked
}

/// Result of interacting with the host layout preview.
enum LayoutAction {
    None,
    Capture(String),
    Arrange(Vec<DisplayPosition>),
}

/// Pointer-tracked rearrange gesture (Windows Settings style).
#[derive(Debug, Clone)]
pub(super) struct LayoutDrag {
    pub path: String,
    pub live_x: i32,
    pub live_y: i32,
    pub start_x: i32,
    pub start_y: i32,
    /// Pointer offset from the panel origin, in desktop pixels.
    pub grab_dx: f32,
    pub grab_dy: f32,
    /// The view when the drag started. Refitting it to the moving panel would
    /// slide the desktop under a still pointer, which moves the panel again.
    view: LayoutView,
}

/// How desktop pixels map onto the layout canvas.
#[derive(Debug, Clone, Copy, PartialEq)]
struct LayoutView {
    /// Where desktop (0, 0) sits, from the canvas's top-left corner.
    origin: Vec2,
    scale: f32,
}

impl LayoutView {
    /// Fits `bounds` in the middle of a canvas of `size`, `pad` from its edges.
    fn fit(size: Vec2, bounds: Bounds, pad: f32) -> Option<Self> {
        let inner = size - Vec2::splat(pad * 2.0);
        let scale = (inner.x / bounds.width()).min(inner.y / bounds.height());
        if scale <= 0.0 {
            return None;
        }
        let middle = (bounds.min + bounds.max) / 2.0;
        Some(Self {
            origin: size / 2.0 - middle * scale,
            scale,
        })
    }

    fn to_screen(self, canvas: Rect, x: f32, y: f32) -> egui::Pos2 {
        canvas.min + self.origin + vec2(x, y) * self.scale
    }

    fn to_desktop(self, canvas: Rect, at: egui::Pos2) -> Vec2 {
        (at - canvas.min - self.origin) / self.scale
    }
}

/// One panel in the Choose Monitor layout: a screen the host reported.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LayoutMonitor {
    /// Stable topology path when the host reported one (needed to rearrange).
    path: Option<String>,
    /// Host capture name when this panel maps to a probed screen.
    capture_name: Option<String>,
    label: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    primary: bool,
    layout_number: u32,
}

impl LayoutMonitor {
    /// A card for this panel, on a host whose topology isn't known.
    fn as_topology(&self) -> TopologyMonitor {
        TopologyMonitor {
            path: self.path.clone().unwrap_or_else(|| self.label.clone()),
            capture_name: self.capture_name.clone().unwrap_or_default(),
            label: self.label.clone(),
            connection: String::new(),
            number: self.layout_number,
            active: true,
            primary: self.primary,
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
            hz: 0,
            native_width: self.width,
            native_height: self.height,
            modes: Vec::new(),
        }
    }

    fn description(&self) -> String {
        let primary = if self.primary { ", primary" } else { "" };
        format!("{} {}×{}{primary}", self.label, self.width, self.height)
    }
}

/// The panels to draw: the host's active displays.
///
/// The topology says where displays are, when there is one. Before it
/// arrives, and on hosts without one, the probed list of screens does.
fn compose_monitors(displays: &HostDisplays, topology: &DisplayState) -> Vec<LayoutMonitor> {
    let active: Vec<&TopologyMonitor> = topology
        .monitors
        .iter()
        .filter(|m| m.active && !m.path.is_empty() && m.width > 0 && m.height > 0)
        .collect();
    let mut monitors = Vec::new();
    if active.is_empty() {
        for (i, screen) in displays.screens.iter().enumerate() {
            let known = match_topology_monitor(topology, screen);
            monitors.push(LayoutMonitor {
                path: known
                    .map(|m| m.path.clone())
                    .filter(|path| !path.is_empty()),
                capture_name: Some(screen.name.clone()),
                label: crate::displays::friendly_name(screen),
                x: screen.x,
                y: screen.y,
                width: screen.width,
                height: screen.height,
                primary: screen.primary,
                layout_number: known.map_or((i as u32).saturating_add(1), |m| m.number),
            });
        }
    }
    let mut unused: Vec<_> = displays.screens.iter().collect();
    for monitor in active {
        // Match an unused probed screen by name, then by place and size.
        let same_place = |screen: &crate::proto::HostDisplay| {
            (monitor.x, monitor.y, monitor.width, monitor.height)
                == (screen.x, screen.y, screen.width, screen.height)
        };
        let screen = unused
            .iter()
            .position(|screen| names_match(&monitor.capture_name, &screen.name))
            .or_else(|| unused.iter().position(|screen| same_place(screen)))
            .map(|at| unused.remove(at));
        let (capture_name, label) = match screen {
            Some(screen) => (
                Some(screen.name.clone()),
                crate::displays::friendly_name(screen),
            ),
            None => (
                (!monitor.capture_name.is_empty()).then(|| monitor.capture_name.clone()),
                if monitor.label.is_empty() {
                    format!("Display {}", monitor.number)
                } else {
                    monitor.label.clone()
                },
            ),
        };
        monitors.push(LayoutMonitor {
            path: Some(monitor.path.clone()),
            capture_name,
            label,
            x: monitor.x,
            y: monitor.y,
            width: monitor.width,
            height: monitor.height,
            primary: monitor.primary,
            layout_number: monitor.number,
        });
    }
    monitors
}

fn names_match(a: &str, b: &str) -> bool {
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

fn match_topology_monitor<'a>(
    topology: &'a DisplayState,
    screen: &crate::proto::HostDisplay,
) -> Option<&'a TopologyMonitor> {
    topology
        .monitors
        .iter()
        .find(|m| names_match(&m.capture_name, &screen.name) || names_match(&m.path, &screen.name))
        .or_else(|| {
            topology.monitors.iter().find(|m| {
                m.active
                    && m.x == screen.x
                    && m.y == screen.y
                    && m.width == screen.width
                    && m.height == screen.height
            })
        })
}

struct LayoutInteract<'a> {
    monitors: &'a [LayoutMonitor],
    originals: &'a [LayoutMonitor],
    selected: Option<&'a str>,
    all: bool,
    identify: bool,
    arrange_enabled: bool,
    drag: &'a mut Option<LayoutDrag>,
}

/// Every screen's position once `drag` is dropped where it is now.
fn dropped_positions(originals: &[LayoutMonitor], drag: &LayoutDrag) -> Vec<DisplayPosition> {
    let panels: Vec<_> = originals
        .iter()
        .filter_map(|m| {
            let path = m.path.clone()?;
            let (x, y) = if path.eq_ignore_ascii_case(&drag.path) {
                (drag.live_x, drag.live_y)
            } else {
                (m.x, m.y)
            };
            Some((path, x, y, m.width as i32, m.height as i32, m.primary))
        })
        .collect();
    display_topology::snap_moved_monitor(&panels, &drag.path, drag.live_x, drag.live_y)
}

/// The rectangle `drag` would snap to, in the coordinates `originals` use.
/// `None` when nothing else is there to snap to.
fn landing(originals: &[LayoutMonitor], drag: &LayoutDrag) -> Option<(i32, i32, u32, u32)> {
    let positions = dropped_positions(originals, drag);
    let place = |path: &str| {
        positions
            .iter()
            .find(|p| p.path.eq_ignore_ascii_case(path))
            .map(|p| (p.x, p.y))
    };
    let moved = |m: &&LayoutMonitor| {
        m.path
            .as_deref()
            .is_some_and(|path| path.eq_ignore_ascii_case(&drag.path))
    };
    let panel = originals.iter().find(moved)?;
    // Dropping puts the primary screen at the origin; a screen that stayed put
    // tells how far that shifts everything.
    let still = originals.iter().find(|m| m.path.is_some() && !moved(m))?;
    let (still_x, still_y) = place(still.path.as_deref()?)?;
    let (x, y) = place(&drag.path)?;
    Some((
        x + still.x - still_x,
        y + still.y - still_y,
        panel.width,
        panel.height,
    ))
}

/// Draws the host layout; click selects capture, drag rearranges when enabled.
fn interactive_layout(ui: &mut Ui, rect: Rect, interact: LayoutInteract<'_>) -> LayoutAction {
    let LayoutInteract {
        monitors,
        originals,
        selected,
        all,
        identify,
        arrange_enabled,
        drag,
    } = interact;
    let painter = ui.painter_at(rect);
    painter.rect(
        rect,
        10,
        theme::PANEL,
        Stroke::new(1.0, theme::LINE),
        StrokeKind::Inside,
    );
    let mut y = rect.top() + 10.0;
    while y < rect.bottom() - 6.0 {
        let mut x = rect.left() + 10.0;
        while x < rect.right() - 6.0 {
            painter.circle_filled(pos2(x, y), 0.85, theme::LINE_STRONG);
            x += 14.0;
        }
        y += 14.0;
    }

    let view = if let Some(active) = drag.as_ref() {
        active.view
    } else {
        // Room around the desktop to drag a screen past its edges.
        let pad = if arrange_enabled { 28.0 } else { 10.0 };
        let Some(view) =
            union_bounds(monitors).and_then(|bounds| LayoutView::fit(rect.size(), bounds, pad))
        else {
            return LayoutAction::None;
        };
        view
    };

    let pointer = ui
        .input(|i| i.pointer.interact_pos())
        .map(|at| rect.clamp(at));
    if drag.is_some() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        *drag = None;
        ui.ctx().request_repaint();
        return LayoutAction::None;
    }
    let pointer_down = ui.input(|i| i.pointer.any_down());
    let mut action = LayoutAction::None;

    // Finish / update an in-flight drag from the global pointer so a moving
    // hit-rect cannot lose the grab (Windows Settings behavior).
    if let Some(active) = drag.as_mut() {
        if pointer_down {
            if let Some(pos) = pointer {
                let at = view.to_desktop(rect, pos);
                // Free-drag while held; snap to an adjoining edge only on drop.
                active.live_x = (at.x - active.grab_dx).round() as i32;
                active.live_y = (at.y - active.grab_dy).round() as i32;
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            }
        } else {
            let finished = drag.take().expect("drag was Some");
            let traveled = (finished.live_x - finished.start_x).abs() > 8
                || (finished.live_y - finished.start_y).abs() > 8;
            if traveled {
                let positions = dropped_positions(originals, &finished);
                if !positions.is_empty() {
                    action = LayoutAction::Arrange(positions);
                }
            } else if let Some(monitor) = originals.iter().find(|m| {
                m.path
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(&finished.path))
            }) && let Some(name) = monitor.capture_name.clone()
            {
                action = LayoutAction::Capture(name);
            }
        }
    }

    // Where the screen will land, since it snaps to a neighbor on release.
    if let Some(active) = drag.as_ref()
        && let Some((x, y, width, height)) = landing(originals, active)
    {
        let at = Rect::from_min_size(
            view.to_screen(rect, x as f32, y as f32),
            vec2(width as f32, height as f32) * view.scale,
        );
        painter.rect_filled(
            at,
            CornerRadius::same(3),
            theme::ACCENT.gamma_multiply(0.12),
        );
        painter.rect_stroke(
            at,
            CornerRadius::same(3),
            Stroke::new(1.0, theme::ACCENT.gamma_multiply(0.7)),
            StrokeKind::Inside,
        );
    }

    for (i, monitor) in monitors.iter().enumerate() {
        let at = Rect::from_min_size(
            view.to_screen(rect, monitor.x as f32, monitor.y as f32),
            vec2(monitor.width as f32, monitor.height as f32) * view.scale,
        );
        let selectable = monitor.capture_name.is_some();
        let can_drag = arrange_enabled && monitor.path.is_some();
        let dragging_this = drag.as_ref().is_some_and(|d| {
            monitor
                .path
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(&d.path))
        });
        let sense = if can_drag {
            Sense::click_and_drag()
        } else if selectable {
            Sense::click()
        } else {
            Sense::hover()
        };
        let hover_text = if can_drag && selectable {
            "Drag to rearrange · click to capture when you Connect"
        } else if can_drag {
            "Drag to rearrange this display on the host"
        } else if selectable {
            "Capture this screen when you Connect"
        } else {
            "This screen is not in the host's capture list yet"
        };
        let response = ui
            .interact(
                at,
                ui.scope_id().with((
                    "choose-monitor-screen",
                    i,
                    monitor.path.as_deref().unwrap_or(monitor.label.as_str()),
                )),
                sense,
            )
            .on_hover_cursor(if dragging_this {
                egui::CursorIcon::Grabbing
            } else if can_drag {
                egui::CursorIcon::Grab
            } else if selectable {
                egui::CursorIcon::PointingHand
            } else {
                egui::CursorIcon::Default
            })
            .on_hover_text(format!("{}\n{hover_text}", monitor.description()));
        let is_selected = all
            || monitor
                .capture_name
                .as_deref()
                .is_some_and(|name| selected == Some(name));
        let at = at.shrink(2.0);
        if !at.is_positive() {
            continue;
        }
        let fill = if is_selected || identify {
            theme::SELECTED_FILL
        } else if response.hovered() || dragging_this {
            theme::HOVER
        } else {
            theme::RAISED
        };
        let edge = if is_selected || identify || dragging_this || response.has_focus() {
            Stroke::new(2.0, theme::ACCENT)
        } else {
            Stroke::new(1.5, theme::CONTROL_BORDER)
        };
        painter.rect(at, 6, fill, edge, StrokeKind::Inside);
        let label = painter.with_clip_rect(at.intersect(painter.clip_rect()));
        let show_primary =
            monitor.primary && at.height() >= 58.0 && at.width() >= 64.0 && !identify;
        let show_res = !identify
            && !dragging_this
            && monitor.width > 0
            && monitor.height > 0
            && at.width() >= 82.0
            && at.height() >= if show_primary { 74.0 } else { 58.0 };
        let show_coords = dragging_this && at.width() >= 72.0 && at.height() >= 54.0;
        let font_size = (at.height() * 0.40)
            .min(at.width() * 0.50)
            .clamp(10.0, if identify { 42.0 } else { 26.0 });
        let num_y_offset = if show_primary && show_res {
            -14.0
        } else if show_primary || show_res || show_coords {
            -9.0
        } else {
            0.0
        };
        label.text(
            at.center() + vec2(0.0, num_y_offset),
            egui::Align2::CENTER_CENTER,
            monitor.layout_number.to_string(),
            theme::semibold(font_size),
            theme::TEXT,
        );
        if show_coords {
            label.text(
                at.center() + vec2(0.0, 14.0),
                egui::Align2::CENTER_CENTER,
                format!("{}, {}", monitor.x, monitor.y),
                theme::mono(10.5),
                theme::ACCENT,
            );
        } else {
            if show_primary {
                label.text(
                    at.center() + vec2(0.0, if show_res { 6.0 } else { 14.0 }),
                    egui::Align2::CENTER_CENTER,
                    "Primary",
                    theme::regular(11.0),
                    theme::MUTED,
                );
            }
            if show_res {
                label.text(
                    at.center() + vec2(0.0, if show_primary { 20.0 } else { 14.0 }),
                    egui::Align2::CENTER_CENTER,
                    format!("{}×{}", monitor.width, monitor.height),
                    theme::mono(10.5),
                    theme::FAINT,
                );
            }
        }
        if is_selected && at.width() >= 62.0 && at.height() >= 40.0 {
            widgets::paint_icon(
                &label,
                Rect::from_center_size(at.right_top() + vec2(-14.0, 14.0), Vec2::splat(16.0)),
                Icon::Check,
                theme::ACCENT,
            );
        }

        if can_drag
            && drag.is_none()
            && let Some(path) = monitor.path.as_deref()
            && response.drag_started()
        {
            let (start_x, start_y) = originals
                .iter()
                .find(|m| {
                    m.path
                        .as_deref()
                        .is_some_and(|p| p.eq_ignore_ascii_case(path))
                })
                .map(|m| (m.x, m.y))
                .unwrap_or((monitor.x, monitor.y));
            let (grab_dx, grab_dy) = pointer
                .map(|pos| {
                    let at = view.to_desktop(rect, pos);
                    (at.x - start_x as f32, at.y - start_y as f32)
                })
                .unwrap_or((monitor.width as f32 / 2.0, monitor.height as f32 / 2.0));
            *drag = Some(LayoutDrag {
                path: path.to_owned(),
                live_x: start_x,
                live_y: start_y,
                start_x,
                start_y,
                grab_dx,
                grab_dy,
                view,
            });
            ui.ctx().request_repaint();
        } else if selectable
            && response.clicked()
            && drag.is_none()
            && let Some(name) = monitor.capture_name.clone()
        {
            // Pure click (no drag travel) still selects capture, including when
            // rearrange is enabled — same split as Windows Settings select vs move.
            action = LayoutAction::Capture(name);
        }
    }
    action
}

#[derive(Clone, Copy)]
struct Bounds {
    min: Vec2,
    max: Vec2,
}

impl Bounds {
    fn width(self) -> f32 {
        (self.max.x - self.min.x).max(1.0)
    }

    fn height(self) -> f32 {
        (self.max.y - self.min.y).max(1.0)
    }
}

fn union_bounds(monitors: &[LayoutMonitor]) -> Option<Bounds> {
    let mut iter = monitors.iter();
    let first = iter.next()?;
    let mut min = vec2(first.x as f32, first.y as f32);
    let mut max = vec2(
        first.x as f32 + first.width as f32,
        first.y as f32 + first.height as f32,
    );
    for monitor in iter {
        min.x = min.x.min(monitor.x as f32);
        min.y = min.y.min(monitor.y as f32);
        max.x = max.x.max(monitor.x as f32 + monitor.width as f32);
        max.y = max.y.max(monitor.y as f32 + monitor.height as f32);
    }
    Some(Bounds { min, max })
}

fn paint_centered(
    painter: &egui::Painter,
    well: Rect,
    text: &str,
    footer: Option<&str>,
    color: Color32,
) {
    let width = (well.width() - 32.0).max(40.0);
    let font = theme::regular(13.0);
    let footer_galley =
        footer.map(|footer| painter.layout(footer.to_owned(), font.clone(), color, width));
    let gap = if footer_galley.is_some() { 6.0 } else { 0.0 };
    let footer_h = footer_galley.as_ref().map_or(0.0, |galley| galley.size().y);
    let galley = painter.layout(text.to_owned(), font, color, width);
    let block = galley.size().y + gap + footer_h;
    let top = well.center().y - block / 2.0;
    let text_pos = pos2(well.center().x - galley.size().x.min(width) / 2.0, top);
    painter.galley(text_pos, galley, color);
    if let Some(footer) = footer_galley {
        let pos = pos2(
            well.center().x - footer.size().x / 2.0,
            top + block - footer_h,
        );
        painter.galley(pos, footer, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::HostDisplay;

    fn host(name: &str, index: u32, x: i32, primary: bool) -> HostDisplay {
        HostDisplay {
            index,
            name: name.into(),
            x,
            y: 0,
            width: 1920,
            height: 1080,
            primary,
        }
    }

    fn empty_topology() -> DisplayState {
        DisplayState::default()
    }

    fn layout_panel(
        path: Option<&str>,
        capture: Option<&str>,
        label: &str,
        x: i32,
    ) -> LayoutMonitor {
        LayoutMonitor {
            path: path.map(str::to_owned),
            capture_name: capture.map(str::to_owned),
            label: label.to_owned(),
            x,
            y: 0,
            width: 1920,
            height: 1080,
            primary: x == 0,
            layout_number: 1,
        }
    }

    fn topo(path: &str, capture: &str, label: &str, x: i32, active: bool) -> TopologyMonitor {
        TopologyMonitor {
            path: path.into(),
            capture_name: capture.into(),
            label: label.into(),
            connection: "DP".into(),
            number: 1,
            active,
            primary: x == 0,
            x,
            y: 0,
            width: 1920,
            height: 1080,
            hz: 60,
            native_width: 1920,
            native_height: 1080,
            modes: Vec::new(),
        }
    }

    #[test]
    fn compose_from_topology_keeps_paths_for_rearrange() {
        let displays = HostDisplays {
            whole: false,
            screens: vec![
                host(r"\\.\DISPLAY1", 0, 0, true),
                host(r"\\.\DISPLAY2", 1, 1920, false),
            ],
        };
        let topology = DisplayState {
            supported: true,
            mutable: true,
            monitors: vec![
                TopologyMonitor {
                    path: r"\\?\DISPLAY#1".into(),
                    capture_name: r"\\.\DISPLAY1".into(),
                    label: "Left".into(),
                    connection: "DP".into(),
                    number: 1,
                    active: true,
                    primary: true,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    hz: 144,
                    native_width: 1920,
                    native_height: 1080,
                    modes: Vec::new(),
                },
                TopologyMonitor {
                    path: r"\\?\DISPLAY#2".into(),
                    capture_name: r"\\.\DISPLAY2".into(),
                    label: "Right".into(),
                    connection: "HDMI".into(),
                    number: 2,
                    active: true,
                    primary: false,
                    x: 1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    hz: 60,
                    native_width: 1920,
                    native_height: 1080,
                    modes: Vec::new(),
                },
            ],
            presets: Vec::new(),
            active_preset: String::new(),
            pending: None,
            message: String::new(),
        };
        let monitors = compose_monitors(&displays, &topology);
        assert_eq!(monitors.len(), 2);
        assert!(monitors.iter().all(|m| m.path.is_some()));
        assert_eq!(monitors[0].path.as_deref(), Some(r"\\?\DISPLAY#1"));
        assert_eq!(monitors[1].capture_name.as_deref(), Some(r"\\.\DISPLAY2"));
    }

    #[test]
    fn union_bounds_covers_every_screen() {
        let monitors = [
            LayoutMonitor {
                path: Some(r"\\?\A".into()),
                capture_name: Some("A".into()),
                label: "A".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                primary: true,
                layout_number: 1,
            },
            LayoutMonitor {
                path: Some(r"\\?\B".into()),
                capture_name: Some("B".into()),
                label: "B".into(),
                x: 1920,
                y: -200,
                width: 2560,
                height: 1440,
                primary: false,
                layout_number: 2,
            },
        ];
        let bounds = union_bounds(&monitors).unwrap();
        assert_eq!(bounds.min, vec2(0.0, -200.0));
        assert_eq!(bounds.max, vec2(4480.0, 1240.0));
    }

    #[test]
    fn capability_note_stays_quiet_once_known() {
        assert!(capability_note("windows", true, true, true).is_none());
        assert!(capability_note("linux", true, false, true).is_none());
        assert!(
            capability_note("windows", true, false, false)
                .unwrap()
                .contains("Update")
        );
        assert!(
            capability_note("linux", false, false, false)
                .unwrap()
                .contains("Windows")
        );
    }

    #[test]
    fn compose_from_topology_keeps_gdi_name_when_probe_lists_nothing() {
        let topology = DisplayState {
            supported: true,
            mutable: true,
            monitors: vec![topo(r"\\?\DISPLAY#1", r"\\.\DISPLAY1", "Left", 0, true)],
            ..DisplayState::default()
        };
        let monitors = compose_monitors(&HostDisplays::default(), &topology);
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].capture_name.as_deref(), Some(r"\\.\DISPLAY1"));
    }

    /// One frame of the layout canvas, with `events` from the pointer.
    fn drag_frame(
        ctx: &egui::Context,
        monitors: &[LayoutMonitor],
        drag: &mut Option<LayoutDrag>,
        events: Vec<egui::Event>,
    ) -> LayoutAction {
        let mut action = LayoutAction::None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(CANVAS),
                events,
                ..Default::default()
            },
            |ui| {
                let mut shown = monitors.to_vec();
                if let Some(drag) = drag.as_ref() {
                    for monitor in &mut shown {
                        if monitor.path.as_deref() == Some(drag.path.as_str()) {
                            (monitor.x, monitor.y) = (drag.live_x, drag.live_y);
                        }
                    }
                }
                action = interactive_layout(
                    ui,
                    CANVAS,
                    LayoutInteract {
                        monitors: &shown,
                        originals: monitors,
                        selected: None,
                        all: false,
                        identify: false,
                        arrange_enabled: true,
                        drag,
                    },
                );
            },
        );
        output.textures_delta.clear();
        action
    }

    const WELL: Rect = Rect {
        min: pos2(0.0, 0.0),
        max: pos2(900.0, 700.0),
    };

    const CANVAS: Rect = Rect {
        min: pos2(0.0, 0.0),
        max: pos2(900.0, 220.0),
    };

    fn two_screens() -> Vec<LayoutMonitor> {
        vec![
            layout_panel(Some("DP-1"), Some("DP-1"), "DP-1", 0),
            layout_panel(Some("DP-2"), Some("DP-2"), "DP-2", 1920),
        ]
    }

    #[test]
    fn a_held_drag_follows_the_pointer_and_stays_put() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let monitors = two_screens();
        let mut drag = None;
        let view = LayoutView::fit(CANVAS.size(), union_bounds(&monitors).unwrap(), 28.0).unwrap();
        let grab = view.to_screen(CANVAS, 1920.0 + 960.0, 540.0);
        let down = grab + vec2(0.0, 60.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        };
        drag_frame(
            &ctx,
            &monitors,
            &mut drag,
            vec![egui::Event::PointerMoved(grab)],
        );
        drag_frame(&ctx, &monitors, &mut drag, vec![button(grab, true)]);
        drag_frame(
            &ctx,
            &monitors,
            &mut drag,
            vec![egui::Event::PointerMoved(grab + vec2(0.0, 20.0))],
        );
        drag_frame(
            &ctx,
            &monitors,
            &mut drag,
            vec![egui::Event::PointerMoved(down)],
        );
        let first = drag.clone().expect("dragging");
        for _ in 0..30 {
            drag_frame(&ctx, &monitors, &mut drag, Vec::new());
        }
        let held = drag.clone().expect("still dragging");
        assert_eq!(
            (held.live_x, held.live_y),
            (first.live_x, first.live_y),
            "a still pointer must not move the screen"
        );
        assert_eq!(held.view, first.view);

        let action = drag_frame(&ctx, &monitors, &mut drag, vec![button(down, false)]);
        let LayoutAction::Arrange(positions) = action else {
            panic!("dropping a moved screen should rearrange");
        };
        let moved = positions.iter().find(|p| p.path == "DP-2").unwrap();
        assert_eq!(moved.x, 1920, "a vertical drag stays in its column");
        assert!(moved.y > 0);
    }

    #[test]
    fn escape_cancels_a_drag() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let monitors = two_screens();
        let view = LayoutView::fit(CANVAS.size(), union_bounds(&monitors).unwrap(), 28.0).unwrap();
        let mut drag = Some(LayoutDrag {
            path: "DP-2".into(),
            live_x: 1920,
            live_y: 400,
            start_x: 1920,
            start_y: 0,
            grab_dx: 0.0,
            grab_dy: 0.0,
            view,
        });
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        };
        let action = drag_frame(&ctx, &monitors, &mut drag, vec![escape]);
        assert!(drag.is_none());
        assert!(matches!(action, LayoutAction::None));
    }

    #[test]
    fn landing_matches_the_drop_when_the_primary_moves() {
        // The primary goes to the right of its neighbor, and the drop then
        // renumbers the desktop around it. The outline stays where it was shown.
        let monitors = two_screens();
        let view = LayoutView::fit(CANVAS.size(), union_bounds(&monitors).unwrap(), 28.0).unwrap();
        let drag = LayoutDrag {
            path: "DP-1".into(),
            live_x: 3900,
            live_y: 0,
            start_x: 0,
            start_y: 0,
            grab_dx: 0.0,
            grab_dy: 0.0,
            view,
        };
        assert_eq!(landing(&monitors, &drag), Some((3840, 0, 1920, 1080)));
        assert_eq!(landing(&monitors[..1], &drag), None);
    }

    #[test]
    fn countdown_runs_here_and_polls_rarely() {
        let secs = std::time::Duration::from_secs;
        assert_eq!(seconds_left(15, secs(0)), 15);
        assert_eq!(seconds_left(15, secs(6)), 9);
        assert_eq!(seconds_left(15, secs(40)), 0);
        assert_eq!(countdown_poll_after(9), secs(5));
        assert_eq!(countdown_poll_after(0), secs(1));
    }

    #[test]
    fn layout_changes_ignore_order_and_screens_that_are_off() {
        let state = |monitors: Vec<TopologyMonitor>| DisplayState {
            monitors,
            ..empty_topology()
        };
        let a = topo("A", "A", "A", 0, true);
        let b = topo("B", "B", "B", 1920, true);
        let off = topo("C", "C", "C", 0, false);
        let before = state(vec![a.clone(), b.clone()]);
        assert!(!layout_changed(
            &before,
            &state(vec![b.clone(), a.clone(), off])
        ));
        assert!(layout_changed(&before, &state(vec![a.clone()])));
        let mut moved = b;
        moved.x = -1920;
        assert!(layout_changed(&before, &state(vec![a, moved])));
    }

    #[test]
    fn choosing_capture_and_expanding_mode_leave_the_host_layout_unchanged() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.display_topology_for = "room-pc".into();
        let mut second = topo("right", "DP-2", "Side screen", 1920, true);
        second.number = 2;
        app.display_topology = Some(DisplayState {
            supported: true,
            mutable: true,
            monitors: vec![topo("left", "DP-1", "Main screen", 0, true), second],
            ..Default::default()
        });
        let frame = |app: &mut Gui, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(WELL),
                    events,
                    ..Default::default()
                },
                |ui| {
                    app.choose_monitor_well(
                        ui,
                        WELL,
                        "room-pc",
                        &HostDisplays {
                            whole: true,
                            screens: vec![],
                        },
                        "windows",
                        true,
                        PlaybackContext {
                            available: true,
                            can_connect: true,
                            busy: false,
                            local: false,
                            unavailable: "offline",
                            status: None,
                        },
                    );
                },
            );
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(t) => {
                        Some((t.galley.job.text.clone(), t.pos + t.galley.size() * 0.5))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let click = |app: &mut Gui, label: &str| {
            let texts = frame(app, vec![]);
            let pos = texts
                .iter()
                .find(|(s, _)| s == label)
                .unwrap_or_else(|| panic!("{label} missing in {texts:?}"))
                .1;
            for pressed in [true, false] {
                frame(
                    app,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: Default::default(),
                        },
                    ],
                );
            }
        };
        frame(&mut app, vec![]);
        click(&mut app, "2");
        assert_eq!(app.monitor_for("room-pc").as_deref(), Some("DP-2"));
        let texts = frame(&mut app, vec![]);
        assert!(texts.iter().any(|(s, _)| s == "Primary"));
        assert!(texts.iter().any(|(s, _)| s == "Display 2"));
        assert!(!texts.iter().any(|(s, _)| s == "Resolution"));
        click(&mut app, "Main screen");
        assert_eq!(app.monitor_for("room-pc").as_deref(), Some("DP-1"));
        click(&mut app, "1920 × 1080 · 60 Hz");
        assert!(
            frame(&mut app, vec![])
                .iter()
                .any(|(s, _)| s == "Resolution")
        );
        assert!(!app.topology_command_running());
        app.display_topology.as_mut().unwrap().mutable = false;
        let texts = frame(&mut app, vec![]);
        assert!(texts.iter().any(|(s, _)| s.contains("Read-only")));
        assert!(
            !texts
                .iter()
                .any(|(s, _)| s == "Resolution" || s == "On" || s == "Save current layout")
        );
        click(&mut app, "All displays");
        assert_eq!(app.monitor_for("room-pc"), None);
    }

    fn painted(app: &mut Gui, ctx: &egui::Context) -> Vec<String> {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(WELL),
                ..Default::default()
            },
            |ui| {
                app.choose_monitor_well(
                    ui,
                    WELL,
                    "room-pc",
                    &HostDisplays::default(),
                    "windows",
                    true,
                    PlaybackContext {
                        available: true,
                        can_connect: true,
                        busy: false,
                        local: false,
                        unavailable: "offline",
                        status: None,
                    },
                );
            },
        );
        output.textures_delta.clear();
        output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn choose_monitor_live_playback_can_pause_and_resume() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.display_topology_for = "room-pc".into();
        app.display_topology = Some(DisplayState {
            supported: true,
            mutable: true,
            monitors: vec![topo("left", "DP-1", "Main screen", 0, true)],
            ..Default::default()
        });
        let frame = |app: &mut Gui, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(WELL),
                    events,
                    ..Default::default()
                },
                |ui| {
                    app.choose_monitor_well(
                        ui,
                        WELL,
                        "room-pc",
                        &HostDisplays::default(),
                        "windows",
                        true,
                        PlaybackContext {
                            available: true,
                            can_connect: true,
                            busy: false,
                            local: false,
                            unavailable: "offline",
                            status: None,
                        },
                    );
                },
            );
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(t) => {
                        Some((t.galley.job.text.clone(), t.pos + t.galley.size() * 0.5))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let click = |app: &mut Gui, label: &str| {
            let texts = frame(app, vec![]);
            let pos = texts
                .iter()
                .find(|(s, _)| s == label)
                .unwrap_or_else(|| panic!("{label} missing in {texts:?}"))
                .1;
            for pressed in [true, false] {
                frame(
                    app,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: Default::default(),
                        },
                    ],
                );
            }
        };
        let initial = frame(&mut app, vec![]);
        assert!(initial.iter().any(|(s, _)| s == "Live playback"));
        assert!(initial.iter().any(|(s, _)| s.contains("1 fps")));
        assert!(!app.preview_paused);

        click(&mut app, "Pause");
        assert!(app.preview_paused);
        let paused = frame(&mut app, vec![]);
        assert!(paused.iter().any(|(s, _)| s == "1 fps playback paused"));
        assert!(paused.iter().any(|(s, _)| s == "Resume"));

        click(&mut app, "Resume");
        assert!(!app.preview_paused);
    }

    #[test]
    fn standby_and_multi_monitor_show_all_on_only_and_active_preset() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.display_topology_for = "room-pc".into();
        let mut second = topo("right", "DP-2", "Side screen", 1920, false);
        second.number = 2;
        app.display_topology = Some(DisplayState {
            supported: true,
            mutable: true,
            monitors: vec![topo("left", "DP-1", "Main screen", 0, true), second],
            presets: vec![crate::display_topology::TopologyPreset {
                name: "Desk".into(),
                paths: vec!["left".into()],
            }],
            active_preset: "Desk".into(),
            ..Default::default()
        });
        let texts = painted(&mut app, &ctx);
        assert!(
            texts.iter().any(|s| s == "All on"),
            "standby monitor should offer All on; got {texts:?}"
        );
        assert!(
            texts.iter().any(|s| s == "Only"),
            "standby monitor should offer Only quick-switch; got {texts:?}"
        );
        assert!(
            texts.iter().any(|s| s == "Presets · Desk"),
            "active preset name should appear on Presets button; got {texts:?}"
        );
    }

    #[test]
    fn a_failed_read_leaves_refresh_usable() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.display_topology_for = "room-pc".into();
        app.display_topology_error = Some("connection lost: timed out".into());
        assert!(
            !app.topology_busy("room-pc", true),
            "Refresh must be usable"
        );
        let texts = painted(&mut app, &ctx);
        assert!(
            texts.iter().any(|text| text.contains("timed out")),
            "the reason should show; got {texts:?}"
        );

        app.display_topology_error = None;
        assert!(app.topology_busy("room-pc", true), "still reading");
    }

    #[test]
    fn a_countdown_poll_never_counts_as_a_command() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        app.display_topology_job =
            super::super::task::BgTask::spawn(app.rt.handle(), &ctx, async move {
                let _ = rx.await;
                anyhow::bail!("never")
            });
        assert!(app.topology_command_running());
        app.display_topology_polling = true;
        assert!(
            !app.topology_command_running(),
            "Keep and Undo stay clickable"
        );
    }
}
