//! Linux GPU-backed virtual displays via managed EDID / connector force.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::{Saved, VirtualDisplayInfo, VirtualDisplayState};

pub(super) fn status(saved: Saved) -> VirtualDisplayState {
    let connectors = drm_connectors();
    let forced = read_forced_connectors();
    let installed = managed_dir()
        .map(|dir| dir.join("edid").exists())
        .unwrap_or(false)
        || !forced.is_empty();
    let live = xrandr_outputs();
    let outputs = super::xrandr_mode::virtual_outputs_line(&forced, &live);
    let human = if !installed && saved.count == 0 {
        "No virtual displays yet. Use Add or `cl monitors virtual add` (NVIDIA hosts get an xorg.conf.d snippet; a session restart may be required).".to_string()
    } else if saved.count > 0 && forced.is_empty() {
        "Desired virtual displays are saved. Apply needs the managed EDID files and, for NVIDIA, an Xorg restart or re-login.".to_string()
    } else {
        format!(
            "DRM connectors: {}. Forced: {}.",
            if connectors.is_empty() {
                "none".to_string()
            } else {
                connectors.join(", ")
            },
            if forced.is_empty() {
                "none".to_string()
            } else {
                forced.join(", ")
            }
        )
    };
    let pending = forced
        .iter()
        .any(|name| !super::xrandr_mode::output_is_active(&live, name));
    let error = if pending {
        read_enable_error()
    } else {
        String::new()
    };
    if !pending {
        write_enable_error("");
    }
    let message = if error.is_empty() {
        format!("{human}\n{outputs}")
    } else {
        format!("{error}\n{human}\n{outputs}")
    };
    let max = super::status_max(saved.count);
    VirtualDisplayState {
        supported: true,
        installed,
        count: saved.count,
        max,
        gpu: detect_gpu().unwrap_or_default(),
        displays: saved.modes.clone(),
        message,
    }
}

pub(super) fn apply(saved: &Saved) -> Result<()> {
    let dir = managed_dir()?;
    let edid_dir = dir.join("edid");
    fs::create_dir_all(&edid_dir)?;
    // Clear previous EDID blobs we own.
    if edid_dir.is_dir() {
        for entry in fs::read_dir(&edid_dir)? {
            let entry = entry?;
            let _ = fs::remove_file(entry.path());
        }
    }
    let connectors = pick_connectors(saved.count as usize)?;
    for (mode, connector) in saved.modes.iter().zip(connectors.iter()) {
        let path = edid_dir.join(format!("{connector}.bin"));
        fs::write(&path, edid_for(mode)).with_context(|| format!("write {}", path.display()))?;
    }
    write_nvidia_snippet(saved, &connectors, &edid_dir)?;
    write_forced_list(&connectors)?;
    enable_live(saved, &connectors);
    Ok(())
}

/// Turn each chosen output on in the running X session. A driver that refuses
/// leaves the saved EDID in place; status reports that connector as pending.
fn enable_live(saved: &Saved, connectors: &[String]) {
    if connectors.is_empty() {
        write_enable_error("");
        return;
    }
    let live = xrandr_outputs();
    let mut origin = super::xrandr_mode::right_edge(&live);
    let mut errors = Vec::new();
    for (mode, connector) in saved.modes.iter().zip(connectors.iter()) {
        if super::xrandr_mode::output_is_active(&live, connector) {
            continue;
        }
        match enable_output(connector, mode, origin) {
            Ok(()) => origin = origin.saturating_add(mode.width.max(1) as i32),
            Err(e) => errors.push(format!("{connector}: {e:#}")),
        }
    }
    write_enable_error(&errors.join(" "));
}

pub(super) fn install() -> Result<()> {
    let dir = managed_dir()?;
    fs::create_dir_all(dir.join("edid"))?;
    // Prepare empty managed tree; `apply` writes EDIDs when the count is set.
    Ok(())
}

fn managed_dir() -> Result<PathBuf> {
    Ok(crate::settings::data_dir()?.join("virtual-display"))
}

fn forced_list_path() -> Result<PathBuf> {
    Ok(managed_dir()?.join("forced-connectors.txt"))
}

fn write_forced_list(connectors: &[String]) -> Result<()> {
    let path = forced_list_path()?;
    fs::write(
        &path,
        connectors.join("\n") + if connectors.is_empty() { "" } else { "\n" },
    )?;
    Ok(())
}

fn read_forced_connectors() -> Vec<String> {
    let Ok(path) = forced_list_path() else {
        return Vec::new();
    };
    fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn drm_connectors() -> Vec<String> {
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("card") || !name.contains('-') {
            continue;
        }
        let status = fs::read_to_string(entry.path().join("status")).unwrap_or_default();
        names.push(format!("{}={}", name, status.trim()));
    }
    names.sort();
    names
}

fn pick_connectors(count: usize) -> Result<Vec<String>> {
    if count == 0 {
        return Ok(Vec::new());
    }
    // Prefer RANDR names (`DP-0`, `HDMI-0`): NVIDIA ConnectedMonitor/CustomEDID
    // must match those, not DRM `DP-1` / `HDMI-A-1`.
    let mut disconnected = disconnected_x_outputs();
    if disconnected.is_empty() {
        let Ok(entries) = fs::read_dir("/sys/class/drm") else {
            bail!("could not read /sys/class/drm");
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.contains("HDMI") && !name.contains("DP-") && !name.contains("DisplayPort") {
                continue;
            }
            let status = fs::read_to_string(entry.path().join("status")).unwrap_or_default();
            if status.trim() == "disconnected"
                && let Some(connector) = name.split_once('-').map(|(_, rest)| rest.to_owned())
            {
                disconnected.push(connector);
            }
        }
        disconnected.sort();
        disconnected.dedup();
    }
    if disconnected.len() < count {
        while disconnected.len() < count {
            let n = disconnected.len();
            disconnected.push(format!("DP-{n}"));
        }
    }
    Ok(disconnected.into_iter().take(count).collect())
}

/// Disconnected RANDR outputs suitable for NVIDIA CustomEDID (DP first).
fn disconnected_x_outputs() -> Vec<String> {
    let Ok(output) = Command::new("xrandr").arg("--query").output() else {
        return Vec::new();
    };
    let mut dp = Vec::new();
    let mut other = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        if parts.next() != Some("disconnected") {
            continue;
        }
        if name.starts_with("DP-") || name.starts_with("DisplayPort") {
            dp.push(name.to_owned());
        } else if name.starts_with("HDMI") {
            other.push(name.to_owned());
        }
    }
    dp.sort();
    other.sort();
    dp.extend(other);
    dp
}

fn write_nvidia_snippet(saved: &Saved, connectors: &[String], edid_dir: &Path) -> Result<()> {
    let dir = managed_dir()?.join("xorg.conf.d");
    fs::create_dir_all(&dir)?;
    let path = dir.join("90-computer-link-virtual-display.conf");
    if connectors.is_empty() {
        let _ = fs::remove_file(&path);
        return Ok(());
    }
    // ConnectedMonitor replaces the driver's detect list. Keep real outputs or
    // installing this snippet would blank the physical monitor on next X start.
    let mut monitor_list = connected_x_outputs();
    for connector in connectors {
        if !monitor_list.iter().any(|name| name == connector) {
            monitor_list.push(connector.clone());
        }
    }
    if monitor_list.is_empty() {
        monitor_list = connectors.to_vec();
    }
    let connected = monitor_list.join(", ");
    let mut custom = String::new();
    for connector in connectors {
        let edid = edid_dir.join(format!("{connector}.bin"));
        custom.push_str(&format!(
            "    Option \"CustomEDID\" \"{connector}:{}\"\n",
            edid.display()
        ));
    }
    let bus = nvidia_bus_id()
        .map(|id| format!("    BusID \"{id}\"\n"))
        .unwrap_or_default();
    let body = format!(
        "# Managed by Computer Link. Copy into /etc/X11/xorg.conf.d/ after review.\n\
# Then re-login (or restart the display manager) so NVIDIA picks up ConnectedMonitor.\n\
Section \"Device\"\n\
    Identifier \"ComputerLinkVirtual\"\n\
    Driver \"nvidia\"\n\
{bus}\
    Option \"AllowEmptyInitialConfiguration\" \"true\"\n\
    Option \"ConnectedMonitor\" \"{connected}\"\n\
{custom}\
EndSection\n"
    );
    fs::write(&path, body)?;
    let _ = saved;
    Ok(())
}

/// Currently connected RANDR outputs (e.g. `HDMI-0`), so ConnectedMonitor keeps them.
fn connected_x_outputs() -> Vec<String> {
    let Ok(output) = Command::new("xrandr").arg("--query").output() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        // Do not use `contains("connected")` — "disconnected" matches that.
        if parts.next() == Some("connected") {
            names.push(name.to_owned());
        }
    }
    names
}

/// NVIDIA `BusID` for the Device section (`PCI:37:0:0` style).
fn nvidia_bus_id() -> Option<String> {
    let output = Command::new("nvidia-xconfig")
        .arg("--query-gpu-info")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("PCI BusID :") {
            return Some(rest.trim().to_owned());
        }
        if let Some(rest) = line.strip_prefix("BusID :") {
            return Some(rest.trim().to_owned());
        }
    }
    None
}

fn detect_gpu() -> Option<String> {
    let output = Command::new("lspci").arg("-nn").output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if line.contains("VGA") || line.contains("3D") {
            return Some(line.trim().to_owned());
        }
    }
    None
}

/// Minimal detailed-timing EDID for the requested mode (checksummed).
fn edid_for(mode: &VirtualDisplayInfo) -> Vec<u8> {
    // Base 128-byte EDID template (mostly zeros) with a single detailed timing.
    let mut edid = vec![0u8; 128];
    edid[0..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
    // Manufacturer "CLN" (Computer Link), product 1, serial 1.
    edid[8] = 0x0d;
    edid[9] = 0xec;
    edid[10] = 0x01;
    edid[11] = 0x00;
    edid[12] = 0x01;
    edid[13] = 0x00;
    edid[14] = 0x00;
    edid[15] = 0x00;
    // Week/year
    edid[16] = 1;
    edid[17] = 34; // 2024
    edid[18] = 1; // EDID 1.3
    edid[19] = 3;
    // Digital input
    edid[20] = 0x80;
    // Max H/V size cm (approx)
    edid[21] = 52;
    edid[22] = 29;
    edid[23] = 0x78;
    // Established timings / standard timings left blank; put DTD at 54.
    let dtd = detailed_timing(mode.width, mode.height, mode.hz);
    edid[54..72].copy_from_slice(&dtd);
    // Checksum
    let sum: u32 = edid[..127].iter().map(|&b| b as u32).sum();
    edid[127] = (256 - (sum % 256) as u32) as u8;
    edid
}

fn enable_error_path() -> Result<PathBuf> {
    Ok(managed_dir()?.join("enable-error.txt"))
}

fn read_enable_error() -> String {
    let Ok(path) = enable_error_path() else {
        return String::new();
    };
    fs::read_to_string(path)
        .unwrap_or_default()
        .replace(['\n', '\r'], " ")
        .trim()
        .to_string()
}

fn write_enable_error(text: &str) {
    let Ok(path) = enable_error_path() else {
        return;
    };
    if text.is_empty() {
        let _ = fs::remove_file(path);
    } else if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
        let _ = fs::write(path, text);
    }
}

fn xrandr_outputs() -> Vec<super::xrandr_mode::RandrOutput> {
    let Ok(output) = Command::new("xrandr").arg("--query").output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    super::xrandr_mode::parse_xrandr_outputs(&String::from_utf8_lossy(&output.stdout))
}

fn enable_output(output: &str, mode: &VirtualDisplayInfo, origin_x: i32) -> Result<()> {
    let commands = super::xrandr_mode::enable_commands(output, mode, origin_x);
    for (step, args) in commands.iter().enumerate() {
        let output = Command::new("xrandr")
            .args(args)
            .output()
            .context("xrandr is not available")?;
        if output.status.success() {
            continue;
        }
        let err = String::from_utf8_lossy(&output.stderr);
        let lower = err.to_ascii_lowercase();
        let already = step < 2
            && (lower.contains("already") || lower.contains("exists") || lower.contains("badname"));
        if already {
            continue;
        }
        let detail = err.trim();
        let detail = if detail.is_empty() {
            format!("exit {}", output.status)
        } else {
            detail.to_string()
        };
        bail!(
            "xrandr {} failed: {detail}. A re-login may be required for this GPU.",
            args.join(" ")
        );
    }
    Ok(())
}

fn detailed_timing(width: u32, height: u32, hz: u32) -> [u8; 18] {
    // Simple CVT-ish blanking approximation sufficient for a forced connector.
    let h_blank = 160u32;
    let v_blank = 45u32;
    let h_total = width + h_blank;
    let v_total = height + v_blank;
    let pixel_clock_khz = (h_total * v_total * hz.max(30)) / 1000;
    let pixel_clock_10khz = (pixel_clock_khz / 10).min(0xffff) as u16;
    let mut dtd = [0u8; 18];
    dtd[0] = (pixel_clock_10khz & 0xff) as u8;
    dtd[1] = (pixel_clock_10khz >> 8) as u8;
    dtd[2] = (width & 0xff) as u8;
    dtd[3] = (h_blank & 0xff) as u8;
    dtd[4] = (((width >> 8) & 0xf) << 4 | ((h_blank >> 8) & 0xf)) as u8;
    dtd[5] = (height & 0xff) as u8;
    dtd[6] = (v_blank & 0xff) as u8;
    dtd[7] = (((height >> 8) & 0xf) << 4 | ((v_blank >> 8) & 0xf)) as u8;
    // H sync offset/width, V sync (simplified)
    dtd[8] = 48;
    dtd[9] = 32;
    dtd[10] = 0x10;
    dtd[11] = 0x00;
    dtd[17] = 0x18; // digital separate, non-interlaced
    dtd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edid_checksum_is_valid() {
        let mode = VirtualDisplayInfo {
            index: 0,
            width: 1920,
            height: 1080,
            hz: 60,
        };
        let edid = edid_for(&mode);
        assert_eq!(edid.len(), 128);
        let sum: u32 = edid.iter().map(|&b| b as u32).sum();
        assert_eq!(sum % 256, 0);
    }
}
