//! Readings of one computer's hardware, for the host's load feed and the
//! launcher's selected-device dashboard.
//!
//! CPU usage, network throughput and RAPL power need two readings, so they
//! appear on the second sample; temperatures, memory, disks and GPU power are
//! available on the first. Whatever this computer doesn't expose is left unset.
//!
//! CPU usage comes from `/proc/stat` on Linux, `GetSystemTimes` on Windows and
//! `host_statistics` on macOS. GPU readings come from NVML, and also
//! from DRM and hwmon on Linux, the graphics kernel on Windows and the I/O registry
//! on macOS. `windows_sensors` and `macos_sensors` hold the rest of what those
//! systems expose without administrator rights. Power prefers battery discharge (near whole-PC while unplugged),
//! otherwise a best-guess wall estimate from the platform or CPU/memory/GPU
//! sensors plus a fixed allowance for the rest of the machine and PSU loss.

#[cfg(target_os = "macos")]
pub(crate) mod macos_sensors;
#[cfg(windows)]
pub(crate) mod windows_sensors;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(all(test, target_os = "linux"))]
use std::thread;
use std::time::{Duration, Instant};

use crate::proto::{
    HostActivity, HostActivityPrecision, HostDrive, HostFan, HostFanControl, HostFans, HostGpu,
    HostHardware, HostLoad, HostProcess,
};

/// Smaller filesystems than this are not listed, apart from the system volume.
const MIN_DRIVE: u64 = 512 * 1024 * 1024;
/// A power figure above this is a counter glitch, not a reading.
const MAX_WATTS: f64 = 2_000.0;
/// Drives, fans, chipset, USB and board draw that RAPL/GPU sensors miss.
const UNMETERED_WATTS: f64 = 20.0;
/// Typical consumer PSU efficiency used to turn component watts into wall draw.
const PSU_EFFICIENCY: f64 = 0.88;
/// A laptop's screen, drives and board, in place of [`UNMETERED_WATTS`].
const PORTABLE_UNMETERED_WATTS: f64 = 8.0;
/// Rough US residential average, used only for the dashboard's $/h guess.
pub(crate) const DEFAULT_KWH_PRICE_USD: f64 = 0.15;
/// How long a desktop session reuses the last GPU list and Activity list.
const EXPENSIVE_EVERY: Duration = Duration::from_secs(10);

static SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

/// The host sets this for the whole time a desktop session holds the slot.
pub(crate) fn set_session_active(active: bool) {
    SESSION_ACTIVE.store(active, Ordering::Relaxed);
}

fn session_active() -> bool {
    SESSION_ACTIVE.load(Ordering::Relaxed)
}

/// One sample of this computer.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub cpu_percent: Option<u8>,
    pub cpu_celsius: Option<u8>,
    /// Current average clock, in GHz.
    pub cpu_ghz: Option<f32>,
    /// One-minute load average.
    pub load_1: Option<f32>,
    pub memory_used: Option<u64>,
    pub memory_total: Option<u64>,
    pub swap_used: Option<u64>,
    pub swap_total: Option<u64>,
    pub gpus: Vec<Gpu>,
    pub drives: Vec<Drive>,
    /// Bytes a second arriving on the physical adapters.
    pub net_down: Option<f64>,
    /// Bytes a second leaving on the physical adapters.
    pub net_up: Option<f64>,
    pub power_watts: Option<f64>,
    /// Short label under the power figure, such as `Whole PC · estimate`.
    pub power_note: String,
    /// What the power figure includes, for the tooltip.
    pub power_detail: String,
    pub fans: Vec<Fan>,
    /// Detailed fan telemetry and control state.
    pub fan_controls: Vec<HostFanControl>,
    pub uptime_secs: Option<u64>,
    /// Processes using CPU or memory. Empty when this computer can't list them.
    pub processes: Vec<HostProcess>,
    /// Tenths-of-a-percent CPU shares (`0..=1000` for `0.0%..=100.0%`) aligned
    /// with `processes`. Empty when received from an older host.
    pub process_cpu_tenths: Vec<Option<u16>>,
}

#[derive(Clone, Debug)]
pub struct Gpu {
    pub name: String,
    pub percent: Option<u8>,
    pub celsius: Option<u8>,
    pub memory_used: Option<u64>,
    pub memory_total: Option<u64>,
    pub watts: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct Drive {
    pub mount: String,
    pub disk: String,
    pub used: u64,
    pub total: u64,
    pub celsius: Option<u8>,
}

#[derive(Clone, Debug)]
pub struct Fan {
    pub label: String,
    pub rpm: u32,
}

impl Snapshot {
    /// Returns the tenths-of-a-percent CPU reading for `processes[index]`,
    /// falling back to `cpu_percent * 10` when the host predates precision.
    pub(crate) fn process_cpu_tenths(&self, index: usize) -> Option<u16> {
        self.process_cpu_tenths
            .get(index)
            .copied()
            .flatten()
            .or_else(|| {
                self.processes
                    .get(index)
                    .and_then(|p| p.cpu_percent)
                    .map(|p| u16::from(p) * 10)
            })
    }

    /// The load stream body, its hardware extension, activity extension, fan
    /// controls extension, and activity precision extension.
    pub fn to_host(
        &self,
    ) -> (
        HostLoad,
        HostHardware,
        HostActivity,
        HostFans,
        HostActivityPrecision,
    ) {
        let mut gpu_percent = None;
        let mut gpu_celsius = None;
        for gpu in &self.gpus {
            gpu_percent = gpu_percent.max(gpu.percent);
            gpu_celsius = gpu_celsius.max(gpu.celsius);
        }
        (
            HostLoad {
                cpu_percent: self.cpu_percent,
                cpu_celsius: self.cpu_celsius,
                gpu_percent,
                gpu_celsius,
            },
            HostHardware {
                cpu_ghz: self.cpu_ghz,
                load_1: self.load_1,
                memory_used: self.memory_used,
                memory_total: self.memory_total,
                swap_used: self.swap_used,
                swap_total: self.swap_total,
                gpus: self
                    .gpus
                    .iter()
                    .map(|gpu| HostGpu {
                        name: gpu.name.clone(),
                        percent: gpu.percent,
                        celsius: gpu.celsius,
                        memory_used: gpu.memory_used,
                        memory_total: gpu.memory_total,
                        watts: gpu.watts,
                    })
                    .collect(),
                drives: self
                    .drives
                    .iter()
                    .map(|drive| HostDrive {
                        mount: drive.mount.clone(),
                        disk: drive.disk.clone(),
                        used: drive.used,
                        total: drive.total,
                        celsius: drive.celsius,
                    })
                    .collect(),
                net_down: self.net_down,
                net_up: self.net_up,
                power_watts: self.power_watts,
                power_note: self.power_note.clone(),
                power_detail: self.power_detail.clone(),
                fans: self
                    .fans
                    .iter()
                    .map(|fan| HostFan {
                        label: fan.label.clone(),
                        rpm: fan.rpm,
                    })
                    .collect(),
                uptime_secs: self.uptime_secs,
            },
            HostActivity {
                processes: self.processes.clone(),
            },
            HostFans {
                fans: self.fan_controls.clone(),
            },
            HostActivityPrecision {
                cpu_tenths: self.process_cpu_tenths.clone(),
            },
        )
    }

    /// Rebuilds a sample from the load stream, filling a GPU row from
    /// `HostLoad` when an older host omitted the extension's GPU list.
    pub fn from_host(
        load: HostLoad,
        hardware: HostHardware,
        activity: HostActivity,
        fans: HostFans,
        activity_precision: HostActivityPrecision,
    ) -> Self {
        let mut gpus: Vec<Gpu> = hardware
            .gpus
            .into_iter()
            .map(|gpu| Gpu {
                name: gpu.name,
                percent: gpu.percent,
                celsius: gpu.celsius,
                memory_used: gpu.memory_used,
                memory_total: gpu.memory_total,
                watts: gpu.watts,
            })
            .collect();
        if gpus.is_empty() && (load.gpu_percent.is_some() || load.gpu_celsius.is_some()) {
            gpus.push(Gpu {
                name: "GPU".into(),
                percent: load.gpu_percent,
                celsius: load.gpu_celsius,
                memory_used: None,
                memory_total: None,
                watts: None,
            });
        }
        Self {
            cpu_percent: load.cpu_percent,
            cpu_celsius: load.cpu_celsius,
            cpu_ghz: hardware.cpu_ghz,
            load_1: hardware.load_1,
            memory_used: hardware.memory_used,
            memory_total: hardware.memory_total,
            swap_used: hardware.swap_used,
            swap_total: hardware.swap_total,
            gpus,
            drives: hardware
                .drives
                .into_iter()
                .map(|drive| Drive {
                    mount: drive.mount,
                    disk: drive.disk,
                    used: drive.used,
                    total: drive.total,
                    celsius: drive.celsius,
                })
                .collect(),
            net_down: hardware.net_down,
            net_up: hardware.net_up,
            power_watts: hardware.power_watts,
            power_note: hardware.power_note,
            power_detail: hardware.power_detail,
            fans: hardware
                .fans
                .into_iter()
                .map(|fan| Fan {
                    label: fan.label,
                    rpm: fan.rpm,
                })
                .collect(),
            fan_controls: fans.fans,
            uptime_secs: hardware.uptime_secs,
            processes: activity.processes,
            process_cpu_tenths: activity_precision.cpu_tenths,
        }
    }
}

/// `15.0 GB` using 1024-based units, the way memory and disks are sold.
pub(crate) fn format_bytes(bytes: u64) -> String {
    const K: f64 = 1024.0;
    let b = bytes as f64;
    if b >= K.powi(4) {
        format!("{:.2} TB", b / K.powi(4))
    } else if b >= K.powi(3) {
        let gb = b / K.powi(3);
        if gb >= 100.0 {
            format!("{gb:.0} GB")
        } else {
            format!("{gb:.1} GB")
        }
    } else if b >= K.powi(2) {
        format!("{:.0} MB", b / K.powi(2))
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn format_watts(watts: f64) -> String {
    if watts >= 100.0 {
        format!("{watts:.0} W")
    } else {
        format!("{watts:.1} W")
    }
}

/// Rough running cost at [`DEFAULT_KWH_PRICE_USD`], e.g. `~$0.02/h`.
pub(crate) fn format_cost_per_hour(watts: f64) -> String {
    let dollars = watts / 1000.0 * DEFAULT_KWH_PRICE_USD;
    if dollars < 0.01 {
        let mills = (dollars * 1000.0).round() / 1000.0;
        format!("~${mills:.3}/h")
    } else if dollars < 1.0 {
        let cents = (dollars * 100.0).round() / 100.0;
        format!("~${cents:.2}/h")
    } else {
        let tenths = (dollars * 10.0).round() / 10.0;
        format!("~${tenths:.1}/h")
    }
}

pub(crate) fn format_clock(ghz: f32) -> String {
    if ghz >= 1.0 {
        format!("{ghz:.2} GHz")
    } else {
        format!("{:.0} MHz", ghz * 1000.0)
    }
}

pub(crate) fn format_uptime(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

/// Advance only when replacing the matching counter baseline.
fn sample_interval(last: &mut Option<Instant>, now: Instant) -> Option<f64> {
    last.replace(now)
        .map(|then| now.saturating_duration_since(then).as_secs_f64())
}

/// Stateful reader used by the host's load feed.
pub(crate) struct Sampler {
    cpu: Option<CpuTimes>,
    net: Vec<(String, u64, u64)>,
    rapl: Vec<RaplSample>,
    /// Enable NVIDIA telemetry on this sampler.
    nvidia: bool,
    cpu_at: Option<Instant>,
    net_at: Option<Instant>,
    rapl_at: Option<Instant>,
    #[cfg(target_os = "linux")]
    cpu_sensor: Option<PathBuf>,
    #[cfg(windows)]
    sensors: Option<windows_sensors::Sensors>,
    #[cfg(target_os = "macos")]
    sensors: Option<macos_sensors::Sensors>,
    activity: crate::activity::Tracker,
    /// What NVML last reported.
    gpus_cache: Vec<Gpu>,
    gpus_at: Option<Instant>,
    processes_cache: Vec<HostProcess>,
    process_cpu_tenths_cache: Vec<Option<u16>>,
    processes_at: Option<Instant>,
    /// Cached mounted drive list so `df` / `/proc/mounts` + `statvfs` runs at
    /// most every 10 s instead of every 2 s.
    drives_cache: Vec<Drive>,
    drives_at: Option<Instant>,
    /// Cached fan controls stretched to `EXPENSIVE_EVERY` during streaming.
    fan_controls_cache: Vec<HostFanControl>,
    fan_controls_at: Option<Instant>,
}

impl Default for Sampler {
    fn default() -> Self {
        Self {
            nvidia: true,
            ..Self::blank()
        }
    }
}

impl Sampler {
    fn blank() -> Self {
        Self {
            cpu: None,
            net: Vec::new(),
            rapl: Vec::new(),
            nvidia: false,
            cpu_at: None,
            net_at: None,
            rapl_at: None,
            #[cfg(target_os = "linux")]
            cpu_sensor: None,
            #[cfg(any(windows, target_os = "macos"))]
            sensors: None,
            activity: crate::activity::Tracker::default(),
            gpus_cache: Vec::new(),
            gpus_at: None,
            processes_cache: Vec::new(),
            process_cpu_tenths_cache: Vec::new(),
            processes_at: None,
            drives_cache: Vec::new(),
            drives_at: None,
            fan_controls_cache: Vec::new(),
            fan_controls_at: None,
        }
    }

    pub(crate) fn sample(&mut self) -> Snapshot {
        self.sample_paced(session_active())
    }

    fn sample_paced(&mut self, stretch: bool) -> Snapshot {
        let now = Instant::now();
        // Keep the last good counters when a probe fails. Replacing them with
        // None/empty would drop the next interval too (no pair to diff).
        let cpu_now = cpu_times();
        let cpu_percent = cpu_now.and_then(|times| {
            let elapsed = sample_interval(&mut self.cpu_at, now);
            let then = self.cpu.replace(times)?;
            elapsed.filter(|dt| *dt >= 0.2)?;
            times.percent_since(then)
        });

        let (net_down, net_up) = match net_counters() {
            Some(net_now) => {
                let rates =
                    counter_rates(&self.net, &net_now, sample_interval(&mut self.net_at, now));
                self.net = net_now;
                rates
            }
            None => (None, None),
        };

        let rapl_now = read_rapl();
        let (package, dram, psys) = if rapl_now.is_empty() && !self.rapl.is_empty() {
            (None, None, None)
        } else {
            let rates = rapl_rates(
                &self.rapl,
                &rapl_now,
                sample_interval(&mut self.rapl_at, now),
            );
            self.rapl = rapl_now;
            rates
        };
        let sensors = self.read_sensors();
        let package = package
            .or(sensors.package_watts)
            .or_else(hwmon_package_watts);
        let dram = dram.or(sensors.dram_watts);
        let psys = psys.or(sensors.psys_watts);

        let gpus = merge_gpus(sensors.gpus, self.nvidia_rows(stretch));
        let gpu_watts = sum_watts(gpus.iter().filter_map(|gpu| gpu.watts));
        let power = combine_power(
            sensors.whole_watts,
            psys,
            package,
            dram,
            gpu_watts,
            sensors.portable,
        );
        let (memory_total, memory_used, swap_total, swap_used) = memory();

        let (processes, process_cpu_tenths) = self.process_rows(stretch, memory_total);
        let drives_list = self.drive_rows();
        let fan_controls = self.fan_control_rows(stretch);
        Snapshot {
            cpu_percent,
            cpu_celsius: sensors.cpu_celsius,
            cpu_ghz: sensors.cpu_ghz,
            load_1: load_1(),
            memory_used,
            memory_total,
            swap_used,
            swap_total,
            gpus,
            drives: with_internal_celsius(drives_list, sensors.internal_disk_celsius),
            net_down,
            net_up,
            power_watts: power.watts,
            power_note: power.note,
            power_detail: power.detail,
            fans: sensors.fans,
            fan_controls,
            uptime_secs: uptime(),
            processes,
            process_cpu_tenths,
        }
    }

    fn drive_rows(&mut self) -> Vec<Drive> {
        if self
            .drives_at
            .is_some_and(|then| then.elapsed() < EXPENSIVE_EVERY)
        {
            return self.drives_cache.clone();
        }
        self.drives_cache = drives();
        self.drives_at = Some(Instant::now());
        self.drives_cache.clone()
    }

    fn fan_control_rows(&mut self, stretch: bool) -> Vec<HostFanControl> {
        if stretch
            && self
                .fan_controls_at
                .is_some_and(|then| then.elapsed() < EXPENSIVE_EVERY)
        {
            return self.fan_controls_cache.clone();
        }
        let (fans, refreshing) = crate::fans::latest();
        self.fan_controls_cache = fans;
        // Newer readings are on their way: ask again at the next sample.
        self.fan_controls_at = (!refreshing).then(Instant::now);
        self.fan_controls_cache.clone()
    }

    fn read_sensors(&mut self) -> Sensors {
        #[cfg(target_os = "linux")]
        {
            Sensors {
                cpu_celsius: linux::cpu_celsius(&mut self.cpu_sensor),
                cpu_ghz: linux::cpu_ghz(),
                whole_watts: linux::battery_watts(),
                fans: linux::fans(),
                gpus: linux::drm_gpus(),
                ..Sensors::default()
            }
        }
        #[cfg(windows)]
        {
            if self.sensors.is_none() {
                self.sensors = windows_sensors::Sensors::open();
            }
            let sensors = self.sensors.as_mut();
            sensors.map(|sensors| sensors.read()).unwrap_or_default()
        }
        #[cfg(target_os = "macos")]
        {
            self.sensors
                .get_or_insert_with(macos_sensors::Sensors::open)
                .read()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            Sensors::default()
        }
    }

    fn nvidia_rows(&mut self, stretch: bool) -> Vec<Gpu> {
        if stretch
            && self
                .gpus_at
                .is_some_and(|then| then.elapsed() < EXPENSIVE_EVERY)
        {
            return self.gpus_cache.clone();
        }
        #[cfg(any(target_os = "linux", windows))]
        let gpus = if self.nvidia {
            crate::fans::nvml::readings()
        } else {
            Vec::new()
        };
        #[cfg(not(any(target_os = "linux", windows)))]
        let gpus = {
            let _ = self.nvidia;
            Vec::new()
        };
        self.gpus_cache.clone_from(&gpus);
        self.gpus_at = Some(Instant::now());
        gpus
    }

    fn process_rows(
        &mut self,
        stretch: bool,
        memory_total: Option<u64>,
    ) -> (Vec<HostProcess>, Vec<Option<u16>>) {
        if stretch
            && self
                .processes_at
                .is_some_and(|then| then.elapsed() < EXPENSIVE_EVERY)
        {
            return (
                self.processes_cache.clone(),
                self.process_cpu_tenths_cache.clone(),
            );
        }
        let had_baseline = self.activity.has_baseline();
        let (processes, cpu_tenths) = self.activity.sample(memory_total);
        if had_baseline {
            self.processes_cache.clone_from(&processes);
            self.process_cpu_tenths_cache.clone_from(&cpu_tenths);
            self.processes_at = Some(Instant::now());
        }
        (processes, cpu_tenths)
    }
}

/// What each system's own sensors reported. Linux reads RAPL and drive
/// temperatures elsewhere.
#[derive(Default)]
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
struct Sensors {
    cpu_celsius: Option<u8>,
    cpu_ghz: Option<f32>,
    /// Draw of the whole computer, where the battery system measures it.
    whole_watts: Option<f64>,
    package_watts: Option<f64>,
    dram_watts: Option<f64>,
    psys_watts: Option<f64>,
    /// The computer runs on a battery, so it has no desktop board or PSU.
    portable: bool,
    internal_disk_celsius: Option<u8>,
    gpus: Vec<Gpu>,
    fans: Vec<Fan>,
}

/// Match each NVML device once. A partial driver response must not hide
/// other adapters, and the OS may supply a reading NVML lacks.
fn merge_gpus(mut system: Vec<Gpu>, mut nvidia: Vec<Gpu>) -> Vec<Gpu> {
    let model = |name: &str| name.to_ascii_lowercase().replace("geforce ", "");
    for gpu in &mut nvidia {
        let name = model(&gpu.name);
        let matched = system
            .iter()
            .position(|row| model(&row.name) == name)
            .or_else(|| system.iter().position(|row| row.name == "NVIDIA GPU"));
        if let Some(index) = matched {
            let row = system.remove(index);
            gpu.percent = gpu.percent.or(row.percent);
            gpu.celsius = gpu.celsius.or(row.celsius);
            if gpu.memory_used.is_none() && gpu.memory_total.is_none() {
                gpu.memory_used = row.memory_used;
                gpu.memory_total = row.memory_total;
            }
            gpu.watts = gpu.watts.or(row.watts);
        }
    }
    system.extend(nvidia);
    system
}

/// Fills in a Mac's internal disk temperature.
fn with_internal_celsius(mut drives: Vec<Drive>, celsius: Option<u8>) -> Vec<Drive> {
    for drive in &mut drives {
        if celsius.is_some() && (drive.mount == "/" || drive.mount.starts_with("/System/Volumes/"))
        {
            drive.celsius = celsius;
        }
    }
    drives
}

struct Power {
    watts: Option<f64>,
    note: String,
    detail: String,
}

/// Picks the broadest whole-PC figure available. Battery discharge is already
/// close to wall-equivalent while unplugged; otherwise sensors are turned into
/// a wall estimate (unmetered board/drives/fans plus typical PSU loss).
/// Discrete GPU watts are added on top of a platform reading — RAPL `psys`
/// usually stops at the board and misses a plug-in GPU.
fn combine_power(
    whole: Option<f64>,
    psys: Option<f64>,
    package: Option<f64>,
    dram: Option<f64>,
    gpu: Option<f64>,
    portable: bool,
) -> Power {
    if let Some(watts) = whole.filter(|w| *w > 0.0 && *w < MAX_WATTS) {
        return Power {
            watts: Some(watts),
            note: "Whole PC".into(),
            detail: "What the whole computer draws, measured by its battery system.".into(),
        };
    }

    let mut measured = 0.0;
    let mut parts = Vec::new();
    if let Some(w) = psys.filter(|w| *w >= 0.0 && *w < MAX_WATTS) {
        measured += w;
        parts.push("platform");
    } else {
        if let Some(w) = package.filter(|w| *w >= 0.0 && *w < MAX_WATTS) {
            measured += w;
            parts.push("CPU package");
        }
        if let Some(w) = dram.filter(|w| *w >= 0.0 && *w < MAX_WATTS) {
            measured += w;
            parts.push("memory");
        }
    }
    if let Some(w) = gpu.filter(|w| *w >= 0.0 && *w < MAX_WATTS) {
        measured += w;
        parts.push("GPU");
    }
    if parts.is_empty() {
        return Power {
            watts: None,
            note: String::new(),
            detail: "No power sensor Computer Link can read on this computer.".into(),
        };
    }

    let (unmetered, rest) = if portable {
        (PORTABLE_UNMETERED_WATTS, "the screen, drives and board")
    } else {
        (UNMETERED_WATTS, "drives, fans and the board")
    };
    let wall = (measured + unmetered) / PSU_EFFICIENCY;
    if !(0.0..MAX_WATTS).contains(&wall) {
        return Power {
            watts: None,
            note: String::new(),
            detail: "No power sensor Computer Link can read on this computer.".into(),
        };
    }
    Power {
        watts: Some(wall),
        note: "Whole PC · estimate".into(),
        detail: format!(
            "Best-guess wall draw from {} ({}) plus ~{:.0} W for {rest}, \
             assuming a {:.0}% efficient power supply. Not a meter reading.",
            parts.join(" + "),
            format_watts(measured),
            unmetered,
            PSU_EFFICIENCY * 100.0
        ),
    }
}

fn sum_watts(watts: impl Iterator<Item = f64>) -> Option<f64> {
    let mut sum = 0.0;
    let mut any = false;
    for watts in watts {
        if (0.0..MAX_WATTS).contains(&watts) {
            sum += watts;
            any = true;
        }
    }
    any.then_some(sum)
}

/// Busy and total time in the system's own units.
#[derive(Clone, Copy)]
struct CpuTimes {
    busy: u64,
    total: u64,
}

impl CpuTimes {
    fn percent_since(self, then: CpuTimes) -> Option<u8> {
        let total = self.total.checked_sub(then.total).filter(|&t| t > 0)?;
        let busy = self.busy.checked_sub(then.busy)?.min(total);
        Some(percent(busy as f64 * 100.0 / total as f64))
    }
}

fn percent(value: f64) -> u8 {
    if !value.is_finite() {
        return 0;
    }
    value.round().clamp(0.0, 100.0) as u8
}

/// Bytes a second across adapters present in both samples. A counter that goes
/// backwards is a reset and is skipped for this interval.
fn counter_rates(
    prev: &[(String, u64, u64)],
    now: &[(String, u64, u64)],
    dt: Option<f64>,
) -> (Option<f64>, Option<f64>) {
    let Some(dt) = dt.filter(|dt| *dt >= 0.2) else {
        return (None, None);
    };
    let mut down = None;
    let mut up = None;
    for (name, rx, tx) in now {
        let Some((_, prx, ptx)) = prev.iter().find(|(n, _, _)| n == name) else {
            continue;
        };
        if let Some(rate) = rising(*prx, *rx, dt) {
            down = Some(down.unwrap_or(0.0) + rate);
        }
        if let Some(rate) = rising(*ptx, *tx, dt) {
            up = Some(up.unwrap_or(0.0) + rate);
        }
    }
    (down, up)
}

fn rising(prev: u64, now: u64, secs: f64) -> Option<f64> {
    if secs < 0.2 || now < prev {
        return None;
    }
    Some((now - prev) as f64 / secs)
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum RaplKind {
    Package,
    Dram,
    Psys,
}

struct RaplSample {
    path: PathBuf,
    kind: RaplKind,
    energy: u64,
    range: u64,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn rapl_kind(name: &str) -> Option<RaplKind> {
    if name.starts_with("psys") {
        Some(RaplKind::Psys)
    } else if name.starts_with("package") {
        Some(RaplKind::Package)
    } else if name == "dram" {
        Some(RaplKind::Dram)
    } else {
        None
    }
}

fn rapl_rates(
    prev: &[RaplSample],
    now: &[RaplSample],
    dt: Option<f64>,
) -> (Option<f64>, Option<f64>, Option<f64>) {
    let Some(dt) = dt.filter(|dt| *dt >= 0.2) else {
        return (None, None, None);
    };
    let mut package = 0.0;
    let mut dram = 0.0;
    let mut psys = 0.0;
    let (mut saw_pkg, mut saw_dram, mut saw_psys) = (false, false, false);
    for sample in now {
        let Some(old) = prev.iter().find(|old| old.path == sample.path) else {
            continue;
        };
        let Some(watts) = energy_watts(old.energy, sample.energy, sample.range, dt) else {
            continue;
        };
        match sample.kind {
            RaplKind::Package => {
                package += watts;
                saw_pkg = true;
            }
            RaplKind::Dram => {
                dram += watts;
                saw_dram = true;
            }
            RaplKind::Psys => {
                psys += watts;
                saw_psys = true;
            }
        }
    }
    (
        saw_pkg.then_some(package),
        saw_dram.then_some(dram),
        saw_psys.then_some(psys),
    )
}

/// Watts from a cumulative microjoule counter. `range` is the counter's modulus
/// when it is known, so a wrap still yields a rate.
fn energy_watts(prev: u64, now: u64, range: u64, secs: f64) -> Option<f64> {
    if secs < 0.2 {
        return None;
    }
    let delta = if now >= prev {
        now - prev
    } else if range > prev {
        range - prev + now
    } else {
        return None;
    };
    let watts = delta as f64 / secs / 1e6;
    (watts < MAX_WATTS).then_some(watts)
}

/// A believable temperature. Sensors that aren't wired up read 0 or less.
#[cfg(any(windows, target_os = "macos", test))]
fn celsius(degrees: f64) -> Option<u8> {
    (1.0..125.0)
        .contains(&degrees)
        .then(|| degrees.round() as u8)
}

/// Windows thermal zones report tenths of a kelvin.
#[cfg(any(windows, test))]
fn deci_kelvin(value: f64) -> Option<u8> {
    celsius(value / 10.0 - 273.15)
}

/// The adapter in a GPU counter's name, such as
/// `pid_4_luid_0x00000000_0x0000d1a2_phys_0_eng_0_engtype_3d`.
#[cfg(any(windows, test))]
fn luid_in(name: &str) -> Option<u64> {
    let mut parts = name.split_once("luid_0x")?.1.split('_');
    let high = u64::from_str_radix(parts.next()?, 16).ok()?;
    let low = u64::from_str_radix(parts.next()?.strip_prefix("0x")?, 16).ok()?;
    Some((high << 32) | low)
}

#[cfg(any(windows, test))]
#[derive(Default)]
struct Energy {
    package: Option<f64>,
    dram: Option<f64>,
    psys: Option<f64>,
}

/// Watts from the `Energy Meter` counters, which are in milliwatts. The
/// package meter already includes the per-core ones.
#[cfg(any(windows, test))]
fn windows_energy(meters: &[(String, f64)]) -> Energy {
    let sum = |suffix: &str| {
        let wanted = meters.iter().filter(|(name, _)| name.ends_with(suffix));
        // A meter reads exactly zero until its first interval ends.
        sum_watts(wanted.map(|(_, mw)| mw / 1000.0).filter(|w| *w > 0.0))
    };
    Energy {
        package: sum("_pkg"),
        dram: sum("_dram"),
        psys: sum("_psys"),
    }
}

/// `"key"=value` or `"key" = value` in `ioreg` output.
#[cfg(any(target_os = "macos", test))]
fn ioreg_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let rest = text.split_once(&format!("\"{key}\""))?.1.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    Some(match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => rest.split([',', '}', '\n']).next()?.trim(),
    })
}

/// The GPUs in `ioreg -rc IOAccelerator`. Apple silicon GPUs share the
/// computer's memory, so there is no total.
#[cfg(test)]
fn parse_mac_gpu(text: &str) -> Vec<Gpu> {
    text.split("+-o ")
        .skip(1)
        .filter_map(|entry| {
            let stats = entry
                .lines()
                .find(|l| l.contains("\"PerformanceStatistics\""))?;
            let number = |key| ioreg_value(stats, key)?.parse::<u64>().ok();
            let name = ioreg_value(entry, "model").unwrap_or("GPU");
            let name = name.trim_start_matches(['<', '"']).trim_end_matches('>');
            Some(Gpu {
                name: name.to_owned(),
                percent: number("Device Utilization %").map(|n| percent(n as f64)),
                celsius: None,
                memory_used: number("In use system memory"),
                memory_total: None,
                watts: None,
            })
        })
        .collect()
}

/// Whole-computer watts from `ioreg -rn AppleSmartBattery`.
#[cfg(test)]
fn parse_mac_power(text: &str) -> Option<f64> {
    // Negative numbers are printed as unsigned 64-bit.
    let number = |key| Some(ioreg_value(text, key)?.parse::<u64>().ok()? as i64);
    let load = number("SystemLoad").map(|mw| mw as f64 / 1000.0);
    load.filter(|w| *w > 0.0 && *w < MAX_WATTS).or_else(|| {
        let discharge = -(number("Amperage")? as f64) * number("Voltage")? as f64 / 1e6;
        (discharge > 0.0 && discharge < MAX_WATTS).then_some(discharge)
    })
}

/// A CPU cluster's clock steps in GHz, from the `pmgr` device tree entry. Each
/// is a little-endian frequency followed by a voltage.
#[cfg(any(target_os = "macos", test))]
fn clock_table(text: &str, key: &str) -> Vec<f64> {
    let Some(hex) = ioreg_value(text, key) else {
        return Vec::new();
    };
    let hex = hex.trim_start_matches('<').trim_end_matches('>').as_bytes();
    let steps: Vec<f64> = hex
        .as_chunks::<16>()
        .0
        .iter()
        .filter_map(|step| {
            let step = std::str::from_utf8(&step[..8]).ok()?;
            Some(f64::from(u32::from_str_radix(step, 16).ok()?.swap_bytes()))
        })
        .filter(|hz| *hz > 0.0)
        .collect();
    // Macs before the M4 count in Hz, and later ones in kHz.
    let unit = if steps.iter().all(|step| *step < 1e8) {
        1e6
    } else {
        1e9
    };
    steps.into_iter().map(|step| step / unit).collect()
}

/// A core's clock steps, and the time it spent in each named state.
#[cfg(any(target_os = "macos", test))]
type CoreStates<'a> = (&'a [f64], Vec<(String, i64)>);

/// The average busy clock of cores, given each one's clock steps and the time
/// it spent in each state. The busy states follow the idle ones in step order.
#[cfg(any(target_os = "macos", test))]
fn residency_ghz(cores: &[CoreStates]) -> Option<f32> {
    let (mut time, mut sum) = (0.0, 0.0);
    for (steps, states) in cores {
        let busy = states
            .iter()
            .filter(|(name, _)| !matches!(name.as_str(), "IDLE" | "DOWN" | "OFF"));
        for (step, (_, ticks)) in steps.iter().zip(busy) {
            let ticks = (*ticks).max(0) as f64;
            time += ticks;
            sum += ticks * step;
        }
    }
    (time > 0.0).then_some((sum / time) as f32)
}

fn finish_drives(drives: &mut Vec<Drive>) {
    drives.sort_by(|a, b| {
        let rank = |mount: &str| {
            if mount == "/" || mount.eq_ignore_ascii_case("C:") {
                0
            } else {
                1
            }
        };
        rank(&a.mount)
            .cmp(&rank(&b.mount))
            .then(b.total.cmp(&a.total))
            .then(a.mount.cmp(&b.mount))
    });
    drives.truncate(6);
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat(text: &str) -> Option<CpuTimes> {
    let mut fields = text.lines().next()?.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    // user nice system idle iowait irq softirq steal; guest is already in user.
    let values: Vec<u64> = fields
        .take(8)
        .map(|f| f.parse().ok())
        .collect::<Option<_>>()?;
    let idle = values.get(3)? + values.get(4).copied().unwrap_or(0);
    let total: u64 = values.iter().sum();
    Some(CpuTimes {
        busy: total - idle,
        total,
    })
}

#[cfg(any(target_os = "linux", test))]
fn parse_meminfo(text: &str) -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    fn kb(text: &str, key: &str) -> Option<u64> {
        for line in text.lines() {
            let Some(rest) = line.strip_prefix(key) else {
                continue;
            };
            let n: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(n.saturating_mul(1024));
        }
        None
    }
    let total = kb(text, "MemTotal:");
    let available = kb(text, "MemAvailable:");
    let used = match (total, available) {
        (Some(total), Some(available)) => Some(total.saturating_sub(available.min(total))),
        _ => None,
    };
    let swap_total = kb(text, "SwapTotal:");
    let swap_free = kb(text, "SwapFree:");
    let swap_used = match (swap_total, swap_free) {
        (Some(total), Some(free)) => Some(total.saturating_sub(free.min(total))),
        _ => None,
    };
    (total, used, swap_total, swap_used)
}

#[cfg(any(target_os = "linux", test))]
fn parse_net_dev(text: &str) -> Vec<(String, u64, u64)> {
    let mut out = Vec::new();
    for line in text.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let mut nums = rest.split_whitespace();
        let Some(rx) = nums.next().and_then(|n| n.parse().ok()) else {
            continue;
        };
        // Receive has 8 columns; transmit bytes is the next one.
        let Some(tx) = nums.nth(7).and_then(|n| n.parse().ok()) else {
            continue;
        };
        out.push((name.to_owned(), rx, tx));
    }
    out
}

#[cfg(any(target_os = "linux", test))]
struct Mount {
    device: String,
    mount: String,
    fstype: String,
}

#[cfg(any(target_os = "linux", test))]
fn parse_mounts(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let device = String::from_utf8_lossy(&unescape(fields.next()?)).into_owned();
            let mount = String::from_utf8_lossy(&unescape(fields.next()?)).into_owned();
            let fstype = fields.next()?.to_owned();
            Some(Mount {
                device,
                mount,
                fstype,
            })
        })
        .collect()
}

/// `/proc/mounts` encodes spaces as `\040`.
#[cfg(any(target_os = "linux", test))]
fn unescape(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 4 <= bytes.len() {
            let digits = std::str::from_utf8(&bytes[i + 1..i + 4]).unwrap_or("");
            if let Ok(value) = u8::from_str_radix(digits, 8) {
                out.push(value);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

#[cfg(any(target_os = "linux", test))]
fn wanted_mount(mount: &Mount) -> bool {
    const SKIP_FS: &[&str] = &[
        "autofs",
        "bpf",
        "cgroup",
        "cgroup2",
        "configfs",
        "debugfs",
        "devpts",
        "devtmpfs",
        "efivarfs",
        "fuse.gvfsd-fuse",
        "fuse.portal",
        "fusectl",
        "hugetlbfs",
        "mqueue",
        "nsfs",
        "overlay",
        "proc",
        "pstore",
        "ramfs",
        "rpc_pipefs",
        "securityfs",
        "squashfs",
        "sysfs",
        "tmpfs",
        "tracefs",
    ];
    if SKIP_FS.contains(&mount.fstype.as_str()) {
        return false;
    }
    if !mount.device.starts_with("/dev/") || mount.device.starts_with("/dev/loop") {
        return false;
    }
    let path = mount.mount.as_str();
    !(path == "/boot"
        || path.starts_with("/boot/")
        || path.starts_with("/snap")
        || path.starts_with("/var/lib/docker")
        || path.starts_with("/var/lib/containers")
        || path.starts_with("/sys")
        || path.starts_with("/proc")
        || path.starts_with("/dev")
        || path.starts_with("/run"))
}

/// Filters `/proc/mounts` entries and keeps one canonical mount per backing
/// block device (preferring `/` and otherwise the shortest mount path), so
/// bind mounts of the same partition are not shown twice.
#[cfg(any(target_os = "linux", test))]
fn select_mounts(mounts: Vec<Mount>) -> Vec<Mount> {
    let mut by_device: std::collections::HashMap<String, Mount> = std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for mount in mounts {
        if !wanted_mount(&mount) {
            continue;
        }
        let key = mount.device.clone();
        match by_device.get(&key) {
            None => {
                order.push(key.clone());
                by_device.insert(key, mount);
            }
            Some(existing) => {
                fn rank(m: &str) -> (bool, usize, &str) {
                    (m != "/", m.len(), m)
                }
                if rank(&mount.mount) < rank(&existing.mount) {
                    by_device.insert(key, mount);
                }
            }
        }
    }
    order
        .into_iter()
        .filter_map(|key| by_device.remove(&key))
        .collect()
}

/// `nvme0n1p2` to `nvme0n1`, and `sda1` to `sda`.
#[cfg(any(target_os = "linux", test))]
fn disk_of(device: &str) -> Option<String> {
    let name = device.strip_prefix("/dev/")?;
    let base = name.rsplit('/').next().filter(|b| !b.is_empty())?;
    Some(partition_disk(base).to_owned())
}

#[cfg(any(target_os = "linux", test))]
fn partition_disk(name: &str) -> &str {
    if let Some((disk, part)) = name.rsplit_once('p')
        && !part.is_empty()
        && part.chars().all(|c| c.is_ascii_digit())
        && (disk.contains("nvme") || disk.starts_with("mmcblk"))
    {
        return disk;
    }
    let trimmed = name.trim_end_matches(|c: char| c.is_ascii_digit());
    if trimmed.len() < name.len()
        && trimmed.ends_with(|c: char| c.is_ascii_alphabetic())
        && !name.contains("nvme")
        && !name.starts_with("mmcblk")
    {
        return trimmed;
    }
    name
}

#[cfg(any(target_os = "macos", test))]
fn parse_df(text: &str) -> Vec<(String, String, u64, u64)> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let Some(device) = fields.next() else {
            continue;
        };
        let Some(blocks) = fields.next().and_then(|n| n.parse::<u64>().ok()) else {
            continue;
        };
        let Some(used) = fields.next().and_then(|n| n.parse::<u64>().ok()) else {
            continue;
        };
        let available = fields.next().and_then(|n| n.parse::<u64>().ok());
        if fields.next().is_none() {
            continue;
        }
        let mount: Vec<&str> = fields.collect();
        if mount.is_empty() {
            continue;
        }
        out.push((
            device.to_owned(),
            mount.join(" "),
            used.saturating_mul(1024),
            blocks.saturating_mul(1024),
            available.map(|n| n.saturating_mul(1024)),
        ));
    }
    // APFS boot snapshots and Data share free space. Count the container once.
    let root = out.iter().find(|row| row.1 == "/");
    let data = out.iter().find(|row| row.1 == "/System/Volumes/Data");
    let container = |dev: &str| {
        dev.strip_prefix("/dev/disk")?
            .split_once('s')?
            .0
            .parse::<u32>()
            .ok()
    };
    let shared = root.zip(data).is_some_and(|(r, d)| {
        r.3 == d.3
            && r.4.is_some_and(|free| free <= r.3)
            && container(&r.0).is_some_and(|id| Some(id) == container(&d.0))
    });
    out.into_iter()
        .filter_map(|(device, mount, used, total, free)| {
            if shared && mount == "/System/Volumes/Data" {
                return None;
            }
            let used = if shared && mount == "/" {
                total - free?
            } else {
                used
            };
            Some((device, mount, used, total))
        })
        .collect()
}

/// `netstat -ibn` lines, using the header's column positions so an empty
/// address field doesn't shift the byte counts.
#[cfg(test)]
fn parse_netstat_ib(text: &str) -> Vec<(String, u64, u64)> {
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return Vec::new();
    };
    let Some(ibytes) = header.find("Ibytes") else {
        return Vec::new();
    };
    let Some(obytes) = header.find("Obytes") else {
        return Vec::new();
    };
    let name_end = header.find("Mtu").unwrap_or(header.len());
    let mut out = Vec::new();
    for line in lines {
        if !line.contains("<Link") || line.len() <= ibytes {
            continue;
        }
        let name = line[..name_end.min(line.len())].trim();
        if name.is_empty() {
            continue;
        }
        let Some(rx) = column_u64(line, ibytes) else {
            continue;
        };
        let Some(tx) = column_u64(line, obytes) else {
            continue;
        };
        out.push((name.to_owned(), rx, tx));
    }
    out
}

#[cfg(test)]
fn column_u64(line: &str, start: usize) -> Option<u64> {
    let bytes = line.as_bytes();
    if start >= bytes.len() {
        return None;
    }
    let mut i = start;
    while i > 0 && !bytes[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    let token = line[i..].split_whitespace().next()?;
    token.parse().ok()
}

#[cfg(any(target_os = "macos", test))]
fn mac_physical(name: &str) -> bool {
    const SKIP: [&str; 10] = [
        "lo", "awdl", "llw", "utun", "bridge", "gif", "stf", "ap", "pktap", "anpi",
    ];
    !SKIP.iter().any(|prefix| name.starts_with(prefix)) && !name.starts_with("XHC")
}

#[cfg(any(windows, test))]
fn windows_virtual(alias: &str) -> bool {
    let name = alias.to_ascii_lowercase();
    [
        "loopback",
        "tailscale",
        "vethernet",
        "bluetooth",
        "wsl",
        "hyper-v",
        "vmware",
        "virtualbox",
        "vbox",
        "vpn",
    ]
    .iter()
    .any(|skip| name.contains(skip))
}

#[cfg(target_os = "linux")]
fn cpu_times() -> Option<CpuTimes> {
    parse_proc_stat(&std::fs::read_to_string("/proc/stat").ok()?)
}

#[cfg(windows)]
fn cpu_times() -> Option<CpuTimes> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;
    let zero = || FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut idle, mut kernel, mut user) = (zero(), zero(), zero());
    // SAFETY: the three pointers refer to FILETIMEs that live through the call.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    // Kernel time includes idle time.
    let total = ticks(kernel) + ticks(user);
    Some(CpuTimes {
        busy: total.saturating_sub(ticks(idle)),
        total,
    })
}

#[cfg(target_os = "macos")]
fn cpu_times() -> Option<CpuTimes> {
    const PROCESSOR_CPU_LOAD_INFO: i32 = 2;
    const KERN_SUCCESS: i32 = 0;
    unsafe extern "C" {
        static mach_task_self_: u32;
        fn mach_host_self() -> u32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
        fn host_processor_info(
            host: u32,
            flavor: i32,
            out_processor_count: *mut u32,
            out_processor_info: *mut *mut u32,
            out_processor_info_cnt: *mut u32,
        ) -> i32;
        fn vm_deallocate(target_task: u32, address: usize, size: usize) -> i32;
    }
    let mut ncpu = 0u32;
    let mut info: *mut u32 = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: out-pointers are valid; `host` and any returned VM buffer are released below.
    let rc = unsafe {
        let host = mach_host_self();
        let rc = host_processor_info(
            host,
            PROCESSOR_CPU_LOAD_INFO,
            &mut ncpu,
            &mut info,
            &mut count,
        );
        mach_port_deallocate(mach_task_self_, host);
        rc
    };
    if rc != KERN_SUCCESS || info.is_null() {
        return None;
    }
    let (mut busy, mut idle) = (0u64, 0u64);
    // SAFETY: `host_processor_info` returned `count` u32 elements in `info`.
    unsafe {
        let ticks = std::slice::from_raw_parts(info, count as usize);
        for cpu in ticks.as_chunks::<4>().0.iter().take(ncpu as usize) {
            busy += u64::from(cpu[0]) + u64::from(cpu[1]) + u64::from(cpu[3]);
            idle += u64::from(cpu[2]);
        }
        vm_deallocate(
            mach_task_self_,
            info as usize,
            (count as usize) * std::mem::size_of::<u32>(),
        );
    }
    let total = busy + idle;
    (total > 0).then_some(CpuTimes { busy, total })
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn cpu_times() -> Option<CpuTimes> {
    None
}

fn load_1() -> Option<f32> {
    #[cfg(target_os = "linux")]
    {
        linux::load_1()
    }
    #[cfg(target_os = "macos")]
    {
        macos::load_1()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

fn memory() -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    #[cfg(target_os = "linux")]
    {
        linux::memory()
    }
    #[cfg(windows)]
    {
        windows::memory()
    }
    #[cfg(target_os = "macos")]
    {
        macos::memory()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        (None, None, None, None)
    }
}

/// Total and available memory on this computer in MiB, when readable.
/// Windows refuses allocations once commit runs out, often with physical RAM
/// to spare, so there available memory is the smaller of the two.
pub(crate) fn memory_mib() -> (Option<u64>, Option<u64>) {
    let (total, used, _, _) = memory();
    let total_mib = total.map(|b| b / (1024 * 1024));
    let avail_mib = total.zip(used).map(|(total, used)| {
        let free = total.saturating_sub(used);
        #[cfg(windows)]
        let free = windows::available_commit().map_or(free, |commit| free.min(commit));
        free / (1024 * 1024)
    });
    (total_mib, avail_mib)
}

/// Memory a new program can still use on this computer in MiB, when readable.
pub(crate) fn available_memory_mib() -> Option<u64> {
    memory_mib().1
}

fn drives() -> Vec<Drive> {
    #[cfg(target_os = "linux")]
    {
        linux::drives()
    }
    #[cfg(windows)]
    {
        windows::drives()
    }
    #[cfg(target_os = "macos")]
    {
        macos::drives()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Vec::new()
    }
}

/// `None` when the OS counters could not be read; `Some` even if no adapters
/// qualified (so an empty list still refreshes the baseline).
fn net_counters() -> Option<Vec<(String, u64, u64)>> {
    #[cfg(target_os = "linux")]
    {
        linux::net_counters()
    }
    #[cfg(windows)]
    {
        windows::net_counters()
    }
    #[cfg(target_os = "macos")]
    {
        macos::net_counters()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Some(Vec::new())
    }
}

fn read_rapl() -> Vec<RaplSample> {
    #[cfg(target_os = "linux")]
    {
        linux::rapl()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

fn hwmon_package_watts() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        linux::hwmon_package_watts()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn uptime() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        linux::uptime()
    }
    #[cfg(windows)]
    {
        windows::uptime()
    }
    #[cfg(target_os = "macos")]
    {
        macos::uptime()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{
        Drive, Fan, Gpu, MIN_DRIVE, RaplSample, disk_of, finish_drives, parse_meminfo,
        parse_mounts, parse_net_dev, percent, rapl_kind, select_mounts,
    };

    pub(super) fn memory() -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
        parse_meminfo(&fs::read_to_string("/proc/meminfo").unwrap_or_default())
    }

    pub(super) fn load_1() -> Option<f32> {
        let text = fs::read_to_string("/proc/loadavg").ok()?;
        text.split_whitespace().next()?.parse().ok()
    }

    pub(super) fn uptime() -> Option<u64> {
        let text = fs::read_to_string("/proc/uptime").ok()?;
        let secs: f64 = text.split_whitespace().next()?.parse().ok()?;
        secs.is_finite().then_some(secs as u64)
    }

    pub(super) fn cpu_ghz() -> Option<f32> {
        cpuinfo_ghz().or_else(sysfs_ghz)
    }

    fn cpuinfo_ghz() -> Option<f32> {
        let text = fs::read_to_string("/proc/cpuinfo").ok()?;
        let mut sum = 0.0f32;
        let mut n = 0u32;
        for line in text.lines() {
            let Some(rest) = line.strip_prefix("cpu MHz") else {
                continue;
            };
            let Some(value) = rest
                .split(':')
                .nth(1)
                .and_then(|v| v.trim().parse::<f32>().ok())
            else {
                continue;
            };
            sum += value;
            n += 1;
        }
        (n > 0).then_some(sum / n as f32 / 1000.0)
    }

    fn sysfs_ghz() -> Option<f32> {
        let mut sum = 0.0f32;
        let mut n = 0u32;
        for entry in fs::read_dir("/sys/devices/system/cpu").ok()?.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("cpu") || !name[3..].bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Some(khz) = read_f64(&entry.path().join("cpufreq/scaling_cur_freq")) else {
                continue;
            };
            sum += khz as f32;
            n += 1;
        }
        (n > 0).then_some(sum / n as f32 / 1e6)
    }

    pub(super) fn cpu_celsius(cached: &mut Option<PathBuf>) -> Option<u8> {
        if let Some(path) = cached.as_ref()
            && let Some(c) = read_milli(path)
        {
            return Some(c);
        }
        *cached = cpu_sensor();
        cached.as_ref().and_then(|path| read_milli(path))
    }

    fn cpu_sensor() -> Option<PathBuf> {
        hwmon_cpu_sensor(Path::new("/sys/class/hwmon"))
            .or_else(|| thermal_zone(Path::new("/sys/class/thermal")))
    }

    pub(super) fn hwmon_cpu_sensor(root: &Path) -> Option<PathBuf> {
        let mut best: Option<(u8, PathBuf)> = None;
        let mut dirs: Vec<_> = fs::read_dir(root).ok()?.flatten().collect();
        dirs.sort_by_key(|entry| entry.file_name());
        for entry in dirs {
            let dir = entry.path();
            let Ok(name) = fs::read_to_string(dir.join("name")) else {
                continue;
            };
            let (rank, labels): (u8, &[&str]) = match name.trim() {
                "coretemp" => (0, &["Package id 0"]),
                "k10temp" | "zenpower" => (0, &["Tdie", "Tctl"]),
                "cpu_thermal" | "cpu-thermal" | "soc_thermal" => (1, &[]),
                "acpitz" => (2, &[]),
                _ => continue,
            };
            if best.as_ref().is_some_and(|(r, _)| *r <= rank) {
                continue;
            }
            let Some(input) = labelled_input(&dir, labels) else {
                continue;
            };
            best = Some((rank, input));
        }
        best.map(|(_, input)| input)
    }

    fn labelled_input(dir: &Path, labels: &[&str]) -> Option<PathBuf> {
        let mut found = Vec::new();
        for entry in fs::read_dir(dir).ok()?.flatten() {
            let file = entry.file_name();
            let file = file.to_string_lossy();
            if let Some(index) = file
                .strip_prefix("temp")
                .and_then(|f| f.strip_suffix("_label"))
                && let Ok(label) = fs::read_to_string(entry.path())
            {
                found.push((label.trim().to_owned(), index.to_owned()));
            }
        }
        let index = labels
            .iter()
            .find_map(|wanted| found.iter().find(|(label, _)| label == wanted))
            .map_or("1", |(_, index)| index.as_str());
        let input = dir.join(format!("temp{index}_input"));
        input.is_file().then_some(input)
    }

    fn thermal_zone(root: &Path) -> Option<PathBuf> {
        const CPU: [&str; 5] = [
            "x86_pkg_temp",
            "cpu-thermal",
            "cpu_thermal",
            "soc-thermal",
            "soc_thermal",
        ];
        fs::read_dir(root).ok()?.flatten().find_map(|entry| {
            let kind = fs::read_to_string(entry.path().join("type")).ok()?;
            CPU.contains(&kind.trim())
                .then(|| entry.path().join("temp"))
                .filter(|p| p.is_file())
        })
    }

    fn read_milli(path: &Path) -> Option<u8> {
        let value = read_f64(path)?;
        let celsius = value / 1000.0;
        (celsius > 0.0 && celsius < 150.0).then(|| percent_temp(celsius))
    }

    fn percent_temp(value: f64) -> u8 {
        value.round().clamp(0.0, 255.0) as u8
    }

    pub(super) fn drives() -> Vec<Drive> {
        let text = fs::read_to_string("/proc/mounts").unwrap_or_default();
        let temps = disk_temps();
        let mut drives = Vec::new();
        for mount in select_mounts(parse_mounts(&text)) {
            let Some((used, total)) = usage(&mount.mount) else {
                continue;
            };
            if total < MIN_DRIVE && mount.mount != "/" {
                continue;
            }
            let disk = disk_of(&mount.device).unwrap_or_default();
            drives.push(Drive {
                celsius: temps.get(&disk).copied(),
                mount: mount.mount,
                disk,
                used,
                total,
            });
        }
        finish_drives(&mut drives);
        drives
    }

    fn usage(mount: &str) -> Option<(u64, u64)> {
        let c = std::ffi::CString::new(mount).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `c` is a valid C string and `stat` is a writable statvfs.
        if unsafe { libc::statvfs(c.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        let fr = stat.f_frsize as u64;
        let total = (stat.f_blocks as u64).saturating_mul(fr);
        let free = (stat.f_bfree as u64).saturating_mul(fr);
        (total > 0).then_some((total.saturating_sub(free), total))
    }

    fn disk_temps() -> std::collections::HashMap<String, u8> {
        let mut temps = std::collections::HashMap::new();
        let Ok(blocks) = fs::read_dir("/sys/block") else {
            return temps;
        };
        for block in blocks.flatten() {
            let name = block.file_name().to_string_lossy().into_owned();
            if let Some(celsius) = block_temp(&block.path().join("device")) {
                temps.insert(name, celsius);
            }
        }
        temps
    }

    /// NVMe composite and drivetemp both publish `temp1_input` under the disk's
    /// device. Other `temp*_input` files on an NVMe are extra sensors.
    fn block_temp(device: &Path) -> Option<u8> {
        let nested = device.join("hwmon");
        if let Some(celsius) = first_temp1(&nested) {
            return Some(celsius);
        }
        for entry in fs::read_dir(device).ok()?.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("hwmon")
                && let Some(celsius) = read_milli(&entry.path().join("temp1_input"))
            {
                return Some(celsius);
            }
        }
        None
    }

    fn first_temp1(dir: &Path) -> Option<u8> {
        for entry in fs::read_dir(dir).ok()?.flatten() {
            if let Some(celsius) = read_milli(&entry.path().join("temp1_input")) {
                return Some(celsius);
            }
        }
        None
    }

    pub(super) fn net_counters() -> Option<Vec<(String, u64, u64)>> {
        let text = fs::read_to_string("/proc/net/dev").ok()?;
        Some(
            parse_net_dev(&text)
                .into_iter()
                .filter(|(name, _, _)| physical(name))
                .collect(),
        )
    }

    /// A physical adapter has a device symlink. Tunnel, bridge and Tailscale
    /// interfaces do not, so they are not counted as this computer's link.
    fn physical(name: &str) -> bool {
        name != "lo"
            && Path::new("/sys/class/net")
                .join(name)
                .join("device")
                .exists()
    }

    pub(super) fn rapl() -> Vec<RaplSample> {
        let mut found = Vec::new();
        collect_rapl(Path::new("/sys/class/powercap"), 0, &mut found);
        found
    }

    fn collect_rapl(dir: &Path, depth: u8, out: &mut Vec<RaplSample>) {
        if depth > 3 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Some(kind) = read_text(&path.join("name")).as_deref().and_then(rapl_kind)
                && let Some(energy) = read_u64(&path.join("energy_uj"))
                && !out.iter().any(|sample| sample.path == path)
            {
                let range = read_u64(&path.join("max_energy_range_uj")).unwrap_or(0);
                out.push(RaplSample {
                    path: path.clone(),
                    kind,
                    energy,
                    range,
                });
            }
            if name.contains("rapl") {
                collect_rapl(&path, depth + 1, out);
            }
        }
    }

    pub(super) fn hwmon_package_watts() -> Option<f64> {
        for entry in fs::read_dir("/sys/class/hwmon").ok()?.flatten() {
            let Some(name) = read_text(&entry.path().join("name")) else {
                continue;
            };
            if name != "fam15h_power" && name != "zenpower" {
                continue;
            }
            let Some(uw) = read_u64(&entry.path().join("power1_input"))
                .or_else(|| read_u64(&entry.path().join("power1_average")))
            else {
                continue;
            };
            return Some(uw as f64 / 1e6);
        }
        None
    }

    pub(super) fn battery_watts() -> Option<f64> {
        for entry in fs::read_dir("/sys/class/power_supply").ok()?.flatten() {
            let dir = entry.path();
            if read_text(&dir.join("status")).as_deref() != Some("Discharging") {
                continue;
            }
            if let Some(uw) = read_u64(&dir.join("power_now")) {
                return Some(uw as f64 / 1e6);
            }
            let (Some(current), Some(voltage)) = (
                read_u64(&dir.join("current_now")),
                read_u64(&dir.join("voltage_now")),
            ) else {
                continue;
            };
            return Some(current as f64 * voltage as f64 / 1e12);
        }
        None
    }

    pub(super) fn fans() -> Vec<Fan> {
        let mut fans = Vec::new();
        let Ok(dirs) = fs::read_dir("/sys/class/hwmon") else {
            return fans;
        };
        for dir in dirs.flatten() {
            for index in 1..=8 {
                let path = dir.path();
                let Some(rpm) = read_u64(&path.join(format!("fan{index}_input"))) else {
                    continue;
                };
                if rpm == 0 || rpm > 20_000 {
                    continue;
                }
                let label = read_text(&path.join(format!("fan{index}_label")))
                    .filter(|label| !label.is_empty())
                    .unwrap_or_else(|| format!("Fan {index}"));
                fans.push(Fan {
                    label,
                    rpm: rpm as u32,
                });
            }
        }
        fans
    }

    pub(super) fn drm_gpus() -> Vec<Gpu> {
        let Ok(cards) = fs::read_dir("/sys/class/drm") else {
            return Vec::new();
        };
        cards
            .flatten()
            .filter(|card| {
                let name = card.file_name();
                let name = name.to_string_lossy();
                name.strip_prefix("card")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
            .filter_map(|card| drm_gpu(&card.path().join("device")))
            .collect()
    }

    pub(super) fn drm_gpu(device: &Path) -> Option<Gpu> {
        let busy = device.join("gpu_busy_percent");
        let vendor = read_text(&device.join("vendor"));
        let fallback = match vendor.as_deref() {
            Some("0x8086") => "Intel GPU",
            Some("0x1002") => "AMD GPU",
            Some("0x10de") => "NVIDIA GPU",
            _ if busy.is_file() => "GPU",
            _ => return None,
        };
        let percent = read_f64(&busy).map(percent);
        let memory_used = read_u64(&device.join("mem_info_vram_used"));
        let memory_total = read_u64(&device.join("mem_info_vram_total"));
        let celsius = block_temp(device);
        let watts = gpu_watts(device);
        // Keep the NVIDIA placeholder recognizable for NVML reconciliation.
        let name = if fallback == "NVIDIA GPU" {
            fallback.to_owned()
        } else {
            read_text(&device.join("product_name"))
                .filter(|name| !name.is_empty())
                .or_else(|| pci_model(device))
                .unwrap_or_else(|| fallback.to_owned())
        };
        Some(Gpu {
            name,
            percent,
            celsius,
            memory_used,
            memory_total,
            watts,
        })
    }

    fn pci_model(device: &Path) -> Option<String> {
        let pci = device.canonicalize().ok()?;
        let slot = pci.file_name()?.to_str()?;
        let properties = read_text(&Path::new("/run/udev/data").join(format!("+pci:{slot}")))?;
        properties
            .lines()
            .find_map(|line| line.strip_prefix("E:ID_MODEL_FROM_DATABASE="))
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    }

    fn gpu_watts(device: &Path) -> Option<f64> {
        for entry in fs::read_dir(device.join("hwmon")).ok()?.flatten() {
            let Some(uw) = read_u64(&entry.path().join("power1_average"))
                .or_else(|| read_u64(&entry.path().join("power1_input")))
            else {
                continue;
            };
            return Some(uw as f64 / 1e6);
        }
        None
    }

    fn read_text(path: &Path) -> Option<String> {
        fs::read_to_string(path)
            .ok()
            .map(|text| text.trim().to_owned())
    }

    fn read_u64(path: &Path) -> Option<u64> {
        read_text(path)?.parse().ok()
    }

    fn read_f64(path: &Path) -> Option<f64> {
        read_text(path)?.parse().ok()
    }
}

#[cfg(windows)]
mod windows {
    use std::mem::size_of;

    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIfTable2, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives,
    };
    use windows_sys::Win32::System::SystemInformation::{
        GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    };

    use super::{Drive, MIN_DRIVE, finish_drives, windows_virtual};

    fn memory_status() -> Option<MEMORYSTATUSEX> {
        let mut status = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..MEMORYSTATUSEX::default()
        };
        // SAFETY: `status.dwLength` is set and the struct lives through the call.
        let read = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
        (read && status.ullTotalPhys != 0).then_some(status)
    }

    /// Bytes this process could still commit, limited by RAM and page files.
    pub(super) fn available_commit() -> Option<u64> {
        memory_status().map(|status| status.ullAvailPageFile)
    }

    pub(super) fn memory() -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
        let Some(status) = memory_status() else {
            return (None, None, None, None);
        };
        let total = status.ullTotalPhys;
        let used = total.saturating_sub(status.ullAvailPhys.min(total));
        let swap = page_files();
        (
            Some(total),
            Some(used),
            swap.map(|v| v.0),
            swap.map(|v| v.1),
        )
    }

    // GlobalMemoryStatusEx reports commit limits, not page file usage.
    fn page_files() -> Option<(u64, u64)> {
        use windows_sys::Win32::System::ProcessStatus::{
            ENUM_PAGE_FILE_INFORMATION, K32EnumPageFilesW,
        };
        use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};

        unsafe extern "system" fn add(
            context: *mut std::ffi::c_void,
            info: *mut ENUM_PAGE_FILE_INFORMATION,
            _: *const u16,
        ) -> i32 {
            // SAFETY: enumeration is synchronous and supplies one record per file.
            let (pages, file) = unsafe { (&mut *context.cast::<(u64, u64)>(), &*info) };
            pages.0 = pages.0.saturating_add(file.TotalSize as u64);
            pages.1 = pages.1.saturating_add(file.TotalInUse as u64);
            1
        }
        let mut pages = (0u64, 0u64);
        let mut system = SYSTEM_INFO::default();
        // SAFETY: both outputs live through their respective synchronous calls.
        unsafe {
            if K32EnumPageFilesW(Some(add), std::ptr::from_mut(&mut pages).cast()) == 0 {
                return None;
            }
            GetSystemInfo(&mut system);
        }
        let bytes = u64::from(system.dwPageSize);
        Some((pages.0.checked_mul(bytes)?, pages.1.checked_mul(bytes)?))
    }

    pub(super) fn uptime() -> Option<u64> {
        // SAFETY: GetTickCount64 takes no pointers.
        let ms = unsafe { GetTickCount64() };
        Some(ms / 1000)
    }

    pub(super) fn drives() -> Vec<Drive> {
        // SAFETY: GetLogicalDrives takes no pointers.
        let mask = unsafe { GetLogicalDrives() };
        if mask == 0 {
            return Vec::new();
        }
        let mut drives = Vec::new();
        for index in 0..26u32 {
            if mask & (1 << index) == 0 {
                continue;
            }
            let letter = char::from(b'A' + index as u8);
            let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
            // SAFETY: `root` is a null-terminated wide path.
            let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
            // Fixed and removable disks. Network, CD and RAM disks are skipped.
            if kind != 2 && kind != 3 {
                continue;
            }
            let (mut free, mut total) = (0u64, 0u64);
            // SAFETY: `root` is null-terminated; the size pointers are writable.
            let ok = unsafe {
                GetDiskFreeSpaceExW(root.as_ptr(), &mut free, &mut total, std::ptr::null_mut())
            };
            if ok == 0 || (total < MIN_DRIVE && letter != 'C') {
                continue;
            }
            drives.push(Drive {
                mount: format!("{letter}:"),
                disk: format!("{letter}:"),
                used: total.saturating_sub(free.min(total)),
                total,
                // Removable drives rarely answer, and asking can be slow.
                celsius: (kind == 3)
                    .then(|| super::windows_sensors::drive_celsius(letter))
                    .flatten(),
            });
        }
        finish_drives(&mut drives);
        drives
    }

    pub(super) fn net_counters() -> Option<Vec<(String, u64, u64)>> {
        let mut table = std::ptr::null_mut();
        // SAFETY: a null table pointer is the documented output argument.
        if unsafe { GetIfTable2(&mut table) } != 0 || table.is_null() {
            return None;
        }
        let rows = unsafe {
            let count = (*table).NumEntries as usize;
            let ptr = (*table).Table.as_ptr();
            // SAFETY: `Table` is a flexible array of `NumEntries` rows.
            std::slice::from_raw_parts(ptr, count)
        };
        let mut found = Vec::new();
        for row in rows {
            if row.Type != IF_TYPE_ETHERNET_CSMACD && row.Type != IF_TYPE_IEEE80211 {
                continue;
            }
            if row.OperStatus != IfOperStatusUp {
                continue;
            }
            let alias = wide(&row.Alias);
            if windows_virtual(&alias) {
                continue;
            }
            let hardware = row.InterfaceAndOperStatusFlags._bitfield & 1 != 0;
            found.push((alias, row.InOctets, row.OutOctets, hardware));
        }
        // SAFETY: `table` came from GetIfTable2.
        unsafe { FreeMibTable(table.cast()) };
        let any_hardware = found.iter().any(|row| row.3);
        Some(
            found
                .into_iter()
                .filter(|row| !any_hardware || row.3)
                .map(|row| (row.0, row.1, row.2))
                .collect(),
        )
    }

    fn wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::CString;
    use std::process::Command;
    use std::sync::OnceLock;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{Drive, MIN_DRIVE, finish_drives, mac_physical, parse_df};

    pub(super) fn memory() -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
        let Some(total) = sysctl_u64(c"hw.memsize").filter(|total| *total > 0) else {
            return (None, None, None, None);
        };
        let used = used_pages()
            .zip(page_size())
            .map(|(pages, page)| pages.saturating_mul(page).min(total));
        let swap = swap();
        (
            Some(total),
            used,
            swap.map(|(total, _)| total),
            swap.map(|(_, used)| used),
        )
    }

    /// Total and used bytes.
    fn swap() -> Option<(u64, u64)> {
        // xsw_usage: total, available, used, then page size and encryption.
        let mut usage = [0u64; 4];
        let mut len = std::mem::size_of_val(&usage);
        // SAFETY: `usage` is writable and `len` is its size.
        let rc = unsafe {
            libc::sysctlbyname(
                c"vm.swapusage".as_ptr(),
                usage.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && len >= 24).then_some((usage[0], usage[2]))
    }

    pub(super) fn load_1() -> Option<f32> {
        let mut load = [0f64; 1];
        // SAFETY: `load` has room for the one average asked for.
        let count = unsafe { libc::getloadavg(load.as_mut_ptr(), 1) };
        (count == 1).then_some(load[0] as f32)
    }

    fn sysctl_u64(name: &std::ffi::CStr) -> Option<u64> {
        let mut value = 0u64;
        let mut len = std::mem::size_of::<u64>();
        // SAFETY: `value` is writable and `len` is its size.
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                &mut value as *mut u64 as *mut _,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && len == std::mem::size_of::<u64>()).then_some(value)
    }

    fn page_size() -> Option<u64> {
        static PAGE_SIZE: OnceLock<Option<u64>> = OnceLock::new();
        *PAGE_SIZE.get_or_init(|| {
            // SAFETY: `sysconf(_SC_PAGESIZE)` takes no pointers and returns a positive page size.
            let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            (size > 0).then_some(size as u64)
        })
    }

    /// Pages in use, the way Activity Monitor counts them: app memory, wired
    /// memory and compressed memory, but not cached files.
    fn used_pages() -> Option<u64> {
        const HOST_VM_INFO64: i32 = 4;
        unsafe extern "C" {
            static mach_task_self_: u32;
            fn mach_host_self() -> u32;
            fn mach_port_deallocate(task: u32, name: u32) -> i32;
            fn host_statistics64(host: u32, flavor: i32, info: *mut u32, count: *mut u32) -> i32;
        }
        // vm_statistics64. The kernel refuses a buffer too short for its first
        // revision, so leave room to spare.
        let mut counts = [0u32; 64];
        let mut count = counts.len() as u32;
        // SAFETY: `counts` has `count` elements; `host` is deallocated immediately after.
        let rc = unsafe {
            let host = mach_host_self();
            let rc = host_statistics64(host, HOST_VM_INFO64, counts.as_mut_ptr(), &mut count);
            mach_port_deallocate(mach_task_self_, host);
            rc
        };
        if rc != 0 || count < 36 {
            return None;
        }
        let pages = |index: usize| u64::from(counts[index]);
        let (wired, purgeable, compressed, internal) = (pages(3), pages(22), pages(32), pages(35));
        Some(internal.saturating_sub(purgeable) + wired + compressed)
    }

    pub(super) fn uptime() -> Option<u64> {
        let mut boot: libc::timeval = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::timeval>();
        let name = CString::new("kern.boottime").ok()?;
        // SAFETY: `boot` is writable and `len` is its size.
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                &mut boot as *mut libc::timeval as *mut _,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
        let up = now.saturating_sub(boot.tv_sec);
        (up > 0).then_some(up as u64)
    }

    pub(super) fn drives() -> Vec<Drive> {
        let Some(output) = Command::new("df").args(["-kP"]).output().ok() else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut drives = parse_df(&text)
            .into_iter()
            .filter_map(|(device, mount, used, total)| {
                if !device.starts_with("/dev/") {
                    return None;
                }
                if mount.starts_with("/dev")
                    || mount.starts_with("/System/Volumes/VM")
                    || mount.starts_with("/System/Volumes/Preboot")
                    || mount.starts_with("/System/Volumes/Update")
                {
                    return None;
                }
                if total < MIN_DRIVE && mount != "/" {
                    return None;
                }
                let disk = device.rsplit('/').next().unwrap_or(&device).to_owned();
                Some(Drive {
                    mount,
                    disk,
                    used,
                    total,
                    celsius: None,
                })
            })
            .collect();
        finish_drives(&mut drives);
        drives
    }

    pub(super) fn net_counters() -> Option<Vec<(String, u64, u64)>> {
        let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
        let mut len = 0usize;
        // SAFETY: querying the required buffer size with a null output pointer.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } != 0
            || len == 0
        {
            return None;
        }
        // Leave headroom in case an interface appears between the two sysctl calls.
        let mut buf = vec![0u8; len + 1024];
        len = buf.len();
        // SAFETY: `buf` is writable for `len` bytes.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            return None;
        }
        let buf = &buf[..len.min(buf.len())];
        let hdr_len = std::mem::size_of::<libc::if_msghdr2>();
        let mut out = Vec::new();
        let mut offset = 0usize;
        while offset + 4 <= buf.len() {
            let msglen = u16::from_ne_bytes([buf[offset], buf[offset + 1]]) as usize;
            if msglen < 4 || offset + msglen > buf.len() {
                break;
            }
            let msg_type = buf[offset + 3];
            if i32::from(msg_type) == libc::RTM_IFINFO2 && msglen >= hdr_len {
                // SAFETY: `offset + hdr_len <= offset + msglen <= buf.len()`.
                let ifm = unsafe {
                    std::ptr::read_unaligned(buf.as_ptr().add(offset).cast::<libc::if_msghdr2>())
                };
                let sdl_off = offset + hdr_len;
                // `sockaddr_dl` header is 8 bytes: len, family, index(2), type, nlen, alen, slen.
                if sdl_off + 8 <= offset + msglen {
                    let sdl_family = buf[sdl_off + 1];
                    let sdl_nlen = usize::from(buf[sdl_off + 5]);
                    if i32::from(sdl_family) == libc::AF_LINK
                        && sdl_nlen > 0
                        && sdl_off + 8 + sdl_nlen <= offset + msglen
                    {
                        let name =
                            String::from_utf8_lossy(&buf[sdl_off + 8..sdl_off + 8 + sdl_nlen]);
                        if mac_physical(&name) {
                            out.push((
                                name.into_owned(),
                                ifm.ifm_data.ifi_ibytes,
                                ifm.ifm_data.ifi_obytes,
                            ));
                        }
                    }
                }
            }
            offset += msglen;
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::HostProcess;

    #[test]
    fn a_stretched_sample_reuses_gpus_and_processes() {
        let mut sampler = Sampler {
            nvidia: false,
            gpus_cache: vec![Gpu {
                name: "cached".into(),
                percent: Some(7),
                celsius: Some(40),
                memory_used: None,
                memory_total: None,
                watts: Some(12.0),
            }],
            gpus_at: Some(Instant::now()),
            processes_cache: vec![HostProcess {
                pid: 9,
                name: "cached-proc".into(),
                cpu_percent: Some(3),
                memory: 1024,
                own: false,
            }],
            processes_at: Some(Instant::now()),
            ..Sampler::default()
        };
        let snap = sampler.sample_paced(true);
        let cached = snap.gpus.iter().find(|gpu| gpu.name == "cached");
        assert_eq!(cached.unwrap().percent, Some(7));
        assert_eq!(snap.processes.len(), 1);
        assert_eq!(snap.processes[0].name, "cached-proc");

        sampler.gpus_at = Some(Instant::now() - Duration::from_secs(11));
        sampler.processes_at = Some(Instant::now() - Duration::from_secs(11));
        let fresh = sampler.sample_paced(true);
        assert!(
            fresh.gpus.iter().all(|gpu| gpu.name != "cached"),
            "a stretch window that has elapsed must sample GPUs again"
        );
        assert!(
            fresh.processes.iter().all(|row| row.name != "cached-proc"),
            "a stretch window that has elapsed must sample processes again"
        );
    }

    #[test]
    fn cpu_usage_counts_idle_and_iowait_as_free() {
        let then = parse_proc_stat("cpu 100 0 50 800 50 0 0 0\n").unwrap();
        let now = parse_proc_stat("cpu 150 0 80 860 60 10 0 0\n").unwrap();
        // Busy grew by 90, total by 160.
        assert_eq!(now.percent_since(then), Some(56));
    }

    #[test]
    fn meminfo_treats_available_as_free() {
        let text = "\
MemTotal:       1000 kB
MemAvailable:    400 kB
SwapTotal:       200 kB
SwapFree:        150 kB
";
        let (total, used, swap_total, swap_used) = parse_meminfo(text);
        assert_eq!(total, Some(1000 * 1024));
        assert_eq!(used, Some(600 * 1024));
        assert_eq!(swap_total, Some(200 * 1024));
        assert_eq!(swap_used, Some(50 * 1024));
    }

    #[test]
    fn net_dev_reads_receive_and_transmit_bytes() {
        let text = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 10 1 0 0 0 0 0 0 20 1 0 0 0 0 0 0
enp0s1: 1000 1 0 0 0 0 0 0 50 1 0 0 0 0 0 0
";
        assert_eq!(
            parse_net_dev(text),
            vec![("lo".into(), 10, 20), ("enp0s1".into(), 1000, 50)]
        );
    }

    #[test]
    fn mounts_skip_snaps_and_decode_spaces() {
        let text = "\
/dev/nvme0n1p2 / ext4 rw 0 0
/dev/nvme0n1p1 /boot/efi vfat rw 0 0
/dev/loop0 /snap/code/1 squashfs ro 0 0
/dev/sda1 /mnt/my\\040disk ext4 rw 0 0
tmpfs /run tmpfs rw 0 0
";
        let mounts = parse_mounts(text);
        let kept: Vec<_> = mounts
            .iter()
            .filter(|m| wanted_mount(m))
            .map(|m| m.mount.clone())
            .collect();
        assert_eq!(kept, vec!["/".to_owned(), "/mnt/my disk".to_owned()]);
        assert_eq!(disk_of("/dev/nvme0n1p2").as_deref(), Some("nvme0n1"));
        assert_eq!(disk_of("/dev/sda1").as_deref(), Some("sda"));
        assert_eq!(disk_of("/dev/nvme0n1").as_deref(), Some("nvme0n1"));
        assert_eq!(disk_of("/dev/mmcblk0p1").as_deref(), Some("mmcblk0"));
    }

    #[test]
    fn power_prefers_battery_then_estimates_wall_draw() {
        let battery = combine_power(Some(30.0), Some(40.0), Some(10.0), None, Some(20.0), false);
        assert_eq!(battery.note, "Whole PC");
        assert!((battery.watts.unwrap() - 30.0).abs() < 0.01);

        // Platform 40 W + GPU 20 W + 20 W unmetered, at 88% PSU → 90.9 W.
        let platform = combine_power(None, Some(40.0), Some(10.0), None, Some(20.0), false);
        assert_eq!(platform.note, "Whole PC · estimate");
        assert!((platform.watts.unwrap() - 90.909).abs() < 0.1);
        assert!(platform.detail.contains("platform + GPU"));

        // CPU 10 + memory 2 + GPU 20 + 20 unmetered / 0.88 → 59.1 W.
        let parts = combine_power(None, None, Some(10.0), Some(2.0), Some(20.0), false);
        assert_eq!(parts.note, "Whole PC · estimate");
        assert!((parts.watts.unwrap() - 59.091).abs() < 0.1);
        assert!(parts.detail.contains("CPU package + memory + GPU"));

        let gpu = combine_power(None, None, None, None, Some(51.0), false);
        assert_eq!(gpu.note, "Whole PC · estimate");
        assert!((gpu.watts.unwrap() - 80.682).abs() < 0.1);

        let none = combine_power(None, None, None, None, None, false);
        assert!(none.watts.is_none());
    }

    #[test]
    fn a_laptop_estimate_allows_less_for_unmetered_parts() {
        // Package 10 W + 8 W unmetered, at 88% → 20.5 W.
        let power = combine_power(None, None, Some(10.0), None, None, true);
        assert!((power.watts.unwrap() - 20.455).abs() < 0.1);
        assert!(power.detail.contains("screen"));
    }

    #[test]
    fn system_rows_give_way_to_nvml() {
        let gpu = |name: &str| Gpu {
            name: name.into(),
            percent: None,
            celsius: None,
            memory_used: None,
            memory_total: None,
            watts: None,
        };
        let system = || vec![gpu("Intel(R) UHD Graphics"), gpu("NVIDIA RTX 4060")];
        let merged = merge_gpus(system(), vec![gpu("NVIDIA GeForce RTX 4060")]);
        let names: Vec<_> = merged.iter().map(|gpu| gpu.name.as_str()).collect();
        assert_eq!(names, ["Intel(R) UHD Graphics", "NVIDIA GeForce RTX 4060"]);
        assert_eq!(merge_gpus(system(), Vec::new()).len(), 2);
    }

    #[test]
    fn partial_nvml_results_preserve_other_devices_and_missing_sensors() {
        let gpu = |name: &str, percent| Gpu {
            name: name.into(),
            percent,
            celsius: None,
            memory_used: None,
            memory_total: None,
            watts: None,
        };
        let rows = merge_gpus(
            vec![
                gpu("NVIDIA RTX 3060", Some(8)),
                gpu("NVIDIA RTX 4060", Some(22)),
            ],
            vec![gpu("NVIDIA GeForce RTX 4060", None)],
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].percent, Some(8));
        assert_eq!(rows[1].percent, Some(22));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn drm_reads_partial_gpu_sensors_without_a_busy_counter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        std::fs::write(path.join("vendor"), "0x8086\n").unwrap();
        let hwmon = path.join("hwmon/hwmon1");
        std::fs::create_dir_all(&hwmon).unwrap();
        std::fs::write(hwmon.join("temp1_input"), "43000").unwrap();
        let gpu = linux::drm_gpu(path).unwrap();
        assert_eq!(gpu.celsius, Some(43));
        assert_eq!(gpu.percent, None);
        std::fs::write(path.join("vendor"), "0x1002").unwrap();
        std::fs::write(path.join("mem_info_vram_total"), "8192").unwrap();
        assert_eq!(linux::drm_gpu(path).unwrap().memory_total, Some(8192));
    }

    #[test]
    fn mac_boot_volume_counts_shared_usage_once_and_keeps_external_drives() {
        let rows = parse_df(
            "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/disk3s1s1 1000 50 200 20% /\n/dev/disk3s5 1000 700 200 78% /System/Volumes/Data\n/dev/disk4s1 1000 100 900 10% /Volumes/My Disk",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].2, 800 * 1024);
        assert_eq!(rows[1].2, 100 * 1024);
    }

    #[test]
    fn windows_counters_parse() {
        let name = "pid_4_luid_0x00000001_0x0000d1a2_phys_0_eng_0_engtype_3d";
        assert_eq!(luid_in(name), Some(0x1_0000_d1a2));
        assert_eq!(luid_in("_total"), None);
        assert_eq!(deci_kelvin(3131.5), Some(40));
        assert_eq!(deci_kelvin(0.0), None);
        let energy = windows_energy(&[
            ("rapl_package0_core0_core".into(), 7_000.0),
            ("rapl_package0_pkg".into(), 15_000.0),
            ("rapl_package0_dram".into(), 0.0),
            ("_total".into(), 0.0),
        ]);
        assert_eq!(energy.package, Some(15.0));
        assert_eq!(energy.dram, None);
        assert_eq!(energy.psys, None);
    }

    #[test]
    fn mac_registry_entries_parse() {
        let gpus = parse_mac_gpu(
            "+-o AGXAcceleratorG14G  <class AGXAcceleratorG14G>\n      \
             \"PerformanceStatistics\" = {\"In use system memory (driver)\"=0,\
             \"Device Utilization %\"=20,\"In use system memory\"=583073792}\n      \
             \"model\" = \"Apple M2\"\n",
        );
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].name, "Apple M2");
        assert_eq!(gpus[0].percent, Some(20));
        assert_eq!(gpus[0].memory_used, Some(583_073_792));

        let battery = "\"Voltage\" = 12000\n\"Amperage\" = 18446744073709551116\n";
        assert!((parse_mac_power(battery).unwrap() - 6.0).abs() < 0.01);
        let telemetry =
            "\"PowerTelemetryData\" = {\"AccumulatedSystemLoad\"=9,\"SystemLoad\"=5054}\n";
        assert!((parse_mac_power(telemetry).unwrap() - 5.054).abs() < 0.001);

        // 600 MHz and 1.2 GHz, in Hz.
        let pmgr = "\"voltage-states1-sram\" = <0046c32316030000008c864716030000>\n";
        let steps = clock_table(pmgr, "voltage-states1-sram");
        assert_eq!(steps, [0.6, 1.2]);
        let state = |name: &str, ticks| (name.to_owned(), ticks);
        let states = vec![
            state("DOWN", 5),
            state("IDLE", 90),
            state("V0P1", 10),
            state("V1P0", 30),
        ];
        let ghz = residency_ghz(&[(&steps, states)]).unwrap();
        assert!((ghz - 1.05).abs() < 0.001);
        assert_eq!(residency_ghz(&[]), None);
    }

    #[test]
    fn rapl_wrap_still_yields_watts() {
        // 1_000_000 uJ over the wrap in one second is 1 W.
        let watts = energy_watts(9_500_000, 500_000, 10_000_000, 1.0).unwrap();
        assert!((watts - 1.0).abs() < 0.01);
        assert!(energy_watts(100, 50, 0, 1.0).is_none());
    }

    #[test]
    fn rates_skip_a_counter_reset() {
        let prev = vec![("en0".into(), 1_000, 500)];
        let now = vec![("en0".into(), 500, 700)];
        let (down, up) = counter_rates(&prev, &now, Some(1.0));
        assert_eq!(down, None);
        assert_eq!(up, Some(200.0));
    }

    #[test]
    fn df_and_netstat_columns_survive_odd_spacing() {
        let df = "\
Filesystem 1024-blocks Used Available Capacity Mounted on
/dev/disk3s1 100000 40000 60000 40% /System/Volumes/Data
/dev/disk3s5 1000 100 900 10% /Volumes/My Disk
";
        let parsed = parse_df(df);
        assert_eq!(parsed[0].1, "/System/Volumes/Data");
        assert_eq!(parsed[0].2, 40_000 * 1024);
        assert_eq!(parsed[1].1, "/Volumes/My Disk");

        let netstat = "\
Name       Mtu   Network       Address            Ipkts Ierrs     Ibytes    Opkts Oerrs     Obytes  Coll
lo0        16384 <Link#1>                         123     0       1000      123     0       2000     0
en0        1500  <Link#14>   aa:bb:cc:dd:ee:ff    100     0    5000000      80      0    1000000     0
";
        let rows = parse_netstat_ib(netstat);
        assert_eq!(
            rows,
            vec![
                ("lo0".into(), 1000, 2000),
                ("en0".into(), 5_000_000, 1_000_000)
            ]
        );
        assert!(!mac_physical("lo0"));
        assert!(mac_physical("en0"));
        assert!(windows_virtual("vEthernet (WSL)"));
        assert!(!windows_virtual("Ethernet"));
    }

    #[test]
    fn byte_and_power_formatting_uses_the_dashboard_units() {
        assert_eq!(format_bytes(15 * 1024 * 1024 * 1024), "15.0 GB");
        assert_eq!(format_bytes(1500 * 1024 * 1024 * 1024), "1.46 TB");
        assert_eq!(format_watts(51.19), "51.2 W");
        assert_eq!(format_watts(120.4), "120 W");
        assert_eq!(format_cost_per_hour(100.0), "~$0.02/h");
        assert_eq!(format_cost_per_hour(50.0), "~$0.008/h");
        assert_eq!(format_clock(3.608), "3.61 GHz");
        assert_eq!(format_uptime(3_600 + 120), "1h 2m");
        assert_eq!(format_uptime(86_400 + 3_600), "1d 1h");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn coretemp_package_beats_a_board_zone() {
        let root = tempfile::tempdir().unwrap();
        let board = root.path().join("hwmon0");
        let cpu = root.path().join("hwmon1");
        std::fs::create_dir(&board).unwrap();
        std::fs::create_dir(&cpu).unwrap();
        std::fs::write(board.join("name"), "acpitz\n").unwrap();
        std::fs::write(board.join("temp1_input"), "40000\n").unwrap();
        std::fs::write(cpu.join("name"), "coretemp\n").unwrap();
        std::fs::write(cpu.join("temp1_label"), "Package id 0\n").unwrap();
        std::fs::write(cpu.join("temp1_input"), "61000\n").unwrap();
        let path = linux::hwmon_cpu_sensor(root.path()).unwrap();
        assert_eq!(path, cpu.join("temp1_input"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_sample_reads_memory_and_then_cpu_usage() {
        let mut sampler = Sampler {
            nvidia: false,
            ..Sampler::default()
        };
        let first = sampler.sample();
        assert!(first.memory_total.unwrap() > 0);
        let root = first
            .drives
            .iter()
            .find(|drive| drive.mount == "/")
            .expect("root filesystem");
        let device = PathBuf::from(format!("/sys/block/{}/device", root.disk));
        let has_temp = std::fs::read_dir(&device).ok().is_some_and(|entries| {
            entries.flatten().any(|entry| {
                entry.file_name().to_string_lossy().starts_with("hwmon")
                    && entry.path().join("temp1_input").is_file()
            })
        });
        if has_temp {
            assert!(root.celsius.is_some(), "temperature for {}", root.disk);
        }
        assert!(first.cpu_percent.is_none());
        thread::sleep(Duration::from_millis(250));
        let second = sampler.sample();
        assert!(second.cpu_percent.is_some());
        assert!(second.net_down.is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nvml_readings_match_the_driver_tool_when_available() {
        let probe = std::process::Command::new("nvidia-smi")
            .arg("--version")
            .output();
        if !probe.is_ok_and(|output| output.status.success()) {
            return;
        }
        let snap = Sampler::default().sample();
        assert!(
            snap.gpus.iter().any(|gpu| gpu.percent.is_some()),
            "nvidia-smi reported no GPU utilization"
        );
        assert!(snap.power_watts.is_some());
    }

    #[test]
    fn available_memory_never_exceeds_free_ram_or_commit() {
        let total = memory().0.expect("this computer reports its RAM") / (1024 * 1024);
        let available = available_memory_mib().expect("this computer reports free memory");
        assert!(available <= total, "{available} of {total} MiB");
        #[cfg(windows)]
        {
            // Other programs allocate between the two reads.
            const DRIFT_MIB: u64 = 1024;
            let commit = windows::available_commit().unwrap() / (1024 * 1024);
            assert!(
                available <= commit + DRIFT_MIB,
                "{available} of {commit} MiB"
            );
        }
    }

    #[test]
    fn an_empty_rapl_follow_up_keeps_the_prior_baseline() {
        let mut sampler = Sampler {
            rapl: vec![RaplSample {
                path: PathBuf::from("/tmp/computer-link-fake-rapl"),
                kind: RaplKind::Package,
                energy: 1_000,
                range: 1_000_000,
            }],
            rapl_at: Some(Instant::now() - Duration::from_millis(500)),
            nvidia: false,
            ..Sampler::default()
        };
        if !read_rapl().is_empty() {
            // This host has live RAPL; the preserve-on-empty path isn't exercised.
            return;
        }
        let baseline = sampler.rapl_at;
        let _ = sampler.sample();
        assert_eq!(sampler.rapl_at, baseline);
        assert_eq!(sampler.rapl.len(), 1);
        assert_eq!(sampler.rapl[0].energy, 1_000);
    }

    #[test]
    fn select_mounts_deduplicates_bind_mounts_to_shortest_path() {
        let mounts = parse_mounts(
            "/dev/nvme0n1p2 / ext4 rw 0 0\n\
             /dev/sda1 /home/user/snap/steam/common/.local/share/Steam/steamapps ext4 rw 0 0\n\
             /dev/sda1 /mnt/sata-ssd ext4 rw 0 0\n\
             /dev/nvme0n1p2 /var/snap/firefox ext4 rw 0 0\n",
        );
        let selected: Vec<_> = select_mounts(mounts)
            .into_iter()
            .map(|m| (m.device, m.mount))
            .collect();
        assert_eq!(
            selected,
            vec![
                ("/dev/nvme0n1p2".to_owned(), "/".to_owned()),
                ("/dev/sda1".to_owned(), "/mnt/sata-ssd".to_owned()),
            ]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_native_probes_report_memory_net_and_gpu_without_subprocesses() {
        let (total, avail) = memory_mib();
        let total = total.expect("macOS total memory");
        let avail = avail.expect("macOS available memory");
        assert!(total > 0 && avail <= total, "{avail} / {total} MiB");

        let counters = macos::net_counters().expect("sysctl NET_RT_IFLIST2 net counters");
        assert!(
            counters.iter().all(|(name, _, _)| mac_physical(name)),
            "unexpected virtual interface in {counters:?}"
        );
        assert!(
            !counters.is_empty(),
            "expected at least one physical interface"
        );

        let mut sensors = crate::hardware::macos_sensors::Sensors::open();
        let reading = sensors.read();
        assert!(
            !reading.gpus.is_empty(),
            "expected at least one IOAccelerator GPU on macOS"
        );
    }
}
