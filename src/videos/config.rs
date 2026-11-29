//! Video settings, kept in `videos/config.json` in ORD's data directory.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HwAccel {
    #[default]
    None,
    Nvenc,
    Qsv,
    Vaapi,
    Amf,
    Videotoolbox,
}

pub const HW_ACCELS: &[&str] = &["none", "nvenc", "qsv", "vaapi", "amf", "videotoolbox"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    /// Explicit programs. Empty means the ones on `PATH`.
    pub ffmpeg_path: String,
    pub ffprobe_path: String,
    pub hw_accel: HwAccel,
    /// VA-API render node, Linux only.
    pub vaapi_device: String,
    pub max_transcodes: u32,
    /// Minutes between automatic library scans. 0 turns them off.
    pub scan_interval_minutes: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ffmpeg_path: String::new(),
            ffprobe_path: String::new(),
            hw_accel: HwAccel::None,
            vaapi_device: "/dev/dri/renderD128".into(),
            max_transcodes: 4,
            scan_interval_minutes: 60,
        }
    }
}

impl Config {
    fn sanitize(mut self) -> Self {
        self.max_transcodes = self.max_transcodes.clamp(1, 64);
        self.scan_interval_minutes = self.scan_interval_minutes.min(7 * 24 * 60);
        self
    }

    pub fn file(dir: &Path) -> PathBuf {
        dir.join("config.json")
    }

    /// Reads the file, writing the defaults when there is none.
    pub fn load(dir: &Path) -> Result<Self> {
        let file = Self::file(dir);
        match std::fs::read(&file) {
            Ok(bytes) => {
                let config: Self = serde_json::from_slice(&bytes)
                    .with_context(|| format!("could not read {}", file.display()))?;
                Ok(config.sanitize())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let config = Self::default();
                config.save(dir)?;
                Ok(config)
            }
            Err(e) => Err(e).with_context(|| format!("could not read {}", file.display())),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        crate::settings::atomic_write(&Self::file(dir), |file| {
            serde_json::to_writer_pretty(&mut *file, self)?;
            Ok(())
        })
    }

    /// Applies the fields present in a JSON patch from the settings page.
    pub fn patched(&self, patch: &serde_json::Value) -> Result<Self> {
        let mut merged = serde_json::to_value(self)?;
        if let (Some(target), Some(patch)) = (merged.as_object_mut(), patch.as_object()) {
            for key in [
                "ffmpegPath",
                "ffprobePath",
                "hwAccel",
                "vaapiDevice",
                "maxTranscodes",
                "scanIntervalMinutes",
            ] {
                if let Some(value) = patch.get(key) {
                    target.insert(key.into(), value.clone());
                }
            }
        }
        let config: Self =
            serde_json::from_value(merged).context("those settings are not valid")?;
        Ok(config.sanitize())
    }
}
