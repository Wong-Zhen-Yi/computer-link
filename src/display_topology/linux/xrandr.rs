//! Parse and apply display layouts through the `xrandr` CLI.

use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use super::super::{DisplayModeInfo, TopologyMonitor};

/// Connected (and optionally disconnected) RANDR outputs with modes.
#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    pub name: String,
    pub connected: bool,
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

/// Enough state to restore a layout after a manual change.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub outputs: Vec<Output>,
}

impl Snapshot {
    pub fn active_names(&self) -> Vec<String> {
        self.outputs
            .iter()
            .filter(|o| o.active)
            .map(|o| o.name.clone())
            .collect()
    }
}

/// `xrandr --query` into connected outputs (and disconnected for selection UI).
pub fn query() -> Result<Snapshot> {
    let output = Command::new("xrandr")
        .arg("--query")
        .output()
        .context("xrandr is not available")?;
    ensure!(
        output.status.success(),
        "xrandr failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(parse_query(&String::from_utf8_lossy(&output.stdout)))
}

/// Pure parser for unit tests.
pub fn parse_query(text: &str) -> Snapshot {
    let mut outputs = Vec::new();
    let mut current: Option<Output> = None;

    for line in text.lines() {
        if let Some(parsed) = parse_output_header(line) {
            if let Some(prev) = current.take() {
                outputs.push(prev);
            }
            current = Some(parsed);
            continue;
        }
        let Some(output) = current.as_mut() else {
            continue;
        };
        if !line.starts_with(' ') && !line.starts_with('\t') {
            continue;
        }
        if let Some((mode, rates)) = parse_mode_line(line) {
            for (hz, current_rate, preferred) in rates {
                let info = DisplayModeInfo {
                    width: mode.0,
                    height: mode.1,
                    hz,
                    interlaced: mode.2,
                };
                if current_rate {
                    output.hz = hz;
                }
                if preferred {
                    output.native_width = mode.0;
                    output.native_height = mode.1;
                }
                if !output.modes.iter().any(|m| m == &info) {
                    output.modes.push(info);
                }
            }
        }
    }
    if let Some(prev) = current.take() {
        outputs.push(prev);
    }
    // Prefer preferred mode as native when none marked with +.
    for output in &mut outputs {
        if output.native_width == 0 || output.native_height == 0 {
            if let Some(best) = output
                .modes
                .iter()
                .max_by_key(|m| (m.width as u64) * (m.height as u64))
            {
                output.native_width = best.width;
                output.native_height = best.height;
            } else if output.active {
                output.native_width = output.width;
                output.native_height = output.height;
            }
        }
    }
    Snapshot { outputs }
}

fn parse_output_header(line: &str) -> Option<Output> {
    // Headers look like: "HDMI-0 connected primary 1920x1080+0+0 (normal …)"
    // Mode lines are indented; Screen lines start with "Screen".
    if line.starts_with(' ') || line.starts_with('\t') || line.starts_with("Screen ") {
        return None;
    }
    let mut parts = line.split_whitespace();
    let name = parts.next()?.to_owned();
    let state = parts.next()?;
    let connected = state == "connected";
    let disconnected = state == "disconnected";
    if !connected && !disconnected {
        return None;
    }

    let mut primary = false;
    let mut geometry: Option<(u32, u32, i32, i32)> = None;
    for token in parts {
        if token == "primary" {
            primary = true;
            continue;
        }
        if let Some(geo) = parse_geometry(token) {
            geometry = Some(geo);
            continue;
        }
        if token.starts_with('(') {
            break;
        }
    }

    let (width, height, x, y, active) = match geometry {
        Some((w, h, x, y)) => (w, h, x, y, true),
        None => (0, 0, 0, 0, false),
    };

    Some(Output {
        name,
        connected,
        active: connected && active,
        primary,
        x,
        y,
        width,
        height,
        hz: 0,
        native_width: 0,
        native_height: 0,
        modes: Vec::new(),
    })
}

fn parse_geometry(token: &str) -> Option<(u32, u32, i32, i32)> {
    // 1920x1080+0+0 or 1920x1080+-100+20
    let x_at = token.find('x')?;
    let width: u32 = token[..x_at].parse().ok()?;
    let after_x = &token[x_at + 1..];
    let mut i = 0;
    let bytes = after_x.as_bytes();
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let height: u32 = after_x[..i].parse().ok()?;
    let (x, n) = parse_signed(&after_x[i..])?;
    let (y, _) = parse_signed(&after_x[i + n..])?;
    Some((width, height, x, y))
}

fn parse_signed(s: &str) -> Option<(i32, usize)> {
    // Geometry offsets use an explicit sign (`+0`, `-1920`). Accept `+-1920`
    // as a delimiter '+' before a negative value.
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let (num_start, mut i) = if bytes[0] == b'+' {
        if bytes.get(1) == Some(&b'-') {
            (1usize, 2usize) // "+-1920"
        } else if bytes.get(1).is_some_and(|b| b.is_ascii_digit()) {
            (1usize, 1usize) // "+1920" / "+0"
        } else {
            return None;
        }
    } else if bytes[0] == b'-' && bytes.get(1).is_some_and(|b| b.is_ascii_digit()) {
        (0usize, 1usize) // "-1920"
    } else {
        return None;
    };
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let value: i32 = s[num_start..i].parse().ok()?;
    Some((value, i))
}

type ModeSize = (u32, u32, bool);
type ModeRates = Vec<(u32, bool, bool)>;

fn parse_mode_line(line: &str) -> Option<(ModeSize, ModeRates)> {
    let trimmed = line.trim();
    let mut parts = trimmed.split_whitespace();
    let mode_tok = parts.next()?;
    let interlaced = mode_tok.ends_with('i');
    let mode_tok = mode_tok.trim_end_matches('i');
    let (w, h) = mode_tok.split_once('x')?;
    let width: u32 = w.parse().ok()?;
    let height: u32 = h.parse().ok()?;
    let mut rates: Vec<(u32, bool, bool)> = Vec::new();
    for tok in parts {
        // xrandr prints markers on the rate (`60.00*+`) or as their own
        // token right after it (`59.98 +`).
        if tok.chars().all(|c| c == '*' || c == '+') {
            if let Some(last) = rates.last_mut() {
                if tok.contains('*') {
                    last.1 = true;
                }
                if tok.contains('+') {
                    last.2 = true;
                }
            }
            continue;
        }
        let current = tok.contains('*');
        let preferred = tok.contains('+');
        let num = tok.trim_matches(|c| c == '*' || c == '+');
        // Rates are floats like 59.94; round to nearest Hz for the UI.
        let hz = num.parse::<f64>().ok()?.round() as u32;
        if hz == 0 {
            continue;
        }
        rates.push((hz, current, preferred));
    }
    if rates.is_empty() {
        return None;
    }
    Some(((width, height, interlaced), rates))
}

pub fn to_topology(outputs: &[Output]) -> Vec<TopologyMonitor> {
    let mut number = 0u32;
    outputs
        .iter()
        .filter(|o| o.connected) // Choose Monitor lists connected only (on or off).
        .map(|o| {
            number = number.saturating_add(1);
            TopologyMonitor {
                path: o.name.clone(),
                capture_name: o.name.clone(),
                label: o.name.clone(),
                connection: if o.name.starts_with("HDMI") {
                    "HDMI".into()
                } else if o.name.starts_with("DP") || o.name.starts_with("DisplayPort") {
                    "DisplayPort".into()
                } else if o.name.starts_with("eDP") || o.name.starts_with("LVDS") {
                    "Internal".into()
                } else {
                    String::new()
                },
                number,
                active: o.active,
                primary: o.primary,
                x: o.x,
                y: o.y,
                width: o.width,
                height: o.height,
                hz: o.hz,
                native_width: o.native_width,
                native_height: o.native_height,
                modes: o.modes.clone(),
            }
        })
        .collect()
}

/// Apply absolute positions; leave modes and which outputs are on unchanged.
pub fn apply_positions(positions: &[(String, i32, i32)]) -> Result<()> {
    let current = query()?;
    let mut args = Vec::new();
    for (path, x, y) in positions {
        let Some(output) = current.outputs.iter().find(|o| o.name == *path && o.active) else {
            bail!("Display {path} is not active.");
        };
        let _ = output;
        args.push("--output".into());
        args.push(path.clone());
        args.push("--pos".into());
        args.push(format!("{x}x{y}"));
    }
    ensure!(!args.is_empty(), "No displays to move.");
    run_xrandr(&args)
}

/// Turn on exactly `want_on` (must be connected); leave others that are connected off.
pub fn apply_selection(want_on: &[String]) -> Result<()> {
    ensure!(!want_on.is_empty(), "Enable at least one display.");
    let current = query()?;
    for name in want_on {
        ensure!(
            current
                .outputs
                .iter()
                .any(|o| o.connected && o.name == *name),
            "Display {name} is not connected."
        );
    }
    let mut args = Vec::new();
    for output in &current.outputs {
        if !output.connected {
            continue;
        }
        args.push("--output".into());
        args.push(output.name.clone());
        if want_on.iter().any(|n| n == &output.name) {
            if output.active {
                args.push("--pos".into());
                args.push(format!("{}x{}", output.x, output.y));
            } else {
                args.push("--auto".into());
            }
        } else {
            args.push("--off".into());
        }
    }
    run_xrandr(&args)
}

/// Change one active output's mode/rate; keep its position.
pub fn apply_mode(path: &str, width: u32, height: u32, hz: u32, interlaced: bool) -> Result<()> {
    let current = query()?;
    let output = current
        .outputs
        .iter()
        .find(|o| o.name == path && o.active)
        .ok_or_else(|| anyhow::anyhow!("Display {path} is not active."))?;
    ensure!(
        output.modes.iter().any(|m| m.width == width
            && m.height == height
            && m.hz == hz
            && m.interlaced == interlaced),
        "That resolution / refresh is not available on {path}."
    );
    let mode_name = if interlaced {
        format!("{width}x{height}i")
    } else {
        format!("{width}x{height}")
    };
    let args = [
        "--output".into(),
        path.to_owned(),
        "--mode".into(),
        mode_name,
        "--rate".into(),
        hz.to_string(),
        "--pos".into(),
        format!("{}x{}", output.x, output.y),
    ];
    run_xrandr(&args)
}

/// Restore a previous snapshot (modes, positions, on/off, primary).
pub fn restore(snapshot: &Snapshot) -> Result<()> {
    ensure!(
        snapshot.outputs.iter().any(|o| o.active),
        "Cannot restore an empty layout."
    );
    let mut args = Vec::new();
    for output in &snapshot.outputs {
        if !output.connected {
            continue;
        }
        args.push("--output".into());
        args.push(output.name.clone());
        if output.active {
            let mode_name = format!("{}x{}", output.width, output.height);
            args.push("--mode".into());
            args.push(mode_name);
            if output.hz > 0 {
                args.push("--rate".into());
                args.push(output.hz.to_string());
            }
            args.push("--pos".into());
            args.push(format!("{}x{}", output.x, output.y));
            if output.primary {
                args.push("--primary".into());
            }
        } else {
            args.push("--off".into());
        }
    }
    run_xrandr(&args)
}

fn run_xrandr(args: &[String]) -> Result<()> {
    let output = Command::new("xrandr")
        .args(args)
        .output()
        .context("xrandr is not available")?;
    if output.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&output.stderr);
    let out = String::from_utf8_lossy(&output.stdout);
    let detail = if !err.trim().is_empty() {
        err.trim()
    } else {
        out.trim()
    };
    bail!("xrandr {} failed: {detail}", args.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"Screen 0: minimum 8 x 8, current 5760 x 1080, maximum 32767 x 32767
HDMI-0 connected 1920x1080+0+0 (normal left inverted right x axis y axis) 0mm x 0mm
   3840x2160     59.98 +  59.94    50.00
   1920x1080    120.00   100.00    60.00*   60.00    59.94
DP-0 connected primary 1920x1080+3840+0 (normal left inverted right x axis y axis) 520mm x 290mm
   1920x1080     60.00*+
   640x480       59.94
DP-1 connected (normal left inverted right x axis y axis)
   1920x1080     60.00 +
DP-2 disconnected (normal left inverted right x axis y axis)
"#;

    #[test]
    fn parses_connected_active_and_disabled() {
        let snap = parse_query(SAMPLE);
        assert_eq!(snap.outputs.len(), 4);
        let hdmi = &snap.outputs[0];
        assert_eq!(hdmi.name, "HDMI-0");
        assert!(hdmi.connected && hdmi.active);
        assert_eq!(
            (hdmi.x, hdmi.y, hdmi.width, hdmi.height),
            (0, 0, 1920, 1080)
        );
        assert_eq!(hdmi.hz, 60);
        assert_eq!((hdmi.native_width, hdmi.native_height), (3840, 2160));
        assert!(hdmi.modes.iter().any(|m| m.width == 1920 && m.hz == 120));

        let dp = &snap.outputs[1];
        assert!(dp.primary);
        assert_eq!((dp.x, dp.y), (3840, 0));

        let off = &snap.outputs[2];
        assert!(off.connected && !off.active);
        assert_eq!(off.name, "DP-1");

        let disc = &snap.outputs[3];
        assert!(!disc.connected && !disc.active);
    }

    #[test]
    fn topology_lists_connected_only() {
        let snap = parse_query(SAMPLE);
        let monitors = to_topology(&snap.outputs);
        assert_eq!(monitors.len(), 3);
        assert_eq!(monitors[0].path, "HDMI-0");
        assert!(monitors[0].active);
        assert!(!monitors[2].active);
    }

    #[test]
    fn parses_negative_origin() {
        // Standard xrandr `%+d` form.
        let text =
            "HDMI-0 connected 1920x1080-1920+100 (normal left inverted right x axis y axis)\n";
        let snap = parse_query(text);
        assert_eq!(snap.outputs[0].x, -1920);
        assert_eq!(snap.outputs[0].y, 100);

        // Some tools emit a delimiter '+' before a negative offset.
        let alt =
            "HDMI-0 connected 1920x1080+-1920+100 (normal left inverted right x axis y axis)\n";
        let snap = parse_query(alt);
        assert_eq!(snap.outputs[0].x, -1920);
        assert_eq!(snap.outputs[0].y, 100);
    }
}
