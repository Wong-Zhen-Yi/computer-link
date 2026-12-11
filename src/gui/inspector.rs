//! The panel beside the screens: how to connect to the selected computer, its
//! tools, its hardware and its power.

use eframe::egui::{self, Align, Layout, Margin, RichText, Sense, Ui, vec2};

use super::view::{self, Network};
use super::wall::{Page, Sheet, showable};
use super::widgets::{self, Button, Icon, Kind};
use super::{AppState, Device, Gui, hardware, settings_page, theme};
use crate::lan::Route;
use crate::media;
use crate::profile::{FpsPreference, Profile};

const LABEL: f32 = 88.0;

impl Gui {
    pub(super) fn inspector_panel(
        &mut self,
        ui: &mut Ui,
        net: &Network,
        launcher_xid: Option<u32>,
    ) {
        egui::ScrollArea::vertical()
            .id_salt("inspector")
            .auto_shrink(false)
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(18, 16))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 8.0;
                        self.inspector_body(ui, net, launcher_xid);
                    });
            });
    }

    fn inspector_body(&mut self, ui: &mut Ui, net: &Network, launcher_xid: Option<u32>) {
        let ctx = ui.ctx().clone();
        let target = self.selection.device.clone();
        let local = self.this_computer_selected();
        let device = net
            .devices
            .iter()
            .find(|d| !self.manual_target && d.node.short_name() == target);
        let state = device.map(|d| d.state(self.remote_port, net.probe_port));
        let reachable = !local && (self.manual_target || state.is_some_and(showable));

        let width = ui.available_width();
        ui.allocate_ui_with_layout(
            vec2(width, 30.0),
            Layout::right_to_left(Align::Center),
            |ui| {
                let close = Button::icon_only(Icon::Close, "Close panel");
                if ui.add(close).clicked() {
                    self.inspector = Some(false);
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let title = RichText::new(&target).font(theme::semibold(20.0));
                    ui.add(egui::Label::new(title).truncate())
                        .on_hover_text(&target);
                });
            },
        );
        summary(ui, device, state, local);
        ui.add_space(2.0);

        if local {
            let text =
                "This is the computer you're using. Others connect to it while it's hosting.";
            ui.add(egui::Label::new(RichText::new(text).color(theme::MUTED)).wrap());
            ui.horizontal_wrapped(|ui| {
                if ui.add(Button::new("Arrange displays")).clicked() {
                    self.open_sheet(&ctx, Sheet::Displays, &target);
                }
                if ui.add(Button::new("Hosting settings")).clicked() {
                    self.page = Page::Settings;
                    self.section = settings_page::Section::ThisComputer;
                }
            });
            self.follow_load(&ctx, None);
            return;
        }

        self.desktop_buttons(ui, &target, device, state, reachable, launcher_xid);
        if let Some(AppState::Refused(why)) = state {
            ui.add(egui::Label::new(RichText::new(why).color(theme::RED)).wrap());
        }

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for (icon, label, sheet) in [
                (Icon::Folder, "Files", Sheet::Files),
                (Icon::Terminal, "Terminal", Sheet::Terminal),
                (Icon::Monitor, "Displays", Sheet::Displays),
            ] {
                let (ready, why) = match sheet {
                    Sheet::Terminal => (
                        device.is_some_and(super::terminal::can_open),
                        "This needs the computer to be online on Tailscale",
                    ),
                    _ => (reachable, "This needs the computer to be hosting"),
                };
                let button = Button::new(label).icon(icon).height(30.0);
                if ui
                    .add_enabled(ready, button)
                    .on_disabled_hover_text(why)
                    .clicked()
                {
                    self.open_sheet(&ctx, sheet, &target);
                }
            }
        });

        self.connect_options(ui, &target, device);

        // Keep the load stream while this target can take a connection.
        let expecting = showable_or_checking(state);
        let reading = self.follow_load(&ctx, reachable.then_some(target.as_str()));
        section(ui, "Hardware", true, |ui| {
            let controls = self.activity_stop.controls(&target);
            if let Some(event) = hardware::show(ui, &target, reading.as_ref(), expecting, &controls)
            {
                self.on_activity(&ctx, &target, event);
            }
        });
        section(ui, "Power and hosting", false, |ui| {
            self.power_options(ui, &target, device, state);
        });
    }

    fn desktop_buttons(
        &mut self,
        ui: &mut Ui,
        target: &str,
        device: Option<&Device>,
        state: Option<&AppState>,
        reachable: bool,
        launcher_xid: Option<u32>,
    ) {
        let ctx = ui.ctx().clone();
        if matches!(state, Some(AppState::Offline)) && self.can_wake(target, device) {
            // Waking is the only thing an offline computer can do.
            let name = format!("Wake {target}");
            let wake = Button::new("Wake")
                .name(&name)
                .kind(Kind::Primary)
                .height(38.0);
            if ui
                .add(wake)
                .on_hover_text("Send the Wake-on-LAN packet saved under Power…")
                .clicked()
            {
                self.wake_device(target.to_owned(), device);
            }
            return;
        }
        let desktop = self.desktop(target, matches!(state, Some(AppState::Busy)));
        ui.horizontal_wrapped(|ui| {
            let why = match state {
                Some(AppState::Checking) => "Checking whether this device is hosting",
                Some(AppState::Offline) => {
                    "This device is offline. Set up Wake-on-LAN under Power… to wake it from here"
                }
                Some(AppState::Refused(why)) => why.as_str(),
                _ => "Start hosting on that device and check the remote port in Settings",
            };
            let (label, name, hover, icon) = desktop.button(target);
            let mut button = Button::new(label)
                .name(&name)
                .kind(Kind::Primary)
                .height(38.0);
            if let Some(icon) = icon {
                button = button.icon(icon);
            }
            if ui
                .add_enabled(reachable, button)
                .on_hover_text(hover)
                .on_disabled_hover_text(why)
                .clicked()
            {
                self.run_primary(&ctx, target, &desktop, launcher_xid);
            }
            // Mute for this launcher's viewer.
            if let Some(i) = desktop.live {
                let status = self.sessions[i].proc.status();
                if status.audio {
                    let label = if status.muted { "Unmute" } else { "Mute" };
                    if ui
                        .add(Button::new(label).height(38.0))
                        .on_hover_text("Ctrl+Alt+M in the session window")
                        .clicked()
                    {
                        let command = if status.muted { "unmute" } else { "mute" };
                        self.sessions[i].proc.command(command);
                    }
                }
            }
            // Ends the session there, whichever computer is in it.
            if desktop.live.is_some() || desktop.busy {
                let ending = self
                    .end_session_job
                    .as_ref()
                    .is_some_and(|(d, _)| d == target);
                let label = if ending {
                    "Disconnecting…"
                } else {
                    "Disconnect"
                };
                let name = format!("Disconnect desktop session on {target}");
                let button = Button::new(label)
                    .name(&name)
                    .kind(Kind::Danger)
                    .height(38.0);
                if ui
                    .add_enabled(!ending, button)
                    .on_hover_text("End the session on this desktop, whichever computer is in it")
                    .clicked()
                {
                    self.disconnect(&ctx, target, device);
                }
            }
        });
        if desktop.live.is_some() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                for (keys, action) in view::KEYS {
                    widgets::key(ui, keys);
                    ui.label(RichText::new(action).small().color(theme::FAINT));
                }
            });
        }
    }

    /// How the next session to `target` opens, and what every session uses.
    pub(super) fn connect_options(&mut self, ui: &mut Ui, target: &str, device: Option<&Device>) {
        scope(ui, "Only for", target);
        let mut mode = self.profile_for(target);
        let previous = mode;
        field(ui, "Mode", "", |ui| {
            widgets::segmented(
                ui,
                &mut mode,
                "Mode",
                &[
                    (
                        Profile::Work,
                        "Work",
                        "Sharp text and UI clarity, using available bandwidth for clean redraws",
                    ),
                    (
                        Profile::Game,
                        "Game",
                        "Lowest input-to-photon latency, borderless fullscreen with captured relative mouse for 3D games, and game controller forwarding",
                    ),
                ],
            );
        });
        if mode != previous {
            self.set_profile_for(target, mode);
        }

        let mut fps = self.fps_for(target);
        let previous = fps;
        let effective = self.live_desktop_fps(target);
        let hover = "Auto keeps today's Game/hardware behavior; 60 always asks for 60; 120 asks \
                     for 120 when the decoder can. The host still clamps by path and mode.";
        field(ui, "Frame rate", hover, |ui| {
            widgets::segmented(
                ui,
                &mut fps,
                "FPS",
                &[
                    (
                        FpsPreference::Auto,
                        FpsPreference::Auto.label(),
                        "Ask for 120 in Game with a hardware decoder; otherwise 60",
                    ),
                    (
                        FpsPreference::Fps60,
                        FpsPreference::Fps60.label(),
                        "Always request 60 fps",
                    ),
                    (
                        FpsPreference::Fps120,
                        FpsPreference::Fps120.label(),
                        "Request 120 fps when the decoder can; the host still clamps",
                    ),
                ],
            );
            if let Some(effective) = effective {
                let note = RichText::new(format!("Now {effective:.0}"))
                    .small()
                    .color(theme::MUTED);
                let response = ui.label(note);
                if fps == FpsPreference::Fps120 && effective + 0.5 < 120.0 {
                    response
                        .on_hover_text("The host clamped this below 120 by path, mode, or decoder");
                }
            }
        });
        if fps != previous {
            self.set_fps_for(target, fps);
        }

        if let Some(device) = device.filter(|d| d.displays.screens.len() > 1) {
            self.monitor_picker(ui, target, device);
        }

        let route = self.route;
        let hover = "Shared with this device, which uses it to connect back";
        field(ui, "Connect over", hover, |ui| {
            widgets::segmented(
                ui,
                &mut self.route,
                "Connect over",
                &[
                    (
                        Route::Auto,
                        "Auto",
                        "Stream over your LAN when both computers share a subnet, otherwise over \
                         Tailscale",
                    ),
                    (
                        Route::Lan,
                        "LAN",
                        "Stream over your LAN. Fails instead of using Tailscale",
                    ),
                    (
                        Route::Tailscale,
                        "Tailscale",
                        "Always stream through Tailscale",
                    ),
                ],
            );
        });
        if self.route != route {
            self.choose_route(ui.ctx());
        }

        scope(ui, "For", "every computer");
        let mut picture = self.picture;
        let hover = "Contrast and color on this computer. An open session updates immediately";
        field(ui, "Picture", hover, |ui| {
            ui.add(widgets::switch(&mut picture.contrast, "Contrast"))
                .on_hover_text("Raise contrast. Subtle is 1.025, Strong is 1.08");
            ui.add(widgets::switch(&mut picture.color, "Color"))
                .on_hover_text("Raise saturation. Subtle is 1.04, Strong is 1.12");
        });
        if picture.contrast || picture.color {
            field(ui, "", "", |ui| {
                widgets::segmented(
                    ui,
                    &mut picture.strength,
                    "Picture strength",
                    &[
                        (
                            media::PictureStrength::Subtle,
                            "Subtle",
                            "Small lift: contrast 1.025, color 1.04",
                        ),
                        (
                            media::PictureStrength::Strong,
                            "Strong",
                            "Larger lift: contrast 1.08, color 1.12",
                        ),
                    ],
                );
            });
        }
        if picture != self.picture {
            self.picture = picture;
            self.push_picture();
        }
        field(ui, "Control", "", |ui| {
            ui.add(widgets::switch(&mut self.view_only, "View only"))
                .on_hover_text("Watch without sending keyboard or mouse input");
        });
        field(ui, "Game mode", "", |ui| {
            ui.add(widgets::switch(&mut self.game_fullscreen, "Fullscreen"))
                .on_hover_text(
                    "Start Game sessions in borderless fullscreen (Ctrl+Alt+F toggles anytime)",
                );
        });
    }

    /// Monitor menu for a host that reported more than one screen.
    fn monitor_picker(&mut self, ui: &mut Ui, target: &str, device: &Device) {
        let screens = &device.displays.screens;
        let saved = self.monitor_for(target);
        // Only clear when the host reported a non-empty list that no longer
        // includes the saved name. An empty probe must not wipe the preference.
        if !screens.is_empty()
            && saved
                .as_ref()
                .is_some_and(|name| screens.iter().all(|screen| &screen.name != name))
        {
            self.set_monitor_for(target, None);
        }
        let saved = self.monitor_for(target);
        let label = |screen: &crate::proto::HostDisplay| {
            let name = crate::displays::friendly_name(screen);
            if screen.primary {
                format!("{name} {}x{}, primary", screen.width, screen.height)
            } else {
                format!("{name} {}x{}", screen.width, screen.height)
            }
        };
        let caption = if let Some(name) = saved.as_deref()
            && let Some(screen) = screens.iter().find(|screen| screen.name == name)
        {
            label(screen)
        } else if device.displays.whole {
            "All displays".to_string()
        } else {
            "Default".to_string()
        };
        let mut chosen = saved.clone();
        let hover = "Which screen to capture. Also set by clicking a display under Displays.";
        field(ui, "Monitor", hover, |ui| {
            let response = egui::ComboBox::from_id_salt(("host-monitor", target))
                .width(ui.available_width() - 8.0)
                .truncate()
                .selected_text(caption)
                .show_ui(ui, |ui| {
                    if device.displays.whole {
                        ui.selectable_value(&mut chosen, None, "All displays");
                    }
                    for screen in screens {
                        ui.selectable_value(&mut chosen, Some(screen.name.clone()), label(screen));
                    }
                });
            response.response.on_hover_text(if device.displays.whole {
                "All displays captures the whole desktop. A named monitor captures only that screen."
            } else {
                "Default is the monitor this computer already captures. Pick one to choose."
            });
        });
        if chosen != saved {
            self.set_monitor_for(target, chosen);
        }
    }

    fn power_options(
        &mut self,
        ui: &mut Ui,
        target: &str,
        device: Option<&Device>,
        state: Option<&AppState>,
    ) {
        ui.horizontal_wrapped(|ui| {
            if ui
                .add(Button::new("Power…"))
                .on_hover_text("Sleep, restart, shut down or wake this computer")
                .clicked()
            {
                self.open_power_dialog(target.to_owned(), device);
            }
            let hosting = match state {
                Some(AppState::Ready | AppState::Busy) => true,
                Some(AppState::NotHosting) => false,
                _ => return,
            };
            let label = match &self.remote_host_job {
                Some((d, true, _)) if d == target => "Starting…",
                Some((d, false, _)) if d == target => "Stopping…",
                _ if hosting => "Stop hosting",
                _ => "Start hosting",
            };
            let button = Button::new(label).kind(if hosting { Kind::Danger } else { Kind::Normal });
            if ui
                .add_enabled(self.remote_host_job.is_none(), button)
                .on_hover_text(if hosting {
                    "Nobody can connect to this device until hosting starts again"
                } else {
                    "Enable Computer Link hosting on this device"
                })
                .on_disabled_hover_text("A hosting change is in progress")
                .clicked()
            {
                let addr = self.remote_addr(target, device);
                self.set_remote_hosting(ui.ctx(), target.to_owned(), addr, !hosting);
            }
        });
    }
}

/// The computer's state, then its system, address, path and build.
fn summary(ui: &mut Ui, device: Option<&Device>, state: Option<&AppState>, local: bool) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(10.0, 4.0);
        match state {
            Some(_) if local => {
                widgets::pill(ui, "This computer", theme::ACCENT, theme::ACCENT_SOFT);
            }
            Some(state) => {
                let (label, color, fill) = view::state_style(state);
                widgets::pill(ui, label, color, fill);
            }
            None => {
                widgets::pill(ui, "Typed address", theme::MUTED, theme::RAISED);
            }
        }
        let Some(device) = device else {
            return;
        };
        let muted = |text: &str| RichText::new(text).color(theme::MUTED);
        ui.label(muted(view::os_name(&device.node.os)));
        if device.node.online && !local {
            let (path, color) = view::path_label(&device.node.path());
            let color = if color == theme::AMBER {
                color
            } else {
                theme::MUTED
            };
            ui.label(RichText::new(path).color(color)).on_hover_text(
                match device.node.path() {
                    crate::tailnet::Path::Relay(_) => {
                        "Traffic goes through a Tailscale relay, which adds delay. The path stays encrypted"
                    }
                    crate::tailnet::Path::Direct(_) => "Direct Tailscale path (peer-to-peer).",
                    crate::tailnet::Path::Unknown => {
                        "Tailscale has not reported a path to this computer yet."
                    }
                },
            );
        }
        if let Some(ip) = device.node.ipv4() {
            ui.label(muted(&ip.to_string()).monospace());
        }
        view::build_label(ui, device);
    });
}

fn showable_or_checking(state: Option<&AppState>) -> bool {
    state.is_some_and(|s| showable(s) || *s == AppState::Checking)
}

/// Says which computers the settings under it apply to.
fn scope(ui: &mut Ui, lead: &str, what: &str) {
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(RichText::new(lead).small().color(theme::FAINT));
        let what = RichText::new(what).font(theme::semibold(11.5));
        ui.add(egui::Label::new(what).truncate());
    });
    widgets::rule(ui);
}

/// A setting: its label in a fixed column, then its control.
fn field(ui: &mut Ui, label: &str, hover: &str, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.set_min_height(30.0);
        let (rect, response) = ui.allocate_exact_size(vec2(LABEL, 30.0), Sense::hover());
        widgets::text(
            ui.painter(),
            rect.left_center(),
            egui::Align2::LEFT_CENTER,
            label,
            theme::regular(13.0),
            theme::MUTED,
            LABEL,
        );
        if !hover.is_empty() {
            response.on_hover_text(hover);
        }
        add(ui);
    });
}

fn section(ui: &mut Ui, title: &str, open: bool, add: impl FnOnce(&mut Ui)) {
    ui.add_space(6.0);
    widgets::rule(ui);
    egui::CollapsingHeader::new(RichText::new(title).font(theme::semibold(13.0)))
        .id_salt(title)
        .default_open(open)
        .show_unindented(ui, add);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tailnet::Node;
    use eframe::egui::Rect;

    #[test]
    fn monitor_menu_names_the_saved_screen_when_the_host_has_several() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.selection.device = "room-pc".into();
        app.set_monitor_for("room-pc", Some("HDMI-0".into()));
        let device = Device {
            node: Node {
                host_name: "room-pc".into(),
                online: true,
                ..Node::default()
            },
            app: AppState::Ready,
            lan: None,
            commit: None,
            can_update: false,
            displays: crate::proto::HostDisplays {
                whole: true,
                screens: vec![
                    crate::proto::HostDisplay {
                        index: 0,
                        name: "DP-1".into(),
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        primary: true,
                    },
                    crate::proto::HostDisplay {
                        index: 1,
                        name: "HDMI-0".into(),
                        x: 1920,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        primary: false,
                    },
                ],
            },
            choose_monitor: false,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(980.0, 420.0))),
                ..Default::default()
            },
            |ui| {
                app.connect_options(ui, "room-pc", Some(&device));
            },
        );
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        output.textures_delta.clear();
        assert!(
            texts.iter().any(|text| text == "Monitor"),
            "the monitor menu should be labelled; got {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.contains("HDMI-0")),
            "the saved monitor should be the closed value; got {texts:?}"
        );
    }
}
