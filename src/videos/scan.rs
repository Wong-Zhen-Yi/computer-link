//! Library scanning: walks the folders, probes new or changed files and
//! removes items whose files are gone.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use futures_util::StreamExt;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use super::Videos;
use super::db::{Library, now};
use super::ffmpeg::{self, Probe};
use super::media::ExternalSub;
use super::parse::{
    IMAGE_EXTENSIONS, SUBTITLE_EXTENSIONS, VIDEO_EXTENSIONS, clean_title, extension,
    parse_episode_name, parse_movie_name, parse_season_folder, sort_title, strip_ext,
    subtitle_language,
};

const SKIP_DIRS: &[&str] = &[
    "@eadir",
    "$recycle.bin",
    "system volume information",
    "lost+found",
    ".trash",
    "#recycle",
    "sample",
    "samples",
];
const MAX_ERRORS: usize = 200;

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanStatus {
    pub running: bool,
    pub library_id: Option<i64>,
    pub library_name: Option<String>,
    pub found: usize,
    pub processed: usize,
    pub added: usize,
    pub removed: usize,
    pub errors: Vec<String>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

impl ScanStatus {
    fn error(&mut self, message: String) {
        if self.errors.len() < MAX_ERRORS {
            self.errors.push(message);
        }
    }
}

#[derive(Debug, Clone)]
struct Found {
    root: PathBuf,
    file: PathBuf,
    size: i64,
    mtime: i64,
    /// Names in the same folder.
    siblings: Arc<Vec<String>>,
}

#[derive(Debug, PartialEq)]
pub struct Described {
    pub kind: &'static str,
    pub title: String,
    pub year: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub series: Option<String>,
    pub series_year: Option<i64>,
    pub series_folder: Option<PathBuf>,
}

fn name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// What a file is, from its name and the folders between it and the
/// library root.
pub fn describe(movies: bool, root: &Path, file: &Path) -> Described {
    let rel = file.strip_prefix(root).unwrap_or(file);
    let dirs: Vec<String> = rel
        .parent()
        .map(|p| p.iter().map(|c| c.to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    let file_name = name(file);

    if movies {
        let mut info = parse_movie_name(&file_name);
        // "Movies/Heat (1995)/heat.1080p.mkv": the folder usually carries the
        // clean title and year.
        if let Some(parent) = dirs.last() {
            let from_dir = parse_movie_name(parent);
            if from_dir.year.is_some() && (info.year.is_none() || info.year == from_dir.year) {
                info = from_dir;
            }
        }
        return Described {
            kind: "movie",
            title: info.title,
            year: info.year,
            season: None,
            episode: None,
            series: None,
            series_year: None,
            series_folder: None,
        };
    }

    let ep = parse_episode_name(&file_name);
    let mut season = ep.season;
    let (mut series, series_year, series_folder) = if let Some(first) = dirs.first() {
        // Shows/<Series>/<Season N>/file or Shows/<Series>/file
        let parsed = parse_movie_name(first);
        for dir in dirs.iter().skip(1).rev() {
            if season.is_some() {
                break;
            }
            season = parse_season_folder(dir);
        }
        (Some(parsed.title), parsed.year, Some(root.join(first)))
    } else {
        (ep.series.clone(), ep.year, None)
    };
    if series.as_deref().is_none_or(str::is_empty) {
        series = Some(clean_title(strip_ext(&file_name)));
    }
    let series = series.unwrap_or_default();
    if season.is_none() && ep.episode.is_some() {
        season = Some(1);
    }
    let mut title = ep.episode_title.clone().unwrap_or_default();
    if title.is_empty() || sort_title(&title) == sort_title(&series) {
        title = match ep.episode {
            Some(n) => format!("Episode {n}"),
            None => strip_ext(&file_name).to_string(),
        };
    }
    Described {
        kind: "episode",
        title,
        year: series_year,
        season,
        episode: ep.episode,
        series: Some(series),
        series_year,
        series_folder,
    }
}

pub fn is_inside(root: &Path, file: &Path) -> bool {
    file.strip_prefix(root)
        .is_ok_and(|rel| !rel.as_os_str().is_empty())
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<Found>, errors: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries.filter_map(Result::ok).collect::<Vec<_>>(),
        Err(e) => {
            errors.push(format!("{}: {e}", dir.display()));
            return;
        }
    };
    let names = Arc::new(
        entries
            .iter()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
    );
    for entry in &entries {
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        if entry_name.starts_with('.') {
            continue;
        }
        let full = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if !SKIP_DIRS.contains(&entry_name.to_lowercase().as_str()) {
                walk(root, &full, out, errors);
            }
            continue;
        }
        if !(kind.is_file() || kind.is_symlink()) {
            continue;
        }
        if !VIDEO_EXTENSIONS.contains(&extension(&entry_name).as_str()) {
            continue;
        }
        let stem = strip_ext(&entry_name).to_lowercase();
        if stem == "sample"
            || ["-sample", ".sample", "_sample", " sample"]
                .iter()
                .any(|s| stem.ends_with(s))
        {
            continue;
        }
        if full.to_str().is_none() {
            errors.push(format!("{}: the name is not valid Unicode", full.display()));
            continue;
        }
        match std::fs::metadata(&full) {
            Ok(meta) if meta.is_file() => out.push(Found {
                root: root.to_path_buf(),
                file: full,
                size: meta.len() as i64,
                mtime: meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_millis() as i64),
                siblings: names.clone(),
            }),
            Ok(_) => {}
            Err(e) => errors.push(format!("{}: {e}", full.display())),
        }
    }
}

fn find_subtitles(f: &Found) -> Vec<ExternalSub> {
    let file_name = name(&f.file);
    let base = strip_ext(&file_name);
    let dir = f.file.parent().unwrap_or(Path::new(""));
    f.siblings
        .iter()
        .filter(|n| SUBTITLE_EXTENSIONS.contains(&extension(n).as_str()) && n.starts_with(base))
        .map(|n| {
            let (lang, forced) = subtitle_language(base, n);
            ExternalSub {
                path: dir.join(n).to_string_lossy().into_owned(),
                lang,
                forced,
                format: extension(n),
            }
        })
        .collect()
}

fn find_image(dir: &Path, bases: &[String]) -> Option<String> {
    let names: HashMap<String, String> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            (n.to_lowercase(), n)
        })
        .collect();
    for base in bases {
        for ext in IMAGE_EXTENSIONS {
            if let Some(hit) = names.get(&format!("{base}.{ext}").to_lowercase()) {
                return Some(dir.join(hit).to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn find_poster(f: &Found, movies: bool) -> Option<String> {
    let dir = f.file.parent()?;
    let file_name = name(&f.file);
    let base = strip_ext(&file_name);
    let own = [
        base.to_string(),
        format!("{base}-poster"),
        format!("{base}-thumb"),
    ];
    if let Some(hit) = find_image(dir, &own) {
        return Some(hit);
    }
    // Generic folder art belongs to the movie only when it has its own folder.
    if movies && dir != f.root {
        let generic = ["poster", "folder", "cover", "movie"].map(String::from);
        return find_image(dir, &generic);
    }
    None
}

enum Work {
    Unchanged(i64),
    Probed(Option<i64>, Result<Probe>),
}

impl Videos {
    /// Queues libraries for scanning and returns at once.
    pub fn enqueue(&self, ids: impl IntoIterator<Item = i64>) {
        let mut queue = self.queue.lock().unwrap();
        let current = self.status.lock().unwrap().library_id;
        for id in ids {
            if !queue.contains(&id) && current != Some(id) {
                queue.push_back(id);
            }
        }
        drop(queue);
        self.wake.notify_one();
    }

    pub fn enqueue_all(&self) {
        let ids: Vec<i64> = {
            let db = self.db();
            let mut stmt = match db.prepare("SELECT id FROM libraries") {
                Ok(stmt) => stmt,
                Err(e) => {
                    log::warn!("videos: {e}");
                    return;
                }
            };
            stmt.query_map([], |r| r.get(0))
                .map(|rows| rows.filter_map(Result::ok).collect())
                .unwrap_or_default()
        };
        self.enqueue(ids);
    }

    pub fn scan_status(&self) -> ScanStatus {
        self.status.lock().unwrap().clone()
    }

    /// Scans everything queued, then returns.
    pub async fn drain(self: &Arc<Self>) {
        if self.queue.lock().unwrap().is_empty() {
            return;
        }
        *self.status.lock().unwrap() = ScanStatus {
            running: true,
            started_at: Some(now()),
            ..ScanStatus::default()
        };
        loop {
            let Some(id) = self.queue.lock().unwrap().pop_front() else {
                break;
            };
            let library = self
                .db()
                .query_row(
                    "SELECT * FROM libraries WHERE id = ?1",
                    [id],
                    Library::from_row,
                )
                .optional();
            let library = match library {
                Ok(Some(library)) => library,
                Ok(None) => continue,
                Err(e) => {
                    log::warn!("videos: {e}");
                    continue;
                }
            };
            {
                let mut status = self.status.lock().unwrap();
                status.library_id = Some(library.id);
                status.library_name = Some(library.name.clone());
            }
            if let Err(e) = self.scan_library(&library).await {
                self.status
                    .lock()
                    .unwrap()
                    .error(format!("{}: {e:#}", library.name));
            }
        }
        let mut status = self.status.lock().unwrap();
        status.running = false;
        status.library_id = None;
        status.finished_at = Some(now());
    }

    async fn scan_library(self: &Arc<Self>, library: &Library) -> Result<()> {
        let roots: Vec<PathBuf> = library.paths.iter().map(PathBuf::from).collect();
        let (found, reachable, errors) = tokio::task::spawn_blocking(move || {
            let mut found = Vec::new();
            let mut reachable = Vec::new();
            let mut errors = Vec::new();
            for root in roots {
                if !root.is_dir() {
                    // An unplugged drive or offline share must not empty the
                    // library, so nothing under it is removed.
                    errors.push(format!("{}: the folder is unavailable", root.display()));
                    continue;
                }
                walk(&root, &root, &mut found, &mut errors);
                reachable.push(root);
            }
            (found, reachable, errors)
        })
        .await
        .context("the folder scan stopped")?;
        {
            let mut status = self.status.lock().unwrap();
            for e in errors {
                status.error(e);
            }
            status.found += found.len();
        }

        let existing: HashMap<String, (i64, i64, i64)> = {
            let db = self.db();
            let mut stmt =
                db.prepare("SELECT id, path, size, mtime FROM items WHERE library_id = ?1")?;
            let rows = stmt.query_map([library.id], |r| {
                Ok((r.get::<_, String>(1)?, (r.get(0)?, r.get(2)?, r.get(3)?)))
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let seen: HashSet<String> = found
            .iter()
            .map(|f| f.file.to_string_lossy().into_owned())
            .collect();

        // ffprobe is mostly waiting on the disk, so probe a few at once.
        let ffprobe = self.ffprobe();
        let mut work = futures_util::stream::iter(found.into_iter().map(|f| {
            let previous = existing.get(f.file.to_string_lossy().as_ref()).copied();
            let ffprobe = ffprobe.clone();
            async move {
                let work = match previous {
                    Some((id, size, mtime)) if size == f.size && mtime == f.mtime => {
                        Work::Unchanged(id)
                    }
                    _ => Work::Probed(
                        previous.map(|p| p.0),
                        ffmpeg::probe(&ffprobe, &f.file).await,
                    ),
                };
                (f, work)
            }
        }))
        .buffer_unordered(4);
        while let Some((f, work)) = work.next().await {
            let this = self.clone();
            let movies = library.movies();
            let library_id = library.id;
            let result = tokio::task::spawn_blocking(move || -> Result<bool> {
                match work {
                    // Unchanged media, but subtitle or poster files beside it
                    // may have changed.
                    Work::Unchanged(id) => {
                        this.refresh_sidecars(library_id, movies, id, &f)?;
                        Ok(false)
                    }
                    Work::Probed(id, probe) => {
                        this.upsert(library_id, movies, &f, &probe?, id)?;
                        Ok(id.is_none())
                    }
                }
            })
            .await;
            let mut status = self.status.lock().unwrap();
            match result {
                Ok(Ok(added)) => status.added += added as usize,
                Ok(Err(e)) => status.error(format!("{e:#}")),
                Err(e) => status.error(e.to_string()),
            }
            status.processed += 1;
        }

        let mut db = self.db();
        let tx = db.transaction()?;
        let mut removed = 0;
        for (file, (id, _, _)) in &existing {
            if seen.contains(file) {
                continue;
            }
            if !reachable.iter().any(|r| is_inside(r, Path::new(file))) {
                continue;
            }
            tx.execute("DELETE FROM items WHERE id = ?1", [id])?;
            removed += 1;
        }
        tx.execute(
            "DELETE FROM series WHERE id NOT IN \
             (SELECT DISTINCT series_id FROM items WHERE series_id IS NOT NULL)",
            [],
        )?;
        tx.execute(
            "UPDATE libraries SET last_scan_at = ?1 WHERE id = ?2",
            params![now(), library.id],
        )?;
        tx.commit()?;
        self.status.lock().unwrap().removed += removed;
        Ok(())
    }

    fn ensure_series(
        &self,
        db: &rusqlite::Connection,
        library_id: i64,
        title: &str,
        year: Option<i64>,
        folder: Option<&Path>,
    ) -> Result<i64> {
        let key = sort_title(title);
        let poster = folder
            .and_then(|f| find_image(f, &["poster", "folder", "cover", "show"].map(String::from)));
        let row: Option<(i64, Option<String>)> = db
            .query_row(
                "SELECT id, poster_path FROM series WHERE library_id = ?1 AND sort_title = ?2",
                params![library_id, key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, existing)) = row {
            if existing != poster {
                db.execute(
                    "UPDATE series SET poster_path = ?1 WHERE id = ?2",
                    params![poster, id],
                )?;
            }
            return Ok(id);
        }
        db.execute(
            "INSERT INTO series (library_id, title, sort_title, year, folder, poster_path, added_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                library_id,
                title,
                key,
                year,
                folder.map(|f| f.to_string_lossy().into_owned()),
                poster,
                now()
            ],
        )?;
        Ok(db.last_insert_rowid())
    }

    fn series_for(
        &self,
        db: &rusqlite::Connection,
        library_id: i64,
        meta: &Described,
    ) -> Result<Option<i64>> {
        if meta.kind != "episode" {
            return Ok(None);
        }
        self.ensure_series(
            db,
            library_id,
            meta.series.as_deref().unwrap_or_default(),
            meta.series_year,
            meta.series_folder.as_deref(),
        )
        .map(Some)
    }

    fn item_sort_title(f: &Found, meta: &Described) -> String {
        if meta.kind == "episode" {
            sort_title(&name(&f.file))
        } else {
            sort_title(&meta.title)
        }
    }

    fn upsert(
        &self,
        library_id: i64,
        movies: bool,
        f: &Found,
        probe: &Probe,
        existing: Option<i64>,
    ) -> Result<()> {
        let video = probe
            .streams
            .iter()
            .find(|s| s.codec_type == "video" && !s.flag("attached_pic"));
        let audio = probe.streams.iter().find(|s| s.codec_type == "audio");
        let duration = probe
            .format
            .duration
            .as_deref()
            .and_then(|d| d.parse::<f64>().ok())
            .filter(|d| *d > 0.0);
        let bitrate = probe
            .format
            .bit_rate
            .as_deref()
            .and_then(|b| b.parse::<i64>().ok())
            .filter(|b| *b > 0);
        let meta = describe(movies, &f.root, &f.file);
        let probe_json = serde_json::json!({
            "streams": probe.streams.iter().map(|s| s.slim()).collect::<Vec<_>>(),
            "format": { "format_name": probe.format.format_name },
        })
        .to_string();
        let subs = serde_json::to_string(&find_subtitles(f))?;
        let poster = find_poster(f, movies);
        let path = f.file.to_string_lossy().into_owned();
        let container = extension(&path);

        let db = self.db();
        let series = self.series_for(&db, library_id, &meta)?;
        let values = params![
            library_id,
            series,
            meta.kind,
            path,
            f.size,
            f.mtime,
            meta.title,
            Self::item_sort_title(f, &meta),
            meta.year,
            meta.season,
            meta.episode,
            duration,
            container,
            video.and_then(|v| v.codec_name.clone()),
            audio.and_then(|a| a.codec_name.clone()),
            video.and_then(|v| v.width),
            video.and_then(|v| v.height),
            bitrate,
            probe_json,
            subs,
            poster,
        ];
        const COLUMNS: &str = "library_id, series_id, kind, path, size, mtime, title, sort_title, \
             year, season, episode, duration, container, video_codec, audio_codec, width, height, \
             bitrate, probe_json, external_subs, poster_path";
        match existing {
            Some(id) => {
                let sets = COLUMNS
                    .split(", ")
                    .enumerate()
                    .map(|(i, c)| format!("{c} = ?{}", i + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut stmt = db.prepare(&format!("UPDATE items SET {sets} WHERE id = {id}"))?;
                stmt.execute(values)?;
            }
            None => {
                let marks = (1..=21)
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut stmt = db.prepare(&format!(
                    "INSERT INTO items ({COLUMNS}, added_at) VALUES ({marks}, {})",
                    now()
                ))?;
                stmt.execute(values)?;
            }
        }
        Ok(())
    }

    /// A cheap refresh for unchanged media: names, folders and the files
    /// beside it, without probing again.
    fn refresh_sidecars(&self, library_id: i64, movies: bool, id: i64, f: &Found) -> Result<()> {
        let meta = describe(movies, &f.root, &f.file);
        let subs = serde_json::to_string(&find_subtitles(f))?;
        let poster = find_poster(f, movies);
        let db = self.db();
        let series = self.series_for(&db, library_id, &meta)?;
        db.execute(
            "UPDATE items SET external_subs = ?1, poster_path = ?2, title = ?3, year = ?4, \
             season = ?5, episode = ?6, series_id = ?7, sort_title = ?8 WHERE id = ?9",
            params![
                subs,
                poster,
                meta.title,
                meta.year,
                meta.season,
                meta.episode,
                series,
                Self::item_sort_title(f, &meta),
                id
            ],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_uses_folders() {
        let root = Path::new("/media/Shows");
        let ep = describe(
            false,
            root,
            &root.join("The Bear (2022)/Season 2/The.Bear.S02E06.Fishes.mkv"),
        );
        assert_eq!(ep.series.as_deref(), Some("The Bear"));
        assert_eq!(ep.series_year, Some(2022));
        assert_eq!((ep.season, ep.episode), (Some(2), Some(6)));
        assert_eq!(ep.title, "Fishes");

        // No season in the name: the season folder decides.
        let ep = describe(false, root, &root.join("Planet/Season 3/04.mkv"));
        assert_eq!((ep.season, ep.episode), (Some(3), Some(4)));
        assert_eq!(ep.title, "Episode 4");

        let movies = Path::new("/media/Movies");
        let movie = describe(true, movies, &movies.join("Heat (1995)/heat.mkv"));
        assert_eq!((movie.title.as_str(), movie.year), ("Heat", Some(1995)));
    }

    #[test]
    fn inside() {
        let root = Path::new("/a/b");
        assert!(is_inside(root, Path::new("/a/b/c.mkv")));
        assert!(!is_inside(root, Path::new("/a/bc/d.mkv")));
        assert!(!is_inside(root, root));
    }
}
