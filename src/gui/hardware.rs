//! The right-hand hardware dashboard for the selected computer.

use std::collections::HashMap;

use eframe::egui::{self, Align, Color32, CornerRadius, Layout, Margin, RichText, Sense, Ui, vec2};

use super::theme;
use super::widgets::{self, Button, Icon, Kind};
use crate::hardware::{self, Drive, Fan, Gpu, Snapshot};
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
        id: Option<String>,
        target: FanTarget,
    },
}

/// Room kept under the readings so Activity stays on screen and its list can scroll.
const ACTIVITY_RESERVE: f32 = 96.0;

const CPU_HOT: u8 = 85;
const GPU_HOT: u8 = 83;
const DRIVE_HOT: u8 = 70;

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
        )
    });
    let height = ui.available_height();
    widgets::card(ui, Some(height), |ui| {
        let uptime = snap
            .as_ref()
            .and_then(|snap| snap.uptime_secs.map(hardware::format_uptime));
        widgets::card_header(
            ui,
            Some(Icon::Monitor),
            "Hardware",
            |ui| {
                let label = if let Some(uptime) = &uptime {
                    uptime.as_str()
                } else if expecting || reading.is_some() {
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
                match snap.as_ref() {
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
    // Always leave a strip for Activity so a near-full readings column cannot
    // crush the process list into a clipped half-row; the scroll area still
    // shrinks when the readings are shorter than the cap, and wheel-scrolls
    // with a bottom fade when they overflow.
    let available = ui.available_height();
    let reserve = ACTIVITY_RESERVE.min(available);
    let cap = (available - reserve).max(0.0);
    let mut fan_event = None;
    let output = egui::ScrollArea::vertical()
        .id_salt("hardware_readings")
        .auto_shrink([false, true])
        .max_height(cap)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            fan_event = readings(ui, target, snap, fans);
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
    let activity_event =
        activity_section(ui, target, &snap.processes, activity).map(HardwareEvent::Activity);
    fan_event.or(activity_event)
}

fn readings(
    ui: &mut Ui,
    target: &str,
    snap: &Snapshot,
    fans: &mut FanControls<'_>,
) -> Option<HardwareEvent> {
    let cpu_right = temp_text(snap.cpu_celsius);
    let cpu_color = snap
        .cpu_celsius
        .map(|c| heat_color(c, CPU_HOT))
        .unwrap_or(theme::FAINT);
    headline(ui, "CPU", &cpu_right, cpu_color).on_hover_text(format!(
        "Usage across all cores and the package temperature on {target}"
    ));
    figures(ui, &pct(snap.cpu_percent), &clock_or_empty(snap));
    bar(ui, snap.cpu_percent.map(|p| f32::from(p) / 100.0));
    let detail = cpu_detail(snap);
    if !detail.is_empty() {
        ui.label(RichText::new(detail).small().color(theme::MUTED));
    }

    for gpu in &snap.gpus {
        section_gap(ui);
        gpu_block(ui, target, gpu);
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

    fans_section(ui, target, snap, fans)
}

fn fans_section(
    ui: &mut Ui,
    target: &str,
    snap: &Snapshot,
    controls: &mut FanControls<'_>,
) -> Option<HardwareEvent> {
    if snap.fan_controls.is_empty() && snap.fans.is_empty() {
        return None;
    }
    let mut event = None;
    section_gap(ui);
    let any_controllable = snap.fan_controls.iter().any(|fan| fan.controllable);
    ui.horizontal(|ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new("Fans").font(theme::semibold(13.0)))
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
                        id: None,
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
                        id: None,
                        target: FanTarget::Auto,
                    });
                }
            });
        }
    });
    if let Some(error) = controls.error {
        ui.add(egui::Label::new(RichText::new(error).small().color(theme::RED)).wrap());
    }
    if !snap.fan_controls.is_empty() {
        for fan in &snap.fan_controls {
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
    if !fan.controllable {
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
                id: Some(fan.id.clone()),
                target: FanTarget::Auto,
            });
        }

        let max_kind = if fan.mode == FanMode::Full {
            Kind::Outline
        } else {
            Kind::Ghost
        };
        let slider_w = (ui.available_width() - 52.0).max(60.0);
        ui.scope(|ui| {
            ui.spacing_mut().slider_width = slider_w;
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
                    id: Some(fan.id.clone()),
                    target: FanTarget::Percent(value),
                });
            }
        });

        if ui
            .add_enabled(
                !controls.busy,
                Button::new("Max").kind(max_kind).height(22.0),
            )
            .on_hover_text(format!("Set {} to 100%", fan.label))
            .clicked()
        {
            controls.drafts.remove(&fan.id);
            event = Some(HardwareEvent::Fan {
                id: Some(fan.id.clone()),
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

fn activity_section(
    ui: &mut Ui,
    target: &str,
    processes: &[HostProcess],
    controls: &ActivityControls,
) -> Option<ActivityEvent> {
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
    let remaining = ui.available_height().max(0.0);
    egui::ScrollArea::vertical()
        .id_salt("hardware_activity")
        .auto_shrink([false, true])
        .max_height(remaining)
        // Same as the readings strip: wheel-scroll only, so the bar does not
        // sit on top of Stop.
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let mem_w = widgets::text_width(ui, "999.9 GB", theme::regular(11.5)).ceil();
            let cpu_w = widgets::text_width(ui, "100% CPU", theme::mono(12.0)).ceil();
            let mut event = None;
            for process in processes {
                ui.add_space(4.0);
                if let Some(clicked) = activity_row(ui, target, process, controls, mem_w, cpu_w) {
                    event = Some(clicked);
                }
            }
            event
        })
        .inner
}

fn activity_row(
    ui: &mut Ui,
    target: &str,
    process: &HostProcess,
    controls: &ActivityControls,
    mem_w: f32,
    cpu_w: f32,
) -> Option<ActivityEvent> {
    if controls
        .confirm
        .as_ref()
        .is_some_and(|(pid, _)| *pid == process.pid)
    {
        return confirm_stop(ui, target, process, controls.busy);
    }
    let mut event = None;
    // Same shape as the transfer queue row: metrics from the right, then a
    // nested left-to-right name that only gets the leftover and can truncate.
    ui.horizontal(|ui| {
        ui.set_width(ui.available_width());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if !process.own {
                let stop = Button::new("Stop").kind(Kind::Ghost).height(22.0);
                if ui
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
            // Fixed slots so "136 MB" / "5.9 GB" and "9% CPU" / "100% CPU"
            // keep shared columns instead of shoving Stop sideways on every row.
            let mem = hardware::format_bytes(process.memory);
            let (mem_rect, mem_response) =
                ui.allocate_exact_size(vec2(mem_w, 18.0), Sense::hover());
            mem_response.on_hover_text(format!("Memory in use by {} on {target}", process.name));
            let mem_galley = ui
                .painter()
                .layout_no_wrap(mem, theme::regular(11.5), theme::MUTED);
            let mem_pos = egui::pos2(
                mem_rect.right() - mem_galley.size().x,
                mem_rect.center().y - mem_galley.size().y / 2.0,
            );
            ui.painter().galley(mem_pos, mem_galley, theme::MUTED);
            let cpu = activity_cpu(process.cpu_percent);
            let (cpu_rect, response) = ui.allocate_exact_size(vec2(cpu_w, 18.0), Sense::hover());
            response.on_hover_text(format!(
                "Share of the whole computer's CPU used by {} on {target}",
                process.name
            ));
            let galley = ui
                .painter()
                .layout_no_wrap(cpu, theme::mono(12.0), theme::TEXT);
            let pos = egui::pos2(
                cpu_rect.right() - galley.size().x,
                cpu_rect.center().y - galley.size().y / 2.0,
            );
            ui.painter().galley(pos, galley, theme::TEXT);
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(RichText::new(&process.name)).truncate())
                    .on_hover_text(format!("{} · pid {}", process.name, process.pid));
            });
        });
    });
    event
}

fn confirm_stop(
    ui: &mut Ui,
    target: &str,
    process: &HostProcess,
    busy: bool,
) -> Option<ActivityEvent> {
    let mut event = None;
    let label = if busy {
        format!("Stopping {}…", process.name)
    } else {
        format!("Stop {}?", process.name)
    };
    ui.horizontal(|ui| {
        ui.set_width(ui.available_width());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if !busy {
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui
                    .add(Button::new("Stop").kind(Kind::Danger).height(22.0))
                    .on_hover_text(format!(
                        "Asks {} to exit on {target}. Unsaved work in it is lost.",
                        process.name
                    ))
                    .clicked()
                {
                    event = Some(ActivityEvent::Stop);
                }
                if ui
                    .add(Button::new("Cancel").kind(Kind::Ghost).height(22.0))
                    .clicked()
                {
                    event = Some(ActivityEvent::Cancel);
                }
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(RichText::new(label).small()).truncate());
            });
        });
    });
    event
}

fn gpu_block(ui: &mut Ui, target: &str, gpu: &Gpu) {
    let right = temp_text(gpu.celsius);
    let color = gpu
        .celsius
        .map(|c| heat_color(c, GPU_HOT))
        .unwrap_or(theme::FAINT);
    headline(ui, &gpu.name, &right, color).on_hover_text(format!(
        "GPU utilization, temperature and memory on {target}"
    ));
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
}

/// The full mount, which the row truncates, plus the disk name when there is one.
fn drive_tip(drive: &Drive) -> String {
    if drive.disk.is_empty() {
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
    let disk = if drive.disk.is_empty() {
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
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 16.0;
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
        let title = RichText::new(title).font(theme::semibold(13.0));
        let response = ui.add(egui::Label::new(title).truncate());
        if !right.is_empty() {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(right)
                        .font(theme::mono(12.0))
                        .color(right_color),
                );
            });
        }
        response
    })
    .inner
}

fn figures(ui: &mut Ui, left: &str, right: &str) {
    ui.horizontal(|ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new(left)
                .font(theme::mono(12.5))
                .color(theme::TEXT),
        );
        if !right.is_empty() {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(right)
                        .font(theme::mono(12.0))
                        .color(theme::MUTED),
                );
            });
        }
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

/// Process CPU share in the Activity list. The bare `%` looked like an unlabeled
/// figure next to the memory size, so the unit stays in the text.
fn activity_cpu(value: Option<u8>) -> String {
    value.map_or_else(|| "– CPU".to_owned(), |p| format!("{p}% CPU"))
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
        let (load, hardware, activity, fans) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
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
            short.iter().any(|(_, text)| text == "3% CPU"),
            "Activity rows should label the CPU share: {short:?}"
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
    fn activity_cpu_keeps_the_unit_in_the_text() {
        assert_eq!(activity_cpu(Some(0)), "0% CPU");
        assert_eq!(activity_cpu(Some(12)), "12% CPU");
        assert_eq!(activity_cpu(None), "– CPU");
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
        let (load, hardware, activity, fans) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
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
        let (load, hardware, activity, fans) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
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
                egui::Shape::Text(text) if text.galley.job.text.ends_with("% CPU") => {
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
        let (load, hardware, activity, fans) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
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
            .find(|(_, _, text)| text == "1% CPU")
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
        let (load, hardware, activity, fans) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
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
            fan_controls: vec![HostFanControl {
                id: "hwmon:nct6775:0:pwm1".into(),
                label: "CPU Fan".into(),
                rpm: Some(1450),
                percent: Some(55),
                target_percent: Some(55),
                min_rpm: None,
                max_rpm: None,
                mode: FanMode::Manual,
                controllable: true,
            }],
            ..hardware::Snapshot::default()
        };
        let (load, hardware, activity, fans) = snap.to_host();
        let reading = crate::load::Reading {
            load,
            hardware,
            activity,
            fans,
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
        assert!(texts.iter().any(|t| t == "Fans"), "got {texts:?}");
        assert!(texts.iter().any(|t| t == "All Auto"), "got {texts:?}");
        assert!(texts.iter().any(|t| t == "All Max"), "got {texts:?}");
        assert!(texts.iter().any(|t| t == "CPU Fan"), "got {texts:?}");
        assert!(
            texts.iter().any(|t| t == "1450 rpm · 55% · Manual"),
            "got {texts:?}"
        );
    }
}
