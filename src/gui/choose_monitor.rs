//! Choose Monitor well: host display layout, topology controls, and virtual GPU displays.

use eframe::egui::{
    self, Color32, ComboBox, CornerRadius, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
    pos2, vec2,
};

use super::task::PollState;
use super::widgets::{self, Button, Kind};
use super::{Gui, theme};
#[cfg(test)]
use crate::display_topology::TopologyPreset;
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
                    .max_rect(sticky_rect)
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
                .max_rect(scroll_rect)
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
                self.choose_monitor_body(ui, target, displays, os, capabilities);
            });
    }

    fn paint_pending_bar(
        &mut self,
        ui: &mut Ui,
        target: &str,
        pending: &crate::display_topology::PendingChange,
    ) {
        let busy = self.display_topology_job.is_running();
        ui.horizontal(|ui| {
            let title = if pending.delayed {
                format!("Switching preset in {}s", pending.seconds)
            } else {
                format!("Keep this change? {}s", pending.seconds)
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
        self.note_virtual_physical_baseline(target, displays, &virtual_state);
        let baseline = self.virtual_physical_baseline.get(target).copied();
        let monitors = compose_monitors(displays, &virtual_state, &topology, baseline);
        let topology_ready = can_topology && self.display_topology_for == target;
        let mutable = topology.mutable && topology_ready;
        let pending_change = topology_ready && topology.pending.is_some();
        let topology_busy = self.display_topology_job.is_running()
            || (can_topology && self.display_topology_for != target)
            || (can_topology && self.display_topology.is_none());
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

        let cards = arrange_cards(&monitors, &topology.monitors);
        let active_count = cards
            .iter()
            .filter(|card| match card {
                ArrangeCard::Physical(monitor) => monitor.active,
                ArrangeCard::Virtual { topology, .. } => {
                    topology.as_ref().is_none_or(|monitor| monitor.active)
                }
            })
            .count();
        for (i, card) in cards.iter().enumerate() {
            match card {
                ArrangeCard::Physical(monitor) => {
                    self.display_card(ui, target, monitor, i, (editable, mutable), active_count);
                }
                ArrangeCard::Virtual {
                    layout,
                    topology,
                    index,
                    can_remove,
                } => {
                    self.virtual_card(
                        ui,
                        target,
                        &VirtualCardRef {
                            layout,
                            topology: topology.as_ref(),
                            index: *index,
                            can_remove: *can_remove,
                            state: &virtual_state,
                        },
                        (editable, mutable),
                        active_count,
                    );
                }
            }
        }

        let virtual_busy = self.virtual_display_job.is_running();
        if virtual_capable {
            ui.horizontal(|ui| {
                ui.add_enabled_ui(
                    !virtual_busy && virtual_state.count < virtual_state.max,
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
        if virtual_capable && !virtual_state.message.is_empty() {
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
                    && let Some(next) = next_preset(&topology)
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
        card: &VirtualCardRef<'_>,
        access: (bool, bool),
        active_count: usize,
    ) {
        let VirtualCardRef {
            layout,
            topology,
            index,
            can_remove,
            state,
        } = *card;
        let (editable, mutable) = access;
        let busy = self.virtual_display_job.is_running();
        let saved = state.displays.iter().find(|display| display.index == index);
        let (width, height, hz) =
            if let Some(monitor) = topology.filter(|monitor| monitor.active && monitor.width > 0) {
                (
                    monitor.width,
                    monitor.height,
                    if monitor.hz > 0 {
                        monitor.hz
                    } else {
                        saved.map(|display| display.hz).unwrap_or(60)
                    },
                )
            } else {
                (
                    layout.width,
                    layout.height,
                    saved.map(|display| display.hz).unwrap_or(60),
                )
            };
        let native_width = topology
            .map(|monitor| monitor.native_width)
            .unwrap_or(layout.width);
        let native_height = topology
            .map(|monitor| monitor.native_height)
            .unwrap_or(layout.height);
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
                        .or((layout.layout_number > 0).then_some(layout.layout_number))
                        .unwrap_or((index as u32).saturating_add(1));
                    ui.label(
                        RichText::new(format!("{number}"))
                            .font(theme::semibold(16.0))
                            .color(theme::ACCENT),
                    );
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(layout.short_label())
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
                            meta.push_str(" · Waiting for the host");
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
                    ui.label(
                        RichText::new("Waiting for the host to report this virtual display.")
                            .small()
                            .color(theme::MUTED),
                    );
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
                self.display_mode_inflight = None;
                self.display_topology = Some(state);
                self.display_topology_error = None;
                ctx.request_repaint();
            }
            PollState::Ready(Err(e)) => {
                self.display_mode_inflight = None;
                self.display_topology_error = Some(format!("{e:#}"));
                ctx.request_repaint();
            }
            PollState::Pending | PollState::Closed => {}
        }
    }

    /// Keep the Keep/Undo countdown label live while the host timer runs.
    fn poll_pending_countdown(&mut self, ctx: &egui::Context, target: &str) {
        if self.display_topology_job.is_running() {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
            return;
        }
        if self.display_topology_for != target {
            self.display_topology_status_at = None;
            return;
        }
        let pending = self
            .display_topology
            .as_ref()
            .and_then(|state| state.pending.as_ref());
        let Some(pending) = pending else {
            self.display_topology_status_at = None;
            return;
        };
        let _ = pending;
        let now = std::time::Instant::now();
        let due = self
            .display_topology_status_at
            .is_none_or(|at| now.duration_since(at) >= std::time::Duration::from_millis(400));
        if due {
            self.display_topology_status_at = Some(now);
            self.display_topology_command(ctx, target.to_owned(), DisplayCommand::Status);
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(200));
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
            self.display_topology_status_at = None;
            self.identify_until = None;
        }
        self.display_topology_for = target.clone();
        self.display_topology_error = None;
        let port = self.remote_port;
        let local = self.is_local_topology_target(&target);
        self.display_topology_job = super::task::BgTask::spawn(self.rt.handle(), ctx, async move {
            if local {
                return display_topology::execute(command);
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
                    self.refresh(ctx.clone(), true);
                }
                ctx.request_repaint();
            }
            PollState::Ready(Err(e)) => {
                self.virtual_display_needs_probe = false;
                self.virtual_display_error = Some(format!("{e:#}"));
                ctx.request_repaint();
            }
            PollState::Pending | PollState::Closed => {}
        }
    }

    fn refresh_virtual_display(&mut self, ctx: &egui::Context, target: String) {
        self.virtual_display_command(ctx, target, VirtualDisplayCommand::Status);
    }

    /// Remember how many probed screens are physical for this device.
    fn note_virtual_physical_baseline(
        &mut self,
        target: &str,
        displays: &HostDisplays,
        virtual_state: &VirtualDisplayState,
    ) {
        let screens = displays.screens.len();
        if virtual_state.count == 0 {
            self.virtual_physical_baseline
                .insert(target.to_owned(), screens);
            return;
        }
        if self.virtual_physical_baseline.contains_key(target) {
            return;
        }
        // Cold start with virtuals already active: only infer a baseline when
        // the host says those virtuals are actually in the probe.
        if virtuals_likely_in_probe(virtual_state, screens) {
            let base = screens.saturating_sub(virtual_state.count as usize);
            self.virtual_physical_baseline
                .insert(target.to_owned(), base);
        }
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
                return virtual_display::execute(command);
            }
            let (addr, _) = crate::client::resolve(&target, port).await?;
            match crate::peer::call_tailscale(
                addr,
                crate::proto::Request::VirtualDisplay(command),
                std::time::Duration::from_secs(60),
                b"virtual display done",
            )
            .await?
            {
                Some(crate::proto::Reply::VirtualDisplayState(state)) => Ok(state),
                Some(crate::proto::Reply::Refused(reason)) => anyhow::bail!("{reason}"),
                _ => anyhow::bail!(
                    "No virtual-display reply. Update Computer Link on {target} if it is old."
                ),
            }
        });
    }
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

fn next_preset(state: &DisplayState) -> Option<String> {
    if state.presets.len() < 2 {
        return None;
    }
    let connected: std::collections::HashSet<_> = state
        .monitors
        .iter()
        .map(|m| m.path.to_ascii_lowercase())
        .collect();
    let current = state
        .presets
        .iter()
        .position(|p| p.name.eq_ignore_ascii_case(&state.active_preset))
        .unwrap_or(usize::MAX);
    for step in 1..=state.presets.len() {
        let index = current
            .wrapping_add(step)
            .checked_rem(state.presets.len())
            .unwrap_or(0);
        let preset = &state.presets[index];
        if preset
            .paths
            .iter()
            .all(|path| connected.contains(&path.to_ascii_lowercase()))
        {
            return Some(preset.name.clone());
        }
    }
    None
}

/// Modes the Windows virtual-display driver advertises before the OS lists any.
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
    let mut modes: Vec<DisplayModeInfo> =
        if let Some(monitor) = topology.filter(|m| !m.modes.is_empty()) {
            monitor.modes.clone()
        } else {
            VIRTUAL_DRIVER_MODES
                .iter()
                .map(|(width, height, hz)| DisplayModeInfo {
                    width: *width,
                    height: *height,
                    hz: *hz,
                    interlaced: false,
                })
                .collect()
        };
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

#[derive(Clone, Copy)]
struct VirtualCardRef<'a> {
    layout: &'a LayoutMonitor,
    topology: Option<&'a TopologyMonitor>,
    index: u8,
    can_remove: bool,
    state: &'a VirtualDisplayState,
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
    is_virtual: bool,
    /// Ordinal among virtual displays (`1..=count`), when virtual.
    virtual_number: Option<u8>,
    layout_number: u32,
}

impl LayoutMonitor {
    fn short_label(&self) -> String {
        if self.is_virtual
            && let Some(n) = self.virtual_number
        {
            return format!("Virtual {n}");
        }
        self.label.clone()
    }

    fn chip_label(&self) -> String {
        let primary = if self.primary { ", primary" } else { "" };
        let kind = if self.is_virtual { " · virtual" } else { "" };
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
        if self.is_virtual {
            let n = self.virtual_number.unwrap_or(1);
            if self.capture_name.is_some() {
                format!("Virtual {n}\n{}", self.label)
            } else {
                format!("Virtual {n}\npending")
            }
        } else if self.primary {
            format!("{} · primary", self.label)
        } else {
            self.label.clone()
        }
    }
}

/// Whether virtual-display status indicates the host probe already lists them.
fn virtuals_likely_in_probe(state: &VirtualDisplayState, screen_count: usize) -> bool {
    if !state.installed || state.count == 0 || screen_count <= state.count as usize {
        return false;
    }
    let msg = state.message.to_ascii_lowercase();
    if msg.contains("not installed")
        || msg.contains("has not extended")
        || msg.contains("not showing")
        || msg.contains("not active")
        || msg.contains("requested virtual displays are not active")
    {
        return false;
    }
    msg.contains("desktop is extended")
        || msg.contains("active with")
        || (msg.contains("forced:") && !msg.contains("forced: none"))
}

/// How many trailing probed screens to treat as virtual.
///
/// Without a physical baseline, never relabel: a 3-monitor host with one
/// pending virtual used to hit `screens > virtual_count` and mark the third
/// physical screen as virtual instead of drawing a fourth pending panel.
fn virtual_claim_count(
    screen_count: usize,
    virtual_count: usize,
    physical_baseline: Option<usize>,
) -> usize {
    if virtual_count == 0 || screen_count == 0 {
        return 0;
    }
    let Some(base) = physical_baseline else {
        return 0;
    };
    screen_count.saturating_sub(base).min(virtual_count)
}

/// One Arrange on host card. Virtual rows keep their layout identity so the
/// card can call `SetMode` by index even before the OS reports the display.
enum ArrangeCard {
    Physical(TopologyMonitor),
    Virtual {
        layout: LayoutMonitor,
        topology: Option<TopologyMonitor>,
        /// `VirtualDisplayCommand::SetMode` index (`virtual_number - 1`).
        index: u8,
        /// Only the highest virtual index can be removed (`SetCount` drops the tail).
        can_remove: bool,
    },
}

fn arrange_cards(layout: &[LayoutMonitor], topology: &[TopologyMonitor]) -> Vec<ArrangeCard> {
    let mut cards = Vec::new();
    if topology.is_empty() {
        for panel in layout {
            cards.push(card_from_layout(panel, None));
        }
    } else {
        let mut used = vec![false; layout.len()];
        for monitor in topology {
            if let Some((i, panel)) = layout.iter().enumerate().find(|(i, panel)| {
                !used[*i] && panel.is_virtual && layout_matches_topology(panel, monitor)
            }) {
                used[i] = true;
                cards.push(card_from_layout(panel, Some(monitor.clone())));
            } else {
                cards.push(ArrangeCard::Physical(monitor.clone()));
            }
        }
        for (i, panel) in layout.iter().enumerate() {
            if panel.is_virtual && !used[i] {
                cards.push(card_from_layout(panel, None));
            }
        }
    }
    mark_last_virtual_removable(&mut cards);
    cards
}

fn card_from_layout(panel: &LayoutMonitor, topology: Option<TopologyMonitor>) -> ArrangeCard {
    if panel.is_virtual {
        let index = panel.virtual_number.unwrap_or(1).saturating_sub(1);
        ArrangeCard::Virtual {
            layout: panel.clone(),
            topology,
            index,
            can_remove: false,
        }
    } else if let Some(monitor) = topology {
        ArrangeCard::Physical(monitor)
    } else {
        ArrangeCard::Physical(TopologyMonitor {
            path: panel.path.clone().unwrap_or_else(|| panel.label.clone()),
            capture_name: panel.capture_name.clone().unwrap_or_default(),
            label: panel.short_label(),
            connection: String::new(),
            number: panel.layout_number,
            active: true,
            primary: panel.primary,
            x: panel.x,
            y: panel.y,
            width: panel.width,
            height: panel.height,
            hz: 0,
            native_width: panel.width,
            native_height: panel.height,
            modes: Vec::new(),
        })
    }
}

fn layout_matches_topology(panel: &LayoutMonitor, monitor: &TopologyMonitor) -> bool {
    panel
        .path
        .as_deref()
        .is_some_and(|path| names_match(path, &monitor.path))
        || panel
            .capture_name
            .as_deref()
            .is_some_and(|name| names_match(name, &monitor.capture_name))
        || (monitor.active
            && panel.x == monitor.x
            && panel.y == monitor.y
            && panel.width == monitor.width
            && panel.height == monitor.height)
}

fn mark_last_virtual_removable(cards: &mut [ArrangeCard]) {
    let last = cards
        .iter()
        .rev()
        .position(|card| matches!(card, ArrangeCard::Virtual { .. }));
    let Some(from_end) = last else {
        return;
    };
    let index = cards.len() - 1 - from_end;
    if let ArrangeCard::Virtual { can_remove, .. } = &mut cards[index] {
        *can_remove = true;
    }
}

/// Builds layout panels from probed screens plus active virtual displays.
///
/// When the host CCD topology lists active paths, those panels are the source of
/// truth for positions and rearrange identity (same model as Windows Settings).
fn compose_monitors(
    displays: &HostDisplays,
    virtual_state: &VirtualDisplayState,
    topology: &DisplayState,
    physical_baseline: Option<usize>,
) -> Vec<LayoutMonitor> {
    let modes = virtual_modes(virtual_state);
    let virtual_count = modes.len();
    let screens = &displays.screens;
    let named = parse_virtual_outputs(&virtual_state.message);

    let topology_active: Vec<&TopologyMonitor> = topology
        .monitors
        .iter()
        .filter(|m| m.active && !m.path.is_empty() && m.width > 0 && m.height > 0)
        .collect();
    if !topology_active.is_empty() {
        return compose_from_topology(
            displays,
            &topology_active,
            &modes,
            physical_baseline,
            named.as_deref(),
        );
    }

    let claimable = if named.is_some() {
        0
    } else {
        virtual_claim_count(screens.len(), virtual_count, physical_baseline)
    };
    let split = screens.len().saturating_sub(claimable);

    let mut monitors = Vec::with_capacity(screens.len() + virtual_count);
    let mut matched = Vec::new();
    for (i, screen) in screens.iter().enumerate() {
        let (is_virtual, virtual_number) = virtual_identity(
            named.as_deref(),
            &[screen.name.as_str()],
            i >= split && claimable > 0,
            &mut matched,
        );
        let topology_match = match_topology_monitor(topology, screen);
        let number = topology_match
            .map(|m| m.number)
            .unwrap_or((i as u32).saturating_add(1));
        let path = topology_match
            .map(|m| m.path.clone())
            .filter(|p| !p.is_empty());
        monitors.push(LayoutMonitor {
            path,
            capture_name: Some(screen.name.clone()),
            label: crate::displays::friendly_name(screen),
            x: screen.x,
            y: screen.y,
            width: screen.width,
            height: screen.height,
            primary: screen.primary,
            is_virtual,
            virtual_number,
            layout_number: number,
        });
    }

    append_pending_virtuals(&mut monitors, &modes, &matched);
    monitors
}

fn compose_from_topology(
    displays: &HostDisplays,
    topology_active: &[&TopologyMonitor],
    modes: &[VirtualDisplayInfo],
    physical_baseline: Option<usize>,
    named: Option<&[VirtualOutput]>,
) -> Vec<LayoutMonitor> {
    let screens = &displays.screens;
    let claimable = if named.is_some() {
        0
    } else {
        virtual_claim_count(screens.len(), modes.len(), physical_baseline)
    };
    let split = screens.len().saturating_sub(claimable);
    let mut used_screens = vec![false; screens.len()];
    let mut monitors = Vec::with_capacity(topology_active.len() + modes.len());
    let mut matched = Vec::new();

    for topo in topology_active {
        // Match unused probe screens by GDI name, then by desktop geometry.
        let screen_i = screens.iter().enumerate().position(|(i, screen)| {
            if used_screens[i] {
                return false;
            }
            names_match(&topo.capture_name, &screen.name)
                || (topo.x == screen.x
                    && topo.y == screen.y
                    && topo.width == screen.width
                    && topo.height == screen.height)
        });
        let (capture_name, label, is_virtual, virtual_number) = if let Some(i) = screen_i {
            used_screens[i] = true;
            let (is_virtual, virtual_number) = virtual_identity(
                named,
                &[
                    screens[i].name.as_str(),
                    topo.capture_name.as_str(),
                    topo.path.as_str(),
                ],
                i >= split && claimable > 0,
                &mut matched,
            );
            (
                Some(screens[i].name.clone()),
                crate::displays::friendly_name(&screens[i]),
                is_virtual,
                virtual_number,
            )
        } else {
            let label = if topo.label.is_empty() {
                format!("Display {}", topo.number)
            } else {
                topo.label.clone()
            };
            let capture_name = (!topo.capture_name.is_empty()).then(|| topo.capture_name.clone());
            let (is_virtual, virtual_number) = virtual_identity(
                named,
                &[topo.capture_name.as_str(), topo.path.as_str()],
                false,
                &mut matched,
            );
            (capture_name, label, is_virtual, virtual_number)
        };
        // CCD geometry is the rearrange source of truth (Windows Settings model).
        monitors.push(LayoutMonitor {
            path: Some(topo.path.clone()),
            capture_name,
            label,
            x: topo.x,
            y: topo.y,
            width: topo.width,
            height: topo.height,
            primary: topo.primary,
            is_virtual,
            virtual_number,
            layout_number: topo.number,
        });
    }

    append_pending_virtuals(&mut monitors, modes, &matched);
    monitors
}

/// One connector from a Linux `virtual-outputs:` status line.
struct VirtualOutput {
    index: u8,
    name: String,
    /// Kept so a `connected` token is distinct from `pending` in the status line.
    #[allow(dead_code)]
    connected: bool,
}

/// `None` when the host did not send the line (older hosts keep trailing-index
/// matching). `Some` empty means the host has no forced connectors.
fn parse_virtual_outputs(message: &str) -> Option<Vec<VirtualOutput>> {
    let mut rest = None;
    for line in message.lines() {
        let lower = line.to_ascii_lowercase();
        let Some(pos) = lower.find("virtual-outputs:") else {
            continue;
        };
        rest = Some(
            line[pos + "virtual-outputs:".len()..]
                .trim()
                .trim_end_matches('.')
                .to_string(),
        );
    }
    let rest = rest?;
    if rest.is_empty() || rest.eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    let mut outputs = Vec::new();
    for part in rest.split(',') {
        let part = part.trim().trim_end_matches('.');
        if part.is_empty() {
            continue;
        }
        let (index, rest) = part.split_once('=')?;
        let (name, state) = rest.split_once(':')?;
        let index = index.trim().parse().ok()?;
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        outputs.push(VirtualOutput {
            index,
            name: name.to_string(),
            connected: state.trim().eq_ignore_ascii_case("connected"),
        });
    }
    Some(outputs)
}

fn virtual_for_names(outputs: &[VirtualOutput], names: &[&str]) -> Option<u8> {
    outputs
        .iter()
        .find(|output| names.iter().any(|name| names_match(name, &output.name)))
        .map(|output| output.index)
}

fn remember(matched: &mut Vec<u8>, index: u8) {
    if !matched.contains(&index) {
        matched.push(index);
    }
}

/// Named connectors win. Otherwise a trailing probe screen becomes the next
/// virtual index, which is what Windows hosts still rely on.
fn virtual_identity(
    named: Option<&[VirtualOutput]>,
    names: &[&str],
    trailing: bool,
    matched: &mut Vec<u8>,
) -> (bool, Option<u8>) {
    if let Some(index) = named.and_then(|outputs| virtual_for_names(outputs, names)) {
        remember(matched, index);
        return (true, Some(index.saturating_add(1)));
    }
    if named.is_none() && trailing {
        let number = u8::try_from(matched.len())
            .unwrap_or(u8::MAX)
            .saturating_add(1);
        remember(matched, number.saturating_sub(1));
        return (true, Some(number));
    }
    (false, None)
}

fn append_pending_virtuals(
    monitors: &mut Vec<LayoutMonitor>,
    modes: &[VirtualDisplayInfo],
    matched: &[u8],
) {
    let mut next_x = monitors
        .iter()
        .map(|m| m.x + m.width as i32)
        .max()
        .unwrap_or(0);
    if !monitors.is_empty() {
        next_x += 80;
    }
    for mode in modes.iter().filter(|mode| !matched.contains(&mode.index)) {
        let number = mode.index.saturating_add(1);
        monitors.push(LayoutMonitor {
            path: None,
            capture_name: None,
            label: format!("Virtual {number}"),
            x: next_x,
            y: 0,
            width: mode.width.max(1),
            height: mode.height.max(1),
            primary: false,
            is_virtual: true,
            virtual_number: Some(number),
            layout_number: number as u32,
        });
        next_x += mode.width.max(1) as i32 + 80;
    }
}

fn unselectable_hover(monitor: &LayoutMonitor) -> &'static str {
    if monitor.is_virtual {
        "Waiting for the host to report this virtual display"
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

fn virtual_modes(virtual_state: &VirtualDisplayState) -> Vec<VirtualDisplayInfo> {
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

    // While dragging, keep the canvas large enough for the free position so the
    // panel does not clamp against a shrinking union-bounds scale.
    let bounds_monitors: Vec<LayoutMonitor> = if let Some(active) = drag.as_ref() {
        originals
            .iter()
            .cloned()
            .map(|mut m| {
                if m.path
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(&active.path))
                {
                    m.x = active.live_x;
                    m.y = active.live_y;
                }
                m
            })
            .collect()
    } else {
        monitors.to_vec()
    };
    let Some(bounds) = union_bounds(&bounds_monitors) else {
        return LayoutAction::None;
    };
    let pad = 10.0;
    let inner = rect.shrink(pad);
    let scale = (inner.width() / bounds.width())
        .min(inner.height() / bounds.height())
        .max(0.0);
    if scale <= 0.0 {
        return LayoutAction::None;
    }
    let drawn = vec2(bounds.width() * scale, bounds.height() * scale);
    let origin = pos2(
        inner.center().x - drawn.x / 2.0 - bounds.min.x * scale,
        inner.center().y - drawn.y / 2.0 - bounds.min.y * scale,
    );

    let pointer = ui.input(|i| i.pointer.interact_pos());
    let pointer_down = ui.input(|i| i.pointer.any_down());
    let mut action = LayoutAction::None;

    // Finish / update an in-flight drag from the global pointer so a moving
    // hit-rect cannot lose the grab (Windows Settings behavior).
    if let Some(active) = drag.as_mut() {
        if pointer_down {
            if let Some(pos) = pointer {
                let desktop_x = (pos.x - origin.x) / scale;
                let desktop_y = (pos.y - origin.y) / scale;
                // Free-drag while held; snap to an adjoining edge only on drop.
                active.live_x = (desktop_x - active.grab_dx).round() as i32;
                active.live_y = (desktop_y - active.grab_dy).round() as i32;
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                ui.ctx().request_repaint();
            }
        } else {
            let finished = drag.take().expect("drag was Some");
            let traveled = (finished.live_x - finished.start_x).abs() > 8
                || (finished.live_y - finished.start_y).abs() > 8;
            if traveled {
                let panels: Vec<_> = originals
                    .iter()
                    .filter_map(|m| {
                        let path = m.path.clone()?;
                        let (x, y) = if path.eq_ignore_ascii_case(&finished.path) {
                            (finished.live_x, finished.live_y)
                        } else {
                            (m.x, m.y)
                        };
                        Some((path, x, y, m.width as i32, m.height as i32, m.primary))
                    })
                    .collect();
                let positions = display_topology::snap_moved_monitor(
                    &panels,
                    &finished.path,
                    finished.live_x,
                    finished.live_y,
                );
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

    for (i, monitor) in monitors.iter().enumerate() {
        let at = Rect::from_min_size(
            pos2(
                origin.x + monitor.x as f32 * scale,
                origin.y + monitor.y as f32 * scale,
            ),
            vec2(monitor.width as f32 * scale, monitor.height as f32 * scale),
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
            if monitor.is_virtual {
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
        } else if monitor.is_virtual {
            theme::ACCENT.gamma_multiply(0.12)
        } else if response.hovered() || dragging_this {
            theme::PANEL
        } else {
            theme::BG
        };
        painter.rect_filled(at, CornerRadius::same(3), fill);
        let stroke_color = if identify || is_selected || monitor.primary || dragging_this {
            theme::ACCENT
        } else if monitor.is_virtual {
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
        if monitor.is_virtual && !is_selected && !identify {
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
                    let desktop_x = (pos.x - origin.x) / scale;
                    let desktop_y = (pos.y - origin.y) / scale;
                    (desktop_x - start_x as f32, desktop_y - start_y as f32)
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
    use crate::virtual_display::MAX;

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
        virtual_number: Option<u8>,
    ) -> LayoutMonitor {
        LayoutMonitor {
            path: path.map(str::to_owned),
            capture_name: capture.map(str::to_owned),
            label: label.to_owned(),
            x,
            y: 0,
            width: 1920,
            height: 1080,
            primary: virtual_number.is_none() && x == 0,
            is_virtual: virtual_number.is_some(),
            virtual_number,
            layout_number: virtual_number.map(|n| n as u32).unwrap_or(1),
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
    fn arrange_cards_puts_virtuals_in_the_monitor_list() {
        let layout = vec![
            layout_panel(Some(r"\\?\A"), Some(r"\\.\DISPLAY1"), "Left", 0, None),
            layout_panel(
                Some(r"\\?\V"),
                Some(r"\\.\DISPLAY2"),
                "Virtual 1",
                1920,
                Some(1),
            ),
            layout_panel(None, None, "Virtual 2", 3840, Some(2)),
        ];
        let topology = vec![
            topo(r"\\?\A", r"\\.\DISPLAY1", "Left", 0, true),
            topo(r"\\?\OFF", r"\\.\DISPLAY9", "Shelf", 0, false),
            topo(r"\\?\V", r"\\.\DISPLAY2", "DELL", 1920, true),
        ];
        let cards = arrange_cards(&layout, &topology);
        assert_eq!(cards.len(), 4);
        assert!(matches!(&cards[0], ArrangeCard::Physical(m) if m.path == r"\\?\A"));
        assert!(matches!(&cards[1], ArrangeCard::Physical(m) if m.path == r"\\?\OFF" && !m.active));
        match &cards[2] {
            ArrangeCard::Virtual {
                index,
                can_remove,
                topology,
                ..
            } => {
                assert_eq!(*index, 0);
                assert!(!*can_remove);
                assert_eq!(topology.as_ref().map(|m| m.path.as_str()), Some(r"\\?\V"));
            }
            ArrangeCard::Physical(_) => panic!("extended virtual must be a virtual card"),
        }
        match &cards[3] {
            ArrangeCard::Virtual {
                index,
                can_remove,
                topology,
                layout,
            } => {
                assert_eq!(*index, 1);
                assert!(*can_remove);
                assert!(topology.is_none());
                assert!(layout.capture_name.is_none());
            }
            ArrangeCard::Physical(_) => panic!("pending virtual must be a virtual card"),
        }
    }

    #[test]
    fn arrange_cards_without_topology_keeps_layout_order() {
        let layout = vec![
            layout_panel(None, Some(r"\\.\DISPLAY1"), "Left", 0, None),
            layout_panel(None, None, "Virtual 1", 1920, Some(1)),
        ];
        let cards = arrange_cards(&layout, &[]);
        assert!(matches!(&cards[0], ArrangeCard::Physical(m) if m.label == "Left" && m.active));
        assert!(matches!(
            &cards[1],
            ArrangeCard::Virtual {
                index: 0,
                can_remove: true,
                topology: None,
                ..
            }
        ));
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
    fn virtual_modes_prefer_topology_modes() {
        let mut monitor = topo(r"\\?\V", r"\\.\DISPLAY2", "Virtual", 1920, true);
        monitor.modes = vec![DisplayModeInfo {
            width: 1920,
            height: 1080,
            hz: 240,
            interlaced: false,
        }];
        let modes = virtual_modes_for(1920, 1080, 60, Some(&monitor));
        assert!(modes.iter().any(|m| m.hz == 240));
        assert!(modes.iter().all(|m| m.hz != 144));
        assert!(modes.iter().any(|m| m.hz == 60 && m.width == 1920));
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
        let monitors = compose_monitors(
            &displays,
            &VirtualDisplayState::default(),
            &topology,
            Some(2),
        );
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
                is_virtual: false,
                virtual_number: None,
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
                is_virtual: false,
                virtual_number: None,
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
    fn next_preset_skips_disconnected() {
        let state = DisplayState {
            supported: true,
            mutable: true,
            monitors: vec![TopologyMonitor {
                path: r"\\?\A".into(),
                capture_name: String::new(),
                label: "A".into(),
                connection: String::new(),
                number: 1,
                active: true,
                primary: true,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                hz: 60,
                native_width: 1920,
                native_height: 1080,
                modes: Vec::new(),
            }],
            presets: vec![
                TopologyPreset {
                    name: "A only".into(),
                    paths: vec![r"\\?\A".into()],
                },
                TopologyPreset {
                    name: "Needs B".into(),
                    paths: vec![r"\\?\A".into(), r"\\?\B".into()],
                },
                TopologyPreset {
                    name: "Also A".into(),
                    paths: vec![r"\\?\A".into()],
                },
            ],
            active_preset: "A only".into(),
            pending: None,
            message: String::new(),
        };
        assert_eq!(next_preset(&state).as_deref(), Some("Also A"));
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
            is_virtual: false,
            virtual_number: None,
            layout_number: 3,
        };
        assert_eq!(monitor.chip_label(), "Display 3 2560×1440, primary");
    }

    #[test]
    fn compose_marks_trailing_probed_screens_as_virtual_with_baseline() {
        let displays = HostDisplays {
            whole: false,
            screens: vec![
                host(r"\\.\DISPLAY1", 0, 0, true),
                host(r"\\.\DISPLAY2", 1, 1920, false),
                host(r"\\.\DISPLAY3", 2, 3840, false),
            ],
        };
        let virtual_state = VirtualDisplayState {
            supported: true,
            installed: true,
            count: 1,
            max: MAX,
            gpu: String::new(),
            displays: vec![VirtualDisplayInfo {
                index: 0,
                width: 1920,
                height: 1080,
                hz: 60,
            }],
            message: "Computer Link Virtual Display active with 1 virtual display(s); Windows desktop is extended.".into(),
        };
        // Two physical monitors before Add; third screen is the new virtual.
        let monitors = compose_monitors(&displays, &virtual_state, &empty_topology(), Some(2));
        assert_eq!(monitors.len(), 3);
        assert!(!monitors[0].is_virtual);
        assert!(!monitors[1].is_virtual);
        assert!(monitors[2].is_virtual);
        assert_eq!(monitors[2].virtual_number, Some(1));
        assert_eq!(monitors[2].capture_name.as_deref(), Some(r"\\.\DISPLAY3"));
        assert!(monitors[2].chip_label().contains("virtual"));
    }

    #[test]
    fn compose_keeps_three_physical_and_draws_pending_virtual() {
        let displays = HostDisplays {
            whole: false,
            screens: vec![
                host(r"\\.\DISPLAY1", 0, 0, true),
                host(r"\\.\DISPLAY2", 1, 1920, false),
                host(r"\\.\DISPLAY3", 2, 3840, false),
            ],
        };
        let virtual_state = VirtualDisplayState {
            supported: true,
            installed: true,
            count: 1,
            max: MAX,
            gpu: String::new(),
            displays: vec![VirtualDisplayInfo {
                index: 0,
                width: 1920,
                height: 1080,
                hz: 60,
            }],
            message: String::new(),
        };
        // Baseline 3: Add has not produced a fourth screen yet.
        let monitors = compose_monitors(&displays, &virtual_state, &empty_topology(), Some(3));
        assert_eq!(monitors.len(), 4);
        assert!(monitors.iter().take(3).all(|m| !m.is_virtual));
        assert!(monitors[3].is_virtual);
        assert!(monitors[3].capture_name.is_none());
        assert_eq!(monitors[3].short_label(), "Virtual 1");
    }

    #[test]
    fn compose_without_baseline_does_not_relabel_physical_screens() {
        let displays = HostDisplays {
            whole: false,
            screens: vec![
                host(r"\\.\DISPLAY1", 0, 0, true),
                host(r"\\.\DISPLAY2", 1, 1920, false),
                host(r"\\.\DISPLAY3", 2, 3840, false),
            ],
        };
        let virtual_state = VirtualDisplayState {
            supported: true,
            installed: false,
            count: 1,
            max: MAX,
            gpu: String::new(),
            displays: vec![VirtualDisplayInfo {
                index: 0,
                width: 1920,
                height: 1080,
                hz: 60,
            }],
            message: "Computer Link Virtual Display is not installed.".into(),
        };
        let monitors = compose_monitors(&displays, &virtual_state, &empty_topology(), None);
        assert_eq!(monitors.len(), 4);
        assert!(monitors.iter().take(3).all(|m| !m.is_virtual));
        assert!(monitors[3].is_virtual);
        assert!(monitors[3].capture_name.is_none());
    }

    #[test]
    fn compose_draws_pending_virtual_panels_when_host_lists_none_yet() {
        let displays = HostDisplays {
            whole: false,
            screens: vec![host("HDMI-0", 0, 0, true)],
        };
        let virtual_state = VirtualDisplayState {
            supported: true,
            installed: true,
            count: 2,
            max: MAX,
            gpu: String::new(),
            displays: vec![
                VirtualDisplayInfo {
                    index: 0,
                    width: 2560,
                    height: 1440,
                    hz: 120,
                },
                VirtualDisplayInfo {
                    index: 1,
                    width: 1920,
                    height: 1080,
                    hz: 60,
                },
            ],
            message: String::new(),
        };
        let monitors = compose_monitors(&displays, &virtual_state, &empty_topology(), Some(1));
        assert_eq!(monitors.len(), 3);
        assert!(!monitors[0].is_virtual);
        assert_eq!(monitors[0].capture_name.as_deref(), Some("HDMI-0"));
        assert!(monitors[1].is_virtual);
        assert!(monitors[1].capture_name.is_none());
        assert_eq!(monitors[1].width, 2560);
        assert!(monitors[2].is_virtual);
        assert!(monitors[2].capture_name.is_none());
        assert_eq!(monitors[2].width, 1920);
        assert!(monitors[1].x > monitors[0].x);
    }

    #[test]
    fn compose_keeps_surplus_physical_screens_when_virtuals_exist() {
        let displays = HostDisplays {
            whole: false,
            screens: vec![
                host("HDMI-0", 0, 0, true),
                host("DP-1", 1, 1920, false),
                host(r"\\.\DISPLAY3", 2, 3840, false),
            ],
        };
        let virtual_state = VirtualDisplayState {
            supported: true,
            installed: true,
            count: 1,
            max: MAX,
            gpu: String::new(),
            displays: vec![VirtualDisplayInfo {
                index: 0,
                width: 1920,
                height: 1080,
                hz: 60,
            }],
            message: "Computer Link Virtual Display active with 1 virtual display(s); Windows desktop is extended.".into(),
        };
        let monitors = compose_monitors(&displays, &virtual_state, &empty_topology(), Some(2));
        assert_eq!(monitors.iter().filter(|m| m.is_virtual).count(), 1);
        assert!(!monitors[0].is_virtual);
        assert!(!monitors[1].is_virtual);
        assert!(monitors[2].is_virtual);
    }

    #[test]
    fn compose_shows_only_pending_virtuals_when_host_has_no_screens() {
        let displays = HostDisplays::default();
        let virtual_state = VirtualDisplayState {
            supported: true,
            installed: true,
            count: 1,
            max: MAX,
            gpu: String::new(),
            displays: vec![VirtualDisplayInfo {
                index: 0,
                width: 1920,
                height: 1080,
                hz: 60,
            }],
            message: String::new(),
        };
        let monitors = compose_monitors(&displays, &virtual_state, &empty_topology(), Some(0));
        assert_eq!(monitors.len(), 1);
        assert!(monitors[0].is_virtual);
        assert!(monitors[0].capture_name.is_none());
        assert_eq!(monitors[0].short_label(), "Virtual 1");
    }

    #[test]
    fn virtuals_likely_in_probe_requires_success_signal() {
        let mut state = VirtualDisplayState {
            supported: true,
            installed: true,
            count: 1,
            max: MAX,
            gpu: String::new(),
            displays: vec![VirtualDisplayInfo {
                index: 0,
                width: 1920,
                height: 1080,
                hz: 60,
            }],
            message: "Computer Link Virtual Display active with 1 virtual display(s); Windows desktop is extended.".into(),
        };
        assert!(virtuals_likely_in_probe(&state, 4));
        assert!(!virtuals_likely_in_probe(&state, 1));
        state.message = "Computer Link Virtual Display is not installed.".into();
        state.installed = false;
        assert!(!virtuals_likely_in_probe(&state, 4));
        state.installed = true;
        state.message = "Computer Link Virtual Display has 1 virtual display(s), but Windows is not showing all of them yet.".into();
        assert!(!virtuals_likely_in_probe(&state, 4));
    }

    #[test]
    fn compose_binds_virtual_output_by_connector_name() {
        let displays = HostDisplays {
            whole: true,
            screens: vec![host("DP-0", 0, 0, false), host("HDMI-0", 1, 1920, true)],
        };
        let virtual_state = VirtualDisplayState {
            supported: true,
            installed: true,
            count: 1,
            max: MAX,
            gpu: String::new(),
            displays: vec![VirtualDisplayInfo {
                index: 0,
                width: 1920,
                height: 1080,
                hz: 60,
            }],
            message: "Forced: DP-0.\nvirtual-outputs: 0=DP-0:connected".into(),
        };
        let monitors = compose_monitors(&displays, &virtual_state, &empty_topology(), None);
        assert_eq!(monitors.len(), 2);
        assert!(monitors[0].is_virtual);
        assert_eq!(monitors[0].virtual_number, Some(1));
        assert_eq!(monitors[0].capture_name.as_deref(), Some("DP-0"));
        assert!(!monitors[1].is_virtual);
        assert_eq!(monitors[1].capture_name.as_deref(), Some("HDMI-0"));
    }

    #[test]
    fn compose_one_virtual_screen_is_selectable_without_a_pending_duplicate() {
        let displays = HostDisplays {
            whole: true,
            screens: vec![host("DP-0", 0, 0, true)],
        };
        let virtual_state = VirtualDisplayState {
            supported: true,
            installed: true,
            count: 1,
            max: MAX,
            gpu: String::new(),
            displays: vec![VirtualDisplayInfo {
                index: 0,
                width: 1920,
                height: 1080,
                hz: 60,
            }],
            message: "virtual-outputs: 0=DP-0:connected".into(),
        };
        let monitors = compose_monitors(&displays, &virtual_state, &empty_topology(), None);
        assert_eq!(monitors.len(), 1);
        assert!(monitors[0].is_virtual);
        assert_eq!(monitors[0].capture_name.as_deref(), Some("DP-0"));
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
            None,
        );
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].capture_name.as_deref(), Some(r"\\.\DISPLAY1"));
        assert!(!monitors[0].is_virtual);
    }
}
