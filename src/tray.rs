//! The Windows notification-area (tray) icon that the background host shows
//! while it runs. It shows the host's state and offers Open Computer Link,
//! Choose Monitor presets, and Stop hosting. Double-clicking it opens Computer
//! Link. Ctrl+Shift+M cycles the next Choose Monitor preset.
//!
//! The icon lives on its own thread, which runs the Win32 message loop that
//! `tray-icon` needs. A timer wakes the loop to check for menu clicks and
//! state changes.

use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::thread::JoinHandle;

use tokio::sync::{oneshot, watch};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_CONTROL, MOD_SHIFT, RegisterHotKey, UnregisterHotKey,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    HWND_MESSAGE, MSG, PostThreadMessageW, RegisterClassW, SetTimer, TranslateMessage, WM_HOTKEY,
    WM_POWERBROADCAST, WM_QUIT, WNDCLASSW, WS_OVERLAPPED,
};

use crate::display_topology::{self, DisplayCommand};
use crate::hosting::State;

const ICON: &[u8] = include_bytes!("../chrome-extension/icons/32.png");
const DETACHED_PROCESS: u32 = 0x0000_0008;
const NEXT_PRESET_HOTKEY_ID: i32 = 0x4d43; // 'MC'
/// Virtual-key code for M.
const VK_M: u32 = 0x4D;
const PBT_APMRESUMEAUTOMATIC: usize = 0x12;
const PBT_APMRESUMESUSPEND: usize = 0x07;

/// Removes the icon when dropped.
pub struct Tray {
    thread: u32,
    join: Option<JoinHandle<()>>,
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: posting to a thread ID is harmless if the thread has exited.
        unsafe { PostThreadMessageW(self.thread, WM_QUIT, 0, 0) };
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Shows the icon. `stop` fires when the user picks Stop hosting. Returns
/// `None` if the icon could not be shown; hosting carries on without it.
pub fn spawn(state: watch::Receiver<State>, stop: oneshot::Sender<()>) -> Option<Tray> {
    let (ready, started) = std::sync::mpsc::channel();
    let join = std::thread::Builder::new()
        .name("tray".into())
        .spawn(move || {
            // SAFETY: no preconditions.
            let thread = unsafe { GetCurrentThreadId() };
            match Icons::new() {
                Ok(icons) => {
                    let _ = ready.send(Some(thread));
                    run(icons, state, stop);
                }
                Err(e) => {
                    log::warn!("could not show the tray icon: {e:#}");
                    let _ = ready.send(None);
                }
            }
        })
        .inspect_err(|e| log::warn!("could not start the tray icon: {e}"))
        .ok()?;
    match started.recv() {
        Ok(Some(thread)) => Some(Tray {
            thread,
            join: Some(join),
        }),
        _ => {
            let _ = join.join();
            None
        }
    }
}

struct Icons {
    tray: TrayIcon,
    status: MenuItem,
    open: MenuItem,
    next_preset: MenuItem,
    presets: Submenu,
    stop: MenuItem,
    /// Menu id → preset name for Choose Monitor entries.
    preset_ids: HashMap<String, String>,
}

impl Icons {
    fn new() -> anyhow::Result<Self> {
        let _ = display_topology::import_monitor_chooser_presets_if_empty();
        let status = MenuItem::new(describe(&State::Starting), false, None);
        let open = MenuItem::new("Open Computer Link", true, None);
        let next_preset = MenuItem::new("Next monitor preset\tCtrl+Shift+M", true, None);
        let presets = Submenu::new("Monitor presets", true);
        let stop = MenuItem::new("Stop hosting", true, None);
        let menu = Menu::new();
        menu.append_items(&[
            &status,
            &PredefinedMenuItem::separator(),
            &open,
            &next_preset,
            &presets,
            &PredefinedMenuItem::separator(),
            &stop,
        ])?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(tooltip(&State::Starting))
            .with_icon(icon()?)
            .build()?;
        let mut icons = Self {
            tray,
            status,
            open,
            next_preset,
            presets,
            stop,
            preset_ids: HashMap::new(),
        };
        icons.refresh_presets();
        Ok(icons)
    }

    fn refresh_presets(&mut self) {
        while !self.presets.items().is_empty() {
            let _ = self.presets.remove_at(0);
        }
        self.preset_ids.clear();
        let state = match display_topology::execute(DisplayCommand::Status) {
            Ok(state) => state,
            Err(e) => {
                log::debug!("could not list Choose Monitor presets for the tray: {e:#}");
                let empty = MenuItem::new("No presets yet", false, None);
                let _ = self.presets.append(&empty);
                return;
            }
        };
        if state.presets.is_empty() {
            let empty = MenuItem::new("No presets yet", false, None);
            let _ = self.presets.append(&empty);
            return;
        }
        for preset in &state.presets {
            let active = state.active_preset.eq_ignore_ascii_case(&preset.name);
            let item = CheckMenuItem::new(&preset.name, true, active, None);
            self.preset_ids
                .insert(item.id().as_ref().to_owned(), preset.name.clone());
            let _ = self.presets.append(&item);
        }
    }
}

fn run(mut icons: Icons, mut state: watch::Receiver<State>, stop: oneshot::Sender<()>) {
    let mut stop = Some(stop);
    let notify_hwnd = register_hotkey_and_notify_window();
    // SAFETY: a thread timer with no window posts WM_TIMER to this thread's
    // queue, which the loop below reads.
    unsafe { SetTimer(std::ptr::null_mut(), 0, 1000, None) };
    // SAFETY: MSG is plain data, and the loop follows the usual Win32 pattern.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        if msg.message == WM_HOTKEY && msg.wParam as i32 == NEXT_PRESET_HOTKEY_ID {
            cycle_next_preset(&mut icons);
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            let id = event.id.as_ref();
            if id == icons.open.id().as_ref() {
                open_launcher();
            } else if id == icons.next_preset.id().as_ref() {
                cycle_next_preset(&mut icons);
            } else if id == icons.stop.id().as_ref()
                && let Some(stop) = stop.take()
            {
                let _ = stop.send(());
                icons.status.set_text("Stopping…");
                icons.stop.set_enabled(false);
            } else if let Some(name) = icons.preset_ids.get(id).cloned() {
                apply_preset(&name);
                icons.refresh_presets();
            }
        }
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = event
            {
                open_launcher();
            }
        }
        if stop.is_some() && state.has_changed().unwrap_or(false) {
            let current = state.borrow_and_update().clone();
            icons.status.set_text(describe(&current));
            let _ = icons.tray.set_tooltip(Some(tooltip(&current)));
        }
    }
    // SAFETY: matches RegisterHotKey / CreateWindowExW below.
    unsafe {
        UnregisterHotKey(std::ptr::null_mut(), NEXT_PRESET_HOTKEY_ID);
        if let Some(hwnd) = notify_hwnd {
            DestroyWindow(hwnd);
        }
    };
}

fn cycle_next_preset(icons: &mut Icons) {
    let Ok(state) = display_topology::execute(DisplayCommand::Status) else {
        return;
    };
    let Some(name) = next_preset_name(&state) else {
        return;
    };
    apply_preset(&name);
    icons.refresh_presets();
}

fn next_preset_name(state: &display_topology::DisplayState) -> Option<String> {
    if state.presets.len() < 2 {
        return None;
    }
    let connected: std::collections::HashSet<_> = state
        .monitors
        .iter()
        .map(|m| m.path.to_ascii_lowercase())
        .collect();
    let current = state
        .presets
        .iter()
        .position(|p| p.name.eq_ignore_ascii_case(&state.active_preset))
        .unwrap_or(usize::MAX);
    for step in 1..=state.presets.len() {
        let index = current
            .wrapping_add(step)
            .checked_rem(state.presets.len())
            .unwrap_or(0);
        let preset = &state.presets[index];
        if preset
            .paths
            .iter()
            .all(|path| connected.contains(&path.to_ascii_lowercase()))
        {
            return Some(preset.name.clone());
        }
    }
    None
}

fn apply_preset(name: &str) {
    match display_topology::execute(DisplayCommand::Preset {
        name: name.to_owned(),
    }) {
        Ok(state) => {
            if !state.message.is_empty() {
                log::info!("Choose Monitor: {}", state.message);
            }
        }
        Err(e) => log::warn!("Choose Monitor preset failed: {e:#}"),
    }
}

fn schedule_wake_restore() {
    match display_topology::execute(DisplayCommand::RestoreWake) {
        Ok(state) => {
            if !state.message.is_empty() {
                log::info!("Choose Monitor: {}", state.message);
            }
        }
        Err(e) => log::debug!("Choose Monitor wake restore: {e:#}"),
    }
}

fn register_hotkey_and_notify_window() -> Option<HWND> {
    // Register Ctrl+Shift+M on the thread (NULL hwnd) so it works without focus.
    // SAFETY: MOD_CONTROL|MOD_SHIFT and VK_M are valid hotkey args.
    let registered = unsafe {
        RegisterHotKey(
            std::ptr::null_mut(),
            NEXT_PRESET_HOTKEY_ID,
            (MOD_CONTROL | MOD_SHIFT) as HOT_KEY_MODIFIERS,
            VK_M,
        )
    };
    if registered == 0 {
        log::warn!("could not register Ctrl+Shift+M for Choose Monitor");
    }
    // SAFETY: message-only window receives power/display change broadcasts.
    unsafe { create_message_window() }
}

unsafe fn create_message_window() -> Option<HWND> {
    let class = windows_sys::core::w!("ComputerLinkTrayNotify");
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(notify_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: std::ptr::null_mut(),
        hIcon: std::ptr::null_mut(),
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class,
    };
    // SAFETY: message-only window; class and window are created for this process.
    unsafe {
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class,
            windows_sys::core::w!(""),
            WS_OVERLAPPED,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        if hwnd.is_null() { None } else { Some(hwnd) }
    }
}

unsafe extern "system" fn notify_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_POWERBROADCAST
            && (wparam == PBT_APMRESUMEAUTOMATIC || wparam == PBT_APMRESUMESUSPEND)
        {
            schedule_wake_restore();
            return 1;
        }
        // Do not RestoreWake on every WM_DISPLAYCHANGE: that fights intentional
        // layout edits in Windows Settings or other apps. Cable reconnect after
        // sleep is covered by the power-resume path above; tray presets remain.
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

fn describe(state: &State) -> String {
    match state {
        State::Stopped => "Hosting stopped".into(),
        State::Starting => "Starting host…".into(),
        State::Waiting(_) => "Waiting for Tailscale".into(),
        State::Ready(address) => format!("Ready at {address}"),
        State::Busy(who) => format!("In a session with {who}"),
        State::Blocked(_) => "Hosting blocked. Open Computer Link for details".into(),
    }
}

/// Windows cuts tooltips at 127 characters.
fn tooltip(state: &State) -> String {
    let text = format!("Computer Link: {}", describe(state));
    text.chars().take(120).collect()
}

fn open_launcher() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if let Err(e) = std::process::Command::new(exe)
        .arg("gui")
        .creation_flags(DETACHED_PROCESS)
        .spawn()
    {
        log::warn!("could not open Computer Link: {e}");
    }
}

fn icon() -> anyhow::Result<Icon> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(ICON));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info()?;
    let mut buf = vec![0; reader.output_buffer_size().unwrap_or_default()];
    let info = reader.next_frame(&mut buf)?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => buf
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[g, a]| [g, g, g, a])
            .collect(),
        other => anyhow::bail!("unexpected icon format {other:?}"),
    };
    Ok(Icon::from_rgba(rgba, info.width, info.height)?)
}
