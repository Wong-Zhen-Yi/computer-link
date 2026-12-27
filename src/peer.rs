//! Peer connection transport: route selection (`auto`, `lan`, `tailscale`),
//! LAN pairing/saved-key fallback, multipath lane opening, link labeling, and
//! one-shot `Hello`/`Reply` RPC.
//!
//! Centralizes the route-fallback state machine previously duplicated across
//! desktop sessions, file transfers, folder sync, screen previews, host load
//! watchers, power controls, and remote hosting controls.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::client::{self, Located, NoAnswer, OpenedLan};
use crate::lan::Route;
use crate::net::{self, Traffic};
use crate::proto::{self, Hello, LanTicket, Reply, Request};

/// Minimum interval between opportunistic background `LanPair` refreshes for
/// the same host inside one process, so periodic preview/load reconnects do
/// not repeatedly rewrite `lan-host.json`.
const AUTO_PAIR_COOLDOWN: Duration = Duration::from_secs(300);

fn should_auto_pair(key: &str) -> bool {
    static LAST_PAIRED: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let map = LAST_PAIRED.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap();
    let now = Instant::now();
    if guard
        .get(key)
        .is_some_and(|at| now.duration_since(*at) < AUTO_PAIR_COOLDOWN)
    {
        return false;
    }
    guard.insert(key.to_owned(), now);
    true
}

/// Opportunistically saves/refreshes a host's LAN pairing in the background
/// once a Tailscale connection succeeds, so the computers can later connect
/// locally on the same Wi-Fi without Tailscale.
fn spawn_auto_pair(endpoint: quinn::Endpoint, target: &Located) {
    let Some(addr) = target.tailnet else {
        return;
    };
    let key = target
        .node
        .as_ref()
        .map(|n| n.short_name().to_ascii_lowercase())
        .unwrap_or_else(|| addr.to_string());
    if !should_auto_pair(&key) {
        return;
    }
    let node = target.node.clone();
    tokio::spawn(async move {
        if let Err(e) = client::pair_and_save_lan(&endpoint, addr, node.as_ref(), true).await {
            log::debug!("background LAN pairing with {addr} skipped: {e:#}");
        }
    });
}

fn tailnet_reachable(target: &Located) -> bool {
    target.tailnet.is_some() && target.node.as_ref().is_none_or(|n| n.online)
}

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
    let tailnet = &net::client_for(traffic)?;
    let has_tailnet = target.tailnet.is_some();
    let tailnet_up = tailnet_reachable(target);
    let has_saved_lan = target.saved.is_some();
    let opened = select_route_with(
        route,
        has_tailnet,
        tailnet_up,
        has_saved_lan,
        || async {
            let (endpoint, conn, ticket) =
                client::open_lan(tailnet, target, traffic, route != Route::LocalWifi).await?;
            let via = crate::traffic::bound_link_label(&endpoint);
            Ok(PeerConn {
                endpoint,
                conn,
                ticket: Some(ticket),
                via,
            })
        },
        |silent| async move {
            let conn = open_tailscale(tailnet, target, silent).await?;
            Ok(PeerConn {
                endpoint: tailnet.clone(),
                conn,
                ticket: None,
                via: "Tailscale",
            })
        },
    )
    .await?;
    if opened.ticket.is_none() {
        spawn_auto_pair(tailnet.clone(), target);
    }
    Ok(opened)
}

/// Dials `target` at its Tailscale address, unless pairing just found it
/// `silent`. Dialing it again would only double the wait for the same error.
async fn open_tailscale(
    endpoint: &quinn::Endpoint,
    target: &Located,
    silent: Option<NoAnswer>,
) -> Result<quinn::Connection> {
    let opened = match silent {
        Some(silent) => Err(silent.into()),
        None => client::open(endpoint, target.tailnet()?).await,
    };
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
    let target = &client::locate(device, port).await?;
    let tailnet = &net::client_for(traffic)?;
    let has_tailnet = target.tailnet.is_some();
    let tailnet_up = tailnet_reachable(target);
    let has_saved_lan = target.saved.is_some();
    let opened = select_route_with(
        route,
        has_tailnet,
        tailnet_up,
        has_saved_lan,
        || async {
            let paths: Vec<OpenedLan> =
                client::open_lan_multi(tailnet, target, traffic, route != Route::LocalWifi).await?;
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
        |silent| async move {
            let conn = open_tailscale(tailnet, target, silent).await?;
            Ok(vec![PeerConn {
                endpoint: tailnet.clone(),
                conn,
                ticket: None,
                via: "Tailscale",
            }])
        },
    )
    .await?;
    if opened.first().is_some_and(|p| p.ticket.is_none()) {
        spawn_auto_pair(tailnet.clone(), target);
    }
    Ok(opened)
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
    let endpoint = net::client()?;
    let conn = client::open(&endpoint, addr).await?;
    let (_send, mut recv) = open_control_stream(&conn, request).await?;
    let reply = tokio::time::timeout(timeout, proto::read_msg::<Reply>(&mut recv)).await;
    conn.close(0u32.into(), close_reason);
    match reply {
        Ok(result) => result,
        Err(_) => Ok(None),
    }
}

/// Like [`call_tailscale`], also decoding one optional trailing extension.
/// Older hosts omit the extension, which decodes as `E::default()`.
pub(crate) async fn call_tailscale_with<E: serde::de::DeserializeOwned + Default>(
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
///
/// `dial_tailnet` is told when LAN pairing already got no answer from the
/// host's Tailscale address.
async fn select_route_with<T, LanFn, LanFut, TailFn, TailFut>(
    route: Route,
    has_tailnet: bool,
    tailnet_reachable: bool,
    has_saved_lan: bool,
    dial_lan: LanFn,
    dial_tailnet: TailFn,
) -> Result<T>
where
    LanFn: FnOnce() -> LanFut,
    LanFut: Future<Output = Result<T>>,
    TailFn: FnOnce(Option<NoAnswer>) -> TailFut,
    TailFut: Future<Output = Result<T>>,
{
    match route {
        Route::Tailscale if !tailnet_reachable && has_saved_lan => match dial_lan().await {
            Ok(connected) => Ok(connected),
            Err(e) if has_tailnet => dial_tailnet(e.downcast_ref().copied()).await,
            Err(e) => Err(e),
        },
        Route::Tailscale => dial_tailnet(None).await,
        Route::Lan | Route::LocalWifi => dial_lan().await,
        Route::Auto => match dial_lan().await {
            Ok(connected) => Ok(connected),
            Err(e) if !has_tailnet => Err(e),
            Err(e) => {
                log::info!("LAN unavailable, using Tailscale: {e:#}");
                crate::events::emit(&crate::events::ChildEvent::SessionLanUnavailable);
                dial_tailnet(e.downcast_ref().copied()).await
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::{Context, bail};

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
            true,
            true,
            || async {
                lan_calls.fetch_add(1, Ordering::Relaxed);
                Ok("lan")
            },
            |_| async { Ok("tailscale") },
        )
        .await
        .unwrap();
        assert_eq!(got, "tailscale");
        assert_eq!(lan_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn tailscale_route_uses_saved_lan_when_tailscale_is_unavailable() {
        let tail_calls = AtomicUsize::new(0);
        let got = select_route_with(
            Route::Tailscale,
            false,
            false,
            true,
            || async { Ok("Wi-Fi") },
            |_| async {
                tail_calls.fetch_add(1, Ordering::Relaxed);
                Ok("Tailscale")
            },
        )
        .await
        .unwrap();
        assert_eq!(got, "Wi-Fi");
        assert_eq!(tail_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn lan_and_local_wifi_routes_fail_without_falling_back_to_tailscale() {
        for route in [Route::Lan, Route::LocalWifi] {
            let tail_calls = AtomicUsize::new(0);
            let err = select_route_with::<&str, _, _, _, _>(
                route,
                true,
                true,
                true,
                || async { bail!("no shared subnet") },
                |_| async {
                    tail_calls.fetch_add(1, Ordering::Relaxed);
                    Ok("tailscale")
                },
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("no shared subnet"));
            assert_eq!(tail_calls.load(Ordering::Relaxed), 0);
        }
    }

    #[tokio::test]
    async fn auto_route_prefers_lan_and_falls_back_to_tailscale_when_available() {
        let tail_calls = AtomicUsize::new(0);
        let got = select_route_with(
            Route::Auto,
            true,
            true,
            true,
            || async { Ok("Ethernet") },
            |_| async {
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
            true,
            true,
            || async { bail!("lan timeout") },
            |_| async { Ok("Tailscale") },
        )
        .await
        .unwrap();
        assert_eq!(fallback, "Tailscale");
    }

    #[tokio::test]
    async fn fallback_knows_when_pairing_already_found_tailscale_silent() {
        let addr: SocketAddr = "100.64.0.10:47820".parse().unwrap();
        for (route, up) in [(Route::Auto, true), (Route::Tailscale, false)] {
            for silent in [true, false] {
                let told = select_route_with(
                    route,
                    true,
                    up,
                    true,
                    || async {
                        // Only silence at the Tailscale address counts.
                        let e = if silent {
                            NoAnswer(addr).into()
                        } else {
                            anyhow::anyhow!("no answer from 192.168.1.6:47820")
                        };
                        Err(e).context("LAN pairing over Tailscale failed")
                    },
                    |silent| async move { Ok(silent.map(|NoAnswer(addr)| addr)) },
                )
                .await
                .unwrap();
                assert_eq!(told, silent.then_some(addr));
            }
        }
    }

    #[tokio::test]
    async fn auto_route_preserves_lan_error_for_offline_saved_lan_peer() {
        let tail_calls = AtomicUsize::new(0);
        let err = select_route_with::<&str, _, _, _, _>(
            Route::Auto,
            false,
            false,
            true,
            || async { bail!("saved LAN host unreachable") },
            |_| async {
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
