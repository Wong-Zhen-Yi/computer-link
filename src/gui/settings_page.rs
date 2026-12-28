//! Full-page Settings view containing all app settings.

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Layout, Margin, RichText, Role, Sense,
    Stroke, StrokeKind, Ui, WidgetInfo, pos2, vec2,
};

use super::view::{Network, codec_setting, port_setting};
use super::widgets::{self, Button, Icon, Kind};
use super::{Gui, Route, theme};
use crate::profile::Profile;
use crate::{client, hosting, media};

const NAV_SPLIT_FROM: f32 = 700.0;
const NAV_WIDTH: f32 = 196.0;
const CONTENT_MAX_WIDTH: f32 = 760.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(super) enum SettingsSection {
    #[default]
    All,
    Hosting,
    Viewer,
    Network,
    Files,
    Terminal,
    App,
}

impl SettingsSection {
    const ALL: [Self; 7] = [
        Self::All,
        Self::Hosting,
        Self::Viewer,
        Self::Network,
        Self::Files,
        Self::Terminal,
        Self::App,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All settings",
            Self::Hosting => "Hosting",
            Self::Viewer => "Viewer & screen",
            Self::Network => "Connection & network",
            Self::Files => "Files & transfers",
            Self::Terminal => "Terminal & logs",
            Self::App => "Diagnostics & app",
        }
    }

    fn shows(self, section: Self) -> bool {
        self == Self::All || self == section
    }
}

impl Gui {
    pub(super) fn show_settings_page(&mut self, ui: &mut Ui, net: &Network) {
        self.ensure_capabilities(ui.ctx());
        if !self.has_open_modal()
            && !ui.ctx().egui_wants_keyboard_input()
            && ui.input(|i| i.key_pressed(egui::Key::Escape))
        {
            self.settings_open = false;
            return;
        }

        // Top page header bar.
        ui.horizontal(|ui| {
            ui.set_width(ui.available_width());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(Button::new("Back").icon(Icon::Close).kind(Kind::Normal))
                    .on_hover_text("Return to devices (Esc)")
                    .clicked()
                {
                    self.settings_open = false;
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(RichText::new("Settings").font(theme::semibold(18.0)));
                        ui.add(
                            egui::Label::new(
                                RichText::new("All Computer Link settings for this computer")
                                    .small()
                                    .color(theme::MUTED),
                            )
                            .truncate(),
                        );
                    });
                });
            });
        });
        ui.add_space(6.0);
        widgets::rule(ui);
        ui.add_space(6.0);

        let wide = ui.available_width() >= NAV_SPLIT_FROM;
        if wide {
            egui::Panel::left("settings_nav")
                .exact_size(NAV_WIDTH)
                .resizable(false)
                .frame(egui::Frame::new().inner_margin(Margin {
                    left: 0,
                    right: 14,
                    top: 2,
                    bottom: 4,
                }))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("settings_nav_scroll")
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            for section in SettingsSection::ALL {
                                let selected = self.settings_section == section;
                                if nav_item(ui, section.label(), selected).clicked() {
                                    self.settings_section = section;
                                }
                            }
                        });
                });
        }

        egui::ScrollArea::vertical()
            .id_salt("settings_page_scroll")
            .auto_shrink(false)
            .show(ui, |ui| {
                let width = ui.available_width().min(CONTENT_MAX_WIDTH);
                ui.vertical(|ui| {
                    ui.set_width(width);
                    ui.set_max_width(width);
                    ui.spacing_mut().item_spacing.y = 12.0;

                    if !wide {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                            for section in SettingsSection::ALL {
                                let selected = self.settings_section == section;
                                let kind = if selected {
                                    Kind::Primary
                                } else {
                                    Kind::Normal
                                };
                                if ui
                                    .add(Button::new(section.label()).kind(kind).height(26.0))
                                    .clicked()
                                {
                                    self.settings_section = section;
                                }
                            }
                        });
                    }

                    let section = self.settings_section;
                    if section.shows(SettingsSection::Hosting) {
                        self.settings_hosting_section(ui);
                    }
                    if section.shows(SettingsSection::Viewer) {
                        self.settings_viewer_section(ui);
                    }
                    if section.shows(SettingsSection::Network) {
                        self.settings_network_section(ui, net);
                    }
                    if section.shows(SettingsSection::Files) {
                        self.settings_files_section(ui);
                    }
                    if section.shows(SettingsSection::Terminal) {
                        self.settings_terminal_section(ui);
                    }
                    if section.shows(SettingsSection::App) {
                        self.settings_app_section(ui);
                    }
                });
            });
    }

    fn settings_hosting_section(&mut self, ui: &mut Ui) {
        section_card(
            ui,
            "Hosting",
            "Control how this computer accepts incoming desktop, file, and clipboard connections.",
            |ui| {
                let hosting = self.is_hosting();
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                let changing = self.host_job.is_running();
                #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
                let changing = false;

                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                {
                    let (status_text, detail, color) = match &self.host {
                        hosting::State::Stopped => ("Hosting stopped", String::new(), theme::FAINT),
                        hosting::State::Starting => ("Starting host…", String::new(), theme::AMBER),
                        hosting::State::Waiting(why) => {
                            ("Waiting for Tailscale", why.clone(), theme::AMBER)
                        }
                        hosting::State::Ready(addr) => {
                            ("Ready for connections", addr.clone(), theme::GREEN)
                        }
                        hosting::State::Busy(who) => {
                            ("Desktop session in progress", who.clone(), theme::GREEN)
                        }
                        hosting::State::Blocked(why) => {
                            ("Hosting blocked", why.clone(), theme::RED)
                        }
                    };
                    #[cfg(target_os = "linux")]
                    let wayland_blocked = !hosting && hosting::is_wayland_session();
                    #[cfg(not(target_os = "linux"))]
                    let wayland_blocked = false;
                    let mut toggle_hosting = false;
                    ui.horizontal_wrapped(|ui| {
                        widgets::dot(ui, color);
                        ui.label(RichText::new(status_text).font(theme::semibold(13.0)));
                        if !detail.is_empty() {
                            ui.label(RichText::new(&detail).small().color(theme::MUTED));
                        }
                        let action = if hosting {
                            "Stop hosting"
                        } else {
                            "Start hosting"
                        };
                        if ui
                            .add_enabled(!changing && !wayland_blocked, Button::new(action))
                            .clicked()
                        {
                            toggle_hosting = true;
                        }
                    });
                    if wayland_blocked {
                        ui.label(
                            "Hosting requires X11. Sign out and choose an X11/Xorg session at login.",
                        );
                    }
                    if toggle_hosting {
                        if hosting {
                            self.host_action(ui.ctx(), hosting::stop());
                        } else {
                            self.host_action(ui.ctx(), hosting::start());
                        }
                    }

                    let transferring = !self.active_host_transfers().is_empty();
                    self.pool_control.show(ui, transferring);
                    let mut enabled = self.settings.autostart;
                    ui.horizontal_wrapped(|ui| {
                        let toggle = widgets::switch(&mut enabled, "Host at sign-in");
                        if ui.add_enabled(!changing, toggle).changed() {
                            self.host_action(ui.ctx(), hosting::set_autostart(enabled));
                        }
                        if self.settings.autostart
                            && super::view::unregistered(&self.registration)
                            && ui
                                .add_enabled(
                                    !changing,
                                    Button::new("Register now").kind(Kind::Ghost).height(24.0),
                                )
                                .clicked()
                        {
                            self.host_action(ui.ctx(), hosting::set_autostart(true));
                        }
                    });
                    if self.settings.autostart && super::view::unregistered(&self.registration) {
                        let text = RichText::new(
                            "Saved as on in settings, but not registered with your OS sign-in \
                             items yet. Click Register now or turn this off.",
                        )
                        .small()
                        .color(theme::AMBER);
                        ui.add(egui::Label::new(text).wrap());
                    } else if self.settings.autostart
                        && !matches!(self.registration.as_str(), "" | "Enabled")
                    {
                        let text = RichText::new(format!(
                            "Saved as on in settings, but sign-in hosting is inactive: {}",
                            self.registration
                        ))
                        .small()
                        .color(theme::AMBER);
                        ui.add(egui::Label::new(text).wrap());
                    } else if super::view::unregistered(&self.registration) {
                        let text = RichText::new(
                            "Not registered with your OS sign-in items yet. Turn this on to \
                             register.",
                        )
                        .small()
                        .color(theme::MUTED);
                        ui.add(egui::Label::new(text).wrap());
                    } else if !matches!(self.registration.as_str(), "" | "Off" | "Enabled") {
                        let text = RichText::new(&self.registration)
                            .small()
                            .color(theme::MUTED);
                        ui.add(egui::Label::new(text).wrap());
                    }
                    let power_running = hosting::power_agent_running().unwrap_or(false);
                    ui.horizontal_wrapped(|ui| {
                        widgets::dot(
                            ui,
                            if power_running {
                                theme::GREEN
                            } else {
                                theme::FAINT
                            },
                        );
                        ui.label(
                            RichText::new(if power_running {
                                "Phone power service running"
                            } else {
                                "Phone power service stopped"
                            })
                            .small()
                            .color(theme::MUTED),
                        );
                        if power_running {
                            if ui
                                .add(Button::new("Stop").kind(Kind::Ghost).height(24.0))
                                .on_hover_text(
                                    "Stop the background phone power service and keep it off",
                                )
                                .clicked()
                            {
                                let previous = self.settings.clone();
                                self.settings.power_agent = false;
                                self.save_host_settings(previous);
                                if let Err(e) = hosting::stop_power_agent_blocking() {
                                    self.notice = Some(format!(
                                        "Could not stop the phone power service: {e:#}"
                                    ));
                                }
                            }
                        } else if ui
                            .add(Button::new("Start").kind(Kind::Ghost).height(24.0))
                            .on_hover_text(
                                "Start the background phone power and remote-hosting helper",
                            )
                            .clicked()
                        {
                            let exe = {
                                #[cfg(any(target_os = "linux", target_os = "macos"))]
                                {
                                    hosting::binary_path()
                                        .ok()
                                        .filter(|p| p.is_file())
                                        .or_else(|| std::env::current_exe().ok())
                                }
                                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                                {
                                    std::env::current_exe().ok()
                                }
                            };
                            if let Some(exe) = exe {
                                match crate::phone::start(&exe) {
                                    Ok(()) => {
                                        let previous = self.settings.clone();
                                        self.settings.power_agent = true;
                                        self.save_host_settings(previous);
                                    }
                                    Err(e) => {
                                        self.notice = Some(format!(
                                            "Could not start the phone power service: {e:#}"
                                        ));
                                    }
                                }
                            }
                        }
                    });
                    ui.add_space(4.0);
                }

                #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
                {
                    self.foreground_host_controls(ui);
                    ui.add_space(4.0);
                }

                if hosting {
                    let text = "Stop hosting to change the port or encoder. They apply when hosting starts.";
                    ui.add(
                        egui::Label::new(RichText::new(text).small().color(theme::MUTED)).wrap(),
                    );
                }
                ui.add_enabled_ui(!hosting && !changing, |ui| {
                    let previous = self.settings.clone();
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;
                        port_setting(ui, "Host port", &mut self.settings.port);
                        let encoders = self
                            .capabilities
                            .as_ref()
                            .and_then(|r| r.as_ref().ok())
                            .map_or(&[][..], |c| &c.encoders);
                        codec_setting(ui, "Encoder", &mut self.settings.encoder, encoders);
                    });
                    if self.settings.port != previous.port
                        || self.settings.encoder != previous.encoder
                    {
                        self.save_host_settings(previous);
                    }
                });

                ui.add_enabled_ui(!changing, |ui| {
                    let previous = self.settings.clone();
                    ui.add(widgets::switch(
                        &mut self.settings.clipboard_sync,
                        "Sync clipboard across devices",
                    ))
                    .on_hover_text(
                        "Keep plain-text copies synced in the background with your other online \
                         hosting devices, even when Computer Link's window is closed",
                    );
                    if self.settings.clipboard_sync != previous.clipboard_sync {
                        self.save_host_settings(previous);
                    }
                });

                ui.add_space(4.0);
                widgets::rule(ui);
                ui.add_space(2.0);

                ui.label(
                    RichText::new("Device trust & approval")
                        .font(theme::semibold(12.5))
                        .color(theme::TEXT),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "By default, any untagged device signed in to your Tailscale user has \
                             full control when hosting is on. Turn on per-device approval to \
                             require explicit approval here (or with `cl trust approve`) before a \
                             device can connect.",
                        )
                        .small()
                        .color(theme::MUTED),
                    )
                    .wrap(),
                );
                {
                    let previous = self.settings.clone();
                    ui.add(widgets::switch(
                        &mut self.settings.require_device_approval,
                        "Require per-device approval",
                    ))
                    .on_hover_text(
                        "Block unapproved Tailscale devices and saved LAN pairings until you \
                         approve them on this computer",
                    );
                    if self.settings.require_device_approval != previous.require_device_approval {
                        self.save_host_settings(previous);
                        self.refresh_trust_store();
                    }
                }

                let mut trust_changed = false;
                if !self.trust_store.pending.is_empty() {
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("Pending approval")
                            .small()
                            .font(theme::semibold(12.0))
                            .color(theme::AMBER),
                    );
                    let pending = self.trust_store.pending.clone();
                    for item in pending {
                        ui.horizontal_wrapped(|ui| {
                            widgets::dot(ui, theme::AMBER);
                            ui.label(RichText::new(&item.device_name).font(theme::semibold(12.5)));
                            if !item.node_id.is_empty() {
                                ui.label(
                                    RichText::new(&item.node_id)
                                        .font(theme::mono(11.0))
                                        .color(theme::FAINT),
                                );
                            }
                            if !item.login.is_empty() {
                                ui.label(RichText::new(&item.login).small().color(theme::MUTED));
                            }
                            let key = if item.node_id.is_empty() {
                                item.device_name.as_str()
                            } else {
                                item.node_id.as_str()
                            };
                            if ui
                                .add(Button::new("Approve").kind(Kind::Primary).height(24.0))
                                .clicked()
                            {
                                match crate::trust::approve(key) {
                                    Ok(_) => trust_changed = true,
                                    Err(e) => {
                                        self.notice = Some(format!(
                                            "Could not approve {}: {e:#}",
                                            item.device_name
                                        ));
                                    }
                                }
                            }
                            if ui
                                .add(Button::new("Dismiss").kind(Kind::Ghost).height(24.0))
                                .clicked()
                            {
                                match crate::trust::dismiss_pending(key) {
                                    Ok(_) => trust_changed = true,
                                    Err(e) => {
                                        self.notice = Some(format!(
                                            "Could not dismiss {}: {e:#}",
                                            item.device_name
                                        ));
                                    }
                                }
                            }
                        });
                    }
                }

                if !self.trust_store.approved.is_empty() {
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("Approved devices")
                            .small()
                            .font(theme::semibold(12.0))
                            .color(theme::TEXT),
                    );
                    let approved = self.trust_store.approved.clone();
                    for item in approved {
                        ui.horizontal_wrapped(|ui| {
                            widgets::dot(ui, theme::GREEN);
                            ui.label(RichText::new(&item.device_name).font(theme::semibold(12.5)));
                            if !item.node_id.is_empty() {
                                ui.label(
                                    RichText::new(&item.node_id)
                                        .font(theme::mono(11.0))
                                        .color(theme::FAINT),
                                );
                            }
                            let key = if item.node_id.is_empty() {
                                item.device_name.as_str()
                            } else {
                                item.node_id.as_str()
                            };
                            if ui
                                .add(Button::new("Revoke").kind(Kind::Ghost).height(24.0))
                                .on_hover_text(
                                    "Revoke this device's approval and forget its saved LAN pairing",
                                )
                                .clicked()
                            {
                                match crate::trust::revoke(key) {
                                    Ok(_) => trust_changed = true,
                                    Err(e) => {
                                        self.notice = Some(format!(
                                            "Could not revoke {}: {e:#}",
                                            item.device_name
                                        ));
                                    }
                                }
                            }
                        });
                    }
                } else if self.settings.require_device_approval {
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "No devices approved yet. When another device connects, it will \
                                 appear here for approval (or run `cl trust approve <device>`).",
                            )
                            .small()
                            .color(theme::MUTED),
                        )
                        .wrap(),
                    );
                }

                if trust_changed {
                    self.refresh_trust_store();
                }
            },
        );
    }

    fn settings_viewer_section(&mut self, ui: &mut Ui) {
        section_card(
            ui,
            "Viewer & screen",
            "Defaults for viewing remote desktops on this computer.",
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    ui.label(RichText::new("Default mode").color(theme::MUTED))
                        .on_hover_text(
                            "Used for devices without a saved mode yet. Individual devices can \
                             still override this on their Screen card.",
                        );
                    widgets::segmented(
                        ui,
                        &mut self.default_profile,
                        "Default mode",
                        &[
                            (
                                Profile::Work,
                                "Work",
                                "Sharp text and UI clarity, using available bandwidth for clean redraws",
                            ),
                            (
                                Profile::Game,
                                "Game",
                                "Lowest input-to-photon latency, borderless fullscreen, the mouse captured while a game hides its pointer, and game controller forwarding",
                            ),
                        ],
                    );
                });

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 16.0;
                    ui.add(widgets::switch(&mut self.view_only, "View only"))
                        .on_hover_text("Watch without sending keyboard or mouse input");
                    ui.add(widgets::switch(
                        &mut self.game_fullscreen,
                        "Start Game sessions in fullscreen",
                    ))
                    .on_hover_text(
                        "Start Game sessions in borderless fullscreen (Ctrl+Alt+F toggles anytime)",
                    );
                });

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    ui.label(RichText::new("Send Alt+Tab").color(theme::MUTED))
                        .on_hover_text(
                            "When Alt+Tab, the Windows key and Cmd+Tab go to the other computer \
                             instead of this one. Ctrl+Alt+K switches it during a session.",
                        );
                    widgets::segmented(
                        ui,
                        &mut self.system_keys,
                        "Send Alt+Tab",
                        &[
                            (
                                client::SystemKeys::Fullscreen,
                                client::SystemKeys::Fullscreen.label(),
                                "Only while the session is fullscreen. In a window, Alt+Tab switches windows on this computer",
                            ),
                            (
                                client::SystemKeys::Always,
                                client::SystemKeys::Always.label(),
                                "Whenever the session window is in front",
                            ),
                            (
                                client::SystemKeys::Never,
                                client::SystemKeys::Never.label(),
                                "Alt+Tab and the Windows key always act on this computer",
                            ),
                        ],
                    );
                });

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                    self.picture_controls(ui);
                });

                ui.horizontal_wrapped(|ui| {
                    let decoders = self
                        .capabilities
                        .as_ref()
                        .and_then(|r| r.as_ref().ok())
                        .map_or(&[][..], |c| &c.decoders);
                    codec_setting(ui, "Decoder", &mut self.decoder, decoders);
                });
            },
        );
    }

    fn settings_network_section(&mut self, ui: &mut Ui, net: &Network) {
        section_card(
            ui,
            "Connection & network",
            "How this computer connects to peers, Tailscale, local Wi-Fi, and phone controls.",
            |ui| {
                let previous_route = self.route;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    ui.label(RichText::new("Connect over").color(theme::MUTED));
                    widgets::segmented(
                        ui,
                        &mut self.route,
                        "Connect over",
                        &[
                            (
                                Route::Auto,
                                "Auto",
                                "Prefer local Wi-Fi/Ethernet when on the same network, otherwise \
                                 use Tailscale",
                            ),
                            (
                                Route::Lan,
                                "LAN only",
                                "Connect only over local Wi-Fi/Ethernet. Fails instead of using \
                                 Tailscale",
                            ),
                            (
                                Route::Tailscale,
                                "Tailscale only",
                                "Connect over your Tailscale network from anywhere",
                            ),
                        ],
                    );
                    port_setting(ui, "Remote port", &mut self.remote_port);
                });
                if self.route != previous_route {
                    self.choose_route(ui.ctx());
                }

                ui.add_space(4.0);
                widgets::rule(ui);
                ui.add_space(2.0);

                let ts_summary = if let Some(err) = &net.error {
                    format!("Tailscale unavailable: {err}")
                } else if let Some(me) = &net.me {
                    if let Some(ip) = me.ipv4() {
                        format!("Connected as {} ({ip})", me.short_name())
                    } else {
                        format!("Connected as {}", me.short_name())
                    }
                } else {
                    "Tailscale status not loaded yet".to_owned()
                };
                ui.add(
                    egui::Label::new(RichText::new(ts_summary).small().color(theme::MUTED)).wrap(),
                );

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                    if ui
                        .add(Button::new("Tailscale settings…").kind(Kind::Normal))
                        .on_hover_text(
                            "Connect, sign in, or change Tailscale settings via the Tailscale CLI",
                        )
                        .clicked()
                    {
                        self.tailscale.open(self.rt.handle(), ui.ctx());
                    }

                    #[cfg(any(target_os = "linux", windows))]
                    if self.launcher.is_some()
                        && ui
                            .add(Button::new("Internet sharing…").kind(Kind::Normal))
                            .on_hover_text("Share this computer's internet over Ethernet")
                            .clicked()
                    {
                        self.internet_sharing.open(ui.ctx());
                    }

                    if ui
                        .add(Button::new("Phone panel…").kind(Kind::Normal))
                        .on_hover_text("Control sleep, wake, restart and shutdown from your phone")
                        .clicked()
                    {
                        self.phone_panel = Some(Default::default());
                    }
                });
            },
        );
    }

    fn settings_files_section(&mut self, ui: &mut Ui) {
        section_card(
            ui,
            "Files & transfers",
            "Where incoming files are saved and how fast transfers can run.",
            |ui| {
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                let changing = self.host_job.is_running();
                #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
                let changing = false;

                ui.add_enabled_ui(!changing, |ui| {
                    let received_label = ui.add(
                        egui::Label::new(
                            RichText::new("Received files folder")
                                .font(theme::semibold(12.5))
                                .color(theme::TEXT),
                        )
                        .wrap(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Files your other devices send to this computer are saved here.",
                            )
                            .small()
                            .color(theme::MUTED),
                        )
                        .wrap(),
                    );

                    let mut change = None;
                    match &self.settings.received {
                        Some(folder) => {
                            ui.add(egui::Label::new(folder.display().to_string()).wrap());
                            ui.horizontal(|ui| {
                                if !folder.is_dir() {
                                    ui.label(
                                        RichText::new("Unavailable")
                                            .color(ui.visuals().error_fg_color),
                                    );
                                }
                                if ui.small_button("Use Downloads").clicked() {
                                    change = Some(None);
                                }
                            });
                        }
                        None => {
                            let downloads = crate::transfer::downloads()
                                .map(|d| d.display().to_string())
                                .unwrap_or_else(|e| e.to_string());
                            ui.add(egui::Label::new(format!("Downloads: {downloads}")).wrap());
                        }
                    }

                    ui.horizontal_wrapped(|ui| {
                        let edit = ui
                            .add(
                                egui::TextEdit::singleline(&mut self.received_folder)
                                    .hint_text("Folder path, such as ~/Received")
                                    .desired_width(260.0),
                            )
                            .labelled_by(received_label.id);
                        let enter =
                            edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let path = self.received_folder.trim();
                        if (ui
                            .add_enabled(!path.is_empty(), egui::Button::new("Use folder"))
                            .clicked()
                            || enter)
                            && !path.is_empty()
                        {
                            match crate::transfer::chosen_folder(path) {
                                Ok(folder) => change = Some(Some(folder)),
                                Err(e) => self.notice = Some(format!("{e:#}")),
                            }
                        }
                        if ui
                            .add_enabled(self.picking.is_none(), egui::Button::new("Browse…"))
                            .clicked()
                        {
                            self.pick(ui.ctx(), super::Pick::ReceivedFolder);
                        }
                    });
                    if let Some(folder) = change {
                        self.set_received(folder);
                    }
                });

                ui.add_space(4.0);
                widgets::rule(ui);
                ui.add_space(2.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Transfer speed limit").color(theme::MUTED));
                    super::files::speed_limit_button(
                        ui,
                        &mut self.transfer_speed_limit_mbps,
                        &mut self.speed_limit_input,
                    );
                });

                ui.add_space(4.0);
                widgets::rule(ui);
                ui.add_space(2.0);

                ui.label(
                    RichText::new("Transfers tab style")
                        .font(theme::semibold(12.5))
                        .color(theme::TEXT),
                );
                let styles = [
                    (
                        super::transfers::TransfersLayout::SelectionFirst,
                        "Selection-first",
                        "Stage files, folders, or pasted text first, then confirm Send on the selected device",
                    ),
                    (
                        super::transfers::TransfersLayout::Detailed,
                        "Detailed",
                        "Classic drop zone with quick-send toolbar buttons and full cards",
                    ),
                ];
                widgets::segmented(
                    ui,
                    &mut self.transfers_layout,
                    "Transfers tab style",
                    &styles,
                );
                let style_hint = match self.transfers_layout {
                    super::transfers::TransfersLayout::SelectionFirst => {
                        "Default. Pick, drop, or paste files to review them first, then confirm \
                         Send on the selected device."
                    }
                    super::transfers::TransfersLayout::Detailed => {
                        "Classic drop zone with quick-send toolbar buttons and full destination \
                         and activity cards."
                    }
                };
                ui.add(
                    egui::Label::new(RichText::new(style_hint).small().color(theme::MUTED)).wrap(),
                );
            },
        );
    }

    fn settings_terminal_section(&mut self, ui: &mut Ui) {
        section_card(
            ui,
            "Terminal & logs",
            "Terminal text scaling and diagnostic logging for new sessions.",
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Terminal zoom").color(theme::MUTED));
                    let pct = format!("{:.0}%", self.terminal.zoom * 100.0);
                    if ui
                        .add_enabled(
                            self.terminal.zoom > super::terminal::ZOOM_RANGE.start() + 0.01,
                            Button::new("−").height(26.0),
                        )
                        .on_hover_text("Decrease terminal font zoom")
                        .clicked()
                    {
                        self.terminal.zoom =
                            ((self.terminal.zoom - super::terminal::ZOOM_STEP) * 10.0).round()
                                / 10.0;
                        self.terminal.zoom = self.terminal.zoom.clamp(
                            *super::terminal::ZOOM_RANGE.start(),
                            *super::terminal::ZOOM_RANGE.end(),
                        );
                    }
                    ui.label(RichText::new(pct).font(theme::mono(12.5)));
                    if ui
                        .add_enabled(
                            self.terminal.zoom < super::terminal::ZOOM_RANGE.end() - 0.01,
                            Button::new("+").height(26.0),
                        )
                        .on_hover_text("Increase terminal font zoom")
                        .clicked()
                    {
                        self.terminal.zoom =
                            ((self.terminal.zoom + super::terminal::ZOOM_STEP) * 10.0).round()
                                / 10.0;
                        self.terminal.zoom = self.terminal.zoom.clamp(
                            *super::terminal::ZOOM_RANGE.start(),
                            *super::terminal::ZOOM_RANGE.end(),
                        );
                    }
                    if (self.terminal.zoom - 1.0).abs() > f32::EPSILON
                        && ui
                            .add(Button::new("Reset").kind(Kind::Ghost).height(26.0))
                            .clicked()
                    {
                        self.terminal.zoom = 1.0;
                    }
                });

                ui.add(widgets::switch(
                    &mut self.debug_logs,
                    "Debug logs for new sessions",
                ))
                .on_hover_text("Write verbose logs for sessions started from this window");
            },
        );
    }

    fn settings_app_section(&mut self, ui: &mut Ui) {
        section_card(
            ui,
            "Diagnostics & app",
            "Media hardware support, updates, setup checks, and app lifecycle.",
            |ui| {
                self.tools.show(ui, self.remote_port);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("Computer Link {}", crate::update::version_label()))
                            .font(theme::semibold(13.0)),
                    );
                    if let Some(commit) = crate::update::commit() {
                        ui.label(
                            RichText::new(format!("({commit})"))
                                .font(theme::mono(11.5))
                                .color(theme::FAINT),
                        );
                    }
                    if self.launcher.is_some() {
                        self.update_control(ui);
                    }
                });

                {
                    let previous = self.settings.clone();
                    ui.add(widgets::switch(
                        &mut self.settings.auto_update,
                        "Automatically check and install updates",
                    ))
                    .on_hover_text(
                        "Check GitHub main in the background and allow updates requested by your other \
                         trusted computers. You can still check for updates locally when this is off.",
                    );
                    if self.settings.auto_update != previous.auto_update {
                        self.save_host_settings(previous);
                    }
                }

                ui.add_space(2.0);
                match &self.capabilities {
                    Some(Ok(c)) => {
                        ui.label(
                            RichText::new(format!(
                                "H.264 encoders: {}",
                                media::format_candidates(&c.encoders)
                            ))
                            .small()
                            .color(theme::MUTED),
                        );
                        ui.label(
                            RichText::new(format!(
                                "H.264 decoders: {}",
                                media::format_candidates(&c.decoders)
                            ))
                            .small()
                            .color(theme::MUTED),
                        );
                        ui.label(
                            RichText::new(if c.desktop_audio {
                                "Desktop audio capture is supported on this OS"
                            } else {
                                "Desktop audio capture is unavailable on this OS"
                            })
                            .small()
                            .color(theme::MUTED),
                        );
                    }
                    Some(Err(e)) => {
                        ui.colored_label(ui.visuals().error_fg_color, format!("{e:#}"));
                    }
                    None => {
                        ui.label(
                            RichText::new("Detecting local H.264 codecs…")
                                .small()
                                .color(theme::MUTED),
                        );
                    }
                }

                ui.add_space(4.0);
                widgets::rule(ui);
                ui.add_space(2.0);

                let idle = self.idle_for_restart();
                let mut open_setup = false;
                let mut uninstall = false;
                let mut restart = false;

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                    if ui
                        .add(Button::new("Setup and diagnostics…").kind(Kind::Normal))
                        .on_hover_text(
                            "Check what Computer Link needs here, and fix what is missing",
                        )
                        .clicked()
                    {
                        open_setup = true;
                    }
                    if self.launcher.is_some()
                        && ui
                            .add_enabled(
                                idle,
                                Button::new("Restart Computer Link").kind(Kind::Normal),
                            )
                            .on_disabled_hover_text(
                                "Stop the open sessions and backups first. Restarting would end them",
                            )
                            .clicked()
                    {
                        restart = true;
                    }
                    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                    if ui
                        .add(Button::new("Uninstall…").kind(Kind::Danger))
                        .on_hover_text("Remove Computer Link from this account")
                        .clicked()
                    {
                        open_setup = true;
                        uninstall = true;
                    }
                });

                if uninstall {
                    self.setup_uninstall();
                }
                if open_setup {
                    self.open_setup(ui.ctx());
                }
                if restart {
                    self.restart_app();
                }
            },
        );
    }

    pub(super) fn has_open_modal(&self) -> bool {
        if self.updates_dialog_open() {
            return true;
        }
        #[cfg(any(target_os = "linux", windows))]
        let internet_sharing = self.internet_sharing.is_open();
        #[cfg(not(any(target_os = "linux", windows)))]
        let internet_sharing = false;

        self.show_setup
            || self.tailscale.is_open()
            || internet_sharing
            || self.power_dialog.is_some()
            || self.phone_panel.is_some()
            || self.folder_sync.popup_open
            || self.remote_folder_picker.is_some()
    }
}

fn section_card(ui: &mut Ui, title: &str, subtitle: &str, body: impl FnOnce(&mut Ui)) {
    widgets::surface()
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.label(RichText::new(title).font(theme::semibold(14.5)));
            ui.add(egui::Label::new(RichText::new(subtitle).small().color(theme::MUTED)).wrap());
            ui.add_space(2.0);
            body(ui);
        });
}

fn nav_item(ui: &mut Ui, label: &str, selected: bool) -> egui::Response {
    let size = vec2(ui.available_width(), 32.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::Tab, true, selected, label));
    let hovered = response.hovered();
    let focused = response.has_focus();
    let (fill, border, ink) = if selected {
        (theme::SELECTED_FILL, theme::ACCENT, theme::TEXT)
    } else if hovered || focused {
        (theme::HOVER, theme::LINE_STRONG, theme::TEXT)
    } else {
        (Color32::TRANSPARENT, Color32::TRANSPARENT, theme::MUTED)
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(7),
        fill,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    let font = if selected {
        theme::semibold(13.0)
    } else {
        theme::regular(13.0)
    };
    ui.painter().text(
        pos2(rect.left() + 12.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        ink,
    );
    response.on_hover_cursor(CursorIcon::PointingHand)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Rect;

    fn empty_network() -> Network {
        Network {
            me: None,
            error: None,
            shields_up: false,
            devices: Default::default(),
            lan_pairings: Default::default(),
            refreshing: false,
            probe_port: None,
        }
    }

    fn collect_texts(output: &egui::FullOutput) -> Vec<String> {
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => out.push(t.galley.job.text.clone()),
                egui::Shape::Vec(shapes) => {
                    for s in shapes {
                        walk(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    #[test]
    fn header_shows_labeled_settings_button_at_wide_and_narrow_widths() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        let net = empty_network();

        for width in [1100.0_f32, 600.0_f32] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(width, 400.0))),
                    ..Default::default()
                },
                |ui| {
                    app.header(ui, &net);
                },
            );
            output.textures_delta.clear();
            let texts = collect_texts(&output);
            assert!(
                texts.iter().any(|t| t == "Settings"),
                "expected prominent 'Settings' label at width {width}, got: {texts:?}"
            );
        }
    }

    #[test]
    fn settings_page_displays_all_app_settings_sections() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.settings_open = true;
        app.settings_section = SettingsSection::All;
        let net = empty_network();

        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1040.0, 2400.0))),
                ..Default::default()
            },
            |ui| {
                app.show_settings_page(ui, &net);
            },
        );
        output.textures_delta.clear();
        let texts = collect_texts(&output);

        for expected in [
            "Settings",
            "Hosting",
            "Viewer & screen",
            "Connection & network",
            "Files & transfers",
            "Terminal & logs",
            "Diagnostics & app",
            "Sync clipboard across devices",
            "Default mode",
            "View only",
            "Connect over",
            "Received files folder",
            "Transfer speed limit",
            "Transfers tab style",
            "Selection-first",
            "Detailed",
            "Terminal zoom",
            "Debug logs for new sessions",
            "Setup and diagnostics…",
        ] {
            assert!(
                texts.iter().any(|t| t == expected),
                "missing '{expected}' in Settings page texts: {texts:?}"
            );
        }
    }

    #[test]
    fn settings_page_section_filter_and_escape_behavior() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.settings_open = true;
        app.settings_section = SettingsSection::Terminal;
        let net = empty_network();

        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1000.0, 800.0))),
                ..Default::default()
            },
            |ui| {
                app.show_settings_page(ui, &net);
            },
        );
        output.textures_delta.clear();
        let texts = collect_texts(&output);
        assert!(texts.iter().any(|t| t == "Terminal zoom"));
        assert!(!texts.iter().any(|t| t == "Sync clipboard across devices"));

        // Escape while a modal is open keeps Settings open.
        app.phone_panel = Some(Default::default());
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1000.0, 800.0))),
                events: vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Default::default(),
                }],
                ..Default::default()
            },
            |ui| {
                app.show_settings_page(ui, &net);
            },
        );
        output.textures_delta.clear();
        assert!(app.settings_open);

        // Escape with no open modal closes Settings.
        app.phone_panel = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1000.0, 800.0))),
                events: vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Default::default(),
                }],
                ..Default::default()
            },
            |ui| {
                app.show_settings_page(ui, &net);
            },
        );
        output.textures_delta.clear();
        assert!(!app.settings_open);

        // Opening and closing Setup should not keep has_open_modal stuck true.
        app.settings_open = true;
        app.show_setup = true;
        assert!(app.has_open_modal());
        app.show_setup = false;
        assert!(!app.has_open_modal());
    }
}
