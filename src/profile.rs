use std::time::Duration;

use serde::{Deserialize, Serialize};

/// What the session is for. The client picks it; the host tunes capture,
/// encoding, pacing and transport, and the client tunes reordering and
/// playback to match.
///
/// Discriminant order is part of the wire protocol (`proto.rs`); only append.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum Profile {
    /// Sharp text and UI clarity, using available bandwidth for crisp redraws.
    Work,
    /// Lowest input-to-photon latency with tight queue limits and fast recovery.
    Game,
    /// Smooth playback: frames are held briefly so they show at an even pace.
    #[value(hide = true)]
    Video,
}

/// How hard the viewer asks for capture frame rate in `proto::Viewer::max_fps`.
/// The host still clamps by path and encoder (`media::session_fps`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum FpsPreference {
    /// Current behavior: Game with a hardware decoder asks for 120; otherwise 60.
    #[default]
    Auto,
    /// Always request 60 fps.
    #[value(name = "60")]
    #[serde(rename = "60")]
    Fps60,
    /// Request 120 when the decoder can; the host still clamps by path and mode.
    #[value(name = "120")]
    #[serde(rename = "120")]
    Fps120,
}

impl FpsPreference {
    pub const fn as_arg(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Fps60 => "60",
            Self::Fps120 => "120",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Fps60 => "60",
            Self::Fps120 => "120",
        }
    }
}

impl std::fmt::Display for FpsPreference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_arg())
    }
}

/// Network path characteristics known when a session starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathHint {
    pub direct_lan: bool,
    pub rtt: Duration,
    /// A Wi-Fi hop on the viewer, the host, or both. Startup uses the same
    /// lower bitrate as a high-RTT link, and a shorter keyframe budget, so
    /// the first frames don't fill an access point's queue. The ceiling stays
    /// the path's normal maximum and the pacer climbs to it.
    pub wireless: bool,
}

impl PathHint {
    pub const fn new(direct_lan: bool, rtt: Duration) -> Self {
        Self {
            direct_lan,
            rtt,
            wireless: false,
        }
    }

    pub const fn with_wireless(mut self, wireless: bool) -> Self {
        self.wireless = wireless;
        self
    }

    pub fn is_high_rtt_wan(self) -> bool {
        !self.direct_lan && self.rtt >= Duration::from_millis(20)
    }

    /// Startup should not burst: a long round trip, or Wi-Fi on either side.
    pub fn starts_gently(self) -> bool {
        self.wireless || self.is_high_rtt_wan()
    }
}

/// Encoder speed-versus-quality tier for a remote mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderTier {
    /// Fastest presets and ultra-low-latency tune to minimize frame delay.
    UltraLowLatency,
    /// Higher visual fidelity for sharp text and UI edges while staying interactive.
    SharpText,
    /// Balanced latency and smoothness for buffered video playback.
    Smooth,
}

/// Host encoder targets derived from a [`Profile`] and [`PathHint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderPolicy {
    pub profile: Profile,
    pub tier: EncoderTier,
    /// Bitrate the session begins encoding at, in kbit/s.
    pub initial_kbps: u32,
    /// Maximum bitrate the pacer may climb to when the link has room, in kbit/s.
    pub max_kbps: u32,
    /// Minimum bitrate floor, in kbit/s.
    pub min_kbps: u32,
    /// VBV/CPB burst headroom in frame intervals at the capture rate.
    pub vbv_frames: u32,
    /// Highest capture rate for this path. Wired LAN Game uses 120; every
    /// other session stays at [`Profile::fps`].
    pub max_fps: u32,
}

/// Viewer stream-reordering bounds for `framelink`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReorderPolicy {
    pub min_grace: Duration,
    pub max_grace: Duration,
    pub rtt_margin: Duration,
    pub max_ahead: usize,
}

impl ReorderPolicy {
    /// How long to wait for a missing earlier frame and how many newer frames
    /// to buffer ahead for a connection with `rtt`.
    #[cfg(test)]
    pub fn limits(self, rtt: Duration) -> (Duration, usize) {
        self.limits_for_path(rtt, rtt)
    }

    /// Jitter-aware variant of [`Self::limits`]: on clean wired LAN where
    /// `rtt == min_rtt`, keeps the tight base grace; on Wi-Fi where `rtt`
    /// fluctuates above `min_rtt`, adds a bounded jitter cushion so single
    /// wireless retransmits land in order instead of triggering keyframe storms.
    pub fn limits_for_path(self, rtt: Duration, min_rtt: Duration) -> (Duration, usize) {
        let jitter = if min_rtt.is_zero() {
            Duration::ZERO
        } else {
            rtt.saturating_sub(min_rtt)
        };
        let jitter_cushion = jitter.saturating_mul(2).min(Duration::from_millis(16));
        let grace = rtt
            .saturating_add(self.rtt_margin)
            .saturating_add(jitter_cushion)
            .clamp(self.min_grace, self.max_grace);
        let ahead = ((grace.as_millis() as usize) / 16 + 2).clamp(2, self.max_ahead);
        (grace, ahead)
    }
}

/// Transport-layer limits for the QUIC connection and frame reorderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportPolicy {
    /// Host QUIC send window in bytes, sized for link BDP without allowing
    /// multi-second queues.
    pub send_window: u64,
    pub reorder: ReorderPolicy,
}

/// Viewer-side playback and decoder queue behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackPolicy {
    pub playout_delay_ms: u64,
    pub sync_to_clock: bool,
    pub leaky_queue: bool,
    pub decode_backlog_limit: Option<usize>,
    /// How much decoded audio may wait, in milliseconds. A leaky queue: older
    /// sound is dropped rather than played late for the rest of the session.
    pub audio_queue_ms: u64,
}

impl PlaybackPolicy {
    /// Holds pictures for one frame and shows them on the clock. A frame that
    /// arrives early waits out the rest of that frame, so the delay stays the
    /// same instead of jumping when the next one is late. A picture more than
    /// one frame late is dropped rather than played behind.
    pub const fn with_steady_frame(mut self, fps: u32) -> Self {
        let frame_ms = 1000 / if fps == 0 { 60 } else { fps as u64 };
        self.playout_delay_ms = if frame_ms == 0 { 1 } else { frame_ms };
        self.sync_to_clock = true;
        self
    }
}

/// Mode-specific pacing and bandwidth-utilization tuning for `pacer::Pacer`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PacerPolicy {
    pub max_age: Duration,
    pub keyframe_retry: Duration,
    /// Base queueing delay threshold above which the pacer cuts bitrate on low-RTT links.
    pub high_delay: Duration,
    /// Ceiling on the RTT-scaled high-delay threshold.
    pub max_high_delay: Duration,
    /// Base queueing delay threshold below which the pacer may raise bitrate.
    pub low_delay: Duration,
    /// RTT above which moderate queueing delay is debounced across two reports.
    pub jitter_debounce_rtt: Duration,
    /// Fraction of estimated bottleneck bandwidth the pacer targets during cruise.
    pub target_utilization: f64,
    /// Multiplicative cut factor on queueing-delay congestion.
    pub delay_cut_factor: f64,
    /// Multiplicative cut factor when an in-flight frame expires.
    pub stale_cut_factor: f64,
    /// Cooldown after a cut before raising bitrate again.
    pub hold_after_cut: Duration,
    /// Minimum spacing between bitrate increases.
    pub raise_every: Duration,
    /// Relative step size during fast-start or when well below estimated capacity.
    pub fast_raise_fraction: f64,
    /// Relative step size when probing near a known bottleneck.
    pub cruise_raise_fraction: f64,
}

impl Profile {
    pub const fn as_arg(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::Game => "game",
            Self::Video => "video",
        }
    }

    pub fn from_arg(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "work" => Some(Self::Work),
            "game" => Some(Self::Game),
            "video" => Some(Self::Video),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Work => "Work",
            Self::Game => "Game",
            Self::Video => "Video",
        }
    }

    pub const fn fps(self) -> u32 {
        60
    }

    /// Opus packet duration. Game uses 5 ms (restricted low delay); a 10 ms
    /// packet would add as much delay as half a 120 fps frame.
    pub const fn audio_frame_us(self) -> u64 {
        match self {
            Self::Game => 5_000,
            Self::Work | Self::Video => 10_000,
        }
    }

    /// Capture and playback device buffer `(buffer_us, period_us)`.
    /// Game holds about two 5 ms packets. Work and Video keep 20 ms, which
    /// covers a jitter spike on a long Wi-Fi hop.
    pub const fn audio_device_us(self) -> (u64, u64) {
        match self {
            Self::Game => (10_000, 2_500),
            Self::Work | Self::Video => (20_000, 5_000),
        }
    }

    /// Encoded frames waiting to be handed to QUIC. Game keeps two so a
    /// scheduling hiccup cannot become a backlog of pictures.
    pub const fn encoded_queue_slots(self) -> usize {
        match self {
            Self::Game => 2,
            Self::Work | Self::Video => 4,
        }
    }

    /// Baseline non-LAN starting bitrate in kbit/s on a low-RTT path.
    pub const fn bitrate_kbps(self) -> u32 {
        match self {
            Self::Work => 35_000,
            Self::Game => 30_000,
            Self::Video => 20_000,
        }
    }

    /// A frame the viewer hasn't received this long (plus round-trip allowances)
    /// after it was encoded is cancelled, and the encoder is asked for a fresh
    /// keyframe, so delay can't pile up (`pacer::Pacer`).
    pub const fn max_send_age_ms(self) -> u64 {
        match self {
            Self::Work => 180,
            Self::Game => 60,
            Self::Video => 400,
        }
    }

    pub const fn audio_bitrate(self) -> u32 {
        128_000
    }

    /// The profile requested on the wire. Preserved as-is so Work and Game
    /// sessions negotiate their distinct host and viewer policies.
    pub const fn client_request(self) -> Self {
        self
    }

    pub fn encoder_policy(self, path: PathHint) -> EncoderPolicy {
        let (tier, lan_max, wan_max, lan_start, wan_start, high_rtt_start, vbv_frames) = match self
        {
            Self::Work => (
                EncoderTier::SharpText,
                100_000,
                80_000,
                50_000,
                self.bitrate_kbps(),
                12_000,
                4,
            ),
            Self::Game => (
                EncoderTier::UltraLowLatency,
                80_000,
                60_000,
                45_000,
                self.bitrate_kbps(),
                12_000,
                2,
            ),
            Self::Video => (
                EncoderTier::Smooth,
                45_000,
                30_000,
                30_000,
                self.bitrate_kbps(),
                10_000,
                3,
            ),
        };
        let mut max_kbps = if path.direct_lan { lan_max } else { wan_max };
        // Wired LAN Game captures at 120 fps, so the same 80 Mbit/s ceiling
        // would halve the bits in each picture. 120 Mbit/s keeps a similar
        // frame on a gigabit link. Wi-Fi stays at 80: that ceiling is already
        // enough to fill an access point.
        let max_fps = if self == Self::Game && path.direct_lan && !path.wireless {
            max_kbps = 120_000;
            120
        } else {
            self.fps()
        };
        // Wi-Fi and a long round trip share one gentle start. A cable on the
        // LAN, and a short Tailscale path, keep the higher start.
        let initial_kbps = if path.direct_lan && !path.wireless {
            lan_start.min(max_kbps)
        } else if path.starts_gently() {
            high_rtt_start.min(max_kbps)
        } else {
            wan_start.min(max_kbps)
        };
        // One frame of VBV on every Game path except a short wired Tailscale
        // hop: a keyframe cannot be larger than one picture, so it cannot
        // take an extra frame-time to leave the NIC. Wi-Fi Work keeps two
        // frames. A short Tailscale Game hop keeps two so a clean fiber path
        // still has a little headroom.
        let vbv_frames =
            if self == Self::Game && (path.direct_lan || path.wireless || path.is_high_rtt_wan()) {
                1
            } else if path.wireless {
                2
            } else {
                vbv_frames
            };
        EncoderPolicy {
            profile: self,
            tier,
            initial_kbps,
            max_kbps,
            min_kbps: 1_000.min(max_kbps),
            vbv_frames,
            max_fps,
        }
    }

    pub const fn reorder_policy(self) -> ReorderPolicy {
        match self {
            Self::Game => ReorderPolicy {
                min_grace: Duration::from_millis(10),
                max_grace: Duration::from_millis(60),
                rtt_margin: Duration::from_millis(10),
                max_ahead: 6,
            },
            Self::Work => ReorderPolicy {
                min_grace: Duration::from_millis(15),
                // Long enough for one retransmission on an overseas or relayed
                // path (a few hundred milliseconds). Waiting less than that
                // drops the frame and forces a keyframe, which costs another
                // round trip. Capped so a lost frame cannot freeze the desktop.
                max_grace: Duration::from_millis(480),
                rtt_margin: Duration::from_millis(20),
                max_ahead: 32,
            },
            Self::Video => ReorderPolicy {
                min_grace: Duration::from_millis(20),
                max_grace: Duration::from_millis(500),
                rtt_margin: Duration::from_millis(25),
                max_ahead: 34,
            },
        }
    }

    /// Dynamic QUIC send window sized to the current target bitrate and live
    /// RTT so Quinn cannot accumulate multi-frame backlogs when a Wi-Fi or
    /// shared LAN link adapts down, while still fitting a full keyframe burst
    /// and high-BDP flight window.
    pub fn send_window_for(self, direct_lan: bool, target_kbps: u32, rtt: Duration) -> u64 {
        let rtt_ms = rtt.as_millis().max(1) as u64;
        let bdp_bytes = (u64::from(target_kbps) * rtt_ms) / 8;
        let vbv_frames: u64 = match self {
            Self::Work => 4,
            Self::Game => 2,
            Self::Video => 3,
        };
        // Fit a full VBV keyframe plus delta headroom at the current bitrate.
        let frame_bytes = (u64::from(target_kbps) * 125) / u64::from(self.fps());
        match (self, direct_lan) {
            (Self::Game, true) => {
                let burst_bytes = frame_bytes * 3 + 64 * 1024;
                (bdp_bytes * 2 + burst_bytes).clamp(160 * 1024, 1536 * 1024)
            }
            (Self::Game, false) => {
                let burst_bytes = frame_bytes * 2 + 64 * 1024;
                (bdp_bytes * 2 + burst_bytes).clamp(160 * 1024, 2 * 1024 * 1024)
            }
            (Self::Work, true) => {
                let burst_bytes = frame_bytes * (vbv_frames + 2) + 128 * 1024;
                (bdp_bytes * 4 + burst_bytes).clamp(384 * 1024, 2 * 1024 * 1024)
            }
            (Self::Work, false) => {
                let burst_bytes = frame_bytes * (vbv_frames + 2) + 128 * 1024;
                (bdp_bytes * 4 + burst_bytes).clamp(512 * 1024, 6 * 1024 * 1024)
            }
            (Self::Video, _) => {
                let burst_bytes = frame_bytes * (vbv_frames + 2) + 128 * 1024;
                (bdp_bytes * 3 + burst_bytes).clamp(384 * 1024, 4 * 1024 * 1024)
            }
        }
    }

    pub fn transport_policy(self, path: PathHint) -> TransportPolicy {
        let enc = self.encoder_policy(path);
        TransportPolicy {
            // The window matches the bitrate the session is actually sending.
            // `VideoOut` widens it as the pacer climbs, so a Wi-Fi or long
            // link doesn't open with room for the ceiling.
            send_window: self.send_window_for(path.direct_lan, enc.initial_kbps, path.rtt),
            reorder: self.reorder_policy(),
        }
    }

    /// Playback on this computer. Game on macOS uses [`PlaybackPolicy::with_steady_frame`]:
    /// one frame of delay is kept, and it does not vary with arrival time.
    pub fn viewer_playback(self) -> PlaybackPolicy {
        self.viewer_playback_at(self.fps())
    }

    /// Same as [`Self::viewer_playback`], sized to the capture rate. A 120 fps
    /// Game session on macOS holds one of those frames (8 ms), not a 60 fps one.
    pub fn viewer_playback_at(self, fps: u32) -> PlaybackPolicy {
        let policy = self.playback_policy();
        if cfg!(target_os = "macos") && self == Self::Game {
            policy.with_steady_frame(fps.max(1))
        } else {
            policy
        }
    }

    pub const fn playback_policy(self) -> PlaybackPolicy {
        match self {
            Self::Game => PlaybackPolicy {
                playout_delay_ms: 0,
                sync_to_clock: false,
                leaky_queue: true,
                decode_backlog_limit: Some(8),
                audio_queue_ms: 20,
            },
            Self::Work => PlaybackPolicy {
                playout_delay_ms: 0,
                sync_to_clock: false,
                leaky_queue: true,
                decode_backlog_limit: Some(12),
                // Hotel and long-haul Wi-Fi often bunches 10 ms Opus packets
                // by more than 20 ms. 80 ms absorbs that spike and still drops
                // anything older, so sound cannot drift for the whole session.
                audio_queue_ms: 80,
            },
            Self::Video => PlaybackPolicy {
                playout_delay_ms: 120,
                sync_to_clock: true,
                leaky_queue: false,
                decode_backlog_limit: None,
                audio_queue_ms: 200,
            },
        }
    }

    pub const fn pacer_policy(self) -> PacerPolicy {
        match self {
            Self::Game => PacerPolicy {
                max_age: Duration::from_millis(self.max_send_age_ms()),
                keyframe_retry: Duration::from_millis(100),
                high_delay: Duration::from_millis(12),
                max_high_delay: Duration::from_millis(30),
                low_delay: Duration::from_millis(6),
                jitter_debounce_rtt: Duration::from_millis(30),
                target_utilization: 0.85,
                delay_cut_factor: 0.78,
                stale_cut_factor: 0.60,
                hold_after_cut: Duration::from_millis(550),
                raise_every: Duration::from_millis(100),
                fast_raise_fraction: 0.14,
                cruise_raise_fraction: 0.05,
            },
            Self::Work => PacerPolicy {
                max_age: Duration::from_millis(self.max_send_age_ms()),
                keyframe_retry: Duration::from_millis(120),
                high_delay: Duration::from_millis(24),
                max_high_delay: Duration::from_millis(60),
                low_delay: Duration::from_millis(12),
                jitter_debounce_rtt: Duration::from_millis(25),
                target_utilization: 0.94,
                delay_cut_factor: 0.85,
                stale_cut_factor: 0.65,
                hold_after_cut: Duration::from_millis(350),
                raise_every: Duration::from_millis(90),
                fast_raise_fraction: 0.18,
                cruise_raise_fraction: 0.07,
            },
            Self::Video => PacerPolicy {
                max_age: Duration::from_millis(self.max_send_age_ms()),
                keyframe_retry: Duration::from_millis(150),
                high_delay: Duration::from_millis(30),
                max_high_delay: Duration::from_millis(75),
                low_delay: Duration::from_millis(15),
                jitter_debounce_rtt: Duration::from_millis(25),
                target_utilization: 0.92,
                delay_cut_factor: 0.85,
                stale_cut_factor: 0.65,
                hold_after_cut: Duration::from_millis(400),
                raise_every: Duration::from_millis(100),
                fast_raise_fraction: 0.15,
                cruise_raise_fraction: 0.06,
            },
        }
    }
}

impl std::fmt::Display for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_arg())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_and_game_have_distinct_policies_at_60_fps() {
        let lan = PathHint::new(true, Duration::from_millis(2));
        let work_enc = Profile::Work.encoder_policy(lan);
        let game_enc = Profile::Game.encoder_policy(lan);
        assert_eq!(Profile::Work.fps(), 60);
        assert_eq!(Profile::Game.fps(), 60);
        assert_eq!(Profile::Work.client_request(), Profile::Work);
        assert_eq!(Profile::Game.client_request(), Profile::Game);
        assert_eq!(work_enc.tier, EncoderTier::SharpText);
        assert_eq!(game_enc.tier, EncoderTier::UltraLowLatency);
        // Wired LAN Game spends a higher bitrate on twice as many frames.
        // Work still gets more bits in each picture (100 Mbit/s at 60 fps).
        assert_eq!(work_enc.max_kbps, 100_000);
        assert_eq!(game_enc.max_kbps, 120_000);
        assert_eq!(work_enc.max_fps, 60);
        assert_eq!(game_enc.max_fps, 120);
        assert_eq!(game_enc.vbv_frames, 1);
        assert!(work_enc.vbv_frames > game_enc.vbv_frames);
        assert_eq!(Profile::Game.audio_frame_us(), 5_000);
        assert_eq!(Profile::Work.audio_frame_us(), 10_000);
        assert_eq!(Profile::Game.audio_device_us(), (10_000, 2_500));
        assert_eq!(Profile::Game.encoded_queue_slots(), 2);
        assert_eq!(Profile::Work.encoded_queue_slots(), 4);

        let work_pacer = Profile::Work.pacer_policy();
        let game_pacer = Profile::Game.pacer_policy();
        assert!(game_pacer.max_age < work_pacer.max_age);
        assert!(game_pacer.high_delay < work_pacer.high_delay);
        assert!(game_pacer.target_utilization < work_pacer.target_utilization);

        let work_reorder = Profile::Work.reorder_policy();
        let game_reorder = Profile::Game.reorder_policy();
        assert!(game_reorder.max_grace < work_reorder.max_grace);
        assert_eq!(work_reorder.max_grace, Duration::from_millis(480));
        assert_eq!(Profile::Work.playback_policy().audio_queue_ms, 80);
        assert_eq!(Profile::Game.playback_policy().audio_queue_ms, 20);
        let steady = Profile::Game.playback_policy().with_steady_frame(60);
        assert_eq!(steady.playout_delay_ms, 16);
        assert!(steady.sync_to_clock);
        assert!(steady.leaky_queue);
        assert_eq!(steady.audio_queue_ms, 20);
        let shown = Profile::Game.viewer_playback();
        if cfg!(target_os = "macos") {
            assert_eq!(shown, steady);
        } else {
            assert_eq!(shown.playout_delay_ms, 0);
            assert!(!shown.sync_to_clock);
        }
        assert_eq!(Profile::Work.viewer_playback().playout_delay_ms, 0);
    }

    #[test]
    fn transport_send_window_follows_the_starting_bitrate_and_grows_with_rtt() {
        let lan = PathHint::new(true, Duration::from_millis(1));
        let wan = PathHint::new(false, Duration::from_millis(60));
        for profile in [Profile::Work, Profile::Game] {
            let lan_enc = profile.encoder_policy(lan);
            let wan_enc = profile.encoder_policy(wan);
            assert_eq!(
                profile.transport_policy(lan).send_window,
                profile.send_window_for(true, lan_enc.initial_kbps, lan.rtt)
            );
            assert_eq!(
                profile.transport_policy(wan).send_window,
                profile.send_window_for(false, wan_enc.initial_kbps, wan.rtt)
            );
            let same = 20_000;
            assert!(
                profile.send_window_for(false, same, Duration::from_millis(60))
                    > profile.send_window_for(false, same, Duration::from_millis(1))
            );
        }
        assert!(
            Profile::Game.transport_policy(lan).send_window
                < Profile::Work.transport_policy(lan).send_window
        );
    }

    #[test]
    fn wireless_starts_like_a_long_link_and_keeps_the_wired_ceiling() {
        let rtt = Duration::from_millis(4);
        let cable = PathHint::new(true, rtt);
        let wifi = cable.with_wireless(true);
        for profile in [Profile::Work, Profile::Game] {
            let wired = profile.encoder_policy(cable);
            let wireless = profile.encoder_policy(wifi);
            assert_eq!(wireless.initial_kbps, 12_000, "{profile}");
            assert!(wireless.initial_kbps < wired.initial_kbps, "{profile}");
            assert_eq!(wireless.max_fps, profile.fps(), "{profile}");
            if profile == Profile::Game {
                // Wi-Fi keeps the 80 Mbit/s ceiling and 60 fps. Only the cable
                // steps up to 120 fps and 120 Mbit/s.
                assert_eq!(wired.max_kbps, 120_000, "{profile}");
                assert_eq!(wireless.max_kbps, 80_000, "{profile}");
                assert_eq!(wired.max_fps, 120);
            } else {
                assert_eq!(wireless.max_kbps, wired.max_kbps, "{profile}");
                assert_eq!(wired.max_fps, profile.fps());
            }
            assert!(
                profile.transport_policy(wifi).send_window
                    < profile.transport_policy(cable).send_window,
                "{profile}"
            );
        }
        assert_eq!(Profile::Game.encoder_policy(wifi).vbv_frames, 1);
        assert_eq!(Profile::Work.encoder_policy(wifi).vbv_frames, 2);
        // A long path that is also Wi-Fi stays on the gentle start, and Work
        // still allows a larger burst than Game.
        let far = PathHint::new(false, Duration::from_millis(80)).with_wireless(true);
        assert_eq!(Profile::Work.encoder_policy(far).initial_kbps, 12_000);
        assert_eq!(Profile::Work.encoder_policy(far).vbv_frames, 2);
        assert_eq!(Profile::Game.encoder_policy(far).vbv_frames, 1);
        // A short wired Tailscale path is unchanged.
        let near = PathHint::new(false, Duration::from_millis(10));
        assert_eq!(Profile::Game.encoder_policy(near).initial_kbps, 30_000);
        assert_eq!(Profile::Game.encoder_policy(near).vbv_frames, 2);
        assert_eq!(Profile::Game.encoder_policy(near).max_fps, 60);
    }

    #[test]
    fn send_window_shrinks_when_bitrate_adapts_down_and_keeps_keyframe_headroom() {
        let rtt = Duration::from_millis(4);
        let full = Profile::Game.send_window_for(true, 80_000, rtt);
        let adapted = Profile::Game.send_window_for(true, 15_000, rtt);
        assert!(
            adapted < full,
            "adapted window ({adapted}) should shrink below full LAN window ({full})"
        );
        assert!(adapted >= 160 * 1024);
    }

    #[test]
    fn reorder_limits_for_path_adds_jitter_cushion_on_wifi_without_widening_clean_lan() {
        let game = Profile::Game.reorder_policy();
        let clean = game.limits_for_path(Duration::from_millis(2), Duration::from_millis(2));
        assert_eq!(clean, game.limits(Duration::from_millis(2)));
        assert_eq!(clean.0, Duration::from_millis(12));

        let wifi = game.limits_for_path(Duration::from_millis(8), Duration::from_millis(2));
        assert_eq!(wifi.0, Duration::from_millis(30));
        assert!(wifi.0 <= game.max_grace);
    }

    #[test]
    fn tailscale_game_at_28ms_uses_high_rtt_wan_single_frame_vbv_and_tight_window() {
        let tailscale = PathHint::new(false, Duration::from_millis(28));
        assert!(tailscale.is_high_rtt_wan());
        let enc = Profile::Game.encoder_policy(tailscale);
        assert_eq!(enc.initial_kbps, 12_000);
        assert_eq!(enc.vbv_frames, 1);
        let window = Profile::Game.send_window_for(false, 10_000, Duration::from_millis(33));
        assert!(
            window < 256 * 1024,
            "10 Mbit/s Tailscale Game send window ({window}) should stay below 256 KiB"
        );
        assert!(window >= 160 * 1024);
    }

    #[test]
    fn profile_arg_round_trips() {
        for profile in [Profile::Work, Profile::Game, Profile::Video] {
            assert_eq!(Profile::from_arg(profile.as_arg()), Some(profile));
            assert_eq!(profile.to_string(), profile.as_arg());
        }
    }

    #[test]
    fn fps_preference_arg_round_trips() {
        use clap::ValueEnum;
        for fps in [
            FpsPreference::Auto,
            FpsPreference::Fps60,
            FpsPreference::Fps120,
        ] {
            assert_eq!(
                FpsPreference::from_str(fps.as_arg(), true).unwrap(),
                fps
            );
            assert_eq!(fps.to_string(), fps.as_arg());
        }
        let json = serde_json::to_string(&FpsPreference::Fps60).unwrap();
        assert_eq!(json, "\"60\"");
        assert_eq!(
            serde_json::from_str::<FpsPreference>(&json).unwrap(),
            FpsPreference::Fps60
        );
    }
}
