//! The computer being controlled.

#[cfg(windows)]
mod capture_timer;
mod clipboard;
mod input;
mod launch;
mod updates;

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;

use self::clipboard::{accept_clipboard, sync_clipboard};
use self::input::inject;
use self::updates::propagate_updates;
use crate::media::{self, Pipe};
use crate::profile::{PathHint, Profile};
use crate::proto::{self, ClientControl, HostInfo, Input, Reply, Request, VideoFrame};
use crate::telemetry::{self, host::HostTiming};
use crate::{
    cursor, framelink, gamepad, hosting, lan, net, pacer, power, preview, seat, sync, tailnet,
    transfer, update,
};

pub struct Options {
    pub port: u16,
    pub encoder: Option<String>,
    pub managed: bool,
}

pub const EXIT_UPDATED: i32 = 75;

pub enum Exit {
    Stopped,
    Updated,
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
const MAX_WORKERS: usize = 32;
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

pub async fn run(opts: Options) -> Result<Exit> {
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
            return Ok(Exit::Stopped);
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

const STOP_BUDGET: Duration = Duration::from_secs(3);

/// Waits until every worker has finished, or `budget` has passed.
/// Workers still running are aborted. Their `Drop` runs if it returns
/// quickly. A `Drop` that blocks in GStreamer is abandoned when the host
/// process exits (`Command::Host`).
pub(super) async fn drain_workers(workers: &mut JoinSet<()>, budget: Duration) {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        if workers.is_empty() {
            return;
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            log::warn!(
                "{} host worker(s) still running after {} ms",
                workers.len(),
                budget.as_millis()
            );
            workers.abort_all();
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(left) => {
                log::warn!(
                    "{} host worker(s) still running after {} ms",
                    workers.len(),
                    budget.as_millis()
                );
                workers.abort_all();
                return;
            }
            joined = workers.join_next() => {
                if joined.is_none() {
                    return;
                }
            }
        }
    }
}

async fn listen(
    opts: Options,
    state: watch::Sender<hosting::State>,
    stopped: oneshot::Receiver<()>,
) -> Result<Exit> {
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
    let exit = loop {
        // Listen on every IPv4 address so viewers on the LAN can skip
        // Tailscale, and keep listening there while Tailscale is down.
        let bind = SocketAddr::from((Ipv4Addr::UNSPECIFIED, opts.port));
        let endpoint = match net::server(bind, lan_keys.certificate()) {
            Ok(endpoint) => endpoint,
            Err(e) => {
                publish(&state, hosting::State::Blocked(format!("{e:#}")));
                if managed_update_ready(opts.managed, program.as_deref()) {
                    break Exit::Updated;
                }
                tokio::select! {
                    _ = &mut shutdown => break Exit::Stopped,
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
            redeem_limit: Default::default(),
            lan_server_config: lan_server_config.clone(),
            program: program.clone(),
            authorized: tailnet::Authorized::default(),
            shutdown: shutdown_notify.clone(),
        });
        shared.set_identity(identity(opts.port).await);
        let mut workers = JoinSet::new();
        let active_work = Arc::new(Semaphore::new(MAX_WORKERS));
        // Separate pools, so LAN traffic can't starve Tailscale viewers.
        let tailnet_slots = Arc::new(Semaphore::new(TAILNET_HANDSHAKES));
        let lan_slots = Arc::new(Semaphore::new(LAN_HANDSHAKES));
        let mut monitor = Box::pin(follow_tailscale(shared.clone()));
        let clipboard_task = tokio::spawn(sync_clipboard(shared.clone()));
        let update_peers_task = tokio::spawn(propagate_updates(shared.clone()));
        let guard_task = tokio::spawn(crate::pool::guard::run_guard_loop(shared.shutdown.clone()));
        let mut update_tick = tokio::time::interval(replacement_look_every(
            std::env::var(REPLACEMENT_LOOK_ENV).ok().as_deref(),
        ));
        update_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let exit = loop {
            tokio::select! {
                _ = &mut shutdown => break Some(Exit::Stopped),
                _ = &mut monitor => break None,
                // This loop alone admits work, so an update chosen while idle
                // can't race the start of a connection.
                _ = update_tick.tick(), if opts.managed && active_work.available_permits() == MAX_WORKERS => {
                    if managed_update_ready(opts.managed, program.as_deref()) {
                        break Some(Exit::Updated);
                    }
                }
                incoming = endpoint.accept() => {
                    let Some(incoming) = incoming else { break None; };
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
                    if workers.len() >= MAX_WORKERS {
                        incoming.refuse();
                        continue;
                    }
                    let Ok(work) = active_work.clone().try_acquire_owned() else {
                        incoming.refuse();
                        continue;
                    };
                    let shared = shared.clone();
                    workers.spawn(async move {
                        if let Err(e) = handle(incoming, source, shared, slot, work).await {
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
        guard_task.abort();
        let reason: &[u8] = match exit {
            Some(Exit::Stopped) => b"host stopped",
            Some(Exit::Updated) => b"host updating",
            None => b"Tailscale user changed",
        };
        endpoint.close(0u32.into(), reason);
        drain_workers(&mut workers, STOP_BUDGET).await;
        if let Some(exit) = exit {
            // A worker aborted mid-session may not have dropped `Relock`.
            // The marker covers a host that died while the desktop was unlocked.
            tokio::task::spawn_blocking(crate::seat::relock_left_unlocked)
                .await
                .ok();
            break exit;
        }
    };
    publish(&state, hosting::State::Stopped);
    Ok(exit)
}

/// How often an idle managed host checks whether its program was replaced.
const REPLACEMENT_LOOK_EVERY: Duration = Duration::from_secs(30);
/// Shortens [`REPLACEMENT_LOOK_EVERY`], in milliseconds, so the test that
/// replaces a host's program doesn't wait for the real interval.
const REPLACEMENT_LOOK_ENV: &str = "COMPUTER_LINK_REPLACEMENT_LOOK_MS";

/// The override can only shorten the interval, and never to a busy loop.
fn replacement_look_every(override_ms: Option<&str>) -> Duration {
    override_ms
        .and_then(|ms| ms.parse().ok())
        .map_or(REPLACEMENT_LOOK_EVERY, |ms| {
            Duration::from_millis(ms).clamp(Duration::from_millis(50), REPLACEMENT_LOOK_EVERY)
        })
}

#[cfg(test)]
mod replacement_look {
    use super::*;

    #[test]
    fn interval_defaults_to_thirty_seconds_and_can_only_be_shortened() {
        let every = replacement_look_every;
        assert_eq!(every(None), Duration::from_secs(30));
        assert_eq!(every(Some("soon")), Duration::from_secs(30));
        assert_eq!(every(Some("100")), Duration::from_millis(100));
        assert_eq!(every(Some("0")), Duration::from_millis(50));
        assert_eq!(every(Some("600000")), Duration::from_secs(30));
    }
}

fn managed_update_ready(managed: bool, program: Option<&update::Program>) -> bool {
    managed && program.is_some_and(update::Program::replaced) && !update::in_progress()
}

#[derive(Clone, PartialEq, Eq)]
struct Identity {
    owner: u64,
    node: String,
    name: String,
    listen: SocketAddr,
}

async fn identity(port: u16) -> Result<Identity> {
    identity_with(port, tailnet::local_status().await)
}

async fn identity_cached(port: u16, max_age: Duration) -> Result<Identity> {
    identity_with(port, tailnet::local_status_cached(max_age).await)
}

fn identity_with(port: u16, me: Result<tailnet::Node>) -> Result<Identity> {
    let me = me?;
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
    #[cfg(not(target_os = "linux"))]
    let mut poll_delay = REFRESH;
    #[cfg(not(target_os = "linux"))]
    let mut last_listen: Option<SocketAddr> = shared
        .tailnet
        .lock()
        .unwrap()
        .as_ref()
        .ok()
        .map(|id| id.listen);
    loop {
        let in_session = *shared.in_session.borrow();
        #[cfg(target_os = "linux")]
        let mut netlink_woke = false;
        #[cfg(target_os = "linux")]
        if let Some(watcher) = &addresses {
            // Netlink wakes immediately on interface/Tailscale IP changes; use
            // a 60s fallback instead of spawning `tailscale` every 10s at idle.
            match tokio::time::timeout(REVOKE_EVERY, watcher.changed()).await {
                Ok(Ok(())) => netlink_woke = true,
                Ok(Err(_)) => addresses = None,
                Err(_) => {}
            }
        } else {
            let wait = if in_session { REVOKE_EVERY } else { REFRESH };
            tokio::time::sleep(wait).await;
        }
        #[cfg(not(target_os = "linux"))]
        {
            // During an active session, avoid periodic Go CLI process spawns;
            // active sessions are unaffected by Tailscale identity refreshes.
            let wait = if in_session {
                poll_delay.max(REVOKE_EVERY)
            } else {
                poll_delay
            };
            tokio::time::sleep(wait).await;
        }
        #[cfg(target_os = "linux")]
        let next = if netlink_woke {
            identity(shared.port).await
        } else {
            identity_cached(shared.port, Duration::from_secs(45)).await
        };
        #[cfg(not(target_os = "linux"))]
        let next = identity_cached(shared.port, Duration::from_secs(45)).await;
        let previous = shared.owner();
        if let (Some(before), Ok(now)) = (previous, &next)
            && before != now.owner
        {
            return;
        }
        let online = next.is_ok();
        #[cfg(not(target_os = "linux"))]
        {
            let next_listen = next.as_ref().ok().map(|id| id.listen);
            // Back off to 60s in steady state (online and unchanged, or offline)
            // so Windows/macOS don't spawn `tailscale` every 10s while idle.
            poll_delay = if next_listen != last_listen {
                last_listen = next_listen;
                REFRESH
            } else {
                (poll_delay * 2).min(REVOKE_EVERY)
            };
        }
        shared.set_identity(next);
        // Removing a device from the tailnet also takes away its saved LAN
        // key, once the host can see Tailscale again. Skip the full peer-list
        // CLI call when there are no saved keys and no cached whois answers.
        if online
            && (shared.lan.has_keys() || !shared.authorized.is_empty())
            && revoked.is_none_or(|at| at.elapsed() >= REVOKE_EVERY)
        {
            revoked = Some(Instant::now());
            match tailnet::status_cached(Duration::from_secs(45)).await {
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

pub(super) struct Shared {
    pub(super) port: u16,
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
    /// Caps failed LAN ticket/key checks per source address.
    redeem_limit: lan::RedeemLimit,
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
            crate::hardware::set_session_active(true);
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

    /// The device a one-time LAN ticket or saved LAN key belongs to.
    fn redeem(&self, ip: IpAddr, ticket: proto::LanTicket) -> Option<String> {
        self.redeem_inner(ip, ticket, true)
    }

    /// The device a saved LAN key belongs to. Probes must not burn one-time
    /// tickets, so this skips [`lan::Tickets`].
    fn redeem_saved_key(&self, ip: IpAddr, key: proto::LanTicket) -> Option<String> {
        self.redeem_inner(ip, key, false)
    }

    fn redeem_inner(
        &self,
        ip: IpAddr,
        mut ticket: proto::LanTicket,
        allow_ticket: bool,
    ) -> Option<String> {
        use zeroize::Zeroize;

        if !self.redeem_limit.allow(ip) {
            ticket.zeroize();
            return None;
        }
        let saved = |ticket: &proto::LanTicket| {
            let (device, node) = self.lan.device_identity_for(ticket)?;
            match crate::trust::is_lan_device_allowed(&node, &device) {
                Ok(true) => Some(device),
                Ok(false) => {
                    log::info!(
                        "refused saved LAN key for {device}: per-device approval is required"
                    );
                    None
                }
                Err(e) => {
                    log::warn!("could not verify device approval for {device}: {e:#}");
                    None
                }
            }
        };
        let device = if allow_ticket {
            self.tickets.redeem(ticket).or_else(|| saved(&ticket))
        } else {
            saved(&ticket)
        };
        ticket.zeroize();
        match &device {
            Some(_) => self.redeem_limit.succeeded(ip),
            None => self.redeem_limit.failed(ip),
        }
        device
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
            crate::hardware::set_session_active(false);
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

fn remote_updates_enabled() -> bool {
    crate::settings::Settings::read().is_ok_and(|settings| settings.auto_update)
}

async fn handle(
    incoming: quinn::Incoming,
    source: Source,
    shared: Arc<Shared>,
    slot: tokio::sync::OwnedSemaphorePermit,
    work: tokio::sync::OwnedSemaphorePermit,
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
    let (conn, mut send, mut recv, (hello, extensions)) =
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
                "Computer Link versions are incompatible. Update both computers together (host protocol {}, client {})",
                proto::VERSION,
                hello.version
            )),
        )
        .await;
    }
    if let Some(peer) = &peer {
        let is_self = shared.tailnet_owner().is_some_and(|(_, mine)| ip == mine);
        match crate::trust::check_peer(peer, is_self) {
            Ok(crate::trust::Decision::Allowed) => {}
            Ok(crate::trust::Decision::PendingApproval) => {
                log::info!(
                    "refused {} ({}): waiting for per-device approval",
                    peer.device,
                    peer.node
                );
                return reply(
                    &mut send,
                    Reply::Refused(crate::trust::refusal_message(&peer.device)),
                )
                .await;
            }
            Err(e) => {
                log::warn!("could not check device approval for {}: {e:#}", peer.device);
                return reply(
                    &mut send,
                    Reply::Refused("could not verify device approval on this host".into()),
                )
                .await;
            }
        }
    }
    // Previews and hardware graphs reconnect on their own, so a launcher
    // left open on another device cannot hold up a host restart indefinitely.
    let _active_work = if matches!(
        &hello.request,
        Request::Preview { .. }
            | Request::LanPreview { .. }
            | Request::Load
            | Request::LanLoad { .. }
    ) {
        drop(work);
        None
    } else {
        Some(work)
    };
    let (profile, device) = match (peer, hello.request) {
        (Some(peer), Request::Probe) => {
            let choice = crate::routes::exchange(peer.device, extensions.route_note.choice).await;
            let note = proto::RouteNote {
                choice: choice.map(crate::routes::Choice::for_wire),
            };
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                reply_probe(
                    &mut send,
                    shared.info(),
                    note,
                    Some(
                        remote_updates_enabled()
                            && shared.program.is_some()
                            && crate::budget::Machine::here().updates_wait().is_none(),
                    ),
                )
                .await?;
                send.finish()?;
                let _ = send.stopped().await;
                anyhow::Ok(())
            })
            .await;
            return Ok(());
        }
        (Some(_), Request::Performance { build, sample }) => {
            let sample = crate::performance::Sample {
                stages: extensions.stages,
                details: extensions.details.map(Box::new),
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
        (Some(peer), Request::StopProcess { pid, name }) => {
            log::info!("{} asked to stop process {pid} ({name})", peer.device);
            return stop_activity(&mut send, pid, &name).await;
        }
        (Some(peer), Request::Launch { program, args }) => {
            log::info!(
                "{} asked to launch {program}{}",
                peer.device,
                if args.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", args.join(" "))
                }
            );
            let response = match launch::start(&program, &args) {
                Ok(()) => Reply::Launched,
                Err(e) => {
                    log::warn!("launch {program} failed: {e:#}");
                    Reply::Refused(format!("{e:#}"))
                }
            };
            return reply(&mut send, response).await;
        }
        (Some(_), Request::RetiredVirtualDisplay(_)) => {
            let reason = "Computer Link no longer adds virtual displays.";
            return reply(&mut send, Reply::Refused(reason.into())).await;
        }
        (Some(peer), Request::Displays(command)) => {
            log::info!("{} requested display topology {command:?}", peer.device);
            let response = match tokio::task::spawn_blocking(move || {
                crate::display_topology::execute(command)
            })
            .await
            {
                Ok(Ok(state)) => Reply::DisplayState(state),
                Ok(Err(e)) => {
                    log::warn!("display topology request failed: {e:#}");
                    Reply::Refused(format!("{e:#}"))
                }
                Err(e) => {
                    log::warn!("display topology task failed: {e:#}");
                    Reply::Refused(format!("{e:#}"))
                }
            };
            return reply(&mut send, response).await;
        }
        (Some(peer), Request::AgentActivity) => {
            log::debug!("{} asked for agent activity", peer.device);
            let activity = tokio::task::spawn_blocking(crate::mcp::activity).await?;
            return reply(&mut send, Reply::AgentActivity(activity)).await;
        }
        (Some(peer), Request::SetFan { id, target }) => {
            log::info!("{} asked to set fan {:?} to {:?}", peer.device, id, target);
            return set_fan(&mut send, id, target).await;
        }
        (None, Request::LanSetFan { ticket, id, target }) => {
            let Some(device) = shared.redeem(ip, ticket) else {
                return reply(
                    &mut send,
                    Reply::Refused("LAN pairing expired or is invalid".into()),
                )
                .await;
            };
            log::info!(
                "{device} asked to set fan {:?} to {:?} over the LAN",
                id,
                target
            );
            return set_fan(&mut send, id, target).await;
        }
        (Some(peer), Request::Terminal { cols, rows }) => {
            log::info!("{} opened a terminal ({cols}×{rows})", peer.device);
            return crate::remote_terminal::serve(conn, send, recv, cols, rows).await;
        }
        (None, Request::LanTerminal { ticket, cols, rows }) => {
            let Some(device) = shared.redeem(ip, ticket) else {
                return reply(
                    &mut send,
                    Reply::Refused("LAN pairing expired or is invalid".into()),
                )
                .await;
            };
            log::info!("{device} opened a terminal over the LAN ({cols}×{rows})");
            return crate::remote_terminal::serve(conn, send, recv, cols, rows).await;
        }
        (None, Request::LanStopProcess { ticket, pid, name }) => {
            let Some(device) = shared.redeem(ip, ticket) else {
                return reply(
                    &mut send,
                    Reply::Refused("LAN pairing expired or is invalid".into()),
                )
                .await;
            };
            log::info!("{device} asked to stop process {pid} ({name}) over the LAN");
            return stop_activity(&mut send, pid, &name).await;
        }
        (Some(_), Request::UpdateHealth) => {
            let (state, postponed) = update::health_with_postponed(shared.program.as_deref())?;
            return reply_with(&mut send, Reply::UpdateHealth(state), postponed).await;
        }
        (Some(_), Request::PoolGuard) => {
            let json = tokio::task::spawn_blocking(|| {
                let snap = crate::pool::guard::local_snapshot();
                serde_json::to_string(&snap)
            })
            .await??;
            return reply(&mut send, Reply::PoolGuard(json)).await;
        }
        (Some(peer), Request::ComputerUse) => {
            log::info!("{} connected an agent for computer use", peer.device);
            proto::write_msg(&mut send, &Reply::ComputerUse).await?;
            return crate::computer_use::serve(&conn, &mut send, &mut recv).await;
        }
        (Some(peer), Request::Update) => {
            if *shared.in_session.borrow() || update::streaming() {
                return reply(
                    &mut send,
                    Reply::Refused("Streaming in progress. Retry after the session ends.".into()),
                )
                .await;
            }
            if !remote_updates_enabled() {
                return reply(
                    &mut send,
                    Reply::Refused("Remote updates are off. Check for updates on this computer or enable automatic updates in its Settings.".into()),
                )
                .await;
            }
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
                    let msg = format!("{e:#}");
                    if msg.starts_with("update postponed:") {
                        log::info!("remote update postponed: {msg}");
                    } else {
                        log::warn!("remote update failed: {msg}");
                    }
                    reply(&mut send, Reply::Refused(msg)).await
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
            let Some(device) = shared.redeem(ip, ticket) else {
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
            return accept_sync(conn, send, &shared, peer.device, None, folder, subfolder).await;
        }
        (
            None,
            Request::LanSync {
                ticket,
                folder,
                subfolder,
            },
        ) => {
            let Some(device) = shared.redeem(ip, ticket) else {
                return reply(
                    &mut send,
                    Reply::Refused("LAN pairing expired or is invalid".into()),
                )
                .await;
            };
            return accept_sync(conn, send, &shared, device, Some(ip), folder, subfolder).await;
        }
        (Some(peer), Request::Preview { max_width }) => {
            return preview::serve(
                conn,
                send,
                peer.device,
                max_width,
                extensions.display.index,
                shared.in_session.subscribe(),
            )
            .await;
        }
        (None, Request::LanPreview { ticket, max_width }) => {
            let Some(device) = shared.redeem(ip, ticket) else {
                return reply(
                    &mut send,
                    Reply::Refused("LAN pairing expired or is invalid".into()),
                )
                .await;
            };
            return preview::serve(
                conn,
                send,
                device,
                max_width,
                extensions.display.index,
                shared.in_session.subscribe(),
            )
            .await;
        }
        (Some(_), Request::Load) => return crate::load::serve(conn, send).await,
        (None, Request::LanLoad { ticket }) => {
            if shared.redeem(ip, ticket).is_none() {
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
                    let _ = tokio::time::timeout(Duration::from_secs(2), async {
                        proto::write_folders_reply(&mut send, list, files, dates).await?;
                        send.finish()?;
                        let _ = send.stopped().await;
                        anyhow::Ok(())
                    })
                    .await;
                    return Ok(());
                }
                Err(e) => return reply(&mut send, Reply::Refused(format!("{e:#}"))).await,
            }
        }
        (Some(peer), Request::Clipboard { text }) => {
            return accept_clipboard(&mut send, &peer.device, text).await;
        }
        (None, Request::LanClipboard { ticket, text }) => {
            let Some(device) = shared.redeem(ip, ticket) else {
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
            let (wired, wifi) = lan::local_media();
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
            let media = proto::LanMedia { wired, wifi };
            return reply_with2(&mut send, pair, access, media).await;
        }
        (None, Request::LanProbe { key }) => {
            return match shared.redeem_saved_key(ip, key) {
                Some(device) => {
                    let choice =
                        crate::routes::exchange(device, extensions.route_note.choice).await;
                    let note = proto::RouteNote {
                        choice: choice.map(crate::routes::Choice::for_wire),
                    };
                    let _ = tokio::time::timeout(Duration::from_secs(2), async {
                        reply_probe(&mut send, shared.info(), note, None).await?;
                        send.finish()?;
                        let _ = send.stopped().await;
                        anyhow::Ok(())
                    })
                    .await;
                    Ok(())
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
            let Some(device) = shared.redeem(ip, ticket) else {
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
    let path = PathHint::new(direct_lan, conn.rtt()).with_wireless(
        extensions.link.wireless || crate::traffic::hop_is_wireless(conn.local_ip()),
    );
    log::info!(
        "{device} requested {profile}{}",
        if path.wireless { " over Wi-Fi" } else { "" }
    );
    conn.set_send_window(profile.transport_policy(path).send_window);
    let encoder_settings = media::EncoderSettings::from_policy(profile.encoder_policy(path));
    let _stream = update::stream_guard().ok();
    let operation = crate::history::Operation::new("host desktop", &device);
    let result = session(
        &conn,
        began,
        send,
        recv,
        encoder_settings,
        direct_lan,
        extensions.viewer,
        extensions.media.timings,
        extensions.display.index,
        extensions.microphone,
        &shared,
        &device,
    )
    .await;
    let ok = result.is_ok();
    tokio::task::spawn_blocking(move || operation.finish(ok));
    let elapsed = began.elapsed().as_secs_f32();
    match &result {
        Ok(()) => {
            let reason = match conn.close_reason() {
                // A takeover, an EndSession request or the host stopping. The
                // first two log who did it just before.
                Some(quinn::ConnectionError::LocallyClosed) => "closed by this host".into(),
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
    let (host_name, folder_str) = match response {
        Reply::Files { host, folder } => (host, folder),
        _ => unreachable!(),
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        proto::write_files_reply(
            &mut send,
            host_name,
            folder_str,
            transfer::FEATURES,
            transfer::MULTIPATH_FEATURES,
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
/// received-files folder when unset). `lan` is the viewer's address when it
/// came over the LAN. Doesn't take the session slot.
async fn accept_sync(
    conn: quinn::Connection,
    mut send: quinn::SendStream,
    shared: &Shared,
    device: String,
    lan: Option<IpAddr>,
    folder: Option<String>,
    subfolder: Option<String>,
) -> Result<()> {
    let root = match sync::host_folder(folder.as_deref(), subfolder.as_deref()) {
        Ok(root) => root,
        // `reply` waits for the refusal to arrive before the connection closes.
        Err(e) => {
            let reason = format!("{e:#}");
            log::warn!("{}", sync_refused_line(&device, lan, &reason));
            return reply(&mut send, Reply::Refused(reason)).await;
        }
    };
    log::info!("{}", sync_line(&device, lan, &root));
    // Pulled files flow from here. The host's endpoint uses the desktop
    // transport, whose 1 MB window would cap a pull at about 1 MB per round
    // trip, so give it the file connection's window.
    conn.set_send_window(net::FILES_SEND_WINDOW);
    let host_name = shared.name();
    let folder_str = root.display().to_string();
    tokio::time::timeout(Duration::from_secs(2), async {
        proto::write_files_reply(
            &mut send,
            host_name,
            folder_str,
            transfer::FEATURES,
            transfer::MULTIPATH_FEATURES,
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

/// The one log line for an accepted sync connection. The other computer picks
/// the folder name, so it must not be able to start a new line in the log.
fn sync_line(device: &str, lan: Option<IpAddr>, root: &Path) -> String {
    let root = tailnet::sanitize_label(&root.display().to_string());
    format!("{device} is syncing {root}{}", over_lan(lan))
}

/// The log line for a sync connection whose folder can't be used. The reason
/// can quote the name the other computer sent.
fn sync_refused_line(device: &str, lan: Option<IpAddr>, reason: &str) -> String {
    let reason = tailnet::sanitize_label(reason);
    format!(
        "refused a folder sync for {device}{}: {reason}",
        over_lan(lan)
    )
}

fn over_lan(lan: Option<IpAddr>) -> String {
    lan.map(|ip| format!(" over the LAN from {ip}"))
        .unwrap_or_default()
}

/// Answers a probe with this computer's monitors.
async fn reply_probe(
    send: &mut quinn::SendStream,
    info: proto::HostInfo,
    note: proto::RouteNote,
    can_update: Option<bool>,
) -> Result<()> {
    let displays = tokio::task::spawn_blocking(crate::displays::report)
        .await
        .unwrap_or_default();
    proto::write_probe_reply(
        send,
        info,
        build(),
        note,
        can_update,
        displays,
        crate::display_topology::supported(),
    )
    .await
}

/// The commit this host runs, for `Reply::Info`.
fn build() -> proto::HostBuild {
    proto::HostBuild {
        commit: crate::update::commit().map(String::from),
    }
}

pub(super) async fn reply(send: &mut quinn::SendStream, reply: Reply) -> Result<()> {
    reply_with(send, reply, ()).await
}

async fn stop_activity(send: &mut quinn::SendStream, pid: u32, name: &str) -> Result<()> {
    let response = match crate::activity::stop(pid, name) {
        Ok(()) => Reply::ProcessStopped,
        Err(e) => {
            log::warn!("stop process {pid} ({name}) failed: {e:#}");
            Reply::Refused(format!("{e:#}"))
        }
    };
    reply(send, response).await
}

async fn set_fan(
    send: &mut quinn::SendStream,
    id: Option<String>,
    target: crate::proto::FanTarget,
) -> Result<()> {
    let result = tokio::task::spawn_blocking(move || crate::fans::set(id.as_deref(), target)).await;
    let response = match result {
        Ok(Ok(fans)) => Reply::FanSet(fans),
        Ok(Err(e)) => {
            log::warn!("fan control failed: {e:#}");
            Reply::Refused(format!("{e:#}"))
        }
        Err(e) => {
            log::warn!("fan control task failed: {e:#}");
            Reply::Refused(format!("{e:#}"))
        }
    };
    reply(send, response).await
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

async fn reply_with2(
    send: &mut quinn::SendStream,
    reply: Reply,
    ext1: impl serde::Serialize,
    ext2: impl serde::Serialize,
) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(2), async {
        proto::write_msg_with2(send, &reply, &ext1, &ext2).await?;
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
    timing: Arc<HostTiming>,
    errors: mpsc::UnboundedReceiver<String>,
}

fn pack_size(width: u32, height: u32) -> u64 {
    (u64::from(width) << 32) | u64::from(height)
}

pub(super) fn unpack_size(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

/// Tries each encoder in turn until one actually produces a frame.
#[allow(clippy::too_many_arguments)]
fn start_video(
    encoder: Option<String>,
    settings: media::EncoderSettings,
    viewer: proto::Viewer,
    capture: Option<crate::displays::Area>,
    clock: Instant,
    frames: mpsc::Sender<EncodedFrame>,
    ready: Arc<AtomicBool>,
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
        let want = media::session_fps(enc, settings.policy(), viewer.max_fps);
        let base = settings.profile.fps();
        // A 120 fps pipeline that the capture element cannot negotiate must
        // not consume the whole startup budget. Give it a short try, then 60.
        let first_budget = if want > base {
            budget.min(Duration::from_millis(1500))
        } else {
            budget
        };
        match try_video(
            enc,
            settings,
            want,
            capture,
            clock,
            frames.clone(),
            ready.clone(),
            first_budget,
            cancelled,
        ) {
            Ok(video) => return Ok(video),
            Err(e) if want > base => {
                log::warn!("{enc} at {want} fps did not start ({e:#}); retrying at {base} fps");
            }
            Err(e) => {
                log::warn!("encoder {enc} did not work: {e:#}");
                last = e;
                continue;
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            last = anyhow!("{enc} at {want} fps used the startup budget");
            continue;
        }
        match try_video(
            enc,
            settings,
            base,
            capture,
            clock,
            frames.clone(),
            ready.clone(),
            remaining.min(budget),
            cancelled,
        ) {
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

#[allow(clippy::too_many_arguments)]
fn try_video(
    encoder: &str,
    settings: media::EncoderSettings,
    fps: u32,
    capture: Option<crate::displays::Area>,
    clock: Instant,
    frames: mpsc::Sender<EncodedFrame>,
    ready: Arc<AtomicBool>,
    budget: Duration,
    cancelled: &AtomicBool,
) -> Result<Video> {
    let deadline = Instant::now() + budget;
    let settings = settings.with_capture_fps(fps);
    let mut pipe = Pipe::parse(&media::host_video(encoder, fps))?;
    media::select_monitor(&pipe, capture);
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
    let timing = HostTiming::attach(&pipe);
    let timing_cb = timing.clone();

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
                let host_timings =
                    timing_cb.wire_timings(buffer.pts().map(|pts| pts.nseconds()), Instant::now());
                // Hold off enqueueing until the viewer has Accepted and VideoOut::stream
                // is running, so startup frames don't overflow the frame queue while
                // audio and input initialize.
                if !ready.load(Ordering::Acquire) {
                    return Ok(gst::FlowSuccess::Ok);
                }
                let keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                seq += 1;
                // A full queue drops the frame here; the gap in `seq` tells the
                // pacer to wait for a keyframe.
                let Ok(slot) = frames.try_reserve() else {
                    timing_cb.record_queue_drop();
                    return Ok(gst::FlowSuccess::Ok);
                };
                let owned = sample.buffer_owned().ok_or(gst::FlowError::Error)?;
                let mapped = owned
                    .into_mapped_buffer_readable()
                    .map_err(|_| gst::FlowError::Error)?;
                slot.send(EncodedFrame {
                    seq,
                    frame: VideoFrame {
                        timestamp_us: clock.elapsed().as_micros() as u64,
                        keyframe,
                        data: bytes::Bytes::from_owner(mapped),
                        host: Some(host_timings),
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
        timing,
        errors: error_rx,
    })
}

/// Receives each Opus packet with its session timestamp.
type AudioOut = Box<dyn Fn(u64, &[u8]) + Send + Sync>;

/// Turns capture times into session timestamps. Packets reach us unevenly
/// (often 5 or 11 ms apart), so their arrival says little about when their
/// sound belongs, and a browser garbles sound whose timestamps wobble.
///
/// Stamps lie a whole number of packets apart: back to back unless sound is
/// really missing.
struct AudioStamps {
    frame_us: i64,
    /// Smallest recent (session clock - capture time), which tracks how far
    /// the sound card's clock has drifted.
    fastest: telemetry::SlidingMin,
    offset_us: Option<i64>,
    last_us: Option<i64>,
}

impl AudioStamps {
    /// Drift corrected at once. Smaller is inaudible next to the picture.
    const MAX_DRIFT_US: i64 = 50_000;

    fn new(frame_us: u64) -> Self {
        Self {
            frame_us: frame_us as i64,
            fastest: Default::default(),
            offset_us: None,
            last_us: None,
        }
    }

    /// `captured_us` is the packet's time on the capture pipeline and `now_us`
    /// the session clock. A stamp at or before the last one means the sound
    /// overlaps what was already sent; viewers skip it.
    fn stamp(&mut self, captured_us: u64, now_us: u64) -> u64 {
        let captured = captured_us as i64;
        let lag = now_us as i64 - captured;
        let fastest = self.fastest.add(now_us * 1_000, lag);
        let mut offset = self.offset_us.unwrap_or(lag);
        if (fastest - offset).abs() > Self::MAX_DRIFT_US {
            offset = fastest;
        }
        self.offset_us = Some(offset);
        let target = captured + offset;
        let stamp = match self.last_us {
            None => target,
            Some(last) => {
                let ahead = target - last;
                // Off by less than most of a packet is rounding, not a gap.
                let packets = if (ahead - self.frame_us).abs() <= self.frame_us * 3 / 4 {
                    1
                } else {
                    (ahead as f64 / self.frame_us as f64).round() as i64
                };
                last + packets * self.frame_us
            }
        };
        self.last_us = Some(stamp);
        stamp.max(0) as u64
    }
}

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
        let mut stamps = AudioStamps::new(profile.audio_frame_us());
        sink.set_callbacks(
            AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    if !started.swap(true, Ordering::Relaxed) {
                        let _ = first.try_send(Ok(()));
                    }
                    let now = clock.elapsed().as_micros() as u64;
                    let captured = buffer.pts().ok_or(gst::FlowError::Error)?;
                    out(stamps.stamp(captured.useconds(), now), map.as_slice());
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
    ready: Arc<AtomicBool>,
    control: EncoderControl,
    clock: Instant,
    profile: Profile,
    config: pacer::Config,
    timing: Arc<HostTiming>,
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
        mic: &mpsc::Sender<bytes::Bytes>,
    ) -> Result<()> {
        let mut pacer = pacer::Pacer::new(self.config);
        let initial_sample = path_sample(conn);
        pacer.path_stats(self.clock.elapsed(), initial_sample);
        let mut send_window =
            self.profile
                .send_window_for(direct_lan, pacer.target_kbps(), initial_sample.rtt);
        conn.set_send_window(send_window);
        let mut link = framelink::Sender::new(conn.clone(), timings, Some(self.timing.clone()));
        let mut report_tick = tokio::time::interval(Duration::from_secs(5));
        report_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        report_tick.tick().await;
        let mut last_report = Instant::now();
        // Discard any pre-stream capture/encode counts and start live delivery
        // with a fresh keyframe instead of stale startup frames.
        let _ = self.timing.take_snapshot(Duration::ZERO);
        self.ready.store(true, Ordering::Release);
        for action in pacer.require_initial_keyframe(self.clock.elapsed()) {
            if matches!(action, pacer::Action::RequestKeyframe) {
                self.control.request_keyframe();
            }
        }
        loop {
            let next_tick = pacer
                .next_deadline()
                .map(|d| tokio::time::Instant::from_std(self.clock + d + Duration::from_millis(1)));
            let (actions, mut frame) = tokio::select! {
                encoded = self.frames.recv() => {
                    let Some(EncodedFrame { seq, mut frame }) = encoded else {
                        return Ok(());
                    };
                    let now = self.clock.elapsed();
                    pacer.path_stats(now, path_sample(conn));
                    let age = now.saturating_sub(Duration::from_micros(frame.timestamp_us));
                    frame.host.get_or_insert_default().queue_us = telemetry::micros(age);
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
                feedback = framelink::read_feedback(conn, mic) => {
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
                    (pacer.feedback(now, feedback?), None)
                }
                _ = report_tick.tick() => {
                    let elapsed = last_report.elapsed();
                    last_report = Instant::now();
                    let pacer_snap = pacer.take_telemetry(self.clock.elapsed());
                    if let Some(snapshot) = self.timing.take_snapshot(elapsed) {
                        log::info!("{}", snapshot.describe_with_pacer(&pacer_snap));
                    }
                    continue;
                }
                _ = async {
                    match next_tick {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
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
    injector_exit: oneshot::Receiver<input::InjectorExit>,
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
    /// The capture element's switch for drawing the pointer.
    draw: &'static str,
    _watcher: cursor::Watcher,
}

/// Starts sending pointer shapes, and leaves the pointer out of the video,
/// when the capture element can do that. Otherwise the pointer stays in the
/// video and the viewer shows its own.
fn start_pointer(video: &Video) -> Option<Pointer> {
    let capture = video._pipe.get("cap").ok()?;
    // X11 sources call it `show-pointer`, `d3d11screencapturesrc` `show-cursor`.
    let draw = ["show-pointer", "show-cursor"]
        .into_iter()
        .find(|name| capture.find_property(name).is_some())?;
    let (tx, shapes) = mpsc::unbounded_channel();
    match cursor::Watcher::start(tx) {
        Ok(watcher) => {
            capture.set_property(draw, false);
            Some(Pointer {
                shapes,
                capture,
                draw,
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
        monitor: Option<u32>,
        audio_out: AudioOut,
        closed: impl Future<Output = ()>,
    ) -> Startup {
        tokio::pin!(closed);
        let profile = encoder_settings.profile;
        let (frames_tx, frames_rx) = mpsc::channel(profile.encoded_queue_slots());
        let video_ready = Arc::new(AtomicBool::new(false));
        let (audio_failed, audio_errors) = mpsc::unbounded_channel::<String>();
        let cancelled = Arc::new(AtomicBool::new(false));
        let encoder = shared.encoder.clone();
        let relock_slot = shared.relock.clone();
        let mut startup = tokio::task::spawn_blocking({
            let cancelled = cancelled.clone();
            let video_ready = video_ready.clone();
            move || {
                // Reuse an unlock handed across a takeover, or unlock if locked.
                // Dropping it on a failed start locks the desktop again.
                let relock = relock_slot
                    .lock()
                    .unwrap()
                    .take()
                    .or_else(seat::bring_forward);
                let capture = crate::displays::choose(monitor);
                match capture {
                    Some(area) if area.width > 0 => log::info!(
                        "capturing monitor {} at {},{} ({}x{})",
                        area.index,
                        area.x,
                        area.y,
                        area.width,
                        area.height
                    ),
                    Some(area) => log::info!("capturing monitor {}", area.index),
                    None => {}
                }
                let video = start_video(
                    encoder,
                    encoder_settings,
                    viewer,
                    capture,
                    clock,
                    frames_tx,
                    video_ready,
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
                Ok::<_, anyhow::Error>((video, audio, relock, pointer, gamepad_features, capture))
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
        let (video, audio, relock, pointer, gamepad_features, capture) = match result {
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
            timing,
            errors,
        } = video;

        let (input, input_rx) = mpsc::channel::<Input>(128);
        let (rumble_tx, rumble) = mpsc::unbounded_channel();
        let (ready, input_ready) = oneshot::channel();
        let (injector_exit_tx, injector_exit) = oneshot::channel();
        let injector = match std::thread::Builder::new()
            .name("input-injector".into())
            .spawn({
                let cancelled = cancelled.clone();
                let capture = capture.filter(|area| area.width > 0 && area.height > 0);
                move || {
                    inject(
                        input_rx,
                        rumble_tx,
                        screen,
                        capture,
                        ready,
                        cancelled,
                        injector_exit_tx,
                    )
                }
            }) {
            Ok(handle) => handle,
            Err(e) => {
                drop(pointer);
                let _ = tokio::task::spawn_blocking(move || {
                    drop(video_pipe);
                    drop(audio);
                })
                .await;
                if shared.takeover_waiting() {
                    shared.stash_relock(relock);
                } else {
                    drop(relock);
                }
                return Startup::Refused(format!("could not start input injector thread: {e}"));
            }
        };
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
                ready: video_ready,
                control: encoder_control,
                clock,
                profile,
                config: pacer::Config::from_encoder(encoder_settings.policy()),
                timing,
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
            injector_exit,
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
            pipes: (video_pipe, audio_pipe),
            cancelled,
            input,
            injector,
            relock,
            pointer,
            ..
        } = self;
        cancelled.store(true, Ordering::Release);
        drop(input);
        if shared.takeover_waiting() {
            shared.stash_relock(relock);
        } else {
            drop(relock);
        }
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let _ = injector.join();
            let _ = done_tx.send(());
        });
        let _ = tokio::time::timeout(Duration::from_secs(1), done_rx).await;
        let video_stop = tokio::task::spawn_blocking(move || {
            drop(video);
            drop(pointer);
            drop(video_pipe);
        });
        let audio_stop = audio_pipe.map(|pipe| tokio::task::spawn_blocking(move || drop(pipe)));
        let mut teardown = Box::pin(async move {
            let _ = video_stop.await;
            if let Some(audio_stop) = audio_stop {
                let _ = audio_stop.await;
            }
        });
        if tokio::time::timeout(Duration::from_secs(2), &mut teardown)
            .await
            .is_err()
        {
            log::warn!(
                "desktop pipeline teardown exceeded 2s; waiting for GStreamer to reach Null"
            );
            teardown.await;
        }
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
    monitor: Option<u32>,
    microphone: bool,
    shared: &Shared,
    device: &str,
) -> Result<()> {
    // Hold only for this desktop session, including capture startup and shutdown.
    #[cfg(windows)]
    let _capture_timer = capture_timer::CaptureTimer::request();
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
    let mut desktop = match Desktop::start(
        shared,
        clock,
        encoder_settings,
        viewer,
        monitor,
        audio,
        closed,
    )
    .await
    {
        Startup::Ready(desktop) => *desktop,
        Startup::Refused(why) => return reply(&mut ctl_send, Reply::Refused(why)).await,
        Startup::Closed => return Ok(()),
    };
    let result = async {
        tokio::time::timeout_at(
            desktop.deadline + Duration::from_secs(1),
            proto::write_accepted_reply(
                &mut ctl_send,
                desktop.accepted.clone(),
                transfer::FEATURES,
                proto::InputFeatures { text: true },
                proto::MediaFeatures { timings },
                desktop.gamepad_features,
            ),
        )
        .await??;
        audio_ready.store(true, Ordering::Release);

        let Desktop {
            video,
            keyframes,
            input,
            failures,
            injector_exit,
            pointer,
            rumble,
            pipes,
            ..
        } = &mut desktop;
        let mut shapes_out = match pointer {
            Some(_) => {
                log::info!("the viewer draws the pointer");
                Some(framelink::open_pointer(conn).await?)
            }
            None => None,
        };
        let capture = pointer.as_ref().map(|p| (p.capture.clone(), p.draw));
        let mic_return = pipes.1.as_ref().and_then(|p| p.get("mic_return").ok());
        let (mic_tx, mic_rx) = mpsc::channel(4);
        let writer = video.stream(conn, timings, direct_lan, &mic_tx);

        let control = async {
            // An older viewer drops the reply half once it has read Accepted.
            let _ = proto::write_msg(&mut ctl_send, &proto::HostControl::ClipboardAvailable).await;
            while let Some(msg) = proto::read_msg::<ClientControl>(&mut ctl_recv).await? {
                match msg {
                    ClientControl::RequestKeyframe => keyframes.request(),
                    ClientControl::EnableClipboard => {
                        let result =
                            match crate::clipboard::Sync::start(crate::clipboard::Side::Host) {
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
            let mut input_buf = Vec::with_capacity(256);
            while let Some(msg) = proto::read_msg_into::<Input>(&mut recv, &mut input_buf).await? {
                if let Input::DrawPointer { on } = msg {
                    log::debug!("the viewer asked for the pointer in the video: {on}");
                    if let Some((capture, draw)) = &capture {
                        capture.set_property(draw, on);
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
            // Microphone errors are local to that input, never fatal to the desktop.
            () = crate::microphone::serve(conn, mic_rx, mic_return), if microphone => Ok(()),
            r = shapes => r.context("sending pointer shapes"),
            r = rumble_out => r.context("sending controller rumble"),
            r = control => r.context("control stream"),
            r = input => r.context("receiving input"),
            exit = &mut *injector_exit => {
                let why = match exit {
                    Ok(reason) => reason.to_string(),
                    Err(_) => "injector thread terminated unexpectedly".to_string(),
                };
                log::warn!("ending desktop session because input injector exited: {why}");
                Err(anyhow!("input injector exited: {why}"))
            }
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

#[cfg(test)]
mod tests {
    use super::input::*;
    use super::*;
    use std::time::Duration;
    use tokio::task::JoinSet;

    #[test]
    fn sync_log_lines_name_the_address_only_for_lan_connections() {
        let root = Path::new("shared");
        let lan = Some(IpAddr::from([192, 168, 1, 20]));
        assert_eq!(
            sync_line("laptop", lan, root),
            "laptop is syncing shared over the LAN from 192.168.1.20"
        );
        assert_eq!(sync_line("laptop", None, root), "laptop is syncing shared");
        assert_eq!(
            sync_refused_line("laptop", lan, "no such folder"),
            "refused a folder sync for laptop over the LAN from 192.168.1.20: no such folder"
        );
        assert_eq!(
            sync_refused_line("laptop", None, "no such folder"),
            "refused a folder sync for laptop: no such folder"
        );
        assert_eq!(
            sync_line("laptop", None, Path::new("a\nb")),
            "laptop is syncing a?b"
        );
        assert_eq!(
            sync_refused_line("laptop", None, "`a\nb` is not usable"),
            "refused a folder sync for laptop: `a?b` is not usable"
        );
    }

    #[tokio::test]
    async fn drain_workers_returns_after_the_budget_when_a_worker_never_finishes() {
        let mut workers = JoinSet::new();
        workers.spawn(std::future::pending::<()>());
        let budget = Duration::from_millis(50);
        let started = tokio::time::Instant::now();
        drain_workers(&mut workers, budget).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= budget && elapsed < Duration::from_millis(500),
            "drain took {elapsed:?}, budget {budget:?}"
        );
    }

    #[tokio::test]
    async fn injector_reports_exit_reason_on_channel_close_and_cancel() {
        // Case 1: channel dropped without cancellation -> ChannelClosed (or ConnectError headless).
        let (tx, rx) = mpsc::channel::<Input>(8);
        let (rumble_tx, _rumble_rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let (exit_tx, exit_rx) = oneshot::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let screen = Arc::new(AtomicU64::new(pack_size(1920, 1080)));
        let handle = std::thread::Builder::new()
            .name("input-injector".into())
            .spawn(move || inject(rx, rumble_tx, screen, None, ready_tx, cancelled, exit_tx))
            .unwrap();
        let ready = tokio::time::timeout(Duration::from_secs(2), ready_rx)
            .await
            .unwrap()
            .unwrap();
        if ready.is_err() {
            let reason = tokio::time::timeout(Duration::from_secs(2), exit_rx)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(reason, InjectorExit::ConnectError(_)));
            handle.join().unwrap();
            return;
        }
        drop(tx);
        let reason = tokio::time::timeout(Duration::from_secs(2), exit_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(reason, InjectorExit::ChannelClosed));
        handle.join().unwrap();

        // Case 2: cancelled before drop -> Cancelled.
        let (tx, rx) = mpsc::channel::<Input>(8);
        let (rumble_tx, _rumble_rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let (exit_tx, exit_rx) = oneshot::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_clone = cancelled.clone();
        let screen = Arc::new(AtomicU64::new(pack_size(1920, 1080)));
        let handle = std::thread::Builder::new()
            .name("input-injector".into())
            .spawn(move || {
                inject(
                    rx,
                    rumble_tx,
                    screen,
                    None,
                    ready_tx,
                    cancelled_clone,
                    exit_tx,
                )
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), ready_rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        cancelled.store(true, Ordering::Release);
        drop(tx);
        let reason = tokio::time::timeout(Duration::from_secs(2), exit_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(reason, InjectorExit::Cancelled));
        handle.join().unwrap();
    }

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
            redeem_limit: Default::default(),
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
                    crate::framelink::accept(conn.clone(), false, profile.reorder_policy(), None);
                let (_, frame, _) = tokio::time::timeout(Duration::from_secs(3), video.next())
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

#[cfg(test)]
mod audio_stamps {
    use super::AudioStamps;

    #[test]
    fn ignore_uneven_callbacks() {
        let mut stamps = AudioStamps::new(10_000);
        let sent: Vec<u64> = [0, 11, 5, 31, 9, 2, 14, 10]
            .iter()
            .enumerate()
            .map(|(n, late)| {
                let captured = 500_000 + n as u64 * 10_000;
                stamps.stamp(captured, 2_000_000 + n as u64 * 10_000 + late * 1_000)
            })
            .collect();
        let even: Vec<u64> = (0..8).map(|n| 2_000_000 + n * 10_000).collect();
        assert_eq!(sent, even);
    }

    #[test]
    fn keep_real_gaps_on_the_packet_grid() {
        let mut stamps = AudioStamps::new(10_000);
        assert_eq!(stamps.stamp(0, 1_000_000), 1_000_000);
        assert_eq!(stamps.stamp(10_001, 1_010_000), 1_010_000);
        // Two packets never came, and the next is a hair off the grid.
        assert_eq!(stamps.stamp(39_999, 1_040_000), 1_040_000);
        assert_eq!(stamps.stamp(50_000, 1_050_000), 1_050_000);
    }

    #[test]
    fn follow_clock_drift_in_whole_packets() {
        for drift in [0.9995, 1.0005] {
            let mut stamps = AudioStamps::new(10_000);
            let mut last = None;
            for n in 0..60_000u64 {
                let captured = n * 10_000;
                let now = 1_000_000 + (captured as f64 * drift) as u64;
                let stamp = stamps.stamp(captured, now);
                if let Some(last) = last {
                    assert_eq!((stamp as i64 - last as i64) % 10_000, 0);
                }
                last = Some(stamp);
                assert!(stamp.abs_diff(now) < 80_000, "{stamp} at {now}");
            }
        }
    }
}
