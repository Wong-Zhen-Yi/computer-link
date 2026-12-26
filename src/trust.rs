//! Opt-in per-device trust and approval for incoming host and phone power
//! connections.
//!
//! By default Computer Link accepts any untagged device signed in to the same
//! Tailscale user. When `require_device_approval` is enabled in `host.json`,
//! incoming peers must also be present in `trusted-devices.json` before they
//! can probe, view, transfer files, run commands, or trigger power actions.

use std::fs::{self, OpenOptions};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use clap::{Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::settings::{self, Settings};
use crate::tailnet::{self, Peer, sanitize_label};

const FILE: &str = "trusted-devices.json";
const LOCK: &str = "trusted-devices.lock";
/// Caps how much trust store JSON we will load so a planted file cannot blow memory.
const MAX_STORE_FILE: u64 = 256 * 1024;
/// Caps the pending approval queue so repeated unapproved peers cannot bloat disk.
const MAX_PENDING: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedDevice {
    pub node_id: String,
    pub device_name: String,
    #[serde(default)]
    pub login: String,
    #[serde(default)]
    pub approved_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDevice {
    pub node_id: String,
    pub device_name: String,
    #[serde(default)]
    pub login: String,
    #[serde(default)]
    pub last_seen: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Store {
    pub approved: Vec<ApprovedDevice>,
    pub pending: Vec<PendingDevice>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allowed,
    PendingApproval,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Toggle {
    On,
    Off,
}

#[derive(Subcommand)]
pub enum Command {
    /// Show whether per-device approval is required and list approved/pending devices.
    List,
    /// Turn per-device approval on or off for this host.
    Require {
        #[arg(value_enum)]
        state: Toggle,
    },
    /// Approve a pending (or same-user Tailscale) device by name or Tailscale node ID.
    Approve {
        /// Device name (e.g. `laptop`) or Tailscale node ID.
        device: String,
    },
    /// Revoke an approved device and forget its saved LAN pairing.
    Revoke {
        /// Device name or Tailscale node ID.
        device: String,
    },
    /// Dismiss a pending approval request without approving the device.
    Dismiss {
        /// Device name or Tailscale node ID.
        device: String,
    },
}

pub async fn run_cli(command: Option<Command>) -> Result<()> {
    match command.unwrap_or(Command::List) {
        Command::List => {
            let settings = Settings::read()?;
            let store = read()?;
            println!(
                "Per-device approval: {}",
                if settings.require_device_approval {
                    "required"
                } else {
                    "off (any untagged device signed in to your Tailscale user is allowed)"
                }
            );
            println!();
            if store.pending.is_empty() {
                println!("Pending approval: none");
            } else {
                println!("Pending approval:");
                for item in &store.pending {
                    let login = if item.login.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", item.login)
                    };
                    println!("  - {}  [{}]{}", item.device_name, item.node_id, login);
                }
            }
            println!();
            if store.approved.is_empty() {
                println!("Approved devices: none");
            } else {
                println!("Approved devices:");
                for item in &store.approved {
                    let login = if item.login.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", item.login)
                    };
                    println!("  - {}  [{}]{}", item.device_name, item.node_id, login);
                }
            }
            Ok(())
        }
        Command::Require { state } => {
            let enable = matches!(state, Toggle::On);
            Settings::update(|settings| {
                settings.require_device_approval = enable;
                Ok(())
            })?;
            if enable {
                println!(
                    "Per-device approval is now ON. New devices must be approved with \
                     `cl trust approve <device>` or in Computer Link Settings → Hosting."
                );
            } else {
                println!(
                    "Per-device approval is now OFF. Any untagged device signed in to your \
                     Tailscale user can connect."
                );
            }
            Ok(())
        }
        Command::Approve { device } => {
            let approved = match approve(&device) {
                Ok(entry) => entry,
                Err(_) => {
                    // Allow pre-approving an existing same-user Tailscale device even before
                    // it has attempted a first connection.
                    let status = tailnet::status().await.context(
                        "device is not in the pending list, and `tailscale status` could not be read",
                    )?;
                    let matched = status
                        .peers()
                        .find(|n| {
                            status.owns(n)
                                && (n.id == device.trim() || n.matches_name(device.trim()))
                        })
                        .with_context(|| {
                            format!("no pending or same-user Tailscale device matching '{device}'")
                        })?;
                    approve_device(&matched.id, matched.short_name(), "")?
                }
            };
            println!(
                "Approved {} [{}]. It can now connect to this computer.",
                approved.device_name, approved.node_id
            );
            Ok(())
        }
        Command::Revoke { device } => {
            match revoke(&device)? {
                Some(removed) => {
                    println!(
                        "Revoked {} [{}] and removed any saved LAN pairing for it.",
                        removed.device_name, removed.node_id
                    );
                }
                None => bail!("no approved device matching '{device}'"),
            }
            Ok(())
        }
        Command::Dismiss { device } => {
            if dismiss_pending(&device)? {
                println!("Dismissed pending approval request for '{device}'.");
                Ok(())
            } else {
                bail!("no pending device matching '{device}'")
            }
        }
    }
}

pub fn refusal_message(device: &str) -> String {
    let clean = sanitize_label(device);
    format!(
        "Device approval required on this host. Approve '{clean}' in Computer Link \
         Settings → Hosting (or run `cl trust approve {clean}`)."
    )
}

pub fn read() -> Result<Store> {
    read_from(&settings::data_dir()?)
}

fn read_from(dir: &Path) -> Result<Store> {
    let path = dir.join(FILE);
    let _ = settings::ensure_private_file(&path);
    let meta = match fs::metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Store::default()),
        Err(e) => return Err(e).with_context(|| format!("could not inspect {}", path.display())),
    };
    ensure!(
        meta.len() <= MAX_STORE_FILE,
        "{} is too large to be a device trust file",
        path.display()
    );
    let bytes = fs::read(&path).with_context(|| format!("could not read {}", path.display()))?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid device trust store in {}", path.display()))
}

fn update_in<T>(dir: &Path, change: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
    settings::ensure_private_dir(dir)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK))?;
    lock.lock()?;
    let mut store = read_from(dir)?;
    let out = change(&mut store)?;
    let path = dir.join(FILE);
    settings::atomic_write(&path, |file| {
        serde_json::to_writer_pretty(file, &store)?;
        Ok(())
    })?;
    settings::ensure_private_file(&path)?;
    Ok(out)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn matches_approved(entry: &ApprovedDevice, node_id: &str, device_name: &str) -> bool {
    if !node_id.is_empty() && !entry.node_id.is_empty() {
        entry.node_id == node_id
    } else {
        entry.device_name.eq_ignore_ascii_case(device_name)
    }
}

fn matches_query(node_id: &str, device_name: &str, query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return false;
    }
    (!node_id.is_empty() && node_id == q) || device_name.eq_ignore_ascii_case(q)
}

/// Checks whether `peer` is allowed under the current `require_device_approval`
/// setting. When approval is required and `peer` is not yet approved, records it
/// in the pending list and returns [`Decision::PendingApproval`].
pub fn check_peer(peer: &Peer, is_self: bool) -> Result<Decision> {
    if is_self {
        return Ok(Decision::Allowed);
    }
    let settings = Settings::read()?;
    if !settings.require_device_approval {
        return Ok(Decision::Allowed);
    }
    let dir = settings::data_dir()?;
    check_peer_in(&dir, peer)
}

fn check_peer_in(dir: &Path, peer: &Peer) -> Result<Decision> {
    let store = read_from(dir)?;
    if store
        .approved
        .iter()
        .any(|entry| matches_approved(entry, &peer.node, &peer.device))
    {
        return Ok(Decision::Allowed);
    }
    update_in(dir, |store| {
        if store
            .approved
            .iter()
            .any(|entry| matches_approved(entry, &peer.node, &peer.device))
        {
            return Ok(Decision::Allowed);
        }
        let now = unix_now();
        let node_id = sanitize_label(&peer.node);
        let device_name = sanitize_label(&peer.device);
        let login = sanitize_label(&peer.login);
        store.pending.retain(|p| {
            if !node_id.is_empty() && !p.node_id.is_empty() {
                p.node_id != node_id
            } else {
                !p.device_name.eq_ignore_ascii_case(&device_name)
            }
        });
        store.pending.insert(
            0,
            PendingDevice {
                node_id,
                device_name,
                login,
                last_seen: now,
            },
        );
        store.pending.truncate(MAX_PENDING);
        Ok(Decision::PendingApproval)
    })
}

/// Whether a saved LAN pairing for `(node_id, device_name)` is permitted under
/// the current `require_device_approval` setting.
pub fn is_lan_device_allowed(node_id: &str, device_name: &str) -> Result<bool> {
    let settings = Settings::read()?;
    if !settings.require_device_approval {
        return Ok(true);
    }
    let dir = settings::data_dir()?;
    is_lan_device_allowed_in(&dir, node_id, device_name)
}

fn is_lan_device_allowed_in(dir: &Path, node_id: &str, device_name: &str) -> Result<bool> {
    let store = read_from(dir)?;
    Ok(store
        .approved
        .iter()
        .any(|entry| matches_approved(entry, node_id, device_name)))
}

/// Approves a pending device matching `query` (by node ID or device name).
pub fn approve(query: &str) -> Result<ApprovedDevice> {
    approve_in(&settings::data_dir()?, query)
}

fn approve_in(dir: &Path, query: &str) -> Result<ApprovedDevice> {
    let query = query.trim();
    ensure!(!query.is_empty(), "device name or node ID is required");
    update_in(dir, |store| {
        if let Some(pos) = store
            .pending
            .iter()
            .position(|p| matches_query(&p.node_id, &p.device_name, query))
        {
            let pending = store.pending.remove(pos);
            let approved = ApprovedDevice {
                node_id: pending.node_id.clone(),
                device_name: pending.device_name.clone(),
                login: pending.login,
                approved_at: unix_now(),
            };
            store
                .approved
                .retain(|a| !matches_approved(a, &approved.node_id, &approved.device_name));
            store.approved.push(approved.clone());
            return Ok(approved);
        }
        if let Some(existing) = store
            .approved
            .iter()
            .find(|a| matches_query(&a.node_id, &a.device_name, query))
        {
            return Ok(existing.clone());
        }
        bail!("no pending device matching '{query}'")
    })
}

/// Approves a known device directly and removes any matching pending request.
pub fn approve_device(node_id: &str, device_name: &str, login: &str) -> Result<ApprovedDevice> {
    approve_device_in(&settings::data_dir()?, node_id, device_name, login)
}

fn approve_device_in(
    dir: &Path,
    node_id: &str,
    device_name: &str,
    login: &str,
) -> Result<ApprovedDevice> {
    let node_id = sanitize_label(node_id.trim());
    let device_name = sanitize_label(device_name.trim());
    let login = sanitize_label(login.trim());
    ensure!(
        !node_id.is_empty() || !device_name.is_empty(),
        "device name or node ID is required"
    );
    update_in(dir, |store| {
        store.pending.retain(|p| {
            !(matches_query(&p.node_id, &p.device_name, &node_id)
                || matches_query(&p.node_id, &p.device_name, &device_name))
        });
        let approved = ApprovedDevice {
            node_id: node_id.clone(),
            device_name: if device_name.is_empty() {
                node_id.clone()
            } else {
                device_name.clone()
            },
            login,
            approved_at: unix_now(),
        };
        store
            .approved
            .retain(|a| !matches_approved(a, &approved.node_id, &approved.device_name));
        store.approved.push(approved.clone());
        Ok(approved)
    })
}

/// Dismisses a pending approval request without approving the device.
pub fn dismiss_pending(query: &str) -> Result<bool> {
    dismiss_pending_in(&settings::data_dir()?, query)
}

fn dismiss_pending_in(dir: &Path, query: &str) -> Result<bool> {
    update_in(dir, |store| {
        let before = store.pending.len();
        store
            .pending
            .retain(|p| !matches_query(&p.node_id, &p.device_name, query));
        Ok(store.pending.len() != before)
    })
}

/// Revokes an approved device and removes any saved LAN pairing for it on disk.
pub fn revoke(query: &str) -> Result<Option<ApprovedDevice>> {
    let removed = revoke_in(&settings::data_dir()?, query)?;
    if let Some(entry) = &removed
        && let Err(e) = crate::lan::saved::revoke_host_device(&entry.node_id, &entry.device_name)
    {
        log::warn!(
            "could not revoke saved LAN pairing for {}: {e:#}",
            entry.device_name
        );
    }
    Ok(removed)
}

fn revoke_in(dir: &Path, query: &str) -> Result<Option<ApprovedDevice>> {
    update_in(dir, |store| {
        let Some(pos) = store
            .approved
            .iter()
            .position(|a| matches_query(&a.node_id, &a.device_name, query))
        else {
            return Ok(None);
        };
        Ok(Some(store.approved.remove(pos)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(node: &str, device: &str) -> Peer {
        Peer {
            device: device.into(),
            node: node.into(),
            login: "alice@example.com".into(),
        }
    }

    #[test]
    fn unknown_peer_is_recorded_pending_then_allowed_after_approval() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = peer("n-laptop", "laptop");

        assert_eq!(check_peer_in(dir.path(), &p)?, Decision::PendingApproval);
        let store = read_from(dir.path())?;
        assert_eq!(store.pending.len(), 1);
        assert_eq!(store.pending[0].node_id, "n-laptop");
        assert!(store.approved.is_empty());
        assert!(!is_lan_device_allowed_in(dir.path(), "n-laptop", "laptop")?);

        let approved = approve_in(dir.path(), "LAPTOP")?;
        assert_eq!(approved.node_id, "n-laptop");
        assert_eq!(check_peer_in(dir.path(), &p)?, Decision::Allowed);
        assert!(is_lan_device_allowed_in(dir.path(), "n-laptop", "laptop")?);

        let revoked = revoke_in(dir.path(), "n-laptop")?;
        assert!(revoked.is_some());
        assert_eq!(check_peer_in(dir.path(), &p)?, Decision::PendingApproval);
        assert!(!is_lan_device_allowed_in(dir.path(), "n-laptop", "laptop")?);
        Ok(())
    }

    #[test]
    fn dismiss_removes_pending_without_approving() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = peer("n-phone", "phone");
        assert_eq!(check_peer_in(dir.path(), &p)?, Decision::PendingApproval);
        assert!(dismiss_pending_in(dir.path(), "phone")?);
        let store = read_from(dir.path())?;
        assert!(store.pending.is_empty());
        assert!(store.approved.is_empty());
        Ok(())
    }

    #[test]
    fn pending_queue_deduplicates_and_caps_size() -> Result<()> {
        let dir = tempfile::tempdir()?;
        // Every request saves the file, so start with a full list.
        update_in(dir.path(), |store| {
            store.pending = (0..MAX_PENDING)
                .map(|i| PendingDevice {
                    node_id: format!("n-{i}"),
                    device_name: format!("dev-{i}"),
                    login: String::new(),
                    last_seen: 0,
                })
                .rev()
                .collect();
            Ok(())
        })?;
        for i in MAX_PENDING..(MAX_PENDING + 3) {
            let p = peer(&format!("n-{i}"), &format!("dev-{i}"));
            assert_eq!(check_peer_in(dir.path(), &p)?, Decision::PendingApproval);
        }
        let store = read_from(dir.path())?;
        assert_eq!(store.pending.len(), MAX_PENDING);
        assert_eq!(store.pending[0].node_id, format!("n-{}", MAX_PENDING + 2));

        // Asking again moves a device to the front instead of listing it twice.
        let again = format!("n-{}", MAX_PENDING);
        check_peer_in(dir.path(), &peer(&again, "renamed"))?;
        let store = read_from(dir.path())?;
        assert_eq!(store.pending.len(), MAX_PENDING);
        assert_eq!(store.pending[0].node_id, again);
        assert_eq!(
            store.pending.iter().filter(|p| p.node_id == again).count(),
            1
        );
        Ok(())
    }

    #[test]
    fn pre_approving_device_clears_pending_and_allows_peer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = peer("n-box", "room-pc");
        assert_eq!(check_peer_in(dir.path(), &p)?, Decision::PendingApproval);
        approve_device_in(dir.path(), "n-box", "room-pc", "alice@example.com")?;
        assert_eq!(check_peer_in(dir.path(), &p)?, Decision::Allowed);
        assert!(read_from(dir.path())?.pending.is_empty());
        Ok(())
    }
}
