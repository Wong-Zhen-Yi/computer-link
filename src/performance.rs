//! Local performance measurements from the desktop viewer.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::proto::{self, Hello, Reply, Request};
use crate::settings::{self, Settings};
use crate::{client, net, tailnet};

const MAX_BYTES: u64 = 256 * 1024;
const BUILD: &str = env!("COMPUTER_LINK_VERSION");
const LOCK_ATTEMPTS: u32 = 25;
const LOCK_RETRY_WAIT: Duration = Duration::from_millis(10);
const REPORTER_QUEUE: usize = 16;

#[derive(clap::Subcommand)]
pub enum Command {
    /// Accept performance samples from your own Tailscale devices.
    Master,
    /// Forward new performance samples to a specific master over Tailscale.
    Forward {
        device: String,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
}

pub fn configure(command: Option<Command>) -> Result<()> {
    match command {
        Some(Command::Master) => {
            Settings::update(|settings| {
                settings.performance_master = true;
                settings.performance_destination = None;
                Ok(())
            })?;
            println!("This PC is the performance master. Keep Computer Link hosting enabled.");
        }
        Some(Command::Forward { device, port }) => {
            let (destination, node) =
                tokio::runtime::Runtime::new()?.block_on(client::resolve(&device, port))?;
            ensure!(
                !node.is_some_and(|node| node.is_self),
                "use `cl performance master` on the master itself"
            );
            Settings::update(|settings| {
                settings.performance_master = false;
                settings.performance_destination = Some(destination);
                Ok(())
            })?;
            println!("New viewer sessions will forward performance samples to {destination}.");
        }
        None => {}
    }
    println!("{}", Log::local()?.path.display());
    Ok(())
}

async fn forward_on(conn: &quinn::Connection, sample: Sample) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(3), async {
        let (mut send, mut recv) = conn.open_bi().await?;
        let stages = sample.stages;
        let details = sample.details.as_deref().cloned();
        proto::write_msg_with(
            &mut send,
            &Hello {
                version: proto::VERSION,
                request: Request::Performance {
                    build: BUILD.into(),
                    sample,
                },
            },
            &proto::performance_extensions(stages, details),
        )
        .await?;
        send.finish()?;
        ensure!(
            matches!(
                proto::read_msg::<Reply>(&mut recv).await?,
                Some(Reply::PerformanceSaved)
            ),
            "performance master did not accept the sample"
        );
        Ok(())
    })
    .await?
}

/// Non-blocking background reporter for viewer performance samples.
///
/// Decouples local JSONL persistence and Tailscale master forwarding from the
/// viewer's 5-second tick loop, and reuses one QUIC endpoint and connection
/// across forwarded samples instead of handshaking every five seconds.
pub struct PerformanceReporter {
    tx: mpsc::Sender<Sample>,
}

impl PerformanceReporter {
    pub fn start(log: Option<Log>, destination: Option<SocketAddr>) -> Self {
        let (tx, mut rx) = mpsc::channel::<Sample>(REPORTER_QUEUE);
        tokio::spawn(async move {
            let valid_dest = destination.filter(|d| tailnet::is_tailnet_ip(d.ip()));
            let mut endpoint: Option<quinn::Endpoint> = None;
            let mut conn: Option<quinn::Connection> = None;

            while let Some(sample) = rx.recv().await {
                if let Some(log) = log.clone() {
                    let local_sample = sample.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(e) = log.record(local_sample) {
                            log::debug!("could not save a performance sample: {e:#}");
                        }
                    })
                    .await;
                }
                if let Some(dest) = valid_dest {
                    let sent = if let Some(existing) = conn.as_ref()
                        && existing.close_reason().is_none()
                    {
                        forward_on(existing, sample.clone()).await.is_ok()
                    } else {
                        false
                    };
                    if !sent {
                        conn = None;
                        if endpoint.is_none() {
                            endpoint = net::client().ok();
                        }
                        if let Some(ep) = endpoint.as_ref()
                            && let Ok(Ok(fresh)) =
                                tokio::time::timeout(Duration::from_secs(3), client::open(ep, dest))
                                    .await
                        {
                            if forward_on(&fresh, sample).await.is_ok() {
                                conn = Some(fresh);
                            } else {
                                log::debug!("could not forward a performance sample");
                            }
                        } else {
                            log::debug!("could not reach performance master {dest}");
                        }
                    }
                }
            }
            if let Some(conn) = conn {
                conn.close(0u32.into(), b"session ended");
            }
        });
        Self { tx }
    }

    /// Enqueues a sample without blocking the caller. If the background worker
    /// is backed up, the sample is dropped rather than stalling the viewer.
    pub fn submit(&self, sample: Sample) {
        if self.tx.try_send(sample).is_err() {
            log::debug!("performance reporter queue full; dropped sample");
        }
    }
}

fn valid_context_str(value: &Option<String>) -> bool {
    value.as_ref().is_none_or(|s| {
        !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
    })
}

pub fn receive(build: &str, sample: Sample) -> Result<()> {
    ensure!(
        Settings::read()?.performance_master,
        "performance collection is disabled"
    );
    let (version, commit) = build
        .split_once(" (")
        .map_or((build, None), |(v, c)| (v, Some(c)));
    ensure!(
        version.len() <= 24
            && version.split('.').count() == 3
            && version
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            && commit.is_none_or(|c| c.len() == 8
                && c.ends_with(')')
                && c.as_bytes()[..7].iter().all(u8::is_ascii_hexdigit)),
        "invalid performance build"
    );
    let detail_floats = sample
        .details
        .as_deref()
        .map(|d| d.optional_floats())
        .into_iter()
        .flatten()
        .filter_map(|(_, v)| v);
    ensure!(
        [
            sample.received_fps,
            sample.video_mbit_per_sec,
            sample.rtt_ms,
            sample.frame_jitter_avg_ms,
            sample.frame_jitter_max_ms
        ]
        .into_iter()
        .chain(sample.stages.values().into_iter().flatten())
        .chain(detail_floats)
        .all(|number| (0.0..=1e9).contains(&number)),
        "invalid performance measurements"
    );
    if let Some(d) = sample.details.as_deref() {
        let c = &d.context;
        ensure!(
            valid_context_str(&c.profile)
                && valid_context_str(&c.route)
                && valid_context_str(&c.encoder)
                && valid_context_str(&c.decoder)
                && valid_context_str(&c.resolution)
                && valid_context_str(&c.viewer_os),
            "invalid performance context"
        );
    }
    Log::local()?.record_build(build, sample)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sample {
    pub received_fps: f64,
    pub video_mbit_per_sec: f64,
    pub rtt_ms: f64,
    pub frame_jitter_avg_ms: f64,
    pub frame_jitter_max_ms: f64,
    /// Not part of the sample's own encoding, which older builds expect to
    /// stay five numbers. Forwarding sends it as a `Hello` extension.
    #[serde(skip)]
    pub stages: Stages,
    /// Additive local latency percentiles, drop counts, audio health, and QUIC
    /// path telemetry. Boxed so `Request` and `UserEvent` stay compact, and
    /// omitted from the legacy 5-number postcard encoding.
    #[serde(skip)]
    pub details: Option<Box<TelemetryDetails>>,
}

/// Non-identifying technical context for stratifying performance logs without
/// recording wall-clock timestamps, session IDs, or peer/user identifiers.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContext {
    pub profile: Option<String>,
    pub route: Option<String>,
    pub encoder: Option<String>,
    pub decoder: Option<String>,
    pub resolution: Option<String>,
    pub viewer_os: Option<String>,
}

/// Viewer-observed drop and skip counters within one reporting window.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewerDrops {
    pub cancelled: u64,
    pub reorder_timeouts: u64,
    pub keyframe_jumps: u64,
    pub receiver_skips: u64,
    pub backlog_skips: u64,
    pub decode_drops: u64,
}

impl ViewerDrops {
    pub const NONE: Self = Self {
        cancelled: 0,
        reorder_timeouts: 0,
        keyframe_jumps: 0,
        receiver_skips: 0,
        backlog_skips: 0,
        decode_drops: 0,
    };

    pub fn any(self) -> bool {
        self != Self::NONE
    }
}

/// Viewer audio health counters within one reporting window.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTelemetry {
    pub plc_frames: u64,
    pub burst_trims: u64,
}

impl AudioTelemetry {
    pub const NONE: Self = Self {
        plc_frames: 0,
        burst_trims: 0,
    };

    pub fn any(self) -> bool {
        self != Self::NONE
    }
}

/// Viewer QUIC path metrics for one reporting window (packet counts are deltas).
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PathTelemetry {
    pub min_rtt_ms: Option<f64>,
    pub cwnd_kb: Option<f64>,
    pub lost_packets: u64,
    pub sent_packets: u64,
    pub congestion_events: u64,
}

/// Additive viewer latency tails, reorder stats, drop counts, audio health,
/// QUIC path metrics, and non-identifying session context. Every field defaults
/// to absent/zero so older callers and legacy tests keep the exact original
/// JSONL schema.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryDetails {
    pub stalled: bool,
    pub frame_jitter_p95_ms: Option<f64>,
    pub encode_p95_ms: Option<f64>,
    pub encode_max_ms: Option<f64>,
    pub host_queue_p95_ms: Option<f64>,
    pub host_queue_max_ms: Option<f64>,
    pub transfer_p95_ms: Option<f64>,
    pub reorder_avg_ms: Option<f64>,
    pub reorder_p95_ms: Option<f64>,
    pub reorder_max_ms: Option<f64>,
    pub decode_p95_ms: Option<f64>,
    pub drops: ViewerDrops,
    pub audio: AudioTelemetry,
    pub path: PathTelemetry,
    #[serde(default)]
    pub context: SessionContext,
}

impl TelemetryDetails {
    fn optional_floats(&self) -> [(&'static str, Option<f64>); 12] {
        [
            ("frame_jitter_p95_ms", self.frame_jitter_p95_ms),
            ("encode_p95_ms", self.encode_p95_ms),
            ("encode_max_ms", self.encode_max_ms),
            ("host_queue_p95_ms", self.host_queue_p95_ms),
            ("host_queue_max_ms", self.host_queue_max_ms),
            ("transfer_p95_ms", self.transfer_p95_ms),
            ("reorder_avg_ms", self.reorder_avg_ms),
            ("reorder_p95_ms", self.reorder_p95_ms),
            ("reorder_max_ms", self.reorder_max_ms),
            ("decode_p95_ms", self.decode_p95_ms),
            ("min_rtt_ms", self.path.min_rtt_ms),
            ("cwnd_kb", self.path.cwnd_kb),
        ]
    }
}

/// Where each frame's time went, averaged over a sample. A stage is `None`
/// when nothing measured it: the host stages need a host that sends
/// `HostTimings`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Stages {
    /// Screen capture until the host's encoder handed the frame over.
    pub encode_ms: Option<f64>,
    /// Encoder output until the host wrote the frame to the network.
    pub host_queue_ms: Option<f64>,
    /// Time for a frame's bytes to arrive once its header had.
    pub transfer_avg_ms: Option<f64>,
    pub transfer_max_ms: Option<f64>,
    /// Handing the frame to the decoder until the picture reached the sink.
    pub decode_avg_ms: Option<f64>,
    pub decode_max_ms: Option<f64>,
}

#[cfg(test)]
impl Stages {
    pub const NONE: Self = Self {
        encode_ms: None,
        host_queue_ms: None,
        transfer_avg_ms: None,
        transfer_max_ms: None,
        decode_avg_ms: None,
        decode_max_ms: None,
    };
}

impl Stages {
    /// Every stage time with its `performance.jsonl` key.
    fn named(&self) -> [(&'static str, Option<f64>); 6] {
        [
            ("encode_ms", self.encode_ms),
            ("host_queue_ms", self.host_queue_ms),
            ("transfer_avg_ms", self.transfer_avg_ms),
            ("transfer_max_ms", self.transfer_max_ms),
            ("decode_avg_ms", self.decode_avg_ms),
            ("decode_max_ms", self.decode_max_ms),
        ]
    }

    fn values(&self) -> [Option<f64>; 6] {
        self.named().map(|(_, value)| value)
    }
}

impl Sample {
    /// Formats the human-readable 5-second session log line.
    pub fn describe(&self) -> String {
        let fallback = TelemetryDetails::default();
        let d = self.details.as_deref().unwrap_or(&fallback);
        let mut line = if d.stalled {
            format!(
                "{:.0} fps, {:.1} Mbit/s, round trip {:.1} ms, stalled (no video frames)",
                self.received_fps, self.video_mbit_per_sec, self.rtt_ms,
            )
        } else if let Some(p95) = d.frame_jitter_p95_ms {
            format!(
                "{:.0} fps, {:.1} Mbit/s, round trip {:.1} ms, frame jitter avg {:.1} ms / p95 {p95:.1} ms / max {:.1} ms",
                self.received_fps,
                self.video_mbit_per_sec,
                self.rtt_ms,
                self.frame_jitter_avg_ms,
                self.frame_jitter_max_ms,
            )
        } else {
            format!(
                "{:.0} fps, {:.1} Mbit/s, round trip {:.1} ms, frame jitter avg {:.1} ms / max {:.1} ms",
                self.received_fps,
                self.video_mbit_per_sec,
                self.rtt_ms,
                self.frame_jitter_avg_ms,
                self.frame_jitter_max_ms,
            )
        };
        let s = &self.stages;
        if let Some(ms) = s.encode_ms {
            if let (Some(p95), Some(max)) = (d.encode_p95_ms, d.encode_max_ms) {
                line += &format!(", encode {ms:.1} ms / p95 {p95:.1} ms / max {max:.1} ms");
            } else {
                line += &format!(", encode {ms:.1} ms");
            }
        }
        if let Some(ms) = s.host_queue_ms {
            if let (Some(p95), Some(max)) = (d.host_queue_p95_ms, d.host_queue_max_ms) {
                line += &format!(", host queue {ms:.1} ms / p95 {p95:.1} ms / max {max:.1} ms");
            } else {
                line += &format!(", host queue {ms:.1} ms");
            }
        }
        if let (Some(avg), Some(max)) = (s.transfer_avg_ms, s.transfer_max_ms) {
            if let Some(p95) = d.transfer_p95_ms {
                line += &format!(", transfer {avg:.1} ms / p95 {p95:.1} ms / max {max:.1} ms");
            } else {
                line += &format!(", transfer {avg:.1} ms / max {max:.1} ms");
            }
        }
        if let (Some(avg), Some(p95), Some(max)) =
            (d.reorder_avg_ms, d.reorder_p95_ms, d.reorder_max_ms)
            && max >= 0.05
        {
            line += &format!(", reorder {avg:.1} ms / p95 {p95:.1} ms / max {max:.1} ms");
        }
        if let (Some(avg), Some(max)) = (s.decode_avg_ms, s.decode_max_ms) {
            if let Some(p95) = d.decode_p95_ms {
                line += &format!(", decode {avg:.1} ms / p95 {p95:.1} ms / max {max:.1} ms");
            } else {
                line += &format!(", decode {avg:.1} ms / max {max:.1} ms");
            }
        }
        if d.drops.any() {
            let dr = d.drops;
            line += &format!(
                ", drops cancel={} timeout={} keyjump={} skip={} backlog={} decode={}",
                dr.cancelled,
                dr.reorder_timeouts,
                dr.keyframe_jumps,
                dr.receiver_skips,
                dr.backlog_skips,
                dr.decode_drops,
            );
        }
        if d.audio.any() {
            line += &format!(
                ", audio plc={} trim={}",
                d.audio.plc_frames, d.audio.burst_trims
            );
        }
        if d.path.lost_packets > 0 || d.path.congestion_events > 0 {
            line += &format!(
                ", quic loss={}/{} cong={}",
                d.path.lost_packets, d.path.sent_packets, d.path.congestion_events
            );
        }
        line
    }
}

#[derive(Clone)]
pub struct Log {
    path: PathBuf,
}

impl Log {
    pub fn local() -> Result<Self> {
        Ok(Self {
            path: settings::data_dir()?.join("performance.jsonl"),
        })
    }

    // The lock stays in place during rotation so it can coordinate all viewers.
    fn lock_file(&self) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(self.path.with_extension("lock"))
    }

    pub fn record(&self, sample: Sample) -> Result<()> {
        self.record_build(BUILD, sample)
    }

    fn record_build(&self, build: &str, sample: Sample) -> Result<()> {
        let dir = self.path.parent().expect("log has a data directory");
        settings::ensure_private_dir(dir)?;
        let lock = self.lock_file()?;
        let mut locked = false;
        for attempt in 0..LOCK_ATTEMPTS {
            match lock.try_lock() {
                Ok(()) => {
                    locked = true;
                    break;
                }
                Err(TryLockError::WouldBlock) if attempt + 1 < LOCK_ATTEMPTS => {
                    std::thread::sleep(LOCK_RETRY_WAIT);
                }
                Err(TryLockError::WouldBlock) => bail!("performance log is busy"),
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
        ensure!(locked, "performance log is busy");
        let round = |value: f64| (value * 10.0).round() / 10.0;
        let mut record = serde_json::json!({
            "build": build,
            "received_fps": round(sample.received_fps),
            "video_mbit_per_sec": round(sample.video_mbit_per_sec),
            "rtt_ms": round(sample.rtt_ms),
            "frame_jitter_avg_ms": round(sample.frame_jitter_avg_ms),
            "frame_jitter_max_ms": round(sample.frame_jitter_max_ms),
        });
        for (key, value) in sample.stages.named() {
            if let Some(value) = value {
                record[key] = round(value).into();
            }
        }
        if let Some(details) = sample.details.as_deref() {
            for (key, value) in [
                ("profile", details.context.profile.as_deref()),
                ("route", details.context.route.as_deref()),
                ("encoder", details.context.encoder.as_deref()),
                ("decoder", details.context.decoder.as_deref()),
                ("resolution", details.context.resolution.as_deref()),
                ("viewer_os", details.context.viewer_os.as_deref()),
            ] {
                if let Some(value) = value {
                    record[key] = value.into();
                }
            }
            for (key, value) in details.optional_floats() {
                if let Some(value) = value {
                    record[key] = round(value).into();
                }
            }
            for (key, count) in [
                ("drops_cancelled", details.drops.cancelled),
                ("drops_reorder_timeout", details.drops.reorder_timeouts),
                ("drops_keyframe_jump", details.drops.keyframe_jumps),
                ("drops_receiver_skip", details.drops.receiver_skips),
                ("drops_backlog_skip", details.drops.backlog_skips),
                ("drops_decode", details.drops.decode_drops),
                ("audio_plc_frames", details.audio.plc_frames),
                ("audio_burst_trims", details.audio.burst_trims),
                ("quic_lost_packets", details.path.lost_packets),
                ("quic_sent_packets", details.path.sent_packets),
                ("quic_congestion_events", details.path.congestion_events),
            ] {
                if count > 0 {
                    record[key] = count.into();
                }
            }
        }
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');

        let mut file = match OpenOptions::new().read(true).write(true).open(&self.path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Some(dir) = self.path.parent() {
                    settings::ensure_private_dir(dir)?;
                }
                settings::atomic_write(&self.path, |out| {
                    out.write_all(&line)?;
                    Ok(())
                })?;
                return settings::ensure_private_file(&self.path);
            }
            Err(e) => return Err(e.into()),
        };
        let bytes = file.seek(SeekFrom::End(0))?;
        if bytes + line.len() as u64 <= MAX_BYTES {
            if let Err(e) = file.write_all(&line) {
                let _ = file.set_len(bytes);
                return Err(e.into());
            }
            return settings::ensure_private_file(&self.path);
        }

        // Keep the newest half and start at a complete line.
        let retain = MAX_BYTES / 2;
        file.seek(SeekFrom::Start(bytes - retain))?;
        let mut recent = Vec::with_capacity(retain as usize);
        file.take(retain).read_to_end(&mut recent)?;
        let start = recent
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(recent.len(), |i| i + 1);
        settings::atomic_write(&self.path, |out| {
            out.write_all(&recent[start..])?;
            out.write_all(&line)?;
            Ok(())
        })?;
        settings::ensure_private_file(&self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const SAMPLE: Sample = Sample {
        received_fps: 60.0,
        video_mbit_per_sec: 12.0,
        rtt_ms: 9.04,
        frame_jitter_avg_ms: 1.0,
        frame_jitter_max_ms: 3.0,
        stages: Stages::NONE,
        details: None,
    };

    const STAGES: Stages = Stages {
        encode_ms: Some(4.81),
        host_queue_ms: Some(0.24),
        transfer_avg_ms: Some(1.23),
        transfer_max_ms: Some(7.71),
        decode_avg_ms: Some(1.62),
        decode_max_ms: Some(2.34),
    };

    #[test]
    fn records_stage_times_when_the_session_measured_them() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log {
            path: dir.path().join("performance.jsonl"),
        };
        log.record(Sample {
            stages: STAGES,
            ..SAMPLE
        })
        .unwrap();
        let line: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&log.path).unwrap()).unwrap();
        assert_eq!(line["encode_ms"], 4.8);
        assert_eq!(line["host_queue_ms"], 0.2);
        assert_eq!(line["transfer_avg_ms"], 1.2);
        assert_eq!(line["transfer_max_ms"], 7.7);
        assert_eq!(line["decode_avg_ms"], 1.6);
        assert_eq!(line["decode_max_ms"], 2.3);
        assert_eq!(line["rtt_ms"], 9.0);
    }

    #[test]
    fn describes_a_sample_for_the_session_log() {
        assert_eq!(
            SAMPLE.describe(),
            "60 fps, 12.0 Mbit/s, round trip 9.0 ms, frame jitter avg 1.0 ms / max 3.0 ms"
        );
        // A host that sends no timings leaves out the host stages only.
        let viewer_only = Stages {
            encode_ms: None,
            host_queue_ms: None,
            ..STAGES
        };
        assert_eq!(
            Sample {
                stages: viewer_only,
                ..SAMPLE
            }
            .describe(),
            "60 fps, 12.0 Mbit/s, round trip 9.0 ms, frame jitter avg 1.0 ms / max 3.0 ms, \
             transfer 1.2 ms / max 7.7 ms, decode 1.6 ms / max 2.3 ms"
        );
        assert_eq!(
            Sample {
                stages: STAGES,
                ..SAMPLE
            }
            .describe(),
            "60 fps, 12.0 Mbit/s, round trip 9.0 ms, frame jitter avg 1.0 ms / max 3.0 ms, \
             encode 4.8 ms, host queue 0.2 ms, transfer 1.2 ms / max 7.7 ms, decode 1.6 ms / max 2.3 ms"
        );
    }

    #[test]
    fn creates_log_automatically_with_only_performance_fields() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log {
            path: dir.path().join("data").join("performance.jsonl"),
        };
        log.record(SAMPLE).unwrap();
        let data = fs::read_to_string(&log.path).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&data).unwrap(),
            serde_json::json!({
                "build": env!("COMPUTER_LINK_VERSION"),
                "received_fps": 60.0,
                "video_mbit_per_sec": 12.0,
                "rtt_ms": 9.0,
                "frame_jitter_avg_ms": 1.0,
                "frame_jitter_max_ms": 3.0,
            })
        );

        fs::remove_file(&log.path).unwrap();
        log.record(SAMPLE).unwrap();
        assert_eq!(fs::read_to_string(&log.path).unwrap(), data);
    }

    #[test]
    fn retains_recent_complete_records_when_log_fills() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log {
            path: dir.path().join("performance.jsonl"),
        };
        log.record(SAMPLE).unwrap();
        let line = fs::read_to_string(&log.path).unwrap();
        assert!(!(MAX_BYTES / 2).is_multiple_of(line.len() as u64));
        let full = line.repeat(MAX_BYTES as usize / line.len());
        fs::write(&log.path, full).unwrap();

        log.record(Sample {
            received_fps: 30.0,
            ..SAMPLE
        })
        .unwrap();
        let data = fs::read_to_string(&log.path).unwrap();
        assert!(data.len() as u64 <= MAX_BYTES);
        let mut records = data.lines();
        assert_eq!(records.next(), Some(line.trim_end()));
        let last: serde_json::Value = serde_json::from_str(records.last().unwrap()).unwrap();
        assert_eq!(last["received_fps"], 30.0);
    }

    #[test]
    fn records_additive_latency_percentiles_drops_audio_and_quic_fields() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log {
            path: dir.path().join("performance.jsonl"),
        };
        let sample = Sample {
            stages: STAGES,
            details: Some(Box::new(TelemetryDetails {
                stalled: false,
                frame_jitter_p95_ms: Some(2.44),
                encode_p95_ms: Some(5.26),
                encode_max_ms: Some(6.11),
                host_queue_p95_ms: Some(0.84),
                host_queue_max_ms: Some(1.12),
                transfer_p95_ms: Some(3.91),
                reorder_avg_ms: Some(0.41),
                reorder_p95_ms: Some(2.15),
                reorder_max_ms: Some(14.32),
                decode_p95_ms: Some(2.19),
                drops: ViewerDrops {
                    cancelled: 1,
                    reorder_timeouts: 2,
                    keyframe_jumps: 1,
                    receiver_skips: 3,
                    backlog_skips: 1,
                    decode_drops: 2,
                },
                audio: AudioTelemetry {
                    plc_frames: 4,
                    burst_trims: 1,
                },
                path: PathTelemetry {
                    min_rtt_ms: Some(7.54),
                    cwnd_kb: Some(128.0),
                    lost_packets: 5,
                    sent_packets: 500,
                    congestion_events: 2,
                },
                context: SessionContext {
                    profile: Some("game".into()),
                    route: Some("Ethernet".into()),
                    encoder: Some("nvh264enc".into()),
                    decoder: Some("nvh264dec".into()),
                    resolution: Some("1920x1080".into()),
                    viewer_os: Some("linux".into()),
                },
            })),
            ..SAMPLE
        };
        log.record(sample.clone()).unwrap();
        let line: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&log.path).unwrap()).unwrap();
        assert_eq!(line["profile"], "game");
        assert_eq!(line["route"], "Ethernet");
        assert_eq!(line["encoder"], "nvh264enc");
        assert_eq!(line["decoder"], "nvh264dec");
        assert_eq!(line["resolution"], "1920x1080");
        assert_eq!(line["viewer_os"], "linux");
        assert_eq!(line["frame_jitter_p95_ms"], 2.4);
        assert_eq!(line["encode_p95_ms"], 5.3);
        assert_eq!(line["reorder_max_ms"], 14.3);
        assert_eq!(line["decode_p95_ms"], 2.2);
        assert_eq!(line["drops_cancelled"], 1);
        assert_eq!(line["drops_reorder_timeout"], 2);
        assert_eq!(line["drops_decode"], 2);
        assert_eq!(line["audio_plc_frames"], 4);
        assert_eq!(line["audio_burst_trims"], 1);
        assert_eq!(line["min_rtt_ms"], 7.5);
        assert_eq!(line["cwnd_kb"], 128.0);
        assert_eq!(line["quic_lost_packets"], 5);
        assert_eq!(line["quic_congestion_events"], 2);

        let desc = sample.describe();
        assert!(desc.starts_with("60 fps, 12.0 Mbit/s, round trip 9.0 ms"));
        assert!(desc.contains("p95 2.4 ms"));
        assert!(desc.contains("reorder 0.4 ms / p95 2.1 ms / max 14.3 ms"));
        assert!(desc.contains("drops cancel=1 timeout=2 keyjump=1 skip=3 backlog=1 decode=2"));
        assert!(desc.contains("audio plc=4 trim=1"));
        assert!(desc.contains("quic loss=5/500 cong=2"));
    }

    #[test]
    fn retries_lock_contention_instead_of_dropping_samples() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log {
            path: dir.path().join("performance.jsonl"),
        };
        let lock = log.lock_file().unwrap();
        lock.lock().unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            drop(lock);
        });
        log.record(SAMPLE.clone()).unwrap();
        releaser.join().unwrap();
        let data = fs::read_to_string(&log.path).unwrap();
        assert_eq!(data.lines().count(), 1);
    }
}
