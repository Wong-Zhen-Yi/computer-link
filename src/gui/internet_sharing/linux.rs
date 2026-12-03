//! Sharing through a saved NetworkManager profile per port (`ipv4.method shared`).

use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use super::Port;

pub(super) const NOTE: Option<&str> = None;
pub(super) const NO_PORTS: &str = "No managed Ethernet ports found.";

const PROFILE_PREFIX: &str = "Computer Link LAN sharing - ";

/// A port and the UUID of its sharing profile, if it has one.
struct Profiled {
    name: String,
    profile: Option<String>,
    active: bool,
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

pub(super) fn ports() -> Result<Vec<Port>> {
    Ok(profiled()?
        .into_iter()
        .map(|port| Port {
            name: port.name,
            shared: port.profile.is_some(),
            active: port.active,
        })
        .collect())
}

fn profiled() -> Result<Vec<Profiled>> {
    let devices = nmcli(&["-t", "-f", "DEVICE,TYPE,STATE", "device", "status"])?;
    let connections = nmcli(&["-t", "-f", "NAME,UUID,DEVICE", "connection", "show"])?;
    let mut ports: Vec<_> = devices
        .lines()
        .filter_map(|line| {
            let (name, details) = line.split_once(":ethernet:")?;
            (details != "unmanaged").then(|| Profiled {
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
            ports.push(Profiled {
                name: name.into(),
                profile: Some(uuid.into()),
                active: false,
            });
        }
    }
    ports.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(ports)
}

pub(super) fn set_sharing(name: &str, enabled: bool) -> Result<()> {
    // Re-read before changing anything, so a stale dialog cannot apply an old state.
    let port = profiled()?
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
                let uuid = profiled()?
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
