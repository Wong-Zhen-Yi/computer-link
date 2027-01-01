//! Optional companion bridge to Render Link (`rl`).
//!
//! Both apps work completely independently: when Render Link is absent, Computer
//! Link runs normally and offers a one-click install in the Render Link tab.
//! When installed, Computer Link communicates with `rl` over its CLI JSON
//! endpoints without sharing code or linking libraries.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde_json::Value;

const REPO_SLUG: &str = "Wong-Zhen-Yi/render-link";
const REPO_URL: &str = "https://github.com/Wong-Zhen-Yi/render-link.git";

/// A detected local Render Link installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub path: PathBuf,
    pub version: String,
}

/// Summary of a computer known to Render Link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputerStatus {
    pub name: String,
    pub node: String,
    pub participation: String,
    pub ram_free_mib: u64,
    pub ram_total_mib: u64,
    pub gpu_name: Option<String>,
    pub vram_free_mib: u64,
    pub vram_total_mib: u64,
    pub running: usize,
    pub waiting: usize,
}

/// A configured Render Link worker that is currently unreachable or disabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnavailableComputer {
    pub name: String,
    pub enabled: bool,
}

/// A currently running or queued job reported by Render Link.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveJob {
    pub run_id: String,
    pub name: String,
    pub target: String,
    pub status: String,
    pub elapsed_s: f64,
    pub note: String,
}

/// Combined status snapshot read from Render Link.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatusSnapshot {
    pub computers: Vec<ComputerStatus>,
    pub unavailable: Vec<UnavailableComputer>,
    pub live_jobs: Vec<LiveJob>,
}

fn bin_name() -> &'static str {
    if cfg!(windows) { "rl.exe" } else { "rl" }
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

fn cache_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(dir) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(dir);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = home_dir() {
            return home.join("Library").join("Caches");
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(dir) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(dir);
        }
        if let Some(home) = home_dir() {
            return home.join(".cache");
        }
    }
    std::env::temp_dir()
}

fn local_bin_dir() -> Option<PathBuf> {
    Some(home_dir()?.join(".local").join("bin"))
}

fn hide_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(crate::CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Locates an installed `rl` binary on disk without running it.
pub fn find_binary() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("RL_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
        let nested = p.join(bin_name());
        if nested.is_file() {
            return Some(nested);
        }
    }
    if let Some(local) = local_bin_dir().map(|d| d.join(bin_name()))
        && local.is_file()
    {
        return Some(local);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(bin_name());
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Checks whether Render Link is installed and returns its path and version.
pub fn detect() -> Option<Installed> {
    let path = find_binary()?;
    let mut cmd = Command::new(&path);
    cmd.arg("--version");
    hide_window(&mut cmd);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    Some(Installed {
        path,
        version: if version.is_empty() {
            "installed".into()
        } else {
            version
        },
    })
}

fn run_rl(bin: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    hide_window(&mut cmd);
    let out = cmd
        .output()
        .with_context(|| format!("could not run {}", bin.display()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let detail = if !err.is_empty() { err } else { stdout };
        bail!(
            "rl {} failed: {}",
            args.join(" "),
            if detail.is_empty() {
                out.status.to_string()
            } else {
                detail
            }
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Queries Render Link for its computers and live jobs via `rl --json`.
pub fn query_status(bin: &Path) -> Result<StatusSnapshot> {
    let devices_raw = run_rl(bin, &["devices", "--json"])?;
    let jobs_raw = run_rl(bin, &["jobs", "--live", "--json"])?;
    let (computers, unavailable) = parse_devices_json(&devices_raw)?;
    let live_jobs = parse_jobs_json(&jobs_raw)?;
    Ok(StatusSnapshot {
        computers,
        unavailable,
        live_jobs,
    })
}

pub(crate) fn parse_devices_json(
    raw: &str,
) -> Result<(Vec<ComputerStatus>, Vec<UnavailableComputer>)> {
    let v: Value = serde_json::from_str(raw).context("invalid JSON from `rl devices --json`")?;
    let mut computers = Vec::new();
    if let Some(arr) = v.get("computers").and_then(Value::as_array) {
        for item in arr {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let status = item.get("status").unwrap_or(&Value::Null);
            let node = status
                .get("node")
                .and_then(Value::as_str)
                .unwrap_or(&name)
                .to_owned();
            let participation = status
                .pointer("/limits/participation")
                .and_then(Value::as_str)
                .unwrap_or("all")
                .to_owned();
            let readings = status.get("readings").unwrap_or(&Value::Null);
            let ram_free_mib = readings
                .get("ram_free")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let ram_total_mib = readings
                .get("ram_total")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let gpu = readings.get("gpu").filter(|g| !g.is_null());
            let gpu_name = gpu
                .and_then(|g| g.get("name"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let vram_free_mib = gpu
                .and_then(|g| g.get("vram_free"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let vram_total_mib = gpu
                .and_then(|g| g.get("vram_total"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let running = status
                .get("running")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let waiting = status
                .get("waiting")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            computers.push(ComputerStatus {
                name,
                node,
                participation,
                ram_free_mib,
                ram_total_mib,
                gpu_name,
                vram_free_mib,
                vram_total_mib,
                running,
                waiting,
            });
        }
    }
    let mut unavailable = Vec::new();
    if let Some(arr) = v.get("unavailable").and_then(Value::as_array) {
        for item in arr {
            if let Some(name) = item.get("name").and_then(Value::as_str) {
                unavailable.push(UnavailableComputer {
                    name: name.to_owned(),
                    enabled: item.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                });
            }
        }
    }
    Ok((computers, unavailable))
}

pub(crate) fn parse_jobs_json(raw: &str) -> Result<Vec<LiveJob>> {
    let v: Value =
        serde_json::from_str(raw).context("invalid JSON from `rl jobs --live --json`")?;
    let mut jobs = Vec::new();
    if let Some(arr) = v.as_array() {
        for item in arr {
            let run_id = item
                .get("run_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let name = item
                .get("job")
                .and_then(Value::as_str)
                .unwrap_or("job")
                .to_owned();
            let target = item
                .get("target")
                .and_then(Value::as_str)
                .unwrap_or("local")
                .to_owned();
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("running")
                .to_owned();
            let elapsed_s = item.get("elapsed_s").and_then(Value::as_f64).unwrap_or(0.0);
            let note = item
                .get("note")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    item.get("progress_text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default()
                .to_owned();
            jobs.push(LiveJob {
                run_id,
                name,
                target,
                status,
                elapsed_s,
                note,
            });
        }
    }
    Ok(jobs)
}

/// Launches Render Link's desktop window, optionally focused on `screen`
/// (e.g. `"Computers"`, `"Jobs"`, `"New job"`, `"Settings"`).
pub fn open_gui(bin: &Path, screen: Option<&str>) -> Result<()> {
    let mut cmd = Command::new(bin);
    cmd.arg("gui")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(s) = screen {
        cmd.env("RL_SCREEN", s);
    }
    hide_window(&mut cmd);
    cmd.spawn()
        .with_context(|| format!("could not launch {}", bin.display()))?;
    Ok(())
}

/// Cancels a Render Link job by its `run_id`.
pub fn cancel_job(bin: &Path, run_id: &str) -> Result<()> {
    let _ = run_rl(bin, &["cancel", run_id])?;
    Ok(())
}

/// Changes whether a computer takes Render Link jobs (`"on"`, `"simple"`, or `"off"`).
pub fn set_participation(bin: &Path, device: Option<&str>, mode: &str) -> Result<()> {
    match device {
        Some(name) if !name.is_empty() && name != "local" => {
            let _ = run_rl(bin, &["participation", mode, "--on", name])?;
        }
        _ => {
            let _ = run_rl(bin, &["participation", mode])?;
        }
    }
    Ok(())
}

/// One-click install of Render Link on Linux, macOS, or Windows.
///
/// 1. Tries downloading a prebuilt GitHub release asset if one is published.
/// 2. Otherwise locates a sibling `render-link` checkout (or clones the repo
///    into Computer Link's cache directory) and runs its platform installer.
pub fn install(on_progress: impl Fn(&str)) -> Result<Installed> {
    if let Some(existing) = detect() {
        return Ok(existing);
    }

    on_progress("Checking for a prebuilt Render Link release…");
    if let Ok(Some(installed)) = try_install_from_release(&on_progress) {
        return Ok(installed);
    }

    let source_dir = match find_local_checkout() {
        Some(dir) => {
            on_progress(&format!("Found local checkout at {}…", dir.display()));
            dir
        }
        None => {
            let cache_dir = cache_dir().join("computer-link").join("render-link-src");
            if cache_dir.join("Cargo.toml").is_file() {
                on_progress("Updating cached Render Link source…");
                let mut pull = Command::new("git");
                pull.args(["-C", &cache_dir.to_string_lossy(), "pull", "--ff-only"]);
                hide_window(&mut pull);
                let _ = pull.output();
            } else {
                if let Some(parent) = cache_dir.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                on_progress("Cloning Render Link repository…");
                clone_repo(&cache_dir)?;
            }
            cache_dir
        }
    };

    on_progress("Building and installing Render Link (this may take a minute)…");
    run_platform_installer(&source_dir)?;

    on_progress("Verifying installation…");
    detect().context("Render Link finished installing, but `rl` was not found in ~/.local/bin")
}

fn find_local_checkout() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("..").join("render-link"));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for ancestor in dir.ancestors().take(5) {
            candidates.push(ancestor.join("render-link"));
        }
    }
    if let Some(home) = home_dir() {
        candidates.push(home.join("Documents").join("GitHub").join("render-link"));
        candidates.push(home.join("render-link"));
        candidates.push(home.join("src").join("render-link"));
    }
    candidates
        .into_iter()
        .find(|p| p.join("Cargo.toml").is_file() && p.join("scripts").is_dir())
}

fn clone_repo(dest: &Path) -> Result<()> {
    // Prefer `gh repo clone` when available (handles private repos automatically).
    let mut gh = Command::new("gh");
    gh.args(["repo", "clone", REPO_SLUG, &dest.to_string_lossy()]);
    hide_window(&mut gh);
    if let Ok(out) = gh.output()
        && out.status.success()
    {
        return Ok(());
    }

    let mut git = Command::new("git");
    git.args(["clone", "--depth", "1", REPO_URL, &dest.to_string_lossy()]);
    hide_window(&mut git);
    let out = git
        .output()
        .context("could not run `git` to clone Render Link")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        bail!(
            "could not clone Render Link (install `gh` and run `gh auth login` if the repo is private): {err}"
        );
    }
    Ok(())
}

fn try_install_from_release(on_progress: &impl Fn(&str)) -> Result<Option<Installed>> {
    let target = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let asset_name = if cfg!(windows) {
        format!("rl-{target}.exe")
    } else {
        format!("rl-{target}")
    };

    let mut cmd = Command::new("gh");
    cmd.args([
        "api",
        "--hostname",
        "github.com",
        "-H",
        "Accept: application/vnd.github+json",
        &format!("repos/{REPO_SLUG}/releases/latest"),
    ]);
    cmd.env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1");
    hide_window(&mut cmd);
    let out = match cmd.output() {
        Ok(o) if o.status.success() => o,
        _ => return Ok(None),
    };

    let release: Value = serde_json::from_slice(&out.stdout)?;
    let asset_id = release
        .get("assets")
        .and_then(Value::as_array)
        .and_then(|assets| {
            assets.iter().find_map(|a| {
                (a.get("name").and_then(Value::as_str) == Some(asset_name.as_str()))
                    .then(|| a.get("id").and_then(Value::as_u64))
                    .flatten()
            })
        });
    let Some(asset_id) = asset_id else {
        return Ok(None);
    };

    on_progress(&format!("Downloading {asset_name}…"));
    let mut dl = Command::new("gh");
    dl.args([
        "api",
        "--hostname",
        "github.com",
        "-H",
        "Accept: application/octet-stream",
        &format!("repos/{REPO_SLUG}/releases/assets/{asset_id}"),
    ]);
    dl.env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1");
    hide_window(&mut dl);
    let bytes = dl.output()?.stdout;
    if bytes.is_empty() {
        return Ok(None);
    }

    let bin_dir = local_bin_dir().context("could not find home directory")?;
    std::fs::create_dir_all(&bin_dir)?;
    let dest = bin_dir.join(bin_name());
    let staging = bin_dir.join(format!(".{}.new", bin_name()));
    std::fs::write(&staging, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&staging, &dest)?;

    // Start the guard in the background so Render Link is immediately reachable.
    let mut guard = Command::new(&dest);
    guard
        .arg("guard")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    hide_window(&mut guard);
    let _ = guard.spawn();

    Ok(detect())
}

fn run_platform_installer(source_dir: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let script = source_dir.join("scripts").join("install.ps1");
        let mut cmd = Command::new("powershell");
        cmd.args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &script.to_string_lossy(),
        ])
        .current_dir(source_dir);
        hide_window(&mut cmd);
        let out = cmd
            .output()
            .context("could not run PowerShell to install Render Link")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            bail!(
                "Render Link installer failed: {}",
                if !err.is_empty() { err } else { stdout }
            );
        }
        return Ok(());
    }

    #[cfg(not(windows))]
    {
        let script = source_dir.join("scripts").join("install.sh");
        let mut cmd = Command::new("bash");
        cmd.arg(&script);
        #[cfg(target_os = "linux")]
        {
            cmd.args(["--guard", "--menu"]);
        }
        cmd.current_dir(source_dir);
        let out = cmd
            .output()
            .context("could not run scripts/install.sh to install Render Link")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            bail!(
                "Render Link installer failed: {}",
                if !err.is_empty() { err } else { stdout }
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_devices_json_reads_online_and_unavailable_computers() {
        let sample = r#"{
            "computers": [{
                "name": "local",
                "online": true,
                "status": {
                    "node": "workstation",
                    "limits": { "participation": "all" },
                    "readings": {
                        "ram_free": 24576,
                        "ram_total": 65536,
                        "gpu": { "name": "RTX 4090", "vram_free": 20000, "vram_total": 24576 }
                    },
                    "running": [{}],
                    "waiting": [{}, {}]
                }
            }],
            "unavailable": [{ "name": "room-pc", "enabled": true }]
        }"#;
        let (online, offline) = parse_devices_json(sample).unwrap();
        assert_eq!(online.len(), 1);
        assert_eq!(online[0].name, "local");
        assert_eq!(online[0].node, "workstation");
        assert_eq!(online[0].participation, "all");
        assert_eq!(online[0].ram_free_mib, 24576);
        assert_eq!(online[0].gpu_name.as_deref(), Some("RTX 4090"));
        assert_eq!(online[0].running, 1);
        assert_eq!(online[0].waiting, 2);
        assert_eq!(offline.len(), 1);
        assert_eq!(offline[0].name, "room-pc");
        assert!(offline[0].enabled);
    }

    #[test]
    fn parse_jobs_json_reads_live_jobs() {
        let sample = r#"[{
            "run_id": "abc123",
            "job": "hull.blend",
            "target": "room-pc",
            "status": "running",
            "elapsed_s": 42.5,
            "note": "Frame 2/4"
        }]"#;
        let jobs = parse_jobs_json(sample).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].run_id, "abc123");
        assert_eq!(jobs[0].name, "hull.blend");
        assert_eq!(jobs[0].target, "room-pc");
        assert_eq!(jobs[0].status, "running");
        assert_eq!(jobs[0].note, "Frame 2/4");
    }
}
