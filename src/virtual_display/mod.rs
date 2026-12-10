//! GPU-backed virtual monitors (dummy displays) for headless remote gaming.

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

mod extend_plan;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(any(windows, target_os = "linux")))]
mod unsupported;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_extend;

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
    /// Backend driver/tooling is installed.
    pub installed: bool,
    pub count: u8,
    /// Max virtual displays allowed right now (TOTAL_MAX minus physical screens).
    pub max: u8,
    /// Selected render GPU name when known.
    pub gpu: String,
    pub displays: Vec<VirtualDisplayInfo>,
    /// Short status for people. Nothing may read it to find something out;
    /// that is what `placements` is for.
    pub message: String,
    /// Where each display ended up. Travels as the extension after
    /// `Reply::VirtualDisplayState`, so it isn't part of that message.
    #[serde(skip)]
    pub placements: Vec<VirtualPlacement>,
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
            placements: Vec::new(),
        }
    }
}

impl VirtualDisplayState {
    pub fn placement(&self, index: u8) -> Option<&VirtualPlacement> {
        self.placements.iter().find(|p| p.index == index)
    }

    /// The virtual display that is the screen or topology path called `name`.
    pub fn at(&self, name: &str) -> Option<&VirtualPlacement> {
        if name.is_empty() {
            return None;
        }
        self.placements
            .iter()
            .find(|p| p.screen.eq_ignore_ascii_case(name) || p.path.eq_ignore_ascii_case(name))
    }
}

/// Where one virtual display is on its host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualPlacement {
    pub index: u8,
    /// Its name in the host's list of screens. Empty while it is off.
    pub screen: String,
    /// Its path in the host's display topology. Empty when it isn't there.
    pub path: String,
    /// Why it isn't there, when it isn't.
    pub note: String,
}

/// The extension after `Reply::VirtualDisplayState`. Older hosts send none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualPlacements(pub Vec<VirtualPlacement>);

/// What the person asked for, and what each platform needs to remember to
/// change it later.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    count: u8,
    gpu: String,
    modes: Vec<VirtualDisplayInfo>,
    /// Linux: the video output each display uses, in the order of `modes`.
    outputs: Vec<SavedOutput>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct SavedOutput {
    name: String,
    /// Why the driver did not turn it on, when it did not.
    note: String,
}

/// What a platform does to put virtual displays on its desktop.
trait Backend {
    fn supported(&self) -> bool;
    fn installed(&self) -> bool;
    fn install(&self) -> Result<()>;
    /// Makes the desktop match `saved`, recording in it what a later change
    /// needs. Must not ask for administrator permission when `count` is zero.
    fn apply(&self, saved: &mut Saved) -> Result<()>;
    /// Where each display in `saved` is now, in the order of `saved.modes`.
    fn placements(&self, saved: &Saved) -> Vec<VirtualPlacement>;
    fn gpu(&self, saved: &Saved) -> String;
    /// What to tell the person when no display needs explaining.
    fn hint(&self, saved: &Saved) -> String;
}

#[cfg(target_os = "linux")]
fn backend() -> impl Backend {
    linux::Linux::new()
}

#[cfg(windows)]
fn backend() -> impl Backend {
    windows::Windows
}

#[cfg(not(any(windows, target_os = "linux")))]
fn backend() -> impl Backend {
    unsupported::Unsupported
}

/// The virtual displays of one computer: the file that says what was asked
/// for, and the platform that does it.
struct Manager<B> {
    file: PathBuf,
    backend: B,
    /// How many screens this computer has, virtual ones included.
    screens: fn() -> usize,
}

impl<B: Backend> Manager<B> {
    fn load(&self) -> Saved {
        std::fs::read(&self.file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn store(&self, saved: &Saved) -> Result<()> {
        if let Some(parent) = self.file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&self.file, serde_json::to_vec_pretty(saved)?)?;
        Ok(())
    }

    fn status(&self) -> VirtualDisplayState {
        let saved = self.load();
        let supported = self.backend.supported();
        let placements = if supported {
            self.backend.placements(&saved)
        } else {
            Vec::new()
        };
        VirtualDisplayState {
            supported,
            installed: self.backend.installed(),
            count: saved.count,
            max: self.room(&placements),
            gpu: self.backend.gpu(&saved),
            message: message(&placements).unwrap_or_else(|| self.backend.hint(&saved)),
            displays: saved.modes,
            placements,
        }
    }

    /// How many virtual displays fit beside the physical screens. Only a
    /// virtual display that is on takes a place in the list of screens.
    fn room(&self, placements: &[VirtualPlacement]) -> u8 {
        let on = placements.iter().filter(|p| !p.screen.is_empty()).count();
        let physical = (self.screens)().saturating_sub(on);
        TOTAL_MAX.saturating_sub(u8::try_from(physical).unwrap_or(u8::MAX))
    }

    /// Saves `wanted` and applies it. When that fails, the old wish stays.
    fn change(&self, mut wanted: Saved) -> Result<VirtualDisplayState> {
        sync_modes(&mut wanted);
        self.backend.apply(&mut wanted)?;
        self.store(&wanted)?;
        Ok(self.status())
    }

    fn execute(&self, command: VirtualDisplayCommand) -> Result<VirtualDisplayState> {
        let saved = self.load();
        match command {
            VirtualDisplayCommand::Status => Ok(self.status()),
            VirtualDisplayCommand::Install => {
                self.backend.install()?;
                if saved.count > 0 {
                    return self.change(saved);
                }
                Ok(self.status())
            }
            VirtualDisplayCommand::SetCount { count } => {
                let max = self.room(&self.backend.placements(&saved));
                // Going down is always allowed, even from past the limit.
                ensure!(
                    count <= max || count < saved.count,
                    "this computer can have {TOTAL_MAX} monitors in all, which leaves room for {max} virtual"
                );
                self.change(Saved { count, ..saved })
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
                let mut saved = saved;
                let count = saved.count;
                let mode = saved
                    .modes
                    .get_mut(index as usize)
                    .filter(|_| index < count)
                    .with_context(|| {
                        format!("there is no virtual display {}", index.saturating_add(1))
                    })?;
                (mode.width, mode.height, mode.hz) = (width, height, hz);
                self.change(saved)
            }
            VirtualDisplayCommand::SetGpu { name } => self.change(Saved {
                gpu: name.trim().to_owned(),
                ..saved
            }),
        }
    }

    /// Puts the saved displays back on the desktop.
    fn restore(&self) -> Result<()> {
        let mut saved = self.load();
        if saved.count == 0 || !self.backend.installed() {
            return Ok(());
        }
        self.backend.apply(&mut saved)?;
        self.store(&saved)
    }
}

/// The notes of the displays that are not on the desktop.
fn message(placements: &[VirtualPlacement]) -> Option<String> {
    let notes: Vec<String> = placements
        .iter()
        .filter(|p| !p.note.is_empty())
        .map(|p| format!("Virtual {}: {}", p.index.saturating_add(1), p.note))
        .collect();
    (!notes.is_empty()).then(|| notes.join(" "))
}

fn manager() -> Result<Manager<impl Backend>> {
    Ok(Manager {
        file: crate::settings::data_dir()?.join("virtual-display.json"),
        backend: backend(),
        screens: || crate::displays::list().len(),
    })
}

/// Whether the display at this topology path is a virtual one.
#[cfg(target_os = "linux")]
pub(crate) fn owned_outputs() -> Vec<String> {
    let saved = manager().map(|manager| manager.load()).unwrap_or_default();
    saved
        .outputs
        .into_iter()
        .map(|output| output.name)
        .collect()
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

/// Puts the saved virtual displays back when the host process starts. It does
/// not install a missing driver or ask for administrator permission; Add does
/// that. Displays come back once per sign-in, so one that was switched off by
/// hand stays off when an update restarts the host.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub fn restore_saved() {
    #[cfg(target_os = "linux")]
    if !linux::first_start_since_sign_in() {
        return;
    }
    if let Err(e) = manager().and_then(|manager| manager.restore()) {
        log::warn!("could not restore virtual displays: {e:#}");
    }
}

pub fn execute(command: VirtualDisplayCommand) -> Result<VirtualDisplayState> {
    manager()?.execute(command)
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
            "  [{}] {}x{}@{}Hz {}",
            display.index,
            display.width,
            display.height,
            display.hz,
            match state.placement(display.index) {
                Some(p) if !p.screen.is_empty() => p.screen.as_str(),
                Some(_) => "off",
                None => "",
            }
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
    let (addr, _) = crate::client::resolve(device, port).await?;
    request_at(addr, command).await
}

/// Run a virtual-display command on the host at `addr`.
pub(crate) async fn request_at(
    addr: SocketAddr,
    command: VirtualDisplayCommand,
) -> Result<VirtualDisplayState> {
    use crate::proto::{Reply, Request};

    let reply = crate::peer::call_tailscale_with::<VirtualPlacements>(
        addr,
        Request::VirtualDisplay(command),
        std::time::Duration::from_secs(60),
        b"virtual display done",
    )
    .await?;
    match reply {
        Some((Reply::VirtualDisplayState(state), VirtualPlacements(placements))) => {
            Ok(VirtualDisplayState {
                placements,
                ..state
            })
        }
        Some((Reply::Refused(reason), _)) => bail!("{reason}"),
        _ => bail!(
            "No virtual-display reply from {addr}. Update Computer Link on the host if it is old."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A platform that puts displays where it is told, or refuses.
    #[derive(Default)]
    struct Fake {
        refuse: bool,
        applied: std::cell::RefCell<Vec<Saved>>,
    }

    impl Backend for Fake {
        fn supported(&self) -> bool {
            true
        }
        fn installed(&self) -> bool {
            true
        }
        fn install(&self) -> Result<()> {
            Ok(())
        }
        fn apply(&self, saved: &mut Saved) -> Result<()> {
            ensure!(!self.refuse, "refused");
            self.applied.borrow_mut().push(saved.clone());
            Ok(())
        }
        fn placements(&self, saved: &Saved) -> Vec<VirtualPlacement> {
            saved
                .modes
                .iter()
                .map(|mode| VirtualPlacement {
                    index: mode.index,
                    note: "no driver".into(),
                    ..VirtualPlacement::default()
                })
                .collect()
        }
        fn gpu(&self, saved: &Saved) -> String {
            saved.gpu.clone()
        }
        fn hint(&self, _: &Saved) -> String {
            "hint".into()
        }
    }

    fn manager_in(dir: &std::path::Path, refuse: bool) -> Manager<Fake> {
        Manager {
            file: dir.join("virtual-display.json"),
            backend: Fake {
                refuse,
                ..Fake::default()
            },
            screens: || 1,
        }
    }

    #[test]
    fn a_waiting_display_does_not_hide_a_physical_screen() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager_in(dir.path(), false);
        let state = manager
            .execute(VirtualDisplayCommand::SetCount { count: 1 })
            .unwrap();
        // One monitor and one display the driver has not turned on: three
        // places, not four.
        assert_eq!((state.count, state.max), (1, 3));
        assert_eq!(state.message, "Virtual 1: no driver");

        let on = [VirtualPlacement {
            screen: "DP-0".into(),
            ..VirtualPlacement::default()
        }];
        let two_screens = Manager {
            screens: || 2,
            ..manager_in(dir.path(), false)
        };
        assert_eq!(two_screens.room(&on), 3, "it is one of the two screens");
    }

    #[test]
    fn the_limit_counts_physical_screens() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager_in(dir.path(), false);
        let set = |count| manager.execute(VirtualDisplayCommand::SetCount { count });
        assert!(set(4).is_err());
        assert!(set(3).is_ok());

        // Plugging monitors in can leave too many. Taking one away still works.
        let full = Manager {
            screens: || 4,
            ..manager_in(dir.path(), false)
        };
        assert!(
            full.execute(VirtualDisplayCommand::SetCount { count: 2 })
                .is_ok()
        );
    }

    #[test]
    fn a_refused_change_keeps_what_was_saved() {
        let dir = tempfile::tempdir().unwrap();
        manager_in(dir.path(), false)
            .execute(VirtualDisplayCommand::SetCount { count: 1 })
            .unwrap();
        let refusing = manager_in(dir.path(), true);
        let before = refusing.load();
        let mode = VirtualDisplayCommand::SetMode {
            index: 0,
            width: 2560,
            height: 1440,
            hz: 60,
        };
        assert!(refusing.execute(mode).is_err());
        assert!(
            refusing
                .execute(VirtualDisplayCommand::SetCount { count: 2 })
                .is_err()
        );
        assert_eq!(refusing.load(), before);
    }

    #[test]
    fn restoring_applies_only_when_something_was_saved() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager_in(dir.path(), false);
        manager.restore().unwrap();
        assert!(manager.backend.applied.borrow().is_empty());
        manager
            .execute(VirtualDisplayCommand::SetCount { count: 2 })
            .unwrap();
        manager.restore().unwrap();
        assert_eq!(manager.backend.applied.borrow().len(), 2);
    }

    #[test]
    fn placements_travel_beside_the_state_not_in_it() {
        let state = VirtualDisplayState {
            count: 1,
            placements: vec![VirtualPlacement {
                screen: "DP-0".into(),
                path: "DP-0".into(),
                ..VirtualPlacement::default()
            }],
            ..VirtualDisplayState::default()
        };
        let bare = VirtualDisplayState {
            placements: Vec::new(),
            ..state.clone()
        };
        // An older host and launcher know only the bare message.
        let bytes = postcard::to_stdvec(&state).unwrap();
        assert_eq!(bytes, postcard::to_stdvec(&bare).unwrap());
        assert_eq!(state.at("dp-0").map(|p| p.index), Some(0));
        assert!(state.at("").is_none());
    }

    #[test]
    fn sync_modes_fills_defaults() {
        let mut saved = Saved {
            count: 3,
            modes: vec![default_mode(0)],
            ..Saved::default()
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
