//! Choose Monitor display topology proxy for the phone panel.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::time::Duration;

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::display_topology::{DisplayCommand, DisplayState};
use crate::peer;
use crate::proto::{Reply, Request};

const DISPLAY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Deserialize)]
pub(crate) struct DisplaysPost {
    pub address: Ipv4Addr,
    pub port: NonZeroU16,
    pub command: DisplayCommand,
}

pub(crate) async fn query(
    address: Ipv4Addr,
    port: u16,
    command: DisplayCommand,
) -> Result<DisplayState> {
    let addr = SocketAddr::new(IpAddr::V4(address), port);
    match peer::call_tailscale(
        addr,
        Request::Displays(command),
        DISPLAY_TIMEOUT,
        b"phone displays done",
    )
    .await?
    {
        Some(Reply::DisplayState(state)) => Ok(state),
        Some(Reply::Refused(why)) => bail!("{why}"),
        _ => bail!("This computer does not support Choose Monitor display topology."),
    }
}
