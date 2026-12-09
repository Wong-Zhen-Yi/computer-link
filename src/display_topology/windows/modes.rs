//! EnumDisplaySettingsEx / ChangeDisplaySettingsEx for resolution and Hz.

use anyhow::{Result, ensure};
use windows_sys::Win32::Graphics::Gdi::{
    CDS_TEST, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL, ENUM_CURRENT_SETTINGS,
    EnumDisplaySettingsExW,
};

use super::super::DisplayModeInfo;

const INTERLACED: u32 = 2;
const DM_BITSPERPEL: u32 = 0x0004_0000;
const DM_PELSWIDTH: u32 = 0x0008_0000;
const DM_PELSHEIGHT: u32 = 0x0010_0000;
const DM_DISPLAYFLAGS: u32 = 0x0020_0000;
const DM_DISPLAYFREQUENCY: u32 = 0x0040_0000;
const DM_DISPLAYORIENTATION: u32 = 0x0000_0080;

#[derive(Clone)]
pub struct DisplayMode {
    pub info: DisplayModeInfo,
    pub native: DEVMODEW,
}

/// Ranked modes for a GDI device name (`\\.\DISPLAYn`).
pub fn read(desktop_name: &str) -> Vec<DisplayMode> {
    if desktop_name.is_empty() {
        return Vec::new();
    }
    let wide = wide_z(desktop_name);
    let mut modes = Vec::new();
    for index in 0u32.. {
        let mut mode = empty_devmode();
        // SAFETY: EnumDisplaySettingsExW with a NUL-terminated device name.
        let ok = unsafe { EnumDisplaySettingsExW(wide.as_ptr(), index, &mut mode, 0) };
        if ok == 0 {
            break;
        }
        if mode.dmPelsWidth > 0
            && mode.dmPelsHeight > 0
            && mode.dmDisplayFrequency > 1
            && mode.dmBitsPerPel >= 32
        {
            modes.push(from_devmode(mode));
        }
    }
    rank(modes)
}

pub fn rank(modes: Vec<DisplayMode>) -> Vec<DisplayMode> {
    let mut best: Vec<DisplayMode> = Vec::new();
    for mode in modes {
        if let Some(existing) = best.iter_mut().find(|m| {
            m.info.width == mode.info.width
                && m.info.height == mode.info.height
                && m.info.hz == mode.info.hz
                && m.info.interlaced == mode.info.interlaced
        }) {
            if mode.native.dmBitsPerPel > existing.native.dmBitsPerPel {
                *existing = mode;
            }
        } else {
            best.push(mode);
        }
    }
    best.sort_by(|a, b| {
        let area_a = (a.info.width as u64) * (a.info.height as u64);
        let area_b = (b.info.width as u64) * (b.info.height as u64);
        area_b
            .cmp(&area_a)
            .then(b.info.width.cmp(&a.info.width))
            .then(b.info.hz.cmp(&a.info.hz))
            .then(a.info.interlaced.cmp(&b.info.interlaced))
    });
    best
}

pub fn preferred(modes: Vec<DisplayMode>, native_w: u32, native_h: u32) -> Vec<DisplayMode> {
    let mut ranked = rank(modes);
    ranked.sort_by(|a, b| {
        let a_native = native_w > 0 && a.info.width == native_w && a.info.height == native_h;
        let b_native = native_w > 0 && b.info.width == native_w && b.info.height == native_h;
        b_native
            .cmp(&a_native)
            .then(a.info.interlaced.cmp(&b.info.interlaced))
    });
    ranked
}

pub fn is_current(desktop_name: &str, selected: &DisplayMode) -> bool {
    read_current(desktop_name).is_some_and(|current| same_mode(&current, selected))
}

pub fn change(desktop_name: &str, selected: &DisplayMode, validate_only: bool) -> Result<()> {
    let wide = wide_z(desktop_name);
    let mut mode = selected.native;
    mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    mode.dmDriverExtra = 0;
    mode.dmFields = DM_BITSPERPEL
        | DM_PELSWIDTH
        | DM_PELSHEIGHT
        | DM_DISPLAYFLAGS
        | DM_DISPLAYFREQUENCY
        | (mode.dmFields & DM_DISPLAYORIENTATION);
    let flags = if validate_only { CDS_TEST } else { 0 };
    // SAFETY: ChangeDisplaySettingsExW with a filled DEVMODEW.
    let result = unsafe {
        ChangeDisplaySettingsExW(
            wide.as_ptr(),
            &mode,
            std::ptr::null_mut(),
            flags,
            std::ptr::null(),
        )
    };
    ensure!(
        result == DISP_CHANGE_SUCCESSFUL,
        "Windows rejected this display mode ({result})"
    );
    Ok(())
}

/// Prefer the panel's native resolution at the fastest progressive rate.
pub fn use_native_supported(desktop_name: &str, native_w: u32, native_h: u32) -> Result<()> {
    if native_w == 0 || native_h == 0 {
        return Ok(());
    }
    let current = read_current(desktop_name);
    for mode in preferred(read(desktop_name), native_w, native_h)
        .into_iter()
        .filter(|m| m.info.width == native_w && m.info.height == native_h)
    {
        if current.as_ref().is_some_and(|c| same_mode(c, &mode)) {
            return Ok(());
        }
        if change(desktop_name, &mode, true).is_ok() && change(desktop_name, &mode, false).is_ok() {
            return Ok(());
        }
    }
    Ok(())
}

fn read_current(desktop_name: &str) -> Option<DisplayMode> {
    let wide = wide_z(desktop_name);
    let mut mode = empty_devmode();
    // SAFETY: ENUM_CURRENT_SETTINGS reads the active mode.
    let ok = unsafe { EnumDisplaySettingsExW(wide.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode, 0) };
    (ok != 0).then(|| from_devmode(mode))
}

fn same_mode(a: &DisplayMode, b: &DisplayMode) -> bool {
    a.info.width == b.info.width
        && a.info.height == b.info.height
        && a.info.hz == b.info.hz
        && a.info.interlaced == b.info.interlaced
}

fn from_devmode(mode: DEVMODEW) -> DisplayMode {
    DisplayMode {
        info: DisplayModeInfo {
            width: mode.dmPelsWidth,
            height: mode.dmPelsHeight,
            hz: mode.dmDisplayFrequency,
            interlaced: (unsafe { mode.Anonymous2.dmDisplayFlags } & INTERLACED) != 0,
        },
        native: mode,
    }
}

fn empty_devmode() -> DEVMODEW {
    let mut mode: DEVMODEW = unsafe { std::mem::zeroed() };
    mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    mode
}

fn wide_z(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn find_mode(
    desktop_name: &str,
    width: u32,
    height: u32,
    hz: u32,
    interlaced: bool,
) -> Result<DisplayMode> {
    read(desktop_name)
        .into_iter()
        .find(|m| {
            m.info.width == width
                && m.info.height == height
                && m.info.hz == hz
                && m.info.interlaced == interlaced
        })
        .ok_or_else(|| anyhow::anyhow!("The driver no longer offers that mode."))
}
