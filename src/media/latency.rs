//! Game-profile latency harness: the real host capture/encode pipeline feeding
//! the real viewer decode pipeline in one process, timed through the production
//! `telemetry::host::HostTiming` module. Run with:
//!
//! cargo test --release game_latency -- --ignored --nocapture

use std::collections::HashMap;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks, AppSrc};

use super::{EncoderSettings, Pipe};
use crate::profile::Profile;
use crate::telemetry::StageDistribution;
use crate::telemetry::host::HostTiming;

const DISPLAY: &str = ":97";

struct Kill(Vec<Child>);
impl Drop for Kill {
    fn drop(&mut self) {
        for c in &mut self.0 {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[derive(Clone, Copy)]
struct FrameRecord {
    seq: u64,
    encoded_at: Instant,
    capture_to_encode: Option<Duration>,
    convert: Option<Duration>,
    encode: Option<Duration>,
    decoded_at: Option<Instant>,
    bytes: usize,
    key: bool,
}

fn pct_usize(mut v: Vec<usize>, p: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_unstable();
    v[((v.len() - 1) as f64 * p).round() as usize] as f64
}

#[test]
#[ignore = "needs Xvfb and a hardware encoder"]
fn game_latency() {
    let encoder = std::env::var("CL_ENCODER").unwrap_or_else(|_| "nvh264enc".into());
    let decoder = std::env::var("CL_DECODER").unwrap_or_else(|_| "nvh264dec".into());
    let link_mbit: f64 = std::env::var("CL_LINK_MBIT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100.0);
    let budget_ms: f64 = std::env::var("CL_BUDGET_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(35.0);

    let real = std::env::var("CL_DISPLAY").ok();
    let display = real.clone().unwrap_or(DISPLAY.into());
    let mut kids = Vec::new();
    if real.is_none() {
        let xvfb = Command::new("Xvfb")
            .args([DISPLAY, "-screen", "0", "1920x1080x24", "-nolisten", "tcp"])
            .spawn()
            .expect("Xvfb");
        std::thread::sleep(Duration::from_millis(800));
        // Full-screen motion, like a game: every pixel changes every frame.
        let content = Command::new("gst-launch-1.0")
            .env("DISPLAY", DISPLAY)
            .args([
                "-q",
                "videotestsrc",
                "pattern=smpte",
                "horizontal-speed=12",
                "is-live=true",
                "!",
                "video/x-raw,width=1920,height=1080,framerate=60/1",
                "!",
                "ximagesink",
            ])
            .spawn()
            .expect("content");
        kids = vec![content, xvfb];
        std::thread::sleep(Duration::from_millis(1000));
    }
    let _guard = Kill(kids);
    // SAFETY: this ignored test runs alone.
    unsafe { std::env::set_var("DISPLAY", &display) };

    super::init().unwrap();
    let frames: Arc<Mutex<HashMap<u64, FrameRecord>>> = Default::default();

    // Viewer side, with the real decode chain; only the window is swapped out.
    let view_desc = super::client_video(&decoder, Profile::Game).replace(
        &format!("{} name=sink", super::video_sink()),
        "fakesink name=sink sync=false",
    );
    let mut view = Pipe::parse(&view_desc).unwrap();
    super::configure_client_video(
        &view,
        Profile::Game,
        Profile::Game.fps(),
        super::Picture::default(),
    )
    .ok();
    let src: AppSrc = view.get("src").unwrap().downcast().unwrap();
    let f = frames.clone();
    view.get("sink")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(pts) = info.buffer().and_then(|b| b.pts())
                && let Some(fr) = f.lock().unwrap().get_mut(&pts.nseconds())
            {
                fr.decoded_at.get_or_insert(Instant::now());
            }
            gst::PadProbeReturn::Ok
        });
    view.start("view", |e| panic!("view: {e}")).unwrap();

    // Host side, timed through the production `HostTiming` module.
    let mut host = Pipe::parse(&super::host_video(&encoder, 60)).unwrap();
    super::configure_encoder(
        &host.get("enc").unwrap(),
        &encoder,
        EncoderSettings::new(Profile::Game, true),
    );
    let timing = HostTiming::attach(&host);
    let timing_cb = timing.clone();
    let next_seq = AtomicU64::new(1);
    let sink: AppSink = host.get("sink").unwrap().downcast().unwrap();
    let f = frames.clone();
    sink.set_callbacks(
        AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let b = sample.buffer().unwrap();
                let now = Instant::now();
                let seq = next_seq.fetch_add(1, Ordering::Relaxed);
                let host_stage = b
                    .pts()
                    .and_then(|pts| timing_cb.encoded(pts.nseconds(), now));
                f.lock().unwrap().insert(
                    seq,
                    FrameRecord {
                        seq,
                        encoded_at: now,
                        capture_to_encode: host_stage.map(|t| t.capture_to_encode),
                        convert: host_stage.and_then(|t| t.convert),
                        encode: host_stage.and_then(|t| t.encode),
                        decoded_at: None,
                        bytes: b.size(),
                        key: !b.flags().contains(gst::BufferFlags::DELTA_UNIT),
                    },
                );
                let mut out = b.copy();
                let out_ref = out.get_mut().unwrap();
                out_ref.set_dts(gst::ClockTime::NONE);
                out_ref.set_pts(gst::ClockTime::from_nseconds(seq));
                let _ = src.push_buffer(out);
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    host.start("host", |e| panic!("host: {e}")).unwrap();

    std::thread::sleep(Duration::from_secs(6));
    drop(host);
    drop(view);

    let mut all: Vec<FrameRecord> = frames.lock().unwrap().values().copied().collect();
    all.sort_by_key(|f| f.seq);
    // Skip the first second of warm-up.
    let all: Vec<FrameRecord> = all.into_iter().skip(60).collect();
    let done: Vec<&FrameRecord> = all
        .iter()
        .filter(|f| f.capture_to_encode.is_some() && f.decoded_at.is_some())
        .collect();

    let mut convert_dist = StageDistribution::default();
    let mut encode_dist = StageDistribution::default();
    let mut cap_enc_dist = StageDistribution::default();
    let mut dec_dist = StageDistribution::default();
    let mut wire_dist = StageDistribution::default();
    let mut total_dist = StageDistribution::default();

    // Model the wire: frames leave back to back over a link of `link_mbit`.
    let mut free = None::<Instant>;
    for f in &done {
        let cap_enc = f.capture_to_encode.unwrap();
        let dec = f
            .decoded_at
            .unwrap()
            .saturating_duration_since(f.encoded_at);
        let start = free.map_or(f.encoded_at, |t| t.max(f.encoded_at));
        let end = start + Duration::from_secs_f64(f.bytes as f64 * 8.0 / (link_mbit * 1e6));
        free = Some(end);
        let wire = end.saturating_duration_since(f.encoded_at);

        if let Some(c) = f.convert {
            convert_dist.record(c);
        }
        if let Some(e) = f.encode {
            encode_dist.record(e);
        }
        cap_enc_dist.record(cap_enc);
        dec_dist.record(dec);
        wire_dist.record(wire);
        total_dist.record(cap_enc + dec + wire);
    }

    let keys: Vec<usize> = done.iter().filter(|f| f.key).map(|f| f.bytes).collect();
    let deltas: Vec<usize> = done.iter().filter(|f| !f.key).map(|f| f.bytes).collect();
    println!(
        "{encoder}->{decoder} encoded={} decoded={} keyframes={} key_bytes_max={} delta_bytes_p50={:.0} p95={:.0}",
        all.len(),
        done.len(),
        keys.len(),
        keys.iter().max().unwrap_or(&0),
        pct_usize(deltas.clone(), 0.5),
        pct_usize(deltas, 0.95),
    );
    for (name, mut dist) in [
        ("capture->enc.sink", convert_dist),
        ("enc.sink->encoded", encode_dist),
        ("capture->encoded", cap_enc_dist),
        ("encoded->decoded", dec_dist),
        ("wire@link", wire_dist),
    ] {
        if let Some(s) = dist.take() {
            println!(
                "{name:18} p50={:6.1} p95={:6.1} max={:6.1} ms",
                s.p50_ms, s.p95_ms, s.max_ms
            );
        }
    }
    let total = total_dist.take().expect("at least one decoded frame");
    println!(
        "{:18} p50={:6.1} p95={:6.1} max={:6.1} ms",
        "TOTAL", total.p50_ms, total.p95_ms, total.max_ms
    );
    assert!(
        total.p95_ms <= budget_ms,
        "game latency p95 {:.1} ms exceeds {budget_ms} ms (link {link_mbit} Mbit/s)",
        total.p95_ms
    );
}
