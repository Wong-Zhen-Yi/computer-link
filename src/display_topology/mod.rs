//! Choose Monitor display topology: list displays, presets, Identify, and open
//! OS settings on every platform. Enable/disable, modes, Arrange, Keep/Undo
//! countdowns apply on Windows (CCD) and Linux (xrandr); wake restore is
//! Windows-only. Capture listing stays in [`crate::displays`].

mod engine;
mod order;
mod presets;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod here;
#[cfg(not(any(windows, target_os = "linux")))]
#[path = "read_only.rs"]
mod here;
#[cfg(windows)]
#[path = "windows/mod.rs"]
mod here;

use std::sync::{Mutex, MutexGuard, OnceLock};

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayCommand {
    /// Full state, including mode lists when the host can enumerate them.
    State,
    /// Lightweight poll while a countdown is running (no mode re-enumeration).
    Status,
    /// Re-scan connected displays and available modes.
    Refresh,
    /// Flash identify markers for connected screens.
    Identify,
    /// Enable exactly the displays whose stable paths are listed.
    Selection { paths: Vec<String> },
    /// Apply a named preset (starts the 5s delayed switch when mutable).
    Preset { name: String },
    /// Save the current enabled-display set as a preset.
    SavePreset { name: String, replace: bool },
    /// Change resolution / refresh for one display.
    Mode {
        path: String,
        width: u32,
        height: u32,
        hz: u32,
        interlaced: bool,
    },
    /// Keep a pending manual change, or apply a queued preset early.
    Keep,
    /// Undo a pending manual change, or cancel a queued preset.
    Revert,
    /// Open the OS display settings UI on the host (local Windows only).
    OpenSettings,
    /// Schedule wake/reconnect restore of the last active preset (background host).
    RestoreWake,
    /// Move displays on the desktop without changing resolution or refresh.
    Arrange { positions: Vec<DisplayPosition> },
}

/// One display's desktop origin for [`DisplayCommand::Arrange`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayPosition {
    pub path: String,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayModeInfo {
    pub width: u32,
    pub height: u32,
    pub hz: u32,
    pub interlaced: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopologyMonitor {
    /// Stable identity used by presets (Windows device path when known).
    pub path: String,
    /// Capture / GStreamer name when this panel maps to a probed screen.
    pub capture_name: String,
    pub label: String,
    pub connection: String,
    pub number: u32,
    pub active: bool,
    pub primary: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub hz: u32,
    pub native_width: u32,
    pub native_height: u32,
    pub modes: Vec<DisplayModeInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyPreset {
    pub name: String,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingChange {
    /// Seconds remaining before auto keep (preset) or auto revert (manual).
    pub seconds: u32,
    /// True for the 5s preset countdown; false for the 15s manual rollback.
    pub delayed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DisplayState {
    /// Host answers Choose Monitor state (list / identify / settings / presets).
    pub supported: bool,
    /// Host can apply topology mutations (Windows CCD / Linux xrandr).
    pub mutable: bool,
    pub monitors: Vec<TopologyMonitor>,
    pub presets: Vec<TopologyPreset>,
    pub active_preset: String,
    pub pending: Option<PendingChange>,
    pub message: String,
}

/// Whether this build advertises Choose Monitor (Displays RPC / local engine).
/// Mutations require Windows or Linux (`DisplayState::mutable`).
pub fn supported() -> bool {
    cfg!(any(windows, target_os = "linux", target_os = "macos"))
}

#[cfg(windows)]
pub(crate) use here::active_rates;
/// Active Windows monitors from CCD when `EnumDisplayMonitors` returns none.
/// Order follows the GDI device name (`DISPLAY2` before `DISPLAY10`).
#[cfg(windows)]
pub(crate) use here::capture_screens as active_capture_screens;
#[cfg(target_os = "linux")]
pub(crate) use here::restore_order_at_sign_in;
#[cfg(windows)]
pub use presets::import_monitor_chooser_presets_if_empty;

impl DisplayState {
    /// Whether `message` is about a preset that could not be applied. It fails
    /// after its countdown, when there is no request left to answer.
    pub fn preset_failed(&self) -> bool {
        self.message.starts_with(engine::PRESET_FAILED)
    }

    /// The preset after the active one whose displays are all connected.
    pub fn next_preset(&self) -> Option<&str> {
        let count = self.presets.len();
        if count < 2 {
            return None;
        }
        let connected = |path: &String| {
            self.monitors
                .iter()
                .any(|m| m.path.eq_ignore_ascii_case(path))
        };
        let start = self
            .presets
            .iter()
            .position(|p| p.name.eq_ignore_ascii_case(&self.active_preset))
            .map_or(0, |active| active + 1);
        (0..count)
            .map(|step| &self.presets[(start + step) % count])
            .find(|preset| preset.paths.iter().all(connected))
            .map(|preset| preset.name.as_str())
    }
}

type Engine = engine::Engine<here::Here>;

static ENGINE: OnceLock<Mutex<Engine>> = OnceLock::new();

fn lock() -> Result<MutexGuard<'static, Engine>> {
    if ENGINE.get().is_none() {
        #[cfg(windows)]
        let _ = import_monitor_chooser_presets_if_empty();
        // On Windows it has fields.
        #[allow(clippy::default_constructed_unit_structs)]
        let engine = Engine::new(here::Here::default(), presets::path()?);
        let _ = ENGINE.set(Mutex::new(engine));
    }
    ENGINE
        .get()
        .expect("the engine was just made")
        .lock()
        .map_err(|_| anyhow!("Choose Monitor stopped after an earlier failure. Restart hosting."))
}

/// Run a topology command on this computer.
pub fn execute(command: DisplayCommand) -> Result<DisplayState> {
    let mut engine = lock()?;
    let state = engine.execute(command);
    if engine.counting() {
        wake_timer();
    }
    state
}

/// Lets the countdown run. Its thread ticks five times a second while there
/// is one, and is parked otherwise, so a host is not woken for the rest of its
/// life by one Choose Monitor request.
fn wake_timer() {
    static TIMER: OnceLock<std::thread::Thread> = OnceLock::new();
    if let Some(timer) = TIMER.get() {
        return timer.unpark();
    }
    let spawned = std::thread::Builder::new()
        .name("choose-monitor".into())
        .spawn(|| {
            loop {
                // Skipped while a command holds the engine.
                let counting = match ENGINE.get().map(Mutex::try_lock) {
                    Some(Ok(mut engine)) => {
                        engine.tick();
                        engine.counting()
                    }
                    _ => true,
                };
                if counting {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                } else {
                    std::thread::park();
                }
            }
        });
    if let Ok(timer) = spawned {
        let _ = TIMER.set(timer.thread().clone());
    }
}

/// CLI entry for `cl monitors …` topology commands.
#[derive(clap::Subcommand, Debug)]
pub enum Command {
    /// Show display topology state on this computer or a remote host.
    Status {
        device: Option<String>,
        #[arg(long, default_value_t = crate::proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Re-scan displays and modes.
    Refresh {
        device: Option<String>,
        #[arg(long, default_value_t = crate::proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Keep a pending layout change.
    Keep {
        device: Option<String>,
        #[arg(long, default_value_t = crate::proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Undo a pending layout change, or cancel a queued preset.
    Revert {
        device: Option<String>,
        #[arg(long, default_value_t = crate::proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Identify connected screens.
    Identify {
        device: Option<String>,
        #[arg(long, default_value_t = crate::proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
}

impl Command {
    pub async fn run(self) -> Result<()> {
        let (device, port, command) = match self {
            Self::Status { device, port } => (device, port, DisplayCommand::State),
            Self::Refresh { device, port } => (device, port, DisplayCommand::Refresh),
            Self::Keep { device, port } => (device, port, DisplayCommand::Keep),
            Self::Revert { device, port } => (device, port, DisplayCommand::Revert),
            Self::Identify { device, port } => (device, port, DisplayCommand::Identify),
        };
        let state = request(device.as_deref(), port, command).await?;
        print_state(&state);
        Ok(())
    }
}

fn print_state(state: &DisplayState) {
    println!(
        "supported={} mutable={} monitors={} presets={} active={}",
        state.supported,
        state.mutable,
        state.monitors.len(),
        state.presets.len(),
        if state.active_preset.is_empty() {
            "(none)"
        } else {
            state.active_preset.as_str()
        }
    );
    for monitor in &state.monitors {
        println!(
            "  [{}] {} {}×{}{}{}",
            monitor.number,
            monitor.label,
            monitor.width,
            monitor.height,
            if monitor.active { "" } else { " off" },
            if monitor.primary { " primary" } else { "" }
        );
    }
    if let Some(pending) = &state.pending {
        println!(
            "pending: {}s ({})",
            pending.seconds,
            if pending.delayed { "preset" } else { "manual" }
        );
    }
    if !state.message.is_empty() {
        println!("{}", state.message);
    }
}

async fn request(device: Option<&str>, port: u16, command: DisplayCommand) -> Result<DisplayState> {
    match device {
        None => execute(command),
        Some(device) => request_remote(device, port, command).await,
    }
}

async fn request_remote(device: &str, port: u16, command: DisplayCommand) -> Result<DisplayState> {
    use std::time::Duration;

    use crate::proto::{Reply, Request};

    let (addr, _) = crate::client::resolve(device, port).await?;
    match crate::peer::call_tailscale(
        addr,
        Request::Displays(command),
        Duration::from_secs(30),
        b"displays done",
    )
    .await
    {
        Ok(Some(Reply::DisplayState(state))) => Ok(state),
        Ok(Some(Reply::Refused(reason))) => bail!("{reason}"),
        _ => bail!(
            "No display-topology reply from {addr}. Update Computer Link on the host if it is old."
        ),
    }
}

/// One panel used by [`snap_moved_monitor`] (path, x, y, width, height, primary).
pub type ArrangePanel = (String, i32, i32, i32, i32, bool);

/// Snap `moved_path` to an adjoining edge and keep the primary at (0, 0).
/// Resolution and panel sizes are unchanged; only origins move.
pub fn snap_moved_monitor(
    panels: &[ArrangePanel],
    moved_path: &str,
    desired_x: i32,
    desired_y: i32,
) -> Vec<DisplayPosition> {
    if panels.is_empty() {
        return Vec::new();
    }
    let mut rects: Vec<(String, i32, i32, i32, i32, bool)> = panels.to_vec();
    let Some(moved_i) = rects
        .iter()
        .position(|(path, ..)| path.eq_ignore_ascii_case(moved_path))
    else {
        return rects
            .into_iter()
            .map(|(path, x, y, ..)| DisplayPosition { path, x, y })
            .collect();
    };
    let (path, _ox, _oy, w, h, primary) = rects[moved_i].clone();
    let others: Vec<(i32, i32, i32, i32)> = rects
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != moved_i)
        .map(|(_, p)| (p.1, p.2, p.3, p.4))
        .collect();
    let placed = if others.is_empty() {
        (0, 0, w, h)
    } else {
        place_rect((desired_x, desired_y, w, h), &others)
    };
    rects[moved_i] = (path, placed.0, placed.1, w, h, primary);

    let origin = rects
        .iter()
        .find(|p| p.5)
        .or_else(|| rects.iter().find(|p| p.1 == 0 && p.2 == 0))
        .map(|p| (p.1, p.2))
        .unwrap_or((rects[0].1, rects[0].2));
    rects
        .into_iter()
        .map(|(path, x, y, ..)| DisplayPosition {
            path,
            x: x - origin.0,
            y: y - origin.1,
        })
        .collect()
}

fn place_rect(
    desired: (i32, i32, i32, i32),
    placed: &[(i32, i32, i32, i32)],
) -> (i32, i32, i32, i32) {
    let (dx, dy, dw, dh) = desired;
    let mut candidates = vec![desired];
    for &(nx, ny, nw, nh) in placed {
        let y = (ny - dh + 1).max(dy.min(ny + nh - 1));
        let x = (nx - dw + 1).max(dx.min(nx + nw - 1));
        candidates.push((nx + nw, y, dw, dh));
        candidates.push((nx - dw, y, dw, dh));
        candidates.push((x, ny + nh, dw, dh));
        candidates.push((x, ny - dh, dw, dh));
    }
    candidates
        .into_iter()
        .filter(|c| {
            !placed.iter().any(|n| rects_intersect(*c, *n))
                && placed.iter().any(|n| rects_touch(*c, *n))
        })
        .min_by_key(|c| (c.0 as i64 - dx as i64).abs() + (c.1 as i64 - dy as i64).abs())
        .unwrap_or(desired)
}

fn rects_intersect(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    a.0 < b.0 + b.2 && a.0 + a.2 > b.0 && a.1 < b.1 + b.3 && a.1 + a.3 > b.1
}

fn rects_touch(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    ((a.0 + a.2 == b.0 || a.0 == b.0 + b.2) && a.1 < b.1 + b.3 && a.1 + a.3 > b.1)
        || ((a.1 + a.3 == b.1 || a.1 == b.1 + b.3) && a.0 < b.0 + b.2 && a.0 + a.2 > b.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_preset_wraps_and_skips_disconnected() {
        let monitor = |path: &str| TopologyMonitor {
            path: path.into(),
            capture_name: String::new(),
            label: String::new(),
            connection: String::new(),
            number: 1,
            active: true,
            primary: false,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            hz: 0,
            native_width: 0,
            native_height: 0,
            modes: Vec::new(),
        };
        let preset = |name: &str, path: &str| TopologyPreset {
            name: name.into(),
            paths: vec![path.into()],
        };
        let mut state = DisplayState {
            monitors: vec![monitor("A"), monitor("B")],
            presets: vec![preset("one", "a"), preset("gone", "C"), preset("two", "B")],
            active_preset: "One".into(),
            ..DisplayState::default()
        };
        assert_eq!(state.next_preset(), Some("two"));
        state.active_preset = "two".into();
        assert_eq!(state.next_preset(), Some("one"));
        state.active_preset.clear();
        assert_eq!(state.next_preset(), Some("one"));
        state.presets.truncate(1);
        assert_eq!(state.next_preset(), None);
    }

    #[test]
    fn supported_on_desktop_targets() {
        assert_eq!(
            supported(),
            cfg!(any(windows, target_os = "linux", target_os = "macos"))
        );
    }

    #[test]
    fn snap_moved_monitor_closes_gap_and_keeps_primary_origin() {
        let panels = vec![
            ("primary".into(), 0, 0, 1920, 1080, true),
            ("right".into(), 1920, 0, 1920, 1080, false),
        ];
        let snapped = snap_moved_monitor(&panels, "right", 2200, 0);
        assert_eq!(
            snapped,
            vec![
                DisplayPosition {
                    path: "primary".into(),
                    x: 0,
                    y: 0,
                },
                DisplayPosition {
                    path: "right".into(),
                    x: 1920,
                    y: 0,
                },
            ]
        );
    }
}
