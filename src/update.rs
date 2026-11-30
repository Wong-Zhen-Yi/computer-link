//! Keeps `cl` current with this repository's `master` on GitHub.
//!
//! A plain `cl` in a terminal calls [`on_launch`] before it opens the
//! launcher, and `cl update` calls [`now`]. An update:
//!
//! 1. fetches `origin/master` in the checkout this program was built from
//!    (`ORD_REPO`, recorded by `build.rs`);
//! 2. builds the new commit in a private worktree, `target/update/src`, with
//!    its own target directory, `target/update/build`. The user's checkout
//!    gets nothing but the fetch, so uncommitted work and a detached HEAD
//!    don't matter, and the installed program is always a pushed commit;
//! 3. replaces the program that is running (and the per-user copy on Linux)
//!    and starts the new version in its place.
//!
//! It never restarts hosting. An open launcher is left alone, and the
//! update installs on a later run once the launcher has closed.

use std::fs::{self, File, TryLockError};
use std::io::{self, BufRead, BufReader, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{Mark, line};

const NAME: &str = "ORD update";
const REMOTE: &str = "origin";
const DEFAULT_BRANCH: &str = "master";
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
/// Set to a value other than `0` to skip the checks before the launcher opens.
const SKIP_ENV: &str = "ORD_SKIP_CHECKS";
/// Given to the new version an update starts: the commit it replaced.
const UPDATED_ENV: &str = "ORD_UPDATED_FROM";
const STATE: &str = "update.json";
const LOCK: &str = "update.lock";

const COMMIT: Option<&str> = option_env!("ORD_COMMIT");
const REPO: Option<&str> = option_env!("ORD_REPO");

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
}

impl State {
    fn read(dir: &Path) -> Self {
        fs::read(dir.join(STATE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn write(&self, dir: &Path) {
        let written = serde_json::to_vec(self)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| Ok(fs::write(dir.join(STATE), bytes)?));
        if let Err(e) = written {
            log::warn!("could not save the update state: {e:#}");
        }
    }
}

#[derive(Debug, PartialEq)]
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

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(7)]
}

/// Whether `ORD_SKIP_CHECKS` asks to skip the startup checks.
fn skip_requested() -> bool {
    std::env::var_os(SKIP_ENV).is_some_and(|value| !value.is_empty() && value != "0")
}

/// Runs before a plain `cl` opens the launcher: updates ORD, then checks
/// its dependencies. Returns the new program to start instead of opening
/// the launcher here, after an update was installed.
///
/// Does nothing without a terminal, with `ORD_SKIP_CHECKS` set, or when a
/// launcher is already open (`cl` then only brings it forward).
pub fn on_launch() -> Option<PathBuf> {
    if skip_requested()
        || !(io::stdin().is_terminal() && io::stdout().is_terminal())
        || crate::launcher::is_open().unwrap_or(false)
    {
        return None;
    }
    match std::env::var(UPDATED_ENV) {
        Ok(from) => line(
            Mark::Ready,
            NAME,
            format!(
                "updated from {} to {}",
                short(&from),
                short(COMMIT.unwrap_or("an unknown commit"))
            ),
        ),
        Err(_) => {
            println!(
                "Checking for updates and dependencies. To skip this, run `cl --skip-checks` \
                 or set {SKIP_ENV}=1."
            );
            match update(Mode::Launch) {
                Ok(Some(exe)) => return Some(exe),
                Ok(None) => {}
                Err(e) => {
                    line(Mark::Warning, NAME, format!("{e:#}"));
                    println!("       Opening the version you have.");
                }
            }
        }
    }
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(crate::config::check_dependencies()),
        Err(e) => log::warn!("could not check dependencies: {e}"),
    }
    None
}

/// `cl update`: updates ORD now, without opening the launcher.
pub fn now() -> Result<()> {
    if update(Mode::Now)?.is_some() {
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
        .env(UPDATED_ENV, COMMIT.unwrap_or_default());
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
        let Some(ours) = COMMIT else {
            bail!(
                "this build doesn't record its git commit, so it can't update itself. Run \
                 `cargo build --release` in the git clone, then `target/release/ord config`"
            );
        };
        let Some(repo) = REPO
            .map(PathBuf::from)
            .filter(|repo| repo.join(".git").exists() && repo.join("Cargo.toml").is_file())
        else {
            bail!(
                "the git checkout this build came from ({}) is gone, so it can't update \
                 itself. Build ORD from a git clone to get updates",
                REPO.unwrap_or("unknown")
            );
        };
        let git = Git::find(&repo)?;
        Ok(Self { ours, repo, git })
    }

    /// Fetches the default branch. Returns its name on the remote and its
    /// newest commit.
    fn fetch(&self) -> Result<(String, String)> {
        let branch = self.git.default_branch();
        self.git.fetch(&branch)?;
        let tracking = format!("{REMOTE}/{branch}");
        let upstream = self.git.rev_parse(&tracking)?;
        Ok((tracking, upstream))
    }

    fn plan(&self, upstream: &str, failed: Option<&str>, mode: Mode) -> Plan {
        plan(
            self.ours,
            upstream,
            self.git.is_ancestor(self.ours, upstream),
            failed,
            mode,
        )
    }

    /// Builds `commit`, remembering in `update.json` whether it failed.
    fn build(&self, dir: &Path, commit: &str, output: Output) -> Result<PathBuf> {
        let mut state = State::read(dir);
        let built = match build(&self.git, &self.repo, commit, output) {
            Ok(built) => built,
            Err(e) => {
                state.failed = Some(commit.to_string());
                state.write(dir);
                return Err(e);
            }
        };
        if state.failed.take().is_some() {
            state.write(dir);
        }
        Ok(built)
    }
}

/// Takes `update.lock`, so two programs don't update at once. `None` when
/// another one holds it. The lock lasts until the file is dropped.
fn lock(dir: &Path) -> Result<Option<File>> {
    fs::create_dir_all(dir)?;
    let lock = File::create(dir.join(LOCK)).context("could not open the update lock")?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e).context("could not lock the update"),
    }
}

/// Copies `built` over each of `targets`.
fn install_all(built: &Path, targets: &[PathBuf]) -> Result<()> {
    for target in targets {
        install(built, target)
            .with_context(|| format!("could not replace {}", target.display()))?;
    }
    Ok(())
}

/// Fetches, builds and installs a newer commit. Returns the installed
/// program when it replaced this one.
fn update(mode: Mode) -> Result<Option<PathBuf>> {
    let Some(source) = Source::find(mode)? else {
        return Ok(None);
    };
    let ours = source.ours;
    let dir = crate::settings::data_dir()?;
    let Some(_lock) = lock(&dir)? else {
        line(Mark::Note, NAME, "another ord is updating. Skipped");
        return Ok(None);
    };
    let targets = targets()?;
    #[cfg(windows)]
    for target in &targets {
        remove_old_copies(target);
    }

    let (tracking, upstream) = source.fetch()?;
    let failed = State::read(&dir).failed;
    match source.plan(&upstream, failed.as_deref(), mode) {
        Plan::Current => {
            line(Mark::Ready, NAME, format!("up to date ({})", short(ours)));
            return Ok(None);
        }
        Plan::Ahead => {
            line(
                Mark::Note,
                NAME,
                format!(
                    "this build ({}) has commits that aren't on {tracking}. Skipped",
                    short(ours)
                ),
            );
            return Ok(None);
        }
        Plan::FailedBefore => {
            line(
                Mark::Warning,
                NAME,
                format!(
                    "{} on {tracking} failed to build before. Run `cl update` to try again",
                    short(&upstream)
                ),
            );
            return Ok(None);
        }
        Plan::Build => {}
    }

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
    let root = source.repo.join("target").join("update");
    if !root.join("build").exists() {
        println!(
            "       The first build, in {}, takes several minutes.",
            root.display()
        );
    }
    let built = source.build(&dir, &upstream, Output::Terminal)?;

    // The launcher may have opened during the build. Replacing its program
    // would leave it unable to start sessions, so wait for it to close.
    if crate::launcher::is_open()? {
        line(
            Mark::Note,
            NAME,
            format!(
                "built {}. ORD is open, so close it, then run `cl` to switch",
                short(&upstream)
            ),
        );
        return Ok(None);
    }
    install_all(&built, &targets)?;
    let shown: Vec<String> = targets.iter().map(|t| t.display().to_string()).collect();
    line(
        Mark::Ready,
        NAME,
        format!("installed {} at {}", short(&upstream), shown.join(" and ")),
    );
    #[cfg(target_os = "linux")]
    host_note();
    Ok(targets.into_iter().next())
}

/// "1 new commit", "3 new commits".
fn commits(n: u32) -> String {
    format!("{n} new commit{}", if n == 1 { "" } else { "s" })
}

/// What [`check`] found.
#[derive(Clone, Debug, PartialEq)]
pub enum Check {
    /// This build is the newest commit, given in short form.
    Current(String),
    /// This build has commits the remote branch doesn't, so it isn't replaced.
    Ahead { ours: String, tracking: String },
    /// A newer commit can be built and installed with [`install_from_launcher`].
    Available {
        /// The full commit to pass to [`install_from_launcher`].
        commit: String,
        /// For showing: the short commit and how many commits it adds.
        summary: String,
    },
}

/// Why this build can't update itself, or `None` when it can. Doesn't
/// touch the network, so the launcher can ask before it checks on its own.
pub fn unavailable() -> Option<String> {
    Source::locate().err().map(|e| format!("{e:#}"))
}

/// The launcher's "Check for updates": fetches and compares, without
/// building. Unlike a plain `cl`, offers a commit that failed to build before.
pub fn check() -> Result<Check> {
    let source = Source::locate()?;
    let dir = crate::settings::data_dir()?;
    let _lock = lock(&dir)?.context("another ord is updating. Try again once it has finished")?;
    let (tracking, upstream) = source.fetch()?;
    Ok(match source.plan(&upstream, None, Mode::Launcher) {
        Plan::Current => Check::Current(short(source.ours).to_string()),
        Plan::Ahead => Check::Ahead {
            ours: short(source.ours).to_string(),
            tracking,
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

/// Builds and installs `commit`, which [`check`] offered, while the launcher
/// stays open. Each line cargo writes goes to `progress`. Returns the
/// installed program, which [`restart_launcher`] then opens.
///
/// This launcher can't start sessions once its program file is replaced, so
/// it should restart soon after.
pub fn install_from_launcher(
    commit: &str,
    progress: impl Fn(String) + Send + 'static,
) -> Result<PathBuf> {
    let source = Source::locate()?;
    let dir = crate::settings::data_dir()?;
    let _lock = lock(&dir)?.context("another ord is updating. Try again once it has finished")?;
    let targets = targets()?;
    #[cfg(windows)]
    for target in &targets {
        remove_old_copies(target);
    }
    let built = source.build(&dir, commit, Output::Lines(Box::new(progress)))?;
    install_all(&built, &targets)?;
    log::info!("installed {} from the launcher", short(commit));
    targets
        .into_iter()
        .next()
        .context("cannot find the ord program")
}

/// Asks `exe`, the program an update installed, to close this launcher and
/// open a new one (`cl restart`). Open sessions end when this one closes.
pub fn restart_launcher(exe: &Path) -> Result<()> {
    let mut command = Command::new(exe);
    command
        .arg("restart")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::launcher::detach(&mut command);
    command
        .spawn()
        .with_context(|| format!("could not start {}", exe.display()))?;
    Ok(())
}

/// Git commands in the source checkout.
struct Git {
    program: PathBuf,
    repo: PathBuf,
}

impl Git {
    fn find(repo: &Path) -> Result<Self> {
        let program = crate::config::find_program("git")
            .context("git is not installed, so ORD can't check for updates")?;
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

    /// The branch `origin/HEAD` points to, usually `master`.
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

    fn fetch(&self, branch: &str) -> Result<()> {
        let mut child = self
            .command(&self.repo)
            .args(["fetch", "--quiet", "--no-tags", REMOTE, branch])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not run git")?;
        let mut stderr = child.stderr.take().context("missing git output")?;
        let reader = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        let deadline = Instant::now() + FETCH_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!(
                    "GitHub did not answer within {} s. Skipped",
                    FETCH_TIMEOUT.as_secs()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        if !status.success() {
            let err = reader.join().unwrap_or_default();
            bail!("could not check GitHub: {}", last_line(&err));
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

/// Where cargo's progress and errors go during a build.
enum Output {
    /// This process's stderr, for a terminal.
    Terminal,
    /// One call per line, for the launcher.
    Lines(Box<dyn Fn(String) + Send>),
}

/// Builds `commit` in the private worktree and returns the built program.
fn build(git: &Git, repo: &Path, commit: &str, output: Output) -> Result<PathBuf> {
    let root = repo.join("target").join("update");
    let src = root.join("src");
    checkout(git, &src, commit)?;
    let cargo = cargo().context("cargo is not installed. Install Rust from https://rustup.rs")?;
    let began = Instant::now();
    let mut child = Command::new(cargo)
        .args([
            "build",
            "--release",
            "--bin",
            "ord",
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(&src)
        .env("CARGO_TARGET_DIR", root.join("build"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(match output {
            Output::Terminal => Stdio::inherit(),
            Output::Lines(_) => Stdio::piped(),
        })
        .spawn()
        .context("could not start cargo")?;
    // Reads cargo's messages and returns its first error.
    let reader = match (output, child.stderr.take()) {
        (Output::Lines(progress), Some(stderr)) => Some(std::thread::spawn(move || {
            let mut first_error = None;
            for text in BufReader::new(stderr).lines().map_while(Result::ok) {
                if first_error.is_none() && text.starts_with("error") {
                    first_error = Some(text.clone());
                }
                progress(text);
            }
            first_error
        })),
        _ => None,
    };
    let mut exe = None;
    let stdout = child.stdout.take().context("missing cargo output")?;
    for message in BufReader::new(stdout).lines() {
        if let Some(path) = artifact(&message?) {
            exe = Some(path);
        }
    }
    let status = child.wait()?;
    let first_error = reader.and_then(|reader| reader.join().ok().flatten());
    if !status.success() {
        match first_error {
            Some(error) => bail!("{} failed to build: {error}", short(commit)),
            None => bail!(
                "{} failed to build. See cargo's output above. Run `cl update` to try again",
                short(commit)
            ),
        }
    }
    let exe = exe.context("cargo did not report the built program")?;
    println!("       Built in {} s.", began.elapsed().as_secs());
    Ok(exe)
}

/// Puts the private worktree at `commit`, creating it if needed.
fn checkout(git: &Git, src: &Path, commit: &str) -> Result<()> {
    if src.join(".git").is_file() {
        let head = git.run(src, &["rev-parse".as_ref(), "HEAD".as_ref()]);
        // Checking out the same commit again would rerun build.rs and
        // relink, so leave a current worktree alone.
        if head.as_deref().ok() == Some(commit) {
            return Ok(());
        }
        let args = ["checkout", "--quiet", "--detach", "--force", commit];
        let args: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_ref()).collect();
        if git.run(src, &args).is_ok() {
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
    Ok(())
}

/// The program path in a cargo `compiler-artifact` message for `ord`.
fn artifact(message: &str) -> Option<PathBuf> {
    let msg: serde_json::Value = serde_json::from_str(message).ok()?;
    let is_ord = msg["reason"] == "compiler-artifact"
        && msg["target"]["name"] == "ord"
        && msg["target"]["kind"].as_array()?.iter().any(|k| k == "bin");
    is_ord.then(|| msg["executable"].as_str().map(PathBuf::from))?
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

/// The programs an update replaces: the one running, and on Linux the
/// per-user copy that the terminal command and background host run.
fn targets() -> Result<Vec<PathBuf>> {
    let exe = std::env::current_exe().context("cannot find the ord program")?;
    #[cfg(unix)]
    let exe = fs::canonicalize(&exe)?;
    #[allow(unused_mut)]
    let mut targets = vec![exe];
    #[cfg(target_os = "linux")]
    if let Ok(installed) = crate::hosting::binary_path()
        && installed.is_file()
        && fs::canonicalize(&installed).is_ok_and(|path| path != targets[0])
    {
        targets.push(installed);
    }
    Ok(targets)
}

/// Replaces `target` with a copy of `new`. A running program keeps its old
/// file, so open session windows and the background host carry on.
#[cfg(unix)]
fn install(new: &Path, target: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    crate::settings::atomic_write(target, |out| {
        io::copy(&mut File::open(new)?, out)?;
        out.set_permissions(fs::Permissions::from_mode(0o755))?;
        Ok(())
    })
}

/// Windows can't overwrite a running program, but it can rename one. The
/// old copy moves aside to `ord.exe.old` and a later update deletes it.
#[cfg(windows)]
fn install(new: &Path, target: &Path) -> Result<()> {
    let staged = with_suffix(target, ".new");
    fs::copy(new, &staged)?;
    let aside = (0..10)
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
        .context("too many old copies are still running")?;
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
#[cfg(windows)]
fn remove_old_copies(target: &Path) {
    let (Some(dir), Some(name)) = (target.parent(), target.file_name()) else {
        return;
    };
    let name = name.to_string_lossy();
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if let Some(rest) = file.strip_prefix(name.as_ref())
            && (rest.starts_with(".old") || rest == ".new")
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The background host keeps its program file open, so it runs the previous
/// version until it restarts. Updates never restart it: that would end a
/// session someone may be using right now.
#[cfg(target_os = "linux")]
fn host_note() {
    let active = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .and_then(|runtime| runtime.block_on(crate::hosting::status()).ok())
        .is_some_and(|state| state.active());
    if active {
        println!("       The background host still runs the previous version, so sessions");
        println!("       carry on. To move it to the new one when nobody is connected, click");
        println!("       Stop hosting, then Start hosting in the launcher.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_only_forward_updates() {
        let launch = Mode::Launch;
        assert_eq!(plan("a", "a", true, None, launch), Plan::Current);
        assert_eq!(plan("a", "b", false, None, launch), Plan::Ahead);
        assert_eq!(plan("a", "b", true, None, launch), Plan::Build);
        assert_eq!(plan("a", "b", true, Some("c"), launch), Plan::Build);
    }

    #[test]
    fn a_failed_build_waits_for_a_new_commit_or_ord_update() {
        assert_eq!(
            plan("a", "b", true, Some("b"), Mode::Launch),
            Plan::FailedBefore
        );
        assert_eq!(plan("a", "b", true, Some("b"), Mode::Now), Plan::Build);
    }

    #[test]
    fn finds_the_built_program_in_cargo_messages() {
        let bin = r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"ord"},"executable":"/t/release/ord","fresh":true}"#;
        assert_eq!(artifact(bin), Some(PathBuf::from("/t/release/ord")));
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
        let target = dir.path().join("ord.exe");
        let new = dir.path().join("built.exe");
        fs::write(&target, b"old").unwrap();
        fs::write(&new, b"new").unwrap();

        install(&new, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read(dir.path().join("ord.exe.old")).unwrap(), b"old");
        assert!(!dir.path().join("ord.exe.new").exists());

        // An old copy that is still running can't be deleted, so the next
        // update uses another name.
        let busy = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 1;
            fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(dir.path().join("ord.exe.old"))
                .unwrap()
        };
        fs::write(&new, b"newer").unwrap();
        install(&new, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"newer");
        assert_eq!(fs::read(dir.path().join("ord.exe.old-1")).unwrap(), b"new");

        drop(busy);
        fs::write(dir.path().join("ord.exe.config"), b"keep").unwrap();
        remove_old_copies(&target);
        let mut left: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["built.exe", "ord.exe", "ord.exe.config"]);
    }

    #[test]
    fn shortens_commits() {
        assert_eq!(short("b3994d5b3d4df2203e3bf"), "b3994d5");
        assert_eq!(short("abc"), "abc");
    }
}
