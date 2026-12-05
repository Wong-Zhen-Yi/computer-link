//! macOS host controller support.
//!
//! Viewing from macOS reads local game controllers natively via `gilrs` (IOKit).
//! Hosting virtual controllers on macOS requires Apple's restricted
//! `com.apple.developer.hid.virtual.device` entitlement, which cannot be used by
//! self-built binaries, so macOS hosts advertise `GamepadFeatures::default()`.

use tokio::sync::mpsc;

use crate::proto::{GamepadFeatures, GamepadRumble, GamepadState};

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
