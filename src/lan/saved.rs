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

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::proto::LanTicket;
use crate::{settings, tailnet};

const HOST_FILE: &str = "lan-host.json";
const VIEWER_FILE: &str = "lan-hosts.json";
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
        let mut file = match path.as_deref().map(fs::read) {
            Some(Ok(bytes)) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                log::warn!("ignoring unreadable saved LAN pairings: {e}");
                HostFile::default()
            }),
            _ => HostFile::default(),
        };
        if file.certificate.is_empty() || file.private_key.is_empty() {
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
        let hash = sha256(&key);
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
            entry.device = device.to_string();
            if !node.is_empty() {
                entry.node = node.to_string();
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
    pub fn device_for(&self, key: &LanTicket) -> Option<String> {
        let hash = sha256(key);
        let file = self.file.lock().unwrap();
        file.devices
            .iter()
            .find(|d| d.hashes.contains(&hash))
            .map(|d| d.device.clone())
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
    #[serde(with = "hex")]
    pub certificate: Vec<u8>,
    #[serde(with = "hex_array")]
    pub key: LanTicket,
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

/// The hosts this computer has saved LAN pairings for.
pub fn saved_hosts() -> Vec<SavedHost> {
    viewer_path().map(|p| read_hosts(&p)).unwrap_or_default()
}

/// The saved pairing for a host name, MagicDNS name or Tailscale address.
pub fn find_host(query: &str) -> Option<SavedHost> {
    saved_hosts().into_iter().find(|h| h.matches(query))
}

/// Saves a pairing, replacing any older one for the same host.
pub fn remember_host(host: SavedHost) -> Result<()> {
    write_host(&viewer_path()?, host)
}

fn read_hosts(path: &Path) -> Vec<SavedHost> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_host(path: &Path, host: SavedHost) -> Result<()> {
    // Each viewer has its own process. Protect the whole read-modify-write
    // so two viewers pairing with different hosts keep both entries.
    let dir = path.parent().context("missing LAN pairing directory")?;
    fs::create_dir_all(dir)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(VIEWER_LOCK))?;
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
    let mut hosts = read_hosts(path);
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
}

fn save(path: &Path, value: &impl Serialize) -> Result<()> {
    // `atomic_write` writes through a temporary file only this user can read.
    settings::atomic_write(path, |f| Ok(serde_json::to_writer_pretty(f, value)?))
}

fn random() -> Result<LanTicket> {
    let mut key = [0; 32];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut key)
        .map_err(|_| anyhow!("could not generate a LAN key"))?;
    Ok(key)
}

fn sha256(bytes: &[u8]) -> Vec<u8> {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .to_vec()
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

    pub fn serialize<S: Serializer>(bytes: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        super::hex::serialize(bytes, s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        super::hex::deserialize(d)?
            .try_into()
            .map_err(|_| D::Error::custom("a key is 32 bytes"))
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
        assert_eq!(keys.device_for(&[0; 32]), None);

        let reloaded = HostKeys::load_from(Some(path.clone()))?;
        assert_eq!(reloaded.certificate(), keys.certificate());
        assert_eq!(reloaded.name(), "studio");
        assert_eq!(reloaded.device_for(&first).as_deref(), Some("viewer"));
        // The file holds hashes, never the key itself.
        assert!(!fs::read_to_string(&path)?.contains(&to_hex(&first)));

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
            certificate: vec![1, 2, 3],
            key: [key; 32],
        };
        write_host(&path, host(1, "192.168.1.6"))?;
        write_host(&path, host(2, "192.168.1.7"))?;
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
            certificate: vec![1],
            key: [1; 32],
        };

        let err = write_host(&path, host.clone()).unwrap_err();
        assert!(
            err.to_string()
                .contains("timed out waiting to save LAN pairings")
        );
        assert!(!path.exists());

        lock.unlock()?;
        write_host(&path, host.clone())?;
        assert_eq!(read_hosts(&path), [host]);
        Ok(())
    }

    #[test]
    fn concurrent_viewers_keep_every_hosts_pairing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = &dir.path().join(VIEWER_FILE);
        let hosts: Vec<_> = (1..=8)
            .map(|n| SavedHost {
                name: format!("host-{n}"),
                dns: String::new(),
                os: "linux".into(),
                tailscale: None,
                addresses: vec![Ipv4Addr::new(192, 168, 1, n)],
                certificate: vec![n],
                key: [n; 32],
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
                        write_host(path, host)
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
}
