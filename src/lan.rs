//! Direct LAN paths: local addresses, the one-time session tickets a host
//! issues over the tailnet, and the saved pairings (`saved`) that keep the
//! LAN working while Tailscale can't reach the other computer.

pub mod saved;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, ensure};
use zeroize::Zeroize;

use crate::proto::LanTicket;
use crate::traffic::{self, Medium};

const TICKET_LIFETIME: Duration = Duration::from_secs(20);
const MAX_PENDING: usize = 32;
/// Failed LAN ticket/key checks allowed per source address in [`FAIL_WINDOW`].
const FAIL_LIMIT: u32 = 20;
const FAIL_WINDOW: Duration = Duration::from_secs(60);
const BLOCK_FOR: Duration = Duration::from_secs(60);
/// Largest DER certificate a LAN pairing may carry. Real host certs are about
/// 1 KiB; anything much larger is treated as abuse / memory DoS.
pub const MAX_CERTIFICATE: usize = 16 * 1024;

/// Refuses an empty or oversized LAN certificate before it is pinned or saved.
pub fn check_certificate(cert: &[u8]) -> Result<()> {
    ensure!(!cert.is_empty(), "missing LAN certificate");
    ensure!(
        cert.len() <= MAX_CERTIFICATE,
        "LAN certificate is too large ({} bytes)",
        cert.len()
    );
    Ok(())
}

/// How a client reaches the host's desktop. Sent to other computers inside
/// `proto::RouteNote`, where postcard encodes it by index: only append.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Route {
    /// Stream over the LAN when both devices share one, otherwise over Tailscale (default).
    #[default]
    Auto,
    /// Stream over the LAN only.
    Lan,
    /// Stream directly over Tailscale.
    Tailscale,
    /// Connect directly over local Wi-Fi/Ethernet using a saved pairing without Tailscale.
    #[value(name = "local-wifi", alias = "local")]
    #[serde(rename = "local-wifi")]
    LocalWifi,
}

impl Route {
    pub const ALL: [Route; 4] = [Route::Auto, Route::Lan, Route::LocalWifi, Route::Tailscale];

    pub fn as_arg(self) -> &'static str {
        match self {
            Route::Auto => "auto",
            Route::Lan => "lan",
            Route::Tailscale => "tailscale",
            Route::LocalWifi => "local-wifi",
        }
    }

    pub fn from_arg(value: &str) -> Option<Self> {
        if value == "local" {
            return Some(Route::LocalWifi);
        }
        Self::ALL.into_iter().find(|r| r.as_arg() == value)
    }

    /// Wire-compatible route for `proto::RouteNote` so older peers never see a
    /// discriminant past `Tailscale` (2).
    pub fn for_wire(self) -> Self {
        match self {
            Route::LocalWifi => Route::Lan,
            other => other,
        }
    }
}

/// Private (10/8, 172.16/12, 192.168/16) or usable link-local (169.254/16) IPv4.
pub fn is_lan(ip: Ipv4Addr) -> bool {
    ip.is_private() || (ip.is_link_local() && !matches!(ip.octets()[2], 0 | 255))
}

/// Preference tier for one local LAN address (lower is preferred).
/// Wired Ethernet comes first (private subnet before link-local), then
/// unclassified non-virtual private interfaces, then Wi-Fi, then non-virtual
/// link-local, then virtual adapters (WSL/Hyper-V/Docker/bridges).
pub(crate) fn local_address_rank(ip: Ipv4Addr, medium: Option<Medium>, is_virtual: bool) -> u8 {
    if is_virtual {
        return 5;
    }
    let link_local = ip.is_link_local();
    match (medium, link_local) {
        (Some(Medium::Ethernet), false) => 0,
        (Some(Medium::Ethernet), true) => 1,
        (None, false) => 2,
        (Some(Medium::WiFi), false) => 3,
        (_, true) => 4,
    }
}

pub(crate) type LocalAddresses = Vec<(String, Ipv4Addr, u8)>;
pub(crate) type InterfaceMedia = HashMap<String, (Option<Medium>, bool)>;

/// This computer's LAN addresses with their prefix lengths, ordered so wired
/// Ethernet interfaces come before Wi-Fi and virtual adapters come last.
pub fn addresses() -> LocalAddresses {
    addresses_with_media().0
}

/// Like [`addresses`], also returning the classified interface media map so
/// callers that rank multiple peer address lists only query OS interfaces once.
pub(crate) fn addresses_with_media() -> (LocalAddresses, InterfaceMedia) {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return (Vec::new(), HashMap::new());
    };
    let raw: Vec<_> = interfaces
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) if !v4.ip.is_loopback() && is_lan(v4.ip) => {
                Some((i.name, v4.ip, v4.prefixlen))
            }
            _ => None,
        })
        .collect();
    let names: Vec<&str> = raw.iter().map(|(n, _, _)| n.as_str()).collect();
    let media = traffic::classify_interfaces(&names);
    let sorted = sort_and_dedup_addresses(raw, &media);
    (sorted, media)
}

fn sort_and_dedup_addresses(
    mut entries: Vec<(String, Ipv4Addr, u8)>,
    media: &HashMap<String, (Option<Medium>, bool)>,
) -> Vec<(String, Ipv4Addr, u8)> {
    entries.sort_by_key(|(name, ip, _)| {
        let (med, is_virt) = media.get(name).copied().unwrap_or((None, false));
        local_address_rank(*ip, med, is_virt)
    });
    let mut seen = std::collections::HashSet::with_capacity(entries.len());
    entries.retain(|(_, ip, _)| seen.insert(*ip));
    entries
}

/// Lists this computer's local LAN IPv4 addresses split into `(wired, wifi)`
/// lists so peers can prefer wired Ethernet addresses over Wi-Fi ones even
/// when both share the same subnet.
pub fn local_media() -> (Vec<Ipv4Addr>, Vec<Ipv4Addr>) {
    let (addrs, media) = addresses_with_media();
    split_local_media(&addrs, &media)
}

pub(crate) fn split_local_media(
    addrs: &[(String, Ipv4Addr, u8)],
    media: &HashMap<String, (Option<Medium>, bool)>,
) -> (Vec<Ipv4Addr>, Vec<Ipv4Addr>) {
    let mut wired = Vec::new();
    let mut wifi = Vec::new();
    for (name, ip, _) in addrs {
        match media.get(name).copied().unwrap_or((None, false)) {
            (Some(Medium::Ethernet), false) => wired.push(*ip),
            (Some(Medium::WiFi), false) => wifi.push(*ip),
            _ => {}
        }
    }
    (wired, wifi)
}

/// The network address of `ip` in a subnet with `prefix` bits (capped at 32).
pub fn network(ip: Ipv4Addr, prefix: u8) -> Ipv4Addr {
    let mask = u32::MAX
        .checked_shl(32 - u32::from(prefix.min(32)))
        .unwrap_or(0);
    (u32::from(ip) & mask).into()
}

/// Pairs each local address with the host addresses on the same subnet.
pub fn routes(local: &[(Ipv4Addr, u8)], host: &[Ipv4Addr]) -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let mut out = Vec::new();
    for &(mine, prefix) in local {
        for &theirs in host {
            if theirs != mine && is_lan(theirs) && network(mine, prefix) == network(theirs, prefix)
            {
                out.push((mine, theirs));
            }
        }
    }
    out
}

/// One candidate direct-LAN `(local, remote)` path with its preference tier
/// (lower is better; wired Ethernet always outranks Wi-Fi).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RankedRoute {
    pub local: Ipv4Addr,
    pub remote: Ipv4Addr,
    pub tier: u8,
    pub local_medium: Option<Medium>,
}

/// Highest tier that still represents a preferred wired Ethernet path
/// (at least local wired to non-Wi-Fi remote, or remote wired).
pub const WIRED_MAX_TIER: u8 = 5;

/// Preference tier for a `(local, remote)` LAN path (lower is better).
/// Wired Ethernet paths always outrank Wi-Fi paths, and virtual adapters
/// always rank last.
pub fn route_tier(
    local_ip: Ipv4Addr,
    local_medium: Option<Medium>,
    local_virtual: bool,
    remote_ip: Ipv4Addr,
    remote_wired: &[Ipv4Addr],
    remote_wifi: &[Ipv4Addr],
) -> u8 {
    if local_virtual {
        return 12;
    }
    let link_local = local_ip.is_link_local() || remote_ip.is_link_local();
    let r_wired = remote_wired.contains(&remote_ip);
    let r_wifi = remote_wifi.contains(&remote_ip);
    match (local_medium, r_wired, r_wifi, link_local) {
        // Both sides confirmed wired Ethernet.
        (Some(Medium::Ethernet), true, _, false) => 0,
        (Some(Medium::Ethernet), true, _, true) => 1,
        // Local wired Ethernet to remote with unknown medium (e.g. older host).
        (Some(Medium::Ethernet), false, false, false) => 2,
        (Some(Medium::Ethernet), false, false, true) => 3,
        // Local unknown physical to confirmed wired remote.
        (None, true, _, false) => 4,
        (None, true, _, true) => 5,
        // Hybrid: one side wired Ethernet, the other Wi-Fi (still beats dual Wi-Fi).
        (Some(Medium::Ethernet), _, true, _) => 6,
        (Some(Medium::WiFi), true, _, _) => 7,
        // Both sides unknown physical (private subnet).
        (None, false, false, false) => 8,
        // Wi-Fi paths (private subnet).
        (Some(Medium::WiFi), false, false, false) => 9,
        (Some(Medium::WiFi), false, true, false) => 10,
        (None, false, true, false) => 10,
        // Non-wired link-local paths.
        (_, _, _, true) => 11,
    }
}

/// Pairs local interfaces with matching same-subnet host addresses and sorts
/// them so wired Ethernet routes come before Wi-Fi and virtual adapters last.
pub fn routes_ranked(
    local: &[(String, Ipv4Addr, u8)],
    host: &[Ipv4Addr],
    remote_wired: &[Ipv4Addr],
    remote_wifi: &[Ipv4Addr],
) -> Vec<RankedRoute> {
    let names: Vec<&str> = local.iter().map(|(n, _, _)| n.as_str()).collect();
    let media = traffic::classify_interfaces(&names);
    routes_ranked_with(local, &media, host, remote_wired, remote_wifi)
}

pub(crate) fn routes_ranked_with(
    local: &[(String, Ipv4Addr, u8)],
    media: &HashMap<String, (Option<Medium>, bool)>,
    host: &[Ipv4Addr],
    remote_wired: &[Ipv4Addr],
    remote_wifi: &[Ipv4Addr],
) -> Vec<RankedRoute> {
    let mut out = Vec::new();
    for (name, mine, prefix) in local {
        let (local_medium, local_virtual) = media.get(name).copied().unwrap_or((None, false));
        for &theirs in host {
            if theirs != *mine
                && is_lan(theirs)
                && network(*mine, *prefix) == network(theirs, *prefix)
            {
                let tier = route_tier(
                    *mine,
                    local_medium,
                    local_virtual,
                    theirs,
                    remote_wired,
                    remote_wifi,
                );
                out.push(RankedRoute {
                    local: *mine,
                    remote: theirs,
                    tier,
                    local_medium,
                });
            }
        }
    }
    out.sort_by_key(|r| r.tier);
    out
}

/// Returns whether this computer currently has a wired Ethernet LAN route to
/// `host`.
pub(crate) fn has_wired_route_with(
    local: &[(String, Ipv4Addr, u8)],
    media: &HashMap<String, (Option<Medium>, bool)>,
    host: &[Ipv4Addr],
    remote_wired: &[Ipv4Addr],
    remote_wifi: &[Ipv4Addr],
) -> bool {
    routes_ranked_with(local, media, host, remote_wired, remote_wifi)
        .first()
        .is_some_and(|r| r.tier <= WIRED_MAX_TIER)
}

/// Summarizes the best shared LAN medium detected between `local` and `host`:
/// `"ethernet"`, `"wifi"`, `"lan"`, or `None` when no subnet is shared.
pub fn detected_lan_link(
    local: &[(String, Ipv4Addr, u8)],
    host: &[Ipv4Addr],
    remote_wired: &[Ipv4Addr],
    remote_wifi: &[Ipv4Addr],
) -> Option<&'static str> {
    let best = routes_ranked(local, host, remote_wired, remote_wifi)
        .into_iter()
        .next()?;
    Some(match best.tier {
        0..=5 => "ethernet",
        6..=7 => "ethernet",
        9..=10 => "wifi",
        _ => "lan",
    })
}

#[derive(Default)]
pub struct Tickets(Mutex<Vec<(LanTicket, Instant, String)>>);

impl Tickets {
    pub fn issue(&self, device: String) -> Result<LanTicket> {
        let mut tickets = self.0.lock().unwrap();
        let now = Instant::now();
        drop_expired(&mut tickets, now);
        ensure!(
            tickets.len() < MAX_PENDING,
            "too many pending LAN connections"
        );

        let mut bytes = [0; 32];
        rustls::crypto::ring::default_provider()
            .secure_random
            .fill(&mut bytes)
            .map_err(|_| anyhow!("could not generate a LAN ticket"))?;
        let ticket = LanTicket(bytes);
        tickets.push((
            ticket,
            now + TICKET_LIFETIME,
            crate::tailnet::sanitize_label(&device),
        ));
        Ok(ticket)
    }

    pub fn redeem(&self, mut presented: LanTicket) -> Option<String> {
        let mut tickets = self.0.lock().unwrap();
        let now = Instant::now();
        // Compare against every pending ticket in constant time so a wrong
        // guess does not short-circuit on a HashMap lookup path.
        let mut match_idx = None;
        let mut live = false;
        for (i, (ticket, expires, _)) in tickets.iter().enumerate() {
            if eq_secret(ticket.as_ref(), presented.as_ref()) {
                match_idx = Some(i);
                live = *expires > now;
            }
        }
        let device = match_idx.map(|i| {
            let (mut ticket, _, device) = tickets.remove(i);
            ticket.zeroize();
            // Sanitize again for tickets issued before labels were cleaned.
            crate::tailnet::sanitize_label(&device)
        });
        drop_expired(&mut tickets, now);
        presented.zeroize();
        device.filter(|_| live)
    }
}

fn drop_expired(tickets: &mut Vec<(LanTicket, Instant, String)>, now: Instant) {
    let mut i = 0;
    while i < tickets.len() {
        if tickets[i].1 <= now {
            tickets.swap_remove(i).0.zeroize();
        } else {
            i += 1;
        }
    }
}

fn eq_secret(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b) {
        diff |= left ^ right;
    }
    diff == 0
}

/// Per-source limits on failed LAN ticket/key checks, so a LAN neighbour
/// cannot hammer the host with guesses.
#[derive(Default)]
pub struct RedeemLimit(Mutex<HashMap<IpAddr, FailureWindow>>);

#[derive(Clone, Copy)]
struct FailureWindow {
    count: u32,
    window_start: Instant,
    blocked_until: Option<Instant>,
}

impl RedeemLimit {
    /// Whether `ip` may attempt another LAN credential check.
    pub fn allow(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut map = self.0.lock().unwrap();
        match map.get(&ip) {
            Some(window) if window.blocked_until.is_some_and(|until| until > now) => false,
            Some(window) if now.duration_since(window.window_start) >= FAIL_WINDOW => {
                map.remove(&ip);
                true
            }
            _ => true,
        }
    }

    pub fn failed(&self, ip: IpAddr) {
        let now = Instant::now();
        let mut map = self.0.lock().unwrap();
        let window = map.entry(ip).or_insert(FailureWindow {
            count: 0,
            window_start: now,
            blocked_until: None,
        });
        if window.blocked_until.is_some_and(|until| until > now) {
            return;
        }
        if now.duration_since(window.window_start) >= FAIL_WINDOW {
            *window = FailureWindow {
                count: 0,
                window_start: now,
                blocked_until: None,
            };
        }
        window.count = window.count.saturating_add(1);
        if window.count >= FAIL_LIMIT {
            window.blocked_until = Some(now + BLOCK_FOR);
            window.count = 0;
            window.window_start = now;
        }
    }

    pub fn succeeded(&self, ip: IpAddr) {
        self.0.lock().unwrap().remove(&ip);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    #[test]
    fn lan_addresses() {
        for yes in ["192.168.1.6", "10.0.0.2", "172.20.1.1", "169.254.13.203"] {
            assert!(is_lan(ip(yes)), "{yes}");
        }
        for no in [
            "100.64.0.10",
            "8.8.8.8",
            "169.254.0.5",
            "169.254.255.1",
            "127.0.0.1",
        ] {
            assert!(!is_lan(ip(no)), "{no}");
        }
    }

    #[test]
    fn routes_stay_on_one_subnet() {
        let local = [(ip("192.168.1.3"), 24), (ip("169.254.219.214"), 16)];
        let host = [
            ip("192.168.1.6"),
            ip("192.168.2.6"),
            ip("169.254.13.203"),
            ip("192.168.1.3"),
        ];
        assert_eq!(
            routes(&local, &host),
            [
                (ip("192.168.1.3"), ip("192.168.1.6")),
                (ip("169.254.219.214"), ip("169.254.13.203")),
            ]
        );
    }

    #[test]
    fn route_defaults_to_auto_while_preserving_wire_discriminants() {
        assert_eq!(Route::default(), Route::Auto);
        assert_eq!(postcard::to_allocvec(&Route::Auto).unwrap(), [0]);
        assert_eq!(postcard::to_allocvec(&Route::Lan).unwrap(), [1]);
        assert_eq!(postcard::to_allocvec(&Route::Tailscale).unwrap(), [2]);
        assert_eq!(postcard::to_allocvec(&Route::LocalWifi).unwrap(), [3]);
        assert_eq!(Route::LocalWifi.for_wire(), Route::Lan);
        assert_eq!(Route::from_arg("local-wifi"), Some(Route::LocalWifi));
        assert_eq!(Route::from_arg("local"), Some(Route::LocalWifi));
    }

    #[test]
    fn tickets_expire_and_can_only_be_used_once() {
        let tickets = Tickets::default();
        let ticket = tickets.issue("viewer".into()).unwrap();
        assert!(tickets.redeem(LanTicket::default()).is_none());
        assert_eq!(tickets.redeem(ticket).as_deref(), Some("viewer"));
        assert!(tickets.redeem(ticket).is_none());

        let expired = tickets.issue("viewer".into()).unwrap();
        tickets
            .0
            .lock()
            .unwrap()
            .iter_mut()
            .find(|(t, ..)| t == &expired)
            .unwrap()
            .1 = Instant::now();
        assert!(tickets.redeem(expired).is_none());
    }

    #[test]
    fn redeem_limit_blocks_after_repeated_failures() {
        let limit = RedeemLimit::default();
        let ip: IpAddr = "192.168.1.50".parse().unwrap();
        for _ in 0..FAIL_LIMIT - 1 {
            assert!(limit.allow(ip));
            limit.failed(ip);
        }
        assert!(limit.allow(ip));
        limit.failed(ip);
        assert!(!limit.allow(ip));
        limit.succeeded(ip);
        assert!(limit.allow(ip));
    }

    #[test]
    fn tickets_sanitize_device_names_on_redeem() {
        let tickets = Tickets::default();
        let ticket = tickets.issue("evil\nINFO fake".into()).unwrap();
        assert_eq!(tickets.redeem(ticket).as_deref(), Some("evil?INFO fake"));
    }

    #[test]
    fn check_certificate_rejects_empty_and_oversized_ders() {
        assert!(check_certificate(&[]).is_err());
        assert!(check_certificate(&[1, 2, 3]).is_ok());
        assert!(check_certificate(&vec![0; MAX_CERTIFICATE + 1]).is_err());
    }

    #[test]
    fn addresses_sort_wired_ethernet_before_wifi_and_virtual_last() {
        let raw = vec![
            ("vEthernet (WSL)".into(), ip("192.168.112.1"), 20),
            ("Wi-Fi".into(), ip("192.168.1.7"), 24),
            ("enp34s0".into(), ip("169.254.219.214"), 16),
            ("Ethernet 2".into(), ip("10.77.0.2"), 24),
        ];
        let media = HashMap::from([
            ("vEthernet (WSL)".into(), (None, true)),
            ("Wi-Fi".into(), (Some(Medium::WiFi), false)),
            ("enp34s0".into(), (Some(Medium::Ethernet), false)),
            ("Ethernet 2".into(), (Some(Medium::Ethernet), false)),
        ]);
        let sorted = sort_and_dedup_addresses(raw, &media);
        let ips: Vec<Ipv4Addr> = sorted.into_iter().map(|(_, addr, _)| addr).collect();
        assert_eq!(
            ips,
            vec![
                ip("10.77.0.2"),
                ip("169.254.219.214"),
                ip("192.168.1.7"),
                ip("192.168.112.1"),
            ]
        );
    }

    #[test]
    fn routes_ranked_prefers_wired_ethernet_over_wifi_on_shared_and_separate_subnets() {
        let local = vec![
            ("Wi-Fi".into(), ip("192.168.1.7"), 24),
            ("Ethernet 2".into(), ip("192.168.1.8"), 24),
            ("Ethernet 3".into(), ip("10.77.0.2"), 24),
            ("vEthernet (WSL)".into(), ip("192.168.112.1"), 20),
        ];
        let media = HashMap::from([
            ("Wi-Fi".into(), (Some(Medium::WiFi), false)),
            ("Ethernet 2".into(), (Some(Medium::Ethernet), false)),
            ("Ethernet 3".into(), (Some(Medium::Ethernet), false)),
            ("vEthernet (WSL)".into(), (None, true)),
        ]);
        // Host has Wi-Fi listed before Ethernet on 192.168.1.0/24, plus direct cable on 10.77.0.1.
        let host = vec![
            ip("192.168.1.20"),
            ip("192.168.1.21"),
            ip("10.77.0.1"),
            ip("192.168.112.2"),
        ];
        let remote_wired = vec![ip("192.168.1.21"), ip("10.77.0.1")];
        let remote_wifi = vec![ip("192.168.1.20")];
        let ranked = routes_ranked_with(&local, &media, &host, &remote_wired, &remote_wifi);

        // Dual wired Ethernet routes must come first (tier 0), before hybrid or dual Wi-Fi.
        assert_eq!(ranked[0].tier, 0);
        assert_eq!(ranked[1].tier, 0);
        let top_remotes: Vec<Ipv4Addr> = ranked[..2].iter().map(|r| r.remote).collect();
        assert!(top_remotes.contains(&ip("10.77.0.1")));
        assert!(top_remotes.contains(&ip("192.168.1.21")));
        // Virtual adapter route is always ranked last.
        assert_eq!(ranked.last().unwrap().remote, ip("192.168.112.2"));
        assert_eq!(ranked.last().unwrap().tier, 12);

        // Even when a laptop is only on Wi-Fi, it prefers the desktop's wired Ethernet IP.
        let wifi_only_local = vec![("Wi-Fi".into(), ip("192.168.1.7"), 24)];
        let hybrid = routes_ranked_with(
            &wifi_only_local,
            &media,
            &[ip("192.168.1.20"), ip("192.168.1.21")],
            &[ip("192.168.1.21")],
            &[ip("192.168.1.20")],
        );
        assert_eq!(hybrid[0].remote, ip("192.168.1.21"));
        assert!(hybrid[0].tier < hybrid[1].tier);

        // Direct link-local Ethernet cable beats Wi-Fi.
        let cable_local = vec![
            ("Wi-Fi".into(), ip("192.168.1.7"), 24),
            ("eth0".into(), ip("169.254.10.1"), 16),
        ];
        let cable_media = HashMap::from([
            ("Wi-Fi".into(), (Some(Medium::WiFi), false)),
            ("eth0".into(), (Some(Medium::Ethernet), false)),
        ]);
        let cable = routes_ranked_with(
            &cable_local,
            &cable_media,
            &[ip("192.168.1.20"), ip("169.254.10.2")],
            &[],
            &[],
        );
        assert_eq!(cable[0].remote, ip("169.254.10.2"));
        assert!(cable[0].tier < cable[1].tier);
    }
}
