//! Local performance measurements from the desktop viewer.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::proto::{self, Hello, Reply, Request};
use crate::settings::{self, Settings};
use crate::{client, net, tailnet};

const MAX_BYTES: u64 = 256 * 1024;
const BUILD: &str = env!("COMPUTER_LINK_VERSION");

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

pub async fn forward(destination: SocketAddr, sample: Sample) -> Result<()> {
    ensure!(
        tailnet::is_tailnet_ip(destination.ip()),
        "performance master must be on Tailscale"
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        let endpoint = net::client()?;
        let conn = client::open(&endpoint, destination).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        proto::write_msg_with(
            &mut send,
            &Hello {
                version: proto::VERSION,
                request: Request::Performance {
                    build: BUILD.into(),
                    sample,
                },
            },
            &proto::performance_extensions(sample.stages),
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
        .all(|number| (0.0..=1e9).contains(&number)),
        "invalid performance measurements"
    );
    Log::local()?.record_build(build, sample)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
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
    /// The session log line. The launcher reads the fps, Mbit/s and round
    /// trip parts from it (`gui::interpret_session`), so keep those first.
    pub fn describe(&self) -> String {
        let mut line = format!(
            "{:.0} fps, {:.1} Mbit/s, round trip {:.1} ms, frame jitter avg {:.1} ms / max {:.1} ms",
            self.received_fps,
            self.video_mbit_per_sec,
            self.rtt_ms,
            self.frame_jitter_avg_ms,
            self.frame_jitter_max_ms,
        );
        let s = &self.stages;
        if let Some(ms) = s.encode_ms {
            line += &format!(", encode {ms:.1} ms");
        }
        if let Some(ms) = s.host_queue_ms {
            line += &format!(", host queue {ms:.1} ms");
        }
        if let (Some(avg), Some(max)) = (s.transfer_avg_ms, s.transfer_max_ms) {
            line += &format!(", transfer {avg:.1} ms / max {max:.1} ms");
        }
        if let (Some(avg), Some(max)) = (s.decode_avg_ms, s.decode_max_ms) {
            line += &format!(", decode {avg:.1} ms / max {max:.1} ms");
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
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path.with_extension("lock"))
    }

    pub fn record(&self, sample: Sample) -> Result<()> {
        self.record_build(BUILD, sample)
    }

    fn record_build(&self, build: &str, sample: Sample) -> Result<()> {
        fs::create_dir_all(self.path.parent().expect("log has a data directory"))?;
        let lock = self.lock_file()?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => bail!("performance log is busy"),
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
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
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');

        let mut file = match OpenOptions::new().read(true).write(true).open(&self.path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return settings::atomic_write(&self.path, |out| {
                    out.write_all(&line)?;
                    Ok(())
                });
            }
            Err(e) => return Err(e.into()),
        };
        let bytes = file.seek(SeekFrom::End(0))?;
        if bytes + line.len() as u64 <= MAX_BYTES {
            if let Err(e) = file.write_all(&line) {
                let _ = file.set_len(bytes);
                return Err(e.into());
            }
            return Ok(());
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
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: Sample = Sample {
        received_fps: 60.0,
        video_mbit_per_sec: 12.0,
        rtt_ms: 9.04,
        frame_jitter_avg_ms: 1.0,
        frame_jitter_max_ms: 3.0,
        stages: Stages::NONE,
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
}
