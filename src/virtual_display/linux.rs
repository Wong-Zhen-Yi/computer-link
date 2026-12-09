//! Linux GPU-backed virtual displays via managed EDID / connector force.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::{MAX, Saved, VirtualDisplayInfo, VirtualDisplayState};

pub(super) fn status(saved: Saved) -> VirtualDisplayState {
    let connectors = drm_connectors();
    let forced = read_forced_connectors();
    let installed = managed_dir()
        .map(|dir| dir.join("edid").exists())
        .unwrap_or(false)
        || !forced.is_empty();
    let message = if !installed && saved.count == 0 {
        "No virtual displays yet. Use Add or `cl monitors virtual add` (NVIDIA hosts get an xorg.conf.d snippet; a session restart may be required).".into()
    } else if saved.count > 0 && forced.is_empty() {
        "Desired virtual displays are saved. Apply needs the managed EDID files and, for NVIDIA, an Xorg restart or re-login.".into()
    } else {
        format!(
            "DRM connectors: {}. Forced: {}.",
            if connectors.is_empty() {
                "none".into()
            } else {
                connectors.join(", ")
            },
            if forced.is_empty() {
                "none".into()
            } else {
                forced.join(", ")
            }
        )
    };
    VirtualDisplayState {
        supported: true,
        installed,
        count: saved.count.min(MAX),
        max: MAX,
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
    Ok(())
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
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        bail!("could not read /sys/class/drm");
    };
    let mut disconnected = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Prefer HDMI/DP digital outputs: card0-HDMI-A-1 → HDMI-A-1 for NVIDIA.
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
    if disconnected.len() < count {
        // Fall back to synthetic names the NVIDIA snippet can still reference.
        while disconnected.len() < count {
            let n = disconnected.len() + 1;
            disconnected.push(format!("HDMI-A-{n}"));
        }
    }
    Ok(disconnected.into_iter().take(count).collect())
}

fn write_nvidia_snippet(saved: &Saved, connectors: &[String], edid_dir: &Path) -> Result<()> {
    let dir = managed_dir()?.join("xorg.conf.d");
    fs::create_dir_all(&dir)?;
    let path = dir.join("90-computer-link-virtual-display.conf");
    if connectors.is_empty() {
        let _ = fs::remove_file(&path);
        return Ok(());
    }
    let connected = connectors.join(", ");
    let mut custom = String::new();
    for connector in connectors {
        let edid = edid_dir.join(format!("{connector}.bin"));
        custom.push_str(&format!(
            "    Option \"CustomEDID\" \"{connector}:{}\"\n",
            edid.display()
        ));
    }
    let body = format!(
        "# Managed by Computer Link. Copy into /etc/X11/xorg.conf.d/ after review.\n\
Section \"Device\"\n\
    Identifier \"ComputerLinkVirtual\"\n\
    Driver \"nvidia\"\n\
    Option \"AllowEmptyInitialConfiguration\" \"true\"\n\
    Option \"ConnectedMonitor\" \"{connected}\"\n\
{custom}\
EndSection\n"
    );
    fs::write(&path, body)?;
    let _ = saved;
    Ok(())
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
