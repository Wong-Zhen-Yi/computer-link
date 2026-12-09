//! Choose Monitor well: host display layout and virtual GPU displays.

use eframe::egui::{
    self, Color32, CornerRadius, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};

use super::task::PollState;
use super::widgets::{Button, Kind};
use super::{Gui, theme};
use crate::proto::{HostDisplay, HostDisplays};
use crate::virtual_display::{self, MAX, VirtualDisplayCommand};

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

        if displays.screens.is_empty() {
            child.label(
                RichText::new(format!("{target} has not reported its monitors yet"))
                    .color(theme::MUTED),
            );
        } else {
            let layout_h = (child.available_height() * 0.45).clamp(72.0, 180.0);
            let (layout_rect, _) =
                child.allocate_exact_size(vec2(child.available_width(), layout_h), Sense::hover());
            paint_layout(&child, layout_rect, &displays.screens);
            child.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                for screen in &displays.screens {
                    screen_chip(ui, screen);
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
            RichText::new("GPU-backed dummy monitors for gaming with no HDMI/DP plug. Up to four.")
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

        if self.virtual_display_for != target {
            self.refresh_virtual_display(ui.ctx(), target.to_owned());
        }

        if let Some(err) = &self.virtual_display_error {
            child.label(RichText::new(err).small().color(theme::AMBER));
        }

        let state = self.virtual_display.clone().unwrap_or_default();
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
        for display in &state.displays {
            child.label(
                RichText::new(format!(
                    "Virtual {} · {}×{}@{}Hz",
                    display.index + 1,
                    display.width,
                    display.height,
                    display.hz
                ))
                .small()
                .color(theme::TEXT),
            );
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
                self.virtual_display = Some(state);
                self.virtual_display_error = None;
                ctx.request_repaint();
            }
            PollState::Ready(Err(e)) => {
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
        "Physical layout changes need Choose Monitor support on the host. Virtual displays work on Windows with Virtual Display Driver."
    } else if os.is_empty() {
        "Virtual displays need a Windows or Linux Computer Link host."
    } else {
        "Physical layout changes are Windows-only. Virtual displays work on Linux via managed EDID / connector force."
    }
}

fn screen_chip(ui: &mut Ui, screen: &HostDisplay) {
    let primary = if screen.primary { ", primary" } else { "" };
    let label = format!(
        "{} {}×{}{primary}",
        screen.name, screen.width, screen.height
    );
    ui.label(RichText::new(label).small().color(theme::TEXT));
}

fn paint_layout(ui: &Ui, rect: Rect, screens: &[HostDisplay]) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, CornerRadius::same(4), theme::PANEL);

    let Some(bounds) = union_bounds(screens) else {
        return;
    };
    let pad = 10.0;
    let inner = rect.shrink(pad);
    let scale = (inner.width() / bounds.width())
        .min(inner.height() / bounds.height())
        .max(0.0);
    if scale <= 0.0 {
        return;
    }
    let drawn = vec2(bounds.width() * scale, bounds.height() * scale);
    let origin = pos2(
        inner.center().x - drawn.x / 2.0 - bounds.min.x * scale,
        inner.center().y - drawn.y / 2.0 - bounds.min.y * scale,
    );

    for screen in screens {
        let at = Rect::from_min_size(
            pos2(
                origin.x + screen.x as f32 * scale,
                origin.y + screen.y as f32 * scale,
            ),
            vec2(screen.width as f32 * scale, screen.height as f32 * scale),
        );
        painter.rect_filled(at, CornerRadius::same(3), theme::BG);
        painter.rect_stroke(
            at,
            CornerRadius::same(3),
            Stroke::new(
                1.5,
                if screen.primary {
                    theme::ACCENT
                } else {
                    theme::LINE
                },
            ),
            StrokeKind::Inside,
        );
        let label = if screen.primary {
            format!("{} · primary", screen.name)
        } else {
            screen.name.clone()
        };
        let galley = painter.layout(
            label,
            theme::regular(11.0),
            theme::TEXT,
            (at.width() - 8.0).max(20.0),
        );
        let text_pos = pos2(
            at.center().x - galley.size().x / 2.0,
            at.center().y - galley.size().y / 2.0,
        );
        painter.galley(text_pos, galley, theme::TEXT);
    }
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

fn union_bounds(screens: &[HostDisplay]) -> Option<Bounds> {
    let mut iter = screens.iter();
    let first = iter.next()?;
    let mut min = vec2(first.x as f32, first.y as f32);
    let mut max = vec2(
        first.x as f32 + first.width as f32,
        first.y as f32 + first.height as f32,
    );
    for screen in iter {
        min.x = min.x.min(screen.x as f32);
        min.y = min.y.min(screen.y as f32);
        max.x = max.x.max(screen.x as f32 + screen.width as f32);
        max.y = max.y.max(screen.y as f32 + screen.height as f32);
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

    #[test]
    fn union_bounds_covers_every_screen() {
        let screens = [
            HostDisplay {
                index: 0,
                name: "A".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                primary: true,
            },
            HostDisplay {
                index: 1,
                name: "B".into(),
                x: 1920,
                y: -200,
                width: 2560,
                height: 1440,
                primary: false,
            },
        ];
        let bounds = union_bounds(&screens).unwrap();
        assert_eq!(bounds.min, vec2(0.0, -200.0));
        assert_eq!(bounds.max, vec2(4480.0, 1240.0));
    }

    #[test]
    fn windows_hosts_get_capability_copy() {
        assert!(capability_note("windows").contains("Virtual"));
        assert!(capability_note("linux").contains("Linux"));
    }

    #[test]
    fn default_virtual_state_is_empty() {
        let state = virtual_display::VirtualDisplayState::default();
        assert_eq!(state.count, 0);
        assert_eq!(state.max, MAX);
    }
}
