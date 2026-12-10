//! Readings of one computer's hardware, for the host's load feed and the
//! launcher's selected-device dashboard.
//!
//! CPU usage, network throughput and RAPL power need two readings, so they
//! appear on the second sample; temperatures, memory, disks and GPU power are
//! available on the first. Whatever this computer doesn't expose is left unset.
//!
//! CPU usage comes from `/proc/stat` on Linux, `GetSystemTimes` on Windows and
//! `host_statistics` on macOS. GPU readings come from `nvidia-smi`, and on
//! Linux also from `amdgpu`. Disk temperatures come from the kernel's hardware
//! monitors. Power prefers battery discharge (near whole-PC while unplugged),
//! otherwise a best-guess wall estimate from the platform or CPU/memory/GPU
//! sensors plus a fixed allowance for the rest of the machine and PSU loss.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::proto::{
    HostActivity, HostDrive, HostFan, HostGpu, HostHardware, HostLoad, HostProcess,
};

/// Smaller filesystems than this are not listed, apart from the system volume.
const MIN_DRIVE: u64 = 512 * 1024 * 1024;
/// A power figure above this is a counter glitch, not a reading.
const MAX_WATTS: f64 = 2_000.0;
/// Drives, fans, chipset, USB and board draw that RAPL/GPU sensors miss.
const UNMETERED_WATTS: f64 = 20.0;
/// Typical consumer PSU efficiency used to turn component watts into wall draw.
const PSU_EFFICIENCY: f64 = 0.88;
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
    pub uptime_secs: Option<u64>,
    /// Processes using CPU or memory. Empty when this computer can't list them.
    pub processes: Vec<HostProcess>,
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
    /// The load stream body, its hardware extension, and the activity extension.
    pub fn to_host(&self) -> (HostLoad, HostHardware, HostActivity) {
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
        )
    }

    /// Rebuilds a sample from the load stream, filling a GPU row from
    /// `HostLoad` when an older host omitted the extension's GPU list.
    pub fn from_host(load: HostLoad, hardware: HostHardware, activity: HostActivity) -> Self {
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
            uptime_secs: hardware.uptime_secs,
            processes: activity.processes,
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

/// Stateful reader used by the host's load feed.
pub(crate) struct Sampler {
    cpu: Option<CpuTimes>,
    net: Vec<(String, u64, u64)>,
    rapl: Vec<RaplSample>,
    /// Cleared when `nvidia-smi` can't run, so it isn't tried again.
    nvidia: bool,
    at: Option<Instant>,
    cpu_sensor: Option<PathBuf>,
    activity: crate::activity::Tracker,
    gpus_cache: Vec<Gpu>,
    gpus_at: Option<Instant>,
    processes_cache: Vec<HostProcess>,
    processes_at: Option<Instant>,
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
            at: None,
            cpu_sensor: None,
            activity: crate::activity::Tracker::default(),
            gpus_cache: Vec::new(),
            gpus_at: None,
            processes_cache: Vec::new(),
            processes_at: None,
        }
    }

    pub(crate) fn sample(&mut self) -> Snapshot {
        self.sample_paced(session_active())
    }

    fn sample_paced(&mut self, stretch: bool) -> Snapshot {
        let now = Instant::now();
        let dt = self
            .at
            .map(|then| now.saturating_duration_since(then).as_secs_f64());
        self.at = Some(now);

        // Keep the last good counters when a probe fails. Replacing them with
        // None/empty would drop the next interval too (no pair to diff).
        let cpu_now = cpu_times();
        let cpu_percent = match (self.cpu, cpu_now, dt) {
            (Some(then), Some(now), Some(dt)) if dt >= 0.2 => now.percent_since(then),
            _ => None,
        };
        if let Some(now) = cpu_now {
            self.cpu = Some(now);
        }

        let (net_down, net_up) = match net_counters() {
            Some(net_now) => {
                let rates = counter_rates(&self.net, &net_now, dt);
                self.net = net_now;
                rates
            }
            None => (None, None),
        };

        let rapl_now = read_rapl();
        let (package, dram, psys) = if rapl_now.is_empty() && !self.rapl.is_empty() {
            (None, None, None)
        } else {
            let rates = rapl_rates(&self.rapl, &rapl_now, dt);
            self.rapl = rapl_now;
            rates
        };
        let package = package.or_else(hwmon_package_watts);

        let gpus = self.gpu_rows(stretch);
        let gpu_watts = sum_watts(gpus.iter().filter_map(|gpu| gpu.watts));
        let power = combine_power(battery_watts(), psys, package, dram, gpu_watts);
        let (memory_total, memory_used, swap_total, swap_used) = memory();

        Snapshot {
            cpu_percent,
            cpu_celsius: cpu_celsius(&mut self.cpu_sensor),
            cpu_ghz: cpu_ghz(),
            load_1: load_1(),
            memory_used,
            memory_total,
            swap_used,
            swap_total,
            gpus,
            drives: drives(),
            net_down,
            net_up,
            power_watts: power.watts,
            power_note: power.note,
            power_detail: power.detail,
            fans: fans(),
            uptime_secs: uptime(),
            processes: self.process_rows(stretch, memory_total),
        }
    }

    fn gpu_rows(&mut self, stretch: bool) -> Vec<Gpu> {
        if stretch
            && self
                .gpus_at
                .is_some_and(|then| then.elapsed() < EXPENSIVE_EVERY)
        {
            return self.gpus_cache.clone();
        }
        let gpus = gpus(&mut self.nvidia);
        self.gpus_cache.clone_from(&gpus);
        self.gpus_at = Some(Instant::now());
        gpus
    }

    fn process_rows(&mut self, stretch: bool, memory_total: Option<u64>) -> Vec<HostProcess> {
        if stretch
            && self
                .processes_at
                .is_some_and(|then| then.elapsed() < EXPENSIVE_EVERY)
        {
            return self.processes_cache.clone();
        }
        let processes = self.activity.sample(memory_total);
        self.processes_cache.clone_from(&processes);
        self.processes_at = Some(Instant::now());
        processes
    }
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
    battery: Option<f64>,
    psys: Option<f64>,
    package: Option<f64>,
    dram: Option<f64>,
    gpu: Option<f64>,
) -> Power {
    if let Some(watts) = battery.filter(|w| *w > 0.0 && *w < MAX_WATTS) {
        return Power {
            watts: Some(watts),
            note: "Whole PC".into(),
            detail: "Power leaving the battery — close to what the whole computer draws while \
                     it is not charging."
                .into(),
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

    let wall = (measured + UNMETERED_WATTS) / PSU_EFFICIENCY;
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
            "Best-guess wall draw from {} ({}) plus ~{:.0} W for drives, fans and the board, \
             assuming a {:.0}% efficient PSU. Not a meter reading.",
            parts.join(" + "),
            format_watts(measured),
            UNMETERED_WATTS,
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

fn gpus(nvidia: &mut bool) -> Vec<Gpu> {
    let mut found = Vec::new();
    #[cfg(target_os = "linux")]
    found.extend(linux::amd_gpus());
    found.extend(nvidia_gpus(nvidia));
    found
}

fn nvidia_gpus(enabled: &mut bool) -> Vec<Gpu> {
    if !*enabled {
        return Vec::new();
    }
    match nvidia_query() {
        Ok(text) => parse_nvidia(&text),
        Err(NvidiaFail::Gone) => {
            *enabled = false;
            Vec::new()
        }
        Err(NvidiaFail::Later) => Vec::new(),
    }
}

enum NvidiaFail {
    /// The tool is missing or has nothing to report.
    Gone,
    /// It didn't answer in time; try again next sample.
    Later,
}

fn nvidia_query() -> Result<String, NvidiaFail> {
    let mut command = Command::new("nvidia-smi");
    command
        .args([
            "--query-gpu=name,utilization.gpu,temperature.gpu,memory.used,memory.total,power.draw",
            "--format=csv,noheader,nounits",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().map_err(|_| NvidiaFail::Gone)?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    use std::io::Read;
                    let _ = stdout.read_to_string(&mut out);
                }
                if status.success() {
                    return Ok(out);
                }
                // Driver/tool glitches are often brief; keep trying next sample.
                return Err(NvidiaFail::Later);
            }
            Ok(None) if started.elapsed() > Duration::from_secs(3) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(NvidiaFail::Later);
            }
            Ok(None) => thread::sleep(Duration::from_millis(30)),
            Err(_) => return Err(NvidiaFail::Gone),
        }
    }
}

fn parse_nvidia(text: &str) -> Vec<Gpu> {
    text.lines()
        .filter_map(|line| {
            let fields = csv_fields(line);
            if fields.len() < 6 {
                return None;
            }
            let name = fields[0].trim();
            if name.is_empty() {
                return None;
            }
            Some(Gpu {
                name: name.to_owned(),
                percent: metric(&fields[1]).map(percent),
                celsius: metric(&fields[2]).map(|c| c.round().clamp(0.0, 255.0) as u8),
                memory_used: mib(metric(&fields[3])),
                memory_total: mib(metric(&fields[4])),
                watts: metric(&fields[5]).filter(|w| (0.0..MAX_WATTS).contains(w)),
            })
        })
        .collect()
}

fn csv_fields(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => {
                fields.push(std::mem::take(&mut cur));
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    fields.push(cur);
    fields
}

fn metric(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("N/A") || text.starts_with('[') {
        return None;
    }
    text.parse().ok()
}

/// `nvidia-smi` reports memory in MiB.
fn mib(value: Option<f64>) -> Option<u64> {
    value
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| (n * 1024.0 * 1024.0) as u64)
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
        // Available, capacity, then the mount, which may contain spaces.
        if fields.next().is_none() || fields.next().is_none() {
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
        ));
    }
    out
}

/// `netstat -ibn` lines, using the header's column positions so an empty
/// address field doesn't shift the byte counts.
#[cfg(any(target_os = "macos", test))]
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

#[cfg(any(target_os = "macos", test))]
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
    const HOST_CPU_LOAD_INFO: i32 = 3;
    const KERN_SUCCESS: i32 = 0;
    unsafe extern "C" {
        fn mach_host_self() -> u32;
        fn host_statistics(
            host_priv: u32,
            flavor: i32,
            host_info_out: *mut u32,
            host_info_out_cnt: *mut u32,
        ) -> i32;
    }
    let mut ticks = [0u32; 4];
    let mut count = ticks.len() as u32;
    // SAFETY: `ticks` has `count` elements, matching `HOST_CPU_LOAD_INFO`.
    let rc = unsafe {
        host_statistics(
            mach_host_self(),
            HOST_CPU_LOAD_INFO,
            ticks.as_mut_ptr(),
            &mut count,
        )
    };
    if rc != KERN_SUCCESS || count < 4 {
        return None;
    }
    let busy = u64::from(ticks[0]) + u64::from(ticks[1]) + u64::from(ticks[3]);
    let total = busy + u64::from(ticks[2]);
    Some(CpuTimes { busy, total })
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn cpu_times() -> Option<CpuTimes> {
    None
}

fn cpu_celsius(cached: &mut Option<PathBuf>) -> Option<u8> {
    #[cfg(target_os = "linux")]
    {
        linux::cpu_celsius(cached)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cached;
        None
    }
}

fn cpu_ghz() -> Option<f32> {
    #[cfg(target_os = "linux")]
    {
        linux::cpu_ghz()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn load_1() -> Option<f32> {
    #[cfg(target_os = "linux")]
    {
        linux::load_1()
    }
    #[cfg(not(target_os = "linux"))]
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

fn battery_watts() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        linux::battery_watts()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn fans() -> Vec<Fan> {
    #[cfg(target_os = "linux")]
    {
        linux::fans()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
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
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{
        Drive, Fan, Gpu, MIN_DRIVE, RaplSample, disk_of, finish_drives, parse_meminfo,
        parse_mounts, parse_net_dev, percent, rapl_kind, wanted_mount,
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
        let mut seen = HashSet::new();
        for mount in parse_mounts(&text) {
            if !wanted_mount(&mount) || !seen.insert(mount.mount.clone()) {
                continue;
            }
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

    pub(super) fn amd_gpus() -> Vec<Gpu> {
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
            .filter_map(|card| amd_gpu(&card.path().join("device")))
            .collect()
    }

    fn amd_gpu(device: &Path) -> Option<Gpu> {
        let busy = device.join("gpu_busy_percent");
        if !busy.is_file() {
            return None;
        }
        let percent = read_f64(&busy).map(percent);
        let memory_used = read_u64(&device.join("mem_info_vram_used"));
        let memory_total = read_u64(&device.join("mem_info_vram_total"));
        let celsius = block_temp(device);
        let watts = amd_watts(device);
        let name = if hwmon_named(device, "amdgpu") {
            "AMD GPU"
        } else {
            "GPU"
        };
        Some(Gpu {
            name: name.to_owned(),
            percent,
            celsius,
            memory_used,
            memory_total,
            watts,
        })
    }

    fn amd_watts(device: &Path) -> Option<f64> {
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

    fn hwmon_named(device: &Path, wanted: &str) -> bool {
        let Ok(entries) = fs::read_dir(device.join("hwmon")) else {
            return false;
        };
        entries
            .flatten()
            .any(|entry| read_text(&entry.path().join("name")).as_deref() == Some(wanted))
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

    pub(super) fn memory() -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
        let mut status = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..MEMORYSTATUSEX::default()
        };
        // SAFETY: `status.dwLength` is set and the struct lives through the call.
        if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 || status.ullTotalPhys == 0 {
            return (None, None, None, None);
        }
        let total = status.ullTotalPhys;
        let used = total.saturating_sub(status.ullAvailPhys.min(total));
        (Some(total), Some(used), None, None)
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
                celsius: None,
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
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{Drive, MIN_DRIVE, finish_drives, mac_physical, parse_df, parse_netstat_ib};

    pub(super) fn memory() -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
        let Some(total) = sysctl_u64(c"hw.memsize").filter(|total| *total > 0) else {
            return (None, None, None, None);
        };
        let (Some(page), Some(free_pages)) = (page_size(), vm_free_pages()) else {
            return (Some(total), None, None, None);
        };
        let free = free_pages.saturating_mul(page).min(total);
        (Some(total), Some(total.saturating_sub(free)), None, None)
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
        unsafe extern "C" {
            fn mach_host_self() -> u32;
            fn host_page_size(host: u32, size: *mut u32) -> i32;
        }
        let mut size = 0u32;
        // SAFETY: `size` is writable.
        let rc = unsafe { host_page_size(mach_host_self(), &mut size) };
        (rc == 0 && size > 0).then_some(u64::from(size))
    }

    fn vm_free_pages() -> Option<u64> {
        const HOST_VM_INFO64: i32 = 4;
        unsafe extern "C" {
            fn mach_host_self() -> u32;
            fn host_statistics64(host: u32, flavor: i32, info: *mut u32, count: *mut u32) -> i32;
        }
        let mut counts = [0u32; 4];
        let mut count = counts.len() as u32;
        // SAFETY: `counts` has `count` elements. Only the leading free-page field is read.
        let rc = unsafe {
            host_statistics64(
                mach_host_self(),
                HOST_VM_INFO64,
                counts.as_mut_ptr(),
                &mut count,
            )
        };
        (rc == 0 && count >= 1).then_some(u64::from(counts[0]))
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
        let output = Command::new("netstat").args(["-ibn"]).output().ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        Some(
            parse_netstat_ib(&text)
                .into_iter()
                .filter(|(name, _, _)| mac_physical(name))
                .collect(),
        )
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
        assert_eq!(snap.gpus.len(), 1);
        assert_eq!(snap.gpus[0].name, "cached");
        assert_eq!(snap.gpus[0].percent, Some(7));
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
    fn nvidia_csv_keeps_each_gpu_and_ignores_blanks() {
        let text = "\
NVIDIA GeForce RTX 3060, 12, 59.50, 888, 12288, 51.19
\"GPU, spare\", [N/A], N/A, 0, 1024, [N/A]
";
        let gpus = parse_nvidia(text);
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].name, "NVIDIA GeForce RTX 3060");
        assert_eq!(gpus[0].percent, Some(12));
        assert_eq!(gpus[0].celsius, Some(60));
        assert_eq!(gpus[0].memory_used, Some(888 * 1024 * 1024));
        assert!((gpus[0].watts.unwrap() - 51.19).abs() < 0.01);
        assert_eq!(gpus[1].name, "GPU, spare");
        assert_eq!(gpus[1].percent, None);
        assert_eq!(gpus[1].watts, None);
    }

    #[test]
    fn power_prefers_battery_then_estimates_wall_draw() {
        let battery = combine_power(Some(30.0), Some(40.0), Some(10.0), None, Some(20.0));
        assert_eq!(battery.note, "Whole PC");
        assert!((battery.watts.unwrap() - 30.0).abs() < 0.01);

        // Platform 40 W + GPU 20 W + 20 W unmetered, at 88% PSU → 90.9 W.
        let platform = combine_power(None, Some(40.0), Some(10.0), None, Some(20.0));
        assert_eq!(platform.note, "Whole PC · estimate");
        assert!((platform.watts.unwrap() - 90.909).abs() < 0.1);
        assert!(platform.detail.contains("platform + GPU"));

        // CPU 10 + memory 2 + GPU 20 + 20 unmetered / 0.88 → 59.1 W.
        let parts = combine_power(None, None, Some(10.0), Some(2.0), Some(20.0));
        assert_eq!(parts.note, "Whole PC · estimate");
        assert!((parts.watts.unwrap() - 59.091).abs() < 0.1);
        assert!(parts.detail.contains("CPU package + memory + GPU"));

        let gpu = combine_power(None, None, None, None, Some(51.0));
        assert_eq!(gpu.note, "Whole PC · estimate");
        assert!((gpu.watts.unwrap() - 80.682).abs() < 0.1);

        let none = combine_power(None, None, None, None, None);
        assert!(none.watts.is_none());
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
    fn nvidia_smi_readings_show_up_when_the_tool_works() {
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
    fn an_empty_rapl_follow_up_keeps_the_prior_baseline() {
        let mut sampler = Sampler {
            rapl: vec![RaplSample {
                path: PathBuf::from("/tmp/computer-link-fake-rapl"),
                kind: RaplKind::Package,
                energy: 1_000,
                range: 1_000_000,
            }],
            at: Some(Instant::now() - Duration::from_millis(500)),
            nvidia: false,
            ..Sampler::default()
        };
        if !read_rapl().is_empty() {
            // This host has live RAPL; the preserve-on-empty path isn't exercised.
            return;
        }
        let _ = sampler.sample();
        assert_eq!(sampler.rapl.len(), 1);
        assert_eq!(sampler.rapl[0].energy, 1_000);
    }
}
