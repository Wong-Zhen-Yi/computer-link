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

use crate::profile::Profile;

pub fn init() -> Result<()> {
    gst::init().context("could not start GStreamer; is it installed?")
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
                Some(name) => format!("{name} ({c})"),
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

/// The frame rate a viewer decoding with `decoder` asks for. Software decoders
/// keep to the profile's rate, and so does a profile that adds playout delay,
/// since it shows every frame.
pub fn viewer_fps(decoder: &str, profile: Profile) -> u32 {
    let software = matches!(decoder, "avdec_h264" | "openh264dec");
    if software || profile.playout_delay_ms() > 0 {
        profile.fps()
    } else {
        HIGH_FPS
    }
}

/// The frame rate to capture at with `encoder` for a viewer that asked for
/// `requested` (0 from viewers that don't say). Software encoders can't keep up
/// beyond the profile's rate. Windows and macOS capture hasn't been tried
/// faster yet.
pub fn session_fps(encoder: &str, profile: Profile, requested: u32) -> u32 {
    let base = profile.fps();
    let software = matches!(encoder, "x264enc" | "openh264enc" | "mfh264enc");
    if software || !cfg!(target_os = "linux") {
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
        // ScreenCaptureKit hands out NV12 itself, which spares a CPU conversion
        // of every Retina frame (it picks UYVY otherwise), so `videoconvert`
        // only works for OpenH264. The source reports a bogus pixel aspect
        // ratio unless one is asked for.
        format!(
            "avfvideosrc name=cap capture-screen=true capture-screen-cursor=true \
             ! video/x-raw,format=NV12,framerate={fps}/1,pixel-aspect-ratio=1/1 \
             ! {leaky} ! videoconvert ! video/x-raw,format={raw_format} ! {encoder} name=enc ! {out}"
        )
    } else {
        // NVENC takes the X server's BGRx directly and converts on the GPU.
        let convert = match encoder {
            "nvh264enc" | "nvautogpuh264enc" => "videoconvert".to_string(),
            "vulkanh264enc" => {
                "videoconvert n-threads=4 ! video/x-raw,format=NV12 ! vulkanupload".to_string()
            }
            _ => format!("videoconvert n-threads=4 ! video/x-raw,format={raw_format}"),
        };
        format!(
            "ximagesrc name=cap use-damage=false show-pointer=true ! video/x-raw,framerate={fps}/1 \
             ! {leaky} ! {convert} ! {encoder} name=enc ! {out}"
        )
    }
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
        "ximagesrc use-damage=false show-pointer=true ! video/x-raw,framerate=1/1"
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
    bitrate_kbps: u32,
}

impl EncoderSettings {
    pub fn new(profile: Profile, direct_lan: bool) -> Self {
        const LAN_MIN_BITRATE_KBPS: u32 = 45_000;
        let bitrate_kbps = profile.bitrate_kbps();
        Self {
            profile,
            bitrate_kbps: if direct_lan {
                bitrate_kbps.max(LAN_MIN_BITRATE_KBPS)
            } else {
                bitrate_kbps
            },
        }
    }
}

/// Tunes an encoder for the session using the properties its driver exposes.
pub fn configure_encoder(enc: &gst::Element, factory: &str, settings: EncoderSettings, fps: u32) {
    let EncoderSettings {
        profile,
        bitrate_kbps: kbps,
    } = settings;
    let game = profile != Profile::Video;
    let kbps_s = kbps.to_string();
    // Room for two frames at the profile's rate (33 ms) limits bitrate spikes,
    // which become delay. It stays the same at a higher capture rate, where
    // the extra frames mostly repeat the screen and cost almost nothing.
    let vbv = (kbps * 2 / profile.fps()).to_string();
    match factory {
        "nvh264enc" | "nvd3d11h264enc" | "nvautogpuh264enc" => {
            set(enc, "preset", if game { "p1" } else { "p4" });
            set(
                enc,
                "tune",
                if game {
                    "ultra-low-latency"
                } else {
                    "low-latency"
                },
            );
            set(enc, "rc-mode", "cbr");
            set(enc, "bitrate", &kbps_s);
            set(enc, "vbv-buffer-size", &vbv);
            set(enc, "gop-size", "-1");
            set(enc, "bframes", "0");
            set(enc, "rc-lookahead", "0");
            set(enc, "zerolatency", "true");
            set(enc, "aud", "false");
        }
        "vah264enc" | "vah264lpenc" => {
            set(enc, "rate-control", "cbr");
            set(enc, "bitrate", &kbps_s);
            set(enc, "b-frames", "0");
            set(enc, "key-int-max", "0");
            set(enc, "target-usage", if game { "7" } else { "4" });
        }
        "vulkanh264enc" => {
            set(enc, "rate-control", "cbr");
            set(enc, "bitrate", &kbps_s);
            set(enc, "b-frames", "0");
        }
        "qsvh264enc" => {
            set(enc, "low-latency", "true");
            set(enc, "rate-control", "cbr");
            set(enc, "bitrate", &kbps_s);
            set(enc, "b-frames", "0");
            set(enc, "target-usage", if game { "7" } else { "4" });
        }
        "amfh264enc" => {
            set(
                enc,
                "usage",
                if game {
                    "ultra-low-latency"
                } else {
                    "low-latency"
                },
            );
            set(enc, "rate-control", "cbr");
            set(enc, "bitrate", &kbps_s);
            set(enc, "preset", if game { "speed" } else { "balanced" });
        }
        "mfh264enc" => {
            set(enc, "low-latency", "true");
            set(enc, "rc-mode", "cbr");
            set(enc, "bitrate", &kbps_s);
            set(enc, "bframes", "0");
        }
        "vtenc_h264_hw" | "vtenc_h264" => {
            set(enc, "realtime", "true");
            set(enc, "allow-frame-reordering", "false");
            set(enc, "bitrate", &kbps_s);
            set(enc, "max-keyframe-interval", "0");
        }
        "x264enc" => {
            set(enc, "tune", "zerolatency");
            set(
                enc,
                "speed-preset",
                if game { "ultrafast" } else { "veryfast" },
            );
            set(enc, "bitrate", &kbps_s);
            set(enc, "vbv-buf-capacity", &(2000 / fps).to_string());
            set(enc, "key-int-max", "0");
            set(enc, "bframes", "0");
        }
        "openh264enc" => {
            set(enc, "bitrate", &(kbps * 1000).to_string());
            set(enc, "rate-control", "bitrate");
            set(enc, "complexity", "low");
            set(enc, "gop-size", "0");
        }
        _ => {}
    }
}

/// Captures what the computer is playing (not the microphone) as Opus.
/// Returns `None` where this isn't implemented yet.
pub fn host_audio(profile: Profile) -> Option<String> {
    let src = if cfg!(target_os = "windows") {
        "wasapi2src loopback=true low-latency=true"
    } else if cfg!(target_os = "macos") {
        // System audio capture on macOS needs ScreenCaptureKit; not done yet.
        return None;
    } else {
        "pulsesrc device=@DEFAULT_MONITOR@ buffer-time=20000 latency-time=5000"
    };
    Some(format!(
        "{src} ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 \
         ! opusenc bitrate={} frame-size=10 ! appsink name=sink sync=false max-buffers=50",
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
    let newest = if profile.playout_delay_ms() == 0 {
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
    let sync = (profile.playout_delay_ms() > 0).to_string();
    set(&sink, "sync", &sync);
    set(&sink, "force-aspect-ratio", "true");
    // Keyboard and mouse belong to our window, not the video sink.
    set(&sink, "handle-events", "false");
    set(&sink, "qos", "false");
    if sink.factory().is_some_and(|f| f.name() == "glimagesink") {
        // Use the sink's GPU color balance without adding a pipeline stage.
        set(&sink, "contrast", "1.025");
        set(&sink, "saturation", "1.04");
    }
    let dec = pipe.get("dec")?;
    // Frame threading holds frames back; slice threading doesn't.
    set(&dec, "thread-type", "slice");
    set(&dec, "max-display-delay", "0");
    Ok(())
}

pub fn client_audio() -> String {
    format!(
        "appsrc name=src is-live=true format=time \
         caps=audio/x-opus,channel-mapping-family=0,channels=2,rate=48000 \
         ! opusdec plc=true ! audioconvert ! audioresample ! volume name=vol ! {} name=sink",
        audio_sink()
    )
}

pub fn configure_client_audio(pipe: &Pipe, profile: Profile) -> Result<()> {
    let sink = pipe.get("sink")?;
    set(&sink, "sync", &(profile.playout_delay_ms() > 0).to_string());
    set(&sink, "buffer-time", "40000");
    set(&sink, "latency-time", "10000");
    set(&sink, "low-latency", "true");
    Ok(())
}

pub fn set(el: &gst::Element, prop: &str, value: &str) {
    let Some(spec) = el.find_property(prop) else {
        log::debug!("{} has no property {prop}", el.name());
        return;
    };
    // Drivers can expose different enum values for the same property.
    match gst::glib::Value::deserialize(value, spec.value_type()) {
        Ok(value) => el.set_property(prop, value),
        Err(_) => log::debug!("{} does not support {prop}={value}", el.name()),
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
    fn direct_lan_encoder_targets_45_mbit_per_second() {
        for profile in [Profile::Work, Profile::Game, Profile::Video] {
            assert_eq!(
                super::EncoderSettings::new(profile, true).bitrate_kbps,
                45_000
            );
            assert_eq!(
                super::EncoderSettings::new(profile, false).bitrate_kbps,
                profile.bitrate_kbps()
            );
        }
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
}

#[cfg(test)]
mod latency; // [DEBUG-g4me]
