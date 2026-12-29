//! Cross-peer clipboard reception and background broadcast over Tailscale and LAN.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use tokio::task::JoinSet;

use crate::proto::{self, Reply, Request};
use crate::{clipboard, lan, net, tailnet};

use super::{Shared, reply};

const CLIPBOARD_PUSH_TIMEOUT: Duration = Duration::from_secs(3);
const SETTINGS_CHECK_EVERY: Duration = Duration::from_secs(15);

fn clipboard_sync_enabled() -> bool {
    crate::settings::Settings::read_cached()
        .map(|s| s.clipboard_sync)
        .unwrap_or(true)
}

pub(super) async fn accept_clipboard(
    send: &mut quinn::SendStream,
    device: &str,
    text: String,
) -> Result<()> {
    if text.len() > clipboard::MAX_TEXT {
        return reply(send, Reply::Refused("clipboard text is too large".into())).await;
    }
    if !clipboard_sync_enabled() {
        return reply(
            send,
            Reply::Refused("clipboard sync is turned off on this device".into()),
        )
        .await;
    }
    let response =
        match tokio::task::spawn_blocking(move || clipboard::apply_external(&text)).await? {
            Ok(true) => {
                log::debug!("synced clipboard from {device}");
                Reply::Clipboard
            }
            Ok(false) => Reply::Refused("could not write to the local clipboard".into()),
            Err(e) => Reply::Refused(format!("{e:#}")),
        };
    reply(send, response).await
}

/// Watches local clipboard copies and pushes each one to this user's other
/// online hosting devices in the background, even when the launcher is closed.
/// Only keeps the OS clipboard watcher running while `clipboard_sync` is on.
pub(super) async fn sync_clipboard(shared: Arc<Shared>) {
    let mut check = tokio::time::interval(SETTINGS_CHECK_EVERY);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut watcher: Option<clipboard::Watcher> = None;

    loop {
        if !clipboard_sync_enabled() {
            watcher = None;
            check.tick().await;
            continue;
        }
        if watcher.is_none() {
            match clipboard::Watcher::start() {
                Ok(started) => watcher = Some(started),
                Err(e) => {
                    log::debug!("could not start background clipboard watcher: {e}");
                    check.tick().await;
                    continue;
                }
            }
        }
        let Some(active) = watcher.as_mut() else {
            continue;
        };
        tokio::select! {
            next = active.next() => {
                let Some(text) = next else {
                    watcher = None;
                    check.tick().await;
                    continue;
                };
                if clipboard_sync_enabled() {
                    broadcast_clipboard(shared.port, text).await;
                } else {
                    watcher = None;
                }
            }
            _ = check.tick() => {
                if !clipboard_sync_enabled() {
                    watcher = None;
                }
            }
        }
    }
}

async fn broadcast_clipboard(port: u16, text: String) {
    let mut tailnet_targets: Vec<(String, SocketAddr)> = Vec::new();
    let mut pushed_names: HashSet<String> = HashSet::new();
    if let Ok(status) = tailnet::status().await {
        for node in status.hosts() {
            if node.online
                && let Some(ip) = node.ipv4()
            {
                let name = node.short_name().to_string();
                pushed_names.insert(name.to_ascii_lowercase());
                tailnet_targets.push((name, SocketAddr::new(ip, port)));
            }
        }
    }

    let lan_targets: Vec<lan::saved::SavedHost> = lan::saved::saved_hosts()
        .into_iter()
        .filter(|host| !pushed_names.contains(&host.name.to_ascii_lowercase()))
        .collect();

    if tailnet_targets.is_empty() && lan_targets.is_empty() {
        return;
    }

    let mut tasks = JoinSet::new();
    if !tailnet_targets.is_empty()
        && let Ok(endpoint) = net::client_for(net::Traffic::Desktop)
    {
        for (name, addr) in tailnet_targets {
            let endpoint = endpoint.clone();
            let text = text.clone();
            tasks.spawn(async move {
                if let Err(e) = push_clipboard_tailscale(&endpoint, addr, text).await {
                    log::debug!("background clipboard push to {name} failed: {e:#}");
                }
            });
        }
    }

    if !lan_targets.is_empty() {
        let local = lan::addresses();
        for host in lan_targets {
            let pairs: Vec<(Ipv4Addr, Ipv4Addr)> = lan::routes_ranked(
                &local,
                &host.addresses,
                &host.wired_addresses,
                &host.wifi_addresses,
            )
            .into_iter()
            .map(|r| (r.local, r.remote))
            .collect();
            if pairs.is_empty() {
                continue;
            }
            let text = text.clone();
            tasks.spawn(async move {
                let name = host.name.clone();
                if let Err(e) = push_clipboard_lan(&host, &pairs, port, text).await {
                    log::debug!("background LAN clipboard push to {name} failed: {e:#}");
                }
            });
        }
    }

    while tasks.join_next().await.is_some() {}
}

async fn push_clipboard_tailscale(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    text: String,
) -> Result<()> {
    let conn = tokio::time::timeout(
        CLIPBOARD_PUSH_TIMEOUT,
        endpoint.connect(addr, net::CERT_NAME)?,
    )
    .await
    .map_err(|_| anyhow!("timed out connecting to {addr}"))??;
    let result = tokio::time::timeout(
        CLIPBOARD_PUSH_TIMEOUT,
        send_clipboard_request(&conn, Request::Clipboard { text }),
    )
    .await
    .map_err(|_| anyhow!("timed out pushing clipboard to {addr}"))?;
    conn.close(0u32.into(), b"done");
    result
}

async fn push_clipboard_lan(
    host: &lan::saved::SavedHost,
    pairs: &[(Ipv4Addr, Ipv4Addr)],
    port: u16,
    text: String,
) -> Result<()> {
    let mut last_err = anyhow!("no reachable LAN route");
    for &(mine, theirs) in pairs {
        let endpoint = match net::lan_client(
            SocketAddr::from((mine, 0)),
            host.certificate.clone(),
            net::Traffic::Desktop,
        ) {
            Ok(ep) => ep,
            Err(e) => {
                last_err = e;
                continue;
            }
        };
        let remote = SocketAddr::from((theirs, port));
        let connecting = match endpoint.connect(remote, net::CERT_NAME) {
            Ok(c) => c,
            Err(e) => {
                last_err = e.into();
                continue;
            }
        };
        match tokio::time::timeout(CLIPBOARD_PUSH_TIMEOUT, connecting).await {
            Ok(Ok(conn)) => {
                let result = tokio::time::timeout(
                    CLIPBOARD_PUSH_TIMEOUT,
                    send_clipboard_request(
                        &conn,
                        Request::LanClipboard {
                            ticket: host.key,
                            text: text.clone(),
                        },
                    ),
                )
                .await
                .map_err(|_| anyhow!("timed out pushing clipboard to {remote}"))?;
                conn.close(0u32.into(), b"done");
                return result;
            }
            Ok(Err(e)) => last_err = e.into(),
            Err(_) => last_err = anyhow!("timed out connecting to {remote}"),
        }
    }
    Err(last_err)
}

/// Pushes plain text to one hosting device over the chosen route (auto/LAN/Tailscale).
pub(crate) async fn send_to_device(
    device: &str,
    port: u16,
    route: lan::Route,
    text: String,
) -> Result<()> {
    anyhow::ensure!(
        text.len() <= clipboard::MAX_TEXT,
        "clipboard text is too large (max {} bytes)",
        clipboard::MAX_TEXT
    );
    let opened = crate::peer::open_route(device, port, route, net::Traffic::Desktop).await?;
    let request = match opened.ticket {
        Some(ticket) => Request::LanClipboard { ticket, text },
        None => Request::Clipboard { text },
    };
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        send_clipboard_request(&opened.conn, request),
    )
    .await
    .map_err(|_| anyhow!("timed out pushing clipboard to {device}"))?;
    opened.close_gracefully(b"clipboard sent").await;
    result
}

async fn send_clipboard_request(conn: &quinn::Connection, request: Request) -> Result<()> {
    let (mut send, mut recv) = conn.open_bi().await?;
    proto::write_msg(
        &mut send,
        &proto::Hello {
            version: proto::VERSION,
            request,
        },
    )
    .await?;
    let _ = send.finish();
    match proto::read_msg::<Reply>(&mut recv).await? {
        Some(Reply::Clipboard) => Ok(()),
        Some(Reply::Refused(why)) => bail!("{why}"),
        other => bail!("unexpected clipboard reply: {other:?}"),
    }
}
