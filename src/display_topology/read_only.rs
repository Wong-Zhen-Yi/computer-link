//! Computers whose displays Choose Monitor can list but not change.

use anyhow::{Result, bail};

use super::engine::Desktop;
use super::{DisplayModeInfo, DisplayPosition, TopologyMonitor};

const WHY: &str = "Turning displays on or off and changing resolution need a Windows or Linux Computer Link host.";

#[derive(Default)]
pub struct Here;

impl Desktop for Here {
    type Layout = ();

    const READ_ONLY: Option<&'static str> = Some(WHY);

    fn read(&mut self, _: bool) -> Result<Vec<TopologyMonitor>> {
        Ok(crate::displays::report()
            .screens
            .into_iter()
            .enumerate()
            .map(|(i, screen)| TopologyMonitor {
                path: screen.name.clone(),
                label: crate::displays::friendly_name(&screen),
                capture_name: screen.name,
                connection: String::new(),
                number: (i as u32).saturating_add(1),
                active: true,
                primary: screen.primary,
                x: screen.x,
                y: screen.y,
                width: screen.width,
                height: screen.height,
                hz: 0,
                native_width: screen.width,
                native_height: screen.height,
                modes: Vec::new(),
            })
            .collect())
    }

    fn layout(&mut self) -> Result<()> {
        Ok(())
    }

    fn select(&mut self, _: &[String]) -> Result<bool> {
        bail!(WHY)
    }

    fn arrange(&mut self, _: &[DisplayPosition]) -> Result<bool> {
        bail!(WHY)
    }

    fn set_mode(&mut self, _: &str, _: &DisplayModeInfo) -> Result<bool> {
        bail!(WHY)
    }

    fn restore(&mut self, _: &()) -> Result<()> {
        bail!(WHY)
    }

    fn identify(&mut self) -> Result<String> {
        Ok("Identify highlights layout numbers in Choose Monitor.".into())
    }

    fn open_settings(&mut self) -> Result<()> {
        // Ventura+ System Settings first; fall back to the older preference pane.
        for target in [
            "x-apple.systempreferences:com.apple.Displays-Settings.extension",
            "/System/Library/PreferencePanes/Displays.prefPane",
            "x-apple.systempreferences:com.apple.preference.displays",
        ] {
            if std::process::Command::new("open")
                .arg(target)
                .spawn()
                .is_ok()
            {
                return Ok(());
            }
        }
        bail!("Could not open display settings on this computer.")
    }
}
