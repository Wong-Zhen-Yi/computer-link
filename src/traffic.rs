//! How much data Computer Link moves, and over which network links.
//!
//! Every QUIC endpoint (`net`) sends and receives through [`counted`], which
//! adds each datagram's size to process-wide totals per remote address. The
//! host, each session, file transfer and sync run in separate processes, so
//! each one that has used the network writes its totals to a small file
//! named after its process ID. [`Meter`] can add those up by link; the
//! selected computer's own adapter rates for the hardware dashboard are
//! measured on the host instead.

use std::collections::{HashMap, VecDeque};
use std::fmt::Debug;
use std::fs;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Once};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};

use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, Runtime, UdpPoller};

use crate::tailnet::is_tailnet_ip;

/// Bytes received from and sent to each remote address by this process.
static PEERS: Mutex<Vec<Peer>> = Mutex::new(Vec::new());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Peer {
    ip: IpAddr,
    received: u64,
    sent: u64,
}

/// How often a process writes its totals when they have changed.
const PUBLISH_EVERY: Duration = Duration::from_secs(1);
/// How often it rewrites them anyway, so the launcher can tell a quiet
/// process from one that has exited.
const HEARTBEAT: Duration = Duration::from_secs(30);
/// Totals files older than this belong to processes that have exited.
#[allow(dead_code)]
const STALE_AFTER: Duration = Duration::from_secs(120);
/// The rate is averaged over this long, because writers and the launcher
/// sample on their own unaligned seconds.
#[allow(dead_code)]
const RATE_WINDOW: Duration = Duration::from_secs(3);
/// Where traffic relayed by Tailscale, or sent to a peer whose direct path
/// isn't known, leaves this computer: the same way as the internet.
const INTERNET: IpAddr = IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1));

/// Wraps `socket` for quinn, counting every byte it sends and receives.
pub fn counted(socket: std::net::UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
    let inner = quinn::TokioRuntime.wrap_udp_socket(socket)?;
    start_publishing();
    Ok(Arc::new(Counted(inner)))
}

fn count(ip: IpAddr, received: usize, sent: usize) {
    // A dual-stack socket reports IPv4 peers as ::ffff:a.b.c.d.
    let ip = ip.to_canonical();
    let mut peers = PEERS.lock().unwrap();
    let peer = match peers.iter_mut().position(|p| p.ip == ip) {
        Some(i) => &mut peers[i],
        None => {
            peers.push(Peer {
                ip,
                received: 0,
                sent: 0,
            });
            peers.last_mut().unwrap()
        }
    };
    peer.received += received as u64;
    peer.sent += sent as u64;
}

#[derive(Debug)]
struct Counted(Arc<dyn AsyncUdpSocket>);

impl AsyncUdpSocket for Counted {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.0.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        self.0.try_send(transmit)?;
        count(transmit.destination.ip(), 0, transmit.contents.len());
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let poll = self.0.poll_recv(cx, bufs, meta);
        if let Poll::Ready(Ok(n)) = &poll {
            for m in &meta[..*n] {
                count(m.addr.ip(), m.len, 0);
            }
        }
        poll
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.0.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.0.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.0.may_fragment()
    }
}

/// Where processes leave their totals: memory-backed on Linux (`XDG_RUNTIME_DIR`),
/// otherwise a per-user temp directory on macOS and Windows so 1 s updates do
/// not churn persistent Application Support / AppData. Other platforms fall
/// back to the data directory.
fn totals_dir() -> Option<PathBuf> {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
        && runtime.is_absolute()
        && runtime.is_dir()
    {
        return Some(runtime.join("computer-link-traffic"));
    }
    #[cfg(any(target_os = "macos", windows))]
    {
        Some(std::env::temp_dir().join("computer-link-traffic"))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    crate::settings::data_dir()
        .ok()
        .map(|dir| dir.join("traffic"))
}

/// Starts writing this process's totals, once.
fn start_publishing() {
    static START: Once = Once::new();
    if cfg!(test) {
        return;
    }
    START.call_once(|| {
        let Some(dir) = totals_dir() else {
            return;
        };
        let spawned = std::thread::Builder::new()
            .name("traffic".into())
            .spawn(move || publish(dir));
        if let Err(e) = spawned {
            log::debug!("not sharing traffic totals: {e}");
        }
    });
}

fn publish(dir: PathBuf) {
    if let Err(e) = fs::create_dir_all(&dir) {
        log::debug!("not sharing traffic totals in {}: {e}", dir.display());
        return;
    }
    let pid = std::process::id();
    let file = dir.join(pid.to_string());
    let partial = dir.join(format!("{pid}.tmp"));
    let mut written = None;
    let mut last_write = Instant::now();
    loop {
        std::thread::sleep(PUBLISH_EVERY);
        let now = PEERS.lock().unwrap().clone();
        if written.as_ref() == Some(&now) && last_write.elapsed() < HEARTBEAT {
            continue;
        }
        let text: String = now
            .iter()
            .map(|p| format!("{} {} {}\n", p.ip, p.received, p.sent))
            .collect();
        let result = fs::write(&partial, text).and_then(|()| fs::rename(&partial, &file));
        if let Err(e) = result {
            log::debug!("could not write traffic totals: {e}");
        }
        written = Some(now);
        last_write = Instant::now();
    }
}

/// `<ip> <received> <sent>` lines.
fn parse_totals(text: &str) -> Vec<(IpAddr, u64, u64)> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let ip = parts.next()?.parse().ok()?;
            let received = parts.next()?.parse().ok()?;
            let sent = parts.next()?.parse().ok()?;
            Some((ip, received, sent))
        })
        .collect()
}

/// Received and sent bytes over each kind of link. `None` is traffic that
/// left through neither Ethernet nor Wi-Fi, such as a Tailscale exit node.
#[allow(dead_code)]
type ByLink = HashMap<Option<Medium>, (u64, u64)>;

/// Adds up what every Computer Link process on this computer has sent and
/// received, by the link it went over. Kept for tests and callers that still
/// want process-wide Computer Link rates.
#[derive(Default)]
#[allow(dead_code)]
pub struct Meter {
    /// Each process's totals per remote address at the last sample.
    seen: HashMap<(String, IpAddr), (u64, u64)>,
    sampled: Option<Instant>,
    /// Since the launcher started watching.
    totals: ByLink,
    /// `(when, totals)` over the last few seconds.
    history: VecDeque<(Instant, ByLink)>,
}

#[allow(dead_code)]
impl Meter {
    /// Reads the totals files, at most once a second. `link` says which kind
    /// of link traffic to a remote address goes over.
    pub fn sample(&mut self, link: impl Fn(IpAddr) -> Option<Medium>) {
        let now = Instant::now();
        if self
            .sampled
            .is_some_and(|at| now - at < Duration::from_millis(900))
        {
            return;
        }
        let first = self.sampled.is_none();
        self.sampled = Some(now);
        let Some(entries) = totals_dir().and_then(|dir| fs::read_dir(dir).ok()) else {
            return;
        };
        let mut current = HashMap::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".tmp") {
                continue;
            }
            let age = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| SystemTime::now().duration_since(modified).ok());
            if age.is_some_and(|age| age > STALE_AFTER) {
                let _ = fs::remove_file(entry.path());
                continue;
            }
            let text = fs::read_to_string(entry.path()).unwrap_or_default();
            for (ip, received, sent) in parse_totals(&text) {
                current.insert((name.clone(), ip), (received, sent));
            }
        }
        let mut media = HashMap::new();
        for (key, &(received, sent)) in &current {
            let (old_received, old_sent) = match self.seen.get(key) {
                Some(&old) => old,
                // Already running when the launcher opened: count from now.
                None if first => (received, sent),
                // New since: everything it has moved is new.
                None => (0, 0),
            };
            let (r, s) = (growth(old_received, received), growth(old_sent, sent));
            if r == 0 && s == 0 {
                continue;
            }
            let medium = *media.entry(key.1).or_insert_with(|| link(key.1));
            let total = self.totals.entry(medium).or_default();
            total.0 += r;
            total.1 += s;
        }
        self.seen = current;
        self.history.push_back((now, self.totals.clone()));
        while self
            .history
            .front()
            .is_some_and(|(at, _)| now - *at > RATE_WINDOW)
        {
            self.history.pop_front();
        }
    }

    /// Received and sent over `medium` since the launcher opened.
    pub fn total(&self, medium: Option<Medium>) -> (u64, u64) {
        self.totals.get(&medium).copied().unwrap_or_default()
    }

    /// Bytes per second received and sent over `medium`, averaged over the
    /// last few seconds.
    pub fn rate(&self, medium: Option<Medium>) -> (f64, f64) {
        let (Some((t0, old)), Some((t1, new))) = (self.history.front(), self.history.back()) else {
            return (0.0, 0.0);
        };
        if t1 <= t0 {
            return (0.0, 0.0);
        }
        let seconds = (*t1 - *t0).as_secs_f64();
        let (r0, s0) = old.get(&medium).copied().unwrap_or_default();
        let (r1, s1) = new.get(&medium).copied().unwrap_or_default();
        ((r1 - r0) as f64 / seconds, (s1 - s0) as f64 / seconds)
    }
}

/// How much a counter grew. A smaller value means a new process reused the
/// process ID, which started again from zero.
fn growth(old: u64, new: u64) -> u64 {
    if new >= old { new - old } else { new }
}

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

/// The physical medium (`Ethernet` or `WiFi`) of local IPv4 address `ip`, if known.
pub(crate) fn medium_for_ip(ip: Ipv4Addr) -> Option<Medium> {
    medium_at(IpAddr::V4(ip), &interface_links())
}

/// Route label for one or more direct LAN local addresses.
pub(crate) fn lan_route_label(locals: &[Ipv4Addr]) -> &'static str {
    lan_route_label_with(locals, &interface_links())
}

fn lan_route_label_with(locals: &[Ipv4Addr], links: &[Link]) -> &'static str {
    if locals.len() <= 1 {
        return "LAN";
    }
    let has_eth = locals
        .iter()
        .any(|&ip| medium_at(IpAddr::V4(ip), links) == Some(Medium::Ethernet));
    let has_wifi = locals
        .iter()
        .any(|&ip| medium_at(IpAddr::V4(ip), links) == Some(Medium::WiFi));
    if has_eth && has_wifi {
        "LAN + Wi-Fi"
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

/// `1.2 GB` for a byte count.
#[cfg(test)]
fn format_bytes(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.2} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} kB", b / 1e3)
    } else {
        format!("{bytes} B")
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

/// The Ethernet and Wi-Fi interfaces that have an IPv4 address, leaving out
/// virtual ones (Tailscale, containers, VPNs) where the system says which
/// those are.
#[allow(dead_code)]
pub fn links() -> Vec<Link> {
    let mut found = interface_links();
    found.dedup_by(|a, b| a.name == b.name);
    found
}

fn interface_links() -> Vec<Link> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    interfaces
        .into_iter()
        .filter_map(|i| {
            let if_addrs::IfAddr::V4(v4) = i.addr else {
                return None;
            };
            if v4.ip.is_loopback() || v4.ip.is_link_local() || is_tailnet_ip(v4.ip.into()) {
                return None;
            }
            Some(Link {
                medium: medium(&i.name)?,
                name: i.name,
                ip: v4.ip,
            })
        })
        .collect()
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
fn medium(name: &str) -> Option<Medium> {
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
        ) -> bool;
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
        if !ok {
            return None;
        }
        CStr::from_bytes_until_nul(&buf)
            .ok()
            .and_then(|s| s.to_str().ok())
            .map(str::to_owned)
    };

    // SAFETY: `SCNetworkInterfaceCopyAll` returns an owned CFArray (released below).
    let list = unsafe { SCNetworkInterfaceCopyAll() };
    if list.is_null() {
        return None;
    }
    let count = unsafe { CFArrayGetCount(list) };
    let mut found = None;
    for idx in 0..count {
        let iface = unsafe { CFArrayGetValueAtIndex(list, idx) };
        if iface.is_null() {
            continue;
        }
        let bsd = unsafe { SCNetworkInterfaceGetBSDName(iface) };
        if cf_to_string(bsd).as_deref() != Some(name) {
            continue;
        }
        let ty = cf_to_string(unsafe { SCNetworkInterfaceGetInterfaceType(iface) });
        found = match ty.as_deref() {
            Some("IEEE80211") => Some(Medium::WiFi),
            Some("Ethernet") => Some(Medium::Ethernet),
            _ => None,
        };
        break;
    }
    unsafe { CFRelease(list) };
    found
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn medium(_name: &str) -> Option<Medium> {
    None
}

/// Reads an adapter's name or hardware description.
#[cfg_attr(any(target_os = "linux", target_os = "macos"), allow(dead_code))]
fn medium_from_label(label: &str) -> Option<Medium> {
    let label = label.to_ascii_lowercase();
    let virtual_adapter = [
        "vethernet",
        "virtual",
        "vmware",
        "hyper-v",
        "loopback",
        "bluetooth",
        "tailscale",
        "vpn",
        "bridge",
    ];
    if virtual_adapter.iter().any(|v| label.contains(v)) {
        None
    } else if ["wi-fi", "wifi", "wlan", "wireless", "airport"]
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
    fn parses_totals() {
        let ip: IpAddr = "192.168.1.5".parse().unwrap();
        assert_eq!(
            parse_totals("192.168.1.5 12 34\nbroken\n100.64.0.1 x 1\n"),
            vec![(ip, 12, 34)]
        );
    }

    #[test]
    fn counts_by_remote_address() {
        let ip: IpAddr = "10.9.8.7".parse().unwrap();
        let mapped: IpAddr = "::ffff:10.9.8.7".parse().unwrap();
        count(ip, 100, 0);
        count(mapped, 0, 40);
        let peer = *PEERS.lock().unwrap().iter().find(|p| p.ip == ip).unwrap();
        assert_eq!((peer.received, peer.sent), (100, 40));
    }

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
        assert_eq!(lan_route_label_with(&[wired], &links), "LAN");
        assert_eq!(
            lan_route_label_with(&[wired, wireless], &links),
            "LAN + Wi-Fi"
        );
        assert_eq!(lan_route_label_with(&[wired, wired], &links), "LAN");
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
    fn restarted_counters_count_from_zero() {
        assert_eq!(growth(100, 150), 50);
        assert_eq!(growth(100, 30), 30);
    }

    #[test]
    fn formats_rates_and_sizes() {
        assert_eq!(format_rate(0.0), "0 kbit/s");
        assert_eq!(format_rate(1_550_000.0), "12.4 Mbit/s");
        assert_eq!(format_rate(250_000_000.0), "2.00 Gbit/s");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_234_567_890), "1.23 GB");
    }

    #[test]
    fn names_adapters() {
        assert_eq!(medium_from_label("Wi-Fi"), Some(Medium::WiFi));
        assert_eq!(medium_from_label("Ethernet 2"), Some(Medium::Ethernet));
        assert_eq!(medium_from_label("vEthernet (WSL)"), None);
        assert_eq!(medium_from_label("Tailscale"), None);
        assert_eq!(medium_from_label("Thunderbolt Bridge"), None);
        assert_eq!(
            medium_from_label("USB 10/100/1000 LAN"),
            Some(Medium::Ethernet)
        );
    }
}
