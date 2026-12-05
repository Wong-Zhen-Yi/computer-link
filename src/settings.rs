//! Persistent settings shared by the launcher, installer and host.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::proto::DEFAULT_PORT;

pub const APP_ID: &str = "computer-link";
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub port: u16,
    pub encoder: String,
    pub autostart: bool,
    /// Where files sent to this computer are saved. `None` means Downloads.
    pub received: Option<PathBuf>,
    pub performance_master: bool,
    pub performance_destination: Option<SocketAddr>,
    /// Keep plain-text clipboard synced across your online hosting devices in
    /// the background, even when the launcher is closed.
    pub clipboard_sync: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            encoder: String::new(),
            autostart: true,
            received: None,
            performance_master: false,
            performance_destination: None,
            clipboard_sync: true,
        }
    }
}

pub fn data_dir() -> Result<PathBuf> {
    eframe::storage_dir(APP_ID).context("could not find Computer Link's user data directory")
}

impl Settings {
    pub fn read() -> Result<Self> {
        let dir = data_dir()?;
        match fs::read(dir.join("host.json")) {
            Ok(bytes) => {
                let settings: Self = serde_json::from_slice(&bytes)
                    .context("invalid Computer Link host settings")?;
                ensure!(
                    settings.port != 0,
                    "the configured host port must be at least 1"
                );
                Ok(settings)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut settings = Self::default();
                if let Ok(bytes) = fs::read(dir.join("app.ron"))
                    && let Ok(old) = ron::de::from_bytes::<HashMap<String, String>>(&bytes)
                {
                    settings.port = old
                        .get("host_port")
                        .and_then(|p| p.parse().ok())
                        .filter(|p| *p != 0)
                        .unwrap_or(DEFAULT_PORT);
                    settings.encoder = old
                        .get("encoder")
                        .filter(|e| *e != "Automatic")
                        .cloned()
                        .unwrap_or_default();
                }
                Ok(settings)
            }
            Err(e) => Err(e).context("could not read Computer Link host settings"),
        }
    }

    pub fn update(change: impl FnOnce(&mut Self) -> Result<()>) -> Result<Self> {
        let dir = data_dir()?;
        fs::create_dir_all(&dir)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("host-settings.lock"))?;
        lock.lock()?;
        let mut settings = Self::read()?;
        change(&mut settings)?;
        atomic_write(&dir.join("host.json"), |file| {
            serde_json::to_writer_pretty(file, &settings)?;
            Ok(())
        })?;
        Ok(settings)
    }
}

pub fn atomic_write(path: &Path, write: impl FnOnce(&mut fs::File) -> Result<()>) -> Result<()> {
    let dir = path.parent().context("missing parent directory")?;
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    write(file.as_file_mut())?;
    file.flush()?;
    file.persist(path)
        .with_context(|| format!("could not write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_settings_default_clipboard_sync_to_enabled() {
        let parsed: Settings = serde_json::from_str(r#"{"port":9090}"#).unwrap();
        assert!(parsed.clipboard_sync);
    }
}
