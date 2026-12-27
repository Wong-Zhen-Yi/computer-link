//! Fan telemetry and speed control across Linux, Windows, and macOS —
//! built-in, with no third-party monitoring apps required.
//!
//! - **Linux**: discovers and controls motherboard CPU/case and AMD-GPU fans
//!   via `/sys/class/hwmon/hwmon*` (`pwm{N}`, `pwm{N}_enable`, `fan{N}_input`,
//!   `fan{N}_label`), falls back to our own direct Super I/O reader
//!   ([`superio`]) over `/dev/port` when no kernel hwmon driver is loaded, and
//!   controls NVIDIA GPU fans via `libnvidia-ml.so.1` (falling back to
//!   `nvidia-settings` on X11 when NVML denies permission).
//! - **Windows**: discovers and controls NVIDIA GPU fans via `nvml.dll`,
//!   discovers and controls ASUS motherboard CPU/case fans via built-in ACPI
//!   WMI (`root\WMI` `ASUSHW` talking to the onboard Nuvoton Super I/O chip),
//!   reads other GPU fan RPMs via Windows `D3DKMT`, and reads built-in ACPI
//!   `Win32_Fan` sensors from `root\cimv2`.
//! - **macOS**: discovers and controls Apple SMC fans (`F{i}Ac`, `F{i}Mn`,
//!   `F{i}Mx`, `F{i}Tg`, `F{i}Md` / `FS! `, `F{i}ID`).

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) mod superio;

use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::lan::Route;
use crate::net::Traffic;
#[cfg(any(target_os = "linux", windows, test))]
use crate::proto::FanMode;
use crate::proto::{self, FanTarget, HostFanControl, HostFans, Reply, Request};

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

/// The fans the load feed shows, without waiting for slow probes, and whether
/// newer readings are on their way. Windows reads motherboard fans through
/// PowerShell, which can take many seconds, so those come from the last probe
/// while a background one replaces them. The other systems read them directly.
pub(crate) fn latest() -> (Vec<HostFanControl>, bool) {
    #[cfg(windows)]
    {
        windows::latest()
    }
    #[cfg(not(windows))]
    {
        (list(), false)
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

#[cfg_attr(not(any(target_os = "linux", windows, test)), allow(dead_code))]
fn pwm_to_percent(pwm: u64) -> u8 {
    let clamped = pwm.min(255) as f64;
    ((clamped * 100.0) / 255.0).round().clamp(0.0, 100.0) as u8
}

#[cfg_attr(not(any(target_os = "linux", windows, test)), allow(dead_code))]
fn percent_to_pwm(percent: u8) -> u8 {
    let clamped = f64::from(percent.min(100));
    ((clamped * 255.0) / 100.0).round().clamp(0.0, 255.0) as u8
}

/// Dynamic NVML loader shared by Linux (`libnvidia-ml.so.1`) and Windows (`nvml.dll`).
#[cfg(any(target_os = "linux", windows))]
pub(crate) mod nvml {
    use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
    use std::ptr::null_mut;

    use anyhow::Result;

    use super::{FanMode, FanTarget, HostFanControl};

    const NVML_SUCCESS: c_int = 0;
    const NVML_ERROR_NO_PERMISSION: c_int = 4;
    const NVML_FAN_POLICY_MANUAL: c_uint = 1;

    type NvmlDevice = *mut c_void;

    #[repr(C)]
    #[derive(Default)]
    struct Utilization {
        gpu: c_uint,
        memory: c_uint,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Memory {
        total: u64,
        free: u64,
        used: u64,
    }
    type ReadUtil = unsafe extern "C" fn(NvmlDevice, *mut Utilization) -> c_int;
    type ReadMemory = unsafe extern "C" fn(NvmlDevice, *mut Memory) -> c_int;
    type ReadTemp = unsafe extern "C" fn(NvmlDevice, c_uint, *mut c_uint) -> c_int;
    type ReadPower = unsafe extern "C" fn(NvmlDevice, *mut c_uint) -> c_int;

    type InitFn = unsafe extern "C" fn() -> c_int;
    type ShutdownFn = unsafe extern "C" fn() -> c_int;
    type DeviceCountFn = unsafe extern "C" fn(*mut c_uint) -> c_int;
    type DeviceByIndexFn = unsafe extern "C" fn(c_uint, *mut NvmlDevice) -> c_int;
    type DeviceNameFn = unsafe extern "C" fn(NvmlDevice, *mut c_char, c_uint) -> c_int;
    type NumFansFn = unsafe extern "C" fn(NvmlDevice, *mut c_uint) -> c_int;
    #[repr(C)]
    struct NvmlFanSpeedInfo {
        version: c_uint,
        fan: c_uint,
        speed: c_uint,
    }

    const NVML_FAN_SPEED_INFO_V1: c_uint =
        (std::mem::size_of::<NvmlFanSpeedInfo>() as c_uint) | (1 << 24);

    type GetFanSpeedV2Fn = unsafe extern "C" fn(NvmlDevice, c_uint, *mut c_uint) -> c_int;
    type GetFanSpeedFn = unsafe extern "C" fn(NvmlDevice, *mut c_uint) -> c_int;
    type GetFanSpeedRpmFn = unsafe extern "C" fn(NvmlDevice, *mut NvmlFanSpeedInfo) -> c_int;
    type GetTargetFanSpeedFn = unsafe extern "C" fn(NvmlDevice, c_uint, *mut c_uint) -> c_int;
    type GetFanPolicyV2Fn = unsafe extern "C" fn(NvmlDevice, c_uint, *mut c_uint) -> c_int;
    type SetFanSpeedV2Fn = unsafe extern "C" fn(NvmlDevice, c_uint, c_uint) -> c_int;
    type SetDefaultFanSpeedV2Fn = unsafe extern "C" fn(NvmlDevice, c_uint) -> c_int;

    pub(super) enum SetError {
        NoPermission,
        Other(anyhow::Error),
    }

    struct Lib {
        /// Kept alive for the lifetime of the process so `dlclose`/`FreeLibrary`
        /// is not called per poll; repeated NVML init/shutdown+unload cycles on
        /// Linux leak an `eventfd2(0, EFD_CLOEXEC)` descriptor on every call.
        _handle: *mut c_void,
        utilization: Option<ReadUtil>,
        memory: Option<ReadMemory>,
        temperature: Option<ReadTemp>,
        power: Option<ReadPower>,
        device_count: DeviceCountFn,
        device_by_index: DeviceByIndexFn,
        device_name: Option<DeviceNameFn>,
        num_fans: Option<NumFansFn>,
        get_fan_speed_v2: Option<GetFanSpeedV2Fn>,
        get_fan_speed: Option<GetFanSpeedFn>,
        get_fan_speed_rpm: Option<GetFanSpeedRpmFn>,
        get_target_fan_speed: Option<GetTargetFanSpeedFn>,
        get_fan_policy_v2: Option<GetFanPolicyV2Fn>,
        set_fan_speed_v2: Option<SetFanSpeedV2Fn>,
        set_default_fan_speed_v2: Option<SetDefaultFanSpeedV2Fn>,
    }

    // SAFETY: `Lib` holds a process-wide NVML library handle and immutable C
    // function pointers; NVML APIs are documented thread-safe once initialized.
    unsafe impl Send for Lib {}
    unsafe impl Sync for Lib {}

    impl Lib {
        fn get() -> Option<&'static Self> {
            static INSTANCE: std::sync::OnceLock<Option<Lib>> = std::sync::OnceLock::new();
            INSTANCE.get_or_init(Self::open).as_ref()
        }

        fn open() -> Option<Self> {
            let handle = open_library()?;
            // SAFETY: symbols come from the loaded NVML shared library and match NVIDIA's C ABI.
            unsafe {
                let Some(init): Option<InitFn> =
                    load_sym(handle, c"nvmlInit_v2").or_else(|| load_sym(handle, c"nvmlInit"))
                else {
                    close_library(handle);
                    return None;
                };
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
                    _handle: handle,
                    device_count,
                    device_by_index,
                    utilization: load_sym(handle, c"nvmlDeviceGetUtilizationRates"),
                    memory: load_sym(handle, c"nvmlDeviceGetMemoryInfo"),
                    temperature: load_sym(handle, c"nvmlDeviceGetTemperature"),
                    power: load_sym(handle, c"nvmlDeviceGetPowerUsage"),
                    device_name: load_sym(handle, c"nvmlDeviceGetName"),
                    num_fans: load_sym(handle, c"nvmlDeviceGetNumFans"),
                    get_fan_speed_v2: load_sym(handle, c"nvmlDeviceGetFanSpeed_v2"),
                    get_fan_speed: load_sym(handle, c"nvmlDeviceGetFanSpeed"),
                    get_fan_speed_rpm: load_sym(handle, c"nvmlDeviceGetFanSpeedRPM"),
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
            short_gpu_name(&self.full_name(dev, gpu))
        }

        fn full_name(&self, dev: NvmlDevice, gpu: u32) -> String {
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
                        return text;
                    }
                }
            }
            format!("NVIDIA GPU {}", gpu + 1)
        }
    }

    fn short_gpu_name(name: &str) -> String {
        name.strip_prefix("NVIDIA GeForce ")
            .or_else(|| name.strip_prefix("NVIDIA "))
            .unwrap_or(name)
            .to_owned()
    }

    /// NVML reports memory in bytes and power in milliwatts. A missing
    /// sensor does not invalidate the other readings on that adapter.
    pub(crate) fn readings() -> Vec<crate::hardware::Gpu> {
        let Some(lib) = Lib::get() else { return vec![] };
        let mut count = 0;
        // SAFETY: pointers are the matching NVML v1 output layouts, devices
        // belong to the process-wide library, sensor 0 is the GPU itself.
        unsafe {
            if (lib.device_count)(&mut count) != NVML_SUCCESS {
                return vec![];
            }
            (0..count.min(32))
                .filter_map(|i| {
                    let dev = lib.device(i)?;
                    let mut util = Utilization::default();
                    let mut mem = Memory::default();
                    let (mut temp, mut mw) = (0, 0);
                    let memory = lib
                        .memory
                        .is_some_and(|get| get(dev, &mut mem) == NVML_SUCCESS);
                    Some(crate::hardware::Gpu {
                        name: lib.full_name(dev, i),
                        percent: lib
                            .utilization
                            .filter(|get| get(dev, &mut util) == NVML_SUCCESS)
                            .map(|_| util.gpu.min(100) as u8),
                        celsius: lib
                            .temperature
                            .filter(|get| get(dev, 0, &mut temp) == NVML_SUCCESS)
                            .and_then(|_| u8::try_from(temp).ok()),
                        memory_total: memory.then_some(mem.total),
                        memory_used: memory.then_some(mem.used),
                        watts: lib
                            .power
                            .filter(|get| get(dev, &mut mw) == NVML_SUCCESS && mw < 2_000_000)
                            .map(|_| f64::from(mw) / 1000.0),
                    })
                })
                .collect()
        }
    }

    pub(super) fn list() -> Vec<HostFanControl> {
        let Some(lib) = Lib::get() else {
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
                let rpm = lib.get_fan_speed_rpm.and_then(|f| {
                    let mut info = NvmlFanSpeedInfo {
                        version: NVML_FAN_SPEED_INFO_V1,
                        fan,
                        speed: 0,
                    };
                    // SAFETY: `info` matches `nvmlFanSpeedInfo_t` v1 layout.
                    if unsafe { f(dev, &mut info) } == NVML_SUCCESS
                        && info.speed > 0
                        && info.speed <= 20_000
                    {
                        Some(info.speed)
                    } else {
                        None
                    }
                });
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
                    rpm,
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
        let Some(lib) = Lib::get() else {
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
        let has_board_hwmon = out.iter().any(|fan| {
            fan.id.starts_with("hwmon:")
                && !fan.id.starts_with("hwmon:amdgpu:")
                && !fan.id.starts_with("hwmon:nouveau:")
                && !fan.id.starts_with("hwmon:i915:")
                && !fan.id.starts_with("hwmon:xe:")
        });
        if !has_board_hwmon && let Some(mut port) = super::superio::DevPort::open() {
            out.extend(super::superio::list_fans(&mut port));
        }
        out.extend(nvml::list());
        out
    }

    pub(super) fn set_one(id: &str, target: FanTarget) -> Result<()> {
        if id.starts_with("hwmon:") {
            return set_hwmon(Path::new(HWMON_ROOT), id, target);
        }
        if id.starts_with("sio:") {
            let mut port = super::superio::DevPort::open().ok_or_else(|| {
                anyhow::anyhow!(
                    "Permission denied opening /dev/port. Run `cl config` to enable your motherboard's Linux hwmon driver for non-root fan control."
                )
            })?;
            return super::superio::set_fan(&mut port, id, target);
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
        for (chip_name, instance, raw_dir) in hwmon_dirs(root) {
            let dir = resolve_hwmon_attr_dir(&raw_dir);
            let channels = hwmon_channels(&dir);
            if channels.is_empty() {
                continue;
            }
            let has_explicit_cpu = channels.iter().any(|&ch| {
                read_text(&dir.join(format!("fan{ch}_label")))
                    .is_some_and(|s| s.to_ascii_lowercase().contains("cpu"))
            });
            let mut unnamed_case = 0u32;
            for ch in channels {
                let pwm_path = dir.join(format!("pwm{ch}"));
                let fan_path = dir.join(format!("fan{ch}_input"));
                let has_pwm = pwm_path.is_file();
                let driver_writable = has_pwm && pwm_driver_writable(&pwm_path);
                let pwm_val = has_pwm.then(|| read_u64(&pwm_path)).flatten();
                let rpm_raw = read_u64(&fan_path);
                if !has_pwm && rpm_raw.is_none() {
                    continue;
                }
                let rpm = rpm_raw.filter(|&v| v <= 20_000).map(|v| v as u32);
                if !driver_writable && rpm.unwrap_or(0) == 0 {
                    continue;
                }
                // Motherboard Super I/O chips expose 6-8 PWM headers even when
                // most are empty: if PWM is non-zero yet tach reads 0 RPM, no
                // fan is connected to that header. (Keep real zero-RPM fans
                // where pwm is 0.)
                if is_motherboard_superio(&chip_name)
                    && rpm == Some(0)
                    && pwm_val.is_some_and(|p| p > 0)
                {
                    continue;
                }
                let label = read_text(&dir.join(format!("fan{ch}_label")))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        default_hwmon_label(&chip_name, ch, has_explicit_cpu, &mut unnamed_case)
                    });
                if driver_writable {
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
                        percent: pwm_val.map(pwm_to_percent),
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

    fn resolve_hwmon_attr_dir(dir: &Path) -> PathBuf {
        if !hwmon_channels(dir).is_empty() {
            return dir.to_path_buf();
        }
        let dev = dir.join("device");
        if !hwmon_channels(&dev).is_empty() {
            return dev;
        }
        dir.to_path_buf()
    }

    fn hwmon_channels(dir: &Path) -> Vec<u32> {
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut channels = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let parsed = name
                .strip_prefix("pwm")
                .filter(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|rest| rest.parse::<u32>().ok())
                .or_else(|| {
                    name.strip_prefix("fan")?
                        .strip_suffix("_input")?
                        .parse::<u32>()
                        .ok()
                });
            if let Some(ch) = parsed
                && !channels.contains(&ch)
            {
                channels.push(ch);
            }
        }
        channels.sort_unstable();
        channels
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

        let raw_dir = hwmon_dirs(root)
            .into_iter()
            .find(|(name, inst, _)| name == chip && *inst == instance)
            .map(|(_, _, dir)| dir)
            .ok_or_else(|| anyhow::anyhow!("Fan {id} is no longer present."))?;
        let dir = resolve_hwmon_attr_dir(&raw_dir);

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

    fn pwm_driver_writable(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|meta| (meta.permissions().mode() & 0o222) != 0)
            .unwrap_or(false)
    }

    fn write_sysfs(path: &Path, value: &str) -> std::io::Result<()> {
        fs::write(path, value)
    }

    fn format_sysfs_error(path: &Path, err: std::io::Error) -> anyhow::Error {
        if err.kind() == ErrorKind::PermissionDenied {
            if !pwm_driver_writable(path) {
                anyhow::anyhow!(
                    "{} is read-only in the current kernel hwmon driver. Run `cl config` to check driver setup (e.g. nct6687d for MSI NCT6687D boards).",
                    path.display()
                )
            } else {
                anyhow::anyhow!(
                    "Permission denied writing {}. Run `cl config` to install the hwmon udev rule for non-root fan control.",
                    path.display()
                )
            }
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

    fn is_motherboard_superio(chip: &str) -> bool {
        let lower = chip.to_ascii_lowercase();
        lower.starts_with("nct6")
            || lower.starts_with("it86")
            || lower.starts_with("it87")
            || lower.starts_with("f718")
            || lower.starts_with("w836")
            || lower.starts_with("asus-ec")
            || lower.starts_with("gigabyte")
            || lower.starts_with("msi-ec")
            || lower.starts_with("corsair")
            || lower.starts_with("nzxt")
            || lower.starts_with("aquacomputer")
    }

    fn default_hwmon_label(
        chip: &str,
        ch: u32,
        has_explicit_cpu: bool,
        unnamed_case: &mut u32,
    ) -> String {
        match chip {
            "amdgpu" => format!("AMD GPU Fan {ch}"),
            "nouveau" | "i915" | "xe" => format!("GPU Fan {ch}"),
            "thinkpad" => format!("ThinkPad Fan {ch}"),
            "applesmc" => format!("Mac Fan {ch}"),
            _ if is_motherboard_superio(chip) => {
                if ch == 1 && !has_explicit_cpu {
                    "CPU Fan".to_owned()
                } else {
                    *unnamed_case += 1;
                    format!("Case Fan {}", *unnamed_case)
                }
            }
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

/// Pure parsers for Windows built-in ACPI `Win32_Fan` and ASUS WMI `ASUSHW`
/// output (no third-party apps or drivers).
#[cfg(any(windows, test))]
mod win_parse {
    use super::{FanMode, HostFanControl, pwm_to_percent};

    /// Standard Nuvoton NCT67xx fan channel layout exposed via ASUS `ASUSHW`
    /// banked HWM calls (`asio_hw_fun21`/`asio_hw_fun22`): `(bank, label)`.
    pub(super) const ASUSHW_NCT67_CHANNELS: [(u8, &str); 6] = [
        (1, "Case Fan 1"),
        (2, "CPU Fan"),
        (3, "Case Fan 2"),
        (8, "Case Fan 3"),
        (9, "Case Fan 4"),
        (10, "Case Fan 5"),
    ];

    /// Parses `<idx>\t<rpm>\t<mode_reg>\t<pwm>` lines from ASUS WMI `ASUSHW`
    /// and returns both the fan list and observed non-manual auto mode nibbles
    /// (`(channel_index, auto_nibble)`) so restoring Auto keeps the board's
    /// original Q-Fan mode.
    pub(super) fn parse_asushw_fan_lines(output: &str) -> (Vec<HostFanControl>, Vec<(usize, u8)>) {
        let mut out = Vec::new();
        let mut auto_modes = Vec::new();
        for line in output.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 4 {
                continue;
            }
            let Ok(idx) = parts[0].trim().parse::<usize>() else {
                continue;
            };
            let Some(&(_, label)) = ASUSHW_NCT67_CHANNELS.get(idx) else {
                continue;
            };
            let Ok(rpm) = parts[1].trim().parse::<u32>() else {
                continue;
            };
            if rpm == 0 || rpm > 20_000 {
                continue;
            }
            let Ok(mode_reg) = parts[2].trim().parse::<u8>() else {
                continue;
            };
            let Ok(pwm_raw) = parts[3].trim().parse::<u8>() else {
                continue;
            };
            let percent = Some(pwm_to_percent(u64::from(pwm_raw)));
            let mode_nibble = (mode_reg >> 4) & 0x07;
            if mode_nibble != 0 {
                auto_modes.push((idx, mode_nibble));
            }
            let mode = if mode_nibble == 0 {
                if percent.is_some_and(|p| p >= 100) {
                    FanMode::Full
                } else {
                    FanMode::Manual
                }
            } else {
                FanMode::Auto
            };
            out.push(HostFanControl {
                id: format!("asushw:{idx}"),
                label: label.to_owned(),
                rpm: Some(rpm),
                percent,
                target_percent: (mode != FanMode::Auto).then_some(percent).flatten(),
                min_rpm: None,
                max_rpm: None,
                mode,
                controllable: true,
            });
        }
        (out, auto_modes)
    }

    /// Parses `<id>\t<label>\t<rpm>` lines from Windows `Win32_Fan`.
    pub(super) fn parse_acpi_fan_lines(output: &str) -> Vec<HostFanControl> {
        let mut out = Vec::new();
        for line in output.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 3 {
                continue;
            }
            let raw_id = parts[0].trim();
            let raw_label = parts[1].trim();
            let Some(rpm) = parts[2]
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0 && *v <= 20_000.0)
                .map(|v| v.round() as u32)
            else {
                continue;
            };
            let label = if raw_label.is_empty() {
                format!("Fan {}", out.len() + 1)
            } else {
                raw_label.to_owned()
            };
            let id = if raw_id.is_empty() {
                format!("acpi:{}", out.len())
            } else {
                format!("acpi:{raw_id}")
            };
            out.push(HostFanControl {
                id,
                label,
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
}

#[cfg(windows)]
mod windows {
    use std::collections::HashMap;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, bail};

    use super::{FanMode, FanTarget, HostFanControl, nvml, percent_to_pwm, win_parse};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// Fans that aren't there will not appear while Windows runs, so an empty
    /// answer is kept this long instead of starting PowerShell again.
    const ABSENT: Duration = Duration::from_secs(3600);
    /// A PowerShell that takes longer than this is stopped.
    const PROBE_LIMIT: Duration = Duration::from_secs(30);
    /// How long to wait before probing again after that.
    const RETRY: Duration = Duration::from_secs(300);
    /// [`latest`] leaves out fan speeds older than this.
    const SHOWN: Duration = Duration::from_secs(30);

    static ASUSHW: BoardProbe = BoardProbe::new(Duration::from_secs(4));
    static ACPI: BoardProbe = BoardProbe::new(Duration::from_secs(5));

    /// What one of the PowerShell probes last found.
    pub(super) struct BoardProbe {
        state: Mutex<ProbeState>,
        /// Held during a probe, so other callers wait for it instead of
        /// starting another.
        probing: Mutex<()>,
        /// How long fans that were found stay fresh.
        keep: Duration,
    }

    struct ProbeState {
        found: Option<Found>,
        /// Goes up when a fan is changed, which makes a probe that was already
        /// running out of date.
        changes: u64,
    }

    struct Found {
        at: Instant,
        keep: Duration,
        fans: Vec<HostFanControl>,
    }

    /// A [`BoardProbe`]'s last answer, read without waiting.
    pub(super) struct Look {
        pub(super) fans: Vec<HostFanControl>,
        /// The last probe found no fans.
        pub(super) absent: bool,
        /// It is time to probe again.
        pub(super) due: bool,
    }

    impl BoardProbe {
        pub(super) const fn new(keep: Duration) -> Self {
            Self {
                state: Mutex::new(ProbeState {
                    found: None,
                    changes: 0,
                }),
                probing: Mutex::new(()),
                keep,
            }
        }

        fn state(&self) -> MutexGuard<'_, ProbeState> {
            self.state.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn fresh(&self) -> Option<Vec<HostFanControl>> {
            let state = self.state();
            let found = state.found.as_ref()?;
            (found.at.elapsed() < found.keep).then(|| found.fans.clone())
        }

        pub(super) fn look(&self) -> Look {
            let state = self.state();
            let Some(found) = &state.found else {
                return Look {
                    fans: Vec::new(),
                    absent: false,
                    due: true,
                };
            };
            // `Instant` counts time asleep on Windows, so speeds from before
            // a sleep are left out too.
            let age = found.at.elapsed();
            Look {
                fans: if age < SHOWN {
                    found.fans.clone()
                } else {
                    Vec::new()
                },
                absent: found.fans.is_empty(),
                due: age >= found.keep,
            }
        }

        /// The fans, from `probe` unless the last answer is still fresh.
        /// `probe` returns `None` when it ran out of time.
        pub(super) fn get(
            &self,
            probe: impl FnOnce() -> Option<Vec<HostFanControl>>,
        ) -> Vec<HostFanControl> {
            if let Some(fans) = self.fresh() {
                return fans;
            }
            let _probing = self.probing.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(fans) = self.fresh() {
                return fans;
            }
            let changes = self.state().changes;
            let (fans, keep) = match probe() {
                Some(fans) if fans.is_empty() => (fans, ABSENT),
                Some(fans) => (fans, self.keep),
                None => (Vec::new(), RETRY),
            };
            let mut state = self.state();
            if state.changes == changes {
                state.found = Some(Found {
                    at: Instant::now(),
                    keep,
                    fans: fans.clone(),
                });
            }
            fans
        }

        /// Says a fan was changed, so the next caller probes again. The feed
        /// shows the old speeds until then.
        pub(super) fn changed(&self) {
            let mut state = self.state();
            state.changes += 1;
            if let Some(found) = &mut state.found {
                found.keep = Duration::ZERO;
            }
        }
    }

    /// Runs a read-only probe script and returns what it printed, or `None`
    /// if it took longer than [`PROBE_LIMIT`]. A script that fails prints
    /// nothing useful, so it counts as finding no fans.
    fn probe_output(script: &str) -> Option<String> {
        let mut command = Command::new("powershell.exe");
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ]);
        match output_within(command, PROBE_LIMIT) {
            Ok(output) => output,
            Err(e) => {
                log::debug!("fan probe failed: {e:#}");
                Some(String::new())
            }
        }
    }

    /// What `command` prints, or `None` if it takes longer than `limit`. It
    /// and anything it started are stopped then, and also if this process ends.
    pub(super) fn output_within(mut command: Command, limit: Duration) -> Result<Option<String>> {
        use std::io::Read;
        use std::os::windows::io::AsRawHandle;

        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        let job = crate::hosting::Job::new().and_then(|job| {
            job.assign_handle(child.as_raw_handle())?;
            Ok(job)
        });
        let stdout = child.stdout.take();
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            if let Some(mut stdout) = stdout {
                let _ = stdout.read_to_end(&mut out);
            }
            out
        });
        let deadline = Instant::now() + limit;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => break None,
            }
        };
        // Closing the job stops whatever is left in it, which also closes the
        // pipe the reader waits on.
        drop(job);
        let Some(status) = status else {
            let _ = child.kill();
            let _ = child.wait();
            log::warn!(
                "a fan probe took over {} s and was stopped",
                limit.as_secs()
            );
            return Ok(None);
        };
        let out = reader.join().unwrap_or_default();
        if !status.success() {
            bail!("the fan probe exited with {status}");
        }
        Ok(Some(String::from_utf8_lossy(&out).into_owned()))
    }

    fn asushw_auto_modes() -> &'static Mutex<HashMap<usize, u8>> {
        static MODES: OnceLock<Mutex<HashMap<usize, u8>>> = OnceLock::new();
        MODES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(super) fn list() -> Vec<HostFanControl> {
        with_gpu_fans(board_fans())
    }

    /// Set while a background thread runs [`board_fans`].
    static REFRESHING: AtomicBool = AtomicBool::new(false);

    /// See [`super::latest`].
    pub(super) fn latest() -> (Vec<HostFanControl>, bool) {
        let asus = ASUSHW.look();
        let (board, due) = if asus.absent {
            let acpi = ACPI.look();
            (acpi.fans, asus.due || acpi.due)
        } else {
            (asus.fans, asus.due)
        };
        if due && !REFRESHING.swap(true, Ordering::AcqRel) {
            struct Done;
            impl Drop for Done {
                fn drop(&mut self) {
                    REFRESHING.store(false, Ordering::Release);
                }
            }
            let done = Done;
            // A plain thread, so a slow probe can't hold up the host's exit.
            let thread = std::thread::Builder::new().name("fan-probe".into());
            if let Err(e) = thread.spawn(move || {
                let _done = done;
                board_fans();
            }) {
                log::debug!("could not start the fan probe: {e}");
            }
        }
        (with_gpu_fans(board), due)
    }

    /// Motherboard fans, waiting for PowerShell when the last answer is old.
    fn board_fans() -> Vec<HostFanControl> {
        // Built-in ASUS ACPI WMI motherboard CPU/case fans (no third-party drivers; cached).
        let asus_fans = list_asushw_fans();
        if !asus_fans.is_empty() {
            return asus_fans;
        }
        // Native Windows ACPI Win32_Fan (no third-party apps; cached).
        list_acpi_fans()
    }

    fn with_gpu_fans(board: Vec<HostFanControl>) -> Vec<HostFanControl> {
        let mut out = nvml::list();
        let has_nvml = !out.is_empty();
        out.extend(board);

        // Non-NVIDIA GPU fan RPMs from Windows D3DKMT.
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
        if let Some(rest) = id.strip_prefix("asushw:") {
            let channel: usize = rest
                .parse()
                .with_context(|| format!("invalid ASUS WMI fan channel: {id}"))?;
            set_asushw_fan(channel, target)?;
            ASUSHW.changed();
            return Ok(());
        }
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

    fn list_asushw_fans() -> Vec<HostFanControl> {
        const SCRIPT: &str = r#"$ErrorActionPreference='SilentlyContinue';
$hw = Get-CimInstance -Namespace root/WMI -ClassName ASUSHW;
if (-not $hw) { exit 0 }
$hi = (Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun19 -Arguments @{LDN=[byte]0x0B; Index=[byte]0x20}).Data;
$lo = (Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun19 -Arguments @{LDN=[byte]0x0B; Index=[byte]0x21}).Data;
$cid = (([int]$hi -shl 8) -bor [int]$lo) -band 0xFFF0;
if ($cid -notin @(0xB470,0xC330,0xC560,0xC800,0xC910,0xD120,0xD350,0xD420,0xD450,0xD800)) { exit 0 }
$banks = @(1,2,3,8,9,10);
for ($i = 0; $i -lt $banks.Length; $i++) {
  $rhi = (Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun21 -Arguments @{Bank=[byte]4; Index=[byte](0xC0 + $i*2)}).Data;
  $rlo = (Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun21 -Arguments @{Bank=[byte]4; Index=[byte](0xC1 + $i*2)}).Data;
  $rpm = ([int]$rhi -shl 8) -bor [int]$rlo;
  if ($rpm -le 0 -or $rpm -ge 65535 -or $rpm -gt 20000) { continue }
  $b = [byte]$banks[$i];
  $m = (Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun21 -Arguments @{Bank=$b; Index=[byte]0x02}).Data;
  $p = (Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun21 -Arguments @{Bank=$b; Index=[byte]0x09}).Data;
  "$i`t$rpm`t$m`t$p"
}"#;
        ASUSHW.get(|| {
            let (fans, auto_modes) = win_parse::parse_asushw_fan_lines(&probe_output(SCRIPT)?);
            if !auto_modes.is_empty()
                && let Ok(mut modes) = asushw_auto_modes().lock()
            {
                for (idx, nibble) in auto_modes {
                    modes.insert(idx, nibble);
                }
            }
            Some(fans)
        })
    }

    fn set_asushw_fan(channel: usize, target: FanTarget) -> Result<()> {
        let &(bank, _) = win_parse::ASUSHW_NCT67_CHANNELS
            .get(channel)
            .ok_or_else(|| anyhow::anyhow!("Invalid ASUS WMI fan channel {channel}"))?;
        let auto_nibble = asushw_auto_modes()
            .lock()
            .ok()
            .and_then(|m| m.get(&channel).copied())
            .filter(|&n| n != 0 && n <= 7)
            .unwrap_or(4);
        let script = match target {
            FanTarget::Auto => format!(
                "$ErrorActionPreference='Stop'; \
                 $hw = Get-CimInstance -Namespace root/WMI -ClassName ASUSHW; \
                 if (-not $hw) {{ throw 'ASUSHW WMI interface not available.' }}; \
                 $cur = [int](Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun21 -Arguments @{{Bank=[byte]{bank}; Index=[byte]0x02}}).Data; \
                 $next = [byte](($cur -band 0x8F) -bor ({auto_nibble} -shl 4)); \
                 Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun22 -Arguments @{{Bank=[byte]{bank}; Index=[byte]0x02; Data=$next}} | Out-Null"
            ),
            FanTarget::Percent(pct) => {
                let pwm = percent_to_pwm(pct);
                format!(
                    "$ErrorActionPreference='Stop'; \
                     $hw = Get-CimInstance -Namespace root/WMI -ClassName ASUSHW; \
                     if (-not $hw) {{ throw 'ASUSHW WMI interface not available.' }}; \
                     $cur = [int](Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun21 -Arguments @{{Bank=[byte]{bank}; Index=[byte]0x02}}).Data; \
                     $next = [byte]($cur -band 0x8F); \
                     Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun22 -Arguments @{{Bank=[byte]{bank}; Index=[byte]0x02; Data=$next}} | Out-Null; \
                     Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun22 -Arguments @{{Bank=[byte]{bank}; Index=[byte]0x09; Data=[byte]{pwm}}} | Out-Null"
                )
            }
            FanTarget::Full => format!(
                "$ErrorActionPreference='Stop'; \
                 $hw = Get-CimInstance -Namespace root/WMI -ClassName ASUSHW; \
                 if (-not $hw) {{ throw 'ASUSHW WMI interface not available.' }}; \
                 $cur = [int](Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun21 -Arguments @{{Bank=[byte]{bank}; Index=[byte]0x02}}).Data; \
                 $next = [byte]($cur -band 0x8F); \
                 Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun22 -Arguments @{{Bank=[byte]{bank}; Index=[byte]0x02; Data=$next}} | Out-Null; \
                 Invoke-CimMethod -InputObject $hw -MethodName asio_hw_fun22 -Arguments @{{Bank=[byte]{bank}; Index=[byte]0x09; Data=[byte]255}} | Out-Null"
            ),
        };
        let output = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &script,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .context("could not run powershell.exe for ASUS WMI fan control")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            if stderr.to_ascii_lowercase().contains("access denied")
                || stderr.to_ascii_lowercase().contains("denied")
            {
                bail!(
                    "Permission denied accessing ASUS WMI fan controls. Run Computer Link as administrator to control CPU and case fans on Windows."
                );
            }
            bail!(
                "{}",
                if stderr.is_empty() {
                    format!("ASUS WMI fan control failed ({}).", output.status)
                } else {
                    stderr
                }
            );
        }
        Ok(())
    }

    fn list_acpi_fans() -> Vec<HostFanControl> {
        const SCRIPT: &str = r#"$ErrorActionPreference='SilentlyContinue'; foreach ($f in (Get-CimInstance -ClassName Win32_Fan)) { if ($f.DesiredSpeed -gt 0) { "$($f.DeviceID)`t$($f.Name)`t$($f.DesiredSpeed)" } }"#;
        ACPI.get(|| Some(win_parse::parse_acpi_fan_lines(&probe_output(SCRIPT)?)))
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

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_hwmon_labels_unnamed_superio_cpu_and_case_fans_and_device_subdir() {
        let tmp = tempfile::tempdir().unwrap();
        let hw0 = tmp.path().join("hwmon0");
        let dev = hw0.join("device");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(hw0.join("name"), "nct6683\n").unwrap();
        std::fs::write(dev.join("fan1_input"), "1180\n").unwrap();
        std::fs::write(dev.join("pwm1"), "102\n").unwrap();
        std::fs::write(dev.join("pwm1_enable"), "2\n").unwrap();
        std::fs::write(dev.join("fan2_input"), "850\n").unwrap();
        std::fs::write(dev.join("pwm2"), "76\n").unwrap();
        std::fs::write(dev.join("pwm2_enable"), "2\n").unwrap();

        let fans = linux::list_hwmon(tmp.path());
        assert_eq!(fans.len(), 2);
        assert_eq!(fans[0].label, "CPU Fan");
        assert_eq!(fans[1].label, "Case Fan 1");
        assert!(fans[0].controllable);
        assert!(fans[1].controllable);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_hwmon_marks_readonly_pwm_uncontrollable_and_filters_unconnected_headers() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let hw0 = tmp.path().join("hwmon0");
        std::fs::create_dir_all(&hw0).unwrap();
        std::fs::write(hw0.join("name"), "nct6687\n").unwrap();

        // Connected CPU fan with 0444 read-only pwm (in-tree nct6683 on MSI boards).
        std::fs::write(hw0.join("fan1_input"), "2500\n").unwrap();
        std::fs::write(hw0.join("pwm1"), "255\n").unwrap();
        std::fs::set_permissions(hw0.join("pwm1"), std::fs::Permissions::from_mode(0o444)).unwrap();

        // Unconnected header (0 RPM with non-zero pwm).
        std::fs::write(hw0.join("fan2_input"), "0\n").unwrap();
        std::fs::write(hw0.join("pwm2"), "255\n").unwrap();
        std::fs::set_permissions(hw0.join("pwm2"), std::fs::Permissions::from_mode(0o444)).unwrap();

        // Connected case fan with 0444 read-only pwm.
        std::fs::write(hw0.join("fan3_input"), "1350\n").unwrap();
        std::fs::write(hw0.join("pwm3"), "153\n").unwrap();
        std::fs::set_permissions(hw0.join("pwm3"), std::fs::Permissions::from_mode(0o444)).unwrap();

        // Unconnected header with writable pwm (0 RPM while pwm = 255).
        std::fs::write(hw0.join("fan4_input"), "0\n").unwrap();
        std::fs::write(hw0.join("pwm4"), "255\n").unwrap();

        let fans = linux::list_hwmon(tmp.path());
        assert_eq!(
            fans.len(),
            2,
            "unconnected headers should be filtered: {fans:?}"
        );
        assert_eq!(fans[0].label, "CPU Fan");
        assert_eq!(fans[0].rpm, Some(2500));
        assert_eq!(fans[0].percent, Some(100));
        assert!(!fans[0].controllable);
        assert_eq!(fans[1].label, "Case Fan 1");
        assert_eq!(fans[1].rpm, Some(1350));
        assert_eq!(fans[1].percent, Some(60));
        assert!(!fans[1].controllable);
    }

    #[cfg(windows)]
    fn board_fan(rpm: u32) -> HostFanControl {
        HostFanControl {
            id: "asushw:0".into(),
            label: "CPU Fan".into(),
            rpm: Some(rpm),
            percent: None,
            target_percent: None,
            min_rpm: None,
            max_rpm: None,
            mode: FanMode::Auto,
            controllable: true,
        }
    }

    #[cfg(windows)]
    #[test]
    fn looking_at_board_fans_never_waits_for_a_running_probe() {
        use std::sync::mpsc;
        let probe = windows::BoardProbe::new(Duration::from_secs(60));
        let (started_tx, started) = mpsc::channel();
        let (finish, finish_rx) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let probe = &probe;
            let slow = scope.spawn(move || {
                probe.get(|| {
                    started_tx.send(()).unwrap();
                    finish_rx.recv().unwrap();
                    Some(vec![board_fan(900)])
                })
            });
            started.recv().unwrap();
            // Would deadlock here if it waited.
            let look = probe.look();
            assert!(look.fans.is_empty() && look.due && !look.absent);
            // A second caller shares the running probe.
            let waiting = scope.spawn(move || probe.get(|| panic!("probed twice")));
            finish.send(()).unwrap();
            assert_eq!(slow.join().unwrap(), vec![board_fan(900)]);
            assert_eq!(waiting.join().unwrap(), vec![board_fan(900)]);
        });
        let look = probe.look();
        assert_eq!(look.fans, vec![board_fan(900)]);
        assert!(!look.due && !look.absent);
    }

    #[cfg(windows)]
    #[test]
    fn absent_and_timed_out_board_fans_are_not_probed_again_at_once() {
        for answer in [Some(Vec::new()), None] {
            let probe = windows::BoardProbe::new(Duration::ZERO);
            assert!(probe.get(|| answer).is_empty());
            let look = probe.look();
            assert!(look.absent && !look.due);
            assert!(probe.get(|| panic!("probed again")).is_empty());
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_fan_change_outdates_a_probe_that_was_already_running() {
        let probe = windows::BoardProbe::new(Duration::from_secs(60));
        probe.get(|| Some(vec![board_fan(800)]));
        probe.changed();
        let look = probe.look();
        assert_eq!(look.fans, vec![board_fan(800)], "still shown meanwhile");
        assert!(look.due);
        probe.get(|| {
            probe.changed();
            Some(vec![board_fan(900)])
        });
        assert!(probe.look().due, "the change came after that probe began");
        assert_eq!(
            probe.get(|| Some(vec![board_fan(1500)])),
            vec![board_fan(1500)]
        );
        assert!(!probe.look().due);
    }

    #[cfg(windows)]
    #[test]
    fn a_hung_probe_is_stopped_with_everything_it_started() {
        // `ping` inherits the output pipe, so this only returns promptly when
        // it is stopped along with `cmd`.
        let mut hung = std::process::Command::new("cmd.exe");
        hung.args(["/c", "ping -n 120 127.0.0.1"]);
        let began = std::time::Instant::now();
        let output = windows::output_within(hung, Duration::from_millis(300)).unwrap();
        assert_eq!(output, None);
        assert!(began.elapsed() < Duration::from_secs(60));

        let mut quick = std::process::Command::new("cmd.exe");
        quick.args(["/c", "echo 1200"]);
        let output = windows::output_within(quick, Duration::from_secs(60)).unwrap();
        assert_eq!(output.as_deref().map(str::trim), Some("1200"));

        let mut failing = std::process::Command::new("cmd.exe");
        failing.args(["/c", "exit 3"]);
        assert!(windows::output_within(failing, Duration::from_secs(60)).is_err());
    }

    #[test]
    fn windows_acpi_fan_parser_reads_native_win32_fans() {
        let lines = "FAN0\tCPU Fan\t1310\nFAN1\tChassis Fan\t820\nFAN2\tStopped\t0\n";
        let fans = win_parse::parse_acpi_fan_lines(lines);
        assert_eq!(fans.len(), 2);
        assert_eq!(fans[0].id, "acpi:FAN0");
        assert_eq!(fans[0].label, "CPU Fan");
        assert_eq!(fans[0].rpm, Some(1310));
        assert_eq!(fans[1].id, "acpi:FAN1");
        assert_eq!(fans[1].label, "Chassis Fan");
        assert_eq!(fans[1].rpm, Some(820));
    }

    #[test]
    fn windows_asushw_parser_reads_cpu_and_case_fans_and_modes() {
        // Channel 0 = Case Fan 1 (Auto mode 4 -> 0x40, 66% PWM = 168)
        // Channel 1 = CPU Fan (Manual mode 0 -> 0x00, 78% PWM = 200)
        // Channel 2 = empty header (0 RPM -> skipped)
        let lines = "0\t1025\t64\t168\n1\t1223\t0\t200\n2\t0\t64\t168\n";
        let (fans, auto_modes) = win_parse::parse_asushw_fan_lines(lines);
        assert_eq!(fans.len(), 2);
        assert_eq!(fans[0].id, "asushw:0");
        assert_eq!(fans[0].label, "Case Fan 1");
        assert_eq!(fans[0].rpm, Some(1025));
        assert_eq!(fans[0].percent, Some(66));
        assert_eq!(fans[0].mode, FanMode::Auto);
        assert_eq!(fans[0].target_percent, None);
        assert!(fans[0].controllable);

        assert_eq!(fans[1].id, "asushw:1");
        assert_eq!(fans[1].label, "CPU Fan");
        assert_eq!(fans[1].rpm, Some(1223));
        assert_eq!(fans[1].percent, Some(78));
        assert_eq!(fans[1].mode, FanMode::Manual);
        assert_eq!(fans[1].target_percent, Some(78));
        assert!(fans[1].controllable);

        assert_eq!(auto_modes, vec![(0, 4)]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nvml_polling_keeps_eventfd_count_flat() {
        let count_eventfds = || -> usize {
            std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .flatten()
                .filter(|entry| {
                    std::fs::read_link(entry.path())
                        .ok()
                        .and_then(|p| p.to_str().map(|s| s.contains("eventfd")))
                        .unwrap_or(false)
                })
                .count()
        };
        // Warm up the process-wide NVML handle once before measuring.
        let _ = nvml::list();
        let before = count_eventfds();
        for _ in 0..40 {
            let _ = nvml::list();
        }
        let after = count_eventfds();
        // Before caching the NVML handle, 40 polls leaked 40 eventfds.
        assert!(
            after.saturating_sub(before) < 8,
            "eventfd count grew during NVML polling: before={before}, after={after}"
        );
    }
}
