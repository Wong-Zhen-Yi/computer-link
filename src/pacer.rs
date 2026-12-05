//! Latency policy for desktop video: which encoded frames go out, which
//! frames already on the wire are cancelled, when to ask for a keyframe and
//! what bitrate to encode at. The host runs a `Pacer`, the viewer a
//! `Receiver`, and the viewer's `Feedback` closes the loop. Both are pure:
//! callers pass the time in and carry out what comes back, which lets the
//! tests drive them over a simulated link.

use std::collections::VecDeque;
use std::time::Duration;

use crate::profile::Profile;

/// Queueing delay the viewer can see before the pacer lowers the bitrate on a
/// low-RTT link. Leaves headroom for full-size gameplay frames (~96 KB at
/// 45 Mbit/s) vs tiny idle frames on Wi-Fi so normal serialization variance
/// doesn't trigger cuts. On higher-RTT links (WAN, mobile hotspots, relayed
/// Tailscale) the threshold scales up with RTT so normal radio/relay jitter
/// doesn't crush the bitrate.
const HIGH_DELAY: Duration = Duration::from_millis(15);
/// Ceiling on the RTT-scaled high-delay threshold so real bufferbloat is still
/// caught quickly on high-RTT links.
const MAX_HIGH_DELAY: Duration = Duration::from_millis(45);
/// Queueing delay low enough to try a higher bitrate on a low-RTT link. It
/// isn't zero because a bigger frame takes longer to cross a slow link even
/// with nothing queued.
const LOW_DELAY: Duration = Duration::from_millis(8);
/// Round-trip time above which moderate queueing delay requires two consecutive
/// reports before cutting bitrate, avoiding false cuts from single cellular or
/// relay scheduling spikes.
const JITTER_DEBOUNCE_RTT: Duration = Duration::from_millis(30);
/// Cap on the extra retransmission allowance added to `max_age + rtt` when
/// deciding whether an in-flight frame is stale, and to the in-flight keyframe
/// suppression window.
const MAX_RETRANSMIT_ALLOWANCE: Duration = Duration::from_millis(120);
/// How long the bitrate stays put after a cut before it may rise again.
const HOLD_AFTER_CUT: Duration = Duration::from_millis(500);
/// How often the bitrate may rise.
const RAISE_EVERY: Duration = Duration::from_millis(100);
/// How often the viewer reports.
const FEEDBACK_EVERY: Duration = Duration::from_millis(50);
/// Frames waiting for the decoder before the viewer starts skipping to the
/// next keyframe rather than fall further behind. Large enough to absorb a
/// burst of frames arriving together from a jittery link or reorder flush
/// (which a hardware decoder drains in milliseconds while the leaky queue
/// keeps only the newest picture) without triggering false keyframe storms.
pub const DECODE_BACKLOG: usize = 12;

/// The limits a session's video is held to.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// A frame not delivered this long (plus round-trip allowances) after it
    /// was encoded is cancelled.
    pub max_age: Duration,
    /// How long to wait for a requested keyframe before asking again.
    pub keyframe_retry: Duration,
    /// The bitrate the session starts at. Usually `max_kbps`, or lower on
    /// high-RTT non-LAN links so startup doesn't flood a slow connection.
    pub initial_kbps: u32,
    /// The bitrate the session never exceeds.
    pub max_kbps: u32,
    /// The bitrate is never cut below this.
    pub min_kbps: u32,
}

impl Config {
    pub fn new(profile: Profile, max_kbps: u32) -> Self {
        Self {
            max_age: Duration::from_millis(profile.max_send_age_ms()),
            keyframe_retry: Duration::from_millis(100),
            initial_kbps: max_kbps,
            max_kbps,
            min_kbps: 1_000.min(max_kbps),
        }
    }

    /// Starts the session at `initial_kbps` (clamped to `[min_kbps, max_kbps]`)
    /// while still allowing the pacer to climb up to `max_kbps`.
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
    /// single-interval jitter spikes on high-RTT links.
    high_delay_streak: u8,
}

impl Pacer {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            rtt: Duration::ZERO,
            last_seq: None,
            waiting_keyframe: false,
            last_request: None,
            last_keyframe: None,
            in_flight: VecDeque::new(),
            kbps: config.initial_kbps.clamp(config.min_kbps, config.max_kbps),
            last_cut: None,
            last_raise: Duration::ZERO,
            high_delay_streak: 0,
        }
    }

    /// RTT-scaled queueing delay thresholds `(low, high)`. Low-RTT LAN/Wi-Fi
    /// keeps the tight 8/15 ms thresholds; high-RTT cellular/relayed paths
    /// scale up (capped at 22.5/45 ms) to tolerate normal link jitter.
    fn delay_thresholds(&self) -> (Duration, Duration) {
        let high = HIGH_DELAY.max((self.rtt * 2) / 5).min(MAX_HIGH_DELAY);
        let low = LOW_DELAY.max(high / 2);
        (low, high)
    }

    /// Extra time beyond one RTT so a single lost packet can be retransmitted
    /// (and a keyframe can finish crossing a slow link) without aborting the
    /// whole pipeline.
    fn retransmit_allowance(&self) -> Duration {
        self.rtt.min(MAX_RETRANSMIT_ALLOWANCE)
    }

    /// The connection's current round-trip time.
    pub fn round_trip(&mut self, rtt: Duration) {
        self.rtt = rtt;
    }

    /// The encoder put out `frame` at `now`.
    pub fn encoded(&mut self, now: Duration, frame: Encoded) -> Vec<Action> {
        let mut actions = self.tick(now);
        let gap = self.last_seq.is_some_and(|last| frame.seq != last + 1);
        self.last_seq = Some(frame.seq);
        if frame.keyframe {
            self.waiting_keyframe = false;
            self.last_keyframe = Some(now);
            // Nothing before a keyframe is needed to decode what follows.
            self.cancel_in_flight(&mut actions);
        } else if gap {
            self.need_keyframe(now, &mut actions);
        }
        if self.waiting_keyframe {
            return actions;
        }
        self.in_flight.push_back(InFlight {
            id: frame.seq,
            sent: now,
        });
        actions.push(Action::Send { id: frame.seq });
        actions
    }

    /// Every byte of frame `id` reached the viewer.
    pub fn delivered(&mut self, id: u64) {
        self.in_flight.retain(|f| f.id != id);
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
        let (low_delay, high_delay) = self.delay_thresholds();
        if feedback.queue_delay > high_delay {
            self.high_delay_streak = self.high_delay_streak.saturating_add(1);
            let immediate = self.rtt <= JITTER_DEBOUNCE_RTT
                || feedback.queue_delay > high_delay.saturating_mul(2);
            if immediate || self.high_delay_streak >= 2 {
                self.high_delay_streak = 0;
                self.cut(now, 0.8, &mut actions);
            }
        } else {
            self.high_delay_streak = 0;
            if feedback.queue_delay < low_delay && !feedback.need_keyframe {
                self.raise(now, &mut actions);
            }
        }
        actions
    }

    /// Called regularly (every few milliseconds) and before every event.
    pub fn tick(&mut self, now: Duration) -> Vec<Action> {
        let mut actions = Vec::new();
        let deadline = self.config.max_age + self.rtt + self.retransmit_allowance();
        if self
            .in_flight
            .front()
            .is_some_and(|f| now.saturating_sub(f.sent) > deadline)
        {
            // The oldest frame is stale, and every later delta depends on it.
            self.cancel_in_flight(&mut actions);
            self.high_delay_streak = 0;
            self.cut(now, 0.6, &mut actions);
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
    /// effect before the next.
    fn cut(&mut self, now: Duration, factor: f64, actions: &mut Vec<Action>) {
        let settle = self.rtt + FEEDBACK_EVERY;
        if self
            .last_cut
            .is_some_and(|at| now.saturating_sub(at) < settle)
        {
            return;
        }
        self.last_cut = Some(now);
        let kbps = ((self.kbps as f64 * factor) as u32).max(self.config.min_kbps);
        self.set(kbps, actions);
    }

    /// Raises the bitrate a step while the path stays clear.
    fn raise(&mut self, now: Duration, actions: &mut Vec<Action>) {
        if self
            .last_cut
            .is_some_and(|at| now.saturating_sub(at) < HOLD_AFTER_CUT)
            || now.saturating_sub(self.last_raise) < RAISE_EVERY
        {
            return;
        }
        self.last_raise = now;
        let max_step = (self.config.max_kbps / 40).max(100);
        let step = (self.kbps / 15).clamp(100, max_step);
        let kbps = (self.kbps + step).min(self.config.max_kbps);
        self.set(kbps, actions);
    }

    fn set(&mut self, kbps: u32, actions: &mut Vec<Action>) {
        if kbps != self.kbps {
            self.kbps = kbps;
            actions.push(Action::SetBitrate(kbps));
        }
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
            .is_some_and(|at| now.saturating_sub(at) < self.config.keyframe_retry)
        {
            return;
        }
        self.last_request = Some(now);
        actions.push(Action::RequestKeyframe);
    }
}

/// The smallest value seen over the last 10 to 20 seconds, so the estimate
/// follows slow clock drift between the two computers.
#[derive(Default)]
struct WindowMin {
    started: Duration,
    current: Option<i64>,
    previous: Option<i64>,
}

impl WindowMin {
    const SPAN: Duration = Duration::from_secs(10);

    fn add(&mut self, now: Duration, value: i64) -> i64 {
        if now.saturating_sub(self.started) >= Self::SPAN {
            self.started = now;
            self.previous = self.current.take();
        }
        let current = self.current.map_or(value, |c| c.min(value));
        self.current = Some(current);
        self.previous.map_or(current, |p| p.min(current))
    }
}

/// The viewer's side: decides which frames go to the decoder and measures
/// queueing delay for `Feedback`. Times are the viewer's own.
pub struct Receiver {
    /// Frames waiting for the decoder before skipping to a keyframe. None
    /// with playout delay, where frames wait for their time on purpose.
    backlog_limit: Option<usize>,
    last: Option<u64>,
    waiting_keyframe: bool,
    /// Set when `waiting_keyframe` just became true so the caller can send a
    /// feedback datagram immediately rather than waiting for the 50 ms tick.
    urgent_keyframe: bool,
    floor: WindowMin,
    /// The least queueing delay since the last report.
    least: Option<Duration>,
    last_report: Option<Duration>,
}

impl Receiver {
    pub fn new(profile: Profile) -> Self {
        Self {
            backlog_limit: (profile.playout_delay_ms() == 0).then_some(DECODE_BACKLOG),
            last: None,
            waiting_keyframe: false,
            urgent_keyframe: false,
            floor: WindowMin::default(),
            least: None,
            last_report: None,
        }
    }

    /// Frame `id`, encoded at `encoded` on the host's clock, arrived at `now`
    /// with `backlog` frames still waiting for the decoder. Returns whether to
    /// decode it.
    pub fn arrived(
        &mut self,
        now: Duration,
        id: u64,
        keyframe: bool,
        encoded: Duration,
        backlog: usize,
    ) -> bool {
        let offset = now.as_nanos() as i64 - encoded.as_nanos() as i64;
        let floor = self.floor.add(now, offset);
        let delay = Duration::from_nanos((offset - floor) as u64);
        self.least = Some(self.least.map_or(delay, |l| l.min(delay)));

        let follows = self.last.is_some_and(|last| id == last + 1);
        let behind = self.backlog_limit.is_some_and(|limit| backlog >= limit);
        if !keyframe && (self.waiting_keyframe || !follows || behind) {
            // Undecodable, or the decoder is behind: skip to a keyframe.
            if !self.waiting_keyframe {
                self.urgent_keyframe = true;
            }
            self.waiting_keyframe = true;
            return false;
        }
        self.waiting_keyframe = false;
        self.urgent_keyframe = false;
        self.last = Some(id);
        true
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
            queue_delay: self.least.take().unwrap_or(LOW_DELAY),
            need_keyframe: self.waiting_keyframe,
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
        let queue_delay = match self.least.take() {
            Some(delay) => delay,
            // No frame arrived since the last report (a stall). Never report
            // 0 ms, which would make the pacer raise the bitrate mid-stall.
            // If we need a keyframe, report the neutral deadband value.
            None if self.waiting_keyframe => LOW_DELAY,
            None => return None,
        };
        self.last_report = Some(now);
        Some(Feedback {
            queue_delay,
            need_keyframe: self.waiting_keyframe,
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
        Encoded { seq, keyframe }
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
            Self::with_config(
                capacity_mbit,
                one_way_ms,
                Config::new(Profile::Game, 30_000),
            )
        }

        fn with_config(capacity_mbit: f64, one_way_ms: u64, config: Config) -> Self {
            let mut pacer = Pacer::new(config);
            pacer.round_trip(MS * (2 * one_way_ms) as u32);
            Self {
                now: Duration::ZERO,
                pacer,
                receiver: Receiver::new(Profile::Game),
                capacity: capacity_mbit * 1e6,
                one_way: MS * one_way_ms as u32,
                kbps: config.initial_kbps,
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
            // 60 fps: a frame on every 50 ms boundary and two more between.
            if ms * 60 / 1000 != (ms + 1) * 60 / 1000 || ms == 0 {
                let keyframe = std::mem::take(&mut self.want_keyframe);
                self.keyframes += keyframe as usize;
                // CBR frames average the bitrate; a keyframe fills the
                // two-frame VBV.
                let delta = self.kbps as usize * 1000 / 8 / 60;
                let bytes = if keyframe { delta * 2 } else { delta };
                let frame = Encoded {
                    seq: self.seq,
                    keyframe,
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
                self.pacer.delivered(id);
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
        sim.run(6_000);
        sim.capacity = 100e6;
        sim.run(14_000);
        let kbps = sim.bitrate_since(Duration::from_secs(16));
        assert!(kbps >= 27_000, "averaged {kbps} kbit/s");
        let (_, p95) = sim.shown_since(Duration::from_secs(14));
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
        p.delivered(0);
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
        let config = Config::new(Profile::Game, 30_000).with_initial_kbps(12_000);
        let mut sim = Sim::with_config(100.0, 30, config);
        sim.run(6_000);
        let (shown, _) = sim.shown_since(Duration::ZERO);
        assert!(shown >= 355, "only {shown} of 360 frames shown");
        assert_eq!(sim.keyframes, 1);
        assert!(
            sim.bitrate_since(Duration::from_secs(4)) >= 28_000,
            "averaged {} kbit/s",
            sim.bitrate_since(Duration::from_secs(4))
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
        p.delivered(0);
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
        assert!(r.arrived(Duration::ZERO, 0, true, Duration::ZERO, 0));
        assert!(r.feedback(50 * MS).is_some());
        // No frame arrives during the next 50 ms: do not emit a fake 0 ms report.
        assert_eq!(r.feedback(100 * MS), None);
        // After a gap, urgent feedback fires right away, and a follow-up stall
        // report keeps asking for a keyframe without reporting < LOW_DELAY.
        assert!(!r.arrived(116 * MS, 2, false, 116 * MS, 0));
        let urgent = r.take_urgent_feedback(116 * MS).unwrap();
        assert!(urgent.need_keyframe);
        assert_eq!(r.take_urgent_feedback(116 * MS), None);
        let retry = r.feedback(170 * MS).unwrap();
        assert!(retry.need_keyframe);
        assert!(retry.queue_delay >= LOW_DELAY);

        // Even if a keyframe request arrives with 0 ms delay after a cut,
        // the pacer must not raise the bitrate while the viewer is missing frames.
        let mut p = pacer();
        p.encoded(Duration::ZERO, frame(0, true));
        p.delivered(0);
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
}
