//! macOS has no reliable GPU-backed headless virtual display path for gaming.

use anyhow::{Result, bail};

use super::{MAX, Saved, VirtualDisplayState};

pub(super) fn status(saved: Saved) -> VirtualDisplayState {
    let _ = saved;
    VirtualDisplayState {
        supported: false,
        installed: false,
        count: 0,
        max: MAX,
        gpu: String::new(),
        displays: Vec::new(),
        message: "Virtual GPU displays are not supported on macOS.".into(),
    }
}

pub(super) fn apply(_saved: &Saved) -> Result<()> {
    bail!("Virtual GPU displays are not supported on macOS.")
}

pub(super) fn install() -> Result<()> {
    bail!("Virtual GPU displays are not supported on macOS.")
}
