//! macOS has no reliable GPU-backed headless virtual display path for gaming.

use anyhow::{Result, bail};

use super::{Backend, Saved, VirtualPlacement};

const WHY: &str = "Virtual displays are not supported on this OS.";

pub(super) struct Unsupported;

impl Backend for Unsupported {
    fn supported(&self) -> bool {
        false
    }

    fn installed(&self) -> bool {
        false
    }

    fn install(&self) -> Result<()> {
        bail!(WHY)
    }

    fn apply(&self, _: &mut Saved) -> Result<()> {
        bail!(WHY)
    }

    fn placements(&self, _: &Saved) -> Vec<VirtualPlacement> {
        Vec::new()
    }

    fn gpu(&self, _: &Saved) -> String {
        String::new()
    }

    fn hint(&self, _: &Saved) -> String {
        WHY.into()
    }
}
