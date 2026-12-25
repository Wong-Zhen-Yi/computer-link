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

pub mod bundle;
#[cfg(target_os = "macos")]
mod desktop_audio;

pub fn init() -> Result<()> {
    gst::init().context("could not start GStreamer; is it installed?")?;
    #[cfg(target_os = "linux")]
    crate::screen::register().context("could not register the screen capture element")?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Capabilities {
    pub encoders: Vec<String>,
    pub decoders: Vec<String>,
    pub desktop_audio: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedCapabilities {
    stamp: String,
    capabilities: Capabilities,
}

const CAPABILITIES_CACHE_FILE: &str = "codec-capabilities.json";

fn capabilities_stamp() -> String {
    if let Some(commit) = crate::update::commit() {
        return format!(
            "commit:{commit}:{}:{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
    }
    let exe_meta = std::env::current_exe().ok().and_then(|p| {
        let meta = std::fs::metadata(&p).ok()?;
        let modified = meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        Some(format!("{}:{}:{}", p.display(), meta.len(), modified))
    });
    format!(
        "exe:{}:{}:{}",
        exe_meta.unwrap_or_default(),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

fn capabilities_cache_path() -> Option<std::path::PathBuf> {
    crate::settings::data_dir()
        .ok()
        .map(|dir| dir.join(CAPABILITIES_CACHE_FILE))
}

impl Capabilities {
    pub fn detect() -> Result<Self> {
        init()?;
        Ok(Self {
            encoders: encoder_candidates()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            decoders: decoder_candidates()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            desktop_audio: host_audio(Profile::Work).is_some(),
        })
    }

    /// Reads previously probed codec capabilities if they were recorded by the
    /// same build on this OS/architecture, without loading GStreamer.
    pub fn read_cached() -> Option<Self> {
        let path = capabilities_cache_path()?;
        let raw = std::fs::read(path).ok()?;
        let cached: CachedCapabilities = serde_json::from_slice(&raw).ok()?;
        (cached.stamp == capabilities_stamp()).then_some(cached.capabilities)
    }

    fn write_cache(&self) {
        let Some(path) = capabilities_cache_path() else {
            return;
        };
        let payload = CachedCapabilities {
            stamp: capabilities_stamp(),
            capabilities: self.clone(),
        };
        let _ = crate::settings::atomic_write(&path, |file| {
            serde_json::to_writer(file, &payload)?;
            Ok(())
        });
    }

    /// Detects local GStreamer codecs in a short-lived `probe-codecs` child
    /// process so the long-lived launcher never loads GStreamer plugins, GPU
    /// driver probes, or GLib registries into its own address space.
    pub fn detect_isolated() -> Result<Self> {
        let exe = match std::env::current_exe() {
            Ok(exe) if exe.is_file() => exe,
            _ => {
                let caps = Self::detect()?;
                caps.write_cache();
                return Ok(caps);
            }
        };
        let mut command = std::process::Command::new(exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(crate::CREATE_NO_WINDOW);
        }
        let output = match command
            .arg("probe-codecs")
            .stdin(std::process::Stdio::null())
            .output()
        {
            Ok(output) => output,
            Err(_) => {
                let caps = Self::detect()?;
                caps.write_cache();
                return Ok(caps);
            }
        };
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            if detail.is_empty() {
                return Err(anyhow!("could not detect local GStreamer codecs"));
            }
            return Err(anyhow!("{detail}"));
        }
        let caps: Self =
            serde_json::from_slice(&output.stdout).context("unexpected `probe-codecs` output")?;
        caps.write_cache();
        Ok(caps)
    }
}

pub fn format_candidates<S: AsRef<str>>(candidates: &[S]) -> String {
    if candidates.is_empty() {
        "none found".to_string()
    } else {
        candidates
            .iter()
            .map(|c| {
                let c = c.as_ref();
                match codec_name(c) {
                    // "x264 (software)" becomes "x264 (software, x264enc)", not "(software) (x264enc)".
                    Some(name) => match name.strip_suffix(')') {
                        Some(open) => format!("{open}, {c})"),
                        None => format!("{name} ({c})"),
                    },
                    None => c.to_string(),
                }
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

/// Speed and trade-off notes for a known encoder or decoder. The launcher
/// shows these on the Advanced / Host codec menus.
pub fn codec_description(factory: &str) -> Option<&'static str> {
    Some(match factory {
        "nvh264enc" | "nvautogpuh264enc" | "nvd3d11h264enc" => {
            "Hardware encode on an NVIDIA GPU. Fast and low CPU; needs NVIDIA drivers."
        }
        "amfh264enc" => "Hardware encode on an AMD GPU. Fast and low CPU; needs AMD drivers.",
        "qsvh264enc" => {
            "Hardware encode on Intel Quick Sync. Fast and low CPU on supported Intel GPUs."
        }
        "mfh264enc" => {
            "Windows Media Foundation encode. Usually hardware; treated like software for frame-rate limits."
        }
        "vah264enc" => {
            "Hardware encode through VA-API (Intel/AMD on Linux). Fast when the driver works."
        }
        "vah264lpenc" => {
            "VA-API low-power encode. Often preferred over full VA-API; still needs a working driver."
        }
        "vulkanh264enc" => {
            "Vulkan Video encode. Newer stack; needs Vulkan upload support, less proven than NVENC or VA-API."
        }
        "vtenc_h264_hw" => {
            "Apple VideoToolbox, hardware only. Fast on Mac; fails instead of falling back to software."
        }
        "vtenc_h264" => {
            "Apple VideoToolbox encode. Usually hardware; may use software if hardware is unavailable."
        }
        "x264enc" => {
            "Software encode on the CPU. Works everywhere; slower and hotter, and stays at the profile frame rate."
        }
        "openh264enc" => {
            "Software encode (Cisco OpenH264). Last-resort fallback; slower than x264 on most machines."
        }
        "nvh264dec" => {
            "Hardware decode on an NVIDIA GPU. Fast and low CPU; preferred when NVIDIA drivers are present. Game can ask for 120 fps on a wired LAN."
        }
        "d3d11h264dec" => {
            "Windows Direct3D 11 hardware decode. Fast and low CPU; preferred on Windows. Game can ask for 120 fps on a wired LAN."
        }
        "vah264dec" => {
            "Hardware decode through VA-API (Intel/AMD on Linux). Fast when the driver works; Game can ask for 120 fps on a wired LAN."
        }
        "qsvh264dec" => {
            "Hardware decode on Intel Quick Sync. Fast and low CPU on supported Intel GPUs; Game can ask for 120 fps on a wired LAN."
        }
        "v4l2slh264dec" | "v4l2h264dec" => {
            "Video4Linux2 hardware decode, often on SoCs. Fast when the driver supports it; support varies by device."
        }
        "vulkanh264dec" => {
            "Vulkan Video decode. Newer stack that needs a Vulkan download path; less proven than NVDEC or VA-API."
        }
        "vtdec_hw" => {
            "Apple VideoToolbox, hardware only. Fast on Mac; fails instead of falling back to software. Game can ask for 120 fps on a wired LAN."
        }
        "vtdec" => {
            "Apple VideoToolbox decode. Usually hardware; may use software if hardware is unavailable."
        }
        "avdec_h264" => {
            "FFmpeg software decode on the CPU. Works everywhere; uses more CPU and heat, and Game stays at 60 fps. Good forced fallback when hardware misbehaves."
        }
        "openh264dec" => {
            "OpenH264 software decode on the CPU. Last-resort fallback; usually slower than FFmpeg, and Game stays at 60 fps."
        }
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

/// Capture rate for Game on a wired LAN when both sides have a hardware
/// codec. The handshake field can carry it; the host clamps every other
/// session back to [`Profile::fps`].
pub const LAN_GAME_FPS: u32 = 120;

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

/// The frame rate a viewer decoding with `decoder` asks for under `preference`.
/// [`FpsPreference::Auto`] matches the old rule: Game with a hardware decoder
/// asks for [`LAN_GAME_FPS`]; software decoders and Work stay at the profile
/// rate. [`FpsPreference::Fps60`] always asks for 60. [`FpsPreference::Fps120`]
/// asks for 120 when the decoder is hardware (the host still clamps by path
/// and mode via [`session_fps`]).
pub fn is_software_decoder(decoder: &str) -> bool {
    matches!(decoder, "avdec_h264" | "openh264dec")
}

pub fn is_software_sink(sink: &str) -> bool {
    matches!(sink, "ximagesink")
}

/// A `(decoder, sink)` pair tried in order by the desktop viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackRoute {
    pub decoder: String,
    pub sink: String,
}

pub fn viewer_fps(
    decoder: &str,
    profile: Profile,
    preference: crate::profile::FpsPreference,
) -> u32 {
    use crate::profile::FpsPreference;

    let software = is_software_decoder(decoder);
    let auto = if profile == Profile::Game && !software {
        LAN_GAME_FPS
    } else {
        profile.fps()
    };
    match preference {
        FpsPreference::Auto => auto,
        FpsPreference::Fps60 => profile.fps(),
        FpsPreference::Fps120 if software => profile.fps(),
        FpsPreference::Fps120 => LAN_GAME_FPS,
    }
}

/// The frame rate to capture at with `encoder` for a viewer that asked for
/// `requested` (0 from viewers that don't say). Software encoders stay at the
/// profile rate. Hardware encoders follow `policy.max_fps`, which is 120 only
/// for Game on a wired LAN.
pub fn session_fps(encoder: &str, policy: EncoderPolicy, requested: u32) -> u32 {
    let base = policy.profile.fps();
    let software = matches!(encoder, "x264enc" | "openh264enc" | "mfh264enc");
    if software || requested == 0 {
        return base;
    }
    requested.clamp(base, policy.max_fps.max(base))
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

/// Video sinks ordered from GPU-accelerated to GPU-independent / fallback
/// display paths so a viewer can stay alive when the local GPU is saturated.
pub fn video_sink_candidates() -> Vec<&'static str> {
    let list: &[&str] = if cfg!(target_os = "windows") {
        &["d3d11videosink", "d3dvideosink", "glimagesink"]
    } else if cfg!(target_os = "macos") {
        &["glimagesink", "osxvideosink"]
    } else {
        &["glimagesink", "ximagesink"]
    };
    list.iter()
        .copied()
        .filter(|&sink| {
            available(sink)
                && match sink {
                    "ximagesink" => available("videoconvert") && available("videoscale"),
                    "d3dvideosink" | "osxvideosink" => available("videoconvert"),
                    _ => true,
                }
        })
        .collect()
}

/// Orders `(decoder, sink)` playback routes from fastest hardware decode + GPU
/// display down to software decode + fallback display sink.
pub fn build_playback_routes(
    decoders: &[&str],
    sinks: &[&str],
    explicit_decoder: Option<&str>,
) -> Vec<PlaybackRoute> {
    let Some(&primary_sink) = sinks.first() else {
        return Vec::new();
    };
    let fallback_sinks = &sinks[1..];
    if let Some(decoder) = explicit_decoder {
        return sinks
            .iter()
            .map(|&sink| PlaybackRoute {
                decoder: decoder.to_owned(),
                sink: sink.to_owned(),
            })
            .collect();
    }
    let mut routes = Vec::new();
    let hw: Vec<&str> = decoders
        .iter()
        .copied()
        .filter(|d| !is_software_decoder(d))
        .collect();
    let sw: Vec<&str> = decoders
        .iter()
        .copied()
        .filter(|d| is_software_decoder(d))
        .collect();

    for decoder in hw {
        routes.push(PlaybackRoute {
            decoder: decoder.to_owned(),
            sink: primary_sink.to_owned(),
        });
    }
    if let Some(&first_sw) = sw.first() {
        routes.push(PlaybackRoute {
            decoder: first_sw.to_owned(),
            sink: primary_sink.to_owned(),
        });
    }
    for &sink in fallback_sinks {
        for &decoder in &sw {
            routes.push(PlaybackRoute {
                decoder: decoder.to_owned(),
                sink: sink.to_owned(),
            });
        }
    }
    for &decoder in sw.iter().skip(1) {
        routes.push(PlaybackRoute {
            decoder: decoder.to_owned(),
            sink: primary_sink.to_owned(),
        });
    }
    routes
}

pub fn playback_routes(explicit_decoder: Option<&str>) -> Result<Vec<PlaybackRoute>> {
    if let Some(d) = explicit_decoder
        && !available(d)
    {
        anyhow::bail!("GStreamer element `{d}` is not installed");
    }
    let decoders = decoder_candidates();
    if explicit_decoder.is_none() && decoders.is_empty() {
        anyhow::bail!("no H.264 decoder found; install GStreamer's plugins (see README)");
    }
    let sinks = video_sink_candidates();
    if sinks.is_empty() {
        anyhow::bail!(
            "no GStreamer video sink found (expected {}); install GStreamer's plugins (see README)",
            video_sink()
        );
    }
    Ok(build_playback_routes(&decoders, &sinks, explicit_decoder))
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
        } else if raw_format == "NV12" {
            // Convert BGRA to NV12 on the GPU before downloading so readback
            // transfers 1.5 Bpp instead of 4 Bpp and skips CPU videoconvert.
            "d3d11convert ! video/x-raw(memory:D3D11Memory),format=NV12 ! d3d11download \
             ! video/x-raw,format=NV12"
                .to_string()
        } else {
            // Convert to NV12 on the GPU first so the CPU only deinterleaves
            // chroma planes to I420 instead of color-converting full BGRA.
            format!(
                "d3d11convert ! video/x-raw(memory:D3D11Memory),format=NV12 ! d3d11download ! {}",
                threaded_convert(&format!("video/x-raw,format={raw_format}"))
            )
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
        // VA-API encoders offload BGRx -> NV12 to `vapostproc` in VAMemory
        // when available, avoiding 4-thread CPU conversion every frame.
        // `n-threads` is a no-op in passthrough and speeds up any driver that
        // negotiates NV12 instead. The count stays within `software_threads`.
        let convert = match encoder {
            "nvh264enc" | "nvautogpuh264enc" => threaded_convert(""),
            "vah264lpenc" | "vah264enc" if available("vapostproc") => {
                "vapostproc ! video/x-raw(memory:VAMemory),format=NV12".to_string()
            }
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

/// The screen as one RGB frame a second into an appsink named `sink`, scaled down
/// to `max_width` when wider. 4:4:4 chroma keeps coloured text sharp.
pub fn host_preview(max_width: u32) -> String {
    let src = if cfg!(target_os = "windows") {
        "d3d11screencapturesrc name=cap show-cursor=true ! video/x-raw(memory:D3D11Memory),framerate=1/1 \
         ! d3d11download"
    } else if cfg!(target_os = "macos") {
        // Capture once a second rather than dropping frames afterwards, and
        // ask for a pixel aspect ratio: the source's own makes videoscale fail.
        "avfvideosrc name=cap capture-screen=true capture-screen-cursor=true \
         ! video/x-raw,format=NV12,framerate=1/1,pixel-aspect-ratio=1/1"
    } else {
        &format!(
            "{} name=cap show-pointer=true ! video/x-raw,framerate=1/1",
            x11_capture()
        )
    };
    format!(
        "{src} ! videoscale method=lanczos ! videoconvert \
         ! video/x-raw,format=RGB,width=[1,{max_width}],pixel-aspect-ratio=1/1 \
         ! appsink name=sink sync=false max-buffers=1 drop=true"
    )
}

#[derive(Clone, Copy)]
pub struct EncoderSettings {
    pub profile: Profile,
    policy: EncoderPolicy,
    /// Rate the VBV window is sized to. Defaults to [`Profile::fps`]; the host
    /// sets the negotiated capture rate before configuring the encoder.
    fps: u32,
}

impl EncoderSettings {
    pub fn from_policy(policy: EncoderPolicy) -> Self {
        Self {
            profile: policy.profile,
            fps: policy.profile.fps(),
            policy,
        }
    }

    /// Size the rate-control window to the rate capture is actually running at.
    pub fn with_capture_fps(mut self, fps: u32) -> Self {
        self.fps = fps.max(1);
        self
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
                    // P3 balances low encode latency with much sharper detail
                    // than P1 under CBR.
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
            // Spatial AQ preserves sharp detail and text edges across all modes.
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
    if matches!(factory, "nvh264enc" | "nvd3d11h264enc" | "nvautogpuh264enc")
        && tier == EncoderTier::UltraLowLatency
    {
        // Two-pass NVENC encodes the frame twice. CBR already disables it
        // on current drivers; set it so an older driver cannot turn it back on.
        props.push(("multi-pass", "disabled".to_string()));
    }
    if factory == "openh264enc" {
        props.push(("num-slices", software_threads().to_string()));
    }
    if factory == "x264enc" {
        props.push(("threads", software_threads().to_string()));
    }
    // The frame-size limit follows the capture rate. A 120 fps session budgets
    // one picture at that rate; sizing it at 60 fps would allow a two-frame burst.
    props.extend(initial_rate_control_props(
        factory,
        policy.initial_kbps,
        policy.max_kbps,
        policy.vbv_frames,
        settings.fps,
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
/// macOS uses ScreenCaptureKit by default, with an explicit device override
/// and a loopback-only fallback for older systems.
pub fn host_audio(profile: Profile) -> Option<String> {
    let (buffer_us, period_us) = profile.audio_device_us();
    let src = if cfg!(target_os = "windows") {
        format!(
            "wasapi2src loopback=true low-latency=true buffer-time={buffer_us} latency-time={period_us}"
        )
    } else if cfg!(target_os = "macos") {
        macos_loopback_audio_source(buffer_us, period_us)?
    } else {
        format!(
            "pulsesrc device=@DEFAULT_MONITOR@ buffer-time={buffer_us} latency-time={period_us}"
        )
    };
    let frame_ms = profile.audio_frame_us() / 1_000;
    // Two packets in Game, four in Work. A full sink drops the newest packet
    // (`drop=true`); the short Game queue means a stall cannot leave 40 ms of
    // sound waiting.
    let sink_buffers = if profile == Profile::Game { 2 } else { 4 };
    Some(format!(
        "{src} ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 \
         ! opusenc bitrate={} frame-size={frame_ms} audio-type=restricted-lowdelay \
         ! appsink name=sink sync=false max-buffers={sink_buffers} drop=true",
        profile.audio_bitrate()
    ))
}

/// Whether a macOS CoreAudio input device name is a virtual loopback driver
/// rather than a physical microphone.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn is_macos_loopback_device(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "blackhole",
        "loopback",
        "vb-cable",
        "background music",
        "soundflower",
    ]
    .iter()
    .any(|driver| lower.contains(driver))
}

#[cfg(target_os = "macos")]
fn macos_loopback_audio_source(buffer_us: u64, period_us: u64) -> Option<String> {
    if std::env::var("COMPUTER_LINK_MACOS_AUDIO_DEVICE").map_or(true, |s| s.trim().is_empty())
        && desktop_audio::supported()
    {
        return Some("appsrc name=desktop_audio is-live=true format=time do-timestamp=true max-buffers=4 leaky-type=downstream caps=audio/x-raw,format=S16LE,rate=48000,channels=2,layout=interleaved".into());
    }
    if !available("osxaudiosrc") {
        return None;
    }
    if let Ok(explicit) = std::env::var("COMPUTER_LINK_MACOS_AUDIO_DEVICE") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            if let Ok(id) = trimmed.parse::<i32>() {
                return Some(format!(
                    "osxaudiosrc device={id} buffer-time={buffer_us} latency-time={period_us}"
                ));
            }
            let escaped = trimmed.replace('\\', "\\\\").replace('"', "\\\"");
            return Some(format!(
                "osxaudiosrc unique-id=\"{escaped}\" buffer-time={buffer_us} latency-time={period_us}"
            ));
        }
    }
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(Some("Audio/Source"), None);
    if monitor.start().is_err() {
        return None;
    }
    let device = monitor
        .devices()
        .into_iter()
        .filter(|d| is_macos_loopback_device(&d.display_name()))
        .min_by_key(|d| d.display_name().eq_ignore_ascii_case("VB-Cable"));
    monitor.stop();
    let device = device?;
    // Keep existing desktop capture when VB-CABLE is the only loopback.
    // Silence the return path while that cable carries the viewer's mic.
    let gate = if device.display_name().eq_ignore_ascii_case("VB-Cable") {
        " ! volume name=mic_return"
    } else {
        ""
    };
    let props = device.properties()?;
    if let Ok(uid) = props.get::<String>("unique-id") {
        let escaped = uid.replace('\\', "\\\\").replace('"', "\\\"");
        return Some(format!(
            "osxaudiosrc unique-id=\"{escaped}\" buffer-time={buffer_us} latency-time={period_us}{gate}"
        ));
    }
    if let Ok(id) = props.get::<i32>("device") {
        return Some(format!(
            "osxaudiosrc device={id} buffer-time={buffer_us} latency-time={period_us}{gate}"
        ));
    }
    None
}

#[cfg(not(target_os = "macos"))]
fn macos_loopback_audio_source(_buffer_us: u64, _period_us: u64) -> Option<String> {
    None
}

/// How far the Contrast and Color lifts push the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum PictureStrength {
    /// Contrast 1.025 and saturation 1.04, the previous always-on lift.
    #[default]
    Subtle,
    /// Contrast 1.08 and saturation 1.12.
    Strong,
}

impl PictureStrength {
    pub const fn as_arg(self) -> &'static str {
        match self {
            Self::Subtle => "subtle",
            Self::Strong => "strong",
        }
    }

    pub fn from_arg(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "subtle" => Some(Self::Subtle),
            "strong" => Some(Self::Strong),
            _ => None,
        }
    }

    const fn contrast_arg(self) -> &'static str {
        match self {
            Self::Subtle => "1.025",
            Self::Strong => "1.08",
        }
    }

    const fn saturation_arg(self) -> &'static str {
        match self {
            Self::Subtle => "1.04",
            Self::Strong => "1.12",
        }
    }
}

/// Contrast and color for the viewer. OpenGL sinks apply this with their own
/// GPU color balance, so the pipeline gains no element and no queue. A sink
/// without those properties leaves the decoded picture as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picture {
    pub contrast: bool,
    pub color: bool,
    pub strength: PictureStrength,
}

impl Default for Picture {
    fn default() -> Self {
        Self {
            contrast: true,
            color: true,
            strength: PictureStrength::Subtle,
        }
    }
}

impl Picture {
    pub const fn contrast_arg(self) -> &'static str {
        if self.contrast {
            self.strength.contrast_arg()
        } else {
            "1"
        }
    }

    pub const fn saturation_arg(self) -> &'static str {
        if self.color {
            self.strength.saturation_arg()
        } else {
            "1"
        }
    }

    /// Launcher command for a session that is already open.
    pub fn command(self) -> String {
        format!(
            "picture contrast={} color={} strength={}",
            if self.contrast { "on" } else { "off" },
            if self.color { "on" } else { "off" },
            self.strength.as_arg()
        )
    }

    pub fn from_command(line: &str) -> Option<Self> {
        let rest = line.trim().strip_prefix("picture")?;
        let rest = rest.strip_prefix(' ')?.trim();
        let mut contrast = None;
        let mut color = None;
        let mut strength = None;
        for part in rest.split_whitespace() {
            let (key, value) = part.split_once('=')?;
            match key {
                "contrast" => contrast = Some(parse_switch(value)?),
                "color" => color = Some(parse_switch(value)?),
                "strength" => strength = Some(PictureStrength::from_arg(value)?),
                _ => return None,
            }
        }
        Some(Self {
            contrast: contrast?,
            color: color?,
            strength: strength?,
        })
    }

    /// Flags for `cl connect`. The defaults add nothing.
    pub fn append_args(self, args: &mut Vec<String>) {
        if !self.contrast {
            args.push("--no-contrast".into());
        }
        if !self.color {
            args.push("--no-color".into());
        }
        if self.strength != PictureStrength::Subtle {
            args.push(format!("--picture={}", self.strength.as_arg()));
        }
    }
}

fn parse_switch(value: &str) -> Option<bool> {
    match value {
        "on" | "true" => Some(true),
        "off" | "false" => Some(false),
        _ => None,
    }
}

/// H.264 from an appsrc named `src` to a video sink named `sink`.
pub fn client_video(decoder: &str, profile: Profile) -> String {
    client_video_with_sink(decoder, video_sink(), profile)
}

/// H.264 from an appsrc named `src` to `sink` named `sink`.
pub fn client_video_with_sink(decoder: &str, sink: &str, profile: Profile) -> String {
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
    let adapt = match sink {
        "ximagesink" => format!(" ! {} ! videoscale", threaded_convert("")),
        "d3dvideosink" | "osxvideosink" => format!(" ! {}", threaded_convert("")),
        _ => String::new(),
    };
    format!(
        "appsrc name=src is-live=true format=time max-bytes=0 \
         caps=video/x-h264,stream-format=byte-stream,alignment=au \
         ! h264parse ! {decoder} name=dec{download}{newest}{adapt} ! {sink} name=sink"
    )
}

pub fn configure_client_video(
    pipe: &Pipe,
    profile: Profile,
    fps: u32,
    picture: Picture,
) -> Result<()> {
    let sink = pipe.get("sink")?;
    let policy = profile.viewer_playback_at(fps);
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
    // X11/GL sinks expose `handle-events`, while Windows D3D sinks expose
    // `enable-navigation-events`.
    set(&sink, "handle-events", "false");
    set(&sink, "enable-navigation-events", "false");
    set(&sink, "qos", "false");
    set(&sink, "enable-last-sample", "false");
    // The sink's own color balance. No extra element, so a Game frame does not
    // pick up another queue on the way to the screen.
    apply_picture(pipe, picture);
    let dec = pipe.get("dec")?;
    // A live picture that arrives late is not a reason to drop a reference
    // frame. QoS does that, and on a slow decoder the next frames then stay
    // corrupt until a keyframe.
    set(&dec, "qos", "false");
    // Frame threading holds frames back; slice threading doesn't.
    set(&dec, "thread-type", "slice");
    set(&dec, "max-display-delay", "0");
    // NVDEC and VA-API ignore this when the element has no such property.
    set(&dec, "low-latency", "true");
    if dec
        .factory()
        .is_some_and(|f| matches!(f.name().as_str(), "avdec_h264" | "openh264dec"))
    {
        set(&dec, "max-threads", &software_threads().to_string());
    }
    Ok(())
}

/// Sets contrast and saturation on the video sink when it has those controls.
/// Returns false when this sink leaves the decoded picture unchanged.
pub fn apply_picture(pipe: &Pipe, picture: Picture) -> bool {
    let Ok(sink) = pipe.get("sink") else {
        return false;
    };
    if sink.find_property("contrast").is_none() || sink.find_property("saturation").is_none() {
        log::info!("picture adjustments are not available on this video sink");
        return false;
    }
    let contrast = picture.contrast_arg();
    let saturation = picture.saturation_arg();
    let ok = set(&sink, "contrast", contrast) && set(&sink, "saturation", saturation);
    if ok {
        log::info!("picture contrast {contrast}, color {saturation}");
    }
    ok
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

fn configure_audio_sink(el: &gst::Element, profile: Profile) {
    let (buffer_us, period_us) = profile.audio_device_us();
    set(
        el,
        "sync",
        &profile.playback_policy().sync_to_clock.to_string(),
    );
    set(el, "buffer-time", &buffer_us.to_string());
    set(el, "latency-time", &period_us.to_string());
    set(el, "low-latency", "true");
}

pub fn configure_client_audio(pipe: &Pipe, profile: Profile) -> Result<()> {
    let policy = profile.playback_policy();
    let max_time_ms = policy.audio_queue_ms;
    if let Ok(src) = pipe.get("src") {
        set(&src, "max-time", &(max_time_ms * 1_000_000).to_string());
    }
    let sink = pipe.get("sink")?;
    configure_audio_sink(&sink, profile);
    // Wrapper sinks like autoaudiosink don't expose buffer/latency properties
    // themselves; apply them to the real audio sink when it is added.
    if let Some(bin) = sink.downcast_ref::<gst::Bin>() {
        for child in bin.iterate_elements().into_iter().flatten() {
            configure_audio_sink(&child, profile);
        }
        bin.connect_child_added(move |_, obj, _| {
            if let Some(child) = obj.downcast_ref::<gst::Element>() {
                configure_audio_sink(child, profile);
            }
        });
    }
    Ok(())
}

/// Points the capture element named `cap` at one monitor. `None`, and a
/// zero-size area, leave an X11 source on the whole screen. Windows and macOS
/// sources still get the monitor index so they capture that output.
pub fn select_monitor(pipe: &Pipe, area: Option<crate::displays::Area>) {
    let Some(area) = area else {
        return;
    };
    let Ok(cap) = pipe.get("cap") else {
        log::debug!("the capture pipeline has no element named cap");
        return;
    };
    let kind = cap.factory().map(|factory| factory.name());
    match kind.as_deref() {
        Some("clxshmsrc") if area.width > 0 && area.height > 0 => {
            set(&cap, "capture-x", &area.capture_x.to_string());
            set(&cap, "capture-y", &area.capture_y.to_string());
            set(&cap, "capture-width", &area.width.to_string());
            set(&cap, "capture-height", &area.height.to_string());
            set(&cap, "pointer-x", &area.x.to_string());
            set(&cap, "pointer-y", &area.y.to_string());
        }
        Some("ximagesrc") if area.width > 0 && area.height > 0 => {
            set(&cap, "startx", &area.capture_x.to_string());
            set(&cap, "starty", &area.capture_y.to_string());
            set(
                &cap,
                "endx",
                &area.capture_x.saturating_add(area.width as i32).to_string(),
            );
            set(
                &cap,
                "endy",
                &area
                    .capture_y
                    .saturating_add(area.height as i32)
                    .to_string(),
            );
        }
        Some("d3d11screencapturesrc") => {
            set(&cap, "monitor-index", &area.index.to_string());
        }
        Some("avfvideosrc") => {
            set(&cap, "device-index", &area.index.to_string());
        }
        _ => {
            if !set(&cap, "monitor-index", &area.index.to_string()) {
                set(&cap, "device-index", &area.index.to_string());
            }
        }
    }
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
    #[cfg(target_os = "macos")]
    desktop_audio: Option<desktop_audio::Capture>,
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
            #[cfg(target_os = "macos")]
            desktop_audio: None,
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
            let types = [
                gst::MessageType::Error,
                gst::MessageType::Warning,
                gst::MessageType::Eos,
                gst::MessageType::Application,
            ];
            while !stop.load(Ordering::Acquire) {
                // `Drop` posts an `Application` message to wake this thread
                // immediately; the 2s timeout is only a safety net in case the
                // bus was already marked flushing before `Drop` posted.
                let Some(msg) = bus.timed_pop_filtered(gst::ClockTime::from_seconds(2), &types)
                else {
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
                    gst::MessageView::Application(_) if stop.load(Ordering::Acquire) => break,
                    _ => {}
                }
            }
        }));
        self.pipeline
            .set_state(gst::State::Playing)
            .with_context(|| format!("{label} pipeline would not start"))?;
        #[cfg(target_os = "macos")]
        if let Some(src) = self.pipeline.by_name("desktop_audio") {
            self.desktop_audio = Some(desktop_audio::Capture::start(src)?);
        }
        Ok(())
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        drop(self.desktop_audio.take());
        self.stop.store(true, Ordering::Release);
        if let Some(bus) = self.pipeline.bus() {
            // Post a wake message before flushing so `timed_pop_filtered`
            // unblocks immediately instead of waiting out its timeout.
            let _ = bus.post(gst::message::Application::new(gst::Structure::new_empty(
                "stop",
            )));
            bus.set_flushing(true);
        }
        match self.pipeline.set_state(gst::State::Null) {
            Ok(gst::StateChangeSuccess::Async) => {
                let (res, current, pending) = self.pipeline.state(gst::ClockTime::from_seconds(5));
                if res.is_err() || current != gst::State::Null {
                    log::warn!(
                        "pipeline did not reach Null cleanly (res={res:?}, current={current:?}, pending={pending:?})"
                    );
                }
            }
            Ok(_) => {}
            Err(e) => {
                log::warn!("pipeline set_state(Null) failed: {e}");
            }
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
        assert_eq!(game_lan.bitrate_kbps(), 120_000);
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
        // macOS ScreenCaptureKit audio arrives through an appsrc, which has no
        // device buffer to size; only device sources take buffer-time.
        let device_source = |audio: &str| !audio.starts_with("appsrc name=desktop_audio");
        if let Some(audio) = super::host_audio(Profile::Game) {
            if device_source(&audio) {
                assert!(audio.contains("buffer-time=10000"), "{audio}");
                assert!(audio.contains("latency-time=2500"), "{audio}");
            }
            assert!(audio.contains("frame-size=5"), "{audio}");
            assert!(audio.contains("audio-type=restricted-lowdelay"), "{audio}");
            assert!(audio.contains("max-buffers=2 drop=true"), "{audio}");
        }
        if let Some(audio) = super::host_audio(Profile::Work) {
            if device_source(&audio) {
                assert!(audio.contains("buffer-time=20000"), "{audio}");
            }
            assert!(audio.contains("frame-size=10"), "{audio}");
            assert!(audio.contains("max-buffers=4 drop=true"), "{audio}");
        }
    }
    #[test]
    fn recognizes_macos_loopback_audio_devices_only() {
        for loopback in [
            "BlackHole 2ch",
            "Loopback Audio",
            "VB-Cable",
            "Background Music",
            "Soundflower (2ch)",
        ] {
            assert!(super::is_macos_loopback_device(loopback), "{loopback}");
        }
        for mic in [
            "MacBook Pro Microphone",
            "USB Audio Device",
            "Built-in Input",
        ] {
            assert!(!super::is_macos_loopback_device(mic), "{mic}");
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
        super::configure_client_video(
            &pipe,
            Profile::Game,
            Profile::Game.fps(),
            super::Picture::default(),
        )?;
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
        super::configure_client_video(
            &pipe,
            Profile::Game,
            Profile::Game.fps(),
            super::Picture::default(),
        )?;
        let sink = pipe.get("sink")?;
        assert_eq!(sink.property::<f64>("contrast"), 1.025);
        assert_eq!(sink.property::<f64>("saturation"), 1.04);

        let strong = super::Picture {
            contrast: true,
            color: false,
            strength: super::PictureStrength::Strong,
        };
        assert!(super::apply_picture(&pipe, strong));
        assert_eq!(sink.property::<f64>("contrast"), 1.08);
        assert_eq!(sink.property::<f64>("saturation"), 1.0);

        let off = super::Picture {
            contrast: false,
            color: false,
            strength: super::PictureStrength::Strong,
        };
        assert!(super::apply_picture(&pipe, off));
        assert_eq!(sink.property::<f64>("contrast"), 1.0);
        assert_eq!(sink.property::<f64>("saturation"), 1.0);
        Ok(())
    }

    #[test]
    fn picture_command_roundtrips_and_defaults_add_no_flags() {
        let picture = super::Picture {
            contrast: false,
            color: true,
            strength: super::PictureStrength::Strong,
        };
        assert_eq!(
            super::Picture::from_command(&picture.command()),
            Some(picture)
        );
        assert!(super::Picture::from_command("picture contrast=on").is_none());
        assert!(
            super::Picture::from_command("picture contrast=yes color=on strength=subtle").is_none()
        );

        let mut args = Vec::new();
        super::Picture::default().append_args(&mut args);
        assert!(args.is_empty());
        picture.append_args(&mut args);
        assert_eq!(args, ["--no-contrast", "--picture=strong"]);
    }

    #[test]
    fn software_decoder_ignores_qos_and_caps_threads() -> anyhow::Result<()> {
        use gstreamer::prelude::*;

        super::init()?;
        if !super::available("avdec_h264") {
            return Ok(());
        }
        let pipe = super::Pipe::parse("avdec_h264 name=dec ! fakesink name=sink")?;
        super::configure_client_video(
            &pipe,
            Profile::Work,
            Profile::Work.fps(),
            super::Picture::default(),
        )?;
        let dec = pipe.get("dec")?;
        assert!(!dec.property::<bool>("qos"));
        assert_eq!(
            dec.property::<i32>("max-threads"),
            super::software_threads() as i32
        );
        Ok(())
    }

    #[test]
    fn wired_lan_game_captures_at_120_and_everything_else_stays_at_60() {
        use std::time::Duration;

        use crate::profile::PathHint;

        let wired = Profile::Game.encoder_policy(PathHint::new(true, Duration::from_millis(1)));
        let wifi = Profile::Game
            .encoder_policy(PathHint::new(true, Duration::from_millis(4)).with_wireless(true));
        let wan = Profile::Game.encoder_policy(PathHint::new(false, Duration::from_millis(30)));
        use crate::profile::FpsPreference;
        assert_eq!(
            super::viewer_fps("nvh264dec", Profile::Game, FpsPreference::Auto),
            120
        );
        assert_eq!(
            super::viewer_fps("d3d11h264dec", Profile::Game, FpsPreference::Auto),
            120
        );
        assert_eq!(
            super::viewer_fps("avdec_h264", Profile::Game, FpsPreference::Auto),
            60
        );
        assert_eq!(
            super::viewer_fps("nvh264dec", Profile::Work, FpsPreference::Auto),
            60
        );
        assert_eq!(
            super::viewer_fps("nvh264dec", Profile::Video, FpsPreference::Auto),
            60
        );
        assert_eq!(
            super::viewer_fps("nvh264dec", Profile::Game, FpsPreference::Fps60),
            60
        );
        assert_eq!(
            super::viewer_fps("nvh264dec", Profile::Work, FpsPreference::Fps120),
            120
        );
        assert_eq!(
            super::viewer_fps("avdec_h264", Profile::Game, FpsPreference::Fps120),
            60
        );
        // Viewers that don't say, and software encoders, stay at 60.
        assert_eq!(super::session_fps("nvh264enc", wired, 0), 60);
        assert_eq!(super::session_fps("x264enc", wired, 120), 60);
        assert_eq!(super::session_fps("nvh264enc", wired, 120), 120);
        assert_eq!(super::session_fps("vah264enc", wired, 1000), 120);
        assert_eq!(super::session_fps("nvh264enc", wifi, 120), 60);
        assert_eq!(super::session_fps("nvh264enc", wan, 120), 60);
        assert_eq!(
            super::session_fps(
                "nvh264enc",
                Profile::Work.encoder_policy(PathHint::new(true, Duration::from_millis(1))),
                120
            ),
            60
        );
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
    fn nvenc_uses_spatial_aq_and_keeps_full_vbv_headroom() {
        use std::time::Duration;

        let wan = super::EncoderSettings::new(Profile::Game, false)
            .for_path(false, Duration::from_millis(60));
        assert_eq!(wan.initial_bitrate_kbps(), 12_000);
        assert_eq!(wan.bitrate_kbps(), 60_000);
        let tuning = super::encoder_tuning("nvh264enc", wan);
        assert_eq!(prop(&tuning, "preset"), Some("p3"));
        assert_eq!(prop(&tuning, "tune"), Some("ultra-low-latency"));
        assert_eq!(prop(&tuning, "spatial-aq"), Some("true"));
        assert_eq!(prop(&tuning, "multi-pass"), Some("disabled"));
        assert_eq!(prop(&tuning, "bitrate"), Some("12000"));
        // Game keeps a 2-frame VBV (2000 kbit at 60 Mbit/s, 60 fps) so
        // keyframes and scene cuts aren't starved into a single frame.
        assert_eq!(prop(&tuning, "vbv-buffer-size"), Some("2000"));
        assert_eq!(prop(&tuning, "num-slices"), None);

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
        assert_eq!(prop(&work_tuning, "spatial-aq"), Some("true"));
        assert_eq!(prop(&work_tuning, "preset"), Some("p5"));

        // Direct LAN and low-RTT Tailscale keep their fast starting bitrates.
        let lan = super::EncoderSettings::new(Profile::Game, true)
            .for_path(true, Duration::from_millis(60));
        assert_eq!(lan.initial_bitrate_kbps(), 45_000);
        let fast = super::EncoderSettings::new(Profile::Game, false)
            .for_path(false, Duration::from_millis(10));
        assert_eq!(fast.initial_bitrate_kbps(), 30_000);
    }

    #[test]
    fn wifi_uses_the_gentle_start_and_keeps_mode_vbv_headroom() {
        use std::time::Duration;

        use crate::profile::PathHint;

        let wifi = PathHint::new(true, Duration::from_millis(4)).with_wireless(true);
        let work = super::EncoderSettings::from_policy(Profile::Work.encoder_policy(wifi));
        let work_tuning = super::encoder_tuning("nvh264enc", work);
        assert_eq!(prop(&work_tuning, "bitrate"), Some("12000"));
        // 100 Mbit/s ceiling, 4 frames, 60 fps.
        assert_eq!(prop(&work_tuning, "vbv-buffer-size"), Some("6666"));
        let x264 = super::encoder_tuning("x264enc", work);
        assert_eq!(prop(&x264, "vbv-buf-capacity"), Some("66"));

        let game = super::EncoderSettings::from_policy(Profile::Game.encoder_policy(wifi));
        let game_tuning = super::encoder_tuning("nvh264enc", game);
        assert_eq!(prop(&game_tuning, "bitrate"), Some("12000"));
        // 80 Mbit/s ceiling, 2 frames, 60 fps.
        assert_eq!(prop(&game_tuning, "vbv-buffer-size"), Some("2666"));
        assert_eq!(game.bitrate_kbps(), 80_000);

        // Wired LAN Game keeps two frames at the 120 fps capture rate and the
        // 120 Mbit/s ceiling: 120000 * 2 / 120 = 2000 kbit.
        let cable = PathHint::new(true, Duration::from_millis(1));
        let lan = super::EncoderSettings::from_policy(Profile::Game.encoder_policy(cable))
            .with_capture_fps(120);
        let lan_tuning = super::encoder_tuning("nvh264enc", lan);
        assert_eq!(prop(&lan_tuning, "vbv-buffer-size"), Some("2000"));
        assert_eq!(prop(&lan_tuning, "preset"), Some("p3"));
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
        assert_eq!(format_candidates::<&str>(&[]), "none found");
    }

    #[test]
    fn codec_descriptions_cover_known_decoders() {
        for factory in [
            "nvh264dec",
            "d3d11h264dec",
            "vah264dec",
            "qsvh264dec",
            "v4l2slh264dec",
            "v4l2h264dec",
            "vulkanh264dec",
            "vtdec_hw",
            "vtdec",
            "avdec_h264",
            "openh264dec",
        ] {
            let tip = codec_description(factory).unwrap_or_else(|| panic!("{factory}"));
            assert!(
                tip.contains("CPU")
                    || tip.contains("hardware")
                    || tip.contains("Hardware")
                    || tip.contains("Software")
                    || tip.contains("software")
                    || tip.contains("Vulkan")
                    || tip.contains("Video4Linux")
                    || tip.contains("VideoToolbox"),
                "{factory}: {tip}"
            );
        }
        assert!(codec_description("avdec_h264").unwrap().contains("60 fps"));
        assert!(codec_description("nvh264dec").unwrap().contains("120 fps"));
        assert_eq!(codec_description("not-a-codec"), None);
    }

    #[test]
    fn playback_routes_fall_back_from_gpu_to_software_decode_and_display() {
        let routes = build_playback_routes(
            &["nvh264dec", "vulkanh264dec", "avdec_h264", "openh264dec"],
            &["glimagesink", "ximagesink"],
            None,
        );
        let pairs: Vec<(&str, &str)> = routes
            .iter()
            .map(|r| (r.decoder.as_str(), r.sink.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("nvh264dec", "glimagesink"),
                ("vulkanh264dec", "glimagesink"),
                ("avdec_h264", "glimagesink"),
                ("avdec_h264", "ximagesink"),
                ("openh264dec", "ximagesink"),
                ("openh264dec", "glimagesink"),
            ]
        );

        let explicit = build_playback_routes(
            &["nvh264dec", "avdec_h264"],
            &["glimagesink", "ximagesink"],
            Some("avdec_h264"),
        );
        let explicit_pairs: Vec<(&str, &str)> = explicit
            .iter()
            .map(|r| (r.decoder.as_str(), r.sink.as_str()))
            .collect();
        assert_eq!(
            explicit_pairs,
            vec![("avdec_h264", "glimagesink"), ("avdec_h264", "ximagesink")]
        );
    }

    #[test]
    fn software_ximagesink_pipeline_converts_and_scales_after_leaky_queue() {
        let desc = client_video_with_sink("avdec_h264", "ximagesink", Profile::Work);
        let queue_pos = desc.find("leaky=downstream").expect("leaky queue");
        let convert_pos = desc.find("videoconvert").expect("videoconvert");
        let scale_pos = desc.find("videoscale").expect("videoscale");
        let sink_pos = desc.find("ximagesink name=sink").expect("ximagesink");
        assert!(queue_pos < convert_pos && convert_pos < scale_pos && scale_pos < sink_pos);
        if init().is_ok()
            && available("avdec_h264")
            && available("ximagesink")
            && available("videoconvert")
            && available("videoscale")
        {
            let pipe = Pipe::parse(&desc).expect("software ximagesink pipeline should parse");
            configure_client_video(&pipe, Profile::Work, 60, Picture::default())
                .expect("software ximagesink pipeline should configure");
        }
    }

    #[test]
    fn capabilities_round_trip_json_and_format_owned_strings() {
        let caps = Capabilities {
            encoders: vec!["nvh264enc".into(), "x264enc".into()],
            decoders: vec!["nvh264dec".into(), "avdec_h264".into()],
            desktop_audio: true,
        };
        let encoded = serde_json::to_string(&caps).unwrap();
        let decoded: Capabilities = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, caps);
        assert_eq!(
            format_candidates(&decoded.encoders),
            "NVIDIA NVENC (nvh264enc), x264 (software, x264enc)"
        );
    }
}
