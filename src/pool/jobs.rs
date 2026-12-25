//! Detached async pool jobs (`cl pool submit/jobs/logs/wait/cancel` and MCP `pool_*`).
//!
//! Remote workers with `render-worker.py` (e.g. `room-pc`) execute detached jobs
//! inside a Windows Job Object so they survive SSH disconnects and tool timeouts.
//! Local detached jobs run via a hidden `cl pool run-detached <spec.json>` child
//! process, giving identical submit/logs/wait/cancel semantics on Linux, Windows,
//! and macOS.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;

use super::exec::{
    ActiveJobGuard, RunOptions, admit_local_job, bound_output, collect_out_files,
    default_local_python, infer_kind, job_resources_for, pick_target_worker, run_cl_sync,
    shared_name_from_arg, short_id, stage_local_inputs, stage_remote_inputs, validate_job_name,
};
use super::guard::{self, JobResources};
use super::{
    LockMode, PoolConfig, WorkerConfig, current_exe_or_cl, hide_window, home_dir, local_memory_mib,
};
use crate::lan::Route;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitReport {
    pub run_id: String,
    pub job: String,
    pub target: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_job_rel: Option<String>,
    pub upload_s: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub run_id: String,
    pub job: String,
    pub target: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_file: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobsReport {
    pub active: Vec<JobRecord>,
    pub recent: Vec<JobRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogsReport {
    pub run_id: String,
    pub target: String,
    pub lines: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct WaitReport {
    pub run_id: String,
    pub job: String,
    pub target: String,
    pub status: String,
    pub timed_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub out_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_tail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CancelReport {
    pub target: String,
    pub canceled: HashMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalDetachedSpec {
    run_id: String,
    job: String,
    kind: String,
    work_dir: PathBuf,
    in_dir: PathBuf,
    out_dir: PathBuf,
    shared_str: String,
    mount_str: String,
    cwd: Option<String>,
    env: HashMap<String, String>,
    command: Vec<String>,
    min_free_mib: u64,
    #[serde(default = "default_lock_auto")]
    lock: LockMode,
    #[serde(default = "default_wait_secs")]
    wait_secs: u64,
    #[serde(default)]
    resources: Option<JobResources>,
    log_file: PathBuf,
    state_file: PathBuf,
    cancel_file: PathBuf,
}

fn default_lock_auto() -> LockMode {
    LockMode::Auto
}
fn default_wait_secs() -> u64 {
    300
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalRunState {
    run_id: String,
    job: String,
    kind: String,
    status: String,
    worker_pid: u32,
    pid: Option<u32>,
    queued_ms: u64,
    started_ms: Option<u64>,
    finished_ms: Option<u64>,
    exit_code: Option<i32>,
    work_dir: String,
    out_dir: String,
    log_file: String,
    cancel_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn local_runs_root() -> Result<PathBuf> {
    let home = home_dir().context("could not locate user home directory")?;
    Ok(home.join(".cache").join("computer-link").join("pool-runs"))
}

fn local_state_file(run_id: &str) -> Result<PathBuf> {
    Ok(local_runs_root()?.join(format!("{run_id}.json")))
}

fn active_jobs_dir() -> Result<PathBuf> {
    let home = home_dir().context("could not locate user home directory")?;
    Ok(home
        .join(".local")
        .join("share")
        .join("Alterra")
        .join("active-jobs"))
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    crate::settings::atomic_write(path, |file| {
        serde_json::to_writer_pretty(file, value)?;
        Ok(())
    })
}

fn is_local_pid_alive(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: kill with signal 0 only checks process existence.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        const STILL_ACTIVE: u32 = 259;
        // SAFETY: Standard Win32 process-liveness check; handle is closed before returning.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code) != 0;
            CloseHandle(handle);
            ok && code == STILL_ACTIVE
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

fn worker_script_cmd(worker: &WorkerConfig, args: &str) -> String {
    if worker.os.eq_ignore_ascii_case("windows") {
        format!(r#"py -3 "%USERPROFILE%\.local\bin\render-worker.py" {args}"#)
    } else {
        format!("python3 ~/.local/bin/render-worker.py {args}")
    }
}

async fn worker_json_call(worker: &WorkerConfig, via: Route, args: &str) -> Result<Value> {
    let cl = current_exe_or_cl();
    let cmd = worker_script_cmd(worker, args);
    let mut call_cmd = Command::new(&cl);
    hide_window(&mut call_cmd);
    call_cmd
        .args(["run", "--via", via.as_arg(), &worker.device, &cmd])
        .stdin(Stdio::null());
    let output = tokio::time::timeout(Duration::from_secs(30), call_cmd.output())
        .await
        .with_context(|| format!("timed out talking to worker {}", worker.name))?
        .with_context(|| format!("could not run `cl run` for {}", worker.name))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let out = String::from_utf8_lossy(&output.stdout);
        let msg = if !err.trim().is_empty() {
            err.trim().to_owned()
        } else {
            out.trim().to_owned()
        };
        bail!("worker {} failed: {msg}", worker.name);
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let start = raw.find('{').with_context(|| {
        format!(
            "unexpected worker output from {}: {}",
            worker.name,
            raw.trim()
        )
    })?;
    serde_json::from_str(&raw[start..])
        .with_context(|| format!("invalid JSON from worker {}", worker.name))
}

/// Submits a detached async job to `auto`, `local`, or a specific pool peer.
pub async fn submit(cfg: &PoolConfig, opts: RunOptions) -> Result<SubmitReport> {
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

    match chosen_worker {
        Some(worker) if worker.uses_worker_script => {
            submit_remote_worker(cfg, &worker, &opts, &job_id, &run_id).await
        }
        Some(worker) => {
            bail!(
                "detached `pool submit` requires render-worker.py on `{}`; use `pool run` for peers without it",
                worker.name
            );
        }
        None => submit_local(cfg, &opts, &job_id, &run_id),
    }
}

async fn submit_remote_worker(
    cfg: &PoolConfig,
    worker: &WorkerConfig,
    opts: &RunOptions,
    job_id: &str,
    run_id: &str,
) -> Result<SubmitReport> {
    let t0 = Instant::now();
    let cl = current_exe_or_cl();
    let via = opts.via;
    let root = &cfg.remote_staging_root;
    let remote_job_rel = format!("{root}/{job_id}");

    stage_remote_inputs(cfg, worker, opts, job_id).await?;

    let shared_name = shared_name_from_arg(opts.shared_dir.as_deref());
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
    });
    let tmp = tempfile::Builder::new()
        .prefix("cl-pool-submit-")
        .tempdir()?;
    let spec_path = tmp.path().join(&spec_name);
    fs::write(&spec_path, serde_json::to_vec_pretty(&spec)?)?;

    let mut send_cmd = Command::new(&cl);
    hide_window(&mut send_cmd);
    let send_out = send_cmd
        .args([
            "send",
            &worker.device,
            &spec_path.to_string_lossy(),
            "--to",
            &remote_job_rel,
            "--replace",
            "--via",
            via.as_arg(),
        ])
        .stdin(Stdio::null())
        .output()
        .await?;
    ensure!(
        send_out.status.success(),
        "could not send job spec to {}: {}",
        worker.name,
        String::from_utf8_lossy(&send_out.stderr).trim()
    );

    let spec_remote = if worker.os.eq_ignore_ascii_case("windows") {
        format!(r#"%USERPROFILE%\{root}\{job_id}\{spec_name}"#)
    } else {
        format!("~/{remote_job_rel}/{spec_name}")
    };
    let info = worker_json_call(
        worker,
        via,
        &format!(r#"submit "{spec_remote}" --run-id "{run_id}""#),
    )
    .await?;

    Ok(SubmitReport {
        run_id: info
            .get("run_id")
            .and_then(Value::as_str)
            .unwrap_or(run_id)
            .to_owned(),
        job: job_id.to_owned(),
        target: worker.name.clone(),
        status: "queued".to_owned(),
        log_file: info
            .get("log_file")
            .and_then(Value::as_str)
            .map(str::to_owned),
        remote_job_rel: Some(remote_job_rel),
        upload_s: round2(t0.elapsed().as_secs_f64()),
    })
}

fn submit_local(
    cfg: &PoolConfig,
    opts: &RunOptions,
    job_id: &str,
    run_id: &str,
) -> Result<SubmitReport> {
    let t0 = Instant::now();
    let (_, avail_mib) = local_memory_mib();
    if let Some(avail) = avail_mib {
        ensure!(
            avail >= opts.local_min_free_mib,
            "local available RAM ({avail} MiB) is below --local-min-free-mib ({} MiB)",
            opts.local_min_free_mib
        );
    }

    let runs_root = local_runs_root()?;
    let work_dir = runs_root.join(run_id);
    let in_dir = work_dir.join("in");
    fs::create_dir_all(&in_dir)?;
    let out_dir = match &opts.out {
        Some(p) => {
            fs::create_dir_all(p)?;
            p.canonicalize().unwrap_or_else(|_| p.clone())
        }
        None => {
            let p = work_dir.join("out");
            fs::create_dir_all(&p)?;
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
    let log_file = work_dir.join("job.log");
    let state_file = local_state_file(run_id)?;
    let cancel_file = active_jobs_dir()?.join(format!("{run_id}.cancel"));
    let kind = infer_kind(&opts.command, opts.kind.as_deref());

    let (ram_total_mib, _) = local_memory_mib();
    let resources = job_resources_for(opts, ram_total_mib);
    let spec = LocalDetachedSpec {
        run_id: run_id.to_owned(),
        job: job_id.to_owned(),
        kind: kind.clone(),
        work_dir: work_dir.clone(),
        in_dir,
        out_dir: out_dir.clone(),
        shared_str,
        mount_str,
        cwd: opts.cwd.clone(),
        env: opts.env.clone(),
        command: opts.command.clone(),
        min_free_mib: opts.local_min_free_mib,
        lock: opts.lock,
        wait_secs: opts.wait_secs,
        resources: Some(resources),
        log_file: log_file.clone(),
        state_file: state_file.clone(),
        cancel_file: cancel_file.clone(),
    };
    let spec_path = work_dir.join("spec.json");
    write_json_atomic(&spec_path, &spec)?;

    let exe = current_exe_or_cl();
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(["pool", "run-detached"])
        .arg(&spec_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::launcher::detach_hidden(&mut cmd);
    let child = cmd.spawn().with_context(|| {
        format!(
            "could not launch detached pool worker via {}",
            exe.display()
        )
    })?;

    let initial = LocalRunState {
        run_id: run_id.to_owned(),
        job: job_id.to_owned(),
        kind,
        status: "queued".to_owned(),
        worker_pid: child.id(),
        pid: None,
        queued_ms: now_ms(),
        started_ms: None,
        finished_ms: None,
        exit_code: None,
        work_dir: work_dir.to_string_lossy().into_owned(),
        out_dir: out_dir.to_string_lossy().into_owned(),
        log_file: log_file.to_string_lossy().into_owned(),
        cancel_file: cancel_file.to_string_lossy().into_owned(),
        error: None,
    };
    write_json_atomic(&state_file, &initial)?;

    Ok(SubmitReport {
        run_id: run_id.to_owned(),
        job: job_id.to_owned(),
        target: "local".to_owned(),
        status: "queued".to_owned(),
        log_file: Some(log_file.to_string_lossy().into_owned()),
        remote_job_rel: None,
        upload_s: round2(t0.elapsed().as_secs_f64()),
    })
}

/// Executes a detached local job spec (invoked by hidden `cl pool run-detached`).
pub async fn run_detached_spec(spec_path: &Path) -> Result<i32> {
    let text = fs::read_to_string(spec_path)
        .with_context(|| format!("could not read detached spec {}", spec_path.display()))?;
    let spec: LocalDetachedSpec = serde_json::from_str(&text)?;
    let python_bin = default_local_python();
    let expand = |s: &str| -> String {
        s.replace("{in}", &spec.in_dir.to_string_lossy())
            .replace("{out}", &spec.out_dir.to_string_lossy())
            .replace("{work}", &spec.work_dir.to_string_lossy())
            .replace("{shared}", &spec.shared_str)
            .replace("{mount}", &spec.mount_str)
            .replace("{python}", &python_bin)
    };

    let mut argv: Vec<String> = spec.command.iter().map(|a| expand(a)).collect();
    if let Some(first) = argv.first_mut()
        && matches!(first.as_str(), "python" | "python3")
    {
        *first = python_bin.clone();
    }
    let cwd = spec
        .cwd
        .as_deref()
        .map(expand)
        .unwrap_or_else(|| spec.work_dir.to_string_lossy().into_owned());

    let (ram_total_mib, _) = local_memory_mib();
    let res = spec.resources.clone().unwrap_or_else(|| {
        JobResources::defaults_for(
            &spec.kind,
            &argv,
            ram_total_mib,
            None,
            None,
            None,
            None,
            None,
            false,
        )
    });

    let mut state = LocalRunState {
        run_id: spec.run_id.clone(),
        job: spec.job.clone(),
        kind: spec.kind.clone(),
        status: "waiting".to_owned(),
        worker_pid: std::process::id(),
        pid: None,
        queued_ms: now_ms(),
        started_ms: None,
        finished_ms: None,
        exit_code: None,
        work_dir: spec.work_dir.to_string_lossy().into_owned(),
        out_dir: spec.out_dir.to_string_lossy().into_owned(),
        log_file: spec.log_file.to_string_lossy().into_owned(),
        cancel_file: spec.cancel_file.to_string_lossy().into_owned(),
        error: None,
    };
    let _ = write_json_atomic(&spec.state_file, &state);

    let _heavy_lock = match admit_local_job(
        &spec.run_id,
        &spec.job,
        &spec.kind,
        &argv,
        spec.lock,
        spec.wait_secs,
        spec.min_free_mib,
        &res,
        Some(&spec.cancel_file),
    )
    .await
    {
        Ok(lock) => lock,
        Err(e) => {
            let was_canceled = spec.cancel_file.exists();
            let _ = fs::remove_file(&spec.cancel_file);
            state.status = if was_canceled { "canceled" } else { "failed" }.to_owned();
            state.exit_code = Some(if was_canceled { 130 } else { 1 });
            state.finished_ms = Some(now_ms());
            state.error = Some(format!("{e:#}"));
            let _ = write_json_atomic(&spec.state_file, &state);
            return Ok(if was_canceled { 130 } else { 1 });
        }
    };

    state.status = "running".to_owned();
    state.started_ms = Some(now_ms());

    if let Some(parent) = spec.log_file.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut log_fh = File::create(&spec.log_file)?;
    let _ = writeln!(
        log_fh,
        "[cl-pool:local:{}] owner={} priority={} limit={:?}MiB cwd={} cmd={}",
        spec.job,
        res.owner,
        res.priority,
        res.memory_limit_mib,
        cwd,
        argv.join(" ")
    );
    let stdout_fh = log_fh.try_clone()?;
    let stderr_fh = log_fh.try_clone()?;

    let (prog, prog_args) =
        guard::wrap_memory_limited_command(&argv, res.memory_limit_mib, &spec.run_id);
    let mut cmd = Command::new(&prog);
    hide_window(&mut cmd);
    cmd.args(&prog_args)
        .current_dir(&cwd)
        .env("RENDER_IN", &spec.in_dir)
        .env("RENDER_OUT", &spec.out_dir)
        .env("RENDER_WORK", &spec.work_dir)
        .env("RENDER_SHARED", &spec.shared_str)
        .env("RENDER_MOUNT", &spec.mount_str)
        .env("CL_POOL_NODE", "local")
        .env("CL_JOB_OWNER", &res.owner)
        .env("MPLBACKEND", "Agg")
        .env("QT_QPA_PLATFORM", "offscreen")
        .env("NO_AT_BRIDGE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_fh))
        .stderr(Stdio::from(stderr_fh));
    for (k, v) in &spec.env {
        cmd.env(k, expand(v));
    }
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            state.status = "failed".to_owned();
            state.exit_code = Some(1);
            state.finished_ms = Some(now_ms());
            state.error = Some(format!("could not start `{prog}`: {e}"));
            let _ = write_json_atomic(&spec.state_file, &state);
            return Ok(1);
        }
    };
    #[cfg(windows)]
    let _win_job = guard::WindowsMemoryJob::new(res.memory_limit_mib)
        .ok()
        .inspect(|job| {
            let _ = job.assign_child(&child);
        });
    let pid = child.id().unwrap_or(0);
    state.pid = Some(pid);
    let _ = write_json_atomic(&spec.state_file, &state);
    let _guard = ActiveJobGuard::register_managed(
        &spec.run_id,
        &spec.job,
        &spec.kind,
        "local",
        pid,
        pid,
        &argv.join(" "),
        &res,
        Some(&spec.cancel_file),
    );

    let mut canceled = false;
    let exit_code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code().unwrap_or(1);
        }
        if spec.cancel_file.exists() {
            canceled = true;
            #[cfg(unix)]
            if pid > 1 {
                unsafe {
                    libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
                }
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
            break 130;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    let _ = fs::remove_file(&spec.cancel_file);
    state.status = if canceled {
        "canceled"
    } else if exit_code == 0 {
        "done"
    } else {
        "failed"
    }
    .to_owned();
    state.exit_code = Some(exit_code);
    state.finished_ms = Some(now_ms());
    let _ = write_json_atomic(&spec.state_file, &state);
    Ok(exit_code)
}

fn read_local_runs(limit: usize) -> (Vec<JobRecord>, Vec<JobRecord>) {
    let Ok(root) = local_runs_root() else {
        return (Vec::new(), Vec::new());
    };
    let Ok(entries) = fs::read_dir(&root) else {
        return (Vec::new(), Vec::new());
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .map(|p| {
            let mtime = fs::metadata(&p)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (mtime, p)
        })
        .collect();
    files.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut active = Vec::new();
    let mut recent = Vec::new();
    for (_, path) in files.into_iter().take(limit) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut st) = serde_json::from_str::<LocalRunState>(&text) else {
            continue;
        };
        if matches!(st.status.as_str(), "queued" | "running") && !is_local_pid_alive(st.worker_pid)
        {
            st.status = "lost".to_owned();
        }
        let rec = JobRecord {
            run_id: st.run_id,
            job: st.job,
            target: "local".to_owned(),
            status: st.status.clone(),
            kind: Some(st.kind),
            lane: Some("local".to_owned()),
            pid: st.pid,
            exit_code: st.exit_code,
            started_ms: st.started_ms,
            finished_ms: st.finished_ms,
            log_file: Some(st.log_file),
        };
        if matches!(st.status.as_str(), "queued" | "running") {
            active.push(rec.clone());
        }
        recent.push(rec);
    }
    (active, recent)
}

fn parse_remote_job(worker_name: &str, v: &Value, default_status: &str) -> JobRecord {
    JobRecord {
        run_id: v
            .get("run_id")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_owned(),
        job: v
            .get("job")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_owned(),
        target: worker_name.to_owned(),
        status: v
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or(default_status)
            .to_owned(),
        kind: v.get("kind").and_then(Value::as_str).map(str::to_owned),
        lane: v.get("lane").and_then(Value::as_str).map(str::to_owned),
        pid: v.get("pid").and_then(Value::as_u64).map(|p| p as u32),
        exit_code: v.get("exit_code").and_then(Value::as_i64).map(|c| c as i32),
        started_ms: v.get("started_ms").and_then(Value::as_u64),
        finished_ms: v.get("finished_ms").and_then(Value::as_u64),
        log_file: v.get("log_file").and_then(Value::as_str).map(str::to_owned),
    }
}

/// Lists active and recent detached pool jobs across local and remote workers.
pub async fn list_jobs(cfg: &PoolConfig, limit: usize) -> Result<JobsReport> {
    let limit = limit.clamp(1, 100);
    let (mut active, mut recent) = read_local_runs(limit);

    for worker in cfg
        .workers
        .iter()
        .filter(|w| w.enabled && w.uses_worker_script && !cfg.is_excluded(&w.name))
    {
        if let Ok(doc) =
            worker_json_call(worker, Route::Auto, &format!("jobs --limit {limit}")).await
        {
            if let Some(arr) = doc.get("active").and_then(Value::as_array) {
                for item in arr {
                    active.push(parse_remote_job(&worker.name, item, "running"));
                }
            }
            if let Some(arr) = doc.get("recent").and_then(Value::as_array) {
                for item in arr {
                    recent.push(parse_remote_job(&worker.name, item, "unknown"));
                }
            }
        }
    }
    recent.sort_by_key(|a| std::cmp::Reverse(a.started_ms));
    recent.truncate(limit);
    Ok(JobsReport { active, recent })
}

fn read_tail_lines(path: &Path, tail: usize) -> Result<(usize, String)> {
    if !path.is_file() {
        return Ok((0, "(no log output yet)".to_owned()));
    }
    let text = fs::read_to_string(path)?;
    let all: Vec<&str> = text.lines().collect();
    let slice = if tail > 0 && all.len() > tail {
        &all[all.len() - tail..]
    } else {
        &all[..]
    };
    let joined = slice.join("\n");
    let (bounded, _) = bound_output(&joined);
    Ok((slice.len(), bounded))
}

/// Fetches log tail for a detached job by `run_id`.
pub async fn job_logs(
    cfg: &PoolConfig,
    run_id: &str,
    target_hint: Option<&str>,
    tail: usize,
) -> Result<LogsReport> {
    if target_hint.is_none_or(|t| t.eq_ignore_ascii_case("local"))
        && let Ok(sf) = local_state_file(run_id)
        && sf.is_file()
    {
        let st: LocalRunState = serde_json::from_str(&fs::read_to_string(&sf)?)?;
        let (lines, text) = read_tail_lines(Path::new(&st.log_file), tail)?;
        return Ok(LogsReport {
            run_id: run_id.to_owned(),
            target: "local".to_owned(),
            lines,
            text,
        });
    }

    let cl = current_exe_or_cl();
    for worker in matching_workers(cfg, target_hint) {
        let cmd = worker_script_cmd(&worker, &format!(r#"logs "{run_id}" --tail {tail}"#));
        let mut log_cmd = Command::new(&cl);
        hide_window(&mut log_cmd);
        log_cmd
            .args(["run", "--via", "auto", &worker.device, &cmd])
            .stdin(Stdio::null());
        let out = tokio::time::timeout(Duration::from_secs(20), log_cmd.output()).await;
        if let Ok(Ok(res)) = out
            && res.status.success()
        {
            let raw = String::from_utf8_lossy(&res.stdout).into_owned();
            let (bounded, _) = bound_output(&raw);
            let lines = bounded.lines().count();
            return Ok(LogsReport {
                run_id: run_id.to_owned(),
                target: worker.name,
                lines,
                text: bounded,
            });
        }
    }
    bail!("unknown run_id `{run_id}` across local and online pool workers");
}

fn matching_workers(cfg: &PoolConfig, hint: Option<&str>) -> Vec<WorkerConfig> {
    cfg.workers
        .iter()
        .filter(|w| w.enabled && w.uses_worker_script && !cfg.is_excluded(&w.name))
        .filter(|w| {
            hint.is_none_or(|h| w.name.eq_ignore_ascii_case(h) || w.device.eq_ignore_ascii_case(h))
        })
        .cloned()
        .collect()
}

/// Waits for a detached job to complete (or returns `timed_out: true` when
/// `timeout_secs` elapses) and optionally pulls `{out}` to `out_dir`.
pub async fn wait_job(
    cfg: &PoolConfig,
    run_id: &str,
    target_hint: Option<&str>,
    out_dir: Option<&Path>,
    via: Route,
    timeout_secs: u64,
    poll_ms: u64,
) -> Result<WaitReport> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let poll = Duration::from_millis(poll_ms.clamp(200, 10_000));

    if target_hint.is_none_or(|t| t.eq_ignore_ascii_case("local"))
        && let Ok(sf) = local_state_file(run_id)
        && sf.is_file()
    {
        loop {
            let mut st: LocalRunState = serde_json::from_str(&fs::read_to_string(&sf)?)?;
            if matches!(st.status.as_str(), "queued" | "running")
                && !is_local_pid_alive(st.worker_pid)
            {
                st.status = "lost".to_owned();
            }
            let finished = matches!(st.status.as_str(), "done" | "failed" | "canceled" | "lost");
            if finished || Instant::now() >= deadline {
                let mut out_files = Vec::new();
                let mut effective_out = None;
                if finished && st.exit_code == Some(0) {
                    let src_out = PathBuf::from(&st.out_dir);
                    if let Some(dest) = out_dir
                        && dest.canonicalize().ok() != src_out.canonicalize().ok()
                    {
                        fs::create_dir_all(dest)?;
                        copy_dir_contents(&src_out, dest)?;
                        out_files = collect_out_files(dest);
                        effective_out = Some(dest.to_string_lossy().into_owned());
                    } else if src_out.is_dir() {
                        out_files = collect_out_files(&src_out);
                        effective_out = Some(st.out_dir.clone());
                    }
                }
                let log_tail = read_tail_lines(Path::new(&st.log_file), 40)
                    .ok()
                    .map(|(_, t)| t);
                return Ok(WaitReport {
                    run_id: run_id.to_owned(),
                    job: st.job,
                    target: "local".to_owned(),
                    status: st.status,
                    timed_out: !finished,
                    exit_code: st.exit_code,
                    out_dir: effective_out,
                    out_files,
                    log_tail,
                });
            }
            tokio::time::sleep(poll).await;
        }
    }

    let workers = matching_workers(cfg, target_hint);
    let mut found_worker = None;
    let mut last_doc = None;
    for w in workers {
        if let Ok(doc) = worker_json_call(&w, via, &format!(r#"job-status "{run_id}""#)).await
            && doc.get("error").is_none()
        {
            found_worker = Some(w);
            last_doc = Some(doc);
            break;
        }
    }
    let Some(worker) = found_worker else {
        bail!("unknown run_id `{run_id}` across local and online pool workers");
    };

    loop {
        let doc = match last_doc.take() {
            Some(d) => d,
            None => worker_json_call(&worker, via, &format!(r#"job-status "{run_id}""#)).await?,
        };
        let status = doc
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let job = doc
            .get("job")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_owned();
        let exit_code = doc
            .get("exit_code")
            .and_then(Value::as_i64)
            .map(|c| c as i32);
        let finished = matches!(status.as_str(), "done" | "failed" | "canceled" | "lost");

        if finished || Instant::now() >= deadline {
            let mut out_files = Vec::new();
            let mut effective_out = None;
            if finished
                && exit_code == Some(0)
                && let Some(dest) = out_dir
            {
                fs::create_dir_all(dest)?;
                let remote_out_rel = format!("{}/{}/out", cfg.remote_staging_root, job);
                let cl = current_exe_or_cl();
                run_cl_sync(
                    &cl,
                    &worker.device,
                    dest,
                    &remote_out_rel,
                    via.as_arg(),
                    true,
                )
                .await?;
                out_files = collect_out_files(dest);
                effective_out = Some(dest.to_string_lossy().into_owned());
            }
            let log_tail = job_logs(cfg, run_id, Some(&worker.name), 40)
                .await
                .ok()
                .map(|l| l.text);
            return Ok(WaitReport {
                run_id: run_id.to_owned(),
                job,
                target: worker.name,
                status,
                timed_out: !finished,
                exit_code,
                out_dir: effective_out,
                out_files,
                log_tail,
            });
        }
        tokio::time::sleep(poll).await;
    }
}

fn copy_dir_contents(src: &Path, dst: &Path) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir_contents(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Cancels a running or queued detached job by `run_id` or `job` name.
pub async fn cancel_job(cfg: &PoolConfig, target_id: &str) -> Result<CancelReport> {
    let mut canceled: HashMap<String, Vec<String>> = HashMap::new();

    // Check local active jobs and local detached runs.
    let mut local_ids = Vec::new();
    if let Ok(dir) = active_jobs_dir()
        && let Ok(entries) = fs::read_dir(&dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let rid = v.get("run_id").and_then(Value::as_str).unwrap_or("");
            let job = v.get("job").and_then(Value::as_str).unwrap_or("");
            if target_id == rid || target_id == job {
                let cf = v
                    .get("cancel_file")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
                    .unwrap_or_else(|| dir.join(format!("{rid}.cancel")));
                if let Some(parent) = cf.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(&cf, b"cancel\n");
                if !rid.is_empty() {
                    local_ids.push(rid.to_owned());
                }
            }
        }
    }
    if !local_ids.is_empty() {
        canceled.insert("local".to_owned(), local_ids);
    }

    for worker in matching_workers(cfg, None) {
        if let Ok(doc) =
            worker_json_call(&worker, Route::Auto, &format!(r#"cancel "{target_id}""#)).await
        {
            let ids: Vec<String> = doc
                .get("canceled")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if !ids.is_empty() {
                canceled.insert(worker.name, ids);
            }
        }
    }

    Ok(CancelReport {
        target: target_id.to_owned(),
        canceled,
    })
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_script_cmd_uses_platform_python_launcher() {
        let win = WorkerConfig {
            name: "room-pc".into(),
            device: "room-pc".into(),
            os: "windows".into(),
            cpu_slots: 2,
            gpu_slots: 1,
            uses_worker_script: true,
            enabled: true,
        };
        assert!(worker_script_cmd(&win, "jobs --limit 5").starts_with("py -3 "));

        let lin = WorkerConfig {
            os: "linux".into(),
            ..win
        };
        assert!(worker_script_cmd(&lin, "jobs --limit 5").starts_with("python3 "));
    }

    #[test]
    fn read_tail_lines_returns_only_requested_tail() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("job.log");
        fs::write(&log, "l1\nl2\nl3\nl4\nl5\n")?;
        let (count, text) = read_tail_lines(&log, 2)?;
        assert_eq!(count, 2);
        assert_eq!(text, "l4\nl5");
        Ok(())
    }
}
