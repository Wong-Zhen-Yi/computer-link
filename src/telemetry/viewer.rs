//! Viewer-side streaming telemetry: per-frame stage distributions, decode
//! matching, reorder and receiver skip counts, audio health, and QUIC path
//! deltas.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::performance::{
    AudioTelemetry, PathTelemetry, Sample, Stages, TelemetryDetails, ViewerDrops,
};
use crate::proto::HostTimings;
use crate::telemetry::StageDistribution;

/// Pending decoded frames kept for PTS matching (~1 second at 60 fps).
const DECODE_HISTORY: usize = 64;

/// Raw cumulative QUIC path counters read from `quinn::Connection::stats().path`.
#[derive(Debug, Default, Clone, Copy)]
pub struct QuicPathRaw {
    pub rtt: Duration,
    pub min_rtt: Duration,
    pub cwnd: u64,
    pub lost_packets: u64,
    pub sent_packets: u64,
    pub congestion_events: u64,
}

/// Reorder outcomes reported by `framelink::Frames` for one yielded frame.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReorderOutcome {
    pub wait: Duration,
    pub cancelled_skips: u64,
    pub timeout_skips: u64,
    pub keyframe_jumps: u64,
}

/// Output of one viewer reporting window.
#[derive(Debug, Clone)]
pub struct ViewerSnapshot {
    pub sample: Sample,
    /// False during a zero-frame stall window so `performance.jsonl` avoids
    /// recording fake `0.0 ms` latency lines while the terminal still logs the
    /// stall.
    pub has_frames: bool,
}

#[derive(Default)]
struct State {
    frames: u64,
    bytes: u64,
    jitter: StageDistribution,
    encode: StageDistribution,
    host_queue: StageDistribution,
    transfer: StageDistribution,
    reorder: StageDistribution,
    decode: StageDistribution,
    pending_decode: VecDeque<(u64, Instant)>,
    drops: ViewerDrops,
    audio: AudioTelemetry,
    max_decoder_backlog: u32,
    prev_path: Option<QuicPathRaw>,
}

impl State {
    fn decoding_started(&mut self, pts_ns: u64, at: Instant) {
        if self.pending_decode.len() == DECODE_HISTORY {
            self.pending_decode.pop_front();
        }
        self.pending_decode.push_back((pts_ns, at));
    }

    fn decoded(&mut self, pts_ns: u64, at: Instant) -> Option<Duration> {
        let i = self.pending_decode.iter().position(|&(p, _)| p == pts_ns)?;
        // Earlier frames pushed into the decode pipeline that never reached the
        // video sink were dropped by the leaky queue.
        if i > 0 {
            self.drops.decode_drops = self.drops.decode_drops.saturating_add(i as u64);
        }
        let (_, started) = self.pending_decode[i];
        self.pending_decode.drain(..=i);
        let took = at.saturating_duration_since(started);
        self.decode.record(took);
        Some(took)
    }

    fn take_snapshot(&mut self, elapsed: Duration, path: QuicPathRaw) -> ViewerSnapshot {
        let frames = std::mem::take(&mut self.frames);
        let bytes = std::mem::take(&mut self.bytes);
        let jitter = self.jitter.take();
        let encode = self.encode.take();
        let host_queue = self.host_queue.take();
        let transfer = self.transfer.take();
        let reorder = self.reorder.take();
        let decode = self.decode.take();
        let drops = std::mem::take(&mut self.drops);
        let audio = std::mem::take(&mut self.audio);
        let _max_backlog = std::mem::take(&mut self.max_decoder_backlog);

        let (lost_delta, sent_delta, congestion_delta) = match self.prev_path {
            Some(prev) => (
                path.lost_packets.saturating_sub(prev.lost_packets),
                path.sent_packets.saturating_sub(prev.sent_packets),
                path.congestion_events
                    .saturating_sub(prev.congestion_events),
            ),
            None => (path.lost_packets, path.sent_packets, path.congestion_events),
        };
        self.prev_path = Some(path);

        let secs = elapsed.as_secs_f64().max(1e-6);
        let has_frames = frames > 0;
        let path_telemetry = PathTelemetry {
            min_rtt_ms: (!path.min_rtt.is_zero()).then_some(path.min_rtt.as_secs_f64() * 1000.0),
            cwnd_kb: (path.cwnd > 0).then_some(path.cwnd as f64 / 1024.0),
            lost_packets: lost_delta,
            sent_packets: sent_delta,
            congestion_events: congestion_delta,
        };

        let sample = Sample {
            received_fps: frames as f64 / secs,
            video_mbit_per_sec: bytes as f64 * 8.0 / secs / 1e6,
            rtt_ms: path.rtt.as_secs_f64() * 1000.0,
            frame_jitter_avg_ms: jitter.map_or(0.0, |s| s.avg_ms),
            frame_jitter_max_ms: jitter.map_or(0.0, |s| s.max_ms),
            stages: Stages {
                encode_ms: encode.map(|s| s.avg_ms),
                host_queue_ms: host_queue.map(|s| s.avg_ms),
                transfer_avg_ms: transfer.map(|s| s.avg_ms),
                transfer_max_ms: transfer.map(|s| s.max_ms),
                decode_avg_ms: decode.map(|s| s.avg_ms),
                decode_max_ms: decode.map(|s| s.max_ms),
            },
            details: Some(Box::new(TelemetryDetails {
                stalled: !has_frames,
                frame_jitter_p95_ms: jitter.map(|s| s.p95_ms),
                encode_p95_ms: encode.map(|s| s.p95_ms),
                encode_max_ms: encode.map(|s| s.max_ms),
                host_queue_p95_ms: host_queue.map(|s| s.p95_ms),
                host_queue_max_ms: host_queue.map(|s| s.max_ms),
                transfer_p95_ms: transfer.map(|s| s.p95_ms),
                reorder_avg_ms: reorder.map(|s| s.avg_ms),
                reorder_p95_ms: reorder.map(|s| s.p95_ms),
                reorder_max_ms: reorder.map(|s| s.max_ms),
                decode_p95_ms: decode.map(|s| s.p95_ms),
                drops,
                audio,
                path: path_telemetry,
                context: Default::default(),
            })),
        };
        ViewerSnapshot { sample, has_frames }
    }
}

/// Deep viewer-side streaming telemetry module shared across `framelink::Frames`,
/// `receive_video`, `receive_audio`, the video sink pad probe, and `report()`.
#[derive(Default)]
pub struct ViewerTelemetry {
    state: Mutex<State>,
}

impl ViewerTelemetry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Records reorder wait and skip events observed in `framelink::Frames`.
    pub fn record_reorder(&self, outcome: ReorderOutcome) {
        let mut s = self.state.lock().unwrap();
        s.reorder.record(outcome.wait);
        s.drops.cancelled = s.drops.cancelled.saturating_add(outcome.cancelled_skips);
        s.drops.reorder_timeouts = s
            .drops
            .reorder_timeouts
            .saturating_add(outcome.timeout_skips);
        s.drops.keyframe_jumps = s
            .drops
            .keyframe_jumps
            .saturating_add(outcome.keyframe_jumps);
    }

    /// Records a frame skipped by `pacer::Receiver` before decoding.
    pub fn record_receiver_skip(&self, backlog_overflow: bool) {
        let mut s = self.state.lock().unwrap();
        if backlog_overflow {
            s.drops.backlog_skips = s.drops.backlog_skips.saturating_add(1);
        } else {
            s.drops.receiver_skips = s.drops.receiver_skips.saturating_add(1);
        }
    }

    /// Records a video frame handed to the decoder pipeline.
    pub fn record_video_frame(
        &self,
        bytes: usize,
        jitter_ns: u64,
        host: Option<HostTimings>,
        transfer: Duration,
        backlog: usize,
    ) {
        let mut s = self.state.lock().unwrap();
        s.frames = s.frames.saturating_add(1);
        s.bytes = s.bytes.saturating_add(bytes as u64);
        s.jitter.record(Duration::from_nanos(jitter_ns));
        if let Some(t) = host {
            if let Some(encode) = t.encode_duration() {
                s.encode.record(encode);
            }
            s.host_queue.record(t.queue_duration());
        }
        s.transfer.record(transfer);
        let backlog = u32::try_from(backlog).unwrap_or(u32::MAX);
        s.max_decoder_backlog = s.max_decoder_backlog.max(backlog);
    }

    /// Records a frame entering the viewer's decode pipeline (`appsrc`).
    pub fn decoding_started(&self, pts_ns: u64, at: Instant) {
        self.state.lock().unwrap().decoding_started(pts_ns, at);
    }

    /// Records a decoded frame arriving at the video sink pad.
    pub fn decoded(&self, pts_ns: u64, at: Instant) -> Option<Duration> {
        self.state.lock().unwrap().decoded(pts_ns, at)
    }

    /// Records Opus packets synthesized via packet-loss concealment.
    pub fn record_audio_plc(&self, missing_frames: u64) {
        let mut s = self.state.lock().unwrap();
        s.audio.plc_frames = s.audio.plc_frames.saturating_add(missing_frames);
    }

    /// Records stale audio datagrams discarded to keep playback live.
    pub fn record_audio_burst_trim(&self, dropped_packets: u64) {
        let mut s = self.state.lock().unwrap();
        s.audio.burst_trims = s.audio.burst_trims.saturating_add(dropped_packets);
    }

    /// Drains the current window into a `ViewerSnapshot`.
    pub fn take_snapshot(&self, elapsed: Duration, path: QuicPathRaw) -> ViewerSnapshot {
        self.state.lock().unwrap().take_snapshot(elapsed, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_stage_percentiles_drops_audio_and_quic_deltas() {
        let t0 = Instant::now();
        let telemetry = ViewerTelemetry::new();

        for i in 0..10u64 {
            let pts = i * 16_000_000;
            telemetry.record_reorder(ReorderOutcome {
                wait: Duration::from_millis(if i == 9 { 18 } else { 0 }),
                cancelled_skips: u64::from(i == 2),
                timeout_skips: u64::from(i == 5),
                keyframe_jumps: u64::from(i == 7),
            });
            let host = if i == 0 {
                // Unknown PTS sentinel must be skipped from encode stats.
                Some(HostTimings {
                    encode_us: HostTimings::UNKNOWN_ENCODE_US,
                    queue_us: 500,
                })
            } else {
                Some(HostTimings {
                    encode_us: (3_000 + i as u32 * 100),
                    queue_us: 500,
                })
            };
            telemetry.record_video_frame(
                10_000,
                (i + 1) * 1_000_000,
                host,
                Duration::from_millis(2 + i % 3),
                1,
            );
            telemetry.decoding_started(pts, t0 + Duration::from_millis(i * 16));
            // Drop frame 4 inside the decode leaky queue (never reaches sink).
            if i != 4 {
                telemetry.decoded(pts, t0 + Duration::from_millis(i * 16 + 3));
            }
        }
        telemetry.record_receiver_skip(false);
        telemetry.record_receiver_skip(true);
        telemetry.record_audio_plc(3);
        telemetry.record_audio_burst_trim(2);

        let snap1 = telemetry.take_snapshot(
            Duration::from_secs(5),
            QuicPathRaw {
                rtt: Duration::from_millis(12),
                min_rtt: Duration::from_millis(8),
                cwnd: 65_536,
                lost_packets: 4,
                sent_packets: 200,
                congestion_events: 1,
            },
        );
        assert!(snap1.has_frames);
        let d1 = snap1.sample.details.as_deref().unwrap();
        assert!(!d1.stalled);
        assert_eq!(snap1.sample.stages.host_queue_ms, Some(0.5));
        assert!(snap1.sample.stages.encode_ms.unwrap() > 3.0);
        assert_eq!(d1.reorder_max_ms, Some(18.0));
        assert_eq!(d1.drops.cancelled, 1);
        assert_eq!(d1.drops.reorder_timeouts, 1);
        assert_eq!(d1.drops.keyframe_jumps, 1);
        assert_eq!(d1.drops.receiver_skips, 1);
        assert_eq!(d1.drops.backlog_skips, 1);
        assert_eq!(d1.drops.decode_drops, 1);
        assert_eq!(d1.audio.plc_frames, 3);
        assert_eq!(d1.audio.burst_trims, 2);
        assert_eq!(d1.path.lost_packets, 4);
        assert_eq!(d1.path.sent_packets, 200);
        assert_eq!(d1.path.congestion_events, 1);
        assert_eq!(d1.path.min_rtt_ms, Some(8.0));
        assert_eq!(d1.path.cwnd_kb, Some(64.0));

        // Second window with zero frames reports stalled and delta QUIC counters.
        let snap2 = telemetry.take_snapshot(
            Duration::from_secs(5),
            QuicPathRaw {
                rtt: Duration::from_millis(14),
                min_rtt: Duration::from_millis(8),
                cwnd: 65_536,
                lost_packets: 6,
                sent_packets: 250,
                congestion_events: 2,
            },
        );
        assert!(!snap2.has_frames);
        let d2 = snap2.sample.details.as_deref().unwrap();
        assert!(d2.stalled);
        assert_eq!(d2.path.lost_packets, 2);
        assert_eq!(d2.path.sent_packets, 50);
        assert_eq!(d2.path.congestion_events, 1);
        assert!(snap2.sample.describe().contains("stalled"));
    }

    #[test]
    fn decode_pending_history_stays_bounded() {
        let t0 = Instant::now();
        let telemetry = ViewerTelemetry::new();
        for i in 0..10_000u64 {
            telemetry.decoding_started(i, t0);
        }
        assert!(telemetry.state.lock().unwrap().pending_decode.len() <= DECODE_HISTORY);
    }
}
