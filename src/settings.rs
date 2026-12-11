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

/// The computers with a MAC address saved in the launcher's Power dialog.
#[derive(Default)]
pub struct WakeTargets(HashMap<String, WakeTarget>);

/// How to wake one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeTarget {
    pub mac: [u8; 6],
    /// The computer that sends the packet, and its port. `None` is this one.
    pub relay: Option<(String, u16)>,
}

impl WakeTargets {
    pub fn read() -> Self {
        data_dir()
            .ok()
            .and_then(|dir| fs::read(dir.join("app.ron")).ok())
            .and_then(|bytes| ron::de::from_bytes::<HashMap<String, String>>(&bytes).ok())
            .and_then(|stored| stored.get("wake_settings").map(|saved| Self::parse(saved)))
            .unwrap_or_default()
    }

    fn parse(saved: &str) -> Self {
        #[derive(Deserialize)]
        struct Wake {
            mac: String,
            relay: String,
            port: u16,
        }
        let saved: HashMap<String, Wake> = serde_json::from_str(saved).unwrap_or_default();
        Self(
            saved
                .into_iter()
                .filter_map(|(key, wake)| {
                    let mac = crate::power::parse_mac(&wake.mac).ok()?;
                    let relay = wake.relay.trim();
                    let relay = (!relay.is_empty()).then(|| (relay.to_owned(), wake.port));
                    Some((key, WakeTarget { mac, relay }))
                })
                .collect(),
        )
    }

    /// Whether `node` is one of them. The launcher files it under the node's
    /// ID, or else its MagicDNS or plain name.
    pub fn covers(&self, node: &crate::tailnet::Node) -> bool {
        self.get(node).is_some()
    }

    pub fn get(&self, node: &crate::tailnet::Node) -> Option<&WakeTarget> {
        [node.id.as_str(), node.dns(), node.short_name()]
            .iter()
            .filter(|key| !key.is_empty())
            .find_map(|key| self.0.get(*key))
    }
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
    fn wake_targets_need_a_usable_mac_address() {
        let wake = WakeTargets::parse(
            r#"{"n1":{"mac":"00:11:22:33:44:55","relay":"","port":1},"n2":{"mac":"","relay":"","port":1}}"#,
        );
        let node = |id: &str| crate::tailnet::Node {
            id: id.into(),
            ..Default::default()
        };
        assert!(wake.covers(&node("n1")));
        let target = wake.get(&node("n1")).unwrap();
        assert_eq!(target.mac, [0, 0x11, 0x22, 0x33, 0x44, 0x55]);
        assert_eq!(target.relay, None);
        assert!(!wake.covers(&node("n2")));
        assert!(!wake.covers(&node("")));
        assert!(!WakeTargets::parse("junk").covers(&node("n1")));
    }

    #[test]
    fn older_settings_default_clipboard_sync_to_enabled() {
        let parsed: Settings = serde_json::from_str(r#"{"port":9090}"#).unwrap();
        assert!(parsed.clipboard_sync);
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
