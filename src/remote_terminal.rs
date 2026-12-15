//! Built-in remote interactive shell over Computer Link's authenticated QUIC
//! connection, with automatic SSH fallback when a peer is not hosting.
//!
//! - **Host side ([`serve`])**: spawns the host OS's default interactive shell
//!   in a native PTY (`portable-pty` via `egui_xterm::pty::PtyBackend`: POSIX
//!   PTY on Linux/macOS, ConPTY on Windows) and bridges it over the existing
//!   bidirectional QUIC control stream using framed [`TerminalClientMsg`] and
//!   [`TerminalHostMsg`] messages.
//! - **Client side ([`RemoteTerminal`], [`connect_host`])**: implements
//!   [`TerminalInput`] so both the desktop launcher (`egui_xterm`) and the
//!   phone web panel can drive a remote host shell without needing an external
//!   SSH server.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use egui_xterm::pty::{PtyBackend, PtyConfig};
use egui_xterm::{TerminalInput, TerminalIoError, TerminalSize};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};

use crate::lan::Route;
use crate::net::Traffic;
use crate::peer::{self, PeerConn};
use crate::proto::{self, Hello, Reply, Request, TerminalClientMsg, TerminalHostMsg};

/// Maximum concurrent remote terminal sessions a single host will serve.
static SLOTS: Semaphore = Semaphore::const_new(8);

/// Maximum bytes sent in a single `TerminalHostMsg::Output` frame.
const MAX_OUTPUT_CHUNK: usize = 16 * 1024;
/// Maximum bytes accepted in a single `TerminalClientMsg::Input` frame.
const MAX_INPUT_CHUNK: usize = 64 * 1024;
/// Maximum input bytes queued before the connection finishes opening.
const MAX_PENDING_INPUT: usize = 16 * 1024;
/// Timeout for dialing the host and completing the `Request::Terminal` handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub fn clamp_size(cols: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(cols.clamp(20, 300), rows.clamp(6, 120))
}

/// Configuration for spawning the OS's default interactive shell in a local PTY.
pub fn local_shell_config(cols: u16, rows: u16) -> PtyConfig {
    PtyConfig {
        shell: None,
        args: Vec::new(),
        cwd: std::env::home_dir().filter(|p| p.is_dir()),
        env: Vec::new(),
        initial_size: clamp_size(cols, rows),
    }
}

// ---------------------------------------------------------------------------
// Host side
// ---------------------------------------------------------------------------

/// Serves a `Request::Terminal` or `Request::LanTerminal` stream by spawning a
/// local interactive shell PTY and bridging I/O until the shell exits or the
/// peer disconnects.
pub async fn serve(
    conn: quinn::Connection,
    mut send: quinn::SendStream,
    recv: quinn::RecvStream,
    cols: u16,
    rows: u16,
) -> Result<()> {
    let Ok(_slot) = SLOTS.try_acquire() else {
        return refuse(
            &mut send,
            "too many terminal sessions are open on this computer",
        )
        .await;
    };

    let size = clamp_size(cols, rows);
    let notify = Arc::new(Notify::new());
    let notify_cb = Arc::clone(&notify);
    let pty = match tokio::task::spawn_blocking(move || {
        PtyBackend::spawn_with_repaint(
            local_shell_config(size.cols, size.rows),
            Box::new(move || notify_cb.notify_one()),
        )
    })
    .await?
    {
        Ok(pty) => Arc::new(Mutex::new(pty)),
        Err(e) => {
            log::warn!("could not start host shell PTY: {e}");
            return refuse(&mut send, &format!("could not start shell: {e}")).await;
        }
    };

    proto::write_msg(&mut send, &Reply::Terminal).await?;
    serve_pty(conn, send, recv, pty, notify).await
}

async fn refuse(send: &mut quinn::SendStream, reason: &str) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(2), async {
        proto::write_msg(send, &Reply::Refused(reason.to_owned())).await?;
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

async fn serve_pty(
    conn: quinn::Connection,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    pty: Arc<Mutex<PtyBackend>>,
    notify: Arc<Notify>,
) -> Result<()> {
    let pty_in = Arc::clone(&pty);
    let reader = async move {
        while let Some(msg) = proto::read_msg::<TerminalClientMsg>(&mut recv).await? {
            match msg {
                TerminalClientMsg::Input(bytes) => {
                    if bytes.len() > MAX_INPUT_CHUNK {
                        bail!("terminal input chunk too large");
                    }
                    if !bytes.is_empty() {
                        let mut guard = pty_in.lock().unwrap();
                        if let Err(TerminalIoError::Closed) = guard.write_bytes(&bytes) {
                            break;
                        }
                    }
                }
                TerminalClientMsg::Resize { cols, rows } => {
                    let size = clamp_size(cols, rows);
                    let mut guard = pty_in.lock().unwrap();
                    let _ = guard.resize(size);
                }
            }
        }
        anyhow::Ok(())
    };

    let pty_out = Arc::clone(&pty);
    let writer = async move {
        let mut buf = [0u8; MAX_OUTPUT_CHUNK];
        loop {
            let mut closed = false;
            loop {
                let read = {
                    let mut guard = pty_out.lock().unwrap();
                    guard.poll_read(&mut buf)
                };
                match read {
                    Ok(0) => break,
                    Ok(n) => {
                        proto::write_msg(&mut send, &TerminalHostMsg::Output(buf[..n].to_vec()))
                            .await?;
                    }
                    Err(TerminalIoError::Closed) => {
                        closed = true;
                        break;
                    }
                    Err(e) => {
                        log::debug!("host PTY read error: {e}");
                        closed = true;
                        break;
                    }
                }
            }

            let exit_code = {
                let mut guard = pty_out.lock().unwrap();
                match guard.try_wait() {
                    Ok(Some(code)) => {
                        closed = true;
                        Some(code)
                    }
                    Ok(None) => None,
                    Err(_) => {
                        closed = true;
                        None
                    }
                }
            };

            if closed {
                // Drain any bytes that arrived right as the shell exited.
                loop {
                    let read = {
                        let mut guard = pty_out.lock().unwrap();
                        guard.poll_read(&mut buf)
                    };
                    match read {
                        Ok(n) if n > 0 => {
                            let _ = proto::write_msg(
                                &mut send,
                                &TerminalHostMsg::Output(buf[..n].to_vec()),
                            )
                            .await;
                        }
                        _ => break,
                    }
                }
                let _ = proto::write_msg(&mut send, &TerminalHostMsg::Exited(exit_code)).await;
                let _ = send.finish();
                let _ = tokio::time::timeout(Duration::from_secs(1), send.stopped()).await;
                break;
            }

            tokio::select! {
                _ = notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
        anyhow::Ok(())
    };

    tokio::select! {
        res = reader => {
            if conn.close_reason().is_none() {
                let _ = res;
            }
        }
        res = writer => {
            if conn.close_reason().is_none() {
                res?;
            }
        }
        _ = conn.closed() => {}
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Client side
// ---------------------------------------------------------------------------

enum Outgoing {
    Input(Vec<u8>),
    Resize(TerminalSize),
}

enum Mode {
    Connecting,
    Host {
        via: &'static str,
        tx: mpsc::UnboundedSender<Outgoing>,
    },
    Ssh(Box<PtyBackend>),
    Failed(String),
}

struct SharedState {
    mode: Mode,
    rx_buf: VecDeque<u8>,
    pending_input: Vec<u8>,
    pending_size: Option<TerminalSize>,
    closed: bool,
    exit_code: Option<u32>,
    io_error: Option<String>,
}

/// Interactive terminal backend that connects to a Computer Link host's
/// built-in PTY over QUIC and optionally falls back to OpenSSH when the peer
/// is not hosting or runs an older version without `Request::Terminal`.
pub struct RemoteTerminal {
    state: Arc<Mutex<SharedState>>,
    _stop: oneshot::Sender<()>,
    stopped: Arc<AtomicBool>,
}

/// What transport the terminal is currently using.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Connecting,
    Host(&'static str),
    Ssh,
    Failed,
}

impl RemoteTerminal {
    /// Starts connecting to `device` on `port` via `route` in the background.
    /// If the host connection fails and `ssh_fallback` is `Some`, spawns that
    /// SSH PTY automatically.
    pub fn connect(
        rt: &tokio::runtime::Handle,
        device: String,
        port: u16,
        route: Route,
        initial_size: TerminalSize,
        ssh_fallback: Option<PtyConfig>,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let state = Arc::new(Mutex::new(SharedState {
            mode: Mode::Connecting,
            rx_buf: VecDeque::new(),
            pending_input: Vec::new(),
            pending_size: None,
            closed: false,
            exit_code: None,
            io_error: None,
        }));
        let (stop, stopped_rx) = oneshot::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let repaint: Arc<dyn Fn() + Send + Sync> = Arc::new(repaint);

        let task_state = Arc::clone(&state);
        let task_stopped = Arc::clone(&stopped);
        rt.spawn(async move {
            run_client(
                device,
                port,
                route,
                initial_size,
                ssh_fallback,
                task_state,
                repaint,
                stopped_rx,
                task_stopped,
            )
            .await;
        });

        Self {
            state,
            _stop: stop,
            stopped,
        }
    }

    /// Creates a `RemoteTerminal` from an already-opened host terminal stream
    /// (used by [`connect_host`] for the phone panel).
    fn from_opened(
        rt: &tokio::runtime::Handle,
        peer: PeerConn,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
        repaint: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let (tx, tx_rx) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(SharedState {
            mode: Mode::Host { via: peer.via, tx },
            rx_buf: VecDeque::new(),
            pending_input: Vec::new(),
            pending_size: None,
            closed: false,
            exit_code: None,
            io_error: None,
        }));
        let (stop, stopped_rx) = oneshot::channel();
        let stopped = Arc::new(AtomicBool::new(false));

        let task_state = Arc::clone(&state);
        rt.spawn(async move {
            pump_host_stream(peer, send, recv, tx_rx, task_state, repaint, stopped_rx).await;
        });

        Self {
            state,
            _stop: stop,
            stopped,
        }
    }

    pub fn transport(&self) -> Transport {
        let guard = self.state.lock().unwrap();
        match &guard.mode {
            Mode::Connecting => Transport::Connecting,
            Mode::Host { via, .. } => Transport::Host(via),
            Mode::Ssh(_) => Transport::Ssh,
            Mode::Failed(_) => Transport::Failed,
        }
    }

    pub fn failure(&self) -> Option<String> {
        let guard = self.state.lock().unwrap();
        match &guard.mode {
            Mode::Failed(msg) => Some(msg.clone()),
            _ => None,
        }
    }

    pub fn try_wait(&mut self) -> Result<Option<u32>, TerminalIoError> {
        let mut guard = self.state.lock().unwrap();
        match &mut guard.mode {
            Mode::Connecting => Ok(None),
            Mode::Ssh(pty) => pty.try_wait(),
            Mode::Host { .. } => {
                if let Some(code) = guard.exit_code {
                    Ok(Some(code))
                } else if guard.closed {
                    Ok(Some(0))
                } else {
                    Ok(None)
                }
            }
            Mode::Failed(msg) => Err(TerminalIoError::message(msg.clone())),
        }
    }
}

impl Drop for RemoteTerminal {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

impl TerminalInput for RemoteTerminal {
    fn poll_read(&mut self, buf: &mut [u8]) -> Result<usize, TerminalIoError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut guard = self.state.lock().unwrap();
        if let Mode::Ssh(pty) = &mut guard.mode {
            return pty.poll_read(buf);
        }
        if !guard.rx_buf.is_empty() {
            let n = guard.rx_buf.len().min(buf.len());
            for slot in &mut buf[..n] {
                *slot = guard.rx_buf.pop_front().unwrap();
            }
            return Ok(n);
        }
        if let Mode::Failed(msg) = &guard.mode {
            return Err(TerminalIoError::message(msg.clone()));
        }
        if let Some(err) = guard.io_error.take() {
            return Err(TerminalIoError::message(err));
        }
        if guard.closed {
            return Err(TerminalIoError::Closed);
        }
        Ok(0)
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), TerminalIoError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut guard = self.state.lock().unwrap();
        let closed = guard.closed;
        match &mut guard.mode {
            Mode::Connecting => {
                let space = MAX_PENDING_INPUT.saturating_sub(guard.pending_input.len());
                let take = bytes.len().min(space);
                guard.pending_input.extend_from_slice(&bytes[..take]);
                Ok(())
            }
            Mode::Host { tx, .. } => {
                if closed {
                    return Err(TerminalIoError::Closed);
                }
                tx.send(Outgoing::Input(bytes.to_vec()))
                    .map_err(|_| TerminalIoError::Closed)
            }
            Mode::Ssh(pty) => pty.write_bytes(bytes),
            Mode::Failed(msg) => Err(TerminalIoError::message(msg.clone())),
        }
    }

    fn resize(&mut self, size: TerminalSize) -> Result<(), TerminalIoError> {
        let size = clamp_size(size.cols, size.rows);
        let mut guard = self.state.lock().unwrap();
        let closed = guard.closed;
        match &mut guard.mode {
            Mode::Connecting => {
                guard.pending_size = Some(size);
                Ok(())
            }
            Mode::Host { tx, .. } => {
                if closed {
                    return Ok(());
                }
                let _ = tx.send(Outgoing::Resize(size));
                Ok(())
            }
            Mode::Ssh(pty) => pty.resize(size),
            Mode::Failed(_) => Ok(()),
        }
    }

    fn is_closed(&self) -> bool {
        let guard = self.state.lock().unwrap();
        match &guard.mode {
            Mode::Connecting => false,
            Mode::Ssh(pty) => pty.is_closed(),
            Mode::Host { .. } => guard.closed && guard.rx_buf.is_empty(),
            Mode::Failed(_) => true,
        }
    }
}

/// Dials a Computer Link host and opens a built-in PTY terminal stream.
/// Returns `Err` if the peer is unreachable, not hosting, or does not support
/// `Request::Terminal` (e.g. an older host).
pub async fn connect_host(
    device: &str,
    port: u16,
    route: Route,
    cols: u16,
    rows: u16,
) -> Result<RemoteTerminal> {
    let size = clamp_size(cols, rows);
    let (peer, send, recv) = dial_host_terminal(device, port, route, size).await?;
    let rt = tokio::runtime::Handle::current();
    Ok(RemoteTerminal::from_opened(
        &rt,
        peer,
        send,
        recv,
        Arc::new(|| {}),
    ))
}

async fn dial_host_terminal(
    device: &str,
    port: u16,
    route: Route,
    size: TerminalSize,
) -> Result<(PeerConn, quinn::SendStream, quinn::RecvStream)> {
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        let peer = peer::open_route(device, port, route, Traffic::Desktop).await?;
        let (mut send, mut recv) = peer
            .conn
            .open_bi()
            .await
            .context("could not open terminal stream")?;
        let request = match peer.ticket {
            Some(ticket) => Request::LanTerminal {
                ticket,
                cols: size.cols,
                rows: size.rows,
            },
            None => Request::Terminal {
                cols: size.cols,
                rows: size.rows,
            },
        };
        proto::write_msg(
            &mut send,
            &Hello {
                version: proto::VERSION,
                request,
            },
        )
        .await?;
        match proto::read_msg::<Reply>(&mut recv).await? {
            Some(Reply::Terminal) => Ok((peer, send, recv)),
            Some(Reply::Refused(why)) => {
                peer.close_gracefully(b"refused").await;
                bail!("{why}");
            }
            Some(other) => {
                peer.close_gracefully(b"unexpected").await;
                bail!("unexpected host reply: {other:?}");
            }
            None => {
                peer.close_gracefully(b"closed").await;
                bail!("host closed the connection before opening a terminal");
            }
        }
    })
    .await
    .map_err(|_| anyhow!("timed out connecting to Computer Link host on {device}"))?
}

#[allow(clippy::too_many_arguments)]
async fn run_client(
    device: String,
    port: u16,
    route: Route,
    initial_size: TerminalSize,
    ssh_fallback: Option<PtyConfig>,
    state: Arc<Mutex<SharedState>>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    mut stopped_rx: oneshot::Receiver<()>,
    stopped: Arc<AtomicBool>,
) {
    let dialed = tokio::select! {
        res = dial_host_terminal(&device, port, route, clamp_size(initial_size.cols, initial_size.rows)) => res,
        _ = &mut stopped_rx => return,
    };

    if stopped.load(Ordering::Relaxed) {
        if let Ok((peer, _, _)) = dialed {
            peer.close_gracefully(b"closed").await;
        }
        return;
    }

    match dialed {
        Ok((peer, send, recv)) => {
            log::info!("opened built-in host terminal to {device} via {}", peer.via);
            let (tx, tx_rx) = mpsc::unbounded_channel();
            let (pending_input, pending_size) = {
                let mut guard = state.lock().unwrap();
                guard.mode = Mode::Host {
                    via: peer.via,
                    tx: tx.clone(),
                };
                (
                    std::mem::take(&mut guard.pending_input),
                    guard.pending_size.take(),
                )
            };
            if let Some(size) = pending_size
                && size != clamp_size(initial_size.cols, initial_size.rows)
            {
                let _ = tx.send(Outgoing::Resize(size));
            }
            if !pending_input.is_empty() {
                let _ = tx.send(Outgoing::Input(pending_input));
            }
            repaint();
            pump_host_stream(peer, send, recv, tx_rx, state, repaint, stopped_rx).await;
        }
        Err(host_err) => {
            log::info!(
                "built-in host terminal to {device} unavailable ({host_err:#}); {}",
                if ssh_fallback.is_some() {
                    "falling back to SSH"
                } else {
                    "no SSH fallback address"
                }
            );
            let Some(mut cfg) = ssh_fallback else {
                let mut guard = state.lock().unwrap();
                guard.mode =
                    Mode::Failed(format!("Could not open terminal on {device}. {host_err:#}"));
                guard.closed = true;
                drop(guard);
                repaint();
                return;
            };

            let pending_size = state.lock().unwrap().pending_size.take();
            if let Some(size) = pending_size {
                cfg.initial_size = size;
            }
            let repaint_ssh = Arc::clone(&repaint);
            let spawned = tokio::task::spawn_blocking(move || {
                PtyBackend::spawn_with_repaint(cfg, Box::new(move || repaint_ssh()))
            })
            .await;

            if stopped.load(Ordering::Relaxed) {
                return;
            }

            let mut guard = state.lock().unwrap();
            match spawned {
                Ok(Ok(mut pty)) => {
                    let pending_input = std::mem::take(&mut guard.pending_input);
                    if !pending_input.is_empty() {
                        let _ = pty.write_bytes(&pending_input);
                    }
                    guard.mode = Mode::Ssh(Box::new(pty));
                }
                Ok(Err(ssh_err)) => {
                    guard.mode = Mode::Failed(format!(
                        "Could not open host terminal ({host_err:#}) or start SSH ({ssh_err})."
                    ));
                    guard.closed = true;
                }
                Err(join_err) => {
                    guard.mode = Mode::Failed(format!("Could not start SSH: {join_err}"));
                    guard.closed = true;
                }
            }
            drop(guard);
            repaint();
        }
    }
}

async fn pump_host_stream(
    peer: PeerConn,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    mut tx_rx: mpsc::UnboundedReceiver<Outgoing>,
    state: Arc<Mutex<SharedState>>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    mut stopped_rx: oneshot::Receiver<()>,
) {
    let writer = async {
        while let Some(cmd) = tx_rx.recv().await {
            let msg = match cmd {
                Outgoing::Input(bytes) => TerminalClientMsg::Input(bytes),
                Outgoing::Resize(size) => TerminalClientMsg::Resize {
                    cols: size.cols,
                    rows: size.rows,
                },
            };
            if proto::write_msg(&mut send, &msg).await.is_err() {
                break;
            }
        }
        let _ = send.finish();
    };

    let state_rx = Arc::clone(&state);
    let repaint_rx = Arc::clone(&repaint);
    let reader = async move {
        loop {
            match proto::read_msg::<TerminalHostMsg>(&mut recv).await {
                Ok(Some(TerminalHostMsg::Output(bytes))) => {
                    if !bytes.is_empty() {
                        state_rx.lock().unwrap().rx_buf.extend(bytes);
                        repaint_rx();
                    }
                }
                Ok(Some(TerminalHostMsg::Exited(code))) => {
                    let mut guard = state_rx.lock().unwrap();
                    guard.exit_code = code;
                    guard.closed = true;
                    drop(guard);
                    repaint_rx();
                    break;
                }
                Ok(None) => {
                    state_rx.lock().unwrap().closed = true;
                    repaint_rx();
                    break;
                }
                Err(e) => {
                    let mut guard = state_rx.lock().unwrap();
                    if !guard.closed {
                        guard.io_error = Some(format!("{e:#}"));
                        guard.closed = true;
                    }
                    drop(guard);
                    repaint_rx();
                    break;
                }
            }
        }
    };

    tokio::select! {
        _ = reader => {}
        _ = writer => {}
        _ = &mut stopped_rx => {}
    }

    peer.close_gracefully(b"terminal closed").await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_size_keeps_bounds() {
        assert_eq!(clamp_size(1, 1), TerminalSize::new(20, 6));
        assert_eq!(clamp_size(500, 500), TerminalSize::new(300, 120));
        assert_eq!(clamp_size(100, 30), TerminalSize::new(100, 30));
    }

    #[test]
    fn local_shell_config_uses_default_shell() {
        let cfg = local_shell_config(90, 28);
        assert!(cfg.shell.is_none());
        assert!(cfg.args.is_empty());
        assert_eq!(cfg.initial_size, TerminalSize::new(90, 28));
    }

    #[test]
    fn terminal_messages_round_trip() {
        let input = TerminalClientMsg::Input(b"ls -la\r".to_vec());
        let encoded = postcard::to_stdvec(&input).unwrap();
        let decoded: TerminalClientMsg = postcard::from_bytes(&encoded).unwrap();
        assert_eq!(decoded, input);

        let resize = TerminalClientMsg::Resize {
            cols: 120,
            rows: 40,
        };
        let encoded = postcard::to_stdvec(&resize).unwrap();
        let decoded: TerminalClientMsg = postcard::from_bytes(&encoded).unwrap();
        assert_eq!(decoded, resize);

        let output = TerminalHostMsg::Output(b"hello\r\n".to_vec());
        let encoded = postcard::to_stdvec(&output).unwrap();
        let decoded: TerminalHostMsg = postcard::from_bytes(&encoded).unwrap();
        assert_eq!(decoded, output);

        let exited = TerminalHostMsg::Exited(Some(0));
        let encoded = postcard::to_stdvec(&exited).unwrap();
        let decoded: TerminalHostMsg = postcard::from_bytes(&encoded).unwrap();
        assert_eq!(decoded, exited);
    }
}
