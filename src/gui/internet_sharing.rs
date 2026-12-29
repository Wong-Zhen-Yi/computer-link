//! Persistent IPv4 sharing on a dedicated Ethernet port: NetworkManager on
//! Linux, Internet Connection Sharing on Windows.

use anyhow::Result;
use eframe::egui;

use super::task::{BgTask, PollState};
use super::{theme, widgets};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as os;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;

/// An Ethernet port that can share this computer's internet connection.
#[derive(serde::Serialize)]
struct Port {
    name: String,
    /// Sharing is switched on and saved for this port.
    shared: bool,
    /// Sharing is running on this port now.
    active: bool,
}

struct Refresh {
    change: Result<()>,
    ports: Result<Vec<Port>>,
}

#[derive(Default)]
pub(super) struct Sharing {
    open: bool,
    ports: Vec<Port>,
    error: Option<String>,
    job: BgTask<Refresh>,
}

impl Sharing {
    pub(super) fn open(&mut self, ctx: &egui::Context) {
        self.open = true;
        self.refresh(ctx, None);
    }

    fn refresh(&mut self, ctx: &egui::Context, change: Option<(String, bool)>) {
        if self.job.is_running() {
            return;
        }
        self.error = None;
        self.job = BgTask::spawn_thread(ctx, move || {
            let change = change.map_or(Ok(()), |(name, enable)| os::set_sharing(&name, enable));
            Refresh {
                change,
                ports: os::ports(),
            }
        });
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn show(&mut self, ctx: &egui::Context) {
        match self.job.poll_state() {
            PollState::Ready(Refresh { change, ports }) => {
                self.error = change.err().map(|e| format!("{e:#}"));
                match ports {
                    Ok(ports) => self.ports = ports,
                    Err(e) => {
                        self.ports.clear();
                        let error = format!("{e:#}");
                        if let Some(previous) = &mut self.error {
                            previous.push_str(&format!("\n{error}"));
                        } else {
                            self.error = Some(error);
                        }
                    }
                }
            }
            PollState::Pending => {}
            PollState::Closed => {
                self.ports.clear();
                self.error = Some(
                    "Could not read internet sharing status. Click Refresh to try again.".into(),
                );
            }
        }
        if !self.open {
            return;
        }
        let busy = self.job.is_running();
        let mut change = None;
        let mut refresh = false;
        let (close, dismissed) = widgets::dialog(ctx, "internet_sharing", 440.0, |ui| {
            let close = widgets::dialog_header(ui, "Internet sharing", true);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "Share this computer's IPv4 internet connection over Ethernet. Use a \
                         direct cable or an isolated switch, and set clients to obtain an IP \
                         address automatically.",
                    )
                    .small()
                    .color(theme::MUTED),
                )
                .wrap(),
            );
            if let Some(note) = os::NOTE {
                ui.add(
                    egui::Label::new(egui::RichText::new(note).small().color(theme::MUTED)).wrap(),
                );
            }
            ui.add_space(6.0);
            if !self.ports.is_empty() {
                widgets::inset_surface().inner_margin(10.0).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for port in &self.ports {
                        let mut enabled = port.shared;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
                            if ui
                                .add_enabled(!busy, widgets::switch(&mut enabled, &port.name))
                                .on_disabled_hover_text("Updating internet sharing…")
                                .changed()
                            {
                                change = Some((port.name.clone(), enabled));
                            }
                            let (dot_color, status, text_color) = match (port.shared, port.active) {
                                (true, true) => (theme::GREEN, "Sharing", theme::GREEN),
                                (true, false) => (theme::AMBER, "On · no link", theme::AMBER),
                                (false, _) => (theme::FAINT, "Off", theme::MUTED),
                            };
                            widgets::dot(ui, dot_color);
                            ui.label(egui::RichText::new(status).small().color(text_color));
                        });
                    }
                });
            }
            let shared: Vec<_> = self
                .ports
                .iter()
                .filter(|port| port.shared)
                .map(|port| port.name.as_str())
                .collect();
            if let Some(warning) = os::warning(&shared) {
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(egui::RichText::new(warning).small().color(theme::AMBER))
                        .wrap(),
                );
            }
            if let Some(error) = &self.error {
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(egui::RichText::new(error).small().color(theme::RED)).wrap(),
                );
            } else if !busy && self.ports.is_empty() {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(os::NO_PORTS)
                            .small()
                            .color(theme::MUTED),
                    )
                    .wrap(),
                );
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!busy, widgets::Button::new("Refresh"))
                    .on_disabled_hover_text("Updating internet sharing…")
                    .clicked()
                {
                    refresh = true;
                }
                if busy {
                    ui.add(widgets::Spinner::default());
                    ui.label(egui::RichText::new("Updating…").small().color(theme::MUTED));
                }
            });
            close
        });
        self.open = !close && !dismissed;
        if change.is_some() || refresh {
            self.refresh(ctx, change);
        }
    }
}

pub(crate) fn cli(change: Option<(String, bool)>) -> Result<serde_json::Value> {
    if let Some((name, enabled)) = change {
        anyhow::ensure!(
            os::ports()?.iter().any(|p| p.name == name),
            "unknown Ethernet port"
        );
        os::set_sharing(&name, enabled)?;
    }
    Ok(serde_json::to_value(os::ports()?)?)
}
