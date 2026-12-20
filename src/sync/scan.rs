//! Local directory scanning, exclude matching, path safety, and diff planning.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};

use crate::transfer;

use super::MAX_PATH;

/// A file or folder in a listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Meta {
    pub dir: bool,
    pub bytes: u64,
    /// Milliseconds since 1970.
    pub modified: i64,
}

impl Meta {
    pub(super) const DIR: Meta = Meta {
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
    pub(super) stamps: BTreeMap<String, [u8; 16]>,
    /// Some folders couldn't be read, so deleting by this listing is unsafe.
    pub incomplete: bool,
}

/// Snapshot of a regular file's size, exact modification timestamp, and
/// optional OS-level identity stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileFingerprint {
    pub(super) bytes: u64,
    pub(super) modified: i64,
    pub(super) stamp: Option<[u8; 16]>,
}

impl Scan {
    pub(super) fn fingerprint(&self, path: &str, meta: Meta) -> FileFingerprint {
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
pub(super) fn file_stamp(meta: &std::fs::Metadata) -> [u8; 16] {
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

pub(super) fn fingerprint_from_meta(meta: &std::fs::Metadata) -> FileFingerprint {
    FileFingerprint {
        bytes: meta.len(),
        modified: meta.modified().map(millis).unwrap_or(0),
        stamp: Some(file_stamp(meta)),
    }
}

// ---------------------------------------------------------------------------
// Paths, names and times

/// Whether `name` is one folder or file name that is safe to create here.
pub(super) fn valid_name(name: &str) -> bool {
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
pub(super) fn is_valid_windows_name(name: &str) -> bool {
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
    !transfer::is_windows_device_name(name)
}

/// `rel`, a path from a listing, under `root`. Refuses anything that could
/// leave `root`.
pub(super) fn rel_path(root: &Path, rel: &str) -> Result<PathBuf> {
    ensure!(!rel.is_empty(), "empty path");
    let mut path = root.to_path_buf();
    for name in rel.split('/') {
        ensure!(valid_name(name), "`{rel}` is not a valid name here");
        path.push(name);
    }
    Ok(path)
}

/// Refuses `path` when it, or a folder between `root` and it, is a link,
/// which could lead outside `root`.
pub(super) fn check_no_links(root: &Path, path: &Path) -> Result<()> {
    if path != root && std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!(
            "{} is a link, and sync doesn't follow links",
            path.display()
        );
    }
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
pub(super) async fn make_parents(root: &Path, path: &Path) -> Result<PathBuf> {
    let parent = path.parent().context("no parent folder")?.to_path_buf();
    check_no_links(root, path)?;
    tokio::fs::create_dir_all(&parent)
        .await
        .with_context(|| format!("could not create {}", parent.display()))?;
    check_no_links(root, path)?;
    Ok(parent)
}

pub(super) fn is_part_file(name: &str) -> bool {
    name.starts_with(transfer::PART_PREFIX)
        && (name.ends_with(".part") || name.ends_with(".resume"))
}

/// Whether a file or folder called `name` is left out of a sync: it matches
/// one of `exclude`, or is an unfinished transfer.
pub(super) fn excluded(name: &str, exclude: &[String]) -> bool {
    is_part_file(name) || exclude.iter().any(|p| glob(p, name))
}

/// Matches `name` against `pattern`, where `*` stands for any run of
/// characters and `?` for one.
pub(super) fn glob(pattern: &str, name: &str) -> bool {
    if pattern.is_ascii() && name.is_ascii() {
        let (p, n) = (pattern.as_bytes(), name.as_bytes());
        let (mut pi, mut ni) = (0, 0);
        let mut star: Option<(usize, usize)> = None;
        while ni < n.len() {
            if pi < p.len() && (p[pi] == b'?' || p[pi] == n[ni]) {
                pi += 1;
                ni += 1;
            } else if pi < p.len() && p[pi] == b'*' {
                star = Some((pi, ni));
                pi += 1;
            } else if let Some((sp, sn)) = star {
                star = Some((sp, sn + 1));
                pi = sp + 1;
                ni = sn + 1;
            } else {
                return false;
            }
        }
        return p[pi..].iter().all(|&c| c == b'*');
    }
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < name.len() {
        let nc = name[ni..].chars().next().unwrap();
        if let Some(pc) = pattern[pi..].chars().next() {
            if pc == '?' || pc == nc {
                pi += pc.len_utf8();
                ni += nc.len_utf8();
                continue;
            } else if pc == '*' {
                star = Some((pi, ni));
                pi += 1;
                continue;
            }
        }
        if let Some((sp, sn)) = star {
            let next_sn = sn + name[sn..].chars().next().unwrap().len_utf8();
            star = Some((sp, next_sn));
            pi = sp + 1;
            ni = next_sn;
        } else {
            return false;
        }
    }
    pattern[pi..].bytes().all(|b| b == b'*')
}

pub(super) fn millis(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

pub(super) fn time(ms: i64) -> SystemTime {
    if ms >= 0 {
        UNIX_EPOCH + Duration::from_millis(ms as u64)
    } else {
        UNIX_EPOCH - Duration::from_millis(ms.unsigned_abs())
    }
}

/// Whether two modification times are the same file version. Some drives
/// keep whole seconds (HFS+) or even seconds (FAT), so a time in whole
/// seconds matches anything within two seconds of it.
pub(super) fn same_time(a: i64, b: i64) -> bool {
    let coarse = a.rem_euclid(1000) == 0 || b.rem_euclid(1000) == 0;
    a == b || (coarse && a.abs_diff(b) < 2000)
}

/// Lists everything under `root`, leaving out links, unusual files and
/// names in `exclude`. A missing `root` lists as empty when `missing_ok`.
pub fn scan(root: &Path, exclude: &[String], missing_ok: bool) -> Result<Scan> {
    scan_inner(root, exclude, missing_ok, true)
}

/// Lists entries without computing per-file cryptographic metadata stamps, for
/// callers (such as `--watch` change polling) that only compare `entries`.
pub(super) fn scan_entries(root: &Path, exclude: &[String], missing_ok: bool) -> Result<Scan> {
    scan_inner(root, exclude, missing_ok, false)
}

fn scan_inner(
    root: &Path,
    exclude: &[String],
    missing_ok: bool,
    with_stamps: bool,
) -> Result<Scan> {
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
                if with_stamps {
                    scan.stamps.insert(rel.clone(), file_stamp(&meta));
                }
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
