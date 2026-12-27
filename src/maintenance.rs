//! On-demand checks. No work is scheduled on the media or input threads.
use crate::{
    client, media, net, peer,
    proto::{Reply, Request},
    tailnet, update,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

pub fn startup_check() -> Result<()> {
    let commit = update::commit().context("Missing build revision")?;
    media::init()?;
    crate::settings::Settings::read()?;
    let runtime = crate::host_runtime()?;
    let _guard = runtime.enter();
    let _ = net::client()?;
    println!("{commit}");
    Ok(())
}

fn address(status: &tailnet::Status, name: &str, port: u16) -> Result<SocketAddr> {
    let node = status.find(name).context("Unknown Tailscale computer")?;
    ensure!(
        status.owns(node) && !node.is_self && node.can_host(),
        "Choose another computer on your own account"
    );
    Ok(SocketAddr::new(
        node.ipv4().context("Missing Tailscale address")?,
        port,
    ))
}

fn revision(value: Option<&str>) -> &str {
    value
        .filter(|v| v.bytes().all(|b| b.is_ascii_hexdigit()) && !v.is_empty())
        .map_or("unknown", update::short)
}

fn report(name: &str, state: update::Health, postponed: update::HealthPostponed) {
    println!(
        "{name}   running {}   installed {}   auto {}",
        revision(state.running.as_deref()),
        revision(state.installed.as_deref()),
        if state.automatic { "on" } else { "off" }
    );
    if let Some(commit) = postponed.commit {
        println!(
            "  Postponed {}   {}",
            revision(Some(&commit)),
            postponed
                .reason
                .unwrap_or_else(|| "Waiting for host resources".into())
                .escape_debug()
        );
    }
    if let Some(failed) = state.failed {
        println!(
            "  Failed {}   {}",
            revision(Some(&failed)),
            state
                .reason
                .unwrap_or_else(|| "Check the host log".into())
                .escape_debug()
        );
    }
}

pub async fn health(retry: Option<String>, port: u16) -> Result<()> {
    if let Some(name) = retry {
        let addr = address(&tailnet::status().await?, &name, port)?;
        println!("{name}   {:?}", client::request_update(addr).await?);
        return Ok(());
    }
    let upstream = tokio::task::spawn_blocking(update::fetch_upstream_commit);
    let (local_health, local_postponed) = update::health_with_postponed(None)?;
    report("This program", local_health, local_postponed);
    let status = tailnet::status().await;
    let mut jobs = tokio::task::JoinSet::new();
    if let Ok(status) = &status {
        for node in status.hosts() {
            let name = node.short_name().to_owned();
            if !node.online {
                println!("{name}   offline");
                continue;
            }
            let Some(ip) = node.ipv4() else {
                println!("{name}   no Tailscale address");
                continue;
            };
            let addr = SocketAddr::new(ip, port);
            jobs.spawn(peer_health(name, addr));
        }
    }
    while let Some(done) = jobs.join_next().await {
        done??;
    }
    match upstream.await? {
        Ok(hash) => println!("GitHub main   {}", update::short(&hash)),
        Err(e) => println!("GitHub main unavailable   {e:#}"),
    }
    status?;
    Ok(())
}

async fn peer_health(name: String, addr: SocketAddr) -> Result<()> {
    let wait = Duration::from_secs(4);
    let reply = tokio::time::timeout(
        wait,
        peer::call_tailscale_with::<update::HealthPostponed>(
            addr,
            Request::UpdateHealth,
            wait,
            b"health",
        ),
    )
    .await;
    match reply {
        Ok(Ok(Some((Reply::UpdateHealth(state), postponed)))) => report(&name, state, postponed),
        _ => {
            let endpoint = net::client()?;
            match tokio::time::timeout(wait, client::probe(&endpoint, addr, None)).await {
                Ok(Ok(info)) => println!(
                    "{name}   running {}   installed unknown   detailed status unavailable",
                    revision(info.commit.as_deref())
                ),
                Ok(Err(e)) => println!("{name}   {e:#}"),
                _ => println!("{name}   host timed out"),
            }
        }
    }
    Ok(())
}

pub async fn diagnose(device: Option<String>, port: u16) -> Result<()> {
    let path = crate::settings::data_dir()?.join("performance.jsonl");
    match std::fs::read_to_string(path) {
        Ok(text) => summarize(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("No saved streaming samples yet.")
        }
        Err(e) => return Err(e.into()),
    }
    if let Some(name) = device {
        let addr = address(&tailnet::status().await?, &name, port)?;
        let endpoint = net::client()?;
        let start = Instant::now();
        let info =
            tokio::time::timeout(Duration::from_secs(8), client::probe(&endpoint, addr, None))
                .await
                .context("Tailscale host probe timed out")??;
        let elapsed = start.elapsed().as_millis();
        let path = tailnet::status()
            .await?
            .find(&name)
            .context("Device left the network")?
            .path();
        println!(
            "{name}   Tailscale {path}   host probe {elapsed} ms   {}   build {}",
            if info.info.busy {
                "in session"
            } else {
                "ready"
            },
            revision(info.commit.as_deref())
        );
        if matches!(path, tailnet::Path::Relay(_)) {
            println!("Relayed path. Try another network with UDP access and check again.");
        }
        if update::differs(info.commit.as_deref()) {
            println!("Build mismatch. Align both versions before travel.");
        }
    }
    Ok(())
}

fn summarize(text: &str) {
    let rows: Vec<Value> = text
        .lines()
        .rev()
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .filter(|v| v["received_fps"].is_number())
        .take(30)
        .collect();
    if rows.is_empty() {
        println!("No usable streaming samples.");
        return;
    }
    println!(
        "Last {} saved samples across sessions and routes",
        rows.len()
    );
    for (key, label, limit, hint) in [
        ("received_fps", "Frames/s", f64::INFINITY, ""),
        ("video_mbit_per_sec", "Video Mb/s", f64::INFINITY, ""),
        (
            "rtt_ms",
            "Network RTT ms",
            80.,
            "Check for relay or distant routing.",
        ),
        (
            "frame_jitter_p95_ms",
            "Jitter p95 ms",
            16.7,
            "Check Wi-Fi contention.",
        ),
        (
            "encode_p95_ms",
            "Encode p95 ms",
            16.7,
            "Check host GPU load and hardware encoding.",
        ),
        (
            "host_queue_p95_ms",
            "Host queue p95 ms",
            16.7,
            "Check upload saturation and other transfers.",
        ),
        (
            "decode_p95_ms",
            "Decode p95 ms",
            16.7,
            "Check viewer GPU load and hardware decoding.",
        ),
    ] {
        let mut values: Vec<_> = rows.iter().filter_map(|v| v[key].as_f64()).collect();
        if values.is_empty() {
            continue;
        }
        values.sort_by(f64::total_cmp);
        let median = values[values.len() / 2];
        let max = values.last().unwrap();
        println!(
            "{label:<21} median {median:6.1}   max {max:6.1}   {}",
            if *max > limit { hint } else { "" }
        );
    }
    let count = |key: &str| rows.iter().filter_map(|v| v[key].as_u64()).sum::<u64>();
    let lost = count("quic_lost_packets");
    let sent = count("quic_sent_packets");
    if sent > 0 {
        println!("Viewer QUIC packets   {lost} lost / {sent} sent");
    }
    if lost > 0 {
        println!("Packet loss observed. Test Ethernet and check for competing uploads.");
    }
    println!(
        "Decode drops   {}   reorder timeouts   {}",
        count("drops_decode"),
        count("drops_reorder_timeout")
    );
}

#[cfg(test)]
#[test]
fn unknown_versions_do_not_break_the_dashboard() {
    assert_eq!(revision(Some("0123456789")), "0123456");
    assert_eq!(revision(Some("λinvalid")), "unknown");
}
