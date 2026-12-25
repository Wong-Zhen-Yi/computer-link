//! Background hosting on Windows: the same model as Linux (a supervisor that
//! restarts `computer-link host --managed`), with Windows mechanisms.
//!
//! - **Startup:** one value under `HKCU\...\CurrentVersion\Run`, so Computer
//!   Link shows once in Task Manager's Startup apps, where it can be turned
//!   off. Task Manager records that under `Explorer\StartupApproved\Run`,
//!   which [`startup_status`] reads. The entry starts the phone power
//!   service, then hosts if Host at sign-in is on, so it stays registered
//!   while hosting is off.
//! - **Tray:** the supervisor shows a notification-area icon while it runs
//!   (`crate::tray`).
//! - **Control:** per-user named pipes instead of Unix sockets, with the same
//!   one-byte requests (`S` status, `Q` quit). Lock files in Computer Link's
//!   data folder say which processes are running.
//! - **Child cleanup:** the managed host runs in a job object that closes with
//!   the supervisor, so ending the supervisor in Task Manager ends hosting.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
use tokio::sync::{oneshot, watch};
use windows_registry::CURRENT_USER;

use super::control::{
    self, ControlOp, MAX_STATE_BYTES, MAX_TRANSFERS_BYTES, OP_STATUS, OP_STOP, OP_TRANSFERS,
};
use super::{State, shutdown_signal};
use crate::settings::{Settings, data_dir};
use crate::update::Program;

const HANDOFF: Duration = Duration::from_secs(3);
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const APPROVED_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
/// The Run value's name. Task Manager shows the program's own name,
/// `computer-link`.
const RUN_VALUE: &str = "Computer Link";
/// The pipe names' prefix.
const PIPE_PREFIX: &str = "computer-link";
const DISABLED: &str = "Turned off in Task Manager's Startup apps";
/// The process starts without a console window.
const DETACHED_PROCESS: u32 = 0x0000_0008;
const ERROR_PIPE_BUSY: i32 = 231;

/// Lock files, the stop marker and the login it applies to.
fn run_dir() -> Result<PathBuf> {
    let dir = data_dir()?.join("run");
    fs::create_dir_all(&dir).context("could not create Computer Link's local control folder")?;
    Ok(dir)
}

/// A pipe name only this Windows account uses.
fn pipe_name(name: &str) -> String {
    let user: String = std::env::var("USERNAME")
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!(r"\\.\pipe\{PIPE_PREFIX}-{user}-{name}")
}

/// The program that startup runs. Windows has no per-user copy: Computer
/// Link runs from where `computer-link.exe` is, and updates replace it in
/// place.
pub fn binary_path() -> Result<PathBuf> {
    Ok(std::env::current_exe()?)
}

fn startup_command(exe: &Path) -> Result<String> {
    startup_entry(exe, "background-host --login")
}

fn startup_entry(exe: &Path, args: &str) -> Result<String> {
    let exe = exe
        .to_str()
        .context("installation path must be valid Unicode")?;
    ensure!(!exe.contains('"'), "invalid startup executable path");
    Ok(format!("\"{exe}\" {args}"))
}

fn registered() -> Option<String> {
    CURRENT_USER.open(RUN_KEY).ok()?.get_string(RUN_VALUE).ok()
}

/// Whether Task Manager's Startup apps has Computer Link turned off. Its
/// first byte is even when enabled and odd when disabled.
fn disabled_in_task_manager() -> bool {
    disabled_value(RUN_VALUE).is_some()
}

/// Task Manager's record for `name` when it says turned off.
fn disabled_value(name: &str) -> Option<Vec<u8>> {
    CURRENT_USER
        .open(APPROVED_KEY)
        .and_then(|key| key.get_value(name))
        .ok()
        .map(|value| value.to_vec())
        .filter(|value| value.first().is_some_and(|b| b & 1 == 1))
}

pub fn startup_status(settings: &Settings) -> Result<&'static str> {
    if !settings.autostart {
        return Ok("Off");
    }
    let Some(command) = registered() else {
        return Ok("Turn on Host at sign-in to register startup");
    };
    if disabled_in_task_manager() {
        return Ok(DISABLED);
    }
    if command != startup_command(&binary_path()?)? {
        return Ok("Registered for another copy of Computer Link. Turn Host at sign-in off and on");
    }
    Ok("Enabled")
}

fn register(exe: &Path) -> Result<()> {
    let key = CURRENT_USER.create(RUN_KEY)?;
    key.set_string(RUN_VALUE, startup_command(exe)?)?;
    // Turning Host at sign-in on in Computer Link also turns it back on in
    // Task Manager.
    if let Ok(approved) = CURRENT_USER.create(APPROVED_KEY) {
        let _ = approved.remove_value(RUN_VALUE);
    }
    Ok(())
}

fn remove_registration() -> Result<()> {
    if let Ok(key) = CURRENT_USER.create(RUN_KEY)
        && key.get_string(RUN_VALUE).is_ok()
    {
        key.remove_value(RUN_VALUE)?;
    }
    if let Ok(approved) = CURRENT_USER.create(APPROVED_KEY) {
        let _ = approved.remove_value(RUN_VALUE);
    }
    Ok(())
}

/// Registers startup when it is wanted but missing or points to another
/// copy. Returns whether it changed anything. Used by `cl config`, which
/// doesn't override a Task Manager "Disabled".
pub fn ensure_registered(settings: &Settings) -> Result<bool> {
    let exe = binary_path()?;
    let command = startup_command(&exe)?;
    if !settings.autostart || registered().as_deref() == Some(&command) {
        return Ok(false);
    }
    CURRENT_USER
        .create(RUN_KEY)?
        .set_string(RUN_VALUE, command)?;
    Ok(true)
}

pub async fn set_autostart(enabled: bool) -> Result<()> {
    if enabled {
        register(&binary_path()?)?;
        Settings::update(|settings| {
            settings.autostart = true;
            Ok(())
        })?;
        start().await?;
    } else {
        // The startup entry stays: it also starts phone power, and the
        // supervisor it runs exits at once while Host at sign-in is off.
        Settings::update(|settings| {
            settings.autostart = false;
            Ok(())
        })?;
        stop().await?;
    }
    Ok(())
}

/// Phone power starts from Computer Link's single startup entry. Registers
/// that entry for this copy, without overriding a Task Manager "Disabled".
pub fn register_power_agent(exe: &Path) -> Result<()> {
    let command = startup_command(exe)?;
    if registered().as_deref() != Some(command.as_str()) {
        CURRENT_USER
            .create(RUN_KEY)?
            .set_string(RUN_VALUE, command)?;
    }
    Ok(())
}

pub fn power_agent_running() -> Result<bool> {
    Ok(lock(&run_dir()?, "phone-power.lock")?.is_none())
}

/// Stops a running background power service synchronously and waits until
/// its lock is released, so an updated binary can replace it cleanly.
pub fn stop_power_agent_blocking() -> Result<()> {
    use std::io::Write;

    let pipe = pipe_name("phone-power");
    let open_deadline = std::time::Instant::now() + Duration::from_millis(500);
    while std::time::Instant::now() < open_deadline {
        match OpenOptions::new().read(true).write(true).open(&pipe) {
            Ok(mut handle) => {
                let _ = handle.write_all(b"Q");
                let _ = handle.flush();
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break,
        }
    }
    let dir = run_dir()?;
    let deadline = std::time::Instant::now() + Duration::from_millis(2500);
    while std::time::Instant::now() < deadline {
        if lock(&dir, "phone-power.lock")?.is_some() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!("previous phone power service did not exit in time")
}

async fn uninstall_power_agent() -> Result<()> {
    let _ = request("phone-power", b'Q').await?;
    Ok(())
}

/// Removes the startup entry and stops hosting. Used by `cl uninstall`.
pub async fn uninstall() -> Result<()> {
    uninstall_power_agent().await?;
    remove_registration()?;
    stop().await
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
    pipe: String,
}

impl Control {
    pub fn bind(name: &str) -> Result<Option<Self>> {
        let Some(lock) = lock(&run_dir()?, &format!("{name}.lock"))? else {
            return Ok(None);
        };
        Ok(Some(Self {
            _lock: lock,
            pipe: pipe_name(name),
        }))
    }

    pub async fn serve(&self, state: watch::Receiver<State>, stop: oneshot::Sender<()>) {
        // The first instance fails if another process already owns the name.
        let mut server = match ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&self.pipe)
        {
            Ok(server) => server,
            Err(e) => {
                log::warn!("could not open local host control: {e}");
                return std::future::pending().await;
            }
        };
        loop {
            if server.connect().await.is_err() {
                continue;
            }
            let mut peer = server;
            server = match ServerOptions::new()
                .reject_remote_clients(true)
                .create(&self.pipe)
            {
                Ok(next) => next,
                Err(e) => {
                    log::warn!("local host control stopped: {e}");
                    return std::future::pending().await;
                }
            };
            let request = tokio::time::timeout(Duration::from_millis(300), peer.read_u8()).await;
            let Ok(Ok(byte)) = request else {
                continue;
            };
            let Some(op) = ControlOp::from_byte(byte) else {
                continue;
            };
            let payload = match op {
                ControlOp::Transfers => {
                    control::encode_transfers(&crate::transfer::active_transfers())
                }
                ControlOp::Stop => control::encode_state(&State::Stopped),
                ControlOp::Status => control::encode_state(&state.borrow().clone()),
            };
            if let Ok(data) = payload {
                let reply = async {
                    peer.write_u32(data.len() as u32).await?;
                    peer.write_all(&data).await?;
                    // Closing the pipe before the client reads would discard
                    // the reply, so wait for the client to hang up.
                    let mut rest = [0u8; 1];
                    let _ = peer.read(&mut rest).await;
                    io::Result::Ok(())
                };
                let _ = tokio::time::timeout(Duration::from_millis(500), reply).await;
            }
            if op == ControlOp::Stop {
                let _ = stop.send(());
                return;
            }
        }
    }
}

async fn request(name: &str, op: u8) -> Result<Option<State>> {
    request_pipe(&pipe_name(name), op).await
}

async fn request_pipe(pipe: &str, op: u8) -> Result<Option<State>> {
    tokio::time::timeout(HANDOFF, async {
        let mut client = loop {
            match ClientOptions::new().open(pipe) {
                Ok(client) => break client,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => return Err(e.into()),
            }
        };
        client.write_u8(op).await?;
        let len = client.read_u32().await? as usize;
        ensure!(len <= MAX_STATE_BYTES, "unexpected local control reply");
        let mut data = vec![0; len];
        client.read_exact(&mut data).await?;
        Ok(Some(control::decode_state(&data)?))
    })
    .await
    .context("local host control did not respond")?
}

pub async fn status() -> Result<State> {
    if let Some(status) = request("host", OP_STATUS).await? {
        return Ok(status);
    }
    if let Some(status) = request("supervisor", OP_STATUS).await? {
        return Ok(status);
    }
    let dir = run_dir()?;
    if lock(&dir, "supervisor.lock")?.is_none() || lock(&dir, "host.lock")?.is_none() {
        return Ok(State::Starting);
    }
    Ok(State::Stopped)
}

/// Active file transfers currently running on this computer's host.
pub async fn transfers() -> Result<Vec<crate::transfer::ActiveTransfer>> {
    request_transfers_pipe(&pipe_name("host")).await
}

async fn request_transfers_pipe(pipe: &str) -> Result<Vec<crate::transfer::ActiveTransfer>> {
    tokio::time::timeout(HANDOFF, async {
        let mut client = loop {
            match ClientOptions::new().open(pipe) {
                Ok(client) => break client,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => return Err(e.into()),
            }
        };
        client.write_u8(OP_TRANSFERS).await?;
        let len = match client.read_u32().await {
            Ok(len) => len as usize,
            // Older host builds ignore `T` and close without replying.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
                ) =>
            {
                return Ok(Vec::new());
            }
            Err(e) => return Err(e.into()),
        };
        ensure!(len <= MAX_TRANSFERS_BYTES, "unexpected local control reply");
        let mut data = vec![0; len];
        client.read_exact(&mut data).await?;
        control::decode_transfers(&data)
    })
    .await
    .context("local host control did not respond")?
}

/// Identifies this Windows sign-in: the logon session's ID, which changes
/// each time the user signs in.
fn login_id() -> String {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_QUERY, TOKEN_STATISTICS, TokenStatistics,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: the token handle is closed below, and GetTokenInformation
    // writes at most `size_of::<TOKEN_STATISTICS>()` bytes into `stats`.
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return String::new();
        }
        let mut stats: TOKEN_STATISTICS = std::mem::zeroed();
        let mut len = 0;
        let ok = GetTokenInformation(
            token,
            TokenStatistics,
            (&raw mut stats).cast(),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut len,
        );
        CloseHandle(token);
        if ok == 0 {
            return String::new();
        }
        let id = stats.AuthenticationId;
        format!("{:08x}{:08x}", id.HighPart as u32, id.LowPart)
    }
}

fn stopped_this_login(dir: &Path) -> bool {
    dir.join("stop").exists()
        && fs::read_to_string(dir.join("login")).unwrap_or_default() == login_id()
}

/// Records an explicit stop, so startup doesn't host again until the next
/// sign-in or an explicit Start hosting.
fn mark_stopped(dir: &Path) -> Result<()> {
    fs::write(dir.join("stop"), b"")?;
    fs::write(dir.join("login"), login_id())?;
    Ok(())
}

/// Called from inside `cl host --managed` when a remote peer sends
/// `Request::StopHosting`: marks the login stopped and asks the supervisor
/// to exit without blocking on this process's own `host.lock`.
pub async fn stop_from_host() -> Result<()> {
    let dir = run_dir()?;
    mark_stopped(&dir)?;
    let _ = request("supervisor", OP_STOP).await?;
    Ok(())
}

pub async fn stop() -> Result<()> {
    let dir = run_dir()?;
    mark_stopped(&dir)?;
    if request("supervisor", OP_STOP).await?.is_none() {
        let _ = request("host", OP_STOP).await?;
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
    if status().await?.active() {
        return Ok(());
    }
    let exe = binary_path()?;
    let exe = if exe.is_file() {
        exe
    } else {
        std::env::current_exe()?
    };
    let mut child = std::process::Command::new(exe)
        .arg("background-host")
        .creation_flags(DETACHED_PROCESS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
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
    .context("host did not start")??;
    Ok(())
}

/// Closes the console startup opens for this process and sends its log
/// (stderr) to host.log instead, so a supervisor that fails says why there.
pub fn detach_console() {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::System::Console::{FreeConsole, STD_ERROR_HANDLE, SetStdHandle};
    // SAFETY: FreeConsole has no preconditions. The log file's handle is
    // deliberately leaked so it stays valid as stderr for the whole process.
    unsafe {
        FreeConsole();
        if let Ok(log) = host_log() {
            SetStdHandle(STD_ERROR_HANDLE, log.into_raw_handle().cast());
        }
    }
}

fn host_log() -> Result<File> {
    let path = data_dir()?.join("host.log");
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > 1024 * 1024) {
        let _ = fs::rename(&path, path.with_extension("log.1"));
    }
    Ok(OpenOptions::new().create(true).append(true).open(path)?)
}

/// A job object that ends its processes when the supervisor exits, however
/// it exits.
pub(crate) struct Job(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: a job handle can be used from any thread.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

impl Job {
    pub(crate) fn new() -> Result<Self> {
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        // SAFETY: a plain Win32 call with valid arguments.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                bail!(
                    "could not create a job object: {}",
                    io::Error::last_os_error()
                );
            }
            let job = Self(job);
            job.limit(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
            Ok(job)
        }
    }

    /// Lets processes still in the job outlive it.
    pub(crate) fn release(&self) -> Result<()> {
        self.limit(0)
    }

    fn limit(&self, flags: u32) -> Result<()> {
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        // SAFETY: the job handle is open, and `info` outlives the call.
        unsafe {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = flags;
            if SetInformationJobObject(
                self.0,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                let e = io::Error::last_os_error();
                bail!("could not set up a job object: {e}");
            }
        }
        Ok(())
    }

    fn assign(&self, child: &tokio::process::Child) {
        if let Some(handle) = child.raw_handle()
            && let Err(e) = self.assign_handle(handle)
        {
            log::warn!("the managed host may outlive the supervisor: {e:#}");
        }
    }

    pub(crate) fn assign_handle(&self, handle: std::os::windows::io::RawHandle) -> Result<()> {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        // SAFETY: the handle belongs to the running child.
        if unsafe { AssignProcessToJobObject(self.0, handle.cast()) } == 0 {
            return Err(io::Error::last_os_error()).context("could not assign process to job");
        }
        Ok(())
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateJobObjectW and is closed once.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

/// `computer-link background-host`: shows the tray icon and keeps
/// `computer-link host --managed` running until hosting is stopped or the
/// user signs out. When an update or `cl config` replaces the program, it
/// moves onto the new one once nobody is connected: this supervisor lets go
/// of its locks, pipes and tray icon, then starts the new program the same
/// way and exits.
pub async fn supervise(login: bool) -> Result<()> {
    if login && Settings::read().is_ok_and(|settings| settings.power_agent) {
        // Phone power shares this startup entry but runs independently of
        // hosting when opted in, so it can start even when Host at sign-in is off.
        if let Err(e) = binary_path().and_then(|exe| crate::phone::start(&exe)) {
            log::warn!("{e:#}");
        }
    }
    let Some(program) = supervise_until_replaced(login).await? else {
        return Ok(());
    };
    log::info!("restarting the background host on the new version");
    restart_on(program.path(), login)
}

fn restart_on(exe: &Path, login: bool) -> Result<()> {
    let mut command = std::process::Command::new(exe);
    command.arg("background-host");
    if login {
        command.arg("--login");
    }
    command
        .creation_flags(DETACHED_PROCESS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("could not restart the background host on the new version")?;
    Ok(())
}

/// Supervises until hosting stops, or returns the replaced program.
async fn supervise_until_replaced(login: bool) -> Result<Option<Program>> {
    if login && startup_status(&Settings::read()?)? != "Enabled" {
        return Ok(None);
    }
    let dir = run_dir()?;
    let Some(control) = Control::bind("supervisor")? else {
        return Ok(None);
    };
    let stopped = dir.join("stop");
    // Startup runs again only at the next sign-in. Only that, or an explicit
    // Start hosting, clears a stop for the current login.
    if login && stopped_this_login(&dir) {
        return Ok(None);
    }
    match fs::remove_file(&stopped) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    fs::write(dir.join("login"), login_id())?;

    let (state, reader) = watch::channel(State::Starting);
    let (stop, _) = oneshot::channel();
    let (tray_stop, tray_stopped) = oneshot::channel();
    let tray = crate::tray::spawn(reader.clone(), tray_stop);
    let shutdown = async {
        tokio::select! {
            _ = shutdown_signal() => {},
            _ = control.serve(reader, stop) => {},
            _ = tray_stopped => {
                if let Err(e) = mark_stopped(&dir) {
                    log::warn!("could not record the stop: {e:#}");
                }
            },
        }
    };
    tokio::pin!(shutdown);
    let job = Job::new().inspect_err(|e| log::warn!("{e:#}")).ok();
    let mut delay = Duration::from_secs(1);
    let program = Program::running()?;
    let exe = program.path().to_path_buf();
    let result = loop {
        if stopped.exists() {
            break Ok(None);
        }
        state.send_replace(State::Starting);
        if let Some(tray) = &tray {
            tray.wake();
        }
        let began = tokio::time::Instant::now();
        let mut command = tokio::process::Command::new(&exe);
        command
            .arg("host")
            .arg("--managed")
            .creation_flags(crate::CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        match host_log() {
            Ok(log) => {
                command.stderr(Stdio::from(log));
            }
            Err(e) => log::warn!("could not open the host log: {e:#}"),
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => break Err(anyhow::Error::from(e).context("could not start managed host")),
        };
        if let Some(job) = &job {
            job.assign(&child);
        }
        // Report the managed host's state, which the tray shows. Poll quickly
        // while starting so the tray updates immediately, then slow to 5 s once
        // the host is in a steady state instead of opening a named pipe twice a
        // second forever.
        let tray_ref = tray.as_ref();
        let relay = async {
            loop {
                let wait = if matches!(*state.borrow(), State::Starting) {
                    Duration::from_millis(500)
                } else {
                    Duration::from_secs(5)
                };
                tokio::time::sleep(wait).await;
                if let Ok(Some(current)) = request("host", b'S').await {
                    let changed = state.send_if_modified(|s| {
                        let changed = *s != current;
                        *s = current;
                        changed
                    });
                    if changed && let Some(tray) = tray_ref {
                        tray.wake();
                    }
                }
            }
        };
        let exit = tokio::select! {
            exit = child.wait() => exit?,
            _ = relay => unreachable!(),
            _ = &mut shutdown => {
                // Ask the host to finish its sessions, then force it.
                let _ = request("host", b'Q').await;
                if tokio::time::timeout(Duration::from_secs(5), child.wait()).await.is_err() {
                    let _ = child.kill().await;
                }
                break Ok(None);
            }

        };
        if stopped.exists() || (exit.success() && lock(&dir, "host.lock")?.is_none()) {
            break Ok(None);
        }
        if exit.code() == Some(crate::host::EXIT_UPDATED) {
            break Ok(Some(program));
        }
        if began.elapsed() >= Duration::from_secs(60) {
            delay = Duration::from_secs(1);
        }
        state.send_replace(State::Blocked(format!(
            "Host exited ({exit}). Retrying in {} s. See host.log for details.",
            delay.as_secs()
        )));
        if let Some(tray) = &tray {
            tray.wake();
        }
        tokio::select! {
            _ = tokio::time::sleep(delay) => {},
            _ = &mut shutdown => break Ok(None),
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    };
    drop(tray);
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn startup_command_quotes_the_program() {
        assert_eq!(
            super::startup_command(std::path::Path::new(
                r"C:\Program Files\Computer Link\computer-link.exe"
            ))
            .unwrap(),
            r#""C:\Program Files\Computer Link\computer-link.exe" background-host --login"#
        );
        assert!(
            super::startup_command(std::path::Path::new(r#"C:\a"b\computer-link.exe"#)).is_err()
        );
    }
}
