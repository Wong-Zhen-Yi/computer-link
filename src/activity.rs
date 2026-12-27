//! Processes using CPU or memory, for the hardware dashboard's Activity list,
//! and the request that asks the host to stop one of them.
//!
//! CPU share needs two samples, like the machine's own CPU figure, so the first
//! sample only has memory. CPU shares use Windows Task Manager's convention:
//! process CPU delta divided by total logical-CPU capacity across the interval,
//! rounded to tenths of a percent (`0.1%` resolution, `0.0%`–`100.0%`). A
//! process is listed when it uses at least `0.1%` of the computer or a
//! noticeable amount of memory. Stop checks the name again, so a pid that has
//! already been reused is left alone.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::lan::Route;
use crate::net::Traffic;
use crate::proto::{self, HostJob, HostProcess, Reply, Request};

const LIMIT: usize = 8;
/// Below this CPU share (in tenths of a percent, so `1` = `0.1%`), a process
/// is listed only for its memory.
const MIN_CPU_TENTHS: u16 = 1;
const NAME_LIMIT: usize = 48;

/// Lightweight per-process telemetry used by the pool load guard to measure
/// pool job trees and group heavy non-pool processes without spawning tools.
#[derive(Debug, Clone)]
pub(crate) struct ProcessInfo {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub name: String,
    pub rss_bytes: u64,
    pub cmdline: String,
}

/// Returns a best-effort snapshot of live processes with PID, parent PID,
/// process group ID (on Unix), name, resident memory, and command line hint.
pub(crate) fn process_snapshot() -> Vec<ProcessInfo> {
    #[cfg(target_os = "linux")]
    {
        linux::process_snapshot()
    }
    #[cfg(windows)]
    {
        windows::process_snapshot()
    }
    #[cfg(target_os = "macos")]
    {
        processes()
            .into_iter()
            .map(|row| ProcessInfo {
                pid: row.pid,
                ppid: 0,
                pgid: 0,
                cmdline: row.name.clone(),
                name: row.name,
                rss_bytes: row.memory,
            })
            .collect()
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        Vec::new()
    }
}

/// Remembers the previous CPU counters. One lives in the host's hardware sampler.
#[derive(Default)]
pub(crate) struct Tracker {
    cpu: HashMap<u32, u64>,
    machine: Option<u64>,
    at: Option<Instant>,
}

impl Tracker {
    /// Whether a previous sample exists to compute CPU deltas against.
    pub(crate) fn has_baseline(&self) -> bool {
        self.at.is_some()
    }

    pub(crate) fn sample(
        &mut self,
        memory_total: Option<u64>,
    ) -> (Vec<HostProcess>, Vec<Option<u16>>) {
        let now = Instant::now();
        let rows = processes();
        let machine = machine_cpu();
        let dt = self.at.map(|then| now.saturating_duration_since(then));
        self.at = Some(now);
        let denom = match (machine, self.machine) {
            (Some(now_ticks), Some(then_ticks)) => {
                now_ticks.checked_sub(then_ticks).filter(|delta| *delta > 0)
            }
            _ => elapsed_denom(dt),
        };
        if machine.is_some() {
            self.machine = machine;
        }

        let own = std::process::id();
        let mut next = HashMap::with_capacity(rows.len());
        let mut ranked = Vec::new();
        for row in rows {
            let cpu_tenths = self.prev_share_tenths(row.pid, row.cpu, denom);
            next.insert(row.pid, row.cpu);
            ranked.push(Candidate {
                pid: row.pid,
                name: row.name,
                cpu_tenths,
                memory: row.memory,
                own: row.pid == own,
            });
        }
        self.cpu = next;
        rank(ranked, memory_total)
    }

    fn prev_share_tenths(&self, pid: u32, cpu: u64, denom: Option<u64>) -> Option<u16> {
        let then = self.cpu.get(&pid)?;
        let denom = denom?;
        let delta = cpu.checked_sub(*then)?;
        Some(share_tenths(delta, denom))
    }
}

struct Candidate {
    pid: u32,
    name: String,
    cpu_tenths: Option<u16>,
    memory: u64,
    own: bool,
}

/// Keeps the processes most worth showing, busiest CPU first.
fn rank(
    mut rows: Vec<Candidate>,
    memory_total: Option<u64>,
) -> (Vec<HostProcess>, Vec<Option<u16>>) {
    let floor = memory_floor(memory_total);
    rows.retain(|row| {
        !row.name.is_empty()
            && (row.cpu_tenths.unwrap_or(0) >= MIN_CPU_TENTHS || row.memory >= floor)
    });
    rows.sort_by(|a, b| {
        b.cpu_tenths
            .unwrap_or(0)
            .cmp(&a.cpu_tenths.unwrap_or(0))
            .then(b.memory.cmp(&a.memory))
            .then(a.pid.cmp(&b.pid))
    });
    rows.truncate(LIMIT);
    let mut processes = Vec::with_capacity(rows.len());
    let mut cpu_tenths = Vec::with_capacity(rows.len());
    for row in rows {
        cpu_tenths.push(row.cpu_tenths);
        processes.push(HostProcess {
            pid: row.pid,
            name: row.name,
            cpu_percent: row.cpu_tenths.map(tenths_to_percent),
            memory: row.memory,
            own: row.own,
        });
    }
    (processes, cpu_tenths)
}

/// 2% of RAM, kept between 8 and 32 MiB so a huge machine still lists ordinary
/// processes and a small one doesn't fill the list with idle helpers.
fn memory_floor(total: Option<u64>) -> u64 {
    let cap = 32 << 20;
    let floor = 8 << 20;
    match total {
        Some(total) if total > 0 => (total / 50).clamp(floor, cap),
        _ => cap,
    }
}

/// CPU share in tenths of a percent (`0..=1000` for `0.0%..=100.0%`), matching
/// Windows Task Manager's Processes tab (`0.1%` resolution).
fn share_tenths(delta: u64, denom: u64) -> u16 {
    if denom == 0 {
        return 0;
    }
    let tenths = (delta as f64) * 1000.0 / (denom as f64);
    if !tenths.is_finite() {
        return 0;
    }
    tenths.round().clamp(0.0, 1000.0) as u16
}

fn tenths_to_percent(tenths: u16) -> u8 {
    ((tenths.min(1000) + 5) / 10) as u8
}

/// Formats a tenths-of-a-percent CPU value as `"14.2%"`, `"0.3%"`, `"0.0%"`,
/// or `"–"` when no baseline exists yet.
pub(crate) fn format_cpu_tenths(tenths: Option<u16>) -> String {
    match tenths {
        Some(t) => {
            let clamped = t.min(1000);
            format!("{}.{}%", clamped / 10, clamped % 10)
        }
        None => "–".to_owned(),
    }
}

/// Converts Mach absolute time ticks to nanoseconds using the host's timebase
/// ratio (`numer / denom`). On Intel Macs this is 1/1; on Apple Silicon it is
/// 125/3 (24 MHz), where raw ticks are ~41.67x smaller than nanoseconds.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn mach_ticks_to_nanos(ticks: u64, numer: u32, denom: u32) -> u64 {
    if denom == 0 {
        return ticks;
    }
    let nanos = (u128::from(ticks) * u128::from(numer)) / u128::from(denom);
    u64::try_from(nanos).unwrap_or(u64::MAX)
}

fn clip(name: &str) -> String {
    let mut out = String::new();
    for ch in name.trim().chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > NAME_LIMIT {
            break;
        }
        out.push(ch);
    }
    out
}

/// Asks `device` to stop `pid` when it is still named `name`.
pub(crate) async fn request(
    device: &str,
    port: u16,
    route: Route,
    pid: u32,
    name: String,
) -> Result<()> {
    let opened = crate::peer::open_route(device, port, route, Traffic::Desktop).await?;
    let message = match opened.ticket {
        Some(ticket) => Request::LanStopProcess { ticket, pid, name },
        None => Request::StopProcess { pid, name },
    };
    let (_send, mut recv) = crate::peer::open_control_stream(&opened.conn, message).await?;
    let reply = tokio::time::timeout(Duration::from_secs(15), proto::read_msg::<Reply>(&mut recv))
        .await
        .context("no reply from the computer")??;
    opened.close_gracefully(b"stop process done").await;
    match reply {
        Some(Reply::ProcessStopped) => Ok(()),
        Some(Reply::Refused(why)) => bail!("{why}"),
        _ => bail!(
            "No reply. Update Computer Link on {device} to stop a process from the hardware dashboard."
        ),
    }
}

/// Stops `pid` when it is still named `name` (either its OS process name or its
/// registered job name from `active-jobs`). For registered jobs with a valid
/// cancel file inside the active-jobs directory, triggers cooperative tree
/// cancellation first so workers (including elevated Windows Session 0 jobs)
/// cleanly terminate their entire process tree.
pub(crate) fn stop(pid: u32, name: &str) -> Result<()> {
    if pid <= 1 {
        bail!("That process can't be stopped.");
    }
    if pid == std::process::id() {
        bail!("Computer Link can't stop itself from here.");
    }
    if let Some(cancel_path) = matching_registered_cancel_file(pid, name) {
        std::fs::write(&cancel_path, b"cancel\n").context("Couldn't signal the job to stop.")?;
        return Ok(());
    }
    let Some(current) = process_name(pid) else {
        bail!("That process has already exited.");
    };
    if current != name {
        bail!("That process has already exited.");
    }
    signal(pid)
}

#[derive(Deserialize)]
struct ActiveJobFile {
    job: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    lane: String,
    pid: u32,
    #[serde(default)]
    worker_pid: Option<u32>,
    #[serde(default)]
    started_ms: Option<u64>,
    #[serde(default)]
    cancel_file: Option<String>,
}

fn active_jobs_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    Some(
        home.join(".local")
            .join("share")
            .join("Alterra")
            .join("active-jobs"),
    )
}

/// Reads live registered jobs from `~/.local/share/Alterra/active-jobs/*.json`.
/// Verifies each job's PID is currently alive so stale files from crashed runs
/// are never reported.
pub(crate) fn registered_jobs() -> Vec<HostJob> {
    let Some(dir) = active_jobs_dir() else {
        return Vec::new();
    };
    registered_jobs_in(&dir, &live_pids())
}

fn registered_jobs_in(dir: &Path, live: &HashSet<u32>) -> Vec<HostJob> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<ActiveJobFile>(&bytes) else {
            continue;
        };
        if record.pid <= 1 {
            continue;
        }
        let alive =
            live.contains(&record.pid) || record.worker_pid.is_some_and(|wp| live.contains(&wp));
        if !alive {
            continue;
        }
        let name = clip(&record.job);
        if name.is_empty() {
            continue;
        }
        let kind = match record.kind.trim().to_ascii_lowercase().as_str() {
            "render" => "render",
            "encode" => "encode",
            "build" => "build",
            _ => "compute",
        };
        let elapsed_secs = record
            .started_ms
            .map(|started| now_ms.saturating_sub(started) / 1000)
            .unwrap_or(0);
        out.push(HostJob {
            pid: record.pid,
            name,
            kind: kind.to_owned(),
            lane: clip(&record.lane),
            elapsed_secs,
        });
    }
    out.sort_by(|a, b| a.pid.cmp(&b.pid).then_with(|| a.name.cmp(&b.name)));
    out
}

fn matching_registered_cancel_file(pid: u32, name: &str) -> Option<PathBuf> {
    let dir = active_jobs_dir()?;
    matching_registered_cancel_file_in(&dir, pid, name)
}

fn matching_registered_cancel_file_in(dir: &Path, pid: u32, name: &str) -> Option<PathBuf> {
    let canon_dir = std::fs::canonicalize(dir).ok()?;
    let entries = std::fs::read_dir(&canon_dir).ok()?;
    let os_name = process_name(pid);
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<ActiveJobFile>(&bytes) else {
            continue;
        };
        if record.pid != pid {
            continue;
        }
        let job_name = clip(&record.job);
        let name_matches = job_name == name || os_name.as_deref() == Some(name);
        if !name_matches {
            continue;
        }
        let cancel_str = record.cancel_file?;
        let cancel_path = PathBuf::from(cancel_str);
        // Safety: only write a cancel file directly inside `active-jobs/`.
        let file_name = cancel_path.file_name()?;
        let parent = cancel_path.parent()?;
        let canon_parent = std::fs::canonicalize(parent).ok()?;
        if canon_parent != canon_dir {
            continue;
        }
        return Some(canon_dir.join(file_name));
    }
    None
}

fn live_pids() -> HashSet<u32> {
    processes().into_iter().map(|row| row.pid).collect()
}

struct Abs {
    pid: u32,
    name: String,
    /// Cumulative CPU time in the same unit as [`machine_cpu`] or, on macOS, nanoseconds.
    cpu: u64,
    memory: u64,
}

fn processes() -> Vec<Abs> {
    #[cfg(target_os = "linux")]
    {
        linux::processes()
    }
    #[cfg(windows)]
    {
        windows::processes()
    }
    #[cfg(target_os = "macos")]
    {
        macos::processes()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Vec::new()
    }
}

fn machine_cpu() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        linux::machine_cpu()
    }
    #[cfg(windows)]
    {
        windows::machine_cpu()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        None
    }
}

fn elapsed_denom(dt: Option<Duration>) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let dt = dt.filter(|dt| dt.as_millis() >= 200)?;
        let nanos = u64::try_from(dt.as_nanos()).unwrap_or(u64::MAX);
        Some(nanos.saturating_mul(macos::ncpu()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = dt;
        None
    }
}

/// Whether `pid` is a running Computer Link program, under any of the names
/// it is installed as.
pub(crate) fn is_computer_link(pid: u32) -> bool {
    process_name(pid).is_some_and(|name| {
        let name = name.to_ascii_lowercase();
        let stem = name.strip_suffix(".exe").unwrap_or(&name);
        matches!(stem, "cl" | "ord") || crate::mcp::is_program(std::path::Path::new(stem))
    })
}

fn process_name(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        linux::process_name(pid)
    }
    #[cfg(windows)]
    {
        windows::process_name(pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos::process_name(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = pid;
        None
    }
}

fn signal(pid: u32) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        unix::signal(pid)
    }
    #[cfg(windows)]
    {
        windows::signal(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = pid;
        bail!("Stopping a process isn't supported on this system.");
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::clip;

    const PF_KTHREAD: u64 = 0x0020_0000;

    pub(super) fn processes() -> Vec<super::Abs> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return out;
        };
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
            else {
                continue;
            };
            if let Some(row) = one(pid) {
                out.push(row);
            }
        }
        out
    }

    fn one(pid: u32) -> Option<super::Abs> {
        if pid <= 1 {
            return None;
        }
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let stat = parse_pid_stat(&text)?;
        if stat.flags & PF_KTHREAD != 0 {
            return None;
        }
        let name = clip(stat.comm);
        if name.is_empty() {
            return None;
        }
        Some(super::Abs {
            pid,
            name,
            cpu: stat.ticks,
            memory: stat.rss_pages.saturating_mul(page_size()),
        })
    }

    pub(super) fn process_name(pid: u32) -> Option<String> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        let name = clip(&text);
        (!name.is_empty()).then_some(name)
    }

    pub(super) fn machine_cpu() -> Option<u64> {
        let text = std::fs::read_to_string("/proc/stat").ok()?;
        let mut fields = text.lines().next()?.split_whitespace();
        if fields.next()? != "cpu" {
            return None;
        }
        let values: Vec<u64> = fields
            .take(8)
            .map(|field| field.parse().ok())
            .collect::<Option<_>>()?;
        Some(values.into_iter().sum())
    }

    fn page_size() -> u64 {
        static PAGES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        *PAGES.get_or_init(|| {
            // SAFETY: sysconf reads a process-wide constant and takes no pointer.
            let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            if n > 0 { n as u64 } else { 4096 }
        })
    }

    struct PidStat<'a> {
        comm: &'a str,
        flags: u64,
        ticks: u64,
        rss_pages: u64,
    }

    /// `comm` sits between the first `(` and last `)` and may contain spaces
    /// and parentheses, so the fields after the last `)` are what the counters
    /// are read from. Reading `comm` here avoids opening `/proc/{pid}/comm`
    /// for every process on the system.
    fn parse_pid_stat(text: &str) -> Option<PidStat<'_>> {
        let open = text.find('(')?;
        let close = text.rfind(')')?;
        if close <= open {
            return None;
        }
        let comm = &text[open + 1..close];
        let mut fields = text[close + 1..].split_whitespace();
        let flags = fields.nth(6)?.parse().ok()?;
        let utime: u64 = fields.nth(4)?.parse().ok()?;
        let stime: u64 = fields.next()?.parse().ok()?;
        let rss_pages = fields.nth(8)?.parse().ok()?;
        Some(PidStat {
            comm,
            flags,
            ticks: utime.saturating_add(stime),
            rss_pages,
        })
    }

    #[cfg(test)]
    pub(super) fn parse_for_test(text: &str) -> Option<(bool, u64, u64)> {
        let stat = parse_pid_stat(text)?;
        Some((stat.flags & PF_KTHREAD != 0, stat.ticks, stat.rss_pages))
    }

    pub(super) fn process_snapshot() -> Vec<super::ProcessInfo> {
        let page = page_size();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if pid <= 1 {
                continue;
            }
            let Ok(stat_text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let Some((comm, ppid, pgid, flags, rss_pages)) = parse_stat_full(&stat_text) else {
                continue;
            };
            if flags & PF_KTHREAD != 0 {
                continue;
            }
            let rss_bytes = rss_pages.saturating_mul(page);
            let lower = comm.to_ascii_lowercase();
            let interesting = rss_bytes >= (16 << 20)
                || lower.starts_with("python")
                || lower.starts_with("blender")
                || lower.starts_with("unreal")
                || lower.starts_with("cargo")
                || lower.starts_with("rustc")
                || lower == "bob";
            let cmdline = if interesting {
                std::fs::read(format!("/proc/{pid}/cmdline"))
                    .ok()
                    .map(|raw| {
                        raw.split(|b| *b == 0)
                            .filter(|s| !s.is_empty())
                            .map(|s| String::from_utf8_lossy(s).into_owned())
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            out.push(super::ProcessInfo {
                pid,
                ppid,
                pgid,
                name: comm,
                rss_bytes,
                cmdline,
            });
        }
        out
    }

    fn parse_stat_full(text: &str) -> Option<(String, u32, u32, u64, u64)> {
        let open = text.find('(')?;
        let close = text.rfind(')')?;
        if close <= open {
            return None;
        }
        let comm = text[open + 1..close].to_owned();
        let rest = text.get(close + 2..)?;
        let mut fields = rest.split_ascii_whitespace();
        let _state = fields.next()?; // 0: state
        let ppid = fields.next()?.parse::<u32>().ok()?; // 1: ppid
        let pgid = fields.next()?.parse::<u32>().ok()?; // 2: pgrp
        let flags = fields.nth(3)?.parse::<u64>().ok()?; // 6: flags
        let rss_pages = fields.nth(14)?.parse::<i64>().ok()?.max(0) as u64; // 21: rss
        Some((comm, ppid, pgid, flags, rss_pages))
    }
}

#[cfg(windows)]
mod windows {
    use std::mem::size_of;

    use anyhow::bail;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        EnumProcesses, GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, GetSystemTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess,
    };

    use super::clip;

    struct Handle(windows_sys::Win32::Foundation::HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the handle came from OpenProcess and has not been closed.
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    pub(super) fn processes() -> Vec<super::Abs> {
        nt_processes().unwrap_or_else(|| pids().into_iter().filter_map(one).collect())
    }

    const SYSTEM_PROCESS_INFORMATION_CLASS: u32 = 5;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SystemProcessInformation {
        next_entry_offset: u32,
        number_of_threads: u32,
        working_set_private_size: i64,
        hard_fault_count: u32,
        number_of_threads_high_watermark: u32,
        cycle_time: u64,
        create_time: i64,
        user_time: i64,
        kernel_time: i64,
        image_name: UnicodeString,
        base_priority: i32,
        unique_process_id: *mut core::ffi::c_void,
        inherited_from_unique_process_id: *mut core::ffi::c_void,
        handle_count: u32,
        session_id: u32,
        unique_process_key: *mut core::ffi::c_void,
        peak_virtual_size: usize,
        virtual_size: usize,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(
            system_information_class: u32,
            system_information: *mut core::ffi::c_void,
            system_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    /// Queries all processes via `NtQuerySystemInformation(SystemProcessInformation)`.
    /// Unlike `OpenProcess`, this works from a standard medium-integrity desktop host
    /// even for elevated or Session 0 jobs (such as SSH-offloaded renders and builds).
    pub(super) fn nt_processes() -> Option<Vec<super::Abs>> {
        let mut buf = vec![0u64; 32 * 1024]; // 256 KiB, 8-byte aligned.
        let mut filled = 0usize;
        for _ in 0..8 {
            let byte_len = u32::try_from(buf.len() * size_of::<u64>()).ok()?;
            let mut needed = 0u32;
            // SAFETY: `buf` is writable for `byte_len` bytes and `needed` lives through the call.
            let status = unsafe {
                NtQuerySystemInformation(
                    SYSTEM_PROCESS_INFORMATION_CLASS,
                    buf.as_mut_ptr().cast(),
                    byte_len,
                    &mut needed,
                )
            };
            if status == STATUS_INFO_LENGTH_MISMATCH {
                let target = (needed as usize).max(byte_len as usize * 2) + 64 * 1024;
                buf.resize(target.div_ceil(size_of::<u64>()), 0);
                continue;
            }
            if status < 0 {
                return None;
            }
            filled = (needed as usize).min(buf.len() * size_of::<u64>());
            if filled == 0 {
                filled = buf.len() * size_of::<u64>();
            }
            break;
        }
        if filled < size_of::<SystemProcessInformation>() {
            return None;
        }

        let base = buf.as_ptr().cast::<u8>();
        let base_addr = base as usize;
        let end_addr = base_addr.checked_add(buf.len() * size_of::<u64>())?;
        let mut out = Vec::new();
        let mut offset = 0usize;
        while offset + size_of::<SystemProcessInformation>() <= filled {
            // SAFETY: `offset` is bounded by `filled` and `read_unaligned` handles any alignment.
            let entry = unsafe {
                base.add(offset)
                    .cast::<SystemProcessInformation>()
                    .read_unaligned()
            };
            let pid = u32::try_from(entry.unique_process_id as usize).unwrap_or(0);
            if pid > 4 && !entry.image_name.buffer.is_null() && entry.image_name.length >= 2 {
                let ptr = entry.image_name.buffer as usize;
                let str_bytes = (entry.image_name.length as usize) & !1;
                if ptr >= base_addr
                    && ptr.checked_add(str_bytes).is_some_and(|e| e <= end_addr)
                    && (ptr & 1) == 0
                {
                    // SAFETY: `ptr..ptr+str_bytes` lies inside `buf` and is 2-byte aligned.
                    let slice = unsafe {
                        core::slice::from_raw_parts(entry.image_name.buffer, str_bytes / 2)
                    };
                    let raw = String::from_utf16_lossy(slice);
                    if let Some(name) = format_image_name(&raw) {
                        let cpu = u64::try_from(entry.kernel_time)
                            .unwrap_or(0)
                            .saturating_add(u64::try_from(entry.user_time).unwrap_or(0));
                        out.push(super::Abs {
                            pid,
                            name,
                            cpu,
                            memory: entry.working_set_size as u64,
                        });
                    }
                }
            }
            if entry.next_entry_offset == 0 {
                break;
            }
            let Some(next) = offset.checked_add(entry.next_entry_offset as usize) else {
                break;
            };
            if next <= offset {
                break;
            }
            offset = next;
        }
        Some(out)
    }

    pub(super) fn process_snapshot() -> Vec<super::ProcessInfo> {
        let mut buf = vec![0u64; 32 * 1024];
        let mut filled = 0usize;
        for _ in 0..8 {
            let Some(byte_len) = u32::try_from(buf.len() * size_of::<u64>()).ok() else {
                return Vec::new();
            };
            let mut needed = 0u32;
            // SAFETY: `buf` is writable for `byte_len` bytes and `needed` lives through the call.
            let status = unsafe {
                NtQuerySystemInformation(
                    SYSTEM_PROCESS_INFORMATION_CLASS,
                    buf.as_mut_ptr().cast(),
                    byte_len,
                    &mut needed,
                )
            };
            if status == STATUS_INFO_LENGTH_MISMATCH {
                let target = (needed as usize).max(byte_len as usize * 2) + 64 * 1024;
                buf.resize(target.div_ceil(size_of::<u64>()), 0);
                continue;
            }
            if status < 0 {
                return Vec::new();
            }
            filled = (needed as usize).min(buf.len() * size_of::<u64>());
            if filled == 0 {
                filled = buf.len() * size_of::<u64>();
            }
            break;
        }
        if filled < size_of::<SystemProcessInformation>() {
            return Vec::new();
        }
        let base = buf.as_ptr().cast::<u8>();
        let base_addr = base as usize;
        let Some(end_addr) = base_addr.checked_add(buf.len() * size_of::<u64>()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut offset = 0usize;
        while offset + size_of::<SystemProcessInformation>() <= filled {
            // SAFETY: `offset` is bounded by `filled` and `read_unaligned` handles any alignment.
            let entry = unsafe {
                base.add(offset)
                    .cast::<SystemProcessInformation>()
                    .read_unaligned()
            };
            let pid = u32::try_from(entry.unique_process_id as usize).unwrap_or(0);
            let ppid = u32::try_from(entry.inherited_from_unique_process_id as usize).unwrap_or(0);
            if pid > 4 && !entry.image_name.buffer.is_null() && entry.image_name.length >= 2 {
                let ptr = entry.image_name.buffer as usize;
                let str_bytes = (entry.image_name.length as usize) & !1;
                if ptr >= base_addr
                    && ptr.checked_add(str_bytes).is_some_and(|e| e <= end_addr)
                    && (ptr & 1) == 0
                {
                    // SAFETY: `ptr..ptr+str_bytes` lies inside `buf` and is 2-byte aligned.
                    let slice = unsafe {
                        core::slice::from_raw_parts(entry.image_name.buffer, str_bytes / 2)
                    };
                    let raw = String::from_utf16_lossy(slice);
                    if let Some(name) = format_image_name(&raw) {
                        out.push(super::ProcessInfo {
                            pid,
                            ppid,
                            pgid: 0,
                            cmdline: name.clone(),
                            name,
                            rss_bytes: entry.working_set_size as u64,
                        });
                    }
                }
            }
            if entry.next_entry_offset == 0 {
                break;
            }
            let Some(next) = offset.checked_add(entry.next_entry_offset as usize) else {
                break;
            };
            if next <= offset {
                break;
            }
            offset = next;
        }
        out
    }

    fn one(pid: u32) -> Option<super::Abs> {
        if pid <= 1 {
            return None;
        }
        // PROCESS_QUERY_LIMITED_INFORMATION is enough for QueryFullProcessImageNameW,
        // GetProcessTimes, and GetProcessMemoryInfo (Vista+), and avoids
        // ERROR_ACCESS_DENIED on elevated or system processes.
        let handle = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
        let name = image_name(handle.0)?;
        let cpu = cpu_ticks(handle.0)?;
        let memory = working_set(handle.0).unwrap_or(0);
        Some(super::Abs {
            pid,
            name,
            cpu,
            memory,
        })
    }

    pub(super) fn process_name(pid: u32) -> Option<String> {
        if let Some(handle) = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)
            && let Some(name) = image_name(handle.0)
        {
            return Some(name);
        }
        nt_processes()?
            .into_iter()
            .find(|row| row.pid == pid)
            .map(|row| row.name)
    }

    pub(super) fn machine_cpu() -> Option<u64> {
        let zero = || FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut idle, mut kernel, mut user) = (zero(), zero(), zero());
        // SAFETY: the three pointers refer to FILETIMEs that live through the call.
        if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
            return None;
        }
        Some(ticks(kernel).saturating_add(ticks(user)))
    }

    pub(super) fn signal(pid: u32) -> anyhow::Result<()> {
        let Some(handle) = open(pid, PROCESS_TERMINATE) else {
            let err = std::io::Error::last_os_error();
            match err.raw_os_error().unwrap_or(0) as u32 {
                ERROR_ACCESS_DENIED => bail!("This computer's account can't stop that process."),
                ERROR_INVALID_PARAMETER => bail!("That process has already exited."),
                _ => bail!("Couldn't stop it: {err}"),
            }
        };
        // SAFETY: `handle` is a live process handle opened with terminate rights.
        let ok = unsafe { TerminateProcess(handle.0, 1) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            bail!("Couldn't stop it: {err}");
        }
        Ok(())
    }

    fn open(pid: u32, access: u32) -> Option<Handle> {
        // SAFETY: OpenProcess borrows no caller memory. A null handle is failure.
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() {
            None
        } else {
            Some(Handle(handle))
        }
    }

    fn pids() -> Vec<u32> {
        let mut buf = vec![0u32; 1024];
        loop {
            let mut needed = 0u32;
            let bytes = (buf.len() * size_of::<u32>()) as u32;
            // SAFETY: `buf` is writable for `bytes` and `needed` lives through the call.
            let ok = unsafe { EnumProcesses(buf.as_mut_ptr(), bytes, &mut needed) };
            if ok == 0 {
                return Vec::new();
            }
            let count = needed as usize / size_of::<u32>();
            if count < buf.len() {
                buf.truncate(count);
                buf.retain(|pid| *pid > 1);
                return buf;
            }
            buf.resize(buf.len() * 2, 0);
        }
    }

    fn cpu_ticks(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<u64> {
        let zero = || FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero(), zero(), zero(), zero());
        // SAFETY: the four pointers refer to FILETIMEs that live through the call.
        if unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }
            == 0
        {
            return None;
        }
        Some(ticks(kernel).saturating_add(ticks(user)))
    }

    fn ticks(time: FILETIME) -> u64 {
        (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
    }

    fn working_set(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<u64> {
        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..PROCESS_MEMORY_COUNTERS::default()
        };
        // SAFETY: `counters` is writable and `cb` is its size.
        let ok = unsafe { GetProcessMemoryInfo(handle, &mut counters, counters.cb) };
        (ok != 0).then_some(counters.WorkingSetSize as u64)
    }

    fn image_name(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<String> {
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` holds `len` wide characters and `len` is updated in place.
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
        if ok == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        format_image_name(&path)
    }

    fn format_image_name(path: &str) -> Option<String> {
        let base = path.rsplit(['\\', '/']).next().unwrap_or(path);
        let (stem, ext) = base.rsplit_once('.').unwrap_or((base, ""));
        let stem = if ext.eq_ignore_ascii_case("exe") {
            stem
        } else {
            base
        };
        let name = clip(stem);
        (!name.is_empty()).then_some(name)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::sync::OnceLock;

    use super::clip;

    const PROC_ALL_PIDS: u32 = 1;
    const PROC_PIDTASKINFO: i32 = 4;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    #[allow(dead_code)]
    struct TaskInfo {
        virtual_size: u64,
        resident_size: u64,
        total_user: u64,
        total_system: u64,
        threads_user: u64,
        threads_system: u64,
        policy: i32,
        faults: i32,
        pageins: i32,
        cow_faults: i32,
        messages_sent: i32,
        messages_received: i32,
        syscalls_mach: i32,
        syscalls_unix: i32,
        csw: i32,
        threadnum: i32,
        numrunning: i32,
        priority: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
        fn proc_listpids(
            kind: u32,
            typeinfo: u32,
            buffer: *mut std::ffi::c_void,
            buffersize: i32,
        ) -> i32;
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut TaskInfo,
            buffersize: i32,
        ) -> i32;
        fn proc_name(pid: i32, buffer: *mut u8, buffersize: u32) -> i32;
    }

    fn timebase() -> (u32, u32) {
        static TB: OnceLock<(u32, u32)> = OnceLock::new();
        *TB.get_or_init(|| {
            let mut info = MachTimebaseInfo::default();
            // SAFETY: `info` is writable and lives through the call.
            let rc = unsafe { mach_timebase_info(&mut info) };
            if rc == 0 && info.numer > 0 && info.denom > 0 {
                (info.numer, info.denom)
            } else {
                (1, 1)
            }
        })
    }

    pub(super) fn ncpu() -> u64 {
        static N: OnceLock<u64> = OnceLock::new();
        *N.get_or_init(|| {
            std::thread::available_parallelism()
                .map(|n| n.get() as u64)
                .unwrap_or(1)
                .max(1)
        })
    }

    pub(super) fn processes() -> Vec<super::Abs> {
        pids().into_iter().filter_map(one).collect()
    }

    fn one(pid: u32) -> Option<super::Abs> {
        if pid <= 1 {
            return None;
        }
        let mut info = TaskInfo::default();
        let size = std::mem::size_of::<TaskInfo>() as i32;
        // SAFETY: `info` is writable and `size` is its byte length.
        let got = unsafe { proc_pidinfo(pid as i32, PROC_PIDTASKINFO, 0, &mut info, size) };
        if got < size {
            return None;
        }
        let name = process_name(pid)?;
        let (numer, denom) = timebase();
        let raw_ticks = info.total_user.saturating_add(info.total_system);
        Some(super::Abs {
            pid,
            name,
            cpu: super::mach_ticks_to_nanos(raw_ticks, numer, denom),
            memory: info.resident_size,
        })
    }

    pub(super) fn process_name(pid: u32) -> Option<String> {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is writable for its full length.
        let n = unsafe { proc_name(pid as i32, buf.as_mut_ptr(), buf.len() as u32) };
        if n <= 0 {
            return None;
        }
        let end = buf.iter().position(|&byte| byte == 0).unwrap_or(buf.len());
        let name = clip(&String::from_utf8_lossy(&buf[..end]));
        (!name.is_empty()).then_some(name)
    }

    fn pids() -> Vec<u32> {
        // SAFETY: a null buffer asks for the size only.
        let bytes = unsafe { proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
        if bytes <= 0 {
            return Vec::new();
        }
        let mut buf = vec![0i32; (bytes as usize / 4) + 64];
        let cap = (buf.len() * 4) as i32;
        // SAFETY: `buf` is writable for `cap` bytes.
        let got = unsafe { proc_listpids(PROC_ALL_PIDS, 0, buf.as_mut_ptr().cast(), cap) };
        if got <= 0 {
            return Vec::new();
        }
        let count = (got as usize / 4).min(buf.len());
        buf[..count]
            .iter()
            .filter_map(|pid| u32::try_from(*pid).ok())
            .filter(|pid| *pid > 1)
            .collect()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use anyhow::bail;

    pub(super) fn signal(pid: u32) -> anyhow::Result<()> {
        let Ok(pid) = i32::try_from(pid) else {
            bail!("That process can't be stopped.");
        };
        // SAFETY: kill sends one signal to an existing pid and borrows nothing.
        let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ESRCH) => bail!("That process has already exited."),
            Some(libc::EPERM) => bail!("This computer's account can't stop that process."),
            _ => bail!("Couldn't stop it: {err}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_keeps_busy_processes_and_drops_idle_ones() {
        let rows = vec![
            candidate(1, "idle", Some(0), 1 << 20),
            candidate(2, "hot", Some(400), 2 << 20),
            candidate(3, "fat", None, 40 << 20),
            candidate(4, "warm", Some(50), 1 << 20),
            candidate(5, "", Some(900), 80 << 20),
            candidate(6, "light", Some(3), 1 << 20),
        ];
        let (listed, tenths) = rank(rows, Some(8 << 30));
        assert_eq!(
            listed.iter().map(|row| row.pid).collect::<Vec<_>>(),
            vec![2, 4, 6, 3]
        );
        assert_eq!(tenths, vec![Some(400), Some(50), Some(3), None]);
        assert_eq!(
            listed.iter().map(|row| row.cpu_percent).collect::<Vec<_>>(),
            vec![Some(40), Some(5), Some(0), None]
        );
        assert!(listed.iter().all(|row| !row.own));
    }

    #[test]
    fn rank_stops_at_eight() {
        let rows = (0..20)
            .map(|n| candidate(n, "work", Some(100), 64 << 20))
            .collect();
        let (listed, tenths) = rank(rows, None);
        assert_eq!(listed.len(), 8);
        assert_eq!(tenths.len(), 8);
    }

    #[test]
    fn share_tenths_clamps_and_rounds_at_the_whole_machine() {
        assert_eq!(share_tenths(0, 100), 0);
        assert_eq!(share_tenths(50, 100), 500);
        assert_eq!(share_tenths(500, 100), 1000);
        assert_eq!(share_tenths(1, 0), 0);
        // 0.06% rounds to 0.1% (1 tenth) instead of 0%.
        assert_eq!(share_tenths(6, 10_000), 1);
        assert_eq!(share_tenths(4, 10_000), 0);
        // 0.34% -> 3 tenths (0.3%), 0.36% -> 4 tenths (0.4%).
        assert_eq!(share_tenths(34, 10_000), 3);
        assert_eq!(share_tenths(36, 10_000), 4);
        assert_eq!(format_cpu_tenths(Some(0)), "0.0%");
        assert_eq!(format_cpu_tenths(Some(3)), "0.3%");
        assert_eq!(format_cpu_tenths(Some(142)), "14.2%");
        assert_eq!(format_cpu_tenths(Some(1000)), "100.0%");
        assert_eq!(format_cpu_tenths(None), "–");
    }

    #[test]
    fn mach_ticks_to_nanos_scales_apple_silicon_timebase() {
        // Intel Mac: 1/1 timebase.
        assert_eq!(mach_ticks_to_nanos(1_000_000_000, 1, 1), 1_000_000_000);
        // Apple Silicon: 24 MHz clock -> 125/3 ns per tick.
        // 24_000_000 ticks = exactly 1 second = 1_000_000_000 ns.
        assert_eq!(mach_ticks_to_nanos(24_000_000, 125, 3), 1_000_000_000);
        // 10 cores * 2 seconds at 100% = 480_000_000 ticks -> 20s CPU time -> 100.0%.
        let cpu_ns = mach_ticks_to_nanos(480_000_000, 125, 3);
        let denom_ns = 2_000_000_000u64 * 10;
        assert_eq!(share_tenths(cpu_ns, denom_ns), 1000);
    }

    #[test]
    fn stop_refuses_init_and_this_process() {
        let err = stop(1, "init").unwrap_err().to_string();
        assert!(err.contains("can't be stopped"), "{err}");
        let err = stop(std::process::id(), "computer-link")
            .unwrap_err()
            .to_string();
        assert!(err.contains("can't stop itself"), "{err}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stat_counters_follow_the_last_parenthesis() {
        let text =
            "1234 (chrome (gpu)) S 1 1234 1234 0 -1 4194304 1 0 0 0 50 25 0 0 20 0 5 0 100 200 300";
        let (kernel, ticks, rss) = linux::parse_for_test(text).unwrap();
        assert!(!kernel);
        assert_eq!(ticks, 75);
        assert_eq!(rss, 300);
        let kernel = format!(
            "8 (ksoftirqd/0) S 2 0 0 0 -1 {PF} 0 0 0 0 1 1 0 0 20 0 1 0 1 1 1",
            PF = 0x0020_0000
        );
        let (kernel, _, _) = linux::parse_for_test(&kernel).unwrap();
        assert!(kernel);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_has_a_name_and_resident_memory() {
        let name = process_name(std::process::id()).expect("comm");
        assert!(!name.is_empty());
        let text = std::fs::read_to_string(format!("/proc/{}/stat", std::process::id())).unwrap();
        let (kernel, _, rss) = linux::parse_for_test(&text).unwrap();
        assert!(!kernel);
        assert!(rss > 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stop_signals_a_matching_name_and_refuses_a_stale_one() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id();
        // The kernel lets spawn() return before exec has renamed the child.
        let deadline = Instant::now() + Duration::from_secs(5);
        while process_name(pid).as_deref() != Some("sleep") {
            assert!(Instant::now() < deadline, "sleep never started");
            std::thread::sleep(Duration::from_millis(1));
        }
        let name = "sleep";
        let stale = stop(pid, "not-the-name").unwrap_err().to_string();
        assert!(stale.contains("already exited"), "{stale}");
        assert!(child.try_wait().unwrap().is_none());
        stop(pid, name).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "sleep ignored SIGTERM");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(windows)]
    #[test]
    fn nt_processes_sees_this_process_with_memory_and_name() {
        let rows = windows::nt_processes().expect("NtQuerySystemInformation succeeded");
        let me = rows
            .iter()
            .find(|row| row.pid == std::process::id())
            .expect("current process listed");
        assert!(!me.name.is_empty());
        assert!(me.memory > 0);
        if let Some(expected_name) = process_name(std::process::id()) {
            assert_eq!(
                me.name.to_ascii_lowercase(),
                expected_name.to_ascii_lowercase()
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_second_sample_lists_only_named_processes() {
        let mut tracker = Tracker::default();
        let _ = tracker.sample(Some(8 << 30));
        std::thread::sleep(Duration::from_millis(250));
        let (listed, tenths) = tracker.sample(Some(8 << 30));
        assert!(listed.len() <= LIMIT);
        assert_eq!(listed.len(), tenths.len());
        assert!(listed.iter().all(|row| !row.name.is_empty() && row.pid > 1));
    }

    #[test]
    fn registered_jobs_filters_dead_pids_and_validates_cancel_file() {
        let dir = std::env::temp_dir().join(format!("cl-active-jobs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cancel_inside = dir.join("run1.cancel");
        let cancel_outside = std::env::temp_dir().join("outside.cancel");
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        std::fs::write(
            dir.join("run1.json"),
            serde_json::json!({
                "job": "shrike-packshots",
                "kind": "render",
                "lane": "heavy",
                "pid": 4242,
                "worker_pid": 4241,
                "started_ms": now_ms.saturating_sub(45_000),
                "cancel_file": cancel_inside.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("dead.json"),
            serde_json::json!({
                "job": "stale-job",
                "kind": "compute",
                "lane": "cpu-light",
                "pid": 99999,
                "started_ms": now_ms,
                "cancel_file": cancel_outside.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("escape.json"),
            serde_json::json!({
                "job": "escape-job",
                "kind": "build",
                "lane": "cpu-light",
                "pid": 4343,
                "started_ms": now_ms,
                "cancel_file": cancel_outside.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();

        let live: HashSet<u32> = [4242, 4343].into_iter().collect();
        let jobs = registered_jobs_in(&dir, &live);
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].name, "shrike-packshots");
        assert_eq!(jobs[0].kind, "render");
        assert!(jobs[0].elapsed_secs >= 44);
        assert!(jobs.iter().all(|j| j.name != "stale-job"));

        let cf = matching_registered_cancel_file_in(&dir, 4242, "shrike-packshots").unwrap();
        assert_eq!(cf.file_name().unwrap(), "run1.cancel");
        // Reject cancel_file pointing outside active-jobs/
        assert!(matching_registered_cancel_file_in(&dir, 4343, "escape-job").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn candidate(pid: u32, name: &str, cpu_tenths: Option<u16>, memory: u64) -> Candidate {
        Candidate {
            pid,
            name: name.to_owned(),
            cpu_tenths,
            memory,
            own: false,
        }
    }
}
