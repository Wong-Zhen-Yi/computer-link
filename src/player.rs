//! Video playback using GStreamer's native demuxers, decoders and audio sink.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use eframe::egui;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks, AppSrc, AppSrcCallbacks, AppStreamType};

use crate::proto::{self, FILE_CHUNK, FileRead, LibraryReply, LibraryRequest, MediaPath};
use crate::{client, library, media, net};

pub fn run(device: String, port: u16, path: MediaPath) -> Result<()> {
    media::init()?;
    let mut player = Player {
        rt: tokio::runtime::Runtime::new()?,
        device: device.clone(),
        port,
        path,
        loading: None,
        playback: None,
        paused: false,
        finished: false,
        offset: 0,
        seek: None,
        error: None,
    };
    player.load(None);
    eframe::run_native(
        "ORD Video",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_app_id("open-remote-desktop-video")
                .with_title(format!(
                    "{} · {device}",
                    player.path.parts.last().map_or("Video", String::as_str)
                ))
                .with_inner_size([960.0, 600.0]),
            persist_window: false,
            ..Default::default()
        },
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            player.rt.spawn(async move {
                crate::hosting::shutdown_signal().await;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            });
            Ok(Box::new(player))
        }),
    )
    .map_err(|e| anyhow!("could not open Video: {e}"))
}

struct RemoteFile {
    conn: quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    reply: LibraryReply,
}

struct Player {
    rt: tokio::runtime::Runtime,
    device: String,
    port: u16,
    path: MediaPath,
    loading: Option<tokio::sync::oneshot::Receiver<Result<RemoteFile>>>,
    playback: Option<Playback>,
    paused: bool,
    finished: bool,
    offset: u64,
    seek: Option<u64>,
    error: Option<String>,
}

impl Player {
    fn load(&mut self, offset: Option<u64>) {
        self.offset = offset.unwrap_or(0);
        self.seek = None;
        self.playback = None;
        self.finished = false;
        self.error = None;
        let (mut ready, loading) = tokio::sync::oneshot::channel();
        self.loading = Some(loading);
        let (device, port, path) = (self.device.clone(), self.port, self.path.clone());
        self.rt.spawn(async move {
            let loading = async {
                let (addr, _) =
                    tokio::task::spawn_blocking(move || client::resolve(&device, port)).await??;
                let endpoint = net::client()?;
                let (conn, send, recv, reply) = library::open(
                    &endpoint,
                    addr,
                    LibraryRequest::Open {
                        path,
                        start_ms: offset,
                    },
                )
                .await?;
                Ok(RemoteFile {
                    conn,
                    send,
                    recv,
                    reply,
                })
            };
            tokio::select! {
                result = loading => { let _ = ready.send(result); }
                _ = ready.closed() => {}
            }
        });
    }

    fn update_playback(&mut self, ctx: &egui::Context) {
        if let Some(ready) = &mut self.loading {
            match ready.try_recv() {
                Ok(result) => {
                    self.loading = None;
                    match result.and_then(|remote| {
                        Playback::new(remote, self.rt.handle().clone(), ctx.clone(), self.paused)
                    }) {
                        Ok(playback) => self.playback = Some(playback),
                        Err(e) => self.error = Some(format!("{e:#}")),
                    }
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    self.loading = None;
                    self.error = Some("could not open the remote video".into());
                }
            }
        }
        let Some(playback) = &mut self.playback else {
            return;
        };
        let source_error = playback.source_error.lock().unwrap().take();
        if let Some(e) = source_error {
            self.error = Some(e);
            playback.stop();
            return;
        }
        while let Some(message) = playback.bus.pop() {
            use gst::MessageView;
            let issue = match message.view() {
                MessageView::Error(error) => Some(error.error().to_string()),
                MessageView::Element(element)
                    if element
                        .structure()
                        .is_some_and(|s| s.name() == "missing-plugin") =>
                {
                    Some("a local container or codec plugin is unavailable".into())
                }
                MessageView::Eos(_) => {
                    self.finished = true;
                    playback.conn.close(0u32.into(), b"playback finished");
                    None
                }
                _ => None,
            };
            if let Some(issue) = issue {
                if playback.transcoded {
                    playback.stop();
                    self.error = Some(issue);
                } else {
                    let position = playback.position();
                    log::info!("requesting transcoding: {issue}");
                    self.load(Some(position));
                }
                return;
            }
        }
    }

    fn seek_to(&mut self, ms: u64) {
        let Some(playback) = &self.playback else {
            return;
        };
        if playback.transcoded {
            self.load(Some(ms));
        } else if let Err(e) = playback.pipeline.seek_simple(
            gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
            gst::ClockTime::from_mseconds(ms),
        ) {
            self.error = Some(format!("could not seek: {e}"));
        }
    }
}

impl eframe::App for Player {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        ctx.request_repaint_after(Duration::from_millis(200));
        self.update_playback(&ctx);

        egui::Panel::bottom("controls").show(ui, |ui| {
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
                if ui.button("Retry").clicked() {
                    self.load(None);
                }
                return;
            }
            if self.loading.is_some() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Opening video…");
                });
                return;
            }
            let Some(playback) = &self.playback else {
                return;
            };
            let time = self.offset.saturating_add(playback.position());
            let duration = playback.duration();
            let transcoded = playback.transcoded;
            let pipeline = playback.pipeline.clone();
            ui.horizontal(|ui| {
                let action = if self.finished {
                    "Replay"
                } else if self.paused {
                    "Play"
                } else {
                    "Pause"
                };
                if ui.button(action).clicked()
                    || ui.input(|input| input.key_pressed(egui::Key::Space))
                {
                    if self.finished {
                        self.paused = false;
                        self.load(transcoded.then_some(0));
                    } else {
                        self.paused = !self.paused;
                        if let Err(e) = pipeline.set_state(if self.paused {
                            gst::State::Paused
                        } else {
                            gst::State::Playing
                        }) {
                            self.error = Some(format!("could not change playback state: {e}"));
                        }
                    }
                }
                ui.label(clock(time));
                if let Some(duration) = duration {
                    let mut value = self.seek.unwrap_or(time).min(duration);
                    let slider = ui
                        .add_enabled(
                            !self.finished,
                            egui::Slider::new(&mut value, 0..=duration)
                                .show_value(false)
                                .trailing_fill(true),
                        )
                        .on_hover_text(clock(value));
                    if slider.dragged() {
                        self.seek = Some(value);
                    }
                    if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
                        self.seek = None;
                        self.seek_to(value.min(duration.saturating_sub(1)));
                    }
                    ui.label(clock(duration));
                }
                ui.label(if transcoded { "Transcoded" } else { "Original" });
            });
        });

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
            .show(ui, |ui| {
                if let Some(playback) = &mut self.playback {
                    if let Some(frame) = playback.frame.lock().unwrap().take() {
                        match &mut playback.texture {
                            Some(texture) => texture.set(frame, egui::TextureOptions::LINEAR),
                            None => {
                                playback.texture = Some(ctx.load_texture(
                                    "video frame",
                                    frame,
                                    egui::TextureOptions::LINEAR,
                                ))
                            }
                        }
                    }
                    if let Some(texture) = &playback.texture {
                        ui.centered_and_justified(|ui| {
                            ui.add(egui::Image::new(texture).shrink_to_fit());
                        });
                    }
                }
            });
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.playback = None;
    }
}

fn clock(ms: u64) -> String {
    let seconds = ms / 1_000;
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

type Frame = Arc<Mutex<Option<egui::ColorImage>>>;

struct Playback {
    conn: quinn::Connection,
    pipeline: gst::Element,
    bus: gst::Bus,
    frame: Frame,
    texture: Option<egui::TextureHandle>,
    source_error: Arc<Mutex<Option<String>>>,
    transcoded: bool,
    duration_ms: Option<u64>,
}

impl Playback {
    fn new(
        remote: RemoteFile,
        runtime: tokio::runtime::Handle,
        ctx: egui::Context,
        paused: bool,
    ) -> Result<Self> {
        let (original, transcoded, duration_ms) = match remote.reply {
            LibraryReply::Original { bytes } => (Some(bytes), false, None),
            LibraryReply::Transcoded { duration_ms } => (None, true, duration_ms),
            _ => bail!("unexpected playback reply from the host"),
        };
        let frames: Frame = Arc::default();
        let sink = gst::ElementFactory::make("appsink")
            .build()?
            .downcast::<AppSink>()
            .map_err(|_| anyhow!("could not create Video output"))?;
        sink.set_caps(Some(
            &gst::Caps::builder("video/x-raw")
                .field("format", "RGBA")
                .build(),
        ));
        let (frame, repaint) = (frames.clone(), ctx.clone());
        sink.set_callbacks(
            AppSinkCallbacks::builder()
                .new_sample(move |sink| display_sample(sink.pull_sample(), &frame, &repaint))
                .new_preroll({
                    let frame = frames.clone();
                    move |sink| display_sample(sink.pull_preroll(), &frame, &ctx)
                })
                .build(),
        );

        let pipeline = gst::ElementFactory::make("playbin")
            .build()
            .context("install the GStreamer playback plugin")?;
        pipeline.set_property("video-sink", &sink);
        pipeline.set_property("uri", "appsrc://");
        let bus = pipeline
            .bus()
            .context("Video pipeline has no message bus")?;
        let conn = remote.conn.clone();
        let source_error = Arc::new(Mutex::new(None));
        let report = source_error.clone();
        let streams = Arc::new(Mutex::new(Some((remote.send, remote.recv))));
        pipeline.connect("source-setup", false, move |values| {
            if let (Ok(source), Some((send, recv))) =
                (values[1].get::<AppSrc>(), streams.lock().unwrap().take())
            {
                configure_source(
                    &source,
                    runtime.clone(),
                    report.clone(),
                    original,
                    send,
                    recv,
                );
            }
            None
        });
        let playback = Self {
            conn,
            pipeline,
            bus,
            frame: frames,
            texture: None,
            source_error,
            transcoded,
            duration_ms,
        };
        playback.pipeline.set_state(if paused {
            gst::State::Paused
        } else {
            gst::State::Playing
        })?;
        Ok(playback)
    }

    fn position(&self) -> u64 {
        self.pipeline
            .query_position::<gst::ClockTime>()
            .map_or(0, |t| t.mseconds())
    }

    fn duration(&self) -> Option<u64> {
        if self.transcoded {
            self.duration_ms
        } else {
            self.pipeline
                .query_duration::<gst::ClockTime>()
                .map(|t| t.mseconds())
        }
    }

    fn stop(&self) {
        self.conn.close(0u32.into(), b"video closed");
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stop();
    }
}

fn display_sample(
    sample: Result<gst::Sample, gst::glib::BoolError>,
    frame: &Frame,
    ctx: &egui::Context,
) -> Result<gst::FlowSuccess, gst::FlowError> {
    use gstreamer_video::VideoFrameExt;

    let sample = sample.map_err(|_| gst::FlowError::Eos)?;
    let caps = sample.caps().ok_or(gst::FlowError::Error)?;
    let info = gstreamer_video::VideoInfo::from_caps(caps).map_err(|_| gst::FlowError::Error)?;
    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
    let raw = gstreamer_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
        .map_err(|_| gst::FlowError::Error)?;
    let data = raw.plane_data(0).map_err(|_| gst::FlowError::Error)?;
    let (width, height) = (info.width() as usize, info.height() as usize);
    let stride = usize::try_from(raw.plane_stride()[0]).map_err(|_| gst::FlowError::Error)?;
    let row_bytes = width.checked_mul(4).ok_or(gst::FlowError::Error)?;
    if stride == 0 || row_bytes > stride || data.len() / stride < height {
        return Err(gst::FlowError::Error);
    }
    let pixels = data
        .chunks_exact(stride)
        .take(height)
        .flat_map(|row| {
            row[..row_bytes]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| egui::Color32::from_rgb(p[0], p[1], p[2]))
        })
        .collect();
    *frame.lock().unwrap() = Some(egui::ColorImage::new([width, height], pixels));
    ctx.request_repaint();
    Ok(gst::FlowSuccess::Ok)
}

fn configure_source(
    source: &AppSrc,
    runtime: tokio::runtime::Handle,
    error: Arc<Mutex<Option<String>>>,
    original: Option<u64>,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
) {
    source.set_format(gst::Format::Bytes);
    let position = Arc::new(Mutex::new(0u64));
    let seek_position = position.clone();
    if let Some(bytes) = original {
        source.set_size(bytes.try_into().unwrap_or(-1));
        source.set_stream_type(AppStreamType::Seekable);
    } else {
        let _ = send.finish();
    }
    let chunk = if original.is_some() {
        FILE_CHUNK as usize
    } else {
        64 * 1024
    };
    let mut data = vec![0; chunk];
    source.set_callbacks(
        AppSrcCallbacks::builder()
            .seek_data_if_some(original.map(move |size| {
                move |_: &AppSrc, offset| {
                    *seek_position.lock().unwrap() = offset;
                    offset <= size
                }
            }))
            .need_data(move |src, _| {
                let offset = *position.lock().unwrap();
                let read = runtime.block_on(async {
                    if let Some(size) = original {
                        let bytes = size.saturating_sub(offset).min(chunk as u64) as u32;
                        if bytes == 0 {
                            return Ok(0);
                        }
                        tokio::time::timeout(Duration::from_secs(8), async {
                            proto::write_msg(&mut send, &FileRead { offset, bytes }).await?;
                            recv.read_exact(&mut data[..bytes as usize]).await?;
                            anyhow::Ok(bytes as usize)
                        })
                        .await
                        .context("timed out reading the original file")?
                    } else {
                        Ok(recv.read(&mut data).await?.unwrap_or(0))
                    }
                });
                match read {
                    Ok(0) => {
                        let _ = src.end_of_stream();
                    }
                    Ok(count) => {
                        *position.lock().unwrap() = offset + count as u64;
                        let mut buffer = gst::Buffer::from_slice(data[..count].to_vec());
                        let writable = buffer.get_mut().unwrap();
                        writable.set_offset(offset);
                        writable.set_offset_end(offset + count as u64);
                        let _ = src.push_buffer(buffer);
                    }
                    Err(e) => {
                        *error.lock().unwrap() = Some(format!("Video stream ended: {e:#}"));
                        let _ = src.end_of_stream();
                    }
                }
            })
            .build(),
    );
}

#[cfg(test)]
mod local_host_smoke {
    use super::*;
    use crate::profile::Profile;
    use crate::proto::{Hello, Reply, Request};
    use std::net::SocketAddr;

    #[test]
    #[ignore = "requires a separate test host with a short test.mp4 library item and X11 desktop"]
    fn video_and_desktop() -> Result<()> {
        exercise_host(true)
    }

    #[test]
    #[ignore = "requires a separate test host with test.mp4 and no accessible X11 desktop"]
    fn video_with_unavailable_desktop() -> Result<()> {
        exercise_host(false)
    }

    fn exercise_host(desktop_available: bool) -> Result<()> {
        media::init()?;
        let addr = std::env::var("ORD_SMOKE_ADDR")?.parse()?;
        let rt = tokio::runtime::Runtime::new()?;
        let endpoint = rt.block_on(async { net::client() })?;
        let path = rt.block_on(async {
            let (_, _, _, reply) = library::open(&endpoint, addr, LibraryRequest::Roots).await?;
            let LibraryReply::Roots(roots) = reply else {
                bail!("no roots");
            };
            Ok::<_, anyhow::Error>(MediaPath {
                library: roots
                    .first()
                    .context("share the test library on the host")?
                    .id,
                parts: vec!["test.mp4".into()],
            })
        })?;
        for start in [None, Some(2_000)] {
            let remote = rt.block_on(async {
                let (conn, send, recv, reply) = library::open(
                    &endpoint,
                    addr,
                    LibraryRequest::Open {
                        path: path.clone(),
                        start_ms: start,
                    },
                )
                .await?;
                Ok::<_, anyhow::Error>(RemoteFile {
                    conn,
                    send,
                    recv,
                    reply,
                })
            })?;
            let playback =
                Playback::new(remote, rt.handle().clone(), egui::Context::default(), false)?;
            assert_eq!(playback.transcoded, start.is_some());
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while playback.frame.lock().unwrap().is_none() {
                check_media(&playback)?;
                assert!(
                    std::time::Instant::now() < deadline,
                    "video did not produce a frame"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
            eprintln!(
                "video frame received at {:?}, duration {:?}",
                start,
                playback.duration()
            );
            assert_eq!(playback.duration(), Some(10_000));
            playback.pipeline.set_state(gst::State::Paused)?;
            if start.is_none() {
                playback.pipeline.seek_simple(
                    gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                    gst::ClockTime::from_seconds(5),
                )?;
                playback.pipeline.set_state(gst::State::Playing)?;
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while playback.position() < 4_900 {
                    check_media(&playback)?;
                    assert!(std::time::Instant::now() < deadline, "video didn't seek");
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
            drop(playback);
        }
        rt.block_on(async {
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
                    Reply::Accepted(session) => assert_eq!((session.fps, session.profile), (60, profile)),
                    other => bail!("desktop rejected: {other:?}"),
                }
                if cycle == 0 {
                    let (_, _, busy) = desktop_request(&endpoint, addr, Profile::Game).await?;
                    assert!(matches!(busy, Reply::Refused(reason) if reason.contains("already in a session")));
                    let (media, _, _, reply) = library::open(&endpoint, addr,
                        LibraryRequest::Open { path: path.clone(), start_ms: None }).await?;
                    assert!(matches!(reply, LibraryReply::Original { .. }));
                    media.close(0u32.into(), b"media ended");
                    assert!(client::probe(&endpoint, addr).await?.busy);
                }
                let mut video = conn.accept_uni().await?;
                let mut bytes = [0; proto::VideoHeader::SIZE];
                tokio::time::timeout(Duration::from_secs(3), video.read_exact(&mut bytes))
                    .await??;
                assert!(proto::VideoHeader::decode(&bytes).len > 0);
                let info = client::probe(&endpoint, addr).await?;
                assert!(info.busy);
                conn.close(0u32.into(), b"smoke test finished");
                wait_for_slot(&endpoint, addr).await?;
            }
            Ok(())
        })
    }

    async fn wait_for_slot(endpoint: &quinn::Endpoint, addr: SocketAddr) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while client::probe(endpoint, addr).await?.busy {
            assert!(
                tokio::time::Instant::now() < deadline,
                "desktop did not release its slot"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }

    async fn desktop_request(
        endpoint: &quinn::Endpoint,
        addr: SocketAddr,
        profile: Profile,
    ) -> Result<(quinn::Connection, quinn::SendStream, Reply)> {
        let conn = client::open(endpoint, addr).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        proto::write_msg(
            &mut send,
            &Hello {
                version: proto::VERSION,
                request: Request::Session { profile },
            },
        )
        .await?;
        let reply = tokio::time::timeout(Duration::from_secs(15), proto::read_msg(&mut recv))
            .await??
            .context("missing desktop reply")?;
        Ok((conn, send, reply))
    }

    fn check_media(playback: &Playback) -> Result<()> {
        if let Some(error) = playback.source_error.lock().unwrap().as_deref() {
            bail!(error.to_string());
        }
        while let Some(message) = playback.bus.pop() {
            if let gst::MessageView::Error(error) = message.view() {
                bail!("{} ({:?})", error.error(), error.debug());
            }
        }
        Ok(())
    }
}
