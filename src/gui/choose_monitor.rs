//! Choose Monitor well: host display layout, topology controls, and virtual GPU displays.

use eframe::egui::{
    self, Color32, ComboBox, CornerRadius, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
    pos2, vec2,
};

use super::task::PollState;
use super::widgets::{self, Button, Kind};
use super::{Gui, theme};
use crate::display_topology::{
    self, DisplayCommand, DisplayModeInfo, DisplayPosition, DisplayState, TopologyMonitor,
};
use crate::proto::HostDisplays;
use crate::virtual_display::{
    self, VirtualDisplayCommand, VirtualDisplayInfo, VirtualDisplayState,
};

impl Gui {
    /// Paints Choose Monitor into the Screen card well.
    /// `capabilities` is `(virtual_display, choose_monitor)` from the device probe.
    pub(super) fn choose_monitor_well(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        target: &str,
        displays: &HostDisplays,
        os: &str,
        capabilities: (bool, bool),
    ) {
        self.poll_virtual_display(ui.ctx());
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
                "Select a computer to arrange its monitors",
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
        let sticky_h = if sticky.is_some() { 48.0 } else { 0.0 };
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
            sticky_ui.set_clip_rect(sticky_rect);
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
        child.set_clip_rect(scroll_rect);
        child.spacing_mut().item_spacing = vec2(8.0, 8.0);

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
                self.choose_monitor_body(ui, target, displays, os, capabilities);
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
        ui.horizontal(|ui| {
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
            ui.label(RichText::new(&pending.detail).small().color(theme::MUTED));
        }
    }

    fn choose_monitor_body(
        &mut self,
        ui: &mut Ui,
        target: &str,
        displays: &HostDisplays,
        os: &str,
        capabilities: (bool, bool),
    ) {
        let (virtual_capable, topology_capable) = capabilities;
        let local = self.is_local_topology_target(target);
        let can_topology = topology_capable || (local && display_topology::supported());
        if can_topology && self.display_topology_for != target {
            self.refresh_display_topology(ui.ctx(), target.to_owned());
        }
        if virtual_capable && self.virtual_display_for != target {
            self.refresh_virtual_display(ui.ctx(), target.to_owned());
        }

        // Never paint another device's topology/virtual state onto this target.
        let topology = if can_topology
            && self.display_topology_for == target
            && let Some(state) = &self.display_topology
        {
            state.clone()
        } else {
            synthesize_topology(displays, os)
        };
        let virtual_state = if virtual_capable
            && self.virtual_display_for == target
            && let Some(state) = &self.virtual_display
        {
            state.clone()
        } else {
            VirtualDisplayState::default()
        };
        let monitors = compose_monitors(displays, &virtual_state, &topology);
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

        // --- Capture (which screen the next Connect uses) ---
        ui.label(
            RichText::new("Capture")
                .font(theme::semibold(12.0))
                .color(theme::TEXT),
        );
        if monitors.is_empty() {
            ui.label(
                RichText::new(format!("{target} has not reported its monitors yet"))
                    .color(theme::MUTED),
            );
        } else {
            let saved = self.monitor_for(target);
            let capture_note = if editable {
                if let Some(name) = saved.as_deref()
                    && let Some(monitor) = monitors
                        .iter()
                        .find(|m| m.capture_name.as_deref() == Some(name))
                {
                    format!(
                        "Capturing {} — click to switch capture, drag to rearrange.",
                        monitor.short_label()
                    )
                } else if displays.whole {
                    "Capturing all displays — click to choose capture, drag to rearrange.".into()
                } else {
                    "Click a display to capture it, or drag to rearrange on the host.".into()
                }
            } else if let Some(name) = saved.as_deref()
                && let Some(monitor) = monitors
                    .iter()
                    .find(|m| m.capture_name.as_deref() == Some(name))
            {
                format!(
                    "Capturing {} — click another display to switch.",
                    monitor.short_label()
                )
            } else if displays.whole {
                "Capturing all displays — click one to capture only that screen.".into()
            } else {
                "Using the host default — click a display to choose which screen to capture.".into()
            };
            ui.label(RichText::new(capture_note).small().color(theme::TEXT));

            let layout_h = if editable {
                220.0_f32.min(ui.available_height().max(140.0))
            } else {
                168.0_f32.min(ui.available_height().max(96.0))
            };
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
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if displays.whole {
                    let selected = saved.is_none();
                    if ui
                        .selectable_label(selected, "All displays")
                        .on_hover_text("Capture the whole desktop")
                        .clicked()
                    {
                        self.set_monitor_for(target, None);
                    }
                }
                for monitor in &monitors {
                    let selected = monitor
                        .capture_name
                        .as_deref()
                        .is_some_and(|name| saved.as_deref() == Some(name));
                    let enabled = monitor.capture_name.is_some();
                    let mut clicked = false;
                    ui.add_enabled_ui(enabled, |ui| {
                        if ui
                            .selectable_label(selected, monitor.chip_label())
                            .on_hover_text(if enabled {
                                "Capture only this screen when you Connect"
                            } else {
                                unselectable_hover(monitor)
                            })
                            .clicked()
                        {
                            clicked = true;
                        }
                    });
                    if enabled && clicked {
                        self.set_monitor_for(target, monitor.capture_name.clone());
                    }
                }
            });
        }

        // --- Arrange on host (topology apply when mutable) ---
        ui.add_space(8.0);
        ui.label(
            RichText::new("Arrange on host")
                .font(theme::semibold(12.0))
                .color(theme::TEXT),
        );
        if can_topology && topology_ready && !mutable {
            ui.label(
                RichText::new("Arranging displays needs a Windows or Linux host.")
                    .small()
                    .color(theme::AMBER),
            );
        } else if mutable {
            ui.label(
                RichText::new(
                    "Drag monitors above to rearrange like Windows Settings. Resolution and refresh stay the same; Keep/Undo confirms the layout.",
                )
                .small()
                .color(theme::MUTED),
            );
        }

        ui.horizontal(|ui| {
            ui.add_enabled_ui(!topology_busy, |ui| {
                if ui
                    .add(Button::new("Refresh").kind(Kind::Outline).height(28.0))
                    .on_hover_text("Re-read connected displays")
                    .clicked()
                {
                    self.display_topology_command(
                        ui.ctx(),
                        target.to_owned(),
                        DisplayCommand::Refresh,
                    );
                    if virtual_capable && !self.virtual_display_job.is_running() {
                        self.refresh_virtual_display(ui.ctx(), target.to_owned());
                    }
                }
                if ui
                    .add(
                        Button::new("Identify screens")
                            .kind(Kind::Outline)
                            .height(28.0),
                    )
                    .on_hover_text(if mutable {
                        "Flash layout numbers on each active display on the host"
                    } else {
                        "Highlight display numbers in the layout above"
                    })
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
                    .add(
                        Button::new("Open display settings")
                            .kind(Kind::Ghost)
                            .height(28.0),
                    )
                    .on_hover_text("Open the host's OS display settings")
                    .clicked()
                {
                    self.display_topology_command(
                        ui.ctx(),
                        target.to_owned(),
                        DisplayCommand::OpenSettings,
                    );
                }
            });
            if topology_busy {
                ui.add(egui::Spinner::new().size(14.0));
            }
        });

        if !topology.message.is_empty() {
            ui.label(RichText::new(&topology.message).small().color(theme::MUTED));
        }

        let cards = arrange_cards(&monitors, &topology.monitors, &virtual_state);
        let active_count = cards
            .iter()
            .filter(|card| match card {
                ArrangeCard::Physical(monitor) => monitor.active,
                ArrangeCard::Virtual(card) => {
                    card.topology.as_ref().is_some_and(|monitor| monitor.active)
                }
            })
            .count();
        for (i, card) in cards.iter().enumerate() {
            match card {
                ArrangeCard::Physical(monitor) => {
                    self.display_card(ui, target, monitor, i, (editable, mutable), active_count);
                }
                ArrangeCard::Virtual(card) => {
                    self.virtual_card(
                        ui,
                        target,
                        card,
                        &virtual_state,
                        (editable, mutable),
                        active_count,
                    );
                }
            }
        }

        let virtual_busy = self.virtual_display_job.is_running();
        // Adding sets an absolute count, so it needs the host's own count first.
        let virtual_known = self.virtual_display_for == target && self.virtual_display.is_some();
        if virtual_capable {
            ui.horizontal(|ui| {
                ui.add_enabled_ui(
                    !virtual_busy && virtual_known && virtual_state.count < virtual_state.max,
                    |ui| {
                        if ui
                        .add(
                            Button::new("Add virtual display")
                                .kind(Kind::Outline)
                                .height(28.0),
                        )
                        .on_hover_text(format!(
                            "Add one virtual display (at most {} total monitors on this computer)",
                            virtual_display::TOTAL_MAX
                        ))
                        .clicked()
                    {
                        self.virtual_display_command(
                            ui.ctx(),
                            target.to_owned(),
                            VirtualDisplayCommand::SetCount {
                                count: virtual_state
                                    .count
                                    .saturating_add(1)
                                    .min(virtual_state.max),
                            },
                        );
                    }
                    },
                );
                if virtual_busy {
                    ui.add(egui::Spinner::new().size(14.0));
                }
            });
        } else {
            ui.label(
                RichText::new(
                    "This host's Computer Link build does not support virtual displays yet. Update it, or use a Windows/Linux host.",
                )
                .small()
                .color(theme::AMBER),
            );
        }
        if let Some(err) = &self.virtual_display_error {
            ui.label(RichText::new(err).small().color(theme::AMBER));
        }
        // Each card already says why its display is off.
        let explained = virtual_state.placements.iter().any(|p| !p.note.is_empty());
        if virtual_capable && !explained && !virtual_state.message.is_empty() {
            ui.label(
                RichText::new(&virtual_state.message)
                    .small()
                    .color(theme::MUTED),
            );
        }

        ui.add_space(6.0);
        ui.label(
            RichText::new(format!("Presets · {}", topology.presets.len()))
                .font(theme::semibold(12.0))
                .color(theme::TEXT),
        );
        if topology.presets.is_empty() {
            ui.label(
                RichText::new("No saved presets yet. Save the current on/off set.")
                    .small()
                    .color(theme::MUTED),
            );
        } else {
            for preset in &topology.presets {
                let active = topology.active_preset.eq_ignore_ascii_case(&preset.name);
                let label = format!(
                    "{} · {} {}",
                    preset.name,
                    preset.paths.len(),
                    if preset.paths.len() == 1 {
                        "screen"
                    } else {
                        "screens"
                    }
                );
                let mut clicked = false;
                ui.add_enabled_ui(editable, |ui| {
                    if ui.selectable_label(active, label).clicked() {
                        clicked = true;
                    }
                });
                if clicked {
                    self.display_topology_command(
                        ui.ctx(),
                        target.to_owned(),
                        DisplayCommand::Preset {
                            name: preset.name.clone(),
                        },
                    );
                }
            }
        }

        ui.horizontal(|ui| {
            ui.add_enabled_ui(editable && topology.presets.len() >= 2, |ui| {
                if ui
                    .add(Button::new("Next preset").kind(Kind::Outline).height(28.0))
                    .on_hover_text(
                        "Cycle to the next preset that can run (Ctrl+Shift+M on the host)",
                    )
                    .clicked()
                    && let Some(next) = topology.next_preset().map(str::to_owned)
                {
                    self.display_topology_command(
                        ui.ctx(),
                        target.to_owned(),
                        DisplayCommand::Preset { name: next },
                    );
                }
            });
            if self.show_save_preset {
                ui.add(
                    egui::TextEdit::singleline(&mut self.save_preset_draft)
                        .desired_width(140.0)
                        .hint_text("Preset name"),
                );
                let draft = self.save_preset_draft.trim().to_owned();
                let replacing = !draft.is_empty()
                    && topology
                        .presets
                        .iter()
                        .any(|p| p.name.eq_ignore_ascii_case(&draft));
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
                        self.show_save_preset = false;
                        self.display_topology_command(
                            ui.ctx(),
                            target.to_owned(),
                            DisplayCommand::SavePreset {
                                name: draft.clone(),
                                replace: replacing,
                            },
                        );
                    }
                });
                if ui
                    .add(Button::new("Cancel").kind(Kind::Ghost).height(28.0))
                    .clicked()
                {
                    self.show_save_preset = false;
                }
            } else {
                ui.add_enabled_ui(editable, |ui| {
                    if ui
                        .add(
                            Button::new("Save current layout")
                                .kind(Kind::Outline)
                                .height(28.0),
                        )
                        .on_hover_text("Save which screens are on as a named preset")
                        .clicked()
                    {
                        self.save_preset_draft.clear();
                        self.show_save_preset = true;
                    }
                });
            }
        });
    }

    fn display_card(
        &mut self,
        ui: &mut Ui,
        target: &str,
        monitor: &TopologyMonitor,
        index: usize,
        access: (bool, bool),
        active_count: usize,
    ) {
        let (editable, mutable) = access;
        egui::Frame::new()
            .fill(theme::PANEL)
            .stroke(Stroke::new(1.0, theme::LINE))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let number = if monitor.number > 0 {
                        monitor.number
                    } else {
                        (index as u32).saturating_add(1)
                    };
                    ui.label(
                        RichText::new(format!("{number}"))
                            .font(theme::semibold(16.0))
                            .color(theme::ACCENT),
                    );
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(&monitor.label)
                                .font(theme::semibold(12.5))
                                .color(theme::TEXT),
                        );
                        let mut meta = String::new();
                        if !monitor.connection.is_empty() {
                            meta.push_str(&monitor.connection);
                        }
                        if monitor.primary {
                            if !meta.is_empty() {
                                meta.push_str(" · ");
                            }
                            meta.push_str("Primary");
                        }
                        if !meta.is_empty() {
                            ui.label(RichText::new(meta).small().color(theme::MUTED));
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let last_on = monitor.active && active_count <= 1;
                        let mut on = monitor.active;
                        let switch_label = if on { "On" } else { "Off" };
                        let locked_reason = if !mutable {
                            "Arranging displays needs a Windows or Linux host"
                        } else if last_on {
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
                                            .filter(|m| {
                                                if m.path == monitor.path { on } else { m.active }
                                            })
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
                    });
                });

                if !monitor.active {
                    ui.label(
                        RichText::new(if mutable {
                            "Standby · enable this screen to change its settings."
                        } else {
                            "Standby"
                        })
                        .small()
                        .color(theme::MUTED),
                    );
                    if monitor.native_width > 0 {
                        ui.label(
                            RichText::new(format!(
                                "Native {} × {}",
                                monitor.native_width, monitor.native_height
                            ))
                            .small()
                            .color(theme::MUTED),
                        );
                    }
                    return;
                }

                // Read-only hosts: one mode line instead of disabled empty combos.
                if !mutable {
                    let mode = if monitor.width > 0 {
                        format!(
                            "{} × {}{}",
                            monitor.width,
                            monitor.height,
                            if monitor.hz > 0 {
                                format!(" · {} Hz", monitor.hz)
                            } else {
                                String::new()
                            }
                        )
                    } else {
                        "Mode unavailable".into()
                    };
                    ui.label(RichText::new(mode).small().color(theme::MUTED));
                    return;
                }

                if let Some(mode) = paint_mode_combos(
                    ui,
                    (target, monitor.path.as_str()),
                    ModeFields {
                        width: monitor.width,
                        height: monitor.height,
                        hz: monitor.hz,
                        native_width: monitor.native_width,
                        native_height: monitor.native_height,
                    },
                    &monitor.modes,
                    editable,
                ) {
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
            });
    }

    fn virtual_card(
        &mut self,
        ui: &mut Ui,
        target: &str,
        card: &VirtualCard,
        state: &VirtualDisplayState,
        access: (bool, bool),
        active_count: usize,
    ) {
        let VirtualCard {
            info,
            topology,
            note,
            can_remove,
        } = card;
        let (topology, index, can_remove) = (topology.as_ref(), info.index, *can_remove);
        let (editable, mutable) = access;
        let busy = self.virtual_display_job.is_running();
        let (width, height, hz) =
            if let Some(monitor) = topology.filter(|monitor| monitor.active && monitor.width > 0) {
                (
                    monitor.width,
                    monitor.height,
                    if monitor.hz > 0 { monitor.hz } else { info.hz },
                )
            } else {
                (info.width, info.height, info.hz)
            };
        let native_width = topology
            .map(|monitor| monitor.native_width)
            .unwrap_or(info.width);
        let native_height = topology
            .map(|monitor| monitor.native_height)
            .unwrap_or(info.height);
        let modes = virtual_modes_for(width, height, hz, topology);
        egui::Frame::new()
            .fill(theme::PANEL)
            .stroke(Stroke::new(1.0, theme::LINE))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let number = topology
                        .map(|monitor| monitor.number)
                        .filter(|number| *number > 0)
                        .map_or_else(|| "–".to_owned(), |number| number.to_string());
                    ui.label(
                        RichText::new(number)
                            .font(theme::semibold(16.0))
                            .color(theme::ACCENT),
                    );
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(virtual_label(index))
                                .font(theme::semibold(12.5))
                                .color(theme::TEXT),
                        );
                        let mut meta = String::from("Virtual");
                        if let Some(monitor) = topology {
                            if !monitor.connection.is_empty() {
                                meta.push_str(" · ");
                                meta.push_str(&monitor.connection);
                            }
                            if monitor.primary {
                                meta.push_str(" · Primary");
                            }
                        } else {
                            meta.push_str(" · Off");
                        }
                        ui.label(RichText::new(meta).small().color(theme::MUTED));
                    });
                    if let Some(monitor) = topology {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let last_on = monitor.active && active_count <= 1;
                            let mut on = monitor.active;
                            let switch_label = if on { "On" } else { "Off" };
                            let locked_reason = if !mutable {
                                "Arranging displays needs a Windows or Linux host"
                            } else if last_on {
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
                                                .filter(|m| {
                                                    if m.path == monitor.path {
                                                        on
                                                    } else {
                                                        m.active
                                                    }
                                                })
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
                        });
                    }
                });

                if topology.is_none() {
                    ui.label(RichText::new(note).small().color(theme::AMBER));
                } else if topology.is_some_and(|monitor| !monitor.active) {
                    ui.label(
                        RichText::new(if mutable {
                            "Standby · enable this screen to change its settings."
                        } else {
                            "Standby"
                        })
                        .small()
                        .color(theme::MUTED),
                    );
                    if native_width > 0 {
                        ui.label(
                            RichText::new(format!("Native {native_width} × {native_height}"))
                                .small()
                                .color(theme::MUTED),
                        );
                    }
                    self.virtual_remove_button(ui, target, can_remove, busy, state);
                    return;
                }

                if let Some(mode) = paint_mode_combos(
                    ui,
                    ("virtual", target, index),
                    ModeFields {
                        width,
                        height,
                        hz,
                        native_width,
                        native_height,
                    },
                    &modes,
                    !busy,
                ) {
                    self.virtual_display_command(
                        ui.ctx(),
                        target.to_owned(),
                        VirtualDisplayCommand::SetMode {
                            index,
                            width: mode.width,
                            height: mode.height,
                            hz: mode.hz,
                        },
                    );
                }
                self.virtual_remove_button(ui, target, can_remove, busy, state);
            });
    }

    fn virtual_remove_button(
        &mut self,
        ui: &mut Ui,
        target: &str,
        can_remove: bool,
        busy: bool,
        state: &VirtualDisplayState,
    ) {
        if !can_remove {
            return;
        }
        ui.add_enabled_ui(!busy && state.count > 0, |ui| {
            if ui
                .add(Button::new("Remove").kind(Kind::Outline).height(28.0))
                .on_hover_text("Remove this virtual display")
                .clicked()
            {
                self.virtual_display_command(
                    ui.ctx(),
                    target.to_owned(),
                    VirtualDisplayCommand::SetCount {
                        count: state.count.saturating_sub(1),
                    },
                );
            }
        });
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
            ctx.request_repaint_after(COUNTDOWN_REPAINT);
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

    fn poll_virtual_display(&mut self, ctx: &egui::Context) {
        match self.virtual_display_job.poll_state() {
            PollState::Ready(Ok(state)) => {
                let refresh_displays = self.virtual_display_needs_probe;
                self.virtual_display_needs_probe = false;
                self.virtual_display = Some(state);
                self.virtual_display_error = None;
                if refresh_displays {
                    self.local_displays = None;
                    self.refresh(ctx.clone(), true);
                    // The layout is drawn from the topology, so a new display
                    // would stay "waiting" and a new mode would look ignored.
                    if self.display_topology_for == self.virtual_display_for
                        && !self.topology_command_running()
                    {
                        let target = self.display_topology_for.clone();
                        self.refresh_display_topology(ctx, target);
                    }
                }
                ctx.request_repaint();
            }
            PollState::Ready(Err(e)) => self.virtual_display_failed(ctx, format!("{e:#}")),
            PollState::Closed => self.virtual_display_failed(
                ctx,
                "The virtual display request stopped before it finished. Refresh to try again."
                    .into(),
            ),
            PollState::Pending => {}
        }
    }

    fn virtual_display_failed(&mut self, ctx: &egui::Context, error: String) {
        self.virtual_display_needs_probe = false;
        self.virtual_display_error = Some(error);
        ctx.request_repaint();
    }

    fn refresh_virtual_display(&mut self, ctx: &egui::Context, target: String) {
        self.virtual_display_command(ctx, target, VirtualDisplayCommand::Status);
    }

    fn virtual_display_command(
        &mut self,
        ctx: &egui::Context,
        target: String,
        command: VirtualDisplayCommand,
    ) {
        if self.virtual_display_for != target {
            self.virtual_display = None;
        }
        self.virtual_display_for = target.clone();
        self.virtual_display_error = None;
        self.virtual_display_needs_probe = !matches!(command, VirtualDisplayCommand::Status);
        let port = self.remote_port;
        let me = {
            let tailnet = self.tailnet.lock().unwrap();
            tailnet
                .me
                .as_ref()
                .map(|node| node.short_name().to_ascii_lowercase())
        };
        let local = me.as_deref() == Some(target.to_ascii_lowercase().as_str())
            || target.eq_ignore_ascii_case(super::THIS_COMPUTER)
            || target.is_empty();
        self.virtual_display_job = super::task::BgTask::spawn(self.rt.handle(), ctx, async move {
            if local {
                return tokio::task::spawn_blocking(move || virtual_display::execute(command))
                    .await?;
            }
            virtual_display::request(Some(&target), port, command).await
        });
    }
}

/// How often the countdown label is redrawn.
const COUNTDOWN_REPAINT: std::time::Duration = std::time::Duration::from_millis(250);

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

/// Modes every virtual display can be asked for.
const VIRTUAL_DRIVER_MODES: &[(u32, u32, u32)] = &[
    (1920, 1080, 60),
    (1920, 1080, 120),
    (1920, 1080, 144),
    (2560, 1440, 60),
    (2560, 1440, 120),
    (2560, 1440, 144),
    (3840, 2160, 60),
    (1600, 900, 60),
    (1024, 768, 60),
];

fn virtual_modes_for(
    current_width: u32,
    current_height: u32,
    current_hz: u32,
    topology: Option<&TopologyMonitor>,
) -> Vec<DisplayModeInfo> {
    // What the host lists can be only the modes it has used so far.
    let mut modes: Vec<DisplayModeInfo> = topology
        .map(|monitor| monitor.modes.clone())
        .unwrap_or_default();
    for (width, height, hz) in VIRTUAL_DRIVER_MODES {
        let mode = DisplayModeInfo {
            width: *width,
            height: *height,
            hz: *hz,
            interlaced: false,
        };
        if !modes.contains(&mode) {
            modes.push(mode);
        }
    }
    if current_width > 0
        && current_height > 0
        && !modes.iter().any(|mode| {
            mode.width == current_width
                && mode.height == current_height
                && mode.hz == current_hz
                && !mode.interlaced
        })
    {
        modes.push(DisplayModeInfo {
            width: current_width,
            height: current_height,
            hz: current_hz,
            interlaced: false,
        });
    }
    modes.sort_by_key(|mode| std::cmp::Reverse((mode.width, mode.height, mode.hz)));
    modes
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

struct ModeFields {
    width: u32,
    height: u32,
    hz: u32,
    native_width: u32,
    native_height: u32,
}

fn paint_mode_combos<H: std::hash::Hash + Copy + std::fmt::Debug>(
    ui: &mut Ui,
    id_salt: H,
    fields: ModeFields,
    modes: &[DisplayModeInfo],
    editable: bool,
) -> Option<DisplayModeInfo> {
    let ModeFields {
        width,
        height,
        hz,
        native_width,
        native_height,
    } = fields;
    let probe = TopologyMonitor {
        path: String::new(),
        capture_name: String::new(),
        label: String::new(),
        connection: String::new(),
        number: 0,
        active: true,
        primary: false,
        x: 0,
        y: 0,
        width,
        height,
        hz,
        native_width,
        native_height,
        modes: Vec::new(),
    };
    let resolutions = unique_resolutions(modes, &probe);
    let rates = rates_for(modes, width, height, &probe);
    let mut picked = None;
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(RichText::new("Resolution").small().color(theme::MUTED));
            let mut picked_res: Option<(u32, u32)> = None;
            ui.add_enabled_ui(editable && !resolutions.is_empty(), |ui| {
                ComboBox::from_id_salt(("choose-res", id_salt))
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
                    .width(150.0)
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
                picked = Some(
                    rates_for(modes, picked_width, picked_height, &probe)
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
        ui.vertical(|ui| {
            ui.label(
                RichText::new("Refresh rate · FPS limit")
                    .small()
                    .color(theme::MUTED),
            );
            let mut picked_hz: Option<(u32, bool)> = None;
            ui.add_enabled_ui(editable && !rates.is_empty(), |ui| {
                ComboBox::from_id_salt(("choose-hz", id_salt))
                    .selected_text(if hz > 0 {
                        format!("{hz} Hz")
                    } else {
                        "—".into()
                    })
                    .width(110.0)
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
                picked = Some(DisplayModeInfo {
                    width,
                    height,
                    hz: picked_hz,
                    interlaced,
                });
            }
        });
    });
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

/// One panel in the Choose Monitor layout: a host-reported screen and/or a virtual display.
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
    /// Which of the host's virtual displays this is, when it is one.
    virtual_index: Option<u8>,
    layout_number: u32,
}

impl LayoutMonitor {
    /// A card for this panel, on a host whose topology isn't known.
    fn as_topology(&self) -> TopologyMonitor {
        TopologyMonitor {
            path: self.path.clone().unwrap_or_else(|| self.label.clone()),
            capture_name: self.capture_name.clone().unwrap_or_default(),
            label: self.short_label(),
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

    fn short_label(&self) -> String {
        match self.virtual_index {
            Some(index) => virtual_label(index),
            None => self.label.clone(),
        }
    }

    fn chip_label(&self) -> String {
        let primary = if self.primary { ", primary" } else { "" };
        let kind = if self.virtual_index.is_some() {
            " · virtual"
        } else {
            ""
        };
        format!(
            "{} {}×{}{kind}{primary}",
            self.short_label(),
            self.width,
            self.height
        )
    }

    fn layout_caption(&self, identify: bool) -> String {
        if identify && self.layout_number > 0 {
            return format!("{}", self.layout_number);
        }
        if let Some(index) = self.virtual_index {
            let name = virtual_label(index);
            if self.capture_name.is_some() {
                format!("{name}\n{}", self.label)
            } else {
                format!("{name}\noff")
            }
        } else if self.primary {
            format!("{} · primary", self.label)
        } else {
            self.label.clone()
        }
    }
}

/// One Arrange on host card.
enum ArrangeCard {
    Physical(TopologyMonitor),
    Virtual(VirtualCard),
}

struct VirtualCard {
    info: VirtualDisplayInfo,
    /// The display in the host's topology. `None` when it isn't there yet.
    topology: Option<TopologyMonitor>,
    /// Why it isn't there.
    note: String,
    /// Only the last one can be removed (`SetCount` drops the tail).
    can_remove: bool,
}

fn virtual_label(index: u8) -> String {
    format!("Virtual {}", index.saturating_add(1))
}

/// The host's monitors, with its virtual displays in their places, and then
/// the virtual displays that aren't on it.
fn arrange_cards(
    layout: &[LayoutMonitor],
    topology: &[TopologyMonitor],
    state: &VirtualDisplayState,
) -> Vec<ArrangeCard> {
    let wanted = virtual_displays(state);
    let last = wanted.len().saturating_sub(1);
    let mut shown = vec![false; wanted.len()];
    let card = |at: usize, topology: Option<TopologyMonitor>| {
        let info: &VirtualDisplayInfo = &wanted[at];
        let note = state
            .placement(info.index)
            .map(|placement| placement.note.clone())
            .filter(|note| !note.is_empty())
            .unwrap_or_else(|| WAITING.into());
        ArrangeCard::Virtual(VirtualCard {
            info: info.clone(),
            topology,
            note,
            can_remove: at == last,
        })
    };
    let mut cards = Vec::new();
    if topology.is_empty() {
        cards.extend(
            layout
                .iter()
                .filter(|panel| panel.virtual_index.is_none())
                .map(|panel| ArrangeCard::Physical(panel.as_topology())),
        );
    }
    for monitor in topology {
        let at = virtual_index(state, &[&monitor.path, &monitor.capture_name])
            .and_then(|index| wanted.iter().position(|info| info.index == index));
        match at {
            Some(at) if !shown[at] => {
                shown[at] = true;
                cards.push(card(at, Some(monitor.clone())));
            }
            _ => cards.push(ArrangeCard::Physical(monitor.clone())),
        }
    }
    cards.extend(
        (0..wanted.len())
            .filter(|at| !shown[*at])
            .map(|at| card(at, None)),
    );
    cards
}

const WAITING: &str = "Waiting for the host to report this virtual display.";

/// The virtual display that a screen or topology path with one of these names
/// is.
fn virtual_index(state: &VirtualDisplayState, names: &[&str]) -> Option<u8> {
    names
        .iter()
        .find_map(|name| state.at(name))
        .map(|placement| placement.index)
}

/// The panels to draw: the host's active displays, then the virtual displays
/// it has not managed to turn on.
///
/// The topology says where displays are, when there is one. Before it
/// arrives, and on hosts without one, the probed list of screens does.
fn compose_monitors(
    displays: &HostDisplays,
    state: &VirtualDisplayState,
    topology: &DisplayState,
) -> Vec<LayoutMonitor> {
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
                virtual_index: virtual_index(state, &[&screen.name]),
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
        let name = capture_name.clone().unwrap_or_default();
        monitors.push(LayoutMonitor {
            path: Some(monitor.path.clone()),
            capture_name,
            label,
            x: monitor.x,
            y: monitor.y,
            width: monitor.width,
            height: monitor.height,
            primary: monitor.primary,
            virtual_index: virtual_index(state, &[&monitor.path, &name]),
            layout_number: monitor.number,
        });
    }
    append_pending_virtuals(&mut monitors, state);
    monitors
}

fn append_pending_virtuals(monitors: &mut Vec<LayoutMonitor>, state: &VirtualDisplayState) {
    let mut next_x = monitors
        .iter()
        .map(|m| m.x + m.width as i32 + 80)
        .max()
        .unwrap_or(0);
    // Follows the real screens, so Identify never shows one number twice.
    let mut layout_number = monitors.iter().map(|m| m.layout_number).max().unwrap_or(0);
    for info in virtual_displays(state) {
        let drawn = monitors.iter().any(|m| m.virtual_index == Some(info.index));
        // One that was switched off by hand is like any monitor that is off.
        let off = state
            .placement(info.index)
            .is_some_and(|p| !p.path.is_empty() && p.screen.is_empty());
        if drawn || off {
            continue;
        }
        layout_number = layout_number.saturating_add(1);
        let (width, height) = (info.width.max(1), info.height.max(1));
        monitors.push(LayoutMonitor {
            path: None,
            capture_name: None,
            label: virtual_label(info.index),
            x: next_x,
            y: 0,
            width,
            height,
            primary: false,
            virtual_index: Some(info.index),
            layout_number,
        });
        next_x += width as i32 + 80;
    }
}

fn unselectable_hover(monitor: &LayoutMonitor) -> &'static str {
    if monitor.virtual_index.is_some() {
        "The host has not turned this virtual display on"
    } else {
        "This screen is not in the host's capture list yet"
    }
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

fn virtual_displays(virtual_state: &VirtualDisplayState) -> Vec<VirtualDisplayInfo> {
    if !virtual_state.displays.is_empty() {
        return virtual_state.displays.clone();
    }
    (0..virtual_state.count)
        .map(|index| VirtualDisplayInfo {
            index,
            width: 1920,
            height: 1080,
            hz: 60,
        })
        .collect()
}

struct LayoutInteract<'a> {
    monitors: &'a [LayoutMonitor],
    originals: &'a [LayoutMonitor],
    selected: Option<&'a str>,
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
        identify,
        arrange_enabled,
        drag,
    } = interact;
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, CornerRadius::same(4), theme::PANEL);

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
            if monitor.virtual_index.is_some() {
                "Capture this virtual display when you Connect"
            } else {
                "Capture this screen when you Connect"
            }
        } else {
            unselectable_hover(monitor)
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
            .on_hover_text(hover_text);
        let is_selected = monitor
            .capture_name
            .as_deref()
            .is_some_and(|name| selected == Some(name));
        let fill = if identify {
            theme::ACCENT.gamma_multiply(0.35)
        } else if is_selected {
            theme::ACCENT.gamma_multiply(0.25)
        } else if monitor.virtual_index.is_some() {
            theme::ACCENT.gamma_multiply(0.12)
        } else if response.hovered() || dragging_this {
            theme::PANEL
        } else {
            theme::BG
        };
        painter.rect_filled(at, CornerRadius::same(3), fill);
        let stroke_color = if identify || is_selected || monitor.primary || dragging_this {
            theme::ACCENT
        } else if monitor.virtual_index.is_some() {
            theme::ACCENT.gamma_multiply(0.7)
        } else {
            theme::LINE
        };
        painter.rect_stroke(
            at,
            CornerRadius::same(3),
            Stroke::new(
                if is_selected || identify || dragging_this {
                    2.0
                } else {
                    1.5
                },
                stroke_color,
            ),
            StrokeKind::Inside,
        );
        if monitor.virtual_index.is_some() && !is_selected && !identify {
            painter.rect_stroke(
                at.shrink(3.0),
                CornerRadius::same(2),
                Stroke::new(1.0, theme::ACCENT.gamma_multiply(0.45)),
                StrokeKind::Inside,
            );
        }
        let font = if identify {
            theme::semibold(22.0)
        } else {
            theme::regular(11.0)
        };
        let galley = painter.layout(
            monitor.layout_caption(identify),
            font,
            theme::TEXT,
            (at.width() - 8.0).max(20.0),
        );
        let text_pos = pos2(
            at.center().x - galley.size().x / 2.0,
            at.center().y - galley.size().y / 2.0,
        );
        painter.galley(text_pos, galley, theme::TEXT);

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
        virtual_index: Option<u8>,
    ) -> LayoutMonitor {
        LayoutMonitor {
            path: path.map(str::to_owned),
            capture_name: capture.map(str::to_owned),
            label: label.to_owned(),
            x,
            y: 0,
            width: 1920,
            height: 1080,
            primary: virtual_index.is_none() && x == 0,
            virtual_index,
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
    fn virtual_modes_use_driver_table_until_the_os_reports_some() {
        let modes = virtual_modes_for(1920, 1080, 60, None);
        assert!(
            modes
                .iter()
                .any(|m| m.width == 2560 && m.height == 1440 && m.hz == 144)
        );
        assert!(
            modes
                .iter()
                .any(|m| m.width == 1024 && m.height == 768 && m.hz == 60)
        );
    }

    #[test]
    fn virtual_modes_keep_a_custom_current_mode() {
        let modes = virtual_modes_for(1280, 720, 75, None);
        assert!(
            modes
                .iter()
                .any(|m| m.width == 1280 && m.height == 720 && m.hz == 75)
        );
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
        let monitors = compose_monitors(&displays, &VirtualDisplayState::default(), &topology);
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
                virtual_index: None,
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
                virtual_index: None,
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
    fn layout_chip_label_uses_friendly_windows_names() {
        let monitor = LayoutMonitor {
            path: Some(r"\\?\DISPLAY3".into()),
            capture_name: Some(r"\\.\DISPLAY3".into()),
            label: "Display 3".into(),
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            primary: true,
            virtual_index: None,
            layout_number: 3,
        };
        assert_eq!(monitor.chip_label(), "Display 3 2560×1440, primary");
    }

    /// Virtual displays at these `(screen, path, note)`s.
    fn virtuals(placed: &[(&str, &str, &str)]) -> VirtualDisplayState {
        let count = placed.len() as u8;
        VirtualDisplayState {
            supported: true,
            installed: true,
            count,
            displays: (0..count)
                .map(|index| VirtualDisplayInfo {
                    index,
                    width: 1920,
                    height: 1080,
                    hz: 60,
                })
                .collect(),
            placements: placed
                .iter()
                .zip(0..)
                .map(
                    |((screen, path, note), index)| crate::virtual_display::VirtualPlacement {
                        index,
                        screen: (*screen).into(),
                        path: (*path).into(),
                        note: (*note).into(),
                    },
                )
                .collect(),
            ..VirtualDisplayState::default()
        }
    }

    fn screens(names: &[&str]) -> HostDisplays {
        HostDisplays {
            whole: false,
            screens: names
                .iter()
                .zip(0..)
                .map(|(name, i)| host(name, i, i as i32 * 1920, i == 0))
                .collect(),
        }
    }

    #[test]
    fn the_host_says_which_screen_is_virtual() {
        // The virtual one is neither last nor on an output with a telling name.
        let monitors = compose_monitors(
            &screens(&["DP-0", "HDMI-0"]),
            &virtuals(&[("DP-0", "DP-0", "")]),
            &empty_topology(),
        );
        assert_eq!(monitors.len(), 2, "no second panel for it");
        assert_eq!(monitors[0].virtual_index, Some(0));
        assert_eq!(monitors[0].capture_name.as_deref(), Some("DP-0"));
        assert!(monitors[0].chip_label().contains("virtual"));
        assert_eq!(monitors[1].virtual_index, None);
    }

    #[test]
    fn a_windows_display_is_known_by_its_path() {
        let topology = DisplayState {
            monitors: vec![
                topo(r"\\?\A", r"\\.\DISPLAY1", "Left", 0, true),
                topo(r"\\?\V", r"\\.\DISPLAY2", "Monitor", 1920, true),
            ],
            ..empty_topology()
        };
        let state = virtuals(&[("", r"\\?\v", "")]);
        let monitors = compose_monitors(&screens(&[r"\\.\DISPLAY1"]), &state, &topology);
        let found: Vec<_> = monitors.iter().map(|m| m.virtual_index).collect();
        assert_eq!(found, [None, Some(0)]);
    }

    #[test]
    fn a_display_the_driver_refused_is_drawn_beside_the_real_ones() {
        let state = virtuals(&[("", "", "refused"), ("", "", "refused")]);
        let monitors = compose_monitors(
            &screens(&["DP-0", "DP-1", "DP-2"]),
            &state,
            &empty_topology(),
        );
        let found: Vec<_> = monitors
            .iter()
            .map(|m| (m.virtual_index, m.layout_number, m.x))
            .collect();
        assert_eq!(
            found,
            [
                (None, 1, 0),
                (None, 2, 1920),
                (None, 3, 3840),
                (Some(0), 4, 5840),
                (Some(1), 5, 7840),
            ]
        );
        assert!(monitors[3].capture_name.is_none());
    }

    #[test]
    fn a_host_that_says_nothing_about_them_gets_no_guesses() {
        let state = VirtualDisplayState {
            count: 1,
            ..VirtualDisplayState::default()
        };
        let monitors = compose_monitors(&screens(&["A", "B"]), &state, &empty_topology());
        let found: Vec<_> = monitors.iter().map(|m| m.virtual_index).collect();
        assert_eq!(found, [None, None, Some(0)]);
    }

    #[test]
    fn a_virtual_display_switched_off_is_not_drawn_but_keeps_its_card() {
        let topology = DisplayState {
            monitors: vec![
                topo("HDMI-0", "HDMI-0", "HDMI-0", 0, true),
                topo("DP-0", "DP-0", "DP-0", 0, false),
            ],
            ..empty_topology()
        };
        let state = virtuals(&[("", "DP-0", "")]);
        let monitors = compose_monitors(&screens(&["HDMI-0"]), &state, &topology);
        assert_eq!(monitors.len(), 1);
        let cards = arrange_cards(&monitors, &topology.monitors, &state);
        assert_eq!(cards.len(), 2);
        assert!(matches!(
            &cards[1],
            ArrangeCard::Virtual(card) if card.topology.as_ref().is_some_and(|m| !m.active)
        ));
    }

    #[test]
    fn cards_follow_the_host_then_list_what_is_missing() {
        let topology = [
            topo("A", "A", "Left", 0, true),
            topo("V", "V", "Virtual", 1920, true),
            topo("OFF", "", "Shelf", 0, false),
        ];
        let state = virtuals(&[("V", "V", ""), ("", "", "The driver said no")]);
        let cards = arrange_cards(&[], &topology, &state);
        let found: Vec<_> = cards
            .iter()
            .map(|card| match card {
                ArrangeCard::Physical(m) => m.path.clone(),
                ArrangeCard::Virtual(card) => format!(
                    "{} {} {}",
                    virtual_label(card.info.index),
                    card.topology
                        .as_ref()
                        .map_or(card.note.as_str(), |m| &m.path),
                    if card.can_remove { "removable" } else { "" }
                ),
            })
            .collect();
        assert_eq!(
            found,
            [
                "A",
                "Virtual 1 V ",
                "OFF",
                "Virtual 2 The driver said no removable"
            ]
        );
    }

    #[test]
    fn cards_come_from_the_panels_until_the_topology_arrives() {
        let state = virtuals(&[("", "", "")]);
        let monitors = compose_monitors(&screens(&["A"]), &state, &empty_topology());
        let cards = arrange_cards(&monitors, &[], &state);
        assert_eq!(cards.len(), 2);
        assert!(matches!(&cards[0], ArrangeCard::Physical(m) if m.label == "A"));
        assert!(matches!(&cards[1], ArrangeCard::Virtual(card) if card.note == WAITING));
    }

    #[test]
    fn virtual_modes_add_to_what_the_host_lists() {
        let mut monitor = topo("V", "V", "Virtual", 1920, true);
        monitor.modes = vec![DisplayModeInfo {
            width: 1920,
            height: 1080,
            hz: 240,
            interlaced: false,
        }];
        let modes = virtual_modes_for(1920, 1080, 60, Some(&monitor));
        assert!(modes.iter().any(|m| m.hz == 240));
        assert!(modes.iter().any(|m| m.width == 2560));
        assert_eq!(modes[0].width, 3840, "largest first");
    }

    #[test]
    fn compose_from_topology_keeps_gdi_name_when_probe_lists_nothing() {
        let topology = DisplayState {
            supported: true,
            mutable: true,
            monitors: vec![topo(r"\\?\DISPLAY#1", r"\\.\DISPLAY1", "Left", 0, true)],
            ..DisplayState::default()
        };
        let monitors = compose_monitors(
            &HostDisplays::default(),
            &VirtualDisplayState::default(),
            &topology,
        );
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].capture_name.as_deref(), Some(r"\\.\DISPLAY1"));
        assert_eq!(monitors[0].virtual_index, None);
    }

    /// One frame of the layout canvas, with `events` from the pointer.
    fn drag_frame(
        ctx: &egui::Context,
        monitors: &[LayoutMonitor],
        drag: &mut Option<LayoutDrag>,
        events: Vec<egui::Event>,
    ) -> LayoutAction {
        let mut action = LayoutAction::None;
        let _ = ctx.run_ui(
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
                        identify: false,
                        arrange_enabled: true,
                        drag,
                    },
                );
            },
        );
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
            layout_panel(Some("DP-1"), Some("DP-1"), "DP-1", 0, None),
            layout_panel(Some("DP-2"), Some("DP-2"), "DP-2", 1920, None),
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

    fn painted(app: &mut Gui, ctx: &egui::Context) -> Vec<String> {
        let output = ctx.run_ui(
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
                    (true, true),
                );
            },
        );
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
    fn a_failed_read_leaves_refresh_usable_and_does_not_claim_the_wrong_os() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.display_topology_for = "room-pc".into();
        app.virtual_display_for = "room-pc".into();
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
        assert!(
            !texts
                .iter()
                .any(|text| text.contains("Windows or Linux host")),
            "a timeout says nothing about the OS; got {texts:?}"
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
