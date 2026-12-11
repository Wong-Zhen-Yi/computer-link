//! What a computer can do, so an agent can pick one by capability instead of
//! by name. The host measures [`HostCapabilities`] for its probe reply, and
//! [`json`] adds what the viewer knows about the device.

use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{Value, json};

use crate::client::Device;
use crate::proto::HostCapabilities;
use crate::{budget, hardware, media, transfer};

/// A probe isn't held up for longer than this. The first one on a host runs
/// `nvidia-smi`, and the answer is kept for the next.
const WAIT: Duration = Duration::from_millis(800);

/// What doesn't change while the host runs.
struct Fixed {
    gpus: Vec<String>,
    nvenc: bool,
}

/// This computer's capabilities, or `None` when they can't be had in time.
pub async fn here() -> Option<HostCapabilities> {
    let measured = tokio::task::spawn_blocking(measure);
    tokio::time::timeout(WAIT, measured).await.ok()?.ok()
}

fn measure() -> HostCapabilities {
    static FIXED: OnceLock<Fixed> = OnceLock::new();
    let fixed = FIXED.get_or_init(|| Fixed {
        gpus: hardware::gpu_names(),
        nvenc: gstreamer::init().is_ok()
            && media::encoder_candidates()
                .iter()
                .any(|encoder| encoder.starts_with("nv")),
    });
    let machine = budget::Machine::here();
    HostCapabilities {
        cores: machine.cores as u32,
        on_battery: machine.power == budget::Power::Battery,
        gpus: fixed.gpus.clone(),
        nvenc: fixed.nvenc,
        free_disk: transfer::home()
            .ok()
            .and_then(|home| transfer::available_space(&home)),
    }
}

/// A device's capabilities as agents see them. `null` means unknown: the
/// device is offline, isn't hosting, or its host is too old to say.
pub fn json(device: &Device) -> Value {
    let host = device.capabilities.as_ref();
    json!({
        "os": device.os,
        "online": device.online,
        "hosting": device.hosting,
        "can_wake": device.can_wake,
        "display_available": device.display_available,
        "cores": host.map(|h| h.cores),
        "on_battery": host.map(|h| h.on_battery),
        "gpu": host.map(|h| &h.gpus),
        "nvenc": host.map(|h| h.nvenc),
        "free_disk_bytes": host.and_then(|h| h.free_disk),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(capabilities: Option<HostCapabilities>) -> Device {
        Device {
            name: "pc".into(),
            os: "linux".into(),
            address: None,
            online: capabilities.is_some(),
            path: "direct".into(),
            app: None,
            commit: None,
            hosting: capabilities.is_some(),
            can_wake: true,
            display_available: None,
            capabilities,
        }
    }

    #[test]
    fn measured_capabilities_are_listed() {
        let list = json(&device(Some(HostCapabilities {
            cores: 12,
            on_battery: false,
            gpus: vec!["NVIDIA GeForce RTX 3060".into()],
            nvenc: true,
            free_disk: Some(5),
        })));
        assert_eq!(list["cores"], 12);
        assert_eq!(list["on_battery"], false);
        assert_eq!(list["gpu"][0], "NVIDIA GeForce RTX 3060");
        assert_eq!(list["nvenc"], true);
        assert_eq!(list["free_disk_bytes"], 5);
    }

    #[test]
    fn unknown_capabilities_are_null_and_not_false() {
        let list = json(&device(None));
        for field in [
            "cores",
            "on_battery",
            "gpu",
            "nvenc",
            "free_disk_bytes",
            "display_available",
        ] {
            assert!(list[field].is_null(), "{field}");
        }
        assert_eq!(list["hosting"], false);
        assert_eq!(list["can_wake"], true);
    }

    #[test]
    fn this_computer_can_be_measured() {
        let host = measure();
        assert!(host.cores > 0);
        assert!(host.free_disk.is_some());
    }
}
