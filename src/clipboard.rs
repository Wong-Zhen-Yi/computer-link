//! Plain-text clipboard sync for interactive desktop sessions.

use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use anyhow::{Result, ensure};
use arboard::{Clipboard, Error};
use tokio::sync::watch;

use crate::proto;

const POLL_INTERVAL: Duration = Duration::from_millis(150);
// Leave room for Postcard's string length within the control frame limit.
const MAX_TEXT: usize = 63 * 1024;

// Keep ownership of text received by the host after the session ends on X11.
static CLIPBOARD: Mutex<Option<Clipboard>> = Mutex::new(None);

#[derive(Clone, Copy)]
pub enum Side {
    Host,
    Viewer,
}

pub struct Sync {
    incoming: watch::Sender<Option<String>>,
    outgoing: watch::Receiver<Option<String>>,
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
                let text = self.outgoing.borrow_and_update().clone();
                if let Some(text) = text {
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

fn poll(
    side: Side,
    mut incoming: watch::Receiver<Option<String>>,
    outgoing: watch::Sender<Option<String>>,
) -> Result<(), Error> {
    let mut last = None;
    let mut baseline = false;
    let mut pending = None;
    loop {
        {
            let mut guard = CLIPBOARD.lock().unwrap();
            if incoming.has_changed().is_err() {
                return Ok(());
            }
            if guard.is_none() {
                *guard = Some(Clipboard::new()?);
            }
            let clipboard = guard.as_mut().unwrap();
            let current = match clipboard.get_text() {
                Ok(text) => Some(text),
                Err(Error::ContentNotAvailable) => None,
                Err(_) => last.clone(),
            };
            match incoming.has_changed() {
                Err(_) => return Ok(()),
                Ok(true) => pending = incoming.borrow_and_update().clone(),
                Ok(false) => {}
            }

            // Preserve the initial clipboard, but publish a new local copy
            // even if a remote update arrived in the same polling interval.
            if baseline
                && current != last
                && current != pending
                && let Some(text) = current.as_ref().filter(|t| t.len() <= MAX_TEXT)
            {
                outgoing.send_replace(Some(text.clone()));
            }
            baseline = true;
            last = current;

            if let Some(text) = pending.as_ref()
                && (last.as_ref() == Some(text) || clipboard.set_text(text.as_str()).is_ok())
            {
                last = pending.take();
                // The host orders competing copies. A remote write is
                // published back by the host and never echoed by the viewer.
                if matches!(side, Side::Host) {
                    outgoing.send_replace(last.clone());
                }
            }
        }
        thread::sleep(POLL_INTERVAL);
    }
}
