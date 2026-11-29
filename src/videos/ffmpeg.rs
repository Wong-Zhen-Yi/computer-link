//! Running ffmpeg and ffprobe: probing, keyframes, thumbnails, subtitles and
//! the arguments for streamed conversion.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use super::config::{Config, HwAccel};

pub const TEXT_SUB_CODECS: &[&str] = &[
    "subrip",
    "srt",
    "ass",
    "ssa",
    "webvtt",
    "mov_text",
    "text",
    "microdvd",
    "subviewer",
];
pub const BITMAP_SUB_CODECS: &[&str] = &[
    "hdmv_pgs_subtitle",
    "dvd_subtitle",
    "dvb_subtitle",
    "xsub",
    "pgssub",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeStream {
    pub index: i64,
    pub codec_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pix_fmt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_layout: Option<String>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub disposition: HashMap<String, i64>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub tags: HashMap<String, String>,
}

impl ProbeStream {
    pub fn flag(&self, name: &str) -> bool {
        self.disposition.get(name).copied().unwrap_or(0) != 0
    }

    pub fn tag(&self, name: &str) -> Option<String> {
        self.tags
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    }

    /// Only what playback decisions and track menus need, for the database.
    pub fn slim(&self) -> Self {
        let keep = |names: &[&str], map: &HashMap<String, i64>| {
            names
                .iter()
                .filter_map(|n| map.get(*n).map(|v| (n.to_string(), *v)))
                .collect()
        };
        let mut tags = HashMap::new();
        for name in ["language", "title"] {
            if let Some(v) = self.tag(name) {
                tags.insert(name.to_string(), v);
            }
        }
        Self {
            disposition: keep(&["default", "forced", "attached_pic"], &self.disposition),
            tags,
            ..self.clone()
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ProbeFormat {
    pub format_name: Option<String>,
    pub duration: Option<String>,
    pub bit_rate: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Probe {
    pub format: ProbeFormat,
    pub streams: Vec<ProbeStream>,
}

/// The configured program, or the one on `PATH`.
pub fn binary(configured: &str, name: &str) -> PathBuf {
    if !configured.trim().is_empty() {
        return PathBuf::from(configured.trim());
    }
    crate::config::find_program(name).unwrap_or_else(|| PathBuf::from(name))
}

pub fn command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::CREATE_NO_WINDOW);
    command
}

struct Output {
    ok: bool,
    stdout: Vec<u8>,
    stderr: String,
}

async fn run(program: &Path, args: &[String], limit: Duration) -> Result<Output> {
    let out = tokio::time::timeout(
        limit,
        command(program)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output(),
    )
    .await
    .with_context(|| format!("{} took too long", program.display()))?
    .with_context(|| format!("could not run {}", program.display()))?;
    Ok(Output {
        ok: out.status.success(),
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

fn last_line(text: &str) -> &str {
    text.trim().lines().last().unwrap_or_default()
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

/// The first line of `-version`, or `None` when the program doesn't run.
pub async fn version(program: &Path) -> Option<String> {
    let out = run(
        program,
        &strings(&["-hide_banner", "-version"]),
        Duration::from_secs(10),
    )
    .await
    .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .next()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
}

pub async fn probe(ffprobe: &Path, file: &Path) -> Result<Probe> {
    let mut args = strings(&[
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
    ]);
    args.push(file.display().to_string());
    let out = run(ffprobe, &args, Duration::from_secs(60)).await?;
    if !out.ok {
        bail!("ffprobe failed: {}", last_line(&out.stderr));
    }
    serde_json::from_slice(&out.stdout).context("ffprobe printed unreadable output")
}

/// The time of the video keyframe at or before `t`. A copied video stream can
/// only start there, so the player needs it to keep its clock right.
pub async fn keyframe_at_or_before(ffprobe: &Path, file: &Path, t: f64) -> f64 {
    if t <= 0.0 {
        return 0.0;
    }
    let mut args = strings(&[
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "packet=pts_time,flags:format=start_time",
        "-read_intervals",
    ]);
    args.push(format!("{t:.3}%+#1"));
    args.extend(strings(&["-of", "json"]));
    args.push(file.display().to_string());
    let Ok(out) = run(ffprobe, &args, Duration::from_secs(20)).await else {
        return t;
    };
    if !out.ok {
        return t;
    }
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return t;
    };
    let number = |v: &serde_json::Value| v.as_str().and_then(|s| s.parse::<f64>().ok());
    let Some(pts) = number(&json["packets"][0]["pts_time"]) else {
        return t;
    };
    let base = number(&json["format"]["start_time"]).unwrap_or(0.0);
    let k = pts - base;
    if k >= 0.0 && k <= t + 0.05 { k } else { t }
}

/// Writes `out` through a temporary file, so a failed run leaves nothing.
async fn produce(ffmpeg: &Path, mut args: Vec<String>, out: &Path, what: &str) -> Result<()> {
    let tmp = out.with_extension("tmp");
    args.push(tmp.display().to_string());
    let result = run(ffmpeg, &args, Duration::from_secs(600)).await;
    match result {
        Ok(o) if o.ok && tmp.is_file() => {
            std::fs::rename(&tmp, out)?;
            Ok(())
        }
        Ok(o) => {
            let _ = std::fs::remove_file(&tmp);
            bail!("{what} failed: {}", last_line(&o.stderr))
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// One frame as a JPEG.
pub async fn thumbnail(ffmpeg: &Path, file: &Path, at: f64, out: &Path) -> Result<()> {
    let mut args = strings(&["-hide_banner", "-loglevel", "error", "-y", "-ss"]);
    args.push(at.max(0.0).to_string());
    args.push("-i".into());
    args.push(file.display().to_string());
    args.extend(strings(&[
        "-frames:v",
        "1",
        "-vf",
        "scale=640:-2",
        "-q:v",
        "4",
        "-f",
        "image2",
        "-c:v",
        "mjpeg",
    ]));
    produce(ffmpeg, args, out, "thumbnail").await
}

/// An embedded text track (by absolute stream index) or a subtitle file, as
/// WebVTT.
pub async fn to_webvtt(ffmpeg: &Path, input: &Path, stream: Option<i64>, out: &Path) -> Result<()> {
    let mut args = strings(&["-hide_banner", "-loglevel", "error", "-y", "-i"]);
    args.push(input.display().to_string());
    if let Some(stream) = stream {
        args.push("-map".into());
        args.push(format!("0:{stream}"));
    }
    args.extend(strings(&["-f", "webvtt"]));
    produce(ffmpeg, args, out, "subtitle conversion").await
}

pub struct Transcode<'a> {
    pub input: &'a Path,
    pub start: f64,
    /// Absolute stream index of the audio track, or `None` for the first.
    pub audio_stream: Option<i64>,
    /// Absolute stream index of a picture subtitle to burn in.
    pub burn_subtitle: Option<i64>,
    pub copy_video: bool,
    pub copy_audio: bool,
    pub max_height: i64,
    pub video_kbps: i64,
    pub hevc_tag: bool,
}

/// Arguments that write fragmented MP4 to stdout. It needs no seekable
/// output, so the browser can start playing on the first fragment.
pub fn transcode_args(req: &Transcode, cfg: &Config) -> Vec<String> {
    let mut args = strings(&["-hide_banner", "-loglevel", "error", "-nostdin"]);
    let encode = !req.copy_video;
    let hw = if encode { cfg.hw_accel } else { HwAccel::None };

    if hw == HwAccel::Vaapi {
        args.push("-vaapi_device".into());
        args.push(cfg.vaapi_device.clone());
    }
    if req.start > 0.0 {
        args.push("-ss".into());
        args.push(format!("{:.3}", req.start));
    }
    args.push("-i".into());
    args.push(req.input.display().to_string());

    if encode {
        // Scale down only, keep the aspect ratio and even dimensions.
        let scale = format!("scale=-2:'min({},ih)'", req.max_height);
        let mut chain = match req.burn_subtitle {
            Some(s) => format!("[0:v:0][0:{s}]overlay,"),
            None => "[0:v:0]".into(),
        };
        chain += &scale;
        chain += ",format=yuv420p";
        if hw == HwAccel::Vaapi {
            chain += ",format=nv12,hwupload";
        }
        chain += "[v]";
        args.extend(["-filter_complex".into(), chain, "-map".into(), "[v]".into()]);
    } else {
        args.extend(strings(&["-map", "0:v:0"]));
    }
    args.push("-map".into());
    args.push(match req.audio_stream {
        Some(a) => format!("0:{a}"),
        None => "0:a:0?".into(),
    });

    if req.copy_video {
        args.extend(strings(&["-c:v", "copy"]));
        if req.hevc_tag {
            args.extend(strings(&["-tag:v", "hvc1"]));
        }
    } else {
        let kbps = req.video_kbps;
        let rate = [
            "-b:v".to_string(),
            format!("{kbps}k"),
            "-maxrate".into(),
            format!("{}k", (kbps as f64 * 1.5).round() as i64),
            "-bufsize".into(),
            format!("{}k", kbps * 2),
        ];
        let codec: &[&str] = match hw {
            HwAccel::Nvenc => &["-c:v", "h264_nvenc", "-preset", "p4", "-profile:v", "high"],
            HwAccel::Qsv => &[
                "-c:v",
                "h264_qsv",
                "-preset",
                "veryfast",
                "-profile:v",
                "high",
            ],
            HwAccel::Vaapi => &["-c:v", "h264_vaapi", "-profile:v", "high"],
            HwAccel::Amf => &[
                "-c:v",
                "h264_amf",
                "-quality",
                "speed",
                "-profile:v",
                "high",
            ],
            HwAccel::Videotoolbox => &["-c:v", "h264_videotoolbox", "-profile:v", "high"],
            HwAccel::None => &[
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-profile:v",
                "high",
                "-crf",
                "21",
            ],
        };
        args.extend(strings(codec));
        args.extend(rate);
        // A keyframe every two seconds or so keeps fragments small, so
        // playback starts quickly.
        args.extend(strings(&["-g", "48", "-keyint_min", "24"]));
    }

    if req.copy_audio {
        args.extend(strings(&["-c:a", "copy"]));
    } else {
        args.extend(strings(&["-c:a", "aac", "-b:a", "192k", "-ac", "2"]));
    }
    args.extend(strings(&[
        "-sn",
        "-dn",
        "-map_metadata",
        "-1",
        "-map_chapters",
        "-1",
        "-avoid_negative_ts",
        "make_zero",
        "-movflags",
        "frag_keyframe+empty_moov+default_base_moof",
        "-f",
        "mp4",
        "pipe:1",
    ]));
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_streams_skip_the_encoder() {
        let req = Transcode {
            input: Path::new("/m/a.mkv"),
            start: 12.5,
            audio_stream: Some(2),
            burn_subtitle: None,
            copy_video: true,
            copy_audio: false,
            max_height: 1080,
            video_kbps: 8000,
            hevc_tag: true,
        };
        let args = transcode_args(&req, &Config::default()).join(" ");
        assert!(args.contains("-ss 12.500 -i /m/a.mkv"), "{args}");
        assert!(
            args.contains("-map 0:v:0 -map 0:2 -c:v copy -tag:v hvc1"),
            "{args}"
        );
        assert!(args.contains("-c:a aac"), "{args}");
        assert!(args.ends_with("-f mp4 pipe:1"), "{args}");
    }

    #[test]
    fn burning_subtitles_encodes() {
        let req = Transcode {
            input: Path::new("a.mkv"),
            start: 0.0,
            audio_stream: None,
            burn_subtitle: Some(4),
            copy_video: false,
            copy_audio: true,
            max_height: 720,
            video_kbps: 4000,
            hevc_tag: false,
        };
        let cfg = Config {
            hw_accel: HwAccel::Nvenc,
            ..Config::default()
        };
        let args = transcode_args(&req, &cfg).join(" ");
        assert!(!args.contains("-ss"), "{args}");
        assert!(
            args.contains("[0:v:0][0:4]overlay,scale=-2:'min(720,ih)',format=yuv420p[v]"),
            "{args}"
        );
        assert!(args.contains("h264_nvenc"), "{args}");
        assert!(args.contains("-maxrate 6000k -bufsize 8000k"), "{args}");
        assert!(args.contains("-map 0:a:0? -c:v"), "{args}");
    }
}
