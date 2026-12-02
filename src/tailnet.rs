//! Talks to the local Tailscale service through its command-line tool.
//!
//! Tailscale is the security boundary: WireGuard authenticates every packet's
//! source address, so asking Tailscale "who owns this address?" tells the host
//! exactly which user and device is connecting.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Node {
    #[serde(default)]
    pub host_name: String,
    #[serde(rename = "ID", default)]
    pub id: String,
    #[serde(rename = "DNSName", default)]
    pub dns_name: String,
    #[serde(rename = "OS", default)]
    pub os: String,
    #[serde(rename = "UserID", default)]
    pub user_id: u64,
    #[serde(rename = "TailscaleIPs", default)]
    pub tailscale_ips: Vec<IpAddr>,
    #[serde(default)]
    pub online: bool,
    /// Name of the Tailscale relay (DERP) region used when no direct path exists.
    #[serde(default)]
    pub relay: String,
    /// The direct address in use. Empty when traffic goes through a relay.
    #[serde(default)]
    pub cur_addr: String,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// When the device was last connected to the tailnet, in RFC 3339.
    /// Tailscale reports `0001-01-01T00:00:00Z` for online devices.
    #[serde(default)]
    pub last_seen: String,
    /// True for this computer's own entry.
    #[serde(skip)]
    pub is_self: bool,
}

impl Node {
    /// When the device was last on the tailnet, in Unix seconds, if
    /// Tailscale knows.
    pub fn last_seen(&self) -> Option<i64> {
        use time::format_description::well_known::Rfc3339;
        let at = time::OffsetDateTime::parse(&self.last_seen, &Rfc3339).ok()?;
        (at.year() > 1).then(|| at.unix_timestamp())
    }

    /// The short device name from MagicDNS, e.g. `room-pc`.
    pub fn short_name(&self) -> &str {
        let name = self.dns_name.split('.').next().unwrap_or_default();
        if name.is_empty() {
            &self.host_name
        } else {
            name
        }
    }

    pub fn ipv4(&self) -> Option<IpAddr> {
        self.tailscale_ips.iter().copied().find(IpAddr::is_ipv4)
    }

    /// Whether this device can appear in the computer list.
    pub fn can_host(&self) -> bool {
        !["android", "ios", "ipados", "tvos"]
            .iter()
            .any(|os| self.os.eq_ignore_ascii_case(os))
    }

    /// The MagicDNS name without the trailing dot, e.g. `room-pc.tail1234.ts.net`.
    pub fn dns(&self) -> &str {
        self.dns_name.trim_end_matches('.')
    }

    pub fn matches_name(&self, query: &str) -> bool {
        let query = query.trim_end_matches('.');
        self.short_name().eq_ignore_ascii_case(query)
            || self.dns().eq_ignore_ascii_case(query)
            || self.host_name.eq_ignore_ascii_case(query)
    }

    pub fn path(&self) -> Path {
        if !self.cur_addr.is_empty() {
            Path::Direct(self.cur_addr.clone())
        } else if !self.relay.is_empty() {
            Path::Relay(self.relay.clone())
        } else {
            Path::Unknown
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Path {
    Direct(String),
    Relay(String),
    Unknown,
}

impl std::fmt::Display for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Path::Direct(_) => write!(f, "direct"),
            Path::Relay(region) => write!(f, "relay ({region})"),
            Path::Unknown => write!(f, "no path yet"),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Status {
    #[serde(default)]
    pub backend_state: String,
    #[serde(rename = "Self")]
    pub self_node: Node,
    #[serde(default)]
    pub peer: Option<HashMap<String, Node>>,
}

impl Status {
    pub fn peers(&self) -> impl Iterator<Item = &Node> {
        self.peer.iter().flat_map(|peers| peers.values())
    }

    pub fn owned_peers(&self) -> impl Iterator<Item = &Node> {
        self.peers().filter(|p| self.owns(p))
    }

    /// Whether `node` is an untagged device signed in as this computer's
    /// user, the only kind of device Computer Link talks to over Tailscale.
    pub fn owns(&self, node: &Node) -> bool {
        self.self_node.user_id != 0
            && node.user_id == self.self_node.user_id
            && node.tags.as_ref().is_none_or(|t| t.is_empty())
    }

    /// Your own devices that could host Computer Link: no phones or tablets.
    pub fn hosts(&self) -> impl Iterator<Item = &Node> {
        self.owned_peers().filter(|p| p.can_host())
    }

    /// Finds a peer by tailnet address, MagicDNS name or host name.
    pub fn find(&self, query: &str) -> Option<&Node> {
        let query = query.trim_end_matches('.').to_ascii_lowercase();
        self.peers()
            .chain(std::iter::once(&self.self_node))
            .find(|n| {
                n.tailscale_ips.iter().any(|ip| ip.to_string() == query) || n.matches_name(&query)
            })
    }

    pub fn by_ip(&self, ip: IpAddr) -> Option<&Node> {
        self.peers()
            .chain(std::iter::once(&self.self_node))
            .find(|n| n.tailscale_ips.contains(&ip))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WhoIs {
    node: WhoIsNode,
    user_profile: UserProfile,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WhoIsNode {
    #[serde(rename = "StableID", default)]
    stable_id: String,
    #[serde(default)]
    computed_name: String,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UserProfile {
    #[serde(rename = "ID")]
    id: u64,
    #[serde(default)]
    login_name: String,
}

/// A connecting device that Tailscale says belongs to the host's own user.
#[derive(Debug, Clone)]
pub struct Peer {
    pub device: String,
    /// The device's stable Tailscale node ID, the `ID` in `tailscale status`.
    pub node: String,
    pub login: String,
}

pub fn tailscale_bin() -> PathBuf {
    #[cfg(target_os = "linux")]
    for path in [
        "/usr/bin/tailscale",
        "/usr/local/bin/tailscale",
        "/snap/bin/tailscale",
    ] {
        if std::path::Path::new(path).is_file() {
            return path.into();
        }
    }
    #[cfg(target_os = "macos")]
    {
        const APP: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";
        if std::path::Path::new(APP).exists() {
            return APP.into();
        }
    }
    #[cfg(windows)]
    {
        for root in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(root) {
                let exe = PathBuf::from(root).join("Tailscale/tailscale.exe");
                if exe.is_absolute() && exe.is_file() {
                    return exe;
                }
            }
        }
        return "tailscale.exe".into();
    }
    #[cfg(not(windows))]
    "tailscale".into()
}

async fn run_bounded(args: &[&str]) -> Result<Vec<u8>> {
    let mut command = tokio::process::Command::new(tailscale_bin());
    #[cfg(windows)]
    command.creation_flags(crate::CREATE_NO_WINDOW);
    let child = command.args(args).kill_on_drop(true).output();
    let out = tokio::time::timeout(std::time::Duration::from_secs(3), child)
        .await
        .context("Tailscale did not respond")?
        .context("could not run Tailscale. Make sure Tailscale is installed on this computer")?;
    if !out.status.success() {
        bail!(
            "tailscale {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

pub async fn status() -> Result<Status> {
    parse_status(&run_bounded(&["status", "--json"]).await?)
}

/// Tailscale's connection state, such as `Running`, `NeedsLogin` or `Stopped`.
pub async fn backend_state() -> Result<String> {
    #[derive(Deserialize)]
    struct State {
        #[serde(rename = "BackendState")]
        backend_state: String,
    }
    let raw = run_bounded(&["status", "--json", "--peers=false"]).await?;
    let state: State =
        serde_json::from_slice(&raw).context("unexpected `tailscale status` output")?;
    Ok(state.backend_state)
}

pub async fn local_status() -> Result<Node> {
    let status = parse_status(&run_bounded(&["status", "--json", "--peers=false"]).await?)?;
    Ok(status.self_node)
}

fn parse_status(raw: &[u8]) -> Result<Status> {
    let mut status: Status =
        serde_json::from_slice(raw).context("unexpected `tailscale status` output")?;
    status.self_node.is_self = true;
    if status.backend_state != "Running" {
        bail!(
            "Tailscale is not connected (state: {})",
            status.backend_state
        );
    }
    Ok(status)
}

/// Accepts `ip` only if Tailscale says it belongs to an untagged device signed
/// in as `owner`. Any lookup failure refuses the connection.
pub async fn authorize(ip: IpAddr, owner: u64) -> Result<Peer> {
    let raw = run_bounded(&["whois", "--json", &ip.to_string()]).await?;
    let who: WhoIs = serde_json::from_slice(&raw).context("unexpected `tailscale whois` output")?;
    if who.node.tags.as_ref().is_some_and(|t| !t.is_empty()) {
        bail!(
            "{} is a tagged device, not one of your own",
            who.node.computed_name
        );
    }
    if who.user_profile.id != owner {
        bail!(
            "{} belongs to {}, not to this computer's Tailscale user",
            who.node.computed_name,
            who.user_profile.login_name
        );
    }
    Ok(Peer {
        device: who.node.computed_name,
        node: who.node.stable_id,
        login: who.user_profile.login_name,
    })
}

/// Tailscale's address ranges: 100.64.0.0/10 and fd7a:115c:a1e0::/48.
pub fn is_tailnet_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (o[1] & 0xc0) == 64
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// The local IPv4 address list can change before the next Tailscale poll.
#[cfg(target_os = "linux")]
pub struct AddressChanges(tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>);

#[cfg(target_os = "linux")]
impl AddressChanges {
    pub fn subscribe() -> std::io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        // SAFETY: socket and bind use a fully initialized netlink address;
        // only a successful socket descriptor is transferred to OwnedFd.
        let socket = unsafe {
            let fd = libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_ROUTE,
            );
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let socket = OwnedFd::from_raw_fd(fd);
            let mut address: libc::sockaddr_nl = std::mem::zeroed();
            address.nl_family = libc::AF_NETLINK as _;
            address.nl_groups = libc::RTMGRP_IPV4_IFADDR as _;
            if libc::bind(
                socket.as_raw_fd(),
                (&raw const address).cast(),
                std::mem::size_of_val(&address) as _,
            ) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            socket
        };
        // SAFETY: OwnedFd keeps the same nonblocking socket open for the
        // lifetime of its registration.
        let registration = unsafe {
            tokio::io::unix::AsyncFd::register_with_interest(socket, tokio::io::Interest::READABLE)
        };
        Ok(Self(registration.map_err(|e| e.into_parts().1)?))
    }

    pub async fn changed(&self) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;

        self.0
            .async_io(tokio::io::Interest::READABLE, |fd| {
                let mut message = [0u8; 4096];
                // SAFETY: recv writes at most message.len() bytes into a live buffer.
                let len = unsafe {
                    libc::recv(
                        fd.as_raw_fd(),
                        message.as_mut_ptr().cast(),
                        message.len(),
                        0,
                    )
                };
                if len < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tailnet_ranges() {
        assert!(is_tailnet_ip("100.86.235.83".parse().unwrap()));
        assert!(is_tailnet_ip("100.127.255.255".parse().unwrap()));
        assert!(!is_tailnet_ip("100.128.0.1".parse().unwrap()));
        assert!(!is_tailnet_ip("100.63.0.1".parse().unwrap()));
        assert!(!is_tailnet_ip("192.168.1.6".parse().unwrap()));
        assert!(is_tailnet_ip("fd7a:115c:a1e0::da3b:eb54".parse().unwrap()));
        assert!(!is_tailnet_ip("fd7a:115c:a1e1::1".parse().unwrap()));
    }

    #[test]
    fn last_seen() {
        let seen = |at: &str| {
            Node {
                last_seen: at.into(),
                ..Default::default()
            }
            .last_seen()
        };
        assert_eq!(seen("2026-11-30T14:28:35.1Z"), Some(1_796_048_915));
        assert_eq!(seen("0001-01-01T00:00:00Z"), None);
        assert_eq!(seen(""), None);
    }

    #[test]
    fn parses_status() {
        let json = r#"{"BackendState":"Running","Self":{"HostName":"me","DNSName":"me.tail.ts.net.","OS":"linux","UserID":7,"TailscaleIPs":["100.86.235.83"],"Online":true},
            "Peer":{"k":{"HostName":"Room-PC","DNSName":"room-pc.tail.ts.net.","OS":"windows","UserID":7,"TailscaleIPs":["100.84.147.92","fd7a:115c:a1e0::1"],"Online":true,"Relay":"sin","CurAddr":"192.168.1.6:41641","Tags":null}}}"#;
        let s: Status = serde_json::from_str(json).unwrap();
        let pc = s.find("room-pc").unwrap();
        assert_eq!(pc.ipv4(), Some("100.84.147.92".parse().unwrap()));
        assert_eq!(pc.path(), Path::Direct("192.168.1.6:41641".into()));
        assert!(s.find("ROOM-PC.tail.ts.net.").is_some());
        assert!(s.find("100.84.147.92").is_some());
        assert!(s.find("nobody").is_none());
        assert_eq!(pc.dns(), "room-pc.tail.ts.net");
    }

    #[test]
    fn phones_and_tablets_are_not_hosts() {
        let json = r#"{"BackendState":"Running","Self":{"HostName":"me","UserID":7,"TailscaleIPs":["100.86.235.83"]},
            "Peer":{
              "a":{"HostName":"pc","OS":"windows","UserID":7,"TailscaleIPs":["100.84.147.92"]},
              "b":{"HostName":"pixel","OS":"android","UserID":7,"TailscaleIPs":["100.84.147.93"]},
              "c":{"HostName":"ipad","OS":"iOS","UserID":7,"TailscaleIPs":["100.84.147.94"]},
              "d":{"HostName":"mac","OS":"macOS","UserID":7,"TailscaleIPs":["100.84.147.95"]}}}"#;
        let s: Status = serde_json::from_str(json).unwrap();
        let mut hosts: Vec<_> = s.hosts().map(|n| n.host_name.as_str()).collect();
        hosts.sort();
        assert_eq!(hosts, ["mac", "pc"]);
        assert_eq!(s.owned_peers().count(), 4);
    }

    #[test]
    fn only_untagged_devices_of_the_same_user_are_owned() {
        let json = r#"{"BackendState":"Running","Self":{"HostName":"me","UserID":7,"TailscaleIPs":["100.86.235.83"]},
            "Peer":{
              "a":{"HostName":"mine","UserID":7,"TailscaleIPs":["100.84.147.92"]},
              "b":{"HostName":"server","UserID":7,"Tags":["tag:server"],"TailscaleIPs":["100.84.147.93"]},
              "c":{"HostName":"theirs","UserID":8,"TailscaleIPs":["100.84.147.94"]}}}"#;
        let s: Status = serde_json::from_str(json).unwrap();
        let owned = |name| s.owns(s.find(name).unwrap());
        assert!(owned("mine"));
        assert!(owned("me"));
        assert!(!owned("server"));
        assert!(!owned("theirs"));
    }
}
