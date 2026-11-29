//! The SQLite library database.
//!
//! There are no accounts: every viewer who reaches the page is the host's own
//! Tailscale user, so watch progress belongs to the item alone.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, Row};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS libraries (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  type TEXT NOT NULL CHECK (type IN ('movies','shows')),
  paths TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  last_scan_at INTEGER
);
CREATE TABLE IF NOT EXISTS series (
  id INTEGER PRIMARY KEY,
  library_id INTEGER NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
  title TEXT NOT NULL,
  sort_title TEXT NOT NULL,
  year INTEGER,
  folder TEXT,
  poster_path TEXT,
  added_at INTEGER NOT NULL,
  UNIQUE (library_id, sort_title)
);
CREATE TABLE IF NOT EXISTS items (
  id INTEGER PRIMARY KEY,
  library_id INTEGER NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
  series_id INTEGER REFERENCES series(id) ON DELETE CASCADE,
  kind TEXT NOT NULL CHECK (kind IN ('movie','episode')),
  path TEXT NOT NULL,
  size INTEGER NOT NULL,
  mtime INTEGER NOT NULL,
  title TEXT NOT NULL,
  sort_title TEXT NOT NULL,
  year INTEGER,
  season INTEGER,
  episode INTEGER,
  duration REAL,
  container TEXT,
  video_codec TEXT,
  audio_codec TEXT,
  width INTEGER,
  height INTEGER,
  bitrate INTEGER,
  probe_json TEXT,
  external_subs TEXT NOT NULL DEFAULT '[]',
  poster_path TEXT,
  added_at INTEGER NOT NULL,
  UNIQUE (library_id, path)
);
CREATE INDEX IF NOT EXISTS items_series ON items(series_id, season, episode);
CREATE INDEX IF NOT EXISTS items_added ON items(added_at DESC);
CREATE TABLE IF NOT EXISTS progress (
  item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
  position REAL NOT NULL DEFAULT 0,
  watched INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS progress_recent ON progress(updated_at DESC);
";

pub fn open(file: &Path) -> Result<Connection> {
    let db =
        Connection::open(file).with_context(|| format!("could not open {}", file.display()))?;
    db.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;",
    )?;
    db.execute_batch(SCHEMA)?;
    Ok(db)
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[derive(Debug, Clone)]
pub struct Library {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub paths: Vec<String>,
    pub last_scan_at: Option<i64>,
}

impl Library {
    pub fn from_row(row: &Row) -> rusqlite::Result<Self> {
        let paths: String = row.get("paths")?;
        Ok(Self {
            id: row.get("id")?,
            name: row.get("name")?,
            kind: row.get("type")?,
            paths: serde_json::from_str(&paths).unwrap_or_default(),
            last_scan_at: row.get("last_scan_at")?,
        })
    }

    pub fn movies(&self) -> bool {
        self.kind == "movies"
    }
}

#[derive(Debug, Clone, Default)]
pub struct Item {
    pub id: i64,
    pub library_id: i64,
    pub series_id: Option<i64>,
    pub kind: String,
    pub path: String,
    pub size: i64,
    pub mtime: i64,
    pub title: String,
    pub year: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub duration: Option<f64>,
    pub container: Option<String>,
    pub height: Option<i64>,
    pub bitrate: Option<i64>,
    pub probe_json: Option<String>,
    pub external_subs: String,
    pub poster_path: Option<String>,
    pub added_at: i64,
    /// From `progress` and `series`, when the query joins them.
    pub position: f64,
    pub watched: bool,
    pub series_title: Option<String>,
}

impl Item {
    pub fn from_row(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            library_id: row.get("library_id")?,
            series_id: row.get("series_id")?,
            kind: row.get("kind")?,
            path: row.get("path")?,
            size: row.get("size")?,
            mtime: row.get("mtime")?,
            title: row.get("title")?,
            year: row.get("year")?,
            season: row.get("season")?,
            episode: row.get("episode")?,
            duration: row.get("duration")?,
            container: row.get("container")?,
            height: row.get("height")?,
            bitrate: row.get("bitrate")?,
            probe_json: row.get("probe_json")?,
            external_subs: row.get("external_subs")?,
            poster_path: row.get("poster_path")?,
            added_at: row.get("added_at")?,
            position: row
                .get::<_, Option<f64>>("p_position")
                .ok()
                .flatten()
                .unwrap_or(0.0),
            watched: row
                .get::<_, Option<i64>>("p_watched")
                .ok()
                .flatten()
                .unwrap_or(0)
                != 0,
            series_title: row.get("series_title").ok().flatten(),
        })
    }
}

/// Items with their watch progress and series title.
pub const ITEM_SELECT: &str = "
  SELECT i.*, p.position AS p_position, p.watched AS p_watched, p.updated_at AS p_updated,
         s.title AS series_title
  FROM items i
  LEFT JOIN progress p ON p.item_id = i.id
  LEFT JOIN series s ON s.id = i.series_id";

pub const EPISODE_ORDER: &str =
    "ORDER BY i.season IS NULL, i.season, i.episode IS NULL, i.episode, i.sort_title";

/// Series with episode counts, for lists and search.
pub const SERIES_SELECT: &str = "
  SELECT s.*, COUNT(i.id) AS episodes, SUM(CASE WHEN p.watched = 1 THEN 1 ELSE 0 END) AS watched,
         MAX(i.added_at) AS last_added, COUNT(DISTINCT i.season) AS seasons
  FROM series s JOIN items i ON i.series_id = s.id
  LEFT JOIN progress p ON p.item_id = i.id";

pub fn query_items(db: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Item>> {
    let mut stmt = db.prepare(sql)?;
    let rows = stmt.query_map(params, Item::from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn set_watched(db: &Connection, ids: &[i64], watched: bool) -> Result<()> {
    let mut stmt = db.prepare(
        "INSERT INTO progress (item_id, position, watched, updated_at) VALUES (?1, 0, ?2, ?3)
         ON CONFLICT (item_id) DO UPDATE SET position = 0, watched = excluded.watched,
           updated_at = excluded.updated_at",
    )?;
    let t = now();
    for id in ids {
        stmt.execute(rusqlite::params![id, watched as i64, t])?;
    }
    Ok(())
}
