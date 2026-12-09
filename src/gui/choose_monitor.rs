//! Choose Monitor well: host display layout inside the Screen card.

use eframe::egui::{
    self, Color32, CornerRadius, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};

use super::widgets;
use super::{Gui, theme};
use crate::proto::{HostDisplay, HostDisplays};

impl Gui {
    /// Paints Choose Monitor into the Screen card well.
    pub(super) fn choose_monitor_well(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        target: &str,
        displays: &HostDisplays,
        os: &str,
    ) {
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
        if displays.screens.is_empty() {
            paint_centered(
                &painter,
                well,
                &format!("{target} has not reported its monitors yet"),
                Some("Connect or wait for a probe, then try again."),
                theme::MUTED,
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

        let note = capability_note(os);
        child.label(RichText::new(note).small().color(theme::MUTED));

        let layout_h = (child.available_height() - 88.0).max(72.0);
        let (layout_rect, _) =
            child.allocate_exact_size(vec2(child.available_width(), layout_h), Sense::hover());
        paint_layout(&child, layout_rect, &displays.screens);

        child.add_space(2.0);
        child.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            for screen in &displays.screens {
                screen_chip(ui, screen);
            }
        });

        child.add_space(2.0);
        child.add_enabled_ui(false, |ui| {
            let mut enabled = true;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                ui.add(widgets::switch(&mut enabled, "On")).on_hover_text(
                    "Enable or disable this display once Choose Monitor can change the host layout",
                );
                ui.label(RichText::new("Resolution").color(theme::MUTED));
                ui.label(RichText::new("—").color(theme::FAINT));
                ui.label(RichText::new("Hz").color(theme::MUTED));
                ui.label(RichText::new("—").color(theme::FAINT));
            });
        });
    }
}

fn capability_note(os: &str) -> &'static str {
    let windows = os.eq_ignore_ascii_case("windows") || os.to_ascii_lowercase().contains("windows");
    if windows {
        "Layout changes need a Computer Link host that supports Choose Monitor."
    } else if os.is_empty() {
        "Layout changes need a Windows Computer Link host with Choose Monitor support."
    } else {
        "Choose Monitor can rearrange displays only on Windows hosts."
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
        assert!(capability_note("windows").contains("Choose Monitor"));
        assert!(capability_note("linux").contains("Windows"));
    }
}
