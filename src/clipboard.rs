//! Plain-text clipboard sync for interactive desktop sessions and always-on
//! background hosting.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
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
    while !outgoing.is_closed() {
        let mut sleep = BACKGROUND_POLL_INTERVAL;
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
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        thread::sleep(sleep);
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
    let (origin, lock) = open_origin_lock()?;
    let mut copies = LocalCopies::default();
    let mut pending = None;
    loop {
        match incoming.has_changed() {
            Err(_) => return Ok(()),
            Ok(true) => pending = incoming.borrow_and_update().clone(),
            Ok(false) => {}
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
                    }
                    // The host acknowledges the clipboard value it applied.
                    if matches!(side, Side::Host) {
                        outgoing.send_replace(Some(text));
                    }
                }
                lock.unlock()?;
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        thread::sleep(POLL_INTERVAL);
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
