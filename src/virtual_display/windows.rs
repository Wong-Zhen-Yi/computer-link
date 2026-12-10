//! Windows GPU-backed virtual displays via Computer Link's own IddCx driver.
//!
//! Choose Monitor Install / Add owns the whole flow: build or stage the package
//! when possible, elevate for pnputil/testsigning (UAC only), and start the
//! device holder. No terminal steps are required of the user.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::{Saved, VirtualDisplayState};

const HWID_TOKEN: &str = "ComputerLink_Idd";
const FRIENDLY_NAME: &str = "Computer Link Virtual Display";
const PIPE_NAME: &str = r"\\.\pipe\ComputerLinkVdd";
const DEVICE_EXE: &str = "ComputerLinkIddDevice.exe";
const DRIVER_DLL: &str = "ComputerLinkIdd.dll";
const DRIVER_INF: &str = "ComputerLinkIdd.inf";
const DRIVER_CAT: &str = "ComputerLinkIdd.cat";
const RUN_VALUE: &str = "ComputerLinkIddDevice";
const TEST_CERT_CN: &str = "Computer Link Virtual Display Test";

pub(super) fn status(saved: Saved) -> VirtualDisplayState {
    let installed = driver_installed();
    let (active_indirect, inactive) = if installed {
        super::windows_extend::indirect_counts().unwrap_or((0, 0))
    } else {
        (0, 0)
    };
    let on_desktop = installed && active_indirect >= saved.count as usize && inactive == 0;
    let foreign = foreign_vdd_hint();
    let message = if !installed {
        if saved.count > 0 {
            format!(
                "{FRIENDLY_NAME} is not installed, so the requested virtual displays are not active. Add the virtual display again — Windows may ask for administrator permission once.{foreign}"
            )
        } else {
            format!(
                "Add a virtual display to set up {FRIENDLY_NAME}. Windows may ask for administrator permission once.{foreign}"
            )
        }
    } else if saved.count == 0 {
        format!(
            "Driver is installed. Add a virtual display to game without an HDMI/DP dummy plug.{foreign}"
        )
    } else if !on_desktop {
        format!(
            "{FRIENDLY_NAME} has {} virtual display(s), but Windows is not showing all of them yet. Add the virtual display again, or set Multiple displays to Extend in Windows Settings.{foreign}",
            saved.count
        )
    } else {
        format!(
            "{FRIENDLY_NAME} active with {} virtual display(s); Windows desktop is extended.{foreign}",
            saved.count
        )
    };
    let max = super::status_max(saved.count);
    VirtualDisplayState {
        supported: true,
        installed,
        count: saved.count,
        max,
        gpu: saved.gpu.clone(),
        displays: saved.modes.clone(),
        message,
    }
}

pub(super) fn apply(saved: &Saved) -> Result<()> {
    // Add sets the driver up itself. UAC is the only prompt, and only when the
    // device is not already installed.
    if !driver_installed() && saved.count > 0 {
        install()?;
    }
    if !driver_installed() {
        if saved.count > 0 {
            bail!(
                "{FRIENDLY_NAME} is not installed. Add the virtual display again and approve the Windows permission prompt."
            );
        }
        return Ok(());
    }
    apply_running(saved)
}

/// Bring back saved monitors when the host starts. Does not elevate: a login
/// should not pop UAC. Add still installs the driver when the user asks for one.
pub(super) fn restore(saved: &Saved) -> Result<()> {
    if saved.count == 0 || !driver_installed() {
        return Ok(());
    }
    apply_running(saved)
}

fn apply_running(saved: &Saved) -> Result<()> {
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
    if !(driver_installed() && pipe_alive()) {
        install_missing_driver()?;
    }
    Ok(())
}

fn install_missing_driver() -> Result<()> {
    let package = ensure_package().context(
        "Could not prepare the Computer Link virtual display package. Install the Windows Driver Kit once on this PC (Visual Studio Installer → Windows Driver Kit), then add the virtual display again.",
    )?;
    let staged = stage_package(&package)?;
    let inf = staged.join(DRIVER_INF);
    let device = staged.join(DEVICE_EXE);

    // pnputil + catalog trust need elevation; UAC is the only user step.
    install_driver_package(&inf, &device).context(
        "Administrator permission was needed to install the virtual display driver. Approve the Windows prompt, then add the virtual display again.",
    )?;

    // Register Run + start the holder in this (unelevated) session so HKCU is
    // the interactive user and we do not double-start after elevated install.
    let _ = register_run_key(&device);
    if !pipe_alive() {
        let _ = ensure_device_process();
    }
    wait_for_pipe(Duration::from_secs(20))?;

    if !driver_installed() {
        bail!(
            "The driver package was installed but {FRIENDLY_NAME} is not running yet. Add the virtual display again."
        );
    }
    Ok(())
}

fn install_driver_package(inf: &Path, device: &Path) -> Result<()> {
    if is_elevated() {
        let package = inf.parent().context("driver package directory")?;
        // A staged catalog is enough. Re-signing deletes that catalog and needs
        // the Windows SDK, which is why Install failed on machines that already
        // had a package.
        if !catalog_ready(package) {
            sign_driver_package(package)
                .context("Could not sign the virtual display driver package for this PC")?;
        }
        // Separate argv entries — a single "/add-driver path /install" string
        // makes pnputil print help and exit 1 (paths with spaces made this common).
        let output = Command::new("pnputil.exe")
            .arg("/add-driver")
            .arg(inf.as_os_str())
            .arg("/install")
            .output()
            .context("pnputil")?;
        if !output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "pnputil failed (exit {}): {}{}",
                output.status,
                stdout.trim(),
                stderr.trim()
            );
        }
        // Do not start the device holder here: the unelevated caller starts one
        // holder so we never race two SwDeviceCreate calls for the same instance.
        let _ = device;
        return Ok(());
    }

    // Elevate a short helper that invokes this same binary elevated so argv
    // stays correct (cmd.exe quoting around ProgramData\Computer Link broke
    // pnputil). UAC is the only user step.
    let exe = std::env::current_exe().context("current exe")?;
    let script = format!(
        "$p = Start-Process -FilePath '{}' -Verb RunAs -Wait -PassThru -ArgumentList @('monitors','virtual','install'); exit $p.ExitCode",
        exe.display().to_string().replace('\'', "''")
    );
    let encoded = crate::config::encoded_command(&script);
    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-EncodedCommand", &encoded])
        .status()
        .context("request administrator permission")?;
    if status.success() {
        Ok(())
    } else {
        bail!("administrator install failed or was cancelled (exit {status})")
    }
}

/// Build a catalog and sign it with a local Computer Link certificate so
/// pnputil accepts the package under Secure Boot (no testsigning boot flag).
fn sign_driver_package(package: &Path) -> Result<()> {
    let package_q = package.display().to_string().replace('\'', "''");
    let script = format!(
        r#"
$ErrorActionPreference = 'Stop'
$stage = '{package_q}'
$certName = '{TEST_CERT_CN}'
$signtool = Get-ChildItem 'C:\Program Files (x86)\Windows Kits\10\bin' -Recurse -Filter signtool.exe -ErrorAction SilentlyContinue |
  Where-Object {{ $_.FullName -match '\\x64\\signtool\.exe$' }} |
  Sort-Object FullName -Descending |
  Select-Object -First 1 -ExpandProperty FullName
$inf2cat = Get-ChildItem 'C:\Program Files (x86)\Windows Kits\10\bin' -Recurse -Filter Inf2Cat.exe -ErrorAction SilentlyContinue |
  Select-Object -First 1 -ExpandProperty FullName
if (-not $signtool -or -not $inf2cat) {{ throw 'Windows SDK signtool/Inf2Cat not found. Install the Windows SDK once, then add the virtual display again.' }}
$cert = Get-ChildItem Cert:\LocalMachine\My -CodeSigningCert -ErrorAction SilentlyContinue |
  Where-Object {{ $_.Subject -eq "CN=$certName" }} | Select-Object -First 1
if (-not $cert) {{
  $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=$certName" `
    -CertStoreLocation Cert:\LocalMachine\My -KeyExportPolicy NonExportable `
    -HashAlgorithm SHA256 -NotAfter (Get-Date).AddYears(2)
}}
foreach ($storeName in @('Root','TrustedPublisher')) {{
  $store = New-Object System.Security.Cryptography.X509Certificates.X509Store($storeName,'LocalMachine')
  $store.Open('ReadWrite')
  if (-not ($store.Certificates | Where-Object {{ $_.Thumbprint -eq $cert.Thumbprint }})) {{ $store.Add($cert) }}
  $store.Close()
}}
Remove-Item -LiteralPath (Join-Path $stage '{DRIVER_CAT}') -Force -ErrorAction SilentlyContinue
Push-Location -LiteralPath $stage
& $inf2cat /driver:. /os:10_X64
if ($LASTEXITCODE -ne 0) {{ Pop-Location; throw "Inf2Cat failed ($LASTEXITCODE)" }}
Pop-Location
$cat = Join-Path $stage '{DRIVER_CAT}'
if (-not (Test-Path -LiteralPath $cat)) {{ throw 'ComputerLinkIdd.cat was not produced' }}
& $signtool sign /fd SHA256 /sm /s My /n $certName $cat
if ($LASTEXITCODE -ne 0) {{ throw "signtool cat failed ($LASTEXITCODE)" }}
$dll = Join-Path $stage '{DRIVER_DLL}'
& $signtool sign /fd SHA256 /sm /s My /n $certName $dll
if ($LASTEXITCODE -ne 0) {{ throw "signtool dll failed ($LASTEXITCODE)" }}
"#
    );
    let encoded = crate::config::encoded_command(&script);
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-EncodedCommand", &encoded])
        .output()
        .context("sign driver package")?;
    if output.status.success() {
        Ok(())
    } else {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "driver signing failed (exit {}): {}{}",
            output.status,
            stdout.trim(),
            stderr.trim()
        )
    }
}

fn register_run_key(device: &Path) -> Result<()> {
    use windows_registry::CURRENT_USER;
    let key = CURRENT_USER
        .create(r"Software\Microsoft\Windows\CurrentVersion\Run")
        .context("open HKCU Run key")?;
    // Quote the path so spaces in ProgramData\Computer Link work at logon.
    let value = format!("\"{}\"", device.display());
    key.set_string(RUN_VALUE, &value)
        .context("set ComputerLinkIddDevice Run value")?;
    Ok(())
}

/// Locate a complete package, building from the in-repo sources when needed.
fn ensure_package() -> Result<PathBuf> {
    if let Some(dir) = find_package() {
        return Ok(dir);
    }
    let source = find_source_tree().context(
        "Virtual display sources were not found next to Computer Link. Update Computer Link on this PC, then add the virtual display again.",
    )?;
    build_package(&source)?;
    let out = source.join("out");
    if package_complete(&out) {
        return Ok(out);
    }
    bail!(
        "Building the virtual display driver did not produce {DRIVER_DLL}. Install the Windows Driver Kit via Visual Studio Installer, then add the virtual display again."
    )
}

fn find_source_tree() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("windows").join("virtual-display"));
            // target/release → repo root
            if let Some(root) = parent.parent().and_then(|p| p.parent()) {
                candidates.push(root.join("windows").join("virtual-display"));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("windows").join("virtual-display"));
    }
    // Common Room-PC / developer checkout.
    if let Ok(profile) = std::env::var("USERPROFILE") {
        candidates.push(
            PathBuf::from(profile)
                .join("Documents")
                .join("GitHub")
                .join("computer-link")
                .join("windows")
                .join("virtual-display"),
        );
    }
    candidates.into_iter().find(|dir| {
        dir.join("driver").join("ComputerLinkIdd.vcxproj").is_file()
            && dir
                .join("device")
                .join("ComputerLinkIddDevice.vcxproj")
                .is_file()
    })
}

fn build_package(source: &Path) -> Result<()> {
    let msbuild = find_msbuild().context(
        "MSBuild was not found. Install Visual Studio Build Tools with the C++ workload, then add the virtual display again.",
    )?;
    let out = source.join("out");
    fs::create_dir_all(&out).ok();

    let device_proj = source.join("device").join("ComputerLinkIddDevice.vcxproj");
    let driver_proj = source.join("driver").join("ComputerLinkIdd.vcxproj");
    let inf_src = source.join("driver").join(DRIVER_INF);

    run_msbuild(&msbuild, &device_proj)?;
    // Developer machines may already have a local toolset shim; never winget-
    // install the WDK or elevate from Choose Monitor Add.
    let _ = install_toolset_shim_if_present(source);
    run_msbuild(&msbuild, &driver_proj).with_context(|| {
        format!(
            "MSBuild failed for {DRIVER_DLL}. Install the Windows Driver Kit and VS C++ tools on this PC once, build windows/virtual-display, then add the virtual display again."
        )
    })?;

    let device_built = source
        .join("device")
        .join("x64")
        .join("Release")
        .join(DEVICE_EXE);
    let driver_built = [
        source
            .join("driver")
            .join("x64")
            .join("Release")
            .join(DRIVER_DLL),
        source
            .join("driver")
            .join("Release")
            .join("x64")
            .join(DRIVER_DLL),
    ]
    .into_iter()
    .find(|p| p.is_file());

    let Some(dll) = driver_built else {
        bail!("MSBuild finished but {DRIVER_DLL} was not found under the driver project output");
    };
    if !device_built.is_file() {
        bail!("{DEVICE_EXE} was not found after building the device holder");
    }

    fs::copy(&device_built, out.join(DEVICE_EXE))
        .with_context(|| format!("copy {}", device_built.display()))?;
    fs::copy(&dll, out.join(DRIVER_DLL)).with_context(|| format!("copy {}", dll.display()))?;
    fs::copy(&inf_src, out.join(DRIVER_INF))
        .with_context(|| format!("copy {}", inf_src.display()))?;
    Ok(())
}

/// Best-effort local MSBuild shim; never elevates or downloads packages.
fn install_toolset_shim_if_present(source: &Path) -> Result<()> {
    let script = source.join("toolset-shim").join("install-shim.ps1");
    if !script.is_file() {
        return Ok(());
    }
    let status = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &script.display().to_string(),
        ])
        .status()
        .context("run MSBuild driver toolset shim")?;
    if status.success() {
        Ok(())
    } else {
        // Missing admin rights is fine — shipped hosts use a prebuilt package.
        log::warn!("toolset shim skipped (exit {status})");
        Ok(())
    }
}

fn find_msbuild() -> Option<PathBuf> {
    let vswhere =
        PathBuf::from(r"C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe");
    if vswhere.is_file() {
        let output = Command::new(&vswhere)
            .args([
                "-latest",
                "-products",
                "*",
                "-requires",
                "Microsoft.Component.MSBuild",
                "-find",
                r"MSBuild\**\Bin\MSBuild.exe",
            ])
            .output()
            .ok()?;
        let path = String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_owned();
        if !path.is_empty() {
            return Some(PathBuf::from(path));
        }
    }
    let fallback = PathBuf::from(
        r"C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\MSBuild\Current\Bin\MSBuild.exe",
    );
    fallback.is_file().then_some(fallback)
}

fn run_msbuild(msbuild: &Path, project: &Path) -> Result<()> {
    let status = Command::new(msbuild)
        .args([
            project.to_str().unwrap_or_default(),
            "/p:Configuration=Release",
            "/p:Platform=x64",
            "/v:minimal",
            "/nologo",
        ])
        .status()
        .with_context(|| format!("run MSBuild on {}", project.display()))?;
    if !status.success() {
        bail!(
            "MSBuild failed for {} (exit {status})",
            project
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("project")
        );
    }
    Ok(())
}

fn is_elevated() -> bool {
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-Command",
            "([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)",
        ])
        .output();
    matches!(output, Ok(o) if String::from_utf8_lossy(&o.stdout).trim().eq_ignore_ascii_case("True"))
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
    let foreign = |n: &str| !super::is_vdd_friendly_name(n);
    let has_mtt = names.lines().filter(|n| foreign(n)).any(|n| {
        let l = n.to_ascii_lowercase();
        l.contains("mikethetech") || l.contains("mttvdd") || l.contains("virtual display driver")
    });
    let has_parsec = names.lines().filter(|n| foreign(n)).any(|n| {
        let l = n.to_ascii_lowercase();
        l.contains("parsec virtual") || l.contains("parsecvda") || l.contains("parsec vdd")
    });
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
    ($_.InstanceId -match '{HWID_TOKEN}' -or $_.FriendlyName -eq '{FRIENDLY_NAME}') -and
    $_.Status -eq 'OK'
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
    if let Some(source) = find_source_tree() {
        candidates.push(source.join("out"));
    }
    candidates.into_iter().find(|dir| package_complete(dir))
}

fn package_complete(dir: &Path) -> bool {
    dir.join(DRIVER_INF).is_file()
        && dir.join(DRIVER_DLL).is_file()
        && dir.join(DEVICE_EXE).is_file()
}

fn catalog_ready(dir: &Path) -> bool {
    dir.join(DRIVER_CAT).is_file()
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
    bail!(
        "Timed out waiting for the virtual display driver. Add the virtual display again, or restart Windows if testsigning was just turned on."
    )
}

fn pipe_command(command: &str) -> Result<String> {
    let payload = if command.ends_with('\n') {
        command.to_owned()
    } else {
        format!("{command}\n")
    };
    let mut last = anyhow::anyhow!("open {PIPE_NAME}");
    // Retry briefly: the driver accepts one ConnectNamedPipe at a time until the
    // next listening instance is created (ERROR_PIPE_BUSY = 231).
    for _ in 0..40 {
        match OpenOptions::new().read(true).write(true).open(PIPE_NAME) {
            Ok(mut file) => {
                file.write_all(payload.as_bytes())
                    .context("write virtual display pipe")?;
                let _ = file.flush();
                let mut buf = vec![0u8; 256];
                let n = file.read(&mut buf).context("read virtual display pipe")?;
                let reply = String::from_utf8_lossy(&buf[..n]).trim().to_owned();
                if reply.starts_with("OK") {
                    return Ok(reply);
                }
                bail!("virtual display pipe: {reply}");
            }
            Err(e) if e.raw_os_error() == Some(231) || e.kind() == std::io::ErrorKind::NotFound => {
                last = e.into();
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e).with_context(|| format!("open {PIPE_NAME}")),
        }
    }
    Err(last).with_context(|| format!("open {PIPE_NAME}"))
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
