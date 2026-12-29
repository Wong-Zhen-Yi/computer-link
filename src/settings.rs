//! Persistent settings shared by the launcher, installer and host.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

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
    /// Run the background phone power service automatically when opening the
    /// launcher or signing in.
    pub power_agent: bool,
    /// Automatically check GitHub `main`, rebuild, and propagate updates in
    /// the background.
    pub auto_update: bool,
    /// Require explicit per-device approval on this host before a Tailscale
    /// peer (or saved LAN pairing) can connect.
    pub require_device_approval: bool,
    /// Apps coding agents can use in the background through Freefall.
    pub computer_use_apps: Vec<String>,
    /// Separate, explicit permission to use the real pointer and keyboard.
    pub foreground_apps: Vec<String>,
    /// Freefall's AppImage or install folder. `None` looks in the usual place.
    pub freefall: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            encoder: String::new(),
            autostart: false,
            received: None,
            performance_master: false,
            performance_destination: None,
            clipboard_sync: false,
            power_agent: false,
            auto_update: false,
            require_device_approval: false,
            computer_use_apps: Vec::new(),
            foreground_apps: Vec::new(),
            freefall: None,
        }
    }
}

pub fn data_dir() -> Result<PathBuf> {
    // Agent evals (`evals/`) must never read or write the real install's data.
    #[cfg(feature = "agent-eval")]
    if let Some(dir) = std::env::var_os("CL_EVAL_DATA_DIR") {
        return Ok(dir.into());
    }
    eframe::storage_dir(APP_ID).context("could not find Computer Link's user data directory")
}

/// The account to sign in to `device` as over SSH, as saved by the launcher's
/// terminal.
pub fn ssh_user(device: &str) -> Option<String> {
    let bytes = fs::read(data_dir().ok()?.join("app.ron")).ok()?;
    let stored: HashMap<String, String> = ron::de::from_bytes(&bytes).ok()?;
    ssh_user_in(stored.get("terminal_users")?, device)
}

fn ssh_user_in(saved: &str, device: &str) -> Option<String> {
    let users: HashMap<String, String> = serde_json::from_str(saved).ok()?;
    users
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(device))
        .map(|(_, user)| user.trim().to_owned())
        .filter(|user| !user.is_empty())
}

/// Wake-on-LAN settings saved by the launcher's Power dialog (`app.ron`).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SavedWake {
    pub mac: String,
    #[serde(default)]
    pub relay: String,
    #[serde(default = "default_wake_port")]
    pub port: u16,
}

fn default_wake_port() -> u16 {
    DEFAULT_PORT
}

/// Reads all saved Wake-on-LAN entries keyed by Tailscale node ID or hostname.
pub fn saved_wake_map() -> HashMap<String, SavedWake> {
    let Ok(dir) = data_dir() else {
        return HashMap::new();
    };
    let Ok(bytes) = fs::read(dir.join("app.ron")) else {
        return HashMap::new();
    };
    let Ok(stored) = ron::de::from_bytes::<HashMap<String, String>>(&bytes) else {
        return HashMap::new();
    };
    stored
        .get("wake_settings")
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default()
}

/// Finds a saved Wake-on-LAN entry matching any candidate key (node ID, DNS,
/// short hostname, or requested device name), case-insensitively.
pub fn find_saved_wake(keys: &[&str]) -> Option<SavedWake> {
    let map = saved_wake_map();
    for key in keys {
        let trimmed = key.trim().trim_end_matches('.');
        if trimmed.is_empty() {
            continue;
        }
        if let Some((_, entry)) = map
            .iter()
            .find(|(k, _)| k.trim_end_matches('.').eq_ignore_ascii_case(trimmed))
            && crate::power::parse_mac(&entry.mac).is_ok()
        {
            return Some(entry.clone());
        }
    }
    None
}

type CachedSettings = (PathBuf, Option<(SystemTime, u64)>, Settings);
static SETTINGS_CACHE: OnceLock<Mutex<Option<CachedSettings>>> = OnceLock::new();

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

impl Settings {
    /// Like [`Settings::read`], but reuses an in-process copy when `host.json`'s
    /// path, modification time, and size have not changed. Intended for
    /// background poll loops so they don't re-read and parse JSON every few seconds.
    pub fn read_cached() -> Result<Self> {
        let dir = data_dir()?;
        let path = dir.join("host.json");
        let stamp = file_stamp(&path);
        let cache = SETTINGS_CACHE.get_or_init(|| Mutex::new(None));
        if let Ok(guard) = cache.lock()
            && let Some((cached_path, cached_stamp, settings)) = guard.as_ref()
            && *cached_path == path
            && *cached_stamp == stamp
            && stamp.is_some()
        {
            return Ok(settings.clone());
        }
        let settings = Self::read()?;
        let stamp_after = file_stamp(&path);
        if stamp_after.is_some()
            && let Ok(mut guard) = cache.lock()
        {
            *guard = Some((path, stamp_after, settings.clone()));
        }
        Ok(settings)
    }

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
        ensure_private_dir(&dir)?;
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
        let path = dir.join("host.json");
        let stamp = file_stamp(&path);
        if let Some(cache) = SETTINGS_CACHE.get()
            && let Ok(mut guard) = cache.lock()
        {
            *guard = stamp.map(|s| (path, Some(s), settings.clone()));
        }
        Ok(settings)
    }
}

pub fn atomic_write(path: &Path, write: impl FnOnce(&mut fs::File) -> Result<()>) -> Result<()> {
    let dir = path.parent().context("missing parent directory")?;
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    write(file.as_file_mut())?;
    file.flush()?;
    #[cfg(windows)]
    {
        for delay_ms in [50u64, 100, 200, 400, 800] {
            match file.persist(path) {
                Ok(_) => return Ok(()),
                Err(err) if err.error.kind() == std::io::ErrorKind::PermissionDenied => {
                    file = err.file;
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
                Err(err) => {
                    return Err(err).with_context(|| format!("could not write {}", path.display()));
                }
            }
        }
    }
    file.persist(path)
        .with_context(|| format!("could not write {}", path.display()))?;
    Ok(())
}

/// Makes `dir` owner-only. Used for Computer Link's own data folders that hold
/// LAN keys, host certificates and similar secrets.
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = fs::symlink_metadata(dir)?;
        if meta.mode() & 0o077 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("could not make {} private", dir.display()))?;
        }
    }
    #[cfg(windows)]
    owner_only_acl(dir, true)
        .with_context(|| format!("could not make {} private", dir.display()))?;
    Ok(())
}

/// Restricts an existing regular file to the current user (LAN keys, host
/// certs). Refuses symlinks so a planted link cannot be "fixed" into leaking
/// the real target's mode.
pub fn ensure_private_file(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("could not inspect {}", path.display())),
        Ok(meta) => {
            ensure!(
                meta.is_file() && !meta.file_type().is_symlink(),
                "{} must be a regular file",
                path.display()
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                if meta.mode() & 0o077 != 0 {
                    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
                        .with_context(|| format!("could not make {} private", path.display()))?;
                }
            }
            #[cfg(windows)]
            owner_only_acl(path, false)
                .with_context(|| format!("could not make {} private", path.display()))?;
            Ok(())
        }
    }
}

/// Replaces the DACL with one that grants only the current user, and blocks
/// inherited ACEs from a wider parent folder.
#[cfg(windows)]
fn owner_only_acl(path: &Path, directory: bool) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, GENERIC_ALL, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SET_ACCESS, SetEntriesInAclW,
        SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetTokenInformation, NO_INHERITANCE,
        PROTECTED_DACL_SECURITY_INFORMATION, SUB_CONTAINERS_AND_OBJECTS_INHERIT, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: token and ACL pointers follow the documented advapi32 ownership rules.
    unsafe {
        let mut token = std::ptr::null_mut::<std::ffi::c_void>();
        ensure!(
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) != 0,
            "could not open the process token"
        );
        let mut needed = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        );
        CloseHandle(token);
        ensure!(ok != 0, "could not read the current user SID");
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let inheritance = if directory {
            SUB_CONTAINERS_AND_OBJECTS_INHERIT
        } else {
            NO_INHERITANCE
        };
        let mut access = EXPLICIT_ACCESS_W {
            grfAccessPermissions: GENERIC_ALL,
            grfAccessMode: SET_ACCESS,
            grfInheritance: inheritance,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                // Windows stores a SID pointer in ptstrName when TrusteeForm is SID.
                ptstrName: user.User.Sid.cast(),
            },
        };
        let mut acl = std::ptr::null_mut();
        let err = SetEntriesInAclW(1, &raw mut access, std::ptr::null(), &mut acl);
        ensure!(
            err == ERROR_SUCCESS,
            "could not build a private ACL ({err})"
        );
        let err = SetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl,
            std::ptr::null(),
        );
        LocalFree(acl.cast());
        ensure!(
            err == ERROR_SUCCESS,
            "could not apply a private ACL ({err})"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_settings_default_background_features_to_off() {
        let parsed: Settings = serde_json::from_str(r#"{"port":9090}"#).unwrap();
        assert!(!parsed.autostart);
        assert!(!parsed.clipboard_sync);
        assert!(!parsed.power_agent);
        assert!(!parsed.auto_update);
        assert!(!parsed.require_device_approval);
    }

    #[test]
    fn finds_the_saved_ssh_user() {
        let saved = r#"{"room-pc":" Wong Remote Box ","mac":" "}"#;
        assert_eq!(
            ssh_user_in(saved, "Room-PC").as_deref(),
            Some("Wong Remote Box")
        );
        assert_eq!(ssh_user_in(saved, "mac"), None);
        assert_eq!(ssh_user_in(saved, "rbn"), None);
        assert_eq!(ssh_user_in("junk", "mac"), None);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_file_closes_group_and_other_bits() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("secret.json");
        fs::write(&path, "{}")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        ensure_private_file(&path)?;
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }
}
