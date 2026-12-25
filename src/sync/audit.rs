//! Two-pane 1-to-1 folder audit, hash cache, baseline persistence, mirror, and merge.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::lan::Route;
use crate::proto::SyncOp;

use super::engine::Job;
use super::peer::{Options, Peer, Remote};
use super::scan::{FileFingerprint, Listing, Meta, Scan, millis, plan, same_time};
use super::server::{make_dir, remove};
use super::{PARALLEL, RETRIES};

fn sort_delete_targets(paths: &[String]) -> Vec<(&str, bool)> {
    let mut targets: Vec<(&str, bool)> = paths
        .iter()
        .map(|p| match p.strip_suffix('/') {
            Some(dir) => (dir, true),
            None => (p.as_str(), false),
        })
        .collect();
    // Delete files before folders, and deeper paths before shallower parents.
    targets.sort_by(|(a_path, a_dir), (b_path, b_dir)| {
        a_dir
            .cmp(b_dir)
            .then_with(|| b_path.len().cmp(&a_path.len()))
            .then_with(|| b_path.cmp(a_path))
    });
    targets.dedup();
    targets
}

/// Progress snapshot emitted while auditing or syncing two folders 1-to-1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSyncProgress {
    pub stage: String,
    pub done: usize,
    pub total: usize,
}

/// How two-pane 1-to-1 folder sync compares regular files present on both sides
/// at the same relative path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FolderCompareMode {
    /// Fast-match files with equal size and modification time, and compare
    /// SHA-256 digests when sizes match but timestamps differ (reusing cached
    /// digests while files remain unchanged).
    #[default]
    Standard,
    /// Compare only relative paths, entry types, and byte sizes, ignoring
    /// modification timestamps and content hashes (same-size edits are skipped
    /// and no comparison hashing is performed).
    NamesAndSizes,
    /// Hash every same-sized file on both sides by SHA-256 from disk,
    /// bypassing cached comparisons to detect silent corruption.
    DeepHash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CachedFileHash {
    fingerprint: FileFingerprint,
    sha256: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheLookup {
    Hit([u8; 32]),
    Miss,
    Changed,
}

/// Reusable SHA-256 comparison cache scoped to one `(device, local_dir, remote_dir)`
/// folder pair. Cached digests are reused only while a file's size, exact
/// modification time, and OS identity stamp match what was hashed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderSyncCache {
    pub(super) local: BTreeMap<String, CachedFileHash>,
    pub(super) remote: BTreeMap<String, CachedFileHash>,
}

impl FolderSyncCache {
    fn lookup_local(&self, path: &str, fp: FileFingerprint) -> CacheLookup {
        match self.local.get(path) {
            Some(entry) if entry.fingerprint == fp => CacheLookup::Hit(entry.sha256),
            Some(_) => CacheLookup::Changed,
            None => CacheLookup::Miss,
        }
    }

    fn lookup_remote(&self, path: &str, fp: FileFingerprint) -> CacheLookup {
        match self.remote.get(path) {
            Some(entry) if entry.fingerprint == fp => CacheLookup::Hit(entry.sha256),
            Some(_) => CacheLookup::Changed,
            None => CacheLookup::Miss,
        }
    }

    fn insert_local(&mut self, path: String, fingerprint: FileFingerprint, sha256: [u8; 32]) {
        self.local.insert(
            path,
            CachedFileHash {
                fingerprint,
                sha256,
            },
        );
    }

    fn insert_remote(&mut self, path: String, fingerprint: FileFingerprint, sha256: [u8; 32]) {
        self.remote.insert(
            path,
            CachedFileHash {
                fingerprint,
                sha256,
            },
        );
    }

    fn invalidate_local(&mut self, path: &str) {
        self.local.remove(path);
    }

    fn invalidate_remote(&mut self, path: &str) {
        self.remote.remove(path);
    }

    fn invalidate_local_tree(&mut self, root_rel: &str) {
        let prefix = format!("{root_rel}/");
        self.local
            .retain(|p, _| p != root_rel && !p.starts_with(&prefix));
    }

    fn invalidate_remote_tree(&mut self, root_rel: &str) {
        let prefix = format!("{root_rel}/");
        self.remote
            .retain(|p, _| p != root_rel && !p.starts_with(&prefix));
    }

    fn prune(&mut self, local: &Listing, remote: &Listing) {
        self.local
            .retain(|p, _| local.get(p).is_some_and(|m| !m.dir));
        self.remote
            .retain(|p, _| remote.get(p).is_some_and(|m| !m.dir));
    }
}

enum CachedPairStatus {
    Identical,
    Different,
    NeedsHash {
        cached_local: Option<[u8; 32]>,
        cached_remote: Option<[u8; 32]>,
    },
    FastMatch,
}

#[allow(clippy::too_many_arguments)]
fn classify_same_size_pair(
    path: &str,
    l_meta: Meta,
    r_meta: Meta,
    fp_l: FileFingerprint,
    fp_r: FileFingerprint,
    compare_mode: FolderCompareMode,
    force_check: bool,
    cache: &mut FolderSyncCache,
) -> CachedPairStatus {
    match compare_mode {
        FolderCompareMode::NamesAndSizes => CachedPairStatus::FastMatch,
        FolderCompareMode::DeepHash => CachedPairStatus::NeedsHash {
            cached_local: None,
            cached_remote: None,
        },
        FolderCompareMode::Standard => {
            let l_lu = cache.lookup_local(path, fp_l);
            let r_lu = cache.lookup_remote(path, fp_r);
            match (l_lu, r_lu) {
                (CacheLookup::Hit(hl), CacheLookup::Hit(hr)) => {
                    if hl == hr {
                        CachedPairStatus::Identical
                    } else {
                        CachedPairStatus::Different
                    }
                }
                (CacheLookup::Changed, _) | (_, CacheLookup::Changed) => {
                    if l_lu == CacheLookup::Changed {
                        cache.invalidate_local(path);
                    }
                    if r_lu == CacheLookup::Changed {
                        cache.invalidate_remote(path);
                    }
                    CachedPairStatus::NeedsHash {
                        cached_local: match l_lu {
                            CacheLookup::Hit(h) => Some(h),
                            _ => None,
                        },
                        cached_remote: match r_lu {
                            CacheLookup::Hit(h) => Some(h),
                            _ => None,
                        },
                    }
                }
                _ if force_check || !same_time(l_meta.modified, r_meta.modified) => {
                    CachedPairStatus::NeedsHash {
                        cached_local: match l_lu {
                            CacheLookup::Hit(h) => Some(h),
                            _ => None,
                        },
                        cached_remote: match r_lu {
                            CacheLookup::Hit(h) => Some(h),
                            _ => None,
                        },
                    }
                }
                _ => CachedPairStatus::FastMatch,
            }
        }
    }
}

/// Last-synced metadata for one regular file shared by both folders.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedFileState {
    pub bytes: u64,
    pub local_modified: i64,
    pub remote_modified: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_stamp: Option<[u8; 16]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_stamp: Option<[u8; 16]>,
}

/// Persisted baseline of common files for one `(device, local_dir, remote_dir)`
/// pair. Used on later syncs to detect which side actually changed when sizes
/// differ without trusting system clocks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderSyncBaseline {
    #[serde(default)]
    pub files: BTreeMap<String, SyncedFileState>,
    #[serde(default)]
    pub updated_unix: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FolderSyncStateStore {
    #[serde(default)]
    pairs: BTreeMap<String, FolderSyncBaseline>,
}

const MAX_SAVED_SYNC_PAIRS: usize = 200;

fn folder_sync_pair_key(device: &str, local_dir: &Path, remote_dir: &str) -> String {
    format!(
        "{}\0{}\0{}",
        device.to_ascii_lowercase(),
        local_dir.to_string_lossy(),
        remote_dir
    )
}

fn folder_sync_state_path() -> Result<PathBuf> {
    Ok(crate::settings::data_dir()?.join("folder-sync-state.json"))
}

pub(super) fn load_folder_baseline_from(
    store_path: &Path,
    device: &str,
    local_dir: &Path,
    remote_dir: &str,
) -> FolderSyncBaseline {
    let bytes = match std::fs::read(store_path) {
        Ok(b) => b,
        Err(_) => return FolderSyncBaseline::default(),
    };
    let store: FolderSyncStateStore = match serde_json::from_slice(&bytes) {
        Ok(s) => s,
        Err(e) => {
            log::warn!("ignoring unreadable folder sync state: {e}");
            return FolderSyncBaseline::default();
        }
    };
    let key = folder_sync_pair_key(device, local_dir, remote_dir);
    store.pairs.get(&key).cloned().unwrap_or_default()
}

pub(super) fn save_folder_baseline_to(
    store_path: &Path,
    device: &str,
    local_dir: &Path,
    remote_dir: &str,
    baseline: &FolderSyncBaseline,
) -> Result<()> {
    let dir = store_path
        .parent()
        .context("missing parent directory for folder sync state")?;
    crate::settings::ensure_private_dir(dir)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(dir.join("folder-sync-state.lock"))?;
    lock.lock()?;

    let mut store: FolderSyncStateStore = std::fs::read(store_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let key = folder_sync_pair_key(device, local_dir, remote_dir);
    store.pairs.insert(key, baseline.clone());
    if store.pairs.len() > MAX_SAVED_SYNC_PAIRS {
        let mut by_age: Vec<(String, i64)> = store
            .pairs
            .iter()
            .map(|(k, v)| (k.clone(), v.updated_unix))
            .collect();
        by_age.sort_by_key(|(_, ts)| *ts);
        let remove_count = store.pairs.len() - MAX_SAVED_SYNC_PAIRS;
        for (old_key, _) in by_age.into_iter().take(remove_count) {
            store.pairs.remove(&old_key);
        }
    }
    crate::settings::atomic_write(store_path, |file| {
        use std::io::Write;
        let mut writer = std::io::BufWriter::with_capacity(64 * 1024, file);
        serde_json::to_writer(&mut writer, &store)?;
        writer.flush()?;
        Ok(())
    })?;
    crate::settings::ensure_private_file(store_path)
}

fn load_folder_baseline(device: &str, local_dir: &Path, remote_dir: &str) -> FolderSyncBaseline {
    match folder_sync_state_path() {
        Ok(path) => load_folder_baseline_from(&path, device, local_dir, remote_dir),
        Err(_) => FolderSyncBaseline::default(),
    }
}

fn save_folder_baseline(
    device: &str,
    local_dir: &Path,
    remote_dir: &str,
    baseline: &FolderSyncBaseline,
) {
    match folder_sync_state_path() {
        Ok(path) => {
            if let Err(e) = save_folder_baseline_to(&path, device, local_dir, remote_dir, baseline)
            {
                log::warn!("could not save folder sync state: {e:#}");
            }
        }
        Err(e) => log::warn!("could not locate folder sync state directory: {e:#}"),
    }
}

fn is_cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed)
}

/// Unified recursive audit of a local folder and a remote folder: combines
/// content/metadata comparison, missing/extra detection, and type-mismatch
/// detection. Numbered files like `IMG (1).jpg` are treated as ordinary files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderSyncAudit {
    /// Files present on both sides that matched under `compare_mode`.
    pub verified_files: usize,
    /// Files that required SHA-256 comparison but could not be verified because
    /// remote hashing was unavailable.
    pub unverified_files: usize,
    /// Subfolders present on both sides.
    pub matched_dirs: usize,
    /// Files present on both sides with the same size but different SHA-256.
    pub content_mismatch: Vec<String>,
    /// Files present on both sides with different byte sizes.
    pub size_mismatch: Vec<String>,
    /// Relative paths that are a file on one side and a folder on the other.
    pub type_mismatch: Vec<String>,
    /// Relative paths present only on this computer.
    pub only_local: Vec<String>,
    /// Relative paths present only on the remote computer.
    pub only_remote: Vec<String>,
    /// Files that could not be hashed, read, or synced.
    pub errors: Vec<String>,
    /// `false` if the remote host is too old to support `SyncOp::Hash`.
    pub hash_supported: bool,
    /// `true` when every same-sized file was hashed by SHA-256 (deep verify);
    /// `false` otherwise.
    pub deep_verified: bool,
    /// `true` when the audit or sync stopped early due to user cancellation.
    pub cancelled: bool,
    /// Comparison policy used to produce this audit.
    pub compare_mode: FolderCompareMode,
    /// Whether the local folder had zero entries when scanned.
    pub local_empty: bool,
    /// Whether the remote folder had zero entries when scanned.
    pub remote_empty: bool,
    /// Reusable SHA-256 cache for this folder pair so subsequent sync/audit
    /// steps avoid re-hashing unchanged files.
    pub cache: FolderSyncCache,
}

impl FolderSyncAudit {
    pub fn diff_count(&self) -> usize {
        self.content_mismatch.len() + self.size_mismatch.len() + self.type_mismatch.len()
    }

    pub fn issue_count(&self) -> usize {
        self.content_mismatch.len()
            + self.size_mismatch.len()
            + self.type_mismatch.len()
            + self.only_local.len()
            + self.only_remote.len()
            + self.errors.len()
    }

    pub fn total_entries(&self) -> usize {
        self.verified_files + self.matched_dirs + self.unverified_files + self.issue_count()
    }

    /// True only when zero differences, extras, or errors exist across both
    /// trees (and, outside `NamesAndSizes` mode, remote hashing was available
    /// with zero unverified files), and the operation was not cancelled.
    pub fn is_synced(&self) -> bool {
        if self.cancelled {
            return false;
        }
        if self.compare_mode == FolderCompareMode::NamesAndSizes {
            self.issue_count() == 0
        } else {
            self.hash_supported && self.unverified_files == 0 && self.issue_count() == 0
        }
    }

    /// Percentage of entries matched (`0..=100`). Never reports 100 when any
    /// difference, extra, error, cancellation, or unverified/unsupported-hash
    /// condition exists.
    pub fn percent(&self) -> u8 {
        if self.compare_mode != FolderCompareMode::NamesAndSizes
            && (!self.hash_supported || self.unverified_files > 0)
        {
            return 0;
        }
        let total = self.total_entries();
        if total == 0 {
            return if self.cancelled { 0 } else { 100 };
        }
        let matched = self.verified_files + self.matched_dirs;
        if !self.cancelled && self.issue_count() == 0 {
            100
        } else {
            ((matched * 100) / total).min(99) as u8
        }
    }
}

/// How to resolve differing files when merging both folders without deleting
/// unique files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MergeConflict {
    #[default]
    Newer,
    Local,
    Remote,
}

/// How to resolve differences and bring both folders into 1-to-1 sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderSyncMode {
    /// Keep unique files from both sides so both folders end up 1-to-1.
    MergeBothWays { conflict: MergeConflict },
    /// Make the remote folder match the local folder 1-to-1.
    MirrorLocalToRemote,
    /// Make the local folder match the remote folder 1-to-1.
    MirrorRemoteToLocal,
}

/// Summary of a 1-to-1 folder sync operation plus the resulting sync status.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderSyncReport {
    pub copied_to_remote: usize,
    pub copied_to_local: usize,
    pub dirs_created: usize,
    pub deleted_local: usize,
    pub deleted_remote: usize,
    pub cancelled: bool,
    pub failed: Vec<String>,
    pub audit: FolderSyncAudit,
}

impl FolderSyncReport {
    fn progress(&self) -> usize {
        self.copied_to_remote
            + self.copied_to_local
            + self.dirs_created
            + self.deleted_local
            + self.deleted_remote
    }
}

/// Recursively audits `local_dir` and `remote_dir` on `device` in a single
/// session: finds missing/extra items and size/type/content mismatches.
///
/// `compare_mode` selects how same-path, same-size files are compared:
/// - `NamesAndSizes`: matches by path, type, and byte size without hashing.
/// - `Standard`: fast-matches equal size+mtime and SHA-256 checks differing
///   timestamps while reusing `prior_cache` for unchanged files.
/// - `DeepHash`: hashes every same-sized file on both sides from disk.
#[allow(clippy::too_many_arguments)]
pub async fn audit_folders(
    device: &str,
    port: u16,
    route: Route,
    local_dir: &Path,
    remote_dir: &str,
    compare_mode: FolderCompareMode,
    prior_cache: Option<FolderSyncCache>,
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(FolderSyncProgress),
) -> Result<FolderSyncAudit> {
    // Use `pull = true` so auditing opens one connection instead of unused
    // secondary multipath LAN/Wi-Fi lanes.
    let opts = Options::for_existing_pair(
        device.to_string(),
        port,
        route,
        local_dir,
        remote_dir,
        true,
        Job {
            verify: true,
            ..Default::default()
        },
    )?;
    let mut remote = Remote::connect_with_multi(&opts, false).await?;
    let mut cache = if compare_mode == FolderCompareMode::DeepHash {
        FolderSyncCache::default()
    } else {
        prior_cache.unwrap_or_default()
    };
    let mut attempts = 0u32;
    let result = loop {
        if is_cancelled(&cancel) {
            break Ok(FolderSyncAudit {
                compare_mode,
                cancelled: true,
                hash_supported: true,
                cache,
                ..Default::default()
            });
        }
        match audit_peer_folders(
            &remote.peer,
            "Verifying files…",
            compare_mode,
            &mut cache,
            &cancel,
            &mut on_progress,
        )
        .await
        {
            Ok(mut audit) => {
                audit.cache = cache;
                break Ok(audit);
            }
            Err(e) if !is_cancelled(&cancel) && remote.lost() && attempts < 2 => {
                attempts += 1;
                log::warn!("folder audit connection dropped ({e:#}), reconnecting…");
                on_progress(FolderSyncProgress {
                    stage: "Reconnecting…".to_owned(),
                    done: 0,
                    total: 0,
                });
                if let Err(re) = remote.reconnect_with_multi(&opts, false).await {
                    break Err(re.context(format!("the connection dropped ({e:#})")));
                }
            }
            Err(e) => break Err(e),
        }
    };
    remote.close().await;
    result
}

struct AuditHashTask {
    path: String,
    fp_l: FileFingerprint,
    fp_r: FileFingerprint,
    cached_local: Option<[u8; 32]>,
    cached_remote: Option<[u8; 32]>,
}

pub(super) async fn audit_peer_folders(
    peer: &Peer,
    hash_stage: &str,
    compare_mode: FolderCompareMode,
    cache: &mut FolderSyncCache,
    cancel: &AtomicBool,
    on_progress: &mut impl FnMut(FolderSyncProgress),
) -> Result<FolderSyncAudit> {
    on_progress(FolderSyncProgress {
        stage: "Listing folders…".to_owned(),
        done: 0,
        total: 0,
    });
    let (remote, local) = tokio::join!(peer.list_remote(&[]), peer.list_local(&[]));
    let (remote, local) = (remote?, local?);
    let lost = || peer.conn.close_reason().is_some();
    cache.prune(&local.entries, &remote.entries);

    let mut audit = FolderSyncAudit {
        hash_supported: true,
        deep_verified: false,
        cancelled: false,
        compare_mode,
        local_empty: local.entries.is_empty(),
        remote_empty: remote.entries.is_empty(),
        ..Default::default()
    };

    if is_cancelled(cancel) {
        audit.cancelled = true;
        return Ok(audit);
    }

    let mut to_hash: Vec<AuditHashTask> = Vec::new();
    for (path, s) in &local.entries {
        match (s.dir, remote.entries.get(path)) {
            (true, Some(d)) if d.dir => audit.matched_dirs += 1,
            (true, None) => audit.only_local.push(format!("{path}/")),
            (true, Some(_)) => audit.type_mismatch.push(path.clone()),
            (false, Some(d)) if d.dir => audit.type_mismatch.push(path.clone()),
            (false, None) => audit.only_local.push(path.clone()),
            (false, Some(d)) if d.bytes != s.bytes => audit.size_mismatch.push(path.clone()),
            (false, Some(d)) => {
                let fp_l = local.fingerprint(path, *s);
                let fp_r = remote.fingerprint(path, *d);
                match classify_same_size_pair(path, *s, *d, fp_l, fp_r, compare_mode, false, cache)
                {
                    CachedPairStatus::Identical | CachedPairStatus::FastMatch => {
                        audit.verified_files += 1;
                    }
                    CachedPairStatus::Different => {
                        audit.content_mismatch.push(path.clone());
                    }
                    CachedPairStatus::NeedsHash {
                        cached_local,
                        cached_remote,
                    } => {
                        to_hash.push(AuditHashTask {
                            path: path.clone(),
                            fp_l,
                            fp_r,
                            cached_local,
                            cached_remote,
                        });
                    }
                }
            }
        }
    }
    for (path, d) in &remote.entries {
        if !local.entries.contains_key(path) {
            if d.dir {
                audit.only_remote.push(format!("{path}/"));
            } else {
                audit.only_remote.push(path.clone());
            }
        }
    }

    let total_hash = to_hash.len();
    let mut checked = 0usize;
    if total_hash > 0 && audit.hash_supported {
        on_progress(FolderSyncProgress {
            stage: hash_stage.to_owned(),
            done: 0,
            total: total_hash,
        });
    }

    let mut queue = to_hash.into_iter();
    let mut running = tokio::task::JoinSet::new();
    let mut dropped = None;
    loop {
        while running.len() < PARALLEL
            && dropped.is_none()
            && audit.hash_supported
            && !is_cancelled(cancel)
        {
            let Some(task) = queue.next() else {
                break;
            };
            let peer = peer.clone();
            running.spawn(async move {
                let (local_res, remote_res) = tokio::join!(
                    async {
                        match task.cached_local {
                            Some(h) => Ok((h, false)),
                            None => peer.hash_local_checked(&task.path, task.fp_l).await,
                        }
                    },
                    async {
                        match task.cached_remote {
                            Some(h) => Ok((Some(h), false)),
                            None => peer
                                .hash_remote_sized(&task.path, task.fp_r.bytes)
                                .await
                                .map(|h| (h, true)),
                        }
                    }
                );
                (task, local_res, remote_res)
            });
        }
        let Some(joined) = running.join_next().await else {
            break;
        };
        let (task, local_res, remote_res) = joined?;
        checked += 1;
        if let Ok((digest, true)) = &local_res {
            cache.insert_local(task.path.clone(), task.fp_l, *digest);
        }
        if let Ok((Some(digest), true)) = &remote_res {
            cache.insert_remote(task.path.clone(), task.fp_r, *digest);
        }
        match (local_res, remote_res) {
            (Ok((local_hash, _)), Ok((Some(remote_hash), _))) => {
                if local_hash == remote_hash {
                    audit.verified_files += 1;
                } else {
                    audit.content_mismatch.push(task.path);
                }
            }
            (_, Ok((None, _))) => {
                audit.hash_supported = false;
                audit.unverified_files += 1;
            }
            (_, Err(e)) if lost() => {
                dropped.get_or_insert(e);
            }
            (Err(e), _) | (_, Err(e)) => {
                audit.errors.push(format!("{}: {e:#}", task.path));
            }
        }
        on_progress(FolderSyncProgress {
            stage: hash_stage.to_owned(),
            done: checked,
            total: total_hash,
        });
    }
    if let Some(e) = dropped {
        return Err(e);
    }
    if is_cancelled(cancel) {
        audit.cancelled = true;
    } else if !audit.hash_supported {
        audit.unverified_files += queue.len();
    }
    audit.content_mismatch.sort();
    audit.errors.sort();
    audit.deep_verified = compare_mode == FolderCompareMode::DeepHash
        && !audit.cancelled
        && audit.hash_supported
        && audit.unverified_files == 0;

    Ok(audit)
}

/// Resolves folder differences according to `mode` and `compare_mode` in a
/// single pass (no post-sync verify listing), reconnecting if the connection
/// drops part-way, remembering common files for this folder pair, and stopping
/// cleanly after in-flight transfers when `cancel` is set.
#[allow(clippy::too_many_arguments)]
pub async fn sync_folders_1to1(
    device: &str,
    port: u16,
    route: Route,
    local_dir: &Path,
    remote_dir: &str,
    mode: FolderSyncMode,
    compare_mode: FolderCompareMode,
    force_copy: &[String],
    prior_cache: Option<FolderSyncCache>,
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(FolderSyncProgress),
) -> Result<FolderSyncReport> {
    let pull = matches!(mode, FolderSyncMode::MirrorRemoteToLocal);
    let opts = Options::for_existing_pair(
        device.to_string(),
        port,
        route,
        local_dir,
        remote_dir,
        pull,
        Job {
            delete: true,
            verify: true,
            ..Default::default()
        },
    )?;

    let device_owned = device.to_owned();
    let local_owned = local_dir.to_path_buf();
    let remote_owned = remote_dir.to_owned();
    let mut baseline = tokio::task::spawn_blocking(move || {
        load_folder_baseline(&device_owned, &local_owned, &remote_owned)
    })
    .await
    .unwrap_or_default();

    let mut remote = Remote::connect_with_multi(&opts, true).await?;
    let mut report = FolderSyncReport::default();
    let mut cache = prior_cache.unwrap_or_default();
    let mut stuck = 0u32;
    let force_set: BTreeSet<&str> = force_copy.iter().map(String::as_str).collect();

    let result = loop {
        if is_cancelled(&cancel) {
            report.cancelled = true;
            report.audit.cancelled = true;
            report.audit.compare_mode = compare_mode;
            break Ok(());
        }
        let before = report.progress();
        report.failed.clear();
        let res = sync_peer_folders_1to1(
            &remote.peer,
            mode,
            compare_mode,
            &force_set,
            &mut cache,
            &mut baseline,
            &cancel,
            &mut report,
            &mut on_progress,
        )
        .await;
        match res {
            Ok(()) => break Ok(()),
            Err(e) if !is_cancelled(&cancel) && remote.lost() => {
                stuck = if report.progress() > before {
                    1
                } else {
                    stuck + 1
                };
                if stuck > RETRIES {
                    break Err(e.context(format!(
                        "the connection dropped {RETRIES} times without getting further"
                    )));
                }
                log::warn!("1-to-1 sync connection dropped ({e:#}), reconnecting…");
                on_progress(FolderSyncProgress {
                    stage: "Reconnecting…".to_owned(),
                    done: 0,
                    total: 0,
                });
                if let Err(re) = remote.reconnect_with_multi(&opts, true).await {
                    break Err(re.context(format!(
                        "the connection dropped ({e:#}) and did not come back"
                    )));
                }
            }
            Err(e) => break Err(e),
        }
    };
    remote.close().await;
    result?;

    let device_save = device.to_owned();
    let local_save = local_dir.to_path_buf();
    let remote_save = remote_dir.to_owned();
    let baseline_save = baseline;
    let _ = tokio::task::spawn_blocking(move || {
        save_folder_baseline(&device_save, &local_save, &remote_save, &baseline_save);
    })
    .await;

    report.audit.cache = cache;
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
async fn delete_local_files_parallel(
    local: &Arc<PathBuf>,
    paths: Vec<String>,
    stage: &str,
    done: &mut usize,
    total: usize,
    post_local: &mut Listing,
    cache: &mut FolderSyncCache,
    cancel: &AtomicBool,
    report: &mut FolderSyncReport,
    on_progress: &mut impl FnMut(FolderSyncProgress),
) {
    let mut queue = paths.into_iter();
    let mut running = tokio::task::JoinSet::new();
    loop {
        while running.len() < PARALLEL && !is_cancelled(cancel) {
            let Some(path) = queue.next() else {
                break;
            };
            let local = local.clone();
            running.spawn(async move {
                let res = remove(&local, &path, false).await;
                (path, res)
            });
        }
        let Some(joined) = running.join_next().await else {
            break;
        };
        match joined {
            Ok((path, Ok(()))) => {
                post_local.remove(&path);
                cache.invalidate_local(&path);
                report.deleted_local += 1;
            }
            Ok((path, Err(e))) => report
                .failed
                .push(format!("could not delete {path}: {e:#}")),
            Err(e) => report.failed.push(format!("delete task failed: {e}")),
        }
        *done += 1;
        on_progress(FolderSyncProgress {
            stage: stage.to_owned(),
            done: *done,
            total,
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn delete_remote_files_parallel(
    peer: &Peer,
    paths: Vec<String>,
    stage: &str,
    done: &mut usize,
    total: usize,
    post_remote: &mut Listing,
    cache: &mut FolderSyncCache,
    cancel: &AtomicBool,
    report: &mut FolderSyncReport,
    on_progress: &mut impl FnMut(FolderSyncProgress),
) -> Result<()> {
    let lost = || peer.conn.close_reason().is_some();
    let mut queue = paths.into_iter();
    let mut running = tokio::task::JoinSet::new();
    let mut dropped = None;
    loop {
        while running.len() < PARALLEL && dropped.is_none() && !is_cancelled(cancel) {
            let Some(path) = queue.next() else {
                break;
            };
            let peer = peer.clone();
            running.spawn(async move {
                let res = peer
                    .simple(SyncOp::Delete {
                        path: path.clone(),
                        dir: false,
                    })
                    .await;
                (path, res)
            });
        }
        let Some(joined) = running.join_next().await else {
            break;
        };
        let (path, res) = joined?;
        match res {
            Ok(()) => {
                post_remote.remove(&path);
                cache.invalidate_remote(&path);
                report.deleted_remote += 1;
            }
            Err(e) if lost() => {
                dropped.get_or_insert(e);
            }
            Err(e) => report
                .failed
                .push(format!("could not delete {path}: {e:#}")),
        }
        *done += 1;
        on_progress(FolderSyncProgress {
            stage: stage.to_owned(),
            done: *done,
            total,
        });
    }
    if let Some(e) = dropped {
        return Err(e);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_post_sync_audit(
    post_local: &Listing,
    post_remote: &Listing,
    compare_mode: FolderCompareMode,
    hash_supported: bool,
    cancelled: bool,
    unverified_paths: &BTreeSet<String>,
    unresolved_content_mismatch: &BTreeSet<String>,
    errors: Vec<String>,
) -> FolderSyncAudit {
    let mut audit = FolderSyncAudit {
        hash_supported,
        deep_verified: false,
        cancelled,
        compare_mode,
        local_empty: post_local.is_empty(),
        remote_empty: post_remote.is_empty(),
        errors,
        ..Default::default()
    };
    for (path, l_meta) in post_local {
        match (l_meta.dir, post_remote.get(path)) {
            (true, Some(r_meta)) if r_meta.dir => audit.matched_dirs += 1,
            (true, None) => audit.only_local.push(format!("{path}/")),
            (true, Some(_)) => audit.type_mismatch.push(path.clone()),
            (false, Some(r_meta)) if r_meta.dir => audit.type_mismatch.push(path.clone()),
            (false, None) => audit.only_local.push(path.clone()),
            (false, Some(r_meta)) if r_meta.bytes != l_meta.bytes => {
                audit.size_mismatch.push(path.clone());
            }
            (false, Some(_)) => {
                if compare_mode != FolderCompareMode::NamesAndSizes
                    && unverified_paths.contains(path)
                {
                    audit.unverified_files += 1;
                } else if compare_mode != FolderCompareMode::NamesAndSizes
                    && unresolved_content_mismatch.contains(path)
                {
                    audit.content_mismatch.push(path.clone());
                } else {
                    audit.verified_files += 1;
                }
            }
        }
    }
    for (path, r_meta) in post_remote {
        if !post_local.contains_key(path) {
            if r_meta.dir {
                audit.only_remote.push(format!("{path}/"));
            } else {
                audit.only_remote.push(path.clone());
            }
        }
    }
    audit.content_mismatch.sort();
    audit.errors.sort();
    audit
}

fn update_baseline_after_sync(
    baseline: &mut FolderSyncBaseline,
    initial_local: &Scan,
    initial_remote: &Scan,
    post_local: &Listing,
    post_remote: &Listing,
    pushed: &BTreeSet<String>,
    pulled: &BTreeSet<String>,
) {
    baseline
        .files
        .retain(|p, _| post_local.contains_key(p) || post_remote.contains_key(p));
    for (path, &l_meta) in post_local {
        if l_meta.dir {
            continue;
        }
        let Some(&r_meta) = post_remote.get(path) else {
            continue;
        };
        if r_meta.dir || l_meta.bytes != r_meta.bytes {
            continue;
        }
        let local_stamp = if pulled.contains(path) {
            None
        } else {
            initial_local.stamps.get(path).copied()
        };
        let remote_stamp = if pushed.contains(path) {
            None
        } else {
            initial_remote.stamps.get(path).copied()
        };
        baseline.files.insert(
            path.clone(),
            SyncedFileState {
                bytes: l_meta.bytes,
                local_modified: l_meta.modified,
                remote_modified: r_meta.modified,
                local_stamp,
                remote_stamp,
            },
        );
    }
    baseline.updated_unix = millis(SystemTime::now()) / 1000;
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn sync_peer_folders_1to1(
    peer: &Peer,
    mode: FolderSyncMode,
    compare_mode: FolderCompareMode,
    force_copy: &BTreeSet<&str>,
    cache: &mut FolderSyncCache,
    baseline: &mut FolderSyncBaseline,
    cancel: &AtomicBool,
    report: &mut FolderSyncReport,
    on_progress: &mut impl FnMut(FolderSyncProgress),
) -> Result<()> {
    // Apply reuses the cache in Standard mode (including after an explicit
    // DeepHash audit) and skips all comparison hashing in NamesAndSizes.
    let effective_mode = match compare_mode {
        FolderCompareMode::NamesAndSizes => FolderCompareMode::NamesAndSizes,
        FolderCompareMode::Standard | FolderCompareMode::DeepHash => FolderCompareMode::Standard,
    };
    let mut apply_hash_supported = true;

    let audit = match mode {
        FolderSyncMode::MirrorLocalToRemote => {
            mirror_one_way(
                peer,
                false,
                effective_mode,
                force_copy,
                cache,
                baseline,
                cancel,
                &mut apply_hash_supported,
                report,
                on_progress,
            )
            .await?
        }
        FolderSyncMode::MirrorRemoteToLocal => {
            mirror_one_way(
                peer,
                true,
                effective_mode,
                force_copy,
                cache,
                baseline,
                cancel,
                &mut apply_hash_supported,
                report,
                on_progress,
            )
            .await?
        }
        FolderSyncMode::MergeBothWays { conflict } => {
            merge_both_ways(
                peer,
                conflict,
                effective_mode,
                force_copy,
                cache,
                baseline,
                cancel,
                &mut apply_hash_supported,
                report,
                on_progress,
            )
            .await?
        }
    };
    report.audit = audit;
    Ok(())
}

struct MirrorHashTask {
    path: String,
    src_meta: Meta,
    fp_l: FileFingerprint,
    fp_r: FileFingerprint,
    cached_local: Option<[u8; 32]>,
    cached_remote: Option<[u8; 32]>,
}

#[allow(clippy::too_many_arguments)]
async fn mirror_one_way(
    peer: &Peer,
    pull: bool,
    compare_mode: FolderCompareMode,
    force_copy: &BTreeSet<&str>,
    cache: &mut FolderSyncCache,
    baseline: &mut FolderSyncBaseline,
    cancel: &AtomicBool,
    hash_supported: &mut bool,
    report: &mut FolderSyncReport,
    on_progress: &mut impl FnMut(FolderSyncProgress),
) -> Result<FolderSyncAudit> {
    on_progress(FolderSyncProgress {
        stage: "Listing folders…".to_owned(),
        done: 0,
        total: 0,
    });
    let (remote, local) = tokio::join!(peer.list_remote(&[]), peer.list_local(&[]));
    let (remote, local) = (remote?, local?);
    cache.prune(&local.entries, &remote.entries);
    let (src, dst) = if pull {
        (&remote, &local)
    } else {
        (&local, &remote)
    };
    ensure!(
        !(src.entries.is_empty() && !dst.entries.is_empty()),
        "the source folder is empty, so sync won't delete everything at the destination"
    );
    let lost = || peer.conn.close_reason().is_some();

    let mut post_local = local.entries.clone();
    let mut post_remote = remote.entries.clone();
    let mut pushed = BTreeSet::new();
    let mut pulled = BTreeSet::new();
    let mut unverified_paths = BTreeSet::new();
    let mut unresolved_content_mismatch = BTreeSet::new();

    if is_cancelled(cancel) {
        report.cancelled = true;
        return Ok(build_post_sync_audit(
            &post_local,
            &post_remote,
            compare_mode,
            *hash_supported,
            true,
            &unverified_paths,
            &unresolved_content_mismatch,
            report.failed.clone(),
        ));
    }

    let mut sync_plan = plan(&src.entries, &dst.entries, true);

    let mut to_hash: Vec<MirrorHashTask> = Vec::new();
    let mut other_copies: Vec<(String, Meta)> = Vec::new();
    let planned_paths: BTreeSet<String> = sync_plan.copy.iter().map(|(p, _)| p.clone()).collect();

    // Classify files planned for copy by `plan()`.
    for (path, src_meta) in sync_plan.copy {
        if let (Some(&l_meta), Some(&r_meta)) =
            (local.entries.get(&path), remote.entries.get(&path))
            && !l_meta.dir
            && !r_meta.dir
            && l_meta.bytes == r_meta.bytes
        {
            let fp_l = local.fingerprint(&path, l_meta);
            let fp_r = remote.fingerprint(&path, r_meta);
            match classify_same_size_pair(
                &path,
                l_meta,
                r_meta,
                fp_l,
                fp_r,
                compare_mode,
                force_copy.contains(path.as_str()),
                cache,
            ) {
                CachedPairStatus::Identical | CachedPairStatus::FastMatch => {}
                CachedPairStatus::Different => {
                    unresolved_content_mismatch.insert(path.clone());
                    other_copies.push((path, src_meta));
                }
                CachedPairStatus::NeedsHash {
                    cached_local,
                    cached_remote,
                } => to_hash.push(MirrorHashTask {
                    path,
                    src_meta,
                    fp_l,
                    fp_r,
                    cached_local,
                    cached_remote,
                }),
            }
        } else {
            other_copies.push((path, src_meta));
        }
    }

    // Also inspect same-size, same-time files that `plan()` skipped, so prior
    // Deep-verify mismatches, cached mismatches, or files modified since audit
    // are copied or rechecked (skipped in `NamesAndSizes` mode).
    if compare_mode != FolderCompareMode::NamesAndSizes {
        for (path, &src_meta) in &src.entries {
            if src_meta.dir || planned_paths.contains(path) {
                continue;
            }
            let (Some(&l_meta), Some(&r_meta)) =
                (local.entries.get(path), remote.entries.get(path))
            else {
                continue;
            };
            if l_meta.dir || r_meta.dir || l_meta.bytes != r_meta.bytes {
                continue;
            }
            let fp_l = local.fingerprint(path, l_meta);
            let fp_r = remote.fingerprint(path, r_meta);
            match classify_same_size_pair(
                path,
                l_meta,
                r_meta,
                fp_l,
                fp_r,
                compare_mode,
                force_copy.contains(path.as_str()),
                cache,
            ) {
                CachedPairStatus::Identical | CachedPairStatus::FastMatch => {}
                CachedPairStatus::Different => {
                    unresolved_content_mismatch.insert(path.clone());
                    other_copies.push((path.clone(), src_meta));
                }
                CachedPairStatus::NeedsHash {
                    cached_local,
                    cached_remote,
                } => to_hash.push(MirrorHashTask {
                    path: path.clone(),
                    src_meta,
                    fp_l,
                    fp_r,
                    cached_local,
                    cached_remote,
                }),
            }
        }
    }

    let hash_total = to_hash.len();
    if hash_total > 0 {
        let mut checked = 0usize;
        let mut unsupported = !*hash_supported;
        let mut queue = to_hash.into_iter();
        let mut running = tokio::task::JoinSet::new();
        let mut dropped = None;
        loop {
            while running.len() < PARALLEL
                && dropped.is_none()
                && !unsupported
                && !is_cancelled(cancel)
            {
                let Some(task) = queue.next() else {
                    break;
                };
                let peer = peer.clone();
                running.spawn(async move {
                    let (local_res, remote_res) = tokio::join!(
                        async {
                            match task.cached_local {
                                Some(h) => Ok((h, false)),
                                None => peer.hash_local_checked(&task.path, task.fp_l).await,
                            }
                        },
                        async {
                            match task.cached_remote {
                                Some(h) => Ok((Some(h), false)),
                                None => peer
                                    .hash_remote_sized(&task.path, task.fp_r.bytes)
                                    .await
                                    .map(|h| (h, true)),
                            }
                        }
                    );
                    (task, local_res, remote_res)
                });
            }
            let Some(joined) = running.join_next().await else {
                break;
            };
            let (task, local_res, remote_res) = joined?;
            checked += 1;
            if let Ok((digest, true)) = &local_res {
                cache.insert_local(task.path.clone(), task.fp_l, *digest);
            }
            if let Ok((Some(digest), true)) = &remote_res {
                cache.insert_remote(task.path.clone(), task.fp_r, *digest);
            }
            on_progress(FolderSyncProgress {
                stage: "Comparing file contents…".to_owned(),
                done: checked,
                total: hash_total,
            });
            match (local_res, remote_res) {
                (Ok((a, _)), Ok((Some(b), _))) if a == b => {}
                (Ok(_), Ok((Some(_), _))) => {
                    unresolved_content_mismatch.insert(task.path.clone());
                    other_copies.push((task.path, task.src_meta));
                }
                (_, Ok((None, _))) => {
                    *hash_supported = false;
                    unsupported = true;
                    unverified_paths.insert(task.path.clone());
                    other_copies.push((task.path, task.src_meta));
                }
                (_, Err(e)) if lost() => {
                    dropped.get_or_insert(e);
                }
                _ => {
                    unresolved_content_mismatch.insert(task.path.clone());
                    other_copies.push((task.path, task.src_meta));
                }
            }
        }
        if let Some(e) = dropped {
            return Err(e);
        }
        if is_cancelled(cancel) {
            report.cancelled = true;
            update_baseline_after_sync(
                baseline,
                &local,
                &remote,
                &post_local,
                &post_remote,
                &pushed,
                &pulled,
            );
            return Ok(build_post_sync_audit(
                &post_local,
                &post_remote,
                compare_mode,
                *hash_supported,
                true,
                &unverified_paths,
                &unresolved_content_mismatch,
                report.failed.clone(),
            ));
        }
        if unsupported {
            for task in queue {
                unverified_paths.insert(task.path.clone());
                other_copies.push((task.path, task.src_meta));
            }
        }
    }
    sync_plan.copy = other_copies;

    let del_total = sync_plan.delete.len();
    let copy_total = sync_plan.copy.len();
    let total_ops = del_total + copy_total;
    let mut op_done = 0usize;

    let (delete_files, delete_dirs): (Vec<_>, Vec<_>) =
        sync_plan.delete.into_iter().partition(|(_, dir)| !*dir);
    let file_paths: Vec<String> = delete_files.into_iter().map(|(p, _)| p).collect();
    if total_ops > 0 {
        on_progress(FolderSyncProgress {
            stage: if del_total > 0 {
                "Removing extras…".to_owned()
            } else if pull {
                "Downloading files…".to_owned()
            } else {
                "Sending files…".to_owned()
            },
            done: 0,
            total: total_ops,
        });
    }
    if pull {
        delete_local_files_parallel(
            &peer.local,
            file_paths,
            "Removing extras…",
            &mut op_done,
            total_ops,
            &mut post_local,
            cache,
            cancel,
            report,
            on_progress,
        )
        .await;
    } else {
        delete_remote_files_parallel(
            peer,
            file_paths,
            "Removing extras…",
            &mut op_done,
            total_ops,
            &mut post_remote,
            cache,
            cancel,
            report,
            on_progress,
        )
        .await?;
    }
    for (path, _) in delete_dirs {
        if is_cancelled(cancel) {
            break;
        }
        let res = if pull {
            remove(&peer.local, &path, true).await
        } else {
            peer.simple(SyncOp::Delete {
                path: path.clone(),
                dir: true,
            })
            .await
        };
        match res {
            Ok(()) => {
                let prefix = format!("{path}/");
                if pull {
                    post_local.retain(|p, _| p != &path && !p.starts_with(&prefix));
                    cache.invalidate_local_tree(&path);
                    report.deleted_local += 1;
                } else {
                    post_remote.retain(|p, _| p != &path && !p.starts_with(&prefix));
                    cache.invalidate_remote_tree(&path);
                    report.deleted_remote += 1;
                }
            }
            Err(e) if !pull && lost() => return Err(e),
            Err(e) => report
                .failed
                .push(format!("could not delete {path}: {e:#}")),
        }
        op_done += 1;
        on_progress(FolderSyncProgress {
            stage: "Removing extras…".to_owned(),
            done: op_done,
            total: total_ops,
        });
    }

    if !is_cancelled(cancel) {
        for path in &sync_plan.mkdir {
            if is_cancelled(cancel) {
                break;
            }
            let res = if pull {
                make_dir(&peer.local, path).await
            } else {
                peer.simple(SyncOp::MakeDir { path: path.clone() }).await
            };
            match res {
                Ok(()) => {
                    if pull {
                        post_local.insert(path.clone(), Meta::DIR);
                    } else {
                        post_remote.insert(path.clone(), Meta::DIR);
                    }
                    report.dirs_created += 1;
                }
                Err(e) if !pull && lost() => return Err(e),
                Err(e) => report
                    .failed
                    .push(format!("could not create {path}/: {e:#}")),
            }
        }
    }

    let stage = if pull {
        "Downloading files…"
    } else {
        "Sending files…"
    };
    if !is_cancelled(cancel) && copy_total > 0 {
        let mut queue = sync_plan.copy.into_iter();
        let mut running = tokio::task::JoinSet::new();
        let mut dropped = None;
        loop {
            while running.len() < PARALLEL && dropped.is_none() && !is_cancelled(cancel) {
                let Some((path, meta)) = queue.next() else {
                    break;
                };
                let peer = peer.clone();
                running.spawn(async move {
                    let res = if pull {
                        peer.get(&path, meta, None).await.map(|()| meta.bytes)
                    } else {
                        peer.put(&path, meta.bytes, false, None, None).await
                    };
                    (path, meta, res)
                });
            }
            let Some(joined) = running.join_next().await else {
                break;
            };
            let (path, meta, res) = joined?;
            op_done += 1;
            match res {
                Ok(copied_bytes) => {
                    let updated = Meta {
                        dir: false,
                        bytes: copied_bytes,
                        modified: meta.modified,
                    };
                    unresolved_content_mismatch.remove(&path);
                    unverified_paths.remove(&path);
                    if pull {
                        post_local.insert(path.clone(), updated);
                        pulled.insert(path.clone());
                        cache.invalidate_local(&path);
                        report.copied_to_local += 1;
                    } else {
                        post_remote.insert(path.clone(), updated);
                        pushed.insert(path.clone());
                        cache.invalidate_remote(&path);
                        report.copied_to_remote += 1;
                    }
                }
                Err(e) if lost() => {
                    dropped.get_or_insert(e);
                }
                Err(e) => report.failed.push(format!("could not sync {path}: {e:#}")),
            }
            on_progress(FolderSyncProgress {
                stage: stage.to_owned(),
                done: op_done,
                total: total_ops,
            });
        }
        if let Some(e) = dropped {
            return Err(e);
        }
    }

    let cancelled = is_cancelled(cancel);
    if cancelled {
        report.cancelled = true;
    }
    update_baseline_after_sync(
        baseline,
        &local,
        &remote,
        &post_local,
        &post_remote,
        &pushed,
        &pulled,
    );
    Ok(build_post_sync_audit(
        &post_local,
        &post_remote,
        compare_mode,
        *hash_supported,
        cancelled,
        &unverified_paths,
        &unresolved_content_mismatch,
        report.failed.clone(),
    ))
}

fn collect_tree_paths(entries: &Listing, root_rel: &str) -> Vec<String> {
    let prefix = format!("{root_rel}/");
    let mut paths = Vec::new();
    for (p, m) in entries.range(root_rel.to_owned()..) {
        if p.as_str() == root_rel || p.starts_with(&prefix) {
            paths.push(if m.dir { format!("{p}/") } else { p.clone() });
        } else if p.as_str() > prefix.as_str() {
            break;
        }
    }
    paths
}

async fn delete_tree_with<F, Fut>(
    entries: &Listing,
    root_rel: &str,
    mut delete_one: F,
) -> (Vec<String>, Vec<String>)
where
    F: FnMut(String, bool) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let paths = collect_tree_paths(entries, root_rel);
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for (rel, dir) in sort_delete_targets(&paths) {
        match delete_one(rel.to_owned(), dir).await {
            Ok(()) => removed.push(rel.to_owned()),
            Err(e) => failed.push(format!("could not delete {rel}: {e:#}")),
        }
    }
    (removed, failed)
}

async fn delete_tree_local(
    local: &Path,
    entries: &Listing,
    root_rel: &str,
) -> (Vec<String>, Vec<String>) {
    delete_tree_with(entries, root_rel, |rel, dir| async move {
        remove(local, &rel, dir).await
    })
    .await
}

async fn delete_tree_remote(
    peer: &Peer,
    entries: &Listing,
    root_rel: &str,
) -> (Vec<String>, Vec<String>) {
    delete_tree_with(entries, root_rel, |path, dir| async move {
        peer.simple(SyncOp::Delete { path, dir }).await
    })
    .await
}

struct MergeHashTask {
    path: String,
    l_meta: Meta,
    r_meta: Meta,
    fp_l: FileFingerprint,
    fp_r: FileFingerprint,
    cached_local: Option<[u8; 32]>,
    cached_remote: Option<[u8; 32]>,
}

fn side_changed_since_baseline(
    meta: Meta,
    stamp: Option<[u8; 16]>,
    base_bytes: u64,
    base_modified: i64,
    base_stamp: Option<[u8; 16]>,
) -> bool {
    if meta.bytes != base_bytes {
        return true;
    }
    if let (Some(cur), Some(prev)) = (stamp, base_stamp) {
        return cur != prev;
    }
    !same_time(meta.modified, base_modified)
}

fn merge_local_wins(
    conflict: MergeConflict,
    path: &str,
    l_meta: Meta,
    r_meta: Meta,
    fp_l: Option<FileFingerprint>,
    fp_r: Option<FileFingerprint>,
    baseline: &FolderSyncBaseline,
) -> bool {
    match conflict {
        MergeConflict::Local => true,
        MergeConflict::Remote => false,
        MergeConflict::Newer => {
            if !l_meta.dir
                && !r_meta.dir
                && let Some(base) = baseline.files.get(path)
            {
                let l_changed = side_changed_since_baseline(
                    l_meta,
                    fp_l.and_then(|f| f.stamp),
                    base.bytes,
                    base.local_modified,
                    base.local_stamp,
                );
                let r_changed = side_changed_since_baseline(
                    r_meta,
                    fp_r.and_then(|f| f.stamp),
                    base.bytes,
                    base.remote_modified,
                    base.remote_stamp,
                );
                match (l_changed, r_changed) {
                    (true, false) => return true,
                    (false, true) => return false,
                    _ => {}
                }
            }
            l_meta.modified >= r_meta.modified || same_time(l_meta.modified, r_meta.modified)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn merge_both_ways(
    peer: &Peer,
    conflict: MergeConflict,
    compare_mode: FolderCompareMode,
    force_copy: &BTreeSet<&str>,
    cache: &mut FolderSyncCache,
    baseline: &mut FolderSyncBaseline,
    cancel: &AtomicBool,
    hash_supported: &mut bool,
    report: &mut FolderSyncReport,
    on_progress: &mut impl FnMut(FolderSyncProgress),
) -> Result<FolderSyncAudit> {
    let lost = || peer.conn.close_reason().is_some();

    on_progress(FolderSyncProgress {
        stage: "Listing folders…".to_owned(),
        done: 0,
        total: 0,
    });
    let (remote, local) = tokio::join!(peer.list_remote(&[]), peer.list_local(&[]));
    let (remote, local) = (remote?, local?);
    cache.prune(&local.entries, &remote.entries);

    let mut post_local = local.entries.clone();
    let mut post_remote = remote.entries.clone();
    let mut pushed = BTreeSet::new();
    let mut pulled = BTreeSet::new();
    let mut unverified_paths = BTreeSet::new();
    let mut unresolved_content_mismatch = BTreeSet::new();

    if is_cancelled(cancel) {
        report.cancelled = true;
        return Ok(build_post_sync_audit(
            &post_local,
            &post_remote,
            compare_mode,
            *hash_supported,
            true,
            &unverified_paths,
            &unresolved_content_mismatch,
            report.failed.clone(),
        ));
    }

    let mut mkdir_remote = Vec::new();
    let mut mkdir_local = Vec::new();
    let mut push_files: Vec<(String, Meta)> = Vec::new();
    let mut pull_files: Vec<(String, Meta)> = Vec::new();
    let mut same_size_files: Vec<MergeHashTask> = Vec::new();
    let mut skip_local_prefixes: Vec<String> = Vec::new();
    let mut skip_remote_prefixes: Vec<String> = Vec::new();

    for (path, l_meta) in &local.entries {
        if is_cancelled(cancel) {
            break;
        }
        if let Some(r_meta) = remote.entries.get(path) {
            if l_meta.dir != r_meta.dir {
                let local_wins =
                    merge_local_wins(conflict, path, *l_meta, *r_meta, None, None, baseline);
                if local_wins {
                    let (removed, failed) = delete_tree_remote(peer, &remote.entries, path).await;
                    for p in &removed {
                        post_remote.remove(p);
                    }
                    cache.invalidate_remote_tree(path);
                    report.deleted_remote += removed.len();
                    report.failed.extend(failed);
                    if r_meta.dir {
                        skip_remote_prefixes.push(format!("{path}/"));
                    }
                    if l_meta.dir {
                        mkdir_remote.push(path.clone());
                    } else {
                        push_files.push((path.clone(), *l_meta));
                    }
                } else {
                    let (removed, failed) =
                        delete_tree_local(&peer.local, &local.entries, path).await;
                    for p in &removed {
                        post_local.remove(p);
                    }
                    cache.invalidate_local_tree(path);
                    report.deleted_local += removed.len();
                    report.failed.extend(failed);
                    if l_meta.dir {
                        skip_local_prefixes.push(format!("{path}/"));
                    }
                    if r_meta.dir {
                        mkdir_local.push(path.clone());
                    } else {
                        pull_files.push((path.clone(), *r_meta));
                    }
                }
            } else if !l_meta.dir {
                let fp_l = local.fingerprint(path, *l_meta);
                let fp_r = remote.fingerprint(path, *r_meta);
                if l_meta.bytes != r_meta.bytes {
                    if merge_local_wins(
                        conflict,
                        path,
                        *l_meta,
                        *r_meta,
                        Some(fp_l),
                        Some(fp_r),
                        baseline,
                    ) {
                        push_files.push((path.clone(), *l_meta));
                    } else {
                        pull_files.push((path.clone(), *r_meta));
                    }
                } else {
                    match classify_same_size_pair(
                        path,
                        *l_meta,
                        *r_meta,
                        fp_l,
                        fp_r,
                        compare_mode,
                        force_copy.contains(path.as_str()),
                        cache,
                    ) {
                        CachedPairStatus::Identical | CachedPairStatus::FastMatch => {}
                        CachedPairStatus::Different => {
                            unresolved_content_mismatch.insert(path.clone());
                            if merge_local_wins(
                                conflict,
                                path,
                                *l_meta,
                                *r_meta,
                                Some(fp_l),
                                Some(fp_r),
                                baseline,
                            ) {
                                push_files.push((path.clone(), *l_meta));
                            } else {
                                pull_files.push((path.clone(), *r_meta));
                            }
                        }
                        CachedPairStatus::NeedsHash {
                            cached_local,
                            cached_remote,
                        } => same_size_files.push(MergeHashTask {
                            path: path.clone(),
                            l_meta: *l_meta,
                            r_meta: *r_meta,
                            fp_l,
                            fp_r,
                            cached_local,
                            cached_remote,
                        }),
                    }
                }
            }
        }
    }

    for (path, l_meta) in &local.entries {
        if remote.entries.contains_key(path)
            || skip_local_prefixes.iter().any(|p| path.starts_with(p))
        {
            continue;
        }
        if l_meta.dir {
            mkdir_remote.push(path.clone());
        } else {
            push_files.push((path.clone(), *l_meta));
        }
    }

    for (path, r_meta) in &remote.entries {
        if local.entries.contains_key(path)
            || skip_remote_prefixes.iter().any(|p| path.starts_with(p))
        {
            continue;
        }
        if r_meta.dir {
            mkdir_local.push(path.clone());
        } else {
            pull_files.push((path.clone(), *r_meta));
        }
    }

    // Check same-size files by SHA-256 to catch content mismatches (empty in NamesAndSizes).
    let hash_total = same_size_files.len();
    if hash_total > 0 && !is_cancelled(cancel) {
        let mut checked = 0usize;
        let mut unsupported = !*hash_supported;
        let mut queue = same_size_files.into_iter();
        let mut running = tokio::task::JoinSet::new();
        let mut dropped = None;
        loop {
            while running.len() < PARALLEL
                && dropped.is_none()
                && !unsupported
                && !is_cancelled(cancel)
            {
                let Some(task) = queue.next() else {
                    break;
                };
                let peer = peer.clone();
                running.spawn(async move {
                    let (local_res, remote_res) = tokio::join!(
                        async {
                            match task.cached_local {
                                Some(h) => Ok((h, false)),
                                None => peer.hash_local_checked(&task.path, task.fp_l).await,
                            }
                        },
                        async {
                            match task.cached_remote {
                                Some(h) => Ok((Some(h), false)),
                                None => peer
                                    .hash_remote_sized(&task.path, task.fp_r.bytes)
                                    .await
                                    .map(|h| (h, true)),
                            }
                        }
                    );
                    (task, local_res, remote_res)
                });
            }
            let Some(joined) = running.join_next().await else {
                break;
            };
            let (task, local_res, remote_res) = joined?;
            checked += 1;
            if let Ok((digest, true)) = &local_res {
                cache.insert_local(task.path.clone(), task.fp_l, *digest);
            }
            if let Ok((Some(digest), true)) = &remote_res {
                cache.insert_remote(task.path.clone(), task.fp_r, *digest);
            }
            on_progress(FolderSyncProgress {
                stage: "Comparing file contents…".to_owned(),
                done: checked,
                total: hash_total,
            });
            match (local_res, remote_res) {
                (Ok((a, _)), Ok((Some(b), _))) if a == b => {}
                (Ok(_), Ok((Some(_), _))) => {
                    unresolved_content_mismatch.insert(task.path.clone());
                    if merge_local_wins(
                        conflict,
                        &task.path,
                        task.l_meta,
                        task.r_meta,
                        Some(task.fp_l),
                        Some(task.fp_r),
                        baseline,
                    ) {
                        push_files.push((task.path, task.l_meta));
                    } else {
                        pull_files.push((task.path, task.r_meta));
                    }
                }
                (_, Ok((None, _))) => {
                    *hash_supported = false;
                    unsupported = true;
                    unverified_paths.insert(task.path);
                }
                (_, Err(e)) if lost() => {
                    dropped.get_or_insert(e);
                }
                (Err(e), _) | (_, Err(e)) => {
                    report
                        .failed
                        .push(format!("could not verify {}: {e:#}", task.path));
                }
            }
        }
        if let Some(e) = dropped {
            return Err(e);
        }
        if unsupported {
            for task in queue {
                unverified_paths.insert(task.path);
            }
        }
    }

    if !is_cancelled(cancel) {
        for path in mkdir_remote {
            if is_cancelled(cancel) {
                break;
            }
            match peer.simple(SyncOp::MakeDir { path: path.clone() }).await {
                Ok(()) => {
                    post_remote.insert(path, Meta::DIR);
                    report.dirs_created += 1;
                }
                Err(e) if lost() => return Err(e),
                Err(e) => report
                    .failed
                    .push(format!("could not create {path}/: {e:#}")),
            }
        }
    }
    if !is_cancelled(cancel) {
        for path in mkdir_local {
            if is_cancelled(cancel) {
                break;
            }
            match make_dir(&peer.local, &path).await {
                Ok(()) => {
                    post_local.insert(path, Meta::DIR);
                    report.dirs_created += 1;
                }
                Err(e) => report
                    .failed
                    .push(format!("could not create {path}/: {e:#}")),
            }
        }
    }

    let total_transfers = push_files.len() + pull_files.len();
    let mut done_transfers = 0usize;
    if total_transfers > 0 && !is_cancelled(cancel) {
        on_progress(FolderSyncProgress {
            stage: if !push_files.is_empty() {
                "Sending files…".to_owned()
            } else {
                "Downloading files…".to_owned()
            },
            done: 0,
            total: total_transfers,
        });
    }

    // Push local-to-remote files.
    if !push_files.is_empty() && !is_cancelled(cancel) {
        let mut queue = push_files.into_iter();
        let mut running = tokio::task::JoinSet::new();
        let mut dropped = None;
        loop {
            while running.len() < PARALLEL && dropped.is_none() && !is_cancelled(cancel) {
                let Some((path, meta)) = queue.next() else {
                    break;
                };
                let peer = peer.clone();
                running.spawn(async move {
                    let res = peer.put(&path, meta.bytes, false, None, None).await;
                    (path, meta, res)
                });
            }
            let Some(joined) = running.join_next().await else {
                break;
            };
            let (path, meta, res) = joined?;
            done_transfers += 1;
            match res {
                Ok(copied_bytes) => {
                    post_remote.insert(
                        path.clone(),
                        Meta {
                            dir: false,
                            bytes: copied_bytes,
                            modified: meta.modified,
                        },
                    );
                    pushed.insert(path.clone());
                    unresolved_content_mismatch.remove(&path);
                    unverified_paths.remove(&path);
                    cache.invalidate_remote(&path);
                    report.copied_to_remote += 1;
                }
                Err(e) if lost() => {
                    dropped.get_or_insert(e);
                }
                Err(e) => report.failed.push(format!("could not send {path}: {e:#}")),
            }
            on_progress(FolderSyncProgress {
                stage: "Sending files…".to_owned(),
                done: done_transfers,
                total: total_transfers,
            });
        }
        if let Some(e) = dropped {
            return Err(e);
        }
    }

    // Pull remote-to-local files.
    if !pull_files.is_empty() && !is_cancelled(cancel) {
        let mut queue = pull_files.into_iter();
        let mut running = tokio::task::JoinSet::new();
        let mut dropped = None;
        loop {
            while running.len() < PARALLEL && dropped.is_none() && !is_cancelled(cancel) {
                let Some((path, meta)) = queue.next() else {
                    break;
                };
                let peer = peer.clone();
                running.spawn(async move {
                    let res = peer.get(&path, meta, None).await;
                    (path, meta, res)
                });
            }
            let Some(joined) = running.join_next().await else {
                break;
            };
            let (path, meta, res) = joined?;
            done_transfers += 1;
            match res {
                Ok(()) => {
                    post_local.insert(path.clone(), meta);
                    pulled.insert(path.clone());
                    unresolved_content_mismatch.remove(&path);
                    unverified_paths.remove(&path);
                    cache.invalidate_local(&path);
                    report.copied_to_local += 1;
                }
                Err(e) if lost() => {
                    dropped.get_or_insert(e);
                }
                Err(e) => report
                    .failed
                    .push(format!("could not download {path}: {e:#}")),
            }
            on_progress(FolderSyncProgress {
                stage: "Downloading files…".to_owned(),
                done: done_transfers,
                total: total_transfers,
            });
        }
        if let Some(e) = dropped {
            return Err(e);
        }
    }

    let cancelled = is_cancelled(cancel);
    if cancelled {
        report.cancelled = true;
    }
    update_baseline_after_sync(
        baseline,
        &local,
        &remote,
        &post_local,
        &post_remote,
        &pushed,
        &pulled,
    );
    Ok(build_post_sync_audit(
        &post_local,
        &post_remote,
        compare_mode,
        *hash_supported,
        cancelled,
        &unverified_paths,
        &unresolved_content_mismatch,
        report.failed.clone(),
    ))
}
