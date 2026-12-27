//! Background hosting on macOS: the same supervisor + managed host model as
//! Linux and Windows, registered as a per-user LaunchAgent in the graphical
//! (`Aqua`) session with `ProcessType = Interactive` so macOS App Nap does not
//! throttle screen capture or frame pacing during gaming sessions.
//!
//! - **Startup:** `~/Library/LaunchAgents/com.computer-link.host.plist` for
//!   desktop hosting and `com.computer-link.power.plist` for the independent
//!   phone power agent.
//! - **Binary:** installed at
//!   `~/Library/Application Support/computer-link/bin/computer-link` so macOS
//!   Screen Recording and Accessibility grants stay attached to one path across
//!   rebuilds and updates.
//! - **Control:** per-user Unix sockets (`host.sock`, `supervisor.sock`,
//!   `phone-power.sock`) under `/tmp/computer-link-<uid>` (mode `0700`, owned
//!   by the current UID, keeping socket paths well within macOS's 104-byte
//!   `sun_path` limit) and persistent advisory locks / stop markers under
//!   `~/Library/Application Support/computer-link/run` (mode `0700`, never
//!   swept by macOS's 3-day `/tmp` cleaner).

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::sync::{oneshot, watch};

use super::control::OP_STOP;
use super::unix::{MANAGED_HOST_NOFILE, lock, raise_nofile_limit};
use super::{State, launch_agent_plist, shutdown_signal};
use crate::settings::{Settings, atomic_write, data_dir};
use crate::update::Program;

const HANDOFF: Duration = Duration::from_secs(3);
const HOST_LABEL: &str = "com.computer-link.host";
const POWER_LABEL: &str = "com.computer-link.power";
const RUNTIME_NAME: &str = "computer-link";

fn uid() -> u32 {
    // SAFETY: geteuid takes no arguments and has no caller preconditions.
    unsafe { libc::geteuid() }
}

fn private_directory(dir: &Path, meta: &fs::Metadata) -> Result<()> {
    ensure!(
        meta.is_dir() && meta.uid() == uid() && meta.mode() & 0o077 == 0,
        "{} must be a private directory owned by your account",
        dir.display()
    );
    Ok(())
}

/// Like [`private_directory`], but closes group/other bits when we own the
/// directory. Used for folders Computer Link creates, so a leftover `0755`
/// control dir does not leave sockets and markers world-readable.
fn ensure_private_directory(dir: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == uid(),
        "{} must be a directory owned by your account",
        dir.display()
    );
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("could not make {} private", dir.display()))?;
    }
    private_directory(dir, &fs::symlink_metadata(dir)?)
}

/// Persistent directory for advisory locks (`*.lock`) and the `stop` marker.
/// Kept under `data_dir()/run` instead of `/tmp` because macOS sweeps
/// untouched regular files in `/tmp` after 3 days, which would unlink active
/// lock files and allow duplicate hosts or power agents to start.
fn lock_dir() -> Result<PathBuf> {
    let dir = data_dir()?.join("run");
    if let Err(e) = fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
    {
        return Err(e).context("could not create Computer Link's local lock directory");
    }
    ensure_private_directory(&dir)?;
    Ok(dir)
}

/// Short-path directory for Unix domain sockets (`*.sock`), staying well under
/// macOS's 104-byte `sun_path` limit across LaunchAgents, Finder, and terminals.
fn socket_dir() -> Result<PathBuf> {
    let dir = PathBuf::from(format!("/tmp/{RUNTIME_NAME}-{}", uid()));
    if let Err(e) = fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
    {
        return Err(e).context("could not create Computer Link's local control directory");
    }
    ensure_private_directory(&dir)?;
    Ok(dir)
}

fn launch_agents_dir() -> Result<PathBuf> {
    let home = std::env::home_dir().context("could not find your home directory")?;
    Ok(home.join("Library/LaunchAgents"))
}

fn host_plist_path() -> Result<PathBuf> {
    Ok(launch_agents_dir()?.join(format!("{HOST_LABEL}.plist")))
}

fn power_plist_path() -> Result<PathBuf> {
    Ok(launch_agents_dir()?.join(format!("{POWER_LABEL}.plist")))
}

/// The per-user copy that LaunchAgents, the `cl` terminal command, Chrome and
/// coding agents run. Keeping one stable path lets macOS Screen Recording and
/// Accessibility grants survive updates.
pub fn binary_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("bin").join(crate::PROGRAM))
}

fn command_path() -> Result<PathBuf> {
    let home = std::env::home_dir().context("could not find your home directory")?;
    Ok(home.join(".local/bin").join(crate::COMMAND))
}

fn install_command(link: &Path, exe: &Path, source: &Path) -> Result<bool> {
    let bin = link.parent().context("missing command directory")?;
    fs::create_dir_all(bin)?;
    match symlink(exe, link) {
        Ok(()) => return Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }

    let Ok(target) = fs::read_link(link) else {
        return Ok(false);
    };
    if target == exe {
        return Ok(true);
    }
    // Migrate an existing shortcut to this build or replace a broken link.
    let canonical = fs::canonicalize(link);
    if canonical.is_ok() && !canonical.is_ok_and(|t| t == source) {
        return Ok(false);
    }
    let temp = tempfile::tempdir_in(bin)?;
    let replacement = temp.path().join(crate::COMMAND);
    symlink(exe, &replacement)?;
    fs::rename(replacement, link)?;
    Ok(true)
}

fn launchctl_domain() -> String {
    format!("gui/{}", uid())
}

fn launchctl_bootout(label: &str, plist: &Path) {
    let domain = launchctl_domain();
    let target = format!("{domain}/{label}");
    let _ = Command::new("launchctl")
        .args(["bootout", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new("launchctl")
        .args(["bootout", &domain])
        .arg(plist)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn launchctl_bootstrap(plist: &Path) {
    let domain = launchctl_domain();
    let _ = Command::new("launchctl")
        .args(["bootstrap", &domain])
        .arg(plist)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn write_plist(path: &Path, label: &str, exe: &Path, args: &[&str], log: &Path) -> Result<()> {
    let body = launch_agent_plist(label, exe, args, log)?;
    atomic_write(path, |file| {
        std::io::Write::write_all(file, body.as_bytes())?;
        Ok(())
    })
}

fn register(exe: &Path) -> Result<()> {
    let plist = host_plist_path()?;
    let log = data_dir()?.join("host.log");
    write_plist(
        &plist,
        HOST_LABEL,
        exe,
        &["background-host", "--login"],
        &log,
    )?;
    launchctl_bootout(HOST_LABEL, &plist);
    launchctl_bootstrap(&plist);
    Ok(())
}

fn remove_registration() -> Result<()> {
    let plist = host_plist_path()?;
    launchctl_bootout(HOST_LABEL, &plist);
    match fs::remove_file(&plist) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => Ok(r?),
    }
}

pub fn register_power_agent(exe: &Path) -> Result<()> {
    let plist = power_plist_path()?;
    let log = data_dir()?.join("power-agent.log");
    let expected = launch_agent_plist(POWER_LABEL, exe, &["power-agent", "--background"], &log)?;
    if fs::read_to_string(&plist).ok().as_deref() != Some(expected.as_str()) {
        atomic_write(&plist, |file| {
            std::io::Write::write_all(file, expected.as_bytes())?;
            Ok(())
        })?;
        launchctl_bootout(POWER_LABEL, &plist);
        launchctl_bootstrap(&plist);
    }
    Ok(())
}

pub fn power_agent_running() -> Result<bool> {
    Ok(lock(&lock_dir()?, "phone-power.lock")?.is_none())
}

/// Stops a running background power service synchronously and waits until
/// its lock is released, so an updated binary can replace it cleanly.
pub fn stop_power_agent_blocking() -> Result<()> {
    use std::io::Write;
    use std::os::unix::net::UnixStream as StdUnixStream;

    let locks = lock_dir()?;
    let sock = socket_dir()?.join("phone-power.sock");
    if let Ok(mut stream) = StdUnixStream::connect(&sock) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = stream.write_all(&[OP_STOP]);
    }
    let deadline = std::time::Instant::now() + Duration::from_millis(2500);
    while std::time::Instant::now() < deadline {
        if lock(&locks, "phone-power.lock")?.is_some() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    anyhow::bail!("previous phone power service did not exit in time")
}

async fn uninstall_power_agent() -> Result<()> {
    let plist = power_plist_path()?;
    let _ = request(&socket_dir()?.join("phone-power.sock"), OP_STOP).await;
    launchctl_bootout(POWER_LABEL, &plist);
    match fs::remove_file(&plist) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

pub fn startup_status(settings: &Settings) -> Result<&'static str> {
    if !settings.autostart {
        return Ok("Off");
    }
    let plist = host_plist_path()?;
    if !plist.try_exists()? {
        return Ok("Run cl config to register startup");
    }
    if !binary_path()?.is_file() {
        return Ok("Installed executable is missing");
    }
    Ok("Enabled")
}

fn same_file_contents(a: &Path, b: &Path) -> Result<bool> {
    use std::io::Read;
    if fs::canonicalize(a).ok() == fs::canonicalize(b).ok() {
        return Ok(true);
    }
    let (Ok(mut a), Ok(mut b)) = (File::open(a), File::open(b)) else {
        return Ok(false);
    };
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut x, mut y) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            return Ok(true);
        }
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

/// What `install` would change: an outdated copy, the terminal command or the
/// LaunchAgent plist. Empty when the installation is current.
pub fn install_needed() -> Result<Vec<&'static str>> {
    let settings = Settings::read()?;
    let exe = binary_path()?;
    let mut needed = Vec::new();
    if !same_file_contents(&std::env::current_exe()?, &exe)? {
        needed.push(if exe.is_file() {
            "update the installed copy"
        } else {
            "install a per-user copy"
        });
    }
    if !fs::read_link(command_path()?).is_ok_and(|target| target == exe) {
        needed.push("add the cl terminal command");
    }
    if settings.autostart {
        let plist = host_plist_path()?;
        let log = data_dir()?.join("host.log");
        let expected = launch_agent_plist(HOST_LABEL, &exe, &["background-host", "--login"], &log)?;
        if fs::read_to_string(&plist).ok().as_deref() != Some(expected.as_str()) {
            needed.push("register hosting at sign-in");
        }
    }
    Ok(needed)
}

/// Adds the `cl` terminal command when missing, installing the per-user copy
/// first if there is none.
pub fn add_terminal_command() -> Result<Option<PathBuf>> {
    let exe = binary_path()?;
    let link = command_path()?;
    if exe.is_file() && fs::read_link(&link).is_ok_and(|target| target == exe) {
        return Ok(None);
    }
    let source = std::env::current_exe()?;
    if !exe.is_file() {
        atomic_write(&exe, |out| {
            io::copy(&mut File::open(&source)?, out)?;
            out.set_permissions(fs::Permissions::from_mode(0o755))?;
            Ok(())
        })?;
    }
    if install_command(&link, &exe, &source)
        .with_context(|| format!("could not set up {}", link.display()))?
    {
        Ok(Some(link))
    } else {
        log::warn!(
            "{} belongs to another program, so run Computer Link as {}",
            link.display(),
            exe.display()
        );
        Ok(None)
    }
}

pub async fn install() -> Result<()> {
    let settings = Settings::update(|_| Ok(()))?;
    let exe = binary_path()?;
    let source = std::env::current_exe()?;
    atomic_write(&exe, |out| {
        io::copy(&mut File::open(&source)?, out)?;
        out.set_permissions(fs::Permissions::from_mode(0o755))?;
        Ok(())
    })?;
    let link = command_path()?;
    if install_command(&link, &exe, &source)
        .with_context(|| format!("could not set up {}", link.display()))?
    {
        if let Some(home) = std::env::home_dir() {
            let _ = crate::terminal::ensure_unix_profile_path(&home);
        }
        if !std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| Some(dir.as_path()) == link.parent())
        }) {
            println!("       Open a new terminal to use `cl`. If it is still unavailable, run:");
            println!(r#"         export PATH="$HOME/.local/bin:$PATH""#);
        }
    } else {
        println!(
            "       {} belongs to another program, so run Computer Link as {}",
            link.display(),
            exe.display()
        );
    }
    if settings.autostart {
        let plist = host_plist_path()?;
        let log = data_dir()?.join("host.log");
        let expected = launch_agent_plist(HOST_LABEL, &exe, &["background-host", "--login"], &log)?;
        if fs::read_to_string(&plist).ok().as_deref() != Some(expected.as_str()) {
            if status().await?.active() {
                // Keep any active desktop session alive (`--keep-host`); the
                // updated plist takes effect on the next host restart or login.
                atomic_write(&plist, |file| {
                    std::io::Write::write_all(file, expected.as_bytes())?;
                    Ok(())
                })?;
            } else {
                register(&exe)?;
            }
        }
        launch(&exe, true).await?;
    }
    Ok(())
}

pub async fn uninstall() -> Result<()> {
    uninstall_power_agent().await?;
    remove_registration()?;
    stop().await?;
    let exe = binary_path()?;
    let link = command_path()?;
    if fs::read_link(&link).is_ok_and(|target| target == exe) {
        match fs::remove_file(&link) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            result => result.with_context(|| format!("could not remove {}", link.display()))?,
        }
    }
    match fs::remove_file(exe) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => Ok(r?),
    }
}

pub async fn set_autostart(enabled: bool) -> Result<()> {
    if enabled {
        let exe = binary_path()?;
        let exe = if exe.is_file() {
            exe
        } else {
            let source = std::env::current_exe()?;
            atomic_write(&exe, |out| {
                io::copy(&mut File::open(&source)?, out)?;
                out.set_permissions(fs::Permissions::from_mode(0o755))?;
                Ok(())
            })?;
            exe
        };
        Settings::update(|settings| {
            settings.autostart = true;
            Ok(())
        })?;
        match fs::remove_file(lock_dir()?.join("stop")) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        register(&exe)?;
        start().await?;
    } else {
        Settings::update(|settings| {
            settings.autostart = false;
            Ok(())
        })?;
        remove_registration()?;
        stop().await?;
    }
    Ok(())
}

pub use super::unix::Control;

impl Control {
    pub fn bind(name: &str) -> Result<Option<Self>> {
        Self::bind_in_dirs(&lock_dir()?, &socket_dir()?, name)
    }
}

async fn request(socket: &Path, op: u8) -> Result<Option<State>> {
    super::unix::request(socket, op).await
}

/// Active file transfers currently running on this computer's host.
pub async fn transfers() -> Result<Vec<crate::transfer::ActiveTransfer>> {
    super::unix::request_transfers(&socket_dir()?.join("host.sock")).await
}

pub async fn status() -> Result<State> {
    super::unix::status_in_dirs(&lock_dir()?, &socket_dir()?).await
}

pub async fn stop() -> Result<()> {
    let locks = lock_dir()?;
    let sockets = socket_dir()?;
    fs::write(locks.join("stop"), b"")?;
    let supervisor = request(&sockets.join("supervisor.sock"), OP_STOP).await?;
    if supervisor.is_none() {
        let _ = request(&sockets.join("host.sock"), OP_STOP).await?;
    }
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let host = lock(&locks, "host.lock")?;
            let supervisor = lock(&locks, "supervisor.lock")?;
            if host.is_some() && supervisor.is_some() {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("host is still shutting down")??;
    Ok(())
}

pub async fn start() -> Result<()> {
    let exe = binary_path()?;
    let exe = if exe.is_file() {
        exe
    } else {
        std::env::current_exe()?
    };
    launch(&exe, false).await
}

async fn launch(exe: &Path, automatic: bool) -> Result<()> {
    let locks = lock_dir()?;
    if status().await?.active() || (automatic && locks.join("stop").exists()) {
        return Ok(());
    }
    let mut command = Command::new(exe);
    command.arg("background-host");
    if automatic {
        command.arg("--login");
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid in the child is async-signal-safe after fork.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .context("could not start the background host")?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    tokio::time::timeout(HANDOFF, async {
        loop {
            if status().await?.active() {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(75)).await;
        }
    })
    .await
    .with_context(|| format!("host did not start in {}", locks.display()))??;
    Ok(())
}

fn host_log() -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    let path = data_dir()?.join("host.log");
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > 1024 * 1024) {
        fs::rename(&path, path.with_extension("log.1"))?;
    }
    Ok(OpenOptions::new()
        .mode(0o600)
        .create(true)
        .append(true)
        .open(path)?)
}

/// `computer-link background-host`: keeps `computer-link host --managed`
/// running until hosting is stopped. Restarts onto a newer binary once the
/// managed host has no active connections.
pub async fn supervise(login: bool) -> Result<()> {
    let Some(program) = supervise_until_replaced(login).await? else {
        return Ok(());
    };
    log::info!("restarting the background host on the new version");
    let e = Command::new(program.path())
        .args(std::env::args_os().skip(1))
        .exec();
    Err(e).context("could not restart the background host on the new version")
}

async fn supervise_until_replaced(login: bool) -> Result<Option<Program>> {
    if login && !Settings::read()?.autostart {
        return Ok(None);
    }
    let locks = lock_dir()?;
    let Some(control) = Control::bind("supervisor")? else {
        return Ok(None);
    };
    let stopped = locks.join("stop");
    if login && stopped.exists() {
        return Ok(None);
    }
    match fs::remove_file(&stopped) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let (state, reader) = watch::channel(State::Starting);
    let (stop, _) = oneshot::channel();
    let shutdown = async {
        tokio::select! {
            _ = shutdown_signal() => {},
            _ = control.serve(reader, stop) => {},
        }
    };
    tokio::pin!(shutdown);
    let mut delay = Duration::from_secs(1);
    let program = Program::running()?;
    let exe = program.path().to_path_buf();
    loop {
        if stopped.exists() {
            return Ok(None);
        }
        state.send_replace(State::Starting);
        let began = tokio::time::Instant::now();
        let mut command = tokio::process::Command::new(&exe);
        command.arg("host").arg("--managed").kill_on_drop(true);
        match host_log() {
            Ok(log) => {
                command.stderr(Stdio::from(log));
            }
            Err(e) => log::warn!("could not open the host log: {e:#}"),
        }
        // SAFETY: getrlimit and setrlimit are async-signal-safe POSIX syscalls.
        unsafe {
            command.pre_exec(|| {
                raise_nofile_limit(MANAGED_HOST_NOFILE);
                Ok(())
            });
        }
        let mut child = command.spawn().context("could not start managed host")?;
        let outcome = tokio::select! {
            exit = child.wait() => Some(exit?),
            _ = &mut shutdown => None,
        };
        let exit = match outcome {
            Some(exit) => exit,
            None => {
                if let Some(pid) = child.id() {
                    // SAFETY: this PID belongs to the unreaped child.
                    unsafe {
                        libc::kill(pid as i32, libc::SIGTERM);
                    }
                }
                if tokio::time::timeout(Duration::from_secs(5), child.wait())
                    .await
                    .is_err()
                {
                    child.kill().await?;
                }
                return Ok(None);
            }
        };
        if stopped.exists() || (exit.success() && lock(&locks, "host.lock")?.is_none()) {
            return Ok(None);
        }
        if exit.code() == Some(crate::host::EXIT_UPDATED) {
            return Ok(Some(program));
        }
        if began.elapsed() >= Duration::from_secs(60) {
            delay = Duration::from_secs(1);
        }
        state.send_replace(State::Blocked(format!(
            "Host exited ({exit}). Retrying in {} s. See host.log for details.",
            delay.as_secs()
        )));
        tokio::select! {
            _ = tokio::time::sleep(delay) => {},
            _ = &mut shutdown => return Ok(None),
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}
