//! Windows virtual Xbox 360 game controllers via the ViGEmBus driver
//! (`vigem-rust`), including rumble notification forwarding back to the viewer.

use std::thread::JoinHandle;

use tokio::sync::mpsc;
use vigem_rust::{Client, Ready, TargetHandle, X360Button, X360Report, Xbox360};

use super::MAX_CONTROLLERS;
use crate::proto::{GamepadFeatures, GamepadRumble, GamepadState};

pub fn host_features() -> GamepadFeatures {
    let supported = Client::connect().is_ok();
    GamepadFeatures {
        supported,
        rumble: supported,
    }
}

struct VigemPad {
    handle: TargetHandle<Xbox360, Ready>,
    state: GamepadState,
    _notify_thread: Option<JoinHandle<()>>,
}

pub struct HostGamepads {
    // Drop virtual pads before dropping the bus client.
    slots: [Option<VigemPad>; MAX_CONTROLLERS],
    client: Option<Client>,
    rumble: mpsc::UnboundedSender<GamepadRumble>,
}

impl HostGamepads {
    pub fn new(rumble: mpsc::UnboundedSender<GamepadRumble>) -> Self {
        Self {
            client: None,
            slots: std::array::from_fn(|_| None),
            rumble,
        }
    }

    fn ensure_client(&mut self) -> Option<&Client> {
        if self.client.is_none() {
            match Client::connect() {
                Ok(client) => self.client = Some(client),
                Err(e) => {
                    log::warn!("could not connect to ViGEmBus driver: {e}");
                    return None;
                }
            }
        }
        self.client.as_ref()
    }

    pub fn connect(&mut self, id: u8) {
        let idx = usize::from(id);
        if idx >= MAX_CONTROLLERS || self.slots[idx].is_some() {
            return;
        }
        let Some(client) = self.ensure_client() else {
            return;
        };
        let handle = match client
            .new_x360_target()
            .plug()
            .and_then(|pending| pending.wait_for_ready())
        {
            Ok(handle) => handle,
            Err(e) => {
                log::warn!("could not plug virtual controller {}: {e}", idx + 1);
                return;
            }
        };
        let notify_thread = match handle.register_notification() {
            Ok(rx) => {
                let rumble_tx = self.rumble.clone();
                std::thread::Builder::new()
                    .name(format!("vigem-ff-{}", idx + 1))
                    .spawn(move || {
                        let mut last = (0u8, 0u8);
                        while let Ok(note) = rx.recv() {
                            let motors = (note.large_motor, note.small_motor);
                            if motors != last {
                                last = motors;
                                if rumble_tx
                                    .send(GamepadRumble {
                                        id,
                                        large_motor: note.large_motor,
                                        small_motor: note.small_motor,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    })
                    .ok()
            }
            Err(e) => {
                log::debug!(
                    "could not register rumble notifications for controller {}: {e}",
                    idx + 1
                );
                None
            }
        };
        log::info!("virtual controller {} connected", idx + 1);
        self.slots[idx] = Some(VigemPad {
            handle,
            state: GamepadState::default(),
            _notify_thread: notify_thread,
        });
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
        if let Some(pad) = &mut self.slots[idx] {
            if pad.state == state {
                return;
            }
            let report = to_x360_report(state);
            if let Err(e) = pad.handle.update(&report) {
                log::debug!("virtual controller {} update failed: {e}", idx + 1);
            } else {
                pad.state = state;
            }
        }
    }

    pub fn release_all(&mut self) {
        let neutral = GamepadState::default();
        let report = X360Report::default();
        for pad in self.slots.iter_mut().flatten() {
            if pad.state != neutral {
                let _ = pad.handle.update(&report);
                pad.state = neutral;
            }
        }
    }
}

fn to_x360_report(state: GamepadState) -> X360Report {
    X360Report {
        buttons: X360Button::from_bits_truncate(state.buttons),
        left_trigger: state.left_trigger,
        right_trigger: state.right_trigger,
        thumb_lx: state.left_x,
        thumb_ly: state.left_y,
        thumb_rx: state.right_x,
        thumb_ry: state.right_y,
    }
}
