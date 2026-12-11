//! Every hosting computer's screen, refreshed about once a second, and the
//! Displays view of one computer's layout.

use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Rect, Sense, TextureOptions, Ui, Vec2, vec2};

use super::widgets;
use super::{Gui, theme};
use crate::display_topology;
use crate::displays;
use crate::lan::Route;
use crate::preview::{self, Status};

/// Without news from the host for this long, the picture is marked as old.
const STALE: Duration = Duration::from_secs(4);

/// How long this computer's own layout is reused between paints. Reading it
/// opens an X connection, and hovering the view paints at the display's rate.
const LOCAL_DISPLAYS_FOR: Duration = Duration::from_secs(2);

/// How long a route to a computer is used before it is read again.
const ROUTE_FOR: Duration = Duration::from_secs(2);

fn local_os_name() -> String {
    if cfg!(windows) {
        "windows".into()
    } else if cfg!(target_os = "macos") {
        "macos".into()
    } else if cfg!(target_os = "linux") {
        "linux".into()
    } else {
        String::new()
    }
}

/// The preview of one host's screen and the picture shown from it.
pub(super) struct Preview {
    port: u16,
    route: Route,
    /// When `route` was last read.
    route_read: Instant,
    monitor: Option<u32>,
    viewer: preview::Viewer,
    texture: Option<egui::TextureHandle>,
    /// The size of the picture the host sends.
    screen: [u32; 2],
}

impl Gui {
    /// Opens the preview of `device`'s screen, or keeps the one it has. A new
    /// route, port or monitor reconnects, keeping the last picture until a
    /// new one arrives.
    fn follow_preview(&mut self, ctx: &egui::Context, device: &str) {
        let (port, monitor) = (self.remote_port, self.monitor_index(device));
        let selected = !self.manual_target && self.selection.device == device;
        let old = self.previews.get(device);
        // The route is saved in a file, which not every frame should read.
        let known = old.filter(|p| !selected && p.route_read.elapsed() < ROUTE_FOR);
        let route = known.map_or_else(|| self.route_to(device), |p| p.route);
        if let Some(p) = old
            && (p.port, p.route, p.monitor) == (port, route, monitor)
        {
            if known.is_none() {
                self.previews.get_mut(device).unwrap().route_read = Instant::now();
            }
            return;
        }
        let (texture, screen) = match self.previews.remove(device) {
            Some(p) => (p.texture, p.screen),
            None => (None, [0, 0]),
        };
        let ctx = ctx.clone();
        let viewer = preview::Viewer::start(
            self.rt.handle(),
            device.to_owned(),
            port,
            route,
            monitor,
            move || ctx.request_repaint(),
        );
        let preview = Preview {
            port,
            route,
            route_read: Instant::now(),
            monitor,
            viewer,
            texture,
            screen,
        };
        self.previews.insert(device.to_owned(), preview);
    }

    /// Whether the screens should keep refreshing. A game played here from
    /// another computer gets the network to itself while it has the focus.
    fn previews_wanted(&mut self, ctx: &egui::Context) -> bool {
        let (minimized, focused) = ctx.input(|i| {
            let viewport = i.viewport();
            (
                viewport.minimized.unwrap_or(false),
                viewport.focused.unwrap_or(true),
            )
        });
        !minimized
            && (focused
                || !self
                    .sessions
                    .iter_mut()
                    .any(|s| s.mode == "Game" && s.proc.running()))
    }

    /// Paints `device`'s screen fitted inside `rect`, with what is happening
    /// laid over it. Returns a description of the picture. One that isn't
    /// `visible` closes its connection after a few seconds.
    pub(super) fn paint_screen(
        &mut self,
        ui: &Ui,
        rect: Rect,
        device: &str,
        visible: bool,
    ) -> Option<String> {
        let ctx = ui.ctx().clone();
        self.follow_preview(&ctx, device);
        let wanted = visible && self.previews_wanted(&ctx);
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::same(10), Color32::BLACK);
        let p = self.previews.get_mut(device)?;
        if let Some(picture) = p.viewer.take_picture() {
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [picture.width, picture.height],
                &picture.rgba,
            );
            p.screen = picture.screen;
            match &mut p.texture {
                Some(texture) => texture.set(image, TextureOptions::LINEAR),
                None => {
                    p.texture =
                        Some(ctx.load_texture("screen-preview", image, TextureOptions::LINEAR))
                }
            }
        }
        let (status, heard) = p.viewer.status();
        let ppp = ctx.pixels_per_point();
        // Ask for a picture that fills the space exactly in physical pixels.
        let fit = fit_inside(p.screen, rect.size());
        if wanted {
            p.viewer
                .show_at([(fit.x * ppp).round() as u32, (fit.y * ppp).round() as u32]);
        }
        let mut drawn = None;
        if let Some(texture) = &p.texture {
            let [w, h] = texture.size();
            let mut size = vec2(w as f32, h as f32) / ppp;
            // A picture made for another size is scaled until the next one.
            size *= (rect.width() / size.x).min(rect.height() / size.y);
            // Whole physical pixels keep the picture sharp.
            let min = ((rect.center() - size / 2.0) * ppp).round() / ppp;
            let at = Rect::from_min_size(min, size);
            egui::Image::new((texture.id(), size))
                .corner_radius(10)
                .paint_at(ui, at);
            drawn = Some(at);
        }

        let note = |text: &str, footer: Option<&str>, color: Color32| {
            paint_note(&painter, rect, text, footer, color);
        };
        match (&status, drawn) {
            (Status::Connecting, None) => note("Connecting to the screen…", None, theme::MUTED),
            (Status::Live(_), None) => note(
                "The preview is paused while someone is connected.",
                None,
                theme::MUTED,
            ),
            (Status::Failed(why), None) => note(why, Some("Trying again…"), theme::MUTED),
            (Status::Failed(why), Some(at)) => {
                painter.rect_filled(at, CornerRadius::same(10), theme::SCRIM);
                badge(&painter, at, &format!("Reconnecting: {why}"), theme::AMBER);
            }
            (Status::Live(_), Some(at)) => {
                if wanted && let Some(age) = heard.map(|h| h.elapsed()).filter(|a| *a >= STALE) {
                    let text = format!("No new screen update for {} s", age.as_secs());
                    badge(&painter, at, &text, theme::AMBER);
                }
            }
            _ => {}
        }
        match status {
            Status::Live(via) if p.screen != [0, 0] => {
                Some(format!("Preview over {via}, once a second"))
            }
            Status::Failed(why) => Some(why),
            _ => None,
        }
    }

    /// The selected computer's display layout.
    pub(super) fn displays_sheet(&mut self, ui: &mut Ui) {
        let target = self.selection.device.clone();
        let local = !self.manual_target && self.is_local_topology_target(&target);
        let (displays, os, capable) = self.screen_host_info(&target, local);
        let height = ui.available_height().max(120.0);
        widgets::card(ui, Some(height), |ui| {
            let size = vec2(ui.available_width(), ui.available_height());
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            self.choose_monitor_well(ui, rect, &target, &displays, &os, capable);
        });
    }

    /// This computer's monitors, read at most once per [`LOCAL_DISPLAYS_FOR`].
    fn local_displays(&mut self) -> crate::proto::HostDisplays {
        if let Some((at, displays)) = &self.local_displays
            && at.elapsed() < LOCAL_DISPLAYS_FOR
        {
            return displays.clone();
        }
        let displays = displays::report();
        self.local_displays = Some((std::time::Instant::now(), displays.clone()));
        displays
    }

    fn screen_host_info(
        &mut self,
        target: &str,
        local: bool,
    ) -> (crate::proto::HostDisplays, String, bool) {
        if local {
            let os = {
                let tailnet = self.tailnet.lock().unwrap();
                tailnet
                    .me
                    .as_ref()
                    .map(|node| node.os.clone())
                    .filter(|os| !os.is_empty())
                    .unwrap_or_else(local_os_name)
            };
            return (self.local_displays(), os, display_topology::supported());
        }
        let tailnet = self.tailnet.lock().unwrap();
        let device = tailnet
            .devices
            .iter()
            .find(|candidate| candidate.node.matches_name(target));
        (
            device
                .map(|device| device.displays.clone())
                .unwrap_or_default(),
            device
                .map(|device| device.node.os.clone())
                .unwrap_or_default(),
            device.is_some_and(|device| device.choose_monitor),
        )
    }
}

/// A centered note inside `well`. `footer` sits under `text` and stays
/// visible when `text` is taller than the well; the extra lines are clipped.
fn paint_note(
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
    let text_room = (well.height() - 16.0 - footer_h - gap).max(font.size);
    let galley = painter.layout(text.to_owned(), font, color, width);
    let shown = galley.size().y.min(text_room);
    let block = shown + gap + footer_h;
    let top = if block <= well.height() - 8.0 {
        well.center().y - block / 2.0
    } else {
        well.top() + 4.0
    };
    let text_pos = egui::pos2(well.center().x - galley.size().x.min(width) / 2.0, top);
    let clip = Rect::from_min_max(
        egui::pos2(well.left(), top),
        egui::pos2(well.right(), top + text_room),
    );
    painter.with_clip_rect(clip).galley(text_pos, galley, color);
    if let Some(footer) = footer_galley {
        let pos = egui::pos2(well.center().x - footer.size().x / 2.0, top + shown + gap);
        painter.galley(pos, footer, color);
    }
}

/// A short note in the picture's bottom-left corner.
fn badge(painter: &egui::Painter, picture: Rect, text: &str, color: Color32) {
    let galley = painter.layout(
        text.to_owned(),
        theme::mono(11.5),
        color,
        (picture.width() - 40.0).max(60.0),
    );
    let pad = vec2(8.0, 4.0);
    let at = picture.left_bottom() + vec2(10.0, -10.0 - galley.size().y - pad.y * 2.0);
    let back = Rect::from_min_size(at, galley.size() + pad * 2.0);
    painter.rect_filled(
        back,
        CornerRadius::same(4),
        theme::PANEL.gamma_multiply(0.94),
    );
    painter.galley(at + pad, galley, color);
}

/// The largest size with the screen's shape that fits in `area`. A screen of
/// unknown size fills it.
fn fit_inside(screen: [u32; 2], area: Vec2) -> Vec2 {
    if screen.contains(&0) {
        return area;
    }
    let size = vec2(screen[0] as f32, screen[1] as f32);
    size * (area.x / size.x).min(area.y / size.y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_keep_the_screen_shape() {
        let near = |a: Vec2, b: Vec2| (a - b).length() < 0.01;
        assert!(near(
            fit_inside([1920, 1080], vec2(800.0, 300.0)),
            vec2(533.33, 300.0)
        ));
        assert!(near(
            fit_inside([1920, 1080], vec2(400.0, 900.0)),
            vec2(400.0, 225.0)
        ));
        assert_eq!(fit_inside([0, 0], vec2(400.0, 900.0)), vec2(400.0, 900.0));
    }
}
