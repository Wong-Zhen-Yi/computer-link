//! The selected device's screen, refreshed about once a second.

use std::time::Duration;

use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, Rect, RichText, Role, Sense, Stroke, StrokeKind,
    TextureOptions, Ui, Vec2, WidgetInfo, vec2,
};
use serde::{Deserialize, Serialize};

use super::widgets::{self, Icon};
use super::{Gui, LOCAL_NETWORK_LABEL, theme};
use crate::display_topology;
use crate::displays;
use crate::lan::Route;
use crate::preview::{self, Status};

/// Without news from the host for this long, the picture is marked as old.
const STALE: Duration = Duration::from_secs(4);

/// How long this computer's own layout is reused between paints. Reading it
/// opens an X connection, and hovering the card paints at the display's rate.
const LOCAL_DISPLAYS_FOR: Duration = Duration::from_secs(2);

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

/// What the Screen card shows for the selected device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum ScreenMode {
    #[default]
    #[serde(alias = "preview", alias = "renders")]
    ChooseMonitor,
    /// Active file transfers and quick access to the two-pane file browser.
    Transfers,
    /// Coding agents using Computer Link on the selected computer, and the
    /// calls that involve it.
    Agents,
    /// Running processes on the selected computer (CPU, memory, and Stop).
    Activity,
    /// Optional companion connection to Render Link (one-click install when absent).
    RenderLink,
}

/// Live 1 fps playback context handed from the Screen card to Choose Monitor.
pub(super) struct PlaybackContext<'a> {
    pub available: bool,
    pub can_connect: bool,
    pub busy: bool,
    pub local: bool,
    pub unavailable: &'a str,
    pub status: Option<(Status, Option<std::time::Instant>)>,
}

/// The preview of one host's screen and the picture shown from it.
pub(super) struct Preview {
    device: String,
    port: u16,
    route: Route,
    monitor: Option<u32>,
    viewer: preview::Viewer,
    texture: Option<egui::TextureHandle>,
    /// The size of the picture the host sends.
    screen: [u32; 2],
}

/// Minimum Screen card width to keep the 5 mode tabs inline in the header beside
/// the status indicator without colliding.
const INLINE_TABS_FROM: f32 = 880.0;

/// The Screen card's height when it only shows why there is no picture.
pub(super) fn compact_height(card_width: f32) -> f32 {
    // Header, optional second-row tab bar, and message.
    let tabs_row = if card_width < INLINE_TABS_FROM {
        38.0
    } else {
        0.0
    };
    41.0 + tabs_row + 96.0 + 2.0
}

impl Gui {
    /// Points the preview at `device`, or closes it when `None`. A new route
    /// or port reconnects, keeping the last picture until a new one arrives.
    fn follow_preview(&mut self, ctx: &egui::Context, device: Option<&str>) {
        let Some(device) = device else {
            self.preview = None;
            return;
        };
        let (port, route) = (self.remote_port, self.route);
        let monitor = self.monitor_index(device);
        if let Some(p) = &self.preview
            && (p.device.as_str(), p.port, p.route, p.monitor) == (device, port, route, monitor)
        {
            return;
        }
        let (texture, screen) = match self.preview.take() {
            Some(p) if p.device == device => (p.texture, p.screen),
            _ => (None, [0, 0]),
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
        self.preview = Some(Preview {
            device: device.to_owned(),
            port,
            route,
            monitor,
            viewer,
            texture,
            screen,
        });
    }

    /// The selected device's screen. `available` says whether the device is
    /// hosting where it can be reached.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn screen_card(
        &mut self,
        ui: &mut Ui,
        me: &str,
        available: bool,
        can_connect: bool,
        busy: bool,
        host_transfers: &[crate::transfer::ActiveTransfer],
        height: f32,
        unavailable: &str,
    ) {
        let mut target = self.selection.device.clone();
        let ctx = ui.ctx().clone();
        let mut mode = self.screen_mode_for(&target);
        let mut local = self.is_local_topology_target(&target) && !target.is_empty();
        let mut transfers = mode == ScreenMode::Transfers;
        let mut agents = mode == ScreenMode::Agents;
        let mut activity = mode == ScreenMode::Activity;
        let mut render_link = mode == ScreenMode::RenderLink;
        let shown = available && !target.is_empty() && !local;
        // Run 1 fps live playback while Choose Monitor is active and unpaused.
        if transfers || agents || activity || render_link || self.preview_paused {
            self.follow_preview(&ctx, None);
        } else {
            self.follow_preview(&ctx, shown.then_some(target.as_str()));
        }
        if let Some(p) = &mut self.preview
            && let Some(picture) = p.viewer.take_picture()
        {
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
        let status = self.preview.as_ref().map(|p| p.viewer.status());
        let active_transfers =
            self.sessions.iter().filter(|s| s.is_transfer()).count() + host_transfers.len();
        let active_count = (active_transfers > 0).then(|| active_transfers.to_string());
        let live_renders = self.render_link.live_job_count();
        let render_count = (live_renders > 0).then(|| live_renders.to_string());

        widgets::card(ui, Some(height), |ui| {
            let inline_tabs = ui.available_width() >= INLINE_TABS_FROM;
            let tabs = [
                widgets::Segment {
                    value: ScreenMode::ChooseMonitor,
                    label: "Choose Monitor",
                    hint: "Live 1 fps playback, capture selection, and display layout",
                    enabled: true,
                    disabled_hint: "",
                    badge: None,
                },
                widgets::Segment {
                    value: ScreenMode::Transfers,
                    label: "Transfers",
                    hint: "Active file transfers and two-pane file browser",
                    enabled: true,
                    disabled_hint: "",
                    badge: active_count
                        .as_deref()
                        .map(|count| (count, theme::ACCENT, theme::ACCENT_SOFT)),
                },
                widgets::Segment {
                    value: ScreenMode::Agents,
                    label: "Agents",
                    hint: "Coding agents using Computer Link here, and what they asked for",
                    enabled: true,
                    disabled_hint: "",
                    badge: None,
                },
                widgets::Segment {
                    value: ScreenMode::Activity,
                    label: "Activity",
                    hint: "Processes using CPU or memory on the selected computer",
                    enabled: true,
                    disabled_hint: "",
                    badge: None,
                },
                widgets::Segment {
                    value: ScreenMode::RenderLink,
                    label: "Render Link",
                    hint: "Connect to or install the standalone Render Link companion app",
                    enabled: true,
                    disabled_hint: "",
                    badge: render_count
                        .as_deref()
                        .map(|count| (count, theme::ACCENT, theme::ACCENT_SOFT)),
                },
            ];
            widgets::card_header(
                ui,
                Some(Icon::Monitor),
                "Screen",
                |ui| {
                    if !transfers && !agents && !activity && !render_link {
                        if let (Some((status, _)), Some(p)) = (&status, &self.preview) {
                            status_label(ui, status, p.screen);
                        } else if shown && self.preview_paused {
                            ui.label(RichText::new("Paused · 1 fps").small().color(theme::FAINT));
                        }
                    }
                    if inline_tabs && !target.is_empty() {
                        let text = RichText::new(&target).small().color(theme::MUTED);
                        ui.add(egui::Label::new(text).truncate())
                            .on_hover_text(&target);
                    }
                },
                |ui| {
                    if inline_tabs {
                        ui.add_space(6.0);
                        widgets::segmented_options(ui, &mut mode, "Screen", &tabs);
                    } else if !target.is_empty() {
                        let text = RichText::new(&target).small().color(theme::MUTED);
                        ui.add(egui::Label::new(text).truncate())
                            .on_hover_text(&target);
                    }
                },
            );
            if !inline_tabs {
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(14, 4))
                    .show(ui, |ui| {
                        widgets::segmented_options(ui, &mut mode, "Screen", &tabs);
                    });
            }
            // Empty selection can't persist screen mode; non-default tabs mean this PC.
            if mode != ScreenMode::ChooseMonitor && target.is_empty() {
                self.select_local_device();
                target = self.selection.device.clone();
                self.set_screen_mode_for(&target, mode);
                // Workspace sizes the card from selection; repaint at full height.
                ui.ctx().request_repaint();
            } else if mode != self.screen_mode_for(&target) {
                self.set_screen_mode_for(&target, mode);
            }
            local = self.is_local_topology_target(&target) && !target.is_empty();
            transfers = mode == ScreenMode::Transfers;
            agents = mode == ScreenMode::Agents;
            activity = mode == ScreenMode::Activity;
            render_link = mode == ScreenMode::RenderLink;
            if render_link {
                let picture = ui.available_height().max(120.0);
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), picture), Sense::hover());
                self.render_link_well(ui, rect, &target, local);
                return;
            }
            if transfers {
                let picture = ui.available_height().max(120.0);
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), picture), Sense::hover());
                self.transfers_well(ui, rect, me, available, host_transfers);
                return;
            }
            if agents {
                let picture = ui.available_height().max(120.0);
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), picture), Sense::hover());
                self.agents_well(ui, rect, &target, local);
                return;
            }
            if activity {
                let picture = ui.available_height().max(120.0);
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), picture), Sense::hover());
                let snapshot = self
                    .load
                    .as_ref()
                    .filter(|l| l.device == target)
                    .and_then(|l| l.watcher.latest_snapshot());
                let expecting = available || self.load.as_ref().is_some_and(|l| l.device == target);
                let controls = self.activity_stop.controls(&target);
                if let Some(ev) = super::hardware::show_activity_well(
                    ui,
                    rect,
                    &target,
                    snapshot.as_deref(),
                    expecting,
                    &controls,
                ) {
                    self.on_activity(&ctx, &target, ev);
                }
                return;
            }
            let (displays, os, topology_capable) = self.screen_host_info(&target, local);

            let least = if available || local { 120.0 } else { 96.0 };
            let picture = ui.available_height().max(least);
            let (rect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), picture), Sense::hover());
            self.choose_monitor_well(
                ui,
                rect,
                &target,
                &displays,
                &os,
                topology_capable,
                PlaybackContext {
                    available,
                    can_connect,
                    busy,
                    local,
                    unavailable,
                    status,
                },
            );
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

    /// Size of the latest 1 fps frame from the host, or `[0, 0]` if none yet.
    pub(super) fn preview_screen_size(&self) -> [u32; 2] {
        self.preview.as_ref().map_or([0, 0], |p| p.screen)
    }

    /// Paints the 1 fps live playback frame inside `rect` (used by Choose Monitor),
    /// with double-click / Enter-to-connect support when `can_connect` is true.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_live_playback(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        target: &str,
        capture_label: &str,
        playback: &PlaybackContext<'_>,
    ) {
        let can_activate = playback.available && !playback.local && playback.can_connect;
        let sense = if can_activate {
            Sense::click()
        } else {
            Sense::hover()
        };
        let response = ui.interact(
            rect,
            ui.make_persistent_id(("choose-monitor-live-playback", target)),
            sense,
        );
        let focused = can_activate && response.has_focus();

        let painter = ui.painter_at(rect);
        painter.rect(
            rect,
            CornerRadius::same(10),
            theme::PANEL,
            Stroke::new(
                if focused { 2.0 } else { 1.0 },
                if focused { theme::ACCENT } else { theme::LINE },
            ),
            StrokeKind::Inside,
        );
        let well = rect.shrink(6.0);
        let ppp = ui.ctx().pixels_per_point();

        let mut drawn = None;
        if !self.preview_paused
            && let Some(p) = &self.preview
        {
            // Ask for a picture that fills the well in physical pixels.
            // Pause live playback while minimized, or while unfocused behind an
            // active remote desktop session from this launcher.
            let fit = fit_inside(p.screen, well.size());
            let pixels = [(fit.x * ppp).round() as u32, (fit.y * ppp).round() as u32];
            let (minimized, unfocused) = ui.ctx().input(|i| {
                (
                    i.viewport().minimized.unwrap_or(false),
                    i.viewport().focused == Some(false),
                )
            });
            let streaming_now = self
                .sessions
                .iter_mut()
                .any(|s| s.is_desktop() && s.proc.running());
            if !minimized && !(unfocused && streaming_now) {
                p.viewer.show_at(if p.screen == [0, 0] {
                    [(well.width() * ppp) as u32, (well.height() * ppp) as u32]
                } else {
                    pixels
                });
            }
            if let Some(texture) = &p.texture {
                let [w, h] = texture.size();
                let mut size = vec2(w as f32, h as f32) / ppp;
                // A picture made for a larger window is shrunk until the next one.
                let shrink = (well.width() / size.x).min(well.height() / size.y).min(1.0);
                size *= shrink;
                // Whole physical pixels keep the picture sharp.
                let min = ((well.center() - size / 2.0) * ppp).round() / ppp;
                let at = Rect::from_min_size(min, size);
                egui::Image::new((texture.id(), size))
                    .corner_radius(6)
                    .paint_at(ui, at);
                painter.rect_stroke(
                    at,
                    CornerRadius::same(6),
                    Stroke::new(1.0, theme::LINE),
                    StrokeKind::Outside,
                );
                drawn = Some(at);
            }
        }

        let note = |text: &str, footer: Option<&str>, color: Color32| {
            paint_note(&painter, well, text, footer, color);
        };
        match (playback.status.as_ref(), drawn) {
            _ if target.is_empty() || !playback.available => {
                note(playback.unavailable, None, theme::FAINT)
            }
            _ if self.preview_paused => note(
                "1 fps playback paused",
                Some("Click Resume to watch the selected display"),
                theme::MUTED,
            ),
            (Some((Status::Connecting, _)) | None, None) => note(
                &format!("Connecting to {capture_label}…"),
                None,
                theme::MUTED,
            ),
            (Some((Status::Connecting, _)), Some(at)) => {
                badge(
                    &painter,
                    at,
                    &format!("Switching to {capture_label}…"),
                    theme::MUTED,
                );
            }
            (Some((Status::Failed(why), _)), None) => {
                note(why, Some("Trying again…"), theme::MUTED)
            }
            (Some((Status::Failed(why), _)), Some(at)) => {
                painter.rect_filled(at, CornerRadius::same(6), theme::SCRIM);
                badge(&painter, at, &format!("Reconnecting: {why}"), theme::AMBER);
            }
            (Some((Status::Live(_), heard)), Some(at))
                if heard.is_some_and(|h| h.elapsed() >= STALE) =>
            {
                let age = heard.map_or(0, |h| h.elapsed().as_secs());
                badge(
                    &painter,
                    at,
                    &format!("No new screen update for {age} s"),
                    theme::AMBER,
                );
            }
            _ => {}
        }

        if can_activate {
            let action_name = if playback.busy {
                format!("Take over desktop session on {target}")
            } else {
                format!("Connect to {target}")
            };
            response.widget_info(|| WidgetInfo::labeled(Role::Button, true, action_name.as_str()));
            let hover = if playback.busy {
                "Double-click or press Enter to take over"
            } else {
                "Double-click or press Enter to connect"
            };
            let response = response
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(hover);
            let activate = response.double_clicked()
                || (response.has_focus()
                    && ui.input(|i| {
                        i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space)
                    }));
            if activate {
                let ctx = ui.ctx().clone();
                self.connect(&ctx, target.to_owned(), target.to_owned());
            }
        }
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

/// How the preview is doing, at the right of the card's title.
fn status_label(ui: &mut Ui, status: &Status, screen: [u32; 2]) {
    let small = |text: String, color| RichText::new(text).small().color(color);
    match status {
        Status::Live(via) => {
            let route = if *via == "LAN" {
                LOCAL_NETWORK_LABEL
            } else {
                via
            };
            let size = if screen == [0, 0] {
                String::new()
            } else {
                format!(" · {}×{}", screen[0], screen[1])
            };
            let label_text = format!("{route}{size} · 1 fps");
            ui.add(
                egui::Label::new(
                    RichText::new(&label_text)
                        .font(theme::mono(11.5))
                        .color(theme::MUTED),
                )
                .truncate(),
            )
            .on_hover_text(label_text);
            widgets::dot(ui, theme::GREEN);
        }
        Status::Connecting => {
            ui.label(small("Connecting…".into(), theme::FAINT));
        }
        Status::Failed(why) => {
            ui.label(small("Reconnecting…".into(), theme::AMBER))
                .on_hover_text(why);
        }
    }
}

/// A short note in the picture's bottom-left corner.
fn badge(painter: &egui::Painter, picture: Rect, text: &str, color: Color32) {
    let painter = painter.with_clip_rect(picture.intersect(painter.clip_rect()));
    let galley = painter.layout(
        text.to_owned(),
        theme::mono(11.5),
        color,
        (picture.width() - 40.0).max(60.0),
    );
    let pad = vec2(8.0, 4.0);
    let at = egui::pos2(
        picture.left() + 10.0,
        (picture.bottom() - 10.0 - galley.size().y - pad.y * 2.0).max(picture.top() + 6.0),
    );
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
    use super::super::{AppState, Device};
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

    #[test]
    fn screen_mode_defaults_to_choose_monitor_and_migrates_legacy_preview() {
        assert_eq!(ScreenMode::default(), ScreenMode::ChooseMonitor);
        assert_eq!(
            serde_json::to_string(&ScreenMode::Transfers).unwrap(),
            "\"transfers\""
        );
        assert_eq!(
            serde_json::to_string(&ScreenMode::ChooseMonitor).unwrap(),
            "\"choose-monitor\""
        );
        assert_eq!(
            serde_json::to_string(&ScreenMode::Activity).unwrap(),
            "\"activity\""
        );
        assert_eq!(
            serde_json::from_str::<ScreenMode>("\"preview\"").unwrap(),
            ScreenMode::ChooseMonitor
        );
        assert_eq!(
            serde_json::from_str::<ScreenMode>("\"renders\"").unwrap(),
            ScreenMode::ChooseMonitor
        );
    }

    #[test]
    fn screen_card_offers_choose_monitor_transfers_agents_and_activity_without_preview() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.selection.device = "room-pc".into();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(980.0, 520.0))),
                ..Default::default()
            },
            |ui| {
                app.screen_card(ui, "me", true, true, false, &[], 360.0, "offline");
            },
        );
        let positioned: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some((text.pos.x, text.galley.job.text.clone())),
                _ => None,
            })
            .collect();
        output.textures_delta.clear();
        assert!(
            !positioned.iter().any(|(_, text)| text == "Preview"),
            "Preview tab should be removed; got {positioned:?}"
        );
        let pos_of = |label: &str| {
            positioned
                .iter()
                .find(|(_, text)| text == label)
                .map(|(x, _)| *x)
                .unwrap_or_else(|| panic!("{label} toggle missing; got {positioned:?}"))
        };
        let choose_x = pos_of("Choose Monitor");
        let transfers_x = pos_of("Transfers");
        let agents_x = pos_of("Agents");
        let activity_x = pos_of("Activity");
        assert!(
            choose_x < transfers_x && transfers_x < agents_x && agents_x < activity_x,
            "expected Choose Monitor < Transfers < Agents < Activity, got \
             choose={choose_x}, transfers={transfers_x}, agents={agents_x}, activity={activity_x}"
        );
    }

    #[test]
    fn selecting_self_opens_choose_monitor_directly() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        let me: crate::tailnet::Node =
            serde_json::from_value(serde_json::json!({"HostName":"room-pc","OS":"linux"})).unwrap();
        {
            let mut tailnet = app.tailnet.lock().unwrap();
            tailnet.me = Some(me.clone());
            tailnet.port = Some(app.remote_port);
            tailnet.devices = vec![Device {
                node: me,
                app: AppState::Ready,
                lan: None,
                commit: None,
                can_update: false,
                displays: crate::proto::HostDisplays::default(),
                choose_monitor: true,
            }]
            .into();
        }
        app.select_device("room-pc", false);
        assert!(
            app.this_computer_selected(),
            "self row should count as this computer; got {:?}",
            app.selection.device
        );
        assert_eq!(
            app.screen_mode_for(&app.selection.device),
            ScreenMode::ChooseMonitor,
            "default screen mode should be Choose Monitor"
        );
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(980.0, 520.0))),
                ..Default::default()
            },
            |ui| {
                app.screen_card(ui, "me", false, false, false, &[], 360.0, "offline");
            },
        );
        output.textures_delta.clear();
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|text| text == "room-pc"),
            "Screen header should use the hostname; got {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "Capture"),
            "Choose Monitor body should paint for this computer; got {texts:?}"
        );
    }

    #[test]
    fn transfers_tab_shows_active_count_and_transfer_rows() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.selection.device = "room-pc".into();
        app.set_screen_mode_for("room-pc", ScreenMode::Transfers);
        let transfer = crate::transfer::ActiveTransfer {
            id: 1,
            direction: crate::transfer::Direction::Incoming,
            peer: "room-pc".into(),
            file: "archive.tar.zst".into(),
            folder: "/tmp".into(),
            done: 512 * 1024,
            total: 1024 * 1024,
            bytes_per_sec: 2_500_000,
            eta_secs: Some(1),
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(980.0, 520.0))),
                ..Default::default()
            },
            |ui| {
                app.screen_card(
                    ui,
                    "me",
                    true,
                    true,
                    false,
                    std::slice::from_ref(&transfer),
                    360.0,
                    "offline",
                );
            },
        );
        output.textures_delta.clear();
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|text| text == "Transfers"),
            "Transfers tab missing; got {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "1"),
            "Transfers tab should show active count badge; got {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "Browse and sync files"),
            "Transfers well should show Browse and sync files button; got {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.contains("archive.tar.zst")),
            "Transfers well should render active transfer row; got {texts:?}"
        );
    }
}
