//! Windows CCD topology backend for Choose Monitor.

mod config;
mod identify;
mod layout;
mod modes;

pub use config::{Configuration, DisplayId, PathExt};

/// Active CCD paths as capture screens, sorted by GDI name.
pub(crate) fn capture_screens() -> Vec<crate::displays::Screen> {
    let Ok(config) = config::read(true) else {
        log::debug!("CCD did not list monitors for the capture probe");
        return Vec::new();
    };
    config::to_capture_screens(&config::list(&config, true))
        .into_iter()
        .enumerate()
        .map(|(index, row)| crate::displays::Screen {
            index: index as u32,
            name: row.name,
            x: row.x,
            y: row.y,
            width: row.width,
            height: row.height,
            primary: row.primary,
        })
        .collect()
}

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use windows_sys::Win32::Foundation::LUID;

use super::engine::Desktop;
use super::{DisplayModeInfo, DisplayPosition, TopologyMonitor};

const SETTLE: Duration = Duration::from_millis(config::SETTLE_MS);

#[derive(Default)]
pub struct Here {
    cached_modes: HashMap<String, Vec<DisplayModeInfo>>,
    expected: Option<Expected>,
}

/// What has to be in place for the last change to be kept.
struct Expected {
    targets: HashSet<DisplayId>,
    /// A changed mode and the device it was changed on.
    mode: Option<(String, modes::DisplayMode)>,
}

impl Desktop for Here {
    type Layout = Configuration;

    const WAKES: bool = true;

    fn read(&mut self, refresh: bool) -> Result<Vec<TopologyMonitor>> {
        if refresh {
            self.cached_modes.clear();
        }
        Ok(config::list(&config::read(false)?, true)
            .into_iter()
            .map(|monitor| to_topology(&mut self.cached_modes, monitor))
            .collect())
    }

    fn layout(&mut self) -> Result<Configuration> {
        config::read(true)
    }

    fn select(&mut self, paths: &[String]) -> Result<bool> {
        self.expected = None;
        retry(|| {
            let (current, _) = config::read_settled(SETTLE)?;
            let targets = resolve_paths(paths, &config::list(&current, true))?;
            if targets == current.active_targets() {
                return Ok(false);
            }
            let before = config::read(true)?;
            let expected = Expected {
                targets,
                mode: None,
            };
            let applied = config::preview(&current, &expected.targets)
                .and_then(|()| expected.in_place().map(|_| ()));
            if let Err(e) = applied {
                let _ = config::restore(&before);
                return Err(e);
            }
            self.expected = Some(expected);
            Ok(true)
        })
    }

    fn arrange(&mut self, positions: &[DisplayPosition]) -> Result<bool> {
        self.expected = None;
        let (before, _) = config::read_settled(SETTLE)?;
        let positions: Vec<_> = positions
            .iter()
            .map(|p| (p.path.clone(), p.x, p.y))
            .collect();
        config::apply_positions(&positions)?;
        let after = config::read(true)?;
        ensure!(
            after.active_targets() == before.active_targets(),
            "The connected displays changed. Refresh and try again."
        );
        let place = |config: &Configuration, target| {
            let path = config
                .paths
                .iter()
                .find(|path| path.is_active() && path.target_id() == target)?;
            let mode = config.modes.get(config::source_mode_index(path) as usize)?;
            let at = unsafe { mode.Anonymous.sourceMode.position };
            Some((at.x, at.y))
        };
        let targets = after.active_targets();
        let moved = targets
            .iter()
            .any(|target| place(&before, *target) != place(&after, *target));
        if moved {
            self.expected = Some(Expected {
                targets,
                mode: None,
            });
        }
        Ok(moved)
    }

    fn set_mode(&mut self, path: &str, wanted: &DisplayModeInfo) -> Result<bool> {
        self.expected = None;
        let (current, _) = config::read_settled(SETTLE)?;
        let connected = config::list(&current, true);
        let monitor = connected
            .iter()
            .find(|m| m.active && m.device_path == path)
            .ok_or_else(|| anyhow::anyhow!("This display is no longer active."))?;
        let clones = connected
            .iter()
            .filter(|m| m.active && m.desktop_name == monitor.desktop_name)
            .count();
        ensure!(
            clones == 1,
            "Mirrored displays share a mode. Extend them in Windows first."
        );
        let device = monitor.desktop_name.clone();
        let mode = modes::find_mode(
            &device,
            wanted.width,
            wanted.height,
            wanted.hz,
            wanted.interlaced,
        )?;
        if modes::is_current(&device, &mode) {
            return Ok(false);
        }
        modes::change(&device, &mode, true)?;
        let before = config::read(true)?;
        let targets = before.active_targets();
        ensure!(
            targets == current.active_targets(),
            "The connected displays changed. Refresh and try again."
        );
        if modes::change(&device, &mode, false).is_err() || !modes::is_current(&device, &mode) {
            let _ = config::restore(&before);
            bail!("Windows could not apply this display mode.");
        }
        self.expected = Some(Expected {
            targets,
            mode: Some((device, mode)),
        });
        Ok(true)
    }

    fn keep(&mut self) -> Result<()> {
        match self.expected.take() {
            Some(expected) => config::save(&expected.in_place()?),
            None => Ok(()),
        }
    }

    fn restore(&mut self, before: &Configuration) -> Result<()> {
        self.expected = None;
        config::restore(before).map(|_| ())
    }

    fn identify(&mut self) -> Result<String> {
        let monitors = config::list(&config::read(false)?, true);
        if !monitors.iter().any(|m| m.active) {
            return Ok("No displays to identify.".into());
        }
        identify::flash(&monitors);
        Ok("Identify markers are on each active display.".into())
    }

    fn open_settings(&mut self) -> Result<()> {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("cmd")
            .args(["/C", "start", "ms-settings:display"])
            .creation_flags(crate::CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("Could not open display settings: {e}"))
    }

    fn wake(&mut self, paths: &[String]) -> Result<bool> {
        let current = config::read(false)?;
        // Displays that have not come back yet can't be matched.
        let Ok(targets) = resolve_paths(paths, &config::list(&current, false)) else {
            return Ok(false);
        };
        let active = current.active_targets();
        if targets == active {
            return Ok(false);
        }
        let before = config::read(true)?;
        ensure!(
            !active.is_empty() && active == before.active_targets(),
            "Windows is still restoring the connected displays."
        );
        if let Err(e) = config::preview(&current, &targets) {
            let _ = config::restore(&before);
            return Err(e);
        }
        let restored = config::wait_for_targets(&targets, SETTLE)?;
        ensure!(
            restored.active_targets() == targets,
            "Windows could not restore the complete preset."
        );
        config::save(&restored)?;
        Ok(true)
    }
}

impl Expected {
    /// The layout, once it is what was asked for.
    fn in_place(&self) -> Result<Configuration> {
        let current = config::wait_for_targets(&self.targets, SETTLE)?;
        ensure!(
            current.active_targets() == self.targets,
            "Windows activated a different set of displays."
        );
        if let Some((device, mode)) = &self.mode {
            ensure!(
                modes::is_current(device, mode),
                "The display mode changed before it could be saved."
            );
        }
        Ok(current)
    }
}

/// The refresh rate of each monitor that is on.
pub(crate) fn active_rates() -> Vec<f64> {
    config::read(true)
        .map(|current| config::list(&current, true))
        .unwrap_or_default()
        .iter()
        .map(|monitor| monitor.refresh)
        .collect()
}

/// Whether `adapter` is Computer Link's virtual display device.
pub(crate) fn is_computer_link_adapter(adapter: LUID) -> bool {
    config::adapter_path(adapter)
        .to_ascii_uppercase()
        .contains("COMPUTERLINK")
}

/// Computer Link's own virtual monitors, in the order the driver made them:
/// each one's topology path, and its screen name while it is on.
pub(crate) fn computer_link_monitors() -> Vec<(String, String)> {
    let Ok(current) = config::read(false) else {
        return Vec::new();
    };
    let mut ours: Vec<_> = config::list(&current, true)
        .into_iter()
        .filter(|monitor| is_computer_link_adapter(monitor.id.adapter))
        .collect();
    // The target is the driver's connector, numbered as they are added.
    ours.sort_by_key(|monitor| monitor.id.id);
    ours.into_iter()
        .map(|monitor| (monitor.device_path, monitor.desktop_name))
        .collect()
}

fn to_topology(
    cached_modes: &mut HashMap<String, Vec<DisplayModeInfo>>,
    monitor: config::Monitor,
) -> TopologyMonitor {
    let modes = if monitor.active {
        let key = format!(
            "{}|{}|{}",
            monitor.device_path, monitor.desktop_name, monitor.rotation
        );
        cached_modes
            .entry(key)
            .or_insert_with(|| {
                modes::read(&monitor.desktop_name)
                    .into_iter()
                    .map(|m| m.info)
                    .collect()
            })
            .clone()
    } else {
        Vec::new()
    };
    TopologyMonitor {
        path: monitor.device_path.clone(),
        capture_name: monitor.desktop_name.clone(),
        label: monitor.name,
        connection: monitor.connection,
        number: monitor.number,
        active: monitor.active,
        primary: monitor.primary,
        x: monitor.x,
        y: monitor.y,
        width: monitor.width,
        height: monitor.height,
        hz: monitor.refresh.round() as u32,
        native_width: monitor.native_width,
        native_height: monitor.native_height,
        modes,
    }
}

fn resolve_paths(paths: &[String], connected: &[config::Monitor]) -> Result<HashSet<DisplayId>> {
    ensure!(
        !paths.is_empty()
            && paths.iter().all(|p| !p.trim().is_empty())
            && paths
                .iter()
                .map(|p| p.to_ascii_lowercase())
                .collect::<HashSet<_>>()
                .len()
                == paths.len(),
        "Choose unique connected displays."
    );
    let mut selected = HashSet::new();
    for path in paths {
        let matches: Vec<_> = connected
            .iter()
            .filter(|m| m.device_path.eq_ignore_ascii_case(path))
            .collect();
        ensure!(
            matches.len() == 1,
            "Windows could not identify every display in this preset. Reconnect the displays and try again."
        );
        selected.insert(matches[0].id);
    }
    Ok(selected)
}

fn retry<T>(mut action: impl FnMut() -> Result<T>) -> Result<T> {
    let mut last = None;
    for attempt in 1..=3 {
        match action() {
            Ok(value) => return Ok(value),
            Err(e) => {
                let text = format!("{e:#}");
                let transient = text.to_ascii_lowercase().contains("updating the layout")
                    || text.contains("still updating the display layout")
                    || text.contains("activated a different set")
                    || text.contains("still restoring the connected displays");
                if attempt == 3 || !transient {
                    return Err(e);
                }
                last = Some(e);
                std::thread::sleep(Duration::from_millis(150 * attempt as u64));
            }
        }
    }
    Err(last.unwrap())
}
