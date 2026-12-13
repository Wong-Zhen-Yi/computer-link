//! An input-transparent label in the Linux viewer's black bars.

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video::{VideoInfo, VideoRectangle, calculate_display_ratio, center_video_rectangle};
use winit::dpi::PhysicalSize;
use x11rb::connection::Connection;
use x11rb::protocol::shape::SK;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, CreateGCAux,
    CreateWindowAux, Rectangle, StackMode, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::performance::Sample;

const PADDING: i32 = 4;

pub(super) struct StatsBorder {
    conn: RustConnection,
    window: u32,
    depth: u8,
    text_gc: u32,
    fill_gc: u32,
    char_width: i32,
    ascent: i16,
    line_height: i32,
    sink_pad: gst::Pad,
    sample: Option<Sample>,
    visible: bool,
}

impl StatsBorder {
    pub(super) fn new(
        parent: u32,
        sink: &gst::Element,
        caps_changed: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        let sink_pad = sink.static_pad("sink").context("video sink pad missing")?;
        let (conn, _) = x11rb::connect(None)?;
        conn.xfixes_query_version(4, 0)?.reply()?;
        let root = conn.get_geometry(parent)?.reply()?.root;
        let screen = conn
            .setup()
            .roots
            .iter()
            .find(|s| s.root == root)
            .context("viewer window has no X11 screen")?;
        let depth = screen.root_depth;
        let window = conn.generate_id()?;
        conn.create_window(
            depth,
            window,
            parent,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new().colormap(screen.default_colormap),
        )?
        .check()?;

        // Let mouse motion, clicks, and the remote cursor pass through.
        let region = conn.generate_id()?;
        conn.xfixes_create_region(region, &[])?.check()?;
        conn.xfixes_set_window_shape_region(window, SK::INPUT, 0, 0, region)?
            .check()?;
        conn.xfixes_destroy_region(region)?;

        let font = conn.generate_id()?;
        conn.open_font(font, b"fixed")?.check()?;
        let metrics = conn.query_font(font)?.reply()?;
        let text_gc = conn.generate_id()?;
        conn.create_gc(
            text_gc,
            window,
            &CreateGCAux::new()
                .foreground(screen.white_pixel)
                .background(screen.black_pixel)
                .font(font),
        )?
        .check()?;
        conn.close_font(font)?;
        let fill_gc = conn.generate_id()?;
        conn.create_gc(
            fill_gc,
            window,
            &CreateGCAux::new().foreground(screen.black_pixel),
        )?
        .check()?;

        sink_pad.connect_notify(Some("caps"), move |_, _| caps_changed());
        Ok(Self {
            conn,
            window,
            depth,
            text_gc,
            fill_gc,
            sink_pad,
            sample: None,
            visible: false,
            char_width: metrics.max_bounds.character_width.into(),
            ascent: metrics.font_ascent,
            line_height: i32::from(metrics.font_ascent) + i32::from(metrics.font_descent),
        })
    }

    pub(super) fn update(&mut self, size: PhysicalSize<u32>, sample: Option<Sample>) -> Result<()> {
        if let Some(sample) = sample {
            self.sample = Some(sample);
        }
        let Some((sample, caps)) = self.sample.as_ref().zip(self.sink_pad.current_caps()) else {
            return self.hide();
        };
        let Ok(info) = VideoInfo::from_caps(&caps) else {
            return self.hide();
        };
        let (width, height) = (i32::try_from(size.width)?, i32::try_from(size.height)?);
        if width == 0 || height == 0 {
            return self.hide();
        }
        let Some(ratio) = calculate_display_ratio(
            info.width(),
            info.height(),
            info.par(),
            gst::Fraction::new(1, 1),
        ) else {
            return self.hide();
        };
        let video = center_video_rectangle(
            &VideoRectangle::new(0, 0, ratio.numer(), ratio.denom()),
            &VideoRectangle::new(0, 0, width, height),
            true,
        );

        let mut metrics = vec![
            format!("{:.0} fps", sample.received_fps),
            format!("{:.1} Mbit/s", sample.video_mbit_per_sec),
            format!("RTT {:.1} ms", sample.rtt_ms),
        ];
        let stages = sample.stages;
        for (name, ms) in [
            ("encode", stages.encode_ms),
            ("host queue", stages.host_queue_ms),
            ("transfer", stages.transfer_avg_ms),
            ("decode", stages.decode_avg_ms),
        ] {
            if let Some(ms) = ms {
                metrics.push(format!("{name} {ms:.1} ms"));
            }
        }
        let label = (
            metrics
                .iter()
                .map(|text| text.len() as i32 * self.char_width)
                .max()
                .unwrap()
                + 2 * PADDING,
            self.line_height * metrics.len() as i32 + 2 * PADDING,
        );
        let Some((x, y)) = placement(&video, (width, height), label) else {
            return self.hide();
        };
        self.paint(x, y, label.0.try_into()?, label.1.try_into()?, &metrics)
    }

    fn paint(&mut self, x: i32, y: i32, width: u16, height: u16, lines: &[String]) -> Result<()> {
        // A background pixmap keeps the text visible across X11 expose events.
        let pixmap = self.conn.generate_id()?;
        self.conn
            .create_pixmap(self.depth, pixmap, self.window, width, height)?;
        self.conn.poly_fill_rectangle(
            pixmap,
            self.fill_gc,
            &[Rectangle {
                x: 0,
                y: 0,
                width,
                height,
            }],
        )?;
        for (i, line) in lines.iter().enumerate() {
            let baseline = PADDING + i32::from(self.ascent) + i as i32 * self.line_height;
            self.conn.image_text8(
                pixmap,
                self.text_gc,
                PADDING as i16,
                baseline.try_into()?,
                line.as_bytes(),
            )?;
        }
        self.conn.configure_window(
            self.window,
            &ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .width(u32::from(width))
                .height(u32::from(height))
                .stack_mode(StackMode::ABOVE),
        )?;
        self.conn.change_window_attributes(
            self.window,
            &ChangeWindowAttributesAux::new().background_pixmap(pixmap),
        )?;
        self.conn.free_pixmap(pixmap)?;
        self.conn.clear_area(false, self.window, 0, 0, 0, 0)?;
        if !self.visible {
            self.conn.map_window(self.window)?;
            self.visible = true;
        }
        self.conn.flush()?;
        Ok(())
    }

    pub(super) fn hide(&mut self) -> Result<()> {
        if self.visible {
            self.conn.unmap_window(self.window)?;
            self.conn.flush()?;
            self.visible = false;
        }
        Ok(())
    }
}

fn placement(video: &VideoRectangle, window: (i32, i32), label: (i32, i32)) -> Option<(i32, i32)> {
    let (width, height) = window;
    let (label_width, label_height) = label;
    let right = video.x + video.w;
    let bar_width = width - right;
    if bar_width < label_width + 2 * PADDING || height < label_height {
        return None;
    }
    Some((
        right + (bar_width - label_width) / 2,
        (height - label_height) / 2,
    ))
}

#[cfg(test)]
mod tests {
    use gstreamer_video::VideoRectangle;

    use super::placement;

    #[test]
    fn initial_window_leaves_space_for_the_right_stats_border() {
        use winit::dpi::PhysicalSize;

        let size = crate::client::initial_window_size(
            PhysicalSize::new(1920, 1080),
            PhysicalSize::new(1920, 1080),
            crate::client::MIN_WINDOW_SIZE.to_physical(1.0),
        );
        let video_width = size.height * 16 / 9;
        let video = VideoRectangle::new(
            ((size.width.saturating_sub(video_width)) / 2) as i32,
            0,
            video_width as i32,
            size.height as i32,
        );
        assert!(placement(&video, (size.width as i32, size.height as i32), (80, 52)).is_some());
        assert!(size.width <= 1728);
    }

    #[test]
    fn stacks_stats_in_the_right_bar_only() {
        let wide_video = VideoRectangle::new(0, 75, 800, 450);
        assert_eq!(placement(&wide_video, (800, 600), (100, 52)), None);

        let tall_video = VideoRectangle::new(175, 0, 450, 600);
        assert_eq!(
            placement(&tall_video, (800, 600), (100, 52)),
            Some((662, 274))
        );
    }

    #[test]
    fn hides_stats_when_the_video_leaves_no_usable_bar() {
        let video = VideoRectangle::new(10, 0, 800, 450);
        assert_eq!(placement(&video, (820, 450), (100, 52)), None);
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires X11 and GStreamer's GL video sink"]
fn renders_stats_in_x11_video_bars_and_passes_pointer_input_through() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use gstreamer_video::prelude::*;
    use x11rb::protocol::xproto::{ImageFormat, MapState};

    crate::media::init()?;
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let parent = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        parent,
        root,
        0,
        0,
        800,
        600,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new(),
    )?
    .check()?;
    conn.map_window(parent)?.check()?;

    let mut pipe = crate::media::Pipe::parse(
        "videotestsrc is-live=true pattern=white ! video/x-raw,width=320,height=180 ! glimagesink name=sink handle-events=false",
    )?;
    let sink = pipe.get("sink")?;
    let negotiated = Arc::new(AtomicBool::new(false));
    let caps_changed = negotiated.clone();
    let mut border = StatsBorder::new(parent, &sink, move || {
        caps_changed.store(true, Ordering::Relaxed);
    })?;
    let overlay = sink
        .dynamic_cast::<gstreamer_video::VideoOverlay>()
        .unwrap();
    // The pipeline is dropped before the connection owning its parent window.
    unsafe { overlay.set_window_handle(parent as usize) };
    pipe.start("test video", |err| eprintln!("{err}"))?;
    pipe.pipeline.state(gst::ClockTime::from_seconds(5)).0?;
    assert!(negotiated.load(Ordering::Relaxed));
    let sample = Sample {
        received_fps: 60.0,
        video_mbit_per_sec: 12.4,
        rtt_ms: 14.0,
        frame_jitter_avg_ms: 1.0,
        frame_jitter_max_ms: 4.0,
        stages: crate::performance::Stages::NONE,
        details: None,
    };

    for (width, height) in [(1100, 450), (800, 600), (800, 450)] {
        conn.configure_window(
            parent,
            &ConfigureWindowAux::new().width(width).height(height),
        )?
        .check()?;
        border.update(PhysicalSize::new(width, height), Some(sample.clone()))?;
        let attributes = border.conn.get_window_attributes(border.window)?.reply()?;
        if width == 800 {
            assert_eq!(attributes.map_state, MapState::UNMAPPED);
            continue;
        }
        assert_eq!(attributes.map_state, MapState::VIEWABLE);
        let geometry = border.conn.get_geometry(border.window)?.reply()?;
        assert!(geometry.x >= 950);
        assert!(i32::from(geometry.x) + i32::from(geometry.width) <= 1100);
        assert_eq!(
            i32::from(geometry.height),
            3 * border.line_height + 2 * PADDING
        );

        let image = border
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                root,
                geometry.x,
                geometry.y,
                geometry.width,
                geometry.height,
                u32::MAX,
            )?
            .reply()?;
        assert!(image.data.contains(&255), "stats text should be visible");
        assert!(image.data.contains(&0), "stats background should be black");

        conn.warp_pointer(
            x11rb::NONE,
            parent,
            0,
            0,
            0,
            0,
            geometry.x + 5,
            geometry.y + 5,
        )?
        .check()?;
        assert_ne!(conn.query_pointer(parent)?.reply()?.child, border.window);
    }
    Ok(())
}
