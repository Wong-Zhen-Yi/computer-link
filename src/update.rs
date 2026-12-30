//! Keeps `cl` current with this repository's `main` on GitHub.
//!
//! A plain `cl` in a terminal calls [`on_launch`] before it opens the
//! launcher, and `cl update` calls [`now`]. An update:
//!
//! 1. fetches `origin/main` in the checkout this program was built from
//!    (`COMPUTER_LINK_REPO`, recorded by `build.rs`);
//! 2. builds the new commit in a private worktree, `target/update/src`, with
//!    its own target directory, `target/update/build`. The user's checkout
//!    gets nothing but the fetch, so uncommitted work and a detached HEAD
//!    don't matter, and the installed program is always a pushed commit;
//! 3. replaces the program that is running (and the per-user copy on Linux);
//! 4. runs `cl config` from the new program ([`reconfigure`]), without a
//!    terminal, so per-user setup such as the MCP
//!    registrations follows the new version;
//! 5. starts the new version in its place.
//!
//! An update never stops a session. The launcher and the background host
//! each watch their own program file ([`Program`]) and restart onto a new
//! one once nothing is connected through them.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::config::{Mark, line};

const NAME: &str = "Update";
const REMOTE: &str = "origin";
const DEFAULT_BRANCH: &str = "main";
/// What the default branch was called before. Clones from then still say so.
const OLD_BRANCH: &str = "master";
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
/// Shared by lock waiting, fetching, and Cargo attempts for a remote request.
const REMOTE_BUILD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long setup may take after an update, when no terminal shows it.
const SETUP_TIMEOUT: Duration = Duration::from_secs(60);
/// How long `cl restart` has to close and reopen the launcher before the
/// launcher treats the restart attempt as failed and offers a retry.
const RESTART_HELPER_TIMEOUT: Duration = Duration::from_secs(45);
pub(crate) const REMOTE_REPLY_TIMEOUT: Duration =
    Duration::from_secs(REMOTE_BUILD_TIMEOUT.as_secs() + SETUP_TIMEOUT.as_secs() + 60);
/// Set to a value other than `0` to skip the checks before the launcher opens.
const SKIP_ENV: &str = "COMPUTER_LINK_SKIP_CHECKS";
/// Given to the new version an update starts: the commit it replaced.
const UPDATED_ENV: &str = "COMPUTER_LINK_UPDATED_FROM";
/// Set by [`restart_launcher`] for the launcher it opens: `behind` opens
/// it without taking focus, `minimized` also minimizes it.
pub const QUIET_START_ENV: &str = "COMPUTER_LINK_QUIET_START";
const STATE: &str = "update.json";
const LOCK: &str = "update.lock";
const LOCK_INFO: &str = "update-lock.json";
/// Minimum available RAM required to start an automatic background update
/// build. Chosen from a measured `cargo build --profile release-update --locked`
/// peak on Windows x86_64: 2,355 MiB working set for the single `rustc`
/// compiling `computer_link` (4,954 MiB working set / 5,747 MiB private across
/// the full dependency build tree), leaving ~1.7 GiB of OS/SSH headroom on a
/// no-swap host.
const MIN_BACKGROUND_RAM_MIB: u64 = 4096;
/// Linux `/proc/pressure/memory` 10-second thresholds above which a background
/// update build is postponed.
const MAX_MEMORY_PRESSURE_FULL_AVG10: f32 = 10.0;
const MAX_MEMORY_PRESSURE_SOME_AVG10: f32 = 25.0;
/// Available RAM below which background builds also cap `CARGO_BUILD_JOBS`.
const LOW_RAM_JOB_CAP_THRESHOLD_MIB: u64 = 8192;
/// How long the newest commit must have been the newest before a build nobody
/// asked for. Commits land in bursts, and each build but the last is thrown away.
const SETTLE_SECS: i64 = 30 * 60;
/// How far behind this build may fall while commits keep landing.
const MAX_BEHIND_SECS: i64 = 4 * 60 * 60;
/// Shared heavy-job lock override honored across local tools.
const HEAVY_LOCK_ENV: &str = "ASSET_GALLERY_LOCK";

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// A plain `cl`, about to open the launcher.
    Launch,
    /// `cl update`.
    Now,
    /// "Check for updates" in the open launcher.
    Launcher,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    /// The upstream commit that failed to build, so a plain `cl` doesn't
    /// rebuild it on every launch.
    #[serde(default)]
    failed: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    installed: Option<String>,
    /// The upstream commit whose background build was postponed for resource
    /// or lock reasons, so status views can explain why it is waiting without
    /// treating the commit as failed.
    #[serde(default)]
    postponed: Option<String>,
    #[serde(default)]
    postponed_reason: Option<String>,
}

impl State {
    fn read(dir: &Path) -> Self {
        fs::read(dir.join(STATE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn write(&self, dir: &Path) {
        let written = crate::settings::atomic_write(&dir.join(STATE), |file| {
            serde_json::to_writer(file, self)?;
            Ok(())
        });
        if let Err(e) = written {
            log::warn!("could not save the update state: {e:#}");
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Plan {
    Current,
    /// This build has commits that upstream doesn't.
    Ahead,
    /// Building this upstream commit failed before.
    FailedBefore,
    Build,
}

fn plan(ours: &str, upstream: &str, behind: bool, failed: Option<&str>, mode: Mode) -> Plan {
    if ours == upstream {
        Plan::Current
    } else if !behind {
        Plan::Ahead
    } else if mode == Mode::Launch && failed == Some(upstream) {
        Plan::FailedBefore
    } else {
        Plan::Build
    }
}

pub fn short(commit: &str) -> &str {
    &commit[..commit.len().min(7)]
}

/// The full git commit this build came from, when it knows it.
pub fn commit() -> Option<&'static str> {
    crate::build_info::commit()
}

/// The package version and source revision shown in the CLI and launcher.
pub fn version_label() -> &'static str {
    crate::build_info::version()
}

/// Whether a host reporting `theirs` runs a different build from this one.
/// Unknown on either side counts as different only when the other side
/// knows its commit, so two builds without one don't nag each other.
pub fn differs(theirs: Option<&str>) -> bool {
    match (commit(), theirs) {
        (Some(ours), Some(theirs)) => ours != theirs,
        (None, Some(_)) => true,
        (_, None) => false,
    }
}

/// Whether `COMPUTER_LINK_SKIP_CHECKS` asks to skip the startup checks.
fn skip_requested() -> bool {
    std::env::var_os(SKIP_ENV).is_some_and(|value| !value.is_empty() && value != "0")
}

/// Whether a plain `cl` should run interactive setup before the launcher.
///
/// Only the process an install just started does. Per-user files were
/// already refreshed without prompts (`reconfigure`); this pass can still
/// offer system changes. A launch that installed nothing only checks GitHub.
fn setup_after_update(updated_from: Option<&str>) -> bool {
    updated_from.is_some()
}

/// Runs before a plain `cl` opens the launcher: updates Computer Link, then
/// runs interactive setup when this process was started by that update.
/// Returns the new program to start instead of opening the launcher here,
/// after an update was installed.
///
/// Does nothing without a terminal or with `COMPUTER_LINK_SKIP_CHECKS` set. It
/// also runs when a launcher is already open, since `cl` restarts it after.
pub fn on_launch() -> Option<PathBuf> {
    if skip_requested() || !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        return None;
    }
    let updated_from = std::env::var(UPDATED_ENV).ok();
    match &updated_from {
        Some(from) => line(
            Mark::Ready,
            NAME,
            format!(
                "updated from {} to {}",
                short(from),
                short(commit().unwrap_or("an unknown commit"))
            ),
        ),
        None if streaming()
            || !crate::settings::Settings::read().is_ok_and(|settings| settings.auto_update) =>
        {
            return None;
        }
        None => {
            println!(
                "Checking for updates. To skip that, run `cl --skip-checks` \
                 or set {SKIP_ENV}=1."
            );
            match update(Mode::Launch, false) {
                Ok(Some(exe)) => return Some(exe),
                Ok(None) => {}
                Err(e) => {
                    line(Mark::Warning, NAME, format!("{e:#}"));
                    println!("       Opening the version you have.");
                }
            }
        }
    }
    if setup_after_update(updated_from.as_deref()) {
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => {
                let options = crate::config::Options {
                    check_only: false,
                    yes: false,
                    keep_host: false,
                };
                if let Err(e) = runtime.block_on(crate::config::run(options)) {
                    log::warn!("Computer Link setup: {e:#}");
                }
            }
            Err(e) => log::warn!("could not start setup: {e}"),
        }
    }
    None
}

/// `cl update`: updates Computer Link now, without opening the launcher.
/// With `force`, rebuilds and reinstalls the upstream commit even when this
/// build already matches it.
pub fn now(force: bool) -> Result<()> {
    if update(Mode::Now, force)?.is_some() {
        println!("Run `cl` to open the new version.");
    }
    Ok(())
}

/// Starts the program an update installed, with this process's arguments,
/// in place of this one.
pub fn relaunch(exe: &Path) -> Result<()> {
    let mut command = Command::new(exe);
    command
        .args(std::env::args_os().skip(1))
        .env(UPDATED_ENV, commit().unwrap_or_default());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = command.exec();
        Err(e).with_context(|| format!("could not start {}", exe.display()))
    }
    #[cfg(not(unix))]
    {
        let status = command
            .status()
            .with_context(|| format!("could not start {}", exe.display()))?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

/// The git checkout this build came from.
struct Source {
    ours: &'static str,
    repo: PathBuf,
    git: Git,
}

impl Source {
    /// `None` when updates are off for this build and `mode` is
    /// [`Mode::Launch`], which says why and opens the launcher anyway. The
    /// other modes return why as the error.
    fn find(mode: Mode) -> Result<Option<Self>> {
        match Self::locate() {
            Ok(source) => Ok(Some(source)),
            Err(e) if mode == Mode::Launch => {
                line(Mark::Warning, NAME, format!("{e:#}"));
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    fn locate() -> Result<Self> {
        let Some(ours) = commit() else {
            bail!(
                "this build doesn't record its git commit, so it can't update itself. Run \
                 `cargo build --release` in the git clone, then `target/release/computer-link config`"
            );
        };
        let repo_path = crate::build_info::repo();
        let Some(repo) = repo_path
            .map(PathBuf::from)
            .filter(|repo| repo.join(".git").exists() && repo.join("Cargo.toml").is_file())
        else {
            bail!(
                "the git checkout this build came from ({}) is gone, so it can't update \
                 itself. Build Computer Link from a git clone to get updates",
                repo_path.unwrap_or("unknown")
            );
        };
        let git = Git::find(&repo)?;
        Ok(Self { ours, repo, git })
    }

    /// The commit currently recorded at `origin/<default-branch>`, without
    /// touching the network.
    fn local_upstream(&self) -> Result<String> {
        let branch = self.git.default_branch();
        let tracking = format!("{REMOTE}/{branch}");
        self.git.rev_parse(&tracking)
    }

    /// Fetches the default branch. Returns its name on the remote and its
    /// newest commit.
    fn fetch(&self) -> Result<(String, String)> {
        let branch = self.git.fetch_default()?;
        let tracking = format!("{REMOTE}/{branch}");
        let upstream = self.git.rev_parse(&tracking)?;
        Ok((tracking, upstream))
    }

    fn plan(&self, upstream: &str, failed: Option<&str>, mode: Mode) -> Plan {
        plan(
            self.ours,
            upstream,
            self.ours != upstream && self.git.is_ancestor(self.ours, upstream),
            failed,
            mode,
        )
    }

    /// Builds `commit`, remembering in `update.json` whether it failed.
    /// When `force_rebuild`, wipes this package's release artifacts first so
    /// cargo cannot treat an existing binary as fresh.
    fn build(
        &self,
        dir: &Path,
        commit: &str,
        output: &Output,
        deadline: Option<Instant>,
        force_rebuild: bool,
    ) -> Result<PathBuf> {
        let mut state = State::read(dir);
        if state.postponed.take().is_some() | state.postponed_reason.take().is_some() {
            state.write(dir);
        }
        let operation = crate::history::Operation::new("build", short(commit));
        let built = match build(
            &self.git,
            &self.repo,
            commit,
            output,
            deadline,
            force_rebuild,
        ) {
            Ok(built) => built,
            Err(e) => {
                state.failed = Some(commit.to_string());
                state.reason = Some(e.to_string().chars().take(240).collect());
                operation.finish(false);
                state.write(dir);
                return Err(e);
            }
        };
        operation.finish(true);
        if state.failed.take().is_some() {
            state.reason = None;
            state.write(dir);
        }
        Ok(built)
    }

    /// Builds and installs an update while the caller holds the update lock.
    fn build_and_install(
        &self,
        dir: &Path,
        commit: &str,
        output: &Output,
        deadline: Option<Instant>,
        lock: &mut UpdateLock,
    ) -> Result<PathBuf> {
        let targets = targets()?;
        #[cfg(windows)]
        for target in &targets {
            remove_old_copies(target);
        }
        lock.set_stage(format!("building {}", short(commit)));
        let built = self.build(dir, commit, output, deadline, false)?;
        lock.set_stage(format!("installing {}", short(commit)));
        install_all(&built, &targets, dir, commit)?;
        targets
            .into_iter()
            .next()
            .context("cannot find the Computer Link program")
    }
}

/// Linux `/proc/pressure/memory` 10-second stall averages (percent).
#[derive(Debug, Clone, Copy, PartialEq)]
struct MemoryPressure {
    some_avg10: f32,
    full_avg10: f32,
}

#[cfg(any(target_os = "linux", test))]
fn parse_memory_pressure(text: &str) -> Option<MemoryPressure> {
    let mut some = None;
    let mut full = None;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(kind) = parts.next() else {
            continue;
        };
        let avg10 = parts
            .find_map(|token| token.strip_prefix("avg10="))
            .and_then(|value| value.parse::<f32>().ok())
            .filter(|value| value.is_finite());
        match kind {
            "some" => some = avg10,
            "full" => full = avg10,
            _ => {}
        }
    }
    match (some, full) {
        (Some(some_avg10), Some(full_avg10)) => Some(MemoryPressure {
            some_avg10,
            full_avg10,
        }),
        (Some(some_avg10), None) => Some(MemoryPressure {
            some_avg10,
            full_avg10: 0.0,
        }),
        (None, Some(full_avg10)) => Some(MemoryPressure {
            some_avg10: 0.0,
            full_avg10,
        }),
        (None, None) => None,
    }
}

fn memory_pressure() -> Option<MemoryPressure> {
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string("/proc/pressure/memory")
            .ok()
            .and_then(|text| parse_memory_pressure(&text))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Snapshot of host conditions checked before starting an update build.
#[derive(Debug, Default)]
struct BuildConditions {
    power_wait: Option<String>,
    available_ram_mib: Option<u64>,
    memory_pressure: Option<MemoryPressure>,
    competing_build: Option<String>,
    heavy_lock_held: Option<String>,
}

/// Evaluates whether a background update build should be postponed.
/// Returns `Some(reason)` when the build must wait, or `None` when clear.
fn background_postpone_reason(cond: &BuildConditions) -> Option<String> {
    if let Some(why) = &cond.power_wait {
        return Some(why.clone());
    }
    if let Some(reason) = low_memory_reason(cond.available_ram_mib, cond.memory_pressure) {
        return Some(reason);
    }
    if let Some(build) = &cond.competing_build {
        return Some(build.clone());
    }
    if let Some(lock) = &cond.heavy_lock_held {
        return Some(lock.clone());
    }
    None
}

/// Describes low available RAM or high Linux memory pressure, if either is
/// currently over the background-build threshold. Used both to postpone
/// automatic builds and to warn on explicit `cl update`.
fn low_memory_reason(
    available_ram_mib: Option<u64>,
    pressure: Option<MemoryPressure>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(avail) = available_ram_mib
        && avail < MIN_BACKGROUND_RAM_MIB
    {
        parts.push(format!(
            "only {avail} MiB RAM available (need at least {MIN_BACKGROUND_RAM_MIB} MiB)"
        ));
    }
    if let Some(psi) = pressure
        && (psi.full_avg10 >= MAX_MEMORY_PRESSURE_FULL_AVG10
            || psi.some_avg10 >= MAX_MEMORY_PRESSURE_SOME_AVG10)
    {
        parts.push(format!(
            "high memory pressure (full avg10 {:.1}%, some avg10 {:.1}%)",
            psi.full_avg10, psi.some_avg10
        ));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

/// Warning message for an explicit user-triggered update (`cl update` or a
/// launcher button click) when memory is low. Returns `None` when memory is
/// healthy.
fn explicit_memory_warning(
    available_ram_mib: Option<u64>,
    pressure: Option<MemoryPressure>,
) -> Option<String> {
    low_memory_reason(available_ram_mib, pressure).map(|why| {
        format!("low memory ({why}); continuing because an explicit update was requested")
    })
}

/// Caps `CARGO_BUILD_JOBS` for background builds on memory-constrained hosts
/// so a multi-crate dependency rebuild does not spawn many concurrent `rustc`s.
fn background_build_jobs(
    available_ram_mib: Option<u64>,
    machine_jobs: Option<usize>,
) -> Option<usize> {
    let ram_cap = available_ram_mib
        .filter(|&avail| avail < LOW_RAM_JOB_CAP_THRESHOLD_MIB)
        .map(|avail| ((avail.saturating_sub(1536)) / 1024).clamp(1, 4) as usize);
    match (machine_jobs, ram_cap) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Caps `CARGO_BUILD_JOBS` for update builds based on available RAM so a
/// multi-crate dependency rebuild stays parallel on normal machines without
/// spawning unbounded `rustc` processes on memory-constrained hosts.
fn update_build_jobs(
    background: bool,
    total_ram_mib: Option<u64>,
    available_ram_mib: Option<u64>,
    machine_jobs: Option<usize>,
) -> Option<usize> {
    if background {
        return background_build_jobs(available_ram_mib, machine_jobs);
    }
    let avail = available_ram_mib?;
    if avail < 3072 {
        Some(1)
    } else if avail < 6144 {
        Some(((avail.saturating_sub(1536)) / 1024).clamp(1, 4) as usize)
    } else if total_ram_mib.is_some_and(|t| t <= 18_432) {
        Some((avail / 1536).clamp(2, 8) as usize)
    } else {
        None
    }
}

/// Path to the shared heavy-job lock (`ASSET_GALLERY_LOCK` or
/// `~/.local/share/Alterra/heavy.lock`). Never invents a second filename.
fn heavy_lock_path() -> Option<(PathBuf, bool)> {
    if let Some(explicit) = std::env::var_os(HEAVY_LOCK_ENV).filter(|v| !v.is_empty()) {
        return Some((PathBuf::from(explicit), true));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    Some((
        home.join(".local")
            .join("share")
            .join("Alterra")
            .join("heavy.lock"),
        false,
    ))
}

/// Exclusive hold on the shared heavy-job lock for the duration of a
/// background update build.
struct HeavyLockGuard {
    _file: File,
}

/// Checks and (when the lock file or its parent directory exists, or
/// `explicit_env` is true) acquires the shared heavy-job lock non-blockingly.
/// Returns `Ok(None)` when the lock directory is absent on a machine that does
/// not use the shared lock, `Ok(Some(guard))` when acquired, or `Err(reason)`
/// when another heavy job currently holds the lock.
fn try_acquire_heavy_lock_at(
    path: &Path,
    explicit_env: bool,
) -> std::result::Result<Option<HeavyLockGuard>, String> {
    let parent_exists = path.parent().is_some_and(Path::is_dir);
    if !explicit_env && !path.exists() && !parent_exists {
        return Ok(None);
    }
    if explicit_env
        && let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
    {
        Ok(file) => file,
        Err(_) => return Ok(None),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(HeavyLockGuard { _file: file })),
        Err(TryLockError::WouldBlock) => Err(format!(
            "shared heavy-job lock is held ({})",
            path.display()
        )),
        Err(TryLockError::Error(_)) => Ok(None),
    }
}

fn heavy_lock_held_at(path: &Path, explicit_env: bool) -> Option<String> {
    try_acquire_heavy_lock_at(path, explicit_env).err()
}

/// Lock files Cargo holds while it builds into a profile directory. Cargo
/// keeps them in `<target>/<profile>/`, and in `<target>/<triple>/<profile>/`
/// for a cross build, never in the target directory itself.
const CARGO_LOCK_NAMES: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

/// Existing Cargo lock files under one target directory. `skip` names a
/// first-level directory to leave out (the updater's own `update` tree).
fn cargo_locks_in(target: &Path, skip: Option<&str>, paths: &mut Vec<PathBuf>) {
    fn locks_of(dir: &Path, paths: &mut Vec<PathBuf>) -> bool {
        let mut found = false;
        for name in CARGO_LOCK_NAMES {
            let lock = dir.join(name);
            if lock.is_file() {
                found = true;
                if !paths.contains(&lock) {
                    paths.push(lock);
                }
            }
        }
        found
    }
    let Ok(entries) = fs::read_dir(target) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() || skip.is_some_and(|skip| entry.file_name() == skip) {
            continue;
        }
        // A directory without lock files may be a target triple.
        if !locks_of(&dir, paths)
            && let Ok(nested) = fs::read_dir(&dir)
        {
            for nested in nested.flatten() {
                if nested.path().is_dir() {
                    locks_of(&nested.path(), paths);
                }
            }
        }
    }
}

/// Lists the Cargo lock files of every target directory belonging to `repo`:
/// the main checkout, the shared T3 worktree target directory, and each linked
/// worktree. The updater's own tree (`target/update`) is left out, since the
/// update lock already serializes those builds.
fn repo_cargo_lock_paths(repo: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let target = repo.join("target");
    cargo_locks_in(&target, Some("update"), &mut paths);
    cargo_locks_in(&target.join("t3-worktrees"), None, &mut paths);
    let worktrees_dir = repo.join(".git").join("worktrees");
    if let Ok(entries) = fs::read_dir(worktrees_dir) {
        for entry in entries.flatten() {
            let Ok(raw) = fs::read_to_string(entry.path().join("gitdir")) else {
                continue;
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let git_file = PathBuf::from(trimmed);
            let worktree_root = git_file.parent().unwrap_or(git_file.as_path());
            cargo_locks_in(&worktree_root.join("target"), None, &mut paths);
        }
    }
    paths
}

/// Checks whether an existing `.cargo-lock` file is currently locked by a
/// running Cargo process. Never creates the file.
fn cargo_lock_busy(lock_path: &Path) -> bool {
    let Ok(file) = OpenOptions::new().read(true).open(lock_path) else {
        return false;
    };
    matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock))
}

/// Detects whether another Cargo build of this repository is currently active.
fn competing_cargo_build(repo: &Path) -> Option<String> {
    if let Some(reason) = held_cargo_lock(repo) {
        return Some(reason);
    }
    #[cfg(target_os = "linux")]
    if let Some(reason) = linux_competing_build_in_proc(repo) {
        return Some(reason);
    }
    None
}

/// The part of [`competing_cargo_build`] that depends only on `repo`, not on
/// what else this computer is running.
fn held_cargo_lock(repo: &Path) -> Option<String> {
    for lock_path in repo_cargo_lock_paths(repo) {
        if cargo_lock_busy(&lock_path) {
            return Some(format!(
                "another cargo build of this repository is running ({})",
                lock_path.display()
            ));
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn linux_competing_build_in_proc(repo: &Path) -> Option<String> {
    let own = std::process::id();
    let canon_repo = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let Ok(entries) = fs::read_dir("/proc") else {
        return None;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid <= 1 || pid == own {
            continue;
        }
        let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        let comm = comm.trim();
        if comm != "cargo" && comm != "rustc" {
            continue;
        }
        let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let args: Vec<&str> = cmdline
            .split(|&b| b == 0)
            .filter_map(|s| std::str::from_utf8(s).ok())
            .filter(|s| !s.is_empty())
            .collect();
        if comm == "rustc" && is_rustc_compiling_this_crate(&args) {
            return Some(format!(
                "another rustc build of computer_link is running (pid {pid})"
            ));
        }
        if comm == "cargo" {
            let cwd = fs::read_link(format!("/proc/{pid}/cwd"))
                .ok()
                .and_then(|p| fs::canonicalize(p).ok());
            if cwd.is_some_and(|p| p.starts_with(&canon_repo))
                && args.get(1).is_some_and(|sub| {
                    matches!(*sub, "build" | "test" | "check" | "clippy" | "run")
                })
            {
                return Some(format!(
                    "another cargo build of this repository is running (pid {pid})"
                ));
            }
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn is_rustc_compiling_this_crate(args: &[&str]) -> bool {
    let crate_name = crate::PROGRAM.replace('-', "_");
    args.windows(2).any(|pair| {
        pair[0] == "--crate-name" && (pair[1] == crate_name || pair[1] == crate::PROGRAM)
    })
}

/// Why a build nobody asked for should wait for more commits, given when the
/// running and the newest commit were made and the time now, in Unix seconds.
fn settle_reason(ours: i64, upstream: i64, now: i64) -> Option<String> {
    let age = now - upstream;
    // A commit from the future means one of the clocks is wrong.
    if !(0..SETTLE_SECS).contains(&age) || upstream - ours >= MAX_BEHIND_SECS {
        return None;
    }
    // No countdown: a new reason is logged and saved each time it changes.
    Some(format!(
        "waiting until no commit has landed for {} minutes",
        SETTLE_SECS / 60
    ))
}

/// Why nothing should build `commit` by itself yet, here or on another
/// computer, because more commits may follow it.
pub(crate) fn unsettled_commit(commit: &str) -> Option<String> {
    unsettled(Path::new(crate::build_info::repo()?), commit)
}

/// [`settle_reason`] for `commit` in `repo`. Callers ask every few seconds,
/// so the commit times are read from git once per commit.
fn unsettled(repo: &Path, commit: &str) -> Option<String> {
    static TIMES: Mutex<Option<(String, i64, i64)>> = Mutex::new(None);
    // Someone already chose this commit by updating this computer to it.
    if crate::build_info::commit() == Some(commit) {
        return None;
    }
    let mut times = TIMES.lock().unwrap_or_else(|e| e.into_inner());
    if times.as_ref().is_none_or(|(known, ..)| known != commit) {
        let git = Git::find(repo).ok()?;
        *times = Some((
            commit.to_owned(),
            git.commit_time(crate::build_info::commit()?)?,
            git.commit_time(commit)?,
        ));
    }
    let (_, ours, upstream) = times.as_ref()?;
    settle_reason(*ours, *upstream, unix_now() as i64)
}

/// Checks whether a background update build of `commit` should wait right
/// now, without holding any locks. Used by the launcher UI and pre-checks.
pub(crate) fn background_build_wait(commit: &str) -> Option<String> {
    let repo = crate::build_info::repo().map(PathBuf::from);
    if let Some(why) = repo.as_deref().and_then(|repo| unsettled(repo, commit)) {
        return Some(why);
    }
    let cond = BuildConditions {
        power_wait: crate::budget::Machine::here()
            .updates_wait()
            .map(str::to_owned),
        available_ram_mib: crate::hardware::available_memory_mib(),
        memory_pressure: memory_pressure(),
        competing_build: repo.as_deref().and_then(competing_cargo_build),
        heavy_lock_held: heavy_lock_path()
            .and_then(|(path, explicit)| heavy_lock_held_at(&path, explicit)),
    };
    background_postpone_reason(&cond)
}

/// Checks all background-build guards and acquires the shared heavy-job lock
/// (when present) so competing tools see this build running.
fn acquire_background_build_gate(
    repo: &Path,
) -> std::result::Result<Option<HeavyLockGuard>, String> {
    let cond = BuildConditions {
        power_wait: crate::budget::Machine::here()
            .updates_wait()
            .map(str::to_owned),
        available_ram_mib: crate::hardware::available_memory_mib(),
        memory_pressure: memory_pressure(),
        competing_build: competing_cargo_build(repo),
        heavy_lock_held: None,
    };
    if let Some(reason) = background_postpone_reason(&cond) {
        return Err(reason);
    }
    match heavy_lock_path() {
        Some((path, explicit)) => try_acquire_heavy_lock_at(&path, explicit),
        None => Ok(None),
    }
}

/// Records that a background update for `commit` was postponed for `reason`.
/// Never touches `state.failed`, so the commit is retried automatically later.
pub(crate) fn record_postponed(commit: &str, reason: &str) {
    if let Ok(dir) = crate::settings::data_dir() {
        record_postponed_in(&dir, commit, reason);
    }
}

fn record_postponed_in(dir: &Path, commit: &str, reason: &str) {
    let mut state = State::read(dir);
    let trimmed: String = reason.chars().take(240).collect();
    if state.postponed.as_deref() == Some(commit)
        && state.postponed_reason.as_deref() == Some(trimmed.as_str())
    {
        return;
    }
    state.postponed = Some(commit.to_owned());
    state.postponed_reason = Some(trimmed);
    state.write(dir);
}

fn clear_postponed_in(dir: &Path) {
    let mut state = State::read(dir);
    if state.postponed.take().is_some() | state.postponed_reason.take().is_some() {
        state.write(dir);
    }
}

/// The currently postponed background update recorded in `update.json`, if any
/// and if this build is not already at that commit.
pub(crate) fn postponed() -> Option<HealthPostponed> {
    let dir = crate::settings::data_dir().ok()?;
    postponed_in(&dir, commit())
}

fn postponed_in(dir: &Path, running: Option<&str>) -> Option<HealthPostponed> {
    let state = State::read(dir);
    let commit = state.postponed?;
    if running == Some(commit.as_str()) {
        return None;
    }
    Some(HealthPostponed {
        commit: Some(commit),
        reason: state.postponed_reason,
    })
}

/// Metadata written alongside `update.lock` so a waiting process can report
/// who holds the lock and what stage it is in. Stored in a separate file
/// because Windows byte-range locks prevent other processes from reading the
/// locked file itself.
#[derive(Debug, Serialize, Deserialize)]
struct LockInfo {
    pid: u32,
    source: String,
    stage: String,
    started_at: u64,
}

/// Exclusive update lock backed by `update.lock`, with best-effort holder
/// metadata in `update-lock.json`.
struct UpdateLock {
    info_path: PathBuf,
    info: LockInfo,
    // Dropped after `Drop::drop` removes `info_path`, so the next acquirer
    // never races with cleanup.
    _file: File,
}

impl UpdateLock {
    fn acquire(dir: &Path, source: &str, stage: &str) -> Result<Option<Self>> {
        let Some(file) = try_lock_file(dir)? else {
            return Ok(None);
        };
        let info = LockInfo {
            pid: std::process::id(),
            source: source.to_owned(),
            stage: stage.to_owned(),
            started_at: unix_now(),
        };
        let lock = Self {
            info_path: dir.join(LOCK_INFO),
            info,
            _file: file,
        };
        lock.write_info();
        Ok(Some(lock))
    }

    fn set_stage(&mut self, stage: impl Into<String>) {
        self.info.stage = stage.into();
        self.write_info();
    }

    fn write_info(&self) {
        let _ = crate::settings::atomic_write(&self.info_path, |file| {
            serde_json::to_writer(file, &self.info)?;
            Ok(())
        });
    }
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.info_path);
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn format_elapsed(started_at: u64, now: u64) -> String {
    let secs = now.saturating_sub(started_at);
    if secs < 5 {
        "just now".to_owned()
    } else if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else {
        format!("{}h {}m ago", secs / 3600, (secs % 3600) / 60)
    }
}

fn describe_lock_holder(dir: &Path) -> String {
    let Some(info) = fs::read(dir.join(LOCK_INFO))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<LockInfo>(&bytes).ok())
    else {
        return "another copy of Computer Link is already updating".to_owned();
    };
    format!(
        "{} (pid {}) is {} (started {})",
        info.source,
        info.pid,
        info.stage,
        format_elapsed(info.started_at, unix_now())
    )
}

/// Takes `update.lock`, so two programs don't update at once. `None` when
/// another one holds it. The lock lasts until the file is dropped.
fn try_lock_file(dir: &Path) -> Result<Option<File>> {
    fs::create_dir_all(dir)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK))
        .context("could not open the update lock")?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e).context("could not lock the update"),
    }
}

fn require_lock(dir: &Path, source: &str, stage: &str) -> Result<UpdateLock> {
    UpdateLock::acquire(dir, source, stage)?.with_context(|| {
        format!(
            "{}. Try again once it has finished",
            describe_lock_holder(dir)
        )
    })
}

/// Defers a background host or power service restart until the updater has
/// finished setup and, for a remote update, sent its reply.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) fn in_progress() -> bool {
    crate::settings::data_dir()
        .and_then(|dir| try_lock_file(&dir))
        .is_ok_and(|lock| lock.is_none())
}

/// How long `cl update` or a remote update waits for another update to finish.
/// A build from scratch takes a few minutes.
const LOCK_WAIT: Duration = Duration::from_secs(10 * 60);

/// Waits for whoever holds the update lock, then holds it. `None` when it is
/// still held after `LOCK_WAIT`, by a stuck or suspended update.
fn wait_for_lock(
    dir: &Path,
    source: &str,
    stage: &str,
    print_progress: bool,
) -> Result<Option<UpdateLock>> {
    let deadline = Instant::now() + LOCK_WAIT;
    let mut next_note = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(lock) = UpdateLock::acquire(dir, source, stage)? {
            return Ok(Some(lock));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        if Instant::now() >= next_note {
            let left = deadline.saturating_duration_since(Instant::now()).as_secs();
            let holder = describe_lock_holder(dir);
            if print_progress {
                line(
                    Mark::Note,
                    NAME,
                    format!("still waiting: {holder} ({left}s left)"),
                );
            } else {
                log::debug!("still waiting for update lock: {holder} ({left}s left)");
            }
            next_note = Instant::now() + Duration::from_secs(30);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Whether a planned update should build and install, including a forced
/// reinstall of a commit this build already matches.
fn should_install(plan: Plan, force: bool) -> bool {
    match plan {
        Plan::Build => true,
        Plan::Current => force,
        Plan::Ahead | Plan::FailedBefore => false,
    }
}

/// Read-only status returned to the local dashboard and authorized peers.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Health {
    pub running: Option<String>,
    pub installed: Option<String>,
    pub failed: Option<String>,
    pub reason: Option<String>,
    pub automatic: bool,
}

/// Optional trailing wire extension on `Reply::UpdateHealth` carrying the
/// postponed background update commit and reason. Older hosts omit it and
/// older clients ignore it.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HealthPostponed {
    pub commit: Option<String>,
    pub reason: Option<String>,
}

pub(crate) fn health_with_postponed(
    program: Option<&Program>,
) -> Result<(Health, HealthPostponed)> {
    let dir = crate::settings::data_dir()?;
    let state = State::read(&dir);
    let running = commit().map(str::to_owned);
    let replaced = program.is_some_and(Program::replaced);
    let postponed = postponed_in(&dir, running.as_deref()).unwrap_or_default();
    let automatic = crate::settings::Settings::read()?.auto_update;
    Ok((build_health(state, running, replaced, automatic), postponed))
}

fn build_health(state: State, running: Option<String>, replaced: bool, automatic: bool) -> Health {
    let installed = if replaced {
        state.installed
    } else {
        running.clone()
    };
    let stale_failure =
        state.failed.is_some() && (state.failed == running || state.failed == installed);
    let (failed, reason) = if stale_failure {
        (None, None)
    } else {
        (state.failed, state.reason)
    };
    Health {
        running,
        installed,
        failed,
        reason,
        automatic,
    }
}

// Session processes hold shared locks. A crash releases the lock.
fn stream_file() -> Result<File> {
    let dir = crate::settings::data_dir()?;
    fs::create_dir_all(&dir)?;
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("stream.lock"))?)
}

pub(crate) fn stream_guard() -> Result<File> {
    let file = stream_file()?;
    file.try_lock_shared()?;
    Ok(file)
}

pub(crate) fn streaming() -> bool {
    stream_file().is_ok_and(|file| matches!(file.try_lock(), Err(TryLockError::WouldBlock)))
}

fn startup_check(target: &Path, commit: &str) -> Result<()> {
    let mut child = Command::new(target);
    child.arg("startup-check").stdin(Stdio::null());
    hide_console(&mut child);
    let (status, mut out, _) = capture_timed(&mut child, Duration::from_secs(20))?;
    let mut reported = String::new();
    out.read_to_string(&mut reported)?;
    anyhow::ensure!(
        status.success() && reported.trim() == commit,
        "Startup check failed for {}",
        short(commit)
    );
    Ok(())
}

fn install_all(built: &Path, targets: &[PathBuf], dir: &Path, commit: &str) -> Result<()> {
    let op = crate::history::Operation::new("install", short(commit));
    let result = guarded_install(built, targets, |target| startup_check(target, commit));
    record_install_outcome(dir, commit, &result);
    op.finish(result.is_ok());
    result
}

fn record_install_outcome(dir: &Path, commit: &str, result: &Result<()>) {
    let mut state = State::read(dir);
    match result {
        Ok(()) => {
            state.installed = Some(commit.to_owned());
            state.failed = None;
            state.reason = None;
        }
        Err(e) => {
            state.failed = Some(commit.to_owned());
            state.reason = Some(e.to_string().chars().take(240).collect());
        }
    }
    state.write(dir);
}

// Keep one previous executable per install path. The caller owns update.lock
// until every path passes startup, or all replaced paths have been restored.
fn guarded_install(
    built: &Path,
    targets: &[PathBuf],
    check: impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    let mut changed = Vec::new();
    let result = (|| -> Result<()> {
        for target in targets {
            let mut name = target.as_os_str().to_owned();
            name.push(".previous");
            let previous = PathBuf::from(name);
            write_previous_backup(target, &previous)?;
            install(built, target)
                .with_context(|| format!("could not replace {}", target.display()))?;
            changed.push((target, previous));
            check(target)?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        let mut failures = Vec::new();
        for (target, previous) in changed.iter().rev() {
            if let Err(error) = install(previous, target) {
                failures.push(format!("{}: {error}", target.display()));
            }
        }
        if !failures.is_empty() {
            anyhow::bail!("{e:#}. Rollback failed for {}", failures.join(", "));
        }
        anyhow::bail!("{e:#}. Previous installation retained");
    }
    Ok(())
}

/// Fetches, builds and installs a newer commit. Returns the installed
/// program when it replaced this one. With `force`, also rebuilds when this
/// build already matches upstream.
fn update(mode: Mode, force: bool) -> Result<Option<PathBuf>> {
    let Some(source) = Source::find(mode)? else {
        return Ok(None);
    };
    let ours = source.ours;
    let dir = crate::settings::data_dir()?;
    let program = Program::running().ok();
    let lock_source = match mode {
        Mode::Launch => "cl",
        Mode::Now => "cl update",
        Mode::Launcher => "the launcher",
    };
    let mut waited = false;
    let mut lock = match UpdateLock::acquire(&dir, lock_source, "checking GitHub")? {
        Some(lock) => lock,
        None => {
            let holder = describe_lock_holder(&dir);
            if mode == Mode::Launch {
                // Another copy (such as the background host or open launcher)
                // is already updating. Open right away instead of blocking the
                // terminal; the launcher restarts onto the new version once
                // that update finishes.
                line(
                    Mark::Note,
                    NAME,
                    format!(
                        "{holder}. Opening the version you have; it will restart once the update finishes"
                    ),
                );
                return Ok(None);
            }
            line(
                Mark::Note,
                NAME,
                format!("{holder}. Waiting for it to finish"),
            );
            waited = true;
            let Some(lock) = wait_for_lock(&dir, lock_source, "checking GitHub", true)? else {
                bail!(
                    "{} after {} minutes. Stop that update (or wait for it), then run `cl update` again",
                    describe_lock_holder(&dir),
                    LOCK_WAIT.as_secs() / 60
                );
            };
            lock
        }
    };
    let targets = targets()?;
    #[cfg(windows)]
    for target in &targets {
        remove_old_copies(target);
    }

    let (tracking, upstream) = source.fetch()?;
    let state = State::read(&dir);
    if waited
        && !force
        && program.as_ref().is_some_and(Program::replaced)
        && state.installed.as_deref() == Some(upstream.as_str())
    {
        line(
            Mark::Ready,
            NAME,
            format!(
                "{} was already installed by the other update",
                short(&upstream)
            ),
        );
        return Ok(targets.into_iter().next());
    }
    let planned = source.plan(&upstream, state.failed.as_deref(), mode);
    if !should_install(planned, force) {
        match planned {
            Plan::Current => {
                line(Mark::Ready, NAME, format!("up to date ({})", short(ours)));
                if mode == Mode::Now {
                    if let Ok(exe) = std::env::current_exe() {
                        println!("       {}", exe.display());
                    }
                    println!(
                        "       Run `cl update --force` to rebuild and reinstall this commit anyway."
                    );
                }
            }
            Plan::Ahead => line(
                Mark::Note,
                NAME,
                format!(
                    "this build ({}) has commits that aren't on {tracking}. Skipped",
                    short(ours)
                ),
            ),
            Plan::FailedBefore => line(
                Mark::Warning,
                NAME,
                format!(
                    "{} on {tracking} failed to build before. Run `cl update` to try again",
                    short(&upstream)
                ),
            ),
            Plan::Build => unreachable!("should_install accepts Build"),
        }
        return Ok(None);
    }

    let rebuilding = planned == Plan::Current;
    let _heavy_lock = match mode {
        Mode::Launch => match acquire_background_build_gate(&source.repo) {
            Ok(guard) => guard,
            Err(why) => {
                record_postponed_in(&dir, &upstream, &why);
                line(
                    Mark::Note,
                    NAME,
                    format!(
                        "postponed {} ({why}). Opening the version you have",
                        short(&upstream)
                    ),
                );
                return Ok(None);
            }
        },
        Mode::Now => {
            if let Some(warning) =
                explicit_memory_warning(crate::hardware::available_memory_mib(), memory_pressure())
            {
                line(Mark::Warning, NAME, warning);
            }
            None
        }
        Mode::Launcher => None,
    };
    if rebuilding {
        line(
            Mark::Note,
            NAME,
            format!(
                "rebuilding {} from {tracking} and reinstalling it",
                short(&upstream)
            ),
        );
    } else {
        let new = source
            .git
            .count(&format!("{ours}..{upstream}"))
            .map_or_else(String::new, |n| format!("{} ", commits(n)));
        line(
            Mark::Note,
            NAME,
            format!(
                "{new}on {tracking} ({} to {}). Building it",
                short(ours),
                short(&upstream)
            ),
        );
    }
    let root = source.repo.join("target").join("update");
    if !root.join("build").join(UPDATE_PROFILE).exists() {
        println!(
            "       The first build with this profile, in {}, compiles dependencies \
             from scratch and takes several minutes. Later builds reuse them.",
            root.display()
        );
    }
    lock.set_stage(format!("building {}", short(&upstream)));
    let built = source.build(&dir, &upstream, &Output::Terminal, None, rebuilding)?;

    // An open launcher (it may have opened during the build) notices its
    // program file change and restarts onto it once no session is open.
    lock.set_stage(format!("installing {}", short(&upstream)));
    install_all(&built, &targets, &dir, &upstream)?;
    let shown: Vec<String> = targets.iter().map(|t| t.display().to_string()).collect();
    line(
        Mark::Ready,
        NAME,
        format!("installed {} at {}", short(&upstream), shown.join(" and ")),
    );
    let exe = targets.into_iter().next();
    if let Some(exe) = &exe {
        lock.set_stage("updating setup");
        reconfigure(exe, &Output::Terminal);
    }
    host_note();
    Ok(exe)
}

/// "1 new commit", "3 new commits".
fn commits(n: u32) -> String {
    format!("{n} new commit{}", if n == 1 { "" } else { "s" })
}

/// What [`check`] found.
#[derive(Clone, Debug, PartialEq)]
pub enum Check {
    /// This build is the newest commit, given in full form.
    Current(String),
    /// This build has commits the remote branch doesn't, so it isn't replaced.
    Ahead {
        ours: String,
        tracking: String,
        upstream: String,
    },
    /// A newer commit can be built and installed with [`install_from_launcher`].
    Available {
        /// The full commit to pass to [`install_from_launcher`].
        commit: String,
        /// For showing: the short commit and how many commits it adds.
        summary: String,
    },
}

impl Check {
    /// The full upstream commit on the remote default branch.
    pub fn upstream(&self) -> &str {
        match self {
            Check::Current(commit) => commit,
            Check::Ahead { upstream, .. } => upstream,
            Check::Available { commit, .. } => commit,
        }
    }
}

/// Why this build can't update itself, or `None` when it can. Doesn't
/// touch the network, so the launcher can ask before it checks on its own.
pub fn unavailable() -> Option<String> {
    Source::locate().err().map(|e| format!("{e:#}"))
}

/// Fetches the remote default branch and returns its newest full commit hash.
/// If another update already holds the update lock, reads the local tracking
/// ref without fetching so peer updates can start in parallel.
pub(crate) fn fetch_upstream_commit() -> Result<String> {
    let source = Source::locate()?;
    let dir = crate::settings::data_dir()?;
    match UpdateLock::acquire(&dir, "the background host", "checking GitHub")? {
        Some(_lock) => {
            let (_, upstream) = source.fetch()?;
            Ok(upstream)
        }
        None => source.local_upstream(),
    }
}

/// Whether a peer host reporting `peer_commit` and `can_update` should be
/// asked to update for `upstream`.
pub(crate) fn peer_needs_update(
    upstream: &str,
    peer_commit: Option<&str>,
    can_update: bool,
) -> bool {
    can_update && peer_commit.is_some_and(|commit| commit != upstream)
}

/// Tracks which peer devices have been checked or asked to update for the
/// current upstream commit.
#[derive(Default)]
pub(crate) struct PeerUpdateTracker {
    upstream: Option<String>,
    done: HashSet<String>,
    in_flight: HashSet<String>,
    probe_backoff: HashMap<String, Instant>,
}

impl PeerUpdateTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn upstream(&self) -> Option<&str> {
        self.upstream.as_deref()
    }

    /// Updates the known upstream commit. Returns `true` when it changed,
    /// resetting per-peer tracking so every peer is checked for the new commit.
    pub(crate) fn set_upstream(&mut self, commit: String) -> bool {
        if self.upstream.as_deref() == Some(commit.as_str()) {
            return false;
        }
        self.upstream = Some(commit);
        self.done.clear();
        self.probe_backoff.clear();
        true
    }

    pub(crate) fn should_probe(&self, peer_id: &str, now: Instant, retry_after: Duration) -> bool {
        self.upstream.is_some()
            && !self.done.contains(peer_id)
            && !self.in_flight.contains(peer_id)
            && self
                .probe_backoff
                .get(peer_id)
                .is_none_or(|at| now.saturating_duration_since(*at) >= retry_after)
    }

    pub(crate) fn mark_in_flight(&mut self, peer_id: String) {
        self.in_flight.insert(peer_id);
    }

    pub(crate) fn finish_probe_failed(&mut self, peer_id: &str, now: Instant) {
        self.in_flight.remove(peer_id);
        self.probe_backoff.insert(peer_id.to_owned(), now);
    }

    pub(crate) fn finish_done(&mut self, peer_id: &str, commit: &str) {
        self.in_flight.remove(peer_id);
        self.probe_backoff.remove(peer_id);
        if self.upstream.as_deref() == Some(commit) {
            self.done.insert(peer_id.to_owned());
        }
    }
}

/// The launcher's "Check for updates": fetches and compares, without
/// building. Unlike a plain `cl`, offers a commit that failed to build before.
pub fn check() -> Result<Check> {
    let source = Source::locate()?;
    let dir = crate::settings::data_dir()?;
    let _lock = require_lock(&dir, "the launcher", "checking GitHub")?;
    let (tracking, upstream) = source.fetch()?;
    Ok(match source.plan(&upstream, None, Mode::Launcher) {
        Plan::Current => Check::Current(upstream),
        Plan::Ahead => Check::Ahead {
            ours: short(source.ours).to_string(),
            tracking,
            upstream,
        },
        Plan::FailedBefore | Plan::Build => {
            let new = source
                .git
                .count(&format!("{}..{upstream}", source.ours))
                .map_or_else(String::new, |n| format!(", {}", commits(n)));
            Check::Available {
                summary: format!("{}{new}", short(&upstream)),
                commit: upstream,
            }
        }
    })
}

/// Outcome of [`install_from_launcher`].
pub enum LauncherInstall {
    Installed(PathBuf),
    Postponed(String),
}

/// Builds and installs `commit`, which [`check`] offered, while the launcher
/// stays open. Each line cargo writes goes to `progress`. When `explicit` is
/// false (an automatic launcher build), low RAM, Linux memory pressure, a
/// competing cargo build of this repo, or a held shared heavy-job lock
/// postpones the build without recording a failure. When `explicit` is true,
/// the build proceeds with a warning if memory is low.
pub fn install_from_launcher(
    commit: &str,
    explicit: bool,
    progress: impl Fn(String) + Send + Sync + 'static,
) -> Result<LauncherInstall> {
    let source = Source::locate()?;
    let dir = crate::settings::data_dir()?;
    let mut lock = require_lock(&dir, "the launcher", &format!("building {}", short(commit)))?;
    ensure!(
        source.local_upstream()? == commit,
        "upstream changed since the last check. Check for updates again"
    );
    let _heavy_lock = if explicit {
        if let Some(warning) =
            explicit_memory_warning(crate::hardware::available_memory_mib(), memory_pressure())
        {
            progress(format!("warning: {warning}"));
        }
        None
    } else {
        match acquire_background_build_gate(&source.repo) {
            Ok(guard) => guard,
            Err(why) => {
                record_postponed_in(&dir, commit, &why);
                return Ok(LauncherInstall::Postponed(why));
            }
        }
    };
    let output = Output::Lines(Arc::new(progress));
    let exe = source.build_and_install(&dir, commit, &output, None, &mut lock)?;
    log::info!("installed {} from the launcher", short(commit));
    lock.set_stage("updating setup");
    reconfigure(&exe, &output);
    Ok(LauncherInstall::Installed(exe))
}

pub(crate) struct HostUpdate {
    pub(crate) commit: Option<String>,
    pub(crate) restart_pending: bool,
    // Held by the worker until it replies so the supervisor can't restart it first.
    _lock: UpdateLock,
}

/// Checks and installs from the host's configured upstream under one lock.
pub(crate) fn install_for_host(program: &Program) -> Result<HostUpdate> {
    let deadline = Instant::now() + REMOTE_BUILD_TIMEOUT;
    let dir = crate::settings::data_dir()?;
    // Wait out a concurrent local update (launcher or background auto-install)
    // so peer Request::Update does not immediately refuse and get abandoned.
    let lock =
        wait_for_lock(&dir, "a remote update", "checking GitHub", false)?.with_context(|| {
            format!(
                "{} after waiting. Try again once it has finished",
                describe_lock_holder(&dir)
            )
        })?;
    let mut result = HostUpdate {
        commit: None,
        restart_pending: program.replaced(),
        _lock: lock,
    };
    if result.restart_pending {
        return Ok(result);
    }
    let source = Source::locate()?;
    let (tracking, upstream) = source.fetch()?;
    match source.plan(&upstream, None, Mode::Now) {
        Plan::Current => {
            clear_postponed_in(&dir);
            return Ok(result);
        }
        Plan::Ahead => bail!("this build has commits that aren't on {tracking}"),
        Plan::FailedBefore | Plan::Build => {}
    }
    let _heavy_lock = match acquire_background_build_gate(&source.repo) {
        Ok(guard) => guard,
        Err(why) => {
            record_postponed_in(&dir, &upstream, &why);
            bail!("update postponed: {why}");
        }
    };
    let output = Output::Lines(Arc::new(|line| {
        if line.starts_with("warning: ") {
            log::warn!("remote update: {line}");
        } else {
            log::debug!("remote update: {line}");
        }
    }));
    let exe =
        source.build_and_install(&dir, &upstream, &output, Some(deadline), &mut result._lock)?;
    log::info!("installed {} by remote request", short(&upstream));
    result._lock.set_stage("updating setup");
    reconfigure(&exe, &output);
    result.commit = Some(upstream);
    Ok(result)
}

/// Outcome of [`install_for_host_auto`].
pub(crate) enum AutoUpdateOutcome {
    UpToDate,
    Installed(String),
    Postponed(String),
}

/// Automatically builds and installs a newer upstream commit for the
/// background host when no other update holds the lock, the commit has not
/// already failed to build, and host resources/locks allow a build.
pub(crate) fn install_for_host_auto(program: &Program) -> Result<AutoUpdateOutcome> {
    let dir = crate::settings::data_dir()?;
    let Some(mut lock) = UpdateLock::acquire(&dir, "the background host", "checking GitHub")?
    else {
        return Ok(AutoUpdateOutcome::UpToDate);
    };
    if program.replaced() {
        return Ok(AutoUpdateOutcome::UpToDate);
    }
    let source = Source::locate()?;
    // Propagation already fetches periodically. Read the latest tracking ref
    // under the install lock so a concurrent check can move it forward.
    let upstream = source.local_upstream()?;
    let failed = State::read(&dir).failed;
    if source.plan(&upstream, failed.as_deref(), Mode::Launch) != Plan::Build {
        clear_postponed_in(&dir);
        return Ok(AutoUpdateOutcome::UpToDate);
    }
    if let Some(why) = unsettled(&source.repo, &upstream) {
        record_postponed_in(&dir, &upstream, &why);
        return Ok(AutoUpdateOutcome::Postponed(why));
    }
    let _heavy_lock = match acquire_background_build_gate(&source.repo) {
        Ok(guard) => guard,
        Err(why) => {
            record_postponed_in(&dir, &upstream, &why);
            return Ok(AutoUpdateOutcome::Postponed(why));
        }
    };
    let output = Output::Lines(Arc::new(|line| {
        if line.starts_with("warning: ") {
            log::warn!("background update: {line}");
        } else {
            log::debug!("background update: {line}");
        }
    }));
    let deadline = Instant::now() + REMOTE_BUILD_TIMEOUT;
    let exe = source.build_and_install(&dir, &upstream, &output, Some(deadline), &mut lock)?;
    log::info!(
        "installed {} automatically in the background",
        short(&upstream)
    );
    lock.set_stage("updating setup");
    reconfigure(&exe, &output);
    Ok(AutoUpdateOutcome::Installed(upstream))
}

/// Whether building `commit` failed before, so the launcher doesn't build
/// it again by itself on every check. The button still offers it.
pub fn failed_before(commit: &str) -> bool {
    crate::settings::data_dir().is_ok_and(|dir| State::read(&dir).failed.as_deref() == Some(commit))
}

/// Runs `cl config` from `exe`, the program an update just installed, so
/// per-user setup (the installed copy and `cl` command, the startup entry,
/// the MCP registrations, the Windows Path entry)
/// matches the new version.
///
/// It runs without a terminal, so setup can't ask: it changes only Computer Link's
/// own files, prints the system changes it would make, and never restarts
/// hosting. A failure is reported and the update stands.
pub fn reconfigure(exe: &Path, output: &Output) {
    let mut command = Command::new(exe);
    command.args(["config", "--keep-host"]).stdin(Stdio::null());
    let result = match output {
        Output::Terminal => {
            println!("       Updating this computer's setup for the new version:");
            command
                .status()
                .map(|status| (status, String::new()))
                .map_err(anyhow::Error::from)
        }
        Output::Lines(progress) => {
            hide_console(&mut command);
            (|| -> Result<_> {
                let (status, stdout, stderr) = capture_timed(&mut command, SETUP_TIMEOUT)?;
                for text in stderr.lines().map_while(Result::ok) {
                    progress(text);
                }
                Ok((status, setup_output(stdout, progress.as_ref())))
            })()
        }
    };
    let text = match result {
        Ok((status, _)) if status.success() => {
            log::info!("ran `{} config` after the update", exe.display());
            return;
        }
        Ok((_, last)) if !last.is_empty() => format!("setup: {last}"),
        Ok((status, _)) => format!("setup ended with {status}. Run `cl config`"),
        Err(e) => format!("could not run `{} config`: {e}", exe.display()),
    };
    match output {
        Output::Terminal => line(Mark::Warning, NAME, text),
        Output::Lines(progress) => progress(format!("warning: {text}")),
    }
}

fn setup_output(lines: impl BufRead, progress: &dyn Fn(String)) -> String {
    let mut last = String::new();
    for text in lines.lines().map_while(Result::ok) {
        if !text.trim().is_empty() {
            last = text.trim().to_string();
        }
        progress(text);
    }
    last
}

/// A program file as it was when this process started, to notice when an
/// update or `cl config` replaces it. Installs always write a complete file
/// and then rename it into place, so a changed file is ready to run.
pub struct Program {
    path: PathBuf,
    stamp: Option<Stamp>,
}

/// Size, modification time and, on Unix, the inode.
type Stamp = (u64, Option<SystemTime>, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = 0;
    Some((meta.len(), meta.modified().ok(), inode))
}

impl Program {
    /// The program this process runs, as it is now.
    pub fn running() -> Result<Self> {
        let path = std::env::current_exe().context("cannot find the Computer Link program")?;
        #[cfg(unix)]
        let path = fs::canonicalize(&path)?;
        Ok(Self::at(path))
    }

    pub fn at(path: PathBuf) -> Self {
        let stamp = stamp(&path);
        Self { path, stamp }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether a different program file is at the path now.
    pub fn replaced(&self) -> bool {
        let now = stamp(&self.path);
        now.is_some() && now != self.stamp
    }
}

/// Changes when the source checkout's copy of the remote branch moves, as
/// a push or pull there does, so the launcher can check at once instead of
/// waiting for its next fetch. Reads only file times. `None` without a
/// checkout.
pub fn remote_stamp() -> Option<Vec<Option<SystemTime>>> {
    let git = PathBuf::from(crate::build_info::repo()?).join(".git");
    let branch = fs::read_to_string(git.join("refs/remotes/origin/HEAD"))
        .ok()
        .and_then(|head| {
            let name = head.trim().strip_prefix("ref: refs/remotes/origin/")?;
            Some(name.to_string())
        })
        .unwrap_or_else(|| DEFAULT_BRANCH.to_string());
    let modified = |path: PathBuf| fs::metadata(path).and_then(|m| m.modified()).ok();
    Some(vec![
        modified(git.join("refs/remotes").join(REMOTE).join(branch)),
        modified(git.join("packed-refs")),
    ])
}

/// Asks `exe`, the program an update installed, to close this launcher and
/// open a new one (`cl restart`). Open sessions end when this one closes.
/// The new launcher opens without taking focus, and minimized if
/// `minimized`, so an update never pulls anyone out of what they're doing.
///
/// Waits for the spawned `cl restart` helper so failures are surfaced instead
/// of leaving the launcher stuck in `Restarting`. On a normal restart this
/// launcher exits before `cl restart` returns; run this on a background thread.
pub fn restart_launcher(exe: &Path, minimized: bool) -> Result<()> {
    let args = [std::ffi::OsStr::new("restart")];
    let quiet = if minimized { "minimized" } else { "behind" };
    let log_path = crate::settings::data_dir()
        .ok()
        .map(|dir| dir.join("launcher-restart.log"));
    restart_launcher_command(
        exe,
        &args,
        Some((QUIET_START_ENV, quiet)),
        log_path.as_deref(),
        RESTART_HELPER_TIMEOUT,
    )
}

fn restart_launcher_command(
    exe: &Path,
    args: &[&std::ffi::OsStr],
    env: Option<(&str, &str)>,
    log_path: Option<&Path>,
    timeout: Duration,
) -> Result<()> {
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    if let Some((key, value)) = env {
        command.env(key, value);
    }
    let stderr_file = log_path.and_then(|path| {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
            .ok()
    });
    match stderr_file {
        Some(file) => {
            command.stderr(Stdio::from(file));
        }
        None => {
            command.stderr(Stdio::null());
        }
    }
    crate::launcher::detach(&mut command);
    let mut child = command
        .spawn()
        .with_context(|| format!("could not start {}", exe.display()))?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            let err = log_path
                .and_then(|path| fs::read_to_string(path).ok())
                .unwrap_or_default();
            if !status.success() {
                bail!("`cl restart` failed ({status}): {}", last_line(&err));
            }
            // Normal restarts close this launcher before `cl restart` exits.
            // Wait briefly in case our close signal is already in flight.
            std::thread::sleep(Duration::from_secs(2));
            bail!("`cl restart` exited without restarting this window");
        }
        if Instant::now() >= deadline {
            bail!(
                "`cl restart` did not restart this window within {} s",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Git commands in the source checkout.
struct Git {
    program: PathBuf,
    repo: PathBuf,
}

impl Git {
    fn find(repo: &Path) -> Result<Self> {
        let program = crate::config::find_program("git")
            .context("git is not installed, so Computer Link can't check for updates")?;
        Ok(Self {
            program,
            repo: repo.to_path_buf(),
        })
    }

    fn command(&self, dir: &Path) -> Command {
        let mut command = Command::new(&self.program);
        command
            .arg("-C")
            .arg(dir)
            // Fail instead of waiting for a password nobody will type.
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .stdin(Stdio::null());
        // The launcher checks for updates every few minutes without a
        // console, so each git.exe would otherwise open a terminal window.
        hide_console(&mut command);
        command
    }

    /// Runs `git args` in `dir` and returns its trimmed output.
    fn run(&self, dir: &Path, args: &[&std::ffi::OsStr]) -> Result<String> {
        let out = self
            .command(dir)
            .args(args)
            .output()
            .context("could not run git")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("git {} failed: {}", args[0].display(), last_line(&err));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let args: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_ref()).collect();
        self.run(&self.repo, &args)
    }

    /// The branch `origin/HEAD` points to, usually `main`.
    fn default_branch(&self) -> String {
        self.git(&[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ])
        .ok()
        .and_then(|name| name.strip_prefix("origin/").map(str::to_string))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| DEFAULT_BRANCH.to_string())
    }

    /// Fetches the default branch and returns its name.
    ///
    /// A clone keeps the name the branch had when it was made. One that says
    /// `master` looks for `main` first, and moves to it for good once it is
    /// there.
    fn fetch_default(&self) -> Result<String> {
        let branch = self.default_branch();
        let deadline = Instant::now() + FETCH_TIMEOUT;
        if branch == OLD_BRANCH {
            let tracking = format!("{REMOTE}/{DEFAULT_BRANCH}");
            match self.fetch(DEFAULT_BRANCH, deadline) {
                Ok(_) => {
                    self.git(&[
                        "symbolic-ref",
                        "refs/remotes/origin/HEAD",
                        &format!("refs/remotes/{tracking}"),
                    ])?;
                    log::info!("updates now come from {tracking} instead of {REMOTE}/{branch}");
                    return Ok(DEFAULT_BRANCH.to_string());
                }
                Err(e) => log::debug!("no {tracking} yet: {e:#}"),
            }
        }
        self.fetch(&branch, deadline)?;
        Ok(branch)
    }

    fn fetch(&self, branch: &str, deadline: Instant) -> Result<()> {
        let mut command = self.command(&self.repo);
        // Name the tracking ref explicitly so a single-branch clone or a
        // custom fetch refspec can't leave it missing or pointing at old code.
        let refspec = format!("+refs/heads/{branch}:refs/remotes/{REMOTE}/{branch}");
        command
            // Updates are built and run without asking, so never fetch them
            // over a transport that doesn't authenticate the server.
            .args([
                "-c",
                "protocol.http.allow=never",
                "-c",
                "protocol.git.allow=never",
                "-c",
                "protocol.ext.allow=never",
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--refmap=",
                REMOTE,
                &refspec,
            ]);
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "GitHub check timed out");
        let (status, _, mut stderr) =
            capture_timed(&mut command, remaining).context("could not check GitHub")?;
        if !status.success() {
            let mut err = Vec::new();
            stderr.read_to_end(&mut err)?;
            bail!(
                "could not check GitHub: {}",
                last_line(&String::from_utf8_lossy(&err))
            );
        }
        Ok(())
    }

    fn rev_parse(&self, name: &str) -> Result<String> {
        self.git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{name}^{{commit}}"),
        ])
        .with_context(|| format!("could not find {name}"))
    }

    /// When `commit` was committed, in Unix seconds.
    fn commit_time(&self, commit: &str) -> Option<i64> {
        self.git(&["show", "-s", "--format=%ct", commit])
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn is_ancestor(&self, older: &str, newer: &str) -> bool {
        self.command(&self.repo)
            .args(["merge-base", "--is-ancestor", older, newer])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn count(&self, range: &str) -> Option<u32> {
        self.git(&["rev-list", "--count", range]).ok()?.parse().ok()
    }
}

fn last_line(text: &str) -> &str {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("no details")
}

/// Where cargo's and setup's progress and errors go.
pub enum Output {
    /// This process's stdout and stderr, for a terminal.
    Terminal,
    /// One call per line, for the launcher.
    Lines(Arc<dyn Fn(String) + Send + Sync>),
}

/// Builds `commit` in the private worktree and returns the built program.
fn build(
    git: &Git,
    repo: &Path,
    commit: &str,
    output: &Output,
    deadline: Option<Instant>,
    force_rebuild: bool,
) -> Result<PathBuf> {
    let root = repo.join("target").join("update");
    let src = root.join("src");
    let target = root.join("build");
    checkout(git, &src, commit)?;
    if force_rebuild {
        wipe_program_artifacts(&target);
    }
    let began = Instant::now();
    let mut built = None;
    for attempt in 0..2 {
        if attempt == 1 {
            let message = "Retrying with a clean Computer Link build cache.";
            match output {
                Output::Terminal => eprintln!("{message}"),
                Output::Lines(progress) => progress(message.to_owned()),
            }
            wipe_program_artifacts(&target);
        }
        let build_started = SystemTime::now();
        match run_cargo_build(&src, &target, commit, output, deadline) {
            Ok((path, artifacts)) if binary_reports_commit(&path, commit) => {
                built = Some((path, artifacts, build_started));
                break;
            }
            // Stale incremental objects can fail to link. Stale build-script
            // artifacts can leave a binary labeled with the wrong commit.
            Ok(_) => {}
            Err(error) if attempt == 0 && is_link_failure(&error) => {}
            Err(error) => return Err(error),
        }
    }
    let (exe, artifacts, build_started) = built.with_context(|| format!(
        "{} built, but the program did not report the expected commit. Delete {} and run `cl update` again",
        short(commit),
        target.display()
    ))?;
    prune_stale_update_artifacts(&target, &artifacts, build_started);
    println!("       Built in {} s.", began.elapsed().as_secs());
    Ok(exe)
}

/// Cargo profile for update builds. Defined in `Cargo.toml`. Artifacts land
/// in `CARGO_TARGET_DIR/release-update`, not `release`.
const UPDATE_PROFILE: &str = "release-update";

fn cargo_build_args() -> [&'static str; 7] {
    [
        "build",
        "--profile",
        UPDATE_PROFILE,
        // The dependency versions the commit pins, never newer ones published since.
        "--locked",
        "--bin",
        crate::PROGRAM,
        "--message-format=json-render-diagnostics",
    ]
}

/// Removes this package's release binary, build-script units, compiled units
/// and incremental cache so the next `cargo build` cannot reuse a stale or
/// mislabeled artifact. Dependencies are kept.
fn wipe_program_artifacts(target: &Path) {
    let release = target.join(UPDATE_PROFILE);
    let exe_name = format!("{}{}", crate::PROGRAM, std::env::consts::EXE_SUFFIX);
    let _ = fs::remove_file(release.join(&exe_name));
    let _ = fs::remove_file(release.join(format!("{}.pdb", crate::PROGRAM)));
    // Newer Cargo versions group build units and fingerprints by package
    // before the unit hash.
    let _ = fs::remove_dir_all(release.join("build").join(crate::PROGRAM));
    for dir in ["build", ".fingerprint", "deps", "incremental"] {
        let Ok(entries) = fs::read_dir(release.join(dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            if !is_program_artifact(&entry.file_name().to_string_lossy(), dir == "incremental") {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                let _ = fs::remove_dir_all(path);
            } else {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Whether `name`, an entry in one of cargo's profile folders, belongs to this
/// package and not to a dependency whose name merely starts the same way.
/// Cargo names build-script units and fingerprints `computer-link-<hash>`, and
/// compiled units and incremental caches `computer_link-<hash>`, sometimes
/// with a `lib` prefix and an extension. Rustc's incremental hashes use more
/// than hex digits.
fn is_program_artifact(name: &str, incremental: bool) -> bool {
    let crate_name = crate::PROGRAM.replace('-', "_");
    let name = name.strip_prefix("lib").unwrap_or(name);
    [crate::PROGRAM, crate_name.as_str()].iter().any(|prefix| {
        name.strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('-'))
            .map(|rest| rest.split('.').next().unwrap_or(rest))
            .is_some_and(|hash| {
                if incremental {
                    !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_alphanumeric())
                } else {
                    hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                }
            })
    })
}

/// Whether a failed build stopped at the link step (`link.exe` on Windows,
/// `cc` elsewhere), the symptom of a stale incremental cache.
fn is_link_failure(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("linking with `")
}

/// Live artifacts reported by Cargo's JSON build stream for one update build.
#[derive(Default)]
struct BuildArtifacts {
    executable: Option<PathBuf>,
    /// Live `(package_dir, unit_hash)` pairs under `<profile>/build/<pkg>/<hash>/`.
    live_units: HashMap<String, HashSet<String>>,
    /// Live 16-hex-char hashes seen in any build/deps path (legacy and new layouts).
    live_hashes: HashSet<String>,
    /// True when Cargo recompiled at least one unit of this crate (not fresh).
    recompiled_program: bool,
}

impl BuildArtifacts {
    fn record_message(&mut self, message: &str) {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(message) else {
            return;
        };
        match msg["reason"].as_str() {
            Some("compiler-artifact") => {
                if msg["target"]["name"] == crate::PROGRAM {
                    if msg["target"]["kind"]
                        .as_array()
                        .is_some_and(|kinds| kinds.iter().any(|k| k == "bin"))
                        && let Some(exe) = msg["executable"].as_str()
                    {
                        self.executable = Some(PathBuf::from(exe));
                    }
                    if msg["fresh"].as_bool() == Some(false) {
                        self.recompiled_program = true;
                    }
                }
                if let Some(files) = msg["filenames"].as_array() {
                    for file in files.iter().filter_map(|v| v.as_str()) {
                        self.record_path(Path::new(file));
                    }
                }
                if let Some(exe) = msg["executable"].as_str() {
                    self.record_path(Path::new(exe));
                }
            }
            Some("build-script-executed") => {
                if let Some(out_dir) = msg["out_dir"].as_str() {
                    self.record_path(Path::new(out_dir));
                }
            }
            _ => {}
        }
    }

    fn record_path(&mut self, path: &Path) {
        let parts: Vec<String> = path
            .components()
            .filter_map(|c| c.as_os_str().to_str().map(str::to_owned))
            .collect();
        for (i, part) in parts.iter().enumerate() {
            if part != UPDATE_PROFILE {
                continue;
            }
            match parts.get(i + 1).map(String::as_str) {
                Some("build") => {
                    if let (Some(pkg), Some(hash)) = (parts.get(i + 2), parts.get(i + 3))
                        && is_unit_hash(hash)
                    {
                        self.live_units
                            .entry(pkg.clone())
                            .or_default()
                            .insert(hash.clone());
                        self.live_hashes.insert(hash.clone());
                    } else if let Some(legacy) = parts.get(i + 2)
                        && let Some(hash) = trailing_unit_hash(legacy)
                    {
                        self.live_hashes.insert(hash.to_owned());
                    }
                }
                Some("deps") => {
                    if let Some(file) = parts.get(i + 2)
                        && let Some(hash) = trailing_unit_hash(file)
                    {
                        self.live_hashes.insert(hash.to_owned());
                    }
                }
                _ => {}
            }
        }
    }
}

fn is_unit_hash(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Extracts a 16-hex-char Cargo metadata hash from a legacy artifact name such as
/// `libgstreamer-1f92cfc38d412881.rlib` or `ring-227512ee8fa2b616`.
fn trailing_unit_hash(name: &str) -> Option<&str> {
    let stem = name.split('.').next()?;
    let (_, hash) = stem.rsplit_once('-')?;
    is_unit_hash(hash).then_some(hash)
}

/// Newest modification time of `path` or any immediate child (including
/// `fingerprint/invoked.timestamp` when present), used so files written by the
/// current build are never pruned.
fn recent_mtime(path: &Path) -> Option<SystemTime> {
    let mut newest = fs::metadata(path).ok().and_then(|m| m.modified().ok());
    if let Ok(invoked) =
        fs::metadata(path.join("fingerprint").join("invoked.timestamp")).and_then(|m| m.modified())
    {
        newest = Some(newest.map_or(invoked, |cur| cur.max(invoked)));
    }
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
                newest = Some(newest.map_or(modified, |cur| cur.max(modified)));
            }
        }
    }
    newest
}

/// Removes stale historical unit hashes, obsolete dependency crates, obsolete
/// profile directories, and old incremental caches left behind in
/// `target/update/build/` after previous `Cargo.lock` or `rustc` updates.
/// Keeps all live dependencies and the current incremental cache warm so the
/// next one-commit update stays fast without unbounded SSD growth.
fn prune_stale_update_artifacts(
    target: &Path,
    artifacts: &BuildArtifacts,
    build_started: SystemTime,
) {
    let cutoff = build_started
        .checked_sub(Duration::from_secs(2))
        .unwrap_or(SystemTime::UNIX_EPOCH);

    // 1. Remove obsolete profile directories (e.g. an old `release/` profile).
    if let Ok(entries) = fs::read_dir(target) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() && name != UPDATE_PROFILE && !name.starts_with('.') {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }

    let release = target.join(UPDATE_PROFILE);
    if !release.is_dir() {
        return;
    }

    // 2. Prune Cargo's per-package build-dir layout (`build/<pkg>/<hash>`) and
    //    legacy build-script directories (`build/<pkg>-<hash>`).
    if (!artifacts.live_units.is_empty() || !artifacts.live_hashes.is_empty())
        && let Ok(entries) = fs::read_dir(release.join("build"))
    {
        for entry in entries.flatten() {
            let pkg_path = entry.path();
            if !pkg_path.is_dir() {
                continue;
            }
            let pkg_name = entry.file_name().to_string_lossy().into_owned();
            if let Some(hash) = trailing_unit_hash(&pkg_name) {
                if !artifacts.live_hashes.is_empty()
                    && !artifacts.live_hashes.contains(hash)
                    && recent_mtime(&pkg_path).is_none_or(|t| t < cutoff)
                {
                    let _ = fs::remove_dir_all(&pkg_path);
                }
                continue;
            }
            if artifacts.live_units.is_empty() {
                continue;
            }
            let Some(live_for_pkg) = artifacts.live_units.get(&pkg_name) else {
                // Package is no longer in the build graph at all.
                let touched_now = fs::read_dir(&pkg_path).ok().is_some_and(|subs| {
                    subs.flatten()
                        .any(|s| recent_mtime(&s.path()).is_some_and(|t| t >= cutoff))
                });
                if !touched_now {
                    let _ = fs::remove_dir_all(&pkg_path);
                }
                continue;
            };
            // Keep the newest build-script binary hash if Cargo's JSON stream
            // omitted a fresh custom-build unit for this package.
            let mut build_script_hashes: Vec<(SystemTime, PathBuf, String)> = Vec::new();
            let mut other_stale: Vec<PathBuf> = Vec::new();
            let mut saw_live_build_script = false;
            if let Ok(subs) = fs::read_dir(&pkg_path) {
                for sub in subs.flatten() {
                    let hash_path = sub.path();
                    if !hash_path.is_dir() {
                        continue;
                    }
                    let hash = sub.file_name().to_string_lossy().into_owned();
                    if !is_unit_hash(&hash) {
                        continue;
                    }
                    let is_build_script = fs::read_dir(hash_path.join("fingerprint"))
                        .ok()
                        .is_some_and(|fps| {
                            fps.flatten().any(|f| {
                                let n = f.file_name().to_string_lossy().into_owned();
                                n.starts_with("build-script-") && n.ends_with(".json")
                            })
                        });
                    if live_for_pkg.contains(&hash) {
                        if is_build_script {
                            saw_live_build_script = true;
                        }
                        continue;
                    }
                    let mtime = recent_mtime(&hash_path).unwrap_or(SystemTime::UNIX_EPOCH);
                    if mtime >= cutoff {
                        continue;
                    }
                    if is_build_script {
                        build_script_hashes.push((mtime, hash_path, hash));
                    } else {
                        other_stale.push(hash_path);
                    }
                }
            }
            for stale in other_stale {
                let _ = fs::remove_dir_all(stale);
            }
            if !build_script_hashes.is_empty() {
                build_script_hashes.sort_by_key(|entry| std::cmp::Reverse(entry.0));
                let skip = usize::from(!saw_live_build_script);
                for (_, stale, _) in build_script_hashes.into_iter().skip(skip) {
                    let _ = fs::remove_dir_all(stale);
                }
            }
        }
    }

    // 3. Prune legacy `deps/` and `.fingerprint/` entries whose unit hash is no
    //    longer part of the build.
    if !artifacts.live_hashes.is_empty() {
        for dir in ["deps", ".fingerprint"] {
            let Ok(entries) = fs::read_dir(release.join(dir)) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(hash) = trailing_unit_hash(&name) else {
                    continue;
                };
                if artifacts.live_hashes.contains(hash) {
                    continue;
                }
                let path = entry.path();
                if recent_mtime(&path).is_some_and(|t| t >= cutoff) {
                    continue;
                }
                if path.is_dir() {
                    let _ = fs::remove_dir_all(&path);
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    // 4. Prune stale `incremental/<crate>-<hash>` directories. Keep at most
    //    two newest per crate prefix (e.g. lib + bin for `computer_link`), and
    //    when this crate was recompiled, drop any older than `cutoff`.
    if let Ok(entries) = fs::read_dir(release.join("incremental")) {
        let mut by_prefix: HashMap<String, Vec<(SystemTime, PathBuf)>> = HashMap::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((prefix, _)) = name.rsplit_once('-') else {
                continue;
            };
            let mtime = recent_mtime(&path).unwrap_or(SystemTime::UNIX_EPOCH);
            by_prefix
                .entry(prefix.to_owned())
                .or_default()
                .push((mtime, path));
        }
        let crate_name = crate::PROGRAM.replace('-', "_");
        for (prefix, mut dirs) in by_prefix {
            dirs.sort_by_key(|entry| std::cmp::Reverse(entry.0));
            let max_keep = if prefix == crate_name { 2 } else { 1 };
            let any_fresh_this_build = dirs.iter().any(|(t, _)| *t >= cutoff);
            for (idx, (mtime, path)) in dirs.into_iter().enumerate() {
                let stale_after_recompile =
                    artifacts.recompiled_program && any_fresh_this_build && mtime < cutoff;
                if idx >= max_keep || stale_after_recompile {
                    let _ = fs::remove_dir_all(path);
                }
            }
        }
    }
}

fn run_cargo_build(
    src: &Path,
    target: &Path,
    commit: &str,
    output: &Output,
    deadline: Option<Instant>,
) -> Result<(PathBuf, BuildArtifacts)> {
    let cargo = cargo().context("cargo is not installed. Install Rust from https://rustup.rs")?;
    let mut command = Command::new(cargo);
    // The launcher builds in the background, perhaps while this computer
    // hosts or plays something, so its build gets what CPU is spare.
    let background = matches!(output, Output::Lines(_));
    if background {
        low_priority(&mut command);
    }
    if std::env::var_os("CARGO_BUILD_JOBS").is_none() {
        let (total_mib, free_mib) = crate::hardware::memory_mib();
        let jobs = update_build_jobs(
            background,
            total_mib,
            free_mib,
            crate::budget::Machine::here().build_jobs(),
        );
        if let Some(jobs) = jobs {
            command.env("CARGO_BUILD_JOBS", jobs.to_string());
        }
    }
    command
        .args(cargo_build_args())
        // Stderr is captured for recovery even when the caller has a terminal.
        .arg("--color=never")
        .current_dir(src)
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_BUILD_BUILD_DIR", target)
        .stdin(Stdio::null());
    #[cfg(target_os = "macos")]
    augment_macos_build_path(&mut command);
    #[cfg(windows)]
    let _pause = crate::update_pause::attach(&mut command, src);
    let (status, artifacts, first_error) = if let Some(deadline) = deadline {
        let timeout = deadline.saturating_duration_since(Instant::now());
        ensure!(!timeout.is_zero(), "update build time limit reached");
        let (status, stdout, stderr) =
            capture_timed(&mut command, timeout).context("waiting for cargo")?;
        (
            status,
            cargo_build_artifacts(stdout)?,
            cargo_errors(stderr, output),
        )
    } else {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not start cargo")?;
        let stdout = child.stdout.take().context("missing cargo output")?;
        let (artifacts, first_error) = std::thread::scope(|scope| {
            let reader = child
                .stderr
                .take()
                .map(|stderr| scope.spawn(|| cargo_errors(BufReader::new(stderr), output)));
            let artifacts = cargo_build_artifacts(BufReader::new(stdout));
            (
                artifacts,
                reader.and_then(|reader| reader.join().ok().flatten()),
            )
        });
        (child.wait()?, artifacts?, first_error)
    };
    if !status.success() {
        match first_error {
            Some(error) => bail!("{} failed to build: {error}", short(commit)),
            None => bail!(
                "{} failed to build. See cargo's output above. Run `cl update` to try again",
                short(commit)
            ),
        }
    }
    let exe = artifacts
        .executable
        .clone()
        .context("cargo did not report the built program")?;
    Ok((exe, artifacts))
}

/// Whether `exe --version` names `commit` (full or short form).
fn binary_reports_commit(exe: &Path, commit: &str) -> bool {
    let mut command = Command::new(exe);
    command.arg("--version").stdin(Stdio::null());
    hide_console(&mut command);
    let Ok((status, mut stdout, _)) = capture_timed(&mut command, Duration::from_secs(5)) else {
        return false;
    };
    let mut version = String::new();
    status.success()
        && stdout.read_to_string(&mut version).is_ok()
        && version_mentions_commit(&version, commit)
}

fn version_mentions_commit(version: &str, commit: &str) -> bool {
    version
        .trim_end()
        .strip_suffix(')')
        .and_then(|version| version.rsplit_once(" ("))
        .is_some_and(|(_, reported)| reported == commit || reported == short(commit))
}

fn cargo_build_artifacts(stdout: impl BufRead) -> io::Result<BuildArtifacts> {
    let mut artifacts = BuildArtifacts::default();
    for message in stdout.lines() {
        artifacts.record_message(&message?);
    }
    Ok(artifacts)
}

fn cargo_errors(stderr: impl BufRead, output: &Output) -> Option<String> {
    let mut first_error = None;
    for bytes in stderr.split(b'\n').map_while(Result::ok) {
        let text = String::from_utf8_lossy(bytes.strip_suffix(b"\r").unwrap_or(&bytes));
        if text.starts_with("error: linking with `")
            || (first_error.is_none() && text.starts_with("error"))
        {
            first_error = Some(text.to_string());
        }
        match output {
            Output::Terminal => {
                let _ = writeln!(io::stderr(), "{text}");
            }
            Output::Lines(progress) => progress(text.into_owned()),
        }
    }
    first_error
}

/// Timed commands use files so any descendant that retains stdout or stderr
/// after the command exits can't keep the updater blocked on a pipe.
fn capture_timed(
    command: &mut Command,
    timeout: Duration,
) -> Result<(ExitStatus, impl BufRead, impl BufRead)> {
    let stdout = tempfile::NamedTempFile::new()?;
    let stderr = tempfile::NamedTempFile::new()?;
    isolate_process(command);
    let mut child = command
        .stdout(stdout.reopen()?)
        .stderr(stderr.reopen()?)
        .spawn()?;
    let status = wait_for_process(&mut child, timeout)?;
    let stdout = stdout.reopen()?;
    let stderr = stderr.reopen()?;
    let stdout_len = stdout.metadata()?.len();
    let stderr_len = stderr.metadata()?.len();
    Ok((
        status,
        BufReader::new(stdout.take(stdout_len)),
        BufReader::new(stderr.take(stderr_len)),
    ))
}

/// A timed command can spawn compilers, linkers or setup helpers.
fn isolate_process(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = command;
}

/// macOS GUI launches inherit a minimal `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`)
/// that misses Homebrew (`pkg-config`) and `~/.cargo/bin`. Prepend standard
/// tool locations when missing so `cargo build` can locate GStreamer.
#[cfg(target_os = "macos")]
fn augment_macos_build_path(command: &mut Command) {
    let current = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&current).collect();
    let mut extra = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        extra.insert(0, PathBuf::from(home).join(".cargo/bin"));
    }
    let mut changed = false;
    for dir in extra.into_iter().rev() {
        if dir.is_dir() && !dirs.iter().any(|existing| existing == &dir) {
            dirs.insert(0, dir);
            changed = true;
        }
    }
    if changed && let Ok(joined) = std::env::join_paths(dirs) {
        command.env("PATH", joined);
    }
}

fn wait_for_process(child: &mut Child, timeout: Duration) -> Result<ExitStatus> {
    #[cfg(windows)]
    let job = {
        use std::os::windows::io::AsRawHandle;
        match crate::hosting::Job::new().and_then(|job| {
            job.assign_handle(child.as_raw_handle())?;
            Ok(job)
        }) {
            Ok(job) => job,
            Err(e) => {
                // Short-lived commands can exit before Windows assigns the job.
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
    };
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            // Setup starts services that are meant to outlive it.
            #[cfg(windows)]
            job.release()?;
            return Ok(status);
        }
        if Instant::now() >= deadline {
            #[cfg(unix)]
            // SAFETY: the child is the leader of this process group and has
            // not been reaped, so its PID can't have been reused.
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            #[cfg(windows)]
            drop(job);
            let _ = child.kill();
            let _ = child.wait();
            bail!("process timed out after {} s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Starts `command` without a console window on Windows. The launcher has
/// no console, so a console program it starts would otherwise open a new
/// terminal window, perhaps over a game.
fn hide_console(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

/// `BELOW_NORMAL_PRIORITY_CLASS`. Not `IDLE_PRIORITY_CLASS` (`0x40`).
#[cfg(windows)]
const UPDATE_PRIORITY_CLASS: u32 = 0x0000_4000;

/// Lowers the priority of `command` and everything it starts. On Windows it
/// also hides the console window, which the programs cargo starts share.
fn low_priority(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setpriority is async-signal-safe, so it may run after fork.
        unsafe {
            command.pre_exec(|| {
                libc::setpriority(libc::PRIO_PROCESS, 0, 10);
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Below normal, which the compilers cargo starts inherit. Idle
        // priority only runs when the system is idle, so a browser stalls
        // the update. Below normal still loses to a game.
        // creation_flags replaces the flags, so this includes hide_console's.
        command.creation_flags(UPDATE_PRIORITY_CLASS | crate::CREATE_NO_WINDOW);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = command;
}

/// Puts the private worktree at `commit`, creating it if needed.
fn checkout(git: &Git, src: &Path, commit: &str) -> Result<()> {
    if src.join(".git").is_file() {
        let head = git.run(src, &["rev-parse".as_ref(), "HEAD".as_ref()]);
        // Checking out the same commit again would rerun build.rs and
        // relink, so leave a current worktree alone.
        if head.as_deref().ok() == Some(commit) {
            mark_update_commit(src, commit)?;
            return Ok(());
        }
        let args = ["checkout", "--quiet", "--detach", "--force", commit];
        let args: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_ref()).collect();
        if git.run(src, &args).is_ok() {
            mark_update_commit(src, commit)?;
            return Ok(());
        }
    }
    // Missing or broken, for example after `cargo clean`: make it again.
    if src.exists() {
        fs::remove_dir_all(src).with_context(|| format!("could not remove {}", src.display()))?;
    }
    git.git(&["worktree", "prune"])?;
    let parent = src.parent().context("missing update folder")?;
    fs::create_dir_all(parent)?;
    git.run(
        &git.repo,
        &[
            "worktree".as_ref(),
            "add".as_ref(),
            "--quiet".as_ref(),
            "--detach".as_ref(),
            src.as_os_str(),
            commit.as_ref(),
        ],
    )?;
    mark_update_commit(src, commit)?;
    Ok(())
}

/// Stamp the worktree commit for `build.rs` (`cargo:rerun-if-changed`).
fn mark_update_commit(src: &Path, commit: &str) -> Result<()> {
    let path = src.join(".computer-link-commit");
    if fs::read(&path).is_ok_and(|bytes| bytes == commit.as_bytes()) {
        return Ok(());
    }
    crate::settings::atomic_write(&path, |file| {
        file.write_all(commit.as_bytes())?;
        Ok(())
    })
}

/// The program path in a cargo `compiler-artifact` message for [`crate::PROGRAM`].
#[cfg(test)]
fn artifact(message: &str) -> Option<PathBuf> {
    let mut artifacts = BuildArtifacts::default();
    artifacts.record_message(message);
    artifacts.executable
}

fn cargo() -> Option<PathBuf> {
    crate::config::find_program("cargo").or_else(|| {
        let home = std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".cargo")))?;
        let exe = home
            .join("bin")
            .join(if cfg!(windows) { "cargo.exe" } else { "cargo" });
        exe.is_file().then_some(exe)
    })
}

/// The programs an update replaces: the one running, and on Linux and macOS the
/// per-user copy that the terminal command and background host run.
fn targets() -> Result<Vec<PathBuf>> {
    let exe = std::env::current_exe().context("cannot find the Computer Link program")?;
    #[cfg(unix)]
    let exe = fs::canonicalize(&exe)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let installed = crate::hosting::binary_path().ok();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let installed = None;
    Ok(targets_for(exe, installed))
}

fn targets_for(running: PathBuf, installed: Option<PathBuf>) -> Vec<PathBuf> {
    let mut targets = vec![running];
    if let Some(installed) = installed
        && installed.is_file()
        && fs::canonicalize(&installed).is_ok_and(|path| path != targets[0])
    {
        targets.push(installed);
    }
    targets
}

/// Replaces `target` with a copy of `new`. A running program keeps its old
/// file, so open session windows and the background host carry on.
#[cfg(unix)]
pub(crate) fn install(new: &Path, target: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    crate::settings::atomic_write(target, |out| {
        io::copy(&mut File::open(new)?, out)?;
        out.set_permissions(fs::Permissions::from_mode(0o755))?;
        Ok(())
    })
}

#[cfg(not(windows))]
fn write_previous_backup(target: &Path, previous: &Path) -> Result<()> {
    crate::settings::atomic_write(previous, |file| {
        io::copy(&mut File::open(target)?, file)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        file.sync_all()?;
        Ok(())
    })
}

/// Windows refuses `MoveFileExW(REPLACE_EXISTING)` with `Access is denied`
/// (os error 5) when antivirus, an indexer, or a still-open handle holds the
/// destination `.previous` copy. Retry briefly, clear read-only, and if the
/// old backup is still locked move it aside to `.previous.old*` (cleaned up on
/// the next update) before persisting the new backup.
#[cfg(windows)]
fn write_previous_backup(target: &Path, previous: &Path) -> Result<()> {
    let dir = previous.parent().context("missing parent directory")?;
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    io::copy(&mut File::open(target)?, temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    let mut temp = temp.into_temp_path();

    for delay_ms in [50u64, 150, 300] {
        match temp.persist(previous) {
            Ok(()) => return Ok(()),
            Err(err) if err.error.kind() == io::ErrorKind::PermissionDenied => {
                temp = err.path;
                clear_readonly(previous);
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            Err(err) => {
                return Err(err).with_context(|| format!("could not write {}", previous.display()));
            }
        }
    }

    match temp.persist(previous) {
        Ok(()) => Ok(()),
        Err(err) if err.error.kind() == io::ErrorKind::PermissionDenied && previous.exists() => {
            temp = err.path;
            let aside = move_aside_slot(previous)?;
            fs::rename(previous, &aside)
                .with_context(|| format!("could not move aside {}", previous.display()))?;
            if let Err(persist_err) = temp.persist(previous) {
                let _ = fs::rename(&aside, previous);
                return Err(persist_err)
                    .with_context(|| format!("could not write {}", previous.display()));
            }
            Ok(())
        }
        Err(err) => Err(err).with_context(|| format!("could not write {}", previous.display())),
    }
}

#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly(path: &Path) {
    // Windows-only: clears FILE_ATTRIBUTE_READONLY (does not change Unix mode bits).
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

#[cfg(windows)]
fn move_aside_slot(target: &Path) -> Result<PathBuf> {
    (0..10)
        .map(|n| {
            with_suffix(
                target,
                &if n == 0 {
                    ".old".to_string()
                } else {
                    format!(".old-{n}")
                },
            )
        })
        .find(|path| !path.exists() || fs::remove_file(path).is_ok())
        .context("too many old copies are still running")
}

/// Windows can't overwrite a running program, but it can rename one. The
/// old copy moves aside to `computer-link.exe.old` and a later update deletes it.
#[cfg(windows)]
pub(crate) fn install(new: &Path, target: &Path) -> Result<()> {
    let staged = with_suffix(target, ".new");
    fs::copy(new, &staged)?;
    let aside = move_aside_slot(target)?;
    if let Err(e) = fs::rename(target, &aside) {
        let _ = fs::remove_file(&staged);
        return Err(e.into());
    }
    if let Err(e) = fs::rename(&staged, target) {
        let _ = fs::rename(&aside, target);
        return Err(e.into());
    }
    Ok(())
}

#[cfg(windows)]
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// Deletes copies an earlier update moved aside, once they have exited.
/// Returns `true` if any matching leftover file could not be removed yet
/// (for example because an older process is still exiting).
#[cfg(windows)]
fn remove_old_copies(target: &Path) -> bool {
    let (Some(dir), Some(name)) = (target.parent(), target.file_name()) else {
        return false;
    };
    let name = name.to_string_lossy();
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut remaining = false;
    for entry in entries.flatten() {
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if let Some(rest) = file.strip_prefix(name.as_ref())
            && (rest.starts_with(".old") || rest == ".new" || rest.starts_with(".previous.old"))
            && fs::remove_file(entry.path()).is_err()
        {
            remaining = true;
        }
    }
    remaining
}

/// Best-effort cleanup of stale Windows update copies next to the running
/// executable. Returns `true` if any leftover file is still locked by an
/// exiting process and should be retried on a later tick.
pub(crate) fn prune_old_copies() -> bool {
    #[cfg(windows)]
    {
        std::env::current_exe()
            .ok()
            .is_some_and(|exe| remove_old_copies(&exe))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// The background host restarts onto the new version by itself, but only
/// once nobody is connected, so it may run the previous one for a while.
#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn host_note() {}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn host_note() {
    let active = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .and_then(|runtime| runtime.block_on(crate::hosting::status()).ok())
        .is_some_and(|state| state.active());
    if active {
        println!("       The background host restarts on the new version by itself once");
        println!("       nobody is connected to this computer, so sessions carry on.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_error_counts_as_a_link_failure_and_a_compile_error_does_not() {
        let link = anyhow::anyhow!(
            "f9b8329 failed to build: error: linking with `link.exe` failed: exit code: 1120"
        );
        let compile = anyhow::anyhow!("f9b8329 failed to build: error[E0425]: cannot find value");
        assert!(is_link_failure(&link));
        assert!(!is_link_failure(&compile));
    }

    #[test]
    fn cargo_output_keeps_the_link_error_and_reports_progress() {
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = lines.clone();
        let output = Output::Lines(Arc::new(move |line| log.lock().unwrap().push(line)));
        let stderr =
            "Compiling computer-link\nerror: earlier diagnostic\nerror: linking with `cc` failed\n";
        assert_eq!(
            cargo_errors(stderr.as_bytes(), &output).as_deref(),
            Some("error: linking with `cc` failed")
        );
        assert_eq!(lines.lock().unwrap().len(), 3);
    }

    #[test]
    fn an_unchanged_commit_stamp_keeps_its_timestamp() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(".computer-link-commit");
        mark_update_commit(dir.path(), "first")?;
        File::options()
            .write(true)
            .open(&path)?
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000))?;
        let modified = fs::metadata(&path)?.modified()?;

        mark_update_commit(dir.path(), "first")?;
        assert_eq!(fs::metadata(&path)?.modified()?, modified);
        mark_update_commit(dir.path(), "second")?;
        assert_eq!(fs::read(&path)?, b"second");
        assert_ne!(fs::metadata(&path)?.modified()?, modified);
        Ok(())
    }

    #[test]
    fn fetch_migrates_a_clone_that_only_tracks_master_without_touching_fetch_head() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let remote = dir.path().join("remote");
        let clone = dir.path().join("clone");
        fs::create_dir(&remote)?;
        fs::create_dir(&clone)?;
        let remote = Git::find(&remote)?;
        let clone = Git::find(&clone)?;
        remote.git(&["init", "--initial-branch=master"])?;
        remote.git(&[
            "-c",
            "user.name=Update test",
            "-c",
            "user.email=update@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "commit",
            "--allow-empty",
            "-m",
            "initial commit",
        ])?;
        remote.git(&["branch", "main"])?;
        clone.git(&["init"])?;
        clone.run(
            &clone.repo,
            &[
                "remote".as_ref(),
                "add".as_ref(),
                "-t".as_ref(),
                "master".as_ref(),
                REMOTE.as_ref(),
                remote.repo.as_os_str(),
            ],
        )?;
        clone.git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/master",
        ])?;
        let fetch_head = clone.repo.join(".git").join("FETCH_HEAD");
        fs::write(&fetch_head, b"earlier fetch")?;

        assert_eq!(clone.fetch_default()?, "main");
        assert_eq!(clone.default_branch(), "main");
        assert_eq!(clone.rev_parse("origin/main")?, remote.rev_parse("main")?);
        assert_eq!(fs::read(fetch_head)?, b"earlier fetch");
        Ok(())
    }

    #[test]
    fn wiping_removes_this_packages_cache_and_keeps_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join(UPDATE_PROFILE);
        let ours = [
            "build/computer-link/1a2b3c4d/fingerprint",
            "build/computer-link/5e6f7a8b/out",
            "build/computer-link-1a2b3c4d5e6f7081",
            ".fingerprint/computer-link-1a2b3c4d5e6f7081",
            "incremental/computer_link-2ncbjc8kxiwog",
            "deps/libcomputer_link-597c7989a7f078b7.rlib",
            "deps/computer_link-597c7989a7f078b7.exe",
        ];
        let theirs = [
            "build/computer-link-linked-apps/1a2b3c4d/out",
            "build/computer-link-bad/1a2b3c4d/out",
            "build/computer-link-linked-apps-1a2b3c4d5e6f7081",
            "incremental/serde_json-0f1e2d3c",
            "deps/libserde_json-597c7989a7f078b7.rlib",
        ];
        for path in ours.iter().chain(&theirs) {
            let path = release.join(path);
            if path.extension().is_some() {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, b"").unwrap();
            } else {
                fs::create_dir_all(path).unwrap();
            }
        }
        wipe_program_artifacts(dir.path());
        for path in ours {
            assert!(!release.join(path).exists(), "{path} should be wiped");
        }
        for path in theirs {
            assert!(release.join(path).exists(), "{path} should be kept");
        }
    }

    /// Setup starts the phone power service, which keeps running. On Windows
    /// it used to inherit setup's output pipe, so the update never finished.
    #[test]
    fn a_service_setup_leaves_running_does_not_hold_up_the_update() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let (exe, script) = (
            dir.path().join("setup"),
            "#!/bin/sh\necho done\nsleep 20 &\n",
        );
        #[cfg(windows)]
        let (exe, script) = (
            dir.path().join("setup.cmd"),
            "@echo off\r\necho done\r\nstart /b ping -n 20 127.0.0.1\r\nexit /b 0\r\n",
        );
        fs::write(&exe, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let output = Output::Lines(Arc::new({
            let lines = lines.clone();
            move |line: String| lines.lock().unwrap().push(line.trim().to_owned())
        }));
        let started = Instant::now();
        reconfigure(&exe, &output);
        assert!(started.elapsed() < Duration::from_secs(10), "still waiting");
        assert!(lines.lock().unwrap().contains(&"done".to_owned()));
    }

    #[test]
    fn only_a_known_other_commit_differs() {
        assert!(!differs(None));
        if let Some(ours) = commit() {
            assert!(!differs(Some(ours)));
            assert!(differs(Some("0000000000000000000000000000000000000000")));
        } else {
            assert!(differs(Some("d556341")));
        }
    }

    #[test]
    fn update_builds_use_the_incremental_profile() {
        let args = cargo_build_args();
        assert_eq!(args[0], "build");
        assert_eq!(args[1], "--profile");
        assert_eq!(args[2], UPDATE_PROFILE);
        assert_eq!(UPDATE_PROFILE, "release-update");
        assert!(!args.contains(&"--release"));
        assert!(args.contains(&"--locked"));
        let toml = include_str!("../Cargo.toml");
        let profile = toml
            .split("[profile.release-update]")
            .nth(1)
            .expect("Cargo.toml defines [profile.release-update]");
        let body = profile.split("\n[").next().unwrap();
        assert!(body.contains("inherits = \"release\""));
        assert!(body.contains("incremental = true"));
        assert!(body.contains("debug = false"));
    }

    #[test]
    fn setup_runs_only_after_an_update_relaunch() {
        assert!(!setup_after_update(None));
        assert!(setup_after_update(Some(
            "274eecc641775ce8439a99d0d543eb963f1500fb"
        )));
    }

    #[test]
    fn plans_only_forward_updates() {
        let launch = Mode::Launch;
        assert_eq!(plan("a", "a", true, None, launch), Plan::Current);
        assert_eq!(plan("a", "b", false, None, launch), Plan::Ahead);
        assert_eq!(plan("a", "b", true, None, launch), Plan::Build);
        assert_eq!(plan("a", "b", true, Some("c"), launch), Plan::Build);
    }

    #[test]
    fn a_failed_build_waits_for_a_new_commit_or_an_update() {
        assert_eq!(
            plan("a", "b", true, Some("b"), Mode::Launch),
            Plan::FailedBefore
        );
        assert_eq!(plan("a", "b", true, Some("b"), Mode::Now), Plan::Build);
    }

    #[test]
    fn force_reinstalls_only_the_current_commit() {
        assert!(should_install(Plan::Build, false));
        assert!(should_install(Plan::Build, true));
        assert!(!should_install(Plan::Current, false));
        assert!(should_install(Plan::Current, true));
        assert!(!should_install(Plan::Ahead, true));
        assert!(!should_install(Plan::FailedBefore, true));
    }

    #[test]
    fn finds_the_built_program_in_cargo_messages() {
        let bin = r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"computer-link"},"executable":"/t/release/computer-link","fresh":true}"#;
        assert_eq!(
            artifact(bin),
            Some(PathBuf::from("/t/release/computer-link"))
        );
        let lib = r#"{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"quinn"},"executable":null}"#;
        assert_eq!(artifact(lib), None);
        let test = r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"other"},"executable":"/t/other"}"#;
        assert_eq!(artifact(test), None);
        assert_eq!(
            artifact(r#"{"reason":"build-finished","success":true}"#),
            None
        );
        assert_eq!(artifact("not json"), None);
    }

    #[test]
    fn pruning_update_cache_removes_stale_hashes_and_keeps_live_build() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path();
        let release = target.join(UPDATE_PROFILE);
        let old_time = SystemTime::now() - Duration::from_secs(3600);
        let build_started = SystemTime::now() + Duration::from_secs(10);

        let create_old_file = |rel: &str| -> Result<PathBuf> {
            let path = target.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let file = File::create(&path)?;
            file.set_modified(old_time)?;
            Ok(path)
        };

        // Obsolete profile directory and tag file.
        create_old_file("release/computer-link")?;
        create_old_file("CACHEDIR.TAG")?;

        // New build-dir layout: live + stale hashes, plus a removed crate.
        let live_gst = create_old_file(
            "release-update/build/gstreamer/1f92cfc38d412881/out/libgstreamer-1f92cfc38d412881.rlib",
        )?;
        create_old_file(
            "release-update/build/gstreamer/4af0320105a41114/out/libgstreamer-4af0320105a41114.rlib",
        )?;
        create_old_file("release-update/build/removed-crate/aaaaaaaaaaaaaaaa/out/libremoved.rlib")?;
        // Build script omitted from JSON: newest should stay, older should be removed.
        create_old_file(
            "release-update/build/ring/1111111111111111/fingerprint/build-script-build-script-build.json",
        )?;
        create_old_file(
            "release-update/build/ring/1111111111111111/fingerprint/invoked.timestamp",
        )?;
        create_old_file(
            "release-update/build/ring/2222222222222222/fingerprint/build-script-build-script-build.json",
        )?;
        let newer_ts = create_old_file(
            "release-update/build/ring/2222222222222222/fingerprint/invoked.timestamp",
        )?;
        File::options()
            .write(true)
            .open(&newer_ts)?
            .set_modified(build_started - Duration::from_secs(5))?;
        let live_ring_run = create_old_file("release-update/build/ring/3333333333333333/out/x")?;

        // Legacy layout files.
        let live_dep = create_old_file("release-update/deps/libfoo-1234567890abcdef.rlib")?;
        create_old_file("release-update/deps/libfoo-fedcba0987654321.rlib")?;
        create_old_file("release-update/deps/unhashed.txt")?;
        create_old_file("release-update/.fingerprint/foo-1234567890abcdef/lib-foo")?;
        create_old_file("release-update/.fingerprint/foo-fedcba0987654321/lib-foo")?;
        create_old_file("release-update/build/bar-1234567890abcdef/out/x")?;
        create_old_file("release-update/build/bar-fedcba0987654321/out/x")?;

        // Incremental caches: 1 fresh + 2 stale for computer_link.
        create_old_file("release-update/incremental/computer_link-old1/s-1/dep-graph.bin")?;
        create_old_file("release-update/incremental/computer_link-old2/s-2/dep-graph.bin")?;
        let live_inc =
            target.join("release-update/incremental/computer_link-new1/s-3/dep-graph.bin");
        fs::create_dir_all(live_inc.parent().unwrap())?;
        let live_inc_file = File::create(&live_inc)?;
        live_inc_file.set_modified(build_started + Duration::from_secs(1))?;
        let live_inc_lock = target.join("release-update/incremental/computer_link-new1/s-3.lock");
        File::create(&live_inc_lock)?.set_modified(build_started + Duration::from_secs(1))?;

        let mut artifacts = BuildArtifacts::default();
        let json = format!(
            concat!(
                "{{\"reason\":\"compiler-artifact\",\"target\":{{\"kind\":[\"lib\"],\"name\":\"gstreamer\"}},\"filenames\":[{}],\"fresh\":true}}\n",
                "{{\"reason\":\"compiler-artifact\",\"target\":{{\"kind\":[\"lib\"],\"name\":\"foo\"}},\"filenames\":[{}],\"fresh\":true}}\n",
                "{{\"reason\":\"build-script-executed\",\"out_dir\":{}}}\n",
                "{{\"reason\":\"compiler-artifact\",\"target\":{{\"kind\":[\"bin\"],\"name\":\"computer-link\"}},\"executable\":{},\"filenames\":[],\"fresh\":false}}\n",
            ),
            serde_json::to_string(&live_gst.to_string_lossy())?,
            serde_json::to_string(&live_dep.to_string_lossy())?,
            serde_json::to_string(&live_ring_run.parent().unwrap().to_string_lossy())?,
            serde_json::to_string(&release.join("computer-link").to_string_lossy())?,
        );
        for line in json.lines() {
            artifacts.record_message(line);
        }

        prune_stale_update_artifacts(target, &artifacts, build_started);

        assert!(!target.join("release").exists());
        assert!(target.join("CACHEDIR.TAG").exists());
        assert!(live_gst.exists());
        assert!(!release.join("build/gstreamer/4af0320105a41114").exists());
        assert!(!release.join("build/removed-crate").exists());
        assert!(!release.join("build/ring/1111111111111111").exists());
        assert!(release.join("build/ring/2222222222222222").exists());
        assert!(release.join("build/ring/3333333333333333").exists());
        assert!(live_dep.exists());
        assert!(!release.join("deps/libfoo-fedcba0987654321.rlib").exists());
        assert!(release.join("deps/unhashed.txt").exists());
        assert!(release.join(".fingerprint/foo-1234567890abcdef").exists());
        assert!(!release.join(".fingerprint/foo-fedcba0987654321").exists());
        assert!(release.join("build/bar-1234567890abcdef").exists());
        assert!(!release.join("build/bar-fedcba0987654321").exists());
        assert!(live_inc.exists());
        assert!(!release.join("incremental/computer_link-old1").exists());
        assert!(!release.join("incremental/computer_link-old2").exists());
        Ok(())
    }

    #[test]
    fn pruning_update_cache_does_nothing_when_json_reported_no_units() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let release = dir.path().join(UPDATE_PROFILE);
        let kept = release.join("build/gstreamer/1f92cfc38d412881/out/lib.rlib");
        fs::create_dir_all(kept.parent().unwrap())?;
        fs::write(&kept, b"x")?;

        prune_stale_update_artifacts(
            dir.path(),
            &BuildArtifacts::default(),
            SystemTime::now() + Duration::from_secs(60),
        );

        assert!(kept.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_expired_command_is_killed_and_reaped() -> Result<()> {
        let mut command = Command::new("sleep");
        command.arg("30");
        isolate_process(&mut command);
        let mut child = command.spawn()?;
        let error = wait_for_process(&mut child, Duration::from_millis(50)).unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(child.try_wait()?.is_some());
        Ok(())
    }

    #[test]
    fn last_line_skips_blank_lines() {
        assert_eq!(
            last_line("warning: x\nfatal: unable to access\n\n"),
            "fatal: unable to access"
        );
        assert_eq!(last_line(""), "no details");
    }

    #[cfg(windows)]
    #[test]
    fn install_moves_the_old_program_aside_and_cleans_it_up() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("computer-link.exe");
        let new = dir.path().join("built.exe");
        fs::write(&target, b"old").unwrap();
        fs::write(&new, b"new").unwrap();

        install(&new, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(
            fs::read(dir.path().join("computer-link.exe.old")).unwrap(),
            b"old"
        );
        assert!(!dir.path().join("computer-link.exe.new").exists());

        // An old copy that is still running can't be deleted, so the next
        // update uses another name.
        let busy = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 1;
            fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(dir.path().join("computer-link.exe.old"))
                .unwrap()
        };
        fs::write(&new, b"newer").unwrap();
        install(&new, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"newer");
        assert_eq!(
            fs::read(dir.path().join("computer-link.exe.old-1")).unwrap(),
            b"new"
        );

        drop(busy);
        fs::write(dir.path().join("computer-link.exe.config"), b"keep").unwrap();
        assert!(!remove_old_copies(&target));
        let mut left: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["built.exe", "computer-link.exe", "computer-link.exe.config"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn remove_old_copies_reports_locked_files_and_clears_once_released() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir()?;
        let target = dir.path().join("computer-link.exe");
        let old = dir.path().join("computer-link.exe.old");
        let previous = dir.path().join("computer-link.exe.previous");
        fs::write(&target, b"current")?;
        fs::write(&old, b"old")?;
        fs::write(&previous, b"rollback")?;

        const FILE_SHARE_READ: u32 = 1;
        let busy = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&old)?;
        assert!(
            remove_old_copies(&target),
            "locked .old copy should request a retry"
        );
        assert!(old.exists());
        assert!(previous.exists());

        drop(busy);
        assert!(
            !remove_old_copies(&target),
            "released .old copy should be cleaned up"
        );
        assert!(!old.exists());
        assert!(previous.exists(), ".previous rollback backup must stay");
        Ok(())
    }

    #[test]
    fn notices_a_program_installed_over_this_one() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("computer-link");
        assert!(!Program::at(exe.clone()).replaced(), "no file yet");
        fs::write(&exe, b"old").unwrap();
        let program = Program::at(exe.clone());
        assert!(!program.replaced());

        // Installs write a new file and rename it over the old one.
        let new = dir.path().join("computer-link.new");
        fs::write(&new, b"newer").unwrap();
        fs::rename(&new, &exe).unwrap();
        assert!(program.replaced());

        // A missing file (mid-uninstall, say) is not a new version.
        fs::remove_file(&exe).unwrap();
        assert!(!program.replaced());
    }

    #[test]
    fn cli_version_passes_installed_updater_check() {
        use clap::CommandFactory;

        if let Some(commit) = commit() {
            let version = crate::Cli::command().render_version();
            assert!(version_mentions_commit(&version, commit), "{version}");
        }
    }

    #[test]
    fn successful_install_retains_previous_executable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("app");
        let new = dir.path().join("new");
        fs::write(&target, b"stable")?;
        fs::write(&new, b"next")?;
        guarded_install(&new, std::slice::from_ref(&target), |path| {
            assert_eq!(fs::read(path)?, b"next");
            Ok(())
        })?;
        assert_eq!(fs::read(dir.path().join("app.previous"))?, b"stable");
        assert_eq!(fs::read(target)?, b"next");
        Ok(())
    }

    #[test]
    fn install_outcome_clears_previous_failure_and_health_hides_stale_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        record_install_outcome(dir.path(), "commit-a", &Err(anyhow::anyhow!("boom")));
        let failed = State::read(dir.path());
        assert_eq!(failed.failed.as_deref(), Some("commit-a"));
        assert!(failed.reason.as_deref().is_some_and(|r| r.contains("boom")));

        // Health still reports a failure for a commit that isn't running or installed.
        let reported = build_health(failed, Some("commit-old".into()), false, true);
        assert_eq!(reported.failed.as_deref(), Some("commit-a"));
        assert!(reported.reason.is_some());

        // Health suppresses a stale failure when that commit is already running.
        let suppressed = build_health(
            State::read(dir.path()),
            Some("commit-a".into()),
            false,
            true,
        );
        assert_eq!(suppressed.failed, None);
        assert_eq!(suppressed.reason, None);

        // Recording a successful install clears failed and reason on disk.
        record_install_outcome(dir.path(), "commit-a", &Ok(()));
        let cleared = State::read(dir.path());
        assert_eq!(cleared.installed.as_deref(), Some("commit-a"));
        assert_eq!(cleared.failed, None);
        assert_eq!(cleared.reason, None);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn guarded_install_moves_locked_previous_aside_and_cleans_it_up() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir()?;
        let target = dir.path().join("computer-link.exe");
        let previous = dir.path().join("computer-link.exe.previous");
        let new = dir.path().join("built.exe");
        fs::write(&target, b"v2")?;
        fs::write(&previous, b"v1")?;
        fs::write(&new, b"v3")?;

        // Simulate a process or scanner holding .previous open with delete/rename sharing.
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_DELETE: u32 = 4;
        let busy = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(&previous)?;

        guarded_install(&new, std::slice::from_ref(&target), |path| {
            assert_eq!(fs::read(path)?, b"v3");
            Ok(())
        })?;
        assert_eq!(fs::read(&target)?, b"v3");
        assert_eq!(fs::read(&previous)?, b"v2");

        drop(busy);
        remove_old_copies(&target);
        assert!(!dir.path().join("computer-link.exe.previous.old").exists());
        Ok(())
    }

    #[test]
    fn startup_failure_restores_every_replaced_binary() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let files = [dir.path().join("a"), dir.path().join("b")];
        let new = dir.path().join("new");
        fs::write(&new, b"bad")?;
        for path in &files {
            fs::write(path, b"good")?;
        }
        assert!(
            guarded_install(&new, &files, |path| {
                anyhow::ensure!(path != files[1], "startup failed");
                Ok(())
            })
            .is_err()
        );
        for path in files {
            assert_eq!(fs::read(path)?, b"good");
        }
        Ok(())
    }

    #[test]
    fn version_output_must_name_the_built_commit() {
        assert!(version_mentions_commit(
            "computer-link 0.1.0 (274eecc)",
            "274eecc641775ce8439a99d0d543eb963f1500fb"
        ));
        assert!(version_mentions_commit(
            "computer-link 0.1.0 (274eecc641775ce8439a99d0d543eb963f1500fb)",
            "274eecc641775ce8439a99d0d543eb963f1500fb"
        ));
        assert!(!version_mentions_commit(
            "computer-link 0.1.0 (7e91f0d)",
            "274eecc641775ce8439a99d0d543eb963f1500fb"
        ));
        assert!(!version_mentions_commit(
            "computer-link 0.1.0 (274eecc0e46d1ecd)",
            "274eecc641775ce8439a99d0d543eb963f1500fb"
        ));
    }

    #[test]
    fn shortens_commits() {
        assert_eq!(short("b3994d5b3d4df2203e3bf"), "b3994d5");
        assert_eq!(short("abc"), "abc");
    }

    #[test]
    fn peer_needs_update_only_when_capable_and_commit_differs() {
        assert!(peer_needs_update("commit-b", Some("commit-a"), true));
        assert!(!peer_needs_update("commit-b", Some("commit-b"), true));
        assert!(!peer_needs_update("commit-b", Some("commit-a"), false));
        assert!(!peer_needs_update("commit-b", None, true));
    }

    #[test]
    fn peer_update_tracker_deduplicates_per_commit_and_resets_on_new_commit() {
        let mut tracker = PeerUpdateTracker::new();
        let now = Instant::now();
        let retry = Duration::from_secs(300);

        assert!(!tracker.should_probe("peer-1", now, retry));
        assert!(tracker.set_upstream("commit-1".into()));
        assert!(!tracker.set_upstream("commit-1".into()));
        assert!(tracker.should_probe("peer-1", now, retry));

        tracker.mark_in_flight("peer-1".into());
        assert!(!tracker.should_probe("peer-1", now, retry));

        // Probe failure applies backoff until retry_after elapses.
        tracker.finish_probe_failed("peer-1", now);
        assert!(!tracker.should_probe("peer-1", now + Duration::from_secs(60), retry));
        assert!(tracker.should_probe("peer-1", now + retry, retry));

        // A completed check/update marks the peer done for this commit.
        tracker.mark_in_flight("peer-1".into());
        tracker.finish_done("peer-1", "commit-1");
        assert!(!tracker.should_probe("peer-1", now + retry, retry));

        // A new upstream commit resets done and backoff so every peer is checked again.
        assert!(tracker.set_upstream("commit-2".into()));
        assert!(tracker.should_probe("peer-1", now, retry));

        // A stale completion for commit-1 does not suppress probing for commit-2.
        tracker.mark_in_flight("peer-1".into());
        tracker.finish_done("peer-1", "commit-1");
        assert!(tracker.should_probe("peer-1", now, retry));
    }

    #[test]
    fn a_clone_that_says_master_moves_to_main() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let run = |args: &[&str]| -> Result<()> {
            let out = Command::new("git")
                .current_dir(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()?;
            ensure!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(())
        };
        run(&["init", "-q", "-b", "master", "remote"])?;
        run(&["-C", "remote", "commit", "-q", "--allow-empty", "-m", "one"])?;
        run(&["clone", "-q", "remote", "clone"])?;
        let git = Git::find(&dir.path().join("clone"))?;

        // Not renamed yet.
        assert_eq!(git.fetch_default()?, "master");
        assert_eq!(git.default_branch(), "master");

        // `main` is there, and `master` stays behind for other clones.
        run(&["-C", "remote", "checkout", "-q", "-b", "main"])?;
        run(&["-C", "remote", "commit", "-q", "--allow-empty", "-m", "two"])?;
        assert_eq!(git.fetch_default()?, "main");
        assert_eq!(git.default_branch(), "main");
        assert_ne!(
            git.rev_parse("origin/main")?,
            git.rev_parse("origin/master")?
        );

        // Then `master` goes.
        run(&["-C", "remote", "branch", "-D", "master"])?;
        assert_eq!(git.fetch_default()?, "main");
        Ok(())
    }

    #[test]
    fn update_lock_records_holder_stage_and_cleans_up_on_drop() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert_eq!(
            describe_lock_holder(dir.path()),
            "another copy of Computer Link is already updating"
        );

        let mut lock = UpdateLock::acquire(dir.path(), "the background host", "checking GitHub")?
            .expect("initial lock succeeds");
        assert!(
            UpdateLock::acquire(dir.path(), "cl", "checking GitHub")?.is_none(),
            "concurrent lock must not succeed"
        );
        let first = describe_lock_holder(dir.path());
        assert!(first.contains("the background host"), "{first}");
        assert!(first.contains("checking GitHub"), "{first}");
        assert!(
            first.contains(&format!("pid {}", std::process::id())),
            "{first}"
        );

        lock.set_stage("building 5ae36a2");
        let second = describe_lock_holder(dir.path());
        assert!(second.contains("building 5ae36a2"), "{second}");

        drop(lock);
        assert!(!dir.path().join(LOCK_INFO).exists());
        // A child that another test is starting holds a copy of the lock's file
        // until it execs.
        let deadline = Instant::now() + Duration::from_secs(5);
        while UpdateLock::acquire(dir.path(), "cl", "checking GitHub")?.is_none() {
            ensure!(
                Instant::now() < deadline,
                "lock must be acquirable again after drop"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    #[test]
    fn elapsed_formatting_handles_seconds_minutes_hours_and_skew() {
        assert_eq!(format_elapsed(100, 100), "just now");
        assert_eq!(format_elapsed(120, 100), "just now");
        assert_eq!(format_elapsed(100, 104), "just now");
        assert_eq!(format_elapsed(100, 105), "5s ago");
        assert_eq!(format_elapsed(100, 159), "59s ago");
        assert_eq!(format_elapsed(100, 160), "1m ago");
        assert_eq!(format_elapsed(100, 3699), "59m ago");
        assert_eq!(format_elapsed(100, 3700), "1h 0m ago");
        assert_eq!(format_elapsed(100, 7420), "2h 2m ago");
    }

    #[test]
    fn check_reports_full_upstream_commit() {
        assert_eq!(Check::Current("full-a".into()).upstream(), "full-a");
        assert_eq!(
            Check::Ahead {
                ours: "local".into(),
                tracking: "origin/main".into(),
                upstream: "full-b".into(),
            }
            .upstream(),
            "full-b"
        );
        assert_eq!(
            Check::Available {
                commit: "full-c".into(),
                summary: "full-c".into(),
            }
            .upstream(),
            "full-c"
        );
    }

    #[test]
    fn automatic_builds_wait_for_commits_to_settle_but_not_forever() {
        const HOUR: i64 = 3600;
        let now = 1_800_000_000;
        // Just committed on top of a recent build: more may follow.
        assert!(settle_reason(now - HOUR, now - 60, now).is_some());
        assert_eq!(settle_reason(now - HOUR, now - SETTLE_SECS, now), None);
        // Commits kept landing for hours, so take what there is.
        assert_eq!(settle_reason(now - 5 * HOUR, now - 60, now), None);
        // A wrong clock must not hold updates back.
        assert_eq!(settle_reason(now - HOUR, now + HOUR, now), None);
    }

    #[test]
    fn low_memory_postpones_background_build_without_marking_commit_failed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cond = BuildConditions {
            available_ram_mib: Some(MIN_BACKGROUND_RAM_MIB - 1),
            ..Default::default()
        };
        let why = background_postpone_reason(&cond).expect("low RAM must postpone");
        assert!(why.contains("RAM available"), "{why}");

        record_postponed_in(dir.path(), "abcdef1234567890", &why);
        let state = State::read(dir.path());
        assert_eq!(state.failed, None, "postponed commit must not be failed");
        assert_eq!(state.reason, None);
        assert_eq!(state.postponed.as_deref(), Some("abcdef1234567890"));
        assert_eq!(state.postponed_reason.as_deref(), Some(why.as_str()));

        // Still planned to build on automatic retry later.
        assert_eq!(
            plan(
                "0000000000000000",
                "abcdef1234567890",
                true,
                state.failed.as_deref(),
                Mode::Launch
            ),
            Plan::Build
        );

        // Once running the postponed commit, postponed() hides it.
        assert!(postponed_in(dir.path(), Some("0000000000000000")).is_some());
        assert!(postponed_in(dir.path(), Some("abcdef1234567890")).is_none());

        clear_postponed_in(dir.path());
        let cleared = State::read(dir.path());
        assert_eq!(cleared.postponed, None);
        assert_eq!(cleared.postponed_reason, None);
        Ok(())
    }

    #[test]
    fn memory_pressure_parser_and_thresholds_postpone_when_stalled() {
        let calm = "some avg10=0.40 avg60=0.20 avg300=0.10 total=100\n\
                    full avg10=0.05 avg60=0.02 avg300=0.01 total=20\n";
        let psi = parse_memory_pressure(calm).unwrap();
        assert_eq!(
            background_postpone_reason(&BuildConditions {
                available_ram_mib: Some(MIN_BACKGROUND_RAM_MIB + 512),
                memory_pressure: Some(psi),
                ..Default::default()
            }),
            None
        );

        let stalled = "some avg10=84.20 avg60=70.10 avg300=45.00 total=99999\n\
                       full avg10=79.50 avg60=60.00 avg300=30.00 total=88888\n";
        let psi = parse_memory_pressure(stalled).unwrap();
        let why = background_postpone_reason(&BuildConditions {
            available_ram_mib: Some(MIN_BACKGROUND_RAM_MIB + 512),
            memory_pressure: Some(psi),
            ..Default::default()
        })
        .expect("high memory pressure must postpone");
        assert!(why.contains("memory pressure"), "{why}");
        assert!(why.contains("79.5%"), "{why}");
    }

    #[test]
    fn competing_cargo_build_is_detected_via_target_and_worktree_locks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo");
        let target = repo.join("target");
        fs::create_dir_all(&target)?;
        assert_eq!(held_cargo_lock(&repo), None);

        // Cargo locks the profile directory, not the target directory.
        fs::create_dir_all(target.join("debug"))?;
        let lock_path = target.join("debug").join(".cargo-lock");
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        held.try_lock()?;
        let why = held_cargo_lock(&repo).expect("locked target/debug/.cargo-lock must be detected");
        assert!(why.contains("cargo build"), "{why}");
        drop(held);
        assert_eq!(held_cargo_lock(&repo), None);

        // Linked worktree target/.cargo-lock is also detected.
        let wt = dir.path().join("wt1");
        fs::create_dir_all(
            wt.join("target")
                .join("x86_64-pc-windows-msvc")
                .join("release"),
        )?;
        let git_wt_meta = repo.join(".git").join("worktrees").join("wt1");
        fs::create_dir_all(&git_wt_meta)?;
        fs::write(
            git_wt_meta.join("gitdir"),
            wt.join(".git").to_string_lossy().as_bytes(),
        )?;
        let wt_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(
                wt.join("target")
                    .join("x86_64-pc-windows-msvc")
                    .join("release")
                    .join(".cargo-build-lock"),
            )?;
        wt_lock.try_lock()?;
        assert!(held_cargo_lock(&repo).is_some());
        drop(wt_lock);
        assert_eq!(held_cargo_lock(&repo), None);

        // The updater's own build tree never counts as a competing build.
        let own = target.join("update").join("build").join("release-update");
        fs::create_dir_all(&own)?;
        let own_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(own.join(".cargo-lock"))?;
        own_lock.try_lock()?;
        assert_eq!(held_cargo_lock(&repo), None);
        drop(own_lock);

        assert!(is_rustc_compiling_this_crate(&[
            "rustc",
            "--crate-name",
            "computer_link",
            "src/lib.rs"
        ]));
        assert!(!is_rustc_compiling_this_crate(&[
            "rustc",
            "--crate-name",
            "serde",
            "src/lib.rs"
        ]));
        Ok(())
    }

    /// Asks this computer and changes nothing. Run the test program directly
    /// while `cargo build` runs in the checkout named by
    /// `COMPUTER_LINK_TEST_REPO`, to see that a real build is noticed.
    #[test]
    #[ignore]
    fn reports_a_cargo_build_running_in_a_real_checkout() {
        let repo = std::env::var_os("COMPUTER_LINK_TEST_REPO")
            .map(PathBuf::from)
            .expect("set COMPUTER_LINK_TEST_REPO to a Computer Link checkout");
        let locks = repo_cargo_lock_paths(&repo);
        println!("{} lock files", locks.len());
        for lock in &locks {
            println!("  {} busy={}", lock.display(), cargo_lock_busy(lock));
        }
        println!("competing build: {:?}", competing_cargo_build(&repo));
    }

    #[test]
    fn shared_heavy_lock_blocks_background_build_when_held_and_acquires_when_free() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let missing = dir.path().join("nonexistent-dir").join("heavy.lock");
        // Without explicit env override and without parent dir, do not create stray lock files.
        assert!(
            try_acquire_heavy_lock_at(&missing, false)
                .unwrap()
                .is_none()
        );
        assert!(!missing.exists());

        // When the lock is held by another job (e.g. workload.py), background build postpones.
        let lock_path = dir.path().join("heavy.lock");
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        holder.try_lock()?;
        let err = try_acquire_heavy_lock_at(&lock_path, true)
            .err()
            .expect("held lock must postpone");
        assert!(err.contains("heavy-job lock"), "{err}");

        // Once released, acquiring succeeds and holds the lock until dropped.
        drop(holder);
        let guard = try_acquire_heavy_lock_at(&lock_path, true)
            .expect("free lock should be acquired")
            .expect("guard should be returned");
        assert!(
            heavy_lock_held_at(&lock_path, true).is_some(),
            "while guard is held, lock must appear busy"
        );
        drop(guard);
        assert_eq!(heavy_lock_held_at(&lock_path, true), None);
        Ok(())
    }

    #[test]
    fn explicit_update_warns_when_memory_is_low_and_is_silent_when_healthy() {
        let warn = explicit_memory_warning(Some(1024), None)
            .expect("low RAM should produce an explicit-update warning");
        assert!(warn.contains("1024 MiB"), "{warn}");
        assert!(warn.contains("explicit update"), "{warn}");
        assert_eq!(
            explicit_memory_warning(Some(MIN_BACKGROUND_RAM_MIB + 1024), None),
            None
        );
    }

    #[test]
    fn background_build_jobs_caps_parallelism_when_ram_is_modest() {
        assert_eq!(background_build_jobs(Some(16384), None), None);
        assert_eq!(background_build_jobs(Some(16384), Some(4)), Some(4));
        assert_eq!(background_build_jobs(Some(4096), None), Some(2));
        assert_eq!(background_build_jobs(Some(4096), Some(6)), Some(2));
        assert_eq!(background_build_jobs(Some(2048), None), Some(1));
    }

    #[test]
    fn update_build_jobs_scales_with_available_ram() {
        // Explicit `cl update` on a 16 GiB host with healthy free RAM uses parallel jobs.
        assert_eq!(
            update_build_jobs(false, Some(15_908), Some(11_660), None),
            Some(7)
        );
        // Tight free RAM still scales down smoothly to avoid OOM.
        assert_eq!(
            update_build_jobs(false, Some(16_384), Some(4096), None),
            Some(2)
        );
        assert_eq!(
            update_build_jobs(false, Some(16_384), Some(2048), None),
            Some(1)
        );
        // High-RAM hosts with plenty of free memory leave parallelism to Cargo.
        assert_eq!(
            update_build_jobs(false, Some(32_768), Some(16_384), None),
            None
        );
        // Background builds delegate to background_build_jobs and respect machine caps.
        assert_eq!(
            update_build_jobs(true, Some(16_384), Some(12_000), Some(4)),
            Some(4)
        );
    }

    #[test]
    fn update_health_postponed_extension_is_wire_compatible() -> Result<()> {
        let health = Health {
            running: Some("1111111".into()),
            installed: Some("1111111".into()),
            failed: None,
            reason: None,
            automatic: true,
        };
        let postponed = HealthPostponed {
            commit: Some("2222222".into()),
            reason: Some("only 268 MiB RAM available".into()),
        };

        // Older host omits trailing extension; newer client decodes default.
        let legacy_bytes = postcard::to_stdvec(&crate::proto::Reply::UpdateHealth(Health {
            running: health.running.clone(),
            installed: health.installed.clone(),
            failed: health.failed.clone(),
            reason: health.reason.clone(),
            automatic: health.automatic,
        }))?;
        let (reply, rest) = postcard::take_from_bytes::<crate::proto::Reply>(&legacy_bytes)?;
        assert!(matches!(reply, crate::proto::Reply::UpdateHealth(_)));
        assert!(rest.is_empty());

        // Newer host appends HealthPostponed; older client still decodes Reply::UpdateHealth,
        // and newer client decodes both.
        let mut extended = postcard::to_stdvec(&crate::proto::Reply::UpdateHealth(health))?;
        extended = postcard::to_extend(&postponed, extended)?;
        let (reply, rest) = postcard::take_from_bytes::<crate::proto::Reply>(&extended)?;
        assert!(matches!(reply, crate::proto::Reply::UpdateHealth(_)));
        let (decoded_postponed, tail) = postcard::take_from_bytes::<HealthPostponed>(rest)?;
        assert_eq!(decoded_postponed, postponed);
        assert!(tail.is_empty());
        Ok(())
    }

    #[test]
    fn targets_for_includes_distinct_installed_copy_and_deduplicates_same_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let running = dir.path().join("running");
        let installed = dir.path().join("installed");
        fs::write(&running, b"a")?;
        fs::write(&installed, b"b")?;
        let canon_running = fs::canonicalize(&running)?;

        assert_eq!(
            targets_for(canon_running.clone(), Some(installed.clone())),
            vec![canon_running.clone(), installed]
        );
        assert_eq!(
            targets_for(canon_running.clone(), Some(running.clone())),
            vec![canon_running.clone()]
        );
        assert_eq!(
            targets_for(canon_running.clone(), Some(dir.path().join("missing"))),
            vec![canon_running]
        );
        Ok(())
    }

    #[test]
    fn restart_launcher_reports_helper_failure_with_stderr() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log_path = dir.path().join("launcher-restart.log");
        #[cfg(unix)]
        let (exe, script) = (
            dir.path().join("fail-restart"),
            "#!/bin/sh\necho 'another restart is busy' >&2\nexit 1\n",
        );
        #[cfg(windows)]
        let (exe, script) = (
            dir.path().join("fail-restart.cmd"),
            "@echo off\r\necho another restart is busy 1>&2\r\nexit /b 1\r\n",
        );
        fs::write(&exe, script)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
        }
        let err =
            restart_launcher_command(&exe, &[], None, Some(&log_path), Duration::from_secs(10))
                .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("another restart is busy"), "{msg}");
        Ok(())
    }
}
