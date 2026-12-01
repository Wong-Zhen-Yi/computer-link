//! The Windows notification-area (tray) icon that the background host shows
//! while it runs. It shows the host's state and offers Open Computer Link and Stop
//! hosting. Double-clicking it opens Computer Link.
//!
//! The icon lives on its own thread, which runs the Win32 message loop that
//! `tray-icon` needs. A timer wakes the loop to check for menu clicks and
//! state changes.

use std::os::windows::process::CommandExt;
use std::thread::JoinHandle;

use tokio::sync::{oneshot, watch};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, SetTimer, TranslateMessage, WM_QUIT,
};

use crate::hosting::State;

const ICON: &[u8] = include_bytes!("../chrome-extension/icons/32.png");
const DETACHED_PROCESS: u32 = 0x0000_0008;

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
    stop: MenuItem,
}

impl Icons {
    fn new() -> anyhow::Result<Self> {
        let status = MenuItem::new(describe(&State::Starting), false, None);
        let open = MenuItem::new("Open Computer Link", true, None);
        let stop = MenuItem::new("Stop hosting", true, None);
        let menu = Menu::new();
        menu.append_items(&[&status, &PredefinedMenuItem::separator(), &open, &stop])?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(tooltip(&State::Starting))
            .with_icon(icon()?)
            .build()?;
        Ok(Self {
            tray,
            status,
            open,
            stop,
        })
    }
}

fn run(icons: Icons, mut state: watch::Receiver<State>, stop: oneshot::Sender<()>) {
    let mut stop = Some(stop);
    // SAFETY: a thread timer with no window posts WM_TIMER to this thread's
    // queue, which the loop below reads.
    unsafe { SetTimer(std::ptr::null_mut(), 0, 300, None) };
    // SAFETY: MSG is plain data, and the loop follows the usual Win32 pattern.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == *icons.open.id() {
                open_launcher();
            } else if event.id == *icons.stop.id()
                && let Some(stop) = stop.take()
            {
                let _ = stop.send(());
                icons.status.set_text("Stopping…");
                icons.stop.set_enabled(false);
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
