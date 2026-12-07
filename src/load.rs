//! The host's CPU and GPU load and temperatures, which the launcher shows for
//! the selected device.
//!
//! A `Load` or `LanLoad` connection asks the host to measure about every two
//! seconds and send each reading as a `HostLoad` on the control stream. The
//! host measures only while someone watches, and like previews it doesn't take
//! the desktop session slot. Every watcher shares one measuring task
//! ([`Feed`]), so `nvidia-smi` runs at most once per reading however many
//! launchers are watching.
//!
//! CPU usage comes from `/proc/stat` on Linux and `GetSystemTimes` on Windows,
//! and the CPU temperature from the kernel's hardware monitors on Linux. GPU
//! readings come from `nvidia-smi` for NVIDIA GPUs, and from the `amdgpu`
//! driver on Linux. Whatever a host can't measure is left out.

use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::sync::{Semaphore, oneshot, watch};

use crate::lan::Route;
use crate::proto::{self, Hello, HostLoad, Reply, Request};
use crate::transfer;

/// How often the host measures.
const EVERY: Duration = Duration::from_secs(2);
/// The first reading waits this long, so CPU usage covers a real interval.
const FIRST_AFTER: Duration = Duration::from_millis(500);
/// How many viewers a host serves at once.
static SLOTS: Semaphore = Semaphore::const_new(8);
/// A host that sends nothing for this long has stopped.
const STALL: Duration = Duration::from_secs(10);
/// A watcher nobody has looked at for this long closes its connection.
const IDLE: Duration = Duration::from_secs(5);
/// A reading older than this isn't shown.
const STALE: Duration = Duration::from_secs(7);

// Host

/// Sends the host's load to the viewer on `send` until the connection closes.
pub async fn serve(conn: quinn::Connection, mut send: quinn::SendStream) -> Result<()> {
    let Ok(_slot) = SLOTS.try_acquire() else {
        return tokio::time::timeout(Duration::from_secs(2), async {
            let why = "too many viewers are watching this computer's load".to_owned();
            proto::write_msg(&mut send, &Reply::Refused(why)).await?;
            send.finish()?;
            let _ = send.stopped().await;
            anyhow::Ok(())
        })
        .await?;
    };
    let feed = Feed::shared(&MEASURING, FIRST_AFTER, EVERY, Meter::new);
    let mut readings = feed.readings.clone();
    let result = async {
        proto::write_msg(&mut send, &Reply::Load).await?;
        loop {
            // A watcher that joins a running feed gets its latest reading at
            // once instead of waiting for the next.
            let latest = *readings.borrow_and_update();
            if let Some(load) = latest {
                tokio::time::timeout(STALL, proto::write_msg(&mut send, &load))
                    .await
                    .context("the viewer stopped reading")??;
            }
            tokio::select! {
                changed = readings.changed() => {
                    if changed.is_err() {
                        bail!("the host stopped measuring");
                    }
                }
                _ = conn.closed() => return Ok(()),
            }
        }
    }
    .await;
    drop(feed);
    if conn.close_reason().is_some() {
        return Ok(());
    }
    result
}

/// The feed every load watcher on this host shares.
static MEASURING: Mutex<Weak<Feed<HostLoad>>> = Mutex::new(Weak::new());

/// Readings taken by one background task and shared by every watcher. The
/// task starts with the first watcher and stops when the last one drops its
/// `Arc`.
struct Feed<T> {
    readings: watch::Receiver<Option<T>>,
    task: tokio::task::JoinHandle<()>,
}

impl<T: Send + Sync + 'static> Feed<T> {
    /// The running feed in `slot`, or a new one that takes a reading after
    /// `first_after` and then every `every`. `start` makes the reader, once,
    /// inside the feed's task.
    fn shared<S, R, F>(
        slot: &Mutex<Weak<Feed<T>>>,
        first_after: Duration,
        every: Duration,
        start: S,
    ) -> Arc<Feed<T>>
    where
        S: FnOnce() -> R + Send + 'static,
        R: Future<Output = F> + Send,
        F: Reader<T>,
    {
        let mut slot = slot.lock().unwrap();
        if let Some(feed) = slot.upgrade() {
            return feed;
        }
        let (tx, readings) = watch::channel(None);
        let task = tokio::spawn(async move {
            let mut reader = start().await;
            let mut wait = first_after;
            loop {
                tokio::time::sleep(wait).await;
                wait = every;
                let reading = reader.read().await;
                if tx.send(Some(reading)).is_err() {
                    return;
                }
            }
        });
        let feed = Arc::new(Feed { readings, task });
        *slot = Arc::downgrade(&feed);
        feed
    }
}

impl<T> Drop for Feed<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Takes one reading for a [`Feed`].
trait Reader<T>: Send + 'static {
    fn read(&mut self) -> impl Future<Output = T> + Send;
}

impl Reader<HostLoad> for Meter {
    fn read(&mut self) -> impl Future<Output = HostLoad> + Send {
        Meter::read(self)
    }
}

/// What the host measures with, found once per feed.
struct Meter {
    cpu: Option<CpuTimes>,
    cpu_sensor: Option<std::path::PathBuf>,
    amd: Vec<AmdGpu>,
    /// Cleared when `nvidia-smi` can't run, so it isn't tried again.
    nvidia: bool,
}

impl Meter {
    async fn new() -> Self {
        let (cpu, cpu_sensor, amd) =
            tokio::task::spawn_blocking(|| (cpu_times(), cpu_sensor(), amd_gpus()))
                .await
                .unwrap_or_default();
        Self {
            cpu,
            cpu_sensor,
            amd,
            nvidia: true,
        }
    }

    async fn read(&mut self) -> HostLoad {
        let sensor = self.cpu_sensor.clone();
        let amd = self.amd.clone();
        let files = tokio::task::spawn_blocking(move || {
            let celsius = sensor.and_then(|path| millidegrees(&path));
            let mut gpu = Gpu::default();
            for card in &amd {
                gpu.merge(card.read());
            }
            (cpu_times(), celsius, gpu)
        });
        let (files, nvidia) = tokio::join!(files, nvidia(self.nvidia));
        let (now, cpu_celsius, mut gpu) = files.unwrap_or_default();
        let cpu_percent = match (self.cpu, now) {
            (Some(then), Some(now)) => now.percent_since(then),
            _ => None,
        };
        if now.is_some() {
            self.cpu = now;
        }
        match nvidia {
            Some(Ok(nvidia)) => gpu.merge(nvidia),
            Some(Err(())) => self.nvidia = false,
            None => {}
        }
        HostLoad {
            cpu_percent,
            cpu_celsius,
            gpu_percent: gpu.percent,
            gpu_celsius: gpu.celsius,
        }
    }
}

/// Time spent busy and in total, in the system's own units, since boot.
#[derive(Debug, Clone, Copy, PartialEq)]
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

/// Reads the summed `cpu` line of `/proc/stat`. Idle and I/O wait count as
/// not busy.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat(text: &str) -> Option<CpuTimes> {
    let mut fields = text.lines().next()?.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    // user nice system idle iowait irq softirq steal; guest time is already
    // counted in user and nice.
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
    // SAFETY: all three pointers are to FILETIMEs that live through the call.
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
    const CPU_STATE_USER: usize = 0;
    const CPU_STATE_SYSTEM: usize = 1;
    const CPU_STATE_IDLE: usize = 2;
    const CPU_STATE_NICE: usize = 3;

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
    // SAFETY: `ticks` has `count` elements matching `HOST_CPU_LOAD_INFO_COUNT`.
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
    let busy = u64::from(ticks[CPU_STATE_USER])
        + u64::from(ticks[CPU_STATE_SYSTEM])
        + u64::from(ticks[CPU_STATE_NICE]);
    let total = busy + u64::from(ticks[CPU_STATE_IDLE]);
    Some(CpuTimes { busy, total })
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn cpu_times() -> Option<CpuTimes> {
    None
}

/// The file holding the CPU temperature: the package or die sensor of a known
/// CPU driver, else a board's CPU thermal zone.
#[cfg(target_os = "linux")]
fn cpu_sensor() -> Option<std::path::PathBuf> {
    use std::path::Path;
    hwmon_cpu_sensor(Path::new("/sys/class/hwmon"))
        .or_else(|| thermal_zone(Path::new("/sys/class/thermal")))
}

#[cfg(not(target_os = "linux"))]
fn cpu_sensor() -> Option<std::path::PathBuf> {
    None
}

#[cfg(any(target_os = "linux", test))]
fn hwmon_cpu_sensor(root: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut best: Option<(u8, std::path::PathBuf)> = None;
    let mut dirs: Vec<_> = std::fs::read_dir(root).ok()?.flatten().collect();
    dirs.sort_by_key(|entry| entry.file_name());
    for entry in dirs {
        let dir = entry.path();
        let Ok(name) = std::fs::read_to_string(dir.join("name")) else {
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

/// The `temp*_input` file in a hardware monitor whose label comes first in
/// `labels`, else its first sensor.
#[cfg(any(target_os = "linux", test))]
fn labelled_input(dir: &std::path::Path, labels: &[&str]) -> Option<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if let Some(index) = file
            .strip_prefix("temp")
            .and_then(|f| f.strip_suffix("_label"))
            && let Ok(label) = std::fs::read_to_string(entry.path())
        {
            found.push((label.trim().to_owned(), index.to_owned()));
        }
    }
    let index = labels
        .iter()
        .find_map(|wanted| found.iter().find(|(label, _)| label == wanted))
        .map_or("1", |(_, index)| index.as_str());
    let input = dir.join(format!("temp{index}_input"));
    input.exists().then_some(input)
}

#[cfg(target_os = "linux")]
fn thermal_zone(root: &std::path::Path) -> Option<std::path::PathBuf> {
    const CPU: [&str; 5] = [
        "x86_pkg_temp",
        "cpu-thermal",
        "cpu_thermal",
        "soc-thermal",
        "soc_thermal",
    ];
    std::fs::read_dir(root).ok()?.flatten().find_map(|entry| {
        let kind = std::fs::read_to_string(entry.path().join("type")).ok()?;
        CPU.contains(&kind.trim())
            .then(|| entry.path().join("temp"))
            .filter(|p| p.exists())
    })
}

/// A temperature file in thousandths of a degree.
fn millidegrees(path: &std::path::Path) -> Option<u8> {
    let value: f64 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
    (value > 0.0).then(|| celsius(value / 1000.0))
}

/// The busiest and hottest of the GPUs read so far.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Gpu {
    percent: Option<u8>,
    celsius: Option<u8>,
}

impl Gpu {
    fn merge(&mut self, other: Gpu) {
        self.percent = self.percent.max(other.percent);
        self.celsius = self.celsius.max(other.celsius);
    }
}

/// An AMD GPU's busy and temperature files.
#[derive(Debug, Clone)]
struct AmdGpu {
    busy: std::path::PathBuf,
    temperature: Option<std::path::PathBuf>,
}

impl AmdGpu {
    fn read(&self) -> Gpu {
        let busy = std::fs::read_to_string(&self.busy).ok();
        Gpu {
            percent: busy.and_then(|b| b.trim().parse::<f64>().ok()).map(percent),
            celsius: self.temperature.as_deref().and_then(millidegrees),
        }
    }
}

#[cfg(target_os = "linux")]
fn amd_gpus() -> Vec<AmdGpu> {
    let Ok(cards) = std::fs::read_dir("/sys/class/drm") else {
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
        .filter_map(|card| {
            let device = card.path().join("device");
            let busy = device.join("gpu_busy_percent");
            if !busy.exists() {
                return None;
            }
            let temperature = std::fs::read_dir(device.join("hwmon"))
                .ok()
                .and_then(|mut dirs| dirs.find_map(|d| d.ok()))
                .map(|d| d.path().join("temp1_input"))
                .filter(|p| p.exists());
            Some(AmdGpu { busy, temperature })
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn amd_gpus() -> Vec<AmdGpu> {
    Vec::new()
}

/// Asks `nvidia-smi` for every NVIDIA GPU's utilization and temperature.
/// `None` when it isn't tried, `Err` when it can't run at all.
async fn nvidia(enabled: bool) -> Option<Result<Gpu, ()>> {
    if !enabled || cfg!(target_os = "macos") {
        return None;
    }
    let mut command = tokio::process::Command::new("nvidia-smi");
    command
        .args([
            "--query-gpu=utilization.gpu,temperature.gpu",
            "--format=csv,noheader,nounits",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::CREATE_NO_WINDOW);
    let output = match tokio::time::timeout(Duration::from_secs(3), command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => {
            log::debug!("no GPU readings from nvidia-smi: {e}");
            return Some(Err(()));
        }
        Err(_) => return Some(Ok(Gpu::default())),
    };
    if !output.status.success() {
        // No NVIDIA GPU or driver, or a driver updated since boot: the tool is
        // installed but has nothing to report. It prints why on stdout.
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            let text = String::from_utf8_lossy(&output.stdout);
            let why = text.lines().next().unwrap_or("").trim();
            log::warn!(
                "no GPU readings: nvidia-smi exited with {}: {why}",
                output.status
            );
        });
        return Some(Err(()));
    }
    Some(Ok(parse_nvidia(&String::from_utf8_lossy(&output.stdout))))
}

/// Reads `nvidia-smi`'s CSV, one GPU a line, keeping the busiest and hottest.
fn parse_nvidia(text: &str) -> Gpu {
    let mut gpu = Gpu::default();
    for line in text.lines() {
        let mut fields = line.split(',').map(|f| f.trim().parse::<f64>().ok());
        gpu.merge(Gpu {
            percent: fields.next().flatten().map(percent),
            celsius: fields.next().flatten().map(celsius),
        });
    }
    gpu
}

fn percent(value: f64) -> u8 {
    value.round().clamp(0.0, 100.0) as u8
}

fn celsius(value: f64) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

// Viewer

struct Shared {
    load: Option<(HostLoad, Instant)>,
    /// When the launcher last showed the reading.
    wanted: Instant,
}

/// Keeps a connection open that reads one host's load while the launcher
/// shows it. Dropping it closes the connection.
pub struct Watcher {
    shared: Arc<Mutex<Shared>>,
    _stop: oneshot::Sender<()>,
}

impl Watcher {
    pub fn start(
        rt: &tokio::runtime::Handle,
        device: String,
        port: u16,
        route: Route,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            load: None,
            wanted: Instant::now(),
        }));
        let (stop, stopped) = oneshot::channel();
        rt.spawn(run(
            device,
            port,
            route,
            shared.clone(),
            Box::new(repaint),
            stopped,
        ));
        Self {
            shared,
            _stop: stop,
        }
    }

    /// The latest reading, unless it is old. Calling it says the reading is
    /// on screen; a watcher that isn't asked for a few seconds disconnects
    /// until it is.
    pub fn latest(&self) -> Option<HostLoad> {
        let mut shared = self.shared.lock().unwrap();
        shared.wanted = Instant::now();
        shared
            .load
            .filter(|(_, at)| at.elapsed() < STALE)
            .map(|(load, _)| load)
    }
}

type Repaint = Box<dyn Fn() + Send + Sync>;

/// Keeps a load connection open, reconnecting after failures, until the
/// `Watcher` is dropped.
async fn run(
    device: String,
    port: u16,
    route: Route,
    shared: Arc<Mutex<Shared>>,
    repaint: Repaint,
    mut stop: oneshot::Receiver<()>,
) {
    let mut wait = Duration::from_secs(1);
    loop {
        while shared.lock().unwrap().wanted.elapsed() > IDLE {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                _ = &mut stop => return,
            }
        }
        let started = Instant::now();
        let result = tokio::select! {
            result = watch(&device, port, route, &shared, &repaint) => result,
            _ = &mut stop => return,
        };
        // `Ok` means nobody was looking: start again once someone is.
        let Err(e) = result else { continue };
        log::debug!("load of {device}: {e:#}");
        if started.elapsed() > Duration::from_secs(30) {
            wait = Duration::from_secs(1);
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = &mut stop => return,
        }
        // Older hosts don't know the request, so retries slow down to one
        // every half minute.
        wait = (wait * 2).min(Duration::from_secs(30));
    }
}

/// One load connection. Returns `Ok` when the launcher stopped showing it.
async fn watch(
    device: &str,
    port: u16,
    route: Route,
    shared: &Mutex<Shared>,
    repaint: &Repaint,
) -> Result<()> {
    let opened = transfer::open_route(device, port, route).await?;
    let request = match opened.ticket {
        Some(ticket) => Request::LanLoad { ticket },
        None => Request::Load,
    };
    let (mut send, mut recv) = opened.conn.open_bi().await?;
    let hello = Hello {
        version: proto::VERSION,
        request,
    };
    proto::write_msg(&mut send, &hello).await?;
    const OLD_HOST: &str = "this host doesn't report its load; update Computer Link on it";
    let reply = tokio::time::timeout(Duration::from_secs(10), proto::read_msg(&mut recv))
        .await
        .context("the host did not answer")?
        .context(OLD_HOST)?;
    match reply {
        Some(Reply::Load) => {}
        Some(Reply::Refused(why)) => bail!("{why}"),
        _ => bail!(OLD_HOST),
    }
    loop {
        let load: HostLoad = tokio::time::timeout(STALL, proto::read_msg(&mut recv))
            .await
            .context("the host stopped sending its load")??
            .context("the host stopped sending its load")?;
        let idle = {
            let mut shared = shared.lock().unwrap();
            shared.load = Some((load, Instant::now()));
            shared.wanted.elapsed() > IDLE
        };
        repaint();
        if idle {
            opened.conn.close(0u32.into(), b"load hidden");
            let _ = tokio::time::timeout(Duration::from_secs(1), opened.endpoint.wait_idle()).await;
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_usage_counts_idle_and_iowait_as_not_busy() {
        let then = parse_proc_stat("cpu  100 0 100 700 100 0 0 0 0 0\ncpu0 1 2 3 4\n").unwrap();
        assert_eq!(
            then,
            CpuTimes {
                busy: 200,
                total: 1000
            }
        );
        let now = parse_proc_stat("cpu  400 0 100 1000 100 0 0 0 0 0\n").unwrap();
        assert_eq!(now.percent_since(then), Some(50));
        // No time passed, or the counters went backwards.
        assert_eq!(then.percent_since(then), None);
        assert_eq!(then.percent_since(now), None);
        assert_eq!(parse_proc_stat("intr 1 2 3\n"), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn measures_this_computers_cpu() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let load = rt.block_on(async {
            let mut meter = Meter::new().await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            meter.read().await
        });
        assert!(load.cpu_percent.is_some_and(|p| p <= 100), "{load:?}");
    }

    /// Counts its readings, and says which one each was.
    struct Counting(Arc<std::sync::atomic::AtomicUsize>);

    impl Reader<usize> for Counting {
        fn read(&mut self) -> impl Future<Output = usize> + Send {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            async move { n }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn watchers_share_one_feed_that_stops_with_the_last() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        static SLOT: Mutex<Weak<Feed<usize>>> = Mutex::new(Weak::new());
        const FIRST: Duration = Duration::from_millis(10);
        const EVERY: Duration = Duration::from_millis(50);
        let reads = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let start = || {
            let (reads, starts) = (reads.clone(), starts.clone());
            move || {
                starts.fetch_add(1, SeqCst);
                async move { Counting(reads) }
            }
        };

        let first = Feed::shared(&SLOT, FIRST, EVERY, start());
        let second = Feed::shared(&SLOT, FIRST, EVERY, start());
        assert!(
            Arc::ptr_eq(&first, &second),
            "the second watcher joins the feed"
        );
        let (mut a, mut b) = (first.readings.clone(), second.readings.clone());
        tokio::time::timeout(Duration::from_secs(2), a.changed())
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), b.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*a.borrow(), *b.borrow(), "both see the same reading");

        // Two watchers, one reader: about one reading per period, not two.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let taken = reads.load(SeqCst);
        assert!((2..=9).contains(&taken), "{taken} readings in ~310 ms");
        assert_eq!(starts.load(SeqCst), 1);

        // The last watcher leaving stops the measuring.
        drop(first);
        assert!(
            SLOT.lock().unwrap().upgrade().is_some(),
            "one watcher is left"
        );
        drop(second);
        assert!(SLOT.lock().unwrap().upgrade().is_none());
        tokio::time::sleep(Duration::from_millis(20)).await;
        let stopped_at = reads.load(SeqCst);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            reads.load(SeqCst),
            stopped_at,
            "no readings after the last watcher"
        );

        // The next watcher starts a new feed.
        let third = Feed::shared(&SLOT, FIRST, EVERY, start());
        tokio::time::timeout(Duration::from_secs(2), third.readings.clone().changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(starts.load(SeqCst), 2);
        drop(third);
    }

    #[test]
    fn nvidia_readings_keep_the_busiest_and_hottest_gpu() {
        assert_eq!(
            parse_nvidia("12, 48\n87, 41\n"),
            Gpu {
                percent: Some(87),
                celsius: Some(48)
            }
        );
        assert_eq!(
            parse_nvidia("[N/A], 55\n"),
            Gpu {
                percent: None,
                celsius: Some(55)
            }
        );
        // Newer drivers report fractions of a degree.
        assert_eq!(parse_nvidia("13, 47.64\n").celsius, Some(48));
        assert_eq!(parse_nvidia(""), Gpu::default());
    }

    #[test]
    fn finds_the_cpu_package_sensor() {
        let root = tempfile::tempdir().unwrap();
        let write = |dir: &str, file: &str, text: &str| {
            let dir = root.path().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(file), text).unwrap();
        };
        write("hwmon0", "name", "acpitz\n");
        write("hwmon0", "temp1_input", "27800\n");
        write("hwmon1", "name", "nvme\n");
        write("hwmon1", "temp1_input", "40850\n");
        write("hwmon2", "name", "k10temp\n");
        write("hwmon2", "temp1_label", "Tctl\n");
        write("hwmon2", "temp1_input", "61250\n");
        write("hwmon2", "temp3_label", "Tccd1\n");
        write("hwmon2", "temp3_input", "58000\n");

        let input = hwmon_cpu_sensor(root.path()).unwrap();
        assert_eq!(input, root.path().join("hwmon2").join("temp1_input"));
        assert_eq!(millidegrees(&input), Some(61));

        std::fs::remove_dir_all(root.path().join("hwmon2")).unwrap();
        let input = hwmon_cpu_sensor(root.path()).unwrap();
        assert_eq!(millidegrees(&input), Some(28));
    }
}
