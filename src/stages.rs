//! Per-frame stage times for the stats readout.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::performance::Stages;
use crate::proto::HostTimings;

/// Capture times kept for matching: a second at 60 fps, far more than the
/// frames between capture and encoder output.
const HISTORY: usize = 64;

/// Frames on their way through one stage, matched by PTS when they come out.
/// Frames dropped inside the stage never come out; they are forgotten once a
/// later frame does.
#[derive(Default)]
pub struct Pending {
    entries: VecDeque<(u64, Instant)>,
}

impl Pending {
    pub fn start(&mut self, pts: u64, at: Instant) {
        if self.entries.len() == HISTORY {
            self.entries.pop_front();
        }
        self.entries.push_back((pts, at));
    }

    /// How long the frame with `pts` took, or `None` if it never started.
    pub fn finish(&mut self, pts: u64, at: Instant) -> Option<Duration> {
        let i = self.entries.iter().position(|&(p, _)| p == pts)?;
        let (_, started) = self.entries[i];
        self.entries.drain(..=i);
        Some(at.saturating_duration_since(started))
    }
}

/// Times each frame from screen capture to encoder output on the host.
///
/// Frames are matched by PTS. Some encoders (nvh264enc) rebase their output
/// timestamps, so the offset between the first PTS the encoder takes in and
/// the first it puts out is applied to everything after it. Frames dropped
/// before the encoder simply never match.
#[derive(Default)]
pub struct HostClock {
    captured: Pending,
    first_input: Option<u64>,
    /// Output PTS minus input PTS, learned from the first encoded frame.
    rebase: Option<i128>,
}

impl HostClock {
    /// The capture element produced a frame with `pts` at `at`.
    pub fn captured(&mut self, pts: u64, at: Instant) {
        self.captured.start(pts, at);
    }

    /// The encoder took in a frame with `pts`.
    pub fn encoder_input(&mut self, pts: u64) {
        self.first_input.get_or_insert(pts);
    }

    /// The encoder put out a frame with `pts` at `at`. Returns how long ago
    /// it was captured, or `None` when it can't be matched.
    pub fn encoded(&mut self, pts: u64, at: Instant) -> Option<Duration> {
        let first_input = self.first_input?;
        let rebase = *self.rebase.get_or_insert(pts as i128 - first_input as i128);
        let source = u64::try_from(pts as i128 - rebase).ok()?;
        self.captured.finish(source, at)
    }
}

/// The viewer's running totals for each stage, turned into averages and
/// maximums for every performance sample.
#[derive(Default)]
pub struct StageStats {
    encode: Total,
    queue: Total,
    transfer: Total,
    decode: Total,
}

#[derive(Default)]
struct Total {
    sum: Duration,
    max: Duration,
    count: u32,
}

impl Total {
    fn add(&mut self, d: Duration) {
        self.sum += d;
        self.max = self.max.max(d);
        self.count += 1;
    }

    fn avg_ms(&self) -> Option<f64> {
        (self.count > 0).then(|| self.sum.as_secs_f64() * 1000.0 / f64::from(self.count))
    }

    fn max_ms(&self) -> Option<f64> {
        (self.count > 0).then_some(self.max.as_secs_f64() * 1000.0)
    }
}

impl StageStats {
    /// A frame arrived, with the host's timings when it sends them.
    pub fn received(&mut self, host: Option<HostTimings>, transfer: Duration) {
        if let Some(t) = host {
            self.encode.add(Duration::from_micros(t.encode_us.into()));
            self.queue.add(Duration::from_micros(t.queue_us.into()));
        }
        self.transfer.add(transfer);
    }

    pub fn decoded(&mut self, took: Duration) {
        self.decode.add(took);
    }

    /// The sample since the last call, starting a new one.
    pub fn take(&mut self) -> Stages {
        let s = std::mem::take(self);
        Stages {
            encode_ms: s.encode.avg_ms(),
            host_queue_ms: s.queue.avg_ms(),
            transfer_avg_ms: s.transfer.avg_ms(),
            transfer_max_ms: s.transfer.max_ms(),
            decode_avg_ms: s.decode.avg_ms(),
            decode_max_ms: s.decode.max_ms(),
        }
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
    fn encode_time_follows_nvenc_rebased_timestamps() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut clock = HostClock::default();
        clock.captured(40_210_724, at(40));
        clock.captured(50_000_000, at(50));
        clock.captured(66_666_666, at(67));
        clock.encoder_input(40_210_724);
        assert_eq!(
            clock.encoded(1000 * H, at(44)),
            Some(Duration::from_millis(4))
        );
        assert_eq!(
            clock.encoded(1000 * H + 9_789_276, at(55)),
            Some(Duration::from_millis(5))
        );
        assert_eq!(
            clock.encoded(1000 * H + 26_455_942, at(73)),
            Some(Duration::from_millis(6))
        );
    }

    #[test]
    fn frames_dropped_before_the_encoder_do_not_shift_later_ones() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut clock = HostClock::default();
        // A software encoder keeps capture timestamps.
        clock.encoder_input(0);
        for i in 0..4 {
            clock.captured(i * 16 * MS, at(i * 16));
        }
        // The leaky queue dropped the frame captured at 16 ms.
        assert_eq!(clock.encoded(0, at(3)), Some(Duration::from_millis(3)));
        assert_eq!(
            clock.encoded(32 * MS, at(37)),
            Some(Duration::from_millis(5))
        );
        assert_eq!(
            clock.encoded(48 * MS, at(52)),
            Some(Duration::from_millis(4))
        );
    }

    #[test]
    fn an_unknown_frame_has_no_encode_time() {
        let t0 = Instant::now();
        let mut clock = HostClock::default();
        clock.encoder_input(0);
        clock.captured(0, t0);
        clock.captured(16 * MS, t0);
        assert!(clock.encoded(0, t0).is_some());
        assert_eq!(clock.encoded(5 * MS, t0), None);
        // Nothing seen by the encoder yet: no way to line timestamps up.
        let mut fresh = HostClock::default();
        fresh.captured(0, t0);
        assert_eq!(fresh.encoded(0, t0), None);
    }

    #[test]
    fn capture_history_stays_bounded() {
        let t0 = Instant::now();
        let mut clock = HostClock::default();
        for i in 0..10_000 {
            clock.captured(i * MS, t0);
        }
        assert!(clock.captured.entries.len() <= HISTORY);
    }
}
