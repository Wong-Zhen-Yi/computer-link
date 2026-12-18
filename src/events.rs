//! Typed event protocol between `cl` child processes and the launcher / MCP
//! server.
//!
//! When `COMPUTER_LINK_EVENTS=1` is set in the child's environment, emitters
//! write single-line `@cl-event <json>` records to `stderr`. Human log lines
//! stay purely cosmetic and never drive launcher or MCP state.

use std::io::Write;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::transfer::{Direction, FolderActivity};

/// Environment variable set by the launcher and MCP when spawning `cl` child
/// processes to enable typed event emission on `stderr`.
pub const ENV: &str = "COMPUTER_LINK_EVENTS";

const PREFIX: &str = "@cl-event ";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Microphone {
    Off,
    Starting,
    Live,
    Failed(String),
}

/// Structured event emitted by a `cl` subprocess (`connect`, `send`, `get`,
/// `sync`, or foreground `host`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ChildEvent {
    // --- Desktop viewer session ---
    SessionConnected {
        host: String,
        route: String,
        width: u32,
        height: u32,
        fps: u32,
        audio: bool,
    },
    SessionStats {
        fps: f64,
        mbit_per_sec: f64,
        rtt_ms: f64,
        summary: String,
    },
    SessionMuted(bool),
    SessionMicrophone(Microphone),
    SessionAudioUnavailable,
    SessionReconnecting,
    SessionRelayed,
    SessionLanUnavailable,
    SessionEnded {
        reason: String,
    },

    // --- File transfer & folder sync ---
    TransferSource {
        source: String,
    },
    FolderActivity(FolderActivity),
    TransferStarted {
        pull: bool,
        remote: String,
        route: String,
        destination: String,
        file: Option<String>,
        is_folder: bool,
        summary: String,
    },
    TransferFolderStarted {
        name: String,
    },
    TransferItemStarted {
        pull: bool,
        file: String,
        summary: String,
    },
    TransferProgress {
        pull: bool,
        file: String,
        percent: u8,
        done_bytes: u64,
        total_bytes: u64,
        speed_bytes_per_sec: u64,
        eta_secs: Option<u64>,
        summary: String,
    },
    TransferResuming {
        pull: bool,
        file: String,
        percent: Option<u8>,
        done_bytes: u64,
        total_bytes: u64,
        summary: String,
    },
    TransferVerifying {
        summary: String,
    },
    TransferCompleted {
        file: Option<String>,
        skipped: bool,
        summary: String,
    },
    TransferFailed {
        summary: String,
    },
    TransferReconnecting,

    // --- Folder sync ---
    SyncStarted {
        pull: bool,
        remote: String,
        route: String,
        destination: String,
        summary: String,
    },
    SyncStatus {
        in_sync: bool,
        watching: bool,
        summary: String,
    },
    SyncActivity {
        summary: String,
    },

    // --- Foreground host transfers (macOS) ---
    HostTransferProgress {
        direction: Direction,
        peer: String,
        file: String,
        folder: String,
        percent: u8,
        done_bytes: u64,
        total_bytes: u64,
        speed_bytes_per_sec: u64,
        eta_secs: Option<u64>,
    },
    HostTransferEnded {
        direction: Direction,
        peer: String,
        file: String,
    },
}

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os(ENV).is_some())
}

/// Formats `event` as one wire line (without trailing newline).
pub fn format_line(event: &ChildEvent) -> Option<String> {
    serde_json::to_string(event)
        .ok()
        .map(|json| format!("{PREFIX}{json}"))
}

/// Parses one line from child `stderr` if it carries a typed [`ChildEvent`].
pub fn parse_line(line: &str) -> Option<ChildEvent> {
    let json = line.strip_prefix(PREFIX)?;
    serde_json::from_str(json).ok()
}

/// Returns whether `line` is a structured event line (and should be hidden from
/// the human Activity log).
pub fn is_event_line(line: &str) -> bool {
    line.starts_with(PREFIX)
}

/// Emits `event` on `stderr` when `COMPUTER_LINK_EVENTS=1` is set.
pub fn emit(event: &ChildEvent) {
    if !enabled() {
        return;
    }
    if let Some(line) = format_line(event) {
        let mut err = std::io::stderr().lock();
        let _ = writeln!(err, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_child_events_across_wire_lines() {
        let events = [
            ChildEvent::SessionConnected {
                host: "desktop".into(),
                route: "Ethernet".into(),
                width: 1920,
                height: 1080,
                fps: 60,
                audio: true,
            },
            ChildEvent::SessionStats {
                fps: 60.0,
                mbit_per_sec: 12.4,
                rtt_ms: 8.5,
                summary: "60 fps, 12.4 Mbit/s, round trip 8.5 ms".into(),
            },
            ChildEvent::TransferProgress {
                pull: false,
                file: "movie.mkv".into(),
                percent: 42,
                done_bytes: 420_000_000,
                total_bytes: 1_000_000_000,
                speed_bytes_per_sec: 50_000_000,
                eta_secs: Some(12),
                summary: "sending movie.mkv: 42%".into(),
            },
            ChildEvent::HostTransferProgress {
                direction: Direction::Incoming,
                peer: "laptop".into(),
                file: "clip.mp4".into(),
                folder: "/Users/me/Downloads".into(),
                percent: 50,
                done_bytes: 500,
                total_bytes: 1000,
                speed_bytes_per_sec: 100,
                eta_secs: Some(5),
            },
            ChildEvent::HostTransferEnded {
                direction: Direction::Incoming,
                peer: "laptop".into(),
                file: "clip.mp4".into(),
            },
        ];

        for event in events {
            let line = format_line(&event).unwrap();
            assert!(is_event_line(&line));
            assert_eq!(parse_line(&line), Some(event));
        }
        assert!(!is_event_line("[2026-12-07 INFO] normal log line"));
        assert_eq!(parse_line("[2026-12-07 INFO] normal log line"), None);
    }
}
