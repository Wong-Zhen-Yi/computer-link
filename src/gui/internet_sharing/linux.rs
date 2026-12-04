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

/// The interface of the preferred IPv4 default route, leaving out VPN
/// tunnels such as Tailscale.
fn uplink() -> Result<Option<String>> {
    let output = Command::new("ip")
        .args(["-4", "route", "show", "default"])
        .output()
        .context("Could not run ip to read the default route")?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(preferred_uplink(&String::from_utf8_lossy(&output.stdout)))
}

fn preferred_uplink(routes: &str) -> Option<String> {
    routes
        .lines()
        .filter_map(|line| {
            let words: Vec<_> = line.split_whitespace().collect();
            let after = |key| {
                words
                    .iter()
                    .position(|w| *w == key)
                    .and_then(|i| words.get(i + 1).copied())
            };
            let device = after("dev")?;
            if ["tailscale", "wg", "tun"]
                .iter()
                .any(|prefix| device.starts_with(prefix))
            {
                return None;
            }
            let metric = after("metric").and_then(|m| m.parse().ok()).unwrap_or(0u32);
            Some((metric, device))
        })
        .min_by_key(|(metric, _)| *metric)
        .map(|(_, device)| device.to_owned())
}

/// What stops shared traffic from getting through even with the profile up:
/// ufw drops forwarded packets and DHCP/DNS requests on the port by default,
/// and NetworkManager's own rules can't override that.
pub(super) fn warning(shared: &[&str]) -> Option<String> {
    if shared.is_empty() {
        return None;
    }
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    let enabled = read("/etc/ufw/ufw.conf")
        .lines()
        .any(|line| line.trim() == "ENABLED=yes");
    let forward_dropped = !read("/etc/default/ufw")
        .lines()
        .any(|line| line.trim() == "DEFAULT_FORWARD_POLICY=\"ACCEPT\"");
    if !enabled || !forward_dropped {
        return None;
    }
    let commands: Vec<_> = shared
        .iter()
        .map(|port| format!("sudo ufw allow in on {port}\nsudo ufw route allow in on {port}"))
        .collect();
    Some(format!(
        "ufw is on and blocks shared traffic unless it is allowed. Run:\n{}",
        commands.join("\n")
    ))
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
            // A port may carry a backup gateway (such as a direct cable to
            // another computer); only refuse the port this computer actually
            // reaches the internet through.
            match uplink()? {
                None => bail!("This computer has no internet connection to share."),
                Some(uplink) if uplink == name => bail!(
                    "{name} is this computer's internet connection. Use a dedicated Ethernet port for sharing."
                ),
                Some(_) => {}
            }
            let carrier =
                nmcli(&["-g", "WIRED-PROPERTIES.CARRIER", "device", "show", name])?.trim() == "on";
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uplink_is_the_lowest_metric_default_route() {
        let routes = "default via 192.168.1.254 dev wlan0 proto dhcp src 192.168.1.7 metric 100 \n\
                      default via 10.77.0.2 dev enp34s0 proto static metric 5000 \n";
        assert_eq!(preferred_uplink(routes).as_deref(), Some("wlan0"));
        assert_eq!(
            preferred_uplink("default via 10.0.0.1 dev eth1\ndefault dev wlan0 metric 600\n")
                .as_deref(),
            Some("eth1")
        );
    }

    #[test]
    fn uplink_skips_vpn_tunnels() {
        let routes =
            "default dev tailscale0 metric 1\ndefault via 192.168.1.1 dev eth0 metric 100\n";
        assert_eq!(preferred_uplink(routes).as_deref(), Some("eth0"));
        assert_eq!(preferred_uplink("default dev tailscale0\n"), None);
        assert_eq!(preferred_uplink(""), None);
    }
}
