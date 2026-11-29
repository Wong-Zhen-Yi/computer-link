//! The computer being controlled.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use enigo::{Axis, Coordinate, Direction, Enigo, Keyboard, Mouse};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::media::{self, Pipe};
use crate::profile::Profile;
use crate::proto::{
    self, ClientControl, Hello, HostInfo, Input, MouseButton, Reply, Request, VideoHeader,
};
use crate::{hosting, lan, library, net, tailnet, transfer, web};

pub struct Options {
    pub port: u16,
    pub encoder: Option<String>,
}

const START_BUDGET: Duration = Duration::from_secs(12);
const REFRESH: Duration = Duration::from_secs(10);

pub async fn run(opts: Options) -> Result<()> {
    let (state, reader) = watch::channel(hosting::State::Starting);
    let (stop, stopped) = oneshot::channel();
    #[cfg(target_os = "linux")]
    let control = match hosting::Control::bind("host")? {
        Some(control) => control,
        None => {
            log::info!("ORD is already hosting ({:?})", hosting::status().await?);
            return Ok(());
        }
    };
    #[cfg(target_os = "linux")]
    let control_task = tokio::select! {
        result = listen(opts, state, stopped) => result,
        _ = async {
            control.serve(reader, stop).await;
            // Keep the control lock until the listener has drained its workers.
            std::future::pending::<()>().await;
        } => unreachable!(),
    };
    #[cfg(not(target_os = "linux"))]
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
    let shutdown = async {
        tokio::select! { _ = hosting::shutdown_signal() => {}, _ = stopped => {} }
    };
    tokio::pin!(shutdown);
    let mut backoff = Duration::from_secs(1);
    loop {
        let identity = tokio::select! {
            _ = &mut shutdown => break,
            result = identity(opts.port) => result,
        };
        let identity = match identity {
            Ok(identity) => identity,
            Err(e) => {
                publish(&state, hosting::State::Waiting(format!("{e:#}")));
                tokio::select! {
                    _ = &mut shutdown => break,
                    _ = tokio::time::sleep(backoff) => {},
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
                continue;
            }
        };
        // Listen on every IPv4 address so viewers on the LAN can skip Tailscale.
        let bind = SocketAddr::from((Ipv4Addr::UNSPECIFIED, opts.port));
        let (endpoint, certificate) = match net::server(bind) {
            Ok(server) => server,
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
            owner: identity.owner,
            name: identity.name.clone(),
            dns: identity.dns.clone(),
            address: identity.listen,
            busy: AtomicBool::new(false),
            encoder: opts.encoder.clone(),
            state: state.clone(),
            certificate: certificate.to_vec(),
            tickets: Default::default(),
        });
        shared.ready();
        let mut workers = JoinSet::new();
        let handshake_slots = Arc::new(Semaphore::new(8));
        let mut monitor = Box::pin(wait_for_change(&identity));
        // The phone web app, on TCP at the same port and Tailscale address.
        let mut phone = web::Listener::new(identity.dns.clone(), identity.listen);
        let stopping = loop {
            tokio::select! {
                _ = &mut shutdown => break true,
                _ = &mut monitor => break false,
                (stream, peer, tls) = phone.accept() => {
                    let Ok(slot) = handshake_slots.clone().try_acquire_owned() else {
                        continue;
                    };
                    if workers.len() >= 32 {
                        continue;
                    }
                    let shared = shared.clone();
                    workers.spawn(async move {
                        if let Err(e) = web::handle(stream, peer, tls, shared, slot).await {
                            log::debug!("phone connection from {peer} ended: {e:#}");
                        }
                    });
                }
                incoming = endpoint.accept() => {
                    let Some(incoming) = incoming else { break false; };
                    let Ok(slot) = handshake_slots.clone().try_acquire_owned() else {
                        incoming.refuse();
                        continue;
                    };
                    if workers.len() >= 32 {
                        incoming.refuse();
                        continue;
                    }
                    let shared = shared.clone();
                    workers.spawn(async move {
                        if let Err(e) = handle(incoming, shared, slot).await {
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
        let reason: &[u8] = if stopping {
            b"host stopped"
        } else {
            b"Tailscale changed"
        };
        endpoint.close(0u32.into(), reason);
        drop(phone);
        while let Some(result) = workers.join_next().await {
            if let Err(e) = result {
                log::error!("host worker failed: {e}");
            }
        }
        if stopping {
            break;
        }
    }
    web::clear_status();
    publish(&state, hosting::State::Stopped);
    Ok(())
}

#[derive(PartialEq, Eq)]
struct Identity {
    owner: u64,
    node: String,
    name: String,
    dns: String,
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
        dns: me.dns().to_string(),
        node: me.id,
        listen: SocketAddr::new(ip, port),
    })
}

async fn wait_for_change(current: &Identity) {
    #[cfg(target_os = "linux")]
    let mut addresses = tailnet::AddressChanges::subscribe().ok();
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
        match identity(current.listen.port()).await {
            Ok(next) if &next == current => {}
            _ => return,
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

pub(crate) struct Shared {
    pub owner: u64,
    pub name: String,
    /// This computer's MagicDNS name, which the phone web app is served under.
    pub dns: String,
    pub address: SocketAddr,
    busy: AtomicBool,
    encoder: Option<String>,
    state: watch::Sender<hosting::State>,
    /// Sent to authorized viewers so they can verify the host on the LAN.
    certificate: Vec<u8>,
    tickets: lan::Tickets,
}

impl Shared {
    fn info(&self) -> HostInfo {
        HostInfo {
            name: self.name.clone(),
            os: std::env::consts::OS.to_string(),
            busy: self.busy.load(Ordering::Relaxed),
        }
    }

    fn ready(&self) {
        publish(&self.state, hosting::State::Ready(self.address.to_string()));
    }

    /// Takes the single desktop session slot, if it is free.
    pub(crate) fn claim(&self, device: &str) -> Option<BusyGuard<'_>> {
        if self.busy.swap(true, Ordering::AcqRel) {
            return None;
        }
        publish(&self.state, hosting::State::Busy(device.to_string()));
        Some(BusyGuard(self))
    }
}

pub(crate) struct BusyGuard<'a>(&'a Shared);
impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.ready();
        self.0.busy.store(false, Ordering::Release);
    }
}

async fn handle(
    incoming: quinn::Incoming,
    shared: Arc<Shared>,
    slot: tokio::sync::OwnedSemaphorePermit,
) -> Result<()> {
    let ip: IpAddr = incoming.remote_address().ip().to_canonical();
    // LAN viewers carry no identity; they must redeem a ticket issued over Tailscale.
    let peer = if matches!(ip, IpAddr::V4(ip) if lan::is_lan(ip)) {
        None
    } else {
        if !tailnet::is_tailnet_ip(ip) {
            incoming.refuse();
            return Ok(());
        }
        match tailnet::authorize(ip, shared.owner).await {
            Ok(peer) => Some(peer),
            Err(e) => {
                log::debug!("refused {ip}: {e:#}");
                incoming.refuse();
                return Ok(());
            }
        }
    };
    let (conn, mut send, recv, hello) = tokio::time::timeout(Duration::from_secs(5), async {
        let conn = incoming.await?;
        let (send, mut recv) = conn.accept_bi().await?;
        let hello: Hello = proto::read_msg(&mut recv)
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
        (Some(_), Request::Probe) => return reply(&mut send, Reply::Info(shared.info())).await,
        (Some(_), Request::Library(request)) => {
            return library::serve(conn, send, recv, request).await;
        }
        (Some(peer), Request::Files) => {
            let response = match transfer::folder() {
                Ok(folder) => Reply::Files {
                    host: shared.name.clone(),
                    folder: folder.display().to_string(),
                },
                Err(e) => Reply::Refused(format!("{e:#}")),
            };
            let accepted = matches!(response, Reply::Files { .. });
            reply(&mut send, response).await?;
            if accepted {
                transfer::receive_all(conn, peer.device).await;
            }
            return Ok(());
        }
        (Some(_), Request::EthernetPair) => {
            return reply(
                &mut send,
                Reply::Refused("update ORD on this device to connect over the LAN".into()),
            )
            .await;
        }
        (Some(peer), Request::LanPair) => {
            let addresses: Vec<Ipv4Addr> = lan::addresses().into_iter().map(|a| a.1).collect();
            let response = if addresses.is_empty() {
                Reply::Refused("the host has no LAN address".into())
            } else {
                match shared.tickets.issue(peer.device) {
                    Ok(ticket) => Reply::LanPair(proto::LanPair {
                        addresses,
                        certificate: shared.certificate.clone(),
                        ticket,
                    }),
                    Err(e) => Reply::Refused(e.to_string()),
                }
            };
            return reply(&mut send, response).await;
        }
        (Some(peer), Request::Session { profile }) => {
            log::debug!("{} signed in as {}", peer.device, peer.login);
            (profile, peer.device)
        }
        (None, Request::LanSession { profile, ticket }) => {
            let Some(device) = shared.tickets.redeem(ticket) else {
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
    let Some(_busy) = shared.claim(&device) else {
        return reply(&mut send, Reply::Refused("already in a session".into())).await;
    };
    log::info!("{device} requested {profile}");
    let result = session(&conn, send, recv, profile, &shared, device).await;
    match &result {
        Ok(()) => conn.close(0u32.into(), b"desktop session ended"),
        Err(e) => {
            let reason = format!("{e:#}");
            log::warn!("desktop session ended: {reason}");
            conn.close(1u32.into(), reason.as_bytes());
        }
    }
    result
}

async fn reply(send: &mut quinn::SendStream, reply: Reply) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(2), async {
        proto::write_msg(send, &reply).await?;
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

pub(crate) struct Frame {
    pub(crate) timestamp_us: u64,
    pub(crate) keyframe: bool,
    pub(crate) data: Bytes,
}

/// Drops delta frames until the next keyframe, and asks the encoder for one.
/// Needed whenever a frame is skipped, since later frames depend on it.
#[derive(Clone)]
pub(crate) struct KeyframeGate {
    waiting: Arc<AtomicBool>,
    sink: AppSink,
}

impl KeyframeGate {
    pub(crate) fn request(&self) {
        if !self.waiting.swap(true, Ordering::AcqRel) {
            let event = gstreamer_video::UpstreamForceKeyUnitEvent::builder()
                .all_headers(true)
                .build();
            self.sink.send_event(event);
        }
    }

    /// Returns false if this frame must be skipped.
    fn admit(&self, keyframe: bool) -> bool {
        if keyframe {
            self.waiting.store(false, Ordering::Release);
            true
        } else {
            !self.waiting.load(Ordering::Acquire)
        }
    }
}

struct Video {
    _pipe: Pipe,
    gate: KeyframeGate,
    encoder: String,
    width: u32,
    height: u32,
    errors: mpsc::UnboundedReceiver<String>,
}

/// Tries each encoder in turn until one actually produces a frame.
fn start_video(
    encoder: Option<String>,
    profile: Profile,
    clock: Instant,
    frames: mpsc::Sender<Frame>,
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
        match try_video(enc, profile, clock, frames.clone(), budget, cancelled) {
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
    profile: Profile,
    clock: Instant,
    frames: mpsc::Sender<Frame>,
    budget: Duration,
    cancelled: &AtomicBool,
) -> Result<Video> {
    let deadline = Instant::now() + budget;
    let mut pipe = Pipe::parse(&media::host_video(encoder, profile))?;
    media::configure_encoder(&pipe.get("enc")?, encoder, profile);
    let sink = pipe
        .get("sink")?
        .downcast::<AppSink>()
        .map_err(|_| anyhow!("sink is not an appsink"))?;
    let gate = KeyframeGate {
        waiting: Arc::new(AtomicBool::new(false)),
        sink: sink.clone(),
    };

    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(u32, u32), String>>(2);
    let first = Mutex::new(Some(ready_tx.clone()));
    let cb_gate = gate.clone();
    sink.set_callbacks(
        AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(tx) = first.lock().unwrap().take() {
                    let size = sample.caps().and_then(|c| c.structure(0)).and_then(|s| {
                        Some((
                            s.get::<i32>("width").ok()? as u32,
                            s.get::<i32>("height").ok()? as u32,
                        ))
                    });
                    let _ = tx
                        .try_send(size.ok_or_else(|| "encoder reported no frame size".to_string()));
                }
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                let keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                if !cb_gate.admit(keyframe) {
                    return Ok(gst::FlowSuccess::Ok);
                }
                let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                let frame = Frame {
                    timestamp_us: clock.elapsed().as_micros() as u64,
                    keyframe,
                    data: Bytes::copy_from_slice(map.as_slice()),
                };
                if let Err(mpsc::error::TrySendError::Full(_)) = frames.try_send(frame) {
                    // The network can't keep up. Skip ahead rather than queue.
                    cb_gate.request();
                }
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
    Ok(Video {
        _pipe: pipe,
        gate,
        encoder: encoder.to_string(),
        width,
        height,
        errors: error_rx,
    })
}

/// Receives each Opus packet with its session timestamp.
pub(crate) type AudioOut = Box<dyn Fn(u64, &[u8]) + Send + Sync>;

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

/// What the injector replays on this computer.
pub(crate) enum Action {
    Input(Input),
    /// Typed text, from a phone's on-screen keyboard.
    Text(String),
}

/// Encoded frames, with the delay limit applied.
pub(crate) struct Frames {
    rx: mpsc::Receiver<Frame>,
    gate: KeyframeGate,
    clock: Instant,
    max_age: Duration,
    skipping: bool,
}

impl Frames {
    /// The next frame worth sending. Frames that waited too long are dropped,
    /// along with later delta frames, until a fresh keyframe arrives.
    pub(crate) async fn next(&mut self) -> Option<Frame> {
        loop {
            let frame = self.rx.recv().await?;
            let age = self
                .clock
                .elapsed()
                .saturating_sub(Duration::from_micros(frame.timestamp_us));
            if age > self.max_age || (self.skipping && !frame.keyframe) {
                self.skipping = true;
                self.gate.request();
                continue;
            }
            self.skipping = false;
            return Some(frame);
        }
    }
}

/// Capture failures that end the session.
pub(crate) struct Failures {
    video: mpsc::UnboundedReceiver<String>,
    audio: mpsc::UnboundedReceiver<String>,
    audio_on: bool,
}

impl Failures {
    pub(crate) async fn next(&mut self) -> anyhow::Error {
        tokio::select! {
            Some(e) = self.video.recv() => anyhow!("video stopped: {e}"),
            Some(e) = self.audio.recv(), if self.audio_on => anyhow!("audio stopped: {e}"),
            else => std::future::pending().await,
        }
    }
}

/// A running desktop capture and input injector, whatever the viewer's transport.
pub(crate) struct Desktop {
    pub frames: Frames,
    pub gate: KeyframeGate,
    pub input: mpsc::Sender<Action>,
    pub failures: Failures,
    pub accepted: proto::Session,
    /// The reply to the viewer must be sent by this time.
    pub deadline: tokio::time::Instant,
    pipes: (Pipe, Option<Pipe>),
    cancelled: Arc<AtomicBool>,
    injector: std::thread::JoinHandle<()>,
}

pub(crate) enum Startup {
    Ready(Box<Desktop>),
    Refused(String),
    /// The viewer left during startup.
    Closed,
}

impl Desktop {
    /// Starts capture, audio and input within the shared startup budget.
    pub(crate) async fn start(
        shared: &Shared,
        profile: Profile,
        audio_out: AudioOut,
        closed: impl Future<Output = ()>,
    ) -> Startup {
        tokio::pin!(closed);
        let clock = Instant::now();
        let (frames_tx, frames_rx) = mpsc::channel::<Frame>(4);
        let (audio_failed, audio_errors) = mpsc::unbounded_channel::<String>();
        let cancelled = Arc::new(AtomicBool::new(false));
        let encoder = shared.encoder.clone();
        let mut startup = tokio::task::spawn_blocking({
            let cancelled = cancelled.clone();
            move || {
                let video = start_video(encoder, profile, clock, frames_tx, &cancelled)?;
                if cancelled.load(Ordering::Acquire) {
                    bail!("session ended during startup");
                }
                let audio = start_audio(profile, clock, audio_out, audio_failed);
                Ok::<_, anyhow::Error>((video, audio))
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
        let (video, audio) = match result {
            Ok(media) => media,
            Err(e) => return Startup::Refused(format!("{e:#}")),
        };
        let Video {
            _pipe: video_pipe,
            gate,
            encoder,
            width,
            height,
            errors,
        } = video;

        let screen = (width, height);
        let (input, input_rx) = mpsc::channel::<Action>(128);
        let (ready, input_ready) = oneshot::channel();
        let injector = std::thread::spawn({
            let cancelled = cancelled.clone();
            move || inject(input_rx, screen, ready, cancelled)
        });
        let fps = profile.fps();
        let desktop = Desktop {
            frames: Frames {
                rx: frames_rx,
                gate: gate.clone(),
                clock,
                max_age: Duration::from_millis(profile.max_send_age_ms()),
                skipping: false,
            },
            gate,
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
        };
        let input_ready = tokio::select! {
            result = tokio::time::timeout_at(deadline, input_ready) => result,
            _ = &mut closed => {
                desktop.stop().await;
                return Startup::Closed;
            }
        };
        let issue = match input_ready {
            Ok(Ok(Ok(()))) => None,
            Ok(Ok(Err(e))) => Some(e),
            _ => Some("keyboard and mouse initialization timed out".into()),
        };
        if let Some(issue) = issue {
            desktop.stop().await;
            return Startup::Refused(issue);
        }
        log::info!(
            "streaming {width}x{height} at up to {fps} fps with {}",
            desktop.accepted.encoder
        );
        Startup::Ready(Box::new(desktop))
    }

    /// Stops capture and waits for the injector to release held keys.
    pub(crate) async fn stop(self) {
        let Desktop {
            pipes,
            cancelled,
            input,
            injector,
            ..
        } = self;
        cancelled.store(true, Ordering::Release);
        drop(input);
        let _ = tokio::task::spawn_blocking(move || {
            drop(pipes);
            let _ = injector.join();
        })
        .await;
    }
}

async fn session(
    conn: &quinn::Connection,
    mut ctl_send: quinn::SendStream,
    mut ctl_recv: quinn::RecvStream,
    profile: Profile,
    shared: &Shared,
    device: String,
) -> Result<()> {
    let audio: AudioOut = {
        let conn = conn.clone();
        // Lost audio packets are concealed by the decoder, so unreliable
        // datagrams are the right fit.
        Box::new(move |ts, opus| {
            let _ = conn.send_datagram(proto::encode_audio(ts, opus));
        })
    };
    let closed = async {
        conn.closed().await;
    };
    let mut desktop = match Desktop::start(shared, profile, audio, closed).await {
        Startup::Ready(desktop) => *desktop,
        Startup::Refused(why) => return reply(&mut ctl_send, Reply::Refused(why)).await,
        Startup::Closed => return Ok(()),
    };
    let result = async {
        let accepted = Reply::Accepted(desktop.accepted.clone());
        tokio::time::timeout_at(
            desktop.deadline + Duration::from_secs(1),
            proto::write_msg(&mut ctl_send, &accepted),
        )
        .await??;

        let Desktop {
            frames,
            gate,
            input,
            failures,
            ..
        } = &mut desktop;
        let writer = async {
            let mut out = conn.open_uni().await?;
            while let Some(frame) = frames.next().await {
                let header = VideoHeader {
                    len: frame.data.len() as u32,
                    timestamp_us: frame.timestamp_us,
                    keyframe: frame.keyframe,
                };
                out.write_all(&header.encode()).await?;
                out.write_all(&frame.data).await?;
            }
            anyhow::Ok(())
        };

        let control = async {
            while let Some(msg) = proto::read_msg::<ClientControl>(&mut ctl_recv).await? {
                match msg {
                    ClientControl::RequestKeyframe => gate.request(),
                }
            }
            // The client closed its control stream; keep the session going.
            std::future::pending::<()>().await;
            anyhow::Ok(())
        };

        let input = async {
            let mut recv = conn.accept_uni().await?;
            while let Some(msg) = proto::read_msg::<Input>(&mut recv).await? {
                if input.send(Action::Input(msg)).await.is_err() {
                    bail!("input injection stopped");
                }
            }
            anyhow::Ok(())
        };

        let result = tokio::select! {
            reason = conn.closed() => {
                log::debug!("connection closed: {reason}");
                Ok(())
            }
            r = writer => r.context("sending video"),
            r = control => r.context("control stream"),
            r = input => r.context("receiving input"),
            // Files dropped on the viewer's window. Returns once the connection closes.
            () = transfer::receive_all(conn.clone(), device) => Ok(()),
            e = failures.next() => Err(e),
        };
        // A client hanging up shows up first as a failed read on some stream.
        match (result, conn.close_reason()) {
            (Err(_), Some(quinn::ConnectionError::ApplicationClosed(_))) => Ok(()),
            (r, _) => r,
        }
    }
    .await;
    desktop.stop().await;
    result
}

/// Replays the client's keyboard and mouse on this computer.
fn inject(
    mut rx: mpsc::Receiver<Action>,
    screen: (u32, u32),
    ready: oneshot::Sender<Result<(), String>>,
    cancelled: Arc<AtomicBool>,
) {
    let settings = enigo::Settings {
        linux_delay: 0,
        ..Default::default()
    };
    let mut enigo = match Enigo::new(&settings) {
        Ok(enigo) => enigo,
        Err(e) => {
            let _ = ready.send(Err(format!(
                "cannot control the desktop's keyboard and mouse; check input permissions: {e}"
            )));
            return;
        }
    };
    if ready.send(Ok(())).is_err() {
        return;
    }
    let mut keys: HashSet<u16> = HashSet::new();
    let mut buttons: HashSet<MouseButton> = HashSet::new();

    while let Some(action) = rx.blocking_recv() {
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        let msg = match action {
            Action::Input(msg) => msg,
            Action::Text(text) => {
                if let Err(e) = enigo.text(&text) {
                    log::debug!("typing {} characters failed: {e}", text.chars().count());
                }
                continue;
            }
        };
        log::trace!("input {msg:?}");
        let result = match msg {
            Input::MouseAbs { x, y } => {
                let w = screen.0.max(1) as f32;
                let h = screen.1.max(1) as f32;
                let px = (x.clamp(0.0, 1.0) * (w - 1.0)).round() as i32;
                let py = (y.clamp(0.0, 1.0) * (h - 1.0)).round() as i32;
                enigo.move_mouse(px, py, Coordinate::Abs)
            }
            Input::MouseRel { dx, dy } => enigo.move_mouse(dx, dy, Coordinate::Rel),
            Input::Button { button, down } => {
                if down {
                    buttons.insert(button)
                } else {
                    buttons.remove(&button)
                };
                enigo.button(to_enigo_button(button), direction(down))
            }
            Input::Scroll { dx, dy } => {
                let v = if dy != 0 {
                    enigo.scroll(dy, Axis::Vertical)
                } else {
                    Ok(())
                };
                v.and_then(|_| {
                    if dx != 0 {
                        enigo.scroll(dx, Axis::Horizontal)
                    } else {
                        Ok(())
                    }
                })
            }
            Input::Key { code, down } => match native_key(code) {
                Some(raw) => {
                    if down {
                        keys.insert(raw)
                    } else {
                        keys.remove(&raw)
                    };
                    enigo.raw(raw, direction(down))
                }
                None => {
                    log::debug!("no native key for {code:?}");
                    Ok(())
                }
            },
            Input::ReleaseAll => {
                release(&mut enigo, &mut keys, &mut buttons);
                Ok(())
            }
        };
        if let Err(e) = result {
            log::debug!("input {msg:?} failed: {e}");
        }
    }
    release(&mut enigo, &mut keys, &mut buttons);
}

fn release(enigo: &mut Enigo, keys: &mut HashSet<u16>, buttons: &mut HashSet<MouseButton>) {
    for raw in keys.drain() {
        let _ = enigo.raw(raw, Direction::Release);
    }
    for b in buttons.drain() {
        let _ = enigo.button(to_enigo_button(b), Direction::Release);
    }
}

fn direction(down: bool) -> Direction {
    if down {
        Direction::Press
    } else {
        Direction::Release
    }
}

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
}
