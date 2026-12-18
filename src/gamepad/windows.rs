//! Windows controllers share the microphone USB/IP client. Keep the legacy
//! ViGEmBus backend available for hosts where it is already installed.
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
#[cfg(feature = "legacy-vigem")]
mod vigem;

use tokio::sync::mpsc;

use super::MAX_CONTROLLERS;
use crate::proto::{GamepadFeatures, GamepadRumble, GamepadState};

fn usb_client() -> Option<PathBuf> {
    #[cfg(feature = "legacy-vigem")]
    if std::env::var("COMPUTER_LINK_GAMEPAD").as_deref() == Ok("vigem") {
        return None;
    }
    crate::usbip::client()
}

struct UsbPad {
    state: Arc<Mutex<GamepadState>>,
    // Dropping the slot wakes the runtime and detaches this port only.
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl UsbPad {
    fn start(
        exe: PathBuf,
        id: u8,
        rumble: mpsc::UnboundedSender<GamepadRumble>,
    ) -> std::io::Result<Self> {
        let state = Arc::new(Mutex::new(GamepadState::default()));
        let pad = super::usb::Pad {
            id,
            state: state.clone(),
            rumble,
        };
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        std::thread::Builder::new()
            .name(format!("usb-pad-{id}"))
            .spawn(move || {
                if let Err(e) = runtime
                    .block_on(async { crate::usbip::attach(exe, pad).await?.run(stopped).await })
                {
                    log::warn!("USB controller {} disconnected: {e:#}", id + 1);
                }
            })?;
        Ok(Self { state, _stop: stop })
    }
}

pub fn host_features() -> GamepadFeatures {
    let supported = usb_client().is_some();
    #[cfg(feature = "legacy-vigem")]
    let supported = supported || vigem::host_features().supported;
    GamepadFeatures {
        supported,
        rumble: supported,
    }
}

pub struct HostGamepads {
    slots: [Option<UsbPad>; MAX_CONTROLLERS],
    exe: Option<PathBuf>,
    rumble: mpsc::UnboundedSender<GamepadRumble>,
    #[cfg(feature = "legacy-vigem")]
    fallback: Option<vigem::HostGamepads>,
}

impl HostGamepads {
    pub fn new(rumble: mpsc::UnboundedSender<GamepadRumble>) -> Self {
        let exe = usb_client();
        Self {
            #[cfg(feature = "legacy-vigem")]
            fallback: exe
                .is_none()
                .then(|| vigem::HostGamepads::new(rumble.clone())),
            slots: std::array::from_fn(|_| None),
            exe,
            rumble,
        }
    }
    pub fn connect(&mut self, id: u8) {
        #[cfg(feature = "legacy-vigem")]
        if let Some(legacy) = &mut self.fallback {
            return legacy.connect(id);
        }
        let Some(slot) = self.slots.get_mut(usize::from(id)) else {
            return;
        };
        if slot.is_none()
            && let Some(exe) = &self.exe
        {
            match UsbPad::start(exe.clone(), id, self.rumble.clone()) {
                Ok(pad) => *slot = Some(pad),
                Err(e) => log::warn!("could not start controller: {e}"),
            }
        }
    }
    pub fn disconnect(&mut self, id: u8) {
        #[cfg(feature = "legacy-vigem")]
        if let Some(legacy) = &mut self.fallback {
            return legacy.disconnect(id);
        }
        if let Some(slot) = self.slots.get_mut(usize::from(id)) {
            *slot = None;
        }
    }
    pub fn update(&mut self, id: u8, state: GamepadState) {
        #[cfg(feature = "legacy-vigem")]
        if let Some(legacy) = &mut self.fallback {
            return legacy.update(id, state);
        }
        self.connect(id);
        if let Some(Some(pad)) = self.slots.get(usize::from(id)) {
            *pad.state.lock().unwrap() = state;
        }
    }
    pub fn release_all(&mut self) {
        #[cfg(feature = "legacy-vigem")]
        if let Some(legacy) = &mut self.fallback {
            return legacy.release_all();
        }
        for pad in self.slots.iter().flatten() {
            *pad.state.lock().unwrap() = GamepadState::default();
        }
    }
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires the signed USB/IP client and an available XInput slot"]
async fn usb_controller_reaches_xinput_and_receives_rumble() -> anyhow::Result<()> {
    use tokio::time::{Duration, sleep, timeout};
    use windows_sys::Win32::UI::Input::XboxController::{
        XINPUT_STATE, XINPUT_VIBRATION, XInputGetState, XInputSetState,
    };
    let exe = usb_client().expect("install usbip-win2");
    let (rumble, mut rx) = mpsc::unbounded_channel();
    let state = GamepadState {
        left_x: 12345,
        right_y: -23789,
        ..Default::default()
    };
    let pad = super::usb::Pad {
        id: 0,
        state: Arc::new(Mutex::new(state)),
        rumble,
    };
    let session = crate::usbip::attach(exe, pad).await?;
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(session.run(stopped));
    let probe = async {
        let slot = loop {
            if let Some(slot) = (0..4).find(|&i| {
                let mut input = XINPUT_STATE::default();
                // Only send rumble to the virtual controller with our test axes.
                unsafe {
                    XInputGetState(i, &mut input) == 0
                        && input.Gamepad.sThumbLX == state.left_x
                        && input.Gamepad.sThumbRY == state.right_y
                }
            }) {
                break slot;
            }
            sleep(Duration::from_millis(100)).await;
        };
        let motors = XINPUT_VIBRATION {
            wLeftMotorSpeed: 65535,
            wRightMotorSpeed: 32768,
        };
        anyhow::ensure!(
            unsafe { XInputSetState(slot, &motors) } == 0,
            "XInput rumble failed"
        );
        while let Some(r) = rx.recv().await {
            if r.large_motor > 0 && r.small_motor > 0 {
                return Ok(());
            }
        }
        anyhow::bail!("controller disconnected")
    };
    let result = timeout(Duration::from_secs(30), probe).await;
    let _ = stop.send(());
    task.await??;
    result?
}
