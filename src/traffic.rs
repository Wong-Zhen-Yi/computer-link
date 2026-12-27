//! Which network links (Ethernet vs Wi-Fi) Computer Link traffic traverses,
//! plus rate formatting for the hardware dashboard.

use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use crate::tailnet::is_tailnet_ip;

/// Where traffic relayed by Tailscale, or sent to a peer whose direct path
/// isn't known, leaves this computer: the same way as the internet.
const INTERNET: IpAddr = IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1));

/// Which of `links` traffic to `remote` leaves through. For a Tailscale
/// address that is the link to the peer's direct address (`tailnet_paths`,
/// from `tailscale status`), or the internet route when it is relayed.
pub fn link_for(
    remote: IpAddr,
    tailnet_paths: &HashMap<IpAddr, IpAddr>,
    links: &[Link],
) -> Option<Medium> {
    let target = if is_tailnet_ip(remote) {
        tailnet_paths.get(&remote).copied().unwrap_or(INTERNET)
    } else {
        remote
    };
    medium_at(source_address(target)?, links)
}

fn medium_at(local: IpAddr, links: &[Link]) -> Option<Medium> {
    links
        .iter()
        .find(|l| IpAddr::V4(l.ip) == local)
        .map(|l| l.medium)
}

/// Labels a direct connection using the interface its endpoint was bound to.
pub(crate) fn bound_link_label(endpoint: &quinn::Endpoint) -> &'static str {
    let local = endpoint.local_addr().ok().map(|addr| addr.ip());
    direct_link_label(local, &interface_links())
}

/// Whether packets from `local` leave on Wi-Fi. A Tailscale address, or no
/// address, uses the internet route: that is the physical hop a relayed path
/// takes, and the usual hop when a direct Tailscale path shares the uplink.
pub(crate) fn hop_is_wireless(local: Option<IpAddr>) -> bool {
    let links = interface_links();
    let uplink = link_for(INTERNET, &HashMap::new(), &links);
    wireless_hop(local, &links, uplink)
}

fn wireless_hop(local: Option<IpAddr>, links: &[Link], uplink: Option<Medium>) -> bool {
    if let Some(ip) = local.map(|ip| ip.to_canonical())
        && let Some(medium) = medium_at(ip, links)
    {
        return medium == Medium::WiFi;
    }
    uplink == Some(Medium::WiFi)
}

/// Route label for one or more direct LAN local addresses.
pub(crate) fn lan_route_label(locals: &[Ipv4Addr]) -> &'static str {
    lan_route_label_with(locals, &interface_links())
}

fn lan_route_label_with(locals: &[Ipv4Addr], links: &[Link]) -> &'static str {
    if locals.len() <= 1 {
        return match locals
            .first()
            .and_then(|&ip| medium_at(IpAddr::V4(ip), links))
        {
            Some(Medium::Ethernet) => "Ethernet",
            Some(Medium::WiFi) => "Wi-Fi",
            None => "LAN",
        };
    }
    let has_eth = locals
        .iter()
        .any(|&ip| medium_at(IpAddr::V4(ip), links) == Some(Medium::Ethernet));
    let has_wifi = locals
        .iter()
        .any(|&ip| medium_at(IpAddr::V4(ip), links) == Some(Medium::WiFi));
    if has_eth && has_wifi {
        "LAN + Wi-Fi"
    } else if has_eth {
        "Ethernet"
    } else if has_wifi {
        "Wi-Fi"
    } else {
        "LAN"
    }
}

fn direct_link_label(local: Option<IpAddr>, links: &[Link]) -> &'static str {
    match local.and_then(|ip| medium_at(ip, links)) {
        Some(Medium::WiFi) => "Wi-Fi",
        Some(Medium::Ethernet) => "Ethernet",
        None => "LAN",
    }
}

/// The local address the system would send from to reach `remote`.
/// Connecting a UDP socket only looks up the route, sending nothing.
fn source_address(remote: IpAddr) -> Option<IpAddr> {
    let any: SocketAddr = match remote {
        IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = UdpSocket::bind(any).ok()?;
    socket.connect((remote, 9)).ok()?;
    Some(socket.local_addr().ok()?.ip().to_canonical())
}

/// `12.4 Mbit/s` for a rate in bytes per second.
pub fn format_rate(bytes_per_second: f64) -> String {
    let bits = bytes_per_second * 8.0;
    if bits >= 1e9 {
        format!("{:.2} Gbit/s", bits / 1e9)
    } else if bits >= 1e6 {
        format!("{:.1} Mbit/s", bits / 1e6)
    } else {
        format!("{:.0} kbit/s", bits / 1e3)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Medium {
    Ethernet,
    WiFi,
}

/// A network interface this computer is connected through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub name: String,
    pub ip: Ipv4Addr,
    pub medium: Medium,
}

pub(crate) fn interface_links() -> Vec<Link> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    #[cfg(target_os = "macos")]
    let media = macos_media_map();
    interfaces
        .into_iter()
        .filter_map(|i| {
            let if_addrs::IfAddr::V4(v4) = i.addr else {
                return None;
            };
            if v4.ip.is_loopback()
                || is_tailnet_ip(v4.ip.into())
                || (v4.ip.is_link_local() && !crate::lan::is_lan(v4.ip))
            {
                return None;
            }
            #[cfg(target_os = "macos")]
            let link_medium = media.get(&i.name).copied()?;
            #[cfg(not(target_os = "macos"))]
            let link_medium = medium(&i.name)?;
            Some(Link {
                medium: link_medium,
                name: i.name,
                ip: v4.ip,
            })
        })
        .collect()
}

/// Classifies local interface names as `(medium, is_virtual)` so LAN routing
/// can rank wired Ethernet above Wi-Fi and deprioritize virtual adapters
/// (WSL/Hyper-V/Docker/bridges/tunnels) across Linux, Windows, and macOS.
pub(crate) fn classify_interfaces(names: &[&str]) -> HashMap<String, (Option<Medium>, bool)> {
    #[cfg(target_os = "macos")]
    let macos_media = macos_media_map();

    let mut out = HashMap::with_capacity(names.len());
    for &name in names {
        if out.contains_key(name) {
            continue;
        }
        #[cfg(target_os = "macos")]
        let classified = match macos_media.get(name).copied() {
            Some(m) => (Some(m), false),
            None => (None, is_virtual_name(name)),
        };
        #[cfg(target_os = "linux")]
        let classified = {
            let m = medium(name);
            let is_virt = m.is_none() && (is_linux_interface_down(name) || is_virtual_name(name));
            (m, is_virt)
        };
        #[cfg(windows)]
        let classified = (medium(name), is_virtual_label(name));
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        let classified = (None, is_virtual_name(name));
        out.insert(name.to_owned(), classified);
    }
    out
}

#[cfg(target_os = "linux")]
fn is_linux_interface_down(name: &str) -> bool {
    let dir = std::path::Path::new("/sys/class/net").join(name);
    fs::read_to_string(dir.join("operstate"))
        .map(|s| s.trim() == "down")
        .unwrap_or(false)
}

#[cfg_attr(windows, allow(dead_code))]
fn is_virtual_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let prefixes = [
        "lo",
        "utun",
        "awdl",
        "llw",
        "bridge",
        "vmnet",
        "vboxnet",
        "docker",
        "br-",
        "veth",
        "virbr",
        "wg",
        "tun",
        "tap",
        "tailscale",
        "feth",
        "gif",
        "stf",
        "anpi",
        "ipsec",
        "podman",
        "cni",
        "flannel",
        "calico",
        "kube",
    ];
    prefixes.iter().any(|p| lower.starts_with(p)) || is_virtual_label(&lower)
}

#[cfg(target_os = "linux")]
fn medium(name: &str) -> Option<Medium> {
    let dir = std::path::Path::new("/sys/class/net").join(name);
    let state = fs::read_to_string(dir.join("operstate")).unwrap_or_default();
    if state.trim() == "down" {
        return None;
    }
    if dir.join("wireless").exists() || dir.join("phy80211").exists() {
        Some(Medium::WiFi)
    } else if dir.join("device").exists() {
        // Backed by hardware, unlike bridges, containers and tunnels.
        Some(Medium::Ethernet)
    } else {
        None
    }
}

#[cfg(windows)]
fn medium(name: &str) -> Option<Medium> {
    // The adapter's friendly name, such as "Wi-Fi" or "Ethernet 2".
    medium_from_label(name)
}

#[cfg(target_os = "macos")]
fn macos_media_map() -> std::collections::HashMap<String, Medium> {
    use std::collections::HashMap;
    use std::ffi::{CStr, c_char, c_void};

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;
        fn CFStringGetCString(
            string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "SystemConfiguration", kind = "framework")]
    unsafe extern "C" {
        fn SCNetworkInterfaceCopyAll() -> *const c_void;
        fn SCNetworkInterfaceGetBSDName(interface: *const c_void) -> *const c_void;
        fn SCNetworkInterfaceGetInterfaceType(interface: *const c_void) -> *const c_void;
    }

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    let cf_to_string = |cf: *const c_void| -> Option<String> {
        if cf.is_null() {
            return None;
        }
        let mut buf = [0u8; 128];
        // SAFETY: `cf` is a non-null CFStringRef and `buf` is a valid stack buffer.
        let ok = unsafe {
            CFStringGetCString(
                cf,
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        CStr::from_bytes_until_nul(&buf)
            .ok()
            .and_then(|s| s.to_str().ok())
            .map(str::to_owned)
    };

    let mut map = HashMap::new();
    // SAFETY: `SCNetworkInterfaceCopyAll` returns an owned CFArray (released below).
    let list = unsafe { SCNetworkInterfaceCopyAll() };
    if list.is_null() {
        return map;
    }
    let count = unsafe { CFArrayGetCount(list) };
    for idx in 0..count {
        let iface = unsafe { CFArrayGetValueAtIndex(list, idx) };
        if iface.is_null() {
            continue;
        }
        let Some(bsd) = cf_to_string(unsafe { SCNetworkInterfaceGetBSDName(iface) }) else {
            continue;
        };
        let ty = cf_to_string(unsafe { SCNetworkInterfaceGetInterfaceType(iface) });
        let medium = match ty.as_deref() {
            Some("IEEE80211") => Some(Medium::WiFi),
            Some("Ethernet") => Some(Medium::Ethernet),
            _ => None,
        };
        if let Some(m) = medium {
            map.insert(bsd, m);
        }
    }
    unsafe { CFRelease(list) };
    map
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn medium(_name: &str) -> Option<Medium> {
    None
}

fn is_virtual_label(label: &str) -> bool {
    let label = label.to_ascii_lowercase();
    const VIRTUAL: &[&str] = &[
        "vethernet",
        "virtual",
        "vmware",
        "vbox",
        "virtualbox",
        "hyper-v",
        "wsl",
        "docker",
        "loopback",
        "bluetooth",
        "tailscale",
        "zerotier",
        "wireguard",
        "vpn",
        "bridge",
        "local area connection*",
    ];
    VIRTUAL.iter().any(|v| label.contains(v))
}

/// Reads an adapter's name or hardware description.
#[cfg_attr(not(windows), allow(dead_code))]
fn medium_from_label(label: &str) -> Option<Medium> {
    if is_virtual_label(label) {
        return None;
    }
    let label = label.to_ascii_lowercase();
    if ["wi-fi", "wifi", "wlan", "wireless", "airport"]
        .iter()
        .any(|w| label.contains(w))
    {
        Some(Medium::WiFi)
    } else if ["ethernet", "local area connection", "lan"]
        .iter()
        .any(|e| label.contains(e))
    {
        Some(Medium::Ethernet)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_is_on_no_link() {
        let links = [Link {
            name: "eth0".into(),
            ip: Ipv4Addr::new(192, 168, 1, 2),
            medium: Medium::Ethernet,
        }];
        assert_eq!(
            link_for(Ipv4Addr::LOCALHOST.into(), &HashMap::new(), &links),
            None
        );
    }

    #[test]
    fn bound_address_identifies_the_link_when_both_adapters_are_connected() {
        let wired = Ipv4Addr::new(10, 77, 0, 1);
        let wireless = Ipv4Addr::new(192, 168, 1, 7);
        let links = [
            Link {
                name: "eth0".into(),
                ip: wired,
                medium: Medium::Ethernet,
            },
            Link {
                name: "wlan0".into(),
                ip: wireless,
                medium: Medium::WiFi,
            },
        ];
        assert_eq!(direct_link_label(Some(wireless.into()), &links), "Wi-Fi");
        assert_eq!(direct_link_label(Some(wired.into()), &links), "Ethernet");
        assert_eq!(
            direct_link_label(Some(Ipv4Addr::UNSPECIFIED.into()), &links),
            "LAN"
        );
        assert_eq!(direct_link_label(None, &links), "LAN");
        assert_eq!(lan_route_label_with(&[wired], &links), "Ethernet");
        assert_eq!(lan_route_label_with(&[wireless], &links), "Wi-Fi");
        assert_eq!(
            lan_route_label_with(&[wired, wireless], &links),
            "LAN + Wi-Fi"
        );
        assert_eq!(lan_route_label_with(&[wired, wired], &links), "Ethernet");
    }

    #[test]
    fn wireless_hop_uses_the_bound_adapter_and_falls_back_to_the_uplink() {
        let wired = Ipv4Addr::new(10, 77, 0, 1);
        let wireless = Ipv4Addr::new(192, 168, 1, 7);
        let links = [
            Link {
                name: "eth0".into(),
                ip: wired,
                medium: Medium::Ethernet,
            },
            Link {
                name: "wlan0".into(),
                ip: wireless,
                medium: Medium::WiFi,
            },
        ];
        let tailscale: IpAddr = "100.64.0.2".parse().unwrap();
        assert!(!wireless_hop(
            Some(wired.into()),
            &links,
            Some(Medium::WiFi)
        ));
        assert!(wireless_hop(
            Some(wireless.into()),
            &links,
            Some(Medium::Ethernet)
        ));
        // A Tailscale address is not a physical adapter, so the uplink decides.
        assert!(wireless_hop(Some(tailscale), &links, Some(Medium::WiFi)));
        assert!(!wireless_hop(
            Some(tailscale),
            &links,
            Some(Medium::Ethernet)
        ));
        assert!(!wireless_hop(None, &links, None));
    }

    #[test]
    fn formats_rates() {
        assert_eq!(format_rate(0.0), "0 kbit/s");
        assert_eq!(format_rate(1_550_000.0), "12.4 Mbit/s");
        assert_eq!(format_rate(250_000_000.0), "2.00 Gbit/s");
    }

    #[test]
    fn names_adapters() {
        assert_eq!(medium_from_label("Wi-Fi"), Some(Medium::WiFi));
        assert_eq!(medium_from_label("Ethernet 2"), Some(Medium::Ethernet));
        assert_eq!(medium_from_label("vEthernet (WSL)"), None);
        assert_eq!(medium_from_label("Local Area Connection* 11"), None);
        assert_eq!(medium_from_label("Tailscale"), None);
        assert_eq!(medium_from_label("Thunderbolt Bridge"), None);
        assert_eq!(
            medium_from_label("USB 10/100/1000 LAN"),
            Some(Medium::Ethernet)
        );
    }
}
