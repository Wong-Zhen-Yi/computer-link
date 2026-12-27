//! Background update propagation across online Tailscale hosting peers.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::task::JoinSet;

use crate::{net, tailnet, update};

use super::Shared;

const UPDATE_LOOK_EVERY: Duration = Duration::from_secs(30);
const UPDATE_FETCH_EVERY: Duration = Duration::from_secs(10 * 60);
const PEER_SCAN_EVERY: Duration = Duration::from_secs(60);
/// Once every online host is already accounted for on the current upstream
/// commit, re-check less often just to catch machines that boot later.
const PEER_RESCAN_DONE_EVERY: Duration = Duration::from_secs(5 * 60);
const PEER_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const PEER_PROBE_RETRY_AFTER: Duration = Duration::from_secs(5 * 60);
const POSTPONE_RETRY_AFTER: Duration = Duration::from_secs(2 * 60);

enum PeerUpdateResult {
    ProbeFailed { peer_id: String },
    Done { peer_id: String, upstream: String },
}

/// Watches for new commits on the configured upstream branch and requests
/// updates on other online Tailscale hosting devices that run a different
/// commit. Also builds and installs an update for this host. The listener waits for its connections to finish before restarting.
pub(super) async fn propagate_updates(shared: Arc<Shared>) {
    if let Some(why) = update::unavailable() {
        log::debug!("background update propagation unavailable: {why}");
        return;
    }
    tokio::time::sleep(UPDATE_LOOK_EVERY).await;
    let mut tracker = update::PeerUpdateTracker::new();
    let mut remote_stamp = update::remote_stamp();
    let mut last_fetch: Option<Instant> = None;
    let mut last_peer_scan: Option<Instant> = None;
    let mut all_peers_done = false;
    let mut peer_tasks: JoinSet<PeerUpdateResult> = JoinSet::new();
    let mut self_update: Option<tokio::task::JoinHandle<Option<String>>> = None;
    let mut postponed_until: Option<Instant> = None;
    let mut last_postponed_reason: Option<String> = None;

    loop {
        tokio::select! {
            Some(result) = peer_tasks.join_next(), if !peer_tasks.is_empty() => {
                match result {
                    Ok(PeerUpdateResult::ProbeFailed { peer_id }) => {
                        tracker.finish_probe_failed(&peer_id, Instant::now());
                        all_peers_done = false;
                    }
                    Ok(PeerUpdateResult::Done { peer_id, upstream }) => {
                        tracker.finish_done(&peer_id, &upstream);
                    }
                    Err(e) => {
                        log::debug!("peer update task ended unexpectedly: {e}");
                        all_peers_done = false;
                    }
                }
                continue;
            }
            _ = tokio::time::sleep(UPDATE_LOOK_EVERY) => {}
        }

        if self_update.as_ref().is_some_and(|job| job.is_finished())
            && let Some(job) = self_update.take()
        {
            match job.await {
                Ok(Some(reason)) => {
                    postponed_until = Some(Instant::now() + POSTPONE_RETRY_AFTER);
                    if last_postponed_reason.as_deref() != Some(reason.as_str()) {
                        log::info!("postponing automatic host update: {reason}");
                        last_postponed_reason = Some(reason);
                    }
                }
                Ok(None) | Err(_) => {
                    postponed_until = None;
                    last_postponed_reason = None;
                }
            }
        }

        if !crate::settings::Settings::read_cached().is_ok_and(|settings| settings.auto_update) {
            continue;
        }

        let next_stamp = update::remote_stamp();
        let moved = remote_stamp.is_some() && next_stamp != remote_stamp;
        remote_stamp = next_stamp;

        let fetch_due = moved || last_fetch.is_none_or(|at| at.elapsed() >= UPDATE_FETCH_EVERY);
        if fetch_due {
            last_fetch = Some(Instant::now());
            let fetched = tokio::task::spawn_blocking(update::fetch_upstream_commit).await;
            remote_stamp = update::remote_stamp();
            match fetched {
                Ok(Ok(upstream)) => {
                    if tracker.set_upstream(upstream.clone()) {
                        log::info!(
                            "upstream commit is {}, checking other devices for updates",
                            update::short(&upstream)
                        );
                        last_peer_scan = None;
                        all_peers_done = false;
                    }
                }
                Ok(Err(e)) => {
                    log::debug!("could not check upstream for peer updates: {e:#}");
                }
                Err(e) => {
                    log::debug!("upstream check task failed: {e}");
                }
            }
        }

        let upstream = tracker.upstream().map(str::to_owned);
        // Neither this computer nor the others build a commit that is likely
        // to be replaced within minutes.
        let unsettled = match upstream.clone() {
            Some(commit) => tokio::task::spawn_blocking(move || update::unsettled_commit(&commit))
                .await
                .ok()
                .flatten(),
            None => None,
        };
        if let Some(reason) = unsettled {
            if last_postponed_reason.as_deref() != Some(reason.as_str()) {
                log::info!("postponing automatic updates: {reason}");
                if let Some(commit) = &upstream {
                    update::record_postponed(commit, &reason);
                }
                last_postponed_reason = Some(reason);
            }
            continue;
        }

        if let Some(upstream) = upstream {
            let scan_every = if all_peers_done && peer_tasks.is_empty() {
                PEER_RESCAN_DONE_EVERY
            } else {
                PEER_SCAN_EVERY
            };
            if !*shared.in_session.borrow()
                && last_peer_scan.is_none_or(|at| at.elapsed() >= scan_every)
            {
                last_peer_scan = Some(Instant::now());
                if let Ok(status) = tailnet::status_cached(Duration::from_secs(45)).await {
                    let now = Instant::now();
                    let mut spawned_any = false;
                    for node in status.hosts() {
                        if !node.online {
                            continue;
                        }
                        let Some(ip) = node.ipv4() else {
                            continue;
                        };
                        let peer_id = node.id.clone();
                        if !tracker.should_probe(&peer_id, now, PEER_PROBE_RETRY_AFTER) {
                            continue;
                        }
                        spawned_any = true;
                        tracker.mark_in_flight(peer_id.clone());
                        let name = node.short_name().to_string();
                        let addr = SocketAddr::new(ip, shared.port);
                        let upstream = upstream.clone();
                        peer_tasks.spawn(async move {
                            probe_and_update_peer(peer_id, name, addr, upstream).await
                        });
                    }
                    all_peers_done = !spawned_any && peer_tasks.is_empty();
                }
            }

            let holding_new_jobs = tokio::task::spawn_blocking(|| {
                crate::pool::guard::local_snapshot().holding_new_jobs
            })
            .await
            .unwrap_or(false);
            if self_update.is_none()
                && postponed_until.is_none_or(|until| Instant::now() >= until)
                && !*shared.in_session.borrow()
                && !update::streaming()
                && crate::budget::Machine::here().updates_wait().is_none()
                && !holding_new_jobs
                && update::differs(Some(&upstream))
                && !update::failed_before(&upstream)
                && let Some(program) = shared.program.clone()
                && !program.replaced()
            {
                self_update = Some(tokio::spawn(async move {
                    match tokio::task::spawn_blocking(move || {
                        update::install_for_host_auto(&program)
                    })
                    .await
                    {
                        Ok(Ok(update::AutoUpdateOutcome::Installed(commit))) => {
                            log::info!(
                                "installed {} in the background; the host will restart",
                                update::short(&commit)
                            );
                            None
                        }
                        Ok(Ok(update::AutoUpdateOutcome::Postponed(reason))) => Some(reason),
                        Ok(Ok(update::AutoUpdateOutcome::UpToDate)) => None,
                        Ok(Err(e)) => {
                            log::warn!("automatic host update failed: {e:#}");
                            None
                        }
                        Err(e) => {
                            log::debug!("automatic host update task failed: {e}");
                            None
                        }
                    }
                }));
            }
        }
    }
}

async fn probe_and_update_peer(
    peer_id: String,
    name: String,
    addr: SocketAddr,
    upstream: String,
) -> PeerUpdateResult {
    let endpoint = match net::client() {
        Ok(endpoint) => endpoint,
        Err(e) => {
            log::debug!("could not create client for peer update probe to {name}: {e:#}");
            return PeerUpdateResult::ProbeFailed { peer_id };
        }
    };
    let probed = tokio::time::timeout(
        PEER_PROBE_TIMEOUT,
        crate::client::probe(&endpoint, addr, None),
    )
    .await;
    endpoint.close(0u32.into(), b"probe done");
    let probed = match probed {
        Ok(Ok(probed)) => probed,
        Ok(Err(e)) => {
            log::debug!("peer update probe to {name} failed: {e:#}");
            return PeerUpdateResult::ProbeFailed { peer_id };
        }
        Err(_) => {
            log::debug!("peer update probe to {name} timed out");
            return PeerUpdateResult::ProbeFailed { peer_id };
        }
    };
    if probed.info.busy {
        // Revisit after the normal backoff instead of marking this revision done.
        return PeerUpdateResult::ProbeFailed { peer_id };
    }
    if !update::peer_needs_update(&upstream, probed.commit.as_deref(), probed.can_update) {
        return PeerUpdateResult::Done { peer_id, upstream };
    }
    log::info!(
        "requesting Computer Link update on {name} (runs {}, upstream {})",
        probed.commit.as_deref().map_or("unknown", update::short),
        update::short(&upstream),
    );
    let outcome = match crate::client::request_update(addr).await {
        Ok(outcome) => {
            match &outcome {
                crate::client::UpdateOutcome::Installed(commit) => {
                    log::info!(
                        "updated Computer Link on {name} to {}",
                        update::short(commit)
                    );
                }
                crate::client::UpdateOutcome::Current => {
                    log::debug!("{name} is already up to date");
                }
                crate::client::UpdateOutcome::RestartPending => {
                    log::info!("{name} already installed an update and is waiting to restart");
                }
            }
            Ok(outcome)
        }
        Err(e) => {
            // Transient lock contention and reachability errors must retry; marking
            // Done here left peers stuck on an old commit until upstream moved again.
            let msg = format!("{e:#}");
            if msg.starts_with("update postponed:") {
                if record_peer_postponed(&peer_id, &msg) {
                    log::info!("automatic update on {name} postponed: {msg}");
                } else {
                    log::debug!("automatic update on {name} still postponed: {msg}");
                }
            } else {
                clear_peer_postponed(&peer_id);
                log::warn!("automatic update on {name} failed: {msg}");
            }
            Err(())
        }
    };
    if outcome.is_ok() {
        clear_peer_postponed(&peer_id);
    }
    result_after_update(peer_id, upstream, outcome)
}

fn peer_postponed_reasons() -> &'static Mutex<HashMap<String, String>> {
    static REASONS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    REASONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns `true` when `reason` is new for `peer_id` so repeated lock
/// postponements don't spam `host.log` every retry cycle.
fn record_peer_postponed(peer_id: &str, reason: &str) -> bool {
    let mut map = peer_postponed_reasons().lock().unwrap();
    if map.get(peer_id).map(String::as_str) == Some(reason) {
        return false;
    }
    map.insert(peer_id.to_owned(), reason.to_owned());
    true
}

fn clear_peer_postponed(peer_id: &str) {
    peer_postponed_reasons().lock().unwrap().remove(peer_id);
}

/// Maps a remote update outcome to tracker bookkeeping. Kept separate so tests
/// cover the Done-vs-retry choice without opening a network connection.
fn result_after_update(
    peer_id: String,
    upstream: String,
    outcome: Result<crate::client::UpdateOutcome, ()>,
) -> PeerUpdateResult {
    match outcome {
        Ok(_) => PeerUpdateResult::Done { peer_id, upstream },
        Err(()) => PeerUpdateResult::ProbeFailed { peer_id },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::UpdateOutcome;

    #[test]
    fn update_errors_retry_instead_of_marking_peer_done() {
        let failed = result_after_update("peer-1".into(), "commit-b".into(), Err(()));
        assert!(matches!(
            failed,
            PeerUpdateResult::ProbeFailed { peer_id } if peer_id == "peer-1"
        ));

        let installed = result_after_update(
            "peer-1".into(),
            "commit-b".into(),
            Ok(UpdateOutcome::Installed("commit-b".into())),
        );
        assert!(matches!(
            installed,
            PeerUpdateResult::Done { peer_id, upstream }
                if peer_id == "peer-1" && upstream == "commit-b"
        ));
    }
}
