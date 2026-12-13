//! Coding agents (MCP) activity view for the phone panel.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use anyhow::Result;
use serde::Serialize;

use crate::agents::{Agent, Status};
use crate::mcp;
use crate::peer;
use crate::proto::{AgentActivity, AgentCall, AgentSession, Reply, Request};

const ASK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Serialize)]
pub(crate) struct AgentRegistration {
    pub name: String,
    pub status: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct AgentsView {
    pub sessions: Vec<AgentSession>,
    pub outgoing: Vec<AgentCall>,
    pub incoming: Vec<AgentCall>,
    pub registrations: Vec<AgentRegistration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

pub(crate) async fn fetch(
    address: Ipv4Addr,
    port: u16,
    device_name: &str,
    is_relay: bool,
) -> Result<AgentsView> {
    let mut note = None;
    let host_activity = if is_relay {
        mcp::activity()
    } else {
        let addr = SocketAddr::new(IpAddr::V4(address), port);
        match peer::call_tailscale(
            addr,
            Request::AgentActivity,
            ASK_TIMEOUT,
            b"phone agents done",
        )
        .await
        {
            Ok(Some(Reply::AgentActivity(act))) => act,
            Ok(Some(Reply::Refused(why))) => {
                note = Some(why);
                AgentActivity::default()
            }
            Ok(_) => {
                note = Some(
                    "This computer runs an older Computer Link build without Agents telemetry."
                        .into(),
                );
                AgentActivity::default()
            }
            Err(e) => {
                note = Some(format!("Could not read agent activity: {e:#}"));
                AgentActivity::default()
            }
        }
    };

    // Calls made by the relay computer targeting this device count as incoming.
    let local_activity = if is_relay {
        AgentActivity::default()
    } else {
        mcp::activity()
    };
    let mut incoming: Vec<AgentCall> = local_activity
        .calls
        .into_iter()
        .filter(|c| !c.device.is_empty() && c.device.eq_ignore_ascii_case(device_name))
        .collect();
    incoming.sort_by_key(|a| std::cmp::Reverse(a.at_ms));

    let registrations = if is_relay {
        local_registrations()
    } else {
        Vec::new()
    };

    Ok(AgentsView {
        sessions: host_activity.sessions,
        outgoing: host_activity.calls,
        incoming,
        registrations,
        note,
    })
}

fn local_registrations() -> Vec<AgentRegistration> {
    let exe = std::env::current_exe().ok();
    Agent::ALL
        .into_iter()
        .map(|agent| {
            let status = match exe.as_deref().map(|p| agent.status(p)) {
                Some(Ok(Status::Registered)) => "Set up".to_owned(),
                Some(Ok(Status::NotInstalled)) => "Not installed".to_owned(),
                Some(Ok(Status::Unregistered)) => "Not set up".to_owned(),
                Some(Ok(Status::Outdated(_))) => "Outdated".to_owned(),
                Some(Ok(Status::Taken(_))) => "Name taken".to_owned(),
                _ => "Unknown".to_owned(),
            };
            AgentRegistration {
                name: agent.name().to_owned(),
                status,
            }
        })
        .collect()
}
