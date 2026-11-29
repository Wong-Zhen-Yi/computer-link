//! Playback decisions, streaming, conversion, subtitles and artwork.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use super::Videos;
use super::db::Item;
use super::ffmpeg::{self, BITMAP_SUB_CODECS, ProbeStream, TEXT_SUB_CODECS, Transcode};
use super::http::{Body, HttpError, Reply, Request, Response, mime_for, send_file};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioTrack {
    pub index: i64,
    pub codec: Option<String>,
    pub channels: Option<i64>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub default: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleTrack {
    pub key: String,
    /// Text tracks are sent as WebVTT. Picture tracks can only be burned in.
    pub kind: &'static str,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub forced: bool,
    pub default: bool,
    pub external: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoTrack {
    pub codec: Option<String>,
    pub profile: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub pix_fmt: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaInfo {
    pub container: Option<String>,
    pub duration: Option<f64>,
    pub size: i64,
    pub bitrate: Option<i64>,
    pub video: Option<VideoTrack>,
    pub audio: Vec<AudioTrack>,
    pub subtitles: Vec<SubtitleTrack>,
}

/// A subtitle file next to a video.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalSub {
    pub path: String,
    pub lang: Option<String>,
    pub forced: bool,
    pub format: String,
}

#[derive(Deserialize, Default)]
struct StoredProbe {
    #[serde(default)]
    streams: Vec<ProbeStream>,
}

pub fn external_subs(item: &Item) -> Vec<ExternalSub> {
    serde_json::from_str(&item.external_subs).unwrap_or_default()
}

pub fn media_info(item: &Item) -> MediaInfo {
    let probe: StoredProbe = item
        .probe_json
        .as_deref()
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default();
    let video = probe
        .streams
        .iter()
        .find(|s| s.codec_type == "video" && !s.flag("attached_pic"))
        .map(|v| VideoTrack {
            codec: v.codec_name.clone(),
            profile: v.profile.clone(),
            width: v.width,
            height: v.height,
            pix_fmt: v.pix_fmt.clone(),
        });
    let audio = probe
        .streams
        .iter()
        .filter(|s| s.codec_type == "audio")
        .map(|s| AudioTrack {
            index: s.index,
            codec: s.codec_name.clone(),
            channels: s.channels,
            language: s.tag("language"),
            title: s.tag("title"),
            default: s.flag("default"),
        })
        .collect();
    let mut subtitles = Vec::new();
    for s in probe.streams.iter().filter(|s| s.codec_type == "subtitle") {
        let codec = s.codec_name.clone().unwrap_or_default();
        let kind = if TEXT_SUB_CODECS.contains(&codec.as_str()) {
            "text"
        } else if BITMAP_SUB_CODECS.contains(&codec.as_str()) {
            "bitmap"
        } else {
            continue;
        };
        subtitles.push(SubtitleTrack {
            key: format!("s{}", s.index),
            kind,
            codec: Some(codec),
            language: s.tag("language"),
            title: s.tag("title"),
            forced: s.flag("forced"),
            default: s.flag("default"),
            external: false,
        });
    }
    for (i, x) in external_subs(item).into_iter().enumerate() {
        subtitles.push(SubtitleTrack {
            key: format!("x{i}"),
            kind: "text",
            codec: Some(x.format),
            language: x.lang,
            title: None,
            forced: x.forced,
            default: false,
            external: true,
        });
    }
    MediaInfo {
        container: item.container.clone(),
        duration: item.duration,
        size: item.size,
        bitrate: item.bitrate,
        video,
        audio,
        subtitles,
    }
}

const BITRATE_BY_HEIGHT: &[(i64, i64)] = &[
    (2160, 20000),
    (1440, 12000),
    (1080, 8000),
    (720, 4000),
    (480, 1800),
    (360, 1000),
    (0, 700),
];

#[derive(Debug, PartialEq)]
pub struct Decision {
    pub direct: bool,
    pub start: f64,
    pub copy_video: bool,
    pub copy_audio: bool,
    pub max_height: i64,
    pub video_kbps: i64,
    pub audio_stream: Option<i64>,
    pub burn_subtitle: Option<i64>,
    pub hevc_tag: bool,
}

fn number(req: &Request, key: &str) -> Option<f64> {
    req.query(key)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

/// How a browser should play an item, from what it says it can decode:
/// `vc`/`ac` (codecs it plays inside MP4), `containers` (played directly),
/// `audio` (stream index), `burn` (a picture subtitle), `maxHeight`, `start`
/// and `forceTranscode`. The same inputs always give the same answer, so
/// `/plan` and `/transcode` agree.
pub fn decide(item: &Item, req: &Request) -> Result<Decision, HttpError> {
    let info = media_info(item);
    let duration = item.duration.unwrap_or(0.0);
    let start = number(req, "start")
        .unwrap_or(0.0)
        .clamp(0.0, (duration - 1.0).max(0.0));
    let max_height = number(req, "maxHeight")
        .filter(|h| *h != 0.0)
        .unwrap_or(1080.0)
        .round()
        .clamp(144.0, 4320.0) as i64;
    let list = |key: &str, default: &str| -> HashSet<String> {
        req.query(key)
            .unwrap_or(default)
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    let video_codecs = list("vc", "h264");
    let audio_codecs = list("ac", "aac,mp3");
    let containers = list("containers", "");
    let force = req.query("forceTranscode") == Some("1");

    let default_audio = info.audio.iter().find(|a| a.default).or(info.audio.first());
    let audio = match req.query("audio").filter(|a| !a.is_empty()) {
        Some(index) => {
            let index: i64 = index
                .parse()
                .map_err(|_| HttpError::new(400, "That audio track does not exist."))?;
            Some(
                info.audio
                    .iter()
                    .find(|a| a.index == index)
                    .ok_or_else(|| HttpError::new(400, "That audio track does not exist."))?,
            )
        }
        None => default_audio,
    };

    let burn = match req.query("burn").filter(|b| !b.is_empty()) {
        Some(key) => Some(
            info.subtitles
                .iter()
                .find(|s| s.key == key && s.kind == "bitmap" && !s.external)
                .ok_or_else(|| {
                    HttpError::new(
                        400,
                        "Only embedded picture-based subtitles can be burned in.",
                    )
                })?,
        ),
        None => None,
    };

    let v = info
        .video
        .as_ref()
        .ok_or_else(|| HttpError::new(415, "This file has no video stream."))?;
    let codec = v.codec.as_deref().unwrap_or_default();
    let pix = v.pix_fmt.as_deref().unwrap_or_default();
    let ten_bit = pix.contains("10") || pix.contains("12");
    let video_ok = !codec.is_empty()
        && video_codecs.contains(codec)
        && v.height.unwrap_or(0) <= max_height
        && !(codec == "h264" && ten_bit);
    let audio_ok =
        audio.is_none_or(|a| a.codec.as_deref().is_some_and(|c| audio_codecs.contains(c)));

    // Direct play sends the file untouched. Browsers ignore extra audio
    // tracks, so only the first one qualifies.
    let container = item.container.as_deref().unwrap_or_default();
    let direct_container = (["mp4", "m4v", "mov"].contains(&container)
        && containers.contains("mp4"))
        || (container == "webm"
            && containers.contains("webm")
            && ["vp8", "vp9", "av1"].contains(&codec));
    let direct_audio = audio.is_none_or(|a| Some(a.index) == info.audio.first().map(|f| f.index));
    let direct =
        !force && burn.is_none() && direct_container && video_ok && audio_ok && direct_audio;

    let copy_video = !force && burn.is_none() && video_ok;
    let target = max_height.min(v.height.unwrap_or(max_height));
    let video_kbps = BITRATE_BY_HEIGHT
        .iter()
        .find(|(h, _)| target >= *h)
        .map_or(700, |(_, k)| *k);
    Ok(Decision {
        direct,
        start,
        copy_video,
        copy_audio: audio_ok,
        max_height,
        video_kbps,
        audio_stream: audio.map(|a| a.index),
        burn_subtitle: burn.and_then(|b| b.key[1..].parse().ok()),
        hevc_tag: copy_video && codec == "hevc",
    })
}

fn direct_type(container: Option<&str>) -> &'static str {
    match container.unwrap_or_default() {
        "mp4" | "m4v" | "mov" => "video/mp4",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

fn encode_query(pairs: &[(String, String)]) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

impl Videos {
    pub async fn direct(&self, req: &Request, item: &Item) -> Reply {
        send_file(
            req,
            Path::new(&item.path),
            direct_type(item.container.as_deref()),
            "private, max-age=3600",
        )
        .await
    }

    pub async fn plan(&self, req: &Request, item: &Item) -> Reply {
        let d = decide(item, req)?;
        if d.direct {
            return Ok(Response::json(&serde_json::json!({
                "mode": "direct",
                "url": format!("/videos/api/items/{}/direct", item.id),
                "start": 0,
                "copyVideo": true,
                "copyAudio": true,
            })));
        }
        // A copied video stream can only begin on a keyframe; say where it
        // really starts.
        let start = if d.copy_video {
            ffmpeg::keyframe_at_or_before(&self.ffprobe(), Path::new(&item.path), d.start).await
        } else {
            d.start
        };
        let mut pairs: Vec<(String, String)> = req
            .query
            .iter()
            .filter(|(k, _)| k != "start")
            .cloned()
            .collect();
        pairs.push(("start".into(), start.to_string()));
        Ok(Response::json(&serde_json::json!({
            "mode": "transcode",
            "url": format!("/videos/api/items/{}/transcode?{}", item.id, encode_query(&pairs)),
            "start": start,
            "copyVideo": d.copy_video,
            "copyAudio": d.copy_audio,
        })))
    }

    pub async fn transcode(self: &Arc<Self>, req: &Request, item: &Item) -> Reply {
        let config = self.config();
        let d = decide(item, req)?;
        let response = Response::new(200, "video/mp4", Body::Empty)
            .with("Cache-Control", "no-store")
            .with(
                "X-Transcode-Video",
                if d.copy_video { "copy" } else { "encode" },
            )
            .with(
                "X-Transcode-Audio",
                if d.copy_audio { "copy" } else { "encode" },
            );
        if req.method == "HEAD" {
            return Ok(response);
        }
        let slot = TranscodeSlot::take(self.clone(), config.max_transcodes).ok_or_else(|| {
            HttpError::new(
                503,
                "The host is already converting as many videos as it is allowed to. \
                 Try again when another stream stops.",
            )
        })?;
        let args = ffmpeg::transcode_args(
            &Transcode {
                input: Path::new(&item.path),
                start: d.start,
                audio_stream: d.audio_stream,
                burn_subtitle: d.burn_subtitle,
                copy_video: d.copy_video,
                copy_audio: d.copy_audio,
                max_height: d.max_height,
                video_kbps: d.video_kbps,
                hevc_tag: d.hevc_tag,
            },
            &config,
        );
        let mut child = ffmpeg::command(&self.ffmpeg())
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow::anyhow!("could not start ffmpeg: {e}"))?;
        let stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let path = item.path.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let mut tail = Vec::new();
            let collect = async {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    tail.extend_from_slice(&buf[..n]);
                    if tail.len() > 4000 {
                        tail.drain(..tail.len() - 4000);
                    }
                }
            };
            let finished = tokio::select! {
                (status, ()) = async { tokio::join!(child.wait(), collect) } => status.ok(),
                // The viewer went away (the sender is dropped with the body).
                _ = stopped => None,
            };
            match finished {
                Some(status) if !status.success() => log::warn!(
                    "videos: ffmpeg failed ({status}) for {path}: {}",
                    String::from_utf8_lossy(&tail).trim()
                ),
                Some(_) => {}
                None => {
                    let _ = child.kill().await;
                }
            }
        });
        let mut response = response;
        response.body = Body::Stream {
            reader: Box::pin(stdout),
            guard: Box::new(stop),
        };
        Ok(response)
    }

    pub async fn subtitle(&self, req: &Request, item: &Item, key: &str) -> Reply {
        let info = media_info(item);
        let track = info
            .subtitles
            .iter()
            .find(|s| s.key == key && s.kind == "text")
            .ok_or_else(|| HttpError::new(404, "That subtitle track is not available as text."))?;
        let out = self
            .dir
            .join("cache")
            .join("subs")
            .join(format!("{}-{key}-{}.vtt", item.id, item.mtime));
        if !out.is_file() {
            let number: i64 = key[1..].parse().unwrap_or(-1);
            let (input, stream) = if track.external {
                let subs = external_subs(item);
                let sub = usize::try_from(number)
                    .ok()
                    .and_then(|i| subs.get(i))
                    .ok_or_else(|| HttpError::new(404, "That subtitle file is gone."))?;
                (PathBuf::from(&sub.path), None)
            } else {
                (PathBuf::from(&item.path), Some(number))
            };
            let ffmpeg = self.ffmpeg();
            let target = out.clone();
            self.job(&out, async move {
                ffmpeg::to_webvtt(&ffmpeg, &input, stream, &target).await
            })
            .await
            .map_err(|e| HttpError::new(500, format!("{e:#}")))?;
        }
        send_file(
            req,
            &out,
            "text/vtt; charset=utf-8",
            "private, max-age=86400",
        )
        .await
    }

    pub async fn item_image(&self, req: &Request, item: &Item) -> Reply {
        if let Some(poster) = &item.poster_path
            && Path::new(poster).is_file()
        {
            return send_file(
                req,
                Path::new(poster),
                mime_for(Path::new(poster)),
                "private, max-age=86400",
            )
            .await;
        }
        let out = self
            .dir
            .join("cache")
            .join("thumbs")
            .join(format!("item-{}-{}.jpg", item.id, item.mtime));
        if !out.is_file() {
            let at = item.duration.map_or(5.0, |d| (d * 0.2).min(600.0));
            let ffmpeg = self.ffmpeg();
            let (input, target) = (PathBuf::from(&item.path), out.clone());
            self.job(&out, async move {
                ffmpeg::thumbnail(&ffmpeg, &input, at, &target).await
            })
            .await
            .map_err(|_| HttpError::new(404, "No image for this item."))?;
        }
        send_file(req, &out, "image/jpeg", "private, max-age=86400").await
    }

    pub async fn series_image(&self, req: &Request, series_id: i64) -> Reply {
        let (poster, first) = {
            let db = self.db();
            let poster: Option<Option<String>> = db
                .query_row(
                    "SELECT poster_path FROM series WHERE id = ?1",
                    [series_id],
                    |r| r.get(0),
                )
                .ok();
            let Some(poster) = poster else {
                return Err(HttpError::new(404, "Series not found."));
            };
            let first = super::db::query_items(
                &db,
                "SELECT i.* FROM items i WHERE i.series_id = ?1 \
                 ORDER BY i.season IS NULL, i.season, i.episode, i.sort_title LIMIT 1",
                [series_id],
            )?
            .into_iter()
            .next();
            (poster, first)
        };
        if let Some(poster) = poster
            && Path::new(&poster).is_file()
        {
            return send_file(
                req,
                Path::new(&poster),
                mime_for(Path::new(&poster)),
                "private, max-age=86400",
            )
            .await;
        }
        let first = first.ok_or_else(|| HttpError::new(404, "No image for this series."))?;
        self.item_image(req, &first).await
    }
}

/// Counts a running conversion until dropped.
pub struct TranscodeSlot(Arc<Videos>);

impl TranscodeSlot {
    fn take(videos: Arc<Videos>, max: u32) -> Option<Self> {
        let taken = videos
            .transcodes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < max as usize).then_some(n + 1)
            });
        taken.ok().map(|_| Self(videos))
    }
}

impl Drop for TranscodeSlot {
    fn drop(&mut self) {
        self.0.transcodes.fetch_sub(1, Ordering::AcqRel);
    }
}
