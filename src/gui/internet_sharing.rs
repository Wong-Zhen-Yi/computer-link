//! Persistent IPv4 sharing on a dedicated Ethernet port: NetworkManager on
//! Linux, Internet Connection Sharing on Windows.

use std::thread;

use anyhow::Result;
use eframe::egui;
use tokio::sync::oneshot;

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
    job: Option<oneshot::Receiver<Refresh>>,
}

impl Sharing {
    pub(super) fn open(&mut self, ctx: &egui::Context) {
        self.open = true;
        self.refresh(ctx, None);
    }

    fn refresh(&mut self, ctx: &egui::Context, change: Option<(String, bool)>) {
        if self.job.is_some() {
            return;
        }
        let (send, receive) = oneshot::channel();
        let ctx = ctx.clone();
        self.error = None;
        self.job = Some(receive);
        thread::spawn(move || {
            let change = change.map_or(Ok(()), |(name, enable)| os::set_sharing(&name, enable));
            let _ = send.send(Refresh {
                change,
                ports: os::ports(),
            });
            ctx.request_repaint();
        });
    }

    pub(super) fn show(&mut self, ctx: &egui::Context) {
        if let Some(job) = &mut self.job {
            match job.try_recv() {
                Ok(Refresh { change, ports }) => {
                    self.job = None;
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
                Err(oneshot::error::TryRecvError::Empty) => {}
                Err(oneshot::error::TryRecvError::Closed) => {
                    self.job = None;
                    self.ports.clear();
                    self.error = Some(
                        "Could not read internet sharing status. Click Refresh to try again."
                            .into(),
                    );
                }
            }
        }
        if !self.open {
            return;
        }
        let busy = self.job.is_some();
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
                        ui.horizontal(|ui| {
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
                    ui.add(egui::Spinner::new().size(14.0));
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
