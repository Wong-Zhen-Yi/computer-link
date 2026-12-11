//! The Settings page: this computer's hosting, the network, viewing, backups,
//! the app itself and its log.

use eframe::egui::{self, Align, Layout, Margin, RichText, Ui, vec2};

use super::view::{self, Network, codec_setting, port_setting};
use super::wall::Sheet;
use super::widgets::{self, Button, Kind};
use super::{Gui, theme};

/// Width from which the list of sections sits beside the open one.
const BESIDE_FROM: f32 = 640.0;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Section {
    #[default]
    ThisComputer,
    Network,
    Viewing,
    Backups,
    App,
    Log,
}

impl Section {
    const ALL: [(Self, &'static str); 6] = [
        (Self::ThisComputer, "This computer"),
        (Self::Network, "Network"),
        (Self::Viewing, "Viewing"),
        (Self::Backups, "Backups"),
        (Self::App, "Updates and setup"),
        (Self::Log, "Log"),
    ];

    fn title(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(section, _)| *section == self)
            .map_or("", |(_, title)| title)
    }
}

impl Gui {
    pub(super) fn settings_page(&mut self, ui: &mut Ui, net: &Network) {
        let beside = ui.available_width() >= BESIDE_FROM;
        if beside {
            egui::Panel::left("settings_sections")
                .exact_size(184.0)
                .resizable(false)
                .show_separator_line(false)
                .frame(egui::Frame::new())
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    for (section, title) in Section::ALL {
                        self.section_button(ui, section, title);
                    }
                });
        } else {
            ui.horizontal_wrapped(|ui| {
                for (section, title) in Section::ALL {
                    self.section_button(ui, section, title);
                }
            });
            ui.add_space(8.0);
        }
        egui::ScrollArea::vertical()
            .id_salt(("settings", self.section.title()))
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.set_max_width(ui.available_width().min(640.0));
                ui.label(RichText::new(self.section.title()).font(theme::semibold(20.0)));
                ui.add_space(6.0);
                match self.section {
                    Section::ThisComputer => self.this_computer_settings(ui),
                    Section::Network => self.network_settings(ui, net),
                    Section::Viewing => self.viewing_settings(ui),
                    Section::Backups => self.backup_settings(ui),
                    Section::App => self.app_settings(ui, net),
                    Section::Log => self.log_settings(ui),
                }
            });
    }

    fn section_button(&mut self, ui: &mut Ui, section: Section, title: &str) {
        let kind = if self.section == section {
            Kind::Normal
        } else {
            Kind::Ghost
        };
        if ui.add(Button::new(title).kind(kind).height(30.0)).clicked() {
            self.section = section;
        }
    }

    fn this_computer_settings(&mut self, ui: &mut Ui) {
        self.host_card(ui);
        ui.add_space(6.0);
        group(ui, |ui| self.host_options(ui));
        group(ui, |ui| {
            if line(
                ui,
                "Displays",
                "Arrange this computer's screens",
                "Arrange…",
                true,
            ) {
                let name = self.local_device_name();
                let ctx = ui.ctx().clone();
                self.open_sheet(&ctx, Sheet::Displays, &name);
            }
        });
    }

    fn network_settings(&mut self, ui: &mut Ui, net: &Network) {
        group(ui, |ui| {
            let status = match (&net.error, &net.me) {
                (Some(error), _) => view::headline(error).to_owned(),
                (None, Some(_)) if net.shields_up => "Connected, incoming blocked".to_owned(),
                (None, Some(me)) => match me.ipv4() {
                    Some(ip) => format!("Connected as {} at {ip}", me.short_name()),
                    None => format!("Connected as {}", me.short_name()),
                },
                (None, None) => "Checking…".to_owned(),
            };
            if line(ui, "Tailscale", &status, "Configure…", true) {
                self.tailscale.open(self.rt.handle(), ui.ctx());
            }
            #[cfg(any(target_os = "linux", windows))]
            if self.launcher.is_some() {
                widgets::rule(ui);
                let detail = "Share this computer's internet over a network cable";
                if line(ui, "Internet sharing", detail, "Open…", true) {
                    self.internet_sharing.open(ui.ctx());
                }
            }
        });
        group(ui, |ui| {
            ui.label("Computer not listed?");
            let before = self.selection.device.clone();
            self.manual_address(ui);
            if self.manual_target && self.selection.device != before {
                self.page = super::wall::Page::Computers;
                self.inspector = Some(true);
            }
        });
        group(ui, |ui| {
            ui.horizontal(|ui| port_setting(ui, "Port to connect to", &mut self.remote_port));
            caption(ui, "The port your other computers host on.");
        });
    }

    fn viewing_settings(&mut self, ui: &mut Ui) {
        group(ui, |ui| {
            let decoders = self.capabilities.as_ref().map_or(&[][..], |c| &c.decoders);
            ui.horizontal(|ui| codec_setting(ui, "Decoder", &mut self.decoder, decoders));
            caption(
                ui,
                "How this computer plays the picture. Mode, frame rate and picture settings are \
                 beside each screen on the Computers page.",
            );
        });
    }

    fn backup_settings(&mut self, ui: &mut Ui) {
        if self.backups.list.is_empty() {
            caption(ui, "No folders are backed up from this computer.");
        } else {
            self.backups_card(ui);
        }
    }

    fn app_settings(&mut self, ui: &mut Ui, net: &Network) {
        group(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(crate::update::version_label()))
                    .on_hover_text(crate::update::commit().map_or_else(
                        || "This build doesn't know which git commit it came from".to_owned(),
                        |commit| format!("Built from commit {commit}"),
                    ));
                if self.launcher.is_some() {
                    self.update_control(ui);
                }
            });
            for device in net.devices.iter() {
                let state = device.state(self.remote_port, net.probe_port);
                let Some(addr) = self.update_addr(device, state) else {
                    continue;
                };
                let name = device.node.short_name();
                // The line above updates this computer.
                if self.is_local_topology_target(name) {
                    continue;
                }
                widgets::rule(ui);
                let busy = self.remote_updates.iter().any(|job| job.addr == addr);
                let (detail, label) = if busy {
                    ("Updating Computer Link…", "Updating…")
                } else {
                    ("Build the newest Computer Link on it", "Update")
                };
                if line(ui, name, detail, label, !busy) {
                    self.start_remote_update(addr, name, ui.ctx());
                }
            }
        });
        group(ui, |ui| {
            let detail = "Check what Computer Link needs here, and fix what is missing";
            if line(ui, "Setup and diagnostics", detail, "Check…", true) {
                self.open_setup(ui.ctx());
            }
            // Only the launcher can restart itself.
            if self.launcher.is_some() {
                widgets::rule(ui);
                let idle = self.idle_for_restart();
                let detail = if idle {
                    "Close and reopen this window"
                } else {
                    "Stop the open sessions and backups first. Restarting would end them"
                };
                if line(ui, "Restart Computer Link", detail, "Restart", idle) {
                    self.restart_app();
                }
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            {
                widgets::rule(ui);
                let detail = "Remove Computer Link from this account";
                if line(ui, "Uninstall", detail, "Uninstall…", true) {
                    self.setup_uninstall();
                    self.open_setup(ui.ctx());
                }
            }
        });
    }

    fn log_settings(&mut self, ui: &mut Ui) {
        ui.add(widgets::switch(
            &mut self.debug_logs,
            "Detailed logs for new sessions",
        ))
        .on_hover_text("Write verbose logs for sessions started from this window");
        ui.add_space(4.0);
        group(ui, |ui| {
            let log = self.log.lock().unwrap();
            if log.is_empty() {
                caption(ui, "Nothing has happened yet.");
            }
            for line in log.iter().rev() {
                let text = RichText::new(line).monospace().color(theme::MUTED);
                ui.add(egui::Label::new(text).wrap());
            }
        });
    }
}

fn group(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    widgets::surface()
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
    ui.add_space(6.0);
}

fn caption(ui: &mut Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).small().color(theme::MUTED)).wrap());
}

/// A named item with a button at the right. Returns whether it was clicked.
fn line(ui: &mut Ui, title: &str, detail: &str, button: &str, enabled: bool) -> bool {
    let mut clicked = false;
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        vec2(width, 42.0),
        Layout::right_to_left(Align::Center),
        |ui| {
            let name = format!("{button} {title}");
            let button = Button::new(button).name(&name);
            clicked = ui.add_enabled(enabled, button).clicked();
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.add_space(3.0);
                ui.add(egui::Label::new(title).truncate());
                let text = RichText::new(detail).small().color(theme::MUTED);
                ui.add(egui::Label::new(text).truncate())
                    .on_hover_text(detail);
            });
        },
    );
    clicked
}
