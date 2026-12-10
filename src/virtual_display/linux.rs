//! Linux virtual displays: a video output with no monitor on it, turned on in
//! the running X session.
//!
//! The outputs Computer Link turned on are saved by name, so a later change
//! reaches the same ones. An output is only ever switched off when it is one
//! of those and no real monitor has been plugged into it since.
//!
//! NVIDIA's driver refuses new modes while X is running. For it, this writes
//! an Xorg snippet and the monitor description (EDID) it points at, and the
//! display's note says how to finish.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail, ensure};

use super::{Backend, Saved, SavedOutput, VirtualDisplayInfo, VirtualPlacement};
use crate::randr::{self, Output};

/// The X server, or a stand-in for one in tests.
pub(super) trait Outputs {
    fn read(&self) -> Result<Vec<Output>>;
    fn change(&self, args: &[String]) -> Result<()>;
}

pub(super) struct XServer;

impl Outputs for XServer {
    fn read(&self) -> Result<Vec<Output>> {
        randr::read(false)
    }

    fn change(&self, args: &[String]) -> Result<()> {
        randr::change(args)
    }
}

pub(super) struct Linux<X = XServer> {
    pub x: X,
    pub nvidia: bool,
}

impl Linux {
    pub(super) fn new() -> Self {
        Self {
            x: XServer,
            nvidia: PathBuf::from("/proc/driver/nvidia/version").exists(),
        }
    }
}

impl<X: Outputs> Backend for Linux<X> {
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
        let before = self.x.read()?;
        let chosen = choose(&saved.outputs, &before, saved.count as usize)?;

        let mut failed = None;
        for old in &saved.outputs {
            if chosen.contains(&old.name) {
                continue;
            }
            if let Some(output) = before.iter().find(|o| o.name == old.name)
                && output.on()
                && is_virtual(output)
                && let Err(e) = self.x.change(&strings(&["--output", &old.name, "--off"]))
            {
                failed = Some(e.context("could not turn the removed display off"));
            }
        }
        if let Some(e) = failed {
            return Err(e);
        }

        let live = self.x.read()?;
        let mut edge = randr::right_edge(&live);
        let mut outputs = Vec::with_capacity(chosen.len());
        for (mode, name) in saved.modes.iter().zip(&chosen) {
            let output = live.iter().find(|o| o.name == *name);
            let note = match self.turn_on(output, name, mode, edge) {
                Ok(()) => {
                    if !output.is_some_and(Output::on) {
                        edge = edge.saturating_add(mode.width as i32);
                    }
                    String::new()
                }
                // The display stays as it was, so the old wish has to as well.
                Err(e) if output.is_some_and(Output::on) && !self.nvidia => {
                    return Err(e.context("the graphics driver refused that resolution"));
                }
                Err(e) => self.refusal(&e),
            };
            outputs.push(SavedOutput {
                name: name.clone(),
                note,
            });
        }
        saved.outputs = outputs;
        if self.nvidia {
            write_nvidia_files(saved, &live)?;
        }
        Ok(())
    }

    fn placements(&self, saved: &Saved) -> Vec<VirtualPlacement> {
        let live = self.x.read().unwrap_or_default();
        saved
            .modes
            .iter()
            .enumerate()
            .map(|(i, mode)| {
                let chosen = saved.outputs.get(i);
                let output = chosen
                    .and_then(|chosen| live.iter().find(|o| o.name == chosen.name))
                    .filter(|output| is_virtual(output));
                let on = output.is_some_and(Output::on);
                // Topology lists an output that is off only once it has a mode.
                let listed = output.is_some_and(|o| o.on() || o.connected || !o.modes.is_empty());
                let name = match chosen {
                    Some(chosen) if listed => chosen.name.clone(),
                    _ => String::new(),
                };
                let note = match chosen {
                    Some(chosen) if !chosen.note.is_empty() => chosen.note.clone(),
                    _ if listed => String::new(),
                    _ => "Not turned on yet. Add it again, or change its resolution.".into(),
                };
                VirtualPlacement {
                    index: mode.index,
                    screen: if on { name.clone() } else { String::new() },
                    path: name,
                    note,
                }
            })
            .collect()
    }

    fn gpu(&self, _saved: &Saved) -> String {
        static GPU: OnceLock<String> = OnceLock::new();
        GPU.get_or_init(|| detect_gpu().unwrap_or_default()).clone()
    }

    fn hint(&self, _saved: &Saved) -> String {
        String::new()
    }
}

impl<X: Outputs> Linux<X> {
    /// Puts `mode` on the output called `name`, to the right of the desktop
    /// when it is off and where it already is when it is on.
    fn turn_on(
        &self,
        output: Option<&Output>,
        name: &str,
        mode: &VirtualDisplayInfo,
        edge: i32,
    ) -> Result<()> {
        let wanted = mode_name(mode);
        if output
            .and_then(|output| output.area.as_ref())
            .is_some_and(|area| area.mode.name == wanted)
        {
            return Ok(());
        }
        // A connected display brings its own modes, which need no adding.
        let own = output.and_then(|output| {
            output
                .modes
                .iter()
                .find(|m| {
                    m.name == wanted
                        || (output.connected
                            && !m.interlaced
                            && m.width == mode.width
                            && m.height == mode.height
                            && m.hz.round() as u32 == mode.hz)
                })
                .cloned()
        });
        let mut args = strings(&["--output", name, "--mode"]);
        match own {
            Some(own) => {
                args.push(own.name);
                if own.hz > 0.0 {
                    args.extend(["--rate".into(), format!("{:.2}", own.hz)]);
                }
            }
            None => {
                let mut new = strings(&["--newmode", &wanted]);
                new.extend(modeline(mode));
                // The mode may be left over from another output.
                let _ = self.x.change(&new);
                self.x.change(&strings(&["--addmode", name, &wanted]))?;
                args.push(wanted);
            }
        }
        if !output.is_some_and(Output::on) {
            args.extend(["--pos".into(), format!("{edge}x0")]);
        }
        self.x.change(&args)
    }

    /// Why a display could not be turned on, for the person who asked for it.
    fn refusal(&self, error: &anyhow::Error) -> String {
        log::warn!("could not turn a virtual display on: {error:#}");
        if self.nvidia {
            let file = snippet_path()
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            return format!(
                "NVIDIA's driver can't add a display while you are signed in. To finish, run \
                 `sudo cp {file} /etc/X11/xorg.conf.d/` on that computer, then sign out and back in."
            );
        }
        format!("The graphics driver refused it: {error:#}")
    }
}

/// Whether this is the first time the host starts since the person signed in.
/// The runtime folder is emptied when they sign out.
pub(super) fn first_start_since_sign_in() -> bool {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return false;
    };
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(PathBuf::from(dir).join("computer-link-displays-restored"))
        .is_ok()
}

/// Whether nothing real is plugged into an `output` Computer Link uses. Some
/// drivers call an output connected once it is on, with no monitor described
/// on it. A real monitor describes itself.
fn is_virtual(output: &Output) -> bool {
    !output.connected || output.edid.is_empty() || output.edid.get(8..10) == Some(&MAKER[..])
}

/// The outputs to use for `count` displays: the ones already in use, then
/// free ones.
fn choose(saved: &[SavedOutput], live: &[Output], count: usize) -> Result<Vec<String>> {
    let mut chosen: Vec<String> = saved
        .iter()
        .filter(|saved| live.iter().any(|o| o.name == saved.name && is_virtual(o)))
        .map(|saved| saved.name.clone())
        .take(count)
        .collect();
    let mut free: Vec<&Output> = live
        .iter()
        .filter(|o| !o.connected && !o.on() && !chosen.contains(&o.name))
        .filter_map(|o| Some((rank(&o.name)?, o)))
        .map(|(_, o)| o)
        .collect();
    free.sort_by_key(|o| rank(&o.name));
    let room = chosen.len() + free.len();
    ensure!(
        room >= count,
        "this computer has {room} video output{} free for virtual displays, and {count} were asked for",
        if room == 1 { "" } else { "s" }
    );
    for output in free.into_iter().take(count - chosen.len()) {
        chosen.push(output.name.clone());
    }
    Ok(chosen)
}

/// Which outputs to try first. A laptop's own panel is never one of them.
fn rank(name: &str) -> Option<u8> {
    let name = name.to_ascii_uppercase();
    if ["EDP", "LVDS", "DSI"]
        .iter()
        .any(|panel| name.starts_with(panel))
    {
        return None;
    }
    Some(
        if name.starts_with("DP") || name.starts_with("DISPLAYPORT") {
            0
        } else if name.starts_with("HDMI") {
            1
        } else {
            2
        },
    )
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

/// The name for a mode Computer Link adds. The rate is part of it, because
/// the X server tells modes apart by name.
pub(super) fn mode_name(mode: &VirtualDisplayInfo) -> String {
    format!("{}x{}_{}", mode.width, mode.height, mode.hz)
}

/// Blanking for both the `xrandr` modeline and the EDID, so they agree.
const H_BLANK: u32 = 160;
const V_BLANK: u32 = 45;
/// Offset from the picture and width of each sync pulse.
const H_SYNC: (u32, u32) = (48, 32);
const V_SYNC: (u32, u32) = (3, 5);

fn pixel_clock_khz(mode: &VirtualDisplayInfo) -> u32 {
    let pixels = u64::from(mode.width + H_BLANK) * u64::from(mode.height + V_BLANK);
    u32::try_from(pixels * u64::from(mode.hz) / 1000).unwrap_or(u32::MAX)
}

fn modeline(mode: &VirtualDisplayInfo) -> Vec<String> {
    let (w, h) = (mode.width, mode.height);
    let mut tokens = vec![format!("{:.2}", f64::from(pixel_clock_khz(mode)) / 1000.0)];
    tokens.extend(
        [
            w,
            w + H_SYNC.0,
            w + H_SYNC.0 + H_SYNC.1,
            w + H_BLANK,
            h,
            h + V_SYNC.0,
            h + V_SYNC.0 + V_SYNC.1,
            h + V_BLANK,
        ]
        .map(|n| n.to_string()),
    );
    tokens
}

fn managed_dir() -> Result<PathBuf> {
    Ok(crate::settings::data_dir()?.join("virtual-display"))
}

fn snippet_path() -> Result<PathBuf> {
    Ok(managed_dir()?
        .join("xorg.conf.d")
        .join("90-computer-link-virtual-display.conf"))
}

/// Writes the EDID for each display and the Xorg snippet that names them, or
/// removes the snippet when there are none.
fn write_nvidia_files(saved: &Saved, live: &[Output]) -> Result<()> {
    let path = snippet_path()?;
    let edids = managed_dir()?.join("edid");
    if saved.outputs.is_empty() {
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir_all(&edids);
        return Ok(());
    }
    fs::create_dir_all(path.parent().context("no snippet folder")?)?;
    fs::create_dir_all(&edids)?;
    let mut custom = String::new();
    for (mode, output) in saved.modes.iter().zip(&saved.outputs) {
        let file = edids.join(format!("{}.bin", output.name));
        fs::write(&file, edid(mode)?).with_context(|| format!("write {}", file.display()))?;
        custom.push_str(&format!(
            "    Option \"CustomEDID\" \"{}:{}\"\n",
            output.name,
            file.display()
        ));
    }
    // ConnectedMonitor replaces the driver's own list, so a real monitor left
    // out of it would be blank after the next sign-in.
    let mut monitors: Vec<&str> = live
        .iter()
        .filter(|o| o.connected)
        .map(|o| o.name.as_str())
        .collect();
    for output in &saved.outputs {
        if !monitors.contains(&output.name.as_str()) {
            monitors.push(&output.name);
        }
    }
    let monitors = monitors.join(", ");
    let bus = nvidia_bus_id()
        .map(|id| format!("    BusID \"{id}\"\n"))
        .unwrap_or_default();
    fs::write(
        &path,
        format!(
            "# Written by Computer Link. Copy into /etc/X11/xorg.conf.d/, then sign out and back in.\n\
             Section \"Device\"\n\
             \x20   Identifier \"ComputerLinkVirtual\"\n\
             \x20   Driver \"nvidia\"\n\
             {bus}\
             \x20   Option \"AllowEmptyInitialConfiguration\" \"true\"\n\
             \x20   Option \"ConnectedMonitor\" \"{monitors}\"\n\
             {custom}\
             EndSection\n"
        ),
    )?;
    Ok(())
}

/// NVIDIA `BusID` for the Device section (`PCI:37:0:0` style).
fn nvidia_bus_id() -> Option<String> {
    let output = Command::new("nvidia-xconfig")
        .arg("--query-gpu-info")
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            let line = line.trim();
            line.strip_prefix("PCI BusID :")
                .or_else(|| line.strip_prefix("BusID :"))
                .map(|id| id.trim().to_owned())
        })
}

fn detect_gpu() -> Option<String> {
    let output = Command::new("lspci").arg("-nn").output().ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find(|line| line.contains("VGA") || line.contains("3D"))
        .map(|line| line.trim().to_owned())
}

/// Bytes 8 and 9 of an EDID: its maker. These mark a monitor as ours.
const MAKER: [u8; 2] = [0x0d, 0xec];

/// A monitor description offering `mode` and nothing else.
fn edid(mode: &VirtualDisplayInfo) -> Result<[u8; 128]> {
    let clock = pixel_clock_khz(mode) / 10;
    let Ok(clock) = u16::try_from(clock) else {
        bail!(
            "{}×{} at {} Hz is more than a monitor description can ask for",
            mode.width,
            mode.height,
            mode.hz
        );
    };
    let mut edid = [0u8; 128];
    edid[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
    edid[8..10].copy_from_slice(&MAKER);
    edid[10] = 1;
    edid[12] = mode.index.saturating_add(1);
    edid[16..20].copy_from_slice(&[1, 34, 1, 4]);
    // Digital, 8 bits a color; 52 × 29 cm; gamma 2.2; sRGB colors and the
    // first timing is the preferred one.
    edid[20..25].copy_from_slice(&[0xa0, 52, 29, 120, 0x06]);
    edid[25..35].copy_from_slice(&[0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54]);
    // No standard timings.
    edid[38..54].fill(0x01);

    let (w, h) = (mode.width, mode.height);
    let low = |n: u32| (n & 0xff) as u8;
    let high = |a: u32, b: u32| ((((a >> 8) & 0xf) << 4) | ((b >> 8) & 0xf)) as u8;
    edid[54..56].copy_from_slice(&clock.to_le_bytes());
    edid[56..59].copy_from_slice(&[low(w), low(H_BLANK), high(w, H_BLANK)]);
    edid[59..62].copy_from_slice(&[low(h), low(V_BLANK), high(h, V_BLANK)]);
    edid[62..66].copy_from_slice(&[
        low(H_SYNC.0),
        low(H_SYNC.1),
        ((V_SYNC.0 << 4) | V_SYNC.1) as u8,
        0,
    ]);
    let (wide, tall) = (520u32, 290u32);
    edid[66..69].copy_from_slice(&[low(wide), low(tall), high(wide, tall)]);
    edid[71] = 0x1a;

    edid[72..77].copy_from_slice(&[0, 0, 0, 0xfc, 0]);
    edid[77..90].copy_from_slice(b"Computer Link");
    for unused in [90, 108] {
        edid[unused + 3] = 0x10;
    }
    let sum = edid[..127].iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
    edid[127] = sum.wrapping_neg();
    Ok(edid)
}

#[cfg(test)]
pub(super) mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::randr::{Area, Mode};

    /// An X server with a few outputs, that does what `xrandr` would.
    pub(in crate::virtual_display) struct FakeX {
        outputs: RefCell<Vec<Output>>,
        refuses_modes: bool,
    }

    impl Outputs for FakeX {
        fn read(&self) -> Result<Vec<Output>> {
            Ok(self.outputs.borrow().clone())
        }

        fn change(&self, args: &[String]) -> Result<()> {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let mut outputs = self.outputs.borrow_mut();
            let find =
                |name: &str| -> Option<usize> { outputs.iter().position(|o| o.name == name) };
            match args[..] {
                ["--newmode", ..] => Ok(()),
                ["--addmode", output, mode] => {
                    ensure!(!self.refuses_modes, "BadMatch");
                    let at = find(output).context("no output")?;
                    outputs[at].modes.push(Mode {
                        name: mode.into(),
                        ..Mode::default()
                    });
                    Ok(())
                }
                ["--output", output, "--off"] => {
                    let at = find(output).context("no output")?;
                    outputs[at].area = None;
                    Ok(())
                }
                ["--output", output, "--mode", mode, ref rest @ ..] => {
                    let at = find(output).context("no output")?;
                    let found = outputs[at]
                        .modes
                        .iter()
                        .find(|m| m.name == mode)
                        .context("cannot find mode")?
                        .clone();
                    let size = mode.split('_').next().unwrap();
                    let (w, h) = size.split_once('x').unwrap();
                    let x = rest
                        .iter()
                        .position(|a| *a == "--pos")
                        .map(|i| rest[i + 1].split_once('x').unwrap().0.parse().unwrap());
                    let was = outputs[at].area.as_ref().map_or(0, |area| area.x);
                    outputs[at].area = Some(Area {
                        x: x.unwrap_or(was),
                        y: 0,
                        width: w.parse().unwrap(),
                        height: h.parse().unwrap(),
                        mode: found,
                    });
                    Ok(())
                }
                _ => bail!("unexpected xrandr {args:?}"),
            }
        }
    }

    impl FakeX {
        fn area(&self, name: &str) -> Option<(i32, u32)> {
            let outputs = self.outputs.borrow();
            let area = outputs.iter().find(|o| o.name == name)?.area.as_ref()?;
            Some((area.x, area.width))
        }
    }

    fn real(name: &str) -> Output {
        Output {
            name: name.into(),
            connected: true,
            area: Some(Area {
                width: 1920,
                height: 1080,
                ..Area::default()
            }),
            edid: vec![0; 128],
            ..Output::default()
        }
    }

    fn empty(name: &str) -> Output {
        Output {
            name: name.into(),
            ..Output::default()
        }
    }

    pub(in crate::virtual_display) fn fake(refuses_modes: bool) -> Linux<FakeX> {
        Linux {
            x: FakeX {
                outputs: RefCell::new(vec![
                    real("HDMI-0"),
                    empty("eDP-1"),
                    empty("HDMI-1"),
                    empty("DP-0"),
                    empty("DP-1"),
                ]),
                refuses_modes,
            },
            nvidia: false,
        }
    }

    fn wish(count: u8, saved: Saved) -> Saved {
        let mut saved = Saved { count, ..saved };
        super::super::sync_modes(&mut saved);
        saved
    }

    fn names(saved: &Saved) -> Vec<&str> {
        saved.outputs.iter().map(|o| o.name.as_str()).collect()
    }

    #[test]
    fn a_display_takes_a_free_output_beside_the_desktop() {
        let linux = fake(false);
        let mut saved = wish(1, Saved::default());
        linux.apply(&mut saved).unwrap();
        assert_eq!(names(&saved), ["DP-0"]);
        assert_eq!(linux.x.area("DP-0"), Some((1920, 1920)));
        let placed = linux.placements(&saved);
        assert_eq!(placed[0].screen, "DP-0");
        assert_eq!(placed[0].note, "");
    }

    #[test]
    fn a_second_display_leaves_the_first_where_it_is() {
        let linux = fake(false);
        let mut saved = wish(1, Saved::default());
        linux.apply(&mut saved).unwrap();
        let mut saved = wish(2, saved);
        linux.apply(&mut saved).unwrap();
        assert_eq!(names(&saved), ["DP-0", "DP-1"]);
        assert_eq!(linux.x.area("DP-0"), Some((1920, 1920)));
        assert_eq!(linux.x.area("DP-1"), Some((3840, 1920)));
    }

    #[test]
    fn a_new_resolution_reaches_a_display_that_is_on() {
        let linux = fake(false);
        let mut saved = wish(1, Saved::default());
        linux.apply(&mut saved).unwrap();
        saved.modes[0].width = 2560;
        saved.modes[0].height = 1440;
        linux.apply(&mut saved).unwrap();
        assert_eq!(linux.x.area("DP-0"), Some((1920, 2560)));
    }

    #[test]
    fn removing_a_display_turns_its_output_off() {
        let linux = fake(false);
        let mut saved = wish(2, Saved::default());
        linux.apply(&mut saved).unwrap();
        let mut saved = wish(1, saved);
        linux.apply(&mut saved).unwrap();
        assert_eq!(names(&saved), ["DP-0"]);
        assert!(linux.x.area("DP-0").is_some());
        assert_eq!(linux.x.area("DP-1"), None);
    }

    #[test]
    fn a_monitor_plugged_into_a_saved_output_is_never_turned_off() {
        let linux = fake(false);
        let mut saved = wish(1, Saved::default());
        linux.apply(&mut saved).unwrap();
        // Someone plugs a monitor into DP-0.
        linux.x.outputs.borrow_mut()[3] = real("DP-0");
        assert_eq!(linux.placements(&saved)[0].screen, "");

        let mut saved = wish(0, saved);
        linux.apply(&mut saved).unwrap();
        assert!(linux.x.area("DP-0").is_some(), "the real monitor stays on");
        assert!(saved.outputs.is_empty());
    }

    #[test]
    fn our_own_monitor_description_still_counts_as_virtual() {
        // After an NVIDIA sign-in the output reads as connected, with our EDID.
        let mode = super::super::default_mode(0);
        let ours = Output {
            edid: edid(&mode).unwrap().to_vec(),
            ..real("DP-0")
        };
        assert!(is_virtual(&ours));
        let blank = Output {
            edid: Vec::new(),
            ..real("DP-0")
        };
        assert!(is_virtual(&blank), "a driver that only echoes being on");
        assert!(!is_virtual(&real("DP-0")));
    }

    #[test]
    fn a_refusal_is_explained() {
        let linux = fake(true);
        let mut saved = wish(1, Saved::default());
        linux.apply(&mut saved).unwrap();
        let placed = linux.placements(&saved);
        assert_eq!(
            (placed[0].screen.as_str(), placed[0].path.as_str()),
            ("", "")
        );
        assert!(placed[0].note.contains("BadMatch"), "{}", placed[0].note);
    }

    #[test]
    fn a_display_switched_off_by_hand_is_listed_without_a_note() {
        let linux = fake(false);
        let mut saved = wish(1, Saved::default());
        linux.apply(&mut saved).unwrap();
        linux
            .x
            .change(&strings(&["--output", "DP-0", "--off"]))
            .unwrap();
        let placed = linux.placements(&saved);
        assert_eq!(placed[0].path, "DP-0");
        assert_eq!(
            (placed[0].screen.as_str(), placed[0].note.as_str()),
            ("", "")
        );
    }

    #[test]
    fn asking_for_more_than_there_are_outputs_says_so() {
        let linux = fake(false);
        let mut saved = wish(4, Saved::default());
        // DP-0, DP-1 and HDMI-1; never the laptop's own panel.
        let error = linux.apply(&mut saved).unwrap_err().to_string();
        assert!(error.contains("3 video outputs free"), "{error}");
        assert_eq!(linux.x.area("DP-0"), None);
    }

    #[test]
    fn edid_adds_up_and_matches_the_modeline() {
        let mode = VirtualDisplayInfo {
            index: 0,
            width: 2560,
            height: 1440,
            hz: 144,
        };
        let edid = edid(&mode).unwrap();
        assert_eq!(edid.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)), 0);
        let clock = u16::from_le_bytes([edid[54], edid[55]]);
        assert_eq!(
            modeline(&mode)[0],
            format!("{:.2}", f64::from(pixel_clock_khz(&mode)) / 1000.0)
        );
        assert_eq!(u32::from(clock), pixel_clock_khz(&mode) / 10);
        assert!(super::edid(&VirtualDisplayInfo { hz: 240, ..mode }).is_err());
    }

    #[test]
    fn modeline_is_1080p60() {
        assert_eq!(
            modeline(&super::super::default_mode(0)).join(" "),
            "140.40 1920 1968 2000 2080 1080 1083 1088 1125"
        );
    }
}
