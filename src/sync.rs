//! Mirroring a folder to or from another computer (`cl sync`).
//!
//! One side is the source and the other the destination. Each pass lists
//! both folders, compares files by length and modification time, and copies
//! what is missing or different to the destination, giving each copy the
//! source's modification time so the next pass sees the two as the same.
//! With `delete`, what the source lacks is removed from the destination.
//! Nothing flows back from the destination: it is a one-way mirror, and a
//! file changed only at the destination is replaced by the source's copy.
//!
//! The host serves `SyncOp` streams on a `Sync` or `LanSync` connection
//! (`serve`); the client lists, plans and drives every change (`pass`).
//! Copies go through the same resumable part files as `cl send`, so a large
//! file cut off part-way continues on the next attempt. Links are never
//! followed or copied.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncSeekExt;

use crate::lan::Route;
use crate::proto::{
    self, FileDigest, RemoteFile, Request, SyncEntry, SyncListing, SyncListingStamps, SyncOp,
    SyncPut, UploadMultipath, UploadReply,
};
use crate::transfer::{self, Part, STALL, size};

/// Copies in flight at once, so many small files don't wait on each other.
const PARALLEL: usize = 8;
/// Longest path a listing carries; anything longer is left out.
const MAX_PATH: usize = 8 * 1024;
/// Roughly how much of a listing goes in one message.
const LIST_CHUNK: usize = 32 * 1024;
/// How many times in a row a pass reconnects without getting further.
const RETRIES: u32 = 5;
const RECONNECT_FOR: Duration = Duration::from_secs(120);
/// How often `--watch` looks at a local or a remote source for changes.
const WATCH_LOCAL: Duration = Duration::from_secs(2);
const WATCH_REMOTE: Duration = Duration::from_secs(10);
/// `--watch` syncs this often even when the source looks unchanged, which
/// also repairs changes made at the destination.
const RESYNC: Duration = Duration::from_secs(10 * 60);
/// After a pass with failures, how soon `--watch` tries again.
const RETRY_FAILED: Duration = Duration::from_secs(60);

/// A file or folder in a listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Meta {
    pub dir: bool,
    pub bytes: u64,
    /// Milliseconds since 1970.
    pub modified: i64,
}

impl Meta {
    const DIR: Meta = Meta {
        dir: true,
        bytes: 0,
        modified: 0,
    };
}

/// A folder's contents by relative path (`/` between names).
pub type Listing = BTreeMap<String, Meta>;

/// What scanning a folder found.
#[derive(Debug, Default)]
pub struct Scan {
    pub entries: Listing,
    /// Per-file identity stamps (`dev`/`ino`/`ctime`/`mtime_nsec` on Unix;
    /// `creation_time`/`last_write_time`/`file_attributes` on Windows) used to
    /// detect changes without re-hashing unchanged files.
    stamps: BTreeMap<String, [u8; 16]>,
    /// Some folders couldn't be read, so deleting by this listing is unsafe.
    pub incomplete: bool,
}

/// Snapshot of a regular file's size, exact modification timestamp, and
/// optional OS-level identity stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    bytes: u64,
    modified: i64,
    stamp: Option<[u8; 16]>,
}

impl Scan {
    fn fingerprint(&self, path: &str, meta: Meta) -> FileFingerprint {
        FileFingerprint {
            bytes: meta.bytes,
            modified: meta.modified,
            stamp: self.stamps.get(path).copied(),
        }
    }
}

/// Computes a non-zero 16-byte identity stamp for a regular file from its OS
/// metadata so same-size edits or replacements are detected even when
/// millisecond modification timestamps match.
fn file_stamp(meta: &std::fs::Metadata) -> [u8; 16] {
    let mut stamp = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let mut buf = [0u8; 56];
            buf[0..8].copy_from_slice(&meta.dev().to_le_bytes());
            buf[8..16].copy_from_slice(&meta.ino().to_le_bytes());
            buf[16..24].copy_from_slice(&meta.size().to_le_bytes());
            buf[24..32].copy_from_slice(&meta.mtime().to_le_bytes());
            buf[32..40].copy_from_slice(&meta.mtime_nsec().to_le_bytes());
            buf[40..48].copy_from_slice(&meta.ctime().to_le_bytes());
            buf[48..56].copy_from_slice(&meta.ctime_nsec().to_le_bytes());
            transfer::digest(&[&buf])
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            let mut buf = [0u8; 28];
            buf[0..8].copy_from_slice(&meta.file_size().to_le_bytes());
            buf[8..16].copy_from_slice(&meta.creation_time().to_le_bytes());
            buf[16..24].copy_from_slice(&meta.last_write_time().to_le_bytes());
            buf[24..28].copy_from_slice(&meta.file_attributes().to_le_bytes());
            transfer::digest(&[&buf])
        }
        #[cfg(not(any(unix, windows)))]
        {
            let mut buf = [0u8; 24];
            buf[0..8].copy_from_slice(&meta.len().to_le_bytes());
            let nanos = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            buf[8..24].copy_from_slice(&nanos.to_le_bytes());
            transfer::digest(&[&buf])
        }
    };
    // All-zero is reserved for directories / missing stamps on the wire.
    if stamp == [0u8; 16] {
        stamp[0] = 1;
    }
    stamp
}

fn fingerprint_from_meta(meta: &std::fs::Metadata) -> FileFingerprint {
    FileFingerprint {
        bytes: meta.len(),
        modified: meta.modified().map(millis).unwrap_or(0),
        stamp: Some(file_stamp(meta)),
    }
}

// ---------------------------------------------------------------------------
// Paths, names and times

/// Whether `name` is one folder or file name that is safe to create here.
fn valid_name(name: &str) -> bool {
    let basic =
        !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0']);
    #[cfg(windows)]
    {
        basic && is_valid_windows_name(name)
    }
    #[cfg(not(windows))]
    {
        basic
    }
}

/// Checks Windows NTFS filename rules without rejecting valid leading spaces
/// or long multi-byte UTF-8 names that fit in 255 UTF-16 code units.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_valid_windows_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    if name.ends_with(['.', ' ']) {
        return false;
    }
    if name.chars().any(|c| {
        matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control()
    }) {
        return false;
    }
    if name.encode_utf16().count() > 255 {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0');
    !reserved
}

/// `rel`, a path from a listing, under `root`. Refuses anything that could
/// leave `root`.
fn rel_path(root: &Path, rel: &str) -> Result<PathBuf> {
    ensure!(!rel.is_empty(), "empty path");
    let mut path = root.to_path_buf();
    for name in rel.split('/') {
        ensure!(valid_name(name), "`{rel}` is not a valid name here");
        path.push(name);
    }
    Ok(path)
}

/// Refuses `path` when a folder between `root` and it is a link, which could
/// lead outside `root`.
fn check_no_links(root: &Path, path: &Path) -> Result<()> {
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d == root || !d.starts_with(root) {
            break;
        }
        if std::fs::symlink_metadata(d).is_ok_and(|m| m.file_type().is_symlink()) {
            bail!("{} is a link, and sync doesn't follow links", d.display());
        }
        dir = d.parent();
    }
    Ok(())
}

/// Creates the folders above `path`, which must stay inside `root`.
async fn make_parents(root: &Path, path: &Path) -> Result<PathBuf> {
    let parent = path.parent().context("no parent folder")?.to_path_buf();
    check_no_links(root, path)?;
    tokio::fs::create_dir_all(&parent)
        .await
        .with_context(|| format!("could not create {}", parent.display()))?;
    check_no_links(root, path)?;
    Ok(parent)
}

fn is_part_file(name: &str) -> bool {
    name.starts_with(transfer::PART_PREFIX)
        && (name.ends_with(".part") || name.ends_with(".resume"))
}

/// Whether a file or folder called `name` is left out of a sync: it matches
/// one of `exclude`, or is an unfinished transfer.
fn excluded(name: &str, exclude: &[String]) -> bool {
    is_part_file(name) || exclude.iter().any(|p| glob(p, name))
}

/// Matches `name` against `pattern`, where `*` stands for any run of
/// characters and `?` for one.
fn glob(pattern: &str, name: &str) -> bool {
    let (p, n): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ni));
            pi += 1;
        } else if let Some((sp, sn)) = star {
            // Let the last `*` take one more character.
            star = Some((sp, sn + 1));
            pi = sp + 1;
            ni = sn + 1;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

fn millis(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

fn time(ms: i64) -> SystemTime {
    if ms >= 0 {
        UNIX_EPOCH + Duration::from_millis(ms as u64)
    } else {
        UNIX_EPOCH - Duration::from_millis(ms.unsigned_abs())
    }
}

/// Whether two modification times are the same file version. Some drives
/// keep whole seconds (HFS+) or even seconds (FAT), so a time in whole
/// seconds matches anything within two seconds of it.
fn same_time(a: i64, b: i64) -> bool {
    let coarse = a.rem_euclid(1000) == 0 || b.rem_euclid(1000) == 0;
    a == b || (coarse && a.abs_diff(b) < 2000)
}

/// Lists everything under `root`, leaving out links, unusual files and
/// names in `exclude`. A missing `root` lists as empty when `missing_ok`.
pub fn scan(root: &Path, exclude: &[String], missing_ok: bool) -> Result<Scan> {
    let mut scan = Scan::default();
    if missing_ok && !root.exists() {
        return Ok(scan);
    }
    let mut pending = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if prefix.is_empty() => {
                return Err(e).with_context(|| format!("cannot read {}", dir.display()));
            }
            Err(e) => {
                log::warn!("could not read {}: {e}", dir.display());
                scan.incomplete = true;
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    log::warn!("could not read {}: {e}", dir.display());
                    scan.incomplete = true;
                    continue;
                }
            };
            let Ok(name) = entry.file_name().into_string() else {
                log::warn!(
                    "left out {}: its name isn't valid Unicode",
                    entry.path().display()
                );
                continue;
            };
            if excluded(&name, exclude) {
                continue;
            }
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if rel.len() > MAX_PATH {
                log::warn!("left out {}: the path is too long", entry.path().display());
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                scan.incomplete = true;
                continue;
            };
            if kind.is_dir() {
                pending.push((entry.path(), rel.clone()));
                scan.entries.insert(rel, Meta::DIR);
            } else if kind.is_file() {
                let Ok(meta) = entry.metadata() else {
                    scan.incomplete = true;
                    continue;
                };
                let modified = meta.modified().map(millis).unwrap_or(0);
                scan.stamps.insert(rel.clone(), file_stamp(&meta));
                scan.entries.insert(
                    rel,
                    Meta {
                        dir: false,
                        bytes: meta.len(),
                        modified,
                    },
                );
            } else {
                // Links, sockets and devices aren't synced.
                log::debug!("left out {rel}, which is not a file or folder");
            }
        }
    }
    Ok(scan)
}

// ---------------------------------------------------------------------------
// Planning

/// What a pass changes at the destination.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// Files (`false`) and folders (`true`) to delete, contents first.
    pub delete: Vec<(String, bool)>,
    /// Empty folders to create. Folders with something copied into them are
    /// created by the copy.
    pub mkdir: Vec<String>,
    /// Files to copy.
    pub copy: Vec<(String, Meta)>,
    /// Source files that a folder at the destination is in the way of. Only
    /// `delete` removes a folder.
    pub blocked: Vec<String>,
}

#[cfg(test)]
impl Plan {
    pub fn is_empty(&self) -> bool {
        self.delete.is_empty() && self.mkdir.is_empty() && self.copy.is_empty()
    }
}

/// Works out how to make `dst` match `src`.
pub fn plan(src: &Listing, dst: &Listing, delete: bool) -> Plan {
    let mut plan = Plan::default();
    let mut doomed = BTreeSet::new();
    let mut mkdir = Vec::new();
    for (path, s) in src {
        match (s.dir, dst.get(path)) {
            (true, Some(d)) if d.dir => {}
            (true, other) => {
                // A file where the folder goes is replaced, like any file.
                if other.is_some() {
                    doomed.insert(path.clone());
                }
                mkdir.push(path.clone());
            }
            (false, Some(d)) if d.dir => {
                if delete {
                    // Its contents aren't in the source, so they go too.
                    doomed.insert(path.clone());
                    plan.copy.push((path.clone(), *s));
                } else {
                    plan.blocked.push(path.clone());
                }
            }
            (false, Some(d)) if d.bytes == s.bytes && same_time(d.modified, s.modified) => {}
            (false, _) => plan.copy.push((path.clone(), *s)),
        }
    }
    if delete {
        doomed.extend(dst.keys().filter(|p| !src.contains_key(*p)).cloned());
    }
    // A path sorts before everything inside it, so in reverse the contents
    // of a folder come before the folder.
    plan.delete = doomed
        .into_iter()
        .rev()
        .map(|p| {
            let dir = dst.get(&p).is_some_and(|m| m.dir);
            (p, dir)
        })
        .collect();
    let creating: BTreeSet<&str> = mkdir
        .iter()
        .map(String::as_str)
        .chain(plan.copy.iter().map(|(p, _)| p.as_str()))
        .collect();
    plan.mkdir = mkdir
        .iter()
        .filter(|p| {
            let inside = format!("{p}/");
            !creating
                .range(inside.as_str()..)
                .next()
                .is_some_and(|q| q.starts_with(&inside))
        })
        .cloned()
        .collect();
    plan
}

// ---------------------------------------------------------------------------
// The host's side

/// Serves sync requests on `conn` until it closes, for the folder `root`.
/// `from` names the other device, to keep its interrupted copies apart.
pub async fn serve(conn: quinn::Connection, from: String, root: PathBuf) {
    let root = Arc::new(root);
    let from: Arc<str> = from.into();
    let mut tasks = tokio::task::JoinSet::new();
    while let Ok((send, recv)) = conn.accept_bi().await {
        let (from, root) = (from.clone(), root.clone());
        tasks.spawn(async move {
            if let Err(e) = serve_op(send, recv, &from, &root).await {
                log::debug!("sync stream ended: {e:#}");
            }
        });
        while tasks.try_join_next().is_some() {}
    }
    // Let copies the connection cut off keep their parts for a resume.
    while tasks.join_next().await.is_some() {}
}

async fn serve_op(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    from: &str,
    root: &Path,
) -> Result<()> {
    let (op, compressed, multipath): (SyncOp, bool, Option<UploadMultipath>) =
        tokio::time::timeout(STALL, proto::read_msg_with2(&mut recv))
            .await
            .context("no sync request")??
            .context("no sync request")?;
    match op {
        SyncOp::List { exclude } => {
            let _ = recv.stop(0u32.into());
            serve_list(send, root, exclude).await
        }
        SyncOp::Put(put) => {
            if let Some(UploadMultipath::Lane { transfer_id }) = multipath {
                return transfer::serve_multipath_lane(send, recv, from, transfer_id).await;
            }
            let result = save(
                &mut send, &mut recv, &put, compressed, multipath, from, root,
            )
            .await;
            match &result {
                Ok(_) => log::debug!("synced {} from {from}", put.path),
                Err(e) => log::warn!("could not sync {} from {from}: {e:#}", put.path),
            }
            answer_digest(send, recv, result.map(|sha256| (put.path, sha256))).await
        }
        SyncOp::Get {
            path,
            bytes,
            modified,
            offset,
        } => {
            let _ = recv.stop(0u32.into());
            serve_get(send, from, root, &path, bytes, modified, offset, compressed).await
        }
        SyncOp::MakeDir { path } => {
            let result = make_dir(root, &path).await;
            answer(send, recv, result.map(|()| path)).await
        }
        SyncOp::Delete { path, dir } => {
            let result = remove(root, &path, dir).await;
            if result.is_ok() {
                log::debug!("deleted {path} for {from}");
            }
            answer(send, recv, result.map(|()| path)).await
        }
        SyncOp::Stat { path } => {
            let _ = recv.stop(0u32.into());
            serve_stat(send, root, &path).await
        }
        SyncOp::Hash { path } => {
            let _ = recv.stop(0u32.into());
            serve_hash(send, root, &path).await
        }
    }
}

/// Sends the outcome of an operation and finishes the stream.
async fn answer(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    result: Result<String>,
) -> Result<()> {
    let reply = match result {
        Ok(name) => UploadReply::Saved { name },
        Err(e) => UploadReply::Failed(format!("{e:#}")),
    };
    // Stop the sender if a file was refused part-way.
    let _ = recv.stop(0u32.into());
    tokio::time::timeout(Duration::from_secs(5), async {
        proto::write_msg(&mut send, &reply).await?;
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

/// Sends `UploadReply::Saved` with its `FileDigest` extension, or `Failed`.
async fn answer_digest(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    result: Result<(String, [u8; 32])>,
) -> Result<()> {
    let _ = recv.stop(0u32.into());
    tokio::time::timeout(Duration::from_secs(5), async {
        match result {
            Ok((name, sha256)) => {
                proto::write_msg_with(
                    &mut send,
                    &UploadReply::Saved { name },
                    &FileDigest {
                        sha256: Some(sha256),
                    },
                )
                .await?;
            }
            Err(e) => {
                proto::write_msg(&mut send, &UploadReply::Failed(format!("{e:#}"))).await?;
            }
        }
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

async fn write_listing_chunk(
    send: &mut quinn::SendStream,
    chunk: Vec<SyncEntry>,
    stamps: Vec<[u8; 16]>,
) -> Result<()> {
    let msg = SyncListing::Entries(chunk);
    let ext = SyncListingStamps { stamps };
    // Append per-entry identity stamps when they fit inside the frame limit;
    // older clients ignore the extension and we fall back to plain entries if a
    // single very long path would exceed MAX_MESSAGE with stamps attached.
    let fits = postcard::to_stdvec(&msg)
        .ok()
        .zip(postcard::to_stdvec(&ext).ok())
        .is_some_and(|(a, b)| a.len() + b.len() <= proto::MAX_MESSAGE);
    if fits {
        proto::write_msg_with(send, &msg, &ext).await
    } else {
        proto::write_msg(send, &msg).await
    }
}

async fn serve_list(mut send: quinn::SendStream, root: &Path, exclude: Vec<String>) -> Result<()> {
    let dir = root.to_path_buf();
    let scanned = tokio::task::spawn_blocking(move || scan(&dir, &exclude, true)).await?;
    let scan = match scanned {
        Ok(scan) => scan,
        Err(e) => {
            proto::write_msg(&mut send, &SyncListing::Failed(format!("{e:#}"))).await?;
            send.finish()?;
            return Ok(());
        }
    };
    let mut chunk = Vec::new();
    let mut stamps = Vec::new();
    let mut used = 0;
    for (path, meta) in scan.entries {
        let entry_bytes = path.len() + 40;
        if !chunk.is_empty() && used + entry_bytes > LIST_CHUNK {
            write_listing_chunk(
                &mut send,
                std::mem::take(&mut chunk),
                std::mem::take(&mut stamps),
            )
            .await?;
            used = 0;
        }
        used += entry_bytes;
        let stamp = if meta.dir {
            [0u8; 16]
        } else {
            scan.stamps.get(&path).copied().unwrap_or([0u8; 16])
        };
        chunk.push(SyncEntry {
            path,
            dir: meta.dir,
            bytes: meta.bytes,
            modified: meta.modified,
        });
        stamps.push(stamp);
    }
    if !chunk.is_empty() {
        write_listing_chunk(&mut send, chunk, stamps).await?;
    }
    proto::write_msg(
        &mut send,
        &SyncListing::Done {
            incomplete: scan.incomplete,
        },
    )
    .await?;
    send.finish()?;
    let _ = tokio::time::timeout(Duration::from_secs(5), send.stopped()).await;
    Ok(())
}

/// Receives a file into a part beside its place and swaps it in.
/// Returns the SHA-256 digest of the saved file.
#[allow(clippy::too_many_arguments)]
async fn save(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    put: &SyncPut,
    compressed: bool,
    multipath: Option<UploadMultipath>,
    from: &str,
    root: &Path,
) -> Result<[u8; 32]> {
    let dest = rel_path(root, &put.path)?;
    if tokio::fs::symlink_metadata(&dest)
        .await
        .is_ok_and(|m| m.is_dir())
    {
        bail!("{} is a folder", dest.display());
    }
    let parent = make_parents(root, &dest).await?;
    let id = transfer::part_id(from, &put.key, &put.path, put.bytes);
    let mut part = Part::open(&parent, Some(id), put.bytes).await?;
    if part.written > 0 {
        log::info!(
            "resuming {} from {from} at {} of {}",
            put.path,
            size(part.written),
            size(put.bytes)
        );
    }
    let mut tracker = transfer::TransferTracker::start(
        transfer::Direction::Incoming,
        from,
        &put.path,
        &root.display().to_string(),
        part.written,
        put.bytes,
    );
    let received = if let Some(UploadMultipath::Primary { transfer_id }) = multipath {
        part.receive_multipath(
            send,
            recv,
            from,
            transfer_id,
            put.bytes,
            compressed,
            Some(&mut tracker),
        )
        .await
    } else {
        transfer::reply_resume(send, part.written, compressed).await?;
        part.receive(recv, put.bytes, compressed, None, Some(&mut tracker), None)
            .await
    };
    if let Err(e) = received {
        part.interrupted().await;
        return Err(e);
    }
    drop(tracker);
    part.finish_replacing(&dest, time(put.modified)).await
}

/// Sends a file the client saw in a listing, from `offset`.
#[allow(clippy::too_many_arguments)]
async fn serve_get(
    mut send: quinn::SendStream,
    from: &str,
    root: &Path,
    rel: &str,
    bytes: u64,
    modified: i64,
    offset: u64,
    compressed: bool,
) -> Result<()> {
    let opened = async {
        let path = rel_path(root, rel)?;
        check_no_links(root, &path)?;
        let meta = tokio::fs::symlink_metadata(&path)
            .await
            .with_context(|| format!("cannot read {rel}"))?;
        ensure!(meta.is_file(), "{rel} is not a file");
        let now = meta.modified().map(millis).unwrap_or(0);
        ensure!(
            meta.len() == bytes && now == modified,
            "{rel} changed since it was listed"
        );
        ensure!(offset <= bytes, "asked for more than the file holds");
        let mut file = tokio::fs::File::open(&path)
            .await
            .with_context(|| format!("cannot open {rel}"))?;
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        anyhow::Ok(file)
    }
    .await;
    let mut file = match opened {
        Ok(file) => file,
        Err(e) => {
            proto::write_msg(&mut send, &UploadReply::Failed(format!("{e:#}"))).await?;
            send.finish()?;
            return Ok(());
        }
    };
    transfer::reply_resume(&mut send, offset, compressed).await?;
    let mut tracker = transfer::TransferTracker::start(
        transfer::Direction::Outgoing,
        from,
        rel,
        &root.display().to_string(),
        offset,
        bytes,
    );
    let mut buf = vec![
        0u8;
        if compressed {
            transfer::CHUNK
        } else {
            transfer::RAW_CHUNK
        }
    ];
    let mut encoded = Vec::new();
    let mut sent = offset;
    while sent < bytes {
        let want = (bytes - sent).min(buf.len() as u64) as usize;
        let count = transfer::write_chunk(
            &mut file,
            &mut send,
            &mut buf[..want],
            compressed,
            &mut encoded,
        )
        .await
        .with_context(|| format!("could not send {rel}"))?;
        sent += count as u64;
        tracker.update(sent);
    }
    drop(tracker);
    log::info!("sent {rel} ({}) to {from}", size(bytes));
    send.finish()?;
    let _ = tokio::time::timeout(Duration::from_secs(5), send.stopped()).await;
    Ok(())
}

/// Describes one file or folder under `root`, for downloading individual files
/// or distinguishing files from folders.
async fn serve_stat(mut send: quinn::SendStream, root: &Path, rel: &str) -> Result<()> {
    let reply = match stat_entry(root, rel).await {
        Ok(entry) => SyncListing::Entries(vec![entry]),
        Err(e) => SyncListing::Failed(format!("{e:#}")),
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        proto::write_msg(&mut send, &reply).await?;
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

async fn stat_entry(root: &Path, rel: &str) -> Result<SyncEntry> {
    let path = rel_path(root, rel)?;
    check_no_links(root, &path)?;
    let meta = tokio::fs::symlink_metadata(&path)
        .await
        .with_context(|| format!("cannot read {rel}"))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "{rel} is a link, which cannot be transferred"
    );
    if meta.is_dir() {
        Ok(SyncEntry {
            path: rel.to_string(),
            dir: true,
            bytes: 0,
            modified: 0,
        })
    } else if meta.is_file() {
        Ok(SyncEntry {
            path: rel.to_string(),
            dir: false,
            bytes: meta.len(),
            modified: meta.modified().map(millis).unwrap_or(0),
        })
    } else {
        bail!("{rel} is neither a file nor a folder");
    }
}

/// Computes the SHA-256 digest of one regular file under `root`.
async fn serve_hash(mut send: quinn::SendStream, root: &Path, rel: &str) -> Result<()> {
    let result = hash_entry(root, rel).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        match result {
            Ok(sha256) => {
                proto::write_msg_with(
                    &mut send,
                    &UploadReply::Saved {
                        name: rel.to_string(),
                    },
                    &FileDigest {
                        sha256: Some(sha256),
                    },
                )
                .await?;
            }
            Err(e) => {
                proto::write_msg(&mut send, &UploadReply::Failed(format!("{e:#}"))).await?;
            }
        }
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

async fn hash_entry(root: &Path, rel: &str) -> Result<[u8; 32]> {
    let path = rel_path(root, rel)?;
    check_no_links(root, &path)?;
    let meta = tokio::fs::symlink_metadata(&path)
        .await
        .with_context(|| format!("cannot read {rel}"))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "{rel} is a link, which cannot be verified"
    );
    ensure!(meta.is_file(), "{rel} is not a file");
    tokio::task::spawn_blocking(move || transfer::hash_file(&path)).await?
}

/// The folder a `Request::Sync` names on this computer: `subfolder` in
/// `folder`, or in the received-files folder. `folder` must exist;
/// `subfolder` may not yet.
pub fn host_folder(folder: Option<&str>, subfolder: Option<&str>) -> Result<PathBuf> {
    let base = match folder.map(str::trim).filter(|f| !f.is_empty()) {
        Some(path) => transfer::chosen_folder(path)?,
        None => transfer::folder()?,
    };
    match subfolder {
        None => Ok(base),
        Some(name) => {
            ensure!(valid_name(name), "`{name}` is not a usable folder name");
            let root = base.join(name);
            if let Ok(meta) = std::fs::symlink_metadata(&root) {
                ensure!(
                    meta.is_dir() || meta.file_type().is_symlink() && root.is_dir(),
                    "{} is not a folder",
                    root.display()
                );
            }
            Ok(root)
        }
    }
}

async fn make_dir(root: &Path, rel: &str) -> Result<()> {
    let path = rel_path(root, rel)?;
    check_no_links(root, &path)?;
    tokio::fs::create_dir_all(&path)
        .await
        .with_context(|| format!("could not create {}", path.display()))
}

async fn remove(root: &Path, rel: &str, dir: bool) -> Result<()> {
    let path = rel_path(root, rel)?;
    check_no_links(root, &path)?;
    let mut result = if dir {
        tokio::fs::remove_dir(&path).await
    } else {
        tokio::fs::remove_file(&path).await
    };
    if let Err(e) = &result {
        if !dir && e.kind() == std::io::ErrorKind::PermissionDenied {
            // Windows (and NTFS read-only files) refuse deletion until the
            // read-only bit is cleared.
            if let Ok(meta) = tokio::fs::metadata(&path).await {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    #[allow(clippy::permissions_set_readonly_false)]
                    perms.set_readonly(false);
                    let _ = tokio::fs::set_permissions(&path, perms).await;
                    result = tokio::fs::remove_file(&path).await;
                }
            }
        } else if dir && e.kind() == std::io::ErrorKind::DirectoryNotEmpty {
            // Leftover `.ord-*.part` / `.resume` files are excluded from sync
            // listings; remove only those so an otherwise-empty folder can be deleted.
            if let Ok(mut entries) = tokio::fs::read_dir(&path).await {
                while let Ok(Some(entry)) = entries.next_entry().await {
                    if let Ok(name) = entry.file_name().into_string()
                        && is_part_file(&name)
                    {
                        let _ = tokio::fs::remove_file(entry.path()).await;
                    }
                }
            }
            result = tokio::fs::remove_dir(&path).await;
        }
    }
    match result {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("could not delete {}", path.display())),
    }
}

// ---------------------------------------------------------------------------
// The client's side

/// Talks to the host's `serve` on one connection (plus optional secondary
/// simultaneous LAN connections when speed is unlimited).
#[derive(Clone)]
struct Peer {
    conn: quinn::Connection,
    extra: Vec<quinn::Connection>,
    multipath: bool,
    next_conn: Arc<AtomicUsize>,
    /// This computer's folder.
    local: Arc<PathBuf>,
    /// The host's name, to keep interrupted pulls from different hosts apart.
    host: Arc<str>,
    pull: bool,
    #[cfg(test)]
    local_hashes: Arc<AtomicUsize>,
    #[cfg(test)]
    remote_hashes: Arc<AtomicUsize>,
    #[cfg(test)]
    local_lists: Arc<AtomicUsize>,
    #[cfg(test)]
    remote_lists: Arc<AtomicUsize>,
}

impl Peer {
    #[allow(dead_code)]
    fn single(conn: quinn::Connection, local: Arc<PathBuf>, host: Arc<str>, pull: bool) -> Self {
        Self {
            conn,
            extra: Vec::new(),
            multipath: false,
            next_conn: Arc::new(AtomicUsize::new(0)),
            local,
            host,
            pull,
            #[cfg(test)]
            local_hashes: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            remote_hashes: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            local_lists: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            remote_lists: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[cfg(test)]
    fn hash_counts(&self) -> (usize, usize) {
        (
            self.local_hashes.load(Ordering::Relaxed),
            self.remote_hashes.load(Ordering::Relaxed),
        )
    }

    #[cfg(test)]
    fn reset_hash_counts(&self) {
        self.local_hashes.store(0, Ordering::Relaxed);
        self.remote_hashes.store(0, Ordering::Relaxed);
    }

    #[cfg(test)]
    fn list_counts(&self) -> (usize, usize) {
        (
            self.local_lists.load(Ordering::Relaxed),
            self.remote_lists.load(Ordering::Relaxed),
        )
    }

    #[cfg(test)]
    fn reset_list_counts(&self) {
        self.local_lists.store(0, Ordering::Relaxed);
        self.remote_lists.store(0, Ordering::Relaxed);
    }

    fn next_live_conn(&self) -> quinn::Connection {
        if self.extra.is_empty() {
            return self.conn.clone();
        }
        let mut live = Vec::with_capacity(1 + self.extra.len());
        if self.conn.close_reason().is_none() {
            live.push(&self.conn);
        }
        for c in &self.extra {
            if c.close_reason().is_none() {
                live.push(c);
            }
        }
        if live.len() >= 2 {
            live[self.next_conn.fetch_add(1, Ordering::Relaxed) % live.len()].clone()
        } else {
            live.first().copied().unwrap_or(&self.conn).clone()
        }
    }

    async fn open(&self, op: &SyncOp) -> Result<(quinn::SendStream, quinn::RecvStream)> {
        self.open_on(&self.conn, op).await
    }

    async fn open_on(
        &self,
        conn: &quinn::Connection,
        op: &SyncOp,
    ) -> Result<(quinn::SendStream, quinn::RecvStream)> {
        let (mut send, recv) = conn.open_bi().await?;
        match op {
            SyncOp::Put(put) => {
                proto::write_msg_with(&mut send, op, &transfer::should_compress(&put.path)).await?;
            }
            SyncOp::Get { path, .. } => {
                proto::write_msg_with(&mut send, op, &transfer::should_compress(path)).await?;
            }
            _ => {
                proto::write_msg(&mut send, op).await?;
            }
        }
        Ok((send, recv))
    }

    /// Runs an operation that is answered `Saved` or `Failed`.
    async fn simple(&self, op: SyncOp) -> Result<()> {
        let (mut send, mut recv) = self.open(&op).await?;
        send.finish()?;
        let reply = tokio::time::timeout(STALL, proto::read_msg(&mut recv))
            .await
            .context("the host did not answer")??;
        match reply {
            Some(UploadReply::Saved { .. }) => Ok(()),
            Some(UploadReply::Failed(why)) => bail!("{why}"),
            _ => bail!("the host did not answer"),
        }
    }

    async fn list_remote(&self, exclude: &[String]) -> Result<Scan> {
        #[cfg(test)]
        self.remote_lists.fetch_add(1, Ordering::Relaxed);
        let op = SyncOp::List {
            exclude: exclude.to_vec(),
        };
        let (mut send, mut recv) = self.open(&op).await?;
        send.finish()?;
        let mut scan = Scan::default();
        loop {
            let msg = tokio::time::timeout(
                Duration::from_secs(120),
                proto::read_msg_with::<SyncListing, SyncListingStamps>(&mut recv),
            )
            .await
            .context("the host did not finish listing the folder")??;
            match msg {
                Some((SyncListing::Entries(entries), ext)) => {
                    let has_stamps = ext.stamps.len() == entries.len();
                    for (idx, e) in entries.into_iter().enumerate() {
                        let meta = Meta {
                            dir: e.dir,
                            bytes: e.bytes,
                            modified: e.modified,
                        };
                        if has_stamps && !e.dir {
                            let stamp = ext.stamps[idx];
                            if stamp != [0u8; 16] {
                                scan.stamps.insert(e.path.clone(), stamp);
                            }
                        }
                        scan.entries.insert(e.path, meta);
                    }
                }
                Some((SyncListing::Done { incomplete }, _)) => {
                    scan.incomplete = incomplete;
                    return Ok(scan);
                }
                Some((SyncListing::Failed(why), _)) => {
                    bail!("the host could not list the folder: {why}")
                }
                None => bail!("the host stopped listing the folder part-way"),
            }
        }
    }

    async fn list_local(&self, exclude: &[String]) -> Result<Scan> {
        #[cfg(test)]
        self.local_lists.fetch_add(1, Ordering::Relaxed);
        let (root, exclude, pull) = (self.local.clone(), exclude.to_vec(), self.pull);
        // A pull creates its folder on the first write.
        tokio::task::spawn_blocking(move || scan(&root, &exclude, pull)).await?
    }

    async fn list_source(&self, exclude: &[String]) -> Result<Scan> {
        if self.pull {
            self.list_remote(exclude).await
        } else {
            self.list_local(exclude).await
        }
    }

    async fn delete(&self, rel: &str, dir: bool) -> Result<()> {
        if self.pull {
            remove(&self.local, rel, dir).await
        } else {
            let path = rel.to_string();
            self.simple(SyncOp::Delete { path, dir }).await
        }
    }

    async fn make_dir(&self, rel: &str) -> Result<()> {
        if self.pull {
            make_dir(&self.local, rel).await
        } else {
            let path = rel.to_string();
            self.simple(SyncOp::MakeDir { path }).await
        }
    }

    /// Copies a file from the source to the destination. Returns its length.
    async fn copy(
        &self,
        rel: &str,
        meta: Meta,
        require_verify: bool,
        folder: Option<&transfer::FolderProgress>,
    ) -> Result<u64> {
        if self.pull {
            self.get(rel, meta, folder).await.map(|()| meta.bytes)
        } else {
            self.put(rel, meta.bytes, require_verify, folder).await
        }
    }

    async fn put(
        &self,
        rel: &str,
        planned_bytes: u64,
        require_verify: bool,
        folder: Option<&transfer::FolderProgress>,
    ) -> Result<u64> {
        let path = rel_path(&self.local, rel)?;
        check_no_links(&self.local, &path)?;
        let mut file = tokio::fs::File::open(&path)
            .await
            .with_context(|| format!("could not open {}", path.display()))?;
        // The file as it is now, which may have changed since the listing.
        let meta = file.metadata().await?;
        ensure!(meta.is_file(), "{} is not a file", path.display());
        let bytes = meta.len();
        if let Some(folder) = folder {
            folder.adjust_total(planned_bytes, bytes);
        }
        let key = transfer::file_key(&path, &meta).unwrap_or_else(random_key);
        let put = SyncPut {
            path: rel.to_string(),
            bytes,
            modified: meta.modified().map(millis).unwrap_or(0),
            key,
        };
        let mut live = Vec::with_capacity(1 + self.extra.len());
        if self.conn.close_reason().is_none() {
            live.push(self.conn.clone());
        }
        for c in &self.extra {
            if c.close_reason().is_none() {
                live.push(c.clone());
            }
        }
        if self.multipath && live.len() >= 2 && bytes >= transfer::MULTIPATH_MIN_BYTES {
            drop(file);
            let transfer_id = transfer::random_transfer_id();
            let (mut send, mut recv) = live[0].open_bi().await?;
            proto::write_msg_with(
                &mut send,
                &SyncOp::Put(put),
                &(
                    transfer::should_compress(rel),
                    Some(UploadMultipath::Primary { transfer_id }),
                ),
            )
            .await?;
            let start = transfer::await_resume(&mut recv, bytes).await?;
            let mut reached = 0;
            transfer::stream_file_multipath(
                &live,
                &path,
                &mut send,
                &mut recv,
                rel,
                bytes,
                start,
                transfer_id,
                require_verify,
                &mut reached,
                folder,
                |conn, tid| async move {
                    let (mut s, r) = conn.open_bi().await?;
                    let lane_put = SyncOp::Put(SyncPut {
                        path: String::new(),
                        bytes: 0,
                        modified: 0,
                        key: [0; 16],
                    });
                    proto::write_msg_with(
                        &mut s,
                        &lane_put,
                        &(false, Some(UploadMultipath::Lane { transfer_id: tid })),
                    )
                    .await?;
                    Ok((s, r))
                },
            )
            .await?;
            return Ok(bytes);
        }
        let target_conn = if live.len() >= 2 {
            &live[self.next_conn.fetch_add(1, Ordering::Relaxed) % live.len()]
        } else {
            &self.conn
        };
        let (mut send, mut recv) = self.open_on(target_conn, &SyncOp::Put(put)).await?;
        let start = transfer::await_resume(&mut recv, bytes).await?;
        let mut reached = 0;
        transfer::stream_file(
            &mut file,
            &mut send,
            &mut recv,
            rel,
            bytes,
            start,
            require_verify,
            &mut reached,
            folder,
        )
        .await?;
        Ok(bytes)
    }

    /// Asks the host for the SHA-256 of `rel` on disk. Returns `Ok(None)` when
    /// the host is too old to understand `SyncOp::Hash`.
    async fn hash_remote(&self, rel: &str) -> Result<Option<[u8; 32]>> {
        self.hash_remote_sized(rel, 0).await
    }

    /// Asks the host for the SHA-256 of `rel` on disk, scaling the timeout for
    /// multi-gigabyte files on slower or encrypted storage.
    async fn hash_remote_sized(&self, rel: &str, bytes: u64) -> Result<Option<[u8; 32]>> {
        #[cfg(test)]
        self.remote_hashes.fetch_add(1, Ordering::Relaxed);
        let (mut send, mut recv) = self
            .open(&SyncOp::Hash {
                path: rel.to_string(),
            })
            .await?;
        send.finish()?;
        let timeout_secs = (180 + bytes / (5 * 1024 * 1024)).min(3600);
        let reply = tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            proto::read_msg_with::<UploadReply, FileDigest>(&mut recv),
        )
        .await
        .context("the host did not finish verifying the file")?;
        match reply {
            Ok(Some((UploadReply::Saved { .. }, FileDigest { sha256 }))) => Ok(sha256),
            Ok(Some((UploadReply::Failed(why), _))) => bail!("{why}"),
            Ok(None) if self.conn.close_reason().is_none() => Ok(None),
            Err(_) if self.conn.close_reason().is_none() => Ok(None),
            Ok(None) => bail!("the connection closed while verifying {rel}"),
            Err(e) => Err(e.context(format!("could not verify {rel}"))),
            Ok(Some(_)) => Ok(None),
        }
    }

    async fn hash_local(&self, rel: &str) -> Result<[u8; 32]> {
        #[cfg(test)]
        self.local_hashes.fetch_add(1, Ordering::Relaxed);
        let path = rel_path(&self.local, rel)?;
        check_no_links(&self.local, &path)?;
        tokio::task::spawn_blocking(move || transfer::hash_file(&path)).await?
    }

    /// Hashes `rel` locally and reports whether its on-disk fingerprint matched
    /// `expected` both before and after hashing so torn reads are never cached.
    async fn hash_local_checked(
        &self,
        rel: &str,
        expected: FileFingerprint,
    ) -> Result<([u8; 32], bool)> {
        #[cfg(test)]
        self.local_hashes.fetch_add(1, Ordering::Relaxed);
        let path = rel_path(&self.local, rel)?;
        check_no_links(&self.local, &path)?;
        tokio::task::spawn_blocking(move || {
            let before = std::fs::symlink_metadata(&path)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| fingerprint_from_meta(&m));
            let digest = transfer::hash_file(&path)?;
            let after = std::fs::symlink_metadata(&path)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| fingerprint_from_meta(&m));
            let stable = before == Some(expected) && after == Some(expected);
            Ok((digest, stable))
        })
        .await?
    }

    async fn get(
        &self,
        rel: &str,
        meta: Meta,
        folder: Option<&transfer::FolderProgress>,
    ) -> Result<()> {
        let dest = rel_path(&self.local, rel)?;
        if tokio::fs::symlink_metadata(&dest)
            .await
            .is_ok_and(|m| m.is_dir())
        {
            bail!("{} is a folder", dest.display());
        }
        let parent = make_parents(&self.local, &dest).await?;
        // This version of the file on the host.
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(&meta.modified.to_le_bytes());
        let id = transfer::part_id(&self.host, &key, rel, meta.bytes);
        let part = Part::open(&parent, Some(id), meta.bytes).await?;
        let part = self.receive_file(rel, meta, part, folder).await?;
        let _ = part.finish_replacing(&dest, time(meta.modified)).await?;
        Ok(())
    }

    async fn stat(&self, rel: &str) -> Result<SyncEntry> {
        let (mut send, mut recv) = self
            .open(&SyncOp::Stat {
                path: rel.to_string(),
            })
            .await?;
        send.finish()?;
        let reply: Option<SyncListing> = tokio::time::timeout(
            Duration::from_secs(30),
            proto::read_msg(&mut recv),
        )
        .await
        .context("the host did not answer")?
        .context(
            "the host does not support getting individual files; update Computer Link on the host",
        )?;
        match reply {
            Some(SyncListing::Entries(mut entries)) if entries.len() == 1 => Ok(entries.remove(0)),
            Some(SyncListing::Failed(why)) => bail!("{why}"),
            _ => bail!(
                "the host does not support getting individual files; update Computer Link on the host"
            ),
        }
    }

    /// Returns `true` when `local_rel` already exists as a regular file with
    /// the expected byte length and the same SHA-256 digest as `remote_rel`.
    async fn local_matches_remote(&self, local_rel: &str, remote_rel: &str, bytes: u64) -> bool {
        let dest = self.local.join(local_rel);
        let Ok(existing) = tokio::fs::metadata(&dest).await else {
            return false;
        };
        if !existing.is_file() || existing.len() != bytes {
            return false;
        }
        let (local_hash, remote_hash) =
            tokio::join!(self.hash_local(local_rel), self.hash_remote(remote_rel));
        matches!((local_hash, remote_hash), (Ok(l), Ok(Some(r))) if l == r)
    }

    /// Downloads one file into `self.local` under a unique non-overwriting name,
    /// resuming a partial copy when present. Skips downloading if an identical
    /// file (matching size and SHA-256) already exists at the destination.
    async fn get_unique(&self, rel: &str, meta: Meta) -> Result<String> {
        let safe = transfer::safe_name(rel)?;
        if self.local_matches_remote(&safe, rel, meta.bytes).await {
            log::info!("skipped {safe} (already identical)");
            return Ok(safe);
        }
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(&meta.modified.to_le_bytes());
        let id = transfer::part_id(&self.host, &key, rel, meta.bytes);
        let part = Part::open(&self.local, Some(id), meta.bytes).await?;
        let part = self.receive_file(rel, meta, part, None).await?;
        let (saved, _) = part.finish(&self.local, &safe).await?;
        Ok(saved)
    }

    /// Downloads one file into `self.local`, atomically replacing any existing
    /// file with the same name and verifying its SHA-256 against the host.
    /// Skips downloading if the existing local file is already identical.
    async fn get_replace(&self, rel: &str, meta: Meta) -> Result<String> {
        let safe = transfer::safe_name(rel)?;
        if self.local_matches_remote(&safe, rel, meta.bytes).await {
            log::info!("skipped {safe} (already identical)");
            return Ok(safe);
        }
        let dest = self.local.join(&safe);
        if tokio::fs::symlink_metadata(&dest)
            .await
            .is_ok_and(|m| m.is_dir())
        {
            bail!("{} is a folder", dest.display());
        }
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(&meta.modified.to_le_bytes());
        let id = transfer::part_id(&self.host, &key, rel, meta.bytes);
        let part = Part::open(&self.local, Some(id), meta.bytes).await?;
        let part = self.receive_file(rel, meta, part, None).await?;
        let local_sha256 = part.finish_replacing(&dest, time(meta.modified)).await?;
        if let Ok(Some(remote_sha256)) = self.hash_remote(rel).await {
            ensure!(
                remote_sha256 == local_sha256,
                "the received copy of {safe} did not match the source"
            );
        }
        Ok(safe)
    }

    async fn receive_file(
        &self,
        rel: &str,
        meta: Meta,
        mut part: Part,
        folder: Option<&transfer::FolderProgress>,
    ) -> Result<Part> {
        let op = SyncOp::Get {
            path: rel.to_string(),
            bytes: meta.bytes,
            modified: meta.modified,
            offset: part.written,
        };
        let received = async {
            let target_conn = self.next_live_conn();
            let (mut send, mut recv) = self.open_on(&target_conn, &op).await?;
            send.finish()?;
            let start = transfer::await_resume(&mut recv, meta.bytes).await?;
            ensure!(
                start.offset == part.written,
                "the host sent the wrong file offset"
            );
            if part.written > 0 {
                if let Some(folder) = folder {
                    folder.add_resumed(part.written);
                    log::debug!(
                        "resuming folder file {rel} at {} of {}",
                        size(part.written),
                        size(meta.bytes)
                    );
                } else {
                    log::info!(
                        "receiving {rel}: resuming at {} of {}",
                        size(part.written),
                        size(meta.bytes)
                    );
                }
            }
            part.receive(
                &mut recv,
                meta.bytes,
                start.compressed,
                Some(rel),
                None,
                folder,
            )
            .await
        }
        .await;
        if let Err(e) = received {
            part.interrupted().await;
            return Err(e);
        }
        Ok(part)
    }
}

fn random_key() -> [u8; 16] {
    use ring::rand::SecureRandom;
    let mut key = [0u8; 16];
    // A fresh key only means the copy can't resume; zeros would be shared.
    if ring::rand::SystemRandom::new().fill(&mut key).is_err() {
        key = millis(SystemTime::now())
            .to_le_bytes()
            .repeat(2)
            .try_into()
            .unwrap();
    }
    key
}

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
        self.events.push(line);
    }

    fn progress(&self) -> usize {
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
async fn pass(peer: &Peer, job: &Job, done: &mut Done) -> Result<Vec<String>> {
    let (remote, local) = tokio::join!(
        peer.list_remote(&job.exclude),
        peer.list_local(&job.exclude)
    );
    let (remote, local) = (remote?, local?);
    let (src, dst) = if peer.pull {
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

    let lost = || peer.conn.close_reason().is_some();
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
    if !peer.pull && job.verify {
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
        let folder_name = folder_label(&peer.local);
        let verb = if peer.pull { "receiving" } else { "sending" };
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
            running.spawn(async move {
                let result = peer
                    .copy(&path, meta, require_verify, folder_progress.as_ref())
                    .await;
                (path, result)
            });
        }
        let Some(joined) = running.join_next().await else {
            break;
        };
        let (path, result) = joined?;
        if let Some(fp) = &folder_progress {
            fp.finish_file(&path, result.is_ok());
        }
        match result {
            Ok(bytes) => {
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
                failed.push(line);
            }
        }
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
async fn verify_push(peer: &Peer, job: &Job, done: &mut Done) -> Result<Vec<String>> {
    log::info!("verifying {} against destination…", peer.local.display());
    let (remote, local) = tokio::join!(
        peer.list_remote(&job.exclude),
        peer.list_local(&job.exclude)
    );
    let (remote, local) = (remote?, local?);
    let lost = || peer.conn.close_reason().is_some();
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
            folder_label(&peer.local),
            "sending",
            total_bytes,
            to_repair.len(),
        ))
    } else {
        None
    };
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
            let planned = local.entries.get(&path).map_or(0, |m| m.bytes);
            let repair_progress = repair_progress.clone();
            repair_running.spawn(async move {
                let res = async {
                    let bytes = peer
                        .put(&path, planned, strict, repair_progress.as_ref())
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
                (path, res)
            });
        }
        let Some(joined) = repair_running.join_next().await else {
            break;
        };
        let (path, res) = joined?;
        if let Some(fp) = &repair_progress {
            fp.finish_file(&path, res.is_ok());
        }
        match res {
            Ok(bytes) => {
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
fn summary(done: &Done, failed: usize, dry_run: bool) -> String {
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

/// A `cl sync` request.
#[derive(Debug, Clone)]
pub struct Options {
    pub device: String,
    pub port: u16,
    pub route: Route,
    /// The folder on this computer.
    pub local: PathBuf,
    /// The folder on the host is `subfolder` in `folder` (see `Request::Sync`).
    pub folder: Option<String>,
    pub subfolder: Option<String>,
    /// Copy from the host to this computer.
    pub pull: bool,
    pub job: Job,
}

impl Options {
    /// Checks a sync between `local` and `remote` on `device`. Without
    /// `remote`, a push goes to a folder named like `local` in the host's
    /// received-files folder.
    pub fn new(
        device: String,
        port: u16,
        route: Route,
        local: &Path,
        remote: Option<&str>,
        pull: bool,
        job: Job,
    ) -> Result<Self> {
        let local = std::path::absolute(local)
            .with_context(|| format!("cannot find {}", local.display()))?;
        let local = if pull {
            if local.exists() {
                ensure!(local.is_dir(), "{} is not a folder", local.display());
            } else {
                let parent = local.parent().context("name a folder to pull into")?;
                ensure!(
                    parent.is_dir(),
                    "there is no folder {} to create {} in",
                    parent.display(),
                    local.display()
                );
            }
            local
        } else {
            ensure!(local.is_dir(), "{} is not a folder", local.display());
            local
                .canonicalize()
                .with_context(|| format!("cannot open {}", local.display()))?
        };
        let (folder, subfolder) = match remote.map(str::trim).filter(|r| !r.is_empty()) {
            Some(remote) => split_remote(remote),
            None if pull => bail!("name the folder on {device} to pull from"),
            None => {
                let name = local
                    .file_name()
                    .and_then(|n| n.to_str())
                    .with_context(|| format!("name the folder on {device} to sync into"))?;
                (None, Some(name.to_string()))
            }
        };
        if let Some(sub) = &subfolder {
            ensure!(valid_name(sub), "`{sub}` is not a usable folder name");
        }
        Ok(Self {
            device,
            port,
            route,
            local,
            folder,
            subfolder,
            pull,
            job,
        })
    }

    /// Builds sync options for two existing folders open in the two-pane
    /// browser without validating the remote folder's own name against the
    /// client OS's filename rules.
    fn for_existing_pair(
        device: String,
        port: u16,
        route: Route,
        local: &Path,
        remote: &str,
        pull: bool,
        job: Job,
    ) -> Result<Self> {
        let local = std::path::absolute(local)
            .with_context(|| format!("cannot find {}", local.display()))?;
        ensure!(local.is_dir(), "{} is not a folder", local.display());
        let local = local
            .canonicalize()
            .with_context(|| format!("cannot open {}", local.display()))?;
        let remote = remote.trim();
        ensure!(!remote.is_empty(), "name the folder on {device} to sync");
        Ok(Self {
            device,
            port,
            route,
            local,
            folder: Some(remote.to_string()),
            subfolder: None,
            pull,
            job,
        })
    }
}

/// Splits a folder on the host into the folder it is in, which must exist,
/// and its own name, which is created when missing. `~`, a drive and the
/// root have no name and must exist themselves.
fn split_remote(remote: &str) -> (Option<String>, Option<String>) {
    let bare = remote.trim_end_matches(['/', '\\']);
    let whole = || (Some(remote.to_string()), None);
    if bare.is_empty() {
        return whole();
    }
    let (parent, name) = match bare.rfind(['/', '\\']) {
        Some(i) => (&bare[..=i], &bare[i + 1..]),
        None => ("~", bare),
    };
    if matches!(name, "~" | "." | "..") || name.ends_with(':') {
        return whole();
    }
    (Some(parent.to_string()), Some(name.to_string()))
}

/// A sync connection, reopened when it drops.
struct Remote {
    endpoint: quinn::Endpoint,
    extra_endpoints: Vec<quinn::Endpoint>,
    peer: Peer,
    host: String,
    /// The folder on the host.
    folder: String,
    via: &'static str,
}

impl Remote {
    async fn connect(opts: &Options) -> Result<Self> {
        Self::connect_with_multi(opts, true).await
    }

    async fn connect_with_multi(opts: &Options, allow_multi: bool) -> Result<Self> {
        let want_multi = allow_multi
            && transfer::speed_limit_bytes_per_sec().is_none()
            && opts.route != Route::Tailscale;
        let mut opened = if want_multi {
            transfer::open_routes_multi(&opts.device, opts.port, opts.route).await?
        } else {
            vec![transfer::open_route(&opts.device, opts.port, opts.route).await?]
        };
        let first = opened.remove(0);
        let (folder, subfolder) = (opts.folder.clone(), opts.subfolder.clone());
        let request = match first.ticket {
            Some(ticket) => Request::LanSync {
                ticket,
                folder: folder.clone(),
                subfolder: subfolder.clone(),
            },
            None => Request::Sync {
                folder: folder.clone(),
                subfolder: subfolder.clone(),
            },
        };
        let (host, resolved_folder, _, mp) = transfer::start_files(&first.conn, request)
            .await
            .context("could not start syncing")?;

        let mut extra_conns = Vec::new();
        let mut extra_endpoints = Vec::new();
        for other in opened {
            let req = match other.ticket {
                Some(ticket) => Request::LanSync {
                    ticket,
                    folder: folder.clone(),
                    subfolder: subfolder.clone(),
                },
                None => continue,
            };
            match transfer::start_files(&other.conn, req).await {
                Ok(_) => {
                    extra_conns.push(other.conn);
                    extra_endpoints.push(other.endpoint);
                }
                Err(e) => {
                    log::info!("could not start secondary LAN sync path: {e:#}");
                    other.conn.close(0u32.into(), b"secondary path unused");
                }
            }
        }
        let via = if extra_conns.is_empty() && first.via == "LAN + Wi-Fi" {
            "LAN"
        } else {
            first.via
        };
        let peer = Peer {
            conn: first.conn,
            extra: extra_conns,
            multipath: mp.striped,
            next_conn: Arc::new(AtomicUsize::new(0)),
            local: Arc::new(opts.local.clone()),
            host: host.as_str().into(),
            pull: opts.pull,
            #[cfg(test)]
            local_hashes: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            remote_hashes: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            local_lists: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            remote_lists: Arc::new(AtomicUsize::new(0)),
        };
        Ok(Self {
            endpoint: first.endpoint,
            extra_endpoints,
            peer,
            host,
            folder: resolved_folder,
            via,
        })
    }

    async fn reconnect(&mut self, opts: &Options) -> Result<()> {
        self.reconnect_with_multi(opts, true).await
    }

    async fn reconnect_with_multi(&mut self, opts: &Options, allow_multi: bool) -> Result<()> {
        let deadline = Instant::now() + RECONNECT_FOR;
        let mut wait = Duration::from_secs(1);
        loop {
            tokio::time::sleep(wait).await;
            match Self::connect_with_multi(opts, allow_multi).await {
                Ok(remote) => {
                    *self = remote;
                    return Ok(());
                }
                Err(e) if Instant::now() + wait < deadline => {
                    log::info!("still reconnecting to {}: {e:#}", opts.device);
                    wait = (wait * 2).min(Duration::from_secs(10));
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn lost(&self) -> bool {
        self.peer.conn.close_reason().is_some()
    }

    /// "<source> to <destination>".
    fn direction(&self) -> (String, String) {
        let local = self.peer.local.display().to_string();
        let remote = format!("{}:{}", self.host, self.folder);
        if self.peer.pull {
            (remote, local)
        } else {
            (local, remote)
        }
    }

    async fn close(self) {
        self.peer.conn.close(0u32.into(), b"sync done");
        for conn in &self.peer.extra {
            conn.close(0u32.into(), b"sync done");
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), self.endpoint.wait_idle()).await;
        for endpoint in self.extra_endpoints {
            let _ = tokio::time::timeout(Duration::from_secs(2), endpoint.wait_idle()).await;
        }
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
        remote
            .reconnect(opts)
            .await
            .with_context(|| format!("the connection dropped ({e:#}) and did not come back"))?;
    }
}

/// Syncs once and logs the outcome. Returns how many changes failed.
async fn sync_logged(remote: &mut Remote, opts: &Options) -> Result<usize> {
    let (done, failed) = sync_once(remote, opts).await?;
    log::info!("{}", summary(&done, failed.len(), opts.job.dry_run));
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

/// The folder on the host that `folder` copies into: a folder of the same
/// name inside `into`, or `None` for one inside its received-files folder.
pub fn remote_subfolder(folder: &Path, into: Option<&str>) -> Option<String> {
    let name = folder.file_name()?.to_string_lossy();
    let into = into?.trim_end_matches(['/', '\\']);
    // The host's own separator, so the path reads naturally there too.
    let sep = if into.contains('\\') { '\\' } else { '/' };
    Some(format!("{into}{sep}{name}"))
}

/// What a read-only destination check found for one queued file or folder.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendItemStatus {
    /// Confirmed identical at the destination; `cl send` will skip this file.
    FileSkipped,
    /// Confirmed absent or different at the destination; `cl send` will transfer it.
    FileWillSend,
    /// Folder comparison against the destination subfolder.
    Folder {
        total_files: usize,
        skipped_files: usize,
        to_send_files: usize,
        to_send_bytes: u64,
        mkdir_count: usize,
    },
    /// Destination could not be checked (or the host does not support hashing).
    /// Never treated as skipped.
    Unchecked,
}

#[allow(dead_code)]
async fn preview_file_on_peer(
    peer: &Peer,
    path: &Path,
    remote_files: Option<&[RemoteFile]>,
    remote_files_complete: bool,
) -> SendItemStatus {
    let Ok(meta) = tokio::fs::metadata(path).await else {
        return SendItemStatus::Unchecked;
    };
    if !meta.is_file() {
        return SendItemStatus::Unchecked;
    }
    let Some(name) = path
        .file_name()
        .and_then(|n| transfer::safe_name(&n.to_string_lossy()).ok())
    else {
        return SendItemStatus::Unchecked;
    };
    let local_bytes = meta.len();
    if let Some(files) = remote_files {
        match files.iter().find(|f| f.name == name) {
            Some(rf) if rf.bytes != local_bytes => return SendItemStatus::FileWillSend,
            None if remote_files_complete && !name.starts_with('.') => {
                return SendItemStatus::FileWillSend;
            }
            _ => {}
        }
    }
    let local_path = path.to_path_buf();
    let local_fut = tokio::task::spawn_blocking(move || transfer::hash_file(&local_path));
    let (local_res, remote_res) = tokio::join!(local_fut, peer.hash_remote(&name));
    match (local_res, remote_res) {
        (Ok(Ok(local_hash)), Ok(Some(remote_hash))) if local_hash == remote_hash => {
            SendItemStatus::FileSkipped
        }
        (Ok(Ok(_)), Ok(Some(_))) => SendItemStatus::FileWillSend,
        (_, Ok(None)) => SendItemStatus::Unchecked,
        (_, Err(_)) if peer.conn.close_reason().is_some() => SendItemStatus::Unchecked,
        (Ok(Ok(_)), Err(_)) => SendItemStatus::FileWillSend,
        _ => SendItemStatus::Unchecked,
    }
}

#[allow(dead_code)]
async fn preview_folder_on_peer(peer: &Peer) -> Result<SendItemStatus> {
    let (remote, local) = tokio::join!(peer.list_remote(&[]), peer.list_local(&[]));
    let (remote, local) = (remote?, local?);
    let plan = plan(&local.entries, &remote.entries, false);
    let total_files = local.entries.values().filter(|m| !m.dir).count();
    let mut skipped_files = local
        .entries
        .iter()
        .filter(|(p, s)| {
            !s.dir
                && remote.entries.get(*p).is_some_and(|d| {
                    !d.dir && d.bytes == s.bytes && same_time(d.modified, s.modified)
                })
        })
        .count();

    let mut same_size = Vec::new();
    let mut to_copy = Vec::with_capacity(plan.copy.len());
    for (path, meta) in plan.copy {
        if remote
            .entries
            .get(&path)
            .is_some_and(|d| !d.dir && d.bytes == meta.bytes)
        {
            same_size.push((path, meta));
        } else {
            to_copy.push((path, meta));
        }
    }
    if !same_size.is_empty() {
        let mut hash_queue = same_size.into_iter();
        let mut hash_running = tokio::task::JoinSet::new();
        let mut unsupported = false;
        loop {
            while hash_running.len() < PARALLEL && !unsupported {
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
                    skipped_files += 1;
                }
                (_, Ok(None)) => {
                    unsupported = true;
                    to_copy.push((path, meta));
                }
                _ => to_copy.push((path, meta)),
            }
        }
        if unsupported {
            to_copy.extend(hash_queue);
        }
    }
    let to_send_files = to_copy.len();
    let to_send_bytes = to_copy.iter().map(|(_, m)| m.bytes).sum();
    Ok(SendItemStatus::Folder {
        total_files,
        skipped_files,
        to_send_files,
        to_send_bytes,
        mkdir_count: plan.mkdir.len(),
    })
}

/// Checks queued files and folders against `device`'s destination folder
/// without modifying anything on the host, reporting each item as it finishes.
#[allow(dead_code)]
pub async fn preview_send(
    device: &str,
    port: u16,
    route: Route,
    folder: Option<&str>,
    paths: &[PathBuf],
    mut on_item: impl FnMut(PathBuf, SendItemStatus),
) {
    let mut regular = Vec::new();
    let mut dirs = Vec::new();
    for path in paths {
        if path.is_dir() {
            dirs.push(path.clone());
        } else if path.is_file() {
            regular.push(path.clone());
        } else {
            on_item(path.clone(), SendItemStatus::Unchecked);
        }
    }

    if !regular.is_empty() {
        let connected = async {
            let opened = transfer::open_route(device, port, route).await?;
            let folder_arg = folder.map(str::to_owned);
            let request = match opened.ticket {
                Some(ticket) => Request::LanSync {
                    ticket,
                    folder: folder_arg,
                    subfolder: None,
                },
                None => Request::Sync {
                    folder: folder_arg,
                    subfolder: None,
                },
            };
            let (host, resolved_folder, _, _) =
                transfer::start_files(&opened.conn, request).await?;
            let peer = Peer::single(
                opened.conn,
                Arc::new(PathBuf::new()),
                host.as_str().into(),
                false,
            );
            Ok::<_, anyhow::Error>((opened.endpoint, peer, resolved_folder))
        }
        .await;

        match connected {
            Ok((endpoint, peer, resolved_folder)) => {
                // Fast size/absence check for non-hidden files when Tailscale is allowed.
                let (remote_files, complete) = if route != Route::Lan {
                    match transfer::remote_dir(device, port, Some(resolved_folder)).await {
                        Ok((list, files)) => {
                            let approx: usize = list
                                .folders
                                .iter()
                                .map(|n| n.len() + 2)
                                .chain(files.files.iter().map(|f| f.name.len() + 12))
                                .sum();
                            (Some(files.files), approx < 60_000)
                        }
                        Err(_) => (None, false),
                    }
                } else {
                    (None, false)
                };
                for path in regular {
                    let status =
                        preview_file_on_peer(&peer, &path, remote_files.as_deref(), complete).await;
                    on_item(path, status);
                }
                peer.conn.close(0u32.into(), b"preview done");
                endpoint.wait_idle().await;
            }
            Err(_) => {
                for path in regular {
                    on_item(path, SendItemStatus::Unchecked);
                }
            }
        }
    }

    for dir in dirs {
        let remote_sub = remote_subfolder(&dir, folder);
        let job = Job {
            verify: true,
            ..Default::default()
        };
        let status = match Options::new(
            device.to_owned(),
            port,
            route,
            &dir,
            remote_sub.as_deref(),
            false,
            job,
        ) {
            Ok(opts) => match Remote::connect_with_multi(&opts, false).await {
                Ok(remote) => {
                    let result = preview_folder_on_peer(&remote.peer).await;
                    remote.close().await;
                    result.unwrap_or(SendItemStatus::Unchecked)
                }
                Err(_) => SendItemStatus::Unchecked,
            },
            Err(_) => SendItemStatus::Unchecked,
        };
        on_item(dir, status);
    }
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
        transfer::log_transfer_ui("transfer source", &remote_path);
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
                log::info!("received {remote_path} ({})", report.summary);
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
                        return Err(e);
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
                    let report = once(&folder_opts).await?;
                    if !report.failed.is_empty() {
                        bail!("could not get folder {name}: {}", report.failed.join("; "));
                    }
                    last_via = report.via;
                    log::info!("received {safe}/ ({})", report.summary);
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
                    log::info!("received {saved} ({})", size(entry.bytes));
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
        transfer::log_transfer_ui("transfer source", &abs.to_string_lossy());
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
            log::info!(
                "sent {name} to {}:{} (already identical)",
                conn.host,
                conn.folder
            );
            continue;
        }

        log::info!("sending {name} ({})", size(bytes));
        let mut failures = 0u32;
        let result = loop {
            match conn.peer.put(&name, bytes, require_verify, None).await {
                Ok(sent) => break Ok(sent),
                Err(e) if conn.lost() => {
                    failures += 1;
                    if failures > RETRIES {
                        break Err(e.context(format!(
                            "the connection dropped {RETRIES} times while sending {name}"
                        )));
                    }
                    log::warn!("sending {name}: the connection dropped ({e:#}), reconnecting…");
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
                log::info!(
                    "sent {name} to {}:{} ({})",
                    conn.host,
                    conn.folder,
                    size(sent)
                );
            }
            Err(e) => {
                log::warn!("could not send {name} to {}: {e:#}", conn.host);
                failed += 1;
            }
        }
    }

    if let Some((_, conn, _)) = remote {
        conn.close().await;
    }
    Ok(failed)
}

/// Progress snapshot emitted while verifying two folders recursively.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderVerifyProgress {
    /// Files whose SHA-256 digests have been compared so far.
    pub checked: usize,
    /// Total same-size files queued for SHA-256 comparison (`0` while listing).
    pub total: usize,
}

/// Result of recursively comparing a local folder and a remote folder,
/// verifying every same-sized file on both sides by SHA-256.
#[allow(dead_code)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderVerifyReport {
    /// Files present on both sides with matching SHA-256 digests.
    pub verified_files: usize,
    /// Subfolders present on both sides.
    pub matched_dirs: usize,
    /// Files present on both sides with the same size but different SHA-256.
    pub content_mismatch: Vec<String>,
    /// Files present on both sides with different byte sizes.
    pub size_mismatch: Vec<String>,
    /// Relative paths present only in the local folder.
    pub only_local: Vec<String>,
    /// Relative paths present only in the remote folder.
    pub only_remote: Vec<String>,
    /// Relative paths that are a file on one side and a folder on the other.
    pub type_mismatch: Vec<String>,
    /// Files that could not be hashed or read during verification.
    pub errors: Vec<String>,
    /// `false` if the remote host is too old to support `SyncOp::Hash`.
    pub hash_supported: bool,
}

#[allow(dead_code)]
impl FolderVerifyReport {
    /// Total unique entries across both folder trees.
    pub fn total_entries(&self) -> usize {
        self.verified_files
            + self.matched_dirs
            + self.content_mismatch.len()
            + self.size_mismatch.len()
            + self.only_local.len()
            + self.only_remote.len()
            + self.type_mismatch.len()
            + self.errors.len()
    }

    /// Number of entries that did not verify as identical.
    pub fn issue_count(&self) -> usize {
        self.content_mismatch.len()
            + self.size_mismatch.len()
            + self.only_local.len()
            + self.only_remote.len()
            + self.type_mismatch.len()
            + self.errors.len()
    }

    /// True only when the remote host supports SHA-256 hashing and zero
    /// differences or errors were found across both folder trees.
    pub fn is_perfect_match(&self) -> bool {
        self.hash_supported && self.issue_count() == 0
    }

    /// Percentage of entries verified identical (`0..=100`). Never reports 100
    /// when any difference, error, or unsupported-hash condition exists.
    pub fn percent(&self) -> u8 {
        if !self.hash_supported {
            return 0;
        }
        let total = self.total_entries();
        if total == 0 {
            return 100;
        }
        let matched = self.verified_files + self.matched_dirs;
        if self.issue_count() == 0 {
            100
        } else {
            ((matched * 100) / total).min(99) as u8
        }
    }
}

/// Recursively compares `local_dir` against `remote_dir` on `device`, computing
/// SHA-256 digests on both sides for every same-sized file to verify identical
/// content/quality.
#[allow(dead_code)]
pub async fn verify_folders(
    device: &str,
    port: u16,
    route: Route,
    local_dir: &Path,
    remote_dir: &str,
    mut on_progress: impl FnMut(FolderVerifyProgress),
) -> Result<FolderVerifyReport> {
    let opts = Options::new(
        device.to_string(),
        port,
        route,
        local_dir,
        Some(remote_dir),
        false,
        Job {
            verify: true,
            ..Default::default()
        },
    )?;
    let remote = Remote::connect_with_multi(&opts, false).await?;
    let report = verify_peer_folders(&remote.peer, &mut on_progress).await;
    remote.close().await;
    report
}

#[allow(dead_code)]
async fn verify_peer_folders(
    peer: &Peer,
    on_progress: &mut impl FnMut(FolderVerifyProgress),
) -> Result<FolderVerifyReport> {
    on_progress(FolderVerifyProgress {
        checked: 0,
        total: 0,
    });
    let (remote, local) = tokio::join!(peer.list_remote(&[]), peer.list_local(&[]));
    let (remote, local) = (remote?, local?);
    let lost = || peer.conn.close_reason().is_some();

    let mut report = FolderVerifyReport {
        hash_supported: true,
        ..Default::default()
    };
    let mut to_hash = Vec::new();

    for (path, s) in &local.entries {
        match (s.dir, remote.entries.get(path)) {
            (true, Some(d)) if d.dir => report.matched_dirs += 1,
            (true, None) => report.only_local.push(format!("{path}/")),
            (true, Some(_)) => report.type_mismatch.push(path.clone()),
            (false, Some(d)) if d.dir => report.type_mismatch.push(path.clone()),
            (false, None) => report.only_local.push(path.clone()),
            (false, Some(d)) if d.bytes != s.bytes => report.size_mismatch.push(path.clone()),
            (false, Some(_)) => to_hash.push(path.clone()),
        }
    }
    for (path, d) in &remote.entries {
        if !local.entries.contains_key(path) {
            if d.dir {
                report.only_remote.push(format!("{path}/"));
            } else {
                report.only_remote.push(path.clone());
            }
        }
    }

    let total_hash = to_hash.len();
    let mut checked = 0usize;
    on_progress(FolderVerifyProgress {
        checked,
        total: total_hash,
    });

    let mut queue = to_hash.into_iter();
    let mut running = tokio::task::JoinSet::new();
    let mut dropped = None;
    loop {
        while running.len() < PARALLEL && dropped.is_none() && report.hash_supported {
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
        checked += 1;
        match (local_res, remote_res) {
            (Ok(local_hash), Ok(Some(remote_hash))) => {
                if local_hash == remote_hash {
                    report.verified_files += 1;
                } else {
                    report.content_mismatch.push(path);
                }
            }
            (_, Ok(None)) => {
                report.hash_supported = false;
            }
            (_, Err(e)) if lost() => {
                dropped.get_or_insert(e);
            }
            (Err(e), _) | (_, Err(e)) => {
                report.errors.push(format!("{path}: {e:#}"));
            }
        }
        on_progress(FolderVerifyProgress {
            checked,
            total: total_hash,
        });
    }
    if let Some(e) = dropped {
        return Err(e);
    }

    Ok(report)
}

/// A numbered duplicate file (`name (1).ext`, `name (2).ext`, …) found beside
/// its base file (`name.ext`) in the same folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateFile {
    /// Relative path of the numbered duplicate (e.g. `Photos/clip (1).mp4`).
    pub path: String,
    /// Relative path of the base file it duplicates (e.g. `Photos/clip.mp4`).
    pub original: String,
    /// `Some(true)` when SHA-256 matches `original` (confirmed double send),
    /// `Some(false)` when size or SHA-256 differs, `None` when the remote host
    /// does not support `SyncOp::Hash`.
    pub identical_content: Option<bool>,
}

/// Result of scanning both folders recursively for extra files and numbered
/// double-send duplicates (`name (1).ext`, `name (2).ext`, …).
#[allow(dead_code)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtrasReport {
    /// Numbered duplicate files found on this computer.
    pub double_sends_local: Vec<DuplicateFile>,
    /// Numbered duplicate files found on the remote computer.
    pub double_sends_remote: Vec<DuplicateFile>,
    /// Extra files or folders present only on this computer (excluding local
    /// double sends already listed above).
    pub only_local: Vec<String>,
    /// Extra files or folders present only on the remote computer (excluding
    /// remote double sends already listed above).
    pub only_remote: Vec<String>,
}

#[allow(dead_code)]
impl ExtrasReport {
    pub fn double_send_count(&self) -> usize {
        self.double_sends_local.len() + self.double_sends_remote.len()
    }

    pub fn extra_count(&self) -> usize {
        self.only_local.len() + self.only_remote.len()
    }

    pub fn is_clean(&self) -> bool {
        self.double_send_count() == 0 && self.extra_count() == 0
    }
}

/// If `rel` matches Computer Link's numbered duplicate pattern (`name (1).ext`,
/// `name (2).ext`, …), returns the corresponding base relative path (`name.ext`).
fn numbered_duplicate_original(rel: &str) -> Option<String> {
    let (dir, name) = match rel.rsplit_once('/') {
        Some((d, n)) => (Some(d), n),
        None => (None, rel),
    };
    let (stem, ext) = match name.rfind('.').filter(|&dot| dot > 0) {
        Some(dot) => (&name[..dot], &name[dot..]),
        None => (name, ""),
    };
    let without_close = stem.strip_suffix(')')?;
    let (base_stem, digits) = without_close.rsplit_once(" (")?;
    if base_stem.is_empty()
        || digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || digits.parse::<u32>().ok().is_none_or(|n| n == 0)
    {
        return None;
    }
    let base_name = format!("{base_stem}{ext}");
    Some(match dir {
        Some(d) => format!("{d}/{base_name}"),
        None => base_name,
    })
}

/// Scans `local_dir` and `remote_dir` on `device` recursively for extra items
/// (present on only one side) and numbered double-send duplicates (`name (1).ext`).
#[allow(dead_code)]
pub async fn check_extras(
    device: &str,
    port: u16,
    route: Route,
    local_dir: &Path,
    remote_dir: &str,
) -> Result<ExtrasReport> {
    let opts = Options::new(
        device.to_string(),
        port,
        route,
        local_dir,
        Some(remote_dir),
        false,
        Job::default(),
    )?;
    let remote = Remote::connect(&opts).await?;
    let report = check_peer_extras(&remote.peer).await;
    remote.close().await;
    report
}

#[allow(dead_code)]
async fn check_peer_extras(peer: &Peer) -> Result<ExtrasReport> {
    let (remote, local) = tokio::join!(peer.list_remote(&[]), peer.list_local(&[]));
    let (remote, local) = (remote?, local?);
    let mut report = ExtrasReport::default();

    let mut local_dup_paths = std::collections::BTreeSet::new();
    for (path, meta) in &local.entries {
        if meta.dir {
            continue;
        }
        let Some(original) = numbered_duplicate_original(path) else {
            continue;
        };
        let Some(orig_meta) = local.entries.get(&original) else {
            continue;
        };
        if orig_meta.dir {
            continue;
        }
        let identical_content = if orig_meta.bytes != meta.bytes {
            Some(false)
        } else {
            match tokio::join!(peer.hash_local(path), peer.hash_local(&original)) {
                (Ok(a), Ok(b)) => Some(a == b),
                _ => None,
            }
        };
        local_dup_paths.insert(path.clone());
        report.double_sends_local.push(DuplicateFile {
            path: path.clone(),
            original,
            identical_content,
        });
    }

    let mut remote_dup_paths = std::collections::BTreeSet::new();
    let mut remote_hash_supported = true;
    for (path, meta) in &remote.entries {
        if meta.dir {
            continue;
        }
        let Some(original) = numbered_duplicate_original(path) else {
            continue;
        };
        let Some(orig_meta) = remote.entries.get(&original) else {
            continue;
        };
        if orig_meta.dir {
            continue;
        }
        let identical_content = if orig_meta.bytes != meta.bytes {
            Some(false)
        } else if !remote_hash_supported {
            None
        } else {
            match tokio::join!(peer.hash_remote(path), peer.hash_remote(&original)) {
                (Ok(Some(a)), Ok(Some(b))) => Some(a == b),
                (Ok(None), _) | (_, Ok(None)) => {
                    remote_hash_supported = false;
                    None
                }
                _ => None,
            }
        };
        remote_dup_paths.insert(path.clone());
        report.double_sends_remote.push(DuplicateFile {
            path: path.clone(),
            original,
            identical_content,
        });
    }

    for (path, meta) in &local.entries {
        if !remote.entries.contains_key(path) && !local_dup_paths.contains(path) {
            report.only_local.push(if meta.dir {
                format!("{path}/")
            } else {
                path.clone()
            });
        }
    }
    for (path, meta) in &remote.entries {
        if !local.entries.contains_key(path) && !remote_dup_paths.contains(path) {
            report.only_remote.push(if meta.dir {
                format!("{path}/")
            } else {
                path.clone()
            });
        }
    }

    Ok(report)
}

/// Result of removing extra files or double-send duplicates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoveExtrasReport {
    pub removed: usize,
    pub failed: Vec<String>,
}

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

/// Removes the given relative paths (`dir/` suffix for folders) from `local_dir`
/// and/or `remote_dir` on `device`.
#[allow(dead_code)]
pub async fn remove_extras(
    device: &str,
    port: u16,
    route: Route,
    local_dir: &Path,
    remote_dir: &str,
    local_paths: &[String],
    remote_paths: &[String],
) -> Result<RemoveExtrasReport> {
    let mut report = RemoveExtrasReport::default();

    for (rel, dir) in sort_delete_targets(local_paths) {
        match remove(local_dir, rel, dir).await {
            Ok(()) => report.removed += 1,
            Err(e) => report.failed.push(format!("{rel}: {e:#}")),
        }
    }

    if !remote_paths.is_empty() {
        let opts = Options::new(
            device.to_string(),
            port,
            route,
            local_dir,
            Some(remote_dir),
            false,
            Job::default(),
        )?;
        let remote = Remote::connect_with_multi(&opts, false).await?;
        let remote_report = remove_peer_remote_extras(&remote.peer, remote_paths).await;
        remote.close().await;
        report.removed += remote_report.removed;
        report.failed.extend(remote_report.failed);
    }

    Ok(report)
}

async fn remove_peer_remote_extras(peer: &Peer, remote_paths: &[String]) -> RemoveExtrasReport {
    let mut report = RemoveExtrasReport::default();
    let targets = sort_delete_targets(remote_paths);
    let (files, dirs): (Vec<_>, Vec<_>) = targets.into_iter().partition(|(_, dir)| !*dir);
    if !files.is_empty() {
        let mut queue = files.into_iter().map(|(p, _)| p.to_string());
        let mut running = tokio::task::JoinSet::new();
        loop {
            while running.len() < PARALLEL {
                let Some(rel) = queue.next() else {
                    break;
                };
                let peer = peer.clone();
                running.spawn(async move {
                    let res = peer
                        .simple(SyncOp::Delete {
                            path: rel.clone(),
                            dir: false,
                        })
                        .await;
                    (rel, res)
                });
            }
            let Some(joined) = running.join_next().await else {
                break;
            };
            match joined {
                Ok((_, Ok(()))) => report.removed += 1,
                Ok((rel, Err(e))) => report.failed.push(format!("{rel}: {e:#}")),
                Err(e) => report.failed.push(format!("delete task failed: {e}")),
            }
        }
    }
    for (rel, _) in dirs {
        match peer
            .simple(SyncOp::Delete {
                path: rel.to_string(),
                dir: true,
            })
            .await
        {
            Ok(()) => report.removed += 1,
            Err(e) => report.failed.push(format!("{rel}: {e:#}")),
        }
    }
    report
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
struct CachedFileHash {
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
    local: BTreeMap<String, CachedFileHash>,
    remote: BTreeMap<String, CachedFileHash>,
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

fn load_folder_baseline_from(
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

fn save_folder_baseline_to(
    store_path: &Path,
    device: &str,
    local_dir: &Path,
    remote_dir: &str,
    baseline: &FolderSyncBaseline,
) -> Result<()> {
    let dir = store_path
        .parent()
        .context("missing parent directory for folder sync state")?;
    std::fs::create_dir_all(dir)?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("folder-sync-state.lock"))?;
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
        serde_json::to_writer(file, &store)?;
        Ok(())
    })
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

async fn audit_peer_folders(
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
async fn sync_peer_folders_1to1(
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
                        peer.put(&path, meta.bytes, false, None).await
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

async fn delete_tree_local(
    local: &Path,
    entries: &Listing,
    root_rel: &str,
) -> (Vec<String>, Vec<String>) {
    let prefix = format!("{root_rel}/");
    let paths: Vec<String> = entries
        .iter()
        .filter(|(p, _)| p.as_str() == root_rel || p.starts_with(&prefix))
        .map(|(p, m)| if m.dir { format!("{p}/") } else { p.clone() })
        .collect();
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for (rel, dir) in sort_delete_targets(&paths) {
        match remove(local, rel, dir).await {
            Ok(()) => removed.push(rel.to_owned()),
            Err(e) => failed.push(format!("could not delete {rel}: {e:#}")),
        }
    }
    (removed, failed)
}

async fn delete_tree_remote(
    peer: &Peer,
    entries: &Listing,
    root_rel: &str,
) -> (Vec<String>, Vec<String>) {
    let prefix = format!("{root_rel}/");
    let paths: Vec<String> = entries
        .iter()
        .filter(|(p, _)| p.as_str() == root_rel || p.starts_with(&prefix))
        .map(|(p, m)| if m.dir { format!("{p}/") } else { p.clone() })
        .collect();
    let targets = sort_delete_targets(&paths);
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for (rel, dir) in targets {
        match peer
            .simple(SyncOp::Delete {
                path: rel.to_string(),
                dir,
            })
            .await
        {
            Ok(()) => removed.push(rel.to_owned()),
            Err(e) => failed.push(format!("could not delete {rel}: {e:#}")),
        }
    }
    (removed, failed)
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
                    let res = peer.put(&path, meta.bytes, false, None).await;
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

/// `cl sync`: syncs once, or with `watch` keeps syncing whenever the source
/// changes until stopped.
pub fn run(opts: Options, watch: bool) -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(async {
        let mut remote = Remote::connect(&opts).await?;
        let (source, destination) = remote.direction();
        // The launcher reads this line (`interpret_session`).
        log::info!("syncing {source} to {destination} over {}", remote.via);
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
                                // The launcher reads this line.
                                log::info!("watching {source} for changes");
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
    use super::*;
    use crate::net::{self, Traffic};

    fn file(bytes: u64, modified: i64) -> Meta {
        Meta {
            dir: false,
            bytes,
            modified,
        }
    }

    fn listing(entries: &[(&str, Meta)]) -> Listing {
        entries.iter().map(|(p, m)| (p.to_string(), *m)).collect()
    }

    #[test]
    fn matches_globs() {
        assert!(glob("*.tmp", "a.tmp"));
        assert!(glob("*.tmp", ".tmp"));
        assert!(!glob("*.tmp", "a.tmp.txt"));
        assert!(glob("node_modules", "node_modules"));
        assert!(glob("a*b*c", "aXXbYYc"));
        assert!(!glob("a*b*c", "aXXbYY"));
        assert!(glob("?.txt", "a.txt"));
        assert!(!glob("?.txt", "ab.txt"));
        assert!(glob("*", ""));
        assert!(excluded(".ord-1234.part", &[]));
        assert!(!excluded(".ord-notes.txt", &[]));
    }

    #[test]
    fn splits_remote_folders() {
        let s = |r| split_remote(r);
        let both = |a: &str, b: &str| (Some(a.to_string()), Some(b.to_string()));
        assert_eq!(s("~/Backup/Photos"), both("~/Backup/", "Photos"));
        assert_eq!(s("~/Backup/Photos/"), both("~/Backup/", "Photos"));
        assert_eq!(s("Photos"), both("~", "Photos"));
        assert_eq!(s("/srv/data"), both("/srv/", "data"));
        assert_eq!(s("/data"), both("/", "data"));
        assert_eq!(s(r"C:\Users\me\Docs"), both(r"C:\Users\me\", "Docs"));
        assert_eq!(s("~"), (Some("~".into()), None));
        assert_eq!(s("~/"), (Some("~/".into()), None));
        assert_eq!(s("/"), (Some("/".into()), None));
        assert_eq!(s(r"D:\"), (Some(r"D:\".into()), None));
        assert_eq!(s("Docs/.."), (Some("Docs/..".into()), None));
    }

    #[test]
    fn refuses_paths_that_leave_the_folder() {
        let root = Path::new("/sync");
        assert_eq!(
            rel_path(root, "a/b.txt").unwrap(),
            root.join("a").join("b.txt")
        );
        for bad in [
            "",
            "../x",
            "a/../../x",
            "/etc/passwd",
            "a//b",
            "a/./b",
            "a\\b",
        ] {
            assert!(rel_path(root, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn compares_times_at_the_drive_precision() {
        assert!(same_time(1_700_000_000_123, 1_700_000_000_123));
        assert!(!same_time(1_700_000_000_123, 1_700_000_000_124));
        // A FAT or HFS+ copy keeps whole seconds.
        assert!(same_time(1_700_000_000_500, 1_700_000_000_000));
        assert!(same_time(1_700_000_001_500, 1_700_000_002_000));
        assert!(!same_time(1_700_000_000_500, 1_700_000_003_000));
    }

    #[test]
    fn plans_only_what_changed() {
        let src = listing(&[
            ("same.txt", file(5, 1_000_123)),
            ("newer.txt", file(5, 2_000_123)),
            ("new.txt", file(1, 1)),
            ("docs", Meta::DIR),
            ("docs/a.txt", file(1, 1)),
            ("empty", Meta::DIR),
            ("empty/deeper", Meta::DIR),
        ]);
        let dst = listing(&[
            ("same.txt", file(5, 1_000_123)),
            ("newer.txt", file(5, 1_000_123)),
            ("stale.txt", file(1, 1)),
            ("old", Meta::DIR),
            ("old/x", file(1, 1)),
        ]);
        let p = plan(&src, &dst, false);
        let copied: Vec<_> = p.copy.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(copied, ["docs/a.txt", "new.txt", "newer.txt"]);
        // `docs` is created by its file; only the innermost empty folder is made.
        assert_eq!(p.mkdir, ["empty/deeper"]);
        assert!(p.delete.is_empty());

        let p = plan(&src, &dst, true);
        assert_eq!(
            p.delete,
            [
                ("stale.txt".to_string(), false),
                ("old/x".to_string(), false),
                ("old".to_string(), true),
            ]
        );
        assert!(plan(&src, &src, true).is_empty());
    }

    #[test]
    fn replaces_mismatched_kinds() {
        let src = listing(&[("a", file(1, 1)), ("b", Meta::DIR)]);
        let dst = listing(&[("a", Meta::DIR), ("a/x", file(1, 1)), ("b", file(1, 1))]);
        let p = plan(&src, &dst, false);
        // A file is replaced by a folder, but a folder only goes with `delete`.
        assert_eq!(p.blocked, ["a"]);
        assert_eq!(p.delete, [("b".to_string(), false)]);
        assert_eq!(p.mkdir, ["b"]);
        let p = plan(&src, &dst, true);
        assert!(p.blocked.is_empty());
        assert_eq!(
            p.delete,
            [
                ("b".to_string(), false),
                ("a/x".to_string(), false),
                ("a".to_string(), true),
            ]
        );
        assert_eq!(p.copy, [("a".to_string(), file(1, 1))]);
    }

    #[test]
    fn scans_and_excludes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("a/node_modules/x"))?;
        std::fs::write(dir.path().join("a/keep.txt"), "hi")?;
        std::fs::write(dir.path().join("a/skip.tmp"), "")?;
        std::fs::write(dir.path().join(".ord-abc.part"), "")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc", dir.path().join("link"))?;
        let found = scan(dir.path(), &["node_modules".into(), "*.tmp".into()], false)?;
        let paths: Vec<_> = found.entries.keys().map(String::as_str).collect();
        assert_eq!(paths, ["a", "a/keep.txt"]);
        assert_eq!(found.entries["a/keep.txt"].bytes, 2);
        assert!(!found.incomplete);
        assert!(scan(&dir.path().join("missing"), &[], false).is_err());
        assert!(
            scan(&dir.path().join("missing"), &[], true)?
                .entries
                .is_empty()
        );
        Ok(())
    }

    fn tree(root: &Path) -> Vec<(String, String)> {
        let mut out: Vec<_> = scan(root, &[], false)
            .unwrap()
            .entries
            .into_iter()
            .map(|(p, m)| {
                let body = if m.dir {
                    "/".into()
                } else {
                    std::fs::read_to_string(root.join(&p)).unwrap()
                };
                (p, body)
            })
            .collect();
        out.sort();
        out
    }

    #[tokio::test]
    async fn pushes_and_pulls_over_quic() -> Result<()> {
        let hosted = tempfile::tempdir()?;
        let root = hosted.path().join("mirror");
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let serving = root.clone();
        tokio::spawn(async move {
            while let Some(incoming) = server.accept().await {
                let conn = incoming.await.unwrap();
                tokio::spawn(serve(conn, "laptop".into(), serving.clone()));
            }
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;

        let src = tempfile::tempdir()?;
        std::fs::create_dir_all(src.path().join("docs/empty"))?;
        std::fs::write(src.path().join("a.txt"), "alpha")?;
        std::fs::write(src.path().join("docs/b.txt"), "bravo")?;
        let big: String = (0..3 * transfer::CHUNK + 5)
            .map(|i| (b'a' + (i % 26) as u8) as char)
            .collect();
        std::fs::write(src.path().join("docs/big.txt"), &big)?;
        let push = Peer::single(
            conn.clone(),
            Arc::new(src.path().to_path_buf()),
            "desk".into(),
            false,
        );
        let job = Job::default();

        // The first push creates the folder and copies everything.
        let mut done = Done::default();
        assert!(pass(&push, &job, &mut done).await?.is_empty());
        assert_eq!((done.copied, done.folders), (3, 1));
        assert_eq!(tree(&root), tree(src.path()));
        // Copies keep the source's times, so a second pass has nothing to do.
        let mut done = Done::default();
        pass(&push, &job, &mut done).await?;
        assert_eq!(done.progress(), 0);

        // Only the changed file goes; a removed one stays without `delete`.
        std::fs::write(src.path().join("a.txt"), "ALPHA, longer")?;
        std::fs::remove_file(src.path().join("docs/b.txt"))?;
        let mut done = Done::default();
        pass(&push, &job, &mut done).await?;
        assert_eq!((done.copied, done.deleted), (1, 0));
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt"))?,
            "ALPHA, longer"
        );
        assert!(root.join("docs/b.txt").exists());

        // A dry run changes nothing; `delete` then removes it.
        let deleting = Job {
            delete: true,
            ..Job::default()
        };
        let dry = Job {
            dry_run: true,
            ..deleting.clone()
        };
        let mut done = Done::default();
        pass(&push, &dry, &mut done).await?;
        assert_eq!(done.events, ["would delete docs/b.txt"]);
        assert!(root.join("docs/b.txt").exists());
        let mut done = Done::default();
        pass(&push, &deleting, &mut done).await?;
        assert_eq!(done.deleted, 1);
        assert_eq!(tree(&root), tree(src.path()));

        // A pull mirrors the host's folder into a new local one.
        let back = tempfile::tempdir()?;
        let pulled = back.path().join("copy");
        let pull = Peer {
            local: Arc::new(pulled.clone()),
            pull: true,
            ..push.clone()
        };
        let mut done = Done::default();
        assert!(pass(&pull, &job, &mut done).await?.is_empty());
        assert_eq!(tree(&pulled), tree(src.path()));
        let mut done = Done::default();
        pass(&pull, &job, &mut done).await?;
        assert_eq!(done.progress(), 0);

        // An empty source never wipes the destination.
        let empty = tempfile::tempdir()?;
        let wiper = Peer {
            local: Arc::new(empty.path().to_path_buf()),
            ..push.clone()
        };
        assert!(pass(&wiper, &deleting, &mut Done::default()).await.is_err());
        assert_eq!(tree(&root), tree(src.path()));

        // Nothing unfinished is left behind on either side.
        let leftovers = |dir: &Path| {
            walk(dir)
                .into_iter()
                .filter(|n| n.starts_with(transfer::PART_PREFIX))
                .count()
        };
        assert_eq!(leftovers(&root) + leftovers(&pulled), 0);
        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn stat_and_get_unique_download_single_files_without_overwriting() -> Result<()> {
        use crate::net::{self, Traffic};

        let host_dir = tempfile::tempdir()?;
        let local_dir = tempfile::tempdir()?;
        std::fs::write(host_dir.path().join("report.pdf"), b"remote-version")?;
        std::fs::create_dir_all(host_dir.path().join("Photos"))?;
        // Pre-existing local file must be kept, not overwritten.
        std::fs::write(local_dir.path().join("report.pdf"), b"local-version")?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = host_dir.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });

        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local_dir.path().to_path_buf()),
            Arc::from("studio"),
            true,
        );

        let dir_entry = peer.stat("Photos").await?;
        assert!(dir_entry.dir);

        let file_entry = peer.stat("report.pdf").await?;
        assert!(!file_entry.dir);
        assert_eq!(file_entry.bytes, b"remote-version".len() as u64);

        let saved = peer
            .get_unique(
                "report.pdf",
                Meta {
                    dir: false,
                    bytes: file_entry.bytes,
                    modified: file_entry.modified,
                },
            )
            .await?;
        assert_eq!(saved, "report (1).pdf");
        assert_eq!(
            std::fs::read(local_dir.path().join("report.pdf"))?,
            b"local-version"
        );
        assert_eq!(
            std::fs::read(local_dir.path().join("report (1).pdf"))?,
            b"remote-version"
        );
        conn.close(0u32.into(), b"done");
        Ok(())
    }

    /// Every name under `dir`, links and part files included.
    fn walk(dir: &Path) -> Vec<String> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            names.push(entry.file_name().into_string().unwrap());
            if entry.file_type().unwrap().is_dir() {
                names.extend(walk(&entry.path()));
            }
        }
        names
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_refuses_writes_through_links() -> Result<()> {
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        std::os::unix::fs::symlink(outside.path(), root.path().join("out"))?;
        assert!(make_dir(root.path(), "out/x").await.is_err());
        assert!(remove(root.path(), "out/y", false).await.is_err());
        assert!(
            make_parents(root.path(), &root.path().join("out/z.txt"))
                .await
                .is_err()
        );
        assert!(make_dir(root.path(), "fine/deeper").await.is_ok());
        Ok(())
    }

    #[test]
    fn summarises() {
        let mut done = Done::default();
        assert_eq!(summary(&done, 0, false), "in sync: nothing changed");
        assert_eq!(summary(&done, 0, true), "dry run: already in sync");
        done.copied = 2;
        done.bytes = 2048;
        done.deleted = 1;
        assert_eq!(
            summary(&done, 0, false),
            "in sync: copied 2 files (2.0 KB), deleted 1"
        );
        assert_eq!(
            summary(&done, 1, false),
            "not fully in sync: 1 file failed; copied 2 files (2.0 KB), deleted 1"
        );
        assert_eq!(
            summary(&done, 0, true),
            "dry run: would copy 2 files (2.0 KB), delete 1"
        );
    }

    #[tokio::test]
    async fn verify_push_detects_and_repairs_content_differences_and_checks_extras() -> Result<()> {
        use crate::net::{self, Traffic};

        let host_dir = tempfile::tempdir()?;
        let root = host_dir.path().join("dest");
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let serve_root = root.clone();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "laptop".into(), serve_root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;

        let src = tempfile::tempdir()?;
        std::fs::create_dir_all(src.path().join("sub"))?;
        std::fs::write(src.path().join("a.txt"), b"original-aaaa")?;
        std::fs::write(src.path().join("sub/b.txt"), b"original-bbbb")?;

        let peer = Peer::single(
            conn.clone(),
            Arc::new(src.path().to_path_buf()),
            "desk".into(),
            false,
        );
        let job = Job {
            verify: true,
            strict_verify: false,
            ..Job::default()
        };

        // Initial push + verify succeeds with both files verified identical.
        let mut done = Done::default();
        assert!(pass(&peer, &job, &mut done).await?.is_empty());
        assert!(verify_push(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.verified, 2);
        assert_eq!(done.repaired, 0);
        assert_eq!(tree(&root), tree(src.path()));

        // Corrupt `sub/b.txt` at destination while keeping the exact same size and mtime,
        // so `plan()` alone would skip it.
        let dst_b = root.join("sub/b.txt");
        let orig_mtime = std::fs::metadata(&dst_b)?.modified()?;
        std::fs::write(&dst_b, b"CORRUPTD-bbbb")?;
        std::fs::File::options()
            .write(true)
            .open(&dst_b)?
            .set_modified(orig_mtime)?;

        let mut done = Done::default();
        assert!(pass(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.copied, 0, "size and mtime match so pass() skips it");
        assert!(verify_push(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.repaired, 1);
        assert_eq!(done.verified, 2);
        assert_eq!(std::fs::read(&dst_b)?, b"original-bbbb");

        // Extra file at destination: allowed with a warning in default mode,
        // rejected in strict `--verify` mode.
        std::fs::write(root.join("extra.txt"), b"stray")?;
        let mut done = Done::default();
        assert!(verify_push(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.verified, 2);

        let strict_job = Job {
            verify: true,
            strict_verify: true,
            ..Job::default()
        };
        let mut done = Done::default();
        let failed = verify_push(&peer, &strict_job, &mut done).await?;
        assert_eq!(failed.len(), 1);
        assert!(
            failed[0].contains("extra.txt"),
            "expected extra.txt in failure: {:?}",
            failed
        );

        // `hash_remote` returns exact SHA-256 for files and rejects directories.
        let expected = transfer::hash_file(&src.path().join("a.txt"))?;
        assert_eq!(peer.hash_remote("a.txt").await?, Some(expected));
        assert!(peer.hash_remote("sub").await.is_err());

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn partial_folder_transfer_skips_already_transferred_files_even_when_mtime_differs()
    -> Result<()> {
        use crate::net::{self, Traffic};

        let host_dir = tempfile::tempdir()?;
        let root = host_dir.path().join("dest");
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let serve_root = root.clone();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "laptop".into(), serve_root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;

        let src = tempfile::tempdir()?;
        std::fs::write(src.path().join("a.txt"), b"alpha")?;
        std::fs::write(src.path().join("b.txt"), b"bravo")?;

        let peer = Peer::single(
            conn.clone(),
            Arc::new(src.path().to_path_buf()),
            "desk".into(),
            false,
        );
        let job = Job {
            verify: true,
            strict_verify: false,
            ..Job::default()
        };

        // Simulate a partial transfer where `a.txt` and `b.txt` were already copied.
        let mut done = Done::default();
        assert!(pass(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.copied, 2);

        // Shift `b.txt`'s mtime at destination while keeping its bytes identical,
        // and add a third untransferred file `c.txt` to the source.
        let dst_b = root.join("b.txt");
        let older = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&dst_b)?
            .set_modified(older)?;
        std::fs::write(src.path().join("c.txt"), b"charlie")?;

        // Next run skips both `a.txt` (same size+mtime) and `b.txt` (same size+SHA-256),
        // transferring only `c.txt`.
        let mut done = Done::default();
        assert!(pass(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.copied, 1);
        assert_eq!(done.skipped, 2);
        assert!(verify_push(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.verified, 3);
        assert_eq!(done.repaired, 0);
        assert_eq!(tree(&root), tree(src.path()));

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn preview_send_identifies_skipped_files_and_folders() -> Result<()> {
        use crate::net::{self, Traffic};

        let host_dir = tempfile::tempdir()?;
        let root = host_dir.path().join("dest");
        std::fs::create_dir_all(&root)?;
        std::fs::write(root.join("same.txt"), b"identical-content")?;
        std::fs::write(root.join("diff_same_len.txt"), b"XXXX-same-len-end")?;
        std::fs::write(root.join("diff_len.txt"), b"short")?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let serve_root = root.clone();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "laptop".into(), serve_root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;

        let src = tempfile::tempdir()?;
        let f_same = src.path().join("same.txt");
        let f_diff_same_len = src.path().join("diff_same_len.txt");
        let f_diff_len = src.path().join("diff_len.txt");
        let f_new = src.path().join("new.txt");
        std::fs::write(&f_same, b"identical-content")?;
        std::fs::write(&f_diff_same_len, b"YYYY-same-len-end")?;
        std::fs::write(&f_diff_len, b"longer-content")?;
        std::fs::write(&f_new, b"brand-new")?;

        let peer = Peer::single(
            conn.clone(),
            Arc::new(src.path().to_path_buf()),
            "desk".into(),
            false,
        );

        // Individual file preview matches SHA-256 skip semantics.
        assert_eq!(
            preview_file_on_peer(&peer, &f_same, None, false).await,
            SendItemStatus::FileSkipped
        );
        assert_eq!(
            preview_file_on_peer(&peer, &f_diff_same_len, None, false).await,
            SendItemStatus::FileWillSend
        );
        assert_eq!(
            preview_file_on_peer(&peer, &f_diff_len, None, false).await,
            SendItemStatus::FileWillSend
        );
        assert_eq!(
            preview_file_on_peer(&peer, &f_new, None, false).await,
            SendItemStatus::FileWillSend
        );

        // Folder preview skips `same.txt` (same size + SHA-256, even with shifted mtime)
        // and reports the other 3 files to send.
        let older = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(root.join("same.txt"))?
            .set_modified(older)?;
        let folder_status = preview_folder_on_peer(&peer).await?;
        assert_eq!(
            folder_status,
            SendItemStatus::Folder {
                total_files: 4,
                skipped_files: 1,
                to_send_files: 3,
                to_send_bytes: (b"YYYY-same-len-end".len()
                    + b"longer-content".len()
                    + b"brand-new".len()) as u64,
                mkdir_count: 0,
            }
        );

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn get_unique_skips_identical_and_get_replace_overwrites_differing_file() -> Result<()> {
        use crate::net::{self, Traffic};

        let host_dir = tempfile::tempdir()?;
        let local_dir = tempfile::tempdir()?;
        std::fs::write(host_dir.path().join("same.bin"), b"identical-payload")?;
        std::fs::write(local_dir.path().join("same.bin"), b"identical-payload")?;
        std::fs::write(host_dir.path().join("clip.mp4"), b"new-full-quality-clip")?;
        std::fs::write(local_dir.path().join("clip.mp4"), b"old-partial")?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = host_dir.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });

        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local_dir.path().to_path_buf()),
            Arc::from("studio"),
            true,
        );

        // `get_unique` skips an already-identical file without creating `(1)`.
        let same_entry = peer.stat("same.bin").await?;
        let saved_same = peer
            .get_unique(
                "same.bin",
                Meta {
                    dir: false,
                    bytes: same_entry.bytes,
                    modified: same_entry.modified,
                },
            )
            .await?;
        assert_eq!(saved_same, "same.bin");
        assert!(!local_dir.path().join("same (1).bin").exists());

        // `get_replace` overwrites a differing file in place without `(1)`.
        let clip_entry = peer.stat("clip.mp4").await?;
        let saved_clip = peer
            .get_replace(
                "clip.mp4",
                Meta {
                    dir: false,
                    bytes: clip_entry.bytes,
                    modified: clip_entry.modified,
                },
            )
            .await?;
        assert_eq!(saved_clip, "clip.mp4");
        assert!(!local_dir.path().join("clip (1).mp4").exists());
        assert_eq!(
            std::fs::read(local_dir.path().join("clip.mp4"))?,
            b"new-full-quality-clip"
        );

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn verify_peer_folders_checks_sha256_recursively_and_reports_differences() -> Result<()> {
        use crate::net::{self, Traffic};

        let host_dir = tempfile::tempdir()?;
        let local_dir = tempfile::tempdir()?;
        std::fs::create_dir_all(host_dir.path().join("nested"))?;
        std::fs::create_dir_all(local_dir.path().join("nested"))?;
        std::fs::write(host_dir.path().join("nested/ok.txt"), b"matching-bytes")?;
        std::fs::write(local_dir.path().join("nested/ok.txt"), b"matching-bytes")?;
        std::fs::write(host_dir.path().join("corrupt.bin"), b"AAAA-1234")?;
        std::fs::write(local_dir.path().join("corrupt.bin"), b"BBBB-1234")?;
        std::fs::write(host_dir.path().join("size.bin"), b"short")?;
        std::fs::write(local_dir.path().join("size.bin"), b"much-longer")?;
        std::fs::write(local_dir.path().join("local_only.txt"), b"x")?;
        std::fs::write(host_dir.path().join("remote_only.txt"), b"y")?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = host_dir.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });

        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local_dir.path().to_path_buf()),
            Arc::from("studio"),
            false,
        );

        let mut progress = Vec::new();
        let report = verify_peer_folders(&peer, &mut |p| progress.push(p)).await?;
        assert!(report.hash_supported);
        assert!(!report.is_perfect_match());
        assert_eq!(report.verified_files, 1);
        assert_eq!(report.matched_dirs, 1);
        assert_eq!(report.content_mismatch, vec!["corrupt.bin"]);
        assert_eq!(report.size_mismatch, vec!["size.bin"]);
        assert_eq!(report.only_local, vec!["local_only.txt"]);
        assert_eq!(report.only_remote, vec!["remote_only.txt"]);
        assert!(report.percent() < 100);
        assert_eq!(
            progress.last(),
            Some(&FolderVerifyProgress {
                checked: 2,
                total: 2,
            })
        );

        // Fix all differences so both folders match 100%.
        std::fs::write(host_dir.path().join("corrupt.bin"), b"BBBB-1234")?;
        std::fs::write(host_dir.path().join("size.bin"), b"much-longer")?;
        std::fs::remove_file(local_dir.path().join("local_only.txt"))?;
        std::fs::remove_file(host_dir.path().join("remote_only.txt"))?;

        let clean = verify_peer_folders(&peer, &mut |_| {}).await?;
        assert!(clean.is_perfect_match());
        assert_eq!(clean.percent(), 100);
        assert_eq!(clean.verified_files, 3);
        assert_eq!(clean.matched_dirs, 1);

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[test]
    fn numbered_duplicate_original_matches_computer_link_copies() {
        assert_eq!(
            numbered_duplicate_original("photo (1).jpg").as_deref(),
            Some("photo.jpg")
        );
        assert_eq!(
            numbered_duplicate_original("nested/clip (12).mp4").as_deref(),
            Some("nested/clip.mp4")
        );
        assert_eq!(
            numbered_duplicate_original("README (2)").as_deref(),
            Some("README")
        );
        assert_eq!(numbered_duplicate_original("photo (0).jpg"), None);
        assert_eq!(numbered_duplicate_original("photo (final).jpg"), None);
        assert_eq!(numbered_duplicate_original(" (1).jpg"), None);
    }

    #[tokio::test]
    async fn check_and_remove_peer_extras_detects_double_sends_and_cleans_remote() -> Result<()> {
        use crate::net::{self, Traffic};

        let host_dir = tempfile::tempdir()?;
        let local_dir = tempfile::tempdir()?;
        std::fs::create_dir_all(host_dir.path().join("extra_dir"))?;
        std::fs::write(host_dir.path().join("extra_dir/note.txt"), b"leftover")?;
        std::fs::write(host_dir.path().join("clip.mp4"), b"same-video")?;
        std::fs::write(local_dir.path().join("clip.mp4"), b"same-video")?;
        // Identical double send on remote, differing double send on local.
        std::fs::write(host_dir.path().join("clip (1).mp4"), b"same-video")?;
        std::fs::write(local_dir.path().join("clip (1).mp4"), b"older-cut")?;
        std::fs::write(local_dir.path().join("local_only.txt"), b"x")?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = host_dir.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });

        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local_dir.path().to_path_buf()),
            Arc::from("studio"),
            false,
        );

        let report = check_peer_extras(&peer).await?;
        assert_eq!(report.double_sends_remote.len(), 1);
        assert_eq!(report.double_sends_remote[0].path, "clip (1).mp4");
        assert_eq!(report.double_sends_remote[0].identical_content, Some(true));
        assert_eq!(report.double_sends_local.len(), 1);
        assert_eq!(report.double_sends_local[0].path, "clip (1).mp4");
        assert_eq!(report.double_sends_local[0].identical_content, Some(false));
        assert_eq!(report.only_local, vec!["local_only.txt"]);
        assert_eq!(report.only_remote, vec!["extra_dir/", "extra_dir/note.txt"]);

        // Remove all remote extras and double sends (deepest-first removes file before dir).
        let remote_targets: Vec<String> = report
            .double_sends_remote
            .iter()
            .map(|d| d.path.clone())
            .chain(report.only_remote.iter().cloned())
            .collect();
        let removed = remove_peer_remote_extras(&peer, &remote_targets).await;
        assert_eq!(removed.removed, 3);
        assert!(removed.failed.is_empty());
        assert!(!host_dir.path().join("clip (1).mp4").exists());
        assert!(!host_dir.path().join("extra_dir").exists());
        assert!(host_dir.path().join("clip.mp4").exists());

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn multipath_sync_push_transfers_large_and_small_files_across_two_connections()
    -> Result<()> {
        let src = tempfile::tempdir()?;
        let dst = tempfile::tempdir()?;
        let large: Vec<u8> = (0..(4 * 1024 * 1024 + 4096))
            .map(|i| ((i * 19 + 3) % 251) as u8)
            .collect();
        std::fs::write(src.path().join("large.bin"), &large)?;
        for idx in 0..4 {
            std::fs::write(
                src.path().join(format!("small_{idx}.txt")),
                format!("payload-{idx}"),
            )?;
        }

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = dst.path().to_path_buf();
        let host = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            for _ in 0..2 {
                if let Some(incoming) = server.accept().await
                    && let Ok(conn) = incoming.await
                {
                    let root = root.clone();
                    tasks.spawn(async move {
                        serve(conn, "laptop".into(), root).await;
                    });
                }
            }
            while tasks.join_next().await.is_some() {}
        });

        let client1 = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let client2 = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn1 = client1.connect(addr, net::CERT_NAME)?.await?;
        let conn2 = client2.connect(addr, net::CERT_NAME)?.await?;

        let peer = Peer {
            conn: conn1.clone(),
            extra: vec![conn2.clone()],
            multipath: true,
            next_conn: Arc::new(AtomicUsize::new(0)),
            local: Arc::new(src.path().to_path_buf()),
            host: "desk".into(),
            pull: false,
            local_hashes: Arc::new(AtomicUsize::new(0)),
            remote_hashes: Arc::new(AtomicUsize::new(0)),
            local_lists: Arc::new(AtomicUsize::new(0)),
            remote_lists: Arc::new(AtomicUsize::new(0)),
        };
        let job = Job {
            verify: true,
            strict_verify: true,
            ..Default::default()
        };
        let mut done = Done::default();
        assert!(pass(&peer, &job, &mut done).await?.is_empty());
        assert!(verify_push(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(std::fs::read(dst.path().join("large.bin"))?, large);
        for idx in 0..4 {
            assert_eq!(
                std::fs::read_to_string(dst.path().join(format!("small_{idx}.txt")))?,
                format!("payload-{idx}")
            );
        }

        conn1.close(0u32.into(), b"done");
        conn2.close(0u32.into(), b"done");
        host.await?;
        Ok(())
    }

    #[tokio::test]
    async fn sync_1to1_mirror_and_merge_resolve_all_issues() -> Result<()> {
        // 1) Mirror local -> remote resolves content mismatch, size mismatch,
        //    only_local, and only_remote, while treating numbered files like
        //    `same (1).txt` as ordinary files so sync reaches 100%.
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        std::fs::write(local.path().join("same.txt"), b"identical")?;
        std::fs::write(remote.path().join("same.txt"), b"identical")?;
        std::fs::write(local.path().join("corrupt.bin"), b"abcd")?;
        std::fs::write(remote.path().join("corrupt.bin"), b"wxyz")?;
        std::fs::write(local.path().join("only_local.txt"), b"local")?;
        std::fs::write(local.path().join("same (1).txt"), b"identical")?;
        std::fs::write(remote.path().join("only_remote.txt"), b"remote")?;
        std::fs::write(remote.path().join("same (1).txt"), b"identical")?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "desk".into(),
            false,
        );

        let cancel = AtomicBool::new(false);
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let audit = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::DeepHash,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(!audit.is_synced());
        assert!(audit.deep_verified);
        assert_eq!(audit.verified_files, 2);
        assert_eq!(audit.content_mismatch, vec!["corrupt.bin"]);
        assert_eq!(audit.only_local, vec!["only_local.txt"]);
        assert_eq!(audit.only_remote, vec!["only_remote.txt"]);

        let force: BTreeSet<&str> = audit.content_mismatch.iter().map(String::as_str).collect();
        let mut report = FolderSyncReport::default();
        peer.reset_list_counts();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MirrorLocalToRemote,
            FolderCompareMode::Standard,
            &force,
            &mut cache,
            &mut baseline,
            &cancel,
            &mut report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(
            peer.list_counts(),
            (1, 1),
            "single listing pass, no verify pass"
        );
        assert!(report.failed.is_empty(), "failed: {:?}", report.failed);
        assert!(report.audit.is_synced(), "audit: {:?}", report.audit);
        assert_eq!(report.audit.percent(), 100);
        assert_eq!(std::fs::read(remote.path().join("corrupt.bin"))?, b"abcd");
        assert_eq!(
            std::fs::read(remote.path().join("only_local.txt"))?,
            b"local"
        );
        assert!(!remote.path().join("only_remote.txt").exists());
        assert!(local.path().join("same (1).txt").exists());
        assert!(remote.path().join("same (1).txt").exists());
        conn.close(0u32.into(), b"done");

        // 2) Merge both ways keeps unique files from both sides (including numbered
        //    files) and resolves conflicts.
        let local2 = tempfile::tempdir()?;
        let remote2 = tempfile::tempdir()?;
        std::fs::write(local2.path().join("from_local.txt"), b"L")?;
        std::fs::write(remote2.path().join("from_remote.txt"), b"R")?;
        std::fs::write(local2.path().join("shared.txt"), b"local_ver")?;
        std::fs::write(remote2.path().join("shared.txt"), b"remote_version")?;
        std::fs::write(remote2.path().join("from_remote (1).txt"), b"R")?;

        let (server2, cert2) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr2 = server2.local_addr()?;
        let root2 = remote2.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server2.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root2).await;
        });
        let client2 = net::lan_client("127.0.0.1:0".parse()?, cert2.to_vec(), Traffic::Files)?;
        let conn2 = client2.connect(addr2, net::CERT_NAME)?.await?;
        let peer2 = Peer::single(
            conn2.clone(),
            Arc::new(local2.path().to_path_buf()),
            "desk".into(),
            false,
        );
        let mut merge_cache = FolderSyncCache::default();
        let mut merge_baseline = FolderSyncBaseline::default();
        let mut merge_report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer2,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Remote,
            },
            FolderCompareMode::Standard,
            &BTreeSet::new(),
            &mut merge_cache,
            &mut merge_baseline,
            &cancel,
            &mut merge_report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(peer2.list_counts(), (1, 1));
        assert!(
            merge_report.failed.is_empty(),
            "failed: {:?}",
            merge_report.failed
        );
        assert!(
            merge_report.audit.is_synced(),
            "audit: {:?}",
            merge_report.audit
        );
        assert_eq!(merge_report.audit.percent(), 100);
        assert_eq!(std::fs::read(remote2.path().join("from_local.txt"))?, b"L");
        assert_eq!(std::fs::read(local2.path().join("from_remote.txt"))?, b"R");
        assert_eq!(
            std::fs::read(local2.path().join("shared.txt"))?,
            b"remote_version"
        );
        assert_eq!(
            std::fs::read(local2.path().join("from_remote (1).txt"))?,
            b"R"
        );
        assert!(remote2.path().join("from_remote (1).txt").exists());
        conn2.close(0u32.into(), b"done");

        Ok(())
    }

    #[test]
    fn windows_name_validation_allows_leading_spaces_and_long_utf8_within_utf16_limit() {
        assert!(is_valid_windows_name(" leading space clip.mp4"));
        // 90 CJK chars = 270 UTF-8 bytes (> 240), but only 94 UTF-16 code units (<= 255).
        let long_cjk = format!("{}.mp4", "字".repeat(90));
        assert!(long_cjk.len() > 240);
        assert!(is_valid_windows_name(&long_cjk));

        assert!(!is_valid_windows_name("trailing. "));
        assert!(!is_valid_windows_name("trailing."));
        assert!(!is_valid_windows_name("bad:name.mp4"));
        assert!(!is_valid_windows_name("CON.txt"));
        assert!(!is_valid_windows_name("COM1"));
        assert!(!is_valid_windows_name(&"a".repeat(256)));
    }

    #[tokio::test]
    async fn remove_clears_readonly_files_and_leftover_part_files_in_deleted_dirs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ro = dir.path().join("readonly.txt");
        std::fs::write(&ro, b"locked")?;
        let mut perms = std::fs::metadata(&ro)?.permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&ro, perms)?;
        remove(dir.path(), "readonly.txt", false).await?;
        assert!(!ro.exists());

        let extra_dir = dir.path().join("stale_dir");
        std::fs::create_dir(&extra_dir)?;
        std::fs::write(extra_dir.join(".ord-abc123.part"), b"partial")?;
        remove(dir.path(), "stale_dir", true).await?;
        assert!(!extra_dir.exists());
        Ok(())
    }

    #[tokio::test]
    async fn standard_sync_skips_identical_diff_timestamp_files_without_repeat_hashing()
    -> Result<()> {
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        std::fs::create_dir_all(local.path().join("nested"))?;
        std::fs::create_dir_all(remote.path().join("nested"))?;

        std::fs::write(
            local.path().join("same_diff_mtime.bin"),
            b"identical-payload-1",
        )?;
        std::fs::write(
            remote.path().join("same_diff_mtime.bin"),
            b"identical-payload-1",
        )?;
        std::fs::write(
            local.path().join("nested/also_same.txt"),
            b"identical-payload-2",
        )?;
        std::fs::write(
            remote.path().join("nested/also_same.txt"),
            b"identical-payload-2",
        )?;
        std::fs::write(local.path().join("only_local.txt"), b"new-file")?;

        // Give the identical files clearly distinct modification times on remote.
        let older_1 = SystemTime::now() - Duration::from_secs(3600);
        let older_2 = SystemTime::now() - Duration::from_secs(7200);
        std::fs::File::options()
            .write(true)
            .open(remote.path().join("same_diff_mtime.bin"))?
            .set_modified(older_1)?;
        std::fs::File::options()
            .write(true)
            .open(remote.path().join("nested/also_same.txt"))?
            .set_modified(older_2)?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "desk".into(),
            false,
        );

        let cancel = AtomicBool::new(false);
        // Initial Standard audit hashes each diff-timestamp file once on each side.
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let audit = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::Standard,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert_eq!(audit.verified_files, 2);
        assert_eq!(audit.only_local, vec!["only_local.txt"]);
        assert!(audit.content_mismatch.is_empty());
        assert_eq!(peer.hash_counts(), (2, 2));

        // Mirror apply skips the identical files, does zero re-hashing, and lists once.
        peer.reset_hash_counts();
        peer.reset_list_counts();
        let mut report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MirrorLocalToRemote,
            FolderCompareMode::Standard,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(peer.list_counts(), (1, 1));
        assert!(report.failed.is_empty(), "failed: {:?}", report.failed);
        assert_eq!(report.copied_to_remote, 1);
        assert!(report.audit.is_synced(), "audit: {:?}", report.audit);
        assert_eq!(report.audit.verified_files, 3);
        assert_eq!(
            peer.hash_counts(),
            (0, 0),
            "unchanged files should not be re-hashed during mirror apply"
        );
        assert_eq!(
            std::fs::read(remote.path().join("only_local.txt"))?,
            b"new-file"
        );

        // Re-scan, MergeBothWays, and MirrorRemoteToLocal also do zero re-hashing for unchanged files.
        let rescan = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::Standard,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(rescan.is_synced());
        assert_eq!(rescan.verified_files, 3);
        assert_eq!(peer.hash_counts(), (0, 0));

        let mut merge_report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Newer,
            },
            FolderCompareMode::Standard,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut merge_report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(merge_report.copied_to_local, 0);
        assert_eq!(merge_report.copied_to_remote, 0);
        assert!(merge_report.audit.is_synced());
        assert_eq!(peer.hash_counts(), (0, 0));

        let mut pull_report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MirrorRemoteToLocal,
            FolderCompareMode::Standard,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut pull_report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(pull_report.copied_to_local, 0);
        assert!(pull_report.audit.is_synced());
        assert_eq!(peer.hash_counts(), (0, 0));

        // Explicit Deep verify bypasses the cache and hashes every file fresh from disk.
        let deep = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::DeepHash,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(deep.is_synced());
        assert!(deep.deep_verified);
        assert_eq!(deep.verified_files, 3);
        assert_eq!(peer.hash_counts(), (3, 3));

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn standard_sync_rechecks_when_files_change_between_audit_and_apply() -> Result<()> {
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;

        let t_local = SystemTime::now() - Duration::from_secs(7200);
        let t_remote = SystemTime::now() - Duration::from_secs(3600);
        let set_time = |path: &Path, t: SystemTime| -> Result<()> {
            std::fs::File::options()
                .write(true)
                .open(path)?
                .set_modified(t)?;
            Ok(())
        };

        for name in [
            "local_edit.bin",
            "remote_edit.bin",
            "replaced_same_mtime.bin",
        ] {
            std::fs::write(local.path().join(name), b"same-bytes")?;
            std::fs::write(remote.path().join(name), b"same-bytes")?;
            set_time(&local.path().join(name), t_local)?;
            set_time(&remote.path().join(name), t_remote)?;
        }
        // Also seed a same-time content mismatch that will be fixed before apply.
        std::fs::write(local.path().join("fixed_before_apply.bin"), b"good-12345")?;
        std::fs::write(remote.path().join("fixed_before_apply.bin"), b"bad!-12345")?;
        set_time(&local.path().join("fixed_before_apply.bin"), t_local)?;
        set_time(&remote.path().join("fixed_before_apply.bin"), t_local)?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "desk".into(),
            false,
        );

        let cancel = AtomicBool::new(false);
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let audit = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::DeepHash,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert_eq!(audit.verified_files, 3);
        assert_eq!(audit.content_mismatch, vec!["fixed_before_apply.bin"]);
        let force: BTreeSet<&str> = audit.content_mismatch.iter().map(String::as_str).collect();

        // Mutate files between audit and apply:
        // 1) Local same-size edit with shifted mtime (even shifted to match remote's mtime!).
        std::fs::write(local.path().join("local_edit.bin"), b"LOCAL-EDIT")?;
        set_time(&local.path().join("local_edit.bin"), t_remote)?;

        // 2) Remote same-size edit with shifted mtime.
        std::fs::write(remote.path().join("remote_edit.bin"), b"REMOT-EDIT")?;
        set_time(
            &remote.path().join("remote_edit.bin"),
            t_remote + Duration::from_secs(60),
        )?;

        // 3) Atomic replacement on local that preserves exact byte size AND exact old mtime
        //    (changes file identity / inode+ctime on Unix, creation_time on Windows).
        let staging = local.path().join(".staging-tmp");
        std::fs::write(&staging, b"ATOMC-EDIT")?;
        set_time(&staging, t_local)?;
        std::fs::rename(&staging, local.path().join("replaced_same_mtime.bin"))?;

        // 4) Fix `fixed_before_apply.bin` on remote with a fresh mtime so apply should recheck and skip it.
        std::fs::write(remote.path().join("fixed_before_apply.bin"), b"good-12345")?;
        set_time(
            &remote.path().join("fixed_before_apply.bin"),
            t_remote + Duration::from_secs(120),
        )?;

        peer.reset_hash_counts();
        let mut report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MirrorLocalToRemote,
            FolderCompareMode::Standard,
            &force,
            &mut cache,
            &mut baseline,
            &cancel,
            &mut report,
            &mut |_| {},
        )
        .await?;
        assert!(report.failed.is_empty(), "failed: {:?}", report.failed);
        assert!(report.audit.is_synced(), "audit: {:?}", report.audit);
        // Only the 3 changed/differing files should have been copied; `fixed_before_apply.bin` was skipped.
        assert_eq!(report.copied_to_remote, 3);
        assert_eq!(
            std::fs::read(remote.path().join("local_edit.bin"))?,
            b"LOCAL-EDIT"
        );
        assert_eq!(
            std::fs::read(remote.path().join("remote_edit.bin"))?,
            b"same-bytes"
        );
        assert_eq!(
            std::fs::read(remote.path().join("replaced_same_mtime.bin"))?,
            b"ATOMC-EDIT"
        );
        assert_eq!(
            std::fs::read(remote.path().join("fixed_before_apply.bin"))?,
            b"good-12345"
        );
        // Only the changed side of each modified pair should have been re-hashed
        // (2 local: local_edit + replaced_same_mtime; 2 remote: remote_edit + fixed_before_apply).
        assert_eq!(peer.hash_counts(), (2, 2));

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_hashes_on_old_peer_never_report_unverified_files_as_identical()
    -> Result<()> {
        // Minimal mock of an older host: answers `SyncOp::List` without `SyncListingStamps`
        // and closes the stream on `SyncOp::Hash` without returning a `FileDigest`.
        async fn serve_old_peer(conn: quinn::Connection, root: PathBuf) {
            while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                let root = root.clone();
                tokio::spawn(async move {
                    let Ok(Some((op, _, _))) =
                        proto::read_msg_with2::<SyncOp, bool, Option<UploadMultipath>>(&mut recv)
                            .await
                    else {
                        return;
                    };
                    match op {
                        SyncOp::List { exclude } => {
                            let _ = recv.stop(0u32.into());
                            let scanned = scan(&root, &exclude, true).unwrap();
                            let entries: Vec<SyncEntry> = scanned
                                .entries
                                .into_iter()
                                .map(|(path, meta)| SyncEntry {
                                    path,
                                    dir: meta.dir,
                                    bytes: meta.bytes,
                                    modified: meta.modified,
                                })
                                .collect();
                            if !entries.is_empty() {
                                let _ = proto::write_msg(&mut send, &SyncListing::Entries(entries))
                                    .await;
                            }
                            let _ = proto::write_msg(
                                &mut send,
                                &SyncListing::Done {
                                    incomplete: scanned.incomplete,
                                },
                            )
                            .await;
                            let _ = send.finish();
                        }
                        SyncOp::Hash { .. } => {
                            // Older host doesn't know `SyncOp::Hash` and closes the stream.
                            let _ = send.finish();
                        }
                        _ => {
                            let _ = send.finish();
                        }
                    }
                });
            }
        }

        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        let t_same = SystemTime::now() - Duration::from_secs(3600);
        let t_other = SystemTime::now() - Duration::from_secs(7200);

        std::fs::write(local.path().join("same_time.txt"), b"same-content")?;
        std::fs::write(remote.path().join("same_time.txt"), b"same-content")?;
        std::fs::File::options()
            .write(true)
            .open(local.path().join("same_time.txt"))?
            .set_modified(t_same)?;
        std::fs::File::options()
            .write(true)
            .open(remote.path().join("same_time.txt"))?
            .set_modified(t_same)?;

        std::fs::write(local.path().join("diff_time.txt"), b"local-bytes!")?;
        std::fs::write(remote.path().join("diff_time.txt"), b"remot-bytes!")?;
        std::fs::File::options()
            .write(true)
            .open(local.path().join("diff_time.txt"))?
            .set_modified(t_same)?;
        std::fs::File::options()
            .write(true)
            .open(remote.path().join("diff_time.txt"))?
            .set_modified(t_other)?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve_old_peer(conn, root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "legacy".into(),
            false,
        );

        let cancel = AtomicBool::new(false);
        // Standard audit: `diff_time.txt` cannot be verified and must NOT be counted as identical.
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let audit = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::Standard,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(!audit.hash_supported);
        assert!(!audit.is_synced());
        assert_eq!(audit.percent(), 0);
        assert_eq!(audit.verified_files, 1);
        assert_eq!(audit.unverified_files, 1);
        assert!(cache.remote.is_empty());

        // Deep verify on old peer: zero files reported identical or deep_verified.
        let deep = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::DeepHash,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(!deep.hash_supported);
        assert!(!deep.deep_verified);
        assert!(!deep.is_synced());
        assert_eq!(deep.verified_files, 0);
        assert_eq!(deep.unverified_files, 2);

        // Merge on old peer does not mark unverified diff-time files as synced.
        let mut merge_report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Newer,
            },
            FolderCompareMode::Standard,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut merge_report,
            &mut |_| {},
        )
        .await?;
        assert!(!merge_report.audit.hash_supported);
        assert!(!merge_report.audit.is_synced());
        assert_eq!(merge_report.audit.unverified_files, 1);

        // Fast sync (names and sizes) works against old peers without calling `SyncOp::Hash`.
        peer.reset_hash_counts();
        let fast = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::NamesAndSizes,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(fast.is_synced());
        assert_eq!(fast.verified_files, 2);
        assert_eq!(fast.unverified_files, 0);
        assert_eq!(peer.hash_counts(), (0, 0));

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn fast_sync_names_and_sizes_skips_same_size_edits_with_zero_hashing() -> Result<()> {
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        let older = SystemTime::now() - Duration::from_secs(5400);

        // Same path, same type, same byte size, different timestamps AND different contents.
        std::fs::write(local.path().join("same_size.bin"), b"AAAA1111")?;
        std::fs::write(remote.path().join("same_size.bin"), b"ZZZZ9999")?;
        std::fs::File::options()
            .write(true)
            .open(remote.path().join("same_size.bin"))?
            .set_modified(older)?;

        // Different size, one-sided extras, and a numbered file that counts as an ordinary file.
        std::fs::write(local.path().join("diff_size.txt"), b"longer-local-copy")?;
        std::fs::write(remote.path().join("diff_size.txt"), b"short")?;
        std::fs::write(local.path().join("only_local.txt"), b"local-only")?;
        std::fs::write(remote.path().join("only_remote.txt"), b"remote-only")?;
        std::fs::write(local.path().join("same_size (1).bin"), b"AAAA1111")?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "desk".into(),
            false,
        );

        let cancel = AtomicBool::new(false);
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let audit = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::NamesAndSizes,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert_eq!(peer.hash_counts(), (0, 0));
        assert_eq!(audit.compare_mode, FolderCompareMode::NamesAndSizes);
        assert!(!audit.deep_verified);
        assert_eq!(audit.verified_files, 1);
        assert!(audit.content_mismatch.is_empty());
        assert_eq!(audit.size_mismatch, vec!["diff_size.txt"]);
        assert_eq!(
            audit.only_local,
            vec!["only_local.txt", "same_size (1).bin"]
        );
        assert_eq!(audit.only_remote, vec!["only_remote.txt"]);

        // Mirror local -> remote in Fast sync mode: single pass, zero comparison hashes, skips same_size.bin.
        peer.reset_list_counts();
        let mut report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MirrorLocalToRemote,
            FolderCompareMode::NamesAndSizes,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(peer.list_counts(), (1, 1));
        assert_eq!(peer.hash_counts(), (0, 0));
        assert!(report.failed.is_empty(), "failed: {:?}", report.failed);
        assert_eq!(report.copied_to_remote, 3);
        assert!(report.audit.is_synced(), "audit: {:?}", report.audit);
        assert_eq!(report.audit.percent(), 100);
        assert_eq!(report.audit.compare_mode, FolderCompareMode::NamesAndSizes);
        assert!(!report.audit.deep_verified);
        assert_eq!(
            std::fs::read(remote.path().join("same_size.bin"))?,
            b"ZZZZ9999",
            "Fast sync must skip copying same-path/type/size files even when contents differ"
        );
        assert_eq!(
            std::fs::read(remote.path().join("diff_size.txt"))?,
            b"longer-local-copy"
        );
        assert_eq!(
            std::fs::read(remote.path().join("only_local.txt"))?,
            b"local-only"
        );
        assert_eq!(
            std::fs::read(remote.path().join("same_size (1).bin"))?,
            b"AAAA1111"
        );
        assert!(!remote.path().join("only_remote.txt").exists());

        // Merge in Fast sync mode also skips same-size differing files with zero hashing and one listing pass.
        std::fs::write(remote.path().join("extra_from_remote.txt"), b"R2")?;
        peer.reset_list_counts();
        let mut merge_report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Local,
            },
            FolderCompareMode::NamesAndSizes,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut merge_report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(peer.list_counts(), (1, 1));
        assert_eq!(peer.hash_counts(), (0, 0));
        assert_eq!(merge_report.copied_to_local, 1);
        assert_eq!(merge_report.copied_to_remote, 0);
        assert!(merge_report.audit.is_synced());
        assert_eq!(merge_report.audit.percent(), 100);
        assert_eq!(
            std::fs::read(remote.path().join("same_size.bin"))?,
            b"ZZZZ9999"
        );
        assert_eq!(
            std::fs::read(local.path().join("extra_from_remote.txt"))?,
            b"R2"
        );

        // Explicit Deep verify still catches the same-size edit!
        let deep = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::DeepHash,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(deep.deep_verified);
        assert!(!deep.is_synced());
        assert_eq!(deep.content_mismatch, vec!["same_size.bin"]);

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn saved_baseline_resolves_single_side_edits_despite_clock_skew() -> Result<()> {
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        let store_dir = tempfile::tempdir()?;
        let store_path = store_dir.path().join("folder-sync-state.json");

        let base_time = SystemTime::now() - Duration::from_secs(3600);
        let older_clock = SystemTime::now() - Duration::from_secs(7200);
        let set_time = |path: &Path, t: SystemTime| -> Result<()> {
            std::fs::File::options()
                .write(true)
                .open(path)?
                .set_modified(t)?;
            Ok(())
        };

        std::fs::write(local.path().join("doc_a.txt"), b"v1-original")?;
        std::fs::write(remote.path().join("doc_a.txt"), b"v1-original")?;
        std::fs::write(local.path().join("doc_b.txt"), b"v1-original")?;
        std::fs::write(remote.path().join("doc_b.txt"), b"v1-original")?;
        for name in ["doc_a.txt", "doc_b.txt"] {
            set_time(&local.path().join(name), base_time)?;
            set_time(&remote.path().join(name), base_time)?;
        }

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "desk".into(),
            false,
        );

        // First sync records the baseline for both common files and persists it.
        let cancel = AtomicBool::new(false);
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let mut report1 = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Newer,
            },
            FolderCompareMode::NamesAndSizes,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut report1,
            &mut |_| {},
        )
        .await?;
        assert!(report1.audit.is_synced());
        assert_eq!(baseline.files.len(), 2);

        save_folder_baseline_to(&store_path, "Room-PC", local.path(), "D:\\Docs", &baseline)?;
        let mut loaded =
            load_folder_baseline_from(&store_path, "room-pc", local.path(), "D:\\Docs");
        assert_eq!(loaded.files.len(), 2);

        // Edit doc_a.txt on REMOTE only, with a clock 1 hour BEHIND local.
        std::fs::write(remote.path().join("doc_a.txt"), b"v2-edited-on-remote")?;
        set_time(&remote.path().join("doc_a.txt"), older_clock)?;

        // Edit doc_b.txt on LOCAL only, with a clock 1 hour BEHIND remote.
        std::fs::write(local.path().join("doc_b.txt"), b"v2-edited-on-local-side")?;
        set_time(&local.path().join("doc_b.txt"), older_clock)?;

        // Second sync uses the saved baseline to pick the edited side for both files!
        peer.reset_list_counts();
        let mut report2 = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Newer,
            },
            FolderCompareMode::NamesAndSizes,
            &BTreeSet::new(),
            &mut cache,
            &mut loaded,
            &cancel,
            &mut report2,
            &mut |_| {},
        )
        .await?;
        assert_eq!(peer.list_counts(), (1, 1));
        assert!(report2.audit.is_synced());
        assert_eq!(report2.copied_to_local, 1);
        assert_eq!(report2.copied_to_remote, 1);
        assert_eq!(
            std::fs::read(local.path().join("doc_a.txt"))?,
            b"v2-edited-on-remote"
        );
        assert_eq!(
            std::fs::read(remote.path().join("doc_b.txt"))?,
            b"v2-edited-on-local-side"
        );

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn merge_cancel_stops_before_remaining_files_and_marks_cancelled() -> Result<()> {
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        for i in 0..20 {
            std::fs::write(
                local.path().join(format!("file_{i:02}.txt")),
                format!("data-{i}"),
            )?;
        }

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "desk".into(),
            false,
        );

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_on_progress = cancel.clone();
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let mut report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Newer,
            },
            FolderCompareMode::NamesAndSizes,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut report,
            &mut move |progress| {
                if progress.done >= 1 {
                    cancel_on_progress.store(true, Ordering::Relaxed);
                }
            },
        )
        .await?;

        assert!(report.cancelled);
        assert!(report.audit.cancelled);
        assert!(!report.audit.is_synced());
        assert!(report.audit.percent() < 100);
        assert!(
            report.copied_to_remote > 0 && report.copied_to_remote < 20,
            "expected partial progress before stopping, got {}",
            report.copied_to_remote
        );
        assert_eq!(baseline.files.len(), report.copied_to_remote);

        conn.close(0u32.into(), b"done");
        Ok(())
    }
}
