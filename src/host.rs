//! The computer being controlled.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
use enigo::{Axis, Coordinate, Direction, Enigo, Keyboard, Mouse};
#[cfg(any(target_os = "linux", windows))]
use enigo::{Enigo, Keyboard};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::media::{self, Pipe};
use crate::profile::{PathHint, Profile};
use crate::proto::{self, ClientControl, HostInfo, Input, MouseButton, Reply, Request, VideoFrame};
use crate::{
    clipboard, cursor, framelink, gamepad, hosting, lan, net, pacer, power, preview, seat, stages,
    sync, tailnet, transfer, update,
};

pub struct Options {
    pub port: u16,
    pub encoder: Option<String>,
}

const START_BUDGET: Duration = Duration::from_secs(12);
/// How long a new viewer waits for the session it is taking over to end.
/// It comes out of `START_BUDGET`, since both run before the reply.
const TAKEOVER_WAIT: Duration = Duration::from_secs(4);
const REFRESH: Duration = Duration::from_secs(10);
/// How often the host drops saved LAN keys of devices that left the tailnet.
const REVOKE_EVERY: Duration = Duration::from_secs(60);
/// Connections from Tailscale addresses that may be mid-handshake at once.
const TAILNET_HANDSHAKES: usize = 8;
/// Connections from LAN addresses that may be mid-handshake at once.
const LAN_HANDSHAKES: usize = 4;
/// How long a Tailscale viewer has to finish the handshake and send `Hello`.
const TAILNET_HELLO_WAIT: Duration = Duration::from_secs(5);
/// The same for a LAN viewer, which carries no identity until its `Hello`.
const LAN_HELLO_WAIT: Duration = Duration::from_secs(3);

/// Where a connection comes from, which decides how it is admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// A Tailscale address: `tailscale whois` decides.
    Tailnet,
    /// A private or link-local IPv4 address: needs a ticket or saved key.
    Lan,
    /// Anything else, which is refused.
    Other,
}

impl Source {
    /// How long a viewer from here has to finish the handshake and send
    /// `Hello`. A LAN viewer carries no identity until then.
    fn hello_wait(self) -> Duration {
        match self {
            Source::Lan => LAN_HELLO_WAIT,
            _ => TAILNET_HELLO_WAIT,
        }
    }

    fn of(ip: IpAddr) -> Self {
        let ip = ip.to_canonical();
        match ip {
            IpAddr::V4(v4) if lan::is_lan(v4) => Source::Lan,
            _ if tailnet::is_tailnet_ip(ip) => Source::Tailnet,
            _ => Source::Other,
        }
    }
}

pub async fn run(opts: Options) -> Result<()> {
    let (state, reader) = watch::channel(hosting::State::Starting);
    let (stop, stopped) = oneshot::channel();
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let control = match hosting::Control::bind("host")? {
        Some(control) => control,
        None => {
            log::info!(
                "Computer Link is already hosting ({:?})",
                hosting::status().await?
            );
            return Ok(());
        }
    };
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let control_task = tokio::select! {
        result = listen(opts, state, stopped) => result,
        _ = async {
            control.serve(reader, stop).await;
            // Keep the control lock until the listener has drained its workers.
            std::future::pending::<()>().await;
        } => unreachable!(),
    };
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let control_task = {
        let _keep_open = (reader, stop);
        listen(opts, state, stopped).await
    };
    control_task
}

async fn listen(
    opts: Options,
    state: watch::Sender<hosting::State>,
    stopped: oneshot::Receiver<()>,
) -> Result<()> {
    let shutdown_notify = Arc::new(tokio::sync::Notify::new());
    let shutdown = async {
        tokio::select! {
            _ = hosting::shutdown_signal() => {},
            _ = stopped => {},
            _ = shutdown_notify.notified() => {},
        }
    };
    tokio::pin!(shutdown);
    let program = update::Program::running().ok().map(Arc::new);
    log::info!("hosting with Computer Link {}", update::version_label());
    // This host holds the control lock, so no session is running: lock a
    // desktop that a host which died mid-session left unlocked.
    tokio::task::spawn_blocking(crate::seat::relock_left_unlocked);
    let lan_keys = Arc::new(lan::saved::HostKeys::load()?);
    let lan_server_config = net::lan_server_config(lan_keys.certificate())?;
    let mut backoff = Duration::from_secs(1);
    loop {
        // Listen on every IPv4 address so viewers on the LAN can skip
        // Tailscale, and keep listening there while Tailscale is down.
        let bind = SocketAddr::from((Ipv4Addr::UNSPECIFIED, opts.port));
        let endpoint = match net::server(bind, lan_keys.certificate()) {
            Ok(endpoint) => endpoint,
            Err(e) => {
                publish(&state, hosting::State::Blocked(format!("{e:#}")));
                tokio::select! {
                    _ = &mut shutdown => break,
                    _ = tokio::time::sleep(backoff) => {},
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
                continue;
            }
        };
        backoff = Duration::from_secs(1);
        let shared = Arc::new(Shared {
            port: opts.port,
            tailnet: Mutex::new(Err("starting".into())),
            slot: watch::channel(None).0,
            in_session: watch::channel(false).0,
            takeover_waiters: AtomicUsize::new(0),
            relock: Arc::new(Mutex::new(None)),
            encoder: opts.encoder.clone(),
            state: state.clone(),
            tickets: Default::default(),
            lan: lan_keys.clone(),
            lan_server_config: lan_server_config.clone(),
            program: program.clone(),
            authorized: tailnet::Authorized::default(),
            shutdown: shutdown_notify.clone(),
        });
        shared.set_identity(identity(opts.port).await);
        let mut workers = JoinSet::new();
        // Separate pools, so LAN traffic can't starve Tailscale viewers.
        let tailnet_slots = Arc::new(Semaphore::new(TAILNET_HANDSHAKES));
        let lan_slots = Arc::new(Semaphore::new(LAN_HANDSHAKES));
        let mut monitor = Box::pin(follow_tailscale(shared.clone()));
        let clipboard_task = tokio::spawn(sync_clipboard(shared.clone()));
        let update_peers_task = tokio::spawn(propagate_updates(shared.clone()));
        let stopping = loop {
            tokio::select! {
                _ = &mut shutdown => break true,
                _ = &mut monitor => break false,
                incoming = endpoint.accept() => {
                    let Some(incoming) = incoming else { break false; };
                    let source = Source::of(incoming.remote_address().ip());
                    let slots = match source {
                        Source::Other => {
                            incoming.refuse();
                            continue;
                        }
                        // A LAN source must prove it receives packets at its
                        // address before it holds a slot, so forged sources
                        // can't fill the pool.
                        Source::Lan if !incoming.remote_address_validated() => {
                            if incoming.may_retry() {
                                if let Err(e) = incoming.retry() {
                                    e.into_incoming().ignore();
                                }
                            } else {
                                incoming.refuse();
                            }
                            continue;
                        }
                        Source::Lan => &lan_slots,
                        Source::Tailnet => &tailnet_slots,
                    };
                    let Ok(slot) = slots.clone().try_acquire_owned() else {
                        incoming.refuse();
                        continue;
                    };
                    if workers.len() >= 32 {
                        incoming.refuse();
                        continue;
                    }
                    let shared = shared.clone();
                    workers.spawn(async move {
                        if let Err(e) = handle(incoming, source, shared, slot).await {
                            log::debug!("connection ended: {e:#}");
                        }
                    });
                }
                result = workers.join_next(), if !workers.is_empty() => {
                    if let Some(Err(e)) = result {
                        log::error!("host worker failed: {e}");
                    }
                }
            }
        };
        clipboard_task.abort();
        update_peers_task.abort();
        let reason: &[u8] = if stopping {
            b"host stopped"
        } else {
            b"Tailscale user changed"
        };
        endpoint.close(0u32.into(), reason);
        while let Some(result) = workers.join_next().await {
            if let Err(e) = result {
                log::error!("host worker failed: {e}");
            }
        }
        if stopping {
            break;
        }
    }
    publish(&state, hosting::State::Stopped);
    Ok(())
}

#[derive(Clone, PartialEq, Eq)]
struct Identity {
    owner: u64,
    node: String,
    name: String,
    listen: SocketAddr,
}

async fn identity(port: u16) -> Result<Identity> {
    let me = tailnet::local_status().await?;
    let ip = me
        .ipv4()
        .filter(|ip| tailnet::is_tailnet_ip(*ip))
        .context("this computer has no Tailscale IPv4 address")?;
    if me.user_id == 0 || me.tags.as_ref().is_some_and(|t| !t.is_empty()) {
        bail!("sign in to Tailscale as a user on an untagged device");
    }
    Ok(Identity {
        owner: me.user_id,
        name: me.short_name().to_string(),
        node: me.id,
        listen: SocketAddr::new(ip, port),
    })
}

/// Keeps the host's Tailscale identity current. Tailscale going away or
/// coming back doesn't touch running connections, so a LAN session carries
/// on. Returns only when a different Tailscale user signs in, so the
/// endpoint restarts and ends the previous user's connections.
async fn follow_tailscale(shared: Arc<Shared>) {
    #[cfg(target_os = "linux")]
    let mut addresses = tailnet::AddressChanges::subscribe().ok();
    let mut revoked: Option<Instant> = None;
    loop {
        #[cfg(target_os = "linux")]
        if let Some(watcher) = &addresses {
            if let Ok(Err(_)) = tokio::time::timeout(REFRESH, watcher.changed()).await {
                addresses = None;
            }
        } else {
            tokio::time::sleep(REFRESH).await;
        }
        #[cfg(not(target_os = "linux"))]
        tokio::time::sleep(REFRESH).await;
        let next = identity(shared.port).await;
        let previous = shared.owner();
        if let (Some(before), Ok(now)) = (previous, &next)
            && before != now.owner
        {
            return;
        }
        let online = next.is_ok();
        shared.set_identity(next);
        // Removing a device from the tailnet also takes away its saved LAN
        // key, once the host can see Tailscale again.
        if online && revoked.is_none_or(|at| at.elapsed() >= REVOKE_EVERY) {
            revoked = Some(Instant::now());
            match tailnet::status().await {
                Ok(status) => {
                    shared.lan.revoke_departed(&status);
                    // A device removed, tagged or moved to another user in
                    // the last minute loses its cached answer too.
                    shared.authorized.clear();
                }
                Err(e) => log::debug!("could not check saved LAN pairings: {e:#}"),
            }
        }
    }
}

const CLIPBOARD_PUSH_TIMEOUT: Duration = Duration::from_secs(3);
const UPDATE_LOOK_EVERY: Duration = Duration::from_secs(5);
const UPDATE_FETCH_EVERY: Duration = Duration::from_secs(10 * 60);
const PEER_SCAN_EVERY: Duration = Duration::from_secs(60);
const PEER_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const PEER_PROBE_RETRY_AFTER: Duration = Duration::from_secs(5 * 60);

enum PeerUpdateResult {
    ProbeFailed { peer_id: String },
    Done { peer_id: String, upstream: String },
}

/// Watches for new commits on the configured upstream branch and requests
/// updates on other online Tailscale hosting devices that run a different
/// commit. Also updates this host in the background when idle.
async fn propagate_updates(shared: Arc<Shared>) {
    if let Some(why) = update::unavailable() {
        log::debug!("background update propagation unavailable: {why}");
        return;
    }
    tokio::time::sleep(UPDATE_LOOK_EVERY).await;
    let mut tracker = update::PeerUpdateTracker::new();
    let mut remote_stamp = update::remote_stamp();
    let mut last_fetch: Option<Instant> = None;
    let mut last_peer_scan: Option<Instant> = None;
    let mut peer_tasks: JoinSet<PeerUpdateResult> = JoinSet::new();
    let mut self_update: Option<tokio::task::JoinHandle<()>> = None;

    loop {
        tokio::select! {
            Some(result) = peer_tasks.join_next(), if !peer_tasks.is_empty() => {
                match result {
                    Ok(PeerUpdateResult::ProbeFailed { peer_id }) => {
                        tracker.finish_probe_failed(&peer_id, Instant::now());
                    }
                    Ok(PeerUpdateResult::Done { peer_id, upstream }) => {
                        tracker.finish_done(&peer_id, &upstream);
                    }
                    Err(e) => {
                        log::debug!("peer update task ended unexpectedly: {e}");
                    }
                }
                continue;
            }
            _ = tokio::time::sleep(UPDATE_LOOK_EVERY) => {}
        }

        if self_update.as_ref().is_some_and(|job| job.is_finished()) {
            self_update = None;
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

        if let Some(upstream) = tracker.upstream().map(str::to_owned) {
            if last_peer_scan.is_none_or(|at| at.elapsed() >= PEER_SCAN_EVERY) {
                last_peer_scan = Some(Instant::now());
                if let Ok(status) = tailnet::status().await {
                    let now = Instant::now();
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
                        tracker.mark_in_flight(peer_id.clone());
                        let name = node.short_name().to_string();
                        let addr = SocketAddr::new(ip, shared.port);
                        let upstream = upstream.clone();
                        peer_tasks.spawn(async move {
                            probe_and_update_peer(peer_id, name, addr, upstream).await
                        });
                    }
                }
            }

            if self_update.is_none()
                && update::differs(Some(&upstream))
                && !update::failed_before(&upstream)
                && !*shared.in_session.borrow()
                && !update::fullscreen_app()
                && let Some(program) = shared.program.clone()
                && !program.replaced()
            {
                self_update = Some(tokio::spawn(async move {
                    match tokio::task::spawn_blocking(move || {
                        update::install_for_host_auto(&program)
                    })
                    .await
                    {
                        Ok(Ok(Some(commit))) => {
                            log::info!(
                                "installed {} in the background; host will restart when idle",
                                update::short(&commit)
                            );
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(e)) => {
                            log::warn!("automatic host update failed: {e:#}");
                        }
                        Err(e) => {
                            log::debug!("automatic host update task failed: {e}");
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
    if !update::peer_needs_update(&upstream, probed.commit.as_deref(), probed.can_update) {
        return PeerUpdateResult::Done { peer_id, upstream };
    }
    log::info!(
        "requesting Computer Link update on {name} (runs {}, upstream {})",
        probed.commit.as_deref().map_or("unknown", update::short),
        update::short(&upstream),
    );
    match crate::client::request_update(addr).await {
        Ok(crate::client::UpdateOutcome::Installed(commit)) => {
            log::info!(
                "updated Computer Link on {name} to {}",
                update::short(&commit)
            );
        }
        Ok(crate::client::UpdateOutcome::Current) => {
            log::debug!("{name} is already up to date");
        }
        Ok(crate::client::UpdateOutcome::RestartPending) => {
            log::info!("{name} already installed an update and is waiting to restart");
        }
        Err(e) => {
            log::warn!("automatic update on {name} failed: {e:#}");
        }
    }
    PeerUpdateResult::Done { peer_id, upstream }
}

fn clipboard_sync_enabled() -> bool {
    crate::settings::Settings::read()
        .map(|s| s.clipboard_sync)
        .unwrap_or(true)
}

async fn accept_clipboard(send: &mut quinn::SendStream, device: &str, text: String) -> Result<()> {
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
async fn sync_clipboard(shared: Arc<Shared>) {
    let mut watcher = match clipboard::Watcher::start() {
        Ok(watcher) => watcher,
        Err(e) => {
            log::debug!("could not start background clipboard watcher: {e}");
            return;
        }
    };
    while let Some(text) = watcher.next().await {
        if !clipboard_sync_enabled() {
            continue;
        }
        broadcast_clipboard(shared.port, text).await;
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
        let local: Vec<(Ipv4Addr, u8)> = lan::addresses()
            .into_iter()
            .map(|(_, ip, prefix)| (ip, prefix))
            .collect();
        for host in lan_targets {
            let pairs = lan::routes(&local, &host.addresses);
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

fn publish(state: &watch::Sender<hosting::State>, next: hosting::State) {
    state.send_if_modified(|current| {
        if *current == next {
            return false;
        }
        log::info!("{next:?}");
        *current = next;
        true
    });
}

struct Shared {
    port: u16,
    /// The host's Tailscale identity, or why it has none right now.
    tailnet: Mutex<Result<Identity, String>>,
    /// The viewer holding the single desktop session slot.
    slot: watch::Sender<Option<Holder>>,
    /// True while a desktop session is active, so screen previews pause capture.
    in_session: watch::Sender<bool>,
    /// Viewers waiting in `take_over` to claim the desktop session slot.
    takeover_waiters: AtomicUsize,
    /// A desktop unlock (`seat::Relock`) handed directly to an incoming
    /// takeover so the screen doesn't relock between sessions.
    relock: Arc<Mutex<Option<seat::Relock>>>,
    encoder: Option<String>,
    state: watch::Sender<hosting::State>,
    program: Option<Arc<update::Program>>,
    tickets: lan::Tickets,
    /// The certificate LAN viewers verify, and the keys saved by viewers that
    /// paired before, which work without Tailscale.
    lan: Arc<lan::saved::HostKeys>,
    /// LAN-tuned QUIC server config with PMTUD enabled for direct LAN links.
    lan_server_config: Arc<quinn::ServerConfig>,
    /// Recent `tailscale whois` answers, cleared when the identity changes
    /// and after each revocation pass.
    authorized: tailnet::Authorized,
    /// Signals the host listener to shut down (e.g. on a remote `StopHosting`).
    shutdown: Arc<tokio::sync::Notify>,
}

impl Shared {
    fn owner(&self) -> Option<u64> {
        self.tailnet_owner().map(|(owner, _)| owner)
    }

    /// The host's Tailscale user and its Tailscale address.
    fn tailnet_owner(&self) -> Option<(u64, IpAddr)> {
        let identity = self.tailnet.lock().unwrap();
        identity.as_ref().ok().map(|i| (i.owner, i.listen.ip()))
    }

    fn name(&self) -> String {
        match &*self.tailnet.lock().unwrap() {
            Ok(identity) => identity.name.clone(),
            Err(_) => Some(self.lan.name())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "host".into()),
        }
    }

    fn set_identity(&self, next: Result<Identity>) {
        let next = next.map_err(|e| format!("{e:#}"));
        if let Ok(identity) = &next {
            self.lan.adopt(identity.owner, &identity.name);
        }
        let changed = {
            let mut current = self.tailnet.lock().unwrap();
            let changed = *current != next;
            *current = next;
            changed
        };
        if changed {
            // A different user, device or address: no earlier answer holds.
            self.authorized.clear();
            // Under the slot's lock, so a session starting meanwhile isn't
            // shown as ready.
            self.slot.send_if_modified(|holder| {
                if holder.is_none() {
                    self.ready();
                }
                false
            });
        }
    }

    fn info(&self) -> HostInfo {
        HostInfo {
            name: self.name(),
            os: std::env::consts::OS.to_string(),
            busy: self.slot.borrow().is_some(),
        }
    }

    fn ready(&self) {
        let next = match &*self.tailnet.lock().unwrap() {
            Ok(identity) => hosting::State::Ready(identity.listen.to_string()),
            Err(why) if self.lan.has_keys() => hosting::State::Ready(format!(
                "LAN port {} only, for computers paired before (Tailscale: {why})",
                self.port
            )),
            Err(why) => hosting::State::Waiting(why.clone()),
        };
        publish(&self.state, next);
    }

    /// Takes the single desktop session slot, if it is free.
    fn claim(&self, device: &str, conn: &quinn::Connection) -> Option<BusyGuard<'_>> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let claimed = self.slot.send_if_modified(|holder| {
            if holder.is_some() {
                return false;
            }
            *holder = Some(Holder {
                id,
                device: device.to_string(),
                conn: conn.clone(),
            });
            self.in_session.send_replace(true);
            publish(&self.state, hosting::State::Busy(device.to_string()));
            true
        });
        claimed.then_some(BusyGuard { shared: self, id })
    }

    fn takeover_waiting(&self) -> bool {
        self.takeover_waiters.load(Ordering::Acquire) > 0
    }

    fn stash_relock(&self, relock: Option<seat::Relock>) {
        if let Some(relock) = relock {
            let previous = self.relock.lock().unwrap().replace(relock);
            drop(previous);
        }
    }

    fn release_unused_relock(&self) {
        let orphan = {
            let holder = self.slot.borrow();
            if holder.is_none() && !self.takeover_waiting() {
                self.relock.lock().unwrap().take()
            } else {
                None
            }
        };
        if let Some(relock) = orphan {
            drop_relock_async(relock);
        }
    }

    /// Takes the desktop session slot, first ending the session that holds
    /// it. One viewer at a time: the newest one wins.
    async fn take_over(&self, device: &str, conn: &quinn::Connection) -> TakeOver<'_> {
        self.take_over_within(device, conn, TAKEOVER_WAIT).await
    }

    async fn take_over_within(
        &self,
        device: &str,
        conn: &quinn::Connection,
        wait: Duration,
    ) -> TakeOver<'_> {
        let _waiting = TakeoverWaiter::enter(self);
        let deadline = tokio::time::Instant::now() + wait;
        let mut slot = self.slot.subscribe();
        let mut last_closed: Option<u64> = None;
        loop {
            if conn.close_reason().is_some() {
                return TakeOver::Closed;
            }
            if let Some(guard) = self.claim(device, conn) {
                return TakeOver::Claimed(guard);
            }
            let holder = slot
                .borrow_and_update()
                .as_ref()
                .map(|h| (h.id, h.device.clone(), h.conn.clone()));
            let Some((id, previous, old)) = holder else {
                continue;
            };
            if last_closed != Some(id) {
                log::info!("{device} is taking over the desktop from {previous}");
                let why = format!("{device} took over this desktop");
                old.close(proto::TAKEN_OVER.into(), why.as_bytes());
                last_closed = Some(id);
            }
            // Wait for any change to the slot rather than strictly `None`, so
            // if a third viewer sneaks in before us we close it too instead of
            // sitting until the timeout.
            tokio::select! {
                _ = conn.closed() => return TakeOver::Closed,
                changed = tokio::time::timeout_at(deadline, slot.changed()) => {
                    if !matches!(changed, Ok(Ok(()))) {
                        return TakeOver::Refused(
                            "the session already running didn't end in time; try again".into(),
                        );
                    }
                }
            }
        }
    }

    /// Closes the viewer holding the desktop session slot, for
    /// `Request::EndSession`. Returns whether a session was running.
    fn end_session(&self, device: &str) -> bool {
        let Some((previous, conn)) = self
            .slot
            .borrow()
            .as_ref()
            .map(|h| (h.device.clone(), h.conn.clone()))
        else {
            return false;
        };
        log::info!("{device} disconnected {previous}'s desktop session");
        let why = format!("{device} disconnected this session");
        conn.close(proto::TAKEN_OVER.into(), why.as_bytes());
        true
    }

    /// The device a LAN ticket or saved LAN key belongs to.
    fn redeem(&self, ticket: proto::LanTicket) -> Option<String> {
        self.tickets
            .redeem(ticket)
            .or_else(|| self.lan.device_for(&ticket))
    }
}

enum TakeOver<'a> {
    Claimed(BusyGuard<'a>),
    Refused(String),
    Closed,
}

struct TakeoverWaiter<'a> {
    shared: &'a Shared,
}

impl<'a> TakeoverWaiter<'a> {
    fn enter(shared: &'a Shared) -> Self {
        shared.takeover_waiters.fetch_add(1, Ordering::AcqRel);
        Self { shared }
    }
}

impl Drop for TakeoverWaiter<'_> {
    fn drop(&mut self) {
        self.shared.takeover_waiters.fetch_sub(1, Ordering::AcqRel);
        self.shared.release_unused_relock();
    }
}

fn drop_relock_async(relock: seat::Relock) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(move || drop(relock));
    } else {
        let _ = std::thread::Builder::new()
            .name("relock".into())
            .spawn(move || drop(relock));
    }
}

/// The viewer in the desktop session, so a newer viewer can end its session.
struct Holder {
    id: u64,
    device: String,
    conn: quinn::Connection,
}

struct BusyGuard<'a> {
    shared: &'a Shared,
    id: u64,
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        let shared = self.shared;
        let mut orphan = None;
        shared.slot.send_if_modified(|holder| {
            if holder.as_ref().is_none_or(|h| h.id != self.id) {
                return false;
            }
            *holder = None;
            shared.in_session.send_replace(false);
            shared.ready();
            if !shared.takeover_waiting() {
                orphan = shared.relock.lock().unwrap().take();
            }
            true
        });
        if let Some(relock) = orphan {
            drop_relock_async(relock);
        }
    }
}

async fn handle(
    incoming: quinn::Incoming,
    source: Source,
    shared: Arc<Shared>,
    slot: tokio::sync::OwnedSemaphorePermit,
) -> Result<()> {
    let ip: IpAddr = incoming.remote_address().ip().to_canonical();
    // LAN viewers carry no identity; they must redeem a ticket or saved key
    // the host issued over Tailscale.
    let direct_lan = source == Source::Lan;
    let peer = if direct_lan {
        None
    } else {
        // A tailnet address must also have reached the host's own Tailscale
        // address. Anything else had its source forged on another network.
        let arrived = incoming.local_ip().map(|ip| ip.to_canonical());
        let owner = shared.tailnet_owner().filter(|(_, mine)| {
            source == Source::Tailnet && arrived.is_none_or(|arrived| arrived == *mine)
        });
        let Some((owner, _)) = owner else {
            incoming.refuse();
            return Ok(());
        };
        match shared.authorized.authorize(ip, owner).await {
            Ok(peer) => Some(peer),
            Err(e) => {
                log::debug!("refused {ip}: {e:#}");
                incoming.refuse();
                return Ok(());
            }
        }
    };
    let (conn, mut send, recv, (hello, extensions)) =
        tokio::time::timeout(source.hello_wait(), async {
            let conn = if direct_lan {
                incoming
                    .accept_with(shared.lan_server_config.clone())?
                    .await?
            } else {
                incoming.await?
            };
            let (send, mut recv) = conn.accept_bi().await?;
            let hello = proto::read_hello(&mut recv)
                .await?
                .context("client sent no hello")?;
            anyhow::Ok((conn, send, recv, hello))
        })
        .await
        .context("handshake or hello timed out")??;
    drop(slot);
    if hello.version != proto::VERSION {
        return reply(
            &mut send,
            Reply::Refused(format!(
                "version mismatch: host speaks {}, client {}",
                proto::VERSION,
                hello.version
            )),
        )
        .await;
    }
    let (profile, device) = match (peer, hello.request) {
        (Some(peer), Request::Probe) => {
            let choice = crate::routes::exchange(peer.device, extensions.route_note.choice).await;
            let note = proto::RouteNote { choice };
            return reply_with(
                &mut send,
                Reply::Info(shared.info()),
                (build(), note, shared.program.is_some()),
            )
            .await;
        }
        (Some(_), Request::Performance { build, sample }) => {
            let sample = crate::performance::Sample {
                stages: extensions.stages,
                ..sample
            };
            let result =
                tokio::task::spawn_blocking(move || crate::performance::receive(&build, sample))
                    .await?;
            let response = match result {
                Ok(()) => Reply::PerformanceSaved,
                Err(_) => Reply::Refused("performance sample not saved".into()),
            };
            return reply(&mut send, response).await;
        }
        (Some(peer), Request::Power(action)) => {
            log::info!("{} requested {action:?}", peer.device);
            let response = match power::execute(action).await {
                Ok(()) => Reply::PowerAccepted,
                Err(e) => {
                    log::warn!("power request failed: {e:#}");
                    Reply::Refused(format!("{e:#}"))
                }
            };
            return reply(&mut send, response).await;
        }
        (Some(peer), Request::StopHosting) => {
            log::info!("{} requested stopping hosting", peer.device);
            reply(&mut send, Reply::HostingAccepted).await?;
            let shutdown = shared.shutdown.clone();
            tokio::spawn(async move {
                // Give the QUIC reply a moment to reach the peer before closing.
                tokio::time::sleep(Duration::from_millis(150)).await;
                #[cfg(any(target_os = "linux", windows))]
                {
                    if let Err(e) = hosting::stop_from_host().await {
                        log::debug!("supervisor stop after remote StopHosting: {e:#}");
                    }
                }
                shutdown.notify_one();
            });
            return Ok(());
        }
        (Some(peer), Request::EndSession) => {
            let ended = shared.end_session(&peer.device);
            return reply(&mut send, Reply::SessionEnded(ended)).await;
        }
        (Some(peer), Request::Update) => {
            let Some(program) = shared.program.clone() else {
                return reply(
                    &mut send,
                    Reply::Refused("cannot find the host program".into()),
                )
                .await;
            };
            log::info!("{} requested a Computer Link update", peer.device);
            return match tokio::task::spawn_blocking(move || update::install_for_host(&program))
                .await?
            {
                Ok(installed) => {
                    reply_with(
                        &mut send,
                        Reply::Updated(installed.commit),
                        installed.restart_pending,
                    )
                    .await
                }
                Err(e) => {
                    log::warn!("remote update failed: {e:#}");
                    reply(&mut send, Reply::Refused(format!("{e:#}"))).await
                }
            };
        }
        (Some(_), Request::RetiredPhoneLink) => {
            return reply(
                &mut send,
                Reply::Refused("phone access has been retired".into()),
            )
            .await;
        }
        (Some(_), Request::Library(_)) => {
            return reply(
                &mut send,
                Reply::Refused("media libraries are retired".into()),
            )
            .await;
        }
        (Some(peer), Request::Files) => {
            return accept_files(conn, send, &shared, peer.device, None).await;
        }
        (Some(peer), Request::FilesTo { folder }) => {
            return accept_files(conn, send, &shared, peer.device, folder).await;
        }
        (None, Request::LanFiles { ticket, folder }) => {
            let Some(device) = shared.redeem(ticket) else {
                return reply(
                    &mut send,
                    Reply::Refused("LAN pairing expired or is invalid".into()),
                )
                .await;
            };
            log::info!("{device} is sending files over the LAN from {ip}");
            return accept_files(conn, send, &shared, device, folder).await;
        }
        (Some(peer), Request::Sync { folder, subfolder }) => {
            return accept_sync(conn, send, &shared, peer.device, folder, subfolder).await;
        }
        (
            None,
            Request::LanSync {
                ticket,
                folder,
                subfolder,
            },
        ) => {
            let Some(device) = shared.redeem(ticket) else {
                return reply(
                    &mut send,
                    Reply::Refused("LAN pairing expired or is invalid".into()),
                )
                .await;
            };
            log::info!("{device} is syncing a folder over the LAN from {ip}");
            return accept_sync(conn, send, &shared, device, folder, subfolder).await;
        }
        (Some(peer), Request::Preview { max_width }) => {
            return preview::serve(
                conn,
                send,
                peer.device,
                max_width,
                shared.in_session.subscribe(),
            )
            .await;
        }
        (None, Request::LanPreview { ticket, max_width }) => {
            let Some(device) = shared.redeem(ticket) else {
                return reply(
                    &mut send,
                    Reply::Refused("LAN pairing expired or is invalid".into()),
                )
                .await;
            };
            return preview::serve(conn, send, device, max_width, shared.in_session.subscribe())
                .await;
        }
        (Some(_), Request::Load) => return crate::load::serve(conn, send).await,
        (None, Request::LanLoad { ticket }) => {
            if shared.redeem(ticket).is_none() {
                return reply(
                    &mut send,
                    Reply::Refused("LAN pairing expired or is invalid".into()),
                )
                .await;
            }
            return crate::load::serve(conn, send).await;
        }
        (Some(_), Request::Folders { path }) => {
            match tokio::task::spawn_blocking(move || transfer::list_dir(path.as_deref())).await? {
                Ok((list, files, dates)) => {
                    let listing = Reply::Folders(list);
                    // Keep the existing listing if dates would exceed the frame budget.
                    let bytes = postcard::to_stdvec(&(&listing, &files, &dates))?.len();
                    return if bytes <= proto::MAX_MESSAGE {
                        reply_with(&mut send, listing, (&files, &dates)).await
                    } else {
                        reply_with(&mut send, listing, &files).await
                    };
                }
                Err(e) => return reply(&mut send, Reply::Refused(format!("{e:#}"))).await,
            }
        }
        (Some(peer), Request::Clipboard { text }) => {
            return accept_clipboard(&mut send, &peer.device, text).await;
        }
        (None, Request::LanClipboard { ticket, text }) => {
            let Some(device) = shared.redeem(ticket) else {
                return reply(
                    &mut send,
                    Reply::Refused("LAN pairing expired or is invalid".into()),
                )
                .await;
            };
            return accept_clipboard(&mut send, &device, text).await;
        }
        (Some(_), Request::EthernetPair) => {
            return reply(
                &mut send,
                Reply::Refused(
                    "update Computer Link on this device to connect over the LAN".into(),
                ),
            )
            .await;
        }
        (Some(peer), Request::LanPair) => {
            let addresses: Vec<Ipv4Addr> = lan::addresses().into_iter().map(|a| a.1).collect();
            if addresses.is_empty() {
                let refused = Reply::Refused("the host has no LAN address".into());
                return reply(&mut send, refused).await;
            }
            let ticket = match shared.tickets.issue(peer.device.clone()) {
                Ok(ticket) => ticket,
                Err(e) => return reply(&mut send, Reply::Refused(e.to_string())).await,
            };
            // A saved key lets this device keep using the LAN while Tailscale
            // can't reach the host.
            let key = shared
                .lan
                .issue(&peer.device, &peer.node)
                .inspect_err(|e| log::warn!("no saved LAN key for {}: {e:#}", peer.device))
                .ok();
            let pair = Reply::LanPair(proto::LanPair {
                addresses,
                certificate: shared.lan.certificate().0,
                ticket,
            });
            let access = proto::LanAccess {
                key,
                name: shared.name(),
                os: std::env::consts::OS.to_string(),
            };
            return reply_with(&mut send, pair, access).await;
        }
        (None, Request::LanProbe { key }) => {
            return match shared.lan.device_for(&key) {
                Some(device) => {
                    let choice =
                        crate::routes::exchange(device, extensions.route_note.choice).await;
                    let note = proto::RouteNote { choice };
                    reply_with(&mut send, Reply::Info(shared.info()), (build(), note)).await
                }
                None => {
                    let why = "this computer's LAN pairing is no longer valid";
                    reply(&mut send, Reply::Refused(why.into())).await
                }
            };
        }
        (Some(peer), Request::Session { profile }) => {
            log::debug!("{} signed in as {}", peer.device, peer.login);
            (profile, peer.device)
        }
        (None, Request::LanSession { profile, ticket }) => {
            let Some(device) = shared.redeem(ticket) else {
                return reply(
                    &mut send,
                    Reply::Refused("LAN pairing expired or is invalid".into()),
                )
                .await;
            };
            log::info!("{device} connected over the LAN from {ip}");
            (profile, device)
        }
        _ => {
            return reply(
                &mut send,
                Reply::Refused("pair over Tailscale before starting a LAN session".into()),
            )
            .await;
        }
    };
    let began = Instant::now();
    let _busy = match shared.take_over(&device, &conn).await {
        TakeOver::Claimed(guard) => guard,
        TakeOver::Refused(why) => return reply(&mut send, Reply::Refused(why)).await,
        TakeOver::Closed => return Ok(()),
    };
    log::info!("{device} requested {profile}");
    let path = PathHint::new(direct_lan, conn.rtt());
    conn.set_send_window(profile.transport_policy(path).send_window);
    let encoder_settings = media::EncoderSettings::from_policy(profile.encoder_policy(path));
    let result = session(
        &conn,
        began,
        send,
        recv,
        encoder_settings,
        direct_lan,
        extensions.viewer,
        extensions.media.timings,
        &shared,
        &device,
    )
    .await;
    let elapsed = began.elapsed().as_secs_f32();
    match &result {
        Ok(()) => {
            let reason = match conn.close_reason() {
                // Only a takeover closes the connection from this side first.
                Some(quinn::ConnectionError::LocallyClosed) => {
                    "another viewer took over the desktop".into()
                }
                Some(quinn::ConnectionError::ApplicationClosed(close)) => {
                    format!(
                        "viewer closed the connection ({:?})",
                        String::from_utf8_lossy(&close.reason)
                    )
                }
                Some(error) => error.to_string(),
                None => "session streams finished".into(),
            };
            log::info!("{device} desktop session ended after {elapsed:.1} s: {reason}");
            conn.close(0u32.into(), b"desktop session ended");
        }
        Err(e) => {
            let reason = format!("{e:#}");
            log::warn!("{device} desktop session ended after {elapsed:.1} s: {reason}");
            conn.close(1u32.into(), reason.as_bytes());
        }
    }
    result
}

/// Answers a file connection, then saves the files it sends in `folder`, or
/// the received-files folder when unset. Doesn't take the session slot.
async fn accept_files(
    conn: quinn::Connection,
    mut send: quinn::SendStream,
    shared: &Shared,
    device: String,
    folder: Option<String>,
) -> Result<()> {
    let chosen = match folder.filter(|f| !f.trim().is_empty()) {
        Some(path) => transfer::chosen_folder(&path).map(Some),
        None => Ok(None),
    };
    // Where files will go, checked now so the sender hears about a missing folder.
    let target = chosen.and_then(|chosen| {
        let dir = match &chosen {
            Some(dir) => dir.clone(),
            None => transfer::folder()?,
        };
        Ok((chosen, dir))
    });
    let (response, chosen) = match target {
        Ok((chosen, dir)) => {
            let host = shared.name();
            let folder = dir.display().to_string();
            (Reply::Files { host, folder }, chosen)
        }
        // `reply` waits for the refusal to arrive before the connection closes.
        Err(e) => return reply(&mut send, Reply::Refused(format!("{e:#}"))).await,
    };
    // The host's endpoint uses the desktop transport. Replies and folder
    // listings flow from here, so give them the file connection's window.
    conn.set_send_window(net::FILES_SEND_WINDOW);
    // Viewers that know `FileFeatures` / `MultipathFeatures` read them after the reply; others ignore them.
    tokio::time::timeout(Duration::from_secs(2), async {
        proto::write_msg_with(
            &mut send,
            &response,
            &(transfer::FEATURES, transfer::MULTIPATH_FEATURES),
        )
        .await?;
        send.finish()?;
        anyhow::Ok(())
    })
    .await
    .context("the viewer did not read the reply")??;
    transfer::receive_all(conn, device, chosen).await;
    Ok(())
}

/// Answers a sync connection, then serves it for `subfolder` in `folder` (the
/// received-files folder when unset). Doesn't take the session slot.
async fn accept_sync(
    conn: quinn::Connection,
    mut send: quinn::SendStream,
    shared: &Shared,
    device: String,
    folder: Option<String>,
    subfolder: Option<String>,
) -> Result<()> {
    let root = match sync::host_folder(folder.as_deref(), subfolder.as_deref()) {
        Ok(root) => root,
        // `reply` waits for the refusal to arrive before the connection closes.
        Err(e) => return reply(&mut send, Reply::Refused(format!("{e:#}"))).await,
    };
    log::info!("{device} is syncing {}", root.display());
    // Pulled files flow from here. The host's endpoint uses the desktop
    // transport, whose 1 MB window would cap a pull at about 1 MB per round
    // trip, so give it the file connection's window.
    conn.set_send_window(net::FILES_SEND_WINDOW);
    let response = Reply::Files {
        host: shared.name(),
        folder: root.display().to_string(),
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        proto::write_msg_with(
            &mut send,
            &response,
            &(transfer::FEATURES, transfer::MULTIPATH_FEATURES),
        )
        .await?;
        send.finish()?;
        anyhow::Ok(())
    })
    .await
    .context("the viewer did not read the reply")??;
    sync::serve(conn, device, root).await;
    Ok(())
}

/// The commit this host runs, for `Reply::Info`.
fn build() -> proto::HostBuild {
    proto::HostBuild {
        commit: crate::update::commit().map(String::from),
    }
}

async fn reply(send: &mut quinn::SendStream, reply: Reply) -> Result<()> {
    reply_with(send, reply, ()).await
}

/// Like `reply`, with an extension older viewers ignore (`write_msg_with`).
async fn reply_with(
    send: &mut quinn::SendStream,
    reply: Reply,
    ext: impl serde::Serialize,
) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(2), async {
        proto::write_msg_with(send, &reply, &ext).await?;
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

/// Asks the encoder for a keyframe. The pacer decides when, and asks again
/// if the encoder missed a request.
#[derive(Clone)]
struct Keyframes {
    sink: AppSink,
}

impl Keyframes {
    fn request(&self) {
        let event = gstreamer_video::UpstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .build();
        self.sink.send_event(event);
    }
}

/// A frame from the encoder, numbered so the pacer notices frames dropped on
/// the way (`pacer::Encoded::seq`).
struct EncodedFrame {
    seq: u64,
    frame: VideoFrame,
}

struct Video {
    _pipe: Pipe,
    keyframes: Keyframes,
    /// The encoder element, for bitrate changes.
    enc: gst::Element,
    encoder: String,
    fps: u32,
    width: u32,
    height: u32,
    /// Tracks the current negotiated capture dimensions (packed as `(w << 32) | h`)
    /// so input injection follows mid-session resolution changes.
    screen: Arc<AtomicU64>,
    errors: mpsc::UnboundedReceiver<String>,
}

fn pack_size(width: u32, height: u32) -> u64 {
    (u64::from(width) << 32) | u64::from(height)
}

fn unpack_size(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

/// Tries each encoder in turn until one actually produces a frame.
fn start_video(
    encoder: Option<String>,
    settings: media::EncoderSettings,
    viewer: proto::Viewer,
    clock: Instant,
    frames: mpsc::Sender<EncodedFrame>,
    cancelled: &AtomicBool,
) -> Result<Video> {
    media::init()?;
    let encoders: Vec<String> = match encoder {
        Some(e) if media::available(&e) => vec![e],
        Some(e) => bail!("GStreamer encoder {e} is not installed"),
        None => media::encoder_candidates()
            .into_iter()
            .map(String::from)
            .collect(),
    };
    if encoders.is_empty() {
        bail!("no H.264 encoder found; install the GStreamer plugins listed in the README");
    }
    let deadline = clock + START_BUDGET - Duration::from_millis(750);
    let mut last = anyhow!("no encoder could be started within the startup budget");
    for (i, enc) in encoders.iter().enumerate() {
        if cancelled.load(Ordering::Acquire) {
            bail!("session ended during startup");
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        // Leave time for each fallback, including x264, even when a GPU encoder stalls.
        let budget = (remaining / (encoders.len() - i) as u32).min(Duration::from_secs(4));
        let fps = media::session_fps(enc, settings.profile, viewer.max_fps);
        match try_video(enc, settings, fps, clock, frames.clone(), budget, cancelled) {
            Ok(video) => return Ok(video),
            Err(e) => {
                log::warn!("encoder {enc} did not work: {e:#}");
                last = e;
            }
        }
    }
    Err(last.context(
        "could not capture the signed-in desktop; check screen access and encoder availability",
    ))
}

fn try_video(
    encoder: &str,
    settings: media::EncoderSettings,
    fps: u32,
    clock: Instant,
    frames: mpsc::Sender<EncodedFrame>,
    budget: Duration,
    cancelled: &AtomicBool,
) -> Result<Video> {
    let deadline = Instant::now() + budget;
    let mut pipe = Pipe::parse(&media::host_video(encoder, fps))?;
    let enc = pipe.get("enc")?;
    let ignored = media::configure_encoder(&enc, encoder, settings);
    if !ignored.is_empty() {
        log::info!("{encoder} ignored {}", ignored.join(", "));
    }
    let sink = pipe
        .get("sink")?
        .downcast::<AppSink>()
        .map_err(|_| anyhow!("sink is not an appsink"))?;
    let keyframes = Keyframes { sink: sink.clone() };
    let stages = time_stages(&pipe);

    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(u32, u32), String>>(2);
    let mut first = Some(ready_tx);
    let screen = Arc::new(AtomicU64::new(0));
    let screen_cb = screen.clone();
    let mut last_size = (0u32, 0u32);
    let mut seq = 0u64;
    sink.set_callbacks(
        AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let size = sample.caps().and_then(|c| c.structure(0)).and_then(|s| {
                    Some((
                        s.get::<i32>("width").ok()?.try_into().ok()?,
                        s.get::<i32>("height").ok()?.try_into().ok()?,
                    ))
                });
                if let Some((w, h)) = size
                    && (w, h) != last_size
                {
                    last_size = (w, h);
                    screen_cb.store(pack_size(w, h), Ordering::Relaxed);
                }
                if let Some(tx) = first.take() {
                    let _ = tx
                        .try_send(size.ok_or_else(|| "encoder reported no frame size".to_string()));
                }
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                let keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                seq += 1;
                // A full queue drops the frame here; the gap in `seq` tells the
                // pacer to wait for a keyframe.
                let Ok(slot) = frames.try_reserve() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let encode = buffer.pts().and_then(|pts| {
                    stages
                        .lock()
                        .unwrap()
                        .encoded(pts.nseconds(), Instant::now())
                });
                let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                slot.send(EncodedFrame {
                    seq,
                    frame: VideoFrame {
                        timestamp_us: clock.elapsed().as_micros() as u64,
                        keyframe,
                        data: map.as_slice().to_vec(),
                        host: encode.map(|d| proto::HostTimings {
                            encode_us: micros(d),
                            queue_us: 0,
                        }),
                        transfer: Duration::ZERO,
                    },
                });
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );

    // Give each attempt its own error channel until it has produced a frame.
    let (error_tx, mut error_rx) = mpsc::unbounded_channel();
    pipe.start("video", move |e| {
        let _ = error_tx.send(e);
    })?;
    let (width, height) = loop {
        if cancelled.load(Ordering::Acquire) {
            bail!("session ended during startup");
        }
        if let Ok(e) = error_rx.try_recv() {
            bail!(e);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("no picture within {budget:?}");
        }
        if let Ok(size) = ready_rx.recv_timeout(remaining.min(Duration::from_millis(50))) {
            break size.map_err(anyhow::Error::msg)?;
        }
    };
    screen.store(pack_size(width, height), Ordering::Relaxed);
    Ok(Video {
        _pipe: pipe,
        keyframes,
        enc,
        encoder: encoder.to_string(),
        fps,
        width,
        height,
        screen,
        errors: error_rx,
    })
}

/// Times frames from the capture element to the encoder's output for the
/// viewer's stats (`stages::HostClock`).
fn time_stages(pipe: &Pipe) -> Arc<Mutex<stages::HostClock>> {
    let clock = Arc::new(Mutex::new(stages::HostClock::default()));
    let probe = |element: &str, on_buffer: Box<dyn Fn(u64) + Send + Sync>, pad: &str| {
        if let Some(pad) = pipe.get(element).ok().and_then(|e| e.static_pad(pad)) {
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(pts) = info.buffer().and_then(|b| b.pts()) {
                    on_buffer(pts.nseconds());
                }
                gst::PadProbeReturn::Ok
            });
        }
    };
    let c = clock.clone();
    probe(
        "cap",
        Box::new(move |pts| c.lock().unwrap().captured(pts, Instant::now())),
        "src",
    );
    let c = clock.clone();
    probe(
        "enc",
        Box::new(move |pts| c.lock().unwrap().encoder_input(pts)),
        "sink",
    );
    clock
}

fn micros(d: Duration) -> u32 {
    u32::try_from(d.as_micros()).unwrap_or(u32::MAX)
}

/// Receives each Opus packet with its session timestamp.
type AudioOut = Box<dyn Fn(u64, &[u8]) + Send + Sync>;

fn start_audio(
    profile: Profile,
    clock: Instant,
    out: AudioOut,
    failed: mpsc::UnboundedSender<String>,
) -> Option<Pipe> {
    let desc = media::host_audio(profile)?;
    let result = (|| -> Result<Pipe> {
        let mut pipe = Pipe::parse(&desc)?;
        let sink = pipe
            .get("sink")?
            .downcast::<AppSink>()
            .map_err(|_| anyhow!("sink is not an appsink"))?;
        let (ready, first_sample) = std::sync::mpsc::sync_channel(1);
        let started = AtomicBool::new(false);
        let first = ready.clone();
        sink.set_callbacks(
            AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    if !started.swap(true, Ordering::Relaxed) {
                        let _ = first.try_send(Ok(()));
                    }
                    out(clock.elapsed().as_micros() as u64, map.as_slice());
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        pipe.start("audio", move |e| {
            let _ = ready.try_send(Err(e.clone()));
            let _ = failed.send(e);
        })?;
        let remaining = (clock + START_BUDGET).saturating_duration_since(Instant::now());
        match first_sample.recv_timeout(remaining.min(Duration::from_millis(500))) {
            Ok(Ok(())) => Ok(pipe),
            Ok(Err(e)) => bail!(e),
            Err(_) => bail!("desktop audio capture did not produce a sample"),
        }
    })();
    match result {
        Ok(pipe) => Some(pipe),
        Err(e) => {
            log::warn!("no audio: {e:#}");
            None
        }
    }
}

/// The running encoder, for bitrate changes.
struct Encoder {
    element: gst::Element,
    factory: String,
}

impl Encoder {
    fn set_bitrate(&self, kbps: u32) {
        let props = media::bitrate_props(&self.factory, kbps);
        let ignored = media::apply(&self.element, &props);
        if ignored.is_empty() {
            log::debug!("video bitrate now {kbps} kbit/s");
        } else {
            log::debug!(
                "{} ignored {} for {kbps} kbit/s",
                self.factory,
                ignored.join(", ")
            );
        }
    }
}

#[derive(Default)]
struct EncoderPending {
    keyframe: bool,
    bitrate: Option<u32>,
    stopped: bool,
}

/// Runs synchronous GStreamer encoder control calls (`UpstreamForceKeyUnit` and
/// runtime `bitrate` updates) on a dedicated OS thread so Tokio workers never
/// block on GStreamer locks while serving QUIC and input.
struct EncoderControl {
    state: Arc<(Mutex<EncoderPending>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EncoderControl {
    fn start(keyframes: Keyframes, encoder: Encoder) -> Self {
        let state = Arc::new((Mutex::new(EncoderPending::default()), Condvar::new()));
        let worker = state.clone();
        let thread = std::thread::Builder::new()
            .name("encoder-ctl".into())
            .spawn(move || {
                let (lock, cvar) = &*worker;
                loop {
                    let (keyframe, bitrate) = {
                        let mut pending = lock.lock().unwrap();
                        while !pending.stopped && !pending.keyframe && pending.bitrate.is_none() {
                            pending = cvar.wait(pending).unwrap();
                        }
                        if pending.stopped {
                            return;
                        }
                        (
                            std::mem::take(&mut pending.keyframe),
                            pending.bitrate.take(),
                        )
                    };
                    if let Some(kbps) = bitrate {
                        encoder.set_bitrate(kbps);
                    }
                    if keyframe {
                        keyframes.request();
                    }
                }
            })
            .ok();
        Self { state, thread }
    }

    fn request_keyframe(&self) {
        let (lock, cvar) = &*self.state;
        lock.lock().unwrap().keyframe = true;
        cvar.notify_one();
    }

    fn set_bitrate(&self, kbps: u32) {
        let (lock, cvar) = &*self.state;
        lock.lock().unwrap().bitrate = Some(kbps);
        cvar.notify_one();
    }
}

impl Drop for EncoderControl {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        lock.lock().unwrap().stopped = true;
        cvar.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Encoded frames on their way to the viewer, paced by `pacer::Pacer`.
struct VideoOut {
    frames: mpsc::Receiver<EncodedFrame>,
    control: EncoderControl,
    clock: Instant,
    profile: Profile,
    config: pacer::Config,
}

fn path_sample(conn: &quinn::Connection) -> pacer::PathSample {
    let p = conn.stats().path;
    pacer::PathSample {
        rtt: p.rtt,
        min_rtt: p.min_rtt,
        cwnd: p.cwnd,
        sent_packets: p.sent_packets,
        lost_packets: p.lost_packets,
    }
}

impl VideoOut {
    /// Sends frames until the encoder stops, each on its own stream, and
    /// carries out the pacer's decisions: cancelling frames that went stale
    /// on the wire, asking for keyframes and changing the bitrate.
    async fn stream(
        &mut self,
        conn: &quinn::Connection,
        timings: bool,
        direct_lan: bool,
    ) -> Result<()> {
        let mut pacer = pacer::Pacer::new(self.config);
        let initial_sample = path_sample(conn);
        pacer.path_stats(self.clock.elapsed(), initial_sample);
        let mut send_window =
            self.profile
                .send_window_for(direct_lan, pacer.target_kbps(), initial_sample.rtt);
        conn.set_send_window(send_window);
        let mut link = framelink::Sender::new(conn.clone());
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let (actions, mut frame) = tokio::select! {
                encoded = self.frames.recv() => {
                    let Some(EncodedFrame { seq, mut frame }) = encoded else {
                        return Ok(());
                    };
                    let now = self.clock.elapsed();
                    pacer.path_stats(now, path_sample(conn));
                    if !timings {
                        frame.host = None;
                    } else if let Some(t) = &mut frame.host {
                        let age = now.saturating_sub(Duration::from_micros(frame.timestamp_us));
                        t.queue_us = micros(age);
                    }
                    let info = pacer::Encoded {
                        seq,
                        keyframe: frame.keyframe,
                        bytes: frame.data.len(),
                    };
                    (pacer.encoded(now, info), Some(frame))
                }
                id = link.delivered() => {
                    pacer.delivered(self.clock.elapsed(), id);
                    continue;
                }
                feedback = framelink::read_feedback(conn) => {
                    let now = self.clock.elapsed();
                    pacer.path_stats(now, path_sample(conn));
                    (pacer.feedback(now, feedback?), None)
                }
                _ = tick.tick() => {
                    let now = self.clock.elapsed();
                    let sample = path_sample(conn);
                    pacer.path_stats(now, sample);
                    let desired = self.profile.send_window_for(
                        direct_lan,
                        pacer.target_kbps(),
                        sample.rtt,
                    );
                    if desired.abs_diff(send_window) >= send_window / 7 {
                        send_window = desired;
                        conn.set_send_window(send_window);
                    }
                    (pacer.tick(now), None)
                }
            };
            for action in actions {
                match action {
                    pacer::Action::Send { id } => {
                        if let Some(frame) = frame.take() {
                            link.send(id, frame);
                        }
                    }
                    pacer::Action::Reset { id } => link.reset(id),
                    pacer::Action::RequestKeyframe => self.control.request_keyframe(),
                    pacer::Action::SetBitrate(kbps) => {
                        self.control.set_bitrate(kbps);
                        let desired = self.profile.send_window_for(direct_lan, kbps, conn.rtt());
                        if desired.abs_diff(send_window) >= send_window / 7 {
                            send_window = desired;
                            conn.set_send_window(send_window);
                        }
                    }
                }
            }
        }
    }
}

/// Capture failures that end the session.
struct Failures {
    video: mpsc::UnboundedReceiver<String>,
    audio: mpsc::UnboundedReceiver<String>,
    audio_on: bool,
}

impl Failures {
    async fn next(&mut self) -> anyhow::Error {
        tokio::select! {
            Some(e) = self.video.recv() => anyhow!("video stopped: {e}"),
            Some(e) = self.audio.recv(), if self.audio_on => anyhow!("audio stopped: {e}"),
            else => std::future::pending().await,
        }
    }
}

/// A running desktop capture and input injector.
struct Desktop {
    video: VideoOut,
    keyframes: Keyframes,
    input: mpsc::Sender<Input>,
    failures: Failures,
    accepted: proto::Session,
    /// The reply to the viewer must be sent by this time.
    deadline: tokio::time::Instant,
    pipes: (Pipe, Option<Pipe>),
    cancelled: Arc<AtomicBool>,
    injector: std::thread::JoinHandle<()>,
    /// Locks the desktop again when the session ends, if it started locked.
    relock: Option<seat::Relock>,
    /// Set when the viewer draws the pointer from shapes the host sends.
    pointer: Option<Pointer>,
    /// Whether virtual controllers and rumble are available for this session.
    gamepad_features: proto::GamepadFeatures,
    /// Rumble updates produced by virtual game controllers for the viewer.
    rumble: mpsc::UnboundedReceiver<proto::GamepadRumble>,
}

/// The host's pointer, sent to the viewer as shapes (`cursor`) and left out of
/// the video.
struct Pointer {
    shapes: mpsc::UnboundedReceiver<cursor::Shape>,
    /// The capture element, which draws the pointer while the viewer asks
    /// (`Input::DrawPointer`).
    capture: gst::Element,
    _watcher: cursor::Watcher,
}

/// Starts sending pointer shapes, and leaves the pointer out of the video,
/// when the capture element can do that. Otherwise the pointer stays in the
/// video and the viewer shows its own.
fn start_pointer(video: &Video) -> Option<Pointer> {
    let capture = video._pipe.get("cap").ok()?;
    capture.find_property("show-pointer")?;
    let (tx, shapes) = mpsc::unbounded_channel();
    match cursor::Watcher::start(tx) {
        Ok(watcher) => {
            capture.set_property("show-pointer", false);
            Some(Pointer {
                shapes,
                capture,
                _watcher: watcher,
            })
        }
        Err(e) => {
            log::debug!("drawing the pointer into the video: {e:#}");
            None
        }
    }
}

enum Startup {
    Ready(Box<Desktop>),
    Refused(String),
    /// The viewer left during startup.
    Closed,
}

impl Desktop {
    /// Starts capture, audio and input within the startup budget that began
    /// at `clock`, when the viewer asked.
    async fn start(
        shared: &Shared,
        clock: Instant,
        encoder_settings: media::EncoderSettings,
        viewer: proto::Viewer,
        audio_out: AudioOut,
        closed: impl Future<Output = ()>,
    ) -> Startup {
        tokio::pin!(closed);
        let profile = encoder_settings.profile;
        let (frames_tx, frames_rx) = mpsc::channel(4);
        let (audio_failed, audio_errors) = mpsc::unbounded_channel::<String>();
        let cancelled = Arc::new(AtomicBool::new(false));
        let encoder = shared.encoder.clone();
        let relock_slot = shared.relock.clone();
        let mut startup = tokio::task::spawn_blocking({
            let cancelled = cancelled.clone();
            move || {
                // Reuse an unlock handed across a takeover, or unlock if locked.
                // Dropping it on a failed start locks the desktop again.
                let relock = relock_slot
                    .lock()
                    .unwrap()
                    .take()
                    .or_else(seat::bring_forward);
                let video = start_video(
                    encoder,
                    encoder_settings,
                    viewer,
                    clock,
                    frames_tx,
                    &cancelled,
                )?;
                if cancelled.load(Ordering::Acquire) {
                    bail!("session ended during startup");
                }
                let pointer = viewer.cursor.then(|| start_pointer(&video)).flatten();
                let audio = start_audio(profile, clock, audio_out, audio_failed);
                let gamepad_features = if profile == Profile::Game {
                    gamepad::host_features()
                } else {
                    proto::GamepadFeatures::default()
                };
                Ok::<_, anyhow::Error>((video, audio, relock, pointer, gamepad_features))
            }
        });
        let deadline = tokio::time::Instant::from_std(clock + START_BUDGET);
        let result = tokio::select! {
            result = &mut startup => match result {
                Ok(result) => result,
                Err(e) => return Startup::Refused(format!("desktop startup worker failed: {e}")),
            },
            _ = &mut closed => {
                cancelled.store(true, Ordering::Release);
                drop(startup.await);
                return Startup::Closed;
            }
            _ = tokio::time::sleep_until(deadline) => {
                cancelled.store(true, Ordering::Release);
                drop(startup.await);
                return Startup::Refused(
                    "desktop startup timed out; check screen access and the configured encoder".into(),
                );
            }
        };
        let (video, audio, relock, pointer, gamepad_features) = match result {
            Ok(media) => media,
            Err(e) => return Startup::Refused(format!("{e:#}")),
        };
        let Video {
            _pipe: video_pipe,
            keyframes,
            enc,
            encoder,
            fps,
            width,
            height,
            screen,
            errors,
        } = video;

        let (input, input_rx) = mpsc::channel::<Input>(128);
        let (rumble_tx, rumble) = mpsc::unbounded_channel();
        let (ready, input_ready) = oneshot::channel();
        let injector = std::thread::spawn({
            let cancelled = cancelled.clone();
            move || inject(input_rx, rumble_tx, screen, ready, cancelled)
        });
        let encoder_control = EncoderControl::start(
            keyframes.clone(),
            Encoder {
                element: enc,
                factory: encoder.clone(),
            },
        );
        let desktop = Desktop {
            video: VideoOut {
                frames: frames_rx,
                control: encoder_control,
                clock,
                profile,
                config: pacer::Config::from_encoder(encoder_settings.policy()),
            },
            keyframes,
            input,
            failures: Failures {
                video: errors,
                audio: audio_errors,
                audio_on: audio.is_some(),
            },
            accepted: proto::Session {
                host: shared.info(),
                profile,
                width,
                height,
                fps,
                encoder,
                audio: audio.is_some(),
            },
            deadline,
            pipes: (video_pipe, audio),
            cancelled,
            injector,
            relock,
            pointer,
            gamepad_features,
            rumble,
        };
        let input_ready = tokio::select! {
            result = tokio::time::timeout_at(deadline, input_ready) => result,
            _ = &mut closed => {
                desktop.stop(shared).await;
                return Startup::Closed;
            }
        };
        let issue = match input_ready {
            Ok(Ok(Ok(()))) => None,
            Ok(Ok(Err(e))) => Some(e),
            _ => Some("keyboard and mouse initialization timed out".into()),
        };
        if let Some(issue) = issue {
            desktop.stop(shared).await;
            return Startup::Refused(issue);
        }
        log::info!(
            "streaming {width}x{height} at up to {fps} fps with {}",
            desktop.accepted.encoder
        );
        Startup::Ready(Box::new(desktop))
    }

    /// Stops capture and waits for the injector to release held keys.
    /// Hands `relock` to `shared` when another viewer is taking over so the
    /// desktop stays unlocked across the handoff.
    async fn stop(self, shared: &Shared) {
        let Desktop {
            video,
            pipes,
            cancelled,
            input,
            injector,
            relock,
            pointer,
            ..
        } = self;
        cancelled.store(true, Ordering::Release);
        drop(input);
        let relock = if shared.takeover_waiting() {
            shared.stash_relock(relock);
            None
        } else {
            relock
        };
        let _ = tokio::task::spawn_blocking(move || {
            drop(video);
            drop(pointer);
            drop(pipes);
            let _ = injector.join();
            drop(relock);
        })
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn session(
    conn: &quinn::Connection,
    clock: Instant,
    mut ctl_send: quinn::SendStream,
    mut ctl_recv: quinn::RecvStream,
    encoder_settings: media::EncoderSettings,
    direct_lan: bool,
    viewer: proto::Viewer,
    timings: bool,
    shared: &Shared,
    device: &str,
) -> Result<()> {
    let audio_ready = Arc::new(AtomicBool::new(false));
    let audio: AudioOut = {
        let conn = conn.clone();
        let ready = audio_ready.clone();
        // Lost audio packets are concealed by the decoder, so unreliable
        // datagrams are the right fit. Wait until Accepted is sent so startup
        // packets don't pile up in the viewer's receive buffer before playback.
        Box::new(move |ts, opus| {
            if ready.load(Ordering::Acquire) {
                let _ = conn.send_datagram(proto::encode_audio(ts, opus));
            }
        })
    };
    let closed = async {
        conn.closed().await;
    };
    let mut desktop =
        match Desktop::start(shared, clock, encoder_settings, viewer, audio, closed).await {
            Startup::Ready(desktop) => *desktop,
            Startup::Refused(why) => return reply(&mut ctl_send, Reply::Refused(why)).await,
            Startup::Closed => return Ok(()),
        };
    let result = async {
        let accepted = Reply::Accepted(desktop.accepted.clone());
        tokio::time::timeout_at(
            desktop.deadline + Duration::from_secs(1),
            proto::write_msg_with(
                &mut ctl_send,
                &accepted,
                &(
                    transfer::FEATURES,
                    proto::InputFeatures { text: true },
                    proto::MediaFeatures { timings },
                    desktop.gamepad_features,
                ),
            ),
        )
        .await??;
        audio_ready.store(true, Ordering::Release);

        let Desktop {
            video,
            keyframes,
            input,
            failures,
            pointer,
            rumble,
            ..
        } = &mut desktop;
        let mut shapes_out = match pointer {
            Some(_) => {
                log::info!("the viewer draws the pointer");
                Some(framelink::open_pointer(conn).await?)
            }
            None => None,
        };
        let capture = pointer.as_ref().map(|p| p.capture.clone());
        let writer = video.stream(conn, timings, direct_lan);

        let control = async {
            // An older viewer drops the reply half once it has read Accepted.
            let _ = proto::write_msg(&mut ctl_send, &proto::HostControl::ClipboardAvailable).await;
            while let Some(msg) = proto::read_msg::<ClientControl>(&mut ctl_recv).await? {
                match msg {
                    ClientControl::RequestKeyframe => keyframes.request(),
                    ClientControl::EnableClipboard => {
                        let result = match clipboard::Sync::start(clipboard::Side::Host) {
                            Ok(mut clipboard) => {
                                clipboard.exchange(&mut ctl_send, &mut ctl_recv).await
                            }
                            Err(e) => Err(e.into()),
                        };
                        if let Err(e) = result {
                            log::debug!("clipboard sync ended: {e:#}");
                        }
                        let _ = ctl_send.finish();
                        let _ = ctl_recv.stop(0u32.into());
                        break;
                    }
                }
            }
            // The client closed its control stream; keep the session going.
            std::future::pending::<()>().await;
            anyhow::Ok(())
        };

        let shapes = async {
            let (Some(pointer), Some(out)) = (pointer.as_mut(), shapes_out.as_mut()) else {
                return std::future::pending().await;
            };
            let mut sent = HashSet::new();
            while let Some(shape) = pointer.shapes.recv().await {
                let msg = if sent.insert(shape.id) {
                    proto::Cursor::Shape {
                        id: shape.id,
                        width: shape.width,
                        height: shape.height,
                        hot_x: shape.hot_x,
                        hot_y: shape.hot_y,
                        rgba: shape.rgba,
                    }
                } else {
                    proto::Cursor::Show { id: shape.id }
                };
                proto::write_msg(out, &msg).await?;
            }
            // The X connection closed; the session ends some other way.
            std::future::pending::<()>().await;
            anyhow::Ok(())
        };

        let input = async {
            let mut recv = conn.accept_uni().await?;
            while let Some(msg) = proto::read_msg::<Input>(&mut recv).await? {
                if let Input::DrawPointer { on } = msg {
                    log::debug!("the viewer asked for the pointer in the video: {on}");
                    if let Some(capture) = &capture {
                        capture.set_property("show-pointer", on);
                    }
                    continue;
                }
                if input.send(msg).await.is_err() {
                    bail!("input injection stopped");
                }
            }
            anyhow::Ok(())
        };

        let rumble_out = async {
            let Some(first) = rumble.recv().await else {
                std::future::pending::<()>().await;
                return anyhow::Ok(());
            };
            let mut out = framelink::open_gamepad_rumble(conn).await?;
            proto::write_msg(&mut out, &first).await?;
            while let Some(msg) = rumble.recv().await {
                proto::write_msg(&mut out, &msg).await?;
            }
            std::future::pending::<()>().await;
            anyhow::Ok(())
        };

        let result = tokio::select! {
            reason = conn.closed() => {
                log::debug!("connection closed: {reason}");
                Ok(())
            }
            r = writer => r.context("sending video"),
            r = shapes => r.context("sending pointer shapes"),
            r = rumble_out => r.context("sending controller rumble"),
            r = control => r.context("control stream"),
            r = input => r.context("receiving input"),
            // Files dropped on the viewer's window. Returns once the connection closes.
            () = transfer::receive_all(conn.clone(), device.to_owned(), None) => Ok(()),
            e = failures.next() => Err(e),
        };
        // A client hanging up shows up first as a failed read on some stream.
        match (result, conn.close_reason()) {
            (
                Err(_),
                Some(
                    quinn::ConnectionError::ApplicationClosed(_)
                    | quinn::ConnectionError::LocallyClosed,
                ),
            ) => Ok(()),
            (r, _) => r,
        }
    }
    .await;
    desktop.stop(shared).await;
    result
}

/// Platform input injector. On Linux X11, hot-path mouse/key/button events go
/// straight over a persistent `x11rb` XTEST connection with batched `flush()`
/// (avoiding `enigo`'s per-event `list_input_devices()` + `sync()` round trips),
/// while `Input::Text` still uses `enigo`.
#[cfg(target_os = "linux")]
struct Injector {
    conn: x11rb::rust_connection::RustConnection,
    enigo: Option<Enigo>,
}

#[cfg(target_os = "linux")]
impl Injector {
    fn new() -> Result<Self, String> {
        use x11rb::protocol::xtest::ConnectionExt as _;
        let (conn, _) = x11rb::connect(None).map_err(|e| {
            format!("cannot control the desktop's keyboard and mouse; check input permissions: {e}")
        })?;
        conn.xtest_get_version(2, 1)
            .map_err(|e| format!("X11 XTEST extension unavailable: {e}"))?
            .reply()
            .map_err(|e| format!("X11 XTEST extension unavailable: {e}"))?;
        Ok(Self { conn, enigo: None })
    }

    fn move_abs(&mut self, x: f32, y: f32, screen: (u32, u32)) -> Result<(), ()> {
        use x11rb::protocol::xproto::MOTION_NOTIFY_EVENT;
        use x11rb::protocol::xtest::ConnectionExt as _;
        let w = screen.0.max(1) as f32;
        let h = screen.1.max(1) as f32;
        let px = (x.clamp(0.0, 1.0) * (w - 1.0)).round() as i32;
        let py = (y.clamp(0.0, 1.0) * (h - 1.0)).round() as i32;
        let x = px.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let y = py.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        self.conn
            .xtest_fake_input(
                MOTION_NOTIFY_EVENT,
                0,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                x,
                y,
                0,
            )
            .map_err(|_| ())?;
        Ok(())
    }

    fn move_rel(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        use x11rb::protocol::xproto::MOTION_NOTIFY_EVENT;
        use x11rb::protocol::xtest::ConnectionExt as _;
        let x = dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let y = dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        self.conn
            .xtest_fake_input(
                MOTION_NOTIFY_EVENT,
                1,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                x,
                y,
                0,
            )
            .map_err(|_| ())?;
        Ok(())
    }

    fn button(&mut self, button: MouseButton, down: bool) -> Result<(), ()> {
        use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT};
        use x11rb::protocol::xtest::ConnectionExt as _;
        let type_ = if down {
            BUTTON_PRESS_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        let detail = match button {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 3,
            MouseButton::Back => 8,
            MouseButton::Forward => 9,
        };
        self.conn
            .xtest_fake_input(type_, detail, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
            .map_err(|_| ())?;
        Ok(())
    }

    fn scroll(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT};
        use x11rb::protocol::xtest::ConnectionExt as _;
        let click = |detail: u8, count: i32| -> Result<(), ()> {
            for _ in 0..count.unsigned_abs().min(64) {
                self.conn
                    .xtest_fake_input(
                        BUTTON_PRESS_EVENT,
                        detail,
                        x11rb::CURRENT_TIME,
                        x11rb::NONE,
                        0,
                        0,
                        0,
                    )
                    .map_err(|_| ())?;
                self.conn
                    .xtest_fake_input(
                        BUTTON_RELEASE_EVENT,
                        detail,
                        x11rb::CURRENT_TIME,
                        x11rb::NONE,
                        0,
                        0,
                        0,
                    )
                    .map_err(|_| ())?;
            }
            Ok(())
        };
        if dy != 0 {
            click(if dy > 0 { 5 } else { 4 }, dy)?;
        }
        if dx != 0 {
            click(if dx > 0 { 7 } else { 6 }, dx)?;
        }
        Ok(())
    }

    fn key(&mut self, raw: u16, down: bool) -> Result<(), ()> {
        use x11rb::protocol::xproto::{KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
        use x11rb::protocol::xtest::ConnectionExt as _;
        let detail = u8::try_from(raw).map_err(|_| ())?;
        let type_ = if down {
            KEY_PRESS_EVENT
        } else {
            KEY_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(type_, detail, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
            .map_err(|_| ())?;
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<(), ()> {
        let _ = self.flush();
        let enigo = match &mut self.enigo {
            Some(enigo) => enigo,
            None => {
                let settings = enigo::Settings {
                    linux_delay: 0,
                    ..Default::default()
                };
                let created = Enigo::new(&settings).map_err(|_| ())?;
                self.enigo.insert(created)
            }
        };
        enigo.text(text).map_err(|_| ())
    }

    fn flush(&mut self) -> Result<(), ()> {
        use x11rb::connection::Connection as _;
        self.conn.flush().map_err(|_| ())?;
        while self.conn.poll_for_event().ok().flatten().is_some() {}
        Ok(())
    }
}

/// Windows input injector using batched `SendInput` for hot-path mouse,
/// scroll, button and scancode key events, keeping `enigo` only for
/// `Input::Text`. Sending raw `MOUSEEVENTF_MOVE` (without `MOUSEEVENTF_ABSOLUTE`)
/// delivers true relative deltas to 3D/FPS games; `enigo`'s default converts
/// relative moves into absolute coordinates, which breaks cursor-locked aiming.
#[cfg(windows)]
struct Injector {
    pending: Vec<windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT>,
    enigo: Option<Enigo>,
}

#[cfg(windows)]
impl Injector {
    fn new() -> Result<Self, String> {
        Ok(Self {
            pending: Vec::with_capacity(16),
            enigo: None,
        })
    }

    fn push_mouse(
        &mut self,
        dx: i32,
        dy: i32,
        mouse_data: u32,
        flags: windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
    ) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_MOUSE, MOUSEINPUT,
        };
        self.pending.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }

    fn move_abs(&mut self, x: f32, y: f32, _screen: (u32, u32)) -> Result<(), ()> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
        };
        let dx = (x.clamp(0.0, 1.0) * 65535.0).round() as i32;
        let dy = (y.clamp(0.0, 1.0) * 65535.0).round() as i32;
        self.push_mouse(dx, dy, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE);
        Ok(())
    }

    fn move_rel(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_MOVE;
        self.push_mouse(dx, dy, 0, MOUSEEVENTF_MOVE);
        Ok(())
    }

    fn button(&mut self, button: MouseButton, down: bool) -> Result<(), ()> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
            MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{XBUTTON1, XBUTTON2};
        let (flags, data) = match (button, down) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON1)),
            (MouseButton::Back, false) => (MOUSEEVENTF_XUP, u32::from(XBUTTON1)),
            (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON2)),
            (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, u32::from(XBUTTON2)),
        };
        self.push_mouse(0, 0, data, flags);
        Ok(())
    }

    fn scroll(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::WHEEL_DELTA;
        if dy != 0 {
            let delta = (-dy).saturating_mul(WHEEL_DELTA as i32) as u32;
            self.push_mouse(0, 0, delta, MOUSEEVENTF_WHEEL);
        }
        if dx != 0 {
            let delta = dx.saturating_mul(WHEEL_DELTA as i32) as u32;
            self.push_mouse(0, 0, delta, MOUSEEVENTF_HWHEEL);
        }
        Ok(())
    }

    fn key(&mut self, raw: u16, down: bool) -> Result<(), ()> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
            KEYEVENTF_SCANCODE,
        };
        let extended = matches!(raw & 0xFF00, 0xE000 | 0xE100);
        let mut flags = KEYEVENTF_SCANCODE;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        self.pending.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: 0,
                    wScan: raw & 0x00FF,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<(), ()> {
        let _ = self.flush();
        let enigo = match &mut self.enigo {
            Some(enigo) => enigo,
            None => {
                let created = Enigo::new(&enigo::Settings::default()).map_err(|_| ())?;
                self.enigo.insert(created)
            }
        };
        enigo.text(text).map_err(|_| ())
    }

    fn flush(&mut self) -> Result<(), ()> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{INPUT, SendInput};
        if self.pending.is_empty() {
            return Ok(());
        }
        let count = u32::try_from(self.pending.len()).map_err(|_| ())?;
        // SAFETY: `pending` holds `count` valid `INPUT` records for the call.
        let sent = unsafe {
            SendInput(
                count,
                self.pending.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        self.pending.clear();
        if sent == count { Ok(()) } else { Err(()) }
    }
}

/// Maps a normalized `[0.0, 1.0]` pointer position into macOS Quartz global
/// display coordinates (logical points rather than Retina backing pixels).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_abs_point(
    x: f32,
    y: f32,
    origin_x: f64,
    origin_y: f64,
    width: f64,
    height: f64,
) -> (f64, f64) {
    let w = width.max(1.0);
    let h = height.max(1.0);
    let px = origin_x + f64::from(x.clamp(0.0, 1.0)) * (w - 1.0);
    let py = origin_y + f64::from(y.clamp(0.0, 1.0)) * (h - 1.0);
    (px.round(), py.round())
}

/// Tracks macOS `CGEventFlags` from injected virtual keycodes, preserving
/// left/right modifier bits independently so releasing one Shift/Ctrl/Alt/Cmd
/// while the other side is still held keeps the modifier active.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Default)]
struct MacModifierFlags {
    device_bits: u64,
    fn_held: bool,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl MacModifierFlags {
    const NON_COALESCED: u64 = 0x0000_0100;
    const HID_MARKER: u64 = 0x2000_0000;

    // Device-independent modifier flags (IOKit IOLLEvent.h / CGEventFlags).
    const ALPHA_SHIFT: u64 = 0x0001_0000;
    const SHIFT: u64 = 0x0002_0000;
    const CONTROL: u64 = 0x0004_0000;
    const ALTERNATE: u64 = 0x0008_0000;
    const COMMAND: u64 = 0x0010_0000;
    const NUMERIC_PAD: u64 = 0x0020_0000;
    const HELP: u64 = 0x0040_0000;
    const SECONDARY_FN: u64 = 0x0080_0000;

    // Device-dependent left/right modifier bits (IOKit IOLLEvent.h).
    const L_CONTROL: u64 = 0x0000_0001;
    const L_SHIFT: u64 = 0x0000_0002;
    const R_SHIFT: u64 = 0x0000_0004;
    const L_COMMAND: u64 = 0x0000_0008;
    const R_COMMAND: u64 = 0x0000_0010;
    const L_ALT: u64 = 0x0000_0020;
    const R_ALT: u64 = 0x0000_0040;
    const ALPHA_SHIFT_STATELESS: u64 = 0x0000_0080;
    const R_CONTROL: u64 = 0x0000_2000;

    // macOS virtual keycodes (Carbon HIToolbox Events.h).
    const VK_RIGHT_COMMAND: u16 = 0x36;
    const VK_COMMAND: u16 = 0x37;
    const VK_SHIFT: u16 = 0x38;
    const VK_CAPS_LOCK: u16 = 0x39;
    const VK_OPTION: u16 = 0x3A;
    const VK_CONTROL: u16 = 0x3B;
    const VK_RIGHT_SHIFT: u16 = 0x3C;
    const VK_RIGHT_OPTION: u16 = 0x3D;
    const VK_RIGHT_CONTROL: u16 = 0x3E;
    const VK_FUNCTION: u16 = 0x3F;

    fn flags(&self) -> u64 {
        let mut out = Self::NON_COALESCED | Self::HID_MARKER | self.device_bits;
        if self.device_bits & Self::ALPHA_SHIFT_STATELESS != 0 {
            out |= Self::ALPHA_SHIFT;
        }
        if self.device_bits & (Self::L_SHIFT | Self::R_SHIFT) != 0 {
            out |= Self::SHIFT;
        }
        if self.device_bits & (Self::L_CONTROL | Self::R_CONTROL) != 0 {
            out |= Self::CONTROL;
        }
        if self.device_bits & (Self::L_ALT | Self::R_ALT) != 0 {
            out |= Self::ALTERNATE;
        }
        if self.device_bits & (Self::L_COMMAND | Self::R_COMMAND) != 0 {
            out |= Self::COMMAND;
        }
        if self.fn_held {
            out |= Self::SECONDARY_FN;
        }
        out
    }

    fn is_modifier(keycode: u16) -> bool {
        matches!(
            keycode,
            Self::VK_COMMAND
                | Self::VK_RIGHT_COMMAND
                | Self::VK_SHIFT
                | Self::VK_RIGHT_SHIFT
                | Self::VK_OPTION
                | Self::VK_RIGHT_OPTION
                | Self::VK_CONTROL
                | Self::VK_RIGHT_CONTROL
                | Self::VK_CAPS_LOCK
                | Self::VK_FUNCTION
        )
    }

    fn update(&mut self, keycode: u16, down: bool) -> u64 {
        let set_bit = |bits: &mut u64, mask: u64| {
            if down {
                *bits |= mask;
            } else {
                *bits &= !mask;
            }
        };
        match keycode {
            Self::VK_COMMAND => set_bit(&mut self.device_bits, Self::L_COMMAND),
            Self::VK_RIGHT_COMMAND => set_bit(&mut self.device_bits, Self::R_COMMAND),
            Self::VK_SHIFT => set_bit(&mut self.device_bits, Self::L_SHIFT),
            Self::VK_RIGHT_SHIFT => set_bit(&mut self.device_bits, Self::R_SHIFT),
            Self::VK_OPTION => set_bit(&mut self.device_bits, Self::L_ALT),
            Self::VK_RIGHT_OPTION => set_bit(&mut self.device_bits, Self::R_ALT),
            Self::VK_CONTROL => set_bit(&mut self.device_bits, Self::L_CONTROL),
            Self::VK_RIGHT_CONTROL => set_bit(&mut self.device_bits, Self::R_CONTROL),
            Self::VK_CAPS_LOCK if down => self.device_bits ^= Self::ALPHA_SHIFT_STATELESS,
            Self::VK_FUNCTION => self.fn_held = down,
            _ => {}
        }
        self.flags() | Self::transient_key_flags(keycode)
    }

    /// Flags macOS attaches to keypad, navigation, and function key events
    /// without mutating persistent modifier state.
    fn transient_key_flags(keycode: u16) -> u64 {
        match keycode {
            // Keypad keys.
            0x41 | 0x43 | 0x45 | 0x4B | 0x4C | 0x4E | 0x51..=0x59 | 0x5B..=0x5C => {
                Self::NUMERIC_PAD
            }
            // Help key.
            0x72 => Self::SECONDARY_FN | Self::HELP,
            // Arrow keys carry both SecondaryFn and NumericPad on macOS.
            0x7B..=0x7E => Self::SECONDARY_FN | Self::NUMERIC_PAD,
            // Function keys and Home/PageUp/ForwardDelete/End/PageDown.
            0x40
            | 0x47
            | 0x4F
            | 0x50
            | 0x5A
            | 0x60..=0x65
            | 0x67
            | 0x69..=0x6B
            | 0x6D
            | 0x6F
            | 0x71
            | 0x73..=0x7A => Self::SECONDARY_FN,
            _ => 0,
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
enum MacTextPiece {
    Tab,
    Return,
    Utf16(Vec<u16>),
}

/// Splits text for macOS `CGEventKeyboardSetUnicodeString`, which truncates
/// payloads past 20 UTF-16 code units and drops leading control characters.
/// Never splits a UTF-16 surrogate pair across chunks.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_text_pieces(text: &str) -> Vec<MacTextPiece> {
    const MAX_UTF16_UNITS: usize = 20;
    let mut pieces = Vec::new();
    let mut chunk: Vec<u16> = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\t' => {
                if !chunk.is_empty() {
                    pieces.push(MacTextPiece::Utf16(std::mem::take(&mut chunk)));
                }
                pieces.push(MacTextPiece::Tab);
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if !chunk.is_empty() {
                    pieces.push(MacTextPiece::Utf16(std::mem::take(&mut chunk)));
                }
                pieces.push(MacTextPiece::Return);
            }
            '\n' => {
                if !chunk.is_empty() {
                    pieces.push(MacTextPiece::Utf16(std::mem::take(&mut chunk)));
                }
                pieces.push(MacTextPiece::Return);
            }
            c => {
                let mut buf = [0u16; 2];
                let units = c.encode_utf16(&mut buf);
                if chunk.len() + units.len() > MAX_UTF16_UNITS {
                    pieces.push(MacTextPiece::Utf16(std::mem::take(&mut chunk)));
                }
                chunk.extend_from_slice(units);
            }
        }
    }
    if !chunk.is_empty() {
        pieces.push(MacTextPiece::Utf16(chunk));
    }
    pieces
}

/// macOS input injector posting directly through CoreGraphics `CGEvent`.
///
/// Avoiding `enigo` on macOS removes its accumulated `20 ms`/event `Drop` sleep
/// (which stalled session teardown and takeovers), queries logical Quartz point
/// bounds instead of Retina video pixel dimensions, and avoids calling AppKit's
/// `NSEvent` methods from this background thread.
/// Clamps `(x, y)` to the active macOS display layout. If the target lies
/// inside any active display rect it is preserved as-is; otherwise it is
/// clamped to the display containing `(cur_x, cur_y)` (or the first display).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_clamp_point(
    x: f64,
    y: f64,
    cur_x: f64,
    cur_y: f64,
    displays: &[(f64, f64, f64, f64)],
) -> (f64, f64) {
    let contains = |(ox, oy, w, h): (f64, f64, f64, f64), px: f64, py: f64| {
        let max_x = ox + (w - 1.0).max(0.0);
        let max_y = oy + (h - 1.0).max(0.0);
        px >= ox && px <= max_x && py >= oy && py <= max_y
    };
    if displays.iter().copied().any(|r| contains(r, x, y)) {
        return (x, y);
    }
    let rect = displays
        .iter()
        .copied()
        .find(|&r| contains(r, cur_x, cur_y))
        .or_else(|| displays.first().copied())
        .unwrap_or((0.0, 0.0, 1.0, 1.0));
    let (ox, oy, w, h) = rect;
    let max_x = ox + (w - 1.0).max(0.0);
    let max_y = oy + (h - 1.0).max(0.0);
    (x.clamp(ox, max_x), y.clamp(oy, max_y))
}

#[cfg(target_os = "macos")]
struct Injector {
    source: core_graphics::event_source::CGEventSource,
    flags: MacModifierFlags,
    pressed: u8,
    cursor: Option<(core_graphics::display::CGPoint, Instant)>,
    clicks: [(i64, Option<(Instant, f64, f64)>); 5],
}

#[cfg(target_os = "macos")]
impl Injector {
    const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(500);
    const DOUBLE_CLICK_SLOP_PT: f64 = 4.0;
    const CURSOR_CACHE_WINDOW: Duration = Duration::from_millis(50);

    fn new() -> Result<Self, String> {
        #[link(name = "ApplicationServices", kind = "framework")]
        unsafe extern "C" {
            fn AXIsProcessTrusted() -> bool;
        }
        // SAFETY: `AXIsProcessTrusted` takes no arguments and is safe from any thread.
        if !unsafe { AXIsProcessTrusted() } {
            return Err(
                "cannot control the desktop's keyboard and mouse; grant Accessibility permission in System Settings"
                    .into(),
            );
        }
        let source = core_graphics::event_source::CGEventSource::new(
            core_graphics::event_source::CGEventSourceStateID::Private,
        )
        .map_err(|_| "cannot create macOS CoreGraphics event source".to_string())?;
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventSourceFlagsState(state_id: i32) -> u64;
        }
        const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
        let mut flags = MacModifierFlags::default();
        // SAFETY: `CGEventSourceFlagsState` is a pure query of current HID flags.
        let hid_flags =
            unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE) };
        if hid_flags & MacModifierFlags::ALPHA_SHIFT != 0 {
            flags.device_bits |= MacModifierFlags::ALPHA_SHIFT_STATELESS;
        }
        Ok(Self {
            source,
            flags,
            pressed: 0,
            cursor: None,
            clicks: [(0, None); 5],
        })
    }

    fn button_index(button: MouseButton) -> usize {
        match button {
            MouseButton::Left => 0,
            MouseButton::Right => 1,
            MouseButton::Middle => 2,
            MouseButton::Back => 3,
            MouseButton::Forward => 4,
        }
    }

    fn current_cursor(&self) -> core_graphics::display::CGPoint {
        // Prefer our recently posted cursor position so rapid [MouseAbs, Button]
        // batches don't read stale coordinates before WindowServer processes the move.
        if let Some((pos, at)) = self.cursor
            && at.elapsed() < Self::CURSOR_CACHE_WINDOW
        {
            return pos;
        }
        if let Ok(event) = core_graphics::event::CGEvent::new(self.source.clone()) {
            return event.location();
        }
        self.cursor
            .map(|(pos, _)| pos)
            .unwrap_or_else(|| core_graphics::display::CGPoint::new(0.0, 0.0))
    }

    fn motion_event_kind(
        &self,
    ) -> (
        core_graphics::event::CGEventType,
        core_graphics::event::CGMouseButton,
        Option<i64>,
    ) {
        use core_graphics::event::{CGEventType, CGMouseButton};
        if self.pressed & (1 << 0) != 0 {
            (CGEventType::LeftMouseDragged, CGMouseButton::Left, None)
        } else if self.pressed & (1 << 1) != 0 {
            (CGEventType::RightMouseDragged, CGMouseButton::Right, None)
        } else if self.pressed & (1 << 2) != 0 {
            (
                CGEventType::OtherMouseDragged,
                CGMouseButton::Center,
                Some(2),
            )
        } else if self.pressed & (1 << 3) != 0 {
            (
                CGEventType::OtherMouseDragged,
                CGMouseButton::Center,
                Some(3),
            )
        } else if self.pressed & (1 << 4) != 0 {
            (
                CGEventType::OtherMouseDragged,
                CGMouseButton::Center,
                Some(4),
            )
        } else {
            (CGEventType::MouseMoved, CGMouseButton::Left, None)
        }
    }

    fn post_motion(
        &mut self,
        dest: core_graphics::display::CGPoint,
        dx: i64,
        dy: i64,
    ) -> Result<(), ()> {
        use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, EventField};
        let (event_type, button, button_number) = self.motion_event_kind();
        let event = CGEvent::new_mouse_event(self.source.clone(), event_type, dest, button)?;
        if let Some(number) = button_number {
            event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, number);
        }
        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, dx);
        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, dy);
        event.set_flags(CGEventFlags::from_bits_retain(self.flags.flags()));
        event.post(CGEventTapLocation::HID);
        self.cursor = Some((dest, Instant::now()));
        Ok(())
    }

    fn move_abs(&mut self, x: f32, y: f32, _screen: (u32, u32)) -> Result<(), ()> {
        use core_graphics::display::{CGDisplay, CGPoint};
        let bounds = CGDisplay::main().bounds();
        let (px, py) = macos_abs_point(
            x,
            y,
            bounds.origin.x,
            bounds.origin.y,
            bounds.size.width,
            bounds.size.height,
        );
        let cur = self.current_cursor();
        let dest = CGPoint::new(px, py);
        let dx = (dest.x - cur.x).round() as i64;
        let dy = (dest.y - cur.y).round() as i64;
        self.post_motion(dest, dx, dy)
    }

    fn move_rel(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        use core_graphics::display::{CGDisplay, CGPoint};
        let cur = self.current_cursor();
        let rects: Vec<(f64, f64, f64, f64)> = CGDisplay::active_displays()
            .ok()
            .filter(|ids| !ids.is_empty())
            .unwrap_or_else(|| vec![CGDisplay::main().id])
            .into_iter()
            .map(|id| {
                let b = CGDisplay::new(id).bounds();
                (b.origin.x, b.origin.y, b.size.width, b.size.height)
            })
            .collect();
        let (px, py) = macos_clamp_point(
            cur.x + f64::from(dx),
            cur.y + f64::from(dy),
            cur.x,
            cur.y,
            &rects,
        );
        let dest = CGPoint::new(px, py);
        self.post_motion(dest, i64::from(dx), i64::from(dy))
    }

    fn button(&mut self, button: MouseButton, down: bool) -> Result<(), ()> {
        use core_graphics::event::{
            CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
        };
        let idx = Self::button_index(button);
        if down {
            self.pressed |= 1 << idx;
        } else {
            self.pressed &= !(1 << idx);
        }
        let pos = self.current_cursor();
        let click_state = if down {
            let now = Instant::now();
            let (count, last) = &mut self.clicks[idx];
            let consecutive = last.is_some_and(|(at, lx, ly)| {
                now.saturating_duration_since(at) < Self::DOUBLE_CLICK_WINDOW
                    && (pos.x - lx).abs() <= Self::DOUBLE_CLICK_SLOP_PT
                    && (pos.y - ly).abs() <= Self::DOUBLE_CLICK_SLOP_PT
            });
            *count = if consecutive { *count + 1 } else { 1 };
            *last = Some((now, pos.x, pos.y));
            *count
        } else {
            self.clicks[idx].0.max(1)
        };
        let (event_type, cg_button, button_number) = match (button, down) {
            (MouseButton::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left, None),
            (MouseButton::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left, None),
            (MouseButton::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right, None),
            (MouseButton::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right, None),
            (MouseButton::Middle, true) => {
                (CGEventType::OtherMouseDown, CGMouseButton::Center, Some(2))
            }
            (MouseButton::Middle, false) => {
                (CGEventType::OtherMouseUp, CGMouseButton::Center, Some(2))
            }
            (MouseButton::Back, true) => {
                (CGEventType::OtherMouseDown, CGMouseButton::Center, Some(3))
            }
            (MouseButton::Back, false) => {
                (CGEventType::OtherMouseUp, CGMouseButton::Center, Some(3))
            }
            (MouseButton::Forward, true) => {
                (CGEventType::OtherMouseDown, CGMouseButton::Center, Some(4))
            }
            (MouseButton::Forward, false) => {
                (CGEventType::OtherMouseUp, CGMouseButton::Center, Some(4))
            }
        };
        let event = CGEvent::new_mouse_event(self.source.clone(), event_type, pos, cg_button)?;
        if let Some(number) = button_number {
            event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, number);
        }
        event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
        event.set_flags(CGEventFlags::from_bits_retain(self.flags.flags()));
        event.post(CGEventTapLocation::HID);
        self.cursor = Some((pos, Instant::now()));
        Ok(())
    }

    fn scroll(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, ScrollEventUnit};
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let wheel_count = if dx != 0 { 2 } else { 1 };
        let event = CGEvent::new_scroll_event(
            self.source.clone(),
            ScrollEventUnit::LINE,
            wheel_count,
            dy.saturating_neg(),
            dx.saturating_neg(),
            0,
        )?;
        event.set_flags(CGEventFlags::from_bits_retain(self.flags.flags()));
        event.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn key(&mut self, raw: u16, down: bool) -> Result<(), ()> {
        use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, CGEventType};
        let flags = self.flags.update(raw, down);
        let event = CGEvent::new_keyboard_event(self.source.clone(), raw, down)?;
        if MacModifierFlags::is_modifier(raw) {
            event.set_type(CGEventType::FlagsChanged);
        }
        event.set_flags(CGEventFlags::from_bits_retain(flags));
        event.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<(), ()> {
        use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, KeyCode};
        for piece in macos_text_pieces(text) {
            match piece {
                MacTextPiece::Tab => {
                    self.key(KeyCode::TAB, true)?;
                    self.key(KeyCode::TAB, false)?;
                }
                MacTextPiece::Return => {
                    self.key(KeyCode::RETURN, true)?;
                    self.key(KeyCode::RETURN, false)?;
                }
                MacTextPiece::Utf16(units) => {
                    let down = CGEvent::new_keyboard_event(self.source.clone(), 0, true)?;
                    down.set_string_from_utf16_unchecked(&units);
                    down.set_flags(CGEventFlags::CGEventFlagNull);
                    down.post(CGEventTapLocation::HID);

                    let up = CGEvent::new_keyboard_event(self.source.clone(), 0, false)?;
                    up.set_flags(CGEventFlags::CGEventFlagNull);
                    up.post(CGEventTapLocation::HID);
                }
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
struct Injector {
    enigo: Enigo,
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
impl Injector {
    fn new() -> Result<Self, String> {
        let settings = enigo::Settings {
            linux_delay: 0,
            ..Default::default()
        };
        let enigo = Enigo::new(&settings).map_err(|e| {
            format!("cannot control the desktop's keyboard and mouse; check input permissions: {e}")
        })?;
        Ok(Self { enigo })
    }

    fn move_abs(&mut self, x: f32, y: f32, screen: (u32, u32)) -> Result<(), ()> {
        let w = screen.0.max(1) as f32;
        let h = screen.1.max(1) as f32;
        let px = (x.clamp(0.0, 1.0) * (w - 1.0)).round() as i32;
        let py = (y.clamp(0.0, 1.0) * (h - 1.0)).round() as i32;
        self.enigo
            .move_mouse(px, py, Coordinate::Abs)
            .map_err(|_| ())
    }

    fn move_rel(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        self.enigo
            .move_mouse(dx, dy, Coordinate::Rel)
            .map_err(|_| ())
    }

    fn button(&mut self, button: MouseButton, down: bool) -> Result<(), ()> {
        self.enigo
            .button(to_enigo_button(button), direction(down))
            .map_err(|_| ())
    }

    fn scroll(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        if dy != 0 {
            self.enigo.scroll(dy, Axis::Vertical).map_err(|_| ())?;
        }
        if dx != 0 {
            self.enigo.scroll(dx, Axis::Horizontal).map_err(|_| ())?;
        }
        Ok(())
    }

    fn key(&mut self, raw: u16, down: bool) -> Result<(), ()> {
        self.enigo.raw(raw, direction(down)).map_err(|_| ())
    }

    fn text(&mut self, text: &str) -> Result<(), ()> {
        self.enigo.text(text).map_err(|_| ())
    }

    fn flush(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

/// Replays the client's keyboard, mouse and game controllers on this computer.
fn inject(
    mut rx: mpsc::Receiver<Input>,
    rumble: mpsc::UnboundedSender<proto::GamepadRumble>,
    screen: Arc<AtomicU64>,
    ready: oneshot::Sender<Result<(), String>>,
    cancelled: Arc<AtomicBool>,
) {
    let mut injector = match Injector::new() {
        Ok(injector) => injector,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    if ready.send(Ok(())).is_err() {
        return;
    }
    let mut keys: HashSet<u16> = HashSet::new();
    let mut buttons: HashSet<MouseButton> = HashSet::new();
    let mut gamepads = gamepad::HostGamepads::new(rumble);

    while let Some(first) = rx.blocking_recv() {
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        let mut batch = vec![first];
        while let Ok(more) = rx.try_recv() {
            batch.push(more);
        }
        let current_screen = unpack_size(screen.load(Ordering::Relaxed));
        for msg in crate::client::merge_motion(batch) {
            let result = match msg {
                Input::MouseAbs { x, y } => injector.move_abs(x, y, current_screen),
                Input::MouseRel { dx, dy } => injector.move_rel(dx, dy),
                Input::Button { button, down } => {
                    if down {
                        buttons.insert(button)
                    } else {
                        buttons.remove(&button)
                    };
                    injector.button(button, down)
                }
                Input::Scroll { dx, dy } => injector.scroll(dx, dy),
                Input::Key { code, down } => match native_key(code) {
                    Some(raw) => {
                        if down {
                            keys.insert(raw)
                        } else {
                            keys.remove(&raw)
                        };
                        injector.key(raw, down)
                    }
                    None => {
                        log::debug!("no native mapping for an input key");
                        Ok(())
                    }
                },
                // Handled by the session, which owns the capture element.
                Input::DrawPointer { .. } => Ok(()),
                Input::Text { text } => injector.text(&text),
                Input::GamepadConnect { id } => {
                    gamepads.connect(id);
                    Ok(())
                }
                Input::GamepadDisconnect { id } => {
                    gamepads.disconnect(id);
                    Ok(())
                }
                Input::GamepadState { id, state } => {
                    gamepads.update(id, state);
                    Ok(())
                }
                Input::ReleaseAll => {
                    release(&mut injector, &mut keys, &mut buttons);
                    gamepads.release_all();
                    Ok(())
                }
            };
            if result.is_err() {
                log::debug!("input injection failed");
            }
        }
        if injector.flush().is_err() {
            log::debug!("input flush failed");
        }
    }
    release(&mut injector, &mut keys, &mut buttons);
    gamepads.release_all();
    let _ = injector.flush();
}

fn release(injector: &mut Injector, keys: &mut HashSet<u16>, buttons: &mut HashSet<MouseButton>) {
    for raw in keys.drain() {
        let _ = injector.key(raw, false);
    }
    for b in buttons.drain() {
        let _ = injector.button(b, false);
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn direction(down: bool) -> Direction {
    if down {
        Direction::Press
    } else {
        Direction::Release
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn to_enigo_button(b: MouseButton) -> enigo::Button {
    match b {
        MouseButton::Left => enigo::Button::Left,
        MouseButton::Right => enigo::Button::Right,
        MouseButton::Middle => enigo::Button::Middle,
        MouseButton::Back => enigo::Button::Back,
        MouseButton::Forward => enigo::Button::Forward,
    }
}

/// The key code this OS's input API expects for a physical key.
fn native_key(code: winit::keyboard::KeyCode) -> Option<u16> {
    use winit::platform::scancode::PhysicalKeyExtScancode;
    let scan = code.to_scancode()?;
    // winit gives Linux evdev codes; X11 key codes are those plus 8.
    let raw = if cfg!(target_os = "linux") {
        scan + 8
    } else {
        scan
    };
    u16::try_from(raw).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_keycodes() {
        use winit::keyboard::KeyCode;
        // X11 keycodes on a standard evdev keyboard.
        assert_eq!(native_key(KeyCode::Escape), Some(9));
        assert_eq!(native_key(KeyCode::KeyA), Some(38));
        assert_eq!(native_key(KeyCode::Enter), Some(36));
        assert_eq!(native_key(KeyCode::ArrowUp), Some(111));
    }

    #[test]
    fn macos_abs_point_maps_into_logical_display_bounds() {
        // 14" Retina display: 3024x1964 backing pixels, 1512x982 logical points.
        assert_eq!(
            macos_abs_point(0.0, 0.0, 0.0, 0.0, 1512.0, 982.0),
            (0.0, 0.0)
        );
        assert_eq!(
            macos_abs_point(1.0, 1.0, 0.0, 0.0, 1512.0, 982.0),
            (1511.0, 981.0)
        );
        assert_eq!(
            macos_abs_point(0.5, 0.5, 0.0, 0.0, 1512.0, 982.0),
            (756.0, 491.0)
        );
        // Clamps out-of-range inputs and preserves non-zero display origin.
        assert_eq!(
            macos_abs_point(-0.5, 1.5, 100.0, 20.0, 1440.0, 900.0),
            (100.0, 919.0)
        );
    }

    #[test]
    fn macos_modifier_flags_track_left_right_sides_and_transient_keys() {
        let mut flags = MacModifierFlags::default();
        // Holding both Shifts and releasing Left keeps Shift active.
        let both = flags.update(MacModifierFlags::VK_SHIFT, true);
        assert_ne!(both & MacModifierFlags::SHIFT, 0);
        let both = flags.update(MacModifierFlags::VK_RIGHT_SHIFT, true);
        assert_ne!(both & MacModifierFlags::L_SHIFT, 0);
        assert_ne!(both & MacModifierFlags::R_SHIFT, 0);

        let right_only = flags.update(MacModifierFlags::VK_SHIFT, false);
        assert_ne!(right_only & MacModifierFlags::SHIFT, 0);
        assert_eq!(right_only & MacModifierFlags::L_SHIFT, 0);
        assert_ne!(right_only & MacModifierFlags::R_SHIFT, 0);

        let none = flags.update(MacModifierFlags::VK_RIGHT_SHIFT, false);
        assert_eq!(none & MacModifierFlags::SHIFT, 0);

        // Arrow key carries SecondaryFn + NumericPad without sticking in persistent flags.
        let arrow = flags.update(0x7E, true);
        assert_ne!(arrow & MacModifierFlags::SECONDARY_FN, 0);
        assert_ne!(arrow & MacModifierFlags::NUMERIC_PAD, 0);
        assert_eq!(flags.flags() & MacModifierFlags::SECONDARY_FN, 0);
        assert_eq!(flags.flags() & MacModifierFlags::NUMERIC_PAD, 0);

        // Caps Lock toggles on key down only.
        let caps_on = flags.update(MacModifierFlags::VK_CAPS_LOCK, true);
        assert_ne!(caps_on & MacModifierFlags::ALPHA_SHIFT, 0);
        let still_on = flags.update(MacModifierFlags::VK_CAPS_LOCK, false);
        assert_ne!(still_on & MacModifierFlags::ALPHA_SHIFT, 0);
        let caps_off = flags.update(MacModifierFlags::VK_CAPS_LOCK, true);
        assert_eq!(caps_off & MacModifierFlags::ALPHA_SHIFT, 0);
    }

    #[test]
    fn macos_text_pieces_chunk_at_20_utf16_units_without_splitting_surrogates() {
        // 19 ASCII units + 1 emoji (2 UTF-16 units) must split before the emoji.
        let text = format!("{}😀\tline2\r\nline3\n", "a".repeat(19));
        let pieces = macos_text_pieces(&text);
        assert_eq!(
            pieces,
            vec![
                MacTextPiece::Utf16("a".repeat(19).encode_utf16().collect()),
                MacTextPiece::Utf16("😀".encode_utf16().collect()),
                MacTextPiece::Tab,
                MacTextPiece::Utf16("line2".encode_utf16().collect()),
                MacTextPiece::Return,
                MacTextPiece::Utf16("line3".encode_utf16().collect()),
                MacTextPiece::Return,
            ]
        );
    }

    #[test]
    fn sources_pick_their_admission_path() {
        let of = |s: &str| Source::of(s.parse().unwrap());
        for lan in ["192.168.1.6", "10.0.0.2", "172.20.1.1", "169.254.13.203"] {
            assert_eq!(of(lan), Source::Lan, "{lan}");
        }
        for tailnet in ["100.64.0.10", "100.127.255.255", "fd7a:115c:a1e0::1"] {
            assert_eq!(of(tailnet), Source::Tailnet, "{tailnet}");
        }
        // IPv4-mapped addresses count as their IPv4 address.
        assert_eq!(of("::ffff:192.168.1.6"), Source::Lan);
        assert_eq!(of("::ffff:100.64.0.10"), Source::Tailnet);
        for other in ["8.8.8.8", "127.0.0.1", "100.128.0.1", "169.254.0.5", "::1"] {
            assert_eq!(of(other), Source::Other, "{other}");
        }
    }

    fn test_shared() -> Arc<Shared> {
        let lan = Arc::new(lan::saved::HostKeys::ephemeral());
        let lan_server_config = net::lan_server_config(lan.certificate()).unwrap();
        Arc::new(Shared {
            port: proto::DEFAULT_PORT,
            tailnet: Mutex::new(Err("test".into())),
            slot: watch::channel(None).0,
            in_session: watch::channel(false).0,
            takeover_waiters: AtomicUsize::new(0),
            relock: Arc::new(Mutex::new(None)),
            encoder: None,
            state: watch::channel(hosting::State::Starting).0,
            program: None,
            tickets: Default::default(),
            lan,
            lan_server_config,
            authorized: tailnet::Authorized::default(),
            shutdown: Arc::new(tokio::sync::Notify::new()),
        })
    }

    async fn loopback_pair(
        server: &quinn::Endpoint,
        client: &quinn::Endpoint,
    ) -> Result<(quinn::Connection, quinn::Connection)> {
        let addr = server.local_addr()?;
        let accept = tokio::spawn({
            let server = server.clone();
            async move { anyhow::Ok(server.accept().await.context("no client")?.await?) }
        });
        let viewer = crate::client::open(client, addr).await?;
        let host = accept.await??;
        Ok((host, viewer))
    }

    #[tokio::test]
    async fn takeover_closes_previous_viewer_and_claims_slot() -> Result<()> {
        let (server, _) = net::test_server("127.0.0.1:0".parse()?)?;
        let client = net::client()?;
        let shared = test_shared();

        let (host_a, viewer_a) = loopback_pair(&server, &client).await?;
        let (host_b, _viewer_b) = loopback_pair(&server, &client).await?;

        let guard_a = shared.claim("alpha", &host_a).expect("slot free");
        let releaser = async move {
            let _ = host_a.closed().await;
            drop(guard_a);
        };
        let ((), outcome) = tokio::join!(
            releaser,
            shared.take_over_within("beta", &host_b, Duration::from_secs(2)),
        );
        let guard_b = match outcome {
            TakeOver::Claimed(guard) => guard,
            TakeOver::Refused(why) => bail!("unexpected refusal: {why}"),
            TakeOver::Closed => bail!("unexpected close"),
        };

        let closed = tokio::time::timeout(Duration::from_secs(2), viewer_a.closed()).await?;
        assert!(
            matches!(
                &closed,
                quinn::ConnectionError::ApplicationClosed(c)
                    if c.error_code == proto::TAKEN_OVER.into()
                        && c.reason.as_ref() == b"beta took over this desktop"
            ),
            "{closed:?}"
        );
        assert_eq!(
            shared.slot.borrow().as_ref().map(|h| h.device.as_str()),
            Some("beta")
        );
        drop(guard_b);
        assert!(shared.slot.borrow().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn end_session_closes_viewer_without_claiming_slot() -> Result<()> {
        let (server, _) = net::test_server("127.0.0.1:0".parse()?)?;
        let client = net::client()?;
        let shared = test_shared();
        assert!(!shared.end_session("beta"));

        let (host_a, viewer_a) = loopback_pair(&server, &client).await?;
        let guard_a = shared.claim("alpha", &host_a).expect("slot free");
        assert!(shared.end_session("beta"));

        let closed = tokio::time::timeout(Duration::from_secs(2), viewer_a.closed()).await?;
        assert!(
            matches!(
                &closed,
                quinn::ConnectionError::ApplicationClosed(c)
                    if c.error_code == proto::TAKEN_OVER.into()
                        && c.reason.as_ref() == b"beta disconnected this session"
            ),
            "{closed:?}"
        );
        drop(guard_a);
        assert!(shared.slot.borrow().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn takeover_closes_interloper_that_claims_slot_mid_wait() -> Result<()> {
        let (server, _) = net::test_server("127.0.0.1:0".parse()?)?;
        let client = net::client()?;
        let shared = test_shared();

        let (host_a, _viewer_a) = loopback_pair(&server, &client).await?;
        let (host_b, _viewer_b) = loopback_pair(&server, &client).await?;
        let (host_c, viewer_c) = loopback_pair(&server, &client).await?;

        let guard_a = shared.claim("alpha", &host_a).expect("slot free");
        let race = async {
            // Once beta closes alpha, release alpha and immediately let gamma
            // take the slot before beta claims it.
            let _ = host_a.closed().await;
            drop(guard_a);
            if let Some(guard_c) = shared.claim("gamma", &host_c) {
                let _ = host_c.closed().await;
                drop(guard_c);
            }
        };
        let ((), outcome) = tokio::join!(
            race,
            shared.take_over_within("beta", &host_b, Duration::from_secs(2)),
        );
        let guard_b = match outcome {
            TakeOver::Claimed(guard) => guard,
            TakeOver::Refused(why) => bail!("timed out instead of closing interloper: {why}"),
            TakeOver::Closed => bail!("unexpected close"),
        };

        // If gamma won the intermediate race, beta must have closed it with TAKEN_OVER.
        if let Some(closed) = viewer_c.close_reason() {
            assert!(
                matches!(
                    &closed,
                    quinn::ConnectionError::ApplicationClosed(c)
                        if c.error_code == proto::TAKEN_OVER.into()
                ),
                "{closed:?}"
            );
        }
        drop(guard_b);
        Ok(())
    }

    #[tokio::test]
    async fn takeover_aborts_when_incoming_viewer_closes() -> Result<()> {
        let (server, _) = net::test_server("127.0.0.1:0".parse()?)?;
        let client = net::client()?;
        let shared = test_shared();

        let (host_a, _viewer_a) = loopback_pair(&server, &client).await?;
        let (host_b, viewer_b) = loopback_pair(&server, &client).await?;

        let _guard_a = shared.claim("alpha", &host_a).expect("slot free");
        let started = Instant::now();
        let closer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            viewer_b.close(0u32.into(), b"never mind");
        });

        let outcome = shared
            .take_over_within("beta", &host_b, Duration::from_secs(4))
            .await;
        closer.await?;
        assert!(matches!(outcome, TakeOver::Closed));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!shared.takeover_waiting());
        Ok(())
    }

    #[tokio::test]
    async fn takeover_times_out_when_previous_session_does_not_end() -> Result<()> {
        let (server, _) = net::test_server("127.0.0.1:0".parse()?)?;
        let client = net::client()?;
        let shared = test_shared();

        let (host_a, _viewer_a) = loopback_pair(&server, &client).await?;
        let (host_b, _viewer_b) = loopback_pair(&server, &client).await?;

        let _guard_a = shared.claim("alpha", &host_a).expect("slot free");
        let outcome = shared
            .take_over_within("beta", &host_b, Duration::from_millis(120))
            .await;
        assert!(
            matches!(outcome, TakeOver::Refused(ref why) if why.contains("didn't end in time"))
        );
        assert!(!shared.takeover_waiting());
        Ok(())
    }

    #[test]
    fn macos_clamp_point_allows_crossing_onto_secondary_displays() {
        let displays = [(0.0, 0.0, 1440.0, 900.0), (1440.0, 0.0, 1920.0, 1080.0)];
        // Moving from main display onto right secondary display is preserved.
        assert_eq!(
            macos_clamp_point(1500.0, 400.0, 1430.0, 400.0, &displays),
            (1500.0, 400.0)
        );
        // Moving past the far edge of the secondary display clamps to that display.
        assert_eq!(
            macos_clamp_point(4000.0, 500.0, 1800.0, 500.0, &displays),
            (3359.0, 500.0)
        );
        // Moving past the left edge of the main display clamps to the main display.
        assert_eq!(
            macos_clamp_point(-20.0, 200.0, 10.0, 200.0, &displays),
            (0.0, 200.0)
        );
    }

    #[test]
    fn macos_modifier_keys_are_classified_for_flags_changed() {
        assert!(MacModifierFlags::is_modifier(MacModifierFlags::VK_COMMAND));
        assert!(MacModifierFlags::is_modifier(MacModifierFlags::VK_SHIFT));
        assert!(MacModifierFlags::is_modifier(MacModifierFlags::VK_OPTION));
        assert!(MacModifierFlags::is_modifier(MacModifierFlags::VK_CONTROL));
        assert!(MacModifierFlags::is_modifier(
            MacModifierFlags::VK_CAPS_LOCK
        ));
        assert!(!MacModifierFlags::is_modifier(0x00)); // 'A'
        assert!(!MacModifierFlags::is_modifier(0x31)); // Space
    }
}

#[cfg(test)]
mod local_host_smoke {
    use std::net::SocketAddr;

    use anyhow::{Context, Result, bail};

    use super::*;
    use crate::client;
    use crate::profile::Profile;

    #[test]
    #[ignore = "requires a separate test host with an X11 desktop"]
    fn desktop_sessions() -> Result<()> {
        exercise_host(true)
    }

    #[test]
    #[ignore = "requires a separate test host with no accessible X11 desktop"]
    fn desktop_unavailable() -> Result<()> {
        exercise_host(false)
    }

    fn exercise_host(desktop_available: bool) -> Result<()> {
        let addr: SocketAddr = std::env::var("ORD_SMOKE_ADDR")?.parse()?;
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(async {
            let endpoint = net::client()?;
            // Old media-library requests still decode and are refused.
            let (conn, _, reply) = request(&endpoint, addr, Request::Library(proto::Retired)).await?;
            assert!(matches!(reply, Reply::Refused(ref why) if why == "media libraries are retired"), "{reply:?}");
            conn.close(0u32.into(), b"refusal checked");
            let (conn, _, reply) = request(&endpoint, addr, Request::RetiredPhoneLink).await?;
            assert!(matches!(reply, Reply::Refused(ref why) if why == "phone access has been retired"), "{reply:?}");
            conn.close(0u32.into(), b"refusal checked");
            if !desktop_available {
                let (conn, _, reply) = desktop_request(&endpoint, addr, Profile::Game).await?;
                assert!(matches!(reply, Reply::Refused(reason) if reason.contains("screen") || reason.contains("desktop")));
                conn.close(0u32.into(), b"refusal checked");
                return wait_for_slot(&endpoint, addr).await;
            }
            for cycle in 0..10 {
                let profile = if cycle % 2 == 0 { Profile::Work } else { Profile::Game };
                let (conn, _control, reply) = desktop_request(&endpoint, addr, profile).await?;
                match reply {
                    Reply::Accepted(session) => {
                        assert_eq!((session.fps, session.profile), (60, profile))
                    }
                    other => bail!("desktop rejected: {other:?}"),
                }
                // A second viewer takes the desktop over and the first one
                // hears why.
                let (conn, _control) = if cycle == 0 {
                    let second = net::client()?;
                    let (taker, control, reply) = desktop_request(&second, addr, profile).await?;
                    assert!(matches!(reply, Reply::Accepted(_)), "{reply:?}");
                    let closed = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await?;
                    assert!(
                        matches!(&closed, quinn::ConnectionError::ApplicationClosed(c) if c.error_code == proto::TAKEN_OVER.into()),
                        "{closed:?}"
                    );
                    (taker, control)
                } else {
                    (conn, _control)
                };
                let (mut video, _, _) =
                    crate::framelink::accept(conn.clone(), false, profile.reorder_policy());
                let (_, frame) = tokio::time::timeout(Duration::from_secs(3), video.next())
                    .await??
                    .context("host closed video before sending a frame")?;
                assert!(!frame.data.is_empty());
                assert!(client::probe(&endpoint, addr, None).await?.info.busy);
                conn.close(0u32.into(), b"smoke test finished");
                wait_for_slot(&endpoint, addr).await?;
            }
            Ok(())
        })
    }

    async fn wait_for_slot(endpoint: &quinn::Endpoint, addr: SocketAddr) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while client::probe(endpoint, addr, None).await?.info.busy {
            assert!(
                tokio::time::Instant::now() < deadline,
                "desktop did not release its slot"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }

    async fn request(
        endpoint: &quinn::Endpoint,
        addr: SocketAddr,
        request: Request,
    ) -> Result<(quinn::Connection, quinn::SendStream, Reply)> {
        let conn = client::open(endpoint, addr).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        proto::write_msg(
            &mut send,
            &proto::Hello {
                version: proto::VERSION,
                request,
            },
        )
        .await?;
        let reply = tokio::time::timeout(Duration::from_secs(15), proto::read_msg(&mut recv))
            .await??
            .context("missing reply")?;
        Ok((conn, send, reply))
    }

    async fn desktop_request(
        endpoint: &quinn::Endpoint,
        addr: SocketAddr,
        profile: Profile,
    ) -> Result<(quinn::Connection, quinn::SendStream, Reply)> {
        request(endpoint, addr, Request::Session { profile }).await
    }
}
