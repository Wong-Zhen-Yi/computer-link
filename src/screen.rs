//! X11 screen capture that never grabs the X server.
//!
//! GStreamer's `ximagesrc` wraps every frame in `XGrabServer`, which stops
//! every other X client (the game, the compositor, Computer Link's own input
//! injection) for as long as each copy takes. With a game running on an
//! NVIDIA X server that halved the game's frame rate and left the screen
//! redrawing at 20-30 fps while the session still reported 60. `clxshmsrc`
//! copies the root window through MIT-SHM without a grab instead. It keeps
//! `ximagesrc`'s interface: a `show-pointer` property and its frame rate set by
//! a caps filter after it. `capture-x`, `capture-y`, `capture-width` and
//! `capture-height` copy one rectangle of the root window (a zero size copies
//! the whole screen). `pointer-x` and `pointer-y` are that rectangle's origin
//! in pointer coordinates, which is what gets subtracted when the pointer is
//! drawn into the picture.

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;
use gstreamer_base as gst_base;

/// Makes `clxshmsrc` available to pipelines. Safe to call more than once.
pub fn register() -> Result<(), glib::BoolError> {
    gst::Element::register(None, "clxshmsrc", gst::Rank::NONE, ScreenSrc::static_type())
}

/// Whether `clxshmsrc` can capture this display: it needs MIT-SHM and a
/// 32-bit BGRx screen.
pub fn check() -> anyhow::Result<()> {
    imp::X11::connect().map(drop)
}

glib::wrapper! {
    /// The `clxshmsrc` element.
    pub struct ScreenSrc(ObjectSubclass<imp::ScreenSrc>)
        @extends gst_base::PushSrc, gst_base::BaseSrc, gst::Element, gst::Object;
}

mod imp {
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::{Arc, LazyLock, Mutex};

    use gst_base::prelude::*;
    use gst_base::subclass::base_src::CreateSuccess;
    use gst_base::subclass::prelude::*;
    use x11rb::connection::Connection;
    use x11rb::protocol::shm::ConnectionExt as _;
    use x11rb::protocol::xfixes::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{
        ChangeWindowAttributesAux, ConnectionExt as _, EventMask, ImageFormat, ImageOrder,
    };
    use x11rb::rust_connection::RustConnection;

    use super::*;

    pub struct ScreenSrc {
        show_pointer: AtomicBool,
        capture_x: AtomicI32,
        capture_y: AtomicI32,
        capture_w: AtomicI32,
        capture_h: AtomicI32,
        pointer_x: AtomicI32,
        pointer_y: AtomicI32,
        x11: Mutex<Option<X11>>,
        stream: Mutex<Stream>,
        wait: Mutex<Wait>,
    }

    impl Default for ScreenSrc {
        fn default() -> Self {
            Self {
                show_pointer: AtomicBool::new(true),
                capture_x: AtomicI32::new(0),
                capture_y: AtomicI32::new(0),
                capture_w: AtomicI32::new(0),
                capture_h: AtomicI32::new(0),
                pointer_x: AtomicI32::new(0),
                pointer_y: AtomicI32::new(0),
                x11: Mutex::new(None),
                stream: Mutex::new(Stream::default()),
                wait: Mutex::new(Wait::default()),
            }
        }
    }

    /// One monitor's rectangle. A missing crop copies the whole root window.
    #[derive(Clone, Copy)]
    struct Crop {
        capture_x: i32,
        capture_y: i32,
        pointer_x: i32,
        pointer_y: i32,
        width: u32,
        height: u32,
    }

    /// What negotiation settled and how far the stream has got.
    #[derive(Default)]
    struct Stream {
        /// Frames per second as a fraction, once negotiated.
        fps: Option<gst::Fraction>,
        /// The last frame captured, counted from the start of running time.
        last: Option<u64>,
    }

    /// The pending wait for the next frame's time, so `unlock` can cut it short.
    #[derive(Default)]
    struct Wait {
        id: Option<gst::SingleShotClockId>,
        flushing: bool,
    }

    /// Maximum SysV shared-memory slots attached at once per generation.
    /// Steady state with the leaky 1-frame queue uses only 2-3 slots.
    const MAX_SHM_SLOTS: usize = 8;

    /// One System V shared memory segment attached to this process and the X
    /// server, handed directly to GStreamer as a zero-copy buffer while leased.
    struct ShmSlot {
        seg: u32,
        addr: *mut u8,
        len: usize,
        generation: u64,
    }

    // SAFETY: a `ShmSlot` is uniquely owned either by `ShmPool::free` or by
    // a single `ShmLease`, never shared concurrently.
    unsafe impl Send for ShmSlot {}

    #[derive(Default)]
    struct ShmPool {
        generation: u64,
        free: Vec<ShmSlot>,
    }

    /// A leased SHM buffer owned by a `gst::Buffer`. Returns the slot to the
    /// pool on drop, or unmaps it locally if a resize/stop retired its generation.
    struct ShmLease {
        slot: Option<ShmSlot>,
        pool: Arc<Mutex<ShmPool>>,
    }

    impl ShmLease {
        fn seg(&self) -> u32 {
            self.slot.as_ref().expect("slot present while leased").seg
        }
    }

    impl AsRef<[u8]> for ShmLease {
        fn as_ref(&self) -> &[u8] {
            let slot = self.slot.as_ref().expect("slot present while leased");
            // SAFETY: this lease uniquely owns `slot` until `Drop`, and the X
            // server finished writing before `shm_get_image().reply()`.
            unsafe { std::slice::from_raw_parts(slot.addr, slot.len) }
        }
    }

    impl AsMut<[u8]> for ShmLease {
        fn as_mut(&mut self) -> &mut [u8] {
            let slot = self.slot.as_mut().expect("slot present while leased");
            // SAFETY: this lease uniquely owns `slot` until `Drop`.
            unsafe { std::slice::from_raw_parts_mut(slot.addr, slot.len) }
        }
    }

    impl Drop for ShmLease {
        fn drop(&mut self) {
            let Some(slot) = self.slot.take() else {
                return;
            };
            let mut pool = self.pool.lock().unwrap();
            if slot.generation == pool.generation {
                pool.free.push(slot);
            } else {
                // SAFETY: `detach` already bumped the generation and detached
                // `slot.seg` on the X server; this lease was the last local
                // reference to `slot.addr`.
                unsafe { libc::shmdt(slot.addr.cast()) };
            }
        }
    }

    /// Cached XFIXES cursor image, refreshed only on `XfixesCursorNotify` so
    /// frames don't pay a full cursor-image X11 round trip at 60 fps.
    struct CachedCursor {
        width: usize,
        height: usize,
        xhot: i32,
        yhot: i32,
        argb: Vec<u32>,
        transparent: bool,
    }

    enum CaptureOutcome {
        Buffer(gst::Buffer),
        Resized,
    }

    /// The X connection and the shared-memory ring the screen is copied into.
    pub(super) struct X11 {
        conn: RustConnection,
        root: u32,
        /// Whether XFIXES can supply the pointer image.
        pointer: bool,
        /// Whether root `StructureNotify` events are delivered so `get_geometry`
        /// isn't needed on every frame.
        structure_notify: bool,
        /// Whether XFIXES cursor change events are delivered.
        cursor_notify: bool,
        resize_pending: bool,
        cursor_dirty: bool,
        cursor: Option<CachedCursor>,
        width: u16,
        height: u16,
        /// Top-left of the copied rectangle in the root drawable.
        origin_x: i16,
        origin_y: i16,
        /// Top-left in pointer coordinates, subtracted when drawing the cursor.
        pointer_x: i32,
        pointer_y: i32,
        crop: Option<Crop>,
        shm_pool: Arc<Mutex<ShmPool>>,
        attached_segs: Vec<u32>,
    }

    impl X11 {
        /// Connects to the display in `DISPLAY` and checks that its screen can
        /// be copied as BGRx, without allocating anything yet.
        pub fn connect() -> anyhow::Result<Self> {
            use anyhow::{Context, bail};
            let (conn, screen) = x11rb::connect(None).context("cannot open the X display")?;
            conn.shm_query_version()?
                .reply()
                .context("the X server has no MIT-SHM extension")?;
            // XFIXES answers nothing until a connection says which version it
            // speaks. Without it the pointer just can't be drawn.
            let pointer = conn.xfixes_query_version(4, 0)?.reply().is_ok();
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
            Ok(Self {
                conn,
                root,
                pointer,
                structure_notify: false,
                cursor_notify: false,
                resize_pending: true,
                cursor_dirty: true,
                cursor: None,
                width: 0,
                height: 0,
                origin_x: 0,
                origin_y: 0,
                pointer_x: 0,
                pointer_y: 0,
                crop: None,
                shm_pool: Arc::new(Mutex::new(ShmPool::default())),
                attached_segs: Vec::new(),
            })
        }

        /// Connects, subscribes to root resize and cursor-change events, and
        /// attaches the initial shared-memory buffer. `crop` limits the copy
        /// to one monitor.
        fn open(crop: Option<Crop>) -> anyhow::Result<Self> {
            let mut x11 = Self::connect()?;
            x11.crop = crop;
            x11.structure_notify = x11
                .conn
                .change_window_attributes(
                    x11.root,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
                )
                .map(|c| c.check().is_ok())
                .unwrap_or(false);
            if x11.pointer {
                x11.cursor_notify = x11
                    .conn
                    .xfixes_select_cursor_input(x11.root, xfixes::CursorNotifyMask::DISPLAY_CURSOR)
                    .map(|c| c.check().is_ok())
                    .unwrap_or(false);
            }
            x11.resize()?;
            Ok(x11)
        }

        /// Drains pending X11 resize and cursor-change events without blocking.
        fn drain_events(&mut self) {
            while let Ok(Some(event)) = self.conn.poll_for_event() {
                match event {
                    x11rb::protocol::Event::ConfigureNotify(ev) if ev.window == self.root => {
                        self.resize_pending = true;
                    }
                    x11rb::protocol::Event::XfixesCursorNotify(_) => {
                        self.cursor_dirty = true;
                    }
                    _ => {}
                }
            }
        }

        /// Attaches one new SysV shared-memory slot for the current screen size.
        fn alloc_slot(&mut self, generation: u64) -> anyhow::Result<ShmSlot> {
            let len = self.width as usize * self.height as usize * 4;
            let seg = self.conn.generate_id()?;
            // SAFETY: plain System V calls. The segment is marked for removal
            // before anything can fail, so it goes away with its last user.
            unsafe {
                let id = libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600);
                if id < 0 {
                    anyhow::bail!("could not allocate {len} bytes of shared memory");
                }
                let addr = libc::shmat(id, std::ptr::null(), 0);
                if addr as isize == -1 {
                    libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut());
                    anyhow::bail!("could not map shared memory");
                }
                let attached = self
                    .conn
                    .shm_attach(seg, id as u32, false)
                    .map_err(anyhow::Error::from)
                    .and_then(|c| c.check().map_err(anyhow::Error::from));
                libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut());
                if let Err(e) = attached {
                    libc::shmdt(addr);
                    return Err(e.context("the X server could not attach shared memory"));
                }
                self.attached_segs.push(seg);
                Ok(ShmSlot {
                    seg,
                    addr: addr.cast(),
                    len,
                    generation,
                })
            }
        }

        /// Checks for a screen resize only when an event signaled one (or on
        /// the first frame), avoiding a per-frame `get_geometry` round trip.
        fn resize_if_needed(&mut self) -> anyhow::Result<bool> {
            self.drain_events();
            if !self.structure_notify || self.resize_pending || self.attached_segs.is_empty() {
                self.resize_pending = false;
                return self.resize();
            }
            Ok(false)
        }

        /// Follows the screen's size, resetting the shared-memory ring to match.
        /// Returns whether the dimensions changed.
        fn resize(&mut self) -> anyhow::Result<bool> {
            let geometry = self.conn.get_geometry(self.root)?.reply()?;
            let (origin_x, origin_y, width, height, pointer_x, pointer_y) = match self.crop {
                Some(crop) => {
                    let (x, y, w, h) = crate::displays::clamp_capture(
                        u32::from(geometry.width),
                        u32::from(geometry.height),
                        crop.capture_x,
                        crop.capture_y,
                        crop.width,
                        crop.height,
                    );
                    (
                        x.clamp(0, i16::MAX as i32) as i16,
                        y.clamp(0, i16::MAX as i32) as i16,
                        w.min(u16::MAX as u32) as u16,
                        h.min(u16::MAX as u32) as u16,
                        crop.pointer_x,
                        crop.pointer_y,
                    )
                }
                None => (0, 0, geometry.width, geometry.height, 0, 0),
            };
            if (origin_x, origin_y, width, height)
                == (self.origin_x, self.origin_y, self.width, self.height)
                && !self.attached_segs.is_empty()
            {
                self.pointer_x = pointer_x;
                self.pointer_y = pointer_y;
                return Ok(false);
            }
            self.detach();
            self.origin_x = origin_x;
            self.origin_y = origin_y;
            self.pointer_x = pointer_x;
            self.pointer_y = pointer_y;
            self.width = width;
            self.height = height;
            let generation = self.shm_pool.lock().unwrap().generation;
            let slot = self.alloc_slot(generation)?;
            self.shm_pool.lock().unwrap().free.push(slot);
            Ok(true)
        }

        /// Detaches every active SHM segment on the X server and retires the
        /// current generation. Any slot still held by a downstream GStreamer
        /// buffer unmaps locally when that buffer drops.
        fn detach(&mut self) {
            let old_free = {
                let mut pool = self.shm_pool.lock().unwrap();
                pool.generation = pool.generation.wrapping_add(1);
                std::mem::take(&mut pool.free)
            };
            for seg in self.attached_segs.drain(..) {
                let _ = self.conn.shm_detach(seg).map(|c| c.ignore_error());
            }
            for slot in old_free {
                // SAFETY: detached above and no longer leased.
                unsafe { libc::shmdt(slot.addr.cast()) };
            }
        }

        /// Acquires a free SHM slot or allocates a new one up to `MAX_SHM_SLOTS`.
        fn acquire_lease(&mut self) -> anyhow::Result<Option<ShmLease>> {
            let (slot, generation) = {
                let mut pool = self.shm_pool.lock().unwrap();
                (pool.free.pop(), pool.generation)
            };
            if let Some(slot) = slot {
                return Ok(Some(ShmLease {
                    slot: Some(slot),
                    pool: self.shm_pool.clone(),
                }));
            }
            if self.attached_segs.len() < MAX_SHM_SLOTS {
                let slot = self.alloc_slot(generation)?;
                return Ok(Some(ShmLease {
                    slot: Some(slot),
                    pool: self.shm_pool.clone(),
                }));
            }
            Ok(None)
        }

        /// Refreshes the cached cursor image via XFIXES, falling back to a fresh
        /// X connection when Xorg refuses a cursor whose owner has exited.
        fn refresh_cursor(&mut self) -> Option<(i32, i32)> {
            let fetch = |conn: &RustConnection| {
                conn.xfixes_get_cursor_image()
                    .ok()
                    .and_then(|c| c.reply().ok())
            };
            let image = fetch(&self.conn).or_else(|| {
                let (fresh, _) = x11rb::connect(None).ok()?;
                fresh.xfixes_query_version(4, 0).ok()?.reply().ok()?;
                fetch(&fresh)
            })?;
            let pos = (i32::from(image.x), i32::from(image.y));
            let transparent = image.cursor_image.iter().all(|&p| (p >> 24) == 0);
            self.cursor = Some(CachedCursor {
                width: image.width.into(),
                height: image.height.into(),
                xhot: image.xhot.into(),
                yhot: image.yhot.into(),
                argb: image.cursor_image,
                transparent,
            });
            self.cursor_dirty = false;
            Some(pos)
        }

        /// Draws the cached pointer into `frame` when visible, skipping all X11
        /// pointer round trips when a game has hidden the cursor. Uses a
        /// pipelined `query_pointer` position when one was issued alongside
        /// `shm_get_image` and the cursor shape did not change mid-frame.
        fn maybe_draw_pointer(&mut self, frame: &mut [u8], pipelined_pos: Option<(i32, i32)>) {
            self.drain_events();
            let pos = if !self.cursor_notify || self.cursor_dirty || self.cursor.is_none() {
                self.refresh_cursor()
            } else if self.cursor.as_ref().is_some_and(|c| !c.transparent) {
                pipelined_pos.or_else(|| {
                    self.conn
                        .query_pointer(self.root)
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .map(|p| (i32::from(p.root_x), i32::from(p.root_y)))
                })
            } else {
                None
            };
            if let (Some((x, y)), Some(cursor)) = (pos, &self.cursor)
                && !cursor.transparent
            {
                draw_pointer(
                    frame,
                    self.width as usize * 4,
                    self.width.into(),
                    self.height.into(),
                    &Pointer {
                        left: x - self.pointer_x - cursor.xhot,
                        top: y - self.pointer_y - cursor.yhot,
                        width: cursor.width,
                        height: cursor.height,
                        argb: &cursor.argb,
                    },
                );
            }
        }

        /// Captures the screen directly into a zero-copy SHM-backed buffer.
        /// Returns `CaptureOutcome::Resized` if a mid-frame display resize
        /// invalidated the current geometry and the caller should renegotiate.
        fn capture_buffer(&mut self, pointer: bool) -> anyhow::Result<CaptureOutcome> {
            let need_pointer_query = pointer
                && self.pointer
                && self.cursor_notify
                && !self.cursor_dirty
                && self.cursor.as_ref().is_some_and(|c| !c.transparent);
            if let Some(mut lease) = self.acquire_lease()? {
                let (got, ptr_pos) = {
                    let img_cookie = self.conn.shm_get_image(
                        self.root,
                        self.origin_x,
                        self.origin_y,
                        self.width,
                        self.height,
                        !0,
                        ImageFormat::Z_PIXMAP.into(),
                        lease.seg(),
                        0,
                    )?;
                    let ptr_cookie = need_pointer_query
                        .then(|| self.conn.query_pointer(self.root).ok())
                        .flatten();
                    let got = img_cookie.reply();
                    let ptr_pos = if got.is_ok() {
                        ptr_cookie
                            .and_then(|c| c.reply().ok())
                            .map(|p| (i32::from(p.root_x), i32::from(p.root_y)))
                    } else {
                        drop(ptr_cookie);
                        None
                    };
                    (got, ptr_pos)
                };
                if let Err(e) = got {
                    drop(lease);
                    if self.resize()? {
                        return Ok(CaptureOutcome::Resized);
                    }
                    return Err(e.into());
                }
                if pointer && self.pointer {
                    self.maybe_draw_pointer(lease.as_mut(), ptr_pos);
                }
                return Ok(CaptureOutcome::Buffer(gst::Buffer::from_mut_slice(lease)));
            }
            // Fallback if every SHM slot is simultaneously held downstream:
            // capture into a one-shot segment and detach it immediately.
            let generation = self.shm_pool.lock().unwrap().generation;
            let slot = self.alloc_slot(generation.wrapping_sub(1))?;
            let seg = slot.seg;
            self.attached_segs.pop();
            let mut lease = ShmLease {
                slot: Some(slot),
                pool: self.shm_pool.clone(),
            };
            let (got, ptr_pos) = {
                let img_cookie = self.conn.shm_get_image(
                    self.root,
                    self.origin_x,
                    self.origin_y,
                    self.width,
                    self.height,
                    !0,
                    ImageFormat::Z_PIXMAP.into(),
                    seg,
                    0,
                )?;
                let ptr_cookie = need_pointer_query
                    .then(|| self.conn.query_pointer(self.root).ok())
                    .flatten();
                let got = img_cookie.reply();
                let ptr_pos = if got.is_ok() {
                    ptr_cookie
                        .and_then(|c| c.reply().ok())
                        .map(|p| (i32::from(p.root_x), i32::from(p.root_y)))
                } else {
                    drop(ptr_cookie);
                    None
                };
                (got, ptr_pos)
            };
            if let Err(e) = got {
                let _ = self.conn.shm_detach(seg).map(|c| c.ignore_error());
                drop(lease);
                if self.resize()? {
                    return Ok(CaptureOutcome::Resized);
                }
                return Err(e.into());
            }
            if pointer && self.pointer {
                self.maybe_draw_pointer(lease.as_mut(), ptr_pos);
            }
            let copy = lease.as_ref().to_vec();
            let _ = self.conn.shm_detach(seg).map(|c| c.ignore_error());
            drop(lease);
            Ok(CaptureOutcome::Buffer(gst::Buffer::from_mut_slice(copy)))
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
                let int = |name, nick, blurb| {
                    glib::ParamSpecInt::builder(name)
                        .nick(nick)
                        .blurb(blurb)
                        .minimum(i32::MIN)
                        .maximum(i32::MAX)
                        .default_value(0)
                        .build()
                };
                vec![
                    glib::ParamSpecBoolean::builder("show-pointer")
                        .nick("Show pointer")
                        .blurb("Draw the pointer into the picture")
                        .default_value(true)
                        .mutable_playing()
                        .build(),
                    int(
                        "capture-x",
                        "Capture x",
                        "Left edge of the rectangle to copy, in root-drawable coordinates",
                    ),
                    int(
                        "capture-y",
                        "Capture y",
                        "Top edge of the rectangle to copy, in root-drawable coordinates",
                    ),
                    int(
                        "capture-width",
                        "Capture width",
                        "Width of the rectangle to copy; 0 copies the whole screen",
                    ),
                    int(
                        "capture-height",
                        "Capture height",
                        "Height of the rectangle to copy; 0 copies the whole screen",
                    ),
                    int(
                        "pointer-x",
                        "Pointer origin x",
                        "Left edge of the rectangle in pointer coordinates",
                    ),
                    int(
                        "pointer-y",
                        "Pointer origin y",
                        "Top edge of the rectangle in pointer coordinates",
                    ),
                ]
            });
            PROPS.as_ref()
        }

        fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
            let store = |slot: &AtomicI32| {
                let n = value.get().expect("type checked upstream");
                slot.store(n, Ordering::Relaxed);
            };
            match pspec.name() {
                "show-pointer" => {
                    let on = value.get().expect("type checked upstream");
                    self.show_pointer.store(on, Ordering::Relaxed);
                }
                "capture-x" => store(&self.capture_x),
                "capture-y" => store(&self.capture_y),
                "capture-width" => store(&self.capture_w),
                "capture-height" => store(&self.capture_h),
                "pointer-x" => store(&self.pointer_x),
                "pointer-y" => store(&self.pointer_y),
                _ => unimplemented!(),
            }
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            match pspec.name() {
                "show-pointer" => self.show_pointer.load(Ordering::Relaxed).to_value(),
                "capture-x" => self.capture_x.load(Ordering::Relaxed).to_value(),
                "capture-y" => self.capture_y.load(Ordering::Relaxed).to_value(),
                "capture-width" => self.capture_w.load(Ordering::Relaxed).to_value(),
                "capture-height" => self.capture_h.load(Ordering::Relaxed).to_value(),
                "pointer-x" => self.pointer_x.load(Ordering::Relaxed).to_value(),
                "pointer-y" => self.pointer_y.load(Ordering::Relaxed).to_value(),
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
        /// Posts a read error naming `what` failed.
        fn fail(&self, what: &str, e: anyhow::Error) -> gst::FlowError {
            gst::element_imp_error!(self, gst::ResourceError::Read, ["{what}: {e:#}"]);
            gst::FlowError::Error
        }

        /// Waits for the next frame's time and returns its timestamp and
        /// duration, skipping frames that are already late.
        fn next_frame(
            &self,
            fps: gst::Fraction,
        ) -> Result<(gst::ClockTime, gst::ClockTime), gst::FlowError> {
            let period = gst::ClockTime::SECOND
                .mul_div_floor(fps.denom() as u64, fps.numer() as u64)
                .unwrap_or(gst::ClockTime::SECOND)
                .max(gst::ClockTime::from_nseconds(1));
            let obj = self.obj();
            let last = self.stream.lock().unwrap().last;
            let (Some(clock), Some(base)) = (obj.clock(), obj.base_time()) else {
                // Not running against a clock: keep the frame rate anyway.
                std::thread::sleep(period.into());
                let frame = last.map_or(0, |last| last + 1);
                self.stream.lock().unwrap().last = Some(frame);
                return Ok((period * frame, period));
            };
            let now = clock.time().saturating_sub(base);
            let due = now.nseconds() / period.nseconds();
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
            self.stream.lock().unwrap().last = Some(frame);
            Ok((period * frame, period))
        }
    }

    impl BaseSrcImpl for ScreenSrc {
        fn start(&self) -> Result<(), gst::ErrorMessage> {
            let width = self.capture_w.load(Ordering::Relaxed);
            let height = self.capture_h.load(Ordering::Relaxed);
            let crop = if width > 0 && height > 0 {
                Some(Crop {
                    capture_x: self.capture_x.load(Ordering::Relaxed),
                    capture_y: self.capture_y.load(Ordering::Relaxed),
                    pointer_x: self.pointer_x.load(Ordering::Relaxed),
                    pointer_y: self.pointer_y.load(Ordering::Relaxed),
                    width: width as u32,
                    height: height as u32,
                })
            } else {
                None
            };
            let x11 = X11::open(crop)
                .map_err(|e| gst::error_msg!(gst::ResourceError::OpenRead, ["{e:#}"]))?;
            *self.x11.lock().unwrap() = Some(x11);
            *self.stream.lock().unwrap() = Stream::default();
            Ok(())
        }

        fn stop(&self) -> Result<(), gst::ErrorMessage> {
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
            self.stream.lock().unwrap().fps = Some(fps);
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
                .stream
                .lock()
                .unwrap()
                .fps
                .ok_or(gst::FlowError::NotNegotiated)?;
            let (pts, duration) = self.next_frame(fps)?;
            let show_pointer = self.show_pointer.load(Ordering::Relaxed);
            for attempt in 0..2 {
                let outcome = {
                    let mut guard = self.x11.lock().unwrap();
                    let resized = guard
                        .as_mut()
                        .ok_or(gst::FlowError::Flushing)?
                        .resize_if_needed()
                        .map_err(|e| self.fail("following the screen size", e))?;
                    if resized {
                        drop(guard);
                        if !self.obj().negotiate() {
                            return Err(gst::FlowError::NotNegotiated);
                        }
                        let mut guard = self.x11.lock().unwrap();
                        guard
                            .as_mut()
                            .ok_or(gst::FlowError::Flushing)?
                            .capture_buffer(show_pointer)
                            .map_err(|e| self.fail("copying the screen", e))?
                    } else {
                        guard
                            .as_mut()
                            .ok_or(gst::FlowError::Flushing)?
                            .capture_buffer(show_pointer)
                            .map_err(|e| self.fail("copying the screen", e))?
                    }
                };
                match outcome {
                    CaptureOutcome::Buffer(mut buffer) => {
                        let b = buffer.get_mut().ok_or(gst::FlowError::Error)?;
                        b.set_pts(pts);
                        b.set_duration(duration);
                        return Ok(CreateSuccess::NewBuffer(buffer));
                    }
                    CaptureOutcome::Resized if attempt == 0 => {
                        if !self.obj().negotiate() {
                            return Err(gst::FlowError::NotNegotiated);
                        }
                    }
                    CaptureOutcome::Resized => {
                        return Err(self.fail(
                            "following the screen size",
                            anyhow::anyhow!("screen resized repeatedly during capture"),
                        ));
                    }
                }
            }
            unreachable!()
        }
    }
}

/// A pointer image placed on the screen, in X11's premultiplied ARGB.
pub struct Pointer<'a> {
    /// The image's top-left corner on the screen, which may be off it.
    pub left: i32,
    pub top: i32,
    /// The image's size in pixels.
    pub width: usize,
    pub height: usize,
    /// Row by row, `width` pixels each.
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
    use gstreamer as gst;

    #[test]
    fn capture_rectangle_properties_round_trip() {
        gst::init().unwrap();
        register().unwrap();
        let element = gst::ElementFactory::make("clxshmsrc").build().unwrap();
        element.set_property("capture-x", 10i32);
        element.set_property("capture-width", 800i32);
        element.set_property("pointer-x", -1920i32);
        assert_eq!(element.property::<i32>("capture-x"), 10);
        assert_eq!(element.property::<i32>("capture-width"), 800);
        assert_eq!(element.property::<i32>("pointer-x"), -1920);
        assert_eq!(element.property::<i32>("capture-height"), 0);
    }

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

    /// Xvfb runs on one display, which the element finds through `DISPLAY`,
    /// so these tests take turns.
    static DISPLAY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Starts Xvfb with a black 640x480 screen and points `DISPLAY` at it.
    fn xvfb() -> Kill {
        let xvfb = Kill(
            Command::new("Xvfb")
                .args([
                    DISPLAY,
                    "-screen",
                    "0",
                    "640x480x24",
                    "-br",
                    "-nolisten",
                    "tcp",
                ])
                .spawn()
                .expect("Xvfb is not installed"),
        );
        std::thread::sleep(Duration::from_millis(800));
        // SAFETY: these ignored tests hold `DISPLAY_LOCK`.
        unsafe { std::env::set_var("DISPLAY", DISPLAY) };
        crate::media::init().unwrap();
        xvfb
    }

    /// Runs `desc` (ending in an appsink named `sink`) for about a second and
    /// returns its frames as (format, width, height, bytes).
    fn frames(desc: &str) -> Vec<(String, i32, i32, Vec<u8>)> {
        let pipe = crate::media::Pipe::parse(desc).unwrap();
        let sink: AppSink = pipe.get("sink").unwrap().downcast().unwrap();
        pipe.pipeline.set_state(gst::State::Playing).unwrap();
        let started = Instant::now();
        let mut frames = Vec::new();
        while started.elapsed() < Duration::from_secs(1) {
            let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(500)) else {
                continue;
            };
            let s = sample.caps().unwrap().structure(0).unwrap().to_owned();
            let map = sample.buffer().unwrap().map_readable().unwrap();
            frames.push((
                s.get::<&str>("format").unwrap().to_string(),
                s.get::<i32>("width").unwrap(),
                s.get::<i32>("height").unwrap(),
                map.as_slice().to_vec(),
            ));
        }
        frames
    }

    #[test]
    #[ignore = "needs Xvfb"]
    fn captures_the_screen_without_grabbing_the_x_server() {
        let _turn = DISPLAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _xvfb = xvfb();
        assert!(
            x11rb::connect(None)
                .unwrap()
                .0
                .extension_information(record::X11_EXTENSION_NAME)
                .unwrap()
                .is_some(),
            "Xvfb has no RECORD extension"
        );

        // The watcher does see grabs: ximagesrc makes one per frame.
        let grabs = Grabs::watch();
        frames("ximagesrc use-damage=false ! videoconvert ! appsink name=sink sync=false");
        assert!(grabs.stop() > 0, "the watcher saw no grabs from ximagesrc");

        let grabs = Grabs::watch();
        let frames = frames(
            "clxshmsrc name=cap ! video/x-raw,framerate=30/1 ! appsink name=sink sync=false",
        );
        assert!(
            (25..=31).contains(&frames.len()),
            "{} frames in one second at 30 fps",
            frames.len()
        );
        for (format, width, height, bytes) in &frames {
            assert_eq!((format.as_str(), *width, *height), ("BGRx", 640, 480));
            assert_eq!(bytes.len(), 640 * 480 * 4);
        }
        assert_eq!(grabs.stop(), 0, "the capture grabbed the X server");
    }

    #[test]
    #[ignore = "needs Xvfb"]
    fn draws_the_pointer_only_when_asked() {
        let _turn = DISPLAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _xvfb = xvfb();
        let lit = |show: bool| {
            let desc = format!(
                "clxshmsrc show-pointer={show} ! video/x-raw,framerate=10/1 ! appsink name=sink sync=false"
            );
            let frames = frames(&desc);
            let (_, _, _, last) = frames.last().expect("no frames");
            last.chunks(4).filter(|p| p[..3] != [0, 0, 0]).count()
        };
        // Xvfb's pointer sits in the middle of its black screen.
        assert!(lit(true) > 0, "no pointer in the picture");
        assert_eq!(lit(false), 0, "pointer drawn although show-pointer is off");
    }
}
