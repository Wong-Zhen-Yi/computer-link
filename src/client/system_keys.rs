//! Sends this computer's own window-switching shortcuts (Alt+Tab, the Windows
//! key, Cmd+Tab, …) to the host instead of letting the local desktop act on
//! them.
//!
//! The local operating system handles these shortcuts before any window sees
//! them, so the session window has to take the keyboard from it:
//!
//! - Windows: a low-level keyboard hook (`WH_KEYBOARD_LL`) on the event loop's
//!   thread swallows the system combinations while the session window is in
//!   front and hands them to the session.
//! - Linux X11: an active keyboard grab (`XGrabKeyboard`) on winit's own
//!   display connection, so the window manager's passive grabs for Alt+Tab
//!   and friends cannot fire and the keys arrive as ordinary window events.
//! - macOS: a session event tap swallows Cmd+Tab, Cmd+` and Cmd+Space while
//!   Computer Link is the active app. It needs Accessibility permission.
//!
//! [`SystemKeys`] decides when the grab applies; `Ctrl+Alt+K` flips it for
//! the session until the window next enters or leaves fullscreen. All
//! `Ctrl+Alt+*` viewer shortcuts keep working while it is on.

use std::sync::Arc;

use winit::keyboard::KeyCode;
use winit::window::Window;

/// When the session window takes the local desktop's own shortcuts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum SystemKeys {
    /// While the session window is fullscreen and in front.
    #[default]
    Fullscreen,
    /// Whenever the session window is in front.
    Always,
    /// Never: Alt+Tab and the Windows key always act on this computer.
    Never,
}

impl SystemKeys {
    pub const fn as_arg(self) -> &'static str {
        match self {
            Self::Fullscreen => "fullscreen",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    pub fn from_arg(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "fullscreen" => Some(Self::Fullscreen),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Fullscreen => "In fullscreen",
            Self::Always => "Always",
            Self::Never => "Never",
        }
    }

    const fn applies(self, fullscreen: bool) -> bool {
        match self {
            Self::Fullscreen => fullscreen,
            Self::Always => true,
            Self::Never => false,
        }
    }
}

/// Decides whether the session window should hold the system shortcuts right
/// now, from the chosen [`SystemKeys`], window state and `Ctrl+Alt+K`.
pub(super) struct Policy {
    mode: SystemKeys,
    view_only: bool,
    /// Set by `Ctrl+Alt+K`; cleared when the window enters or leaves fullscreen.
    toggled: Option<bool>,
    fullscreen: Option<bool>,
}

impl Policy {
    pub(super) fn new(mode: SystemKeys, view_only: bool) -> Self {
        Self {
            mode,
            view_only,
            toggled: None,
            fullscreen: None,
        }
    }

    fn note_fullscreen(&mut self, fullscreen: bool) {
        if self.fullscreen != Some(fullscreen) {
            self.fullscreen = Some(fullscreen);
            self.toggled = None;
        }
    }

    fn chosen(&self, fullscreen: bool) -> bool {
        self.toggled.unwrap_or(self.mode.applies(fullscreen))
    }

    /// Whether to hold the system shortcuts for a window in this state.
    pub(super) fn wants(&mut self, focused: bool, fullscreen: bool) -> bool {
        self.note_fullscreen(fullscreen);
        !self.view_only && focused && self.chosen(fullscreen)
    }

    /// Handles `Ctrl+Alt+K`. Returns the new choice, or `None` in view-only
    /// sessions, which never send keys.
    pub(super) fn toggle(&mut self, fullscreen: bool) -> Option<bool> {
        if self.view_only {
            return None;
        }
        self.note_fullscreen(fullscreen);
        let on = !self.chosen(fullscreen);
        self.toggled = Some(on);
        Some(on)
    }
}

/// Receives the keys a hook or tap took from the local desktop.
pub(super) type KeySink = Arc<dyn Fn(KeyCode, bool) + Send + Sync>;

/// What to do with one key event the hook or tap saw.
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
enum Verdict {
    /// Let the local desktop have it.
    Pass,
    /// Hide it from the local desktop and don't forward it (a held key repeating).
    Swallow,
    /// Hide it from the local desktop and send this transition to the host.
    Forward(KeyCode, bool),
}

/// The keys the hook or tap took, so their key-ups are taken too and keys
/// that were already down when the grab started keep reaching the desktop.
#[derive(Default)]
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
struct Taken {
    keys: Vec<(u32, KeyCode)>,
}

#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
impl Taken {
    /// `raw` is the platform key code, `system` the key to forward if this is
    /// one of the shortcuts to take, and `active` whether the session window
    /// is in front.
    fn key(&mut self, raw: u32, down: bool, system: Option<KeyCode>, active: bool) -> Verdict {
        let held = self.keys.iter().position(|&(k, _)| k == raw);
        match (down, held) {
            (false, Some(i)) => Verdict::Forward(self.keys.swap_remove(i).1, false),
            (false, None) => Verdict::Pass,
            (true, Some(_)) => Verdict::Swallow,
            (true, None) => match system {
                Some(code) if active => {
                    self.keys.push((raw, code));
                    Verdict::Forward(code, true)
                }
                _ => Verdict::Pass,
            },
        }
    }

    /// Forgets the held keys and returns them, so the host can release them.
    fn release_all(&mut self) -> Vec<KeyCode> {
        self.keys.drain(..).map(|(_, code)| code).collect()
    }
}

/// The Windows virtual keys the hook takes. The modifiers themselves pass
/// through, so winit's modifier state and the `Ctrl+Alt+*` shortcuts keep
/// working; only the key that completes a system shortcut is taken.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_system_key(vk: u32, alt: bool, ctrl: bool) -> Option<KeyCode> {
    const VK_TAB: u32 = 0x09;
    const VK_ESCAPE: u32 = 0x1B;
    const VK_SPACE: u32 = 0x20;
    const VK_LWIN: u32 = 0x5B;
    const VK_RWIN: u32 = 0x5C;
    const VK_F4: u32 = 0x73;
    match vk {
        // The Start menu and every Win+key shortcut: with the Windows key
        // hidden, Win+D and friends reach the window as plain keys.
        VK_LWIN => Some(KeyCode::SuperLeft),
        VK_RWIN => Some(KeyCode::SuperRight),
        VK_TAB if alt => Some(KeyCode::Tab),
        // Alt+Esc, Ctrl+Esc and Ctrl+Shift+Esc.
        VK_ESCAPE if alt || ctrl => Some(KeyCode::Escape),
        // The window menu.
        VK_SPACE if alt => Some(KeyCode::Space),
        // Would close the viewer instead of the remote window.
        VK_F4 if alt => Some(KeyCode::F4),
        _ => None,
    }
}

/// The macOS virtual keys the tap takes while Command is down: the app
/// switcher (Cmd+Tab), the window cycler (Cmd+`) and Spotlight (Cmd+Space).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_system_key(keycode: u16, command: bool) -> Option<KeyCode> {
    const KVK_TAB: u16 = 0x30;
    const KVK_SPACE: u16 = 0x31;
    const KVK_GRAVE: u16 = 0x32;
    if !command {
        return None;
    }
    match keycode {
        KVK_TAB => Some(KeyCode::Tab),
        KVK_SPACE => Some(KeyCode::Space),
        KVK_GRAVE => Some(KeyCode::Backquote),
        _ => None,
    }
}

/// Takes the local desktop's system shortcuts while switched on.
pub(super) struct Grab {
    inner: platform::Grab,
}

impl Grab {
    pub(super) fn new(sink: KeySink) -> Self {
        Self {
            inner: platform::Grab::new(sink),
        }
    }

    /// Takes or gives back the system shortcuts. Returns whether they are
    /// taken afterwards; a grab that fails now can be retried later.
    pub(super) fn set(&mut self, window: &Window, on: bool) -> bool {
        self.inner.set(window, on)
    }

    pub(super) fn is_active(&self) -> bool {
        self.inner.is_active()
    }

    /// Gives the keyboard back before the window and its display go away.
    pub(super) fn release(&mut self) {
        self.inner.release();
    }
}

#[cfg(windows)]
mod platform {
    use std::cell::RefCell;

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetForegroundWindow, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN,
        LLKHF_INJECTED, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN,
        WM_SYSKEYDOWN,
    };
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    use super::{KeySink, Taken, Verdict, windows_system_key};

    struct Hooked {
        hwnd: HWND,
        sink: KeySink,
        taken: Taken,
    }

    thread_local! {
        // The hook runs on the thread that installed it (winit's), so its
        // state lives there too.
        static HOOKED: RefCell<Option<Hooked>> = const { RefCell::new(None) };
    }

    unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            // SAFETY: for HC_ACTION, `lparam` points at a KBDLLHOOKSTRUCT.
            let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            let down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            let injected = info.flags & LLKHF_INJECTED != 0;
            let forward = HOOKED.with(|cell| {
                let Ok(mut slot) = cell.try_borrow_mut() else {
                    return None;
                };
                let hooked = slot.as_mut()?;
                if injected {
                    return Some((Verdict::Pass, None));
                }
                // SAFETY: plain Win32 queries with no pointers.
                let (front, ctrl) = unsafe {
                    (
                        GetForegroundWindow() == hooked.hwnd,
                        GetAsyncKeyState(i32::from(VK_CONTROL)) < 0,
                    )
                };
                let alt = info.flags & LLKHF_ALTDOWN != 0;
                let system = windows_system_key(info.vkCode, alt, ctrl);
                let verdict = hooked.taken.key(info.vkCode, down, system, front);
                Some((verdict, Some(hooked.sink.clone())))
            });
            match forward {
                Some((Verdict::Swallow, _)) => return 1,
                Some((Verdict::Forward(key, down), Some(sink))) => {
                    sink(key, down);
                    return 1;
                }
                _ => {}
            }
        }
        // SAFETY: passes the event on unchanged, as the hook chain requires.
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }

    pub(super) struct Grab {
        sink: KeySink,
        hook: HHOOK,
    }

    impl Grab {
        pub(super) fn new(sink: KeySink) -> Self {
            Self {
                sink,
                hook: std::ptr::null_mut(),
            }
        }

        pub(super) fn is_active(&self) -> bool {
            !self.hook.is_null()
        }

        pub(super) fn set(&mut self, window: &Window, on: bool) -> bool {
            if !on {
                self.release();
                return false;
            }
            if self.is_active() {
                return true;
            }
            let hwnd = match window.window_handle().map(|h| h.as_raw()) {
                Ok(RawWindowHandle::Win32(h)) => h.hwnd.get() as HWND,
                _ => return false,
            };
            HOOKED.with(|cell| {
                *cell.borrow_mut() = Some(Hooked {
                    hwnd,
                    sink: self.sink.clone(),
                    taken: Taken::default(),
                });
            });
            // SAFETY: installs a hook procedure from this module; it is removed
            // in `release`, on this same thread.
            self.hook = unsafe {
                SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(keyboard_hook),
                    GetModuleHandleW(std::ptr::null()),
                    0,
                )
            };
            if self.hook.is_null() {
                HOOKED.with(|cell| cell.borrow_mut().take());
                log::warn!(
                    "could not take Alt+Tab and the Windows key from this computer: {}",
                    std::io::Error::last_os_error()
                );
                return false;
            }
            true
        }

        pub(super) fn release(&mut self) {
            if self.hook.is_null() {
                return;
            }
            // SAFETY: `hook` came from SetWindowsHookExW on this thread.
            unsafe { UnhookWindowsHookEx(self.hook) };
            self.hook = std::ptr::null_mut();
            if let Some(mut hooked) = HOOKED.with(|cell| cell.borrow_mut().take()) {
                for key in hooked.taken.release_all() {
                    (hooked.sink)(key, false);
                }
            }
        }
    }

    impl Drop for Grab {
        fn drop(&mut self) {
            self.release();
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::ptr::NonNull;

    use winit::raw_window_handle::{
        HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
    };
    use winit::window::Window;
    use x11_dl::xlib::{self, Xlib};

    use super::KeySink;

    pub(super) struct Grab {
        xlib: Option<Xlib>,
        /// Couldn't load Xlib; don't try again.
        unavailable: bool,
        /// winit's display, while the keyboard is grabbed. Ungrab before the
        /// event loop closes it.
        grabbed: Option<NonNull<xlib::Display>>,
    }

    impl Grab {
        pub(super) fn new(_sink: KeySink) -> Self {
            // The grab lets keys arrive as ordinary window events, so nothing
            // goes through the sink.
            Self {
                xlib: None,
                unavailable: false,
                grabbed: None,
            }
        }

        pub(super) fn is_active(&self) -> bool {
            self.grabbed.is_some()
        }

        pub(super) fn set(&mut self, window: &Window, on: bool) -> bool {
            if !on {
                self.release();
                return false;
            }
            if self.grabbed.is_some() {
                return true;
            }
            if self.unavailable {
                return false;
            }
            let (display, xid) = match (
                window.display_handle().map(|h| h.as_raw()),
                window.window_handle().map(|h| h.as_raw()),
            ) {
                (Ok(RawDisplayHandle::Xlib(d)), Ok(RawWindowHandle::Xlib(w))) => match d.display {
                    Some(display) => (display.cast::<xlib::Display>(), w.window),
                    None => return false,
                },
                _ => {
                    self.unavailable = true;
                    log::debug!(
                        "Alt+Tab stays on this computer: the session is not an Xlib window"
                    );
                    return false;
                }
            };
            if self.xlib.is_none() {
                match Xlib::open() {
                    Ok(x) => self.xlib = Some(x),
                    Err(e) => {
                        self.unavailable = true;
                        log::warn!("could not take Alt+Tab from this computer: {e}");
                        return false;
                    }
                }
            }
            let Some(x) = self.xlib.as_ref() else {
                return false;
            };
            // Owner events: keys still go to winit's own window selections,
            // while the window manager's passive grabs (Alt+Tab, Super, …)
            // cannot activate. `CurrentTime` is fine for a focused window.
            // SAFETY: `display` is winit's open display, used on its thread.
            let status = unsafe {
                (x.XGrabKeyboard)(
                    display.as_ptr(),
                    xid,
                    xlib::True,
                    xlib::GrabModeAsync,
                    xlib::GrabModeAsync,
                    xlib::CurrentTime,
                )
            };
            if status != xlib::GrabSuccess {
                let why = match status {
                    xlib::AlreadyGrabbed => "another program holds the keyboard",
                    xlib::GrabNotViewable => "the window is not shown yet",
                    xlib::GrabFrozen => "the keyboard is frozen by another grab",
                    _ => "the X server refused",
                };
                log::debug!("could not take Alt+Tab yet: {why}");
                return false;
            }
            // SAFETY: as above.
            unsafe { (x.XFlush)(display.as_ptr()) };
            self.grabbed = Some(display);
            true
        }

        pub(super) fn release(&mut self) {
            let (Some(display), Some(x)) = (self.grabbed.take(), self.xlib.as_ref()) else {
                return;
            };
            // SAFETY: the display is still open: `release` runs before winit's
            // event loop exits (see `App::exiting`).
            unsafe {
                (x.XUngrabKeyboard)(display.as_ptr(), xlib::CurrentTime);
                (x.XFlush)(display.as_ptr());
            }
        }
    }
    // No Drop: the display may already be closed then, and closing it ends
    // the grab anyway.
}

#[cfg(target_os = "macos")]
mod platform {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::rc::Rc;

    use core_foundation::base::TCFType;
    use core_foundation::runloop::{CFRunLoop, CFRunLoopSource, kCFRunLoopCommonModes};
    use core_graphics::event::{
        CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
        CGEventType, CallbackResult, EventField,
    };
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    use winit::window::Window;

    use super::{KeySink, Taken, Verdict, mac_system_key};

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn CGEventTapEnable(tap: *mut c_void, enable: bool);
        fn AXIsProcessTrusted() -> bool;
    }

    struct TapState {
        taken: Taken,
        /// The tap's mach port, to switch it back on after macOS disables it
        /// for a slow callback.
        port: *mut c_void,
    }

    struct Tap {
        tap: CGEventTap<'static>,
        source: CFRunLoopSource,
        state: Rc<RefCell<TapState>>,
    }

    pub(super) struct Grab {
        sink: KeySink,
        tap: Option<Tap>,
        warned: bool,
    }

    fn app_is_active() -> bool {
        MainThreadMarker::new().is_some_and(|mtm| NSApplication::sharedApplication(mtm).isActive())
    }

    impl Grab {
        pub(super) fn new(sink: KeySink) -> Self {
            Self {
                sink,
                tap: None,
                warned: false,
            }
        }

        pub(super) fn is_active(&self) -> bool {
            self.tap.is_some()
        }

        pub(super) fn set(&mut self, _window: &Window, on: bool) -> bool {
            if !on {
                self.release();
                return false;
            }
            if self.tap.is_some() {
                return true;
            }
            let state = Rc::new(RefCell::new(TapState {
                taken: Taken::default(),
                port: std::ptr::null_mut(),
            }));
            let sink = self.sink.clone();
            let cb_state = state.clone();
            let callback =
                move |_proxy, etype: CGEventType, event: &core_graphics::event::CGEvent| {
                    let down = match etype {
                        CGEventType::KeyDown => true,
                        CGEventType::KeyUp => false,
                        CGEventType::TapDisabledByTimeout => {
                            let port = cb_state.borrow().port;
                            if !port.is_null() {
                                // SAFETY: the port belongs to the live tap that is calling us.
                                unsafe { CGEventTapEnable(port, true) };
                            }
                            return CallbackResult::Keep;
                        }
                        _ => return CallbackResult::Keep,
                    };
                    let keycode =
                        event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
                    let command = event.get_flags().contains(CGEventFlags::CGEventFlagCommand);
                    let system = mac_system_key(keycode, command);
                    let verdict = match cb_state.try_borrow_mut() {
                        Ok(mut s) => s
                            .taken
                            .key(u32::from(keycode), down, system, app_is_active()),
                        Err(_) => Verdict::Pass,
                    };
                    match verdict {
                        Verdict::Pass => CallbackResult::Keep,
                        Verdict::Swallow => CallbackResult::Drop,
                        Verdict::Forward(key, down) => {
                            sink(key, down);
                            CallbackResult::Drop
                        }
                    }
                };
            // SAFETY: the tap is only added to the main run loop, so the
            // callback runs on this thread, and it is removed in `release`
            // before the captured state goes away.
            let tap = unsafe {
                CGEventTap::new_unchecked(
                    CGEventTapLocation::Session,
                    CGEventTapPlacement::HeadInsertEventTap,
                    CGEventTapOptions::Default,
                    vec![CGEventType::KeyDown, CGEventType::KeyUp],
                    callback,
                )
            };
            let Ok(tap) = tap else {
                if !self.warned {
                    self.warned = true;
                    // SAFETY: takes no arguments and only reads TCC state.
                    let trusted = unsafe { AXIsProcessTrusted() };
                    if trusted {
                        log::warn!("could not take Cmd+Tab from this Mac");
                    } else {
                        log::warn!(
                            "Cmd+Tab stays on this Mac: allow Computer Link in System Settings > \
                             Privacy & Security > Accessibility to send it to the other computer"
                        );
                    }
                }
                return false;
            };
            let Ok(source) = tap.mach_port().create_runloop_source(0) else {
                return false;
            };
            state.borrow_mut().port = tap.mach_port().as_concrete_TypeRef() as *mut c_void;
            // SAFETY: reading a CoreFoundation constant.
            CFRunLoop::get_main().add_source(&source, unsafe { kCFRunLoopCommonModes });
            tap.enable();
            self.tap = Some(Tap { tap, source, state });
            true
        }

        pub(super) fn release(&mut self) {
            let Some(Tap { tap, source, state }) = self.tap.take() else {
                return;
            };
            // SAFETY: reading a CoreFoundation constant.
            CFRunLoop::get_main().remove_source(&source, unsafe { kCFRunLoopCommonModes });
            drop(tap);
            let held = state.borrow_mut().taken.release_all();
            for key in held {
                (self.sink)(key, false);
            }
        }
    }

    impl Drop for Grab {
        fn drop(&mut self) {
            self.release();
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod platform {
    use winit::window::Window;

    use super::KeySink;

    pub(super) struct Grab;

    impl Grab {
        pub(super) fn new(_sink: KeySink) -> Self {
            Self
        }

        pub(super) fn is_active(&self) -> bool {
            false
        }

        pub(super) fn set(&mut self, _window: &Window, _on: bool) -> bool {
            false
        }

        pub(super) fn release(&mut self) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fullscreen_mode_takes_system_keys_only_in_focused_fullscreen() {
        let mut policy = Policy::new(SystemKeys::Fullscreen, false);
        assert!(!policy.wants(true, false));
        assert!(policy.wants(true, true));
        assert!(!policy.wants(false, true));
    }

    #[test]
    fn always_and_never_ignore_fullscreen() {
        let mut always = Policy::new(SystemKeys::Always, false);
        assert!(always.wants(true, false));
        assert!(always.wants(true, true));
        assert!(!always.wants(false, false));
        let mut never = Policy::new(SystemKeys::Never, false);
        assert!(!never.wants(true, false));
        assert!(!never.wants(true, true));
    }

    #[test]
    fn view_only_sessions_never_take_system_keys() {
        let mut policy = Policy::new(SystemKeys::Always, true);
        assert!(!policy.wants(true, true));
        assert_eq!(policy.toggle(true), None);
        assert!(!policy.wants(true, true));
    }

    #[test]
    fn toggle_flips_the_choice_until_fullscreen_changes() {
        let mut policy = Policy::new(SystemKeys::Fullscreen, false);
        assert!(policy.wants(true, true));
        assert_eq!(policy.toggle(true), Some(false));
        assert!(!policy.wants(true, true));
        // Focus changes keep the toggle.
        assert!(!policy.wants(false, true));
        assert!(!policy.wants(true, true));
        // Leaving fullscreen goes back to the setting.
        assert!(!policy.wants(true, false));
        assert!(policy.wants(true, true));
        // Toggling on in a window works too.
        assert!(!policy.wants(true, false));
        assert_eq!(policy.toggle(false), Some(true));
        assert!(policy.wants(true, false));
    }

    #[test]
    fn system_keys_round_trip_through_their_argument() {
        for keys in [
            SystemKeys::Fullscreen,
            SystemKeys::Always,
            SystemKeys::Never,
        ] {
            assert_eq!(SystemKeys::from_arg(keys.as_arg()), Some(keys));
            assert_eq!(
                <SystemKeys as clap::ValueEnum>::from_str(keys.as_arg(), false),
                Ok(keys)
            );
        }
        assert_eq!(SystemKeys::from_arg("sometimes"), None);
        assert_eq!(SystemKeys::default(), SystemKeys::Fullscreen);
    }

    #[test]
    fn windows_hook_takes_only_system_shortcuts() {
        assert_eq!(windows_system_key(0x09, true, false), Some(KeyCode::Tab));
        assert_eq!(windows_system_key(0x09, false, false), None);
        assert_eq!(windows_system_key(0x09, false, true), None);
        assert_eq!(
            windows_system_key(0x5B, false, false),
            Some(KeyCode::SuperLeft)
        );
        assert_eq!(
            windows_system_key(0x5C, false, false),
            Some(KeyCode::SuperRight)
        );
        assert_eq!(windows_system_key(0x1B, false, true), Some(KeyCode::Escape));
        assert_eq!(windows_system_key(0x1B, true, false), Some(KeyCode::Escape));
        assert_eq!(windows_system_key(0x1B, false, false), None);
        assert_eq!(windows_system_key(0x73, true, false), Some(KeyCode::F4));
        assert_eq!(windows_system_key(0x73, false, false), None);
        assert_eq!(windows_system_key(0x20, true, false), Some(KeyCode::Space));
        assert_eq!(windows_system_key(0x20, false, false), None);
        // Modifiers and ordinary keys pass through to the window.
        for vk in [0x10, 0x11, 0x12, 0xA0, 0xA2, 0xA4, 0x41, 0x47, 0x4B] {
            assert_eq!(windows_system_key(vk, true, true), None, "vk {vk:#x}");
        }
    }

    #[test]
    fn mac_tap_takes_command_shortcuts_only() {
        assert_eq!(mac_system_key(0x30, true), Some(KeyCode::Tab));
        assert_eq!(mac_system_key(0x31, true), Some(KeyCode::Space));
        assert_eq!(mac_system_key(0x32, true), Some(KeyCode::Backquote));
        assert_eq!(mac_system_key(0x30, false), None);
        // Cmd+Q and other app shortcuts stay with the viewer.
        assert_eq!(mac_system_key(0x0C, true), None);
    }

    #[test]
    fn taken_keys_forward_once_and_take_their_key_up() {
        let mut taken = Taken::default();
        // Alt+Tab while the session window is in front.
        assert_eq!(
            taken.key(0x09, true, Some(KeyCode::Tab), true),
            Verdict::Forward(KeyCode::Tab, true)
        );
        // Auto-repeat is hidden but not sent again.
        assert_eq!(
            taken.key(0x09, true, Some(KeyCode::Tab), true),
            Verdict::Swallow
        );
        // The key-up is taken even after Alt was released.
        assert_eq!(
            taken.key(0x09, false, None, true),
            Verdict::Forward(KeyCode::Tab, false)
        );
        assert_eq!(taken.key(0x09, false, None, true), Verdict::Pass);
    }

    #[test]
    fn keys_pressed_elsewhere_reach_the_local_desktop() {
        let mut taken = Taken::default();
        // Another window is in front.
        assert_eq!(
            taken.key(0x5B, true, Some(KeyCode::SuperLeft), false),
            Verdict::Pass
        );
        // A key held from before the grab keeps its key-up local.
        assert_eq!(taken.key(0x5B, false, None, true), Verdict::Pass);
        // Ordinary keys are never taken.
        assert_eq!(taken.key(0x41, true, None, true), Verdict::Pass);
    }

    /// Runs the real X11 grab on a spare Xvfb server: a window manager's
    /// passive Alt+Tab grab must not fire while the session window holds the
    /// keyboard, and must fire again once it lets go.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs Xvfb"]
    fn x11_grab_keeps_alt_tab_from_the_window_manager() {
        use std::process::{Child, Command};
        use std::time::{Duration, Instant};

        use winit::application::ApplicationHandler;
        use winit::event::WindowEvent;
        use winit::event_loop::{ActiveEventLoop, EventLoop};
        use winit::platform::pump_events::EventLoopExtPumpEvents;
        use winit::platform::x11::EventLoopBuilderExtX11;
        use winit::window::WindowId;
        use x11rb::connection::Connection;
        use x11rb::protocol::Event;
        use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, ModMask};
        use x11rb::protocol::xtest::ConnectionExt as _;

        struct Kill(Child);
        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        /// Counts Tab presses that reach the session window.
        #[derive(Default)]
        struct Tabs(usize);
        impl ApplicationHandler for Tabs {
            fn resumed(&mut self, _: &ActiveEventLoop) {}
            fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
                if let WindowEvent::KeyboardInput { event, .. } = event
                    && event.state.is_pressed()
                    && event.physical_key == winit::keyboard::PhysicalKey::Code(KeyCode::Tab)
                {
                    self.0 += 1;
                }
            }
        }

        const DISPLAY: &str = ":97";
        let _xvfb = Kill(
            Command::new("Xvfb")
                .args([DISPLAY, "-screen", "0", "640x480x24", "-nolisten", "tcp"])
                .spawn()
                .expect("Xvfb is not installed"),
        );
        std::thread::sleep(Duration::from_millis(800));
        // SAFETY: this ignored test runs on its own, before any X connection.
        unsafe { std::env::set_var("DISPLAY", DISPLAY) };

        let mut event_loop = EventLoop::builder()
            .with_x11()
            .with_any_thread(true)
            .build()
            .unwrap();
        #[allow(deprecated)]
        let window = event_loop
            .create_window(Window::default_attributes().with_title("grab test"))
            .unwrap();
        let pump = |event_loop: &mut EventLoop<()>| {
            let mut tabs = Tabs::default();
            let until = Instant::now() + Duration::from_millis(300);
            while Instant::now() < until {
                let _ = event_loop.pump_app_events(Some(Duration::from_millis(20)), &mut tabs);
            }
            tabs.0
        };
        pump(&mut event_loop);

        // A stand-in window manager with a passive grab on Alt+Tab.
        let (wm, screen) = x11rb::connect(None).unwrap();
        let root = wm.setup().roots[screen].root;
        let mapping = wm
            .get_keyboard_mapping(
                wm.setup().min_keycode,
                wm.setup().max_keycode - wm.setup().min_keycode + 1,
            )
            .unwrap()
            .reply()
            .unwrap();
        let per = usize::from(mapping.keysyms_per_keycode);
        let keycode_of = |keysym: u32| {
            mapping
                .keysyms
                .chunks(per)
                .position(|syms| syms.contains(&keysym))
                .map(|i| wm.setup().min_keycode + i as u8)
                .unwrap()
        };
        let tab = keycode_of(0xff09);
        let alt = keycode_of(0xffe9);
        wm.grab_key(
            true,
            root,
            ModMask::M1,
            tab,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .unwrap()
        .check()
        .unwrap();
        wm.flush().unwrap();

        let (typist, _) = x11rb::connect(None).unwrap();
        // Returns whether the window manager saw Alt+Tab, and how many Tab
        // presses the session window got.
        let alt_tab = |event_loop: &mut EventLoop<()>| -> (bool, usize) {
            for (kind, key) in [(2u8, alt), (2, tab), (3, tab), (3, alt)] {
                typist
                    .xtest_fake_input(kind, key, x11rb::CURRENT_TIME, root, 0, 0, 0)
                    .unwrap();
            }
            typist.flush().unwrap();
            let tabs = pump(event_loop);
            let mut wm_saw_it = false;
            while let Some(event) = wm.poll_for_event().unwrap() {
                wm_saw_it |= matches!(event, Event::KeyPress(e) if e.detail == tab);
            }
            (wm_saw_it, tabs)
        };

        // Baseline: without the grab the window manager gets Alt+Tab.
        let (wm_saw_it, _) = alt_tab(&mut event_loop);
        assert!(wm_saw_it, "the stand-in window manager missed Alt+Tab");

        let mut grab = Grab::new(Arc::new(|_, _| {}));
        assert!(grab.set(&window, true), "XGrabKeyboard failed");
        assert!(grab.is_active());
        let (wm_saw_it, tabs) = alt_tab(&mut event_loop);
        assert!(
            !wm_saw_it,
            "Alt+Tab reached the window manager while grabbed"
        );
        assert_eq!(tabs, 1, "the session window did not get Tab while grabbed");

        grab.release();
        assert!(!grab.is_active());
        let (wm_saw_it, _) = alt_tab(&mut event_loop);
        assert!(wm_saw_it, "Alt+Tab stayed grabbed after release");
    }

    #[test]
    fn releasing_the_grab_returns_held_keys() {
        let mut taken = Taken::default();
        taken.key(0x5B, true, Some(KeyCode::SuperLeft), true);
        taken.key(0x09, true, Some(KeyCode::Tab), true);
        let mut held = taken.release_all();
        held.sort_by_key(|k| format!("{k:?}"));
        assert_eq!(held, vec![KeyCode::SuperLeft, KeyCode::Tab]);
        assert_eq!(taken.key(0x5B, false, None, true), Verdict::Pass);
    }
}
