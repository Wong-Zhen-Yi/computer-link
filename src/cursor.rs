//! The host's pointer shape, for a viewer that draws the pointer itself.
//!
//! Drawing the pointer into the video makes it trail the viewer's hand by a
//! full round trip. Instead the host leaves it out of the picture and sends
//! each new shape (`proto::Cursor`), which the viewer sets as its window's
//! cursor, so the pointer moves as fast as a local one. X11 hosts read the
//! shape through XFIXES and Windows hosts poll `GetCursorInfo`; elsewhere
//! `Watcher::start` fails and the pointer stays in the video. A hidden pointer
//! is sent as an all-transparent shape, which Game viewers use to decide when
//! to capture the mouse.

#[cfg(any(target_os = "linux", windows, test))]
use std::hash::{Hash, Hasher};

use anyhow::Result;
use tokio::sync::mpsc;

/// The largest shape sent, in bytes of RGBA, so it fits in one message.
/// Bigger shapes are scaled down.
#[cfg(any(target_os = "linux", windows, test))]
const MAX_BYTES: usize = 60_000;

/// One pointer image, in straight (not premultiplied) RGBA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shape {
    /// The same for identical images, so a viewer can reuse one it has.
    pub id: u64,
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub rgba: Vec<u8>,
}

#[cfg(any(target_os = "linux", windows, test))]
impl Shape {
    /// Builds a shape from premultiplied ARGB pixels (X11's format), scaled
    /// down by halves until it fits in `MAX_BYTES`.
    pub fn from_argb(
        mut width: usize,
        mut height: usize,
        mut hot: (usize, usize),
        argb: &[u32],
    ) -> Option<Self> {
        if width == 0 || height == 0 || argb.len() < width * height {
            return None;
        }
        let mut rgba: Vec<u8> = argb[..width * height]
            .iter()
            .flat_map(|&p| unpremultiply(p))
            .collect();
        while rgba.len() > MAX_BYTES && width > 1 && height > 1 {
            let (w, h) = (width / 2, height / 2);
            let mut half = Vec::with_capacity(w * h * 4);
            for y in 0..h {
                for x in 0..w {
                    let i = ((y * 2) * width + x * 2) * 4;
                    half.extend_from_slice(&rgba[i..i + 4]);
                }
            }
            (width, height, rgba) = (w, h, half);
            hot = (hot.0 / 2, hot.1 / 2);
        }
        let hot_x = hot.0.min(width - 1) as u16;
        let hot_y = hot.1.min(height - 1) as u16;
        let (width, height) = (u16::try_from(width).ok()?, u16::try_from(height).ok()?);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (width, height, hot_x, hot_y, &rgba).hash(&mut hasher);
        Some(Self {
            id: hasher.finish(),
            width,
            height,
            hot_x,
            hot_y,
            rgba,
        })
    }
}

#[cfg(any(target_os = "linux", windows, test))]
fn unpremultiply(argb: u32) -> [u8; 4] {
    let [a, r, g, b] = argb.to_be_bytes();
    let straight = |c: u8| match a {
        0 => 0,
        255 => c,
        _ => ((c as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8,
    };
    [straight(r), straight(g), straight(b), a]
}

/// Sends the pointer's shape now and whenever it changes, until dropped.
pub struct Watcher {
    #[cfg(any(target_os = "linux", windows))]
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    #[cfg(target_os = "linux")]
    wake_fd: Option<std::os::fd::OwnedFd>,
    #[cfg(any(target_os = "linux", windows))]
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl Watcher {
    pub fn start(shapes: mpsc::UnboundedSender<Shape>) -> Result<Self> {
        use std::collections::HashMap;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use anyhow::Context;
        use x11rb::connection::Connection;
        use x11rb::protocol::xfixes::{self, ConnectionExt as _};

        let (x11, screen) = x11rb::connect(None).context("cannot open the X display")?;
        x11.xfixes_query_version(4, 0)?
            .reply()
            .context("the X server has no XFIXES extension")?;
        let root = x11.setup().roots[screen].root;
        x11.xfixes_select_cursor_input(root, xfixes::CursorNotifyMask::DISPLAY_CURSOR)?
            .check()?;
        let (first_serial, first) = shape_with_serial(&x11)?;

        // SAFETY: creating a non-blocking close-on-exec eventfd for immediate
        // shutdown wakeup without polling.
        let wake_raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        let wake_fd = (wake_raw >= 0).then(|| unsafe { OwnedFd::from_raw_fd(wake_raw) });
        let wake_raw_fd = wake_fd.as_ref().map(AsRawFd::as_raw_fd);

        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let stop = stop.clone();
            move || {
                let mut last = None;
                let mut serial_ids: HashMap<u32, u64> = HashMap::new();
                let mut send = |shape: Option<Shape>| {
                    if let Some(shape) = shape
                        && last != Some(shape.id)
                    {
                        last = Some(shape.id);
                        shapes.send(shape).is_ok()
                    } else {
                        true
                    }
                };
                if let Some(ref s) = first {
                    serial_ids.insert(first_serial, s.id);
                }
                if !send(first) {
                    return;
                }
                while !stop.load(Ordering::Acquire) {
                    // x11rb reads events off the socket while it waits for a
                    // reply, so one can already be queued with nothing left
                    // to read. Only wait on the socket once the queue is empty.
                    let mut latest_serial: Option<u32> = None;
                    loop {
                        match x11.poll_for_event() {
                            Ok(Some(x11rb::protocol::Event::XfixesCursorNotify(ev))) => {
                                latest_serial = Some(ev.cursor_serial);
                            }
                            Ok(Some(_)) => {}
                            Ok(None) => break,
                            Err(e) => {
                                log::debug!("pointer shapes stopped: {e}");
                                return;
                            }
                        }
                    }
                    let Some(serial) = latest_serial else {
                        wait_readable(&x11, wake_raw_fd);
                        continue;
                    };
                    // Reuse cached shape id for known cursor serials so rapid
                    // arrow <-> I-beam <-> hand switches avoid X11 bitmap
                    // round-trips, unpremultiply loops, and hashing.
                    if let Some(&id) = serial_ids.get(&serial) {
                        if !send(Some(Shape {
                            id,
                            width: 0,
                            height: 0,
                            hot_x: 0,
                            hot_y: 0,
                            rgba: Vec::new(),
                        })) {
                            return;
                        }
                        continue;
                    }
                    // Xorg refuses this connection the image of a cursor whose
                    // owner has gone (`xsetroot` does that), but serves a new one.
                    let fetched = shape_with_serial(&x11).or_else(|e| {
                        log::trace!("reading the pointer again on a new connection: {e:#}");
                        let (fresh, _) = x11rb::connect(None)?;
                        fresh.xfixes_query_version(4, 0)?.reply()?;
                        shape_with_serial(&fresh)
                    });
                    if let Ok((img_serial, Some(s))) = fetched {
                        if serial_ids.len() >= 64 {
                            serial_ids.clear();
                        }
                        serial_ids.insert(img_serial, s.id);
                        serial_ids.insert(serial, s.id);
                        if !send(Some(s)) {
                            return;
                        }
                    }
                }
            }
        });
        Ok(Self {
            stop,
            wake_fd,
            thread: Some(thread),
        })
    }
}

/// The pointer's current image and XFIXES cursor serial.
#[cfg(target_os = "linux")]
fn shape_with_serial(x11: &impl x11rb::connection::Connection) -> Result<(u32, Option<Shape>)> {
    use x11rb::protocol::xfixes::ConnectionExt as _;
    let image = x11.xfixes_get_cursor_image()?.reply()?;
    let shape = Shape::from_argb(
        image.width.into(),
        image.height.into(),
        (image.xhot.into(), image.yhot.into()),
        &image.cursor_image,
    );
    Ok((image.cursor_serial, shape))
}

/// Waits for the X connection to have something to read, or for `wake_fd` on drop.
#[cfg(target_os = "linux")]
fn wait_readable(x11: &x11rb::rust_connection::RustConnection, wake_fd: Option<libc::c_int>) {
    use std::os::fd::AsRawFd;
    if let Some(wake) = wake_fd {
        let mut fds = [
            libc::pollfd {
                fd: x11.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: two valid pollfds for the duration of the call.
        unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
    } else {
        let mut fd = libc::pollfd {
            fd: x11.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for the duration of the call.
        unsafe { libc::poll(&mut fd, 1, 100) };
    }
}

#[cfg(any(target_os = "linux", windows))]
impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        #[cfg(target_os = "linux")]
        if let Some(wake) = self.wake_fd.as_ref() {
            use std::os::fd::AsRawFd;
            let one = 1u64;
            // SAFETY: writing an 8-byte u64 counter increment to a valid eventfd.
            let _ = unsafe {
                libc::write(
                    wake.as_raw_fd(),
                    (&raw const one).cast::<libc::c_void>(),
                    std::mem::size_of::<u64>(),
                )
            };
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(windows)]
impl Watcher {
    pub fn start(shapes: mpsc::UnboundedSender<Shape>) -> Result<Self> {
        use std::collections::{HashMap, HashSet};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        /// How often the pointer is checked. Windows has no change event for
        /// the pointer of other programs.
        const POLL: std::time::Duration = std::time::Duration::from_millis(16);

        let first = win::pointer().ok_or_else(|| anyhow::anyhow!("cannot read the pointer"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let stop = stop.clone();
            move || {
                let standard_handles: HashSet<usize> = win::standard_handles();
                let mut cached_ids: HashMap<Option<usize>, u64> = HashMap::new();
                let mut last_id = None;
                let mut send = |shape: Option<Shape>| {
                    if let Some(shape) = shape
                        && last_id != Some(shape.id)
                    {
                        last_id = Some(shape.id);
                        shapes.send(shape).is_ok()
                    } else {
                        true
                    }
                };
                let mut emit_pointer = |ptr: win::Pointer| -> bool {
                    let cacheable = ptr.0.is_none_or(|h| standard_handles.contains(&h));
                    if cacheable && let Some(&id) = cached_ids.get(&ptr.0) {
                        return send(Some(Shape {
                            id,
                            width: 0,
                            height: 0,
                            hot_x: 0,
                            hot_y: 0,
                            rgba: Vec::new(),
                        }));
                    }
                    let rendered = win::shape(ptr);
                    if cacheable && let Some(ref s) = rendered {
                        cached_ids.insert(ptr.0, s.id);
                    }
                    send(rendered)
                };
                let mut last = first;
                if !emit_pointer(first) {
                    return;
                }
                while !stop.load(Ordering::Acquire) {
                    std::thread::sleep(POLL);
                    // Unreadable (the secure desktop): keep what the viewer has.
                    let Some(now) = win::pointer() else { continue };
                    if now != last {
                        last = now;
                        if !emit_pointer(now) {
                            return;
                        }
                    }
                }
            }
        });
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
impl Watcher {
    pub fn start(_shapes: mpsc::UnboundedSender<Shape>) -> Result<Self> {
        anyhow::bail!("pointer shapes are only read on X11 and Windows hosts")
    }
}

/// An all-transparent shape: the host's pointer is hidden.
#[cfg(any(windows, test))]
fn hidden() -> Option<Shape> {
    Shape::from_argb(1, 1, (0, 0), &[0])
}

/// Combines a pointer drawn over black and over white into premultiplied
/// ARGB. The difference between the two gives each pixel's coverage. Pixels
/// that invert what is under them (the I-beam) come out black, outlined in
/// white so they show on any background.
#[cfg(any(windows, test))]
fn combine(width: usize, height: usize, black: &[u32], white: &[u32]) -> Vec<u32> {
    let channels = |p: u32| [(p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff];
    let mut inverted = vec![false; width * height];
    let mut argb: Vec<u32> = black
        .iter()
        .zip(white)
        .enumerate()
        .map(|(i, (&b, &w))| {
            let (b, w) = (channels(b), channels(w));
            let (b_sum, w_sum) = (b.iter().sum::<u32>(), w.iter().sum::<u32>());
            if b_sum > w_sum + 3 * 64 {
                inverted[i] = true;
                return 0xff00_0000;
            }
            let alpha = 255 - (w_sum.saturating_sub(b_sum) / 3).min(255);
            let [r, g, bl] = b.map(|c| c.min(alpha));
            alpha << 24 | r << 16 | g << 8 | bl
        })
        .collect();
    for y in 0..height {
        for x in 0..width {
            if !inverted[y * width + x] {
                continue;
            }
            for (dx, dy) in [
                (-1, -1),
                (0, -1),
                (1, -1),
                (-1, 0),
                (1, 0),
                (-1, 1),
                (0, 1),
                (1, 1),
            ] {
                let (nx, ny) = (x as isize + dx, y as isize + dy);
                if nx < 0 || ny < 0 || nx >= width as isize || ny >= height as isize {
                    continue;
                }
                let n = ny as usize * width + nx as usize;
                if !inverted[n] && argb[n] >> 24 == 0 {
                    argb[n] = 0xffff_ffff;
                }
            }
        }
    }
    argb
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetObjectW, HBITMAP, SelectObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HCURSOR,
        ICONINFO,
    };

    use super::Shape;

    /// The pointer that is showing, `Some(None)` when it is hidden, or `None`
    /// when it can't be read.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) struct Pointer(pub(super) Option<usize>);

    pub(super) fn pointer() -> Option<Pointer> {
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` is a CURSORINFO with its size set.
        if unsafe { GetCursorInfo(&mut info) } == 0 {
            return None;
        }
        let showing = info.flags & CURSOR_SHOWING != 0 && !info.hCursor.is_null();
        Some(Pointer(showing.then_some(info.hCursor as usize)))
    }

    pub(super) fn shape(pointer: Pointer) -> Option<Shape> {
        match pointer.0 {
            None => super::hidden(),
            // SAFETY: a cursor handle GetCursorInfo just returned. A shared
            // system cursor stays valid; a stale one makes the calls fail.
            Some(handle) => unsafe { render(handle as HCURSOR) },
        }
    }

    /// Shared handles for Windows' built-in system cursors. These handles stay
    /// valid and immutable for the lifetime of the session, so their rendered
    /// shapes can be safely cached by handle without re-drawing via GDI.
    pub(super) fn standard_handles() -> std::collections::HashSet<usize> {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO,
            IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_UPARROW, IDC_WAIT,
            LoadCursorW,
        };
        let ids = [
            IDC_ARROW,
            IDC_IBEAM,
            IDC_WAIT,
            IDC_CROSS,
            IDC_UPARROW,
            IDC_SIZENWSE,
            IDC_SIZENESW,
            IDC_SIZEWE,
            IDC_SIZENS,
            IDC_SIZEALL,
            IDC_NO,
            IDC_HAND,
            IDC_APPSTARTING,
            IDC_HELP,
        ];
        let mut set = std::collections::HashSet::with_capacity(ids.len());
        for id in ids {
            // SAFETY: shared system cursors are never freed.
            let h = unsafe { LoadCursorW(std::ptr::null_mut(), id) };
            if !h.is_null() {
                set.insert(h as usize);
            }
        }
        set
    }

    /// Renders one of Windows' standard pointers, such as `IDC_ARROW`.
    #[cfg(test)]
    pub(super) fn standard(id: windows_sys::core::PCWSTR) -> Option<Shape> {
        use windows_sys::Win32::UI::WindowsAndMessaging::LoadCursorW;
        // SAFETY: a shared system cursor, which is never freed.
        unsafe {
            let cursor = LoadCursorW(std::ptr::null_mut(), id);
            if cursor.is_null() {
                return None;
            }
            render(cursor)
        }
    }

    /// Deletes GDI objects when dropped.
    struct Objects(Vec<HBITMAP>);

    impl Drop for Objects {
        fn drop(&mut self) {
            for &object in &self.0 {
                if !object.is_null() {
                    // SAFETY: a bitmap this module owns.
                    unsafe { DeleteObject(object) };
                }
            }
        }
    }

    unsafe fn render(cursor: HCURSOR) -> Option<Shape> {
        let mut info = ICONINFO::default();
        // SAFETY: `info` is a valid out parameter.
        if unsafe { GetIconInfo(cursor, &mut info) } == 0 {
            return None;
        }
        let _bitmaps = Objects(vec![info.hbmColor, info.hbmMask]);
        let color = !info.hbmColor.is_null();
        let mut bitmap = BITMAP {
            bmType: 0,
            bmWidth: 0,
            bmHeight: 0,
            bmWidthBytes: 0,
            bmPlanes: 0,
            bmBitsPixel: 0,
            bmBits: std::ptr::null_mut(),
        };
        let source = if color { info.hbmColor } else { info.hbmMask };
        // SAFETY: `bitmap` is a BITMAP of the size given.
        let read = unsafe {
            GetObjectW(
                source,
                size_of::<BITMAP>() as i32,
                (&raw mut bitmap).cast::<c_void>(),
            )
        };
        if read == 0 {
            return None;
        }
        let width = bitmap.bmWidth;
        // A monochrome pointer stacks its AND mask above its XOR mask.
        let height = if color {
            bitmap.bmHeight
        } else {
            bitmap.bmHeight / 2
        };
        if width <= 0 || height <= 0 {
            return None;
        }
        // SAFETY: as above.
        let black = unsafe { draw(cursor, width, height, 0x00)? };
        let white = unsafe { draw(cursor, width, height, 0xff)? };
        let (width, height) = (width as usize, height as usize);
        let argb = super::combine(width, height, &black, &white);
        Shape::from_argb(
            width,
            height,
            (info.xHotspot as usize, info.yHotspot as usize),
            &argb,
        )
    }

    /// Draws the pointer over a background of `fill` bytes, returning its
    /// pixels as 0x00RRGGBB, top row first.
    unsafe fn draw(cursor: HCURSOR, width: i32, height: i32, fill: u8) -> Option<Vec<u32>> {
        let count = width as usize * height as usize;
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        };
        let info = BITMAPINFO {
            bmiHeader: header,
            ..Default::default()
        };
        // SAFETY: plain GDI calls on objects created and released here.
        unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return None;
            }
            let mut bits: *mut c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(
                dc,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            );
            let _dib = Objects(vec![dib]);
            let pixels = if dib.is_null() || bits.is_null() {
                None
            } else {
                let old = SelectObject(dc, dib);
                std::ptr::write_bytes(bits.cast::<u8>(), fill, count * 4);
                let drawn = DrawIconEx(
                    dc,
                    0,
                    0,
                    cursor,
                    width,
                    height,
                    0,
                    std::ptr::null_mut(),
                    DI_NORMAL,
                ) != 0;
                GdiFlush();
                let pixels = drawn.then(|| {
                    std::slice::from_raw_parts(bits.cast::<u32>(), count)
                        .iter()
                        .map(|p| p & 0x00ff_ffff)
                        .collect()
                });
                SelectObject(dc, old);
                pixels
            };
            DeleteDC(dc);
            pixels
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Shape, combine, hidden};

    #[test]
    fn a_hidden_pointer_is_all_transparent() {
        let shape = hidden().unwrap();
        assert!(shape.rgba.iter().skip(3).step_by(4).all(|&a| a == 0));
    }

    #[test]
    fn combines_a_pointer_drawn_over_black_and_white() {
        // Opaque red, half-covering white, transparent, inverting.
        let black = [0xff0000, 0x808080, 0x000000, 0xffffff];
        let white = [0xff0000, 0xffffff, 0xffffff, 0x000000];
        let argb = combine(4, 1, &black, &white);
        assert_eq!(argb[0], 0xffff0000);
        assert_eq!(argb[1], 0x80808080);
        // The inverting pixel is black, and its transparent neighbour white.
        assert_eq!(argb[3], 0xff000000);
        assert_eq!(argb[2], 0xffffffff);
        let shape = Shape::from_argb(4, 1, (0, 0), &argb).unwrap();
        assert_eq!(&shape.rgba[4..8], &[255, 255, 255, 128]);
    }

    #[test]
    fn combine_leaves_a_plain_pointer_transparent_around_it() {
        let black = [0x000000, 0xffffff, 0x000000];
        let white = [0xffffff, 0xffffff, 0xffffff];
        assert_eq!(
            combine(3, 1, &black, &white),
            [0x00000000, 0xffffffff, 0x00000000]
        );
    }

    #[test]
    fn unpremultiplies_and_identifies_shapes() {
        // Opaque red, half-transparent white (premultiplied), transparent.
        let argb = [0xffff0000, 0x80808080, 0x00000000, 0xff00ff00];
        let shape = Shape::from_argb(2, 2, (1, 0), &argb).unwrap();
        assert_eq!(&shape.rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&shape.rgba[4..8], &[255, 255, 255, 128]);
        assert_eq!(&shape.rgba[8..12], &[0, 0, 0, 0]);
        assert_eq!((shape.hot_x, shape.hot_y), (1, 0));
        assert_eq!(shape, Shape::from_argb(2, 2, (1, 0), &argb).unwrap());
        assert_ne!(
            shape.id,
            Shape::from_argb(2, 2, (0, 0), &argb).unwrap().id,
            "the hotspot is part of the shape"
        );
        assert!(Shape::from_argb(0, 1, (0, 0), &[]).is_none());
    }

    /// Run on a Windows desktop session (not over SSH), where it prints the
    /// pointer that is showing, or a 1x1 transparent shape while a game hides it:
    /// `cargo test --lib windows_reads_the_pointer -- --ignored --nocapture`.
    #[cfg(windows)]
    #[test]
    #[ignore = "reads the real pointer of an interactive Windows desktop"]
    fn windows_reads_the_pointer() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _watcher = super::Watcher::start(tx).expect("reading the pointer");
        let shape = rx.blocking_recv().expect("a first shape");
        let opaque = shape
            .rgba
            .iter()
            .skip(3)
            .step_by(4)
            .filter(|&&a| a > 0)
            .count();
        println!(
            "pointer {}x{} hotspot ({}, {}), {opaque} visible pixels",
            shape.width, shape.height, shape.hot_x, shape.hot_y
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_renders_the_standard_pointers() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{IDC_ARROW, IDC_IBEAM};
        for (name, id) in [("arrow", IDC_ARROW), ("text", IDC_IBEAM)] {
            let shape = super::win::standard(id).expect("rendering a standard pointer");
            let alpha: Vec<u8> = shape.rgba.iter().skip(3).step_by(4).copied().collect();
            let opaque = alpha.iter().filter(|&&a| a == 255).count();
            let clear = alpha.iter().filter(|&&a| a == 0).count();
            println!(
                "{name}: {}x{} hotspot ({}, {}), {opaque} opaque and {clear} clear pixels",
                shape.width, shape.height, shape.hot_x, shape.hot_y
            );
            assert!(opaque > 20, "the {name} pointer should be visible");
            assert!(
                clear > alpha.len() / 2,
                "the {name} pointer is mostly clear"
            );
        }
    }

    #[test]
    fn scales_large_shapes_down_to_fit() {
        let argb = vec![0xff000000; 256 * 256];
        let shape = Shape::from_argb(256, 256, (200, 100), &argb).unwrap();
        assert_eq!((shape.width, shape.height), (64, 64));
        assert_eq!((shape.hot_x, shape.hot_y), (50, 25));
        assert!(shape.rgba.len() <= super::MAX_BYTES);
    }
}
