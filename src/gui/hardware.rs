//! The right-hand hardware dashboard for the selected computer.

use std::collections::HashMap;

use eframe::egui::{
    self, Align, Color32, CornerRadius, Layout, Margin, RichText, Sense, Stroke, Ui, UiBuilder,
    pos2, vec2,
};

use super::theme;
use super::widgets::{self, Button, Icon, Kind};
use crate::hardware::{self, Drive, Fan, Gpu, Snapshot};
#[cfg(test)]
use crate::load;
use crate::proto::{FanMode, FanTarget, HostFanControl, HostFans, HostProcess};
use crate::traffic;

/// What the Activity list is waiting on.
#[derive(Default)]
pub(super) struct ActivityStop {
    pub(super) device: String,
    pub(super) ask: Option<(u32, String)>,
    pub(super) job: super::task::BgTask<anyhow::Result<()>>,
    pub(super) error: Option<String>,
}

/// The confirm row and any error for the computer on screen.
pub(super) struct ActivityControls {
    pub confirm: Option<(u32, String)>,
    pub busy: bool,
    pub error: Option<String>,
}

impl ActivityStop {
    pub(super) fn controls(&self, device: &str) -> ActivityControls {
        let same = self.device == device;
        ActivityControls {
            confirm: if same { self.ask.clone() } else { None },
            busy: same && self.job.is_running(),
            error: if same { self.error.clone() } else { None },
        }
    }
}

pub(super) enum ActivityEvent {
    Ask { pid: u32, name: String },
    Stop,
    Cancel,
}

/// Pending fan control request and slider drafts for the selected computer.
#[derive(Default)]
pub(super) struct FanControlState {
    pub(super) device: String,
    pub(super) job: super::task::BgTask<anyhow::Result<HostFans>>,
    pub(super) error: Option<String>,
    /// In-flight slider values keyed by fan id so dragging doesn't fight incoming samples.
    pub(super) drafts: HashMap<String, u8>,
}

/// Mutable view of fan controls for the computer currently on screen.
pub(super) struct FanControls<'a> {
    pub busy: bool,
    pub error: Option<&'a str>,
    pub drafts: &'a mut HashMap<String, u8>,
}

impl FanControlState {
    pub(super) fn controls(&mut self, device: &str) -> FanControls<'_> {
        if self.device != device {
            self.drafts.clear();
        }
        let same = self.device == device;
        FanControls {
            busy: same && self.job.is_running(),
            error: if same { self.error.as_deref() } else { None },
            drafts: &mut self.drafts,
        }
    }
}

pub(super) enum HardwareEvent {
    Activity(ActivityEvent),
    Fan {
        /// Empty means all controllable fans; 1+ sets those specific fan IDs.
        ids: Vec<String>,
        target: FanTarget,
    },
}

/// Room kept under the readings so Activity stays on screen and its list can scroll.
const ACTIVITY_RESERVE: f32 = 108.0;
/// Room kept under Activity when Case Fans are shown below it.
const CASE_FANS_RESERVE: f32 = 108.0;

const CPU_HOT: u8 = 85;
const GPU_HOT: u8 = 83;
const DRIVE_HOT: u8 = 70;

#[cfg(test)]
pub(super) fn show(
    ui: &mut Ui,
    target: &str,
    reading: Option<&load::Reading>,
    // True while Ready, Busy, or Checking: a missing reading means "not here
    // yet", not "isn't hosting".
    expecting: bool,
    activity: &ActivityControls,
    fans: &mut FanControls<'_>,
) -> Option<HardwareEvent> {
    let snap = reading.map(|reading| {
        hardware::Snapshot::from_host(
            reading.load,
            reading.hardware.clone(),
            reading.activity.clone(),
            reading.fans.clone(),
            reading.activity_precision.clone(),
        )
    });
    show_snapshot(ui, target, snap.as_ref(), expecting, activity, fans)
}

pub(super) fn show_snapshot(
    ui: &mut Ui,
    target: &str,
    snap: Option<&hardware::Snapshot>,
    // True while Ready, Busy, or Checking: a missing reading means "not here
    // yet", not "isn't hosting".
    expecting: bool,
    activity: &ActivityControls,
    fans: &mut FanControls<'_>,
) -> Option<HardwareEvent> {
    let height = ui.available_height();
    widgets::card(ui, Some(height), |ui| {
        let uptime = snap.and_then(|snap| snap.uptime_secs.map(hardware::format_uptime));
        widgets::card_header(
            ui,
            Some(Icon::Monitor),
            "Hardware",
            |ui| {
                let label = if let Some(uptime) = &uptime {
                    uptime.as_str()
                } else if expecting || snap.is_some() {
                    "Reading…"
                } else {
                    ""
                };
                if !label.is_empty() {
                    ui.label(RichText::new(label).small().color(theme::FAINT))
                        .on_hover_text(if uptime.is_some() {
                            format!("How long {target} has been running")
                        } else {
                            format!("Waiting for the first reading from {target}")
                        });
                }
            },
            |_| {},
        );
        egui::Frame::new()
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 3.0;
                match snap {
                    Some(snap) => body(ui, target, snap, activity, fans),
                    None if target.is_empty() => {
                        note(ui, "Select a computer to see its hardware.");
                        None
                    }
                    None if expecting => {
                        note(ui, &format!("Waiting for the first reading from {target}."));
                        None
                    }
                    None => {
                        note(
                            ui,
                            &format!("{target} isn't hosting, so its hardware can't be shown."),
                        );
                        None
                    }
                }
            })
            .inner
    })
}

fn note(ui: &mut Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).color(theme::MUTED)).wrap());
}

fn body(
    ui: &mut Ui,
    target: &str,
    snap: &Snapshot,
    activity: &ActivityControls,
    fans: &mut FanControls<'_>,
) -> Option<HardwareEvent> {
    let groups = partition_fans(snap);
    let has_inline_fans = groups.cpu.iter().any(|f| has_detected_rpm(f))
        || groups
            .gpus
            .iter()
            .any(|g| g.iter().any(|f| has_detected_rpm(f)));
    let has_case_fans =
        !groups.case.is_empty() || (snap.fan_controls.is_empty() && !snap.fans.is_empty());

    // Always leave a strip for Activity (and Case Fans below it, when present)
    // so a near-full readings column cannot crush them into a clipped half-row;
    // the scroll area still shrinks when the readings are shorter than the cap,
    // and wheel-scrolls with a bottom fade when they overflow.
    let available = ui.available_height();
    let lower_reserve = if has_case_fans {
        ACTIVITY_RESERVE + CASE_FANS_RESERVE
    } else {
        ACTIVITY_RESERVE
    };
    let reserve = lower_reserve.min((available * 0.55).max(0.0));
    let cap = (available - reserve).max(0.0);
    let mut fan_event = None;
    let output = egui::ScrollArea::vertical()
        .id_salt("hardware_readings")
        .auto_shrink([false, true])
        .max_height(cap)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            fan_event = readings(ui, target, snap, &groups, fans);
        });
    let more_below = output.content_size.y > output.inner_rect.height() + 1.0
        && output.state.clamped_offset().y + output.inner_rect.height()
            < output.content_size.y - 1.0;
    if more_below {
        let fade_h = 18.0_f32.min(output.inner_rect.height());
        let steps = 4;
        let step_h = fade_h / steps as f32;
        let base = theme::PANEL;
        let painter = ui.painter_at(output.inner_rect);
        for i in 0..steps {
            let alpha = ((i + 1) as f32 / steps as f32 * 220.0) as u8;
            let top = output.inner_rect.bottom() - fade_h + i as f32 * step_h;
            let strip = egui::Rect::from_min_max(
                egui::pos2(output.inner_rect.left(), top),
                egui::pos2(output.inner_rect.right(), top + step_h + 0.5),
            );
            painter.rect_filled(
                strip,
                0.0,
                Color32::from_rgba_unmultiplied(base.r(), base.g(), base.b(), alpha),
            );
        }
    }
    let case_reserve = if has_case_fans {
        CASE_FANS_RESERVE.min((ui.available_height() * 0.45).max(0.0))
    } else {
        0.0
    };
    let activity_event =
        activity_section(ui, target, snap, activity, case_reserve).map(HardwareEvent::Activity);
    let case_fan_event = fans_section(ui, target, snap, &groups.case, has_inline_fans, fans);
    fan_event.or(case_fan_event).or(activity_event)
}

fn readings(
    ui: &mut Ui,
    target: &str,
    snap: &Snapshot,
    groups: &FanGroups<'_>,
    fans: &mut FanControls<'_>,
) -> Option<HardwareEvent> {
    let mut event = None;

    if let Some(error) = fans.error {
        ui.add(egui::Label::new(RichText::new(error).small().color(theme::RED)).wrap());
        ui.add_space(4.0);
    }

    let cpu_right = temp_text(snap.cpu_celsius);
    let cpu_color = snap
        .cpu_celsius
        .map(|c| heat_color(c, CPU_HOT))
        .unwrap_or(theme::FAINT);
    if let Some(ev) = headline_with_inline_fans(
        ui,
        "CPU",
        &format!("Usage across all cores and the package temperature on {target}"),
        &cpu_right,
        cpu_color,
        "inline:cpu",
        &groups.cpu,
        target,
        fans,
    ) {
        event = Some(ev);
    }
    figures(ui, &pct(snap.cpu_percent), &clock_or_empty(snap));
    bar(ui, snap.cpu_percent.map(|p| f32::from(p) / 100.0));
    let detail = cpu_detail(snap);
    if !detail.is_empty() {
        ui.label(RichText::new(detail).small().color(theme::MUTED));
    }

    for (idx, gpu) in snap.gpus.iter().enumerate() {
        section_gap(ui);
        let gpu_fans = groups.gpus.get(idx).map(Vec::as_slice).unwrap_or(&[]);
        if let Some(ev) = gpu_block(ui, target, idx, gpu, gpu_fans, fans) {
            event = Some(ev);
        }
    }

    section_gap(ui);
    let mem_pct = ratio_pct(snap.memory_used, snap.memory_total);
    headline(ui, "Memory", &pct(mem_pct), theme::MUTED).on_hover_text(format!(
        "Memory in use on {target}. This excludes cache that can be freed"
    ));
    figures(ui, &pair(snap.memory_used, snap.memory_total), "");
    bar(ui, ratio(snap.memory_used, snap.memory_total));
    if snap.swap_total.is_some_and(|total| total > 0) && snap.swap_used.is_some_and(|used| used > 0)
    {
        ui.label(
            RichText::new(format!("Swap {}", pair(snap.swap_used, snap.swap_total)))
                .small()
                .color(theme::MUTED),
        );
    }

    section_gap(ui);
    ui.label(RichText::new("Drives").font(theme::semibold(13.0)))
        .on_hover_text(format!(
            "Space used on each mounted disk on {target}, and its temperature when the drive reports one"
        ));
    if snap.drives.is_empty() {
        ui.label(RichText::new("–").color(theme::FAINT));
    }
    for drive in &snap.drives {
        ui.add_space(4.0);
        drive_block(ui, drive);
    }

    section_gap(ui);
    ui.label(RichText::new("Network").font(theme::semibold(13.0)))
        .on_hover_text(format!(
            "Throughput of the physical Ethernet and Wi-Fi adapters on {target}"
        ));
    ui.add_space(2.0);
    network(ui, snap);

    section_gap(ui);
    ui.label(RichText::new("Power").font(theme::semibold(13.0)))
        .on_hover_text(format!(
            "Best-guess whole-PC draw on {target}, and rough running cost at \
             ${:.2}/kWh",
            hardware::DEFAULT_KWH_PRICE_USD
        ));
    let watts = snap
        .power_watts
        .map(hardware::format_watts)
        .unwrap_or_else(|| "–".to_owned());
    let power_tip = if snap.power_detail.is_empty() {
        format!("No power sensor Computer Link can read on {target}.")
    } else {
        format!(
            "{}\n\nRunning cost assumes ${:.2}/kWh (a typical residential average). \
             Neither the watts nor the price is a live meter reading.",
            snap.power_detail,
            hardware::DEFAULT_KWH_PRICE_USD
        )
    };
    ui.label(RichText::new(watts).font(theme::semibold(22.0)))
        .on_hover_text(&power_tip);
    match snap.power_watts {
        Some(watts) => {
            let cost = hardware::format_cost_per_hour(watts);
            let line = if snap.power_note.is_empty() {
                cost
            } else {
                format!("{cost} · {}", snap.power_note)
            };
            ui.label(RichText::new(line).small().color(theme::MUTED))
                .on_hover_text(&power_tip);
        }
        None if !snap.power_note.is_empty() => {
            ui.label(RichText::new(&snap.power_note).small().color(theme::MUTED));
        }
        None => {}
    }

    event
}

struct FanGroups<'a> {
    cpu: Vec<&'a HostFanControl>,
    gpus: Vec<Vec<&'a HostFanControl>>,
    case: Vec<&'a HostFanControl>,
}

fn short_gpu_display(name: &str) -> &str {
    name.strip_prefix("NVIDIA GeForce ")
        .or_else(|| name.strip_prefix("NVIDIA "))
        .or_else(|| name.strip_prefix("AMD Radeon "))
        .unwrap_or(name)
}

fn partition_fans(snap: &Snapshot) -> FanGroups<'_> {
    let mut cpu = Vec::new();
    let mut gpus: Vec<Vec<&HostFanControl>> = vec![Vec::new(); snap.gpus.len()];
    let mut case = Vec::new();

    for fan in &snap.fan_controls {
        // 1. Direct GPU id match (NVML / D3DKMT / AMD hwmon) or label match.
        if let Some(rest) = fan.id.strip_prefix("nvml:")
            && let Some((gpu_str, _)) = rest.split_once(':')
            && let Ok(gpu_idx) = gpu_str.parse::<usize>()
        {
            if let Some(slot) = gpus.get_mut(gpu_idx) {
                slot.push(fan);
                continue;
            }
            if let Some(first) = gpus.first_mut() {
                first.push(fan);
                continue;
            }
        }
        let lower = fan.label.to_ascii_lowercase();
        let matched_gpu = snap.gpus.iter().position(|gpu| {
            let short = short_gpu_display(&gpu.name).to_ascii_lowercase();
            (!short.is_empty() && lower.contains(&short))
                || (snap.gpus.len() == 1
                    && (lower.contains("gpu")
                        || lower.contains("vga")
                        || fan.id.starts_with("d3dkmt:")
                        || fan.id.contains("amdgpu")))
        });
        if let Some(gpu_idx) = matched_gpu {
            gpus[gpu_idx].push(fan);
            continue;
        }

        // 2. CPU / cooler / AIO pump fans (plus Apple SMC system fans on Macs).
        if lower.contains("cpu")
            || lower.contains("aio")
            || lower.contains("pump")
            || lower.contains("cooler")
            || (fan.id.starts_with("smc:") && !lower.contains("exhaust"))
        {
            cpu.push(fan);
            continue;
        }

        // 3. Case / chassis / system / other fans.
        case.push(fan);
    }

    FanGroups { cpu, gpus, case }
}

fn has_detected_rpm(fan: &HostFanControl) -> bool {
    fan.rpm.is_some_and(|rpm| rpm > 0)
}

#[allow(clippy::too_many_arguments)]
fn headline_with_inline_fans(
    ui: &mut Ui,
    title: &str,
    title_tip: &str,
    right: &str,
    right_color: Color32,
    draft_key: &str,
    fans: &[&HostFanControl],
    target: &str,
    controls: &mut FanControls<'_>,
) -> Option<HardwareEvent> {
    let detected: Vec<&HostFanControl> = fans
        .iter()
        .copied()
        .filter(|f| has_detected_rpm(f))
        .collect();
    if detected.is_empty() {
        headline(ui, title, right, right_color).on_hover_text(title_tip);
        return None;
    }

    let mut event = None;
    let controllable_ids: Vec<String> = detected
        .iter()
        .filter(|f| f.controllable)
        .map(|f| f.id.clone())
        .collect();
    let any_controllable = !controllable_ids.is_empty();
    let all_auto = detected
        .iter()
        .filter(|f| f.controllable)
        .all(|f| f.mode == FanMode::Auto);
    let any_full = detected
        .iter()
        .filter(|f| f.controllable)
        .any(|f| f.mode == FanMode::Full);

    let server_pct = detected
        .iter()
        .filter(|f| f.controllable)
        .find_map(|f| f.target_percent.or(f.percent))
        .unwrap_or(if any_full { 100 } else { 50 });
    let mut value = controls
        .drafts
        .get(draft_key)
        .copied()
        .unwrap_or(server_pct);

    let tip = {
        let mut lines = vec![format!("Fans on {target}:")];
        for fan in &detected {
            lines.push(format!("• {} — {}", fan.label, fan_readout(fan)));
        }
        lines.join("\n")
    };

    let split_controls = any_controllable && ui.available_width() < 290.0;
    if split_controls {
        headline(ui, title, right, right_color).on_hover_text(title_tip);
    }

    ui.horizontal(|ui| {
        ui.set_width(ui.available_width());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if !split_controls && !right.is_empty() {
                ui.label(
                    RichText::new(right)
                        .font(theme::mono(12.0))
                        .color(right_color),
                );
            }

            if any_controllable {
                let has_draft = controls.drafts.contains_key(draft_key);
                let show_auto = all_auto && !has_draft;
                let readout = if show_auto {
                    if let Some(rpm) = detected.iter().find_map(|f| f.rpm) {
                        format!("{rpm}")
                    } else if let Some(pct) = detected.iter().find_map(|f| f.percent) {
                        format!("{pct}%")
                    } else {
                        "Auto".to_owned()
                    }
                } else {
                    format!("{value}%")
                };
                let readout_color = if show_auto {
                    theme::MUTED
                } else if value >= 100 {
                    theme::AMBER
                } else {
                    theme::ACCENT
                };
                ui.label(
                    RichText::new(readout)
                        .font(theme::mono(11.0))
                        .color(readout_color),
                )
                .on_hover_text(&tip);

                ui.scope(|ui| {
                    ui.spacing_mut().slider_width = 62.0;
                    ui.visuals_mut().widgets.inactive.bg_fill = theme::LINE_STRONG;
                    ui.visuals_mut().slider_trailing_fill = true;
                    let response = ui
                        .add_enabled(
                            !controls.busy,
                            egui::Slider::new(&mut value, 0..=100)
                                .show_value(false)
                                .clamping(egui::SliderClamping::Always),
                        )
                        .on_hover_text(&tip);
                    if response.dragged() {
                        controls.drafts.insert(draft_key.to_owned(), value);
                    }
                    if response.drag_stopped() || (response.changed() && !response.dragged()) {
                        controls.drafts.insert(draft_key.to_owned(), value);
                        event = Some(HardwareEvent::Fan {
                            ids: controllable_ids.clone(),
                            target: if value >= 100 {
                                FanTarget::Full
                            } else {
                                FanTarget::Percent(value)
                            },
                        });
                    }
                });

                let auto_kind = if all_auto { Kind::Outline } else { Kind::Ghost };
                if ui
                    .add_enabled(
                        !controls.busy,
                        Button::new("Auto").kind(auto_kind).height(20.0),
                    )
                    .on_hover_text(format!("Return to automatic fan control\n{tip}"))
                    .clicked()
                {
                    controls.drafts.remove(draft_key);
                    event = Some(HardwareEvent::Fan {
                        ids: controllable_ids.clone(),
                        target: FanTarget::Auto,
                    });
                }
            } else if let Some(rpm) = detected.iter().find_map(|f| f.rpm) {
                ui.label(
                    RichText::new(format!("{rpm} rpm"))
                        .font(theme::mono(11.0))
                        .color(theme::MUTED),
                )
                .on_hover_text(&tip);
            }

            if split_controls {
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.label(RichText::new("Fan").small().color(theme::MUTED))
                        .on_hover_text(&tip);
                });
            } else {
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(title).font(theme::semibold(13.0)))
                            .truncate(),
                    )
                    .on_hover_text(title_tip);
                });
            }
        });
    });

    event
}

fn fans_section(
    ui: &mut Ui,
    target: &str,
    snap: &Snapshot,
    case_fans: &[&HostFanControl],
    has_inline_fans: bool,
    controls: &mut FanControls<'_>,
) -> Option<HardwareEvent> {
    let show_controls = !case_fans.is_empty();
    let show_legacy = snap.fan_controls.is_empty() && !snap.fans.is_empty();
    if !show_controls && !show_legacy {
        return None;
    }
    let mut event = None;
    section_gap(ui);
    let any_controllable = snap
        .fan_controls
        .iter()
        .any(|fan| fan.controllable && has_detected_rpm(fan));
    let heading = if has_inline_fans { "Case Fans" } else { "Fans" };
    ui.horizontal(|ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(heading).font(theme::semibold(13.0)))
            .on_hover_text(format!("Detected fans and speed controls on {target}"));
        if any_controllable {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui
                    .add_enabled(
                        !controls.busy,
                        Button::new("All Max").kind(Kind::Ghost).height(20.0),
                    )
                    .on_hover_text(format!("Set every controllable fan on {target} to 100%"))
                    .clicked()
                {
                    controls.drafts.clear();
                    event = Some(HardwareEvent::Fan {
                        ids: Vec::new(),
                        target: FanTarget::Full,
                    });
                }
                if ui
                    .add_enabled(
                        !controls.busy,
                        Button::new("All Auto").kind(Kind::Ghost).height(20.0),
                    )
                    .on_hover_text(format!(
                        "Return every controllable fan on {target} to automatic control"
                    ))
                    .clicked()
                {
                    controls.drafts.clear();
                    event = Some(HardwareEvent::Fan {
                        ids: Vec::new(),
                        target: FanTarget::Auto,
                    });
                }
            });
        }
    });
    let remaining = ui.available_height().max(0.0);
    egui::ScrollArea::vertical()
        .id_salt("hardware_case_fans")
        .auto_shrink([false, true])
        .max_height(remaining)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if show_controls {
                for fan in case_fans {
                    ui.add_space(4.0);
                    if let Some(ev) = fan_control_row(ui, target, fan, controls) {
                        event = Some(ev);
                    }
                }
            } else {
                for fan in &snap.fans {
                    ui.add_space(2.0);
                    headline(ui, &fan.label, &format!("{} rpm", fan.rpm), theme::MUTED);
                }
            }
        });
    event
}

fn fan_control_row(
    ui: &mut Ui,
    target: &str,
    fan: &HostFanControl,
    controls: &mut FanControls<'_>,
) -> Option<HardwareEvent> {
    let mut event = None;
    let readout = fan_readout(fan);
    let mode_color = match fan.mode {
        FanMode::Auto => theme::MUTED,
        FanMode::Manual => theme::ACCENT,
        FanMode::Full => theme::AMBER,
    };
    let mut tip = format!("{} on {target}", fan.label);
    if let (Some(min), Some(max)) = (fan.min_rpm, fan.max_rpm) {
        tip.push_str(&format!("\nRange: {min}–{max} rpm"));
    }
    headline(ui, &fan.label, &readout, mode_color).on_hover_text(tip);
    if !fan.controllable || !has_detected_rpm(fan) {
        return None;
    }

    let server_pct = fan
        .target_percent
        .or(fan.percent)
        .unwrap_or(match fan.mode {
            FanMode::Full => 100,
            _ => 50,
        });
    let mut value = controls.drafts.get(&fan.id).copied().unwrap_or(server_pct);

    ui.horizontal(|ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.x = 6.0;
        let auto_kind = if fan.mode == FanMode::Auto {
            Kind::Outline
        } else {
            Kind::Ghost
        };
        if ui
            .add_enabled(
                !controls.busy,
                Button::new("Auto").kind(auto_kind).height(22.0),
            )
            .on_hover_text(format!("Return {} to automatic control", fan.label))
            .clicked()
        {
            controls.drafts.remove(&fan.id);
            event = Some(HardwareEvent::Fan {
                ids: vec![fan.id.clone()],
                target: FanTarget::Auto,
            });
        }

        let max_kind = if fan.mode == FanMode::Full {
            Kind::Outline
        } else {
            Kind::Ghost
        };
        let max_button = Button::new("Max").kind(max_kind).height(22.0);
        let max_reserve = max_button.width(ui).ceil() + ui.spacing().item_spacing.x;
        let slider_w = (ui.available_width() - max_reserve).max(40.0);
        ui.scope(|ui| {
            ui.spacing_mut().slider_width = slider_w;
            ui.visuals_mut().widgets.inactive.bg_fill = theme::LINE_STRONG;
            ui.visuals_mut().slider_trailing_fill = true;
            let response = ui.add_enabled(
                !controls.busy,
                egui::Slider::new(&mut value, 0..=100)
                    .show_value(false)
                    .clamping(egui::SliderClamping::Always),
            );
            if response.dragged() {
                controls.drafts.insert(fan.id.clone(), value);
            }
            if response.drag_stopped() || (response.changed() && !response.dragged()) {
                controls.drafts.insert(fan.id.clone(), value);
                event = Some(HardwareEvent::Fan {
                    ids: vec![fan.id.clone()],
                    target: FanTarget::Percent(value),
                });
            }
        });

        if ui
            .add_enabled(!controls.busy, max_button)
            .on_hover_text(format!("Set {} to 100%", fan.label))
            .clicked()
        {
            controls.drafts.remove(&fan.id);
            event = Some(HardwareEvent::Fan {
                ids: vec![fan.id.clone()],
                target: FanTarget::Full,
            });
        }
    });
    event
}

fn fan_readout(fan: &HostFanControl) -> String {
    let mut parts = Vec::new();
    if let Some(rpm) = fan.rpm {
        parts.push(format!("{rpm} rpm"));
    }
    if let Some(pct) = fan.percent {
        parts.push(format!("{pct}%"));
    }
    if fan.controllable {
        let mode = match fan.mode {
            FanMode::Auto => "Auto",
            FanMode::Manual => "Manual",
            FanMode::Full => "Max",
        };
        parts.push(mode.to_owned());
    }
    if parts.is_empty() {
        "–".to_owned()
    } else {
        parts.join(" · ")
    }
}

struct ActivityColumns {
    total_w: f32,
    name_w: f32,
    cpu_w: f32,
    mem_w: f32,
    pad: f32,
}

impl ActivityColumns {
    fn measure(ui: &Ui, total_w: f32) -> Self {
        let pad = 6.0;
        let stop_w = Button::new("Stop")
            .kind(Kind::Ghost)
            .height(20.0)
            .width(ui)
            .ceil()
            + 4.0;
        let mem_w = widgets::text_width(ui, "999.9 GB", theme::regular(11.5))
            .ceil()
            .max(widgets::text_width(ui, "Memory", theme::semibold(10.5)).ceil())
            + pad * 2.0;
        let cpu_w = widgets::text_width(ui, "100.0%", theme::mono(11.5))
            .ceil()
            .max(widgets::text_width(ui, "CPU", theme::semibold(10.5)).ceil())
            + pad * 2.0;
        let name_w = (total_w - cpu_w - mem_w - stop_w).max(0.0);
        Self {
            total_w,
            name_w,
            cpu_w,
            mem_w,
            pad,
        }
    }

    fn dividers(&self, left: f32) -> (f32, f32, f32) {
        let x1 = left + self.name_w;
        let x2 = x1 + self.cpu_w;
        let x3 = x2 + self.mem_w;
        (x1, x2, x3)
    }
}

fn activity_section(
    ui: &mut Ui,
    target: &str,
    snap: &Snapshot,
    controls: &ActivityControls,
    reserve_below: f32,
) -> Option<ActivityEvent> {
    let processes = &snap.processes;
    section_gap(ui);
    ui.label(RichText::new("Activity").font(theme::semibold(13.0)))
        .on_hover_text(format!(
            "Processes using CPU or memory on {target}. Stop asks that process to exit."
        ));
    if let Some(error) = &controls.error {
        ui.add(egui::Label::new(RichText::new(error).small().color(theme::RED)).wrap());
    }
    if processes.is_empty() {
        ui.label(
            RichText::new("Nothing is using much.")
                .small()
                .color(theme::MUTED),
        );
        return None;
    }

    let remaining = (ui.available_height() - reserve_below).max(0.0);
    let header_h = 20.0;
    let body_max_h = (remaining - header_h - 2.0).max(0.0);

    egui::Frame::new()
        .fill(theme::PANEL)
        .stroke(Stroke::new(1.0, theme::LINE))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::ZERO)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let table_w = ui.available_width();
            let cols = ActivityColumns::measure(ui, table_w);

            activity_header(ui, &cols, header_h);

            egui::ScrollArea::vertical()
                .id_salt("hardware_activity")
                .auto_shrink([false, true])
                .max_height(body_max_h)
                // Same as the readings strip: wheel-scroll only, so the bar does not
                // sit on top of Stop.
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
                    ui.set_width(table_w);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let mut event = None;
                    let last = processes.len().saturating_sub(1);
                    for (idx, process) in processes.iter().enumerate() {
                        let cpu_tenths = snap.process_cpu_tenths(idx);
                        if let Some(clicked) = activity_row(
                            ui,
                            target,
                            process,
                            cpu_tenths,
                            controls,
                            &cols,
                            idx,
                            idx < last,
                        ) {
                            event = Some(clicked);
                        }
                    }
                    event
                })
                .inner
        })
        .inner
}

fn activity_header(ui: &mut Ui, cols: &ActivityColumns, height: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(cols.total_w, height), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        CornerRadius {
            nw: 3,
            ne: 3,
            sw: 0,
            se: 0,
        },
        theme::RAISED,
    );
    let (x1, x2, x3) = cols.dividers(rect.left());
    let grid = Stroke::new(1.0, theme::LINE);
    for x in [x1, x2, x3] {
        painter.line_segment([pos2(x, rect.top()), pos2(x, rect.bottom())], grid);
    }
    painter.line_segment(
        [
            pos2(rect.left(), rect.bottom()),
            pos2(rect.right(), rect.bottom()),
        ],
        Stroke::new(1.0, theme::LINE_STRONG),
    );

    let font = theme::semibold(10.5);
    let paint_right = |text: &str, right: f32| {
        let g = painter.layout_no_wrap(text.to_owned(), font.clone(), theme::MUTED);
        let p = pos2(right - g.size().x, rect.center().y - g.size().y / 2.0);
        painter.galley(p, g, theme::MUTED);
    };
    widgets::text(
        painter,
        pos2(rect.left() + cols.pad, rect.center().y),
        egui::Align2::LEFT_CENTER,
        "Process",
        font.clone(),
        theme::MUTED,
        (cols.name_w - cols.pad * 2.0).max(0.0),
    );
    paint_right("CPU", x2 - cols.pad);
    paint_right("Memory", x3 - cols.pad);
}

#[allow(clippy::too_many_arguments)]
fn activity_row(
    ui: &mut Ui,
    target: &str,
    process: &HostProcess,
    cpu_tenths: Option<u16>,
    controls: &ActivityControls,
    cols: &ActivityColumns,
    row_index: usize,
    draw_bottom_line: bool,
) -> Option<ActivityEvent> {
    let row_h = 24.0;
    if controls
        .confirm
        .as_ref()
        .is_some_and(|(pid, _)| *pid == process.pid)
    {
        return confirm_stop(
            ui,
            target,
            process,
            controls.busy,
            cols,
            row_h,
            draw_bottom_line,
        );
    }

    let mut event = None;
    let (rect, _) = ui.allocate_exact_size(vec2(cols.total_w, row_h), Sense::hover());
    let (x1, x2, x3) = cols.dividers(rect.left());
    let grid = Stroke::new(1.0, theme::LINE);

    if row_index % 2 == 1 {
        ui.painter()
            .rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(255, 255, 255, 5));
    }

    // Spreadsheet cell dividers: vertical column lines + horizontal row line.
    let painter = ui.painter();
    for x in [x1, x2, x3] {
        painter.line_segment([pos2(x, rect.top()), pos2(x, rect.bottom())], grid);
    }
    if draw_bottom_line {
        painter.line_segment(
            [
                pos2(rect.left(), rect.bottom()),
                pos2(rect.right(), rect.bottom()),
            ],
            grid,
        );
    }

    // 1. Process name cell (left-aligned, truncated within its column).
    let name_cell = egui::Rect::from_min_max(
        pos2(rect.left() + cols.pad, rect.top()),
        pos2((x1 - cols.pad).max(rect.left() + cols.pad), rect.bottom()),
    );
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(name_cell)
            .layout(Layout::left_to_right(Align::Center)),
        |ui| {
            ui.set_clip_rect(name_cell.intersect(ui.clip_rect()));
            ui.add(egui::Label::new(RichText::new(&process.name)).truncate())
                .on_hover_text(format!("{} · pid {}", process.name, process.pid));
        },
    );

    // 2. CPU cell (right-aligned, tenths of a percent like Windows Task Manager).
    let cpu_cell = egui::Rect::from_min_max(pos2(x1, rect.top()), pos2(x2, rect.bottom()));
    ui.interact(
        cpu_cell,
        ui.scope_id().with(("activity_cpu", process.pid)),
        Sense::hover(),
    )
    .on_hover_text(format!(
        "Share of the whole computer's CPU used by {} on {target}",
        process.name
    ));
    let cpu_text = activity_cpu(cpu_tenths);
    let cpu_color = if cpu_tenths.is_some_and(|t| t > 0) {
        theme::TEXT
    } else {
        theme::MUTED
    };
    let cpu_galley = ui
        .painter()
        .layout_no_wrap(cpu_text, theme::mono(11.5), cpu_color);
    let cpu_pos = pos2(
        x2 - cols.pad - cpu_galley.size().x,
        cpu_cell.center().y - cpu_galley.size().y / 2.0,
    );
    ui.painter().galley(cpu_pos, cpu_galley, cpu_color);

    // 3. Memory cell (right-aligned).
    let mem_cell = egui::Rect::from_min_max(pos2(x2, rect.top()), pos2(x3, rect.bottom()));
    ui.interact(
        mem_cell,
        ui.scope_id().with(("activity_mem", process.pid)),
        Sense::hover(),
    )
    .on_hover_text(format!("Memory in use by {} on {target}", process.name));
    let mem_text = hardware::format_bytes(process.memory);
    let mem_galley = ui
        .painter()
        .layout_no_wrap(mem_text, theme::regular(11.5), theme::MUTED);
    let mem_pos = pos2(
        x3 - cols.pad - mem_galley.size().x,
        mem_cell.center().y - mem_galley.size().y / 2.0,
    );
    ui.painter().galley(mem_pos, mem_galley, theme::MUTED);

    // 4. Stop button cell.
    if !process.own {
        let stop_cell = egui::Rect::from_min_max(
            pos2(x3 + 2.0, rect.top() + 2.0),
            pos2((rect.right() - 2.0).max(x3 + 2.0), rect.bottom() - 2.0),
        );
        let mut child = ui.new_child(
            UiBuilder::new()
                .max_rect(stop_cell)
                .layout(Layout::centered_and_justified(egui::Direction::LeftToRight)),
        );
        child.set_clip_rect(stop_cell.intersect(child.clip_rect()));
        let stop = Button::new("Stop").kind(Kind::Ghost).height(20.0);
        if child
            .add_enabled(!controls.busy, stop)
            .on_hover_text(format!("Stop {} on {target}", process.name))
            .clicked()
        {
            event = Some(ActivityEvent::Ask {
                pid: process.pid,
                name: process.name.clone(),
            });
        }
    }

    event
}

fn confirm_stop(
    ui: &mut Ui,
    target: &str,
    process: &HostProcess,
    busy: bool,
    cols: &ActivityColumns,
    row_h: f32,
    draw_bottom_line: bool,
) -> Option<ActivityEvent> {
    let mut event = None;
    let label = if busy {
        format!("Stopping {}…", process.name)
    } else {
        format!("Stop {}?", process.name)
    };
    let (rect, _) = ui.allocate_exact_size(vec2(cols.total_w, row_h + 4.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, theme::RAISED);
    if draw_bottom_line {
        ui.painter().line_segment(
            [
                pos2(rect.left(), rect.bottom()),
                pos2(rect.right(), rect.bottom()),
            ],
            Stroke::new(1.0, theme::LINE),
        );
    }
    let inner = rect.shrink2(vec2(cols.pad, 2.0));
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::right_to_left(Align::Center)),
        |ui| {
            if !busy {
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui
                    .add(Button::new("Stop").kind(Kind::Danger).height(20.0))
                    .on_hover_text(format!(
                        "Asks {} to exit on {target}. Unsaved work in it is lost.",
                        process.name
                    ))
                    .clicked()
                {
                    event = Some(ActivityEvent::Stop);
                }
                if ui
                    .add(Button::new("Cancel").kind(Kind::Ghost).height(20.0))
                    .clicked()
                {
                    event = Some(ActivityEvent::Cancel);
                }
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(RichText::new(label).small()).truncate());
            });
        },
    );
    event
}

fn gpu_block(
    ui: &mut Ui,
    target: &str,
    gpu_index: usize,
    gpu: &Gpu,
    gpu_fans: &[&HostFanControl],
    controls: &mut FanControls<'_>,
) -> Option<HardwareEvent> {
    let right = temp_text(gpu.celsius);
    let color = gpu
        .celsius
        .map(|c| heat_color(c, GPU_HOT))
        .unwrap_or(theme::FAINT);
    let has_visible_fan = gpu_fans.iter().any(|f| has_detected_rpm(f));
    let title = if has_visible_fan {
        short_gpu_display(&gpu.name)
    } else {
        gpu.name.as_str()
    };
    let tip = format!(
        "{}\nGPU utilization, temperature and memory on {target}",
        gpu.name
    );
    let event = headline_with_inline_fans(
        ui,
        title,
        &tip,
        &right,
        color,
        &format!("inline:gpu:{gpu_index}"),
        gpu_fans,
        target,
        controls,
    );
    let memory = match (gpu.memory_used, gpu.memory_total) {
        (Some(used), Some(total)) => format!(
            "{} / {}",
            hardware::format_bytes(used),
            hardware::format_bytes(total)
        ),
        // A Mac's GPU shares the computer's memory, so it has no total.
        (Some(used), None) => hardware::format_bytes(used),
        _ => String::new(),
    };
    figures(ui, &pct(gpu.percent), &memory);
    bar(ui, gpu.percent.map(|p| f32::from(p) / 100.0));
    if let Some(watts) = gpu.watts {
        ui.label(
            RichText::new(hardware::format_watts(watts))
                .small()
                .color(theme::MUTED),
        );
    }
    event
}

/// The full mount, which the row truncates, plus the disk name when there is one.
fn drive_tip(drive: &Drive) -> String {
    if drive.disk.is_empty() || drive.disk.eq_ignore_ascii_case(&drive.mount) {
        drive.mount.clone()
    } else {
        format!("{}\n{}", drive.mount, drive.disk)
    }
}

fn drive_block(ui: &mut Ui, drive: &Drive) {
    let right = drive.celsius.map(|c| format!("{c}°C")).unwrap_or_default();
    let color = drive
        .celsius
        .map(|c| heat_color(c, DRIVE_HOT))
        .unwrap_or(theme::FAINT);
    headline(ui, &drive.mount, &right, color).on_hover_text(drive_tip(drive));
    let disk = if drive.disk.is_empty() || drive.disk.eq_ignore_ascii_case(&drive.mount) {
        String::new()
    } else {
        format!(" · {}", drive.disk)
    };
    ui.label(
        RichText::new(format!(
            "{} / {}{disk}",
            hardware::format_bytes(drive.used),
            hardware::format_bytes(drive.total)
        ))
        .small()
        .color(theme::MUTED),
    );
    bar(ui, ratio(Some(drive.used), Some(drive.total)));
}

fn network(ui: &mut Ui, snap: &Snapshot) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(12.0, 4.0);
        rate(ui, Icon::Down, "Down", snap.net_down);
        rate(ui, Icon::Up, "Up", snap.net_up);
    });
}

fn rate(ui: &mut Ui, icon: Icon, label: &str, bytes_per_second: Option<f64>) {
    let text = bytes_per_second
        .map(traffic::format_rate)
        .unwrap_or_else(|| "–".to_owned());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        widgets::icon(ui, icon, 14.0, theme::FAINT);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.label(RichText::new(label).small().color(theme::MUTED));
            ui.label(RichText::new(text).font(theme::mono(13.0)));
        });
    });
}

fn cpu_detail(snap: &Snapshot) -> String {
    let mut parts = Vec::new();
    if let Some(load) = snap.load_1 {
        parts.push(format!("load {load:.2}"));
    }
    if snap.fan_controls.is_empty()
        && let Some(fans) = fan_line(&snap.fans)
    {
        parts.push(fans);
    }
    parts.join(" · ")
}

fn clock_or_empty(snap: &Snapshot) -> String {
    snap.cpu_ghz.map(hardware::format_clock).unwrap_or_default()
}

fn fan_line(fans: &[Fan]) -> Option<String> {
    match fans {
        [] => None,
        [one] => Some(format!("{} {} rpm", one.label, one.rpm)),
        [a, b] => Some(format!("{} {} · {} {}", a.label, a.rpm, b.label, b.rpm)),
        many => {
            let min = many.iter().map(|fan| fan.rpm).min()?;
            let max = many.iter().map(|fan| fan.rpm).max()?;
            Some(format!("Fans {min}–{max} rpm"))
        }
    }
}

fn headline(ui: &mut Ui, title: &str, right: &str, right_color: Color32) -> egui::Response {
    ui.horizontal(|ui| {
        ui.set_width(ui.available_width());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if !right.is_empty() {
                ui.label(
                    RichText::new(right)
                        .font(theme::mono(12.0))
                        .color(right_color),
                );
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                let title = RichText::new(title).font(theme::semibold(13.0));
                ui.add(egui::Label::new(title).truncate())
            })
            .inner
        })
        .inner
    })
    .inner
}

fn figures(ui: &mut Ui, left: &str, right: &str) {
    ui.horizontal(|ui| {
        ui.set_width(ui.available_width());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if !right.is_empty() {
                ui.label(
                    RichText::new(right)
                        .font(theme::mono(12.0))
                        .color(theme::MUTED),
                );
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(left)
                            .font(theme::mono(12.5))
                            .color(theme::TEXT),
                    )
                    .truncate(),
                );
            });
        });
    });
}

fn bar(ui: &mut Ui, fraction: Option<f32>) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(3), theme::LINE);
    let Some(fraction) = fraction.filter(|f| f.is_finite() && *f > 0.0) else {
        return;
    };
    let fraction = fraction.clamp(0.0, 1.0);
    let mut done = rect;
    done.set_width((rect.width() * fraction).max(2.0));
    let pct = (fraction * 100.0) as u8;
    let color = match pct {
        0..75 => theme::GREEN,
        75..90 => theme::AMBER,
        _ => theme::RED,
    };
    painter.rect_filled(done, CornerRadius::same(3), color);
}

fn section_gap(ui: &mut Ui) {
    ui.add_space(8.0);
}

fn heat_color(celsius: u8, hot: u8) -> Color32 {
    if celsius >= hot.saturating_add(10) {
        theme::RED
    } else if celsius >= hot {
        theme::AMBER
    } else {
        theme::MUTED
    }
}

fn temp_text(celsius: Option<u8>) -> String {
    celsius
        .map(|c| format!("{c}°C"))
        .unwrap_or_else(|| "–".to_owned())
}

fn pct(value: Option<u8>) -> String {
    value.map_or_else(|| "–".to_owned(), |p| format!("{p}%"))
}

/// Process CPU share in the Activity spreadsheet's CPU column (`0.1%` precision).
fn activity_cpu(tenths: Option<u16>) -> String {
    crate::activity::format_cpu_tenths(tenths)
}

fn pair(used: Option<u64>, total: Option<u64>) -> String {
    match (used, total) {
        (Some(used), Some(total)) => {
            format!(
                "{} / {}",
                hardware::format_bytes(used),
                hardware::format_bytes(total)
            )
        }
        _ => "–".to_owned(),
    }
}

fn ratio(used: Option<u64>, total: Option<u64>) -> Option<f32> {
    match (used, total) {
        (Some(used), Some(total)) if total > 0 => Some(used as f32 / total as f32),
        _ => None,
    }
}

fn ratio_pct(used: Option<u64>, total: Option<u64>) -> Option<u8> {
    ratio(used, total).map(|fraction| (fraction * 100.0).round().clamp(0.0, 100.0) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive(mount: &str, disk: &str) -> Drive {
        Drive {
            mount: mount.into(),
            disk: disk.into(),
            used: 0,
            total: 1,
            celsius: None,
        }
    }

    #[test]
    fn activity_stays_on_screen_when_the_readings_overflow() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let snap = hardware::Snapshot {
            cpu_percent: Some(12),
            cpu_celsius: Some(40),
            memory_used: Some(4 << 30),
            memory_total: Some(16 << 30),
            drives: (0..8)
                .map(|i| Drive {
                    mount: format!("/disk{i}"),
                    disk: format!("Disk {i}"),
                    used: 1,
                    total: 2,
                    celsius: None,
                })
                .collect(),
            power_watts: Some(40.0),
            processes: (0..8)
                .map(|i| HostProcess {
                    pid: i,
                    name: format!("proc{i}"),
                    cpu_percent: Some(3),
                    memory: 1 << 20,
                    own: false,
                })
                .collect(),
            ..hardware::Snapshot::default()
        };
        let (load, hardware, activity, fans, activity_precision) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
            activity_precision,
            jobs: crate::proto::HostJobs::default(),
        };
        let controls = ActivityControls {
            confirm: None,
            busy: false,
            error: None,
        };
        let texts_at = |height: f32| {
            let mut drafts = HashMap::new();
            let mut fan_controls = FanControls {
                busy: false,
                error: None,
                drafts: &mut drafts,
            };
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(332.0, height),
                    )),
                    ..Default::default()
                },
                |ui| {
                    show(
                        ui,
                        "room-pc",
                        Some(&reading),
                        true,
                        &controls,
                        &mut fan_controls,
                    );
                },
            );
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some((text.pos, text.galley.job.text.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let at = |texts: &[(egui::Pos2, String)], label: &str| {
            texts
                .iter()
                .find(|(_, text)| text == label)
                .map(|(pos, _)| *pos)
        };

        // A tall column keeps Power and Activity.
        let tall = texts_at(980.0);
        let power = at(&tall, "Power").expect("Power missing");
        let activity = at(&tall, "Activity").expect("Activity missing");
        assert!(power.y < activity.y, "Power should stay above Activity");
        assert!(activity.y < 980.0, "Activity below the tall column");

        // A short column still shows Activity. The lower readings may be cut off.
        let short = texts_at(360.0);
        let activity = at(&short, "Activity").expect("Activity missing on a short column");
        assert!(
            activity.y + 18.0 < 360.0,
            "Activity fell off the short column: {activity:?}"
        );
        let cpu = at(&short, "CPU").expect("CPU missing");
        assert!(cpu.y < activity.y, "CPU should stay above Activity");
        assert!(
            short.iter().any(|(_, text)| text == "3.0%"),
            "Activity rows should show tenths-of-a-percent CPU share: {short:?}"
        );
        assert!(
            short.iter().any(|(_, text)| text == "Process")
                && short.iter().any(|(_, text)| text == "Memory"),
            "Activity spreadsheet should render column headers: {short:?}"
        );

        // Near-full readings used to leave a sliver that clipped the second
        // process mid-row. The reserve must keep two full names on screen.
        let tight = texts_at(520.0);
        let names: Vec<_> = tight
            .iter()
            .filter_map(|(_, text)| text.strip_prefix("proc"))
            .collect();
        assert!(
            names.len() >= 2,
            "Activity should keep at least two process rows, got {tight:?}"
        );
    }

    #[test]
    fn empty_hardware_waits_instead_of_claiming_not_hosting() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let controls = ActivityControls {
            confirm: None,
            busy: false,
            error: None,
        };
        let texts = |expecting: bool| {
            let mut drafts = HashMap::new();
            let mut fan_controls = FanControls {
                busy: false,
                error: None,
                drafts: &mut drafts,
            };
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(332.0, 240.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    show(ui, "room-pc", None, expecting, &controls, &mut fan_controls);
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
                .collect::<Vec<_>>()
        };
        let waiting = texts(true);
        assert!(
            waiting
                .iter()
                .any(|text| text.contains("Waiting for the first reading from room-pc")),
            "expecting a host should wait, not blame hosting; got {waiting:?}"
        );
        assert!(
            !waiting.iter().any(|text| text.contains("isn't hosting")),
            "got {waiting:?}"
        );
        let idle = texts(false);
        assert!(
            idle.iter()
                .any(|text| text.contains("isn't hosting, so its hardware can't be shown")),
            "a computer that is not hosting should still say so; got {idle:?}"
        );
    }

    #[test]
    fn activity_memory_column_keeps_a_fixed_right_edge() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let snap = hardware::Snapshot {
            processes: vec![
                HostProcess {
                    pid: 1,
                    name: "big".into(),
                    cpu_percent: Some(1),
                    memory: 5900 << 20,
                    own: false,
                },
                HostProcess {
                    pid: 2,
                    name: "small".into(),
                    cpu_percent: Some(1),
                    memory: 136 << 20,
                    own: false,
                },
            ],
            ..hardware::Snapshot::default()
        };
        let (load, hardware, activity, fans, activity_precision) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
            activity_precision,
            jobs: crate::proto::HostJobs::default(),
        };
        let controls = ActivityControls {
            confirm: None,
            busy: false,
            error: None,
        };
        let mut drafts = HashMap::new();
        let mut fan_controls = FanControls {
            busy: false,
            error: None,
            drafts: &mut drafts,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(332.0, 640.0),
                )),
                ..Default::default()
            },
            |ui| {
                show(
                    ui,
                    "room-pc",
                    Some(&reading),
                    true,
                    &controls,
                    &mut fan_controls,
                );
            },
        );
        output.textures_delta.clear();
        let mems: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text)
                    if text.galley.job.text.ends_with(" MB")
                        || text.galley.job.text.ends_with(" GB") =>
                {
                    Some(text.pos.x + text.galley.size().x)
                }
                _ => None,
            })
            .collect();
        assert_eq!(mems.len(), 2, "expected both memory labels");
        assert!(
            (mems[0] - mems[1]).abs() <= 1.0,
            "memory column right edges should match: {mems:?}"
        );
    }

    #[test]
    fn activity_cpu_column_keeps_a_fixed_right_edge() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let snap = hardware::Snapshot {
            processes: vec![
                HostProcess {
                    pid: 1,
                    name: "busy".into(),
                    cpu_percent: Some(66),
                    memory: 1 << 20,
                    own: false,
                },
                HostProcess {
                    pid: 2,
                    name: "idle".into(),
                    cpu_percent: Some(1),
                    memory: 1 << 20,
                    own: false,
                },
            ],
            ..hardware::Snapshot::default()
        };
        let (load, hardware, activity, fans, activity_precision) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
            activity_precision,
            jobs: crate::proto::HostJobs::default(),
        };
        let controls = ActivityControls {
            confirm: None,
            busy: false,
            error: None,
        };
        let mut drafts = HashMap::new();
        let mut fan_controls = FanControls {
            busy: false,
            error: None,
            drafts: &mut drafts,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(332.0, 640.0),
                )),
                ..Default::default()
            },
            |ui| {
                show(
                    ui,
                    "room-pc",
                    Some(&reading),
                    true,
                    &controls,
                    &mut fan_controls,
                );
            },
        );
        output.textures_delta.clear();
        let cpus: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text)
                    if text.galley.job.text == "66.0%" || text.galley.job.text == "1.0%" =>
                {
                    Some(text.pos.x + text.galley.size().x)
                }
                _ => None,
            })
            .collect();
        assert_eq!(cpus.len(), 2, "expected both CPU labels, shapes vary");
        assert!(
            (cpus[0] - cpus[1]).abs() <= 1.0,
            "CPU column right edges should match: {cpus:?}"
        );
        // Spreadsheet grid lines should be painted as line segments.
        let line_segments = output
            .shapes
            .iter()
            .filter(|shape| matches!(&shape.shape, egui::Shape::LineSegment { .. }))
            .count();
        assert!(
            line_segments >= 6,
            "expected spreadsheet grid line segments, got {line_segments}"
        );
    }

    #[test]
    fn activity_row_truncates_a_long_name_instead_of_covering_cpu() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let long = "EAAntiCheat.GameServiceLauncher";
        let snap = hardware::Snapshot {
            processes: vec![HostProcess {
                pid: 42,
                name: long.into(),
                cpu_percent: Some(1),
                memory: 329 << 20,
                own: false,
            }],
            ..hardware::Snapshot::default()
        };
        let (load, hardware, activity, fans, activity_precision) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
            activity_precision,
            jobs: crate::proto::HostJobs::default(),
        };
        let controls = ActivityControls {
            confirm: None,
            busy: false,
            error: None,
        };
        let mut drafts = HashMap::new();
        let mut fan_controls = FanControls {
            busy: false,
            error: None,
            drafts: &mut drafts,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(332.0, 640.0),
                )),
                ..Default::default()
            },
            |ui| {
                show(
                    ui,
                    "room-pc",
                    Some(&reading),
                    true,
                    &controls,
                    &mut fan_controls,
                );
            },
        );
        output.textures_delta.clear();
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => {
                    Some((text.pos, text.galley.size(), text.galley.job.text.clone()))
                }
                _ => None,
            })
            .collect();
        let cpu = texts
            .iter()
            .find(|(_, _, text)| text == "1.0%")
            .expect("CPU share missing");
        let name = texts
            .iter()
            .find(|(_, _, text)| text.starts_with("EAAntiCheat"))
            .expect("process name missing");
        let name_right = name.0.x + name.1.x;
        assert!(
            name_right <= cpu.0.x + 1.0,
            "long name galley overlaps CPU: name_right={name_right} cpu.x={} texts={texts:?}",
            cpu.0.x
        );
    }

    #[test]
    fn confirm_stop_truncates_a_long_name_instead_of_covering_actions() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let long = "EAAntiCheat.GameServiceLauncher";
        let snap = hardware::Snapshot {
            processes: vec![HostProcess {
                pid: 42,
                name: long.into(),
                cpu_percent: Some(1),
                memory: 329 << 20,
                own: false,
            }],
            ..hardware::Snapshot::default()
        };
        let (load, hardware, activity, fans, activity_precision) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
            activity_precision,
            jobs: crate::proto::HostJobs::default(),
        };
        let controls = ActivityControls {
            confirm: Some((42, long.into())),
            busy: false,
            error: None,
        };
        let mut drafts = HashMap::new();
        let mut fan_controls = FanControls {
            busy: false,
            error: None,
            drafts: &mut drafts,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(332.0, 640.0),
                )),
                ..Default::default()
            },
            |ui| {
                show(
                    ui,
                    "room-pc",
                    Some(&reading),
                    true,
                    &controls,
                    &mut fan_controls,
                );
            },
        );
        output.textures_delta.clear();
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => {
                    Some((text.pos, text.galley.size(), text.galley.job.text.clone()))
                }
                _ => None,
            })
            .collect();
        let cancel = texts
            .iter()
            .find(|(_, _, text)| text == "Cancel")
            .expect("Cancel missing");
        let ask = texts
            .iter()
            .find(|(_, _, text)| text.starts_with("Stop EAAntiCheat"))
            .expect("confirm label missing");
        assert!(
            ask.0.x + ask.1.x <= cancel.0.x + 1.0,
            "confirm label overlaps Cancel: ask={ask:?} cancel={cancel:?} texts={texts:?}"
        );
    }

    #[test]
    fn drive_tip_keeps_the_full_mount_and_disk() {
        assert_eq!(drive_tip(&drive(r"C:\", "")), r"C:\");
        assert_eq!(
            drive_tip(&drive(r"C:\Users\me\Documents", "Samsung SSD")),
            "C:\\Users\\me\\Documents\nSamsung SSD"
        );
    }

    #[test]
    fn fans_section_shows_controllable_fans_and_global_actions() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let snap = hardware::Snapshot {
            cpu_celsius: Some(58),
            gpus: vec![Gpu {
                name: "NVIDIA GeForce RTX 3060".into(),
                percent: Some(0),
                celsius: Some(53),
                memory_used: Some(661 << 20),
                memory_total: Some(12 << 30),
                watts: Some(13.3),
            }],
            fan_controls: vec![
                HostFanControl {
                    id: "hwmon:nct6775:0:pwm1".into(),
                    label: "CPU Fan".into(),
                    rpm: Some(1450),
                    percent: Some(55),
                    target_percent: Some(55),
                    min_rpm: None,
                    max_rpm: None,
                    mode: FanMode::Manual,
                    controllable: true,
                },
                HostFanControl {
                    id: "nvml:0:0".into(),
                    label: "RTX 3060 Fan 1".into(),
                    rpm: Some(1200),
                    percent: Some(40),
                    target_percent: None,
                    min_rpm: None,
                    max_rpm: None,
                    mode: FanMode::Auto,
                    controllable: true,
                },
                HostFanControl {
                    id: "hwmon:nct6775:0:pwm2".into(),
                    label: "Case Fan 1".into(),
                    rpm: Some(850),
                    percent: Some(35),
                    target_percent: None,
                    min_rpm: None,
                    max_rpm: None,
                    mode: FanMode::Auto,
                    controllable: true,
                },
            ],
            ..hardware::Snapshot::default()
        };
        let (load, hardware, activity, fans, activity_precision) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
            activity_precision,
            jobs: crate::proto::HostJobs::default(),
        };
        let controls = ActivityControls {
            confirm: None,
            busy: false,
            error: None,
        };
        let mut drafts = HashMap::new();
        let mut fan_controls = FanControls {
            busy: false,
            error: None,
            drafts: &mut drafts,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(332.0, 900.0),
                )),
                ..Default::default()
            },
            |ui| {
                show(
                    ui,
                    "room-pc",
                    Some(&reading),
                    true,
                    &controls,
                    &mut fan_controls,
                );
            },
        );
        output.textures_delta.clear();
        let positioned: Vec<(egui::Pos2, String)> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some((text.pos, text.galley.job.text.clone())),
                _ => None,
            })
            .collect();
        let texts: Vec<&str> = positioned.iter().map(|(_, t)| t.as_str()).collect();

        // CPU inline slider sits on the same row as "CPU" and "58°C".
        let cpu_y = positioned
            .iter()
            .find(|(_, t)| t == "CPU")
            .expect("CPU heading")
            .0
            .y;
        let cpu_pct_y = positioned
            .iter()
            .find(|(_, t)| t == "55%")
            .expect("CPU inline fan readout")
            .0
            .y;
        assert!(
            (cpu_y - cpu_pct_y).abs() < 12.0,
            "CPU fan control should sit inline on CPU header row: cpu_y={cpu_y} cpu_pct_y={cpu_pct_y}"
        );

        // GPU inline slider sits on the same row as "RTX 3060" and "53°C".
        let gpu_y = positioned
            .iter()
            .find(|(_, t)| t == "RTX 3060")
            .expect("shortened GPU heading")
            .0
            .y;
        let gpu_rpm_y = positioned
            .iter()
            .find(|(_, t)| t == "1200")
            .expect("GPU inline fan readout")
            .0
            .y;
        assert!(
            (gpu_y - gpu_rpm_y).abs() < 12.0,
            "GPU fan control should sit inline on GPU header row: gpu_y={gpu_y} gpu_rpm_y={gpu_rpm_y}"
        );

        // Case fans appear below Activity in the Case Fans section with All Auto / All Max.
        let activity_y = positioned
            .iter()
            .find(|(_, t)| t == "Activity")
            .expect("Activity heading")
            .0
            .y;
        let case_fans_y = positioned
            .iter()
            .find(|(_, t)| t == "Case Fans")
            .expect("Case Fans heading")
            .0
            .y;
        assert!(
            case_fans_y > activity_y,
            "Case Fans should sit below Activity: activity_y={activity_y} case_fans_y={case_fans_y}"
        );
        assert!(texts.contains(&"All Auto"), "got {texts:?}");
        assert!(texts.contains(&"All Max"), "got {texts:?}");
        assert!(texts.contains(&"Case Fan 1"), "got {texts:?}");
        assert!(texts.contains(&"850 rpm · 35% · Auto"), "got {texts:?}");
    }

    #[test]
    fn fan_sliders_stay_hidden_when_no_rpm_is_detected() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let snap = hardware::Snapshot {
            cpu_celsius: Some(45),
            gpus: vec![Gpu {
                name: "NVIDIA GeForce RTX 3060".into(),
                percent: Some(0),
                celsius: Some(40),
                memory_used: Some(512 << 20),
                memory_total: Some(12 << 30),
                watts: Some(12.0),
            }],
            fan_controls: vec![
                HostFanControl {
                    id: "hwmon:nct6775:0:pwm1".into(),
                    label: "CPU Fan".into(),
                    rpm: Some(0),
                    percent: Some(30),
                    target_percent: None,
                    min_rpm: None,
                    max_rpm: None,
                    mode: FanMode::Auto,
                    controllable: true,
                },
                HostFanControl {
                    id: "nvml:0:0".into(),
                    label: "RTX 3060 Fan 1".into(),
                    rpm: None,
                    percent: Some(0),
                    target_percent: None,
                    min_rpm: None,
                    max_rpm: None,
                    mode: FanMode::Auto,
                    controllable: true,
                },
                HostFanControl {
                    id: "hwmon:nct6775:0:pwm2".into(),
                    label: "Case Fan 1".into(),
                    rpm: None,
                    percent: Some(40),
                    target_percent: None,
                    min_rpm: None,
                    max_rpm: None,
                    mode: FanMode::Auto,
                    controllable: true,
                },
            ],
            ..hardware::Snapshot::default()
        };
        let (load, hardware, activity, fans, activity_precision) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
            activity_precision,
            jobs: crate::proto::HostJobs::default(),
        };
        let controls = ActivityControls {
            confirm: None,
            busy: false,
            error: None,
        };
        let mut drafts = HashMap::new();
        let mut fan_controls = FanControls {
            busy: false,
            error: None,
            drafts: &mut drafts,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(332.0, 900.0),
                )),
                ..Default::default()
            },
            |ui| {
                show(
                    ui,
                    "room-pc",
                    Some(&reading),
                    true,
                    &controls,
                    &mut fan_controls,
                );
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
            !texts
                .iter()
                .any(|t| t == "Auto" || t == "Max" || t == "All Auto" || t == "All Max"),
            "no fan controls should appear without detected RPM: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "NVIDIA GeForce RTX 3060"),
            "GPU title should stay full when no inline fan is shown: {texts:?}"
        );
    }

    #[test]
    fn hardware_right_panel_width_stays_stable_across_frames() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let snap = hardware::Snapshot {
            cpu_percent: Some(8),
            cpu_celsius: Some(66),
            cpu_ghz: Some(2.37),
            memory_used: Some(7 << 30),
            memory_total: Some(16 << 30),
            gpus: vec![Gpu {
                name: "Intel(R) Arc(TM) Graphics".into(),
                percent: Some(2),
                celsius: None,
                memory_used: Some(821 << 20),
                memory_total: Some(8 << 30),
                watts: None,
            }],
            drives: vec![Drive {
                mount: "C:".into(),
                disk: "C:".into(),
                used: 344 << 30,
                total: 476 << 30,
                celsius: Some(34),
            }],
            net_down: Some(23_000.0),
            net_up: Some(2_300_000.0),
            power_watts: Some(23.9),
            power_note: "Whole PC · estimate".into(),
            processes: vec![
                HostProcess {
                    pid: 1,
                    name: "Taskmgr".into(),
                    cpu_percent: Some(0),
                    memory: 101 << 20,
                    own: false,
                },
                HostProcess {
                    pid: 2,
                    name: "computer-link".into(),
                    cpu_percent: Some(0),
                    memory: 119 << 20,
                    own: true,
                },
            ],
            fan_controls: vec![
                HostFanControl {
                    id: "hwmon:cpu".into(),
                    label: "CPU Fan".into(),
                    rpm: Some(1683),
                    percent: Some(50),
                    min_rpm: Some(500),
                    max_rpm: Some(2500),
                    controllable: false,
                    mode: FanMode::Auto,
                    target_percent: None,
                },
                HostFanControl {
                    id: "nvml:0:0".into(),
                    label: "GPU Fan".into(),
                    rpm: Some(1282),
                    percent: Some(40),
                    min_rpm: Some(0),
                    max_rpm: Some(3000),
                    controllable: true,
                    mode: FanMode::Auto,
                    target_percent: None,
                },
                HostFanControl {
                    id: "hwmon:case1".into(),
                    label: "Case Fan 1".into(),
                    rpm: Some(1368),
                    percent: Some(60),
                    min_rpm: Some(400),
                    max_rpm: Some(2000),
                    controllable: true,
                    mode: FanMode::Manual,
                    target_percent: Some(60),
                },
            ],
            ..hardware::Snapshot::default()
        };
        let (load, hardware, activity, fans, activity_precision) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
            activity_precision,
            jobs: crate::proto::HostJobs::default(),
        };
        let controls = ActivityControls {
            confirm: None,
            busy: false,
            error: None,
        };
        let mut drafts = HashMap::new();
        let mut widths = Vec::new();
        for _ in 0..10 {
            let mut fan_controls = FanControls {
                busy: false,
                error: None,
                drafts: &mut drafts,
            };
            let mut panel_w = 0.0;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(1400.0, 900.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let width = ui.available_width();
                        let widest = width - 360.0;
                        let resp = egui::Panel::right("hardware_dashboard")
                            .resizable(widest > 264.0 + 8.0)
                            .default_size(296.0_f32.min(widest))
                            .size_range(264.0..=widest)
                            .frame(egui::Frame::new().outer_margin(Margin {
                                left: 10,
                                ..Margin::ZERO
                            }))
                            .show(ui, |ui| {
                                show(
                                    ui,
                                    "rbn",
                                    Some(&reading),
                                    true,
                                    &controls,
                                    &mut fan_controls,
                                );
                            });
                        panel_w = resp.response.rect.width();
                    });
                },
            );
            output.textures_delta.clear();
            widths.push(panel_w);
        }
        assert!(
            (widths.last().unwrap() - widths[0]).abs() < 1.0,
            "hardware right panel expanded across frames: {widths:?}"
        );
    }

    #[test]
    fn hardware_panel_stays_stable_with_long_gpu_drive_and_fan_names() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let snap = hardware::Snapshot {
            cpu_percent: Some(42),
            cpu_celsius: Some(59),
            cpu_ghz: Some(4.85),
            memory_used: Some(12 << 30),
            memory_total: Some(16 << 30),
            uptime_secs: Some(5400),
            net_down: Some(1024.0 * 1024.0 * 1024.0),
            net_up: Some(512.0 * 1024.0 * 1024.0),
            gpus: vec![hardware::Gpu {
                name: "NVIDIA GeForce RTX 3060 Laptop GPU".into(),
                percent: Some(68),
                celsius: Some(64),
                memory_used: Some(4 << 30),
                memory_total: Some(12 << 30),
                watts: Some(115.0),
            }],
            drives: vec![hardware::Drive {
                mount: "/mnt/sata-ssd/media-and-backups-volume".into(),
                disk: "nvme0n1p2".into(),
                used: 820 << 30,
                total: 915 << 30,
                celsius: Some(41),
            }],
            processes: vec![HostProcess {
                pid: 4242,
                name: "very-long-application-process-name.exe".into(),
                cpu_percent: Some(18),
                memory: 2450 << 20,
                own: false,
            }],
            fan_controls: vec![
                HostFanControl {
                    id: "nvml:0:0".into(),
                    label: "NVIDIA GeForce RTX 3060 Fan 1".into(),
                    rpm: Some(1820),
                    percent: Some(55),
                    min_rpm: Some(0),
                    max_rpm: Some(3000),
                    controllable: true,
                    mode: FanMode::Auto,
                    target_percent: None,
                },
                HostFanControl {
                    id: "hwmon:case1".into(),
                    label: "Front Intake Radiator Fan Controller #1".into(),
                    rpm: Some(1150),
                    percent: Some(65),
                    min_rpm: Some(400),
                    max_rpm: Some(2000),
                    controllable: true,
                    mode: FanMode::Manual,
                    target_percent: Some(65),
                },
            ],
            ..hardware::Snapshot::default()
        };
        let (load, hardware, activity, fans, activity_precision) = snap.to_host();
        let reading = load::Reading {
            load,
            hardware,
            activity,
            fans,
            activity_precision,
            jobs: crate::proto::HostJobs::default(),
        };
        let controls = ActivityControls {
            confirm: None,
            busy: false,
            error: None,
        };
        let mut drafts = HashMap::new();
        let mut widths = Vec::new();
        for _ in 0..10 {
            let mut fan_controls = FanControls {
                busy: false,
                error: None,
                drafts: &mut drafts,
            };
            let mut panel_w = 0.0;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(1280.0, 720.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let width = ui.available_width();
                        let widest = (width - 420.0 - 10.0).min(width * 0.45).max(264.0);
                        let resp = egui::Panel::right("hardware_dashboard")
                            .resizable(widest > 264.0 + 8.0)
                            .default_size(296.0_f32.min(widest))
                            .size_range(264.0..=widest)
                            .frame(egui::Frame::new().outer_margin(Margin {
                                left: 10,
                                ..Margin::ZERO
                            }))
                            .show(ui, |ui| {
                                show(
                                    ui,
                                    "wong2014-ms-7d14",
                                    Some(&reading),
                                    true,
                                    &controls,
                                    &mut fan_controls,
                                );
                            });
                        panel_w = resp.response.rect.width();
                    });
                },
            );
            output.textures_delta.clear();
            widths.push(panel_w);
        }
        assert!(
            (widths.last().unwrap() - widths[0]).abs() < 1.0,
            "hardware panel expanded with long names: {widths:?}"
        );
        assert!(
            *widths.last().unwrap() <= 310.0,
            "hardware panel should stay near default 296px, got {:?}",
            widths.last()
        );
    }
}
