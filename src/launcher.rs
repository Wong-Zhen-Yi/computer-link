//! Keeps one Computer Link launcher open per login. Terminal commands reach the open
//! launcher through files in Computer Link's data directory:
//!
//! - `launcher.lock` is locked by the open launcher for as long as it runs.
//! - `launcher-restart.lock` is locked by `cl restart` to ask it to close.
//! - `launcher-closing.lock` is locked by a launcher that agreed to close, until
//!   it exits, so `cl restart` waits for it however long saving takes.
//! - `launcher-focus` is rewritten by a second launch to bring the window forward,
//!   or, from a plain `cl`, to ask it to restart unless something is running
//!   from it ([`RESTART_MARK`]).

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

const INSTANCE: &str = "launcher.lock";
const RESTART: &str = "launcher-restart.lock";
const CLOSING: &str = "launcher-closing.lock";
const FOCUS: &str = "launcher-focus";
const LOG: &str = "launcher.log";
/// Rotate `launcher.log` into `launcher.log.1` once it grows past this size,
/// matching `host.log`, so failed launches stay available for analysis.
const LOG_ROTATE_AT: u64 = 1024 * 1024;
const POLL_EVERY: Duration = Duration::from_secs(1);
/// Starts the focus file when a plain `cl` asks the window to restart if idle.
const RESTART_MARK: &str = "restart";
/// How long a plain `cl` waits for the open launcher to agree to restart.
/// It polls every [`POLL_EVERY`], so silence after this means it stayed open.
const RESTART_ANSWER: Duration = Duration::from_secs(5);

/// What the open launcher has been asked to do.
pub enum Request {
    Close,
    Focus,
    /// Restart if nothing is running from this launcher, otherwise come
    /// forward. Agree with [`Signals::agree_to_close`].
    RestartIfIdle,
}

/// The open launcher's side of the requests above.
pub struct Signals {
    restart: File,
    closing: File,
    agreed_to_close: bool,
    focus: PathBuf,
    focus_seen: Option<Vec<u8>>,
}

impl Signals {
    /// Moves periodic lock/focus polling onto a dedicated background thread and
    /// calls `wake` only when a request actually arrives, avoiding a 1 Hz UI
    /// repaint loop on an idle or minimized launcher.
    pub fn start_background(self, wake: impl Fn() + Send + 'static) -> SignalWatcher {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        let Self {
            restart,
            closing,
            agreed_to_close,
            focus,
            mut focus_seen,
        } = self;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let (tx, rx) = mpsc::channel();
        let program = crate::update::Program::running().ok();
        std::thread::Builder::new()
            .name("launcher-signals".into())
            .spawn(move || {
                let mut ticks: u64 = 0;
                let mut last_replace_wake: Option<Instant> = None;
                while !stop_flag.load(Ordering::Acquire) {
                    match restart.try_lock_shared() {
                        Ok(()) => {
                            if let Err(e) = restart.unlock() {
                                let _ = tx.send(Err(e.into()));
                                wake();
                                return;
                            }
                        }
                        Err(TryLockError::WouldBlock) => {
                            let _ = tx.send(Ok(Request::Close));
                            wake();
                            return;
                        }
                        Err(TryLockError::Error(e)) => {
                            let _ = tx.send(Err(e.into()));
                            wake();
                            return;
                        }
                    }
                    let current = fs::read(&focus).ok();
                    if current.is_some() && current != focus_seen {
                        let restart_if_idle = current
                            .as_deref()
                            .is_some_and(|f| f.starts_with(RESTART_MARK.as_bytes()));
                        focus_seen = current;
                        let req = if restart_if_idle {
                            Request::RestartIfIdle
                        } else {
                            Request::Focus
                        };
                        if tx.send(Ok(req)).is_err() {
                            return;
                        }
                        wake();
                    }
                    // Wake an occluded, minimized, screen-locked, or App-Napped
                    // launcher when an update replaces its executable on disk.
                    if ticks.is_multiple_of(5)
                        && last_replace_wake
                            .is_none_or(|at| at.elapsed() >= Duration::from_secs(15))
                        && let Some(program) = &program
                        && program.replaced()
                        && !crate::update::in_progress()
                    {
                        last_replace_wake = Some(Instant::now());
                        wake();
                    }
                    ticks = ticks.wrapping_add(1);
                    std::thread::sleep(POLL_EVERY);
                }
            })
            .ok();
        SignalWatcher {
            rx,
            closing,
            agreed_to_close,
            stop,
        }
    }
}

/// Non-blocking receiver for [`Signals::start_background`].
pub struct SignalWatcher {
    rx: std::sync::mpsc::Receiver<Result<Request>>,
    closing: File,
    agreed_to_close: bool,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl SignalWatcher {
    /// Returns the next pending request without blocking or touching disk.
    pub fn poll(&mut self) -> Result<Option<Request>> {
        if self.agreed_to_close {
            return Ok(Some(Request::Close));
        }
        match self.rx.try_recv() {
            Ok(Ok(Request::Close)) => {
                self.closing.lock()?;
                self.agreed_to_close = true;
                Ok(Some(Request::Close))
            }
            Ok(Ok(req)) => Ok(Some(req)),
            Ok(Err(e)) => Err(e),
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Ok(None),
        }
    }

    /// Answers [`Request::RestartIfIdle`]: the window closes, and the
    /// waiting `cl` opens a new one once this process exits.
    pub fn agree_to_close(&mut self) -> Result<()> {
        self.closing.lock()?;
        self.agreed_to_close = true;
        Ok(())
    }
}

impl Drop for SignalWatcher {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
    }
}

/// Opens the launcher, or brings the open one to the front.
///
/// `ready` is created once this process either holds the launcher lock or has
/// asked the open launcher to come forward.
pub fn open(ready: Option<PathBuf>) -> Result<()> {
    crate::gui::check_display()?;
    let dir = data_dir()?;
    // Stays locked until this function returns, after the window closes.
    let instance = lock_file(&dir, INSTANCE)?;
    let first = try_lock(&instance)?;
    let signals = if first {
        Some(Signals {
            restart: lock_file(&dir, RESTART)?,
            closing: lock_file(&dir, CLOSING)?,
            agreed_to_close: false,
            focus: dir.join(FOCUS),
            focus_seen: fs::read(dir.join(FOCUS)).ok(),
        })
    } else {
        request_focus(&dir)?;
        None
    };
    if let Some(ready) = ready
        && let Err(e) = fs::write(&ready, b"")
    {
        log::warn!("could not report that Computer Link started: {e}");
    }
    match signals {
        Some(signals) => crate::gui::open_launcher(signals),
        None => {
            log::info!("Computer Link is already open. Its window was brought to the front");
            Ok(())
        }
    }
}

/// Whether this process was started from a terminal, which the launcher
/// should not hold open.
pub fn in_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() || std::io::stderr().is_terminal()
}

/// Opens the launcher detached from this terminal, so the terminal is free
/// again and closing it leaves the window open. Brings the open launcher to
/// the front instead if there is one.
pub fn open_detached() -> Result<()> {
    crate::gui::check_display()?;
    let dir = data_dir()?;
    // Checked here rather than in a child so the open launcher's log is not
    // truncated by a second launch.
    if !try_lock(&lock_file(&dir, INSTANCE)?)? {
        request_focus(&dir)?;
        log::info!("Computer Link is already open. Its window was brought to the front");
        return Ok(());
    }
    start_detached(&dir, "opened")
}

/// A plain `cl`: closes the open launcher and opens a new one detached from
/// this terminal, so it runs the version just installed. A launcher with a
/// session, backup or update build running would end it by closing, so `cl`
/// asks first, and brings it forward instead if the answer is no.
pub fn reopen_detached() -> Result<()> {
    crate::gui::check_display()?;
    let dir = data_dir()?;
    let instance = lock_file(&dir, INSTANCE)?;
    if try_lock(&instance)? {
        drop(instance);
        return start_detached(&dir, "opened");
    }
    let closing = lock_file(&dir, CLOSING)?;
    request(&dir, RESTART_MARK)?;
    let mut closed = false;
    let agreed = wait_for(RESTART_ANSWER, || {
        closed = try_lock(&instance)?;
        Ok(closed || held_elsewhere(&closing)?)
    })?;
    if !agreed {
        if ask(
            "Computer Link is open with a session, backup or update build running. \
             Close it anyway and end that?",
            false,
        ) {
            drop(instance);
            close_open_launcher(&dir)?;
            return start_detached(&dir, "restarted");
        }
        log::info!(
            "Computer Link stayed open and was brought to the front. \
             Run `cl restart` to restart it later"
        );
        return Ok(());
    }
    if !closed && !wait_for(Duration::from_secs(120), || try_lock(&instance))? {
        bail!("the Computer Link window is still closing. Run `cl` once it has closed");
    }
    drop(instance);
    start_detached(&dir, "restarted")
}

/// Asks `question` in the terminal. `default` answers an empty line, and
/// without a terminal the answer is no.
fn ask(question: &str, default: bool) -> bool {
    use std::io::{BufRead, IsTerminal, Write};
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return false;
    }
    print!("{question} {} ", if default { "[Y/n]" } else { "[y/N]" });
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    if std::io::stdin().lock().read_line(&mut answer).is_err() {
        return false;
    }
    match answer.trim().to_ascii_lowercase().as_str() {
        "" => default,
        "y" | "yes" => true,
        _ => false,
    }
}

/// Whether a launcher is open for this login.
pub fn is_open() -> Result<bool> {
    held_elsewhere(&lock_file(&data_dir()?, INSTANCE)?)
}

/// Closes the open launcher, then starts a new one detached from this terminal.
pub fn restart() -> Result<()> {
    crate::gui::check_display()?;
    let dir = data_dir()?;
    close_open_launcher(&dir)?;
    start_detached(&dir, "restarted")
}

fn close_open_launcher(dir: &Path) -> Result<()> {
    let restart = lock_file(dir, RESTART)?;
    let instance = lock_file(dir, INSTANCE)?;
    let closing = lock_file(dir, CLOSING)?;
    if !wait_for(Duration::from_secs(15), || try_lock(&restart))? {
        bail!("another `cl restart` is still running");
    }
    // Holding the restart lock asks the open launcher to close. It answers
    // within a few seconds by locking the closing file.
    let mut closed = false;
    let agreed = wait_for(Duration::from_secs(10), || {
        closed = try_lock(&instance)?;
        Ok(closed || held_elsewhere(&closing)?)
    })?;
    if !agreed {
        restart.unlock()?;
        // It may have agreed just as the request was withdrawn.
        if !held_elsewhere(&closing)? {
            bail!("the Computer Link window did not respond. Close it, then run `cl`");
        }
    }
    if !closed && !wait_for(Duration::from_secs(120), || try_lock(&instance))? {
        bail!("the Computer Link window is still closing. Run `cl` once it has closed");
    }
    // Dropping the files releases both locks, so the new launcher can start.
    Ok(())
}

fn start_detached(dir: &Path, done: &str) -> Result<()> {
    let ready = dir.join(format!("launcher-ready-{}", std::process::id()));
    let _ = fs::remove_file(&ready);
    let log_path = dir.join(LOG);
    let log = open_launcher_log(&log_path).context("could not open the launcher log")?;
    let mut command =
        Command::new(std::env::current_exe().context("cannot find the Computer Link program")?);
    command
        .arg("gui")
        .arg("--ready-file")
        .arg(&ready)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    detach(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            record_launch_failure(&log_path, &format!("could not start Computer Link: {e}"));
            return Err(e).context("could not start Computer Link");
        }
    };
    let finished = wait_for(Duration::from_secs(15), || {
        Ok(ready.exists() || child.try_wait()?.is_some())
    })?;
    let started = ready.exists();
    let _ = fs::remove_file(&ready);
    if started {
        log::info!("Computer Link {done}. Its log is in {}", log_path.display());
        return Ok(());
    }
    if !finished {
        let detail = format!(
            "Computer Link did not start within 15 seconds. See {}",
            log_path.display()
        );
        record_launch_failure(&log_path, &detail);
        bail!("{detail}");
    }
    let output = fs::read_to_string(&log_path).unwrap_or_default();
    let last = output
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.split_once("] ").map_or(line, |(_, msg)| msg));
    let detail = match last {
        Some(line) => format!("Computer Link did not start: {line}"),
        None => format!("Computer Link did not start. See {}", log_path.display()),
    };
    record_launch_failure(&log_path, &detail);
    bail!("{detail}");
}

/// Opens `launcher.log` for append, rotating a large file to `launcher.log.1`
/// first so earlier failed launches are kept for analysis.
fn open_launcher_log(path: &Path) -> Result<File> {
    rotate_launcher_log(path)?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(Into::into)
}

fn rotate_launcher_log(path: &Path) -> Result<()> {
    if fs::metadata(path).is_ok_and(|meta| meta.len() > LOG_ROTATE_AT) {
        let _ = fs::rename(path, path.with_extension("log.1"));
    }
    Ok(())
}

/// Appends a durable failure line after the child's own log output so a later
/// successful start does not erase the evidence of this attempt.
fn record_launch_failure(path: &Path, detail: &str) {
    let Ok(mut file) = open_launcher_log(path) else {
        return;
    };
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let _ = writeln!(file, "[{stamp} ERROR] launch failed: {detail}");
}

/// Starts `command` in its own session so it outlives this terminal.
pub(crate) fn detach(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no memory.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
}

fn request_focus(dir: &Path) -> Result<()> {
    request(dir, "focus")
}

/// Rewrites the focus file with `kind` and a fresh stamp, so the open
/// launcher sees a change.
fn request(dir: &Path, kind: &str) -> Result<()> {
    #[cfg(windows)]
    allow_foreground();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    fs::write(
        dir.join(FOCUS),
        format!("{kind} {} {stamp}", std::process::id()),
    )
    .context("could not reach the open Computer Link window")
}

/// Windows only lets the foreground process raise another window. This
/// process was just launched by the user, so it passes that right on.
#[cfg(windows)]
fn allow_foreground() {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn AllowSetForegroundWindow(process_id: u32) -> i32;
    }
    const ASFW_ANY: u32 = u32::MAX;
    // SAFETY: takes a plain integer and reads no memory.
    unsafe {
        AllowSetForegroundWindow(ASFW_ANY);
    }
}

fn data_dir() -> Result<PathBuf> {
    let dir = crate::settings::data_dir()?;
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub(crate) fn lock_for_schedule() -> Result<File> {
    let file = lock_file(&data_dir()?, INSTANCE)?;
    anyhow::ensure!(
        try_lock(&file)?,
        "close the launcher before editing or running scheduled backups"
    );
    Ok(file)
}

fn lock_file(dir: &Path, name: &str) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(name))
        .with_context(|| format!("could not open {name}"))
}

/// Locks `file` if no other process has it locked.
fn try_lock(file: &File) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Whether another process has `file` locked. Locks it for a moment if not.
fn held_elsewhere(file: &File) -> Result<bool> {
    let free = try_lock(file)?;
    if free {
        file.unlock()?;
    }
    Ok(!free)
}

/// Polls `ready` every 50 ms until it returns true or `timeout` passes.
fn wait_for(timeout: Duration, mut ready: impl FnMut() -> Result<bool>) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        if ready()? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_log_appends_and_rotates_instead_of_truncating() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG);

        record_launch_failure(&path, "first failure");
        record_launch_failure(&path, "second failure");
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("launch failed: first failure"),
            "first failure was lost: {text}"
        );
        assert!(
            text.contains("launch failed: second failure"),
            "second failure was lost: {text}"
        );

        // Force a rotate on the next open.
        let oversized = vec![b'x'; LOG_ROTATE_AT as usize + 1];
        fs::write(&path, &oversized).unwrap();
        record_launch_failure(&path, "after rotate");
        let rotated = fs::read(dir.path().join("launcher.log.1")).unwrap();
        assert_eq!(rotated.len(), oversized.len());
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("launch failed: after rotate"),
            "rotated log missing new failure: {text}"
        );
        assert!(
            !text.contains("first failure"),
            "active log should be fresh after rotate: {text}"
        );
    }
}
