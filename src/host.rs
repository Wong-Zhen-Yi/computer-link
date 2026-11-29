//! The computer being controlled.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use enigo::{Axis, Coordinate, Direction, Enigo, Keyboard, Mouse};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks};
use tokio::sync::mpsc;

use crate::media::{self, Pipe};
use crate::profile::Profile;
use crate::proto::{
    self, ClientControl, Hello, HostInfo, Input, MouseButton, Reply, Request, VideoHeader,
};
use crate::{net, tailnet};

pub struct Options {
    pub port: u16,
    pub encoder: Option<String>,
}

pub async fn run(opts: Options) -> Result<()> {
    media::init()?;
    let status = tokio::task::spawn_blocking(tailnet::status).await??;
    let me = status.self_node.clone();
    let ip = me
        .ipv4()
        .context("this computer has no Tailscale IPv4 address")?;
    let endpoint = net::server(SocketAddr::new(ip, opts.port))?;

    let encoders = match &opts.encoder {
        Some(e) if media::available(e) => vec![e.clone()],
        Some(e) => bail!("GStreamer element `{e}` is not installed"),
        None => media::encoder_candidates()
            .into_iter()
            .map(String::from)
            .collect(),
    };
    if encoders.is_empty() {
        bail!("no H.264 encoder found; install GStreamer's plugins (see README)");
    }

    let shared = Arc::new(Shared {
        owner: me.user_id,
        name: me.short_name().to_string(),
        busy: AtomicBool::new(false),
        encoders,
    });
    log::info!(
        "Hosting {} at {ip}:{}. Only your own Tailscale devices can connect. Encoders to try: {}",
        shared.name,
        opts.port,
        shared.encoders.join(", ")
    );

    loop {
        let incoming = tokio::select! {
            incoming = endpoint.accept() => incoming,
            _ = tokio::signal::ctrl_c() => None,
        };
        let Some(incoming) = incoming else { break };
        let shared = shared.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(incoming, shared).await {
                log::warn!("connection ended: {e:#}");
            }
        });
    }
    // Tell any connected client right away instead of letting it time out.
    endpoint.close(0u32.into(), b"host stopped");
    let _ = tokio::time::timeout(Duration::from_secs(1), endpoint.wait_idle()).await;
    log::info!("stopped hosting");
    Ok(())
}

struct Shared {
    owner: u64,
    name: String,
    busy: AtomicBool,
    encoders: Vec<String>,
}

impl Shared {
    fn info(&self) -> HostInfo {
        HostInfo {
            name: self.name.clone(),
            os: std::env::consts::OS.to_string(),
            busy: self.busy.load(Ordering::Relaxed),
        }
    }
}

struct BusyGuard<'a>(&'a AtomicBool);
impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

async fn handle(incoming: quinn::Incoming, shared: Arc<Shared>) -> Result<()> {
    let ip: IpAddr = incoming.remote_address().ip().to_canonical();
    // Identity is checked before the QUIC handshake, so devices that aren't
    // yours never get past the first packet.
    let owner = shared.owner;
    let peer = match tokio::task::spawn_blocking(move || tailnet::authorize(ip, owner)).await? {
        Ok(peer) => peer,
        Err(e) => {
            log::warn!("refused {ip}: {e:#}");
            incoming.refuse();
            return Ok(());
        }
    };
    let conn = incoming.await?;
    let (mut send, mut recv) = conn.accept_bi().await?;
    let hello: Hello = proto::read_msg(&mut recv)
        .await?
        .context("client sent no hello")?;
    if hello.version != proto::VERSION {
        let why = format!(
            "version mismatch: host speaks {}, client {}",
            proto::VERSION,
            hello.version
        );
        proto::write_msg(&mut send, &Reply::Refused(why.clone())).await?;
        bail!(why);
    }
    match hello.request {
        Request::Probe => {
            proto::write_msg(&mut send, &Reply::Info(shared.info())).await?;
            let _ = send.finish();
            let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
            Ok(())
        }
        Request::Session { profile } => {
            if shared.busy.swap(true, Ordering::AcqRel) {
                proto::write_msg(&mut send, &Reply::Refused("already in a session".into())).await?;
                let _ = send.finish();
                let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
                return Ok(());
            }
            let _busy = BusyGuard(&shared.busy);
            log::info!(
                "{} ({}) connected, {profile} profile",
                peer.device,
                peer.login
            );
            let result = session(&conn, send, recv, profile, &shared).await;
            log::info!("{} disconnected", peer.device);
            result
        }
    }
}

struct Frame {
    timestamp_us: u64,
    keyframe: bool,
    data: Bytes,
}

/// Drops delta frames until the next keyframe, and asks the encoder for one.
/// Needed whenever a frame is skipped, since later frames depend on it.
#[derive(Clone)]
struct KeyframeGate {
    waiting: Arc<AtomicBool>,
    sink: AppSink,
}

impl KeyframeGate {
    fn request(&self) {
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
}

/// Tries each encoder in turn until one actually produces a frame.
fn start_video(
    encoders: &[String],
    profile: Profile,
    clock: Instant,
    frames: mpsc::Sender<Frame>,
    failed: mpsc::UnboundedSender<String>,
) -> Result<Video> {
    let mut last = anyhow!("no encoders to try");
    for enc in encoders {
        match try_video(enc, profile, clock, frames.clone(), failed.clone()) {
            Ok(video) => return Ok(video),
            Err(e) => {
                log::warn!("encoder {enc} did not work: {e:#}");
                last = e;
            }
        }
    }
    Err(last.context("could not start screen capture with any encoder"))
}

fn try_video(
    encoder: &str,
    profile: Profile,
    clock: Instant,
    frames: mpsc::Sender<Frame>,
    failed: mpsc::UnboundedSender<String>,
) -> Result<Video> {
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

    let started = Arc::new(AtomicBool::new(false));
    let started_cb = started.clone();
    pipe.start("video", move |e| {
        if started_cb.load(Ordering::Acquire) {
            let _ = failed.send(e);
        } else {
            let _ = ready_tx.try_send(Err(e));
        }
    })?;
    let (width, height) = match ready_rx.recv_timeout(media::START_TIMEOUT) {
        Ok(Ok(size)) => size,
        Ok(Err(e)) => bail!(e),
        Err(_) => bail!("no picture within {:?}", media::START_TIMEOUT),
    };
    started.store(true, Ordering::Release);
    Ok(Video {
        _pipe: pipe,
        gate,
        encoder: encoder.to_string(),
        width,
        height,
    })
}

fn start_audio(profile: Profile, clock: Instant, conn: quinn::Connection) -> Option<Pipe> {
    let desc = media::host_audio(profile)?;
    let result = (|| -> Result<Pipe> {
        let mut pipe = Pipe::parse(&desc)?;
        let sink = pipe
            .get("sink")?
            .downcast::<AppSink>()
            .map_err(|_| anyhow!("sink is not an appsink"))?;
        sink.set_callbacks(
            AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let ts = clock.elapsed().as_micros() as u64;
                    // Lost audio packets are concealed by the decoder, so
                    // unreliable datagrams are the right fit.
                    let _ = conn.send_datagram(proto::encode_audio(ts, map.as_slice()));
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        pipe.start("audio", |e| log::warn!("audio stopped: {e}"))?;
        Ok(pipe)
    })();
    match result {
        Ok(pipe) => Some(pipe),
        Err(e) => {
            log::warn!("no audio: {e:#}");
            None
        }
    }
}

async fn session(
    conn: &quinn::Connection,
    mut ctl_send: quinn::SendStream,
    mut ctl_recv: quinn::RecvStream,
    profile: Profile,
    shared: &Shared,
) -> Result<()> {
    let clock = Instant::now();
    let (frames_tx, mut frames_rx) = mpsc::channel::<Frame>(4);
    let (failed_tx, mut failed_rx) = mpsc::unbounded_channel::<String>();

    let encoders = shared.encoders.clone();
    let video = tokio::task::spawn_blocking(move || {
        start_video(&encoders, profile, clock, frames_tx, failed_tx)
    })
    .await?;
    let video = match video {
        Ok(v) => v,
        Err(e) => {
            let _ = proto::write_msg(&mut ctl_send, &Reply::Refused(format!("{e:#}"))).await;
            return Err(e);
        }
    };
    let audio = start_audio(profile, clock, conn.clone());
    let fps = profile.fps();
    log::info!(
        "streaming {}x{} at up to {fps} fps with {}",
        video.width,
        video.height,
        video.encoder
    );

    let reply = Reply::Accepted(proto::Session {
        host: shared.info(),
        profile,
        width: video.width,
        height: video.height,
        fps,
        encoder: video.encoder.clone(),
        audio: audio.is_some(),
    });
    proto::write_msg(&mut ctl_send, &reply).await?;

    let screen = Arc::new((AtomicU32::new(video.width), AtomicU32::new(video.height)));
    let (input_tx, input_rx) = std::sync::mpsc::channel::<Input>();
    let injector = std::thread::spawn({
        let screen = screen.clone();
        move || inject(input_rx, screen)
    });

    let max_age = Duration::from_millis(profile.max_send_age_ms());
    let gate = video.gate.clone();
    let writer = async {
        let mut out = conn.open_uni().await?;
        let mut skipping = false;
        while let Some(frame) = frames_rx.recv().await {
            let age = clock
                .elapsed()
                .saturating_sub(Duration::from_micros(frame.timestamp_us));
            if !frame.keyframe && (skipping || age > max_age) {
                skipping = true;
                gate.request();
                continue;
            }
            skipping = false;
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
                ClientControl::RequestKeyframe => video.gate.request(),
            }
        }
        // The client closed its control stream; keep the session going.
        std::future::pending::<()>().await;
        anyhow::Ok(())
    };

    let input = async {
        let mut recv = conn.accept_uni().await?;
        while let Some(msg) = proto::read_msg::<Input>(&mut recv).await? {
            if input_tx.send(msg).is_err() {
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
        Some(e) = failed_rx.recv() => {
            conn.close(1u32.into(), b"host video stopped");
            Err(anyhow!("video stopped: {e}"))
        }
    };
    // A client hanging up shows up first as a failed read on some stream.
    let result = match (result, conn.close_reason()) {
        (Err(_), Some(quinn::ConnectionError::ApplicationClosed(_))) => Ok(()),
        (r, _) => r,
    };
    drop(input_tx);
    drop(audio);
    drop(video);
    let _ = tokio::task::spawn_blocking(move || injector.join()).await;
    result
}

/// Replays the client's keyboard and mouse on this computer.
fn inject(rx: std::sync::mpsc::Receiver<Input>, screen: Arc<(AtomicU32, AtomicU32)>) {
    let settings = enigo::Settings {
        linux_delay: 0,
        ..Default::default()
    };
    let mut enigo = match Enigo::new(&settings) {
        Ok(e) => e,
        Err(e) => {
            log::error!("cannot control this computer's keyboard and mouse: {e}");
            for _ in rx {}
            return;
        }
    };
    let mut keys: HashSet<u16> = HashSet::new();
    let mut buttons: HashSet<MouseButton> = HashSet::new();

    for msg in rx {
        log::trace!("input {msg:?}");
        let result = match msg {
            Input::MouseAbs { x, y } => {
                let w = screen.0.load(Ordering::Relaxed).max(1) as f32;
                let h = screen.1.load(Ordering::Relaxed).max(1) as f32;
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
