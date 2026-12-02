//! Persistent settings shared by the launcher, installer and host.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Once;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::proto::DEFAULT_PORT;

pub const APP_ID: &str = "computer-link";
/// The data folder's name before the rename to Computer Link.
const LEGACY_APP_ID: &str = "open-remote-desktop";

/// The data folder from before the rename to Computer Link, where a launcher
/// from then keeps its locks. `None` when there is none.
pub fn legacy_data_dir() -> Option<PathBuf> {
    eframe::storage_dir(LEGACY_APP_ID).filter(|dir| dir.is_dir())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub port: u16,
    pub encoder: String,
    pub autostart: bool,
    /// Where files sent to this computer are saved. `None` means Downloads.
    pub received: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            encoder: String::new(),
            autostart: true,
            received: None,
        }
    }
}

pub fn data_dir() -> Result<PathBuf> {
    static MIGRATE: Once = Once::new();
    let dir = eframe::storage_dir(APP_ID)
        .context("could not find Computer Link's user data directory")?;
    MIGRATE.call_once(|| {
        if let Some(old) = eframe::storage_dir(LEGACY_APP_ID)
            && let Err(e) = migrate(&old, &dir)
        {
            log::warn!(
                "could not copy settings from {} to {}: {e:#}",
                old.display(),
                dir.display()
            );
        }
    });
    Ok(dir)
}

/// Copies the data folder from before the rename to Computer Link (settings,
/// keys, paired phones, the launcher's state) into `new`, the first time
/// this version runs. The old folder stays as it was, so a copy from before
/// the rename that is still running keeps working until it hands over.
///
/// Leaves out the per-user program copy (`bin`) and the locks and control
/// files (`run`, `*.lock`), which belong to the running processes. The copy
/// is made beside `new` and renamed into place, so another process
/// migrating at the same moment never sees half a folder.
fn migrate(old: &Path, new: &Path) -> Result<()> {
    if new.exists() || !old.is_dir() {
        return Ok(());
    }
    let parent = new.parent().context("missing data folder parent")?;
    fs::create_dir_all(parent)?;
    let staged = tempfile::tempdir_in(parent)?;
    copy_tree(old, staged.path(), true)?;
    let staged = staged.keep();
    if let Err(e) = fs::rename(&staged, new) {
        let _ = fs::remove_dir_all(&staged);
        // Another process finished first.
        if !new.exists() {
            return Err(e).context("could not move the copied settings into place");
        }
    }
    log::info!("copied settings from {}", old.display());
    Ok(())
}

fn copy_tree(from: &Path, to: &Path, top: bool) -> Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        let skip =
            top && (name == "bin" || name == "run") || name.to_string_lossy().ends_with(".lock");
        let target = to.join(&name);
        if skip {
            continue;
        } else if kind.is_dir() {
            fs::create_dir(&target)?;
            fs::set_permissions(&target, entry.metadata()?.permissions())?;
            copy_tree(&entry.path(), &target, false)?;
        } else if kind.is_file() {
            // Keeps each file's permissions, such as a private key's 0600.
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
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
    fn migration_copies_settings_but_not_the_program_or_locks() -> Result<()> {
        let home = tempfile::tempdir()?;
        let old = home.path().join("open-remote-desktop");
        let new = home.path().join("computer-link");
        fs::create_dir_all(old.join("bin"))?;
        fs::create_dir_all(old.join("run"))?;
        fs::create_dir_all(old.join("phones"))?;
        fs::write(old.join("host.json"), "{}")?;
        fs::write(old.join("phones/a.json"), "a")?;
        fs::write(old.join("bin/ord"), "program")?;
        fs::write(old.join("run/host.lock"), "")?;
        fs::write(old.join("launcher.lock"), "")?;

        migrate(&old, &new)?;
        assert_eq!(fs::read_to_string(new.join("host.json"))?, "{}");
        assert_eq!(fs::read_to_string(new.join("phones/a.json"))?, "a");
        assert!(!new.join("bin").exists());
        assert!(!new.join("run").exists());
        assert!(!new.join("launcher.lock").exists());
        assert!(old.join("bin/ord").is_file(), "the old folder stays");

        // Once the new folder exists, it is never overwritten.
        fs::write(new.join("host.json"), "new")?;
        migrate(&old, &new)?;
        assert_eq!(fs::read_to_string(new.join("host.json"))?, "new");
        let names: Vec<_> = fs::read_dir(home.path())?.collect();
        assert_eq!(names.len(), 2, "no staging folder is left behind");
        Ok(())
    }
}
