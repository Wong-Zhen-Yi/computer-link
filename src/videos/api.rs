//! The JSON API under `/videos/api`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::Videos;
use super::config::HW_ACCELS;
use super::db::{self, EPISODE_ORDER, ITEM_SELECT, Item, Library, SERIES_SELECT, now, query_items};
use super::ffmpeg;
use super::http::{HttpError, Reply, Request, Response};
use super::media::media_info;

fn item_summary(r: &Item) -> Value {
    json!({
        "id": r.id,
        "kind": r.kind,
        "libraryId": r.library_id,
        "title": r.title,
        "year": r.year,
        "seriesId": r.series_id,
        "seriesTitle": r.series_title,
        "season": r.season,
        "episode": r.episode,
        "duration": r.duration,
        "height": r.height,
        "addedAt": r.added_at,
        "image": format!("/videos/api/items/{}/image", r.id),
        "position": r.position,
        "watched": r.watched,
    })
}

fn library_out(l: &Library) -> Value {
    json!({
        "id": l.id,
        "name": l.name,
        "type": l.kind,
        "lastScanAt": l.last_scan_at,
        "paths": l.paths,
    })
}

fn series_rows(
    db: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = db.prepare(sql)?;
    let rows = stmt.query_map(params, |r| {
        let id: i64 = r.get("id")?;
        Ok(json!({
            "id": id,
            "libraryId": r.get::<_, i64>("library_id")?,
            "title": r.get::<_, String>("title")?,
            "year": r.get::<_, Option<i64>>("year")?,
            "episodes": r.get::<_, i64>("episodes")?,
            "seasons": r.get::<_, i64>("seasons")?,
            "watched": r.get::<_, Option<i64>>("watched")?.unwrap_or(0),
            "addedAt": r.get::<_, Option<i64>>("last_added")?,
            "image": format!("/videos/api/series/{id}/image"),
        }))
    })?;
    rows.collect()
}

fn libraries(db: &Connection) -> rusqlite::Result<Vec<Library>> {
    let mut stmt = db.prepare("SELECT * FROM libraries ORDER BY name COLLATE NOCASE")?;
    let rows = stmt.query_map([], Library::from_row)?;
    rows.collect()
}

fn library(db: &Connection, id: i64) -> Result<Library, HttpError> {
    db.query_row(
        "SELECT * FROM libraries WHERE id = ?1",
        [id],
        Library::from_row,
    )
    .optional()?
    .ok_or_else(|| HttpError::new(404, "Library not found."))
}

fn episodes(db: &Connection, series: i64) -> Result<Vec<Item>, HttpError> {
    Ok(query_items(
        db,
        &format!("{ITEM_SELECT} WHERE i.series_id = ?1 {EPISODE_ORDER}"),
        [series],
    )?)
}

/// The episode in progress, else the first unwatched one after the last one
/// watched.
fn next_episode(eps: &[Item]) -> Option<&Item> {
    if let Some(e) = eps.iter().find(|e| !e.watched && e.position > 0.0) {
        return Some(e);
    }
    let after = eps.iter().rposition(|e| e.watched).map_or(0, |i| i + 1);
    eps[after..].iter().find(|e| !e.watched)
}

fn id(part: &str, what: &str) -> Result<i64, HttpError> {
    part.parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| HttpError::new(400, format!("Invalid {what}.")))
}

impl Videos {
    fn item(&self, id: i64) -> Result<Item, HttpError> {
        query_items(&self.db(), &format!("{ITEM_SELECT} WHERE i.id = ?1"), [id])?
            .into_iter()
            .next()
            .ok_or_else(|| HttpError::new(404, "That item is no longer in the library."))
    }
}

pub async fn route(videos: &Arc<Videos>, req: &Request, path: &str) -> Reply {
    // Cross-site pages can't add this header without a CORS preflight, which
    // the host never answers, so writes can only come from the Videos page.
    let read = matches!(req.method.as_str(), "GET" | "HEAD");
    if !read && req.header("x-requested-with").is_none() {
        return Err(HttpError::new(403, "Missing X-Requested-With header."));
    }
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let method = if req.method == "HEAD" {
        "GET"
    } else {
        req.method.as_str()
    };
    match (method, parts.as_slice()) {
        ("GET", ["libraries"]) => list_libraries(videos),
        ("POST", ["libraries"]) => add_library(videos, req),
        ("GET", ["libraries", n]) => show_library(videos, req, id(n, "id")?),
        ("PUT", ["libraries", n]) => edit_library(videos, req, id(n, "id")?),
        ("DELETE", ["libraries", n]) => delete_library(videos, id(n, "id")?),
        ("POST", ["libraries", n, "scan"]) => {
            videos.enqueue([id(n, "id")?]);
            Ok(Response::json(&videos.scan_status()))
        }
        ("GET", ["scan"]) => Ok(Response::json(&videos.scan_status())),
        ("POST", ["scan"]) => {
            videos.enqueue_all();
            Ok(Response::json(&videos.scan_status()))
        }
        ("GET", ["home"]) => home(videos),
        ("GET", ["search"]) => search(videos, req),
        ("GET", ["series", n]) => show_series(videos, id(n, "id")?),
        ("POST", ["series", n, "watched"]) => series_watched(videos, req, id(n, "id")?),
        ("GET", ["series", n, "image"]) => videos.series_image(req, id(n, "id")?).await,
        ("GET", ["items", n]) => show_item(videos, id(n, "id")?),
        ("POST", ["items", n, "progress"]) => progress(videos, req, id(n, "id")?),
        ("POST", ["items", n, "watched"]) => {
            let item = videos.item(id(n, "id")?)?;
            let watched = req.json()?["watched"].as_bool().unwrap_or(false);
            db::set_watched(&videos.db(), &[item.id], watched)?;
            Ok(Response::json(&json!({ "watched": watched })))
        }
        ("GET", ["items", n, "direct"]) => videos.direct(req, &videos.item(id(n, "id")?)?).await,
        ("GET", ["items", n, "plan"]) => videos.plan(req, &videos.item(id(n, "id")?)?).await,
        ("GET", ["items", n, "transcode"]) => {
            let item = videos.item(id(n, "id")?)?;
            videos.transcode(req, &item).await
        }
        ("GET", ["items", n, "subtitles", key]) => {
            let key = key.strip_suffix(".vtt").unwrap_or(key);
            let valid = key.len() > 1
                && (key.starts_with('s') || key.starts_with('x'))
                && key[1..].bytes().all(|b| b.is_ascii_digit());
            if !valid {
                return Err(HttpError::new(400, "Invalid subtitle key."));
            }
            videos.subtitle(req, &videos.item(id(n, "id")?)?, key).await
        }
        ("GET", ["items", n, "image"]) => videos.item_image(req, &videos.item(id(n, "id")?)?).await,
        ("GET", ["settings"]) => settings(videos).await,
        ("PUT", ["settings"]) => {
            let patched = videos
                .config()
                .patched(&req.json()?)
                .map_err(|e| HttpError::new(400, format!("{e:#}")))?;
            patched.save(&videos.dir)?;
            *videos.config.lock().unwrap() = patched.clone();
            // The scan interval may have changed.
            videos.wake.notify_one();
            Ok(Response::json(&json!({ "config": patched })))
        }
        ("GET", ["fs"]) => folders(req.query("path").unwrap_or_default()),
        (_, _) => Err(HttpError::new(404, "No such API endpoint.")),
    }
}

fn list_libraries(videos: &Videos) -> Reply {
    let db = videos.db();
    let mut out = Vec::new();
    for l in libraries(&db)? {
        let sql = if l.movies() {
            "SELECT COUNT(*) FROM items WHERE library_id = ?1"
        } else {
            "SELECT COUNT(*) FROM series WHERE library_id = ?1"
        };
        let count: i64 = db.query_row(sql, [l.id], |r| r.get(0))?;
        let mut value = library_out(&l);
        value["count"] = count.into();
        out.push(value);
    }
    Ok(Response::json(&out))
}

fn show_library(videos: &Videos, req: &Request, library_id: i64) -> Reply {
    let db = videos.db();
    let lib = library(&db, library_id)?;
    let sort = req.query("sort").unwrap_or("title");
    if lib.movies() {
        let order = match sort {
            "added" => "i.added_at DESC",
            "year" => "i.year DESC, i.sort_title",
            _ => "i.sort_title",
        };
        let items = query_items(
            &db,
            &format!("{ITEM_SELECT} WHERE i.library_id = ?1 ORDER BY {order}"),
            [lib.id],
        )?;
        return Ok(Response::json(&json!({
            "library": library_out(&lib),
            "items": items.iter().map(item_summary).collect::<Vec<_>>(),
        })));
    }
    let order = match sort {
        "added" => "last_added DESC",
        "year" => "s.year DESC, s.sort_title",
        _ => "s.sort_title",
    };
    let series = series_rows(
        &db,
        &format!("{SERIES_SELECT} WHERE s.library_id = ?1 GROUP BY s.id ORDER BY {order}"),
        [lib.id],
    )?;
    Ok(Response::json(
        &json!({ "library": library_out(&lib), "series": series }),
    ))
}

fn show_series(videos: &Videos, series_id: i64) -> Reply {
    let db = videos.db();
    let s = db
        .query_row(
            "SELECT id, library_id, title, year FROM series WHERE id = ?1",
            [series_id],
            |r| {
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "libraryId": r.get::<_, i64>(1)?,
                    "title": r.get::<_, String>(2)?,
                    "year": r.get::<_, Option<i64>>(3)?,
                    "image": format!("/videos/api/series/{series_id}/image"),
                }))
            },
        )
        .optional()?
        .ok_or_else(|| HttpError::new(404, "Series not found."))?;
    let eps = episodes(&db, series_id)?;
    Ok(Response::json(&json!({
        "series": s,
        "episodes": eps.iter().map(item_summary).collect::<Vec<_>>(),
        "nextUp": next_episode(&eps).map(item_summary),
    })))
}

fn show_item(videos: &Videos, item_id: i64) -> Reply {
    let row = videos.item(item_id)?;
    let (mut next, mut previous) = (Value::Null, Value::Null);
    if let Some(series) = row.series_id {
        let eps = episodes(&videos.db(), series)?;
        if let Some(i) = eps.iter().position(|e| e.id == item_id) {
            if let Some(e) = eps.get(i + 1) {
                next = item_summary(e);
            }
            if i > 0 {
                previous = item_summary(&eps[i - 1]);
            }
        }
    }
    let mut out = item_summary(&row);
    out["fileName"] = Path::new(&row.path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .into();
    out["path"] = row.path.clone().into();
    out["media"] = serde_json::to_value(media_info(&row)).map_err(anyhow::Error::from)?;
    out["next"] = next;
    out["previous"] = previous;
    Ok(Response::json(&out))
}

fn home(videos: &Videos) -> Reply {
    let db = videos.db();
    let continuing = query_items(
        &db,
        &format!(
            "{ITEM_SELECT} WHERE p.watched = 0 AND p.position > 0 ORDER BY p.updated_at DESC LIMIT 20"
        ),
        [],
    )?;
    // Next up: series watched recently whose next episode isn't already in
    // Continue watching.
    let recent_series: Vec<i64> = {
        let mut stmt = db.prepare(
            "SELECT i.series_id, MAX(p.updated_at) AS t FROM progress p JOIN items i ON i.id = p.item_id \
             WHERE i.series_id IS NOT NULL GROUP BY i.series_id ORDER BY t DESC LIMIT 20",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut next_up = Vec::new();
    for series in recent_series {
        let eps = episodes(&db, series)?;
        if let Some(n) = next_episode(&eps)
            && !continuing.iter().any(|c| c.id == n.id)
            && eps.iter().any(|e| e.watched)
        {
            next_up.push(item_summary(n));
        }
    }
    let mut recent = Vec::new();
    for l in libraries(&db)? {
        if l.movies() {
            let items = query_items(
                &db,
                &format!(
                    "{ITEM_SELECT} WHERE i.library_id = ?1 ORDER BY i.added_at DESC, i.id DESC LIMIT 20"
                ),
                [l.id],
            )?;
            recent.push(json!({
                "library": library_out(&l),
                "items": items.iter().map(item_summary).collect::<Vec<_>>(),
            }));
        } else {
            let series = series_rows(
                &db,
                &format!(
                    "{SERIES_SELECT} WHERE s.library_id = ?1 GROUP BY s.id ORDER BY last_added DESC LIMIT 20"
                ),
                [l.id],
            )?;
            recent.push(json!({ "library": library_out(&l), "series": series }));
        }
    }
    Ok(Response::json(&json!({
        "continueWatching": continuing.iter().map(item_summary).collect::<Vec<_>>(),
        "nextUp": next_up,
        "recent": recent,
    })))
}

fn search(videos: &Videos, req: &Request) -> Reply {
    let q = req.query("q").unwrap_or_default().trim();
    if q.is_empty() {
        return Ok(Response::json(
            &json!({ "movies": [], "series": [], "episodes": [] }),
        ));
    }
    let mut like = String::from("%");
    for c in q.chars() {
        if matches!(c, '\\' | '%' | '_') {
            like.push('\\');
        }
        like.push(c);
    }
    like.push('%');
    let db = videos.db();
    let movies = query_items(
        &db,
        &format!(
            "{ITEM_SELECT} WHERE i.kind = 'movie' AND i.title LIKE ?1 ESCAPE '\\' ORDER BY i.sort_title LIMIT 40"
        ),
        [&like],
    )?;
    let episodes = query_items(
        &db,
        &format!(
            "{ITEM_SELECT} WHERE i.kind = 'episode' AND i.title LIKE ?1 ESCAPE '\\' \
             ORDER BY s.sort_title, i.season, i.episode LIMIT 40"
        ),
        [&like],
    )?;
    let series = series_rows(
        &db,
        &format!(
            "{SERIES_SELECT} WHERE s.title LIKE ?1 ESCAPE '\\' GROUP BY s.id ORDER BY s.sort_title LIMIT 40"
        ),
        [&like],
    )?;
    Ok(Response::json(&json!({
        "movies": movies.iter().map(item_summary).collect::<Vec<_>>(),
        "series": series,
        "episodes": episodes.iter().map(item_summary).collect::<Vec<_>>(),
    })))
}

fn progress(videos: &Videos, req: &Request, item_id: i64) -> Reply {
    let item = videos.item(item_id)?;
    let body = req.json()?;
    let position = body["position"].as_f64().unwrap_or(0.0).max(0.0);
    let duration = item
        .duration
        .filter(|d| *d > 0.0)
        .or(body["duration"].as_f64())
        .unwrap_or(0.0);
    let finished = duration > 0.0 && position / duration >= 0.9;
    let position = if finished { 0.0 } else { position };
    videos.db().execute(
        "INSERT INTO progress (item_id, position, watched, updated_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (item_id) DO UPDATE SET position = excluded.position,
           watched = excluded.watched, updated_at = excluded.updated_at",
        params![item.id, position, finished as i64, now()],
    )?;
    Ok(Response::json(
        &json!({ "watched": finished, "position": position }),
    ))
}

fn series_watched(videos: &Videos, req: &Request, series_id: i64) -> Reply {
    let body = req.json()?;
    let watched = body["watched"].as_bool().unwrap_or(false);
    let db = videos.db();
    let ids: Vec<i64> = match body.get("season") {
        None => {
            let mut stmt = db.prepare("SELECT id FROM items WHERE series_id = ?1")?;
            stmt.query_map([series_id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        }
        Some(season) => {
            let mut stmt =
                db.prepare("SELECT id FROM items WHERE series_id = ?1 AND season IS ?2")?;
            stmt.query_map(params![series_id, season.as_i64()], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        }
    };
    db::set_watched(&db, &ids, watched)?;
    Ok(Response::json(
        &json!({ "watched": watched, "count": ids.len() }),
    ))
}

struct NewLibrary {
    name: String,
    kind: String,
    paths: Vec<String>,
}

fn validate_library(body: &Value, kind: Option<&str>) -> Result<NewLibrary, HttpError> {
    let name = body["name"].as_str().unwrap_or_default().trim().to_string();
    if name.is_empty() {
        return Err(HttpError::new(400, "Give the library a name."));
    }
    let kind = kind.or(body["type"].as_str()).unwrap_or_default();
    if kind != "movies" && kind != "shows" {
        return Err(HttpError::new(400, "Library type must be movies or shows."));
    }
    let list = body["paths"].as_array().filter(|p| !p.is_empty());
    let Some(list) = list else {
        return Err(HttpError::new(400, "Add at least one folder."));
    };
    let example = if cfg!(windows) {
        "D:\\Movies"
    } else {
        "/srv/media/movies"
    };
    let mut paths = Vec::new();
    for p in list {
        let p = p.as_str().unwrap_or_default().trim();
        let path = PathBuf::from(p);
        if p.is_empty() || !path.is_absolute() {
            return Err(HttpError::new(
                400,
                format!("Use a full folder path, for example {example}."),
            ));
        }
        let path = path
            .canonicalize()
            .ok()
            .filter(|p| p.is_dir())
            .ok_or_else(|| HttpError::new(400, format!("The host cannot open the folder {p}.")))?;
        let path = path.to_string_lossy().into_owned();
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(NewLibrary {
        name,
        kind: kind.to_string(),
        paths,
    })
}

fn add_library(videos: &Videos, req: &Request) -> Reply {
    let new = validate_library(&req.json()?, None)?;
    let lib = {
        let db = videos.db();
        db.execute(
            "INSERT INTO libraries (name, type, paths, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![
                new.name,
                new.kind,
                serde_json::to_string(&new.paths).map_err(anyhow::Error::from)?,
                now()
            ],
        )?;
        library(&db, db.last_insert_rowid())?
    };
    videos.enqueue([lib.id]);
    Ok(Response::json(&library_out(&lib)))
}

fn edit_library(videos: &Videos, req: &Request, library_id: i64) -> Reply {
    let lib = {
        let db = videos.db();
        let existing = library(&db, library_id)?;
        let new = validate_library(&req.json()?, Some(&existing.kind))?;
        db.execute(
            "UPDATE libraries SET name = ?1, paths = ?2 WHERE id = ?3",
            params![
                new.name,
                serde_json::to_string(&new.paths).map_err(anyhow::Error::from)?,
                library_id
            ],
        )?;
        library(&db, library_id)?
    };
    videos.enqueue([library_id]);
    Ok(Response::json(&library_out(&lib)))
}

fn delete_library(videos: &Videos, library_id: i64) -> Reply {
    let status = videos.scan_status();
    if status.running && status.library_id == Some(library_id) {
        return Err(HttpError::new(
            409,
            "This library is being scanned. Delete it when the scan finishes.",
        ));
    }
    videos
        .db()
        .execute("DELETE FROM libraries WHERE id = ?1", [library_id])?;
    Ok(Response::json(&json!({ "ok": true })))
}

async fn settings(videos: &Videos) -> Reply {
    let config = videos.config();
    let (ffmpeg, ffprobe) = (videos.ffmpeg(), videos.ffprobe());
    Ok(Response::json(&json!({
        "config": config,
        "configFile": super::config::Config::file(&videos.dir),
        "dataDir": videos.dir,
        "platform": std::env::consts::OS,
        "version": env!("CARGO_PKG_VERSION"),
        "ffmpegResolved": { "ffmpeg": ffmpeg, "ffprobe": ffprobe },
        "versions": {
            "ffmpeg": ffmpeg::version(&ffmpeg).await,
            "ffprobe": ffmpeg::version(&ffprobe).await,
        },
        "activeTranscodes": videos.transcodes.load(std::sync::atomic::Ordering::Relaxed),
        "hwAccelOptions": HW_ACCELS,
    })))
}

/// The folder picker for adding libraries. Lists drives on Windows when no
/// path is given.
fn folders(path: &str) -> Reply {
    if path.is_empty() {
        if cfg!(windows) {
            let drives: Vec<Value> = (b'A'..=b'Z')
                .map(|c| format!("{}:\\", c as char))
                .filter(|root| Path::new(root).exists())
                .map(|root| json!({ "name": root, "path": root }))
                .collect();
            return Ok(Response::json(
                &json!({ "path": "", "parent": null, "dirs": drives }),
            ));
        }
        return list_dir(Path::new("/"));
    }
    list_dir(Path::new(path))
}

fn list_dir(path: &Path) -> Reply {
    let abs = std::path::absolute(path).map_err(anyhow::Error::from)?;
    let entries = std::fs::read_dir(&abs)
        .map_err(|e| HttpError::new(400, format!("Cannot open {}: {e}", abs.display())))?;
    let mut dirs: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            !name.starts_with('.') && !name.starts_with('$') && e.path().is_dir()
        })
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    dirs.sort_by_key(|(name, _)| super::parse::sort_title(name));
    let parent = match abs.parent() {
        Some(parent) => json!(parent),
        None if cfg!(windows) => json!(""),
        None => Value::Null,
    };
    Ok(Response::json(&json!({
        "path": abs,
        "parent": parent,
        "dirs": dirs.iter().map(|(name, path)| json!({ "name": name, "path": path })).collect::<Vec<_>>(),
    })))
}
