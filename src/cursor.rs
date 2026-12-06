//! The host's pointer shape, for a viewer that draws the pointer itself.
//!
//! Drawing the pointer into the video makes it trail the viewer's hand by a
//! full round trip. Instead the host leaves it out of the picture and sends
//! each new shape (`proto::Cursor`), which the viewer sets as its window's
//! cursor, so the pointer moves as fast as a local one. Only X11 hosts can do
//! this so far; elsewhere `Watcher::start` fails and the pointer stays in the
//! video.

#[cfg(any(target_os = "linux", test))]
use std::hash::{Hash, Hasher};

use anyhow::Result;
use tokio::sync::mpsc;

/// The largest shape sent, in bytes of RGBA, so it fits in one message.
/// Bigger shapes are scaled down.
#[cfg(any(target_os = "linux", test))]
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

#[cfg(any(target_os = "linux", test))]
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

#[cfg(any(target_os = "linux", test))]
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
    #[cfg(target_os = "linux")]
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    #[cfg(target_os = "linux")]
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl Watcher {
    pub fn start(shapes: mpsc::UnboundedSender<Shape>) -> Result<Self> {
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
        let first = shape(&x11)?;

        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let stop = stop.clone();
            move || {
                let mut last = None;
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
                if !send(first) {
                    return;
                }
                while !stop.load(Ordering::Acquire) {
                    // x11rb reads events off the socket while it waits for a
                    // reply, so one can already be queued with nothing left
                    // to read. Only wait on the socket once the queue is empty.
                    let mut changed = false;
                    loop {
                        match x11.poll_for_event() {
                            Ok(Some(x11rb::protocol::Event::XfixesCursorNotify(_))) => {
                                changed = true
                            }
                            Ok(Some(_)) => {}
                            Ok(None) => break,
                            Err(e) => {
                                log::debug!("pointer shapes stopped: {e}");
                                return;
                            }
                        }
                    }
                    if !changed {
                        readable(&x11, 100);
                        continue;
                    }
                    // Xorg refuses this connection the image of a cursor whose
                    // owner has gone (`xsetroot` does that), but serves a new one.
                    let shape = shape(&x11).or_else(|e| {
                        log::trace!("reading the pointer again on a new connection: {e:#}");
                        let (fresh, _) = x11rb::connect(None)?;
                        fresh.xfixes_query_version(4, 0)?.reply()?;
                        shape(&fresh)
                    });
                    if !send(shape.ok().flatten()) {
                        return;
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

/// The pointer's current image.
#[cfg(target_os = "linux")]
fn shape(x11: &impl x11rb::connection::Connection) -> Result<Option<Shape>> {
    use x11rb::protocol::xfixes::ConnectionExt as _;
    let image = x11.xfixes_get_cursor_image()?.reply()?;
    Ok(Shape::from_argb(
        image.width.into(),
        image.height.into(),
        (image.xhot.into(), image.yhot.into()),
        &image.cursor_image,
    ))
}

/// Waits up to `ms` for the X connection to have something to read.
#[cfg(target_os = "linux")]
fn readable(x11: &x11rb::rust_connection::RustConnection, ms: i32) {
    use std::os::fd::AsRawFd;
    let mut fd = libc::pollfd {
        fd: x11.stream().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd for the duration of the call.
    unsafe { libc::poll(&mut fd, 1, ms) };
}

#[cfg(target_os = "linux")]
impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl Watcher {
    pub fn start(_shapes: mpsc::UnboundedSender<Shape>) -> Result<Self> {
        anyhow::bail!("pointer shapes are only read on X11 hosts")
    }
}

#[cfg(test)]
mod tests {
    use super::Shape;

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

    #[test]
    fn scales_large_shapes_down_to_fit() {
        let argb = vec![0xff000000; 256 * 256];
        let shape = Shape::from_argb(256, 256, (200, 100), &argb).unwrap();
        assert_eq!((shape.width, shape.height), (64, 64));
        assert_eq!((shape.hot_x, shape.hot_y), (50, 25));
        assert!(shape.rgba.len() <= super::MAX_BYTES);
    }
}
