//! Fan telemetry and speed control across Linux, Windows, and macOS.
//!
//! - **Linux**: discovers motherboard/chassis/CPU/AMD-GPU fans via
//!   `/sys/class/hwmon/hwmon*` (`pwm{N}`, `pwm{N}_enable`, `fan{N}_input`,
//!   `fan{N}_label`) and NVIDIA GPU fans via `libnvidia-ml.so.1` (falling back
//!   to `nvidia-settings` when NVML denies permission on an X11 desktop).
//! - **Windows**: discovers and controls NVIDIA GPU fans via `nvml.dll` and
//!   includes read-only GPU fan RPMs from D3DKMT for other adapters.
//! - **macOS**: discovers and controls Apple SMC fans (`F{i}Ac`, `F{i}Mn`,
//!   `F{i}Mx`, `F{i}Tg`, `F{i}Md` / `FS! `).

use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::lan::Route;
use crate::net::Traffic;
use crate::proto::{self, FanMode, FanTarget, HostFanControl, HostFans, Reply, Request};

/// Lists every fan detected on this computer, with control metadata.
pub(crate) fn list() -> Vec<HostFanControl> {
    #[cfg(target_os = "linux")]
    {
        linux::list()
    }
    #[cfg(windows)]
    {
        windows::list()
    }
    #[cfg(target_os = "macos")]
    {
        macos::list()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Vec::new()
    }
}

/// Applies `target` to one fan (`id = Some(...)`) or all controllable fans
/// (`id = None`), then returns the refreshed fan list.
pub(crate) fn set(id: Option<&str>, target: FanTarget) -> Result<HostFans> {
    let target = match target {
        FanTarget::Percent(pct) => FanTarget::Percent(pct.min(100)),
        other => other,
    };
    match id {
        Some(id) => set_one(id, target)?,
        None => set_all(target)?,
    }
    Ok(HostFans { fans: list() })
}

fn set_all(target: FanTarget) -> Result<()> {
    let controllable: Vec<HostFanControl> =
        list().into_iter().filter(|fan| fan.controllable).collect();
    if controllable.is_empty() {
        bail!("No controllable fans were found on this computer.");
    }
    let mut succeeded = 0usize;
    let mut first_error = None;
    for fan in controllable {
        match set_one(&fan.id, target) {
            Ok(()) => succeeded += 1,
            Err(err) => {
                log::warn!("setting fan {} ({}) failed: {err:#}", fan.id, fan.label);
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }
    if succeeded == 0
        && let Some(err) = first_error
    {
        return Err(err);
    }
    Ok(())
}

fn set_one(id: &str, target: FanTarget) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        linux::set_one(id, target)
    }
    #[cfg(windows)]
    {
        windows::set_one(id, target)
    }
    #[cfg(target_os = "macos")]
    {
        macos::set_one(id, target)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (id, target);
        bail!("Fan control isn't supported on this system.");
    }
}

/// Asks `device` to change one fan (or all fans when `id` is `None`).
pub(crate) async fn request(
    device: &str,
    port: u16,
    route: Route,
    id: Option<String>,
    target: FanTarget,
) -> Result<HostFans> {
    let opened = crate::peer::open_route(device, port, route, Traffic::Desktop).await?;
    let message = match opened.ticket {
        Some(ticket) => Request::LanSetFan { ticket, id, target },
        None => Request::SetFan { id, target },
    };
    let (_send, mut recv) = crate::peer::open_control_stream(&opened.conn, message).await?;
    let reply = tokio::time::timeout(Duration::from_secs(15), proto::read_msg::<Reply>(&mut recv))
        .await
        .context("no reply from the computer")??;
    opened.close_gracefully(b"fan control done").await;
    match reply {
        Some(Reply::FanSet(fans)) => Ok(fans),
        Some(Reply::Refused(why)) => bail!("{why}"),
        _ => bail!(
            "No reply. Update Computer Link on {device} to control fans from the hardware dashboard."
        ),
    }
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn pwm_to_percent(pwm: u64) -> u8 {
    let clamped = pwm.min(255) as f64;
    ((clamped * 100.0) / 255.0).round().clamp(0.0, 100.0) as u8
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn percent_to_pwm(percent: u8) -> u8 {
    let clamped = f64::from(percent.min(100));
    ((clamped * 255.0) / 100.0).round().clamp(0.0, 255.0) as u8
}

/// Dynamic NVML loader shared by Linux (`libnvidia-ml.so.1`) and Windows (`nvml.dll`).
#[cfg(any(target_os = "linux", windows))]
mod nvml {
    use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
    use std::ptr::null_mut;

    use anyhow::Result;

    use super::{FanMode, FanTarget, HostFanControl};

    const NVML_SUCCESS: c_int = 0;
    const NVML_ERROR_NO_PERMISSION: c_int = 4;
    const NVML_FAN_POLICY_MANUAL: c_uint = 1;

    type NvmlDevice = *mut c_void;

    type InitFn = unsafe extern "C" fn() -> c_int;
    type ShutdownFn = unsafe extern "C" fn() -> c_int;
    type DeviceCountFn = unsafe extern "C" fn(*mut c_uint) -> c_int;
    type DeviceByIndexFn = unsafe extern "C" fn(c_uint, *mut NvmlDevice) -> c_int;
    type DeviceNameFn = unsafe extern "C" fn(NvmlDevice, *mut c_char, c_uint) -> c_int;
    type NumFansFn = unsafe extern "C" fn(NvmlDevice, *mut c_uint) -> c_int;
    type GetFanSpeedV2Fn = unsafe extern "C" fn(NvmlDevice, c_uint, *mut c_uint) -> c_int;
    type GetFanSpeedFn = unsafe extern "C" fn(NvmlDevice, *mut c_uint) -> c_int;
    type GetTargetFanSpeedFn = unsafe extern "C" fn(NvmlDevice, c_uint, *mut c_uint) -> c_int;
    type GetFanPolicyV2Fn = unsafe extern "C" fn(NvmlDevice, c_uint, *mut c_uint) -> c_int;
    type SetFanSpeedV2Fn = unsafe extern "C" fn(NvmlDevice, c_uint, c_uint) -> c_int;
    type SetDefaultFanSpeedV2Fn = unsafe extern "C" fn(NvmlDevice, c_uint) -> c_int;

    pub(super) enum SetError {
        NoPermission,
        Other(anyhow::Error),
    }

    struct Lib {
        handle: *mut c_void,
        shutdown: Option<ShutdownFn>,
        device_count: DeviceCountFn,
        device_by_index: DeviceByIndexFn,
        device_name: Option<DeviceNameFn>,
        num_fans: Option<NumFansFn>,
        get_fan_speed_v2: Option<GetFanSpeedV2Fn>,
        get_fan_speed: Option<GetFanSpeedFn>,
        get_target_fan_speed: Option<GetTargetFanSpeedFn>,
        get_fan_policy_v2: Option<GetFanPolicyV2Fn>,
        set_fan_speed_v2: Option<SetFanSpeedV2Fn>,
        set_default_fan_speed_v2: Option<SetDefaultFanSpeedV2Fn>,
    }

    impl Lib {
        fn open() -> Option<Self> {
            let handle = open_library()?;
            // SAFETY: symbols come from the loaded NVML shared library and match NVIDIA's C ABI.
            unsafe {
                let init: InitFn =
                    load_sym(handle, c"nvmlInit_v2").or_else(|| load_sym(handle, c"nvmlInit"))?;
                if init() != NVML_SUCCESS {
                    close_library(handle);
                    return None;
                }
                let shutdown: Option<ShutdownFn> = load_sym(handle, c"nvmlShutdown");
                let Some(device_count) = load_sym(handle, c"nvmlDeviceGetCount_v2")
                    .or_else(|| load_sym(handle, c"nvmlDeviceGetCount"))
                else {
                    if let Some(f) = shutdown {
                        f();
                    }
                    close_library(handle);
                    return None;
                };
                let Some(device_by_index) = load_sym(handle, c"nvmlDeviceGetHandleByIndex_v2")
                    .or_else(|| load_sym(handle, c"nvmlDeviceGetHandleByIndex"))
                else {
                    if let Some(f) = shutdown {
                        f();
                    }
                    close_library(handle);
                    return None;
                };
                Some(Self {
                    handle,
                    shutdown,
                    device_count,
                    device_by_index,
                    device_name: load_sym(handle, c"nvmlDeviceGetName"),
                    num_fans: load_sym(handle, c"nvmlDeviceGetNumFans"),
                    get_fan_speed_v2: load_sym(handle, c"nvmlDeviceGetFanSpeed_v2"),
                    get_fan_speed: load_sym(handle, c"nvmlDeviceGetFanSpeed"),
                    get_target_fan_speed: load_sym(handle, c"nvmlDeviceGetTargetFanSpeed"),
                    get_fan_policy_v2: load_sym(handle, c"nvmlDeviceGetFanControlPolicy_v2"),
                    set_fan_speed_v2: load_sym(handle, c"nvmlDeviceSetFanSpeed_v2"),
                    set_default_fan_speed_v2: load_sym(handle, c"nvmlDeviceSetDefaultFanSpeed_v2"),
                })
            }
        }

        fn device(&self, gpu: u32) -> Option<NvmlDevice> {
            let mut dev = null_mut();
            // SAFETY: `dev` is a valid out-pointer.
            let rc = unsafe { (self.device_by_index)(gpu, &mut dev) };
            (rc == NVML_SUCCESS && !dev.is_null()).then_some(dev)
        }

        fn name(&self, dev: NvmlDevice, gpu: u32) -> String {
            if let Some(func) = self.device_name {
                let mut buf = [0 as c_char; 96];
                // SAFETY: `buf` is writable for 96 bytes.
                if unsafe { func(dev, buf.as_mut_ptr(), buf.len() as c_uint) } == NVML_SUCCESS {
                    // SAFETY: NVML null-terminates the written string.
                    let text = unsafe { CStr::from_ptr(buf.as_ptr()) }
                        .to_string_lossy()
                        .trim()
                        .to_owned();
                    if !text.is_empty() {
                        return short_gpu_name(&text);
                    }
                }
            }
            format!("NVIDIA GPU {}", gpu + 1)
        }
    }

    impl Drop for Lib {
        fn drop(&mut self) {
            // SAFETY: library was initialized by `open` and is shut down once here.
            unsafe {
                if let Some(shutdown) = self.shutdown {
                    shutdown();
                }
                close_library(self.handle);
            }
        }
    }

    fn short_gpu_name(name: &str) -> String {
        name.strip_prefix("NVIDIA GeForce ")
            .or_else(|| name.strip_prefix("NVIDIA "))
            .unwrap_or(name)
            .to_owned()
    }

    pub(super) fn list() -> Vec<HostFanControl> {
        let Some(lib) = Lib::open() else {
            return Vec::new();
        };
        let mut count = 0u32;
        // SAFETY: `count` is a valid out-pointer.
        if unsafe { (lib.device_count)(&mut count) } != NVML_SUCCESS || count == 0 {
            return Vec::new();
        }
        let controllable = lib.set_fan_speed_v2.is_some();
        let mut out = Vec::new();
        for gpu in 0..count.min(8) {
            let Some(dev) = lib.device(gpu) else {
                continue;
            };
            let gpu_name = lib.name(dev, gpu);
            let mut fan_count = 0u32;
            let got_count = lib.num_fans.is_some_and(|f| {
                // SAFETY: `fan_count` is a valid out-pointer.
                unsafe { f(dev, &mut fan_count) == NVML_SUCCESS }
            });
            let fan_count = if got_count { fan_count.min(8) } else { 1 };
            for fan in 0..fan_count {
                let mut speed = 0u32;
                let has_speed = if let Some(f) = lib.get_fan_speed_v2 {
                    // SAFETY: `speed` is a valid out-pointer.
                    unsafe { f(dev, fan, &mut speed) == NVML_SUCCESS }
                } else if fan == 0 {
                    lib.get_fan_speed.is_some_and(|f| {
                        // SAFETY: `speed` is a valid out-pointer.
                        unsafe { f(dev, &mut speed) == NVML_SUCCESS }
                    })
                } else {
                    false
                };
                if !has_speed {
                    continue;
                }
                let percent = Some(speed.min(100) as u8);
                let mut target = 0u32;
                let target_percent = lib.get_target_fan_speed.and_then(|f| {
                    // SAFETY: `target` is a valid out-pointer.
                    (unsafe { f(dev, fan, &mut target) == NVML_SUCCESS })
                        .then_some(target.min(100) as u8)
                });
                let mut policy = 0u32;
                let is_manual = lib.get_fan_policy_v2.is_some_and(|f| {
                    // SAFETY: `policy` is a valid out-pointer.
                    unsafe {
                        f(dev, fan, &mut policy) == NVML_SUCCESS && policy == NVML_FAN_POLICY_MANUAL
                    }
                });
                let mode = if !is_manual {
                    FanMode::Auto
                } else if target_percent.or(percent).is_some_and(|p| p >= 100) {
                    FanMode::Full
                } else {
                    FanMode::Manual
                };
                let label = if fan_count == 1 {
                    format!("{gpu_name} Fan")
                } else {
                    format!("{gpu_name} Fan {}", fan + 1)
                };
                out.push(HostFanControl {
                    id: format!("nvml:{gpu}:{fan}"),
                    label,
                    rpm: None,
                    percent,
                    target_percent: is_manual.then_some(target_percent.or(percent)).flatten(),
                    min_rpm: None,
                    max_rpm: None,
                    mode,
                    controllable,
                });
            }
        }
        out
    }

    pub(super) fn set(gpu: u32, fan: u32, target: FanTarget) -> std::result::Result<(), SetError> {
        let Some(lib) = Lib::open() else {
            return Err(SetError::Other(anyhow::anyhow!(
                "NVIDIA driver library (NVML) is not available."
            )));
        };
        let Some(dev) = lib.device(gpu) else {
            return Err(SetError::Other(anyhow::anyhow!(
                "NVIDIA GPU {gpu} was not found."
            )));
        };
        let rc = match target {
            FanTarget::Auto => {
                let Some(f) = lib.set_default_fan_speed_v2 else {
                    return Err(SetError::Other(anyhow::anyhow!(
                        "This NVIDIA driver doesn't support restoring automatic fan control via NVML."
                    )));
                };
                // SAFETY: `dev` is a live NVML device handle.
                unsafe { f(dev, fan) }
            }
            FanTarget::Percent(pct) => {
                let Some(f) = lib.set_fan_speed_v2 else {
                    return Err(SetError::Other(anyhow::anyhow!(
                        "This NVIDIA driver doesn't support setting fan speed via NVML."
                    )));
                };
                // SAFETY: `dev` is a live NVML device handle.
                unsafe { f(dev, fan, u32::from(pct.min(100))) }
            }
            FanTarget::Full => {
                let Some(f) = lib.set_fan_speed_v2 else {
                    return Err(SetError::Other(anyhow::anyhow!(
                        "This NVIDIA driver doesn't support setting fan speed via NVML."
                    )));
                };
                // SAFETY: `dev` is a live NVML device handle.
                unsafe { f(dev, fan, 100) }
            }
        };
        match rc {
            NVML_SUCCESS => Ok(()),
            NVML_ERROR_NO_PERMISSION => Err(SetError::NoPermission),
            code => Err(SetError::Other(anyhow::anyhow!(
                "NVIDIA fan control failed (NVML error {code})."
            ))),
        }
    }

    pub(super) fn parse_id(id: &str) -> Result<(u32, u32)> {
        let rest = id
            .strip_prefix("nvml:")
            .ok_or_else(|| anyhow::anyhow!("not an NVIDIA fan id"))?;
        let (gpu, fan) = rest
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("malformed NVIDIA fan id: {id}"))?;
        Ok((gpu.parse()?, fan.parse()?))
    }

    #[cfg(target_os = "linux")]
    fn open_library() -> Option<*mut c_void> {
        for name in [c"libnvidia-ml.so.1", c"libnvidia-ml.so"] {
            // SAFETY: `name` is null-terminated; RTLD_LAZY | RTLD_LOCAL is standard.
            let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
            if !handle.is_null() {
                return Some(handle);
            }
        }
        None
    }

    #[cfg(target_os = "linux")]
    unsafe fn load_sym<T: Copy>(handle: *mut c_void, name: &CStr) -> Option<T> {
        // SAFETY: `handle` is from dlopen and `name` is null-terminated.
        let sym = unsafe { libc::dlsym(handle, name.as_ptr()) };
        if sym.is_null() {
            None
        } else {
            // SAFETY: caller ensures `T` is a function pointer matching the C symbol.
            Some(unsafe { std::mem::transmute_copy(&sym) })
        }
    }

    #[cfg(target_os = "linux")]
    unsafe fn close_library(handle: *mut c_void) {
        // SAFETY: `handle` came from dlopen.
        unsafe { libc::dlclose(handle) };
    }

    #[cfg(windows)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(path: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> c_int;
    }

    #[cfg(windows)]
    fn open_library() -> Option<*mut c_void> {
        for path in [
            "nvml.dll",
            r"C:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll",
        ] {
            let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
            // SAFETY: `wide` is null-terminated UTF-16.
            let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
            if !handle.is_null() {
                return Some(handle);
            }
        }
        None
    }

    #[cfg(windows)]
    unsafe fn load_sym<T: Copy>(handle: *mut c_void, name: &CStr) -> Option<T> {
        // SAFETY: `handle` is from LoadLibraryW and `name` is null-terminated.
        let sym = unsafe { GetProcAddress(handle, name.as_ptr()) };
        if sym.is_null() {
            None
        } else {
            // SAFETY: caller ensures `T` is a function pointer matching the C symbol.
            Some(unsafe { std::mem::transmute_copy(&sym) })
        }
    }

    #[cfg(windows)]
    unsafe fn close_library(handle: *mut c_void) {
        // SAFETY: `handle` came from LoadLibraryW.
        unsafe { FreeLibrary(handle) };
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::fs;
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use anyhow::{Context, Result, bail};

    use super::{FanMode, FanTarget, HostFanControl, nvml, percent_to_pwm, pwm_to_percent};

    const HWMON_ROOT: &str = "/sys/class/hwmon";

    pub(super) fn list() -> Vec<HostFanControl> {
        let mut out = list_hwmon(Path::new(HWMON_ROOT));
        out.extend(nvml::list());
        out
    }

    pub(super) fn set_one(id: &str, target: FanTarget) -> Result<()> {
        if id.starts_with("hwmon:") {
            return set_hwmon(Path::new(HWMON_ROOT), id, target);
        }
        if id.starts_with("nvml:") {
            let (gpu, fan) = nvml::parse_id(id)?;
            return match nvml::set(gpu, fan, target) {
                Ok(()) => Ok(()),
                Err(nvml::SetError::NoPermission) => {
                    // On Linux X11 with Coolbits enabled, `nvidia-settings` can
                    // adjust GPU fan speed without root.
                    set_nvidia_settings(gpu, fan, target).map_err(|fallback_err| {
                        anyhow::anyhow!(
                            "Permission denied changing NVIDIA GPU fan via NVML, and nvidia-settings fallback failed: {fallback_err}"
                        )
                    })
                }
                Err(nvml::SetError::Other(err)) => Err(err),
            };
        }
        bail!("Unknown fan identifier: {id}");
    }

    fn set_nvidia_settings(gpu: u32, fan: u32, target: FanTarget) -> Result<()> {
        let mut cmd = Command::new("nvidia-settings");
        match target {
            FanTarget::Auto => {
                cmd.args(["-a", &format!("[gpu:{gpu}]/GPUFanControlState=0")]);
            }
            FanTarget::Percent(pct) => {
                let pct = pct.min(100);
                cmd.args([
                    "-a",
                    &format!("[gpu:{gpu}]/GPUFanControlState=1"),
                    "-a",
                    &format!("[fan:{fan}]/GPUTargetFanSpeed={pct}"),
                ]);
            }
            FanTarget::Full => {
                cmd.args([
                    "-a",
                    &format!("[gpu:{gpu}]/GPUFanControlState=1"),
                    "-a",
                    &format!("[fan:{fan}]/GPUTargetFanSpeed=100"),
                ]);
            }
        }
        let output = cmd.output().context("could not run nvidia-settings")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            bail!(
                "{}",
                if stderr.is_empty() {
                    format!("nvidia-settings exited with {}", output.status)
                } else {
                    stderr
                }
            );
        }
        Ok(())
    }

    pub(super) fn list_hwmon(root: &Path) -> Vec<HostFanControl> {
        let mut out = Vec::new();
        for (chip_name, instance, dir) in hwmon_dirs(root) {
            for ch in 1..=16u32 {
                let pwm_path = dir.join(format!("pwm{ch}"));
                let fan_path = dir.join(format!("fan{ch}_input"));
                let has_pwm = pwm_path.is_file();
                let rpm_raw = read_u64(&fan_path);
                if !has_pwm && rpm_raw.is_none() {
                    continue;
                }
                let rpm = rpm_raw.filter(|&v| v <= 20_000).map(|v| v as u32);
                if !has_pwm && rpm.unwrap_or(0) == 0 {
                    continue;
                }
                let label = read_text(&dir.join(format!("fan{ch}_label")))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| default_hwmon_label(&chip_name, ch));
                if has_pwm {
                    let pwm_val = read_u64(&pwm_path);
                    let percent = pwm_val.map(pwm_to_percent);
                    let enable = read_u64(&dir.join(format!("pwm{ch}_enable")));
                    let mode = match enable {
                        Some(0) => FanMode::Full,
                        Some(1) => {
                            if percent.is_some_and(|p| p >= 100) {
                                FanMode::Full
                            } else {
                                FanMode::Manual
                            }
                        }
                        _ => FanMode::Auto,
                    };
                    let target_percent = match mode {
                        FanMode::Manual => percent,
                        FanMode::Full => Some(100),
                        FanMode::Auto => None,
                    };
                    out.push(HostFanControl {
                        id: format!("hwmon:{chip_name}:{instance}:pwm{ch}"),
                        label,
                        rpm,
                        percent,
                        target_percent,
                        min_rpm: None,
                        max_rpm: None,
                        mode,
                        controllable: true,
                    });
                } else {
                    out.push(HostFanControl {
                        id: format!("hwmon:{chip_name}:{instance}:fan{ch}"),
                        label,
                        rpm,
                        percent: None,
                        target_percent: None,
                        min_rpm: None,
                        max_rpm: None,
                        mode: FanMode::Auto,
                        controllable: false,
                    });
                }
            }
        }
        out
    }

    pub(super) fn set_hwmon(root: &Path, id: &str, target: FanTarget) -> Result<()> {
        let rest = id
            .strip_prefix("hwmon:")
            .ok_or_else(|| anyhow::anyhow!("malformed hwmon fan id: {id}"))?;
        let mut parts = rest.rsplitn(3, ':');
        let channel_part = parts
            .next()
            .ok_or_else(|| anyhow::anyhow!("malformed hwmon fan id: {id}"))?;
        let instance: usize = parts
            .next()
            .ok_or_else(|| anyhow::anyhow!("malformed hwmon fan id: {id}"))?
            .parse()
            .context("invalid hwmon instance")?;
        let chip = parts
            .next()
            .ok_or_else(|| anyhow::anyhow!("malformed hwmon fan id: {id}"))?;
        let ch: u32 = channel_part
            .strip_prefix("pwm")
            .ok_or_else(|| anyhow::anyhow!("This fan is read-only ({id})."))?
            .parse()
            .context("invalid pwm channel")?;

        let dir = hwmon_dirs(root)
            .into_iter()
            .find(|(name, inst, _)| name == chip && *inst == instance)
            .map(|(_, _, dir)| dir)
            .ok_or_else(|| anyhow::anyhow!("Fan {id} is no longer present."))?;

        let pwm_path = dir.join(format!("pwm{ch}"));
        let enable_path = dir.join(format!("pwm{ch}_enable"));
        match target {
            FanTarget::Auto => {
                if !enable_path.is_file() {
                    bail!("This fan does not expose an automatic mode switch.");
                }
                if let Err(err) = write_sysfs(&enable_path, "2") {
                    // Some drivers (e.g. certain nct/it87 chips) use 5 or 3 for auto;
                    // only retry on EINVAL, never on PermissionDenied.
                    if err.kind() == ErrorKind::InvalidInput {
                        write_sysfs(&enable_path, "3")
                            .or_else(|_| write_sysfs(&enable_path, "5"))
                            .map_err(|e| format_sysfs_error(&enable_path, e))?;
                    } else {
                        return Err(format_sysfs_error(&enable_path, err));
                    }
                }
            }
            FanTarget::Percent(pct) => {
                if enable_path.is_file() {
                    write_sysfs(&enable_path, "1")
                        .map_err(|e| format_sysfs_error(&enable_path, e))?;
                }
                let pwm = percent_to_pwm(pct);
                write_sysfs(&pwm_path, &pwm.to_string())
                    .map_err(|e| format_sysfs_error(&pwm_path, e))?;
            }
            FanTarget::Full => {
                if enable_path.is_file()
                    && let Err(err) = write_sysfs(&enable_path, "1")
                {
                    if err.kind() == ErrorKind::InvalidInput {
                        write_sysfs(&enable_path, "0")
                            .map_err(|e| format_sysfs_error(&enable_path, e))?;
                        return Ok(());
                    }
                    return Err(format_sysfs_error(&enable_path, err));
                }
                write_sysfs(&pwm_path, "255").map_err(|e| format_sysfs_error(&pwm_path, e))?;
            }
        }
        Ok(())
    }

    fn write_sysfs(path: &Path, value: &str) -> std::io::Result<()> {
        fs::write(path, value)
    }

    fn format_sysfs_error(path: &Path, err: std::io::Error) -> anyhow::Error {
        if err.kind() == ErrorKind::PermissionDenied {
            anyhow::anyhow!(
                "Permission denied writing {}. Grant write access via udev rules or run the host with elevated permissions.",
                path.display()
            )
        } else {
            anyhow::anyhow!("Failed writing {}: {err}", path.display())
        }
    }

    fn hwmon_dirs(root: &Path) -> Vec<(String, usize, PathBuf)> {
        let Ok(entries) = fs::read_dir(root) else {
            return Vec::new();
        };
        let mut dirs: Vec<(u32, String, PathBuf)> = entries
            .flatten()
            .map(|entry| {
                let fname = entry.file_name();
                let fname = fname.to_string_lossy().into_owned();
                let order = fname
                    .strip_prefix("hwmon")
                    .and_then(|n| n.parse::<u32>().ok())
                    .unwrap_or(u32::MAX);
                let path = entry.path();
                let name = read_text(&path.join("name"))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| fname.clone());
                (order, name, path)
            })
            .collect();
        dirs.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let mut counts: HashMap<String, usize> = HashMap::new();
        dirs.into_iter()
            .map(|(_, name, path)| {
                let inst = counts.entry(name.clone()).or_insert(0);
                let idx = *inst;
                *inst += 1;
                (name, idx, path)
            })
            .collect()
    }

    fn default_hwmon_label(chip: &str, ch: u32) -> String {
        match chip {
            "amdgpu" => format!("AMD GPU Fan {ch}"),
            "thinkpad" => format!("ThinkPad Fan {ch}"),
            "applesmc" => format!("Mac Fan {ch}"),
            _ => format!("Fan {ch}"),
        }
    }

    fn read_text(path: &Path) -> Option<String> {
        Some(fs::read_to_string(path).ok()?.trim().to_owned())
    }

    fn read_u64(path: &Path) -> Option<u64> {
        read_text(path)?.parse().ok()
    }
}

#[cfg(windows)]
mod windows {
    use anyhow::{Result, bail};

    use super::{FanMode, FanTarget, HostFanControl, nvml};

    pub(super) fn list() -> Vec<HostFanControl> {
        let mut out = nvml::list();
        let has_nvml = !out.is_empty();
        for (index, (adapter_name, rpm)) in crate::hardware::windows_sensors::gpu_fan_rpms()
            .into_iter()
            .enumerate()
        {
            if has_nvml && adapter_name.to_ascii_lowercase().contains("nvidia") {
                continue;
            }
            out.push(HostFanControl {
                id: format!("d3dkmt:{index}"),
                label: format!("{adapter_name} Fan"),
                rpm: Some(rpm),
                percent: None,
                target_percent: None,
                min_rpm: None,
                max_rpm: None,
                mode: FanMode::Auto,
                controllable: false,
            });
        }
        out
    }

    pub(super) fn set_one(id: &str, target: FanTarget) -> Result<()> {
        if id.starts_with("nvml:") {
            let (gpu, fan) = nvml::parse_id(id)?;
            return match nvml::set(gpu, fan, target) {
                Ok(()) => Ok(()),
                Err(nvml::SetError::NoPermission) => bail!(
                    "Permission denied changing NVIDIA GPU fan speed. Run Computer Link as administrator if your driver requires it."
                ),
                Err(nvml::SetError::Other(err)) => Err(err),
            };
        }
        bail!("This fan is read-only ({id}).");
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use anyhow::{Context, Result, bail};

    use super::{FanTarget, HostFanControl};

    pub(super) fn list() -> Vec<HostFanControl> {
        crate::hardware::macos_sensors::Smc::open()
            .map(|smc| smc.fan_controls())
            .unwrap_or_default()
    }

    pub(super) fn set_one(id: &str, target: FanTarget) -> Result<()> {
        let index: u8 = id
            .strip_prefix("smc:")
            .ok_or_else(|| anyhow::anyhow!("Unknown fan identifier: {id}"))?
            .parse()
            .context("invalid SMC fan index")?;
        let Some(smc) = crate::hardware::macos_sensors::Smc::open() else {
            bail!("Apple SMC is not available on this Mac.");
        };
        smc.set_fan(index, target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pwm_and_percent_round_trip() {
        assert_eq!(pwm_to_percent(0), 0);
        assert_eq!(pwm_to_percent(128), 50);
        assert_eq!(pwm_to_percent(255), 100);
        assert_eq!(pwm_to_percent(999), 100);

        assert_eq!(percent_to_pwm(0), 0);
        assert_eq!(percent_to_pwm(50), 128);
        assert_eq!(percent_to_pwm(100), 255);
        assert_eq!(percent_to_pwm(200), 255);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_hwmon_discovers_and_controls_pwm_and_readonly_fans() {
        let tmp = tempfile::tempdir().unwrap();
        let hw0 = tmp.path().join("hwmon0");
        std::fs::create_dir_all(&hw0).unwrap();
        std::fs::write(hw0.join("name"), "nct6775\n").unwrap();
        std::fs::write(hw0.join("fan1_label"), "CPU Fan\n").unwrap();
        std::fs::write(hw0.join("fan1_input"), "1200\n").unwrap();
        std::fs::write(hw0.join("pwm1"), "128\n").unwrap();
        std::fs::write(hw0.join("pwm1_enable"), "2\n").unwrap();

        // Fan 2: read-only tach (no pwm2).
        std::fs::write(hw0.join("fan2_label"), "Chassis Fan\n").unwrap();
        std::fs::write(hw0.join("fan2_input"), "900\n").unwrap();

        // Fan 3: controllable zero-RPM fan (0 RPM but pwm3 exists).
        std::fs::write(hw0.join("fan3_input"), "0\n").unwrap();
        std::fs::write(hw0.join("pwm3"), "0\n").unwrap();
        std::fs::write(hw0.join("pwm3_enable"), "2\n").unwrap();

        let fans = linux::list_hwmon(tmp.path());
        assert_eq!(fans.len(), 3);
        assert_eq!(fans[0].id, "hwmon:nct6775:0:pwm1");
        assert_eq!(fans[0].label, "CPU Fan");
        assert_eq!(fans[0].rpm, Some(1200));
        assert_eq!(fans[0].percent, Some(50));
        assert_eq!(fans[0].mode, FanMode::Auto);
        assert!(fans[0].controllable);

        assert_eq!(fans[1].id, "hwmon:nct6775:0:fan2");
        assert_eq!(fans[1].label, "Chassis Fan");
        assert_eq!(fans[1].rpm, Some(900));
        assert!(!fans[1].controllable);

        assert_eq!(fans[2].id, "hwmon:nct6775:0:pwm3");
        assert_eq!(fans[2].rpm, Some(0));
        assert!(fans[2].controllable);

        // Set manual 75%.
        linux::set_hwmon(tmp.path(), "hwmon:nct6775:0:pwm1", FanTarget::Percent(75)).unwrap();
        assert_eq!(
            std::fs::read_to_string(hw0.join("pwm1_enable")).unwrap(),
            "1"
        );
        assert_eq!(std::fs::read_to_string(hw0.join("pwm1")).unwrap(), "191");
        let after_manual = linux::list_hwmon(tmp.path());
        assert_eq!(after_manual[0].mode, FanMode::Manual);
        assert_eq!(after_manual[0].percent, Some(75));
        assert_eq!(after_manual[0].target_percent, Some(75));

        // Set Full.
        linux::set_hwmon(tmp.path(), "hwmon:nct6775:0:pwm1", FanTarget::Full).unwrap();
        assert_eq!(
            std::fs::read_to_string(hw0.join("pwm1_enable")).unwrap(),
            "1"
        );
        assert_eq!(std::fs::read_to_string(hw0.join("pwm1")).unwrap(), "255");
        let after_full = linux::list_hwmon(tmp.path());
        assert_eq!(after_full[0].mode, FanMode::Full);

        // Restore Auto.
        linux::set_hwmon(tmp.path(), "hwmon:nct6775:0:pwm1", FanTarget::Auto).unwrap();
        assert_eq!(
            std::fs::read_to_string(hw0.join("pwm1_enable")).unwrap(),
            "2"
        );
        let after_auto = linux::list_hwmon(tmp.path());
        assert_eq!(after_auto[0].mode, FanMode::Auto);

        // Read-only fan refuses writes.
        assert!(linux::set_hwmon(tmp.path(), "hwmon:nct6775:0:fan2", FanTarget::Full).is_err());
    }
}
