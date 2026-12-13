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

/// This computer's LAN addresses with their prefix lengths.
pub fn addresses() -> Vec<(String, Ipv4Addr, u8)> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut found: Vec<_> = interfaces
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) if !v4.ip.is_loopback() && is_lan(v4.ip) => {
                Some((i.name, v4.ip, v4.prefixlen))
            }
            _ => None,
        })
        .collect();
    found.dedup_by_key(|(_, ip, _)| *ip);
    found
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
}
