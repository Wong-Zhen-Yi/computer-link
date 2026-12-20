//! Linux virtual Xbox 360 game controllers via `/dev/uinput`, including
//! force-feedback (`FF_RUMBLE`) forwarding back to the viewer.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context, Result, bail};
use tokio::sync::mpsc;

use super::{MAX_CONTROLLERS, VIRTUAL_NAME_PREFIX};
use crate::proto::{GamepadFeatures, GamepadRumble, GamepadState, gamepad_buttons as btn};

const UINPUT_PATH: &str = "/dev/uinput";
const UINPUT_MAX_NAME_SIZE: usize = 80;

const BUS_USB: u16 = 0x0003;
// Microsoft Xbox 360 Wired Controller (recognized out of the box by SDL, Steam, Proton, Wine).
const XBOX360_VENDOR: u16 = 0x045e;
const XBOX360_PRODUCT: u16 = 0x028e;
const XBOX360_VERSION: u16 = 0x0110;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const EV_FF: u16 = 0x15;
const EV_UINPUT: u16 = 0x0101;

const SYN_REPORT: u16 = 0x00;

const UI_FF_UPLOAD: u16 = 1;
const UI_FF_ERASE: u16 = 2;

const FF_RUMBLE: u16 = 0x50;
const FF_PERIODIC: u16 = 0x51;
const FF_SQUARE: u16 = 0x58;
const FF_TRIANGLE: u16 = 0x59;
const FF_SINE: u16 = 0x5a;
const FF_GAIN: u16 = 0x60;

// Linux evdev codes for Xbox 360 (`xpad`). Note that in `input-event-codes.h`,
// `BTN_X` (`0x133`) is aliased to `BTN_NORTH` and `BTN_Y` (`0x134`) to `BTN_WEST`,
// matching the Xbox 360 driver's button order.
const BTN_A: u16 = 0x130;
const BTN_B: u16 = 0x131;
const BTN_X: u16 = 0x133;
const BTN_Y: u16 = 0x134;
const BTN_TL: u16 = 0x136;
const BTN_TR: u16 = 0x137;
const BTN_SELECT: u16 = 0x13a;
const BTN_START: u16 = 0x13b;
const BTN_MODE: u16 = 0x13c;
const BTN_THUMBL: u16 = 0x13d;
const BTN_THUMBR: u16 = 0x13e;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_Z: u16 = 0x02;
const ABS_RX: u16 = 0x03;
const ABS_RY: u16 = 0x04;
const ABS_RZ: u16 = 0x05;
const ABS_HAT0X: u16 = 0x10;
const ABS_HAT0Y: u16 = 0x11;

const BUTTON_MAP: &[(u16, u16)] = &[
    (btn::SOUTH, BTN_A),
    (btn::EAST, BTN_B),
    (btn::WEST, BTN_X),
    (btn::NORTH, BTN_Y),
    (btn::LEFT_SHOULDER, BTN_TL),
    (btn::RIGHT_SHOULDER, BTN_TR),
    (btn::BACK, BTN_SELECT),
    (btn::START, BTN_START),
    (btn::GUIDE, BTN_MODE),
    (btn::LEFT_THUMB, BTN_THUMBL),
    (btn::RIGHT_THUMB, BTN_THUMBR),
];

const UINPUT_IOCTL_BASE: u32 = b'U' as u32;

const fn ioc(dir: u32, typ: u32, nr: u32, size: usize) -> libc::Ioctl {
    ((dir << 30) | ((size as u32) << 16) | (typ << 8) | nr) as libc::Ioctl
}

const fn io_none(nr: u32) -> libc::Ioctl {
    ioc(0, UINPUT_IOCTL_BASE, nr, 0)
}

const fn iow<T>(nr: u32) -> libc::Ioctl {
    ioc(1, UINPUT_IOCTL_BASE, nr, size_of::<T>())
}

const fn iowr<T>(nr: u32) -> libc::Ioctl {
    ioc(3, UINPUT_IOCTL_BASE, nr, size_of::<T>())
}

const UI_DEV_CREATE: libc::Ioctl = io_none(1);
const UI_DEV_DESTROY: libc::Ioctl = io_none(2);
const UI_DEV_SETUP: libc::Ioctl = iow::<UinputSetup>(3);
const UI_ABS_SETUP: libc::Ioctl = iow::<UinputAbsSetup>(4);
const UI_SET_EVBIT: libc::Ioctl = iow::<libc::c_int>(100);
const UI_SET_KEYBIT: libc::Ioctl = iow::<libc::c_int>(101);
const UI_SET_ABSBIT: libc::Ioctl = iow::<libc::c_int>(103);
const UI_SET_FFBIT: libc::Ioctl = iow::<libc::c_int>(107);
const UI_BEGIN_FF_UPLOAD: libc::Ioctl = iowr::<UinputFfUpload>(200);
const UI_END_FF_UPLOAD: libc::Ioctl = iow::<UinputFfUpload>(201);
const UI_BEGIN_FF_ERASE: libc::Ioctl = iowr::<UinputFfErase>(202);
const UI_END_FF_ERASE: libc::Ioctl = iow::<UinputFfErase>(203);

#[repr(C)]
#[derive(Clone, Copy)]
struct InputEvent {
    time: libc::timeval,
    ev_type: u16,
    code: u16,
    value: i32,
}

impl InputEvent {
    const fn new(ev_type: u16, code: u16, value: i32) -> Self {
        Self {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            ev_type,
            code,
            value,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputSetup {
    id: InputId,
    name: [u8; UINPUT_MAX_NAME_SIZE],
    ff_effects_max: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputAbsSetup {
    code: u16,
    absinfo: InputAbsInfo,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FfTrigger {
    button: u16,
    interval: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FfReplay {
    length: u16,
    delay: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FfRumbleEffect {
    strong_magnitude: u16,
    weak_magnitude: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FfPeriodicLayout {
    _waveform: u16,
    _period: u16,
    magnitude: i16,
    _offset: i16,
    _phase: u16,
    _envelope: [u16; 4],
    _custom_len: u32,
    _custom_data: *mut i16,
}

#[repr(C)]
#[derive(Clone, Copy)]
union FfEffectUnion {
    rumble: FfRumbleEffect,
    periodic: FfPeriodicLayout,
    _raw: [u8; 28],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FfEffect {
    effect_type: u16,
    id: i16,
    direction: u16,
    trigger: FfTrigger,
    replay: FfReplay,
    u: FfEffectUnion,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputFfUpload {
    request_id: u32,
    retval: i32,
    effect: FfEffect,
    old: FfEffect,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputFfErase {
    request_id: u32,
    retval: i32,
    effect_id: u32,
}

// Verify ABI layout on 64-bit Linux against linux/uinput.h.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<InputEvent>() == 24);
    assert!(size_of::<InputId>() == 8);
    assert!(size_of::<InputAbsInfo>() == 24);
    assert!(size_of::<UinputSetup>() == 92);
    assert!(size_of::<UinputAbsSetup>() == 28);
    assert!(size_of::<FfEffect>() == 48);
    assert!(size_of::<UinputFfUpload>() == 104);
    assert!(size_of::<UinputFfErase>() == 12);
};

/// Availability of `/dev/uinput` for `cl config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UinputStatus {
    Ready,
    Missing,
    PermissionDenied,
    Unavailable,
}

pub fn uinput_status() -> UinputStatus {
    if !Path::new(UINPUT_PATH).exists() {
        return UinputStatus::Missing;
    }
    match OpenOptions::new().read(true).write(true).open(UINPUT_PATH) {
        Ok(_) => UinputStatus::Ready,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => UinputStatus::PermissionDenied,
        Err(e) if e.kind() == io::ErrorKind::NotFound => UinputStatus::Missing,
        Err(_) => UinputStatus::Unavailable,
    }
}

pub fn host_features() -> GamepadFeatures {
    let supported = uinput_status() == UinputStatus::Ready;
    GamepadFeatures {
        supported,
        rumble: supported,
    }
}

pub struct HostGamepads {
    slots: [Option<UinputPad>; MAX_CONTROLLERS],
    rumble: mpsc::UnboundedSender<GamepadRumble>,
}

impl HostGamepads {
    pub fn new(rumble: mpsc::UnboundedSender<GamepadRumble>) -> Self {
        Self {
            slots: std::array::from_fn(|_| None),
            rumble,
        }
    }

    pub fn connect(&mut self, id: u8) {
        let idx = usize::from(id);
        if idx >= MAX_CONTROLLERS || self.slots[idx].is_some() {
            return;
        }
        match UinputPad::new(id, self.rumble.clone()) {
            Ok(pad) => {
                log::info!("virtual controller {} connected", idx + 1);
                self.slots[idx] = Some(pad);
            }
            Err(e) => log::warn!("could not create virtual controller {}: {e:#}", idx + 1),
        }
    }

    pub fn disconnect(&mut self, id: u8) {
        let idx = usize::from(id);
        if idx < MAX_CONTROLLERS && self.slots[idx].take().is_some() {
            log::info!("virtual controller {} disconnected", idx + 1);
        }
    }

    pub fn update(&mut self, id: u8, state: GamepadState) {
        let idx = usize::from(id);
        if idx >= MAX_CONTROLLERS {
            return;
        }
        if self.slots[idx].is_none() {
            self.connect(id);
        }
        if let Some(pad) = &mut self.slots[idx]
            && let Err(e) = pad.update(state)
        {
            log::debug!("virtual controller {} write failed: {e:#}", idx + 1);
        }
    }

    pub fn release_all(&mut self) {
        let neutral = GamepadState::default();
        for pad in self.slots.iter_mut().flatten() {
            let _ = pad.update(neutral);
        }
    }
}

struct UinputPad {
    fd: OwnedFd,
    state: GamepadState,
    stop: Arc<AtomicBool>,
    wake_fd: Option<OwnedFd>,
    ff_thread: Option<JoinHandle<()>>,
}

impl UinputPad {
    fn new(id: u8, rumble: mpsc::UnboundedSender<GamepadRumble>) -> Result<Self> {
        let raw = unsafe {
            libc::open(
                c"/dev/uinput".as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error()).context("open /dev/uinput");
        }
        // SAFETY: `raw` is a fresh open file descriptor owned by this struct.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let raw_fd = fd.as_raw_fd();

        for ev in [EV_SYN, EV_KEY, EV_ABS, EV_FF] {
            ioctl_int(raw_fd, UI_SET_EVBIT, ev as libc::c_int).context("UI_SET_EVBIT")?;
        }
        for ff in [
            FF_RUMBLE,
            FF_PERIODIC,
            FF_SQUARE,
            FF_TRIANGLE,
            FF_SINE,
            FF_GAIN,
        ] {
            ioctl_int(raw_fd, UI_SET_FFBIT, ff as libc::c_int).context("UI_SET_FFBIT")?;
        }
        for &(_, code) in BUTTON_MAP {
            ioctl_int(raw_fd, UI_SET_KEYBIT, code as libc::c_int).context("UI_SET_KEYBIT")?;
        }

        let axes = [
            (ABS_X, -32768, 32767),
            (ABS_Y, -32768, 32767),
            (ABS_Z, 0, 255),
            (ABS_RX, -32768, 32767),
            (ABS_RY, -32768, 32767),
            (ABS_RZ, 0, 255),
            (ABS_HAT0X, -1, 1),
            (ABS_HAT0Y, -1, 1),
        ];
        for (code, minimum, maximum) in axes {
            ioctl_int(raw_fd, UI_SET_ABSBIT, code as libc::c_int).context("UI_SET_ABSBIT")?;
            let abs = UinputAbsSetup {
                code,
                absinfo: InputAbsInfo {
                    value: 0,
                    minimum,
                    maximum,
                    fuzz: 0,
                    flat: 0,
                    resolution: 0,
                },
            };
            ioctl_ptr(raw_fd, UI_ABS_SETUP, &abs).context("UI_ABS_SETUP")?;
        }

        let mut name = [0u8; UINPUT_MAX_NAME_SIZE];
        let label = format!("{VIRTUAL_NAME_PREFIX} {}", usize::from(id) + 1);
        let bytes = label.as_bytes();
        let copy_len = bytes.len().min(UINPUT_MAX_NAME_SIZE - 1);
        name[..copy_len].copy_from_slice(&bytes[..copy_len]);

        let setup = UinputSetup {
            id: InputId {
                bustype: BUS_USB,
                vendor: XBOX360_VENDOR,
                product: XBOX360_PRODUCT,
                version: XBOX360_VERSION,
            },
            name,
            ff_effects_max: 16,
        };
        ioctl_ptr(raw_fd, UI_DEV_SETUP, &setup).context("UI_DEV_SETUP")?;
        ioctl_none(raw_fd, UI_DEV_CREATE).context("UI_DEV_CREATE")?;

        // SAFETY: creating a non-blocking close-on-exec eventfd so the FF
        // thread blocks in poll(-1) with zero idle wakeups until drop.
        let wake_raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        let wake_fd = (wake_raw >= 0).then(|| unsafe { OwnedFd::from_raw_fd(wake_raw) });
        let wake_raw_fd = wake_fd.as_ref().map(AsRawFd::as_raw_fd);

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let ff_thread = std::thread::Builder::new()
            .name(format!("uinput-ff-{}", usize::from(id) + 1))
            .spawn(move || run_ff_loop(raw_fd, wake_raw_fd, id, rumble, &stop_flag))
            .ok();

        Ok(Self {
            fd,
            state: GamepadState::default(),
            stop,
            wake_fd,
            ff_thread,
        })
    }

    fn update(&mut self, next: GamepadState) -> Result<()> {
        let prev = self.state;
        if next == prev {
            return Ok(());
        }

        let mut events = [InputEvent::new(EV_SYN, SYN_REPORT, 0); 24];
        let mut count = 0usize;
        let mut push = |ev_type: u16, code: u16, value: i32| {
            events[count] = InputEvent::new(ev_type, code, value);
            count += 1;
        };

        let changed_buttons = prev.buttons ^ next.buttons;
        if changed_buttons != 0 {
            for &(bit, code) in BUTTON_MAP {
                if changed_buttons & bit != 0 {
                    push(EV_KEY, code, i32::from(next.buttons & bit != 0));
                }
            }
            let prev_hat_x = hat_axis(prev.buttons, btn::DPAD_LEFT, btn::DPAD_RIGHT);
            let next_hat_x = hat_axis(next.buttons, btn::DPAD_LEFT, btn::DPAD_RIGHT);
            if prev_hat_x != next_hat_x {
                push(EV_ABS, ABS_HAT0X, next_hat_x);
            }
            let prev_hat_y = hat_axis(prev.buttons, btn::DPAD_UP, btn::DPAD_DOWN);
            let next_hat_y = hat_axis(next.buttons, btn::DPAD_UP, btn::DPAD_DOWN);
            if prev_hat_y != next_hat_y {
                push(EV_ABS, ABS_HAT0Y, next_hat_y);
            }
        }

        if prev.left_trigger != next.left_trigger {
            push(EV_ABS, ABS_Z, i32::from(next.left_trigger));
        }
        if prev.right_trigger != next.right_trigger {
            push(EV_ABS, ABS_RZ, i32::from(next.right_trigger));
        }
        if prev.left_x != next.left_x {
            push(EV_ABS, ABS_X, i32::from(next.left_x));
        }
        if prev.left_y != next.left_y {
            push(EV_ABS, ABS_Y, invert_axis(next.left_y));
        }
        if prev.right_x != next.right_x {
            push(EV_ABS, ABS_RX, i32::from(next.right_x));
        }
        if prev.right_y != next.right_y {
            push(EV_ABS, ABS_RY, invert_axis(next.right_y));
        }

        drop(push);
        if count == 0 {
            self.state = next;
            return Ok(());
        }
        events[count] = InputEvent::new(EV_SYN, SYN_REPORT, 0);
        count += 1;

        let byte_len = count * size_of::<InputEvent>();
        // SAFETY: `events` is a contiguous `#[repr(C)]` slice valid for `byte_len` bytes.
        let written = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                events.as_ptr().cast::<libc::c_void>(),
                byte_len,
            )
        };
        if written < 0 {
            return Err(io::Error::last_os_error()).context("write /dev/uinput");
        }
        if written as usize != byte_len {
            bail!("short write to /dev/uinput ({written} of {byte_len} bytes)");
        }
        self.state = next;
        Ok(())
    }
}

impl Drop for UinputPad {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(wake) = self.wake_fd.as_ref() {
            let one = 1u64;
            // SAFETY: writing an 8-byte u64 counter increment to a valid eventfd.
            let _ = unsafe {
                libc::write(
                    wake.as_raw_fd(),
                    (&raw const one).cast::<libc::c_void>(),
                    size_of::<u64>(),
                )
            };
        }
        if let Some(thread) = self.ff_thread.take() {
            let _ = thread.join();
        }
        let _ = ioctl_none(self.fd.as_raw_fd(), UI_DEV_DESTROY);
    }
}

fn hat_axis(buttons: u16, neg_bit: u16, pos_bit: u16) -> i32 {
    i32::from(buttons & pos_bit != 0) - i32::from(buttons & neg_bit != 0)
}

pub(crate) fn invert_axis(v: i16) -> i32 {
    // Wire: +32767 is up, -32768 is down.
    // Linux evdev ABS_Y/ABS_RY: -32768 is up, +32767 is down.
    if v == i16::MIN {
        i32::from(i16::MAX)
    } else if v == i16::MAX {
        i32::from(i16::MIN)
    } else {
        -i32::from(v)
    }
}

fn run_ff_loop(
    fd: RawFd,
    wake_fd: Option<RawFd>,
    slot_id: u8,
    rumble_tx: mpsc::UnboundedSender<GamepadRumble>,
    stop: &AtomicBool,
) {
    let mut effects: HashMap<u16, (u16, u16)> = HashMap::new();
    let mut playing: HashMap<u16, bool> = HashMap::new();
    let mut gain: u32 = 0xFFFF;
    let mut last_sent = (0u8, 0u8);

    let emit = |effects: &HashMap<u16, (u16, u16)>,
                playing: &HashMap<u16, bool>,
                gain: u32,
                last_sent: &mut (u8, u8)| {
        let mut strong: u32 = 0;
        let mut weak: u32 = 0;
        for (&id, &active) in playing {
            if active && let Some(&(s, w)) = effects.get(&id) {
                strong = strong.max(u32::from(s));
                weak = weak.max(u32::from(w));
            }
        }
        let large_motor = (((strong * gain) / 0xFFFF) >> 8).min(255) as u8;
        let small_motor = (((weak * gain) / 0xFFFF) >> 8).min(255) as u8;
        if (large_motor, small_motor) != *last_sent {
            *last_sent = (large_motor, small_motor);
            let _ = rumble_tx.send(GamepadRumble {
                id: slot_id,
                large_motor,
                small_motor,
            });
        }
    };

    while !stop.load(Ordering::Acquire) {
        let revents = if let Some(wake) = wake_fd {
            let mut pfds = [
                libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `pfds` points to two valid `pollfd` entries.
            let ready = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
            if ready <= 0 || stop.load(Ordering::Acquire) {
                continue;
            }
            pfds[0].revents
        } else {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` points to a single valid `pollfd`.
            let ready = unsafe { libc::poll(&mut pfd, 1, 25) };
            if ready <= 0 {
                continue;
            }
            pfd.revents
        };
        if revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }
        if revents & libc::POLLIN == 0 {
            continue;
        }
        loop {
            let mut ev = MaybeUninit::<InputEvent>::uninit();
            // SAFETY: reading into an initialized-sized `InputEvent` buffer from `fd`.
            let n = unsafe {
                libc::read(
                    fd,
                    ev.as_mut_ptr().cast::<libc::c_void>(),
                    size_of::<InputEvent>(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::Interrupted
                {
                    break;
                }
                return;
            }
            if (n as usize) < size_of::<InputEvent>() {
                break;
            }
            // SAFETY: kernel wrote a complete `InputEvent`.
            let ev = unsafe { ev.assume_init() };
            match (ev.ev_type, ev.code) {
                (EV_UINPUT, UI_FF_UPLOAD) => {
                    // SAFETY: zero-initialized `UinputFfUpload` is valid before ioctl fills it.
                    let mut upload: UinputFfUpload = unsafe { std::mem::zeroed() };
                    upload.request_id = ev.value as u32;
                    if ioctl_mut(fd, UI_BEGIN_FF_UPLOAD, &mut upload).is_ok() {
                        if upload.effect.id >= 0 {
                            let eid = upload.effect.id as u16;
                            let motors = match upload.effect.effect_type {
                                FF_RUMBLE => {
                                    // SAFETY: `effect_type == FF_RUMBLE` selects `rumble`.
                                    let r = unsafe { upload.effect.u.rumble };
                                    Some((r.strong_magnitude, r.weak_magnitude))
                                }
                                FF_PERIODIC => {
                                    // SAFETY: `effect_type == FF_PERIODIC` selects `periodic`.
                                    let p = unsafe { upload.effect.u.periodic };
                                    let mag = (p.magnitude.unsigned_abs()).saturating_mul(2);
                                    Some((mag, mag))
                                }
                                _ => None,
                            };
                            if let Some(motors) = motors {
                                effects.insert(eid, motors);
                                if playing.get(&eid).copied().unwrap_or(false) {
                                    emit(&effects, &playing, gain, &mut last_sent);
                                }
                            }
                        }
                        upload.retval = 0;
                        let _ = ioctl_mut(fd, UI_END_FF_UPLOAD, &mut upload);
                    }
                }
                (EV_UINPUT, UI_FF_ERASE) => {
                    let mut erase = UinputFfErase {
                        request_id: ev.value as u32,
                        retval: 0,
                        effect_id: 0,
                    };
                    if ioctl_mut(fd, UI_BEGIN_FF_ERASE, &mut erase).is_ok() {
                        if let Ok(eid) = u16::try_from(erase.effect_id) {
                            effects.remove(&eid);
                            if playing.remove(&eid).unwrap_or(false) {
                                emit(&effects, &playing, gain, &mut last_sent);
                            }
                        }
                        erase.retval = 0;
                        let _ = ioctl_mut(fd, UI_END_FF_ERASE, &mut erase);
                    }
                }
                (EV_FF, FF_GAIN) => {
                    gain = (ev.value.clamp(0, 0xFFFF)) as u32;
                    emit(&effects, &playing, gain, &mut last_sent);
                }
                (EV_FF, eid) => {
                    playing.insert(eid, ev.value > 0);
                    emit(&effects, &playing, gain, &mut last_sent);
                }
                _ => {}
            }
        }
    }
}

fn ioctl_none(fd: RawFd, request: libc::Ioctl) -> io::Result<()> {
    // SAFETY: `request` takes no argument.
    let rc = unsafe { libc::ioctl(fd, request) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn ioctl_int(fd: RawFd, request: libc::Ioctl, val: libc::c_int) -> io::Result<()> {
    // SAFETY: `request` expects an integer argument by value.
    let rc = unsafe { libc::ioctl(fd, request, val) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn ioctl_ptr<T>(fd: RawFd, request: libc::Ioctl, val: &T) -> io::Result<()> {
    // SAFETY: `val` points to a valid `#[repr(C)]` struct expected by `request`.
    let rc = unsafe { libc::ioctl(fd, request, val as *const T) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn ioctl_mut<T>(fd: RawFd, request: libc::Ioctl, val: &mut T) -> io::Result<()> {
    // SAFETY: `val` points to a valid mutable `#[repr(C)]` struct expected by `request`.
    let rc = unsafe { libc::ioctl(fd, request, val as *mut T) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invert_axis_preserves_full_signed_range() {
        assert_eq!(invert_axis(0), 0);
        assert_eq!(invert_axis(i16::MAX), i32::from(i16::MIN));
        assert_eq!(invert_axis(i16::MIN), i32::from(i16::MAX));
        assert_eq!(invert_axis(16384), -16384);
        assert_eq!(invert_axis(-16384), 16384);
    }

    #[test]
    fn hat_axis_maps_dpad_bits_to_evdev_hat() {
        assert_eq!(hat_axis(0, btn::DPAD_LEFT, btn::DPAD_RIGHT), 0);
        assert_eq!(
            hat_axis(btn::DPAD_LEFT, btn::DPAD_LEFT, btn::DPAD_RIGHT),
            -1
        );
        assert_eq!(
            hat_axis(btn::DPAD_RIGHT, btn::DPAD_LEFT, btn::DPAD_RIGHT),
            1
        );
        assert_eq!(
            hat_axis(
                btn::DPAD_LEFT | btn::DPAD_RIGHT,
                btn::DPAD_LEFT,
                btn::DPAD_RIGHT
            ),
            0
        );
        assert_eq!(hat_axis(btn::DPAD_UP, btn::DPAD_UP, btn::DPAD_DOWN), -1);
        assert_eq!(hat_axis(btn::DPAD_DOWN, btn::DPAD_UP, btn::DPAD_DOWN), 1);
    }
}
