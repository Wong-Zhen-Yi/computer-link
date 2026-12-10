#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

//! Pure `xrandr` query parsing and the commands that enable one virtual output.
//!
//! The Linux host runs these commands. The argument lists stay here so tests
//! can check them on every platform.

use super::VirtualDisplayInfo;

pub(super) struct RandrOutput {
    pub name: String,
    pub active: bool,
    pub x: i32,
    pub width: u32,
}

pub(super) fn parse_xrandr_outputs(text: &str) -> Vec<RandrOutput> {
    let mut outputs = Vec::new();
    for line in text.lines() {
        if line.starts_with([' ', '\t']) || line.starts_with("Screen ") {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(state) = parts.next() else {
            continue;
        };
        if state != "connected" && state != "disconnected" {
            continue;
        }
        let mut width = 0u32;
        let mut x = 0i32;
        for token in parts {
            if let Some((w, _, origin, _)) = parse_geometry(token) {
                width = w;
                x = origin;
                break;
            }
        }
        outputs.push(RandrOutput {
            name: name.to_string(),
            active: state == "connected" && width > 0,
            x,
            width,
        });
    }
    outputs
}

fn parse_geometry(token: &str) -> Option<(u32, u32, i32, i32)> {
    let x_at = token.find('x')?;
    let width: u32 = token[..x_at].parse().ok()?;
    let rest = &token[x_at + 1..];
    let sign = rest.find(['+', '-'])?;
    let height: u32 = rest[..sign].parse().ok()?;
    let rest = &rest[sign..];
    let second = rest[1..].find(['+', '-'])? + 1;
    let x: i32 = rest[..second].parse().ok()?;
    let y: i32 = rest[second..].parse().ok()?;
    Some((width, height, x, y))
}

pub(super) fn output_is_active(outputs: &[RandrOutput], name: &str) -> bool {
    outputs
        .iter()
        .any(|output| output.name == name && output.active)
}

pub(super) fn right_edge(outputs: &[RandrOutput]) -> i32 {
    outputs
        .iter()
        .filter(|output| output.active)
        .map(|output| output.x.saturating_add(output.width as i32))
        .max()
        .unwrap_or(0)
}

/// `virtual-outputs: 0=DP-0:connected,1=HDMI-0:pending`
pub(super) fn virtual_outputs_line(forced: &[String], live: &[RandrOutput]) -> String {
    if forced.is_empty() {
        return "virtual-outputs: none".into();
    }
    let parts: Vec<String> = forced
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let state = if output_is_active(live, name) {
                "connected"
            } else {
                "pending"
            };
            format!("{index}={name}:{state}")
        })
        .collect();
    format!("virtual-outputs: {}", parts.join(","))
}

fn modeline_tokens(width: u32, height: u32, hz: u32) -> Vec<String> {
    let h_blank = 160u32;
    let v_blank = 45u32;
    let h_total = width.saturating_add(h_blank);
    let v_total = height.saturating_add(v_blank);
    let hz = hz.max(1);
    let clock = f64::from(h_total) * f64::from(v_total) * f64::from(hz) / 1_000_000.0;
    let h_sync_start = width.saturating_add(48);
    let h_sync_end = h_sync_start.saturating_add(32).min(h_total);
    let v_sync_start = height.saturating_add(3);
    let v_sync_end = v_sync_start.saturating_add(5).min(v_total);
    vec![
        format!("{clock:.2}"),
        width.to_string(),
        h_sync_start.to_string(),
        h_sync_end.to_string(),
        h_total.to_string(),
        height.to_string(),
        v_sync_start.to_string(),
        v_sync_end.to_string(),
        v_total.to_string(),
    ]
}

/// `xrandr` argument lists that add one mode and place it at `origin_x`.
pub(super) fn enable_commands(
    output: &str,
    mode: &VirtualDisplayInfo,
    origin_x: i32,
) -> Vec<Vec<String>> {
    let name = format!("{}x{}_{}", mode.width, mode.height, mode.hz.max(1));
    let mut newmode = vec!["--newmode".into(), name.clone()];
    newmode.extend(modeline_tokens(mode.width, mode.height, mode.hz));
    vec![
        newmode,
        vec!["--addmode".into(), output.to_string(), name.clone()],
        vec![
            "--output".into(),
            output.to_string(),
            "--mode".into(),
            name,
            "--pos".into(),
            format!("{origin_x}x0"),
        ],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enable_commands_add_a_mode_and_place_the_output() {
        let mode = VirtualDisplayInfo {
            index: 0,
            width: 1920,
            height: 1080,
            hz: 60,
        };
        let commands = enable_commands("DP-0", &mode, 1920);
        assert_eq!(commands.len(), 3);
        assert_eq!(commands[0][0], "--newmode");
        assert_eq!(commands[0][1], "1920x1080_60");
        assert_eq!(commands[0][2], "140.40");
        assert_eq!(
            commands[1],
            vec![
                "--addmode".to_string(),
                "DP-0".to_string(),
                "1920x1080_60".to_string()
            ]
        );
        assert_eq!(
            commands[2],
            vec![
                "--output".to_string(),
                "DP-0".to_string(),
                "--mode".to_string(),
                "1920x1080_60".to_string(),
                "--pos".to_string(),
                "1920x0".to_string(),
            ]
        );
    }

    #[test]
    fn xrandr_query_marks_a_sized_output_active() {
        let text = "\
Screen 0: minimum 8 x 8, current 3840 x 1080, maximum 32767 x 32767
HDMI-0 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 530mm x 290mm
DP-0 connected 1920x1080+1920+0 (normal left inverted right x axis y axis) 530mm x 290mm
DP-1 disconnected (normal left inverted right x axis y axis)
";
        let outputs = parse_xrandr_outputs(text);
        assert!(output_is_active(&outputs, "HDMI-0"));
        assert!(output_is_active(&outputs, "DP-0"));
        assert!(!output_is_active(&outputs, "DP-1"));
        assert_eq!(right_edge(&outputs), 3840);
        assert_eq!(
            virtual_outputs_line(&["DP-0".into(), "DP-1".into()], &outputs),
            "virtual-outputs: 0=DP-0:connected,1=DP-1:pending"
        );
    }
}
