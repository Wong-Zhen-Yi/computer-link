//! macOS game controller support.
//!
//! Viewing from macOS reads physical game controllers via Apple's
//! `GameController.framework` (`GCController` / `GCExtendedGamepad`) and plays
//! host rumble feedback through `CoreHaptics` (`GCDeviceHaptics`). Using
//! `GameController.framework` rather than raw IOHIDManager ensures controllers
//! managed by macOS's `AppleGameControllerPersonality` driver (such as Nintendo
//! Switch Pro Controller and Joy-Cons, which macOS switches into full report
//! `0x30` mode) work alongside Xbox, PlayStation, and MFi controllers, with
//! native dual-motor haptics.
//!
//! Hosting virtual controllers on macOS requires Apple's restricted
//! `com.apple.developer.hid.virtual.device` entitlement, which cannot be used by
//! self-built binaries, so macOS hosts advertise `GamepadFeatures::default()`.

use std::collections::HashSet;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Result, anyhow};
use objc2::rc::{Allocated, Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{msg_send, sel};
use objc2_foundation::{NSArray, NSError, NSString};
use tokio::sync::{mpsc, watch};

use super::{MAX_CONTROLLERS, float_to_axis, float_to_trigger, is_virtual_gamepad_name};
use crate::proto::{GamepadFeatures, GamepadRumble, GamepadState, Input, gamepad_buttons as btn};

#[link(name = "GameController", kind = "framework")]
unsafe extern "C" {
    static GCHapticsLocalityLeftHandle: &'static NSString;
    static GCHapticsLocalityRightHandle: &'static NSString;
    static GCHapticsLocalityDefault: &'static NSString;
    static GCHapticDurationInfinite: f32;
}

#[link(name = "CoreHaptics", kind = "framework")]
unsafe extern "C" {
    static CHHapticEventTypeHapticContinuous: &'static NSString;
    static CHHapticEventParameterIDHapticIntensity: &'static NSString;
    static CHHapticEventParameterIDHapticSharpness: &'static NSString;
}

pub fn host_features() -> GamepadFeatures {
    GamepadFeatures::default()
}

pub struct HostGamepads;

impl HostGamepads {
    pub fn new(_rumble: mpsc::UnboundedSender<GamepadRumble>) -> Self {
        Self
    }

    pub fn connect(&mut self, _id: u8) {}

    pub fn disconnect(&mut self, _id: u8) {}

    pub fn update(&mut self, _id: u8, _state: GamepadState) {}

    pub fn release_all(&mut self) {}
}

/// Polls physical game controllers on macOS via `GCController` and forwards
/// state changes as `Input` messages while playing `GamepadRumble` via
/// `CoreHaptics`.
pub struct ClientReader {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ClientReader {
    pub fn start(
        input: mpsc::UnboundedSender<Input>,
        focus: watch::Receiver<bool>,
        rumble: mpsc::UnboundedReceiver<GamepadRumble>,
        skip_virtual: bool,
    ) -> Result<Self> {
        let gc_class =
            AnyClass::get(c"GCController").ok_or_else(|| anyhow!("GameController unavailable"))?;

        // Enable background controller events so unbundled CLI viewer processes
        // receive controller state reliably; actual forwarding is still gated on
        // the viewer window's focus watch.
        autoreleasepool(|_| unsafe {
            let responds: bool = msg_send![
                gc_class,
                respondsToSelector: sel!(setShouldMonitorBackgroundEvents:)
            ];
            if responds {
                let _: () = msg_send![gc_class, setShouldMonitorBackgroundEvents: true];
            }
            // Touch `[GCController controllers]` on the caller (main) thread to
            // kick off `gamecontrollerd` XPC discovery immediately.
            let _: Option<Retained<NSArray<AnyObject>>> = msg_send![gc_class, controllers];
        });

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("gamepad-client".into())
            .spawn(move || {
                run_client_loop(gc_class, input, focus, rumble, &stop_flag, skip_virtual);
            })?;

        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for ClientReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct ClientSlot {
    controller: Retained<AnyObject>,
    ptr: usize,
    last_sent: GamepadState,
    rumble: HapticRig,
}

#[derive(Default)]
struct HapticRig {
    initialized: bool,
    dual: bool,
    left: Option<MotorChannel>,
    right: Option<MotorChannel>,
    last: (u8, u8),
}

struct MotorChannel {
    engine: Retained<AnyObject>,
    started: bool,
    player: Option<Retained<AnyObject>>,
}

impl MotorChannel {
    fn new(engine: Retained<AnyObject>) -> Self {
        Self {
            engine,
            started: false,
            player: None,
        }
    }

    fn stop_player(&mut self) {
        if let Some(player) = self.player.take() {
            let mut err: *mut NSError = null_mut();
            // SAFETY: `player` implements `CHHapticPatternPlayer`.
            let _: bool = unsafe { msg_send![&*player, stopAtTime: 0.0f64, error: &mut err] };
        }
    }

    fn shutdown(&mut self) {
        self.stop_player();
        if self.started {
            let nil_block: *const c_void = std::ptr::null();
            // SAFETY: `engine` is a `CHHapticEngine`; passing a null completion handler is allowed.
            let _: () = unsafe { msg_send![&*self.engine, stopWithCompletionHandler: nil_block] };
            self.started = false;
        }
    }

    fn set_level(&mut self, intensity: f32, sharpness: f32) {
        self.stop_player();
        if intensity <= 0.0 {
            return;
        }
        if !self.started && !self.start_engine() {
            return;
        }
        if !self.play_continuous(intensity, sharpness) {
            // Engine may have been reset or stopped while idle; restart once.
            self.started = false;
            if self.start_engine() {
                let _ = self.play_continuous(intensity, sharpness);
            }
        }
    }

    fn start_engine(&mut self) -> bool {
        let mut err: *mut NSError = null_mut();
        // SAFETY: `engine` is a valid `CHHapticEngine`.
        let ok: bool = unsafe { msg_send![&*self.engine, startAndReturnError: &mut err] };
        if ok {
            self.started = true;
        } else {
            log::debug!("could not start controller haptic engine");
        }
        ok
    }

    fn play_continuous(&mut self, intensity: f32, sharpness: f32) -> bool {
        let Some(param_cls) = AnyClass::get(c"CHHapticEventParameter") else {
            return false;
        };
        let Some(event_cls) = AnyClass::get(c"CHHapticEvent") else {
            return false;
        };
        let Some(pattern_cls) = AnyClass::get(c"CHHapticPattern") else {
            return false;
        };

        // SAFETY: standard CoreHaptics Foundation/Objective-C object construction inside an autoreleasepool.
        unsafe {
            let intensity_id = CHHapticEventParameterIDHapticIntensity;
            let sharpness_id = CHHapticEventParameterIDHapticSharpness;
            let continuous_ty = CHHapticEventTypeHapticContinuous;
            let duration = f64::from(GCHapticDurationInfinite);

            let p1_alloc: Allocated<AnyObject> = msg_send![param_cls, alloc];
            let Some(p1): Option<Retained<AnyObject>> = msg_send![
                p1_alloc,
                initWithParameterID: intensity_id,
                value: intensity.clamp(0.0, 1.0)
            ] else {
                return false;
            };
            let p2_alloc: Allocated<AnyObject> = msg_send![param_cls, alloc];
            let Some(p2): Option<Retained<AnyObject>> = msg_send![
                p2_alloc,
                initWithParameterID: sharpness_id,
                value: sharpness.clamp(0.0, 1.0)
            ] else {
                return false;
            };
            let params = NSArray::from_slice(&[&*p1, &*p2]);

            let ev_alloc: Allocated<AnyObject> = msg_send![event_cls, alloc];
            let Some(ev): Option<Retained<AnyObject>> = msg_send![
                ev_alloc,
                initWithEventType: continuous_ty,
                parameters: &*params,
                relativeTime: 0.0f64,
                duration: duration
            ] else {
                return false;
            };
            let events = NSArray::from_slice(&[&*ev]);
            let empty_params: Retained<NSArray<AnyObject>> = NSArray::new();

            let mut err: *mut NSError = null_mut();
            let pat_alloc: Allocated<AnyObject> = msg_send![pattern_cls, alloc];
            let Some(pattern): Option<Retained<AnyObject>> = msg_send![
                pat_alloc,
                initWithEvents: &*events,
                parameters: &*empty_params,
                error: &mut err
            ] else {
                return false;
            };

            let mut err: *mut NSError = null_mut();
            let Some(player): Option<Retained<AnyObject>> = msg_send![
                &*self.engine,
                createPlayerWithPattern: &*pattern,
                error: &mut err
            ] else {
                return false;
            };

            let mut err: *mut NSError = null_mut();
            let ok: bool = msg_send![&*player, startAtTime: 0.0f64, error: &mut err];
            if ok {
                self.player = Some(player);
            }
            ok
        }
    }
}

impl HapticRig {
    fn ensure_initialized(&mut self, controller: &AnyObject) {
        if self.initialized {
            return;
        }
        self.initialized = true;
        // SAFETY: `controller` is a valid `GCController`.
        unsafe {
            let Some(haptics): Option<Retained<AnyObject>> = msg_send![controller, haptics] else {
                return;
            };
            let Some(localities): Option<Retained<AnyObject>> =
                msg_send![&*haptics, supportedLocalities]
            else {
                return;
            };
            let has_left: bool =
                msg_send![&*localities, containsObject: GCHapticsLocalityLeftHandle];
            let has_right: bool =
                msg_send![&*localities, containsObject: GCHapticsLocalityRightHandle];
            if has_left && has_right {
                let left_eng: Option<Retained<AnyObject>> =
                    msg_send![&*haptics, createEngineWithLocality: GCHapticsLocalityLeftHandle];
                let right_eng: Option<Retained<AnyObject>> =
                    msg_send![&*haptics, createEngineWithLocality: GCHapticsLocalityRightHandle];
                if let (Some(l), Some(r)) = (left_eng, right_eng) {
                    self.dual = true;
                    self.left = Some(MotorChannel::new(l));
                    self.right = Some(MotorChannel::new(r));
                    return;
                }
            }
            if let Some(default_eng) =
                msg_send![&*haptics, createEngineWithLocality: GCHapticsLocalityDefault]
            {
                self.dual = false;
                self.left = Some(MotorChannel::new(default_eng));
            }
        }
    }

    fn apply(&mut self, controller: &AnyObject, large_motor: u8, small_motor: u8) {
        if self.last == (large_motor, small_motor) {
            return;
        }
        self.last = (large_motor, small_motor);
        if large_motor == 0 && small_motor == 0 {
            self.stop();
            return;
        }
        self.ensure_initialized(controller);
        if self.dual {
            if let Some(left) = &mut self.left {
                left.set_level(f32::from(large_motor) / 255.0, 0.0);
            }
            if let Some(right) = &mut self.right {
                right.set_level(f32::from(small_motor) / 255.0, 1.0);
            }
        } else if let Some(single) = &mut self.left {
            let (intensity, sharpness) = combined_rumble(large_motor, small_motor);
            single.set_level(intensity, sharpness);
        }
    }

    fn stop(&mut self) {
        self.last = (0, 0);
        if let Some(left) = &mut self.left {
            left.stop_player();
        }
        if let Some(right) = &mut self.right {
            right.stop_player();
        }
    }

    fn shutdown(&mut self) {
        self.last = (0, 0);
        if let Some(left) = &mut self.left {
            left.shutdown();
        }
        if let Some(right) = &mut self.right {
            right.shutdown();
        }
    }
}

fn combined_rumble(large_motor: u8, small_motor: u8) -> (f32, f32) {
    let strong = f32::from(large_motor) / 255.0;
    let weak = f32::from(small_motor) / 255.0;
    let intensity = strong.max(weak);
    let total = strong + weak;
    let sharpness = if total > 0.0 { weak / total } else { 0.0 };
    (intensity, sharpness)
}

fn run_client_loop(
    gc_class: &'static AnyClass,
    input: mpsc::UnboundedSender<Input>,
    mut focus: watch::Receiver<bool>,
    mut rumble: mpsc::UnboundedReceiver<GamepadRumble>,
    stop: &AtomicBool,
    skip_virtual: bool,
) {
    let mut slots: [Option<ClientSlot>; MAX_CONTROLLERS] = std::array::from_fn(|_| None);
    let mut warned_full: HashSet<usize> = HashSet::new();
    let mut live_ptrs: HashSet<usize> = HashSet::new();
    let mut focused = *focus.borrow_and_update();

    const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(4);
    const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(250);
    const UNFOCUSED_POLL_INTERVAL: Duration = Duration::from_millis(100);
    while !stop.load(Ordering::Acquire) {
        if input.is_closed() {
            break;
        }

        autoreleasepool(|_| {
            // Observe viewer window focus transitions before emitting states.
            if focus.has_changed().unwrap_or(false) {
                let now_focused = *focus.borrow_and_update();
                if focused && !now_focused {
                    for slot in slots.iter_mut().flatten() {
                        slot.rumble.stop();
                        slot.last_sent = GamepadState::default();
                    }
                } else if !focused && now_focused {
                    for (i, slot) in slots.iter_mut().enumerate() {
                        if let Some(slot) = slot
                            && let Some(state) = extract_state(&slot.controller)
                            && state != slot.last_sent
                        {
                            let _ = input.send(Input::GamepadState { id: i as u8, state });
                            slot.last_sent = state;
                        }
                    }
                }
                focused = now_focused;
            }

            let live = current_controllers(gc_class);
            live_ptrs.clear();
            live_ptrs.extend(live.iter().map(|c| Retained::as_ptr(c) as usize));
            warned_full.retain(|p| live_ptrs.contains(p));

            // Disconnect slots whose GCController is no longer attached.
            for (i, slot) in slots.iter_mut().enumerate() {
                if let Some(existing) = slot
                    && !live_ptrs.contains(&existing.ptr)
                {
                    existing.rumble.shutdown();
                    *slot = None;
                    log::info!("controller disconnected (slot {})", i + 1);
                    let _ = input.send(Input::GamepadDisconnect { id: i as u8 });
                }
            }

            // Connect newly discovered GCControllers with an extended gamepad profile.
            for ctrl in live {
                let ptr = Retained::as_ptr(&ctrl) as usize;
                if slots
                    .iter()
                    .any(|s| s.as_ref().is_some_and(|slot| slot.ptr == ptr))
                {
                    continue;
                }
                if !has_extended_gamepad(&ctrl) {
                    continue;
                }
                let name = controller_name(&ctrl);
                if skip_virtual && is_virtual_gamepad_name(&name) {
                    log::debug!("skipping virtual controller {name}");
                    continue;
                }
                let Some(idx) = slots.iter().position(Option::is_none) else {
                    if warned_full.insert(ptr) {
                        log::warn!(
                            "ignoring controller {name:?}: all {MAX_CONTROLLERS} slots are in use"
                        );
                    }
                    continue;
                };
                let id = idx as u8;
                log::info!("controller connected: {name} (slot {})", idx + 1);
                let _ = input.send(Input::GamepadConnect { id });
                let mut last_sent = GamepadState::default();
                if focused
                    && let Some(state) = extract_state(&ctrl)
                    && state != last_sent
                {
                    let _ = input.send(Input::GamepadState { id, state });
                    last_sent = state;
                }
                slots[idx] = Some(ClientSlot {
                    controller: ctrl,
                    ptr,
                    last_sent,
                    rumble: HapticRig::default(),
                });
            }

            // Emit state snapshots whenever any slot's state changed.
            if focused {
                for (i, slot) in slots.iter_mut().enumerate() {
                    if let Some(slot) = slot
                        && let Some(state) = extract_state(&slot.controller)
                        && state != slot.last_sent
                    {
                        let _ = input.send(Input::GamepadState { id: i as u8, state });
                        slot.last_sent = state;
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
                        slot.rumble.apply(&slot.controller, large, small);
                    }
                }
            }
        });

        let has_connected = slots.iter().any(Option::is_some);
        let interval = if !has_connected {
            IDLE_POLL_INTERVAL
        } else if !focused {
            UNFOCUSED_POLL_INTERVAL
        } else {
            ACTIVE_POLL_INTERVAL
        };
        std::thread::sleep(interval);
    }

    autoreleasepool(|_| {
        for slot in slots.iter_mut().flatten() {
            slot.rumble.shutdown();
        }
    });
}

fn current_controllers(gc_class: &'static AnyClass) -> Vec<Retained<AnyObject>> {
    // SAFETY: `[GCController controllers]` returns an `NSArray<GCController *>`.
    let array: Option<Retained<NSArray<AnyObject>>> = unsafe { msg_send![gc_class, controllers] };
    let Some(array) = array else {
        return Vec::new();
    };
    array.to_vec()
}

fn has_extended_gamepad(controller: &AnyObject) -> bool {
    // SAFETY: `extendedGamepad` is a readonly property on `GCController`.
    let gp: Option<Retained<AnyObject>> = unsafe { msg_send![controller, extendedGamepad] };
    gp.is_some()
}

fn controller_name(controller: &AnyObject) -> String {
    // SAFETY: `vendorName` and `productCategory` are readonly `NSString` properties on `GCController`.
    unsafe {
        let vendor: Option<Retained<NSString>> = msg_send![controller, vendorName];
        if let Some(name) = vendor {
            let s = name.to_string();
            if !s.is_empty() {
                return s;
            }
        }
        let category: Option<Retained<NSString>> = msg_send![controller, productCategory];
        if let Some(name) = category {
            let s = name.to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    "Game Controller".to_owned()
}

#[derive(Default)]
struct RawExtendedState {
    south: bool,
    east: bool,
    west: bool,
    north: bool,
    left_shoulder: bool,
    right_shoulder: bool,
    back: bool,
    start: bool,
    guide: bool,
    left_thumb: bool,
    right_thumb: bool,
    dpad_up: bool,
    dpad_down: bool,
    dpad_left: bool,
    dpad_right: bool,
    left_trigger: (f32, bool),
    right_trigger: (f32, bool),
    left_x: f32,
    left_y: f32,
    right_x: f32,
    right_y: f32,
}

fn to_gamepad_state(raw: RawExtendedState) -> GamepadState {
    let mut buttons: u16 = 0;
    let map = [
        (raw.south, btn::SOUTH),
        (raw.east, btn::EAST),
        (raw.west, btn::WEST),
        (raw.north, btn::NORTH),
        (raw.left_shoulder, btn::LEFT_SHOULDER),
        (raw.right_shoulder, btn::RIGHT_SHOULDER),
        (raw.back, btn::BACK),
        (raw.start, btn::START),
        (raw.guide, btn::GUIDE),
        (raw.left_thumb, btn::LEFT_THUMB),
        (raw.right_thumb, btn::RIGHT_THUMB),
        (raw.dpad_up, btn::DPAD_UP),
        (raw.dpad_down, btn::DPAD_DOWN),
        (raw.dpad_left, btn::DPAD_LEFT),
        (raw.dpad_right, btn::DPAD_RIGHT),
    ];
    for (pressed, bit) in map {
        if pressed {
            buttons |= bit;
        }
    }

    let trigger = |(val, pressed): (f32, bool)| -> u8 {
        if val > 0.0 {
            float_to_trigger(val)
        } else if pressed {
            255
        } else {
            0
        }
    };

    GamepadState {
        buttons,
        left_trigger: trigger(raw.left_trigger),
        right_trigger: trigger(raw.right_trigger),
        left_x: float_to_axis(raw.left_x),
        left_y: float_to_axis(raw.left_y),
        right_x: float_to_axis(raw.right_x),
        right_y: float_to_axis(raw.right_y),
    }
}

fn button_pressed(obj: &Option<Retained<AnyObject>>) -> bool {
    let Some(btn) = obj else {
        return false;
    };
    // SAFETY: `btn` is a `GCControllerButtonInput`.
    unsafe { msg_send![&**btn, isPressed] }
}

fn button_value_and_pressed(obj: &Option<Retained<AnyObject>>) -> (f32, bool) {
    let Some(btn) = obj else {
        return (0.0, false);
    };
    // SAFETY: `btn` is a `GCControllerButtonInput`.
    unsafe {
        let value: f32 = msg_send![&**btn, value];
        let pressed: bool = msg_send![&**btn, isPressed];
        (value, pressed)
    }
}

fn stick_axes(stick: &Option<Retained<AnyObject>>) -> (f32, f32) {
    let Some(stick) = stick else {
        return (0.0, 0.0);
    };
    // SAFETY: `stick` is a `GCControllerDirectionPad` with `xAxis`/`yAxis` `GCControllerAxisInput`s.
    unsafe {
        let x_axis: Option<Retained<AnyObject>> = msg_send![&**stick, xAxis];
        let y_axis: Option<Retained<AnyObject>> = msg_send![&**stick, yAxis];
        let x: f32 = x_axis
            .as_ref()
            .map(|a| msg_send![&**a, value])
            .unwrap_or(0.0);
        let y: f32 = y_axis
            .as_ref()
            .map(|a| msg_send![&**a, value])
            .unwrap_or(0.0);
        (x, y)
    }
}

fn extract_state(controller: &AnyObject) -> Option<GamepadState> {
    // SAFETY: All selectors below are standard `GCExtendedGamepad` / `GCControllerDirectionPad` properties.
    unsafe {
        let gp: Option<Retained<AnyObject>> = msg_send![controller, extendedGamepad];
        let gp = gp?;
        let dpad: Option<Retained<AnyObject>> = msg_send![&*gp, dpad];
        let (dpad_up, dpad_down, dpad_left, dpad_right) = if let Some(dpad) = &dpad {
            let up: Option<Retained<AnyObject>> = msg_send![&**dpad, up];
            let down: Option<Retained<AnyObject>> = msg_send![&**dpad, down];
            let left: Option<Retained<AnyObject>> = msg_send![&**dpad, left];
            let right: Option<Retained<AnyObject>> = msg_send![&**dpad, right];
            (
                button_pressed(&up),
                button_pressed(&down),
                button_pressed(&left),
                button_pressed(&right),
            )
        } else {
            (false, false, false, false)
        };

        let left_stick: Option<Retained<AnyObject>> = msg_send![&*gp, leftThumbstick];
        let right_stick: Option<Retained<AnyObject>> = msg_send![&*gp, rightThumbstick];
        let (left_x, left_y) = stick_axes(&left_stick);
        let (right_x, right_y) = stick_axes(&right_stick);

        let button_a: Option<Retained<AnyObject>> = msg_send![&*gp, buttonA];
        let button_b: Option<Retained<AnyObject>> = msg_send![&*gp, buttonB];
        let button_x: Option<Retained<AnyObject>> = msg_send![&*gp, buttonX];
        let button_y: Option<Retained<AnyObject>> = msg_send![&*gp, buttonY];
        let left_shoulder: Option<Retained<AnyObject>> = msg_send![&*gp, leftShoulder];
        let right_shoulder: Option<Retained<AnyObject>> = msg_send![&*gp, rightShoulder];
        let button_options: Option<Retained<AnyObject>> = msg_send![&*gp, buttonOptions];
        let button_menu: Option<Retained<AnyObject>> = msg_send![&*gp, buttonMenu];
        let button_home: Option<Retained<AnyObject>> = msg_send![&*gp, buttonHome];
        let left_thumb: Option<Retained<AnyObject>> = msg_send![&*gp, leftThumbstickButton];
        let right_thumb: Option<Retained<AnyObject>> = msg_send![&*gp, rightThumbstickButton];
        let left_trigger: Option<Retained<AnyObject>> = msg_send![&*gp, leftTrigger];
        let right_trigger: Option<Retained<AnyObject>> = msg_send![&*gp, rightTrigger];

        Some(to_gamepad_state(RawExtendedState {
            south: button_pressed(&button_a),
            east: button_pressed(&button_b),
            west: button_pressed(&button_x),
            north: button_pressed(&button_y),
            left_shoulder: button_pressed(&left_shoulder),
            right_shoulder: button_pressed(&right_shoulder),
            back: button_pressed(&button_options),
            start: button_pressed(&button_menu),
            guide: button_pressed(&button_home),
            left_thumb: button_pressed(&left_thumb),
            right_thumb: button_pressed(&right_thumb),
            dpad_up,
            dpad_down,
            dpad_left,
            dpad_right,
            left_trigger: button_value_and_pressed(&left_trigger),
            right_trigger: button_value_and_pressed(&right_trigger),
            left_x,
            left_y,
            right_x,
            right_y,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_gamepad_maps_buttons_triggers_and_axes() {
        let state = to_gamepad_state(RawExtendedState {
            south: true,
            north: true,
            left_shoulder: true,
            start: true,
            back: true,
            guide: true,
            left_thumb: true,
            dpad_up: true,
            dpad_right: true,
            left_trigger: (0.5, true),
            right_trigger: (0.0, true),
            left_x: -1.0,
            left_y: 1.0,
            right_x: 0.5,
            right_y: -0.5,
            ..Default::default()
        });
        assert_eq!(
            state.buttons,
            btn::SOUTH
                | btn::NORTH
                | btn::LEFT_SHOULDER
                | btn::START
                | btn::BACK
                | btn::GUIDE
                | btn::LEFT_THUMB
                | btn::DPAD_UP
                | btn::DPAD_RIGHT
        );
        assert_eq!(state.left_trigger, 128);
        assert_eq!(state.right_trigger, 255);
        assert_eq!(state.left_x, -32768);
        assert_eq!(state.left_y, 32767);
        assert_eq!(state.right_x, 16384);
        assert_eq!(state.right_y, -16384);
    }

    #[test]
    fn combined_rumble_blends_intensity_and_sharpness() {
        assert_eq!(combined_rumble(0, 0), (0.0, 0.0));
        assert_eq!(combined_rumble(255, 0), (1.0, 0.0));
        assert_eq!(combined_rumble(0, 255), (1.0, 1.0));
        let (intensity, sharpness) = combined_rumble(255, 255);
        assert!((intensity - 1.0).abs() < 1e-6);
        assert!((sharpness - 0.5).abs() < 1e-6);
    }

    #[test]
    fn macos_client_reader_starts_and_stops_cleanly() {
        let (input_tx, _input_rx) = mpsc::unbounded_channel();
        let (_focus_tx, focus_rx) = watch::channel(true);
        let (_rumble_tx, rumble_rx) = mpsc::unbounded_channel();
        let reader = ClientReader::start(input_tx, focus_rx, rumble_rx, true)
            .expect("GCController reader should start");
        std::thread::sleep(Duration::from_millis(20));
        drop(reader);
    }
}
