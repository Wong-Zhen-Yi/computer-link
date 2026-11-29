//! One-time authorizations for Ethernet sessions, issued over the tailnet.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, ensure};

use crate::proto::EthernetTicket;

const TICKET_LIFETIME: Duration = Duration::from_secs(20);
const MAX_PENDING: usize = 32;

pub fn link_local(value: &str) -> Result<Ipv4Addr, String> {
    let ip: Ipv4Addr = value
        .parse()
        .map_err(|_| format!("{value} must be an IPv4 link-local address (169.254.x.x)"))?;
    if !is_link_local(ip) {
        return Err(format!(
            "{value} is outside the usable IPv4 link-local range"
        ));
    }
    Ok(ip)
}

pub fn is_link_local(ip: Ipv4Addr) -> bool {
    ip.is_link_local() && !matches!(ip.octets()[2], 0 | 255)
}

#[derive(Default)]
pub struct Tickets(Mutex<HashMap<EthernetTicket, (Instant, String)>>);

impl Tickets {
    pub fn issue(&self, device: String) -> Result<EthernetTicket> {
        let mut tickets = self.0.lock().unwrap();
        let now = Instant::now();
        tickets.retain(|_, (expires, _)| *expires > now);
        ensure!(
            tickets.len() < MAX_PENDING,
            "too many pending Ethernet connections"
        );

        let mut ticket = [0; 32];
        rustls::crypto::ring::default_provider()
            .secure_random
            .fill(&mut ticket)
            .map_err(|_| anyhow!("could not generate an Ethernet ticket"))?;
        tickets.insert(ticket, (now + TICKET_LIFETIME, device));
        Ok(ticket)
    }

    pub fn redeem(&self, ticket: EthernetTicket) -> Option<String> {
        let (expires, device) = self.0.lock().unwrap().remove(&ticket)?;
        (expires > Instant::now()).then_some(device)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
