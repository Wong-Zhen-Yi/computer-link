//! Windows GPU-backed virtual displays via Computer Link's own IddCx driver.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::{MAX, Saved, VirtualDisplayState};

const HWID_TOKEN: &str = "ComputerLink_Idd";
const FRIENDLY_NAME: &str = "Computer Link Virtual Display";
const PIPE_NAME: &str = r"\\.\pipe\ComputerLinkVdd";
const DEVICE_EXE: &str = "ComputerLinkIddDevice.exe";
const DRIVER_DLL: &str = "ComputerLinkIdd.dll";
const DRIVER_INF: &str = "ComputerLinkIdd.inf";
const RUN_VALUE: &str = "ComputerLinkIddDevice";

pub(super) fn status(saved: Saved) -> VirtualDisplayState {
    let installed = driver_installed();
    let inactive = if installed {
        super::windows_extend::inactive_indirect_count()
    } else {
        0
    };
    let foreign = foreign_vdd_hint();
    let message = if !installed {
        if saved.count > 0 {
            format!(
                "{FRIENDLY_NAME} is not installed, so the requested virtual displays are not active. Run `cl monitors virtual install` (elevated), then Add again.{foreign}"
            )
        } else {
            format!(
                "{FRIENDLY_NAME} is not installed. Build windows/virtual-display on Windows (VS + WDK), place the package where install can find it, then run `cl monitors virtual install` (elevated).{foreign}"
            )
        }
    } else if saved.count == 0 {
        format!(
            "Driver is installed. Add a virtual display to game without an HDMI/DP dummy plug.{foreign}"
        )
    } else if inactive > 0 {
        format!(
            "{FRIENDLY_NAME} has {} virtual display(s), but Windows has not extended {inactive} yet. Computer Link will retry on the next Add; or set Multiple displays to Extend in Windows Settings.{foreign}",
            saved.count
        )
    } else {
        format!(
            "{FRIENDLY_NAME} active with {} virtual display(s); Windows desktop is extended.{foreign}",
            saved.count
        )
    };
    VirtualDisplayState {
        supported: true,
        installed,
        count: saved.count.min(MAX),
        max: MAX,
        gpu: saved.gpu.clone(),
        displays: saved.modes.clone(),
        message,
    }
}

pub(super) fn apply(saved: &Saved) -> Result<()> {
    if !driver_installed() && saved.count > 0 {
        bail!(
            "{FRIENDLY_NAME} is not installed. Run `cl monitors virtual install` as administrator first."
        );
    }
    if !driver_installed() {
        return Ok(());
    }
    ensure_device_process()?;
    wait_for_pipe(Duration::from_secs(8))?;
    pipe_command(&format!("SETCOUNT {}", saved.count))?;
    for mode in &saved.modes {
        pipe_command(&format!(
            "SETMODE {} {} {} {}",
            mode.index, mode.width, mode.height, mode.hz
        ))?;
    }
    pipe_command(&format!("SETGPU {}", saved.gpu))?;
    if saved.count > 0 {
        match super::windows_extend::ensure_virtual_displays_extended(saved.count) {
            Ok(n) if n > 0 => {
                log::info!(
                    "extended Windows desktop after virtual display apply ({n} path(s) activated)"
                )
            }
            Ok(_) => log::info!("Windows desktop already extended for virtual displays"),
            Err(e) => {
                log::warn!("auto-extend after virtual display apply failed: {e:#}");
            }
        }
    }
    Ok(())
}

pub(super) fn install() -> Result<()> {
    if driver_installed() && pipe_alive() {
        ensure_device_process()?;
        return Ok(());
    }

    let package = find_package().context(
        "Computer Link virtual display package not found. Build windows/virtual-display (Release|x64) and place ComputerLinkIdd.dll, ComputerLinkIdd.inf, and ComputerLinkIddDevice.exe in %ProgramData%\\Computer Link\\vdd\\ or next to computer-link.exe\\vdd\\",
    )?;
    let staged = stage_package(&package)?;

    let inf = staged.join(DRIVER_INF);
    let status = Command::new("pnputil.exe")
        .args(["/add-driver", &inf.to_string_lossy(), "/install"])
        .status()
        .context("could not run pnputil to install ComputerLinkIdd")?;
    if !status.success() {
        bail!(
            "pnputil failed to install {DRIVER_INF} (exit {status}). Enable testsigning for local builds, or sign the driver package."
        );
    }

    ensure_device_process()?;
    register_run_key(&staged.join(DEVICE_EXE))?;
    wait_for_pipe(Duration::from_secs(15))?;

    if !driver_installed() {
        bail!(
            "Driver package installed but {FRIENDLY_NAME} is not visible yet. Reboot, confirm testsigning if unsigned, then retry."
        );
    }
    Ok(())
}

fn foreign_vdd_hint() -> String {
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
        return String::new();
    };
    let names = String::from_utf8_lossy(&output.stdout);
    let has_mtt = names.lines().any(|n| {
        let l = n.to_ascii_lowercase();
        l.contains("mikethetech") || l.contains("mttvdd") || l.contains("virtual display driver")
    });
    let has_parsec = names
        .lines()
        .any(|n| n.to_ascii_lowercase().contains("parsec"));
    match (has_mtt, has_parsec) {
        (true, true) => {
            " Uninstall MikeTheTech VDD and Parsec Virtual Display so only Computer Link owns virtual monitors.".into()
        }
        (true, false) => {
            " Uninstall MikeTheTech / VirtualDrivers VDD so only Computer Link owns virtual monitors."
                .into()
        }
        (false, true) => {
            " Uninstall Parsec Virtual Display so only Computer Link owns virtual monitors.".into()
        }
        (false, false) => String::new(),
    }
}

fn driver_installed() -> bool {
    let Ok(output) = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-Command",
            &format!(
                r#"Get-PnpDevice -ErrorAction SilentlyContinue |
  Where-Object {{
    $_.InstanceId -match '{HWID_TOKEN}' -or $_.FriendlyName -eq '{FRIENDLY_NAME}'
  }} |
  Select-Object -First 1 -ExpandProperty InstanceId"#
            ),
        ])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    !String::from_utf8_lossy(&output.stdout).trim().is_empty()
}

fn package_dir() -> Result<PathBuf> {
    let program_data = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    Ok(program_data.join("Computer Link").join("vdd"))
}

fn find_package() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(dir) = package_dir() {
        candidates.push(dir);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("vdd"));
            candidates.push(parent.to_path_buf());
        }
    }
    // Dev tree next to the repo checkout when running a local build.
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("windows").join("virtual-display").join("out"));
        candidates.push(
            cwd.join("windows")
                .join("virtual-display")
                .join("driver")
                .join("x64")
                .join("Release"),
        );
    }
    candidates.into_iter().find(|dir| package_complete(dir))
}

fn package_complete(dir: &Path) -> bool {
    dir.join(DRIVER_INF).is_file()
        && dir.join(DRIVER_DLL).is_file()
        && dir.join(DEVICE_EXE).is_file()
}

fn stage_package(src: &Path) -> Result<PathBuf> {
    let dest = package_dir()?;
    fs::create_dir_all(&dest).with_context(|| format!("create {}", dest.display()))?;
    for name in [DRIVER_INF, DRIVER_DLL, DEVICE_EXE] {
        let from = src.join(name);
        let to = dest.join(name);
        if from != to {
            fs::copy(&from, &to)
                .with_context(|| format!("copy {} → {}", from.display(), to.display()))?;
        }
    }
    Ok(dest)
}

fn ensure_device_process() -> Result<()> {
    if pipe_alive() {
        return Ok(());
    }
    let exe = package_dir()
        .map(|d| d.join(DEVICE_EXE))
        .ok()
        .filter(|p| p.is_file())
        .or_else(|| find_package().map(|d| d.join(DEVICE_EXE)))
        .context("ComputerLinkIddDevice.exe not found")?;

    Command::new(&exe)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .spawn()
        .with_context(|| format!("start {}", exe.display()))?;
    Ok(())
}

fn register_run_key(device_exe: &Path) -> Result<()> {
    let script = format!(
        r#"$path = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'; \
New-ItemProperty -Path $path -Name '{RUN_VALUE}' -Value '"{}"' -PropertyType String -Force | Out-Null"#,
        device_exe.display().to_string().replace('\'', "''")
    );
    let _ = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &script])
        .status();
    Ok(())
}

fn pipe_alive() -> bool {
    pipe_command("PING").is_ok()
}

fn wait_for_pipe(budget: Duration) -> Result<()> {
    let start = std::time::Instant::now();
    while start.elapsed() < budget {
        if pipe_alive() {
            return Ok(());
        }
        let _ = ensure_device_process();
        thread::sleep(Duration::from_millis(250));
    }
    bail!("timed out waiting for {PIPE_NAME}. Is {DEVICE_EXE} running and the driver loaded?")
}

fn pipe_command(command: &str) -> Result<String> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(PIPE_NAME)
        .with_context(|| format!("open {PIPE_NAME}"))?;
    let payload = if command.ends_with('\n') {
        command.to_owned()
    } else {
        format!("{command}\n")
    };
    file.write_all(payload.as_bytes())
        .context("write virtual display pipe")?;
    let mut buf = vec![0u8; 256];
    let n = file.read(&mut buf).context("read virtual display pipe")?;
    let reply = String::from_utf8_lossy(&buf[..n]).trim().to_owned();
    if reply.starts_with("OK") {
        Ok(reply)
    } else {
        bail!("virtual display pipe: {reply}");
    }
}

/// `Command::creation_flags` is Windows-only; keep the helper local.
trait CreationFlags {
    fn creation_flags(&mut self, flags: u32) -> &mut Self;
}

impl CreationFlags for Command {
    fn creation_flags(&mut self, flags: u32) -> &mut Self {
        use std::os::windows::process::CommandExt;
        CommandExt::creation_flags(self, flags)
    }
}
