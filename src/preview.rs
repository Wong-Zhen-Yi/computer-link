//! A view-only picture of a host's screen, refreshed about once a second,
//! which the launcher shows for the selected device.
//!
//! The host captures one JPEG a second (`media::host_preview`) and sends it on
//! the control stream of a `Preview` or `LanPreview` connection, or a length
//! of 0 when the screen hasn't changed. Previews don't take the desktop
//! session slot, so they keep working while someone is connected.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};

use crate::lan::Route;
use crate::media::{self, Pipe};
use crate::net::Traffic;
use crate::peer;
use crate::proto::{self, Reply, Request};

/// The widest picture a viewer asks for. Wider screens are scaled down on
/// the host, which keeps 4K screens to a few hundred KB a picture.
const MAX_WIDTH: u32 = 2560;
/// How many previews a host serves at once.
static SLOTS: Semaphore = Semaphore::const_new(4);
static NEXT_PREVIEW: AtomicU64 = AtomicU64::new(1);
/// How long the host waits for the first picture before giving up.
const FIRST_WITHIN: Duration = Duration::from_secs(6);
/// A host that sends nothing for this long has stopped.
const STALL: Duration = Duration::from_secs(10);
/// A preview nobody has looked at for this long closes its connection.
const IDLE: Duration = Duration::from_secs(5);

/// After a capture fails, the host refuses without trying again for this
/// long, and for twice as long after each failure, up to [`REST_MOST`]. A
/// locked or sleeping screen gives no picture, and a launcher left open on
/// another computer asks for one until it does.
const REST_FIRST: Duration = Duration::from_secs(15);
const REST_MOST: Duration = Duration::from_secs(60);

/// How often a paused preview sends an "unchanged" keepalive while a desktop
/// session owns the screen, well below the viewer's `STALL` timeout.
const PAUSED_KEEPALIVE: Duration = Duration::from_secs(2);

// Host

/// Captures the screen and sends it to the viewer on `send` until the
/// connection closes. Refuses with a reason when the screen can't be captured.
/// While `paused` is true (a desktop session is active), the preview stops its
/// GStreamer pipeline and sends unchanged keepalives so it doesn't contend with
/// game capture, CPU or network bandwidth.
pub async fn serve(
    conn: quinn::Connection,
    mut send: quinn::SendStream,
    device: String,
    max_width: u32,
    monitor: Option<u32>,
    mut paused: watch::Receiver<bool>,
) -> Result<()> {
    let Ok(_slot) = SLOTS.try_acquire() else {
        return refuse(&mut send, "too many screen previews are open".into()).await;
    };
    let max_width = max_width.clamp(320, MAX_WIDTH);
    let resting = RESTS.lock().unwrap().refusal(monitor, Instant::now());
    if let Some(why) = resting.filter(|_| !*paused.borrow()) {
        log::debug!("refused a screen preview without trying: {why}");
        return say_no(&mut send, why).await;
    }
    let (frames, mut latest) = watch::channel(Bytes::new());
    let mut active: Option<(Pipe, mpsc::UnboundedReceiver<String>)> = None;

    // When idle, verify capture produces a first picture before accepting so a
    // broken capture arrives as a refusal. When a desktop session is already
    // running, accept immediately and defer starting capture until it ends.
    if !*paused.borrow_and_update() {
        let (errors, mut failed) = mpsc::unbounded_channel();
        let started = tokio::task::spawn_blocking({
            let frames = frames.clone();
            move || capture(max_width, monitor, frames, errors)
        })
        .await?;
        let started_pipe = match started {
            Ok(pipe) => pipe,
            Err(e) => return cannot_capture(&mut send, monitor, &e).await,
        };
        let first_picture = async {
            tokio::select! {
                changed = latest.changed() => changed.map_err(|_| anyhow!("the capture stopped")),
                Some(e) = failed.recv() => Err(anyhow!(e)),
            }
        };
        let first = tokio::select! {
            _ = conn.closed() => {
                stop(started_pipe).await;
                return Ok(());
            }
            result = tokio::time::timeout(FIRST_WITHIN, first_picture) => {
                result.unwrap_or_else(|_| {
                    Err(anyhow!(
                        "no picture within {FIRST_WITHIN:?}. It may be off or locked"
                    ))
                })
            }
        };
        if let Err(e) = first {
            stop(started_pipe).await;
            return cannot_capture(&mut send, monitor, &e).await;
        }
        RESTS.lock().unwrap().worked(monitor);
        active = Some((started_pipe, failed));
    }

    let id = NEXT_PREVIEW.fetch_add(1, Ordering::Relaxed);
    log::info!("{device} is watching a preview of this screen (connection {id})");
    let result = async {
        proto::write_msg(&mut send, &Reply::Preview).await?;
        let mut last = Bytes::new();
        loop {
            if *paused.borrow_and_update() {
                if let Some((pipe, _failed)) = active.take() {
                    stop(pipe).await;
                    log::debug!("preview {id} paused capture during desktop session");
                }
                tokio::time::timeout(STALL, send.write_all(&[0; 4]))
                    .await
                    .context("the viewer stopped reading")??;
                tokio::select! {
                    changed = paused.changed() => {
                        if changed.is_err() {
                            return Ok(());
                        }
                    }
                    _ = tokio::time::sleep(PAUSED_KEEPALIVE) => {}
                    _ = conn.closed() => return Ok(()),
                }
                continue;
            }
            if active.is_none() {
                let (errors, mut failed) = mpsc::unbounded_channel();
                let started = tokio::task::spawn_blocking({
                    let frames = frames.clone();
                    move || capture(max_width, monitor, frames, errors)
                })
                .await?
                .context("could not resume screen preview")?;
                log::debug!("preview {id} resumed capture after desktop session");
                let resumed = tokio::select! {
                    result = tokio::time::timeout(FIRST_WITHIN, latest.changed()) => {
                        match result {
                            Ok(Ok(())) => Ok(true),
                            Ok(Err(_)) => Err(anyhow!("the capture stopped")),
                            Err(_) => Err(anyhow!("no picture within {FIRST_WITHIN:?}")),
                        }
                    }
                    changed = paused.changed() => {
                        if changed.is_err() {
                            stop(started).await;
                            return Ok(());
                        }
                        Ok(false)
                    }
                    Some(e) = failed.recv() => Err(anyhow!("the capture stopped: {e}")),
                    _ = conn.closed() => {
                        stop(started).await;
                        return Ok(());
                    }
                };
                match resumed {
                    Ok(true) => active = Some((started, failed)),
                    Ok(false) => {
                        stop(started).await;
                        continue;
                    }
                    Err(e) => {
                        stop(started).await;
                        return Err(e);
                    }
                }
            }
            let jpeg = latest.borrow_and_update().clone();
            tokio::time::timeout(STALL, async {
                if jpeg.is_empty() || jpeg == last {
                    send.write_all(&[0; 4]).await
                } else {
                    send.write_all(&(jpeg.len() as u32).to_le_bytes()).await?;
                    send.write_all(&jpeg).await
                }
            })
            .await
            .context("the viewer stopped reading")??;
            if !jpeg.is_empty() {
                last = jpeg;
            }
            let (_, failed) = active.as_mut().expect("active preview pipeline");
            tokio::select! {
                changed = latest.changed() => changed.context("the capture stopped")?,
                changed = paused.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                }
                Some(e) = failed.recv() => bail!("the capture stopped: {e}"),
                _ = conn.closed() => return Ok(()),
            }
        }
    }
    .await;
    if let Some((pipe, _)) = active {
        stop(pipe).await;
    }
    match &result {
        _ if conn.close_reason().is_some() => {
            log::info!("{device} stopped watching this screen (connection {id})");
            log::debug!("preview {id} ended: {:?}", conn.close_reason());
            return Ok(());
        }
        Ok(()) => log::info!("{device} stopped watching this screen (connection {id})"),
        Err(e) => log::warn!("preview {id} for {device} ended: {e:#}"),
    }
    result
}

/// Video rows can include padding even for packed RGB (e.g. odd widths).
fn encode_preview(data: &[u8], width: u32, height: u32, stride: usize) -> Result<Bytes> {
    let row = width as usize * 3;
    ensure!(
        width > 0 && height > 0 && width <= MAX_WIDTH && stride >= row,
        "invalid preview dimensions"
    );
    let required = (height as usize - 1)
        .checked_mul(stride)
        .and_then(|x| x.checked_add(row))
        .context("preview dimensions overflow")?;
    ensure!(data.len() >= required, "short preview frame");
    let packed;
    let pixels = if stride == row {
        &data[..required]
    } else {
        packed = data[..required]
            .chunks(stride)
            .flat_map(|line| line[..row].iter().copied())
            .collect::<Vec<_>>();
        &packed[..]
    };
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 92).encode(
        pixels,
        width,
        height,
        image::ExtendedColorType::Rgb8,
    )?;
    Ok(jpeg.into())
}

/// Hashes the active RGB pixels of a frame (ignoring trailing row padding)
/// so static screens skip software Q92 JPEG encoding completely.
fn frame_digest(data: &[u8], width: u32, height: u32, stride: usize) -> Option<[u8; 32]> {
    let row = width as usize * 3;
    if width == 0 || height == 0 || width > MAX_WIDTH || stride < row {
        return None;
    }
    let required = (height as usize - 1)
        .checked_mul(stride)
        .and_then(|x| x.checked_add(row))?;
    if data.len() < required {
        return None;
    }
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(&width.to_le_bytes());
    ctx.update(&height.to_le_bytes());
    if stride == row {
        ctx.update(&data[..required]);
    } else {
        for line in data[..required].chunks(stride) {
            ctx.update(&line[..row]);
        }
    }
    let digest = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    Some(out)
}

/// Starts capturing. Each picture replaces the last one in `frames`, so a
/// slow network skips pictures instead of queueing them.
fn capture(
    max_width: u32,
    monitor: Option<u32>,
    frames: watch::Sender<Bytes>,
    errors: mpsc::UnboundedSender<String>,
) -> Result<Pipe> {
    media::init()?;
    let mut pipe = Pipe::parse(&media::host_preview(max_width))?;
    media::select_monitor(&pipe, crate::displays::choose(monitor));
    let sink = pipe
        .get("sink")?
        .downcast::<AppSink>()
        .map_err(|_| anyhow!("sink is not an appsink"))?;
    let mut last_digest: Option<[u8; 32]> = None;
    sink.set_callbacks(
        AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                use gstreamer_video::{VideoFrameRef, VideoInfo, prelude::*};
                let info =
                    VideoInfo::from_caps(sample.caps().ok_or(gst::FlowError::NotNegotiated)?)
                        .map_err(|_| gst::FlowError::NotNegotiated)?;
                let frame = VideoFrameRef::from_buffer_ref_readable(buffer, &info)
                    .map_err(|_| gst::FlowError::Error)?;
                let data = frame.plane_data(0).map_err(|_| gst::FlowError::Error)?;
                let stride = frame.plane_stride()[0] as usize;
                let digest = frame_digest(data, info.width(), info.height(), stride);
                if digest.is_some() && digest == last_digest {
                    // Identical raw frame: emit empty marker so `serve()` sends
                    // a 4-byte unchanged keepalive without running JPEG encode.
                    frames.send_replace(Bytes::new());
                    return Ok(gst::FlowSuccess::Ok);
                }
                let jpeg = encode_preview(data, info.width(), info.height(), stride)
                    .map_err(|_| gst::FlowError::Error)?;
                last_digest = digest;
                frames.send_replace(jpeg);
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    pipe.start("preview", move |e| {
        let _ = errors.send(e);
    })?;
    Ok(pipe)
}

/// Stopping a pipeline waits for GStreamer, so it happens off the runtime.
async fn stop(pipe: Pipe) {
    let _ = tokio::task::spawn_blocking(move || drop(pipe)).await;
}

/// Captures that failed, by monitor, and when to try each again.
static RESTS: Mutex<Rests> = Mutex::new(Rests(BTreeMap::new()));

struct Rests(BTreeMap<Option<u32>, Rest>);

struct Rest {
    until: Instant,
    length: Duration,
    why: String,
}

impl Rests {
    /// Why a capture of `monitor` would fail, while it isn't worth a try.
    fn refusal(&self, monitor: Option<u32>, now: Instant) -> Option<String> {
        let rest = self.0.get(&monitor)?;
        (now < rest.until).then(|| rest.why.clone())
    }

    fn failed(&mut self, monitor: Option<u32>, why: String, now: Instant) {
        let length = self
            .0
            .get(&monitor)
            .map_or(REST_FIRST, |rest| (rest.length * 2).min(REST_MOST));
        let rest = Rest {
            until: now + length,
            length,
            why,
        };
        self.0.insert(monitor, rest);
    }

    fn worked(&mut self, monitor: Option<u32>) {
        self.0.remove(&monitor);
    }
}

async fn cannot_capture(
    send: &mut quinn::SendStream,
    monitor: Option<u32>,
    error: &anyhow::Error,
) -> Result<()> {
    let why = format!("could not capture the screen: {error:#}");
    RESTS
        .lock()
        .unwrap()
        .failed(monitor, why.clone(), Instant::now());
    refuse(send, why).await
}

async fn refuse(send: &mut quinn::SendStream, why: String) -> Result<()> {
    log::warn!("refused a screen preview: {why}");
    say_no(send, why).await
}

async fn say_no(send: &mut quinn::SendStream, why: String) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(2), async {
        proto::write_msg(send, &Reply::Refused(why)).await?;
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

// Viewer

/// The latest picture, sized to fit where the launcher shows it.
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
    /// The size of the picture the host sent.
    pub screen: [u32; 2],
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Status {
    #[default]
    Connecting,
    /// Pictures are arriving, with the connection label.
    Live(&'static str),
    /// The last attempt failed. Another follows shortly.
    Failed(String),
}

struct Shared {
    picture: Option<Picture>,
    status: Status,
    /// When the host last sent a picture or said the screen was unchanged.
    heard: Option<Instant>,
    /// The size the picture is shown at, in physical pixels.
    fit: [u32; 2],
    /// When the launcher last showed the preview.
    wanted: Instant,
}

/// Keeps a preview of one host's screen open while the launcher shows it.
/// Dropping it closes the connection.
pub struct Viewer {
    shared: Arc<Mutex<Shared>>,
    wake: Arc<tokio::sync::Notify>,
    _stop: oneshot::Sender<()>,
}

impl Viewer {
    pub fn start(
        rt: &tokio::runtime::Handle,
        device: String,
        port: u16,
        route: Route,
        monitor: Option<u32>,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            picture: None,
            status: Status::Connecting,
            heard: None,
            fit: [0, 0],
            wanted: Instant::now(),
        }));
        let wake = Arc::new(tokio::sync::Notify::new());
        let (stop, stopped) = oneshot::channel();
        rt.spawn(run(
            device,
            port,
            route,
            monitor,
            shared.clone(),
            wake.clone(),
            Box::new(repaint),
            stopped,
        ));
        Self {
            shared,
            wake,
            _stop: stop,
        }
    }

    /// Says the preview is on screen at `size` physical pixels. A preview
    /// that isn't shown for a few seconds closes its connection until it is.
    pub fn show_at(&self, size: [u32; 2]) {
        let mut shared = self.shared.lock().unwrap();
        let was_idle = shared.wanted.elapsed() > IDLE;
        shared.fit = size;
        shared.wanted = Instant::now();
        drop(shared);
        if was_idle {
            self.wake.notify_one();
        }
    }

    /// The picture that arrived since the last call, if any.
    pub fn take_picture(&self) -> Option<Picture> {
        self.shared.lock().unwrap().picture.take()
    }

    /// How the preview is doing, and when the host was last heard from.
    pub fn status(&self) -> (Status, Option<Instant>) {
        let shared = self.shared.lock().unwrap();
        (shared.status.clone(), shared.heard)
    }
}

type Repaint = Box<dyn Fn() + Send + Sync>;

/// Keeps a preview connection open, reconnecting after failures, until the
/// `Viewer` is dropped.
#[allow(clippy::too_many_arguments)]
async fn run(
    device: String,
    port: u16,
    route: Route,
    monitor: Option<u32>,
    shared: Arc<Mutex<Shared>>,
    wake: Arc<tokio::sync::Notify>,
    repaint: Repaint,
    mut stop: oneshot::Receiver<()>,
) {
    let mut wait = Duration::from_secs(1);
    loop {
        while shared.lock().unwrap().wanted.elapsed() > IDLE {
            let notified = wake.notified();
            if shared.lock().unwrap().wanted.elapsed() <= IDLE {
                break;
            }
            tokio::select! {
                _ = notified => {}
                _ = &mut stop => return,
            }
        }
        let started = Instant::now();
        let result = tokio::select! {
            result = watch(&device, port, route, monitor, &shared, &repaint) => result,
            _ = &mut stop => return,
        };
        let Err(e) = result else {
            // Nobody was looking. Start again quietly once someone is.
            shared.lock().unwrap().status = Status::Connecting;
            continue;
        };
        log::debug!("preview of {device}: {e:#}");
        shared.lock().unwrap().status = Status::Failed(format!("{e:#}"));
        repaint();
        if started.elapsed() > Duration::from_secs(30) {
            wait = Duration::from_secs(1);
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = &mut stop => return,
        }
        // A host that answers and refuses is there; it just can't. Losing
        // touch with one is worth hurrying over.
        let most = if e.is::<Refused>() {
            REST_MOST
        } else {
            LOST_MOST
        };
        wait = (wait * 2).min(most);
    }
}

/// The longest wait before reconnecting to a host that stopped answering.
const LOST_MOST: Duration = Duration::from_secs(15);

/// The host's reason for not showing its screen.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Closes the QUIC connection even when the watch future is cancelled.
struct PreviewConnection(peer::PeerConn);

impl Drop for PreviewConnection {
    fn drop(&mut self) {
        self.0.conn.close(0u32.into(), b"preview closed");
    }
}

/// Writes a preview `Hello`. A chosen monitor rides in the `DisplayChoice`
/// slot, after the empty slots a session hello uses, so an older host ignores
/// it and a new host reads it from the same place.
async fn write_preview_hello(
    send: &mut quinn::SendStream,
    request: Request,
    monitor: Option<u32>,
) -> Result<()> {
    let hello = proto::Hello {
        version: proto::VERSION,
        request,
    };
    match monitor {
        Some(index) => {
            proto::write_msg_with(
                send,
                &hello,
                &(
                    proto::Viewer::default(),
                    proto::RouteNote::default(),
                    proto::MediaFeatures::default(),
                    crate::performance::Stages::default(),
                    Option::<crate::performance::TelemetryDetails>::None,
                    proto::LinkHint::default(),
                    proto::DisplayChoice { index: Some(index) },
                ),
            )
            .await
        }
        None => proto::write_msg(send, &hello).await,
    }
}

/// Open the same preview stream for the launcher, CLI and MCP.
async fn open_preview(
    device: &str,
    port: u16,
    route: Route,
    monitor: Option<u32>,
    max_width: u32,
) -> Result<(PreviewConnection, quinn::SendStream, quinn::RecvStream)> {
    let connection =
        PreviewConnection(peer::open_route(device, port, route, Traffic::Desktop).await?);
    let request = match connection.0.ticket {
        Some(ticket) => Request::LanPreview { ticket, max_width },
        None => Request::Preview { max_width },
    };
    let (send, recv) = begin_preview(&connection.0.conn, request, monitor).await?;
    Ok((connection, send, recv))
}

async fn begin_preview(
    conn: &quinn::Connection,
    request: Request,
    monitor: Option<u32>,
) -> Result<(quinn::SendStream, quinn::RecvStream)> {
    let (mut send, mut recv) = conn.open_bi().await?;
    write_preview_hello(&mut send, request, monitor).await?;
    const OLD_HOST: &str = "this host can't show its screen yet; update Computer Link on it";
    let reply = tokio::time::timeout(Duration::from_secs(15), proto::read_msg(&mut recv))
        .await
        .context("the host did not answer")?
        .context(OLD_HOST)?;
    match reply {
        Some(Reply::Preview) => {}
        Some(Reply::Refused(why)) => bail!(Refused(why)),
        _ => bail!(OLD_HOST),
    }
    Ok((send, recv))
}

/// A zero-length keepalive means the picture has not changed.
async fn next_picture(recv: &mut quinn::RecvStream) -> Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    tokio::time::timeout(STALL, recv.read_exact(&mut len))
        .await
        .context("the host stopped sending pictures")??;
    let len = u32::from_le_bytes(len) as usize;
    ensure!(
        len <= proto::MAX_FRAME,
        "the host sent a picture of {len} bytes"
    );
    if len > 0 {
        let mut jpeg = vec![0; len];
        tokio::time::timeout(STALL, recv.read_exact(&mut jpeg))
            .await
            .context("the host stopped sending pictures")??;
        Ok(Some(jpeg))
    } else {
        Ok(None)
    }
}

pub(crate) async fn capture_frame(
    device: &str,
    port: u16,
    route: Route,
    monitor: Option<u32>,
    max_width: u32,
) -> Result<Vec<u8>> {
    let (_connection, _send, mut recv) =
        open_preview(device, port, route, monitor, max_width).await?;
    next_picture(&mut recv)
        .await?
        .context("the host sent no picture")
}

pub(crate) async fn watch_file(
    device: &str,
    port: u16,
    route: Route,
    monitor: Option<u32>,
    max_width: u32,
    path: &std::path::Path,
) -> Result<()> {
    use std::io::Write;
    let (_connection, _send, mut recv) =
        open_preview(device, port, route, monitor, max_width).await?;
    loop {
        if let Some(jpeg) = next_picture(&mut recv).await? {
            crate::settings::atomic_write(path, |file| Ok(file.write_all(&jpeg)?))?;
        }
    }
}

/// One JPEG of a host's screen, over Tailscale. Fails when the host can't show
/// it, as while somebody is using its desktop.
pub async fn still(address: std::net::SocketAddr, monitor: Option<u32>) -> Result<Vec<u8>> {
    let endpoint = crate::net::client()?;
    let conn = crate::client::open(&endpoint, address).await?;
    let (_send, mut recv) =
        begin_preview(&conn, Request::Preview { max_width: 1280 }, monitor).await?;
    let picture = next_picture(&mut recv)
        .await?
        .context("the host sent no picture");
    conn.close(0u32.into(), b"preview closed");
    picture
}

/// One preview connection. Returns `Ok` when the launcher stopped showing it.
async fn watch(
    device: &str,
    port: u16,
    route: Route,
    monitor: Option<u32>,
    shared: &Mutex<Shared>,
    repaint: &Repaint,
) -> Result<()> {
    let (connection, _send, mut recv) =
        open_preview(device, port, route, monitor, MAX_WIDTH).await?;
    let opened = &connection.0;
    shared.lock().unwrap().status = Status::Live(opened.via);
    repaint();

    let mut last: Option<Arc<Vec<u8>>> = None;
    let mut decoded_for = [0, 0];
    loop {
        if let Some(jpeg) = next_picture(&mut recv).await? {
            last = Some(Arc::new(jpeg));
            decoded_for = [0, 0];
        }
        let (fit, idle) = {
            let shared = shared.lock().unwrap();
            (shared.fit, shared.wanted.elapsed() > IDLE)
        };
        if idle {
            opened.conn.close(0u32.into(), b"preview hidden");
            let _ = tokio::time::timeout(Duration::from_secs(1), opened.endpoint.wait_idle()).await;
            return Ok(());
        }
        // Decode a new picture, or the last one again when it's shown at a
        // new size. Avoid repainting the launcher on unchanged keepalives.
        let mut updated = false;
        if let Some(jpeg) = last.clone().filter(|_| decoded_for != fit) {
            let picture = tokio::task::spawn_blocking(move || decode(&jpeg, fit)).await??;
            decoded_for = fit;
            shared.lock().unwrap().picture = Some(picture);
            updated = true;
        }
        let was_stale = {
            let mut s = shared.lock().unwrap();
            let stale = s
                .heard
                .is_none_or(|h| h.elapsed() >= Duration::from_secs(4));
            s.heard = Some(Instant::now());
            stale
        };
        if updated || was_stale {
            repaint();
        }
    }
}

/// Decodes a picture and scales it down to fit `area` with a sharp filter,
/// so text stays readable at the launcher's size.
fn decode(jpeg: &[u8], area: [u32; 2]) -> Result<Picture> {
    let image = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .context("the host sent an unreadable picture")?
        .into_rgba8();
    let screen = [image.width(), image.height()];
    let [width, height] = fitted(screen, area);
    let image = if [width, height] == screen {
        image
    } else {
        image::imageops::resize(
            &image,
            width,
            height,
            image::imageops::FilterType::CatmullRom,
        )
    };
    Ok(Picture {
        width: width as usize,
        height: height as usize,
        rgba: image.into_raw(),
        screen,
    })
}

/// The largest size with the screen's shape that fits in `area`, and never
/// larger than the screen. An empty area keeps the screen's size.
fn fitted(screen: [u32; 2], area: [u32; 2]) -> [u32; 2] {
    if area.contains(&0) || screen.contains(&0) {
        return screen;
    }
    let scale = (area[0] as f64 / screen[0] as f64)
        .min(area[1] as f64 / screen[1] as f64)
        .min(1.0);
    screen.map(|side| ((side as f64 * scale).round() as u32).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Hello;

    #[test]
    fn fits_inside_the_area_without_enlarging() {
        assert_eq!(fitted([1920, 1080], [960, 1000]), [960, 540]);
        assert_eq!(fitted([1920, 1080], [2000, 540]), [960, 540]);
        assert_eq!(fitted([1920, 1080], [4000, 4000]), [1920, 1080]);
        assert_eq!(fitted([1920, 1080], [0, 300]), [1920, 1080]);
        assert_eq!(fitted([1000, 10], [10, 10]), [10, 1]);
    }

    /// Needs an X display, such as `Xvfb :97 -screen 0 1920x1080x24` with
    /// `DISPLAY=:97`, showing a still screen.
    #[test]
    #[ignore]
    fn serves_pictures_of_the_screen() -> Result<()> {
        tokio::runtime::Runtime::new()?.block_on(async {
            let (server, _) = crate::net::test_server("127.0.0.1:0".parse()?)?;
            let addr = server.local_addr()?;
            let host = tokio::spawn(async move {
                let conn = server.accept().await.context("no viewer")?.await?;
                let (send, mut recv) = conn.accept_bi().await?;
                let hello: Hello = proto::read_msg(&mut recv).await?.context("no hello")?;
                let Request::Preview { max_width } = hello.request else {
                    bail!("expected a preview request");
                };
                serve(
                    conn,
                    send,
                    "test".into(),
                    max_width,
                    None,
                    watch::channel(false).1,
                )
                .await
            });

            let endpoint = crate::net::client()?;
            let conn = crate::client::open(&endpoint, addr).await?;
            let request = Request::Preview { max_width: 1280 };
            let (_send, mut recv) = begin_preview(&conn, request, None).await?;
            let jpeg = next_picture(&mut recv)
                .await?
                .context("missing first frame")?;
            // A still screen is sent once, then reported unchanged.
            assert!(
                next_picture(&mut recv).await?.is_none(),
                "the second picture was resent"
            );
            let picture = decode(&jpeg, [640, 640])?;
            assert_eq!(picture.screen[0], 1280);
            assert_eq!(picture.width, 640);
            assert_eq!(picture.rgba.len(), picture.width * picture.height * 4);

            drop(PreviewConnection(peer::PeerConn {
                endpoint,
                conn,
                ticket: None,
                via: "test",
            }));
            tokio::time::timeout(Duration::from_secs(5), host).await???;
            Ok(())
        })
    }

    #[test]
    fn a_capture_that_fails_rests_longer_each_time_until_it_works() {
        let mut rests = Rests(BTreeMap::new());
        let mut now = Instant::now();
        let secs = Duration::from_secs;
        assert_eq!(rests.refusal(None, now), None);
        let mut lengths = Vec::new();
        for _ in 0..4 {
            rests.failed(None, "locked".into(), now);
            assert_eq!(rests.refusal(None, now).as_deref(), Some("locked"));
            assert_eq!(rests.refusal(Some(1), now), None, "another monitor");
            let mut waited = 0;
            while rests.refusal(None, now).is_some() {
                now += secs(1);
                waited += 1;
            }
            lengths.push(waited);
        }
        assert_eq!(lengths, [15, 30, 60, 60]);
        rests.worked(None);
        rests.failed(None, "locked".into(), now);
        assert_eq!(rests.refusal(None, now + secs(16)), None, "starts over");
    }

    #[test]
    fn preview_pipeline_scales_wide_screens() {
        let desc = media::host_preview(MAX_WIDTH);
        assert!(desc.contains("width=[1,2560]"));
        assert!(desc.contains("format=RGB"));
    }

    #[test]
    fn preview_encoder_ignores_rgb_stride_padding() {
        let mut rows = vec![0; 12 * 16];
        for row in rows.as_chunks_mut::<12>().0 {
            row[..9].fill(255);
        }
        let jpeg = encode_preview(&rows, 3, 16, 12).unwrap();
        let decoded = image::load_from_memory(&jpeg).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (3, 16));
        assert!(decoded.as_raw().iter().all(|&c| c > 250));
        assert!(encode_preview(&rows[..180], 3, 16, 12).is_err());
    }

    #[tokio::test]
    async fn paused_preview_sends_unchanged_keepalive_without_capturing() -> Result<()> {
        let (server, _) = crate::net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let (_pause_tx, pause_rx) = watch::channel(true);
        let host = tokio::spawn(async move {
            let conn = server.accept().await.context("no viewer")?.await?;
            let (send, mut recv) = conn.accept_bi().await?;
            let hello: Hello = proto::read_msg(&mut recv).await?.context("no hello")?;
            let Request::Preview { max_width } = hello.request else {
                bail!("expected a preview request");
            };
            serve(conn, send, "test".into(), max_width, None, pause_rx).await
        });

        let endpoint = crate::net::client()?;
        let conn = crate::client::open(&endpoint, addr).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        proto::write_msg(
            &mut send,
            &Hello {
                version: proto::VERSION,
                request: Request::Preview { max_width: 1280 },
            },
        )
        .await?;
        let reply = proto::read_msg::<Reply>(&mut recv).await?;
        assert!(matches!(reply, Some(Reply::Preview)), "{reply:?}");
        let mut len = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(2), recv.read_exact(&mut len)).await??;
        assert_eq!(u32::from_le_bytes(len), 0);

        // Dropping the pause sender (e.g. host shutdown) must end `serve` cleanly.
        drop(_pause_tx);
        tokio::time::timeout(Duration::from_secs(2), host).await???;
        conn.close(0u32.into(), b"done");
        Ok(())
    }
}
