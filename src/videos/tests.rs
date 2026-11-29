//! End to end: a real library, real ffmpeg and generated sample videos.
//! Skipped when ffmpeg or ffprobe is missing.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use super::Videos;
use super::http::{Body, Request};

fn has_ffmpeg() -> bool {
    ["ffmpeg", "ffprobe"].iter().all(|p| {
        std::process::Command::new(p)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

fn ffmpeg(args: &[&str]) {
    let out = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&self.body)))
    }
}

async fn call(videos: &Arc<Videos>, method: &str, target: &str, body: Option<Value>) -> Reply {
    call_with(
        videos,
        method,
        target,
        body,
        &[("x-requested-with", "test")],
    )
    .await
}

async fn call_with(
    videos: &Arc<Videos>,
    method: &str,
    target: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> Reply {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let request = Request {
        method: method.into(),
        path: path.into(),
        query: form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect(),
        headers: headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        body: body.map(|b| b.to_string().into_bytes()).unwrap_or_default(),
    };
    let response = videos.handle(request).await;
    let body = match response.body {
        Body::Empty => Vec::new(),
        Body::Bytes(bytes) => bytes,
        Body::File { file, len } => {
            let mut out = Vec::new();
            file.take(len).read_to_end(&mut out).await.unwrap();
            out
        }
        Body::Stream { mut reader, guard } => {
            let mut out = Vec::new();
            reader.read_to_end(&mut out).await.unwrap();
            drop(guard);
            out
        }
    };
    Reply {
        status: response.status,
        headers: response.headers,
        body,
    }
}

async fn idle(videos: &Videos) {
    for _ in 0..600 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if !videos.scan_status().running && videos.queue.lock().unwrap().is_empty() {
            return;
        }
    }
    panic!("the scan did not finish");
}

fn make_media(media: &Path) {
    let movie = media.join("Movies/Sample Movie (2020)");
    let show = media.join("Shows/Sample Show/Season 1");
    std::fs::create_dir_all(&movie).unwrap();
    std::fs::create_dir_all(&show).unwrap();
    let path = |p: PathBuf| p.to_string_lossy().into_owned();
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=320x240:rate=24",
        "-f",
        "lavfi",
        "-i",
        "sine",
        "-t",
        "6",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        &path(movie.join("sample.movie.2020.mp4")),
    ]);
    std::fs::write(
        movie.join("sample.movie.2020.en.srt"),
        "1\n00:00:01,000 --> 00:00:02,000\nHello\n\n",
    )
    .unwrap();
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x240:rate=24",
        "-f",
        "lavfi",
        "-i",
        "sine",
        "-t",
        "6",
        "-g",
        "48",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "ac3",
        &path(show.join("Sample.Show.S01E01.Pilot.mkv")),
    ]);
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x240:rate=24",
        "-f",
        "lavfi",
        "-i",
        "sine",
        "-t",
        "6",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        &path(show.join("Sample.Show.S01E02.mkv")),
    ]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_flow() {
    if !has_ffmpeg() {
        eprintln!("skipped: ffmpeg is not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let media = tmp.path().join("media");
    make_media(&media);
    let videos = Videos::open(&tmp.path().join("data"), &[]).unwrap();

    // The page and its scripts.
    let page = call(&videos, "GET", "/videos/", None).await;
    assert_eq!(page.status, 200);
    assert!(String::from_utf8_lossy(&page.body).contains("/videos/app.js"));
    assert_eq!(call(&videos, "GET", "/videos", None).await.status, 301);
    assert_eq!(
        call(&videos, "GET", "/videos/nope.js", None).await.status,
        404
    );

    // Writes need the custom header that cross-site pages can't send.
    let unheaded = call_with(&videos, "POST", "/videos/api/scan", None, &[]).await;
    assert_eq!(unheaded.status, 403);

    let missing = json!({ "name": "X", "type": "movies", "paths": [tmp.path().join("missing")] });
    let bad = call(&videos, "POST", "/videos/api/libraries", Some(missing)).await;
    assert_eq!(bad.status, 400);
    let relative = json!({ "name": "X", "type": "movies", "paths": ["media"] });
    assert_eq!(
        call(&videos, "POST", "/videos/api/libraries", Some(relative))
            .await
            .status,
        400
    );

    for (name, kind, dir) in [("Movies", "movies", "Movies"), ("Shows", "shows", "Shows")] {
        let body = json!({ "name": name, "type": kind, "paths": [media.join(dir)] });
        let added = call(&videos, "POST", "/videos/api/libraries", Some(body)).await;
        assert_eq!(added.status, 200, "{}", added.json());
    }
    idle(&videos).await;
    assert_eq!(videos.scan_status().errors, Vec::<String>::new());
    let libs = call(&videos, "GET", "/videos/api/libraries", None)
        .await
        .json();
    let counts: Vec<(String, i64)> = libs
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["name"].as_str().unwrap().into(),
                l["count"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(counts, [("Movies".into(), 1), ("Shows".into(), 1)]);

    // Browsing.
    let movies = call(&videos, "GET", "/videos/api/libraries/1", None)
        .await
        .json();
    assert_eq!(movies["items"][0]["title"], "Sample Movie");
    assert_eq!(movies["items"][0]["year"], 2020);
    let movie = movies["items"][0]["id"].as_i64().unwrap();
    let shows = call(&videos, "GET", "/videos/api/libraries/2", None)
        .await
        .json();
    let series_id = shows["series"][0]["id"].as_i64().unwrap();
    let series = call(
        &videos,
        "GET",
        &format!("/videos/api/series/{series_id}"),
        None,
    )
    .await
    .json();
    assert_eq!(series["series"]["title"], "Sample Show");
    let episodes: Vec<(i64, i64, String)> = series["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["season"].as_i64().unwrap(),
                e["episode"].as_i64().unwrap(),
                e["title"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(
        episodes,
        [(1, 1, "Pilot".into()), (1, 2, "Episode 2".into())]
    );
    let ep1 = series["episodes"][0]["id"].as_i64().unwrap();
    let item = call(&videos, "GET", &format!("/videos/api/items/{ep1}"), None)
        .await
        .json();
    assert_eq!(item["next"]["episode"], 2);
    assert_eq!(item["media"]["audio"][0]["codec"], "ac3");
    let search = call(&videos, "GET", "/videos/api/search?q=sample", None)
        .await
        .json();
    assert_eq!(search["movies"].as_array().unwrap().len(), 1);
    assert_eq!(search["series"].as_array().unwrap().len(), 1);

    // Direct play with byte ranges.
    let range = call_with(
        &videos,
        "GET",
        &format!("/videos/api/items/{movie}/direct"),
        None,
        &[("range", "bytes=0-99")],
    )
    .await;
    assert_eq!(range.status, 206);
    assert_eq!(range.body.len(), 100);
    assert!(
        range
            .header("content-range")
            .unwrap()
            .starts_with("bytes 0-99/")
    );

    // Playback plans.
    let caps = "vc=h264&ac=aac,mp3&containers=mp4";
    let direct = call(
        &videos,
        "GET",
        &format!("/videos/api/items/{movie}/plan?{caps}"),
        None,
    )
    .await
    .json();
    assert_eq!(direct["mode"], "direct");
    let mkv = call(
        &videos,
        "GET",
        &format!("/videos/api/items/{ep1}/plan?{caps}&start=3"),
        None,
    )
    .await
    .json();
    assert_eq!(mkv["mode"], "transcode");
    assert_eq!(mkv["copyVideo"], true);
    // AC3 becomes AAC.
    assert_eq!(mkv["copyAudio"], false);
    // Keyframes every two seconds, so a copied stream starts near 2 s.
    let start = mkv["start"].as_f64().unwrap();
    assert!((start - 2.0).abs() < 0.05, "start {start}");
    assert!(
        mkv["url"]
            .as_str()
            .unwrap()
            .starts_with(&format!("/videos/api/items/{ep1}/transcode?"))
    );

    // Conversion streams fragmented MP4.
    let stream = call(
        &videos,
        "GET",
        &format!("/videos/api/items/{ep1}/transcode?vc=h264&ac=aac&start=1"),
        None,
    )
    .await;
    assert_eq!(stream.status, 200);
    assert_eq!(stream.header("content-type"), Some("video/mp4"));
    assert_eq!(&stream.body[4..8], b"ftyp");
    assert!(stream.body.len() > 10_000);
    let encoded = call(
        &videos,
        "GET",
        &format!("/videos/api/items/{ep1}/transcode?vc=none&maxHeight=144"),
        None,
    )
    .await;
    assert_eq!(encoded.header("x-transcode-video"), Some("encode"));
    assert_eq!(&encoded.body[4..8], b"ftyp");
    // Finished conversions give their slot back.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        videos.transcodes.load(std::sync::atomic::Ordering::Relaxed),
        0
    );

    // Subtitles and thumbnails.
    let vtt = call(
        &videos,
        "GET",
        &format!("/videos/api/items/{movie}/subtitles/x0.vtt"),
        None,
    )
    .await;
    assert_eq!(vtt.status, 200);
    let text = String::from_utf8_lossy(&vtt.body);
    assert!(text.starts_with("WEBVTT"), "{text}");
    assert!(text.contains("00:01.000 --> 00:02.000\nHello"), "{text}");
    let image = call(
        &videos,
        "GET",
        &format!("/videos/api/items/{ep1}/image"),
        None,
    )
    .await;
    assert_eq!(image.status, 200);
    assert_eq!(image.header("content-type"), Some("image/jpeg"));
    assert_eq!(&image.body[..2], &[0xff, 0xd8]);
    let poster = call(
        &videos,
        "GET",
        &format!("/videos/api/series/{series_id}/image"),
        None,
    )
    .await;
    assert_eq!(poster.status, 200);

    // Progress, continue watching and next up.
    let progress = format!("/videos/api/items/{ep1}/progress");
    let r = call(&videos, "POST", &progress, Some(json!({ "position": 2 })))
        .await
        .json();
    assert_eq!(r, json!({ "watched": false, "position": 2.0 }));
    let home = call(&videos, "GET", "/videos/api/home", None).await.json();
    assert_eq!(home["continueWatching"][0]["id"], ep1);
    let r = call(&videos, "POST", &progress, Some(json!({ "position": 5.9 })))
        .await
        .json();
    assert_eq!(r["watched"], true);
    let home = call(&videos, "GET", "/videos/api/home", None).await.json();
    assert_eq!(home["continueWatching"].as_array().unwrap().len(), 0);
    assert_eq!(home["nextUp"][0]["episode"], 2);
    let unwatch = json!({ "watched": false });
    let r = call(
        &videos,
        "POST",
        &format!("/videos/api/series/{series_id}/watched"),
        Some(unwatch),
    )
    .await
    .json();
    assert_eq!(r["count"], 2);

    // Settings.
    let settings = call(&videos, "GET", "/videos/api/settings", None)
        .await
        .json();
    assert!(
        settings["versions"]["ffmpeg"]
            .as_str()
            .unwrap()
            .starts_with("ffmpeg")
    );
    let saved = call(
        &videos,
        "PUT",
        "/videos/api/settings",
        Some(json!({ "maxTranscodes": 2, "hwAccel": "nvenc" })),
    )
    .await;
    assert_eq!(saved.json()["config"]["maxTranscodes"], 2);
    assert_eq!(videos.config().max_transcodes, 2);
    let invalid = call(
        &videos,
        "PUT",
        "/videos/api/settings",
        Some(json!({ "hwAccel": "magic" })),
    )
    .await;
    assert_eq!(invalid.status, 400);
    let folders = call(
        &videos,
        "GET",
        &format!("/videos/api/fs?path={}", media.display()),
        None,
    )
    .await
    .json();
    let names: Vec<&str> = folders["dirs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Movies", "Shows"]);

    // Removed files leave the library on the next scan.
    std::fs::remove_file(media.join("Shows/Sample Show/Season 1/Sample.Show.S01E02.mkv")).unwrap();
    call(&videos, "POST", "/videos/api/scan", None).await;
    idle(&videos).await;
    let shows = call(&videos, "GET", "/videos/api/libraries/2", None)
        .await
        .json();
    assert_eq!(shows["series"][0]["episodes"], 1);

    // A missing drive keeps its items.
    std::fs::rename(media.join("Movies"), media.join("Unplugged")).unwrap();
    call(&videos, "POST", "/videos/api/libraries/1/scan", None).await;
    idle(&videos).await;
    let movies = call(&videos, "GET", "/videos/api/libraries/1", None)
        .await
        .json();
    assert_eq!(movies["items"].as_array().unwrap().len(), 1);
    assert_eq!(videos.scan_status().errors.len(), 1);

    assert_eq!(
        call(&videos, "DELETE", "/videos/api/libraries/1", None)
            .await
            .status,
        200
    );
    assert_eq!(
        call(&videos, "GET", "/videos/api/libraries/1", None)
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn shared_folders_become_a_movies_library() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = tmp.path().join("films");
    std::fs::create_dir(&folder).unwrap();
    let gone = tmp.path().join("gone");
    let videos = Videos::open(&tmp.path().join("data"), &[folder.clone(), gone]).unwrap();
    let libs = call(&videos, "GET", "/videos/api/libraries", None)
        .await
        .json();
    assert_eq!(libs[0]["name"], "Videos");
    assert_eq!(libs[0]["type"], "movies");
    assert_eq!(libs[0]["paths"], json!([folder]));
    drop(videos);
    // Only a new database takes them.
    let again = Videos::open(&tmp.path().join("data"), &[folder]).unwrap();
    let libs = call(&again, "GET", "/videos/api/libraries", None)
        .await
        .json();
    assert_eq!(libs.as_array().unwrap().len(), 1);
}
