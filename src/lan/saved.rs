//! LAN pairings that outlast Tailscale.
//!
//! When a viewer pairs over Tailscale (`Request::LanPair`), the host also gives
//! it a long-lived LAN key for that device. The viewer saves the key with the
//! host's LAN addresses and certificate. If Tailscale later can't reach the
//! host (either computer lost its internet connection), the viewer still
//! connects over the LAN: it pins the saved certificate and presents the key
//! where it would present a single-use ticket.
//!
//! The host keeps its certificate across restarts so saved pairings stay
//! valid, and stores only a hash of each key. Pairing again replaces a
//! device's older keys. Removing a device from the tailnet revokes its keys
//! the next time the host sees Tailscale (`revoke_departed`). Signing the
//! host in to a different Tailscale user forgets every key. Deleting
//! `lan-host.json` on the host revokes them all.

use std::fs::{self, OpenOptions, TryLockError};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};

use crate::proto::LanTicket;
use crate::{settings, tailnet};

const HOST_FILE: &str = "lan-host.json";
const VIEWER_FILE: &str = "lan-hosts.json";
/// Caps how much pairing JSON we will load so a planted file cannot blow memory.
const MAX_PAIRING_FILE: u64 = 256 * 1024;
const VIEWER_LOCK: &str = "lan-hosts.lock";
const VIEWER_LOCK_TIMEOUT: Duration = Duration::from_millis(500);
/// Keys kept per device, so two programs pairing at once both keep working.
const KEYS_PER_DEVICE: usize = 4;

/// The host's side: its certificate and the keys it has given out.
pub struct HostKeys {
    path: Option<PathBuf>,
    file: Mutex<HostFile>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct HostFile {
    /// The Tailscale user the keys were issued for.
    owner: u64,
    /// The host's Tailscale name, shown to viewers while Tailscale is down.
    name: String,
    #[serde(with = "hex")]
    certificate: Vec<u8>,
    #[serde(with = "hex")]
    private_key: Vec<u8>,
    devices: Vec<DeviceKeys>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct DeviceKeys {
    device: String,
    /// The device's stable Tailscale node ID. Empty for keys saved by
    /// versions that didn't record it, which are matched by name instead.
    node: String,
    /// SHA-256 of each key, newest last.
    #[serde(with = "hex_list")]
    hashes: Vec<Vec<u8>>,
}

impl HostKeys {
    /// Loads the host's LAN identity, creating and saving one the first time.
    /// When it can't be saved, the host still runs with one that lasts until
    /// it stops.
    pub fn load() -> Result<Self> {
        let saved = settings::data_dir().and_then(|dir| Self::load_from(Some(dir.join(HOST_FILE))));
        saved.or_else(|e| {
            log::warn!("LAN pairings won't outlast this run: {e:#}");
            Self::load_from(None)
        })
    }

    fn load_from(path: Option<PathBuf>) -> Result<Self> {
        if let Some(path) = &path {
            let _ = settings::ensure_private_file(path);
        }
        let mut file = match &path {
            // Missing file: first run. Any other read failure must not fall
            // through to cert regen, which would overwrite pairings on disk.
            Some(path) => match read_bounded(path) {
                Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| {
                    format!("could not parse saved LAN pairings in {}", path.display())
                })?,
                Err(e) if is_not_found(&e) => HostFile::default(),
                Err(e) => {
                    return Err(e).context(format!(
                        "could not read saved LAN pairings in {}",
                        path.display()
                    ));
                }
            },
            None => HostFile::default(),
        };
        if file.certificate.is_empty()
            || file.private_key.is_empty()
            || crate::lan::check_certificate(&file.certificate).is_err()
            || file.private_key.len() > crate::lan::MAX_CERTIFICATE
        {
            use zeroize::Zeroize;
            file.private_key.zeroize();
            let cert = rcgen::generate_simple_self_signed(vec![crate::net::CERT_NAME.into()])?;
            file.certificate = cert.cert.der().to_vec();
            file.private_key = cert.signing_key.serialize_der();
            file.devices.clear();
            if let Some(path) = &path {
                save(path, &file)?;
            }
        }
        Ok(Self {
            path,
            file: Mutex::new(file),
        })
    }

    /// Keys kept only in memory, for tests.
    #[cfg(test)]
    pub fn ephemeral() -> Self {
        Self::load_from(None).unwrap()
    }

    pub fn certificate(&self) -> (Vec<u8>, Vec<u8>) {
        let file = self.file.lock().unwrap();
        (file.certificate.clone(), file.private_key.clone())
    }

    /// The name the host had on Tailscale when it last saw it.
    pub fn name(&self) -> String {
        self.file.lock().unwrap().name.clone()
    }

    pub fn has_keys(&self) -> bool {
        self.file
            .lock()
            .unwrap()
            .devices
            .iter()
            .any(|d| !d.hashes.is_empty())
    }

    /// Records the Tailscale user and name the host now has. A different user
    /// than before forgets every key.
    pub fn adopt(&self, owner: u64, name: &str) {
        self.update(|file| {
            if file.owner == owner && file.name == name {
                return false;
            }
            if file.owner != owner && file.owner != 0 && !file.devices.is_empty() {
                log::info!("Tailscale user changed; forgetting saved LAN pairings");
                file.devices.clear();
            }
            file.owner = owner;
            file.name = name.to_string();
            true
        });
    }

    /// Gives `device`, Tailscale node `node`, a new key for LAN connections
    /// without Tailscale.
    pub fn issue(&self, device: &str, node: &str) -> Result<LanTicket> {
        let key = random()?;
        let hash = sha256(key.as_ref());
        let saved = self.update(|file| {
            let found = file.devices.iter().position(|d| {
                if node.is_empty() || d.node.is_empty() {
                    d.device == device
                } else {
                    d.node == node
                }
            });
            let entry = match found {
                Some(i) => &mut file.devices[i],
                None => {
                    file.devices.push(DeviceKeys::default());
                    file.devices.last_mut().unwrap()
                }
            };
            entry.device = crate::tailnet::sanitize_label(device);
            if !node.is_empty() {
                entry.node = crate::tailnet::sanitize_label(node);
            }
            entry.hashes.push(hash);
            let extra = entry.hashes.len().saturating_sub(KEYS_PER_DEVICE);
            entry.hashes.drain(..extra);
            true
        });
        saved.then_some(key).context("could not save the LAN key")
    }

    /// Forgets the keys of devices that are no longer this user's own,
    /// untagged devices on the tailnet: removed, signed out, re-tagged or
    /// moved to another user. A device that pairs again gets a new key.
    pub fn revoke_departed(&self, status: &tailnet::Status) {
        let owner = status.self_node.user_id;
        // Without a peer list Tailscale may not have its network map yet.
        if owner == 0 || status.peer.is_none() {
            return;
        }
        let owned: Vec<&tailnet::Node> = status
            .peers()
            .chain(std::iter::once(&status.self_node))
            .filter(|n| status.owns(n))
            .collect();
        self.update(|file| {
            // A different user forgets every key in `adopt` instead.
            if file.owner != owner {
                return false;
            }
            let (kept, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut file.devices)
                .into_iter()
                .partition(|d| {
                    owned.iter().any(|n| {
                        if d.node.is_empty() {
                            n.matches_name(&d.device)
                        } else {
                            n.id == d.node
                        }
                    })
                });
            file.devices = kept;
            for device in &gone {
                log::info!(
                    "{} is no longer one of your Tailscale devices; revoked its LAN pairing",
                    device.device
                );
            }
            !gone.is_empty()
        });
    }

    /// The device a key was issued to.
    #[cfg(test)]
    pub fn device_for(&self, key: &LanTicket) -> Option<String> {
        self.device_identity_for(key).map(|(device, _)| device)
    }

    /// The `(device, node_id)` a key was issued to.
    pub fn device_identity_for(&self, key: &LanTicket) -> Option<(String, String)> {
        let hash = sha256(key.as_ref());
        let file = self.file.lock().unwrap();
        // Walk every stored hash so a match's position does not change the cost,
        // and compare digests in constant time.
        let mut found = None;
        for entry in &file.devices {
            for stored in &entry.hashes {
                if eq_secret(stored, &hash) {
                    // Sanitize again for keys issued before labels were cleaned.
                    found = Some((
                        crate::tailnet::sanitize_label(&entry.device),
                        crate::tailnet::sanitize_label(&entry.node),
                    ));
                }
            }
        }
        found
    }

    /// Applies `change` and saves when it reports a change. Returns false when
    /// saving failed, leaving the keys as they were.
    fn update(&self, change: impl FnOnce(&mut HostFile) -> bool) -> bool {
        let mut file = self.file.lock().unwrap();
        let mut next = file.clone();
        if !change(&mut next) {
            return true;
        }
        if let Some(path) = &self.path
            && let Err(e) = save(path, &next)
        {
            log::warn!("could not save LAN pairings: {e:#}");
            return false;
        }
        *file = next;
        true
    }
}

/// Removes any saved LAN pairing for `(node_id, device_name)` from the host's
/// `lan-host.json` file on disk. Used when a trusted device is revoked.
pub fn revoke_host_device(node_id: &str, device_name: &str) -> Result<bool> {
    let dir = settings::data_dir()?;
    revoke_host_device_in(&dir.join(HOST_FILE), node_id, device_name)
}

fn revoke_host_device_in(path: &Path, node_id: &str, device_name: &str) -> Result<bool> {
    let bytes = match read_bounded(path) {
        Ok(bytes) => bytes,
        Err(e) if is_not_found(&e) => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut file: HostFile = serde_json::from_slice(&bytes)
        .with_context(|| format!("could not parse saved LAN pairings in {}", path.display()))?;
    let before = file.devices.len();
    file.devices.retain(|d| {
        if !node_id.is_empty() && !d.node.is_empty() {
            d.node != node_id
        } else {
            !d.device.eq_ignore_ascii_case(device_name)
        }
    });
    if file.devices.len() == before {
        return Ok(false);
    }
    save(path, &file)?;
    Ok(true)
}

fn default_true() -> bool {
    true
}

/// What a viewer saved about a host it paired with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedHost {
    /// The host's short Tailscale name, e.g. `room-pc`.
    pub name: String,
    /// Its MagicDNS name, when known.
    #[serde(default)]
    pub dns: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub tailscale: Option<IpAddr>,
    pub addresses: Vec<Ipv4Addr>,
    /// Subset of `addresses` known to belong to wired Ethernet adapters.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wired_addresses: Vec<Ipv4Addr>,
    /// Subset of `addresses` known to belong to Wi-Fi adapters.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wifi_addresses: Vec<Ipv4Addr>,
    #[serde(with = "hex")]
    pub certificate: Vec<u8>,
    #[serde(with = "hex_array")]
    pub key: LanTicket,
    /// Whether this computer may connect locally on the same Wi-Fi/LAN without
    /// Tailscale using this saved pairing.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl SavedHost {
    pub fn matches(&self, query: &str) -> bool {
        let query = query.trim_end_matches('.');
        self.name.eq_ignore_ascii_case(query)
            || (!self.dns.is_empty() && self.dns.eq_ignore_ascii_case(query))
            || self.tailscale.is_some_and(|ip| ip.to_string() == query)
    }

    /// A stand-in Tailscale entry, so the launcher can list the host while
    /// Tailscale isn't running.
    pub fn node(&self) -> tailnet::Node {
        tailnet::Node {
            host_name: self.name.clone(),
            dns_name: if self.dns.is_empty() {
                String::new()
            } else {
                format!("{}.", self.dns)
            },
            os: self.os.clone(),
            tailscale_ips: self.tailscale.into_iter().collect(),
            ..Default::default()
        }
    }
}

fn viewer_path() -> Result<PathBuf> {
    Ok(settings::data_dir()?.join(VIEWER_FILE))
}

/// The hosts this computer has enabled saved LAN pairings for.
pub fn saved_hosts() -> Vec<SavedHost> {
    all_saved_hosts()
        .into_iter()
        .filter(|h| h.enabled)
        .collect()
}

/// Every host this computer has paired with over Tailscale, including any
/// whose local-without-Tailscale option is currently turned off.
pub fn all_saved_hosts() -> Vec<SavedHost> {
    viewer_path()
        .map(|p| {
            let _ = settings::ensure_private_file(&p);
            read_hosts(&p)
        })
        .unwrap_or_default()
}

/// The enabled saved pairing for a host name, MagicDNS name or Tailscale address.
pub fn find_host(query: &str) -> Option<SavedHost> {
    saved_hosts().into_iter().find(|h| h.matches(query))
}

/// Saves a pairing, replacing any older one for the same host and enabling
/// local-without-Tailscale connections for it.
pub fn remember_host(mut host: SavedHost) -> Result<()> {
    crate::lan::check_certificate(&host.certificate)?;
    host.enabled = true;
    write_host(&viewer_path()?, host, false)
}

/// Updates a pairing's addresses, certificate and key while preserving the
/// user's `enabled` choice if this host was already saved.
pub fn refresh_host(host: SavedHost) -> Result<()> {
    crate::lan::check_certificate(&host.certificate)?;
    write_host(&viewer_path()?, host, true)
}

/// Enables or disables local-without-Tailscale connections for a previously
/// paired host. Returns `Ok(true)` if a saved entry was found.
pub fn set_enabled(query: &str, enabled: bool) -> Result<bool> {
    set_enabled_in(&viewer_path()?, query, enabled)
}

fn read_hosts(path: &Path) -> Vec<SavedHost> {
    read_bounded(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<SavedHost>>(&bytes).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|host| crate::lan::check_certificate(&host.certificate).is_ok())
        .collect()
}

fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    let meta = fs::metadata(path)?;
    ensure!(
        meta.len() <= MAX_PAIRING_FILE,
        "{} is too large to be a LAN pairing file",
        path.display()
    );
    Ok(fs::read(path)?)
}

fn is_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

fn with_viewer_lock<T>(path: &Path, action: impl FnOnce() -> Result<T>) -> Result<T> {
    // Each viewer has its own process. Protect the whole read-modify-write
    // so two viewers pairing with different hosts keep both entries.
    let dir = path.parent().context("missing LAN pairing directory")?;
    settings::ensure_private_dir(dir)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(dir.join(VIEWER_LOCK))?;
    // Keep the lock file in place so all writers lock the same file, even
    // while another viewer is between opening it and acquiring the lock.
    let deadline = Instant::now() + VIEWER_LOCK_TIMEOUT;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                anyhow::ensure!(
                    !remaining.is_zero(),
                    "timed out waiting to save LAN pairings"
                );
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    action()
}

fn write_host(path: &Path, mut host: SavedHost, preserve_enabled: bool) -> Result<()> {
    with_viewer_lock(path, || {
        let mut hosts = read_hosts(path);
        if preserve_enabled
            && let Some(existing) = hosts.iter().find(|h| {
                h.name.eq_ignore_ascii_case(&host.name)
                    || (host.tailscale.is_some() && h.tailscale == host.tailscale)
            })
        {
            host.enabled = existing.enabled;
        }
        if hosts.contains(&host) {
            return Ok(());
        }
        hosts.retain(|h| {
            !h.name.eq_ignore_ascii_case(&host.name)
                && !(host.tailscale.is_some() && h.tailscale == host.tailscale)
        });
        hosts.push(host);
        hosts.sort_by_key(|h| h.name.to_ascii_lowercase());
        save(path, &hosts)
    })
}

fn set_enabled_in(path: &Path, query: &str, enabled: bool) -> Result<bool> {
    with_viewer_lock(path, || {
        let mut hosts = read_hosts(path);
        let mut found = false;
        let mut changed = false;
        for host in &mut hosts {
            if host.matches(query) {
                found = true;
                if host.enabled != enabled {
                    host.enabled = enabled;
                    changed = true;
                }
            }
        }
        if changed {
            save(path, &hosts)?;
        }
        Ok(found)
    })
}

fn save(path: &Path, value: &impl Serialize) -> Result<()> {
    // Keep the data folder owner-only; `atomic_write` then uses a temp file
    // only this user can read for the key material and host certificate.
    if let Some(dir) = path.parent() {
        settings::ensure_private_dir(dir)?;
    }
    settings::atomic_write(path, |f| Ok(serde_json::to_writer_pretty(f, value)?))?;
    settings::ensure_private_file(path)
}

fn random() -> Result<LanTicket> {
    let mut key = [0; 32];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut key)
        .map_err(|_| anyhow!("could not generate a LAN key"))?;
    Ok(LanTicket(key))
}

fn sha256(bytes: &[u8]) -> Vec<u8> {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .to_vec()
}

/// Constant-time equality for digests of LAN keys.
fn eq_secret(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b) {
        diff |= left ^ right;
    }
    diff == 0
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

mod hex {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::to_hex(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        super::from_hex(&String::deserialize(d)?).ok_or_else(|| D::Error::custom("bad hex"))
    }
}

mod hex_array {
    use serde::{Deserializer, Serializer, de::Error};

    use crate::proto::LanTicket;

    pub fn serialize<S: Serializer>(ticket: &LanTicket, s: S) -> Result<S::Ok, S::Error> {
        super::hex::serialize(ticket.as_bytes(), s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<LanTicket, D::Error> {
        let bytes: [u8; 32] = super::hex::deserialize(d)?
            .try_into()
            .map_err(|_| D::Error::custom("a key is 32 bytes"))?;
        Ok(LanTicket(bytes))
    }
}

mod hex_list {
    use serde::{Deserialize, Deserializer, Serializer, de::Error, ser::SerializeSeq};

    pub fn serialize<S: Serializer>(list: &[Vec<u8>], s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(list.len()))?;
        for bytes in list {
            seq.serialize_element(&super::to_hex(bytes))?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Vec<u8>>, D::Error> {
        Vec::<String>::deserialize(d)?
            .iter()
            .map(|t| super::from_hex(t).ok_or_else(|| D::Error::custom("bad hex")))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_keys_survive_a_restart_and_rotate() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(HOST_FILE);
        let keys = HostKeys::load_from(Some(path.clone()))?;
        keys.adopt(7, "studio");
        let first = keys.issue("viewer", "n1")?;
        assert_eq!(keys.device_for(&first).as_deref(), Some("viewer"));
        assert_eq!(keys.device_for(&LanTicket::default()), None);

        let reloaded = HostKeys::load_from(Some(path.clone()))?;
        assert_eq!(reloaded.certificate(), keys.certificate());
        assert_eq!(reloaded.name(), "studio");
        assert_eq!(reloaded.device_for(&first).as_deref(), Some("viewer"));
        // The file holds hashes, never the key itself.
        assert!(!fs::read_to_string(&path)?.contains(&to_hex(first.as_bytes())));

        let later: Vec<_> = (0..KEYS_PER_DEVICE)
            .map(|_| reloaded.issue("viewer", "n1"))
            .collect::<Result<_>>()?;
        assert_eq!(reloaded.device_for(&first), None, "oldest key dropped");
        assert!(later.iter().all(|k| reloaded.device_for(k).is_some()));

        reloaded.adopt(8, "studio");
        assert!(!reloaded.has_keys(), "a new Tailscale user starts over");
        Ok(())
    }

    #[test]
    fn oversized_host_file_does_not_regenerate_identity() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(HOST_FILE);
        let keys = HostKeys::load_from(Some(path.clone()))?;
        keys.adopt(7, "studio");
        let key = keys.issue("viewer", "n1")?;
        let before = fs::read(&path)?;
        fs::write(&path, vec![b'x'; MAX_PAIRING_FILE as usize + 1])?;
        assert!(
            HostKeys::load_from(Some(path.clone())).is_err(),
            "oversized lan-host.json must fail closed"
        );
        assert_eq!(fs::read(&path)?, vec![b'x'; MAX_PAIRING_FILE as usize + 1]);
        // Restore a readable file and confirm the earlier write was the only
        // content we kept from this test's successful save path.
        fs::write(&path, &before)?;
        let reloaded = HostKeys::load_from(Some(path))?;
        assert_eq!(reloaded.device_for(&key).as_deref(), Some("viewer"));
        Ok(())
    }

    #[test]
    fn devices_that_leave_the_tailnet_lose_their_keys() -> Result<()> {
        let keys = HostKeys::ephemeral();
        keys.adopt(7, "studio");
        let laptop = keys.issue("laptop", "n1")?;
        let renamed = keys.issue("old-name", "n2")?;
        // Saved by a version that didn't record node IDs.
        let legacy = keys.issue("desktop", "")?;
        let stolen = keys.issue("stolen", "n4")?;
        let tagged = keys.issue("server", "n5")?;

        let status = |peers: &str| -> tailnet::Status {
            serde_json::from_str(&format!(
                r#"{{"BackendState":"Running","Self":{{"ID":"n0","HostName":"studio","UserID":7}},"Peer":{peers}}}"#
            ))
            .unwrap()
        };
        // Tailscale without its network map yet changes nothing.
        keys.revoke_departed(&status("null"));
        assert!(keys.device_for(&stolen).is_some());

        keys.revoke_departed(&status(
            r#"{
              "a":{"ID":"n1","HostName":"laptop","UserID":7},
              "b":{"ID":"n2","HostName":"new-name","UserID":7},
              "c":{"ID":"n3","HostName":"desktop","UserID":7},
              "e":{"ID":"n5","HostName":"server","UserID":7,"Tags":["tag:server"]},
              "f":{"ID":"n6","HostName":"stolen","UserID":8}}"#,
        ));
        assert_eq!(keys.device_for(&laptop).as_deref(), Some("laptop"));
        assert_eq!(keys.device_for(&renamed).as_deref(), Some("old-name"));
        assert_eq!(keys.device_for(&legacy).as_deref(), Some("desktop"));
        assert_eq!(keys.device_for(&stolen), None, "removed from the tailnet");
        assert_eq!(
            keys.device_for(&tagged),
            None,
            "tagged devices aren't yours"
        );

        // Pairing again adds the node ID to a legacy entry.
        let again = keys.issue("desktop", "n3")?;
        assert!(keys.device_for(&legacy).is_some() && keys.device_for(&again).is_some());
        Ok(())
    }

    #[test]
    fn viewer_replaces_a_hosts_older_pairing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(VIEWER_FILE);
        let host = |key: u8, address: &str| SavedHost {
            name: "Studio".into(),
            dns: "studio.tail1234.ts.net".into(),
            os: "linux".into(),
            tailscale: Some("100.64.0.9".parse().unwrap()),
            addresses: vec![address.parse().unwrap()],
            wired_addresses: Vec::new(),
            wifi_addresses: Vec::new(),
            certificate: vec![1, 2, 3],
            key: LanTicket([key; 32]),
            enabled: true,
        };
        write_host(&path, host(1, "192.168.1.6"), false)?;
        write_host(&path, host(2, "192.168.1.7"), false)?;
        let hosts = read_hosts(&path);
        assert_eq!(hosts, [host(2, "192.168.1.7")]);
        for query in ["studio", "studio.tail1234.ts.net.", "100.64.0.9"] {
            assert!(hosts[0].matches(query), "{query}");
        }
        assert!(!hosts[0].matches("workshop"));
        Ok(())
    }

    #[test]
    fn saving_a_pairing_times_out_when_another_viewer_holds_the_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(VIEWER_FILE);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join(VIEWER_LOCK))?;
        lock.lock()?;
        let host = SavedHost {
            name: "studio".into(),
            dns: String::new(),
            os: "linux".into(),
            tailscale: None,
            addresses: vec![Ipv4Addr::new(192, 168, 1, 2)],
            wired_addresses: Vec::new(),
            wifi_addresses: Vec::new(),
            certificate: vec![1],
            key: LanTicket([1; 32]),
            enabled: true,
        };

        let err = write_host(&path, host.clone(), false).unwrap_err();
        assert!(
            err.to_string()
                .contains("timed out waiting to save LAN pairings")
        );
        assert!(!path.exists());

        lock.unlock()?;
        write_host(&path, host.clone(), false)?;
        assert_eq!(read_hosts(&path), [host]);
        Ok(())
    }

    #[test]
    fn concurrent_viewers_keep_every_hosts_pairing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = &dir.path().join(VIEWER_FILE);
        // Few enough writers that the lock wait doesn't run out on a busy disk.
        let hosts: Vec<_> = (1..=3)
            .map(|n| SavedHost {
                name: format!("host-{n}"),
                dns: String::new(),
                os: "linux".into(),
                tailscale: None,
                addresses: vec![Ipv4Addr::new(192, 168, 1, n)],
                wired_addresses: Vec::new(),
                wifi_addresses: Vec::new(),
                certificate: vec![n],
                key: LanTicket([n; 32]),
                enabled: true,
            })
            .collect();
        let ready = &std::sync::Barrier::new(hosts.len());
        std::thread::scope(|scope| {
            let writers: Vec<_> = hosts
                .iter()
                .cloned()
                .map(|host| {
                    scope.spawn(move || {
                        ready.wait();
                        write_host(path, host, false)
                    })
                })
                .collect();
            for writer in writers {
                writer.join().unwrap()?;
            }
            anyhow::Ok(())
        })?;
        assert_eq!(read_hosts(path), hosts);
        Ok(())
    }

    #[test]
    fn saved_host_enabled_toggle_is_preserved_across_refreshes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(VIEWER_FILE);
        let make = |ip: &str, key: u8| SavedHost {
            name: "studio".into(),
            dns: "studio.tail1234.ts.net".into(),
            os: "linux".into(),
            tailscale: Some("100.64.0.9".parse().unwrap()),
            addresses: vec![ip.parse().unwrap()],
            wired_addresses: Vec::new(),
            wifi_addresses: Vec::new(),
            certificate: vec![1, 2, 3],
            key: LanTicket([key; 32]),
            enabled: true,
        };
        write_host(&path, make("192.168.1.6", 1), true)?;
        assert!(read_hosts(&path)[0].enabled);

        assert!(set_enabled_in(&path, "studio", false)?);
        assert!(!read_hosts(&path)[0].enabled);

        // Background refresh updates the address/key without re-enabling.
        write_host(&path, make("192.168.1.20", 2), true)?;
        let hosts = read_hosts(&path);
        assert_eq!(hosts[0].addresses, vec![Ipv4Addr::new(192, 168, 1, 20)]);
        assert!(!hosts[0].enabled);

        // Explicit remember (preserve_enabled = false) re-enables.
        write_host(&path, make("192.168.1.21", 3), false)?;
        assert!(read_hosts(&path)[0].enabled);
        Ok(())
    }

    #[test]
    fn older_saved_hosts_json_defaults_enabled_to_true() {
        let json = r#"[{
            "name": "studio",
            "addresses": ["192.168.1.6"],
            "certificate": "010203",
            "key": "0101010101010101010101010101010101010101010101010101010101010101"
        }]"#;
        let parsed: Vec<SavedHost> = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].enabled);
    }
}
