//! On-screen Identify markers matching Monitor Chooser's IdentificationWindow.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Once;

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject,
    DrawTextW, EndPaint, EnumDisplayMonitors, FW_BOLD, FillRect, GetMonitorInfoW, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowTextW, MSG, PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, SetTimer, ShowWindow,
    TranslateMessage, WM_DESTROY, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use super::config::Monitor;

const CLASS: &[u16] = &[
    b'C' as u16,
    b'L' as u16,
    b'C' as u16,
    b'h' as u16,
    b'o' as u16,
    b'o' as u16,
    b's' as u16,
    b'e' as u16,
    b'M' as u16,
    b'o' as u16,
    b'n' as u16,
    b'I' as u16,
    b'd' as u16,
    0,
];
const OVERLAY_MS: u32 = 2500;
const BG: COLORREF = 0x00_B8_6C_2B; // BGR selection blue
const FG: COLORREF = 0x00_FF_FF_FF;

/// Flash layout numbers on each active display for 2.5s (Monitor Chooser parity).
pub fn flash(monitors: &[Monitor]) {
    let labels = labels_by_desktop(monitors);
    if labels.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("choose-monitor-id".into())
        .spawn(move || show_overlays(labels));
}

fn labels_by_desktop(monitors: &[Monitor]) -> HashMap<String, String> {
    let mut labels: HashMap<String, Vec<u32>> = HashMap::new();
    for monitor in monitors
        .iter()
        .filter(|m| m.active && !m.desktop_name.is_empty())
    {
        labels
            .entry(monitor.desktop_name.to_ascii_lowercase())
            .or_default()
            .push(monitor.number);
    }
    labels
        .into_iter()
        .map(|(desktop, mut numbers)| {
            numbers.sort_unstable();
            numbers.dedup();
            let text = numbers
                .into_iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(" | ");
            (desktop, text)
        })
        .collect()
}

fn show_overlays(labels: HashMap<String, String>) {
    register_class();
    let screens = enumerate_screens();
    let mut hwnds = Vec::new();
    for screen in screens {
        let Some(text) = labels.get(&screen.device.to_ascii_lowercase()) else {
            continue;
        };
        let wide = wide_z(text);
        let width = (120i32).max(text.chars().count() as i32 * 34);
        let height = 100i32;
        let x = screen.work_left + (screen.work_width - width) / 2;
        let y = screen.work_top + (screen.work_height - height) / 2;
        // SAFETY: registered class; topmost tool popup without activation.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                CLASS.as_ptr(),
                wide.as_ptr(),
                WS_POPUP,
                x,
                y,
                width,
                height,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if !hwnd.is_null() {
            unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
            hwnds.push(hwnd);
        }
    }
    if hwnds.is_empty() {
        return;
    }
    // SAFETY: timer posts WM_TIMER to this thread's queue.
    unsafe { SetTimer(std::ptr::null_mut(), 1, OVERLAY_MS, None) };
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        if msg.message == WM_TIMER {
            for hwnd in &hwnds {
                unsafe { DestroyWindow(*hwnd) };
            }
            unsafe { PostQuitMessage(0) };
            continue;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn register_class() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let brush = unsafe { CreateSolidBrush(BG) };
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: std::ptr::null_mut(),
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: brush,
            lpszMenuName: std::ptr::null(),
            lpszClassName: CLASS.as_ptr(),
        };
        unsafe { RegisterClassW(&wc) };
    });
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => unsafe {
            let mut ps = std::mem::zeroed::<PAINTSTRUCT>();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut client = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            GetClientRect(hwnd, &mut client);
            let brush = CreateSolidBrush(BG);
            FillRect(hdc, &client, brush);
            DeleteObject(brush as *mut c_void);
            let mut title = [0u16; 64];
            let len = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
            if len > 0 {
                let font = CreateFontW(
                    48,
                    0,
                    0,
                    0,
                    FW_BOLD as i32,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    windows_sys::core::w!("Segoe UI"),
                );
                let old = SelectObject(hdc, font as *mut c_void);
                SetBkMode(hdc, TRANSPARENT as i32);
                SetTextColor(hdc, FG);
                DrawTextW(
                    hdc,
                    title.as_ptr(),
                    len,
                    &mut client,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                SelectObject(hdc, old);
                DeleteObject(font as *mut c_void);
            }
            EndPaint(hwnd, &ps);
            0
        },
        WM_DESTROY => 0,
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

struct ScreenInfo {
    device: String,
    work_left: i32,
    work_top: i32,
    work_width: i32,
    work_height: i32,
}

fn enumerate_screens() -> Vec<ScreenInfo> {
    let mut screens = Vec::new();
    // SAFETY: callback only pushes into `screens` while EnumDisplayMonitors runs.
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_monitor),
            &mut screens as *mut _ as LPARAM,
        );
    }
    screens
}

unsafe extern "system" fn enum_monitor(
    monitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> i32 {
    unsafe {
        let screens = &mut *(data as *mut Vec<ScreenInfo>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(
            monitor,
            &mut info as *mut MONITORINFOEXW as *mut MONITORINFO,
        ) == 0
        {
            return 1;
        }
        let device = utf16_nul(&info.szDevice);
        let work = info.monitorInfo.rcWork;
        screens.push(ScreenInfo {
            device,
            work_left: work.left,
            work_top: work.top,
            work_width: work.right - work.left,
            work_height: work.bottom - work.top,
        });
        1
    }
}

fn utf16_nul(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn wide_z(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
