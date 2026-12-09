//! Choose Monitor well: host display layout and virtual GPU displays.

use eframe::egui::{
    self, Color32, CornerRadius, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};

use super::task::PollState;
use super::widgets::{Button, Kind};
use super::{Gui, theme};
use crate::proto::HostDisplays;
use crate::virtual_display::{
    self, MAX, VirtualDisplayCommand, VirtualDisplayInfo, VirtualDisplayState,
};

impl Gui {
    /// Paints Choose Monitor into the Screen card well.
    pub(super) fn choose_monitor_well(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        target: &str,
        displays: &HostDisplays,
        os: &str,
        virtual_capable: bool,
    ) {
        self.poll_virtual_display(ui.ctx());

        let painter = ui.painter_at(rect);
        let well = rect.shrink(12.0);
        painter.rect_filled(well, CornerRadius::same(6), theme::BG);

        if target.is_empty() {
            paint_centered(
                &painter,
                well,
                "Select a device to arrange its monitors",
                None,
                theme::FAINT,
            );
            return;
        }

        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(well)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        child.set_clip_rect(well);
        child.spacing_mut().item_spacing = vec2(8.0, 8.0);

        child.label(
            RichText::new(capability_note(os))
                .small()
                .color(theme::MUTED),
        );

        if virtual_capable && self.virtual_display_for != target {
            self.refresh_virtual_display(ui.ctx(), target.to_owned());
        }

        let virtual_state = if virtual_capable {
            self.virtual_display.clone().unwrap_or_default()
        } else {
            VirtualDisplayState::default()
        };
        let monitors = compose_monitors(displays, &virtual_state);

        if monitors.is_empty() {
            child.label(
                RichText::new(format!("{target} has not reported its monitors yet"))
                    .color(theme::MUTED),
            );
        } else {
            let saved = self.monitor_for(target);
            let capture_note = if let Some(name) = saved.as_deref()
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
            child.label(RichText::new(capture_note).small().color(theme::TEXT));

            let layout_h = (child.available_height() * 0.45).clamp(72.0, 180.0);
            let (layout_rect, _) =
                child.allocate_exact_size(vec2(child.available_width(), layout_h), Sense::hover());
            if let Some(name) =
                interactive_layout(&mut child, layout_rect, &monitors, saved.as_deref())
            {
                self.set_monitor_for(target, Some(name));
            }
            child.horizontal_wrapped(|ui| {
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
                                "Waiting for the host to report this virtual display"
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

        child.add_space(4.0);
        child.label(
            RichText::new("Virtual displays")
                .font(theme::semibold(12.0))
                .color(theme::TEXT),
        );
        child.label(
            RichText::new(
                "GPU-backed dummy monitors for gaming with no HDMI/DP plug. Up to four. They appear in the layout above.",
            )
            .small()
            .color(theme::MUTED),
        );

        if !virtual_capable {
            child.label(
                RichText::new(
                    "This host's Computer Link build does not support virtual displays yet. Update it, or use a Windows/Linux host.",
                )
                .small()
                .color(theme::AMBER),
            );
            return;
        }

        if let Some(err) = &self.virtual_display_error {
            child.label(RichText::new(err).small().color(theme::AMBER));
        }

        let state = virtual_state;
        let busy = self.virtual_display_job.is_running();
        child.label(
            RichText::new(format!(
                "{}/{} active{}",
                state.count,
                state.max,
                if state.gpu.is_empty() {
                    String::new()
                } else {
                    format!(" · GPU {}", state.gpu)
                }
            ))
            .small()
            .color(theme::MUTED),
        );
        if !state.message.is_empty() {
            child.label(RichText::new(&state.message).small().color(theme::MUTED));
        }

        child.horizontal(|ui| {
            ui.add_enabled_ui(!busy && state.count < MAX, |ui| {
                if ui
                    .add(
                        Button::new("Add virtual display")
                            .kind(Kind::Outline)
                            .height(32.0),
                    )
                    .on_hover_text(format!("Add one virtual display (max {MAX})"))
                    .clicked()
                {
                    self.virtual_display_command(
                        ui.ctx(),
                        target.to_owned(),
                        VirtualDisplayCommand::SetCount {
                            count: state.count.saturating_add(1).min(MAX),
                        },
                    );
                }
            });
            ui.add_enabled_ui(!busy && state.count > 0, |ui| {
                if ui
                    .add(Button::new("Remove").kind(Kind::Outline).height(32.0))
                    .on_hover_text("Remove one virtual display")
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
            if !state.installed {
                ui.add_enabled_ui(!busy, |ui| {
                    if ui
                        .add(Button::new("Install driver").kind(Kind::Outline).height(32.0))
                        .on_hover_text(
                            "Install Virtual Display Driver on Windows, or prepare managed files on Linux",
                        )
                        .clicked()
                    {
                        self.virtual_display_command(
                            ui.ctx(),
                            target.to_owned(),
                            VirtualDisplayCommand::Install,
                        );
                    }
                });
            }
            if busy {
                ui.add(egui::Spinner::new().size(14.0));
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

    fn virtual_display_command(
        &mut self,
        ctx: &egui::Context,
        target: String,
        command: VirtualDisplayCommand,
    ) {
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
            || target.eq_ignore_ascii_case("this computer")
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

fn capability_note(os: &str) -> &'static str {
    let windows = os.eq_ignore_ascii_case("windows") || os.to_ascii_lowercase().contains("windows");
    if windows {
        "Click a display to choose which screen Connect and Preview capture. Virtual displays appear in the layout once added."
    } else if os.is_empty() {
        "Click a display to choose which screen to capture. Virtual displays need a Windows or Linux host."
    } else {
        "Click a display to choose which screen Connect and Preview capture. Virtual displays appear in the layout once added."
    }
}

/// One panel in the Choose Monitor layout: a host-reported screen and/or a virtual display.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LayoutMonitor {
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

    fn layout_caption(&self) -> String {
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

/// Builds layout panels from probed screens plus active virtual displays.
///
/// New GPU dummies usually enumerate after physical monitors, so when the host
/// reports more screens than virtual displays, the trailing probed screens are
/// the virtual ones. If the host has not reported them yet, pending panels are
/// drawn to the right of the current layout so they still show as tangible
/// monitors.
fn compose_monitors(
    displays: &HostDisplays,
    virtual_state: &VirtualDisplayState,
) -> Vec<LayoutMonitor> {
    let modes = virtual_modes(virtual_state);
    let virtual_count = modes.len();
    let screens = &displays.screens;
    // Prefer leaving at least one non-virtual screen when the host reports more
    // outputs than virtual displays. When counts are equal or the host only
    // reports virtual outputs, every probed screen is treated as virtual.
    let claimable = if virtual_count == 0 {
        0
    } else if screens.len() > virtual_count {
        virtual_count
    } else {
        screens.len()
    };
    let split = screens.len().saturating_sub(claimable);

    let mut monitors = Vec::with_capacity(screens.len() + virtual_count);
    let mut matched_virtual = 0usize;
    for (i, screen) in screens.iter().enumerate() {
        let is_virtual = i >= split && claimable > 0;
        let virtual_number = if is_virtual {
            matched_virtual += 1;
            Some(matched_virtual as u8)
        } else {
            None
        };
        monitors.push(LayoutMonitor {
            capture_name: Some(screen.name.clone()),
            label: crate::displays::friendly_name(screen),
            x: screen.x,
            y: screen.y,
            width: screen.width,
            height: screen.height,
            primary: screen.primary,
            is_virtual,
            virtual_number,
        });
    }

    let mut next_x = monitors
        .iter()
        .map(|m| m.x + m.width as i32)
        .max()
        .unwrap_or(0);
    if !monitors.is_empty() {
        next_x += 80;
    }
    for mode in modes.iter().skip(matched_virtual) {
        let number = mode.index.saturating_add(1);
        monitors.push(LayoutMonitor {
            capture_name: None,
            label: format!("Virtual {number}"),
            x: next_x,
            y: 0,
            width: mode.width.max(1),
            height: mode.height.max(1),
            primary: false,
            is_virtual: true,
            virtual_number: Some(number),
        });
        next_x += mode.width.max(1) as i32 + 80;
    }
    monitors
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

/// Draws the host layout and returns the capture name of a clicked screen.
fn interactive_layout(
    ui: &mut Ui,
    rect: Rect,
    monitors: &[LayoutMonitor],
    selected: Option<&str>,
) -> Option<String> {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, CornerRadius::same(4), theme::PANEL);

    let bounds = union_bounds(monitors)?;
    let pad = 10.0;
    let inner = rect.shrink(pad);
    let scale = (inner.width() / bounds.width())
        .min(inner.height() / bounds.height())
        .max(0.0);
    if scale <= 0.0 {
        return None;
    }
    let drawn = vec2(bounds.width() * scale, bounds.height() * scale);
    let origin = pos2(
        inner.center().x - drawn.x / 2.0 - bounds.min.x * scale,
        inner.center().y - drawn.y / 2.0 - bounds.min.y * scale,
    );

    let mut clicked = None;
    for (i, monitor) in monitors.iter().enumerate() {
        let at = Rect::from_min_size(
            pos2(
                origin.x + monitor.x as f32 * scale,
                origin.y + monitor.y as f32 * scale,
            ),
            vec2(monitor.width as f32 * scale, monitor.height as f32 * scale),
        );
        let selectable = monitor.capture_name.is_some();
        let response = ui
            .interact(
                at,
                ui.scope_id()
                    .with(("choose-monitor-screen", i, monitor.label.as_str())),
                if selectable {
                    Sense::click()
                } else {
                    Sense::hover()
                },
            )
            .on_hover_cursor(if selectable {
                egui::CursorIcon::PointingHand
            } else {
                egui::CursorIcon::Default
            })
            .on_hover_text(if selectable {
                if monitor.is_virtual {
                    "Capture this virtual display when you Connect"
                } else {
                    "Capture this screen when you Connect"
                }
            } else {
                "Waiting for the host to report this virtual display"
            });
        let is_selected = monitor
            .capture_name
            .as_deref()
            .is_some_and(|name| selected == Some(name));
        let fill = if is_selected {
            theme::ACCENT.gamma_multiply(0.25)
        } else if monitor.is_virtual {
            theme::ACCENT.gamma_multiply(0.12)
        } else if response.hovered() {
            theme::PANEL
        } else {
            theme::BG
        };
        painter.rect_filled(at, CornerRadius::same(3), fill);
        let stroke_color = if is_selected || monitor.primary {
            theme::ACCENT
        } else if monitor.is_virtual {
            theme::ACCENT.gamma_multiply(0.7)
        } else {
            theme::LINE
        };
        painter.rect_stroke(
            at,
            CornerRadius::same(3),
            Stroke::new(if is_selected { 2.0 } else { 1.5 }, stroke_color),
            StrokeKind::Inside,
        );
        if monitor.is_virtual && !is_selected {
            // Inner dashed feel: a second inset stroke.
            painter.rect_stroke(
                at.shrink(3.0),
                CornerRadius::same(2),
                Stroke::new(1.0, theme::ACCENT.gamma_multiply(0.45)),
                StrokeKind::Inside,
            );
        }
        let galley = painter.layout(
            monitor.layout_caption(),
            theme::regular(11.0),
            theme::TEXT,
            (at.width() - 8.0).max(20.0),
        );
        let text_pos = pos2(
            at.center().x - galley.size().x / 2.0,
            at.center().y - galley.size().y / 2.0,
        );
        painter.galley(text_pos, galley, theme::TEXT);
        if selectable && response.clicked() {
            clicked = monitor.capture_name.clone();
        }
    }
    clicked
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

    #[test]
    fn union_bounds_covers_every_screen() {
        let monitors = [
            LayoutMonitor {
                capture_name: Some("A".into()),
                label: "A".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                primary: true,
                is_virtual: false,
                virtual_number: None,
            },
            LayoutMonitor {
                capture_name: Some("B".into()),
                label: "B".into(),
                x: 1920,
                y: -200,
                width: 2560,
                height: 1440,
                primary: false,
                is_virtual: false,
                virtual_number: None,
            },
        ];
        let bounds = union_bounds(&monitors).unwrap();
        assert_eq!(bounds.min, vec2(0.0, -200.0));
        assert_eq!(bounds.max, vec2(4480.0, 1240.0));
    }

    #[test]
    fn windows_hosts_get_capability_copy() {
        assert!(capability_note("windows").contains("capture"));
        assert!(capability_note("linux").contains("capture"));
    }

    #[test]
    fn default_virtual_state_is_empty() {
        let state = virtual_display::VirtualDisplayState::default();
        assert_eq!(state.count, 0);
        assert_eq!(state.max, MAX);
    }

    #[test]
    fn layout_chip_label_uses_friendly_windows_names() {
        let monitor = LayoutMonitor {
            capture_name: Some(r"\\.\DISPLAY3".into()),
            label: "Display 3".into(),
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            primary: true,
            is_virtual: false,
            virtual_number: None,
        };
        assert_eq!(monitor.chip_label(), "Display 3 2560×1440, primary");
    }

    #[test]
    fn compose_marks_trailing_probed_screens_as_virtual() {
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
        let monitors = compose_monitors(&displays, &virtual_state);
        assert_eq!(monitors.len(), 3);
        assert!(!monitors[0].is_virtual);
        assert!(!monitors[1].is_virtual);
        assert!(monitors[2].is_virtual);
        assert_eq!(monitors[2].virtual_number, Some(1));
        assert_eq!(monitors[2].capture_name.as_deref(), Some(r"\\.\DISPLAY3"));
        assert!(monitors[2].chip_label().contains("virtual"));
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
        // One reported screen and two virtuals: the reported screen is treated
        // as virtual #1, and virtual #2 is a pending panel until the probe grows.
        let monitors = compose_monitors(&displays, &virtual_state);
        assert_eq!(monitors.len(), 2);
        assert!(monitors[0].is_virtual);
        assert_eq!(monitors[0].capture_name.as_deref(), Some("HDMI-0"));
        assert!(monitors[1].is_virtual);
        assert!(monitors[1].capture_name.is_none());
        assert_eq!(monitors[1].width, 1920);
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
            message: String::new(),
        };
        let monitors = compose_monitors(&displays, &virtual_state);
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
        let monitors = compose_monitors(&displays, &virtual_state);
        assert_eq!(monitors.len(), 1);
        assert!(monitors[0].is_virtual);
        assert!(monitors[0].capture_name.is_none());
        assert_eq!(monitors[0].short_label(), "Virtual 1");
    }
}
