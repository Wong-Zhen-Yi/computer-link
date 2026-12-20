//! Latency and bandwidth-utilization policy for desktop video: which encoded
//! frames go out, which frames already on the wire are cancelled, when to ask
//! for a keyframe and what bitrate to encode at. The host runs a `Pacer`, the
//! viewer a `Receiver`, and the viewer's `Feedback` closes the loop. Both are
//! pure: callers pass the time and path telemetry in and carry out what comes
//! back, which lets the tests drive them over a simulated link.

use std::collections::VecDeque;
use std::time::Duration;

#[cfg(test)]
use crate::profile::PathHint;
use crate::profile::{EncoderPolicy, PacerPolicy, Profile};
use crate::telemetry::SlidingMin;

/// Cap on the extra retransmission allowance added to `max_age + rtt` when
/// deciding whether an in-flight frame is stale, and to the in-flight keyframe
/// suppression window.
const MAX_RETRANSMIT_ALLOWANCE: Duration = Duration::from_millis(120);
/// How often the viewer reports.
const FEEDBACK_EVERY: Duration = Duration::from_millis(50);
/// Default decode-queue limit before skipping to a keyframe when not specified
/// more tightly by a profile.
#[cfg(test)]
pub const DECODE_BACKLOG: usize = 12;
/// Sliding window over which send and delivery rates are measured.
const RATE_WINDOW: Duration = Duration::from_millis(500);
/// Minimum active span required before trusting a measured send rate.
const MIN_SEND_SPAN: Duration = Duration::from_millis(80);
/// Minimum number of frame samples required before trusting a measured send rate.
const MIN_SEND_SAMPLES: usize = 4;
/// Minimum active span required before trusting a measured delivery rate.
const MIN_RATE_SPAN: Duration = Duration::from_millis(200);
/// Minimum number of frame samples required before trusting a measured delivery rate.
const MIN_RATE_SAMPLES: usize = 6;
/// If encoded bytes are below this fraction of the target bitrate, the encoder
/// is app-limited (e.g. a mostly static desktop) rather than link-limited.
const APP_LIMITED_RATIO: f64 = 0.65;
/// How long a learned bottleneck ceiling stays sticky before probing freely
/// again in case competing traffic cleared.
const BOTTLENECK_TTL: Duration = Duration::from_secs(20);
/// Sliding window over which packet-loss rate is measured from QUIC path stats.
const LOSS_WINDOW: Duration = Duration::from_secs(1);
/// Minimum sent packets in `LOSS_WINDOW` before trusting the measured loss rate.
const MIN_LOSS_PACKETS: u64 = 40;
/// Sustained packet-loss ratio above which the pacer steps down bitrate even if
/// AP/router drops keep queueing delay low (common on congested Wi-Fi).
const HIGH_LOSS_RATE: f64 = 0.05;
/// Maximum jitter cushion added to `high_delay` on noisy Wi-Fi links.
const MAX_JITTER_MARGIN_US: f64 = 8_000.0;
/// Delay-jitter EWMA threshold (2.5 ms) above which moderate single-interval
/// delay spikes are debounced across two reports even on low-RTT Wi-Fi.
const JITTER_DEBOUNCE_US: f64 = 2_500.0;

/// The limits a session's video is held to.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub policy: PacerPolicy,
    /// The bitrate the session starts at. Lower on Wi-Fi and on high-RTT
    /// links so startup doesn't flood a slow connection. The ceiling is
    /// `max_kbps`.
    pub initial_kbps: u32,
    /// The bitrate the session never exceeds.
    pub max_kbps: u32,
    /// The bitrate is never cut below this.
    pub min_kbps: u32,
}

impl Config {
    pub fn from_encoder(enc: EncoderPolicy) -> Self {
        Self {
            policy: enc.profile.pacer_policy(),
            initial_kbps: enc.initial_kbps,
            max_kbps: enc.max_kbps,
            min_kbps: enc.min_kbps,
        }
    }

    #[cfg(test)]
    pub fn new(profile: Profile, max_kbps: u32) -> Self {
        Self {
            policy: profile.pacer_policy(),
            initial_kbps: max_kbps,
            max_kbps,
            min_kbps: 1_000.min(max_kbps),
        }
    }

    #[cfg(test)]
    pub fn for_path(profile: Profile, path: PathHint) -> Self {
        Self::from_encoder(profile.encoder_policy(path))
    }

    /// Starts the session at `initial_kbps` (clamped to `[min_kbps, max_kbps]`)
    /// while still allowing the pacer to climb up to `max_kbps`.
    #[cfg(test)]
    pub fn with_initial_kbps(mut self, initial_kbps: u32) -> Self {
        self.initial_kbps = initial_kbps.clamp(self.min_kbps, self.max_kbps);
        self
    }
}

/// A frame the encoder put out. `seq` counts every frame the encoder produced,
/// so a gap means frames were lost before they reached the pacer.
#[derive(Debug, Clone, Copy)]
pub struct Encoded {
    pub seq: u64,
    pub keyframe: bool,
    /// Encoded payload size in bytes, used for goodput and app-limited tracking.
    pub bytes: usize,
}

/// Snapshot of transport path telemetry (e.g. from Quinn's `PathStats`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PathSample {
    pub rtt: Duration,
    pub min_rtt: Duration,
    /// Congestion window in bytes, or 0 when unavailable.
    pub cwnd: u64,
    /// Cumulative packets sent on this path.
    pub sent_packets: u64,
    /// Cumulative packets lost on this path.
    pub lost_packets: u64,
}

/// What the viewer reports back, every 50 ms.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Feedback {
    /// The least extra delay any frame met since the last report: how much
    /// video is queued somewhere between the encoder and the viewer.
    pub queue_delay: Duration,
    /// The viewer is skipping delta frames until a keyframe arrives.
    pub need_keyframe: bool,
}

/// What the caller must do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Send this frame (its `seq`) on its own stream.
    Send { id: u64 },
    /// Cancel this frame's stream: its bytes are no longer worth sending.
    Reset { id: u64 },
    /// Ask the encoder for a keyframe.
    RequestKeyframe,
    /// Encode at this many kbit/s from now on.
    SetBitrate(u32),
}

struct InFlight {
    id: u64,
    sent: Duration,
    bytes: usize,
}

/// Internal seam: tracks recent sent and delivered video rates plus BBR path
/// capacity hints so the pacer can separate link-limited from app-limited
/// traffic and converge quickly on available bandwidth.
#[derive(Default)]
struct BandwidthTracker {
    sent: VecDeque<(Duration, u64)>,
    acked: VecDeque<(Duration, u64)>,
    loss_window: VecDeque<(Duration, u64, u64)>,
    total_acked_bytes: u64,
    min_rtt: Duration,
    cwnd: u64,
    last_sent_packets: u64,
    last_lost_packets: u64,
    recent_loss_at: Option<Duration>,
}

impl BandwidthTracker {
    fn on_sent(&mut self, now: Duration, bytes: usize) {
        if bytes == 0 {
            return;
        }
        self.sent.push_back((now, bytes as u64));
        Self::prune(&mut self.sent, now);
    }

    fn on_delivered(&mut self, now: Duration, bytes: usize) {
        if bytes == 0 {
            return;
        }
        self.total_acked_bytes = self.total_acked_bytes.saturating_add(bytes as u64);
        self.acked.push_back((now, bytes as u64));
        Self::prune(&mut self.acked, now);
    }

    fn on_path(&mut self, now: Duration, sample: PathSample) {
        if !sample.min_rtt.is_zero() {
            self.min_rtt = if self.min_rtt.is_zero() {
                sample.min_rtt
            } else {
                self.min_rtt.min(sample.min_rtt)
            };
        }
        self.cwnd = sample.cwnd;
        let delta_sent = sample.sent_packets.saturating_sub(self.last_sent_packets);
        let delta_lost = sample.lost_packets.saturating_sub(self.last_lost_packets);
        if delta_lost > 0 {
            self.recent_loss_at = Some(now);
        }
        if delta_sent > 0 || delta_lost > 0 {
            self.loss_window.push_back((now, delta_sent, delta_lost));
            self.prune_loss(now);
        }
        self.last_sent_packets = sample.sent_packets;
        self.last_lost_packets = sample.lost_packets;
    }

    fn prune_loss(&mut self, now: Duration) {
        while self
            .loss_window
            .front()
            .is_some_and(|(at, _, _)| now.saturating_sub(*at) > LOSS_WINDOW)
        {
            self.loss_window.pop_front();
        }
    }

    /// Recent packet-loss ratio over `LOSS_WINDOW`, once enough packets have
    /// been sent to avoid reacting to single-packet blips.
    fn loss_rate(&mut self, now: Duration) -> Option<f64> {
        self.prune_loss(now);
        let (sent, lost) = self
            .loss_window
            .iter()
            .fold((0u64, 0u64), |(s, l), &(_, ds, dl)| (s + ds, l + dl));
        if sent < MIN_LOSS_PACKETS {
            return None;
        }
        Some(lost as f64 / sent as f64)
    }

    fn send_kbps(&mut self, now: Duration) -> Option<u32> {
        Self::prune(&mut self.sent, now);
        Self::rate_kbps(&self.sent, MIN_SEND_SAMPLES, MIN_SEND_SPAN)
    }

    fn delivered_kbps(&mut self, now: Duration) -> Option<u32> {
        Self::prune(&mut self.acked, now);
        Self::rate_kbps(&self.acked, MIN_RATE_SAMPLES, MIN_RATE_SPAN)
    }

    /// True when the encoder is emitting far fewer bytes than `target_kbps`
    /// (for example, a mostly static Work desktop), so zero queueing delay does
    /// not prove the link can absorb a higher bitrate.
    fn is_app_limited(&mut self, now: Duration, target_kbps: u32) -> bool {
        if self.sent.is_empty() {
            return false;
        }
        let Some(send_kbps) = self.send_kbps(now) else {
            // Wait until the short initial send window warms up before probing upward.
            return true;
        };
        (send_kbps as f64) < (target_kbps as f64) * APP_LIMITED_RATIO
    }

    /// Conservative transport capacity hint from BBR's `cwnd` and `min_rtt`,
    /// once enough bytes have been delivered to leave QUIC's initial window.
    fn bbr_capacity_kbps(&self, now: Duration, rtt: Duration, low_delay: Duration) -> Option<u32> {
        // Require a real RTT, a non-trivial cwnd, and no loss in the last 500 ms.
        if self.cwnd < 64 * 1024 || self.total_acked_bytes < 256 * 1024 {
            return None;
        }
        if self
            .recent_loss_at
            .is_some_and(|at| now.saturating_sub(at) < Duration::from_millis(500))
        {
            return None;
        }
        let min_rtt = if self.min_rtt.is_zero() {
            rtt
        } else {
            self.min_rtt
        };
        let min_rtt_us = min_rtt.as_micros() as u64;
        if min_rtt_us < 500 {
            return None;
        }
        // Only trust BBR headroom when standing queue is small.
        if rtt.saturating_sub(min_rtt) > low_delay {
            return None;
        }
        // BBR maintains cwnd near ~2 * BDP in steady state, so cwnd / (2 * min_rtt)
        // approximates bottleneck bytes/s: (cwnd * 8 / 2) bits / (min_rtt_us / 1e6 s) / 1000.
        let kbps = (u128::from(self.cwnd) * 4_000) / u128::from(min_rtt_us);
        u32::try_from(kbps).ok().or(Some(u32::MAX))
    }

    fn prune(samples: &mut VecDeque<(Duration, u64)>, now: Duration) {
        while samples
            .front()
            .is_some_and(|(at, _)| now.saturating_sub(*at) > RATE_WINDOW)
        {
            samples.pop_front();
        }
    }

    fn rate_kbps(
        samples: &VecDeque<(Duration, u64)>,
        min_samples: usize,
        min_span: Duration,
    ) -> Option<u32> {
        if samples.len() < min_samples {
            return None;
        }
        let first = samples.front()?.0;
        let last = samples.back()?.0;
        let raw_span = last.saturating_sub(first);
        if raw_span < min_span {
            return None;
        }
        // Add one average inter-sample interval so N frames spanning (N-1) intervals
        // don't overestimate throughput by N/(N-1).
        let span = raw_span + raw_span / (samples.len() as u32 - 1);
        let span_us = span.as_micros();
        if span_us == 0 {
            return None;
        }
        let total_bytes: u128 = samples.iter().map(|(_, b)| u128::from(*b)).sum();
        let kbps = (total_bytes * 8_000) / span_us;
        u32::try_from(kbps).ok().or(Some(u32::MAX))
    }
}

/// Per-window congestion and adaptation summary emitted by `Pacer`.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct PacerSnapshot {
    pub target_kbps: u32,
    pub delivered_kbps: Option<u32>,
    pub loss_pct: f64,
    pub bottleneck_hits: u8,
    pub stale_resets: u64,
    pub keyframe_requests: u64,
    pub bitrate_cuts: u64,
    pub bitrate_raises: u64,
}

#[derive(Default)]
struct PacerCounters {
    stale_resets: u64,
    keyframe_requests: u64,
    bitrate_cuts: u64,
    bitrate_raises: u64,
}

/// Decides, frame by frame, what reaches the viewer. Times are durations since
/// the session started on the host.
pub struct Pacer {
    config: Config,
    rtt: Duration,
    last_seq: Option<u64>,
    /// Delta frames are useless until a keyframe arrives.
    waiting_keyframe: bool,
    last_request: Option<Duration>,
    /// When the last keyframe went out. The viewer's reports from before it
    /// arrived still ask for one.
    last_keyframe: Option<Duration>,
    in_flight: VecDeque<InFlight>,
    kbps: u32,
    last_cut: Option<Duration>,
    last_raise: Duration,
    /// Consecutive feedback intervals above `high_delay`, used to ignore
    /// single-interval jitter spikes on high-RTT or wireless links.
    high_delay_streak: u8,
    /// Previous viewer `queue_delay` report, for measuring inter-report jitter.
    last_queue_delay: Option<Duration>,
    /// Smoothed inter-report delay variation in microseconds (RFC 3550 style).
    delay_jitter_us: f64,
    /// True while ramping from a conservative starting bitrate before the first
    /// congestion signal.
    in_startup: bool,
    /// Most recent measured bottleneck throughput and when congestion hit it.
    bottleneck: Option<(u32, Duration)>,
    /// How many consecutive cuts landed near the same learned bottleneck, used
    /// to calm upward probing and prevent periodic Wi-Fi/LAN sawtoothing.
    bottleneck_hits: u8,
    bw: BandwidthTracker,
    counters: PacerCounters,
}

impl Pacer {
    pub fn new(config: Config) -> Self {
        let initial = config.initial_kbps.clamp(config.min_kbps, config.max_kbps);
        Self {
            config,
            rtt: Duration::ZERO,
            last_seq: None,
            waiting_keyframe: false,
            last_request: None,
            last_keyframe: None,
            in_flight: VecDeque::new(),
            kbps: initial,
            last_cut: None,
            last_raise: Duration::ZERO,
            high_delay_streak: 0,
            last_queue_delay: None,
            delay_jitter_us: 0.0,
            in_startup: initial < config.max_kbps,
            bottleneck: None,
            bottleneck_hits: 0,
            bw: BandwidthTracker::default(),
            counters: PacerCounters::default(),
        }
    }

    /// The current target encoding bitrate in kbit/s.
    pub fn target_kbps(&self) -> u32 {
        self.kbps
    }

    /// Drains the window's pacer counters and reads current rate/loss state
    /// for the host's 5-second telemetry log.
    pub fn take_telemetry(&mut self, now: Duration) -> PacerSnapshot {
        let c = std::mem::take(&mut self.counters);
        PacerSnapshot {
            target_kbps: self.kbps,
            delivered_kbps: self.bw.delivered_kbps(now),
            loss_pct: self.bw.loss_rate(now).unwrap_or(0.0) * 100.0,
            bottleneck_hits: self.bottleneck_hits,
            stale_resets: c.stale_resets,
            keyframe_requests: c.keyframe_requests,
            bitrate_cuts: c.bitrate_cuts,
            bitrate_raises: c.bitrate_raises,
        }
    }

    /// RTT- and jitter-scaled queueing delay thresholds `(low, high)`. Clean
    /// wired LAN keeps the mode's tight thresholds; jittery Wi-Fi adds a small
    /// bounded cushion and high-RTT paths scale up (capped at `max_high_delay`).
    fn delay_thresholds(&self) -> (Duration, Duration) {
        let p = self.config.policy;
        let jitter_margin =
            Duration::from_micros((self.delay_jitter_us * 0.75).min(MAX_JITTER_MARGIN_US) as u64);
        let high = p
            .high_delay
            .saturating_add(jitter_margin)
            .max((self.rtt * 2) / 5)
            .min(p.max_high_delay);
        let low = p.low_delay.max(high / 2);
        (low, high)
    }

    /// Extra time beyond one RTT so a single lost packet can be retransmitted
    /// (and a keyframe can finish crossing a slow link) without aborting the
    /// whole pipeline.
    fn retransmit_allowance(&self) -> Duration {
        self.rtt.min(MAX_RETRANSMIT_ALLOWANCE)
    }

    /// The connection's current round-trip time.
    #[cfg(test)]
    pub fn round_trip(&mut self, rtt: Duration) {
        self.rtt = rtt;
    }

    /// Feeds transport path statistics (RTT, min RTT, BBR cwnd, loss counters).
    pub fn path_stats(&mut self, now: Duration, sample: PathSample) {
        self.rtt = sample.rtt;
        self.bw.on_path(now, sample);
    }

    /// Waits for a fresh keyframe before sending any delta frames, asking the
    /// encoder for one immediately without counting it as a recovery request.
    /// If the encoder misses the request, `tick` retries it after
    /// `keyframe_retry`.
    pub fn require_initial_keyframe(&mut self, now: Duration) -> Vec<Action> {
        self.waiting_keyframe = true;
        self.last_request = Some(now);
        vec![Action::RequestKeyframe]
    }

    /// The encoder put out `frame` at `now`.
    pub fn encoded(&mut self, now: Duration, frame: Encoded) -> Vec<Action> {
        let mut actions = self.tick(now);
        let gap = self.last_seq.is_some_and(|last| frame.seq != last + 1);
        let first = self.last_seq.is_none();
        self.last_seq = Some(frame.seq);
        if frame.keyframe {
            self.waiting_keyframe = false;
            self.last_keyframe = Some(now);
            // Nothing before a keyframe is needed to decode what follows.
            self.cancel_in_flight(&mut actions);
        } else if gap || first {
            self.need_keyframe(now, &mut actions);
        }
        if self.waiting_keyframe {
            return actions;
        }
        self.bw.on_sent(now, frame.bytes);
        self.in_flight.push_back(InFlight {
            id: frame.seq,
            sent: now,
            bytes: frame.bytes,
        });
        actions.push(Action::Send { id: frame.seq });
        actions
    }

    /// Every byte of frame `id` reached the viewer at `now`.
    pub fn delivered(&mut self, now: Duration, id: u64) {
        if let Some(pos) = self.in_flight.iter().position(|f| f.id == id) {
            let frame = self.in_flight.remove(pos).unwrap();
            self.bw.on_delivered(now, frame.bytes);
        }
    }

    /// The viewer reported.
    pub fn feedback(&mut self, now: Duration, feedback: Feedback) -> Vec<Action> {
        let mut actions = self.tick(now);
        let keyframe_window = self.rtt + self.retransmit_allowance() + FEEDBACK_EVERY;
        let keyframe_on_its_way = self
            .last_keyframe
            .is_some_and(|at| now.saturating_sub(at) < keyframe_window);
        if feedback.need_keyframe && !keyframe_on_its_way {
            self.need_keyframe(now, &mut actions);
        }
        if let Some(prev) = self.last_queue_delay {
            // Clamp individual jumps to 30 ms so one stall doesn't skew jitter.
            let diff_us = (feedback.queue_delay.abs_diff(prev).as_micros() as f64).min(30_000.0);
            self.delay_jitter_us += (diff_us - self.delay_jitter_us) / 8.0;
        }
        self.last_queue_delay = Some(feedback.queue_delay);

        let (low_delay, high_delay) = self.delay_thresholds();
        let app_limited = self.bw.is_app_limited(now, self.kbps);
        let sustained_loss = self
            .bw
            .loss_rate(now)
            .is_some_and(|rate| rate >= HIGH_LOSS_RATE)
            && !app_limited;
        if feedback.queue_delay > high_delay {
            self.high_delay_streak = self.high_delay_streak.saturating_add(1);
            let severe = feedback.queue_delay > high_delay.saturating_mul(2);
            let jittery = self.delay_jitter_us >= JITTER_DEBOUNCE_US
                || self.rtt > self.config.policy.jitter_debounce_rtt;
            let immediate = severe || sustained_loss || !jittery;
            if (immediate || self.high_delay_streak >= 2) && (!app_limited || severe) {
                self.high_delay_streak = 0;
                self.cut(
                    now,
                    self.config.policy.delay_cut_factor,
                    false,
                    &mut actions,
                );
            }
        } else if sustained_loss {
            self.high_delay_streak = 0;
            self.cut(
                now,
                self.config.policy.delay_cut_factor,
                false,
                &mut actions,
            );
        } else {
            self.high_delay_streak = 0;
            if feedback.queue_delay < low_delay && !feedback.need_keyframe {
                self.raise(now, low_delay, &mut actions);
            }
        }
        actions
    }

    /// Returns the earliest session-clock time at which `tick` could perform
    /// work (cancelling the oldest in-flight frame or retrying a keyframe
    /// request), or `None` when nothing is pending. Callers can sleep until
    /// this deadline instead of polling `tick` at a fixed high frequency.
    pub fn next_deadline(&self) -> Option<Duration> {
        let stale_at = self
            .in_flight
            .front()
            .map(|f| f.sent + self.config.policy.max_age + self.rtt + self.retransmit_allowance());
        let keyframe_at = self.waiting_keyframe.then(|| {
            self.last_request
                .map_or(Duration::ZERO, |at| at + self.config.policy.keyframe_retry)
        });
        match (stale_at, keyframe_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Called when `next_deadline` expires and before every event.
    pub fn tick(&mut self, now: Duration) -> Vec<Action> {
        let mut actions = Vec::new();
        let deadline = self.config.policy.max_age + self.rtt + self.retransmit_allowance();
        if self
            .in_flight
            .front()
            .is_some_and(|f| now.saturating_sub(f.sent) > deadline)
        {
            // The oldest frame is stale, and every later delta depends on it.
            let stale = self.in_flight.len() as u64;
            self.counters.stale_resets = self.counters.stale_resets.saturating_add(stale);
            self.cancel_in_flight(&mut actions);
            self.high_delay_streak = 0;
            self.cut(now, self.config.policy.stale_cut_factor, true, &mut actions);
            self.need_keyframe(now, &mut actions);
        } else if self.waiting_keyframe {
            self.request_keyframe(now, &mut actions);
        }
        actions
    }

    fn cancel_in_flight(&mut self, actions: &mut Vec<Action>) {
        actions.extend(self.in_flight.drain(..).map(|f| Action::Reset { id: f.id }));
    }

    /// Lowers the bitrate, at most once per round trip so a cut can take
    /// effect before the next. When goodput is known, anchors the cut toward
    /// the link's delivered rate scaled by the mode's `target_utilization`.
    fn cut(&mut self, now: Duration, factor: f64, hard: bool, actions: &mut Vec<Action>) {
        let settle = self.rtt + FEEDBACK_EVERY;
        if self
            .last_cut
            .is_some_and(|at| now.saturating_sub(at) < settle)
        {
            return;
        }
        self.last_cut = Some(now);
        self.in_startup = false;
        let mult = (self.kbps as f64 * factor) as u32;
        let kbps = if let Some(delivered) = self.bw.delivered_kbps(now)
            && !self.bw.is_app_limited(now, self.kbps)
        {
            let limit = delivered.max(self.config.min_kbps);
            let same_ceiling = self.bottleneck.is_some_and(|(prev, at)| {
                now.saturating_sub(at) < BOTTLENECK_TTL
                    && limit.abs_diff(prev) <= (prev / 5).max(1_000)
            });
            if same_ceiling {
                self.bottleneck_hits = self.bottleneck_hits.saturating_add(1).min(4);
            } else {
                self.bottleneck_hits = 1;
            }
            self.bottleneck = Some((limit, now));
            let anchored = (delivered as f64 * self.config.policy.target_utilization) as u32;
            let floor = (self.kbps as f64 * 0.45) as u32;
            if hard {
                mult.min(anchored.max(floor))
            } else {
                // On soft queueing delay, anchor near target_utilization of the
                // measured delivery rate while always backing off at least a notch.
                let soft_cap = (self.kbps as f64 * 0.94) as u32;
                anchored.max(floor).min(soft_cap)
            }
        } else {
            mult
        };
        self.set(kbps.max(self.config.min_kbps), actions);
    }

    /// Raises the bitrate while the path stays clear, probing faster when
    /// below estimated capacity and gently near a learned bottleneck.
    fn raise(&mut self, now: Duration, low_delay: Duration, actions: &mut Vec<Action>) {
        let p = self.config.policy;
        if self
            .last_cut
            .is_some_and(|at| now.saturating_sub(at) < p.hold_after_cut)
        {
            return;
        }
        // Don't inflate bitrate blindly when the desktop is mostly static and
        // already using far less than its current budget.
        if self.kbps >= self.config.initial_kbps && self.bw.is_app_limited(now, self.kbps) {
            return;
        }

        // Expire old bottleneck memory, or clear it early when BBR reports
        // clear transport headroom above the old ceiling.
        if let Some((limit, at)) = self.bottleneck {
            let expired = now.saturating_sub(at) >= BOTTLENECK_TTL;
            let bbr_clear = self
                .bw
                .bbr_capacity_kbps(now, self.rtt, low_delay)
                .is_some_and(|cap| cap as f64 >= limit as f64 * 1.25);
            if expired || bbr_clear {
                self.bottleneck = None;
                self.bottleneck_hits = 0;
            }
        }

        let near_bottleneck = self.bottleneck.is_some_and(|(limit, _)| {
            self.kbps as f64 >= limit as f64 * p.target_utilization * 0.92
        });
        // Calm probing progressively when congestion keeps landing on the same
        // ceiling, avoiding periodic sawtooth pulsing in both Game and Work modes.
        let spacing = if near_bottleneck {
            let mult = match self.bottleneck_hits {
                0 | 1 => 2,
                2 => 4,
                3 => 8,
                _ => 12,
            };
            p.raise_every.saturating_mul(mult)
        } else {
            p.raise_every
        };
        if now.saturating_sub(self.last_raise) < spacing {
            return;
        }
        self.last_raise = now;

        let bbr_headroom = self
            .bw
            .bbr_capacity_kbps(now, self.rtt, low_delay)
            .is_some_and(|cap| (cap as f64) * p.target_utilization > self.kbps as f64 * 1.2);
        let fraction = if self.in_startup || !near_bottleneck || bbr_headroom {
            p.fast_raise_fraction
        } else if self.bottleneck_hits >= 2 {
            p.cruise_raise_fraction * 0.5
        } else {
            p.cruise_raise_fraction
        };
        let max_step = (self.config.max_kbps / 10).max(500);
        let step = ((self.kbps as f64 * fraction) as u32).clamp(100, max_step);
        let kbps = (self.kbps + step).min(self.config.max_kbps);
        if kbps >= self.config.max_kbps {
            self.in_startup = false;
        }
        self.set(kbps, actions);
    }

    fn set(&mut self, kbps: u32, actions: &mut Vec<Action>) {
        if kbps == self.kbps {
            return;
        }
        // Avoid sending negligible runtime bitrate churn to hardware encoders
        // unless reaching the hard floor or ceiling.
        let at_bound = kbps == self.config.min_kbps || kbps == self.config.max_kbps;
        let min_delta = (self.kbps / 60).clamp(50, 250);
        if !at_bound && kbps.abs_diff(self.kbps) < min_delta {
            return;
        }
        let prev = self.kbps;
        self.kbps = kbps;
        if kbps < prev {
            self.counters.bitrate_cuts = self.counters.bitrate_cuts.saturating_add(1);
        } else {
            self.counters.bitrate_raises = self.counters.bitrate_raises.saturating_add(1);
        }
        actions.push(Action::SetBitrate(kbps));
    }

    fn need_keyframe(&mut self, now: Duration, actions: &mut Vec<Action>) {
        if !self.waiting_keyframe {
            self.waiting_keyframe = true;
            self.last_request = None;
        }
        self.request_keyframe(now, actions);
    }

    /// Asks for a keyframe unless a request is still fresh.
    fn request_keyframe(&mut self, now: Duration, actions: &mut Vec<Action>) {
        if self
            .last_request
            .is_some_and(|at| now.saturating_sub(at) < self.config.policy.keyframe_retry)
        {
            return;
        }
        self.last_request = Some(now);
        self.counters.keyframe_requests = self.counters.keyframe_requests.saturating_add(1);
        actions.push(Action::RequestKeyframe);
    }
}

/// Outcome of `Receiver::arrive` for a video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    Decode,
    /// Skipped because an earlier frame is missing or we are waiting for a keyframe.
    SkipGap,
    /// Skipped because the viewer's decoder backlog reached its limit.
    SkipBacklog,
}

/// The viewer's side: decides which frames go to the decoder and measures
/// queueing delay for `Feedback`. Times are the viewer's own.
pub struct Receiver {
    /// Frames waiting for the decoder before skipping to a keyframe. None
    /// with playout delay, where frames wait for their time on purpose.
    backlog_limit: Option<usize>,
    /// Neutral delay reported during a stall so the host doesn't mistake a
    /// missing-frame interval for a clear path.
    neutral_delay: Duration,
    last: Option<u64>,
    waiting_keyframe: bool,
    /// True while the decoder queue itself is at/above `backlog_limit`. While
    /// saturated, we skip even keyframes and withhold keyframe requests until
    /// the decoder drains, avoiding keyframe storms and unbounded `appsrc`
    /// growth during GPU stalls.
    stalled_backlog: bool,
    /// Set when `waiting_keyframe` just became true so the caller can send a
    /// feedback datagram immediately rather than waiting for the 50 ms tick.
    urgent_keyframe: bool,
    floor: SlidingMin,
    /// The least queueing delay since the last report.
    least: Option<Duration>,
    last_report: Option<Duration>,
}

impl Receiver {
    pub fn new(profile: Profile) -> Self {
        Self {
            backlog_limit: profile.playback_policy().decode_backlog_limit,
            neutral_delay: profile.pacer_policy().low_delay,
            last: None,
            waiting_keyframe: false,
            stalled_backlog: false,
            urgent_keyframe: false,
            floor: SlidingMin::default(),
            least: None,
            last_report: None,
        }
    }

    /// Frame `id`, encoded at `encoded` on the host's clock, arrived at `now`
    /// with `backlog` frames still waiting for the decoder. Returns whether to
    /// decode it or why it was skipped.
    pub fn arrive(
        &mut self,
        now: Duration,
        id: u64,
        keyframe: bool,
        encoded: Duration,
        backlog: usize,
    ) -> Arrival {
        let offset = now.as_nanos() as i64 - encoded.as_nanos() as i64;
        let floor = self.floor.add_duration(now, offset);
        let delay = Duration::from_nanos((offset - floor) as u64);
        self.least = Some(self.least.map_or(delay, |l| l.min(delay)));

        let follows = self.last.is_some_and(|last| id == last + 1);
        let behind = self.backlog_limit.is_some_and(|limit| backlog >= limit);
        if behind {
            // The decoder queue is already full: don't push even keyframes
            // into `appsrc` and don't ask for new keyframes until it drains.
            self.waiting_keyframe = true;
            self.stalled_backlog = true;
            self.urgent_keyframe = false;
            return Arrival::SkipBacklog;
        }
        let drained = std::mem::take(&mut self.stalled_backlog);
        if !keyframe && (self.waiting_keyframe || !follows) {
            // Undecodable: skip to a keyframe. If we just drained from a
            // decoder-backlog stall, request one immediately now that the
            // decoder can actually consume it.
            if !self.waiting_keyframe || drained {
                self.urgent_keyframe = true;
            }
            self.waiting_keyframe = true;
            return Arrival::SkipGap;
        }
        self.waiting_keyframe = false;
        self.urgent_keyframe = false;
        self.last = Some(id);
        Arrival::Decode
    }

    /// Convenience bool wrapper over [`Self::arrive`] used by tests.
    #[cfg(test)]
    pub fn arrived(
        &mut self,
        now: Duration,
        id: u64,
        keyframe: bool,
        encoded: Duration,
        backlog: usize,
    ) -> bool {
        self.arrive(now, id, keyframe, encoded, backlog) == Arrival::Decode
    }

    /// Returns an immediate keyframe-request report when `arrived` just
    /// entered `waiting_keyframe`, avoiding up to 50 ms wait for the periodic
    /// feedback timer.
    pub fn take_urgent_feedback(&mut self, now: Duration) -> Option<Feedback> {
        if !self.urgent_keyframe {
            return None;
        }
        self.urgent_keyframe = false;
        self.last_report = Some(now);
        Some(Feedback {
            queue_delay: self.least.take().unwrap_or(self.neutral_delay),
            need_keyframe: self.waiting_keyframe && !self.stalled_backlog,
        })
    }

    /// The report to send now, if one is due.
    pub fn feedback(&mut self, now: Duration) -> Option<Feedback> {
        let due = self
            .last_report
            .is_none_or(|at| now.saturating_sub(at) >= FEEDBACK_EVERY);
        if !due {
            return None;
        }
        let need_keyframe = self.waiting_keyframe && !self.stalled_backlog;
        let queue_delay = match self.least.take() {
            Some(delay) => delay,
            // No frame arrived since the last report (a stall). Never report
            // 0 ms, which would make the pacer raise the bitrate mid-stall.
            // If we need a keyframe, report the neutral deadband value.
            None if need_keyframe => self.neutral_delay,
            None => return None,
        };
        self.last_report = Some(now);
        Some(Feedback {
            queue_delay,
            need_keyframe,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn pacer() -> Pacer {
        Pacer::new(Config::new(crate::profile::Profile::Game, 30_000))
    }

    fn frame(seq: u64, keyframe: bool) -> Encoded {
        Encoded {
            seq,
            keyframe,
            bytes: 0,
        }
    }

    fn sent(actions: &[Action]) -> Vec<u64> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Send { id } => Some(*id),
                _ => None,
            })
            .collect()
    }

    fn reset(actions: &[Action]) -> Vec<u64> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Reset { id } => Some(*id),
                _ => None,
            })
            .collect()
    }

    /// A frame in the simulated network.
    struct Packet {
        id: u64,
        keyframe: bool,
        encoded: Duration,
        remaining: f64,
    }

    /// What reaches the viewer on a stream: the frame (keyframe flag and when
    /// it was encoded), or `None` when the host reset the stream.
    type Landing = Option<(bool, Duration)>;

    /// One session over a bottleneck link: an encoder at 60 fps, the pacer,
    /// a first-in first-out link of `capacity` bits per second and `one_way`
    /// delay, and the viewer's `Receiver`, stepped one millisecond at a time.
    /// The viewer reads frames in the order they were sent, as `framelink`
    /// does, so a frame that needs a retransmit holds back the ones after it.
    struct Sim {
        now: Duration,
        pacer: Pacer,
        receiver: Receiver,
        capacity: f64,
        one_way: Duration,
        kbps: u32,
        /// Multiplier on encoded frame bytes (< 1.0 simulates an idle desktop).
        activity: f64,
        /// When true, feeds synthetic BBR `PathSample` stats each tick.
        feed_bbr: bool,
        want_keyframe: bool,
        seq: u64,
        queue: VecDeque<Packet>,
        /// (arrives at, id, what arrives)
        in_air: Vec<(Duration, u64, Landing)>,
        /// Frames sent, in stream order, that the viewer hasn't read yet.
        streams: VecDeque<u64>,
        landed: std::collections::HashMap<u64, Landing>,
        /// Every frame whose id leaves this remainder loses a packet and
        /// arrives a retransmit later.
        lose_every: Option<u64>,
        /// Optional one-way delay jitter (in ms) added periodically as a
        /// deterministic bursty hotspot/relay pattern.
        jitter_ms: u64,
        acks: Vec<(Duration, u64)>,
        feedback: Vec<(Duration, Feedback)>,
        /// (shown at, glass-to-glass delay)
        shown: Vec<(Duration, Duration)>,
        keyframes: usize,
        /// The encoder's bitrate each millisecond.
        bitrate: Vec<u32>,
    }

    impl Sim {
        fn new(capacity_mbit: f64, one_way_ms: u64) -> Self {
            Self::with_profile(
                Profile::Game,
                capacity_mbit,
                one_way_ms,
                Config::new(Profile::Game, 30_000),
            )
        }

        fn with_config(capacity_mbit: f64, one_way_ms: u64, config: Config) -> Self {
            Self::with_profile(Profile::Game, capacity_mbit, one_way_ms, config)
        }

        fn with_profile(
            profile: Profile,
            capacity_mbit: f64,
            one_way_ms: u64,
            config: Config,
        ) -> Self {
            let mut pacer = Pacer::new(config);
            pacer.round_trip(MS * (2 * one_way_ms) as u32);
            Self {
                now: Duration::ZERO,
                pacer,
                receiver: Receiver::new(profile),
                capacity: capacity_mbit * 1e6,
                one_way: MS * one_way_ms as u32,
                kbps: config.initial_kbps,
                activity: 1.0,
                feed_bbr: false,
                want_keyframe: true,
                seq: 0,
                queue: VecDeque::new(),
                in_air: Vec::new(),
                streams: VecDeque::new(),
                landed: Default::default(),
                lose_every: None,
                jitter_ms: 0,
                acks: Vec::new(),
                feedback: Vec::new(),
                shown: Vec::new(),
                keyframes: 0,
                bitrate: Vec::new(),
            }
        }

        fn apply(&mut self, actions: Vec<Action>, frame: Option<(bool, usize)>) {
            for action in actions {
                match action {
                    Action::Send { id } => {
                        let (keyframe, bytes) = frame.expect("only new frames are sent");
                        self.streams.push_back(id);
                        self.queue.push_back(Packet {
                            id,
                            keyframe,
                            encoded: self.now,
                            remaining: bytes as f64,
                        });
                    }
                    Action::Reset { id } => {
                        self.queue.retain(|p| p.id != id);
                        self.in_air.push((self.now + self.one_way, id, None));
                    }
                    Action::RequestKeyframe => self.want_keyframe = true,
                    Action::SetBitrate(kbps) => self.kbps = kbps,
                }
            }
        }

        fn run(&mut self, for_ms: u64) {
            for _ in 0..for_ms {
                self.step();
            }
        }

        fn step(&mut self) {
            let ms = self.now.as_millis() as u64;
            if self.feed_bbr && ms.is_multiple_of(20) {
                let min_rtt = self.one_way * 2;
                let queued_bytes: f64 = self.queue.iter().map(|p| p.remaining).sum();
                let queue_ms = (queued_bytes * 8.0 / self.capacity * 1000.0) as u64;
                let rtt = min_rtt + MS * queue_ms as u32;
                let bdp_bytes = (self.capacity / 8.0) * min_rtt.as_secs_f64();
                self.pacer.path_stats(
                    self.now,
                    PathSample {
                        rtt,
                        min_rtt,
                        cwnd: (bdp_bytes * 2.0).max(65_536.0) as u64,
                        sent_packets: 0,
                        lost_packets: 0,
                    },
                );
            }
            // 60 fps: a frame on every 50 ms boundary and two more between.
            if ms * 60 / 1000 != (ms + 1) * 60 / 1000 || ms == 0 {
                let keyframe = std::mem::take(&mut self.want_keyframe);
                self.keyframes += keyframe as usize;
                // CBR frames average the bitrate; a keyframe fills the
                // two-frame VBV.
                let delta = ((self.kbps as f64 * self.activity) * 1000.0 / 8.0 / 60.0) as usize;
                let bytes = if keyframe {
                    delta.max(512) * 2
                } else {
                    delta.max(256)
                };
                let frame = Encoded {
                    seq: self.seq,
                    keyframe,
                    bytes,
                };
                self.seq += 1;
                let actions = self.pacer.encoded(self.now, frame);
                self.apply(actions, Some((keyframe, bytes)));
            }

            let mut budget = self.capacity / 8.0 / 1000.0;
            while budget > 0.0 {
                let Some(head) = self.queue.front_mut() else {
                    break;
                };
                let sent = head.remaining.min(budget);
                head.remaining -= sent;
                budget -= sent;
                if head.remaining <= 0.0 {
                    let p = self.queue.pop_front().unwrap();
                    let lost = self.lose_every.is_some_and(|n| p.id % n == n - 1);
                    // A lost packet is noticed about a round trip later and
                    // sent again.
                    let retransmit = if lost {
                        self.one_way * 3 + 5 * MS
                    } else {
                        Duration::ZERO
                    };
                    // Periodic 60 ms radio/relay scheduling spikes every ~700 ms.
                    let jitter = if self.jitter_ms > 0 && (self.now.as_millis() as u64 % 700) < 60 {
                        MS * self.jitter_ms as u32
                    } else {
                        Duration::ZERO
                    };
                    self.in_air.push((
                        self.now + self.one_way + retransmit + jitter,
                        p.id,
                        Some((p.keyframe, p.encoded)),
                    ));
                }
            }

            let now = self.now;
            let (arrived, rest): (Vec<_>, Vec<_>) = self.in_air.drain(..).partition(|a| a.0 <= now);
            self.in_air = rest;
            for (_, id, frame) in arrived {
                // A reset that follows a frame already read changes nothing.
                if self.streams.contains(&id) {
                    self.landed.entry(id).or_insert(frame);
                }
            }
            while let Some(frame) = self
                .streams
                .front()
                .and_then(|id| self.landed.remove(id).map(|f| (*id, f)))
            {
                self.streams.pop_front();
                let (id, Some((keyframe, encoded))) = frame else {
                    continue;
                };
                if self.receiver.arrived(now, id, keyframe, encoded, 0) {
                    self.shown.push((now, now - encoded));
                }
                self.acks.push((now + self.one_way, id));
            }
            if let Some(feedback) = self.receiver.feedback(now) {
                self.feedback.push((now + self.one_way, feedback));
            }

            let (due, rest): (Vec<_>, Vec<_>) = self.acks.drain(..).partition(|a| a.0 <= now);
            self.acks = rest;
            for (_, id) in due {
                self.pacer.delivered(now, id);
            }
            let (due, rest): (Vec<_>, Vec<_>) = self.feedback.drain(..).partition(|f| f.0 <= now);
            self.feedback = rest;
            for (_, feedback) in due {
                let actions = self.pacer.feedback(now, feedback);
                self.apply(actions, None);
            }
            let actions = self.pacer.tick(now);
            self.apply(actions, None);
            self.bitrate.push(self.kbps);
            self.now += MS;
        }

        /// The average bitrate since `from`, in kbit/s.
        fn bitrate_since(&self, from: Duration) -> u32 {
            let tail = &self.bitrate[from.as_millis() as usize..];
            (tail.iter().map(|&k| k as u64).sum::<u64>() / tail.len() as u64) as u32
        }

        /// Frames shown since `from`, and the 95th percentile of their delay.
        fn shown_since(&self, from: Duration) -> (usize, Duration) {
            let mut delays: Vec<_> = self
                .shown
                .iter()
                .filter(|s| s.0 >= from)
                .map(|s| s.1)
                .collect();
            delays.sort();
            let p95 = delays
                .get(delays.len() * 95 / 100)
                .copied()
                .unwrap_or(Duration::MAX);
            (delays.len(), p95)
        }
    }

    #[test]
    fn a_fast_link_shows_every_frame_at_full_bitrate() {
        let mut sim = Sim::new(200.0, 1);
        sim.run(3000);
        let (shown, p95) = sim.shown_since(Duration::ZERO);
        assert!(shown >= 178, "only {shown} of 180 frames shown");
        assert!(p95 < 10 * MS, "95th percentile delay {p95:?}");
        assert_eq!(sim.kbps, 30_000);
        assert_eq!(sim.keyframes, 1);
    }

    #[test]
    fn fast_lan_uses_high_bandwidth_for_game_and_work() {
        let lan = PathHint::new(true, 2 * MS);
        let mut game = Sim::with_profile(
            Profile::Game,
            250.0,
            1,
            Config::for_path(Profile::Game, lan),
        );
        game.feed_bbr = true;
        game.run(4_000);
        let (_, game_p95) = game.shown_since(Duration::from_secs(1));
        assert!(
            game.kbps >= 75_000,
            "game only reached {} kbit/s",
            game.kbps
        );
        assert!(game_p95 < 15 * MS, "game p95 delay {game_p95:?}");
        assert_eq!(game.keyframes, 1);

        let mut work = Sim::with_profile(
            Profile::Work,
            250.0,
            1,
            Config::for_path(Profile::Work, lan),
        );
        work.feed_bbr = true;
        work.run(4_000);
        let (_, work_p95) = work.shown_since(Duration::from_secs(1));
        assert!(
            work.kbps >= 95_000,
            "work only reached {} kbit/s",
            work.kbps
        );
        assert!(work_p95 < 15 * MS, "work p95 delay {work_p95:?}");
        assert_eq!(work.keyframes, 1);
    }

    #[test]
    fn work_mode_uses_more_bandwidth_while_game_mode_keeps_lower_delay() {
        let lan = PathHint::new(true, 4 * MS);
        let mut game =
            Sim::with_profile(Profile::Game, 40.0, 2, Config::for_path(Profile::Game, lan));
        game.run(12_000);
        let mut work =
            Sim::with_profile(Profile::Work, 40.0, 2, Config::for_path(Profile::Work, lan));
        work.run(12_000);

        let (game_shown, game_p95) = game.shown_since(Duration::from_secs(4));
        let (work_shown, work_p95) = work.shown_since(Duration::from_secs(4));
        let game_kbps = game.bitrate_since(Duration::from_secs(4));
        let work_kbps = work.bitrate_since(Duration::from_secs(4));

        assert!(game_shown >= 460, "game showed {game_shown} of 480 frames");
        assert!(work_shown >= 460, "work showed {work_shown} of 480 frames");
        assert!(
            work_kbps > game_kbps,
            "work ({work_kbps} kbit/s) should use more of the 40 Mbit/s link than game ({game_kbps} kbit/s)"
        );
        assert!(
            work_kbps >= 34_000,
            "work only averaged {work_kbps} kbit/s on a 40 Mbit/s link"
        );
        assert!(
            game_p95 <= work_p95 + 2 * MS && game_p95 < 30 * MS,
            "game p95 ({game_p95:?}) should stay tight vs work ({work_p95:?})"
        );
    }

    #[test]
    fn idle_work_screen_does_not_inflate_bitrate_above_link_capacity() {
        let wan = PathHint::new(false, 20 * MS);
        let config = Config::for_path(Profile::Work, wan);
        let start = config.initial_kbps;
        let mut sim = Sim::with_profile(Profile::Work, 20.0, 10, config);
        // Static desktop emitting ~10% of target bitrate.
        sim.activity = 0.10;
        sim.run(4_000);
        assert_eq!(
            sim.kbps, start,
            "idle screen should not blindly inflate bitrate from {start} to {}",
            sim.kbps
        );
    }

    #[test]
    fn a_link_slower_than_the_bitrate_keeps_delay_bounded() {
        let mut sim = Sim::new(10.0, 5);
        sim.run(12_000);
        let (shown, p95) = sim.shown_since(Duration::from_secs(6));
        assert!(p95 < 60 * MS, "95th percentile delay {p95:?}");
        assert!(shown >= 300, "only {shown} of 360 frames shown in 6 s");
        let kbps = sim.bitrate_since(Duration::from_secs(6));
        assert!((5_000..=10_000).contains(&kbps), "averaged {kbps} kbit/s");
    }

    #[test]
    fn bitrate_climbs_back_once_the_link_recovers() {
        let mut sim = Sim::new(10.0, 5);
        sim.feed_bbr = true;
        sim.run(6_000);
        sim.capacity = 100e6;
        sim.run(10_000);
        let kbps = sim.bitrate_since(Duration::from_secs(12));
        assert!(kbps >= 27_000, "averaged {kbps} kbit/s");
        let (_, p95) = sim.shown_since(Duration::from_secs(12));
        assert!(p95 < 20 * MS, "95th percentile delay {p95:?}");
    }

    #[test]
    fn occasional_packet_loss_neither_storms_keyframes_nor_cuts_the_bitrate() {
        let mut sim = Sim::new(100.0, 5);
        sim.lose_every = Some(50);
        sim.run(10_000);
        let (shown, p95) = sim.shown_since(Duration::from_secs(2));
        assert!(shown >= 470, "only {shown} of 480 frames shown in 8 s");
        // The retransmits really happened.
        let worst = sim.shown.iter().map(|s| s.1).max().unwrap();
        assert!(worst >= 20 * MS, "worst delay {worst:?}");
        assert!(p95 < 30 * MS, "95th percentile delay {p95:?}");
        assert_eq!(sim.keyframes, 1);
        assert!(sim.bitrate_since(Duration::from_secs(2)) >= 27_000);
    }

    #[test]
    fn a_keyframe_request_sent_before_the_keyframe_arrived_is_not_repeated() {
        let mut p = pacer();
        p.round_trip(20 * MS);
        p.encoded(Duration::ZERO, frame(0, true));
        p.delivered(10 * MS, 0);
        let lost = p.encoded(16 * MS, frame(2, false));
        assert!(lost.contains(&Action::RequestKeyframe));
        assert_eq!(sent(&p.encoded(33 * MS, frame(3, true))), [3]);
        // The viewer reported before the keyframe reached it.
        let late = Feedback {
            queue_delay: Duration::ZERO,
            need_keyframe: true,
        };
        assert!(!p.feedback(45 * MS, late).contains(&Action::RequestKeyframe));
        assert_eq!(sent(&p.encoded(50 * MS, frame(4, false))), [4]);
        // Much later, the viewer really is missing a keyframe.
        assert!(
            p.feedback(400 * MS, late)
                .contains(&Action::RequestKeyframe)
        );
    }

    #[test]
    fn a_viewer_with_playout_delay_never_skips_for_a_full_decoder_queue() {
        let mut game = Receiver::new(Profile::Game);
        let mut video = Receiver::new(Profile::Video);
        for r in [&mut game, &mut video] {
            assert!(r.arrived(Duration::ZERO, 0, true, Duration::ZERO, 0));
        }
        let at = 16 * MS;
        assert!(!game.arrived(at, 1, false, at, DECODE_BACKLOG));
        assert!(video.arrived(at, 1, false, at, DECODE_BACKLOG + 4));
    }

    #[test]
    fn saturated_decoder_backlog_skips_keyframes_and_defers_keyframe_requests_until_drained() {
        let mut r = Receiver::new(Profile::Work);
        assert_eq!(
            r.arrive(Duration::ZERO, 0, true, Duration::ZERO, 0),
            Arrival::Decode
        );
        // Decoder stalls with a full queue: skip both delta frames and keyframes,
        // and do not spam keyframe requests while the queue is still saturated.
        assert_eq!(
            r.arrive(16 * MS, 1, false, 16 * MS, DECODE_BACKLOG),
            Arrival::SkipBacklog
        );
        assert_eq!(r.take_urgent_feedback(16 * MS), None);
        assert_eq!(
            r.arrive(33 * MS, 2, true, 33 * MS, DECODE_BACKLOG),
            Arrival::SkipBacklog
        );
        let periodic = r.feedback(60 * MS).expect("periodic feedback");
        assert!(!periodic.need_keyframe);

        // Once the queue drains, the next delta frame triggers an immediate
        // keyframe request, and the following keyframe resumes decoding.
        assert_eq!(r.arrive(80 * MS, 3, false, 80 * MS, 0), Arrival::SkipGap);
        let urgent = r
            .take_urgent_feedback(80 * MS)
            .expect("urgent keyframe once drained");
        assert!(urgent.need_keyframe);
        assert_eq!(r.arrive(96 * MS, 4, true, 96 * MS, 0), Arrival::Decode);
    }

    #[test]
    fn a_slow_hotspot_adapts_below_three_mbit_without_keyframe_storms() {
        // 2 Mbit/s hotspot with 60 ms RTT (30 ms one-way), starting gently at 12 Mbit/s.
        let config = Config::new(Profile::Game, 30_000).with_initial_kbps(12_000);
        let mut sim = Sim::with_config(2.0, 30, config);
        sim.run(12_000);
        let (shown, p95) = sim.shown_since(Duration::from_secs(6));
        assert!(shown >= 330, "only {shown} of 360 frames shown in 6 s");
        assert!(p95 < 110 * MS, "95th percentile delay {p95:?}");
        let kbps = sim.bitrate_since(Duration::from_secs(6));
        assert!((1_000..=2_200).contains(&kbps), "averaged {kbps} kbit/s");
    }

    #[test]
    fn a_jittery_hotspot_keeps_high_quality_and_survives_packet_loss() {
        // 10 Mbit/s hotspot over DERP: 50 ms base RTT (25 ms one-way), periodic
        // 25 ms one-way scheduling spikes, and 2% packet loss.
        let config = Config::new(Profile::Game, 30_000).with_initial_kbps(12_000);
        let mut sim = Sim::with_config(10.0, 25, config);
        sim.jitter_ms = 25;
        sim.lose_every = Some(50);
        sim.run(12_000);
        let (shown, p95) = sim.shown_since(Duration::from_secs(4));
        assert!(shown >= 450, "only {shown} of 480 frames shown in 8 s");
        assert!(p95 < 110 * MS, "95th percentile delay {p95:?}");
        let kbps = sim.bitrate_since(Duration::from_secs(4));
        assert!(
            kbps >= 6_000,
            "jittery 10 Mbit/s link collapsed to {kbps} kbit/s"
        );
    }

    #[test]
    fn a_fast_high_rtt_link_climbs_from_conservative_start_to_full_bitrate() {
        let wan = PathHint::new(false, 60 * MS);
        let config = Config::for_path(Profile::Game, wan);
        let mut sim = Sim::with_profile(Profile::Game, 100.0, 30, config);
        sim.run(6_000);
        let (shown, _) = sim.shown_since(Duration::ZERO);
        assert!(shown >= 355, "only {shown} of 360 frames shown");
        assert_eq!(sim.keyframes, 1);
        let kbps = sim.bitrate_since(Duration::from_secs(4));
        assert!(
            kbps >= 50_000,
            "fast 100 Mbit/s WAN only climbed to {kbps} kbit/s"
        );
    }

    #[test]
    fn a_burst_of_arriving_frames_does_not_falsely_trigger_a_keyframe() {
        let mut r = Receiver::new(Profile::Game);
        assert!(r.arrived(Duration::ZERO, 0, true, Duration::ZERO, 0));
        // Six frames arriving in one reorder/radio burst sit briefly in appsrc
        // before the hardware decoder drains them.
        for i in 1..=6 {
            let at = 16 * MS * i as u32;
            assert!(r.arrived(at, i, false, at, i as usize));
            assert_eq!(r.take_urgent_feedback(at), None);
        }
    }

    #[test]
    fn a_keyframe_cancels_older_frames_still_on_the_wire() {
        let mut p = pacer();
        assert_eq!(sent(&p.encoded(Duration::ZERO, frame(0, true))), [0]);
        p.delivered(10 * MS, 0);
        assert_eq!(sent(&p.encoded(16 * MS, frame(1, false))), [1]);
        assert_eq!(sent(&p.encoded(33 * MS, frame(2, false))), [2]);
        let actions = p.encoded(50 * MS, frame(3, true));
        assert_eq!(reset(&actions), [1, 2]);
        assert_eq!(sent(&actions), [3]);
    }

    #[test]
    fn a_frame_the_encoder_side_dropped_holds_deltas_until_a_keyframe() {
        let mut p = pacer();
        p.encoded(Duration::ZERO, frame(0, true));
        p.encoded(16 * MS, frame(1, false));
        let actions = p.encoded(50 * MS, frame(3, false));
        assert!(sent(&actions).is_empty());
        assert!(actions.contains(&Action::RequestKeyframe));
        assert!(sent(&p.encoded(66 * MS, frame(4, false))).is_empty());
        assert_eq!(sent(&p.encoded(83 * MS, frame(5, true))), [5]);
        assert_eq!(sent(&p.encoded(100 * MS, frame(6, false))), [6]);
    }

    #[test]
    fn a_keyframe_request_the_encoder_missed_is_repeated() {
        let mut p = pacer();
        p.encoded(Duration::ZERO, frame(0, true));
        let first = p.encoded(16 * MS, frame(2, false));
        assert!(first.contains(&Action::RequestKeyframe));
        // Asking again on every frame would make the encoder send keyframes
        // back to back.
        assert!(!p.tick(40 * MS).contains(&Action::RequestKeyframe));
        assert!(
            !p.encoded(33 * MS, frame(3, false))
                .contains(&Action::RequestKeyframe)
        );
        assert!(p.tick(150 * MS).contains(&Action::RequestKeyframe));
    }

    #[test]
    fn a_stall_without_frames_never_reports_zero_delay() {
        let mut r = Receiver::new(Profile::Game);
        let neutral = Profile::Game.pacer_policy().low_delay;
        assert!(r.arrived(Duration::ZERO, 0, true, Duration::ZERO, 0));
        assert!(r.feedback(50 * MS).is_some());
        // No frame arrives during the next 50 ms: do not emit a fake 0 ms report.
        assert_eq!(r.feedback(100 * MS), None);
        // After a gap, urgent feedback fires right away, and a follow-up stall
        // report keeps asking for a keyframe without reporting < neutral.
        assert!(!r.arrived(116 * MS, 2, false, 116 * MS, 0));
        let urgent = r.take_urgent_feedback(116 * MS).unwrap();
        assert!(urgent.need_keyframe);
        assert_eq!(r.take_urgent_feedback(116 * MS), None);
        let retry = r.feedback(170 * MS).unwrap();
        assert!(retry.need_keyframe);
        assert!(retry.queue_delay >= neutral);

        // Even if a keyframe request arrives with 0 ms delay after a cut,
        // the pacer must not raise the bitrate while the viewer is missing frames.
        let mut p = pacer();
        p.encoded(Duration::ZERO, frame(0, true));
        p.delivered(10 * MS, 0);
        let cut = p.feedback(
            50 * MS,
            Feedback {
                queue_delay: 20 * MS,
                need_keyframe: false,
            },
        );
        assert!(cut.iter().any(|a| matches!(a, Action::SetBitrate(_))));
        let after_hold = p.feedback(
            700 * MS,
            Feedback {
                queue_delay: Duration::ZERO,
                need_keyframe: true,
            },
        );
        assert!(after_hold.contains(&Action::RequestKeyframe));
        assert!(
            !after_hold
                .iter()
                .any(|a| matches!(a, Action::SetBitrate(_)))
        );
    }

    #[test]
    fn wifi_airtime_jitter_spikes_do_not_collapse_game_bitrate() {
        let lan = PathHint::new(true, 4 * MS);
        let mut sim = Sim::with_profile(
            Profile::Game,
            100.0,
            2,
            Config::for_path(Profile::Game, lan),
        );
        sim.jitter_ms = 16;
        sim.lose_every = Some(60);
        sim.run(12_000);
        let (shown, p95) = sim.shown_since(Duration::from_secs(4));
        assert!(
            shown >= 455,
            "only {shown} of 480 frames shown on jittery Wi-Fi"
        );
        assert!(p95 < 35 * MS, "Wi-Fi p95 delay {p95:?}");
        let kbps = sim.bitrate_since(Duration::from_secs(4));
        assert!(
            kbps >= 55_000,
            "100 Mbit/s Wi-Fi collapsed to {kbps} kbit/s under airtime jitter"
        );
    }

    #[test]
    fn wireless_start_queues_less_on_a_slow_link_and_still_climbs_on_a_fast_one() {
        let rtt = 3 * MS;
        let cable = PathHint::new(true, rtt);
        let wifi = cable.with_wireless(true);
        let mut wired = Sim::with_profile(
            Profile::Game,
            20.0,
            3,
            Config::for_path(Profile::Game, cable),
        );
        let mut wireless = Sim::with_profile(
            Profile::Game,
            20.0,
            3,
            Config::for_path(Profile::Game, wifi),
        );
        wired.run(3_000);
        wireless.run(3_000);
        let (wired_shown, wired_p95) = wired.shown_since(Duration::from_millis(200));
        let (wifi_shown, wifi_p95) = wireless.shown_since(Duration::from_millis(200));
        assert!(wired_shown >= 140, "wired showed {wired_shown}");
        assert!(wifi_shown >= 140, "wifi showed {wifi_shown}");
        assert!(
            wifi_p95 < wired_p95,
            "Wi-Fi start p95 {wifi_p95:?} was not under the wired start {wired_p95:?}"
        );

        let mut fast = Sim::with_profile(
            Profile::Game,
            100.0,
            2,
            Config::for_path(Profile::Game, wifi),
        );
        fast.run(12_000);
        let kbps = fast.bitrate_since(Duration::from_secs(6));
        assert!(
            kbps >= 45_000,
            "fast Wi-Fi stayed at {kbps} kbit/s instead of climbing from the 12 Mbit/s start"
        );
        // Wi-Fi keeps the 80 Mbit/s ceiling. Only the cable steps up to 120.
        assert_eq!(Profile::Game.encoder_policy(wifi).max_kbps, 80_000);
        assert_eq!(Profile::Game.encoder_policy(cable).max_kbps, 120_000);
    }

    #[test]
    fn shared_wifi_or_lan_bottleneck_stabilizes_without_frequent_oscillation() {
        let lan = PathHint::new(true, 4 * MS);
        let mut sim =
            Sim::with_profile(Profile::Game, 35.0, 2, Config::for_path(Profile::Game, lan));
        sim.run(16_000);
        let (shown, p95) = sim.shown_since(Duration::from_secs(6));
        assert!(shown >= 580, "only {shown} of 600 frames shown");
        assert!(p95 < 30 * MS, "p95 delay {p95:?}");
        let kbps = sim.bitrate_since(Duration::from_secs(6));
        assert!(
            (25_000..=34_000).contains(&kbps),
            "averaged {kbps} kbit/s on a 35 Mbit/s link"
        );
        // Count bitrate cuts in the 10-second steady-state tail; anti-oscillation
        // cruise should keep cuts rare instead of slamming the ceiling every ~1.5 s.
        let tail = &sim.bitrate[6_000..];
        let cuts = tail.windows(2).filter(|w| w[1] < w[0]).count();
        assert!(
            cuts <= 4,
            "too many steady-state bitrate cuts ({cuts}) in 10 s"
        );
    }

    #[test]
    fn sustained_wifi_packet_loss_steps_down_bitrate_before_frame_expiry() {
        let mut p = pacer();
        let start = p.target_kbps();
        // Warm up send window so the pacer knows the stream is not app-limited.
        let bytes = (start as usize * 1000 / 8) / 60;
        for i in 0..10u64 {
            let now = 16 * MS * i as u32;
            p.encoded(
                now,
                Encoded {
                    seq: i,
                    keyframe: i == 0,
                    bytes,
                },
            );
            p.delivered(now + 4 * MS, i);
        }
        // Feed 8% packet loss over 100 packets while queue_delay stays low (2 ms).
        p.path_stats(
            200 * MS,
            PathSample {
                rtt: 4 * MS,
                min_rtt: 2 * MS,
                cwnd: 200_000,
                sent_packets: 100,
                lost_packets: 8,
            },
        );
        let actions = p.feedback(
            200 * MS,
            Feedback {
                queue_delay: 2 * MS,
                need_keyframe: false,
            },
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::SetBitrate(k) if *k < start)),
            "expected sustained 8% packet loss to step down bitrate from {start}, got {actions:?}"
        );
    }

    #[test]
    fn reorder_wait_excluded_from_arrival_does_not_trigger_false_congestion_cut() {
        for (profile, reorder_wait) in [(Profile::Game, 40 * MS), (Profile::Work, 80 * MS)] {
            let mut p = Pacer::new(Config::new(profile, 30_000));
            let mut r = Receiver::new(profile);
            p.encoded(Duration::ZERO, frame(0, true));
            p.delivered(4 * MS, 0);
            assert!(r.arrived(4 * MS, 0, true, Duration::ZERO, 0));

            // Frame 1 was lost; frame 2 arrived on time over the wire (encoded at
            // 32 ms, arrived at 36 ms) but waited `reorder_wait` in ReorderBuffer.
            let yielded_at = 36 * MS + reorder_wait;
            let arrived = yielded_at.saturating_sub(reorder_wait);
            assert_eq!(r.arrive(arrived, 2, false, 32 * MS, 0), Arrival::SkipGap);
            let urgent = r.take_urgent_feedback(yielded_at).unwrap();
            assert!(urgent.need_keyframe);
            assert_eq!(urgent.queue_delay, Duration::ZERO);

            let actions = p.feedback(yielded_at + 4 * MS, urgent);
            assert!(actions.contains(&Action::RequestKeyframe));
            assert!(
                !actions.iter().any(|a| matches!(a, Action::SetBitrate(_))),
                "{profile} should not cut bitrate on a single reorder timeout: {actions:?}"
            );
        }
    }

    #[test]
    fn require_initial_keyframe_holds_startup_deltas_and_retries_if_missed() {
        for profile in [Profile::Work, Profile::Game] {
            let mut p = Pacer::new(Config::new(profile, 30_000));
            assert_eq!(
                p.require_initial_keyframe(Duration::ZERO),
                vec![Action::RequestKeyframe]
            );
            // Pre-keyframe deltas are dropped without duplicating the request.
            let delta = p.encoded(16 * MS, frame(1, false));
            assert!(
                delta.is_empty(),
                "{profile} sent or duplicated on delta: {delta:?}"
            );
            // Startup keyframe request is not counted as a recovery event.
            assert_eq!(p.take_telemetry(20 * MS).keyframe_requests, 0);
            // If the encoder misses the initial request, tick retries it.
            let retry_at = profile.pacer_policy().keyframe_retry + 10 * MS;
            assert!(p.tick(retry_at).contains(&Action::RequestKeyframe));
            assert_eq!(p.take_telemetry(retry_at).keyframe_requests, 1);
            // Once the fresh keyframe arrives, streaming begins cleanly.
            assert_eq!(sent(&p.encoded(retry_at + 16 * MS, frame(2, true))), [2]);
            assert_eq!(sent(&p.encoded(retry_at + 32 * MS, frame(3, false))), [3]);
        }
    }

    #[test]
    fn first_frame_delta_is_held_until_a_keyframe_arrives() {
        let mut p = pacer();
        let first = p.encoded(Duration::ZERO, frame(1, false));
        assert!(sent(&first).is_empty());
        assert!(first.contains(&Action::RequestKeyframe));
        assert!(sent(&p.encoded(16 * MS, frame(2, false))).is_empty());
        assert_eq!(sent(&p.encoded(32 * MS, frame(3, true))), [3]);
        assert_eq!(sent(&p.encoded(48 * MS, frame(4, false))), [4]);
    }

    #[test]
    fn app_limited_desktop_ignores_moderate_delay_blips_without_cutting_bitrate() {
        let mut p = Pacer::new(Config::new(Profile::Work, 35_000));
        p.round_trip(4 * MS);
        // Simulate a mostly static desktop (~2 Mbit/s at 60 fps = ~4 KB/frame,
        // far below the 35 Mbit/s target).
        for i in 0..12u32 {
            let at = i * 16 * MS;
            p.encoded(
                at,
                Encoded {
                    seq: u64::from(i),
                    keyframe: i == 0,
                    bytes: 4_000,
                },
            );
            p.delivered(at + 4 * MS, u64::from(i));
        }
        // Moderate queue_delay blips above high_delay (24 ms) but below 2x
        // high_delay (48 ms) should not collapse target_kbps while app-limited.
        for t in [200u32, 250, 300] {
            let actions = p.feedback(
                t * MS,
                Feedback {
                    queue_delay: 30 * MS,
                    need_keyframe: false,
                },
            );
            assert!(
                !actions.iter().any(|a| matches!(a, Action::SetBitrate(_))),
                "app-limited desktop cut bitrate on moderate blip at {t} ms: {actions:?}"
            );
        }
        assert_eq!(p.target_kbps(), 35_000);
    }

    #[test]
    fn work_mode_bottleneck_stabilizes_without_frequent_oscillation() {
        let lan = PathHint::new(true, 4 * MS);
        let mut sim =
            Sim::with_profile(Profile::Work, 35.0, 2, Config::for_path(Profile::Work, lan));
        sim.run(16_000);
        let tail = &sim.bitrate[6_000..];
        let cuts = tail.windows(2).filter(|w| w[1] < w[0]).count();
        assert!(
            cuts <= 4,
            "Work mode oscillated at a steady bottleneck ({cuts} bitrate cuts in 10 s)"
        );
    }
}
