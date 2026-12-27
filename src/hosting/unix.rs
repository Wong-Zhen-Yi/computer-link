//! Shared Unix local-control IPC and lock helpers for Linux and macOS hosting.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{oneshot, watch};

use super::State;
use super::control::{
    self, ControlOp, MAX_STATE_BYTES, MAX_TRANSFERS_BYTES, OP_STATUS, OP_STOP, OP_TRANSFERS,
};

pub(super) const HANDOFF: Duration = Duration::from_secs(3);
pub(super) const MANAGED_HOST_NOFILE: libc::rlim_t = 65_536;

/// Raises the current process's soft `RLIMIT_NOFILE` up to `target` (clamped
/// to `rlim_max`), leaving higher limits untouched. Async-signal-safe for use
/// in `CommandExt::pre_exec`.
pub(super) fn raise_nofile_limit(target: libc::rlim_t) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid out-pointer; `getrlimit`/`setrlimit` are
    // async-signal-safe POSIX syscalls.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    let desired = target.min(limit.rlim_max);
    if limit.rlim_cur < desired {
        limit.rlim_cur = desired;
        // SAFETY: `limit.rlim_cur <= limit.rlim_max` from `getrlimit`.
        unsafe {
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

pub(super) fn uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and returns the effective user ID.
    unsafe { libc::geteuid() }
}

pub(super) fn lock(dir: &Path, name: &str) -> Result<Option<File>> {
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
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(super) fn bind_in(dir: &Path, name: &str) -> Result<Option<Self>> {
        Self::bind_in_dirs(dir, dir, name)
    }

    pub(super) fn bind_in_dirs(
        lock_dir: &Path,
        socket_dir: &Path,
        name: &str,
    ) -> Result<Option<Self>> {
        let Some(lock) = lock(lock_dir, &format!("{name}.lock"))? else {
            return Ok(None);
        };
        let path = socket_dir.join(format!("{name}.sock"));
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

async fn request_raw(socket: &Path, op: u8, max_bytes: usize) -> Result<Option<Vec<u8>>> {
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
        socket.take(max_bytes as u64).read_to_end(&mut data).await?;
        Ok(Some(data))
    })
    .await
    .context("local host control did not respond")?
}

pub(super) async fn request(socket: &Path, op: u8) -> Result<Option<State>> {
    let Some(data) = request_raw(socket, op, MAX_STATE_BYTES).await? else {
        return Ok(None);
    };
    if op == OP_STOP {
        Ok(Some(State::Stopped))
    } else {
        Ok(Some(control::decode_state(&data)?))
    }
}

pub(super) async fn request_transfers(
    socket: &Path,
) -> Result<Vec<crate::transfer::ActiveTransfer>> {
    match request_raw(socket, OP_TRANSFERS, MAX_TRANSFERS_BYTES).await? {
        Some(data) => control::decode_transfers(&data),
        None => Ok(Vec::new()),
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(super) async fn status_in(dir: &Path) -> Result<State> {
    status_in_dirs(dir, dir).await
}

pub(super) async fn status_in_dirs(lock_dir: &Path, socket_dir: &Path) -> Result<State> {
    if let Some(status) = request(&socket_dir.join("host.sock"), OP_STATUS).await? {
        return Ok(status);
    }
    if let Some(status) = request(&socket_dir.join("supervisor.sock"), OP_STATUS).await? {
        return Ok(status);
    }
    if lock(lock_dir, "supervisor.lock")?.is_none() || lock(lock_dir, "host.lock")?.is_none() {
        return Ok(State::Starting);
    }
    Ok(State::Stopped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    #[test]
    fn raise_nofile_limit_applies_in_spawned_child() {
        let mut current = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut current) },
            0
        );
        let expected_min = MANAGED_HOST_NOFILE.min(current.rlim_max);
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "ulimit -n"]);
        unsafe {
            cmd.pre_exec(|| {
                raise_nofile_limit(MANAGED_HOST_NOFILE);
                Ok(())
            });
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success());
        let child_limit: libc::rlim_t =
            String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        assert!(
            child_limit >= expected_min,
            "child NOFILE {child_limit} < expected {expected_min}"
        );
    }

    #[tokio::test]
    async fn separate_lock_and_socket_dirs_enforce_single_instance_and_report_status() -> Result<()>
    {
        let locks = tempfile::tempdir()?;
        let sockets = tempfile::tempdir()?;
        assert_eq!(
            status_in_dirs(locks.path(), sockets.path()).await?,
            State::Stopped
        );

        let control = Control::bind_in_dirs(locks.path(), sockets.path(), "host")?
            .expect("first bind should acquire lock");
        assert!(locks.path().join("host.lock").is_file());
        assert!(!sockets.path().join("host.lock").exists());
        assert!(sockets.path().join("host.sock").exists());
        assert!(
            Control::bind_in_dirs(locks.path(), sockets.path(), "host")?.is_none(),
            "second bind must be refused while lock_dir holds host.lock"
        );

        let (_tx, rx) = watch::channel(State::Ready("100.64.0.1:47820".into()));
        let (stop_tx, _stop_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            control.serve(rx, stop_tx).await;
        });
        assert_eq!(
            status_in_dirs(locks.path(), sockets.path()).await?,
            State::Ready("100.64.0.1:47820".into())
        );
        let _ = request(&sockets.path().join("host.sock"), OP_STOP).await?;
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
        assert_eq!(
            status_in_dirs(locks.path(), sockets.path()).await?,
            State::Stopped
        );
        Ok(())
    }
}
