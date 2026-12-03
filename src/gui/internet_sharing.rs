//! Persistent IPv4 sharing on a dedicated Ethernet port through NetworkManager.

use std::process::Command;
use std::thread;

use anyhow::{Context, Result, bail, ensure};
use eframe::egui;
use tokio::sync::oneshot;

use super::{theme, widgets};

const PROFILE_PREFIX: &str = "Computer Link LAN sharing - ";

struct Port {
    name: String,
    profile: Option<String>,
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
            let change = change.map_or(Ok(()), |(name, enable)| set_sharing(&name, enable));
            let _ = send.send(Refresh {
                change,
                ports: ports(),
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
            ui.add_space(6.0);
            for port in &self.ports {
                let mut enabled = port.profile.is_some();
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!busy, widgets::switch(&mut enabled, &port.name))
                        .changed()
                    {
                        change = Some((port.name.clone(), enabled));
                    }
                    let status = match (port.profile.is_some(), port.active) {
                        (true, true) => "Sharing",
                        (true, false) => "On · inactive",
                        (false, _) => "Off",
                    };
                    ui.label(egui::RichText::new(status).color(theme::MUTED));
                });
            }
            if let Some(error) = &self.error {
                ui.label(egui::RichText::new(error).color(theme::AMBER));
            } else if !busy && self.ports.is_empty() {
                ui.label("No managed Ethernet ports found.");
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

fn nmcli(args: &[&str]) -> Result<String> {
    let output = Command::new("nmcli")
        .env("LC_ALL", "C")
        .args(["--wait", "15", "--escape", "no"])
        .args(args)
        .output()
        .context("Could not run nmcli. Install NetworkManager to use internet sharing")?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    String::from_utf8(output.stdout).context("Invalid NetworkManager output")
}

fn ports() -> Result<Vec<Port>> {
    let devices = nmcli(&["-t", "-f", "DEVICE,TYPE,STATE", "device", "status"])?;
    let connections = nmcli(&["-t", "-f", "NAME,UUID,DEVICE", "connection", "show"])?;
    let mut ports: Vec<_> = devices
        .lines()
        .filter_map(|line| {
            let (name, details) = line.split_once(":ethernet:")?;
            (details != "unmanaged").then(|| Port {
                name: name.into(),
                profile: None,
                active: false,
            })
        })
        .collect();

    for line in connections.lines() {
        let (identity, active_device) = line.rsplit_once(':').context("Missing active device")?;
        let (profile_name, uuid) = identity
            .rsplit_once(':')
            .context("Missing connection UUID")?;
        let Some(name) = profile_name.strip_prefix(PROFILE_PREFIX) else {
            continue;
        };
        let settings = nmcli(&[
            "-g",
            "connection.interface-name,ipv4.method",
            "connection",
            "show",
            "uuid",
            uuid,
        ])?;
        if settings.lines().ne([name, "shared"]) {
            continue;
        }
        if let Some(port) = ports.iter_mut().find(|port| port.name == name) {
            ensure!(
                port.profile.is_none(),
                "Multiple sharing profiles for {name}"
            );
            port.profile = Some(uuid.into());
            port.active = active_device == name;
        } else {
            // A saved profile can be switched off even with its adapter unplugged.
            ports.push(Port {
                name: name.into(),
                profile: Some(uuid.into()),
                active: false,
            });
        }
    }
    ports.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(ports)
}

fn set_sharing(name: &str, enabled: bool) -> Result<()> {
    // Re-read before changing anything, so a stale dialog cannot apply an old state.
    let port = ports()?
        .into_iter()
        .find(|port| port.name == name)
        .context("Ethernet port is no longer available")?;
    match (enabled, port.profile) {
        (false, Some(uuid)) => {
            nmcli(&["connection", "delete", "uuid", &uuid])?;
        }
        (true, None) => {
            let details = nmcli(&[
                "-g",
                "WIRED-PROPERTIES.CARRIER,IP4.GATEWAY,IP6.GATEWAY",
                "device",
                "show",
                name,
            ])?;
            let mut lines = details.lines();
            let carrier = lines.next() == Some("on");
            if lines.any(|gateway| !gateway.is_empty() && gateway != "--") {
                bail!("{name} has a network gateway. Use a dedicated Ethernet port for sharing.");
            }
            nmcli(&[
                "connection",
                "add",
                "type",
                "ethernet",
                "ifname",
                name,
                "con-name",
                &format!("{PROFILE_PREFIX}{name}"),
                "connection.autoconnect",
                "yes",
                "connection.autoconnect-priority",
                "999",
                "connection.autoconnect-retries",
                "0",
                "ipv4.method",
                "shared",
                "ipv6.method",
                "disabled",
            ])?;
            if carrier {
                let uuid = ports()?
                    .into_iter()
                    .find(|port| port.name == name)
                    .and_then(|port| port.profile)
                    .context("Could not find the saved sharing profile")?;
                nmcli(&["connection", "up", "uuid", &uuid])
                    .context("Sharing was saved, but could not start on this port")?;
            }
        }
        _ => {}
    }
    Ok(())
}
