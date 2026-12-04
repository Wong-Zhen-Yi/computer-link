//! [DEBUG-g4me] Game-profile latency harness: the real host capture/encode
//! pipeline feeding the real viewer decode pipeline in one process, so every
//! stage is timed on one clock. Run with:
//!
//! cargo test --release game_latency -- --ignored --nocapture

use std::collections::HashMap;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks, AppSrc};

use super::{EncoderSettings, Pipe};
use crate::profile::Profile;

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

#[derive(Default, Clone, Copy)]
struct Frame {
    captured: Option<Instant>,
    encoded: Option<Instant>,
    decoded: Option<Instant>,
    bytes: usize,
    key: bool,
}

fn pct(mut v: Vec<f64>, p: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() - 1) as f64 * p).round() as usize]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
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
    let frames: Arc<Mutex<HashMap<u64, Frame>>> = Default::default();

    // Viewer side, with the real decode chain; only the window is swapped out.
    let view_desc = super::client_video(&decoder, Profile::Game).replace(
        &format!("{} name=sink", super::video_sink()),
        "fakesink name=sink sync=false",
    );
    let mut view = Pipe::parse(&view_desc).unwrap();
    super::configure_client_video(&view, Profile::Game).ok();
    let src: AppSrc = view.get("src").unwrap().downcast().unwrap();
    let f = frames.clone();
    view.get("sink")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(b) = info.buffer() {
                static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 {
                    println!("[DEBUG-g4me] decoded pts {:?}", b.pts());
                }
                if let Some(pts) = b.pts()
                    && let Some(fr) = f.lock().unwrap().get_mut(&pts.nseconds())
                {
                    fr.decoded.get_or_insert(Instant::now());
                }
            }
            gst::PadProbeReturn::Ok
        });
    view.start("view", |e| panic!("view: {e}")).unwrap();

    // Host side, exactly as a Game session over a direct LAN builds it.
    let mut host = Pipe::parse(&super::host_video(&encoder, 60)).unwrap();
    super::configure_encoder(
        &host.get("enc").unwrap(),
        &encoder,
        EncoderSettings::new(Profile::Game, true),
        60,
    );
    let f = frames.clone();
    host.get("cap")
        .unwrap()
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(b) = info.buffer()
                && let Some(pts) = b.pts()
            {
                static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 {
                    println!("[DEBUG-g4me] captured pts {:?}", b.pts());
                }
                f.lock()
                    .unwrap()
                    .entry(pts.nseconds())
                    .or_default()
                    .captured = Some(Instant::now());
            }
            gst::PadProbeReturn::Ok
        });
    // nvh264enc rebases timestamps; map its output back to capture PTS.
    let first_in = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
    let fi = first_in.clone();
    host.get("enc")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(pts) = info.buffer().and_then(|b| b.pts()) {
                let _ = fi.compare_exchange(
                    u64::MAX,
                    pts.nseconds(),
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
            gst::PadProbeReturn::Ok
        });
    let first_out = std::sync::atomic::AtomicU64::new(u64::MAX);
    let sink: AppSink = host.get("sink").unwrap().downcast().unwrap();
    let f = frames.clone();
    sink.set_callbacks(
        AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let b = sample.buffer().unwrap();
                let now = Instant::now();
                static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 {
                    println!("[DEBUG-g4me] encoded pts {:?}", b.pts());
                }
                let mut key = None;
                if let Some(pts) = b.pts() {
                    let _ = first_out.compare_exchange(
                        u64::MAX,
                        pts.nseconds(),
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    let k = pts.nseconds() - first_out.load(std::sync::atomic::Ordering::Relaxed)
                        + first_in.load(std::sync::atomic::Ordering::Relaxed);
                    key = Some(k);
                    let mut m = f.lock().unwrap();
                    let fr = m.entry(k).or_default();
                    fr.encoded = Some(now);
                    fr.bytes = b.size();
                    fr.key = !b.flags().contains(gst::BufferFlags::DELTA_UNIT);
                }
                let mut out = b.copy();
                out.get_mut().unwrap().set_dts(gst::ClockTime::NONE);
                if let Some(k) = key {
                    out.get_mut()
                        .unwrap()
                        .set_pts(gst::ClockTime::from_nseconds(k));
                }
                let _ = src.push_buffer(out);
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    host.start("host", |e| panic!("host: {e}")).unwrap();

    std::thread::sleep(Duration::from_secs(6));
    drop(host);
    drop(view);

    let mut all: Vec<Frame> = frames.lock().unwrap().values().copied().collect();
    all.sort_by_key(|f| f.captured);
    // Skip the first second of warm-up.
    let all: Vec<Frame> = all.into_iter().skip(60).collect();
    let done: Vec<&Frame> = all
        .iter()
        .filter(|f| f.captured.is_some() && f.encoded.is_some() && f.decoded.is_some())
        .collect();
    let enc: Vec<f64> = done
        .iter()
        .map(|f| ms(f.encoded.unwrap() - f.captured.unwrap()))
        .collect();
    let dec: Vec<f64> = done
        .iter()
        .map(|f| ms(f.decoded.unwrap() - f.encoded.unwrap()))
        .collect();
    // Model the wire: frames leave back to back over a link of `link_mbit`.
    let mut free = None::<Instant>;
    let mut wire = Vec::new();
    for f in &done {
        let start = free.map_or(f.encoded.unwrap(), |t| t.max(f.encoded.unwrap()));
        let end = start + Duration::from_secs_f64(f.bytes as f64 * 8.0 / (link_mbit * 1e6));
        free = Some(end);
        wire.push(ms(end - f.encoded.unwrap()));
    }
    let total: Vec<f64> = (0..done.len()).map(|i| enc[i] + dec[i] + wire[i]).collect();
    let keys: Vec<usize> = done.iter().filter(|f| f.key).map(|f| f.bytes).collect();
    let deltas: Vec<f64> = done
        .iter()
        .filter(|f| !f.key)
        .map(|f| f.bytes as f64)
        .collect();
    println!(
        "[DEBUG-g4me] raw: cap={} enc={} dec={} cap+enc={}",
        all.iter().filter(|f| f.captured.is_some()).count(),
        all.iter().filter(|f| f.encoded.is_some()).count(),
        all.iter().filter(|f| f.decoded.is_some()).count(),
        all.iter()
            .filter(|f| f.captured.is_some() && f.encoded.is_some())
            .count()
    );
    let captured = all.iter().filter(|f| f.captured.is_some()).count();
    println!(
        "[DEBUG-g4me] {encoder}->{decoder} captured={captured} encoded={} decoded={} keyframes={} key_bytes_max={} delta_bytes_p50={:.0} p95={:.0}",
        all.iter().filter(|f| f.encoded.is_some()).count(),
        done.len(),
        keys.len(),
        keys.iter().max().unwrap_or(&0),
        pct(deltas.clone(), 0.5),
        pct(deltas, 0.95),
    );
    for (name, v) in [
        ("capture->encoded", &enc),
        ("encoded->decoded", &dec),
        ("wire@link", &wire),
        ("TOTAL", &total),
    ] {
        println!(
            "[DEBUG-g4me] {name:18} p50={:6.1} p95={:6.1} max={:6.1} ms",
            pct(v.clone(), 0.5),
            pct(v.clone(), 0.95),
            pct(v.clone(), 1.0)
        );
    }
    let p95 = pct(total, 0.95);
    assert!(
        p95 <= budget_ms,
        "game latency p95 {p95:.1} ms exceeds {budget_ms} ms (link {link_mbit} Mbit/s)"
    );
}
