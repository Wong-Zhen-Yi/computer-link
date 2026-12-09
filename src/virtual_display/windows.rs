//! Windows GPU-backed virtual displays via Virtual Display Driver (IddCx).

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::{MAX, Saved, VirtualDisplayState};

const VDD_SETTINGS: &str = r"C:\VirtualDisplayDriver\vdd_settings.xml";

pub(super) fn status(saved: Saved) -> VirtualDisplayState {
    let installed = driver_installed();
    let xml_count = read_xml_count().unwrap_or(saved.count);
    let gpu = if saved.gpu.is_empty() {
        read_xml_gpu().unwrap_or_default()
    } else {
        saved.gpu.clone()
    };
    let inactive = if installed {
        super::windows_extend::inactive_indirect_count()
    } else {
        0
    };
    let message = if !installed {
        if saved.count > 0 {
            "Virtual Display Driver is not installed, so the requested virtual displays are not active. Run `cl monitors virtual install` (elevated), then Add again.".into()
        } else {
            "Virtual Display Driver is not installed. Run `cl monitors virtual install` (elevated) or install VirtualDrivers.Virtual-Display-Driver with winget.".into()
        }
    } else if saved.count == 0 {
        "Driver is installed. Add a virtual display to game without an HDMI/DP dummy plug.".into()
    } else if inactive > 0 {
        format!(
            "Virtual Display Driver has {xml_count} virtual display(s), but Windows has not extended {inactive} yet. Computer Link will retry on the next Add; or set Multiple displays to Extend in Windows Settings."
        )
    } else {
        format!(
            "Virtual Display Driver active with {xml_count} virtual display(s); Windows desktop is extended."
        )
    };
    VirtualDisplayState {
        supported: true,
        installed,
        count: saved.count.min(MAX),
        max: MAX,
        gpu,
        displays: saved.modes.clone(),
        message,
    }
}

pub(super) fn apply(saved: &Saved) -> Result<()> {
    if !driver_installed() && saved.count > 0 {
        bail!(
            "Virtual Display Driver is not installed. Run `cl monitors virtual install` as administrator first."
        );
    }
    if !driver_installed() {
        return Ok(());
    }
    write_settings_xml(saved)?;
    // Prefer the named-pipe control surface when Control/driver exposes it.
    let _ = pipe_set_count(saved.count);
    if saved.count > 0 {
        // Auto-accept: force Extend so new VDD targets leave the pending state.
        match super::windows_extend::ensure_virtual_displays_extended(saved.count) {
            Ok(n) if n > 0 => {
                log::info!(
                    "extended Windows desktop after virtual display apply ({n} path(s) activated)"
                )
            }
            Ok(_) => log::info!("Windows desktop already extended for virtual displays"),
            Err(e) => {
                // Keep the VDD count; the UI message explains the remaining gap.
                log::warn!("auto-extend after virtual display apply failed: {e:#}");
            }
        }
    }
    Ok(())
}

pub(super) fn install() -> Result<()> {
    if driver_installed() {
        return Ok(());
    }
    // Prefer winget's published package; requires elevation in a normal install.
    let status = Command::new("winget")
        .args([
            "install",
            "-e",
            "--id",
            "VirtualDrivers.Virtual-Display-Driver",
            "--accept-package-agreements",
            "--accept-source-agreements",
        ])
        .status()
        .context("could not run winget to install Virtual Display Driver")?;
    if !status.success() {
        bail!(
            "winget failed to install Virtual Display Driver (exit {status}). Install it from https://github.com/VirtualDrivers/Virtual-Display-Driver/releases then retry."
        );
    }
    if !driver_installed() {
        bail!(
            "Virtual Display Driver install finished but the device is not visible yet. Reboot or open Virtual Driver Control, then retry."
        );
    }
    Ok(())
}

fn driver_installed() -> bool {
    // Never treat a Computer Link–written settings XML as proof the driver
    // exists: Add used to create `C:\VirtualDisplayDriver\vdd_settings.xml`
    // even when only Parsec's virtual adapter was present.
    let Ok(output) = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-Command",
            r#"Get-PnpDevice -ErrorAction SilentlyContinue |
  Where-Object { $_.FriendlyName } |
  Select-Object -ExpandProperty FriendlyName"#,
        ])
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(super::is_vdd_friendly_name)
}

fn settings_path() -> PathBuf {
    PathBuf::from(VDD_SETTINGS)
}

fn read_xml_count() -> Option<u8> {
    let text = fs::read_to_string(settings_path()).ok()?;
    for key in ["<monitors>", "<count>", "<displaycount>", "<DisplayCount>"] {
        if let Some(rest) = text.split(key).nth(1) {
            let value = rest.split('<').next()?.trim().parse::<u8>().ok()?;
            return Some(value.min(MAX));
        }
    }
    None
}

fn read_xml_gpu() -> Option<String> {
    let text = fs::read_to_string(settings_path()).ok()?;
    for key in ["<gpuname>", "<gpu>", "<GPUName>"] {
        if let Some(rest) = text.split(key).nth(1) {
            let value = rest.split('<').next()?.trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn write_settings_xml(saved: &Saved) -> Result<()> {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let gpu = xml_escape(&saved.gpu);
    let mut monitors = String::new();
    for mode in &saved.modes {
        monitors.push_str(&format!(
            "    <monitor>\n\
                  <width>{}</width>\n\
                  <height>{}</height>\n\
                  <refresh>{}</refresh>\n\
                </monitor>\n",
            mode.width, mode.height, mode.hz
        ));
    }
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
<!-- Managed by Computer Link -->\n\
<vdd_settings>\n\
  <gpuname>{gpu}</gpuname>\n\
  <monitors>{}</monitors>\n\
  <displays>\n\
{monitors}  </displays>\n\
</vdd_settings>\n",
        saved.count
    );
    // Merge into an existing file when present so we don't wipe unknown keys.
    if path.exists() {
        let existing = fs::read_to_string(&path).unwrap_or_default();
        let updated = replace_or_insert(&existing, "gpuname", &gpu);
        let updated = replace_or_insert(&updated, "monitors", &saved.count.to_string());
        fs::write(&path, updated).with_context(|| format!("write {}", path.display()))?;
    } else {
        fs::write(&path, body).with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

fn replace_or_insert(xml: &str, tag: &str, value: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    if let Some(start) = xml.find(&open) {
        if let Some(rel_end) = xml[start..].find(&close) {
            let end = start + rel_end + close.len();
            let mut out = String::new();
            out.push_str(&xml[..start]);
            out.push_str(&open);
            out.push_str(value);
            out.push_str(&close);
            out.push_str(&xml[end..]);
            return out;
        }
    }
    // Insert before the last closing root-ish tag if possible.
    if let Some(pos) = xml.rfind("</") {
        let mut out = String::new();
        out.push_str(&xml[..pos]);
        out.push_str(&format!("  {open}{value}{close}\n"));
        out.push_str(&xml[pos..]);
        out
    } else {
        format!("{xml}\n{open}{value}{close}\n")
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn pipe_set_count(count: u8) -> Result<()> {
    // Virtual Driver Control speaks a named pipe; best-effort notify.
    // If the pipe is absent, XML + driver restart (user) still apply.
    let script = format!(
        "$pipe = '\\\\.\\pipe\\MttVddControl','\\\\.\\pipe\\VirtualDisplayDriver','\\\\.\\pipe\\VDDControl' | ForEach-Object {{ $_ }}; \
         foreach ($name in $pipe) {{ \
           try {{ \
             $p = New-Object System.IO.Pipes.NamedPipeClientStream('.', ($name -replace '^\\\\\\\\.\\\\pipe\\\\',''), [System.IO.Pipes.PipeDirection]::Out); \
             $p.Connect(200); \
             $bytes = [Text.Encoding]::UTF8.GetBytes(\"setcount {count}\"); \
             $p.Write($bytes,0,$bytes.Length); $p.Close(); return \
           }} catch {{}} \
         }}"
    );
    let _ = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &script])
        .status();
    Ok(())
}
