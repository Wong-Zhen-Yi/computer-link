//! GPU-backed virtual monitors (dummy displays) for headless remote gaming.

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};

mod extend_plan;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_extend;
mod xrandr_mode;

/// Hard product limit for *all* monitors on one host (physical + virtual).
pub const TOTAL_MAX: u8 = 4;
/// Backend hard cap on virtual displays alone (driver / pipe still allow this many).
pub const MAX: u8 = TOTAL_MAX;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VirtualDisplayCommand {
    Status,
    /// Install the platform backend when missing (Windows: Computer Link IddCx driver).
    Install,
    /// Set how many virtual displays are active (`0..=max` for this host).
    SetCount {
        count: u8,
    },
    /// Set resolution and refresh for one virtual display by index (`0..count`).
    SetMode {
        index: u8,
        width: u32,
        height: u32,
        hz: u32,
    },
    /// Prefer this DXGI / GPU adapter name for rendering (Windows).
    SetGpu {
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualDisplayInfo {
    pub index: u8,
    pub width: u32,
    pub height: u32,
    pub hz: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualDisplayState {
    /// This host can create GPU-backed virtual displays.
    pub supported: bool,
    /// Backend driver/tooling is installed (Windows VDD, or Linux managed files ready).
    pub installed: bool,
    pub count: u8,
    /// Max virtual displays allowed right now (TOTAL_MAX minus physical screens).
    pub max: u8,
    /// Selected render GPU name when known.
    pub gpu: String,
    pub displays: Vec<VirtualDisplayInfo>,
    /// Short status for the UI.
    pub message: String,
}

impl Default for VirtualDisplayState {
    fn default() -> Self {
        Self {
            supported: false,
            installed: false,
            count: 0,
            max: MAX,
            gpu: String::new(),
            displays: Vec::new(),
            message: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    count: u8,
    gpu: String,
    modes: Vec<VirtualDisplayInfo>,
}

fn saved_path() -> Result<std::path::PathBuf> {
    Ok(crate::settings::data_dir()?.join("virtual-display.json"))
}

fn load_saved() -> Saved {
    let Ok(path) = saved_path() else {
        return Saved::default();
    };
    std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn store_saved(saved: &Saved) -> Result<()> {
    let path = saved_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(saved)?;
    std::fs::write(&path, bytes)?;
    Ok(())
}

/// How many non-virtual screens are attached, inferred from the probe.
///
/// When virtuals are already extended into the desktop, subtract the saved
/// virtual count from the probe total. Before any virtuals exist, every
/// probed screen counts as physical.
pub(crate) fn physical_monitor_count(virtual_count: u8) -> u8 {
    let screens = crate::displays::list().len();
    let physical = if virtual_count == 0 {
        screens
    } else {
        screens.saturating_sub(virtual_count as usize)
    };
    physical.min(u8::MAX as usize) as u8
}

/// Virtual slots left under the total-monitor cap.
pub(crate) fn max_virtual_for_physical(physical: u8) -> u8 {
    TOTAL_MAX.saturating_sub(physical).min(MAX)
}

#[cfg(any(windows, target_os = "linux"))]
fn allowed_virtual_max(current_virtual: u8) -> u8 {
    max_virtual_for_physical(physical_monitor_count(current_virtual))
}

fn clamp_count_for_physical(count: u8, physical: u8) -> Result<u8> {
    let max = max_virtual_for_physical(physical);
    ensure!(
        count <= max,
        "at most {TOTAL_MAX} monitors total on this computer ({physical} physical + up to {max} virtual; got {count} virtual)"
    );
    Ok(count)
}

fn clamp_count(count: u8, current_virtual: u8) -> Result<u8> {
    clamp_count_for_physical(count, physical_monitor_count(current_virtual))
}

#[cfg(any(windows, target_os = "linux"))]
pub(super) fn status_max(virtual_count: u8) -> u8 {
    allowed_virtual_max(virtual_count)
}

fn default_mode(index: u8) -> VirtualDisplayInfo {
    VirtualDisplayInfo {
        index,
        width: 1920,
        height: 1080,
        hz: 60,
    }
}

fn sync_modes(saved: &mut Saved) {
    saved.modes.truncate(saved.count as usize);
    while saved.modes.len() < saved.count as usize {
        let index = saved.modes.len() as u8;
        saved.modes.push(default_mode(index));
    }
    for (i, mode) in saved.modes.iter_mut().enumerate() {
        mode.index = i as u8;
    }
}

/// Whether this build reports virtual-display support in probe replies.
pub fn supported() -> bool {
    cfg!(any(windows, target_os = "linux"))
}

/// Whether a PnP friendly name is Computer Link's IddCx device (not Parsec / foreign VDDs).
#[cfg(any(windows, test))]
pub(crate) fn is_vdd_friendly_name(name: &str) -> bool {
    let n = name.trim();
    if n.is_empty() || n.to_ascii_lowercase().contains("parsec") {
        return false;
    }
    let lower = n.to_ascii_lowercase();
    lower == "computer link virtual display"
        || lower.contains("computerlink_idd")
        || lower.contains("computerlinkidd")
}

pub fn status() -> VirtualDisplayState {
    platform_status(load_saved())
}

/// Re-apply a saved virtual-display count after the host process starts.
///
/// The Windows device holder does not remember `SETCOUNT` across restarts.
/// This does not install a missing driver and does not ask for administrator
/// permission; Add does that when the user asks for a display.
pub fn restore_saved() {
    let saved = load_saved();
    if saved.count == 0 {
        return;
    }
    if let Err(e) = platform_restore(&saved) {
        log::warn!("could not restore virtual displays: {e:#}");
    }
}

pub fn execute(command: VirtualDisplayCommand) -> Result<VirtualDisplayState> {
    match command {
        VirtualDisplayCommand::Status => Ok(status()),
        VirtualDisplayCommand::Install => {
            platform_install()?;
            let saved = load_saved();
            if saved.count > 0 {
                platform_apply(&saved)?;
            }
            Ok(status())
        }
        VirtualDisplayCommand::SetCount { count } => {
            let mut saved = load_saved();
            let count = clamp_count(count, saved.count)?;
            let previous = saved.clone();
            saved.count = count;
            sync_modes(&mut saved);
            store_saved(&saved)?;
            if let Err(e) = platform_apply(&saved) {
                // Do not leave a desired count that the host rejected (e.g. VDD missing).
                let _ = store_saved(&previous);
                return Err(e);
            }
            Ok(status())
        }
        VirtualDisplayCommand::SetMode {
            index,
            width,
            height,
            hz,
        } => {
            ensure!(width >= 640 && height >= 480, "resolution is too small");
            ensure!(
                (30..=240).contains(&hz),
                "refresh rate must be between 30 and 240 Hz"
            );
            let mut saved = load_saved();
            ensure!(
                (index as usize) < saved.count as usize,
                "virtual display {index} is not active (count is {})",
                saved.count
            );
            if let Some(mode) = saved.modes.get_mut(index as usize) {
                mode.width = width;
                mode.height = height;
                mode.hz = hz;
            }
            store_saved(&saved)?;
            platform_apply(&saved)?;
            Ok(status())
        }
        VirtualDisplayCommand::SetGpu { name } => {
            let mut saved = load_saved();
            saved.gpu = name.trim().to_owned();
            store_saved(&saved)?;
            platform_apply(&saved)?;
            Ok(status())
        }
    }
}

fn platform_status(saved: Saved) -> VirtualDisplayState {
    #[cfg(windows)]
    {
        windows::status(saved)
    }
    #[cfg(target_os = "linux")]
    {
        linux::status(saved)
    }
    #[cfg(target_os = "macos")]
    {
        macos::status(saved)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = saved;
        VirtualDisplayState {
            message: "Virtual displays are not supported on this OS.".into(),
            ..VirtualDisplayState::default()
        }
    }
}

fn platform_restore(saved: &Saved) -> Result<()> {
    #[cfg(windows)]
    {
        windows::restore(saved)
    }
    #[cfg(not(windows))]
    {
        let _ = saved;
        Ok(())
    }
}

fn platform_apply(saved: &Saved) -> Result<()> {
    #[cfg(windows)]
    {
        windows::apply(saved)
    }
    #[cfg(target_os = "linux")]
    {
        linux::apply(saved)
    }
    #[cfg(target_os = "macos")]
    {
        macos::apply(saved)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = saved;
        bail!("Virtual displays are not supported on this OS.")
    }
}

fn platform_install() -> Result<()> {
    #[cfg(windows)]
    {
        windows::install()
    }
    #[cfg(target_os = "linux")]
    {
        linux::install()
    }
    #[cfg(target_os = "macos")]
    {
        macos::install()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        bail!("Virtual displays are not supported on this OS.")
    }
}

/// CLI entry for `cl monitors virtual …`.
#[derive(clap::Subcommand, Debug)]
pub enum Command {
    /// Show virtual display status on this computer or a remote host.
    Status {
        /// Tailscale device name. Omit for this computer.
        device: Option<String>,
        #[arg(long, default_value_t = crate::proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Install the Computer Link Windows virtual display driver (no-op prep on Linux).
    Install {
        device: Option<String>,
        #[arg(long, default_value_t = crate::proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Set how many virtual displays are active (0–4).
    SetCount {
        count: u8,
        device: Option<String>,
        #[arg(long, default_value_t = crate::proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Add one virtual display (host total stays at most four monitors).
    Add {
        device: Option<String>,
        #[arg(long, default_value_t = crate::proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Remove one virtual display.
    Remove {
        device: Option<String>,
        #[arg(long, default_value_t = crate::proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Choose the render GPU by DXGI / adapter name (Windows).
    SetGpu {
        name: String,
        device: Option<String>,
        #[arg(long, default_value_t = crate::proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
}

impl Command {
    pub async fn run(self) -> Result<()> {
        let state = match self {
            Self::Status { device, port } => {
                request(device.as_deref(), port, VirtualDisplayCommand::Status).await?
            }
            Self::Install { device, port } => {
                request(device.as_deref(), port, VirtualDisplayCommand::Install).await?
            }
            Self::SetCount {
                count,
                device,
                port,
            } => {
                request(
                    device.as_deref(),
                    port,
                    VirtualDisplayCommand::SetCount { count },
                )
                .await?
            }
            Self::Add { device, port } => add_one(device.as_deref(), port).await?,
            Self::Remove { device, port } => remove_one(device.as_deref(), port).await?,
            Self::SetGpu { name, device, port } => {
                request(
                    device.as_deref(),
                    port,
                    VirtualDisplayCommand::SetGpu { name },
                )
                .await?
            }
        };
        print_state(&state);
        Ok(())
    }
}

/// Add one virtual display on this computer or a remote host.
pub(crate) async fn add_one(device: Option<&str>, port: u16) -> Result<VirtualDisplayState> {
    let state = request(device, port, VirtualDisplayCommand::Status).await?;
    if state.count >= state.max {
        bail!(
            "already at {}/{} virtual displays ({} monitors total on this computer)",
            state.count,
            state.max,
            TOTAL_MAX
        );
    }
    request(
        device,
        port,
        VirtualDisplayCommand::SetCount {
            count: state.count + 1,
        },
    )
    .await
}

/// Remove one virtual display on this computer or a remote host.
pub(crate) async fn remove_one(device: Option<&str>, port: u16) -> Result<VirtualDisplayState> {
    let state = request(device, port, VirtualDisplayCommand::Status).await?;
    if state.count == 0 {
        bail!("no virtual displays to remove");
    }
    request(
        device,
        port,
        VirtualDisplayCommand::SetCount {
            count: state.count - 1,
        },
    )
    .await
}

fn print_state(state: &VirtualDisplayState) {
    println!(
        "supported={} installed={} count={}/{} gpu={}",
        state.supported,
        state.installed,
        state.count,
        state.max,
        if state.gpu.is_empty() {
            "(default)"
        } else {
            state.gpu.as_str()
        }
    );
    for display in &state.displays {
        println!(
            "  [{}] {}x{}@{}Hz",
            display.index, display.width, display.height, display.hz
        );
    }
    if !state.message.is_empty() {
        println!("{}", state.message);
    }
}

/// Run a virtual-display command on this computer or a remote host.
pub(crate) async fn request(
    device: Option<&str>,
    port: u16,
    command: VirtualDisplayCommand,
) -> Result<VirtualDisplayState> {
    match device {
        None => execute(command),
        Some(device) => request_remote(device, port, command).await,
    }
}

async fn request_remote(
    device: &str,
    port: u16,
    command: VirtualDisplayCommand,
) -> Result<VirtualDisplayState> {
    use std::time::Duration;

    use crate::proto::{Reply, Request};

    let (addr, _) = crate::client::resolve(device, port).await?;
    match crate::peer::call_tailscale(
        addr,
        Request::VirtualDisplay(command),
        Duration::from_secs(60),
        b"virtual display done",
    )
    .await
    {
        Ok(Some(Reply::VirtualDisplayState(state))) => Ok(state),
        Ok(Some(Reply::Refused(reason))) => bail!("{reason}"),
        _ => bail!(
            "No virtual-display reply from {addr}. Update Computer Link on the host if it is old."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_virtual_shrinks_with_physical_screens() {
        assert_eq!(max_virtual_for_physical(0), 4);
        assert_eq!(max_virtual_for_physical(1), 3);
        assert_eq!(max_virtual_for_physical(3), 1);
        assert_eq!(max_virtual_for_physical(4), 0);
        assert_eq!(max_virtual_for_physical(6), 0);
    }

    #[test]
    fn clamp_rejects_virtuals_past_total_cap() {
        assert!(clamp_count_for_physical(1, 3).is_ok());
        assert!(clamp_count_for_physical(2, 3).is_err());
        assert!(clamp_count_for_physical(0, 4).is_ok());
        assert!(clamp_count_for_physical(1, 4).is_err());
        assert!(clamp_count_for_physical(4, 0).is_ok());
        assert!(clamp_count_for_physical(5, 0).is_err());
    }

    #[test]
    fn sync_modes_fills_defaults() {
        let mut saved = Saved {
            count: 3,
            gpu: String::new(),
            modes: vec![default_mode(0)],
        };
        sync_modes(&mut saved);
        assert_eq!(saved.modes.len(), 3);
        assert_eq!(saved.modes[2].width, 1920);
    }

    #[test]
    fn accepts_computer_link_virtual_display_names() {
        assert!(is_vdd_friendly_name("Computer Link Virtual Display"));
        assert!(is_vdd_friendly_name("ComputerLink_Idd"));
        assert!(is_vdd_friendly_name("ComputerLinkIdd"));
    }

    #[test]
    fn rejects_parsec_foreign_vdd_and_generic_adapters() {
        assert!(!is_vdd_friendly_name("Parsec Virtual Display Adapter"));
        assert!(!is_vdd_friendly_name("Virtual Display Adapter"));
        assert!(!is_vdd_friendly_name("Virtual Display Driver"));
        assert!(!is_vdd_friendly_name("MikeTheTech Virtual Display Driver"));
        assert!(!is_vdd_friendly_name(""));
    }
}
