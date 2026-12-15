//! Interactive SSH terminal sessions for the phone panel, backed by a local PTY.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use egui_xterm::pty::{PtyBackend, PtyConfig};
use egui_xterm::{TerminalInput, TerminalIoError, TerminalSize};
use serde::{Deserialize, Serialize};

use crate::lan::Route;
use crate::proto::DEFAULT_PORT;
use crate::remote_terminal::{self, RemoteTerminal};

const MAX_SESSIONS: usize = 4;
const IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_POLL_BYTES: usize = 64 * 1024;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Deserialize)]
pub(crate) struct OpenRequest {
    pub address: Ipv4Addr,
    #[serde(default)]
    pub port: Option<NonZeroU16>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub cols: Option<u16>,
    #[serde(default)]
    pub rows: Option<u16>,
}

#[derive(Debug, Serialize)]
pub(crate) struct OpenReply {
    pub id: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct InputRequest {
    pub id: String,
    pub data: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResizeRequest {
    pub id: String,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CloseRequest {
    pub id: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct PollReply {
    pub output: String,
    pub closed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

enum Backend {
    Host(RemoteTerminal),
    Ssh(Box<PtyBackend>),
}

impl Backend {
    fn poll_read(&mut self, buf: &mut [u8]) -> Result<usize, TerminalIoError> {
        match self {
            Self::Host(remote) => remote.poll_read(buf),
            Self::Ssh(pty) => pty.poll_read(buf),
        }
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), TerminalIoError> {
        match self {
            Self::Host(remote) => remote.write_bytes(bytes),
            Self::Ssh(pty) => pty.write_bytes(bytes),
        }
    }

    fn resize(&mut self, size: TerminalSize) -> Result<(), TerminalIoError> {
        match self {
            Self::Host(remote) => remote.resize(size),
            Self::Ssh(pty) => pty.resize(size),
        }
    }

    fn try_wait(&mut self) -> Result<Option<u32>, TerminalIoError> {
        match self {
            Self::Host(remote) => remote.try_wait(),
            Self::Ssh(pty) => pty.try_wait(),
        }
    }
}

struct TermSession {
    backend: Backend,
    last_active: Instant,
    /// Trailing incomplete UTF-8 bytes carried across polls.
    pending_utf8: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct TerminalManager {
    sessions: Mutex<HashMap<String, Arc<Mutex<TermSession>>>>,
}

impl TerminalManager {
    pub(crate) async fn open(&self, req: OpenRequest) -> Result<OpenReply> {
        {
            let mut sessions = self.sessions.lock().unwrap();
            reap_idle(&mut sessions);
            ensure!(
                sessions.len() < MAX_SESSIONS,
                "Too many terminal sessions are open on this panel."
            );
        }
        let cols = req.cols.unwrap_or(80).clamp(20, 300);
        let rows = req.rows.unwrap_or(24).clamp(6, 120);
        let port = req.port.map_or(DEFAULT_PORT, NonZeroU16::get);
        let addr_str = req.address.to_string();
        let backend = match remote_terminal::connect_host(&addr_str, port, Route::Auto, cols, rows)
            .await
        {
            Ok(remote) => {
                log::info!(
                    "phone panel opened built-in host terminal to {}",
                    req.address
                );
                Backend::Host(remote)
            }
            Err(host_err) => {
                log::info!(
                    "phone panel host terminal to {} unavailable ({host_err:#}); falling back to SSH",
                    req.address
                );
                let user = req.user.as_deref().map(str::trim).filter(|s| !s.is_empty());
                let config = ssh_config(IpAddr::V4(req.address), user, cols, rows);
                let pty = PtyBackend::spawn(config).map_err(|e| {
                    anyhow!(
                        "Could not open host terminal ({host_err:#}) or start SSH terminal ({e})"
                    )
                })?;
                Backend::Ssh(Box::new(pty))
            }
        };
        let mut sessions = self.sessions.lock().unwrap();
        reap_idle(&mut sessions);
        ensure!(
            sessions.len() < MAX_SESSIONS,
            "Too many terminal sessions are open on this panel."
        );
        let id = format!("t{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
        sessions.insert(
            id.clone(),
            Arc::new(Mutex::new(TermSession {
                backend,
                last_active: Instant::now(),
                pending_utf8: Vec::new(),
            })),
        );
        Ok(OpenReply { id })
    }

    pub(crate) fn poll(&self, id: &str) -> Result<PollReply> {
        let session = {
            let mut sessions = self.sessions.lock().unwrap();
            reap_idle(&mut sessions);
            sessions
                .get(id)
                .cloned()
                .ok_or_else(|| anyhow!("Terminal session has ended."))?
        };
        let mut guard = session.lock().unwrap();
        guard.last_active = Instant::now();
        let mut raw = std::mem::take(&mut guard.pending_utf8);
        let mut buf = [0u8; 8192];
        let mut closed = false;
        let mut error = None;
        while raw.len() < MAX_POLL_BYTES {
            match guard.backend.poll_read(&mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(TerminalIoError::Closed) => {
                    closed = true;
                    break;
                }
                Err(e) => {
                    closed = true;
                    error = Some(e.to_string());
                    break;
                }
            }
        }
        let exit_code = match guard.backend.try_wait() {
            Ok(Some(code)) => {
                closed = true;
                Some(code)
            }
            Ok(None) => None,
            Err(e) => {
                if error.is_none() {
                    error = Some(e.to_string());
                }
                None
            }
        };
        let (output, remainder) = split_utf8(&raw);
        if !closed {
            guard.pending_utf8 = remainder;
        }
        drop(guard);
        if closed {
            self.sessions.lock().unwrap().remove(id);
        }
        Ok(PollReply {
            output,
            closed,
            exit_code,
            error,
        })
    }

    pub(crate) fn input(&self, req: InputRequest) -> Result<()> {
        ensure!(req.data.len() <= 16 * 1024, "Terminal input is too large.");
        let session = self
            .sessions
            .lock()
            .unwrap()
            .get(&req.id)
            .cloned()
            .ok_or_else(|| anyhow!("Terminal session has ended."))?;
        let mut guard = session.lock().unwrap();
        guard.last_active = Instant::now();
        guard
            .backend
            .write_bytes(req.data.as_bytes())
            .map_err(|e| anyhow!("Could not write to terminal: {e}"))?;
        Ok(())
    }

    pub(crate) fn resize(&self, req: ResizeRequest) -> Result<()> {
        let session = self
            .sessions
            .lock()
            .unwrap()
            .get(&req.id)
            .cloned()
            .ok_or_else(|| anyhow!("Terminal session has ended."))?;
        let mut guard = session.lock().unwrap();
        guard.last_active = Instant::now();
        let size = TerminalSize::new(req.cols.clamp(20, 300), req.rows.clamp(6, 120));
        guard
            .backend
            .resize(size)
            .context("Could not resize terminal")?;
        Ok(())
    }

    pub(crate) fn close(&self, id: &str) {
        self.sessions.lock().unwrap().remove(id);
    }
}

fn reap_idle(sessions: &mut HashMap<String, Arc<Mutex<TermSession>>>) {
    let now = Instant::now();
    sessions.retain(|_, session| {
        session
            .lock()
            .map(|s| now.saturating_duration_since(s.last_active) < IDLE_TIMEOUT)
            .unwrap_or(false)
    });
}

fn ssh_config(ip: IpAddr, user: Option<&str>, cols: u16, rows: u16) -> PtyConfig {
    let ip = ip.to_string();
    let mut args: Vec<String> = [
        "-tt",
        "-a",
        "-x",
        "-e",
        "none",
        "-oStrictHostKeyChecking=ask",
        "-oConnectTimeout=10",
        "-oServerAliveInterval=15",
        "-oServerAliveCountMax=3",
        "-oClearAllForwardings=yes",
        "-oControlPath=none",
        "-oForkAfterAuthentication=no",
        "-oPermitLocalCommand=no",
        "-oTunnel=no",
        "-oProxyCommand=none",
        "-oProxyJump=none",
        "-oRemoteCommand=none",
    ]
    .map(str::to_owned)
    .into();
    args.push(format!("-oHostName={ip}"));
    if let Some(user) = user {
        args.extend(["-l".to_owned(), user.to_owned()]);
    }
    args.extend(["--".to_owned(), ip]);
    PtyConfig {
        shell: Some("ssh".into()),
        args,
        env: vec![
            ("SSH_ASKPASS_REQUIRE".into(), "never".into()),
            ("TERM".into(), "xterm-256color".into()),
        ],
        initial_size: TerminalSize::new(cols, rows),
        ..PtyConfig::default()
    }
}

/// Decodes valid UTF-8 prefix and keeps any incomplete trailing multi-byte sequence.
fn split_utf8(bytes: &[u8]) -> (String, Vec<u8>) {
    match std::str::from_utf8(bytes) {
        Ok(s) => (s.to_owned(), Vec::new()),
        Err(err) => {
            let valid_up_to = err.valid_up_to();
            if err.error_len().is_none() {
                let valid = std::str::from_utf8(&bytes[..valid_up_to])
                    .unwrap_or("")
                    .to_owned();
                (valid, bytes[valid_up_to..].to_vec())
            } else {
                (String::from_utf8_lossy(bytes).into_owned(), Vec::new())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_utf8_preserves_incomplete_trailing_sequence() {
        let mut bytes = "hello ".as_bytes().to_vec();
        // First two bytes of 3-byte UTF-8 '€' (E2 82 AC)
        bytes.extend_from_slice(&[0xE2, 0x82]);
        let (out, rem) = split_utf8(&bytes);
        assert_eq!(out, "hello ");
        assert_eq!(rem, vec![0xE2, 0x82]);
    }

    #[test]
    fn ssh_config_sets_host_and_optional_user() {
        let cfg = ssh_config("100.64.0.5".parse().unwrap(), Some("alice"), 100, 30);
        assert_eq!(cfg.shell.as_deref(), Some("ssh"));
        assert!(cfg.args.contains(&"-l".to_owned()));
        assert!(cfg.args.contains(&"alice".to_owned()));
        assert_eq!(cfg.args.last().map(String::as_str), Some("100.64.0.5"));
    }
}
