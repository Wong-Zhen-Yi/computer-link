//! Messages exchanged between client and host over QUIC.
//!
//! Streams, all opened per connection:
//! - control (bidirectional, client opens): `Hello` then `Reply`, then
//!   `ClientControl` messages.
//! - video (unidirectional, host opens): `VideoHeader` + H.264 access unit,
//!   repeated.
//! - input (unidirectional, client opens): `Input` messages.
//! - files (bidirectional, client opens one per file): `Upload`, the file's
//!   bytes, then `UploadReply` from the host.
//!
//! Audio travels as QUIC datagrams: an 8-byte timestamp followed by one Opus
//! packet.

use std::net::Ipv4Addr;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use winit::keyboard::KeyCode;

use crate::profile::Profile;

/// Desktop protocol version. New library requests use appended variants.
pub const VERSION: u32 = 1;
pub const ALPN: &[u8] = b"ord/1";
pub const DEFAULT_PORT: u16 = 47820;
const MAX_MESSAGE: usize = 64 * 1024;
/// Generous upper bound for one encoded frame (a 4K keyframe is far smaller).
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    pub request: Request,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    /// Ask whether the host is running and free, then disconnect.
    Probe,
    Session {
        profile: Profile,
    },
    Library(LibraryRequest),
    /// Replaced by `LanPair`. Kept so later variants keep their wire tags.
    EthernetPair,
    /// Redeems a `LanPair` ticket on the direct LAN connection.
    LanSession {
        profile: Profile,
        ticket: LanTicket,
    },
    /// Asks, over Tailscale, for a ticket to start a session on the LAN.
    LanPair,
    /// Opens a connection for sending files to the host (see `Upload`).
    Files,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Info(HostInfo),
    Accepted(Session),
    Refused(String),
    Library(LibraryReply),
    /// Replaced by `LanPair`. Kept so later variants keep their wire tags.
    EthernetPair(EthernetPair),
    LanPair(LanPair),
    /// Accepts a `Files` connection: the host's name and where files are saved.
    Files {
        host: String,
        folder: String,
    },
}

pub type LanTicket = [u8; 32];

#[derive(Debug, Serialize, Deserialize)]
pub struct EthernetPair {
    pub ip: Ipv4Addr,
    pub certificate: Vec<u8>,
    pub ticket: LanTicket,
}

/// The host's LAN addresses and certificate, and a single-use ticket.
#[derive(Debug, Serialize, Deserialize)]
pub struct LanPair {
    pub addresses: Vec<Ipv4Addr>,
    pub certificate: Vec<u8>,
    pub ticket: LanTicket,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaPath {
    pub library: u64,
    pub parts: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum LibraryRequest {
    Roots,
    Browse {
        path: MediaPath,
        after: Option<String>,
    },
    Open {
        path: MediaPath,
        start_ms: Option<u64>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum LibraryReply {
    Roots(Vec<LibraryRoot>),
    Entries {
        entries: Vec<MediaEntry>,
        more: bool,
    },
    Original {
        bytes: u64,
    },
    Transcoded {
        duration_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryRoot {
    pub id: u64,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaEntry {
    pub name: String,
    pub directory: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileRead {
    pub offset: u64,
    pub bytes: u32,
}

pub const FILE_CHUNK: u32 = 512 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostInfo {
    pub name: String,
    pub os: String,
    pub busy: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub host: HostInfo,
    pub profile: Profile,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub encoder: String,
    pub audio: bool,
}

/// Starts each file stream: a bidirectional stream the client opens on a
/// `Files` or desktop session connection. Exactly `bytes` raw bytes follow,
/// then the client finishes the stream and the host answers `UploadReply`.
#[derive(Debug, Serialize, Deserialize)]
pub struct Upload {
    pub name: String,
    pub bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum UploadReply {
    /// Saved under this name, which differs when a file already had the name.
    Saved {
        name: String,
    },
    Failed(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ClientControl {
    RequestKeyframe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum Input {
    /// Pointer position as a fraction of the host screen, 0.0 to 1.0.
    MouseAbs {
        x: f32,
        y: f32,
    },
    /// Pointer movement in host pixels, used while the mouse is captured.
    MouseRel {
        dx: i32,
        dy: i32,
    },
    Button {
        button: MouseButton,
        down: bool,
    },
    /// Wheel movement in notches. Positive `dy` scrolls down, positive `dx` right.
    Scroll {
        dx: i32,
        dy: i32,
    },
    /// A physical key, so games and keyboard layouts behave like a local keyboard.
    Key {
        code: KeyCode,
        down: bool,
    },
    /// Release everything held, e.g. when the client window loses focus.
    ReleaseAll,
}

pub struct VideoHeader {
    pub len: u32,
    /// Microseconds on the host's session clock when the frame left the encoder.
    pub timestamp_us: u64,
    pub keyframe: bool,
}

impl VideoHeader {
    pub const SIZE: usize = 13;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.len.to_le_bytes());
        b[4..12].copy_from_slice(&self.timestamp_us.to_le_bytes());
        b[12] = self.keyframe as u8;
        b
    }

    pub fn decode(b: &[u8; Self::SIZE]) -> Self {
        Self {
            len: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            timestamp_us: u64::from_le_bytes(b[4..12].try_into().unwrap()),
            keyframe: b[12] & 1 != 0,
        }
    }
}

pub fn encode_audio(timestamp_us: u64, opus: &[u8]) -> bytes::Bytes {
    let mut b = Vec::with_capacity(8 + opus.len());
    b.extend_from_slice(&timestamp_us.to_le_bytes());
    b.extend_from_slice(opus);
    b.into()
}

pub fn decode_audio(b: &[u8]) -> Option<(u64, &[u8])> {
    let ts = u64::from_le_bytes(b.get(..8)?.try_into().ok()?);
    Some((ts, &b[8..]))
}

pub async fn write_msg<T: Serialize>(send: &mut quinn::SendStream, msg: &T) -> Result<()> {
    let body = postcard::to_stdvec(msg)?;
    if body.len() > MAX_MESSAGE {
        bail!("message too large ({} bytes)", body.len());
    }
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&body);
    send.write_all(&buf).await?;
    Ok(())
}

/// Reads one message. Returns `None` when the peer closed the stream cleanly.
pub async fn read_msg<T: DeserializeOwned>(recv: &mut quinn::RecvStream) -> Result<Option<T>> {
    let mut len = [0u8; 4];
    match recv.read_exact(&mut len).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_MESSAGE {
        bail!("message too large ({len} bytes)");
    }
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body).await?;
    Ok(Some(
        postcard::from_bytes(&body).context("malformed message")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_profile_wire_values_are_unchanged() {
        for (value, profile) in [Profile::Work, Profile::Game, Profile::Video]
            .into_iter()
            .enumerate()
        {
            let hello = Hello {
                version: VERSION,
                request: Request::Session { profile },
            };
            assert_eq!(postcard::to_stdvec(&hello).unwrap(), [1, 1, value as u8]);
        }
        let hello = Hello {
            version: VERSION,
            request: Request::Library(LibraryRequest::Roots),
        };
        assert_eq!(postcard::to_stdvec(&hello).unwrap(), [1, 2, 0]);
        let hello = Hello {
            version: VERSION,
            request: Request::Files,
        };
        assert_eq!(postcard::to_stdvec(&hello).unwrap(), [1, 6]);
        assert_eq!(Profile::Work.client_request(), Profile::Game);
        assert_eq!(Profile::Game.client_request(), Profile::Game);
        for profile in [Profile::Work, Profile::Game] {
            assert_eq!(profile.fps(), 60);
            assert_eq!(profile.bitrate_kbps(), 30_000);
            assert_eq!(profile.audio_bitrate(), 128_000);
            assert_eq!(profile.max_send_age_ms(), 80);
            assert_eq!(profile.playout_delay_ms(), 0);
        }
    }

    #[test]
    fn video_header_roundtrip() {
        let h = VideoHeader {
            len: 123_456,
            timestamp_us: 9_876_543_210,
            keyframe: true,
        };
        let d = VideoHeader::decode(&h.encode());
        assert_eq!(
            (d.len, d.timestamp_us, d.keyframe),
            (123_456, 9_876_543_210, true)
        );
    }

    #[test]
    fn audio_roundtrip() {
        let b = encode_audio(42, &[1, 2, 3]);
        assert_eq!(decode_audio(&b), Some((42, &[1u8, 2, 3][..])));
        assert_eq!(decode_audio(&[1, 2]), None);
    }

    #[test]
    fn input_roundtrip() {
        let msg = Input::Key {
            code: KeyCode::KeyW,
            down: true,
        };
        let bytes = postcard::to_stdvec(&msg).unwrap();
        match postcard::from_bytes::<Input>(&bytes).unwrap() {
            Input::Key { code, down } => assert!(code == KeyCode::KeyW && down),
            other => panic!("unexpected {other:?}"),
        }
    }
}
