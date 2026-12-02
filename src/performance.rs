//! Local performance measurements from the desktop viewer.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::settings;

const MAX_BYTES: u64 = 256 * 1024;

#[derive(Clone, Copy)]
pub struct Sample {
    pub received_fps: f64,
    pub video_mbit_per_sec: f64,
    pub rtt_ms: f64,
    pub frame_jitter_avg_ms: f64,
    pub frame_jitter_max_ms: f64,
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

    pub fn path(&self) -> &Path {
        &self.path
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
        fs::create_dir_all(self.path.parent().expect("log has a data directory"))?;
        let lock = self.lock_file()?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(()),
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        let round = |value: f64| (value * 10.0).round() / 10.0;
        let mut line = serde_json::to_vec(&serde_json::json!({
            "build": env!("COMPUTER_LINK_VERSION"),
            "received_fps": round(sample.received_fps),
            "video_mbit_per_sec": round(sample.video_mbit_per_sec),
            "rtt_ms": round(sample.rtt_ms),
            "frame_jitter_avg_ms": round(sample.frame_jitter_avg_ms),
            "frame_jitter_max_ms": round(sample.frame_jitter_max_ms),
        }))?;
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
    };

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
