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

#[derive(Clone)]
pub enum Side {
    Host,
    /// Each period of focus has a distinct generation so queued clipboard
    /// updates from before a window switch can be dropped.
    Viewer(watch::Receiver<Option<u64>>),
}

impl Side {
    fn generation(&self) -> Option<u64> {
        match self {
            Self::Host => Some(0),
            Self::Viewer(focus) => *focus.borrow(),
        }
    }
}

type Update = Option<(u64, String)>;

pub struct Sync {
    side: Side,
    incoming: watch::Sender<Update>,
    outgoing: watch::Receiver<Update>,
}

impl Sync {
    pub fn start(side: Side) -> std::io::Result<Self> {
        let (incoming, to_local) = watch::channel(None);
        let (from_local, outgoing) = watch::channel(None);
        let poll_side = side.clone();
        // Reading an X11 selection can wait for another app to respond.
        thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                if let Err(e) = poll(poll_side, to_local, from_local) {
                    log::debug!("clipboard unavailable: {e}");
                }
            })?;
        Ok(Self {
            side,
            incoming,
            outgoing,
        })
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
                if let Some(generation) = self.side.generation() {
                    self.incoming.send_replace(Some((generation, text)));
                }
            }
            Ok(())
        };
        let writer = async {
            while self.outgoing.changed().await.is_ok() {
                let update = self.outgoing.borrow_and_update().clone();
                if let Some((generation, text)) = update
                    && self.side.generation() == Some(generation)
                {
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
    mut incoming: watch::Receiver<Update>,
    outgoing: watch::Sender<Update>,
) -> Result<(), Error> {
    let mut last = None;
    let mut previous_generation = None;
    let mut pending = None;
    loop {
        if incoming.has_changed().is_err() {
            return Ok(());
        }
        let Some(generation) = side.generation() else {
            thread::sleep(POLL_INTERVAL);
            continue;
        };
        if previous_generation != Some(generation) {
            pending = None;
        }
        {
            let mut guard = CLIPBOARD.lock().unwrap();
            if guard.is_none() {
                *guard = Some(Clipboard::new()?);
            }
            let clipboard = guard.as_mut().unwrap();
            let current = match clipboard.get_text() {
                Ok(text) => Some(text),
                Err(Error::ContentNotAvailable) => None,
                Err(_) => last.clone(),
            };
            if side.generation() != Some(generation) {
                continue;
            }
            match incoming.has_changed() {
                Err(_) => return Ok(()),
                Ok(true) => {
                    pending = incoming
                        .borrow_and_update()
                        .as_ref()
                        .filter(|(received, _)| *received == generation)
                        .map(|(_, text)| text.clone());
                }
                Ok(false) => {}
            }

            // Take a fresh baseline when switching viewers so the old
            // session's clipboard doesn't get sent to the new host.
            if previous_generation == Some(generation)
                && current != last
                && current != pending
                && let Some(text) = current.as_ref().filter(|t| t.len() <= MAX_TEXT)
            {
                outgoing.send_replace(Some((generation, text.clone())));
            }
            previous_generation = Some(generation);
            last = current;

            if let Some(text) = pending.as_ref()
                && (last.as_ref() == Some(text) || clipboard.set_text(text.as_str()).is_ok())
            {
                last = pending.take();
                // The host orders competing copies. A remote write is
                // published back by the host and never echoed by the viewer.
                if matches!(side, Side::Host) {
                    outgoing.send_replace(last.clone().map(|text| (generation, text)));
                }
            }
        }
        thread::sleep(POLL_INTERVAL);
    }
}
