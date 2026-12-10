//! Choose Monitor on Linux, over X11.

use anyhow::{Context, Result, bail, ensure};

use super::engine::Desktop;
use super::{DisplayModeInfo, DisplayPosition, TopologyMonitor};
use crate::randr::{self, Mode, Output};

#[derive(Default)]
pub struct Here;

impl Desktop for Here {
    type Layout = Vec<Output>;

    fn read(&mut self, refresh: bool) -> Result<Vec<TopologyMonitor>> {
        Ok(listed(refresh)?
            .iter()
            .enumerate()
            .map(|(i, (output, ours))| to_topology(output, *ours, i as u32 + 1))
            .collect())
    }

    fn layout(&mut self) -> Result<Vec<Output>> {
        randr::read(false)
    }

    fn select(&mut self, paths: &[String]) -> Result<bool> {
        let outputs = outputs()?;
        match select_args(&outputs, paths)? {
            Some(args) => randr::change(&args).map(|()| true),
            None => Ok(false),
        }
    }

    fn arrange(&mut self, positions: &[DisplayPosition]) -> Result<bool> {
        match arrange_args(&outputs()?, positions)? {
            Some(args) => randr::change(&args).map(|()| true),
            None => Ok(false),
        }
    }

    fn set_mode(&mut self, path: &str, mode: &DisplayModeInfo) -> Result<bool> {
        match mode_args(&outputs()?, path, mode)? {
            Some(args) => randr::change(&args).map(|()| true),
            None => Ok(false),
        }
    }

    fn restore(&mut self, before: &Vec<Output>) -> Result<()> {
        let args = restore_args(before, &randr::read(false)?);
        ensure!(!args.is_empty(), "there is no layout to go back to");
        randr::change(&args)
    }

    fn identify(&mut self) -> Result<String> {
        Ok(if outputs()?.iter().any(Output::on) {
            "Identify highlights layout numbers in Choose Monitor.".into()
        } else {
            "No displays to identify.".into()
        })
    }

    fn open_settings(&mut self) -> Result<()> {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_ascii_uppercase();
        let mut apps = [
            ("GNOME", &["gnome-control-center", "display"][..]),
            ("KDE", &["systemsettings", "kcm_kscreen"][..]),
            ("KDE", &["systemsettings5", "kcm_kscreen"][..]),
            ("XFCE", &["xfce4-display-settings"][..]),
            ("MATE", &["mate-display-properties"][..]),
            ("CINNAMON", &["cinnamon-settings", "display"][..]),
        ];
        // Another desktop's app may be installed, start, and refuse to run.
        apps.sort_by_key(|(for_desktop, _)| !desktop.contains(for_desktop));
        for (_, command) in apps {
            if std::process::Command::new(command[0])
                .args(&command[1..])
                .spawn()
                .is_ok()
            {
                return Ok(());
            }
        }
        bail!("Could not open a display settings app on this Linux desktop.")
    }
}

/// Displays a person would call connected, and whether each is a virtual one.
/// A virtual display's output has no monitor on it, so X calls it
/// disconnected; it is listed while it is on, and once it has a mode to come
/// back with.
fn listed(probe: bool) -> Result<Vec<(Output, bool)>> {
    let ours = crate::virtual_display::owned_outputs();
    Ok(randr::read(probe)?
        .into_iter()
        .filter_map(|output| {
            let ours = !output.connected && ours.contains(&output.name);
            let shown = output.connected || output.on() || (ours && !output.modes.is_empty());
            shown.then_some((output, ours))
        })
        .collect())
}

fn outputs() -> Result<Vec<Output>> {
    Ok(listed(false)?
        .into_iter()
        .map(|(output, _)| output)
        .collect())
}

fn to_topology(output: &Output, ours: bool, number: u32) -> TopologyMonitor {
    let mut modes: Vec<DisplayModeInfo> = Vec::new();
    for mode in &output.modes {
        let info = mode_info(mode);
        if !modes.contains(&info) {
            modes.push(info);
        }
    }
    let native = preferred(output);
    let area = output.area.clone().unwrap_or_default();
    TopologyMonitor {
        path: output.name.clone(),
        capture_name: output.name.clone(),
        label: output.name.clone(),
        connection: if ours { "" } else { connection(&output.name) }.into(),
        number,
        active: output.on(),
        primary: output.primary,
        x: area.x,
        y: area.y,
        width: area.width,
        height: area.height,
        hz: area.mode.hz.round() as u32,
        native_width: native.map_or(area.width, |mode| mode.width),
        native_height: native.map_or(area.height, |mode| mode.height),
        modes,
    }
}

fn connection(name: &str) -> &'static str {
    if name.starts_with("HDMI") {
        "HDMI"
    } else if name.starts_with("DP") || name.starts_with("DisplayPort") {
        "DisplayPort"
    } else if name.starts_with("eDP") || name.starts_with("LVDS") {
        "Internal"
    } else {
        ""
    }
}

fn mode_info(mode: &Mode) -> DisplayModeInfo {
    DisplayModeInfo {
        width: mode.width,
        height: mode.height,
        hz: mode.hz.round() as u32,
        interlaced: mode.interlaced,
    }
}

fn preferred(output: &Output) -> Option<&Mode> {
    output
        .preferred
        .and_then(|at| output.modes.get(at))
        .or_else(|| {
            output
                .modes
                .iter()
                .max_by_key(|mode| u64::from(mode.width) * u64::from(mode.height))
        })
}

fn push(args: &mut Vec<String>, more: &[&str]) {
    args.extend(more.iter().map(|arg| (*arg).to_owned()));
}

fn push_mode(args: &mut Vec<String>, mode: &Mode) {
    push(args, &["--mode", &mode.name]);
    if mode.hz > 0.0 {
        push(args, &["--rate", &format!("{:.2}", mode.hz)]);
    }
}

/// Turns on exactly `paths`. `None` when they already are.
fn select_args(outputs: &[Output], paths: &[String]) -> Result<Option<Vec<String>>> {
    ensure!(!paths.is_empty(), "Enable at least one display.");
    let wanted = |output: &Output| paths.iter().any(|p| p.eq_ignore_ascii_case(&output.name));
    for path in paths {
        ensure!(
            outputs.iter().any(|o| o.name.eq_ignore_ascii_case(path)),
            "Display {path} is not connected."
        );
    }
    if outputs.iter().all(|output| output.on() == wanted(output)) {
        return Ok(None);
    }
    let mut args = Vec::new();
    let mut edge = randr::right_edge(outputs);
    for output in outputs {
        match (output.on(), wanted(output)) {
            (true, false) => push(&mut args, &["--output", &output.name, "--off"]),
            (false, true) => {
                let mode = preferred(output)
                    .with_context(|| format!("{} offers no resolution.", output.name))?;
                push(&mut args, &["--output", &output.name]);
                push_mode(&mut args, mode);
                // Without a place it would land on top of the first display.
                push(&mut args, &["--pos", &format!("{edge}x0")]);
                edge = edge.saturating_add(mode.width as i32);
            }
            _ => {}
        }
    }
    Ok(Some(args))
}

/// Moves displays. `None` when they are already there.
fn arrange_args(outputs: &[Output], positions: &[DisplayPosition]) -> Result<Option<Vec<String>>> {
    ensure!(!positions.is_empty(), "No displays to move.");
    // The X screen starts at (0, 0); what matters is where displays are from
    // each other.
    let left = positions.iter().map(|p| p.x).min().unwrap_or(0);
    let top = positions.iter().map(|p| p.y).min().unwrap_or(0);
    let mut args = Vec::new();
    let mut moved = false;
    for to in positions {
        let area = outputs
            .iter()
            .find(|output| output.name == to.path)
            .and_then(|output| output.area.as_ref())
            .with_context(|| format!("Display {} is not active.", to.path))?;
        let (x, y) = (to.x - left, to.y - top);
        moved |= (area.x, area.y) != (x, y);
        push(
            &mut args,
            &["--output", &to.path, "--pos", &format!("{x}x{y}")],
        );
    }
    Ok(moved.then_some(args))
}

/// Changes one display's mode. `None` when it already has it.
fn mode_args(
    outputs: &[Output],
    path: &str,
    wanted: &DisplayModeInfo,
) -> Result<Option<Vec<String>>> {
    let output = outputs
        .iter()
        .find(|output| output.name == path)
        .context("This display is no longer connected.")?;
    let area = output
        .area
        .as_ref()
        .context("This display is no longer active.")?;
    if mode_info(&area.mode) == *wanted {
        return Ok(None);
    }
    let mode = output
        .modes
        .iter()
        .find(|mode| mode_info(mode) == *wanted)
        .with_context(|| {
            format!("That resolution and refresh rate are not available on {path}.")
        })?;
    let mut args = Vec::new();
    push(&mut args, &["--output", path]);
    push_mode(&mut args, mode);
    push(&mut args, &["--pos", &format!("{}x{}", area.x, area.y)]);
    Ok(Some(args))
}

/// Goes from `now` back to `before`. Displays unplugged since are left out.
fn restore_args(before: &[Output], now: &[Output]) -> Vec<String> {
    let mut args = Vec::new();
    for output in before {
        let Some(current) = now.iter().find(|o| o.name == output.name) else {
            continue;
        };
        match &output.area {
            Some(area) => {
                push(&mut args, &["--output", &output.name]);
                if !area.mode.name.is_empty() {
                    push_mode(&mut args, &area.mode);
                }
                push(&mut args, &["--pos", &format!("{}x{}", area.x, area.y)]);
                if output.primary {
                    push(&mut args, &["--primary"]);
                }
            }
            None if current.on() => push(&mut args, &["--output", &output.name, "--off"]),
            None => {}
        }
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::randr::Area;

    fn mode(name: &str, width: u32, height: u32, hz: f64) -> Mode {
        Mode {
            name: name.into(),
            width,
            height,
            hz,
            interlaced: false,
        }
    }

    fn output(name: &str, at: Option<i32>) -> Output {
        let modes = vec![
            mode("1920x1080", 1920, 1080, 60.0),
            mode("1920x1080", 1920, 1080, 59.94),
            mode("1920x1080", 1920, 1080, 120.0),
            mode("1280x720", 1280, 720, 60.0),
        ];
        Output {
            name: name.into(),
            connected: true,
            primary: name == "HDMI-0",
            preferred: Some(0),
            area: at.map(|x| Area {
                x,
                y: 0,
                width: 1920,
                height: 1080,
                mode: modes[0].clone(),
            }),
            modes,
            ..Output::default()
        }
    }

    fn position(path: &str, x: i32) -> DisplayPosition {
        DisplayPosition {
            path: path.into(),
            x,
            y: 0,
        }
    }

    fn line(args: Option<Vec<String>>) -> String {
        args.expect("something to change").join(" ")
    }

    #[test]
    fn a_display_turned_on_goes_beside_the_others() {
        let outputs = [
            output("HDMI-0", Some(0)),
            output("DP-0", None),
            output("DP-1", None),
        ];
        let paths = ["HDMI-0".to_owned(), "dp-0".to_owned(), "DP-1".to_owned()];
        assert_eq!(
            line(select_args(&outputs, &paths).unwrap()),
            "--output DP-0 --mode 1920x1080 --rate 60.00 --pos 1920x0 \
             --output DP-1 --mode 1920x1080 --rate 60.00 --pos 3840x0"
        );
    }

    #[test]
    fn a_display_turned_off_leaves_the_others_alone() {
        let outputs = [output("HDMI-0", Some(0)), output("DP-0", Some(1920))];
        assert_eq!(
            line(select_args(&outputs, &["HDMI-0".to_owned()]).unwrap()),
            "--output DP-0 --off"
        );
        assert!(
            select_args(&outputs, &["HDMI-0".into(), "DP-0".into()])
                .unwrap()
                .is_none()
        );
        assert!(select_args(&outputs, &[]).is_err());
        assert!(select_args(&outputs, &["DP-9".into()]).is_err());
    }

    #[test]
    fn a_display_dragged_left_of_the_first_keeps_the_screen_at_the_origin() {
        let outputs = [output("HDMI-0", Some(0)), output("DP-0", Some(1920))];
        let left = [position("HDMI-0", 0), position("DP-0", -1920)];
        assert_eq!(
            line(arrange_args(&outputs, &left).unwrap()),
            "--output HDMI-0 --pos 1920x0 --output DP-0 --pos 0x0"
        );
        // Once there, the same drag changes nothing.
        let there = [output("HDMI-0", Some(1920)), output("DP-0", Some(0))];
        assert!(arrange_args(&there, &left).unwrap().is_none());
    }

    #[test]
    fn a_mode_is_chosen_by_size_and_rate() {
        let outputs = [output("HDMI-0", Some(0))];
        let wanted = |hz| DisplayModeInfo {
            width: 1920,
            height: 1080,
            hz,
            interlaced: false,
        };
        assert_eq!(
            line(mode_args(&outputs, "HDMI-0", &wanted(120)).unwrap()),
            "--output HDMI-0 --mode 1920x1080 --rate 120.00 --pos 0x0"
        );
        assert!(
            mode_args(&outputs, "HDMI-0", &wanted(60))
                .unwrap()
                .is_none()
        );
        assert!(mode_args(&outputs, "HDMI-0", &wanted(75)).is_err());
    }

    #[test]
    fn restore_names_the_mode_a_virtual_display_had() {
        let mut virt = output("DP-0", Some(1920));
        virt.area.as_mut().unwrap().mode = mode("2560x1440_60", 2560, 1440, 60.0);
        let before = [
            output("HDMI-0", Some(0)),
            virt.clone(),
            output("DP-1", None),
        ];
        let now = [
            output("HDMI-0", Some(0)),
            output("DP-0", None),
            output("DP-1", Some(0)),
        ];
        assert_eq!(
            restore_args(&before, &now).join(" "),
            "--output HDMI-0 --mode 1920x1080 --rate 60.00 --pos 0x0 --primary \
             --output DP-0 --mode 2560x1440_60 --rate 60.00 --pos 1920x0 \
             --output DP-1 --off"
        );
        // Unplugged since: nothing to put back.
        assert_eq!(restore_args(&[virt], &[]), Vec::<String>::new());
    }

    #[test]
    fn rates_that_round_the_same_are_listed_once() {
        let monitor = to_topology(&output("HDMI-0", Some(0)), false, 1);
        let rates: Vec<u32> = monitor
            .modes
            .iter()
            .filter(|mode| mode.width == 1920)
            .map(|mode| mode.hz)
            .collect();
        assert_eq!(rates, [60, 120]);
        assert_eq!(monitor.connection, "HDMI");
    }

    /// Choose Monitor and virtual displays on a real X server that nobody is
    /// looking at. README "Tests" says how to start one.
    #[test]
    #[ignore = "changes the displays of a spare X server; see README"]
    fn on_a_spare_x_server() {
        use super::super::{DisplayCommand, DisplayState};
        use crate::virtual_display::{self, VirtualDisplayCommand};

        assert!(
            std::env::var_os("COMPUTER_LINK_SPARE_X").is_some(),
            "set COMPUTER_LINK_SPARE_X=1 once DISPLAY is a spare X server"
        );
        let topology = |command| super::super::execute(command).unwrap();
        let virtuals = |command| virtual_display::execute(command).unwrap();
        let at = |state: &DisplayState, path: &str| {
            let found = state.monitors.iter().find(|m| m.path == path);
            found.map(|m| (m.active, m.x, m.width, m.hz))
        };
        virtuals(VirtualDisplayCommand::SetCount { count: 0 });
        let start = topology(DisplayCommand::Refresh);
        let on = |state: &DisplayState| state.monitors.iter().filter(|m| m.active).count();
        assert_eq!(on(&start), 1, "one monitor to start with");
        let real = start.monitors[0].path.clone();

        let added = virtuals(VirtualDisplayCommand::SetCount { count: 1 });
        let placed = added.placements[0].clone();
        assert_eq!(placed.screen, placed.path, "{added:?}");
        assert_eq!(added.max, 3);
        let virt = placed.path;

        // A new resolution reaches a display that is already on.
        virtuals(VirtualDisplayCommand::SetMode {
            index: 0,
            width: 2560,
            height: 1440,
            hz: 60,
        });
        let state = topology(DisplayCommand::State);
        assert_eq!(at(&state, &virt), Some((true, 1920, 2560, 60)));

        // Dragged to the left of the real one, and undone.
        let left = |x| DisplayPosition {
            path: virt.clone(),
            x,
            y: 0,
        };
        let positions = vec![position(&real, 0), left(-2560)];
        let state = topology(DisplayCommand::Arrange { positions });
        assert!(state.pending.is_some());
        assert_eq!(at(&state, &virt).unwrap().1, 0);
        assert_eq!(at(&state, &real).unwrap().1, 2560);
        let state = topology(DisplayCommand::Revert);
        assert_eq!(at(&state, &virt), Some((true, 1920, 2560, 60)));
        assert_eq!(at(&state, &real).unwrap().1, 0);

        // Off, kept, and on again: still listed, with its resolution, beside
        // the other one.
        let paths = vec![real.clone()];
        topology(DisplayCommand::Selection { paths });
        let state = topology(DisplayCommand::Keep);
        assert!(!at(&state, &virt).unwrap().0);
        let status = virtuals(VirtualDisplayCommand::Status);
        assert_eq!((status.placements[0].screen.as_str(), status.max), ("", 3));
        let paths = vec![real.clone(), virt.clone()];
        topology(DisplayCommand::Selection { paths });
        let state = topology(DisplayCommand::Keep);
        assert_eq!(at(&state, &virt), Some((true, 1920, 2560, 60)));

        // Off, and back by itself.
        let paths = vec![real.clone()];
        topology(DisplayCommand::Selection { paths });
        std::thread::sleep(std::time::Duration::from_millis(15_500));
        let state = topology(DisplayCommand::Status);
        assert!(state.pending.is_none());
        assert_eq!(at(&state, &virt), Some((true, 1920, 2560, 60)));

        let gone = virtuals(VirtualDisplayCommand::SetCount { count: 0 });
        assert!(gone.placements.is_empty());
        assert_eq!(on(&topology(DisplayCommand::Refresh)), 1);
    }
}
