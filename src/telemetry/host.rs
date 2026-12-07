//! Host-side video frame timing, drop accounting, and 5-second telemetry.
//!
//! Tracks each frame across capture (`cap.src`), encoder input (`enc.sink`),
//! encoder output (`appsink`), host queue wait, and QUIC send-window wait.
//! Resists mid-session encoder PTS rebasing and always produces a wire-safe
//! `HostTimings` value so negotiated framing can never desync on an unmatched
//! PTS.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;

use crate::media::Pipe;
use crate::pacer::PacerSnapshot;
use crate::proto::HostTimings;
use crate::telemetry::{LatencySummary, StageDistribution, micros, nonzero_micros};

/// Capture/encode entries kept for PTS matching (~1 second at 60 fps).
const HISTORY: usize = 64;

/// Tolerance when delta-matching consecutive misses after a mid-session PTS rebase.
const REBASE_DELTA_TOLERANCE_NS: i128 = 1_000_000;

/// Per-frame host pipeline breakdown produced when a frame leaves the encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodedTiming {
    /// Capture (`cap.src`) to encoder input (`enc.sink`), covering the leaky
    /// queue and color conversion / upload.
    pub convert: Option<Duration>,
    /// Encoder input (`enc.sink`) to encoder output (`appsink`).
    pub encode: Option<Duration>,
    /// Capture (`cap.src`) to encoder output (`appsink`), matching the wire
    /// `HostTimings::encode_us` field.
    pub capture_to_encode: Duration,
}

/// Host drop and cancellation counts within one reporting window.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HostDrops {
    /// Frames captured by `cap` that never reached `enc.sink` (leaky queue).
    pub pre_encode: u64,
    /// Encoded frames dropped because the appsink-to-pacer queue was full.
    pub queue_full: u64,
    /// Frames cancelled before or during QUIC stream transmission.
    pub cancelled: u64,
    /// Encoded frames whose PTS could not be matched to a capture timestamp.
    pub unmatched_pts: u64,
}

/// One 5-second host-side stage timing and drop snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct HostTimingSnapshot {
    pub encoded_fps: f64,
    pub convert: Option<LatencySummary>,
    pub encode: Option<LatencySummary>,
    pub capture_to_encode: Option<LatencySummary>,
    pub host_queue: Option<LatencySummary>,
    pub quic_send: Option<LatencySummary>,
    pub drops: HostDrops,
}

impl HostTimingSnapshot {
    /// Prefix used in host logs so foreground log listeners (macOS) can ignore
    /// periodic timing readouts without overwriting session status text.
    pub const LOG_PREFIX: &'static str = "host timing: ";

    pub fn describe(&self) -> String {
        let mut line = format!("{}{:.0} fps", Self::LOG_PREFIX, self.encoded_fps);
        for (name, summary) in [
            ("convert", self.convert),
            ("encode", self.encode),
            ("queue", self.host_queue),
            ("quic send", self.quic_send),
        ] {
            if let Some(s) = summary {
                line += &format!(
                    ", {name} p50 {:.1}/p95 {:.1}/max {:.1} ms",
                    s.p50_ms, s.p95_ms, s.max_ms
                );
            }
        }
        if self.convert.is_none()
            && self.encode.is_none()
            && let Some(s) = self.capture_to_encode
        {
            line += &format!(
                ", capture-encode p50 {:.1}/p95 {:.1}/max {:.1} ms",
                s.p50_ms, s.p95_ms, s.max_ms
            );
        }
        let d = self.drops;
        if d.pre_encode > 0 || d.queue_full > 0 || d.cancelled > 0 || d.unmatched_pts > 0 {
            line += &format!(
                ", drops pre={} queue={} cancel={} unmatched={}",
                d.pre_encode, d.queue_full, d.cancelled, d.unmatched_pts
            );
        }
        line
    }

    /// Formats the 5-second host log line including `Pacer` diagnostics.
    pub fn describe_with_pacer(&self, pacer: &PacerSnapshot) -> String {
        let mut line = self.describe();
        line += &format!(
            ", pacer {:.1} Mbit/s",
            f64::from(pacer.target_kbps) / 1000.0
        );
        if let Some(delivered) = pacer.delivered_kbps {
            line += &format!(" (delivered {:.1} Mbit/s)", f64::from(delivered) / 1000.0);
        }
        if pacer.loss_pct >= 0.05 {
            line += &format!(", loss {:.1}%", pacer.loss_pct);
        }
        if pacer.bitrate_cuts > 0
            || pacer.stale_resets > 0
            || pacer.keyframe_requests > 0
            || pacer.bottleneck_hits > 0
        {
            line += &format!(
                ", adapt cuts={} raises={} resets={} keyframes={} hits={}",
                pacer.bitrate_cuts,
                pacer.bitrate_raises,
                pacer.stale_resets,
                pacer.keyframe_requests,
                pacer.bottleneck_hits
            );
        }
        line
    }
}

#[derive(Debug, Clone, Copy)]
struct CaptureEntry {
    pts: u64,
    at: Instant,
}

#[derive(Debug, Clone, Copy)]
struct EncodeInputEntry {
    pts: u64,
    captured_at: Option<Instant>,
    enc_in_at: Instant,
}

#[derive(Default)]
struct State {
    captured: VecDeque<CaptureEntry>,
    encoding: VecDeque<EncodeInputEntry>,
    first_input: Option<u64>,
    /// Output PTS minus input PTS, learned from the first encoded frame and
    /// re-learned if the encoder rebases timestamps mid-session.
    rebase: Option<i128>,
    last_miss_out_pts: Option<u64>,

    encoded_frames: u64,
    convert: StageDistribution,
    encode: StageDistribution,
    capture_to_encode: StageDistribution,
    host_queue: StageDistribution,
    quic_send: StageDistribution,
    drops: HostDrops,
}

impl State {
    fn captured(&mut self, pts: u64, at: Instant) {
        if self.captured.len() == HISTORY {
            self.captured.pop_front();
        }
        self.captured.push_back(CaptureEntry { pts, at });
    }

    fn encoder_input(&mut self, pts: u64, at: Instant) {
        self.first_input.get_or_insert(pts);
        let captured_at = if let Some(i) = self.captured.iter().position(|e| e.pts == pts) {
            // Any earlier captured frames were dropped in the leaky queue.
            self.drops.pre_encode = self.drops.pre_encode.saturating_add(i as u64);
            let entry = self.captured[i];
            self.captured.drain(..=i);
            Some(entry.at)
        } else {
            None
        };
        if self.encoding.len() == HISTORY {
            self.encoding.pop_front();
        }
        self.encoding.push_back(EncodeInputEntry {
            pts,
            captured_at,
            enc_in_at: at,
        });
    }

    fn lookup_source(&mut self, source: u64, at: Instant) -> Option<EncodedTiming> {
        if let Some(i) = self.encoding.iter().position(|e| e.pts == source) {
            let entry = self.encoding[i];
            self.encoding.drain(..=i);
            let captured_at = entry.captured_at.or_else(|| {
                let ci = self.captured.iter().position(|c| c.pts == source)?;
                let cap = self.captured[ci].at;
                self.captured.drain(..=ci);
                Some(cap)
            })?;
            let convert = entry.enc_in_at.saturating_duration_since(captured_at);
            let encode = at.saturating_duration_since(entry.enc_in_at);
            let capture_to_encode = at.saturating_duration_since(captured_at);
            return Some(EncodedTiming {
                convert: Some(convert),
                encode: Some(encode),
                capture_to_encode,
            });
        }
        // Fallback if `enc.sink` probe was absent or missed the frame.
        let ci = self.captured.iter().position(|c| c.pts == source)?;
        let cap = self.captured[ci].at;
        self.captured.drain(..=ci);
        Some(EncodedTiming {
            convert: None,
            encode: None,
            capture_to_encode: at.saturating_duration_since(cap),
        })
    }

    /// Recovers from a mid-session encoder PTS rebase by matching the delta
    /// between two consecutive unmatched output PTS values against pending
    /// encoder inputs.
    fn try_recover_rebase(&mut self, out_pts: u64) -> Option<u64> {
        let prev_out = self.last_miss_out_pts?;
        let out_delta = out_pts as i128 - prev_out as i128;
        if out_delta <= 0 {
            return None;
        }
        for i in 0..self.encoding.len() {
            for j in (i + 1)..self.encoding.len() {
                let in_delta = self.encoding[j].pts as i128 - self.encoding[i].pts as i128;
                if (in_delta - out_delta).abs() <= REBASE_DELTA_TOLERANCE_NS {
                    let matched_in = self.encoding[j].pts;
                    self.rebase = Some(out_pts as i128 - matched_in as i128);
                    return Some(matched_in);
                }
            }
        }
        None
    }

    fn encoded(&mut self, out_pts: u64, at: Instant) -> Option<EncodedTiming> {
        self.encoded_frames = self.encoded_frames.saturating_add(1);
        let Some(first_input) = self.first_input else {
            self.drops.unmatched_pts = self.drops.unmatched_pts.saturating_add(1);
            return None;
        };
        let rebase = *self
            .rebase
            .get_or_insert(out_pts as i128 - first_input as i128);
        let source = u64::try_from(out_pts as i128 - rebase).ok();
        let timing = source
            .and_then(|src| self.lookup_source(src, at))
            .or_else(|| {
                let recovered = self.try_recover_rebase(out_pts)?;
                self.lookup_source(recovered, at)
            });
        match timing {
            Some(t) => {
                self.last_miss_out_pts = None;
                if let Some(convert) = t.convert {
                    self.convert.record(convert);
                }
                if let Some(encode) = t.encode {
                    self.encode.record(encode);
                }
                self.capture_to_encode.record(t.capture_to_encode);
                Some(t)
            }
            None => {
                self.last_miss_out_pts = Some(out_pts);
                self.drops.unmatched_pts = self.drops.unmatched_pts.saturating_add(1);
                None
            }
        }
    }

    fn take_snapshot(&mut self, elapsed: Duration) -> Option<HostTimingSnapshot> {
        let frames = std::mem::take(&mut self.encoded_frames);
        let drops = std::mem::take(&mut self.drops);
        let convert = self.convert.take();
        let encode = self.encode.take();
        let capture_to_encode = self.capture_to_encode.take();
        let host_queue = self.host_queue.take();
        let quic_send = self.quic_send.take();
        if frames == 0
            && drops == HostDrops::default()
            && host_queue.is_none()
            && quic_send.is_none()
        {
            return None;
        }
        let secs = elapsed.as_secs_f64().max(1e-6);
        Some(HostTimingSnapshot {
            encoded_fps: frames as f64 / secs,
            convert,
            encode,
            capture_to_encode,
            host_queue,
            quic_send,
            drops,
        })
    }
}

/// Deep host-side timing tracker shared across the capture pipeline, appsink,
/// pacer loop, and `framelink::Sender`.
#[derive(Default)]
pub struct HostTiming {
    state: Mutex<State>,
}

impl HostTiming {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Attaches buffer probes to `cap.src` and `enc.sink` on `pipe` (matching
    /// the element names used by `media::host_video` on Linux, Windows, and
    /// macOS).
    pub fn attach(pipe: &Pipe) -> Arc<Self> {
        let timing = Self::new();
        timing.attach_probes(pipe);
        timing
    }

    pub fn attach_probes(self: &Arc<Self>, pipe: &Pipe) {
        let probe = |element: &str, pad_name: &str, on_buffer: Box<dyn Fn(u64) + Send + Sync>| {
            if let Some(pad) = pipe.get(element).ok().and_then(|e| e.static_pad(pad_name)) {
                pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    if let Some(pts) = info.buffer().and_then(|b| b.pts()) {
                        on_buffer(pts.nseconds());
                    }
                    gst::PadProbeReturn::Ok
                });
            }
        };
        let t = Arc::clone(self);
        probe(
            "cap",
            "src",
            Box::new(move |pts| t.captured(pts, Instant::now())),
        );
        let t = Arc::clone(self);
        probe(
            "enc",
            "sink",
            Box::new(move |pts| t.encoder_input(pts, Instant::now())),
        );
    }

    /// Records a captured frame leaving `cap.src`.
    pub fn captured(&self, pts: u64, at: Instant) {
        self.state.lock().unwrap().captured(pts, at);
    }

    /// Records a frame entering `enc.sink`.
    pub fn encoder_input(&self, pts: u64, at: Instant) {
        self.state.lock().unwrap().encoder_input(pts, at);
    }

    /// Records an encoded frame leaving `appsink`, returning its detailed stage
    /// breakdown when its PTS matched.
    pub fn encoded(&self, pts: u64, at: Instant) -> Option<EncodedTiming> {
        self.state.lock().unwrap().encoded(pts, at)
    }

    /// Records an encoded frame leaving `appsink` and returns a wire-ready
    /// `HostTimings` value. When `pts` is missing or unmatched, `encode_us` is
    /// set to `HostTimings::UNKNOWN_ENCODE_US` (`0`) so negotiated framing
    /// stays aligned.
    pub fn wire_timings(&self, pts: Option<u64>, at: Instant) -> HostTimings {
        let encode_us = match pts {
            Some(pts) => self
                .encoded(pts, at)
                .map_or(HostTimings::UNKNOWN_ENCODE_US, |t| {
                    nonzero_micros(t.capture_to_encode)
                }),
            None => {
                let mut state = self.state.lock().unwrap();
                state.encoded_frames = state.encoded_frames.saturating_add(1);
                state.drops.unmatched_pts = state.drops.unmatched_pts.saturating_add(1);
                HostTimings::UNKNOWN_ENCODE_US
            }
        };
        HostTimings {
            encode_us,
            queue_us: 0,
        }
    }

    /// Records a frame dropped because the appsink-to-pacer queue was full.
    pub fn record_queue_drop(&self) {
        let mut state = self.state.lock().unwrap();
        state.drops.queue_full = state.drops.queue_full.saturating_add(1);
    }

    /// Records total host queue wait (appsink -> pacer -> `framelink::Sender`
    /// dequeue) and stamps it onto `timings.queue_us` if provided.
    pub fn record_queue_wait(&self, wait: Duration) {
        self.state.lock().unwrap().host_queue.record(wait);
    }

    /// Adds `extra` wait onto an existing `HostTimings`, records the total
    /// host queue wait, and returns the updated `HostTimings`.
    pub fn finalize_queue_wait(&self, timings: Option<&mut HostTimings>, extra: Duration) {
        let total = match timings {
            Some(t) => {
                t.queue_us = t.queue_us.saturating_add(micros(extra));
                Duration::from_micros(u64::from(t.queue_us))
            }
            None => extra,
        };
        self.record_queue_wait(total);
    }

    /// Records QUIC send-window and stream-open wait (`open_uni` + write).
    pub fn record_quic_send(&self, wait: Duration) {
        self.state.lock().unwrap().quic_send.record(wait);
    }

    /// Records a frame cancelled before or during QUIC transmission.
    pub fn record_cancelled(&self) {
        let mut state = self.state.lock().unwrap();
        state.drops.cancelled = state.drops.cancelled.saturating_add(1);
    }

    /// Drains the current reporting window into a snapshot, or `None` if no
    /// activity occurred during `elapsed`.
    pub fn take_snapshot(&self, elapsed: Duration) -> Option<HostTimingSnapshot> {
        self.state.lock().unwrap().take_snapshot(elapsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    const H: u64 = 3_600_000_000_000;

    /// PTS from a real nvh264enc run (`game_latency`): the capture element
    /// stamps running time, and the encoder rebases its output to 1000 h.
    #[test]
    fn splits_convert_and_encode_across_nvenc_rebased_timestamps() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let timing = HostTiming::new();

        timing.captured(40_210_724, at(40));
        timing.encoder_input(40_210_724, at(41));
        timing.captured(50_000_000, at(50));
        timing.encoder_input(50_000_000, at(52));
        timing.captured(66_666_666, at(67));
        timing.encoder_input(66_666_666, at(69));

        assert_eq!(
            timing.encoded(1000 * H, at(44)),
            Some(EncodedTiming {
                convert: Some(Duration::from_millis(1)),
                encode: Some(Duration::from_millis(3)),
                capture_to_encode: Duration::from_millis(4),
            })
        );
        assert_eq!(
            timing.encoded(1000 * H + 9_789_276, at(55)),
            Some(EncodedTiming {
                convert: Some(Duration::from_millis(2)),
                encode: Some(Duration::from_millis(3)),
                capture_to_encode: Duration::from_millis(5),
            })
        );
        assert_eq!(
            timing.encoded(1000 * H + 26_455_942, at(73)),
            Some(EncodedTiming {
                convert: Some(Duration::from_millis(2)),
                encode: Some(Duration::from_millis(4)),
                capture_to_encode: Duration::from_millis(6),
            })
        );
    }

    #[test]
    fn counts_pre_encoder_leaky_drops_without_shifting_later_frames() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let timing = HostTiming::new();

        for i in 0..4 {
            timing.captured(i * 16 * MS, at(i * 16));
        }
        // Frame at 16 ms dropped in leaky queue before encoder input.
        timing.encoder_input(0, at(1));
        timing.encoder_input(32 * MS, at(34));
        timing.encoder_input(48 * MS, at(50));

        assert_eq!(
            timing.encoded(0, at(3)).map(|t| t.capture_to_encode),
            Some(Duration::from_millis(3))
        );
        assert_eq!(
            timing.encoded(32 * MS, at(37)).map(|t| t.capture_to_encode),
            Some(Duration::from_millis(5))
        );
        assert_eq!(
            timing.encoded(48 * MS, at(52)).map(|t| t.capture_to_encode),
            Some(Duration::from_millis(4))
        );

        let snap = timing.take_snapshot(Duration::from_secs(1)).unwrap();
        assert_eq!(snap.drops.pre_encode, 1);
        assert_eq!(snap.drops.unmatched_pts, 0);
    }

    #[test]
    fn recovers_from_mid_session_encoder_pts_rebase() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let timing = HostTiming::new();

        // Normal initial frames at 1000 h rebase.
        timing.captured(100 * MS, at(100));
        timing.encoder_input(100 * MS, at(101));
        assert_eq!(
            timing
                .encoded(1000 * H, at(104))
                .map(|t| t.capture_to_encode),
            Some(Duration::from_millis(4))
        );

        // Mid-session flush: encoder rebases output PTS to 2000 h.
        timing.captured(116 * MS, at(116));
        timing.encoder_input(116 * MS, at(117));
        assert_eq!(timing.encoded(2000 * H, at(120)), None);

        timing.captured(133 * MS, at(133));
        timing.encoder_input(133 * MS, at(134));
        assert_eq!(
            timing
                .encoded(2000 * H + 17 * MS, at(138))
                .map(|t| t.capture_to_encode),
            Some(Duration::from_millis(5))
        );

        // Subsequent frames stay locked onto the new rebase immediately.
        timing.captured(150 * MS, at(150));
        timing.encoder_input(150 * MS, at(151));
        assert_eq!(
            timing
                .encoded(2000 * H + 34 * MS, at(156))
                .map(|t| t.capture_to_encode),
            Some(Duration::from_millis(6))
        );
    }

    #[test]
    fn wire_timings_uses_zero_sentinel_for_unmatched_and_nonzero_for_matched() {
        let t0 = Instant::now();
        let timing = HostTiming::new();

        // Unmatched frame produces unknown sentinel (0), never omitting timings.
        let unknown = timing.wire_timings(Some(5 * MS), t0);
        assert_eq!(unknown.encode_us, HostTimings::UNKNOWN_ENCODE_US);
        assert_eq!(unknown.encode_duration(), None);

        // Zero-duration match clamps to 1 us so it never collides with sentinel.
        timing.captured(0, t0);
        timing.encoder_input(0, t0);
        let matched = timing.wire_timings(Some(0), t0);
        assert_eq!(matched.encode_us, 1);
        assert_eq!(matched.encode_duration(), Some(Duration::from_micros(1)));
    }

    #[test]
    fn snapshot_summarizes_stages_drops_and_formats_host_log_line() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let timing = HostTiming::new();

        for i in 0..5u64 {
            let base = i * 16;
            timing.captured(base * MS, at(base));
            timing.encoder_input(base * MS, at(base + 1));
            let mut wire = timing.wire_timings(Some(base * MS), at(base + 5));
            wire.queue_us = 400;
            timing.finalize_queue_wait(Some(&mut wire), Duration::from_micros(600));
            assert_eq!(wire.queue_us, 1000);
            timing.record_quic_send(Duration::from_millis(2));
        }
        timing.record_queue_drop();
        timing.record_cancelled();

        let snap = timing.take_snapshot(Duration::from_secs(5)).unwrap();
        assert!((snap.encoded_fps - 1.0).abs() < 1e-6);
        assert_eq!(snap.drops.queue_full, 1);
        assert_eq!(snap.drops.cancelled, 1);
        let line = snap.describe();
        assert!(line.starts_with(HostTimingSnapshot::LOG_PREFIX));
        assert!(line.contains("convert p50 1.0/p95 1.0/max 1.0 ms"));
        assert!(line.contains("encode p50 4.0/p95 4.0/max 4.0 ms"));
        assert!(line.contains("queue p50 1.0/p95 1.0/max 1.0 ms"));
        assert!(line.contains("quic send p50 2.0/p95 2.0/max 2.0 ms"));
        assert!(line.contains("drops pre=0 queue=1 cancel=1 unmatched=0"));
    }

    #[test]
    fn history_queues_stay_bounded() {
        let t0 = Instant::now();
        let timing = HostTiming::new();
        for i in 0..10_000u64 {
            timing.captured(i * MS, t0);
        }
        let state = timing.state.lock().unwrap();
        assert!(state.captured.len() <= HISTORY);
    }
}
