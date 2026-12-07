//! Shared streaming latency telemetry primitives and host/viewer stage modules.

pub mod host;
pub mod viewer;

use std::time::Duration;

/// Maximum samples retained per reporting window for percentile calculation.
/// At 60 fps a 5-second window holds ~300 frames, so 4096 keeps memory tiny
/// even under synthetic or bursty frame rates.
const MAX_SAMPLES: usize = 4096;

/// Summary statistics for one latency stage over a reporting window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LatencySummary {
    pub count: u32,
    pub avg_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

/// Bounded per-window latency sample collector that computes average, tail
/// percentiles (`p50`, `p95`, `p99`), and exact maximum.
#[derive(Debug, Default)]
pub struct StageDistribution {
    samples_us: Vec<u32>,
    sum_us: u64,
    max_us: u32,
    count: u32,
}

impl StageDistribution {
    pub fn record(&mut self, duration: Duration) {
        let us = micros(duration);
        self.sum_us = self.sum_us.saturating_add(u64::from(us));
        self.max_us = self.max_us.max(us);
        self.count = self.count.saturating_add(1);
        if self.samples_us.len() < MAX_SAMPLES {
            self.samples_us.push(us);
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Returns the window summary and resets the collector for the next window.
    pub fn take(&mut self) -> Option<LatencySummary> {
        let mut s = std::mem::take(self);
        if s.count == 0 {
            return None;
        }
        s.samples_us.sort_unstable();
        let pct = |p: f64| -> f64 {
            let idx = ((s.samples_us.len() - 1) as f64 * p).round() as usize;
            f64::from(s.samples_us[idx]) / 1000.0
        };
        Some(LatencySummary {
            count: s.count,
            avg_ms: s.sum_us as f64 / f64::from(s.count) / 1000.0,
            p50_ms: pct(0.50),
            p95_ms: pct(0.95),
            p99_ms: pct(0.99),
            max_ms: f64::from(s.max_us) / 1000.0,
        })
    }
}

/// Converts a duration to saturated `u32` microseconds.
pub fn micros(d: Duration) -> u32 {
    u32::try_from(d.as_micros()).unwrap_or(u32::MAX)
}

/// Converts a measured duration to non-zero `u32` microseconds (`1..=u32::MAX`)
/// so it never collides with `HostTimings::UNKNOWN_ENCODE_US` (`0`).
pub fn nonzero_micros(d: Duration) -> u32 {
    micros(d).max(1)
}

/// Sliding minimum over the last 10 to 20 seconds, so relative latency and
/// A/V playout offsets track slow clock drift between host and viewer without
/// climbing indefinitely.
#[derive(Debug, Default, Clone, Copy)]
pub struct SlidingMin {
    started_ns: Option<u64>,
    current: Option<i64>,
    previous: Option<i64>,
}

impl SlidingMin {
    const SPAN_NS: u64 = 10 * 1_000_000_000;

    pub fn add(&mut self, now_ns: u64, value: i64) -> i64 {
        let started = *self.started_ns.get_or_insert(now_ns);
        if now_ns.saturating_sub(started) >= Self::SPAN_NS {
            self.started_ns = Some(now_ns);
            self.previous = self.current.take();
        }
        let current = self.current.map_or(value, |c| c.min(value));
        self.current = Some(current);
        self.previous.map_or(current, |p| p.min(current))
    }

    pub fn add_duration(&mut self, now: Duration, value: i64) -> i64 {
        self.add(now.as_nanos().min(u64::MAX as u128) as u64, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_distribution_computes_avg_percentiles_and_max() {
        let mut dist = StageDistribution::default();
        assert!(dist.is_empty());
        assert_eq!(dist.take(), None);

        for ms in 1..=100 {
            dist.record(Duration::from_millis(ms));
        }
        let summary = dist.take().expect("summary present");
        assert_eq!(summary.count, 100);
        assert!((summary.avg_ms - 50.5).abs() < 1e-6);
        assert!((summary.p50_ms - 51.0).abs() < 1.1);
        assert!((summary.p95_ms - 95.0).abs() < 1.1);
        assert!((summary.p99_ms - 99.0).abs() < 1.1);
        assert!((summary.max_ms - 100.0).abs() < 1e-6);
        assert!(dist.is_empty());
    }

    #[test]
    fn stage_distribution_stays_bounded_above_sample_cap() {
        let mut dist = StageDistribution::default();
        for i in 0..(MAX_SAMPLES as u64 + 500) {
            dist.record(Duration::from_micros(i));
        }
        assert_eq!(dist.samples_us.len(), MAX_SAMPLES);
        let summary = dist.take().unwrap();
        assert_eq!(summary.count, MAX_SAMPLES as u32 + 500);
        assert!((summary.max_ms - (MAX_SAMPLES + 499) as f64 / 1000.0).abs() < 1e-6);
    }

    #[test]
    fn nonzero_micros_never_returns_sentinel_zero() {
        assert_eq!(nonzero_micros(Duration::ZERO), 1);
        assert_eq!(nonzero_micros(Duration::from_nanos(100)), 1);
        assert_eq!(nonzero_micros(Duration::from_micros(42)), 42);
    }

    #[test]
    fn sliding_min_tracks_clock_drift_without_unbounded_growth() {
        let sec = 1_000_000_000u64;
        let mut w = SlidingMin::default();
        assert_eq!(w.add(0, 100), 100);
        assert_eq!(w.add(5 * sec, 120), 100);
        assert_eq!(w.add(11 * sec, 150), 100);
        assert_eq!(w.add(21 * sec, 160), 150);
    }
}
