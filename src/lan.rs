//! Direct LAN paths: local addresses, the one-time session tickets a host
//! issues over the tailnet, and the saved pairings (`saved`) that keep the
//! LAN working while Tailscale can't reach the other computer.

pub mod saved;

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, ensure};

use crate::proto::LanTicket;

const TICKET_LIFETIME: Duration = Duration::from_secs(20);
const MAX_PENDING: usize = 32;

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
    /// Stream over the LAN when both devices share one, otherwise over Tailscale.
    #[default]
    Auto,
    /// Stream over the LAN only.
    Lan,
    /// Stream over Tailscale only.
    Tailscale,
}

impl Route {
    pub const ALL: [Route; 3] = [Route::Auto, Route::Lan, Route::Tailscale];

    pub fn as_arg(self) -> &'static str {
        match self {
            Route::Auto => "auto",
            Route::Lan => "lan",
            Route::Tailscale => "tailscale",
        }
    }

    pub fn from_arg(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_arg() == value)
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
pub struct Tickets(Mutex<HashMap<LanTicket, (Instant, String)>>);

impl Tickets {
    pub fn issue(&self, device: String) -> Result<LanTicket> {
        let mut tickets = self.0.lock().unwrap();
        let now = Instant::now();
        tickets.retain(|_, (expires, _)| *expires > now);
        ensure!(
            tickets.len() < MAX_PENDING,
            "too many pending LAN connections"
        );

        let mut ticket = [0; 32];
        rustls::crypto::ring::default_provider()
            .secure_random
            .fill(&mut ticket)
            .map_err(|_| anyhow!("could not generate a LAN ticket"))?;
        tickets.insert(ticket, (now + TICKET_LIFETIME, device));
        Ok(ticket)
    }

    pub fn redeem(&self, ticket: LanTicket) -> Option<String> {
        let (expires, device) = self.0.lock().unwrap().remove(&ticket)?;
        (expires > Instant::now()).then_some(device)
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
    fn tickets_expire_and_can_only_be_used_once() {
        let tickets = Tickets::default();
        let ticket = tickets.issue("viewer".into()).unwrap();
        assert!(tickets.redeem([0; 32]).is_none());
        assert_eq!(tickets.redeem(ticket).as_deref(), Some("viewer"));
        assert!(tickets.redeem(ticket).is_none());

        let expired = tickets.issue("viewer".into()).unwrap();
        tickets.0.lock().unwrap().get_mut(&expired).unwrap().0 = Instant::now();
        assert!(tickets.redeem(expired).is_none());
    }
}
