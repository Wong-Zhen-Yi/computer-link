use serde::{Deserialize, Serialize};

/// What the session is for. The client picks it; the host tunes the encoder
/// and the client tunes playback to match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum Profile {
    /// Sharp text and modest bandwidth.
    Work,
    /// Lowest delay and a captured mouse.
    Game,
    /// Smooth playback: frames are held briefly so they show at an even pace.
    Video,
}

impl Profile {
    pub fn fps(self) -> u32 {
        match self {
            Profile::Work => 30,
            Profile::Game | Profile::Video => 60,
        }
    }

    pub fn bitrate_kbps(self) -> u32 {
        match self {
            Profile::Work => 12_000,
            Profile::Game => 30_000,
            Profile::Video => 20_000,
        }
    }

    /// A frame older than this when it reaches the network is dropped, and the
    /// encoder is asked for a fresh keyframe, so delay can't pile up.
    pub fn max_send_age_ms(self) -> u64 {
        match self {
            Profile::Game => 80,
            Profile::Work => 250,
            Profile::Video => 400,
        }
    }

    /// Extra delay the client adds so jittery frames still play evenly.
    /// Zero means show each frame as soon as it is decoded.
    pub fn playout_delay_ms(self) -> u64 {
        match self {
            Profile::Video => 120,
            Profile::Work | Profile::Game => 0,
        }
    }

    pub fn audio_bitrate(self) -> u32 {
        match self {
            Profile::Work => 64_000,
            Profile::Game | Profile::Video => 128_000,
        }
    }

    pub fn captures_mouse(self) -> bool {
        self == Profile::Game
    }
}

impl std::fmt::Display for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Profile::Work => "work",
            Profile::Game => "game",
            Profile::Video => "video",
        })
    }
}
