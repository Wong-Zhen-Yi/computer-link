//! Cross-platform, input-transparent stats HUD overlay (`Ctrl+Alt+S`).
//!
//! Renders live streaming throughput, RTT, tail latency (`p95`/`max`), stage
//! breakdown, and drop counters in the top-right corner of the viewer window
//! across Linux X11, Windows Win32, and macOS AppKit, including fullscreen
//! `Game` sessions where pillarbox sidebars are absent.

use winit::dpi::PhysicalSize;
use winit::window::Window;

use super::fullscreen_bar::{OverlaySurface, Rect};
use crate::performance::Sample;

const MARGIN_LOGICAL: f64 = 12.0;
const PAD_X_LOGICAL: f64 = 10.0;
const PAD_Y_LOGICAL: f64 = 8.0;
const CORNER_RADIUS_LOGICAL: f64 = 8.0;

/// Formats a `Sample` into compact uppercase lines for the 5x7 HUD font.
pub(super) fn format_lines(sample: &Sample) -> Vec<String> {
    let fallback = crate::performance::TelemetryDetails::default();
    let d = sample.details.as_deref().unwrap_or(&fallback);
    let mut lines = Vec::new();

    if let Some(min_rtt) = d.path.min_rtt_ms {
        lines.push(format!(
            "{:.0} FPS  {:.1} MBIT/S  RTT {:.1} (MIN {:.1}) MS",
            sample.received_fps, sample.video_mbit_per_sec, sample.rtt_ms, min_rtt
        ));
    } else {
        lines.push(format!(
            "{:.0} FPS  {:.1} MBIT/S  RTT {:.1} MS",
            sample.received_fps, sample.video_mbit_per_sec, sample.rtt_ms
        ));
    }

    if d.stalled {
        lines.push("STALLED (NO VIDEO FRAMES)".into());
    } else if let Some(p95) = d.frame_jitter_p95_ms {
        lines.push(format!(
            "JITTER {:.1} / P95 {:.1} / MAX {:.1} MS",
            sample.frame_jitter_avg_ms, p95, sample.frame_jitter_max_ms
        ));
    } else {
        lines.push(format!(
            "JITTER {:.1} / MAX {:.1} MS",
            sample.frame_jitter_avg_ms, sample.frame_jitter_max_ms
        ));
    }

    let s = &sample.stages;
    let mut host_parts = Vec::new();
    if let Some(enc) = s.encode_ms {
        if let Some(p95) = d.encode_p95_ms {
            host_parts.push(format!("ENC {enc:.1}/P95 {p95:.1}"));
        } else {
            host_parts.push(format!("ENC {enc:.1}"));
        }
    }
    if let Some(q) = s.host_queue_ms {
        host_parts.push(format!("Q {q:.1}"));
    }
    if !host_parts.is_empty() {
        lines.push(format!("{} MS", host_parts.join("  ")));
    }

    let mut net_parts = Vec::new();
    if let Some(xfer) = s.transfer_avg_ms {
        if let Some(p95) = d.transfer_p95_ms {
            net_parts.push(format!("XFER {xfer:.1}/P95 {p95:.1}"));
        } else {
            net_parts.push(format!("XFER {xfer:.1}"));
        }
    }
    if let Some(dec) = s.decode_avg_ms {
        if let Some(p95) = d.decode_p95_ms {
            net_parts.push(format!("DEC {dec:.1}/P95 {p95:.1}"));
        } else {
            net_parts.push(format!("DEC {dec:.1}"));
        }
    }
    if let Some(reord) = d.reorder_max_ms
        && reord >= 0.05
    {
        net_parts.push(format!("REORD MAX {reord:.1}"));
    }
    if !net_parts.is_empty() {
        lines.push(format!("{} MS", net_parts.join("  ")));
    }

    let mut issues = Vec::new();
    if d.drops.any() {
        let total = d.drops.cancelled
            + d.drops.reorder_timeouts
            + d.drops.keyframe_jumps
            + d.drops.receiver_skips
            + d.drops.backlog_skips
            + d.drops.decode_drops;
        issues.push(format!("DROPS {total}"));
    }
    if d.audio.any() {
        issues.push(format!(
            "AUD PLC {} TRIM {}",
            d.audio.plc_frames, d.audio.burst_trims
        ));
    }
    if d.path.lost_packets > 0 {
        issues.push(format!(
            "LOSS {}/{}",
            d.path.lost_packets, d.path.sent_packets
        ));
    }
    if !issues.is_empty() {
        lines.push(issues.join("  "));
    }

    lines
}

/// Computes the top-right HUD rectangle in physical pixels, or `None` if the
/// window is too small to fit the panel cleanly.
pub(super) fn hud_rect(
    window_size: PhysicalSize<u32>,
    scale_factor: f64,
    lines: &[String],
) -> Option<Rect> {
    if lines.is_empty() || window_size.width == 0 || window_size.height == 0 {
        return None;
    }
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let glyph_scale = (scale * 1.5).round().max(1.0) as u32;
    let char_w = 6 * glyph_scale;
    let line_h = 10 * glyph_scale;
    let pad_x = (PAD_X_LOGICAL * scale).round().max(6.0) as u32;
    let pad_y = (PAD_Y_LOGICAL * scale).round().max(6.0) as u32;
    let margin = (MARGIN_LOGICAL * scale).round().max(6.0) as u32;

    let max_chars = lines.iter().map(String::len).max().unwrap_or(0) as u32;
    let width = max_chars * char_w + pad_x * 2;
    let height = (lines.len() as u32) * line_h + pad_y * 2;

    if window_size.width < width.saturating_add(margin * 2)
        || window_size.height < height.saturating_add(margin * 2)
    {
        return None;
    }
    Some(Rect {
        x: (window_size.width - width - margin) as i32,
        y: margin as i32,
        width,
        height,
    })
}

/// Renders an anti-aliased rounded rectangle with border into a straight RGBA buffer.
pub(super) fn render_rounded_rect_rgba(
    w: usize,
    h: usize,
    radius: f32,
    border_w: f32,
    bg: [f32; 4],
    border: [f32; 4],
) -> Vec<u8> {
    let mut buf = vec![0u8; w * h * 4];
    let hw = w as f32 * 0.5;
    let hh = h as f32 * 0.5;
    for py in 0..h {
        let dy = (py as f32 + 0.5 - hh).abs() - (hh - radius - 0.5);
        for px in 0..w {
            let dx = (px as f32 + 0.5 - hw).abs() - (hw - radius - 0.5);
            let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let border_cov = ((dist + border_w).clamp(0.0, 1.0)) * cov;
            let mut color = bg;
            color[3] *= cov;
            if border_cov > 0.0 {
                let ba = (border[3] / 255.0) * border_cov;
                color[0] = color[0] * (1.0 - ba) + border[0] * ba;
                color[1] = color[1] * (1.0 - ba) + border[1] * ba;
                color[2] = color[2] * (1.0 - ba) + border[2] * ba;
                color[3] = (color[3] + (255.0 - color[3]) * ba).min(255.0);
            }
            let idx = (py * w + px) * 4;
            buf[idx] = color[0].round().clamp(0.0, 255.0) as u8;
            buf[idx + 1] = color[1].round().clamp(0.0, 255.0) as u8;
            buf[idx + 2] = color[2].round().clamp(0.0, 255.0) as u8;
            buf[idx + 3] = color[3].round().clamp(0.0, 255.0) as u8;
        }
    }
    buf
}

/// Renders the stats HUD panel into a straight RGBA buffer of `rect.width x rect.height`.
pub(super) fn render_hud_rgba(rect: Rect, scale_factor: f64, lines: &[String]) -> Vec<u8> {
    use std::cell::RefCell;

    let w = rect.width as usize;
    let h = rect.height as usize;
    if w == 0 || h == 0 {
        return Vec::new();
    }

    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    type HudBgCache = Option<((usize, usize, u64), Vec<u8>)>;
    let key = (w, h, scale.to_bits());
    thread_local! {
        static BG_CACHE: RefCell<HudBgCache> = const { RefCell::new(None) };
    }
    let mut buf = BG_CACHE.with(|cache| {
        let mut slot = cache.borrow_mut();
        if let Some((cached_key, cached_buf)) = slot.as_ref()
            && *cached_key == key
        {
            return cached_buf.clone();
        }
        let hh = h as f32 * 0.5;
        let radius = ((CORNER_RADIUS_LOGICAL * scale) as f32).min(hh - 0.5);
        let border_w = (scale as f32).clamp(1.0, 2.0);
        let bg_buf = render_rounded_rect_rgba(
            w,
            h,
            radius,
            border_w,
            [15.0, 20.0, 28.0, 218.0],
            [255.0, 255.0, 255.0, 56.0],
        );
        *slot = Some((key, bg_buf.clone()));
        bg_buf
    });

    let glyph_scale = (scale * 1.5).round().max(1.0) as usize;
    let char_w = 6 * glyph_scale;
    let line_h = 10 * glyph_scale;
    let pad_x = (PAD_X_LOGICAL * scale).round().max(6.0) as usize;
    let pad_y = (PAD_Y_LOGICAL * scale).round().max(6.0) as usize;

    for (row_idx, line) in lines.iter().enumerate() {
        let fg = if line == "MIC ON" {
            [255, 146, 146, 255]
        } else if row_idx == 0 {
            [240u8, 248, 255, 255]
        } else if line.starts_with("STALLED")
            || line.starts_with("DROPS")
            || line.starts_with("LOSS")
        {
            [252u8, 165, 165, 255]
        } else {
            [203u8, 213, 225, 255]
        };
        let y0 = pad_y + row_idx * line_h + glyph_scale;
        for (col_idx, ch) in line.chars().enumerate() {
            let x0 = pad_x + col_idx * char_w;
            draw_glyph(&mut buf, w, h, x0, y0, glyph_scale, ch, fg);
        }
    }

    buf
}

#[allow(clippy::too_many_arguments)]
fn draw_glyph(
    buf: &mut [u8],
    w: usize,
    h: usize,
    x0: usize,
    y0: usize,
    scale: usize,
    ch: char,
    fg: [u8; 4],
) {
    let rows = glyph_5x7(ch.to_ascii_uppercase());
    for (row, &bits) in rows.iter().enumerate() {
        for col in 0..5 {
            if (bits >> (4 - col)) & 1 != 0 {
                for sy in 0..scale {
                    for sx in 0..scale {
                        let x = x0 + col * scale + sx;
                        let y = y0 + row * scale + sy;
                        if x < w && y < h {
                            let idx = (y * w + x) * 4;
                            buf[idx] = fg[0];
                            buf[idx + 1] = fg[1];
                            buf[idx + 2] = fg[2];
                            buf[idx + 3] = fg[3];
                        }
                    }
                }
            }
        }
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'D' => [
            0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        '.' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100,
        ],
        '/' => [
            0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000,
        ],
        '(' => [
            0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010,
        ],
        ')' => [
            0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000,
        ],
        '-' => [
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        ':' => [
            0b00000, 0b00100, 0b00100, 0b00000, 0b00100, 0b00100, 0b00000,
        ],
        '%' => [
            0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011,
        ],
        _ => [0; 7],
    }
}

/// Manages the cross-platform toggleable stats HUD overlay.
pub(super) struct StatsHud {
    enabled: bool,
    mic_live: bool,
    window_size: PhysicalSize<u32>,
    scale_factor: f64,
    sample: Option<Sample>,
    surface: Option<OverlaySurface>,
}

impl StatsHud {
    pub(super) fn new() -> Self {
        Self {
            enabled: false,
            mic_live: false,
            window_size: PhysicalSize::new(0, 0),
            scale_factor: 1.0,
            sample: None,
            surface: None,
        }
    }

    pub(super) fn attach(&mut self, window: &Window) {
        self.window_size = window.inner_size();
        self.scale_factor = window.scale_factor();
        if self.surface.is_none() {
            match OverlaySurface::new(window) {
                Ok(surface) => self.surface = Some(surface),
                Err(e) => log::debug!("stats HUD overlay unavailable: {e:#}"),
            }
        }
        self.sync();
    }

    pub(super) fn detach(&mut self) {
        self.surface = None;
    }

    pub(super) fn toggle(&mut self) -> bool {
        self.enabled = !self.enabled;
        self.sync();
        self.enabled
    }

    #[cfg(target_os = "linux")]
    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn set_layout(&mut self, window: &Window) {
        self.window_size = window.inner_size();
        self.scale_factor = window.scale_factor();
        self.sync();
    }

    pub(super) fn update_sample(&mut self, sample: Sample) {
        self.sample = Some(sample);
        self.sync();
    }

    /// Keep a live microphone visible in fullscreen even with stats hidden.
    pub(super) fn set_mic_live(&mut self, live: bool) {
        if self.mic_live != live {
            self.mic_live = live;
            self.sync();
        }
    }

    pub(super) fn raise(&mut self) {
        if (self.enabled || self.mic_live)
            && let Some(surface) = self.surface.as_mut()
            && let Err(e) = surface.raise()
        {
            log::debug!("could not raise stats HUD overlay: {e:#}");
        }
    }

    fn sync(&mut self) {
        let Some(surface) = self.surface.as_mut() else {
            return;
        };
        if !self.enabled && !self.mic_live {
            if let Err(e) = surface.hide() {
                log::debug!("could not hide stats HUD overlay: {e:#}");
            }
            return;
        }
        let mut lines = match (self.enabled, self.sample.as_ref()) {
            (true, Some(sample)) => format_lines(sample),
            (true, None) => vec!["STATS HUD (WAITING FOR SAMPLE)".into()],
            (false, _) => vec![],
        };
        if self.mic_live {
            lines.insert(0, "MIC ON".into());
            if hud_rect(self.window_size, self.scale_factor, &lines).is_none() {
                lines.truncate(1);
            }
        }
        let Some(rect) = hud_rect(self.window_size, self.scale_factor, &lines) else {
            let _ = surface.hide();
            return;
        };
        let rgba = render_hud_rgba(rect, self.scale_factor, &lines);
        if let Err(e) = surface.show(rect, &rgba, self.scale_factor) {
            log::debug!("could not paint stats HUD overlay: {e:#}");
            self.surface = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::performance::{
        AudioTelemetry, PathTelemetry, Stages, TelemetryDetails, ViewerDrops,
    };

    fn rich_sample() -> Sample {
        Sample {
            received_fps: 60.0,
            video_mbit_per_sec: 28.4,
            rtt_ms: 9.2,
            frame_jitter_avg_ms: 0.8,
            frame_jitter_max_ms: 4.1,
            stages: Stages {
                encode_ms: Some(3.2),
                host_queue_ms: Some(0.4),
                transfer_avg_ms: Some(1.1),
                transfer_max_ms: Some(3.9),
                decode_avg_ms: Some(1.5),
                decode_max_ms: Some(2.4),
            },
            details: Some(Box::new(TelemetryDetails {
                frame_jitter_p95_ms: Some(2.1),
                encode_p95_ms: Some(4.5),
                transfer_p95_ms: Some(2.6),
                decode_p95_ms: Some(2.0),
                reorder_max_ms: Some(6.4),
                drops: ViewerDrops {
                    cancelled: 1,
                    ..ViewerDrops::NONE
                },
                audio: AudioTelemetry {
                    plc_frames: 2,
                    burst_trims: 0,
                },
                path: PathTelemetry {
                    min_rtt_ms: Some(6.0),
                    cwnd_kb: Some(128.0),
                    lost_packets: 3,
                    sent_packets: 400,
                    congestion_events: 1,
                },
                ..Default::default()
            })),
        }
    }

    #[test]
    fn formats_compact_hud_lines_with_tails_and_drops() {
        let lines = format_lines(&rich_sample());
        assert_eq!(lines[0], "60 FPS  28.4 MBIT/S  RTT 9.2 (MIN 6.0) MS");
        assert_eq!(lines[1], "JITTER 0.8 / P95 2.1 / MAX 4.1 MS");
        assert_eq!(lines[2], "ENC 3.2/P95 4.5  Q 0.4 MS");
        assert_eq!(
            lines[3],
            "XFER 1.1/P95 2.6  DEC 1.5/P95 2.0  REORD MAX 6.4 MS"
        );
        assert_eq!(lines[4], "DROPS 1  AUD PLC 2 TRIM 0  LOSS 3/400");
    }

    #[test]
    fn hud_rect_positions_top_right_and_hides_in_tiny_windows() {
        let lines = format_lines(&rich_sample());
        let rect = hud_rect(PhysicalSize::new(1920, 1080), 1.0, &lines).unwrap();
        assert!(rect.x > 1000);
        assert_eq!(rect.y, 12);
        assert!(hud_rect(PhysicalSize::new(120, 80), 1.0, &lines).is_none());
    }

    #[test]
    fn render_hud_rgba_produces_visible_text_and_background_pixels() {
        let lines = format_lines(&rich_sample());
        let rect = hud_rect(PhysicalSize::new(1920, 1080), 1.0, &lines).unwrap();
        let rgba = render_hud_rgba(rect, 1.0, &lines);
        assert_eq!(rgba.len(), (rect.width * rect.height * 4) as usize);
        let bright_text = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] > 200 && px[1] > 200 && px[2] > 200 && px[3] == 255)
            .count();
        assert!(bright_text > 100, "expected visible HUD text pixels");
    }
}
