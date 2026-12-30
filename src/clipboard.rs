//! Plain-text clipboard sync for interactive desktop sessions and always-on
//! background hosting.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use arboard::{Clipboard, Error};
use tokio::sync::watch;

use crate::proto;

/// How often an interactive desktop session reads the clipboard.
const POLL_INTERVAL: Duration = Duration::from_millis(150);
/// How often the always-on host watches for copies to push to other devices.
/// Slower than a live session: idle wakeups matter more than sub-second lag.
const BACKGROUND_POLL_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_INTERVAL: Duration = Duration::from_secs(2);
// Leave room for Postcard's string length within the control frame limit.
pub const MAX_TEXT: usize = 63 * 1024;

// Keep ownership of text received by the host after the session ends on X11.
static CLIPBOARD: Mutex<Option<Clipboard>> = Mutex::new(None);
// Number of active interactive host clipboard sync sessions. While non-zero,
// the background host watcher stays quiet to avoid contending on the clipboard.
static ACTIVE_HOST_SESSIONS: AtomicUsize = AtomicUsize::new(0);

struct HostSessionGuard;

impl HostSessionGuard {
    fn enter() -> Self {
        ACTIVE_HOST_SESSIONS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for HostSessionGuard {
    fn drop(&mut self) {
        ACTIVE_HOST_SESSIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Lightweight OS-level clipboard change detector so idle poll loops skip
/// `flock`, `.origin` disk reads, `arboard::Clipboard::get_text()` (which
/// triggers cross-process X11 `ConvertSelection` round-trips), and SHA-256
/// hashing whenever the system clipboard has not changed.
struct ChangeDetector {
    #[cfg(target_os = "linux")]
    x11: Option<x11rb::rust_connection::RustConnection>,
    #[cfg(windows)]
    last_seq: Option<u32>,
    #[cfg(target_os = "macos")]
    last_count: Option<isize>,
    need_initial: bool,
}

impl ChangeDetector {
    fn new() -> Self {
        #[cfg(target_os = "linux")]
        let x11 = Self::open_x11();
        Self {
            #[cfg(target_os = "linux")]
            x11,
            #[cfg(windows)]
            last_seq: None,
            #[cfg(target_os = "macos")]
            last_count: None,
            need_initial: true,
        }
    }

    #[cfg(target_os = "linux")]
    fn open_x11() -> Option<x11rb::rust_connection::RustConnection> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xfixes::{self, ConnectionExt as _};
        use x11rb::protocol::xproto::ConnectionExt as _;

        let (conn, screen) = x11rb::connect(None).ok()?;
        conn.xfixes_query_version(4, 0).ok()?.reply().ok()?;
        let atom = conn
            .intern_atom(false, b"CLIPBOARD")
            .ok()?
            .reply()
            .ok()?
            .atom;
        let root = conn.setup().roots[screen].root;
        let mask = xfixes::SelectionEventMask::SET_SELECTION_OWNER
            | xfixes::SelectionEventMask::SELECTION_WINDOW_DESTROY
            | xfixes::SelectionEventMask::SELECTION_CLIENT_CLOSE;
        conn.xfixes_select_selection_input(root, atom, mask)
            .ok()?
            .check()
            .ok()?;
        Some(conn)
    }

    #[cfg(windows)]
    fn current_seq() -> u32 {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn GetClipboardSequenceNumber() -> u32;
        }
        // SAFETY: zero-argument read of the kernel clipboard sequence counter.
        unsafe { GetClipboardSequenceNumber() }
    }

    #[cfg(target_os = "macos")]
    fn current_count() -> Option<isize> {
        use objc2::msg_send;
        use objc2::rc::autoreleasepool;
        use objc2::runtime::{AnyClass, AnyObject};
        autoreleasepool(|_| {
            let cls = AnyClass::get(c"NSPasteboard")?;
            // SAFETY: `[NSPasteboard generalPasteboard].changeCount` is a thread-safe read.
            unsafe {
                let pb: *mut AnyObject = msg_send![cls, generalPasteboard];
                if pb.is_null() {
                    return None;
                }
                let count: isize = msg_send![pb, changeCount];
                Some(count)
            }
        })
    }

    /// Returns `true` if the clipboard may have changed since the last check
    /// (or if OS-level change detection is unavailable).
    fn check_changed(&mut self) -> bool {
        if self.need_initial {
            self.need_initial = false;
            self.refresh();
            return true;
        }
        #[cfg(target_os = "linux")]
        {
            use x11rb::connection::Connection;
            let Some(conn) = self.x11.as_mut() else {
                return true;
            };
            let mut changed = false;
            loop {
                match conn.poll_for_event() {
                    Ok(Some(x11rb::protocol::Event::XfixesSelectionNotify(_))) => {
                        changed = true;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => {
                        self.x11 = None;
                        return true;
                    }
                }
            }
            changed
        }
        #[cfg(windows)]
        {
            let seq = Self::current_seq();
            if self.last_seq == Some(seq) {
                return false;
            }
            self.last_seq = Some(seq);
            true
        }
        #[cfg(target_os = "macos")]
        {
            let Some(count) = Self::current_count() else {
                return true;
            };
            if self.last_count == Some(count) {
                return false;
            }
            self.last_count = Some(count);
            true
        }
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        {
            true
        }
    }

    /// Snapshots the current OS change token (e.g. right after applying a
    /// remote clipboard write so we don't immediately re-read our own write).
    fn refresh(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(conn) = self.x11.as_mut() {
            use x11rb::connection::Connection;
            loop {
                match conn.poll_for_event() {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => {
                        self.x11 = None;
                        break;
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            self.last_seq = Some(Self::current_seq());
        }
        #[cfg(target_os = "macos")]
        {
            self.last_count = Self::current_count();
        }
    }

    /// Waits up to `timeout`, waking early on Linux when an XFixes selection
    /// notification arrives on the X11 socket.
    fn wait(&mut self, timeout: Duration) {
        #[cfg(target_os = "linux")]
        if let Some(conn) = self.x11.as_ref() {
            use std::os::fd::AsRawFd;
            let mut fd = libc::pollfd {
                fd: conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
            // SAFETY: one valid pollfd for the duration of the call.
            let ready = unsafe { libc::poll(&mut fd, 1, ms) };
            if ready < 0 {
                if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    self.x11 = None;
                }
                thread::sleep(timeout);
            } else if (fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                self.x11 = None;
                thread::sleep(timeout);
            }
            return;
        }
        thread::sleep(timeout);
    }
}

pub enum Side {
    Host,
    Viewer(watch::Receiver<bool>),
}

impl Side {
    fn can_send(&self) -> bool {
        match self {
            Self::Host => true,
            Self::Viewer(focus) => *focus.borrow(),
        }
    }
}

type Update = Option<String>;

pub struct Sync {
    incoming: watch::Sender<Update>,
    outgoing: watch::Receiver<Update>,
}

impl Sync {
    pub fn start(side: Side) -> std::io::Result<Self> {
        let (incoming, to_local) = watch::channel(None);
        let (from_local, outgoing) = watch::channel(None);
        // Reading an X11 selection can wait for another app to respond.
        thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                if let Err(e) = poll(side, to_local, from_local) {
                    log::debug!("clipboard unavailable: {e}");
                }
            })?;
        Ok(Self { incoming, outgoing })
    }

    pub async fn exchange(
        &mut self,
        send: &mut quinn::SendStream,
        recv: &mut quinn::RecvStream,
    ) -> Result<()> {
        // Separate read and write futures keep framed reads intact and let
        // either peer receive even while its own send is flow-controlled.
        let reader = async {
            while let Some(text) = proto::read_msg::<String>(recv).await? {
                ensure!(text.len() <= MAX_TEXT, "clipboard text is too large");
                self.incoming.send_replace(Some(text));
            }
            Ok(())
        };
        let writer = async {
            while self.outgoing.changed().await.is_ok() {
                let update = self.outgoing.borrow_and_update().clone();
                if let Some(text) = update {
                    proto::write_msg(send, &text).await?;
                }
            }
            Ok(())
        };
        tokio::select! {
            r = reader => r,
            r = writer => r,
        }
    }
}

/// Watches local plain-text clipboard copies for background sync across devices.
/// Remote writes recorded in the shared origin file are ignored so copies never
/// bounce back to other hosts.
pub struct Watcher {
    outgoing: watch::Receiver<Update>,
}

impl Watcher {
    pub fn start() -> std::io::Result<Self> {
        let (from_local, outgoing) = watch::channel(None);
        thread::Builder::new()
            .name("clipboard-watch".into())
            .spawn(move || {
                if let Err(e) = watch_local(from_local) {
                    log::debug!("background clipboard watcher stopped: {e:#}");
                }
            })?;
        Ok(Self { outgoing })
    }

    pub async fn next(&mut self) -> Option<String> {
        loop {
            self.outgoing.changed().await.ok()?;
            if let Some(text) = self.outgoing.borrow_and_update().clone() {
                return Some(text);
            }
        }
    }
}

/// One-shot clipboard commands run in their own process.
pub fn get_local() -> Result<String> {
    match Clipboard::new()?.get_text() {
        Ok(text) => Ok(text),
        Err(Error::ContentNotAvailable) => Ok(String::new()),
        Err(e) => Err(e).context("could not read the local clipboard"),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn set_local(text: &str) -> Result<()> {
    Clipboard::new()?
        .set_text(text.to_owned())
        .context("could not write to the local clipboard")
}

// X11 asks the owner for the text on each paste. Keep a detached owner
// until the next copy, including on desktops without a clipboard manager.
#[cfg(target_os = "linux")]
pub fn set_local(text: &str) -> Result<()> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut command = Command::new(std::env::current_exe()?);
    crate::launcher::detach(&mut command);
    let mut owner = command
        .arg("clipboard-owner")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    owner.stdin.take().unwrap().write_all(text.as_bytes())?;
    let mut ready = [0];
    if owner.stdout.take().unwrap().read_exact(&mut ready).is_err() {
        let _ = owner.wait();
        anyhow::bail!("could not take ownership of the X11 clipboard");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn own_selection() -> Result<()> {
    use std::io::Read;
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    let mut text = String::new();
    io::stdin()
        .take(MAX_TEXT as u64 + 1)
        .read_to_string(&mut text)?;
    ensure!(text.len() <= MAX_TEXT, "clipboard text is too large");
    let conn = ChangeDetector::open_x11().context("XFixes is unavailable")?;
    let mut clipboard = Clipboard::new()?;
    clipboard.set_text(text)?;
    let mut ready = false;
    loop {
        if let Event::XfixesSelectionNotify(_) = conn.wait_for_event()? {
            if ready {
                return Ok(());
            }
            io::stdout().write_all(b"1")?;
            io::stdout().flush()?;
            ready = true;
        }
    }
}

/// Applies plain text received from another device to the local clipboard and
/// records its digest in the shared origin file so local watchers and sessions
/// do not relay it back.
pub fn apply_external(text: &str) -> Result<bool> {
    ensure!(text.len() <= MAX_TEXT, "clipboard text is too large");
    let (origin, lock) = open_origin_lock()?;
    lock.lock()?;
    let result = (|| -> Result<bool> {
        let mut guard = CLIPBOARD.lock().unwrap();
        if guard.is_none() {
            *guard = Some(Clipboard::new()?);
        }
        let clipboard = guard.as_mut().unwrap();
        let current = match clipboard.get_text() {
            Ok(text) => Some(text),
            Err(Error::ContentNotAvailable) => None,
            Err(_) => {
                // Re-open the clipboard handle next time if the display reset.
                *guard = None;
                *guard = Some(Clipboard::new()?);
                None
            }
        };
        if current.as_deref() == Some(text) {
            return Ok(true);
        }
        let remote = read_origin(&origin)?;
        let clipboard = guard.as_mut().unwrap();
        apply_remote(clipboard, &origin, remote, text)
    })();
    let _ = lock.unlock();
    result
}

fn open_origin_lock() -> Result<(PathBuf, File)> {
    let origin = origin_path()?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .open(origin.with_extension("lock"))
        .context("could not share clipboard origin")?;
    Ok((origin, lock))
}

fn watch_local(outgoing: watch::Sender<Update>) -> Result<()> {
    let (origin, lock) = open_origin_lock()?;
    let mut copies = LocalCopies::default();
    let mut detector = ChangeDetector::new();
    while !outgoing.is_closed() {
        let mut sleep = BACKGROUND_POLL_INTERVAL;
        if ACTIVE_HOST_SESSIONS.load(Ordering::Acquire) > 0 {
            // Interactive host sessions handle clipboard sync while active.
            // Drain queued XFixes events so the X11 socket never backs up and
            // sleep without polling the fd, which would otherwise busy-loop on
            // unread notifications. Re-sync once the last session ends.
            detector.refresh();
            detector.need_initial = true;
            thread::sleep(sleep);
            continue;
        }
        if detector.check_changed() {
            match lock.try_lock() {
                Ok(()) => {
                    let mut guard = CLIPBOARD.lock().unwrap();
                    if guard.is_none() {
                        match Clipboard::new() {
                            Ok(clipboard) => *guard = Some(clipboard),
                            Err(e) => {
                                log::debug!("clipboard unavailable, will retry: {e}");
                                sleep = RETRY_INTERVAL;
                            }
                        }
                    }
                    if let Some(clipboard) = guard.as_mut() {
                        let mut remote = read_origin(&origin)?;
                        let current = match clipboard.get_text() {
                            Ok(text) => Some(Some(text)),
                            Err(Error::ContentNotAvailable) => Some(None),
                            Err(_) => None,
                        };
                        if let Some(current) = current {
                            let from_remote = is_from_remote(&remote, current.as_deref());
                            if !remote.is_empty() && current.is_some() && !from_remote {
                                remote.clear();
                                write_origin(&origin, &remote)?;
                            }
                            copies.observe(current, from_remote);
                            if let Some(text) = copies.unsent.take() {
                                outgoing.send_replace(Some(text));
                            }
                        }
                    }
                    lock.unlock()?;
                }
                Err(TryLockError::WouldBlock) => {
                    // Retry on next tick so we don't drop a change that happened
                    // while another process held the clipboard lock.
                    detector.need_initial = true;
                }
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
        detector.wait(sleep);
    }
    Ok(())
}

fn is_from_remote(remote: &[u8], current: Option<&str>) -> bool {
    !remote.is_empty()
        && current
            .filter(|text| text.len() <= MAX_TEXT)
            .is_some_and(|text| {
                let digest = text_digest(text);
                remote.chunks_exact(digest.len()).any(|hash| hash == digest)
            })
}

fn poll(
    side: Side,
    mut incoming: watch::Receiver<Update>,
    outgoing: watch::Sender<Update>,
) -> Result<()> {
    let _host_guard = matches!(side, Side::Host).then(HostSessionGuard::enter);
    let (origin, lock) = open_origin_lock()?;
    let mut copies = LocalCopies::default();
    let mut detector = ChangeDetector::new();
    let mut pending = None;
    loop {
        match incoming.has_changed() {
            Err(_) => return Ok(()),
            Ok(true) => pending = incoming.borrow_and_update().clone(),
            Ok(false) => {}
        }

        let local_changed = detector.check_changed();
        if !local_changed && pending.is_none() {
            if side.can_send()
                && let Some(text) = copies.unsent.take()
            {
                outgoing.send_replace(Some(text));
            }
            detector.wait(POLL_INTERVAL);
            continue;
        }

        // Serialize the clipboard read or write and its origin check across
        // Computer Link processes. Skip this poll if another process is busy.
        match lock.try_lock() {
            Ok(()) => {
                let mut guard = CLIPBOARD.lock().unwrap();
                if guard.is_none() {
                    *guard = Some(Clipboard::new()?);
                }
                let clipboard = guard.as_mut().unwrap();
                let mut remote = read_origin(&origin)?;
                let current = match clipboard.get_text() {
                    Ok(text) => Some(Some(text)),
                    Err(Error::ContentNotAvailable) => Some(None),
                    Err(_) => None,
                };
                let local_text = current.as_ref().and_then(|text| text.as_deref());
                let already_local = pending.is_some() && pending.as_deref() == local_text;
                if let Some(current) = current {
                    let from_remote = is_from_remote(&remote, current.as_deref());
                    // Keep the origin across temporary gaps in clipboard ownership.
                    if !remote.is_empty() && current.is_some() && !from_remote {
                        remote.clear();
                        write_origin(&origin, &remote)?;
                    }
                    copies.observe(current, from_remote);
                    if side.can_send()
                        && let Some(text) = copies.unsent.take()
                        && pending.as_ref() != Some(&text)
                    {
                        outgoing.send_replace(Some(text));
                    }
                }

                if let Some(text) = pending.as_deref()
                    && (already_local || apply_remote(clipboard, &origin, remote, text)?)
                {
                    let text = pending.take().unwrap();
                    if !already_local {
                        copies.observe(Some(text.clone()), true);
                        detector.refresh();
                    }
                    // The host acknowledges the clipboard value it applied.
                    if matches!(side, Side::Host) {
                        outgoing.send_replace(Some(text));
                    }
                }
                lock.unlock()?;
            }
            Err(TryLockError::WouldBlock) => {
                if local_changed {
                    detector.need_initial = true;
                }
            }
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        detector.wait(POLL_INTERVAL);
    }
}

#[derive(Default)]
struct LocalCopies {
    // The outer option distinguishes the initial baseline from an empty
    // clipboard. Keep observing after it is established, even without focus.
    last: Option<Option<String>>,
    unsent: Option<String>,
}

impl LocalCopies {
    fn observe(&mut self, current: Option<String>, from_remote: bool) {
        if from_remote {
            self.unsent = None;
        } else if self.last.is_some() && self.last.as_ref() != Some(&current) {
            self.unsent = current.as_ref().filter(|t| t.len() <= MAX_TEXT).cloned();
        }
        self.last = Some(current);
    }
}

fn text_digest(text: &str) -> [u8; ring::digest::SHA256_OUTPUT_LEN] {
    ring::digest::digest(&ring::digest::SHA256, text.as_bytes())
        .as_ref()
        .try_into()
        .unwrap()
}

fn origin_path() -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let display = std::env::var("DISPLAY").unwrap_or_default();
        // The selection is shared between screens on the same X server.
        let display = match display.rsplit_once(':') {
            Some((_, number)) if number.contains('.') => display.rsplit_once('.').unwrap().0,
            _ => &display,
        };
        let id = ring::digest::digest(&ring::digest::SHA256, display.as_bytes());
        crate::hosting::runtime_file(&format!("clipboard-{id:?}.origin"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let dir = crate::settings::data_dir()?.join("run");
        fs::create_dir_all(&dir)?;
        Ok(dir.join("clipboard.origin"))
    }
}

fn read_origin(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        result => result,
    }
}

fn write_origin(path: &Path, hashes: &[u8]) -> Result<()> {
    crate::settings::atomic_write(path, |file| Ok(file.write_all(hashes)?))
}

fn apply_remote(
    clipboard: &mut Clipboard,
    origin: &Path,
    mut remote: Vec<u8>,
    text: &str,
) -> Result<bool> {
    let digest = text_digest(text);
    let previous_len = remote.len();
    remote.extend_from_slice(&digest);
    // Retain both fingerprints until the write completes. Other sessions can
    // identify the remote text if this process exits on either side of set_text.
    write_origin(origin, &remote)?;
    let applied = clipboard.set_text(text).is_ok();
    let active = if applied {
        &digest[..]
    } else {
        &remote[..previous_len]
    };
    write_origin(origin, active)?;
    Ok(applied)
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn remote_origin_prevents_relaying_received_text() {
        let mut copies = LocalCopies::default();
        // First observation establishes the baseline without queuing a send.
        copies.observe(Some("initial".into()), false);
        assert_eq!(copies.unsent, None);

        // Text written from another device matches the origin digest and is not re-sent.
        let remote = text_digest("from another device").to_vec();
        assert!(is_from_remote(&remote, Some("from another device")));
        copies.observe(Some("from another device".into()), true);
        assert_eq!(copies.unsent, None);

        // A new local copy does not match the remote digest and is queued for broadcast.
        assert!(!is_from_remote(&remote, Some("copied locally")));
        copies.observe(Some("copied locally".into()), false);
        assert_eq!(copies.unsent.as_deref(), Some("copied locally"));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    // Run under an isolated X11 server with a temporary XDG_RUNTIME_DIR.
    #[tokio::test]
    #[ignore = "uses the desktop clipboard"]
    async fn clipboard_sync_survives_focus_changes_without_relaying_remote_text() -> Result<()> {
        let mut local_app = Clipboard::new()?;
        local_app.set_text("initial")?;
        let (focus_a, a) = watch::channel(true);
        let (focus_b, b) = watch::channel(false);
        let mut first = Sync::start(Side::Viewer(a))?;
        let mut second = Sync::start(Side::Viewer(b))?;
        tokio::time::sleep(3 * POLL_INTERVAL).await;

        focus_a.send_replace(false);
        local_app.set_text("copied in another app")?;
        tokio::time::sleep(3 * POLL_INTERVAL).await;
        assert!(!first.outgoing.has_changed()?);
        focus_a.send_replace(true);

        tokio::time::timeout(Duration::from_secs(2), first.outgoing.changed()).await??;
        assert_eq!(
            first.outgoing.borrow().as_deref(),
            Some("copied in another app")
        );

        focus_a.send_replace(false);
        focus_b.send_replace(true);
        tokio::time::timeout(Duration::from_secs(2), second.outgoing.changed()).await??;
        assert_eq!(
            second.outgoing.borrow().as_deref(),
            Some("copied in another app")
        );

        // A copy made in A arrives after the user has switched to B.
        first.incoming.send_replace(Some("from host A".into()));
        tokio::time::sleep(3 * POLL_INTERVAL).await;
        assert_eq!(local_app.get_text()?, "from host A");
        assert!(!first.outgoing.has_changed()?);
        assert!(!second.outgoing.has_changed()?);

        local_app.set_text("another local copy")?;
        tokio::time::timeout(Duration::from_secs(2), second.outgoing.changed()).await??;
        assert_eq!(
            second.outgoing.borrow().as_deref(),
            Some("another local copy")
        );
        assert!(!first.outgoing.has_changed()?);
        Ok(())
    }
}
