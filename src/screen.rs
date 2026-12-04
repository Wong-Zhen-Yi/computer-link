//! X11 screen capture that never grabs the X server.
//!
//! GStreamer's `ximagesrc` wraps every frame in `XGrabServer`, which stops
//! every other X client (the game, the compositor, Computer Link's own input
//! injection) for as long as each copy takes. With a game running on an
//! NVIDIA X server that halved the game's frame rate and left the screen
//! redrawing at 20-30 fps while the session still reported 60. `clxshmsrc`
//! copies the root window through MIT-SHM without a grab instead. It keeps
//! `ximagesrc`'s interface: a `show-pointer` property and its frame rate set by
//! a caps filter after it.

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;
use gstreamer_base as gst_base;

/// Makes `clxshmsrc` available to pipelines. Safe to call more than once.
pub fn register() -> Result<(), glib::BoolError> {
    gst::Element::register(None, "clxshmsrc", gst::Rank::NONE, ScreenSrc::static_type())
}

glib::wrapper! {
    pub struct ScreenSrc(ObjectSubclass<imp::ScreenSrc>)
        @extends gst_base::PushSrc, gst_base::BaseSrc, gst::Element, gst::Object;
}

mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{LazyLock, Mutex};

    use gst_base::prelude::*;
    use gst_base::subclass::base_src::CreateSuccess;
    use gst_base::subclass::prelude::*;
    use x11rb::connection::Connection;
    use x11rb::protocol::shm::ConnectionExt as _;
    use x11rb::protocol::xfixes::ConnectionExt as _;
    use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder};
    use x11rb::rust_connection::RustConnection;

    use super::*;

    pub struct ScreenSrc {
        show_pointer: AtomicBool,
        x11: Mutex<Option<X11>>,
        timing: Mutex<Timing>,
        wait: Mutex<Wait>,
    }

    impl Default for ScreenSrc {
        fn default() -> Self {
            Self {
                show_pointer: AtomicBool::new(true),
                x11: Mutex::new(None),
                timing: Mutex::new(Timing::default()),
                wait: Mutex::new(Wait::default()),
            }
        }
    }

    #[derive(Default)]
    struct Timing {
        /// Frames per second as a fraction, once negotiated.
        fps: Option<gst::Fraction>,
        /// The last frame captured, counted from the start of running time.
        last: Option<u64>,
        pool: Option<gst::BufferPool>,
    }

    /// The pending wait for the next frame's time, so `unlock` can cut it short.
    #[derive(Default)]
    struct Wait {
        id: Option<gst::SingleShotClockId>,
        flushing: bool,
    }

    /// The X connection and the shared memory the screen is copied into.
    struct X11 {
        conn: RustConnection,
        root: u32,
        width: u16,
        height: u16,
        shm: Option<Shm>,
    }

    /// A System V shared memory segment attached to this process and the X server.
    struct Shm {
        seg: u32,
        addr: *mut u8,
        len: usize,
    }

    // SAFETY: the mapping belongs to this struct alone and is only read while
    // the `X11` mutex is held.
    unsafe impl Send for Shm {}

    impl X11 {
        fn open() -> anyhow::Result<Self> {
            use anyhow::{Context, bail};
            let (conn, screen) = x11rb::connect(None).context("cannot open the X display")?;
            conn.shm_query_version()?
                .reply()
                .context("the X server has no MIT-SHM extension")?;
            let setup = conn.setup();
            let screen = &setup.roots[screen];
            let visual = screen
                .allowed_depths
                .iter()
                .flat_map(|d| &d.visuals)
                .find(|v| v.visual_id == screen.root_visual)
                .context("the screen's visual is missing")?;
            let bpp = setup
                .pixmap_formats
                .iter()
                .find(|f| f.depth == screen.root_depth)
                .map(|f| f.bits_per_pixel);
            if bpp != Some(32)
                || setup.image_byte_order != ImageOrder::LSB_FIRST
                || (visual.red_mask, visual.green_mask, visual.blue_mask)
                    != (0xFF_0000, 0xFF00, 0xFF)
            {
                bail!("the screen's pixel format isn't 32-bit BGRx");
            }
            let root = screen.root;
            let mut x11 = Self {
                conn,
                root,
                width: 0,
                height: 0,
                shm: None,
            };
            x11.resize()?;
            Ok(x11)
        }

        /// Follows the screen's size, attaching shared memory to match.
        /// Returns whether it changed.
        fn resize(&mut self) -> anyhow::Result<bool> {
            let geometry = self.conn.get_geometry(self.root)?.reply()?;
            if (geometry.width, geometry.height) == (self.width, self.height) && self.shm.is_some()
            {
                return Ok(false);
            }
            self.detach();
            let len = geometry.width as usize * geometry.height as usize * 4;
            // SAFETY: plain System V calls; the segment is marked for removal
            // once both sides have attached, so it can't outlive the process.
            unsafe {
                let id = libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600);
                if id < 0 {
                    anyhow::bail!("could not allocate {len} bytes of shared memory");
                }
                let addr = libc::shmat(id, std::ptr::null(), 0);
                let seg = self.conn.generate_id()?;
                let attached = self
                    .conn
                    .shm_attach(seg, id as u32, false)
                    .map_err(anyhow::Error::from)
                    .and_then(|c| c.check().map_err(anyhow::Error::from));
                libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut());
                if addr as isize == -1 {
                    anyhow::bail!("could not map shared memory");
                }
                if let Err(e) = attached {
                    libc::shmdt(addr);
                    return Err(e.context("the X server could not attach shared memory"));
                }
                self.shm = Some(Shm {
                    seg,
                    addr: addr.cast(),
                    len,
                });
            }
            self.width = geometry.width;
            self.height = geometry.height;
            Ok(true)
        }

        fn detach(&mut self) {
            if let Some(shm) = self.shm.take() {
                let _ = self.conn.shm_detach(shm.seg).map(|c| c.ignore_error());
                // SAFETY: mapped by `resize` and no longer referenced.
                unsafe { libc::shmdt(shm.addr.cast()) };
            }
        }

        /// Copies the screen into `out`, with the pointer drawn on when asked.
        fn capture(&self, out: &mut [u8], pointer: bool) -> anyhow::Result<()> {
            let shm = self.shm.as_ref().expect("attached by resize");
            self.conn
                .shm_get_image(
                    self.root,
                    0,
                    0,
                    self.width,
                    self.height,
                    !0,
                    ImageFormat::Z_PIXMAP.into(),
                    shm.seg,
                    0,
                )?
                .reply()?;
            // SAFETY: the X server finished writing before it replied.
            let screen = unsafe { std::slice::from_raw_parts(shm.addr, shm.len) };
            let len = out.len().min(shm.len);
            out[..len].copy_from_slice(&screen[..len]);
            if pointer && let Ok(image) = self.conn.xfixes_get_cursor_image()?.reply() {
                draw_pointer(
                    out,
                    self.width as usize * 4,
                    self.width.into(),
                    self.height.into(),
                    &Pointer {
                        left: image.x as i32 - image.xhot as i32,
                        top: image.y as i32 - image.yhot as i32,
                        width: image.width.into(),
                        height: image.height.into(),
                        argb: &image.cursor_image,
                    },
                );
            }
            Ok(())
        }
    }

    impl Drop for X11 {
        fn drop(&mut self) {
            self.detach();
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ScreenSrc {
        const NAME: &'static str = "ComputerLinkScreenSrc";
        type Type = super::ScreenSrc;
        type ParentType = gst_base::PushSrc;
    }

    impl ObjectImpl for ScreenSrc {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPS: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
                vec![
                    glib::ParamSpecBoolean::builder("show-pointer")
                        .nick("Show pointer")
                        .blurb("Draw the pointer into the picture")
                        .default_value(true)
                        .mutable_playing()
                        .build(),
                ]
            });
            PROPS.as_ref()
        }

        fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
            if pspec.name() == "show-pointer" {
                let on = value.get().expect("type checked upstream");
                self.show_pointer.store(on, Ordering::Relaxed);
            }
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            match pspec.name() {
                "show-pointer" => self.show_pointer.load(Ordering::Relaxed).to_value(),
                _ => unimplemented!(),
            }
        }

        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();
            obj.set_live(true);
            obj.set_format(gst::Format::Time);
        }
    }

    impl GstObjectImpl for ScreenSrc {}

    impl ElementImpl for ScreenSrc {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static META: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
                gst::subclass::ElementMetadata::new(
                    "X11 screen capture without server grabs",
                    "Source/Video",
                    "Copies the X11 screen through MIT-SHM without grabbing the server",
                    "Computer Link",
                )
            });
            Some(&*META)
        }

        fn pad_templates() -> &'static [gst::PadTemplate] {
            static PADS: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
                vec![
                    gst::PadTemplate::new(
                        "src",
                        gst::PadDirection::Src,
                        gst::PadPresence::Always,
                        &any_size(),
                    )
                    .unwrap(),
                ]
            });
            PADS.as_ref()
        }
    }

    /// BGRx video of any size and frame rate.
    fn any_size() -> gst::Caps {
        gst::Caps::builder("video/x-raw")
            .field("format", "BGRx")
            .field("width", gst::IntRange::new(1, i32::MAX))
            .field("height", gst::IntRange::new(1, i32::MAX))
            .field(
                "framerate",
                gst::FractionRange::new(gst::Fraction::new(1, 1), gst::Fraction::new(1000, 1)),
            )
            .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
            .build()
    }

    impl ScreenSrc {
        fn fail(&self, what: &str, e: anyhow::Error) -> gst::FlowError {
            gst::element_imp_error!(self, gst::ResourceError::Read, ["{what}: {e:#}"]);
            gst::FlowError::Error
        }

        /// Waits for the next frame's time and returns its number and
        /// timestamp, skipping frames that are already late.
        fn next_frame(&self, fps: gst::Fraction) -> Result<(u64, gst::ClockTime), gst::FlowError> {
            let period = gst::ClockTime::SECOND
                .mul_div_floor(fps.denom() as u64, fps.numer() as u64)
                .unwrap_or(gst::ClockTime::SECOND)
                .max(gst::ClockTime::from_nseconds(1));
            let obj = self.obj();
            let (Some(clock), Some(base)) = (obj.clock(), obj.base_time()) else {
                return Ok((0, gst::ClockTime::ZERO));
            };
            let now = clock.time().saturating_sub(base);
            let due = now.nseconds() / period.nseconds();
            let last = self.timing.lock().unwrap().last;
            let frame = match last {
                Some(last) if due <= last => {
                    let frame = last + 1;
                    let id = clock.new_single_shot_id(base + period * frame);
                    {
                        let mut wait = self.wait.lock().unwrap();
                        if wait.flushing {
                            return Err(gst::FlowError::Flushing);
                        }
                        wait.id = Some(id.clone());
                    }
                    let (result, _) = id.wait();
                    self.wait.lock().unwrap().id = None;
                    if result == Err(gst::ClockError::Unscheduled) {
                        return Err(gst::FlowError::Flushing);
                    }
                    frame
                }
                _ => due,
            };
            self.timing.lock().unwrap().last = Some(frame);
            Ok((frame, period * frame))
        }

        fn pool(&self, caps: &gst::Caps, len: usize) -> Result<gst::BufferPool, glib::BoolError> {
            let pool = gst::BufferPool::new();
            let mut config = pool.config();
            config.set_params(Some(caps), len as u32, 2, 0);
            pool.set_config(config)?;
            pool.set_active(true)?;
            Ok(pool)
        }
    }

    impl BaseSrcImpl for ScreenSrc {
        fn start(&self) -> Result<(), gst::ErrorMessage> {
            let x11 = X11::open()
                .map_err(|e| gst::error_msg!(gst::ResourceError::OpenRead, ["{e:#}"]))?;
            *self.x11.lock().unwrap() = Some(x11);
            *self.timing.lock().unwrap() = Timing::default();
            Ok(())
        }

        fn stop(&self) -> Result<(), gst::ErrorMessage> {
            if let Some(pool) = self.timing.lock().unwrap().pool.take() {
                let _ = pool.set_active(false);
            }
            *self.x11.lock().unwrap() = None;
            Ok(())
        }

        fn caps(&self, filter: Option<&gst::Caps>) -> Option<gst::Caps> {
            let mut caps = any_size();
            if let Some(x11) = &*self.x11.lock().unwrap() {
                let caps = caps.make_mut();
                caps.set("width", x11.width as i32);
                caps.set("height", x11.height as i32);
            }
            Some(match filter {
                Some(filter) => filter.intersect_with_mode(&caps, gst::CapsIntersectMode::First),
                None => caps,
            })
        }

        fn fixate(&self, mut caps: gst::Caps) -> gst::Caps {
            caps.truncate();
            if let Some(s) = caps.make_mut().structure_mut(0) {
                s.fixate_field_nearest_fraction("framerate", gst::Fraction::new(60, 1));
            }
            self.parent_fixate(caps)
        }

        fn set_caps(&self, caps: &gst::Caps) -> Result<(), gst::LoggableError> {
            let s = caps
                .structure(0)
                .ok_or_else(|| gst::loggable_error!(gst::CAT_RUST, "empty caps"))?;
            let fps = s
                .get::<gst::Fraction>("framerate")
                .ok()
                .filter(|f| f.numer() > 0 && f.denom() > 0)
                .ok_or_else(|| gst::loggable_error!(gst::CAT_RUST, "no frame rate in {caps}"))?;
            let width = s.get::<i32>("width").unwrap_or(0).max(0) as usize;
            let height = s.get::<i32>("height").unwrap_or(0).max(0) as usize;
            let pool = self
                .pool(caps, width * height * 4)
                .map_err(|e| gst::loggable_error!(gst::CAT_RUST, "buffer pool: {e}"))?;
            let mut timing = self.timing.lock().unwrap();
            if let Some(old) = timing.pool.replace(pool) {
                let _ = old.set_active(false);
            }
            timing.fps = Some(fps);
            Ok(())
        }

        fn unlock(&self) -> Result<(), gst::ErrorMessage> {
            let mut wait = self.wait.lock().unwrap();
            wait.flushing = true;
            if let Some(id) = &wait.id {
                id.unschedule();
            }
            Ok(())
        }

        fn unlock_stop(&self) -> Result<(), gst::ErrorMessage> {
            self.wait.lock().unwrap().flushing = false;
            Ok(())
        }
    }

    impl PushSrcImpl for ScreenSrc {
        fn create(
            &self,
            _buffer: Option<&mut gst::BufferRef>,
        ) -> Result<CreateSuccess, gst::FlowError> {
            let fps = self
                .timing
                .lock()
                .unwrap()
                .fps
                .ok_or(gst::FlowError::NotNegotiated)?;
            let (_, pts) = self.next_frame(fps)?;
            let resized = {
                let mut x11 = self.x11.lock().unwrap();
                let x11 = x11.as_mut().ok_or(gst::FlowError::Flushing)?;
                x11.resize()
                    .map_err(|e| self.fail("following the screen size", e))?
            };
            if resized && !self.obj().negotiate() {
                return Err(gst::FlowError::NotNegotiated);
            }
            let pool = self
                .timing
                .lock()
                .unwrap()
                .pool
                .clone()
                .ok_or(gst::FlowError::NotNegotiated)?;
            let mut buffer = pool.acquire_buffer(None)?;
            {
                let buffer = buffer.get_mut().ok_or(gst::FlowError::Error)?;
                {
                    let mut map = buffer.map_writable().map_err(|_| gst::FlowError::Error)?;
                    let x11 = self.x11.lock().unwrap();
                    let x11 = x11.as_ref().ok_or(gst::FlowError::Flushing)?;
                    x11.capture(&mut map, self.show_pointer.load(Ordering::Relaxed))
                        .map_err(|e| self.fail("copying the screen", e))?;
                }
                buffer.set_pts(pts);
                buffer.set_duration(
                    gst::ClockTime::SECOND.mul_div_floor(fps.denom() as u64, fps.numer() as u64),
                );
            }
            Ok(CreateSuccess::NewBuffer(buffer))
        }
    }
}

/// A pointer image placed on the screen, in X11's premultiplied ARGB.
pub struct Pointer<'a> {
    /// The image's top-left corner on the screen, which may be off it.
    pub left: i32,
    pub top: i32,
    pub width: usize,
    pub height: usize,
    pub argb: &'a [u32],
}

/// Draws `pointer` over a BGRx `frame` of `width` x `height` pixels, `stride`
/// bytes per row, leaving out whatever falls off the screen.
pub fn draw_pointer(
    frame: &mut [u8],
    stride: usize,
    width: usize,
    height: usize,
    pointer: &Pointer,
) {
    // The part of the image that lands on the screen, in image coordinates.
    let x0 = (-pointer.left).max(0) as usize;
    let y0 = (-pointer.top).max(0) as usize;
    let x1 = (width as i64 - pointer.left as i64).clamp(0, pointer.width as i64) as usize;
    let y1 = (height as i64 - pointer.top as i64).clamp(0, pointer.height as i64) as usize;
    for y in y0..y1 {
        let row = (pointer.top + y as i32) as usize * stride;
        for x in x0..x1 {
            let Some(&argb) = pointer.argb.get(y * pointer.width + x) else {
                return;
            };
            let alpha = argb >> 24;
            if alpha == 0 {
                continue;
            }
            let i = row + (pointer.left + x as i32) as usize * 4;
            let Some(dst) = frame.get_mut(i..i + 3) else {
                return;
            };
            // Premultiplied: source plus what shows through.
            for (c, d) in dst.iter_mut().enumerate() {
                let s = (argb >> (8 * c)) & 0xFF;
                let under = (*d as u32 * (255 - alpha) + 127) / 255;
                *d = (s + under).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: u32 = 0xFFFF_0000;
    const HALF_WHITE: u32 = 0x8080_8080;
    const CLEAR: u32 = 0;
    const BLUE: u32 = 0xFF00_00FF;
    const IMAGE: [u32; 4] = [RED, HALF_WHITE, CLEAR, BLUE];

    /// A 4x3 BGRx frame of grey 100.
    fn grey() -> Vec<u8> {
        [100, 100, 100, 0].repeat(12)
    }

    fn pixel(frame: &[u8], x: usize, y: usize) -> [u8; 3] {
        let i = (y * 4 + x) * 4;
        [frame[i], frame[i + 1], frame[i + 2]]
    }

    fn at(left: i32, top: i32) -> Pointer<'static> {
        Pointer {
            left,
            top,
            width: 2,
            height: 2,
            argb: &IMAGE,
        }
    }

    #[test]
    fn pointer_is_blended_over_the_frame() {
        let mut frame = grey();
        draw_pointer(&mut frame, 16, 4, 3, &at(1, 0));
        assert_eq!(pixel(&frame, 1, 0), [0, 0, 255]);
        // 128 + 100 * 127 / 255, rounded.
        assert_eq!(pixel(&frame, 2, 0), [178, 178, 178]);
        assert_eq!(pixel(&frame, 1, 1), [100, 100, 100]);
        assert_eq!(pixel(&frame, 2, 1), [255, 0, 0]);
        assert_eq!(pixel(&frame, 0, 0), [100, 100, 100]);
        assert_eq!(pixel(&frame, 3, 2), [100, 100, 100]);
    }

    #[test]
    fn pointer_is_clipped_at_screen_edges() {
        let mut frame = grey();
        // Only the image's top-right pixel is on screen, at (0, 2).
        draw_pointer(&mut frame, 16, 4, 3, &at(-1, 2));
        let mut expected = grey();
        expected[(2 * 4) * 4..(2 * 4) * 4 + 3].copy_from_slice(&[178, 178, 178]);
        assert_eq!(frame, expected);
        // Wholly off screen.
        let mut frame = grey();
        draw_pointer(&mut frame, 16, 4, 3, &at(4, 0));
        draw_pointer(&mut frame, 16, 4, 3, &at(-2, -2));
        assert_eq!(frame, grey());
    }
}

#[cfg(test)]
mod xvfb {
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app::AppSink;
    use x11rb::connection::{Connection, RequestConnection};
    use x11rb::protocol::record::{self, ConnectionExt as _};

    const DISPLAY: &str = ":96";
    /// X11's core GrabServer request.
    const GRAB_SERVER: u8 = 36;

    struct Kill(Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Counts GrabServer requests from every client while it runs, using the
    /// RECORD extension.
    struct Grabs {
        control: x11rb::rust_connection::RustConnection,
        context: record::Context,
        thread: std::thread::JoinHandle<usize>,
    }

    impl Grabs {
        fn watch() -> Self {
            let (control, _) = x11rb::connect(Some(DISPLAY)).unwrap();
            let (data, _) = x11rb::connect(Some(DISPLAY)).unwrap();
            let context = control.generate_id().unwrap();
            let range = record::Range {
                core_requests: record::Range8 {
                    first: GRAB_SERVER,
                    last: GRAB_SERVER,
                },
                ..Default::default()
            };
            control
                .record_create_context(context, 0, &[record::CS::ALL_CLIENTS.into()], &[range])
                .unwrap()
                .check()
                .unwrap();
            control.flush().unwrap();
            let thread = std::thread::spawn(move || {
                data.record_enable_context(context)
                    .unwrap()
                    .filter_map(Result::ok)
                    // Category 1 is a request from a client.
                    .filter(|r| r.category == 1 && r.data.first() == Some(&GRAB_SERVER))
                    .count()
            });
            // Give the data connection time to start recording.
            std::thread::sleep(Duration::from_millis(200));
            Self {
                control,
                context,
                thread,
            }
        }

        fn stop(self) -> usize {
            self.control
                .record_disable_context(self.context)
                .unwrap()
                .check()
                .unwrap();
            self.thread.join().unwrap()
        }
    }

    #[test]
    #[ignore = "needs Xvfb"]
    fn captures_the_screen_without_grabbing_the_x_server() {
        let _xvfb = Kill(
            Command::new("Xvfb")
                .args([DISPLAY, "-screen", "0", "640x480x24", "-nolisten", "tcp"])
                .spawn()
                .expect("Xvfb is not installed"),
        );
        std::thread::sleep(Duration::from_millis(800));
        // SAFETY: this ignored test runs alone.
        unsafe { std::env::set_var("DISPLAY", DISPLAY) };
        crate::media::init().unwrap();
        assert!(
            x11rb::connect(None)
                .unwrap()
                .0
                .extension_information(record::X11_EXTENSION_NAME)
                .unwrap()
                .is_some(),
            "Xvfb has no RECORD extension"
        );

        let grabs = Grabs::watch();
        let pipe = crate::media::Pipe::parse(
            "clxshmsrc name=cap ! video/x-raw,framerate=30/1 ! appsink name=sink sync=false",
        )
        .unwrap();
        let sink: AppSink = pipe.get("sink").unwrap().downcast().unwrap();
        pipe.pipeline.set_state(gst::State::Playing).unwrap();
        let started = Instant::now();
        let mut frames = 0;
        let mut size = None;
        while started.elapsed() < Duration::from_secs(1) {
            let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(500)) else {
                continue;
            };
            let s = sample.caps().unwrap().structure(0).unwrap().to_owned();
            size = Some((
                s.get::<&str>("format").unwrap().to_string(),
                s.get::<i32>("width").unwrap(),
                s.get::<i32>("height").unwrap(),
            ));
            assert_eq!(sample.buffer().unwrap().size(), 640 * 480 * 4);
            frames += 1;
        }
        drop(pipe);

        assert_eq!(size, Some(("BGRx".to_string(), 640, 480)));
        assert!(
            (25..=31).contains(&frames),
            "{frames} frames in one second at 30 fps"
        );
        assert_eq!(grabs.stop(), 0, "the capture grabbed the X server");
    }
}
