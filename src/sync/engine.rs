//! Core folder sync pass, push verification, watch loop, and single-item get/send.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::lan::Route;
use crate::transfer::{self, size};

use super::peer::{Options, Remote, SyncPeer, split_remote};
use super::scan::{Listing, Meta, millis, plan, same_time};
use super::{PARALLEL, RESYNC, RETRIES, RETRY_FAILED, WATCH_LOCAL, WATCH_REMOTE};

/// What passes have changed so far.
#[derive(Debug, Default)]
pub struct Done {
    pub copied: usize,
    pub bytes: u64,
    pub deleted: usize,
    pub folders: usize,
    /// Files already present and identical at the destination, skipped without re-transferring.
    pub skipped: usize,
    /// Files verified byte-for-byte identical between source and destination.
    pub verified: usize,
    /// Differing files detected during verification and re-sent to match.
    pub repaired: usize,
    /// One line per change, as logged.
    pub events: Vec<String>,
}

impl Done {
    fn event(&mut self, line: String) {
        log::info!("{line}");
        crate::events::emit(&crate::events::ChildEvent::SyncActivity {
            summary: line.clone(),
        });
        self.events.push(line);
    }

    pub(super) fn progress(&self) -> usize {
        self.copied + self.deleted + self.folders
    }
}

/// What a pass does besides comparing.
#[derive(Debug, Clone, Default)]
pub struct Job {
    pub delete: bool,
    pub dry_run: bool,
    pub exclude: Vec<String>,
    /// After a push pass, check for differences between original and destination
    /// by comparing listings and file SHA-256 digests, re-sending differing files.
    pub verify: bool,
    /// Strict verification (`cl send --verify`): fail if the host does not
    /// support hashing or if the destination contains extra items not in the
    /// original folder.
    pub strict_verify: bool,
    /// Stamp pushed/repaired files with a fresh timestamp (>= current wall clock)
    /// so incremental remote builds (UnrealBuildTool, Cargo, Make, Ninja) always
    /// rebuild updated sources even when source mtimes are older than prior outputs.
    pub fresh_mtime: bool,
    /// Optional remote wall-clock timestamp (ms since Unix epoch) used as a lower
    /// bound when `fresh_mtime` is enabled, guarding against clock skew.
    pub remote_now_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FreshMtimeEntry {
    src_bytes: u64,
    src_modified: i64,
    dst_modified: i64,
}

fn fresh_mtime_cache_path(cache_id: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    let digest = ring::digest::digest(&ring::digest::SHA256, cache_id.as_bytes());
    let mut hex = String::with_capacity(32);
    for b in &digest.as_ref()[..16] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Some(
        home.join(".cache")
            .join("computer-link")
            .join("sync-times")
            .join(format!("{hex}.json")),
    )
}

fn load_fresh_mtime_cache(cache_id: Option<&str>) -> BTreeMap<String, FreshMtimeEntry> {
    let Some(path) = cache_id.and_then(fresh_mtime_cache_path) else {
        return BTreeMap::new();
    };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_fresh_mtime_cache(cache_id: Option<&str>, cache: &BTreeMap<String, FreshMtimeEntry>) {
    let Some(path) = cache_id.and_then(fresh_mtime_cache_path) else {
        return;
    };
    let _ = crate::settings::atomic_write(&path, |file| {
        serde_json::to_writer(file, cache)?;
        Ok(())
    });
}

fn compute_fresh_ms(job: &Job) -> i64 {
    let local_now = millis(SystemTime::now());
    job.remote_now_ms
        .map_or(local_now, |remote| remote.max(local_now))
}

fn folder_label(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    if name.ends_with('/') {
        name
    } else {
        format!("{name}/")
    }
}

/// One pass: lists both sides and makes the destination match the source.
/// Adds what it changed to `done` and returns what failed. Fails as a whole
/// only when it can't list, or the connection drops.
pub(super) async fn pass<P: SyncPeer>(peer: &P, job: &Job, done: &mut Done) -> Result<Vec<String>> {
    let (remote, local) = tokio::join!(
        peer.list_remote(&job.exclude),
        peer.list_local(&job.exclude)
    );
    let (remote, local) = (remote?, local?);
    let (src, dst) = if peer.is_pull() {
        (remote, local)
    } else {
        (local, remote)
    };
    let mut delete = job.delete;
    if delete && src.incomplete {
        log::warn!("some of the source couldn't be read, so nothing is deleted this time");
        delete = false;
    }
    ensure!(
        !(delete && src.entries.is_empty() && !dst.entries.is_empty()),
        "the source folder is empty, so sync won't delete everything at the destination"
    );
    let plan = plan(&src.entries, &dst.entries, delete);
    let mut failed: Vec<String> = plan
        .blocked
        .iter()
        .map(|p| format!("could not sync {p}: a folder is in the way (--delete replaces it)"))
        .collect();
    for line in &failed {
        log::warn!("{line}");
    }

    if job.dry_run {
        for (path, dir) in &plan.delete {
            let slash = if *dir { "/" } else { "" };
            done.event(format!("would delete {path}{slash}"));
            done.deleted += 1;
        }
        for path in &plan.mkdir {
            done.event(format!("would create {path}/"));
            done.folders += 1;
        }
        for (path, meta) in &plan.copy {
            done.event(format!("would copy {path} ({})", size(meta.bytes)));
            done.copied += 1;
            done.bytes += meta.bytes;
        }
        return Ok(failed);
    }

    let lost = || peer.is_connection_lost();
    let (delete_files, delete_dirs): (Vec<_>, Vec<_>) =
        plan.delete.iter().partition(|(_, dir)| !*dir);
    if !delete_files.is_empty() {
        let mut queue = delete_files.into_iter().map(|(p, _)| p.clone());
        let mut running = tokio::task::JoinSet::new();
        let mut dropped = None;
        loop {
            while running.len() < PARALLEL && dropped.is_none() {
                let Some(path) = queue.next() else {
                    break;
                };
                let peer = peer.clone();
                running.spawn(async move {
                    let res = peer.delete(&path, false).await;
                    (path, res)
                });
            }
            let Some(joined) = running.join_next().await else {
                break;
            };
            let (path, res) = joined?;
            match res {
                Ok(()) => {
                    done.deleted += 1;
                    done.event(format!("deleted {path}"));
                }
                Err(e) if lost() => {
                    dropped.get_or_insert(e);
                }
                Err(e) => {
                    let line = format!("could not delete {path}: {e:#}");
                    log::warn!("{line}");
                    crate::events::emit(&crate::events::ChildEvent::SyncActivity {
                        summary: line.clone(),
                    });
                    failed.push(line);
                }
            }
        }
        if let Some(e) = dropped {
            return Err(e);
        }
    }
    for (path, _) in delete_dirs {
        match peer.delete(path, true).await {
            Ok(()) => {
                done.deleted += 1;
                done.event(format!("deleted {path}/"));
            }
            Err(e) if lost() => return Err(e),
            Err(e) => {
                let line = format!("could not delete {path}: {e:#}");
                log::warn!("{line}");
                crate::events::emit(&crate::events::ChildEvent::SyncActivity {
                    summary: line.clone(),
                });
                failed.push(line);
            }
        }
    }
    for path in &plan.mkdir {
        match peer.make_dir(path).await {
            Ok(()) => {
                done.folders += 1;
                done.event(format!("created {path}/"));
            }
            Err(e) if lost() => return Err(e),
            Err(e) => {
                let line = format!("could not create {path}/: {e:#}");
                log::warn!("{line}");
                failed.push(line);
            }
        }
    }

    let mut to_copy = plan.copy;
    let use_fresh_mtime = !peer.is_pull() && job.fresh_mtime;
    let fresh_ms = if use_fresh_mtime {
        compute_fresh_ms(job)
    } else {
        0
    };
    let mut mtime_cache = if use_fresh_mtime {
        load_fresh_mtime_cache(peer.cache_id())
    } else {
        BTreeMap::new()
    };
    let mut cache_dirty = false;
    if use_fresh_mtime && !mtime_cache.is_empty() {
        let mut remaining = Vec::with_capacity(to_copy.len());
        let mut cache_skipped = 0usize;
        for (path, meta) in to_copy {
            let matched = mtime_cache.get(&path).is_some_and(|entry| {
                entry.src_bytes == meta.bytes
                    && same_time(entry.src_modified, meta.modified)
                    && dst.entries.get(&path).is_some_and(|d| {
                        !d.dir && d.bytes == meta.bytes && same_time(d.modified, entry.dst_modified)
                    })
            });
            if matched {
                cache_skipped += 1;
            } else {
                remaining.push((path, meta));
            }
        }
        to_copy = remaining;
        if cache_skipped > 0 {
            done.skipped += cache_skipped;
        }
    }
    if !peer.is_pull() && job.verify {
        let mut skipped = src
            .entries
            .iter()
            .filter(|(p, s)| {
                !s.dir
                    && dst.entries.get(*p).is_some_and(|d| {
                        !d.dir && d.bytes == s.bytes && same_time(d.modified, s.modified)
                    })
            })
            .count();

        // For files already at the destination with the same size but a
        // different modification time, compare SHA-256 before re-sending so a
        // partial transfer (or copy with different timestamps) skips them.
        let mut same_size = Vec::new();
        let mut rest = Vec::with_capacity(to_copy.len());
        for (path, meta) in to_copy {
            if dst
                .entries
                .get(&path)
                .is_some_and(|d| !d.dir && d.bytes == meta.bytes)
            {
                same_size.push((path, meta));
            } else {
                rest.push((path, meta));
            }
        }
        if !same_size.is_empty() {
            let mut hash_queue = same_size.into_iter();
            let mut hash_running = tokio::task::JoinSet::new();
            let mut hash_dropped = None;
            let mut unsupported = false;
            loop {
                while hash_running.len() < PARALLEL && hash_dropped.is_none() && !unsupported {
                    let Some((path, meta)) = hash_queue.next() else {
                        break;
                    };
                    let peer = peer.clone();
                    hash_running.spawn(async move {
                        let (local_res, remote_res) =
                            tokio::join!(peer.hash_local(&path), peer.hash_remote(&path));
                        (path, meta, local_res, remote_res)
                    });
                }
                let Some(joined) = hash_running.join_next().await else {
                    break;
                };
                let (path, meta, local_res, remote_res) = joined?;
                match (local_res, remote_res) {
                    (Ok(local_hash), Ok(Some(remote_hash))) if local_hash == remote_hash => {
                        skipped += 1;
                    }
                    (_, Ok(None)) => {
                        unsupported = true;
                        rest.push((path, meta));
                    }
                    (_, Err(e)) if lost() => {
                        hash_dropped.get_or_insert(e);
                    }
                    _ => rest.push((path, meta)),
                }
            }
            if let Some(e) = hash_dropped {
                return Err(e);
            }
            if unsupported {
                rest.extend(hash_queue);
            }
        }
        to_copy = rest;
        if skipped > 0 {
            done.skipped += skipped;
            log::info!(
                "skipping {skipped} already-transferred file{}",
                if skipped == 1 { "" } else { "s" }
            );
        }
    }

    let folder_progress = if !to_copy.is_empty() {
        let total_bytes: u64 = to_copy.iter().map(|(_, m)| m.bytes).sum();
        let folder_name = folder_label(peer.local_root());
        let verb = if peer.is_pull() {
            "receiving"
        } else {
            "sending"
        };
        Some(transfer::FolderProgress::start(
            folder_name,
            verb,
            total_bytes,
            to_copy.len(),
        ))
    } else {
        None
    };

    let mut queue = to_copy.into_iter();
    let mut running = tokio::task::JoinSet::new();
    let mut dropped = None;
    loop {
        while running.len() < PARALLEL && dropped.is_none() {
            let Some((path, meta)) = queue.next() else {
                break;
            };
            let peer = peer.clone();
            let require_verify = job.strict_verify;
            let folder_progress = folder_progress.clone();
            let modified_override = use_fresh_mtime.then(|| fresh_ms.max(meta.modified));
            running.spawn(async move {
                let result = peer
                    .copy(
                        &path,
                        meta,
                        require_verify,
                        folder_progress.as_ref(),
                        modified_override,
                    )
                    .await;
                (path, meta, modified_override, result)
            });
        }
        let Some(joined) = running.join_next().await else {
            break;
        };
        let (path, meta, modified_override, result) = joined?;
        if let Some(fp) = &folder_progress {
            fp.finish_file(&path, result.is_ok());
        }
        match result {
            Ok(bytes) => {
                if let Some(dst_modified) = modified_override {
                    mtime_cache.insert(
                        path.clone(),
                        FreshMtimeEntry {
                            src_bytes: bytes,
                            src_modified: meta.modified,
                            dst_modified,
                        },
                    );
                    cache_dirty = true;
                }
                done.copied += 1;
                done.bytes += bytes;
                done.event(format!("synced {path} ({})", size(bytes)));
            }
            Err(e) if lost() => {
                dropped.get_or_insert(e);
            }
            Err(e) => {
                let line = format!("could not sync {path}: {e:#}");
                log::warn!("{line}");
                crate::events::emit(&crate::events::ChildEvent::SyncActivity {
                    summary: line.clone(),
                });
                failed.push(line);
            }
        }
    }
    if cache_dirty {
        mtime_cache.retain(|k, _| src.entries.contains_key(k));
        save_fresh_mtime_cache(peer.cache_id(), &mtime_cache);
    }
    match dropped {
        Some(e) => Err(e),
        None => {
            if let Some(fp) = &folder_progress {
                fp.finish();
            }
            Ok(failed)
        }
    }
}

/// Checks for differences between the original folder (`peer.local`) and the
/// destination folder on the host after a push pass, re-sending any missing or
/// differing files so both sides end up identical.
pub(super) async fn verify_push<P: SyncPeer>(
    peer: &P,
    job: &Job,
    done: &mut Done,
) -> Result<Vec<String>> {
    let summary = format!(
        "verifying {} against destination…",
        peer.local_root().display()
    );
    log::info!("{summary}");
    crate::events::emit(&crate::events::ChildEvent::TransferVerifying { summary });
    let (remote, local) = tokio::join!(
        peer.list_remote(&job.exclude),
        peer.list_local(&job.exclude)
    );
    let (remote, local) = (remote?, local?);
    let lost = || peer.is_connection_lost();
    let mut failed = Vec::new();
    let mut to_mkdir = Vec::new();
    let mut to_repair = Vec::new();
    let mut to_hash = Vec::new();

    for (path, s) in &local.entries {
        match (s.dir, remote.entries.get(path)) {
            (true, Some(d)) if d.dir => {}
            (true, None) => to_mkdir.push(path.clone()),
            (true, Some(_)) => {
                let line = format!("difference in {path}: destination is a file, not a folder");
                log::warn!("{line}");
                failed.push(line);
            }
            (false, Some(d)) if d.dir => {
                let line = format!("difference in {path}: destination is a folder, not a file");
                log::warn!("{line}");
                failed.push(line);
            }
            (false, None) => to_repair.push(path.clone()),
            (false, Some(d)) if d.bytes != s.bytes => to_repair.push(path.clone()),
            (false, Some(_)) => to_hash.push(path.clone()),
        }
    }

    let extra: Vec<String> = remote
        .entries
        .keys()
        .filter(|p| !local.entries.contains_key(*p))
        .cloned()
        .collect();

    for path in to_mkdir {
        match peer.make_dir(&path).await {
            Ok(()) => {
                done.folders += 1;
                done.event(format!("created {path}/"));
            }
            Err(e) if lost() => return Err(e),
            Err(e) => {
                let line = format!("could not create {path}/: {e:#}");
                log::warn!("{line}");
                failed.push(line);
            }
        }
    }

    // Compare SHA-256 digests of every file present on both sides.
    let mut unsupported = false;
    let mut queue = to_hash.into_iter();
    let mut running = tokio::task::JoinSet::new();
    let mut dropped = None;
    loop {
        while running.len() < PARALLEL && dropped.is_none() && !unsupported {
            let Some(path) = queue.next() else {
                break;
            };
            let peer = peer.clone();
            running.spawn(async move {
                let (local_res, remote_res) =
                    tokio::join!(peer.hash_local(&path), peer.hash_remote(&path));
                (path, local_res, remote_res)
            });
        }
        let Some(joined) = running.join_next().await else {
            break;
        };
        let (path, local_res, remote_res) = joined?;
        match (local_res, remote_res) {
            (Ok(local_hash), Ok(Some(remote_hash))) => {
                if local_hash == remote_hash {
                    done.verified += 1;
                } else {
                    log::info!("difference found in {path}, re-sending…");
                    to_repair.push(path);
                }
            }
            (_, Ok(None)) => {
                unsupported = true;
            }
            (_, Err(e)) if lost() => {
                dropped.get_or_insert(e);
            }
            (Err(e), _) | (_, Err(e)) => {
                let line = format!("could not verify {path}: {e:#}");
                log::warn!("{line}");
                failed.push(line);
            }
        }
    }
    if let Some(e) = dropped {
        return Err(e);
    }
    if unsupported {
        if job.strict_verify {
            bail!("the host does not support file verification; update Computer Link on the host");
        }
        log::warn!(
            "skipping content verification: the host does not support file hashing; update Computer Link on the host"
        );
    }

    // Re-send any missing or differing files and confirm they now match.
    let repair_progress = if !to_repair.is_empty() {
        let total_bytes: u64 = to_repair
            .iter()
            .filter_map(|p| local.entries.get(p).map(|m| m.bytes))
            .sum();
        Some(transfer::FolderProgress::start(
            folder_label(peer.local_root()),
            "sending",
            total_bytes,
            to_repair.len(),
        ))
    } else {
        None
    };
    let use_fresh_mtime = job.fresh_mtime;
    let fresh_ms = if use_fresh_mtime {
        compute_fresh_ms(job)
    } else {
        0
    };
    let mut mtime_cache = if use_fresh_mtime {
        load_fresh_mtime_cache(peer.cache_id())
    } else {
        BTreeMap::new()
    };
    let mut cache_dirty = false;
    let mut repair_queue = to_repair.into_iter();
    let mut repair_running = tokio::task::JoinSet::new();
    let mut repair_dropped = None;
    loop {
        while repair_running.len() < PARALLEL && repair_dropped.is_none() {
            let Some(path) = repair_queue.next() else {
                break;
            };
            let peer = peer.clone();
            let strict = job.strict_verify;
            let check_hash = !unsupported;
            let src_meta = local.entries.get(&path).copied();
            let planned = src_meta.map_or(0, |m| m.bytes);
            let modified_override =
                use_fresh_mtime.then(|| fresh_ms.max(src_meta.map_or(0, |m| m.modified)));
            let repair_progress = repair_progress.clone();
            repair_running.spawn(async move {
                let res = async {
                    let bytes = peer
                        .put(
                            &path,
                            planned,
                            strict,
                            repair_progress.as_ref(),
                            modified_override,
                        )
                        .await?;
                    if check_hash {
                        let (local_hash, remote_hash) =
                            tokio::join!(peer.hash_local(&path), peer.hash_remote(&path));
                        let local_hash = local_hash?;
                        if let Some(remote_hash) = remote_hash? {
                            ensure!(
                                local_hash == remote_hash,
                                "still differs from original after re-sending"
                            );
                        }
                    }
                    anyhow::Ok(bytes)
                }
                .await;
                (path, src_meta, modified_override, res)
            });
        }
        let Some(joined) = repair_running.join_next().await else {
            break;
        };
        let (path, src_meta, modified_override, res) = joined?;
        if let Some(fp) = &repair_progress {
            fp.finish_file(&path, res.is_ok());
        }
        match res {
            Ok(bytes) => {
                if let (Some(dst_modified), Some(meta)) = (modified_override, src_meta) {
                    mtime_cache.insert(
                        path.clone(),
                        FreshMtimeEntry {
                            src_bytes: bytes,
                            src_modified: meta.modified,
                            dst_modified,
                        },
                    );
                    cache_dirty = true;
                }
                done.copied += 1;
                done.bytes += bytes;
                done.repaired += 1;
                if !unsupported {
                    done.verified += 1;
                }
                done.event(format!("re-sent {path} ({})", size(bytes)));
            }
            Err(e) if lost() => {
                repair_dropped.get_or_insert(e);
            }
            Err(e) => {
                let line = format!("could not repair {path}: {e:#}");
                log::warn!("{line}");
                failed.push(line);
            }
        }
    }
    if cache_dirty {
        save_fresh_mtime_cache(peer.cache_id(), &mtime_cache);
    }
    if let Some(e) = repair_dropped {
        return Err(e);
    }
    if let Some(fp) = &repair_progress {
        fp.finish();
    }

    if !extra.is_empty() {
        let preview = if extra.len() <= 5 {
            extra.join(", ")
        } else {
            format!("{}, and {} more", extra[..5].join(", "), extra.len() - 5)
        };
        let msg = format!(
            "destination has {} extra item{} not in original: {preview}",
            extra.len(),
            if extra.len() == 1 { "" } else { "s" }
        );
        if job.strict_verify {
            log::warn!("{msg}");
            failed.push(msg);
        } else {
            log::warn!("{msg}");
        }
    }

    Ok(failed)
}

/// The one-line outcome of a sync.
pub(super) fn summary(done: &Done, failed: usize, dry_run: bool) -> String {
    let files = |n: usize| format!("{n} file{}", if n == 1 { "" } else { "s" });
    let folders = |n: usize| format!("{n} folder{}", if n == 1 { "" } else { "s" });
    let mut parts = Vec::new();
    let (copy, delete, create) = if dry_run {
        ("would copy", "delete", "create")
    } else {
        ("copied", "deleted", "created")
    };
    if done.copied > 0 {
        parts.push(format!(
            "{copy} {} ({})",
            files(done.copied),
            size(done.bytes)
        ));
    }
    if done.deleted > 0 {
        let what = if dry_run && parts.is_empty() {
            "would delete"
        } else {
            delete
        };
        parts.push(format!("{what} {}", done.deleted));
    }
    if done.folders > 0 {
        let what = if dry_run && parts.is_empty() {
            "would create"
        } else {
            create
        };
        parts.push(format!("{what} {}", folders(done.folders)));
    }
    if !dry_run && done.skipped > 0 {
        parts.push(format!("skipped {}", files(done.skipped)));
    }
    if !dry_run && done.verified > 0 {
        parts.push(format!("verified {} identical", files(done.verified)));
    }
    let changes = parts.join(", ");
    match (dry_run, failed, changes.is_empty()) {
        (true, _, true) => "dry run: already in sync".into(),
        (true, _, false) => format!("dry run: {changes}"),
        (false, 0, true) => "in sync: nothing changed".into(),
        (false, 0, false) => format!("in sync: {changes}"),
        (false, n, true) => format!("not fully in sync: {} failed", files(n)),
        (false, n, false) => format!("not fully in sync: {} failed; {changes}", files(n)),
    }
}

/// Syncs once, reconnecting when the connection drops part-way.
async fn sync_once(remote: &mut Remote, opts: &Options) -> Result<(Done, Vec<String>)> {
    let mut done = Done::default();
    let mut stuck = 0;
    loop {
        let before = done.progress();
        let res = async {
            let mut failed = pass(&remote.peer, &opts.job, &mut done).await?;
            if !remote.peer.pull && opts.job.verify && !opts.job.dry_run {
                done.verified = 0;
                failed.extend(verify_push(&remote.peer, &opts.job, &mut done).await?);
            }
            anyhow::Ok(failed)
        }
        .await;
        let e = match res {
            Ok(failed) => return Ok((done, failed)),
            Err(e) => e,
        };
        if !remote.lost() {
            return Err(e);
        }
        stuck = if done.progress() > before {
            1
        } else {
            stuck + 1
        };
        if stuck > RETRIES {
            return Err(e.context(format!(
                "the connection dropped {RETRIES} times without getting further"
            )));
        }
        log::warn!("the connection dropped ({e:#}), reconnecting…");
        crate::events::emit(&crate::events::ChildEvent::TransferReconnecting);
        remote
            .reconnect(opts)
            .await
            .with_context(|| format!("the connection dropped ({e:#}) and did not come back"))?;
    }
}

/// Syncs once and logs the outcome. Returns how many changes failed.
async fn sync_logged(remote: &mut Remote, opts: &Options) -> Result<usize> {
    let (done, failed) = sync_once(remote, opts).await?;
    let text = summary(&done, failed.len(), opts.job.dry_run);
    log::info!("{text}");
    crate::events::emit(&crate::events::ChildEvent::SyncStatus {
        in_sync: failed.is_empty(),
        watching: false,
        summary: text,
    });
    Ok(failed.len())
}

/// What `once` did, for an agent.
pub struct Report {
    pub source: String,
    pub destination: String,
    pub via: &'static str,
    pub summary: String,
    pub done: Done,
    pub failed: Vec<String>,
}

/// Connects, syncs once and closes.
pub async fn once(opts: &Options) -> Result<Report> {
    let mut remote = Remote::connect(opts).await?;
    let (source, destination) = remote.direction();
    let result = sync_once(&mut remote, opts).await;
    let via = remote.via;
    remote.close().await;
    let (done, failed) = result?;
    Ok(Report {
        summary: summary(&done, failed.len(), opts.job.dry_run),
        source,
        destination,
        via,
        done,
        failed,
    })
}

/// One downloaded file or folder from `get_items`.
#[derive(Debug, Clone)]
pub struct GetItem {
    pub remote: String,
    pub saved: String,
    pub dir: bool,
    pub summary: String,
}

/// What `get_items` downloaded.
#[derive(Debug)]
pub struct GetReport {
    pub host: String,
    pub destination: PathBuf,
    pub via: &'static str,
    pub items: Vec<GetItem>,
}

/// Downloads one or more files or folders from `device` into `local_dir`.
/// Individual files are saved under non-overwriting names (like `cl send`);
/// folders are copied into `<local_dir>/<name>` without deleting anything.
pub async fn get_items(
    device: &str,
    port: u16,
    route: Route,
    remote_paths: &[String],
    local_dir: &Path,
) -> Result<GetReport> {
    get_items_with_options(device, port, route, remote_paths, local_dir, false).await
}

/// Downloads one or more files or folders from `device` into `local_dir`.
/// When `replace` is true, existing single files with the same name are
/// atomically replaced (or skipped if already identical by SHA-256) instead of
/// saving numbered copies.
pub async fn get_items_with_options(
    device: &str,
    port: u16,
    route: Route,
    remote_paths: &[String],
    local_dir: &Path,
    replace: bool,
) -> Result<GetReport> {
    ensure!(
        !remote_paths.is_empty(),
        "name at least one file or folder to get"
    );
    ensure!(
        local_dir.is_dir(),
        "there is no folder {}",
        local_dir.display()
    );
    let local_dir = local_dir
        .canonicalize()
        .with_context(|| format!("cannot open {}", local_dir.display()))?;
    let local_dir = transfer::simplify(local_dir);

    let mut items = Vec::with_capacity(remote_paths.len());
    let mut host_name = device.to_string();
    let mut last_via = "Tailscale";

    for raw in remote_paths {
        let remote_path = raw.trim();
        ensure!(!remote_path.is_empty(), "empty remote path");
        crate::events::emit(&crate::events::ChildEvent::TransferSource {
            source: remote_path.to_string(),
        });
        let (parent, name) = split_remote(remote_path);
        match name {
            None => {
                // Root folder like `~`, `/`, or `D:\`.
                let opts = Options::new(
                    device.to_string(),
                    port,
                    route,
                    &local_dir,
                    Some(remote_path),
                    true,
                    Job::default(),
                )?;
                let report = once(&opts).await?;
                if !report.failed.is_empty() {
                    bail!("could not get {remote_path}: {}", report.failed.join("; "));
                }
                last_via = report.via;
                let summary = format!("received {remote_path} ({})", report.summary);
                log::info!("{summary}");
                crate::events::emit(&crate::events::ChildEvent::TransferCompleted {
                    file: Some(remote_path.to_string()),
                    skipped: false,
                    summary,
                });
                items.push(GetItem {
                    remote: remote_path.to_string(),
                    saved: local_dir.display().to_string(),
                    dir: true,
                    summary: report.summary,
                });
            }
            Some(name) => {
                let opts = Options {
                    device: device.to_string(),
                    port,
                    route,
                    local: local_dir.clone(),
                    folder: parent,
                    subfolder: None,
                    pull: true,
                    job: Job::default(),
                };
                let mut remote = Remote::connect_with_multi(&opts, false).await?;
                host_name.clone_from(&remote.host);
                last_via = remote.via;
                let entry = remote.peer.stat(&name).await;
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        remote.close().await;
                        // The host's error names only the path, which reads as a local file.
                        return Err(e.context(format!("could not get {host_name}:{remote_path}")));
                    }
                };
                if entry.dir {
                    remote.close().await;
                    let safe = transfer::safe_name(&name)?;
                    let dest = local_dir.join(&safe);
                    let folder_opts = Options::new(
                        device.to_string(),
                        port,
                        route,
                        &dest,
                        Some(remote_path),
                        true,
                        Job::default(),
                    )?;
                    log::info!(
                        "getting folder {host_name}:{remote_path} to {} over {last_via}",
                        dest.display()
                    );
                    crate::events::emit(&crate::events::ChildEvent::TransferStarted {
                        pull: true,
                        remote: host_name.clone(),
                        route: last_via.to_string(),
                        destination: dest.display().to_string(),
                        file: Some(format!("{safe}/")),
                        is_folder: true,
                        summary: format!("folder {host_name}:{remote_path} to {}", dest.display()),
                    });
                    let report = once(&folder_opts).await?;
                    if !report.failed.is_empty() {
                        bail!("could not get folder {name}: {}", report.failed.join("; "));
                    }
                    last_via = report.via;
                    let summary = format!("received {safe}/ ({})", report.summary);
                    log::info!("{summary}");
                    crate::events::emit(&crate::events::ChildEvent::TransferCompleted {
                        file: Some(format!("{safe}/")),
                        skipped: false,
                        summary,
                    });
                    items.push(GetItem {
                        remote: remote_path.to_string(),
                        saved: safe,
                        dir: true,
                        summary: report.summary,
                    });
                } else {
                    log::info!(
                        "getting {host_name}:{remote_path} ({}) to {} over {last_via}",
                        size(entry.bytes),
                        local_dir.display()
                    );
                    crate::events::emit(&crate::events::ChildEvent::TransferStarted {
                        pull: true,
                        remote: host_name.clone(),
                        route: last_via.to_string(),
                        destination: local_dir.display().to_string(),
                        file: Some(name.clone()),
                        is_folder: false,
                        summary: format!(
                            "{host_name}:{remote_path} ({}) to {}",
                            size(entry.bytes),
                            local_dir.display()
                        ),
                    });
                    let meta = Meta {
                        dir: false,
                        bytes: entry.bytes,
                        modified: entry.modified,
                    };
                    let mut failures = 0u32;
                    let saved = loop {
                        let attempt = if replace {
                            remote.peer.get_replace(&name, meta).await
                        } else {
                            remote.peer.get_unique(&name, meta).await
                        };
                        match attempt {
                            Ok(saved) => break saved,
                            Err(e) if remote.lost() => {
                                failures += 1;
                                if failures > RETRIES {
                                    remote.close().await;
                                    return Err(e.context(format!(
                                        "the connection dropped {RETRIES} times while getting {name}"
                                    )));
                                }
                                log::warn!(
                                    "getting {name}: the connection dropped ({e:#}), reconnecting…"
                                );
                                crate::events::emit(
                                    &crate::events::ChildEvent::TransferReconnecting,
                                );
                                remote.reconnect(&opts).await.with_context(|| {
                                    format!("the connection dropped ({e:#}) and did not come back")
                                })?;
                                last_via = remote.via;
                            }
                            Err(e) => {
                                remote.close().await;
                                return Err(e);
                            }
                        }
                    };
                    remote.close().await;
                    let summary = format!("received {saved} ({})", size(entry.bytes));
                    log::info!("{summary}");
                    crate::events::emit(&crate::events::ChildEvent::TransferCompleted {
                        file: Some(saved.clone()),
                        skipped: false,
                        summary,
                    });
                    items.push(GetItem {
                        remote: remote_path.to_string(),
                        saved,
                        dir: false,
                        summary: size(entry.bytes),
                    });
                }
            }
        }
    }

    Ok(GetReport {
        host: host_name,
        destination: local_dir,
        via: last_via,
        items,
    })
}

/// Sends individual files to `device` into `folder`, atomically replacing any
/// existing file with the same name (or skipping when already identical by
/// SHA-256). Returns the number of files that failed to send.
pub async fn send_files_replace(
    device: &str,
    port: u16,
    route: Route,
    paths: &[PathBuf],
    folder: Option<&str>,
    require_verify: bool,
) -> Result<usize> {
    let mut failed = 0usize;
    let mut remote: Option<(PathBuf, Remote, Options)> = None;

    for path in paths {
        let abs = transfer::simplify(std::path::absolute(path).unwrap_or_else(|_| path.clone()));
        crate::events::emit(&crate::events::ChildEvent::TransferSource {
            source: abs.to_string_lossy().into_owned(),
        });
        let Some(parent) = abs.parent().map(Path::to_path_buf) else {
            log::warn!("could not send {}: missing parent folder", abs.display());
            failed += 1;
            continue;
        };
        let Some(name) = abs.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            log::warn!("could not send {}: missing file name", abs.display());
            failed += 1;
            continue;
        };
        let bytes = match tokio::fs::metadata(&abs).await {
            Ok(m) => m.len(),
            Err(e) => {
                log::warn!("could not send {name}: {e:#}");
                failed += 1;
                continue;
            }
        };

        let need_new = remote.as_ref().is_none_or(|(p, _, _)| p != &parent);
        if need_new {
            if let Some((_, old, _)) = remote.take() {
                old.close().await;
            }
            let opts = Options::new(
                device.to_string(),
                port,
                route,
                &parent,
                folder,
                false,
                Job {
                    verify: true,
                    strict_verify: require_verify,
                    ..Default::default()
                },
            )?;
            let conn = Remote::connect(&opts).await?;
            log::info!("connected to {} over {}", conn.host, conn.via);
            crate::events::emit(&crate::events::ChildEvent::TransferStarted {
                pull: false,
                remote: conn.host.clone(),
                route: conn.via.to_string(),
                destination: conn.folder.clone(),
                file: None,
                is_folder: false,
                summary: format!("to {}, into {}", conn.host, conn.folder),
            });
            remote = Some((parent, conn, opts));
        }

        let Some((_, conn, opts)) = remote.as_mut() else {
            unreachable!()
        };

        // Skip when the destination already holds an identical copy.
        if let Ok(entry) = conn.peer.stat(&name).await
            && !entry.dir
            && entry.bytes == bytes
            && conn.peer.local_matches_remote(&name, &name, bytes).await
        {
            let summary = format!(
                "sent {name} to {}:{} (already identical)",
                conn.host, conn.folder
            );
            log::info!("{summary}");
            crate::events::emit(&crate::events::ChildEvent::TransferCompleted {
                file: Some(name),
                skipped: false,
                summary,
            });
            continue;
        }

        let summary = format!("sending {name} ({})", size(bytes));
        log::info!("{summary}");
        crate::events::emit(&crate::events::ChildEvent::TransferItemStarted {
            pull: false,
            file: name.clone(),
            summary,
        });
        let mut failures = 0u32;
        let result = loop {
            match conn
                .peer
                .put(&name, bytes, require_verify, None, None)
                .await
            {
                Ok(sent) => break Ok(sent),
                Err(e) if conn.lost() => {
                    failures += 1;
                    if failures > RETRIES {
                        break Err(e.context(format!(
                            "the connection dropped {RETRIES} times while sending {name}"
                        )));
                    }
                    log::warn!("sending {name}: the connection dropped ({e:#}), reconnecting…");
                    crate::events::emit(&crate::events::ChildEvent::TransferReconnecting);
                    if let Err(re) = conn.reconnect(opts).await {
                        break Err(re.context(format!(
                            "the connection dropped ({e:#}) and did not come back"
                        )));
                    }
                }
                Err(e) => break Err(e),
            }
        };
        match result {
            Ok(sent) => {
                let summary = format!(
                    "sent {name} to {}:{} ({})",
                    conn.host,
                    conn.folder,
                    size(sent)
                );
                log::info!("{summary}");
                crate::events::emit(&crate::events::ChildEvent::TransferCompleted {
                    file: Some(name),
                    skipped: false,
                    summary,
                });
            }
            Err(e) => {
                let summary = format!("could not send {name} to {}: {e:#}", conn.host);
                log::warn!("{summary}");
                crate::events::emit(&crate::events::ChildEvent::TransferFailed { summary });
                failed += 1;
            }
        }
    }

    if let Some((_, conn, _)) = remote {
        conn.close().await;
    }
    Ok(failed)
}

/// `cl sync`: syncs once, or with `watch` keeps syncing whenever the source
/// changes until stopped.
pub fn run(opts: Options, watch: bool) -> Result<()> {
    crate::compact_runtime(2)?.block_on(async {
        let mut remote = Remote::connect(&opts).await?;
        let (source, destination) = remote.direction();
        log::info!("syncing {source} to {destination} over {}", remote.via);
        crate::events::emit(&crate::events::ChildEvent::SyncStarted {
            pull: opts.pull,
            remote: remote.host.clone(),
            route: remote.via.to_string(),
            destination: if opts.pull {
                destination.clone()
            } else {
                remote.folder.clone()
            },
            summary: format!("{source} to {destination}"),
        });
        if watch {
            return keep_syncing(remote, &opts, &source).await;
        }
        let result = sync_logged(&mut remote, &opts).await;
        remote.close().await;
        match result? {
            0 => Ok(()),
            n => bail!("{n} changes failed"),
        }
    })
}

/// Syncs, then looks at the source every few seconds and syncs again once a
/// change has settled. Never returns unless it can't start at all.
async fn keep_syncing(mut remote: Remote, opts: &Options, source: &str) -> Result<()> {
    let every = if opts.pull { WATCH_REMOTE } else { WATCH_LOCAL };
    // The source as of the last pass, and at the previous look.
    let mut synced: Option<Listing> = None;
    let mut seen: Option<Listing> = None;
    let mut next_full = Instant::now();
    let mut announced = false;
    loop {
        if remote.lost()
            && let Err(e) = remote.reconnect(opts).await
        {
            log::warn!("could not reconnect, trying again soon: {e:#}");
            tokio::time::sleep(WATCH_REMOTE).await;
            continue;
        }
        match remote.peer.list_source(&opts.job.exclude).await {
            Err(e) => log::warn!("could not look for changes: {e:#}"),
            Ok(current) => {
                let current = current.entries;
                let changed = synced.as_ref() != Some(&current);
                // Wait for a change to stop changing, unless it is the first look.
                let settled = synced.is_none() || seen.as_ref() == Some(&current);
                if (changed && settled) || Instant::now() >= next_full {
                    match sync_logged(&mut remote, opts).await {
                        Ok(failed) => {
                            synced = Some(current.clone());
                            next_full =
                                Instant::now() + if failed > 0 { RETRY_FAILED } else { RESYNC };
                            if !announced {
                                let summary = format!("watching {source} for changes");
                                log::info!("{summary}");
                                crate::events::emit(&crate::events::ChildEvent::SyncStatus {
                                    in_sync: false,
                                    watching: true,
                                    summary,
                                });
                                announced = true;
                            }
                        }
                        Err(e) => {
                            log::warn!("sync failed, trying again soon: {e:#}");
                            next_full = Instant::now() + RETRY_FAILED;
                        }
                    }
                }
                seen = Some(current);
            }
        }
        tokio::time::sleep(every).await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::sync::scan::Scan;

    #[derive(Clone)]
    struct MockEntry {
        meta: Meta,
        data: Vec<u8>,
    }

    #[derive(Default)]
    struct MockState {
        local: BTreeMap<String, MockEntry>,
        remote: BTreeMap<String, MockEntry>,
        copied: Vec<String>,
        deleted: Vec<(String, bool)>,
    }

    #[derive(Clone)]
    struct MockSyncPeer {
        root: PathBuf,
        pull: bool,
        state: Arc<Mutex<MockState>>,
    }

    impl MockSyncPeer {
        fn push() -> Self {
            Self {
                root: PathBuf::from("/mock/source"),
                pull: false,
                state: Arc::new(Mutex::new(MockState::default())),
            }
        }

        fn set_local(&self, path: &str, data: &[u8], modified: i64) {
            self.state.lock().unwrap().local.insert(
                path.to_string(),
                MockEntry {
                    meta: Meta {
                        dir: false,
                        bytes: data.len() as u64,
                        modified,
                    },
                    data: data.to_vec(),
                },
            );
        }

        fn set_remote(&self, path: &str, data: &[u8], modified: i64) {
            self.state.lock().unwrap().remote.insert(
                path.to_string(),
                MockEntry {
                    meta: Meta {
                        dir: false,
                        bytes: data.len() as u64,
                        modified,
                    },
                    data: data.to_vec(),
                },
            );
        }
    }

    fn scan_map(map: &BTreeMap<String, MockEntry>) -> Scan {
        Scan {
            entries: map.iter().map(|(k, v)| (k.clone(), v.meta)).collect(),
            stamps: BTreeMap::new(),
            incomplete: false,
        }
    }

    impl SyncPeer for MockSyncPeer {
        fn is_pull(&self) -> bool {
            self.pull
        }

        fn local_root(&self) -> &Path {
            &self.root
        }

        fn is_connection_lost(&self) -> bool {
            false
        }

        async fn list_local(&self, _exclude: &[String]) -> Result<Scan> {
            Ok(scan_map(&self.state.lock().unwrap().local))
        }

        async fn list_remote(&self, _exclude: &[String]) -> Result<Scan> {
            Ok(scan_map(&self.state.lock().unwrap().remote))
        }

        async fn hash_local(&self, rel: &str) -> Result<[u8; 32]> {
            let state = self.state.lock().unwrap();
            let entry = state.local.get(rel).context("missing local file")?;
            let d = ring::digest::digest(&ring::digest::SHA256, &entry.data);
            Ok(d.as_ref().try_into().unwrap())
        }

        async fn hash_remote(&self, rel: &str) -> Result<Option<[u8; 32]>> {
            let state = self.state.lock().unwrap();
            let entry = state.remote.get(rel).context("missing remote file")?;
            let d = ring::digest::digest(&ring::digest::SHA256, &entry.data);
            Ok(Some(d.as_ref().try_into().unwrap()))
        }

        async fn copy(
            &self,
            rel: &str,
            meta: Meta,
            require_verify: bool,
            folder: Option<&transfer::FolderProgress>,
            modified_override: Option<i64>,
        ) -> Result<u64> {
            self.put(rel, meta.bytes, require_verify, folder, modified_override)
                .await
        }

        async fn put(
            &self,
            rel: &str,
            _planned_bytes: u64,
            _require_verify: bool,
            _folder: Option<&transfer::FolderProgress>,
            modified_override: Option<i64>,
        ) -> Result<u64> {
            let mut state = self.state.lock().unwrap();
            let mut entry = state.local.get(rel).context("missing local file")?.clone();
            if let Some(m) = modified_override {
                entry.meta.modified = m;
            }
            let bytes = entry.meta.bytes;
            state.remote.insert(rel.to_string(), entry);
            state.copied.push(rel.to_string());
            Ok(bytes)
        }

        async fn delete(&self, rel: &str, dir: bool) -> Result<()> {
            let mut state = self.state.lock().unwrap();
            state.remote.remove(rel);
            state.deleted.push((rel.to_string(), dir));
            Ok(())
        }

        async fn make_dir(&self, rel: &str) -> Result<()> {
            self.state.lock().unwrap().remote.insert(
                rel.to_string(),
                MockEntry {
                    meta: Meta::DIR,
                    data: Vec::new(),
                },
            );
            Ok(())
        }
    }

    #[tokio::test]
    async fn pass_uses_sync_peer_seam_to_skip_identical_copy_new_and_delete_stale() -> Result<()> {
        let peer = MockSyncPeer::push();
        peer.set_local("same.txt", b"identical", 2000);
        peer.set_remote("same.txt", b"identical", 1000); // different mtime, same SHA-256
        peer.set_local("new.txt", b"brand-new", 2000);
        peer.set_remote("stale.txt", b"remove-me", 1000);

        let job = Job {
            delete: true,
            verify: true,
            ..Default::default()
        };
        let mut done = Done::default();
        let failed = pass(&peer, &job, &mut done).await?;
        assert!(failed.is_empty());
        assert_eq!(done.skipped, 1);
        assert_eq!(done.copied, 1);
        assert_eq!(done.deleted, 1);

        let state = peer.state.lock().unwrap();
        assert_eq!(state.copied, vec!["new.txt"]);
        assert_eq!(state.deleted, vec![("stale.txt".to_string(), false)]);
        assert_eq!(state.remote["new.txt"].data, b"brand-new");
        Ok(())
    }

    #[tokio::test]
    async fn verify_push_repairs_corrupt_remote_file_and_flags_strict_extras() -> Result<()> {
        let peer = MockSyncPeer::push();
        peer.set_local("data.bin", b"good-bytes", 2000);
        peer.set_remote("data.bin", b"XXXX-bytes", 2000); // same size & mtime, corrupt content
        peer.set_remote("extra.txt", b"stray", 2000);

        let job = Job {
            verify: true,
            strict_verify: true,
            ..Default::default()
        };
        let mut done = Done::default();
        let failed = verify_push(&peer, &job, &mut done).await?;
        assert_eq!(done.copied, 1);
        assert_eq!(
            peer.state.lock().unwrap().remote["data.bin"].data,
            b"good-bytes"
        );
        assert_eq!(failed.len(), 1);
        assert!(failed[0].contains("extra.txt"));
        Ok(())
    }

    /// A build on the destination compares a source's time with its own older
    /// output. A source edited long ago in another checkout must still look newer.
    #[tokio::test]
    async fn fresh_mtime_stamps_a_changed_file_with_the_current_time() -> Result<()> {
        let peer = MockSyncPeer::push();
        // Edited last year here; the destination holds another checkout's newer copy.
        peer.set_local("Source/Game.cpp", b"fixed code!", 1_000);
        peer.set_remote("Source/Game.cpp", b"old code", 5_000);
        peer.set_local("Source/Same.h", b"same", 2_000);
        peer.set_remote("Source/Same.h", b"same", 2_000);

        let before = millis(SystemTime::now());
        let job = Job {
            fresh_mtime: true,
            ..Default::default()
        };
        let mut done = Done::default();
        let failed = pass(&peer, &job, &mut done).await?;
        assert!(failed.is_empty());

        let state = peer.state.lock().unwrap();
        assert_eq!(state.copied, vec!["Source/Game.cpp"]);
        assert_eq!(state.remote["Source/Game.cpp"].data, b"fixed code!");
        assert!(state.remote["Source/Game.cpp"].meta.modified >= before);
        // An unchanged file keeps its time, so nothing is rebuilt for it.
        assert_eq!(state.remote["Source/Same.h"].meta.modified, 2_000);
        Ok(())
    }

    #[tokio::test]
    async fn fresh_mtime_never_moves_a_file_time_backwards_or_behind_the_remote_clock() -> Result<()>
    {
        let peer = MockSyncPeer::push();
        peer.set_local("a.txt", b"new", 1_000);
        let ahead = millis(SystemTime::now()) + 3_600_000;
        let job = Job {
            fresh_mtime: true,
            remote_now_ms: Some(ahead),
            ..Default::default()
        };
        let mut done = Done::default();
        pass(&peer, &job, &mut done).await?;
        assert_eq!(
            peer.state.lock().unwrap().remote["a.txt"].meta.modified,
            ahead
        );
        Ok(())
    }
}
