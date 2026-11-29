//! Videos: a media library served to your own devices.
//!
//! The host indexes movie and TV folders into SQLite, then serves a browser
//! app at `/videos/` on the phone web app's HTTPS listener (`web.rs`), so the
//! same Tailscale identity check guards it and there are no accounts. Files
//! the browser can play are sent as they are. Others are repackaged or
//! converted by ffmpeg into fragmented MP4 as they stream.

mod api;
mod config;
mod db;
mod ffmpeg;
pub mod http;
mod media;
mod parse;
mod scan;

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::Connection;
use tokio::sync::{Notify, Semaphore};

pub use config::Config;
use http::{Body, Reply, Request, Response};
use scan::ScanStatus;

/// The browser app, embedded in the binary.
const FILES: &[(&str, &str, &[u8])] = &[
    (
        "index.html",
        "text/html; charset=utf-8",
        include_bytes!("../../web/videos/index.html"),
    ),
    (
        "app.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/videos/app.js"),
    ),
    (
        "lib.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/videos/lib.js"),
    ),
    (
        "player.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/videos/player.js"),
    ),
    (
        "settings.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/videos/settings.js"),
    ),
    (
        "styles.css",
        "text/css; charset=utf-8",
        include_bytes!("../../web/videos/styles.css"),
    ),
    (
        "icon.svg",
        "image/svg+xml",
        include_bytes!("../../web/videos/icon.svg"),
    ),
];

/// The address a browser opens for a host's Videos.
pub fn url(dns: &str, port: u16) -> String {
    format!("{}videos/", crate::web::url(dns, port))
}

pub struct Videos {
    dir: PathBuf,
    db: Mutex<Connection>,
    config: Mutex<Config>,
    queue: Mutex<VecDeque<i64>>,
    status: Mutex<ScanStatus>,
    /// Wakes the scan loop when libraries are queued or settings change.
    wake: Arc<Notify>,
    transcodes: AtomicUsize,
    /// Thumbnails and subtitle conversions: a few at once, one per file.
    jobs: Semaphore,
    inflight: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
}

impl Videos {
    /// Opens the library in ORD's data directory and starts scanning.
    pub fn start() -> Result<Arc<Self>> {
        let legacy = crate::settings::Settings::read()
            .map(|s| s.libraries)
            .unwrap_or_default();
        Self::open(&crate::settings::data_dir()?.join("videos"), &legacy)
    }

    /// `legacy` holds folders shared with the old launcher Video. A new
    /// library database adds them as a Movies library.
    pub fn open(dir: &Path, legacy: &[PathBuf]) -> Result<Arc<Self>> {
        for sub in ["cache/thumbs", "cache/subs"] {
            std::fs::create_dir_all(dir.join(sub))
                .with_context(|| format!("could not create {}", dir.join(sub).display()))?;
        }
        let file = dir.join("library.db");
        let fresh = !file.exists();
        let db = db::open(&file)?;
        if fresh {
            migrate_shared_folders(&db, legacy);
        }
        let videos = Arc::new(Self {
            dir: dir.to_path_buf(),
            db: Mutex::new(db),
            config: Mutex::new(Config::load(dir)?),
            queue: Mutex::default(),
            status: Mutex::default(),
            wake: Arc::new(Notify::new()),
            transcodes: AtomicUsize::new(0),
            jobs: Semaphore::new(3),
            inflight: Mutex::default(),
        });
        videos.enqueue_all();
        tokio::spawn(scan_loop(Arc::downgrade(&videos)));
        Ok(videos)
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    fn ffmpeg(&self) -> PathBuf {
        ffmpeg::binary(&self.config.lock().unwrap().ffmpeg_path, "ffmpeg")
    }

    fn ffprobe(&self) -> PathBuf {
        ffmpeg::binary(&self.config.lock().unwrap().ffprobe_path, "ffprobe")
    }

    /// Runs `work` to make `out`, unless another request is already making
    /// it or it exists by the time this one's turn comes.
    async fn job(&self, out: &Path, work: impl Future<Output = Result<()>>) -> Result<()> {
        let lock = self
            .inflight
            .lock()
            .unwrap()
            .entry(out.to_path_buf())
            .or_default()
            .clone();
        let result = async {
            let _one = lock.lock().await;
            if out.is_file() {
                return Ok(());
            }
            let _permit = self.jobs.acquire().await?;
            work.await
        }
        .await;
        let mut inflight = self.inflight.lock().unwrap();
        if Arc::strong_count(&lock) <= 2 {
            inflight.remove(out);
        }
        result
    }

    /// Answers a request under `/videos`.
    pub async fn handle(self: &Arc<Self>, req: Request) -> Response {
        let reply: Reply = match req.path.strip_prefix("/videos") {
            Some("") => Ok(Response::redirect("/videos/")),
            Some(rest) if rest.starts_with("/api/") => {
                api::route(self, &req, &rest["/api".len()..]).await
            }
            Some(rest) => Ok(static_file(rest.trim_start_matches('/'))),
            None => Ok(Response::error(404, "Not found.")),
        };
        reply.unwrap_or_else(|e| Response::error(e.status, &e.message))
    }
}

fn static_file(name: &str) -> Response {
    let name = if name.is_empty() { "index.html" } else { name };
    match FILES.iter().find(|(n, _, _)| *n == name) {
        Some((_, content_type, body)) => {
            Response::new(200, content_type, Body::Bytes(body.to_vec()))
                .with("Cache-Control", "no-cache")
        }
        None => Response::error(404, "Not found."),
    }
}

/// Folders shared under the old launcher Video become one Movies library.
fn migrate_shared_folders(db: &Connection, folders: &[PathBuf]) {
    let paths: Vec<String> = folders
        .iter()
        .filter(|p| p.is_dir())
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    if paths.is_empty() {
        return;
    }
    let result = db.execute(
        "INSERT INTO libraries (name, type, paths, created_at) VALUES ('Videos', 'movies', ?1, ?2)",
        rusqlite::params![serde_json::to_string(&paths).unwrap_or_default(), db::now()],
    );
    match result {
        Ok(_) => log::info!("videos: added your shared video folders as a Movies library"),
        Err(e) => log::warn!("videos: could not add the shared video folders: {e}"),
    }
}

/// Scans queued libraries, and every library on the configured interval.
async fn scan_loop(videos: Weak<Videos>) {
    loop {
        let Some(this) = videos.upgrade() else { return };
        this.drain().await;
        let minutes = this.config().scan_interval_minutes;
        let wake = async {
            if minutes == 0 {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(Duration::from_secs(u64::from(minutes) * 60)).await;
        };
        let woken = {
            let notified = this.wake.clone().notified_owned();
            drop(this);
            tokio::select! {
                _ = notified => false,
                _ = wake => true,
            }
        };
        if woken && let Some(this) = videos.upgrade() {
            this.enqueue_all();
        }
    }
}

#[cfg(test)]
mod tests;
