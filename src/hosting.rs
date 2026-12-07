//! Host status and shutdown shared by foreground and managed hosts.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    #[default]
    Stopped,
    Starting,
    Waiting(String),
    Ready(String),
    Busy(String),
    Blocked(String),
}

impl State {
    pub fn active(&self) -> bool {
        !matches!(self, Self::Stopped)
    }
}

/// How often a background host or power service looks at its program file for an update.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) const LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {},
                _ = tokio::signal::ctrl_c() => {},
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(target_os = "macos")]
pub use macos::*;

/// Starts hosting and waits until the host reports `Ready` or `Busy`, or fails
/// immediately with the host's actual error if it becomes `Blocked` or exits.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub async fn start_and_wait_ready() -> anyhow::Result<()> {
    use std::time::{Duration, Instant};

    start().await?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let current = status().await?;
        match current {
            State::Ready(_) | State::Busy(_) => return Ok(()),
            State::Blocked(why) => anyhow::bail!("{why}"),
            State::Stopped => {
                anyhow::bail!("Host exited before becoming ready. See host.log for details.")
            }
            State::Waiting(why) => {
                if Instant::now() >= deadline {
                    anyhow::bail!("Host started but is waiting for Tailscale: {why}");
                }
            }
            State::Starting => {
                if Instant::now() >= deadline {
                    anyhow::bail!(
                        "Host did not finish starting in time. See host.log for details."
                    );
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Remotely enables or disables hosting on another device over Tailscale.
pub async fn request_remote(device: &str, port: u16, enable: bool) -> anyhow::Result<&'static str> {
    use crate::phone::AgentReply;

    let (addr, _) = crate::client::resolve(device, port).await?;
    match crate::phone::request_hosting_agent(addr, enable).await? {
        AgentReply::Accepted => Ok(if enable {
            "Hosting started."
        } else {
            "Hosting stopped."
        }),
        AgentReply::Unreachable => {
            if !enable {
                stop_remote_host(addr).await?;
                return Ok("Hosting stopped.");
            }
            anyhow::bail!(
                "Could not reach Computer Link's background service on {device} (TCP {addr}). \
                 Make sure Computer Link is running or configured there (`cl config` or \
                 `cl power-agent`) and its firewall allows TCP port {port} over Tailscale."
            )
        }
        AgentReply::Unsupported => {
            if !enable {
                stop_remote_host(addr).await?;
                return Ok("Hosting stopped.");
            }
            anyhow::bail!(
                "Computer Link's background service on {device} is running an older version \
                 without remote hosting controls. Update or reopen Computer Link on {device} \
                 (`cl` or `cl config`)."
            )
        }
    }
}

async fn stop_remote_host(addr: std::net::SocketAddr) -> anyhow::Result<()> {
    use std::time::Duration;

    use crate::proto::{self, Hello, Reply, Request};
    use crate::{client, net};

    let endpoint = net::client()?;
    let conn = client::open(&endpoint, addr).await?;
    let (mut send, mut recv) = conn.open_bi().await?;
    proto::write_msg(
        &mut send,
        &Hello {
            version: proto::VERSION,
            request: Request::StopHosting,
        },
    )
    .await?;
    let result =
        tokio::time::timeout(Duration::from_secs(15), proto::read_msg::<Reply>(&mut recv)).await;
    conn.close(0u32.into(), b"stop hosting done");
    match result {
        Ok(Ok(Some(Reply::HostingAccepted))) => Ok(()),
        Ok(Ok(Some(Reply::Refused(reason)))) => anyhow::bail!("{reason}"),
        _ => anyhow::bail!(
            "No hosting reply from {addr}. Make sure its Computer Link version supports remote \
             hosting controls."
        ),
    }
}

/// Ends the desktop session running on another device over Tailscale,
/// whichever computer is in it. Returns whether a session was running.
pub async fn end_remote_session(device: &str, port: u16) -> anyhow::Result<bool> {
    use std::time::Duration;

    use crate::proto::{self, Hello, Reply, Request};
    use crate::{client, net};

    let (addr, _) = client::resolve(device, port).await?;
    let endpoint = net::client()?;
    let conn = client::open(&endpoint, addr).await?;
    let (mut send, mut recv) = conn.open_bi().await?;
    proto::write_msg(
        &mut send,
        &Hello {
            version: proto::VERSION,
            request: Request::EndSession,
        },
    )
    .await?;
    let result =
        tokio::time::timeout(Duration::from_secs(15), proto::read_msg::<Reply>(&mut recv)).await;
    conn.close(0u32.into(), b"end session done");
    match result {
        Ok(Ok(Some(Reply::SessionEnded(ended)))) => Ok(ended),
        Ok(Ok(Some(Reply::Refused(reason)))) => anyhow::bail!("{reason}"),
        _ => anyhow::bail!(
            "No reply from {device}. Update Computer Link there to disconnect its session from here."
        ),
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{self, File, OpenOptions, TryLockError};
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use anyhow::{Context, Result, ensure};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::{oneshot, watch};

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

    fn runtime_dir() -> Result<PathBuf> {
        let dir = runtime_dir_named(RUNTIME_NAME)?;
        if let Err(e) = fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
        {
            return Err(e).context("could not create Computer Link's local control directory");
        }
        private_directory(&dir, &fs::symlink_metadata(&dir)?)?;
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
            private_directory(&root, &fs::symlink_metadata(&root)?)?;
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
            Ok(_) if std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland") => {
                Ok("Requires a Linux X11 desktop session")
            }
            Ok(_) if binary_path()?.is_file() => Ok("Enabled"),
            Ok(_) => Ok("Installed executable is missing"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Ok("Run cl config to register startup")
            }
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

    /// Whether this process runs in an X11 desktop that can host.
    pub fn graphical_session() -> bool {
        std::env::var_os("DISPLAY").is_some()
            && match std::env::var("XDG_SESSION_TYPE").as_deref() {
                Ok("x11") => true,
                Ok("wayland") => false,
                _ => std::env::var_os("WAYLAND_DISPLAY").is_none(),
            }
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
                println!(
                    "       Open a new terminal to use `cl`. If it is still unavailable, run:"
                );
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
            ensure!(
                exe.is_file(),
                "run `cl config` to register hosting at sign-in"
            );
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

    fn lock(dir: &Path, name: &str) -> Result<Option<File>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(name))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    pub struct Control {
        _lock: File,
        listener: UnixListener,
        path: PathBuf,
    }

    impl Control {
        pub fn bind(name: &str) -> Result<Option<Self>> {
            let dir = runtime_dir()?;
            let Some(lock) = lock(&dir, &format!("{name}.lock"))? else {
                return Ok(None);
            };
            let path = dir.join(format!("{name}.sock"));
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            let listener =
                UnixListener::bind(&path).context("could not open local host control")?;
            Ok(Some(Self {
                _lock: lock,
                listener,
                path,
            }))
        }

        pub async fn serve(&self, state: watch::Receiver<State>, stop: oneshot::Sender<()>) {
            while let Ok((mut peer, _)) = self.listener.accept().await {
                if !peer.peer_cred().is_ok_and(|c| c.uid() == uid()) {
                    continue;
                }
                let request =
                    tokio::time::timeout(Duration::from_millis(300), peer.read_u8()).await;
                let current = state.borrow().clone();
                if matches!(request, Ok(Ok(b'Q'))) {
                    let _ = stop.send(());
                    return;
                }
                if matches!(request, Ok(Ok(b'S')))
                    && let Ok(data) = serde_json::to_vec(&current)
                {
                    let _ = tokio::time::timeout(Duration::from_millis(300), peer.write_all(&data))
                        .await;
                } else if matches!(request, Ok(Ok(b'T')))
                    && let Ok(data) = serde_json::to_vec(&crate::transfer::active_transfers())
                {
                    let _ = tokio::time::timeout(Duration::from_millis(300), peer.write_all(&data))
                        .await;
                }
            }
        }
    }

    impl Drop for Control {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    async fn request(socket: &Path, op: u8) -> Result<Option<State>> {
        tokio::time::timeout(HANDOFF, async {
            let mut socket = match UnixStream::connect(socket).await {
                Ok(s) => s,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e.into()),
            };
            ensure!(
                socket.peer_cred()?.uid() == uid(),
                "unexpected local control socket owner"
            );
            socket.write_u8(op).await?;
            let mut data = Vec::new();
            socket.take(4096).read_to_end(&mut data).await?;
            if op == b'Q' {
                Ok(Some(State::Stopped))
            } else {
                Ok(Some(serde_json::from_slice(&data)?))
            }
        })
        .await
        .context("local host control did not respond")?
    }

    pub async fn status() -> Result<State> {
        let dir = runtime_dir()?;
        if let Some(status) = request(&dir.join("host.sock"), b'S').await? {
            return Ok(status);
        }
        if let Some(status) = request(&dir.join("supervisor.sock"), b'S').await? {
            return Ok(status);
        }
        if lock(&dir, "supervisor.lock")?.is_none() || lock(&dir, "host.lock")?.is_none() {
            return Ok(State::Starting);
        }
        Ok(State::Stopped)
    }

    /// Active file transfers currently running on this computer's host.
    pub async fn transfers() -> Result<Vec<crate::transfer::ActiveTransfer>> {
        let dir = runtime_dir()?;
        request_transfers(&dir.join("host.sock")).await
    }

    async fn request_transfers(socket: &Path) -> Result<Vec<crate::transfer::ActiveTransfer>> {
        tokio::time::timeout(HANDOFF, async {
            let mut socket = match UnixStream::connect(socket).await {
                Ok(s) => s,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    return Ok(Vec::new());
                }
                Err(e) => return Err(e.into()),
            };
            ensure!(
                socket.peer_cred()?.uid() == uid(),
                "unexpected local control socket owner"
            );
            socket.write_u8(b'T').await?;
            let mut data = Vec::new();
            socket.take(65536).read_to_end(&mut data).await?;
            if data.is_empty() {
                // Older host builds ignore `T` and close without replying.
                return Ok(Vec::new());
            }
            Ok(serde_json::from_slice(&data)?)
        })
        .await
        .context("local host control did not respond")?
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
        let _ = request(&dir.join("supervisor.sock"), b'Q').await?;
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
        let supervisor = request(&dir.join("supervisor.sock"), b'Q').await?;
        if supervisor.is_none() {
            let _ = request(&dir.join("host.sock"), b'Q').await?;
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

    async fn launch(exe: &Path, automatic: bool) -> Result<()> {
        ensure!(
            graphical_session(),
            "background hosting requires a Linux X11 desktop session"
        );
        let dir = runtime_dir()?;
        if status().await?.active() || (automatic && stopped_this_login(&dir)) {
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
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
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
    /// running until hosting is stopped or the login ends. When an update or
    /// `cl config` replaces the program, it moves onto the new one once nobody
    /// is connected, by running it in place of this process.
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

    /// Resolves once `program` was replaced and the managed host has no
    /// session, so moving to the new version ends nothing.
    async fn replaced_while_idle(program: &Program, dir: &Path) {
        loop {
            tokio::time::sleep(super::LOOK_EVERY).await;
            if program.replaced()
                && !crate::update::in_progress()
                && !matches!(
                    request(&dir.join("host.sock"), b'S').await,
                    Ok(Some(State::Busy(_)))
                )
            {
                return;
            }
        }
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
            // SAFETY: prctl and getppid are async-signal-safe on Linux. The
            // parent check covers a supervisor exit before prctl took effect.
            let parent = std::process::id();
            unsafe {
                command.pre_exec(move || {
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
            let replaced = tokio::select! {
                exit = child.wait() => Err(exit?),
                _ = &mut shutdown => Ok(false),
                _ = replaced_while_idle(&program, &dir) => Ok(true),
            };
            // A host killed mid-session can't lock the desktop it unlocked.
            let exit = match replaced {
                Err(exit) => {
                    crate::seat::relock_left_unlocked();
                    exit
                }
                Ok(replaced) => {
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
                    return Ok(replaced.then_some(program));
                }
            };
            if stopped.exists() || (exit.success() && lock(&dir, "host.lock")?.is_none()) {
                return Ok(None);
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
}

#[cfg(target_os = "macos")]
mod macos {
    use std::fs::{self, File, OpenOptions, TryLockError};
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use anyhow::{Context, Result, ensure};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::{oneshot, watch};

    use super::State;

    const HANDOFF: Duration = Duration::from_secs(3);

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

    fn runtime_dir() -> Result<PathBuf> {
        let dir = PathBuf::from(format!("/tmp/computer-link-{}", uid()));
        if let Err(e) = fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
        {
            return Err(e).context("could not create Computer Link's local control directory");
        }
        private_directory(&dir, &fs::symlink_metadata(&dir)?)?;
        Ok(dir)
    }

    fn lock(dir: &Path, name: &str) -> Result<Option<File>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(name))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    pub struct Control {
        _lock: File,
        listener: UnixListener,
        path: PathBuf,
    }

    impl Control {
        pub fn bind(name: &str) -> Result<Option<Self>> {
            let dir = runtime_dir()?;
            let Some(lock) = lock(&dir, &format!("{name}.lock"))? else {
                return Ok(None);
            };
            let path = dir.join(format!("{name}.sock"));
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            let listener =
                UnixListener::bind(&path).context("could not open local host control")?;
            Ok(Some(Self {
                _lock: lock,
                listener,
                path,
            }))
        }

        pub async fn serve(&self, state: watch::Receiver<State>, stop: oneshot::Sender<()>) {
            while let Ok((mut peer, _)) = self.listener.accept().await {
                if !peer.peer_cred().is_ok_and(|c| c.uid() == uid()) {
                    continue;
                }
                let request =
                    tokio::time::timeout(Duration::from_millis(300), peer.read_u8()).await;
                let current = state.borrow().clone();
                if matches!(request, Ok(Ok(b'Q'))) {
                    let _ = stop.send(());
                    return;
                }
                if matches!(request, Ok(Ok(b'S')))
                    && let Ok(data) = serde_json::to_vec(&current)
                {
                    let _ = tokio::time::timeout(Duration::from_millis(300), peer.write_all(&data))
                        .await;
                } else if matches!(request, Ok(Ok(b'T')))
                    && let Ok(data) = serde_json::to_vec(&crate::transfer::active_transfers())
                {
                    let _ = tokio::time::timeout(Duration::from_millis(300), peer.write_all(&data))
                        .await;
                }
            }
        }
    }

    impl Drop for Control {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    async fn request(socket: &Path, op: u8) -> Result<Option<State>> {
        tokio::time::timeout(HANDOFF, async {
            let mut socket = match UnixStream::connect(socket).await {
                Ok(s) => s,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e.into()),
            };
            ensure!(
                socket.peer_cred()?.uid() == uid(),
                "unexpected local control socket owner"
            );
            socket.write_u8(op).await?;
            let mut data = Vec::new();
            socket.take(4096).read_to_end(&mut data).await?;
            if op == b'Q' {
                Ok(Some(State::Stopped))
            } else if data.is_empty() {
                Ok(None)
            } else {
                Ok(Some(serde_json::from_slice(&data)?))
            }
        })
        .await
        .context("local host control did not respond")?
    }

    pub fn register_power_agent(exe: &Path) -> Result<()> {
        let home = std::env::home_dir().context("could not find your home directory")?;
        let agents = home.join("Library/LaunchAgents");
        let path = agents.join("com.computer-link.power-agent.plist");
        let exe_str = exe
            .to_str()
            .context("installation path must be valid UTF-8")?;
        let escaped = xml_escape(exe_str);
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \t<key>Label</key>\n\
             \t<string>com.computer-link.power-agent</string>\n\
             \t<key>ProgramArguments</key>\n\
             \t<array>\n\
             \t\t<string>{escaped}</string>\n\
             \t\t<string>power-agent</string>\n\
             \t\t<string>--background</string>\n\
             \t</array>\n\
             \t<key>RunAtLoad</key>\n\
             \t<true/>\n\
             </dict>\n\
             </plist>\n"
        );
        if fs::read_to_string(&path).ok().as_deref() == Some(body.as_str()) {
            return Ok(());
        }
        crate::settings::atomic_write(&path, |file| {
            std::io::Write::write_all(file, body.as_bytes())?;
            Ok(())
        })
    }

    fn xml_escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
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

    /// Active file transfers currently running on this computer's host.
    pub async fn transfers() -> Result<Vec<crate::transfer::ActiveTransfer>> {
        let dir = runtime_dir()?;
        request_transfers(&dir.join("host.sock")).await
    }

    async fn request_transfers(socket: &Path) -> Result<Vec<crate::transfer::ActiveTransfer>> {
        tokio::time::timeout(HANDOFF, async {
            let mut socket = match UnixStream::connect(socket).await {
                Ok(s) => s,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    return Ok(Vec::new());
                }
                Err(e) => return Err(e.into()),
            };
            ensure!(
                socket.peer_cred()?.uid() == uid(),
                "unexpected local control socket owner"
            );
            socket.write_u8(b'T').await?;
            let mut data = Vec::new();
            socket.take(65536).read_to_end(&mut data).await?;
            if data.is_empty() {
                return Ok(Vec::new());
            }
            Ok(serde_json::from_slice(&data)?)
        })
        .await
        .context("local host control did not respond")?
    }

    fn host_log() -> Result<File> {
        use std::os::unix::fs::OpenOptionsExt;

        let path = crate::settings::data_dir()?.join("host.log");
        if fs::metadata(&path).is_ok_and(|meta| meta.len() > 1024 * 1024) {
            let _ = fs::rename(&path, path.with_extension("log.1"));
        }
        Ok(OpenOptions::new()
            .mode(0o600)
            .create(true)
            .append(true)
            .open(path)?)
    }

    pub async fn status() -> Result<State> {
        let dir = runtime_dir()?;
        if let Some(state) = request(&dir.join("host.sock"), b'S').await? {
            return Ok(state);
        }
        if lock(&dir, "host.lock")?.is_none() {
            return Ok(State::Starting);
        }
        Ok(State::Stopped)
    }

    pub async fn start() -> Result<()> {
        let dir = runtime_dir()?;
        if status().await?.active() {
            return Ok(());
        }
        let exe = std::env::current_exe()?;
        let mut command = Command::new(&exe);
        command
            .arg("host")
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        match host_log() {
            Ok(log) => {
                command.stderr(Stdio::from(log));
            }
            Err(e) => {
                log::warn!("could not open the host log: {e:#}");
                command.stderr(Stdio::null());
            }
        }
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
            .context("could not start Computer Link host")?;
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

    pub async fn stop() -> Result<()> {
        let dir = runtime_dir()?;
        let _ = request(&dir.join("host.sock"), b'Q').await?;
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if lock(&dir, "host.lock")?.is_some() {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("host is still shutting down")??;
        Ok(())
    }
}
