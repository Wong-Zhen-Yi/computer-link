//! The host's monitors, so a viewer can capture one of them.
//!
//! Linux sessions otherwise copy the whole X screen. Windows and macOS capture
//! elements already take one output; listing them lets the viewer pick which.
//! An empty list, or no choice, keeps that default.

use crate::proto::{HostDisplay, HostDisplays};

/// One connected monitor, in the order [`list`] reports them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    pub index: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// The rectangle a chosen monitor occupies.
///
/// `x` and `y` are pointer coordinates (XTEST, the Windows virtual screen,
/// Quartz points). `capture_x` and `capture_y` are the same corner in the
/// framebuffer the capture element copies. They differ when a monitor sits at
/// a negative position: the pointer can go there, and the root drawable cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub capture_x: i32,
    pub capture_y: i32,
    pub width: u32,
    pub height: u32,
    pub index: u32,
}

impl Screen {
    fn to_proto(&self) -> HostDisplay {
        HostDisplay {
            index: self.index,
            name: self.name.clone(),
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
            primary: self.primary,
        }
    }
}

/// A short label for launcher menus. Windows device paths like `\\.\DISPLAY2`
/// become `Display 2`.
pub fn friendly_name(screen: &HostDisplay) -> String {
    for prefix in [r"\\.\DISPLAY", r"\\.\\DISPLAY"] {
        if let Some(rest) = screen.name.strip_prefix(prefix)
            && !rest.is_empty()
        {
            return format!("Display {rest}");
        }
    }
    screen.name.clone()
}

/// What a probe tells the viewer. `whole` is set where one capture can include
/// every screen (the X virtual screen).
pub fn report() -> HostDisplays {
    HostDisplays {
        screens: list().iter().map(Screen::to_proto).collect(),
        whole: cfg!(target_os = "linux"),
    }
}

/// The monitor `index` asks for. `None` when the viewer didn't choose, or
/// [`Area`] with a zero size when the index isn't in the layout, so a capture
/// element can still be asked for that output.
pub fn choose(index: Option<u32>) -> Option<Area> {
    let index = index?;
    let screens = list();
    if let Some(area) = area(&screens, Some(index)) {
        return Some(area);
    }
    log::warn!("monitor {index} is not in the layout; asking the capture element for that index");
    Some(Area {
        x: 0,
        y: 0,
        capture_x: 0,
        capture_y: 0,
        width: 0,
        height: 0,
        index,
    })
}

/// `index` among `screens`, or `None` when it isn't there or has no size.
pub fn area(screens: &[Screen], index: Option<u32>) -> Option<Area> {
    let screen = screens.iter().find(|screen| Some(screen.index) == index)?;
    if screen.width == 0 || screen.height == 0 {
        return None;
    }
    // A CRTC to the left of the origin is still inside the root drawable,
    // whose top-left is the top-left of the bounding box.
    let min_x = screens
        .iter()
        .map(|screen| screen.x)
        .min()
        .unwrap_or(0)
        .min(0);
    let min_y = screens
        .iter()
        .map(|screen| screen.y)
        .min()
        .unwrap_or(0)
        .min(0);
    Some(Area {
        x: screen.x,
        y: screen.y,
        capture_x: screen.x - min_x,
        capture_y: screen.y - min_y,
        width: screen.width,
        height: screen.height,
        index: screen.index,
    })
}

/// Fits a capture rectangle into a root drawable. A zero size means the whole
/// root. Coordinates the drawable can't include are pulled inside it.
#[cfg(any(target_os = "linux", test))]
pub fn clamp_capture(
    root_w: u32,
    root_h: u32,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
) -> (i32, i32, u32, u32) {
    if root_w == 0 || root_h == 0 {
        return (0, 0, 1, 1);
    }
    if w == 0 || h == 0 {
        return (0, 0, root_w, root_h);
    }
    let x = x.clamp(0, root_w.saturating_sub(1) as i32);
    let y = y.clamp(0, root_h.saturating_sub(1) as i32);
    let max_w = root_w - x as u32;
    let max_h = root_h - y as u32;
    (x, y, w.min(max_w).max(1), h.min(max_h).max(1))
}

/// A normalized `[0.0, 1.0]` pointer position as a pixel in `area`.
#[cfg(any(not(target_os = "macos"), test))]
pub fn pointer_pixel(x: f32, y: f32, area: Area) -> (i32, i32) {
    let w = area.width.max(1) as f32;
    let h = area.height.max(1) as f32;
    let px = area.x + (x.clamp(0.0, 1.0) * (w - 1.0)).round() as i32;
    let py = area.y + (y.clamp(0.0, 1.0) * (h - 1.0)).round() as i32;
    (px, py)
}

/// `MOUSEEVENTF_ABSOLUTE` coordinates (0..=65535) for a point on `monitor`
/// within the virtual screen `desktop`.
#[cfg(any(windows, test))]
pub fn windows_absolute(x: f32, y: f32, monitor: Area, desktop: Area) -> (i32, i32) {
    let (px, py) = pointer_pixel(x, y, monitor);
    let span = |pixel: i32, origin: i32, size: u32| {
        let size = (size.max(1) as f64 - 1.0).max(1.0);
        let norm = (f64::from(pixel) - f64::from(origin)) / size;
        (norm.clamp(0.0, 1.0) * 65535.0).round() as i32
    };
    (
        span(px, desktop.x, desktop.width),
        span(py, desktop.y, desktop.height),
    )
}

/// Connected monitors. Empty when this computer can't list them.
pub fn list() -> Vec<Screen> {
    match list_connected() {
        Ok(screens) => screens,
        Err(e) => {
            log::debug!("could not list monitors: {e:#}");
            Vec::new()
        }
    }
}

#[cfg(target_os = "linux")]
fn list_connected() -> anyhow::Result<Vec<Screen>> {
    use anyhow::Context;
    use x11rb::connection::Connection;
    use x11rb::protocol::randr::ConnectionExt as _;

    let (conn, screen_num) = x11rb::connect(None).context("cannot open the X display")?;
    let root = conn.setup().roots[screen_num].root;
    let resources = conn
        .randr_get_screen_resources_current(root)
        .context("XRandR is unavailable")?
        .reply()
        .context("XRandR did not answer")?;
    let primary = conn
        .randr_get_output_primary(root)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.output)
        .unwrap_or(0);
    let mut screens = Vec::new();
    for output in resources.outputs {
        let info = conn
            .randr_get_output_info(output, resources.config_timestamp)?
            .reply()?;
        if info.connection != x11rb::protocol::randr::Connection::CONNECTED || info.crtc == 0 {
            continue;
        }
        let crtc = conn
            .randr_get_crtc_info(info.crtc, resources.config_timestamp)?
            .reply()?;
        if crtc.width == 0 || crtc.height == 0 {
            continue;
        }
        let name = String::from_utf8_lossy(&info.name)
            .trim_matches('\0')
            .trim()
            .to_string();
        let index = screens.len() as u32;
        screens.push(Screen {
            index,
            name: if name.is_empty() {
                format!("Monitor {}", index + 1)
            } else {
                name
            },
            x: i32::from(crtc.x),
            y: i32::from(crtc.y),
            width: u32::from(crtc.width),
            height: u32::from(crtc.height),
            primary: output == primary,
        });
    }
    Ok(screens)
}

#[cfg(windows)]
fn list_connected() -> anyhow::Result<Vec<Screen>> {
    use std::sync::Mutex;
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

    let found = Mutex::new(Vec::<Screen>::new());
    unsafe extern "system" fn callback(
        monitor: HMONITOR,
        _: HDC,
        _: *mut windows_sys::Win32::Foundation::RECT,
        data: isize,
    ) -> i32 {
        // SAFETY: EnumDisplayMonitors passes `found` for this call only.
        // `cbSize` tells GetMonitorInfoW the buffer is a MONITORINFOEXW.
        unsafe {
            let list = &*(data as *const Mutex<Vec<Screen>>);
            let mut info = std::mem::MaybeUninit::<MONITORINFOEXW>::zeroed();
            (*info.as_mut_ptr()).monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(monitor, info.as_mut_ptr().cast::<MONITORINFO>()) == 0 {
                return 1;
            }
            let info = info.assume_init();
            let rect = info.monitorInfo.rcMonitor;
            let end = info
                .szDevice
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(info.szDevice.len());
            let name = String::from_utf16_lossy(&info.szDevice[..end]);
            let mut list = list.lock().unwrap_or_else(|e| e.into_inner());
            let index = list.len() as u32;
            list.push(Screen {
                index,
                name: if name.is_empty() {
                    format!("Monitor {}", index + 1)
                } else {
                    name
                },
                x: rect.left,
                y: rect.top,
                width: rect.right.saturating_sub(rect.left).max(0) as u32,
                height: rect.bottom.saturating_sub(rect.top).max(0) as u32,
                primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            });
        }
        1
    }
    // SAFETY: `callback` only writes through `found` for the duration of the call.
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(callback),
            &found as *const Mutex<Vec<Screen>> as isize,
        );
    }
    let screens = found.into_inner().unwrap_or_else(|e| e.into_inner());
    if !screens.is_empty() {
        return Ok(screens);
    }
    log::debug!("EnumDisplayMonitors returned no monitors; reading active CCD paths");
    Ok(crate::display_topology::active_capture_screens())
}

/// The virtual screen `MOUSEEVENTF_ABSOLUTE` is normalized across.
#[cfg(windows)]
pub fn virtual_desktop() -> Area {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    // SAFETY: these metrics take no pointer and don't change process state.
    let (x, y, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    Area {
        x,
        y,
        capture_x: x,
        capture_y: y,
        width: width.max(1) as u32,
        height: height.max(1) as u32,
        index: 0,
    }
}

#[cfg(target_os = "macos")]
fn list_connected() -> anyhow::Result<Vec<Screen>> {
    use core_graphics::display::CGDisplay;

    let main = CGDisplay::main().id;
    let ids = CGDisplay::active_displays().unwrap_or_default();
    let mut screens = Vec::new();
    for id in ids {
        let bounds = CGDisplay::new(id).bounds();
        let width = bounds.size.width.round();
        let height = bounds.size.height.round();
        if width < 1.0 || height < 1.0 {
            continue;
        }
        let index = screens.len() as u32;
        let primary = id == main;
        screens.push(Screen {
            index,
            name: if primary {
                "Main display".to_string()
            } else {
                format!("Display {}", index + 1)
            },
            x: bounds.origin.x.round() as i32,
            y: bounds.origin.y.round() as i32,
            width: width as u32,
            height: height as u32,
            primary,
        });
    }
    Ok(screens)
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn list_connected() -> anyhow::Result<Vec<Screen>> {
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(
        index: u32,
        name: &str,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        primary: bool,
    ) -> Screen {
        Screen {
            index,
            name: name.into(),
            x,
            y,
            width,
            height,
            primary,
        }
    }

    #[test]
    fn a_monitor_keeps_its_pointer_position_and_shifts_into_the_drawable() {
        let screens = vec![
            screen(0, "left", -1920, 0, 1920, 1080, false),
            screen(1, "main", 0, 0, 1920, 1080, true),
        ];
        let left = area(&screens, Some(0)).unwrap();
        assert_eq!(
            (left.x, left.y, left.capture_x, left.capture_y),
            (-1920, 0, 0, 0)
        );
        assert_eq!((left.width, left.height, left.index), (1920, 1080, 0));
        let main = area(&screens, Some(1)).unwrap();
        assert_eq!((main.x, main.capture_x), (0, 1920));
        assert!(area(&screens, None).is_none());
        assert!(area(&screens, Some(2)).is_none());
    }

    #[test]
    fn non_negative_layouts_use_the_same_origin_for_the_pointer_and_the_capture() {
        let screens = vec![
            screen(0, "HDMI-0", 0, 0, 1920, 1080, true),
            screen(1, "DP-1", 1920, 0, 2560, 1440, false),
        ];
        let right = area(&screens, Some(1)).unwrap();
        assert_eq!(
            (right.x, right.capture_x, right.y, right.capture_y),
            (1920, 1920, 0, 0)
        );
        assert_eq!(pointer_pixel(0.0, 0.0, right), (1920, 0));
        assert_eq!(pointer_pixel(1.0, 1.0, right), (1920 + 2559, 1439));
    }

    #[test]
    fn windows_absolute_maps_a_monitor_into_its_part_of_the_virtual_screen() {
        let desktop = Area {
            x: 0,
            y: 0,
            capture_x: 0,
            capture_y: 0,
            width: 3840,
            height: 1080,
            index: 0,
        };
        let right = Area {
            x: 1920,
            y: 0,
            capture_x: 1920,
            capture_y: 0,
            width: 1920,
            height: 1080,
            index: 1,
        };
        let (dx, dy) = windows_absolute(0.0, 0.0, right, desktop);
        assert!((32000..33500).contains(&dx), "{dx}");
        assert_eq!(dy, 0);
        assert_eq!(windows_absolute(0.0, 0.0, desktop, desktop), (0, 0));
        assert_eq!(windows_absolute(1.0, 1.0, desktop, desktop), (65535, 65535));
    }

    #[test]
    fn friendly_name_shortens_windows_device_paths() {
        let screen = HostDisplay {
            index: 1,
            name: r"\\.\DISPLAY3".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: false,
        };
        assert_eq!(friendly_name(&screen), "Display 3");
        let linux = HostDisplay {
            name: "HDMI-0".into(),
            ..screen.clone()
        };
        assert_eq!(friendly_name(&linux), "HDMI-0");
    }

    /// Needs the signed-in desktop's display. Prints the monitors a probe would report.
    #[test]
    #[ignore = "needs the desktop's display"]
    fn lists_the_connected_monitors() {
        let screens = list();
        assert!(!screens.is_empty(), "no monitors were found");
        assert!(
            screens
                .iter()
                .any(|screen| screen.width > 0 && screen.height > 0)
        );
    }

    #[test]
    fn clamp_capture_pulls_a_rectangle_inside_the_root() {
        assert_eq!(clamp_capture(1920, 1080, 0, 0, 0, 0), (0, 0, 1920, 1080));
        assert_eq!(
            clamp_capture(1920, 1080, 100, 50, 800, 600),
            (100, 50, 800, 600)
        );
        assert_eq!(
            clamp_capture(1920, 1080, 1800, 1000, 400, 400),
            (1800, 1000, 120, 80)
        );
        assert_eq!(clamp_capture(1920, 1080, -10, -4, 100, 80), (0, 0, 100, 80));
        assert_eq!(clamp_capture(0, 0, 0, 0, 10, 10), (0, 0, 1, 1));
    }
}
