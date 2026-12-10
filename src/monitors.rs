//! List a computer's monitors for the CLI and MCP agents, plus Choose Monitor
//! topology commands (`status` / `refresh` / `identify` / `keep` / `revert`).
//!
//! Local listing uses [`crate::displays::report`]. Remote listing probes the
//! host over Tailscale (same path as the launcher). Virtual-display status is
//! included when the host supports it. Topology apply stays in
//! [`crate::display_topology`].

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::display_topology;
use crate::proto::{HostDisplay, HostDisplays};
use crate::virtual_display::{self, VirtualDisplayCommand, VirtualDisplayState};
use crate::{client, displays, net, proto};

/// One listing of physical (and reported) monitors plus optional virtual state.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// Target label for agents: device name, or "this computer".
    pub target: String,
    pub displays: HostDisplays,
    pub virtual_display: Option<VirtualDisplayState>,
    pub os: String,
    pub busy: bool,
}

impl Snapshot {
    pub fn to_json(&self) -> Value {
        let screens: Vec<Value> = self.displays.screens.iter().map(screen_json).collect();
        let mut body = json!({
            "target": self.target,
            "os": self.os,
            "busy": self.busy,
            "whole": self.displays.whole,
            "screens": screens,
        });
        if let Some(state) = &self.virtual_display {
            body["virtual_display"] = virtual_json(state);
        }
        body
    }

    pub fn print_text(&self) {
        println!("target={}", self.target);
        if !self.os.is_empty() {
            println!("os={}", self.os);
        }
        if self.busy {
            println!("busy=true");
        }
        if self.displays.screens.is_empty() {
            println!("screens=(none reported)");
        } else {
            println!("screens={}:", self.displays.screens.len());
            for screen in &self.displays.screens {
                print_screen(screen);
            }
        }
        if self.displays.whole {
            println!("whole=true (Linux X virtual screen can capture all)");
        }
        if let Some(state) = &self.virtual_display {
            println!(
                "virtual: supported={} installed={} count={}/{} gpu={}",
                state.supported,
                state.installed,
                state.count,
                state.max,
                if state.gpu.is_empty() {
                    "(default)"
                } else {
                    state.gpu.as_str()
                }
            );
            for display in &state.displays {
                println!(
                    "  virtual[{}] {}x{}@{}Hz",
                    display.index, display.width, display.height, display.hz
                );
            }
            if !state.message.is_empty() {
                println!("{}", state.message);
            }
        }
    }
}

fn screen_json(screen: &HostDisplay) -> Value {
    json!({
        "index": screen.index,
        "name": screen.name,
        "friendly_name": displays::friendly_name(screen),
        "x": screen.x,
        "y": screen.y,
        "width": screen.width,
        "height": screen.height,
        "primary": screen.primary,
    })
}

fn virtual_json(state: &VirtualDisplayState) -> Value {
    json!({
        "supported": state.supported,
        "installed": state.installed,
        "count": state.count,
        "max": state.max,
        "gpu": state.gpu,
        "displays": state.displays.iter().map(|d| json!({
            "index": d.index,
            "width": d.width,
            "height": d.height,
            "hz": d.hz,
            "screen": state.placement(d.index).map(|p| p.screen.as_str()),
            "note": state.placement(d.index).map(|p| p.note.as_str()),
        })).collect::<Vec<_>>(),
        "message": state.message,
    })
}

fn print_screen(screen: &HostDisplay) {
    let primary = if screen.primary { " primary" } else { "" };
    println!(
        "  [{}] {} {}x{} at {},{}{primary}",
        screen.index,
        displays::friendly_name(screen),
        screen.width,
        screen.height,
        screen.x,
        screen.y,
    );
}

/// List monitors on this computer or a remote hosting device.
pub async fn snapshot(device: Option<&str>, port: u16) -> Result<Snapshot> {
    match device {
        None => local_snapshot().await,
        Some(device) => remote_snapshot(device, port).await,
    }
}

async fn local_snapshot() -> Result<Snapshot> {
    let displays = displays::report();
    let virtual_display =
        match virtual_display::request(None, proto::DEFAULT_PORT, VirtualDisplayCommand::Status)
            .await
        {
            Ok(state) if state.supported || state.count > 0 || !state.message.is_empty() => {
                Some(state)
            }
            Ok(_) => None,
            Err(e) => {
                log::debug!("local virtual display status: {e:#}");
                None
            }
        };
    Ok(Snapshot {
        target: "this computer".into(),
        displays,
        virtual_display,
        os: std::env::consts::OS.into(),
        busy: false,
    })
}

async fn remote_snapshot(device: &str, port: u16) -> Result<Snapshot> {
    let (addr, node) = client::resolve(device, port).await?;
    let target = node
        .as_ref()
        .map(|n| n.short_name().to_string())
        .unwrap_or_else(|| device.to_string());
    let endpoint = net::client().context("could not open a Tailscale client endpoint")?;
    let probed = client::probe(&endpoint, addr, None)
        .await
        .with_context(|| {
            format!("no probe reply from {target}; is Computer Link hosting there?")
        })?;
    endpoint.close(0u32.into(), b"monitors list done");

    let virtual_display = if probed.virtual_display {
        match virtual_display::request(Some(device), port, VirtualDisplayCommand::Status).await {
            Ok(state) => Some(state),
            Err(e) => {
                log::debug!("virtual display status for {target}: {e:#}");
                None
            }
        }
    } else {
        None
    };

    Ok(Snapshot {
        target,
        displays: probed.displays,
        virtual_display,
        os: probed.info.os,
        busy: probed.info.busy,
    })
}

#[derive(clap::Subcommand, Debug)]
pub enum Command {
    /// List connected monitors on this computer or a remote host.
    List {
        /// Tailscale device name. Omit for this computer.
        device: Option<String>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        /// Print JSON instead of text (for agents and scripts).
        #[arg(long)]
        json: bool,
    },
    /// Show Choose Monitor topology state.
    Status {
        device: Option<String>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Re-scan displays and modes.
    Refresh {
        device: Option<String>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Keep a pending layout change.
    Keep {
        device: Option<String>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Undo a pending layout change, or cancel a queued preset.
    Revert {
        device: Option<String>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Identify connected screens.
    Identify {
        device: Option<String>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// GPU-backed virtual displays for headless gaming (up to four).
    Virtual {
        #[command(subcommand)]
        command: virtual_display::Command,
    },
}

impl Command {
    pub async fn run(self) -> Result<()> {
        match self {
            Self::List { device, port, json } => {
                let snap = snapshot(device.as_deref(), port).await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&snap.to_json())?);
                } else {
                    snap.print_text();
                }
                Ok(())
            }
            Self::Status { device, port } => {
                display_topology::Command::Status { device, port }
                    .run()
                    .await
            }
            Self::Refresh { device, port } => {
                display_topology::Command::Refresh { device, port }
                    .run()
                    .await
            }
            Self::Keep { device, port } => {
                display_topology::Command::Keep { device, port }.run().await
            }
            Self::Revert { device, port } => {
                display_topology::Command::Revert { device, port }
                    .run()
                    .await
            }
            Self::Identify { device, port } => {
                display_topology::Command::Identify { device, port }
                    .run()
                    .await
            }
            Self::Virtual { command } => command.run().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::HostDisplay;

    #[test]
    fn screen_json_includes_friendly_windows_name() {
        let screen = HostDisplay {
            index: 1,
            name: r"\\.\DISPLAY2".into(),
            x: 1920,
            y: 0,
            width: 2560,
            height: 1440,
            primary: false,
        };
        let value = screen_json(&screen);
        assert_eq!(value["friendly_name"], "Display 2");
        assert_eq!(value["index"], 1);
        assert_eq!(value["width"], 2560);
    }

    #[test]
    fn snapshot_json_omits_virtual_when_absent() {
        let snap = Snapshot {
            target: "room-pc".into(),
            displays: HostDisplays {
                screens: vec![],
                whole: false,
            },
            virtual_display: None,
            os: "windows".into(),
            busy: false,
        };
        let value = snap.to_json();
        assert_eq!(value["target"], "room-pc");
        assert!(value.get("virtual_display").is_none());
    }
}
