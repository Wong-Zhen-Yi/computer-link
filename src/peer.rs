//! Peer connection transport: route selection (`auto`, `lan`, `tailscale`),
//! LAN pairing/saved-key fallback, multipath lane opening, link labeling, and
//! one-shot `Hello`/`Reply` RPC.
//!
//! Centralizes the route-fallback state machine previously duplicated across
//! desktop sessions, file transfers, folder sync, screen previews, host load
//! watchers, power controls, and remote hosting controls.

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Result;
use serde::de::DeserializeOwned;

use crate::client::{self, Located, OpenedLan};
use crate::lan::Route;
use crate::net::{self, Traffic};
use crate::proto::{self, Hello, LanTicket, Reply, Request};

/// An opened peer connection along a chosen `Route`.
pub(crate) struct PeerConn {
    pub endpoint: quinn::Endpoint,
    pub conn: quinn::Connection,
    /// Present when `conn` reached the host directly over a LAN subnet and
    /// must redeem a ticket or saved LAN key in its `Hello` request.
    pub ticket: Option<LanTicket>,
    /// Human-readable route label (`Ethernet`, `Wi-Fi`, `LAN`, `LAN + Wi-Fi`,
    /// or `Tailscale`).
    pub via: &'static str,
}

impl PeerConn {
    /// Closes the connection and waits briefly for the endpoint to drain.
    pub async fn close_gracefully(self, reason: &[u8]) {
        self.conn.close(0u32.into(), reason);
        let _ = tokio::time::timeout(Duration::from_secs(1), self.endpoint.wait_idle()).await;
    }
}

/// Opens a single connection to `device` using `route` and the caller's
/// `traffic` profile (`Traffic::Desktop` for interactive/control/preview/load,
/// `Traffic::Files` for bulk transfers).
pub(crate) async fn open_route(
    device: &str,
    port: u16,
    route: Route,
    traffic: Traffic,
) -> Result<PeerConn> {
    let target = client::locate(device, port).await?;
    open_target_route(&target, route, traffic).await
}

/// Opens a single connection to an already-located peer using `route` and `traffic`.
pub(crate) async fn open_target_route(
    target: &Located,
    route: Route,
    traffic: Traffic,
) -> Result<PeerConn> {
    let tailnet = net::client_for(traffic)?;
    let has_tailnet = target.tailnet.is_some();
    select_route_with(
        route,
        has_tailnet,
        || async {
            let (endpoint, conn, ticket) = client::open_lan(&tailnet, target, traffic).await?;
            let via = crate::traffic::bound_link_label(&endpoint);
            Ok(PeerConn {
                endpoint,
                conn,
                ticket: Some(ticket),
                via,
            })
        },
        || async {
            let conn = open_tailscale(&tailnet, target).await?;
            Ok(PeerConn {
                endpoint: tailnet.clone(),
                conn,
                ticket: None,
                via: "Tailscale",
            })
        },
    )
    .await
}

/// Dials `target` at its Tailscale address.
async fn open_tailscale(endpoint: &quinn::Endpoint, target: &Located) -> Result<quinn::Connection> {
    let opened = client::open(endpoint, target.tailnet()?).await;
    let offline = target.node.as_ref().filter(|n| !n.online);
    explain_offline(opened, offline.map(|n| n.short_name()))
}

/// Replaces why a dial failed when Tailscale already lists the device as
/// `offline`: it is likely off or asleep, not missing `cl host`.
fn explain_offline<T>(opened: Result<T>, offline: Option<&str>) -> Result<T> {
    match (opened, offline) {
        (Err(e), Some(name)) => {
            log::debug!("{e:#}");
            Err(anyhow::anyhow!(
                "no answer from {name}, and Tailscale reports {name} as offline; check that \
                 it is on, awake and connected, and that this computer is online"
            ))
        }
        (opened, _) => opened,
    }
}

/// Opens one or more complementary connections to `device` for unlimited bulk
/// transfers (both wired Ethernet and Wi-Fi when both reach the host), falling
/// back to a single LAN or Tailscale connection.
pub(crate) async fn open_routes_multi(
    device: &str,
    port: u16,
    route: Route,
    traffic: Traffic,
) -> Result<Vec<PeerConn>> {
    let target = client::locate(device, port).await?;
    let tailnet = net::client_for(traffic)?;
    let has_tailnet = target.tailnet.is_some();
    select_route_with(
        route,
        has_tailnet,
        || async {
            let paths: Vec<OpenedLan> = client::open_lan_multi(&tailnet, &target, traffic).await?;
            let locals: Vec<std::net::Ipv4Addr> = paths.iter().map(|p| p.local_ip).collect();
            let via = crate::traffic::lan_route_label(&locals);
            Ok(paths
                .into_iter()
                .map(|p| PeerConn {
                    endpoint: p.endpoint,
                    conn: p.conn,
                    ticket: Some(p.ticket),
                    via,
                })
                .collect())
        },
        || async {
            let conn = open_tailscale(&tailnet, &target).await?;
            Ok(vec![PeerConn {
                endpoint: tailnet.clone(),
                conn,
                ticket: None,
                via: "Tailscale",
            }])
        },
    )
    .await
}

/// Opens a bidirectional control stream on `conn` and sends a plain `Hello`.
pub(crate) async fn open_control_stream(
    conn: &quinn::Connection,
    request: Request,
) -> Result<(quinn::SendStream, quinn::RecvStream)> {
    let (mut send, recv) = conn.open_bi().await?;
    proto::write_msg(
        &mut send,
        &Hello {
            version: proto::VERSION,
            request,
        },
    )
    .await?;
    Ok((send, recv))
}

/// Performs a one-shot Tailscale `Hello` -> `Reply` RPC with a timeout and
/// closes the connection before returning.
pub(crate) async fn call_tailscale(
    addr: SocketAddr,
    request: Request,
    timeout: Duration,
    close_reason: &[u8],
) -> Result<Option<Reply>> {
    let reply = call_tailscale_with::<()>(addr, request, timeout, close_reason).await?;
    Ok(reply.map(|(reply, ())| reply))
}

/// Like [`call_tailscale`], with the extension after the reply.
pub(crate) async fn call_tailscale_with<E: DeserializeOwned + Default>(
    addr: SocketAddr,
    request: Request,
    timeout: Duration,
    close_reason: &[u8],
) -> Result<Option<(Reply, E)>> {
    let endpoint = net::client()?;
    let conn = client::open(&endpoint, addr).await?;
    let (_send, mut recv) = open_control_stream(&conn, request).await?;
    let reply = tokio::time::timeout(timeout, proto::read_msg_with::<Reply, E>(&mut recv)).await;
    conn.close(0u32.into(), close_reason);
    match reply {
        Ok(result) => result,
        Err(_) => Ok(None),
    }
}

/// Internal seam for route selection and fallback policy, testable in-process
/// without live Tailscale discovery, local NIC enumeration, or QUIC sockets.
async fn select_route_with<T, LanFn, LanFut, TailFn, TailFut>(
    route: Route,
    has_tailnet: bool,
    dial_lan: LanFn,
    dial_tailnet: TailFn,
) -> Result<T>
where
    LanFn: FnOnce() -> LanFut,
    LanFut: Future<Output = Result<T>>,
    TailFn: FnOnce() -> TailFut,
    TailFut: Future<Output = Result<T>>,
{
    match route {
        Route::Tailscale => dial_tailnet().await,
        Route::Lan => dial_lan().await,
        Route::Auto => match dial_lan().await {
            Ok(connected) => Ok(connected),
            Err(e) if !has_tailnet => Err(e),
            Err(e) => {
                log::info!("LAN unavailable, using Tailscale: {e:#}");
                crate::events::emit(&crate::events::ChildEvent::SessionLanUnavailable);
                dial_tailnet().await
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::bail;

    use super::*;

    #[test]
    fn failure_to_reach_an_offline_device_says_it_is_offline() {
        let timeout = || Err::<(), _>(anyhow::anyhow!("is `cl host` running there?"));

        let message = explain_offline(timeout(), Some("rbn"))
            .unwrap_err()
            .to_string();
        assert!(message.contains("rbn as offline"), "{message}");
        assert!(!message.contains("cl host"), "{message}");

        let message = explain_offline(timeout(), None).unwrap_err().to_string();
        assert!(message.contains("cl host"), "{message}");

        // Tailscale's flag can lag behind, so an answer still counts.
        assert!(explain_offline(Ok(()), Some("rbn")).is_ok());
    }

    #[tokio::test]
    async fn tailscale_route_skips_lan_dialing() {
        let lan_calls = AtomicUsize::new(0);
        let got = select_route_with(
            Route::Tailscale,
            true,
            || async {
                lan_calls.fetch_add(1, Ordering::Relaxed);
                Ok("lan")
            },
            || async { Ok("tailscale") },
        )
        .await
        .unwrap();
        assert_eq!(got, "tailscale");
        assert_eq!(lan_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn lan_route_fails_without_falling_back_to_tailscale() {
        let tail_calls = AtomicUsize::new(0);
        let err = select_route_with::<&str, _, _, _, _>(
            Route::Lan,
            true,
            || async { bail!("no shared subnet") },
            || async {
                tail_calls.fetch_add(1, Ordering::Relaxed);
                Ok("tailscale")
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no shared subnet"));
        assert_eq!(tail_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn auto_route_prefers_lan_and_falls_back_to_tailscale_when_available() {
        let tail_calls = AtomicUsize::new(0);
        let got = select_route_with(
            Route::Auto,
            true,
            || async { Ok("Ethernet") },
            || async {
                tail_calls.fetch_add(1, Ordering::Relaxed);
                Ok("Tailscale")
            },
        )
        .await
        .unwrap();
        assert_eq!(got, "Ethernet");
        assert_eq!(tail_calls.load(Ordering::Relaxed), 0);

        let fallback = select_route_with(
            Route::Auto,
            true,
            || async { bail!("lan timeout") },
            || async { Ok("Tailscale") },
        )
        .await
        .unwrap();
        assert_eq!(fallback, "Tailscale");
    }

    #[tokio::test]
    async fn auto_route_preserves_lan_error_for_offline_saved_lan_peer() {
        let tail_calls = AtomicUsize::new(0);
        let err = select_route_with::<&str, _, _, _, _>(
            Route::Auto,
            false,
            || async { bail!("saved LAN host unreachable") },
            || async {
                tail_calls.fetch_add(1, Ordering::Relaxed);
                Ok("Tailscale")
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("saved LAN host unreachable"));
        assert_eq!(tail_calls.load(Ordering::Relaxed), 0);
    }
}
