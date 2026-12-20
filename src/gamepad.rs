//! Game controller capture on the viewer (Apple `GameController.framework` on
//! macOS, `gilrs` on Linux and Windows) and virtual controller injection on the
//! host (Linux `/dev/uinput`, Windows USB/IP or ViGEmBus).
//!
//! Up to four Xbox-layout controllers are forwarded during Game sessions, with
//! host rumble feedback sent back on the `framelink` gamepad-rumble stream.

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(any(windows, test))]
mod usb;
#[cfg(windows)]
pub mod windows;

#[cfg(not(target_os = "macos"))]
use std::sync::Arc;
#[cfg(not(target_os = "macos"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_os = "macos"))]
use std::thread::JoinHandle;
#[cfg(not(target_os = "macos"))]
use std::time::Duration;

use anyhow::Result;
#[cfg(not(target_os = "macos"))]
use anyhow::anyhow;
#[cfg(not(target_os = "macos"))]
use gilrs::ev::filter::{Filter, axis_dpad_to_button};
#[cfg(not(target_os = "macos"))]
use gilrs::ff::{
    BaseEffect, BaseEffectType, Effect, EffectBuilder, Envelope, Repeat, Replay, Ticks,
};
#[cfg(not(target_os = "macos"))]
use gilrs::{Axis, Button, EventType, Gamepad, GamepadId, Gilrs, GilrsBuilder};
use tokio::sync::{mpsc, watch};

#[cfg(not(target_os = "macos"))]
use crate::proto::gamepad_buttons as btn;
use crate::proto::{GamepadFeatures, GamepadRumble, GamepadState, Input};

#[cfg(target_os = "linux")]
use linux as os;
#[cfg(target_os = "macos")]
use macos as os;
#[cfg(windows)]
use windows as os;

/// Maximum simultaneous forwarded game controllers (matches XInput's 4 slots).
pub const MAX_CONTROLLERS: usize = 4;

/// Device name prefix used for virtual controllers created by Computer Link.
/// Viewers skip devices with this prefix so loopback sessions cannot feed a
/// virtual controller back into itself.
pub const VIRTUAL_NAME_PREFIX: &str = "Computer Link Virtual Controller";

/// Whether this host OS can create virtual game controllers and return rumble.
pub fn host_features() -> GamepadFeatures {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    {
        os::host_features()
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        GamepadFeatures::default()
    }
}

/// Manages up to [`MAX_CONTROLLERS`] virtual game controllers on the host.
pub struct HostGamepads {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    inner: os::HostGamepads,
}

impl HostGamepads {
    pub fn new(rumble: mpsc::UnboundedSender<GamepadRumble>) -> Self {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        {
            Self {
                inner: os::HostGamepads::new(rumble),
            }
        }
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        {
            let _ = rumble;
            Self {}
        }
    }

    pub fn connect(&mut self, id: u8) {
        if usize::from(id) >= MAX_CONTROLLERS {
            log::debug!("ignoring controller connect for out-of-range slot {id}");
            return;
        }
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        self.inner.connect(id);
    }

    pub fn disconnect(&mut self, id: u8) {
        if usize::from(id) >= MAX_CONTROLLERS {
            return;
        }
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        self.inner.disconnect(id);
    }

    pub fn update(&mut self, id: u8, state: GamepadState) {
        if usize::from(id) >= MAX_CONTROLLERS {
            return;
        }
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        self.inner.update(id, state);
    }

    /// Resets every connected virtual controller to neutral (buttons up,
    /// triggers 0, sticks centered) without unplugging them.
    pub fn release_all(&mut self) {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        self.inner.release_all();
    }
}

#[cfg(not(target_os = "macos"))]
struct ActiveRumble {
    large_motor: u8,
    small_motor: u8,
    effect: Effect,
}

#[cfg(not(target_os = "macos"))]
struct ClientSlot {
    gid: GamepadId,
    last_sent: GamepadState,
    rumble: Option<ActiveRumble>,
}

/// Polls physical game controllers on the viewer and forwards them as `Input`
/// messages while applying incoming `GamepadRumble` feedback.
#[cfg(target_os = "macos")]
pub struct ClientReader {
    _inner: macos::ClientReader,
}

#[cfg(target_os = "macos")]
impl ClientReader {
    pub fn start(
        input: mpsc::UnboundedSender<Input>,
        focus: watch::Receiver<bool>,
        rumble: mpsc::UnboundedReceiver<GamepadRumble>,
    ) -> Result<Self> {
        Ok(Self {
            _inner: macos::ClientReader::start(input, focus, rumble, true)?,
        })
    }
}

/// Polls physical game controllers on the viewer and forwards them as `Input`
/// messages while applying incoming `GamepadRumble` feedback.
#[cfg(not(target_os = "macos"))]
pub struct ClientReader {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

#[cfg(not(target_os = "macos"))]
impl ClientReader {
    pub fn start(
        input: mpsc::UnboundedSender<Input>,
        focus: watch::Receiver<bool>,
        rumble: mpsc::UnboundedReceiver<GamepadRumble>,
    ) -> Result<Self> {
        Self::start_with_options(input, focus, rumble, true)
    }

    fn start_with_options(
        input: mpsc::UnboundedSender<Input>,
        focus: watch::Receiver<bool>,
        rumble: mpsc::UnboundedReceiver<GamepadRumble>,
        skip_virtual: bool,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let stop_flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("gamepad-client".into())
            .spawn(move || {
                // Disable gilrs's built-in deadzone and jitter filters so games on
                // the host receive full stick resolution and apply their own deadzones.
                let mut gilrs = match GilrsBuilder::new().with_default_filters(false).build() {
                    Ok(g) => {
                        let _ = ready_tx.send(Ok(()));
                        g
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow!("could not initialize gilrs: {e}")));
                        return;
                    }
                };
                run_client_loop(&mut gilrs, input, focus, rumble, &stop_flag, skip_virtual);
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!("gamepad reader thread exited during startup"))
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl Drop for ClientReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn run_client_loop(
    gilrs: &mut Gilrs,
    input: mpsc::UnboundedSender<Input>,
    mut focus: watch::Receiver<bool>,
    mut rumble: mpsc::UnboundedReceiver<GamepadRumble>,
    stop: &AtomicBool,
    skip_virtual: bool,
) {
    let mut slots: [Option<ClientSlot>; MAX_CONTROLLERS] = std::array::from_fn(|_| None);
    let mut focused = *focus.borrow_and_update();

    // Register controllers already connected before the session started.
    let initial: Vec<(GamepadId, String)> = gilrs
        .gamepads()
        .filter(|(_, gp)| gp.is_connected() && !(skip_virtual && is_virtual_gamepad(*gp)))
        .map(|(gid, gp)| (gid, gp.name().to_owned()))
        .collect();
    for (gid, name) in initial {
        connect_slot(&mut slots, gilrs, gid, &name, focused, &input);
    }

    const ACTIVE_POLL_TIMEOUT: Duration = if cfg!(target_os = "linux") {
        // Linux gilrs uses epoll_wait and wakes immediately on evdev input or
        // udev hotplug; this timeout only bounds focus/rumble/stop checks.
        Duration::from_millis(16)
    } else {
        Duration::from_millis(4)
    };
    const IDLE_POLL_TIMEOUT: Duration = Duration::from_millis(250);
    const UNFOCUSED_POLL_TIMEOUT: Duration = Duration::from_millis(100);
    while !stop.load(Ordering::Acquire) {
        if input.is_closed() {
            break;
        }

        let has_connected = slots.iter().any(Option::is_some);
        let timeout = if !has_connected {
            IDLE_POLL_TIMEOUT
        } else if !focused {
            UNFOCUSED_POLL_TIMEOUT
        } else {
            ACTIVE_POLL_TIMEOUT
        };

        // Wait for the next controller event, then drain any queued burst.
        let mut dirty = [false; MAX_CONTROLLERS];
        if let Some(first) = gilrs.next_event_blocking(Some(timeout)) {
            process_gilrs_event(
                gilrs,
                first,
                &mut slots,
                &mut dirty,
                focused,
                skip_virtual,
                &input,
            );
            while let Some(ev) = gilrs.next_event() {
                process_gilrs_event(
                    gilrs,
                    ev,
                    &mut slots,
                    &mut dirty,
                    focused,
                    skip_virtual,
                    &input,
                );
            }
        }

        // Observe viewer window focus transitions.
        if focus.has_changed().unwrap_or(false) {
            let now_focused = *focus.borrow_and_update();
            if focused && !now_focused {
                // Window lost focus: ReleaseAll zeroes the host's virtual pads,
                // and we silence any active rumble immediately.
                for slot in slots.iter_mut().flatten() {
                    stop_rumble(slot);
                    slot.last_sent = GamepadState::default();
                }
            } else if !focused && now_focused {
                // Window regained focus: resync any currently held inputs.
                for (i, slot) in slots.iter_mut().enumerate() {
                    if let Some(slot) = slot {
                        let state = extract_state(gilrs.gamepad(slot.gid));
                        if state != slot.last_sent {
                            let _ = input.send(Input::GamepadState { id: i as u8, state });
                            slot.last_sent = state;
                        }
                    }
                }
            }
            focused = now_focused;
        }

        // Emit coalesced state snapshots for every slot touched in this burst.
        if focused {
            for (i, is_dirty) in dirty.iter().enumerate() {
                if *is_dirty && let Some(slot) = &mut slots[i] {
                    let state = extract_state(gilrs.gamepad(slot.gid));
                    if state != slot.last_sent {
                        let _ = input.send(Input::GamepadState { id: i as u8, state });
                        slot.last_sent = state;
                    }
                }
            }
        }

        // Drain pending rumble updates, keeping the newest per slot.
        let mut latest_rumble: [Option<(u8, u8)>; MAX_CONTROLLERS] = [None; MAX_CONTROLLERS];
        while let Ok(msg) = rumble.try_recv() {
            let idx = usize::from(msg.id);
            if idx < MAX_CONTROLLERS {
                latest_rumble[idx] = Some((msg.large_motor, msg.small_motor));
            }
        }
        if focused {
            for (i, pending) in latest_rumble.into_iter().enumerate() {
                if let (Some((large, small)), Some(slot)) = (pending, &mut slots[i]) {
                    apply_rumble(gilrs, slot, large, small);
                }
            }
        }
    }

    // Silence any active rumble before exiting.
    for slot in slots.iter_mut().flatten() {
        stop_rumble(slot);
    }
}

#[cfg(not(target_os = "macos"))]
fn process_gilrs_event(
    gilrs: &mut Gilrs,
    ev: gilrs::Event,
    slots: &mut [Option<ClientSlot>; MAX_CONTROLLERS],
    dirty: &mut [bool; MAX_CONTROLLERS],
    focused: bool,
    skip_virtual: bool,
    input: &mpsc::UnboundedSender<Input>,
) {
    let Some(ev) = Some(ev).filter_ev(&axis_dpad_to_button, gilrs) else {
        return;
    };
    if ev.is_dropped() {
        return;
    }
    gilrs.update(&ev);

    match ev.event {
        EventType::Connected => {
            let gp = gilrs.gamepad(ev.id);
            if skip_virtual && is_virtual_gamepad(gp) {
                log::debug!(
                    "skipping virtual controller {} ({})",
                    gp.name(),
                    gp.os_name()
                );
                return;
            }
            let name = gp.name().to_owned();
            connect_slot(slots, gilrs, ev.id, &name, focused, input);
        }
        EventType::Disconnected => {
            if let Some(idx) = find_slot(slots, ev.id) {
                if let Some(slot) = slots[idx].as_mut() {
                    stop_rumble(slot);
                }
                slots[idx] = None;
                dirty[idx] = false;
                log::info!("controller disconnected (slot {})", idx + 1);
                let _ = input.send(Input::GamepadDisconnect { id: idx as u8 });
            }
        }
        EventType::ButtonPressed(..)
        | EventType::ButtonReleased(..)
        | EventType::ButtonChanged(..)
        | EventType::AxisChanged(..) => {
            if let Some(idx) = find_slot(slots, ev.id) {
                dirty[idx] = true;
            }
        }
        _ => {}
    }
}

#[cfg(not(target_os = "macos"))]
fn connect_slot(
    slots: &mut [Option<ClientSlot>; MAX_CONTROLLERS],
    gilrs: &Gilrs,
    gid: GamepadId,
    name: &str,
    focused: bool,
    input: &mpsc::UnboundedSender<Input>,
) {
    if find_slot(slots, gid).is_some() {
        return;
    }
    let Some(idx) = slots.iter().position(Option::is_none) else {
        log::warn!("ignoring controller {name:?}: all {MAX_CONTROLLERS} slots are in use");
        return;
    };
    let id = idx as u8;
    log::info!("controller connected: {name} (slot {})", idx + 1);
    let _ = input.send(Input::GamepadConnect { id });
    let mut last_sent = GamepadState::default();
    if focused {
        let state = extract_state(gilrs.gamepad(gid));
        if state != last_sent {
            let _ = input.send(Input::GamepadState { id, state });
            last_sent = state;
        }
    }
    slots[idx] = Some(ClientSlot {
        gid,
        last_sent,
        rumble: None,
    });
}

#[cfg(not(target_os = "macos"))]
fn find_slot(slots: &[Option<ClientSlot>; MAX_CONTROLLERS], gid: GamepadId) -> Option<usize> {
    slots
        .iter()
        .position(|s| s.as_ref().is_some_and(|slot| slot.gid == gid))
}

#[cfg(not(target_os = "macos"))]
fn is_virtual_gamepad(gp: Gamepad<'_>) -> bool {
    is_virtual_gamepad_name(gp.os_name()) || is_virtual_gamepad_name(gp.name())
}

pub(crate) fn is_virtual_gamepad_name(name: &str) -> bool {
    name.starts_with(VIRTUAL_NAME_PREFIX)
}

#[cfg(not(target_os = "macos"))]
fn apply_rumble(gilrs: &mut Gilrs, slot: &mut ClientSlot, large_motor: u8, small_motor: u8) {
    if let Some(active) = &slot.rumble
        && active.large_motor == large_motor
        && active.small_motor == small_motor
    {
        return;
    }
    stop_rumble(slot);
    if large_motor == 0 && small_motor == 0 {
        return;
    }
    if !gilrs.gamepad(slot.gid).is_ff_supported() {
        return;
    }
    let scheduling = Replay {
        after: Ticks::from_ms(0),
        play_for: Ticks::from_ms(5_000),
        with_delay: Ticks::from_ms(0),
    };
    let mut builder = EffectBuilder::new();
    if large_motor > 0 {
        builder.add_effect(BaseEffect {
            kind: BaseEffectType::Strong {
                magnitude: u16::from(large_motor) * 257,
            },
            scheduling,
            envelope: Envelope::default(),
        });
    }
    if small_motor > 0 {
        builder.add_effect(BaseEffect {
            kind: BaseEffectType::Weak {
                magnitude: u16::from(small_motor) * 257,
            },
            scheduling,
            envelope: Envelope::default(),
        });
    }
    match builder
        .repeat(Repeat::Infinitely)
        .gamepads(&[slot.gid])
        .finish(gilrs)
    {
        Ok(effect) => {
            if let Err(e) = effect.play() {
                log::debug!("could not start controller rumble: {e}");
            } else {
                slot.rumble = Some(ActiveRumble {
                    large_motor,
                    small_motor,
                    effect,
                });
            }
        }
        Err(e) => log::debug!("could not create controller rumble effect: {e}"),
    }
}

#[cfg(not(target_os = "macos"))]
fn stop_rumble(slot: &mut ClientSlot) {
    if let Some(active) = slot.rumble.take() {
        let _ = active.effect.stop();
    }
}

#[cfg(not(target_os = "macos"))]
fn extract_state(gp: Gamepad<'_>) -> GamepadState {
    let mut buttons: u16 = 0;
    let map = [
        (Button::South, btn::SOUTH),
        (Button::East, btn::EAST),
        (Button::West, btn::WEST),
        (Button::North, btn::NORTH),
        (Button::LeftTrigger, btn::LEFT_SHOULDER),
        (Button::RightTrigger, btn::RIGHT_SHOULDER),
        (Button::Select, btn::BACK),
        (Button::Start, btn::START),
        (Button::Mode, btn::GUIDE),
        (Button::LeftThumb, btn::LEFT_THUMB),
        (Button::RightThumb, btn::RIGHT_THUMB),
        (Button::DPadUp, btn::DPAD_UP),
        (Button::DPadDown, btn::DPAD_DOWN),
        (Button::DPadLeft, btn::DPAD_LEFT),
        (Button::DPadRight, btn::DPAD_RIGHT),
    ];
    for (gbtn, bit) in map {
        if gp.is_pressed(gbtn) {
            buttons |= bit;
        }
    }
    // Fallback for controllers whose hat axes haven't been converted to D-pad buttons.
    let dpad_x = gp.value(Axis::DPadX);
    if dpad_x < -0.5 {
        buttons |= btn::DPAD_LEFT;
    } else if dpad_x > 0.5 {
        buttons |= btn::DPAD_RIGHT;
    }
    let dpad_y = gp.value(Axis::DPadY);
    if dpad_y > 0.5 {
        buttons |= btn::DPAD_UP;
    } else if dpad_y < -0.5 {
        buttons |= btn::DPAD_DOWN;
    }

    let trigger_value = |button: Button, fallback_axis: Axis| -> u8 {
        if let Some(data) = gp.button_data(button) {
            let v = data.value();
            if v > 0.0 {
                float_to_trigger(v)
            } else if data.is_pressed() {
                255
            } else {
                0
            }
        } else if let Some(axis) = gp.axis_data(fallback_axis) {
            float_to_trigger((axis.value() + 1.0) * 0.5)
        } else {
            0
        }
    };

    GamepadState {
        buttons,
        left_trigger: trigger_value(Button::LeftTrigger2, Axis::LeftZ),
        right_trigger: trigger_value(Button::RightTrigger2, Axis::RightZ),
        left_x: float_to_axis(gp.value(Axis::LeftStickX)),
        left_y: float_to_axis(gp.value(Axis::LeftStickY)),
        right_x: float_to_axis(gp.value(Axis::RightStickX)),
        right_y: float_to_axis(gp.value(Axis::RightStickY)),
    }
}

pub(crate) fn float_to_axis(v: f32) -> i16 {
    let clamped = v.clamp(-1.0, 1.0);
    // `gilrs` shifts odd-span axes like `-32768..=32767` by +1/32768 so raw 0
    // arrives as ±1/32768. Snap within 1.5 LSB of center back to exact 0.
    if clamped.abs() <= 1.5 / 32768.0 {
        return 0;
    }
    if clamped >= 0.0 {
        (clamped * 32767.0).round() as i16
    } else {
        (clamped * 32768.0).round() as i16
    }
}

pub(crate) fn float_to_trigger(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_controller_names_are_skipped_for_loopback_safety() {
        assert!(is_virtual_gamepad_name(
            "Computer Link Virtual Controller 1"
        ));
        assert!(is_virtual_gamepad_name(VIRTUAL_NAME_PREFIX));
        assert!(!is_virtual_gamepad_name("Xbox 360 Controller"));
        assert!(!is_virtual_gamepad_name("DualSense Wireless Controller"));
    }

    #[test]
    fn axis_and_trigger_scaling_cover_full_range() {
        assert_eq!(float_to_axis(0.0), 0);
        assert_eq!(float_to_axis(1.0), 32767);
        assert_eq!(float_to_axis(-1.0), -32768);
        assert_eq!(float_to_axis(1.5), 32767);
        assert_eq!(float_to_axis(-1.5), -32768);
        assert_eq!(float_to_axis(0.5), 16384);
        assert_eq!(float_to_axis(-0.5), -16384);

        assert_eq!(float_to_trigger(0.0), 0);
        assert_eq!(float_to_trigger(1.0), 255);
        assert_eq!(float_to_trigger(-0.2), 0);
        assert_eq!(float_to_trigger(1.5), 255);
        assert_eq!(float_to_trigger(0.5), 128);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_uinput_roundtrip_through_gilrs() {
        if !host_features().supported {
            // Skip cleanly in environments without /dev/uinput access (e.g. containers).
            return;
        }
        let (rumble_tx, mut rumble_rx) = mpsc::unbounded_channel();
        let mut host = HostGamepads::new(rumble_tx);
        host.connect(0);

        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        let (_focus_tx, focus_rx) = watch::channel(true);
        let (r_tx, r_rx) = mpsc::unbounded_channel();
        let reader = match ClientReader::start_with_options(input_tx, focus_rx, r_rx, false) {
            Ok(r) => r,
            Err(_) => return,
        };

        // Wait for udev / gilrs to see the newly created uinput device.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut slot_id = None;
        while std::time::Instant::now() < deadline {
            match input_rx.try_recv() {
                Ok(Input::GamepadConnect { id }) => {
                    slot_id = Some(id);
                    break;
                }
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        let Some(id) = slot_id else {
            // Environments where udev does not emit rules for uinput devices
            // (e.g. CI without udevd) may not expose the device to gilrs.
            drop(reader);
            drop(host);
            return;
        };

        let expected = GamepadState {
            buttons: btn::SOUTH
                | btn::EAST
                | btn::WEST
                | btn::NORTH
                | btn::LEFT_SHOULDER
                | btn::RIGHT_SHOULDER
                | btn::START
                | btn::BACK
                | btn::LEFT_THUMB
                | btn::RIGHT_THUMB
                | btn::DPAD_UP
                | btn::DPAD_RIGHT,
            left_trigger: 200,
            right_trigger: 255,
            left_x: -32768,
            left_y: 32767,
            right_x: 16384,
            right_y: -16384,
        };
        host.update(0, expected);

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut last = GamepadState::default();
        while std::time::Instant::now() < deadline {
            match input_rx.try_recv() {
                Ok(Input::GamepadState { id: got_id, state }) if got_id == id => {
                    last = state;
                    if last == expected {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert_eq!(last.buttons, expected.buttons, "button mapping mismatch");
        assert!(
            (i32::from(last.left_trigger) - i32::from(expected.left_trigger)).abs() <= 2,
            "left_trigger mismatch: got {} expected {}",
            last.left_trigger,
            expected.left_trigger
        );
        assert_eq!(last.right_trigger, expected.right_trigger);
        assert!(
            (i32::from(last.left_x) - i32::from(expected.left_x)).abs() <= 4,
            "left_x mismatch: got {} expected {}",
            last.left_x,
            expected.left_x
        );
        assert!(
            (i32::from(last.left_y) - i32::from(expected.left_y)).abs() <= 4,
            "left_y mismatch: got {} expected {}",
            last.left_y,
            expected.left_y
        );
        assert!(
            (i32::from(last.right_x) - i32::from(expected.right_x)).abs() <= 4,
            "right_x mismatch: got {} expected {}",
            last.right_x,
            expected.right_x
        );
        assert!(
            (i32::from(last.right_y) - i32::from(expected.right_y)).abs() <= 4,
            "right_y mismatch: got {} expected {}",
            last.right_y,
            expected.right_y
        );

        // release_all zeroes the virtual controller without disconnecting it.
        host.release_all();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            match input_rx.try_recv() {
                Ok(Input::GamepadState { id: got_id, state }) if got_id == id => {
                    last = state;
                    if last == GamepadState::default() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert_eq!(last, GamepadState::default());

        // Rumble roundtrip: ClientReader plays FF on the uinput device and
        // HostGamepads receives the kernel FF_RUMBLE playback + stop events.
        let _ = r_tx.send(GamepadRumble {
            id,
            large_motor: 200,
            small_motor: 100,
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut saw_on = None;
        while std::time::Instant::now() < deadline {
            if let Ok(msg) = rumble_rx.try_recv()
                && msg.id == 0
                && msg.large_motor > 0
            {
                saw_on = Some(msg);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let on = saw_on.expect("uinput host did not receive rumble start");
        assert!((i32::from(on.large_motor) - 200).abs() <= 2, "{on:?}");
        assert!((i32::from(on.small_motor) - 100).abs() <= 2, "{on:?}");

        let _ = r_tx.send(GamepadRumble {
            id,
            large_motor: 0,
            small_motor: 0,
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut saw_off = false;
        while std::time::Instant::now() < deadline {
            if let Ok(msg) = rumble_rx.try_recv()
                && msg.id == 0
                && msg.large_motor == 0
                && msg.small_motor == 0
            {
                saw_off = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_off, "uinput host did not receive rumble stop");

        drop(reader);
        drop(host);
    }
}
