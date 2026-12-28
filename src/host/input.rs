//! Platform input injection (Linux X11 XTEST, macOS CGEvent, Windows
//! SendInput) and key/button release tracking.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};

use super::unpack_size;
use crate::gamepad;
use crate::proto::{self, Input, MouseButton};

/// Platform input injector. On Linux X11, hot-path mouse/key/button events go
/// straight over a persistent `x11rb` XTEST connection with batched `flush()`
/// with temporary spare keycodes for Unicode input.
#[cfg(target_os = "linux")]
pub(super) struct Injector {
    conn: x11rb::rust_connection::RustConnection,
    text_keys: std::collections::VecDeque<(u8, u32)>,
}

#[cfg(target_os = "linux")]
impl Injector {
    pub(super) fn new() -> Result<Self, String> {
        use x11rb::protocol::xtest::ConnectionExt as _;
        let (conn, _) = x11rb::connect(None).map_err(|e| {
            format!("cannot control the desktop's keyboard and mouse; check input permissions: {e}")
        })?;
        conn.xtest_get_version(2, 1)
            .map_err(|e| format!("X11 XTEST extension unavailable: {e}"))?
            .reply()
            .map_err(|e| format!("X11 XTEST extension unavailable: {e}"))?;
        Ok(Self {
            conn,
            text_keys: Default::default(),
        })
    }

    fn move_abs(
        &mut self,
        x: f32,
        y: f32,
        screen: (u32, u32),
        capture: Option<crate::displays::Area>,
    ) -> Result<(), ()> {
        use x11rb::protocol::xproto::MOTION_NOTIFY_EVENT;
        use x11rb::protocol::xtest::ConnectionExt as _;
        let (px, py) = match capture {
            Some(area) => crate::displays::pointer_pixel(x, y, area),
            None => {
                let w = screen.0.max(1) as f32;
                let h = screen.1.max(1) as f32;
                (
                    (x.clamp(0.0, 1.0) * (w - 1.0)).round() as i32,
                    (y.clamp(0.0, 1.0) * (h - 1.0)).round() as i32,
                )
            }
        };
        let x = px.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let y = py.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        self.conn
            .xtest_fake_input(
                MOTION_NOTIFY_EVENT,
                0,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                x,
                y,
                0,
            )
            .map_err(|_| ())?;
        Ok(())
    }

    fn move_rel(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        use x11rb::protocol::xproto::MOTION_NOTIFY_EVENT;
        use x11rb::protocol::xtest::ConnectionExt as _;
        let x = dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let y = dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        self.conn
            .xtest_fake_input(
                MOTION_NOTIFY_EVENT,
                1,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                x,
                y,
                0,
            )
            .map_err(|_| ())?;
        Ok(())
    }

    fn button(&mut self, button: MouseButton, down: bool) -> Result<(), ()> {
        use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT};
        use x11rb::protocol::xtest::ConnectionExt as _;
        let type_ = if down {
            BUTTON_PRESS_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        let detail = match button {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 3,
            MouseButton::Back => 8,
            MouseButton::Forward => 9,
        };
        self.conn
            .xtest_fake_input(type_, detail, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
            .map_err(|_| ())?;
        Ok(())
    }

    fn scroll(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT};
        use x11rb::protocol::xtest::ConnectionExt as _;
        let click = |detail: u8, count: i32| -> Result<(), ()> {
            for _ in 0..count.unsigned_abs().min(64) {
                self.conn
                    .xtest_fake_input(
                        BUTTON_PRESS_EVENT,
                        detail,
                        x11rb::CURRENT_TIME,
                        x11rb::NONE,
                        0,
                        0,
                        0,
                    )
                    .map_err(|_| ())?;
                self.conn
                    .xtest_fake_input(
                        BUTTON_RELEASE_EVENT,
                        detail,
                        x11rb::CURRENT_TIME,
                        x11rb::NONE,
                        0,
                        0,
                        0,
                    )
                    .map_err(|_| ())?;
            }
            Ok(())
        };
        if dy != 0 {
            click(if dy > 0 { 5 } else { 4 }, dy)?;
        }
        if dx != 0 {
            click(if dx > 0 { 7 } else { 6 }, dx)?;
        }
        Ok(())
    }

    fn key(&mut self, raw: u16, down: bool) -> Result<(), ()> {
        use x11rb::protocol::xproto::{KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
        use x11rb::protocol::xtest::ConnectionExt as _;
        let detail = u8::try_from(raw).map_err(|_| ())?;
        let type_ = if down {
            KEY_PRESS_EVENT
        } else {
            KEY_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(type_, detail, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
            .map_err(|_| ())?;
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<(), ()> {
        use x11rb::{connection::Connection, protocol::xproto::ConnectionExt};
        if text.is_empty() {
            return Ok(());
        }
        let first = self.conn.setup().min_keycode;
        let count = self.conn.setup().max_keycode - first + 1;
        let map = self
            .conn
            .get_keyboard_mapping(first, count)
            .map_err(|_| ())?
            .reply()
            .map_err(|_| ())?;
        let width = map.keysyms_per_keycode as usize;
        if width == 0 {
            return Err(());
        }
        let mut rows: Vec<_> = map
            .keysyms
            .chunks_exact(width)
            .map(|row| (row[0], row.iter().all(|&k| k == 0)))
            .collect();
        self.text_keys
            .retain(|&(code, sym)| rows[(code - first) as usize].0 == sym);
        for sym in text.chars().filter_map(x11_symbol) {
            let code = if let Some(i) = rows.iter().position(|&(key, _)| key == sym) {
                first + i as u8
            } else {
                let code = if let Some(i) = rows.iter().rposition(|&(_, free)| free) {
                    first + i as u8
                } else {
                    // Give applications a chance to process MappingNotify before recycling.
                    self.conn.flush().map_err(|_| ())?;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    self.text_keys.pop_front().ok_or(())?.0
                };
                self.conn
                    .change_keyboard_mapping(1, code, 2, &[sym, sym])
                    .map_err(|_| ())?
                    .check()
                    .map_err(|_| ())?;
                self.text_keys.push_back((code, sym));
                rows[(code - first) as usize] = (sym, false);
                code
            };
            self.key(code.into(), true)?;
            self.key(code.into(), false)?;
        }
        Ok(())
    }

    pub(super) fn flush(&mut self) -> Result<(), String> {
        use x11rb::connection::Connection as _;
        self.conn
            .flush()
            .map_err(|e| format!("X11 flush failed: {e}"))?;
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => return Err(format!("X11 connection error: {e}")),
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn x11_symbol(c: char) -> Option<u32> {
    Some(match c {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        '\u{8}' => 0xff08,
        c if c.is_control() => return None,
        c if u32::from(c) <= 255 => c as u32,
        c => 0x01000000 | c as u32,
    })
}

#[cfg(target_os = "linux")]
impl Drop for Injector {
    fn drop(&mut self) {
        use x11rb::protocol::xproto::ConnectionExt;
        for &(code, sym) in &self.text_keys {
            // A layout switch may have reassigned a previously empty key.
            if let Ok(cookie) = self.conn.get_keyboard_mapping(code, 1)
                && let Ok(row) = cookie.reply()
                && row.keysyms.first() == Some(&sym)
                && row.keysyms.iter().all(|&k| k == sym || k == 0)
                && let Ok(request) = self.conn.change_keyboard_mapping(1, code, 1, &[0])
            {
                // The X server can discard pending writes when the client
                // disconnects. Wait for the restore before closing the socket.
                let _ = request.check();
            }
        }
    }
}

/// Use batched SendInput for both physical keys and Unicode IME commits. The
/// input helper makes the call when it is installed, so that windows with
/// administrator rights accept the input.
#[cfg(windows)]
pub(super) struct Injector {
    pending: Vec<windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT>,
    helper: crate::input_helper::Helper,
}

#[cfg(windows)]
impl Injector {
    pub(super) fn new() -> Result<Self, String> {
        Ok(Self {
            pending: Vec::with_capacity(16),
            helper: crate::input_helper::Helper::start(),
        })
    }

    fn push_mouse(
        &mut self,
        dx: i32,
        dy: i32,
        mouse_data: u32,
        flags: windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
    ) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_MOUSE, MOUSEINPUT,
        };
        self.pending.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }

    fn move_abs(
        &mut self,
        x: f32,
        y: f32,
        _screen: (u32, u32),
        capture: Option<crate::displays::Area>,
    ) -> Result<(), ()> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK,
        };
        // Without VIRTUALDESK, Windows spreads the coordinates over the
        // primary monitor alone.
        let (dx, dy, span) = match capture {
            Some(area) => {
                let (dx, dy) = crate::displays::windows_absolute(
                    x,
                    y,
                    area,
                    crate::displays::virtual_desktop(),
                );
                (dx, dy, MOUSEEVENTF_VIRTUALDESK)
            }
            None => (
                (x.clamp(0.0, 1.0) * 65535.0).round() as i32,
                (y.clamp(0.0, 1.0) * 65535.0).round() as i32,
                0,
            ),
        };
        self.push_mouse(dx, dy, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | span);
        Ok(())
    }

    fn move_rel(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_MOVE;
        self.push_mouse(dx, dy, 0, MOUSEEVENTF_MOVE);
        Ok(())
    }

    fn button(&mut self, button: MouseButton, down: bool) -> Result<(), ()> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
            MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{XBUTTON1, XBUTTON2};
        let (flags, data) = match (button, down) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON1)),
            (MouseButton::Back, false) => (MOUSEEVENTF_XUP, u32::from(XBUTTON1)),
            (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON2)),
            (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, u32::from(XBUTTON2)),
        };
        self.push_mouse(0, 0, data, flags);
        Ok(())
    }

    fn scroll(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::WHEEL_DELTA;
        if dy != 0 {
            let delta = (-dy).saturating_mul(WHEEL_DELTA as i32) as u32;
            self.push_mouse(0, 0, delta, MOUSEEVENTF_WHEEL);
        }
        if dx != 0 {
            let delta = dx.saturating_mul(WHEEL_DELTA as i32) as u32;
            self.push_mouse(0, 0, delta, MOUSEEVENTF_HWHEEL);
        }
        Ok(())
    }

    fn key(&mut self, raw: u16, down: bool) -> Result<(), ()> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
            KEYEVENTF_SCANCODE,
        };
        let extended = matches!(raw & 0xFF00, 0xE000 | 0xE100);
        let mut flags = KEYEVENTF_SCANCODE;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        self.pending.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: 0,
                    wScan: raw & 0x00FF,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<(), ()> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
        };
        for unit in text.encode_utf16() {
            for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
                self.pending.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: 0,
                            wScan: unit,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
            if self.pending.len() >= 256 && !(0xd800..=0xdbff).contains(&unit) {
                self.flush().map_err(|_| ())?;
            }
        }
        self.flush().map_err(|_| ())
    }

    pub(super) fn flush(&mut self) -> Result<(), String> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{INPUT, SendInput};
        if self.pending.is_empty() {
            return Ok(());
        }
        if self.helper.play(&self.pending) {
            self.pending.clear();
            return Ok(());
        }
        let Ok(count) = u32::try_from(self.pending.len()) else {
            self.pending.clear();
            return Ok(());
        };
        // SAFETY: `pending` holds `count` valid `INPUT` records for the call.
        let sent = unsafe {
            SendInput(
                count,
                self.pending.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        self.pending.clear();
        if sent != count {
            log::debug!("SendInput delivered {sent}/{count} events");
        }
        Ok(())
    }
}

/// Maps a normalized `[0.0, 1.0]` pointer position into macOS Quartz global
/// display coordinates (logical points rather than Retina backing pixels).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn macos_abs_point(
    x: f32,
    y: f32,
    origin_x: f64,
    origin_y: f64,
    width: f64,
    height: f64,
) -> (f64, f64) {
    let w = width.max(1.0);
    let h = height.max(1.0);
    let px = origin_x + f64::from(x.clamp(0.0, 1.0)) * (w - 1.0);
    let py = origin_y + f64::from(y.clamp(0.0, 1.0)) * (h - 1.0);
    (px.round(), py.round())
}

/// Tracks macOS `CGEventFlags` from injected virtual keycodes, preserving
/// left/right modifier bits independently so releasing one Shift/Ctrl/Alt/Cmd
/// while the other side is still held keeps the modifier active.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Default)]
pub(super) struct MacModifierFlags {
    device_bits: u64,
    fn_held: bool,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl MacModifierFlags {
    pub(super) const NON_COALESCED: u64 = 0x0000_0100;
    pub(super) const HID_MARKER: u64 = 0x2000_0000;

    // Device-independent modifier flags (IOKit IOLLEvent.h / CGEventFlags).
    pub(super) const ALPHA_SHIFT: u64 = 0x0001_0000;
    pub(super) const SHIFT: u64 = 0x0002_0000;
    pub(super) const CONTROL: u64 = 0x0004_0000;
    pub(super) const ALTERNATE: u64 = 0x0008_0000;
    pub(super) const COMMAND: u64 = 0x0010_0000;
    pub(super) const NUMERIC_PAD: u64 = 0x0020_0000;
    pub(super) const HELP: u64 = 0x0040_0000;
    pub(super) const SECONDARY_FN: u64 = 0x0080_0000;

    // Device-dependent left/right modifier bits (IOKit IOLLEvent.h).
    pub(super) const L_CONTROL: u64 = 0x0000_0001;
    pub(super) const L_SHIFT: u64 = 0x0000_0002;
    pub(super) const R_SHIFT: u64 = 0x0000_0004;
    pub(super) const L_COMMAND: u64 = 0x0000_0008;
    pub(super) const R_COMMAND: u64 = 0x0000_0010;
    pub(super) const L_ALT: u64 = 0x0000_0020;
    pub(super) const R_ALT: u64 = 0x0000_0040;
    pub(super) const ALPHA_SHIFT_STATELESS: u64 = 0x0000_0080;
    pub(super) const R_CONTROL: u64 = 0x0000_2000;

    // macOS virtual keycodes (Carbon HIToolbox Events.h).
    pub(super) const VK_RIGHT_COMMAND: u16 = 0x36;
    pub(super) const VK_COMMAND: u16 = 0x37;
    pub(super) const VK_SHIFT: u16 = 0x38;
    pub(super) const VK_CAPS_LOCK: u16 = 0x39;
    pub(super) const VK_OPTION: u16 = 0x3A;
    pub(super) const VK_CONTROL: u16 = 0x3B;
    pub(super) const VK_RIGHT_SHIFT: u16 = 0x3C;
    pub(super) const VK_RIGHT_OPTION: u16 = 0x3D;
    pub(super) const VK_RIGHT_CONTROL: u16 = 0x3E;
    pub(super) const VK_FUNCTION: u16 = 0x3F;

    pub(super) fn flags(&self) -> u64 {
        let mut out = Self::NON_COALESCED | Self::HID_MARKER | self.device_bits;
        if self.device_bits & Self::ALPHA_SHIFT_STATELESS != 0 {
            out |= Self::ALPHA_SHIFT;
        }
        if self.device_bits & (Self::L_SHIFT | Self::R_SHIFT) != 0 {
            out |= Self::SHIFT;
        }
        if self.device_bits & (Self::L_CONTROL | Self::R_CONTROL) != 0 {
            out |= Self::CONTROL;
        }
        if self.device_bits & (Self::L_ALT | Self::R_ALT) != 0 {
            out |= Self::ALTERNATE;
        }
        if self.device_bits & (Self::L_COMMAND | Self::R_COMMAND) != 0 {
            out |= Self::COMMAND;
        }
        if self.fn_held {
            out |= Self::SECONDARY_FN;
        }
        out
    }

    pub(super) fn is_modifier(keycode: u16) -> bool {
        matches!(
            keycode,
            Self::VK_COMMAND
                | Self::VK_RIGHT_COMMAND
                | Self::VK_SHIFT
                | Self::VK_RIGHT_SHIFT
                | Self::VK_OPTION
                | Self::VK_RIGHT_OPTION
                | Self::VK_CONTROL
                | Self::VK_RIGHT_CONTROL
                | Self::VK_CAPS_LOCK
                | Self::VK_FUNCTION
        )
    }

    pub(super) fn update(&mut self, keycode: u16, down: bool) -> u64 {
        let set_bit = |bits: &mut u64, mask: u64| {
            if down {
                *bits |= mask;
            } else {
                *bits &= !mask;
            }
        };
        match keycode {
            Self::VK_COMMAND => set_bit(&mut self.device_bits, Self::L_COMMAND),
            Self::VK_RIGHT_COMMAND => set_bit(&mut self.device_bits, Self::R_COMMAND),
            Self::VK_SHIFT => set_bit(&mut self.device_bits, Self::L_SHIFT),
            Self::VK_RIGHT_SHIFT => set_bit(&mut self.device_bits, Self::R_SHIFT),
            Self::VK_OPTION => set_bit(&mut self.device_bits, Self::L_ALT),
            Self::VK_RIGHT_OPTION => set_bit(&mut self.device_bits, Self::R_ALT),
            Self::VK_CONTROL => set_bit(&mut self.device_bits, Self::L_CONTROL),
            Self::VK_RIGHT_CONTROL => set_bit(&mut self.device_bits, Self::R_CONTROL),
            Self::VK_CAPS_LOCK if down => self.device_bits ^= Self::ALPHA_SHIFT_STATELESS,
            Self::VK_FUNCTION => self.fn_held = down,
            _ => {}
        }
        self.flags() | Self::transient_key_flags(keycode)
    }

    /// Flags macOS attaches to keypad, navigation, and function key events
    /// without mutating persistent modifier state.
    fn transient_key_flags(keycode: u16) -> u64 {
        match keycode {
            // Keypad keys.
            0x41 | 0x43 | 0x45 | 0x4B | 0x4C | 0x4E | 0x51..=0x59 | 0x5B..=0x5C => {
                Self::NUMERIC_PAD
            }
            // Help key.
            0x72 => Self::SECONDARY_FN | Self::HELP,
            // Arrow keys carry both SecondaryFn and NumericPad on macOS.
            0x7B..=0x7E => Self::SECONDARY_FN | Self::NUMERIC_PAD,
            // Function keys and Home/PageUp/ForwardDelete/End/PageDown.
            0x40
            | 0x47
            | 0x4F
            | 0x50
            | 0x5A
            | 0x60..=0x65
            | 0x67
            | 0x69..=0x6B
            | 0x6D
            | 0x6F
            | 0x71
            | 0x73..=0x7A => Self::SECONDARY_FN,
            _ => 0,
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum MacTextPiece {
    Tab,
    Return,
    Utf16(Vec<u16>),
}

/// Splits text for macOS `CGEventKeyboardSetUnicodeString`, which truncates
/// payloads past 20 UTF-16 code units and drops leading control characters.
/// Never splits a UTF-16 surrogate pair across chunks.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn macos_text_pieces(text: &str) -> Vec<MacTextPiece> {
    const MAX_UTF16_UNITS: usize = 20;
    let mut pieces = Vec::new();
    let mut chunk: Vec<u16> = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\t' => {
                if !chunk.is_empty() {
                    pieces.push(MacTextPiece::Utf16(std::mem::take(&mut chunk)));
                }
                pieces.push(MacTextPiece::Tab);
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if !chunk.is_empty() {
                    pieces.push(MacTextPiece::Utf16(std::mem::take(&mut chunk)));
                }
                pieces.push(MacTextPiece::Return);
            }
            '\n' => {
                if !chunk.is_empty() {
                    pieces.push(MacTextPiece::Utf16(std::mem::take(&mut chunk)));
                }
                pieces.push(MacTextPiece::Return);
            }
            c => {
                let mut buf = [0u16; 2];
                let units = c.encode_utf16(&mut buf);
                if chunk.len() + units.len() > MAX_UTF16_UNITS {
                    pieces.push(MacTextPiece::Utf16(std::mem::take(&mut chunk)));
                }
                chunk.extend_from_slice(units);
            }
        }
    }
    if !chunk.is_empty() {
        pieces.push(MacTextPiece::Utf16(chunk));
    }
    pieces
}

/// macOS input injector posting directly through CoreGraphics `CGEvent`.
///
/// Clamps `(x, y)` to the active macOS display layout. If the target lies
/// inside any active display rect it is preserved as-is; otherwise it is
/// clamped to the display containing `(cur_x, cur_y)` (or the first display).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn macos_clamp_point(
    x: f64,
    y: f64,
    cur_x: f64,
    cur_y: f64,
    displays: &[(f64, f64, f64, f64)],
) -> (f64, f64) {
    let contains = |(ox, oy, w, h): (f64, f64, f64, f64), px: f64, py: f64| {
        let max_x = ox + (w - 1.0).max(0.0);
        let max_y = oy + (h - 1.0).max(0.0);
        px >= ox && px <= max_x && py >= oy && py <= max_y
    };
    if displays.iter().copied().any(|r| contains(r, x, y)) {
        return (x, y);
    }
    let rect = displays
        .iter()
        .copied()
        .find(|&r| contains(r, cur_x, cur_y))
        .or_else(|| displays.first().copied())
        .unwrap_or((0.0, 0.0, 1.0, 1.0));
    let (ox, oy, w, h) = rect;
    let max_x = ox + (w - 1.0).max(0.0);
    let max_y = oy + (h - 1.0).max(0.0);
    (x.clamp(ox, max_x), y.clamp(oy, max_y))
}

/// Click count plus the last press time/position used for double-click detection.
#[cfg(target_os = "macos")]
type MacClickState = (i64, Option<(Instant, f64, f64)>);

/// Logical Quartz display bounds `(origin_x, origin_y, width, height)`.
#[cfg(target_os = "macos")]
type MacDisplayRect = (f64, f64, f64, f64);

#[cfg(target_os = "macos")]
pub(super) struct Injector {
    source: core_graphics::event_source::CGEventSource,
    flags: MacModifierFlags,
    pressed: u8,
    cursor: Option<(core_graphics::display::CGPoint, Instant)>,
    clicks: [MacClickState; 5],
    /// Cached active display bounds and main display bounds so 500-1000 Hz
    /// mouse movement does not query CoreGraphics WindowServer on every event.
    display_cache: Option<(Instant, MacDisplayRect, Vec<MacDisplayRect>)>,
}

#[cfg(target_os = "macos")]
impl Injector {
    const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(500);
    const DOUBLE_CLICK_SLOP_PT: f64 = 4.0;
    const CURSOR_CACHE_WINDOW: Duration = Duration::from_millis(50);
    const DISPLAY_CACHE_WINDOW: Duration = Duration::from_secs(1);

    pub(super) fn new() -> Result<Self, String> {
        #[link(name = "ApplicationServices", kind = "framework")]
        unsafe extern "C" {
            fn AXIsProcessTrusted() -> bool;
        }
        // SAFETY: `AXIsProcessTrusted` takes no arguments and is safe from any thread.
        if !unsafe { AXIsProcessTrusted() } {
            return Err(
                "cannot control the desktop's keyboard and mouse; grant Accessibility permission in System Settings"
                    .into(),
            );
        }
        let source = core_graphics::event_source::CGEventSource::new(
            core_graphics::event_source::CGEventSourceStateID::Private,
        )
        .map_err(|_| "cannot create macOS CoreGraphics event source".to_string())?;
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventSourceFlagsState(state_id: i32) -> u64;
        }
        const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
        let mut flags = MacModifierFlags::default();
        // SAFETY: `CGEventSourceFlagsState` is a pure query of current HID flags.
        let hid_flags =
            unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE) };
        if hid_flags & MacModifierFlags::ALPHA_SHIFT != 0 {
            flags.device_bits |= MacModifierFlags::ALPHA_SHIFT_STATELESS;
        }
        Ok(Self {
            source,
            flags,
            pressed: 0,
            cursor: None,
            clicks: [(0, None); 5],
            display_cache: None,
        })
    }

    fn cached_displays(&mut self) -> (MacDisplayRect, &[MacDisplayRect]) {
        use core_graphics::display::CGDisplay;
        let stale = self
            .display_cache
            .as_ref()
            .is_none_or(|(at, _, _)| at.elapsed() >= Self::DISPLAY_CACHE_WINDOW);
        if stale {
            let main = CGDisplay::main();
            let mb = main.bounds();
            let main_rect = (mb.origin.x, mb.origin.y, mb.size.width, mb.size.height);
            let rects: Vec<(f64, f64, f64, f64)> = CGDisplay::active_displays()
                .ok()
                .filter(|ids| !ids.is_empty())
                .unwrap_or_else(|| vec![main.id])
                .into_iter()
                .map(|id| {
                    let b = CGDisplay::new(id).bounds();
                    (b.origin.x, b.origin.y, b.size.width, b.size.height)
                })
                .collect();
            self.display_cache = Some((Instant::now(), main_rect, rects));
        }
        let (_, main_rect, rects) = self.display_cache.as_ref().unwrap();
        (*main_rect, rects.as_slice())
    }

    fn button_index(button: MouseButton) -> usize {
        match button {
            MouseButton::Left => 0,
            MouseButton::Right => 1,
            MouseButton::Middle => 2,
            MouseButton::Back => 3,
            MouseButton::Forward => 4,
        }
    }

    fn current_cursor(&self) -> core_graphics::display::CGPoint {
        // Prefer our recently posted cursor position so rapid [MouseAbs, Button]
        // batches don't read stale coordinates before WindowServer processes the move.
        if let Some((pos, at)) = self.cursor
            && at.elapsed() < Self::CURSOR_CACHE_WINDOW
        {
            return pos;
        }
        if let Ok(event) = core_graphics::event::CGEvent::new(self.source.clone()) {
            return event.location();
        }
        self.cursor
            .map(|(pos, _)| pos)
            .unwrap_or_else(|| core_graphics::display::CGPoint::new(0.0, 0.0))
    }

    fn motion_event_kind(
        &self,
    ) -> (
        core_graphics::event::CGEventType,
        core_graphics::event::CGMouseButton,
        Option<i64>,
    ) {
        use core_graphics::event::{CGEventType, CGMouseButton};
        if self.pressed & (1 << 0) != 0 {
            (CGEventType::LeftMouseDragged, CGMouseButton::Left, None)
        } else if self.pressed & (1 << 1) != 0 {
            (CGEventType::RightMouseDragged, CGMouseButton::Right, None)
        } else if self.pressed & (1 << 2) != 0 {
            (
                CGEventType::OtherMouseDragged,
                CGMouseButton::Center,
                Some(2),
            )
        } else if self.pressed & (1 << 3) != 0 {
            (
                CGEventType::OtherMouseDragged,
                CGMouseButton::Center,
                Some(3),
            )
        } else if self.pressed & (1 << 4) != 0 {
            (
                CGEventType::OtherMouseDragged,
                CGMouseButton::Center,
                Some(4),
            )
        } else {
            (CGEventType::MouseMoved, CGMouseButton::Left, None)
        }
    }

    fn post_motion(
        &mut self,
        dest: core_graphics::display::CGPoint,
        dx: i64,
        dy: i64,
    ) -> Result<(), ()> {
        use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, EventField};
        let (event_type, button, button_number) = self.motion_event_kind();
        let event = CGEvent::new_mouse_event(self.source.clone(), event_type, dest, button)?;
        if let Some(number) = button_number {
            event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, number);
        }
        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, dx);
        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, dy);
        event.set_flags(CGEventFlags::from_bits_retain(self.flags.flags()));
        event.post(CGEventTapLocation::HID);
        self.cursor = Some((dest, Instant::now()));
        Ok(())
    }

    fn move_abs(
        &mut self,
        x: f32,
        y: f32,
        _screen: (u32, u32),
        capture: Option<crate::displays::Area>,
    ) -> Result<(), ()> {
        use core_graphics::display::CGPoint;
        let (origin_x, origin_y, width, height) = match capture {
            Some(area) => (
                f64::from(area.x),
                f64::from(area.y),
                f64::from(area.width),
                f64::from(area.height),
            ),
            None => self.cached_displays().0,
        };
        let (px, py) = macos_abs_point(x, y, origin_x, origin_y, width, height);
        let cur = self.current_cursor();
        let dest = CGPoint::new(px, py);
        let dx = (dest.x - cur.x).round() as i64;
        let dy = (dest.y - cur.y).round() as i64;
        self.post_motion(dest, dx, dy)
    }

    fn move_rel(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        use core_graphics::display::CGPoint;
        let cur = self.current_cursor();
        let (px, py) = {
            let (_, rects) = self.cached_displays();
            macos_clamp_point(
                cur.x + f64::from(dx),
                cur.y + f64::from(dy),
                cur.x,
                cur.y,
                rects,
            )
        };
        let dest = CGPoint::new(px, py);
        self.post_motion(dest, i64::from(dx), i64::from(dy))
    }

    fn button(&mut self, button: MouseButton, down: bool) -> Result<(), ()> {
        use core_graphics::event::{
            CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
        };
        let idx = Self::button_index(button);
        if down {
            self.pressed |= 1 << idx;
        } else {
            self.pressed &= !(1 << idx);
        }
        let pos = self.current_cursor();
        let click_state = if down {
            let now = Instant::now();
            let (count, last) = &mut self.clicks[idx];
            let consecutive = last.is_some_and(|(at, lx, ly)| {
                now.saturating_duration_since(at) < Self::DOUBLE_CLICK_WINDOW
                    && (pos.x - lx).abs() <= Self::DOUBLE_CLICK_SLOP_PT
                    && (pos.y - ly).abs() <= Self::DOUBLE_CLICK_SLOP_PT
            });
            *count = if consecutive { *count + 1 } else { 1 };
            *last = Some((now, pos.x, pos.y));
            *count
        } else {
            self.clicks[idx].0.max(1)
        };
        let (event_type, cg_button, button_number) = match (button, down) {
            (MouseButton::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left, None),
            (MouseButton::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left, None),
            (MouseButton::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right, None),
            (MouseButton::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right, None),
            (MouseButton::Middle, true) => {
                (CGEventType::OtherMouseDown, CGMouseButton::Center, Some(2))
            }
            (MouseButton::Middle, false) => {
                (CGEventType::OtherMouseUp, CGMouseButton::Center, Some(2))
            }
            (MouseButton::Back, true) => {
                (CGEventType::OtherMouseDown, CGMouseButton::Center, Some(3))
            }
            (MouseButton::Back, false) => {
                (CGEventType::OtherMouseUp, CGMouseButton::Center, Some(3))
            }
            (MouseButton::Forward, true) => {
                (CGEventType::OtherMouseDown, CGMouseButton::Center, Some(4))
            }
            (MouseButton::Forward, false) => {
                (CGEventType::OtherMouseUp, CGMouseButton::Center, Some(4))
            }
        };
        let event = CGEvent::new_mouse_event(self.source.clone(), event_type, pos, cg_button)?;
        if let Some(number) = button_number {
            event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, number);
        }
        event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
        event.set_flags(CGEventFlags::from_bits_retain(self.flags.flags()));
        event.post(CGEventTapLocation::HID);
        self.cursor = Some((pos, Instant::now()));
        Ok(())
    }

    fn scroll(&mut self, dx: i32, dy: i32) -> Result<(), ()> {
        use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, ScrollEventUnit};
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let wheel_count = if dx != 0 { 2 } else { 1 };
        let event = CGEvent::new_scroll_event(
            self.source.clone(),
            ScrollEventUnit::LINE,
            wheel_count,
            dy.saturating_neg(),
            dx.saturating_neg(),
            0,
        )?;
        event.set_flags(CGEventFlags::from_bits_retain(self.flags.flags()));
        event.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn key(&mut self, raw: u16, down: bool) -> Result<(), ()> {
        use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, CGEventType};
        let flags = self.flags.update(raw, down);
        let event = CGEvent::new_keyboard_event(self.source.clone(), raw, down)?;
        if MacModifierFlags::is_modifier(raw) {
            event.set_type(CGEventType::FlagsChanged);
        }
        event.set_flags(CGEventFlags::from_bits_retain(flags));
        event.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<(), ()> {
        use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, KeyCode};
        for piece in macos_text_pieces(text) {
            match piece {
                MacTextPiece::Tab => {
                    self.key(KeyCode::TAB, true)?;
                    self.key(KeyCode::TAB, false)?;
                }
                MacTextPiece::Return => {
                    self.key(KeyCode::RETURN, true)?;
                    self.key(KeyCode::RETURN, false)?;
                }
                MacTextPiece::Utf16(units) => {
                    let down = CGEvent::new_keyboard_event(self.source.clone(), 0, true)?;
                    down.set_string_from_utf16_unchecked(&units);
                    down.set_flags(CGEventFlags::CGEventFlagNull);
                    down.post(CGEventTapLocation::HID);

                    let up = CGEvent::new_keyboard_event(self.source.clone(), 0, false)?;
                    up.set_flags(CGEventFlags::CGEventFlagNull);
                    up.post(CGEventTapLocation::HID);
                }
            }
        }
        Ok(())
    }

    pub(super) fn flush(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// Why the input injector thread exited.
#[derive(Debug, Clone)]
pub(super) enum InjectorExit {
    ConnectError(String),
    ReadyDropped,
    ChannelClosed,
    Cancelled,
    Panicked(String),
}

impl std::fmt::Display for InjectorExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConnectError(e) => write!(f, "input backend connect error: {e}"),
            Self::ReadyDropped => write!(f, "ready channel dropped before session started"),
            Self::ChannelClosed => write!(f, "input channel closed"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::Panicked(msg) => write!(f, "panic: {msg}"),
        }
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Replays the client's keyboard, mouse and game controllers on this computer.
pub(super) fn inject(
    rx: mpsc::Receiver<Input>,
    rumble: mpsc::UnboundedSender<proto::GamepadRumble>,
    screen: Arc<AtomicU64>,
    capture: Option<crate::displays::Area>,
    ready: oneshot::Sender<Result<(), String>>,
    cancelled: Arc<AtomicBool>,
    exited: oneshot::Sender<InjectorExit>,
) {
    let cancelled_for_log = cancelled.clone();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        inject_loop(rx, rumble, screen, capture, ready, cancelled)
    }));
    let reason = match outcome {
        Ok(reason) => reason,
        Err(payload) => InjectorExit::Panicked(panic_message(payload)),
    };
    let expected_stop =
        matches!(reason, InjectorExit::Cancelled) && cancelled_for_log.load(Ordering::Acquire);
    if !expected_stop {
        log::warn!("input injector exited: {reason}");
    }
    let _ = exited.send(reason);
}

fn inject_loop(
    mut rx: mpsc::Receiver<Input>,
    rumble: mpsc::UnboundedSender<proto::GamepadRumble>,
    screen: Arc<AtomicU64>,
    capture: Option<crate::displays::Area>,
    ready: oneshot::Sender<Result<(), String>>,
    cancelled: Arc<AtomicBool>,
) -> InjectorExit {
    let mut injector = match Injector::new() {
        Ok(injector) => injector,
        Err(e) => {
            let _ = ready.send(Err(e.clone()));
            return InjectorExit::ConnectError(e);
        }
    };
    if ready.send(Ok(())).is_err() {
        return InjectorExit::ReadyDropped;
    }
    let mut keys: HashSet<u16> = HashSet::new();
    let mut buttons: HashSet<MouseButton> = HashSet::new();
    let mut gamepads = gamepad::HostGamepads::new(rumble);

    let mut batch = Vec::with_capacity(16);
    let mut exit_reason = None;
    while let Some(first) = rx.blocking_recv() {
        if cancelled.load(Ordering::Acquire) {
            exit_reason = Some(InjectorExit::Cancelled);
            break;
        }
        batch.clear();
        crate::client::push_merged_motion(&mut batch, first);
        while let Ok(more) = rx.try_recv() {
            crate::client::push_merged_motion(&mut batch, more);
        }
        let current_screen = unpack_size(screen.load(Ordering::Relaxed));
        for msg in batch.drain(..) {
            let result = match msg {
                Input::MouseAbs { x, y } => injector.move_abs(x, y, current_screen, capture),
                Input::MouseRel { dx, dy } => injector.move_rel(dx, dy),
                Input::Button { button, down } => {
                    log::debug!("inject button {button:?} down={down}");
                    if down {
                        buttons.insert(button)
                    } else {
                        buttons.remove(&button)
                    };
                    injector.button(button, down)
                }
                Input::Scroll { dx, dy } => injector.scroll(dx, dy),
                Input::Key { code, down } => match native_key(code) {
                    Some(raw) => {
                        if down {
                            keys.insert(raw)
                        } else {
                            keys.remove(&raw)
                        };
                        let res = injector.key(raw, down);
                        log::debug!(
                            "inject key {code:?} raw={raw} down={down} ok={}",
                            res.is_ok()
                        );
                        res
                    }
                    None => {
                        log::debug!("no native mapping for input key {code:?}");
                        Ok(())
                    }
                },
                // Handled by the session, which owns the capture element.
                Input::DrawPointer { .. } => Ok(()),
                Input::Text { text } => {
                    let res = injector.text(&text);
                    log::debug!("inject text len={} ok={}", text.len(), res.is_ok());
                    res
                }
                Input::GamepadConnect { id } => {
                    gamepads.connect(id);
                    Ok(())
                }
                Input::GamepadDisconnect { id } => {
                    gamepads.disconnect(id);
                    Ok(())
                }
                Input::GamepadState { id, state } => {
                    gamepads.update(id, state);
                    Ok(())
                }
                Input::ReleaseAll => {
                    log::debug!(
                        "inject release_all (keys={} buttons={})",
                        keys.len(),
                        buttons.len()
                    );
                    release(&mut injector, &mut keys, &mut buttons);
                    gamepads.release_all();
                    Ok(())
                }
            };
            if result.is_err() {
                log::debug!("input injection failed");
            }
        }
        if let Err(err) = injector.flush() {
            log::warn!("input injector flush failed ({err}); reconnecting");
            match Injector::new() {
                Ok(reconnected) => {
                    injector = reconnected;
                    log::info!("input injector reconnected");
                }
                Err(connect_err) => {
                    exit_reason = Some(InjectorExit::ConnectError(connect_err));
                    break;
                }
            }
        }
    }
    release(&mut injector, &mut keys, &mut buttons);
    gamepads.release_all();
    let _ = injector.flush();
    exit_reason.unwrap_or_else(|| {
        if cancelled.load(Ordering::Acquire) {
            InjectorExit::Cancelled
        } else {
            InjectorExit::ChannelClosed
        }
    })
}

pub(super) fn release(
    injector: &mut Injector,
    keys: &mut HashSet<u16>,
    buttons: &mut HashSet<MouseButton>,
) {
    for raw in keys.drain() {
        let _ = injector.key(raw, false);
    }
    for b in buttons.drain() {
        let _ = injector.button(b, false);
    }
}

/// The key code this OS's input API expects for a physical key.
pub(super) fn native_key(code: winit::keyboard::KeyCode) -> Option<u16> {
    use winit::platform::scancode::PhysicalKeyExtScancode;
    let scan = code.to_scancode()?;
    // winit gives Linux evdev codes; X11 key codes are those plus 8.
    let raw = if cfg!(target_os = "linux") {
        scan + 8
    } else {
        scan
    };
    u16::try_from(raw).ok()
}

#[cfg(target_os = "linux")]
#[test]
fn unicode_keysyms_keep_latin_and_special_keys() {
    assert_eq!(x11_symbol('é'), Some(0xe9));
    assert_eq!(x11_symbol('🦀'), Some(0x0101f980));
    assert_eq!(x11_symbol('\n'), Some(0xff0d));
    assert_eq!(x11_symbol('\0'), None);
}

#[cfg(all(test, target_os = "linux"))]
#[test]
#[ignore = "sends synthetic text to a spare X server"]
fn spare_x_unicode_mapping_is_released_on_disconnect() {
    use x11rb::protocol::xproto::ConnectionExt;
    assert!(std::env::var_os("COMPUTER_LINK_SPARE_X").is_some());
    let (conn, _) = x11rb::connect(None).unwrap();
    let mut injector = Injector::new().unwrap();
    injector.text("字🦀").unwrap();
    injector.flush().unwrap();
    let mappings = injector.text_keys.clone();
    assert_eq!(mappings.len(), 2);
    let read = |code| {
        conn.get_keyboard_mapping(code, 1)
            .unwrap()
            .reply()
            .unwrap()
            .keysyms
    };
    for &(code, sym) in &mappings {
        assert_eq!(read(code)[0], sym);
    }
    drop(injector);
    for (code, _) in mappings {
        assert!(read(code).iter().all(|k| *k == 0));
    }
}
