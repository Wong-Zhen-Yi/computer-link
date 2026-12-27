//! Sending files to a host.
//!
//! Each file travels on its own bidirectional stream: the sender writes an
//! `Upload` header, negotiates resume and compression when supported, and
//! sends the file content. The host answers with `UploadReply` once saved.
//! Streams arrive either on a desktop session's connection (files dropped on
//! the session window) or on a connection opened with `Request::Files`,
//! `FilesTo` or, over the LAN, `LanFiles` (`cl send`, the launcher). Both
//! follow the LAN or Tailscale path the connection took. A `FilesTo` or
//! `LanFiles` connection may name the folder on the host to save into.
//!
//! Large files: the host reserves the space before the first byte, flushes to
//! disk every `CHECKPOINT` bytes, and keeps an interrupted file's part, so a
//! sender that reconnects (`Target::send` does by itself) continues where the
//! host's copy ends instead of starting over.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::lan::Route;
use crate::net::Traffic;
use crate::proto::{
    self, FileDigest, FileFeatures, FolderDates, FolderFiles, FolderList, MultipathFeatures,
    RemoteFile, Reply, Request, Upload, UploadMultipath, UploadReply, UploadResume,
};
use crate::settings::Settings;
use crate::{client, net};

pub(crate) const CHUNK: usize = 256 * 1024;
/// Buffer size for uncompressed raw streams and local SHA-256 hashing (1 MiB).
/// Raw streams have no wire chunk framing, so larger buffers cut syscalls and
/// tokio blocking overhead 4x while staying wire-compatible with older hosts.
pub(crate) const RAW_CHUNK: usize = 1024 * 1024;
/// Minimum file size to stripe across multiple simultaneous LAN paths.
/// Smaller files finish quickly on one path without extra lane overhead.
pub(crate) const MULTIPATH_MIN_BYTES: u64 = 4 * 1024 * 1024;
/// Work-stealing block size for striped multi-path uploads (4 x `CHUNK`).
const STRIPE_BLOCK: usize = 4 * CHUNK;
const COMPRESSED_CHUNK: u32 = 1 << 31;

/// Returns `false` for file types that are already compressed (video, audio,
/// images, archives, etc.), avoiding wasted CPU DEFLATE work that caps LAN
/// transfer speeds without shrinking the data.
pub(crate) fn should_compress(name: &str) -> bool {
    let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) else {
        return true;
    };
    !matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4"
            | "mkv"
            | "mov"
            | "avi"
            | "wmv"
            | "webm"
            | "flv"
            | "m4v"
            | "mpg"
            | "mpeg"
            | "ts"
            | "m2ts"
            | "vob"
            | "3gp"
            | "mp3"
            | "aac"
            | "ogg"
            | "opus"
            | "flac"
            | "m4a"
            | "wma"
            | "jpg"
            | "jpeg"
            | "png"
            | "webp"
            | "gif"
            | "heic"
            | "heif"
            | "avif"
            | "jxl"
            | "zip"
            | "cbz"
            | "cbr"
            | "rar"
            | "7z"
            | "gz"
            | "tgz"
            | "xz"
            | "zst"
            | "bz2"
            | "lz4"
            | "deb"
            | "rpm"
            | "apk"
            | "ipa"
            | "jar"
            | "dmg"
            | "pkg"
            | "msi"
            | "cab"
            | "iso"
            | "pdf"
            | "docx"
            | "xlsx"
            | "pptx"
            | "epub"
    )
}
/// How long either side waits for the other to make progress.
pub(crate) const STALL: Duration = Duration::from_secs(30);
/// How long to wait for the other side when it may first have to hash `bytes`
/// of a file, on top of `base`. A lost connection ends the wait much sooner.
fn hash_wait(base: Duration, bytes: u64) -> Duration {
    // As slow as a disk or network share is expected to read.
    const SLOWEST: u64 = 5 * 1024 * 1024;
    base + Duration::from_secs((bytes / SLOWEST).min(3600))
}
const PROGRESS_EVERY: Duration = Duration::from_secs(1);
/// Minimum interval between updating the host's live transfer snapshot.
const TRACKER_UPDATE_EVERY: Duration = Duration::from_millis(250);

/// Which way a host-side file transfer is moving relative to this computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    /// Another computer is sending files to this computer.
    Incoming,
    /// Another computer is downloading files from this computer.
    Outgoing,
}

/// Live progress for one file transfer currently running on this computer's host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTransfer {
    pub id: u64,
    pub direction: Direction,
    /// The other computer's name.
    pub peer: String,
    /// File currently being transferred.
    pub file: String,
    /// Folder on this computer (destination for Incoming, source for Outgoing).
    pub folder: String,
    /// Bytes transferred so far.
    pub done: u64,
    /// Total file size in bytes.
    pub total: u64,
    /// Smoothed transfer speed in bytes/second (0 before the first measurement).
    pub bytes_per_sec: u64,
    /// Estimated seconds remaining, when a rate is known.
    pub eta_secs: Option<u64>,
}

static LIVE_TRANSFERS: Mutex<Vec<ActiveTransfer>> = Mutex::new(Vec::new());
static NEXT_TRANSFER_ID: AtomicU64 = AtomicU64::new(1);
/// Optional transfer speed cap in bytes per second (`0` = unlimited).
static SPEED_LIMIT_BPS: AtomicU64 = AtomicU64::new(0);

/// Sets the process-wide file-transfer speed limit in bytes per second.
/// `None` or `Some(0)` removes the limit (unlimited).
pub fn set_speed_limit_bytes_per_sec(bytes_per_sec: Option<u64>) {
    SPEED_LIMIT_BPS.store(bytes_per_sec.unwrap_or(0), Ordering::Relaxed);
}

/// Returns the active file-transfer speed limit in bytes per second, or `None`
/// when transfers run unlimited.
pub fn speed_limit_bytes_per_sec() -> Option<u64> {
    match SPEED_LIMIT_BPS.load(Ordering::Relaxed) {
        0 => None,
        n => Some(n),
    }
}

/// Converts a user-supplied MB/s limit (matching `size()`'s 1024-based MB) into
/// bytes per second. `0.0` means unlimited (`Ok(None)`).
pub fn parse_speed_limit_mbps(mbps: f64) -> Result<Option<u64>> {
    ensure!(
        mbps.is_finite() && mbps >= 0.0,
        "speed limit must be a non-negative number of MB/s"
    );
    if mbps == 0.0 {
        return Ok(None);
    }
    let bps = (mbps * (1024.0 * 1024.0)).round();
    ensure!(bps <= u64::MAX as f64, "speed limit is too large");
    Ok(Some((bps as u64).max(1)))
}

/// Async pacer that enforces `SPEED_LIMIT_BPS` when non-zero and is a no-op
/// when transfers are unlimited.
pub(crate) struct RateLimiter {
    limit_bps: u64,
    start: Instant,
    transferred: u64,
}

impl RateLimiter {
    pub(crate) fn from_global() -> Self {
        Self::new(SPEED_LIMIT_BPS.load(Ordering::Relaxed))
    }

    pub(crate) fn new(limit_bps: u64) -> Self {
        Self {
            limit_bps,
            start: Instant::now(),
            transferred: 0,
        }
    }

    /// Preferred raw chunk size so progress updates stay responsive even at low
    /// speed limits. Compressed streams keep `CHUNK` to match framing.
    pub(crate) fn raw_chunk_size(&self, default: usize) -> usize {
        if self.limit_bps == 0 {
            return default;
        }
        (self.limit_bps / 8).clamp(16 * 1024, default as u64) as usize
    }

    /// Waits if needed so the average transfer rate since `start` stays at or
    /// below `limit_bps`.
    pub(crate) async fn pace(&mut self, bytes: u64) {
        if self.limit_bps == 0 || bytes == 0 {
            return;
        }
        self.transferred = self.transferred.saturating_add(bytes);
        let expected = Duration::from_secs_f64(self.transferred as f64 / self.limit_bps as f64);
        let elapsed = self.start.elapsed();
        if let Some(wait) = expected.checked_sub(elapsed)
            && wait >= Duration::from_millis(2)
        {
            tokio::time::sleep(wait).await;
        }
    }
}

fn live_transfers() -> std::sync::MutexGuard<'static, Vec<ActiveTransfer>> {
    LIVE_TRANSFERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Snapshot of file transfers currently running on this computer's host.
pub fn active_transfers() -> Vec<ActiveTransfer> {
    live_transfers().clone()
}

/// Tracks one active host-side file transfer, updating `LIVE_TRANSFERS` and
/// logging periodic progress with ETA until dropped.
pub(crate) struct TransferTracker {
    id: u64,
    direction: Direction,
    peer: String,
    file: String,
    folder: String,
    total: u64,
    last_update: (Instant, u64),
    last_log: (Instant, u64),
    rate_ema: f64,
}

impl TransferTracker {
    pub(crate) fn start(
        direction: Direction,
        peer: &str,
        file: &str,
        folder: &str,
        done: u64,
        total: u64,
    ) -> Self {
        let id = NEXT_TRANSFER_ID.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        live_transfers().push(ActiveTransfer {
            id,
            direction,
            peer: peer.to_owned(),
            file: file.to_owned(),
            folder: folder.to_owned(),
            done,
            total,
            bytes_per_sec: 0,
            eta_secs: None,
        });
        Self {
            id,
            direction,
            peer: peer.to_owned(),
            file: file.to_owned(),
            folder: folder.to_owned(),
            total,
            last_update: (now, done),
            last_log: (now, done),
            rate_ema: 0.0,
        }
    }

    pub(crate) fn update(&mut self, done: u64) {
        let elapsed = self.last_update.0.elapsed();
        if elapsed >= TRACKER_UPDATE_EVERY || done >= self.total {
            let secs = elapsed.as_secs_f64();
            if secs > 0.0 {
                let inst = done.saturating_sub(self.last_update.1) as f64 / secs;
                self.rate_ema = smooth_rate(self.rate_ema, inst);
            }
            self.last_update = (Instant::now(), done);
            let eta_secs = estimate_eta_secs(self.total.saturating_sub(done), self.rate_ema);
            let mut list = live_transfers();
            if let Some(entry) = list.iter_mut().find(|t| t.id == self.id) {
                entry.done = done;
                entry.bytes_per_sec = self.rate_ema as u64;
                entry.eta_secs = eta_secs;
            }
        }
        let log_elapsed = self.last_log.0.elapsed();
        if log_elapsed >= PROGRESS_EVERY && done < self.total && self.total > 0 {
            let rate = if self.rate_ema >= 1.0 {
                self.rate_ema
            } else {
                done.saturating_sub(self.last_log.1) as f64 / log_elapsed.as_secs_f64()
            };
            self.last_log = (Instant::now(), done);
            let pct = (done * 100 / self.total).min(100) as u8;
            let eta_secs = estimate_eta_secs(self.total.saturating_sub(done), rate);
            let eta = time_left(self.total - done, rate);
            crate::events::emit(&crate::events::ChildEvent::HostTransferProgress {
                direction: self.direction,
                peer: self.peer.clone(),
                file: self.file.clone(),
                folder: self.folder.clone(),
                percent: pct,
                done_bytes: done,
                total_bytes: self.total,
                speed_bytes_per_sec: rate as u64,
                eta_secs,
            });
            match self.direction {
                Direction::Incoming => log::info!(
                    "receiving {} from {} into {}: {}%, {} of {}, {}/s{}",
                    self.file,
                    self.peer,
                    self.folder,
                    pct,
                    size(done),
                    size(self.total),
                    size(rate as u64),
                    eta
                ),
                Direction::Outgoing => log::info!(
                    "sending {} to {} from {}: {}%, {} of {}, {}/s{}",
                    self.file,
                    self.peer,
                    self.folder,
                    pct,
                    size(done),
                    size(self.total),
                    size(rate as u64),
                    eta
                ),
            }
        }
    }
}

impl Drop for TransferTracker {
    fn drop(&mut self) {
        live_transfers().retain(|t| t.id != self.id);
        crate::events::emit(&crate::events::ChildEvent::HostTransferEnded {
            direction: self.direction,
            peer: self.peer.clone(),
            file: self.file.clone(),
        });
    }
}

fn smooth_rate(previous: f64, current: f64) -> f64 {
    if previous <= 0.0 {
        current
    } else {
        0.35 * current + 0.65 * previous
    }
}

fn estimate_eta_secs(remaining_bytes: u64, rate: f64) -> Option<u64> {
    if remaining_bytes == 0 || rate < 1.0 {
        return None;
    }
    Some((remaining_bytes as f64 / rate).ceil() as u64)
}

/// Shared progress tracker for an entire folder transfer (push or pull),
/// aggregating bytes across parallel file streams so logs and the launcher UI
/// show overall folder progress (0%..100%) and ETA for the whole folder rather
/// than each individual file.
#[derive(Clone)]
pub(crate) struct FolderProgress {
    inner: std::sync::Arc<Mutex<FolderProgressInner>>,
}

/// The latest file sampled by the folder's progress reporter, and the file count
/// for the current pass. The byte progress and ETA are still for the whole pass.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct FolderActivity {
    pub file: Option<String>,
    pub done_files: usize,
    pub total_files: usize,
}

struct FolderProgressInner {
    name: String,
    verb: &'static str,
    done_bytes: u64,
    total_bytes: u64,
    done_files: usize,
    total_files: usize,
    started: Instant,
    last_log: Instant,
    last_logged_bytes: u64,
    rate_ema: f64,
    current_file: Option<String>,
}

impl FolderProgress {
    pub(crate) fn start(
        name: String,
        verb: &'static str,
        total_bytes: u64,
        total_files: usize,
    ) -> Self {
        let now = Instant::now();
        let pull = verb == "receiving";
        if total_bytes > 0 {
            let summary = format!("{verb} {name}: 0%, 0 B of {}", size(total_bytes));
            log::info!("{summary}");
            crate::events::emit(&crate::events::ChildEvent::TransferProgress {
                pull,
                file: name.clone(),
                percent: 0,
                done_bytes: 0,
                total_bytes,
                speed_bytes_per_sec: 0,
                eta_secs: None,
                summary,
            });
        } else if total_files > 0 {
            let summary = format!("{verb} {name}: 0%, 0 of {total_files} files");
            log::info!("{summary}");
            crate::events::emit(&crate::events::ChildEvent::TransferProgress {
                pull,
                file: name.clone(),
                percent: 0,
                done_bytes: 0,
                total_bytes: 0,
                speed_bytes_per_sec: 0,
                eta_secs: None,
                summary,
            });
        }
        crate::events::emit(&crate::events::ChildEvent::FolderActivity(FolderActivity {
            file: None,
            done_files: 0,
            total_files,
        }));
        Self {
            inner: std::sync::Arc::new(Mutex::new(FolderProgressInner {
                name,
                verb,
                done_bytes: 0,
                total_bytes,
                done_files: 0,
                total_files,
                started: now,
                last_log: now,
                last_logged_bytes: 0,
                rate_ema: 0.0,
                current_file: None,
            })),
        }
    }

    pub(crate) fn adjust_total(&self, planned: u64, actual: u64) {
        if planned == actual {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.total_bytes = inner
            .total_bytes
            .saturating_sub(planned)
            .saturating_add(actual);
    }

    /// Counts already-transferred resumed bytes toward folder completion
    /// without inflating the measured transfer speed.
    pub(crate) fn add_resumed(&self, offset: u64) {
        if offset == 0 {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.done_bytes = inner.done_bytes.saturating_add(offset);
        inner.last_logged_bytes = inner.last_logged_bytes.saturating_add(offset);
    }

    pub(crate) fn add_bytes(&self, count: u64, file: &str) {
        if count == 0 {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.done_bytes = inner.done_bytes.saturating_add(count);
        let progress = inner.maybe_format_progress();
        if let Some(line) = &progress {
            log::info!("{line}");
        }
        if progress.is_some() || inner.current_file.is_none() {
            inner.current_file = Some(file.to_owned());
            inner.log_activity();
        }
    }

    pub(crate) fn finish_file(&self, file: &str, confirmed: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.done_files += usize::from(confirmed);
        let was_current = inner.current_file.as_deref() == Some(file);
        if was_current {
            inner.current_file = None;
        }
        let progress = inner.maybe_format_progress();
        if let Some(line) = &progress {
            log::info!("{line}");
        }
        if was_current || progress.is_some() {
            inner.log_activity();
        }
    }

    pub(crate) fn finish(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.done_files == inner.total_files
            && let Some(line) = inner.format_complete()
        {
            log::info!("{line}");
        }
        inner.current_file = None;
        inner.log_activity();
    }
}

impl FolderProgressInner {
    fn log_activity(&self) {
        crate::events::emit(&crate::events::ChildEvent::FolderActivity(FolderActivity {
            file: self.current_file.clone(),
            done_files: self.done_files,
            total_files: self.total_files,
        }));
    }

    fn maybe_format_progress(&mut self) -> Option<String> {
        let elapsed = self.last_log.elapsed();
        if elapsed < PROGRESS_EVERY {
            return None;
        }
        if self.total_bytes > 0 {
            let done = self.done_bytes.min(self.total_bytes);
            if done >= self.total_bytes {
                return None;
            }
            let inst = done.saturating_sub(self.last_logged_bytes) as f64 / elapsed.as_secs_f64();
            self.rate_ema = smooth_rate(self.rate_ema, inst);
            self.last_log = Instant::now();
            self.last_logged_bytes = done;
            let pct = (done.saturating_mul(100) / self.total_bytes).min(100) as u8;
            let eta_secs = estimate_eta_secs(self.total_bytes - done, self.rate_ema);
            let summary = format!(
                "{} {}: {pct}%, {} of {}, {}/s{}",
                self.verb,
                self.name,
                size(done),
                size(self.total_bytes),
                size(self.rate_ema as u64),
                time_left(self.total_bytes - done, self.rate_ema),
            );
            crate::events::emit(&crate::events::ChildEvent::TransferProgress {
                pull: self.verb == "receiving",
                file: self.name.clone(),
                percent: pct,
                done_bytes: done,
                total_bytes: self.total_bytes,
                speed_bytes_per_sec: self.rate_ema as u64,
                eta_secs,
                summary: summary.clone(),
            });
            Some(summary)
        } else if self.total_files > 0 && self.done_files < self.total_files {
            self.last_log = Instant::now();
            let pct = (self.done_files.saturating_mul(100) / self.total_files).min(100) as u8;
            let summary = format!(
                "{} {}: {pct}%, {} of {} files",
                self.verb, self.name, self.done_files, self.total_files,
            );
            crate::events::emit(&crate::events::ChildEvent::TransferProgress {
                pull: self.verb == "receiving",
                file: self.name.clone(),
                percent: pct,
                done_bytes: 0,
                total_bytes: 0,
                speed_bytes_per_sec: 0,
                eta_secs: None,
                summary: summary.clone(),
            });
            Some(summary)
        } else {
            None
        }
    }

    fn format_complete(&self) -> Option<String> {
        if self.total_bytes > 0 {
            let total = self.total_bytes;
            let rate = if self.rate_ema >= 1.0 {
                self.rate_ema
            } else {
                let secs = self.started.elapsed().as_secs_f64();
                if secs > 0.0 {
                    self.done_bytes as f64 / secs
                } else {
                    0.0
                }
            };
            let rate_suffix = if rate >= 1.0 {
                format!(", {}/s", size(rate as u64))
            } else {
                String::new()
            };
            Some(format!(
                "{} {}: 100%, {} of {}{}",
                self.verb,
                self.name,
                size(total),
                size(total),
                rate_suffix,
            ))
        } else if self.total_files > 0 {
            Some(format!(
                "{} {}: 100%, {} of {} files",
                self.verb, self.name, self.total_files, self.total_files,
            ))
        } else {
            None
        }
    }
}

/// Where this computer saves files sent to it: the folder chosen in the
/// launcher, or Downloads. Read for every file, so changes apply at once.
pub fn folder() -> Result<PathBuf> {
    match Settings::read()?.received {
        Some(dir) => {
            // Don't recreate a chosen folder, which may be on a missing drive.
            // Symlink inboxes are allowed here: users redirect Downloads onto
            // external disks. Remote path names still go through `resolve_in`,
            // which refuses a leaf symlink.
            ensure!(
                dir.is_dir(),
                "the folder for received files, {}, is unavailable",
                dir.display()
            );
            Ok(dir)
        }
        None => downloads(),
    }
}

pub(crate) fn home() -> Result<PathBuf> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    Ok(PathBuf::from(
        home.context("could not find the home folder")?,
    ))
}

/// This computer's Downloads folder.
pub fn downloads() -> Result<PathBuf> {
    let home = home()?;
    #[cfg(target_os = "linux")]
    if let Some(dir) = xdg_download_dir(&home) {
        return Ok(dir);
    }
    Ok(home.join("Downloads"))
}

/// Reads `XDG_DOWNLOAD_DIR` from `user-dirs.dirs`, as `xdg-user-dir` does.
#[cfg(target_os = "linux")]
fn xdg_download_dir(home: &Path) -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let text = std::fs::read_to_string(config.join("user-dirs.dirs")).ok()?;
    parse_user_dirs(&text, home)
}

#[cfg(target_os = "linux")]
fn parse_user_dirs(text: &str, home: &Path) -> Option<PathBuf> {
    let value = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("XDG_DOWNLOAD_DIR="))
        .next_back()?
        .trim()
        .strip_prefix('"')?
        .strip_suffix('"')?;
    let dir = match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(value),
    };
    // Pointing a user directory at $HOME means it is disabled.
    (dir.is_absolute() && dir != home).then_some(dir)
}

/// Turns a folder another device named into an existing folder here. `~`
/// and relative paths start at the home folder. Absolute paths are accepted
/// as they are, so the folder can be anywhere this user can write, outside
/// the home folder too. Nothing is created.
pub fn chosen_folder(path: &str) -> Result<PathBuf> {
    resolve_in(&home()?, path)
}

pub(crate) fn resolve_in(home: &Path, path: &str) -> Result<PathBuf> {
    let path = path.trim();
    // A viewer on another OS may send `/`, which would leave mixed separators
    // such as `C:\Users\me\Work/` in Windows paths and errors.
    let path = if cfg!(windows) {
        path.replace('/', "\\")
    } else {
        path.to_owned()
    };
    let path = path.as_str();
    let dir = match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            home.join(rest.trim_start_matches(['/', '\\']))
        }
        _ => {
            #[cfg(windows)]
            {
                // A bare Windows drive like `D:` is drive-relative unless given a root slash.
                let bytes = path.as_bytes();
                if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                    PathBuf::from(format!("{path}\\"))
                } else {
                    home.join(path)
                }
            }
            #[cfg(not(windows))]
            {
                home.join(path)
            }
        }
    };
    // Refuse a symlink destination so FilesTo / folder picks cannot be
    // redirected through a planted link. `canonicalize` would otherwise
    // follow it and write into the target.
    let meta = std::fs::symlink_metadata(&dir)
        .with_context(|| format!("there is no folder {}", dir.display()))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "{} is a link, and file transfers don't follow links",
        dir.display()
    );
    ensure!(meta.is_dir(), "there is no folder {}", dir.display());
    #[cfg(unix)]
    let before = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    let resolved = dir
        .canonicalize()
        .with_context(|| format!("cannot open {}", dir.display()))?;
    // Re-check after canonicalize: a leaf symlink planted in the gap would
    // make canonicalize return a different directory.
    let again = std::fs::symlink_metadata(&dir)
        .with_context(|| format!("cannot open {}", dir.display()))?;
    ensure!(
        !again.file_type().is_symlink() && again.is_dir(),
        "{} is a link, and file transfers don't follow links",
        dir.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let resolved_meta = std::fs::symlink_metadata(&resolved)
            .with_context(|| format!("cannot open {}", dir.display()))?;
        ensure!(
            (again.dev(), again.ino()) == before
                && (resolved_meta.dev(), resolved_meta.ino()) == before,
            "cannot open {}",
            dir.display()
        );
    }
    Ok(simplify(resolved))
}

/// Drops the `\\?\` prefix `canonicalize` adds on Windows, where it is safe.
pub(crate) fn simplify(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(plain) = path.to_str().and_then(|p| p.strip_prefix(r"\\?\"))
        && !plain.starts_with("UNC\\")
    {
        return PathBuf::from(plain);
    }
    path
}

/// Mounted drives and volumes on this computer, for switching drives in the
/// file browser.
pub(crate) fn mounted_drives() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        // SAFETY: `GetLogicalDrives` takes no arguments and returns a bitmask
        // of present drive letters (bit 0 = A:, ..., bit 25 = Z:).
        let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
        (0..26u32)
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| PathBuf::from(format!("{}:\\", (b'A' + i as u8) as char)))
            .filter(|root| root.is_dir())
            .collect()
    }
    #[cfg(target_os = "macos")]
    {
        let mut drives = vec![PathBuf::from("/")];
        if let Ok(entries) = std::fs::read_dir("/Volumes") {
            let mut extra: Vec<PathBuf> = entries
                .filter_map(|e| e.ok())
                .filter_map(|e| {
                    let name = e.file_name().into_string().ok()?;
                    if name.starts_with('.') {
                        return None;
                    }
                    let path = e.path();
                    if !path.is_dir() {
                        return None;
                    }
                    // Skip the symlink macOS places in `/Volumes` for the boot volume `/`.
                    if std::fs::canonicalize(&path).ok().as_deref() == Some(Path::new("/")) {
                        return None;
                    }
                    Some(path)
                })
                .collect();
            extra.sort_by_key(|p| p.to_string_lossy().to_lowercase());
            drives.extend(extra);
        }
        drives
    }
    #[cfg(target_os = "linux")]
    {
        let mut drives = vec![PathBuf::from("/")];
        let mounts = std::fs::read_to_string("/proc/self/mounts")
            .or_else(|_| std::fs::read_to_string("/proc/mounts"));
        if let Ok(text) = mounts {
            for mount in parse_proc_mounts(&text) {
                if mount.is_dir() && !drives.contains(&mount) {
                    drives.push(mount);
                }
            }
        }
        drives
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        vec![PathBuf::from("/")]
    }
}

#[cfg(target_os = "linux")]
fn parse_proc_mounts(text: &str) -> Vec<PathBuf> {
    let mut mounts = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(_source) = parts.next() else {
            continue;
        };
        let Some(raw_point) = parts.next() else {
            continue;
        };
        let Some(fs_type) = parts.next() else {
            continue;
        };
        if is_virtual_fs(fs_type) {
            continue;
        }
        let point = unescape_mount_field(raw_point);
        if is_user_mount_point(&point) {
            let path = PathBuf::from(point);
            if !mounts.contains(&path) {
                mounts.push(path);
            }
        }
    }
    mounts.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    mounts
}

#[cfg(target_os = "linux")]
fn is_virtual_fs(fs_type: &str) -> bool {
    matches!(
        fs_type,
        "proc"
            | "sysfs"
            | "tmpfs"
            | "devtmpfs"
            | "devpts"
            | "cgroup"
            | "cgroup2"
            | "pstore"
            | "securityfs"
            | "debugfs"
            | "tracefs"
            | "configfs"
            | "fusectl"
            | "mqueue"
            | "hugetlbfs"
            | "autofs"
            | "rpc_pipefs"
            | "overlay"
            | "squashfs"
            | "nsfs"
            | "efivarfs"
            | "bpf"
            | "ramfs"
            | "binfmt_misc"
            | "fuse.portal"
            | "fuse.gvfsd-fuse"
            | "fuse.snapfuse"
    )
}

#[cfg(target_os = "linux")]
fn is_user_mount_point(point: &str) -> bool {
    if !point.starts_with('/') || point == "/" {
        return false;
    }
    if point.starts_with("/media/")
        || point.starts_with("/run/media/")
        || point.starts_with("/mnt/")
    {
        return true;
    }
    const SYSTEM: &[&str] = &[
        "/boot", "/efi", "/dev", "/proc", "/sys", "/run", "/tmp", "/var", "/usr", "/lib", "/lib64",
        "/etc", "/opt", "/snap", "/nix", "/home", "/root",
    ];
    !SYSTEM
        .iter()
        .any(|prefix| point == *prefix || point.starts_with(&format!("{prefix}/")))
}

#[cfg(target_os = "linux")]
fn unescape_mount_field(field: &str) -> String {
    let mut out = Vec::with_capacity(field.len());
    let bytes = field.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let oct =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(oct);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What `std::fs::metadata` says about an entry of a listed folder. It follows
/// links, so linked folders and files are listed too.
///
/// On Windows that opens every entry, which takes seconds in a large folder, so
/// this uses what the listing already returned where that gives the same
/// answer. The exceptions are:
/// - reparse points: links, and also cloud files and app aliases
/// - folders: their date there doesn't change when something is added inside
/// - empty files: Windows updates a folder's copy of a size when the file is
///   closed, so a file still being written for the first time looks empty
/// - names Windows changes when opening them by path, which can't be opened
///
/// The size and date can still be old for a file that is open and growing, or
/// was changed through another hard link, until something opens it here.
fn listed_metadata(entry: &std::fs::DirEntry, name: &str) -> std::io::Result<std::fs::Metadata> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        let meta = entry.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && meta.is_file()
            && meta.len() > 0
            && !name.ends_with(['.', ' '])
            && !is_windows_device_name(name)
        {
            return Ok(meta);
        }
    }
    #[cfg(not(windows))]
    let _ = name;
    std::fs::metadata(entry.path())
}

/// Most folder names one `FolderList` carries, so it fits in one message.
const MAX_LISTED: usize = 48 * 1024;

/// The folders and files inside `path` (the home folder when unset), for
/// browsing a host's files. Hidden entries and unfinished transfer parts are
/// left out.
pub(crate) type DirectoryListing = (FolderList, FolderFiles, FolderDates);

pub(crate) fn list_dir(path: Option<&str>) -> Result<DirectoryListing> {
    let home = home()?;
    let dir = match path.map(str::trim).filter(|p| !p.is_empty()) {
        Some(path) => resolve_in(&home, path)?,
        None => simplify(home.canonicalize().unwrap_or_else(|_| home.clone())),
    };
    let mut folders = Vec::new();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&dir)
        .with_context(|| format!("cannot list {}", dir.display()))?
        .flatten()
    {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Ok(meta) = listed_metadata(&entry, &name) else {
            continue;
        };
        let modified = meta
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
            .unwrap_or_default();
        if meta.is_dir() {
            folders.push((name, modified));
        } else if meta.is_file() {
            files.push((
                RemoteFile {
                    name,
                    bytes: meta.len(),
                },
                modified,
            ));
        }
    }
    folders.sort_by_cached_key(|(name, _)| name.to_lowercase());
    files.sort_by_cached_key(|(file, _)| file.name.to_lowercase());
    let mut total = 0;
    folders.retain(|(name, _)| {
        total += name.len() + 2;
        total <= MAX_LISTED
    });
    files.retain(|(file, _)| {
        total += file.name.len() + 12;
        total <= MAX_LISTED
    });
    let mut places = vec![home.display().to_string()];
    for place in [
        downloads().ok(),
        Settings::read().ok().and_then(|s| s.received),
    ]
    .into_iter()
    .flatten()
    .chain(mounted_drives())
    {
        let place = place.display().to_string();
        if !places.contains(&place) {
            places.push(place);
        }
    }
    let (folders, folder_dates) = folders.into_iter().unzip();
    let (files, file_dates) = files.into_iter().unzip();
    Ok((
        FolderList {
            path: dir.display().to_string(),
            parent: dir.parent().map(|p| p.display().to_string()),
            folders,
            places,
        },
        FolderFiles { files },
        FolderDates {
            folders: folder_dates,
            files: file_dates,
        },
    ))
}

/// The folders inside `path` (the home folder when unset), for a sender
/// choosing where its files go. Hidden folders are left out.
#[allow(dead_code)]
pub fn list_folders(path: Option<&str>) -> Result<FolderList> {
    list_dir(path).map(|(list, ..)| list)
}

/// Makes a file name from another computer safe to create here.
pub fn safe_name(name: &str) -> Result<String> {
    let mut clean: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Windows drops trailing dots and spaces, and "." / ".." are not names.
    clean = clean.trim().trim_end_matches(['.', ' ']).to_string();
    ensure!(!clean.is_empty(), "invalid file name `{name}`");
    ensure!(clean.len() <= 240, "the file name is too long");
    if is_windows_device_name(&clean) {
        clean.insert(0, '_');
    }
    Ok(clean)
}

pub(crate) fn is_windows_device_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || matches!(
        stem.strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT")),
        Some("0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
    )
}

/// `name`, then `name (1)`, `name (2)`… keeping the extension at the end.
fn candidate(name: &str, n: u32) -> String {
    if n == 0 {
        return name.to_string();
    }
    match name.rfind('.').filter(|&dot| dot > 0) {
        Some(dot) => format!("{} ({n}){}", &name[..dot], &name[dot..]),
        None => format!("{name} ({n})"),
    }
}

/// Moves a finished download into place without replacing an existing file.
fn persist(mut temp: tempfile::TempPath, folder: &Path, name: &str) -> Result<String> {
    for n in 0..1000 {
        let name = candidate(name, n);
        match temp.persist_noclobber(folder.join(&name)) {
            Ok(()) => return Ok(name),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => temp = e.path,
            Err(e) => return Err(e.error).context("could not save the file"),
        }
    }
    bail!("too many files named {name}")
}

/// What this host supports, sent after `Reply::Files` and `Reply::Accepted`.
pub const FEATURES: FileFeatures = FileFeatures { resume: true };

/// Second extension on `Reply::Files`: striped multi-path upload support.
pub const MULTIPATH_FEATURES: MultipathFeatures = MultipathFeatures { striped: true };

/// Accepts files on `conn` until it closes, saving them in `chosen`, or the
/// received-files folder when that is unset. Never fails the connection.
pub async fn receive_all(conn: quinn::Connection, from: String, chosen: Option<PathBuf>) {
    let folder = Arc::new(move || match &chosen {
        // The folder may go away while the connection is open.
        Some(dir) if dir.is_dir() => Ok(dir.clone()),
        Some(dir) => bail!("the folder {} is unavailable", dir.display()),
        None => folder(),
    });
    receive_into(conn, from, folder).await
}

async fn receive_into<F>(conn: quinn::Connection, from: String, folder: Arc<F>)
where
    F: Fn() -> Result<PathBuf> + Send + Sync + 'static,
{
    let from: Arc<str> = from.into();
    let mut tasks = tokio::task::JoinSet::new();
    while let Ok((send, recv)) = conn.accept_bi().await {
        let from = from.clone();
        let folder = folder.clone();
        tasks.spawn(async move {
            if let Err(e) = receive(send, recv, &from, folder.as_ref()).await {
                log::debug!("file transfer stream ended: {e:#}");
            }
        });
        while tasks.try_join_next().is_some() {}
    }
    while tasks.join_next().await.is_some() {}
}

async fn receive(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    from: &str,
    folder: &(impl Fn() -> Result<PathBuf> + Sync),
) -> Result<()> {
    let (
        upload,
        proto::UploadExtensions {
            resume,
            compress: compressed,
            can_skip,
            multipath,
        },
    ) = tokio::time::timeout(STALL, proto::read_upload_header(&mut recv))
        .await
        .context("no file header")??
        .context("no file header")?;
    if let Some(UploadMultipath::Lane { transfer_id }) = multipath {
        return serve_multipath_lane(send, recv, from, transfer_id).await;
    }
    let operation = crate::history::Operation::new("receive", from);
    let result = save(
        &mut send, &mut recv, &upload, resume, compressed, can_skip, multipath, from, folder,
    )
    .await;
    let ok = result.is_ok();
    tokio::task::spawn_blocking(move || operation.finish(ok));
    let (reply, digest) = match &result {
        Ok((name, folder, sha256, skipped)) => {
            if *skipped {
                log::info!(
                    "skipped {name} ({}) from {from} (already identical in {})",
                    size(upload.bytes),
                    folder.display()
                );
            } else {
                log::info!(
                    "received {name} ({}) from {from} in {}",
                    size(upload.bytes),
                    folder.display()
                );
            }
            (
                UploadReply::Saved { name: name.clone() },
                Some(FileDigest {
                    sha256: Some(*sha256),
                }),
            )
        }
        Err(e) => {
            log::warn!("could not receive {} from {from}: {e:#}", upload.name);
            (UploadReply::Failed(format!("{e:#}")), None)
        }
    };
    // Stop the sender if the file was refused part-way.
    let _ = recv.stop(0u32.into());
    tokio::time::timeout(Duration::from_secs(5), async {
        match digest {
            Some(digest) => proto::write_msg_with(&mut send, &reply, &digest).await?,
            None => proto::write_msg(&mut send, &reply).await?,
        }
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

#[allow(clippy::too_many_arguments)]
async fn save(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    upload: &Upload,
    resume: Option<UploadResume>,
    compressed: bool,
    can_skip: bool,
    multipath: Option<UploadMultipath>,
    from: &str,
    folder: &(impl Fn() -> Result<PathBuf> + Sync),
) -> Result<(String, PathBuf, [u8; 32], bool)> {
    let name = safe_name(&upload.name)?;
    let folder = folder()?;
    tokio::fs::create_dir_all(&folder)
        .await
        .with_context(|| format!("could not create {}", folder.display()))?;
    let compressed = resume.is_some() && compressed;
    // Before reserving space or opening a part, check if an identical file with
    // the same name and size was already transferred here in a previous run.
    if resume.is_some() && can_skip {
        let existing_path = folder.join(&name);
        if let Ok(meta) = tokio::fs::metadata(&existing_path).await
            && meta.is_file()
            && meta.len() == upload.bytes
            && let Ok(Ok(existing_sha256)) =
                tokio::task::spawn_blocking(move || hash_file(&existing_path)).await
        {
            proto::write_resume_reply(
                send,
                0,
                compressed,
                Some(FileDigest {
                    sha256: Some(existing_sha256),
                }),
            )
            .await?;
            let mut decision = [0u8; 1];
            tokio::time::timeout(Duration::from_secs(120), recv.read_exact(&mut decision))
                .await
                .context("the sender did not answer the duplicate check")??;
            if decision[0] == 1 {
                return Ok((name, folder, existing_sha256, true));
            }
        }
    }
    let id = resume.map(|r| part_id(from, &r.key, &name, upload.bytes));
    let mut part = Part::open(&folder, id, upload.bytes).await?;
    if part.written > 0 {
        log::info!(
            "resuming {name} from {from} at {} of {}",
            size(part.written),
            size(upload.bytes)
        );
    }
    let mut tracker = TransferTracker::start(
        Direction::Incoming,
        from,
        &name,
        &folder.display().to_string(),
        part.written,
        upload.bytes,
    );
    let received = if let Some(UploadMultipath::Primary { transfer_id }) = multipath {
        part.receive_multipath(
            send,
            recv,
            from,
            transfer_id,
            upload.bytes,
            compressed,
            Some(&mut tracker),
        )
        .await
    } else {
        if resume.is_some() {
            reply_resume(send, part.written, compressed).await?;
            part.wait_for_sender_hash();
        }
        part.receive(
            recv,
            upload.bytes,
            compressed,
            None,
            Some(&mut tracker),
            None,
        )
        .await
    };
    if let Err(e) = received {
        part.interrupted().await;
        return Err(e);
    }
    drop(tracker);
    let (saved, sha256) = part.finish(&folder, &name).await?;
    Ok((saved, folder, sha256, false))
}

/// Bytes received between checkpoints, when the host flushes the part file
/// to disk. That keeps the final flush short, and records how much of an
/// interrupted file is safely on disk to resume from.
const CHECKPOINT: u64 = 128 * 1024 * 1024;
/// How long an interrupted file's part is kept for a resume.
const KEEP_PARTS: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Part files, and the checkpoint records beside them, start with this.
pub(crate) const PART_PREFIX: &str = ".ord-";

/// Resumable part files that a transfer on this computer is writing.
static ACTIVE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn active() -> std::sync::MutexGuard<'static, Vec<PathBuf>> {
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Holds a resumable part file for one transfer.
struct Claim(PathBuf);

impl Claim {
    /// Waits for `path` to be free. After a dropped connection the sender may
    /// be back before this side has noticed and let go of the part.
    async fn wait(path: PathBuf) -> Option<Self> {
        let deadline = Instant::now() + STALL;
        loop {
            {
                let mut active = active();
                if !active.contains(&path) {
                    active.push(path.clone());
                    return Some(Self(path));
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        active().retain(|p| p != &self.0);
    }
}

/// A file being received: a hidden part file in the destination folder.
/// A resumable part is named after the sender and the file's version and is
/// kept when the transfer is cut off. A checkpoint record beside it holds how
/// many of its bytes are flushed to disk. Other parts are deleted on failure.
pub(crate) struct Part {
    file: tokio::fs::File,
    /// Deleted when dropped, unless kept for a resume.
    path: tempfile::TempPath,
    /// Where a resumable part's checkpoint is recorded.
    mark: Option<PathBuf>,
    /// How much of the file is written.
    pub(crate) written: u64,
    /// Running SHA-256 of bytes `0..written`, including any resumed prefix.
    hasher: ring::digest::Context,
    /// A flush running in the background, and the length it makes safe.
    syncing: Option<tokio::task::JoinHandle<std::io::Result<u64>>>,
    /// Set when what arrived can't be trusted, so the part isn't kept.
    discard: bool,
    /// How long to wait for the first byte.
    first_wait: Duration,
    _claim: Option<Claim>,
}

impl Part {
    /// Opens the part for a file of `bytes`, continuing the resumable part
    /// `id` when there is one, and makes room for the rest of the file.
    pub(crate) async fn open(folder: &Path, id: Option<String>, bytes: u64) -> Result<Self> {
        let claim = match id {
            Some(id) => Claim::wait(folder.join(format!("{PART_PREFIX}{id}.part"))).await,
            None => None,
        };
        let folder = folder.to_path_buf();
        tokio::task::spawn_blocking(move || Self::open_in(&folder, claim, bytes)).await?
    }

    fn open_in(folder: &Path, claim: Option<Claim>, bytes: u64) -> Result<Self> {
        sweep_if_due(folder);
        let unwritable = || format!("could not write to {}", folder.display());
        let (mut file, path, mark, written) = match &claim {
            Some(claim) => {
                let mut options = std::fs::OpenOptions::new();
                options.read(true).write(true).create(true).truncate(false);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    // Resume parts may be created here; keep them owner-only.
                    options.mode(0o600);
                }
                let file = options.open(&claim.0).with_context(unwritable)?;
                let mark = claim.0.with_extension("resume");
                let len = file.metadata()?.len();
                let written = std::fs::read_to_string(&mark)
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .filter(|&n| n <= len && n <= bytes)
                    .unwrap_or(0);
                let path = tempfile::TempPath::try_from_path(&claim.0)?;
                (file, path, Some(mark), written)
            }
            None => {
                let (file, path) = tempfile::Builder::new()
                    .prefix(PART_PREFIX)
                    .suffix(".part")
                    .tempfile_in(folder)
                    .with_context(unwritable)?
                    .into_parts();
                (file, path, None, 0)
            }
        };
        if let Err(e) = reserve(&file, folder, written, bytes) {
            // Keep what an earlier attempt got for when there is room.
            if written > 0 {
                let _ = path.keep();
            }
            return Err(e);
        }
        let hasher = if written > 0 {
            hash_prefix(&mut file, written).context("could not read resumed file part")?
        } else {
            ring::digest::Context::new(&ring::digest::SHA256)
        };
        file.seek(SeekFrom::Start(written))
            .context("could not write the file")?;
        Ok(Self {
            file: tokio::fs::File::from_std(file),
            path,
            mark,
            written,
            hasher,
            syncing: None,
            discard: false,
            first_wait: STALL,
            _claim: claim,
        })
    }

    /// Allows for older senders, which hash the part this side already has before
    /// they send the rest.
    pub(crate) fn wait_for_sender_hash(&mut self) {
        self.first_wait = hash_wait(STALL, self.written);
    }

    /// Writes the rest of a file of `bytes` from `recv`, which must end there.
    /// With `progress`, logs how far it got under that name now and then.
    pub(crate) async fn receive(
        &mut self,
        recv: &mut quinn::RecvStream,
        bytes: u64,
        compressed: bool,
        progress: Option<&str>,
        mut tracker: Option<&mut TransferTracker>,
        folder: Option<&FolderProgress>,
    ) -> Result<()> {
        let buf_len = if compressed { CHUNK } else { RAW_CHUNK };
        let mut buf = vec![0u8; buf_len];
        let mut encoded = Vec::new();
        let mut next = self.written + CHECKPOINT;
        let mut last = (Instant::now(), self.written, 0.0f64);
        let mut limiter = RateLimiter::from_global();
        let raw_chunk = limiter.raw_chunk_size(RAW_CHUNK);
        let mut stall = self.first_wait;
        while self.written < bytes {
            let max_step = if compressed { CHUNK } else { raw_chunk };
            let want = (bytes - self.written).min(max_step as u64) as usize;
            let count = if compressed {
                read_chunk(recv, &mut buf[..want], &mut encoded, stall).await?;
                self.file
                    .write_all(&buf[..want])
                    .await
                    .map_err(write_error)?;
                self.hasher.update(&buf[..want]);
                self.written += want as u64;
                want
            } else {
                // Coalesce small QUIC reads into up to 1 MiB disk writes so
                // fast LAN transfers don't spawn a blocking write per packet,
                // while still flushing within 100 ms on slow links or on drops.
                let mut filled = 0usize;
                let batch_start = Instant::now();
                let mut read_err = None;
                while filled < want {
                    let wait = if filled == 0 {
                        stall
                    } else {
                        let rem = Duration::from_millis(100).saturating_sub(batch_start.elapsed());
                        if rem.is_zero() {
                            break;
                        }
                        rem
                    };
                    match tokio::time::timeout(wait, recv.read(&mut buf[filled..want])).await {
                        Ok(Ok(Some(n))) => {
                            filled += n;
                        }
                        Ok(Ok(None)) => {
                            read_err = Some(anyhow::anyhow!(
                                "the sender stopped after {} of {}",
                                size(self.written + filled as u64),
                                size(bytes)
                            ));
                            break;
                        }
                        Ok(Err(e)) => {
                            read_err = Some(e.into());
                            break;
                        }
                        Err(_) if filled > 0 => break,
                        Err(_) => {
                            read_err = Some(anyhow::anyhow!("the sender stopped sending"));
                            break;
                        }
                    }
                }
                if filled > 0 {
                    self.file
                        .write_all(&buf[..filled])
                        .await
                        .map_err(write_error)?;
                    self.hasher.update(&buf[..filled]);
                    self.written += filled as u64;
                }
                if let Some(e) = read_err {
                    return Err(e);
                }
                filled
            };
            stall = STALL;
            limiter.pace(count as u64).await;
            if self.written >= next && self.written < bytes {
                next = self.written + CHECKPOINT;
                self.checkpoint().await?;
            }
            if let Some(tracker) = tracker.as_deref_mut() {
                tracker.update(self.written);
            }
            if let Some(name) = progress {
                if let Some(folder) = folder {
                    folder.add_bytes(count as u64, name);
                } else {
                    log_progress(name, "receiving", self.written, bytes, &mut last);
                }
            }
        }
        let extra = tokio::time::timeout(stall, recv.read(&mut buf[..1]))
            .await
            .context("the sender did not finish")??;
        if extra.is_some() {
            self.discard = true;
            bail!("the sender sent more than it announced");
        }
        Ok(())
    }

    /// Receives the rest of a file of `bytes` via striped multi-path lane
    /// streams opened on any of the peer's connections (for example Ethernet
    /// and Wi-Fi simultaneously).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn receive_multipath(
        &mut self,
        send: &mut quinn::SendStream,
        recv: &mut quinn::RecvStream,
        from: &str,
        transfer_id: [u8; 16],
        bytes: u64,
        compressed: bool,
        mut tracker: Option<&mut TransferTracker>,
    ) -> Result<()> {
        let start_offset = self.written;
        let block_size = STRIPE_BLOCK as u64;
        let num_blocks = bytes.saturating_sub(start_offset).div_ceil(block_size) as usize;
        let std_file = self
            .file
            .try_clone()
            .await
            .map_err(write_error)?
            .into_std()
            .await;
        let state = Arc::new(MultipathUpload {
            file: Arc::new(Mutex::new(std_file)),
            bytes,
            start_offset,
            compressed,
            block_size,
            received_blocks: Mutex::new(vec![false; num_blocks]),
            received_bytes: AtomicU64::new(0),
        });
        let key = (from.to_string(), transfer_id);
        let guard = MultipathGuard::register(key, state.clone())?;

        reply_resume(send, start_offset, compressed).await?;

        // Wait for the sender's 1-byte commit signal while lanes stream blocks.
        // Only time out if no lane makes progress for `STALL`.
        let mut commit = [0u8; 1];
        let mut last_bytes = 0u64;
        let mut last_progress = Instant::now();
        {
            let read_fut = recv.read_exact(&mut commit);
            tokio::pin!(read_fut);
            loop {
                match tokio::time::timeout(Duration::from_millis(500), &mut read_fut).await {
                    Ok(Ok(())) => break,
                    Ok(Err(e)) => {
                        return Err(anyhow::Error::new(e).context(
                            "the sender closed the multi-path transfer before committing",
                        ));
                    }
                    Err(_) => {
                        let now_bytes = state.received_bytes.load(Ordering::Relaxed);
                        if let Some(tracker) = tracker.as_deref_mut() {
                            tracker.update(start_offset.saturating_add(now_bytes).min(bytes));
                        }
                        if now_bytes > last_bytes {
                            last_bytes = now_bytes;
                            last_progress = Instant::now();
                        } else if last_progress.elapsed() >= STALL {
                            bail!("the sender stopped sending on all paths");
                        }
                    }
                }
            }
        }
        drop(guard);

        ensure!(commit[0] == 1, "the sender aborted the multi-path transfer");
        {
            let blocks = state
                .received_blocks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            ensure!(
                blocks.iter().all(|&done| done),
                "incomplete multi-path upload: some file blocks were not received"
            );
        }

        if let Some(tracker) = tracker {
            tracker.update(bytes);
        }

        // Hash the complete assembled part file from disk so SHA-256 covers
        // the exact bytes written across all lanes.
        let file = state.file.clone();
        let hasher = tokio::task::spawn_blocking(move || -> Result<ring::digest::Context> {
            let mut f = file.lock().unwrap_or_else(|e| e.into_inner());
            f.flush().map_err(write_error)?;
            hash_prefix(&mut f, bytes).context("could not hash assembled multi-path file")
        })
        .await??;
        self.hasher = hasher;
        self.written = bytes;
        Ok(())
    }

    /// Starts flushing what is written so far, once the previous flush is done.
    async fn checkpoint(&mut self) -> Result<()> {
        self.settle().await?;
        self.file.flush().await.map_err(write_error)?;
        let file = self.file.try_clone().await.map_err(write_error)?;
        let file = file.into_std().await;
        let written = self.written;
        self.syncing = Some(tokio::task::spawn_blocking(move || {
            file.sync_data().map(|()| written)
        }));
        Ok(())
    }

    /// Waits for a background flush, then records the length it made safe.
    async fn settle(&mut self) -> Result<()> {
        let Some(task) = self.syncing.take() else {
            return Ok(());
        };
        let synced = task.await?.map_err(write_error)?;
        if let Some(mark) = &self.mark
            && let Err(e) = tokio::fs::write(mark, synced.to_string()).await
        {
            log::debug!("could not record a checkpoint in {}: {e}", mark.display());
        }
        Ok(())
    }

    /// After a failed transfer: a resumable part with something in it is
    /// flushed, its length recorded and kept. Anything else is deleted.
    pub(crate) async fn interrupted(mut self) {
        let mut kept = self.mark.is_some() && self.written > 0 && !self.discard;
        if kept
            && let Err(e) = async {
                self.checkpoint().await?;
                self.settle().await
            }
            .await
        {
            log::debug!("could not keep the part for a resume: {e:#}");
            kept = false;
        }
        let Part {
            file, path, mark, ..
        } = self;
        drop(file);
        if kept {
            let _ = path.keep();
        } else if let Some(mark) = mark {
            let _ = std::fs::remove_file(mark);
        }
    }

    /// Flushes the finished file and moves it into place as `name`, next to
    /// any file already called that. Returns the saved name and its SHA-256.
    pub(crate) async fn finish(self, folder: &Path, name: &str) -> Result<(String, [u8; 32])> {
        let (folder, name) = (folder.to_path_buf(), name.to_string());
        self.complete(None, move |path| persist(path, &folder, &name))
            .await
    }

    /// Flushes the finished file, gives it the modification time `modified`
    /// and moves it to `dest`, replacing what is there. Returns its SHA-256.
    pub(crate) async fn finish_replacing(
        self,
        dest: &Path,
        modified: SystemTime,
    ) -> Result<[u8; 32]> {
        let dest = dest.to_path_buf();
        let ((), sha256) = self
            .complete(Some(modified), move |path| {
                // On Windows, replacing a file with the read-only attribute
                // fails with ERROR_ACCESS_DENIED unless read-only is cleared first.
                if let Ok(meta) = std::fs::metadata(&dest) {
                    let mut perms = meta.permissions();
                    if perms.readonly() {
                        #[allow(clippy::permissions_set_readonly_false)]
                        perms.set_readonly(false);
                        let _ = std::fs::set_permissions(&dest, perms);
                    }
                }
                path.persist(&dest)
                    .map_err(|e| e.error)
                    .with_context(|| format!("could not replace {}", dest.display()))
            })
            .await?;
        Ok(sha256)
    }

    async fn complete<T: Send + 'static>(
        mut self,
        modified: Option<SystemTime>,
        place: impl FnOnce(tempfile::TempPath) -> Result<T> + Send + 'static,
    ) -> Result<(T, [u8; 32])> {
        let flushed = async {
            self.settle().await?;
            self.file.flush().await.map_err(write_error)?;
            // Space reserved beyond the end comes off again.
            if self.file.metadata().await?.len() != self.written {
                self.file.set_len(self.written).await.map_err(write_error)?;
            }
            self.file.sync_all().await.map_err(write_error)
        }
        .await;
        let Part {
            file,
            path,
            mark,
            hasher,
            ..
        } = self;
        let sha256: [u8; 32] = hasher.finish().as_ref().try_into().unwrap();
        let file = file.into_std().await;
        let saved = match flushed {
            Ok(()) => {
                tokio::task::spawn_blocking(move || {
                    if let Some(time) = modified {
                        file.set_modified(time)
                            .context("could not set the file's modification time")?;
                    }
                    drop(file);
                    place(path)
                })
                .await?
            }
            Err(e) => Err(e),
        };
        if let Some(mark) = mark {
            let _ = tokio::fs::remove_file(mark).await;
        }
        saved.map(|value| (value, sha256))
    }
}

/// Shared host-side state for one in-flight striped multi-path upload.
struct MultipathUpload {
    file: Arc<Mutex<std::fs::File>>,
    bytes: u64,
    start_offset: u64,
    compressed: bool,
    block_size: u64,
    received_blocks: Mutex<Vec<bool>>,
    received_bytes: AtomicU64,
}

type MultipathUploadMap = HashMap<(String, [u8; 16]), Arc<MultipathUpload>>;

static MULTIPATH_UPLOADS: std::sync::LazyLock<Mutex<MultipathUploadMap>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

struct MultipathGuard {
    key: (String, [u8; 16]),
}

impl MultipathGuard {
    fn register(key: (String, [u8; 16]), state: Arc<MultipathUpload>) -> Result<Self> {
        let mut map = MULTIPATH_UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(
            !map.contains_key(&key),
            "duplicate multi-path transfer identifier"
        );
        map.insert(key.clone(), state);
        Ok(Self { key })
    }
}

impl Drop for MultipathGuard {
    fn drop(&mut self) {
        MULTIPATH_UPLOADS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

/// Receives striped blocks on a `UploadMultipath::Lane` stream and writes them
/// into the active `MultipathUpload` belonging to `(from, transfer_id)`.
pub(crate) async fn serve_multipath_lane(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    from: &str,
    transfer_id: [u8; 16],
) -> Result<()> {
    let result: Result<()> = async {
        let state = MULTIPATH_UPLOADS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(from.to_string(), transfer_id))
            .cloned()
            .context("unknown or already finished multi-path transfer")?;
        let mut encoded = Vec::new();
        let mut header = [0u8; 12];
        loop {
            read_chunk_bytes(&mut recv, &mut header).await?;
            let offset = u64::from_le_bytes(header[..8].try_into().unwrap());
            let len = u32::from_le_bytes(header[8..12].try_into().unwrap());
            if len == 0 {
                break;
            }
            ensure!(
                offset >= state.start_offset && offset < state.bytes,
                "multi-path block offset out of range"
            );
            let rel = offset - state.start_offset;
            ensure!(
                rel.is_multiple_of(state.block_size),
                "multi-path block offset misaligned"
            );
            let expected = (state.bytes - offset).min(state.block_size);
            ensure!(
                u64::from(len) == expected,
                "multi-path block length mismatch"
            );
            let block_idx = (rel / state.block_size) as usize;

            let mut buf = vec![0u8; len as usize];
            let mut pos = 0usize;
            while pos < buf.len() {
                let step = (buf.len() - pos).min(CHUNK);
                if state.compressed {
                    read_chunk(&mut recv, &mut buf[pos..pos + step], &mut encoded, STALL).await?;
                } else {
                    read_chunk_bytes(&mut recv, &mut buf[pos..pos + step]).await?;
                }
                pos += step;
            }

            let file = state.file.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let mut f = file.lock().unwrap_or_else(|e| e.into_inner());
                f.seek(SeekFrom::Start(offset)).map_err(write_error)?;
                f.write_all(&buf).map_err(write_error)?;
                Ok(())
            })
            .await??;

            let newly_done = {
                let mut blocks = state
                    .received_blocks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let slot = blocks
                    .get_mut(block_idx)
                    .context("multi-path block index out of range")?;
                let first = !*slot;
                *slot = true;
                first
            };
            if newly_done {
                state
                    .received_bytes
                    .fetch_add(u64::from(len), Ordering::Relaxed);
            }
        }
        Ok(())
    }
    .await;

    let reply = match &result {
        Ok(()) => UploadReply::Saved {
            name: String::new(),
        },
        Err(e) => UploadReply::Failed(format!("{e:#}")),
    };
    let _ = recv.stop(0u32.into());
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        proto::write_msg(&mut send, &reply).await?;
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await;
    result
}

/// Names a resumable part after who sent the file, its version on the sender
/// and what it is called and how long it is here.
pub(crate) fn part_id(from: &str, key: &[u8; 16], name: &str, bytes: u64) -> String {
    let digest = digest(&[from.as_bytes(), key, name.as_bytes(), &bytes.to_le_bytes()]);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The first 16 bytes of the SHA-256 of `fields`, each prefixed by its length.
pub(crate) fn digest(fields: &[&[u8]]) -> [u8; 16] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for field in fields {
        ctx.update(&(field.len() as u64).to_le_bytes());
        ctx.update(field);
    }
    ctx.finish().as_ref()[..16].try_into().unwrap()
}

/// Computes the SHA-256 digest of a file on disk.
pub(crate) fn hash_file(path: &Path) -> Result<[u8; 32]> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("could not open {} for verification", path.display()))?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; RAW_CHUNK];
    loop {
        let count = file
            .read(&mut buf)
            .with_context(|| format!("could not read {} for verification", path.display()))?;
        if count == 0 {
            break;
        }
        ctx.update(&buf[..count]);
    }
    Ok(ctx.finish().as_ref().try_into().unwrap())
}

/// Hashes the first `bytes` of `file` into a SHA-256 context, starting from byte 0.
fn hash_prefix(file: &mut std::fs::File, bytes: u64) -> Result<ring::digest::Context> {
    file.seek(SeekFrom::Start(0))?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    hash_next(file, &mut ctx, bytes, &AtomicBool::new(false))?;
    Ok(ctx)
}

/// Adds the next `bytes` of `file` to `ctx`, unless `stop` is set meanwhile.
fn hash_next(
    file: &mut std::fs::File,
    ctx: &mut ring::digest::Context,
    bytes: u64,
    stop: &AtomicBool,
) -> Result<()> {
    let mut buf = vec![0u8; bytes.min(RAW_CHUNK as u64) as usize];
    let mut remaining = bytes;
    while remaining > 0 {
        ensure!(!stop.load(Ordering::Relaxed), "the transfer ended");
        let want = remaining.min(RAW_CHUNK as u64) as usize;
        file.read_exact(&mut buf[..want])?;
        ctx.update(&buf[..want]);
        remaining -= want as u64;
    }
    Ok(())
}

type Hashing = tokio::task::JoinHandle<Result<(std::fs::File, ring::digest::Context)>>;

/// SHA-256 of a file while it is sent from part-way. The part the host already
/// has is read in the background, because the host gives up when nothing
/// arrives for `STALL`. Once that has caught up with what is sent, the bytes
/// going out are hashed directly.
struct SendHash {
    state: SendHashState,
    /// Ends the background read when the transfer is dropped.
    stop: Arc<AtomicBool>,
}

// There is one per file being sent, so its size does not matter.
#[allow(clippy::large_enum_variant)]
enum SendHashState {
    /// Covers everything sent so far.
    Current(ring::digest::Context),
    /// The task is hashing up to `to`, which is behind what is sent.
    Behind { task: Hashing, to: u64 },
}

impl SendHash {
    /// How far behind is close enough to wait for.
    const NEAR: u64 = 8 * RAW_CHUNK as u64;

    /// Starts with the first `offset` bytes of the file at `path`.
    fn start(path: &Path, offset: u64) -> Self {
        let ctx = ring::digest::Context::new(&ring::digest::SHA256);
        let stop = Arc::new(AtomicBool::new(false));
        let state = if offset == 0 {
            SendHashState::Current(ctx)
        } else {
            let (path, stop) = (path.to_path_buf(), stop.clone());
            let task = tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                tests::hold_hash(&path);
                let file = std::fs::File::open(&path)?;
                Self::read(file, ctx, offset, &stop)
            });
            SendHashState::Behind { task, to: offset }
        };
        Self { state, stop }
    }

    fn read(
        mut file: std::fs::File,
        mut ctx: ring::digest::Context,
        bytes: u64,
        stop: &AtomicBool,
    ) -> Result<(std::fs::File, ring::digest::Context)> {
        hash_next(&mut file, &mut ctx, bytes, stop)?;
        Ok((file, ctx))
    }

    /// Takes in `chunk`, which was just sent and ends at `sent` in the file.
    async fn sent(&mut self, chunk: &[u8], sent: u64) -> Result<()> {
        match &mut self.state {
            SendHashState::Current(ctx) => ctx.update(chunk),
            SendHashState::Behind { task, .. } if !task.is_finished() => {}
            SendHashState::Behind { .. } => {
                let near = self.catch_up(sent).await? <= Self::NEAR;
                if near && let SendHashState::Behind { task, .. } = &mut self.state {
                    let (_, ctx) = task.await??;
                    self.state = SendHashState::Current(ctx);
                }
            }
        }
        Ok(())
    }

    /// Once the task is done, starts it on the bytes up to `sent`. Returns how
    /// many those are.
    async fn catch_up(&mut self, sent: u64) -> Result<u64> {
        let SendHashState::Behind { task, to } = &mut self.state else {
            return Ok(0);
        };
        let (file, ctx) = (&mut *task).await??;
        let gap = sent - *to;
        if gap == 0 {
            self.state = SendHashState::Current(ctx);
            return Ok(0);
        }
        let stop = self.stop.clone();
        *task = tokio::task::spawn_blocking(move || Self::read(file, ctx, gap, &stop));
        *to = sent;
        Ok(gap)
    }

    /// The SHA-256 of the whole file, of which all `bytes` are sent.
    async fn finish(mut self, bytes: u64) -> Result<[u8; 32]> {
        self.catch_up(bytes).await?;
        if let SendHashState::Behind { task, .. } = &mut self.state {
            let (_, ctx) = task.await??;
            self.state = SendHashState::Current(ctx);
        }
        let new = ring::digest::Context::new(&ring::digest::SHA256);
        match std::mem::replace(&mut self.state, SendHashState::Current(new)) {
            SendHashState::Current(ctx) => Ok(ctx.finish().as_ref().try_into().unwrap()),
            SendHashState::Behind { .. } => unreachable!("the hash just caught up"),
        }
    }
}

impl Drop for SendHash {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Throttles `sweep` to at most once every 5 minutes per folder so syncing a
/// large folder does not re-scan every directory entry on every single file.
fn sweep_if_due(folder: &Path) {
    static LAST_SWEEP: std::sync::LazyLock<Mutex<HashMap<PathBuf, Instant>>> =
        std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
    const SWEEP_EVERY: Duration = Duration::from_secs(5 * 60);
    let now = Instant::now();
    {
        let mut map = LAST_SWEEP.lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(folder)
            .is_some_and(|t| now.duration_since(*t) < SWEEP_EVERY)
        {
            return;
        }
        if map.len() > 256 {
            map.retain(|_, t| now.duration_since(*t) < SWEEP_EVERY);
        }
        map.insert(folder.to_path_buf(), now);
    }
    sweep(folder);
}

/// Deletes parts and checkpoint records older than `KEEP_PARTS`, left by
/// transfers that were never resumed or by a host that stopped mid-file.
fn sweep(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    let active = active().clone();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(PART_PREFIX) || !(name.ends_with(".part") || name.ends_with(".resume"))
        {
            continue;
        }
        let path = entry.path();
        if active.contains(&path.with_extension("part")) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > KEEP_PARTS);
        if stale && std::fs::remove_file(&path).is_ok() {
            log::info!("deleted {name}, left by a transfer that never finished");
        }
    }
}

/// Makes room for bytes `from..to` of the file before they arrive, so a full
/// disk, or a drive that can't hold a file this large, fails the transfer at
/// once instead of gigabytes in.
fn reserve(file: &std::fs::File, folder: &Path, from: u64, to: u64) -> Result<()> {
    if to <= from {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        linux::reserve(file, folder, from, to)
    }
    #[cfg(windows)]
    {
        // Setting the length allocates the space on NTFS and exFAT, and
        // fails at once on FAT32 drives for files of 4 GB or more.
        let _ = folder;
        if file.metadata()?.len() < to {
            file.set_len(to).map_err(write_error)?;
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        // Extending a file on HFS+ writes zeros, which takes as long as
        // the transfer, so other systems find out when the disk fills.
        let _ = (file, folder);
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use anyhow::{Result, bail};

    use super::{size, write_error};

    const MSDOS_SUPER_MAGIC: i64 = 0x4d44;

    pub fn reserve(file: &std::fs::File, folder: &Path, from: u64, to: u64) -> Result<()> {
        if fs_type(folder) == Some(MSDOS_SUPER_MAGIC) && to >= 1 << 32 {
            bail!(
                "{} is on a FAT32 drive, which can't hold files of 4 GB or more",
                folder.display()
            );
        }
        let need = to - from;
        // SAFETY: `file` is open, and `fallocate` only reads its arguments.
        let r = unsafe { libc::fallocate(file.as_raw_fd(), 0, from as i64, need as i64) };
        if r == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ENOSPC) => bail!("{}", no_room(folder, need)),
            // Some file systems can't reserve space; then just check there is some.
            Some(libc::EOPNOTSUPP | libc::ENOSYS) => match free_space(folder) {
                Some(free) if free < need => bail!("{}", no_room(folder, need)),
                _ => Ok(()),
            },
            _ => Err(write_error(e)),
        }
    }

    fn no_room(folder: &Path, need: u64) -> String {
        let free = free_space(folder)
            .map(|free| format!(", and {} is free", size(free)))
            .unwrap_or_default();
        format!(
            "not enough space in {}: the file needs {} more{free}",
            folder.display(),
            size(need)
        )
    }

    fn c_path(path: &Path) -> Option<CString> {
        CString::new(path.as_os_str().as_bytes()).ok()
    }

    fn free_space(folder: &Path) -> Option<u64> {
        let path = c_path(folder)?;
        // SAFETY: `path` is NUL-terminated and `stat` is written by the call.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let r = unsafe { libc::statvfs(path.as_ptr(), &mut stat) };
        (r == 0).then(|| stat.f_bavail as u64 * stat.f_frsize as u64)
    }

    fn fs_type(folder: &Path) -> Option<i64> {
        let path = c_path(folder)?;
        // SAFETY: as for `statvfs`.
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        let r = unsafe { libc::statfs(path.as_ptr(), &mut stat) };
        (r == 0).then_some(stat.f_type as i64)
    }
}

/// Returns free disk space in bytes available for writing inside `folder`,
/// across Linux, Windows, and macOS.
pub fn available_space(folder: &Path) -> Option<u64> {
    let mut probe = folder;
    while !probe.exists() {
        probe = probe.parent()?;
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let path = CString::new(probe.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let r = unsafe { libc::statvfs(path.as_ptr(), &mut stat) };
        // `f_bavail` is `u32` on macOS and `u64` on 64-bit Linux.
        #[allow(clippy::useless_conversion)]
        (r == 0).then(|| u64::from(stat.f_bavail).saturating_mul(u64::from(stat.f_frsize)))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide: Vec<u16> = probe.as_os_str().encode_wide().chain([0]).collect();
        let mut free: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(free)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = probe;
        None
    }
}

/// Says what went wrong writing a received file in words, keeping the cause.
fn write_error(e: std::io::Error) -> anyhow::Error {
    let why = match e.kind() {
        std::io::ErrorKind::StorageFull => "the disk is full",
        std::io::ErrorKind::FileTooLarge => "the file is too large for this drive",
        _ => "could not write the file",
    };
    anyhow::Error::new(e).context(why)
}

/// Identifies this version of a file to send: its path, length and
/// modification time. `None` when the time is unknown, so it can't resume.
pub(crate) fn file_key(path: &Path, meta: &std::fs::Metadata) -> Option<[u8; 16]> {
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    let path = std::path::absolute(path).ok()?;
    Some(digest(&[
        path.as_os_str().as_encoded_bytes(),
        &meta.len().to_le_bytes(),
        &modified.as_nanos().to_le_bytes(),
    ]))
}

/// Outcome of sending one file to a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    /// The file name the host saved it under.
    pub name: String,
    /// True when the host's SHA-256 digest matched the original file.
    pub verified: bool,
    /// True when the host already had an identical copy and transfer was skipped.
    pub skipped: bool,
}

/// Sends one file on `conn` and returns the name the host saved it under.
/// With `resume` (the host's `FileFeatures`), a file an earlier attempt cut
/// off continues where the host's copy ends.
#[cfg(test)]
pub async fn send_file(conn: &quinn::Connection, path: &Path, resume: bool) -> Result<String> {
    send_once(conn, path, resume, false, &mut 0)
        .await
        .map(|sent| sent.name)
}

/// `send_file`, raising `reached` to the furthest point in the file it got.
async fn send_once(
    conn: &quinn::Connection,
    path: &Path,
    resume: bool,
    require_verify: bool,
    reached: &mut u64,
) -> Result<Sent> {
    let mut file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("could not open {}", path.display()))?;
    let meta = file.metadata().await?;
    ensure!(
        meta.is_file(),
        "{} is a folder; only files can be sent",
        path.display()
    );
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("{} has no usable file name", path.display()))?
        .to_string();
    let bytes = meta.len();
    let before_modified = meta.modified().ok();
    let key = if resume {
        file_key(path, &meta).or_else(|| {
            // This file can negotiate compression even without a stable resume key.
            ring::rand::generate::<[u8; 16]>(&ring::rand::SystemRandom::new())
                .ok()
                .map(|key| key.expose())
        })
    } else {
        None
    };
    let (mut send, mut recv) = conn.open_bi().await?;
    let header = Upload {
        name: name.clone(),
        bytes,
    };
    let start = match key {
        None => {
            proto::write_msg(&mut send, &header).await?;
            FileStart {
                offset: 0,
                compressed: false,
            }
        }
        Some(key) => {
            proto::write_upload_header(
                &mut send,
                &header,
                proto::UploadExtensions {
                    resume: Some(UploadResume { key }),
                    compress: should_compress(&name),
                    can_skip: true,
                    multipath: None,
                },
            )
            .await?;
            let (start, existing) = await_resume_with_existing(&mut recv, bytes).await?;
            if let Some(dest_sha256) = existing.sha256 {
                let path_buf = path.to_path_buf();
                let local_sha256 =
                    tokio::task::spawn_blocking(move || hash_file(&path_buf)).await??;
                if local_sha256 == dest_sha256 {
                    send.write_all(&[1u8]).await?;
                    send.finish()?;
                    let reply = tokio::time::timeout(
                        Duration::from_secs(30),
                        proto::read_msg_with::<UploadReply, FileDigest>(&mut recv),
                    )
                    .await
                    .context("the host did not confirm the skipped file")??;
                    return match reply {
                        Some((UploadReply::Saved { name: saved }, _)) => Ok(Sent {
                            name: saved,
                            verified: true,
                            skipped: true,
                        }),
                        Some((UploadReply::Failed(why), _)) => {
                            bail!("the host refused the transfer: {why}")
                        }
                        _ => bail!("the host closed the transfer without confirming it"),
                    };
                }
                send.write_all(&[0u8]).await?;
                await_resume(&mut recv, bytes).await?
            } else {
                start
            }
        }
    };
    let (sent, sha256) = stream_file(
        &mut file,
        path,
        &mut send,
        &mut recv,
        &name,
        bytes,
        start,
        require_verify,
        reached,
        None,
    )
    .await?;
    if require_verify {
        // Re-check the original file on disk if its metadata changed mid-transfer.
        let after = tokio::fs::metadata(path)
            .await
            .with_context(|| format!("could not re-check {}", path.display()))?;
        if after.len() != bytes || after.modified().ok() != before_modified {
            let path_buf = path.to_path_buf();
            let current = tokio::task::spawn_blocking(move || hash_file(&path_buf)).await??;
            ensure!(
                current == sha256,
                "verification failed for {name}: the original file changed while it was being sent"
            );
        }
    }
    Ok(sent)
}

/// Sends one file using striped multi-path lanes across `conns` (such as
/// Ethernet + Wi-Fi simultaneously). Falls back to [`send_once`] when the file
/// is small or fewer than two live connections are available.
#[allow(clippy::too_many_arguments)]
async fn send_once_multipath(
    conns: &[quinn::Connection],
    path: &Path,
    resume: bool,
    require_verify: bool,
    min_bytes: u64,
    reached: &mut u64,
) -> Result<Sent> {
    let meta = tokio::fs::metadata(path)
        .await
        .with_context(|| format!("could not open {}", path.display()))?;
    ensure!(
        meta.is_file(),
        "{} is a folder; only files can be sent",
        path.display()
    );
    let bytes = meta.len();
    let live: Vec<quinn::Connection> = conns
        .iter()
        .filter(|c| c.close_reason().is_none())
        .cloned()
        .collect();
    if !resume || live.len() < 2 || bytes < min_bytes {
        return send_once(&conns[0], path, resume, require_verify, reached).await;
    }

    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("{} has no usable file name", path.display()))?
        .to_string();
    let before_modified = meta.modified().ok();
    let key = file_key(path, &meta).unwrap_or_else(random_transfer_id);
    let transfer_id = random_transfer_id();

    let (mut send, mut recv) = live[0].open_bi().await?;
    let header = Upload {
        name: name.clone(),
        bytes,
    };
    proto::write_upload_header(
        &mut send,
        &header,
        proto::UploadExtensions {
            resume: Some(UploadResume { key }),
            compress: should_compress(&name),
            can_skip: true,
            multipath: Some(UploadMultipath::Primary { transfer_id }),
        },
    )
    .await?;
    let (start, existing) = await_resume_with_existing(&mut recv, bytes).await?;
    let start = if let Some(dest_sha256) = existing.sha256 {
        let path_buf = path.to_path_buf();
        let local_sha256 = tokio::task::spawn_blocking(move || hash_file(&path_buf)).await??;
        if local_sha256 == dest_sha256 {
            send.write_all(&[1u8]).await?;
            send.finish()?;
            let reply = tokio::time::timeout(
                Duration::from_secs(30),
                proto::read_msg_with::<UploadReply, FileDigest>(&mut recv),
            )
            .await
            .context("the host did not confirm the skipped file")??;
            return match reply {
                Some((UploadReply::Saved { name: saved }, _)) => Ok(Sent {
                    name: saved,
                    verified: true,
                    skipped: true,
                }),
                Some((UploadReply::Failed(why), _)) => {
                    bail!("the host refused the transfer: {why}")
                }
                _ => bail!("the host closed the transfer without confirming it"),
            };
        }
        send.write_all(&[0u8]).await?;
        await_resume(&mut recv, bytes).await?
    } else {
        start
    };

    let (sent, sha256) = stream_file_multipath(
        &live,
        path,
        &mut send,
        &mut recv,
        &name,
        bytes,
        start,
        transfer_id,
        require_verify,
        reached,
        None,
        |conn, tid| async move {
            let (mut s, r) = conn.open_bi().await?;
            let lane_header = Upload {
                name: String::new(),
                bytes: 0,
            };
            proto::write_upload_header(
                &mut s,
                &lane_header,
                proto::UploadExtensions {
                    multipath: Some(UploadMultipath::Lane { transfer_id: tid }),
                    ..Default::default()
                },
            )
            .await?;
            Ok((s, r))
        },
    )
    .await?;

    if require_verify {
        let after = tokio::fs::metadata(path)
            .await
            .with_context(|| format!("could not re-check {}", path.display()))?;
        if after.len() != bytes || after.modified().ok() != before_modified {
            let path_buf = path.to_path_buf();
            let current = tokio::task::spawn_blocking(move || hash_file(&path_buf)).await??;
            ensure!(
                current == sha256,
                "verification failed for {name}: the original file changed while it was being sent"
            );
        }
    }
    Ok(sent)
}

pub(crate) fn random_transfer_id() -> [u8; 16] {
    ring::rand::generate::<[u8; 16]>(&ring::rand::SystemRandom::new())
        .map(|k| k.expose())
        .unwrap_or_else(|_| {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            nanos.to_le_bytes()
        })
}

struct WorkQueueInner {
    pending: VecDeque<(u64, u32)>,
    in_flight: usize,
}

struct WorkQueue {
    inner: Mutex<WorkQueueInner>,
    notify: tokio::sync::Notify,
}

impl WorkQueue {
    fn new(start_offset: u64, bytes: u64, block_size: u64) -> Self {
        let mut pending = VecDeque::new();
        let mut offset = start_offset;
        while offset < bytes {
            let len = (bytes - offset).min(block_size) as u32;
            pending.push_back((offset, len));
            offset += u64::from(len);
        }
        Self {
            inner: Mutex::new(WorkQueueInner {
                pending,
                in_flight: 0,
            }),
            notify: tokio::sync::Notify::new(),
        }
    }

    async fn pop_or_wait(&self) -> Option<(u64, u32)> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(item) = g.pending.pop_front() {
                    g.in_flight += 1;
                    return Some(item);
                }
                if g.in_flight == 0 {
                    return None;
                }
            }
            notified.await;
        }
    }

    fn complete(&self) {
        let done = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.in_flight = g.in_flight.saturating_sub(1);
            g.pending.is_empty() && g.in_flight == 0
        };
        if done {
            self.notify.notify_waiters();
        }
    }

    fn requeue(&self, item: (u64, u32)) {
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.pending.push_front(item);
            g.in_flight = g.in_flight.saturating_sub(1);
        }
        self.notify.notify_waiters();
    }

    fn add(&self, items: Vec<(u64, u32)>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .extend(items);
        self.notify.notify_waiters();
    }

    fn is_finished(&self) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.pending.is_empty() && g.in_flight == 0
    }
}

/// Streams `path` across all `conns` simultaneously using dynamic work-stealing
/// blocks, commits on `(ctrl_send, ctrl_recv)`, and verifies SHA-256.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_file_multipath<F, Fut>(
    conns: &[quinn::Connection],
    path: &Path,
    ctrl_send: &mut quinn::SendStream,
    ctrl_recv: &mut quinn::RecvStream,
    name: &str,
    bytes: u64,
    start: FileStart,
    transfer_id: [u8; 16],
    require_verify: bool,
    reached: &mut u64,
    folder: Option<&FolderProgress>,
    open_lane: F,
) -> Result<(Sent, [u8; 32])>
where
    F: Fn(quinn::Connection, [u8; 16]) -> Fut + Send + Sync + Clone + 'static,
    Fut: std::future::Future<Output = Result<(quinn::SendStream, quinn::RecvStream)>> + Send,
{
    let FileStart { offset, compressed } = start;
    if offset > 0 {
        if let Some(folder) = folder {
            folder.add_resumed(offset);
            log::debug!(
                "resuming folder file {name} at {}%, {} of {}",
                offset * 100 / bytes.max(1),
                size(offset),
                size(bytes)
            );
        } else {
            let percent = (offset * 100 / bytes.max(1)).min(100) as u8;
            let summary = format!(
                "sending {name}: resuming at {percent}%, {} of {}",
                size(offset),
                size(bytes)
            );
            log::info!("{summary}");
            crate::events::emit(&crate::events::ChildEvent::TransferResuming {
                pull: false,
                file: name.to_string(),
                percent: Some(percent),
                done_bytes: offset,
                total_bytes: bytes,
                summary,
            });
        }
    }
    *reached = (*reached).max(offset);

    // Hash the local file in parallel with the network transfer.
    let hash_path = path.to_path_buf();
    let hash_task = tokio::task::spawn_blocking(move || hash_file(&hash_path));

    let queue = Arc::new(WorkQueue::new(offset, bytes, STRIPE_BLOCK as u64));
    let total_sent = Arc::new(AtomicU64::new(offset));
    let progress_state = Arc::new(Mutex::new((Instant::now(), offset, 0.0f64)));

    let mut last_err = None;
    let mut copied_all = false;
    let mut paths = conns.to_vec();
    // Blocks that a path took but never confirmed go to the paths that did
    // confirm. Every further round has fewer paths, so this ends.
    let mut rescue = false;
    while !paths.is_empty() {
        let mut lanes = tokio::task::JoinSet::new();
        for conn in paths.drain(..) {
            let queue = queue.clone();
            let total_sent = total_sent.clone();
            let progress_state = progress_state.clone();
            let path = path.to_path_buf();
            let name = name.to_string();
            let folder = folder.cloned();
            let open_lane = open_lane.clone();
            lanes.spawn(async move {
                // Writing a block only hands it to QUIC. The host has it once the
                // whole lane is confirmed.
                let mut unconfirmed = Vec::new();
                let result: Result<()> = async {
                    let mut file = tokio::fs::File::open(&path)
                        .await
                        .with_context(|| format!("could not open {}", path.display()))?;
                    let (mut lane_send, mut lane_recv) =
                        open_lane(conn.clone(), transfer_id).await?;
                    let mut buf = Vec::new();
                    let mut encoded = Vec::new();

                    while let Some((block_offset, block_len)) = queue.pop_or_wait().await {
                        let step_result: Result<()> = async {
                            buf.resize(block_len as usize, 0);
                            file.seek(SeekFrom::Start(block_offset)).await?;
                            file.read_exact(&mut buf).await?;

                            let mut header = [0u8; 12];
                            header[..8].copy_from_slice(&block_offset.to_le_bytes());
                            header[8..12].copy_from_slice(&block_len.to_le_bytes());
                            write_chunk_bytes(&mut lane_send, &header).await?;

                            let mut pos = 0usize;
                            while pos < buf.len() {
                                let step = (buf.len() - pos).min(CHUNK);
                                let slice = &buf[pos..pos + step];
                                if compressed {
                                    let hdr = encode_chunk(slice, &mut encoded);
                                    write_chunk_bytes(&mut lane_send, &hdr.to_le_bytes()).await?;
                                    let payload = if hdr & COMPRESSED_CHUNK != 0 {
                                        encoded.as_slice()
                                    } else {
                                        slice
                                    };
                                    write_chunk_bytes(&mut lane_send, payload).await?;
                                } else {
                                    write_chunk_bytes(&mut lane_send, slice).await?;
                                }
                                pos += step;
                            }
                            Ok(())
                        }
                        .await;

                        if let Err(e) = step_result {
                            queue.requeue((block_offset, block_len));
                            log::warn!(
                                "one transfer path dropped while sending {name} ({e:#}); \
                         continuing on remaining path"
                            );
                            return Err(e);
                        }

                        unconfirmed.push((block_offset, block_len));
                        queue.complete();
                        if rescue {
                            // Counted when the lost path took it.
                            continue;
                        }
                        let done = total_sent.fetch_add(u64::from(block_len), Ordering::Relaxed)
                            + u64::from(block_len);
                        if let Some(folder) = &folder {
                            folder.add_bytes(u64::from(block_len), &name);
                        } else {
                            let mut last = progress_state.lock().unwrap_or_else(|e| e.into_inner());
                            log_progress(&name, "sending", done, bytes, &mut last);
                        }
                    }

                    // Signal end of lane and wait for the host to confirm all blocks on
                    // this lane are written to the part file.
                    write_chunk_bytes(&mut lane_send, &[0u8; 12]).await?;
                    lane_send.finish()?;
                    let reply = tokio::time::timeout(
                        Duration::from_secs(60),
                        proto::read_msg::<UploadReply>(&mut lane_recv),
                    )
                    .await
                    .context("transfer lane did not confirm")??;
                    match reply {
                        Some(UploadReply::Saved { .. }) => Ok(()),
                        Some(UploadReply::Failed(why)) => bail!("transfer lane failed: {why}"),
                        _ => bail!("transfer lane closed without confirmation"),
                    }
                }
                .await;
                (conn, unconfirmed, result)
            });
        }

        let mut lost = Vec::new();
        let mut crashed = false;
        while let Some(res) = lanes.join_next().await {
            match res {
                Ok((conn, _, Ok(()))) => paths.push(conn),
                Ok((_, unconfirmed, Err(e))) => {
                    lost.extend(unconfirmed);
                    last_err = Some(e);
                }
                Err(e) => {
                    crashed = true;
                    last_err = Some(anyhow::Error::new(e));
                }
            }
        }
        if crashed {
            break;
        }
        if lost.is_empty() {
            copied_all = !paths.is_empty() && queue.is_finished();
            break;
        }
        if !paths.is_empty() {
            log::warn!(
                "resending {} blocks of {name} that a dropped path did not confirm",
                lost.len()
            );
        }
        queue.add(lost);
        rescue = true;
    }

    let copied = if copied_all {
        ctrl_send
            .write_all(&[1u8])
            .await
            .map_err(anyhow::Error::new)
            .and_then(|()| ctrl_send.finish().map_err(anyhow::Error::new))
    } else {
        let _ = ctrl_send.write_all(&[0u8]).await;
        let _ = ctrl_send.finish();
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("all multi-path lanes failed")))
    };

    let local_sha256 = hash_task.await??;
    let res = await_upload_confirmation(
        ctrl_recv,
        copied,
        std::future::ready(Ok(local_sha256)),
        require_verify,
        // The host now hashes the whole file from disk.
        hash_wait(Duration::from_secs(120), bytes),
    )
    .await?;
    *reached = (*reached).max(bytes);
    Ok(res)
}

async fn await_upload_confirmation(
    recv: &mut quinn::RecvStream,
    copied: Result<()>,
    local_sha256: impl Future<Output = Result<[u8; 32]>>,
    require_verify: bool,
    ok_wait: Duration,
) -> Result<(Sent, [u8; 32])> {
    let wait = if copied.is_ok() {
        ok_wait
    } else {
        Duration::from_secs(2)
    };
    let reply =
        tokio::time::timeout(wait, proto::read_msg_with::<UploadReply, FileDigest>(recv)).await;
    match (reply, copied) {
        (Ok(Ok(Some((UploadReply::Saved { name: saved }, digest)))), Ok(())) => {
            let local_sha256 = local_sha256.await?;
            let verified = match digest.sha256 {
                Some(remote_sha256) => {
                    ensure!(
                        remote_sha256 == local_sha256,
                        "verification failed for {saved}: destination file differs from original (SHA-256 mismatch)"
                    );
                    true
                }
                None => {
                    ensure!(
                        !require_verify,
                        "the host does not support file verification; update Computer Link on the host"
                    );
                    false
                }
            };
            Ok((
                Sent {
                    name: saved,
                    verified,
                    skipped: false,
                },
                local_sha256,
            ))
        }
        (Ok(Ok(Some((UploadReply::Failed(why), _)))), _) => {
            bail!("the host could not save it: {why}")
        }
        (_, Err(e)) => Err(e),
        (Err(_), Ok(())) => bail!("the host did not confirm the file"),
        (Ok(Err(e)), Ok(())) => Err(e.context("the host did not confirm the file")),
        (Ok(Ok(_)), Ok(())) => bail!("the host closed the transfer without confirming it"),
    }
}

pub(crate) struct FileStart {
    pub offset: u64,
    pub compressed: bool,
}

pub(crate) async fn reply_resume(
    send: &mut quinn::SendStream,
    offset: u64,
    compressed: bool,
) -> Result<()> {
    let reply = UploadReply::Resume { offset };
    if compressed {
        proto::write_msg_with(send, &reply, &true).await
    } else {
        proto::write_msg(send, &reply).await
    }
}

/// Waits for the offset in original bytes, agreed encoding, and optional digest
/// of an already-existing same-size file at the destination.
async fn await_resume_with_existing(
    recv: &mut quinn::RecvStream,
    bytes: u64,
) -> Result<(FileStart, FileDigest)> {
    // The host may first hash an existing file or the part it has, or wait for
    // an earlier attempt to let go.
    let wait = hash_wait(Duration::from_secs(120), bytes);
    let reply = tokio::time::timeout(wait, proto::read_resume_reply(recv))
        .await
        .context("the host did not answer")??;
    match reply {
        Some((UploadReply::Resume { offset }, compressed, existing)) if offset <= bytes => {
            Ok((FileStart { offset, compressed }, existing))
        }
        Some((UploadReply::Failed(why), _, _)) => bail!("the host refused the transfer: {why}"),
        _ => bail!("the host did not accept the file"),
    }
}

/// Waits for the offset in original bytes and the agreed file encoding.
pub(crate) async fn await_resume(recv: &mut quinn::RecvStream, bytes: u64) -> Result<FileStart> {
    // The host may first wait for an earlier attempt to let go of the file, and
    // hash the part it has.
    let wait = hash_wait(Duration::from_secs(60), bytes);
    let reply = tokio::time::timeout(wait, proto::read_msg_with(recv))
        .await
        .context("the host did not answer")??;
    match reply {
        Some((UploadReply::Resume { offset }, compressed)) if offset <= bytes => {
            Ok(FileStart { offset, compressed })
        }
        Some((UploadReply::Failed(why), _)) => bail!("the host refused the transfer: {why}"),
        _ => bail!("the host did not accept the file"),
    }
}

fn encode_chunk(source: &[u8], encoded: &mut Vec<u8>) -> u32 {
    use flate2::{Compress, Compression, FlushCompress, Status};
    use std::cell::RefCell;

    thread_local! {
        static DEFLATE: RefCell<Compress> = RefCell::new(Compress::new(Compression::fast(), false));
    }

    encoded.clear();
    if source.len() > size_of::<u32>() {
        encoded.reserve(source.len());
        let ok = DEFLATE.with(|cell| {
            let mut deflate = cell.borrow_mut();
            deflate.reset();
            matches!(
                deflate.compress_vec(source, encoded, FlushCompress::Finish),
                Ok(Status::StreamEnd)
            )
        });
        if ok && encoded.len() + size_of::<u32>() < source.len() {
            return COMPRESSED_CHUNK | encoded.len() as u32;
        }
    }
    source.len() as u32
}

fn decode_chunk(encoded: &[u8], dest: &mut [u8]) -> Result<()> {
    use flate2::{Decompress, FlushDecompress, Status};
    use std::cell::RefCell;

    thread_local! {
        static INFLATE: RefCell<Decompress> = RefCell::new(Decompress::new(false));
    }

    INFLATE.with(|cell| {
        let mut inflate = cell.borrow_mut();
        inflate.reset(false);
        let status = inflate.decompress(encoded, dest, FlushDecompress::Finish)?;
        ensure!(
            status == Status::StreamEnd
                && inflate.total_in() == encoded.len() as u64
                && inflate.total_out() == dest.len() as u64,
            "invalid compressed file chunk"
        );
        Ok(())
    })
}

async fn read_chunk(
    recv: &mut quinn::RecvStream,
    dest: &mut [u8],
    encoded: &mut Vec<u8>,
    stall: Duration,
) -> Result<()> {
    let mut header = [0; size_of::<u32>()];
    let first = tokio::time::timeout(stall, recv.read(&mut header))
        .await
        .context("the sender stopped sending")??
        .context("the sender stopped within a file chunk")?;
    read_chunk_bytes(recv, &mut header[first..]).await?;
    let header = u32::from_le_bytes(header);
    let len = (header & !COMPRESSED_CHUNK) as usize;
    if header & COMPRESSED_CHUNK != 0 {
        ensure!(
            len > 0 && len < dest.len(),
            "invalid compressed chunk length"
        );
        encoded.resize(len, 0);
        read_chunk_bytes(recv, encoded).await?;
        decode_chunk(encoded, dest)?;
    } else {
        ensure!(len == dest.len(), "invalid raw chunk length");
        read_chunk_bytes(recv, dest).await?;
    }
    Ok(())
}

/// Limit inactivity on the stream, even if a frame takes longer to arrive.
async fn read_chunk_bytes(recv: &mut quinn::RecvStream, mut dest: &mut [u8]) -> Result<()> {
    while !dest.is_empty() {
        let count = tokio::time::timeout(STALL, recv.read(dest))
            .await
            .context("the sender stopped sending")??
            .context("the sender stopped within a file chunk")?;
        dest = &mut dest[count..];
    }
    Ok(())
}

pub(crate) async fn write_chunk(
    file: &mut tokio::fs::File,
    send: &mut quinn::SendStream,
    buf: &mut [u8],
    compressed: bool,
    encoded: &mut Vec<u8>,
) -> Result<usize> {
    let count = if compressed {
        file.read_exact(buf).await?;
        buf.len()
    } else {
        let count = file.read(buf).await?;
        ensure!(count > 0, "the file got shorter while it was being sent");
        count
    };
    let mut payload = &buf[..count];
    if compressed {
        let header = encode_chunk(payload, encoded);
        write_chunk_bytes(send, &header.to_le_bytes()).await?;
        if header & COMPRESSED_CHUNK != 0 {
            payload = encoded;
        }
    }
    write_chunk_bytes(send, payload).await?;
    Ok(count)
}

async fn write_chunk_bytes(send: &mut quinn::SendStream, mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
        let count = tokio::time::timeout(STALL, send.write(data))
            .await
            .context("the other side stopped reading")??;
        data = &data[count..];
    }
    Ok(())
}

/// Sends `file`, opened from `path` and `bytes` long, from `start.offset` on
/// `send`, finishes the stream and returns the host's `UploadReply::Saved`
/// outcome and the local SHA-256.
/// Raises `reached` to the furthest point in the file it got.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_file(
    file: &mut tokio::fs::File,
    path: &Path,
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    name: &str,
    bytes: u64,
    start: FileStart,
    require_verify: bool,
    reached: &mut u64,
    folder: Option<&FolderProgress>,
) -> Result<(Sent, [u8; 32])> {
    let FileStart { offset, compressed } = start;
    let mut hash = SendHash::start(path, offset);
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).await?;
        if let Some(folder) = folder {
            folder.add_resumed(offset);
            log::debug!(
                "resuming folder file {name} at {}%, {} of {}",
                offset * 100 / bytes,
                size(offset),
                size(bytes)
            );
        } else {
            let percent = (offset * 100 / bytes.max(1)).min(100) as u8;
            let summary = format!(
                "sending {name}: resuming at {percent}%, {} of {}",
                size(offset),
                size(bytes)
            );
            log::info!("{summary}");
            crate::events::emit(&crate::events::ChildEvent::TransferResuming {
                pull: false,
                file: name.to_string(),
                percent: Some(percent),
                done_bytes: offset,
                total_bytes: bytes,
                summary,
            });
        }
    }
    *reached = (*reached).max(offset);

    let copied = async {
        let buf_len = if compressed { CHUNK } else { RAW_CHUNK };
        let mut buf = vec![0u8; buf_len];
        let mut encoded = Vec::new();
        let mut sent = offset;
        let mut last = (Instant::now(), sent, 0.0f64);
        let mut limiter = RateLimiter::from_global();
        let raw_chunk = limiter.raw_chunk_size(RAW_CHUNK);
        while sent < bytes {
            let max_step = if compressed { CHUNK } else { raw_chunk };
            let want = (bytes - sent).min(max_step as u64) as usize;
            let count = write_chunk(file, send, &mut buf[..want], compressed, &mut encoded)
                .await
                .with_context(|| format!("could not send {name}"))?;
            sent += count as u64;
            hash.sent(&buf[..count], sent)
                .await
                .with_context(|| format!("could not read {name} to verify it"))?;
            *reached = (*reached).max(sent);
            limiter.pace(count as u64).await;
            if let Some(folder) = folder {
                folder.add_bytes(count as u64, name);
            } else {
                log_progress(name, "sending", sent, bytes, &mut last);
            }
        }
        send.finish()?;
        anyhow::Ok(())
    }
    .await;
    let local_sha256 = async {
        hash.finish(bytes)
            .await
            .with_context(|| format!("could not read {name} to verify it"))
    };

    // When the host refuses part-way, its reply says why.
    await_upload_confirmation(
        recv,
        copied,
        local_sha256,
        require_verify,
        Duration::from_secs(60),
    )
    .await
}

/// Logs "<verb> <name>: 40%, …" every `PROGRESS_EVERY`, until `done` reaches
/// `bytes`. `last` holds when it last logged, how far it had got, and the
/// smoothed rate.
fn log_progress(name: &str, verb: &str, done: u64, bytes: u64, last: &mut (Instant, u64, f64)) {
    let elapsed = last.0.elapsed();
    if elapsed < PROGRESS_EVERY || done >= bytes {
        return;
    }
    let inst = done.saturating_sub(last.1) as f64 / elapsed.as_secs_f64();
    let rate = smooth_rate(last.2, inst);
    *last = (Instant::now(), done, rate);
    let pct = (done * 100 / bytes).min(100) as u8;
    let eta_secs = estimate_eta_secs(bytes - done, rate);
    let summary = format!(
        "{verb} {name}: {pct}%, {} of {}, {}/s{}",
        size(done),
        size(bytes),
        size(rate as u64),
        time_left(bytes - done, rate)
    );
    log::info!("{summary}");
    crate::events::emit(&crate::events::ChildEvent::TransferProgress {
        pull: verb == "receiving",
        file: name.to_owned(),
        percent: pct,
        done_bytes: done,
        total_bytes: bytes,
        speed_bytes_per_sec: rate as u64,
        eta_secs,
        summary,
    });
}

/// Formats remaining time in seconds as `"about 10 s left"`, `"about 3 min left"`,
/// or `"about 1.2 h left"`.
pub fn format_eta(secs: u64) -> String {
    match secs {
        0..60 => format!("about {secs} s left"),
        60..3600 => format!("about {} min left", secs.div_ceil(60)),
        _ => format!("about {:.1} h left", secs as f64 / 3600.0),
    }
}

/// ", about 3 min left", when the rate says something useful.
fn time_left(bytes: u64, rate: f64) -> String {
    match estimate_eta_secs(bytes, rate) {
        Some(secs) => format!(", {}", format_eta(secs)),
        None => String::new(),
    }
}

fn label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn announce(path: &Path) {
    let name = label(path);
    let sz = std::fs::metadata(path).map(|m| size(m.len())).ok();
    let summary = format!(
        "sending {name}{}",
        sz.map(|s| format!(" ({s})")).unwrap_or_default()
    );
    log::info!("{summary}");
    crate::events::emit(&crate::events::ChildEvent::TransferItemStarted {
        pull: false,
        file: name,
        summary,
    });
}

/// Logs how sending `path` went. Returns whether it was sent.
fn report(path: &Path, host: &str, result: Result<Sent>) -> bool {
    let label = label(path);
    match result {
        Ok(sent) if sent.skipped => {
            let summary = format!("skipped {label} on {host} (already identical)");
            log::info!("{summary}");
            crate::events::emit(&crate::events::ChildEvent::TransferCompleted {
                file: Some(label),
                skipped: true,
                summary,
            });
        }
        Ok(sent) => {
            let suffix = if sent.verified {
                " (verified identical)"
            } else {
                ""
            };
            let summary = if sent.name == label {
                format!("sent {label} to {host}{suffix}")
            } else {
                format!("sent {label} to {host} as {}{suffix}", sent.name)
            };
            log::info!("{summary}");
            crate::events::emit(&crate::events::ChildEvent::TransferCompleted {
                file: Some(label),
                skipped: false,
                summary,
            });
        }
        Err(e) => {
            let summary = format!("could not send {label}: {e:#}");
            // A warning, so a failed file doesn't read as the session's end.
            log::warn!("{summary}");
            crate::events::emit(&crate::events::ChildEvent::TransferFailed { summary });
            return false;
        }
    }
    true
}

/// Sends files one after another on `conn`, logging each result. Returns how
/// many failed. Nothing is retried; `Target` reconnects when a file
/// connection drops.
pub async fn send_files(
    conn: &quinn::Connection,
    host: &str,
    files: &[PathBuf],
    resume: bool,
) -> usize {
    let mut failed = 0;
    for path in files {
        announce(path);
        if !report(
            path,
            host,
            send_once(conn, path, resume, false, &mut 0).await,
        ) {
            failed += 1;
        }
    }
    failed
}

/// `cl send`: opens a file connection over the LAN or Tailscale, as `route`
/// says, and sends `files` (regular files or folders) into `folder` on the host
/// (its received-files folder when unset).
pub fn run(
    device: String,
    port: u16,
    paths: Vec<PathBuf>,
    folder: Option<String>,
    route: Route,
    verify: bool,
    replace: bool,
) -> Result<()> {
    ensure!(
        !paths.is_empty(),
        "name at least one file or folder to send"
    );
    let mut regular = Vec::new();
    let mut dirs = Vec::new();
    for path in paths {
        let meta =
            std::fs::metadata(&path).with_context(|| format!("cannot read {}", path.display()))?;
        if meta.is_dir() {
            dirs.push(path);
        } else if meta.is_file() {
            regular.push(path);
        } else {
            bail!("{} is neither a file nor a folder", path.display());
        }
    }
    let total = regular.len() + dirs.len();
    crate::compact_runtime(2)?.block_on(async {
        let mut failed = 0;
        if !regular.is_empty() {
            if replace {
                failed += crate::sync::send_files_replace(
                    &device,
                    port,
                    route,
                    &regular,
                    folder.as_deref(),
                    verify,
                )
                .await?;
            } else {
                let mut target = Target::connect(&device, port, folder.clone(), route).await?;
                target.log_route();
                for path in &regular {
                    crate::events::emit(&crate::events::ChildEvent::TransferSource {
                        source: simplify(
                            std::path::absolute(path).unwrap_or_else(|_| path.clone()),
                        )
                        .to_string_lossy()
                        .into_owned(),
                    });
                    announce(path);
                    let result = target.send_verified(path, verify).await;
                    if !report(path, &target.host.clone(), result) {
                        failed += 1;
                    }
                }
                target.close().await;
            }
        }
        for dir in &dirs {
            let name = label(dir);
            crate::events::emit(&crate::events::ChildEvent::TransferSource {
                source: simplify(std::path::absolute(dir).unwrap_or_else(|_| dir.clone()))
                    .to_string_lossy()
                    .into_owned(),
            });
            log::info!("sending folder {name}");
            crate::events::emit(&crate::events::ChildEvent::TransferFolderStarted {
                name: name.clone(),
            });
            let remote = crate::sync::remote_subfolder(dir, folder.as_deref());
            let job = crate::sync::Job {
                verify: true,
                strict_verify: verify,
                ..Default::default()
            };
            let opts = crate::sync::Options::new(
                device.clone(),
                port,
                route,
                dir,
                remote.as_deref(),
                false,
                job,
            )?;
            match crate::sync::once(&opts).await {
                Ok(report) if report.failed.is_empty() => {
                    log::info!(
                        "sent folder {name} to {} ({})",
                        report.destination,
                        report.summary
                    );
                }
                Ok(report) => {
                    failed += 1;
                    log::warn!(
                        "could not send all of folder {name}: {}",
                        report.failed.join("; ")
                    );
                }
                Err(e) => {
                    failed += 1;
                    log::warn!("could not send folder {name}: {e:#}");
                }
            }
        }
        match (failed, total) {
            (0, _) => Ok(()),
            (_, 1) => bail!("nothing was sent"),
            (n, total) => bail!("{n} of {total} items were not sent"),
        }
    })
}

/// `cl get`: downloads files or folders from `device` into `to` (this
/// computer's received-files folder / Downloads when unset).
pub fn run_get(
    device: String,
    port: u16,
    paths: Vec<String>,
    to: Option<PathBuf>,
    route: Route,
    replace: bool,
) -> Result<()> {
    let dest = match to {
        Some(dir) => dir,
        None => folder()?,
    };
    crate::compact_runtime(2)?.block_on(async {
        let report =
            crate::sync::get_items_with_options(&device, port, route, &paths, &dest, replace)
                .await?;
        log::info!(
            "received {} from {} into {} over {}",
            match report.items.len() {
                1 => "1 item".to_string(),
                n => format!("{n} items"),
            },
            report.host,
            report.destination.display(),
            report.via
        );
        Ok(())
    })
}

/// How many times in a row a file connection is reopened without the
/// transfer getting any further before giving up.
const RETRIES: u32 = 5;
/// How long to keep trying to reopen a file connection that dropped.
const RECONNECT_FOR: Duration = Duration::from_secs(120);

/// A connection to a host that accepts files. When it drops part-way
/// through a file, `send` reopens it and the file continues where it stopped.
pub struct Target {
    endpoint: quinn::Endpoint,
    pub conn: quinn::Connection,
    /// Additional simultaneous LAN connections (e.g. Wi-Fi alongside Ethernet)
    /// opened when speed is unlimited.
    extra: Vec<(quinn::Endpoint, quinn::Connection)>,
    /// The host's name and the folder it saves the files in.
    pub host: String,
    pub folder: String,
    /// `LAN`, `LAN + Wi-Fi`, or `Tailscale`.
    pub via: &'static str,
    /// The host keeps interrupted files, so they can continue.
    resume: bool,
    /// The host supports striped multi-path uploads across simultaneous connections.
    multipath: bool,
    device: String,
    port: u16,
    route: Route,
}

impl Target {
    /// Opens a file connection along `route`, saving in `folder` on the host
    /// (its received-files folder when unset). When speed is unlimited, opens
    /// both wired LAN and Wi-Fi simultaneously when both can reach the host.
    pub async fn connect(
        device: &str,
        port: u16,
        folder: Option<String>,
        route: Route,
    ) -> Result<Self> {
        let folder = folder.filter(|f| !f.trim().is_empty());
        let want_multi = speed_limit_bytes_per_sec().is_none() && route != Route::Tailscale;
        let mut opened = if want_multi {
            crate::peer::open_routes_multi(device, port, route, Traffic::Files).await?
        } else {
            vec![crate::peer::open_route(device, port, route, Traffic::Files).await?]
        };
        let first = opened.remove(0);
        let request = match first.ticket {
            Some(ticket) => Request::LanFiles {
                ticket,
                folder: folder.clone(),
            },
            // Older hosts only know `Files`, which is the same without a folder.
            None => match folder.clone() {
                None => Request::Files,
                folder => Request::FilesTo { folder },
            },
        };
        let (host, resolved_folder, features, mp) = start_files(&first.conn, request).await?;

        let mut extra = Vec::new();
        if mp.striped {
            for other in opened {
                let req = match other.ticket {
                    Some(ticket) => Request::LanFiles {
                        ticket,
                        folder: Some(resolved_folder.clone()),
                    },
                    None => continue,
                };
                match start_files(&other.conn, req).await {
                    Ok(_) => extra.push((other.endpoint, other.conn)),
                    Err(e) => {
                        log::info!("could not start secondary LAN transfer path: {e:#}");
                        other.conn.close(0u32.into(), b"secondary path unused");
                    }
                }
            }
        } else {
            for other in opened {
                other
                    .conn
                    .close(0u32.into(), b"host does not support multi-path");
            }
        }
        let via = if extra.is_empty() && first.via == "LAN + Wi-Fi" {
            "LAN"
        } else {
            first.via
        };
        Ok(Self {
            endpoint: first.endpoint,
            conn: first.conn,
            extra,
            host,
            folder: resolved_folder,
            via,
            resume: features.resume,
            multipath: mp.striped,
            device: device.to_string(),
            port,
            route,
        })
    }

    pub fn log_route(&self) {
        log::info!(
            "sending to {} over {}, which saves files in {}",
            self.host,
            self.via,
            self.folder
        );
        crate::events::emit(&crate::events::ChildEvent::TransferStarted {
            pull: false,
            remote: self.host.clone(),
            route: self.via.to_owned(),
            destination: self.folder.clone(),
            file: None,
            is_folder: false,
            summary: format!("to {}, into {}", self.host, self.folder),
        });
    }

    /// Sends one file and returns the name the host saved it under. If the
    /// connection drops, reopens it and continues the file.
    #[allow(dead_code)]
    pub async fn send(&mut self, path: &Path) -> Result<String> {
        self.send_verified(path, false).await.map(|sent| sent.name)
    }

    /// Sends one file, verifying its SHA-256 against the host's saved copy.
    /// When `require_verify` is set, fails if the host is too old to send a digest.
    pub async fn send_verified(&mut self, path: &Path, require_verify: bool) -> Result<Sent> {
        let mut reached = 0;
        let mut failures = 0;
        loop {
            let before = reached;
            let result = if self.multipath && !self.extra.is_empty() {
                let mut conns = Vec::with_capacity(1 + self.extra.len());
                conns.push(self.conn.clone());
                conns.extend(self.extra.iter().map(|(_, c)| c.clone()));
                send_once_multipath(
                    &conns,
                    path,
                    self.resume,
                    require_verify,
                    MULTIPATH_MIN_BYTES,
                    &mut reached,
                )
                .await
            } else {
                send_once(&self.conn, path, self.resume, require_verify, &mut reached).await
            };
            let e = match result {
                Ok(saved) => return Ok(saved),
                Err(e) => e,
            };
            // Only a lost connection is worth another try, and only when
            // the host keeps what it got.
            if !self.resume || self.conn.close_reason().is_none() {
                return Err(e);
            }
            failures = if reached > before { 1 } else { failures + 1 };
            if failures > RETRIES {
                return Err(e.context(format!(
                    "the connection dropped {RETRIES} times without getting further"
                )));
            }
            log::warn!(
                "sending {}: the connection dropped ({e:#}), reconnecting…",
                label(path)
            );
            crate::events::emit(&crate::events::ChildEvent::TransferReconnecting);
            self.reconnect()
                .await
                .with_context(|| format!("the connection dropped ({e:#}) and did not come back"))?;
        }
    }

    /// Opens a new connection to the same folder on the host.
    async fn reconnect(&mut self) -> Result<()> {
        let deadline = Instant::now() + RECONNECT_FOR;
        let mut wait = Duration::from_secs(1);
        loop {
            tokio::time::sleep(wait).await;
            let folder = Some(self.folder.clone());
            match Self::connect(&self.device, self.port, folder, self.route).await {
                Ok(target) => {
                    *self = target;
                    self.log_route();
                    return Ok(());
                }
                Err(e) if Instant::now() + wait < deadline => {
                    log::info!("still reconnecting to {}: {e:#}", self.device);
                    wait = (wait * 2).min(Duration::from_secs(10));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Closes the connection(s) once the host has heard them end.
    pub async fn close(self) {
        self.conn.close(0u32.into(), b"files sent");
        for (_, conn) in &self.extra {
            conn.close(0u32.into(), b"files sent");
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), self.endpoint.wait_idle()).await;
        for (endpoint, _) in self.extra {
            let _ = tokio::time::timeout(Duration::from_secs(2), endpoint.wait_idle()).await;
        }
    }
}

/// Asks the host to accept files on `conn`. Returns its name, the folder and
/// what it supports.
pub(crate) async fn start_files(
    conn: &quinn::Connection,
    request: Request,
) -> Result<(String, String, FileFeatures, MultipathFeatures)> {
    let (_send, mut recv) = crate::peer::open_control_stream(conn, request).await?;
    let reply = tokio::time::timeout(Duration::from_secs(8), proto::read_files_reply(&mut recv))
        .await
        .context("the host did not answer")?
        .context("the host does not accept files this way; update Computer Link on the host")?;
    match reply {
        Some(proto::FilesReply {
            reply: Reply::Files { host, folder },
            files,
            multipath,
        }) => Ok((host, folder, files, multipath)),
        Some(proto::FilesReply {
            reply: Reply::Refused(why),
            ..
        }) => bail!("the host refused: {why}"),
        _ => bail!("the host does not accept files this way; update Computer Link on the host"),
    }
}

pub(crate) async fn remote_dir_with_dates(
    device: &str,
    port: u16,
    path: Option<String>,
) -> Result<DirectoryListing> {
    let (addr, _) = client::resolve(device, port).await?;
    let endpoint = net::client()?;
    let conn = client::open(&endpoint, addr).await?;
    let (_send, mut recv) =
        crate::peer::open_control_stream(&conn, Request::Folders { path }).await?;
    let reply = tokio::time::timeout(Duration::from_secs(8), proto::read_folders_reply(&mut recv))
        .await
        .context("the host did not answer")?;
    conn.close(0u32.into(), b"folders listed");
    match reply.context("the host can't list folders; update Computer Link on the host")? {
        Some(proto::FoldersReply {
            reply: Reply::Folders(list),
            files,
            dates,
        }) => Ok((list, files, dates)),
        Some(proto::FoldersReply {
            reply: Reply::Refused(why),
            ..
        }) => bail!("{why}"),
        _ => bail!("the host can't list folders; update Computer Link on the host"),
    }
}

pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressible_chunks_round_trip_and_short_chunks_stay_raw() -> Result<()> {
        let original = vec![42; CHUNK];
        let mut encoded = Vec::with_capacity(CHUNK);
        let header = encode_chunk(&original, &mut encoded);
        assert_ne!(header & COMPRESSED_CHUNK, 0);
        assert!(encoded.len() < original.len() / 10);
        let mut decoded = vec![0; CHUNK];
        decode_chunk(&encoded, &mut decoded)?;
        assert_eq!(decoded, original);
        assert!(decode_chunk(&encoded, &mut decoded[..CHUNK - 1]).is_err());
        assert!(decode_chunk(&encoded[..encoded.len() - 1], &mut decoded).is_err());

        assert_eq!(encode_chunk(b"abc", &mut encoded), 3);
        Ok(())
    }

    #[test]
    fn cleans_file_names() {
        assert_eq!(safe_name("report.pdf").unwrap(), "report.pdf");
        assert_eq!(safe_name("../../etc/passwd").unwrap(), ".._.._etc_passwd");
        assert_eq!(safe_name("a\\b:c?.txt").unwrap(), "a_b_c_.txt");
        assert_eq!(safe_name("notes.txt. ").unwrap(), "notes.txt");
        assert_eq!(safe_name("CON.txt").unwrap(), "_CON.txt");
        assert_eq!(safe_name("com1").unwrap(), "_com1");
        assert_eq!(safe_name("combo.txt").unwrap(), "combo.txt");
        assert_eq!(safe_name(".bashrc").unwrap(), ".bashrc");
        for bad in ["", ".", "..", "  ", "..."] {
            assert!(safe_name(bad).is_err(), "{bad:?}");
        }
        assert!(safe_name(&"x".repeat(300)).is_err());
    }

    #[test]
    fn windows_device_aliases_are_sanitized_as_regular_file_names() {
        assert_eq!(safe_name("COM¹.txt").unwrap(), "_COM¹.txt");
        assert_eq!(safe_name("lpt².log").unwrap(), "_lpt².log");
        assert_eq!(safe_name("conout$").unwrap(), "_conout$");
        assert_eq!(safe_name("NUL .txt").unwrap(), "_NUL .txt");
        assert_eq!(safe_name("Room².log").unwrap(), "Room².log");
    }

    #[test]
    fn numbers_duplicates_before_the_extension() {
        assert_eq!(candidate("a.tar.gz", 0), "a.tar.gz");
        assert_eq!(candidate("photo.jpg", 2), "photo (2).jpg");
        assert_eq!(candidate("README", 1), "README (1)");
        assert_eq!(candidate(".bashrc", 1), ".bashrc (1)");
    }

    #[test]
    fn never_overwrites_existing_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("a.txt"), "old")?;
        let temp = tempfile::NamedTempFile::new_in(dir.path())?;
        std::fs::write(temp.path(), "new")?;
        assert_eq!(
            persist(temp.into_temp_path(), dir.path(), "a.txt")?,
            "a (1).txt"
        );
        assert_eq!(std::fs::read_to_string(dir.path().join("a.txt"))?, "old");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a (1).txt"))?,
            "new"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_xdg_download_dir() {
        let home = Path::new("/home/me");
        let parse = |s| parse_user_dirs(s, home);
        assert_eq!(
            parse("# comment\nXDG_DOWNLOAD_DIR=\"$HOME/Telechargements\"\n"),
            Some(home.join("Telechargements"))
        );
        assert_eq!(
            parse("XDG_DOWNLOAD_DIR=\"/data/dl\""),
            Some("/data/dl".into())
        );
        assert_eq!(parse("XDG_DOWNLOAD_DIR=\"$HOME/\""), None);
        assert_eq!(parse("XDG_MUSIC_DIR=\"$HOME/Music\""), None);
    }

    static INBOX: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();

    fn inbox() -> Result<PathBuf> {
        Ok(INBOX.get().unwrap().path().join("Downloads"))
    }

    #[test]
    fn resolves_chosen_folders_under_home() -> Result<()> {
        let home = tempfile::tempdir()?;
        let home_path = simplify(home.path().canonicalize()?);
        std::fs::create_dir_all(home.path().join("Documents/Work"))?;
        let docs = home_path.join("Documents");
        assert_eq!(resolve_in(home.path(), "~")?, home_path);
        assert_eq!(resolve_in(home.path(), "~/Documents")?, docs);
        assert_eq!(resolve_in(home.path(), " Documents ")?, docs);
        assert_eq!(resolve_in(home.path(), "Documents/Work/..")?, docs);
        let absolute = docs.join("Work").display().to_string();
        assert_eq!(resolve_in(home.path(), &absolute)?, docs.join("Work"));
        assert!(resolve_in(home.path(), "Missing").is_err());
        std::fs::write(home.path().join("file.txt"), "")?;
        assert!(resolve_in(home.path(), "file.txt").is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn resolve_in_refuses_symlink_destinations() -> Result<()> {
        let home = tempfile::tempdir()?;
        let real = tempfile::tempdir()?;
        let link = home.path().join("linked");
        std::os::unix::fs::symlink(real.path(), &link)?;
        let err = resolve_in(home.path(), "linked").unwrap_err();
        assert!(
            err.to_string().contains("link"),
            "symlink FilesTo destination should be refused: {err:#}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn sends_files_over_quic() -> Result<()> {
        INBOX.set(tempfile::tempdir()?).unwrap();
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let host = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            receive_into(conn, "test".into(), Arc::new(inbox)).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Desktop)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;

        let src = tempfile::tempdir()?;
        let big: Vec<u8> = (0..3 * CHUNK + 17).map(|i| (i % 251) as u8).collect();
        std::fs::write(src.path().join("big.bin"), &big)?;
        std::fs::write(src.path().join("empty"), "")?;
        // As an older sender, then with the resume handshake (identical copy is skipped).
        assert_eq!(
            send_file(&conn, &src.path().join("big.bin"), false).await?,
            "big.bin"
        );
        assert_eq!(
            send_file(&conn, &src.path().join("big.bin"), true).await?,
            "big.bin"
        );
        // A different file with the same name is saved alongside it without overwriting.
        let mut big2 = big.clone();
        big2[0] ^= 0xff;
        std::fs::write(src.path().join("big.bin"), &big2)?;
        assert_eq!(
            send_file(&conn, &src.path().join("big.bin"), true).await?,
            "big (1).bin"
        );
        assert_eq!(
            send_file(&conn, &src.path().join("empty"), true).await?,
            "empty"
        );
        assert!(send_file(&conn, src.path(), true).await.is_err());

        // A sender that stops early leaves nothing behind.
        let (mut send, mut recv) = conn.open_bi().await?;
        let header = Upload {
            name: "short.txt".into(),
            bytes: 10,
        };
        proto::write_msg(&mut send, &header).await?;
        send.write_all(b"abc").await?;
        send.finish()?;
        assert!(matches!(
            proto::read_msg::<UploadReply>(&mut recv).await?,
            Some(UploadReply::Failed(_))
        ));

        conn.close(0u32.into(), b"done");
        host.await?;
        let dir = inbox()?;
        assert_eq!(std::fs::read(dir.join("big.bin"))?, big);
        assert_eq!(std::fs::read(dir.join("big (1).bin"))?, big2);
        assert_eq!(std::fs::read(dir.join("empty"))?, b"");
        let mut names: Vec<_> = std::fs::read_dir(&dir)?
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["big (1).bin", "big.bin", "empty"]);
        Ok(())
    }

    #[tokio::test]
    async fn compresses_upload_only_when_the_receiver_agrees() -> Result<()> {
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let data = vec![42; CHUNK];
        let source = tempfile::tempdir()?;
        let path = source.path().join("data.bin");
        std::fs::write(&path, &data)?;
        let host = tokio::spawn(async move {
            let conn = server.accept().await.context("no client")?.await?;
            for compressed in [false, true] {
                let (mut send, mut recv) = conn.accept_bi().await?;
                // Read the upload header as a host without compression would.
                let (header, resume): (Upload, Option<UploadResume>) =
                    proto::read_msg_with(&mut recv)
                        .await?
                        .context("no upload")?;
                assert!(resume.is_some());
                assert_eq!(header.bytes, CHUNK as u64);
                reply_resume(&mut send, 0, compressed).await?;
                let payload = recv.read_to_end(CHUNK).await?;
                if compressed {
                    assert!(payload.len() < CHUNK / 10);
                    let wire_header = u32::from_le_bytes(payload[..4].try_into()?);
                    assert_eq!(wire_header, COMPRESSED_CHUNK | (payload.len() - 4) as u32);
                    let mut decoded = vec![0; CHUNK];
                    decode_chunk(&payload[4..], &mut decoded)?;
                    assert_eq!(decoded, data);
                } else {
                    assert_eq!(payload, data);
                }
                proto::write_msg(&mut send, &UploadReply::Saved { name: header.name }).await?;
                send.finish()?;
                let _ = send.stopped().await;
            }
            anyhow::Ok(())
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        for _ in 0..2 {
            assert_eq!(send_file(&conn, &path, true).await?, "data.bin");
        }
        host.await??;
        Ok(())
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn active_in(dir: &Path) -> bool {
        active().iter().any(|p| p.starts_with(dir))
    }

    #[tokio::test]
    async fn resumes_after_the_connection_drops() -> Result<()> {
        let inbox = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let _unrelated = Claim::wait(other.path().join(format!("{PART_PREFIX}other.part")))
            .await
            .context("could not claim unrelated part")?;
        let dir = inbox.path().to_path_buf();
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        tokio::spawn(async move {
            while let Some(incoming) = server.accept().await {
                let conn = incoming.await.unwrap();
                let dir = dir.clone();
                tokio::spawn(async move {
                    let folder = Arc::new(move || anyhow::Ok(dir.clone()));
                    receive_into(conn, "laptop".into(), folder).await
                });
            }
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let src = tempfile::tempdir()?;
        let path = src.path().join("disk.img");
        let data: Vec<u8> = (0..5 * CHUNK + 3).map(|i| (i % 253) as u8).collect();
        std::fs::write(&path, &data)?;
        let key = file_key(&path, &std::fs::metadata(&path)?).unwrap();

        // The first attempt gets half the file across, then the connection drops.
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        let header = Upload {
            name: "disk.img".into(),
            bytes: data.len() as u64,
        };
        proto::write_msg_with(&mut send, &header, &Some(UploadResume { key })).await?;
        assert!(matches!(
            proto::read_msg(&mut recv).await?,
            Some(UploadReply::Resume { offset: 0 })
        ));
        let half = data.len() / 2;
        send.write_all(&data[..half]).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        conn.close(0u32.into(), b"dropped");

        // The host keeps the part and records how much of it is on disk.
        let mark = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(mark) = names(inbox.path())
                    .into_iter()
                    .find(|n| n.ends_with(".resume"))
                    && !active_in(inbox.path())
                {
                    return std::fs::read_to_string(inbox.path().join(mark)).unwrap();
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await?;
        assert_eq!(mark, half.to_string());
        assert!(!names(inbox.path()).contains(&"disk.img".to_string()));

        // The next attempt continues from there and leaves only the file.
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        assert_eq!(send_file(&conn, &path, true).await?, "disk.img");
        assert_eq!(std::fs::read(inbox.path().join("disk.img"))?, data);
        assert_eq!(names(inbox.path()), ["disk.img"]);
        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[cfg(unix)]
    /// A multi-gigabyte file over loopback QUIC, through many checkpoints:
    /// `ORD_BIG_DIR=/path/on/disk ORD_BIG_GB=4 cargo test --release large_file -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "writes gigabytes; set ORD_BIG_DIR to a folder on a real disk"]
    async fn sends_a_large_file() -> Result<()> {
        let root = PathBuf::from(std::env::var("ORD_BIG_DIR").context("set ORD_BIG_DIR")?);
        let gb: u64 = std::env::var("ORD_BIG_GB").map_or(Ok(4), |v| v.parse())?;
        let work = tempfile::tempdir_in(&root)?;
        let inbox = work.path().join("inbox");
        std::fs::create_dir(&inbox)?;
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let dir = inbox.clone();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let folder = Arc::new(move || anyhow::Ok(dir.clone()));
            receive_into(conn, "laptop".into(), folder).await
        });
        let path = work.path().join("big.img");
        {
            // Sparse, apart from a marker every 512 MB to check the copy by.
            let file = std::fs::File::create(&path)?;
            file.set_len(gb << 30)?;
            for i in 0..(gb * 2) {
                std::os::unix::fs::FileExt::write_all_at(&file, &i.to_le_bytes(), i << 29)?;
            }
        }
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let started = Instant::now();
        assert_eq!(send_file(&conn, &path, true).await?, "big.img");
        let secs = started.elapsed().as_secs_f64();
        eprintln!(
            "{gb} GB in {secs:.1} s, {}/s",
            size(((gb << 30) as f64 / secs) as u64)
        );
        let copy = std::fs::File::open(inbox.join("big.img"))?;
        assert_eq!(copy.metadata()?.len(), gb << 30);
        for i in 0..(gb * 2) {
            let mut b = [0u8; 8];
            std::os::unix::fs::FileExt::read_exact_at(&copy, &mut b, i << 29)?;
            assert_eq!(u64::from_le_bytes(b), i);
        }
        assert_eq!(names(&inbox), ["big.img"]);
        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[test]
    fn sweeps_only_old_parts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let old = std::time::SystemTime::now() - KEEP_PARTS - Duration::from_secs(60);
        for name in [
            ".ord-a.part",
            ".ord-a.resume",
            ".ord-b.part",
            ".ord-c.txt",
            "x.part",
        ] {
            let file = std::fs::File::create(dir.path().join(name))?;
            if name != ".ord-b.part" {
                file.set_modified(old)?;
            }
        }
        sweep(dir.path());
        assert_eq!(names(dir.path()), [".ord-b.part", ".ord-c.txt", "x.part"]);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reserves_space_up_front() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = tempfile::tempfile_in(dir.path())?;
        reserve(&file, dir.path(), 0, 1 << 20)?;
        assert_eq!(file.metadata()?.len(), 1 << 20);
        // Far more than any disk holds.
        assert!(reserve(&file, dir.path(), 0, 1 << 60).is_err());
        Ok(())
    }

    #[test]
    fn estimates_time_left() {
        assert_eq!(time_left(100, 0.0), "");
        assert_eq!(time_left(100, 10.0), ", about 10 s left");
        assert_eq!(time_left(600, 10.0), ", about 1 min left");
        assert_eq!(time_left(36_000 * 3, 10.0), ", about 3.0 h left");
        assert_eq!(format_eta(45), "about 45 s left");
        assert_eq!(format_eta(125), "about 3 min left");
    }

    #[test]
    fn transfer_tracker_registers_updates_and_cleans_up_on_drop() {
        let mut tracker = TransferTracker::start(
            Direction::Incoming,
            "laptop",
            "movie.mkv",
            "/home/me/Downloads",
            0,
            1000,
        );
        let id = tracker.id;
        assert!(active_transfers().iter().any(|t| {
            t.id == id
                && t.direction == Direction::Incoming
                && t.peer == "laptop"
                && t.file == "movie.mkv"
                && t.folder == "/home/me/Downloads"
                && t.done == 0
                && t.total == 1000
        }));
        // Backdate last_update so update() computes rate and ETA immediately.
        tracker.last_update = (Instant::now() - Duration::from_secs(1), 0);
        tracker.update(250);
        let snap = active_transfers().into_iter().find(|t| t.id == id).unwrap();
        assert_eq!(snap.done, 250);
        assert!(snap.bytes_per_sec > 0);
        assert!(snap.eta_secs.is_some());
        drop(tracker);
        assert!(!active_transfers().iter().any(|t| t.id == id));
    }

    #[test]
    fn folder_progress_tracks_whole_folder_percent_and_eta_across_files() {
        let progress = FolderProgress::start("Photos/".into(), "sending", 1000, 4);
        // Resumed bytes advance completion without inflating measured speed.
        progress.add_resumed(200);
        {
            let mut inner = progress.inner.lock().unwrap();
            inner.last_log = Instant::now() - Duration::from_secs(2);
            inner.done_bytes += 200;
            let line = inner
                .maybe_format_progress()
                .expect("should format progress");
            assert!(
                line.starts_with("sending Photos/: 40%, 400 B of 1000 B, "),
                "unexpected line: {line}"
            );
            assert!(
                line.contains("about 6 s left") || line.contains("about 7 s left"),
                "expected whole-folder ETA (~6-7 s left), got: {line}"
            );
            let done_line = inner.format_complete().expect("should format 100%");
            assert!(
                done_line.starts_with("sending Photos/: 100%, 1000 B of 1000 B"),
                "unexpected completion line: {done_line}"
            );
        }
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(size(512), "512 B");
        assert_eq!(size(1536), "1.5 KB");
        assert_eq!(size(5 * 1024 * 1024 * 1024), "5.0 GB");
    }

    #[test]
    fn skips_compression_for_already_compressed_media_and_archives() {
        for name in [
            "movie.mp4",
            "CLIP.MP4",
            "episode.mkv",
            "archive.zip",
            "comics/issue.cbz",
            "photo.JPG",
            "audio.flac",
            "doc.pdf",
            "disk.iso",
            "bundle.tar.gz",
        ] {
            assert!(
                !should_compress(name),
                "expected {name} to skip compression"
            );
        }
        for name in [
            "notes.txt",
            "src/main.rs",
            "data.json",
            "dump.sql",
            "server.log",
            "README",
            "image.bmp",
            "raw.wav",
        ] {
            assert!(should_compress(name), "expected {name} to use compression");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parses_user_mounts_from_proc_mounts() {
        let sample = "\
/dev/nvme0n1p2 / ext4 rw,relatime 0 0
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
tmpfs /run tmpfs rw,nosuid,nodev 0 0
/dev/nvme0n1p1 /boot/efi vfat rw 0 0
/dev/sda1 /media/me/My\\040Drive exfat rw 0 0
/dev/sdb1 /mnt/backup ext4 rw 0 0
/dev/sdc1 /data btrfs rw 0 0
/dev/mapper/bitlk-6943d449 /run/media/me/New\\040Volume ntfs3 rw,nosuid,nodev 0 0
portal /run/user/1000/doc fuse.portal rw 0 0
";
        let mounts = parse_proc_mounts(sample);
        assert_eq!(
            mounts,
            vec![
                PathBuf::from("/data"),
                PathBuf::from("/media/me/My Drive"),
                PathBuf::from("/mnt/backup"),
                PathBuf::from("/run/media/me/New Volume"),
            ]
        );
    }

    #[test]
    fn list_folders_includes_mounted_drives() -> Result<()> {
        let list = list_folders(None)?;
        let drives = mounted_drives();
        assert!(!drives.is_empty());
        for drive in drives {
            assert!(list.places.contains(&drive.display().to_string()));
        }
        Ok(())
    }

    #[test]
    fn list_dir_returns_folders_and_files_excluding_hidden() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("Photos"))?;
        std::fs::create_dir(dir.path().join(".hidden_dir"))?;
        std::fs::write(dir.path().join("notes.txt"), b"hello")?;
        std::fs::write(dir.path().join(".secret"), b"nope")?;

        let (folders, files, _) = list_dir(Some(&dir.path().display().to_string()))?;
        assert_eq!(folders.folders, vec!["Photos"]);
        assert_eq!(
            files.files,
            vec![RemoteFile {
                name: "notes.txt".into(),
                bytes: 5,
            }]
        );
        Ok(())
    }

    /// Folders with their dates, and files with their sizes and dates.
    type Listed = (Vec<(String, i64)>, Vec<(String, u64, i64)>);

    /// Lists `dir` as `list_dir` should, asking for each entry's metadata by path.
    fn list_by_path(dir: &Path) -> Listed {
        let (mut folders, mut files) = (Vec::new(), Vec::new());
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(meta) = std::fs::metadata(entry.path()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let modified = meta.modified().unwrap();
            let date = modified.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
            if meta.is_dir() {
                folders.push((name, date));
            } else if meta.is_file() {
                files.push((name, meta.len(), date));
            }
        }
        folders.sort_by_cached_key(|(name, _)| name.to_lowercase());
        files.sort_by_cached_key(|(name, ..)| name.to_lowercase());
        (folders, files)
    }

    fn listed(dir: &Path) -> Listed {
        let (folders, files, dates) = list_dir(Some(&dir.display().to_string())).unwrap();
        let folders = folders.folders.into_iter().zip(dates.folders).collect();
        let files = files.files.into_iter().zip(dates.files);
        (
            folders,
            files.map(|(f, date)| (f.name, f.bytes, date)).collect(),
        )
    }

    #[cfg(windows)]
    fn link_dir(target: &Path, link: &Path) {
        // Unlike a symlink, a junction needs no privilege.
        use std::os::windows::process::CommandExt;
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([link, target])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    #[cfg(unix)]
    fn link_dir(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    /// False when Windows doesn't let this user make symlinks.
    fn link_file(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        return std::os::windows::fs::symlink_file(target, link).is_ok();
        #[cfg(unix)]
        return std::os::unix::fs::symlink(target, link).is_ok();
    }

    #[test]
    fn list_dir_matches_each_entrys_own_metadata() -> Result<()> {
        let outside = tempfile::tempdir()?;
        let old = std::time::SystemTime::now() - Duration::from_secs(90_000);
        let target = outside.path().join("target.bin");
        std::fs::write(&target, vec![1; 4321])?;
        std::fs::File::options()
            .write(true)
            .open(&target)?
            .set_modified(old)?;
        std::fs::create_dir(outside.path().join("album"))?;
        std::fs::create_dir(outside.path().join("gone"))?;

        let dir = tempfile::tempdir()?;
        let at = |name: &str| dir.path().join(name);
        for (name, bytes) in [
            ("b.txt", 7),
            ("A.txt", 70_000),
            ("empty", 0),
            (".secret", 3),
        ] {
            std::fs::write(at(name), vec![0; bytes])?;
        }
        std::fs::File::options()
            .write(true)
            .open(at("b.txt"))?
            .set_modified(old)?;
        std::fs::create_dir(at("Zoo"))?;
        std::fs::create_dir(at("apes"))?;
        std::fs::create_dir(at(".cache"))?;
        std::fs::hard_link(&target, at("hard.bin"))?;
        link_dir(&outside.path().join("album"), &at("linked folder"));
        link_dir(&outside.path().join("gone"), &at("broken folder"));
        std::fs::remove_dir(outside.path().join("gone"))?;
        let symlinks = link_file(&target, &at("linked.bin"));
        if symlinks {
            assert!(link_file(
                &outside.path().join("nothing"),
                &at("broken.bin")
            ));
        }

        let (folders, files) = listed(dir.path());
        assert_eq!((folders.clone(), files.clone()), list_by_path(dir.path()));
        let folders: Vec<_> = folders.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(folders, ["apes", "linked folder", "Zoo"]);
        let files: Vec<_> = files
            .iter()
            .map(|(name, n, _)| (name.as_str(), *n))
            .collect();
        let mut expected = vec![("A.txt", 70_000), ("b.txt", 7), ("empty", 0)];
        expected.push(("hard.bin", 4321));
        if symlinks {
            expected.push(("linked.bin", 4321));
        }
        assert_eq!(files, expected);
        Ok(())
    }

    #[test]
    fn list_dir_shows_the_size_of_a_new_file_still_being_written() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut file = std::fs::File::create(dir.path().join("download.bin"))?;
        file.write_all(&[1; 5000])?;
        assert_eq!(listed(dir.path()).1[0].1, 5000);
        Ok(())
    }

    #[test]
    fn list_dir_shows_when_a_folder_last_gained_a_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("inbox"))?;
        // Dates are whole seconds.
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::write(dir.path().join("inbox").join("new.txt"), b"1")?;
        let listing = listed(dir.path());
        assert_eq!(listing, list_by_path(dir.path()));
        Ok(())
    }

    /// Windows can hold names it can't open by path. They were never listed.
    #[cfg(windows)]
    #[test]
    fn list_dir_leaves_out_names_windows_cannot_open() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("ok.txt"), b"1")?;
        let verbatim = dir.path().canonicalize()?;
        for name in ["dot.", "space "] {
            std::fs::write(verbatim.join(name), b"1")?;
        }
        let listing = listed(dir.path());
        assert_eq!(listing, list_by_path(dir.path()));
        assert_eq!(listing.1.len(), 1);
        for name in ["dot.", "space "] {
            std::fs::remove_file(verbatim.join(name))?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn verifies_single_file_and_detects_hash_mismatch() -> Result<()> {
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let src = tempfile::tempdir()?;
        let path = src.path().join("check.bin");
        let data = b"hello verified world";
        std::fs::write(&path, data)?;
        let expected_hash = hash_file(&path)?;

        let host = tokio::spawn(async move {
            let conn = server.accept().await.context("no client")?.await?;
            // 1. Matching digest
            let (mut send, mut recv) = conn.accept_bi().await?;
            let (header, _): (Upload, Option<UploadResume>) = proto::read_msg_with(&mut recv)
                .await?
                .context("no header")?;
            let _ = recv.read_to_end(1024).await?;
            proto::write_msg_with(
                &mut send,
                &UploadReply::Saved { name: header.name },
                &FileDigest {
                    sha256: Some(expected_hash),
                },
            )
            .await?;
            send.finish()?;
            let _ = send.stopped().await;

            // 2. Mismatched digest
            let (mut send, mut recv) = conn.accept_bi().await?;
            let (header, _): (Upload, Option<UploadResume>) = proto::read_msg_with(&mut recv)
                .await?
                .context("no header")?;
            let _ = recv.read_to_end(1024).await?;
            let mut bad = expected_hash;
            bad[0] ^= 0xff;
            proto::write_msg_with(
                &mut send,
                &UploadReply::Saved { name: header.name },
                &FileDigest { sha256: Some(bad) },
            )
            .await?;
            send.finish()?;
            let _ = send.stopped().await;

            // 3 & 4. Older host omitting `FileDigest`
            for _ in 0..2 {
                let (mut send, mut recv) = conn.accept_bi().await?;
                let (header, _): (Upload, Option<UploadResume>) = proto::read_msg_with(&mut recv)
                    .await?
                    .context("no header")?;
                let _ = recv.read_to_end(1024).await?;
                proto::write_msg(&mut send, &UploadReply::Saved { name: header.name }).await?;
                send.finish()?;
                let _ = send.stopped().await;
            }
            anyhow::Ok(())
        });

        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;

        // 1. Matching digest succeeds with `verified = true`.
        let ok = send_once(&conn, &path, false, true, &mut 0).await?;
        assert_eq!(
            ok,
            Sent {
                name: "check.bin".into(),
                verified: true,
                skipped: false,
            }
        );

        // 2. Mismatched digest fails even when `require_verify` is false.
        let err = send_once(&conn, &path, false, false, &mut 0)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("SHA-256 mismatch"),
            "unexpected error: {err:#}"
        );

        // 3. Older host succeeds when `require_verify` is false (`verified = false`).
        let legacy = send_once(&conn, &path, false, false, &mut 0).await?;
        assert_eq!(
            legacy,
            Sent {
                name: "check.bin".into(),
                verified: false,
                skipped: false,
            }
        );

        // 4. Older host fails when `require_verify` is true.
        let err = send_once(&conn, &path, false, true, &mut 0)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("does not support file verification"),
            "unexpected error: {err:#}"
        );

        conn.close(0u32.into(), b"done");
        host.await??;
        Ok(())
    }

    #[tokio::test]
    async fn corrupted_resumed_part_is_caught_by_verification() -> Result<()> {
        let inbox = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let _unrelated = Claim::wait(other.path().join(format!("{PART_PREFIX}other.part")))
            .await
            .context("could not claim unrelated part")?;
        let dir = inbox.path().to_path_buf();
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        tokio::spawn(async move {
            while let Some(incoming) = server.accept().await {
                let conn = incoming.await.unwrap();
                let dir = dir.clone();
                tokio::spawn(async move {
                    let folder = Arc::new(move || anyhow::Ok(dir.clone()));
                    receive_into(conn, "laptop".into(), folder).await
                });
            }
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let src = tempfile::tempdir()?;
        let path = src.path().join("resumed.bin");
        let data: Vec<u8> = (0..3 * CHUNK + 19).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data)?;
        let key = file_key(&path, &std::fs::metadata(&path)?).unwrap();

        // Send half, then drop the connection.
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        let header = Upload {
            name: "resumed.bin".into(),
            bytes: data.len() as u64,
        };
        proto::write_msg_with(&mut send, &header, &Some(UploadResume { key })).await?;
        assert!(matches!(
            proto::read_msg(&mut recv).await?,
            Some(UploadReply::Resume { offset: 0 })
        ));
        let half = data.len() / 2;
        send.write_all(&data[..half]).await?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        conn.close(0u32.into(), b"dropped");

        // Wait for the host to finish checkpointing the part file.
        let part_name = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let list = names(inbox.path());
                if list.iter().any(|n| n.ends_with(".resume"))
                    && !active_in(inbox.path())
                    && let Some(part) = list.into_iter().find(|n| n.ends_with(".part"))
                {
                    return part;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await?;

        // Corrupt the first byte of the saved partial file on disk.
        let part_path = inbox.path().join(part_name);
        let mut part_bytes = std::fs::read(&part_path)?;
        part_bytes[0] ^= 0xff;
        std::fs::write(&part_path, &part_bytes)?;

        // Resuming must detect the SHA-256 mismatch between original and saved copy.
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let err = send_file(&conn, &path, true).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("SHA-256 mismatch"),
            "unexpected error: {err:#}"
        );
        conn.close(0u32.into(), b"done");
        Ok(())
    }

    static HELD: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    /// Keeps `SendHash` from reading a file, as a very slow disk would.
    struct Hold(PathBuf);

    impl Hold {
        fn new(path: &Path) -> Self {
            HELD.lock().unwrap().push(path.to_path_buf());
            Self(path.to_path_buf())
        }
    }

    impl Drop for Hold {
        fn drop(&mut self) {
            HELD.lock().unwrap().retain(|p| p != &self.0);
        }
    }

    pub(super) fn hold_hash(path: &Path) {
        while HELD.lock().unwrap().iter().any(|p| p == path) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Resumes a half-sent file whose first half can't be hashed until the
    /// host has saved the file and `meanwhile` ran.
    async fn resume_with_held_hash(
        name: &str,
        meanwhile: impl FnOnce(&Path, usize),
    ) -> Result<Sent> {
        let dir = tempfile::tempdir()?;
        let inbox = dir.path().join("inbox");
        std::fs::create_dir(&inbox)?;
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let to = inbox.clone();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let folder = Arc::new(move || anyhow::Ok(to.clone()));
            receive_into(conn, "laptop".into(), folder).await
        });
        let path = dir.path().join(name);
        let data: Vec<u8> = (0..5 * CHUNK + 3).map(|i| (i % 253) as u8).collect();
        std::fs::write(&path, &data)?;
        let half = data.len() / 2;
        let key = file_key(&path, &std::fs::metadata(&path)?).unwrap();
        let id = part_id("laptop", &key, name, data.len() as u64);
        let part = inbox.join(format!("{PART_PREFIX}{id}.part"));
        std::fs::write(&part, &data[..half])?;
        std::fs::write(part.with_extension("resume"), half.to_string())?;

        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let hold = Hold::new(&path);
        let sending = {
            let (conn, path) = (conn.clone(), path.clone());
            tokio::spawn(async move { send_once(&conn, &path, true, true, &mut 0).await })
        };
        tokio::time::timeout(Duration::from_secs(20), async {
            while names(&inbox) != [name] {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("the rest of the file waited for the hash")?;
        assert_eq!(std::fs::read(inbox.join(name))?, data);
        assert!(!sending.is_finished(), "reported before it was verified");
        meanwhile(&path, half);
        drop(hold);
        let sent = sending.await?;
        conn.close(0u32.into(), b"done");
        sent
    }

    #[tokio::test]
    async fn resume_sends_the_rest_before_the_earlier_part_is_hashed() -> Result<()> {
        // Raw, then compressed.
        for name in ["film.mp4", "disk.img"] {
            let sent = resume_with_held_hash(name, |_, _| {}).await?;
            assert!(sent.verified && !sent.skipped);
        }
        Ok(())
    }

    #[tokio::test]
    async fn resume_rejects_a_file_edited_while_it_is_hashed() {
        // In the part the host had, then in the part just sent.
        for in_rest in [false, true] {
            let err = resume_with_held_hash("film.mp4", |path, half| {
                let mut data = std::fs::read(path).unwrap();
                data[if in_rest { half + 1 } else { 1 }] ^= 0xff;
                std::fs::write(path, data).unwrap();
            })
            .await
            .unwrap_err();
            assert!(format!("{err:#}").contains("SHA-256 mismatch"), "{err:#}");
        }
    }

    #[tokio::test]
    async fn resume_fails_when_the_earlier_part_can_no_longer_be_read() {
        let err = resume_with_held_hash("film.mp4", |path, _| {
            std::fs::write(path, "short").unwrap();
        })
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("to verify it"), "{err:#}");
    }

    #[tokio::test]
    async fn send_hash_covers_the_whole_file_however_far_it_falls_behind() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("data");
        let data: Vec<u8> = (0..12 * RAW_CHUNK + 17).map(|i| (i % 249) as u8).collect();
        std::fs::write(&path, &data)?;
        let whole = hash_file(&path)?;
        let bytes = data.len() as u64;
        for offset in [0, 1, RAW_CHUNK + 5, data.len() - 1, data.len()] {
            // The hash of the first `offset` bytes is done after this many chunks.
            for ready_after in [0, 1, 11, 99] {
                let mut hold = Some(Hold::new(&path));
                let mut hash = SendHash::start(&path, offset as u64);
                let mut sent = offset;
                for (i, chunk) in data[offset..].chunks(RAW_CHUNK).enumerate() {
                    if i == ready_after {
                        hold = None;
                        while let SendHashState::Behind { task, .. } = &hash.state
                            && !task.is_finished()
                        {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    }
                    sent += chunk.len();
                    hash.sent(chunk, sent as u64).await?;
                    // Close behind, it goes on with the bytes being sent.
                    if i == ready_after && i < 8 {
                        assert!(matches!(hash.state, SendHashState::Current(_)));
                    }
                }
                drop(hold);
                assert_eq!(hash.finish(bytes).await?, whole, "{offset} {ready_after}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn allows_an_older_sender_time_to_hash_what_the_part_holds() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut part = Part::open(dir.path(), None, 0).await?;
        for (written, extra) in [(0, 0), (4 << 30, 819), (u64::MAX, 3600)] {
            part.written = written;
            part.wait_for_sender_hash();
            assert_eq!(part.first_wait, STALL + Duration::from_secs(extra));
        }
        Ok(())
    }

    #[tokio::test]
    async fn skips_already_transferred_identical_file_and_keeps_different_file() -> Result<()> {
        let inbox = tempfile::tempdir()?;
        let dir = inbox.path().to_path_buf();
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let folder = Arc::new(move || anyhow::Ok(dir.clone()));
            receive_into(conn, "laptop".into(), folder).await;
        });

        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;

        let src = tempfile::tempdir()?;
        let path = src.path().join("photo.bin");
        let original = b"same-size-original-payload";
        std::fs::write(&path, original)?;

        // First send transfers the file.
        let first = send_once(&conn, &path, true, true, &mut 0).await?;
        assert_eq!(
            first,
            Sent {
                name: "photo.bin".into(),
                verified: true,
                skipped: false,
            }
        );

        // Second send of the identical file skips it without creating a duplicate.
        let second = send_once(&conn, &path, true, true, &mut 0).await?;
        assert_eq!(
            second,
            Sent {
                name: "photo.bin".into(),
                verified: true,
                skipped: true,
            }
        );
        assert_eq!(names(inbox.path()), ["photo.bin"]);

        // Same name and same length, but different bytes: must transfer and save as `photo (1).bin`.
        let modified = b"same-size-MODIFIED-payload";
        assert_eq!(modified.len(), original.len());
        std::fs::write(&path, modified)?;
        let third = send_once(&conn, &path, true, true, &mut 0).await?;
        assert_eq!(
            third,
            Sent {
                name: "photo (1).bin".into(),
                verified: true,
                skipped: false,
            }
        );
        assert_eq!(std::fs::read(inbox.path().join("photo.bin"))?, original);
        assert_eq!(std::fs::read(inbox.path().join("photo (1).bin"))?, modified);

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[test]
    fn speed_limit_defaults_to_unlimited_and_parses_mbps() -> Result<()> {
        set_speed_limit_bytes_per_sec(None);
        assert_eq!(speed_limit_bytes_per_sec(), None);
        assert_eq!(parse_speed_limit_mbps(0.0)?, None);
        assert_eq!(parse_speed_limit_mbps(10.0)?, Some(10 * 1024 * 1024));
        assert!(parse_speed_limit_mbps(-1.0).is_err());
        assert!(parse_speed_limit_mbps(f64::NAN).is_err());
        assert!(parse_speed_limit_mbps(f64::INFINITY).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn rate_limiter_enforces_cap_and_leaves_unlimited_unthrottled() {
        // Unlimited completes immediately.
        let mut unlimited = RateLimiter::new(0);
        assert_eq!(unlimited.raw_chunk_size(CHUNK), CHUNK);
        let t0 = Instant::now();
        unlimited.pace(10 * 1024 * 1024).await;
        assert!(t0.elapsed() < Duration::from_millis(50));

        // 400 KB/s cap for 40 KB should take ~100 ms.
        let mut limited = RateLimiter::new(400_000);
        let t1 = Instant::now();
        limited.pace(20_000).await;
        limited.pace(20_000).await;
        assert!(
            t1.elapsed() >= Duration::from_millis(75),
            "expected rate limiter to pace transfer, elapsed={:?}",
            t1.elapsed()
        );
    }

    #[tokio::test]
    async fn multipath_striped_upload_uses_two_connections_and_verifies_sha256() -> Result<()> {
        let inbox = tempfile::tempdir()?;
        let source = tempfile::tempdir()?;
        let path = source.path().join("archive.bin");
        // 5 MB payload mixing compressible and pseudo-random segments.
        let mut data = vec![0u8; 5 * 1024 * 1024 + 12345];
        for (i, b) in data.iter_mut().enumerate() {
            *b = if (i / (256 * 1024)) % 2 == 0 {
                (i % 17) as u8
            } else {
                ((i.wrapping_mul(2654435761)) >> 24) as u8
            };
        }
        std::fs::write(&path, &data)?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let dir = inbox.path().to_path_buf();
        let host = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            for _ in 0..2 {
                if let Some(incoming) = server.accept().await
                    && let Ok(conn) = incoming.await
                {
                    let dir = dir.clone();
                    tasks.spawn(async move {
                        let folder = Arc::new(move || anyhow::Ok(dir.clone()));
                        receive_into(conn, "laptop".into(), folder).await;
                    });
                }
            }
            while tasks.join_next().await.is_some() {}
        });

        let client1 = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let client2 = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn1 = client1.connect(addr, net::CERT_NAME)?.await?;
        let conn2 = client2.connect(addr, net::CERT_NAME)?.await?;

        let mut reached = 0;
        let sent = send_once_multipath(
            &[conn1.clone(), conn2.clone()],
            &path,
            true,
            true,
            MULTIPATH_MIN_BYTES,
            &mut reached,
        )
        .await?;
        assert_eq!(
            sent,
            Sent {
                name: "archive.bin".into(),
                verified: true,
                skipped: false,
            }
        );
        assert_eq!(reached, data.len() as u64);
        assert_eq!(std::fs::read(inbox.path().join("archive.bin"))?, data);

        // Sending the exact same file again skips via SHA-256 duplicate check.
        let skipped = send_once_multipath(
            &[conn1.clone(), conn2.clone()],
            &path,
            true,
            true,
            MULTIPATH_MIN_BYTES,
            &mut 0,
        )
        .await?;
        assert_eq!(
            skipped,
            Sent {
                name: "archive.bin".into(),
                verified: true,
                skipped: true,
            }
        );

        conn1.close(0u32.into(), b"done");
        conn2.close(0u32.into(), b"done");
        host.await?;
        Ok(())
    }

    #[tokio::test]
    async fn multipath_striped_upload_survives_secondary_lane_dropping() -> Result<()> {
        let inbox = tempfile::tempdir()?;
        let source = tempfile::tempdir()?;
        // Already compressed, so blocks cross the network at full size.
        let path = source.path().join("video.mp4");
        let data: Vec<u8> = (0..(4 * 1024 * 1024 + 500))
            .map(|i| ((i * 31 + 7) % 251) as u8)
            .collect();
        std::fs::write(&path, &data)?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let dir = inbox.path().to_path_buf();
        let host = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            let first = server.accept().await.unwrap().await.unwrap();
            tasks.spawn(async move {
                let folder = Arc::new(move || anyhow::Ok(dir.clone()));
                receive_into(first, "laptop".into(), folder).await;
            });
            // The second path drops after taking a whole block, which the
            // sender has written by then but the host never saves.
            let second = server.accept().await.unwrap().await.unwrap();
            tasks.spawn(async move {
                let (_send, mut recv) = second.accept_bi().await.unwrap();
                let mut taken = vec![0u8; STRIPE_BLOCK + 256];
                let _ = recv.read_exact(&mut taken).await;
                second.close(0u32.into(), b"wifi dropped");
            });
            while tasks.join_next().await.is_some() {}
        });

        let client1 = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let client2 = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn1 = client1.connect(addr, net::CERT_NAME)?.await?;
        let conn2 = client2.connect(addr, net::CERT_NAME)?.await?;

        let sent = send_once_multipath(
            &[conn1.clone(), conn2.clone()],
            &path,
            true,
            true,
            MULTIPATH_MIN_BYTES,
            &mut 0,
        )
        .await?;
        assert_eq!(
            sent,
            Sent {
                name: "video.mp4".into(),
                verified: true,
                skipped: false,
            }
        );
        assert_eq!(std::fs::read(inbox.path().join("video.mp4"))?, data);

        conn1.close(0u32.into(), b"done");
        host.await?;
        Ok(())
    }
}
