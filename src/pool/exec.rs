//! Local + remote task execution and dynamic work-stealing `cl map` engine.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::json;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use super::guard::{self, HeavyLockGuard, JobResources, WaitingGuard, WaitingReservation};
use super::{
    LockMode, PoolConfig, WorkerConfig, current_exe_or_cl, gather_status, hide_window, home_dir,
    local_memory_mib, probe_local_node,
};
use crate::lan::Route;

const DEFAULT_EXCLUDES: &[&str] = &[
    ".git",
    "__pycache__",
    "*.pyc",
    "node_modules",
    ".venv",
    "venv",
    "target",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".DS_Store",
];

const OUTPUT_HEAD_BYTES: usize = 4 * 1024;
const OUTPUT_TAIL_BYTES: usize = 12 * 1024;
const MAX_OUT_FILES: usize = 50;

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub target: String,
    pub via: Route,
    pub job: Option<String>,
    pub sync_in: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    pub excludes: Vec<String>,
    pub sync_delete: bool,
    pub out: Option<PathBuf>,
    pub shared_dir: Option<String>,
    pub cwd: Option<String>,
    pub env: HashMap<String, String>,
    pub lock: LockMode,
    pub gpu_slots: u8,
    pub kind: Option<String>,
    pub py_env: Option<String>,
    pub py_deps: Vec<String>,
    pub wait_secs: u64,
    pub local_min_free_mib: u64,
    pub reserve_ram_mib: Option<u64>,
    pub reserve_vram_mib: Option<u64>,
    pub memory_limit_mib: Option<u64>,
    pub priority: Option<u8>,
    pub owner: Option<String>,
    pub whole_gpu: bool,
    pub keep_remote: bool,
    pub dry_run: bool,
    /// When true (MCP mode), capture child stdout/stderr instead of writing to
    /// this process's stdio stream (which carries JSON-RPC frames).
    pub capture_output: bool,
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunReport {
    pub target: String,
    pub job: String,
    pub run_id: String,
    pub exit_code: i32,
    pub elapsed_s: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stdout_truncated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stderr_truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub out_files: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct MapOptions {
    pub items: Vec<String>,
    pub chunk_size: usize,
    pub split: bool,
    pub room_workers: usize,
    pub gpu_slots: u8,
    pub lock: LockMode,
    pub via: Route,
    pub job: Option<String>,
    pub sync_in: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    pub excludes: Vec<String>,
    pub sync_delete: bool,
    pub out: Option<PathBuf>,
    pub shared_dir: Option<String>,
    pub cwd: Option<String>,
    pub env: HashMap<String, String>,
    pub kind: Option<String>,
    pub py_env: Option<String>,
    pub py_deps: Vec<String>,
    pub retries: u32,
    pub fail_fast: bool,
    pub wait_secs: u64,
    pub local_min_free_mib: u64,
    pub keep_remote: bool,
    pub dry_run: bool,
    pub capture_output: bool,
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChunkFailure {
    pub chunk: usize,
    pub items: Vec<String>,
    pub node: String,
    pub exit_code: i32,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MapReport {
    pub ok: bool,
    pub job: String,
    pub total_items: usize,
    pub total_chunks: usize,
    pub completed_by_node: HashMap<String, usize>,
    pub failed_chunks: usize,
    pub failures: Vec<ChunkFailure>,
    pub elapsed_s: f64,
}

/// Expands items from `--items`, `--items-file`, `--glob`, and `--range`.
pub fn expand_item_list(
    raw_items: &[String],
    items_file: Option<&str>,
    glob_pattern: Option<&str>,
    range_spec: Option<&str>,
) -> Result<Vec<String>> {
    let mut items = Vec::new();
    for raw in raw_items {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                items.push(trimmed.to_owned());
            }
        }
    }
    if let Some(file_arg) = items_file {
        let text = if file_arg == "-" {
            use std::io::Read;
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("could not read items from stdin")?;
            buf
        } else {
            std::fs::read_to_string(file_arg)
                .with_context(|| format!("could not read items file `{file_arg}`"))?
        };
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                items.push(trimmed.to_owned());
            }
        }
    }
    if let Some(pat) = glob_pattern {
        let mut matched = expand_glob(pat)?;
        matched.sort();
        items.extend(matched);
    }
    if let Some(spec) = range_spec {
        items.extend(expand_range(spec)?);
    }
    ensure!(
        !items.is_empty(),
        "supply at least one item via --items, --items-file, --glob, or --range"
    );
    Ok(items)
}

/// Parses `START..END` (inclusive) or `START..END:STEP` (e.g. `1..16` or `0..100:10`).
pub fn expand_range(spec: &str) -> Result<Vec<String>> {
    let (range_part, step_part) = match spec.split_once(':') {
        Some((r, s)) => (r, Some(s)),
        None => (spec, None),
    };
    let (start_s, end_s) = range_part.split_once("..").with_context(|| {
        format!("invalid range `{spec}`: expected START..END or START..END:STEP")
    })?;
    let start: i64 = start_s
        .trim()
        .parse()
        .with_context(|| format!("invalid range start `{start_s}`"))?;
    let end: i64 = end_s
        .trim()
        .parse()
        .with_context(|| format!("invalid range end `{end_s}`"))?;
    let step: i64 = match step_part {
        Some(s) => s
            .trim()
            .parse()
            .with_context(|| format!("invalid range step `{s}`"))?,
        None => 1,
    };
    ensure!(step > 0, "range step must be > 0");
    ensure!(start <= end, "range start ({start}) must be <= end ({end})");
    let count = ((end - start) / step) + 1;
    ensure!(
        count <= 100_000,
        "range too large ({count} items; max 100000)"
    );
    let mut out = Vec::with_capacity(count as usize);
    let mut cur = start;
    while cur <= end {
        out.push(cur.to_string());
        cur += step;
    }
    Ok(out)
}

/// Matches files in a directory with simple `*` and `?` wildcards (e.g. `./frames/*.png`).
pub fn expand_glob(pattern: &str) -> Result<Vec<String>> {
    let path = Path::new(pattern);
    let (dir, file_pat) = match (path.parent(), path.file_name()) {
        (Some(d), Some(name)) => {
            let d = if d.as_os_str().is_empty() {
                Path::new(".")
            } else {
                d
            };
            (d, name.to_string_lossy().into_owned())
        }
        _ => bail!("invalid glob pattern `{pattern}`"),
    };
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| {
        format!(
            "could not read directory `{}` for glob `{pattern}`",
            dir.display()
        )
    })? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if wildcard_match(&file_pat, &name) {
            out.push(entry.path().to_string_lossy().into_owned());
        }
    }
    Ok(out)
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut match_ti) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            match_ti = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub fn expand_chunk_tokens(tmpl: &[String], chunk_idx: usize, chunk: &[String]) -> Vec<String> {
    let first = chunk.first().map(String::as_str).unwrap_or("");
    let stem = Path::new(first)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| first.to_owned());
    let item_val = if chunk.len() == 1 {
        first.to_owned()
    } else {
        chunk.join(",")
    };
    let items_csv = chunk.join(",");
    let items_space = chunk.join(" ");
    let chunk_s = chunk_idx.to_string();
    tmpl.iter()
        .map(|tok| {
            tok.replace("{item}", &item_val)
                .replace("{item_stem}", &stem)
                .replace("{items_csv}", &items_csv)
                .replace("{items_space}", &items_space)
                .replace("{chunk}", &chunk_s)
                .replace("{index}", &chunk_s)
        })
        .collect()
}

pub(super) fn validate_job_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && !name.contains("..")
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric()),
        "invalid --job name `{name}`: use 1-64 characters from [A-Za-z0-9._-]"
    );
    Ok(())
}

pub(super) fn short_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mixed = (nanos as u64) ^ ((std::process::id() as u64).wrapping_mul(0x9e3779b97f4a7c15));
    format!("{:06x}", mixed & 0xff_ffff)
}

fn active_jobs_dir() -> Option<PathBuf> {
    Some(
        home_dir()?
            .join(".local")
            .join("share")
            .join("Alterra")
            .join("active-jobs"),
    )
}

pub(super) struct ActiveJobGuard {
    path: Option<PathBuf>,
}

impl ActiveJobGuard {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn register_managed(
        run_id: &str,
        job: &str,
        kind: &str,
        lane: &str,
        pid: u32,
        pgid: u32,
        cmd: &str,
        res: &JobResources,
        cancel_file: Option<&Path>,
    ) -> Self {
        let Some(dir) = active_jobs_dir() else {
            return Self { path: None };
        };
        if std::fs::create_dir_all(&dir).is_err() {
            return Self { path: None };
        }
        let path = dir.join(format!("{run_id}.json"));
        let started_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let mut payload = json!({
            "run_id": run_id,
            "job": job,
            "owner": res.owner,
            "priority": res.priority,
            "kind": kind,
            "lane": lane,
            "pid": pid,
            "pgid": pgid,
            "worker_pid": std::process::id(),
            "reserved_ram_mib": res.reserve_ram_mib,
            "reserved_vram_mib": res.reserve_vram_mib,
            "memory_limit_mib": res.memory_limit_mib,
            "managed_by_pool": true,
            "whole_gpu": res.whole_gpu,
            "started_ms": started_ms,
            "cmd": cmd.chars().take(200).collect::<String>(),
        });
        if let Some(cf) = cancel_file {
            payload["cancel_file"] = json!(cf.to_string_lossy());
        }
        if std::fs::write(
            &path,
            serde_json::to_vec_pretty(&payload).unwrap_or_default(),
        )
        .is_ok()
        {
            Self { path: Some(path) }
        } else {
            Self { path: None }
        }
    }
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        if let Some(p) = &self.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

pub(super) fn infer_kind(argv: &[String], explicit: Option<&str>) -> String {
    if let Some(k) = explicit {
        return k.to_owned();
    }
    let stem = argv
        .first()
        .and_then(|s| Path::new(s).file_stem())
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match stem.as_str() {
        "blender" | "bob" | "magick" => "render",
        "ffmpeg" | "ffprobe" => "encode",
        "cargo" | "rustc" | "gcc" | "g++" | "clang" | "clang++" | "cmake" | "ninja" | "npm"
        | "pnpm" => "build",
        _ => "compute",
    }
    .to_owned()
}

pub(super) fn bound_output(text: &str) -> (String, bool) {
    let bytes = text.as_bytes();
    if bytes.len() <= OUTPUT_HEAD_BYTES + OUTPUT_TAIL_BYTES {
        return (text.to_owned(), false);
    }
    let mut head_end = OUTPUT_HEAD_BYTES.min(bytes.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = bytes.len().saturating_sub(OUTPUT_TAIL_BYTES);
    while tail_start < bytes.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let omitted = tail_start.saturating_sub(head_end);
    (
        format!(
            "{}\n[… {omitted} bytes omitted …]\n{}",
            &text[..head_end],
            &text[tail_start..]
        ),
        true,
    )
}

pub(super) fn collect_out_files(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, cur: &Path, out: &mut Vec<String>) {
        if out.len() >= MAX_OUT_FILES {
            return;
        }
        let Ok(entries) = std::fs::read_dir(cur) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            if out.len() >= MAX_OUT_FILES {
                return;
            }
            if p.is_dir() {
                walk(base, &p, out);
            } else if let Ok(rel) = p.strip_prefix(base) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = Vec::new();
    if dir.is_dir() {
        walk(dir, dir, &mut out);
    }
    out
}

pub(super) fn shared_name_from_arg(shared_dir: Option<&str>) -> Option<String> {
    shared_dir.map(|s| match s.rsplit_once(':') {
        Some((_, n)) if !Path::new(s).exists() => n.to_owned(),
        _ => Path::new(s)
            .file_name()
            .map(|x| x.to_string_lossy().into_owned())
            .unwrap_or_else(|| "shared".to_owned()),
    })
}

/// Runs a single command on `local`, a specific remote peer, or `auto`.
pub async fn run_single(cfg: &PoolConfig, opts: RunOptions) -> Result<RunReport> {
    ensure!(!opts.command.is_empty(), "supply a command after `--`");
    if let Some(job) = &opts.job {
        validate_job_name(job)?;
    }

    let chosen_worker = pick_target_worker(cfg, &opts).await?;
    let job_id = opts
        .job
        .clone()
        .unwrap_or_else(|| format!("job-{}", short_id()));
    let run_id = format!("{job_id}-{}", short_id());

    if opts.dry_run {
        return Ok(RunReport {
            target: chosen_worker
                .as_ref()
                .map(|w| w.name.clone())
                .unwrap_or_else(|| "local".to_owned()),
            job: job_id,
            run_id,
            exit_code: 0,
            elapsed_s: 0.0,
            stdout: None,
            stderr: None,
            stdout_truncated: false,
            stderr_truncated: false,
            out_files: Vec::new(),
        });
    }

    match chosen_worker {
        None => run_local_task(cfg, &opts, &job_id, &run_id).await,
        Some(worker) => {
            run_remote_task(
                cfg, &worker, &opts, &job_id, &run_id, None, false, false, None,
            )
            .await
        }
    }
}

pub(super) fn is_unreal_job(kind: &str, argv: &[String]) -> bool {
    kind.eq_ignore_ascii_case("unreal")
        || argv.iter().any(|arg| {
            let lower = arg.to_ascii_lowercase();
            lower.contains("unrealeditor")
                || lower.contains("runuat")
                || lower.ends_with(".uproject")
                || lower.ends_with("/ue.sh")
                || lower == "ue.sh"
        })
}

pub(super) fn job_resources_for(
    opts: &RunOptions,
    target_ram_total_mib: Option<u64>,
) -> JobResources {
    let kind = infer_kind(&opts.command, opts.kind.as_deref());
    JobResources::defaults_for(
        &kind,
        &opts.command,
        target_ram_total_mib,
        opts.reserve_ram_mib,
        opts.reserve_vram_mib,
        opts.memory_limit_mib,
        opts.priority,
        opts.owner.as_deref(),
        opts.whole_gpu,
    )
}

/// Evaluates local admission (excluding this job's own waiting reservation),
/// waiting cleanly up to `wait_secs` if the load guard is holding or effective
/// free RAM is insufficient, then acquires `~/.local/share/Alterra/heavy.lock`
/// when `lock != LockMode::None`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn admit_local_job(
    run_id: &str,
    job_id: &str,
    kind: &str,
    argv: &[String],
    lock: LockMode,
    wait_secs: u64,
    local_min_free_mib: u64,
    res: &JobResources,
    cancel_file: Option<&Path>,
) -> Result<Option<HeavyLockGuard>> {
    let is_unreal = is_unreal_job(kind, argv);
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    let _waiting = WaitingGuard::register(&WaitingReservation {
        run_id: run_id.to_owned(),
        job: job_id.to_owned(),
        owner: res.owner.clone(),
        priority: res.priority,
        kind: kind.to_owned(),
        pid: std::process::id(),
        reserved_ram_mib: res.reserve_ram_mib,
        reserved_vram_mib: res.reserve_vram_mib,
        whole_gpu: res.whole_gpu,
        reason: "waiting for local load guard admission".to_owned(),
        queued_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
    });

    let heavy_guard = if lock != LockMode::None {
        let remaining = deadline.saturating_duration_since(Instant::now());
        Some(HeavyLockGuard::acquire(remaining, cancel_file).await?)
    } else {
        None
    };

    loop {
        if cancel_file.is_some_and(Path::exists) {
            bail!("canceled while waiting for local load guard admission");
        }
        let mut snap = tokio::task::spawn_blocking(guard::local_snapshot).await?;
        snap.waiting.retain(|w| w.run_id != run_id);
        let (reserved_ram, unmat_ram, reserved_vram, gpu_excl) =
            guard::compute_reservations(&snap.running, &snap.waiting);
        snap.reserved_ram_mib = reserved_ram;
        snap.reserved_vram_mib = reserved_vram;
        snap.gpu_exclusive_busy = gpu_excl;
        snap.effective_ram_free_mib = snap.ram_free_mib.map(|f| f.saturating_sub(unmat_ram));
        snap.effective_vram_free_mib = snap.vram_free_mib.map(|f| f.saturating_sub(reserved_vram));

        let eff = snap
            .effective_ram_free_mib
            .or(snap.ram_free_mib)
            .unwrap_or(u64::MAX);
        let admission = guard::can_admit(&snap, res, is_unreal).and_then(|()| {
            if eff < local_min_free_mib {
                Err(format!(
                    "local effective free RAM ({eff} MiB) is below --local-min-free-mib ({local_min_free_mib} MiB)"
                ))
            } else {
                Ok(())
            }
        });
        match admission {
            Ok(()) => return Ok(heavy_guard),
            Err(why) => {
                if Instant::now() >= deadline {
                    bail!("local load guard refused `{job_id}`: {why}");
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

pub(super) async fn pick_target_worker(
    cfg: &PoolConfig,
    opts: &RunOptions,
) -> Result<Option<WorkerConfig>> {
    let req = opts.target.trim();
    if req.eq_ignore_ascii_case("local")
        || req.eq_ignore_ascii_case("ubuntu") && cfg!(target_os = "linux")
    {
        return Ok(None);
    }
    if cfg.is_excluded(req) {
        bail!("target `{req}` is excluded in pool config");
    }
    if !req.eq_ignore_ascii_case("auto") {
        let w = cfg
            .find_worker(req)
            .with_context(|| format!("unknown or disabled pool worker `{req}`"))?;
        return Ok(Some(w));
    }

    // Auto selection: evaluate free RAM, reserved RAM/VRAM, whole-GPU
    // exclusivity, and guard hold state across both PCs. Prefer an online
    // remote peer with headroom; spill to local only when local has headroom
    // and is not busy or holding.
    let status = gather_status(cfg).await;
    let kind = infer_kind(&opts.command, opts.kind.as_deref());
    let is_unreal = is_unreal_job(&kind, &opts.command);

    let mut fallback_remote: Option<WorkerConfig> = None;
    let mut best_admitted: Option<(u64, WorkerConfig)> = None;
    for node in &status.remotes {
        if !node.online || node.error.is_some() {
            continue;
        }
        let Some(w) = cfg.find_worker(&node.name) else {
            continue;
        };
        if fallback_remote.is_none() {
            fallback_remote = Some(w.clone());
        }
        let res = job_resources_for(opts, node.ram_total_mib);
        if let Some(gs) = &node.guard
            && guard::can_admit(gs, &res, is_unreal).is_err()
        {
            continue;
        }
        let remote_busy = if res.whole_gpu {
            node.busy || node.queued_jobs > 0
        } else if opts.lock == LockMode::Cpu {
            node.cpu_busy
        } else {
            node.busy || node.queued_jobs > 0
        };
        if !remote_busy {
            let eff_ram = node
                .guard
                .as_ref()
                .and_then(|g| g.effective_ram_free_mib)
                .or(node.ram_free_mib)
                .unwrap_or(0);
            if best_admitted
                .as_ref()
                .is_none_or(|(best_ram, _)| eff_ram > *best_ram)
            {
                best_admitted = Some((eff_ram, w));
            }
        }
    }
    if let Some((_, w)) = best_admitted {
        return Ok(Some(w));
    }

    let local_res = job_resources_for(opts, status.local.ram_total_mib);
    let local_eff_free = status
        .local
        .guard
        .as_ref()
        .and_then(|g| g.effective_ram_free_mib)
        .or(status.local.ram_free_mib)
        .unwrap_or(0);
    let local_admitted = status
        .local
        .guard
        .as_ref()
        .is_none_or(|g| guard::can_admit(g, &local_res, is_unreal).is_ok());
    if !status.local.busy && local_admitted && local_eff_free >= opts.local_min_free_mib {
        return Ok(None);
    }
    if let Some(w) = fallback_remote {
        return Ok(Some(w));
    }
    Ok(None)
}

async fn run_local_task(
    cfg: &PoolConfig,
    opts: &RunOptions,
    job_id: &str,
    run_id: &str,
) -> Result<RunReport> {
    let started = Instant::now();
    let (ram_total_mib, _) = local_memory_mib();
    let kind = infer_kind(&opts.command, opts.kind.as_deref());
    let res = job_resources_for(opts, ram_total_mib);
    let _heavy_lock = admit_local_job(
        run_id,
        job_id,
        &kind,
        &opts.command,
        opts.lock,
        opts.wait_secs,
        opts.local_min_free_mib,
        &res,
        None,
    )
    .await?;

    let work_tmp = tempfile::Builder::new()
        .prefix("cl-pool-local-")
        .tempdir()
        .context("could not create local work directory")?;
    let work_dir = work_tmp.path().to_path_buf();
    let in_dir = work_dir.join("in");
    std::fs::create_dir_all(&in_dir)?;
    let out_dir = match &opts.out {
        Some(p) => {
            std::fs::create_dir_all(p)?;
            p.canonicalize().unwrap_or_else(|_| p.clone())
        }
        None => {
            let p = work_dir.join("out");
            std::fs::create_dir_all(&p)?;
            p
        }
    };

    stage_local_inputs(&opts.sync_in, &opts.files, &in_dir)?;

    let mount_str = cfg
        .mount_local
        .clone()
        .unwrap_or_else(|| work_dir.to_string_lossy().into_owned());
    let shared_str = opts
        .shared_dir
        .as_deref()
        .map(|s| s.split(':').next().unwrap_or(s).to_owned())
        .unwrap_or_else(|| mount_str.clone());
    let python_bin = default_local_python();

    let expand = |s: &str| -> String {
        s.replace("{in}", &in_dir.to_string_lossy())
            .replace("{out}", &out_dir.to_string_lossy())
            .replace("{work}", &work_dir.to_string_lossy())
            .replace("{shared}", &shared_str)
            .replace("{mount}", &mount_str)
            .replace("{python}", &python_bin)
    };

    let mut argv: Vec<String> = opts.command.iter().map(|a| expand(a)).collect();
    if let Some(first) = argv.first_mut()
        && matches!(first.as_str(), "python" | "python3")
    {
        *first = python_bin.clone();
    }
    let cwd = opts
        .cwd
        .as_deref()
        .map(expand)
        .unwrap_or_else(|| work_dir.to_string_lossy().into_owned());

    let (prog, prog_args) = guard::wrap_memory_limited_command(&argv, res.memory_limit_mib, run_id);
    let mut cmd = Command::new(&prog);
    hide_window(&mut cmd);
    cmd.args(&prog_args)
        .current_dir(&cwd)
        .env("RENDER_IN", &in_dir)
        .env("RENDER_OUT", &out_dir)
        .env("RENDER_WORK", &work_dir)
        .env("RENDER_SHARED", &shared_str)
        .env("RENDER_MOUNT", &mount_str)
        .env("CL_POOL_NODE", "local")
        .env("CL_JOB_OWNER", &res.owner)
        .env("MPLBACKEND", "Agg")
        .env("QT_QPA_PLATFORM", "offscreen")
        .env("NO_AT_BRIDGE", "1")
        .stdin(Stdio::null());
    for (k, v) in &opts.env {
        cmd.env(k, expand(v));
    }
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = cmd
        .spawn()
        .with_context(|| format!("could not start local command `{prog}`"))?;
    #[cfg(windows)]
    let _win_job = guard::WindowsMemoryJob::new(res.memory_limit_mib)
        .ok()
        .inspect(|job| {
            let _ = job.assign_child(&child);
        });
    let pid = child.id().unwrap_or(0);
    let _guard = ActiveJobGuard::register_managed(
        run_id,
        job_id,
        &kind,
        "local",
        pid,
        pid,
        &argv.join(" "),
        &res,
        None,
    );
    let status = child.wait_with_output().await?;
    let (stdout, stdout_truncated, stderr, stderr_truncated) = if opts.capture_output {
        let out_raw = String::from_utf8_lossy(&status.stdout);
        let err_raw = String::from_utf8_lossy(&status.stderr);
        let (out_b, out_t) = bound_output(&out_raw);
        let (err_b, err_t) = bound_output(&err_raw);
        (Some(out_b), out_t, Some(err_b), err_t)
    } else {
        if !status.stdout.is_empty() {
            let _ = std::io::Write::write_all(&mut std::io::stdout(), &status.stdout);
        }
        if !status.stderr.is_empty() {
            let _ = std::io::Write::write_all(&mut std::io::stderr(), &status.stderr);
        }
        (None, false, None, false)
    };
    let out_files = if opts.out.is_some() {
        collect_out_files(&out_dir)
    } else {
        Vec::new()
    };

    Ok(RunReport {
        target: "local".to_owned(),
        job: job_id.to_owned(),
        run_id: run_id.to_owned(),
        exit_code: status.status.code().unwrap_or(1),
        elapsed_s: round2(started.elapsed().as_secs_f64()),
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        out_files,
    })
}

pub(super) fn default_local_python() -> String {
    if cfg!(windows) {
        "python".to_owned()
    } else {
        "python3".to_owned()
    }
}

pub(super) fn stage_local_inputs(
    sync_in: &[PathBuf],
    files: &[PathBuf],
    in_dir: &Path,
) -> Result<()> {
    for dir in sync_in {
        let abs = dir
            .canonicalize()
            .with_context(|| format!("--sync-in directory not found: {}", dir.display()))?;
        if sync_in.len() == 1 && files.is_empty() {
            for entry in std::fs::read_dir(&abs)? {
                let entry = entry?;
                link_or_copy(&entry.path(), &in_dir.join(entry.file_name()))?;
            }
        } else if let Some(name) = abs.file_name() {
            link_or_copy(&abs, &in_dir.join(name))?;
        }
    }
    for f in files {
        let abs = f
            .canonicalize()
            .with_context(|| format!("--file not found: {}", f.display()))?;
        if let Some(name) = abs.file_name() {
            link_or_copy(&abs, &in_dir.join(name))?;
        }
    }
    Ok(())
}

fn link_or_copy(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        if std::os::unix::fs::symlink(src, dst).is_ok() {
            return Ok(());
        }
    }
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            link_or_copy(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn stage_remote_inputs(
    cfg: &PoolConfig,
    worker: &WorkerConfig,
    opts: &RunOptions,
    job_id: &str,
) -> Result<()> {
    let cl = current_exe_or_cl();
    let root = &cfg.remote_staging_root;
    let via = opts.via.as_arg();
    let remote_job_rel = format!("{root}/{job_id}");

    // Ensure remote in/out (and _shared when needed) directories exist.
    let mkdir_cmd = if worker.os.eq_ignore_ascii_case("windows") {
        let shared_part = if opts.shared_dir.is_some() {
            format!(
                r#" & (if not exist "%USERPROFILE%\{root}\_shared" mkdir "%USERPROFILE%\{root}\_shared")"#
            )
        } else {
            String::new()
        };
        format!(
            r#"(if not exist "%USERPROFILE%\{root}\{job_id}\in" mkdir "%USERPROFILE%\{root}\{job_id}\in") & (if not exist "%USERPROFILE%\{root}\{job_id}\out" mkdir "%USERPROFILE%\{root}\{job_id}\out"){shared_part} && echo __MKDIR_OK__"#
        )
    } else {
        let shared_part = if opts.shared_dir.is_some() {
            format!(" ~/{root}/_shared")
        } else {
            String::new()
        };
        format!(
            "mkdir -p ~/{remote_job_rel}/in ~/{remote_job_rel}/out{shared_part} && echo __MKDIR_OK__"
        )
    };
    let mut mkdir = Command::new(&cl);
    hide_window(&mut mkdir);
    let status = mkdir
        .args(["run", "--via", via, &worker.device, &mkdir_cmd])
        .stdout(Stdio::null())
        .status()
        .await
        .context("failed to create remote job directories")?;
    ensure!(
        status.success(),
        "failed to prepare remote dirs on {}",
        worker.name
    );

    if let Some(shared) = &opts.shared_dir {
        let (local_s, name_s) = match shared.rsplit_once(':') {
            Some((l, n)) if !Path::new(shared).exists() => (PathBuf::from(l), n.to_owned()),
            _ => {
                let p = PathBuf::from(shared);
                let n = p
                    .file_name()
                    .map(|x| x.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "shared".to_owned());
                (p, n)
            }
        };
        let target_rel = format!("{root}/_shared/{name_s}");
        run_cl_sync_with_options(
            &cl,
            &worker.device,
            &local_s,
            &target_rel,
            via,
            false,
            &opts.excludes,
            false,
        )
        .await?;
    }

    for dir in &opts.sync_in {
        let abs = dir
            .canonicalize()
            .with_context(|| format!("--sync-in directory not found: {}", dir.display()))?;
        let target_rel = if opts.sync_in.len() == 1 && opts.files.is_empty() {
            format!("{remote_job_rel}/in")
        } else {
            let name = abs
                .file_name()
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_else(|| "dir".to_owned());
            format!("{remote_job_rel}/in/{name}")
        };
        run_cl_sync_with_options(
            &cl,
            &worker.device,
            &abs,
            &target_rel,
            via,
            false,
            &opts.excludes,
            opts.sync_delete,
        )
        .await?;
    }

    if !opts.files.is_empty() {
        let mut cmd = Command::new(&cl);
        hide_window(&mut cmd);
        cmd.args(["send", &worker.device]);
        for f in &opts.files {
            cmd.arg(
                f.canonicalize()
                    .with_context(|| format!("--file not found: {}", f.display()))?,
            );
        }
        cmd.args([
            "--to",
            &format!("{remote_job_rel}/in"),
            "--replace",
            "--via",
            via,
        ]);
        let st = cmd.output().await?;
        ensure!(
            st.status.success(),
            "cl send failed for {}: {}",
            worker.name,
            String::from_utf8_lossy(&st.stderr).trim()
        );
    }
    Ok(())
}

pub(super) async fn run_cl_sync(
    cl: &Path,
    device: &str,
    local: &Path,
    remote_rel: &str,
    via: &str,
    pull: bool,
) -> Result<()> {
    run_cl_sync_with_options(cl, device, local, remote_rel, via, pull, &[], false).await
}

#[allow(clippy::too_many_arguments)]
async fn run_cl_sync_with_options(
    cl: &Path,
    device: &str,
    local: &Path,
    remote_rel: &str,
    via: &str,
    pull: bool,
    extra_excludes: &[String],
    delete: bool,
) -> Result<()> {
    let mut cmd = Command::new(cl);
    hide_window(&mut cmd);
    cmd.args([
        "sync",
        device,
        &local.to_string_lossy(),
        remote_rel,
        "--via",
        via,
    ]);
    if pull {
        cmd.arg("--pull");
    } else {
        if delete {
            cmd.arg("--delete");
        }
        for pat in DEFAULT_EXCLUDES {
            cmd.args(["--exclude", pat]);
        }
        for pat in extra_excludes {
            if !pat.trim().is_empty() {
                cmd.args(["--exclude", pat.trim()]);
            }
        }
    }
    let out = cmd.output().await.context("could not start `cl sync`")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!(
            "cl sync {} failed: {}",
            if pull { "pull" } else { "push" },
            err.trim()
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_remote_task(
    cfg: &PoolConfig,
    worker: &WorkerConfig,
    opts: &RunOptions,
    job_id: &str,
    run_id: &str,
    out_subdir: Option<&str>,
    skip_job_lock: bool,
    skip_inputs: bool,
    pull_lock: Option<Arc<Mutex<()>>>,
) -> Result<RunReport> {
    let started = Instant::now();
    let cl = current_exe_or_cl();
    let via = opts.via.as_arg();
    let root = &cfg.remote_staging_root;
    let remote_job_rel = format!("{root}/{job_id}");

    if !skip_inputs {
        stage_remote_inputs(cfg, worker, opts, job_id).await?;
    }

    let shared_name = opts
        .shared_dir
        .as_deref()
        .map(|s| match s.rsplit_once(':') {
            Some((_, n)) if !Path::new(s).exists() => n.to_owned(),
            _ => Path::new(s)
                .file_name()
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_else(|| "shared".to_owned()),
        });

    let (exit_code, stdout, stdout_truncated, stderr, stderr_truncated) = if worker
        .uses_worker_script
    {
        let spec_name = format!("job.{run_id}.json");
        let res = job_resources_for(opts, Some(32_768));
        let effective_gpu_slots = if res.whole_gpu {
            1
        } else {
            opts.gpu_slots.clamp(1, 2)
        };
        let spec = json!({
            "job_name": job_id,
            "run_id": run_id,
            "owner": res.owner,
            "priority": res.priority,
            "kind": infer_kind(&opts.command, opts.kind.as_deref()),
            "argv": opts.command,
            "cwd": opts.cwd.as_deref().unwrap_or("{work}"),
            "env": opts.env,
            "wait_lock": opts.wait_secs,
            "min_free_mib": 4096,
            "min_disk_mib": 1024,
            "reserved_ram_mib": res.reserve_ram_mib,
            "reserved_vram_mib": res.reserve_vram_mib,
            "memory_limit_mib": res.memory_limit_mib,
            "managed_by_pool": true,
            "whole_gpu": res.whole_gpu,
            "lock_mode": opts.lock.as_str(),
            "gpu_slots": effective_gpu_slots,
            "py_env": opts.py_env,
            "py_deps": opts.py_deps,
            "clear_out": true,
            "shared_name": shared_name,
            "out_subdir": out_subdir,
            "skip_job_lock": skip_job_lock,
        });
        let tmp = tempfile::Builder::new().prefix("cl-pool-spec-").tempdir()?;
        let spec_path = tmp.path().join(&spec_name);
        std::fs::write(&spec_path, serde_json::to_vec_pretty(&spec)?)?;
        let mut send_cmd = Command::new(&cl);
        hide_window(&mut send_cmd);
        let send_st = send_cmd
            .args([
                "send",
                &worker.device,
                &spec_path.to_string_lossy(),
                "--to",
                &remote_job_rel,
                "--replace",
                "--via",
                via,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await?;
        ensure!(
            send_st.success(),
            "could not send job spec to {}",
            worker.name
        );

        let exec_cmd = if worker.os.eq_ignore_ascii_case("windows") {
            format!(
                r#"py -3 "%USERPROFILE%\.local\bin\render-worker.py" exec "%USERPROFILE%\{root}\{job_id}\{spec_name}" --run-id "{run_id}""#
            )
        } else {
            format!(
                r#"python3 ~/.local/bin/render-worker.py exec ~/{remote_job_rel}/{spec_name} --run-id "{run_id}""#
            )
        };
        run_cl_remote_command(&cl, via, &worker.device, &exec_cmd, opts.capture_output).await?
    } else {
        // Pure cross-platform fallback for any Linux/macOS Computer Link peer
        // without render-worker.py installed.
        let out_rel = out_subdir
            .map(|s| format!("{remote_job_rel}/{s}"))
            .unwrap_or_else(|| format!("{remote_job_rel}/out"));
        let remote_cmd = build_fallback_unix_command(
            &opts.command,
            root,
            &remote_job_rel,
            &out_rel,
            shared_name.as_deref(),
        );
        run_cl_remote_command(&cl, via, &worker.device, &remote_cmd, opts.capture_output).await?
    };

    let mut out_files = Vec::new();
    if exit_code == 0
        && let Some(out_dir) = &opts.out
    {
        std::fs::create_dir_all(out_dir)?;
        let remote_out_rel = out_subdir
            .map(|s| format!("{remote_job_rel}/{s}"))
            .unwrap_or_else(|| format!("{remote_job_rel}/out"));
        if let Some(lock) = pull_lock {
            let _g = lock.lock().await;
            run_cl_sync(&cl, &worker.device, out_dir, &remote_out_rel, via, true).await?;
        } else {
            run_cl_sync(&cl, &worker.device, out_dir, &remote_out_rel, via, true).await?;
        }
        out_files = collect_out_files(out_dir);
        if let Some(sub) = out_subdir {
            let cleanup = if worker.os.eq_ignore_ascii_case("windows") {
                let win_sub = sub.replace('/', "\\");
                format!(r#"rmdir /s /q "%USERPROFILE%\{root}\{job_id}\{win_sub}" 2>nul & echo OK"#)
            } else {
                format!("rm -rf ~/{remote_job_rel}/{sub}")
            };
            let mut clean_cmd = Command::new(&cl);
            hide_window(&mut clean_cmd);
            let _ = clean_cmd
                .args(["run", "--via", via, &worker.device, &cleanup])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }

    if !skip_inputs && opts.job.is_none() && !opts.keep_remote {
        let cleanup = if worker.os.eq_ignore_ascii_case("windows") {
            format!(r#"rmdir /s /q "%USERPROFILE%\{root}\{job_id}" 2>nul & echo OK"#)
        } else {
            format!("rm -rf ~/{remote_job_rel}")
        };
        let mut clean_cmd = Command::new(&cl);
        hide_window(&mut clean_cmd);
        let _ = clean_cmd
            .args(["run", "--via", via, &worker.device, &cleanup])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    Ok(RunReport {
        target: worker.name.clone(),
        job: job_id.to_owned(),
        run_id: run_id.to_owned(),
        exit_code,
        elapsed_s: round2(started.elapsed().as_secs_f64()),
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        out_files,
    })
}

async fn run_cl_remote_command(
    cl: &Path,
    via: &str,
    device: &str,
    remote_cmd: &str,
    capture_output: bool,
) -> Result<(i32, Option<String>, bool, Option<String>, bool)> {
    let mut cmd = Command::new(cl);
    hide_window(&mut cmd);
    cmd.args(["run", "--via", via, device, remote_cmd]);
    if capture_output {
        let out = cmd.stdin(Stdio::null()).output().await?;
        let out_raw = String::from_utf8_lossy(&out.stdout);
        let err_raw = String::from_utf8_lossy(&out.stderr);
        let (out_b, out_t) = bound_output(&out_raw);
        let (err_b, err_t) = bound_output(&err_raw);
        Ok((
            out.status.code().unwrap_or(1),
            Some(out_b),
            out_t,
            Some(err_b),
            err_t,
        ))
    } else {
        let status = cmd.status().await?;
        Ok((status.code().unwrap_or(1), None, false, None, false))
    }
}

/// Dynamic work-stealing parallel fan-out across remote pool peer(s) and local machine.
pub async fn run_map(cfg: &PoolConfig, opts: MapOptions) -> Result<MapReport> {
    ensure!(!opts.items.is_empty(), "map requires at least one item");
    ensure!(
        !opts.command.is_empty(),
        "supply a command template after `--`"
    );
    if let Some(job) = &opts.job {
        validate_job_name(job)?;
    }

    let chunk_size = opts.chunk_size.max(1);
    let chunks: Vec<(usize, Vec<String>)> = opts
        .items
        .chunks(chunk_size)
        .enumerate()
        .map(|(i, c)| (i, c.to_vec()))
        .collect();
    let total_chunks = chunks.len();
    let job_id = opts
        .job
        .clone()
        .unwrap_or_else(|| format!("map-{}", short_id()));
    let ephemeral = opts.job.is_none();

    if opts.dry_run {
        return Ok(MapReport {
            ok: true,
            job: job_id,
            total_items: opts.items.len(),
            total_chunks,
            completed_by_node: HashMap::new(),
            failed_chunks: 0,
            failures: Vec::new(),
            elapsed_s: 0.0,
        });
    }

    let started = Instant::now();
    let status = gather_status(cfg).await;
    let mut remote_workers: Vec<(WorkerConfig, usize)> = Vec::new();
    for node in &status.remotes {
        if !node.online || node.error.is_some() {
            continue;
        }
        if let Some(w) = cfg.find_worker(&node.name) {
            let slots = if matches!(opts.lock, LockMode::Cpu | LockMode::None) {
                opts.room_workers.max(1).min(total_chunks)
            } else {
                (opts.gpu_slots.clamp(1, 2) as usize).min(total_chunks)
            };
            remote_workers.push((w, slots));
        }
    }

    let local_node = probe_local_node(cfg);
    let mut use_local = opts.split && (total_chunks > 1 || remote_workers.is_empty());
    if use_local && !remote_workers.is_empty() && opts.lock != LockMode::None && local_node.busy {
        eprintln!(
            "[cl map] Skipping local worker (busy / heavy.lock held); remote peers will handle all chunks."
        );
        use_local = false;
    }
    if use_local
        && let Some(free_mib) = local_node.ram_free_mib
        && free_mib < opts.local_min_free_mib
    {
        eprintln!(
            "[cl map] Skipping local worker (free RAM {free_mib} MiB < {} MiB)",
            opts.local_min_free_mib
        );
        use_local = false;
    }
    ensure!(
        !remote_workers.is_empty() || use_local,
        "no eligible workers online for `cl map`"
    );

    // Stage inputs ONCE on each participating remote worker before launching chunks.
    let base_run_opts = RunOptions {
        target: "auto".to_owned(),
        via: opts.via,
        job: Some(job_id.clone()),
        sync_in: opts.sync_in.clone(),
        files: opts.files.clone(),
        excludes: opts.excludes.clone(),
        sync_delete: opts.sync_delete,
        out: opts.out.clone(),
        shared_dir: opts.shared_dir.clone(),
        cwd: opts.cwd.clone(),
        env: opts.env.clone(),
        lock: opts.lock,
        gpu_slots: opts.gpu_slots,
        kind: opts.kind.clone(),
        py_env: opts.py_env.clone(),
        py_deps: opts.py_deps.clone(),
        wait_secs: opts.wait_secs,
        local_min_free_mib: opts.local_min_free_mib,
        reserve_ram_mib: None,
        reserve_vram_mib: None,
        memory_limit_mib: None,
        priority: None,
        owner: None,
        whole_gpu: false,
        keep_remote: true,
        dry_run: false,
        capture_output: opts.capture_output,
        command: opts.command.clone(),
    };
    for (worker, _) in &remote_workers {
        stage_remote_inputs(cfg, worker, &base_run_opts, &job_id).await?;
    }

    let worker_desc: Vec<String> = remote_workers
        .iter()
        .map(|(w, s)| format!("{} x{s}", w.name))
        .chain(use_local.then(|| "local x1".to_owned()))
        .collect();
    eprintln!(
        "[cl map] Dispatching {} item(s) in {total_chunks} chunk(s) [{} | lock={} | job={job_id}]",
        opts.items.len(),
        worker_desc.join(" + "),
        opts.lock.as_str()
    );

    let queue = Arc::new(Mutex::new(VecDeque::from(chunks)));
    let pull_lock = Arc::new(Mutex::new(()));
    let completed = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let failures = Arc::new(Mutex::new(Vec::<ChunkFailure>::new()));
    let abort_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cfg_arc = Arc::new(cfg.clone());
    let base_arc = Arc::new(base_run_opts);
    let mut join_set = JoinSet::new();

    for (worker, slots) in &remote_workers {
        for _ in 0..*slots {
            let w = worker.clone();
            let q = Arc::clone(&queue);
            let pl = Arc::clone(&pull_lock);
            let comp = Arc::clone(&completed);
            let fails = Arc::clone(&failures);
            let abort = Arc::clone(&abort_flag);
            let cfg_c = Arc::clone(&cfg_arc);
            let base_c = Arc::clone(&base_arc);
            let jid = job_id.clone();
            let retries = opts.retries;
            let fail_fast = opts.fail_fast;

            join_set.spawn(async move {
                loop {
                    if abort.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    let next = { q.lock().await.pop_front() };
                    let Some((idx, chunk)) = next else {
                        return;
                    };
                    let mut chunk_opts = (*base_c).clone();
                    chunk_opts.command = expand_chunk_tokens(&base_c.command, idx, &chunk);
                    let mut attempt = 0u32;
                    loop {
                        attempt += 1;
                        let run_id = format!("{jid}-c{idx}-{}", short_id());
                        let out_sub = format!("out_chunks/c{idx}-{}", short_id());
                        let res = run_remote_task(
                            &cfg_c,
                            &w,
                            &chunk_opts,
                            &jid,
                            &run_id,
                            Some(&out_sub),
                            true,
                            true,
                            Some(Arc::clone(&pl)),
                        )
                        .await;
                        match res {
                            Ok(rep) if rep.exit_code == 0 => {
                                *comp.lock().await.entry(w.name.clone()).or_insert(0) += 1;
                                break;
                            }
                            Ok(rep) if attempt > retries => {
                                fails.lock().await.push(ChunkFailure {
                                    chunk: idx,
                                    items: chunk.clone(),
                                    node: w.name.clone(),
                                    exit_code: rep.exit_code,
                                    error: None,
                                });
                                if fail_fast {
                                    abort.store(true, std::sync::atomic::Ordering::Relaxed);
                                }
                                break;
                            }
                            Err(e) if attempt > retries => {
                                fails.lock().await.push(ChunkFailure {
                                    chunk: idx,
                                    items: chunk.clone(),
                                    node: w.name.clone(),
                                    exit_code: 1,
                                    error: Some(format!("{e:#}")),
                                });
                                if fail_fast {
                                    abort.store(true, std::sync::atomic::Ordering::Relaxed);
                                }
                                break;
                            }
                            _ => {
                                tokio::time::sleep(Duration::from_millis(250)).await;
                            }
                        }
                    }
                }
            });
        }
    }

    if use_local {
        let q = Arc::clone(&queue);
        let comp = Arc::clone(&completed);
        let fails = Arc::clone(&failures);
        let abort = Arc::clone(&abort_flag);
        let cfg_c = Arc::clone(&cfg_arc);
        let base_c = Arc::clone(&base_arc);
        let jid = job_id.clone();
        let min_ram = opts.local_min_free_mib;
        let retries = opts.retries;
        let fail_fast = opts.fail_fast;

        join_set.spawn(async move {
            loop {
                if abort.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                if let (_, Some(avail)) = local_memory_mib()
                    && avail < min_ram
                {
                    eprintln!(
                        "[cl map] Local worker pausing (free RAM {avail} MiB < {min_ram} MiB); remote peers finishing remaining chunks."
                    );
                    return;
                }
                let next = { q.lock().await.pop_front() };
                let Some((idx, chunk)) = next else {
                    return;
                };
                let mut chunk_opts = (*base_c).clone();
                chunk_opts.command = expand_chunk_tokens(&base_c.command, idx, &chunk);
                let mut attempt = 0u32;
                loop {
                    attempt += 1;
                    let run_id = format!("{jid}-local-c{idx}-{}", short_id());
                    let res = run_local_task(&cfg_c, &chunk_opts, &jid, &run_id).await;
                    match res {
                        Ok(rep) if rep.exit_code == 0 => {
                            *comp.lock().await.entry("local".to_owned()).or_insert(0) += 1;
                            break;
                        }
                        Ok(rep) if attempt > retries => {
                            fails.lock().await.push(ChunkFailure {
                                chunk: idx,
                                items: chunk.clone(),
                                node: "local".to_owned(),
                                exit_code: rep.exit_code,
                                error: None,
                            });
                            if fail_fast {
                                abort.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                            break;
                        }
                        Err(e) if attempt > retries => {
                            fails.lock().await.push(ChunkFailure {
                                chunk: idx,
                                items: chunk.clone(),
                                node: "local".to_owned(),
                                exit_code: 1,
                                error: Some(format!("{e:#}")),
                            });
                            if fail_fast {
                                abort.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                            break;
                        }
                        _ => {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                    }
                }
            }
        });
    }

    while let Some(res) = join_set.join_next().await {
        if let Err(e) = res {
            failures.lock().await.push(ChunkFailure {
                chunk: 0,
                items: Vec::new(),
                node: "worker".to_owned(),
                exit_code: 1,
                error: Some(format!("worker task panicked: {e}")),
            });
        }
    }

    if ephemeral && !opts.keep_remote {
        let cl = current_exe_or_cl();
        let via = opts.via.as_arg();
        let root = &cfg.remote_staging_root;
        for (worker, _) in &remote_workers {
            let cleanup = if worker.os.eq_ignore_ascii_case("windows") {
                format!(r#"rmdir /s /q "%USERPROFILE%\{root}\{job_id}" 2>nul & echo OK"#)
            } else {
                format!("rm -rf ~/{root}/{job_id}")
            };
            let mut clean_cmd = Command::new(&cl);
            hide_window(&mut clean_cmd);
            let _ = clean_cmd
                .args(["run", "--via", via, &worker.device, &cleanup])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }

    let comp_map = completed.lock().await.clone();
    let fail_vec = failures.lock().await.clone();
    let elapsed_s = round2(started.elapsed().as_secs_f64());
    let ok = fail_vec.is_empty();
    eprintln!(
        "[cl map] Done in {elapsed_s:.1}s: {:?}, failures={}",
        comp_map,
        fail_vec.len()
    );

    Ok(MapReport {
        ok,
        job: job_id,
        total_items: opts.items.len(),
        total_chunks,
        completed_by_node: comp_map,
        failed_chunks: fail_vec.len(),
        failures: fail_vec,
        elapsed_s,
    })
}

fn unix_shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn build_fallback_unix_command(
    command: &[String],
    root: &str,
    remote_job_rel: &str,
    out_rel: &str,
    shared_name: Option<&str>,
) -> String {
    let shared_rel = match shared_name {
        Some(name) => format!("{root}/_shared/{name}"),
        None => format!("{root}/_shared"),
    };
    let joined = command
        .iter()
        .map(|arg| {
            unix_shell_quote(arg)
                .replace("{in}", "'\"$RENDER_IN\"'")
                .replace("{out}", "'\"$RENDER_OUT\"'")
                .replace("{work}", "'\"$RENDER_WORK\"'")
                .replace("{shared}", "'\"$RENDER_SHARED\"'")
                .replace("{mount}", "'\"$RENDER_MOUNT\"'")
                .replace("{python}", "'python3'")
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "RENDER_IN=\"$HOME/{remote_job_rel}/in\" RENDER_OUT=\"$HOME/{out_rel}\" \
         RENDER_WORK=\"$HOME/{remote_job_rel}\" RENDER_SHARED=\"$HOME/{shared_rel}\" \
         RENDER_MOUNT=\"$HOME/{root}/_shared\" && \
         export RENDER_IN RENDER_OUT RENDER_WORK RENDER_SHARED RENDER_MOUNT && \
         mkdir -p \"$RENDER_OUT\" && cd \"$RENDER_WORK\" && {joined}"
    )
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_unix_command_quotes_arguments_and_expands_placeholders() {
        let cmd = build_fallback_unix_command(
            &[
                "{python}".into(),
                "-c".into(),
                "print('hi world')".into(),
                "{in}/my file.txt".into(),
                "{shared}/kit".into(),
            ],
            "cl-renders",
            "cl-renders/job1",
            "cl-renders/job1/out",
            Some("assets"),
        );
        assert!(cmd.contains("RENDER_SHARED=\"$HOME/cl-renders/_shared/assets\""));
        assert!(cmd.contains("'print('\\''hi world'\\'')'"));
        assert!(cmd.contains("'\"$RENDER_IN\"'/my file.txt'"));
        assert!(cmd.contains("'\"$RENDER_SHARED\"'/kit'"));
        assert!(cmd.contains("'python3'"));
    }

    #[test]
    fn expands_numeric_ranges_with_optional_step() {
        assert_eq!(expand_range("1..4").unwrap(), vec!["1", "2", "3", "4"]);
        assert_eq!(expand_range("0..6:2").unwrap(), vec!["0", "2", "4", "6"]);
        assert!(expand_range("5..2").is_err());
        assert!(expand_range("1..5:0").is_err());
    }

    #[test]
    fn expands_chunk_placeholders() {
        let tmpl = vec![
            "python".into(),
            "run.py".into(),
            "{item}".into(),
            "{item_stem}".into(),
            "{items_csv}".into(),
            "{chunk}".into(),
        ];
        let out = expand_chunk_tokens(&tmpl, 2, &["clips/slide.npz".into()]);
        assert_eq!(
            out,
            vec![
                "python",
                "run.py",
                "clips/slide.npz",
                "slide",
                "clips/slide.npz",
                "2"
            ]
        );
    }

    #[test]
    fn wildcard_matching_handles_star_and_question() {
        assert!(wildcard_match("*.png", "frame_001.png"));
        assert!(!wildcard_match("*.png", "frame_001.jpg"));
        assert!(wildcard_match("clip_?.npz", "clip_a.npz"));
        assert!(!wildcard_match("clip_?.npz", "clip_ab.npz"));
    }
}
