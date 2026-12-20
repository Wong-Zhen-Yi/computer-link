//! Linux background host supervision, systemd/autostart registration, and Unix control socket.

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
use super::{State, shutdown_signal};
use crate::settings::{Settings, atomic_write, data_dir};
use crate::update::Program;

const HANDOFF: Duration = Duration::from_secs(3);
const ENTRY: &str = "computer-link-host.desktop";
const POWER_ENTRY: &str = "computer-link-power.desktop";
/// An entry that opens the launcher at sign-in.
const LAUNCHER_ENTRY: &str = "computer-link.desktop";
/// The control folder's name.
const RUNTIME_NAME: &str = "computer-link";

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

fn runtime_dir() -> Result<PathBuf> {
    let dir = runtime_dir_named(RUNTIME_NAME)?;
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

/// A file in the per-user control folder.
pub fn runtime_file(name: &str) -> Result<PathBuf> {
    Ok(runtime_dir()?.join(name))
}

fn runtime_dir_named(name: &str) -> Result<PathBuf> {
    let system = PathBuf::from(format!("/run/user/{}", uid()));
    let root = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| system.is_dir().then_some(system));
    Ok(if let Some(root) = root {
        // Only privatize Computer Link's subdirectory (see `runtime_dir`).
        // chmod'ing the whole XDG_RUNTIME_DIR fails on non-standard roots and
        // would block background hosting.
        root.join(name)
    } else {
        PathBuf::from(format!("/tmp/{name}-{}", uid()))
    })
}

fn uid() -> u32 {
    // SAFETY: geteuid takes no arguments and has no caller preconditions.
    unsafe { libc::geteuid() }
}

fn register_path() -> Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::home_dir().map(|home| home.join(".config")))
        .context("could not find the XDG configuration folder")?;
    Ok(config.join("autostart").join(ENTRY))
}

/// The per-user copy that startup, the terminal command and Chrome run.
pub fn binary_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("bin").join(crate::PROGRAM))
}

fn command_path() -> Result<PathBuf> {
    let home = std::env::home_dir().context("could not find your home directory")?;
    Ok(home.join(".local/bin").join(crate::COMMAND))
}

/// Removes the launcher sign-in entry when it opens `exe`, the copy that
/// uninstalling deletes. One the user pointed elsewhere stays.
fn remove_launcher_entry(exe: &Path) -> Result<()> {
    let entry = register_path()?.with_file_name(LAUNCHER_ENTRY);
    if entry_program(&entry).is_some_and(|program| program == exe) {
        match fs::remove_file(&entry) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

/// The program a sign-in entry's `Exec=` line runs, quoted or not.
fn entry_program(path: &Path) -> Option<PathBuf> {
    let entry = fs::read_to_string(path).ok()?;
    let exec = entry
        .lines()
        .find_map(|line| line.strip_prefix("Exec="))?
        .trim();
    let program = match exec.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => exec.split_whitespace().next()?,
    };
    Some(PathBuf::from(program))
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
    // Migrate an existing shortcut to the build this installer is running from.
    if !fs::canonicalize(link).is_ok_and(|target| target == source) {
        return Ok(false);
    }
    let temp = tempfile::tempdir_in(bin)?;
    let replacement = temp.path().join(crate::COMMAND);
    symlink(exe, &replacement)?;
    fs::rename(replacement, link)?;
    Ok(true)
}

fn blocked_by_desktop(entry: &str) -> bool {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let applies = |list: &str| {
        list.split(';')
            .any(|name| !name.is_empty() && desktop.split(':').any(|d| d == name))
    };
    entry
        .lines()
        .filter_map(|line| line.trim().split_once('='))
        .any(|(key, value)| match (key, value) {
            ("Hidden", "true")
            | ("X-GNOME-Autostart-enabled", "false")
            | ("X-XFCE-Autostart-enabled", "false") => true,
            ("OnlyShowIn", names) if !desktop.is_empty() => !applies(names),
            ("NotShowIn", names) => applies(names),
            _ => false,
        })
}

pub fn startup_status(settings: &Settings) -> Result<&'static str> {
    if !settings.autostart {
        return Ok("Off");
    }
    match fs::read_to_string(register_path()?) {
        Ok(entry) if blocked_by_desktop(&entry) => Ok("Disabled in desktop startup settings"),
        Ok(_) if is_wayland_session() => Ok("Requires a Linux X11 desktop session"),
        Ok(_) if binary_path()?.is_file() => Ok("Enabled"),
        Ok(_) => Ok("Installed executable is missing"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok("Run cl config to register startup"),
        Err(e) => Err(e.into()),
    }
}

fn register(exe: &Path) -> Result<()> {
    register_entry(
        exe,
        &register_path()?,
        "Computer Link Host",
        "background-host --login",
    )
}

fn power_entry() -> Result<PathBuf> {
    Ok(register_path()?.with_file_name(POWER_ENTRY))
}

pub fn register_power_agent(exe: &Path) -> Result<()> {
    let entry = power_entry()?;
    if !entry.try_exists()? || entry_program(&entry).as_deref() != Some(exe) {
        register_entry(
            exe,
            &entry,
            "Computer Link Phone Power",
            "power-agent --background",
        )?;
    }
    Ok(())
}

pub fn power_agent_running() -> Result<bool> {
    Ok(lock(&runtime_dir()?, "phone-power.lock")?.is_none())
}

/// Stops a running background power service synchronously and waits until
/// its lock is released, so an updated binary can replace it cleanly.
pub fn stop_power_agent_blocking() -> Result<()> {
    use std::io::Write;
    use std::os::unix::net::UnixStream as StdUnixStream;

    let dir = runtime_dir()?;
    let sock = dir.join("phone-power.sock");
    if let Ok(mut stream) = StdUnixStream::connect(&sock) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = stream.write_all(b"Q");
    }
    let deadline = std::time::Instant::now() + Duration::from_millis(2500);
    while std::time::Instant::now() < deadline {
        if lock(&dir, "phone-power.lock")?.is_some() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    anyhow::bail!("previous phone power service did not exit in time")
}

async fn uninstall_power_agent() -> Result<()> {
    match fs::remove_file(power_entry()?) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let _ = request(&runtime_dir()?.join("phone-power.sock"), b'Q').await?;
    Ok(())
}

fn register_entry(exe: &Path, path: &Path, name: &str, args: &str) -> Result<()> {
    let exe = exe
        .to_str()
        .context("installation path must be valid UTF-8")?;
    ensure!(
        !exe.contains(['\n', '\r']),
        "invalid startup executable path"
    );
    let escaped = exe
        .replace('\\', "\\\\\\\\")
        .replace('"', "\\\\\"")
        .replace('`', "\\\\`")
        .replace('$', "\\\\$")
        .replace('%', "%%");
    let body = format!(
        "[Desktop Entry]\nType=Application\nName={name}\nExec=\"{escaped}\" {args}\nTerminal=false\n"
    );
    atomic_write(path, |file| {
        std::io::Write::write_all(file, body.as_bytes())?;
        Ok(())
    })
}

fn remove_registration() -> Result<()> {
    match fs::remove_file(register_path()?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => Ok(r?),
    }
}

/// Whether this process is running in a Wayland desktop session.
pub fn is_wayland_session() -> bool {
    match std::env::var("XDG_SESSION_TYPE").as_deref() {
        Ok("wayland") => true,
        Ok("x11") => false,
        _ => std::env::var_os("WAYLAND_DISPLAY").is_some(),
    }
}

/// Whether this process runs in an X11 desktop that can host.
pub fn graphical_session() -> bool {
    std::env::var_os("DISPLAY").is_some() && !is_wayland_session()
}

/// What `install` would change: an outdated copy, the terminal command
/// or the startup entry. Empty when the installation is current.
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
    if settings.autostart && !register_path()?.try_exists()? {
        needed.push("register hosting at sign-in");
    }
    Ok(needed)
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

/// Adds the `cl` terminal command when it is missing, installing the
/// per-user copy first if there is none. Returns the command's path when
/// it was added. An existing copy is left alone: `cl config` updates it,
/// and offers to restart a background host that runs it.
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
        if !register_path()?.try_exists()? {
            register(&exe)?;
        }
        if graphical_session() && startup_status(&settings)? == "Enabled" {
            launch(&exe, true).await?;
        }
    }
    Ok(())
}

pub async fn uninstall() -> Result<()> {
    uninstall_power_agent().await?;
    remove_registration()?;
    stop().await?;
    let exe = binary_path()?;
    remove_launcher_entry(&exe)?;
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
        if !exe.is_file() {
            let source = std::env::current_exe()?;
            atomic_write(&exe, |out| {
                io::copy(&mut File::open(&source)?, out)?;
                out.set_permissions(fs::Permissions::from_mode(0o755))?;
                Ok(())
            })?;
        }
        if !register_path()?.try_exists()? {
            register(&exe)?;
        }
        Settings::update(|settings| {
            settings.autostart = true;
            ensure!(
                startup_status(settings)? != "Disabled in desktop startup settings",
                "enable Computer Link in the desktop startup settings first"
            );
            Ok(())
        })?;
        if graphical_session() {
            start().await?;
        }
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
        Self::bind_in(&runtime_dir()?, name)
    }
}

async fn request(socket: &Path, op: u8) -> Result<Option<State>> {
    super::unix::request(socket, op).await
}

pub async fn status() -> Result<State> {
    super::unix::status_in(&runtime_dir()?).await
}

/// Active file transfers currently running on this computer's host.
pub async fn transfers() -> Result<Vec<crate::transfer::ActiveTransfer>> {
    super::unix::request_transfers(&runtime_dir()?.join("host.sock")).await
}

/// Called from inside `cl host --managed` when a remote peer sends
/// `Request::StopHosting`: marks the login stopped and asks the supervisor
/// to exit without blocking on this process's own `host.lock`.
pub async fn stop_from_host() -> Result<()> {
    let dir = runtime_dir()?;
    fs::write(dir.join("stop"), b"")?;
    fs::write(
        dir.join("login"),
        login_id().unwrap_or_default().to_string_lossy().as_bytes(),
    )?;
    let _ = request(&dir.join("supervisor.sock"), OP_STOP).await?;
    Ok(())
}

pub async fn stop() -> Result<()> {
    let dir = runtime_dir()?;
    // Also stop supervision if the worker is between restarts.
    fs::write(dir.join("stop"), b"")?;
    fs::write(
        dir.join("login"),
        login_id().unwrap_or_default().to_string_lossy().as_bytes(),
    )?;
    let supervisor = request(&dir.join("supervisor.sock"), OP_STOP).await?;
    if supervisor.is_none() {
        let _ = request(&dir.join("host.sock"), OP_STOP).await?;
    }
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let host = lock(&dir, "host.lock")?;
            let supervisor = lock(&dir, "supervisor.lock")?;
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

/// Whether the current session has a systemd user manager reachable under
/// `XDG_RUNTIME_DIR`. Isolated test environments override `XDG_RUNTIME_DIR`
/// to a temp directory without a user bus, so they fall back to direct spawns.
fn has_systemd_user_bus(runtime_dir: Option<&Path>) -> bool {
    let Some(dir) = runtime_dir else {
        return false;
    };
    dir.join("systemd").join("private").exists() || dir.join("bus").exists()
}

/// Spawns a long-lived background Computer Link process detached from the
/// caller's terminal, session, and (when running under systemd) cgroup scope.
///
/// Without a fresh transient scope, `setsid()` leaves the child inside the
/// caller's cgroup (for example a terminal tab, SSH session, or agent scope),
/// so stopping that caller scope sends `SIGTERM` to `background-host` and
/// `power-agent`.
pub(crate) fn spawn_detached(
    exe: &Path,
    args: &[&str],
    description: &str,
) -> io::Result<std::process::Child> {
    let xdg_runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    if has_systemd_user_bus(xdg_runtime.as_deref()) {
        let mut scoped = Command::new("systemd-run");
        scoped
            .args(["--user", "--scope", "--quiet", "--collect"])
            .arg(format!("--description={description}"))
            .arg("--")
            .arg(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: setsid in the child is async-signal-safe after fork.
        unsafe {
            scoped.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        match scoped.spawn() {
            Ok(child) => return Ok(child),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                log::debug!("systemd-run --user --scope unavailable, falling back: {e}");
            }
        }
    }
    let mut command = Command::new(exe);
    command
        .args(args)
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
    command.spawn()
}

async fn launch(exe: &Path, automatic: bool) -> Result<()> {
    ensure!(
        graphical_session(),
        "background hosting requires a Linux X11 desktop session"
    );
    let dir = runtime_dir()?;
    if status().await?.active() || (automatic && stopped_this_login(&dir)) {
        return Ok(());
    }
    let args: &[&str] = if automatic {
        &["background-host", "--login"]
    } else {
        &["background-host"]
    };
    let mut child = spawn_detached(exe, args, "Computer Link Background Host")
        .context("could not start the background host")?;
    // Reap if the launcher outlives the supervisor.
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
    .with_context(|| format!("host did not start in {}", dir.display()))??;
    Ok(())
}

fn login_id() -> Option<std::ffi::OsString> {
    std::env::var_os("XDG_SESSION_ID").or_else(|| std::env::var_os("XDG_SESSION_COOKIE"))
}

async fn login_ended() {
    if let Some(id) = std::env::var_os("XDG_SESSION_ID") {
        let session_file = Path::new("/run/systemd/sessions").join(&id);
        let mut use_file = session_file.is_file();
        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            if use_file {
                match fs::read_to_string(&session_file) {
                    Ok(text) => {
                        if text.lines().any(|l| l == "STATE=closing") {
                            return;
                        }
                        continue;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                    Err(_) => use_file = false,
                }
            }
            let query = tokio::process::Command::new("loginctl")
                .arg("show-session")
                .arg(&id)
                .args(["--property=State", "--value"])
                .kill_on_drop(true)
                .output();
            match tokio::time::timeout(Duration::from_secs(2), query).await {
                Ok(Ok(out))
                    if out.stdout.starts_with(b"closing")
                        || (!out.status.success()
                            && String::from_utf8_lossy(&out.stderr).contains("No session")) =>
                {
                    return;
                }
                Ok(Ok(out)) if out.status.success() => {}
                _ => break,
            }
        }
    }
    // On desktops without logind, the X connection closes when the display
    // manager resets or shuts down the X server.
    let (ended, wait) = oneshot::channel();
    std::thread::spawn(move || {
        use x11rb::connection::Connection;

        loop {
            if let Ok((x11, _)) = x11rb::connect(None) {
                while x11.wait_for_event().is_ok() {}
                let _ = ended.send(());
                return;
            }
            if ended.is_closed() {
                return;
            }
            std::thread::sleep(Duration::from_secs(10));
        }
    });
    let _ = wait.await;
}

fn stopped_this_login(dir: &Path) -> bool {
    dir.join("stop").exists()
        && fs::read_to_string(dir.join("login")).unwrap_or_default()
            == login_id().unwrap_or_default().to_string_lossy()
}

fn host_log() -> Result<File> {
    log_file("host.log")
}

/// Sends this process's log (stderr) to `power-agent.log`. The background
/// power service starts from XDG autostart with its output thrown away, so
/// without this a phone that fails to connect leaves nothing to read.
pub fn log_power_agent() {
    use std::os::fd::AsRawFd;

    match log_file("power-agent.log") {
        // SAFETY: dup2 onto stderr has no preconditions; the file stays open
        // as stderr after `log` is dropped.
        Ok(log) => unsafe {
            libc::dup2(log.as_raw_fd(), libc::STDERR_FILENO);
        },
        Err(e) => log::warn!("could not open the power service log: {e:#}"),
    }
}

/// Opens a log in the data folder, starting a new one past 1 MiB.
fn log_file(name: &str) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    let path = data_dir()?.join(name);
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
/// running until hosting is stopped or the login ends. When an update or
/// `cl config` replaces the program, it moves onto the new one once
/// the managed host has no active connections.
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

/// Supervises until hosting stops, or returns the replaced program.
async fn supervise_until_replaced(login: bool) -> Result<Option<Program>> {
    if !graphical_session() || (login && startup_status(&Settings::read()?)? != "Enabled") {
        return Ok(None);
    }
    let dir = runtime_dir()?;
    let Some(control) = Control::bind("supervisor")? else {
        return Ok(None);
    };
    let stopped = dir.join("stop");
    // Autostart can run again during a desktop session. Only a new sign-in
    // or an explicit Start should clear a stop for the current login.
    let current_login = login_id();
    if login && current_login.is_some() && stopped_this_login(&dir) {
        return Ok(None);
    }
    // A restart onto a new version also comes here, and must leave displays
    // moved since the sign-in alone.
    let new_login = login
        && current_login.as_ref().is_some_and(|id| {
            fs::read_to_string(dir.join("login")).unwrap_or_default() != id.to_string_lossy()
        });
    if new_login {
        std::thread::spawn(crate::display_topology::restore_order_at_sign_in);
    }
    match fs::remove_file(&stopped) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    fs::write(
        dir.join("login"),
        current_login
            .unwrap_or_default()
            .to_string_lossy()
            .as_bytes(),
    )?;
    let (state, reader) = watch::channel(State::Starting);
    let (stop, _) = oneshot::channel();
    let shutdown = async {
        tokio::select! {
            _ = shutdown_signal() => {},
            _ = login_ended() => {},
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
        // SAFETY: prctl, getppid, getrlimit, and setrlimit are async-signal-safe
        // on Linux. The parent check covers a supervisor exit before prctl took effect.
        let parent = std::process::id();
        unsafe {
            command.pre_exec(move || {
                raise_nofile_limit(MANAGED_HOST_NOFILE);
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(io::Error::other("host supervisor exited"));
                }
                Ok(())
            });
        }
        let mut child = command.spawn().context("could not start managed host")?;
        let outcome = tokio::select! {
            exit = child.wait() => Some(exit?),
            _ = &mut shutdown => None,
        };
        // A host killed mid-session can't lock the desktop it unlocked.
        let exit = match outcome {
            Some(exit) => {
                crate::seat::relock_left_unlocked();
                exit
            }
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
                crate::seat::relock_left_unlocked();
                return Ok(None);
            }
        };
        if stopped.exists() || (exit.success() && lock(&dir, "host.lock")?.is_none()) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn ensure_private_directory_closes_group_and_other_bits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("control");
        fs::create_dir(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        ensure_private_directory(&path)?;
        let mode = fs::symlink_metadata(&path)?.mode() & 0o777;
        assert_eq!(mode, 0o700, "{mode:o}");
        Ok(())
    }

    #[test]
    fn systemd_user_bus_detection_requires_socket_in_runtime_dir() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(!has_systemd_user_bus(None));
        assert!(!has_systemd_user_bus(Some(dir.path())));

        let bus = dir.path().join("bus");
        fs::write(&bus, b"")?;
        assert!(has_systemd_user_bus(Some(dir.path())));

        fs::remove_file(&bus)?;
        let systemd_dir = dir.path().join("systemd");
        fs::create_dir(&systemd_dir)?;
        fs::write(systemd_dir.join("private"), b"")?;
        assert!(has_systemd_user_bus(Some(dir.path())));
        Ok(())
    }
}
