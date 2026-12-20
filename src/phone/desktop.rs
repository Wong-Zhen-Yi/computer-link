//! A computer's desktop in a phone's or tablet's browser.
//!
//! The power service joins the chosen host as an ordinary viewer and passes
//! its H.264 and Opus on to the browser over WebRTC without decoding them.
//! Input comes back on a data channel. WebRTC works on a plain `http://` page
//! when it only receives, so none of this needs a certificate.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::SdpOffer;
use str0m::channel::ChannelId;
use str0m::format::Codec;
use str0m::media::{Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::rtp::Extension;
use str0m::{Candidate, Event, IceConnectionState, Input as RtcInput, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use winit::keyboard::KeyCode;

use crate::lan::Route;
use crate::pacer::{Arrival, Feedback, Receiver};
use crate::profile::Profile;
use crate::proto::{self, GamepadState, Input, MouseButton, VideoFrame};
use crate::{client, framelink};

/// Desktops open at once through this computer.
const MAX_SESSIONS: usize = 4;
/// The browser must finish connecting within this.
const CONNECT_WITHIN: Duration = Duration::from_secs(20);
const JOIN_WITHIN: Duration = Duration::from_secs(25);
const FEEDBACK_EVERY: Duration = Duration::from_millis(50);
/// Assumed until the browser's reports say otherwise.
const START_KBPS: u64 = 10_000;
const WANT_KBPS: u64 = 25_000;
/// Video waiting for the phone's link longer than this is skipped to a
/// keyframe, once less than `RESUME_BELOW` still waits.
const SKIP_ABOVE: Duration = Duration::from_millis(500);
const RESUME_BELOW: Duration = Duration::from_millis(120);
const KEYFRAME_EVERY: Duration = Duration::from_millis(300);
/// The largest pointer picture worth a data-channel message.
const MAX_POINTER: usize = 48 * 1024;

static SESSIONS: AtomicUsize = AtomicUsize::new(0);
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ActiveSessionInfo {
    pub id: String,
    pub address: Ipv4Addr,
    pub port: u16,
    pub name: String,
    pub profile: String,
    pub view_only: bool,
    pub started_unix: u64,
}

struct ActiveEntry {
    info: ActiveSessionInfo,
    stop: Option<oneshot::Sender<()>>,
}

fn registry() -> &'static Mutex<HashMap<String, ActiveEntry>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, ActiveEntry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn list_sessions() -> Vec<ActiveSessionInfo> {
    let mut list: Vec<_> = registry()
        .lock()
        .unwrap()
        .values()
        .map(|e| e.info.clone())
        .collect();
    list.sort_by_key(|s| s.started_unix);
    list
}

pub(crate) fn close_session(id: &str) -> bool {
    let entry = registry().lock().unwrap().remove(id);
    if let Some(mut entry) = entry {
        if let Some(tx) = entry.stop.take() {
            let _ = tx.send(());
        }
        true
    } else {
        false
    }
}

struct SessionGuard(String);
impl Drop for SessionGuard {
    fn drop(&mut self) {
        registry().lock().unwrap().remove(&self.0);
    }
}

/// Whether a browser is showing a desktop through this service.
pub fn in_use() -> bool {
    SESSIONS.load(Ordering::Relaxed) > 0
}

struct Slot;

#[derive(Debug)]
pub(super) struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Too many desktops are open on this panel.")
    }
}

impl std::error::Error for Busy {}

impl Slot {
    fn take() -> Result<Self> {
        SESSIONS
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < MAX_SESSIONS).then_some(n + 1)
            })
            .map(|_| Self)
            .map_err(|_| Busy.into())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        SESSIONS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What the page sends to open a desktop.
#[derive(Deserialize)]
pub struct Offer {
    pub address: Ipv4Addr,
    port: NonZeroU16,
    monitor: Option<u32>,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    fps: Option<String>,
    #[serde(default)]
    view_only: bool,
    #[serde(default)]
    name: Option<String>,
    sdp: String,
}

#[derive(Clone, Copy)]
struct SessionPrefs {
    profile: Profile,
    max_fps: u32,
    view_only: bool,
}

impl SessionPrefs {
    fn from_offer(offer: &Offer) -> Self {
        let profile = match offer.profile.as_deref() {
            Some("game") => Profile::Game,
            _ => Profile::Work,
        };
        let max_fps = match offer.fps.as_deref() {
            Some("120") => 120,
            Some("60") => 60,
            _ => match profile {
                Profile::Game => 120,
                Profile::Work | Profile::Video => 60,
            },
        };
        Self {
            profile,
            max_fps,
            view_only: offer.view_only,
        }
    }
}

/// Answers the browser's offer and serves the desktop in the background.
/// `local` is this computer's Tailscale address and `phone` the browser's.
pub async fn start(offer: Offer, local: IpAddr, phone: IpAddr) -> Result<String> {
    let slot = Slot::take()?;
    let prefs = SessionPrefs::from_offer(&offer);
    let display_name = offer
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| offer.address.to_string());
    let (sdp, candidates) = take_candidates(&offer.sdp, phone);
    log::info!("browser at {phone} offered UDP candidates {candidates:?}");
    ensure!(
        !candidates.is_empty(),
        "The browser didn't offer a connection. Reload the page and try again."
    );
    let sdp = SdpOffer::from_sdp_string(&sdp).context("The browser's offer makes no sense.")?;

    let socket = UdpSocket::bind(SocketAddr::new(local, 0))
        .await
        .context("could not open a UDP port")?;
    let local = socket.local_addr()?;
    let mut config = RtcConfig::new()
        .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
        .clear_codecs()
        .enable_opus(true, false)
        .enable_h264(true)
        .enable_bwe(Some(Bitrate::kbps(START_KBPS)));
    config.extension_map().set(5, Extension::PlayoutDelay);
    let mut rtc = config.build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local, "udp")?);
    // Reaching out to the browser first also opens this computer's firewall
    // for its replies, so this needs no rule of its own.
    for candidate in candidates {
        rtc.add_remote_candidate(Candidate::host(candidate, "udp")?);
    }
    let answer = rtc
        .sdp_api()
        .accept_offer(sdp)
        .context("could not answer the browser")?;
    rtc.bwe()
        .set_bitrate(Bitrate::kbps(0), Bitrate::kbps(WANT_KBPS));
    let target = SocketAddr::new(offer.address.into(), offer.port.get());
    let session_id = format!("d{}", NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed));
    let (stop_tx, stop_rx) = oneshot::channel();
    let started_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    registry().lock().unwrap().insert(
        session_id.clone(),
        ActiveEntry {
            info: ActiveSessionInfo {
                id: session_id.clone(),
                address: offer.address,
                port: offer.port.get(),
                name: display_name,
                profile: match prefs.profile {
                    Profile::Game => "game".into(),
                    Profile::Work | Profile::Video => "work".into(),
                },
                view_only: prefs.view_only,
                started_unix,
            },
            stop: Some(stop_tx),
        },
    );
    tokio::spawn(async move {
        let _slot = slot;
        let _guard = SessionGuard(session_id);
        let bridge = Bridge::new(rtc, socket, local, target, offer.monitor, prefs, stop_rx);
        match bridge.run().await {
            Ok(why) => log::info!("browser desktop on {target} ended: {why}"),
            Err(e) => log::warn!("browser desktop on {target} failed: {e:#}"),
        }
    });
    Ok(answer.to_sdp_string())
}

/// Splits the browser's UDP candidates off its offer. Browsers hide their
/// addresses behind `.local` names on pages like this one, but the port is
/// real and the address is the one the request came from.
fn take_candidates(sdp: &str, phone: IpAddr) -> (String, Vec<SocketAddr>) {
    let mut rest = String::with_capacity(sdp.len());
    let mut found = Vec::new();
    for line in sdp.lines() {
        let Some(candidate) = line.strip_prefix("a=candidate:") else {
            rest.push_str(line);
            rest.push_str("\r\n");
            continue;
        };
        let fields: Vec<&str> = candidate.split_whitespace().collect();
        if let [_, _, transport, _, _, port, "typ", "host", ..] = fields[..]
            && transport.eq_ignore_ascii_case("udp")
            && let Ok(port) = port.parse::<NonZeroU16>()
        {
            let address = SocketAddr::new(phone, port.get());
            if !found.contains(&address) && found.len() < 8 {
                found.push(address);
            }
        }
    }
    (rest, found)
}

/// What the page sends on the data channel.
#[derive(Debug, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum PageInput {
    Move {
        x: f32,
        y: f32,
    },
    Button {
        b: MouseButton,
        down: bool,
    },
    Scroll {
        dx: i32,
        dy: i32,
    },
    Key {
        code: KeyCode,
        down: bool,
    },
    Text {
        text: String,
    },
    Clipboard {
        text: String,
    },
    Pad {
        id: u8,
        buttons: u16,
        lx: i16,
        ly: i16,
        rx: i16,
        ry: i16,
        lt: u8,
        rt: u8,
    },
    PadOff {
        id: u8,
    },
    Release,
    Keyframe,
}

impl PageInput {
    fn into_input(self) -> Option<Input> {
        Some(match self {
            Self::Move { x, y } => Input::MouseAbs {
                x: x.clamp(0.0, 1.0),
                y: y.clamp(0.0, 1.0),
            },
            Self::Button { b, down } => Input::Button { button: b, down },
            Self::Scroll { dx, dy } => Input::Scroll {
                dx: dx.clamp(-50, 50),
                dy: dy.clamp(-50, 50),
            },
            Self::Key { code, down } => Input::Key { code, down },
            Self::Text { text } if text.len() > 4096 => return None,
            Self::Text { text } => Input::Text { text },
            Self::Release => Input::ReleaseAll,
            Self::Keyframe | Self::Clipboard { .. } | Self::Pad { .. } | Self::PadOff { .. } => {
                return None;
            }
        })
    }
}

/// Estimates how much video waits for the phone's link, from what was sent
/// and what the link is thought to carry. The host's pacer lowers the bitrate
/// when this grows.
struct Backlog {
    bits: f64,
    kbps: f64,
    at: Instant,
}

impl Backlog {
    fn new(now: Instant) -> Self {
        Self {
            bits: 0.0,
            kbps: START_KBPS as f64,
            at: now,
        }
    }

    fn drain(&mut self, now: Instant) {
        let passed = now.saturating_duration_since(self.at);
        self.at = now;
        self.bits = (self.bits - passed.as_secs_f64() * self.kbps * 1000.0).max(0.0);
    }

    fn delay(&mut self, now: Instant) -> Duration {
        self.drain(now);
        Duration::from_secs_f64((self.bits / (self.kbps * 1000.0)).min(10.0))
    }

    fn sent(&mut self, now: Instant, bytes: usize) {
        self.drain(now);
        self.bits += bytes as f64 * 8.0;
    }

    fn link(&mut self, now: Instant, kbps: f64) {
        self.drain(now);
        self.kbps = kbps.max(100.0);
    }
}

/// The session with the host.
struct Host {
    conn: quinn::Connection,
    frames: framelink::Frames,
    pointer: mpsc::UnboundedReceiver<Vec<u8>>,
    input: mpsc::UnboundedSender<Input>,
    clipboard_in: mpsc::UnboundedReceiver<String>,
    clipboard_out: Option<mpsc::UnboundedSender<String>>,
    gamepad_supported: bool,
    connected_pads: u8,
    receiver: Receiver,
    started: Instant,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"browser closed");
    }
}

async fn join(
    target: SocketAddr,
    monitor: Option<u32>,
    prefs: SessionPrefs,
) -> Result<(Box<Host>, proto::Session)> {
    let profile = prefs.profile;
    let located = client::locate(&target.ip().to_string(), target.port()).await?;
    let viewer = proto::Viewer {
        max_fps: prefs.max_fps,
        cursor: true,
    };
    let (conn, session, control, _, (_, _, media, gamepad)) = client::connect(
        &located,
        profile,
        viewer,
        Route::Tailscale,
        monitor,
        true,
        false,
    )
    .await?;
    let (frames, shapes, _) =
        framelink::accept(conn.clone(), media.timings, profile.reorder_policy(), None);
    let (shape, pointer) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let Ok(mut recv) = shapes.await else { return };
        while let Ok(Some(cursor)) = proto::read_msg::<proto::Cursor>(&mut recv).await {
            if shape.send(pointer_message(&cursor)).is_err() {
                return;
            }
        }
    });
    let (input, inputs) = mpsc::unbounded_channel();
    tokio::spawn(client::send_input(conn.clone(), inputs));

    let (clip_in_tx, clipboard_in) = mpsc::unbounded_channel();
    let (clip_out_tx, mut clip_out_rx) = mpsc::unbounded_channel::<String>();
    let clipboard_out = if prefs.view_only {
        drop(control);
        None
    } else {
        let (mut send, mut recv) = control;
        tokio::spawn(async move {
            let Ok(Some(proto::HostControl::ClipboardAvailable)) =
                proto::read_msg::<proto::HostControl>(&mut recv).await
            else {
                return;
            };
            if proto::write_msg(&mut send, &proto::ClientControl::EnableClipboard)
                .await
                .is_err()
            {
                return;
            }
            let reader = async {
                while let Ok(Some(text)) = proto::read_msg::<String>(&mut recv).await {
                    if text.len() <= crate::clipboard::MAX_TEXT && clip_in_tx.send(text).is_err() {
                        break;
                    }
                }
            };
            let writer = async {
                while let Some(text) = clip_out_rx.recv().await {
                    if text.len() <= crate::clipboard::MAX_TEXT
                        && proto::write_msg(&mut send, &text).await.is_err()
                    {
                        break;
                    }
                }
            };
            tokio::select! {
                _ = reader => {}
                _ = writer => {}
            }
        });
        Some(clip_out_tx)
    };

    Ok((
        Box::new(Host {
            conn,
            frames,
            pointer,
            input,
            clipboard_in,
            clipboard_out,
            gamepad_supported: gamepad.supported && !prefs.view_only,
            connected_pads: 0,
            receiver: Receiver::new(profile),
            started: Instant::now(),
        }),
        session,
    ))
}

/// A pointer shape as the page reads it: kind, id, then for a new shape its
/// size, hot spot and RGBA pixels. All numbers are little-endian.
fn pointer_message(cursor: &proto::Cursor) -> Vec<u8> {
    match cursor {
        proto::Cursor::Shape {
            id,
            width,
            height,
            hot_x,
            hot_y,
            rgba,
        } if rgba.len() <= MAX_POINTER => {
            let mut out = Vec::with_capacity(17 + rgba.len());
            out.push(0);
            out.extend(id.to_le_bytes());
            for n in [width, height, hot_x, hot_y] {
                out.extend(n.to_le_bytes());
            }
            out.extend(rgba);
            out
        }
        // Too large to pass on: the page falls back to its own arrow.
        proto::Cursor::Shape { id, .. } | proto::Cursor::Show { id } => {
            let mut out = vec![1];
            out.extend(id.to_le_bytes());
            out
        }
    }
}

type Joining = tokio::task::JoinHandle<Result<(Box<Host>, proto::Session)>>;

struct Bridge {
    rtc: Rtc,
    socket: UdpSocket,
    local: SocketAddr,
    target: SocketAddr,
    monitor: Option<u32>,
    prefs: SessionPrefs,
    stop: Option<oneshot::Receiver<()>>,
    video: Option<Mid>,
    audio: Option<Mid>,
    channel: Option<ChannelId>,
    joining: Option<Joining>,
    host: Option<Box<Host>>,
    backlog: Backlog,
    /// Skipping video until the next keyframe.
    skipping: bool,
    want_keyframe: bool,
    asked_keyframe: Option<Instant>,
    ended: Option<End>,
}

struct End {
    why: String,
    retry: bool,
}

enum Wake {
    Packet(usize, SocketAddr),
    Timeout,
    Joined(Result<(Box<Host>, proto::Session)>),
    Frame(Option<(u64, VideoFrame, Duration)>),
    Audio(bytes::Bytes),
    Pointer(Vec<u8>),
    Clipboard(String),
    Feedback,
    HostEnded,
    ConnectExpired,
    StopRequested,
}

impl Bridge {
    fn new(
        rtc: Rtc,
        socket: UdpSocket,
        local: SocketAddr,
        target: SocketAddr,
        monitor: Option<u32>,
        prefs: SessionPrefs,
        stop: oneshot::Receiver<()>,
    ) -> Self {
        Self {
            rtc,
            socket,
            local,
            target,
            monitor,
            prefs,
            stop: Some(stop),
            video: None,
            audio: None,
            channel: None,
            joining: None,
            host: None,
            backlog: Backlog::new(Instant::now()),
            skipping: false,
            want_keyframe: false,
            asked_keyframe: None,
            ended: None,
        }
    }

    /// Runs until either side leaves. Returns why it ended.
    async fn run(mut self) -> Result<String> {
        let result = self.serve().await;
        if let Some(joining) = self.joining.take() {
            joining.abort();
        }
        let end = match &result {
            Ok(end) => end,
            Err(error) => &End {
                why: format!("{error:#}"),
                retry: error.is::<tokio::time::error::Elapsed>()
                    || error
                        .downcast_ref::<quinn::ConnectionError>()
                        .is_some_and(|e| closed(e).retry),
            },
        };
        // Release the host before telling the page, so it can connect again.
        self.host = None;
        self.tell(&serde_json::json!({ "t": "ended", "why": end.why, "retry": end.retry }));
        let until = Instant::now() + Duration::from_millis(500);
        while Instant::now() < until && self.rtc.is_alive() {
            let Ok(deadline) = self.flush(false).await else {
                break;
            };
            let mut buf = [0; 2000];
            let wake = tokio::select! {
                got = self.socket.recv_from(&mut buf) => match got {
                    Ok((n, from)) => Wake::Packet(n, from),
                    Err(_) => break,
                },
                _ = tokio::time::sleep_until(deadline.min(until).into()) => Wake::Timeout,
            };
            let handled = match wake {
                Wake::Packet(n, from) => self.packet(&buf[..n], from),
                _ => self.timeout(),
            };
            if handled.is_err() {
                break;
            }
        }
        result.map(|end| end.why)
    }

    async fn serve(&mut self) -> Result<End> {
        let give_up = tokio::time::Instant::now() + CONNECT_WITHIN;
        let mut feedback = tokio::time::interval(FEEDBACK_EVERY);
        feedback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut buf = vec![0; 2000];
        loop {
            let deadline = self.flush(true).await?;
            if let Some(end) = self.ended.take() {
                return Ok(end);
            }
            if !self.rtc.is_alive() {
                return Ok(End {
                    why: "the browser disconnected".into(),
                    retry: true,
                });
            }
            let wake = {
                let Self {
                    socket,
                    joining,
                    host,
                    channel,
                    stop,
                    ..
                } = self;
                let stopped = async {
                    match stop {
                        Some(rx) => {
                            let _ = rx.await;
                        }
                        None => std::future::pending().await,
                    }
                };
                let joined = async {
                    match joining {
                        Some(task) => match task.await {
                            Ok(result) => result,
                            Err(e) => Err(e.into()),
                        },
                        None => std::future::pending().await,
                    }
                };
                let has_host = host.is_some();
                let from_host = async {
                    let Some(host) = host else {
                        return std::future::pending().await;
                    };
                    tokio::select! {
                        frame = host.frames.next() => match frame {
                            Ok(frame) => Wake::Frame(frame),
                            Err(_) => Wake::HostEnded,
                        },
                        audio = host.conn.read_datagram() => match audio {
                            Ok(audio) => Wake::Audio(audio),
                            Err(_) => Wake::HostEnded,
                        },
                        Some(shape) = host.pointer.recv() => Wake::Pointer(shape),
                        Some(text) = host.clipboard_in.recv() => Wake::Clipboard(text),
                    }
                };
                tokio::select! {
                    got = socket.recv_from(&mut buf) => match got {
                        Ok((n, from)) => Wake::Packet(n, from),
                        // Windows reports an earlier send's ICMP error here.
                        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                        Err(e) => return Err(e.into()),
                    },
                    _ = tokio::time::sleep_until(deadline.into()) => Wake::Timeout,
                    result = joined => Wake::Joined(result),
                    wake = from_host => wake,
                    _ = feedback.tick(), if has_host => Wake::Feedback,
                    _ = stopped => Wake::StopRequested,
                    _ = tokio::time::sleep_until(give_up), if channel.is_none() => {
                        Wake::ConnectExpired
                    }
                }
            };
            match wake {
                Wake::Packet(n, from) => self.packet(&buf[..n], from)?,
                Wake::Timeout => self.timeout()?,
                Wake::Joined(result) => {
                    self.joining = None;
                    let (host, session) = result?;
                    log::info!(
                        "showing {} ({}x{}) in a browser",
                        session.host.name,
                        session.width,
                        session.height
                    );
                    self.tell(&serde_json::json!({
                        "t": "ready",
                        "width": session.width,
                        "height": session.height,
                        "name": session.host.name,
                        "gamepad": host.gamepad_supported,
                        "clipboard": host.clipboard_out.is_some(),
                        "view_only": self.prefs.view_only,
                        "profile": match self.prefs.profile {
                            Profile::Game => "game",
                            Profile::Work | Profile::Video => "work",
                        },
                        "max_fps": self.prefs.max_fps,
                    }));
                    self.host = Some(host);
                }
                Wake::Frame(Some((id, frame, waited))) => self.frame(id, frame, waited)?,
                Wake::Frame(None) | Wake::HostEnded => return Ok(self.over()),
                Wake::Audio(packet) => self.audio(&packet),
                Wake::Pointer(shape) => self.send(true, &shape),
                Wake::Clipboard(text) => {
                    self.tell(&serde_json::json!({ "t": "clipboard", "text": text }));
                }
                Wake::Feedback => self.feedback(),
                Wake::StopRequested => {
                    self.stop = None;
                    return Ok(End {
                        why: "Session ended from the panel.".into(),
                        retry: false,
                    });
                }
                Wake::ConnectExpired => {
                    return Ok(End {
                        why: "the browser could not connect".into(),
                        retry: true,
                    });
                }
            }
        }
    }

    /// Why the host's connection ended.
    fn over(&self) -> End {
        match self.host.as_ref().and_then(|h| h.conn.close_reason()) {
            Some(e) => closed(&e),
            None => End {
                why: "the computer stopped sending its screen".into(),
                retry: true,
            },
        }
    }

    /// Sends whatever is due. During shutdown events cannot open a new host session.
    async fn flush(&mut self, handle_events: bool) -> Result<Instant> {
        loop {
            match self.rtc.poll_output()? {
                Output::Timeout(at) => return Ok(at),
                Output::Transmit(packet) => {
                    // A packet that can't go out now is one the network lost.
                    if let Err(e) = self
                        .socket
                        .send_to(&packet.contents, packet.destination)
                        .await
                    {
                        log::trace!("browser packet not sent: {e}");
                    }
                }
                Output::Event(event) if handle_events => self.event(event),
                Output::Event(_) => {}
            }
        }
    }

    fn packet(&mut self, contents: &[u8], source: SocketAddr) -> Result<()> {
        let Ok(contents) = contents.try_into() else {
            return Ok(());
        };
        let input = RtcInput::Receive(
            Instant::now(),
            Receive {
                proto: Protocol::Udp,
                source,
                destination: self.local,
                contents,
            },
        );
        if self.rtc.accepts(&input) {
            self.rtc.handle_input(input)?;
        }
        Ok(())
    }

    fn timeout(&mut self) -> Result<()> {
        self.rtc.handle_input(RtcInput::Timeout(Instant::now()))?;
        Ok(())
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::MediaAdded(media) => match media.kind {
                MediaKind::Video => self.video = Some(media.mid),
                MediaKind::Audio => self.audio = Some(media.mid),
            },
            // The browser is connected: only now take the desktop, so a
            // failed try never interrupts someone else's session.
            Event::ChannelOpen(id, _) if self.channel.is_none() => {
                self.channel = Some(id);
                let target = self.target;
                let monitor = self.monitor;
                let prefs = self.prefs;
                self.joining = Some(tokio::spawn(async move {
                    tokio::time::timeout(JOIN_WITHIN, join(target, monitor, prefs)).await?
                }));
            }
            Event::ChannelData(data) if !data.binary && self.channel == Some(data.id) => {
                self.page_input(&data.data);
            }
            Event::ChannelClose(id) if self.channel == Some(id) => {
                self.ended = Some(End {
                    why: "closed in the browser".into(),
                    retry: false,
                });
            }
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                self.ended = Some(End {
                    why: "the browser stopped answering".into(),
                    retry: true,
                });
            }
            Event::KeyframeRequest(_) => self.want_keyframe = true,
            Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. }) => {
                self.backlog
                    .link(Instant::now(), estimate.as_f64() / 1000.0);
            }
            _ => {}
        }
    }

    fn page_input(&mut self, data: &[u8]) {
        let Some(host) = &mut self.host else { return };
        match serde_json::from_slice::<PageInput>(data) {
            Ok(PageInput::Keyframe) => self.want_keyframe = true,
            Ok(PageInput::Clipboard { text }) => {
                if !self.prefs.view_only
                    && text.len() <= crate::clipboard::MAX_TEXT
                    && let Some(tx) = &host.clipboard_out
                {
                    let _ = tx.send(text);
                }
            }
            Ok(PageInput::Pad {
                id,
                buttons,
                lx,
                ly,
                rx,
                ry,
                lt,
                rt,
            }) => {
                if !host.gamepad_supported || id >= 4 {
                    return;
                }
                let bit = 1u8 << id;
                if host.connected_pads & bit == 0 {
                    host.connected_pads |= bit;
                    let _ = host.input.send(Input::GamepadConnect { id });
                }
                let _ = host.input.send(Input::GamepadState {
                    id,
                    state: GamepadState {
                        buttons,
                        left_x: lx,
                        left_y: ly,
                        right_x: rx,
                        right_y: ry,
                        left_trigger: lt,
                        right_trigger: rt,
                    },
                });
            }
            Ok(PageInput::PadOff { id }) => {
                if !host.gamepad_supported || id >= 4 {
                    return;
                }
                let bit = 1u8 << id;
                if host.connected_pads & bit != 0 {
                    host.connected_pads &= !bit;
                    let _ = host.input.send(Input::GamepadDisconnect { id });
                }
            }
            Ok(input) => {
                if self.prefs.view_only {
                    return;
                }
                if let Some(input) = input.into_input() {
                    let _ = host.input.send(input);
                }
            }
            Err(e) => log::debug!("ignored input from the page: {e}"),
        }
    }

    fn frame(&mut self, id: u64, frame: VideoFrame, waited: Duration) -> Result<()> {
        let now = Instant::now();
        let Some(host) = &mut self.host else {
            return Ok(());
        };
        let arrived = host.started.elapsed().saturating_sub(waited);
        let encoded = Duration::from_micros(frame.timestamp_us);
        let arrival = host
            .receiver
            .arrive(arrived, id, frame.keyframe, encoded, 0);
        if arrival != Arrival::Decode {
            return Ok(());
        }
        let delay = self.backlog.delay(now);
        if delay > SKIP_ABOVE {
            self.skipping = true;
        }
        if self.skipping {
            if !frame.keyframe || delay > RESUME_BELOW {
                // Asking while the link is still full would only fill it.
                self.want_keyframe |= delay <= RESUME_BELOW;
                return Ok(());
            }
            self.skipping = false;
        }
        self.backlog.sent(now, frame.data.len());
        let Some(writer) = self.video.and_then(|mid| self.rtc.writer(mid)) else {
            return Ok(());
        };
        let Some(pt) = writer
            .payload_params()
            .filter(|p| p.spec().codec == Codec::H264)
            // Only mode 1 can split a frame over several packets.
            .max_by_key(|p| p.spec().format.packetization_mode)
            .map(|p| p.pt())
        else {
            self.ended = Some(End {
                why: "this browser can't play H.264".into(),
                retry: false,
            });
            return Ok(());
        };
        let zero = MediaTime::from_millis(0);
        writer.playout_delay(zero, zero).write(
            pt,
            now,
            MediaTime::from_micros(frame.timestamp_us),
            frame.data.to_vec(),
        )?;
        Ok(())
    }

    fn audio(&mut self, packet: &[u8]) {
        let Some((timestamp_us, opus)) = proto::decode_audio(packet) else {
            return;
        };
        let Some(writer) = self.audio.and_then(|mid| self.rtc.writer(mid)) else {
            return;
        };
        let Some(pt) = writer
            .payload_params()
            .find(|p| p.spec().codec == Codec::Opus)
            .map(|p| p.pt())
        else {
            return;
        };
        let at = MediaTime::new(
            timestamp_us.saturating_mul(48) / 1000,
            Frequency::FORTY_EIGHT_KHZ,
        );
        if let Err(e) = writer.write(pt, Instant::now(), at, opus) {
            log::debug!("browser audio not sent: {e}");
        }
    }

    /// Reports to the host's pacer, as a viewer's window does.
    fn feedback(&mut self) {
        let now = Instant::now();
        let queued = self.backlog.delay(now);
        if self.skipping && queued <= RESUME_BELOW {
            self.want_keyframe = true;
        }
        let Some(host) = &mut self.host else { return };
        let asking = self.want_keyframe
            && (!self.skipping || queued <= RESUME_BELOW)
            && self
                .asked_keyframe
                .is_none_or(|at| now.duration_since(at) >= KEYFRAME_EVERY);
        let report = host.receiver.feedback(host.started.elapsed());
        if report.is_none() && !asking {
            return;
        }
        let report = report.unwrap_or(Feedback {
            queue_delay: queued,
            need_keyframe: false,
        });
        framelink::send_feedback(
            &host.conn,
            Feedback {
                queue_delay: report.queue_delay.max(queued),
                need_keyframe: report.need_keyframe || asking,
            },
        );
        if asking {
            self.want_keyframe = false;
            self.asked_keyframe = Some(now);
        }
    }

    fn tell(&mut self, message: &serde_json::Value) {
        self.send(false, message.to_string().as_bytes());
    }

    fn send(&mut self, binary: bool, data: &[u8]) {
        let Some(mut channel) = self.channel.and_then(|id| self.rtc.channel(id)) else {
            return;
        };
        if !matches!(channel.write(binary, data), Ok(true)) {
            log::debug!("the browser's data channel is full");
        }
    }
}

fn closed(e: &quinn::ConnectionError) -> End {
    match e {
        quinn::ConnectionError::ApplicationClosed(close) if !close.reason.is_empty() => End {
            why: String::from_utf8_lossy(&close.reason).into_owned(),
            retry: close.error_code == 0u32.into() && close.reason.as_ref() == b"host stopped",
        },
        quinn::ConnectionError::ApplicationClosed(close)
            if close.error_code == proto::TAKEN_OVER.into() =>
        {
            End {
                why: "another viewer took over this desktop".into(),
                retry: false,
            }
        }
        _ => End {
            why: format!("the connection to the computer ended ({e})"),
            retry: matches!(
                e,
                quinn::ConnectionError::TimedOut | quinn::ConnectionError::Reset
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_on_the_page_is_one_the_host_knows() {
        let page = include_str!("../../web/power/desktop.html");
        let codes: Vec<_> = ["data-key=\"", "data-mod=\""]
            .iter()
            .flat_map(|name| page.split(name).skip(1))
            .filter_map(|rest| rest.split('"').next())
            .collect();
        assert!(codes.len() > 10, "{codes:?}");
        for code in codes {
            let json = format!(r#"{{"t":"key","code":"{code}","down":true}}"#);
            assert!(serde_json::from_str::<PageInput>(&json).is_ok(), "{code}");
        }
    }

    #[test]
    fn candidates_take_the_phones_address_and_leave_the_offer() {
        let phone: IpAddr = "100.64.0.9".parse().unwrap();
        let sdp = "v=0\r\n\
            a=candidate:1 1 udp 2113937151 0a1b.local 50123 typ host generation 0\r\n\
            a=candidate:1 2 udp 2113937151 0a1b.local 50123 typ host\r\n\
            a=candidate:2 1 TCP 1518 0a1b.local 9 typ host tcptype active\r\n\
            a=candidate:3 1 udp 16 203.0.113.7 40000 typ srflx raddr 0.0.0.0 rport 0\r\n\
            a=mid:0\r\n";
        let (rest, found) = take_candidates(sdp, phone);
        assert_eq!(rest, "v=0\r\na=mid:0\r\n");
        assert_eq!(found, [SocketAddr::new(phone, 50123)]);
    }

    #[test]
    fn reads_the_pages_input() {
        let read = |json: &str| {
            serde_json::from_str::<PageInput>(json)
                .ok()
                .and_then(PageInput::into_input)
        };
        assert_eq!(
            read(r#"{"t":"move","x":1.5,"y":0.25}"#),
            Some(Input::MouseAbs { x: 1.0, y: 0.25 })
        );
        assert_eq!(
            read(r#"{"t":"button","b":"Left","down":true}"#),
            Some(Input::Button {
                button: MouseButton::Left,
                down: true
            })
        );
        assert_eq!(
            read(r#"{"t":"key","code":"ControlLeft","down":true}"#),
            Some(Input::Key {
                code: KeyCode::ControlLeft,
                down: true
            })
        );
        assert_eq!(read(r#"{"t":"release"}"#), Some(Input::ReleaseAll));
        assert_eq!(read(r#"{"t":"nonsense"}"#), None);
    }

    #[test]
    fn a_page_keyframe_request_is_handled_by_the_bridge() {
        let request = serde_json::from_str::<PageInput>(r#"{"t":"keyframe"}"#).unwrap();
        assert!(matches!(request, PageInput::Keyframe));
        assert_eq!(request.into_input(), None);
    }

    #[test]
    fn host_restart_and_network_errors_retry_but_takeover_stops() {
        let application_close = |code: u32, reason: &'static [u8]| {
            quinn::ConnectionError::ApplicationClosed(quinn::ApplicationClose {
                error_code: code.into(),
                reason: bytes::Bytes::from_static(reason),
            })
        };
        assert!(closed(&application_close(0, b"host stopped")).retry);
        assert!(closed(&quinn::ConnectionError::TimedOut).retry);
        assert!(closed(&quinn::ConnectionError::Reset).retry);

        let takeover = closed(&application_close(
            proto::TAKEN_OVER,
            b"another computer took over this desktop",
        ));
        assert!(!takeover.retry);
        assert_eq!(takeover.why, "another computer took over this desktop");
        assert!(!closed(&application_close(proto::TAKEN_OVER, b"")).retry);
        assert!(!closed(&application_close(0, b"session stopped")).retry);
    }

    #[test]
    fn the_backlog_grows_past_the_links_rate_and_drains() {
        let start = Instant::now();
        let mut backlog = Backlog::new(start);
        backlog.link(start, 1_000.0);
        backlog.sent(start, 125_000);
        assert_eq!(backlog.delay(start), Duration::from_secs(1));
        let later = start + Duration::from_millis(600);
        assert!(backlog.delay(later) <= Duration::from_millis(401));
        assert_eq!(
            backlog.delay(start + Duration::from_secs(5)),
            Duration::ZERO
        );
    }
}
