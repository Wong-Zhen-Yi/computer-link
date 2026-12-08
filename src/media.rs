//! GStreamer pipelines for each platform.
//!
//! Elements are chosen at run time from whatever the local GStreamer install
//! provides, preferring hardware encoders and decoders.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;

#[cfg(test)]
use crate::profile::PathHint;
use crate::profile::{EncoderPolicy, EncoderTier, Profile};

pub fn init() -> Result<()> {
    gst::init().context("could not start GStreamer; is it installed?")?;
    #[cfg(target_os = "linux")]
    crate::screen::register().context("could not register the screen capture element")?;
    Ok(())
}

pub struct Capabilities {
    pub encoders: Vec<&'static str>,
    pub decoders: Vec<&'static str>,
    pub desktop_audio: bool,
}

impl Capabilities {
    pub fn detect() -> Result<Self> {
        init()?;
        Ok(Self {
            encoders: encoder_candidates(),
            decoders: decoder_candidates(),
            desktop_audio: host_audio(Profile::Work).is_some(),
        })
    }
}

pub fn format_candidates(candidates: &[&str]) -> String {
    if candidates.is_empty() {
        "none found".to_string()
    } else {
        candidates
            .iter()
            .map(|c| match codec_name(c) {
                // "x264 (software)" becomes "x264 (software, x264enc)", not "(software) (x264enc)".
                Some(name) => match name.strip_suffix(')') {
                    Some(open) => format!("{open}, {c})"),
                    None => format!("{name} ({c})"),
                },
                None => c.to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// A readable name for a known H.264 encoder or decoder element.
pub fn codec_name(factory: &str) -> Option<&'static str> {
    Some(match factory {
        "nvh264enc" => "NVIDIA NVENC",
        "nvautogpuh264enc" => "NVIDIA NVENC (automatic GPU selection)",
        "nvd3d11h264enc" => "NVIDIA NVENC (Direct3D 11)",
        "amfh264enc" => "AMD AMF",
        "qsvh264enc" => "Intel Quick Sync",
        "mfh264enc" => "Media Foundation",
        "vah264enc" => "VA-API",
        "vah264lpenc" => "VA-API (low power)",
        "vulkanh264enc" | "vulkanh264dec" => "Vulkan Video",
        "vtenc_h264_hw" => "Apple VideoToolbox (hardware only)",
        "vtenc_h264" => "Apple VideoToolbox",
        "x264enc" => "x264 (software)",
        "openh264enc" => "OpenH264 (software)",
        "nvh264dec" => "NVIDIA NVDEC",
        "d3d11h264dec" => "Direct3D 11 (hardware)",
        "vah264dec" => "VA-API",
        "qsvh264dec" => "Intel Quick Sync",
        "v4l2slh264dec" | "v4l2h264dec" => "Video4Linux2",
        "vtdec_hw" => "Apple VideoToolbox (hardware only)",
        "vtdec" => "Apple VideoToolbox",
        "avdec_h264" => "FFmpeg (software)",
        "openh264dec" => "OpenH264 (software)",
        _ => return None,
    })
}

/// The element factories a `gst::parse::launch` description uses.
pub fn elements(desc: &str) -> Vec<String> {
    desc.split('!')
        .filter_map(|segment| segment.split_whitespace().next())
        // Caps such as `video/x-raw,...` and pad references such as `name.` aren't elements.
        .filter(|name| !name.contains(['/', '.', ',', '=']))
        .map(str::to_string)
        .collect()
}

/// Picks up plugins installed since GStreamer started, from the folders it
/// already loads plugins from.
pub fn rescan_plugins() {
    let registry = gst::Registry::get();
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    for plugin in registry.plugins() {
        if let Some(dir) = plugin
            .filename()
            .and_then(|f| f.parent().map(|d| d.to_path_buf()))
            && !dirs.contains(&dir)
        {
            dirs.push(dir);
        }
    }
    for dir in dirs {
        registry.scan_path(dir);
    }
}

pub fn available(factory: &str) -> bool {
    gst::ElementFactory::find(factory).is_some()
}

/// Hardware first, software last. The first one that starts is used.
pub fn encoder_candidates() -> Vec<&'static str> {
    let list: &[&str] = if cfg!(target_os = "windows") {
        &[
            "nvd3d11h264enc",
            "nvh264enc",
            "nvautogpuh264enc",
            "amfh264enc",
            "qsvh264enc",
            "mfh264enc",
            "x264enc",
            "openh264enc",
        ]
    } else if cfg!(target_os = "macos") {
        &["vtenc_h264_hw", "vtenc_h264", "x264enc", "openh264enc"]
    } else {
        &[
            "nvh264enc",
            "nvautogpuh264enc",
            "vah264lpenc",
            "vah264enc",
            "qsvh264enc",
            "vulkanh264enc",
            "x264enc",
            "openh264enc",
        ]
    };
    list.iter()
        .copied()
        .filter(|e| available(e) && (*e != "vulkanh264enc" || available("vulkanupload")))
        .collect()
}

/// The highest frame rate a viewer asks for. Capped at 60: the handshake can
/// carry more, but sessions capture at no more than 60 fps.
pub const HIGH_FPS: u32 = 60;

/// Threads for software color conversion, x264, and software decode.
/// One core stays free when the machine has more than two, and the count
/// never exceeds four: extra threads add latency and crowd a low-spec laptop
/// that is also drawing the window and sending input.
pub fn software_threads() -> u32 {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    let usable = if cores > 2 { cores - 1 } else { cores };
    usable.clamp(1, 4) as u32
}

fn threaded_convert(suffix: &str) -> String {
    let base = format!("videoconvert n-threads={}", software_threads());
    if suffix.is_empty() {
        base
    } else {
        format!("{base} ! {suffix}")
    }
}

/// The frame rate a viewer decoding with `decoder` asks for. Software decoders
/// keep to the profile's rate, and so does a profile that adds playout delay,
/// since it shows every frame.
pub fn viewer_fps(decoder: &str, profile: Profile) -> u32 {
    let software = matches!(decoder, "avdec_h264" | "openh264dec");
    if software || !profile.playback_policy().leaky_queue {
        profile.fps()
    } else {
        HIGH_FPS
    }
}

/// The frame rate to capture at with `encoder` for a viewer that asked for
/// `requested` (0 from viewers that don't say). Software encoders can't keep up
/// beyond the profile's rate. Windows capture hasn't been tried faster yet.
pub fn session_fps(encoder: &str, profile: Profile, requested: u32) -> u32 {
    let base = profile.fps();
    let software = matches!(encoder, "x264enc" | "openh264enc" | "mfh264enc");
    if software || !cfg!(any(target_os = "linux", target_os = "macos")) {
        return base;
    }
    requested.clamp(base, HIGH_FPS)
}

pub fn decoder_candidates() -> Vec<&'static str> {
    let list: &[&str] = if cfg!(target_os = "windows") {
        &[
            "d3d11h264dec",
            "nvh264dec",
            "qsvh264dec",
            "avdec_h264",
            "openh264dec",
        ]
    } else if cfg!(target_os = "macos") {
        &["vtdec_hw", "vtdec", "avdec_h264", "openh264dec"]
    } else {
        &[
            "nvh264dec",
            "vah264dec",
            "qsvh264dec",
            "v4l2slh264dec",
            "v4l2h264dec",
            "vulkanh264dec",
            "avdec_h264",
            "openh264dec",
        ]
    };
    list.iter()
        .copied()
        .filter(|e| available(e) && (*e != "vulkanh264dec" || available("vulkandownload")))
        .collect()
}

fn video_sink() -> &'static str {
    if cfg!(target_os = "windows") {
        "d3d11videosink"
    } else {
        "glimagesink"
    }
}

fn audio_sink() -> &'static str {
    if cfg!(target_os = "windows") {
        "wasapi2sink"
    } else if cfg!(target_os = "macos") {
        "osxaudiosink"
    } else if available("pulsesink") {
        "pulsesink"
    } else {
        "autoaudiosink"
    }
}

/// Screen capture through `encoder` into an appsink named `sink`.
/// The capture element is named `cap` and the encoder `enc`.
pub fn host_video(encoder: &str, fps: u32) -> String {
    // OpenH264's sink accepts only planar I420.
    let raw_format = if encoder == "openh264enc" {
        "I420"
    } else {
        "NV12"
    };
    // Never queue raw frames: if the encoder falls behind, drop the old one.
    let leaky = "queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream";
    let out = "h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au \
               ! appsink name=sink sync=false max-buffers=8";
    if cfg!(target_os = "windows") {
        let gpu = matches!(
            encoder,
            "nvd3d11h264enc" | "amfh264enc" | "qsvh264enc" | "mfh264enc"
        );
        let convert = if gpu {
            "d3d11convert ! video/x-raw(memory:D3D11Memory),format=NV12".to_string()
        } else {
            format!("d3d11download ! videoconvert ! video/x-raw,format={raw_format}")
        };
        format!(
            "d3d11screencapturesrc name=cap show-cursor=true ! video/x-raw(memory:D3D11Memory),framerate={fps}/1 \
             ! {leaky} ! {convert} ! {encoder} name=enc ! {out}"
        )
    } else if cfg!(target_os = "macos") {
        // `avfvideosrc` (`AVCaptureScreenInput`) hands out NV12 itself, which
        // spares a CPU conversion of every Retina frame (it picks UYVY
        // otherwise). `videoconvert n-threads` is a no-op in passthrough and
        // speeds up OpenH264's I420 conversion. The source reports a bogus
        // pixel aspect ratio unless one is asked for.
        format!(
            "avfvideosrc name=cap capture-screen=true capture-screen-cursor=true \
             ! video/x-raw,format=NV12,framerate={fps}/1,pixel-aspect-ratio=1/1 \
             ! {leaky} ! {} ! video/x-raw,format={raw_format} ! {encoder} name=enc ! {out}",
            threaded_convert("")
        )
    } else {
        // NVENC takes the X server's BGRx directly and converts on the GPU.
        // `n-threads` is a no-op in passthrough and speeds up any driver that
        // negotiates NV12 instead. The count stays within `software_threads`.
        let convert = match encoder {
            "nvh264enc" | "nvautogpuh264enc" => threaded_convert(""),
            "vulkanh264enc" => threaded_convert("video/x-raw,format=NV12 ! vulkanupload"),
            _ => threaded_convert(&format!("video/x-raw,format={raw_format}")),
        };
        format!(
            "{} name=cap show-pointer=true ! video/x-raw,framerate={fps}/1 \
             ! {leaky} ! {convert} ! {encoder} name=enc ! {out}",
            x11_capture()
        )
    }
}

/// The X11 capture element: `clxshmsrc` (`screen`), or `ximagesrc` on a
/// display it can't read. `ximagesrc` grabs the whole X server for every frame,
/// which slows down a game running on the host.
#[cfg(target_os = "linux")]
fn x11_capture() -> &'static str {
    match crate::screen::check() {
        Ok(()) => "clxshmsrc",
        Err(e) => {
            log::warn!("capturing the screen with ximagesrc, which slows games down: {e:#}");
            "ximagesrc use-damage=false"
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn x11_capture() -> &'static str {
    unreachable!("only Linux captures X11")
}

/// The screen as one JPEG a second into an appsink named `sink`, scaled down
/// to `max_width` when wider. 4:4:4 chroma keeps coloured text sharp.
pub fn host_preview(max_width: u32) -> String {
    let src = if cfg!(target_os = "windows") {
        "d3d11screencapturesrc show-cursor=true ! video/x-raw(memory:D3D11Memory),framerate=1/1 \
         ! d3d11download"
    } else if cfg!(target_os = "macos") {
        // Capture once a second rather than dropping frames afterwards, and
        // ask for a pixel aspect ratio: the source's own makes videoscale fail.
        "avfvideosrc capture-screen=true capture-screen-cursor=true \
         ! video/x-raw,format=NV12,framerate=1/1,pixel-aspect-ratio=1/1"
    } else {
        &format!(
            "{} show-pointer=true ! video/x-raw,framerate=1/1",
            x11_capture()
        )
    };
    format!(
        "{src} ! videoscale method=lanczos ! videoconvert \
         ! video/x-raw,format=Y444,width=[1,{max_width}],pixel-aspect-ratio=1/1 \
         ! jpegenc quality=92 ! appsink name=sink sync=false max-buffers=1 drop=true"
    )
}

#[derive(Clone, Copy)]
pub struct EncoderSettings {
    pub profile: Profile,
    policy: EncoderPolicy,
}

impl EncoderSettings {
    pub fn from_policy(policy: EncoderPolicy) -> Self {
        Self {
            profile: policy.profile,
            policy,
        }
    }

    pub fn policy(&self) -> EncoderPolicy {
        self.policy
    }

    /// The highest bitrate the session will target.
    #[cfg(test)]
    pub fn bitrate_kbps(&self) -> u32 {
        self.policy.max_kbps
    }

    /// The bitrate the session starts encoding at. A cable on a short path
    /// starts high. Wi-Fi, and a high-RTT link, start lower so the first
    /// frames don't fill the queue.
    #[cfg(test)]
    pub fn initial_bitrate_kbps(&self) -> u32 {
        self.policy.initial_kbps
    }

    #[cfg(test)]
    pub fn new(profile: Profile, direct_lan: bool) -> Self {
        Self::from_policy(
            profile.encoder_policy(PathHint::new(direct_lan, std::time::Duration::ZERO)),
        )
    }

    /// Tunes the encoder policy for the measured path RTT and route type.
    #[cfg(test)]
    pub fn for_path(self, direct_lan: bool, rtt: std::time::Duration) -> Self {
        Self::from_policy(self.profile.encoder_policy(PathHint::new(direct_lan, rtt)))
    }
}

/// Every encoder `encoder_tuning` knows how to tune.
pub const ENCODERS: &[&str] = &[
    "nvh264enc",
    "nvd3d11h264enc",
    "nvautogpuh264enc",
    "vah264enc",
    "vah264lpenc",
    "vulkanh264enc",
    "qsvh264enc",
    "amfh264enc",
    "mfh264enc",
    "vtenc_h264_hw",
    "vtenc_h264",
    "x264enc",
    "openh264enc",
];

/// The properties that tune one encoder for a session.
pub struct EncoderTuning {
    pub props: Vec<(&'static str, String)>,
}

/// The runtime bitrate property for `kbps`.
///
/// Only `bitrate` is updated while the pipeline is playing: changing VBV/CPB
/// buffer size (`vbv-buffer-size`, `cpb-size`, `vbv-buf-capacity`) at run time
/// forces hardware encoders such as NVENC to tear down and recreate the session
/// (~70 ms stall plus a forced keyframe on every adjustment).
pub fn bitrate_props(factory: &str, kbps: u32) -> Vec<(&'static str, String)> {
    match factory {
        "openh264enc" => vec![("bitrate", (kbps * 1000).to_string())],
        f if ENCODERS.contains(&f) => vec![("bitrate", kbps.to_string())],
        _ => Vec::new(),
    }
}

/// The initial rate-control properties: the starting `initial_kbps` and, where
/// the encoder exposes one, a frame-size limit (VBV / CPB) of `vbv_frames`
/// sized to `vbv_kbps`. `vbv_kbps` is the mode's ceiling so a hardware encoder
/// can climb to it. Wi-Fi and high-RTT `Game` pass fewer `vbv_frames`, so a
/// keyframe still cannot fill the queue.
fn initial_rate_control_props(
    factory: &str,
    initial_kbps: u32,
    vbv_kbps: u32,
    vbv_frames: u32,
    fps: u32,
) -> Vec<(&'static str, String)> {
    let fps = fps.max(1);
    let burst_kbit = (vbv_kbps.saturating_mul(vbv_frames) / fps).to_string();
    let mut props = bitrate_props(factory, initial_kbps);
    match factory {
        "nvh264enc" | "nvd3d11h264enc" | "nvautogpuh264enc" => {
            props.push(("vbv-buffer-size", burst_kbit));
        }
        "vah264enc" | "vah264lpenc" => props.push(("cpb-size", burst_kbit)),
        "x264enc" => props.push(("vbv-buf-capacity", (1000 * vbv_frames / fps).to_string())),
        _ => {}
    }
    props
}

/// How to tune `factory` for the session, using the properties its driver
/// exposes.
pub fn encoder_tuning(factory: &str, settings: EncoderSettings) -> EncoderTuning {
    let policy = settings.policy();
    let tier = policy.tier;
    let p = |pairs: &[(&'static str, &str)]| -> Vec<(&'static str, String)> {
        pairs.iter().map(|(n, v)| (*n, v.to_string())).collect()
    };
    let mut props = match factory {
        "nvh264enc" | "nvd3d11h264enc" | "nvautogpuh264enc" => p(&[
            (
                "preset",
                match tier {
                    EncoderTier::UltraLowLatency => "p3",
                    EncoderTier::SharpText => "p5",
                    EncoderTier::Smooth => "p4",
                },
            ),
            (
                "tune",
                match tier {
                    EncoderTier::UltraLowLatency => "ultra-low-latency",
                    EncoderTier::SharpText | EncoderTier::Smooth => "low-latency",
                },
            ),
            ("rc-mode", "cbr"),
            ("spatial-aq", "true"),
            ("gop-size", "-1"),
            ("bframes", "0"),
            ("rc-lookahead", "0"),
            ("zerolatency", "true"),
            ("aud", "false"),
        ]),
        "vah264enc" | "vah264lpenc" => p(&[
            ("rate-control", "cbr"),
            ("b-frames", "0"),
            ("key-int-max", "0"),
            (
                "target-usage",
                match tier {
                    EncoderTier::UltraLowLatency => "7",
                    EncoderTier::SharpText | EncoderTier::Smooth => "4",
                },
            ),
        ]),
        "vulkanh264enc" => p(&[("rate-control", "cbr"), ("b-frames", "0")]),
        "qsvh264enc" => p(&[
            ("low-latency", "true"),
            ("rate-control", "cbr"),
            ("b-frames", "0"),
            (
                "target-usage",
                match tier {
                    EncoderTier::UltraLowLatency => "7",
                    EncoderTier::SharpText | EncoderTier::Smooth => "4",
                },
            ),
        ]),
        "amfh264enc" => p(&[
            (
                "usage",
                match tier {
                    EncoderTier::UltraLowLatency => "ultra-low-latency",
                    EncoderTier::SharpText | EncoderTier::Smooth => "low-latency",
                },
            ),
            ("rate-control", "cbr"),
            (
                "preset",
                match tier {
                    EncoderTier::UltraLowLatency => "speed",
                    EncoderTier::SharpText | EncoderTier::Smooth => "balanced",
                },
            ),
        ]),
        "mfh264enc" => p(&[
            ("low-latency", "true"),
            ("rc-mode", "cbr"),
            ("bframes", "0"),
        ]),
        "vtenc_h264_hw" | "vtenc_h264" => p(&[
            ("realtime", "true"),
            ("rate-control", "cbr"),
            ("allow-frame-reordering", "false"),
            ("max-keyframe-interval", "0"),
        ]),
        "x264enc" => p(&[
            ("tune", "zerolatency"),
            (
                "speed-preset",
                match tier {
                    EncoderTier::UltraLowLatency => "ultrafast",
                    EncoderTier::SharpText | EncoderTier::Smooth => "veryfast",
                },
            ),
            ("key-int-max", "0"),
            ("bframes", "0"),
            // `zerolatency` already asks for these; set them explicitly so a
            // property default (40-frame rc-lookahead, frame threading) cannot
            // put them back and add delay on a software encoder.
            ("sliced-threads", "true"),
            ("sync-lookahead", "0"),
            ("rc-lookahead", "0"),
        ]),
        "openh264enc" => p(&[
            ("rate-control", "bitrate"),
            (
                "complexity",
                match tier {
                    EncoderTier::SharpText => "medium",
                    EncoderTier::UltraLowLatency | EncoderTier::Smooth => "low",
                },
            ),
            ("gop-size", "0"),
        ]),
        _ => Vec::new(),
    };
    // Four slices let a software decoder use slice threads (which do not hold
    // frames back) on a GPU-encoded stream. OpenH264 and x264 slice counts
    // follow this machine so a 2-core host is not oversubscribed.
    if matches!(factory, "nvh264enc" | "nvd3d11h264enc" | "nvautogpuh264enc") {
        props.push(("num-slices", "4".to_string()));
    }
    if factory == "openh264enc" {
        props.push(("num-slices", software_threads().to_string()));
    }
    if factory == "x264enc" {
        props.push(("threads", software_threads().to_string()));
    }
    // The frame-size limit follows the profile's rate rather than the capture
    // rate, so it holds the same burst window when a viewer asks for fewer frames.
    props.extend(initial_rate_control_props(
        factory,
        policy.initial_kbps,
        policy.max_kbps,
        policy.vbv_frames,
        policy.profile.fps(),
    ));
    EncoderTuning { props }
}

/// Tunes an encoder for the session. Returns the properties this build of the
/// encoder doesn't have or rejected, so the caller can report them.
pub fn configure_encoder(
    enc: &gst::Element,
    factory: &str,
    settings: EncoderSettings,
) -> Vec<&'static str> {
    let mut ignored = apply(enc, &encoder_tuning(factory, settings).props);
    // GStreamer builds before 1.26 expose `constant-bit-rate` on VideoToolbox
    // instead of `rate-control`.
    if matches!(factory, "vtenc_h264_hw" | "vtenc_h264")
        && ignored.contains(&"rate-control")
        && set(enc, "constant-bit-rate", "true")
    {
        ignored.retain(|&p| p != "rate-control");
    }
    ignored
}

/// Sets each property, returning the ones the element ignored.
pub fn apply(el: &gst::Element, props: &[(&'static str, String)]) -> Vec<&'static str> {
    props
        .iter()
        .filter(|(name, value)| !set(el, name, value))
        .map(|(name, _)| *name)
        .collect()
}

/// Captures what the computer is playing (not the microphone) as Opus.
/// Returns `None` where this isn't implemented yet.
pub fn host_audio(profile: Profile) -> Option<String> {
    let src = if cfg!(target_os = "windows") {
        "wasapi2src loopback=true low-latency=true buffer-time=20000 latency-time=5000"
    } else if cfg!(target_os = "macos") {
        // System audio capture on macOS needs ScreenCaptureKit; not done yet.
        return None;
    } else {
        "pulsesrc device=@DEFAULT_MONITOR@ buffer-time=20000 latency-time=5000"
    };
    Some(format!(
        "{src} ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 \
         ! opusenc bitrate={} frame-size=10 audio-type=restricted-lowdelay \
         ! appsink name=sink sync=false max-buffers=4 drop=true",
        profile.audio_bitrate()
    ))
}

/// H.264 from an appsrc named `src` to a video sink named `sink`.
pub fn client_video(decoder: &str, profile: Profile) -> String {
    let download = if decoder == "vulkanh264dec" {
        " ! vulkandownload"
    } else {
        ""
    };
    // A sink that waits for the display (vsync) would otherwise hold up the
    // decoder, and frames that arrive bunched together would stay queued in
    // front of it for the rest of the session. Every frame is still decoded,
    // since later ones depend on it, but only the newest picture is kept. A
    // profile with playout delay shows every frame on time instead.
    let newest = if profile.viewer_playback().leaky_queue {
        " ! queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream"
    } else {
        ""
    };
    format!(
        "appsrc name=src is-live=true format=time max-bytes=0 \
         caps=video/x-h264,stream-format=byte-stream,alignment=au \
         ! h264parse ! {decoder} name=dec{download}{newest} ! {} name=sink",
        video_sink()
    )
}

pub fn configure_client_video(pipe: &Pipe, profile: Profile) -> Result<()> {
    let sink = pipe.get("sink")?;
    let policy = profile.viewer_playback();
    let sync = policy.sync_to_clock.to_string();
    set(&sink, "sync", &sync);
    // One frame late is still shown. Later than that is dropped, so a late
    // clump cannot push every following picture back.
    if policy.sync_to_clock && policy.leaky_queue && policy.playout_delay_ms > 0 {
        let late_ns = policy.playout_delay_ms.saturating_mul(1_000_000);
        set(&sink, "max-lateness", &late_ns.to_string());
    }
    set(&sink, "force-aspect-ratio", "true");
    // Keyboard and mouse belong to our window, not the video sink.
    set(&sink, "handle-events", "false");
    set(&sink, "qos", "false");
    set(&sink, "enable-last-sample", "false");
    if sink.factory().is_some_and(|f| f.name() == "glimagesink") {
        // Use the sink's GPU color balance without adding a pipeline stage.
        set(&sink, "contrast", "1.025");
        set(&sink, "saturation", "1.04");
    }
    let dec = pipe.get("dec")?;
    // A live picture that arrives late is not a reason to drop a reference
    // frame. QoS does that, and on a slow decoder the next frames then stay
    // corrupt until a keyframe.
    set(&dec, "qos", "false");
    // Frame threading holds frames back; slice threading doesn't.
    set(&dec, "thread-type", "slice");
    set(&dec, "max-display-delay", "0");
    if dec
        .factory()
        .is_some_and(|f| matches!(f.name().as_str(), "avdec_h264" | "openh264dec"))
    {
        set(&dec, "max-threads", &software_threads().to_string());
    }
    Ok(())
}

pub fn client_audio() -> String {
    // Sound that can't be played yet waits here. The pipeline starts at 20 ms;
    // `configure_client_audio` raises it to the profile's queue (80 ms in Work,
    // so a hotel-Wi-Fi jitter spike is not thrown away, and longer when the
    // profile adds playout delay). Without a cap, any burst or stall leaves a
    // backlog that plays late for the rest of the session.
    format!(
        "appsrc name=src is-live=true format=time max-time=20000000 max-bytes=0 leaky-type=downstream \
         caps=audio/x-opus,channel-mapping-family=0,channels=2,rate=48000 \
         ! opusdec plc=true ! audioconvert ! audioresample ! volume name=vol ! {} name=sink",
        audio_sink()
    )
}

fn configure_audio_sink(el: &gst::Element, sync: bool) {
    set(el, "sync", &sync.to_string());
    set(el, "buffer-time", "20000");
    set(el, "latency-time", "5000");
    set(el, "low-latency", "true");
}

pub fn configure_client_audio(pipe: &Pipe, profile: Profile) -> Result<()> {
    let policy = profile.playback_policy();
    let max_time_ms = policy.audio_queue_ms;
    if let Ok(src) = pipe.get("src") {
        set(&src, "max-time", &(max_time_ms * 1_000_000).to_string());
    }
    let sink = pipe.get("sink")?;
    let sync = policy.sync_to_clock;
    configure_audio_sink(&sink, sync);
    // Wrapper sinks like autoaudiosink don't expose buffer/latency properties
    // themselves; apply them to the real audio sink when it is added.
    if let Some(bin) = sink.downcast_ref::<gst::Bin>() {
        for child in bin.iterate_elements().into_iter().flatten() {
            configure_audio_sink(&child, sync);
        }
        bin.connect_child_added(move |_, obj, _| {
            if let Some(child) = obj.downcast_ref::<gst::Element>() {
                configure_audio_sink(child, sync);
            }
        });
    }
    Ok(())
}

/// Sets a property from its text form. Returns false, and logs why, when the
/// element has no such property or rejects the value.
pub fn set(el: &gst::Element, prop: &str, value: &str) -> bool {
    let Some(spec) = el.find_property(prop) else {
        log::debug!("{} has no property {prop}", el.name());
        return false;
    };
    // Drivers can expose different enum values for the same property.
    match gst::glib::Value::deserialize(value, spec.value_type()) {
        Ok(value) => {
            el.set_property(prop, value);
            true
        }
        Err(_) => {
            log::debug!("{} does not support {prop}={value}", el.name());
            false
        }
    }
}

/// A running pipeline. Dropping it stops the pipeline.
pub struct Pipe {
    pub pipeline: gst::Pipeline,
    stop: Arc<AtomicBool>,
    watcher: Option<JoinHandle<()>>,
}

impl Pipe {
    pub fn parse(desc: &str) -> Result<Self> {
        log::debug!("pipeline: {desc}");
        let pipeline = gst::parse::launch(desc)
            .with_context(|| format!("could not build pipeline `{desc}`"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        Ok(Self {
            pipeline,
            stop: Arc::new(AtomicBool::new(false)),
            watcher: None,
        })
    }

    pub fn get(&self, name: &str) -> Result<gst::Element> {
        self.pipeline
            .by_name(name)
            .ok_or_else(|| anyhow!("pipeline has no element `{name}`"))
    }

    /// Starts playing and reports errors from GStreamer's bus to `on_error`.
    pub fn start(
        &mut self,
        label: &'static str,
        on_error: impl Fn(String) + Send + 'static,
    ) -> Result<()> {
        let bus = self.pipeline.bus().context("pipeline has no bus")?;
        let stop = self.stop.clone();
        self.watcher = Some(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(200)) else {
                    continue;
                };
                match msg.view() {
                    gst::MessageView::Error(e) => {
                        let text = format!("{}: {}", e.error(), e.debug().unwrap_or_default());
                        log::debug!("{label} pipeline error: {text}");
                        on_error(e.error().to_string());
                        break;
                    }
                    gst::MessageView::Warning(w) => {
                        log::debug!("{label} pipeline warning: {}", w.error())
                    }
                    gst::MessageView::Eos(_) => {
                        on_error("pipeline ended".into());
                        break;
                    }
                    _ => {}
                }
            }
        }));
        self.pipeline
            .set_state(gst::State::Playing)
            .with_context(|| format!("{label} pipeline would not start"))?;
        Ok(())
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
        if let Some(bus) = self.pipeline.bus() {
            // Wake `bus.timed_pop` immediately instead of waiting out its poll timeout.
            bus.set_flushing(true);
        }
        if let Some(w) = self.watcher.take() {
            let _ = w.join();
        }
    }
}

#[cfg(test)]
mod element_tests {
    use crate::profile::Profile;

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_capture_asks_for_nv12_and_square_pixels() {
        let host = super::host_video("vtenc_h264_hw", 60);
        assert!(host.contains("format=NV12,framerate=60/1,pixel-aspect-ratio=1/1"));
        assert!(host.contains(&format!(
            "videoconvert n-threads={}",
            super::software_threads()
        )));
        let preview = super::host_preview(1280);
        assert!(preview.contains("framerate=1/1,pixel-aspect-ratio=1/1"));
        assert!(!preview.contains("videorate"));
    }

    #[test]
    fn host_converts_to_i420_for_openh264() {
        let host = super::host_video("openh264enc", 60);
        assert!(host.contains("! video/x-raw,format=I420 ! openh264enc name=enc !"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vulkan_video_pipelines_bridge_vulkan_images() {
        let host = super::host_video("vulkanh264enc", 60);
        assert!(host.contains("! vulkanupload ! vulkanh264enc name=enc !"));
        let viewer = super::client_video("vulkanh264dec", Profile::Game);
        assert!(viewer.contains("! vulkanh264dec name=dec ! vulkandownload !"));
    }

    #[test]
    fn work_and_game_encoder_settings_reflect_mode_and_path_headroom() {
        let game_lan = super::EncoderSettings::new(Profile::Game, true);
        let game_wan = super::EncoderSettings::new(Profile::Game, false);
        let work_lan = super::EncoderSettings::new(Profile::Work, true);
        let work_wan = super::EncoderSettings::new(Profile::Work, false);

        assert_eq!(game_lan.initial_bitrate_kbps(), 45_000);
        assert_eq!(game_lan.bitrate_kbps(), 80_000);
        assert_eq!(game_wan.initial_bitrate_kbps(), 30_000);
        assert_eq!(game_wan.bitrate_kbps(), 60_000);

        assert_eq!(work_lan.initial_bitrate_kbps(), 50_000);
        assert_eq!(work_lan.bitrate_kbps(), 100_000);
        assert_eq!(work_wan.initial_bitrate_kbps(), 35_000);
        assert_eq!(work_wan.bitrate_kbps(), 80_000);
    }

    fn prop<'a>(tuning: &'a super::EncoderTuning, name: &str) -> Option<&'a str> {
        tuning
            .props
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn game_holds_tight_two_frame_vbv_while_work_allows_four_frame_bursts() {
        // Game WAN: 60 Mbit/s ceiling at 60 fps -> 2 frames = 2000 kbit, or 33 ms.
        let game = super::EncoderSettings::new(Profile::Game, false);
        for (encoder, name, value) in [
            ("nvh264enc", "vbv-buffer-size", "2000"),
            ("nvd3d11h264enc", "vbv-buffer-size", "2000"),
            ("vah264enc", "cpb-size", "2000"),
            ("vah264lpenc", "cpb-size", "2000"),
            ("x264enc", "vbv-buf-capacity", "33"),
        ] {
            let tuning = super::encoder_tuning(encoder, game);
            assert_eq!(prop(&tuning, name), Some(value), "{encoder}");
        }

        // Work WAN: 80 Mbit/s ceiling at 60 fps -> 4 frames = 5333 kbit, or 66 ms.
        let work = super::EncoderSettings::new(Profile::Work, false);
        let nvenc = super::encoder_tuning("nvh264enc", work);
        assert_eq!(prop(&nvenc, "preset"), Some("p5"));
        assert_eq!(prop(&nvenc, "tune"), Some("low-latency"));
        assert_eq!(prop(&nvenc, "vbv-buffer-size"), Some("5333"));
        let x264 = super::encoder_tuning("x264enc", work);
        assert_eq!(prop(&x264, "speed-preset"), Some("veryfast"));
        assert_eq!(prop(&x264, "vbv-buf-capacity"), Some("66"));
    }

    #[test]
    fn every_known_encoder_gets_a_bitrate_and_unknown_ones_nothing() {
        let settings = super::EncoderSettings::new(Profile::Game, false);
        for encoder in super::ENCODERS {
            let tuning = super::encoder_tuning(encoder, settings);
            assert!(
                tuning.props.iter().any(|(n, _)| n.contains("bitrate")),
                "{encoder} has no bitrate"
            );
        }
        assert!(super::encoder_tuning("unknown", settings).props.is_empty());
    }

    #[test]
    fn runtime_bitrate_updates_leave_vbv_alone() {
        for encoder in ["nvh264enc", "nvd3d11h264enc", "vah264enc", "x264enc"] {
            let props = super::bitrate_props(encoder, 15_000);
            assert_eq!(props, vec![("bitrate", "15000".to_string())], "{encoder}");
        }
        let props = super::bitrate_props("openh264enc", 15_000);
        assert_eq!(props, vec![("bitrate", "15000000".to_string())]);
    }

    #[test]
    fn configuring_reports_properties_the_encoder_lacks() -> anyhow::Result<()> {
        super::init()?;
        // identity has none of x264enc's properties.
        let pipe = super::Pipe::parse("fakesrc ! identity name=enc ! fakesink")?;
        let settings = super::EncoderSettings::new(Profile::Game, false);
        let ignored = super::configure_encoder(&pipe.get("enc")?, "x264enc", settings);
        assert!(ignored.contains(&"vbv-buf-capacity"));
        assert!(ignored.contains(&"bitrate"));
        Ok(())
    }

    #[test]
    fn viewer_audio_keeps_at_most_20_ms_waiting_and_drops_the_oldest() {
        super::init().unwrap();
        let audio = super::client_audio();
        assert!(audio.starts_with("appsrc "));
        assert!(audio.contains(" max-time=20000000 "), "{audio}");
        assert!(audio.contains(" leaky-type=downstream "), "{audio}");
    }

    #[test]
    fn host_audio_uses_low_delay_opus_and_bounded_appsink() {
        super::init().unwrap();
        if let Some(audio) = super::host_audio(Profile::Game) {
            assert!(audio.contains("buffer-time=20000"), "{audio}");
            assert!(audio.contains("latency-time=5000"), "{audio}");
            assert!(audio.contains("audio-type=restricted-lowdelay"), "{audio}");
            assert!(audio.contains("max-buffers=4 drop=true"), "{audio}");
        }
    }

    #[test]
    fn configure_client_audio_adapts_queue_and_configures_wrapped_sink() -> anyhow::Result<()> {
        use super::gst::prelude::*;

        super::init()?;
        let pipe = super::Pipe::parse("appsrc name=src ! fakesink name=sink")?;
        super::configure_client_audio(&pipe, Profile::Game)?;
        assert_eq!(pipe.get("src")?.property::<u64>("max-time"), 20_000_000);
        assert!(!pipe.get("sink")?.property::<bool>("sync"));
        super::configure_client_audio(&pipe, Profile::Work)?;
        assert_eq!(pipe.get("src")?.property::<u64>("max-time"), 80_000_000);

        super::configure_client_audio(&pipe, Profile::Video)?;
        assert_eq!(pipe.get("src")?.property::<u64>("max-time"), 200_000_000);
        assert!(pipe.get("sink")?.property::<bool>("sync"));

        // Wrapper bins like autoaudiosink should forward settings to children added later.
        let bin_pipe = super::Pipe::parse("appsrc name=src ! bin.( name=sink identity )")?;
        super::configure_client_audio(&bin_pipe, Profile::Game)?;
        let bin: super::gst::Bin = bin_pipe.get("sink")?.downcast().unwrap();
        let child = super::gst::ElementFactory::make("fakesink").build()?;
        child.set_property("sync", true);
        bin.add(&child)?;
        assert!(!child.property::<bool>("sync"));
        Ok(())
    }

    #[test]
    fn lists_elements_and_skips_caps() {
        let desc = super::client_video("avdec_h264", Profile::Game);
        let elements = super::elements(&desc);
        assert_eq!(elements[0], "appsrc");
        assert!(elements.contains(&"h264parse".to_string()));
        assert!(elements.contains(&"avdec_h264".to_string()));
        assert!(!elements.iter().any(|e| e.contains('/')));
    }

    #[test]
    fn game_on_this_computer_follows_viewer_playback() -> anyhow::Result<()> {
        use gstreamer::prelude::*;

        super::init()?;
        let pipe = super::Pipe::parse("identity name=dec ! fakesink name=sink")?;
        super::configure_client_video(&pipe, Profile::Game)?;
        let policy = Profile::Game.viewer_playback();
        let sink = pipe.get("sink")?;
        assert_eq!(sink.property::<bool>("sync"), policy.sync_to_clock);
        if policy.sync_to_clock {
            assert_eq!(
                sink.property::<i64>("max-lateness"),
                policy.playout_delay_ms as i64 * 1_000_000
            );
        }
        Ok(())
    }

    #[test]
    fn keeps_only_the_newest_picture_without_playout_delay() {
        let game = super::client_video("avdec_h264", Profile::Game);
        assert!(game.contains("name=dec ! queue max-size-buffers=1"));
        assert!(game.contains("leaky=downstream"));
        let video = super::client_video("avdec_h264", Profile::Video);
        assert!(!video.contains("leaky"));
    }

    #[test]
    fn open_gl_viewer_applies_a_subtle_color_adjustment() -> anyhow::Result<()> {
        super::init()?;
        if !super::available("glimagesink") {
            return Ok(());
        }
        use gstreamer::prelude::*;

        let pipe = super::Pipe::parse("identity name=dec ! glimagesink name=sink")?;
        super::configure_client_video(&pipe, Profile::Game)?;
        let sink = pipe.get("sink")?;
        assert_eq!(sink.property::<f64>("contrast"), 1.025);
        assert_eq!(sink.property::<f64>("saturation"), 1.04);
        Ok(())
    }

    #[test]
    fn software_decoder_ignores_qos_and_caps_threads() -> anyhow::Result<()> {
        use gstreamer::prelude::*;

        super::init()?;
        if !super::available("avdec_h264") {
            return Ok(());
        }
        let pipe = super::Pipe::parse("avdec_h264 name=dec ! fakesink name=sink")?;
        super::configure_client_video(&pipe, Profile::Work)?;
        let dec = pipe.get("dec")?;
        assert!(!dec.property::<bool>("qos"));
        assert_eq!(
            dec.property::<i32>("max-threads"),
            super::software_threads() as i32
        );
        Ok(())
    }

    #[test]
    fn frame_rate_is_capped_at_60() {
        assert_eq!(super::viewer_fps("avdec_h264", Profile::Game), 60);
        assert_eq!(super::viewer_fps("nvh264dec", Profile::Video), 60);
        assert_eq!(super::viewer_fps("d3d11h264dec", Profile::Game), 60);
        // Viewers that don't say get the profile's rate.
        assert_eq!(super::session_fps("nvh264enc", Profile::Game, 0), 60);
        assert_eq!(super::session_fps("x264enc", Profile::Game, 120), 60);
        // Higher requests are clamped.
        assert_eq!(super::session_fps("nvh264enc", Profile::Game, 120), 60);
        assert_eq!(super::session_fps("vah264enc", Profile::Game, 1000), 60);
    }

    #[test]
    fn videotoolbox_enables_constant_bitrate() {
        let settings = super::EncoderSettings::new(Profile::Game, false);
        for encoder in ["vtenc_h264_hw", "vtenc_h264"] {
            let tuning = super::encoder_tuning(encoder, settings);
            assert_eq!(prop(&tuning, "rate-control"), Some("cbr"), "{encoder}");
            assert_eq!(prop(&tuning, "constant-bit-rate"), None, "{encoder}");
        }
    }

    #[test]
    fn nvenc_uses_spatial_aq_and_high_rtt_game_caps_vbv_bursts() {
        use std::time::Duration;

        let wan = super::EncoderSettings::new(Profile::Game, false)
            .for_path(false, Duration::from_millis(60));
        assert_eq!(wan.initial_bitrate_kbps(), 12_000);
        assert_eq!(wan.bitrate_kbps(), 60_000);
        let tuning = super::encoder_tuning("nvh264enc", wan);
        assert_eq!(prop(&tuning, "preset"), Some("p3"));
        assert_eq!(prop(&tuning, "tune"), Some("ultra-low-latency"));
        assert_eq!(prop(&tuning, "spatial-aq"), Some("true"));
        assert_eq!(prop(&tuning, "bitrate"), Some("12000"));
        // High-RTT WAN Game uses a 1-frame VBV (1000 kbit = 125 KB) to cut
        // keyframe/scene-cut serialization spikes in half while still allowing
        // clean fiber WAN paths to climb to the full 60 Mbit/s ceiling.
        assert_eq!(prop(&tuning, "vbv-buffer-size"), Some("1000"));
        assert_eq!(prop(&tuning, "num-slices"), Some("4"));

        let x264 = super::encoder_tuning("x264enc", wan);
        assert_eq!(prop(&x264, "sliced-threads"), Some("true"));
        assert_eq!(prop(&x264, "sync-lookahead"), Some("0"));
        assert_eq!(prop(&x264, "rc-lookahead"), Some("0"));
        let threads: u32 = prop(&x264, "threads").unwrap().parse().unwrap();
        assert!((1..=4).contains(&threads), "x264 threads {threads}");
        let openh = super::encoder_tuning("openh264enc", wan);
        let slices: u32 = prop(&openh, "num-slices").unwrap().parse().unwrap();
        assert!((1..=4).contains(&slices), "openh264 slices {slices}");

        // Work mode on high-RTT WAN keeps full 4-frame VBV headroom for crisp text.
        let work_wan = super::EncoderSettings::new(Profile::Work, false)
            .for_path(false, Duration::from_millis(60));
        let work_tuning = super::encoder_tuning("nvh264enc", work_wan);
        assert_eq!(prop(&work_tuning, "vbv-buffer-size"), Some("5333"));

        // Direct LAN and low-RTT Tailscale keep their fast starting bitrates.
        let lan = super::EncoderSettings::new(Profile::Game, true)
            .for_path(true, Duration::from_millis(60));
        assert_eq!(lan.initial_bitrate_kbps(), 45_000);
        let fast = super::EncoderSettings::new(Profile::Game, false)
            .for_path(false, Duration::from_millis(10));
        assert_eq!(fast.initial_bitrate_kbps(), 30_000);
    }

    #[test]
    fn wifi_uses_the_gentle_start_and_a_shorter_keyframe_budget() {
        use std::time::Duration;

        use crate::profile::PathHint;

        let wifi = PathHint::new(true, Duration::from_millis(4)).with_wireless(true);
        let work = super::EncoderSettings::from_policy(Profile::Work.encoder_policy(wifi));
        let work_tuning = super::encoder_tuning("nvh264enc", work);
        assert_eq!(prop(&work_tuning, "bitrate"), Some("12000"));
        // 100 Mbit/s ceiling, 2 frames, 60 fps.
        assert_eq!(prop(&work_tuning, "vbv-buffer-size"), Some("3333"));
        let x264 = super::encoder_tuning("x264enc", work);
        assert_eq!(prop(&x264, "vbv-buf-capacity"), Some("33"));

        let game = super::EncoderSettings::from_policy(Profile::Game.encoder_policy(wifi));
        let game_tuning = super::encoder_tuning("nvh264enc", game);
        assert_eq!(prop(&game_tuning, "bitrate"), Some("12000"));
        // 80 Mbit/s ceiling, 1 frame, 60 fps.
        assert_eq!(prop(&game_tuning, "vbv-buffer-size"), Some("1333"));
        assert_eq!(game.bitrate_kbps(), 80_000);
    }
}

#[cfg(test)]
mod latency; // [DEBUG-g4me]

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_candidates_merges_parentheses() {
        assert_eq!(
            format_candidates(&["nvh264enc", "x264enc", "customenc"]),
            "NVIDIA NVENC (nvh264enc), x264 (software, x264enc), customenc"
        );
        assert_eq!(format_candidates(&[]), "none found");
    }
}
