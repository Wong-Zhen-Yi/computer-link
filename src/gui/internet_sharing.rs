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
                    self.error = Some("Could not read internet sharing status.".into());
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
            ui.label("Share this computer’s IPv4 internet connection over Ethernet. Use a direct cable or an isolated switch, and set clients to obtain an IP address automatically.");
            if let Some(note) = os::NOTE {
                ui.label(egui::RichText::new(note).color(theme::MUTED));
            }
            ui.add_space(6.0);
            for port in &self.ports {
                let mut enabled = port.shared;
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!busy, widgets::switch(&mut enabled, &port.name))
                        .changed()
                    {
                        change = Some((port.name.clone(), enabled));
                    }
                    let status = match (port.shared, port.active) {
                        (true, true) => "Sharing",
                        (true, false) => "On · inactive",
                        (false, _) => "Off",
                    };
                    ui.label(egui::RichText::new(status).color(theme::MUTED));
                });
            }
            let shared: Vec<_> = self
                .ports
                .iter()
                .filter(|port| port.shared)
                .map(|port| port.name.as_str())
                .collect();
            if let Some(warning) = os::warning(&shared) {
                ui.label(egui::RichText::new(warning).color(theme::AMBER));
            }
            if let Some(error) = &self.error {
                ui.label(egui::RichText::new(error).color(theme::AMBER));
            } else if !busy && self.ports.is_empty() {
                ui.label(os::NO_PORTS);
            }
            if busy {
                ui.spinner();
            } else {
                refresh = ui.button("Refresh").clicked();
            }
            close
        });
        self.open = !close && !dismissed;
        if change.is_some() || refresh {
            self.refresh(ctx, change);
        }
    }
}
