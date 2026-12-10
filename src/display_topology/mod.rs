//! Choose Monitor display topology: list displays, presets, Identify, and open
//! OS settings on every platform. Enable/disable, modes, Arrange, Keep/Undo
//! countdowns apply on Windows (CCD) and Linux (xrandr); wake restore is
//! Windows-only. Capture listing stays in [`crate::displays`].

#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
mod linux;

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};

/// Manual layout changes roll back after this many seconds unless kept.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub const MANUAL_COUNTDOWN_SECS: u32 = 15;
/// Preset switches wait this many seconds, then apply unless cancelled.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub const PRESET_COUNTDOWN_SECS: u32 = 5;
/// Maximum length of a saved preset name.
pub const MAX_PRESET_NAME: usize = 60;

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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PresetFile {
    pub presets: Vec<TopologyPreset>,
    pub active: String,
}

fn presets_path() -> Result<std::path::PathBuf> {
    Ok(crate::settings::data_dir()?.join("choose-monitor-presets.json"))
}

pub(crate) fn load_presets() -> PresetFile {
    let Ok(path) = presets_path() else {
        return PresetFile::default();
    };
    std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub(crate) fn store_presets(file: &PresetFile) -> Result<()> {
    let path = presets_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, serde_json::to_vec_pretty(file)?)?;
    Ok(())
}

pub(crate) fn validate_preset_name(name: &str) -> Result<String> {
    let name = name.trim().to_owned();
    ensure!(
        !name.is_empty() && name.len() <= MAX_PRESET_NAME,
        "Enter a preset name from 1 to {MAX_PRESET_NAME} characters."
    );
    ensure!(
        !name.chars().any(|c| c.is_control()),
        "Preset names cannot contain control characters."
    );
    Ok(name)
}

/// Pure countdown helper, matching Monitor Chooser's DisplayChangeCountdown.
#[derive(Debug, Clone)]
#[cfg_attr(
    not(any(windows, target_os = "linux")),
    allow(dead_code) // unit tests + macOS read-only path
)]
pub struct Countdown {
    duration: u32,
    automatic: bool,
    started: Option<std::time::Instant>,
}

#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
impl Countdown {
    pub fn new() -> Self {
        Self {
            duration: 0,
            automatic: false,
            started: None,
        }
    }

    pub fn start(&mut self, automatic: bool) {
        self.automatic = automatic;
        self.duration = if automatic {
            PRESET_COUNTDOWN_SECS
        } else {
            MANUAL_COUNTDOWN_SECS
        };
        self.started = Some(std::time::Instant::now());
    }

    pub fn stop(&mut self) {
        self.started = None;
    }

    pub fn active(&self) -> bool {
        self.started.is_some()
    }

    #[cfg_attr(not(windows), allow(dead_code))] // Windows engine reads this
    pub fn automatic(&self) -> bool {
        self.automatic
    }

    pub fn remaining_secs(&self) -> u32 {
        let Some(started) = self.started else {
            return 0;
        };
        let elapsed = started.elapsed().as_secs_f64();
        ((self.duration as f64) - elapsed).ceil().max(0.0) as u32
    }

    /// When the timer has elapsed: call `keep` for preset switches, `revert` for manual.
    pub fn tick(&mut self, keep: impl FnOnce(), revert: impl FnOnce()) {
        if self.started.is_none() || self.remaining_secs() > 0 {
            return;
        }
        self.started = None;
        if self.automatic {
            keep();
        } else {
            revert();
        }
    }
}

impl Default for Countdown {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether this build advertises Choose Monitor (Displays RPC / local engine).
/// Mutations require Windows or Linux (`DisplayState::mutable`).
pub fn supported() -> bool {
    cfg!(any(windows, target_os = "linux", target_os = "macos"))
}

/// Active Windows monitors from CCD when `EnumDisplayMonitors` returns none.
/// Order follows the GDI device name (`DISPLAY2` before `DISPLAY10`).
#[cfg(windows)]
pub(crate) fn active_capture_screens() -> Vec<crate::displays::Screen> {
    windows::capture_screens()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn monitors_from_probe() -> Vec<TopologyMonitor> {
    crate::displays::list()
        .into_iter()
        .enumerate()
        .map(|(i, screen)| {
            let label = crate::displays::friendly_name(&crate::proto::HostDisplay {
                index: screen.index,
                name: screen.name.clone(),
                x: screen.x,
                y: screen.y,
                width: screen.width,
                height: screen.height,
                primary: screen.primary,
            });
            TopologyMonitor {
                path: screen.name.clone(),
                capture_name: screen.name.clone(),
                label,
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
            }
        })
        .collect()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn read_state(message: impl Into<String>) -> DisplayState {
    let file = load_presets();
    let supported = supported();
    DisplayState {
        supported,
        mutable: false,
        monitors: monitors_from_probe(),
        presets: file.presets,
        active_preset: file.active,
        pending: None,
        message: message.into(),
    }
}

/// Run a topology command on this computer.
pub fn execute(command: DisplayCommand) -> Result<DisplayState> {
    #[cfg(windows)]
    {
        return windows::execute(command);
    }
    #[cfg(target_os = "linux")]
    {
        linux::execute(command)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        match command {
            DisplayCommand::State | DisplayCommand::Status | DisplayCommand::Refresh => {
                Ok(read_state(read_only_message()))
            }
            DisplayCommand::Identify => {
                let mut state = read_state(
                    "Identify highlights layout numbers in Choose Monitor. On-screen overlays need a Windows host.",
                );
                if state.monitors.is_empty() {
                    state.message = "No displays to identify.".into();
                }
                Ok(state)
            }
            DisplayCommand::OpenSettings => {
                open_display_settings()?;
                Ok(read_state("Opened display settings."))
            }
            DisplayCommand::SavePreset { name, replace } => {
                let name = validate_preset_name(&name)?;
                let mut file = load_presets();
                let paths: Vec<String> = monitors_from_probe()
                    .into_iter()
                    .filter(|m| m.active)
                    .map(|m| m.path)
                    .collect();
                ensure!(
                    !paths.is_empty(),
                    "Enable at least one display before saving a preset."
                );
                if let Some(existing) = file
                    .presets
                    .iter()
                    .position(|p| p.name.eq_ignore_ascii_case(&name))
                {
                    ensure!(replace, "A preset named \"{name}\" already exists.");
                    file.presets[existing] = TopologyPreset {
                        name: name.clone(),
                        paths,
                    };
                } else {
                    file.presets.push(TopologyPreset {
                        name: name.clone(),
                        paths,
                    });
                }
                file.active = name.clone();
                store_presets(&file)?;
                let mut state = read_state(format!(
                    "Saved preset \"{name}\". Applying presets needs a Windows or Linux host."
                ));
                state.active_preset = name;
                Ok(state)
            }
            DisplayCommand::RestoreWake => Ok(read_state(
                "Wake restore is only available on a Windows Computer Link host.",
            )),
            DisplayCommand::Selection { .. }
            | DisplayCommand::Preset { .. }
            | DisplayCommand::Mode { .. }
            | DisplayCommand::Arrange { .. }
            | DisplayCommand::Keep
            | DisplayCommand::Revert => {
                bail!(
                    "Turning displays on/off, changing modes, and applying presets need a Windows or Linux Computer Link host."
                )
            }
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn read_only_message() -> &'static str {
    "Click a display to choose capture. Turning screens on/off and changing resolution need Windows or Linux."
}

#[cfg(not(any(windows, target_os = "linux")))]
fn open_display_settings() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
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
        bail!("Could not open display settings on this Mac.")
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        bail!("Opening display settings is not supported on this OS.")
    }
}

/// Import Monitor Chooser `presets.xml` once when Computer Link has none yet.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn import_monitor_chooser_presets_if_empty() -> Result<usize> {
    let file = load_presets();
    if !file.presets.is_empty() {
        return Ok(0);
    }
    #[cfg(windows)]
    {
        let Some(local) = std::env::var_os("LOCALAPPDATA") else {
            return Ok(0);
        };
        let path = std::path::PathBuf::from(local)
            .join("Monitor Chooser")
            .join("presets.xml");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Ok(0);
        };
        let imported = parse_monitor_chooser_presets_xml(&text);
        if imported.is_empty() {
            return Ok(0);
        }
        let count = imported.len();
        let mut file = file;
        file.presets = imported;
        store_presets(&file)?;
        return Ok(count);
    }
    #[cfg(not(windows))]
    {
        let _ = file;
        Ok(0)
    }
}

/// Parses Monitor Chooser's presets.xml into topology presets.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_monitor_chooser_presets_xml(text: &str) -> Vec<TopologyPreset> {
    // Minimal pull: <preset name="…"><path>…</path>…</preset>
    let mut presets = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<preset") {
        rest = &rest[start..];
        let Some(end) = rest.find("</preset>") else {
            break;
        };
        let block = &rest[..end + "</preset>".len()];
        rest = &rest[end + "</preset>".len()..];
        let name = attr_value(block, "name").unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        let mut paths = Vec::new();
        let mut path_rest = block;
        while let Some(p0) = path_rest.find("<path>") {
            path_rest = &path_rest[p0 + "<path>".len()..];
            let Some(p1) = path_rest.find("</path>") else {
                break;
            };
            let path = path_rest[..p1].trim();
            if !path.is_empty() {
                paths.push(path.to_owned());
            }
            path_rest = &path_rest[p1 + "</path>".len()..];
        }
        if !paths.is_empty() {
            presets.push(TopologyPreset { name, paths });
        }
    }
    presets
}

#[cfg_attr(not(windows), allow(dead_code))]
fn attr_value(tag: &str, name: &str) -> Option<String> {
    let key = format!("{name}=\"");
    let start = tag.find(&key)? + key.len();
    let end = tag[start..].find('"')? + start;
    Some(tag[start..end].to_owned())
}

/// CLI entry for `cl monitors …` topology commands (alongside `virtual`).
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
    fn countdown_manual_reverts_when_elapsed() {
        let mut countdown = Countdown::new();
        countdown.start(false);
        assert_eq!(countdown.remaining_secs(), MANUAL_COUNTDOWN_SECS);
        countdown.started = Some(
            std::time::Instant::now()
                - std::time::Duration::from_secs(MANUAL_COUNTDOWN_SECS as u64),
        );
        let mut kept = false;
        let mut reverted = false;
        countdown.tick(|| kept = true, || reverted = true);
        assert!(reverted);
        assert!(!kept);
        assert!(!countdown.active());
    }

    #[test]
    fn countdown_preset_keeps_when_elapsed() {
        let mut countdown = Countdown::new();
        countdown.start(true);
        countdown.started = Some(
            std::time::Instant::now()
                - std::time::Duration::from_secs(PRESET_COUNTDOWN_SECS as u64),
        );
        let mut kept = false;
        let mut reverted = false;
        countdown.tick(|| kept = true, || reverted = true);
        assert!(kept);
        assert!(!reverted);
    }

    #[test]
    fn preset_name_rejects_empty_and_long() {
        assert!(validate_preset_name("").is_err());
        assert!(validate_preset_name(&"x".repeat(MAX_PRESET_NAME + 1)).is_err());
        assert_eq!(validate_preset_name("  Gaming  ").unwrap(), "Gaming");
    }

    #[test]
    fn parses_monitor_chooser_presets_xml() {
        let xml = r#"
            <presets>
              <preset name="Focus"><path>\\?\DISPLAY#1</path></preset>
              <preset name="All"><path>\\?\DISPLAY#1</path><path>\\?\DISPLAY#2</path></preset>
            </presets>
        "#;
        let presets = parse_monitor_chooser_presets_xml(xml);
        assert_eq!(presets.len(), 2);
        assert_eq!(presets[0].name, "Focus");
        assert_eq!(presets[0].paths, vec![r"\\?\DISPLAY#1"]);
        assert_eq!(presets[1].paths.len(), 2);
    }

    #[test]
    fn supported_on_desktop_targets() {
        assert_eq!(
            supported(),
            cfg!(any(windows, target_os = "linux", target_os = "macos"))
        );
    }

    #[test]
    fn desktop_hosts_answer_state() {
        let state = execute(DisplayCommand::State).unwrap();
        assert!(state.supported);
        assert!(!state.message.is_empty() || state.mutable);
        #[cfg(not(any(windows, target_os = "linux")))]
        assert!(!state.mutable);
        #[cfg(target_os = "linux")]
        {
            // Mutable when xrandr can talk to the local X display.
            if std::env::var_os("DISPLAY").is_some() && state.mutable {
                assert!(
                    state
                        .monitors
                        .iter()
                        .all(|m| !m.path.is_empty() && m.number > 0)
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_arrange_round_trip_smoke() {
        if std::env::var_os("CL_SMOKE_DISPLAY_ARRANGE").is_none() {
            return;
        }
        let before = execute(DisplayCommand::State).unwrap();
        assert!(before.mutable, "xrandr should be mutable for smoke");
        let active: Vec<_> = before.monitors.iter().filter(|m| m.active).collect();
        assert!(active.len() >= 2, "need two active displays to rearrange");
        let moved = active[1];
        let original = (moved.x, moved.y);
        let neighbor = active[0];
        let target_x = neighbor.x + neighbor.width as i32;
        let positions: Vec<DisplayPosition> = before
            .monitors
            .iter()
            .filter(|m| m.active)
            .map(|m| DisplayPosition {
                path: m.path.clone(),
                x: if m.path == moved.path { target_x } else { m.x },
                y: m.y,
            })
            .collect();
        let pending = execute(DisplayCommand::Arrange { positions }).unwrap();
        assert!(pending.pending.is_some(), "{}", pending.message);
        let reverted = execute(DisplayCommand::Revert).unwrap();
        assert!(reverted.pending.is_none(), "{}", reverted.message);
        let after = execute(DisplayCommand::State).unwrap();
        let restored = after
            .monitors
            .iter()
            .find(|m| m.path == moved.path)
            .expect("moved display still listed");
        assert_eq!(
            (restored.x, restored.y),
            original,
            "revert should restore the previous origin"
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
