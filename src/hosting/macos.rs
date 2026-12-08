//! macOS background host supervision and Unix control socket.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{oneshot, watch};

use super::State;
use super::control::{
    self, ControlOp, MAX_STATE_BYTES, MAX_TRANSFERS_BYTES, OP_STATUS, OP_STOP, OP_TRANSFERS,
};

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
    let dir = PathBuf::from(format!("/tmp/computer-link-{}", uid()));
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
        let listener = UnixListener::bind(&path).context("could not open local host control")?;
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
            let request = tokio::time::timeout(Duration::from_millis(300), peer.read_u8()).await;
            let Ok(Ok(byte)) = request else {
                continue;
            };
            match ControlOp::from_byte(byte) {
                Some(ControlOp::Stop) => {
                    let _ = stop.send(());
                    return;
                }
                Some(ControlOp::Status) => {
                    let current = state.borrow().clone();
                    if let Ok(data) = control::encode_state(&current) {
                        let _ =
                            tokio::time::timeout(Duration::from_millis(300), peer.write_all(&data))
                                .await;
                    }
                }
                Some(ControlOp::Transfers) => {
                    if let Ok(data) =
                        control::encode_transfers(&crate::transfer::active_transfers())
                    {
                        let _ =
                            tokio::time::timeout(Duration::from_millis(300), peer.write_all(&data))
                                .await;
                    }
                }
                None => {}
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
        socket
            .take(MAX_STATE_BYTES as u64)
            .read_to_end(&mut data)
            .await?;
        if op == OP_STOP {
            Ok(Some(State::Stopped))
        } else {
            Ok(Some(control::decode_state(&data)?))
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
        socket.write_u8(OP_TRANSFERS).await?;
        let mut data = Vec::new();
        socket
            .take(MAX_TRANSFERS_BYTES as u64)
            .read_to_end(&mut data)
            .await?;
        control::decode_transfers(&data)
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
    if let Some(state) = request(&dir.join("host.sock"), OP_STATUS).await? {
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
    let _ = request(&dir.join("host.sock"), OP_STOP).await?;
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
